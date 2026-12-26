use sculith_data::fluid::Fluid;
use sculith_data::tag::Taggable;
use sculith_data::{BlockId, BlockStateId, tag};
use sculith_util::math::position::BlockPos;
use sculith_world::world::BlockAccessor;

use crate::block::blocks::plant::PlantBlockBase;
use crate::block::blocks::plant::sapling::SaplingBlock;
use crate::block::blocks::plant::tree_grower::TreeGrower;
use crate::block::{
    BlockBehaviour, BlockMetadata, BonemealArgs, CanPlaceAtArgs, GetStateForNeighborUpdateArgs,
    PathComputationType,
};

pub struct AzaleaBlock;

impl BlockMetadata for AzaleaBlock {
    fn ids() -> Box<[BlockId]> {
        [BlockId::AZALEA, BlockId::FLOWERING_AZALEA].into()
    }
}

impl BlockBehaviour for AzaleaBlock {
    fn can_place_at(&self, args: CanPlaceAtArgs<'_>) -> bool {
        <Self as PlantBlockBase>::can_place_at(self, args.block_accessor, args.position)
    }

    fn get_state_for_neighbor_update(
        &self,
        args: GetStateForNeighborUpdateArgs<'_>,
    ) -> BlockStateId {
        <Self as PlantBlockBase>::get_state_for_neighbor_update(
            self,
            args.world,
            args.position,
            args.state_id,
        )
    }

    fn is_valid_bonemeal_target(&self, args: BonemealArgs<'_>) -> bool {
        args.world
            .is_in_build_limit(args.position.up_height(TreeGrower::AZALEA.min_height() + 2))
            && *args.world.get_fluid(&args.position.up()) == Fluid::EMPTY
    }

    fn is_bonemeal_success(&self, _args: BonemealArgs<'_>) -> bool {
        rand::random::<f32>() < 0.45
    }

    fn perform_bonemeal(&self, args: BonemealArgs<'_>) -> bool {
        SaplingBlock::advance_tree(
            args.world,
            args.position,
            args.block,
            args.state_id,
            true,
            args.player,
        )
    }

    fn is_pathfindable(
        &self,
        _state: &sculith_data::BlockState,
        _computation_type: PathComputationType,
    ) -> bool {
        false
    }
}

impl PlantBlockBase for AzaleaBlock {
    fn can_plant_on_top(&self, block_accessor: &dyn BlockAccessor, pos: &BlockPos) -> bool {
        let block_below = block_accessor.get_block(pos);
        block_below.has_tag(&tag::Block::MINECRAFT_SUPPORTS_AZALEA)
    }

    fn can_place_at(&self, block_accessor: &dyn BlockAccessor, block_pos: &BlockPos) -> bool {
        self.can_plant_on_top(block_accessor, &block_pos.down())
    }
}
