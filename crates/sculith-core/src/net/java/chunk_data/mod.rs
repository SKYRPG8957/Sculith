pub(crate) mod biomes;
pub mod light;
pub mod util;
pub mod v1_18;

pub use light::ChunkLightExt;

use sculith_data::packet::clientbound::play::LEVEL_CHUNK_WITH_LIGHT;
use sculith_protocol::ClientPacket;
use sculith_protocol::java::client::play::{CChunksBiomes, ChunkBiomeEntry};
use sculith_protocol::packet::MultiVersionJavaPacket;
use sculith_protocol::ser::WritingError;
use sculith_util::version::JavaMinecraftVersion;
use sculith_world::chunk::ChunkData;
use std::io::Write;

/// Sent by the server to provide the client with the full data for a chunk.
///
/// This includes heightmaps, the actual block and biome data (organized into sections),
/// block entities (like signs or chests), and the light level information for both
/// sky and block light.
pub struct CChunkData<'a>(pub &'a ChunkData);

impl MultiVersionJavaPacket for CChunkData<'_> {
    fn to_id(version: JavaMinecraftVersion) -> i32 {
        LEVEL_CHUNK_WITH_LIGHT.to_id(version)
    }
}

impl<'a> CChunkData<'a> {
    #[must_use]
    pub const fn new(chunk: &'a ChunkData) -> Self {
        Self(chunk)
    }
}

impl ClientPacket for CChunkData<'_> {
    fn write_packet_data(
        &self,
        write: impl Write,
        version: &JavaMinecraftVersion,
    ) -> Result<(), WritingError> {
        v1_18::write_chunk_data(self.0, write, version)
    }
}

/// A direct resend must project the same block actors as initial terrain.
pub(super) struct CWorldChunkData<'a>(
    pub(super) &'a ChunkData,
    pub(super) &'a crate::content::Content,
    pub(super) biomes::BiomeRegistry,
);

impl MultiVersionJavaPacket for CWorldChunkData<'_> {
    fn to_id(version: JavaMinecraftVersion) -> i32 {
        CChunkData::to_id(version)
    }
}

impl ClientPacket for CWorldChunkData<'_> {
    fn write_packet_data(
        &self,
        write: impl Write,
        version: &JavaMinecraftVersion,
    ) -> Result<(), WritingError> {
        v1_18::write_chunk_data_with_content(self.0, write, *version, Some(self.1), self.2)
    }
}

/// Reuse the initial terrain projection for each distinct login registry.
pub(crate) fn resend_biomes(
    world: &crate::world::World,
    chunk: &ChunkData,
    content: &crate::content::Content,
) {
    let players = world.players.load();
    let recipients = players.iter().filter_map(|player| {
        let client = player.client.java()?;
        player
            .watched_section
            .load()
            .is_within_distance(chunk.x, chunk.z)
            .then_some(client)
    });
    resend_to(recipients, chunk, content);
}

fn encode_biome_frame(
    chunk: &ChunkData,
    version: JavaMinecraftVersion,
    biomes: biomes::BiomeRegistry,
) -> Result<bytes::Bytes, WritingError> {
    let mut data = Vec::new();
    {
        let sections = chunk
            .section
            .biome_sections
            .read()
            .map_err(|_| WritingError::Message("biome_sections read lock poisoned".into()))?;
        if sections.len() != chunk.section.count || sections.is_empty() {
            return Err(WritingError::Message("invalid biome section count".into()));
        }
        for palette in sections.iter() {
            biomes.write_section(palette, &mut data, version)?;
            if data.len() > CChunksBiomes::MAX_COLUMN_BYTES {
                return Err(WritingError::Message("biome column exceeds 2 MiB".into()));
            }
        }
    }
    let entries = [ChunkBiomeEntry {
        chunk_x: chunk.x,
        chunk_z: chunk.z,
        data: &data,
    }];
    super::JavaClient::serialize_packet_for_version(&CChunksBiomes::new(&entries), version)
}

fn resend_to<'a>(
    recipients: impl Iterator<Item = &'a super::JavaClient>,
    chunk: &ChunkData,
    content: &crate::content::Content,
) {
    use rustc_hash::FxHashMap;

    // Keep viewer order and run packet callbacks independently for every viewer.
    let mut frames = super::JavaByVersion::<FxHashMap<_, _>>::default();
    for client in recipients {
        let target = client.version.load();
        let version = target.native_codec();
        let biomes = client.biome_registry(version);
        // Translators consume 26.3 frames too, but still require the full column.
        let frame = frames
            .get_mut(version)
            .entry((target.is_native(), biomes))
            .or_insert_with(|| {
                if !target.is_native() {
                    return super::JavaClient::encode_chunk_frame(chunk, version, content, biomes);
                }
                encode_biome_frame(chunk, version, biomes)
                    .inspect_err(|err| tracing::error!("Failed to write biome update: {err}"))
                    .ok()
            });
        if let Some(data) = frame {
            client.try_enqueue_packet_data(data.clone());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::world::BLOCK_ENTITY_CUSTOM_DATA_TAG;
    use sculith_world::chunk::ChunkData;

    #[test]
    fn chunk_data_all_versions() {
        let chunk = ChunkData::empty(0, 0);
        let packet = CChunkData(&chunk);

        let versions = [JavaMinecraftVersion::V_26_3];

        for version in versions {
            let mut buf = Vec::new();
            let id = CChunkData::to_id(version);
            assert_ne!(id, -1, "Packet ID for version {version:?} must be valid");
            assert!(
                packet.write_packet_data(&mut buf, &version).is_ok(),
                "Failed to serialize chunk data for version {version:?}"
            );
            assert!(
                !buf.is_empty(),
                "Serialized buffer must not be empty for version {version:?}"
            );
        }
    }

    #[test]
    fn populated_chunk_data_all_versions() {
        let chunk = ChunkData::empty(0, 0);
        chunk
            .section
            .set_block_absolute_y(0, 64, 0, sculith_data::Block::STONE.default_state.id);
        chunk
            .section
            .set_block_absolute_y(1, 64, 1, sculith_data::Block::DIRT.default_state.id);

        let mut nbt = sculith_nbt::compound::NbtCompound::new();
        nbt.put_string("id", "minecraft:chest".to_string());
        let mut custom = sculith_nbt::compound::NbtCompound::new();
        let private_marker = "sculith_private_block_fixture";
        custom.put_string("unshared", private_marker.to_string());
        for tag in [
            BLOCK_ENTITY_CUSTOM_DATA_TAG,
            "PumpkinCustomData",
            "BukkitValues",
        ] {
            nbt.put_compound(tag, custom.clone());
        }
        chunk.pending_block_entities.lock().unwrap().insert(
            sculith_util::math::position::BlockPos(sculith_util::math::vector3::Vector3::new(
                0, 64, 0,
            )),
            nbt,
        );

        let packet = CChunkData(&chunk);

        let versions = [JavaMinecraftVersion::V_26_3];

        for version in versions {
            let mut buf = Vec::new();
            let id = CChunkData::to_id(version);
            assert_ne!(id, -1, "Packet ID for version {version:?} must be valid");
            assert!(
                packet.write_packet_data(&mut buf, &version).is_ok(),
                "Failed to serialize populated chunk data for version {version:?}"
            );
            assert!(
                !buf.is_empty(),
                "Serialized buffer must not be empty for version {version:?}"
            );
            assert!(
                !buf.windows(private_marker.len())
                    .any(|bytes| bytes == private_marker.as_bytes()),
                "Block entity plugin data must stay in storage for version {version:?}"
            );
        }
    }
}
