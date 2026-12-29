use crate::block::{
    BlockBehaviour, GetStateForNeighborUpdateArgs, OnPlaceArgs, PathComputationType,
};
use crate::world::World;
use sculith_data::fluid::Fluid;
use sculith_data::tag::Taggable;
use sculith_data::{Block, BlockState, BlockStateId, tag};
use sculith_macros::sculith_block_from_tag;
use sculith_util::math::position::BlockPos;
use sculith_world::block::connections::connected_fence_state;
use sculith_world::tick::TickPriority;

type FenceProperties = sculith_data::block_properties::OakFenceLikeProperties;

#[sculith_block_from_tag("minecraft:fences")]
pub struct FenceBlock;

impl BlockBehaviour for FenceBlock {
    fn on_place(&self, args: OnPlaceArgs<'_>) -> BlockStateId {
        let mut fence_props = FenceProperties::default(args.block);
        fence_props.waterlogged = args.replacing.water_source();

        compute_fence_state(fence_props, args.world, args.block, args.position)
    }

    fn get_state_for_neighbor_update(
        &self,
        args: GetStateForNeighborUpdateArgs<'_>,
    ) -> BlockStateId {
        let fence_props = FenceProperties::from_state_id(args.state_id);
        if fence_props.waterlogged {
            args.world.schedule_fluid_tick(
                &Fluid::WATER,
                *args.position,
                Fluid::WATER.flow_speed as u8,
                TickPriority::Normal,
            );
        }
        compute_fence_state(fence_props, args.world, args.block, args.position)
    }

    fn is_pathfindable(&self, _state: &BlockState, _computation_type: PathComputationType) -> bool {
        false
    }
}

pub fn compute_fence_state(
    fence_props: FenceProperties,
    world: &World,
    block: &Block,
    block_pos: &BlockPos,
) -> BlockStateId {
    let current = fence_props.to_state_id(block);
    connected_fence_state(fence_props, block, *block_pos, |pos| {
        Some(world.get_block_state_id(&pos))
    })
    .unwrap_or(current)
}

pub(crate) fn dry_fence_keeps_state(
    state: BlockStateId,
    position: BlockPos,
    read: impl Fn(BlockPos) -> Option<BlockStateId>,
) -> bool {
    let block = state.to_block();
    if !block.has_tag(&tag::Block::MINECRAFT_FENCES) {
        return false;
    }
    let properties = FenceProperties::from_state_id(state);
    !properties.waterlogged
        && connected_fence_state(properties, block, position, read) == Some(state)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::block::blocks::fence_gates::manual_fence_gate_toggle;
    use sculith_data::block_properties::{
        HorizontalFacing, OakFenceGateLikeProperties as FenceGateProperties,
    };

    #[test]
    fn regional_gate_toggle_preserves_current_dry_fence_connections() {
        let pos = BlockPos::new(0, 64, 0);
        let gate_pos = BlockPos::new(1, 64, 0);
        let mut gate = FenceGateProperties::default(&Block::OAK_FENCE_GATE);
        gate.facing = HorizontalFacing::North;
        let closed = gate.to_state_id(&Block::OAK_FENCE_GATE);
        let open =
            manual_fence_gate_toggle(closed, HorizontalFacing::South).map(|toggle| toggle.state);
        assert!(open.is_some());
        let after = |neighbor| {
            if neighbor == gate_pos {
                open
            } else {
                Some(BlockStateId::AIR)
            }
        };
        let mut fence = FenceProperties::default(&Block::OAK_FENCE);
        assert!(!dry_fence_keeps_state(
            fence.to_state_id(&Block::OAK_FENCE),
            pos,
            after
        ));
        fence.east = true;
        assert!(dry_fence_keeps_state(
            fence.to_state_id(&Block::OAK_FENCE),
            pos,
            after
        ));
        fence.waterlogged = true;
        assert!(!dry_fence_keeps_state(
            fence.to_state_id(&Block::OAK_FENCE),
            pos,
            after
        ));
    }
}
