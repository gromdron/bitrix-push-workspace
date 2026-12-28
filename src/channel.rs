use crate::protocol_error::ProtocolError;
use crate::signature::Signature;

#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct ChannelId([u8; 16]);

impl ChannelId {
    pub fn from_hex(value: &str) -> Option<Self> {
        if value.len() != 32
            || !value
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        {
            return None;
        }

        let bytes = hex::decode(value).ok()?.try_into().ok()?;
        Some(Self(bytes))
    }

    pub fn from_bytes(value: &[u8]) -> Option<Self> {
        let bytes: [u8; 16] = value.try_into().ok()?;
        Some(Self(bytes))
    }

    pub fn as_bytes(&self) -> &[u8; 16] {
        &self.0
    }

    pub fn to_hex(&self) -> String {
        hex::encode(self.0)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ChannelSubscription {
    pub private: ChannelId,
    pub public: Option<ChannelId>,
}

#[derive(Clone, Copy)]
pub struct ChannelParseOptions {
    pub verify_private: bool,
    pub check_signatures: bool,
}

pub fn parse_channel_ids(
    input: &str,
    options: ChannelParseOptions,
    signature: &Signature,
) -> Result<Vec<ChannelSubscription>, ProtocolError> {
    let mut subscriptions = Vec::new();

    for segment in input.split('/') {
        let (data, provided) = match segment.split_once('.') {
            Some((data, provided)) => (data, Some(provided)),
            None => (segment, None),
        };

        if let Some(provided) = provided {
            if !(32..=128).contains(&provided.len())
                || !provided
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
            {
                return Err(wrong_channel_id());
            }
        }

        let mut parts = data.split(':');
        let private =
            ChannelId::from_hex(parts.next().unwrap_or_default()).ok_or_else(wrong_channel_id)?;
        let public = match parts.next() {
            Some(value) => Some(ChannelId::from_hex(value).ok_or_else(wrong_channel_id)?),
            None => None,
        };
        if parts.next().is_some() {
            return Err(wrong_channel_id());
        }

        let signature_required = public.is_some() || options.verify_private;
        if options.check_signatures && signature_required {
            let provided = provided.ok_or_else(wrong_channel_id)?;
            if !signature.is_valid_hex(data, provided) {
                return Err(wrong_channel_id());
            }
        }

        subscriptions.push(ChannelSubscription { private, public });
    }

    Ok(subscriptions)
}

fn wrong_channel_id() -> ProtocolError {
    ProtocolError::new(4010, "Wrong Channel Id")
}

#[cfg(test)]
mod tests {
    use super::{ChannelId, ChannelParseOptions, parse_channel_ids};
    use crate::signature::Signature;

    const KEY: &str = "u9kqCo7qhKIQ8RML9xUGNmcZLVWmS8OsR2UN9jsZuaCY3aqPKGENRWmA36f9r47FHnqXlKuMvgsl0hnft7qCAN8iXHw94nHS4D6dxA07BX1lUjwuMJ0t73Z9wJY25Mpu";
    const PRIVATE: &str = "3c8264bab589b0de7174e7b0523a40db";
    const PUBLIC: &str = "c18beb389c3e49131dbb2dde597df615";
    const OTHER_PRIVATE: &str = "f0e5d42369441879d7e176c96cbbff2d";
    const PUBLIC_SIGNATURE: &str = "e4e4307e2c1485c9310f3a726c5af17ba380b828";
    const PRIVATE_SIGNATURE: &str = "26f59cab4eab972ec7dacec39a4355a3d7627717";

    fn signature() -> Signature {
        Signature::new(KEY.to_string())
    }

    #[test]
    fn private_pair_and_many_channels_parse() {
        let input =
            format!("{PRIVATE}:{PUBLIC}.{PUBLIC_SIGNATURE}/{OTHER_PRIVATE}.{PRIVATE_SIGNATURE}");
        let parsed = parse_channel_ids(
            &input,
            ChannelParseOptions {
                verify_private: true,
                check_signatures: true,
            },
            &signature(),
        )
        .unwrap();

        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].private, ChannelId::from_hex(PRIVATE).unwrap());
        assert_eq!(parsed[0].public, Some(ChannelId::from_hex(PUBLIC).unwrap()));
        assert_eq!(parsed[1].private.to_hex(), OTHER_PRIVATE);
        assert_eq!(parsed[1].public, None);

        let id = ChannelId::from_hex(PRIVATE).unwrap();
        assert_eq!(ChannelId::from_bytes(id.as_bytes()), Some(id));
        assert_eq!(id.to_hex(), PRIVATE);
    }

    #[test]
    fn public_signature_is_always_checked_when_enabled() {
        let options = ChannelParseOptions {
            verify_private: false,
            check_signatures: true,
        };
        let valid = format!("{PRIVATE}:{PUBLIC}.{PUBLIC_SIGNATURE}");
        assert!(
            parse_channel_ids(&valid, options, &signature()).is_ok(),
            "a public pair must be verified even in trusted HTTP mode"
        );

        for invalid in [
            format!("{PRIVATE}:{PUBLIC}"),
            format!("{PRIVATE}:{PUBLIC}.{}", "0".repeat(40)),
        ] {
            let error = parse_channel_ids(&invalid, options, &signature()).unwrap_err();
            assert_eq!(error.body(), "4010: Wrong Channel Id.");
        }
    }

    #[test]
    fn trusted_http_mode_does_not_require_private_signature() {
        let signature = signature();
        let trusted = ChannelParseOptions {
            verify_private: false,
            check_signatures: true,
        };

        assert!(parse_channel_ids(PRIVATE, trusted, &signature).is_ok());
        let unchecked = format!("{PRIVATE}.{}", "0".repeat(40));
        assert!(parse_channel_ids(&unchecked, trusted, &signature).is_ok());

        let verified = ChannelParseOptions {
            verify_private: true,
            check_signatures: true,
        };
        assert!(parse_channel_ids(PRIVATE, verified, &signature).is_err());
    }

    #[test]
    fn unsafe_mode_skips_hmac_but_not_channel_shape() {
        let options = ChannelParseOptions {
            verify_private: true,
            check_signatures: false,
        };
        let wrong_signature = format!("{PRIVATE}:{PUBLIC}.{}", "f".repeat(40));
        let parsed = parse_channel_ids(&wrong_signature, options, &signature()).unwrap();

        assert_eq!(parsed[0].private.to_hex(), PRIVATE);
        assert!(parse_channel_ids(PRIVATE, options, &signature()).is_ok());
        assert!(parse_channel_ids("not-a-channel-id", options, &signature()).is_err());
    }

    #[test]
    fn invalid_hex_uppercase_empty_and_extra_colon_are_rejected() {
        let options = ChannelParseOptions {
            verify_private: false,
            check_signatures: false,
        };
        let uppercase = PRIVATE.to_uppercase();
        let extra_colon = format!("{PRIVATE}:{PUBLIC}:{OTHER_PRIVATE}");
        let short_signature = format!("{PRIVATE}.{}", "a".repeat(31));
        let long_signature = format!("{PRIVATE}.{}", "a".repeat(129));
        let uppercase_signature = format!("{PRIVATE}.{}", "A".repeat(40));
        let non_hex_signature = format!("{PRIVATE}.{}", "g".repeat(40));

        for invalid in [
            "",
            &uppercase,
            &extra_colon,
            &short_signature,
            &long_signature,
            &uppercase_signature,
            &non_hex_signature,
        ] {
            let error = parse_channel_ids(invalid, options, &signature()).unwrap_err();
            assert_eq!(error.body(), "4010: Wrong Channel Id.");
        }

        assert!(ChannelId::from_hex(&PRIVATE[..31]).is_none());
        assert!(ChannelId::from_bytes(&[0; 15]).is_none());
        assert!(ChannelId::from_bytes(&[0; 17]).is_none());
    }
}
