use sculith_data::{
    Block, BlockStateId, block_properties::MangrovePropaguleLikeProperties, fluid::Fluid, tag,
    tag::Taggable,
};
use sculith_macros::sculith_block;
use sculith_util::math::position::BlockPos;
use sculith_world::{
    tick::TickPriority,
    world::{BlockAccessor, BlockFlags},
};

use crate::block::blocks::plant::sapling::SaplingBlock;
use crate::block::{
    BlockBehaviour, BonemealArgs, CanPlaceAtArgs, GetStateForNeighborUpdateArgs, OnPlaceArgs,
    RandomTickArgs,
};

pub const MAX_AGE: u8 = 4;

#[sculith_block("mangrove_propagule")]
pub struct MangrovePropaguleBlock;

impl MangrovePropaguleBlock {
    #[must_use]
    pub const fn is_hanging(props: &MangrovePropaguleLikeProperties) -> bool {
        props.hanging
    }

    #[must_use]
    pub const fn is_fully_grown(props: &MangrovePropaguleLikeProperties) -> bool {
        props.age == MAX_AGE
    }

    #[must_use]
    pub fn can_survive(
        world: &dyn BlockAccessor,
        pos: &BlockPos,
        props: &MangrovePropaguleLikeProperties,
    ) -> bool {
        if props.hanging {
            let above_pos = pos.up();
            let above_block = world.get_block(&above_pos);
            above_block.has_tag(&tag::Block::MINECRAFT_SUPPORTS_HANGING_MANGROVE_PROPAGULE)
        } else {
            let below_pos = pos.down();
            let below_block = world.get_block(&below_pos);
            below_block.has_tag(&tag::Block::MINECRAFT_SUPPORTS_MANGROVE_PROPAGULE)
        }
    }

    #[must_use]
    pub fn create_new_hanging_propagule(age: u8) -> BlockStateId {
        let mut props = MangrovePropaguleLikeProperties::default(&Block::MANGROVE_PROPAGULE);
        props.hanging = true;
        props.age = age.min(MAX_AGE);
        props.to_state_id(&Block::MANGROVE_PROPAGULE)
    }
}

impl BlockBehaviour for MangrovePropaguleBlock {
    fn can_place_at(&self, args: CanPlaceAtArgs<'_>) -> bool {
        let props = MangrovePropaguleLikeProperties::from_state_id(args.state.id);
        Self::can_survive(args.block_accessor, args.position, &props)
    }

    fn on_place(&self, args: OnPlaceArgs<'_>) -> BlockStateId {
        let mut props = MangrovePropaguleLikeProperties::from_state_id(args.block.default_state.id);
        props.hanging = false;
        props.age = MAX_AGE;
        props.stage = 0;
        props.waterlogged = args.replacing.water_source();
        props.to_state_id(args.block)
    }

    fn get_state_for_neighbor_update(
        &self,
        args: GetStateForNeighborUpdateArgs<'_>,
    ) -> BlockStateId {
        let props = MangrovePropaguleLikeProperties::from_state_id(args.state_id);
        if !Self::can_survive(args.world, args.position, &props) {
            return Block::AIR.default_state.id;
        }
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

    fn random_tick(&self, args: RandomTickArgs<'_>) {
        let state_id = args.world.get_block_state_id(args.position);
        let mut props = MangrovePropaguleLikeProperties::from_state_id(state_id);
        if !props.hanging {
            if rand::random::<u8>().is_multiple_of(7) {
                SaplingBlock::advance_tree(
                    args.world,
                    args.position,
                    args.block,
                    state_id,
                    false,
                    None,
                );
            }
        } else if props.age < MAX_AGE {
            props.age += 1;
            args.world.set_block_state(
                args.position,
                props.to_state_id(args.block),
                BlockFlags::NOTIFY_ALL,
            );
        }
    }

    fn is_valid_bonemeal_target(&self, args: BonemealArgs<'_>) -> bool {
        let props = MangrovePropaguleLikeProperties::from_state_id(args.state_id);
        !props.hanging || props.age < MAX_AGE
    }

    fn is_bonemeal_success(&self, args: BonemealArgs<'_>) -> bool {
        let props = MangrovePropaguleLikeProperties::from_state_id(args.state_id);
        if props.hanging {
            props.age < MAX_AGE
        } else {
            rand::random::<f32>() < 0.45
        }
    }

    fn perform_bonemeal(&self, args: BonemealArgs<'_>) -> bool {
        let mut props = MangrovePropaguleLikeProperties::from_state_id(args.state_id);
        if props.hanging && props.age < MAX_AGE {
            props.age += 1;
            args.plant(
                args.position,
                props.to_state_id(args.block),
                BlockFlags::NOTIFY_ALL,
            )
        } else {
            SaplingBlock::advance_tree(
                args.world,
                args.position,
                args.block,
                args.state_id,
                true,
                args.player,
            )
        }
    }
}
