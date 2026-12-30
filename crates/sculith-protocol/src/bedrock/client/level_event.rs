use std::io;

use sculith_macros::packet;
use sculith_nbt::{COMPOUND_ID, Nbt, NbtCompound};
use sculith_util::math::vector3::Vector3;

use crate::{codec::var_int::VarInt, serial::PacketWrite};

/// Broadcasts visual or auditory level-wide events, such as particles or block breaking.
#[derive(PacketWrite)]
#[packet(sculith_data::bedrock_packet::LEVEL_EVENT)]
pub struct CLevelEvent {
    /// Identifier corresponding to the specific level event action.
    pub event_id: VarInt,
    /// World coordinates where the event originates or particle effect is centered.
    pub position: Vector3<f32>,
    /// Type-specific auxiliary parameter associated with the event (e.g. block runtime ID).
    pub data: VarInt,
}

/// Identifiers for common level-wide events and particle effects.
#[repr(i32)]
pub enum LevelEvent {
    // There are hundreds of these, adding only what we need for now
    /// A falling spike broke on impact. The data field is the landing block hash.
    SoundPointedDripstoneLand = 1064,
    /// Emits block break particles at the target position.
    ParticlesDestroyBlock = 2001,
    /// Emits splash potion particles tinted with the ARGB color in `data`.
    ParticlesPotionSplash = 2002,
    /// Break particles with a separate impact sound.
    ParticlesDestroyBlockNoSound = 2021,
    /// A vibration travelling toward a listener, sent in a generic level event.
    ParticlesVibrationSignal = 2027,
    /// Initiates a block cracking animation.
    BlockStartBreak = 3600,
    /// Cancels or completes a block cracking animation.
    BlockStopBreak = 3601,
    /// Advances the crack stage of a block cracking animation.
    BlockUpdateBreak = 3602,
}

/// Generic level events in protocols 2225 and 2259 carry a headless network NBT compound.
#[packet(sculith_data::bedrock_packet::LEVEL_EVENT_GENERIC)]
pub struct CLevelEventGeneric {
    pub event_id: VarInt,
    pub data: NbtCompound,
}

impl PacketWrite for CLevelEventGeneric {
    fn write<W: io::Write>(&self, writer: &mut W) -> io::Result<()> {
        self.event_id.write(writer)?;
        // Keep the terminating TAG_End, omitting only the root type and empty name.
        let encoded = Nbt::from(self.data.clone())
            .write_bedrock_ordered()
            .map_err(io::Error::other)?;
        let fields = encoded
            .strip_prefix(&[COMPOUND_ID, 0])
            .ok_or_else(|| io::Error::other("invalid level event NBT header"))?;
        writer.write_all(fields)
    }
}

impl CLevelEventGeneric {
    #[must_use]
    pub fn vibration(origin: Vector3<f32>, target: Vector3<f32>, distance: f32) -> Self {
        fn location(pos: Vector3<f32>) -> NbtCompound {
            let mut data = NbtCompound::new();
            data.put_string("type", "vec3".into());
            data.put_float("x", pos.x);
            data.put_float("y", pos.y);
            data.put_float("z", pos.z);
            data
        }

        let mut data = NbtCompound::new();
        data.put_compound("origin", location(origin));
        data.put_compound("target", location(target));
        data.put_float("speed", 20.0);
        data.put_float("timeToLive", distance / 20.0);
        Self {
            event_id: VarInt(LevelEvent::ParticlesVibrationSignal as i32),
            data,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sculith_nbt::deserializer::NbtReadHelperBedrock;

    #[test]
    fn vibration_event_has_headless_nbt() -> Result<(), Box<dyn std::error::Error>> {
        assert_eq!(<CLevelEventGeneric as crate::Packet>::PACKET_ID, 124);
        let packet = CLevelEventGeneric::vibration(
            Vector3::new(2.5, 64.5, 6.5),
            Vector3::new(6.5, 64.5, 6.5),
            4.0,
        );
        let mut bytes = Vec::new();
        packet.write(&mut bytes)?;
        assert!(bytes.starts_with(b"\xd6\x1f\x0a\x06origin"));
        let mut reader = NbtReadHelperBedrock::new(io::Cursor::new(&bytes[2..]));
        let data = NbtCompound::deserialize_content(&mut reader)?;
        assert_eq!(data, packet.data);
        assert_eq!(data.get_float("timeToLive"), Some(0.2));
        Ok(())
    }
}
