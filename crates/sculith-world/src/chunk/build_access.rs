use sculith_data::{Block, BlockStateId};
use sculith_util::math::position::BlockPos;

use super::{BlockPalette, ChunkSections};

/// Player edits must respect the closest build marker in the destination column.
/// Commands, world simulation and authorised builders use the unrestricted path.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BuildAccess {
    Player,
    Unrestricted,
}

const ALLOW: BlockStateId = Block::ALLOW.default_state.id;
const DENY: BlockStateId = Block::DENY.default_state.id;

fn marker(state: BlockStateId) -> bool {
    state == ALLOW || state == DENY
}

impl BuildAccess {
    /// Use the palettes already locked for this edit. A callback may have changed
    /// the rule below the target without changing the target block itself.
    pub(super) fn permits(
        self,
        sections: &[BlockPalette],
        x: usize,
        y: usize,
        z: usize,
        replacement: BlockStateId,
    ) -> bool {
        if self == Self::Unrestricted {
            return true;
        }
        if marker(replacement) || x >= BlockPalette::SIZE || z >= BlockPalette::SIZE {
            return false;
        }
        let top = y / BlockPalette::SIZE;
        let Some(below) = sections.get(..=top) else {
            return false;
        };
        for (index, section) in below.iter().enumerate().rev() {
            // The usual case only checks the short palette, not all 16 cells.
            if !section.contains_matching(marker) {
                continue;
            }
            let last = if index == top {
                y % BlockPalette::SIZE
            } else {
                BlockPalette::SIZE - 1
            };
            for local_y in (0..=last).rev() {
                let state = section.get(x, local_y, z);
                if marker(state) {
                    return state == ALLOW && index * BlockPalette::SIZE + local_y < y;
                }
            }
        }
        true
    }
}

impl ChunkSections {
    /// Preliminary check for player actions, repeated under the write lock on commit.
    #[must_use]
    pub fn permits_player_build(&self, position: BlockPos) -> bool {
        let pos = position.chunk_relative_position();
        let Some(y) = pos
            .y
            .checked_sub(self.min_y)
            .and_then(|y| usize::try_from(y).ok())
        else {
            return false;
        };
        let sections = self
            .block_sections
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        BuildAccess::Player.permits(
            &sections,
            pos.x as usize,
            y,
            pos.z as usize,
            BlockStateId::AIR,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chunk::{ChunkData, ChunkParsingError, RegionalBlockLighting};

    const AIR: BlockStateId = BlockStateId::AIR;
    const STONE: BlockStateId = Block::STONE.default_state.id;

    #[test]
    fn nearest_marker_wins_only_in_its_own_column() {
        let chunk = ChunkData::empty(-1, -2);
        let can_build = |y| {
            chunk
                .section
                .permits_player_build(BlockPos::new(-1, y, -32))
        };
        assert!(can_build(-64));
        chunk.set_block_absolute_y(15, -64, 0, DENY);
        chunk.set_block_absolute_y(15, -48, 0, ALLOW);
        chunk.set_block_absolute_y(15, 15, 0, DENY);
        for y in [-65, -64, -63, -49, -48, 15, 16, 319, 320] {
            assert!(!can_build(y), "y={y}");
        }
        for y in [-47, -1, 0, 14] {
            assert!(can_build(y), "y={y}");
        }
        assert!(
            chunk
                .section
                .permits_player_build(BlockPos::new(-2, 319, -32))
        );
        assert!(
            chunk
                .section
                .permits_player_build(BlockPos::new(-1, 319, -31))
        );
        chunk.set_block_absolute_y(15, 15, 0, Block::RED_CONCRETE.default_state.id);
        assert!(can_build(319));
        chunk.set_block_absolute_y(15, -48, 0, Block::LIME_CONCRETE.default_state.id);
        assert!(!can_build(319));
        chunk.set_block_absolute_y(15, -64, 0, AIR);
        assert!(can_build(319));
    }

    #[test]
    fn stale_permission_and_denied_partial_writes_leave_the_palette_untouched() {
        let chunk = ChunkData::empty(0, 0);
        let lower = BlockPos::new(1, 15, 3);
        let place = |state, access| {
            chunk.set_block_with_access_if(1, 15, 3, state, access, |old| old == AIR)
        };
        let pair = [(AIR, STONE); 2];
        chunk.set_block_absolute_y(1, 14, 3, STONE);
        assert_eq!(place(ALLOW, BuildAccess::Player), None);
        assert!(chunk.section.permits_player_build(lower));
        // Simulate another request editing the column during a placement callback.
        chunk.set_block_absolute_y(1, -1, 3, DENY);
        let revision = chunk.section.terrain_revision();
        assert_eq!(place(STONE, BuildAccess::Player), None);
        assert!(!chunk.place_vertical_block_pair_with_access_if(
            lower,
            STONE,
            pair,
            BuildAccess::Player
        ));
        assert_eq!(chunk.section.get_block_absolute_y(1, 15, 3), Some(AIR));
        assert_eq!(chunk.section.get_block_absolute_y(1, 16, 3), Some(AIR));
        assert_eq!(revision, chunk.section.terrain_revision());
        assert_eq!(place(STONE, BuildAccess::Unrestricted), Some(AIR));
        assert_eq!(
            chunk.set_block_with_access_if(1, 15, 3, AIR, BuildAccess::Player, |_| true),
            None
        );
        assert_eq!(chunk.section.get_block_absolute_y(1, 15, 3), Some(STONE));
    }

    #[test]
    fn regional_break_and_placement_defer_when_building_is_denied() {
        let chunk = ChunkData::empty(0, 0);
        let target = BlockPos::new(3, 64, 3);
        let glass = Block::GLASS.default_state.id;
        let apply = |old, new| {
            chunk.try_apply_block_edit(
                target,
                (old, new),
                &|_| None,
                &|| true,
                &|_| true,
                RegionalBlockLighting::Preserve,
            )
        };
        chunk.set_block_absolute_y(3, 63, 3, STONE);
        chunk.set_block_absolute_y(3, 30, 3, DENY);
        assert_eq!(apply(AIR, glass), None);
        chunk.set_block_absolute_y(3, 45, 3, ALLOW);
        assert_eq!(apply(AIR, glass), Some(true));
        chunk.set_block_absolute_y(3, 45, 3, AIR);
        assert_eq!(apply(glass, AIR), None);
        assert_eq!(chunk.section.get_block_absolute_y(3, 64, 3), Some(glass));
    }

    #[test]
    fn build_markers_survive_both_palette_formats() -> Result<(), ChunkParsingError> {
        let mut palette = BlockPalette::default();
        palette.set(9, 1, 15, DENY);
        palette.set(9, 8, 15, ALLOW);
        let mut bytes = Vec::new();
        palette.write_pump_binary(&mut bytes);
        for restored in [
            BlockPalette::read_pump_binary(&mut bytes.as_slice())?,
            BlockPalette::from_disk_nbt(palette.to_disk_nbt()),
        ] {
            assert_eq!(restored.get(9, 1, 15), DENY);
            assert_eq!(restored.get(9, 8, 15), ALLOW);
            assert!(!BuildAccess::Player.permits(std::slice::from_ref(&restored), 9, 7, 15, AIR));
            assert!(BuildAccess::Player.permits(std::slice::from_ref(&restored), 9, 9, 15, AIR));
        }
        Ok(())
    }
}
