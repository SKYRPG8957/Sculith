use sculith_data::packet::clientbound::play::CHUNKS_BIOMES;
use sculith_macros::java_packet;

use crate::{
    ClientPacket,
    codec::var_int::VarInt,
    ser::{NetworkWriteExt, WritingError},
};
use sculith_util::version::JavaMinecraftVersion;

pub struct ChunkBiomeEntry<'a> {
    pub chunk_x: i32,
    pub chunk_z: i32,
    pub data: &'a [u8],
}

#[java_packet(CHUNKS_BIOMES)]
pub struct CChunksBiomes<'a> {
    pub chunks: &'a [ChunkBiomeEntry<'a>],
}

impl<'a> CChunksBiomes<'a> {
    /// The client bounds each column independently of the outer packet.
    pub const MAX_COLUMN_BYTES: usize = 2 * 1024 * 1024;

    #[must_use]
    pub const fn new(chunks: &'a [ChunkBiomeEntry<'a>]) -> Self {
        Self { chunks }
    }
}

impl ClientPacket for CChunksBiomes<'_> {
    fn write_packet_data(
        &self,
        mut write: impl std::io::Write,
        _version: &JavaMinecraftVersion,
    ) -> Result<(), WritingError> {
        let count = VarInt::try_from(self.chunks.len())
            .map_err(|_| WritingError::Message("too many biome columns".into()))?;
        write.write_var_int(&count)?;
        for chunk in self.chunks {
            if chunk.data.len() > Self::MAX_COLUMN_BYTES {
                return Err(WritingError::Message("biome column exceeds 2 MiB".into()));
            }
            // ChunkPos packs X into the low half of a big-endian long.
            write.write_i32_be(chunk.chunk_z)?;
            write.write_i32_be(chunk.chunk_x)?;
            write.write_var_int(&VarInt(chunk.data.len() as i32))?;
            write.write_slice(chunk.data)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sculith_util::version::JavaMinecraftVersion::{V_26_3, V_26_4, V_26_4_1};

    #[test]
    fn biome_columns_use_packed_positions_and_individual_varint_lengths() -> Result<(), WritingError>
    {
        let entries = [
            ChunkBiomeEntry {
                chunk_x: -2,
                chunk_z: 3,
                data: &[0, 23],
            },
            ChunkBiomeEntry {
                chunk_x: 5,
                chunk_z: -1,
                data: &[0; 128],
            },
        ];
        let mut expected = vec![
            2, 0, 0, 0, 3, 255, 255, 255, 254, 2, 0, 23, 255, 255, 255, 255, 0, 0, 0, 5, 128, 1,
        ];
        expected.extend([0; 128]);
        for version in [V_26_3, V_26_4, V_26_4_1] {
            let mut bytes = Vec::new();
            CChunksBiomes::new(&entries).write_packet_data(&mut bytes, &version)?;
            assert_eq!(bytes, expected);
        }
        Ok(())
    }

    #[test]
    fn oversized_biome_column_is_rejected() {
        let data = vec![0; CChunksBiomes::MAX_COLUMN_BYTES + 1];
        let entries = [ChunkBiomeEntry {
            chunk_x: 1,
            chunk_z: 1,
            data: &data,
        }];
        assert!(
            CChunksBiomes::new(&entries)
                .write_packet_data(std::io::sink(), &V_26_4_1)
                .is_err()
        );
    }
}
