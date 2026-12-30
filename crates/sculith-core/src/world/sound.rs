use super::World;
use crate::entity::player::Player;
use sculith_data::sound::{Sound, SoundCategory};
use sculith_protocol::{
    ClientPacket, IdOr, MultiVersionJavaPacket, SoundEvent, java::client::play::CSoundEffect,
    ser::WritingError,
};
use sculith_util::{math::vector3::Vector3, version::JavaMinecraftVersion};

#[derive(Clone, Copy)]
pub struct SoundVariant<T> {
    event: T,
    category: SoundCategory,
    pitch: f32,
}

impl<T> SoundVariant<T> {
    pub(crate) const fn new(event: T, category: SoundCategory, pitch: f32) -> Self {
        Self {
            event,
            category,
            pitch,
        }
    }
}

// Resolve the name only when a nearby Java client needs the 26.4 packet.
// Both layouts share the same position, volume, seed and audience.
struct VersionedSound {
    current: SoundVariant<&'static str>,
    previous: Option<SoundVariant<Sound>>,
    position: Vector3<f64>,
    volume: f32,
    seed: i64,
}

impl MultiVersionJavaPacket for VersionedSound {
    fn to_id(version: JavaMinecraftVersion) -> i32 {
        CSoundEffect::to_id(version)
    }
}

impl ClientPacket for VersionedSound {
    fn write_packet_data(
        &self,
        write: impl std::io::Write,
        version: &JavaMinecraftVersion,
    ) -> Result<(), WritingError> {
        let (event, category, pitch) = if version.uses_26_4_layout() {
            let current = self.current;
            let event = SoundEvent {
                sound_name: current.event.into(),
                range: None,
            };
            (IdOr::Value(event), current.category, current.pitch)
        } else {
            let old = self
                .previous
                .ok_or(WritingError::UnsupportedVersion(*version))?;
            (IdOr::Id(old.event as u16), old.category, old.pitch)
        };
        CSoundEffect::new(
            event,
            category,
            &self.position,
            self.volume,
            pitch,
            self.seed,
        )
        .write_packet_data(write, version)
    }
}

impl World {
    pub(crate) fn play_bedrock_zombie_conversion(
        &self,
        event: sculith_data::world::WorldEvent,
        source: &crate::entity::Entity,
        is_baby: bool,
    ) {
        use sculith_data::world::WorldEvent;
        use sculith_protocol::{
            bedrock::client::level_sound_event::CLevelSoundEvent, codec::var_int::VarInt,
        };

        let (sound, requires_winter) = match event {
            WorldEvent::SoundZombieToFrostbite => ("convert_to_frostbite", true),
            WorldEvent::SoundFrostbiteToZombie | WorldEvent::SoundDrownedToZombie => {
                ("convert_to_zombie", true)
            }
            WorldEvent::SoundZombieToDrowned => ("convert_to_drowned", false),
            WorldEvent::SoundHuskToZombie => ("mob.husk.convert_to_zombie", false),
            _ => return,
        };
        let players = self.players.load();
        let mut listeners = self
            .sound_audience(&players, source.chunk_pos.load(), 1)
            .filter_map(|player| player.client.bedrock())
            .filter(|client| !requires_winter || client.uses_26_70_layout())
            .peekable();
        if listeners.peek().is_none() {
            return;
        }
        // BDS 1.26.71.1 uses the source actor's Bedrock bounds even after RemoveActor.
        let mut position = source.pos.load().to_f32_lossy();
        let height = if is_baby { 0.98 } else { 1.9 };
        position.y = position.y.midpoint(position.y + height);
        let packet = CLevelSoundEvent {
            sound_event: sound.to_owned(),
            position,
            data: VarInt(-1),
            actor_identifier: format!("minecraft:{}", source.entity_type.resource_name),
            is_baby,
            is_global: false,
            actor_unique_id: i64::from(source.entity_id),
            fire_at_position: None,
        };
        Self::broadcast_bedrock_grouped_with_server(&packet, listeners, Some(&self.server));
    }

    pub(crate) fn play_versioned_sound(
        &self,
        position: &Vector3<f64>,
        volume: f32,
        current: SoundVariant<&'static str>,
        previous: Option<SoundVariant<Sound>>,
    ) {
        self.play_versioned_sound_except(position, volume, current, previous, None);
    }

    pub(crate) fn play_versioned_sound_except(
        &self,
        position: &Vector3<f64>,
        volume: f32,
        current: SoundVariant<&'static str>,
        previous: Option<SoundVariant<Sound>>,
        except: Option<&Player>,
    ) {
        let packet = VersionedSound {
            current,
            previous,
            position: *position,
            volume,
            seed: rand::random(),
        };
        self.broadcast_nearby_sound(&packet, position, volume, except);
    }
}
