//! Configuration management and serialization for the Sculith server.
#![deny(missing_docs)]
#![deny(clippy::unwrap_used)]
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used, clippy::panic))]

use fun::FunConfig;

use logging::LoggingConfig;
use recipe::RecipeConfig;
use sculith_util::world_seed::Seed;
use sculith_util::{Difficulty, GameMode, PermissionLvl, random};
use serde::{Deserialize, Serialize, de::DeserializeOwned};

use std::path::PathBuf;
use std::{fs, num::NonZero, path::Path};
use tracing::{debug, error, warn};

/// Fun and experimental configuration options.
pub mod fun;
/// Server logging configuration options.
pub mod logging;
/// Networking and protocol configuration options.
pub mod networking;
/// Plugin management configuration options.
pub mod plugins;
/// Recipe system configuration options.
pub mod recipe;

/// Resource pack configuration options.
pub mod resource_pack;

pub use chat::{AntiSpamConfig, ChatConfig};
pub use commands::{CommandOverride, CommandsConfig};
pub use networking::auth::AuthenticationConfig;
pub use networking::bedrock::BedrockConfig;
pub use networking::compression::CompressionConfig;
pub use networking::java::JavaConfig;
pub use networking::lan_broadcast::LANBroadcastConfig;
pub use networking::management::ManagementServerConfig;
pub use networking::packet_limiter::PacketLimiterConfig;
pub use plugins::{PluginOverride, PluginsConfig};
pub use pvp::PVPConfig;
pub use server_links::ServerLinksConfig;
pub use telemetry::TelemetryConfig;
pub use update_checker::UpdateCheckerConfig;

/// Telemetry configuration options.
pub mod telemetry;
/// Update checker configuration options.
pub mod update_checker;

mod commands;

mod chat;
/// Chunk loading and saving configuration options.
pub mod chunk;
/// Lighting engine configuration options.
pub mod lighting;
/// Operator permission level configuration options.
pub mod op;

mod advancement;
mod player_data;
mod pvp;
mod server_links;
/// Whitelist configuration options.
pub mod whitelist;
/// World generation and dimension configuration options.
pub mod world;

use advancement::AdvancementConfig;
use networking::NetworkingConfig;
use player_data::PlayerDataConfig;
use resource_pack::ResourcePackConfig;
use world::LevelConfig;

/// Root configuration container for Sculith server settings.
#[derive(Deserialize, Serialize, Default)]
#[serde(default)]
pub struct SculithConfig {
    /// Core basic configuration settings.
    #[serde(flatten)]
    pub basic: BasicConfiguration,
    /// Advanced and feature-specific configuration settings.
    #[serde(flatten)]
    pub advanced: AdvancedConfiguration,
    /// Anonymous telemetry configuration settings.
    #[serde(default)]
    pub telemetry: TelemetryConfig,
}

impl SculithConfig {
    /// Check the operator's file before applying the normal first-run defaults.
    ///
    /// # Errors
    /// Returns an error if the file cannot be read, parsed, or created.
    pub fn load_for_check(dir: &Path) -> std::io::Result<Self> {
        let path = dir.join(Self::get_path());
        let legacy = dir.join("pumpkin.toml");
        let input = if path.try_exists()? { &path } else { &legacy };
        if input.try_exists()? {
            let raw = fs::read_to_string(input)?;
            toml::from_str::<Self>(&raw).map_err(|err| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("{}: {err}", input.display()),
                )
            })?;
        }
        let config = Self::load(dir);
        fs::metadata(&path)?;
        Ok(config)
    }
}

impl LoadConfiguration for SculithConfig {
    fn get_path() -> &'static Path {
        Path::new("sculith.toml")
    }

    fn validate(&self) {
        self.basic.validate();
        self.advanced.validate();
        self.telemetry.validate();

        let Some(min_vd) = NonZero::new(2) else {
            return;
        };
        let Some(max_vd) = NonZero::new(64) else {
            return;
        };

        // Validate Java
        assert!(
            self.advanced.networking.java.keep_alive_time > 0,
            "Java Keep alive time must be greater than 0"
        );
        assert!(
            self.advanced.networking.java.view_distance >= min_vd,
            "Java View distance must be at least 2"
        );
        assert!(
            self.advanced.networking.java.view_distance <= max_vd,
            "Java View distance must be less than 64"
        );
        if self.advanced.networking.java.online_mode {
            assert!(
                self.advanced.networking.java.encryption,
                "When online mode is enabled, encryption must be enabled"
            );
        }

        // Validate Bedrock
        assert!(
            self.advanced.networking.bedrock.view_distance >= min_vd,
            "Bedrock View distance must be at least 2"
        );
        assert!(
            self.advanced.networking.bedrock.view_distance <= max_vd,
            "Bedrock View distance must be less than 64"
        );
        if self.basic.allow_chat_reports {
            assert!(
                self.advanced.networking.java.online_mode,
                "When allow_chat_reports is enabled, java.online_mode must be enabled"
            );
        }
    }
}

/// Advanced configuration for optional and feature-specific server settings.
///
/// Allows enabling/disabling features, customizing behaviour, and
/// tweaking performance or experimental options.
///
/// `Important`: The configuration should match vanilla by default.
#[derive(Deserialize, Serialize, Default)]
#[serde(default)]
pub struct AdvancedConfiguration {
    /// Sculith-only extensions; absence keeps each optional path off.
    pub extensions: ExtensionsConfig,
    /// Vanilla systems may be reduced explicitly; defaults leave them enabled.
    pub vanilla: VanillaConfig,
    /// Logging-related configuration such as log levels and output behaviour.
    pub logging: LoggingConfig,
    /// Resource pack configuration, including enforcement and pack metadata.
    pub resource_pack: ResourcePackConfig,
    /// World and level-related settings beyond basic configuration.
    pub world: LevelConfig,
    /// Networking-related features such as compression, authentication, and LAN broadcast.
    pub networking: NetworkingConfig,
    /// Command system configuration, including availability and permissions.
    pub commands: CommandsConfig,
    /// Chat-related features such as formatting, filtering, and message behaviour.
    pub chat: ChatConfig,
    /// Player-vs-player rules and mechanics.
    pub pvp: PVPConfig,
    /// Server links configuration exposed to clients.
    pub server_links: ServerLinksConfig,
    /// Persistent player data handling and storage behaviour.
    pub player_data: PlayerDataConfig,
    /// Optional fun and experimental features.
    pub fun: FunConfig,
    /// Recipe-related configuration.
    pub recipe: RecipeConfig,
    /// Plugin-related configuration.
    pub plugins: PluginsConfig,
    /// Advancement configuration
    pub advancement: AdvancementConfig,
    /// Update checker configuration.
    pub update_checker: UpdateCheckerConfig,
}

/// Startup policy for individually configurable vanilla systems.
#[derive(Debug, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct VanillaConfig {
    /// Mob simulation policy, with optional exact entity-type overrides.
    pub mob_ai: MobAiConfig,
    /// Startup policy for natural weather, independent of manual weather commands.
    pub weather: VanillaWeatherConfig,
    /// Startup policy for natural and chunk-generation spawners.
    pub natural_spawn: VanillaSpawnConfig,
    /// Startup policy for unscheduled random block and fluid ticks.
    pub random_ticks: VanillaRandomTickConfig,
    /// Startup policy for passive block damage caused by stepping or landing.
    pub block_trampling: VanillaBlockTramplingConfig,
    /// Optional interactions of dropped item and experience entities.
    pub dropped_entities: VanillaDroppedEntityConfig,
}

/// Independent from item and experience pickup, spawn, physics, and expiry.
#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct VanillaDroppedEntityConfig {
    /// Master switch for these optional dropped-entity behaviors.
    pub enabled: bool,
    /// Let nearby dropped item stacks merge.
    pub item_merge: bool,
    /// Let experience orbs seek nearby players.
    pub experience_attraction: bool,
}

impl Default for VanillaDroppedEntityConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            item_merge: true,
            experience_attraction: true,
        }
    }
}

impl VanillaDroppedEntityConfig {
    /// Whether dropped item stacks may combine.
    #[must_use]
    pub const fn allows_item_merge(self) -> bool {
        self.enabled && self.item_merge
    }

    /// Whether experience orbs may accelerate toward nearby players.
    #[must_use]
    pub const fn allows_experience_attraction(self) -> bool {
        self.enabled && self.experience_attraction
    }
}

/// Optional trampling, independent of fall damage and deliberate block breaks.
#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct VanillaBlockTramplingConfig {
    /// Master switch for the trampling effects below.
    pub enabled: bool,
    /// Landing on farmland may turn it into dirt.
    pub farmland: bool,
    /// Stepping or landing on turtle eggs may crack them.
    pub turtle_eggs: bool,
}

impl Default for VanillaBlockTramplingConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            farmland: true,
            turtle_eggs: true,
        }
    }
}

impl VanillaBlockTramplingConfig {
    /// Whether the farmland landing effect is allowed.
    #[must_use]
    pub const fn allows_farmland(self) -> bool {
        self.enabled && self.farmland
    }

    /// Whether passive turtle egg trampling is allowed.
    #[must_use]
    pub const fn allows_turtle_eggs(self) -> bool {
        self.enabled && self.turtle_eggs
    }
}

/// Operators may disable random samples without changing the saved gamerule.
#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct VanillaRandomTickConfig {
    /// Master switch for both random tick sources.
    pub enabled: bool,
    /// Random block callbacks, such as crop growth and leaf decay.
    pub blocks: bool,
    /// Random fluid callbacks, such as lava ignition.
    pub fluids: bool,
}

impl Default for VanillaRandomTickConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            blocks: true,
            fluids: true,
        }
    }
}

impl VanillaRandomTickConfig {
    /// Effective (block, fluid) sources after applying the master switch.
    #[must_use]
    pub const fn sources(self) -> (bool, bool) {
        (self.enabled && self.blocks, self.enabled && self.fluids)
    }
}

/// Startup switches for natural spawn sources; entity registration stays enabled.
#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct VanillaSpawnConfig {
    /// Master switch overriding all spawn sources listed below.
    pub enabled: bool,
    /// Ordinary per-chunk natural mob spawning.
    pub ambient: bool,
    /// Biome mobs generated with new chunks.
    pub chunk_generation: bool,
    /// The Overworld phantom spawner.
    pub phantom: bool,
    /// The Overworld cat spawner.
    pub cat: bool,
    /// The Overworld village siege spawner.
    pub village_siege: bool,
    /// The Overworld wandering trader spawner.
    pub wandering_trader: bool,
}

impl Default for VanillaSpawnConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            ambient: true,
            chunk_generation: true,
            phantom: true,
            cat: true,
            village_siege: true,
            wandering_trader: true,
        }
    }
}

impl VanillaSpawnConfig {
    /// Resolve the startup policy so the master switch wins over all leaves.
    #[must_use]
    pub const fn effective(self) -> Self {
        if self.enabled {
            return self;
        }
        Self {
            enabled: false,
            ambient: false,
            chunk_generation: false,
            phantom: false,
            cat: false,
            village_siege: false,
            wandering_trader: false,
        }
    }
}

/// Optional natural weather simulation; presentation and saved state stay available.
#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct VanillaWeatherConfig {
    /// Master switch for all natural weather work below.
    pub enabled: bool,
    /// Automatic rain and thunder timer progression.
    pub cycle: bool,
    /// Natural lightning selection and spawning.
    pub lightning: bool,
    /// Precipitation block effects, such as freezing and snow accumulation.
    pub precipitation: bool,
}

impl Default for VanillaWeatherConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            cycle: true,
            lightning: true,
            precipitation: true,
        }
    }
}

impl VanillaWeatherConfig {
    /// Whether automatic weather timers may advance.
    #[must_use]
    pub const fn allows_cycle(self) -> bool {
        self.enabled && self.cycle
    }

    /// Whether natural lightning checks may run.
    #[must_use]
    pub const fn allows_lightning(self) -> bool {
        self.enabled && self.lightning
    }

    /// Whether natural precipitation may change blocks.
    #[must_use]
    pub const fn allows_precipitation(self) -> bool {
        self.enabled && self.precipitation
    }
}

/// AI defaults to enabled globally and for every unlisted mob type.
#[derive(Debug, Deserialize, Serialize)]
#[serde(default)]
pub struct MobAiConfig {
    /// Global master switch. No per-mob override can bypass false.
    pub enabled: bool,
    /// Exact vanilla mob names alongside `enabled`, for example `zombie=false`.
    #[serde(flatten)]
    pub entity_types: std::collections::BTreeMap<String, bool>,
}

impl Default for MobAiConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            entity_types: std::collections::BTreeMap::new(),
        }
    }
}

/// Operator policy for optional server extensions, loaded at startup.
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct ExtensionsConfig {
    /// Send packet-only distant scenery to opted-in Bedrock clients with the required pack.
    pub bedrock_distant_terrain: bool,
    /// Allow native host consumers to query and warm Sculith's saved surface summaries.
    pub cached_terrain_api: bool,
    /// Allow speculative reads of saved surface summaries when the scenery worker is enabled.
    pub terrain_summary_prefetch: bool,
}

impl ExtensionsConfig {
    /// Speculative work must never bypass the operator's scenery switch.
    #[must_use]
    pub const fn allows_terrain_prefetch(&self) -> bool {
        self.bedrock_distant_terrain && self.terrain_summary_prefetch
    }
}

/// Basic configuration for core server settings.
///
/// Covers edition support, world, networking, gameplay rules, and security options.
#[derive(Serialize, Deserialize)]
#[serde(default)]
pub struct BasicConfiguration {
    /// Sculith content selection. "auto" loads the installed Vanilla pack if present.
    pub vanilla_modules: String,
    /// Pack root for embedded servers. It cannot be redirected by server.properties.
    #[serde(skip)]
    pub packs_directory: PathBuf,
    /// The seed for the world generation.
    pub seed: Seed,
    /// The default game difficulty.
    pub default_difficulty: Difficulty,
    /// The op level assigned by the /op command.
    pub op_permission_level: PermissionLvl,
    /// Whether the Nether dimension is enabled.
    pub allow_nether: bool,
    /// Whether the End dimension is enabled.
    pub allow_end: bool,
    /// Whether the server is in hardcore mode.
    pub hardcore: bool,
    /// The server's ticks per second.
    pub tps: f32,
    /// The default gamemode for players.
    pub default_gamemode: GameMode,
    /// If the server forces the gamemode on-join.
    pub force_gamemode: bool,
    /// Whether to remove IPs from logs or not.
    pub scrub_ips: bool,
    /// Whether to use a server favicon.
    pub use_favicon: bool,
    /// Path to optional server favicon.
    pub favicon_path: Option<String>,
    /// The default level name
    pub default_level_name: String,
    /// Whether chat messages should be signed or not.
    pub allow_chat_reports: bool,
    /// Whether to enable the whitelist.
    pub white_list: bool,
    /// Whether to enforce the whitelist.
    pub enforce_whitelist: bool,
    /// Whether this server accepts incoming transfers from other servers.
    #[serde(alias = "accepts-transfers", alias = "accepts_transfers")]
    pub accepts_transfers: bool,
    /// The radius of the spawn protection area around the world spawn point.
    /// Players without operator privileges cannot break or place blocks within this radius.
    /// Set to 0 to disable spawn protection.
    pub spawn_protection: u32,
}

impl Default for BasicConfiguration {
    fn default() -> Self {
        Self {
            vanilla_modules: "auto".into(),
            packs_directory: PathBuf::from("packs"),
            seed: Seed(random::get_seed()),
            default_difficulty: Difficulty::Normal,
            op_permission_level: PermissionLvl::Four,
            allow_nether: true,
            allow_end: true,
            hardcore: false,
            tps: 20.0,
            default_gamemode: GameMode::Survival,
            force_gamemode: false,
            scrub_ips: true,
            use_favicon: true,
            favicon_path: None,
            default_level_name: "world".to_string(),
            allow_chat_reports: false,
            white_list: false,
            enforce_whitelist: false,
            accepts_transfers: true,
            spawn_protection: 16,
        }
    }
}

impl BasicConfiguration {
    /// Returns the path to the server's default world folder.
    #[must_use]
    pub fn get_world_path(&self) -> PathBuf {
        PathBuf::from(&self.default_level_name)
    }

    /// Validates basic configuration options.
    pub const fn validate(&self) {}
}

impl AdvancedConfiguration {
    /// Validates advanced configuration options.
    pub const fn validate(&self) {
        //self.resource_pack.validate();
    }
}

/// Trait for loading and validating configuration from a TOML file.
///
/// Provides default implementations for loading, merging with defaults,
/// and writing missing values back to disk. Also requires validation logic.
pub trait LoadConfiguration {
    /// Load configuration from the given directory.
    ///
    /// Creates the directory if it doesn't exist, reads the TOML file,
    /// merges it with defaults, writes missing fields, and validates the result.
    #[must_use]
    // NOTE: Logger may not be ready.
    #[expect(clippy::print_stdout)]
    fn load(config_dir: &Path) -> Self
    where
        Self: Sized + Default + Serialize + DeserializeOwned,
    {
        if !config_dir.exists() {
            debug!("creating new config root folder");
            let _ = fs::create_dir(config_dir);
        }

        let path = config_dir.join(Self::get_path());

        let legacy = config_dir.join("pumpkin.toml");
        let input = if path.exists() || !legacy.is_file() {
            &path
        } else {
            &legacy
        };
        let config = if input.is_file() {
            let file_content = match fs::read_to_string(input) {
                Ok(content) => content,
                Err(err) => {
                    error!(
                        "Couldn't read configuration file at {}: {err}",
                        input.display()
                    );
                    return Self::default();
                }
            };

            let parsed_toml_value: toml::Value = match toml::from_str(&file_content) {
                Ok(val) => val,
                Err(err) => {
                    error!(
                        "Couldn't parse TOML at {}. Reason: {err}. Using default config.",
                        input.display()
                    );
                    return Self::default();
                }
            };

            let (merged_config, changed) = Self::merge_with_default_toml(parsed_toml_value);

            if changed || input != &path {
                let file_name = path.file_name().map_or_else(
                    || path.display().to_string(),
                    |f| f.to_string_lossy().into_owned(),
                );
                println!(
                    "{file_name} changed because values were missing. The missing values were filled with default values."
                );
                match toml::to_string(&merged_config) {
                    Ok(toml_str) => {
                        if let Err(err) = fs::write(&path, toml_str) {
                            warn!(
                                "Couldn't write merged config to {}. Reason: {}",
                                path.display(),
                                err
                            );
                        }
                    }
                    Err(err) => {
                        warn!(
                            "Couldn't serialize merged config for {}. Reason: {}",
                            path.display(),
                            err
                        );
                    }
                }
            }

            merged_config
        } else {
            let content = Self::default();
            match toml::to_string(&content) {
                Ok(toml_str) => {
                    if let Err(err) = fs::write(&path, toml_str) {
                        warn!(
                            "Couldn't write default config to {:?}. Reason: {}",
                            path.display(),
                            err
                        );
                    }
                }
                Err(err) => {
                    warn!(
                        "Couldn't serialize default config for {:?}. Reason: {}",
                        path.display(),
                        err
                    );
                }
            }

            content
        };

        config.validate();
        config
    }

    /// Merge a parsed TOML value with the default configuration.
    ///
    /// Returns the merged configuration and a flag indicating if any values were filled.
    #[must_use]
    fn merge_with_default_toml(parsed_toml: toml::Value) -> (Self, bool)
    where
        Self: Sized + Default + Serialize + DeserializeOwned,
    {
        let default_config = Self::default();

        let Ok(default_toml_value) = toml::Value::try_from(&default_config) else {
            return (default_config, false);
        };

        let (merged_value, changed) = Self::merge_toml_values(default_toml_value, parsed_toml);

        let config = merged_value.try_into().unwrap_or_else(|_| Self::default());

        (config, changed)
    }

    /// Merge two TOML values recursively.
    ///
    /// Base is treated as default; overlay overwrites values.
    #[must_use]
    fn merge_toml_values(base: toml::Value, overlay: toml::Value) -> (toml::Value, bool) {
        match (base, overlay) {
            (toml::Value::Table(mut base_table), toml::Value::Table(overlay_table)) => {
                let mut changed = false;

                for key in base_table.keys() {
                    if !overlay_table.contains_key(key) {
                        changed = true;
                        break;
                    }
                }

                for (key, overlay_value) in overlay_table {
                    if let Some(base_value) = base_table.get(&key).cloned() {
                        let (merged_value, value_changed) =
                            Self::merge_toml_values(base_value, overlay_value);
                        base_table.insert(key, merged_value);
                        if value_changed {
                            changed = true;
                        }
                    } else {
                        base_table.insert(key, overlay_value);
                    }
                }
                (toml::Value::Table(base_table), changed)
            }
            (_, overlay) => (overlay, false),
        }
    }

    /// Returns the path to the configuration file relative to the config directory.
    fn get_path() -> &'static Path;

    /// Validates the configuration after loading or merging.
    fn validate(&self);
}

#[cfg(test)]
mod tests {
    use toml::from_str;

    use super::{BasicConfiguration, SculithConfig};

    #[test]
    fn vanilla_mob_ai_defaults_on_and_reads_exact_overrides() {
        let config: SculithConfig = from_str("").unwrap();
        assert!(config.advanced.vanilla.mob_ai.enabled);
        assert!(config.advanced.vanilla.mob_ai.entity_types.is_empty());
        let config: SculithConfig =
            from_str("[vanilla.mob_ai]\nenabled = false\nzombie = true").unwrap();
        assert!(!config.advanced.vanilla.mob_ai.enabled);
        assert_eq!(
            config.advanced.vanilla.mob_ai.entity_types.get("zombie"),
            Some(&true)
        );
    }

    #[test]
    fn natural_spawn_startup_switches_round_trip() {
        let config: SculithConfig = from_str(
            "[vanilla.natural_spawn]\nambient = false\nchunk_generation = false\ncat = false",
        )
        .unwrap();
        let value = toml::Value::try_from(&config.advanced.vanilla).unwrap();
        let spawn = value.get("natural_spawn").expect("natural spawn policy");
        for (key, expected) in [
            ("enabled", true),
            ("ambient", false),
            ("chunk_generation", false),
            ("cat", false),
            ("phantom", true),
            ("village_siege", true),
            ("wandering_trader", true),
        ] {
            assert_eq!(
                spawn.get(key).and_then(toml::Value::as_bool),
                Some(expected)
            );
        }
    }

    #[test]
    fn disabled_natural_spawn_parent_turns_off_every_source() {
        for (input, expected) in [
            ("", true),
            (
                "[vanilla.natural_spawn]\nenabled = false\nambient = true",
                false,
            ),
        ] {
            let config: SculithConfig = from_str(input).unwrap();
            let policy = config.advanced.vanilla.natural_spawn.effective();
            assert_eq!(
                [
                    policy.ambient,
                    policy.chunk_generation,
                    policy.phantom,
                    policy.cat,
                    policy.village_siege,
                    policy.wandering_trader,
                ],
                [expected; 6],
            );
        }
    }

    #[test]
    fn dropped_entity_policies_default_on_and_have_independent_leaves() {
        for (input, expected) in [
            ("", (true, true)),
            (
                "[vanilla.dropped_entities]\nitem_merge = false",
                (false, true),
            ),
            (
                "[vanilla.dropped_entities]\nexperience_attraction = false",
                (true, false),
            ),
            (
                "[vanilla.dropped_entities]\nenabled = false\nitem_merge = true\nexperience_attraction = true",
                (false, false),
            ),
        ] {
            let config: SculithConfig = from_str(input).unwrap();
            let policy = config.advanced.vanilla.dropped_entities;
            assert_eq!(
                (
                    policy.allows_item_merge(),
                    policy.allows_experience_attraction()
                ),
                expected
            );
            let value = toml::Value::try_from(&config.advanced.vanilla).unwrap();
            assert!(value.get("dropped_entities").is_some());
        }
    }

    #[test]
    fn block_trampling_defaults_on_and_parent_overrides_both_leaves() {
        for (input, expected) in [
            ("", (true, true)),
            ("[vanilla.block_trampling]\nfarmland = false", (false, true)),
            (
                "[vanilla.block_trampling]\nturtle_eggs = false",
                (true, false),
            ),
            (
                "[vanilla.block_trampling]\nenabled = false\nfarmland = true\nturtle_eggs = true",
                (false, false),
            ),
        ] {
            let config: SculithConfig = from_str(input).unwrap();
            let policy = config.advanced.vanilla.block_trampling;
            assert_eq!(
                (policy.allows_farmland(), policy.allows_turtle_eggs()),
                expected
            );
            let serialized = toml::Value::try_from(&config.advanced.vanilla).unwrap();
            assert!(serialized.get("block_trampling").is_some());
        }
    }

    #[test]
    fn random_tick_policy_defaults_and_parent_precedence() {
        for (input, expected) in [
            ("", (true, true)),
            ("[vanilla.random_ticks]\nblocks = false", (false, true)),
            ("[vanilla.random_ticks]\nfluids = false", (true, false)),
            (
                "[vanilla.random_ticks]\nenabled = false\nblocks = true\nfluids = true",
                (false, false),
            ),
            (
                "[vanilla.random_ticks]\nblocks = false\nfluids = false",
                (false, false),
            ),
        ] {
            let config: SculithConfig = from_str(input).unwrap();
            let policy = config.advanced.vanilla.random_ticks;
            assert_eq!(policy.sources(), expected);
            let value = toml::Value::try_from(&config.advanced.vanilla).unwrap();
            assert!(value.get("random_ticks").is_some());
        }
    }

    #[test]
    fn vanilla_weather_round_trips_defaults_and_leaf_switches() {
        for (input, expected) in [
            ("", [true, true, true, true]),
            (
                "[vanilla.weather]\nenabled = false\ncycle = true\nprecipitation = false",
                [false, true, true, false],
            ),
        ] {
            let config: SculithConfig = from_str(input).unwrap();
            let value = toml::Value::try_from(&config.advanced.vanilla).unwrap();
            let weather = value.get("weather").expect("weather startup policy");
            for (key, expected) in ["enabled", "cycle", "lightning", "precipitation"]
                .into_iter()
                .zip(expected)
            {
                assert_eq!(
                    weather.get(key).and_then(toml::Value::as_bool),
                    Some(expected)
                );
            }
        }
    }

    #[test]
    fn vanilla_weather_parent_overrides_leaves_and_defaults_on() {
        for (input, expected) in [
            ("", [true, true, true]),
            ("[vanilla.weather]\nenabled = false", [false, false, false]),
            ("[vanilla.weather]\nlightning = false", [true, false, true]),
            (
                "[vanilla.weather]\nprecipitation = false",
                [true, true, false],
            ),
            ("[vanilla.weather]\ncycle = false", [false, true, true]),
        ] {
            let config: SculithConfig = from_str(input).unwrap();
            let policy = config.advanced.vanilla.weather;
            assert_eq!(
                [
                    policy.allows_cycle(),
                    policy.allows_lightning(),
                    policy.allows_precipitation(),
                ],
                expected,
            );
        }
    }

    #[test]
    fn terrain_extensions_are_off_unless_explicitly_enabled() {
        let config: SculithConfig = from_str("").unwrap();
        assert!(!config.advanced.extensions.cached_terrain_api);
        assert!(!config.advanced.extensions.bedrock_distant_terrain);
        assert!(!config.advanced.extensions.allows_terrain_prefetch());
        let config: SculithConfig =
            from_str("[extensions]\ncached_terrain_api = true\nterrain_summary_prefetch = true")
                .unwrap();
        assert!(config.advanced.extensions.cached_terrain_api);
        assert!(!config.advanced.extensions.allows_terrain_prefetch());
        let config: SculithConfig = from_str(
            "[extensions]\nbedrock_distant_terrain = true\nterrain_summary_prefetch = true",
        )
        .unwrap();
        assert!(config.advanced.extensions.allows_terrain_prefetch());
        assert!(!config.advanced.extensions.cached_terrain_api);
    }

    #[test]
    fn accepts_transfers_defaults_to_true() {
        let config: BasicConfiguration = BasicConfiguration::default();
        assert!(config.accepts_transfers);
    }

    #[test]
    fn accepts_transfers_reads_vanilla_aliases() {
        let config: BasicConfiguration = from_str("accepts-transfers = false").unwrap();
        assert!(!config.accepts_transfers);

        let config: BasicConfiguration = from_str("accepts_transfers = false").unwrap();
        assert!(!config.accepts_transfers);
    }
}
