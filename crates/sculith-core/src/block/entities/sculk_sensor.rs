use std::sync::{Arc, Mutex, PoisonError};

use sculith_data::{
    game_event::{GameEvent, PositionSourceType},
    particle::Particle,
    tag::{self, Taggable},
};
use sculith_nbt::{compound::NbtCompound, tag::NbtTag};
use sculith_protocol::{
    bedrock::client::CLevelEventGeneric, codec::var_int::VarInt, java::client::play::CParticle,
    ser::WritingError,
};
use sculith_util::math::{position::BlockPos, vector3::Vector3};

use super::BlockEntity;
use crate::{
    block::blocks::redstone::sculk_sensor::SculkSensorBlock,
    world::{
        World,
        game_event::{
            GameEventContext, GameEventListener, vibration_occluded, vibration_source_allowed,
        },
    },
};

pub type SculkSensorBlockEntity = SensorBlockEntity<false>;

pub struct SensorBlockEntity<const CALIBRATED: bool> {
    pub position: BlockPos,
    pub last_vibration_frequency: Mutex<i32>,
    vibration: Mutex<Option<Vibration>>,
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

#[derive(Clone, Copy)]
struct Vibration {
    event: GameEvent,
    origin: Vector3<f64>,
    distance: f32,
    posted: i64,
    delay: u8,
    started: bool,
}

impl Vibration {
    fn read_nbt(nbt: &NbtCompound, pos: BlockPos, radius: i32) -> Option<Self> {
        let data = nbt.get_compound("listener")?;
        let selector = data.get_compound("selector")?;
        let travelling = data.get_compound("event");
        let info = travelling.or_else(|| selector.get_compound("event"))?;
        let event = GameEvent::from_name(info.get_string("game_event")?)?;
        let [x, y, z] = info.get_list("pos")? else {
            return None;
        };
        let origin = Vector3::new(
            x.extract_double()?,
            y.extract_double()?,
            z.extract_double()?,
        );
        let distance = (origin - pos.to_centered_f64()).length() as f32;
        if !(0.0..=(radius + 1) as f32).contains(&distance)
            || pos.squared_distance(&BlockPos::floored_v(origin)) > radius * radius
            || !tag::GameEvent::MINECRAFT_VIBRATIONS
                .0
                .contains(&event.name())
        {
            return None;
        }
        let started = travelling.is_some();
        Some(Self {
            event,
            origin,
            distance,
            posted: selector.get_long("tick").unwrap_or(-1),
            delay: if started {
                data.get_int("event_delay").unwrap_or(0).clamp(0, radius) as u8
            } else {
                distance.floor() as u8
            },
            started,
        })
    }

    fn write_nbt(self, nbt: &mut NbtCompound) {
        let mut info = NbtCompound::new();
        info.put_string("game_event", format!("minecraft:{}", self.event.name()));
        info.put_float("distance", self.distance);
        info.put_list(
            "pos",
            vec![
                NbtTag::Double(self.origin.x),
                NbtTag::Double(self.origin.y),
                NbtTag::Double(self.origin.z),
            ],
        );
        let mut data = NbtCompound::new();
        let mut selector = NbtCompound::new();
        if self.started {
            data.put_compound("event", info);
            data.put_int("event_delay", i32::from(self.delay));
            selector.put_long("tick", -1);
        } else {
            selector.put_compound("event", info);
            selector.put_long("tick", self.posted);
        }
        data.put_compound("selector", selector);
        nbt.put_compound("listener", data);
    }

    fn send_particle(self, world: &World, pos: BlockPos) {
        world.broadcast_to_chunk_bedrock(
            pos.chunk_position(),
            &CLevelEventGeneric::vibration(
                self.origin.to_f32_lossy(),
                pos.to_centered_f64().to_f32_lossy(),
                self.distance,
            ),
        );
        let Ok(payload) = vibration_payload(pos, self.delay) else {
            return;
        };
        let packet = CParticle::new(
            false,
            false,
            self.origin,
            Vector3::default(),
            0.0,
            1,
            VarInt(i32::from(Particle::Vibration.to_id())),
            &payload,
        );
        for player in world.players.load().iter() {
            if player.position().squared_distance_to_vec(&self.origin) <= 32.0 * 32.0 {
                player.try_send_client_packet(&packet);
            }
        }
    }
}

fn vibration_payload(pos: BlockPos, delay: u8) -> Result<Vec<u8>, WritingError> {
    let mut payload = Vec::with_capacity(10);
    VarInt(PositionSourceType::Block.to_id()).encode(&mut payload)?;
    payload.extend_from_slice(&pos.as_long().to_be_bytes());
    VarInt(i32::from(delay)).encode(&mut payload)?;
    Ok(payload)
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
            vibration: Mutex::new(None),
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
        let destination = self.listener_position();
        if vibration_occluded(world, origin, destination) {
            return false;
        }
        let distance = (origin - destination).length() as f32;
        let posted = world.get_world_age();
        let mut pending = self
            .vibration
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        // Candidates compete only within the posting tick. A signal already travelling wins.
        if pending.is_some_and(|old| {
            old.started
                || old.posted != posted
                || old.distance < distance
                || (old.distance == distance
                    && old.event.vibration_frequency() >= event.vibration_frequency())
        }) {
            return false;
        }
        *pending = Some(Vibration {
            event,
            origin,
            distance,
            posted,
            delay: distance.floor() as u8,
            started: false,
        });
        true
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
            vibration: Mutex::new(Vibration::read_nbt(nbt, position, Self::RADIUS)),
        }
    }

    fn write_nbt(&self, nbt: &mut NbtCompound) {
        let frequency = *self
            .last_vibration_frequency
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        nbt.put_int("last_vibration_frequency", frequency);
        let signal = *self
            .vibration
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(signal) = signal {
            signal.write_nbt(nbt);
        }
    }

    fn chunk_data_nbt(&self) -> Option<NbtCompound> {
        let mut nbt = NbtCompound::new();
        self.write_nbt(&mut nbt);
        Some(nbt)
    }

    fn tick(&self, world: &Arc<World>) {
        let mut pending = self
            .vibration
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let Some(signal) = pending.as_mut() else {
            return;
        };
        let now = world.get_world_age();
        if signal.posted == now {
            return;
        }
        let before = *signal;
        signal.posted = now;
        signal.started = true;
        signal.delay = signal.delay.saturating_sub(1);
        let arrived = signal.delay == 0;
        if arrived {
            *pending = None;
        }
        drop(pending);

        if !before.started {
            before.send_particle(world, self.position);
        }
        if !arrived {
            return;
        }

        // A block can disappear between selecting a vibration and the block entity tick.
        let Some(entity) = world.get_block_entity(&self.position) else {
            return;
        };
        let Some(live) = entity.as_any().downcast_ref::<Self>() else {
            return;
        };
        if !std::ptr::eq(live, self) {
            return;
        }
        let source = BlockPos::floored_v(before.origin);
        let distance = (self.position.squared_distance(&source) as f32).sqrt();
        let attenuation = (15.0 * distance / self.listener_radius() as f32).floor() as u8;
        let power = 15u8.saturating_sub(attenuation).max(1);
        let frequency = i32::from(before.event.vibration_frequency());
        *self
            .last_vibration_frequency
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = frequency;
        world.update_block_entity(&entity);
        SculkSensorBlock::trigger(world, &self.position, power);
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn block_destination_uses_a_packed_position_and_travel_ticks() -> Result<(), WritingError> {
        assert_eq!(
            vibration_payload(BlockPos::new(0, 64, 0), 4)?,
            [0, 0, 0, 0, 0, 0, 0, 0, 64, 4]
        );
        Ok(())
    }
}
