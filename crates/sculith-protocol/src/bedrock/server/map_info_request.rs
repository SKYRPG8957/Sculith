use std::io::{Error, ErrorKind, Read};

use sculith_macros::packet;

use crate::{codec::var_long::VarLong, serial::PacketRead};

/// A request for the server's map. Client pixel hints cannot edit the image.
#[derive(Clone, Copy, Debug)]
#[packet(sculith_data::bedrock_packet::MAP_INFO_REQUEST)]
pub struct SMapInfoRequest {
    pub map_uuid: i64,
}

impl SMapInfoRequest {
    #[must_use]
    pub fn map_id(self) -> Option<i32> {
        i32::try_from(self.map_uuid.checked_sub(1)?)
            .ok()
            .filter(|id| *id >= 0)
    }
}

impl PacketRead for SMapInfoRequest {
    fn read<R: Read>(reader: &mut R) -> Result<Self, Error> {
        let map_uuid = VarLong::read(reader)?.0;
        let count = u32::read(reader)?;
        if count > 128 * 128 {
            return Err(Error::new(
                ErrorKind::InvalidData,
                "Too many map pixel hints",
            ));
        }
        for _ in 0..count {
            let mut hint = [0; 6];
            reader.read_exact(&mut hint)?;
            if u16::from_le_bytes([hint[4], hint[5]]) >= 128 * 128 {
                return Err(Error::new(
                    ErrorKind::InvalidData,
                    "Invalid map pixel index",
                ));
            }
        }
        Ok(Self { map_uuid })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Packet;
    #[test]
    fn request_consumes_bounded_hints_and_does_not_accept_an_invalid_id() -> std::io::Result<()> {
        assert_eq!(SMapInfoRequest::PACKET_ID, 68);
        let packet = [2, 1, 0, 0, 0, 100, 20, 33, 255, 255, 63, 99];
        let mut reader = packet.as_slice();
        let request = SMapInfoRequest::read(&mut reader)?;
        assert_eq!(request.map_id(), Some(0));
        assert_eq!(reader, &[99]);
        for bad in [0, -1, i64::MIN, i64::MAX] {
            assert!(SMapInfoRequest { map_uuid: bad }.map_id().is_none());
        }
        assert!(SMapInfoRequest::read(&mut [2, 1, 64, 0, 0].as_slice()).is_err());
        assert!(SMapInfoRequest::read(&mut [2, 1, 0, 0, 0, 0, 0, 0, 0, 0, 64].as_slice()).is_err());
        assert!(SMapInfoRequest::read(&mut packet[..10].as_ref()).is_err());
        Ok(())
    }
}
