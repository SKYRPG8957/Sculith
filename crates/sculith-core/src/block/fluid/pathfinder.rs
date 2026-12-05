use super::physics;
use crate::block::fluid::flowing_trait::FlowingFluid;
use crate::world::World;
use sculith_data::BlockStateId;
use sculith_data::{
    BlockDirection,
    fluid::{EnumVariants, Falling, Fluid, FluidProperties, Level},
};
use sculith_util::math::position::BlockPos;
use std::sync::Arc;

pub(super) const NO_REACHABLE_HOLE: i32 = 1000;

/// Represents a node in the BFS pathfinding queue for fluid flow calculation.
#[derive(Clone, Copy)]
pub struct PathNode {
    pub pos: BlockPos,
    pub distance: i32,
    pub exclude_dir: BlockDirection,
}

/// Checks if a position has a hole (downward flow opportunity) below it.
fn is_hole(world: &Arc<World>, fluid: &Fluid, pos: &BlockPos) -> bool {
    world
        .get_block_state_if_loaded(&pos.down())
        .is_some_and(|state| physics::can_be_replaced(state, state.id.to_block(), fluid))
}

/// Determines valid spread directions for fluid flow using hole-first priority.
///
/// - Holes (downward flow opportunities) get distance 0 priority
/// - All directions with equal minimum distance are returned
/// - Returns up to 4 directions with their computed fluid states
pub fn get_spread<T: FlowingFluid + Sync + ?Sized>(
    fluid_impl: &T,
    world: &Arc<World>,
    fluid: &Fluid,
    block_pos: &BlockPos,
) -> ([(BlockDirection, BlockStateId); 4], usize) {
    let plan = plan_spread(fluid_impl, world, fluid, block_pos);
    (plan.spread, plan.count)
}

pub(super) struct SpreadPlan {
    pub(super) spread: [(BlockDirection, BlockStateId); 4],
    pub(super) count: usize,
    pub(super) unavailable: [Option<BlockDirection>; 4],
}

pub(super) fn plan_spread<T: FlowingFluid + Sync + ?Sized>(
    fluid_impl: &T,
    world: &Arc<World>,
    fluid: &Fluid,
    block_pos: &BlockPos,
) -> SpreadPlan {
    let mut min_dist = NO_REACHABLE_HOLE;
    let mut result = [(BlockDirection::North, BlockStateId::default()); 4];
    let mut result_count = 0;
    let mut unavailable = [None; 4];

    for (index, direction) in [
        BlockDirection::North,
        BlockDirection::South,
        BlockDirection::West,
        BlockDirection::East,
    ]
    .into_iter()
    .enumerate()
    {
        let side_pos = block_pos.offset(direction.to_offset());
        if !world.is_in_build_limit(side_pos) {
            continue;
        }
        let (column, local) = side_pos.chunk_and_chunk_relative_position();
        // A missing column can publish later. A loaded column without this Y is closed.
        let side_state_id = match world.level.read_chunk_sync(&column, |chunk| {
            chunk
                .section
                .get_block_absolute_y(local.x as usize, local.y, local.z as usize)
        }) {
            Some(Some(state)) => state,
            Some(None) => continue,
            None => {
                unavailable[index] = Some(direction);
                continue;
            }
        };
        let side_state = side_state_id.to_state();
        let side_block = side_state_id.to_block();

        let side_fluid_props = fluid_impl.get_effective_props(fluid, side_state_id);

        // Check if we can pass through (not a solid source block or waterlogged)
        if !physics::can_be_replaced(side_state, side_block, fluid)
            || side_fluid_props
                .as_ref()
                .is_some_and(|p| p.level == Level::L8 && p.falling != Falling::True)
        {
            continue;
        }

        // Skip if no valid fluid state for this position
        let Some(new_fluid_props) = fluid_impl.get_new_liquid(world, fluid, &side_pos) else {
            continue;
        };

        let new_state_id = new_fluid_props.to_state_id(fluid);

        // Holes get distance 0
        let slope_dist = if is_hole(world, fluid, &side_pos) {
            0
        } else {
            get_in_flow_down_distance_iterative(
                fluid_impl,
                world,
                fluid,
                side_pos,
                direction.opposite(),
            )
        };

        // Clear results if we find a shorter path
        if slope_dist < min_dist {
            result_count = 0;
        }

        // Add all directions with equal minimum distance
        if slope_dist <= min_dist {
            // Check if the fluid at this position can be replaced
            let can_replace = side_fluid_props.as_ref().is_none_or(|sp| {
                // Can replace if new level is higher or if target is falling
                let target_level = i32::from(sp.level.to_index()) + 1;
                let new_level = i32::from(new_fluid_props.level.to_index()) + 1;
                new_level > target_level || sp.falling == Falling::True
            });

            if can_replace && result_count < 4 {
                result[result_count] = (direction, new_state_id);
                result_count += 1;
            }

            min_dist = slope_dist;
        }
    }
    SpreadPlan {
        spread: result,
        count: result_count,
        unavailable,
    }
}

/// Performs iterative BFS search to find the shortest distance to a downward flow opportunity.
///
/// Uses stack-allocated array for zero heap allocations. Searches up to `get_max_flow_distance`
/// (dynamic) horizontally from the starting position.
///
/// # Returns
/// Distance to nearest hole, or 1000 if no hole found within search distance
pub fn get_in_flow_down_distance_iterative<T: FlowingFluid + Sync + ?Sized>(
    fluid_impl: &T,
    world: &Arc<World>,
    fluid: &Fluid,
    start_pos: BlockPos,
    initial_exclude_dir: BlockDirection,
) -> i32 {
    slope_distance(
        fluid_impl.get_max_flow_distance(world),
        start_pos,
        initial_exclude_dir,
        |position| Some(is_hole(world, fluid, &position)),
        |position| {
            Some(
                world
                    .get_block_state_if_loaded(&position)
                    .is_some_and(|state| {
                        physics::can_be_replaced(state, state.id.to_block(), fluid)
                            && !fluid_impl.get_effective_props(fluid, state.id).is_some_and(
                                |props| props.level == Level::L8 && props.falling == Falling::False,
                            )
                    }),
            )
        },
    )
    .unwrap_or(NO_REACHABLE_HOLE)
}

/// The same bounded search can use pinned terrain. An unavailable read defers
/// the entire decision to the world phase.
pub(super) fn slope_distance(
    slope_find_distance: i32,
    start_pos: BlockPos,
    initial_exclude_dir: BlockDirection,
    is_hole: impl Fn(BlockPos) -> Option<bool>,
    can_pass: impl Fn(BlockPos) -> Option<bool>,
) -> Option<i32> {
    const MAX_QUEUE_SIZE: usize = 64;

    let mut queue: [PathNode; MAX_QUEUE_SIZE] = [PathNode {
        pos: BlockPos::new(0, 0, 0),
        distance: 0,
        exclude_dir: BlockDirection::North,
    }; MAX_QUEUE_SIZE];

    let mut queue_start = 0;
    let mut queue_end = 0;

    queue[queue_end] = PathNode {
        pos: start_pos,
        distance: 1,
        exclude_dir: initial_exclude_dir,
    };
    queue_end = 1;

    let mut visited_bitset = [0u64; 4];

    let get_bit_index = |pos: BlockPos| -> Option<usize> {
        let dx = pos.0.x - start_pos.0.x + slope_find_distance;
        let dz = pos.0.z - start_pos.0.z + slope_find_distance;
        let grid_size = slope_find_distance * 2 + 1;
        (dx >= 0 && dx < grid_size && dz >= 0 && dz < grid_size)
            .then(|| (dz * grid_size + dx) as usize)
    };

    while queue_start < queue_end {
        let node = queue[queue_start];
        queue_start += 1;

        if node.distance > slope_find_distance {
            continue;
        }

        if let Some(bit_idx) = get_bit_index(node.pos) {
            let word_idx = bit_idx / 64;
            let bit_pos = bit_idx % 64;
            if (visited_bitset[word_idx] & (1u64 << bit_pos)) != 0 {
                continue;
            }
            visited_bitset[word_idx] |= 1u64 << bit_pos;
        }

        if is_hole(node.pos)? {
            return Some(node.distance);
        }

        for direction in [
            BlockDirection::North,
            BlockDirection::South,
            BlockDirection::West,
            BlockDirection::East,
        ] {
            if direction == node.exclude_dir {
                continue;
            }

            let next_pos = node.pos.offset(direction.to_offset());

            if !can_pass(next_pos)? {
                continue;
            }

            if queue_end < MAX_QUEUE_SIZE {
                queue[queue_end] = PathNode {
                    pos: next_pos,
                    distance: node.distance + 1,
                    exclude_dir: direction.opposite(),
                };
                queue_end += 1;
            }
        }
    }

    Some(NO_REACHABLE_HOLE)
}
