//! Keep a single internal packet layout for broadcasts and packet observers.
//! Only the final recipient knows which optional fields to put on the wire.
use super::BedrockClient;
use bytes::Bytes;
use sculith_data::bedrock_packet::{NETWORK_SETTINGS, PLAY_SOUND, TEXT, TRANSFER};
use sculith_protocol::{codec::var_uint::VarUInt, serial::PacketRead};
use sculith_world::{BEDROCK_26_63_PROTOCOL, BEDROCK_26_70_PROTOCOL, CURRENT_BEDROCK_MC_VERSION};
use std::sync::atomic::Ordering;

impl BedrockClient {
    pub(super) fn uses_26_70_layout(&self) -> bool {
        self.protocol_version.load(Ordering::Relaxed) == BEDROCK_26_70_PROTOCOL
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
        packet
    }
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
