use serde::{Deserialize, Deserializer, Serialize, Serializer, de};
use std::{fmt, net::Ipv4Addr, num::NonZeroU16, str::FromStr};

/// One shared Bedrock UDP socket, optionally forwarded from a different port.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UdpPorts {
    /// UDP port the client must connect to.
    pub public: NonZeroU16,
    /// UDP port on the server's own interface.
    pub local: NonZeroU16,
}

/// An explicit IPv4 destination for direct Bedrock connections.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PublicHost {
    /// Advertise this IPv4 address verbatim.
    Address(Ipv4Addr),
    /// Use the IPv4 address from this DNS name.
    Dns(String),
}

impl FromStr for PublicHost {
    type Err = &'static str;

    fn from_str(host: &str) -> Result<Self, Self::Err> {
        if let Ok(ip) = host.parse::<Ipv4Addr>() {
            if ip.is_unspecified() || ip.is_broadcast() || ip.is_multicast() {
                return Err("a unicast IPv4 address");
            }
            return Ok(Self::Address(ip));
        }
        let name = host.strip_suffix('.').unwrap_or(host);
        let valid = name.len() <= 253
            && name.bytes().any(|b| b.is_ascii_alphabetic())
            && name.split('.').all(|label| {
                (1..=63).contains(&label.len())
                    && !label.starts_with('-')
                    && !label.ends_with('-')
                    && label
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'-')
            });
        if !valid {
            return Err("a DNS name or IPv4 address without a URL scheme");
        }
        Ok(Self::Dns(host.to_ascii_lowercase()))
    }
}

impl FromStr for UdpPorts {
    type Err = &'static str;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let port = |text: &str| {
            if text.len() > 5 || !text.bytes().all(|b| b.is_ascii_digit()) {
                return Err("one UDP port from 1 to 65535 per field, without ranges");
            }
            text.parse::<NonZeroU16>()
                .map_err(|_| "a UDP port from 1 to 65535")
        };
        let mut fields = value.rsplit(':');
        let local = port(fields.next().unwrap_or_default())?;
        let public = fields.next().map(port).transpose()?.unwrap_or(local);
        if fields.next().is_some() {
            return Err("one port or public:local");
        }
        Ok(Self { public, local })
    }
}

impl fmt::Display for PublicHost {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Address(ip) => ip.fmt(f),
            Self::Dns(name) => f.write_str(name),
        }
    }
}

impl fmt::Display for UdpPorts {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.local == self.public {
            return self.local.fmt(f);
        }
        write!(f, "{}:{}", self.public, self.local)
    }
}

impl Serialize for PublicHost {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for PublicHost {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer)?
            .parse()
            .map_err(de::Error::custom)
    }
}

impl Serialize for UdpPorts {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for UdpPorts {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer)?
            .parse()
            .map_err(de::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::networking::bedrock::NetherNetConfig;

    #[test]
    fn udp_mapping_round_trips_without_changing_tcp() -> Result<(), Box<dyn std::error::Error>> {
        for (value, public, local) in [("20132", 20132, 20132), ("29132:20132", 29132, 20132)] {
            let config: NetherNetConfig = toml::from_str(&format!("udp_ports = {value:?}"))?;
            let ports = config.udp_ports.as_ref().ok_or("missing UDP mapping")?;
            assert_eq!(ports.to_string(), value);
            assert_eq!(ports.public.get(), public);
            assert_eq!(config.udp_address().port(), local);
            assert_eq!(config.address.port(), 19132);
            let encoded = toml::to_string(&config)?;
            let saved: NetherNetConfig = toml::from_str(&encoded)?;
            assert_eq!(saved.udp_ports, config.udp_ports);
        }
        Ok(())
    }

    #[test]
    fn public_endpoint_can_inherit_the_signaling_port() -> Result<(), Box<dyn std::error::Error>> {
        for host in ["198.51.100.74", "play.example.org", "play.example.org."] {
            let config: NetherNetConfig = toml::from_str(&format!("public_host = {host:?}"))?;
            assert_eq!(
                config
                    .public_host
                    .as_ref()
                    .ok_or("missing public host")?
                    .to_string(),
                host
            );
            assert_eq!(config.udp_address(), config.address);
            let saved: NetherNetConfig = toml::from_str(&toml::to_string(&config)?)?;
            assert_eq!(config.public_host, saved.public_host);
        }
        Ok(())
    }

    #[test]
    fn invalid_udp_targets_are_rejected() {
        for invalid in [
            "",
            "0",
            "65536",
            "1:0",
            "0:2",
            "19132-19133",
            "1:2:3",
            "+1234",
            "dns:19132",
        ] {
            assert!(invalid.parse::<UdpPorts>().is_err(), "{invalid}");
        }
        for invalid in [
            "",
            "999.1.1.1",
            "0.0.0.0",
            "224.0.0.1",
            "255.255.255.255",
            "[::1]",
            "::1",
            ".",
            "-a.test",
            "a..test",
            "a-.test",
            "a/b",
            "http://example.org",
            "user@example.org",
            "a test",
            "example.org:19132",
        ] {
            assert!(invalid.parse::<PublicHost>().is_err(), "{invalid}");
        }
        for invalid in ["a".repeat(64), "a.".repeat(128)] {
            assert!(invalid.parse::<PublicHost>().is_err());
        }
    }
}
