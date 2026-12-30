use std::sync::Arc;

use crate::{
    block::{
        BlockBehaviour, CanPlaceAtArgs, GetStateForNeighborUpdateArgs, OnLandedUponArgs,
        OnPlaceArgs, OnProjectileHitArgs, OnScheduledTickArgs, PathComputationType, RandomTickArgs,
    },
    entity::{EntityBase, falling::FallingEntity},
    world::World,
};
use rand::RngExt;
use sculith_data::{
    Block, BlockDirection, BlockId, BlockState, BlockStateId,
    block_properties::{
        IcicleLikeProperties, PointedDripstoneLikeProperties, SpeleothemThickness,
        VerticalDirection,
    },
    entity::EntityType,
    fluid::Fluid,
    game_event::GameEvent,
    tag::{self, Taggable},
    world::WorldEvent,
};
use sculith_macros::sculith_block_from_tag;
use sculith_util::math::{boundingbox::BoundingBox, position::BlockPos};
use sculith_world::{
    tick::TickPriority,
    world::{BlockAccessor, BlockFlags},
};

const MAX_SEARCH_LENGTH_WHEN_CHECKING_DRIP_TYPE: i32 = 11;
const MAX_SEARCH_LENGTH_BETWEEN_STALACTITE_TIP_AND_CAULDRON: i32 = 11;
const WATER_TRANSFER_PROBABILITY_PER_RANDOM_TICK: f32 = 0.175_781_25;
const LAVA_TRANSFER_PROBABILITY_PER_RANDOM_TICK: f32 = 0.058_593_75;
const GROWTH_PROBABILITY_PER_RANDOM_TICK: f32 = 0.011_377_778;
const MAX_STALAGMITE_SEARCH_RANGE_WHEN_GROWING: i32 = 10;
const POINTED_DRIPSTONE_MAX_GROWTH_LENGTH: i32 = 7;
const SULFUR_SPIKE_MAX_GROWTH_LENGTH: i32 = 2;
const ICICLE_MAX_GROWTH_LENGTH: i32 = 4;
const REQUIRED_SPACE_TO_DRIP_THROUGH_NON_SOLID_BLOCK: BoundingBox =
    BoundingBox::new_array([0.375, 0.0, 0.375], [0.625, 1.0, 0.625]);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CauldronDripFluid {
    Water,
    Lava,
}

#[sculith_block_from_tag("minecraft:speleothems")]
pub struct DripstoneBlock;

impl BlockBehaviour for DripstoneBlock {
    fn can_place_at(&self, args: CanPlaceAtArgs<'_>) -> bool {
        if args.direction.is_some() {
            return [VerticalDirection::Down, VerticalDirection::Up]
                .into_iter()
                .any(|direction| {
                    can_support_dripstone(
                        args.block_accessor,
                        args.block,
                        &step_vertical(args.position, direction),
                        direction,
                    )
                });
        }
        // A falling block tests its own state against the support, not the state it replaces.
        if args.state.id.to_block() != args.block {
            return false;
        }
        let support = flip_dir(spike_properties(args.state.id).vertical_direction);
        can_support_dripstone(
            args.block_accessor,
            args.block,
            &step_vertical(args.position, support),
            support,
        )
    }

    fn on_place(&self, args: OnPlaceArgs<'_>) -> BlockStateId {
        let preferred = if args.player.rotation().1 > 0.0 {
            VerticalDirection::Down
        } else {
            VerticalDirection::Up
        };
        let Some(support) = [preferred, flip_dir(preferred)]
            .into_iter()
            .find(|&direction| {
                can_support_dripstone(
                    args.world,
                    args.block,
                    &step_vertical(args.position, direction),
                    direction,
                )
            })
        else {
            return BlockStateId::AIR;
        };
        let tip = flip_dir(support);
        spike_state(
            args.block,
            IcicleLikeProperties {
                attached: args.world.get_block(&step_vertical(args.position, support))
                    != args.block,
                thickness: thickness(
                    args.world,
                    args.block,
                    args.position,
                    tip,
                    !args.player.get_entity().is_sneaking(),
                ),
                vertical_direction: tip,
                waterlogged: args.replacing.water_source(),
            },
        )
    }

    fn get_state_for_neighbor_update(
        &self,
        args: GetStateForNeighborUpdateArgs<'_>,
    ) -> BlockStateId {
        let mut dripstone_props = spike_properties(args.state_id);
        if dripstone_props.waterlogged {
            args.world.schedule_fluid_tick(
                &Fluid::WATER,
                *args.position,
                Fluid::WATER.flow_speed as u8,
                TickPriority::Normal,
            );
        }
        let Some(changed) = block_direction_to_vertical_direction(args.direction) else {
            return args.state_id;
        };
        let tip = dripstone_props.vertical_direction;
        let hanging = tip == VerticalDirection::Down;
        if hanging
            && args
                .world
                .is_block_tick_scheduled(args.position, args.block)
        {
            return args.state_id;
        }
        if changed == flip_dir(tip)
            && !can_support_dripstone(args.world, args.block, args.neighbor_position, changed)
        {
            // The scheduler drains offset zero on the next tick. Hanging
            // sections fall after two ticks, standing ones break after one.
            args.world.schedule_block_tick(
                args.block,
                *args.position,
                u8::from(hanging),
                TickPriority::Normal,
            );
            return args.state_id;
        }
        dripstone_props.thickness = thickness(
            args.world,
            args.block,
            args.position,
            tip,
            dripstone_props.thickness == SpeleothemThickness::TipMerge,
        );
        spike_state(args.block, dripstone_props)
    }

    fn on_scheduled_tick(&self, args: OnScheduledTickArgs<'_>) {
        let Some(state) = args.world.get_block_state_id_if_loaded(args.position) else {
            return;
        };
        if state.to_block() != args.block {
            return;
        }
        if spike_properties(state).vertical_direction == VerticalDirection::Down {
            // Restoring the ceiling does not undo a previously scheduled fall.
            fall_column(args.world, *args.position, state);
        } else {
            let unsupported = || {
                !can_support_dripstone(
                    args.world.as_ref(),
                    args.block,
                    &args.position.down(),
                    VerticalDirection::Down,
                )
            };
            if unsupported() {
                args.world.break_block_guarded(
                    args.position,
                    None,
                    BlockFlags::NOTIFY_ALL,
                    Some(state),
                    |_| unsupported(),
                );
            }
        }
    }

    fn on_landed_upon(&self, args: OnLandedUponArgs<'_>) {
        let entity_pos = args.entity.get_entity().pos.load();
        let pos = BlockPos::floored(entity_pos.x, entity_pos.y, entity_pos.z);
        let (block, state_id) = args.world.get_block_and_state_id(&pos);
        if block == &Block::POINTED_DRIPSTONE || block == &Block::ICICLE {
            let props = spike_properties(state_id);
            if props.vertical_direction == VerticalDirection::Up
                && props.thickness == SpeleothemThickness::Tip
            {
                if let Some(living) = args.entity.get_living_entity() {
                    living.handle_fall_damage(args.entity, args.fall_distance + 2.5, 2.0);
                }
                return;
            }
        }
        if let Some(living) = args.entity.get_living_entity() {
            living.handle_fall_damage(args.entity, args.fall_distance, 1.0);
        }
    }

    fn on_projectile_hit(&self, args: OnProjectileHitArgs<'_>) {
        const TRIDENT_BREAK_MIN_SPEED: f64 = 0.6;

        let projectile_entity = args.projectile.get_entity();
        if projectile_entity.entity_type == &EntityType::TRIDENT
            && projectile_entity.velocity.load().length() > TRIDENT_BREAK_MIN_SPEED
            && args.world.is_in_build_limit(*args.position)
            && args.state.id.to_block() == args.block
        {
            args.world
                .break_block_from_projectile(args.position, args.state.id, args.projectile);
        }
    }

    fn random_tick(&self, args: RandomTickArgs<'_>) {
        let Some(state_id) = args.world.get_block_state_id_if_loaded(args.position) else {
            return;
        };
        if state_id.to_block() != args.block {
            return;
        }
        if args.block == &Block::ICICLE && melts(args.world, args.position) {
            melt_icicle(args.world, args.position, state_id);
            return;
        }
        let mut rng = rand::rng();
        if args.block == &Block::POINTED_DRIPSTONE {
            maybe_transfer_fluid(args.world, args.position, state_id, rng.random::<f32>());
        }
        if rng.random::<f32>() < GROWTH_PROBABILITY_PER_RANDOM_TICK
            && is_stalactite_start_pos(args.world, args.block, args.position, state_id)
        {
            grow_stalactite_or_stalagmite_if_possible(
                args.world,
                args.block,
                args.position,
                state_id,
                args.block == &Block::ICICLE || rng.random::<bool>(),
            );
        }
    }

    fn is_pathfindable(&self, _state: &BlockState, _computation_type: PathComputationType) -> bool {
        false
    }
}

#[derive(Clone, Copy)]
struct FluidAboveStalactite {
    pos: BlockPos,
    fluid: CauldronDripFluid,
    from_mud: bool,
}

pub(crate) fn cauldron_drip_fluid(
    world: &World,
    cauldron_pos: &BlockPos,
) -> Option<CauldronDripFluid> {
    let tip_pos = find_stalactite_tip_above_cauldron(world, cauldron_pos)?;
    let (tip_block, tip_state_id) = world.get_block_and_state_id(&tip_pos);
    get_fluid_above_stalactite(world, tip_block, &tip_pos, tip_state_id).map(|info| info.fluid)
}

pub(crate) fn maybe_transfer_fluid(
    world: &Arc<World>,
    pos: &BlockPos,
    state_id: BlockStateId,
    random_value: f32,
) {
    if random_value >= WATER_TRANSFER_PROBABILITY_PER_RANDOM_TICK {
        return;
    }
    if !is_stalactite_start_pos(world, &Block::POINTED_DRIPSTONE, pos, state_id) {
        return;
    }
    let Some(fluid_info) =
        get_fluid_above_stalactite(world, &Block::POINTED_DRIPSTONE, pos, state_id)
    else {
        return;
    };
    let transfer_probability = match fluid_info.fluid {
        CauldronDripFluid::Water => WATER_TRANSFER_PROBABILITY_PER_RANDOM_TICK,
        CauldronDripFluid::Lava => LAVA_TRANSFER_PROBABILITY_PER_RANDOM_TICK,
    };
    if random_value >= transfer_probability {
        return;
    }
    let Some(tip_pos) = find_tip(
        world,
        &Block::POINTED_DRIPSTONE,
        pos,
        state_id,
        MAX_SEARCH_LENGTH_WHEN_CHECKING_DRIP_TYPE,
        false,
    ) else {
        return;
    };

    if fluid_info.from_mud && fluid_info.fluid == CauldronDripFluid::Water {
        world.set_block_state(
            &fluid_info.pos,
            Block::CLAY.default_state.id,
            BlockFlags::NOTIFY_ALL,
        );
        world.emit_game_event(
            GameEvent::BlockChange.name(),
            fluid_info.pos.to_centered_f64(),
        );
        world.sync_world_event(WorldEvent::DripstoneDrip, tip_pos, 0);
        return;
    }

    if let Some((cauldron_pos, cauldron_block)) =
        find_fillable_cauldron_below_stalactite_tip(world, &tip_pos, fluid_info.fluid)
    {
        world.sync_world_event(WorldEvent::DripstoneDrip, tip_pos, 0);
        let fall_distance = (tip_pos.0.y - cauldron_pos.0.y).max(0);
        let delay = (50 + fall_distance).min(i32::from(u8::MAX)) as u8;
        world.schedule_block_tick(cauldron_block, cauldron_pos, delay, TickPriority::Normal);
    }
}

fn grow_stalactite_or_stalagmite_if_possible(
    world: &Arc<World>,
    speleothem: &Block,
    stalactite_start_pos: &BlockPos,
    stalactite_start_state_id: BlockStateId,
    grow_downward: bool,
) {
    if !can_speleothem_grow(world, speleothem, stalactite_start_pos) {
        return;
    }
    let max_growth_length = if speleothem == &Block::SULFUR_SPIKE {
        SULFUR_SPIKE_MAX_GROWTH_LENGTH
    } else if speleothem == &Block::ICICLE {
        ICICLE_MAX_GROWTH_LENGTH
    } else {
        POINTED_DRIPSTONE_MAX_GROWTH_LENGTH
    };
    let Some(tip_pos) = find_tip(
        world,
        speleothem,
        stalactite_start_pos,
        stalactite_start_state_id,
        max_growth_length,
        false,
    ) else {
        return;
    };
    let (tip_block, tip_state_id) = world.get_block_and_state_id(&tip_pos);
    if !is_free_hanging_stalactite(tip_block, tip_state_id)
        || !can_tip_grow(world, speleothem, &tip_pos, VerticalDirection::Down)
    {
        return;
    }

    if grow_downward {
        grow_speleothem(world, speleothem, &tip_pos, VerticalDirection::Down);
    } else {
        grow_stalagmite_below(world, speleothem, &tip_pos);
    }
}

fn is_still_fluid_source(world: &World, pos: &BlockPos, expected: &Fluid) -> bool {
    let (fluid, fluid_state) = world.get_fluid_and_fluid_state(pos);
    fluid_state.is_source && fluid.matches_type(expected)
}

fn can_speleothem_grow(world: &World, speleothem: &Block, start_pos: &BlockPos) -> bool {
    if speleothem == &Block::SULFUR_SPIKE {
        return world.get_block(&start_pos.up()) == &Block::SULFUR;
    }
    if speleothem == &Block::ICICLE {
        return world.get_block(&start_pos.up()) == &Block::PACKED_ICE && !melts(world, start_pos);
    }
    if world.get_block(&start_pos.up()) != &Block::DRIPSTONE_BLOCK {
        return false;
    }
    let above_two = start_pos.up_height(2);
    is_still_fluid_source(world, &above_two, &Fluid::WATER)
}

fn can_tip_grow(
    world: &World,
    speleothem: &Block,
    tip_pos: &BlockPos,
    grow_dir: VerticalDirection,
) -> bool {
    let grow_pos = step_vertical(tip_pos, grow_dir);
    if world.get_fluid(&grow_pos).id != Fluid::EMPTY.id {
        return false;
    }
    let (block, state) = world.get_block_and_state(&grow_pos);
    state.is_air()
        || is_unmerged_tip_with_direction(block, state.id, speleothem, flip_dir(grow_dir))
}

fn grow_speleothem(
    world: &Arc<World>,
    speleothem: &Block,
    grow_from_pos: &BlockPos,
    grow_to_dir: VerticalDirection,
) {
    let target_pos = step_vertical(grow_from_pos, grow_to_dir);
    let (existing_block, existing_state) = world.get_block_and_state(&target_pos);
    if speleothem != &Block::ICICLE
        && is_unmerged_tip_with_direction(
            existing_block,
            existing_state.id,
            speleothem,
            flip_dir(grow_to_dir),
        )
    {
        let (stalactite_pos, stalagmite_pos) = if grow_to_dir == VerticalDirection::Down {
            (target_pos.up(), target_pos)
        } else {
            (target_pos, target_pos.down())
        };
        place_grown_speleothem(
            world,
            speleothem,
            &stalactite_pos,
            VerticalDirection::Down,
            SpeleothemThickness::TipMerge,
        );
        place_grown_speleothem(
            world,
            speleothem,
            &stalagmite_pos,
            VerticalDirection::Up,
            SpeleothemThickness::TipMerge,
        );
    } else if existing_state.is_air() || existing_block == &Block::WATER {
        place_grown_speleothem(
            world,
            speleothem,
            &target_pos,
            grow_to_dir,
            SpeleothemThickness::Tip,
        );
    }
}

fn place_grown_speleothem(
    world: &Arc<World>,
    speleothem: &Block,
    pos: &BlockPos,
    direction: VerticalDirection,
    thickness: SpeleothemThickness,
) {
    let state_id = spike_state(
        speleothem,
        IcicleLikeProperties {
            attached: false,
            vertical_direction: direction,
            thickness,
            waterlogged: is_still_fluid_source(world, pos, &Fluid::WATER),
        },
    );
    world.set_block_state_if(pos, state_id, BlockFlags::NOTIFY_ALL, |old| {
        old.to_state().is_air()
            || old.to_block() == &Block::WATER
            || (thickness == SpeleothemThickness::TipMerge && old.to_block() == speleothem)
    });
}

fn grow_stalagmite_below(world: &Arc<World>, speleothem: &Block, pos_above_stalagmite: &BlockPos) {
    let mut scan_pos = *pos_above_stalagmite;
    for _ in 0..MAX_STALAGMITE_SEARCH_RANGE_WHEN_GROWING {
        scan_pos = scan_pos.down();
        if world.get_fluid(&scan_pos).id != Fluid::EMPTY.id {
            return;
        }
        let (block, state) = world.get_block_and_state(&scan_pos);
        if is_unmerged_tip_with_direction(block, state.id, speleothem, VerticalDirection::Up)
            && can_tip_grow(world, speleothem, &scan_pos, VerticalDirection::Up)
        {
            grow_speleothem(world, speleothem, &scan_pos, VerticalDirection::Up);
            return;
        }
        let below_scan = scan_pos.down();
        if can_support_dripstone(
            world.as_ref(),
            speleothem,
            &below_scan,
            VerticalDirection::Down,
        ) && !world
            .get_fluid(&below_scan)
            .has_tag(&tag::Fluid::MINECRAFT_WATER)
        {
            grow_speleothem(world, speleothem, &below_scan, VerticalDirection::Up);
            return;
        }
        if speleothem == &Block::POINTED_DRIPSTONE && !can_drip_through(world, &scan_pos, state) {
            return;
        }
    }
}

fn get_fluid_above_stalactite(
    world: &World,
    speleothem: &Block,
    stalactite_pos: &BlockPos,
    stalactite_state_id: BlockStateId,
) -> Option<FluidAboveStalactite> {
    if !is_stalactite(speleothem, stalactite_state_id) {
        return None;
    }
    let root_pos = find_root_block(
        world,
        speleothem,
        stalactite_pos,
        stalactite_state_id,
        MAX_SEARCH_LENGTH_WHEN_CHECKING_DRIP_TYPE,
    )?;
    let above_pos = root_pos.up();
    let above_block = world.get_block(&above_pos);
    if above_block == &Block::MUD && !world.dimension.water_evaporates {
        return Some(FluidAboveStalactite {
            pos: above_pos,
            fluid: CauldronDripFluid::Water,
            from_mud: true,
        });
    }
    let (fluid, fluid_state) = world.get_fluid_and_fluid_state(&above_pos);
    let drip_fluid = if fluid_state.is_source && fluid.matches_type(&Fluid::WATER) {
        CauldronDripFluid::Water
    } else if fluid_state.is_source && fluid.matches_type(&Fluid::LAVA) {
        CauldronDripFluid::Lava
    } else {
        return None;
    };
    Some(FluidAboveStalactite {
        pos: above_pos,
        fluid: drip_fluid,
        from_mud: false,
    })
}

fn find_root_block(
    world: &World,
    speleothem: &Block,
    pos: &BlockPos,
    state_id: BlockStateId,
    max_steps: i32,
) -> Option<BlockPos> {
    let tip_dir = spike_properties(state_id).vertical_direction;
    let step_dir = flip_dir(tip_dir);
    let mut current = *pos;
    for _ in 1..max_steps {
        current = step_vertical(&current, step_dir);
        if is_outside_build_height(world, current.0.y) {
            return None;
        }
        let (block, cur_state_id) = world.get_block_and_state_id(&current);
        if block != speleothem {
            return Some(current);
        }
        if spike_properties(cur_state_id).vertical_direction != tip_dir {
            return None;
        }
    }
    None
}

fn find_tip(
    world: &World,
    speleothem: &Block,
    pos: &BlockPos,
    state_id: BlockStateId,
    max_steps: i32,
    include_merged: bool,
) -> Option<BlockPos> {
    if is_tip(speleothem, state_id, include_merged) {
        return Some(*pos);
    }
    let search_dir = spike_properties(state_id).vertical_direction;
    let mut current = *pos;
    for _ in 1..max_steps {
        current = step_vertical(&current, search_dir);
        if is_outside_build_height(world, current.0.y) {
            return None;
        }
        let (block, cur_state_id) = world.get_block_and_state_id(&current);
        if is_tip(block, cur_state_id, include_merged) && block == speleothem {
            let props = spike_properties(cur_state_id);
            if props.vertical_direction == search_dir {
                return Some(current);
            }
        }
        if block != speleothem || spike_properties(cur_state_id).vertical_direction != search_dir {
            return None;
        }
    }
    None
}

fn find_fillable_cauldron_below_stalactite_tip(
    world: &World,
    stalactite_tip_pos: &BlockPos,
    fluid: CauldronDripFluid,
) -> Option<(BlockPos, &'static Block)> {
    let mut current = *stalactite_tip_pos;
    for _ in 1..MAX_SEARCH_LENGTH_BETWEEN_STALACTITE_TIP_AND_CAULDRON {
        current = current.down();
        if is_outside_build_height(world, current.0.y) {
            return None;
        }
        let (block, state) = world.get_block_and_state(&current);
        if can_cauldron_receive_drip(block.id, state.id, fluid) {
            return Some((current, block));
        }
        if !can_drip_through(world, &current, state) {
            return None;
        }
    }
    None
}

fn find_stalactite_tip_above_cauldron(world: &World, cauldron_pos: &BlockPos) -> Option<BlockPos> {
    let mut current = *cauldron_pos;
    for _ in 1..MAX_SEARCH_LENGTH_BETWEEN_STALACTITE_TIP_AND_CAULDRON {
        current = current.up();
        if is_outside_build_height(world, current.0.y) {
            return None;
        }
        let (block, state) = world.get_block_and_state(&current);
        if is_free_hanging_stalactite(block, state.id) {
            return Some(current);
        }
        if !can_drip_through(world, &current, state) {
            return None;
        }
    }
    None
}

fn can_cauldron_receive_drip(
    block_id: BlockId,
    _state_id: BlockStateId,
    fluid: CauldronDripFluid,
) -> bool {
    match block_id {
        BlockId::CAULDRON => true,
        // Vanilla `LayeredCauldronBlock.canReceiveStalactiteDrip`: water cauldron accepts water
        // regardless of fullness when scheduling; `receiveStalactiteDrip` checks `!isFull`.
        BlockId::WATER_CAULDRON => fluid == CauldronDripFluid::Water,
        _ => false,
    }
}

fn can_drip_through(world: &World, pos: &BlockPos, state: &BlockState) -> bool {
    if state.is_air() {
        return true;
    }
    if state.is_solid_render() || world.get_fluid(pos).id != Fluid::EMPTY.id {
        return false;
    }
    !state
        .get_block_collision_shapes()
        .any(|shape| shape.intersects(&REQUIRED_SPACE_TO_DRIP_THROUGH_NON_SOLID_BLOCK))
}

fn is_stalactite_start_pos(
    world: &World,
    speleothem: &Block,
    pos: &BlockPos,
    state_id: BlockStateId,
) -> bool {
    is_stalactite(speleothem, state_id) && world.get_block(&pos.up()) != speleothem
}

fn is_stalactite(block: &Block, state_id: BlockStateId) -> bool {
    block.has_tag(&tag::Block::MINECRAFT_SPELEOTHEMS)
        && spike_properties(state_id).vertical_direction == VerticalDirection::Down
}

fn is_free_hanging_stalactite(block: &Block, state_id: BlockStateId) -> bool {
    if !block.has_tag(&tag::Block::MINECRAFT_SPELEOTHEMS) {
        return false;
    }
    let props = spike_properties(state_id);
    props.vertical_direction == VerticalDirection::Down
        && props.thickness == SpeleothemThickness::Tip
        && !props.waterlogged
}

fn is_tip(block: &Block, state_id: BlockStateId, include_merged: bool) -> bool {
    if !block.has_tag(&tag::Block::MINECRAFT_SPELEOTHEMS) {
        return false;
    }
    let thickness = spike_properties(state_id).thickness;
    thickness == SpeleothemThickness::Tip
        || (include_merged && thickness == SpeleothemThickness::TipMerge)
}

fn is_unmerged_tip_with_direction(
    block: &Block,
    state_id: BlockStateId,
    expected_block: &Block,
    tip_dir: VerticalDirection,
) -> bool {
    block == expected_block
        && is_tip(block, state_id, false)
        && spike_properties(state_id).vertical_direction == tip_dir
}

fn step_vertical(pos: &BlockPos, dir: VerticalDirection) -> BlockPos {
    match dir {
        VerticalDirection::Up => pos.up(),
        VerticalDirection::Down => pos.down(),
    }
}

const fn is_outside_build_height(world: &World, y: i32) -> bool {
    y < world.dimension.min_y || y >= world.dimension.min_y + world.dimension.height
}

// The ice variant has one more property. Use its superset of fields for
// calculations and always encode through the correct generated schema.
fn spike_properties(id: BlockStateId) -> IcicleLikeProperties {
    if id.to_block() == &Block::ICICLE {
        return IcicleLikeProperties::from_state_id(id);
    }
    let props = PointedDripstoneLikeProperties::from_state_id(id);
    IcicleLikeProperties {
        attached: false,
        thickness: props.thickness,
        vertical_direction: props.vertical_direction,
        waterlogged: props.waterlogged,
    }
}

fn spike_state(block: &Block, props: IcicleLikeProperties) -> BlockStateId {
    if block == &Block::ICICLE {
        return props.to_state_id(block);
    }
    PointedDripstoneLikeProperties {
        thickness: props.thickness,
        vertical_direction: props.vertical_direction,
        waterlogged: props.waterlogged,
    }
    .to_state_id(block)
}

/// BDS reports each broken section as a detached downward tip, including the base.
pub(crate) fn impact_tip(block: &Block) -> BlockStateId {
    spike_state(
        block,
        IcicleLikeProperties {
            attached: false,
            thickness: SpeleothemThickness::Tip,
            vertical_direction: VerticalDirection::Down,
            waterlogged: false,
        },
    )
}

pub(crate) fn with_waterlogged(state: BlockStateId, waterlogged: bool) -> BlockStateId {
    let mut props = spike_properties(state);
    props.waterlogged = waterlogged;
    spike_state(state.to_block(), props)
}

fn thickness(
    world: &World,
    block: &Block,
    pos: &BlockPos,
    tip: VerticalDirection,
    merge: bool,
) -> SpeleothemThickness {
    let (ahead, state) = world.get_block_and_state_id(&step_vertical(pos, tip));
    if !ahead.has_tag(&tag::Block::MINECRAFT_SPELEOTHEMS) {
        return SpeleothemThickness::Tip;
    }
    let props = spike_properties(state);
    if props.vertical_direction != tip {
        return if ahead == block && (merge || props.thickness == SpeleothemThickness::TipMerge) {
            SpeleothemThickness::TipMerge
        } else {
            SpeleothemThickness::Tip
        };
    }
    if is_tip(ahead, state, true) {
        return SpeleothemThickness::Frustum;
    }
    let (behind, support) = world.get_block_and_state_id(&step_vertical(pos, flip_dir(tip)));
    if behind.has_tag(&tag::Block::MINECRAFT_SPELEOTHEMS)
        && spike_properties(support).vertical_direction == tip
    {
        SpeleothemThickness::Middle
    } else {
        SpeleothemThickness::Base
    }
}

fn melts(world: &World, pos: &BlockPos) -> bool {
    world.dimension.water_evaporates
        || world
            .get_block_light_level(pos)
            .is_some_and(|level| level > 4)
        || [pos.down(), pos.down_height(2)].iter().any(|below| {
            world
                .get_block(below)
                .has_tag(&tag::Block::MINECRAFT_MELTS_ICICLE_ABOVE)
        })
}

fn melt_icicle(world: &Arc<World>, pos: &BlockPos, state: BlockStateId) {
    let tip = spike_properties(state).vertical_direction;
    let extended = || world.get_block(&step_vertical(pos, flip_dir(tip))) == &Block::ICICLE;
    if !extended() {
        return;
    }
    let should_break = || {
        tip == VerticalDirection::Up
            || (is_tip(&Block::ICICLE, state, true) && !world.get_block(&pos.down()).is_air())
    };
    if should_break() {
        world.break_block_guarded(pos, None, BlockFlags::NOTIFY_ALL, Some(state), |_| {
            extended() && melts(world, pos) && should_break()
        });
    } else {
        fall_column(world, *pos, state);
    }
}

fn fall_column(world: &Arc<World>, start: BlockPos, mut state: BlockStateId) {
    let mut pos = start;
    while is_stalactite(state.to_block(), state) {
        let tip = is_tip(state.to_block(), state, true);
        let damage = if tip {
            (1 + start.0.y - pos.0.y).max(6) as f32
        } else {
            0.0
        };
        if !FallingEntity::fall_speleothem(world, pos, state, damage) || tip {
            break;
        }
        pos = pos.down();
        let Some(next) = world.get_block_state_id_if_loaded(&pos) else {
            break;
        };
        state = next;
    }
}

fn can_support_dripstone(
    block_accessor: &dyn BlockAccessor,
    speleothem: &Block,
    support_pos: &BlockPos,
    support_dir: VerticalDirection,
) -> bool {
    let (support_block, support_state) = block_accessor.get_block_and_state(support_pos);
    if support_block == speleothem {
        let props = spike_properties(support_state.id);
        return props.vertical_direction == flip_dir(support_dir);
    }
    let face = match support_dir {
        VerticalDirection::Up => BlockDirection::Down,
        VerticalDirection::Down => BlockDirection::Up,
    };
    support_state.is_side_solid(face)
}

const fn block_direction_to_vertical_direction(dir: BlockDirection) -> Option<VerticalDirection> {
    match dir {
        BlockDirection::Up => Some(VerticalDirection::Up),
        BlockDirection::Down => Some(VerticalDirection::Down),
        _ => None,
    }
}

const fn flip_dir(dir: VerticalDirection) -> VerticalDirection {
    match dir {
        VerticalDirection::Up => VerticalDirection::Down,
        VerticalDirection::Down => VerticalDirection::Up,
    }
}
