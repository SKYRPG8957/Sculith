// Last verified for v2169

use sculith_macros::packet;
use sculith_util::math::position::BlockPos;

use crate::{
    codec::{var_uint::VarUInt, var_ulong::VarULong},
    serial::PacketWrite,
};
use std::io::{Error, ErrorKind, Write};

const UPDATE_FLAGS: VarUInt = VarUInt(0x3); // neighbors | network

/// Updates a single block state client-side without retransmitting the entire chunk.
#[derive(PacketWrite)]
#[packet(sculith_data::bedrock_packet::UPDATE_BLOCK)]
pub struct CUpdateBlock {
    /// World coordinates where the block state is being updated.
    pub block_position: BlockPos,
    /// Runtime identifier corresponding to the new block state.
    pub block_runtime_id: VarUInt,
    /// Bitflags governing client-side update behaviors such as neighbor updates.
    pub flags: VarUInt,
    /// Target world layer for the block (e.g. 0 for primary blocks, 1 for waterlogging).
    pub layer: VarUInt,
}

impl CUpdateBlock {
    /// Constructs a block update packet targeting the default layer (0).
    #[must_use]
    pub const fn new(block_position: BlockPos, block_runtime_id: u32) -> Self {
        Self::with_layer(block_position, block_runtime_id, 0)
    }

    /// Constructs a block update packet targeting a specific layer with standard flags.
    #[must_use]
    pub const fn with_layer(block_position: BlockPos, block_runtime_id: u32, layer: u32) -> Self {
        Self {
            block_position,
            block_runtime_id: VarUInt(block_runtime_id),
            flags: UPDATE_FLAGS,
            layer: VarUInt(layer),
        }
    }
}

/// One absolute position and the runtime hashes for both storage layers.
#[derive(Clone, Copy)]
pub struct SubChunkBlockChange {
    pub position: BlockPos,
    pub primary: u32,
    pub water: u32,
}

/// Plain block updates in a single 16³ section. A block actor or a falling
/// block transition needs its own packet sequence.
#[packet(sculith_data::bedrock_packet::UPDATE_SUB_CHUNK_BLOCKS)]
pub struct CUpdateSubChunkBlocks<'a> {
    pub changes: &'a [SubChunkBlockChange],
}

impl CUpdateSubChunkBlocks<'_> {
    // Two layers of up to 23 bytes per entry fit in an 8 KiB gameplay frame.
    pub const MAX_CHANGES: usize = 128;
}

const fn section_origin(pos: BlockPos) -> BlockPos {
    BlockPos::new(pos.0.x & !15, pos.0.y & !15, pos.0.z & !15)
}

impl PacketWrite for CUpdateSubChunkBlocks<'_> {
    fn write<W: Write>(&self, writer: &mut W) -> Result<(), Error> {
        let Some(first) = self.changes.first() else {
            return Err(Error::new(ErrorKind::InvalidInput, "empty block update"));
        };
        let origin = section_origin(first.position);
        if self.changes.len() > Self::MAX_CHANGES
            || self
                .changes
                .iter()
                .any(|change| section_origin(change.position) != origin)
        {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                "invalid sub-chunk block update",
            ));
        }

        origin.write(writer)?;
        for water in [false, true] {
            VarUInt(self.changes.len() as u32).write(writer)?;
            for change in self.changes {
                change.position.write(writer)?;
                VarUInt(if water { change.water } else { change.primary }).write(writer)?;
                UPDATE_FLAGS.write(writer)?;
                VarULong(0).write(writer)?; // no synced actor
                VarUInt(0).write(writer)?; // no transition
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::serial::PacketRead;

    #[test]
    fn sub_chunk_updates_use_absolute_coordinates_and_two_ordered_layers() -> Result<(), Error> {
        let changes = [
            SubChunkBlockChange {
                position: BlockPos::new(-1, -17, 16),
                primary: 300,
                water: 7,
            },
            SubChunkBlockChange {
                position: BlockPos::new(-16, -32, 31),
                primary: 42,
                water: 129,
            },
        ];
        let mut data = Vec::new();
        CUpdateSubChunkBlocks { changes: &changes }.write(&mut data)?;
        // Signed block positions and unsigned counts, runtime IDs and flags.
        let origin = [31, 63, 32];
        let blocks = [2, 1, 33, 32, 172, 2, 3, 0, 0, 31, 63, 62, 42, 3, 0, 0];
        let water = [2, 1, 33, 32, 7, 3, 0, 0, 31, 63, 62, 129, 1, 3, 0, 0];
        assert_eq!(data, [origin.as_slice(), &blocks, &water].concat());
        let mut reader = data.as_slice();
        assert_eq!(BlockPos::read(&mut reader)?, BlockPos::new(-16, -32, 16));
        for extra in [false, true] {
            assert_eq!(VarUInt::read(&mut reader)?.0, 2);
            for change in changes {
                assert_eq!(BlockPos::read(&mut reader)?, change.position);
                let hash = if extra { change.water } else { change.primary };
                assert_eq!(VarUInt::read(&mut reader)?.0, hash);
                assert_eq!(VarUInt::read(&mut reader)?.0, 3);
                assert_eq!(VarULong::read(&mut reader)?.0, 0);
                assert_eq!(VarUInt::read(&mut reader)?.0, 0);
            }
        }
        assert!(reader.is_empty());
        Ok(())
    }

    #[test]
    fn invalid_section_batches_fail_before_writing_a_prefix() {
        let change = SubChunkBlockChange {
            position: BlockPos::new(-1, 0, 0),
            primary: 7,
            water: 7,
        };
        let other = SubChunkBlockChange {
            position: BlockPos::new(0, 0, 0),
            ..change
        };
        let oversized = [change; CUpdateSubChunkBlocks::MAX_CHANGES + 1];
        for changes in [&[][..], &[change, other], &oversized] {
            let mut buffer = Vec::new();
            assert!(
                CUpdateSubChunkBlocks { changes }
                    .write(&mut buffer)
                    .is_err()
            );
            assert!(buffer.is_empty());
        }
    }
}
