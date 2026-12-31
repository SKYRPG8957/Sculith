//! Snapshot live actors before ticking them. Hoppers sharing a vertical inventory
//! must see one another in registration order, even across a worker batch boundary.

use std::{ops::Range, sync::Arc};

use indexmap::IndexMap;
use rayon::prelude::*;
use rustc_hash::FxBuildHasher;
use sculith_util::math::position::BlockPos;

use crate::block::entities::{BlockEntity, hopper::HopperBlockEntity};

type Actor = Arc<dyn BlockEntity>;
pub type ChunkBlockEntities = IndexMap<BlockPos, Actor, FxBuildHasher>;

const BATCH: usize = 16;

#[derive(Default)]
pub(super) struct BlockEntityTicks {
    actors: Vec<Actor>,
    batches: Vec<Range<usize>>,
}

impl BlockEntityTicks {
    pub(super) fn add_chunk(&mut self, chunk: &ChunkBlockEntities) {
        if chunk.is_empty() {
            return;
        }
        if chunk.len() <= BATCH {
            self.add_group(chunk.values());
            return;
        }

        // An upper hopper can push into its neighbour, while the lower one can
        // pull from it. Do not serialize unrelated columns in dense farms.
        let mut hoppers = Vec::new();
        for (pos, actor) in chunk {
            if actor.as_any().is::<HopperBlockEntity>() {
                hoppers.push(((pos.0.x, pos.0.z), actor));
            } else {
                self.add_group(std::iter::once(actor));
            }
        }
        // A stable sort keeps the installation order within each column.
        hoppers.sort_by_key(|&(column, _)| column);
        for column in hoppers.chunk_by(|a, b| a.0 == b.0) {
            self.add_group(column.iter().map(|&(_, actor)| actor));
        }
    }

    fn add_group<'a>(&mut self, group: impl Iterator<Item = &'a Actor>) {
        let start = self.actors.len();
        self.actors.extend(group.cloned());
        let end = self.actors.len();
        if let Some(last) = self.batches.last_mut()
            && end - last.start <= BATCH
        {
            last.end = end;
        } else {
            self.batches.push(start..end);
        }
    }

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
    fn a_tall_stack_stays_together_without_serializing_its_neighbours() {
        let height = 41;
        let mut chunk = ChunkBlockEntities::default();
        for y in (0..height).rev() {
            add(&mut chunk, BlockPos::new(0, y, 0));
            add(&mut chunk, BlockPos::new(1 + y % 15, y / 15, 0));
        }
        let mut ticks = BlockEntityTicks::default();
        ticks.add_chunk(&chunk);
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
