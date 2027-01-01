use bytes::Bytes;
use rayon::prelude::*;
use rustc_hash::{FxHashMap, FxHashSet};
use std::collections::VecDeque;
use std::num::NonZero;
use std::sync::{
    Arc, Mutex, PoisonError, Weak,
    atomic::{AtomicUsize, Ordering::Relaxed},
};
use std::time::Instant;
use tracing::warn;

use crate::net::java::chunk_data::{CChunkData, biomes::BiomeRegistry};
use sculith_data::chunk_view_lut::MAX_VIEW_DISTANCE;
#[cfg(test)]
use sculith_data::packet::CURRENT_MC_VERSION;
use sculith_protocol::codec::var_int::VarInt;
use sculith_protocol::java::client::play::{CChunkBatchEnd, CChunkBatchStart, CUnloadChunk};
use sculith_protocol::ser::NetworkWriteExt;
use sculith_protocol::{ConnectionState, MAX_PACKET_DATA_SIZE, MultiVersionJavaPacket};
use sculith_util::math::vector2::Vector2;
use sculith_util::shard_map::ShardMap;
use sculith_util::version::JavaMinecraftVersion;
use sculith_world::chunk::ChunkData;
use sculith_world::cylindrical_chunk_iterator::Cylindrical;
use sculith_world::level::{Level, SyncChunk};

use crate::net::{ClientPlatform, bedrock::chunk_delivery::TerrainLoads, java::JavaClient};

const MIN_CHUNKS_PER_TICK: f32 = 0.01;
const MAX_CHUNKS_PER_TICK: f32 = 64.0;
const INITIAL_CHUNKS_PER_TICK: f32 = 9.0;
const BEDROCK_SPAWN_COLUMNS: usize = 5;
const MAX_CONCURRENT_BATCHES: u16 = 10;
/// Encode attempts per chunk before a Bedrock dispatch is given up on.
const MAX_ENCODE_ATTEMPTS: u8 = 3;
/// Ticks a chunk cancelled by `ChunkSend` waits before it is offered again.
const CANCELLED_RETRY_TICKS: u64 = 20;

pub(crate) fn terrain_trace_start() -> Option<Instant> {
    tracing::enabled!(target: "sculith::terrain", tracing::Level::TRACE).then(Instant::now)
}

pub struct PreparedChunk {
    pub position: Vector2<i32>,
    pub chunk: SyncChunk,
}

/// A committed Bedrock chunk plus the token identifying this dispatch of it.
pub struct DispatchedChunk {
    pub position: Vector2<i32>,
    pub chunk: SyncChunk,
    pub delivery_token: u64,
}

/// Why a committed Bedrock chunk did not reach the client.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum DeliveryFailure {
    /// Cancelled `ChunkSend` -> parked, offered again after `CANCELLED_RETRY_TICKS`.
    Cancelled,
    /// Not queued for a passing reason (player not set, closed connection) -> retried.
    Deferred,
    /// Failed to encode -> retried up to `MAX_ENCODE_ATTEMPTS` times.
    Unencodable,
}

/// Result of a client's `send_chunks`, the same for Java and Bedrock.
#[derive(Default)]
pub struct ChunkSendOutcome {
    pub sent: Vec<Vector2<i32>>,
    pub failed: Vec<(Vector2<i32>, DeliveryFailure)>,
}

impl ChunkSendOutcome {
    /// A chunk with no reported outcome was never attempted -> deferred.
    #[must_use]
    pub fn failure(&self, pos: Vector2<i32>) -> DeliveryFailure {
        self.failed
            .iter()
            .find(|(failed, _)| *failed == pos)
            .map_or(DeliveryFailure::Deferred, |&(_, failure)| failure)
    }

    /// Marks every chunk a `ChunkSend` handler filtered out of `chunks` as cancelled.
    pub fn record_cancelled(&mut self, chunks: &[SyncChunk], valid: &[SyncChunk]) {
        self.failed.extend(
            chunks
                .iter()
                .filter(|chunk| !valid.iter().any(|kept| Arc::ptr_eq(kept, chunk)))
                .map(|chunk| (Vector2::new(chunk.x, chunk.z), DeliveryFailure::Cancelled)),
        );
    }
}

pub struct PreparedBatch {
    pub chunks: Vec<PreparedChunk>,
    pub epoch_snapshot: u32,
    /// The negotiated version fixes both batch framing and block palette IDs.
    pub target_version: JavaMinecraftVersion,
}

#[derive(Clone)]
pub struct EncodedChunk {
    version: JavaMinecraftVersion,
    biomes: BiomeRegistry,
    pub position: Vector2<i32>,
    pub payload: Bytes,
    pub chunk_ref: Weak<ChunkData>,
    terrain_revision: (u64, u64),
    block_actor_revision: u64,
}

impl EncodedChunk {
    fn encode(
        candidate: &PreparedChunk,
        version: JavaMinecraftVersion,
        biomes: BiomeRegistry,
        content: Option<&crate::content::Content>,
    ) -> Option<Self> {
        let chunk = &candidate.chunk;
        let terrain_revision = chunk.section.terrain_revision();
        // The Java column contains block entity NBT even when both palettes are unchanged.
        let block_actor_revision = chunk.block_actor_revision();
        let mut buffer = Vec::with_capacity(32 * 1024);
        buffer
            .write_var_int(&VarInt(CChunkData::to_id(version)))
            .ok()?;
        crate::net::java::chunk_data::v1_18::write_chunk_data_with_content(
            chunk,
            &mut buffer,
            version,
            content,
            biomes,
        )
        .ok()?;
        Some(Self {
            version,
            biomes,
            position: candidate.position,
            payload: Bytes::from(buffer),
            chunk_ref: Arc::downgrade(chunk),
            terrain_revision,
            block_actor_revision,
        })
    }

    // This cache stores only the encoded terrain column. The surrounding
    // batch and connection checks still use the exact negotiated version.
    fn supports_wire(&self, target: JavaMinecraftVersion, biomes: BiomeRegistry) -> bool {
        self.biomes == biomes
            && (self.version == target.native_codec()
                || (self.version.uses_26_4_layout() && target.uses_26_4_layout()))
    }

    // The public encode_batch helpers are session independent. Their caller
    // supplies the recipient for the first time at commit.
    fn for_recipient(
        &self,
        target: JavaMinecraftVersion,
        client: &ClientPlatform,
    ) -> Option<std::borrow::Cow<'_, Self>> {
        use std::borrow::Cow;

        let Some(client) = client.java() else {
            return Some(Cow::Borrowed(self));
        };
        let biomes = client.biome_registry(target);
        if self.supports_wire(target, biomes) {
            return Some(Cow::Borrowed(self));
        }
        let candidate = PreparedChunk {
            position: self.position,
            chunk: self.current_chunk()?,
        };
        Self::encode(&candidate, target.native_codec(), biomes, None).map(Cow::Owned)
    }

    fn matches_revisions(&self, chunk: &ChunkData) -> bool {
        chunk.section.terrain_revision() == self.terrain_revision
            && chunk.block_actor_revision() == self.block_actor_revision
    }

    fn current_chunk(&self) -> Option<SyncChunk> {
        self.chunk_ref
            .upgrade()
            .filter(|chunk| self.matches_revisions(chunk))
    }

    #[must_use]
    pub fn is_fresh_for(&self, candidate: &PreparedChunk) -> bool {
        self.position == candidate.position
            && self
                .current_chunk()
                .is_some_and(|held| Arc::ptr_eq(&held, &candidate.chunk))
    }

    fn has_current_terrain(&self) -> bool {
        self.current_chunk().is_some()
    }

    /// Only hold the actor lock for queue admission, after all packet callbacks.
    fn try_queue_if_current(&self, enqueue: impl FnOnce() -> bool) -> Option<bool> {
        self.current_chunk()?
            .try_with_current_block_actors(self.block_actor_revision, enqueue)
    }
}

/// A committed Bedrock dispatch whose packet is still being encoded.
#[derive(Debug)]
struct AwaitingDelivery {
    token: u64,
    /// The client already held a copy before this dispatch.
    held_before: bool,
    /// Superseded dispatches of the position that may still queue the chunk.
    earlier: Vec<u64>,
}

#[derive(Debug)]
pub struct ChunkSender {
    pub pending_chunks: FxHashSet<Vector2<i32>>,
    sent_chunks: FxHashSet<Vector2<i32>>,
    /// Committed Bedrock chunks whose packets are still being encoded.
    awaiting_delivery: FxHashMap<Vector2<i32>, AwaitingDelivery>,
    /// Failed Bedrock encode attempts per chunk.
    encode_failures: FxHashMap<Vector2<i32>, u8>,
    /// Chunks cancelled by `ChunkSend`, by the tick they become pending again.
    /// Kept out of `pending_chunks` so they take no batch slots meanwhile.
    parked_chunks: FxHashMap<Vector2<i32>, u64>,
    /// `parked_chunks` entries in release order; stale ones are skipped.
    park_queue: VecDeque<(u64, Vector2<i32>)>,
    /// Counts `prepare_batch` calls.
    batch_tick: u64,
    /// Monotonic across resets, so a superseded dispatch can never match again.
    next_delivery_token: u64,
    pub in_flight_batches: u16,
    /// A Java batch waits for plugins. Its chunks are still pending, so the next one
    /// has to wait for it.
    pub(crate) is_observed: bool,
    pub desired_rate: f32,
    pub send_quota: f32,
    pub max_in_flight: u16,
}

impl ChunkSender {
    #[must_use]
    pub fn new() -> Self {
        Self {
            pending_chunks: FxHashSet::default(),
            sent_chunks: FxHashSet::default(),
            awaiting_delivery: FxHashMap::default(),
            encode_failures: FxHashMap::default(),
            parked_chunks: FxHashMap::default(),
            park_queue: VecDeque::new(),
            batch_tick: 0,
            next_delivery_token: 0,
            in_flight_batches: 0,
            is_observed: false,
            desired_rate: INITIAL_CHUNKS_PER_TICK,
            send_quota: 0.0,
            max_in_flight: 1,
        }
    }

    pub fn reset(&mut self) {
        self.pending_chunks.clear();
        self.sent_chunks.clear();
        self.awaiting_delivery.clear();
        self.encode_failures.clear();
        self.parked_chunks.clear();
        self.park_queue.clear();
        self.in_flight_batches = 0;
        self.send_quota = 0.0;
    }

    #[must_use]
    pub fn is_chunk_sent(&self, pos: &Vector2<i32>) -> bool {
        self.sent_chunks.contains(pos)
    }

    /// A view change can retire a delivery and request the same coordinates again.
    pub(crate) fn still_awaits_bedrock_delivery(&self, pos: Vector2<i32>, token: u64) -> bool {
        self.awaiting_delivery
            .get(&pos)
            .is_some_and(|pending| pending.token == token || pending.earlier.contains(&token))
    }

    /// Vanilla `ChunkMap.isChunkTracked` -> the client holds this chunk (view checked by caller).
    #[must_use]
    pub fn is_chunk_ready(&self, pos: &Vector2<i32>) -> bool {
        self.sent_chunks.contains(pos) && !self.awaiting_delivery.contains_key(pos)
    }

    /// A held copy can outlive a cancelled or deferred replacement. Its
    /// replacement's allocation must not be treated as already delivered.
    pub(super) fn has_unconfirmed_dispatch(&self, pos: Vector2<i32>) -> bool {
        self.sent_chunks.contains(&pos)
            && (self.awaiting_delivery.contains_key(&pos)
                || self.pending_chunks.contains(&pos)
                || self.parked_chunks.contains_key(&pos))
    }

    /// Bedrock chunks become ready once `send_chunks` has queued them. Returns the
    /// positions that became ready: a position re-enqueued since its dispatch holds a
    /// newer token and stays not ready until that dispatch completes.
    pub fn mark_delivered(&mut self, deliveries: &[(Vector2<i32>, u64)]) -> Vec<Vector2<i32>> {
        let mut delivered = Vec::with_capacity(deliveries.len());
        for &(pos, token) in deliveries {
            let Some(awaiting) = self.awaiting_delivery.get_mut(&pos) else {
                continue;
            };
            if awaiting.token == token {
                self.awaiting_delivery.remove(&pos);
                self.encode_failures.remove(&pos);
                delivered.push(pos);
            } else if let Some(i) = awaiting.earlier.iter().position(|&t| t == token) {
                // A superseded dispatch queued the chunk, so the client holds a copy now
                awaiting.earlier.swap_remove(i);
                awaiting.held_before = true;
            }
        }
        delivered
    }

    /// Cancelled `ChunkSend` before dispatch -> the client never gets it, so it is parked.
    pub fn cancel_pending(
        &mut self,
        batch: &PreparedBatch,
        current_epoch: u32,
        cancelled: &[Vector2<i32>],
    ) {
        if current_epoch != batch.epoch_snapshot {
            return;
        }
        for &pos in cancelled {
            if self.pending_chunks.remove(&pos) {
                self.park(pos);
            }
        }
    }

    /// Holds a cancelled chunk back from batches until its retry tick.
    fn park(&mut self, pos: Vector2<i32>) {
        self.pending_chunks.remove(&pos);
        let release_tick = self.batch_tick + CANCELLED_RETRY_TICKS;
        self.parked_chunks.insert(pos, release_tick);
        self.park_queue.push_back((release_tick, pos));
    }

    /// Moves parked chunks whose retry tick has come back to pending.
    fn release_parked(&mut self) {
        while let Some(&(release_tick, pos)) = self.park_queue.front() {
            if release_tick > self.batch_tick {
                break;
            }
            self.park_queue.pop_front();
            if self.parked_chunks.get(&pos) == Some(&release_tick) {
                self.parked_chunks.remove(&pos);
                self.pending_chunks.insert(pos);
            }
        }
    }

    /// Bedrock dispatch that never reached the client -> no longer held, unless an earlier
    /// copy was, and pending again if retryable. A re-enqueue since then holds a newer token
    /// and is kept. Returns the positions that are ready again because the held copy is
    /// no longer awaiting a dispatch.
    pub fn fail_delivery(
        &mut self,
        failed: &[(Vector2<i32>, u64, DeliveryFailure)],
    ) -> Vec<Vector2<i32>> {
        let mut ready = Vec::new();
        for &(pos, token, failure) in failed {
            let Some(awaiting) = self.awaiting_delivery.get_mut(&pos) else {
                continue;
            };
            if awaiting.token != token {
                // A superseded dispatch failed; the newer one decides the outcome
                if let Some(i) = awaiting.earlier.iter().position(|&t| t == token) {
                    awaiting.earlier.swap_remove(i);
                }
                continue;
            }
            if let Some(earlier) = awaiting.earlier.pop() {
                // An earlier dispatch could still queue the chunk, so it stays sent
                awaiting.token = earlier;
            } else {
                let held_before = awaiting.held_before;
                self.awaiting_delivery.remove(&pos);
                if held_before {
                    ready.push(pos);
                } else {
                    self.sent_chunks.remove(&pos);
                }
            }

            let retry = match failure {
                DeliveryFailure::Cancelled => {
                    self.park(pos);
                    continue;
                }
                DeliveryFailure::Deferred => true,
                DeliveryFailure::Unencodable => self.record_encode_failure(pos),
            };
            if retry {
                self.pending_chunks.insert(pos);
            }
        }
        ready
    }

    /// Counts a failed encode. `false` once the chunk is given up on.
    fn record_encode_failure(&mut self, pos: Vector2<i32>) -> bool {
        let attempts = self.encode_failures.entry(pos).or_default();
        *attempts += 1;
        if *attempts < MAX_ENCODE_ATTEMPTS {
            return true;
        }
        self.encode_failures.remove(&pos);
        warn!("Giving up on chunk {pos:?} after {MAX_ENCODE_ATTEMPTS} encode attempts");
        false
    }

    #[must_use]
    pub fn sent_chunks_count(&self) -> usize {
        self.sent_chunks.len()
    }

    /// Chunks the client holds, without Bedrock dispatches still being queued.
    #[must_use]
    pub fn ready_chunks_count(&self) -> usize {
        self.sent_chunks
            .len()
            .saturating_sub(self.awaiting_delivery.len())
    }

    pub(crate) fn missing_spawn_columns(&self) -> usize {
        BEDROCK_SPAWN_COLUMNS.saturating_sub(self.ready_chunks_count())
    }

    /// Let a joining viewer reach `PlayerSpawn` in one round when the terrain
    /// is already loaded. The sender quota and transport credit still apply.
    pub(crate) fn bedrock_batch_limit(&self, viewers: usize, spawned: bool) -> usize {
        if self.has_pending_bedrock_delivery() {
            return 0;
        }
        let share = (256 / viewers.max(1)).max(1);
        if spawned {
            share
        } else {
            share.max(self.missing_spawn_columns())
        }
    }

    /// Keep at most one round of terrain work pending for this Bedrock viewer.
    #[must_use]
    pub fn has_pending_bedrock_delivery(&self) -> bool {
        !self.awaiting_delivery.is_empty()
    }

    pub(crate) fn has_bedrock_chunk_work(&self) -> bool {
        self.has_pending_bedrock_delivery()
            || !self.pending_chunks.is_empty()
            || !self.parked_chunks.is_empty()
    }

    /// Records a chunk sent outside the batch path as held.
    pub fn mark_sent_out_of_band(&mut self, pos: Vector2<i32>) {
        self.pending_chunks.remove(&pos);
        self.parked_chunks.remove(&pos);
        self.awaiting_delivery.remove(&pos);
        self.encode_failures.remove(&pos);
        self.sent_chunks.insert(pos);
    }

    pub const fn on_batch_acknowledged(&mut self, client_requested_rate: f32) -> bool {
        if self.in_flight_batches == 0 {
            return false;
        }

        self.in_flight_batches = self.in_flight_batches.saturating_sub(1);
        self.desired_rate = if client_requested_rate.is_nan() {
            MIN_CHUNKS_PER_TICK
        } else {
            client_requested_rate.clamp(MIN_CHUNKS_PER_TICK, MAX_CHUNKS_PER_TICK)
        };

        if self.in_flight_batches == 0 {
            self.send_quota = 1.0;
        }

        self.max_in_flight = MAX_CONCURRENT_BATCHES;
        true
    }

    /// Vanilla `ChunkMap.markChunkPendingToSend` -> a held copy stays tracked while re-queued.
    pub fn enqueue_chunk(&mut self, pos: Vector2<i32>) {
        // A Bedrock dispatch still encoding keeps its marker until it resolves
        self.parked_chunks.remove(&pos);
        self.pending_chunks.insert(pos);
    }

    /// Retires the demand and reports whether the client held the chunk.
    pub(crate) fn retire_chunk(&mut self, pos: Vector2<i32>) -> bool {
        self.pending_chunks.remove(&pos);
        self.awaiting_delivery.remove(&pos);
        self.encode_failures.remove(&pos);
        self.parked_chunks.remove(&pos);
        self.sent_chunks.remove(&pos)
    }

    pub fn unload_chunk(&mut self, client: &ClientPlatform, pos: Vector2<i32>) {
        if self.retire_chunk(pos)
            && let ClientPlatform::Java(java_client) = client
            && !java_client.is_closed()
        {
            java_client.try_send_packet(&CUnloadChunk::new(pos.x, pos.y));
        }
    }

    fn collect_sorted_candidates(
        &self,
        loaded: impl Fn(Vector2<i32>) -> Option<SyncChunk>,
        in_view: impl Fn(Vector2<i32>) -> bool,
        center: Vector2<i32>,
        view: Cylindrical,
        max_chunks: usize,
        recent: Option<&TerrainLoads>,
    ) -> Vec<PreparedChunk> {
        let quota_limit = (self.send_quota.floor() as usize).min(max_chunks);
        let mut ready = Vec::with_capacity(quota_limit);
        // On short border crossings the same nearer edge can win every round.
        // Keep one place for new terrain without displacing the central 5x5.
        // With one slot alternate on dispatch, not on empty or blocked ticks.
        let recent = recent.filter(|_| {
            view.view_distance.get() > 3
                && (quota_limit > 1 || self.next_delivery_token.is_multiple_of(2))
        });
        let mut returning = None;
        let mut visit = |ready: &mut Vec<PreparedChunk>, position| {
            if !in_view(position) {
                return false;
            }
            // Once the nearest fallback is ready, look only for unvisited
            // positions. Reopening every known chunk here makes a round trip
            // cost a quadratic number of world lookups.
            if returning.is_some()
                && recent.is_some_and(|loads| loads.visited(position))
                && !self.is_chunk_sent(&position)
            {
                return false;
            }
            let Some(chunk) = loaded(position) else {
                return false;
            };
            let candidate = PreparedChunk { position, chunk };
            if ready.len() + 1 == quota_limit
                && let Some(recent) = recent
                && !crate::world::chunker::is_within_chebyshev_distance(center, position, 2)
                && recent.is_returning(self, &candidate)
            {
                returning.get_or_insert(candidate);
                return false;
            }
            ready.push(candidate);
            ready.len() == quota_limit
        };

        // If pending_chunks is small, sorting it directly avoids scanning offsets.
        if self.pending_chunks.len() <= 16 {
            let mut sorted: Vec<Vector2<i32>> = self.pending_chunks.iter().copied().collect();
            sorted.sort_unstable_by_key(|pos| {
                let dx = (pos.x - center.x).unsigned_abs() as u64;
                let dz = (pos.y - center.y).unsigned_abs() as u64;
                dx * dx + dz * dz
            });

            for pos in sorted {
                if visit(&mut ready, pos) {
                    break;
                }
            }
        } else {
            // Re-use precompiled cylindrical chunk view LUT which is already sorted center-outward.
            let scan_distance = NonZero::new(view.view_distance.get().min(MAX_VIEW_DISTANCE))
                .unwrap_or(view.view_distance);
            let scan = Cylindrical::new(center, scan_distance);
            for pos in scan.all_chunks_within() {
                if self.pending_chunks.contains(&pos) && visit(&mut ready, pos) {
                    break;
                }
            }

            // The published view can lag the player or extend beyond the lookup
            // table. Only probe columns the center-out scan could not reach.
            if ready.is_empty() && scan != view {
                for &pos in &self.pending_chunks {
                    if !scan.is_within_distance(pos.x, pos.y) && visit(&mut ready, pos) {
                        break;
                    }
                }
            }
        }

        if ready.len() < quota_limit {
            ready.extend(returning);
        }
        ready
    }

    pub fn prepare_batch(
        &mut self,
        level: &Level,
        player_chunk: Vector2<i32>,
        view_distance: NonZero<u8>,
        epoch: u32,
        version: JavaMinecraftVersion,
        max_chunks: usize,
    ) -> Option<PreparedBatch> {
        self.prepare_visible_batch(
            level,
            player_chunk,
            Cylindrical::new(player_chunk, view_distance),
            epoch,
            version,
            max_chunks,
        )
    }

    pub(crate) fn prepare_visible_batch(
        &mut self,
        level: &Level,
        player_chunk: Vector2<i32>,
        view: Cylindrical,
        epoch: u32,
        version: JavaMinecraftVersion,
        max_chunks: usize,
    ) -> Option<PreparedBatch> {
        self.prepare_batch_with(
            player_chunk,
            view,
            epoch,
            version,
            max_chunks,
            |pos| view.is_within_distance(pos.x, pos.y),
            |pos| {
                level
                    .loaded_chunks
                    .get(&pos)
                    .map(|chunk| chunk.value().clone())
            },
            None,
        )
    }

    pub(crate) fn prepare_bedrock_batch(
        &mut self,
        level: &Level,
        player_chunk: Vector2<i32>,
        view: Cylindrical,
        epoch: u32,
        max_chunks: usize,
        recent: Option<&TerrainLoads>,
    ) -> Option<PreparedBatch> {
        self.prepare_batch_with(
            player_chunk,
            view,
            epoch,
            JavaMinecraftVersion::V_1_20_2,
            max_chunks,
            |pos| crate::world::chunker::bedrock_column_in_view(view, pos),
            |pos| {
                level
                    .loaded_chunks
                    .get(&pos)
                    .map(|chunk| chunk.value().clone())
            },
            recent,
        )
    }

    pub(crate) fn prepare_regional_bedrock_batch(
        &mut self,
        level: &Level,
        player_chunk: Vector2<i32>,
        view: Cylindrical,
        epoch: u32,
        max_chunks: usize,
        recent: Option<&TerrainLoads>,
    ) -> Option<PreparedBatch> {
        self.prepare_batch_with(
            player_chunk,
            view,
            epoch,
            JavaMinecraftVersion::V_1_20_2,
            max_chunks,
            |pos| crate::world::chunker::bedrock_column_in_view(view, pos),
            |pos| {
                level
                    .loaded_chunks
                    .try_get(&pos)
                    .present()
                    .map(|chunk| chunk.value().clone())
            },
            recent,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn prepare_batch_with(
        &mut self,
        player_chunk: Vector2<i32>,
        view: Cylindrical,
        epoch: u32,
        version: JavaMinecraftVersion,
        max_chunks: usize,
        in_view: impl Fn(Vector2<i32>) -> bool,
        loaded: impl Fn(Vector2<i32>) -> Option<SyncChunk>,
        recent: Option<&TerrainLoads>,
    ) -> Option<PreparedBatch> {
        self.batch_tick += 1;
        self.release_parked();

        if max_chunks == 0
            || version >= JavaMinecraftVersion::V_1_20_2
                && self.in_flight_batches >= self.max_in_flight
        {
            return None;
        }

        let max_batch = self.desired_rate.max(1.0);
        self.send_quota = (self.send_quota + self.desired_rate).min(max_batch);

        if self.send_quota < 1.0 || self.pending_chunks.is_empty() {
            return None;
        }

        let candidates =
            self.collect_sorted_candidates(loaded, in_view, player_chunk, view, max_chunks, recent);
        if candidates.is_empty() {
            return None;
        }

        Some(PreparedBatch {
            chunks: candidates,
            epoch_snapshot: epoch,
            target_version: version,
        })
    }

    pub fn encode_batch(
        batch: &PreparedBatch,
        cache: &mut FxHashMap<Vector2<i32>, EncodedChunk>,
    ) -> Vec<EncodedChunk> {
        let cached_map = &*cache;
        let biomes = BiomeRegistry::vanilla(batch.target_version);

        let encoded_results: Vec<Option<EncodedChunk>> = batch
            .chunks
            .par_iter()
            .map(|candidate| {
                let pos = candidate.position;
                if let Some(cached) = cached_map.get(&pos)
                    && cached.supports_wire(batch.target_version, biomes)
                    && cached.is_fresh_for(candidate)
                {
                    return Some(cached.clone());
                }

                EncodedChunk::encode(candidate, batch.target_version.native_codec(), biomes, None)
            })
            .collect();

        let mut output = Vec::with_capacity(encoded_results.len());
        for encoded in encoded_results.into_iter().flatten() {
            cache.insert(encoded.position, encoded.clone());
            output.push(encoded);
        }

        output
    }

    #[must_use]
    pub fn encode_batch_shared(
        batch: &PreparedBatch,
        cache: &ShardMap<Vector2<i32>, EncodedChunk>,
    ) -> Vec<EncodedChunk> {
        Self::encode_current_batch_shared(
            batch,
            cache,
            BiomeRegistry::vanilla(batch.target_version),
            None,
            || true,
        )
        .unwrap_or_default()
    }

    pub(crate) fn encode_current_batch_shared(
        batch: &PreparedBatch,
        cache: &ShardMap<Vector2<i32>, EncodedChunk>,
        biomes: BiomeRegistry,
        content: Option<&crate::content::Content>,
        current: impl Fn() -> bool + Sync,
    ) -> Option<Vec<EncodedChunk>> {
        if !current() {
            return None;
        }
        let started = terrain_trace_start();
        let cache_hits = AtomicUsize::new(0);
        let encoded: Vec<_> = batch
            .chunks
            .par_iter()
            .filter_map(|candidate| {
                if !current() {
                    return None;
                }
                let pos = candidate.position;
                if let Some(cached) = cache.get(&pos)
                    && cached.supports_wire(batch.target_version, biomes)
                    && cached.is_fresh_for(candidate)
                {
                    if started.is_some() {
                        cache_hits.fetch_add(1, Relaxed);
                    }
                    return Some(cached.value().clone());
                }

                let encoded = EncodedChunk::encode(
                    candidate,
                    batch.target_version.native_codec(),
                    biomes,
                    content,
                )?;
                if !current() {
                    return None;
                }
                cache.insert(pos, encoded.clone());
                Some(encoded)
            })
            .collect();
        if let Some(started) = started {
            tracing::trace!(
                target: "sculith::terrain",
                edition = "java",
                phase = "encode",
                elapsed_us = started.elapsed().as_micros(),
                requested = batch.chunks.len(),
                prepared = encoded.len(),
                cache_hits = cache_hits.load(Relaxed),
                "Terrain encoding batch"
            );
        }
        current().then_some(encoded)
    }

    /// Chunks `encode_batch` dropped stay pending, retried a bounded number of times.
    fn settle_unencoded(&mut self, batch: &PreparedBatch, encoded_chunks: &[EncodedChunk]) {
        for candidate in &batch.chunks {
            let pos = candidate.position;
            if self.pending_chunks.contains(&pos)
                && !encoded_chunks.iter().any(|encoded| encoded.position == pos)
                && !self.record_encode_failure(pos)
            {
                self.pending_chunks.remove(&pos);
            }
        }
    }

    /// Commit a current Java batch when its packets need no outgoing observers or translation.
    pub(crate) fn commit_current_java_batch(
        &mut self,
        batch: &PreparedBatch,
        encoded_chunks: &[EncodedChunk],
        client: &JavaClient,
        current_epoch: u32,
    ) -> Vec<Vector2<i32>> {
        if current_epoch != batch.epoch_snapshot {
            return Vec::new();
        }
        self.settle_unencoded(batch, encoded_chunks);
        if encoded_chunks.is_empty() {
            return Vec::new();
        }

        let Ok(start) = client.serialize_packet(&CChunkBatchStart) else {
            return Vec::new();
        };
        let Ok(largest_end) =
            client.serialize_packet(&CChunkBatchEnd::new(encoded_chunks.len() as u16))
        else {
            return Vec::new();
        };
        let mut bytes = client
            .terrain_queue_room()
            .saturating_sub(start.len() + largest_end.len());
        let mut selected = Vec::with_capacity(encoded_chunks.len());
        let biomes = client.biome_registry(batch.target_version);
        for chunk in encoded_chunks {
            if !chunk.supports_wire(batch.target_version, biomes)
                || !self.pending_chunks.contains(&chunk.position)
            {
                continue;
            }
            let Some(live) = chunk.current_chunk() else {
                continue;
            };
            if chunk.payload.len() > MAX_PACKET_DATA_SIZE {
                if !self.record_encode_failure(chunk.position) {
                    self.pending_chunks.remove(&chunk.position);
                }
                continue;
            }
            let Some(remaining) = bytes.checked_sub(chunk.payload.len()) else {
                if selected.is_empty() {
                    tracing::trace!(
                        connection = client.id,
                        available_payload_bytes = bytes,
                        required_payload_bytes = chunk.payload.len(),
                        "Deferred Java terrain until the writer has room"
                    );
                }
                break;
            };
            bytes = remaining;
            selected.push((chunk, live));
        }
        if selected.is_empty() {
            return Vec::new();
        }
        let Ok(end) = client.serialize_packet(&CChunkBatchEnd::new(selected.len() as u16)) else {
            return Vec::new();
        };
        let mut packets = Vec::with_capacity(selected.len() + 2);
        packets.push(start);
        packets.extend(selected.iter().map(|(chunk, _)| chunk.payload.clone()));
        packets.push(end);
        // A newer block entity update must never enter the queue before this older column.
        // Pin the entire batch or leave it pending without writing either framing packet.
        let mut actors = Vec::with_capacity(selected.len());
        for (encoded, live) in &selected {
            let Ok(guard) = live.pending_block_entities.try_lock() else {
                return Vec::new();
            };
            if !encoded.matches_revisions(live) {
                return Vec::new();
            }
            actors.push(guard);
        }
        if !client.try_enqueue_current_terrain_batch(&packets) {
            return Vec::new();
        }
        drop(actors);
        tracing::trace!(
            target: "sculith::terrain",
            edition = "java",
            phase = "queue",
            connection = client.id,
            columns = selected.len(),
            payload_bytes = packets.iter().map(Bytes::len).sum::<usize>(),
            "Terrain accepted by the writer queue"
        );
        let sent = selected
            .iter()
            .map(|(chunk, _)| chunk.position)
            .collect::<Vec<_>>();
        for &pos in &sent {
            self.mark_sent_out_of_band(pos);
        }
        self.in_flight_batches = self.in_flight_batches.saturating_add(1);
        self.send_quota -= sent.len() as f32;
        sent
    }

    /// Queues Java terrain that plugins look at. The demand and ACKs share the
    /// sender lock, which is free while they do.
    pub(crate) async fn commit_observed_java_batch(
        sender: &Mutex<Self>,
        batch: &PreparedBatch,
        encoded_chunks: &[EncodedChunk],
        client: &JavaClient,
        current_view: impl Fn() -> bool,
        current_world: impl Fn() -> bool,
    ) -> Vec<Vector2<i32>> {
        let lock = || sender.lock().unwrap_or_else(PoisonError::into_inner);
        let current_stream = || {
            !client.is_closed()
                && client.version.load() == batch.target_version
                && matches!(client.connection_state.load(), ConnectionState::Play)
        };
        let current = || current_stream() && current_world() && current_view();
        let settle = || {
            let mut state = lock();
            let is_current = current();
            if is_current {
                state.settle_unencoded(batch, encoded_chunks);
            }
            is_current
        };
        if !settle() || encoded_chunks.is_empty() {
            return Vec::new();
        }

        let batched = batch.target_version >= JavaMinecraftVersion::V_1_20_2;
        if batched {
            let Ok(start) = client.serialize_packet(&CChunkBatchStart) else {
                return Vec::new();
            };
            let Some(start) = client.prepare_in_turn(start).await else {
                return Vec::new();
            };
            let _state = lock();
            if !current() || !client.try_enqueue_prepared_packet(start) {
                return Vec::new();
            }
        }

        let mut sent = Vec::with_capacity(encoded_chunks.len());
        let biomes = client.biome_registry(batch.target_version);
        for chunk in encoded_chunks {
            if !current() {
                break;
            }
            if !chunk.supports_wire(batch.target_version, biomes)
                || !chunk.has_current_terrain()
                || !lock().pending_chunks.contains(&chunk.position)
            {
                continue;
            }
            let Some(packet) = client.prepare_in_turn(chunk.payload.clone()).await else {
                break;
            };

            // The player can move and the column can change before this is locked.
            let mut state = lock();
            if !current() {
                break;
            }
            if !state.pending_chunks.contains(&chunk.position) {
                continue;
            }
            let Some(queued) =
                chunk.try_queue_if_current(|| client.try_enqueue_prepared_packet(packet))
            else {
                continue;
            };
            if queued {
                state.mark_sent_out_of_band(chunk.position);
                // An ACK from a previous batch may have reset the quota during the callback.
                state.send_quota = (state.send_quota - 1.0).max(0.0);
                sent.push(chunk.position);
            } else {
                state.park(chunk.position);
            }
        }

        // Close an opened batch on the same play stream even if movement stopped it early.
        let end = match client.serialize_packet(&CChunkBatchEnd::new(sent.len() as u16)) {
            Ok(end) if batched && current_stream() => client.prepare_in_turn(end).await,
            _ => None,
        };
        let mut state = lock();
        // The ACK handler also locks the sender, so count the end before it can be acknowledged.
        let ended = current_stream()
            && end.is_some_and(|packet| client.try_enqueue_prepared_packet(packet));
        if ended && current_world() {
            state.in_flight_batches = state.in_flight_batches.saturating_add(1);
        }
        sent
    }

    /// Sends translated and observed packets for callers that own an unshared sender.
    pub fn commit_batch(
        &mut self,
        batch: &PreparedBatch,
        encoded_chunks: &[EncodedChunk],
        client: &ClientPlatform,
        current_epoch: u32,
    ) -> Vec<Vector2<i32>> {
        if current_epoch != batch.epoch_snapshot {
            return Vec::new();
        }

        self.settle_unencoded(batch, encoded_chunks);
        if encoded_chunks.is_empty() {
            return Vec::new();
        }

        let mut dispatched_positions = Vec::with_capacity(encoded_chunks.len());
        let version = batch.target_version;

        let batch_client = match client {
            ClientPlatform::Java(java_client) if version >= JavaMinecraftVersion::V_1_20_2 => {
                // Without the start packet the client would get an end packet out of nowhere
                if !java_client.try_send_packet(&CChunkBatchStart) {
                    return Vec::new();
                }
                Some(java_client)
            }
            _ => None,
        };

        for chunk in encoded_chunks {
            if !chunk.has_current_terrain() || !self.pending_chunks.contains(&chunk.position) {
                continue;
            }
            let Some(chunk) = chunk.for_recipient(version, client) else {
                continue;
            };

            // A dropped packet (e.g. cancelled `PacketSentEvent`) never reached the client.
            let queued = match client {
                ClientPlatform::Java(java_client) => {
                    match java_client.prepare_outgoing_packet(chunk.payload.clone(), true) {
                        Some(packet) => {
                            let Some(accepted) = chunk.try_queue_if_current(|| {
                                java_client.try_enqueue_prepared_packet(packet)
                            }) else {
                                continue;
                            };
                            accepted
                        }
                        None => false,
                    }
                }
                ClientPlatform::Bedrock(_) => {
                    client.try_enqueue_packet(chunk.payload.clone());
                    true
                }
            };
            self.pending_chunks.remove(&chunk.position);
            if queued {
                self.encode_failures.remove(&chunk.position);
                self.sent_chunks.insert(chunk.position);
                dispatched_positions.push(chunk.position);
            } else {
                // Dropped on purpose (e.g. a `PacketSentEvent` cancel) -> offered again later
                self.park(chunk.position);
            }
        }

        let sent_count = dispatched_positions.len();
        // A started batch is always closed. The client acks every `CChunkBatchEnd` it receives,
        // so only a queued one counts as in flight
        if let Some(java_client) = batch_client
            && java_client.try_send_packet(&CChunkBatchEnd::new(sent_count as u16))
        {
            self.in_flight_batches = self.in_flight_batches.saturating_add(1);
        }
        self.send_quota -= sent_count as f32;

        dispatched_positions
    }

    /// Marks a prepared Bedrock batch as dispatched and returns its chunks for encoding.
    ///
    /// Bedrock chunks use a different encoder from Java chunks, but they must still move from
    /// `pending_chunks` to `sent_chunks`. Otherwise the same batch is selected every tick and the
    /// Bedrock login flow never reaches its minimum-chunk spawn threshold.
    /// They stay not ready until [`Self::mark_delivered`].
    pub fn commit_bedrock_batch(
        &mut self,
        batch: &PreparedBatch,
        current_epoch: u32,
    ) -> Vec<DispatchedChunk> {
        if current_epoch != batch.epoch_snapshot || batch.chunks.is_empty() {
            return Vec::new();
        }

        let mut dispatched_chunks = Vec::with_capacity(batch.chunks.len());
        for candidate in &batch.chunks {
            if !self.pending_chunks.remove(&candidate.position) {
                continue;
            }

            let delivery_token = self.next_delivery_token;
            self.next_delivery_token += 1;
            let (held_before, earlier) = match self.awaiting_delivery.remove(&candidate.position) {
                Some(mut previous) => {
                    previous.earlier.push(previous.token);
                    (previous.held_before, previous.earlier)
                }
                None => (self.sent_chunks.contains(&candidate.position), Vec::new()),
            };
            self.sent_chunks.insert(candidate.position);
            self.awaiting_delivery.insert(
                candidate.position,
                AwaitingDelivery {
                    token: delivery_token,
                    held_before,
                    earlier,
                },
            );
            dispatched_chunks.push(DispatchedChunk {
                position: candidate.position,
                chunk: candidate.chunk.clone(),
                delivery_token,
            });
        }

        self.send_quota -= dispatched_chunks.len() as f32;
        dispatched_chunks
    }
}

impl Default for ChunkSender {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::net::{
        GameProfile, PacketRateLimiter, PlayerConfig, java::pending::PendingConnection,
    };
    use sculith_data::Block;
    use sculith_util::arc_cell::ArcCell;
    use std::sync::atomic::Ordering;

    fn terrain_client() -> JavaClient {
        let pending = PendingConnection::from_transport(
            Box::new(tokio::io::empty()),
            Box::new(tokio::io::sink()),
            std::net::SocketAddr::from(([127, 0, 0, 1], 25565)),
            0,
            PacketRateLimiter::new(false, 0.0, 0.0),
            Weak::new(),
        );
        JavaClient::from_pending(
            pending,
            GameProfile {
                id: uuid::Uuid::nil(),
                name: "TerrainBudget".into(),
                properties: ArcCell::from_pointee(Vec::new()),
                profile_actions: None,
            },
            PlayerConfig::default(),
        )
    }

    #[tokio::test]
    async fn java_terrain_defers_without_losing_pending_chunks() {
        let client = terrain_client();
        let first = Vector2::new(0, 0);
        let second = Vector2::new(1, 0);
        let mut batch = batch_for(first, 0);
        batch.target_version = CURRENT_MC_VERSION;
        batch.chunks.push(batch_for(second, 0).chunks.remove(0));
        let encoded = ChunkSender::encode_batch(&batch, &mut FxHashMap::default());
        let mut sender = ChunkSender::new();
        sender.enqueue_chunk(first);
        sender.enqueue_chunk(second);
        sender.send_quota = 2.0;

        let budget = client.terrain_queue_room();
        let chunk_bytes = encoded[0].payload.len();
        let headers = client.serialize_packet(&CChunkBatchStart).unwrap().len()
            + client
                .serialize_packet(&CChunkBatchEnd::new(1))
                .unwrap()
                .len();
        client
            .pending_bytes
            .store(budget - chunk_bytes, Ordering::Release);
        assert!(
            sender
                .commit_current_java_batch(&batch, &encoded, &client, 0)
                .is_empty()
        );
        assert!(!client.is_closed());
        assert_eq!(sender.in_flight_batches, 0);
        assert_eq!(sender.pending_chunks.len(), 2);
        assert_eq!(sender.send_quota, 2.0);

        client
            .pending_bytes
            .store(budget - chunk_bytes - headers, Ordering::Release);
        assert_eq!(
            sender.commit_current_java_batch(&batch, &encoded, &client, 0),
            [first]
        );
        assert_eq!(client.terrain_queue_room(), 0);
        assert_eq!(sender.in_flight_batches, 1);
        assert!(sender.pending_chunks.contains(&second));
        assert!(sender.is_chunk_sent(&first));

        client.pending_bytes.store(0, Ordering::Release);
        assert_eq!(
            sender.commit_current_java_batch(&batch, &encoded, &client, 0),
            [second]
        );
        assert_eq!(sender.send_quota, 0.0);
        assert!(sender.is_chunk_sent(&second));
    }

    #[test]
    fn candidate_selection_keeps_the_published_edge_and_skips_departed_columns() {
        let view = Cylindrical::new(Vector2::new(0, 0), NonZero::new(2).unwrap());
        let center = Vector2::new(1, 0);
        let retained_edge = Vector2::new(-3, 0);
        let departed = Vector2::new(4, 0);

        for extra in [0, 20] {
            let mut sender = ChunkSender::new();
            sender.enqueue_chunk(retained_edge);
            sender.enqueue_chunk(departed);
            for x in 16..16 + extra {
                sender.enqueue_chunk(Vector2::new(x, 0));
            }
            let world_reads = std::cell::Cell::new(0);
            let batch = sender
                .prepare_batch_with(
                    center,
                    view,
                    7,
                    CURRENT_MC_VERSION,
                    2,
                    |pos| view.is_within_distance(pos.x, pos.y),
                    |pos| {
                        assert_eq!(pos, retained_edge);
                        world_reads.set(world_reads.get() + 1);
                        Some(ChunkData::empty_sync(pos.x, pos.y))
                    },
                    None,
                )
                .unwrap();
            assert_eq!(world_reads.get(), 1);
            assert_eq!(batch.chunks.len(), 1);
            assert_eq!(batch.chunks[0].position, retained_edge);
        }
    }

    #[test]
    fn unavailable_terrain_is_checked_once_per_preparation() {
        let origin = Vector2::new(0, 0);
        for (distance, center_x) in [(16, 0), (16, 1), (MAX_VIEW_DISTANCE + 1, 0)] {
            let view =
                Cylindrical::new(origin, NonZero::new(distance).unwrap_or(NonZero::<u8>::MIN));
            let center = Vector2::new(center_x, 0);
            let edge = Vector2::new(-i32::from(distance) - 1, 0);
            let departed = Vector2::new(i32::from(distance) + 2, 0);
            let mut sender = ChunkSender::new();
            for pos in view.all_chunks_within().chain([edge, departed]) {
                sender.enqueue_chunk(pos);
            }

            let probed = std::cell::RefCell::new(FxHashSet::default());
            let missing = sender.prepare_batch_with(
                center,
                view,
                7,
                CURRENT_MC_VERSION,
                2,
                |pos| view.is_within_distance(pos.x, pos.y),
                |pos| {
                    assert_ne!(pos, departed);
                    assert!(
                        probed.borrow_mut().insert(pos),
                        "repeated lookup at {pos:?}"
                    );
                    None
                },
                None,
            );
            assert!(missing.is_none());
            assert_eq!(probed.into_inner().len(), sender.pending_chunks.len() - 1);

            let ready = sender.prepare_batch_with(
                center,
                view,
                7,
                CURRENT_MC_VERSION,
                2,
                |pos| view.is_within_distance(pos.x, pos.y),
                |pos| (pos == edge).then(|| ChunkData::empty_sync(pos.x, pos.y)),
                None,
            );
            assert!(ready.is_some_and(|batch| {
                batch.chunks.len() == 1 && batch.chunks[0].position == edge
            }));
        }
    }

    #[test]
    fn bedrock_repeated_view_changes_finish_the_initial_disk() -> Result<(), &'static str> {
        use crate::world::chunker::bedrock_column_in_view as visible;

        let radius = NonZero::new(16).ok_or("invalid radius")?;
        let home = Cylindrical::new(Vector2::new(0, 0), radius);
        let west = Cylindrical::new(Vector2::new(-1, 0), radius);
        let mut sender = ChunkSender::new();
        let mut recent = TerrainLoads::default();
        let mut previous = None::<Cylindrical>;
        let mut seen = FxHashSet::default();
        // Selection uses allocation identity. Positions come from the actual view delta.
        let loaded = ChunkData::empty_sync(0, 0);

        let mut advance = |view: Cylindrical, steps: usize| -> Result<_, &'static str> {
            let prior = previous.replace(view);
            if let Some(old) = prior {
                let retired: Vec<_> = old
                    .all_chunks_within()
                    .filter(|&pos| visible(old, pos) && !visible(view, pos))
                    .collect();
                let (_, unwatched) = Cylindrical::changed_chunks(old, view);
                recent.retire(&sender, &retired, &unwatched.collect::<Vec<_>>());
                for pos in retired {
                    sender.retire_chunk(pos);
                }
            }
            for pos in view.all_chunks_within() {
                if visible(view, pos) && prior.is_none_or(|old| !visible(old, pos)) {
                    sender.enqueue_chunk(pos);
                }
            }
            for _ in 0..steps {
                let quota = sender.bedrock_batch_limit(100, !seen.is_empty());
                assert_eq!(quota, if seen.is_empty() { 5 } else { 2 });
                let expected = quota.min(sender.pending_chunks.len());
                let reads = std::cell::Cell::new(0);
                let batch = sender
                    .prepare_batch_with(
                        view.center,
                        view,
                        7,
                        JavaMinecraftVersion::V_1_20_2,
                        quota,
                        |pos| visible(view, pos),
                        |_| {
                            reads.set(reads.get() + 1);
                            Some(loaded.clone())
                        },
                        Some(&recent),
                    )
                    .ok_or("no batch despite visible demand")?;
                assert_eq!(batch.chunks.len(), expected);
                assert!(reads.get() <= expected + 1, "at most one backup lookup");
                for chunk in &batch.chunks {
                    assert!(visible(view, chunk.position));
                    assert!(!sender.is_chunk_sent(&chunk.position));
                }
                let sent = sender.commit_bedrock_batch(&batch, 7);
                recent.remember(&sent);
                assert_eq!(sender.bedrock_batch_limit(100, true), 0);
                let tokens = sent.iter().map(|c| (c.position, c.delivery_token));
                let ready = sender.mark_delivered(&tokens.collect::<Vec<_>>());
                assert_eq!(ready.len(), expected);
                seen.extend(ready.into_iter().filter(|&pos| visible(home, pos)));
            }
            Ok((sender.ready_chunks_count(), seen.len()))
        };

        // Five spawn columns and 394 two-column batches leave the four axis tips.
        assert_eq!(advance(home, 395)?, (793, 793));
        // Returning adds 33 columns. Nearest-first alone misses the same three each time.
        for _ in 0..2 {
            assert_eq!(advance(west, 17)?.0, 797);
            assert_eq!(advance(home, 15)?.0, 794);
        }
        assert_eq!(advance(west, 17)?.0, 797);
        assert_eq!(advance(home, 15)?, (794, 797));
        assert_eq!(advance(home, 2)?, (797, 797));
        assert!(!sender.has_bedrock_chunk_work());
        Ok(())
    }

    #[test]
    fn one_bedrock_slot_protects_nearby_ground_and_alternates_on_dispatch()
    -> Result<(), &'static str> {
        let view = Cylindrical::new(Vector2::new(0, 0), NonZero::new(8).ok_or("radius")?);
        let mut sender = ChunkSender::new();
        let mut recent = TerrainLoads::default();
        let chunk = ChunkData::empty_sync(0, 0);
        let positions = [
            Vector2::new(2, 2),
            Vector2::new(4, 0),
            Vector2::new(5, 0),
            Vector2::new(6, 0),
        ];
        let batch = PreparedBatch {
            chunks: positions
                .iter()
                .map(|&position| PreparedChunk {
                    position,
                    chunk: chunk.clone(),
                })
                .collect(),
            epoch_snapshot: 0,
            target_version: JavaMinecraftVersion::V_1_20_2,
        };
        sender.pending_chunks.extend(positions);
        let sent = sender.commit_bedrock_batch(&batch, 0);
        recent.remember(&sent);
        let tokens: Vec<_> = sent
            .iter()
            .map(|c| (c.position, c.delivery_token))
            .collect();
        sender.mark_delivered(&tokens);
        recent.retire(&sender, &positions, &[]);
        for pos in positions {
            sender.retire_chunk(pos);
            sender.enqueue_chunk(pos);
        }
        sender.enqueue_chunk(Vector2::new(7, 0));
        sender.enqueue_chunk(Vector2::new(8, 0));

        // A full pass that couldn't load anything should not consume a turn.
        for x in [2, 4, 7, 5, 8, 6] {
            for available in [false, true] {
                let prepared = sender.prepare_batch_with(
                    view.center,
                    view,
                    0,
                    batch.target_version,
                    1,
                    |pos| crate::world::chunker::bedrock_column_in_view(view, pos),
                    |_| available.then(|| chunk.clone()),
                    Some(&recent),
                );
                if !available {
                    assert!(prepared.is_none());
                    continue;
                }
                let sent = sender.commit_bedrock_batch(&prepared.ok_or("missing batch")?, 0);
                let [column] = sent.as_slice() else {
                    return Err("expected one column");
                };
                assert_eq!(column.position.x, x);
                recent.remember(&sent);
                sender.mark_delivered(&[(column.position, column.delivery_token)]);
            }
        }
        assert_eq!(sender.ready_chunks_count(), 6);
        Ok(())
    }

    #[test]
    fn bedrock_candidate_selection_excludes_lut_padded_columns() {
        let view = Cylindrical::new(Vector2::new(0, 0), NonZero::new(16).unwrap());
        let mut sender = ChunkSender::new();
        for pos in view.all_chunks_within() {
            sender.enqueue_chunk(pos);
        }
        assert!(sender.pending_chunks.len() > 797);

        let batch = sender
            .prepare_batch_with(
                view.center,
                view,
                7,
                JavaMinecraftVersion::V_1_20_2,
                usize::MAX,
                |pos| crate::world::chunker::bedrock_column_in_view(view, pos),
                |pos| Some(ChunkData::empty_sync(pos.x, pos.y)),
                None,
            )
            .unwrap();
        assert!(batch.chunks.len() <= 797);
        for chunk in &batch.chunks {
            assert!(crate::world::chunker::bedrock_column_in_view(
                view,
                chunk.position
            ));
        }

        // Verify all 797 exact columns are selectable without admitting padded perimeter chunks.
        let mut sender_full = ChunkSender::new();
        for pos in view.all_chunks_within() {
            sender_full.enqueue_chunk(pos);
        }
        let probed = std::cell::RefCell::new(FxHashSet::default());
        assert!(
            sender_full
                .prepare_batch_with(
                    view.center,
                    view,
                    7,
                    JavaMinecraftVersion::V_1_20_2,
                    usize::MAX,
                    |pos| crate::world::chunker::bedrock_column_in_view(view, pos),
                    |pos| {
                        probed.borrow_mut().insert(pos);
                        None
                    },
                    None,
                )
                .is_none()
        );
        assert_eq!(probed.into_inner().len(), 797);
    }

    #[test]
    fn java_patch_versions_share_terrain_only_for_the_same_layout() -> Result<(), &'static str> {
        use JavaMinecraftVersion::{V_26_3, V_26_4, V_26_4_1};
        use sculith_nbt::NbtCompound;
        use sculith_util::math::position::BlockPos;

        let mut batch = batch_for(Vector2::new(0, 0), 0);
        let chunk = &batch.chunks[0].chunk;
        chunk.set_block_absolute_y(0, 64, 0, Block::ICICLE.default_state.id);
        chunk.set_block_absolute_y(1, 64, 0, Block::WHITE_BANNER.default_state.id);
        chunk.edit_block_actors(|actors| {
            let mut nbt = NbtCompound::new();
            nbt.put_string("id", "minecraft:banner".into());
            nbt.put_string("CustomName", r#""terrain-marker""#.into());
            actors.insert(BlockPos::new(1, 64, 0), nbt);
            true
        });

        // Independent encodes must agree even with a remapped block and a
        // visible block actor. Only then is it safe to reuse the allocation.
        let encode = |version| {
            EncodedChunk::encode(
                &batch.chunks[0],
                version,
                BiomeRegistry::vanilla(version),
                None,
            )
        };
        let old = encode(V_26_3).ok_or("missing 26.3 terrain")?;
        let first = encode(V_26_4).ok_or("missing 26.4 terrain")?;
        let second = encode(V_26_4_1).ok_or("missing 26.4.1 terrain")?;
        assert_ne!(old.payload, first.payload);
        assert_eq!(first.payload, second.payload);
        assert!(
            first
                .payload
                .windows(b"terrain-marker".len())
                .any(|w| w == b"terrain-marker")
        );
        assert!(!first.payload.windows(b"26.4".len()).any(|w| w == b"26.4"));

        let mut local = FxHashMap::default();
        let shared = ShardMap::new();
        batch.target_version = V_26_4;
        let local_first = ChunkSender::encode_batch(&batch, &mut local);
        batch.target_version = V_26_4_1;
        let shared_first = ChunkSender::encode_batch_shared(&batch, &shared);
        let cached = ChunkSender::encode_batch(&batch, &mut local);
        assert!(std::ptr::eq(
            local_first[0].payload.as_ptr(),
            cached[0].payload.as_ptr()
        ));
        batch.target_version = V_26_4;
        let cached = ChunkSender::encode_batch_shared(&batch, &shared);
        assert!(std::ptr::eq(
            shared_first[0].payload.as_ptr(),
            cached[0].payload.as_ptr()
        ));
        batch.target_version = V_26_3;
        assert_eq!(
            ChunkSender::encode_batch(&batch, &mut local)[0].payload,
            old.payload
        );
        assert_eq!(
            ChunkSender::encode_batch_shared(&batch, &shared)[0].payload,
            old.payload
        );
        Ok(())
    }

    #[test]
    fn java_chunk_encoding_expires_when_the_same_chunk_changes() {
        let position = Vector2::new(3, -2);
        let batch = batch_for(position, 0);
        let candidate = &batch.chunks[0];
        let mut cache = FxHashMap::default();
        let encoded = ChunkSender::encode_batch(&batch, &mut cache);
        assert!(encoded[0].is_fresh_for(candidate));

        candidate
            .chunk
            .set_block_absolute_y(0, 64, 0, Block::STONE.default_state.id);
        assert!(!encoded[0].has_current_terrain());
        assert!(!encoded[0].is_fresh_for(candidate));

        let current = ChunkSender::encode_batch(&batch, &mut cache);
        assert!(current[0].is_fresh_for(candidate));
        assert_ne!(encoded[0].payload, current[0].payload);
    }

    #[tokio::test]
    async fn java_chunk_block_actor_changes_expire_cached_and_pending_signs() {
        use crate::block::entities::sign::SignText;
        use sculith_nbt::NbtCompound;
        use sculith_util::math::position::BlockPos;

        let pos = Vector2::new(0, 0);
        let mut batch = batch_for(pos, 0);
        batch.target_version = CURRENT_MC_VERSION;
        let chunk = &batch.chunks[0].chunk;
        let cell = BlockPos::new(0, 64, 0);
        chunk.set_block_absolute_y(0, 64, 0, Block::OAK_SIGN.default_state.id);
        let terrain = chunk.section.terrain_revision();
        let edit = |line: &str| {
            let mut nbt = NbtCompound::new();
            nbt.put_string("id", "minecraft:sign".into());
            let front = SignText::from_messages([
                format!("\"{line}\"").into_boxed_str(),
                "\"\"".into(),
                "\"\"".into(),
                "\"\"".into(),
            ]);
            nbt.put("front_text", front);
            nbt.put("back_text", SignText::default());
            nbt.put_bool("is_waxed", false);
            chunk.edit_block_actors(|actors| {
                actors.insert(cell, nbt);
                true
            });
        };
        let cache = ShardMap::new();
        let mut local = FxHashMap::default();
        edit("before");
        let first = ChunkSender::encode_batch_shared(&batch, &cache);
        let client = terrain_client();
        let mut sender = ChunkSender::new();
        sender.enqueue_chunk(pos);
        sender.send_quota = 1.0;

        edit("sculith-after");
        assert!(!first[0].is_fresh_for(&batch.chunks[0]));
        assert_eq!(first[0].try_queue_if_current(|| true), None);
        assert!(
            sender
                .commit_current_java_batch(&batch, &first, &client, 0)
                .is_empty()
        );
        let updated = ChunkSender::encode_batch_shared(&batch, &cache);
        let fresh = ChunkSender::encode_batch(&batch, &mut local);
        assert_eq!(updated[0].payload, fresh[0].payload);
        let marker = b"sculith-after";
        assert!(
            updated[0]
                .payload
                .windows(marker.len())
                .any(|w| w == marker)
        );

        chunk.edit_block_actors(|actors| actors.remove(&cell).is_some());
        assert_eq!(chunk.section.terrain_revision(), terrain);
        assert!(
            sender
                .commit_current_java_batch(&batch, &updated, &client, 0)
                .is_empty()
        );
        assert!(sender.pending_chunks.contains(&pos));
        assert_eq!(client.pending_bytes.load(Ordering::Acquire), 0);
        assert_eq!(sender.send_quota, 1.0);
        let removed = ChunkSender::encode_batch(&batch, &mut local);
        assert!(
            !removed[0]
                .payload
                .windows(marker.len())
                .any(|w| w == marker)
        );
        assert_eq!(
            sender.commit_current_java_batch(&batch, &removed, &client, 0),
            [pos]
        );
        assert!(sender.is_chunk_sent(&pos));
    }

    #[tokio::test]
    async fn java_chunk_block_actor_edit_defers_the_entire_batch_without_framing_it() {
        let first = Vector2::new(0, 0);
        let second = Vector2::new(1, 0);
        let mut batch = batch_for(first, 0);
        batch.target_version = CURRENT_MC_VERSION;
        batch.chunks.extend(batch_for(second, 0).chunks);
        let encoded = ChunkSender::encode_batch(&batch, &mut FxHashMap::default());
        let client = terrain_client();
        let mut sender = ChunkSender::new();
        sender.enqueue_chunk(first);
        sender.enqueue_chunk(second);
        sender.send_quota = 2.0;

        let edit = batch.chunks[1]
            .chunk
            .pending_block_entities
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        assert_eq!(encoded[1].try_queue_if_current(|| true), None);
        assert!(
            sender
                .commit_current_java_batch(&batch, &encoded, &client, 0)
                .is_empty()
        );
        drop(edit);
        assert_eq!(client.pending_bytes.load(Ordering::Acquire), 0);
        assert_eq!(sender.in_flight_batches, 0);
        assert_eq!(sender.pending_chunks.len(), 2);
        assert_eq!(sender.send_quota, 2.0);
        assert_eq!(encoded[1].try_queue_if_current(|| true), Some(true));
        assert_eq!(
            sender.commit_current_java_batch(&batch, &encoded, &client, 0),
            [first, second]
        );
    }

    #[test]
    fn bedrock_batch_moves_pending_chunks_to_sent() {
        let position = Vector2::new(3, -2);
        let chunk = ChunkData::empty_sync(position.x, position.y);
        let batch = PreparedBatch {
            chunks: vec![PreparedChunk {
                position,
                chunk: chunk.clone(),
            }],
            epoch_snapshot: 7,
            target_version: JavaMinecraftVersion::V_1_20_2,
        };
        let mut sender = ChunkSender::new();
        sender.enqueue_chunk(position);
        sender.send_quota = 1.0;

        let dispatched = sender.commit_bedrock_batch(&batch, 7);

        assert_eq!(dispatched.len(), 1);
        assert!(Arc::ptr_eq(&dispatched[0].chunk, &chunk));
        assert!(!sender.pending_chunks.contains(&position));
        assert!(sender.is_chunk_sent(&position));
        assert_eq!(sender.sent_chunks_count(), 1);
        assert_eq!(sender.send_quota, 0.0);

        let repeated = sender.commit_bedrock_batch(&batch, 7);

        assert!(repeated.is_empty());
        assert_eq!(sender.sent_chunks_count(), 1);
        assert_eq!(sender.send_quota, 0.0);
    }

    #[test]
    fn bedrock_batch_ignores_a_stale_epoch() {
        let position = Vector2::new(3, -2);
        let batch = PreparedBatch {
            chunks: vec![PreparedChunk {
                position,
                chunk: ChunkData::empty_sync(position.x, position.y),
            }],
            epoch_snapshot: 7,
            target_version: JavaMinecraftVersion::V_1_20_2,
        };
        let mut sender = ChunkSender::new();
        sender.enqueue_chunk(position);

        let dispatched = sender.commit_bedrock_batch(&batch, 8);

        assert!(dispatched.is_empty());
        assert!(sender.pending_chunks.contains(&position));
        assert_eq!(sender.sent_chunks_count(), 0);
    }

    #[test]
    fn watchers_become_ready_on_their_own_delivery() {
        let position = Vector2::new(1, 4);
        let batch = PreparedBatch {
            chunks: vec![PreparedChunk {
                position,
                chunk: ChunkData::empty_sync(position.x, position.y),
            }],
            epoch_snapshot: 0,
            target_version: JavaMinecraftVersion::V_1_20_2,
        };
        let mut first = ChunkSender::new();
        let mut second = ChunkSender::new();
        first.enqueue_chunk(position);
        second.enqueue_chunk(position);
        assert!(!first.is_chunk_ready(&position));
        assert!(!second.is_chunk_ready(&position));

        let first_dispatch = first.commit_bedrock_batch(&batch, 0);
        assert!(first.has_pending_bedrock_delivery());
        assert!(!second.has_pending_bedrock_delivery());
        assert!(!first.is_chunk_ready(&position));
        first.mark_delivered(&[(position, first_dispatch[0].delivery_token)]);
        assert!(!first.has_pending_bedrock_delivery());
        assert!(first.is_chunk_ready(&position));
        assert!(!second.is_chunk_ready(&position));

        let second_dispatch = second.commit_bedrock_batch(&batch, 0);
        assert!(!second.is_chunk_ready(&position));
        second.mark_delivered(&[(position, second_dispatch[0].delivery_token)]);
        assert!(second.is_chunk_ready(&position));

        // Re-queueing a held chunk keeps it tracked.
        first.enqueue_chunk(position);
        assert!(first.is_chunk_ready(&position));
        assert!(second.is_chunk_ready(&position));
    }

    #[test]
    fn busy_bedrock_join_batches_only_the_remaining_spawn_columns() -> Result<(), &'static str> {
        let mut sender = ChunkSender::new();
        let center = Vector2::new(0, 0);
        let view = Cylindrical::new(center, NonZero::new(5).ok_or("invalid view")?);
        for x in -1..=1 {
            for z in -1..=1 {
                sender.enqueue_chunk(Vector2::new(x, z));
            }
        }
        let prepare = |sender: &mut ChunkSender| {
            sender.prepare_batch_with(
                center,
                view,
                7,
                JavaMinecraftVersion::V_1_20_2,
                sender.bedrock_batch_limit(1500, false),
                |pos| crate::world::chunker::bedrock_column_in_view(view, pos),
                |pos| Some(ChunkData::empty_sync(pos.x, pos.y)),
                None,
            )
        };
        assert_eq!(sender.bedrock_batch_limit(1500, true), 1);
        assert_eq!(sender.bedrock_batch_limit(16, false), 16);
        let batch = prepare(&mut sender).ok_or("missing initial terrain")?;
        let sent = sender.commit_bedrock_batch(&batch, 7);
        assert_eq!(sent.len(), 5);
        assert_eq!(sender.missing_spawn_columns(), 5);
        assert!(prepare(&mut sender).is_none());
        let mut tokens: Vec<_> = sent
            .iter()
            .map(|c| (c.position, c.delivery_token))
            .collect();
        let (pos, token) = tokens.pop().ok_or("missing column")?;
        sender.mark_delivered(&tokens);
        assert_eq!(sender.bedrock_batch_limit(1500, false), 0);
        sender.fail_delivery(&[(pos, token, DeliveryFailure::Deferred)]);
        assert_eq!(sender.missing_spawn_columns(), 1);
        let retry = prepare(&mut sender).ok_or("missing retry")?;
        let sent = sender.commit_bedrock_batch(&retry, 7);
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].position, pos);
        sender.mark_delivered(&[(pos, sent[0].delivery_token)]);
        assert_eq!(sender.missing_spawn_columns(), 0);
        assert_eq!(sender.bedrock_batch_limit(1500, false), 1);
        Ok(())
    }

    #[test]
    fn stale_bedrock_delivery_cannot_clear_a_newer_batchs_marker() {
        // A world change resets the sender and re-sends the same relative position
        // under a new epoch while the old dispatch is still awaiting send_chunks.
        let position = Vector2::new(5, -1);
        let mut sender = ChunkSender::new();

        sender.enqueue_chunk(position);
        let stale = sender.commit_bedrock_batch(&batch_for(position, 0), 0);

        sender.reset();
        sender.enqueue_chunk(position);
        sender.commit_bedrock_batch(&batch_for(position, 1), 1);
        assert!(!sender.is_chunk_ready(&position));

        let delivered = sender.mark_delivered(&[(position, stale[0].delivery_token)]);

        assert!(delivered.is_empty());
        assert!(!sender.is_chunk_ready(&position));
    }

    #[test]
    fn same_epoch_re_enqueue_keeps_its_own_delivery_marker() {
        // Re-enqueueing within one epoch dispatches the position again while the
        // first task is still awaiting send_chunks.
        let position = Vector2::new(-3, 8);
        let mut sender = ChunkSender::new();

        sender.enqueue_chunk(position);
        let first = sender.commit_bedrock_batch(&batch_for(position, 0), 0);

        sender.enqueue_chunk(position);
        let second = sender.commit_bedrock_batch(&batch_for(position, 0), 0);
        assert_ne!(first[0].delivery_token, second[0].delivery_token);
        assert!(sender.still_awaits_bedrock_delivery(position, first[0].delivery_token));
        assert!(sender.still_awaits_bedrock_delivery(position, second[0].delivery_token));
        assert!(!sender.is_chunk_ready(&position));

        // First task finishes last: its token is superseded, nothing clears.
        let delivered = sender.mark_delivered(&[(position, first[0].delivery_token)]);
        assert!(delivered.is_empty());
        assert!(!sender.still_awaits_bedrock_delivery(position, first[0].delivery_token));
        assert!(!sender.is_chunk_ready(&position));

        let delivered = sender.mark_delivered(&[(position, second[0].delivery_token)]);
        assert_eq!(delivered, vec![position]);
        assert!(sender.is_chunk_ready(&position));
    }

    #[test]
    fn re_enqueue_during_dispatch_is_not_counted_ready() {
        let position = Vector2::new(2, 2);
        let mut sender = ChunkSender::new();

        sender.enqueue_chunk(position);
        let first = sender.commit_bedrock_batch(&batch_for(position, 0), 0);
        sender.enqueue_chunk(position);

        assert_eq!(sender.ready_chunks_count(), 0);
        assert!(!sender.is_chunk_ready(&position));

        sender.mark_delivered(&[(position, first[0].delivery_token)]);
        assert_eq!(sender.ready_chunks_count(), 1);
    }

    #[test]
    fn deferred_first_delivery_is_pending_again() {
        let position = Vector2::new(4, 0);
        let mut sender = ChunkSender::new();

        sender.enqueue_chunk(position);
        let dispatch = sender.commit_bedrock_batch(&batch_for(position, 0), 0);
        sender.fail_delivery(&[(
            position,
            dispatch[0].delivery_token,
            DeliveryFailure::Deferred,
        )]);

        assert!(sender.pending_chunks.contains(&position));
        assert!(!sender.is_chunk_sent(&position));
    }

    #[test]
    fn cancelled_delivery_is_parked_then_retried() {
        let position = Vector2::new(-1, 6);
        let mut sender = ChunkSender::new();

        sender.enqueue_chunk(position);
        let dispatch = sender.commit_bedrock_batch(&batch_for(position, 0), 0);
        sender.fail_delivery(&[(
            position,
            dispatch[0].delivery_token,
            DeliveryFailure::Cancelled,
        )]);

        assert!(!sender.pending_chunks.contains(&position));
        assert!(!sender.is_chunk_sent(&position));

        for _ in 1..CANCELLED_RETRY_TICKS {
            sender.batch_tick += 1;
            sender.release_parked();
            assert!(!sender.pending_chunks.contains(&position));
        }
        sender.batch_tick += 1;
        sender.release_parked();
        assert!(sender.pending_chunks.contains(&position));
    }

    #[test]
    fn cancelled_java_chunk_is_parked() {
        let position = Vector2::new(9, -9);
        let batch = batch_for(position, 3);
        let mut sender = ChunkSender::new();
        sender.enqueue_chunk(position);

        sender.cancel_pending(&batch, 3, &[position]);

        assert!(!sender.pending_chunks.contains(&position));
        assert!(sender.parked_chunks.contains_key(&position));
    }

    #[test]
    fn java_chunk_that_never_encodes_is_dropped_after_bounded_attempts() {
        let position = Vector2::new(4, 4);
        let batch = batch_for(position, 0);
        let mut sender = ChunkSender::new();
        sender.enqueue_chunk(position);

        for attempt in 1..=MAX_ENCODE_ATTEMPTS {
            assert!(sender.pending_chunks.contains(&position));
            sender.settle_unencoded(&batch, &[]);
            assert_eq!(
                sender.pending_chunks.contains(&position),
                attempt < MAX_ENCODE_ATTEMPTS
            );
        }
    }

    #[test]
    fn re_enqueue_or_reset_drops_a_parked_chunk() {
        let position = Vector2::new(2, -7);
        let mut sender = ChunkSender::new();
        sender.enqueue_chunk(position);
        sender.cancel_pending(&batch_for(position, 0), 0, &[position]);

        // A republish sends now instead of waiting.
        sender.enqueue_chunk(position);
        assert!(sender.pending_chunks.contains(&position));
        assert!(!sender.parked_chunks.contains_key(&position));

        // A stale queue entry cannot release a later park early.
        sender.batch_tick += 1;
        sender.cancel_pending(&batch_for(position, 0), 0, &[position]);
        sender.batch_tick += CANCELLED_RETRY_TICKS - 1;
        sender.release_parked();
        assert!(!sender.pending_chunks.contains(&position));

        sender.reset();
        assert!(sender.parked_chunks.is_empty());
    }

    #[test]
    fn unencodable_delivery_gives_up_after_bounded_attempts() {
        let position = Vector2::new(7, 7);
        let mut sender = ChunkSender::new();
        sender.enqueue_chunk(position);

        for attempt in 1..=MAX_ENCODE_ATTEMPTS {
            let dispatch = sender.commit_bedrock_batch(&batch_for(position, 0), 0);
            assert_eq!(dispatch.len(), 1);
            sender.fail_delivery(&[(
                position,
                dispatch[0].delivery_token,
                DeliveryFailure::Unencodable,
            )]);
            assert_eq!(
                sender.pending_chunks.contains(&position),
                attempt < MAX_ENCODE_ATTEMPTS
            );
        }

        assert!(!sender.is_chunk_sent(&position));
        assert!(
            sender
                .commit_bedrock_batch(&batch_for(position, 0), 0)
                .is_empty()
        );
    }

    #[test]
    fn failed_resend_of_a_held_chunk_keeps_it_held() {
        let position = Vector2::new(0, -5);
        let mut sender = ChunkSender::new();

        sender.enqueue_chunk(position);
        let first = sender.commit_bedrock_batch(&batch_for(position, 0), 0);
        sender.mark_delivered(&[(position, first[0].delivery_token)]);

        sender.enqueue_chunk(position);
        let resend = sender.commit_bedrock_batch(&batch_for(position, 0), 0);
        let ready = sender.fail_delivery(&[(
            position,
            resend[0].delivery_token,
            DeliveryFailure::Cancelled,
        )]);

        // Entities that appeared while the resend was in flight need pairing now
        assert_eq!(ready, [position]);
        assert!(sender.is_chunk_ready(&position));
        assert!(sender.parked_chunks.contains_key(&position));
    }

    #[test]
    fn failed_redispatch_keeps_chunk_sent_while_an_earlier_one_is_in_flight() {
        let position = Vector2::new(1, 1);
        let mut sender = ChunkSender::new();

        sender.enqueue_chunk(position);
        let first = sender.commit_bedrock_batch(&batch_for(position, 0), 0);
        sender.enqueue_chunk(position);
        let second = sender.commit_bedrock_batch(&batch_for(position, 0), 0);

        sender.fail_delivery(&[(
            position,
            second[0].delivery_token,
            DeliveryFailure::Cancelled,
        )]);
        assert!(sender.is_chunk_sent(&position));

        // The earlier dispatch then queues the chunk
        let delivered = sender.mark_delivered(&[(position, first[0].delivery_token)]);
        assert_eq!(delivered, vec![position]);
        assert!(sender.is_chunk_ready(&position));
    }

    #[test]
    fn earlier_dispatch_delivered_before_a_failed_redispatch_keeps_chunk_held() {
        let position = Vector2::new(1, 2);
        let mut sender = ChunkSender::new();

        sender.enqueue_chunk(position);
        let first = sender.commit_bedrock_batch(&batch_for(position, 0), 0);
        sender.enqueue_chunk(position);
        let second = sender.commit_bedrock_batch(&batch_for(position, 0), 0);

        sender.mark_delivered(&[(position, first[0].delivery_token)]);
        sender.fail_delivery(&[(
            position,
            second[0].delivery_token,
            DeliveryFailure::Deferred,
        )]);

        assert!(sender.is_chunk_ready(&position));
        assert!(sender.pending_chunks.contains(&position));
    }

    #[test]
    fn out_of_band_send_and_re_enqueue_leave_no_parked_entry() {
        let position = Vector2::new(6, 6);
        let mut sender = ChunkSender::new();
        sender.enqueue_chunk(position);
        sender.cancel_pending(&batch_for(position, 0), 0, &[position]);

        sender.mark_sent_out_of_band(position);
        sender.batch_tick += CANCELLED_RETRY_TICKS;
        sender.release_parked();

        assert!(!sender.pending_chunks.contains(&position));
    }

    #[test]
    fn cancelled_redispatch_waits_for_its_retry_tick() {
        let position = Vector2::new(-4, -4);
        let mut sender = ChunkSender::new();

        sender.enqueue_chunk(position);
        let dispatch = sender.commit_bedrock_batch(&batch_for(position, 0), 0);
        sender.enqueue_chunk(position);
        sender.fail_delivery(&[(
            position,
            dispatch[0].delivery_token,
            DeliveryFailure::Cancelled,
        )]);

        assert!(!sender.pending_chunks.contains(&position));
        assert!(sender.parked_chunks.contains_key(&position));
    }

    fn batch_for(position: Vector2<i32>, epoch_snapshot: u32) -> PreparedBatch {
        PreparedBatch {
            chunks: vec![PreparedChunk {
                position,
                chunk: ChunkData::empty_sync(position.x, position.y),
            }],
            epoch_snapshot,
            target_version: JavaMinecraftVersion::V_1_20_2,
        }
    }
}
