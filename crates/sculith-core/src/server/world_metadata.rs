use std::{
    collections::HashMap,
    io,
    path::{Path, PathBuf},
    sync::{Arc, atomic::Ordering::Relaxed},
};

use rustc_hash::FxHashSet;
use sculith_config::world::LevelConfig;
use sculith_data::{dimension::Dimension, game_rules::GameRuleRegistry};
use sculith_util::arc_cell::ArcCell;
use sculith_util::{Difficulty, world_seed::Seed};
use sculith_world::{
    level::LevelFolder,
    world_info::{
        LevelData, WorldGenSettings, WorldInfoError, WorldInfoReader, WorldInfoWriter,
        anvil::AnvilLevelInfo,
        clock::WorldClockSnapshot,
        data_files::{minecraft_data_dir, read_world_clocks, read_world_gen_settings},
    },
};
use tokio::sync::OwnedMutexGuard;
use tracing::error;

use crate::world::{World, map::MapSnapshot};

use super::Server;

pub(super) const fn apply_spawn_settings(rules: &mut GameRuleRegistry, config: &LevelConfig) {
    if let Some(spawn_mobs) = config.spawn_mobs {
        rules.spawn_mobs = spawn_mobs;
    }
    if let Some(spawn_monsters) = config.spawn_monsters {
        rules.spawn_monsters = spawn_monsters;
    }
}

pub(super) fn java_clock_fallback(
    clocks: &HashMap<String, WorldClockSnapshot>,
    dimension: &Dimension,
    overworld_day_time: i64,
    world_age: i64,
) -> WorldClockSnapshot {
    let name = dimension.minecraft_name;
    let is_overworld_clock = name == Dimension::OVERWORLD.minecraft_name
        || name == Dimension::OVERWORLD_CAVES.minecraft_name;
    let snapshot = clocks
        .get(name)
        .or_else(|| {
            if is_overworld_clock {
                clocks.get(Dimension::OVERWORLD.minecraft_name)
            } else {
                None
            }
        })
        .copied()
        .unwrap_or_else(|| WorldClockSnapshot {
            time_of_day: if is_overworld_clock {
                overworld_day_time
            } else {
                0
            },
            ..WorldClockSnapshot::default()
        });
    WorldClockSnapshot {
        world_age,
        ..snapshot
    }
}

impl Server {
    pub(crate) fn world_storage_key<'a>(&self, world: &'a World) -> &'a Path {
        let root = &world.level.level_folder.root_folder;
        root.strip_prefix(&self.storage_root).unwrap_or(root)
    }

    pub(crate) fn find_world_by_storage_key(
        &self,
        key: &Path,
        dimension: &Dimension,
    ) -> Option<Arc<World>> {
        // Legacy respawn records wrote '/' even in verbatim Windows paths.
        #[cfg(windows)]
        let normalized = key
            .to_str()
            .filter(|key| key.contains('/'))
            .map(|key| PathBuf::from(key.replace('/', "\\")));
        #[cfg(windows)]
        let key = normalized.as_deref().unwrap_or(key);
        self.worlds
            .load()
            .iter()
            .find(|world| {
                world.is_open()
                    && &world.dimension == dimension
                    && self.world_storage_key(world) == key
            })
            .cloned()
    }

    pub(super) fn load_independent_world_info(
        &self,
        root: &Path,
        initialize_spawn_rules: bool,
    ) -> Result<Arc<ArcCell<LevelData>>, WorldInfoError> {
        let mut info = match AnvilLevelInfo.read_world_info(root) {
            Ok(info) => info,
            Err(WorldInfoError::InfoNotFound) => {
                let primary = self.level_info.load();
                let mut info = (**primary).clone();
                info.clear_weather_time = -1;
                info.weather = None;
                let overworld =
                    LevelFolder::for_dimension(root.to_path_buf(), &Dimension::OVERWORLD);
                let data = minecraft_data_dir(root);
                if data.join("game_rules.dat").exists() {
                    return Err(WorldInfoError::DeserializationError(format!(
                        "Missing level.dat for the saved game rules in {}",
                        root.display()
                    )));
                }
                info.world_gen_settings = match read_world_gen_settings(root) {
                    Some(settings) => settings,
                    None if data.join("world_gen_settings.dat").exists()
                        || minecraft_data_dir(&overworld.dim_folder)
                            .join("world_gen_settings.dat")
                            .exists() =>
                    {
                        return Err(WorldInfoError::DeserializationError(format!(
                            "Failed to read the world generator in {}",
                            root.display()
                        )));
                    }
                    // Older plugin worlds without generation metadata used the normal generator.
                    None => {
                        WorldGenSettings::new(Seed(info.world_gen_settings.seed.cast_unsigned()))
                    }
                };
                info.day_time = read_world_clocks(root)
                    .clocks
                    .get(Dimension::OVERWORLD.minecraft_name)
                    .map_or(0, |clock| clock.total_ticks);
                if let Some(name) = root.file_name().and_then(|name| name.to_str()) {
                    name.clone_into(&mut info.level_name);
                }
                self.world_info_writer.write_world_info(&info, root)?;
                info
            }
            Err(error) => return Err(error),
        };
        if self.basic_config.hardcore {
            info.difficulty = Difficulty::Hard;
            info.difficulty_locked = true;
        }
        if initialize_spawn_rules {
            apply_spawn_settings(&mut info.game_rules, &self.advanced_config.world);
        }
        Ok(Arc::new(ArcCell::from_pointee(info)))
    }

    /// Saves one level metadata file per loaded world directory.
    pub fn save_world_info(&self) -> Result<(), WorldInfoError> {
        let _save = self.save_metadata_lock.try_lock().map_err(|_| {
            io::Error::new(
                io::ErrorKind::WouldBlock,
                "World metadata is already being saved",
            )
        })?;
        self.map_snapshot().write(false)?;
        write_snapshots(self.world_info_writer.as_ref(), self.world_info_snapshots())
    }

    pub(crate) fn pending_maps(&self) -> Option<MapSnapshot> {
        self.map_manager
            .pending_snapshot(&self.storage_root, self.map_id.load(Relaxed))
    }

    fn map_snapshot(&self) -> MapSnapshot {
        self.map_manager
            .snapshot(&self.storage_root, self.map_id.load(Relaxed))
    }

    pub(super) async fn save_world_info_in_background(
        &self,
        save: OwnedMutexGuard<()>,
    ) -> Result<OwnedMutexGuard<()>, WorldInfoError> {
        save_snapshots(
            self.world_info_writer.clone(),
            self.world_info_snapshots(),
            Some(self.map_snapshot()),
            save,
        )
        .await
    }

    pub(super) async fn save_independent_world_info(
        &self,
        world: &World,
    ) -> Result<(), WorldInfoError> {
        if Arc::ptr_eq(&world.level_info, &self.level_info) {
            return Ok(());
        }
        let save = self.save_metadata_lock.clone().lock_owned().await;
        let snapshot = {
            let worlds = self.worlds.load();
            let owner = metadata_owners(&worlds)
                .find(|candidate| Arc::ptr_eq(&world.level_info, &candidate.level_info))
                .unwrap_or(world);
            metadata_snapshot(owner)
        };
        save_snapshots(
            self.world_info_writer.clone(),
            [snapshot],
            Some(self.map_snapshot()),
            save,
        )
        .await
        .map(drop)
    }

    pub(crate) async fn autosave_world_info(&self, world: &World) -> Result<(), WorldInfoError> {
        let save = self.save_metadata_lock.clone().lock_owned().await;
        let snapshot = {
            let worlds = self.worlds.load();
            let primary = Arc::ptr_eq(&world.level_info, &self.level_info);
            let owner = if primary {
                worlds.first().map(Arc::as_ref)
            } else {
                metadata_owners(&worlds)
                    .find(|candidate| Arc::ptr_eq(&candidate.level_info, &world.level_info))
            };
            owner
                .filter(|&owner| {
                    std::ptr::eq(owner, world)
                        && owner.is_open()
                        && owner.level.save_enabled.load(Relaxed)
                })
                .map(|owner| {
                    if primary {
                        self.primary_world_info_snapshot(&worlds)
                    } else {
                        metadata_snapshot(owner)
                    }
                })
        };
        let Some(snapshot) = snapshot else {
            return Ok(());
        };
        // Map IDs are shared by every world. Save the registry just once per
        // periodic cycle, with the level that owns the global ID counter.
        let maps = Arc::ptr_eq(&world.level_info, &self.level_info).then(|| self.map_snapshot());
        save_snapshots(self.world_info_writer.clone(), [snapshot], maps, save)
            .await
            .map(drop)
    }

    fn primary_world_info_snapshot(&self, worlds: &[Arc<World>]) -> (PathBuf, LevelData) {
        let mut main = (**self.level_info.load()).clone();
        if let Some(overworld) = worlds.first() {
            copy_overworld_state(overworld, &mut main);
        }
        (self.storage_root.clone(), main)
    }

    fn world_info_snapshots(&self) -> Vec<(PathBuf, LevelData)> {
        let worlds = self.worlds.load();
        std::iter::once(self.primary_world_info_snapshot(&worlds))
            .chain(
                metadata_owners(&worlds)
                    .filter(|world| !Arc::ptr_eq(&world.level_info, &self.level_info))
                    .map(metadata_snapshot),
            )
            .collect()
    }
}

pub(super) fn metadata_owners(worlds: &[Arc<World>]) -> impl Iterator<Item = &World> {
    let mut seen = FxHashSet::default();
    worlds
        .iter()
        .filter(|world| world.dimension == Dimension::OVERWORLD)
        .chain(
            worlds
                .iter()
                .filter(|world| world.dimension != Dimension::OVERWORLD),
        )
        .filter(move |world| seen.insert(Arc::as_ptr(&world.level_info)))
        .map(Arc::as_ref)
}

fn metadata_snapshot(world: &World) -> (PathBuf, LevelData) {
    let mut info = (**world.level_info.load()).clone();
    if world.dimension == Dimension::OVERWORLD {
        copy_overworld_state(world, &mut info);
    }
    (world.level.level_folder.root_folder.clone(), info)
}

fn copy_overworld_state(world: &World, info: &mut LevelData) {
    info.day_time = world.get_time_of_day();
    let state = world
        .weather
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .saved_state(info.data_version);
    info.clear_weather_time = state.clear_weather_time;
    info.weather = Some(state);
}

async fn save_snapshots(
    writer: Arc<dyn WorldInfoWriter>,
    snapshots: impl IntoIterator<Item = (PathBuf, LevelData)> + Send + 'static,
    maps: Option<MapSnapshot>,
    save: OwnedMutexGuard<()>,
) -> Result<OwnedMutexGuard<()>, WorldInfoError> {
    // Keep the guard in the writer even when its caller disconnects.
    tokio::task::spawn_blocking(move || {
        if let Some(maps) = maps {
            maps.write(true)?;
        }
        write_snapshots(writer.as_ref(), snapshots)?;
        Ok(save)
    })
    .await
    .map_err(io::Error::other)?
}

fn write_snapshots(
    writer: &dyn WorldInfoWriter,
    snapshots: impl IntoIterator<Item = (PathBuf, LevelData)>,
) -> Result<(), WorldInfoError> {
    let mut failure = None;
    for (path, info) in snapshots {
        if let Err(err) = writer.write_world_info(&info, &path) {
            error!(directory = %path.display(), %err, "Failed to save level metadata");
            failure.get_or_insert(err);
        }
    }
    failure.map_or(Ok(()), Err)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::data::VanillaData;
    use crate::world::scoreboard::{NoTarget, ScoreboardBuilder};
    use sculith_config::{AdvancedConfiguration, BasicConfiguration, TelemetryConfig};
    use sculith_data::game_rules::{GameRule, GameRuleValue};
    use sculith_nbt::{
        compound::NbtCompound,
        nbt_compress::{read_gzip_compound_tag, write_gzip_compound_tag},
    };
    use sculith_world::world_info::anvil::LEVEL_DAT_FILE_NAME;
    use std::fs::{self, File};
    use std::sync::{Mutex, PoisonError, mpsc};
    use std::time::Duration;

    fn write_java_clock_profile(
        root: &Path,
        profile: WorldClockSnapshot,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut clock = NbtCompound::new();
        clock.put_long("total_ticks", profile.time_of_day);
        clock.put_float("partial_tick", profile.partial_tick);
        clock.put_float("rate", profile.rate);
        clock.put_bool("paused", profile.paused);
        let mut data = NbtCompound::new();
        data.put_compound("minecraft:overworld", clock);
        let mut clocks = NbtCompound::new();
        clocks.put_compound("data", data);
        write_gzip_compound_tag(
            clocks,
            File::create(minecraft_data_dir(root).join("world_clocks.dat"))?,
        )?;
        Ok(())
    }

    #[tokio::test]
    async fn named_world_restores_java_game_time_before_writing_its_clock()
    -> Result<(), Box<dyn std::error::Error>> {
        let folder = tempfile::tempdir()?;
        let main = folder.path().join("world");
        let arena = main.join("arena");
        let mut info = LevelData::default_with_preset(Seed(7), "flat");
        info.day_time = 4_250;
        AnvilLevelInfo.write_world_info(&info, &main)?;
        AnvilLevelInfo.write_world_info(&info, &arena)?;

        for (path, world_age, day_time) in [(&main, 73_200, 4_250), (&arena, 92_700, 16_300)] {
            let legacy_file = path.join(LEVEL_DAT_FILE_NAME);
            let mut root = read_gzip_compound_tag(File::open(&legacy_file)?)?;
            let mut data = root
                .get_compound("Data")
                .cloned()
                .ok_or_else(|| io::Error::other("Missing Data in test level.dat"))?;
            data.put_long("Time", world_age);
            data.put_long("DayTime", day_time);
            root.put_compound("Data", data);
            write_gzip_compound_tag(root, File::create(legacy_file)?)?;
        }
        fs::remove_file(minecraft_data_dir(&arena).join("world_clocks.dat"))?;

        let primary_profile = WorldClockSnapshot {
            time_of_day: 4_250,
            world_age: 73_200,
            partial_tick: 0.375,
            rate: 1.25,
            paused: true,
        };
        write_java_clock_profile(&main, primary_profile)?;

        let basic = BasicConfiguration {
            default_level_name: main.to_string_lossy().into_owned(),
            allow_nether: false,
            allow_end: false,
            ..Default::default()
        };
        let mut config = AdvancedConfiguration::default();
        config.networking.bedrock.enabled = false;
        let server = Server::new(
            basic,
            config,
            TelemetryConfig::default(),
            VanillaData::default(),
            Vec::new(),
        )
        .await?;

        let primary = server.get_world_from_dimension(&Dimension::OVERWORLD);
        let world = server.try_create_world("arena".into(), Dimension::OVERWORLD)?;
        assert_eq!(primary.get_time_of_day(), 4_250);
        assert_eq!(primary.get_world_age(), 73_200);
        assert_eq!(world.get_time_of_day(), 16_300);
        assert_eq!(world.get_world_age(), 92_700);
        server
            .unload_world("arena")
            .await
            .map_err(io::Error::other)?;

        let clock = WorldClockSnapshot::read(&world.level.level_folder.dim_folder)?;
        assert_eq!(
            clock,
            Some(WorldClockSnapshot {
                time_of_day: 16_300,
                world_age: 92_700,
                ..WorldClockSnapshot::default()
            })
        );
        let java_profile = WorldClockSnapshot {
            time_of_day: 16_350,
            world_age: 92_700,
            partial_tick: 0.75,
            rate: 2.5,
            paused: true,
        };
        write_java_clock_profile(&arena, java_profile)?;
        let native_profile = WorldClockSnapshot {
            time_of_day: 18_500,
            world_age: 105_000,
            ..WorldClockSnapshot::default()
        };
        native_profile.write(&world.level.level_folder.dim_folder)?;

        let world = server.try_create_world("arena".into(), Dimension::OVERWORLD)?;
        let caves = server.try_create_world("arena".into(), Dimension::OVERWORLD_CAVES)?;
        let nether = server.try_create_world("arena".into(), Dimension::THE_NETHER)?;
        let snapshot = |world: &World| {
            WorldClockSnapshot::from(
                &*world
                    .level_time
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner),
            )
        };
        assert_eq!(snapshot(&world), native_profile);
        assert_eq!(snapshot(&caves), java_profile);
        assert_eq!(nether.get_time_of_day(), 0);
        assert_eq!(nether.get_world_age(), 92_700);
        assert_eq!(snapshot(&primary), primary_profile);
        server.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn spawn_properties_seed_world_rules_once_per_server_run()
    -> Result<(), Box<dyn std::error::Error>> {
        let folder = tempfile::tempdir()?;
        let main = folder.path().join("world");
        let arena = main.join("arena");
        let mut info = LevelData::default_with_preset(Seed(7), "flat");
        info.game_rules.spawn_mobs = true;
        info.game_rules.spawn_monsters = true;
        AnvilLevelInfo.write_world_info(&info, &main)?;
        info.game_rules.spawn_monsters = false;
        AnvilLevelInfo.write_world_info(&info, &arena)?;

        let basic = BasicConfiguration {
            default_level_name: main.to_string_lossy().into_owned(),
            allow_nether: true,
            allow_end: false,
            ..Default::default()
        };
        let mut config = AdvancedConfiguration::default();
        config.networking.bedrock.enabled = false;
        config.world.spawn_mobs = Some(false);
        let server = Server::new(
            basic,
            config,
            TelemetryConfig::default(),
            VanillaData::default(),
            Vec::new(),
        )
        .await?;

        let overworld = server.get_world_from_dimension(&Dimension::OVERWORLD);
        let nether = server.get_world_from_dimension(&Dimension::THE_NETHER);
        assert!(Arc::ptr_eq(&overworld.level_info, &nether.level_info));
        assert!(!overworld.level_info.load().game_rules.spawn_mobs);
        assert!(overworld.level_info.load().game_rules.spawn_monsters);

        let world = server.try_create_world("arena".into(), Dimension::OVERWORLD)?;
        assert!(!Arc::ptr_eq(&overworld.level_info, &world.level_info));
        assert!(!world.level_info.load().game_rules.spawn_mobs);
        assert!(!world.level_info.load().game_rules.spawn_monsters);
        world.set_game_rule(&GameRule::SpawnMobs, GameRuleValue::Bool(true));
        server
            .unload_world("arena")
            .await
            .map_err(io::Error::other)?;

        let reopened = server.try_create_world("./arena".into(), Dimension::OVERWORLD)?;
        assert!(reopened.level_info.load().game_rules.spawn_mobs);
        assert!(!reopened.level_info.load().game_rules.spawn_monsters);
        assert!(!overworld.level_info.load().game_rules.spawn_mobs);
        server.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn autosave_records_rules_and_weather_for_each_world_root()
    -> Result<(), Box<dyn std::error::Error>> {
        let folder = tempfile::tempdir()?;
        let main = folder.path().join("world");
        let basic = BasicConfiguration {
            default_level_name: main.to_string_lossy().into_owned(),
            allow_nether: true,
            allow_end: false,
            ..Default::default()
        };
        let mut config = AdvancedConfiguration::default();
        config.networking.bedrock.enabled = false;
        config.world.generator = sculith_config::world::WorldPreset::Flat;
        config.world.autosave_ticks = 1;
        let server = Server::new(
            basic,
            config,
            TelemetryConfig::default(),
            VanillaData::default(),
            Vec::new(),
        )
        .await?;
        let overworld = server.get_world_from_dimension(&Dimension::OVERWORLD);
        let nether = server.get_world_from_dimension(&Dimension::THE_NETHER);
        let arena = server.try_create_world("arena".into(), Dimension::OVERWORLD)?;
        for world in [&overworld, &arena] {
            world.set_game_rule(&GameRule::AdvanceTime, GameRuleValue::Bool(false));
            world.set_game_rule(&GameRule::AdvanceWeather, GameRuleValue::Bool(false));
        }
        overworld.set_time_of_day(4_250);
        overworld.set_weather_parameters(800, 0, false, false);
        nether.set_time_of_day(9_500);
        arena.set_time_of_day(7_500);
        arena.set_game_rule(&GameRule::KeepInventory, GameRuleValue::Bool(true));
        arena.set_weather_parameters(0, 1_200, true, true);

        // Independent roots can reach their autosave interval while the metadata writer is busy.
        let save = server.save_metadata_lock.lock().await;
        for world in [&nether, &arena, &overworld] {
            world.tick_environment();
        }
        tokio::task::yield_now().await;
        drop(save);
        server.tasks.close();
        tokio::time::timeout(Duration::from_secs(5), server.tasks.wait()).await?;

        // Read before shutdown or an explicit save can write either root.
        let primary = AnvilLevelInfo.read_world_info(&main);
        let independent = AnvilLevelInfo.read_world_info(&main.join("arena"));
        server.shutdown().await;
        let (primary, independent) = (primary?, independent?);
        assert_eq!(primary.day_time, 4_250);
        assert_eq!(primary.clear_weather_time, 800);
        assert!(!primary.game_rules.advance_weather);
        assert!(!primary.game_rules.keep_inventory);
        assert_eq!(independent.day_time, 7_500);
        assert!(!independent.game_rules.advance_weather);
        assert!(independent.game_rules.keep_inventory);
        let weather = independent
            .weather
            .ok_or_else(|| io::Error::other("Missing autosaved weather"))?;
        assert!(weather.raining && weather.thundering);
        assert_eq!((weather.rain_time, weather.thunder_time), (1_200, 1_200));
        Ok(())
    }

    #[tokio::test]
    async fn a_failed_scoreboard_save_keeps_the_world_open_for_retry()
    -> Result<(), Box<dyn std::error::Error>> {
        let folder = tempfile::tempdir()?;
        let main = folder.path().join("world");
        let info = LevelData::default_with_preset(Seed(7), "flat");
        AnvilLevelInfo.write_world_info(&info, &main)?;
        let basic = BasicConfiguration {
            default_level_name: main.to_string_lossy().into_owned(),
            allow_nether: false,
            allow_end: false,
            ..Default::default()
        };
        let mut config = AdvancedConfiguration::default();
        config.networking.bedrock.enabled = false;
        let server = Server::new(
            basic,
            config,
            TelemetryConfig::default(),
            VanillaData::default(),
            Vec::new(),
        )
        .await?;
        let arena = server.try_create_world("arena".into(), Dimension::OVERWORLD)?;
        let file = arena
            .level
            .level_folder
            .dim_folder
            .join(".sculith-scoreboard.json");
        *arena
            .scoreboard
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = ScoreboardBuilder::new()
            .objective("points", sculith_util::text::TextComponent::text("Points"))
            .score("#Arena", "points", 82)
            .build();

        std::fs::create_dir_all(&file)?;
        assert!(server.unload_world("arena").await.is_err());
        assert!(arena.is_open());
        std::fs::remove_dir(&file)?;
        server
            .unload_world("arena")
            .await
            .map_err(io::Error::other)?;

        let saved = std::fs::read(&file)?;
        let reopened = server.try_create_world("./arena".into(), Dimension::OVERWORLD)?;
        assert!(!Arc::ptr_eq(&arena, &reopened));
        assert_eq!(
            reopened
                .scoreboard
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .get_score_value("#Arena", "points"),
            Some(82)
        );
        arena
            .scoreboard
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .set_score_value(&NoTarget, "#Arena", "points", 999);
        assert!(arena.save().await.is_err());
        assert_eq!(std::fs::read(&file)?, saved);

        server.shutdown().await;
        Ok(())
    }

    struct HeldWriter {
        entered: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
        release: Mutex<mpsc::Receiver<()>>,
    }

    impl WorldInfoWriter for HeldWriter {
        fn write_world_info(&self, _: &LevelData, _: &Path) -> Result<(), WorldInfoError> {
            if let Some(entered) = self.entered.lock().unwrap().take() {
                let _ = entered.send(());
            }
            self.release
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(5))
                .unwrap();
            Ok(())
        }
    }

    #[tokio::test]
    async fn a_cancelled_metadata_save_holds_the_writer_until_the_disk_write_ends() {
        let save = Arc::new(tokio::sync::Mutex::new(()));
        let (entered, started) = tokio::sync::oneshot::channel();
        let (resume, release) = mpsc::channel();
        let writer = Arc::new(HeldWriter {
            entered: Mutex::new(Some(entered)),
            release: Mutex::new(release),
        });
        let task = tokio::spawn(save_snapshots(
            writer,
            [(PathBuf::from("world"), LevelData::default(Seed(7)))],
            None,
            save.clone().lock_owned().await,
        ));
        started.await.unwrap();
        task.abort();
        assert!(task.await.is_err());
        assert!(save.try_lock().is_err());
        resume.send(()).unwrap();
        let _next = tokio::time::timeout(Duration::from_secs(3), save.lock())
            .await
            .unwrap();
    }
}
