//! Snapshot the actors before inspecting the inventories touched by hopper transfers.
//! Each connected set stays on one worker, including chains crossing chunk edges.

use std::{
    ops::Range,
    sync::{Arc, atomic::Ordering},
};

use indexmap::IndexMap;
use rayon::prelude::*;
use rustc_hash::{FxBuildHasher, FxHashMap};
use sculith_data::{BlockId, BlockStateId, block_properties::HopperLikeProperties};
use sculith_util::math::position::BlockPos;

use crate::block::{
    blocks::chests::ChestLink,
    entities::{
        BlockEntity,
        hopper::{HopperBlockEntity, to_offset},
    },
};

type Actor = Arc<dyn BlockEntity>;
pub type ChunkBlockEntities = IndexMap<BlockPos, Actor, FxBuildHasher>;

const BATCH: usize = 16;

#[derive(Default)]
pub(super) struct BlockEntityTicks {
    actors: Vec<Actor>,
}

pub(super) struct PlannedTicks {
    actors: Vec<Actor>,
    batches: Vec<Range<usize>>,
}

impl BlockEntityTicks {
    pub(super) fn add_chunk(&mut self, chunk: &ChunkBlockEntities) {
        self.actors.extend(chunk.values().cloned());
    }

    pub(super) fn plan(
        mut self,
        state_at: impl Fn(&BlockPos) -> Option<BlockStateId>,
    ) -> PlannedTicks {
        let count = self.actors.len();
        if self
            .actors
            .iter()
            .all(|actor| !actor.as_any().is::<HopperBlockEntity>())
        {
            return PlannedTicks {
                actors: self.actors,
                batches: (0..count)
                    .step_by(BATCH)
                    .map(|start| start..(start + BATCH).min(count))
                    .collect(),
            };
        }
        let mut sets = DisjointSets::new(count);
        let mut claims = FxHashMap::<BlockPos, usize>::default();
        let mut orders = vec![0; count];
        for (index, actor) in self.actors.iter().enumerate() {
            let Some(hopper) = actor.as_any().downcast_ref::<HopperBlockEntity>() else {
                continue;
            };
            let pos = hopper.position;
            orders[index] = hopper.tick_order.load(Ordering::Relaxed);
            // Block states can rotate independently of the saved block entity.
            let facing = state_at(&pos)
                .filter(|state| state.to_block().id == BlockId::HOPPER)
                .map_or(hopper.facing, |state| {
                    HopperLikeProperties::from_state_id(state).facing
                });
            let mut claim = |cell| {
                if let Some(other) = claims.insert(cell, index) {
                    sets.union(index, other);
                }
            };
            claim(pos);
            for inventory in [pos.up(), pos.offset(to_offset(&facing))] {
                claim(inventory);
                if let Some(link) =
                    state_at(&inventory).and_then(|state| ChestLink::for_half(inventory, state))
                {
                    claim(link.position);
                }
            }
        }
        if !claims.is_empty() {
            for (index, actor) in self.actors.iter().enumerate() {
                if let Some(&other) = claims.get(&actor.get_position()) {
                    sets.union(index, other);
                }
            }
        }

        let mut groups: Vec<_> = self
            .actors
            .drain(..)
            .enumerate()
            .map(|(i, actor)| (sets.find(i), orders[i], actor))
            .collect();
        // Stable for unlinked actors and for snapshots created before registration.
        groups.sort_by_key(|(root, order, _)| (*root, *order));
        let mut batches: Vec<Range<usize>> = Vec::with_capacity(count.div_ceil(BATCH));
        let mut start = 0;
        for group in groups.chunk_by(|a, b| a.0 == b.0) {
            let end = start + group.len();
            if let Some(last) = batches.last_mut()
                && end - last.start <= BATCH
            {
                last.end = end;
            } else {
                batches.push(start..end);
            }
            start = end;
        }
        self.actors
            .extend(groups.into_iter().map(|(_, _, actor)| actor));
        PlannedTicks {
            actors: self.actors,
            batches,
        }
    }
}

struct DisjointSets {
    parent: Vec<usize>,
}

impl DisjointSets {
    fn new(len: usize) -> Self {
        Self {
            parent: (0..len).collect(),
        }
    }

    fn find(&mut self, mut index: usize) -> usize {
        while self.parent[index] != index {
            self.parent[index] = self.parent[self.parent[index]];
            index = self.parent[index];
        }
        index
    }

    fn union(&mut self, a: usize, b: usize) {
        let a = self.find(a);
        let b = self.find(b);
        if a != b {
            // Keep the lower index as root so it does not depend on union order.
            self.parent[a.max(b)] = a.min(b);
        }
    }
}

impl PlannedTicks {
    pub(super) fn actors(&self) -> &[Actor] {
        &self.actors
    }

    pub(super) fn for_each(&self, tick: impl Fn(&Actor) + Sync) {
        self.batches.par_iter().for_each(|range| {
            for actor in &self.actors[range.clone()] {
                tick(actor);
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::{Actor, BATCH, BlockEntityTicks, ChunkBlockEntities};
    use crate::block::entities::hopper::HopperBlockEntity;
    use sculith_data::block_properties::FacingHopper;
    use sculith_util::math::position::BlockPos;
    use std::sync::{Arc, Mutex, PoisonError};

    fn add(chunk: &mut ChunkBlockEntities, position: BlockPos) {
        let actor: Actor = Arc::new(HopperBlockEntity::new(position, FacingHopper::Down));
        chunk.insert(position, actor);
    }

    #[test]
    fn stacked_hoppers_keep_registration_order_across_batches() {
        let top = BlockPos::new(-1, 73, -1);
        let bottom = BlockPos::new(-1, 72, -1);
        for order in [[top, bottom], [bottom, top]] {
            for dense in [false, true] {
                let mut ticks = BlockEntityTicks::default();
                let mut first = ChunkBlockEntities::default();
                for x in 0..15 {
                    add(&mut first, BlockPos::new(x, 72, -1));
                }
                ticks.add_chunk(&first);
                let mut next = ChunkBlockEntities::default();
                let removed = BlockPos::new(-2, 72, -1);
                add(&mut next, removed);
                add(&mut next, order[0]);
                if dense {
                    for x in -16..0 {
                        add(&mut next, BlockPos::new(x, 72, -2));
                    }
                }
                add(&mut next, order[1]);
                next.shift_remove(&removed);
                ticks.add_chunk(&next);
                let ticks = ticks.plan(|_| None);
                assert_eq!(ticks.actors().len(), first.len() + next.len());
                assert!(ticks.batches.len() >= 2);
                assert!(ticks.batches.iter().all(|range| range.len() <= BATCH));
                let stack = Mutex::new(Vec::new());
                ticks.for_each(|actor| {
                    let pos = actor.get_position();
                    if order.contains(&pos) {
                        stack
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .push(pos);
                    }
                });
                assert_eq!(
                    stack.into_inner().unwrap_or_else(PoisonError::into_inner),
                    order
                );
            }
        }
    }

    #[test]
    fn horizontal_chains_obey_world_registration_across_chunk_and_batch_boundaries() {
        use std::sync::atomic::Ordering;
        for reversed in [false, true] {
            let mut chunks = [
                ChunkBlockEntities::default(),
                ChunkBlockEntities::default(),
                ChunkBlockEntities::default(),
            ];
            let mut expected = Vec::new();
            for seq in 0..48 {
                let index = if reversed { 47 - seq } else { seq };
                let pos = BlockPos::new(index - 16, 70, 0);
                let hopper = Arc::new(HopperBlockEntity::new(pos, FacingHopper::East));
                hopper.tick_order.store(1 + seq as u64, Ordering::Relaxed);
                chunks[(index / 16) as usize].insert(pos, hopper);
                expected.push(pos);
            }
            for order in [[0, 1, 2], [2, 1, 0], [1, 0, 2]] {
                let mut actors = BlockEntityTicks::default();
                for index in order {
                    actors.add_chunk(&chunks[index]);
                }
                let plan = actors.plan(|_| None);
                assert_eq!(plan.batches.len(), 1);
                assert!(
                    plan.actors()
                        .iter()
                        .map(|actor| actor.get_position())
                        .eq(expected.iter().copied())
                );
            }
        }
    }

    #[test]
    fn two_hopper_outputs_claiming_one_inventory_stay_together() {
        let mut left = ChunkBlockEntities::default();
        let mut right = ChunkBlockEntities::default();
        let a = BlockPos::new(-1, 70, 0);
        let b = BlockPos::new(1, 70, 0);
        left.insert(a, Arc::new(HopperBlockEntity::new(a, FacingHopper::East)));
        for z in 1..16 {
            add(&mut left, BlockPos::new(-1, 70, z));
        }
        right.insert(b, Arc::new(HopperBlockEntity::new(b, FacingHopper::West)));
        let mut snapshot = BlockEntityTicks::default();
        snapshot.add_chunk(&left);
        snapshot.add_chunk(&right);
        let plan = snapshot.plan(|_| None);
        assert!(plan.batches.iter().any(|batch| {
            plan.actors()[batch.clone()]
                .iter()
                .filter(|actor| [a, b].contains(&actor.get_position()))
                .count()
                == 2
        }));
    }

    #[test]
    fn a_tall_stack_stays_together_without_serializing_its_neighbours() {
        let height = 41;
        let mut chunk = ChunkBlockEntities::default();
        for y in (0..height).rev() {
            add(&mut chunk, BlockPos::new(0, y, 0));
            add(&mut chunk, BlockPos::new(1 + y % 15, y / 15, 0));
        }
        let mut ticks = BlockEntityTicks::default();
        ticks.add_chunk(&chunk);
        let ticks = ticks.plan(|_| None);
        assert_eq!(ticks.actors().len(), chunk.len());
        let mut stacks = 0;
        for range in &ticks.batches {
            let batch = &ticks.actors()[range.clone()];
            if batch.iter().any(|actor| actor.get_position().0.x == 0) {
                stacks += 1;
                let ys = batch.iter().map(|actor| actor.get_position().0.y);
                assert!(ys.eq((0..height).rev()));
            } else {
                assert!(batch.len() <= BATCH);
            }
        }
        assert_eq!(stacks, 1);
    }
}

#[cfg(test)]
mod transfer;
