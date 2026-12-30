use super::channel::ScheduleChange;
use super::chunk_holder::ChunkHolder;
use super::chunk_state::{Chunk, StagedChunkEnum};
use super::dag::{DAG, EdgeKey, Node, NodeKey};
use super::generation_cache::{Cache, SurfaceBiomeNeighborhood};
use super::worker_logic::{
    ChunkCompletion, ChunkWriteBatch, RecvChunk, io_write_work, read_chunks,
    restore_chunk_custom_data,
};
use super::{
    ChunkLevel, ChunkListener, ChunkLoading, ChunkPos, HashMapType, HashSetType, IOLock,
    LevelChannel,
};
use crate::chunk::io::Dirtiable;
use crate::level::{Level, LoadedChunkChange, SaveCompletion, SaveRequest, SyncChunk};
use rustc_hash::FxBuildHasher;
use sculith_config::lighting::LightingEngineConfig;
use sculith_nbt::NbtCompound;
use sculith_util::math::vector2::Vector2;
use sculith_util::shard_map::ShardMap;
use slotmap::Key;
use std::cmp::{Ordering, Reverse, max};
use std::collections::{BinaryHeap, HashMap, VecDeque};
use std::mem::swap;
use std::sync::atomic::Ordering::{Acquire, Relaxed};
use std::sync::{Arc, Mutex, Weak};
use std::thread;
use std::time::{Duration, Instant};
use tracing::{debug, error, info, trace, warn};

#[cfg(test)]
mod tests;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Urgency {
    Forced,
    Arrival,
    Normal,
}

// Capture the exposed edge before dispatch. Re-reading it after individual
// workers finish would let timing decide which overlapping pool survives.
#[derive(Clone, Copy)]
struct FeatureView {
    center: ChunkPos,
    level: i8,
    along_x: bool,
}

impl FeatureView {
    fn side(self, pos: ChunkPos, level: i8) -> Option<(u32, bool, Reverse<i32>, Reverse<i32>)> {
        let dx = pos.x.abs_diff(self.center.x);
        let dz = pos.y.abs_diff(self.center.y);
        // Only order ties in this view's distance field.
        if level < self.level || u32::from(level.abs_diff(self.level)) != dx.max(dz) {
            return None;
        }
        // Expand from each axis towards the corners, starting along the
        // edge of existing terrain. A pool's rim may touch the next column.
        let across = if self.along_x { dz > dx } else { dx > dz };
        Some((dx.min(dz), across, Reverse(pos.y), Reverse(pos.x)))
    }
}

#[derive(Default)]
pub(crate) struct GenerationOrder {
    pub(super) forced: Vec<ChunkPos>,
    arrivals: VecDeque<ChunkPos>,
    feature_view: Option<FeatureView>,
}

impl GenerationOrder {
    // A local minimum of the ticket distance field is a source. Enqueue only
    // newly requested centers. Shifting a view by a column must not restart
    // work on its first visible chunk or put it behind the other arrivals.
    pub(super) fn consider(&mut self, levels: &ChunkLevel, pos: ChunkPos) {
        if Self::view_level(levels, pos).is_some() {
            self.arrivals.push_back(pos);
        }
    }

    fn view_level(levels: &ChunkLevel, pos: ChunkPos) -> Option<i8> {
        let level = *levels.get(&pos)?;
        (level < ChunkLoading::FULL_CHUNK_LEVEL
            && sculith_data::chunk_view_lut::get_chebyshev_ring(1)
                .iter()
                .all(|&(x, z)| {
                    levels
                        .get(&pos.add_raw(i32::from(x), i32::from(z)))
                        .is_none_or(|&neighbor| neighbor >= level)
                }))
        .then_some(level)
    }

    fn refresh_feature_view(
        &mut self,
        levels: &ChunkLevel,
        holders: &HashMap<ChunkPos, ChunkHolder>,
    ) {
        // A completed center loses scheduling urgency, but its outer rings
        // still need the same ordering until the ticket moves or expires.
        let previous = self.feature_view.take();
        let Some(center) = self
            .arrivals
            .front()
            .copied()
            .or_else(|| previous.map(|v| v.center))
        else {
            return;
        };
        let Some(level) = Self::view_level(levels, center) else {
            return;
        };
        if self.arrivals.len() > 1 {
            return;
        }
        let along_x = previous.filter(|v| v.center == center).map_or_else(
            || {
                [-1, 1].into_iter().any(|z| {
                    holders
                        .get(&center.add_raw(0, z))
                        .is_some_and(|h| h.current_stage >= StagedChunkEnum::Features)
                })
            },
            |v| v.along_x,
        );
        self.feature_view = Some(FeatureView {
            center,
            level,
            along_x,
        });
    }

    pub(super) fn advance(
        &mut self,
        holders: &HashMap<ChunkPos, ChunkHolder>,
        views_changed: bool,
    ) -> bool {
        let pending = |pos: &ChunkPos| {
            holders.get(pos).is_some_and(|holder| {
                holder.target_stage == StagedChunkEnum::Full
                    && holder.current_stage != StagedChunkEnum::Full
            })
        };
        let first = self.arrivals.front().copied();
        if views_changed {
            self.arrivals.retain(pending);
        } else {
            while self.arrivals.front().is_some_and(|pos| !pending(pos)) {
                self.arrivals.pop_front();
            }
        }
        self.arrivals.front().copied() != first
    }

    fn single_center(&self) -> Option<ChunkPos> {
        let mut requests = self.forced.iter().chain(&self.arrivals);
        let &center = requests.next()?;
        requests.all(|p| *p == center).then_some(center)
    }

    /// Break ties within a single request's dependency rings. A diagonal
    /// feature can sample an adjacent column's water before that column
    /// generates, so apply the same ordering to its prerequisites.
    fn dependency_priority(&self, pos: ChunkPos, stage: StagedChunkEnum) -> (Urgency, bool) {
        let corner = |center: &ChunkPos| {
            let dx = center.x.abs_diff(pos.x);
            let dz = center.y.abs_diff(pos.y);
            let required = StagedChunkEnum::FULL_DEPENDENCIES.get(max(dx, dz) as usize)?;
            (stage <= *required).then_some(dx == dz && dx != 0)
        };
        if let Some(diagonal) = self.forced.iter().find_map(corner) {
            // With overlapping forced loads there is no one preferred center.
            return (Urgency::Forced, self.forced.len() == 1 && diagonal);
        }
        if let Some(diagonal) = self.arrivals.front().and_then(corner) {
            return (Urgency::Arrival, diagonal);
        }
        (Urgency::Normal, false)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct TaskPriority {
    urgency: Urgency,
    eff_level: i8,
    rev_stage: u8,
    ring_corner: bool,
    x: i32,
    z: i32,
}

pub(crate) struct TaskHeapNode(TaskPriority, NodeKey);
impl PartialEq for TaskHeapNode {
    fn eq(&self, other: &Self) -> bool {
        self.0 == other.0
    }
}
impl TaskHeapNode {
    #[cfg(test)]
    pub(crate) const fn node_key(&self) -> NodeKey {
        self.1
    }
}
impl Eq for TaskHeapNode {}
impl PartialOrd for TaskHeapNode {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for TaskHeapNode {
    fn cmp(&self, other: &Self) -> Ordering {
        self.0.cmp(&other.0).reverse()
    }
}

pub struct GenerationSchedule {
    queue: BinaryHeap<TaskHeapNode>,
    graph: DAG,

    last_level: ChunkLevel,
    order: GenerationOrder,
    send_level: Arc<LevelChannel>,

    public_chunk_map: Arc<ShardMap<Vector2<i32>, SyncChunk, FxBuildHasher>>,
    loaded_chunk_changes: Arc<crossbeam::queue::SegQueue<LoadedChunkChange>>,
    chunk_map: HashMap<ChunkPos, ChunkHolder>,
    /// Only a change of ticket or dependency can make a holder need pruning.
    /// Keep live dependencies outside the ticket field until their users finish.
    dependency_candidates: HashSetType<ChunkPos>,
    /// Saved custom data belongs to the holder even while its terrain is in a generation cache.
    proto_custom_data: HashMapType<ChunkPos, Box<NbtCompound>>,
    unload_chunks: HashSetType<ChunkPos>,

    /// Graph-ready tasks awaiting chunk data or an earlier overlapping feature.
    /// Parked here and re-queued by `check_waiting_tasks()` as chunk data arrives.
    waiting_for_chunks: HashSetType<NodeKey>,
    // The occupied node keeps the dependency chain intact until a later disk retry.
    failed_reads: HashSetType<ChunkPos>,

    io_lock: IOLock,
    running_task_count: u16,
    running_gen_count: u16,
    max_in_flight: u16,
    queue_dirty: bool,
    recv_chunk: crossbeam::channel::Receiver<ChunkCompletion>,
    io_read: tokio::sync::mpsc::Sender<Vec<ChunkPos>>,
    io_write: tokio::sync::mpsc::Sender<ChunkWriteBatch>,
    manual_saves: tokio::sync::mpsc::UnboundedReceiver<SaveRequest>,
    send_chunk: crossbeam::channel::Sender<ChunkCompletion>,
    listener: Arc<ChunkListener>,
    lighting_config: LightingEngineConfig,
    last_unload: Instant,
    generation_pool: Option<Arc<rayon::ThreadPool>>,
}

impl GenerationSchedule {
    fn publish_chunk(&self, pos: ChunkPos, chunk: SyncChunk) -> Option<SyncChunk> {
        let previous = self.public_chunk_map.insert(pos, chunk);
        if previous.is_none() {
            self.loaded_chunk_changes
                .push(LoadedChunkChange::Loaded(pos));
        }
        previous
    }

    fn unpublish_chunk(&self, pos: ChunkPos) -> Option<SyncChunk> {
        let removed = self.public_chunk_map.remove(&pos).map(|(_, chunk)| chunk);
        if removed.is_some() {
            self.loaded_chunk_changes
                .push(LoadedChunkChange::Unloaded(pos));
        }
        removed
    }

    pub(super) fn generation_threads(cpus: usize) -> usize {
        // Leave room for ticks, the scheduler and packet encoding on busy worlds.
        (cpus - cpus.div_ceil(4)).clamp(2, 16).min(cpus.max(1))
    }

    pub(super) fn generation_pool() -> Option<Arc<rayon::ThreadPool>> {
        // A single busy dimension can use the full budget. Keep queues and
        // completion channels per level, and free the workers with the last one.
        static POOL: Mutex<Weak<rayon::ThreadPool>> = Mutex::new(Weak::new());
        let mut workers = POOL
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(pool) = workers.upgrade() {
            return Some(pool);
        }
        let cpus = thread::available_parallelism().map_or(1, std::num::NonZero::get);
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(Self::generation_threads(cpus))
            .thread_name(|i| format!("ChunkGen-{i}"))
            .build()
            .map_err(|err| {
                warn!("Cannot start terrain workers, generating on the scheduler: {err}");
            })
            .ok()?;
        let pool = Arc::new(pool);
        *workers = Arc::downgrade(&pool);
        Some(pool)
    }

    pub(crate) fn create(
        io_read_thread_count: usize,
        level: Arc<Level>,
        level_channel: Arc<LevelChannel>,
        listener: Arc<ChunkListener>,
        manual_saves: tokio::sync::mpsc::UnboundedReceiver<SaveRequest>,
        thread_tracker: &mut Vec<thread::JoinHandle<()>>,
    ) {
        let (send_chunk, recv_chunk) = crossbeam::channel::unbounded();

        let (send_read_io, recv_read_io) = tokio::sync::mpsc::channel(io_read_thread_count + 5);
        let recv_read_io = Arc::new(tokio::sync::Mutex::new(recv_read_io));

        let (send_write_io, recv_write_io) = tokio::sync::mpsc::channel(500);

        let io_lock = Arc::new((
            Mutex::new(HashMapType::default()),
            tokio::sync::Notify::new(),
        ));

        for _ in 0..io_read_thread_count {
            let sender = send_chunk.clone();
            level.chunk_system_tasks.spawn(read_chunks(
                recv_read_io.clone(),
                move |completion| sender.send(completion).is_ok(),
                level.clone(),
                io_lock.clone(),
            ));
        }

        level.chunk_system_tasks.spawn(io_write_work(
            recv_write_io,
            level.clone(),
            io_lock.clone(),
        ));

        let generation_pool = Self::generation_pool();
        let max_in_flight = generation_pool
            .as_ref()
            .map_or(1, |pool| (pool.current_num_threads() * 2) as u16);

        let level_sched = level;
        let lighting_config = level_sched.lighting_config;
        let handle = thread::Builder::new()
            .name("Schedule".to_string())
            .spawn(move || {
                let scheduler = Self {
                    queue: BinaryHeap::new(),
                    graph: DAG::default(),
                    last_level: ChunkLevel::default(),
                    order: GenerationOrder::default(),
                    send_level: level_channel,
                    public_chunk_map: level_sched.loaded_chunks.clone(),
                    loaded_chunk_changes: level_sched.loaded_chunk_changes.clone(),
                    unload_chunks: HashSetType::default(),
                    waiting_for_chunks: HashSetType::default(),
                    failed_reads: HashSetType::default(),
                    io_lock,
                    running_task_count: 0,
                    running_gen_count: 0,
                    max_in_flight,
                    queue_dirty: false,
                    recv_chunk,
                    io_read: send_read_io,
                    io_write: send_write_io,
                    manual_saves,
                    send_chunk,
                    listener,
                    chunk_map: HashMap::default(),
                    dependency_candidates: HashSetType::default(),
                    proto_custom_data: HashMapType::default(),
                    lighting_config,
                    last_unload: Instant::now(),
                    generation_pool,
                };
                scheduler.work(&level_sched);
            })
            .expect("Failed to spawn Scheduler Thread");

        thread_tracker.push(handle);
    }

    fn apply_lighting_override(&self, chunk: &SyncChunk) {
        match self.lighting_config {
            LightingEngineConfig::Full => {
                let mut engine = chunk
                    .light_engine
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                for section in &mut engine.block_light {
                    section.fill(15);
                }
                for section in &mut engine.sky_light {
                    section.fill(15);
                }
                chunk.dirty.store(true, Relaxed);
            }
            LightingEngineConfig::Dark => {
                let mut engine = chunk
                    .light_engine
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                for section in &mut engine.block_light {
                    section.fill(0);
                }
                for section in &mut engine.sky_light {
                    section.fill(0);
                }
                chunk.dirty.store(true, Relaxed);
            }
            LightingEngineConfig::Default => {}
        }
    }

    pub(crate) fn calc_priority(
        last_level: &ChunkLevel,
        order: &GenerationOrder,
        pos: ChunkPos,
        stage: StagedChunkEnum,
    ) -> TaskPriority {
        let stage_radius = match stage {
            StagedChunkEnum::Full => 0,
            StagedChunkEnum::Spawn => 1,
            StagedChunkEnum::Lighting => 2,
            StagedChunkEnum::Features => 3,
            StagedChunkEnum::Carvers
            | StagedChunkEnum::Surface
            | StagedChunkEnum::Noise
            | StagedChunkEnum::StructureReferences
            | StagedChunkEnum::StructureStart => 4,
            StagedChunkEnum::Biomes | StagedChunkEnum::Empty | StagedChunkEnum::None => 5,
        };
        let rev_stage = u8::MAX - (stage as u8);
        let base_level = *last_level.get(&pos).unwrap_or(&ChunkLoading::MAX_LEVEL);
        if base_level == ChunkLoading::MAX_LEVEL {
            let is_outer_dep = matches!(stage, StagedChunkEnum::Empty | StagedChunkEnum::Biomes)
                && (-1..=1)
                    .any(|dx| (-1..=1).any(|dz| last_level.contains_key(&pos.add_raw(dx, dz))));
            let eff_level = if is_outer_dep {
                ChunkLoading::MAX_LEVEL - stage_radius
            } else {
                127
            };
            return TaskPriority {
                urgency: Urgency::Normal,
                eff_level,
                rev_stage,
                ring_corner: false,
                x: pos.x,
                z: pos.y,
            };
        }
        let eff_level = base_level.saturating_sub(stage_radius);
        // Finish one center and its prerequisite columns before spreading
        // the same generation stage over every disconnected player view.
        let (urgency, ring_corner) = order.dependency_priority(pos, stage);
        TaskPriority {
            urgency,
            eff_level,
            rev_stage,
            ring_corner,
            x: pos.x,
            z: pos.y,
        }
    }

    fn sort_queue(&mut self) {
        if self.queue.is_empty() {
            return;
        }
        let graph = &self.graph;
        let last_level = &self.last_level;
        let order = &self.order;
        // Reuse the heap allocation when player movement changes priorities.
        let mut tasks = std::mem::take(&mut self.queue).into_vec();
        tasks.retain_mut(|task| {
            let Some(node) = graph.nodes.get(task.1) else {
                return false;
            };
            task.0 = Self::calc_priority(last_level, order, node.pos, node.stage);
            true
        });
        self.queue = BinaryHeap::from(tasks);
    }

    /// TODO: will remove at some point
    pub(crate) fn restore_ready_tasks(
        graph: &mut DAG,
        queue: &mut BinaryHeap<TaskHeapNode>,
        chunk_map: &HashMap<ChunkPos, ChunkHolder>,
        last_level: &ChunkLevel,
        order: &GenerationOrder,
        waiting_for_chunks: &HashSetType<NodeKey>,
    ) -> usize {
        debug_assert!(queue.is_empty());

        let mut to_drop = Vec::new();
        let mut ready = Vec::new();

        for (key, node) in &graph.nodes {
            if node.stage == StagedChunkEnum::None
                || node.in_flight
                || waiting_for_chunks.contains(&key)
            {
                continue;
            }

            let Some(holder) = chunk_map.get(&node.pos) else {
                to_drop.push(key);
                continue;
            };

            let effective_target = holder.target_stage.max(holder.dependency_stage);
            if holder.current_stage >= node.stage
                || holder.tasks[node.stage as usize] != key
                || node.stage > effective_target
            {
                to_drop.push(key);
                continue;
            }

            if node.in_degree == 0 && !node.in_queue {
                ready.push((key, node.pos, node.stage));
            }
        }

        for key in to_drop {
            let Some(old) = graph.nodes.remove(key) else {
                continue;
            };
            let mut edge = old.edge;
            while !edge.is_null() {
                let Some(cur) = graph.edges.remove(edge) else {
                    break;
                };
                if let Some(target_node) = graph.nodes.get_mut(cur.to)
                    && target_node.in_degree > 0
                {
                    target_node.in_degree -= 1;
                    if target_node.in_degree == 0 && !target_node.in_queue && !target_node.in_flight
                    {
                        target_node.in_queue = true;
                        queue.push(TaskHeapNode(
                            Self::calc_priority(
                                last_level,
                                order,
                                target_node.pos,
                                target_node.stage,
                            ),
                            cur.to,
                        ));
                    }
                }
                edge = cur.next;
            }
        }

        for (key, pos, stage) in ready {
            if let Some(node) = graph.nodes.get_mut(key)
                && node.in_degree == 0
                && !node.in_queue
            {
                node.in_queue = true;
                queue.push(TaskHeapNode(
                    Self::calc_priority(last_level, order, pos, stage),
                    key,
                ));
            }
        }

        queue.len()
    }

    /// Ensure that the dependency chain for `req_stage` exists on `holder` (for chunk at
    /// `chunk_pos`) and wire it to depend on `dependency_task`.
    ///
    /// Bumps `holder.dependency_stage` (NOT `target_stage`) to at least `req_stage` so
    /// that neighbor chunks pulled in as generation dependencies are not discarded before
    /// their dependency is satisfied. `target_stage` is left alone so the level-change
    /// bookkeeping invariant (`old_stage == holder.target_stage`) is never violated.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn ensure_dependency_chain(
        graph: &mut DAG,
        queue: &mut BinaryHeap<TaskHeapNode>,
        last_level: &ChunkLevel,
        order: &GenerationOrder,
        dependency_task: NodeKey,
        chunk_pos: ChunkPos,
        holder: &mut ChunkHolder,
        req_stage: StagedChunkEnum,
    ) -> [bool; StagedChunkEnum::COUNT] {
        // Insert occupied_by edge head
        holder.occupied_by = graph.edges.insert(crate::chunk_system::dag::Edge::new(
            dependency_task,
            holder.occupied_by,
        ));

        if !holder.occupied.is_null() {
            graph.add_edge(holder.occupied, dependency_task);
        }

        // Bump dependency_stage so this chunk's IO/generation tasks are scheduled and
        // kept alive even if target_stage is None (outside player view radius).
        // We deliberately do NOT touch target_stage — that field is owned by resort_work
        // and must match the level-change bookkeeping or the debug_assert will fire.
        if holder.dependency_stage < req_stage {
            holder.dependency_stage = req_stage;
        }

        // Effective target is the max of what the player wants and what dependencies need.
        let effective_target = holder.target_stage.max(holder.dependency_stage);
        let mut newly_created = [false; StagedChunkEnum::COUNT];

        // Create any missing tasks from current_stage+1 up to effective_target.
        // We do this even when current_stage >= req_stage, because dependency_stage may
        // require tasks beyond req_stage that haven't been created yet.
        if holder.current_stage < effective_target {
            let empty = StagedChunkEnum::Empty as usize;
            let start = (holder.current_stage as usize + 1).max(empty);
            let end = effective_target as u8 as usize;

            for (i, flag) in newly_created[start..=end].iter_mut().enumerate() {
                let stage_i = start + i;
                if holder.tasks[stage_i].is_null() {
                    let new_node = graph
                        .nodes
                        .insert(Node::new(chunk_pos, StagedChunkEnum::from(stage_i as u8)));
                    holder.tasks[stage_i] = new_node;
                    *flag = true;
                    if !holder.occupied.is_null() {
                        graph.add_edge(holder.occupied, new_node);
                    }
                }
            }

            for stage_i in start..=end {
                if !newly_created[stage_i] {
                    continue;
                }
                let cur = holder.tasks[stage_i];

                if stage_i > empty {
                    let prev = holder.tasks[stage_i - 1];
                    if !prev.is_null() {
                        graph.add_edge(prev, cur);
                    }
                }
                if stage_i < end {
                    let next = holder.tasks[stage_i + 1];
                    if !next.is_null() && !newly_created[stage_i + 1] {
                        graph.add_edge(cur, next);
                    }
                }
            }

            // Queue the entry task (lowest unblocked stage)
            let entry_task = holder.tasks[start];
            if !entry_task.is_null()
                && let Some(n) = graph.nodes.get_mut(entry_task)
                && n.in_degree == 0
                && !n.in_queue
            {
                n.in_queue = true;
                queue.push(TaskHeapNode(
                    Self::calc_priority(
                        last_level,
                        order,
                        chunk_pos,
                        StagedChunkEnum::from(start as u8),
                    ),
                    entry_task,
                ));
            }
        }

        // If req_stage is already satisfied, dependency_task doesn't need to wait —
        // it was only blocked on `occupied` (handled above) and the stage itself is done.
        // Do NOT add an edge here: tasks[req_stage] is null (completed and dropped).
        if holder.current_stage >= req_stage {
            return newly_created;
        }

        // Wire req_stage task → dependency_task so dependency_task can't run until
        // this chunk reaches req_stage. tasks[req_stage] is guaranteed non-null here:
        // effective_target >= req_stage (we just set dependency_stage = req_stage) and
        // current_stage < req_stage, so the task was created in the loop above (or
        // already existed).
        let req_end = req_stage as u8 as usize;
        let ano_task = holder.tasks[req_end];
        debug_assert!(
            !ano_task.is_null(),
            "holder.tasks[req_stage] must not be null before adding edge"
        );
        graph.add_edge(ano_task, dependency_task);

        newly_created
    }

    fn is_task_ready(&self, pos: ChunkPos, stage: StagedChunkEnum) -> bool {
        use sculith_data::chunk::Biome;
        let radius = stage.get_read_radius();
        let mut sulfur = false;
        for dx in -radius..=radius {
            for dz in -radius..=radius {
                let Some(chunk) = self
                    .chunk_map
                    .get(&pos.add_raw(dx, dz))
                    .and_then(|h| h.chunk.as_ref())
                else {
                    return false;
                };
                if stage == StagedChunkEnum::Features
                    && !sulfur
                    && let Chunk::Proto(proto) = chunk
                {
                    // Feature selection includes the whole biome neighborhood.
                    sulfur = proto.flat_biome_map.contains(&Biome::SULFUR_CAVES.id);
                }
            }
        }
        if stage != StagedChunkEnum::Features {
            return true;
        }
        let center = self.order.single_center();
        if self.failed_reads.is_empty()
            && let Some(origin) = center
            && self.waiting_for_feature_origin(pos, origin)
        {
            return false;
        }
        !sulfur || !self.waiting_for_sulfur_neighbor(pos, center)
    }

    // A pool can make a neighboring pool's rim invalid. Exclusive cache
    // ownership prevents simultaneous writes, but the first Carvers worker
    // to finish must not choose which pool survives. Rank overlapping writers
    // before borrowing any chunks. No new tickets or dependency edges.
    fn waiting_for_sulfur_neighbor(&self, pos: ChunkPos, center: Option<ChunkPos>) -> bool {
        use StagedChunkEnum::Features;
        let rank = |p: ChunkPos| {
            // Keep the existing center -> side -> corner wreck order even if
            // a force ticket and the distance field disagree.
            let first = center.map_or(3, |c| {
                let (dx, dz) = (p.x.abs_diff(c.x), p.y.abs_diff(c.y));
                if dx <= 1 && dz <= 1 { dx + dz } else { 3 }
            });
            let level = self
                .last_level
                .get(&p)
                .copied()
                .unwrap_or(ChunkLoading::MAX_LEVEL);
            let side = self.order.feature_view.and_then(|v| v.side(p, level));
            (first, level, side, p.x, p.y)
        };
        let own = rank(pos);
        let overlap = 2 * Features.get_write_radius();
        for dx in -overlap..=overlap {
            for dz in -overlap..=overlap {
                let other = pos.add_raw(dx, dz);
                let Some(holder) = self.chunk_map.get(&other) else {
                    continue;
                };
                if holder.current_stage >= Features
                    || holder.target_stage.max(holder.dependency_stage) < Features
                    || rank(other) >= own
                {
                    continue;
                }
                let task = holder.tasks[Features as usize];
                if self.graph.nodes.get(task).is_some_and(|node| {
                    node.in_queue || node.in_degree != 0 || self.waiting_for_chunks.contains(&task)
                }) && !self.feature_waits_for_failed_read(other)
                {
                    return true;
                }
            }
        }
        false
    }

    fn feature_waits_for_failed_read(&self, origin: ChunkPos) -> bool {
        use StagedChunkEnum::{Features, Surface};

        if self.failed_reads.is_empty() {
            return false;
        }
        // Only the Carvers neighborhood and its Surface biome halo can
        // block this writer. An unrelated IO retry must not reorder pools.
        let radius = Features.get_direct_radius() + Surface.get_direct_radius();
        (-radius..=radius)
            .any(|x| (-radius..=radius).any(|z| self.failed_reads.contains(&origin.add_raw(x, z))))
    }

    // The first slice can determine a shared feature origin for every slice.
    // A heap tie-break cannot help when a side is ready before the requested
    // center. Park it before taking any chunks. Center Features needs only
    // Carvers from its neighbors and can never wait on itself.
    fn waiting_for_feature_origin(&self, pos: ChunkPos, center: ChunkPos) -> bool {
        use StagedChunkEnum::{Carvers, Features, Full};

        if pos == center || (self.running_task_count == 0 && self.queue.is_empty()) {
            return false;
        }
        let Some(owner) = self.chunk_map.get(&center) else {
            return false;
        };
        if owner.target_stage != Full || owner.current_stage > Features {
            return false;
        }
        let diagonal = center.x.abs_diff(pos.x) == 1 && center.y.abs_diff(pos.y) == 1;
        if owner.current_stage == Features && !diagonal {
            return false;
        }

        // A direct Features neighbor already has its Carvers data, including
        // references rebuilt on load. For a more distant slice do nothing
        // unless both references are actually present. Never lock a collector.
        let (Some(Chunk::Proto(anchor)), Some(Chunk::Proto(slice))) = (
            owner.chunk.as_ref(),
            self.chunk_map.get(&pos).and_then(|h| h.chunk.as_ref()),
        ) else {
            return false;
        };
        if owner.current_stage < Features {
            return self
                .graph
                .nodes
                .contains_key(owner.tasks[Features as usize])
                && slice.shares_feature_origin(anchor, None);
        }

        // Water can flow into a corner from either adjacent side. Both are
        // already in this corner's read area. Only yield to an existing side
        // task: it needs Carvers here, never Features, and cannot itself be
        // a corner of this request. No extra chunk, lock or edge is acquired.
        [
            ChunkPos::new(center.x, pos.y),
            ChunkPos::new(pos.x, center.y),
        ]
        .into_iter()
        .any(|side| {
            let Some(holder) = self.chunk_map.get(&side) else {
                return false;
            };
            let task = holder.tasks[Features as usize];
            holder.current_stage == Carvers
                && holder.target_stage.max(holder.dependency_stage) >= Features
                && self.graph.nodes.get(task).is_some_and(|node| {
                    !node.in_flight
                        && (node.in_queue
                            || node.in_degree != 0
                            || self.waiting_for_chunks.contains(&task))
                })
                && matches!(&holder.chunk, Some(Chunk::Proto(via))
                        if slice.shares_feature_origin(anchor, Some(via)))
        })
    }

    /// Re-queue parked tasks as soon as their data and request order allow.
    /// Must be called after every `receive_chunk` call.
    fn check_waiting_tasks(&mut self) {
        if self.waiting_for_chunks.is_empty() {
            return;
        }

        let mut now_ready: Vec<NodeKey> = Vec::new();
        let mut stale: Vec<NodeKey> = Vec::new();

        let waiting_keys: Vec<NodeKey> = self.waiting_for_chunks.iter().copied().collect();
        for node_key in waiting_keys {
            let Some(node) = self.graph.nodes.get(node_key) else {
                self.waiting_for_chunks.remove(&node_key);
                continue;
            };

            let Some(holder) = self.chunk_map.get(&node.pos) else {
                self.waiting_for_chunks.remove(&node_key);
                stale.push(node_key);
                continue;
            };

            let effective_target = holder.target_stage.max(holder.dependency_stage);
            if holder.current_stage >= node.stage
                || holder.tasks[node.stage as usize] != node_key
                || node.stage > effective_target
            {
                self.waiting_for_chunks.remove(&node_key);
                stale.push(node_key);
                continue;
            }

            if node.in_degree == 0 && self.is_task_ready(node.pos, node.stage) {
                self.waiting_for_chunks.remove(&node_key);
                now_ready.push(node_key);
            }
        }

        for node_key in stale {
            self.drop_node(node_key);
        }

        for node_key in now_ready {
            if let Some(n) = self.graph.nodes.get_mut(node_key)
                && n.in_degree == 0
                && !n.in_queue
            {
                n.in_queue = true;
                let priority = Self::calc_priority(&self.last_level, &self.order, n.pos, n.stage);
                self.queue.push(TaskHeapNode(priority, node_key));
            }
        }
    }

    #[expect(clippy::too_many_lines)]
    fn resort_work(&mut self, new_data: (Option<ScheduleChange>, Option<Vec<ChunkPos>>)) -> bool {
        if new_data.0.is_none() && new_data.1.is_none() {
            return false;
        }
        if let Some(high_priority) = new_data.1 {
            self.order.forced = high_priority;
            self.queue_dirty = true;
        }
        let Some(new_level) = new_data.0 else {
            return false;
        };
        new_level.1.apply(&mut self.last_level);
        self.queue_dirty = true;
        // A distance-only update has no dependency edges to rebuild.
        if new_level.0.is_empty() {
            return false;
        }
        let mut worklist: std::collections::VecDeque<(ChunkPos, StagedChunkEnum, NodeKey)> =
            std::collections::VecDeque::new();

        for (pos, (old_stage, new_stage)) in new_level.0 {
            debug_assert_ne!(old_stage, new_stage);
            debug_assert_eq!(
                new_stage,
                StagedChunkEnum::level_to_stage(
                    *self
                        .last_level
                        .get(&pos)
                        .unwrap_or(&ChunkLoading::MAX_LEVEL)
                )
            );
            let mut holder = self.chunk_map.remove(&pos).unwrap_or_default();
            debug_assert_eq!(holder.target_stage, old_stage);
            holder.target_stage = new_stage;
            if new_stage == StagedChunkEnum::Full && holder.current_stage != StagedChunkEnum::Full {
                self.order.consider(&self.last_level, pos);
            }

            // Effective target is what we actually need to schedule tasks up to.
            let effective_old = old_stage.max(holder.dependency_stage);
            let effective_new = new_stage.max(holder.dependency_stage);

            if effective_old > effective_new {
                for i in (effective_new.max(holder.current_stage) as usize + 1)
                    ..=(effective_old as usize)
                {
                    let task = &mut holder.tasks[i];
                    if !task.is_null() {
                        let is_in_flight = self.graph.nodes.get(*task).is_some_and(|n| n.in_flight);
                        if !is_in_flight {
                            self.waiting_for_chunks.remove(task);
                            self.drop_node(*task);
                            *task = NodeKey::null();
                        }
                    }
                }
                if new_stage == StagedChunkEnum::None {
                    if holder.dependency_stage != StagedChunkEnum::None {
                        let has_valid_task = self.graph.prune_edge_chain(&mut holder.occupied_by);
                        if !has_valid_task {
                            holder.dependency_stage = StagedChunkEnum::None;
                        }
                    }
                    if holder.dependency_stage == StagedChunkEnum::None {
                        self.unload_chunks.insert(pos);
                    }
                }
            } else {
                if old_stage == StagedChunkEnum::None {
                    self.unload_chunks.remove(&pos);
                    if holder.current_stage == StagedChunkEnum::Full && !holder.public {
                        holder.public = true;
                        match holder.chunk.as_ref().expect("chunk exists") {
                            Chunk::Level(chunk) => {
                                self.apply_lighting_override(chunk);
                                self.publish_chunk(pos, chunk.clone());
                                self.listener.process_new_chunk(pos, chunk);
                            }
                            Chunk::Proto(_) => panic!(),
                        }
                    }
                }
                for i in (effective_old.max(holder.current_stage) as u8 + 1)..=(effective_new as u8)
                {
                    let task = &mut holder.tasks[i as usize];
                    if task.is_null() {
                        *task = self.graph.nodes.insert(Node::new(pos, i.into()));
                        if !holder.occupied.is_null() {
                            self.graph.add_edge(holder.occupied, *task);
                        }
                    }
                    let task = *task;
                    if i > 1 {
                        let stage = StagedChunkEnum::from(i);
                        let dependency = stage.get_direct_dependencies();
                        let radius = stage.get_direct_radius();
                        self.unload_chunks.remove(&pos);
                        let req_stage = dependency[0];
                        let newly_created = Self::ensure_dependency_chain(
                            &mut self.graph,
                            &mut self.queue,
                            &self.last_level,
                            &self.order,
                            task,
                            pos,
                            &mut holder,
                            req_stage,
                        );
                        for (stage_i, &created) in newly_created.iter().enumerate() {
                            if created && stage_i > 1 {
                                let stage = StagedChunkEnum::from(stage_i as u8);
                                let dependency = stage.get_direct_dependencies();
                                let radius = stage.get_direct_radius();
                                let cur_task = holder.tasks[stage_i];
                                for r in 1..=(radius as u8) {
                                    let neighbor_req = dependency[r as usize];
                                    for &(ndx, ndz) in
                                        sculith_data::chunk_view_lut::get_chebyshev_ring(r)
                                    {
                                        let neighbor_pos = pos.add_raw(ndx as i32, ndz as i32);
                                        worklist.push_back((neighbor_pos, neighbor_req, cur_task));
                                    }
                                }
                            }
                        }

                        for r in 1..=(radius as u8) {
                            let req_stage = dependency[r as usize];
                            for &(dx, dz) in sculith_data::chunk_view_lut::get_chebyshev_ring(r) {
                                let new_pos = pos.add_raw(dx as i32, dz as i32);
                                self.unload_chunks.remove(&new_pos);
                                worklist.push_back((new_pos, req_stage, task));
                            }
                        }
                    }
                    let node = self.graph.nodes.get_mut(task).expect("node exists");
                    if node.in_degree == 0 && !node.in_queue {
                        node.in_queue = true;
                        self.queue.push(TaskHeapNode(
                            Self::calc_priority(&self.last_level, &self.order, pos, node.stage),
                            task,
                        ));
                    }
                }
            }
            self.store_scheduled_holder(pos, holder);
        }

        while let Some((pos, req_stage, dep_task)) = worklist.pop_front() {
            self.unload_chunks.remove(&pos);
            let mut holder = self.chunk_map.remove(&pos).unwrap_or_default();
            let newly_created = Self::ensure_dependency_chain(
                &mut self.graph,
                &mut self.queue,
                &self.last_level,
                &self.order,
                dep_task,
                pos,
                &mut holder,
                req_stage,
            );
            for (stage_i, &created) in newly_created.iter().enumerate() {
                if created && stage_i > 1 {
                    let stage = StagedChunkEnum::from(stage_i as u8);
                    let dependency = stage.get_direct_dependencies();
                    let radius = stage.get_direct_radius();
                    let cur_task = holder.tasks[stage_i];
                    for r in 1..=(radius as u8) {
                        let neighbor_req = dependency[r as usize];
                        for &(dx, dz) in sculith_data::chunk_view_lut::get_chebyshev_ring(r) {
                            let neighbor_pos = pos.add_raw(dx as i32, dz as i32);
                            worklist.push_back((neighbor_pos, neighbor_req, cur_task));
                        }
                    }
                }
            }
            self.store_scheduled_holder(pos, holder);
        }

        true
    }

    fn store_scheduled_holder(&mut self, pos: ChunkPos, holder: ChunkHolder) {
        if holder.dependency_stage > holder.target_stage
            || holder.target_stage == StagedChunkEnum::None
        {
            self.dependency_candidates.insert(pos);
        }
        self.chunk_map.insert(pos, holder);
    }

    // A view ticket is a Chebyshev distance field. One step out can only increase
    // its level by one, so every dependency inside the field is already covered
    // by that column's own target. Only surface generation reads past the last
    // ring. It needs biomes in the adjacent column, with no further neighbours.
    pub(super) fn dependency_limit(
        levels: &ChunkLevel,
        pos: ChunkPos,
        target: StagedChunkEnum,
    ) -> StagedChunkEnum {
        if target != StagedChunkEnum::None {
            return target;
        }
        if sculith_data::chunk_view_lut::get_chebyshev_ring(1)
            .iter()
            .any(|&(x, z)| levels.contains_key(&pos.add_raw(i32::from(x), i32::from(z))))
        {
            StagedChunkEnum::Biomes
        } else {
            StagedChunkEnum::None
        }
    }

    fn recompute_dependency_stages(&mut self) {
        let mut nodes_to_drop = Vec::new();
        for pos in &self.dependency_candidates {
            let Some(holder) = self.chunk_map.get_mut(pos) else {
                continue;
            };
            if holder.dependency_stage <= holder.target_stage {
                continue;
            }
            let new_dependency =
                Self::dependency_limit(&self.last_level, *pos, holder.target_stage);
            if new_dependency >= holder.dependency_stage {
                continue;
            }
            holder.dependency_stage = new_dependency;

            let effective_target = holder.target_stage.max(new_dependency);
            for (i, &task) in holder
                .tasks
                .iter()
                .enumerate()
                .skip(effective_target as usize + 1)
            {
                if !task.is_null() {
                    nodes_to_drop.push((*pos, i, task));
                }
            }
        }

        for (pos, index, task) in nodes_to_drop {
            if self
                .graph
                .nodes
                .get(task)
                .is_some_and(|node| node.in_flight)
            {
                continue;
            }
            self.waiting_for_chunks.remove(&task);
            self.drop_node(task);
            if let Some(holder) = self.chunk_map.get_mut(&pos) {
                holder.tasks[index] = NodeKey::null();
            }
        }

        if !self.queue_dirty {
            self.purge_dropped_queue_entries();
        }
    }

    /// Drop heap entries whose node has been cancelled. They are skipped when popped,
    /// but a saturated queue is never drained, so without this the heap keeps every
    /// cancelled task of every chunk the player has flown past and `sort_queue` gets
    /// slower on each level change.
    fn purge_dropped_queue_entries(&mut self) {
        if self.queue.is_empty() {
            return;
        }
        let graph = &self.graph;
        let tasks: Vec<_> = self
            .queue
            .drain()
            .filter(|task| graph.nodes.contains_key(task.1))
            .collect();
        self.queue = BinaryHeap::from(tasks);
    }

    fn garbage_collect_dependencies(&mut self) {
        self.recompute_dependency_stages();

        // Dropping one task may release a neighbour. Inspect edges only after
        // all cancelled tasks have left the graph.
        self.dependency_candidates.retain(|pos| {
            let Some(holder) = self.chunk_map.get_mut(pos) else {
                return false;
            };
            if holder.target_stage != StagedChunkEnum::None {
                return false;
            }
            if holder.dependency_stage != StagedChunkEnum::None {
                if self.graph.nodes.contains_key(holder.occupied)
                    || self.graph.prune_edge_chain(&mut holder.occupied_by)
                {
                    return true;
                }
                holder.dependency_stage = StagedChunkEnum::None;
            }
            if holder.current_stage != StagedChunkEnum::None
                || holder.chunk.is_some()
                || holder.public
            {
                self.unload_chunks.insert(*pos);
                return false;
            }
            if !holder.occupied.is_null() || holder.tasks.iter().any(|key| !key.is_null()) {
                self.unload_chunks.insert(*pos);
                return true;
            }
            self.graph.drop_edge_chain(holder.occupied_by);
            self.chunk_map.remove(pos);
            self.unload_chunks.remove(pos);
            false
        });
    }

    fn process_unload_queue(&mut self, level: &Level) {
        if self.unload_chunks.is_empty() {
            return;
        }

        let mut unload_chunks = HashSetType::default();
        swap(&mut unload_chunks, &mut self.unload_chunks);
        let mut chunks = Vec::with_capacity(unload_chunks.len());
        let mut custom_data = HashMapType::default();
        let portal = level.world_portal.load_full();
        for pos in unload_chunks {
            let Some(mut holder) = self.chunk_map.remove(&pos) else {
                continue;
            };
            if holder.target_stage != StagedChunkEnum::None
                || holder.dependency_stage != StagedChunkEnum::None
            {
                self.chunk_map.insert(pos, holder);
                continue;
            }
            if !holder.occupied.is_null() {
                self.chunk_map.insert(pos, holder);
                self.unload_chunks.insert(pos);
                continue;
            }
            if holder.public {
                if level.shut_down_chunk_system.load(Relaxed) {
                    self.unpublish_chunk(pos);
                } else if !level.try_unpublish_unused_chunk(pos) {
                    self.chunk_map.insert(pos, holder);
                    self.unload_chunks.insert(pos);
                    continue;
                }
                holder.public = false;
            }

            for task in holder.tasks {
                if !task.is_null() {
                    let is_in_flight = self.graph.nodes.get(task).is_some_and(|n| n.in_flight);
                    if !is_in_flight {
                        self.waiting_for_chunks.remove(&task);
                        self.drop_node(task);
                    }
                }
            }

            self.graph.drop_edge_chain(holder.occupied_by);
            holder.occupied_by = EdgeKey::null();

            let retained = self.proto_custom_data.remove(&pos);
            if let Some(tmp) = holder.chunk {
                match tmp {
                    Chunk::Level(chunk) => {
                        if let Some(portal) = portal.as_ref() {
                            portal.save_evicted_block_entities(pos, &chunk);
                        }
                        // Save chunk to disk if dirty
                        if chunk.is_dirty() {
                            chunks.push((pos, Chunk::Level(chunk)));
                        }
                    }
                    Chunk::Proto(proto) => {
                        if !matches!(proto.stage, StagedChunkEnum::Empty | StagedChunkEnum::None) {
                            if let Some(retained) = retained {
                                custom_data.insert(pos, retained);
                            }
                            chunks.push((pos, Chunk::Proto(proto)));
                        }
                    }
                }
            }
        }
        self.queue_chunk_writes(chunks, custom_data, Vec::new(), None);
    }

    fn save_all_chunk(&mut self, save_proto_chunk: bool, requests: Vec<SaveRequest>) {
        let mut chunks = Vec::with_capacity(self.chunk_map.len());
        let mut custom_data = HashMapType::default();

        for (pos, holder) in &mut self.chunk_map {
            if !requests.is_empty()
                && requests
                    .iter()
                    .all(|request| request.checkpoint_chunks.contains(pos))
            {
                continue;
            }
            if let Some(chunk) = &holder.chunk {
                let should_save = match chunk {
                    Chunk::Level(sync_chunk) => sync_chunk.is_dirty(),
                    Chunk::Proto(proto) => {
                        save_proto_chunk
                            && !matches!(
                                proto.stage,
                                crate::chunk_system::chunk_state::StagedChunkEnum::Empty
                                    | crate::chunk_system::chunk_state::StagedChunkEnum::None
                            )
                    }
                };

                if should_save {
                    let chunk_to_save = match chunk {
                        Chunk::Level(sync_chunk) => Chunk::Level(sync_chunk.clone()),
                        Chunk::Proto(_) => {
                            if let Some(retained) = self.proto_custom_data.remove(pos) {
                                custom_data.insert(*pos, retained);
                            }
                            holder.chunk.take().expect("proto chunk exists")
                        }
                    };
                    chunks.push((*pos, chunk_to_save));
                }
            }
        }

        if !chunks.is_empty() {
            info!(
                "Saving {} chunks (collected from {} holders)...",
                chunks.len(),
                self.chunk_map.len()
            );
        }

        let clock = requests.iter().rev().find_map(|request| request.clock);
        self.queue_chunk_writes(
            chunks,
            custom_data,
            requests
                .into_iter()
                .filter_map(|request| request.completion)
                .collect(),
            clock,
        );
    }

    fn queue_chunk_writes(
        &self,
        chunks: Vec<(ChunkPos, Chunk)>,
        custom_data: HashMapType<ChunkPos, Box<NbtCompound>>,
        completions: Vec<SaveCompletion>,
        clock: Option<crate::world_info::clock::WorldClockSnapshot>,
    ) {
        if chunks.is_empty() && completions.is_empty() && clock.is_none() {
            return;
        }

        let mut data = self
            .io_lock
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for (pos, _) in &chunks {
            *data.entry(*pos).or_insert(0) += 1;
        }
        drop(data);

        if self
            .io_write
            .blocking_send(ChunkWriteBatch {
                chunks,
                custom_data,
                completions,
                clock,
            })
            .is_err()
        {
            error!("Failed to send chunks to io write thread");
        }
    }

    fn drop_node(&mut self, node: NodeKey) {
        let Some(old) = self.graph.nodes.remove(node) else {
            return;
        };
        let mut edge = old.edge;
        while !edge.is_null() {
            let cur = self.graph.edges.remove(edge).expect("edge exists");
            if let Some(node) = self.graph.nodes.get_mut(cur.to) {
                debug_assert!(node.in_degree >= 1);
                node.in_degree -= 1;
                if node.in_degree == 0 && !node.in_queue {
                    self.queue.push(TaskHeapNode(
                        Self::calc_priority(&self.last_level, &self.order, node.pos, node.stage),
                        cur.to,
                    ));
                    node.in_queue = true;
                }
            }
            edge = cur.next;
        }
    }

    fn drop_satisfied_tasks(&mut self, holder: &mut ChunkHolder, stage: StagedChunkEnum) {
        // A neighboring generation cache may already have advanced this holder past the
        // returning task's stage. Drop every scheduled task satisfied by the returned data,
        // including that task's stale in-flight node.
        for task in &mut holder.tasks[(StagedChunkEnum::None as usize + 1)..=(stage as usize)] {
            if !task.is_null() {
                self.waiting_for_chunks.remove(task);
                self.drop_node(*task);
                *task = NodeKey::null();
            }
        }
    }

    /// Fail only requests that actually depend on unreadable terrain. A neighbour
    /// still loading its own full column can finish without running generation.
    fn fail_read_waiters(&self) {
        let mut blocked = self.failed_reads.clone();
        let mut seen = HashSetType::default();
        let mut pending: Vec<_> = blocked
            .iter()
            .filter_map(|p| self.chunk_map.get(p).map(|holder| holder.occupied))
            .collect();
        while let Some(key) = pending.pop() {
            if !seen.insert(key) {
                continue;
            }
            let Some(node) = self.graph.nodes.get(key) else {
                continue;
            };
            if node.stage == StagedChunkEnum::Full
                && self.chunk_map.get(&node.pos).is_some_and(|holder| {
                    holder.current_stage != StagedChunkEnum::None
                        && holder.current_stage != StagedChunkEnum::Full
                })
            {
                blocked.insert(node.pos);
            }
            let mut edge = node.edge;
            while let Some(link) = self.graph.edges.get(edge) {
                pending.push(link.to);
                edge = link.next;
            }
        }
        self.listener.fail_loads(&blocked);
    }

    /// Run on the one-second maintenance pass. Dropping the temporary IO
    /// owner makes the original Empty task ready, with its outgoing edges
    /// still in place. Generation cannot begin until that task succeeds.
    fn retry_failed_reads(&mut self) {
        if self.failed_reads.is_empty() {
            return;
        }
        self.fail_read_waiters();
        for pos in std::mem::take(&mut self.failed_reads) {
            let Some(mut holder) = self.chunk_map.remove(&pos) else {
                continue;
            };
            let slot = &mut holder.tasks[StagedChunkEnum::Empty as usize];
            if holder.target_stage.max(holder.dependency_stage) == StagedChunkEnum::None {
                self.drop_node(*slot);
                *slot = NodeKey::null();
            } else if let Some(node) = self.graph.nodes.get_mut(*slot) {
                node.in_flight = false;
            }
            self.drop_node(holder.occupied);
            holder.occupied = NodeKey::null();
            self.store_scheduled_holder(pos, holder);
        }
    }

    #[expect(clippy::too_many_lines)]
    fn receive_chunk(&mut self, completion: ChunkCompletion) {
        let ChunkCompletion {
            position: pos,
            result,
            custom_data,
        } = completion;
        match result {
            RecvChunk::ReadFailure(reason) => {
                error!("Cannot load terrain at {pos:?}, preserving the saved chunk: {reason}");
                self.failed_reads.insert(pos);
            }
            RecvChunk::IO(chunk) => {
                let mut holder = self.chunk_map.remove(&pos).expect("holder exists");
                if holder.chunk.is_some() {
                    warn!(
                        "receive_chunk(IO): holder already has chunk at {:?}; replacing",
                        pos
                    );
                }
                debug_assert_eq!(holder.current_stage, StagedChunkEnum::None);

                let stage = StagedChunkEnum::from(chunk.get_stage_id());
                self.drop_satisfied_tasks(&mut holder, stage);
                holder.current_stage = stage;
                debug_assert!(self.graph.nodes.contains_key(holder.occupied));
                self.drop_node(holder.occupied);
                holder.occupied = NodeKey::null();

                if let Some(custom_data) = custom_data {
                    self.proto_custom_data.insert(pos, custom_data);
                } else {
                    self.proto_custom_data.remove(&pos);
                }
                match &chunk {
                    Chunk::Level(data) => {
                        self.apply_lighting_override(data);
                        let result = self.publish_chunk(pos, data.clone());
                        if result.is_some() {
                            warn!(
                                "receive_chunk(IO): replacing existing public chunk at {:?}",
                                pos
                            );
                        }
                        holder.public = true;
                        trace!(
                            "Notifying players: chunk {:?} loaded from disk (Full status)",
                            pos
                        );
                        self.listener.process_new_chunk(pos, data);
                    }
                    Chunk::Proto(_) => {
                        if holder.public {
                            debug!(
                                "Chunk {:?} downgraded to Proto for relighting, marking as non-public",
                                pos
                            );
                            self.unpublish_chunk(pos);
                            holder.public = false;
                        }
                    }
                }
                holder.chunk = Some(chunk);
                self.chunk_map.insert(pos, holder);

                // A new chunk arrived — unblock any waiting generation tasks
                self.check_waiting_tasks();
            }
            RecvChunk::Generation(data) => {
                let mut dx = 0;
                let mut dy = 0;
                for chunk in data.chunks {
                    let new_pos = ChunkPos::new(data.x + dx, data.z + dy);
                    match chunk {
                        Chunk::Level(chunk) => {
                            let mut holder =
                                self.chunk_map.remove(&new_pos).expect("holder exists");
                            if let Some(custom_data) = self.proto_custom_data.remove(&new_pos) {
                                restore_chunk_custom_data(&chunk, *custom_data);
                            }
                            let stage = StagedChunkEnum::Full;
                            if new_pos == pos {
                                if holder.current_stage != StagedChunkEnum::Spawn {
                                    warn!(
                                        "receive_chunk(Level): holder at {:?} for pos {:?} expected {:?}; aligning",
                                        holder.current_stage,
                                        new_pos,
                                        StagedChunkEnum::Spawn
                                    );
                                    holder.current_stage = StagedChunkEnum::Spawn;
                                }
                                self.drop_satisfied_tasks(&mut holder, stage);
                                if self.graph.nodes.contains_key(holder.occupied) {
                                    self.drop_node(holder.occupied);
                                }
                                holder.current_stage = stage;

                                let was_public = holder.public;
                                self.apply_lighting_override(&chunk);
                                let public_chunk = chunk.clone();
                                if was_public {
                                    self.publish_chunk(new_pos, public_chunk);
                                    info!(
                                        "Notifying players: regenerated chunk at {:?} (was already public)",
                                        new_pos
                                    );
                                    self.listener.process_new_chunk(new_pos, &chunk);
                                    holder.chunk = Some(Chunk::Level(chunk));
                                } else {
                                    holder.chunk = Some(Chunk::Level(chunk));
                                    let result = self.publish_chunk(new_pos, public_chunk);
                                    holder.public = true;
                                    if result.is_some() {
                                        warn!(
                                            "public_chunk_map.insert returned existing chunk for {new_pos:?}"
                                        );
                                    }
                                    if let Some(pc) = self.public_chunk_map.get(&new_pos) {
                                        trace!(
                                            "Notifying players: new chunk at {:?} (generation complete)",
                                            new_pos
                                        );
                                        self.listener.process_new_chunk(new_pos, &pc);
                                    } else {
                                        error!(
                                            "CRITICAL: Failed to retrieve chunk {:?} from public_chunk_map immediately after insert!",
                                            new_pos
                                        );
                                    }
                                }
                            } else {
                                self.drop_satisfied_tasks(&mut holder, stage);
                                holder.current_stage = stage;
                                holder.chunk = Some(Chunk::Level(chunk));
                            }

                            if !holder.occupied.is_null()
                                && self.graph.nodes.contains_key(holder.occupied)
                            {
                                self.drop_node(holder.occupied);
                            }
                            holder.occupied = NodeKey::null();

                            self.chunk_map.insert(new_pos, holder);
                        }
                        Chunk::Proto(chunk) => {
                            let mut holder =
                                self.chunk_map.remove(&new_pos).expect("holder exists");

                            let stage = StagedChunkEnum::from(chunk.stage_id());
                            self.drop_satisfied_tasks(&mut holder, stage);

                            if new_pos == pos {
                                debug_assert_ne!(holder.current_stage, StagedChunkEnum::None);
                                if self.graph.nodes.contains_key(holder.occupied) {
                                    self.drop_node(holder.occupied);
                                }
                                holder.current_stage = stage;
                            } else {
                                if holder.current_stage < stage {
                                    holder.current_stage = stage;
                                }
                                if !holder.occupied.is_null()
                                    && self.graph.nodes.contains_key(holder.occupied)
                                {
                                    self.drop_node(holder.occupied);
                                }
                            }

                            holder.occupied = NodeKey::null();
                            holder.chunk = Some(Chunk::Proto(chunk));
                            self.chunk_map.insert(new_pos, holder);
                        }
                    }
                    dy += 1;
                    if dy == data.size {
                        dy = 0;
                        dx += 1;
                    }
                }

                // Neighbor chunks returned to holders — unblock waiting tasks
                self.check_waiting_tasks();
                self.running_gen_count -= 1;
            }
            RecvChunk::GenerationFailure {
                pos: fail_pos,
                stage,
                error,
            } => {
                if stage != StagedChunkEnum::Empty {
                    self.running_gen_count -= 1;
                }
                error!(
                    "Received generation failure notification for chunk {:?} at stage {:?}: {}",
                    fail_pos, stage, error
                );

                self.proto_custom_data.remove(&pos);
                if let Some(mut holder) = self.chunk_map.remove(&pos) {
                    let target_stage = holder.target_stage;

                    if !holder.occupied.is_null() {
                        if self.graph.nodes.contains_key(holder.occupied) {
                            self.drop_node(holder.occupied);
                        }
                        holder.occupied = NodeKey::null();
                    }

                    for i in 0..holder.tasks.len() {
                        if !holder.tasks[i].is_null() {
                            self.waiting_for_chunks.remove(&holder.tasks[i]);
                            self.drop_node(holder.tasks[i]);
                            holder.tasks[i] = NodeKey::null();
                        }
                    }

                    holder.current_stage = StagedChunkEnum::None;
                    holder.dependency_stage = StagedChunkEnum::None;
                    holder.chunk = None;

                    for i in (StagedChunkEnum::None as usize + 1)..=(target_stage as usize) {
                        let stage_enum = StagedChunkEnum::from(i as u8);
                        let task_node = Node::new(pos, stage_enum);
                        holder.tasks[i] = self.graph.nodes.insert(task_node);

                        if i > (StagedChunkEnum::None as usize + 1) {
                            self.graph.add_edge(holder.tasks[i - 1], holder.tasks[i]);
                        }
                    }

                    if target_stage > StagedChunkEnum::None {
                        let first_task = holder.tasks[StagedChunkEnum::None as usize + 1];
                        if let Some(node) = self.graph.nodes.get_mut(first_task) {
                            node.in_queue = true;
                        }
                        let mut priority = Self::calc_priority(
                            &self.last_level,
                            &self.order,
                            pos,
                            StagedChunkEnum::from(1),
                        );
                        priority.eff_level = priority.eff_level.saturating_sub(50);
                        self.queue.push(TaskHeapNode(priority, first_task));
                    }

                    self.store_scheduled_holder(pos, holder);

                    warn!(
                        "Chunk {:?} reset to None and re-queued for regeneration (target: {:?})",
                        pos, target_stage
                    );
                } else {
                    error!("Failed to find holder for failed chunk {:?}", pos);
                }
            }
        }
        self.running_task_count -= 1;
    }

    fn apply_ticket_changes(
        &mut self,
        changes: (Option<ScheduleChange>, Option<Vec<ChunkPos>>),
    ) -> Instant {
        let started = Instant::now();
        if self.resort_work(changes) {
            self.garbage_collect_dependencies();
        }
        self.queue_dirty |= self.order.advance(&self.chunk_map, self.queue_dirty);
        if !self.queue_dirty {
            return started;
        }
        self.order
            .refresh_feature_view(&self.last_level, &self.chunk_map);
        // A force-ticket cancellation alone can release a parked slice.
        self.check_waiting_tasks();
        self.sort_queue();
        self.queue_dirty = false;
        let finished = Instant::now();
        // While workers have work, give dispatch time proportional to the last
        // rebuild. The channel merges moves until the next poll. Cap the extra
        // delay at two normal ticks and never delay a wake from idle.
        finished
            + (finished - started)
                .saturating_mul(2)
                .min(Duration::from_millis(100))
    }

    #[expect(clippy::too_many_lines)]
    fn work(mut self, level: &Arc<Level>) {
        debug!(
            "schedule thread start id: {:?} name: {}",
            thread::current().id(),
            thread::current().name().unwrap_or("unknown")
        );
        let mut refresh_at = Instant::now();
        loop {
            if level.should_unload.swap(false, Relaxed) {
                self.garbage_collect_dependencies();
                self.process_unload_queue(level);
            }
            if level.should_save.swap(false, Acquire) {
                let completions =
                    std::iter::from_fn(|| self.manual_saves.try_recv().ok()).collect();
                self.save_all_chunk(false, completions);
            }
            if level.shut_down_chunk_system.load(Relaxed) {
                info!("Saving chunks before shutdown...");
                self.garbage_collect_dependencies();
                self.process_unload_queue(level);
                self.save_all_chunk(true, Vec::new());
                break;
            }

            if Instant::now() >= refresh_at
                || (self.queue.is_empty() && self.running_task_count == 0)
            {
                refresh_at = self.apply_ticket_changes(self.send_level.changes());
            }

            // Process unload queue periodically (every 1 second) to batch writes together
            // and act as a brief memory cache if a player walks back into the chunk.
            // This must run even when the queue is empty: `garbage_collect_dependencies`
            // is what puts stale dependency holders into the queue in the first place.
            if self.last_unload.elapsed() >= Duration::from_secs(1) {
                self.retry_failed_reads();
                self.garbage_collect_dependencies();
                self.process_unload_queue(level);
                self.check_waiting_tasks();
                self.last_unload = Instant::now();
            }

            // 2. Process all pending chunk results from workers
            while let Ok(completion) = self.recv_chunk.try_recv() {
                self.receive_chunk(completion);
            }

            // Refill the workers from one stable priority order. Rebuilding the
            // entire dependency graph on each completion can leave all workers
            // idle when players in many different regions cross chunk borders.
            // Bound each pass even if generation runs inline on this thread.
            let mut io_batch = Vec::with_capacity(16);
            'out2: for _ in 0..64 {
                while let Ok(completion) = self.recv_chunk.try_recv() {
                    self.receive_chunk(completion);
                }

                let Some(task) = self.queue.pop() else {
                    break 'out2;
                };

                if level.shut_down_chunk_system.load(Relaxed) {
                    self.queue.push(task);
                    info!("Shutdown detected during task processing, saving chunks...");
                    self.save_all_chunk(true, Vec::new());
                    break 'out2;
                }

                // Cap total in-flight (CPU + IO) tasks so IO reads remain bounded while not
                // starving the CPU generation pool.
                if self.running_task_count >= self.max_in_flight + 64 {
                    self.queue.push(task);
                    break 'out2;
                }

                if let Some(node) = self.graph.nodes.get_mut(task.1) {
                    node.in_queue = false;
                    if node.in_degree != 0 {
                        continue;
                    }
                    if node.stage != StagedChunkEnum::Empty
                        && self.running_gen_count >= self.max_in_flight
                    {
                        node.in_queue = true;
                        self.queue.push(task);
                        break 'out2;
                    }
                    node.in_flight = true;
                    let node = node.clone();

                    // A chunk can be advanced as part of a neighboring task's write cache.
                    // In that case its queued node may survive even though the returned
                    // ProtoChunk has already reached this stage. Dispatching the stale node
                    // would run the same stage twice and trip ProtoChunk's stage invariant.
                    let actual_stage = self
                        .chunk_map
                        .get(&node.pos)
                        .and_then(|holder| holder.chunk.as_ref())
                        .map(Chunk::get_stage_id);
                    if actual_stage.is_some_and(|stage| stage >= node.stage as u8) {
                        if let Some(holder) = self.chunk_map.get_mut(&node.pos) {
                            holder.current_stage = holder
                                .current_stage
                                .max(StagedChunkEnum::from(actual_stage.expect("checked above")));
                            let task_slot = &mut holder.tasks[node.stage as usize];
                            if *task_slot == task.1 {
                                *task_slot = NodeKey::null();
                            }
                        }
                        self.waiting_for_chunks.remove(&task.1);
                        self.drop_node(task.1);
                        continue;
                    }

                    // Cancel/drop task if chunk is out of range or no longer needed by any target/dependency
                    let effective_target = self
                        .chunk_map
                        .get(&node.pos)
                        .map_or(StagedChunkEnum::None, |h| {
                            h.target_stage.max(h.dependency_stage)
                        });

                    if node.stage > effective_target {
                        if let Some(holder) = self.chunk_map.get_mut(&node.pos) {
                            let task_slot = &mut holder.tasks[node.stage as usize];
                            if *task_slot == task.1 {
                                *task_slot = NodeKey::null();
                            }
                        }
                        self.waiting_for_chunks.remove(&task.1);
                        self.drop_node(task.1);
                        continue;
                    }

                    if node.stage == StagedChunkEnum::Empty {
                        self.running_task_count += 1;
                        let holder = self.chunk_map.get_mut(&node.pos).expect("holder exists");
                        debug_assert!(holder.occupied.is_null());
                        debug_assert_eq!(holder.current_stage, StagedChunkEnum::None);
                        let occupy = self.graph.nodes.insert(Node::new(
                            ChunkPos::new(i32::MAX, i32::MAX),
                            StagedChunkEnum::None,
                        ));
                        let effective_target = holder.target_stage.max(holder.dependency_stage);
                        for &task in &holder.tasks
                            [(holder.current_stage as usize + 1)..=(effective_target as usize)]
                        {
                            self.graph.add_edge(occupy, task);
                        }
                        holder.occupied = occupy;

                        io_batch.push(node.pos);
                        if io_batch.len() >= 4
                            && self
                                .io_read
                                .blocking_send(std::mem::take(&mut io_batch))
                                .is_err()
                        {
                            info!("IO read thread closed, saving remaining chunks...");
                            self.save_all_chunk(true, Vec::new());
                            break 'out2;
                        }
                    } else {
                        // Send any pending IO batch before starting generation
                        if !io_batch.is_empty()
                            && self
                                .io_read
                                .blocking_send(std::mem::take(&mut io_batch))
                                .is_err()
                        {
                            info!("IO read thread closed, saving remaining chunks...");
                            self.save_all_chunk(true, Vec::new());
                            break 'out2;
                        }

                        let write_radius = node.stage.get_write_radius();

                        // Pre-validate that every chunk in the read area has its data present
                        // before we snapshot neighbors or swap the write area out.
                        if !self.is_task_ready(node.pos, node.stage) {
                            if let Some(n) = self.graph.nodes.get_mut(task.1) {
                                n.in_queue = false;
                                n.in_flight = false;
                            }
                            self.waiting_for_chunks.insert(task.1);
                            continue;
                        }

                        let mut cache = Cache::new(
                            node.pos.x - write_radius,
                            node.pos.y - write_radius,
                            write_radius << 1 | 1,
                        );

                        if node.stage == StagedChunkEnum::Surface {
                            let mut neighborhood =
                                SurfaceBiomeNeighborhood::new(node.pos.x, node.pos.y);
                            for dx in -1..=1 {
                                for dz in -1..=1 {
                                    let holder = self
                                        .chunk_map
                                        .get(&node.pos.add_raw(dx, dz))
                                        .expect("surface biome dependency holder exists");
                                    let chunk = holder
                                        .chunk
                                        .as_ref()
                                        .expect("surface biome dependency is available");
                                    assert!(
                                        neighborhood.push_chunk(chunk),
                                        "surface biome dependency has an incomplete palette"
                                    );
                                }
                            }
                            cache.set_surface_biomes(neighborhood);
                        }

                        let occupy = self.graph.nodes.insert(Node::new(
                            ChunkPos::new(i32::MAX, i32::MAX),
                            StagedChunkEnum::None,
                        ));

                        for dx in -write_radius..=write_radius {
                            for dy in -write_radius..=write_radius {
                                let new_pos = node.pos.add_raw(dx, dy);
                                let holder =
                                    self.chunk_map.get_mut(&new_pos).expect("holder exists");
                                let mut tmp = None;
                                swap(&mut tmp, &mut holder.chunk);
                                let Some(tmp) = tmp else {
                                    panic!(
                                        "Missing chunk for position {:?} while processing generation task for {:?} stage {:?}",
                                        new_pos, node.pos, node.stage
                                    )
                                };
                                match tmp {
                                    Chunk::Level(chunk) => {
                                        cache.chunks.push(Chunk::Level(chunk));
                                    }
                                    Chunk::Proto(chunk) => {
                                        cache.chunks.push(Chunk::Proto(chunk));
                                    }
                                }

                                debug_assert!(holder.occupied.is_null());

                                let mut cur_edge = holder.occupied_by;
                                let mut prev_edge = EdgeKey::null();
                                let mut change_head = None;
                                while !cur_edge.is_null() {
                                    let edge = self.graph.edges.get(cur_edge).expect("edge exists");
                                    if self.graph.nodes.contains_key(edge.to) {
                                        prev_edge = cur_edge;
                                        cur_edge = edge.next;
                                        self.graph.add_edge(occupy, edge.to);
                                    } else {
                                        let next = edge.next;
                                        self.graph.edges.remove(cur_edge);
                                        cur_edge = next;
                                        if prev_edge.is_null() {
                                            change_head = Some(next);
                                        } else {
                                            self.graph
                                                .edges
                                                .get_mut(prev_edge)
                                                .expect("edge exists")
                                                .next = next;
                                        }
                                    }
                                }
                                if let Some(next) = change_head {
                                    holder.occupied_by = next;
                                }

                                holder.occupied = occupy;
                            }
                        }

                        self.running_task_count += 1;
                        self.running_gen_count += 1;
                        let pos = node.pos;
                        let stage = node.stage;
                        let send_chunk = self.send_chunk.clone();
                        let level = level.clone();

                        let generate = move || {
                            let result = crate::chunk_system::worker_logic::run_generation(
                                pos, cache, stage, &level,
                            );
                            let _ = send_chunk.send(ChunkCompletion {
                                position: pos,
                                result,
                                custom_data: None,
                            });
                        };
                        if let Some(pool) = &self.generation_pool {
                            pool.spawn(generate);
                        } else {
                            generate();
                        }
                    }
                }
            }

            // Flush any remaining IO batch
            if !io_batch.is_empty()
                && self
                    .io_read
                    .blocking_send(std::mem::take(&mut io_batch))
                    .is_err()
            {
                info!("IO read thread closed, saving remaining chunks...");
                self.save_all_chunk(true, Vec::new());
            }

            if self.queue.is_empty() && self.running_task_count == 0 {
                self.check_waiting_tasks();
                if self.queue.is_empty() {
                    let restored = Self::restore_ready_tasks(
                        &mut self.graph,
                        &mut self.queue,
                        &self.chunk_map,
                        &self.last_level,
                        &self.order,
                        &self.waiting_for_chunks,
                    );
                    if restored > 0 {
                        debug!(
                            "Restored {restored} stranded ready chunk tasks to generation queue"
                        );
                    }
                }
                if self.queue.is_empty() {
                    debug_assert!(!self.failed_reads.is_empty() || self.debug_check());
                    refresh_at = self.apply_ticket_changes(self.send_level.wait_for_changes(level));
                }
            } else if self.queue.is_empty()
                || self.running_gen_count >= self.max_in_flight
                || self.running_task_count >= self.max_in_flight + 64
            {
                // A timeout gives saves, shutdown and ticket changes a turn.
                match self.recv_chunk.recv_timeout(Duration::from_millis(5)) {
                    Ok(completion) => self.receive_chunk(completion),
                    Err(crossbeam::channel::RecvTimeoutError::Timeout) => {}
                    Err(crossbeam::channel::RecvTimeoutError::Disconnected) => break,
                }
            }
        }
        info!(
            "schedule: waiting for {} generation tasks to finish",
            self.running_task_count
        );
        let mut wait_iterations = 0;
        let max_wait_iterations = 100; // 5 seconds max wait
        while self.running_task_count > 0 && wait_iterations < max_wait_iterations {
            if let Ok(completion) = self.recv_chunk.try_recv() {
                self.receive_chunk(completion);
                wait_iterations = 0;
            } else {
                wait_iterations += 1;
                if wait_iterations % 20 == 0 {
                    warn!(
                        "Still waiting for {} tasks to complete (waited {}ms)",
                        self.running_task_count,
                        wait_iterations * 50
                    );
                }
                thread::sleep(Duration::from_millis(50));
            }
        }

        if self.running_task_count > 0 {
            warn!(
                "Cancelling {} in-flight generation tasks",
                self.running_task_count
            );
            let mut nodes_to_drop = Vec::new();

            for holder in self.chunk_map.values_mut() {
                for task in &mut holder.tasks {
                    if !task.is_null() {
                        self.waiting_for_chunks.remove(task);
                        nodes_to_drop.push(*task);
                        *task = NodeKey::null();
                    }
                }

                if !holder.occupied.is_null()
                    && let Some(node) = self.graph.nodes.get(holder.occupied)
                    && node.pos.x == i32::MAX
                    && node.pos.y == i32::MAX
                {
                    nodes_to_drop.push(holder.occupied);
                    holder.occupied = NodeKey::null();
                }

                self.graph.drop_edge_chain(holder.occupied_by);
                holder.occupied_by = EdgeKey::null();
            }

            for node_key in nodes_to_drop {
                self.drop_node(node_key);
            }

            self.running_task_count = 0;
            self.running_gen_count = 0;
        }

        drop(self.io_write);

        let unreleased_count = self.graph.nodes.len();
        if unreleased_count > 0 {
            warn!(
                "Cleaning up {} unreleased nodes from incomplete tasks",
                unreleased_count
            );
        }
        self.graph.edges.clear();
    }

    fn debug_check(&self) -> bool {
        if !self.graph.nodes.is_empty() {
            for (key, value) in &self.graph.nodes {
                error!("unrelease node {key:?}: {value:?}");
            }
            panic!("nodes count error");
        }
        for (pos, holder) in &self.chunk_map {
            for i in &holder.tasks {
                debug_assert!(i.is_null());
            }
            debug_assert_eq!(
                holder.target_stage,
                StagedChunkEnum::level_to_stage(
                    *self.last_level.get(pos).unwrap_or(&ChunkLoading::MAX_LEVEL)
                )
            );
            let effective = holder.target_stage.max(holder.dependency_stage);
            debug_assert!(holder.current_stage >= effective);
            debug_assert!(holder.occupied.is_null());
            if holder.current_stage != StagedChunkEnum::None {
                debug_assert_eq!(
                    holder.chunk.as_ref().expect("chunk exists").get_stage_id(),
                    holder.current_stage as u8
                );
            }
        }
        true
    }
}
