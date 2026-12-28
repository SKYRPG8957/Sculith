//! One-time discovery for End saves that predate the fight UUID. A terrain
//! ticket alone does not restore the actors outside the player's view.

use super::{DragonFight, EndSpike, Entity, EntityBase, World, chunks, in_arena, on_spike};
use sculith_data::entity::EntityType;
use sculith_util::math::{position::BlockPos, vector2::Vector2};
use sculith_world::chunk::{ChunkEntityData, io::region_of};
use std::sync::{Arc, PoisonError, atomic::Ordering::Relaxed};
use tokio::sync::oneshot::{self, error::TryRecvError};
use uuid::Uuid;

type Chunk = Vector2<i32>;

#[derive(Default)]
pub(super) struct Legacy {
    pub(super) regions: Vec<Chunk>,
    pending: Option<oneshot::Receiver<Encounter>>,
    pub(super) had_crystals: bool,
}

impl Legacy {
    pub(super) fn suspend(&mut self) {
        self.pending = None;
    }
}

#[derive(Default)]
struct Encounter {
    dragon: Option<(Uuid, Chunk)>,
    crystals: bool,
}

impl Encounter {
    fn live(&mut self, actors: &[Arc<dyn EntityBase>], center: Chunk, spikes: &[EndSpike]) {
        for actor in actors {
            let entity = actor.get_entity();
            if entity.is_removed() || !in_arena(center, entity.chunk_pos.load()) {
                continue;
            }
            if entity.entity_type == &EntityType::ENDER_DRAGON {
                self.dragon = Some((entity.entity_uuid, entity.chunk_pos.load()));
                break;
            }
            if entity.entity_type == &EntityType::END_CRYSTAL
                && spikes.iter().any(|s| on_spike(s, entity.pos.load()))
            {
                self.crystals = true;
            }
        }
    }

    fn saved(&mut self, chunk: &ChunkEntityData, spikes: &[EndSpike]) {
        if chunk.live.load(Relaxed) {
            return;
        }
        let column = Chunk::new(chunk.x, chunk.z);
        let data = chunk.data.lock().unwrap_or_else(PoisonError::into_inner);
        for record in data.iter() {
            let Some(id) = record.get_string("id") else {
                continue;
            };
            let kind = id.strip_prefix("minecraft:").unwrap_or(id);
            if !matches!(kind, "ender_dragon" | "end_crystal") {
                continue;
            }
            let Some(pos) = Entity::saved_position(record) else {
                continue;
            };
            if BlockPos::floored_v(pos).chunk_position() != column {
                continue;
            }
            if kind == "ender_dragon" {
                if let Some(uuid) = record.get_uuid("UUID").filter(|id| !id.is_nil()) {
                    self.dragon = Some((uuid, column));
                    break;
                }
            } else if spikes.iter().any(|s| on_spike(s, pos)) {
                self.crystals = true;
            }
        }
    }
}

impl DragonFight {
    pub(super) fn recovering_legacy(&mut self, world: &Arc<World>) -> bool {
        if self.legacy.regions.is_empty() || self.dragon_uuid.is_some() || self.dragon_killed {
            return false;
        }
        if !self.has_participant(world) {
            self.legacy.suspend();
            return true;
        }
        // Live publication and removal both take the snapshot gate. Never
        // treat a record being extracted for an arriving viewer as absent.
        let Ok(_snapshot) = world.entity_chunk_changes.snapshot.try_write() else {
            return true;
        };
        let center = self.origin.chunk_position();
        let mut encounter = if let Some(pending) = &mut self.legacy.pending {
            match pending.try_recv() {
                Ok(found) => found,
                Err(TryRecvError::Empty) => return true,
                Err(TryRecvError::Closed) => {
                    self.legacy.suspend();
                    return true;
                }
            }
        } else {
            Encounter::default()
        };
        let spikes = Self::arena_spikes(world);
        encounter.live(&world.entities.load(), center, &spikes);
        if encounter.dragon.is_none() && self.legacy.pending.is_none() {
            let mut columns = chunks::arena_positions(center);
            columns.retain(|pos| self.legacy.regions.contains(&region_of(*pos)));
            self.legacy.pending = Some(discover(world, center, columns, spikes, encounter));
            return true;
        }
        self.legacy.suspend();
        self.legacy.regions.clear();
        self.legacy.had_crystals = encounter.crystals;
        if let Some((uuid, column)) = encounter.dragon {
            self.dragon_uuid = Some(uuid);
            self.dragon_chunks.last = Some(column);
        }
        false
    }
}

fn discover(
    world: &Arc<World>,
    center: Chunk,
    columns: Vec<Chunk>,
    spikes: [EndSpike; 10],
    mut found: Encounter,
) -> oneshot::Receiver<Encounter> {
    use futures::{StreamExt, stream};

    let (sender, result) = oneshot::channel();
    let mut roster = world.entities.load_full();
    let weak = Arc::downgrade(world);
    let level = world.level.clone();
    world.level.spawn_task(async move {
        let mut reads = stream::iter(columns)
            .map(|pos| level.get_existing_entity_chunk(pos))
            .buffered(8);
        while let Some(chunk) = reads.next().await {
            if sender.is_closed() {
                return;
            }
            let Ok(chunk) = chunk else {
                // The closed result tells the fight to retry discovery.
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                return;
            };
            let Some(chunk) = chunk else {
                continue;
            };
            let Some(world) = weak.upgrade() else {
                return;
            };
            // Hold this only for the in-memory observation, never across I/O.
            let _snapshot = world.entity_chunk_changes.snapshot.read().await;
            let current = world.entities.load_full();
            if !Arc::ptr_eq(&current, &roster) {
                found.live(&current, center, &spikes);
                roster = current;
            }
            found.saved(&chunk, &spikes);
            if found.dragon.is_some() {
                break;
            }
        }
        let _ = sender.send(found);
    });
    result
}

#[cfg(test)]
mod tests {
    use super::{BlockPos, Chunk, DragonFight, Encounter, Entity, EntityType, discover};
    use crate::entity::{
        ai::test_support::world_in_dimension, decoration::end_crystal::EndCrystalEntity,
    };
    use sculith_data::dimension::Dimension;
    use sculith_util::math::vector3::Vector3;
    use std::sync::Arc;

    #[tokio::test]
    async fn a_spike_crystal_survives_discovery_during_a_viewer_handoff()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let end = || world_in_dimension(&dir, Dimension::THE_END.clone());
        let spikes = DragonFight::get_spikes();
        let spike = spikes[0];
        let pos = Vector3::new(
            f64::from(spike.center_x) + 0.5,
            f64::from(spike.height + 1),
            f64::from(spike.center_z) + 0.5,
        );
        let column = BlockPos::floored_v(pos).chunk_position();
        let first = end();
        let entity = Entity::new(first.clone(), pos, &EntityType::END_CRYSTAL);
        let uuid = entity.entity_uuid;
        assert!(first.spawn_entity(Arc::new(EndCrystalEntity::new(entity))));
        first.shutdown().await;
        drop(first);

        let world = end();
        let probe = || {
            discover(
                &world,
                Chunk::new(0, 0),
                vec![column],
                spikes,
                Encounter::default(),
            )
        };
        let parked = probe().await?;
        assert!(parked.crystals && parked.dragon.is_none());
        assert!(!world.level.is_chunk_watched(&column));
        assert!(world.get_entity_by_uuid(uuid).is_none());

        // On this single-thread runtime the registration wins before the
        // worker can inspect the now-empty record list.
        let pending = probe();
        world.level.mark_chunks_as_newly_watched(&[column]);
        world.queue_entity_chunk_changes([column]);
        world.apply_entity_chunk_changes();
        assert!(world.get_entity_by_uuid(uuid).is_some());
        let live = pending.await?;
        assert!(live.crystals && live.dragon.is_none());
        world.level.shutdown().await;
        Ok(())
    }
}
