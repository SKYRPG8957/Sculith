//! Atomic changes for paired blocks and small structures across chunk boundaries.
use super::{BlockPalette, BuildAccess, ChunkData};
use crate::level::Level;
use rustc_hash::FxHashSet;
use sculith_data::BlockStateId;
use sculith_util::math::position::BlockPos;
use sculith_util::shard_map::TryResult;
use std::sync::atomic::Ordering;

#[derive(Clone, Copy, Debug)]
pub struct BlockChange {
    pub position: BlockPos,
    pub expected: BlockStateId,
    pub replacement: BlockStateId,
    pub access: BuildAccess,
}

impl BlockChange {
    fn valid(self, chunk: &ChunkData, sections: &[BlockPalette]) -> bool {
        self.expected != self.replacement && self.permitted(chunk, sections)
    }

    fn permitted(self, chunk: &ChunkData, sections: &[BlockPalette]) -> bool {
        let local = self.position.chunk_relative_position();
        let Some(y) = local
            .y
            .checked_sub(chunk.section.min_y)
            .and_then(|y| usize::try_from(y).ok())
        else {
            return false;
        };
        chunk.read_block_during_edit(sections, self.position, &|_| None) == Some(self.expected)
            && self.access.permits(
                sections,
                local.x as usize,
                y,
                local.z as usize,
                self.replacement,
            )
    }

    fn write(self, chunk: &ChunkData, sections: &mut [BlockPalette]) {
        let mut ticks = chunk
            .section
            .random_tick_sections
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        chunk.section.block_sections.mark_changed();
        chunk.write_regional_block(sections, self.position, self.replacement);
        let y = (self.position.0.y - chunk.section.min_y) as usize;
        chunk.section.update_random_tick_cache(
            &mut ticks,
            y / BlockPalette::SIZE,
            self.expected,
            self.replacement,
        );
        chunk.dirty.store(true, Ordering::Relaxed);
    }

    fn refresh_height(self, chunk: &ChunkData) {
        let local = self.position.chunk_relative_position();
        chunk.update_heightmap(
            local.x as usize,
            (local.y - chunk.section.min_y) as usize,
            local.z as usize,
        );
    }
}

// A Nether portal can replace 21 x 21 interior blocks. It requires the
// four sides of the obsidian frame, excluding the four optional corners.
const MAX_CHANGES: usize = 21 * 21;
const MAX_GUARDS: usize = 4 * 21;

fn valid_group(changes: &[BlockChange], guards: &[(BlockPos, BlockStateId)]) -> bool {
    if changes.is_empty() || changes.len() > MAX_CHANGES || guards.len() > MAX_GUARDS {
        return false;
    }
    // Small plant and End portal edits avoid allocating a set. Prepare
    // larger groups in linear time before taking any chunk locks.
    if changes.len() <= 10 {
        return changes.iter().enumerate().all(|(i, change)| {
            changes[..i].iter().all(|c| c.position != change.position)
                && guards.iter().all(|g| g.0 != change.position)
        });
    }
    let cells: FxHashSet<_> = changes.iter().map(|c| c.position).collect();
    cells.len() == changes.len() && guards.iter().all(|g| !cells.contains(&g.0))
}

impl Level {
    /// Pin both chunks until both writes finish. On contention callers correct
    /// the prediction from the unchanged world. Run callbacks after returning.
    #[must_use]
    pub fn try_change_block_pair(&self, changes: [BlockChange; 2]) -> bool {
        let [a, b] = changes.map(|change| change.position.chunk_position());
        let TryResult::Present(first) = self.loaded_chunks.try_get(&a) else {
            return false;
        };
        if a == b {
            return change_pair(&first, &first, changes);
        }
        let TryResult::Present(second) = self.loaded_chunks.try_get(&b) else {
            return false;
        };
        change_pair(&first, &second, changes)
    }

    /// Commit a bounded structure while its supporting blocks are still
    /// intact. Run callbacks after returning, with all chunk locks released.
    #[must_use]
    pub fn try_change_block_group(
        &self,
        changes: &[BlockChange],
        guards: &[(BlockPos, BlockStateId)],
    ) -> bool {
        const CHUNKS: usize = 4;
        if !valid_group(changes, guards) {
            return false;
        }
        let mut keys = Vec::with_capacity(CHUNKS);
        let mut indices = [0_u8; MAX_CHANGES + MAX_GUARDS];
        let positions = changes
            .iter()
            .map(|c| c.position)
            .chain(guards.iter().map(|g| g.0));
        for (i, position) in positions.enumerate() {
            let key = position.chunk_position();
            let index = keys.iter().position(|&k| k == key).unwrap_or(keys.len());
            if index == keys.len() {
                if index == CHUNKS {
                    return false;
                }
                keys.push(key);
            }
            indices[i] = index as u8; // At most four pinned chunks.
        }

        let mut chunks = Vec::with_capacity(keys.len());
        for key in keys {
            let TryResult::Present(chunk) = self.loaded_chunks.try_get(&key) else {
                return false;
            };
            chunks.push(chunk);
        }
        let mut palettes = Vec::with_capacity(chunks.len());
        for chunk in &chunks {
            let Ok(palette) = chunk.section.block_sections.palettes.try_write() else {
                return false;
            };
            palettes.push(palette);
        }
        let (targets, supports) = indices.split_at(changes.len());
        for (&(pos, expected), index) in
            guards.iter().zip(supports.iter().copied().map(usize::from))
        {
            if chunks[index].read_block_during_edit(&palettes[index], pos, &|_| None)
                != Some(expected)
            {
                return false;
            }
        }
        let indexed = changes.iter().zip(targets.iter().copied().map(usize::from));
        if !indexed
            .clone()
            .all(|(change, index)| change.permitted(&chunks[index], &palettes[index]))
        {
            return false;
        }
        for (change, index) in indexed.clone() {
            if change.expected != change.replacement {
                change.write(&chunks[index], &mut palettes[index]);
            }
        }
        drop(palettes);
        for (change, index) in indexed {
            if change.expected != change.replacement {
                change.refresh_height(&chunks[index]);
            }
        }
        true
    }
}

fn change_pair(first: &ChunkData, second: &ChunkData, [a, b]: [BlockChange; 2]) -> bool {
    let p = a.position.0;
    let q = b.position.0;
    if u64::from(p.x.abs_diff(q.x)) + u64::from(p.y.abs_diff(q.y)) + u64::from(p.z.abs_diff(q.z))
        != 1
    {
        return false;
    }
    let Ok(mut left) = first.section.block_sections.palettes.try_write() else {
        return false;
    };
    if !a.valid(first, &left) {
        return false;
    }
    if std::ptr::eq(first, second) {
        if !b.valid(first, &left) {
            return false;
        }
        a.write(first, &mut left);
        b.write(first, &mut left);
    } else {
        // Opposite directions may be edited concurrently. Never wait for
        // another palette while holding this one.
        let Ok(mut right) = second.section.block_sections.palettes.try_write() else {
            return false;
        };
        if !b.valid(second, &right) {
            return false;
        }
        a.write(first, &mut left);
        b.write(second, &mut right);
    }
    drop(left);
    a.refresh_height(first);
    b.refresh_height(second);
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use sculith_data::Block;

    const COPPER: BlockStateId = Block::COPPER_CHEST.default_state.id;
    const WAXED: BlockStateId = Block::WAXED_COPPER_CHEST.default_state.id;

    fn wax(x: i32, y: i32) -> BlockChange {
        BlockChange {
            position: BlockPos::new(x, y, 0),
            expected: COPPER,
            replacement: WAXED,
            access: BuildAccess::Player,
        }
    }

    #[test]
    fn portal_groups_bound_the_frame_and_reject_overlapping_changes() {
        let mut changes: Vec<_> = (0..21)
            .flat_map(|x| (0..21).map(move |y| wax(x, y)))
            .collect();
        let mut guards = vec![(BlockPos::new(0, -1, 0), COPPER); MAX_GUARDS];
        assert!(valid_group(&changes, &guards));
        assert!(valid_group(&changes[..10], &guards[..11]));
        guards.push((BlockPos::new(0, -2, 0), COPPER));
        assert!(!valid_group(&changes, &guards));
        guards.pop();
        changes.push(wax(21, 0));
        assert!(!valid_group(&changes, &guards));
        changes.pop();
        guards[0].0 = changes[0].position;
        assert!(!valid_group(&changes, &guards));
        assert!(!valid_group(&changes[..10], &guards[..11]));
        changes[0] = changes[1];
        assert!(!valid_group(&changes, &[]));
        assert!(!valid_group(&changes[..10], &[]));
    }

    #[test]
    fn protected_stale_or_busy_neighbor_prevents_both_writes() {
        let west = ChunkData::empty(-1, 0);
        let east = ChunkData::empty(0, 0);
        let changes = [wax(-1, 15), wax(0, 15)];
        west.set_block_absolute_y(15, 15, 0, COPPER);
        east.set_block_absolute_y(0, 15, 0, COPPER);
        east.set_block_absolute_y(0, 14, 0, Block::DENY.default_state.id);
        assert!(!change_pair(&west, &east, changes));
        assert!(!change_pair(&east, &west, [changes[1], changes[0]]));
        assert_eq!(west.section.get_block_absolute_y(15, 15, 0), Some(COPPER));
        assert_eq!(east.section.get_block_absolute_y(0, 15, 0), Some(COPPER));
        east.set_block_absolute_y(0, 14, 0, Block::ALLOW.default_state.id);
        east.set_block_absolute_y(0, 15, 0, BlockStateId::AIR);
        assert!(!change_pair(&west, &east, changes));
        assert_eq!(west.section.get_block_absolute_y(15, 15, 0), Some(COPPER));
        east.set_block_absolute_y(0, 15, 0, COPPER);
        let guard = east
            .section
            .block_sections
            .palettes
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert!(!change_pair(&west, &east, changes));
        drop(guard);
        assert!(change_pair(&west, &east, changes));
        assert_eq!(west.section.get_block_absolute_y(15, 15, 0), Some(WAXED));
        assert_eq!(east.section.get_block_absolute_y(0, 15, 0), Some(WAXED));
    }

    #[test]
    fn one_chunk_uses_one_lock_across_sections_and_rejects_duplicate_cells() {
        let chunk = ChunkData::empty(0, 0);
        chunk.set_block_absolute_y(2, 15, 0, COPPER);
        chunk.set_block_absolute_y(2, 16, 0, COPPER);
        let changes = [wax(2, 15), wax(2, 16)];
        assert!(!change_pair(&chunk, &chunk, [changes[0]; 2]));
        assert!(change_pair(&chunk, &chunk, changes));
        assert_eq!(chunk.section.get_block_absolute_y(2, 15, 0), Some(WAXED));
        assert_eq!(chunk.section.get_block_absolute_y(2, 16, 0), Some(WAXED));
    }
}
