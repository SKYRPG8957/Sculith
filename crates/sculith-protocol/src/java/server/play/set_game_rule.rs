use sculith_data::{game_rules::GameRule, packet::serverbound::play::SET_GAME_RULE};
use sculith_macros::java_packet;

use crate::{
    ServerPacket,
    codec::var_int::VarInt,
    ser::{NetworkReadExt, NetworkReadSliceExt, ReadingError, WritingError},
};
use sculith_util::version::JavaMinecraftVersion;

const MAX_ENTRIES: usize = 256;
const MAX_VALUE: usize = 64;

pub struct GameRuleEntry<'a> {
    pub game_rule_key: &'a str,
    pub value: &'a str,
}

#[java_packet(SET_GAME_RULE)]
pub struct SSetGameRule<'a> {
    pub entries: Vec<GameRuleEntry<'a>>,
}

impl<'a> ServerPacket<'a> for SSetGameRule<'a> {
    fn read(bytebuf: &mut &'a [u8], version: &JavaMinecraftVersion) -> Result<Self, ReadingError> {
        let count = bytebuf.get_var_int()?.0;
        if !(0..=MAX_ENTRIES as i32).contains(&count) {
            return Err(ReadingError::TooLarge(format!(
                "invalid game rule count {count}"
            )));
        }
        let mut entries = Vec::with_capacity(count as usize);
        for _ in 0..count {
            let (game_rule_key, value) = if *version == JavaMinecraftVersion::V_26_4_1 {
                // holderRegistry transmits the raw registry index, without a +1 offset.
                let id = bytebuf.get_var_int()?.0;
                let key = GameRule::JAVA_NETWORK_KEYS
                    .get(id as usize)
                    .ok_or_else(|| ReadingError::Message(format!("unknown game rule id {id}")))?;
                (*key, bytebuf.get_str_bounded_borrowed(MAX_VALUE)?)
            } else {
                (bytebuf.get_str_borrowed()?, bytebuf.get_str_borrowed()?)
            };
            entries.push(GameRuleEntry {
                game_rule_key,
                value,
            });
        }
        Ok(Self { entries })
    }
}

impl crate::ClientPacket for SSetGameRule<'_> {
    fn write_packet_data(
        &self,
        mut write: impl std::io::Write,
        version: &JavaMinecraftVersion,
    ) -> Result<(), WritingError> {
        use crate::ser::NetworkWriteExt;
        if self.entries.len() > MAX_ENTRIES {
            return Err(WritingError::Message("too many game rules".into()));
        }
        write.write_var_int(&VarInt(self.entries.len() as i32))?;
        for entry in &self.entries {
            if *version == JavaMinecraftVersion::V_26_4_1 {
                let key = entry
                    .game_rule_key
                    .strip_prefix("minecraft:")
                    .unwrap_or(entry.game_rule_key);
                let id = GameRule::JAVA_NETWORK_KEYS
                    .iter()
                    .position(|path| *path == key)
                    .ok_or_else(|| WritingError::Message("unknown game rule".into()))?;
                if entry.value.encode_utf16().nth(MAX_VALUE).is_some() {
                    return Err(WritingError::Message("game rule value too long".into()));
                }
                write.write_var_int(&VarInt(id as i32))?;
            } else {
                write.write_string(entry.game_rule_key)?;
            }
            write.write_string(entry.value)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ClientPacket;
    use JavaMinecraftVersion::{V_26_3, V_26_4, V_26_4_1};

    #[test]
    fn registry_order_and_legacy_rule_keys_round_trip() -> Result<(), Box<dyn std::error::Error>> {
        let wire = b"\x04\x05\x04true\x06\x05false\x2e\x04true\x3a\x05false";
        let mut data = wire.as_slice();
        let packet = SSetGameRule::read(&mut data, &V_26_4_1)?;
        assert!(data.is_empty());
        assert_eq!(
            packet
                .entries
                .iter()
                .map(|v| v.game_rule_key)
                .collect::<Vec<_>>(),
            [
                "command_blocks_work",
                "command_block_output",
                "spawner_blocks_work",
                "water_source_conversion"
            ]
        );
        let mut buf = Vec::new();
        packet.write_packet_data(&mut buf, &V_26_4_1)?;
        assert_eq!(buf, wire);
        for version in [V_26_3, V_26_4] {
            let old = b"\x01\x0dminecraft:pvp\x04true";
            let mut data = old.as_slice();
            let packet = SSetGameRule::read(&mut data, &version)?;
            assert!(data.is_empty());
            assert_eq!(packet.entries[0].game_rule_key, "minecraft:pvp");
            buf.clear();
            packet.write_packet_data(&mut buf, &version)?;
            assert_eq!(buf, old);
            buf.clear();
            packet.write_packet_data(&mut buf, &V_26_4_1)?;
            assert_eq!(buf, b"\x01\x26\x04true");
        }
        Ok(())
    }

    #[test]
    fn rejects_unknown_ids_truncated_values_and_oversized_rules() {
        for mut data in [
            b"\x01\x3b\x011".as_slice(),
            b"\x01\x00\x02x",
            b"\x81\x02",
            b"\xff\xff\xff\xff\x0f",
            b"\x01\xff\xff\xff\xff\x0f\x011",
        ] {
            assert!(SSetGameRule::read(&mut data, &V_26_4_1).is_err());
        }
        let mut long = vec![1, 0, 65];
        long.extend([b'1'; 65]);
        assert!(SSetGameRule::read(&mut long.as_slice(), &V_26_4_1).is_err());
        let mut boundary = vec![1, 0, 64];
        boundary.extend([b'1'; 64]);
        assert!(SSetGameRule::read(&mut boundary.as_slice(), &V_26_4_1).is_ok());
    }
}
