use crate::{ReadingError, ServerPacket, ser::NetworkReadExt};
use sculith_data::packet::serverbound::login::{KEY, OPTIONS_APPLIED};
use sculith_macros::java_packet;
use sculith_util::version::JavaMinecraftVersion;

#[java_packet(KEY)]
pub struct SKeyExchange {
    pub public_key: [u8; 44],
    pub signature: [u8; 32],
}

impl<'a> ServerPacket<'a> for SKeyExchange {
    fn read(read: &mut &'a [u8], _version: &JavaMinecraftVersion) -> Result<Self, ReadingError> {
        if read.get_var_int()?.0 != 44 || read.len() != 44 + 32 {
            return Err(ReadingError::Message(
                "Invalid 26.4 key response length".into(),
            ));
        }
        let mut public_key = [0; 44];
        let mut signature = [0; 32];
        public_key.copy_from_slice(&read[..44]);
        signature.copy_from_slice(&read[44..]);
        *read = &[];
        Ok(Self {
            public_key,
            signature,
        })
    }
}

#[java_packet(OPTIONS_APPLIED)]
pub struct SOptionsApplied;

impl<'a> ServerPacket<'a> for SOptionsApplied {
    fn read(read: &mut &'a [u8], _version: &JavaMinecraftVersion) -> Result<Self, ReadingError> {
        if !read.is_empty() {
            return Err(ReadingError::Message(
                "Unexpected login option payload".into(),
            ));
        }
        Ok(Self)
    }
}
