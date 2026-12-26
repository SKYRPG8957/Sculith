use crate::block::blocks::plant::big_dripleaf::BigDripleafBlock;
use crate::block::{
    BlockBehaviour, BonemealArgs, CanPlaceAtArgs, GetStateForNeighborUpdateArgs,
    OnScheduledTickArgs,
};
use crate::world::World;
use sculith_data::block_properties::LadderLikeProperties;
use sculith_data::fluid::Fluid;
use sculith_data::tag::Taggable;
use sculith_data::{Block, BlockDirection, BlockStateId, tag};
use sculith_macros::sculith_block;
use sculith_util::math::position::BlockPos;
use sculith_world::tick::TickPriority;
use sculith_world::world::{BlockAccessor, BlockFlags};

#[sculith_block("minecraft:big_dripleaf_stem")]
pub struct BigDripleafStemBlock;

pub type BigDripleafStemLikeProperties = LadderLikeProperties;

impl BigDripleafStemBlock {
    #[must_use]
    pub fn can_survive(block_accessor: &dyn BlockAccessor, pos: &BlockPos) -> bool {
        let below_block = block_accessor.get_block(&pos.down());
        let above_block = block_accessor.get_block(&pos.up());
        (below_block == &Block::BIG_DRIPLEAF_STEM
            || below_block.has_tag(&tag::Block::MINECRAFT_SUPPORTS_BIG_DRIPLEAF))
            && (above_block == &Block::BIG_DRIPLEAF_STEM || above_block == &Block::BIG_DRIPLEAF)
    }

    fn get_top_connected_block(world: &World, pos: &BlockPos) -> Option<BlockPos> {
        let mut cursor = pos.up();
        while world.is_in_build_limit(cursor) {
            let block = world.get_block(&cursor);
            if block == &Block::BIG_DRIPLEAF_STEM {
                cursor = cursor.up();
            } else if block == &Block::BIG_DRIPLEAF {
                return Some(cursor);
            } else {
                return None;
            }
        }
        None
    }
}

impl BlockBehaviour for BigDripleafStemBlock {
    fn can_place_at(&self, args: CanPlaceAtArgs<'_>) -> bool {
        Self::can_survive(args.block_accessor, args.position)
    }

    fn get_state_for_neighbor_update(
        &self,
        args: GetStateForNeighborUpdateArgs<'_>,
    ) -> BlockStateId {
        if (args.direction == BlockDirection::Down || args.direction == BlockDirection::Up)
            && !Self::can_survive(args.world, args.position)
        {
            args.world
                .schedule_block_tick(args.block, *args.position, 1, TickPriority::Normal);
        }
        let props = BigDripleafStemLikeProperties::from_state_id(args.state_id);
        if props.waterlogged {
            args.world.schedule_fluid_tick(
                &Fluid::WATER,
                *args.position,
                Fluid::WATER.flow_speed as u8,
                TickPriority::Normal,
            );
        }
        args.state_id
    }

    fn on_scheduled_tick(&self, args: OnScheduledTickArgs<'_>) {
        if !Self::can_survive(args.world.as_ref(), args.position) {
            args.world
                .break_block(args.position, None, BlockFlags::NOTIFY_ALL);
        }
    }

    fn is_valid_bonemeal_target(&self, args: BonemealArgs<'_>) -> bool {
        Self::get_top_connected_block(args.world, args.position)
            .is_some_and(|head_pos| BigDripleafBlock::can_grow_into(args.world, &head_pos.up()))
    }

    fn is_bonemeal_success(&self, _args: BonemealArgs<'_>) -> bool {
        true
    }

    fn perform_bonemeal(&self, args: BonemealArgs<'_>) -> bool {
        Self::get_top_connected_block(args.world, args.position)
            .is_some_and(|head| BigDripleafBlock::extend(args, head))
    }
}
