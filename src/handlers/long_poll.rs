use axum::{
    body::Body,
    extract::{OriginalUri, Query, State},
    http::{StatusCode, header},
    response::Response,
};
use chrono::Utc;
use log::{debug, warn};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::broadcast;
use uuid::Uuid;

use crate::channel::{ChannelParseOptions, parse_channel_ids};
use crate::connections::{ClientId, ConnectionRegistry};
use crate::message_id::MessageId;
use crate::models::{BitrixLongPollQuery, Receiver, SharedMessage};
use crate::protocol_error::ProtocolError;
use crate::response_codec::{encode_binary, encode_text, outgoing_messages_response};
use crate::state::AppState;

const LIVE_DRAIN_LIMIT: usize = 256;

struct RequestRegistration<'a> {
    registry: &'a ConnectionRegistry,
    client_id: ClientId,
}

impl Drop for RequestRegistration<'_> {
    fn drop(&mut self) {
        self.registry.unregister(&self.client_id);
    }
}

fn filter_messages(messages: Vec<SharedMessage>, receivers: &[Receiver]) -> Vec<SharedMessage> {
    messages
        .into_iter()
        .filter(|message| message_targets_receivers(message, receivers))
        .collect()
}

fn message_targets_receivers(message: &SharedMessage, receivers: &[Receiver]) -> bool {
    message.receivers.iter().any(|message_receiver| {
        receivers.iter().any(|receiver| {
            receiver.id == message_receiver.id && receiver.is_private == message_receiver.is_private
        })
    })
}

fn message_is_relevant(
    message: &SharedMessage,
    receivers: &[Receiver],
    mid: Option<MessageId>,
) -> bool {
    mid.is_none_or(|mid| message.id > mid) && message_targets_receivers(message, receivers)
}

fn history_after(
    history: &crate::history::MessageHistory,
    mid: MessageId,
    receivers: &[Receiver],
) -> Vec<SharedMessage> {
    filter_messages(history.after(mid), receivers)
}

enum DrainOutcome {
    Empty,
    Limit,
    Closed,
    Deadline,
}

async fn drain_live(
    rx: &mut broadcast::Receiver<SharedMessage>,
    state: &AppState,
    mid: Option<MessageId>,
    receivers: &[Receiver],
    messages: &mut Vec<SharedMessage>,
    deadline: tokio::time::Instant,
) -> DrainOutcome {
    let mut received = 0;
    let mut lagged = 0;

    loop {
        if tokio::time::Instant::now() >= deadline {
            return DrainOutcome::Deadline;
        }
        match rx.try_recv() {
            Ok(message) => {
                received += 1;
                if message_is_relevant(&message, receivers, mid) {
                    messages.push(message);
                }
                if received >= LIVE_DRAIN_LIMIT {
                    return DrainOutcome::Limit;
                }
            }
            Err(broadcast::error::TryRecvError::Empty) => return DrainOutcome::Empty,
            Err(broadcast::error::TryRecvError::Closed) => return DrainOutcome::Closed,
            Err(broadcast::error::TryRecvError::Lagged(_)) => {
                lagged += 1;
                if lagged > LIVE_DRAIN_LIMIT {
                    return DrainOutcome::Limit;
                }
                let Some(mid) = mid else {
                    continue;
                };
                let Ok(history) = tokio::time::timeout_at(deadline, state.history.read()).await
                else {
                    return DrainOutcome::Deadline;
                };
                messages.extend(history_after(&history, mid, receivers));
            }
        }
    }
}

fn messages_response(messages: Vec<SharedMessage>, binary_mode: bool) -> Response {
    let response = outgoing_messages_response(messages);
    if binary_mode {
        Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "application/octet-stream")
            .header(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*")
            .body(Body::from(encode_binary(&response)))
            .expect("static binary response headers are valid")
    } else {
        Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "text/plain")
            .header(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*")
            .body(Body::from(encode_text(&response, Utc::now())))
            .expect("static text response headers are valid")
    }
}

fn not_modified_response(last_message_id: String) -> Response {
    polling_control_response(StatusCode::NOT_MODIFIED, last_message_id, Body::empty())
}

fn subscription_error_response(error: ProtocolError) -> Response {
    polling_control_response(error.http_status(), String::new(), Body::from(error.body()))
}

fn polling_control_response(status: StatusCode, last_message_id: String, body: Body) -> Response {
    Response::builder()
        .status(status)
        .header("Last-Message-Id", last_message_id)
        .header(header::EXPIRES, "Thu, 01 Jan 1973 11:11:01 GMT")
        .header(header::CONTENT_TYPE, "text/plain")
        .header(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*")
        .header(header::ACCESS_CONTROL_EXPOSE_HEADERS, "Last-Message-Id")
        .body(body)
        .expect("static long-poll response headers are valid")
}

pub async fn bitrix_long_poll_handler(
    Query(query): Query<BitrixLongPollQuery>,
    State(state): State<Arc<AppState>>,
    uri: OriginalUri,
) -> Response {
    let subscriptions = match parse_channel_ids(
        query.channel_id.as_deref().unwrap_or_default(),
        ChannelParseOptions {
            verify_private: true,
            check_signatures: state.check_signatures,
        },
        &state.signature,
    ) {
        Ok(subscriptions) => subscriptions,
        Err(error) => {
            warn!("Long-poll rejected: invalid CHANNEL_ID: {}", error.body());
            return subscription_error_response(error);
        }
    };

    let receivers = subscriptions
        .iter()
        .flat_map(|subscription| {
            let private = Receiver {
                id: subscription.private,
                is_private: true,
                signature: vec![],
            };
            let public = subscription.public.map(|id| Receiver {
                id,
                is_private: false,
                signature: vec![],
            });
            std::iter::once(private).chain(public)
        })
        .collect::<Vec<_>>();
    let mid = query.mid.as_deref().and_then(MessageId::parse_mid);
    let mut rx = state.message_tx.subscribe();
    let client_id = Uuid::new_v4().to_string();
    state
        .subscriptions
        .register(client_id.clone(), subscriptions);
    let registration = RequestRegistration {
        registry: &state.subscriptions,
        client_id,
    };

    let timeout = Duration::from_secs(state.long_poll_timeout_secs);
    let deadline = tokio::time::Instant::now() + timeout;
    let mut messages = Vec::new();
    if let Some(mid) = mid {
        messages.extend(history_after(&*state.history.read().await, mid, &receivers));
    }

    if !messages.is_empty() {
        drain_live(&mut rx, &state, mid, &receivers, &mut messages, deadline).await;
    } else {
        loop {
            match tokio::time::timeout_at(deadline, rx.recv()).await {
                Ok(Ok(message)) => {
                    if message_is_relevant(&message, &receivers, mid) {
                        debug!("Bitrix long-poll {:?}: received live message", uri);
                        messages.push(message);
                    }
                }
                Ok(Err(broadcast::error::RecvError::Lagged(_))) => {
                    if let Some(mid) = mid {
                        debug!("Bitrix long-poll {:?}: lagged, checking history", uri);
                        let Ok(history) =
                            tokio::time::timeout_at(deadline, state.history.read()).await
                        else {
                            break;
                        };
                        messages.extend(history_after(&history, mid, &receivers));
                    }
                }
                Ok(Err(broadcast::error::RecvError::Closed)) => {
                    debug!("Bitrix long-poll {:?}: broadcast closed", uri);
                    break;
                }
                Err(_) => {
                    debug!("Bitrix long-poll {:?}: timed out after {:?}", uri, timeout);
                    break;
                }
            }

            let drain = drain_live(&mut rx, &state, mid, &receivers, &mut messages, deadline).await;
            if !messages.is_empty() {
                break;
            }
            if matches!(drain, DrainOutcome::Closed | DrainOutcome::Deadline) {
                break;
            }
        }
    }
    messages.sort_unstable_by_key(|message| message.id);
    messages.dedup_by_key(|message| message.id);
    drop(registration);

    if !messages.is_empty() {
        debug!(
            "Bitrix long-poll {:?}: response ({} messages)",
            uri,
            messages.len()
        );
        return messages_response(messages, query.binary_mode.as_deref() == Some("true"));
    }

    let last_message_id = match (&query.mid, mid) {
        (Some(supplied), Some(_)) => supplied.clone(),
        _ => state
            .history
            .read()
            .await
            .last_for(&receivers)
            .map(|id| id.to_hex())
            .unwrap_or_default(),
    };
    not_modified_response(last_message_id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::channel::ChannelId;
    use crate::message_id::MessageId;
    use crate::models::{Message, MessageSender, Receiver};
    use crate::proto::bitrix::{ResponseBatch, response};
    use crate::settings::{General, History, Log, Security, Settings};
    use axum::body::{Body, Bytes};
    use axum::http::{Request, header};
    use axum::{Router, routing::get};
    use chrono::Utc;
    use http_body_util::BodyExt;
    use prost::Message as ProstMessage;
    use tower::ServiceExt;

    const PRIVATE: &str = "3c8264bab589b0de7174e7b0523a40db";
    const OTHER_PRIVATE: &str = "f0e5d42369441879d7e176c96cbbff2d";
    const PRIVATE_SIGNATURE: &str = "26f59cab4eab972ec7dacec39a4355a3d7627717";
    const SIGNED_PRIVATE: &str = OTHER_PRIVATE;
    const SECURITY_KEY: &str = "u9kqCo7qhKIQ8RML9xUGNmcZLVWmS8OsR2UN9jsZuaCY3aqPKGENRWmA36f9r47FHnqXlKuMvgsl0hnft7qCAN8iXHw94nHS4D6dxA07BX1lUjwuMJ0t73Z9wJY25Mpu";
    const MID_0: &str = "00000000000000000000000000";
    const MID_1: &str = "17000000000000000000000001";
    const MID_2: &str = "17000000000000000000000002";
    const MID_3: &str = "17000000000000000000000003";

    struct TestResponse {
        status: StatusCode,
        headers: axum::http::HeaderMap,
        body: Bytes,
    }

    fn long_poll_state(security_enabled: bool) -> Arc<AppState> {
        long_poll_state_with_timeout(security_enabled, 0)
    }

    fn long_poll_state_with_timeout(security_enabled: bool, timeout_secs: u64) -> Arc<AppState> {
        AppState::new(&Settings {
            security: Security {
                enabled: security_enabled,
                key: SECURITY_KEY.to_string(),
            },
            log: Log {
                level: "warn".to_string(),
            },
            history: History {
                max_length: 10,
                max_ttl: 600,
            },
            general: General {
                port: 9099,
                workers: 1,
                max_payload_size: 1_048_576,
            },
            long_poll: crate::settings::LongPoll { timeout_secs },
        })
    }

    fn long_poll_request(
        channel_id: &str,
        mid: Option<&str>,
        binary_mode: Option<&str>,
    ) -> Request<Body> {
        let mut uri = format!("/bitrix/sub/?CHANNEL_ID={channel_id}");
        if let Some(mid) = mid {
            uri.push_str("&mid=");
            uri.push_str(mid);
        }
        if let Some(binary_mode) = binary_mode {
            uri.push_str("&binaryMode=");
            uri.push_str(binary_mode);
        }
        Request::builder().uri(uri).body(Body::empty()).unwrap()
    }

    async fn send_long_poll(
        state: Arc<AppState>,
        channel_id: &str,
        mid: Option<&str>,
        binary_mode: Option<&str>,
    ) -> TestResponse {
        let app = Router::new()
            .route("/bitrix/sub/", get(bitrix_long_poll_handler))
            .with_state(state);
        let response = app
            .oneshot(long_poll_request(channel_id, mid, binary_mode))
            .await
            .unwrap();
        let status = response.status();
        let headers = response.headers().clone();
        let body = response.into_body().collect().await.unwrap().to_bytes();
        TestResponse {
            status,
            headers,
            body,
        }
    }

    async fn long_poll_status(state: &Arc<AppState>, channel_id: &str) -> StatusCode {
        send_long_poll(Arc::clone(state), channel_id, None, None)
            .await
            .status
    }

    fn test_channel(value: &str) -> ChannelId {
        ChannelId::from_bytes(&[value.as_bytes()[0]; 16]).unwrap()
    }

    fn channel_receivers(channels: &[&str]) -> Vec<Receiver> {
        channels
            .iter()
            .map(|channel| Receiver {
                id: test_channel(channel),
                is_private: true,
                signature: vec![],
            })
            .collect()
    }

    fn make_message(channels: Vec<&str>) -> SharedMessage {
        Arc::new(Message {
            id: MessageId::parse_mid("17000000000000000000000001").unwrap(),
            receivers: channels
                .into_iter()
                .map(|channel| Receiver {
                    id: test_channel(channel),
                    is_private: true,
                    signature: vec![],
                })
                .collect(),
            body: "{}".to_string(),
            created: Utc::now().timestamp() as u32,
            expiry: 30,
            sender: MessageSender::Backend,
        })
    }

    fn protocol_message(mid: &str, channel: &str, body: &str, expiry: u32) -> SharedMessage {
        Arc::new(Message {
            id: MessageId::parse_mid(mid).unwrap(),
            receivers: vec![Receiver {
                id: ChannelId::from_hex(channel).unwrap(),
                is_private: true,
                signature: vec![],
            }],
            body: body.to_string(),
            created: Utc::now().timestamp() as u32,
            expiry,
            sender: MessageSender::Backend,
        })
    }

    fn receiver_kind_message(
        mid: &str,
        body: &str,
        expiry: u32,
        is_private: bool,
    ) -> SharedMessage {
        Arc::new(Message {
            id: MessageId::parse_mid(mid).unwrap(),
            receivers: vec![Receiver {
                id: ChannelId::from_hex(PRIVATE).unwrap(),
                is_private,
                signature: vec![],
            }],
            body: body.to_string(),
            created: Utc::now().timestamp() as u32,
            expiry,
            sender: MessageSender::Backend,
        })
    }

    async fn wait_for_private_subscription(state: &AppState, channel: &str) {
        let id = ChannelId::from_hex(channel).unwrap();
        for _ in 0..100 {
            if state.subscriptions.is_online(id, true) {
                assert!(state.message_tx.receiver_count() > 0);
                return;
            }
            tokio::task::yield_now().await;
        }
        panic!("long-poll subscription was not registered");
    }

    fn assert_not_modified(response: &TestResponse) {
        assert_eq!(response.status, StatusCode::NOT_MODIFIED);
        assert!(response.body.is_empty());
        assert_eq!(
            response.headers.get(header::EXPIRES).unwrap(),
            "Thu, 01 Jan 1973 11:11:01 GMT"
        );
        assert_eq!(
            response.headers.get(header::CONTENT_TYPE).unwrap(),
            "text/plain"
        );
        assert_eq!(
            response
                .headers
                .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
                .unwrap(),
            "*"
        );
        assert_eq!(
            response
                .headers
                .get(header::ACCESS_CONTROL_EXPOSE_HEADERS)
                .unwrap(),
            "Last-Message-Id"
        );
    }

    fn decoded_messages(bytes: &[u8]) -> Vec<crate::proto::bitrix::OutgoingMessage> {
        let batch = ResponseBatch::decode(bytes).unwrap();
        assert_eq!(batch.responses.len(), 1);
        let Some(response::Command::OutgoingMessages(outgoing)) = &batch.responses[0].command
        else {
            panic!("Expected OutgoingMessages response");
        };
        outgoing.messages.clone()
    }

    #[test]
    fn test_filter_matching_channels() {
        let msgs = vec![make_message(vec!["a"]), make_message(vec!["b"])];
        let result = filter_messages(msgs, &channel_receivers(&["a"]));
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].receivers[0].id, test_channel("a"));
    }

    #[test]
    fn test_filter_no_match() {
        let msgs = vec![make_message(vec!["a"]), make_message(vec!["b"])];
        let result = filter_messages(msgs, &channel_receivers(&["c"]));
        assert!(result.is_empty());
    }

    #[test]
    fn test_filter_multiple_channels_in_message() {
        let msgs = vec![make_message(vec!["a", "b"])];
        let result = filter_messages(msgs, &channel_receivers(&["b"]));
        assert_eq!(result.len(), 1);
    }

    #[test]
    fn test_filter_empty_messages() {
        let msgs = vec![];
        let result = filter_messages(msgs, &channel_receivers(&["a"]));
        assert!(result.is_empty());
    }

    #[test]
    fn test_filter_empty_channels_list() {
        let msgs = vec![make_message(vec!["a"])];
        let result = filter_messages(msgs, &[]);
        assert!(result.is_empty());
    }

    #[test]
    fn test_filter_duplicate_channels() {
        let msgs = vec![make_message(vec!["a", "a"])];
        let result = filter_messages(msgs, &channel_receivers(&["a"]));
        assert_eq!(result.len(), 1);
    }

    #[tokio::test]
    async fn no_mid_does_not_return_existing_history() {
        let state = long_poll_state(false);
        state
            .history
            .write()
            .await
            .push(protocol_message(MID_1, PRIVATE, r#"{"old":true}"#, 30));

        let response = send_long_poll(Arc::clone(&state), PRIVATE, None, None).await;

        assert_not_modified(&response);
        assert_eq!(response.headers.get("Last-Message-Id").unwrap(), MID_1);
        assert_eq!(state.subscriptions.total_channels(), 0);
    }

    #[tokio::test]
    async fn valid_mid_returns_strictly_newer_messages_immediately() {
        let state = long_poll_state(false);
        {
            let mut history = state.history.write().await;
            history.push(protocol_message(MID_1, PRIVATE, r#"{"n":1}"#, 30));
            history.push(protocol_message(MID_2, PRIVATE, r#"{"n":2}"#, 30));
        }

        let response = send_long_poll(Arc::clone(&state), PRIVATE, Some(MID_1), None).await;

        assert_eq!(response.status, StatusCode::OK);
        assert_eq!(
            response.headers.get(header::CONTENT_TYPE).unwrap(),
            "text/plain"
        );
        let text = String::from_utf8(response.body.to_vec()).unwrap();
        assert_eq!(text.matches("#!NGINXNMS!#").count(), 1);
        assert!(!text.contains(MID_1));
        assert!(text.contains(MID_2));
        assert!(text.contains(r#""text":{"n":2}"#));
        assert_eq!(state.subscriptions.total_channels(), 0);
    }

    #[tokio::test]
    async fn invalid_mid_behaves_as_absent() {
        let state = long_poll_state(false);
        state
            .history
            .write()
            .await
            .push(protocol_message(MID_1, PRIVATE, r#"{"old":true}"#, 30));

        let response = send_long_poll(Arc::clone(&state), PRIVATE, Some("invalid"), None).await;

        assert_not_modified(&response);
        assert_eq!(response.headers.get("Last-Message-Id").unwrap(), MID_1);
        assert_eq!(state.subscriptions.total_channels(), 0);
    }

    #[tokio::test]
    async fn binary_mode_returns_response_batch_and_octet_stream() {
        let state = long_poll_state(false);
        state.history.write().await.push(protocol_message(
            MID_2,
            PRIVATE,
            r#"{ "raw" : true }"#,
            45,
        ));

        let response = send_long_poll(Arc::clone(&state), PRIVATE, Some(MID_1), Some("true")).await;

        assert_eq!(response.status, StatusCode::OK);
        assert_eq!(
            response.headers.get(header::CONTENT_TYPE).unwrap(),
            "application/octet-stream"
        );
        assert_eq!(
            response
                .headers
                .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
                .unwrap(),
            "*"
        );
        let messages = decoded_messages(&response.body);
        assert_eq!(messages.len(), 1);
        assert_eq!(hex::encode(&messages[0].id), MID_2);
        assert_eq!(messages[0].body, r#"{ "raw" : true }"#);
        assert_eq!(messages[0].expiry, 45);
        assert_eq!(state.subscriptions.total_channels(), 0);
    }

    #[tokio::test]
    async fn text_mode_returns_nginx_wrappers() {
        let state = long_poll_state(false);
        state
            .history
            .write()
            .await
            .push(protocol_message(MID_2, PRIVATE, r#"{ "n" : 2 }"#, 30));

        for binary_mode in [None, Some("1"), Some("TRUE")] {
            let response =
                send_long_poll(Arc::clone(&state), PRIVATE, Some(MID_1), binary_mode).await;

            assert_eq!(response.status, StatusCode::OK);
            assert_eq!(
                response.headers.get(header::CONTENT_TYPE).unwrap(),
                "text/plain"
            );
            assert_eq!(
                response
                    .headers
                    .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
                    .unwrap(),
                "*"
            );
            let text = String::from_utf8(response.body.to_vec()).unwrap();
            assert!(text.starts_with("#!NGINXNMS!#"));
            assert!(text.ends_with("#!NGINXNME!#"));
            assert_eq!(text.matches("#!NGINXNMS!#").count(), 1);
            assert!(text.contains(MID_2));
            assert!(text.contains(r#""text":{ "n" : 2 }"#));
        }
    }

    #[tokio::test]
    async fn zero_expiry_live_message_is_returned_without_history() {
        let state = long_poll_state_with_timeout(false, 5);
        let request_state = Arc::clone(&state);
        let request =
            tokio::spawn(async move { send_long_poll(request_state, PRIVATE, None, None).await });
        wait_for_private_subscription(&state, PRIVATE).await;

        state
            .publish(protocol_message(MID_1, PRIVATE, r#"{"live":true}"#, 0))
            .await;
        let response = request.await.unwrap();

        assert_eq!(response.status, StatusCode::OK);
        let text = String::from_utf8(response.body.to_vec()).unwrap();
        assert!(text.contains(MID_1));
        assert!(text.contains(r#""text":{"live":true}"#));
        assert_eq!(state.history.read().await.len(), 0);
        assert_eq!(state.subscriptions.total_channels(), 0);
    }

    #[tokio::test]
    async fn lagged_broadcast_recovers_from_history_after_mid() {
        let state = long_poll_state_with_timeout(false, 5);
        state
            .history
            .write()
            .await
            .push(protocol_message(MID_2, PRIVATE, r#"{"saved":true}"#, 30));
        let history_guard = state.history.write().await;
        let request_state = Arc::clone(&state);
        let request =
            tokio::spawn(
                async move { send_long_poll(request_state, PRIVATE, Some(MID_1), None).await },
            );
        wait_for_private_subscription(&state, PRIVATE).await;

        for _ in 0..300 {
            state
                .message_tx
                .send(protocol_message(MID_1, OTHER_PRIVATE, "unrelated", 30))
                .unwrap();
        }
        drop(history_guard);
        let response = request.await.unwrap();

        assert_eq!(response.status, StatusCode::OK);
        let text = String::from_utf8(response.body.to_vec()).unwrap();
        assert_eq!(text.matches("#!NGINXNMS!#").count(), 1);
        assert!(text.contains(MID_2));
        assert!(text.contains(r#""text":{"saved":true}"#));
        assert_eq!(state.subscriptions.total_channels(), 0);
    }

    #[tokio::test]
    async fn timeout_returns_304_and_original_headers() {
        let state = long_poll_state(false);

        let response = send_long_poll(Arc::clone(&state), PRIVATE, None, None).await;

        assert_not_modified(&response);
        assert_eq!(response.headers.get("Last-Message-Id").unwrap(), "");
        assert_eq!(state.subscriptions.total_channels(), 0);
    }

    #[tokio::test]
    async fn timeout_last_message_id_repeats_provided_mid() {
        let state = long_poll_state(false);

        let response = send_long_poll(Arc::clone(&state), PRIVATE, Some(MID_1), None).await;

        assert_not_modified(&response);
        assert_eq!(response.headers.get("Last-Message-Id").unwrap(), MID_1);
        assert_eq!(state.subscriptions.total_channels(), 0);
    }

    #[tokio::test]
    async fn timeout_last_message_id_ignores_zero_expiry_live_event() {
        let state = long_poll_state(false);
        state
            .publish(protocol_message(MID_1, PRIVATE, r#"{"live":true}"#, 0))
            .await;

        let response = send_long_poll(Arc::clone(&state), PRIVATE, None, None).await;

        assert_not_modified(&response);
        assert_eq!(response.headers.get("Last-Message-Id").unwrap(), "");
        assert_eq!(state.history.read().await.len(), 0);
        assert_eq!(state.subscriptions.total_channels(), 0);
    }

    #[tokio::test]
    async fn queued_live_messages_are_merged_sorted_and_deduplicated_with_history() {
        let state = long_poll_state_with_timeout(false, 5);
        let first = protocol_message(MID_1, PRIVATE, r#"{"n":1}"#, 30);
        state.history.write().await.push(Arc::clone(&first));
        let history_guard = state.history.write().await;
        let request_state = Arc::clone(&state);
        let request =
            tokio::spawn(
                async move { send_long_poll(request_state, PRIVATE, Some(MID_0), None).await },
            );
        wait_for_private_subscription(&state, PRIVATE).await;

        state.message_tx.send(first).unwrap();
        state
            .message_tx
            .send(protocol_message(MID_2, PRIVATE, r#"{"n":2}"#, 30))
            .unwrap();
        drop(history_guard);
        let response = request.await.unwrap();

        assert_eq!(response.status, StatusCode::OK);
        let text = String::from_utf8(response.body.to_vec()).unwrap();
        assert_eq!(text.matches("#!NGINXNMS!#").count(), 2);
        assert!(text.find(MID_1).unwrap() < text.find(MID_2).unwrap());
        assert_eq!(state.subscriptions.total_channels(), 0);
    }

    #[tokio::test]
    async fn immediate_lagged_drain_recovers_queued_zero_expiry_event() {
        let state = long_poll_state_with_timeout(false, 5);
        state
            .history
            .write()
            .await
            .push(protocol_message(MID_2, PRIVATE, r#"{"saved":true}"#, 30));
        let history_guard = state.history.write().await;
        let request_state = Arc::clone(&state);
        let request =
            tokio::spawn(
                async move { send_long_poll(request_state, PRIVATE, Some(MID_1), None).await },
            );
        wait_for_private_subscription(&state, PRIVATE).await;

        for _ in 0..300 {
            state
                .message_tx
                .send(protocol_message(MID_1, OTHER_PRIVATE, "unrelated", 30))
                .unwrap();
        }
        state
            .message_tx
            .send(protocol_message(MID_3, PRIVATE, r#"{"zero":true}"#, 0))
            .unwrap();
        drop(history_guard);
        let response = request.await.unwrap();

        assert_eq!(response.status, StatusCode::OK);
        let text = String::from_utf8(response.body.to_vec()).unwrap();
        assert_eq!(text.matches("#!NGINXNMS!#").count(), 2);
        assert!(text.contains(MID_2));
        assert!(text.contains(MID_3));
        assert_eq!(state.subscriptions.total_channels(), 0);
    }

    #[tokio::test]
    async fn waiting_repeated_lagged_drain_recovers_queued_zero_expiry_event() {
        let state = long_poll_state_with_timeout(false, 5);
        let request_state = Arc::clone(&state);
        let request =
            tokio::spawn(
                async move { send_long_poll(request_state, PRIVATE, Some(MID_1), None).await },
            );
        wait_for_private_subscription(&state, PRIVATE).await;
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
        let history_guard = state.history.write().await;

        for _ in 0..300 {
            state
                .message_tx
                .send(protocol_message(MID_1, OTHER_PRIVATE, "first overflow", 30))
                .unwrap();
        }
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
        for _ in 0..300 {
            state
                .message_tx
                .send(protocol_message(
                    MID_1,
                    OTHER_PRIVATE,
                    "second overflow",
                    30,
                ))
                .unwrap();
        }
        state
            .message_tx
            .send(protocol_message(MID_3, PRIVATE, r#"{"zero":true}"#, 0))
            .unwrap();
        drop(history_guard);
        let response = request.await.unwrap();

        assert_eq!(response.status, StatusCode::OK);
        let text = String::from_utf8(response.body.to_vec()).unwrap();
        assert_eq!(text.matches("#!NGINXNMS!#").count(), 1);
        assert!(text.contains(MID_3));
        assert!(text.contains(r#""text":{"zero":true}"#));
        assert_eq!(state.subscriptions.total_channels(), 0);
    }

    #[tokio::test]
    async fn unrelated_overflow_waits_for_relevant_live_message() {
        let state = long_poll_state_with_timeout(false, 5);
        let request_state = Arc::clone(&state);
        let request =
            tokio::spawn(
                async move { send_long_poll(request_state, PRIVATE, Some(MID_1), None).await },
            );
        wait_for_private_subscription(&state, PRIVATE).await;

        for _ in 0..300 {
            state
                .message_tx
                .send(protocol_message(MID_1, OTHER_PRIVATE, "unrelated", 30))
                .unwrap();
        }
        for _ in 0..10 {
            assert!(
                !request.is_finished(),
                "unrelated overflow returned an early empty response"
            );
            tokio::task::yield_now().await;
        }
        state
            .publish(protocol_message(MID_3, PRIVATE, r#"{"after":true}"#, 0))
            .await;
        let response = request.await.unwrap();

        assert_eq!(response.status, StatusCode::OK);
        let text = String::from_utf8(response.body.to_vec()).unwrap();
        assert!(text.contains(MID_3));
        assert!(text.contains(r#""text":{"after":true}"#));
        assert_eq!(state.subscriptions.total_channels(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn unrelated_overflow_does_not_extend_absolute_deadline() {
        let state = long_poll_state_with_timeout(false, 5);
        let request_state = Arc::clone(&state);
        let request =
            tokio::spawn(
                async move { send_long_poll(request_state, PRIVATE, Some(MID_1), None).await },
            );
        wait_for_private_subscription(&state, PRIVATE).await;

        for overflow in 0..2 {
            for _ in 0..300 {
                state
                    .message_tx
                    .send(protocol_message(MID_1, OTHER_PRIVATE, "unrelated", 30))
                    .unwrap();
            }
            for _ in 0..10 {
                assert!(!request.is_finished());
                tokio::task::yield_now().await;
            }
            if overflow == 0 {
                tokio::time::advance(Duration::from_secs(4)).await;
                tokio::task::yield_now().await;
            }
        }
        tokio::time::advance(Duration::from_secs(1)).await;
        for _ in 0..10 {
            if request.is_finished() {
                break;
            }
            tokio::task::yield_now().await;
        }

        assert!(
            request.is_finished(),
            "overflow reset the original deadline"
        );
        let response = request.await.unwrap();
        assert_not_modified(&response);
        assert_eq!(response.headers.get("Last-Message-Id").unwrap(), MID_1);
        assert_eq!(state.subscriptions.total_channels(), 0);
    }

    #[tokio::test]
    async fn history_replay_does_not_cross_receiver_kinds_with_same_id() {
        let state = long_poll_state(false);
        {
            let mut history = state.history.write().await;
            history.push(receiver_kind_message(
                MID_2,
                r#"{"private":true}"#,
                30,
                true,
            ));
            history.push(receiver_kind_message(
                MID_3,
                r#"{"public":true}"#,
                30,
                false,
            ));
        }

        let response = send_long_poll(Arc::clone(&state), PRIVATE, Some(MID_1), None).await;

        assert_eq!(response.status, StatusCode::OK);
        let text = String::from_utf8(response.body.to_vec()).unwrap();
        assert_eq!(text.matches("#!NGINXNMS!#").count(), 1);
        assert!(text.contains(MID_2));
        assert!(!text.contains(MID_3));
        assert!(text.contains(r#""text":{"private":true}"#));
    }

    #[tokio::test]
    async fn live_delivery_does_not_cross_receiver_kinds_with_same_id() {
        let state = long_poll_state_with_timeout(false, 5);
        let request_state = Arc::clone(&state);
        let request =
            tokio::spawn(
                async move { send_long_poll(request_state, PRIVATE, Some(MID_1), None).await },
            );
        wait_for_private_subscription(&state, PRIVATE).await;

        state
            .publish(receiver_kind_message(
                MID_2,
                r#"{"public":true}"#,
                30,
                false,
            ))
            .await;
        state
            .publish(receiver_kind_message(MID_3, r#"{"private":true}"#, 0, true))
            .await;
        let response = request.await.unwrap();

        assert_eq!(response.status, StatusCode::OK);
        let text = String::from_utf8(response.body.to_vec()).unwrap();
        assert_eq!(text.matches("#!NGINXNMS!#").count(), 1);
        assert!(!text.contains(MID_2));
        assert!(text.contains(MID_3));
        assert!(text.contains(r#""text":{"private":true}"#));
    }

    #[tokio::test]
    async fn secure_mode_returns_original_error_for_invalid_private_subscription() {
        let state = long_poll_state(true);
        let wrong_signature = format!("{PRIVATE}.{}", "0".repeat(40));

        for channel_id in [PRIVATE, wrong_signature.as_str()] {
            let response = send_long_poll(Arc::clone(&state), channel_id, None, None).await;

            assert_eq!(response.status, StatusCode::BAD_REQUEST);
            assert_eq!(
                response.body,
                Bytes::from_static(b"4010: Wrong Channel Id.")
            );
            assert_eq!(
                response.headers.get(header::CONTENT_TYPE).unwrap(),
                "text/plain"
            );
            assert_eq!(
                response
                    .headers
                    .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
                    .unwrap(),
                "*"
            );
            assert_eq!(
                response
                    .headers
                    .get(header::ACCESS_CONTROL_EXPOSE_HEADERS)
                    .unwrap(),
                "Last-Message-Id"
            );
            assert_eq!(
                response.headers.get(header::EXPIRES).unwrap(),
                "Thu, 01 Jan 1973 11:11:01 GMT"
            );
            assert_eq!(response.headers.get("Last-Message-Id").unwrap(), "");
        }

        let valid = format!("{SIGNED_PRIVATE}.{PRIVATE_SIGNATURE}");
        let valid_response = send_long_poll(Arc::clone(&state), &valid, None, None).await;
        assert_not_modified(&valid_response);
        assert_eq!(state.subscriptions.total_channels(), 0);
    }

    #[tokio::test]
    async fn unsafe_mode_bypasses_private_subscription_signature() {
        let state = long_poll_state(false);
        let wrong_signature = format!("{PRIVATE}.{}", "f".repeat(40));

        assert_eq!(
            long_poll_status(&state, PRIVATE).await,
            StatusCode::NOT_MODIFIED
        );
        assert_eq!(
            long_poll_status(&state, &wrong_signature).await,
            StatusCode::NOT_MODIFIED
        );
        assert_eq!(state.subscriptions.total_channels(), 0);
    }
}
