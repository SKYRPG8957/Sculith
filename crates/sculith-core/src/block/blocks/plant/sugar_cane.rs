use sculith_data::BlockStateId;
use sculith_data::block_properties::HorizontalFacing;
use sculith_data::tag::Taggable;
use sculith_data::{Block, block_properties::CactusLikeProperties, tag};
use sculith_macros::sculith_block;
use sculith_util::math::position::BlockPos;
use sculith_world::chunk::{BlockChange, BuildAccess};
use sculith_world::tick::TickPriority;
use sculith_world::world::{BlockAccessor, BlockFlags};

use crate::{
    block::{
        BlockBehaviour, BonemealArgs, CanPlaceAtArgs, GetStateForNeighborUpdateArgs,
        OnScheduledTickArgs, RandomTickArgs,
    },
    world::World,
};

#[sculith_block("minecraft:sugar_cane")]
pub struct SugarCaneBlock;

struct CaneGrowth {
    supports: [(BlockPos, BlockStateId); 3],
    middle: BlockChange,
    top: Option<BlockChange>,
}

fn growth(args: BonemealArgs<'_>) -> Option<CaneGrowth> {
    if !super::enabled_meal_target(args) {
        return None;
    }
    let world = args.world;
    // A stalk with room to grow can only have one segment below the click.
    let below = args.position.down();
    let below_state = world.get_block_state_id_if_loaded(&below)?;
    let (root, root_state) = if below_state.to_block() == &Block::SUGAR_CANE {
        (below, below_state)
    } else {
        (*args.position, args.state_id)
    };
    let soil = root.down();
    let soil_state = world.get_block_state_id_if_loaded(&soil)?;
    if !soil_state
        .to_block()
        .has_tag(&tag::Block::MINECRAFT_SUPPORTS_SUGAR_CANE)
    {
        return None;
    }
    let water = adjacent_support(world.as_ref(), soil)?;
    let stalk = |position, expected| BlockChange {
        position,
        expected,
        replacement: Block::SUGAR_CANE.default_state.id,
        access: BuildAccess::Unrestricted,
    };
    let middle = root.up();
    let current = world.get_block_state_if_loaded(&middle)?;
    if middle == *args.position && current.id != args.state_id {
        return None;
    }
    let mut segment = stalk(middle, current.id);
    if current.id.to_block() == &Block::SUGAR_CANE {
        // Keep the existing age and check this segment in the same edit.
        segment.replacement = current.id;
    } else if !current.is_air() {
        return None;
    }
    let top = middle.up();
    let extension = world
        .get_block_state_if_loaded(&top)
        .filter(|state| state.is_air())
        .map(|state| stalk(top, state.id));
    if extension.is_none() && !current.is_air() {
        return None;
    }
    Some(CaneGrowth {
        supports: [(root, root_state), (soil, soil_state), water],
        middle: segment,
        top: extension,
    })
}

impl BlockBehaviour for SugarCaneBlock {
    fn is_valid_bonemeal_target(&self, args: BonemealArgs<'_>) -> bool {
        growth(args).is_some()
    }

    fn perform_bonemeal(&self, args: BonemealArgs<'_>) -> bool {
        let Some(plan) = growth(args) else {
            return false;
        };
        plan.top.map_or_else(
            || args.plant_column(&mut [plan.middle], &plan.supports),
            |top| args.plant_column(&mut [plan.middle, top], &plan.supports),
        )
    }

    fn on_scheduled_tick(&self, args: OnScheduledTickArgs<'_>) {
        if !can_place_at(args.world.as_ref(), args.position) {
            args.world
                .break_block(args.position, None, BlockFlags::NOTIFY_ALL);
        }
    }

    fn random_tick(&self, args: RandomTickArgs<'_>) {
        if args.world.get_block_state(&args.position.up()).is_air()
            && !(args.world.get_block(&args.position.down()) == &Block::SUGAR_CANE
                && args.world.get_block(&args.position.down().down()) == &Block::SUGAR_CANE)
        {
            let state_id = args.world.get_block_state(args.position).id;
            let age = CactusLikeProperties::from_state_id(state_id).age;
            if age == 15 {
                args.world.set_block_state(
                    &args.position.up(),
                    args.block.default_state.id,
                    BlockFlags::NOTIFY_ALL,
                );
                let props = CactusLikeProperties { age: 0 };
                args.world.set_block_state(
                    args.position,
                    props.to_state_id(args.block),
                    BlockFlags::NOTIFY_ALL,
                );
            } else {
                let props = CactusLikeProperties { age: age + 1 };
                args.world.set_block_state(
                    args.position,
                    props.to_state_id(args.block),
                    BlockFlags::NOTIFY_ALL,
                );
            }
        }
    }

    fn get_state_for_neighbor_update(
        &self,
        args: GetStateForNeighborUpdateArgs<'_>,
    ) -> BlockStateId {
        if !can_place_at(args.world, args.position) {
            args.world
                .schedule_block_tick(args.block, *args.position, 1, TickPriority::Normal);
        }
        args.state_id
    }

    fn can_place_at(&self, args: CanPlaceAtArgs<'_>) -> bool {
        can_place_at(args.block_accessor, args.position)
    }
}

fn can_place_at(block_accessor: &dyn BlockAccessor, block_pos: &BlockPos) -> bool {
    let block_below = block_accessor.get_block(&block_pos.down());

    if block_below == &Block::SUGAR_CANE {
        return true;
    }

    block_below.has_tag(&tag::Block::MINECRAFT_SUPPORTS_SUGAR_CANE)
        && adjacent_support(block_accessor, block_pos.down()).is_some()
}

fn adjacent_support(
    block_accessor: &dyn BlockAccessor,
    soil: BlockPos,
) -> Option<(BlockPos, BlockStateId)> {
    for direction in HorizontalFacing::all() {
        let neighbor_pos = soil.offset(direction.to_offset());
        let (block, state) = block_accessor.get_block_and_state(&neighbor_pos);
        let fluid = World::get_fluid_from_state_id(state.id);
        if fluid.has_tag(&tag::Fluid::MINECRAFT_SUPPORTS_SUGAR_CANE_ADJACENTLY)
            || block.has_tag(&tag::Block::MINECRAFT_SUPPORTS_SUGAR_CANE_ADJACENTLY)
        {
            return Some((neighbor_pos, state.id));
        }
    }
    None
}
