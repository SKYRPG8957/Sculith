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
        chunk_sender::{DeliveryFailure, DispatchedChunk},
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
    fn remember(&mut self, chunks: &[DispatchedChunk]) {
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

    fn enqueue(
        &self,
        sender: &mut ChunkSender,
        notices: impl Iterator<Item = (Vector2<i32>, Weak<ChunkData>)>,
    ) {
        for (position, chunk) in notices {
            // A regional batch can select a published column before the world
            // tick drains its load notice. A different allocation is new terrain.
            let already_selected = sender.is_chunk_sent(&position)
                && self
                    .0
                    .get(&position)
                    .is_some_and(|selected| selected.chunk.ptr_eq(&chunk));
            if !already_selected && chunk.strong_count() != 0 {
                sender.enqueue_chunk(position);
            }
        }
    }

    fn forget_exhausted(
        &mut self,
        sender: &ChunkSender,
        failures: &[(Vector2<i32>, u64, DeliveryFailure)],
    ) {
        // A failed replacement may leave the previous column held. Accept a
        // future load notice for the replacement once its own retries run out.
        for &(position, token, failure) in failures {
            if failure == DeliveryFailure::Unencodable
                && !sender.pending_chunks.contains(&position)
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

    pub(crate) fn forget_terrain_loads(&self, retired: &[Vector2<i32>]) {
        if !retired.is_empty()
            && self.is_current_protocol()
            && let Some(loads) = self.terrain_loads()
        {
            let mut loads = loads.lock().unwrap_or_else(PoisonError::into_inner);
            for position in retired {
                loads.0.remove(position);
            }
        }
    }

    pub(crate) fn forget_exhausted_terrain_loads(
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
                .forget_exhausted(sender, failures);
        }
    }

    pub(crate) fn clear_terrain_loads(&self) {
        TERRAIN_LOADS.remove(&self.terrain_loads_key());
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
    use crate::net::chunk_sender::{PreparedBatch, PreparedChunk};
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
            loads.forget_exhausted(&sender, &failure);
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
