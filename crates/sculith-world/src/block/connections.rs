//! Shared neighbour rules for player placement and generated structures.

use sculith_data::{
    Block, BlockDirection, BlockState, BlockStateId, HorizontalFacingExt,
    block_properties::{
        Half, HorizontalFacing, OakFenceGateLikeProperties as FenceGateProperties,
        OakFenceLikeProperties as FenceProperties, StairsProperties, StairsShape,
    },
    tag::{self, Taggable},
};
use sculith_util::math::position::BlockPos;

/// Vanilla `Block.isExceptionForConnection`.
#[must_use]
pub fn is_exception_for_connection(block: &Block) -> bool {
    block.has_tag(&tag::Block::MINECRAFT_LEAVES)
        || block == &Block::BARRIER
        || block == &Block::CARVED_PUMPKIN
        || block == &Block::JACK_O_LANTERN
        || block == &Block::MELON
        || block == &Block::PUMPKIN
        || block.has_tag(&tag::Block::MINECRAFT_SHULKER_BOXES)
}

/// A missing neighbour postpones a regional update until its owning region can read it.
#[must_use]
pub fn connected_fence_state(
    mut fence_props: FenceProperties,
    block: &Block,
    block_pos: BlockPos,
    read: impl Fn(BlockPos) -> Option<BlockStateId>,
) -> Option<BlockStateId> {
    for direction in BlockDirection::horizontal() {
        let other_block_pos = block_pos.offset(direction.to_offset());
        let other = read(other_block_pos)?;

        let connected = connects_to(
            block,
            other.to_block(),
            other.to_state(),
            direction.to_block_direction(),
        );
        match direction {
            HorizontalFacing::North => fence_props.north = connected,
            HorizontalFacing::South => fence_props.south = connected,
            HorizontalFacing::West => fence_props.west = connected,
            HorizontalFacing::East => fence_props.east = connected,
        }
    }

    Some(fence_props.to_state_id(block))
}

fn is_same_fence(from: &Block, to: &Block) -> bool {
    to.has_tag(&tag::Block::MINECRAFT_FENCES)
        && (from.has_tag(&tag::Block::MINECRAFT_WOODEN_FENCES)
            == to.has_tag(&tag::Block::MINECRAFT_WOODEN_FENCES))
}

fn connects_to(from: &Block, to: &Block, to_state: &BlockState, direction: BlockDirection) -> bool {
    let same_fence = is_same_fence(from, to);
    let gate = to.has_tag(&tag::Block::MINECRAFT_FENCE_GATES) && {
        let fence_gate_props = FenceGateProperties::from_state_id(to_state.id);
        BlockDirection::from_cardinal_direction(fence_gate_props.facing).to_axis()
            == direction.rotate_clockwise().to_axis()
    };
    (!is_exception_for_connection(to) && to_state.is_side_solid(direction.opposite()))
        || same_fence
        || gate
}

/// The stair immediately ahead makes an outer corner, the one behind an
/// inner corner. A parallel stair beside the edge keeps that edge straight.
#[must_use]
pub fn stair_shape(
    pos: BlockPos,
    facing: HorizontalFacing,
    half: Half,
    read: impl Fn(BlockPos) -> BlockStateId,
) -> StairsShape {
    let neighbour = |direction: HorizontalFacing| {
        let state = read(pos.offset(direction.to_offset()));
        if !state.to_block().has_tag(&tag::Block::MINECRAFT_STAIRS) {
            return None;
        }
        let other = StairsProperties::from_state_id(state);
        (other.half == half).then_some(other.facing)
    };
    let left = facing.rotate_counter_clockwise();
    let right = facing.rotate_clockwise();
    if let Some(front) = neighbour(facing) {
        if front == left && neighbour(right) != Some(facing) {
            return StairsShape::OuterLeft;
        }
        if front == right && neighbour(left) != Some(facing) {
            return StairsShape::OuterRight;
        }
    }
    if let Some(back) = neighbour(facing.opposite()) {
        if back == left && neighbour(left) != Some(facing) {
            return StairsShape::InnerLeft;
        }
        if back == right && neighbour(right) != Some(facing) {
            return StairsShape::InnerRight;
        }
    }
    StairsShape::Straight
}

#[cfg(test)]
mod tests {
    use super::{
        Block, BlockPos, BlockStateId, Half, HorizontalFacing, StairsProperties, StairsShape,
        stair_shape,
    };

    #[test]
    fn corners_follow_same_half_stairs_and_respect_the_parallel_edge() {
        use HorizontalFacing::{East, North, West};
        use StairsShape::{InnerLeft, InnerRight, OuterLeft, OuterRight, Straight};

        let pos = BlockPos::new(0, 7, -16);
        let shape = |other, direction, half, parallel| {
            stair_shape(pos, North, Half::Bottom, |p| {
                let mut props = StairsProperties::default(&Block::OAK_STAIRS);
                if p == other {
                    props.facing = direction;
                    props.half = half;
                } else if Some(p) == parallel {
                    props.facing = North;
                    props.half = Half::Bottom;
                } else {
                    return BlockStateId::AIR;
                }
                props.to_state_id(&Block::OAK_STAIRS)
            })
        };
        for (other, direction, side, corner) in [
            (pos.north(), West, pos.east(), OuterLeft),
            (pos.north(), East, pos.west(), OuterRight),
            (pos.south(), West, pos.west(), InnerLeft),
            (pos.south(), East, pos.east(), InnerRight),
        ] {
            assert_eq!(shape(other, direction, Half::Bottom, None), corner);
            assert_eq!(shape(other, direction, Half::Top, None), Straight);
            assert_eq!(shape(other, direction, Half::Bottom, Some(side)), Straight);
        }
    }
}
