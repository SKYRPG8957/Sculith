use crate::chunk_system::{ChunkListener, ChunkLoading, GenerationSchedule, LevelChannel};
use crate::generation::generator::WorldGenerator;
use crate::lighting::{DynamicLightEngine, LightEngine};
use crate::{
    chunk::{
        ChunkData, ChunkEntityData, DownwardWaterTick, RegionalBlockLighting, RegionalFluid,
        RegionalFluidTick, RegionalWaterTick,
        io::{Dirtiable, FileIO, LoadedData, file_manager::LevelFileIO},
        palette::has_random_ticking_fluid,
    },
    data::checkpoint::{
        CheckpointFence, EntityChunkImage, RegionWaiters, RegionWriteAccess, write_entities,
    },
    generation::get_world_gen_with_all_settings,
    tick::{OrderedTick, ScheduledTick, TickPriority, order},
    world::WorldPortalExt,
};
use crossbeam::queue::SegQueue;
use futures::stream::{FuturesUnordered, StreamExt, TryStreamExt};
use rand::Rng;
use rayon::prelude::*;
use rustc_hash::{FxBuildHasher, FxHashMap, FxHashSet};
use sculith_config::{lighting::LightingEngineConfig, world::LevelConfig};
use sculith_data::biome::Biome;
use sculith_data::dimension::Dimension;
use sculith_data::{
    Block, BlockDirection, BlockStateId, block_properties::has_random_ticks, fluid::Fluid,
};
use sculith_util::arc_cell::ArcCell;
use sculith_util::math::{position::BlockPos, vector2::Vector2};
use sculith_util::shard_map::{Entry, Ref, ShardMap, TryResult};
use sculith_util::world_seed::Seed;
use std::collections::hash_map::Entry as HashEntry;
use std::sync::{Arc, Mutex, OnceLock, TryLockError, Weak};
use std::time::Duration;
use std::{
    path::PathBuf,
    sync::atomic::{AtomicBool, AtomicU64, Ordering},
    thread,
};
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, trace, warn};
// use tokio::runtime::Handle;
use tokio::{
    select,
    sync::{
        mpsc::{self, Receiver},
        oneshot,
    },
    task::JoinHandle,
};
use tokio_util::task::TaskTracker;

pub type SyncChunk = Arc<ChunkData>;
pub type SyncEntityChunk = Arc<ChunkEntityData>;

/// Commits ready property changes in callback order to the loaded source chunk.
///
/// The caller's region permit must cover every chunk accepted by `owns` until this returns.
/// State reads may extend one chunk in either horizontal direction. The first
/// callback that needs the world and all callbacks behind it stay queued.
pub fn apply_regional_block_properties(
    loaded: &ShardMap<Vector2<i32>, SyncChunk, FxBuildHasher>,
    expected: &SyncChunk,
    limit: usize,
    owns: impl Fn(Vector2<i32>) -> bool,
    update: impl Fn(
        &Block,
        BlockPos,
        BlockStateId,
        &dyn Fn(BlockPos) -> Option<BlockStateId>,
    ) -> Option<BlockStateId>,
) -> Option<Vec<(BlockPos, BlockStateId, BlockStateId)>> {
    let attempt = |allow_prefix| {
        apply_regional_chunk_tick(loaded, expected, &owns, |chunk, read, can_commit| {
            chunk.try_apply_ready_block_properties(limit, read, can_commit, &update, allow_prefix)
        })
    };
    attempt(false).or_else(|| attempt(true))
}

fn apply_regional_chunk_tick<R>(
    loaded: &ShardMap<Vector2<i32>, SyncChunk, FxBuildHasher>,
    expected: &SyncChunk,
    owns: impl Fn(Vector2<i32>) -> bool,
    apply: impl Fn(
        &ChunkData,
        &dyn Fn(BlockPos) -> Option<BlockStateId>,
        &dyn Fn() -> bool,
    ) -> Option<R>,
) -> Option<R> {
    let source = Vector2::new(expected.x, expected.z);
    if !owns(source) {
        return None;
    }
    let TryResult::Present(chunk) = loaded.try_get(&source) else {
        return None;
    };
    if !Arc::ptr_eq(chunk.value(), expected) {
        return None;
    }

    let first_neighbor = std::cell::Cell::new(None);
    let can_commit = || owns(source);
    let local = apply(
        &chunk,
        &|pos| {
            first_neighbor.set(Some(pos.chunk_position()));
            None
        },
        &can_commit,
    );
    if local.is_some() || first_neighbor.get().is_none_or(|pos| !owns(pos)) {
        return local;
    }

    // Retain the loaded-map references as well as the read locks. Acquiring a
    // shard or palette never waits while another palette is held.
    let neighbors = [
        (-1, -1),
        (-1, 0),
        (-1, 1),
        (0, -1),
        (0, 1),
        (1, -1),
        (1, 0),
        (1, 1),
    ]
    .map(|(dx, dz)| {
        let pos = source.add_raw(dx, dz);
        if owns(pos)
            && let TryResult::Present(neighbor) = loaded.try_get(&pos)
        {
            Some(neighbor)
        } else {
            None
        }
    });
    let palettes = neighbors.each_ref().map(|neighbor| {
        let chunk = neighbor.as_ref()?;
        let sections = &chunk.section;
        let palettes = sections.block_sections.try_read()?;
        Some((*chunk.key(), sections, palettes))
    });
    let read_neighbor = |position: BlockPos| {
        let (pos, relative) = position.chunk_and_chunk_relative_position();
        let (_, sections, palettes) = palettes
            .iter()
            .flatten()
            .find(|(chunk, ..)| *chunk == pos)?;
        sections.read_block_from_palettes(palettes, relative)
    };
    apply(&chunk, &read_neighbor, &can_commit)
}

type EntityLoadWaiters = FxHashMap<Vector2<i32>, Vec<oneshot::Sender<SyncEntityChunk>>>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LoadedChunkChange {
    Loaded(Vector2<i32>),
    Unloaded(Vector2<i32>),
}

pub type ChunkSaver = LevelFileIO<ChunkData>;

pub type EntitySaver = LevelFileIO<ChunkEntityData>;

pub(crate) type SaveCompletion = oneshot::Sender<Result<(), String>>;

pub(crate) struct SaveRequest {
    pub completion: Option<SaveCompletion>,
    pub checkpoint_chunks: FxHashSet<Vector2<i32>>,
    pub clock: Option<crate::world_info::clock::WorldClockSnapshot>,
}

/// The `Level` module provides functionality for working with chunks within or outside a Minecraft world.
///
/// Key features include:
///
/// - **Chunk Loading:** Efficiently loads chunks from disk.
/// - **Chunk Caching:** Stores accessed chunks in memory for faster access.
/// - **Chunk Generation:** Generates new chunks on-demand using a specified `WorldGenerator`.
///
/// For more details on world generation, refer to the `WorldGenerator` module.
pub struct Level {
    pub seed: Seed,
    pub world_portal: ArcCell<Option<Arc<dyn WorldPortalExt>>>,
    pub level_folder: Arc<LevelFolder>,
    pub lighting_config: LightingEngineConfig,

    /// Counts the number of ticks that have been scheduled for this world
    schedule_tick_counts: AtomicU64,

    // Chunks that are paired with chunk watchers. When a chunk is no longer watched, it is removed
    // from the loaded chunks map and sent to the underlying ChunkIO
    pub loaded_chunks: Arc<ShardMap<Vector2<i32>, SyncChunk, FxBuildHasher>>,
    pub(crate) loaded_chunk_changes: Arc<SegQueue<LoadedChunkChange>>,
    loaded_entity_chunks: Arc<ShardMap<Vector2<i32>, SyncEntityChunk, FxBuildHasher>>,
    entity_chunk_handoff: Mutex<EntityLoadWaiters>,
    pub chunks_with_scheduled_ticks: Arc<ShardMap<Vector2<i32>, ()>>,
    pub chunk_loading: Mutex<ChunkLoading>,

    chunk_watchers: Arc<ShardMap<Vector2<i32>, usize>>,

    pub chunk_saver: Arc<ChunkSaver>,
    checkpoint_fence: Arc<CheckpointFence>,
    region_waiters: RegionWaiters,
    entity_saver: Arc<EntitySaver>,

    pub world_gen: ArcCell<WorldGenerator>,

    /// Handles runtime lighting updates
    pub light_engine: DynamicLightEngine,

    /// Tracks tasks associated with this world instance
    tasks: TaskTracker,
    pub rt_handle: OnceLock<tokio::runtime::Handle>,
    pub chunk_system_tasks: TaskTracker,
    /// Notification that interrupts tasks for shutdown
    pub cancel_token: CancellationToken,

    pub shut_down_chunk_system: AtomicBool,
    pub should_save: AtomicBool,
    manual_saves: mpsc::UnboundedSender<SaveRequest>,
    pub should_unload: AtomicBool,
    /// Whether periodic autosaving is enabled. Toggled by `/save-off` and `/save-on`;
    /// a manual `/save-all` still saves while this is `false`.
    pub save_enabled: AtomicBool,
    /// Number of ticks between autosave checks. If 0, autosave is disabled.
    pub autosave_ticks: u64,

    pub level_channel: Arc<LevelChannel>,
    pub thread_tracker: Mutex<Vec<thread::JoinHandle<()>>>,
    pub chunk_listener: Arc<ChunkListener>,
}

#[derive(Default)]
pub struct TickData {
    pub block_ticks: Vec<OrderedTick<&'static Block>>,
    pub fluid_ticks: Vec<OrderedTick<&'static Fluid>>,
    pub random_ticks: Vec<RandomTickSample>,
}

impl TickData {
    /// Execute the world's sorted callbacks without splitting a redstone or fluid
    /// dependency at an arbitrary worker batch boundary. Block callbacks run first.
    pub fn run_scheduled(
        &self,
        mut block: impl FnMut(&OrderedTick<&'static Block>),
        mut fluid: impl FnMut(&OrderedTick<&'static Fluid>),
    ) {
        for tick in &self.block_ticks {
            block(tick);
        }
        for tick in &self.fluid_ticks {
            fluid(tick);
        }
    }
}

/// Keeps a set of columns published across a multi-chunk read or edit.
/// This is independent of player views, simulation distance and saved force loads.
#[must_use]
pub struct LoadedColumns {
    level: Arc<Level>,
    positions: Vec<Vector2<i32>>,
}

impl Drop for LoadedColumns {
    fn drop(&mut self) {
        let mut loading = self
            .level
            .chunk_loading
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for &pos in &self.positions {
            if let HashEntry::Occupied(mut readers) = loading.terrain_readers.entry(pos) {
                *readers.get_mut() -= 1;
                if *readers.get() == 0 {
                    readers.remove();
                }
            }
        }
    }
}

struct ForceChunkTicket<'a> {
    level: &'a Level,
    pos: Vector2<i32>,
}

impl<'a> ForceChunkTicket<'a> {
    fn new(level: &'a Level, pos: Vector2<i32>) -> Self {
        let mut loading = level
            .chunk_loading
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        loading.add_force_ticket(pos);
        loading.send_change();
        Self { level, pos }
    }
}

impl Drop for ForceChunkTicket<'_> {
    fn drop(&mut self) {
        self.level
            .chunk_listener
            .remove_closed_chunk_listeners(self.pos);
        let mut loading = self
            .level
            .chunk_loading
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        loading.remove_force_ticket(self.pos);
        loading.send_change();
    }
}

pub struct ScheduledTickGroup {
    pub chunks: Vec<Vector2<i32>>,
    pub step: ScheduledTickStep,
}

#[derive(Clone, Copy)]
pub enum ScheduledTickStep {
    Advance(Option<u64>),
    Ready,
}

#[derive(Clone, Copy)]
pub struct RandomTickSample {
    pub position: BlockPos,
    pub tick_block: bool,
    pub tick_fluid: bool,
}

pub struct LevelFolder {
    pub root_folder: PathBuf,
    pub dim_folder: PathBuf,
    pub region_folder: PathBuf,
    pub entities_folder: PathBuf,
    pub poi_folder: PathBuf,
}

impl LevelFolder {
    #[must_use]
    pub fn new(root_folder: PathBuf, dim_folder: PathBuf) -> Self {
        Self {
            region_folder: dim_folder.join("region"),
            entities_folder: dim_folder.join("entities"),
            poi_folder: dim_folder.join("poi"),
            root_folder,
            dim_folder,
        }
    }

    #[must_use]
    pub fn for_dimension(root_folder: PathBuf, dimension: &Dimension) -> Self {
        let (namespace, name) = dimension
            .minecraft_name
            .split_once(':')
            .unwrap_or(("minecraft", dimension.minecraft_name));
        let canonical = root_folder.join("dimensions").join(namespace).join(name);
        let dim_folder = if canonical.exists() {
            canonical
        } else if dimension.minecraft_name == Dimension::OVERWORLD.minecraft_name
            && root_folder.join("region").exists()
        {
            root_folder.clone()
        } else if dimension.minecraft_name == Dimension::THE_NETHER.minecraft_name
            && root_folder.join("DIM-1").join("region").exists()
        {
            root_folder.join("DIM-1")
        } else if dimension.minecraft_name == Dimension::THE_END.minecraft_name
            && root_folder.join("DIM1").join("region").exists()
        {
            root_folder.join("DIM1")
        } else {
            canonical
        };
        Self::new(root_folder, dim_folder)
    }
}

impl Level {
    #[must_use]
    pub fn from_root_folder(
        level_config: &LevelConfig,
        root_folder: PathBuf,
        seed: i64,
        dimension: Dimension,
    ) -> Arc<Self> {
        Self::with_checkpoint_fence(level_config, root_folder, seed, dimension, Arc::default())
    }

    #[must_use]
    #[expect(clippy::too_many_lines)]
    pub fn with_checkpoint_fence(
        level_config: &LevelConfig,
        root_folder: PathBuf,
        seed: i64,
        dimension: Dimension,
        checkpoint_fence: Arc<CheckpointFence>,
    ) -> Arc<Self> {
        // 26.2 canonical layout: root_folder/dimensions/<namespace>/<name>
        let level_folder = Arc::new(LevelFolder::for_dimension(root_folder, &dimension));
        let _ = std::fs::create_dir_all(&level_folder.region_folder);
        let _ = std::fs::create_dir_all(&level_folder.entities_folder);
        let _ = std::fs::create_dir_all(&level_folder.poi_folder);

        let main_folder = &level_folder.root_folder;

        let mut is_flat = false;
        let mut flat_layers = Vec::new();
        let mut flat_biome = "minecraft:plains".to_string();
        let mut generator_settings_name: Option<String> = None;
        let mut biome_source: Option<crate::world_info::BiomeSource> = None;
        let mut structure_overrides: Option<Vec<String>> = None;

        let saved_settings = crate::world_info::data_files::read_world_gen_settings(main_folder);
        let generate_structures = level_config.generate_structures.unwrap_or_else(|| {
            saved_settings
                .as_ref()
                .map(|settings| settings.generate_structures)
                .or_else(|| crate::world_info::anvil::read_legacy_structure_generation(main_folder))
                .unwrap_or(true)
        });

        if let Some(dim_settings) = saved_settings
            .as_ref()
            .and_then(|settings| settings.dimensions.get(dimension.minecraft_name))
        {
            biome_source.clone_from(&dim_settings.generator.biome_source);

            if dim_settings.generator.generator_type == "minecraft:flat" {
                is_flat = true;
                let flat_settings = dim_settings
                    .generator
                    .settings
                    .as_ref()
                    .and_then(crate::world_info::GeneratorSettings::as_flat_settings)
                    .or_else(|| {
                        crate::world_info::FlatLevelGeneratorPreset::from_name("classic_flat")
                            .map(|p| p.settings)
                    });
                if let Some(flat_settings) = flat_settings {
                    flat_layers = flat_settings.to_flat_layers();
                    structure_overrides = flat_settings.structure_overrides_vec();
                    flat_biome = flat_settings.biome;
                }
            } else if let Some(crate::world_info::GeneratorSettings::Reference(s)) =
                &dim_settings.generator.settings
            {
                generator_settings_name = Some(s.clone());
            }
        }

        let dim_min_y = dimension.min_y;
        let dim_height = dimension.height;
        let seed = Seed(seed as u64);
        let structure_overrides = if generate_structures {
            structure_overrides.as_deref()
        } else {
            Some(&[][..])
        };
        let world_gen: Arc<WorldGenerator> = Arc::from(get_world_gen_with_all_settings(
            seed,
            dimension,
            is_flat,
            flat_layers,
            flat_biome,
            generator_settings_name.as_deref(),
            biome_source.as_ref(),
            structure_overrides,
        ));
        if let Some(cache) = world_gen.global_structure_cache() {
            cache.ensure_strongholds_generated();
        }

        let target_format =
            crate::chunk::io::converter::RegionFormat::from_config(&level_config.chunk);
        for folder in [&level_folder.region_folder, &level_folder.entities_folder] {
            match crate::chunk::io::converter::convert_folder(folder, &level_config.chunk, true) {
                Ok(stats) if stats.regions_converted > 0 => {
                    info!(
                        "Converted {} region(s) ({} chunk(s)) in {} to {} format",
                        stats.regions_converted,
                        stats.chunks_converted,
                        folder.display(),
                        target_format.name()
                    );
                }
                Ok(_) => {}
                Err(err) => {
                    error!(
                        "Failed converting region files in {} to {} format: {err}",
                        folder.display(),
                        target_format.name()
                    );
                }
            }
        }

        let chunk_saver = Arc::new(ChunkSaver::from_config(&level_config.chunk));
        let entity_saver = Arc::new(EntitySaver::from_config(&level_config.chunk));

        let (send_saves, receive_saves) = mpsc::unbounded_channel();
        let level_channel = Arc::new(LevelChannel::new());
        let thread_tracker = Mutex::new(Vec::new());
        let listener = Arc::new(ChunkListener::new());
        let rt_handle = OnceLock::new();
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let _ = rt_handle.set(handle);
        }

        let level_ref = Arc::new(Self {
            seed,
            world_portal: ArcCell::new(Arc::new(None)),
            world_gen: ArcCell::new(world_gen),
            level_folder,
            lighting_config: level_config.lighting,
            light_engine: DynamicLightEngine::new(dim_min_y, dim_min_y + dim_height),
            chunk_saver,
            checkpoint_fence,
            region_waiters: RegionWaiters::default(),
            entity_saver,
            schedule_tick_counts: AtomicU64::new(0),
            loaded_chunks: Arc::default(),
            loaded_chunk_changes: Arc::new(SegQueue::new()),
            loaded_entity_chunks: Arc::default(),
            entity_chunk_handoff: Mutex::default(),
            chunks_with_scheduled_ticks: Arc::default(),
            chunk_loading: Mutex::new(ChunkLoading::new(level_channel.clone())),
            chunk_watchers: Arc::default(),
            tasks: TaskTracker::new(),
            rt_handle,
            chunk_system_tasks: TaskTracker::new(),
            cancel_token: CancellationToken::new(),
            shut_down_chunk_system: AtomicBool::new(false),
            should_save: AtomicBool::new(false),
            manual_saves: send_saves,
            should_unload: AtomicBool::new(false),
            save_enabled: AtomicBool::new(true),
            autosave_ticks: level_config.autosave_ticks,
            level_channel: level_channel.clone(),
            thread_tracker,
            chunk_listener: listener.clone(),
        });

        GenerationSchedule::create(
            4,
            level_ref.clone(),
            level_channel,
            listener,
            receive_saves,
            level_ref
                .thread_tracker
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .as_mut(),
        );

        level_ref
    }

    pub fn set_world_gen(&self, generator: Arc<WorldGenerator>) {
        self.world_gen.store(generator);
    }

    #[must_use]
    pub fn world_gen(&self) -> Arc<WorldGenerator> {
        self.world_gen.load_full()
    }

    pub fn spawn_entity_generation(self: &Arc<Self>, pos: Vector2<i32>) {
        self.finish_entity_chunk_load(pos, Self::empty_entity_chunk(pos));
    }

    fn empty_entity_chunk(pos: Vector2<i32>) -> SyncEntityChunk {
        Arc::new(ChunkEntityData {
            x: pos.x,
            z: pos.y,
            data: Mutex::new(Vec::new()),
            live: AtomicBool::new(false),
            dirty: AtomicBool::new(false),
        })
    }

    fn finish_entity_chunk_load(&self, pos: Vector2<i32>, chunk: SyncEntityChunk) {
        let mut pending = self
            .entity_chunk_handoff
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let current = self
            .loaded_entity_chunks
            .entry(pos)
            .or_insert(chunk)
            .clone();
        if let Some(waiters) = pending.remove(&pos) {
            for waiter in waiters {
                let _ = waiter.send(current.clone());
            }
        }
    }

    /// Spawns a task associated with this world. All tasks spawned with this method are awaited
    /// when the client. This means tasks should complete in a reasonable (no looping) amount of time.
    pub fn spawn_task<F>(&self, task: F) -> Option<JoinHandle<F::Output>>
    where
        F: Future + Send + 'static,
        F::Output: Send + 'static,
    {
        if let Some(handle) = self.rt_handle.get() {
            Some(self.tasks.spawn_on(task, handle))
        } else if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let _ = self.rt_handle.set(handle.clone());
            Some(self.tasks.spawn_on(task, &handle))
        } else {
            None
        }
    }

    pub async fn shutdown(&self) {
        self.shutdown_with_clock(None).await;
    }

    pub async fn shutdown_with_clock(
        &self,
        clock: Option<crate::world_info::clock::WorldClockSnapshot>,
    ) {
        let world_id = self.level_folder.root_folder.display();
        info!("Saving level ({})...", world_id);
        self.cancel_token.cancel();
        self.shut_down_chunk_system.store(true, Ordering::Relaxed);
        self.level_channel.notify();

        self.tasks.close();
        self.chunk_system_tasks.close();

        let handles = {
            let mut lock = self
                .thread_tracker
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            lock.drain(..).collect::<Vec<_>>()
        };

        let handle_count = handles.len();
        info!("Joining {} threads for {}...", handle_count, world_id);
        let (tx, rx) = tokio::sync::oneshot::channel();
        let _ = std::thread::Builder::new()
            .name("Thread-Joiner".into())
            .spawn(move || {
                let mut failed_count = 0;
                for handle in handles {
                    if handle.join().is_err() {
                        failed_count += 1;
                    }
                }
                let _ = tx.send(failed_count);
            });

        match timeout(Duration::from_secs(3), rx).await {
            Ok(Ok(failed_count)) => {
                if failed_count > 0 {
                    warn!(
                        "{} threads failed to join properly for {}.",
                        failed_count, world_id
                    );
                }
            }
            Ok(Err(_)) => {
                warn!("Thread join task panicked for {}.", world_id);
            }
            Err(_) => {
                warn!("Timed out waiting for threads to join for {}.", world_id);
            }
        }

        self.tasks.wait().await;
        self.chunk_system_tasks.wait().await;

        // save all chunks currently in memory
        let chunks_to_write = self
            .loaded_entity_chunks
            .filter_map(|pos, chunk| Some((*pos, chunk.clone())));
        self.loaded_entity_chunks.clear();

        self.write_entity_chunks(chunks_to_write).await;

        info!("Flushing chunk data to disk for {}...", world_id);
        if let Some(_access) = self.checkpoint_access().await {
            if let Err(err) = self.chunk_saver.flush_all().await {
                error!("Failed to flush chunk data for {world_id}: {err}");
            }
            info!("Flushing entity data to disk for {}...", world_id);
            if let Err(err) = self.entity_saver.flush_all().await {
                error!("Failed to flush entity data for {world_id}: {err}");
            }
        }

        // The scheduler and its writer have stopped, so an older pending save
        // cannot overwrite the last clock captured on the world owner.
        if let Some(clock) = clock
            && let Err(err) = self.persist_clock(clock).await
        {
            error!("{err}");
        }
    }

    pub(crate) async fn region_write_access(&self) -> Option<RegionWriteAccess<'_>> {
        self.checkpoint_fence
            .region_write(&self.cancel_token, &self.region_waiters)
            .await
    }

    async fn checkpoint_access(&self) -> Option<tokio::sync::OwnedRwLockReadGuard<()>> {
        self.checkpoint_fence.read(&self.cancel_token).await
    }

    pub(crate) async fn checkpoint_terrain_read(
        &self,
    ) -> Option<tokio::sync::OwnedRwLockReadGuard<()>> {
        self.checkpoint_fence.read_terrain(&self.cancel_token).await
    }

    /// Queues a save behind the scheduler's previous terrain writes and waits for the writer.
    pub async fn save_regions(
        &self,
        checkpoint_chunks: FxHashSet<Vector2<i32>>,
    ) -> Result<(), String> {
        self.queue_region_save(checkpoint_chunks, None).await
    }

    /// Queues a terrain save and its clock in the same writer order. Enqueue
    /// while the caller holds the clock, then await the receipt without it.
    pub fn queue_region_save(
        &self,
        checkpoint_chunks: FxHashSet<Vector2<i32>>,
        clock: Option<crate::world_info::clock::WorldClockSnapshot>,
    ) -> impl Future<Output = Result<(), String>> + use<'_> {
        let (send, receive) = oneshot::channel();
        let queued = self
            .manual_saves
            .send(SaveRequest {
                completion: Some(send),
                checkpoint_chunks,
                clock,
            })
            .map_err(|_| "Region scheduler stopped".to_string());
        self.should_save.store(true, Ordering::Release);
        self.level_channel.notify();

        async move {
            queued?;
            let _waiting = self.region_waiters.register();
            select! {
                biased;
                received = receive => received.map_err(|_| "Region writer stopped".to_string())?,
                () = self.checkpoint_fence.pending() => Err("A world checkpoint is awaiting recovery".to_string()),
                () = self.cancel_token.cancelled() => Err("Level is shutting down".to_string()),
            }
        }
    }

    pub fn queue_autosave(&self, clock: crate::world_info::clock::WorldClockSnapshot) {
        // Coalesce while the scheduler is busy, just as the periodic terrain save does.
        if !self.should_save.swap(true, Ordering::AcqRel) {
            let _ = self.manual_saves.send(SaveRequest {
                completion: None,
                checkpoint_chunks: FxHashSet::default(),
                clock: Some(clock),
            });
            // The scheduler may have taken the flag before the request arrived.
            self.should_save.store(true, Ordering::Release);
            self.level_channel.notify();
        }
    }

    pub(crate) async fn persist_clock(
        &self,
        clock: crate::world_info::clock::WorldClockSnapshot,
    ) -> Result<(), String> {
        let folder = self.level_folder.clone();
        crate::chunk::io::run_blocking(move || clock.write(&folder.dim_folder))
            .await
            .map_err(|err| format!("World clock writer stopped: {err}"))?
            .map_err(|err| format!("Failed to save world clock: {err}"))
    }

    pub(crate) async fn flush_regions(&self) -> Result<(), String> {
        let save_entities = {
            let _handoff = self
                .entity_chunk_handoff
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let entities = self
                .loaded_entity_chunks
                .filter_map(|pos, chunk| chunk.is_dirty().then(|| (*pos, chunk.clone())));
            self.entity_saver.queue_saves(&self.level_folder, entities)
        };
        let entity_save = save_entities.await;
        let (terrain_flush, entity_flush) =
            tokio::join!(self.chunk_saver.flush_all(), self.entity_saver.flush_all());
        entity_save
            .map_err(|err| format!("Failed to save entities: {err}"))
            .and(terrain_flush.map_err(|err| format!("Failed to flush terrain: {err}")))
            .and(entity_flush.map_err(|err| format!("Failed to flush entities: {err}")))
    }

    /// Writes region files whose saved chunks have waited long enough.
    pub async fn flush_due_regions(&self) {
        self.chunk_saver.flush_due().await;
        self.entity_saver.flush_due().await;
    }

    pub fn loaded_chunk_count(&self) -> usize {
        self.loaded_chunks.len()
    }

    pub fn list_cached(&self) {
        for pos in self.loaded_chunks.keys() {
            debug!("In map: {pos:?}");
        }
    }

    /// Registers a player's newly watched chunks and returns the positions whose first
    /// watcher needs to request entity data.
    pub fn mark_chunks_as_newly_watched(&self, chunks: &[Vector2<i32>]) -> Vec<Vector2<i32>> {
        let mut first = Vec::new();
        for &pos in chunks {
            match self.chunk_watchers.entry(pos) {
                Entry::Occupied(mut entry) => {
                    *entry.get_mut() = entry.get().saturating_add(1);
                }
                Entry::Vacant(entry) => {
                    entry.insert(1);
                    first.push(pos);
                }
            }
        }
        first
    }

    /// Marks chunks no longer "watched" by a unique player. When no players are watching a chunk,
    /// it is removed from memory. Should only be called on chunks the player was watching before
    pub fn mark_chunks_as_not_watched(
        &self,
        chunks: impl IntoIterator<Item = impl std::borrow::Borrow<Vector2<i32>>>,
    ) -> Vec<Vector2<i32>> {
        let mut chunks_to_clean = Vec::new();

        for chunk in chunks {
            let chunk = chunk.borrow();
            if let Entry::Occupied(mut entry) = self.chunk_watchers.entry(*chunk) {
                *entry.get_mut() = entry.get().saturating_sub(1);
                if *entry.get() == 0 {
                    entry.remove();
                    chunks_to_clean.push(*chunk);
                }
            }
        }

        chunks_to_clean
    }

    /// Returns whether the chunk should be removed from memory
    #[inline]
    pub fn mark_chunk_as_not_watched(&self, chunk: Vector2<i32>) -> bool {
        !self.mark_chunks_as_not_watched([chunk]).is_empty()
    }

    /// Keeps entity chunk activation and retirement behind checkpoint replay.
    pub fn try_entity_storage_access(&self) -> Option<tokio::sync::OwnedRwLockReadGuard<()>> {
        self.checkpoint_fence.try_read()
    }

    pub fn clean_entity_chunks(
        self: &Arc<Self>,
        chunks: impl IntoIterator<Item = impl std::borrow::Borrow<Vector2<i32>>>,
    ) {
        if let Some(access) = self.try_entity_storage_access() {
            self.clean_entity_chunks_with_retirement(chunks, access);
        }
    }

    pub fn clean_entity_chunks_with_retirement(
        self: &Arc<Self>,
        chunks: impl IntoIterator<Item = impl std::borrow::Borrow<Vector2<i32>>>,
        access: tokio::sync::OwnedRwLockReadGuard<()>,
    ) {
        // Keep the removal and disk-queue handoff together for a concurrent manual save.
        let _handoff = self
            .entity_chunk_handoff
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let chunks_to_process: Vec<_> = chunks
            .into_iter()
            .filter_map(|pos_borrow| {
                let pos = pos_borrow.borrow();
                // Use the same map order as clean_memory. Watchers cannot
                // attach until the cached entry has been removed.
                let Entry::Occupied(chunk) = self.loaded_entity_chunks.entry(*pos) else {
                    return None;
                };
                let Entry::Vacant(_watch_slot) = self.chunk_watchers.entry(*pos) else {
                    return None;
                };
                Some(chunk.remove())
            })
            .collect();

        if chunks_to_process.is_empty() {
            return;
        }

        let save = self
            .entity_saver
            .queue_saves(&self.level_folder, chunks_to_process);
        self.spawn_task(async move {
            let _access = access;
            if let Err(err) = save.await {
                error!("Failed writing entity chunks to disk: {err}");
            }
        });
    }

    pub fn get_tick_data(
        &self,
        active_chunks: &FxHashSet<Vector2<i32>>,
        random_tick_speed: i64,
    ) -> TickData {
        self.get_tick_data_with_regions(active_chunks, random_tick_speed, |chunks| {
            vec![ScheduledTickGroup {
                chunks,
                step: ScheduledTickStep::Advance(None),
            }]
        })
    }

    /// Collects due ticks using the world's current ownership of scheduled chunks.
    /// The partition must return each supplied position once.
    pub fn get_tick_data_with_regions(
        &self,
        active_chunks: &FxHashSet<Vector2<i32>>,
        random_tick_speed: i64,
        partition: impl FnOnce(Vec<Vector2<i32>>) -> Vec<ScheduledTickGroup>,
    ) -> TickData {
        let mut ticks = TickData {
            random_ticks: self.random_tick_samples(active_chunks, random_tick_speed),
            ..TickData::default()
        };

        // Copy the index because stepping its chunks changes it.
        let scheduled = self.chunks_with_scheduled_ticks.keys();
        self.step_scheduled_chunk_groups(partition(scheduled), &mut ticks);

        // World callbacks can reach across regions and still use the global priority order.
        ticks.block_ticks.sort_unstable();
        ticks.fluid_ticks.sort_unstable();
        ticks
    }

    fn random_tick_samples(
        &self,
        active: &FxHashSet<Vector2<i32>>,
        speed: i64,
    ) -> Vec<RandomTickSample> {
        const BATCH: usize = 256;
        if speed <= 0 || active.is_empty() {
            return Vec::new();
        }
        if active.len() < 2 * BATCH || rayon::current_num_threads() == 1 {
            return self.sample_chunks(active.iter(), speed);
        }

        // The loaded-chunk guards stay in their worker. Join in iteration
        // order before any block callbacks or scheduled ticks can run.
        let positions: Vec<_> = active.iter().copied().collect();
        let batches: Vec<_> = positions
            .par_chunks(BATCH)
            .map(|batch| self.sample_chunks(batch.iter(), speed))
            .collect();
        batches.into_iter().flatten().collect()
    }

    fn sample_chunks<'a>(
        &self,
        positions: impl Iterator<Item = &'a Vector2<i32>>,
        speed: i64,
    ) -> Vec<RandomTickSample> {
        let mut rng = rand::rng();
        let mut samples = Vec::with_capacity(positions.size_hint().0);
        for pos in positions {
            let Some(chunk) = self.loaded_chunks.get(pos) else {
                continue;
            };
            let mut mask = chunk.section.randomly_ticking_mask.load(Ordering::Relaxed);
            if mask == 0 {
                continue;
            }
            let palettes = &chunk.section.block_sections;
            if let Some(layers) = palettes.single_tick_section(mask) {
                Self::sample_section(
                    &mut samples,
                    &chunk,
                    mask.trailing_zeros() as usize,
                    speed,
                    &mut rng,
                    |_, y, _| layers.at(y),
                );
                continue;
            }
            let sections = palettes
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            while mask != 0 {
                let i = mask.trailing_zeros() as usize;
                mask &= mask - 1;
                let Some(section) = sections.get(i) else {
                    continue;
                };
                Self::sample_section(&mut samples, &chunk, i, speed, &mut rng, |x, y, z| {
                    let state = section.get(x, y, z);
                    (has_random_ticks(state), has_random_ticking_fluid(state))
                });
            }
        }
        samples
    }

    fn sample_section(
        samples: &mut Vec<RandomTickSample>,
        chunk: &ChunkData,
        index: usize,
        speed: i64,
        rng: &mut impl Rng,
        ticks_at: impl Fn(usize, usize, usize) -> (bool, bool),
    ) {
        let base_y = chunk.section.min_y + (index as i32 * 16);
        for _ in 0..speed {
            let r = rng.next_u32();
            let x = (r & 15) as usize;
            let y = ((r >> 4) & 15) as usize;
            let z = ((r >> 8) & 15) as usize;
            let (tick_block, tick_fluid) = ticks_at(x, y, z);
            if tick_block || tick_fluid {
                samples.push(RandomTickSample {
                    position: BlockPos::new(
                        chunk.x * 16 + x as i32,
                        base_y + y as i32,
                        chunk.z * 16 + z as i32,
                    ),
                    tick_block,
                    tick_fluid,
                });
            }
        }
    }

    fn step_scheduled_chunk_groups(
        &self,
        mut groups: Vec<ScheduledTickGroup>,
        ticks: &mut TickData,
    ) {
        if groups.len() < 2 {
            if let Some(group) = groups.pop() {
                self.step_scheduled_chunks(group, ticks);
            }
        } else {
            let partials: Vec<_> = groups
                .into_par_iter()
                .map(|group| {
                    let mut data = TickData::default();
                    self.step_scheduled_chunks(group, &mut data);
                    data
                })
                .collect();
            for mut partial in partials {
                ticks.block_ticks.append(&mut partial.block_ticks);
                ticks.fluid_ticks.append(&mut partial.fluid_ticks);
            }
        }
    }

    fn step_scheduled_chunks(&self, group: ScheduledTickGroup, ticks: &mut TickData) {
        for pos in group.chunks {
            // Drain block and fluid work on the same side of a region timer step.
            if let Some(chunk) = self.loaded_chunks.get_mut(&pos) {
                let (mut blocks, mut fluids) = match group.step {
                    ScheduledTickStep::Advance(region_tick) => (
                        chunk.block_ticks.step_tick_at(region_tick),
                        chunk.fluid_ticks.step_tick_at(region_tick),
                    ),
                    ScheduledTickStep::Ready => (
                        chunk.block_ticks.take_ready(),
                        chunk.fluid_ticks.take_ready(),
                    ),
                };
                let pending = chunk.block_ticks.has_ticks() || chunk.fluid_ticks.has_ticks();
                if !blocks.is_empty()
                    || !fluids.is_empty()
                    || pending && matches!(group.step, ScheduledTickStep::Advance(_))
                {
                    chunk.mark_dirty(true);
                }
                ticks.block_ticks.append(&mut blocks);
                ticks.fluid_ticks.append(&mut fluids);

                if pending {
                    continue;
                }
            }
            self.chunks_with_scheduled_ticks.remove(&pos);
            // A new tick or replacement chunk may have been registered as we removed it.
            self.track_scheduled_chunk(&pos);
        }
    }

    /// Restores pending work when a loaded chunk becomes active.
    pub fn track_scheduled_chunk(&self, pos: &Vector2<i32>) {
        if let Some(chunk) = self.loaded_chunks.get(pos)
            && (chunk.block_ticks.has_ticks() || chunk.fluid_ticks.has_ticks())
        {
            self.chunks_with_scheduled_ticks.insert(*pos, ());
        }
    }

    pub fn clean_entity_chunk(self: &Arc<Self>, chunk: &Vector2<i32>) {
        self.clean_entity_chunks([*chunk]);
    }

    pub fn is_chunk_watched(&self, chunk: &Vector2<i32>) -> bool {
        self.chunk_watchers.contains_key(chunk)
    }

    pub fn clean_memory(self: &Arc<Self>) -> Vec<Vector2<i32>> {
        self.chunk_watchers.retain(|_, watcher| *watcher != 0);

        let entity_chunks_to_remove = self
            .loaded_entity_chunks
            .filter_map(|pos, _| (!self.chunk_watchers.contains_key(pos)).then_some(*pos));

        // We do not clean them here because we want the caller to save any active entities in them first.

        // if the difference is too big, we can shrink the loaded chunks
        // (1024 chunks is the equivalent to a 32x32 chunks area)
        if self.chunk_watchers.capacity() - self.chunk_watchers.len() >= 4096 {
            self.chunk_watchers.shrink_to_fit();
        }

        if self.loaded_chunks.capacity() - self.loaded_chunks.len() >= 4096 {
            self.loaded_chunks.shrink_to_fit();
        }

        if self.loaded_entity_chunks.capacity() - self.loaded_entity_chunks.len() >= 4096 {
            self.loaded_entity_chunks.shrink_to_fit();
        }
        entity_chunks_to_remove
    }

    /// An early column can otherwise be evicted while a later one is generating.
    /// Register the whole set under the eviction lock before the first await.
    pub async fn load_columns(
        self: &Arc<Self>,
        positions: Vec<Vector2<i32>>,
    ) -> std::io::Result<LoadedColumns> {
        let columns = LoadedColumns {
            level: self.clone(),
            positions,
        };
        {
            let mut loading = self
                .chunk_loading
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            for &pos in &columns.positions {
                *loading.terrain_readers.entry(pos).or_default() += 1;
            }
        }
        futures::stream::iter(0..columns.positions.len())
            .map(|i| self.get_or_fetch_chunk(columns.positions[i], |_| ()))
            .buffer_unordered(8)
            .try_collect::<()>()
            .await?;
        Ok(columns)
    }

    /// A failed read must not turn into an empty public column. A later
    /// request can retry after the original terrain becomes readable.
    pub async fn get_or_fetch_chunk<R, F: Fn(&SyncChunk) -> R>(
        self: &Arc<Self>,
        pos: Vector2<i32>,
        f: F,
    ) -> std::io::Result<R> {
        if let Some(res) = self.read_chunk_sync(&pos, &f) {
            return Ok(res);
        }
        // Subscribe before asking the scheduler to start a read. Unlike a
        // successful load, a failure has no published entry for the recheck.
        let recv = self.chunk_listener.add_single_chunk_listener(pos);
        let _ticket = ForceChunkTicket::new(self, pos);
        if let Some(res) = self.read_chunk_sync(&pos, &f) {
            drop(recv);
            return Ok(res);
        }
        // A pending write of this column can be ahead of its read.
        let _waiting = self.region_waiters.register();
        let chunk = select! {
            () = self.cancel_token.cancelled() => {
                return Err(std::io::ErrorKind::Interrupted.into());
            }
            result = recv => result.map_err(|_| {
                std::io::Error::other(format!("Cannot load terrain at {pos:?}"))
            })?,
        };
        // The scheduler installs the chunk before notifying its listeners.
        let current = self.read_chunk_sync(&pos, Arc::clone).unwrap_or(chunk);
        Ok(f(&current))
    }

    /// Returns whether the chunk at `pos` is currently loaded in memory or exists on disk.
    pub async fn is_chunk_generated(&self, pos: Vector2<i32>) -> bool {
        if self.is_chunk_loaded(&pos) {
            return true;
        }
        self.chunk_saver
            .is_chunk_generated(&self.level_folder, pos)
            .await
    }

    /// Deletes an unloaded chunk (and its entity chunk) from disk storage.
    /// Returns `false` if the chunk is currently loaded or did not exist on disk.
    pub async fn delete_chunk(&self, pos: Vector2<i32>) -> bool {
        let access = select! {
            () = self.checkpoint_fence.pending() => None,
            access = self.checkpoint_access() => access,
        };
        let Some(_access) = access else {
            return false;
        };
        if self.is_chunk_loaded(&pos) {
            return false;
        }
        let chunk_deleted = self.chunk_saver.delete_chunk(&self.level_folder, pos).await;
        let entity_deleted = self
            .entity_saver
            .delete_chunk(&self.level_folder, pos)
            .await;
        chunk_deleted || entity_deleted
    }

    pub fn loaded_chunk_changes(&self) -> impl Iterator<Item = LoadedChunkChange> + '_ {
        std::iter::from_fn(|| self.loaded_chunk_changes.pop())
    }

    /// Shares one disk request per position across entity chunk readers. The same
    /// handoff lock orders cache lookup with retiring a chunk into the save queue.
    fn request_entity_chunks(
        self: &Arc<Self>,
        chunks: impl IntoIterator<Item = Vector2<i32>>,
    ) -> Vec<Result<SyncEntityChunk, oneshot::Receiver<SyncEntityChunk>>> {
        let mut to_fetch = Vec::new();
        let requested = {
            let mut pending = self
                .entity_chunk_handoff
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            chunks
                .into_iter()
                .map(|pos| {
                    if let Some(chunk) = self.get_entity_chunk_sync(&pos) {
                        return Ok(chunk);
                    }
                    let (sender, receiver) = oneshot::channel();
                    if !self.cancel_token.is_cancelled() {
                        match pending.entry(pos) {
                            HashEntry::Occupied(mut pending) => pending.get_mut().push(sender),
                            HashEntry::Vacant(pending) => {
                                pending.insert(vec![sender]);
                                to_fetch.push(pos);
                            }
                        }
                    }
                    Err(receiver)
                })
                .collect()
        };
        if !to_fetch.is_empty() {
            let level = self.clone();
            let abandoned = to_fetch.clone();
            if self
                .spawn_task(async move { level.fetch_entity_chunks(to_fetch).await })
                .is_none()
            {
                self.cancel_entity_chunk_loads(abandoned);
            }
        }
        requested
    }

    async fn fetch_entity_chunks(&self, positions: Vec<Vector2<i32>>) {
        let mut unfinished: FxHashSet<_> = positions.iter().copied().collect();
        let fetch = async {
            let Some(_access) = self.checkpoint_terrain_read().await else {
                return;
            };
            let (tx, mut rx) = mpsc::channel(positions.len());
            self.entity_saver
                .fetch_chunks(&self.level_folder, &positions, tx)
                .await;
            while let Some(record) = rx.recv().await {
                let (pos, chunk) = match record {
                    LoadedData::Loaded(chunk) => (Vector2::new(chunk.x, chunk.z), chunk),
                    LoadedData::Missing(pos) => (pos, Self::empty_entity_chunk(pos)),
                    LoadedData::Error((pos, error)) => {
                        // Leave the request unfinished. Dropping the senders below
                        // fails all of its readers without publishing an empty cache.
                        error!("Cannot load saved entities at {pos:?}: {error}");
                        continue;
                    }
                };
                if unfinished.remove(&pos) {
                    self.finish_entity_chunk_load(pos, chunk);
                }
            }
        };
        select! {
            () = self.cancel_token.cancelled() => {},
            () = fetch => {},
        }
        self.cancel_entity_chunk_loads(unfinished);
    }

    fn cancel_entity_chunk_loads(&self, positions: impl IntoIterator<Item = Vector2<i32>>) {
        let mut positions = positions.into_iter().peekable();
        if positions.peek().is_none() {
            return;
        }
        let mut pending = self
            .entity_chunk_handoff
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for pos in positions {
            pending.remove(&pos);
        }
    }

    pub fn receive_entity_chunks(
        self: &Arc<Self>,
        chunks: Vec<Vector2<i32>>,
    ) -> Receiver<(Weak<ChunkEntityData>, bool)> {
        let (sender, receiver) = mpsc::channel(64);
        let level = self.clone();
        self.spawn_task(async move {
            let fetch = async {
                let mut loading = FuturesUnordered::new();
                for request in level.request_entity_chunks(chunks) {
                    match request {
                        Ok(chunk) => {
                            if sender.send((Arc::downgrade(&chunk), false)).await.is_err() {
                                return;
                            }
                        }
                        Err(receive) => loading.push(receive),
                    }
                }
                while let Some(result) = loading.next().await {
                    if let Ok(chunk) = result
                        && sender.send((Arc::downgrade(&chunk), true)).await.is_err()
                    {
                        return;
                    }
                }
            };

            select! {
                () = level.cancel_token.cancelled() => {},
                () = fetch => {},
            }
        });
        receiver
    }

    /// Look up saved actors without populating the cache with empty columns.
    pub async fn get_existing_entity_chunk(
        self: &Arc<Self>,
        pos: Vector2<i32>,
    ) -> std::io::Result<Option<SyncEntityChunk>> {
        // A retiring column leaves the cache before its first save enters
        // the region queue. Observe those transitions under the same gate.
        let cached = self
            .entity_chunk_handoff
            .try_lock()
            .ok()
            .map(|_handoff| self.get_entity_chunk_sync(&pos));
        let cached = if let Some(cached) = cached {
            cached
        } else {
            let level = self.clone();
            crate::chunk::io::run_blocking(move || {
                let _handoff = level
                    .entity_chunk_handoff
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                level.get_entity_chunk_sync(&pos)
            })
            .await?
        };
        if let Some(chunk) = cached {
            return Ok(Some(chunk));
        }
        if self
            .entity_saver
            .probe_chunk(&self.level_folder, pos)
            .await?
        {
            return self.get_entity_chunk(pos).await.map(Some);
        }
        Ok(None)
    }

    pub async fn get_entity_chunk(
        self: &Arc<Self>,
        pos: Vector2<i32>,
    ) -> std::io::Result<SyncEntityChunk> {
        let loaded = match self.request_entity_chunks([pos]).pop() {
            Some(Ok(chunk)) => Some(chunk),
            Some(Err(receive)) => receive.await.ok(),
            None => None,
        };
        loaded.ok_or_else(|| std::io::Error::other(format!("Cannot load entities at {pos:?}")))
    }

    pub fn get_block_state(&self, position: &BlockPos) -> BlockStateId {
        let (chunk_coordinate, relative) = position.chunk_and_chunk_relative_position();
        let id = self
            .read_chunk_sync(&chunk_coordinate, |chunk| {
                chunk.section.get_block_absolute_y(
                    relative.x as usize,
                    relative.y,
                    relative.z as usize,
                )
            })
            .flatten();

        id.unwrap_or(Block::VOID_AIR.default_state.id)
    }

    pub fn set_block_state(
        &self,
        position: &BlockPos,
        block_state_id: BlockStateId,
    ) -> BlockStateId {
        let (chunk_coordinate, relative) = position.chunk_and_chunk_relative_position();
        self.read_chunk_sync(&chunk_coordinate, |chunk| {
            let replaced_block_state_id = chunk.set_block_absolute_y(
                relative.x as usize,
                relative.y,
                relative.z as usize,
                block_state_id,
            );
            if replaced_block_state_id != block_state_id {
                chunk.mark_dirty(true);
            }
            replaced_block_state_id
        })
        .unwrap_or(Block::VOID_AIR.default_state.id)
    }

    pub async fn write_chunks(&self, chunks_to_write: Vec<(Vector2<i32>, SyncChunk)>) {
        if chunks_to_write.is_empty() {
            return;
        }
        let Some(_access) = self.checkpoint_access().await else {
            return;
        };

        let chunk_saver = self.chunk_saver.clone();
        let level_folder = self.level_folder.clone();

        trace!("Sending chunks to ChunkIO {:}", chunks_to_write.len());
        if let Err(error) = chunk_saver
            .save_chunks(&level_folder, chunks_to_write)
            .await
        {
            error!("Failed writing Chunk to disk {error}");
        }
    }

    pub async fn write_entity_chunks(&self, chunks_to_write: Vec<(Vector2<i32>, SyncEntityChunk)>) {
        if chunks_to_write.is_empty() {
            return;
        }
        let Some(_access) = self.checkpoint_access().await else {
            return;
        };

        let chunk_saver = self.entity_saver.clone();
        let level_folder = self.level_folder.clone();

        trace!("Sending chunks to ChunkIO {:}", chunks_to_write.len());
        if let Err(error) = chunk_saver
            .save_chunks(&level_folder, chunks_to_write)
            .await
        {
            error!("Failed writing Chunk to disk {error}");
        }
    }

    pub fn is_chunk_loaded(&self, coordinates: &Vector2<i32>) -> bool {
        self.loaded_chunks.contains_key(coordinates)
    }

    pub(crate) fn try_unpublish_unused_chunk(&self, pos: Vector2<i32>) -> bool {
        // A ticket can arrive while this chunk is already in an eviction batch.
        // Check the current request and remove the public entry under the same lock.
        let loading = match self.chunk_loading.try_lock() {
            Ok(loading) => loading,
            Err(TryLockError::Poisoned(error)) => error.into_inner(),
            Err(TryLockError::WouldBlock) => return false,
        };
        if loading.pos_level.contains_key(&pos) || loading.terrain_readers.contains_key(&pos) {
            return false;
        }
        let Some(chunk) = self.loaded_chunks.try_entry(pos) else {
            return false;
        };
        if let Entry::Occupied(chunk) = chunk {
            chunk.remove();
            self.loaded_chunk_changes
                .push(LoadedChunkChange::Unloaded(pos));
        }
        true
    }

    pub fn read_chunk_sync<R, F: FnOnce(&SyncChunk) -> R>(
        &self,
        coordinates: &Vector2<i32>,
        f: F,
    ) -> Option<R> {
        self.loaded_chunks.get(coordinates).map(|x| f(x.value()))
    }

    /// Pins a loaded chunk and the palette revisions used to encode its terrain.
    /// The callback must not wait for work that can use the chunk or its palettes.
    pub fn try_with_current_terrain<R>(
        &self,
        expected: &SyncChunk,
        revision: (u64, u64),
        apply: impl FnOnce() -> R,
    ) -> Option<R> {
        let pos = Vector2::new(expected.x, expected.z);
        let TryResult::Present(chunk) = self.loaded_chunks.try_get(&pos) else {
            return None;
        };
        if !Arc::ptr_eq(chunk.value(), expected) {
            return None;
        }
        let sections = &chunk.section;
        let _blocks = sections.block_sections.try_read()?;
        let _biomes = sections.biome_sections.try_read()?;
        (sections.terrain_revision() == revision).then(apply)
    }

    /// Reads a block without waiting for a loaded chunk or palette lock.
    pub fn try_read_block_state(&self, position: BlockPos) -> Option<BlockStateId> {
        self.try_with_block_state(position, |_, state| state)
    }

    /// Pins the loaded chunk and its block palette while using the state. The callback
    /// must not acquire either lock again or wait for work using them.
    pub fn try_with_block_state<R>(
        &self,
        position: BlockPos,
        read: impl FnOnce(&ChunkData, BlockStateId) -> R,
    ) -> Option<R> {
        let (pos, relative) = position.chunk_and_chunk_relative_position();
        let TryResult::Present(chunk) = self.loaded_chunks.try_get(&pos) else {
            return None;
        };
        let sections = &chunk.section;
        let palettes = sections.block_sections.try_read()?;
        let state = sections.read_block_from_palettes(&palettes, relative)?;
        Some(read(chunk.value(), state))
    }

    /// Runs a local update with an all-air path and its destination biome pinned.
    /// The callback must not acquire the chunk or either palette lock again.
    pub fn try_with_clear_chunk_path<R>(
        &self,
        min: BlockPos,
        max: BlockPos,
        destination: BlockPos,
        apply: impl FnOnce(&'static Biome) -> R,
    ) -> Option<R> {
        let chunk_pos = destination.chunk_position();
        if min.chunk_position() != chunk_pos || max.chunk_position() != chunk_pos {
            return None;
        }
        self.try_with_clear_regional_path(min, max, destination, |_| true, apply)
    }

    /// Pins an all-air sweep across at most four chunks and the destination biome.
    /// The region permit must cover every chunk accepted by `owns` until this returns.
    /// Neither callback can wait for work that uses the pinned chunks or palettes.
    pub fn try_with_clear_regional_path<R>(
        &self,
        min: BlockPos,
        max: BlockPos,
        destination: BlockPos,
        owns: impl Fn(Vector2<i32>) -> bool,
        apply: impl FnOnce(&'static Biome) -> R,
    ) -> Option<R> {
        self.try_with_regional_path(
            min,
            max,
            owns,
            |read| {
                for position in BlockPos::iterate(min, max) {
                    if !read(position)?.to_state().is_air() {
                        return None;
                    }
                }
                Some((destination, ()))
            },
            |(), biome| apply(biome),
        )
    }

    /// Pins loaded block palettes, prepares movement, and reads the actual destination biome.
    /// The region permit must cover every chunk accepted by `owns` until this returns.
    /// Callbacks must not wait for work that uses the pinned chunks or palettes.
    pub fn try_with_regional_path<T, R>(
        &self,
        min: BlockPos,
        max: BlockPos,
        owns: impl Fn(Vector2<i32>) -> bool,
        prepare: impl FnOnce(&dyn Fn(BlockPos) -> Option<BlockStateId>) -> Option<(BlockPos, T)>,
        apply: impl FnOnce(T, &'static Biome) -> R,
    ) -> Option<R> {
        let first = min.chunk_position();
        let last = max.chunk_position();
        if last.x - first.x > 1 || last.y - first.y > 1 {
            return None;
        }

        let positions =
            (first.x..=last.x).flat_map(|x| (first.y..=last.y).map(move |z| Vector2::new(x, z)));
        let mut chunks = [None, None, None, None];
        for (slot, pos) in chunks.iter_mut().zip(positions) {
            if !owns(pos) {
                return None;
            }
            let TryResult::Present(chunk) = self.loaded_chunks.try_get(&pos) else {
                return None;
            };
            *slot = Some(chunk);
        }

        let mut palettes = [None, None, None, None];
        for (slot, chunk) in palettes.iter_mut().zip(chunks.iter().flatten()) {
            let sections = &chunk.section;
            *slot = Some((*chunk.key(), sections, sections.block_sections.try_read()?));
        }
        let palette_for = |pos| palettes.iter().flatten().find(|(chunk, ..)| *chunk == pos);
        let read = |position: BlockPos| {
            let (pos, local) = position.chunk_and_chunk_relative_position();
            let (_, sections, blocks) = palette_for(pos)?;
            sections.read_block_from_palettes(blocks, local)
        };

        let (destination, prepared) = prepare(&read)?;
        let (chunk, local) = destination.chunk_and_chunk_relative_position();
        let (_, sections, _blocks) = palette_for(chunk)?;
        let biomes = sections.biome_sections.try_read()?;
        let id = sections.read_rough_biome_from_palettes(
            &biomes,
            local.x as usize,
            local.y,
            local.z as usize,
        );
        let biome = Biome::from_id(id.unwrap_or(0)).unwrap_or(&Biome::THE_VOID);
        palettes
            .iter()
            .flatten()
            .all(|(pos, ..)| owns(*pos))
            .then(|| apply(prepared, biome))
    }

    pub fn read_entity_chunk_sync<R, F: Fn(&SyncEntityChunk) -> R>(
        &self,
        coordinates: &Vector2<i32>,
        f: F,
    ) -> Option<R> {
        self.loaded_entity_chunks
            .get(coordinates)
            .map(|x| f(x.value()))
    }

    pub fn get_rough_biome(&self, position: &BlockPos) -> &'static Biome {
        let (chunk_coordinate, relative) = position.chunk_and_chunk_relative_position();
        let id = self.read_chunk_sync(&chunk_coordinate, |chunk| {
            chunk.section.get_rough_biome_absolute_y(
                relative.x as usize,
                relative.y,
                relative.z as usize,
            )
        });
        Biome::from_id(id.flatten().unwrap_or(0)).unwrap_or(&Biome::THE_VOID)
    }

    pub fn get_entity_chunk_sync(&self, pos: &Vector2<i32>) -> Option<SyncEntityChunk> {
        self.loaded_entity_chunks
            .get(pos)
            .map(|x| x.value().clone())
    }

    #[must_use]
    pub fn live_entity_chunk_positions(&self) -> Vec<Vector2<i32>> {
        self.loaded_entity_chunks
            .filter_map(|pos, chunk| chunk.live.load(Ordering::Relaxed).then_some(*pos))
    }

    /// Cached entity images that can differ from the region file.
    pub fn entity_chunks_for_checkpoint(&self) -> Vec<(Vector2<i32>, SyncEntityChunk)> {
        self.loaded_entity_chunks.filter_map(|pos, chunk| {
            let unsaved = chunk.live.load(Ordering::Relaxed) || chunk.is_dirty();
            unsaved.then(|| (*pos, chunk.clone()))
        })
    }

    /// Applies immutable entity images while the storage checkpoint owns the writer.
    pub async fn write_checkpoint_entities(
        &self,
        images: &[(Vector2<i32>, EntityChunkImage)],
    ) -> Result<(), String> {
        write_entities(&self.entity_saver, &self.level_folder, images).await?;
        for (pos, image) in images {
            if !image.removed_items.is_empty()
                && let Some(chunk) = self.get_entity_chunk_sync(pos)
            {
                let mut data = chunk
                    .data
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if chunk.live.load(Ordering::Relaxed) {
                    image.remove_saved_items(&mut data);
                } else {
                    image.apply_records(&mut data);
                }
            }
        }
        Ok(())
    }

    pub async fn get_or_fetch_entity_chunk<R, F: Fn(&SyncEntityChunk) -> R>(
        self: &Arc<Self>,
        pos: Vector2<i32>,
        f: F,
    ) -> std::io::Result<R> {
        if let Some(res) = self.read_entity_chunk_sync(&pos, &f) {
            return Ok(res);
        }
        let chunk = self.get_entity_chunk(pos).await?;
        Ok(f(&chunk))
    }

    pub fn try_get_entity_chunk(
        &self,
        coordinates: Vector2<i32>,
    ) -> Option<Ref<'_, Vector2<i32>, SyncEntityChunk>> {
        self.loaded_entity_chunks.try_get(&coordinates).present()
    }

    /// Pins the current entity chunk and a watcher without waiting for either map.
    /// The callback must not acquire these maps again.
    pub fn try_with_watched_entity_chunk<R>(
        &self,
        coordinates: Vector2<i32>,
        apply: impl FnOnce(&SyncEntityChunk) -> R,
    ) -> Option<R> {
        let watchers = self.chunk_watchers.try_get(&coordinates).present()?;
        if *watchers == 0 {
            return None;
        }
        let chunk = self.try_get_entity_chunk(coordinates)?;
        Some(apply(chunk.value()))
    }

    /// Commits against the same cached entity chunk while its watcher slot is vacant.
    /// The callback must not access either map or perform disk I/O.
    pub fn try_with_unwatched_entity_chunk(
        &self,
        coordinates: Vector2<i32>,
        expected: &SyncEntityChunk,
        apply: impl FnOnce(),
    ) -> bool {
        let Some(Entry::Vacant(_watch_slot)) = self.chunk_watchers.try_entry(coordinates) else {
            return false;
        };
        let Some(chunk) = self.try_get_entity_chunk(coordinates) else {
            return false;
        };
        if !Arc::ptr_eq(chunk.value(), expected) {
            return false;
        }
        apply();
        true
    }

    /// Reserves tick orders for `entities` entities; entity `i` starts at
    /// `first + i * ORDERS_PER_ENTITY`.
    pub fn reserve_entity_tick_orders(&self, entities: usize) -> u64 {
        self.schedule_tick_counts.fetch_add(
            entities as u64 * order::ORDERS_PER_ENTITY,
            Ordering::Relaxed,
        )
    }

    fn next_scheduled_tick_order(&self) -> u64 {
        order::next_entity_order()
            .unwrap_or_else(|| self.schedule_tick_counts.fetch_add(1, Ordering::Relaxed))
    }

    /// Conditionally writes one block within the caller's current region extent.
    /// `None` defers the edit, while `Some(false)` reports an unloaded or changed target.
    pub fn try_apply_regional_block_edit(
        &self,
        expected_chunk: &SyncChunk,
        position: BlockPos,
        expected: BlockStateId,
        replacement: BlockStateId,
        owns: impl Fn(Vector2<i32>) -> bool,
        validate: impl Fn(&dyn Fn(BlockPos) -> Option<BlockStateId>) -> bool,
    ) -> Option<bool> {
        self.try_apply_regional_edit(
            expected_chunk,
            position,
            (expected, replacement),
            owns,
            validate,
            RegionalBlockLighting::Preserve,
        )
    }

    /// Changes a block property and schedules its follow-up in the same saved snapshot.
    pub fn try_apply_regional_timed_block_property(
        &self,
        expected_chunk: &SyncChunk,
        tick: &ScheduledTick<&'static Block>,
        change: (BlockStateId, BlockStateId),
        owns: impl Fn(Vector2<i32>) -> bool,
        validate: impl Fn(&dyn Fn(BlockPos) -> Option<BlockStateId>) -> bool,
    ) -> Option<()> {
        let order = self.next_scheduled_tick_order();
        apply_regional_chunk_tick(
            &self.loaded_chunks,
            expected_chunk,
            owns,
            |chunk, read, can_commit| {
                chunk.try_apply_timed_block_property(
                    tick, order, change, read, can_commit, &validate,
                )
            },
        )?;
        self.chunks_with_scheduled_ticks
            .insert(tick.position.chunk_position(), ());
        Some(())
    }

    /// Conditionally writes two contiguous block states in the same owned column.
    pub fn try_apply_regional_vertical_block_pair(
        &self,
        expected_chunk: &SyncChunk,
        lower: BlockPos,
        changes: [(BlockStateId, BlockStateId); 2],
        owns: impl Fn(Vector2<i32>) -> bool,
        validate: impl Fn(&dyn Fn(BlockPos) -> Option<BlockStateId>) -> bool,
    ) -> Option<bool> {
        apply_regional_chunk_tick(
            &self.loaded_chunks,
            expected_chunk,
            owns,
            |chunk, read, commit| {
                chunk.try_apply_vertical_block_pair(lower, changes, read, commit, &validate)
            },
        )
    }

    /// Places a full block into air. An opaque placement may darken its source
    /// cell when the stored light shows that propagation can stay local.
    pub fn try_place_regional_full_block(
        &self,
        expected_chunk: &SyncChunk,
        position: BlockPos,
        replacement: BlockStateId,
        owns: impl Fn(Vector2<i32>) -> bool,
        validate: impl Fn(&dyn Fn(BlockPos) -> Option<BlockStateId>) -> bool,
    ) -> Option<bool> {
        self.try_edit_regional_air(
            expected_chunk,
            position,
            (BlockStateId::AIR, replacement),
            owns,
            validate,
        )
    }

    /// Removes a block when any lighting change is confined to its source cell.
    pub fn try_remove_regional_block(
        &self,
        expected_chunk: &SyncChunk,
        position: BlockPos,
        expected: BlockStateId,
        owns: impl Fn(Vector2<i32>) -> bool,
        validate: impl Fn(&dyn Fn(BlockPos) -> Option<BlockStateId>) -> bool,
    ) -> Option<bool> {
        self.try_edit_regional_air(
            expected_chunk,
            position,
            (expected, BlockStateId::AIR),
            owns,
            validate,
        )
    }

    fn try_edit_regional_air(
        &self,
        expected_chunk: &SyncChunk,
        position: BlockPos,
        (expected, replacement): (BlockStateId, BlockStateId),
        owns: impl Fn(Vector2<i32>) -> bool,
        validate: impl Fn(&dyn Fn(BlockPos) -> Option<BlockStateId>) -> bool,
    ) -> Option<bool> {
        if !LightEngine::has_different_light_properties(expected.to_state(), replacement.to_state())
        {
            return self.try_apply_regional_block_edit(
                expected_chunk,
                position,
                expected,
                replacement,
                owns,
                validate,
            );
        }
        if self.lighting_config != LightingEngineConfig::Default {
            return None;
        }
        let _runtime = self.light_engine.try_pin_local_update()?;
        let has_skylight = self.world_gen.load().dimension().has_skylight;
        self.try_apply_regional_edit(
            expected_chunk,
            position,
            (expected, replacement),
            owns,
            validate,
            RegionalBlockLighting::LocalOpaque { has_skylight },
        )
    }

    fn try_apply_regional_edit(
        &self,
        expected_chunk: &SyncChunk,
        position: BlockPos,
        change: (BlockStateId, BlockStateId),
        owns: impl Fn(Vector2<i32>) -> bool,
        validate: impl Fn(&dyn Fn(BlockPos) -> Option<BlockStateId>) -> bool,
        lighting: RegionalBlockLighting,
    ) -> Option<bool> {
        let pos = position.chunk_position();
        if !owns(pos) {
            return None;
        }
        match self.loaded_chunks.try_get(&pos) {
            TryResult::Present(chunk) if Arc::ptr_eq(chunk.value(), expected_chunk) => {}
            TryResult::Present(_) | TryResult::Absent => return Some(false),
            TryResult::Locked => return None,
        }
        apply_regional_chunk_tick(
            &self.loaded_chunks,
            expected_chunk,
            owns,
            |chunk, read, commit| {
                chunk.try_apply_block_edit(position, change, read, commit, &validate, lighting)
            },
        )
    }

    /// Commits scheduled water movement and its follow-up timers in a loaded chunk.
    ///
    /// `owns` must be backed by the same region permit as for block properties.
    pub fn apply_regional_water_ticks(
        &self,
        expected: &SyncChunk,
        limit: usize,
        owns: impl Fn(Vector2<i32>) -> bool,
        evaluate: impl Fn(
            BlockPos,
            BlockStateId,
            &dyn Fn(BlockPos) -> Option<BlockStateId>,
        ) -> Option<DownwardWaterTick>,
    ) -> Option<Vec<(BlockPos, BlockStateId, BlockStateId)>> {
        self.apply_regional_water_plan(expected, limit, owns, |position, state, read| {
            evaluate(position, state, read).map(Into::into)
        })
    }

    /// Applies a ready water batch using the region's pinned chunks and scheduled ticks.
    pub fn apply_regional_water_plan(
        &self,
        expected: &SyncChunk,
        limit: usize,
        owns: impl Fn(Vector2<i32>) -> bool,
        evaluate: impl Fn(
            BlockPos,
            BlockStateId,
            &dyn Fn(BlockPos) -> Option<BlockStateId>,
        ) -> Option<RegionalWaterTick>,
    ) -> Option<Vec<(BlockPos, BlockStateId, BlockStateId)>> {
        self.apply_regional_fluid_plan(expected, RegionalFluid::Water, limit, owns, evaluate)
    }

    /// Applies a ready fluid batch using the region's pinned chunks and scheduled ticks.
    pub fn apply_regional_fluid_plan(
        &self,
        expected: &SyncChunk,
        fluid: RegionalFluid,
        limit: usize,
        owns: impl Fn(Vector2<i32>) -> bool,
        evaluate: impl Fn(
            BlockPos,
            BlockStateId,
            &dyn Fn(BlockPos) -> Option<BlockStateId>,
        ) -> Option<RegionalFluidTick>,
    ) -> Option<Vec<(BlockPos, BlockStateId, BlockStateId)>> {
        apply_regional_chunk_tick(
            &self.loaded_chunks,
            expected,
            owns,
            |chunk, read, can_commit| {
                chunk.try_apply_regional_fluid_ticks(
                    fluid,
                    limit,
                    read,
                    can_commit,
                    &evaluate,
                    || self.next_scheduled_tick_order(),
                )
            },
        )
    }

    pub fn schedule_block_tick(
        &self,
        block: &Block,
        block_pos: BlockPos,
        delay: u8,
        priority: TickPriority,
    ) {
        let tick_order = self.next_scheduled_tick_order();
        let scheduled_tick = ScheduledTick {
            delay,
            position: block_pos,
            priority,
            // SAFETY: `block` is a valid reference that outlives this function call for scheduling.
            value: unsafe { &*std::ptr::from_ref::<Block>(block) },
        };

        self.schedule_chunk_tick(block_pos, |chunk| {
            chunk.block_ticks.schedule_tick(&scheduled_tick, tick_order);
        });
    }

    /// Continues a repeating command after the world has collected this tick's callbacks.
    pub fn continue_repeating_command_block_tick(&self, block_pos: BlockPos) {
        self.continue_command_block_tick(&Block::REPEATING_COMMAND_BLOCK, block_pos);
    }

    /// Continues a command block after the world has collected this tick's callbacks.
    pub fn continue_command_block_tick(&self, block: &'static Block, block_pos: BlockPos) {
        let sub_tick_order = self.next_scheduled_tick_order();
        self.schedule_chunk_tick(block_pos, |chunk| {
            chunk.block_ticks.schedule_ready_tick(OrderedTick {
                sub_tick_order,
                ..OrderedTick::new(block_pos, block)
            });
        });
    }

    /// Ensures a repeating command has a ready world callback after loading its chunk.
    pub fn ensure_repeating_command_block_ready(&self, block_pos: BlockPos) {
        let sub_tick_order = self.next_scheduled_tick_order();
        self.schedule_chunk_tick(block_pos, |chunk| {
            chunk.block_ticks.ensure_ready_tick(OrderedTick {
                sub_tick_order,
                ..OrderedTick::new(block_pos, &Block::REPEATING_COMMAND_BLOCK)
            });
        });
    }

    /// Restores or starts a command block's world countdown, replacing its old ring delay.
    pub fn ensure_command_block_ready(&self, block: &'static Block, block_pos: BlockPos) {
        let sub_tick_order = self.next_scheduled_tick_order();
        self.schedule_chunk_tick(block_pos, |chunk| {
            chunk
                .block_ticks
                .ensure_ready_tick_replacing_delay(OrderedTick {
                    sub_tick_order,
                    ..OrderedTick::new(block_pos, block)
                });
        });
    }

    pub fn schedule_fluid_tick(
        &self,
        fluid: &Fluid,
        block_pos: BlockPos,
        delay: u8,
        priority: TickPriority,
    ) {
        let tick_order = self.next_scheduled_tick_order();
        let scheduled_tick = ScheduledTick {
            delay,
            position: block_pos,
            priority,
            // SAFETY: `fluid` is a valid reference that outlives this function call for scheduling.
            value: unsafe { &*std::ptr::from_ref::<Fluid>(fluid) },
        };

        self.schedule_chunk_tick(block_pos, |chunk| {
            chunk.fluid_ticks.schedule_tick(&scheduled_tick, tick_order);
        });
    }

    /// Remembers a due fluid tick whose neighboring column was unavailable.
    pub fn defer_fluid_edge(&self, source: BlockPos, side: BlockDirection, fluid: &'static Fluid) {
        let chunk_pos = source.chunk_position();
        let recorded = self
            .read_chunk_sync(&chunk_pos, |chunk| {
                chunk.defer_fluid_edge(source, side, fluid)
            })
            .unwrap_or(false);
        let offset = side.to_offset();
        // Publication may have been handled between the unavailable read and recording the edge.
        if recorded && self.is_chunk_loaded(&chunk_pos.add_raw(offset.x, offset.z)) {
            self.resume_fluid_edges_on_side(chunk_pos, side);
        }
    }

    /// Resumes deferred fluid work along either face of a newly available column.
    pub fn wake_deferred_fluid_edges(&self, published: Vector2<i32>) {
        if !self.is_chunk_loaded(&published) {
            return;
        }
        for facing in BlockDirection::horizontal() {
            let side = BlockDirection::from_cardinal_direction(facing);
            let offset = side.to_offset();
            let neighbor = published.add_raw(offset.x, offset.z);
            if self.is_chunk_loaded(&neighbor) {
                self.resume_fluid_edges_on_side(published, side);
                self.resume_fluid_edges_on_side(neighbor, side.opposite());
            }
        }
    }

    fn resume_fluid_edges_on_side(&self, source: Vector2<i32>, side: BlockDirection) {
        let resumed = self
            .read_chunk_sync(&source, |chunk| {
                chunk.resume_fluid_edges(side, || self.next_scheduled_tick_order())
            })
            .unwrap_or(false);
        if resumed {
            self.chunks_with_scheduled_ticks.insert(source, ());
        }
    }

    fn schedule_chunk_tick(&self, block_pos: BlockPos, schedule: impl Fn(&SyncChunk)) {
        let chunk_pos = block_pos.chunk_position();
        if self
            .read_chunk_sync(&chunk_pos, |chunk| {
                schedule(chunk);
                chunk.mark_dirty(true);
            })
            .is_some()
        {
            self.chunks_with_scheduled_ticks.insert(chunk_pos, ());
        }
    }

    pub fn is_block_tick_scheduled(&self, block_pos: &BlockPos, block: &Block) -> bool {
        self.read_chunk_sync(&block_pos.chunk_position(), |chunk| {
            chunk.block_ticks.is_scheduled(*block_pos, block)
        })
        .unwrap_or(false)
    }

    pub fn is_fluid_tick_scheduled(&self, block_pos: &BlockPos, fluid: &Fluid) -> bool {
        self.read_chunk_sync(&block_pos.chunk_position(), |chunk| {
            chunk.fluid_ticks.is_scheduled(*block_pos, fluid)
        })
        .unwrap_or(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::generation::{
        generator::structure_finder::find_nearest_structure_start, proto_chunk::ProtoChunk,
        structure::placement::StrongholdLayout,
    };
    use crate::world_info::{WorldGenSettings, data_files::write_world_gen_settings};
    use sculith_config::world::LevelConfig;
    use sculith_data::block_properties::RedstoneOreLikeProperties;
    use sculith_data::structures::{StructureKeys, StructureSet};
    use std::cell::Cell;
    use tempfile::TempDir;

    #[tokio::test]
    async fn raw_brightness_uses_the_same_cell_and_preserves_channel_fallbacks()
    -> std::io::Result<()> {
        use crate::chunk::format::LightContainer;

        let folder = TempDir::new()?;
        let level = Level::from_root_folder(
            &LevelConfig::default(),
            folder.path().to_path_buf(),
            0,
            Dimension::OVERWORLD,
        );
        let engine = &level.light_engine;
        let pos = BlockPos::new(-2, -61, 37);
        assert_eq!(engine.get_raw_brightness(&level, &pos, 0), 0);
        let mut chunk = ChunkData::empty(-1, 2);
        let light = chunk
            .light_engine
            .get_mut()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut sky = LightContainer::new_empty(3);
        let mut block = LightContainer::new_empty(5);
        sky.set(14, 3, 5, 13);
        block.set(14, 3, 5, 9);
        light.sky_light = Box::new([sky]);
        light.block_light = Box::new([block, LightContainer::new_empty(4)]);
        level
            .loaded_chunks
            .insert(Vector2::new(-1, 2), Arc::new(chunk));

        for (y, sky, block) in [
            (-65, 15, None),
            (-61, 13, Some(9)),
            (-60, 3, Some(5)),
            (-48, 15, Some(4)),
            (-32, 15, None),
        ] {
            let cell = BlockPos::new(-2, y, 37);
            assert_eq!(engine.get_sky_light_level(&level, &cell), sky);
            assert_eq!(engine.get_block_light_level(&level, &cell), block);
            for darken in [0, 2, 7, 15] {
                assert_eq!(
                    engine.get_raw_brightness(&level, &cell, darken),
                    sky.saturating_sub(darken).max(block.unwrap_or(0))
                );
            }
        }
        level.loaded_chunks.clear();
        level.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn random_samples_keep_active_chunk_order_and_skip_unloaded_sections()
    -> std::io::Result<()> {
        use crate::chunk::{
            ChunkSections,
            palette::{BiomePalette, BlockPalette},
        };

        let folder = TempDir::new()?;
        let level = Level::from_root_folder(
            &LevelConfig::default(),
            folder.path().to_path_buf(),
            0,
            Dimension::OVERWORLD,
        );
        let active = FxHashSet::from_iter((-300..300).map(|x| Vector2::new(x, -3)));
        for pos in active.iter().filter(|pos| pos.x % 7 != 0) {
            let mut chunk = ChunkData::empty(pos.x, pos.y);
            chunk.section = ChunkSections::from_palettes(
                Box::new([
                    BlockPalette::Homogeneous(Block::GRASS_BLOCK.default_state.id),
                    BlockPalette::Homogeneous(BlockStateId::AIR),
                    BlockPalette::Homogeneous(Block::LAVA.default_state.id),
                ]),
                vec![BiomePalette::default(); 3].into_boxed_slice(),
                -48,
            );
            level.loaded_chunks.insert(*pos, Arc::new(chunk));
        }

        assert!(level.get_tick_data(&active, 0).random_ticks.is_empty());
        let sampled = level.get_tick_data(&active, 3).random_ticks;
        let expected: Vec<_> = active.iter().filter(|pos| pos.x % 7 != 0).collect();
        assert_eq!(sampled.len(), expected.len() * 6);
        for (group, pos) in sampled.as_chunks::<6>().0.iter().zip(expected) {
            for (idx, sample) in group.iter().enumerate() {
                assert_eq!(sample.position.chunk_position(), *pos);
                assert_eq!(sample.tick_fluid, idx >= 3);
                if idx < 3 {
                    assert!(sample.tick_block);
                    assert!((-48..-32).contains(&sample.position.0.y));
                } else {
                    assert!((-16..0).contains(&sample.position.0.y));
                }
            }
        }
        level.loaded_chunks.clear();
        level.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn scheduled_callbacks_keep_priority_and_fifo_across_worker_batches()
    -> std::io::Result<()> {
        let folder = TempDir::new()?;
        let level = Level::from_root_folder(
            &LevelConfig::default(),
            folder.path().to_path_buf(),
            0,
            Dimension::OVERWORLD,
        );
        let mut active = FxHashSet::default();
        for x in [-1, 0] {
            let pos = Vector2::new(x, 0);
            active.insert(pos);
            level.loaded_chunks.insert(pos, ChunkData::empty_sync(x, 0));
        }
        let mut expected = Vec::new();
        for i in 0..96 {
            let pos = BlockPos::new(if i % 2 == 0 { -1 } else { 0 }, i, 0);
            let priority = if i % 3 == 0 {
                TickPriority::High
            } else {
                TickPriority::Normal
            };
            level.schedule_block_tick(&Block::REPEATER, pos, 0, priority);
            level.schedule_fluid_tick(&Fluid::WATER, pos, 0, priority);
            expected.push((priority, pos));
        }
        expected.sort_by_key(|&(priority, _)| priority);
        let ticks = level.get_tick_data(&active, 0);
        let mut blocks = Vec::new();
        let mut fluids = Vec::new();
        let count = Cell::new(0);
        ticks.run_scheduled(
            |tick| {
                blocks.push((tick.priority, tick.position));
                count.set(count.get() + 1);
            },
            |tick| {
                assert_eq!(count.get(), 96);
                fluids.push((tick.priority, tick.position));
            },
        );
        assert_eq!(blocks, expected);
        assert_eq!(fluids, expected);
        level.loaded_chunks.clear();
        level.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn deferred_fluid_edges_wake_once_and_keep_existing_family_timer() -> std::io::Result<()>
    {
        let folder = TempDir::new()?;
        let level = Level::from_root_folder(
            &LevelConfig::default(),
            folder.path().to_path_buf(),
            0,
            Dimension::OVERWORLD,
        );
        let source = Vector2::new(-1, 0);
        let east = source.add_raw(1, 0);
        let south = source.add_raw(0, 1);
        let unrelated = source.add_raw(-1, 0);
        let chunk = ChunkData::empty_sync(source.x, source.y);
        level.loaded_chunks.insert(source, chunk.clone());
        let east_source = BlockPos::new(-1, 64, 8);
        let south_source = BlockPos::new(-4, 64, 15);
        level.defer_fluid_edge(east_source, BlockDirection::East, &Fluid::FLOWING_WATER);
        level.defer_fluid_edge(east_source, BlockDirection::East, &Fluid::WATER);
        level.defer_fluid_edge(south_source, BlockDirection::South, &Fluid::FLOWING_LAVA);
        level.wake_deferred_fluid_edges(east);
        level
            .loaded_chunks
            .insert(unrelated, ChunkData::empty_sync(unrelated.x, unrelated.y));
        level.wake_deferred_fluid_edges(unrelated);
        assert!(chunk.has_deferred_fluid_edges());
        assert!(!level.chunks_with_scheduled_ticks.contains_key(&source));

        level.schedule_fluid_tick(&Fluid::WATER, east_source, 2, TickPriority::High);
        level
            .loaded_chunks
            .insert(east, ChunkData::empty_sync(east.x, east.y));
        level.wake_deferred_fluid_edges(east);
        level.wake_deferred_fluid_edges(east);
        assert!(chunk.has_deferred_fluid_edges());
        let ticks = chunk.fluid_ticks.to_vec();
        assert_eq!(ticks.len(), 1);
        assert_eq!(ticks[0].value.id, Fluid::WATER.id);
        assert_eq!(ticks[0].delay, 2);
        assert_eq!(ticks[0].priority, TickPriority::High);
        assert!(chunk.fluid_ticks.step_tick().is_empty());

        level
            .loaded_chunks
            .insert(south, ChunkData::empty_sync(south.x, south.y));
        // A source published after its destination uses the same path.
        level.wake_deferred_fluid_edges(source);
        assert!(!chunk.has_deferred_fluid_edges());
        assert!(level.chunks_with_scheduled_ticks.contains_key(&source));
        let due = chunk.fluid_ticks.step_tick();
        assert_eq!(due.len(), 1);
        assert_eq!(due[0].position, south_source);
        assert_eq!(due[0].value.id, Fluid::FLOWING_LAVA.id);
        let due = chunk.fluid_ticks.step_tick();
        assert_eq!(due.len(), 1);
        assert_eq!(due[0].position, east_source);
        assert!(!chunk.fluid_ticks.has_ticks());
        level.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn a_save_awaited_inside_a_sprint_reaches_the_region_writer() -> std::io::Result<()> {
        let folder = TempDir::new()?;
        let level = Level::from_root_folder(
            &LevelConfig::default(),
            folder.path().to_path_buf(),
            0,
            Dimension::OVERWORLD,
        );
        let turn = level
            .checkpoint_fence
            .sprint_tick(&level.cancel_token)
            .await;
        assert!(turn.is_some());
        let receipt = timeout(
            Duration::from_secs(10),
            level.save_regions(FxHashSet::default()),
        )
        .await;
        drop(turn);
        level.shutdown().await;
        receipt
            .map_err(std::io::Error::other)?
            .map_err(std::io::Error::other)
    }

    #[tokio::test]
    async fn portal_columns_stay_published_until_the_last_reader_drops() -> std::io::Result<()> {
        let folder = TempDir::new()?;
        let level = Level::from_root_folder(
            &LevelConfig::default(),
            folder.path().to_path_buf(),
            0,
            Dimension::THE_END,
        );
        let north = Vector2::new(6, -1);
        let south = Vector2::new(6, 0);
        for pos in [north, south] {
            level
                .loaded_chunks
                .insert(pos, ChunkData::empty_sync(pos.x, pos.y));
        }
        let first = level.load_columns(vec![north, south, south]).await?;
        let second = level.load_columns(vec![south]).await?;
        assert!(!level.try_unpublish_unused_chunk(north));
        assert!(!level.try_unpublish_unused_chunk(south));
        drop(first);
        assert!(level.try_unpublish_unused_chunk(north));
        assert!(!level.try_unpublish_unused_chunk(south));
        drop(second);
        assert!(level.try_unpublish_unused_chunk(south));
        level.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn queued_eviction_checks_new_tickets_and_busy_chunk() -> Result<(), std::io::Error> {
        let folder = TempDir::new()?;
        let level = Level::from_root_folder(
            &LevelConfig::default(),
            folder.path().to_path_buf(),
            0,
            Dimension::OVERWORLD,
        );
        assert_eviction_rechecks_current_state(&level);
        level.shutdown().await;
        Ok(())
    }

    fn assert_eviction_rechecks_current_state(level: &Level) {
        let pos = Vector2::new(4, 5);
        level
            .loaded_chunks
            .insert(pos, ChunkData::empty_sync(pos.x, pos.y));
        let mut loading = level
            .chunk_loading
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        loading.add_ticket(pos, ChunkLoading::FULL_CHUNK_LEVEL);
        drop(loading);
        // The new request has not been sent to the scheduler yet.
        assert!(!level.try_unpublish_unused_chunk(pos));
        assert!(level.is_chunk_loaded(&pos));
        let mut loading = level
            .chunk_loading
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        loading.remove_ticket(pos, ChunkLoading::FULL_CHUNK_LEVEL);
        drop(loading);
        let read = level.loaded_chunks.get(&pos);
        assert!(read.is_some());
        assert!(!level.try_unpublish_unused_chunk(pos));
        drop(read);
        assert!(level.try_unpublish_unused_chunk(pos));
        assert!(!level.is_chunk_loaded(&pos));
        assert!(
            matches!(level.loaded_chunk_changes().next(), Some(LoadedChunkChange::Unloaded(removed)) if removed == pos)
        );
        assert!(level.loaded_chunk_changes().next().is_none());
    }

    #[tokio::test]
    async fn terrain_dispatch_requires_current_loaded_palettes() {
        let folder = TempDir::new().unwrap();
        let level = Level::from_root_folder(
            &LevelConfig::default(),
            folder.path().to_path_buf(),
            0,
            Dimension::OVERWORLD,
        );
        let pos = Vector2::new(0, 0);
        let chunk = ChunkData::empty_sync(pos.x, pos.y);
        let revision = chunk.section.terrain_revision();
        let dispatch = |revision| level.try_with_current_terrain(&chunk, revision, || true);
        level.loaded_chunks.insert(pos, chunk.clone());
        assert_eq!(dispatch(revision), Some(true));

        chunk.set_block_absolute_y(0, 64, 0, Block::STONE.default_state.id);
        assert_eq!(dispatch(revision), None);
        let revision = chunk.section.terrain_revision();
        let busy = chunk.section.biome_sections.write().unwrap();
        assert_eq!(dispatch(chunk.section.terrain_revision()), None);
        drop(busy);
        assert_eq!(dispatch(revision), None);

        let current = chunk.section.terrain_revision();
        assert_eq!(dispatch(current), Some(true));
        level
            .loaded_chunks
            .insert(pos, ChunkData::empty_sync(pos.x, pos.y));
        assert_eq!(dispatch(current), None);
        level.shutdown().await;
    }

    #[tokio::test]
    async fn diagonal_regional_path_requires_all_four_chunks() {
        let folder = TempDir::new().unwrap();
        let level = Level::from_root_folder(
            &LevelConfig::default(),
            folder.path().to_path_buf(),
            0,
            Dimension::OVERWORLD,
        );
        let min = BlockPos::new(-1, 64, -1);
        let destination = BlockPos::new(0, 64, 0);
        // The item crosses diagonally, but its swept bounds also touch this corner.
        let corner = ChunkData::empty_sync(0, -1);
        let corner_pos = Vector2::new(0, -1);
        for (x, z) in [(-1, -1), (-1, 0), (0, 0)] {
            level
                .loaded_chunks
                .insert(Vector2::new(x, z), ChunkData::empty_sync(x, z));
        }
        let read = |owns_corner| {
            level.try_with_clear_regional_path(
                min,
                destination,
                destination,
                |pos| owns_corner || pos != corner_pos,
                |biome| biome.id,
            )
        };
        assert_eq!(read(true), None);
        level.loaded_chunks.insert(corner_pos, corner.clone());
        assert_eq!(read(false), None);

        corner.set_block_absolute_y(0, 64, 15, Block::STONE.default_state.id);
        assert_eq!(read(true), None);
        corner.set_block_absolute_y(0, 64, 15, Block::AIR.default_state.id);
        let busy = corner.section.block_sections.write().unwrap();
        assert_eq!(read(true), None);
        drop(busy);

        assert_eq!(read(true), Some(level.get_rough_biome(&destination).id));
        level.shutdown().await;
    }

    #[tokio::test]
    async fn regional_path_uses_the_resolved_destination_and_rechecks_ownership() {
        let folder = TempDir::new().unwrap();
        let level = Level::from_root_folder(
            &LevelConfig::default(),
            folder.path().to_path_buf(),
            0,
            Dimension::OVERWORLD,
        );
        let chunk = ChunkData::empty_sync(0, 0);
        let upper = BlockPos::new(2, 64, 2);
        let lower = BlockPos::new(2, 63, 2);
        let floor = BlockPos::new(2, 62, 2);
        chunk.set_block_absolute_y(2, 62, 2, Block::STONE.default_state.id);
        for (pos, biome) in [(upper, &Biome::PLAINS), (lower, &Biome::DESERT)] {
            let index = ((pos.0.y - chunk.section.min_y) >> 2) as usize;
            chunk.section.set_relative_biome(0, index, 0, biome.id);
        }
        level.loaded_chunks.insert(upper.chunk_position(), chunk);

        let owns = Cell::new(true);
        let run = |retain| {
            owns.set(true);
            level.try_with_regional_path(
                floor,
                upper,
                |_| owns.get(),
                |read| {
                    assert_eq!(read(floor), Some(Block::STONE.default_state.id));
                    assert_eq!(read(BlockPos::new(16, 63, 2)), None);
                    owns.set(retain);
                    Some((lower, floor))
                },
                |support, biome| (support, biome.id),
            )
        };
        assert_eq!(run(true), Some((floor, Biome::DESERT.id)));
        assert_eq!(run(false), None);
        level.shutdown().await;
    }

    #[test]
    fn regional_batch_requires_a_current_owned_neighbor_snapshot() {
        let loaded = ShardMap::with_hasher(FxBuildHasher);
        let source = ChunkData::empty_sync(0, 0);
        let neighbor = ChunkData::empty_sync(1, 0);
        let at = BlockPos::new(15, 64, 3);
        let across = BlockPos::new(16, 64, 3);
        let lamp = &Block::REDSTONE_LAMP;
        let lit = RedstoneOreLikeProperties { lit: true }.to_state_id(lamp);
        let dark = RedstoneOreLikeProperties { lit: false }.to_state_id(lamp);
        source.set_block_absolute_y(15, 64, 3, lit);
        source.block_ticks.schedule_tick(
            &ScheduledTick {
                position: at,
                value: lamp,
                delay: 0,
                priority: TickPriority::Normal,
            },
            0,
        );
        source.block_ticks.advance();
        neighbor.set_block_absolute_y(0, 64, 3, Block::STONE.default_state.id);
        loaded.insert(at.chunk_position(), source.clone());
        loaded.insert(across.chunk_position(), neighbor.clone());

        let plan = |owns_neighbor, invalidate: bool| {
            let owned = Cell::new(true);
            apply_regional_block_properties(
                &loaded,
                &source,
                4,
                |pos| owned.get() && (pos == at.chunk_position() || owns_neighbor),
                |_, _, _, read| {
                    if read(across)? != Block::STONE.default_state.id {
                        return None;
                    }
                    owned.set(!invalidate);
                    Some(dark)
                },
            )
        };
        let encodes = Cell::new(0);
        let encode = |_: &[crate::chunk::palette::BlockPalette]| {
            encodes.set(encodes.get() + 1);
            Ok(Vec::new())
        };
        source.section.block_sections.bedrock_blobs(encode).unwrap();
        assert_eq!(plan(false, false), None);
        let busy_palette = neighbor.section.block_sections.write().unwrap();
        assert_eq!(plan(true, false), None);
        drop(busy_palette);
        assert_eq!(plan(true, true), None);
        assert_eq!(source.section.get_block_absolute_y(15, 64, 3), Some(lit));
        assert!(source.block_ticks.is_scheduled(at, lamp));
        source.section.block_sections.bedrock_blobs(encode).unwrap();
        assert_eq!(encodes.get(), 1);

        assert_eq!(plan(true, false), Some(vec![(at, lit, dark)]));
        assert!(!source.block_ticks.is_scheduled(at, lamp));
        source.section.block_sections.bedrock_blobs(encode).unwrap();
        assert_eq!(encodes.get(), 2);
    }

    #[test]
    fn regional_batch_preserves_the_first_deferred_callback_and_its_suffix() {
        let loaded = ShardMap::with_hasher(FxBuildHasher);
        let chunk = ChunkData::empty_sync(0, 0);
        let lamp = &Block::REDSTONE_LAMP;
        let button = &Block::OAK_BUTTON;
        let lit = RedstoneOreLikeProperties { lit: true }.to_state_id(lamp);
        let dark = RedstoneOreLikeProperties { lit: false }.to_state_id(lamp);
        let early = BlockPos::new(2, 64, 3);
        let deferred = BlockPos::new(7, 64, 3);
        let late = BlockPos::new(12, 64, 3);
        for (sub_order, (position, block, state, priority)) in [
            (
                deferred,
                button,
                button.default_state.id,
                TickPriority::Normal,
            ),
            (early, lamp, lit, TickPriority::High),
            (late, lamp, lit, TickPriority::Low),
        ]
        .into_iter()
        .enumerate()
        {
            chunk.set_block_absolute_y(
                position.0.x as usize,
                position.0.y,
                position.0.z as usize,
                state,
            );
            chunk.block_ticks.schedule_tick(
                &ScheduledTick {
                    delay: 0,
                    priority,
                    position,
                    value: block,
                },
                sub_order as u64,
            );
        }
        assert_eq!(chunk.block_ticks.advance_for_batch(4), Some(lamp));
        loaded.insert(early.chunk_position(), chunk.clone());

        let commit = |limit, retain| {
            let owned = Cell::new(true);
            apply_regional_block_properties(
                &loaded,
                &chunk,
                limit,
                |_| owned.get(),
                |block, _, _, _| {
                    if block != lamp {
                        return None;
                    }
                    owned.set(retain);
                    Some(dark)
                },
            )
        };
        assert_eq!(commit(2, true), None);
        assert_eq!(commit(4, false), None);
        assert_eq!(chunk.section.get_block_absolute_y(2, 64, 3), Some(lit));
        assert_eq!(commit(4, true), Some(vec![(early, lit, dark)]));
        assert_eq!(commit(4, true), None);
        assert!(!chunk.block_ticks.is_scheduled(early, lamp));
        assert!(chunk.block_ticks.is_scheduled(deferred, button));
        assert!(chunk.block_ticks.is_scheduled(late, lamp));

        for bytes in [chunk.internal_to_bytes(), chunk.internal_to_pump_bytes()] {
            let saved = ChunkData::internal_from_bytes(&bytes, early.chunk_position()).unwrap();
            assert_eq!(saved.section.get_block_absolute_y(2, 64, 3), Some(dark));
            assert_eq!(saved.section.get_block_absolute_y(12, 64, 3), Some(lit));
            let ready = saved.block_ticks.step_tick();
            assert_eq!(ready.len(), 2);
            assert_eq!(ready[0].position, deferred);
            assert_eq!(ready[1].position, late);
            assert!(!saved.block_ticks.has_ticks());
        }
    }

    #[tokio::test]
    async fn entity_chunk_views_keep_every_cached_result() {
        let folder = TempDir::new().unwrap();
        let level = Level::from_root_folder(
            &LevelConfig::default(),
            folder.path().to_path_buf(),
            0,
            Dimension::OVERWORLD,
        );
        let positions: Vec<_> = (0..96).map(|x| Vector2::new(x, 0)).collect();
        for &pos in &positions {
            level.spawn_entity_generation(pos);
        }
        let mut received = level.receive_entity_chunks(positions.clone());
        let mut delivered = Vec::new();
        while let Some((chunk, loaded)) = received.recv().await {
            assert!(!loaded);
            let chunk = chunk.upgrade().unwrap();
            delivered.push(Vector2::new(chunk.x, chunk.z));
        }
        level.shutdown().await;
        assert_eq!(delivered, positions);
    }

    #[tokio::test]
    async fn unreadable_actor_record_never_publishes_an_empty_save()
    -> Result<(), Box<dyn std::error::Error>> {
        use sculith_config::chunk::{AnvilChunkConfig, ChunkConfig};
        use std::fs;

        let folder = TempDir::new()?;
        let config = LevelConfig {
            chunk: ChunkConfig::Anvil(AnvilChunkConfig::default()),
            ..LevelConfig::default()
        };
        let open = || {
            Level::from_root_folder(
                &config,
                folder.path().to_path_buf(),
                0,
                Dimension::OVERWORLD,
            )
        };
        let pos = Vector2::new(0, 0);
        let initial = open();
        let path = initial.level_folder.entities_folder.join("r.0.0.mca");
        let actors = Level::empty_entity_chunk(pos);
        actors
            .data
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(sculith_nbt::compound::NbtCompound::new());
        actors.mark_dirty(true);
        initial.write_entity_chunks(vec![(pos, actors)]).await;
        initial.shutdown().await;
        drop(initial);

        let saved = fs::read(&path)?;
        let mut damaged = saved.clone();
        let offset = (u32::from_be_bytes(damaged[..4].try_into()?) >> 8) as usize * 4096;
        damaged[offset + 4] = 127;
        fs::write(&path, &damaged)?;
        let level = open();
        let (one, two) = timeout(Duration::from_secs(10), async {
            tokio::join!(level.get_entity_chunk(pos), level.get_entity_chunk(pos))
        })
        .await?;
        assert!(one.is_err() && two.is_err());
        assert!(level.get_entity_chunk_sync(&pos).is_none());
        assert!(level.get_existing_entity_chunk(pos).await.is_err());
        level.shutdown().await;
        drop(level);
        assert_eq!(fs::read(&path)?, damaged);

        let partial = [0u8; 128];
        fs::write(&path, partial)?;
        let level = open();
        assert!(level.get_existing_entity_chunk(pos).await.is_err());
        assert!(level.get_entity_chunk_sync(&pos).is_none());
        level.shutdown().await;
        drop(level);
        assert_eq!(fs::read(&path)?, partial);

        fs::write(&path, saved)?;
        let repaired = open();
        let loaded = repaired.get_entity_chunk(pos).await?;
        assert_eq!(
            loaded
                .data
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .len(),
            1
        );
        repaired.shutdown().await;
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn actor_discovery_waits_for_the_first_save_during_retirement()
    -> Result<(), Box<dyn std::error::Error>> {
        let folder = TempDir::new()?;
        let level = Level::from_root_folder(
            &LevelConfig::default(),
            folder.path().to_path_buf(),
            0,
            Dimension::OVERWORLD,
        );
        let pos = Vector2::new(2, -1);
        let actors = level.get_entity_chunk(pos).await?;
        let mut actor = sculith_nbt::compound::NbtCompound::new();
        actor.put_int("Age", 123);
        actors
            .data
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(actor.clone());
        actors.mark_dirty(true);
        let (paused, ready) = tokio::sync::oneshot::channel();
        let (resume, wait) = std::sync::mpsc::channel();
        let retiring = level.clone();
        let retire = tokio::task::spawn_blocking(move || {
            let next = std::iter::once_with(move || {
                let _ = paused.send(());
                let _ = wait.recv_timeout(Duration::from_secs(10));
                Vector2::new(3, -1)
            });
            retiring.clean_entity_chunks(std::iter::once(pos).chain(next));
        });
        timeout(Duration::from_secs(10), ready).await??;
        assert!(level.get_entity_chunk_sync(&pos).is_none());
        let mut probe = Box::pin(level.get_existing_entity_chunk(pos));
        let premature = timeout(Duration::from_millis(50), &mut probe).await;
        let _ = resume.send(());
        retire.await?;
        assert!(premature.is_err());
        let loaded = timeout(Duration::from_secs(10), probe)
            .await??
            .ok_or("missed first save")?;
        assert_eq!(
            *loaded
                .data
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            [actor]
        );
        level.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn overlapping_entity_views_publish_one_cache_entry() -> std::io::Result<()> {
        let folder = TempDir::new().unwrap();
        let level = Level::from_root_folder(
            &LevelConfig::default(),
            folder.path().to_path_buf(),
            0,
            Dimension::OVERWORLD,
        );
        let pos = Vector2::new(1, 2);
        let before = Level::empty_entity_chunk(pos);
        before
            .data
            .lock()
            .unwrap()
            .push(sculith_nbt::compound::NbtCompound::new());
        before.mark_dirty(true);
        level.write_entity_chunks(vec![(pos, before)]).await;
        let (one, two) =
            tokio::try_join!(level.get_entity_chunk(pos), level.get_entity_chunk(pos))?;
        let entry = level.get_entity_chunk_sync(&pos).unwrap();
        assert!(Arc::ptr_eq(&one, &two) && Arc::ptr_eq(&one, &entry));
        assert_eq!(entry.data.lock().unwrap().len(), 1);
        level.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn disabled_structure_generation_skips_starts_and_lookup_in_every_dimension() {
        let folder = TempDir::new().unwrap();
        let config = LevelConfig {
            generate_structures: Some(false),
            ..LevelConfig::default()
        };
        for (dimension, x, z) in [
            (Dimension::OVERWORLD, -100, 38),
            (Dimension::THE_NETHER, -100, 58),
            (Dimension::THE_END, -94, -100),
        ] {
            let level = Level::from_root_folder(&config, folder.path().to_path_buf(), 0, dimension);
            let world_gen = level.world_gen.load_full();
            let WorldGenerator::Noise(generator) = world_gen.as_ref() else {
                unreachable!()
            };
            let mut chunk = ProtoChunk::new(x, z, &world_gen);
            chunk.step_to_biomes(generator);
            chunk.set_structure_starts(generator);
            chunk.set_structure_references(generator);
            assert!(chunk.structure_starts.is_empty());
            assert!(generator.enabled_structure_sets.is_empty());
            assert!(matches!(
                generator.global_structure_cache.try_get_stronghold_chunks(),
                StrongholdLayout::Ready([]),
            ));
            assert_eq!(
                find_nearest_structure_start(
                    BlockPos::new(x * 16, 0, z * 16),
                    &StructureSet::NETHER_FOSSILS,
                    &[StructureKeys::NetherFossil],
                    0,
                    &world_gen,
                ),
                None,
            );
            level.shutdown().await;
        }
    }

    #[tokio::test]
    async fn saved_structure_generation_can_be_overridden_per_level() {
        let folder = TempDir::new().unwrap();
        let mut settings = WorldGenSettings::new(Seed(0));
        settings.generate_structures = false;
        write_world_gen_settings(folder.path(), &settings, crate::CURRENT_MC_DATA_VERSION).unwrap();
        for (override_structures, expected_start) in [(None, false), (Some(true), true)] {
            let config = LevelConfig {
                generate_structures: override_structures,
                ..LevelConfig::default()
            };
            let level = Level::from_root_folder(
                &config,
                folder.path().to_path_buf(),
                0,
                Dimension::THE_NETHER,
            );
            let world_gen = level.world_gen.load_full();
            let WorldGenerator::Noise(generator) = world_gen.as_ref() else {
                unreachable!()
            };
            // A Nether fossil starts here in the seed-0 vanilla fixture.
            let mut chunk = ProtoChunk::new(-100, 58, &world_gen);
            chunk.step_to_biomes(generator);
            chunk.set_structure_starts(generator);
            assert_eq!(
                chunk.has_structure(StructureKeys::NetherFossil),
                expected_start
            );
            level.shutdown().await;
        }
    }

    #[tokio::test]
    async fn dimension_paths_26_2() {
        let temp_dir = TempDir::new().unwrap();
        let root = temp_dir.path().to_path_buf();
        let config = LevelConfig::default();

        let overworld_level =
            Level::from_root_folder(&config, root.clone(), 0, Dimension::OVERWORLD);
        assert_eq!(
            overworld_level.level_folder.dim_folder,
            root.join("dimensions").join("minecraft").join("overworld")
        );
        assert_eq!(
            overworld_level.level_folder.region_folder,
            root.join("dimensions")
                .join("minecraft")
                .join("overworld")
                .join("region")
        );

        let nether_level = Level::from_root_folder(&config, root.clone(), 0, Dimension::THE_NETHER);
        assert_eq!(
            nether_level.level_folder.dim_folder,
            root.join("dimensions").join("minecraft").join("the_nether")
        );

        let end_level = Level::from_root_folder(&config, root.clone(), 0, Dimension::THE_END);
        assert_eq!(
            end_level.level_folder.dim_folder,
            root.join("dimensions").join("minecraft").join("the_end")
        );
    }

    #[tokio::test]
    async fn legacy_dimension_fallback() {
        let temp_dir = TempDir::new().unwrap();
        let root = temp_dir.path().to_path_buf();
        let config = LevelConfig::default();

        // Create legacy directories
        std::fs::create_dir_all(root.join("region")).unwrap();
        std::fs::create_dir_all(root.join("DIM-1").join("region")).unwrap();
        std::fs::create_dir_all(root.join("DIM1").join("region")).unwrap();

        let overworld_level =
            Level::from_root_folder(&config, root.clone(), 0, Dimension::OVERWORLD);
        assert_eq!(overworld_level.level_folder.dim_folder, root);

        let nether_level = Level::from_root_folder(&config, root.clone(), 0, Dimension::THE_NETHER);
        assert_eq!(nether_level.level_folder.dim_folder, root.join("DIM-1"));

        let end_level = Level::from_root_folder(&config, root.clone(), 0, Dimension::THE_END);
        assert_eq!(end_level.level_folder.dim_folder, root.join("DIM1"));
    }
}
