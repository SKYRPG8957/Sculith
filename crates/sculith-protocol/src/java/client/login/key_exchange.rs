use crate::{ClientPacket, VarInt, WritingError, ser::NetworkWriteExt};
use sculith_data::packet::clientbound::login::{APPLY_OPTIONS, HELLO};
use sculith_macros::java_packet;
use sculith_util::version::JavaMinecraftVersion;
use std::io::Write;

/// Protocol 778 sends an X25519 `SubjectPublicKeyInfo` and a fresh salt.
#[java_packet(HELLO)]
pub struct CKeyExchange {
    pub salt: i64,
    pub server_id: &'static str,
    pub public_key: [u8; 44],
    pub authenticate: bool,
}

impl ClientPacket for CKeyExchange {
    fn write_packet_data(
        &self,
        mut write: impl Write,
        _version: &JavaMinecraftVersion,
    ) -> Result<(), WritingError> {
        write.write_i64_be(self.salt)?;
        write.write_string(self.server_id)?;
        write.write_var_int(&VarInt(self.public_key.len() as i32))?;
        write.write_all(&self.public_key)?;
        write.write_bool(self.authenticate)
    }
}

/// Switch to encryption only after the peer acknowledges the last cleartext frame.
#[java_packet(APPLY_OPTIONS)]
pub struct CApplyEncryption;

impl ClientPacket for CApplyEncryption {
    fn write_packet_data(
        &self,
        mut write: impl Write,
        _version: &JavaMinecraftVersion,
    ) -> Result<(), WritingError> {
        write.write_u8(1)
    }
}
