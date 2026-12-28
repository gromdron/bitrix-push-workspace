use std::collections::{HashMap, HashSet};
use std::sync::{Arc, RwLock};

use log::{debug, warn};
use tokio::sync::mpsc::UnboundedSender;

use crate::channel::{ChannelId, ChannelSubscription};
use crate::models::{Receiver, SharedMessage};

pub type ClientId = String;

#[derive(Default)]
pub struct ConnectionRegistry {
    inner: RwLock<RegistryInner>,
}

#[derive(Default)]
struct RegistryInner {
    clients: HashMap<ClientId, Vec<ChannelSubscription>>,
    private_subscribers: HashMap<ChannelId, HashSet<ClientId>>,
    public_to_private: HashMap<ChannelId, ChannelId>,
    ws_senders: HashMap<ClientId, UnboundedSender<SharedMessage>>,
}

impl ConnectionRegistry {
    pub fn register(&self, client_id: ClientId, subscriptions: Vec<ChannelSubscription>) {
        self.inner
            .write()
            .unwrap()
            .register(client_id, subscriptions);
    }

    pub fn register_websocket(
        &self,
        client_id: ClientId,
        subscriptions: Vec<ChannelSubscription>,
        sender: UnboundedSender<SharedMessage>,
    ) {
        let mut inner = self.inner.write().unwrap();
        inner.ws_senders.insert(client_id.clone(), sender);
        inner.register(client_id, subscriptions);
    }

    pub fn unregister(&self, client_id: &str) {
        let mut inner = self.inner.write().unwrap();
        inner.ws_senders.remove(client_id);
        inner.unregister(client_id);
    }

    #[cfg(test)]
    pub fn subscriber_ids(&self, receivers: &[Receiver]) -> HashSet<ClientId> {
        self.inner.read().unwrap().subscriber_ids(receivers)
    }

    pub fn send_to_subscribers(&self, message: &SharedMessage) {
        let inner = self.inner.read().unwrap();
        let subscribers = inner.subscriber_ids(&message.receivers);
        let delivered = subscribers.len();
        for client_id in subscribers {
            if let Some(sender) = inner.ws_senders.get(&client_id)
                && sender.send(Arc::clone(message)).is_err()
            {
                warn!(
                    "Broadcast delivery failed: client_id={} msg_id={}",
                    client_id,
                    message.id.to_hex()
                );
            }
        }
        if delivered > 0 {
            debug!(
                "Broadcast msg_id={} delivered to {} clients",
                message.id.to_hex(),
                delivered
            );
        }
    }

    pub fn is_online(&self, id: ChannelId, is_private: bool) -> bool {
        self.inner.read().unwrap().is_online(id, is_private)
    }

    pub fn total_channels(&self) -> usize {
        self.inner.read().unwrap().private_subscribers.len()
    }

    pub fn websocket_count(&self) -> usize {
        self.inner.read().unwrap().ws_senders.len()
    }
}

impl RegistryInner {
    fn register(&mut self, client_id: ClientId, subscriptions: Vec<ChannelSubscription>) {
        self.unregister(&client_id);

        for subscription in &subscriptions {
            self.private_subscribers
                .entry(subscription.private)
                .or_default()
                .insert(client_id.clone());
            if let Some(public) = subscription.public {
                self.public_to_private.insert(public, subscription.private);
            }
        }
        self.clients.insert(client_id, subscriptions);
    }

    fn unregister(&mut self, client_id: &str) {
        let Some(subscriptions) = self.clients.remove(client_id) else {
            return;
        };

        for subscription in subscriptions {
            let remove_private =
                if let Some(client_ids) = self.private_subscribers.get_mut(&subscription.private) {
                    client_ids.remove(client_id);
                    client_ids.is_empty()
                } else {
                    false
                };
            if remove_private {
                self.private_subscribers.remove(&subscription.private);
            }

            if let Some(public) = subscription.public {
                let replacement = self
                    .clients
                    .values()
                    .flatten()
                    .find(|other| other.public == Some(public))
                    .map(|other| other.private);
                if let Some(private) = replacement {
                    self.public_to_private.insert(public, private);
                } else {
                    self.public_to_private.remove(&public);
                }
            }
        }
    }

    fn subscriber_ids(&self, receivers: &[Receiver]) -> HashSet<ClientId> {
        let mut subscribers = HashSet::new();
        for receiver in receivers {
            let private = if receiver.is_private {
                Some(receiver.id)
            } else {
                self.public_to_private.get(&receiver.id).copied()
            };
            if let Some(client_ids) = private.and_then(|id| self.private_subscribers.get(&id)) {
                subscribers.extend(client_ids.iter().cloned());
            }
        }
        subscribers
    }

    fn is_online(&self, id: ChannelId, is_private: bool) -> bool {
        let private = if is_private {
            Some(id)
        } else {
            self.public_to_private.get(&id).copied()
        };
        private
            .and_then(|id| self.private_subscribers.get(&id))
            .is_some_and(|subscribers| !subscribers.is_empty())
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::sync::Arc;

    use chrono::Utc;
    use tokio::sync::mpsc::error::TryRecvError;

    use crate::channel::{ChannelId, ChannelSubscription};
    use crate::connections::ConnectionRegistry;
    use crate::handlers::ws_handler::prepare_websocket;
    use crate::message_id::MessageId;
    use crate::models::{BitrixWsQuery, Message, MessageSender, Receiver, SharedMessage};
    use crate::settings::{General, History, Log, LongPoll, Security, Settings};
    use crate::state::AppState;

    const PRIVATE: &str = "3c8264bab589b0de7174e7b0523a40db";
    const PUBLIC: &str = "c18beb389c3e49131dbb2dde597df615";

    fn channel(value: &str) -> ChannelId {
        ChannelId::from_hex(value).unwrap()
    }

    fn subscription() -> ChannelSubscription {
        ChannelSubscription {
            private: channel(PRIVATE),
            public: Some(channel(PUBLIC)),
        }
    }

    fn receiver(id: ChannelId, is_private: bool) -> Receiver {
        Receiver {
            id,
            is_private,
            signature: vec![],
        }
    }

    fn state() -> Arc<AppState> {
        AppState::new(&Settings {
            security: Security {
                enabled: false,
                key: String::new(),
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

    fn message(expiry: u32) -> SharedMessage {
        Arc::new(Message {
            id: MessageId::parse_mid("17000000000000000000000001").unwrap(),
            receivers: vec![
                receiver(channel(PRIVATE), true),
                receiver(channel(PUBLIC), false),
            ],
            body: r#"{ "b": 2, "a": 1 }"#.to_string(),
            created: Utc::now().timestamp() as u32,
            expiry,
            sender: MessageSender::Backend,
        })
    }

    #[test]
    fn public_receiver_resolves_to_private_subscription() {
        let registry = ConnectionRegistry::default();
        registry.register("client".to_string(), vec![subscription()]);

        let subscribers = registry.subscriber_ids(&[receiver(channel(PUBLIC), false)]);

        assert_eq!(subscribers, HashSet::from(["client".to_string()]));
    }

    #[test]
    fn channel_stats_online_supports_private_and_public() {
        let registry = ConnectionRegistry::default();
        registry.register("client".to_string(), vec![subscription()]);

        assert!(registry.is_online(channel(PRIVATE), true));
        assert!(registry.is_online(channel(PUBLIC), false));
        assert!(!registry.is_online(channel(PRIVATE), false));
        assert!(!registry.is_online(channel(PUBLIC), true));
    }

    #[test]
    fn unregister_removes_empty_channels_and_public_mapping() {
        let registry = ConnectionRegistry::default();
        registry.register("client".to_string(), vec![subscription()]);

        registry.unregister("client");

        assert!(!registry.is_online(channel(PRIVATE), true));
        assert!(!registry.is_online(channel(PUBLIC), false));
        assert!(
            registry
                .subscriber_ids(&[
                    receiver(channel(PRIVATE), true),
                    receiver(channel(PUBLIC), false),
                ])
                .is_empty()
        );
        assert_eq!(registry.total_channels(), 0);
    }

    #[tokio::test]
    async fn delivery_is_deduplicated_per_connection() {
        let state = state();
        let (ws_tx, mut ws_rx) = tokio::sync::mpsc::unbounded_channel();
        state
            .subscriptions
            .register_websocket("client".to_string(), vec![subscription()], ws_tx);
        let mut long_poll_rx = state.message_tx.subscribe();
        let message = message(0);

        state.publish(Arc::clone(&message)).await;

        let delivered = ws_rx.try_recv().unwrap();
        assert!(Arc::ptr_eq(&message, &delivered));
        assert_eq!(ws_rx.try_recv().unwrap_err(), TryRecvError::Empty);
        let broadcast = long_poll_rx.try_recv().unwrap();
        assert!(Arc::ptr_eq(&message, &broadcast));
        assert_eq!(state.history.read().await.len(), 0);
    }

    #[tokio::test]
    async fn publish_stores_positive_ttl_in_history() {
        let state = state();
        let message = message(30);

        state.publish(Arc::clone(&message)).await;

        let history = state.history.read().await;
        let stored = history.after(MessageId::parse_mid("17000000000000000000000000").unwrap());
        assert_eq!(stored.len(), 1);
        assert!(Arc::ptr_eq(&message, &stored[0]));
    }

    #[test]
    fn websocket_registration_has_no_zero_expiry_delivery_hole() {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let state = state();
        let (ws_tx, mut ws_rx) = tokio::sync::mpsc::unbounded_channel();
        let gate_state = Arc::clone(&state);
        let (gate_held_tx, gate_held_rx) = std::sync::mpsc::channel();
        let (release_gate_tx, release_gate_rx) = std::sync::mpsc::channel();
        let gate = std::thread::spawn(move || {
            let _guard = gate_state.subscriptions.inner.write().unwrap();
            gate_held_tx.send(()).unwrap();
            release_gate_rx.recv().unwrap();
        });
        gate_held_rx.recv().unwrap();

        let registration_state = Arc::clone(&state);
        let (registration_started_tx, registration_started_rx) = std::sync::mpsc::channel();
        let registration = std::thread::spawn(move || {
            registration_started_tx.send(()).unwrap();
            registration_state.subscriptions.register_websocket(
                "client".to_string(),
                vec![subscription()],
                ws_tx,
            );
        });
        registration_started_rx.recv().unwrap();

        let publication_state = Arc::clone(&state);
        let publication_runtime = runtime.handle().clone();
        let (publication_started_tx, publication_started_rx) = std::sync::mpsc::channel();
        let publication = std::thread::spawn(move || {
            publication_started_tx.send(()).unwrap();
            publication_runtime.block_on(publication_state.publish(message(0)));
        });
        publication_started_rx.recv().unwrap();
        release_gate_tx.send(()).unwrap();

        gate.join().unwrap();
        registration.join().unwrap();
        publication.join().unwrap();
        assert_eq!(ws_rx.try_recv().unwrap().body, r#"{ "b": 2, "a": 1 }"#);
        assert_eq!(runtime.block_on(state.history.read()).len(), 0);
    }

    #[test]
    fn failed_websocket_upgrade_does_not_pre_register_http_handler_state() {
        let state = state();
        let params = BitrixWsQuery {
            channel_id: Some("invalid".to_string()),
            binary_mode: None,
            mid: None,
        };

        let _prepared = prepare_websocket(&params);

        assert_eq!(state.subscriptions.total_channels(), 0);
        assert!(!state.subscriptions.is_online(channel(PRIVATE), true));
        assert_eq!(state.subscriptions.websocket_count(), 0);
    }
}
