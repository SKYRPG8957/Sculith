use sculith_data::packet::serverbound::play::SIGN_UPDATE;
use sculith_macros::java_packet;
use sculith_util::{math::position::BlockPos, version::JavaMinecraftVersion};

use crate::{
    ServerPacket,
    codec::var_int::VarInt,
    ser::{NetworkReadExt, NetworkReadSliceExt, ReadingError},
};

#[java_packet(SIGN_UPDATE)]
pub struct SUpdateSign<'a> {
    pub location: BlockPos,
    pub is_front_text: bool,
    pub line_1: &'a str,
    pub line_2: &'a str,
    pub line_3: &'a str,
    pub line_4: &'a str,
}

/// Per-line budget in UTF-16 code units for each of the four editable lines.
pub const MAX_SIGN_LINE_LENGTH: usize = 384;

impl<'a> ServerPacket<'a> for SUpdateSign<'a> {
    fn read(read: &mut &'a [u8], version: &JavaMinecraftVersion) -> Result<Self, ReadingError> {
        let location = read.get_block_pos(version)?;
        let mut is_front_text = if *version >= JavaMinecraftVersion::V_1_20
            && *version < JavaMinecraftVersion::V_26_3
        {
            read.get_bool()?
        } else {
            true
        };
        let line_1 = read.get_str_bounded_borrowed(MAX_SIGN_LINE_LENGTH)?;
        let line_2 = read.get_str_bounded_borrowed(MAX_SIGN_LINE_LENGTH)?;
        let line_3 = read.get_str_bounded_borrowed(MAX_SIGN_LINE_LENGTH)?;
        let line_4 = read.get_str_bounded_borrowed(MAX_SIGN_LINE_LENGTH)?;
        // Since 26.3 the slot is a var int after the lines (0 = back, 1 = front)
        if *version >= JavaMinecraftVersion::V_26_3 {
            is_front_text = match read.get_var_int()?.0 {
                0 => false,
                1 => true,
                slot => return Err(ReadingError::Message(format!("Invalid sign slot {slot}"))),
            };
        }

        Ok(Self {
            location,
            is_front_text,
            line_1,
            line_2,
            line_3,
            line_4,
        })
    }
}

impl crate::ClientPacket for SUpdateSign<'_> {
    fn write_packet_data(
        &self,
        mut write: impl std::io::Write,
        version: &JavaMinecraftVersion,
    ) -> Result<(), crate::ser::WritingError> {
        use crate::ser::NetworkWriteExt;
        write.write_block_pos(&self.location, version)?;
        if *version >= JavaMinecraftVersion::V_1_20 && *version < JavaMinecraftVersion::V_26_3 {
            write.write_bool(self.is_front_text)?;
        }
        write.write_string_bounded(self.line_1, MAX_SIGN_LINE_LENGTH)?;
        write.write_string_bounded(self.line_2, MAX_SIGN_LINE_LENGTH)?;
        write.write_string_bounded(self.line_3, MAX_SIGN_LINE_LENGTH)?;
        write.write_string_bounded(self.line_4, MAX_SIGN_LINE_LENGTH)?;
        if *version >= JavaMinecraftVersion::V_26_3 {
            write.write_var_int(&VarInt(i32::from(self.is_front_text)))?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ClientPacket;

    #[test]
    fn sign_slot_follows_the_lines_on_26_3_and_26_4() -> Result<(), Box<dyn std::error::Error>> {
        for version in [JavaMinecraftVersion::V_26_3, JavaMinecraftVersion::V_26_4] {
            // Origin, one three-byte Korean character, "A", two empty lines, side.
            let mut bytes = vec![0; 8];
            bytes.extend([3, 0xed, 0x95, 0x9c, 1, b'A', 0, 0, 0]);
            for front in [false, true] {
                bytes[16] = u8::from(front);
                let mut input = bytes.as_slice();
                let message = SUpdateSign::read(&mut input, &version)?;
                assert!(input.is_empty());
                assert_eq!(message.location, BlockPos::new(0, 0, 0));
                assert_eq!(message.is_front_text, front);
                assert_eq!(
                    [
                        message.line_1,
                        message.line_2,
                        message.line_3,
                        message.line_4
                    ],
                    ["한", "A", "", ""]
                );
                let mut round_trip = Vec::new();
                message.write_packet_data(&mut round_trip, &version)?;
                assert_eq!(round_trip, bytes);
            }
            bytes[16] = 2;
            assert!(SUpdateSign::read(&mut bytes.as_slice(), &version).is_err());
        }
        Ok(())
    }
}
