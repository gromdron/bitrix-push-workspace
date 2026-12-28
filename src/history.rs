use chrono::Utc;
use std::collections::VecDeque;

use crate::message_id::MessageId;
use crate::models::{Message, Receiver, SharedMessage};

pub struct MessageHistory {
    messages: VecDeque<SharedMessage>,
    max_messages: usize,
}

impl MessageHistory {
    pub fn new(max_messages: usize, _max_age_seconds: i64) -> Self {
        Self {
            messages: VecDeque::new(),
            max_messages,
        }
    }

    pub fn push(&mut self, msg: SharedMessage) {
        if msg.expiry == 0 {
            return;
        }

        self.messages.push_back(msg);

        let now = Utc::now().timestamp() as u32;
        while let Some(first) = self.messages.front() {
            if is_expired(first, now) {
                self.messages.pop_front();
            } else {
                break;
            }
        }

        while self.messages.len() > self.max_messages {
            self.messages.pop_front();
        }
    }

    pub fn after(&self, mid: MessageId) -> Vec<SharedMessage> {
        let now = Utc::now().timestamp() as u32;
        let mut messages: Vec<_> = self
            .messages
            .iter()
            .filter(|message| message.id > mid && !is_expired(message, now))
            .cloned()
            .collect();
        messages.sort_unstable_by_key(|message| message.id);
        messages
    }

    pub fn last_for(&self, receivers: &[Receiver]) -> Option<MessageId> {
        let now = Utc::now().timestamp() as u32;
        self.messages
            .iter()
            .filter(|message| {
                !is_expired(message, now)
                    && message.receivers.iter().any(|message_receiver| {
                        receivers.iter().any(|receiver| {
                            receiver.id == message_receiver.id
                                && receiver.is_private == message_receiver.is_private
                        })
                    })
            })
            .map(|message| message.id)
            .max()
    }

    pub fn len(&self) -> usize {
        self.messages.len()
    }
}

fn is_expired(message: &Message, now: u32) -> bool {
    message.expiry == 0 || now.saturating_sub(message.created) > message.expiry
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::message_id::MessageId;
    use crate::models::{MessageSender, Receiver, SharedMessage};
    use std::sync::Arc;

    const CHANNEL_A: &str = "3c8264bab589b0de7174e7b0523a40db";
    const CHANNEL_B: &str = "c18beb389c3e49131dbb2dde597df615";

    fn mid(counter: u64) -> MessageId {
        MessageId::parse_mid(&format!("1700000000{counter:016}")).unwrap()
    }

    fn message(
        id: MessageId,
        channel: &str,
        is_private: bool,
        created: u32,
        expiry: u32,
    ) -> SharedMessage {
        Arc::new(Message {
            id,
            receivers: vec![Receiver {
                id: crate::channel::ChannelId::from_hex(channel).unwrap(),
                is_private,
                signature: vec![],
            }],
            body: "raw body with  spaces".to_string(),
            created,
            expiry,
            sender: MessageSender::Backend,
        })
    }

    fn make_message(expiry: u32) -> SharedMessage {
        message(
            mid(1),
            CHANNEL_A,
            true,
            Utc::now().timestamp() as u32,
            expiry,
        )
    }

    #[test]
    fn test_new_history_is_empty() {
        let history = MessageHistory::new(100, 600);
        assert_eq!(history.len(), 0);
        assert!(history.after(mid(0)).is_empty());
    }

    #[test]
    fn after_excludes_mid_and_returns_newer_in_order() {
        let created = Utc::now().timestamp() as u32;
        let mut history = MessageHistory::new(100, 600);
        history.push(message(mid(1), CHANNEL_A, true, created, 30));
        history.push(message(mid(3), CHANNEL_A, true, created, 30));
        history.push(message(mid(2), CHANNEL_A, true, created, 30));

        let result = history.after(mid(1));
        let ids: Vec<_> = result.iter().map(|message| message.id).collect();
        assert_eq!(ids, vec![mid(2), mid(3)]);
    }

    #[test]
    fn test_max_messages_eviction() {
        let created = Utc::now().timestamp() as u32 - 10;
        let mut history = MessageHistory::new(3, 600);

        for counter in 1..=5 {
            history.push(message(
                mid(counter),
                CHANNEL_A,
                true,
                created + counter as u32,
                30,
            ));
        }

        assert_eq!(history.len(), 3);
        let remaining: Vec<_> = history.after(mid(0)).iter().map(|m| m.id).collect();
        assert_eq!(remaining, vec![mid(3), mid(4), mid(5)]);
    }

    #[test]
    fn test_per_message_ttl_eviction_on_push() {
        let mut history = MessageHistory::new(100, 600);
        let created = Utc::now().timestamp() as u32;
        let old = message(mid(1), CHANNEL_A, true, created - 20, 10);
        let recent = message(mid(2), CHANNEL_B, true, created - 1, 30);

        history.push(old);
        history.push(recent);

        assert_eq!(history.len(), 1);
        assert_eq!(history.after(mid(0))[0].id, mid(2));
    }

    #[test]
    fn history_filters_expired_messages_on_read() {
        let mut history = MessageHistory::new(100, 600);
        let created = Utc::now().timestamp() as u32;
        history.push(message(mid(1), CHANNEL_A, true, created, 2));
        history.push(message(mid(2), CHANNEL_B, true, created, 60));

        std::thread::sleep(std::time::Duration::from_millis(3100));

        let result = history.after(mid(0));
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].id, mid(2));
    }

    #[test]
    fn test_push_exactly_at_max() {
        let created = Utc::now().timestamp() as u32 - 10;
        let mut history = MessageHistory::new(3, 600);

        for counter in 1u32..=3 {
            history.push(message(
                mid(counter as u64),
                CHANNEL_A,
                true,
                created + counter,
                30,
            ));
        }

        assert_eq!(history.len(), 3);
        assert_eq!(history.after(mid(0)).len(), 3);
    }

    #[test]
    fn test_arc_shared_identity() {
        let mut history = MessageHistory::new(100, 600);
        let msg = make_message(30);
        let id = msg.id;

        history.push(msg);

        let result = history.after(mid(0));
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].id, id);
    }

    #[test]
    fn zero_expiry_is_not_historical() {
        let mut history = MessageHistory::new(10, 600);
        let msg = make_message(0);
        let live = msg.clone();
        history.push(msg.clone());
        assert_eq!(history.len(), 0);
        assert_eq!(live.body, "raw body with  spaces");
    }

    #[test]
    fn last_for_ignores_zero_expiry_and_unrelated_receivers() {
        let created = Utc::now().timestamp() as u32;
        let mut history = MessageHistory::new(100, 600);
        history.push(message(mid(1), CHANNEL_A, true, created, 30));
        history.push(message(mid(2), CHANNEL_B, true, created, 30));
        history.push(message(mid(3), CHANNEL_A, false, created, 30));
        history.push(message(mid(4), CHANNEL_A, true, created, 0));

        let private_a = Receiver {
            id: crate::channel::ChannelId::from_hex(CHANNEL_A).unwrap(),
            is_private: true,
            signature: vec![],
        };
        assert_eq!(history.last_for(&[private_a]), Some(mid(1)));
        assert_eq!(history.last_for(&[]), None);
    }
}
