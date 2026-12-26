use std::sync::Arc;

use rand::RngExt;
use sculith_data::block_properties::{BambooLeaves, BambooLikeProperties};
use sculith_data::fluid::Fluid;
use sculith_data::tag::Block::MINECRAFT_SUPPORTS_BAMBOO;
use sculith_data::tag::Taggable;
use sculith_data::tag::{self};
use sculith_data::{Block, BlockDirection, BlockState, BlockStateId};
use sculith_macros::sculith_block;
use sculith_util::math::position::BlockPos;
use sculith_world::tick::TickPriority;
use sculith_world::world::{BlockAccessor, BlockFlags};

use crate::block::{
    BlockBehaviour, BonemealArgs, CanPlaceAtArgs, GetStateForNeighborUpdateArgs, OnPlaceArgs,
    OnScheduledTickArgs, PathComputationType, RandomTickArgs, blocks::plant::PlantBlockBase,
};
use crate::world::World;

#[sculith_block("minecraft:bamboo")]
pub struct BambooBlock;

impl BlockBehaviour for BambooBlock {
    fn is_valid_bonemeal_target(&self, args: BonemealArgs<'_>) -> bool {
        let above = count_bamboo_above(args.world, args.position);
        let below = count_bamboo_below(args.world, args.position);
        let top = args.position.up_height(above as i32);
        let props = BambooLikeProperties::from_state_id(args.world.get_block_state_id(&top));
        above + below + 1 < 16
            && props.stage == 0
            && args.world.is_in_height_limit(top.up().0.y)
            && args.world.is_loaded(&top.up())
            && args.world.get_block_state(&top.up()).is_air()
    }

    fn perform_bonemeal(&self, args: BonemealArgs<'_>) -> bool {
        bone_meal(args)
    }

    fn on_place(&self, args: OnPlaceArgs<'_>) -> BlockStateId {
        if *args.world.get_fluid(args.position) != Fluid::EMPTY {
            return Block::AIR.default_state.id;
        }
        let (block_below, state_id_below) =
            args.world.get_block_and_state_id(&args.position.down());

        if block_below.has_tag(&MINECRAFT_SUPPORTS_BAMBOO) {
            let mut props = BambooLikeProperties::from_state_id(Block::BAMBOO.default_state.id);
            if block_below == &Block::BAMBOO_SAPLING {
                return Block::BAMBOO.default_state.id;
            } else if block_below == &Block::BAMBOO {
                let props_below = BambooLikeProperties::from_state_id(state_id_below);
                if props_below.age > 0 {
                    props.age = 1;
                }
            } else {
                let (block_above, state_id_above) =
                    args.world.get_block_and_state_id(&args.position.up());
                if block_above == &Block::BAMBOO {
                    let props_above = BambooLikeProperties::from_state_id(state_id_above);
                    props.age = props_above.age;
                } else {
                    return Block::BAMBOO_SAPLING.default_state.id;
                }
            }
            return props.to_state_id(&Block::BAMBOO);
        }
        Block::AIR.default_state.id
    }

    fn can_place_at(&self, args: CanPlaceAtArgs<'_>) -> bool {
        if args.player.is_some()
            && World::get_fluid_from_state_id(args.block_accessor.get_block_state_id(args.position))
                != &Fluid::EMPTY
        {
            return false;
        }
        <Self as PlantBlockBase>::can_place_at(self, args.block_accessor, args.position)
    }

    fn on_scheduled_tick(&self, args: OnScheduledTickArgs<'_>) {
        if !<Self as PlantBlockBase>::can_place_at(self, args.world.as_ref(), args.position) {
            args.world
                .break_block(args.position, None, BlockFlags::NOTIFY_ALL);
        }
    }

    fn get_state_for_neighbor_update(
        &self,
        args: GetStateForNeighborUpdateArgs<'_>,
    ) -> BlockStateId {
        if !<Self as PlantBlockBase>::can_place_at(self, args.world, args.position) {
            args.world
                .schedule_block_tick(args.block, *args.position, 1, TickPriority::Normal);
        }
        let neighbor_block = args.world.get_block(args.neighbor_position);
        if args.direction == BlockDirection::Up && neighbor_block == &Block::BAMBOO {
            let neighbor_props = BambooLikeProperties::from_state_id(args.neighbor_state_id);
            let mut props = BambooLikeProperties::from_state_id(args.state_id);
            if neighbor_props.age > props.age {
                props.age = match props.age {
                    0 => 1,
                    _ => 0,
                };
                return props.to_state_id(args.block);
            }
        }
        args.state_id
    }

    fn random_tick(&self, args: RandomTickArgs<'_>) {
        let props =
            BambooLikeProperties::from_state_id(args.world.get_block_state_id(args.position));
        if props.stage == 0
            && rand::rng().random_range(0..3) == 0
            && args.world.get_block_state(&args.position.up()).is_air()
            && args.world.get_raw_brightness(&args.position.up(), 0) >= 9
        {
            update_leaves_and_grow(args.world, args.position, None);
        }
    }

    fn is_pathfindable(&self, _state: &BlockState, _computation_type: PathComputationType) -> bool {
        false
    }
}

fn update_leaves_and_grow(
    world: &Arc<World>,
    position: &BlockPos,
    meal: Option<BonemealArgs<'_>>,
) -> bool {
    use sculith_world::chunk::{BlockChange, BuildAccess};

    let above = position.up();
    let (block, state_id) = world.get_block_and_state_id(position);
    let air = world.get_block_state(&above);
    if block != &Block::BAMBOO || !air.is_air() || !world.is_in_height_limit(above.0.y) {
        return false;
    }
    let mut props = BambooLikeProperties::from_state_id(state_id);
    let height = count_bamboo_below(world, position) + 1;
    if props.stage != 0 || height >= 16 {
        return false;
    }

    let below = position.down();
    let two_below = below.down();
    let (lower, lower_id) = world.get_block_and_state_id(&below);
    let (base, base_id) = world.get_block_and_state_id(&two_below);
    let large = lower == &Block::BAMBOO
        && BambooLikeProperties::from_state_id(lower_id).leaves != BambooLeaves::None;
    props.leaves = if large {
        BambooLeaves::Large
    } else {
        BambooLeaves::Small
    };
    props.age = u8::from(props.age == 1 || base != &Block::BAMBOO);
    props.stage = u8::from(height == 15 || (height >= 11 && rand::rng().random::<f32>() < 0.25));

    let edit = |position, expected, replacement| BlockChange {
        position,
        expected,
        replacement,
        access: BuildAccess::Unrestricted,
    };
    let mut column = [edit(above, air.id, props.to_state_id(block)); 3];
    let count = if large && base == &Block::BAMBOO {
        let mut lower_props = BambooLikeProperties::from_state_id(lower_id);
        lower_props.leaves = BambooLeaves::Small;
        let mut base_props = BambooLikeProperties::from_state_id(base_id);
        base_props.leaves = BambooLeaves::None;
        column[1] = edit(below, lower_id, lower_props.to_state_id(lower));
        column[2] = edit(two_below, base_id, base_props.to_state_id(base));
        3
    } else {
        1
    };
    if let Some(meal) = meal {
        return meal.plant_column(&mut column[..count], &[(*position, state_id)]);
    }
    // Regular random ticks keep their existing notification order.
    for change in column[1..count].iter().chain(&column[..1]) {
        if change.expected != change.replacement {
            world.set_block_state(&change.position, change.replacement, BlockFlags::NOTIFY_ALL);
        }
    }
    true
}

fn count_bamboo_below(world: &World, pos: &BlockPos) -> usize {
    let mut bamboo_count = 0;
    let mut found_bamboo_below = true;
    let mut current_position = pos.down();
    while found_bamboo_below && bamboo_count < 16 {
        found_bamboo_below = false;
        if world.get_block(&current_position) == &Block::BAMBOO {
            current_position = current_position.down();
            bamboo_count += 1;
            found_bamboo_below = true;
        }
    }
    bamboo_count
}

fn count_bamboo_above(world: &World, pos: &BlockPos) -> usize {
    let mut bamboo_count = 0;
    let mut found_bamboo_below = true;
    let mut current_position = pos.up();
    while found_bamboo_below && bamboo_count < 16 {
        found_bamboo_below = false;
        if world.get_block(&current_position) == &Block::BAMBOO {
            current_position = current_position.up();
            bamboo_count += 1;
            found_bamboo_below = true;
        }
    }
    bamboo_count
}

fn bone_meal(args: BonemealArgs<'_>) -> bool {
    let mut top = args
        .position
        .up_height(count_bamboo_above(args.world, args.position) as i32);
    let mut changed = false;
    for _ in 0..rand::rng().random_range(1..=2) {
        if !update_leaves_and_grow(args.world, &top, Some(args)) {
            break;
        }
        changed = true;
        top = top.up();
    }
    changed
}

impl PlantBlockBase for BambooBlock {
    fn can_plant_on_top(
        &self,
        block_accessor: &dyn sculith_world::world::BlockAccessor,
        pos: &sculith_util::math::position::BlockPos,
    ) -> bool {
        let block = block_accessor.get_block(pos);
        block.has_tag(&tag::Block::MINECRAFT_SUPPORTS_BAMBOO)
    }

    fn can_place_at(&self, block_accessor: &dyn BlockAccessor, block_pos: &BlockPos) -> bool {
        <Self as PlantBlockBase>::can_plant_on_top(self, block_accessor, &block_pos.down())
    }
}
