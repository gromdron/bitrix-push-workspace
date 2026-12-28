use config::{Config, ConfigError, Environment, File};
use serde::Deserialize;
use std::env;

#[derive(Debug, Deserialize, Clone)]
#[allow(unused)]
pub struct General {
    pub port: u16,
    pub workers: usize,
    #[serde(default = "default_max_payload_size")]
    pub max_payload_size: usize,
}

fn default_max_payload_size() -> usize {
    1_048_576
}

#[derive(Debug, Deserialize, Clone)]
#[allow(unused)]
pub struct Security {
    pub enabled: bool,
    pub key: String,
}

#[derive(Debug, Deserialize, Clone)]
#[allow(unused)]
pub struct History {
    pub max_length: usize,
    pub max_ttl: i64,
}

#[derive(Debug, Deserialize, Clone)]
#[allow(unused)]
pub struct Log {
    pub level: String,
}

#[derive(Debug, Deserialize, Clone)]
#[allow(unused)]
pub struct LongPoll {
    pub timeout_secs: u64,
}

impl Default for LongPoll {
    fn default() -> Self {
        Self { timeout_secs: 40 }
    }
}

#[derive(Debug, Deserialize, Clone)]
#[allow(unused)]
pub struct Settings {
    pub security: Security,
    pub log: Log,
    pub history: History,
    pub general: General,
    #[serde(default = "LongPoll::default")]
    pub long_poll: LongPoll,
}

impl Settings {
    pub fn new() -> Result<Self, ConfigError> {
        let config_file = env::var("CONFIG_FILE").unwrap_or_else(|_| "./push_config.toml".into());

        let s = Config::builder()
            .add_source(File::with_name(&config_file).required(true))
            .add_source(Environment::with_prefix("push"))
            .build()?;

        s.try_deserialize()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_have_40_second_poll_timeout_and_no_default_message_ttl() {
        let settings = Settings::new().expect("Should parse push_config.toml");
        assert_eq!(settings.general.port, 9099);
        assert!(settings.security.enabled);
        assert_eq!(settings.history.max_length, 5000);
        assert_eq!(settings.history.max_ttl, 600);
        assert_eq!(settings.long_poll.timeout_secs, 40);
    }

    #[test]
    fn release_version_is_2_1_0() {
        assert_eq!(env!("CARGO_PKG_VERSION"), "2.1.0");
    }

    #[test]
    fn test_long_poll_default() {
        let lp = LongPoll::default();
        assert_eq!(lp.timeout_secs, 40);
    }

    #[test]
    fn max_payload_size_is_read_from_general_config() {
        let settings: Settings = Config::builder()
            .add_source(File::from_str(
                r#"[general]
port = 9099
workers = 1
max_payload_size = 2048

[security]
enabled = false
key = ""

[history]
max_length = 10
max_ttl = 600

[log]
level = "warn"

[long_poll]
timeout_secs = 1
"#,
                config::FileFormat::Toml,
            ))
            .build()
            .unwrap()
            .try_deserialize()
            .unwrap();

        assert_eq!(settings.general.max_payload_size, 2048);
    }
}
