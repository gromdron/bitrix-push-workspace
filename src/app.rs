use std::sync::Arc;

use axum::{
    Router,
    body::Body,
    extract::{DefaultBodyLimit, OriginalUri, Query, State, ws::WebSocketUpgrade},
    http::{StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};

use crate::handlers::{
    bitrix_long_poll_handler, bitrix_ws_handler, get_pub_stats, get_stats, push_handler,
    rest_handler,
};
use crate::models::{BitrixLongPollQuery, BitrixWsQuery};
use crate::state::AppState;

pub fn build_router(state: Arc<AppState>) -> Router {
    let max_payload_size = state.max_payload_size;
    Router::new()
        .route("/bitrix/pub/", get(get_pub_stats).post(push_handler))
        .route("/bitrix/rest/", post(rest_handler))
        .route("/server-stat/", get(get_stats))
        .route("/bitrix/subws/", get(bitrix_ws_handler))
        .route("/bitrix/sub/", get(bitrix_sub_handler).options(options_sub))
        .layer(DefaultBodyLimit::max(max_payload_size))
        .with_state(state)
}

async fn bitrix_sub_handler(
    State(state): State<Arc<AppState>>,
    Query(query): Query<BitrixLongPollQuery>,
    uri: OriginalUri,
    ws: Option<WebSocketUpgrade>,
) -> Response {
    match ws {
        Some(ws) => bitrix_ws_handler(
            Query(BitrixWsQuery {
                channel_id: query.channel_id,
                binary_mode: query.binary_mode,
                mid: query.mid,
            }),
            ws,
            State(state),
        )
        .await
        .into_response(),
        None => bitrix_long_poll_handler(Query(query), State(state), uri).await,
    }
}

async fn options_sub() -> Response {
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/plain")
        .header(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*")
        .header(
            header::ACCESS_CONTROL_ALLOW_METHODS,
            "POST, GET, DELETE, OPTIONS",
        )
        .header(
            header::ACCESS_CONTROL_ALLOW_HEADERS,
            "If-Modified-Since, If-None-Match",
        )
        .body(Body::empty())
        .expect("static CORS response headers are valid")
}

#[cfg(test)]
mod http_compatibility {
    use std::sync::Arc;

    use axum::body::Body;
    use axum::http::{HeaderMap, Method, Request, StatusCode, header};
    use bytes::Bytes;
    use http_body_util::BodyExt;
    use prost::Message as ProstMessage;
    use tokio::sync::broadcast::error::TryRecvError;
    use tower::ServiceExt;

    use crate::app::build_router;
    use crate::channel::{ChannelId, ChannelSubscription};
    use crate::message_id::MessageId;
    use crate::models::MessageSender;
    use crate::proto::bitrix::{
        ChannelId as PbChannelId, ChannelStatsRequest, ChannelStatsResponse,
        IncomingMessage as PbIncomingMessage, IncomingMessagesRequest, Receiver as PbReceiver,
        Request as PbRequest, RequestBatch, ResponseBatch, Sender, SenderType, request, response,
    };
    use crate::settings::{General, History, Log, LongPoll, Security, Settings};
    use crate::state::AppState;

    const KEY: &str = "u9kqCo7qhKIQ8RML9xUGNmcZLVWmS8OsR2UN9jsZuaCY3aqPKGENRWmA36f9r47FHnqXlKuMvgsl0hnft7qCAN8iXHw94nHS4D6dxA07BX1lUjwuMJ0t73Z9wJY25Mpu";
    const PRIVATE: &str = "3c8264bab589b0de7174e7b0523a40db";
    const OTHER_PRIVATE: &str = "f0e5d42369441879d7e176c96cbbff2d";
    const PUBLIC: &str = "c18beb389c3e49131dbb2dde597df615";
    const PAIR_SIGNATURE: &str = "e4e4307e2c1485c9310f3a726c5af17ba380b828";
    const PUBLIC_SIGNATURE: &[u8] = &[
        0x95, 0xe7, 0x52, 0xaf, 0x8a, 0x6f, 0x9c, 0xac, 0xd5, 0xde, 0x99, 0x0f, 0x22, 0x63, 0x6d,
        0x46, 0x05, 0x8f, 0x52, 0x1e,
    ];

    struct TestResponse {
        status: StatusCode,
        headers: HeaderMap,
        body: Bytes,
    }

    fn make_state(check_signatures: bool) -> Arc<AppState> {
        make_state_with_payload_limit(check_signatures, 1_048_576)
    }

    fn make_state_with_payload_limit(
        check_signatures: bool,
        max_payload_size: usize,
    ) -> Arc<AppState> {
        AppState::new(&Settings {
            security: Security {
                enabled: check_signatures,
                key: KEY.to_string(),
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
                max_payload_size,
            },
            long_poll: LongPoll { timeout_secs: 1 },
        })
    }

    fn channel(value: &str) -> ChannelId {
        ChannelId::from_hex(value).unwrap()
    }

    fn request(method: Method, uri: impl Into<String>, body: impl Into<Body>) -> Request<Body> {
        Request::builder()
            .method(method)
            .uri(uri.into())
            .body(body.into())
            .unwrap()
    }

    fn post(uri: impl Into<String>, body: impl Into<Body>) -> Request<Body> {
        request(Method::POST, uri, body)
    }

    async fn send(state: Arc<AppState>, request: Request<Body>) -> TestResponse {
        let response = build_router(state).oneshot(request).await.unwrap();
        let status = response.status();
        let headers = response.headers().clone();
        let body = response.into_body().collect().await.unwrap().to_bytes();
        TestResponse {
            status,
            headers,
            body,
        }
    }

    fn pair_subscription() -> String {
        format!("{PRIVATE}:{PUBLIC}.{PAIR_SIGNATURE}")
    }

    fn pb_public_channel() -> PbChannelId {
        PbChannelId {
            id: channel(PUBLIC).as_bytes().to_vec(),
            is_private: false,
            signature: PUBLIC_SIGNATURE.to_vec(),
        }
    }

    fn pb_private_receiver() -> PbReceiver {
        PbReceiver {
            id: channel(PRIVATE).as_bytes().to_vec(),
            is_private: true,
            signature: vec![1, 2, 3],
        }
    }

    fn pb_public_receiver() -> PbReceiver {
        PbReceiver {
            id: channel(PUBLIC).as_bytes().to_vec(),
            is_private: false,
            signature: PUBLIC_SIGNATURE.to_vec(),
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

    fn stats_data(channels: Vec<PbChannelId>) -> Vec<u8> {
        encode_command(request::Command::ChannelStats(ChannelStatsRequest {
            channels,
        }))
    }

    fn assert_success_headers(response: &TestResponse, content_type: &str) {
        assert_eq!(
            response.headers.get(header::CONTENT_TYPE).unwrap(),
            content_type
        );
        assert_eq!(
            response
                .headers
                .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
                .unwrap(),
            "*"
        );
    }

    fn decode_channel_stats(body: &[u8]) -> ChannelStatsResponse {
        let batch = ResponseBatch::decode(body).unwrap();
        assert_eq!(batch.responses.len(), 1);
        let Some(response::Command::ChannelStats(stats)) = &batch.responses[0].command else {
            panic!("Expected ChannelStats response");
        };
        stats.clone()
    }

    #[tokio::test]
    async fn plain_publish_uses_raw_body_channels_and_message_expiry() {
        let state = make_state(true);
        let mut live = state.message_tx.subscribe();
        let raw_body = r#"{ "z" : 1,  "a" : [ 3, 2, 1 ] }"#;
        let mut request = post(
            format!("/bitrix/pub/?CHANNEL_ID={}", pair_subscription()),
            raw_body,
        );
        request
            .headers_mut()
            .insert("message-expiry", "45".parse().unwrap());

        let response = send(Arc::clone(&state), request).await;

        assert_eq!(response.status, StatusCode::OK);
        assert!(response.body.is_empty());
        assert_success_headers(&response, "text/plain");
        let published = live.try_recv().unwrap();
        assert_eq!(published.body, raw_body);
        assert_eq!(published.expiry, 45);
        assert!(matches!(published.sender, MessageSender::Backend));
        assert_eq!(published.receivers.len(), 2);
        assert_eq!(published.receivers[0].id, channel(PRIVATE));
        assert!(published.receivers[0].is_private);
        assert_eq!(published.receivers[1].id, channel(PUBLIC));
        assert!(!published.receivers[1].is_private);
        let history = state.history.read().await;
        let messages = history.after(MessageId::parse_mid("00000000000000000000000000").unwrap());
        assert_eq!(messages.len(), 1);
        assert!(Arc::ptr_eq(&published, &messages[0]));
    }

    #[tokio::test]
    async fn plain_empty_body_and_invalid_channels_return_200_without_publication() {
        for (channel_query, body) in [
            (Some(PRIVATE.to_string()), ""),
            (Some("not-a-channel".to_string()), "not published"),
            (None, "not published"),
        ] {
            let state = make_state(true);
            let mut live = state.message_tx.subscribe();
            let uri = match channel_query {
                Some(channels) => format!("/bitrix/pub/?CHANNEL_ID={channels}"),
                None => "/bitrix/pub/".to_string(),
            };
            let mut request = post(uri, body);
            request
                .headers_mut()
                .insert("message-expiry", "30".parse().unwrap());

            let response = send(Arc::clone(&state), request).await;

            assert_eq!(response.status, StatusCode::OK);
            assert!(response.body.is_empty());
            assert_success_headers(&response, "text/plain");
            assert_eq!(live.try_recv().unwrap_err(), TryRecvError::Empty);
            assert_eq!(state.history.read().await.len(), 0);
        }
    }

    #[tokio::test]
    async fn trusted_binary_incoming_returns_empty_200() {
        let state = make_state(true);
        let mut live = state.message_tx.subscribe();
        let raw_body = r#"{ "raw" : true }"#;
        let response = send(
            Arc::clone(&state),
            post(
                "/bitrix/pub/?binaryMode=true&testKey=official",
                incoming_data(pb_private_receiver(), raw_body),
            ),
        )
        .await;

        assert_eq!(response.status, StatusCode::OK);
        assert!(response.body.is_empty());
        assert_success_headers(&response, "text/plain");
        let published = live.try_recv().unwrap();
        assert_eq!(published.body, raw_body);
        assert_eq!(published.expiry, 30);
        assert!(matches!(published.sender, MessageSender::Backend));
    }

    #[tokio::test]
    async fn publication_body_above_one_mib_is_rejected() {
        let state = make_state(true);
        let body = incoming_data(pb_private_receiver(), &"a".repeat(1_500_000));

        let response = send(state, post("/bitrix/pub/?binaryMode=true", body)).await;

        assert_eq!(response.status, StatusCode::PAYLOAD_TOO_LARGE);
    }

    #[tokio::test]
    async fn publication_body_limit_is_configurable() {
        let state = make_state_with_payload_limit(true, 1024);
        let body = incoming_data(pb_private_receiver(), &"a".repeat(2048));

        let response = send(state, post("/bitrix/pub/?binaryMode=true", body)).await;

        assert_eq!(response.status, StatusCode::PAYLOAD_TOO_LARGE);
    }

    #[tokio::test]
    async fn trusted_binary_channel_stats_returns_octet_stream_response_batch() {
        let state = make_state(true);
        state.subscriptions.register(
            "online".to_string(),
            vec![ChannelSubscription {
                private: channel(PRIVATE),
                public: None,
            }],
        );
        let requested = vec![
            PbChannelId {
                id: channel(PRIVATE).as_bytes().to_vec(),
                is_private: true,
                signature: vec![],
            },
            PbChannelId {
                id: channel(OTHER_PRIVATE).as_bytes().to_vec(),
                is_private: true,
                signature: vec![],
            },
        ];

        let response = send(
            state,
            post("/bitrix/pub/?binaryMode=true", stats_data(requested)),
        )
        .await;

        assert_eq!(response.status, StatusCode::OK);
        assert_success_headers(&response, "application/octet-stream");
        let stats = decode_channel_stats(&response.body).channels;
        assert_eq!(stats.len(), 2);
        assert_eq!(stats[0].id, channel(PRIVATE).as_bytes());
        assert!(stats[0].is_private);
        assert!(stats[0].is_online);
        assert_eq!(stats[1].id, channel(OTHER_PRIVATE).as_bytes());
        assert!(!stats[1].is_online);
    }

    #[tokio::test]
    async fn rest_channel_stats_returns_binary_and_client_publication_uses_client_sender() {
        let state = make_state(true);
        state.subscriptions.register(
            "online".to_string(),
            vec![ChannelSubscription {
                private: channel(PRIVATE),
                public: Some(channel(PUBLIC)),
            }],
        );
        let rest_uri = format!("/bitrix/rest/?CHANNEL_ID={}", pair_subscription());

        let stats_response = send(
            Arc::clone(&state),
            post(&rest_uri, stats_data(vec![pb_public_channel()])),
        )
        .await;

        assert_eq!(stats_response.status, StatusCode::OK);
        assert_success_headers(&stats_response, "application/octet-stream");
        let stats = decode_channel_stats(&stats_response.body).channels;
        assert_eq!(stats.len(), 1);
        assert_eq!(stats[0].id, channel(PUBLIC).as_bytes());
        assert!(!stats[0].is_private);
        assert!(stats[0].is_online);

        let mut live = state.message_tx.subscribe();
        let publication_response = send(
            Arc::clone(&state),
            post(
                &rest_uri,
                incoming_data(pb_public_receiver(), "from client"),
            ),
        )
        .await;

        assert_eq!(publication_response.status, StatusCode::OK);
        assert!(publication_response.body.is_empty());
        assert_success_headers(&publication_response, "text/plain");
        let published = live.try_recv().unwrap();
        assert_eq!(published.body, "from client");
        assert!(matches!(
            published.sender,
            MessageSender::Client(id) if id == channel(PUBLIC)
        ));
        assert_eq!(published.receivers[0].id, channel(PUBLIC));
        assert!(!published.receivers[0].is_private);
    }

    #[tokio::test]
    async fn rest_uses_public_id_from_second_subscription_for_stats_and_sender() {
        let state = make_state(true);
        state.subscriptions.register(
            "online".to_string(),
            vec![ChannelSubscription {
                private: channel(PRIVATE),
                public: Some(channel(PUBLIC)),
            }],
        );
        let rest_uri = format!(
            "/bitrix/rest/?CHANNEL_ID={OTHER_PRIVATE}.26f59cab4eab972ec7dacec39a4355a3d7627717/{PRIVATE}:{PUBLIC}.{PAIR_SIGNATURE}"
        );

        let stats_response = send(
            Arc::clone(&state),
            post(&rest_uri, stats_data(vec![pb_public_channel()])),
        )
        .await;

        assert_eq!(stats_response.status, StatusCode::OK);
        let stats = decode_channel_stats(&stats_response.body).channels;
        assert_eq!(stats.len(), 1);
        assert_eq!(stats[0].id, channel(PUBLIC).as_bytes());
        assert!(stats[0].is_online);

        let mut live = state.message_tx.subscribe();
        let publication_response = send(
            Arc::clone(&state),
            post(
                &rest_uri,
                incoming_data(pb_public_receiver(), "from second subscription"),
            ),
        )
        .await;

        assert_eq!(publication_response.status, StatusCode::OK);
        assert!(publication_response.body.is_empty());
        assert_success_headers(&publication_response, "text/plain");
        let published = live.try_recv().unwrap();
        assert_eq!(published.body, "from second subscription");
        assert!(matches!(
            published.sender,
            MessageSender::Client(id) if id == channel(PUBLIC)
        ));
    }

    #[tokio::test]
    async fn get_pub_returns_infos_not_server_stats() {
        let state = make_state(true);
        state.subscriptions.register(
            "online".to_string(),
            vec![ChannelSubscription {
                private: channel(PRIVATE),
                public: None,
            }],
        );

        let response = send(
            Arc::clone(&state),
            request(
                Method::GET,
                format!("/bitrix/pub/?CHANNEL_ID={PRIVATE}/{OTHER_PRIVATE}"),
                Body::empty(),
            ),
        )
        .await;

        assert_eq!(response.status, StatusCode::OK);
        assert_success_headers(&response, "text/plain");
        assert_eq!(
            response.body,
            Bytes::from(format!(
                r#"{{"infos":[{{"channel":"{PRIVATE}","subscribers":1}}]}}"#
            ))
        );

        let server_stats = send(state, request(Method::GET, "/server-stat/", Body::empty())).await;
        assert_eq!(server_stats.status, StatusCode::OK);
        let json: serde_json::Value = serde_json::from_slice(&server_stats.body).unwrap();
        assert!(json.get("now_time").is_some());
        assert!(json.get("infos").is_none());
    }

    #[tokio::test]
    async fn options_sub_returns_original_cors_headers() {
        let response = send(
            make_state(false),
            request(Method::OPTIONS, "/bitrix/sub/", Body::empty()),
        )
        .await;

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
        assert_eq!(
            response
                .headers
                .get(header::ACCESS_CONTROL_ALLOW_METHODS)
                .unwrap(),
            "POST, GET, DELETE, OPTIONS"
        );
        assert_eq!(
            response
                .headers
                .get(header::ACCESS_CONTROL_ALLOW_HEADERS)
                .unwrap(),
            "If-Modified-Since, If-None-Match"
        );
        assert!(response.body.is_empty());
    }

    #[tokio::test]
    async fn query_parsing_matches_bitrix_flags() {
        for binary_mode in [None, Some("1")] {
            let state = make_state(false);
            let mut uri = format!("/bitrix/pub/?CHANNEL_ID={PRIVATE}&testKey=official");
            if let Some(value) = binary_mode {
                uri.push_str("&binaryMode=");
                uri.push_str(value);
            }
            let mut request = post(uri, "plain raw body");
            request
                .headers_mut()
                .insert("message-expiry", "30".parse().unwrap());

            let response = send(Arc::clone(&state), request).await;

            assert_eq!(response.status, StatusCode::OK);
            let history = state.history.read().await;
            let messages =
                history.after(MessageId::parse_mid("00000000000000000000000000").unwrap());
            assert_eq!(messages.len(), 1);
            assert_eq!(messages[0].body, "plain raw body");
        }

        let state = make_state(false);
        let response = send(
            Arc::clone(&state),
            post(
                format!("/bitrix/pub/?CHANNEL_ID={PRIVATE}&testKey=official&binaryMode=true"),
                "plain raw body",
            ),
        )
        .await;
        assert_eq!(response.status, StatusCode::BAD_REQUEST);
        assert_eq!(
            response.body,
            Bytes::from_static(b"4013: Wrong Request Data.")
        );
        assert_eq!(state.history.read().await.len(), 0);
    }

    #[tokio::test]
    async fn websocket_upgrade_on_sub_uses_websocket_protocol() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, build_router(make_state(true)))
                .await
                .unwrap();
        });
        let mut stream = tokio::net::TcpStream::connect(address).await.unwrap();
        let handshake = format!(
            "GET /bitrix/sub/?CHANNEL_ID={}&binaryMode=true HTTP/1.1\r\n\
             Host: {address}\r\n\
             Connection: Upgrade\r\n\
             Upgrade: websocket\r\n\
             Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
             Sec-WebSocket-Version: 13\r\n\r\n",
            pair_subscription()
        );
        stream.write_all(handshake.as_bytes()).await.unwrap();

        let mut buffer = vec![0; 1024];
        let read =
            tokio::time::timeout(std::time::Duration::from_secs(3), stream.read(&mut buffer))
                .await
                .unwrap()
                .unwrap();
        server.abort();

        let response = String::from_utf8_lossy(&buffer[..read]);
        assert!(response.starts_with("HTTP/1.1 101"), "{response}");
    }

    #[tokio::test(start_paused = true)]
    async fn legacy_json_fields_and_last_seen_are_absent() {
        let state = make_state(false);
        let legacy_body =
            r#"{"CHANNEL_ID":["3c8264bab589b0de7174e7b0523a40db"],"message":"legacy","expiry":30}"#;
        let response = send(Arc::clone(&state), post("/bitrix/pub/", legacy_body)).await;
        assert_eq!(response.status, StatusCode::OK);
        assert_eq!(state.history.read().await.len(), 0);

        let response = send(
            Arc::clone(&state),
            post(
                format!("/bitrix/pub/?CHANNEL_ID={PRIVATE}"),
                "new protocol message",
            ),
        )
        .await;
        assert_eq!(response.status, StatusCode::OK);
        assert_eq!(state.history.read().await.len(), 0);

        let mut publish_request = post(
            format!("/bitrix/pub/?CHANNEL_ID={PRIVATE}"),
            "new protocol message",
        );
        publish_request
            .headers_mut()
            .insert("message-expiry", "30".parse().unwrap());
        let response = send(Arc::clone(&state), publish_request).await;
        assert_eq!(response.status, StatusCode::OK);
        assert_eq!(state.history.read().await.len(), 1);

        let response = send(
            state,
            request(
                Method::GET,
                format!("/bitrix/sub/?CHANNEL_ID={PRIVATE}&last_seen=2020-01-01T00:00:00Z"),
                Body::empty(),
            ),
        )
        .await;
        assert_eq!(response.status, StatusCode::NOT_MODIFIED);
        assert!(response.body.is_empty());
    }

    #[tokio::test]
    async fn protocol_http_errors_include_original_text_and_cors() {
        for (request, expected) in [
            (
                post("/bitrix/rest/?CHANNEL_ID=invalid", vec![0xff]),
                "4012: Public Channel Id is Required.",
            ),
            (
                post("/bitrix/pub/?binaryMode=true", vec![0xff]),
                "4013: Wrong Request Data.",
            ),
            (
                request(
                    Method::GET,
                    "/bitrix/pub/?CHANNEL_ID=invalid",
                    Body::empty(),
                ),
                "4010: Wrong Channel Id.",
            ),
        ] {
            let response = send(make_state(true), request).await;

            assert_eq!(response.status, StatusCode::BAD_REQUEST);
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
            assert_eq!(response.body, Bytes::from(expected.to_string()));
        }
    }
}
