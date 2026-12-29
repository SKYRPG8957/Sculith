use std::io::Write;

use crate::{
    ClientPacket,
    ser::{NetworkWriteExt, WritingError},
};
use sculith_data::{
    jukebox_song::JukeboxSong, packet::clientbound::play::LEVEL_EVENT, world::WorldEvent,
};
use sculith_util::math::position::BlockPos;
use sculith_util::version::JavaMinecraftVersion;

use sculith_macros::java_packet;

/// Sent by the server to trigger a specific sound or particle effect at a world location.
///
/// This is used for a wide variety of effects, from breaking blocks and firework
/// explosions to splashing water or record playing.
#[java_packet(LEVEL_EVENT)]
pub struct CWorldEvent {
    /// The ID of the event to trigger (e.g., 1000 for a bow shoot, 2001 for block break).
    /// Refer to the latest protocol registry for the full list of sound/particle IDs.
    pub event: i32,
    /// The world coordinates where the effect should originate.
    pub location: BlockPos,
    /// Additional metadata associated with the event.
    ///
    /// For example, if breaking a block, this contains the block ID.
    /// For firework particles, it may contain the color or type.
    pub data: i32,
    /// If true, the sound will be played at a constant volume regardless of the
    /// player's distance from the `location`.
    pub disable_relative_volume: bool,
}

impl CWorldEvent {
    #[must_use]
    pub const fn new(
        event: i32,
        location: BlockPos,
        data: i32,
        disable_relative_volume: bool,
    ) -> Self {
        Self {
            event,
            location,
            data,
            disable_relative_volume,
        }
    }
}

impl ClientPacket for CWorldEvent {
    fn write_packet_data(
        &self,
        write: impl Write,
        version: &JavaMinecraftVersion,
    ) -> Result<(), WritingError> {
        let mut write = write;
        write.write_i32_be(self.event)?;
        write.write_block_pos(&self.location, version)?;
        let data = if self.event == WorldEvent::SoundPlayJukeboxSong as i32 {
            u32::try_from(self.data)
                .ok()
                .and_then(JukeboxSong::from_id)
                .map_or(self.data, |song| song.java_id(*version) as i32)
        } else {
            self.data
        };
        write.write_i32_be(data)?;
        write.write_bool(self.disable_relative_volume)?;

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jukebox_level_events_use_zero_based_ids_only_for_playback() -> Result<(), WritingError> {
        use JavaMinecraftVersion::{V_26_3, V_26_4, V_26_4_1};
        let play = WorldEvent::SoundPlayJukeboxSong;
        let stop = WorldEvent::SoundStopJukeboxSong;
        for (version, event, id, expected) in [
            (V_26_3, play, 22, 5i32),
            (V_26_4, play, 22, 22),
            (V_26_4_1, play, 22, 22),
            (V_26_4_1, play, 10, 10),
            (V_26_3, stop, 22, 22),
        ] {
            let packet = CWorldEvent::new(event as i32, BlockPos::ZERO, id, false);
            let mut bytes = Vec::new();
            packet.write_packet_data(&mut bytes, &version)?;
            assert_eq!(bytes.len(), 17);
            assert_eq!(&bytes[12..16], &expected.to_be_bytes());
        }
        Ok(())
    }
}
