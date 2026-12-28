use chrono::{DateTime, Utc};
use prost::Message as ProstMessage;
use serde::Serialize;

use crate::models::{MessageSender, SharedMessage};
use crate::proto::bitrix::{
    ChannelStats, ChannelStatsResponse, OutgoingMessage, OutgoingMessagesResponse, Response,
    ResponseBatch, Sender, SenderType, response,
};

const MESSAGE_START: &str = "#!NGINXNMS!#";
const MESSAGE_END: &str = "#!NGINXNME!#";
const RAW_BODY_PLACEHOLDER: &str = "__BITRIX_RAW_BODY__";

pub fn outgoing_messages_response(messages: Vec<SharedMessage>) -> Response {
    let messages = messages
        .into_iter()
        .map(|message| {
            let sender = match message.sender {
                MessageSender::Backend => Sender {
                    r#type: SenderType::Backend as i32,
                    id: vec![],
                },
                MessageSender::Client(id) => Sender {
                    r#type: SenderType::Client as i32,
                    id: id.as_bytes().to_vec(),
                },
            };

            OutgoingMessage {
                id: message.id.as_bytes().to_vec(),
                body: message.body.clone(),
                expiry: message.expiry,
                created: message.created,
                sender: Some(sender),
            }
        })
        .collect();

    Response {
        command: Some(response::Command::OutgoingMessages(
            OutgoingMessagesResponse { messages },
        )),
    }
}

pub fn channel_stats_response(channels: Vec<ChannelStats>) -> Response {
    Response {
        command: Some(response::Command::ChannelStats(ChannelStatsResponse {
            channels,
        })),
    }
}

pub fn encode_binary(response: &Response) -> Vec<u8> {
    ResponseBatch {
        responses: vec![response.clone()],
    }
    .encode_to_vec()
}

pub fn encode_text(response: &Response, now: DateTime<Utc>) -> String {
    match response.command.as_ref() {
        Some(response::Command::OutgoingMessages(outgoing)) => {
            encode_outgoing_text(&outgoing.messages, now)
        }
        Some(response::Command::ChannelStats(stats)) => encode_channel_stats_text(&stats.channels),
        _ => String::new(),
    }
}

#[derive(Serialize)]
struct TextOutgoingMessage<'a> {
    id: u64,
    mid: &'a str,
    channel: &'static str,
    tag: String,
    time: String,
    text: &'static str,
}

fn encode_outgoing_text(messages: &[OutgoingMessage], now: DateTime<Utc>) -> String {
    let tag = format!("{:03}", now.timestamp_millis().rem_euclid(1000));
    let time = now.format("%a, %d %b %Y %H:%M:%S GMT").to_string();
    let placeholder = format!(r#""{RAW_BODY_PLACEHOLDER}""#);
    let mut output = String::new();

    for message in messages {
        let mid = hex::encode(&message.id);
        let id = mid
            .get(10..)
            .and_then(|suffix| suffix.parse::<u64>().ok())
            .unwrap_or_default();
        let text = TextOutgoingMessage {
            id,
            mid: &mid,
            channel: "-",
            tag: tag.clone(),
            time: time.clone(),
            text: RAW_BODY_PLACEHOLDER,
        };
        let json = serde_json::to_string(&text).expect("outgoing text serialization cannot fail");
        let json = json.replacen(&placeholder, &message.body, 1);

        output.push_str(MESSAGE_START);
        output.push_str(&json);
        output.push_str(MESSAGE_END);
    }

    output
}

#[derive(Serialize)]
struct TextChannelStats {
    infos: Vec<TextChannelInfo>,
}

#[derive(Serialize)]
struct TextChannelInfo {
    channel: String,
    subscribers: u8,
}

fn encode_channel_stats_text(channels: &[ChannelStats]) -> String {
    let infos = channels
        .iter()
        .filter(|channel| channel.is_private && channel.is_online)
        .map(|channel| TextChannelInfo {
            channel: hex::encode(&channel.id),
            subscribers: 1,
        })
        .collect();

    serde_json::to_string(&TextChannelStats { infos })
        .expect("channel stats serialization cannot fail")
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use chrono::{TimeZone, Utc};
    use prost::Message as ProstMessage;

    use super::{channel_stats_response, encode_binary, encode_text, outgoing_messages_response};
    use crate::channel::ChannelId;
    use crate::message_id::MessageId;
    use crate::models::{Message, MessageSender, Receiver, SharedMessage};
    use crate::proto::bitrix::{ChannelStats, Response, ResponseBatch, SenderType, response};

    const PRIVATE: &str = "3c8264bab589b0de7174e7b0523a40db";
    const PUBLIC: &str = "c18beb389c3e49131dbb2dde597df615";
    const OTHER_PRIVATE: &str = "f0e5d42369441879d7e176c96cbbff2d";

    fn message(
        mid: &str,
        body: &str,
        created: u32,
        expiry: u32,
        sender: MessageSender,
    ) -> SharedMessage {
        Arc::new(Message {
            id: MessageId::parse_mid(mid).unwrap(),
            receivers: vec![Receiver {
                id: ChannelId::from_hex(PRIVATE).unwrap(),
                is_private: true,
                signature: vec![],
            }],
            body: body.to_string(),
            created,
            expiry,
            sender,
        })
    }

    fn backend_message() -> SharedMessage {
        message(
            "17000000000000000000000001",
            r#"{ "b": 2, "a": 1 }"#,
            1_700_000_001,
            30,
            MessageSender::Backend,
        )
    }

    fn now() -> chrono::DateTime<Utc> {
        Utc.timestamp_millis_opt(1_700_000_000_123).unwrap()
    }

    #[test]
    fn binary_outgoing_preserves_13_byte_id_body_expiry_created_and_sender() {
        let client_id = ChannelId::from_hex(PUBLIC).unwrap();
        let client_message = message(
            "17000000000000000000000002",
            "",
            1_700_000_002,
            60,
            MessageSender::Client(client_id),
        );
        let messages = vec![backend_message(), client_message.clone()];

        let bytes = encode_binary(&outgoing_messages_response(messages.clone()));
        let batch = ResponseBatch::decode(&bytes[..]).unwrap();

        assert_eq!(batch.responses.len(), 1);
        let Some(response::Command::OutgoingMessages(outgoing)) = &batch.responses[0].command
        else {
            panic!("Expected OutgoingMessages response");
        };
        assert_eq!(outgoing.messages.len(), 2);

        for (index, expected) in messages.iter().enumerate() {
            let actual = &outgoing.messages[index];
            assert_eq!(actual.id.len(), 13);
            assert_eq!(actual.id, expected.id.as_bytes());
            assert_eq!(actual.body, expected.body);
            assert_eq!(actual.expiry, expected.expiry);
            assert_eq!(actual.created, expected.created);
        }

        let backend_sender = outgoing.messages[0].sender.as_ref().unwrap();
        assert_eq!(backend_sender.r#type, SenderType::Backend as i32);
        assert!(backend_sender.id.is_empty());

        let client_sender = outgoing.messages[1].sender.as_ref().unwrap();
        assert_eq!(client_sender.r#type, SenderType::Client as i32);
        assert_eq!(client_sender.id, client_id.as_bytes());
    }

    #[test]
    fn text_outgoing_uses_single_nginx_wrapper() {
        let text = encode_text(&outgoing_messages_response(vec![backend_message()]), now());

        assert_eq!(
            text,
            concat!(
                "#!NGINXNMS!#",
                r#"{"id":1,"mid":"17000000000000000000000001","channel":"-","tag":"123","time":"Tue, 14 Nov 2023 22:13:20 GMT","text":{ "b": 2, "a": 1 }}"#,
                "#!NGINXNME!#"
            )
        );
    }

    #[test]
    fn text_multiple_messages_are_concatenated_in_order() {
        let second = message(
            "17000000000000000000000002",
            r#"{"n":2}"#,
            1_700_000_002,
            30,
            MessageSender::Backend,
        );
        let text = encode_text(
            &outgoing_messages_response(vec![backend_message(), second]),
            now(),
        );

        let first_wrapper_end = text.find("#!NGINXNME!#").unwrap() + "#!NGINXNME!#".len();
        assert_eq!(text.matches("#!NGINXNMS!#").count(), 2);
        assert_eq!(text.matches("#!NGINXNME!#").count(), 2);
        assert!(text[..first_wrapper_end].contains(r#""id":1"#));
        assert!(text[..first_wrapper_end].contains(r#""text":{ "b": 2, "a": 1 }"#));
        assert!(text[first_wrapper_end..].contains(r#""id":2"#));
        assert!(text[first_wrapper_end..].contains(r#""text":{"n":2}"#));
    }

    #[test]
    fn text_body_is_inserted_without_json_reformatting() {
        for body in [
            r#"{ "z" : 1,  "a" : [ 3, 2, 1 ] }"#,
            r#"not JSON "and not escaped""#,
        ] {
            let msg = message(
                "17000000000000000000000001",
                body,
                1_700_000_001,
                30,
                MessageSender::Backend,
            );
            let text = encode_text(&outgoing_messages_response(vec![msg]), now());

            assert!(
                text.contains(&format!(r#""text":{body}}}#!NGINXNME!#"#)),
                "body was changed: {text}"
            );
        }
    }

    #[test]
    fn text_channel_stats_contains_only_online_private_infos() {
        let channels = vec![
            ChannelStats {
                id: ChannelId::from_hex(PRIVATE).unwrap().as_bytes().to_vec(),
                is_private: true,
                is_online: true,
            },
            ChannelStats {
                id: ChannelId::from_hex(PUBLIC).unwrap().as_bytes().to_vec(),
                is_private: false,
                is_online: true,
            },
            ChannelStats {
                id: ChannelId::from_hex(OTHER_PRIVATE)
                    .unwrap()
                    .as_bytes()
                    .to_vec(),
                is_private: true,
                is_online: false,
            },
        ];

        assert_eq!(
            encode_text(&channel_stats_response(channels), now()),
            format!(r#"{{"infos":[{{"channel":"{PRIVATE}","subscribers":1}}]}}"#)
        );
    }

    #[test]
    fn text_empty_and_unsupported_responses_are_empty() {
        for response in [
            Response { command: None },
            outgoing_messages_response(vec![]),
            Response {
                command: Some(response::Command::Json("{}".to_string())),
            },
        ] {
            assert_eq!(encode_text(&response, now()), "");
        }
    }
}
