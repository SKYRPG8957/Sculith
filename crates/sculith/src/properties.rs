use sculith_config::{
    SculithConfig,
    networking::bedrock::{PublicHost, UdpPorts},
    world::WorldPreset,
};
use sculith_util::{Difficulty, GameMode, PermissionLvl, world_seed::Seed};
use sculith_world::chunk_system::chunk_loading::ChunkLoading;
use std::{
    collections::BTreeMap,
    fmt::Write as _,
    io,
    net::{IpAddr, Ipv4Addr},
    num::{NonZeroU8, NonZeroU16},
    path::Path,
    str::FromStr,
};

mod advanced;
mod storage;

pub use storage::load;

pub const FILE_NAME: &str = "server.properties";
const MAX_SIMULATION_DISTANCE: u8 = sculith_data::chunk_view_lut::MAX_CHEBYSHEV_RADIUS
    - (ChunkLoading::MAX_LEVEL - ChunkLoading::FULL_CHUNK_LEVEL - 1).cast_unsigned();

#[derive(Clone, Copy)]
pub enum LoadMode {
    Check,
    Run,
    InitializeProperties,
}

enum Property {
    BedrockEnabled(bool),
    ServerName(String),
    ServerIp(IpAddr),
    ServerPort(NonZeroU16),
    ServerPublicIp(PublicHost),
    ServerUdpPorts(UdpPorts),
    NetherNetDiagnostics(bool),
    MaxPlayers(u32),
    OnlineMode(bool),
    ViewDistance(NonZeroU8),
    TickDistance(NonZeroU8),
    LevelName(String),
    LevelSeed(Seed),
    LevelType(WorldPreset),
    SpawnMobs(bool),
    SpawnMonsters(bool),
    GenerateStructures(bool),
    VanillaModules(String),
    GameMode(GameMode),
    ForceGameMode(bool),
    Difficulty(Difficulty),
    AllowList(bool),
    AllowPlayerLinks(bool),
    WhiteListAlias(bool),
    EnforceWhitelist(bool),
    OperatorPermissionLevel(PermissionLvl),
    BroadcastConsoleToOps(bool),
    AllowNether(bool),
    AllowEnd(bool),
    Pvp(bool),
    AllowFlight(bool),
    SpawnProtection(u32),
    UpdateChecks(bool),
    JavaEnabled(bool),
    JavaIp(IpAddr),
    JavaPort(NonZeroU16),
    JavaMotd(String),
    JavaMaxPlayers(u32),
    JavaOnlineMode(bool),
    JavaViewDistance(NonZeroU8),
    JavaSimulationDistance(NonZeroU8),
}

#[derive(Default)]
struct Properties {
    fields: Vec<Property>,
    ignored: Vec<String>,
    engine: toml::Table,
    versioned: bool,
}

impl Properties {
    #[expect(
        clippy::too_many_lines,
        reason = "standard keys map directly to typed settings"
    )]
    fn parse(path: &Path, raw: &str) -> io::Result<Self> {
        let mut entries = BTreeMap::new();
        let mut engine_lines = Vec::new();
        for (index, line) in raw.trim_start_matches('\u{feff}').lines().enumerate() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let number = index + 1;
            if line.starts_with(advanced::PREFIX) {
                engine_lines.push((number, line));
                continue;
            }
            let (key, value) = line
                .split_once('=')
                .map(|(key, value)| (key.trim(), value.trim()))
                .filter(|(key, _)| !key.is_empty())
                .ok_or_else(|| invalid(path, number, "expected key=value"))?;
            if entries.insert(key, (number, value)).is_some() && key == advanced::VERSION_KEY {
                return Err(invalid(path, number, "duplicate config-version"));
            }
        }

        split_legacy_udp_target(path, &mut entries)?;
        let mut properties = Self {
            engine: advanced::parse_engine(path, &engine_lines)?,
            ..Self::default()
        };
        for (key, (line, value)) in entries {
            let entry = Entry {
                path,
                line,
                key,
                value,
            };
            let property = match key {
                advanced::VERSION_KEY => {
                    if value != advanced::VERSION {
                        return Err(invalid(path, line, "unsupported config-version"));
                    }
                    properties.versioned = true;
                    continue;
                }
                "bedrock-enabled" => Property::BedrockEnabled(entry.boolean()?),
                "nethernet-diagnostics" => Property::NetherNetDiagnostics(entry.boolean()?),
                "server-name" if valid_server_name(value) => Property::ServerName(value.to_owned()),
                "server-name" => return Err(entry.invalid("a name without a semicolon")),
                "server-ip" => Property::ServerIp(entry.ip()?),
                "server-port" => Property::ServerPort(entry.parse("a port from 1 to 65535")?),
                "server-public-ip" | "server-udp-ports" | "level-seed" if value.is_empty() => {
                    continue;
                }
                "server-public-ip" => Property::ServerPublicIp(
                    value
                        .parse::<PublicHost>()
                        .map_err(|reason| entry.invalid(reason))?,
                ),
                "server-udp-ports" => Property::ServerUdpPorts(
                    value
                        .parse::<UdpPorts>()
                        .map_err(|reason| entry.invalid(reason))?,
                ),
                "max-players" => Property::MaxPlayers(entry.parse("a nonnegative player limit")?),
                "online-mode" => Property::OnlineMode(entry.boolean()?),
                "view-distance" => Property::ViewDistance(entry.view_distance()?),
                "tick-distance" => Property::TickDistance(entry.simulation_distance()?),
                "level-name" if !value.is_empty() && valid_line(value) => {
                    Property::LevelName(value.to_owned())
                }
                "level-name" => return Err(entry.invalid("a world folder")),
                "level-seed" => Property::LevelSeed(Seed::from(value)),
                "level-type" => Property::LevelType(entry.level_type()?),
                "vanilla-modules"
                    if !value.is_empty() && value.len() <= 65536 && valid_line(value) =>
                {
                    Property::VanillaModules(value.to_owned())
                }
                "vanilla-modules" => {
                    return Err(entry.invalid("auto, all, none, or a list of modules"));
                }
                "spawn-mobs" => Property::SpawnMobs(entry.boolean()?),
                "spawn-monsters" => Property::SpawnMonsters(entry.boolean()?),
                "generate-structures" => Property::GenerateStructures(entry.boolean()?),
                "gamemode" => {
                    Property::GameMode(entry.parse("survival, creative, adventure, or spectator")?)
                }
                "force-gamemode" => Property::ForceGameMode(entry.boolean()?),
                "difficulty" => {
                    Property::Difficulty(entry.parse("peaceful, easy, normal, or hard")?)
                }
                "allow-list" => Property::AllowList(entry.boolean()?),
                "allow-player-links" => Property::AllowPlayerLinks(entry.boolean()?),
                "white-list" => Property::WhiteListAlias(entry.boolean()?),
                "enforce-whitelist" => Property::EnforceWhitelist(entry.boolean()?),
                "op-permission-level" => {
                    Property::OperatorPermissionLevel(entry.operator_permission_level()?)
                }
                "broadcast-console-to-ops" => Property::BroadcastConsoleToOps(entry.boolean()?),
                "allow-nether" => Property::AllowNether(entry.boolean()?),
                "allow-end" => Property::AllowEnd(entry.boolean()?),
                "pvp" => Property::Pvp(entry.boolean()?),
                "allow-flight" => Property::AllowFlight(entry.boolean()?),
                "spawn-protection" => {
                    Property::SpawnProtection(entry.parse("a nonnegative block radius")?)
                }
                "update-checks" => Property::UpdateChecks(entry.boolean()?),
                "java-enabled" => Property::JavaEnabled(entry.boolean()?),
                "java-ip" => Property::JavaIp(entry.ip()?),
                "java-port" => Property::JavaPort(entry.parse("a port from 1 to 65535")?),
                "java-motd" if valid_line(value) => Property::JavaMotd(value.to_owned()),
                "java-motd" => return Err(entry.invalid("a single-line message")),
                "java-max-players" => {
                    Property::JavaMaxPlayers(entry.parse("a nonnegative player limit")?)
                }
                "java-online-mode" => Property::JavaOnlineMode(entry.boolean()?),
                "java-view-distance" => Property::JavaViewDistance(entry.view_distance()?),
                "java-simulation-distance" => {
                    Property::JavaSimulationDistance(entry.simulation_distance()?)
                }
                "transport" if value.eq_ignore_ascii_case("nethernet") => continue,
                "transport" => return Err(entry.invalid("nethernet")),
                _ => {
                    properties.ignored.push(key.to_owned());
                    continue;
                }
            };
            properties.fields.push(property);
        }
        Ok(properties)
    }

    #[expect(
        clippy::print_stderr,
        reason = "configuration is loaded before logging starts"
    )]
    fn apply(self, config: &mut SculithConfig) {
        let basic = &mut config.basic;
        let world = &mut config.advanced.world;
        let bedrock = &mut config.advanced.networking.bedrock;
        let java = &mut config.advanced.networking.java;
        let allow_list_present = self
            .fields
            .iter()
            .any(|field| matches!(field, Property::AllowList(_)));
        for field in self.fields {
            match field {
                Property::BedrockEnabled(value) => bedrock.enabled = value,
                Property::ServerName(value) => bedrock.motd = value,
                Property::ServerIp(value) => bedrock.nethernet.address.set_ip(value),
                Property::ServerPort(value) => bedrock.nethernet.address.set_port(value.get()),
                Property::ServerPublicIp(value) => bedrock.nethernet.public_host = Some(value),
                Property::ServerUdpPorts(value) => bedrock.nethernet.udp_ports = Some(value),
                Property::NetherNetDiagnostics(value) => bedrock.nethernet.diagnostics = value,
                Property::MaxPlayers(value) => bedrock.max_players = value,
                Property::OnlineMode(value) => bedrock.online_mode = value,
                Property::ViewDistance(value) => bedrock.view_distance = value,
                Property::TickDistance(value) => bedrock.simulation_distance = value,
                Property::LevelName(value) => basic.default_level_name = value,
                Property::LevelSeed(value) => basic.seed = value,
                Property::VanillaModules(value) => basic.vanilla_modules = value,
                Property::LevelType(value) => world.generator = value,
                Property::SpawnMobs(value) => world.spawn_mobs = Some(value),
                Property::SpawnMonsters(value) => world.spawn_monsters = Some(value),
                Property::GenerateStructures(value) => world.generate_structures = Some(value),
                Property::GameMode(value) => basic.default_gamemode = value,
                Property::ForceGameMode(value) => basic.force_gamemode = value,
                Property::Difficulty(value) => basic.default_difficulty = value,
                Property::AllowList(value) => basic.white_list = value,
                Property::AllowPlayerLinks(value) => {
                    config.advanced.player_data.allow_player_links = value;
                }
                Property::WhiteListAlias(value) if !allow_list_present => basic.white_list = value,
                Property::WhiteListAlias(_) => {}
                Property::EnforceWhitelist(value) => basic.enforce_whitelist = value,
                Property::OperatorPermissionLevel(value) => basic.op_permission_level = value,
                Property::BroadcastConsoleToOps(value) => {
                    config.advanced.commands.broadcast_console_to_ops = value;
                }
                Property::AllowNether(value) => basic.allow_nether = value,
                Property::AllowEnd(value) => basic.allow_end = value,
                Property::Pvp(value) => config.advanced.pvp.enabled = value,
                Property::AllowFlight(value) => basic.allow_flight = value,
                Property::SpawnProtection(value) => basic.spawn_protection = value,
                Property::UpdateChecks(value) => config.advanced.update_checker.enabled = value,
                Property::JavaEnabled(value) => java.enabled = value,
                Property::JavaIp(value) => java.address.set_ip(value),
                Property::JavaPort(value) => java.address.set_port(value.get()),
                Property::JavaMotd(value) => java.motd = value,
                Property::JavaMaxPlayers(value) => java.max_players = value,
                Property::JavaOnlineMode(value) => java.online_mode = value,
                Property::JavaViewDistance(value) => java.view_distance = value,
                Property::JavaSimulationDistance(value) => java.simulation_distance = value,
            }
        }
        if !self.ignored.is_empty() {
            eprintln!(
                "Sculith ignored unsupported {FILE_NAME} keys: {:?}",
                self.ignored
            );
        }
    }
}

struct Entry<'a> {
    path: &'a Path,
    line: usize,
    key: &'a str,
    value: &'a str,
}

impl Entry<'_> {
    fn invalid(&self, expected: &str) -> io::Error {
        invalid(
            self.path,
            self.line,
            &format!("{:?} expects {expected}", self.key),
        )
    }

    fn parse<T: FromStr>(&self, expected: &str) -> io::Result<T> {
        self.value.parse().map_err(|_| self.invalid(expected))
    }

    fn boolean(&self) -> io::Result<bool> {
        if self.value.eq_ignore_ascii_case("true") {
            Ok(true)
        } else if self.value.eq_ignore_ascii_case("false") {
            Ok(false)
        } else {
            Err(self.invalid("true or false"))
        }
    }

    fn ip(&self) -> io::Result<IpAddr> {
        if self.value.is_empty() {
            Ok(Ipv4Addr::UNSPECIFIED.into())
        } else {
            self.parse("an IPv4 or IPv6 address")
        }
    }

    fn view_distance(&self) -> io::Result<NonZeroU8> {
        let expected = "a view distance from 2 to 64";
        let distance: NonZeroU8 = self.parse(expected)?;
        if (2..=64).contains(&distance.get()) {
            Ok(distance)
        } else {
            Err(self.invalid(expected))
        }
    }

    fn simulation_distance(&self) -> io::Result<NonZeroU8> {
        let expected = format!("a simulation distance from 1 to {MAX_SIMULATION_DISTANCE}");
        let distance: NonZeroU8 = self.parse(&expected)?;
        if distance.get() <= MAX_SIMULATION_DISTANCE {
            Ok(distance)
        } else {
            Err(self.invalid(&expected))
        }
    }

    fn level_type(&self) -> io::Result<WorldPreset> {
        let preset = self.value.strip_prefix("minecraft:").unwrap_or(self.value);
        if preset.eq_ignore_ascii_case("flat") {
            Ok(WorldPreset::Flat)
        } else if preset.eq_ignore_ascii_case("default") || preset.eq_ignore_ascii_case("normal") {
            Ok(WorldPreset::Normal)
        } else {
            Err(self.invalid("DEFAULT, FLAT, minecraft:normal, or minecraft:flat"))
        }
    }

    fn operator_permission_level(&self) -> io::Result<PermissionLvl> {
        let expected = "an operator permission level from 0 to 4";
        match self.parse::<u8>(expected)? {
            0 => Ok(PermissionLvl::Zero),
            1 => Ok(PermissionLvl::One),
            2 => Ok(PermissionLvl::Two),
            3 => Ok(PermissionLvl::Three),
            4 => Ok(PermissionLvl::Four),
            _ => Err(self.invalid(expected)),
        }
    }
}

// BDS 1.26.63 used host:public:local. Normalize it before applying the
// 1.26.70 settings so the result is independent of property order.
fn split_legacy_udp_target<'a>(
    path: &Path,
    entries: &mut BTreeMap<&'a str, (usize, &'a str)>,
) -> io::Result<()> {
    if let Some(&(line, value)) = entries.get("server-udp-ports")
        && let Some((host, ports)) = value.split_once(':')
        && ports.contains(':')
    {
        if host.is_empty()
            || entries
                .get("server-public-ip")
                .is_some_and(|(_, ip)| !ip.is_empty())
        {
            return Err(invalid(
                path,
                line,
                "provide one host in server-public-ip or server-udp-ports",
            ));
        }
        entries.insert("server-public-ip", (line, host));
        entries.insert("server-udp-ports", (line, ports));
    }
    Ok(())
}

fn invalid(path: &Path, line: usize, message: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("{}:{line}: {message}", path.display()),
    )
}

fn valid_line(value: &str) -> bool {
    !value.contains(['\0', '\r', '\n'])
}

fn valid_server_name(value: &str) -> bool {
    valid_line(value) && !value.contains(';')
}

pub const fn level_type(preset: WorldPreset) -> &'static str {
    match preset {
        WorldPreset::Normal => "DEFAULT",
        WorldPreset::Flat => "FLAT",
    }
}

fn resource_pack_options(settings: &mut String, config: &SculithConfig) {
    let packs = &config.advanced.resource_pack;
    if packs.shared.is_none() && !packs.bedrock.enabled {
        settings.push_str(
            "\n# Resource packs. Uncomment source to serve a Bedrock folder or .mcpack.\n\
             # engine.resource_pack.shared.source=\"resource_packs/bedrock\"\n\
             # engine.resource_pack.shared.required=true\n\
             # engine.resource_pack.shared.encrypt=true\n",
        );
        if !packs.java.enabled {
            settings.push_str(
                "# Set java_pack alone for Java only, or with source to override conversion.\n\
                 # engine.resource_pack.shared.java_pack=\"resource_packs/java.zip\"\n",
            );
        }
    }
}

fn bedrock_template(config: &SculithConfig) -> String {
    let bedrock = &config.advanced.networking.bedrock;
    let mut settings = String::from(
        "config-version=1\n\
         # Sculith server settings. Restart the server after changing this file.\n\n\
         # Bedrock Edition (NetherNet uses server-port for TCP and UDP by default).\n",
    );
    let _ = writeln!(
        settings,
        "bedrock-enabled={}\nserver-ip={}",
        bedrock.enabled,
        bedrock.nethernet.address.ip()
    );
    if valid_server_name(&bedrock.motd) && bedrock.motd.trim() == bedrock.motd {
        let _ = writeln!(settings, "server-name={}", bedrock.motd);
    }
    if bedrock.nethernet.address.port() != 0 {
        let _ = writeln!(settings, "server-port={}", bedrock.nethernet.address.port());
    }
    if let Some(host) = &bedrock.nethernet.public_host {
        let _ = writeln!(settings, "server-public-ip={host}");
    } else {
        settings.push_str("# For Internet joins behind NAT, enter your public IPv4 or DNS name.\n# server-public-ip=\n");
    }
    if let Some(ports) = &bedrock.nethernet.udp_ports {
        let _ = writeln!(settings, "server-udp-ports={ports}");
    } else {
        settings.push_str(
            "# Optional UDP forwarding. Enter one port or public:local.\n\
             # server-udp-ports=\n",
        );
    }
    let _ = writeln!(
        settings,
        "# Record connection stages without player data in logs/nethernet.log.\nnethernet-diagnostics={}\nonline-mode={}\nmax-players={}\nview-distance={}\ntick-distance={}",
        bedrock.nethernet.diagnostics,
        bedrock.online_mode,
        bedrock.max_players,
        bedrock.view_distance,
        bedrock.simulation_distance,
    );
    settings
}

fn template(config: &SculithConfig) -> String {
    let basic = &config.basic;
    let java = &config.advanced.networking.java;
    let mut settings = bedrock_template(config);
    let _ = writeln!(
        settings,
        "\n# Java Edition\njava-enabled={}\njava-ip={}",
        java.enabled,
        java.address.ip(),
    );
    if java.address.port() != 0 {
        let _ = writeln!(settings, "java-port={}", java.address.port());
    }
    if valid_line(&java.motd) && java.motd.trim() == java.motd {
        let _ = writeln!(settings, "java-motd={}", java.motd);
    }
    let _ = writeln!(
        settings,
        "java-online-mode={}\njava-max-players={}\njava-view-distance={}\njava-simulation-distance={}",
        java.online_mode, java.max_players, java.view_distance, java.simulation_distance,
    );

    resource_pack_options(&mut settings, config);
    settings.push_str(
        "\n# Shared world and gameplay. Choose a new level-name to use a new level-type or seed.\n",
    );
    let _ = writeln!(
        settings,
        "# packs/sculith-vanilla.scpack — auto, none, all, or e.g. magma_cube,villager_trading\nvanilla-modules={}",
        basic.vanilla_modules
    );
    let name = &basic.default_level_name;
    if valid_line(name) && !name.is_empty() && name.trim() == name {
        let _ = writeln!(settings, "level-name={name}");
    }
    let _ = writeln!(
        settings,
        "level-type={}\nlevel-seed={}\ngamemode={}\nforce-gamemode={}\ndifficulty={}\n\
         allow-nether={}\nallow-end={}\npvp={}\nallow-flight={}\nspawn-protection={}",
        level_type(config.advanced.world.generator),
        basic.seed.0 as i64,
        basic.default_gamemode.name(),
        basic.force_gamemode,
        basic.default_difficulty.name(),
        basic.allow_nether,
        basic.allow_end,
        config.advanced.pvp.enabled,
        basic.allow_flight,
        basic.spawn_protection,
    );
    settings.push_str("\n# Optional world overrides applied at startup.\n");
    for (key, value) in [
        ("spawn-mobs", config.advanced.world.spawn_mobs),
        ("spawn-monsters", config.advanced.world.spawn_monsters),
        (
            "generate-structures",
            config.advanced.world.generate_structures,
        ),
    ] {
        if let Some(value) = value {
            let _ = writeln!(settings, "{key}={value}");
        } else {
            let _ = writeln!(settings, "# {key}=false");
        }
    }
    let _ = writeln!(
        settings,
        "\n# Administration\nallow-list={}\nallow-player-links={}\nenforce-whitelist={}\nop-permission-level={}\n\
         broadcast-console-to-ops={}\nupdate-checks={}",
        basic.white_list,
        config.advanced.player_data.allow_player_links,
        basic.enforce_whitelist,
        basic.op_permission_level as u8,
        config.advanced.commands.broadcast_console_to_ops,
        config.advanced.update_checker.enabled,
    );
    settings
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn migration_backup(dir: &Path, filename: &str) -> Vec<u8> {
        let prefix = format!("{filename}.before-");
        let backups: Vec<_> = fs::read_dir(dir)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| entry.file_name().to_string_lossy().starts_with(&prefix))
            .collect();
        assert_eq!(backups.len(), 1);
        fs::read(backups[0].path()).unwrap()
    }

    #[test]
    fn shared_pack_options_are_opt_in_and_keep_java_separate() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let config = load(dir.path(), LoadMode::InitializeProperties)?;
        assert!(config.advanced.resource_pack.shared.is_none());
        let path = dir.path().join(FILE_NAME);
        let settings = fs::read_to_string(&path)?;
        fs::write(
            &path,
            settings.replace(
                "# engine.resource_pack.shared.java_pack=",
                "engine.resource_pack.shared.java_pack=",
            ),
        )?;
        let java_only = load(dir.path(), LoadMode::Check)?;
        let local = java_only
            .advanced
            .resource_pack
            .shared
            .as_ref()
            .ok_or_else(|| io::Error::other("missing Java pack"))?;
        assert!(local.source.as_os_str().is_empty());
        assert_eq!(local.java_pack, Path::new("resource_packs/java.zip"));
        assert!(!local.encrypt && local.required);
        fs::write(
            &path,
            settings.replace(
                "# engine.resource_pack.shared.",
                "engine.resource_pack.shared.",
            ),
        )?;
        let config = load(dir.path(), LoadMode::Check)?;
        let pack = config
            .advanced
            .resource_pack
            .shared
            .as_ref()
            .ok_or_else(|| io::Error::other("missing shared pack options"))?;
        assert!(pack.encrypt && pack.required);
        assert_eq!(pack.source, Path::new("resource_packs/bedrock"));
        assert_eq!(pack.java_pack, Path::new("resource_packs/java.zip"));
        assert!(!template(&config).contains("# engine.resource_pack.shared."));
        Ok(())
    }

    #[test]
    fn content_modules_keep_the_pack_root_and_roundtrip_in_one_file() -> io::Result<()> {
        let folder = tempfile::tempdir()?;
        let dir = folder.path();
        let config = load(dir, LoadMode::InitializeProperties)?;
        assert_eq!(config.basic.packs_directory, Path::new("packs"));
        assert_eq!(config.basic.vanilla_modules, "auto");
        let path = dir.join(FILE_NAME);
        let original = fs::read_to_string(&path)?;
        assert_eq!(original.matches("vanilla-modules=auto").count(), 1);
        let choices = "magma_cube,villager_trading";
        fs::write(
            &path,
            original.replace(
                "vanilla-modules=auto",
                &format!("vanilla-modules={choices}"),
            ),
        )?;
        let selected = load(dir, LoadMode::Check)?;
        assert_eq!(selected.basic.vanilla_modules, choices);
        assert_eq!(selected.basic.packs_directory, Path::new("packs"));
        assert!(template(&selected).contains(&format!("vanilla-modules={choices}")));
        assert_eq!(fs::read_dir(dir)?.count(), 1);
        assert!(Properties::parse(&path, "vanilla-modules=\n").is_err());
        Ok(())
    }

    #[test]
    fn roles_keep_login_uuids_and_exact_nodes_in_one_settings_file() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join(FILE_NAME);
        let role = concat!(
            "config-version=1\n",
            "engine.roles.helper.members=[\"765ed801-643b-4e74-96fe-f7f3d6e56ed6\"]\n",
            "engine.roles.helper.allow=[\"sculith:command.tps\"]\n",
            "engine.roles.helper.deny=[\"minecraft:command.ban\"]\n",
        );
        fs::write(&path, role)?;
        let _ = load(dir.path(), LoadMode::InitializeProperties)?;
        let mut config = load(dir.path(), LoadMode::Check)?;
        let helper = &config.roles.0["helper"];
        assert_eq!(
            helper.members[0].to_string(),
            "765ed801-643b-4e74-96fe-f7f3d6e56ed6"
        );
        assert_eq!(helper.allow, ["sculith:command.tps"]);
        assert_eq!(helper.deny, ["minecraft:command.ban"]);
        let stored = fs::read_to_string(&path)?;
        let mut bytes = Vec::new();
        crate::list_permissions(dir.path(), &mut bytes)?;
        let nodes = String::from_utf8_lossy(&bytes);
        assert!(
            nodes
                .lines()
                .any(|line| line == "sculith:command.tps\top-2")
        );
        assert!(!nodes.contains("765ed801"));
        assert_eq!(fs::read_to_string(&path)?, stored);
        crate::configure_local_session(&mut config);
        assert!(config.roles.0.is_empty());

        for invalid in [
            role.replace("sculith:command.tps", "sculith:*"),
            role.replace("sculith:command.tps", "minecraft:command.ban"),
            role.replace("helper.deny", "helper.dney"),
            role.replace(
                "765ed801-643b-4e74-96fe-f7f3d6e56ed6",
                "00000000-0000-0000-0000-000000000000",
            ),
            format!("{role}engine.networking.bedrock.online_mode=false\n"),
            format!(
                "{role}engine.networking.java.enabled=true\nengine.networking.java.authentication.enabled=false\n"
            ),
            format!("{role}engine.networking.proxy.enabled=true\n"),
        ] {
            fs::write(&path, &invalid)?;
            assert!(load(dir.path(), LoadMode::Run).is_err(), "{invalid}");
            assert_eq!(fs::read_to_string(&path)?, invalid);
        }
        Ok(())
    }

    #[test]
    fn player_links_are_explicit_and_round_trip() -> io::Result<()> {
        let mut config = SculithConfig::default();
        assert!(!config.advanced.player_data.allow_player_links);
        let file = Path::new(FILE_NAME);
        Properties::parse(file, "config-version=1\nallow-player-links=true\n")?.apply(&mut config);
        assert!(config.advanced.player_data.allow_player_links);
        assert!(template(&config).contains("\nallow-player-links=true\n"));
        assert!(Properties::parse(file, "config-version=1\nallow-player-links=maybe\n").is_err());
        Ok(())
    }

    #[test]
    fn nethernet_diagnostics_are_explicit_and_survive_migration() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join(FILE_NAME);
        let config = load(dir.path(), LoadMode::InitializeProperties)?;
        assert!(!config.advanced.networking.bedrock.nethernet.diagnostics);
        assert!(fs::read_to_string(&path)?.contains("\nnethernet-diagnostics=false\n"));
        fs::write(&path, "nethernet-diagnostics=true\n")?;
        let migrated = load(dir.path(), LoadMode::Run)?;
        assert!(migrated.advanced.networking.bedrock.nethernet.diagnostics);
        let saved = fs::read_to_string(&path)?;
        assert!(saved.contains("\nnethernet-diagnostics=true\n"));
        assert!(!saved.contains("nethernet.diagnostics"));
        let checked = load(dir.path(), LoadMode::Check)?;
        assert!(checked.advanced.networking.bedrock.nethernet.diagnostics);
        fs::write(&path, "nethernet-diagnostics=invalid\n")?;
        assert!(load(dir.path(), LoadMode::Check).is_err());
        Ok(())
    }

    #[test]
    fn bedrock_udp_mapping_survives_properties_migration() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let file = dir.path().join(FILE_NAME);
        fs::write(
            &file,
            "server-port=19134\nserver-udp-ports=play.example.org:29132:19133\n",
        )?;
        for mode in [LoadMode::Run, LoadMode::Check] {
            let config = load(dir.path(), mode)?;
            let transport = &config.advanced.networking.bedrock.nethernet;
            assert_eq!(transport.address.port(), 19134);
            assert_eq!(transport.udp_address().port(), 19133);
            let ports = transport
                .udp_ports
                .as_ref()
                .ok_or_else(|| io::Error::other("lost UDP mapping"))?;
            assert_eq!(ports.to_string(), "29132:19133");
            assert_eq!(
                transport
                    .public_host
                    .as_ref()
                    .map(ToString::to_string)
                    .as_deref(),
                Some("play.example.org")
            );
        }
        let saved = fs::read_to_string(file)?;
        assert!(
            saved.contains("\nserver-public-ip=play.example.org\nserver-udp-ports=29132:19133\n")
        );
        assert!(!saved.contains("nethernet.udp_ports"));
        Ok(())
    }

    #[test]
    fn public_host_without_udp_override_follows_server_port() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let file = dir.path().join(FILE_NAME);
        for host in ["play.example.org", "198.51.100.74"] {
            fs::write(
                &file,
                format!("server-public-ip={host}\nserver-port=19137\nserver-udp-ports=\n"),
            )?;
            for mode in [LoadMode::Run, LoadMode::Check] {
                let config = load(dir.path(), mode)?;
                let transport = &config.advanced.networking.bedrock.nethernet;
                assert_eq!(
                    transport
                        .public_host
                        .as_ref()
                        .map(ToString::to_string)
                        .as_deref(),
                    Some(host)
                );
                assert!(transport.udp_ports.is_none());
                assert_eq!(transport.udp_address().port(), 19137);
            }
        }
        Ok(())
    }

    #[test]
    fn bedrock_udp_defaults_follow_the_tcp_port_and_keep_legacy_ip() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let file = dir.path().join(FILE_NAME);
        for value in ["", "29132:19134"] {
            fs::write(
                &file,
                format!(
                    "config-version=1\nserver-port=19134\nserver-udp-ports={value}\nengine.networking.bedrock.nethernet.external_ip=\"198.51.100.74\"\n"
                ),
            )?;
            let config = load(dir.path(), LoadMode::Check)?;
            let transport = &config.advanced.networking.bedrock.nethernet;
            assert_eq!(transport.udp_address().port(), 19134);
            assert_eq!(
                transport.external_ip,
                Some(Ipv4Addr::new(198, 51, 100, 74).into())
            );
            assert_eq!(transport.udp_ports.is_none(), value.is_empty());
        }
        Ok(())
    }

    #[test]
    fn malformed_or_ambiguous_public_udp_addresses_leave_settings_intact() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let file = dir.path().join(FILE_NAME);
        for value in [
            "29132:0",
            "play.example.org:29132:19132\nserver-public-ip=198.51.100.1",
            "19132-19133",
            "https://play.example.org:19132:19132",
            "play.example.org:19132:19132\nengine.networking.bedrock.nethernet.external_ip=\"198.51.100.74\"",
        ] {
            let text = format!("config-version=1\nserver-udp-ports={value}\n");
            fs::write(&file, &text)?;
            let Err(err) = load(dir.path(), LoadMode::Run) else {
                return Err(io::Error::other("invalid mapping accepted"));
            };
            assert!(
                err.to_string().contains("server-udp-ports")
                    || err.to_string().contains("server-public-ip")
            );
            assert_eq!(fs::read_to_string(&file)?, text);
        }
        Ok(())
    }

    #[test]
    fn versioned_template_roundtrips_network_and_gameplay() -> io::Result<()> {
        let path = Path::new(FILE_NAME);
        let raw = "config-version=1\n\
                   bedrock-enabled=false\nserver-ip=127.0.0.1\nserver-port=19400\n\
                   online-mode=false\nmax-players=20\nview-distance=12\ntick-distance=5\n\
                   java-enabled=true\njava-ip=::1\njava-port=25400\njava-motd=Java; arena\n\
                   java-online-mode=true\njava-max-players=30\njava-view-distance=18\n\
                   java-simulation-distance=7\nlevel-type=minecraft:flat\n\
                   white-list=true\nallow-list=false\nenforce-whitelist=true\n\
                   allow-nether=false\nallow-end=false\npvp=false\nallow-flight=true\nspawn-protection=7\n\
                   op-permission-level=3\nbroadcast-console-to-ops=false\nupdate-checks=true\n";
        let mut config = SculithConfig::default();
        Properties::parse(path, raw)?.apply(&mut config);
        let bedrock = &config.advanced.networking.bedrock;
        let java = &config.advanced.networking.java;
        assert!(!bedrock.enabled);
        assert_eq!(bedrock.nethernet.address.to_string(), "127.0.0.1:19400");
        assert!(!bedrock.online_mode);
        assert_eq!(bedrock.max_players, 20);
        assert_eq!(bedrock.view_distance.get(), 12);
        assert_eq!(bedrock.simulation_distance.get(), 5);
        assert!(java.enabled);
        assert_eq!(java.address.to_string(), "[::1]:25400");
        assert!(java.online_mode);
        assert_eq!(java.motd, "Java; arena");
        assert_eq!(java.max_players, 30);
        assert_eq!(java.view_distance.get(), 18);
        assert_eq!(java.simulation_distance.get(), 7);
        assert_eq!(config.advanced.world.generator, WorldPreset::Flat);
        assert!(!config.basic.white_list);
        assert!(config.basic.enforce_whitelist);
        assert!(!config.basic.allow_nether && !config.basic.allow_end);
        assert!(!config.advanced.pvp.enabled);
        assert!(config.basic.allow_flight);
        assert!(!SculithConfig::default().basic.allow_flight);
        assert_eq!(config.basic.spawn_protection, 7);
        assert_eq!(config.basic.op_permission_level, PermissionLvl::Three);
        assert!(!config.advanced.commands.broadcast_console_to_ops);
        assert!(config.advanced.update_checker.enabled);

        let generated = template(&config);
        assert!(generated.starts_with("config-version=1\n"));
        let mut reloaded = SculithConfig::default();
        Properties::parse(path, &generated)?.apply(&mut reloaded);
        assert_eq!(template(&reloaded), generated);
        Properties::parse(path, "white-list=true\nlevel-type=minecraft:normal\n")?
            .apply(&mut reloaded);
        assert!(reloaded.basic.white_list);
        assert_eq!(reloaded.advanced.world.generator, WorldPreset::Normal);
        Ok(())
    }

    #[test]
    fn simulation_distances_reject_settings_beyond_supported_chunk_tickets() -> io::Result<()> {
        let path = Path::new(FILE_NAME);
        for key in ["tick-distance", "java-simulation-distance"] {
            Properties::parse(path, &format!("{key}={MAX_SIMULATION_DISTANCE}\n"))?;
            let invalid = format!("{key}={}\n", u16::from(MAX_SIMULATION_DISTANCE) + 1);
            assert!(Properties::parse(path, &invalid).is_err());
        }
        Ok(())
    }

    #[test]
    fn properties_take_precedence_for_the_selected_fields() {
        let folder = tempfile::tempdir().unwrap();
        let dir = folder.path();
        fs::write(
            dir.join("sculith.toml"),
            r#"
seed = "47"
default_level_name = "older"
[networking.bedrock.nethernet]
address = "127.0.0.1:19132"
[networking.bedrock.compression]
threshold = 768
"#,
        )
        .unwrap();
        load(dir, LoadMode::Check).unwrap();
        let advanced = fs::read(dir.join("sculith.toml")).unwrap();
        let raw = "\u{feff}# Server\r\nserver-port=65536\r\nserver-port=19247\r\n\
                   server-name=스컬리스 #1=A\r\nlevel-name=Flat arena\r\nlevel-type=FLAT\r\n\
                   level-seed=-9123\r\nview-distance=8\r\ntick-distance=4\r\n\
                   online-mode=FALSE\r\njava-enabled=true\r\njava-port=25647\r\n\
                   server-portv6=19133\r\n";
        fs::write(dir.join(FILE_NAME), raw).unwrap();
        let config = load(dir, LoadMode::Run).unwrap();
        let net = config.advanced.networking;
        assert_eq!(config.basic.default_level_name, "Flat arena");
        assert_eq!(config.basic.seed.0 as i64, -9123);
        assert_eq!(config.advanced.world.generator, WorldPreset::Flat);
        assert_eq!(net.bedrock.motd, "스컬리스 #1=A");
        assert_eq!(net.bedrock.nethernet.address.to_string(), "127.0.0.1:19247");
        assert_eq!(net.bedrock.compression.info.threshold, 768);
        assert_eq!(net.bedrock.view_distance.get(), 8);
        assert_eq!(net.bedrock.simulation_distance.get(), 4);
        assert!(!net.bedrock.online_mode);
        assert!(net.java.enabled);
        assert_eq!(net.java.address.port(), 25647);
        assert!(net.java.online_mode);
        assert!(!dir.join("sculith.toml").exists());
        assert_eq!(migration_backup(dir, "sculith.toml"), advanced);
        assert_eq!(migration_backup(dir, FILE_NAME), raw.as_bytes());
        let migrated = fs::read_to_string(dir.join(FILE_NAME)).unwrap();
        assert!(migrated.starts_with("config-version=1\n"));
        assert!(migrated.contains("engine.networking.bedrock.compression.threshold"));
    }

    #[test]
    fn optional_world_properties_remain_sparse_and_override_explicitly() -> io::Result<()> {
        let folder = tempfile::tempdir()?;
        let dir = folder.path();
        let path = dir.join(FILE_NAME);
        let mut config = load(dir, LoadMode::InitializeProperties)?;
        let generated = fs::read_to_string(&path)?;
        for key in ["spawn-mobs", "spawn-monsters", "generate-structures"] {
            assert!(generated.contains(&format!("\n# {key}=false\n")));
        }
        assert_eq!(config.advanced.world.spawn_mobs, None);
        assert_eq!(config.advanced.world.spawn_monsters, None);
        assert_eq!(config.advanced.world.generate_structures, None);

        config.advanced.world.spawn_mobs = Some(false);
        config.advanced.world.spawn_monsters = Some(true);
        config.advanced.world.generate_structures = Some(true);
        let generated = template(&config);
        Properties::parse(&path, &generated)?.apply(&mut config);
        assert_eq!(config.advanced.world.spawn_mobs, Some(false));
        assert_eq!(config.advanced.world.spawn_monsters, Some(true));
        assert_eq!(config.advanced.world.generate_structures, Some(true));

        let raw =
            "config-version=1\nspawn-mobs=TRUE\nspawn-monsters=false\ngenerate-structures=FALSE\n";
        fs::write(&path, raw)?;
        let loaded = load(dir, LoadMode::InitializeProperties)?;
        assert_eq!(loaded.advanced.world.spawn_mobs, Some(true));
        assert_eq!(loaded.advanced.world.spawn_monsters, Some(false));
        assert_eq!(loaded.advanced.world.generate_structures, Some(false));
        assert_eq!(fs::read_to_string(path)?, raw);
        Ok(())
    }

    #[test]
    fn malformed_optional_world_properties_report_the_key_and_line() -> io::Result<()> {
        let path = Path::new(FILE_NAME);
        for key in ["spawn-mobs", "spawn-monsters", "generate-structures"] {
            let raw = format!("# Optional world overrides\n{key}=yes\n");
            let error = Properties::parse(path, &raw)
                .err()
                .ok_or_else(|| io::Error::other(format!("accepted an invalid value for {key}")))?;
            assert_eq!(error.kind(), io::ErrorKind::InvalidData);
            assert_eq!(
                error.to_string(),
                format!("server.properties:2: {key:?} expects true or false"),
            );
        }
        Ok(())
    }

    #[test]
    fn legacy_settings_are_migrated_on_start_and_check_is_read_only() {
        let folder = tempfile::tempdir().unwrap();
        let dir = folder.path();
        let legacy =
            "default_level_name = \"arena\"\nseed = \"-9\"\n[world]\ngenerator = \"flat\"\n";
        fs::write(dir.join("pumpkin.toml"), legacy).unwrap();
        let checked = load(dir, LoadMode::Check).unwrap();
        assert_eq!(checked.basic.default_level_name, "arena");
        assert!(!dir.join(FILE_NAME).exists());
        assert_eq!(
            fs::read_to_string(dir.join("pumpkin.toml")).unwrap(),
            legacy
        );
        load(dir, LoadMode::Run).unwrap();
        let path = dir.join(FILE_NAME);
        let generated = fs::read_to_string(&path).unwrap();
        assert!(generated.contains("level-name=arena"));
        assert!(generated.contains("level-type=FLAT"));
        assert!(generated.contains("level-seed=-9"));
        let patched = generated.replace("level-name=arena", "level-name=custom");
        fs::write(&path, &patched).unwrap();
        let configured = load(dir, LoadMode::InitializeProperties).unwrap();
        assert_eq!(configured.basic.default_level_name, "custom");
        assert_eq!(fs::read_to_string(path).unwrap(), patched);
        assert!(!dir.join("pumpkin.toml").exists());
        assert_eq!(migration_backup(dir, "pumpkin.toml"), legacy.as_bytes());
    }

    #[test]
    fn invalid_properties_leave_existing_bytes_untouched() {
        let folder = tempfile::tempdir().unwrap();
        let dir = folder.path();
        let contents = "server-name=Test\nview-distance=65\n";
        fs::write(dir.join(FILE_NAME), contents).unwrap();
        let Err(error) = load(dir, LoadMode::Run) else {
            panic!("invalid view distance was accepted");
        };
        assert!(
            error
                .to_string()
                .contains("server.properties:2: \"view-distance\"")
        );
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert!(!dir.join("sculith.toml").exists());
        assert_eq!(fs::read_to_string(dir.join(FILE_NAME)).unwrap(), contents);
    }

    #[test]
    fn initialization_creates_only_properties_and_checks_never_write() -> io::Result<()> {
        let folder = tempfile::tempdir()?;
        let dir = folder.path();
        load(dir, LoadMode::Check)?;
        assert_eq!(fs::read_dir(dir)?.count(), 0);
        load(dir, LoadMode::InitializeProperties)?;
        assert_eq!(fs::read_dir(dir)?.count(), 1);
        assert!(fs::read_to_string(dir.join(FILE_NAME))?.starts_with("config-version=1\n"));
        fs::write(
            dir.join("sculith.toml"),
            "this legacy input must be ignored",
        )?;
        assert_eq!(load(dir, LoadMode::Run)?.basic.default_level_name, "world");
        Ok(())
    }

    #[test]
    fn migration_ignores_an_inactive_older_configuration() -> io::Result<()> {
        let folder = tempfile::tempdir()?;
        let dir = folder.path();
        fs::write(dir.join("sculith.toml"), "default_level_name = \"arena\"\n")?;
        fs::write(dir.join("pumpkin.toml"), [0xff])?;
        assert_eq!(load(dir, LoadMode::Run)?.basic.default_level_name, "arena");
        assert_eq!(fs::read(dir.join("pumpkin.toml"))?, [0xff]);
        Ok(())
    }

    #[test]
    fn migration_rejects_an_oversized_result_before_writing_a_file() -> io::Result<()> {
        let folder = tempfile::tempdir()?;
        let dir = folder.path();
        let legacy = dir.join("sculith.toml");
        let raw = format!(
            "[networking.java]\nmotd = \"\"\"{}\"\"\"\n",
            "\n".repeat(550_000)
        );
        fs::write(&legacy, &raw)?;
        let result = load(dir, LoadMode::Run);
        assert!(result.is_err());
        assert_eq!(fs::read_to_string(legacy)?, raw);
        assert_eq!(fs::read_dir(dir)?.count(), 1);
        Ok(())
    }
}
