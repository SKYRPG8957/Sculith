use std::sync::{Arc, Mutex, PoisonError};

use sculith_data::{
    game_event::GameEvent,
    tag::{self, Taggable},
};
use sculith_nbt::compound::NbtCompound;
use sculith_util::math::{position::BlockPos, vector3::Vector3};

use super::{
    BlockEntity,
    vibration::{IncomingVibration, live_receiver},
};
use crate::{
    block::blocks::redstone::sculk_sensor::SculkSensorBlock,
    entity::EntityBase,
    world::{
        World,
        game_event::{GameEventContext, GameEventListener, vibration_source_allowed},
    },
};
pub type SculkSensorBlockEntity = SensorBlockEntity<false>;

pub struct SensorBlockEntity<const CALIBRATED: bool> {
    pub position: BlockPos,
    pub last_vibration_frequency: Mutex<i32>,
    vibration: IncomingVibration,
}

pub(crate) fn sensor_listener(entity: &dyn BlockEntity) -> Option<&dyn GameEventListener> {
    let entity = entity.as_any();
    if let Some(sensor) = entity.downcast_ref::<SensorBlockEntity<false>>() {
        return Some(sensor);
    }
    entity
        .downcast_ref::<SensorBlockEntity<true>>()
        .map(|sensor| sensor as &dyn GameEventListener)
}

// Direct contact bypasses the ordinary sneak filter but still identifies the rider.
pub(crate) fn contact(world: &World, entity: &dyn BlockEntity, source: &dyn EntityBase) {
    let listener = entity.as_any();
    let signal = if let Some(sensor) = listener.downcast_ref::<SensorBlockEntity<false>>() {
        &sensor.vibration
    } else if let Some(sensor) = listener.downcast_ref::<SensorBlockEntity<true>>() {
        &sensor.vibration
    } else {
        return;
    };
    let pos = entity.get_position();
    if SculkSensorBlock::can_receive(world, &pos, GameEvent::Step.vibration_frequency()) {
        signal.offer(
            world,
            GameEvent::Step,
            source.get_entity().pos.load(),
            pos,
            Some(source),
        );
    }
}

impl<const CALIBRATED: bool> SensorBlockEntity<CALIBRATED> {
    pub const ID: &'static str = if CALIBRATED {
        "minecraft:calibrated_sculk_sensor"
    } else {
        "minecraft:sculk_sensor"
    };

    const RADIUS: i32 = if CALIBRATED { 16 } else { 8 };

    #[must_use]
    pub const fn new(position: BlockPos) -> Self {
        Self {
            position,
            last_vibration_frequency: Mutex::new(0),
            vibration: IncomingVibration::new(),
        }
    }
}

impl<const CALIBRATED: bool> GameEventListener for SensorBlockEntity<CALIBRATED> {
    fn listener_position(&self) -> Vector3<f64> {
        self.position.to_centered_f64()
    }

    fn listener_radius(&self) -> i32 {
        Self::RADIUS
    }

    fn handle_game_event(
        &self,
        world: &World,
        event: GameEvent,
        context: &GameEventContext<'_>,
        origin: Vector3<f64>,
    ) -> bool {
        if !tag::GameEvent::MINECRAFT_VIBRATIONS
            .0
            .contains(&event.name())
            || !vibration_source_allowed(event, context)
            || (matches!(event, GameEvent::BlockPlace | GameEvent::BlockDestroy)
                && BlockPos::floored_v(origin) == self.position)
            || !SculkSensorBlock::can_receive(world, &self.position, event.vibration_frequency())
        {
            return false;
        }
        if matches!(event, GameEvent::Step | GameEvent::HitGround)
            && let Some(source) = context.source_entity
            && world
                .get_block(&source.get_entity().get_on_pos())
                .has_tag(&tag::Block::MINECRAFT_DAMPENS_VIBRATIONS)
        {
            return false;
        }
        self.vibration
            .offer(world, event, origin, self.position, context.source_entity)
    }
}

impl<const CALIBRATED: bool> BlockEntity for SensorBlockEntity<CALIBRATED> {
    fn resource_location(&self) -> &'static str {
        Self::ID
    }

    fn get_position(&self) -> BlockPos {
        self.position
    }

    fn from_nbt(nbt: &NbtCompound, position: BlockPos) -> Self {
        let frequency = nbt.get_int("last_vibration_frequency").unwrap_or(0);
        Self {
            position,
            last_vibration_frequency: Mutex::new(frequency.clamp(0, 15)),
            vibration: IncomingVibration::read_nbt(
                nbt,
                position,
                Self::RADIUS,
                tag::GameEvent::MINECRAFT_VIBRATIONS.0,
            ),
        }
    }

    fn write_nbt(&self, nbt: &mut NbtCompound) {
        let frequency = *self
            .last_vibration_frequency
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        nbt.put_int("last_vibration_frequency", frequency);
        self.vibration.write_nbt(nbt);
    }

    fn chunk_data_nbt(&self) -> Option<NbtCompound> {
        let mut nbt = NbtCompound::new();
        self.write_nbt(&mut nbt);
        Some(nbt)
    }

    fn tick(&self, world: &Arc<World>) {
        let Some(before) = self.vibration.tick(world, self.position) else {
            return;
        };
        let Some(entity) = live_receiver(world, self) else {
            return;
        };
        let source = BlockPos::floored_v(before.origin);
        let distance = (self.position.squared_distance(&source) as f32).sqrt();
        let attenuation = (15.0 * distance / self.listener_radius() as f32).floor() as u8;
        let power = 15u8.saturating_sub(attenuation).max(1);
        let frequency = before.event.vibration_frequency();
        *self
            .last_vibration_frequency
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = i32::from(frequency);
        world.update_block_entity(&entity);
        SculkSensorBlock::trigger(
            world,
            &self.position,
            power,
            frequency,
            before.source(world).as_deref(),
        );
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}
