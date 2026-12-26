use super::{pathfinder, physics};
use crate::{
    plugin::api::events::block::{
        block_from_to::BlockFromToEvent, block_physics::BlockPhysicsEvent,
    },
    world::World,
};
use sculith_data::{
    Block, BlockDirection, BlockStateId,
    fluid::{EnumVariants, Falling, Fluid, FluidProperties, Level},
};
use sculith_util::math::position::BlockPos;
use sculith_world::{chunk::RegionalFluidTick, tick::TickPriority, world::BlockFlags};
use std::sync::Arc;
pub type FlowingFluidProperties = sculith_data::fluid::FlowingWaterLikeFluidProperties;

pub(crate) fn regional_flow_events_unobserved(world: &World) -> bool {
    !world.server.upgrade().is_some_and(|server| {
        server.plugin_manager.has_handlers::<BlockFromToEvent>()
            || server.plugin_manager.has_handlers::<BlockPhysicsEvent>()
    })
}

pub(super) fn regional_fluid_neighbor_is_inert(world: &World, state: BlockStateId) -> bool {
    let fluid = World::get_fluid_from_state_id(state);
    fluid == &Fluid::EMPTY
        && world.block_registry.fluid_behaviour(fluid.id).is_none()
        && world
            .block_registry
            .block_behaviour(state.to_block_id())
            .is_none()
}

pub(super) fn isolated_falling_plan(
    world: &World,
    position: BlockPos,
    fluid: &Fluid,
    falling: BlockStateId,
    delay: u8,
    read: &dyn Fn(BlockPos) -> Option<BlockStateId>,
) -> Option<RegionalFluidTick> {
    let below = position.down();
    let destination = read(below)?;
    let settled = destination == falling;
    if !settled && destination != BlockStateId::AIR {
        return None;
    }

    for side in BlockDirection::horizontal() {
        let neighbor = read(position.offset(side.to_offset()))?;
        if World::get_fluid_from_state_id(neighbor) != &Fluid::EMPTY {
            return None;
        }
    }
    let may_form_basalt = !settled
        && fluid == &Fluid::FLOWING_LAVA
        && read(below.down())?.to_block() == &Block::SOUL_SOIL;
    for side in BlockDirection::all() {
        if settled && matches!(side, BlockDirection::Up | BlockDirection::Down) {
            continue;
        }
        let at = below.offset(side.to_offset());
        if at == position {
            continue;
        }
        let state = read(at)?;
        if !regional_fluid_neighbor_is_inert(world, state)
            || (may_form_basalt && state.to_block() == &Block::BLUE_ICE)
        {
            return None;
        }
    }

    Some(if settled {
        RegionalFluidTick::Settled
    } else {
        RegionalFluidTick::SpreadDown {
            state: falling,
            delay,
        }
    })
}

#[allow(async_fn_in_trait)]
pub trait FlowingFluid: Send + Sync {
    fn get_level_decrease_per_block(&self, world: &World) -> i32;
    fn get_flow_speed(&self, world: &World) -> u8;

    fn get_source(&self, fluid: &Fluid, falling: bool) -> FlowingFluidProperties {
        let mut source_props = FlowingFluidProperties::default(fluid);
        source_props.level = Level::L8;
        source_props.falling = if falling {
            Falling::True
        } else {
            Falling::False
        };
        source_props
    }

    fn get_flowing(&self, fluid: &Fluid, level: Level, falling: bool) -> FlowingFluidProperties {
        let mut flowing_props = FlowingFluidProperties::default(fluid);
        flowing_props.level = level;
        flowing_props.falling = if falling {
            Falling::True
        } else {
            Falling::False
        };
        flowing_props
    }

    fn get_max_flow_distance(&self, world: &World) -> i32;
    fn can_convert_to_source(&self, world: &Arc<World>) -> bool;

    /// Returns true if `state_id` represents the given fluid — either as a direct fluid state
    /// or as a waterlogged block (when the fluid is water-type).
    fn has_fluid_at(&self, fluid: &Fluid, state_id: BlockStateId) -> bool {
        self.get_effective_props(fluid, state_id).is_some()
    }

    /// Returns correct fluid properties for a state, treating waterlogged blocks as water sources
    /// (level 8, non-falling). Returns `None` if the state doesn't contain this fluid.
    fn get_effective_props(
        &self,
        fluid: &Fluid,
        state_id: BlockStateId,
    ) -> Option<FlowingFluidProperties> {
        if fluid.states.iter().any(|s| s.block_state_id == state_id) {
            return Some(FlowingFluidProperties::from_state_id(state_id, fluid));
        }
        if fluid.id == Fluid::FLOWING_WATER.id || fluid.id == Fluid::WATER.id {
            let block = Block::from_state_id(state_id);
            if block.is_waterlogged(state_id) {
                return Some(self.get_source(fluid, false));
            }
        }
        None
    }

    /// Core fluid tick handler that updates fluid state and triggers spreading.
    ///
    /// Processes scheduled fluid ticks by:
    /// 1. Validating the block contains fluid
    /// 2. Updating non-source fluid levels based on neighbors
    /// 3. Triggering fluid spread to adjacent positions
    ///
    /// Sources (level 8, non-falling) always spread without state changes.
    fn on_scheduled_tick_internal(&self, world: &Arc<World>, fluid: &Fluid, block_pos: &BlockPos) {
        if let Some(props) = prepare_scheduled_fluid(self, world, fluid, block_pos) {
            self.try_flow(world, fluid, block_pos, &props);
        }
    }

    /// Attempts to flow fluid from a position, prioritizing downward flow.
    ///
    /// Flow priority:
    /// 1. Down - if space below, create falling fluid (level 8)
    /// 2. Sides - spread horizontally using pathfinding
    ///
    /// Sources with 3+ adjacent sources also spread to sides when flowing down.
    fn try_flow(
        &self,
        world: &Arc<World>,
        fluid: &Fluid,
        block_pos: &BlockPos,
        props: &FlowingFluidProperties,
    ) {
        try_flow_with(
            self,
            world,
            fluid,
            block_pos,
            *props,
            |target, state| self.spread_to(world, fluid, target, state),
            || self.flow_to_sides(world, fluid, block_pos, props),
        );
    }

    fn count_source_neighbors(
        &self,
        world: &Arc<World>,
        fluid: &Fluid,
        block_pos: &BlockPos,
    ) -> i32 {
        let mut count = 0;
        for direction in [
            BlockDirection::North,
            BlockDirection::South,
            BlockDirection::West,
            BlockDirection::East,
        ] {
            let neighbor_pos = block_pos.offset(direction.to_offset());
            let neighbor_id = world.get_block_state_id(&neighbor_pos);
            if self
                .get_effective_props(fluid, neighbor_id)
                .is_some_and(|p| p.level == Level::L8 && p.falling == Falling::False)
            {
                count += 1;
            }
        }
        count
    }

    /// Calculates the new fluid state for a position based on neighbors and environment.
    ///
    /// Priority order:
    /// 1. Sources remain unchanged
    /// 2. Infinite source formation (2+ adjacent sources + solid/source below)
    /// 3. Fluid above forces falling state (level 8, falling)
    /// 4. Standard flow calculation from highest neighbor minus dropoff
    ///
    /// # Returns
    /// New fluid properties, or None if fluid should drain
    fn get_new_liquid(
        &self,
        world: &Arc<World>,
        fluid: &Fluid,
        block_pos: &BlockPos,
    ) -> Option<FlowingFluidProperties> {
        let current_state_id = world.get_block_state_id(block_pos);
        let current_props = FlowingFluidProperties::from_state_id(current_state_id, fluid);

        // Sources never change
        if current_props.level == Level::L8 && current_props.falling != Falling::True {
            return Some(current_props);
        }

        // First: check horizontal neighbors for infinite source formation
        let mut highest_neighbor = 0;
        let mut neighbor_source_count = 0;
        for direction in [
            BlockDirection::North,
            BlockDirection::South,
            BlockDirection::West,
            BlockDirection::East,
        ] {
            let neighbor_pos = block_pos.offset(direction.to_offset());
            let neighbor_state_id = world.get_block_state_id(&neighbor_pos);
            let Some(neighbor_props) = self.get_effective_props(fluid, neighbor_state_id) else {
                continue;
            };

            // Count horizontal non-falling sources for infinite source formation
            if neighbor_props.level == Level::L8 && neighbor_props.falling == Falling::False {
                neighbor_source_count += 1;
            }

            // Falling water from the side counts as level 8
            let neighbor_level = if neighbor_props.falling == Falling::True {
                8
            } else {
                i32::from(neighbor_props.level.to_index()) + 1
            };

            highest_neighbor = highest_neighbor.max(neighbor_level);
        }

        // Attempt infinite source formation first
        if self.can_convert_to_source(world) && neighbor_source_count >= 2 {
            let below_pos = block_pos.down();
            let below_state = world.get_block_state(&below_pos);
            let below_state_id = below_state.id;

            // Check if block below is a stable source of the same fluid
            let below_is_same_source = self
                .get_effective_props(fluid, below_state_id)
                .is_some_and(|p| p.level == Level::L8 && p.falling == Falling::False);

            // If the block below is solid (solid block) or a source of same fluid, form a source here.
            if below_is_same_source || below_state.is_solid_block() {
                return Some(self.get_source(fluid, false));
            }
            // Otherwise continue to standard falling/flowing logic
        }

        // Then: if there's water above, this block is ALWAYS level 8, falling=true
        let above_pos = block_pos.up();
        let above_state_id = world.get_block_state_id(&above_pos);

        if self.has_fluid_at(fluid, above_state_id) {
            return Some(self.get_flowing(fluid, Level::L8, true));
        }

        // Standard flowing calculation
        let drop_off = self.get_level_decrease_per_block(world);
        let new_level = highest_neighbor - drop_off;

        if new_level <= 0 {
            None
        } else {
            Some(self.get_flowing(fluid, Level::from_index(new_level as u16 - 1), false))
        }
    }

    /// Core spread logic with quiescence checks and state updates.
    ///
    /// Implements:
    /// - Quiescence: prevents unnecessary updates (e.g., source blocks, lower levels)
    /// - Infinite source formation checks (before and after placement)
    /// - Block replacement for non-fluid blocks
    /// - Fluid tick scheduling for non-source blocks
    ///
    /// Called by `spread_to` implementations after fluid-specific pre-checks.
    fn apply_spread(
        &self,
        world: &Arc<World>,
        fluid: &Fluid,
        pos: &BlockPos,
        state_id: BlockStateId,
        new_props: FlowingFluidProperties,
    ) {
        apply_spread_from(self, world, fluid, *pos, pos, state_id, new_props);
    }

    /// Checks if infinite source formation conditions are met.
    ///
    /// Requirements:
    /// - 2+ horizontally adjacent source blocks (level 8, non-falling)
    /// - Block below is either solid OR a source of the same fluid
    ///
    /// # Returns
    /// `true` if position should convert to a source block
    fn check_infinite_source_formation(
        &self,
        world: &Arc<World>,
        fluid: &Fluid,
        pos: &BlockPos,
    ) -> bool {
        // Count adjacent horizontal source blocks
        let mut source_count = 0;
        for direction in [
            BlockDirection::North,
            BlockDirection::South,
            BlockDirection::West,
            BlockDirection::East,
        ] {
            let neighbor_pos = pos.offset(direction.to_offset());
            let neighbor_state_id = world.get_block_state_id(&neighbor_pos);

            if self
                .get_effective_props(fluid, neighbor_state_id)
                .is_some_and(|p| p.level == Level::L8 && p.falling == Falling::False)
            {
                source_count += 1;
            }
        }

        // Need at least 2 source neighbors
        if source_count < 2 {
            return false;
        }

        // Check the block below
        let below_pos = pos.down();
        let below_state = world.get_block_state(&below_pos);
        let below_state_id = below_state.id;

        // Check if block below is a stable source of the same fluid
        let below_is_same_source = self
            .get_effective_props(fluid, below_state_id)
            .is_some_and(|p| p.level == Level::L8 && p.falling == Falling::False);

        // Convert to source if below is solid or a source of same fluid
        below_is_same_source || below_state.is_solid_block()
    }

    /// Spreads fluid to a target position with the given state.
    ///
    /// Default implementation delegates to `apply_spread`. Implementations like
    /// lava can override to add fluid-specific logic (e.g., water -> stone conversion).
    fn spread_to(&self, world: &Arc<World>, fluid: &Fluid, pos: &BlockPos, state_id: BlockStateId) {
        let new_props = FlowingFluidProperties::from_state_id(state_id, fluid);
        self.apply_spread(world, fluid, pos, state_id, new_props);
    }

    /// Spreads fluid horizontally to adjacent positions using pathfinding.
    ///
    /// Uses `get_spread` to find optimal flow directions (shortest distance to holes)
    /// and the computed fluid state for each target position.
    fn flow_to_sides(
        &self,
        world: &Arc<World>,
        fluid: &Fluid,
        block_pos: &BlockPos,
        props: &FlowingFluidProperties,
    ) {
        flow_to_sides_with(self, world, fluid, block_pos, *props, |target, state| {
            self.spread_to(world, fluid, target, state);
        });
    }
}

fn prepare_scheduled_fluid(
    behavior: &(impl FlowingFluid + ?Sized),
    world: &Arc<World>,
    fluid: &Fluid,
    pos: &BlockPos,
) -> Option<FlowingFluidProperties> {
    let state = world.get_block_state_id(pos);
    if !behavior.has_fluid_at(fluid, state) {
        return None;
    }

    let props = behavior.get_effective_props(fluid, state)?;
    let source = props.level == Level::L8 && props.falling != Falling::True;
    if source || state.to_block().is_waterlogged(state) {
        return Some(props);
    }

    let Some(updated) = behavior.get_new_liquid(world, fluid, pos) else {
        world.set_block_state(pos, Block::AIR.default_state.id, BlockFlags::NOTIFY_ALL);
        return None;
    };

    let next_state = updated.to_state_id(fluid);
    if next_state != state {
        world.set_block_state(pos, next_state, BlockFlags::NOTIFY_ALL);
        let delay = behavior.get_flow_speed(world);
        world.schedule_fluid_tick(fluid, *pos, delay, TickPriority::Normal);
    }
    Some(updated)
}

fn try_flow_with(
    behavior: &(impl FlowingFluid + ?Sized),
    world: &Arc<World>,
    fluid: &Fluid,
    pos: &BlockPos,
    props: FlowingFluidProperties,
    spread_down: impl FnOnce(&BlockPos, BlockStateId),
    spread_sides: impl FnOnce(),
) {
    let below = pos.down();
    let below_state = world.get_block_state(&below);
    if !physics::can_be_replaced(below_state, below_state.id.to_block(), fluid) {
        spread_sides();
        return;
    }

    let falling = behavior.get_flowing(fluid, Level::L8, true);
    spread_down(&below, falling.to_state_id(fluid));

    if props.level == Level::L8
        && props.falling == Falling::False
        && behavior.count_source_neighbors(world, fluid, pos) >= 3
    {
        spread_sides();
    }
}

fn flow_to_sides_with(
    behavior: &(impl FlowingFluid + ?Sized),
    world: &Arc<World>,
    fluid: &Fluid,
    block_pos: &BlockPos,
    props: FlowingFluidProperties,
    spread: impl Fn(&BlockPos, BlockStateId),
) {
    let drop_off = behavior.get_level_decrease_per_block(world);
    let current_level = i32::from(props.level.to_index()) + 1;
    let effective_level = if props.falling == Falling::True {
        7
    } else {
        current_level - drop_off
    };

    if effective_level <= 0 {
        return;
    }

    let plan = pathfinder::plan_spread(behavior, world, fluid, block_pos);
    for direction in plan.unavailable.into_iter().flatten() {
        world
            .level
            .defer_fluid_edge(*block_pos, direction, fluid.to_flowing());
    }

    for (direction, state_id) in plan.spread.into_iter().take(plan.count) {
        let side_pos = block_pos.offset(direction.to_offset());

        spread(&side_pos, state_id);
    }
}

// Keep the public destination-only hooks available to native fluid implementations.
pub(super) fn tick_builtin_fluid(
    behavior: &impl FlowingFluid,
    world: &Arc<World>,
    fluid: &Fluid,
    pos: &BlockPos,
    spread: impl Fn(&BlockPos, BlockStateId),
) {
    if let Some(props) = prepare_scheduled_fluid(behavior, world, fluid, pos) {
        try_flow_with(behavior, world, fluid, pos, props, &spread, || {
            flow_to_sides_with(behavior, world, fluid, pos, props, &spread);
        });
    }
}

pub(super) fn apply_spread_from(
    behavior: &(impl FlowingFluid + ?Sized),
    world: &Arc<World>,
    fluid: &Fluid,
    source: BlockPos,
    pos: &BlockPos,
    state_id: BlockStateId,
    new_props: FlowingFluidProperties,
) {
    let current_state_id = world.get_block_state_id(pos);
    let target_fluid = behavior.get_effective_props(fluid, current_state_id);
    if let Some(current_props) = target_fluid {
        let current_level = i32::from(current_props.level.to_index()) + 1;
        let new_level = i32::from(new_props.level.to_index()) + 1;
        let current_is_source =
            current_props.level == Level::L8 && current_props.falling == Falling::False;
        let new_is_source = new_props.level == Level::L8 && new_props.falling == Falling::False;

        // Never overwrite a source with anything
        if current_is_source {
            return;
        }

        // Check for infinite source formation before quiescence checks
        if !current_is_source && behavior.can_convert_to_source(world) {
            let should_convert = behavior.check_infinite_source_formation(world, fluid, pos);

            if should_convert {
                let source_props = behavior.get_source(fluid, false);
                let source_state_id = source_props.to_state_id(fluid);
                world.set_block_state(pos, source_state_id, BlockFlags::NOTIFY_ALL);

                // Sources don't need ticks
                return;
            }
        }

        // If new is a source, always accept it
        if new_is_source {
            // Continue to set state below
        } else if current_props.falling == new_props.falling {
            // Same falling state - check level
            if new_level <= current_level {
                return;
            }
        }
    }

    let mut event = BlockFromToEvent::new(source, *pos, state_id.to_block());
    if let Some(server) = world.server.upgrade() {
        server.plugin_manager.fire_blocking(&server, &mut event);
    }
    if event.cancelled {
        return;
    }

    let expected = if target_fluid.is_none() && !current_state_id.to_state().is_air() {
        // The flow and the break must both be approved before replacing the block.
        if world
            .break_block_if_current(pos, None, BlockFlags::NOTIFY_ALL, Some(current_state_id))
            .is_none()
        {
            return;
        }
        World::replacement_after_break(current_state_id)
    } else {
        current_state_id
    };
    if world
        .set_block_state_if(pos, state_id, BlockFlags::NOTIFY_ALL, |current| {
            current == expected
        })
        .is_none()
    {
        return;
    }

    // Check for infinite source formation after placing new fluid
    if behavior.can_convert_to_source(world) {
        let should_convert = behavior.check_infinite_source_formation(world, fluid, pos);

        if should_convert {
            let source_props = behavior.get_source(fluid, false);
            let source_state_id = source_props.to_state_id(fluid);
            world.set_block_state(pos, source_state_id, BlockFlags::NOTIFY_ALL);

            // Sources don't need ticks
            return;
        }
    }

    // Only schedule tick if not a source
    let is_source = new_props.level == Level::L8 && new_props.falling == Falling::False;

    if !is_source {
        let tick_delay = behavior.get_flow_speed(world);
        world.schedule_fluid_tick(fluid, *pos, tick_delay, TickPriority::Normal);
    }
}
