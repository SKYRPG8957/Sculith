//! Operator-defined destinations for cross-server client transfers.

use std::{collections::BTreeMap, net::IpAddr, num::NonZeroU16};

use serde::{Deserialize, Serialize};

const MAX_DESTINATIONS: usize = 64;

/// Validated, opt-in directory of named, independent server instances.
#[derive(Debug, Default, Deserialize, Serialize)]
#[serde(try_from = "BTreeMap<String, HandoffDestination>")]
pub struct HandoffDirectory(BTreeMap<String, HandoffDestination>);

/// A client-facing host with independent Java and Bedrock ports.
#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct HandoffDestination {
    host: String,
    #[serde(default = "default_java_port")]
    java_port: NonZeroU16,
    #[serde(default = "default_bedrock_port")]
    bedrock_port: NonZeroU16,
}

fn default_java_port() -> NonZeroU16 {
    NonZeroU16::new(25565).unwrap_or(NonZeroU16::MIN)
}

fn default_bedrock_port() -> NonZeroU16 {
    NonZeroU16::new(19132).unwrap_or(NonZeroU16::MIN)
}

fn valid_name(name: &str) -> bool {
    name.len() <= 32
        && name
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn valid_host(host: &str) -> bool {
    if host.len() > 253 || host.is_empty() {
        return false;
    }
    if host.parse::<IpAddr>().is_ok() {
        return true;
    }
    host.strip_suffix('.')
        .unwrap_or(host)
        .split('.')
        .all(|label| {
            label.len() <= 63
                && label
                    .as_bytes()
                    .first()
                    .is_some_and(u8::is_ascii_alphanumeric)
                && label
                    .as_bytes()
                    .last()
                    .is_some_and(u8::is_ascii_alphanumeric)
                && label
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
}

impl TryFrom<BTreeMap<String, HandoffDestination>> for HandoffDirectory {
    type Error = &'static str;

    fn try_from(destinations: BTreeMap<String, HandoffDestination>) -> Result<Self, Self::Error> {
        if destinations.len() > MAX_DESTINATIONS {
            return Err("at most 64 handoff destinations may be configured");
        }
        for (name, destination) in &destinations {
            if !valid_name(name) {
                return Err(
                    "handoff names must begin with a letter or digit and contain only ASCII letters, digits, hyphens or underscores (1–32 bytes)",
                );
            }
            if !valid_host(destination.host()) {
                return Err("handoff hosts must be valid ASCII DNS names or bare IP addresses");
            }
        }
        Ok(Self(destinations))
    }
}

impl HandoffDirectory {
    /// Resolve an exact operator-configured name. User input is not interpreted as an address.
    #[must_use]
    pub fn get(&self, name: &str) -> Option<&HandoffDestination> {
        self.0.get(name)
    }
}

impl HandoffDestination {
    /// The host that the client should reconnect to.
    #[must_use]
    pub fn host(&self) -> &str {
        &self.host
    }

    /// Select the port for the transfer packet's edition.
    #[must_use]
    pub const fn port(&self, bedrock: bool) -> u16 {
        if bedrock {
            self.bedrock_port.get()
        } else {
            self.java_port.get()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::HandoffDirectory;
    use std::fmt::Write as _;

    #[test]
    fn defaults_are_explicitly_edition_specific() {
        let cfg: HandoffDirectory =
            toml::from_str("[north-1]\nhost = 'north.example.org'").unwrap();
        let north = cfg.get("north-1").unwrap();
        assert_eq!(north.host(), "north.example.org");
        assert_eq!(north.port(false), 25565);
        assert_eq!(north.port(true), 19132);
        assert!(cfg.get("south").is_none());
        assert!(HandoffDirectory::default().get("north-1").is_none());
    }

    #[test]
    fn round_trip_preserves_independent_ports() {
        let cfg: HandoffDirectory =
            toml::from_str("[lobby]\nhost = '2001:db8::99'\njava_port = 1\nbedrock_port = 65535")
                .unwrap();
        let saved = toml::to_string(&cfg).unwrap();
        let loaded: HandoffDirectory = toml::from_str(&saved).unwrap();
        let target = loaded.get("lobby").unwrap();
        assert_eq!(target.port(false), 1);
        assert_eq!(target.port(true), 65535);
    }

    #[test]
    fn rejects_unsafe_or_unusable_configured_values() {
        for input in [
            "[a]\nhost = 'https://host.example'",
            "[a]\nhost = 'host:25565'",
            "[a]\nhost = '-bad.host'",
            "[a]\nhost = 'host..example'",
            "[a]\nhost = 'hostname/path'",
            "[a]\nhost = 'a b'",
            "[a]\nhost = ''",
            "[a]\nhost = '127.0.0.1'\njava_port = 0",
            "[a]\nhost = 'localhost'\nbedrock_port = 65536",
            "['../wrong']\nhost = 'localhost'",
            "[a]\nhost = 'localhost'\nbedrok_port = 19133",
        ] {
            assert!(
                toml::from_str::<HandoffDirectory>(input).is_err(),
                "{input}"
            );
        }

        let mut large = String::new();
        for i in 0..65 {
            writeln!(large, "[id{i}]\nhost = 'localhost'").unwrap();
        }
        assert!(toml::from_str::<HandoffDirectory>(&large).is_err());
    }
}
