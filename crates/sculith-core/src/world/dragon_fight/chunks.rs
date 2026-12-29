//! A terrain ticket alone does not load the saved actors. Hold one additional
//! entity-chunk reference for the fight dragon, independent of player views.

use super::{ARENA_SIZE_CHUNKS, ActiveDragon, DragonFight, World};
use futures::{StreamExt, stream};
use sculith_data::entity::EntityType;
use sculith_util::math::{position::BlockPos, vector2::Vector2};
use std::sync::{Arc, PoisonError, Weak, atomic::Ordering::Relaxed};
use tokio::sync::oneshot::{self, error::TryRecvError};
use uuid::Uuid;

type Chunk = Vector2<i32>;

#[derive(Default)]
pub(super) struct DragonChunks {
    pub(super) last: Option<Chunk>,
    watch: Option<Watch>,
    search: Search,
}

#[derive(Default)]
enum Search {
    #[default]
    Idle,
    Pending(oneshot::Receiver<Option<Chunk>>),
    Finished,
}

struct Watch {
    world: Weak<World>,
    pos: Chunk,
}

impl Drop for Watch {
    fn drop(&mut self) {
        if let Some(world) = self.world.upgrade() {
            let retired = world.level.mark_chunks_as_not_watched([self.pos]);
            if !retired.is_empty() {
                world.queue_entity_chunk_changes(retired);
            }
        }
    }
}

// The terrain ticket does not activate saved crystals. Pin only up to four
// pedestal columns and ten spike columns until the ceremony ends or pauses.
pub(super) struct RitualColumns(Vec<Watch>);

pub(super) fn pedestal_columns(center: BlockPos) -> impl Iterator<Item = Chunk> {
    let range = |v: i32| (v.saturating_sub(4) >> 4)..=(v.saturating_add(4) >> 4);
    range(center.0.x).flat_map(move |x| range(center.0.z).map(move |z| Vector2::new(x, z)))
}

impl RitualColumns {
    pub(super) fn request(world: &Arc<World>, portal: BlockPos) -> Self {
        let mut positions = Vec::with_capacity(14);
        positions.extend(pedestal_columns(portal));
        for spike in DragonFight::arena_spikes(world) {
            let column = Vector2::new(spike.center_x >> 4, spike.center_z >> 4);
            if !positions.contains(&column) {
                positions.push(column);
            }
        }
        let load = world.level.mark_chunks_as_newly_watched(&positions);
        if !load.is_empty() {
            world.request_entity_chunks(load);
        }
        let watches = positions
            .into_iter()
            .map(|pos| Watch {
                world: Arc::downgrade(world),
                pos,
            })
            .collect();
        Self(watches)
    }

    pub(super) fn ready(&self, world: &World) -> bool {
        // Publication makes a column live before its actors enter the registry.
        let Ok(_snapshot) = world.entity_chunk_changes.snapshot.try_write() else {
            return false;
        };
        self.0.iter().all(|watch| {
            world
                .level
                .try_with_watched_entity_chunk(watch.pos, |chunk| chunk.live.load(Relaxed))
                == Some(true)
        })
    }
}

impl DragonChunks {
    pub(super) fn with_hint(last: Option<Chunk>) -> Self {
        Self {
            last,
            ..Self::default()
        }
    }

    pub(super) fn suspend(&mut self) {
        self.watch = None;
        if matches!(self.search, Search::Pending(_)) {
            self.search = Search::Idle;
        }
    }

    fn watch(&mut self, world: &Arc<World>, pos: Chunk) {
        self.last = Some(pos);
        if self.watch.as_ref().is_some_and(|watch| watch.pos == pos) {
            return;
        }
        let load = world.level.mark_chunks_as_newly_watched(&[pos]);
        if !load.is_empty() {
            world.request_entity_chunks(load);
        }
        self.watch = Some(Watch {
            world: Arc::downgrade(world),
            pos,
        });
    }

    /// Keep the replacement timer paused until an absent UUID is actually missing.
    pub(super) fn restoring(&mut self, world: &Arc<World>, dragon: &ActiveDragon) -> bool {
        if let Some(actor) = world.get_entity_by_uuid(dragon.uuid) {
            let entity = actor.get_entity();
            let pos = entity.chunk_pos.load();
            if entity.entity_type == &EntityType::ENDER_DRAGON && dragon.covers(pos) {
                // A live dragon can enter cold terrain. There is no actor cache
                // to retire there, so don't load unrelated actors on every pass.
                self.last = Some(pos);
                if world.level.is_chunk_watched(&pos)
                    || world.level.get_entity_chunk_sync(&pos).is_some()
                {
                    self.watch(world, pos);
                } else {
                    self.watch = None;
                }
                self.search = Search::Idle;
            } else {
                self.suspend();
            }
            return false;
        }

        if let Some(watch) = &self.watch {
            // Residency publishes chunk.live before registering its actors.
            // Recheck both under the same gate used for ritual crystals.
            let Ok(_snapshot) = world.entity_chunk_changes.snapshot.try_write() else {
                return true;
            };
            let ready = world
                .level
                .try_with_watched_entity_chunk(watch.pos, |chunk| chunk.live.load(Relaxed));
            if ready != Some(true) || world.get_entity_by_uuid(dragon.uuid).is_some() {
                return true;
            }
            self.watch = None;
            self.last = None;
        } else if let Some(pos) = self.last.filter(|&pos| dragon.covers(pos)) {
            self.watch(world, pos);
            return true;
        }

        let found = match &mut self.search {
            Search::Idle => {
                self.search = Search::Pending(find_saved(world, dragon.uuid, dragon.center));
                return true;
            }
            Search::Pending(result) => match result.try_recv() {
                Err(TryRecvError::Empty) => return true,
                Ok(found) => found,
                Err(TryRecvError::Closed) => {
                    self.search = Search::Idle;
                    return true;
                }
            },
            Search::Finished => return false,
        };
        self.search = Search::Finished;
        if let Some(pos) = found {
            self.watch(world, pos);
            return true;
        }
        false
    }
}

pub(super) fn arena_positions(center: Chunk) -> Vec<Chunk> {
    let range = -ARENA_SIZE_CHUNKS..=ARENA_SIZE_CHUNKS;
    let mut candidates = Vec::new();
    for x in range.clone() {
        for z in range.clone() {
            candidates.push(Vector2::new(center.x + x, center.y + z));
        }
    }
    candidates.sort_unstable_by_key(|p| p.x.abs_diff(center.x).max(p.y.abs_diff(center.y)));
    candidates
}

// Old saves lack a chunk hint and a moving dragon can cross a boundary during
// a save. Look only for its UUID, once in the ticketed arena, without activating
// other chunks or waiting for storage on the world thread.
fn find_saved(world: &World, uuid: Uuid, center: Chunk) -> oneshot::Receiver<Option<Chunk>> {
    let (sender, result) = oneshot::channel();
    let level = world.level.clone();
    world.level.spawn_task(async move {
        let mut reads = stream::iter(arena_positions(center))
            .map(|pos| level.get_entity_chunk(pos))
            .buffered(8);
        while let Some(chunk) = reads.next().await {
            if sender.is_closed() {
                return;
            }
            let Ok(chunk) = chunk else {
                // An interrupted scan cannot authorize a replacement dragon.
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                return;
            };
            let found = chunk
                .data
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .iter()
                .any(|record| {
                    record.get_uuid("UUID") == Some(uuid)
                        && matches!(
                            record.get_string("id"),
                            Some("minecraft:ender_dragon" | "ender_dragon")
                        )
                });
            if found {
                let _ = sender.send(Some(Vector2::new(chunk.x, chunk.z)));
                return;
            }
        }
        let _ = sender.send(None);
    });
    result
}
