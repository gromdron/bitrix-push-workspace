use prost::Message as ProstMessage;

use crate::channel::ChannelId;
use crate::models::{MessageSender, Receiver};
use crate::proto::bitrix::{
    ChannelId as ProtoChannelId, ChannelStats, ChannelStatsRequest, IncomingMessagesRequest,
    Receiver as ProtoReceiver, RequestBatch, Response, request,
};
use crate::protocol_error::ProtocolError;
use crate::response_codec::channel_stats_response;
use crate::state::AppState;

#[derive(Clone, Copy, Debug)]
pub struct RequestContext {
    trusted: bool,
    public_id: Option<ChannelId>,
}

impl RequestContext {
    pub fn trusted() -> Self {
        Self {
            trusted: true,
            public_id: None,
        }
    }

    pub fn untrusted(public_id: Option<ChannelId>) -> Self {
        Self {
            trusted: false,
            public_id,
        }
    }
}

pub async fn process_client_request(
    state: &AppState,
    data: &[u8],
    context: RequestContext,
) -> Result<Option<Response>, ProtocolError> {
    if !context.trusted && context.public_id.is_none() {
        return Err(public_channel_id_required());
    }

    let batch = RequestBatch::decode(data).map_err(|_| wrong_request_data())?;
    let command = batch
        .requests
        .into_iter()
        .next()
        .and_then(|request| request.command)
        .ok_or_else(wrong_request_data)?;

    match command {
        request::Command::IncomingMessages(request) => {
            process_incoming_messages(state, request, &context).await?;
            Ok(None)
        }
        request::Command::ChannelStats(request) => {
            process_channel_stats_request(state, Some(request), &context).map(Some)
        }
        _ if !context.trusted => Err(command_not_allowed()),
        _ => Err(wrong_request_command()),
    }
}

pub fn get_channel_stats(
    state: &AppState,
    channels: &[ProtoChannelId],
    context: &RequestContext,
) -> Result<Response, ProtocolError> {
    if channels.is_empty() {
        return Err(no_channels_found());
    }

    let mut stats = Vec::with_capacity(channels.len());
    for channel in channels {
        let id = validate_channel(
            state,
            &channel.id,
            channel.is_private,
            &channel.signature,
            context,
        )?;
        stats.push(ChannelStats {
            id: id.as_bytes().to_vec(),
            is_private: channel.is_private,
            is_online: state.subscriptions.is_online(id, channel.is_private),
        });
    }

    Ok(channel_stats_response(stats))
}

fn process_channel_stats_request(
    state: &AppState,
    request: Option<ChannelStatsRequest>,
    context: &RequestContext,
) -> Result<Response, ProtocolError> {
    let request = request.ok_or_else(wrong_channel_stats_request)?;
    get_channel_stats(state, &request.channels, context)
}

async fn process_incoming_messages(
    state: &AppState,
    request: IncomingMessagesRequest,
    context: &RequestContext,
) -> Result<(), ProtocolError> {
    let mut validated = Vec::with_capacity(request.messages.len());
    for message in request.messages {
        if message.receivers.is_empty() {
            return Err(no_channels_found());
        }

        let mut receivers = Vec::with_capacity(message.receivers.len());
        for receiver in message.receivers {
            receivers.push(validate_receiver(state, receiver, context)?);
        }
        validated.push((receivers, message.body, message.expiry));
    }

    let sender = match (context.trusted, context.public_id) {
        (true, _) => MessageSender::Backend,
        (false, Some(id)) => MessageSender::Client(id),
        (false, None) => return Err(public_channel_id_required()),
    };
    for (receivers, body, expiry) in validated {
        state.publish_new(receivers, body, expiry, sender).await;
    }

    Ok(())
}

fn validate_receiver(
    state: &AppState,
    receiver: ProtoReceiver,
    context: &RequestContext,
) -> Result<Receiver, ProtocolError> {
    let id = validate_channel(
        state,
        &receiver.id,
        receiver.is_private,
        &receiver.signature,
        context,
    )?;
    Ok(Receiver {
        id,
        is_private: receiver.is_private,
        signature: receiver.signature,
    })
}

fn validate_channel(
    state: &AppState,
    id: &[u8],
    is_private: bool,
    signature: &[u8],
    context: &RequestContext,
) -> Result<ChannelId, ProtocolError> {
    if !context.trusted && is_private {
        return Err(private_channel_not_allowed());
    }

    let id = ChannelId::from_bytes(id).ok_or_else(invalid_channel_id)?;
    if !context.trusted && state.check_signatures {
        let data = format!("public:{}", id.to_hex());
        if !state.signature.is_valid_bytes(&data, signature) {
            return Err(invalid_channel_signature());
        }
    }

    Ok(id)
}

fn public_channel_id_required() -> ProtocolError {
    ProtocolError::new(4012, "Public Channel Id is Required")
}

fn wrong_request_data() -> ProtocolError {
    ProtocolError::new(4013, "Wrong Request Data")
}

fn command_not_allowed() -> ProtocolError {
    ProtocolError::new(4014, "Request command is not allowed")
}

fn wrong_request_command() -> ProtocolError {
    ProtocolError::new(4015, "Wrong Request Command")
}

fn no_channels_found() -> ProtocolError {
    ProtocolError::new(4017, "No channels found")
}

fn invalid_channel_id() -> ProtocolError {
    ProtocolError::new(4019, "Request has an invalid channel id")
}

fn private_channel_not_allowed() -> ProtocolError {
    ProtocolError::new(4020, "Private channel is not allowed")
}

fn invalid_channel_signature() -> ProtocolError {
    ProtocolError::new(4021, "Channel has an invalid signature")
}

fn wrong_channel_stats_request() -> ProtocolError {
    ProtocolError::new(4030, "Wrong ChannelStats Request")
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use prost::Message as ProstMessage;
    use tokio::sync::broadcast::error::TryRecvError;

    use super::{
        RequestContext, get_channel_stats, process_channel_stats_request, process_client_request,
    };
    use crate::channel::{ChannelId, ChannelSubscription};
    use crate::models::MessageSender;
    use crate::proto::bitrix::{
        ChannelId as PbChannelId, ChannelStatsRequest, ChannelStatsResponse,
        IncomingMessage as PbIncomingMessage, IncomingMessagesRequest, Receiver as PbReceiver,
        RegisterRequest, Request, RequestBatch, Sender, SenderType, ServerStatsRequest, request,
        response,
    };
    use crate::settings::{General, History, Log, LongPoll, Security, Settings};
    use crate::state::AppState;

    const KEY: &str = "u9kqCo7qhKIQ8RML9xUGNmcZLVWmS8OsR2UN9jsZuaCY3aqPKGENRWmA36f9r47FHnqXlKuMvgsl0hnft7qCAN8iXHw94nHS4D6dxA07BX1lUjwuMJ0t73Z9wJY25Mpu";
    const PRIVATE: &str = "3c8264bab589b0de7174e7b0523a40db";
    const PUBLIC: &str = "c18beb389c3e49131dbb2dde597df615";
    const OTHER_PRIVATE: &str = "f0e5d42369441879d7e176c96cbbff2d";
    const PUBLIC_SIGNATURE_HEX: &str = "95e752af8a6f9cacd5de990f22636d46058f521e";
    const PUBLIC_SIGNATURE: &[u8] = &[
        0x95, 0xe7, 0x52, 0xaf, 0x8a, 0x6f, 0x9c, 0xac, 0xd5, 0xde, 0x99, 0x0f, 0x22, 0x63, 0x6d,
        0x46, 0x05, 0x8f, 0x52, 0x1e,
    ];

    fn make_state(check_signatures: bool) -> Arc<AppState> {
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
                max_payload_size: 1_048_576,
            },
            long_poll: LongPoll { timeout_secs: 1 },
        })
    }

    fn channel(value: &str) -> ChannelId {
        ChannelId::from_hex(value).unwrap()
    }

    fn untrusted() -> RequestContext {
        RequestContext::untrusted(Some(channel(PUBLIC)))
    }

    fn pb_channel(id: Vec<u8>, is_private: bool, signature: Vec<u8>) -> PbChannelId {
        PbChannelId {
            id,
            is_private,
            signature,
        }
    }

    fn pb_receiver(id: Vec<u8>, is_private: bool, signature: Vec<u8>) -> PbReceiver {
        PbReceiver {
            id,
            is_private,
            signature,
        }
    }

    fn private_receiver() -> PbReceiver {
        pb_receiver(channel(PRIVATE).as_bytes().to_vec(), true, vec![])
    }

    fn signed_public_receiver() -> PbReceiver {
        pb_receiver(
            channel(PUBLIC).as_bytes().to_vec(),
            false,
            PUBLIC_SIGNATURE.to_vec(),
        )
    }

    fn message(receivers: Vec<PbReceiver>, body: &str) -> PbIncomingMessage {
        PbIncomingMessage {
            receivers,
            sender: Some(Sender {
                r#type: SenderType::Client as i32,
                id: channel(OTHER_PRIVATE).as_bytes().to_vec(),
            }),
            body: body.to_string(),
            expiry: 30,
            r#type: "test".to_string(),
        }
    }

    fn encode_batch(requests: Vec<Request>) -> Vec<u8> {
        RequestBatch { requests }.encode_to_vec()
    }

    fn encode_command(command: request::Command) -> Vec<u8> {
        encode_batch(vec![Request {
            command: Some(command),
        }])
    }

    fn incoming_data(messages: Vec<PbIncomingMessage>) -> Vec<u8> {
        encode_command(request::Command::IncomingMessages(
            IncomingMessagesRequest { messages },
        ))
    }

    fn stats_data(channels: Vec<PbChannelId>) -> Vec<u8> {
        encode_command(request::Command::ChannelStats(ChannelStatsRequest {
            channels,
        }))
    }

    fn server_stats_data() -> Vec<u8> {
        encode_command(request::Command::ServerStats(ServerStatsRequest {}))
    }

    async fn request_error(state: &AppState, data: Vec<u8>, context: RequestContext) -> String {
        process_client_request(state, &data, context)
            .await
            .unwrap_err()
            .body()
    }

    async fn assert_atomic_rejection(
        check_signatures: bool,
        context: RequestContext,
        messages: Vec<PbIncomingMessage>,
        expected: &str,
    ) {
        let state = make_state(check_signatures);
        let mut live = state.message_tx.subscribe();

        let error = request_error(&state, incoming_data(messages), context).await;

        assert_eq!(error, expected);
        assert_eq!(state.history.read().await.len(), 0);
        assert_eq!(live.try_recv().unwrap_err(), TryRecvError::Empty);
    }

    fn unwrap_stats(response: crate::proto::bitrix::Response) -> ChannelStatsResponse {
        let Some(response::Command::ChannelStats(stats)) = response.command else {
            panic!("Expected ChannelStats response");
        };
        stats
    }

    #[tokio::test]
    async fn malformed_or_empty_batch_returns_4013() {
        let state = make_state(false);
        let missing_command = encode_batch(vec![Request { command: None }]);
        let empty_batch = encode_batch(vec![]);

        for data in [vec![0xff, 0xfe, 0xfd], vec![], empty_batch, missing_command] {
            assert_eq!(
                request_error(&state, data, RequestContext::trusted()).await,
                "4013: Wrong Request Data."
            );
        }
    }

    #[tokio::test]
    async fn untrusted_without_public_id_returns_4012_before_decode() {
        let state = make_state(true);
        let context = RequestContext::untrusted(None);

        for data in [vec![0xff, 0xfe, 0xfd], server_stats_data()] {
            assert_eq!(
                request_error(&state, data, context).await,
                "4012: Public Channel Id is Required."
            );
        }
    }

    #[tokio::test]
    async fn untrusted_nonpublic_command_returns_4014() {
        let state = make_state(false);
        let registration = encode_command(request::Command::Registration(RegisterRequest {
            verification_query: String::new(),
            host: String::new(),
        }));

        for data in [server_stats_data(), registration] {
            assert_eq!(
                request_error(&state, data, untrusted()).await,
                "4014: Request command is not allowed."
            );
        }
    }

    #[tokio::test]
    async fn unknown_trusted_command_returns_4015() {
        let state = make_state(false);
        let registration = encode_command(request::Command::Registration(RegisterRequest {
            verification_query: String::new(),
            host: String::new(),
        }));

        for data in [server_stats_data(), registration] {
            assert_eq!(
                request_error(&state, data, RequestContext::trusted()).await,
                "4015: Wrong Request Command."
            );
        }
    }

    #[tokio::test]
    async fn only_first_batch_request_is_processed() {
        let state = make_state(false);
        let mut live = state.message_tx.subscribe();
        let second = encode_batch(vec![
            Request {
                command: Some(request::Command::IncomingMessages(
                    IncomingMessagesRequest {
                        messages: vec![message(vec![private_receiver()], "first")],
                    },
                )),
            },
            Request {
                command: Some(request::Command::IncomingMessages(
                    IncomingMessagesRequest {
                        messages: vec![message(
                            vec![pb_receiver(
                                channel(OTHER_PRIVATE).as_bytes().to_vec(),
                                true,
                                vec![],
                            )],
                            "second",
                        )],
                    },
                )),
            },
        ]);

        let result = process_client_request(&state, &second, RequestContext::trusted()).await;

        assert!(result.unwrap().is_none());
        assert_eq!(live.try_recv().unwrap().body, "first");
        assert_eq!(live.try_recv().unwrap_err(), TryRecvError::Empty);
        let history = state.history.read().await;
        assert_eq!(history.len(), 1);
        let messages = history
            .after(crate::message_id::MessageId::parse_mid("00000000000000000000000000").unwrap());
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].body, "first");
    }

    #[tokio::test]
    async fn trusted_incoming_uses_backend_sender_and_preserves_body() {
        let state = make_state(true);
        let mut live = state.message_tx.subscribe();
        let raw_body = r#"{ "z" : 1,  "a" : [ 3, 2, 1 ] }"#;
        let receivers = vec![
            private_receiver(),
            pb_receiver(channel(PUBLIC).as_bytes().to_vec(), false, vec![1, 2, 3]),
        ];

        let result = process_client_request(
            &state,
            &incoming_data(vec![message(receivers, raw_body)]),
            RequestContext::trusted(),
        )
        .await;

        assert!(result.unwrap().is_none());
        let published = live.try_recv().unwrap();
        assert_eq!(published.body, raw_body);
        assert_eq!(published.expiry, 30);
        assert!(matches!(published.sender, MessageSender::Backend));
        assert_eq!(published.receivers.len(), 2);
        assert_eq!(published.receivers[0].id, channel(PRIVATE));
        assert!(published.receivers[0].is_private);
        assert_eq!(published.receivers[1].id, channel(PUBLIC));
        assert!(!published.receivers[1].is_private);
        assert_eq!(published.receivers[1].signature, vec![1, 2, 3]);
        assert!(published.created > 0);
        let history = state.history.read().await;
        let messages = history
            .after(crate::message_id::MessageId::parse_mid("00000000000000000000000000").unwrap());
        assert_eq!(messages.len(), 1);
        assert!(Arc::ptr_eq(&published, &messages[0]));
    }

    #[tokio::test]
    async fn untrusted_incoming_only_uses_signed_public_ids_and_client_sender() {
        let state = make_state(true);
        let mut live = state.message_tx.subscribe();

        let result = process_client_request(
            &state,
            &incoming_data(vec![message(vec![signed_public_receiver()], "client")]),
            untrusted(),
        )
        .await;

        assert!(result.unwrap().is_none());
        let published = live.try_recv().unwrap();
        assert!(matches!(
            published.sender,
            MessageSender::Client(id) if id == channel(PUBLIC)
        ));
        assert_eq!(published.receivers[0].id, channel(PUBLIC));
        assert!(!published.receivers[0].is_private);
        assert_eq!(published.receivers[0].signature, PUBLIC_SIGNATURE);

        let hex_state = make_state(true);
        let ascii_hex_signature = pb_receiver(
            channel(PUBLIC).as_bytes().to_vec(),
            false,
            PUBLIC_SIGNATURE_HEX.as_bytes().to_vec(),
        );
        assert_eq!(
            request_error(
                &hex_state,
                incoming_data(vec![message(vec![ascii_hex_signature], "hex")]),
                untrusted(),
            )
            .await,
            "4021: Channel has an invalid signature."
        );
        assert_eq!(hex_state.history.read().await.len(), 0);
    }

    #[tokio::test]
    async fn whole_command_is_validated_before_any_publication() {
        assert_atomic_rejection(
            true,
            RequestContext::trusted(),
            vec![
                message(vec![private_receiver()], "valid"),
                message(vec![], "empty"),
            ],
            "4017: No channels found.",
        )
        .await;
        assert_atomic_rejection(
            true,
            RequestContext::trusted(),
            vec![
                message(vec![private_receiver()], "valid"),
                message(
                    vec![pb_receiver(vec![0x3c; 15], true, vec![])],
                    "invalid id",
                ),
            ],
            "4019: Request has an invalid channel id.",
        )
        .await;
        assert_atomic_rejection(
            true,
            untrusted(),
            vec![
                message(vec![signed_public_receiver()], "valid"),
                message(vec![private_receiver()], "private"),
            ],
            "4020: Private channel is not allowed.",
        )
        .await;
        assert_atomic_rejection(
            true,
            untrusted(),
            vec![
                message(vec![signed_public_receiver()], "valid"),
                message(
                    vec![pb_receiver(
                        channel(PUBLIC).as_bytes().to_vec(),
                        false,
                        vec![0; 20],
                    )],
                    "bad signature",
                ),
            ],
            "4021: Channel has an invalid signature.",
        )
        .await;
    }

    #[tokio::test]
    async fn production_publication_orders_ids_visibility_and_replay() {
        let state = make_state(false);
        let mut live = state.message_tx.subscribe();
        process_client_request(
            &state,
            &incoming_data(vec![message(vec![private_receiver()], "seed")]),
            RequestContext::trusted(),
        )
        .await
        .unwrap();
        let seed = live.try_recv().unwrap();

        let history_guard = state.history.write().await;
        let late_state = Arc::clone(&state);
        let late = tokio::spawn(async move {
            process_client_request(
                &late_state,
                &incoming_data(vec![message(vec![private_receiver()], "allocated first")]),
                RequestContext::trusted(),
            )
            .await
            .unwrap();
        });
        tokio::task::yield_now().await;

        let early_state = Arc::clone(&state);
        let mut early_message = message(vec![private_receiver()], "visible second");
        early_message.expiry = 0;
        let early = tokio::spawn(async move {
            process_client_request(
                &early_state,
                &incoming_data(vec![early_message]),
                RequestContext::trusted(),
            )
            .await
            .unwrap();
        });
        tokio::task::yield_now().await;

        assert!(
            !early.is_finished(),
            "a later allocation with expiry=0 became visible before the paused earlier publication"
        );
        drop(history_guard);
        late.await.unwrap();
        early.await.unwrap();

        let first_visible = live.try_recv().unwrap();
        let second_visible = live.try_recv().unwrap();
        assert_eq!(first_visible.body, "allocated first");
        assert_eq!(second_visible.body, "visible second");
        assert!(first_visible.id < second_visible.id);
        let replay = state.history.read().await.after(seed.id);
        assert_eq!(replay.len(), 1);
        assert_eq!(replay[0].body, "allocated first");
    }

    #[tokio::test]
    async fn empty_incoming_messages_array_succeeds() {
        for context in [RequestContext::trusted(), untrusted()] {
            let state = make_state(false);
            let mut live = state.message_tx.subscribe();

            let result = process_client_request(&state, &incoming_data(vec![]), context).await;

            assert!(result.unwrap().is_none());
            assert_eq!(state.history.read().await.len(), 0);
            assert_eq!(live.try_recv().unwrap_err(), TryRecvError::Empty);
        }
    }

    #[tokio::test]
    async fn channel_stats_returns_requested_ids_private_flags_and_online_state() {
        let state = make_state(true);
        state.subscriptions.register(
            "client".to_string(),
            vec![ChannelSubscription {
                private: channel(PRIVATE),
                public: Some(channel(PUBLIC)),
            }],
        );
        let requested = vec![
            pb_channel(channel(PRIVATE).as_bytes().to_vec(), true, vec![]),
            pb_channel(channel(PUBLIC).as_bytes().to_vec(), false, vec![]),
            pb_channel(channel(OTHER_PRIVATE).as_bytes().to_vec(), true, vec![]),
            pb_channel(channel(PUBLIC).as_bytes().to_vec(), true, vec![]),
        ];

        let response = process_client_request(
            &state,
            &stats_data(requested.clone()),
            RequestContext::trusted(),
        )
        .await
        .unwrap()
        .unwrap();
        let stats = unwrap_stats(response).channels;

        assert_eq!(stats.len(), 4);
        for (actual, expected) in stats.iter().zip(&requested) {
            assert_eq!(actual.id, expected.id);
            assert_eq!(actual.is_private, expected.is_private);
        }
        assert_eq!(
            stats
                .iter()
                .map(|channel| channel.is_online)
                .collect::<Vec<_>>(),
            vec![true, true, false, false]
        );

        let direct = unwrap_stats(
            get_channel_stats(&state, &requested, &RequestContext::trusted()).unwrap(),
        );
        assert_eq!(direct.channels.len(), 4);
        assert!(direct.channels[0].is_online);
        assert!(direct.channels[1].is_online);

        let untrusted_response = process_client_request(
            &state,
            &stats_data(vec![pb_channel(
                channel(PUBLIC).as_bytes().to_vec(),
                false,
                PUBLIC_SIGNATURE.to_vec(),
            )]),
            untrusted(),
        )
        .await
        .unwrap()
        .unwrap();
        let untrusted_stats = unwrap_stats(untrusted_response).channels;
        assert_eq!(untrusted_stats.len(), 1);
        assert!(untrusted_stats[0].is_online);
        assert!(!untrusted_stats[0].is_private);
    }

    #[tokio::test]
    async fn invalid_channel_stats_returns_original_error() {
        let state = make_state(true);

        for (data, context, expected) in [
            (
                stats_data(vec![]),
                RequestContext::trusted(),
                "4017: No channels found.",
            ),
            (
                stats_data(vec![pb_channel(vec![0x3c; 15], true, vec![])]),
                RequestContext::trusted(),
                "4019: Request has an invalid channel id.",
            ),
            (
                stats_data(vec![pb_channel(
                    channel(PRIVATE).as_bytes().to_vec(),
                    true,
                    vec![],
                )]),
                untrusted(),
                "4020: Private channel is not allowed.",
            ),
            (
                stats_data(vec![pb_channel(
                    channel(PUBLIC).as_bytes().to_vec(),
                    false,
                    vec![0; 20],
                )]),
                untrusted(),
                "4021: Channel has an invalid signature.",
            ),
        ] {
            assert_eq!(request_error(&state, data, context).await, expected);
        }

        let error =
            process_channel_stats_request(&state, None, &RequestContext::trusted()).unwrap_err();
        assert_eq!(error.body(), "4030: Wrong ChannelStats Request.");
    }

    #[tokio::test]
    async fn untrusted_disabled_security_skips_only_hmac() {
        let state = make_state(false);
        let mut live = state.message_tx.subscribe();
        let unsigned_public =
            pb_receiver(channel(PUBLIC).as_bytes().to_vec(), false, vec![1, 2, 3]);

        let result = process_client_request(
            &state,
            &incoming_data(vec![message(vec![unsigned_public], "unsigned")]),
            untrusted(),
        )
        .await;
        assert!(result.unwrap().is_none());
        assert_eq!(live.try_recv().unwrap().body, "unsigned");

        assert_eq!(
            request_error(
                &state,
                incoming_data(vec![message(vec![private_receiver()], "private")]),
                untrusted(),
            )
            .await,
            "4020: Private channel is not allowed."
        );
        assert_eq!(live.try_recv().unwrap_err(), TryRecvError::Empty);
        assert_eq!(state.history.read().await.len(), 1);
    }
}
