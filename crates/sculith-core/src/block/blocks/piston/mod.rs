use piston::PistonBlock;
use sculith_data::block_state::PistonBehavior;
use sculith_data::{Block, BlockDirection, BlockState};
use sculith_util::math::position::BlockPos;

use crate::world::World;

#[expect(clippy::module_inception)]
pub mod piston;
pub mod piston_extension;
pub mod piston_head;

const MAX_MOVABLE_BLOCKS: usize = 12;

pub struct PistonHandler<'a> {
    world: &'a World,
    pos_from: BlockPos,
    retracted: bool,
    pos_to: BlockPos,
    motion_direction: BlockDirection,
    pub moved_blocks: Vec<BlockPos>,
    pub broken_blocks: Vec<BlockPos>,
    piston_direction: BlockDirection,
}

impl<'a> PistonHandler<'a> {
    pub fn new(world: &'a World, pos: BlockPos, dir: BlockDirection, retracted: bool) -> Self {
        let motion_direction;
        let pos_to = if retracted {
            motion_direction = dir;
            pos.offset(dir.to_offset())
        } else {
            motion_direction = dir.opposite();
            pos.offset_dir(dir.to_offset(), 2)
        };
        PistonHandler {
            world,
            pos_from: pos,
            piston_direction: dir,
            retracted,
            motion_direction,
            pos_to,
            moved_blocks: Vec::new(),
            broken_blocks: Vec::new(),
        }
    }

    // World reads normally return air for an unloaded chunk. It is not a
    // valid destination, and we cannot rule out a sticky attachment there.
    fn loaded(&self, pos: &BlockPos) -> Option<(&'static Block, &'static BlockState)> {
        self.world
            .get_block_state_id_if_loaded(pos)
            .map(BlockState::from_id_with_block)
    }

    pub fn calculate_push(&mut self) -> bool {
        self.moved_blocks.clear();
        self.broken_blocks.clear();
        let Some((block, block_state)) = self.loaded(&self.pos_to) else {
            return false;
        };

        if !PistonBlock::is_movable(
            block,
            block_state,
            self.motion_direction,
            false,
            self.piston_direction,
        ) {
            if self.retracted && block_state.piston_behavior == PistonBehavior::Destroy {
                self.broken_blocks.push(self.pos_to);
                return true;
            }
            return false;
        }
        if !self.try_move(self.pos_to, self.motion_direction, block, block_state) {
            return false;
        }
        // A side branch can add more sticky branches. Visit the growing plan
        // before any blocks are moved, up to the shared twelve-block limit.
        let mut i = 0;
        while let Some(&block_pos) = self.moved_blocks.get(i) {
            let block = self.world.get_block(&block_pos);
            if Self::is_block_sticky(block) && !self.try_move_adjacent_block(block, &block_pos) {
                return false;
            }
            i += 1;
        }
        true
    }

    fn is_block_sticky(block: &Block) -> bool {
        block == &Block::SLIME_BLOCK || block == &Block::HONEY_BLOCK
    }

    fn is_adjacent_block_stuck(state: &Block, adjacent_state: &Block) -> bool {
        if state == &Block::HONEY_BLOCK && adjacent_state == &Block::SLIME_BLOCK {
            return false;
        }
        if state == &Block::SLIME_BLOCK && adjacent_state == &Block::HONEY_BLOCK {
            return false;
        }
        Self::is_block_sticky(state) || Self::is_block_sticky(adjacent_state)
    }

    fn is_piston_head_or_base(&self, pos: BlockPos) -> bool {
        pos == self.pos_from
            || (!self.retracted && pos == self.pos_from.offset(self.piston_direction.to_offset()))
    }

    fn try_move(
        &mut self,
        pos: BlockPos,
        dir: BlockDirection,
        mut block: &'static Block,
        block_state: &BlockState,
    ) -> bool {
        if block_state.is_air()
            || self.is_piston_head_or_base(pos)
            || self.moved_blocks.contains(&pos)
            || !PistonBlock::is_movable(block, block_state, self.motion_direction, false, dir)
        {
            return true;
        }
        let mut i = 1;
        if i + self.moved_blocks.len() > MAX_MOVABLE_BLOCKS {
            return false;
        }
        while Self::is_block_sticky(block) {
            let block_pos = pos.offset_dir(self.motion_direction.opposite().to_offset(), i as i32);
            if self.is_piston_head_or_base(block_pos)
                || self.moved_blocks.contains(&block_pos)
                || !self.world.is_in_build_limit(block_pos)
            {
                break;
            }
            let Some((next_block, next_state)) = self.loaded(&block_pos) else {
                return false;
            };
            if next_state.is_air()
                || !Self::is_adjacent_block_stuck(block, next_block)
                || !PistonBlock::is_movable(
                    next_block,
                    next_state,
                    self.motion_direction,
                    false,
                    self.motion_direction.opposite(),
                )
            {
                break;
            }
            block = next_block;
            i += 1;
            if i + self.moved_blocks.len() > MAX_MOVABLE_BLOCKS {
                return false;
            }
        }
        let mut j = 0;
        for k in (0..i).rev() {
            self.moved_blocks
                .push(pos.offset_dir(self.motion_direction.opposite().to_offset(), k as i32));
            j += 1;
        }
        let mut k = 1;
        loop {
            let block_pos2 = pos.offset_dir(self.motion_direction.to_offset(), k);
            if let Some(l) = self.moved_blocks.iter().position(|&p| p == block_pos2) {
                self.set_moved_blocks(j, l);
                for m in 0..=(l + j) {
                    let block_pos3 = self.moved_blocks[m];
                    let block = self.world.get_block(&block_pos3);
                    if Self::is_block_sticky(block)
                        && !self.try_move_adjacent_block(block, &block_pos3)
                    {
                        return false;
                    }
                }
                return true;
            }
            let Some((block, block_state)) = self.loaded(&block_pos2) else {
                return false;
            };
            if block_state.is_air()
                || (!self.retracted
                    && block_pos2 == self.pos_from.offset(self.piston_direction.to_offset()))
            {
                return true;
            }
            if !PistonBlock::is_movable(
                block,
                block_state,
                self.motion_direction,
                true,
                self.motion_direction,
            ) || self.is_piston_head_or_base(block_pos2)
            {
                return false;
            }
            if block_state.piston_behavior == PistonBehavior::Destroy {
                self.broken_blocks.push(block_pos2);
                return true;
            }
            if self.moved_blocks.len() >= MAX_MOVABLE_BLOCKS {
                return false;
            }
            self.moved_blocks.push(block_pos2);
            j += 1;
            k += 1;
        }
    }

    fn set_moved_blocks(&mut self, from: usize, to: usize) {
        // This new line met an earlier one. Move the suffix in front of that
        // line so reverse installation still places the leading blocks first.
        self.moved_blocks[to..].rotate_right(from);
    }

    fn try_move_adjacent_block(&mut self, block: &Block, pos: &BlockPos) -> bool {
        for direction in BlockDirection::all() {
            if direction.to_axis() == self.motion_direction.to_axis() {
                continue;
            }
            let block_pos = pos.offset(direction.to_offset());
            if !self.world.is_in_build_limit(block_pos) {
                continue;
            }
            let Some((next, state)) = self.loaded(&block_pos) else {
                return false;
            };
            if Self::is_adjacent_block_stuck(next, block)
                && !self.try_move(block_pos, direction, next, state)
            {
                return false;
            }
        }
        true
    }
}
