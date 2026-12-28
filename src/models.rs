use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize, Serializer};
use std::sync::Arc;

use crate::channel::ChannelId;
use crate::message_id::MessageId;

pub type SharedMessage = Arc<Message>;

#[derive(Debug, Clone, Serialize)]
pub struct Receiver {
    #[serde(serialize_with = "serialize_channel_id")]
    pub id: ChannelId,
    pub is_private: bool,
    pub signature: Vec<u8>,
}

#[derive(Debug, Clone, Copy, Serialize)]
pub enum MessageSender {
    Backend,
    Client(#[serde(serialize_with = "serialize_channel_id")] ChannelId),
}

#[derive(Debug, Clone, Serialize)]
pub struct Message {
    #[serde(serialize_with = "serialize_message_id")]
    pub id: MessageId,
    pub receivers: Vec<Receiver>,
    pub body: String,
    pub created: u32,
    pub expiry: u32,
    pub sender: MessageSender,
}

fn serialize_channel_id<S>(id: &ChannelId, serializer: S) -> Result<S::Ok, S::Error>
where
    S: Serializer,
{
    serializer.serialize_str(&id.to_hex())
}

fn serialize_message_id<S>(id: &MessageId, serializer: S) -> Result<S::Ok, S::Error>
where
    S: Serializer,
{
    serializer.serialize_str(&id.to_hex())
}

#[derive(Serialize, Debug)]
pub struct StatsResponse {
    pub now_time: DateTime<Utc>,
    pub active_ws: usize,
    pub history_length: usize,
    pub total_channels: usize,
}

#[derive(Deserialize, Debug)]
pub struct BitrixPubQuery {
    #[serde(rename(deserialize = "CHANNEL_ID"))]
    pub channel_id: Option<String>,
    #[serde(rename(deserialize = "binaryMode"))]
    pub binary_mode: Option<String>,
}

#[derive(Deserialize, Debug)]
pub struct BitrixRestQuery {
    #[serde(rename(deserialize = "CHANNEL_ID"))]
    pub channel_id: Option<String>,
}

#[derive(Deserialize, Debug)]
pub struct BitrixWsQuery {
    #[serde(rename(deserialize = "CHANNEL_ID"))]
    pub channel_id: Option<String>,
    #[serde(rename(deserialize = "binaryMode"))]
    pub binary_mode: Option<String>,
    pub mid: Option<String>,
}

#[derive(Deserialize, Debug)]
pub struct BitrixLongPollQuery {
    #[serde(rename(deserialize = "CHANNEL_ID"))]
    pub channel_id: Option<String>,
    pub mid: Option<String>,
    #[serde(rename(deserialize = "binaryMode"))]
    pub binary_mode: Option<String>,
}
