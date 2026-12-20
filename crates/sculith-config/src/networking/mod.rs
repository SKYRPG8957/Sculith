use handoff::HandoffDirectory;
use management::ManagementServerConfig;
use proxy::ProxyConfig;
use query::QueryConfig;
use serde::{Deserialize, Serialize};

use crate::LANBroadcastConfig;
use bedrock::BedrockConfig;
use java::JavaConfig;

/// Authentication configuration.
pub mod auth;
/// Bedrock protocol networking configuration.
pub mod bedrock;
/// Packet compression configuration.
pub mod compression;
/// Named destinations for opt-in cross-server client transfers.
pub mod handoff;
/// Java protocol networking configuration.
pub mod java;
/// LAN broadcast discovery configuration.
pub mod lan_broadcast;
/// Management server (MSMP) configuration.
pub mod management;
/// Reverse proxy and BungeeCord/Velocity configuration.
pub mod proxy;
/// GS4 Query protocol configuration.
pub mod query;

/// Packet limiter configuration.
pub mod packet_limiter;
pub use packet_limiter::PacketLimiterConfig;

/// Configuration for server networking features.
///
/// Covers authentication, query, management protocol, proxying, packet compression,
/// and LAN broadcast behaviour.
#[derive(Deserialize, Serialize, Default)]
#[serde(default)]
pub struct NetworkingConfig {
    /// Query protocol settings for server status requests.
    pub query: QueryConfig,
    /// Management server (MSMP) configuration.
    pub management: ManagementServerConfig,
    /// Proxy-related networking settings.
    pub proxy: ProxyConfig,
    /// Operator-configured named transfer destinations.
    pub handoff: HandoffDirectory,
    /// LAN broadcast settings.
    pub lan_broadcast: LANBroadcastConfig,
    /// Java Edition configuration settings.
    pub java: JavaConfig,
    /// Bedrock Edition configuration settings.
    pub bedrock: BedrockConfig,
}

impl NetworkingConfig {
    /// Highest shared population reachable through any enabled listener.
    /// Both listeners count the same players. Zero on an enabled listener
    /// means unlimited, just as in its admission check.
    #[must_use]
    pub const fn shared_max_players(&self) -> u32 {
        let java = self.java.max_players;
        let bedrock = self.bedrock.max_players;
        match (self.java.enabled, self.bedrock.enabled) {
            (true, true) if java == 0 || bedrock == 0 => 0,
            (true, true) if bedrock > java => bedrock,
            (true, _) => java,
            (false, true) => bedrock,
            (false, false) => 0,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::NetworkingConfig;

    #[test]
    fn shared_capacity_counts_only_open_listeners_and_never_sums_caps() {
        let mut net = NetworkingConfig::default();
        net.java.max_players = 1000;
        net.bedrock.max_players = 2000;
        net.bedrock.enabled = true;
        net.java.enabled = false;
        assert_eq!(net.shared_max_players(), 2000);
        net.java.enabled = true;
        assert_eq!(net.shared_max_players(), 2000);
        net.bedrock.max_players = 250;
        assert_eq!(net.shared_max_players(), 1000);
        net.bedrock.max_players = 0;
        assert_eq!(net.shared_max_players(), 0);
        net.bedrock.enabled = false;
        assert_eq!(net.shared_max_players(), 1000);
    }
}
