use sculith_data::packet::serverbound::play::SET_CREATIVE_MODE_SLOT;
use sculith_macros::java_packet;
use sculith_util::version::JavaMinecraftVersion;

use crate::{
    ServerPacket,
    codec::item_stack_seralizer::ItemStackSerializer,
    ser::{NetworkReadExt, ReadingError},
};

#[java_packet(SET_CREATIVE_MODE_SLOT)]
pub struct SSetCreativeSlot {
    pub slot: i16,
    pub clicked_item: ItemStackSerializer<'static>,
}

/// An empty stack explicitly clears a slot. An unsupported registered or
/// inline song must instead leave that slot unchanged.
pub enum CreativeSlotEdit {
    Apply(SSetCreativeSlot),
    UnsupportedSong(i16),
}

impl SSetCreativeSlot {
    pub fn read_for_login(
        read: &mut &[u8],
        version: JavaMinecraftVersion,
        song_count: u32,
    ) -> Result<CreativeSlotEdit, ReadingError> {
        if version < JavaMinecraftVersion::V_1_21_5 {
            return Self::read(read, &version).map(CreativeSlotEdit::Apply);
        }
        let slot = read.get_i16_be()?;
        let stack = ItemStackSerializer::read_prefixed_with_songs(read, version, song_count)?;
        if !read.is_empty() {
            return Err(ReadingError::Message("Trailing creative slot data".into()));
        }
        Ok(
            stack.map_or(CreativeSlotEdit::UnsupportedSong(slot), |item| {
                CreativeSlotEdit::Apply(Self::new(slot, item))
            }),
        )
    }

    #[must_use]
    pub const fn new(slot: i16, clicked_item: ItemStackSerializer<'static>) -> Self {
        Self { slot, clicked_item }
    }
}

impl<'a> ServerPacket<'a> for SSetCreativeSlot {
    fn read(mut read: &mut &'a [u8], version: &JavaMinecraftVersion) -> Result<Self, ReadingError> {
        let slot = if *version >= JavaMinecraftVersion::V_1_20_5 {
            read.get_u16_be()? as i16
        } else {
            read.get_i16_be()?
        };
        let clicked_item = ItemStackSerializer::read_untrusted_with_version(&mut read, version)?;
        Ok(Self { slot, clicked_item })
    }
}

impl crate::ClientPacket for SSetCreativeSlot {
    fn write_packet_data(
        &self,
        mut write: impl std::io::Write,
        version: &JavaMinecraftVersion,
    ) -> Result<(), crate::ser::WritingError> {
        use crate::ser::NetworkWriteExt;
        write.write_i16_be(self.slot)?;
        if *version >= JavaMinecraftVersion::V_1_21_5 {
            self.clicked_item
                .write_length_prefixed_with_version(&mut write, version)?;
        } else {
            self.clicked_item.write_with_version(&mut write, version)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ClientPacket;
    use JavaMinecraftVersion::{V_26_3, V_26_4, V_26_4_1};
    use sculith_data::{
        data_component::DataComponent,
        data_component_impl::JukeboxPlayableImpl,
        registry::{Registry, RegistryEntryData},
    };

    #[test]
    fn creative_songs_use_the_login_registry_and_never_clear_an_unsupported_slot()
    -> Result<(), Box<dyn std::error::Error>> {
        for version in [V_26_3, V_26_4, V_26_4_1] {
            let mut registries = Registry::get_synced(version);
            let key = "minecraft:jukebox_song";
            let songs = registries
                .iter_mut()
                .find(|r| r.registry_id == key)
                .ok_or("songs")?;
            songs.registry_entries.push(RegistryEntryData {
                entry_id: "example:first".into(),
                data: None,
            });
            sculith_data::java_network::prepare(&mut registries, version, true);
            let songs = &registries
                .iter()
                .find(|r| r.registry_id == key)
                .ok_or("songs")?
                .registry_entries;
            let count = u32::try_from(songs.len())?;
            let holder = u8::try_from(count)?;
            assert_eq!(
                songs.last().ok_or("missing pack song")?.entry_id,
                "example:first"
            );

            // Hotbar slot 36, one stone and one length-prefixed playable patch.
            let id = DataComponent::JukeboxPlayable.java_id(version);
            let wire = [0, 36, 1, 1, 1, 0, id, 1, holder];
            let read = |mut bytes: &[u8], size| {
                SSetCreativeSlot::read_for_login(&mut bytes, version, size)
            };
            assert!(matches!(
                read(&wire, count)?,
                CreativeSlotEdit::UnsupportedSong(36)
            ));
            assert!(read(&wire, count - 1).is_err());
            let mut truncated = wire;
            truncated[4] = 2;
            assert!(read(&truncated, count).is_err());

            let mut vanilla = wire;
            vanilla[8] -= 1;
            let CreativeSlotEdit::Apply(packet) = read(&vanilla, count)? else {
                return Err("expected vanilla song".into());
            };
            let component = packet
                .clicked_item
                .0
                .get_data_component::<JukeboxPlayableImpl>()
                .ok_or("song")?;
            assert_eq!(component.song, songs[songs.len() - 2].entry_id);
            let mut encoded = Vec::new();
            packet.write_packet_data(&mut encoded, &version)?;
            assert_eq!(encoded, vanilla);
            let CreativeSlotEdit::Apply(clear) = read(&[0, 36, 0], count)? else {
                return Err("expected explicit clear".into());
            };
            assert!(clear.clicked_item.0.is_empty());
        }
        Ok(())
    }

    #[test]
    fn inline_song_requires_a_complete_component() -> Result<(), ReadingError> {
        let id = DataComponent::JukeboxPlayable.java_id(V_26_4_1);
        // Inline song, registered sound, string description, length and comparator.
        let mut wire = [
            0, 36, 1, 1, 1, 0, id, 11, 0, 1, 8, 0, 1, b'x', 63, 128, 0, 0, 7,
        ];
        let read = |mut bytes: &[u8]| SSetCreativeSlot::read_for_login(&mut bytes, V_26_4_1, 23);
        assert!(matches!(
            read(&wire)?,
            CreativeSlotEdit::UnsupportedSong(36)
        ));
        assert!(read(&wire[..18]).is_err());
        wire[8] = 1;
        assert!(read(&wire).is_err());
        Ok(())
    }
}
