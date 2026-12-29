//! Keep a single internal packet layout for broadcasts and packet observers.
//! Only the final recipient knows which optional fields to put on the wire.
use super::BedrockClient;
use bytes::Bytes;
use sculith_data::bedrock_packet::{
    ADD_ACTOR, NETWORK_SETTINGS, PLAY_SOUND, TEXT, TRANSFER, UPDATE_BLOCK,
};
use sculith_protocol::{
    codec::{var_long::VarLong, var_uint::VarUInt, var_ulong::VarULong},
    serial::{PacketRead, PacketWrite},
};
use sculith_world::{BEDROCK_26_63_PROTOCOL, BEDROCK_26_70_PROTOCOL, CURRENT_BEDROCK_MC_VERSION};
use std::sync::atomic::Ordering;

impl BedrockClient {
    pub(crate) fn uses_26_70_layout(&self) -> bool {
        self.protocol_version.load(Ordering::Relaxed) == BEDROCK_26_70_PROTOCOL
    }

    pub(crate) async fn send_vanilla_biome_registry(&self) {
        use sculith_protocol::bedrock::client::{CBiomeDefinitionList, CBiomeDefinitionList26_70};
        use std::sync::OnceLock;

        // The definition list is shared, but a client's compressed frame
        // and callbacks are still produced on its own connection.
        static REGISTRIES: [OnceLock<std::io::Result<Bytes>>; 2] = [const { OnceLock::new() }; 2];
        let legacy = !self.uses_26_70_layout();
        match REGISTRIES[usize::from(legacy)].get_or_init(|| {
            if legacy {
                self.serialize_packet(&CBiomeDefinitionList)
            } else {
                self.serialize_packet(&CBiomeDefinitionList26_70)
            }
        }) {
            Ok(data) => self.send_game_packet(data.clone()).await,
            Err(err) => tracing::error!(%err,"Failed to serialize Bedrock biome registry"),
        }
    }

    pub(crate) async fn send_vanilla_item_registry(&self) {
        use sculith_protocol::bedrock::client::item_registry::CItemRegistry;
        use std::sync::OnceLock;

        // Share immutable wire bytes, never per-client compression, encryption
        // or packet observer results. Each protocol has its own item layouts.
        static REGISTRIES: [OnceLock<std::io::Result<Bytes>>; 2] = [const { OnceLock::new() }; 2];
        let legacy = !self.uses_26_70_layout();
        match REGISTRIES[usize::from(legacy)]
            .get_or_init(|| self.serialize_packet(&CItemRegistry::vanilla(legacy)))
        {
            Ok(data) => self.send_game_packet(data.clone()).await,
            Err(err) => tracing::error!(%err, "Failed to serialize Bedrock item registry"),
        }
    }

    pub(crate) fn base_game_version(&self) -> &'static str {
        match self.protocol_version.load(Ordering::Relaxed) {
            BEDROCK_26_63_PROTOCOL => "1.26.63",
            _ => CURRENT_BEDROCK_MC_VERSION,
        }
    }

    pub(super) fn encode_native_frame(&self, packet: Bytes) -> Bytes {
        if self.uses_26_70_layout() {
            return encode_26_70(packet);
        }
        legacy_frame(&packet).unwrap_or(packet)
    }
}

// A broadcast may be shared by both generations. Rewrite only the field
// the older peer cannot represent. Preserve actor IDs, metadata and layers.
fn legacy_frame(packet: &[u8]) -> Option<Bytes> {
    let mut body = packet;
    match i32::try_from(VarUInt::read(&mut body).ok()?.0).ok()? {
        ADD_ACTOR => {
            VarLong::read(&mut body).ok()?;
            VarULong::read(&mut body).ok()?;
            let offset = packet.len() - body.len();
            let len = VarUInt::read(&mut body).ok()?.0 as usize;
            let (identifier, tail) = body.split_at_checked(len)?;
            let fallback = match identifier {
                b"minecraft:frostbite" => "minecraft:zombie",
                b"minecraft:ice_ball" => "minecraft:snowball",
                _ => return None,
            };
            let mut result = Vec::with_capacity(packet.len());
            result.extend_from_slice(&packet[..offset]);
            VarUInt(fallback.len() as u32).write(&mut result).ok()?;
            result.extend_from_slice(fallback.as_bytes());
            result.extend_from_slice(tail);
            return Some(result.into());
        }
        UPDATE_BLOCK => {}
        _ => return None,
    }
    for _ in 0..3 {
        VarUInt::read(&mut body).ok()?;
    }
    let offset = packet.len() - body.len();
    let hash = VarUInt::read(&mut body).ok()?.0;
    let translated = sculith_data::BlockState::legacy_bedrock_network_id(hash);
    if hash == translated {
        return None;
    }
    let mut result = Vec::with_capacity(packet.len() + 4);
    result.extend_from_slice(&packet[..offset]);
    VarUInt(translated).write(&mut result).ok()?;
    result.extend_from_slice(body);
    Some(result.into())
}

// Protocol 2259 adds Queue after the parameters, before XUID. Only text
// category 2 has this field. Skip the existing strings without allocating.
fn text_suffix_len(mut body: &[u8]) -> Option<usize> {
    if body.get(1) != Some(&2) {
        return None;
    }
    body = body.get(3..)?;
    let len = VarUInt::read(&mut body).ok()?.0 as usize;
    body = body.get(len..)?;
    let count = VarUInt::read(&mut body).ok()?.0;
    if count > 4 {
        return None;
    }
    for _ in 0..count {
        let len = VarUInt::read(&mut body).ok()?.0 as usize;
        body = body.get(len..)?;
    }
    Some(body.len())
}

fn encode_26_70(packet: Bytes) -> Bytes {
    let mut body = &packet[..];
    let Ok(VarUInt(id)) = VarUInt::read(&mut body) else {
        return packet;
    };
    let (tail, fields) = match i32::try_from(id) {
        // Default SCTP recovery profile, no transfer UI, no sound delay or attachment.
        Ok(NETWORK_SETTINGS) if body.len() == 10 => (0, 1),
        Ok(TRANSFER) => (0, 1),
        Ok(PLAY_SOUND) => (0, 2),
        Ok(TEXT) => {
            let Some(tail) = text_suffix_len(body) else {
                return packet;
            };
            (tail, 1)
        }
        _ => return packet,
    };
    let (prefix, suffix) = packet.split_at(packet.len() - tail);
    let mut frame = Vec::with_capacity(packet.len() + fields);
    frame.extend_from_slice(prefix);
    frame.resize(prefix.len() + fields, 0);
    frame.extend_from_slice(suffix);
    frame.into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::net::bedrock::frame_raw_packet;

    fn frame(id: i32, payload: &[u8]) -> std::io::Result<Bytes> {
        frame_raw_packet(id, payload).ok_or_else(|| std::io::Error::other("invalid packet id"))
    }

    #[test]
    fn legacy_actor_names_are_per_viewer_and_leave_the_rest_of_the_spawn_intact()
    -> std::io::Result<()> {
        let spawn = |name: &str| -> std::io::Result<Bytes> {
            let mut payload = Vec::new();
            VarLong(-18_000).write(&mut payload)?;
            VarULong(987_654).write(&mut payload)?;
            VarUInt(name.len() as u32).write(&mut payload)?;
            payload.extend_from_slice(name.as_bytes());
            payload.extend_from_slice(&[0xff, 0, 1, 13]);
            frame(ADD_ACTOR, &payload)
        };
        for (name, fallback) in [
            ("minecraft:frostbite", "minecraft:zombie"),
            ("minecraft:ice_ball", "minecraft:snowball"),
        ] {
            let current = spawn(name)?;
            let older = spawn(fallback)?;
            assert_eq!(legacy_frame(&current).as_ref(), Some(&older));
            assert_eq!(encode_26_70(current.clone()), spawn(name)?);
            assert!(legacy_frame(&older).is_none());
            for len in 0..current.len() - 4 {
                assert!(legacy_frame(&current[..len]).is_none());
            }
        }
        Ok(())
    }

    #[test]
    fn legacy_updates_match_the_chunk_palette_and_preserve_position_and_layer()
    -> std::io::Result<()> {
        use sculith_data::{Block, BlockState};

        let update = |hash| -> std::io::Result<Bytes> {
            let mut payload = vec![0x81, 1, 3, 4];
            VarUInt(hash).write(&mut payload)?;
            payload.extend([3, 1]);
            frame(UPDATE_BLOCK, &payload)
        };
        let current = update(BlockState::to_be_network_id(
            Block::BRITTLE_ICE.default_state.id,
        ))?;
        // The block fallback preserves age. Only the inventory uses the plain ice item.
        let older = update(BlockState::to_be_network_id(
            Block::FROSTED_ICE.default_state.id,
        ))?;
        assert_eq!(legacy_frame(&current).as_ref(), Some(&older));
        assert_eq!(encode_26_70(current.clone()), current);
        assert!(legacy_frame(&older).is_none());
        assert!(legacy_frame(&current[..4]).is_none());
        Ok(())
    }

    #[test]
    fn bedrock_26_70_network_settings_adds_default_recovery_profile() -> std::io::Result<()> {
        let settings = frame(NETWORK_SETTINGS, &[0; 10])?;
        assert_eq!(encode_26_70(settings), frame(NETWORK_SETTINGS, &[0; 11])?);
        Ok(())
    }

    #[test]
    fn bedrock_26_70_text_queue_precedes_identity_fields() -> std::io::Result<()> {
        let text = frame(TEXT, b"\x01\x02\x02\x01k\x01\x01v\x01x\x00\x00")?;
        assert_eq!(
            encode_26_70(text),
            frame(TEXT, b"\x01\x02\x02\x01k\x01\x01v\x00\x01x\x00\x00")?
        );
        let chat = frame(TEXT, b"\x00\x01\x01\x01a\x01b\x00\x00\x00")?;
        assert_eq!(encode_26_70(chat.clone()).as_ptr(), chat.as_ptr());
        Ok(())
    }

    #[test]
    fn bedrock_26_70_optional_fields_do_not_mutate_shared_frames() -> std::io::Result<()> {
        for (id, extra) in [(TRANSFER, 1), (PLAY_SOUND, 2)] {
            let shared = frame(id, b"payload")?;
            let new = encode_26_70(shared.clone());
            assert_eq!(&new[..shared.len()], &shared[..]);
            assert_eq!(&new[shared.len()..], &[0; 2][..extra]);
        }
        Ok(())
    }
}
