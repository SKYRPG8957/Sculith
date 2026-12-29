//! One pending signal per listener. A vibration advances at most once per world tick,
//! even when a sensor and its receivers are visited in a different order.

use super::BlockEntity;
use crate::{
    entity::EntityBase,
    world::{World, game_event::vibration_occluded},
};
use sculith_data::{
    game_event::{GameEvent, PositionSourceType},
    particle::Particle,
};
use sculith_nbt::{compound::NbtCompound, tag::NbtTag};
use sculith_protocol::{
    bedrock::client::CLevelEventGeneric, codec::var_int::VarInt, java::client::play::CParticle,
    ser::WritingError,
};
use sculith_util::math::{position::BlockPos, vector2::Vector2, vector3::Vector3};
use std::sync::{Arc, Mutex, PoisonError};
use uuid::Uuid;

#[derive(Clone, Copy)]
pub(super) struct Vibration {
    pub(super) event: GameEvent,
    pub(super) origin: Vector3<f64>,
    source: Option<Uuid>,
    projectile_owner: Option<Uuid>,
    distance: f32,
    posted: i64,
    delay: u8,
    started: bool,
}

impl Vibration {
    fn read_nbt(nbt: &NbtCompound, pos: BlockPos, radius: i32, events: &[&str]) -> Option<Self> {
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
            || !events.contains(&event.name())
        {
            return None;
        }
        let started = travelling.is_some();
        Some(Self {
            event,
            origin,
            distance,
            source: info.get_uuid("source"),
            projectile_owner: info.get_uuid("projectile_owner"),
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
        if let Some(id) = self.source {
            info.put_uuid("source", id);
        }
        if let Some(id) = self.projectile_owner {
            info.put_uuid("projectile_owner", id);
        }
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

    pub(super) fn source(self, world: &World) -> Option<Arc<dyn EntityBase>> {
        // Resolve only in the receiving world. Pending vibrations must not retain a player
        // across a disconnect or carry a stale entity ID across a save.
        let id = self.source?;
        world
            .get_player_by_uuid(id)
            .map(|player| player as Arc<dyn EntityBase>)
            .or_else(|| world.get_entity_by_uuid(id))
            // Thrown items can vanish on impact, before the listener receives the signal.
            .or_else(|| {
                world
                    .get_player_by_uuid(self.projectile_owner?)
                    .map(|owner| owner as Arc<dyn EntityBase>)
            })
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

pub(super) struct IncomingVibration(Mutex<Option<Vibration>>);

impl IncomingVibration {
    pub(super) const fn new() -> Self {
        Self(Mutex::new(None))
    }

    pub(super) fn read_nbt(
        nbt: &NbtCompound,
        position: BlockPos,
        radius: i32,
        events: &[&str],
    ) -> Self {
        Self(Mutex::new(Vibration::read_nbt(
            nbt, position, radius, events,
        )))
    }

    pub(super) fn write_nbt(&self, nbt: &mut NbtCompound) {
        let signal = *self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(signal) = signal {
            signal.write_nbt(nbt);
        }
    }

    pub(super) fn offer(
        &self,
        world: &World,
        event: GameEvent,
        origin: Vector3<f64>,
        destination: BlockPos,
        source: Option<&dyn EntityBase>,
    ) -> bool {
        let destination = destination.to_centered_f64();
        if vibration_occluded(world, origin, destination) {
            return false;
        }
        let distance = (origin - destination).length() as f32;
        let posted = world.get_world_age();
        let projectile_owner = source.and_then(|entity| entity.get_projectile_owner()?.uuid());
        let source = source.map(|entity| entity.get_entity().entity_uuid);
        let mut pending = self.0.lock().unwrap_or_else(PoisonError::into_inner);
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
            source,
            projectile_owner,
            delay: distance.floor() as u8,
            started: false,
        });
        true
    }

    pub(super) fn tick(&self, world: &World, pos: BlockPos) -> Option<Vibration> {
        let mut pending = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let signal = pending.as_mut()?;
        let now = world.get_world_age();
        if signal.posted == now {
            return None;
        }
        let before = *signal;
        signal.posted = now;
        signal.started = true;
        signal.delay = signal.delay.saturating_sub(1);
        let arrived = signal.delay == 0;
        drop(pending);

        if !before.started {
            before.send_particle(world, pos);
        }
        if !arrived || !ready(world, pos) {
            return None;
        }
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take_if(|signal| signal.started && signal.posted == now && signal.delay == 0)
    }
}

// Keep a signal at delay zero while the edge of the simulation crosses the receiver.
// A Sculith force ticket also supports an isolated column (notably Bedrock ticking areas).
fn ready(world: &World, pos: BlockPos) -> bool {
    let center = pos.chunk_position();
    let active = world
        .active_chunks
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    let complete = (-1..=1).all(|x| {
        (-1..=1).all(|z| {
            let at = Vector2::new(center.x + x, center.y + z);
            active.contains(&at) && world.level.is_chunk_loaded(&at)
        })
    });
    complete || (world.level.is_chunk_loaded(&center) && world.is_chunk_force_loaded(center))
}

/// A block can disappear during flight, or be replaced by another of the same kind.
pub(super) fn live_receiver<T: BlockEntity + 'static>(
    world: &World,
    receiver: &T,
) -> Option<Arc<dyn BlockEntity>> {
    world
        .get_block_entity(&receiver.get_position())
        .filter(|entry| {
            entry
                .as_any()
                .downcast_ref::<T>()
                .is_some_and(|live| std::ptr::eq(live, receiver))
        })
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
