use chrono::Utc;
use log::debug;
use std::sync::Arc;
use tokio::sync::{Mutex, RwLock, broadcast};

use crate::connections::ConnectionRegistry;
use crate::history::MessageHistory;
use crate::message_id::MessageIdGenerator;
use crate::models::{Message, MessageSender, Receiver, SharedMessage};
use crate::settings::Settings;
use crate::signature::Signature;

const BROADCAST_CAPACITY: usize = 256;

pub struct AppState {
    pub history: Arc<RwLock<MessageHistory>>,
    pub subscriptions: ConnectionRegistry,
    pub signature: Signature,
    pub check_signatures: bool,
    message_ids: MessageIdGenerator,
    publication: Mutex<()>,
    pub message_tx: broadcast::Sender<SharedMessage>,
    pub long_poll_timeout_secs: u64,
    pub max_payload_size: usize,
}

impl AppState {
    pub fn new(settings: &Settings) -> Arc<Self> {
        debug!(
            "Configuration.\r\nHistory:\r\n - max len:{}\r\n - ttl: {}\r\nChannel signatures:\r\n - enabled: {}",
            settings.history.max_length, settings.history.max_ttl, settings.security.enabled
        );
        let (message_tx, _) = broadcast::channel(BROADCAST_CAPACITY);
        Arc::new(Self {
            history: Arc::new(RwLock::new(MessageHistory::new(
                settings.history.max_length,
                settings.history.max_ttl,
            ))),
            subscriptions: ConnectionRegistry::default(),
            signature: Signature::new(settings.security.key.clone()),
            check_signatures: settings.security.enabled,
            message_ids: MessageIdGenerator::new(Utc::now().timestamp() as u64),
            publication: Mutex::new(()),
            message_tx,
            long_poll_timeout_secs: settings.long_poll.timeout_secs,
            max_payload_size: settings.general.max_payload_size,
        })
    }

    pub async fn publish_new(
        &self,
        receivers: Vec<Receiver>,
        body: String,
        expiry: u32,
        sender: MessageSender,
    ) -> SharedMessage {
        let _publication = self.publication.lock().await;
        let message = Arc::new(Message {
            id: self.message_ids.next(),
            receivers,
            body,
            created: Utc::now().timestamp() as u32,
            expiry,
            sender,
        });
        self.publish_ordered(Arc::clone(&message)).await;
        message
    }

    #[cfg(test)]
    pub async fn publish(&self, message: SharedMessage) {
        let _publication = self.publication.lock().await;
        self.publish_ordered(message).await;
    }

    async fn publish_ordered(&self, message: SharedMessage) {
        if message.expiry > 0 {
            self.history.write().await.push(Arc::clone(&message));
        }

        self.subscriptions.send_to_subscribers(&message);

        let _ = self.message_tx.send(message);
    }
}
