use rand::{RngExt, seq::SliceRandom};
use sculith_data::{Block, BlockId, BlockStateId, item::Item, tag, tag::Taggable};
use sculith_macros::sculith_block_from_tag;
use sculith_util::math::{position::BlockPos, vector3::Vector3};
use sculith_world::chunk::{BlockChange, BuildAccess};

use crate::block::blocks::plant::PlantBlockBase;
use crate::block::{BlockBehaviour, BonemealArgs, CanPlaceAtArgs, GetStateForNeighborUpdateArgs};

#[sculith_block_from_tag("minecraft:small_flowers")]
pub struct FlowerBlock;

fn flower_soil(args: BonemealArgs<'_>) -> Option<BlockStateId> {
    // The small-flowers tag also includes rare flowers with other acquisition rules.
    if !matches!(
        args.block.id,
        BlockId::DANDELION
            | BlockId::POPPY
            | BlockId::BLUE_ORCHID
            | BlockId::ALLIUM
            | BlockId::AZURE_BLUET
            | BlockId::RED_TULIP
            | BlockId::ORANGE_TULIP
            | BlockId::WHITE_TULIP
            | BlockId::PINK_TULIP
            | BlockId::OXEYE_DAISY
            | BlockId::CORNFLOWER
            | BlockId::LILY_OF_THE_VALLEY
    ) || !super::enabled_meal_target(args)
    {
        return None;
    }
    args.world
        .get_block_state_id_if_loaded(&args.position.down())
        .filter(|state| {
            state
                .to_block()
                .has_tag(&tag::Block::MINECRAFT_SUPPORTS_VEGETATION)
        })
}

fn flower_site(
    args: BonemealArgs<'_>,
    column: BlockPos,
) -> Option<(BlockPos, BlockStateId, BlockStateId)> {
    for dy in [0, 1, -1] {
        let pos = column.up_height(dy);
        if let Some(space) = args.world.get_block_state_if_loaded(&pos)
            && space.is_air()
            && let Some(soil) = args.world.get_block_state_id_if_loaded(&pos.down())
            && soil.to_block() == &Block::GRASS_BLOCK
            && args.permits_growth(pos)
        {
            return Some((pos, space.id, soil));
        }
    }
    None
}

impl BlockBehaviour for FlowerBlock {
    fn is_valid_bonemeal_target(&self, args: BonemealArgs<'_>) -> bool {
        flower_soil(args).is_some()
    }

    fn perform_bonemeal(&self, args: BonemealArgs<'_>) -> bool {
        let Some(soil) = flower_soil(args) else {
            return false;
        };
        let Some(server) = args.world.server.upgrade() else {
            return false;
        };
        let alternate = match args.block.id {
            BlockId::DANDELION if server.content.item(&Item::POPPY) => &Block::POPPY,
            BlockId::POPPY if server.content.item(&Item::DANDELION) => &Block::DANDELION,
            _ => args.block,
        };
        // Sample distinct columns within 7x3x7 so a flat lawn gets one
        // attempt per column and no two writes contend for the same spot.
        let mut rng = rand::rng();
        let mut columns: [i32; 49] = std::array::from_fn(|i| i as i32);
        let (sample, _) = columns.partial_shuffle(&mut rng, 8);
        let mut changes = Vec::with_capacity(sample.len());
        let mut supports = Vec::with_capacity(sample.len() + 2);
        supports.push((*args.position, args.state_id));
        supports.push((args.position.down(), soil));
        for &i in sample.iter() {
            let column = args.position.offset(Vector3::new(i % 7 - 3, 0, i / 7 - 3));
            let Some((position, expected, ground)) = flower_site(args, column) else {
                continue;
            };
            let flower = if rng.random_bool(0.1) {
                alternate
            } else {
                args.block
            };
            supports.push((position.down(), ground));
            changes.push(BlockChange {
                position,
                expected,
                replacement: flower.default_state.id,
                access: BuildAccess::Unrestricted,
            });
        }
        !changes.is_empty() && args.plant_column(&mut changes, &supports)
    }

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
}

impl PlantBlockBase for FlowerBlock {}
