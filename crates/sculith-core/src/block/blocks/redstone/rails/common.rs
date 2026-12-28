use std::sync::Arc;

use sculith_data::{
    Block, BlockDirection, BlockStateId,
    block_properties::{HorizontalFacing, RailShape, RailShapeStraight},
};
use sculith_util::math::position::BlockPos;
use sculith_world::world::{BlockAccessor, BlockFlags};

use crate::block::PlacedArgs;
use crate::world::World;

use super::super::block_receives_redstone_power;
use super::rail::compute_curved_rail_shape;
use super::{HorizontalFacingRailExt, Rail, RailElevation, RailProperties, StraightRailShapeExt};

pub(super) fn rail_placement_is_valid(world: &World, block: &Block, pos: &BlockPos) -> bool {
    if !can_place_rail_at(world, pos) {
        return false;
    }

    let state_id = world.get_block_state_id(pos);
    let rail_props = RailProperties::new(state_id, block);
    let rail_leaning_direction = match rail_props.shape() {
        RailShape::AscendingNorth => Some(HorizontalFacing::North),
        RailShape::AscendingSouth => Some(HorizontalFacing::South),
        RailShape::AscendingEast => Some(HorizontalFacing::East),
        RailShape::AscendingWest => Some(HorizontalFacing::West),
        _ => None,
    };

    if let Some(direction) = rail_leaning_direction
        && !can_place_rail_at(world, &pos.offset(direction.to_offset()).up())
    {
        return false;
    }

    true
}

pub(super) fn can_place_rail_at(world: &dyn BlockAccessor, pos: &BlockPos) -> bool {
    let state = world.get_block_state(&pos.down());
    state.is_side_solid(BlockDirection::Up)
}

pub(super) fn compute_placed_rail_shape(
    world: &World,
    block_pos: &BlockPos,
    player_facing: HorizontalFacing,
) -> RailShapeStraight {
    straight_rail_shape(world, block_pos, player_facing.to_rail_shape_flat())
}

fn straight_rail_shape(
    world: &World,
    block_pos: &BlockPos,
    fallback: RailShapeStraight,
) -> RailShapeStraight {
    let north = Rail::find_if_unlocked(world, block_pos, HorizontalFacing::North);
    let south = Rail::find_if_unlocked(world, block_pos, HorizontalFacing::South);
    let west = Rail::find_if_unlocked(world, block_pos, HorizontalFacing::West);
    let east = Rail::find_if_unlocked(world, block_pos, HorizontalFacing::East);

    let has_north_or_south = north.is_some() || south.is_some();
    let has_east_or_west = west.is_some() || east.is_some();

    let mut shape = if has_north_or_south && !has_east_or_west {
        RailShapeStraight::NorthSouth
    } else if has_east_or_west && !has_north_or_south {
        RailShapeStraight::EastWest
    } else {
        fallback
    };

    if shape == RailShapeStraight::NorthSouth {
        if north.is_some_and(|r| r.elevation == RailElevation::Up) {
            shape = RailShapeStraight::AscendingNorth;
        }
        if south.is_some_and(|r| r.elevation == RailElevation::Up) {
            shape = RailShapeStraight::AscendingSouth;
        }
    } else if shape == RailShapeStraight::EastWest {
        if east.is_some_and(|r| r.elevation == RailElevation::Up) {
            shape = RailShapeStraight::AscendingEast;
        }
        if west.is_some_and(|r| r.elevation == RailElevation::Up) {
            shape = RailShapeStraight::AscendingWest;
        }
    }

    shape
}

/// Commands and structure placement skip the item placement preview. Resolve
/// the new rail first so that even a default north-south rail can turn its
/// unconnected neighbour to the east or west. Strict writes skip this hook.
pub(super) fn connect_placed_rail(args: &PlacedArgs<'_>) {
    let world = args.world;
    let pos = args.position;
    let mut rail = RailProperties::new(args.state_id, args.block);
    match &mut rail {
        RailProperties::Rail(props) => {
            let powered = block_receives_redstone_power(world, pos);
            props.shape = compute_curved_rail_shape(world, pos, props.shape, powered);
        }
        RailProperties::StraightRail(props) => {
            props.shape = straight_rail_shape(world, pos, props.shape);
        }
    }
    let mut state_id = rail.to_state_id(args.block);
    if state_id != args.state_id {
        world.set_block_state(pos, state_id, BlockFlags::NOTIFY_ALL);
        let (block, current) = world.get_block_and_state_id(pos);
        if block != args.block {
            return;
        }
        state_id = current;
    }
    update_flanking_rails_shape(world, args.block, state_id, pos);
}

pub(super) fn update_flanking_rails_shape(
    world: &Arc<World>,
    block: &Block,
    state_id: BlockStateId,
    block_pos: &BlockPos,
) {
    for direction in RailProperties::new(state_id, block).directions() {
        let Some(mut flanking_rail) =
            Rail::find_with_elevation(world, block_pos.offset(direction.to_offset()))
        else {
            // Skip non-rail blocks
            continue;
        };

        let new_shape =
            compute_flanking_rail_new_shape(world, &flanking_rail, direction.opposite());

        if new_shape != flanking_rail.properties.shape() {
            flanking_rail.properties.set_shape(new_shape);
            world.set_block_state(
                &flanking_rail.position,
                flanking_rail.properties.to_state_id(flanking_rail.block),
                BlockFlags::NOTIFY_ALL,
            );
        }
    }
}

fn compute_flanking_rail_new_shape(
    world: &World,
    rail: &Rail,
    flanking_from: HorizontalFacing,
) -> RailShape {
    let mut connected_towards = Vec::with_capacity(2);
    let mut is_already_connected_to_elevated_rail = false;

    for neighbor_direction in rail.properties.directions() {
        if neighbor_direction == flanking_from {
            // Rails pointing to where the player placed are not connected
            continue;
        }

        let Some(maybe_connected_rail) =
            Rail::find_with_elevation(world, rail.position.offset(neighbor_direction.to_offset()))
        else {
            // Rails pointing to non-rail blocks are not connected
            continue;
        };

        if maybe_connected_rail
            .properties
            .directions()
            .into_iter()
            .any(|d| d == neighbor_direction.opposite())
        {
            // Rails pointing to other rails that are pointing back are connected
            connected_towards.push(neighbor_direction);
            is_already_connected_to_elevated_rail =
                maybe_connected_rail.elevation == RailElevation::Up;
        }
    }

    let new_neighbor_directions = match connected_towards.len() {
        2 => {
            // Do not update rails that are locked (aka fully connected)
            return rail.properties.shape();
        }
        1 => [connected_towards[0], flanking_from],
        0 => [flanking_from, flanking_from.opposite()],
        _ => {
            tracing::error!(
                "Rails only have two sides, but got {}",
                connected_towards.len()
            );
            return rail.properties.shape();
        }
    };

    // Handle rails that want to be straight
    if new_neighbor_directions
        .iter()
        .all(|d| *d == flanking_from || *d == flanking_from.opposite())
    {
        if rail.elevation == RailElevation::Down {
            if is_already_connected_to_elevated_rail {
                // Prioritize the South/West ascending
                return match flanking_from {
                    HorizontalFacing::South | HorizontalFacing::North => RailShape::AscendingSouth,
                    HorizontalFacing::West | HorizontalFacing::East => RailShape::AscendingWest,
                };
            }

            return flanking_from.to_rail_shape_ascending_towards().as_shape();
        } else if is_already_connected_to_elevated_rail {
            return connected_towards[0]
                .to_rail_shape_ascending_towards()
                .as_shape();
        }

        // Reset the shape to flat even if the rail already had good directions
        return rail.get_new_rail_shape(new_neighbor_directions[0], new_neighbor_directions[1]);
    }

    // Handle straight rails that want to curve
    if !rail.properties.can_curve() {
        return if new_neighbor_directions[0] == HorizontalFacing::North
            || new_neighbor_directions[0] == HorizontalFacing::South
        {
            if rail.elevation == RailElevation::Down {
                // The rail is down so it should be ascending
                flanking_from.to_rail_shape_ascending_towards().as_shape()
            } else {
                rail.get_new_rail_shape(new_neighbor_directions[0], new_neighbor_directions[1])
            }
        } else {
            rail.properties.shape()
        };
    }

    rail.get_new_rail_shape(new_neighbor_directions[0], new_neighbor_directions[1])
}

#[cfg(test)]
mod tests {
    use super::*;
    use sculith_world::chunk::ChunkData;

    #[tokio::test]
    async fn default_rail_writes_connect_both_ends_before_power_updates()
    -> Result<(), Box<dyn std::error::Error>> {
        let folder = tempfile::tempdir()?;
        let world = crate::entity::ai::test_support::world(&folder);
        let origin = BlockPos::new(3, 90, 2);
        world
            .level
            .loaded_chunks
            .insert(origin.chunk_position(), ChunkData::empty_sync(0, 0));
        for (z, block, powered) in [
            (2, &Block::POWERED_RAIL, true),
            (5, &Block::ACTIVATOR_RAIL, true),
            (8, &Block::DETECTOR_RAIL, false),
            (11, &Block::RAIL, false),
        ] {
            let start = BlockPos::new(3, 90, z);
            let flags = BlockFlags::NOTIFY_ALL;
            for pos in [start, start.east(), start.east().east()] {
                world.set_block_state(&pos.down(), Block::REDSTONE_BLOCK.default_state.id, flags);
                world.set_block_state(&pos, block.default_state.id, flags);
            }
            for pos in [start, start.east(), start.east().east()] {
                let (actual, state) = world.get_block_and_state_id(&pos);
                assert_eq!(actual, block);
                let props = RailProperties::new(state, block);
                assert_eq!(props.shape(), RailShape::EastWest);
                assert_eq!(props.is_powered(), powered);
            }
        }
        let strict = BlockFlags::SKIP_BLOCK_ADDED_CALLBACK | BlockFlags::UPDATE_KNOWN_SHAPE;
        let end = origin.west();
        world.set_block_state(&end.down(), Block::REDSTONE_BLOCK.default_state.id, strict);
        let north_south = Block::POWERED_RAIL.default_state.id;
        world.set_block_state(&end, north_south, strict);
        assert_eq!(world.get_block_state_id(&end), north_south);
        world.level.shutdown().await;
        Ok(())
    }
}
