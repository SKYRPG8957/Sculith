//! Doors and two-block plants share the same placement and loot anchor.
use std::sync::Arc;

use sculith_data::{
    Block, BlockDirection, BlockStateId,
    block_properties::{
        DoubleBlockHalf, OakDoorLikeProperties, PitcherCropLikeProperties,
        SmallDripleafLikeProperties, TallSeagrassLikeProperties,
    },
    tag::{self, Taggable},
};
use sculith_util::math::position::BlockPos;
use sculith_world::chunk::BuildAccess;
use sculith_world::world::BlockFlags;

use super::{
    doors::door_companion,
    plant::{
        big_dripleaf::waterlogged, small_dripleaf::SmallDripleafBlock, tall_plant::TallPlantBlock,
    },
};
use crate::{block::BlockPlacement, entity::player::Player, world::World};

pub fn handles(block: &Block) -> bool {
    TallPlantBlock::handles(block)
        || block == &Block::SMALL_DRIPLEAF
        || block.has_tag(&tag::Block::MINECRAFT_DOORS)
}

pub fn companion(position: BlockPos, state: BlockStateId) -> Option<BlockPos> {
    let block = state.to_block();
    let half = if TallPlantBlock::handles(block) {
        TallSeagrassLikeProperties::from_state_id(state).half
    } else if block == &Block::SMALL_DRIPLEAF {
        SmallDripleafLikeProperties::from_state_id(state).half
    } else if block == &Block::PITCHER_CROP {
        let crop = PitcherCropLikeProperties::from_state_id(state);
        if crop.age < 3 {
            return None;
        }
        crop.half
    } else {
        return door_companion(position, state);
    };
    Some(match half {
        DoubleBlockHalf::Lower => position.up(),
        DoubleBlockHalf::Upper => position.down(),
    })
}

pub fn correct_placement(player: &Player, world: &Arc<World>, placement: &BlockPlacement) {
    let clicked = placement.clicked_pos;
    if !Arc::ptr_eq(world, &player.world()) || !player.can_interact_with_block_at(&clicked, 1.0) {
        return;
    }
    let adjacent = clicked.offset(placement.clicked_face.to_offset());
    let positions = [clicked, adjacent, clicked.up(), adjacent.up()];
    for (i, &pos) in positions.iter().enumerate() {
        if !positions[..i].contains(&pos)
            && let Some(state) = world.get_block_state_id_if_loaded(&pos)
        {
            player.correct_predicted_block(world, pos, state);
        }
    }
}

pub struct VerticalPlacement {
    lower: BlockPos,
    support: BlockStateId,
    changes: [(BlockStateId, BlockStateId); 2],
}

impl VerticalPlacement {
    pub(crate) fn prepare(
        world: &World,
        lower: BlockPos,
        previous: BlockStateId,
        desired: BlockStateId,
    ) -> Option<Self> {
        let support = world.get_block_state_id_if_loaded(&lower.down())?;
        let upper = world.get_block_state_id_if_loaded(&lower.up())?;
        if !upper.to_state().replaceable() {
            return None;
        }
        let block = desired.to_block();
        let halves = [DoubleBlockHalf::Lower, DoubleBlockHalf::Upper];
        let [bottom, top] = if TallPlantBlock::handles(block) {
            if !support
                .to_block()
                .has_tag(&tag::Block::MINECRAFT_SUPPORTS_VEGETATION)
            {
                return None;
            }
            halves.map(|half| TallSeagrassLikeProperties { half }.to_state_id(block))
        } else if block == &Block::SMALL_DRIPLEAF {
            if !SmallDripleafBlock::supports(support.to_block(), waterlogged(previous)) {
                return None;
            }
            let properties = SmallDripleafLikeProperties::from_state_id(desired);
            [
                SmallDripleafLikeProperties {
                    half: DoubleBlockHalf::Lower,
                    ..properties
                }
                .to_state_id(block),
                SmallDripleafLikeProperties {
                    half: DoubleBlockHalf::Upper,
                    waterlogged: waterlogged(upper),
                    ..properties
                }
                .to_state_id(block),
            ]
        } else {
            if !block.has_tag(&tag::Block::MINECRAFT_DOORS)
                || !support.to_state().is_side_solid(BlockDirection::Up)
            {
                return None;
            }
            let properties = OakDoorLikeProperties::from_state_id(desired);
            halves.map(|half| OakDoorLikeProperties { half, ..properties }.to_state_id(block))
        };
        Some(Self {
            lower,
            support,
            changes: [(previous, bottom), (upper, top)],
        })
    }

    pub(crate) const fn lower_state(&self) -> BlockStateId {
        self.changes[0].1
    }

    pub(crate) fn upper(&self) -> (BlockPos, BlockStateId) {
        (self.lower.up(), self.changes[1].1)
    }

    pub(crate) fn commit(&self, world: &Arc<World>, player: &Player) -> bool {
        if !Arc::ptr_eq(world, &player.world()) {
            return false;
        }
        // The two cells are in one column. Recheck the player's access after
        // callbacks, then validate each destination and support under one lock.
        let Some(access) = world.item_build_access(player, self.lower) else {
            return false;
        };
        self.place(world, access)
    }

    pub(crate) fn dispense(&self, world: &Arc<World>) -> bool {
        self.place(world, BuildAccess::Unrestricted)
    }

    fn place(&self, world: &Arc<World>, access: BuildAccess) -> bool {
        let placed = world
            .level
            .read_chunk_sync(&self.lower.chunk_position(), |chunk| {
                chunk.place_vertical_block_pair_with_access_if(
                    self.lower,
                    self.support,
                    self.changes,
                    access,
                )
            });
        if placed != Some(true) {
            return false;
        }
        // The single-cell hook would place the upper half a second time.
        let flags = BlockFlags::NOTIFY_ALL | BlockFlags::SKIP_BLOCK_ADDED_CALLBACK;
        for (position, (old, new)) in [self.lower, self.lower.up()].into_iter().zip(self.changes) {
            world.on_block_state_set(&position, old, new, flags);
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pitcher_crops_only_pair_after_the_second_half_grows() {
        let lower = BlockPos::new(1, 95, 3);
        let upper = lower.up();
        for age in 0..=4 {
            for (position, half, other) in [
                (lower, DoubleBlockHalf::Lower, upper),
                (upper, DoubleBlockHalf::Upper, lower),
            ] {
                let state =
                    PitcherCropLikeProperties { age, half }.to_state_id(&Block::PITCHER_CROP);
                assert_eq!(companion(position, state), (age >= 3).then_some(other));
            }
        }
    }
}
