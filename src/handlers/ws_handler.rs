use axum::{
    extract::{
        Query, State,
        ws::{CloseFrame, Message as WsMessage, WebSocket, WebSocketUpgrade},
    },
    response::IntoResponse,
};
use chrono::Utc;
use futures_util::{Sink, SinkExt, Stream, StreamExt};
use log::{info, warn};
use std::borrow::Cow;
use std::fmt;
use std::sync::Arc;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};
use uuid::Uuid;

use crate::channel::{ChannelParseOptions, ChannelSubscription, parse_channel_ids};
use crate::commands::{RequestContext, process_client_request};
use crate::connections::ClientId;
use crate::message_id::MessageId;
use crate::models::{BitrixWsQuery, SharedMessage};
use crate::proto::bitrix::Response;
use crate::protocol_error::ProtocolError;
use crate::response_codec::{encode_binary, encode_text, outgoing_messages_response};
use crate::state::AppState;

pub(crate) fn prepare_websocket(params: &BitrixWsQuery) -> (ClientId, bool) {
    (
        Uuid::new_v4().to_string(),
        params.binary_mode.as_deref() == Some("true"),
    )
}

pub async fn bitrix_ws_handler(
    Query(params): Query<BitrixWsQuery>,
    ws: WebSocketUpgrade,
    State(state): State<Arc<AppState>>,
) -> impl IntoResponse {
    let (client_id, binary_mode) = prepare_websocket(&params);
    ws.on_upgrade(move |socket| handle_websocket(socket, client_id, state, params, binary_mode))
}

const PING_INTERVAL: std::time::Duration = std::time::Duration::from_secs(120);

struct ClientRegistration<'a> {
    state: &'a AppState,
    client_id: ClientId,
}

impl Drop for ClientRegistration<'_> {
    fn drop(&mut self) {
        cleanup_client(self.state, &self.client_id);
    }
}

async fn handle_websocket(
    mut socket: WebSocket,
    client_id: ClientId,
    state: Arc<AppState>,
    params: BitrixWsQuery,
    binary_mode: bool,
) {
    run_websocket(
        &mut socket,
        &state,
        client_id,
        params.channel_id.as_deref(),
        params.mid.as_deref(),
        binary_mode,
    )
    .await;
}

async fn run_websocket<S, E>(
    socket: &mut S,
    state: &AppState,
    client_id: ClientId,
    channel_id: Option<&str>,
    mid: Option<&str>,
    binary_mode: bool,
) where
    S: Stream<Item = Result<WsMessage, E>> + Sink<WsMessage, Error = E> + Unpin,
    E: fmt::Display,
{
    let channels = match parse_channel_ids(
        channel_id.unwrap_or_default(),
        ChannelParseOptions {
            verify_private: true,
            check_signatures: state.check_signatures,
        },
        &state.signature,
    ) {
        Ok(channels) => channels,
        Err(error) => {
            warn!(
                "WS rejected after upgrade: client_id={} error={}",
                client_id,
                error.body()
            );
            let _ = close_with_error(socket, &error).await;
            return;
        }
    };

    info!(
        "Bitrix WS connect: client_id={} channels={:?} binaryMode={}",
        client_id, channels, binary_mode
    );
    let public_id = channels.iter().find_map(|subscription| subscription.public);
    let context = RequestContext::untrusted(public_id);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<SharedMessage>();
    let registration = ClientRegistration {
        state,
        client_id: client_id.clone(),
    };
    register_client(state, &client_id, tx, channels.clone());

    let mid = mid.and_then(MessageId::parse_mid);
    if let Err(error) =
        replay_and_drain_pending(socket, state, &channels, mid, &mut rx, binary_mode).await
    {
        warn!(
            "WS replay send failed: client_id={} error={}",
            client_id, error
        );
        return;
    }

    let mut ping_interval =
        tokio::time::interval_at(tokio::time::Instant::now() + PING_INTERVAL, PING_INTERVAL);
    let mut active = true;

    loop {
        tokio::select! {
            biased;
            msg = rx.recv() => {
                let Some(msg) = msg else {
                    break;
                };
                if let Err(error) = send_outgoing_messages(socket, vec![msg], binary_mode).await {
                    warn!("WS send failed: client_id={} error={}", client_id, error);
                    break;
                }
            }
            msg = socket.next() => {
                match msg {
                    Some(Ok(WsMessage::Close(_))) | None => break,
                    Some(Ok(WsMessage::Binary(data))) if binary_mode => {
                        match process_client_request(state, &data, context).await {
                            Ok(Some(response)) => {
                                if let Err(error) = send_response(socket, response, binary_mode).await {
                                    warn!("WS command response send failed: client_id={} error={}", client_id, error);
                                    break;
                                }
                            }
                            Ok(None) => {}
                            Err(error) => {
                                warn!("WS command failed: client_id={} error={}", client_id, error.body());
                                let _ = close_with_error(socket, &error).await;
                                break;
                            }
                        }
                    }
                    Some(Ok(WsMessage::Ping(data))) => {
                        if let Err(error) = socket.send(WsMessage::Pong(data)).await {
                            warn!("WS pong send failed: client_id={} error={}", client_id, error);
                            break;
                        }
                    }
                    Some(Ok(WsMessage::Pong(_))) => {
                        active = true;
                    }
                    Some(Ok(_)) => {}
                    Some(Err(error)) => {
                        warn!("WS receive failed: client_id={} error={}", client_id, error);
                        break;
                    }
                }
            }
            _ = ping_interval.tick() => {
                if !active {
                    warn!("WS ping timeout: client_id={}", client_id);
                    break;
                }
                active = false;
                if let Err(error) = socket.send(WsMessage::Ping(vec![])).await {
                    warn!("WS ping send failed: client_id={} error={}", client_id, error);
                    break;
                }
            }
        }
    }

    drop(registration);
    info!("WS disconnect: client_id={}", client_id);
}

async fn replay_and_drain_pending<S, E>(
    socket: &mut S,
    state: &AppState,
    channels: &[ChannelSubscription],
    mid: Option<MessageId>,
    rx: &mut UnboundedReceiver<SharedMessage>,
    binary_mode: bool,
) -> Result<(), E>
where
    S: Sink<WsMessage, Error = E> + Unpin,
{
    let mut seen = std::collections::HashSet::new();
    if let Some(mid) = mid {
        let replay: Vec<_> = state
            .history
            .read()
            .await
            .after(mid)
            .into_iter()
            .filter(|message| message_targets_subscription(message, channels))
            .collect();
        seen.extend(replay.iter().map(|message| message.id));
        if !replay.is_empty() {
            send_outgoing_messages(socket, replay, binary_mode).await?;
        }
    }

    while let Ok(message) = rx.try_recv() {
        if mid.is_none_or(|mid| message.id > mid) && seen.insert(message.id) {
            send_outgoing_messages(socket, vec![message], binary_mode).await?;
        }
    }

    Ok(())
}

fn message_targets_subscription(message: &SharedMessage, channels: &[ChannelSubscription]) -> bool {
    message.receivers.iter().any(|receiver| {
        channels.iter().any(|subscription| {
            (receiver.is_private && receiver.id == subscription.private)
                || (!receiver.is_private && subscription.public == Some(receiver.id))
        })
    })
}

async fn send_outgoing_messages<S, E>(
    socket: &mut S,
    messages: Vec<SharedMessage>,
    binary_mode: bool,
) -> Result<(), E>
where
    S: Sink<WsMessage, Error = E> + Unpin,
{
    send_response(socket, outgoing_messages_response(messages), binary_mode).await
}

async fn send_response<S, E>(socket: &mut S, response: Response, binary_mode: bool) -> Result<(), E>
where
    S: Sink<WsMessage, Error = E> + Unpin,
{
    let message = if binary_mode {
        WsMessage::Binary(encode_binary(&response))
    } else {
        WsMessage::Text(encode_text(&response, Utc::now()))
    };
    socket.send(message).await
}

async fn close_with_error<S, E>(socket: &mut S, error: &ProtocolError) -> Result<(), E>
where
    S: Sink<WsMessage, Error = E> + Unpin,
{
    socket
        .send(WsMessage::Close(Some(CloseFrame {
            code: error.code(),
            reason: Cow::Owned(error.body()),
        })))
        .await
}

fn register_client(
    state: &AppState,
    client_id: &ClientId,
    sender: UnboundedSender<SharedMessage>,
    channels: Vec<ChannelSubscription>,
) {
    state
        .subscriptions
        .register_websocket(client_id.clone(), channels, sender);
}

fn cleanup_client(state: &AppState, client_id: &ClientId) {
    state.subscriptions.unregister(client_id);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::channel::ChannelId;
    use crate::message_id::MessageId;
    use crate::models::{Message, MessageSender, Receiver};
    use crate::proto::bitrix::{
        ChannelId as PbChannelId, ChannelStatsRequest, IncomingMessage as PbIncomingMessage,
        IncomingMessagesRequest, OutgoingMessage, Receiver as PbReceiver, Request as PbRequest,
        RequestBatch, ResponseBatch, Sender, SenderType, request, response,
    };
    use crate::settings::{General, History, Log, LongPoll, Security, Settings};
    use axum::extract::ws::{CloseFrame, Message as WsMessage};
    use futures_util::{Sink, Stream};
    use prost::Message as ProstMessage;
    use std::collections::VecDeque;
    use std::fmt;
    use std::pin::Pin;
    use std::task::{Context, Poll};
    use tokio::sync::mpsc;

    #[test]
    fn test_encode_message_protobuf() {
        let msg = Message {
            id: MessageId::parse_mid("17000000000000000000000001").unwrap(),
            receivers: vec![Receiver {
                id: ChannelId::from_hex("3c8264bab589b0de7174e7b0523a40db").unwrap(),
                is_private: true,
                signature: vec![],
            }],
            body: r#"{ "b": 2, "a": 1 }"#.to_string(),
            created: 1_700_000_001,
            expiry: 30,
            sender: MessageSender::Backend,
        };

        let response = outgoing_messages_response(vec![Arc::new(msg.clone())]);
        let bytes = encode_binary(&response);
        assert!(!bytes.is_empty());

        let batch = ResponseBatch::decode(&bytes[..]).unwrap();
        assert_eq!(batch.responses.len(), 1);

        if let Some(response::Command::OutgoingMessages(outgoing)) = &batch.responses[0].command {
            let message = &outgoing.messages[0];
            assert_eq!(message.id, msg.id.as_bytes());
            assert_eq!(message.body, r#"{ "b": 2, "a": 1 }"#);
            assert_eq!(message.created, 1_700_000_001);
            assert_eq!(message.expiry, 30);
            assert_eq!(
                message.sender.as_ref().unwrap().r#type,
                SenderType::Backend as i32
            );
        } else {
            panic!("Expected OutgoingMessages response");
        }
    }

    #[test]
    fn test_encode_message_protobuf_empty_body_and_client_sender() {
        let client_id = ChannelId::from_hex("3c8264bab589b0de7174e7b0523a40db").unwrap();
        let msg = Message {
            id: MessageId::parse_mid("17000000000000000000000002").unwrap(),
            receivers: vec![],
            body: String::new(),
            created: 1_700_000_002,
            expiry: 60,
            sender: MessageSender::Client(client_id),
        };

        let response = outgoing_messages_response(vec![Arc::new(msg.clone())]);
        let bytes = encode_binary(&response);
        let batch = ResponseBatch::decode(&bytes[..]).unwrap();

        if let Some(response::Command::OutgoingMessages(outgoing)) = &batch.responses[0].command {
            let message = &outgoing.messages[0];
            assert_eq!(message.body, "");
            assert_eq!(message.expiry, 60);
            let sender = message.sender.as_ref().unwrap();
            assert_eq!(sender.r#type, SenderType::Client as i32);
            assert_eq!(sender.id, client_id.as_bytes());
        } else {
            panic!("Expected OutgoingMessages response");
        }
    }

    const KEY: &str = "u9kqCo7qhKIQ8RML9xUGNmcZLVWmS8OsR2UN9jsZuaCY3aqPKGENRWmA36f9r47FHnqXlKuMvgsl0hnft7qCAN8iXHw94nHS4D6dxA07BX1lUjwuMJ0t73Z9wJY25Mpu";
    const PRIVATE: &str = "3c8264bab589b0de7174e7b0523a40db";
    const OTHER_PRIVATE: &str = "f0e5d42369441879d7e176c96cbbff2d";
    const PUBLIC: &str = "c18beb389c3e49131dbb2dde597df615";
    const PRIVATE_SIGNATURE: &str = "26f59cab4eab972ec7dacec39a4355a3d7627717";
    const PAIR_SIGNATURE: &str = "e4e4307e2c1485c9310f3a726c5af17ba380b828";
    const PUBLIC_SIGNATURE: &[u8] = &[
        0x95, 0xe7, 0x52, 0xaf, 0x8a, 0x6f, 0x9c, 0xac, 0xd5, 0xde, 0x99, 0x0f, 0x22, 0x63, 0x6d,
        0x46, 0x05, 0x8f, 0x52, 0x1e,
    ];
    const MID_0: &str = "00000000000000000000000000";
    const MID_1: &str = "17000000000000000000000001";
    const MID_2: &str = "17000000000000000000000002";
    const MID_3: &str = "17000000000000000000000003";

    #[derive(Debug)]
    struct TestSocketError;

    impl fmt::Display for TestSocketError {
        fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str("test socket error")
        }
    }

    impl std::error::Error for TestSocketError {}

    #[derive(Default)]
    struct TestSocket {
        incoming: VecDeque<Result<WsMessage, TestSocketError>>,
        sent: Vec<WsMessage>,
        send_attempts: usize,
        fail_send_at: Option<usize>,
    }

    impl TestSocket {
        fn with_incoming(incoming: Vec<Result<WsMessage, TestSocketError>>) -> Self {
            Self {
                incoming: incoming.into(),
                ..Self::default()
            }
        }

        fn failing_send(mut self, attempt: usize) -> Self {
            self.fail_send_at = Some(attempt);
            self
        }
    }

    impl Stream for TestSocket {
        type Item = Result<WsMessage, TestSocketError>;

        fn poll_next(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
            Poll::Ready(self.incoming.pop_front())
        }
    }

    impl Sink<WsMessage> for TestSocket {
        type Error = TestSocketError;

        fn poll_ready(
            mut self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
        ) -> Poll<Result<(), Self::Error>> {
            let attempt = self.send_attempts;
            self.send_attempts += 1;
            if self.fail_send_at == Some(attempt) {
                Poll::Ready(Err(TestSocketError))
            } else {
                Poll::Ready(Ok(()))
            }
        }

        fn start_send(mut self: Pin<&mut Self>, item: WsMessage) -> Result<(), Self::Error> {
            self.sent.push(item);
            Ok(())
        }

        fn poll_flush(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
        ) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }

        fn poll_close(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
        ) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }
    }

    fn state(security_enabled: bool) -> Arc<AppState> {
        AppState::new(&Settings {
            security: Security {
                enabled: security_enabled,
                key: KEY.to_string(),
            },
            log: Log {
                level: "warn".to_string(),
            },
            history: History {
                max_length: 20,
                max_ttl: 600,
            },
            general: General {
                port: 9099,
                workers: 1,
                max_payload_size: 1_048_576,
            },
            long_poll: LongPoll { timeout_secs: 1 },
        })
    }

    fn channel(value: &str) -> ChannelId {
        ChannelId::from_hex(value).unwrap()
    }

    fn subscription() -> ChannelSubscription {
        ChannelSubscription {
            private: channel(PRIVATE),
            public: Some(channel(PUBLIC)),
        }
    }

    fn signed_channels() -> String {
        format!("{OTHER_PRIVATE}.{PRIVATE_SIGNATURE}/{PRIVATE}:{PUBLIC}.{PAIR_SIGNATURE}")
    }

    fn message(mid: &str, body: &str) -> SharedMessage {
        Arc::new(Message {
            id: MessageId::parse_mid(mid).unwrap(),
            receivers: vec![Receiver {
                id: channel(PRIVATE),
                is_private: true,
                signature: vec![],
            }],
            body: body.to_string(),
            created: Utc::now().timestamp() as u32,
            expiry: 60,
            sender: MessageSender::Backend,
        })
    }

    async fn store(state: &AppState, messages: Vec<SharedMessage>) {
        let mut history = state.history.write().await;
        for message in messages {
            history.push(message);
        }
    }

    fn encode_command(command: request::Command) -> Vec<u8> {
        RequestBatch {
            requests: vec![PbRequest {
                command: Some(command),
            }],
        }
        .encode_to_vec()
    }

    fn public_receiver() -> PbReceiver {
        PbReceiver {
            id: channel(PUBLIC).as_bytes().to_vec(),
            is_private: false,
            signature: PUBLIC_SIGNATURE.to_vec(),
        }
    }

    fn incoming_data(receiver: PbReceiver, body: &str) -> Vec<u8> {
        encode_command(request::Command::IncomingMessages(
            IncomingMessagesRequest {
                messages: vec![PbIncomingMessage {
                    receivers: vec![receiver],
                    sender: Some(Sender {
                        r#type: SenderType::Backend as i32,
                        id: channel(OTHER_PRIVATE).as_bytes().to_vec(),
                    }),
                    body: body.to_string(),
                    expiry: 30,
                    r#type: "test".to_string(),
                }],
            },
        ))
    }

    fn stats_data() -> Vec<u8> {
        encode_command(request::Command::ChannelStats(ChannelStatsRequest {
            channels: vec![PbChannelId {
                id: channel(PUBLIC).as_bytes().to_vec(),
                is_private: false,
                signature: PUBLIC_SIGNATURE.to_vec(),
            }],
        }))
    }

    fn binary_socket(data: Vec<u8>) -> TestSocket {
        TestSocket::with_incoming(vec![
            Ok(WsMessage::Binary(data)),
            Ok(WsMessage::Close(None)),
        ])
    }

    fn sent_outgoing(sent: &[WsMessage]) -> Vec<OutgoingMessage> {
        let mut messages = Vec::new();
        for frame in sent {
            let WsMessage::Binary(data) = frame else {
                panic!("Expected binary outgoing frame, got {frame:?}");
            };
            let batch = ResponseBatch::decode(&data[..]).unwrap();
            assert_eq!(batch.responses.len(), 1);
            let Some(response::Command::OutgoingMessages(outgoing)) = &batch.responses[0].command
            else {
                panic!("Expected OutgoingMessages response");
            };
            messages.extend(outgoing.messages.clone());
        }
        messages
    }

    fn sent_text_bodies(sent: &[WsMessage]) -> Vec<String> {
        sent.iter()
            .map(|frame| {
                let WsMessage::Text(text) = frame else {
                    panic!("Expected text outgoing frame, got {frame:?}");
                };
                text.clone()
            })
            .collect()
    }

    fn only_close(sent: &[WsMessage]) -> (u16, String) {
        assert_eq!(sent.len(), 1, "unexpected frames: {sent:?}");
        let WsMessage::Close(Some(CloseFrame { code, reason })) = &sent[0] else {
            panic!("Expected close frame, got {:?}", sent[0]);
        };
        (*code, reason.to_string())
    }

    fn assert_cleanup(state: &AppState, _client_id: &str) {
        assert_eq!(state.subscriptions.websocket_count(), 0);
        assert_eq!(state.subscriptions.total_channels(), 0);
        assert!(!state.subscriptions.is_online(channel(PRIVATE), true));
        assert!(!state.subscriptions.is_online(channel(PUBLIC), false));
    }

    #[tokio::test]
    async fn valid_mid_replays_strictly_newer_messages_parsed_in_expected_mode() {
        for binary_mode in [true, false] {
            let state = state(false);
            store(
                &state,
                vec![
                    message(MID_1, "one"),
                    message(MID_2, "two"),
                    message(MID_3, "three"),
                ],
            )
            .await;
            let mut socket = TestSocket::default();

            run_websocket(
                &mut socket,
                &state,
                "replay-client".to_string(),
                Some(PRIVATE),
                Some(MID_1),
                binary_mode,
            )
            .await;

            if binary_mode {
                let outgoing = sent_outgoing(&socket.sent);
                assert_eq!(outgoing.len(), 2);
                assert_eq!(outgoing[0].body, "two");
                assert_eq!(outgoing[1].body, "three");
                assert_eq!(hex::encode(&outgoing[0].id), MID_2);
                assert_eq!(hex::encode(&outgoing[1].id), MID_3);
            } else {
                let text = sent_text_bodies(&socket.sent);
                assert_eq!(text.len(), 1);
                assert!(!text[0].contains(MID_1));
                assert!(text[0].contains(MID_2));
                assert!(text[0].contains(MID_3));
                assert_eq!(text[0].matches("#!NGINXNMS!#").count(), 2);
            }
            assert_cleanup(&state, "replay-client");
        }
    }

    #[tokio::test]
    async fn no_mid_does_not_replay_history() {
        for mid in [None, Some("invalid-mid")] {
            let state = state(false);
            store(&state, vec![message(MID_1, "old")]).await;
            let mut socket = TestSocket::default();

            run_websocket(
                &mut socket,
                &state,
                "no-replay-client".to_string(),
                Some(PRIVATE),
                mid,
                true,
            )
            .await;

            assert!(
                socket.sent.is_empty(),
                "unexpected replay: {:?}",
                socket.sent
            );
            assert_cleanup(&state, "no-replay-client");
        }
    }

    #[tokio::test]
    async fn incoming_binary_client_publish_uses_client_sender() {
        let state = state(true);
        let mut socket = binary_socket(incoming_data(public_receiver(), "from ws client"));

        run_websocket(
            &mut socket,
            &state,
            "publish-client".to_string(),
            Some(&signed_channels()),
            None,
            true,
        )
        .await;

        let outgoing = sent_outgoing(&socket.sent);
        assert_eq!(outgoing.len(), 1);
        assert_eq!(outgoing[0].body, "from ws client");
        let sender = outgoing[0].sender.as_ref().unwrap();
        assert_eq!(sender.r#type, SenderType::Client as i32);
        assert_eq!(sender.id, channel(PUBLIC).as_bytes());
        assert_eq!(state.history.read().await.len(), 1);
        assert_cleanup(&state, "publish-client");
    }

    #[tokio::test]
    async fn incoming_binary_channel_stats_returns_response() {
        let state = state(true);
        let mut socket = binary_socket(stats_data());

        run_websocket(
            &mut socket,
            &state,
            "stats-client".to_string(),
            Some(&signed_channels()),
            None,
            true,
        )
        .await;

        assert_eq!(socket.sent.len(), 1);
        let WsMessage::Binary(data) = &socket.sent[0] else {
            panic!("Expected binary ChannelStats response");
        };
        let batch = ResponseBatch::decode(&data[..]).unwrap();
        let Some(response::Command::ChannelStats(stats)) = &batch.responses[0].command else {
            panic!("Expected ChannelStats response");
        };
        assert_eq!(stats.channels.len(), 1);
        assert_eq!(stats.channels[0].id, channel(PUBLIC).as_bytes());
        assert!(stats.channels[0].is_online);
        assert_cleanup(&state, "stats-client");
    }

    #[tokio::test]
    async fn invalid_binary_closes_4013() {
        let state = state(true);
        let mut socket = binary_socket(vec![0xff, 0xfe, 0xfd]);

        run_websocket(
            &mut socket,
            &state,
            "invalid-command-client".to_string(),
            Some(&signed_channels()),
            None,
            true,
        )
        .await;

        assert_eq!(
            only_close(&socket.sent),
            (4013, "4013: Wrong Request Data.".to_string())
        );
        assert_cleanup(&state, "invalid-command-client");
    }

    #[tokio::test]
    async fn private_or_unsigned_untrusted_publish_closes_4020_or_4021() {
        for (receiver, expected) in [
            (
                PbReceiver {
                    id: channel(PRIVATE).as_bytes().to_vec(),
                    is_private: true,
                    signature: vec![],
                },
                (4020, "4020: Private channel is not allowed."),
            ),
            (
                PbReceiver {
                    id: channel(PUBLIC).as_bytes().to_vec(),
                    is_private: false,
                    signature: vec![],
                },
                (4021, "4021: Channel has an invalid signature."),
            ),
        ] {
            let state = state(true);
            let mut socket = binary_socket(incoming_data(receiver, "forbidden"));

            run_websocket(
                &mut socket,
                &state,
                "forbidden-client".to_string(),
                Some(&signed_channels()),
                None,
                true,
            )
            .await;

            let close = only_close(&socket.sent);
            assert_eq!(close, (expected.0, expected.1.to_string()));
            assert_eq!(state.history.read().await.len(), 0);
            assert_cleanup(&state, "forbidden-client");
        }
    }

    #[tokio::test]
    async fn invalid_subscription_closes_4010() {
        let state = state(true);
        let mut socket = TestSocket::default();

        run_websocket(
            &mut socket,
            &state,
            "invalid-subscription-client".to_string(),
            Some("invalid"),
            None,
            true,
        )
        .await;

        assert_eq!(
            only_close(&socket.sent),
            (4010, "4010: Wrong Channel Id.".to_string())
        );
        assert_cleanup(&state, "invalid-subscription-client");
    }

    #[tokio::test]
    async fn live_message_during_replay_is_sent_once() {
        for binary_mode in [true, false] {
            let state = state(false);
            let first = message(MID_1, "A");
            let second = message(MID_2, "B");
            let third = message(MID_3, "C");
            store(&state, vec![Arc::clone(&first), Arc::clone(&second)]).await;
            let (tx, mut rx) = mpsc::unbounded_channel();
            tx.send(Arc::clone(&second)).unwrap();
            tx.send(Arc::clone(&third)).unwrap();
            let mut socket = TestSocket::default();

            replay_and_drain_pending(
                &mut socket,
                &state,
                &[subscription()],
                MessageId::parse_mid(MID_0),
                &mut rx,
                binary_mode,
            )
            .await
            .unwrap();

            if binary_mode {
                let outgoing = sent_outgoing(&socket.sent);
                assert_eq!(
                    outgoing
                        .iter()
                        .map(|message| message.body.as_str())
                        .collect::<Vec<_>>(),
                    vec!["A", "B", "C"]
                );
            } else {
                let text = sent_text_bodies(&socket.sent).join("");
                let a = text.find("\"text\":A").unwrap();
                let b = text.find("\"text\":B").unwrap();
                let c = text.find("\"text\":C").unwrap();
                assert!(a < b && b < c);
                assert_eq!(text.matches("\"text\":A").count(), 1);
                assert_eq!(text.matches("\"text\":B").count(), 1);
                assert_eq!(text.matches("\"text\":C").count(), 1);
            }
        }
    }

    #[tokio::test]
    async fn out_of_order_live_messages_are_not_dropped() {
        let state = state(false);
        let (tx, mut rx) = mpsc::unbounded_channel();
        tx.send(message(MID_3, "higher first")).unwrap();
        tx.send(message(MID_2, "lower second")).unwrap();
        let mut socket = TestSocket::default();

        replay_and_drain_pending(&mut socket, &state, &[subscription()], None, &mut rx, true)
            .await
            .unwrap();

        let outgoing = sent_outgoing(&socket.sent);
        assert_eq!(
            outgoing
                .iter()
                .map(|message| message.body.as_str())
                .collect::<Vec<_>>(),
            vec!["higher first", "lower second"]
        );
    }

    #[tokio::test]
    async fn cleanup_runs_on_send_receive_command_and_close_errors() {
        let send_state = state(false);
        store(&send_state, vec![message(MID_1, "replay")]).await;
        let mut send_failure = TestSocket::default().failing_send(0);
        run_websocket(
            &mut send_failure,
            &send_state,
            "send-failure".to_string(),
            Some(PRIVATE),
            Some(MID_0),
            true,
        )
        .await;
        assert_cleanup(&send_state, "send-failure");

        let receive_state = state(false);
        let mut receive_failure = TestSocket::with_incoming(vec![Err(TestSocketError)]);
        run_websocket(
            &mut receive_failure,
            &receive_state,
            "receive-failure".to_string(),
            Some(PRIVATE),
            None,
            true,
        )
        .await;
        assert_cleanup(&receive_state, "receive-failure");

        let command_state = state(true);
        let mut command_error = binary_socket(vec![0xff]);
        run_websocket(
            &mut command_error,
            &command_state,
            "command-error".to_string(),
            Some(&signed_channels()),
            None,
            true,
        )
        .await;
        assert_cleanup(&command_state, "command-error");

        let close_send_state = state(true);
        let mut close_send_failure =
            TestSocket::with_incoming(vec![Ok(WsMessage::Binary(vec![0xff]))]).failing_send(0);
        run_websocket(
            &mut close_send_failure,
            &close_send_state,
            "close-send-failure".to_string(),
            Some(&signed_channels()),
            None,
            true,
        )
        .await;
        assert_cleanup(&close_send_state, "close-send-failure");

        let close_state = state(false);
        let mut peer_close = TestSocket::with_incoming(vec![Ok(WsMessage::Close(None))]);
        run_websocket(
            &mut peer_close,
            &close_state,
            "peer-close".to_string(),
            Some(PRIVATE),
            None,
            true,
        )
        .await;
        assert_cleanup(&close_state, "peer-close");
    }

    #[tokio::test]
    async fn nonbinary_ignores_binary_commands_and_ping_still_receives_pong() {
        let state = state(true);
        let mut socket = TestSocket::with_incoming(vec![
            Ok(WsMessage::Binary(vec![0xff])),
            Ok(WsMessage::Ping(vec![1, 2, 3])),
            Ok(WsMessage::Close(None)),
        ]);

        run_websocket(
            &mut socket,
            &state,
            "text-client".to_string(),
            Some(&signed_channels()),
            None,
            false,
        )
        .await;

        assert_eq!(socket.sent, vec![WsMessage::Pong(vec![1, 2, 3])]);
        assert_cleanup(&state, "text-client");
    }
}
