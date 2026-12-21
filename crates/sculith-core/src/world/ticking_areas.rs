//! One writer per level folder for named ticking areas and /forceload columns.

use std::{
    collections::BTreeSet,
    io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, PoisonError},
    time::Duration,
};

use rustc_hash::FxHashSet;
use sculith_util::math::vector2::Vector2;
use sculith_world::world_info::ticking_areas::{
    self as metadata, TickingAreaDimensions, same_name, valid_name,
};
pub use sculith_world::world_info::ticking_areas::{AreaShape, MAX_AREAS, TickingArea};

use super::{World, ticking_area_completions};

#[derive(Clone, Copy)]
pub enum AreaSelection<'a> {
    All,
    Name(&'a str),
    Column(Vector2<i32>),
}

impl AreaSelection<'_> {
    fn matches(self, area: &TickingArea) -> bool {
        match self {
            Self::All => true,
            Self::Name(name) => same_name(name, &area.name),
            Self::Column(column) => area.shape.contains(column),
        }
    }
}

#[derive(Default)]
struct SavedAreas {
    dimensions: TickingAreaDimensions,
    dirty: bool,
    forced: metadata::ForcedChunks,
    forced_dirty: bool,
}

pub struct TickingAreas {
    root: PathBuf,
    data: Arc<Mutex<SavedAreas>>,
    save_order: Arc<tokio::sync::Mutex<()>>,
}

impl TickingAreas {
    pub(super) fn empty(root: &Path) -> Self {
        Self::new(root.to_path_buf(), SavedAreas::default())
    }

    pub(crate) fn read(root: &Path) -> io::Result<Self> {
        Ok(Self::new(
            root.to_path_buf(),
            SavedAreas {
                dimensions: metadata::read(root)?,
                forced: metadata::read_forced(root)?,
                ..SavedAreas::default()
            },
        ))
    }

    fn new(root: PathBuf, saved: SavedAreas) -> Self {
        Self {
            root,
            data: Arc::new(Mutex::new(saved)),
            save_order: Arc::default(),
        }
    }

    async fn save(&self) -> Result<(), String> {
        let writer = self.save_order.clone().lock_owned().await;
        let root = self.root.clone();
        let (areas, forced) = {
            let data = self.data.lock().unwrap_or_else(PoisonError::into_inner);
            if !data.dirty && !data.forced_dirty {
                return Ok(());
            }
            (
                data.dirty.then(|| data.dimensions.clone()),
                data.forced_dirty.then(|| data.forced.clone()),
            )
        };
        let data = self.data.clone();
        tokio::task::spawn_blocking(move || {
            let _writer = writer;
            if let Some(snapshot) = &areas {
                metadata::write(&root, snapshot)?;
            }
            if let Some(snapshot) = &forced {
                metadata::write_forced(&root, snapshot)?;
            }
            let mut data = data.lock().unwrap_or_else(PoisonError::into_inner);
            if areas.as_ref() == Some(&data.dimensions) {
                data.dirty = false;
            }
            if forced.as_ref() == Some(&data.forced) {
                data.forced_dirty = false;
            }
            Ok::<_, io::Error>(())
        })
        .await
        .map_err(|error| format!("Ticking area save task failed: {error}"))?
        .map_err(|error| format!("Failed to save ticking areas: {error}"))
    }
}

impl World {
    pub(crate) fn restore_ticking_area_tickets(&self) {
        let data = self
            .ticking_areas
            .data
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        self.replace_persistent_tickets(&data);
    }

    pub(crate) fn forceload_columns(&self) -> BTreeSet<[i32; 2]> {
        self.ticking_areas
            .data
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .forced
            .get(self.dimension.minecraft_name)
            .cloned()
            .unwrap_or_default()
    }

    pub(crate) fn edit_forceload(
        &self,
        edit: impl FnOnce(&mut BTreeSet<[i32; 2]>),
    ) -> Result<usize, &'static str> {
        let admission = self
            .player_admission
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if !*admission {
            return Err("World is unloading");
        }
        let mut data = self
            .ticking_areas
            .data
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let dimension = self.dimension.minecraft_name;
        let mut next = data.forced.clone();
        let columns = next.entry(dimension.to_owned()).or_default();
        edit(columns);
        let changed = data.forced.get(dimension).map_or_else(
            || columns.len(),
            |before| before.symmetric_difference(columns).count(),
        );
        if changed == 0 {
            return Ok(0);
        }
        if columns.is_empty() {
            next.remove(dimension);
        }
        metadata::validate_forced(&next)?;
        data.forced = next;
        data.forced_dirty = true;
        let reload = self.replace_persistent_tickets(&data);
        drop(data);
        drop(admission);
        if reload {
            self.update_active_chunks();
        }
        Ok(changed)
    }

    pub(crate) async fn preload_ticking_areas(&self) -> io::Result<()> {
        let columns: FxHashSet<_> = {
            let data = self
                .ticking_areas
                .data
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            data.dimensions
                .get(self.dimension.minecraft_name)
                .into_iter()
                .flatten()
                .filter(|area| area.preload)
                .flat_map(|area| area.shape.columns())
                .collect()
        };
        if columns.is_empty() {
            return Ok(());
        }
        tokio::time::timeout(Duration::from_secs(180), async {
            while columns.iter().any(|pos| !self.level.is_chunk_loaded(pos)) {
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .map_err(|_| {
            io::Error::new(
                io::ErrorKind::TimedOut,
                format!(
                    "Timed out preloading ticking areas in {}",
                    self.dimension.minecraft_name
                ),
            )
        })?;
        tracing::debug!(
            target: "sculith::ticking_areas",
            dimension = self.dimension.minecraft_name,
            columns = columns.len(),
            "Preloaded ticking area columns"
        );
        Ok(())
    }

    pub(super) async fn save_ticking_areas(&self) -> Result<(), String> {
        self.ticking_areas.save().await
    }

    pub(crate) fn ticking_area_names(&self) -> Vec<String> {
        let mut names: Vec<_> = self
            .ticking_areas
            .data
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .dimensions
            .get(self.dimension.minecraft_name)
            .into_iter()
            .flatten()
            .map(|area| area.name.clone())
            .collect();
        names.sort_unstable();
        names
    }

    pub(crate) fn list_ticking_areas(
        &self,
        all_dimensions: bool,
    ) -> (TickingAreaDimensions, usize) {
        let data = self
            .ticking_areas
            .data
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let total = data.dimensions.values().map(Vec::len).sum();
        let dimensions = data
            .dimensions
            .iter()
            .filter(|(key, areas)| {
                !areas.is_empty()
                    && (all_dimensions || key.as_str() == self.dimension.minecraft_name)
            })
            .map(|(key, areas)| (key.clone(), areas.clone()))
            .collect();
        (dimensions, total)
    }

    pub(crate) fn add_ticking_area(
        &self,
        name: Option<&str>,
        shape: AreaShape,
        preload: bool,
    ) -> Result<(TickingArea, usize), String> {
        shape.validate()?;
        let added = self
            .edit_ticking_areas(|areas, total| {
                if total >= MAX_AREAS {
                    return Err(format!("All {MAX_AREAS} ticking area slots are in use"));
                }
                let used = |name: &str| areas.iter().any(|area| same_name(&area.name, name));
                let name = match name.filter(|name| !name.is_empty()) {
                    Some(name) if !valid_name(name) => {
                        return Err("Invalid ticking area name".to_owned());
                    }
                    Some(name) if used(name) => {
                        return Err(format!("Ticking area {name} already exists"));
                    }
                    Some(name) => name.to_owned(),
                    None => (0..MAX_AREAS)
                        .map(|i| format!("Area{i}"))
                        .find(|name| !used(name))
                        .ok_or_else(|| "No available ticking area name".to_owned())?,
                };
                let area = TickingArea {
                    name,
                    shape,
                    preload,
                };
                areas.push(area.clone());
                Ok((area, total + 1))
            })
            .ok_or_else(|| "World is unloading".to_owned())??;
        ticking_area_completions::publish_world(self);
        Ok(added)
    }

    pub(crate) fn remove_ticking_areas(
        &self,
        selection: AreaSelection<'_>,
    ) -> (Vec<TickingArea>, usize) {
        let (removed, remaining) = self
            .edit_ticking_areas(|areas, total| {
                let mut removed = Vec::new();
                areas.retain(|area| {
                    if selection.matches(area) {
                        removed.push(area.clone());
                        false
                    } else {
                        true
                    }
                });
                let remaining = total - removed.len();
                (removed, remaining)
            })
            .unwrap_or_default();
        if !removed.is_empty() {
            ticking_area_completions::publish_world(self);
        }
        (removed, remaining)
    }

    pub(crate) fn set_ticking_area_preload(
        &self,
        selection: AreaSelection<'_>,
        value: Option<bool>,
    ) -> Vec<TickingArea> {
        self.edit_ticking_areas(|areas, _| {
            areas
                .iter_mut()
                .filter(|area| selection.matches(area))
                .map(|area| {
                    if let Some(value) = value {
                        area.preload = value;
                    }
                    area.clone()
                })
                .collect()
        })
        .unwrap_or_default()
    }

    fn edit_ticking_areas<T>(
        &self,
        edit: impl FnOnce(&mut Vec<TickingArea>, usize) -> T,
    ) -> Option<T> {
        let admission = self
            .player_admission
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if !*admission {
            return None;
        }
        let mut data = self
            .ticking_areas
            .data
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let dimension = self.dimension.minecraft_name;
        let total = data.dimensions.values().map(Vec::len).sum();
        let mut areas = data.dimensions.remove(dimension).unwrap_or_default();
        let previous = areas.clone();
        let result = edit(&mut areas, total);
        let changed = previous != areas;
        if !areas.is_empty() {
            data.dimensions.insert(dimension.to_owned(), areas);
        }
        data.dirty |= changed;
        let reload = changed && self.replace_persistent_tickets(&data);
        drop(data);
        drop(admission);
        if reload {
            self.update_active_chunks();
        }
        Some(result)
    }

    fn replace_persistent_tickets(&self, data: &SavedAreas) -> bool {
        // Persistent owners share one ticket per column. Temporary plugin and
        // game-test references stay separate and never enter either save file.
        let dimension = self.dimension.minecraft_name;
        let next: FxHashSet<_> = data
            .dimensions
            .get(dimension)
            .into_iter()
            .flatten()
            .flat_map(|area| area.shape.columns())
            .chain(
                data.forced
                    .get(dimension)
                    .into_iter()
                    .flatten()
                    .map(|&[x, z]| Vector2::new(x, z)),
            )
            .collect();
        let previous = self.persistent_columns.load_full();
        if next == *previous {
            return false;
        }
        let mut loading = self
            .level
            .chunk_loading
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        for pos in previous.difference(&next) {
            loading.remove_force_ticket(*pos);
        }
        for pos in next.difference(&previous) {
            loading.add_force_ticket(*pos);
        }
        self.persistent_columns.store(Arc::new(next));
        loading.send_change();
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{data::VanillaData, server::Server};
    use sculith_config::{AdvancedConfiguration, BasicConfiguration, TelemetryConfig};
    use sculith_data::dimension::Dimension;
    use sculith_util::world_seed::Seed;
    use sculith_world::world_info::{LevelData, WorldInfoWriter, anvil::AnvilLevelInfo};

    fn run_forceload(world: &Arc<World>, input: &str) -> Result<i32, String> {
        use crate::command::{CommandSender, CommandSource};
        use sculith_util::{math::vector3::Vector3, text::TextComponent};

        let server = world.server.upgrade().ok_or("missing test server")?;
        let source = CommandSource::new(
            CommandSender::Console,
            world.clone(),
            None,
            Vector3::new(0.0, 100.0, 0.0),
            Vector2::new(0.0, 0.0),
            "Test".to_owned(),
            TextComponent::text("Test"),
            server.clone(),
        )
        .with_silent();
        server
            .command_dispatcher
            .load()
            .execute_input(input, &source)
            .map_err(|err| err.message.get_text())
    }

    #[tokio::test]
    async fn forceload_survives_unload_without_promoting_temporary_tickets()
    -> Result<(), Box<dyn std::error::Error>> {
        let folder = tempfile::tempdir()?;
        let main = folder.path().join("world");
        AnvilLevelInfo.write_world_info(&LevelData::default_with_preset(Seed(7), "flat"), &main)?;
        let basic = BasicConfiguration {
            default_level_name: main.to_string_lossy().into_owned(),
            allow_nether: true,
            allow_end: false,
            ..Default::default()
        };
        let mut config = AdvancedConfiguration::default();
        config.networking.bedrock.enabled = false;
        config.world.autosave_ticks = 0;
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
        let manual = Vector2::new(-2, 1);
        let temporary = Vector2::new(5, -6);
        let shared = Vector2::new(-1, 1);
        assert_eq!(run_forceload(&arena, "forceload add -32 16 -1 16")?, 2);
        assert_eq!(run_forceload(&nether, "forceload add 16 0")?, 1);
        arena.set_force_loaded_chunks([temporary, shared], true);
        arena.add_ticking_area(Some("Shared"), AreaShape::circle(shared, 0), false)?;
        assert!(arena.is_chunk_force_loaded(manual));
        assert!(!overworld.is_chunk_force_loaded(manual));
        assert!(!overworld.is_chunk_force_loaded(Vector2::new(1, 0)));
        let blocker = arena
            .level
            .level_folder
            .root_folder
            .join("sculith-forceload.tmp");
        std::fs::create_dir(&blocker)?;
        assert!(server.unload_world("arena").await.is_err());
        assert!(arena.is_open());
        assert!(arena.is_chunk_force_loaded(manual));
        std::fs::remove_dir(&blocker)?;
        server.unload_world("arena").await?;

        let reopened = server.try_create_world("./arena".into(), Dimension::OVERWORLD)?;
        assert!(reopened.is_chunk_force_loaded(manual));
        assert!(!reopened.is_chunk_force_loaded(temporary));
        assert_eq!(run_forceload(&reopened, "forceload query")?, 2);
        assert_eq!(run_forceload(&reopened, "forceload query -32 16")?, 1);
        assert_eq!(run_forceload(&reopened, "forceload remove -32 16")?, 1);
        assert!(!reopened.is_chunk_force_loaded(manual));
        reopened.set_force_loaded_chunks([temporary], true);
        assert_eq!(run_forceload(&reopened, "forceload remove all")?, 1);
        assert!(reopened.is_chunk_force_loaded(temporary));
        assert!(reopened.is_chunk_force_loaded(shared));
        server.unload_world("arena").await?;
        let last = server.try_create_world("arena".into(), Dimension::OVERWORLD)?;
        assert!(!last.is_chunk_force_loaded(manual));
        assert!(!last.is_chunk_force_loaded(temporary));
        assert!(last.is_chunk_force_loaded(shared));
        last.remove_ticking_areas(AreaSelection::All);
        assert!(!last.is_chunk_force_loaded(shared));
        server.shutdown().await;
        assert_eq!(
            metadata::read_forced(&main)?,
            metadata::ForcedChunks::from([(
                Dimension::THE_NETHER.minecraft_name.to_owned(),
                BTreeSet::from([[1, 0]]),
            )])
        );
        Ok(())
    }

    #[tokio::test]
    async fn shutdown_and_retryable_unload_save_ticking_areas()
    -> Result<(), Box<dyn std::error::Error>> {
        let folder = tempfile::tempdir()?;
        let main = folder.path().join("world");
        AnvilLevelInfo.write_world_info(&LevelData::default_with_preset(Seed(7), "flat"), &main)?;
        let basic = BasicConfiguration {
            default_level_name: main.to_string_lossy().into_owned(),
            allow_nether: true,
            allow_end: false,
            ..Default::default()
        };
        let mut config = AdvancedConfiguration::default();
        config.networking.bedrock.enabled = false;
        config.world.autosave_ticks = 0;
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
        let shape = AreaShape::circle(Vector2::new(0, 0), 0);
        let (main_area, _) = overworld.add_ticking_area(Some("Main"), shape, false)?;
        let (nether_area, _) = nether.add_ticking_area(Some("Nether"), shape, false)?;
        arena.add_ticking_area(Some("Discard"), shape, false)?;
        assert!(Arc::ptr_eq(&overworld.ticking_areas, &nether.ticking_areas));
        assert!(!Arc::ptr_eq(&overworld.ticking_areas, &arena.ticking_areas));

        let writer = arena.ticking_areas.save_order.lock().await;
        let mut closing = Box::pin(arena.close_for_unload("arena"));
        assert!(futures::poll!(closing.as_mut()).is_pending());
        assert!(!arena.is_open());
        assert!(
            arena
                .add_ticking_area(Some("WhileClosing"), shape, false)
                .is_err()
        );
        drop(closing);
        assert!(arena.is_open());
        drop(writer);

        let arena_root = &arena.level.level_folder.root_folder;
        let blocker = arena_root.join("sculith-ticking-areas.tmp");
        std::fs::create_dir(&blocker)?;
        assert!(
            matches!(server.unload_world("arena").await, Err(err) if err.contains("Failed to save ticking areas"))
        );
        assert!(arena.is_open());
        std::fs::remove_dir(&blocker)?;

        let (removed, _) = arena.remove_ticking_areas(AreaSelection::Name("Discard"));
        assert_eq!(removed.len(), 1);
        let (arena_area, _) = arena.add_ticking_area(Some("Arena"), shape, true)?;
        server.unload_world("arena").await?;
        assert!(!arena.is_open());
        assert!(
            arena
                .add_ticking_area(Some("AfterClose"), shape, false)
                .is_err()
        );

        std::fs::create_dir(&blocker)?;
        arena.save_ticking_areas().await?;
        std::fs::remove_dir(&blocker)?;
        let reopened = server.try_create_world("./arena".into(), Dimension::OVERWORLD)?;
        assert_eq!(
            reopened.list_ticking_areas(true).0,
            [(
                Dimension::OVERWORLD.minecraft_name.to_owned(),
                vec![arena_area]
            )]
            .into(),
        );

        server.shutdown().await;
        assert_eq!(
            metadata::read(&main)?,
            [
                (
                    Dimension::OVERWORLD.minecraft_name.to_owned(),
                    vec![main_area]
                ),
                (
                    Dimension::THE_NETHER.minecraft_name.to_owned(),
                    vec![nether_area]
                ),
            ]
            .into(),
        );
        Ok(())
    }
}
