use std::sync::Arc;

use sculith_data::{
    Block, BlockStateId,
    block_properties::{
        BlockProperties, MangrovePropaguleLikeProperties, OakSaplingLikeProperties,
    },
};
use sculith_macros::sculith_block_from_tag;
use sculith_util::math::{position::BlockPos, vector3::Vector3};
use sculith_util::random::{RandomGenerator, xoroshiro128::Xoroshiro};
use sculith_world::world::BlockFlags;

use crate::block::blocks::plant::PlantBlockBase;
use crate::block::blocks::plant::tree_grower::TreeGrower;
use crate::block::{
    BlockBehaviour, BonemealArgs, CanPlaceAtArgs, GetStateForNeighborUpdateArgs, RandomTickArgs,
};
use crate::plugin::api::events::world::structure_grow::TreeType;
use crate::world::World;

#[sculith_block_from_tag("minecraft:saplings")]
pub struct SaplingBlock;

impl SaplingBlock {
    #[must_use]
    pub fn get_tree_type(block: &Block) -> TreeType {
        match block.name {
            "oak_sapling" => TreeType::Oak,
            "spruce_sapling" => TreeType::Spruce,
            "birch_sapling" => TreeType::Birch,
            "jungle_sapling" => TreeType::Jungle,
            "acacia_sapling" => TreeType::Acacia,
            "dark_oak_sapling" | "pale_oak_sapling" => TreeType::DarkOak,
            "cherry_sapling" => TreeType::Cherry,
            "azalea" | "flowering_azalea" => TreeType::Azalea,
            "mangrove_propagule" => TreeType::Mangrove,
            "poplar_sapling" => TreeType::Poplar,
            _ => TreeType::Custom,
        }
    }

    pub fn advance_tree(
        world: &Arc<World>,
        pos: &BlockPos,
        block: &Block,
        state_id: BlockStateId,
        bone_meal: bool,
        player: Option<&crate::entity::player::Player>,
    ) -> bool {
        let args = BonemealArgs {
            world,
            position: pos,
            block,
            state_id,
            player,
        };

        let next_stage = if OakSaplingLikeProperties::handles_block_id(block.id) {
            let mut props = OakSaplingLikeProperties::from_state_id(state_id);
            (props.stage == 0).then(|| {
                props.stage = 1;
                props.to_state_id(block)
            })
        } else if block == &Block::MANGROVE_PROPAGULE {
            let mut props = MangrovePropaguleLikeProperties::from_state_id(state_id);
            (props.stage == 0).then(|| {
                props.stage = 1;
                props.to_state_id(block)
            })
        } else {
            None
        };
        if let Some(next) = next_stage {
            return args.plant(pos, next, BlockFlags::NOTIFY_ALL);
        }
        let Some(grower) = TreeGrower::for_block(block) else {
            return false;
        };
        if !args.allow_structure_growth(Self::get_tree_type(block), bone_meal) {
            return false;
        }
        let mut random = RandomGenerator::Xoroshiro(Xoroshiro::from_seed(rand::random::<u64>()));
        grower.grow_tree(world, pos, block, state_id, &mut random, player)
    }
}

impl BlockBehaviour for SaplingBlock {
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

    fn random_tick(&self, args: RandomTickArgs<'_>) {
        if args.world.get_max_local_raw_brightness(&args.position.up()) >= 9
            && rand::random_range(0..7) == 0
        {
            let state_id = args.world.get_block_state_id(args.position);
            Self::advance_tree(args.world, args.position, args.block, state_id, false, None);
        }
    }

    fn is_valid_bonemeal_target(&self, args: BonemealArgs<'_>) -> bool {
        let Some(grower) = TreeGrower::for_block(args.block) else {
            return false;
        };
        let mut random = RandomGenerator::Xoroshiro(Xoroshiro::from_seed(rand::random::<u64>()));
        grower.can_grow(args.world, args.position, args.block, &mut random)
            && args
                .world
                .is_in_build_limit(
                    args.position
                        .offset(Vector3::new(0, grower.min_height(), 0)),
                )
    }

    fn is_bonemeal_success(&self, _args: BonemealArgs<'_>) -> bool {
        rand::random::<f32>() < 0.45
    }

    fn perform_bonemeal(&self, args: BonemealArgs<'_>) -> bool {
        Self::advance_tree(
            args.world,
            args.position,
            args.block,
            args.state_id,
            true,
            args.player,
        )
    }
}

impl PlantBlockBase for SaplingBlock {}
