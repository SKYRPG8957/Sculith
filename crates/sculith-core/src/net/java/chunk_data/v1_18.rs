use super::util::write_compound_nbt;
use crate::block::entities::command_block::{PENDING_COMMANDS_TAG, REPEAT_COUNTDOWN_TAG};
use crate::block::entities::{
    brushable_block::BrushableBlockBlockEntity, trial_spawner::TrialSpawnerBlockEntity,
    vault::VaultBlockEntity,
};
use crate::world::BLOCK_ENTITY_CUSTOM_DATA_TAG;
use sculith_protocol::codec::bit_set::BitSet;
use sculith_protocol::codec::var_int::VarInt;
use sculith_protocol::ser::NetworkWriteExt;
use sculith_protocol::ser::WritingError;
use sculith_util::math::position::get_local_cord;
use sculith_util::version::JavaMinecraftVersion;
use sculith_world::chunk::ChunkData;
use sculith_world::chunk::format::LightContainer;
use sculith_world::chunk::palette::NetworkPalette;
use std::io::Write;

/// Serializes chunk data for Minecraft 1.18+ through 26.2+.
pub fn write_chunk_data(
    chunk: &ChunkData,
    write: impl Write,
    version: &JavaMinecraftVersion,
) -> Result<(), WritingError> {
    write_chunk_data_with_content(chunk, write, *version, None)
}

// Initial columns carry the same public previews as live block actor packets.
// Worldless callers cannot assume any optional entity or item is installed.
#[expect(clippy::too_many_lines)]
pub(crate) fn write_chunk_data_with_content(
    chunk: &ChunkData,
    mut write: impl Write,
    version: JavaMinecraftVersion,
    content: Option<&crate::content::Content>,
) -> Result<(), WritingError> {
    write.write_i32_be(chunk.x)?;
    write.write_i32_be(chunk.z)?;

    let heightmaps = chunk
        .heightmap
        .lock()
        .map_err(|_| WritingError::Message("heightmap lock poisoned".into()))?;
    if version >= JavaMinecraftVersion::V_1_21_5 {
        write.write_var_int(&VarInt(3))?; // Map size

        let mut write_heightmap = |index: i32, data: &[i64]| -> Result<(), WritingError> {
            write.write_var_int(&VarInt(index))?;
            write.write_var_int(&VarInt(data.len() as i32))?;
            for val in data {
                write.write_i64_be(*val)?;
            }
            Ok(())
        };

        write_heightmap(1, heightmaps.world_surface.as_deref().unwrap_or(&[0; 37]))?;
        write_heightmap(4, heightmaps.motion_blocking.as_deref().unwrap_or(&[0; 37]))?;
        write_heightmap(
            5,
            heightmaps
                .motion_blocking_no_leaves
                .as_deref()
                .unwrap_or(&[0; 37]),
        )?;
    } else {
        let mut comp = sculith_nbt::compound::NbtCompound::new();
        if let Some(ref ws) = heightmaps.world_surface {
            comp.put(
                "WORLD_SURFACE",
                sculith_nbt::tag::NbtTag::LongArray(ws.to_vec()),
            );
        }
        if let Some(ref mb) = heightmaps.motion_blocking {
            comp.put(
                "MOTION_BLOCKING",
                sculith_nbt::tag::NbtTag::LongArray(mb.to_vec()),
            );
        }
        if let Some(ref mbnl) = heightmaps.motion_blocking_no_leaves {
            comp.put(
                "MOTION_BLOCKING_NO_LEAVES",
                sculith_nbt::tag::NbtTag::LongArray(mbnl.to_vec()),
            );
        }
        write_compound_nbt(&mut write, &comp, version)?;
    }
    drop(heightmaps);

    {
        let mut blocks_and_biomes_buf = Vec::new();
        let block_sections = chunk
            .section
            .block_sections
            .read()
            .map_err(|_| WritingError::Message("block_sections read lock poisoned".into()))?;
        let biome_sections = chunk
            .section
            .biome_sections
            .read()
            .map_err(|_| WritingError::Message("biome_sections read lock poisoned".into()))?;

        let mut zero_bytes_count = 0;

        for (block_palette, biome_palette) in block_sections.iter().zip(biome_sections.iter()) {
            let non_empty_block_count = block_palette.non_air_block_count() as i16;
            blocks_and_biomes_buf.write_i16_be(non_empty_block_count)?;
            if version >= JavaMinecraftVersion::V_26_1 {
                // New in 26.1, fluid count
                let liquid_count = block_palette.liquid_block_count() as i16;
                blocks_and_biomes_buf.write_i16_be(liquid_count)?;
            }

            let block_network = block_palette.convert_java_network(version);
            blocks_and_biomes_buf.write_u8(block_network.bits_per_entry)?;

            match block_network.palette {
                NetworkPalette::Single(registry_id) => {
                    blocks_and_biomes_buf.write_var_int(&registry_id.into())?;
                }
                NetworkPalette::Indirect(palette) => {
                    blocks_and_biomes_buf.write_var_int(&palette.len().try_into().map_err(
                        |_| {
                            WritingError::Message(format!(
                                "{} is not representable as a VarInt!",
                                palette.len()
                            ))
                        },
                    )?)?;
                    for registry_id in palette {
                        blocks_and_biomes_buf.write_var_int(&registry_id.into())?;
                    }
                }
                NetworkPalette::Direct => {}
            }

            if version <= JavaMinecraftVersion::V_1_21_4 {
                blocks_and_biomes_buf.write_list(&block_network.packed_data, |buf, &packed| {
                    buf.write_i64_be(packed)
                })?;
            } else {
                for packed in &block_network.packed_data {
                    blocks_and_biomes_buf.write_i64_be(*packed)?;
                }
            }

            let biome_network = biome_palette.convert_network();
            blocks_and_biomes_buf.write_u8(biome_network.bits_per_entry)?;

            match biome_network.palette {
                NetworkPalette::Single(registry_id) => {
                    blocks_and_biomes_buf.write_var_int(&registry_id.into())?;
                }
                NetworkPalette::Indirect(palette) => {
                    blocks_and_biomes_buf.write_var_int(&palette.len().try_into().map_err(
                        |_| {
                            WritingError::Message(format!(
                                "{} is not representable as a VarInt!",
                                palette.len()
                            ))
                        },
                    )?)?;
                    for registry_id in palette {
                        blocks_and_biomes_buf.write_var_int(&registry_id.into())?;
                    }
                }
                NetworkPalette::Direct => {}
            }

            if version <= JavaMinecraftVersion::V_1_21_4 {
                blocks_and_biomes_buf.write_list(&biome_network.packed_data, |buf, &packed| {
                    buf.write_i64_be(packed)
                })?;
            } else {
                for packed in &biome_network.packed_data {
                    blocks_and_biomes_buf.write_i64_be(*packed)?;
                }
            }

            if version == JavaMinecraftVersion::V_1_21_5 {
                let block_storage_len = block_network.packed_data.len() as i32;
                let biome_storage_len = biome_network.packed_data.len() as i32;
                zero_bytes_count += VarInt(block_storage_len).written_size()
                    + VarInt(biome_storage_len).written_size();
            }
        }

        if version == JavaMinecraftVersion::V_1_21_5 && zero_bytes_count > 0 {
            blocks_and_biomes_buf.resize(blocks_and_biomes_buf.len() + zero_bytes_count, 0);
        }

        write.write_var_int(&blocks_and_biomes_buf.len().try_into().map_err(|_| {
            WritingError::Message(format!(
                "{} is not representable as a VarInt!",
                blocks_and_biomes_buf.len()
            ))
        })?)?;
        write.write_slice(&blocks_and_biomes_buf)?;
    };

    let block_entities = chunk
        .pending_block_entities
        .lock()
        .map_err(|_| WritingError::Message("block_entities lock poisoned".into()))?;
    write.write_var_int(&VarInt(block_entities.len() as i32))?;
    for (pos, nbt) in block_entities.iter() {
        let local_xz = ((get_local_cord(pos.0.x) & 0xF) << 4) | (get_local_cord(pos.0.z) & 0xF);

        write.write_u8(local_xz as u8)?;
        write.write_i16_be(pos.0.y as i16)?;

        let id = nbt.get_string("id").map_or(0, |id_str| {
            let name = id_str.split(':').next_back().unwrap_or(id_str);
            sculith_data::block_properties::BLOCK_ENTITY_TYPES
                .iter()
                .position(|&n| n == name)
                .unwrap_or(0)
        });
        write.write_var_int(&VarInt(id as i32))?;

        let mut client_nbt = match nbt.get_string("id") {
            Some(BrushableBlockBlockEntity::ID | "brushable_block") => {
                BrushableBlockBlockEntity::public_nbt(nbt)
            }
            Some(TrialSpawnerBlockEntity::ID | "trial_spawner") => {
                TrialSpawnerBlockEntity::public_nbt(nbt, content)
            }
            Some(VaultBlockEntity::ID | "vault") => VaultBlockEntity::public_nbt(nbt, content),
            _ => nbt.clone(),
        };
        client_nbt.child_tags.remove("id");
        client_nbt.child_tags.remove("x");
        client_nbt.child_tags.remove("y");
        client_nbt.child_tags.remove("z");
        client_nbt.child_tags.remove("LootTable");
        client_nbt.child_tags.remove("LootTableSeed");
        client_nbt.child_tags.remove(REPEAT_COUNTDOWN_TAG);
        client_nbt.child_tags.remove(PENDING_COMMANDS_TAG);
        client_nbt.child_tags.remove(BLOCK_ENTITY_CUSTOM_DATA_TAG);
        client_nbt.child_tags.remove("PumpkinCustomData");
        client_nbt.child_tags.remove("BukkitValues");
        write_compound_nbt(&mut write, &client_nbt, version)?;
    }

    {
        // Light masks include sections from -1 (below world) to num_sections (above world)
        // This means we need to account for 2 extra sections in the bitset
        let light_engine = chunk
            .light_engine
            .lock()
            .map_err(|_| WritingError::Message("light_engine lock poisoned".into()))?;
        let num_sections = light_engine.sky_light.len();

        let mut sky_light_empty_mask = 0u64;
        let mut block_light_empty_mask = 0u64;
        let mut sky_light_mask = 0u64;
        let mut block_light_mask = 0u64;

        // Bit 0 represents the section below the world (always empty)
        sky_light_empty_mask |= 1 << 0;
        block_light_empty_mask |= 1 << 0;

        // Bits 1..=num_sections represent the actual world sections
        for section_index in 0..num_sections {
            let bit_index = section_index + 1; // Offset by 1 for the below-world section

            if let LightContainer::Full(_) = &light_engine.sky_light[section_index] {
                sky_light_mask |= 1 << bit_index;
            } else {
                sky_light_empty_mask |= 1 << bit_index;
            }

            if let LightContainer::Full(_) = &light_engine.block_light[section_index] {
                block_light_mask |= 1 << bit_index;
            } else {
                block_light_empty_mask |= 1 << bit_index;
            }
        }

        // Bit num_sections+1 represents the section above the world (always empty)
        sky_light_empty_mask |= 1 << (num_sections + 1);
        block_light_empty_mask |= 1 << (num_sections + 1);

        // Trust edges (1.18 - 1.19.4; removed in 1.20)
        if version < JavaMinecraftVersion::V_1_20 {
            write.write_bool(true)?;
        }

        for mask in [
            sky_light_mask,
            block_light_mask,
            sky_light_empty_mask,
            block_light_empty_mask,
        ] {
            BitSet::encode_word_with_version(mask, &mut write, &version)?;
        }

        let light_data_size: VarInt = VarInt(LightContainer::ARRAY_SIZE as i32);

        // Write Sky Light arrays
        write.write_var_int(&VarInt(sky_light_mask.count_ones() as i32))?;
        for section_index in 0..num_sections {
            if let LightContainer::Full(data) = &light_engine.sky_light[section_index] {
                write.write_var_int(&light_data_size)?;
                write.write_slice(data.as_ref())?;
            }
        }

        // Write Block Light arrays
        write.write_var_int(&VarInt(block_light_mask.count_ones() as i32))?;
        for section_index in 0..num_sections {
            if let LightContainer::Full(data) = &light_engine.block_light[section_index] {
                write.write_var_int(&light_data_size)?;
                write.write_slice(data.as_ref())?;
            }
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use sculith_world::chunk::{ChunkLight, ChunkSections};

    #[test]
    fn chunk_light_masks_precede_the_matching_arrays() -> Result<(), WritingError> {
        check_light_payload(0xa5, 0x17)?;
        check_light_payload(0xff, 0x00)
    }

    fn check_light_payload(sky: u8, block: u8) -> Result<(), WritingError> {
        let mut chunk = ChunkData::empty(0, 0);
        chunk.section = ChunkSections::new(2, 0);
        let section = |fill| LightContainer::new(vec![fill; LightContainer::ARRAY_SIZE].into());
        let light_engine = chunk
            .light_engine
            .get_mut()
            .map_err(|_| WritingError::Message("light engine lock poisoned".into()))?;
        *light_engine = ChunkLight {
            sky_light: Box::new([section(sky), LightContainer::Empty(0)]),
            block_light: Box::new([LightContainer::Empty(0), section(block)]),
        };

        let long_masks = [2u64, 4, 13, 11]
            .into_iter()
            .flat_map(|mask| std::iter::once(1).chain(mask.to_be_bytes()))
            .collect::<Vec<_>>();
        for (version, mut expected) in [
            (JavaMinecraftVersion::V_26_2, long_masks),
            (JavaMinecraftVersion::V_26_3, vec![1, 2, 1, 4, 1, 13, 1, 11]),
        ] {
            for fill in [sky, block] {
                expected.extend_from_slice(&[1, 0x80, 0x10]);
                expected.extend(std::iter::repeat_n(fill, LightContainer::ARRAY_SIZE));
            }
            let mut packet = Vec::new();
            write_chunk_data(&chunk, &mut packet, &version)?;
            assert!(
                packet.ends_with(&expected),
                "incorrect light data for {version:?}"
            );
        }
        Ok(())
    }
}

#[cfg(test)]
mod chamber_actor;
