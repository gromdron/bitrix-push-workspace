use hmac::{Hmac, Mac};
use sha1::Sha1;

type HmacSha1 = Hmac<Sha1>;

pub struct Signature {
    mac: HmacSha1,
}

impl Signature {
    pub fn new(key: String) -> Self {
        let mac = HmacSha1::new_from_slice(key.as_bytes()).expect("HMAC accepts keys of any size");
        Self { mac }
    }

    pub fn is_valid_hex(&self, data: &str, provided: &str) -> bool {
        if provided.len() != 40
            || !provided
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        {
            return false;
        }

        match hex::decode(provided) {
            Ok(provided) => self.is_valid_bytes(data, &provided),
            Err(_) => false,
        }
    }

    pub fn is_valid_bytes(&self, data: &str, provided: &[u8]) -> bool {
        let mut mac = self.mac.clone();
        mac.update(data.as_bytes());
        mac.verify_slice(provided).is_ok()
    }
}

#[cfg(test)]
mod tests {
    use super::Signature;

    #[test]
    fn protobuf_public_signature_uses_raw_digest_bytes() {
        let signature = Signature::new("u9kqCo7qhKIQ8RML9xUGNmcZLVWmS8OsR2UN9jsZuaCY3aqPKGENRWmA36f9r47FHnqXlKuMvgsl0hnft7qCAN8iXHw94nHS4D6dxA07BX1lUjwuMJ0t73Z9wJY25Mpu".to_string());
        let data = "f0e5d42369441879d7e176c96cbbff2d";
        let digest_hex = "26f59cab4eab972ec7dacec39a4355a3d7627717";
        let digest_bytes = [
            0x26, 0xf5, 0x9c, 0xab, 0x4e, 0xab, 0x97, 0x2e, 0xc7, 0xda, 0xce, 0xc3, 0x9a, 0x43,
            0x55, 0xa3, 0xd7, 0x62, 0x77, 0x17,
        ];

        assert!(signature.is_valid_hex(data, digest_hex));
        assert!(signature.is_valid_bytes(data, &digest_bytes));
        assert!(!signature.is_valid_bytes(data, digest_hex.as_bytes()));
        assert!(!signature.is_valid_bytes(data, &digest_bytes[..19]));

        let mut wrong_digest = digest_bytes;
        wrong_digest[0] ^= 1;
        assert!(!signature.is_valid_bytes(data, &wrong_digest));
    }
}
