use std::io::{Error, Write};

use sculith_macros::packet;

use crate::serial::PacketWrite;

/// Changes the camera attachment or restores the default camera on Bedrock protocol 2225.
#[packet(sculith_data::bedrock_packet::CAMERA_INSTRUCTION)]
pub struct CCameraInstruction {
    clear: Option<bool>,
    attach_to_entity: Option<i64>,
    detach_from_entity: Option<bool>,
}

impl CCameraInstruction {
    /// Attaches the camera to the actor's fixed-width, signed unique ID.
    #[must_use]
    pub const fn attach_to_entity(actor_unique_id: i64) -> Self {
        Self {
            clear: None,
            attach_to_entity: Some(actor_unique_id),
            detach_from_entity: None,
        }
    }

    /// Detaches the camera from its current actor.
    #[must_use]
    pub const fn detach_from_entity() -> Self {
        Self {
            clear: None,
            attach_to_entity: None,
            detach_from_entity: Some(true),
        }
    }

    /// Clears the current camera instructions.
    #[must_use]
    pub const fn clear() -> Self {
        Self {
            clear: Some(true),
            attach_to_entity: None,
            detach_from_entity: None,
        }
    }
}

impl PacketWrite for CCameraInstruction {
    fn write<W: Write>(&self, writer: &mut W) -> Result<(), Error> {
        // Each field has its own presence byte in protocol 2225.
        false.write(writer)?; // Set
        self.clear.write(writer)?;
        writer.write_all(&[0; 5])?; // Fade, Target, RemoveTarget, FieldOfView, Spline
        self.attach_to_entity.write(writer)?;
        self.detach_from_entity.write(writer)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn camera_instruction_payloads_match_protocol_2225() -> Result<(), Error> {
        let cases: [(CCameraInstruction, &[u8]); 3] = [
            (
                CCameraInstruction::attach_to_entity(-0x0123_4567_89ab_cdef),
                &[
                    0, 0, 0, 0, 0, 0, 0, 1, 0x11, 0x32, 0x54, 0x76, 0x98, 0xba, 0xdc, 0xfe, 0,
                ],
            ),
            (
                CCameraInstruction::detach_from_entity(),
                &[0, 0, 0, 0, 0, 0, 0, 0, 1, 1],
            ),
            (CCameraInstruction::clear(), &[0, 1, 1, 0, 0, 0, 0, 0, 0, 0]),
        ];
        for (packet, expected) in cases {
            let mut actual = Vec::new();
            packet.write(&mut actual)?;
            assert_eq!(actual.as_slice(), expected);
        }
        Ok(())
    }
}
