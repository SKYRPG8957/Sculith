use std::io::{Error, ErrorKind};

use sculith_macros::packet;
use sculith_util::math::position::BlockPos;

use crate::{
    codec::{var_uint::VarUInt, var_ulong::VarULong},
    serial::{PacketRead, PacketReadSlice, read_str_slice},
};

/// The selected mode of a placed Bedrock command block.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CommandBlockMode {
    Impulse,
    Repeating,
    Chain,
}

/// The target of a command block editor update.
#[derive(Debug)]
pub enum CommandBlockTarget {
    Block {
        position: BlockPos,
        mode: CommandBlockMode,
        needs_redstone: bool,
        conditional: bool,
    },
    Minecart(VarULong),
}

/// Sent when a player saves the Bedrock command block editor.
#[derive(Debug)]
#[packet(sculith_data::bedrock_packet::COMMAND_BLOCK_UPDATE)]
pub struct SCommandBlockUpdate<'a> {
    pub target: CommandBlockTarget,
    pub command: &'a str,
    pub last_output: &'a str,
    pub name: &'a str,
    pub filtered_name: &'a str,
    pub track_output: bool,
    pub tick_delay: i32,
    pub execute_on_first_tick: bool,
}

impl<'a> PacketReadSlice<'a> for SCommandBlockUpdate<'a> {
    fn read_slice(body: &mut &'a [u8]) -> Result<Self, Error> {
        let target = if bool::read(body)? {
            let position = BlockPos::read(body)?;
            let mode = match VarUInt::read(body)?.0 {
                0 => CommandBlockMode::Impulse,
                1 => CommandBlockMode::Repeating,
                2 => CommandBlockMode::Chain,
                _ => {
                    return Err(Error::new(
                        ErrorKind::InvalidData,
                        "invalid command block mode",
                    ));
                }
            };
            CommandBlockTarget::Block {
                position,
                mode,
                needs_redstone: bool::read(body)?,
                conditional: bool::read(body)?,
            }
        } else {
            CommandBlockTarget::Minecart(VarULong::read(body)?)
        };
        Ok(Self {
            target,
            command: read_str_slice(body)?,
            last_output: read_str_slice(body)?,
            name: read_str_slice(body)?,
            filtered_name: read_str_slice(body)?,
            track_output: bool::read(body)?,
            tick_delay: i32::read(body)?,
            execute_on_first_tick: bool::read(body)?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Packet;

    #[test]
    fn reads_bedrock_2225_command_block_editor_update() -> Result<(), Error> {
        assert_eq!(SCommandBlockUpdate::PACKET_ID, 78);
        // Gophertunnel e2251a60f71d CommandBlockUpdate payload ordering.
        let mut body =
            b"\x01\x05\x77\x08\x01\x00\x01\x07say foo\x03old\x01N\x01F\x01\x2c\x01\x00\x00\x01"
                .as_slice();
        let packet = SCommandBlockUpdate::read_slice(&mut body)?;
        assert!(matches!(packet.target, CommandBlockTarget::Block {
            position, mode: CommandBlockMode::Repeating, needs_redstone: false, conditional: true,
        } if position == BlockPos::new(-3, -60, 4)));
        assert_eq!(packet.command, "say foo");
        assert_eq!(packet.last_output, "old");
        assert_eq!(packet.name, "N");
        assert_eq!(packet.filtered_name, "F");
        assert!(packet.track_output);
        assert_eq!(packet.tick_delay, 300);
        assert!(packet.execute_on_first_tick);
        assert!(body.is_empty());
        Ok(())
    }

    #[test]
    fn reads_signed_fixed_width_delay_before_the_first_tick_flag() -> Result<(), Error> {
        // Mojang's protocol 2225 schema puts a fixed-width int32 before the boolean.
        let mut body =
            b"\x01\x05\x77\x08\x01\x00\x01\x07say foo\x00\x00\x00\x01\xd4\xfe\xff\xff\x00"
                .as_slice();
        let packet = SCommandBlockUpdate::read_slice(&mut body)?;
        assert_eq!(i64::from(packet.tick_delay), -300);
        assert!(packet.track_output);
        assert!(!packet.execute_on_first_tick);
        assert!(body.is_empty());
        Ok(())
    }

    #[test]
    fn rejects_unknown_block_modes_and_oversized_strings() {
        assert!(SCommandBlockUpdate::read_slice(&mut b"\x01\x00\x00\x00\x03".as_slice()).is_err());
        assert!(SCommandBlockUpdate::read_slice(&mut b"\x00\x02\x80\x80\x02".as_slice()).is_err());
    }
}
