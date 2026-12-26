use std::sync::{
    Arc, LazyLock, Mutex, PoisonError, Weak,
    atomic::Ordering::{AcqRel, Acquire, Release},
};

use rustc_hash::{FxBuildHasher, FxHashMap};
use sculith_util::{host_static::HostStatic, math::vector2::Vector2, shard_map::ShardMap};
use sculith_world::chunk::ChunkData;

use crate::{
    net::{
        ChunkSender,
        chunk_sender::{DeliveryFailure, DispatchedChunk, PreparedChunk},
    },
    server::TickDeadline,
};

use super::BedrockClient;

// Keep the connection and its activity layout compatible with native plugins.
type TerrainLoadsByClient = ShardMap<(usize, u64), Arc<Mutex<TerrainLoads>>, FxBuildHasher>;
pub static TERRAIN_LOADS: HostStatic<LazyLock<TerrainLoadsByClient>> =
    HostStatic::new(LazyLock::new(ShardMap::default));

struct SelectedTerrainLoad {
    chunk: Weak<ChunkData>,
    token: u64,
}

#[derive(Default)]
pub struct TerrainLoads(FxHashMap<Vector2<i32>, SelectedTerrainLoad>);

impl TerrainLoads {
    pub(crate) fn remember(&mut self, chunks: &[DispatchedChunk]) {
        self.0.extend(chunks.iter().map(|chunk| {
            (
                chunk.position,
                SelectedTerrainLoad {
                    chunk: Arc::downgrade(&chunk.chunk),
                    token: chunk.delivery_token,
                },
            )
        }));
    }

    /// A publisher can drop a column while the wider entity watch still holds it.
    /// Keep the weak identity of a delivered column only for ordering its return.
    /// Failed or in-flight sends must never become a record of a previous visit.
    pub(crate) fn retire(
        &mut self,
        sender: &ChunkSender,
        retired: &[Vector2<i32>],
        unwatched: &[Vector2<i32>],
    ) {
        for &position in retired {
            if sender.has_unconfirmed_dispatch(position) {
                self.0.remove(&position);
            }
        }
        for position in unwatched {
            self.0.remove(position);
        }
    }

    pub(crate) fn visited(&self, position: Vector2<i32>) -> bool {
        self.0
            .get(&position)
            .is_some_and(|load| load.chunk.strong_count() != 0)
    }

    pub(crate) fn is_returning(&self, sender: &ChunkSender, candidate: &PreparedChunk) -> bool {
        !sender.is_chunk_sent(&candidate.position)
            && self
                .0
                .get(&candidate.position)
                .is_some_and(|selected| selected.chunk.as_ptr() == Arc::as_ptr(&candidate.chunk))
    }

    fn enqueue(
        &mut self,
        sender: &mut ChunkSender,
        notices: impl Iterator<Item = (Vector2<i32>, Weak<ChunkData>)>,
    ) {
        for (position, chunk) in notices {
            // A regional batch can select a published column before the world
            // tick drains its load notice. A different allocation is new terrain.
            if chunk.strong_count() == 0 {
                continue;
            }
            if let Some(selected) = self.0.get(&position) {
                if !selected.chunk.ptr_eq(&chunk) {
                    // A still-live old allocation must not hide its replacement
                    // from the cheap visited check after a fallback is selected.
                    self.0.remove(&position);
                } else if sender.is_chunk_sent(&position) {
                    continue;
                }
            }
            sender.enqueue_chunk(position);
        }
    }

    fn forget_failed(
        &mut self,
        sender: &ChunkSender,
        failures: &[(Vector2<i32>, u64, DeliveryFailure)],
    ) {
        // A failed first delivery isn't a visit. A failed replacement may
        // leave the old column held: allow new notices once retries run out.
        for &(position, token, failure) in failures {
            if (!sender.is_chunk_sent(&position)
                || (failure == DeliveryFailure::Unencodable
                    && !sender.pending_chunks.contains(&position)))
                && self
                    .0
                    .get(&position)
                    .is_some_and(|load| load.token == token)
            {
                self.0.remove(&position);
            }
        }
    }
}

impl BedrockClient {
    pub(crate) fn begin_chunk_view(&self) -> u64 {
        self.activity
            .chunk_view_revision
            .fetch_add(1, AcqRel)
            .wrapping_add(1)
    }

    pub(crate) fn publish_chunk_view(&self, revision: u64) {
        self.activity
            .published_chunk_view
            .fetch_max(revision, Release);
    }

    pub(crate) fn chunk_view_revision(&self) -> u64 {
        self.activity.chunk_view_revision.load(Acquire)
    }

    pub(crate) fn chunk_view_published(&self) -> bool {
        let published = self.activity.published_chunk_view.load(Acquire);
        published != 0 && published == self.chunk_view_revision()
    }

    /// The chunk sender lock serializes the world and regional callers.
    pub(crate) fn claim_chunk_step(&self, deadline: Option<TickDeadline>) -> bool {
        TickDeadline::claim(&self.activity.last_chunk_step, deadline)
    }

    /// Called under the sender lock before another tick can handle load notices.
    pub(crate) fn remember_terrain_loads(&self, chunks: &[DispatchedChunk]) {
        if chunks.is_empty() || !self.is_current_protocol() {
            return;
        }
        let loads = {
            let loads = TERRAIN_LOADS.entry(self.terrain_loads_key());
            if self.is_closed() || self.player.load().as_ref().is_none() {
                return;
            }
            Arc::clone(&loads.or_default())
        };
        loads
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remember(chunks);
    }

    pub(crate) fn enqueue_terrain_loads(
        &self,
        sender: &mut ChunkSender,
        notices: impl Iterator<Item = (Vector2<i32>, Weak<ChunkData>)>,
    ) {
        let Some(loads) = self.terrain_loads() else {
            TerrainLoads::default().enqueue(sender, notices);
            return;
        };
        loads
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .enqueue(sender, notices);
    }

    pub(crate) fn retire_terrain_loads(
        &self,
        sender: &ChunkSender,
        retired: &[Vector2<i32>],
        unwatched: &[Vector2<i32>],
    ) {
        if !(retired.is_empty() && unwatched.is_empty())
            && self.is_current_protocol()
            && let Some(loads) = self.terrain_loads()
        {
            loads
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .retire(sender, retired, unwatched);
        }
    }

    pub(crate) fn forget_failed_terrain_loads(
        &self,
        sender: &ChunkSender,
        failures: &[(Vector2<i32>, u64, DeliveryFailure)],
    ) {
        if !failures.is_empty()
            && self.is_current_protocol()
            && let Some(loads) = self.terrain_loads()
        {
            loads
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .forget_failed(sender, failures);
        }
    }

    pub(crate) fn clear_terrain_loads(&self) {
        TERRAIN_LOADS.remove(&self.terrain_loads_key());
    }

    pub(crate) fn try_terrain_history(&self) -> Option<Arc<Mutex<TerrainLoads>>> {
        TERRAIN_LOADS
            .try_get(&self.terrain_loads_key())
            .present()
            .map(|loads| Arc::clone(loads.value()))
    }

    fn terrain_loads(&self) -> Option<Arc<Mutex<TerrainLoads>>> {
        TERRAIN_LOADS
            .get(&self.terrain_loads_key())
            .map(|loads| Arc::clone(loads.value()))
    }

    fn terrain_loads_key(&self) -> (usize, u64) {
        (std::ptr::from_ref(self).addr(), self.id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::net::chunk_sender::PreparedBatch;
    use sculith_data::packet::CURRENT_MC_VERSION;
    use sculith_world::level::SyncChunk;

    fn batch_for(chunk: &SyncChunk) -> PreparedBatch {
        PreparedBatch {
            chunks: vec![PreparedChunk {
                position: Vector2::new(chunk.x, chunk.z),
                chunk: chunk.clone(),
            }],
            epoch_snapshot: 0,
            target_version: CURRENT_MC_VERSION,
        }
    }

    #[test]
    fn only_delivered_watched_allocations_count_as_visits() -> Result<(), &'static str> {
        let chunk = ChunkData::empty_sync(-13, 2);
        let batch = batch_for(&chunk);
        let candidate = batch.chunks.first().ok_or("no candidate")?;
        let position = candidate.position;
        let mut sender = ChunkSender::new();
        let mut loads = TerrainLoads::default();
        sender.enqueue_chunk(position);
        let sent = sender.commit_bedrock_batch(&batch, 0);
        loads.remember(&sent);
        let token = sent.first().ok_or("no delivery")?.delivery_token;
        sender.mark_delivered(&[(position, token)]);
        assert!(!loads.is_returning(&sender, candidate));

        loads.retire(&sender, &[position], &[]);
        sender.retire_chunk(position);
        assert!(loads.is_returning(&sender, candidate));
        assert!(!sender.is_chunk_ready(&position));
        loads.enqueue(
            &mut sender,
            std::iter::once((position, Arc::downgrade(&chunk))),
        );
        assert!(sender.pending_chunks.contains(&position));
        let replacement = batch_for(&ChunkData::empty_sync(-13, 2));
        assert!(!loads.is_returning(&sender, &replacement.chunks[0]));

        // No publisher transition occurs when the outer watch catches up.
        loads.retire(&sender, &[], &[position]);
        assert!(loads.0.is_empty());
        Ok(())
    }

    #[test]
    fn live_replacement_clears_a_retired_visit_before_selection() -> Result<(), &'static str> {
        let chunk = ChunkData::empty_sync(7, -1);
        let position = Vector2::new(chunk.x, chunk.z);
        let mut sender = ChunkSender::new();
        let mut loads = TerrainLoads::default();
        sender.enqueue_chunk(position);
        let deliveries = sender.commit_bedrock_batch(&batch_for(&chunk), 0);
        loads.remember(&deliveries);
        let token = deliveries.first().ok_or("no dispatch")?.delivery_token;
        sender.mark_delivered(&[(position, token)]);
        loads.retire(&sender, &[position], &[]);
        sender.retire_chunk(position);

        loads.enqueue(
            &mut sender,
            [(position, Weak::new()), (position, Arc::downgrade(&chunk))].into_iter(),
        );
        assert!(loads.visited(position));
        let replacement = ChunkData::empty_sync(chunk.x, chunk.z);
        loads.enqueue(
            &mut sender,
            std::iter::once((position, Arc::downgrade(&replacement))),
        );
        assert!(!loads.visited(position));
        assert!(sender.pending_chunks.contains(&position));
        assert!(!sender.is_chunk_ready(&position));
        Ok(())
    }

    #[test]
    fn a_retired_dispatch_cannot_demote_its_own_retry() -> Result<(), &'static str> {
        let batch = batch_for(&ChunkData::empty_sync(15, -1));
        let candidate = batch.chunks.first().ok_or("no candidate")?;
        let pos = candidate.position;
        for held in [false, true] {
            for failure in [
                None,
                Some(DeliveryFailure::Deferred),
                Some(DeliveryFailure::Cancelled),
                Some(DeliveryFailure::Unencodable),
            ] {
                let mut sender = ChunkSender::new();
                let mut loads = TerrainLoads::default();
                if held {
                    sender.mark_sent_out_of_band(pos);
                }
                sender.enqueue_chunk(pos);
                let sent = sender.commit_bedrock_batch(&batch, 0);
                loads.remember(&sent);
                let token = sent.first().ok_or("no delivery")?.delivery_token;
                if let Some(failure) = failure {
                    let failures = [(pos, token, failure)];
                    sender.fail_delivery(&failures);
                    loads.forget_failed(&sender, &failures);
                }
                loads.retire(&sender, &[pos], &[]);
                sender.retire_chunk(pos);
                assert!(sender.mark_delivered(&[(pos, token)]).is_empty());
                assert!(!loads.is_returning(&sender, candidate));
            }
        }
        Ok(())
    }

    #[test]
    fn late_load_notice_does_not_repeat_a_selected_bedrock_column() -> Result<(), &'static str> {
        let position = Vector2::new(19, 0);
        let chunk = ChunkData::empty_sync(position.x, position.y);
        let replacement = ChunkData::empty_sync(position.x, position.y);
        let mut sender = ChunkSender::new();
        let mut loads = TerrainLoads::default();
        sender.enqueue_chunk(position);
        let dispatched = sender.commit_bedrock_batch(&batch_for(&chunk), 0);
        let delivery = dispatched.first().ok_or("column was not dispatched")?;
        loads.remember(&dispatched);

        loads.enqueue(
            &mut sender,
            std::iter::once((position, Arc::downgrade(&chunk))),
        );
        assert!(sender.pending_chunks.is_empty());
        assert_eq!(
            sender.mark_delivered(&[(position, delivery.delivery_token)]),
            [position]
        );
        loads.enqueue(
            &mut sender,
            std::iter::once((position, Arc::downgrade(&chunk))),
        );
        assert!(sender.pending_chunks.is_empty());

        loads.enqueue(
            &mut sender,
            std::iter::once((position, Arc::downgrade(&replacement))),
        );
        assert!(sender.pending_chunks.contains(&position));
        assert!(sender.retire_chunk(position));
        loads.enqueue(
            &mut sender,
            std::iter::once((position, Arc::downgrade(&chunk))),
        );
        assert!(sender.pending_chunks.contains(&position));
        Ok(())
    }

    #[test]
    fn republished_bedrock_column_can_retry_after_a_failed_replacement() -> Result<(), &'static str>
    {
        let position = Vector2::new(19, 0);
        let replacement = ChunkData::empty_sync(position.x, position.y);
        let batch = batch_for(&replacement);
        let mut sender = ChunkSender::new();
        sender.mark_sent_out_of_band(position);
        sender.enqueue_chunk(position);
        let mut loads = TerrainLoads::default();

        // Start with a held column and exhaust the encode retries for its replacement.
        for _ in 0..3 {
            let dispatched = sender.commit_bedrock_batch(&batch, 0);
            let delivery = dispatched.first().ok_or("replacement was not dispatched")?;
            loads.remember(&dispatched);
            let failure = [(
                position,
                delivery.delivery_token,
                DeliveryFailure::Unencodable,
            )];
            sender.fail_delivery(&failure);
            loads.forget_failed(&sender, &failure);
        }
        assert!(sender.is_chunk_ready(&position));
        assert!(sender.pending_chunks.is_empty());
        loads.enqueue(
            &mut sender,
            std::iter::once((position, Arc::downgrade(&replacement))),
        );
        assert!(sender.pending_chunks.contains(&position));
        Ok(())
    }
}
