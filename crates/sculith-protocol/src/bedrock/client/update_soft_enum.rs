use sculith_macros::packet;

use crate::serial::{PacketRead, PacketWrite};

/// Updates a dynamic command enum previously advertised in `AvailableCommands`.
#[derive(Debug, PartialEq, Eq, PacketRead, PacketWrite)]
#[packet(sculith_data::bedrock_packet::UPDATE_SOFT_ENUM)]
pub struct CUpdateSoftEnum {
    pub enum_name: String,
    pub values: Vec<String>,
    pub action: SoftEnumAction,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PacketRead, PacketWrite)]
#[repr(u8)]
pub enum SoftEnumAction {
    Add = 0,
    Remove = 1,
    Set = 2,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn soft_enum_updates_encode_a_string_list_and_byte_action() -> std::io::Result<()> {
        for (action, flag) in [
            (SoftEnumAction::Add, 0),
            (SoftEnumAction::Remove, 1),
            (SoftEnumAction::Set, 2),
        ] {
            let packet = CUpdateSoftEnum {
                enum_name: "obj".to_owned(),
                values: vec!["a".to_owned(), "bb".to_owned()],
                action,
            };
            let mut bytes = Vec::new();
            packet.write(&mut bytes)?;
            assert_eq!(
                bytes,
                [3, b'o', b'b', b'j', 2, 1, b'a', 2, b'b', b'b', flag]
            );
            let mut body = bytes.as_slice();
            assert_eq!(CUpdateSoftEnum::read(&mut body)?, packet);
            assert!(body.is_empty());
        }
        Ok(())
    }
}
