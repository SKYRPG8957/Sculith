use serde::{Deserialize, Serialize};

/// Configuration for player data persistence.
///
/// Controls whether player data is saved and the save interval.
#[derive(Deserialize, Serialize)]
#[serde(default)]
pub struct PlayerDataConfig {
    /// Whether saving player data is enabled.
    pub save_player_data: bool,
    /// Allow authenticated players on opposite editions to agree on a shared save.
    pub allow_player_links: bool,
    /// Time interval in seconds between automatic player data saves.
    pub save_player_cron_interval: u64,
}

impl Default for PlayerDataConfig {
    fn default() -> Self {
        Self {
            save_player_data: true,
            allow_player_links: false,
            save_player_cron_interval: 300,
        }
    }
}
