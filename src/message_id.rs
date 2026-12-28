use std::sync::atomic::{AtomicU64, Ordering};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct MessageId([u8; 13]);

impl MessageId {
    pub fn parse_mid(value: &str) -> Option<MessageId> {
        if value.len() != 26 || !value.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }

        let bytes = hex::decode(value).ok()?.try_into().ok()?;
        Some(MessageId(bytes))
    }

    pub fn as_bytes(&self) -> &[u8; 13] {
        &self.0
    }

    pub fn to_hex(&self) -> String {
        hex::encode(self.0)
    }

    pub fn legacy_number(&self) -> u64 {
        self.to_hex()[10..]
            .parse()
            .expect("message id suffix must contain only decimal digits")
    }
}

pub struct MessageIdGenerator {
    start_seconds: u64,
    counter: AtomicU64,
}

impl MessageIdGenerator {
    pub fn new(start_seconds: u64) -> Self {
        Self {
            start_seconds,
            counter: AtomicU64::new(0),
        }
    }

    pub fn next(&self) -> MessageId {
        let counter = self.counter.fetch_add(1, Ordering::Relaxed) + 1;
        let value = format!("{}{:016}", self.start_seconds, counter);
        let bytes = hex::decode(value)
            .expect("generated message id must contain only decimal digits")
            .try_into()
            .expect("generated message id must be exactly 13 bytes");
        MessageId(bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::{MessageId, MessageIdGenerator};

    #[test]
    fn fixed_timestamp_and_counter_match_original() {
        let generator = MessageIdGenerator::new(1_700_000_000);

        assert_eq!(generator.next().to_hex(), "17000000000000000000000001");
        assert_eq!(generator.next().as_bytes().len(), 13);

        for _ in 3..=8 {
            generator.next();
        }
        assert!(generator.next().to_hex().ends_with("09"));
        assert!(generator.next().to_hex().ends_with("10"));
    }

    #[test]
    fn ids_are_ordered() {
        let generator = MessageIdGenerator::new(1_700_000_000);
        let mut previous = generator.next();

        for _ in 0..20 {
            let current = generator.next();
            assert!(current > previous);
            previous = current;
        }
    }

    #[test]
    fn mid_parser_accepts_only_original_shape() {
        let valid = "17000000000000000000000016";
        assert_eq!(MessageId::parse_mid(valid).unwrap().to_hex(), valid);

        for invalid in [
            "1700000000000000000000000a",
            "1700000000000000000000001",
            "170000000000000000000000016",
            " 17000000000000000000000016",
            "17000000000000000000000016\n",
            "",
        ] {
            assert!(
                MessageId::parse_mid(invalid).is_none(),
                "accepted {invalid:?}"
            );
        }
    }

    #[test]
    fn legacy_number_matches_counter() {
        assert_eq!(
            MessageId::parse_mid("17000000000000000000000016")
                .unwrap()
                .legacy_number(),
            16
        );
        assert_eq!(
            MessageId::parse_mid("17000000000000000000000123")
                .unwrap()
                .legacy_number(),
            123
        );
    }
}
