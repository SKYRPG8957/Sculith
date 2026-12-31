use std::sync::Arc;

use crate::block::blocks::note::NoteBlock;
use crate::block::entities::calibrated_sculk_sensor::CalibratedSculkSensorBlockEntity;
use crate::block::entities::sculk_sensor::{SculkSensorBlockEntity, contact};
use crate::block::{
    BlockBehaviour, BlockMetadata, EmitsRedstonePowerArgs, GetComparatorOutputArgs,
    GetRedstonePowerArgs, GetStateForNeighborUpdateArgs, OnEntityStepArgs, OnPlaceArgs,
    OnScheduledTickArgs, OnStateReplacedArgs, PathComputationType, PlacedArgs,
};
use crate::entity::EntityBase;
use crate::world::{World, game_event::GameEventContext};
use sculith_data::block_properties::{
    CalibratedSculkSensorLikeProperties, HorizontalFacing, SculkSensorLikeProperties,
    SculkSensorPhase,
};
use sculith_data::entity::EntityType;
use sculith_data::fluid::Fluid;
use sculith_data::game_event::GameEvent;
use sculith_data::sound::{Sound, SoundCategory};
use sculith_data::tag::{self, Taggable};
use sculith_data::{Block, BlockDirection, BlockId, BlockState, BlockStateId};
use sculith_util::math::position::BlockPos;
use sculith_world::tick::TickPriority;
use sculith_world::world::BlockFlags;

pub struct SculkSensorBlock;

impl BlockMetadata for SculkSensorBlock {
    fn ids() -> Box<[BlockId]> {
        [BlockId::SCULK_SENSOR, BlockId::CALIBRATED_SCULK_SENSOR].into()
    }
}

const fn horizontal_facing_to_dir(facing: HorizontalFacing) -> BlockDirection {
    match facing {
        HorizontalFacing::North => BlockDirection::North,
        HorizontalFacing::South => BlockDirection::South,
        HorizontalFacing::West => BlockDirection::West,
        HorizontalFacing::East => BlockDirection::East,
    }
}

/// Vanilla `SculkSensorBlock.updateNeighbours`: notifies both the sensor's own cell
/// and the cell below it, which receives strong direct power downwards.
fn update_neighbors(world: &Arc<World>, pos: &BlockPos) {
    world.update_neighbors(pos, None);
    world.update_neighbors(&pos.down(), None);
}

/// Both sensor variants carry the same phase property under different types.
fn sculk_sensor_phase(block: &Block, state_id: BlockStateId) -> SculkSensorPhase {
    if block.id == BlockId::CALIBRATED_SCULK_SENSOR {
        CalibratedSculkSensorLikeProperties::from_state_id(state_id).sculk_sensor_phase
    } else {
        SculkSensorLikeProperties::from_state_id(state_id).sculk_sensor_phase
    }
}

fn get_calibrated_sculk_sensor_input_strength(
    world: &World,
    pos: &BlockPos,
    facing: HorizontalFacing,
) -> u8 {
    let input_dir = horizontal_facing_to_dir(facing).opposite();
    let neighbor_pos = pos.offset(input_dir.to_offset());
    let (neighbor_block, neighbor_state) = world.get_block_and_state(&neighbor_pos);
    super::get_redstone_power(
        neighbor_block,
        neighbor_state,
        world,
        &neighbor_pos,
        input_dir,
    )
}

fn set_phase(
    world: &Arc<World>,
    pos: &BlockPos,
    old: BlockStateId,
    phase: SculkSensorPhase,
    power: u8,
) -> Option<bool> {
    let block = old.to_block();
    let (next, waterlogged) = match block.id {
        BlockId::SCULK_SENSOR => {
            let mut props = SculkSensorLikeProperties::from_state_id(old);
            props.sculk_sensor_phase = phase;
            props.power = power;
            (props.to_state_id(block), props.waterlogged)
        }
        BlockId::CALIBRATED_SCULK_SENSOR => {
            let mut props = CalibratedSculkSensorLikeProperties::from_state_id(old);
            props.sculk_sensor_phase = phase;
            props.power = power;
            (props.to_state_id(block), props.waterlogged)
        }
        _ => return None,
    };
    world.set_block_state_if(pos, next, BlockFlags::NOTIFY_ALL, |live| live == old)?;
    Some(waterlogged)
}

fn play_click(world: &World, pos: &BlockPos, active: bool) {
    let (java, bedrock) = if active {
        (Sound::BlockSculkSensorClicking, "power.on.sculk_sensor")
    } else {
        (
            Sound::BlockSculkSensorClickingStop,
            "power.off.sculk_sensor",
        )
    };
    world.play_block_sound(java, SoundCategory::Blocks, *pos);
    world.play_bedrock_level_sound(bedrock, &pos.to_centered_f64(), -1);
}

impl SculkSensorBlock {
    pub(crate) fn can_receive(world: &World, pos: &BlockPos, frequency: u8) -> bool {
        let (block, state) = world.get_block_and_state_id(pos);
        match block.id {
            BlockId::SCULK_SENSOR => sculk_sensor_phase(block, state) == SculkSensorPhase::Inactive,
            BlockId::CALIBRATED_SCULK_SENSOR => {
                let props = CalibratedSculkSensorLikeProperties::from_state_id(state);
                if props.sculk_sensor_phase != SculkSensorPhase::Inactive {
                    return false;
                }
                let input = get_calibrated_sculk_sensor_input_strength(world, pos, props.facing);
                input == 0 || input == frequency
            }
            _ => false,
        }
    }

    pub(crate) fn trigger(
        world: &Arc<World>,
        pos: &BlockPos,
        power: u8,
        frequency: u8,
        source: Option<&dyn EntityBase>,
    ) {
        let (block, state) = world.get_block_and_state_id(pos);
        let duration = match block.id {
            BlockId::SCULK_SENSOR => 30,
            BlockId::CALIBRATED_SCULK_SENSOR => 10,
            _ => return,
        };
        if sculk_sensor_phase(block, state) != SculkSensorPhase::Inactive {
            return;
        }
        let Some(waterlogged) = set_phase(world, pos, state, SculkSensorPhase::Active, power)
        else {
            return;
        };
        world.schedule_block_tick(
            block,
            *pos,
            super::tick_offset(duration),
            TickPriority::Normal,
        );
        update_neighbors(world, pos);
        let context = GameEventContext {
            source_entity: source,
        };
        resonate(world, pos, frequency, &context);
        world.emit_game_event_with_context(
            GameEvent::SculkSensorTendrilsClicking.name(),
            pos.to_centered_f64(),
            &context,
        );
        if !waterlogged {
            play_click(world, pos, true);
        }
    }
}

// Resonance follows vibration frequency, not the distance-attenuated redstone power.
const RESONANCE: [(GameEvent, u16); 15] = [
    (GameEvent::Resonate1, 0),
    (GameEvent::Resonate2, 2),
    (GameEvent::Resonate3, 4),
    (GameEvent::Resonate4, 6),
    (GameEvent::Resonate5, 7),
    (GameEvent::Resonate6, 9),
    (GameEvent::Resonate7, 10),
    (GameEvent::Resonate8, 12),
    (GameEvent::Resonate9, 14),
    (GameEvent::Resonate10, 15),
    (GameEvent::Resonate11, 18),
    (GameEvent::Resonate12, 19),
    (GameEvent::Resonate13, 21),
    (GameEvent::Resonate14, 22),
    (GameEvent::Resonate15, 24),
];

fn resonate(world: &World, pos: &BlockPos, frequency: u8, context: &GameEventContext<'_>) {
    let Some(&(event, note)) = RESONANCE.get(usize::from(frequency).wrapping_sub(1)) else {
        return;
    };
    for direction in BlockDirection::all() {
        let neighbor = pos.offset(direction.to_offset());
        if world
            .get_block(&neighbor)
            .has_tag(&tag::Block::MINECRAFT_VIBRATION_RESONATORS)
        {
            let origin = neighbor.to_centered_f64();
            world.emit_game_event_with_context(event.name(), origin, context);
            world.play_plugin_sound(
                Sound::BlockAmethystBlockResonate,
                SoundCategory::Blocks,
                &origin,
                1.0,
                NoteBlock::get_note_pitch(note),
            );
        }
    }
}

impl BlockBehaviour for SculkSensorBlock {
    fn on_place(&self, args: OnPlaceArgs<'_>) -> BlockStateId {
        if args.block.id == BlockId::CALIBRATED_SCULK_SENSOR {
            let mut props = CalibratedSculkSensorLikeProperties::default(args.block);
            props.facing = args.player.living_entity.entity.get_horizontal_facing();
            props.waterlogged = args.replacing.water_source();
            props.to_state_id(args.block)
        } else {
            let mut props = SculkSensorLikeProperties::default(args.block);
            props.waterlogged = args.replacing.water_source();
            props.to_state_id(args.block)
        }
    }

    fn on_entity_step(&self, args: OnEntityStepArgs<'_>) {
        if args.below_supporting_block
            || args.entity.is_spectator()
            || args.entity.get_entity().entity_type == &EntityType::WARDEN
        {
            return;
        }
        if let Some(entity) = args.world.get_block_entity(args.position) {
            contact(args.world, entity.as_ref(), args.entity);
        }
    }

    fn get_state_for_neighbor_update(
        &self,
        args: GetStateForNeighborUpdateArgs<'_>,
    ) -> BlockStateId {
        let waterlogged = if args.block.id == BlockId::CALIBRATED_SCULK_SENSOR {
            CalibratedSculkSensorLikeProperties::from_state_id(args.state_id).waterlogged
        } else {
            SculkSensorLikeProperties::from_state_id(args.state_id).waterlogged
        };
        if waterlogged {
            args.world.schedule_fluid_tick(
                &Fluid::WATER,
                *args.position,
                Fluid::WATER.flow_speed as u8,
                TickPriority::Normal,
            );
        }
        args.state_id
    }

    fn placed(&self, args: PlacedArgs<'_>) {
        if args.block.id == BlockId::CALIBRATED_SCULK_SENSOR {
            if args.world.get_block_entity(args.position).is_none() {
                let entity = CalibratedSculkSensorBlockEntity::new(*args.position);
                args.world.add_block_entity(Arc::new(entity));
            }
            if Block::from_state_id(args.old_state_id) != args.block {
                let mut props = CalibratedSculkSensorLikeProperties::from_state_id(args.state_id);
                if (props.power > 0 || props.sculk_sensor_phase != SculkSensorPhase::Inactive)
                    && !args
                        .world
                        .is_block_tick_scheduled(args.position, args.block)
                {
                    props.power = 0;
                    props.sculk_sensor_phase = SculkSensorPhase::Inactive;
                    args.world.set_block_state(
                        args.position,
                        props.to_state_id(args.block),
                        BlockFlags::NOTIFY_LISTENERS | BlockFlags::FORCE_STATE,
                    );
                }
            }
        } else if args.block.id == BlockId::SCULK_SENSOR {
            if args.world.get_block_entity(args.position).is_none() {
                let entity = SculkSensorBlockEntity::new(*args.position);
                args.world.add_block_entity(Arc::new(entity));
            }
            if Block::from_state_id(args.old_state_id) != args.block {
                let mut props = SculkSensorLikeProperties::from_state_id(args.state_id);
                if (props.power > 0 || props.sculk_sensor_phase != SculkSensorPhase::Inactive)
                    && !args
                        .world
                        .is_block_tick_scheduled(args.position, args.block)
                {
                    props.power = 0;
                    props.sculk_sensor_phase = SculkSensorPhase::Inactive;
                    args.world.set_block_state(
                        args.position,
                        props.to_state_id(args.block),
                        BlockFlags::NOTIFY_LISTENERS | BlockFlags::FORCE_STATE,
                    );
                }
            }
        }
    }

    fn emits_redstone_power(&self, _args: EmitsRedstonePowerArgs<'_>) -> bool {
        true
    }

    fn get_weak_redstone_power(&self, args: GetRedstonePowerArgs<'_>) -> u8 {
        if args.block.id == BlockId::SCULK_SENSOR {
            let props = SculkSensorLikeProperties::from_state_id(args.state.id);
            if props.sculk_sensor_phase == SculkSensorPhase::Active {
                props.power
            } else {
                0
            }
        } else if args.block.id == BlockId::CALIBRATED_SCULK_SENSOR {
            let props = CalibratedSculkSensorLikeProperties::from_state_id(args.state.id);
            // A calibrated sensor never emits toward its input.
            if props.sculk_sensor_phase == SculkSensorPhase::Active
                && args.direction != horizontal_facing_to_dir(props.facing)
            {
                props.power
            } else {
                0
            }
        } else {
            0
        }
    }

    fn get_strong_redstone_power(&self, args: GetRedstonePowerArgs<'_>) -> u8 {
        // Vanilla SculkSensorBlock.getDirectSignal: Direction.UP ? getSignal(...) : 0
        if args.direction == BlockDirection::Up {
            self.get_weak_redstone_power(args)
        } else {
            0
        }
    }

    fn get_comparator_output(&self, args: GetComparatorOutputArgs<'_>) -> Option<u8> {
        // Vanilla reads the frequency only while the sensor is active.
        if sculk_sensor_phase(args.block, args.state.id) != SculkSensorPhase::Active {
            return Some(0);
        }

        let be = args.world.get_block_entity(args.position)?;
        if let Some(sensor_be) = be.as_any().downcast_ref::<SculkSensorBlockEntity>() {
            return Some(
                *sensor_be
                    .last_vibration_frequency
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) as u8,
            );
        }
        if let Some(cal_be) = be
            .as_any()
            .downcast_ref::<CalibratedSculkSensorBlockEntity>()
        {
            return Some(
                *cal_be
                    .last_vibration_frequency
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) as u8,
            );
        }
        None
    }

    fn on_scheduled_tick(&self, args: OnScheduledTickArgs<'_>) {
        let (block, state) = args.world.get_block_and_state_id(args.position);
        if block != args.block {
            return;
        }
        let next = match sculk_sensor_phase(block, state) {
            SculkSensorPhase::Active => SculkSensorPhase::Cooldown,
            SculkSensorPhase::Cooldown => SculkSensorPhase::Inactive,
            SculkSensorPhase::Inactive => return,
        };
        let Some(waterlogged) = set_phase(args.world, args.position, state, next, 0) else {
            return;
        };
        if next == SculkSensorPhase::Cooldown {
            update_neighbors(args.world, args.position);
            args.world.schedule_block_tick(
                block,
                *args.position,
                super::tick_offset(10),
                TickPriority::Normal,
            );
        } else if !waterlogged {
            play_click(args.world, args.position, false);
        }
    }

    fn on_state_replaced(&self, args: OnStateReplacedArgs<'_>) {
        if sculk_sensor_phase(args.block, args.old_state_id) == SculkSensorPhase::Active {
            update_neighbors(args.world, args.position);
        }
    }

    fn is_pathfindable(&self, _state: &BlockState, _computation_type: PathComputationType) -> bool {
        false
    }
}

#[cfg(test)]
mod tests;
