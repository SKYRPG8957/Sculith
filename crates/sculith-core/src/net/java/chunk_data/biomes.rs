use sculith_data::{biome::Biome, registry::Registry};
use sculith_protocol::{
    codec::var_int::VarInt,
    ser::{NetworkWriteExt, WritingError},
};
use sculith_util::{encompassing_bits, version::JavaMinecraftVersion};
use sculith_world::chunk::biome::BiomeSection;
use sculith_world::chunk::palette::{BiomePalette, NetworkPalette, NetworkSerialization};

#[cfg(test)]
mod tests;

/// The 26.3 entries have stable IDs. Ice Caves follows the pack entries
/// advertised at login, which may differ across sessions after a reload.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct BiomeRegistry {
    pub(in crate::net::java) ice_caves_id: i32,
    pub(in crate::net::java) direct_bits: u8,
}

impl BiomeRegistry {
    pub(crate) const fn vanilla(version: JavaMinecraftVersion) -> Self {
        Self {
            ice_caves_id: if version.uses_26_4_layout() {
                Biome::ICE_CAVES.id as i32
            } else {
                Biome::FROZEN_OCEAN.id as i32
            },
            direct_bits: BiomePalette::DIRECT_BITS,
        }
    }

    pub(in crate::net::java) fn from_synced(
        version: JavaMinecraftVersion,
        registries: &[Registry],
    ) -> Self {
        let Some(biomes) = registries
            .iter()
            .find(|reg| reg.registry_id == "minecraft:worldgen/biome")
        else {
            return Self::vanilla(JavaMinecraftVersion::V_26_3);
        };
        let entries = &biomes.registry_entries;
        let ice_caves_id = if version.uses_26_4_layout() {
            entries
                .iter()
                .position(|entry| entry.entry_id == "minecraft:ice_caves")
                .and_then(|id| i32::try_from(id).ok())
                .unwrap_or(i32::from(Biome::FROZEN_OCEAN.id))
        } else {
            i32::from(Biome::FROZEN_OCEAN.id)
        };
        Self {
            ice_caves_id,
            direct_bits: encompassing_bits(entries.len().max(1)).max(BiomePalette::DIRECT_BITS),
        }
    }

    pub(super) fn write_section(
        self,
        section: &BiomeSection,
        buf: &mut Vec<u8>,
        version: JavaMinecraftVersion,
    ) -> Result<usize, WritingError> {
        if version.uses_26_4_layout()
            && let BiomeSection::Detailed(data) = section
        {
            let (ids, map) = data.remap(|id| self.wire_id(id));
            if let [id] = ids.as_slice() {
                buf.write_u8(0)?;
                buf.write_var_int(&VarInt(*id))?;
                return Ok(0);
            }
            let bits = encompassing_bits(ids.len());
            buf.write_u8(bits)?;
            buf.write_var_int(&VarInt(ids.len() as i32))?;
            for id in ids {
                buf.write_var_int(&VarInt(id))?;
            }
            let bits = usize::from(bits);
            let words = data.ids().chunks(64 / bits);
            let count = words.len();
            buf.reserve(count * 8);
            for cells in words {
                let packed = cells.iter().rev().fold(0u64, |word, &id| {
                    (word << bits) | u64::from(map[usize::from(id)])
                });
                buf.extend_from_slice(&packed.to_be_bytes());
            }
            return Ok(count);
        }
        self.write(section.quarts(), buf, version)
    }

    fn wire_id(self, raw: u8) -> i32 {
        if raw == Biome::ICE_CAVES.id {
            self.ice_caves_id
        } else {
            i32::from(raw)
        }
    }

    pub(super) fn write(
        self,
        palette: &BiomePalette,
        buf: &mut Vec<u8>,
        version: JavaMinecraftVersion,
    ) -> Result<usize, WritingError> {
        if version.uses_26_4_layout() && matches!(palette, BiomePalette::Heterogeneous(_)) {
            return self.write_block_biomes(palette, buf);
        }
        // Standard connections and unaffected legacy sections keep the raw encoder.
        if self.direct_bits == BiomePalette::DIRECT_BITS
            && (self.ice_caves_id == i32::from(Biome::ICE_CAVES.id)
                || !palette.contains_matching(|id| id == Biome::ICE_CAVES.id))
        {
            return write_palette(palette.convert_network(), buf, version);
        }
        write_palette(
            palette.convert_java_network(self.ice_caves_id, self.direct_bits),
            buf,
            version,
        )
    }

    // Java 26.4 separates the 4³ noise grid from the 16³ displayed biome grid.
    // Both terrain and biome-only updates carry the latter. A section projected
    // from 64 cells always fits the new indirect palette (up to 256 entries).
    fn write_block_biomes(
        self,
        palette: &BiomePalette,
        buf: &mut Vec<u8>,
    ) -> Result<usize, WritingError> {
        let mut entries = [0; BiomePalette::VOLUME];
        let mut indices = [0; BiomePalette::VOLUME];
        let mut count = 0;
        for (index, raw) in indices.iter_mut().zip(palette.iter()) {
            let id = self.wire_id(raw);
            let slot = entries[..count]
                .iter()
                .position(|&entry| entry == id)
                .unwrap_or_else(|| {
                    entries[count] = id;
                    count += 1;
                    count - 1
                });
            *index = slot as u8;
        }
        if count == 1 {
            buf.write_u8(0)?;
            buf.write_var_int(&VarInt(entries[0]))?;
            return Ok(0);
        }
        let bits = encompassing_bits(count);
        buf.write_u8(bits)?;
        buf.write_var_int(&VarInt(count as i32))?;
        for &id in &entries[..count] {
            buf.write_var_int(&VarInt(id))?;
        }
        Ok(write_block_indices(&indices, usize::from(bits), buf))
    }
}

fn write_block_indices(
    indices: &[u8; BiomePalette::VOLUME],
    bits: usize,
    buf: &mut Vec<u8>,
) -> usize {
    const VOLUME: usize = 16 * 16 * 16;
    let per_word = 64 / bits;
    let words = VOLUME.div_ceil(per_word);
    buf.reserve(words * 8);
    if bits.is_power_of_two() {
        // At 1, 2 or 4 bits, whole rows fit in a word. Each row repeats
        // four times along Z, and each group of rows four times along Y.
        let repeat = 1 | (1 << bits) | (1 << (bits * 2)) | (1 << (bits * 3));
        for layer in indices.as_chunks::<16>().0 {
            let begin = buf.len();
            for row in layer.as_chunks::<4>().0 {
                let mut word = row.iter().rev().fold(0u64, |word, &index| {
                    (word << (bits * 4)) | (u64::from(index) * repeat)
                });
                let mut filled = 16 * bits;
                while filled < 64 {
                    word |= word << filled;
                    filled *= 2;
                }
                for _ in 0..bits {
                    buf.extend_from_slice(&word.to_be_bytes());
                }
            }
            buf.extend_from_within(begin..);
            buf.extend_from_within(begin..);
        }
    } else {
        // Packed entries may not cross a long, even when a run of four
        // identical blocks straddles the padding.
        for start in (0..VOLUME).step_by(per_word) {
            let mut word = 0u64;
            for i in (start..(start + per_word).min(VOLUME)).rev() {
                let x = i % 16;
                let z = i / 16 % 16;
                let y = i / 256;
                let cell = (y / 4) * 16 + (z / 4) * 4 + x / 4;
                word = (word << bits) | u64::from(indices[cell]);
            }
            buf.extend_from_slice(&word.to_be_bytes());
        }
    }
    words
}

fn write_palette<T: Into<VarInt>>(
    network: NetworkSerialization<T>,
    buf: &mut Vec<u8>,
    version: JavaMinecraftVersion,
) -> Result<usize, WritingError> {
    buf.write_u8(network.bits_per_entry)?;
    match network.palette {
        NetworkPalette::Single(id) => buf.write_var_int(&id.into())?,
        NetworkPalette::Indirect(entries) => {
            let count = VarInt::try_from(entries.len())
                .map_err(|_| WritingError::Message("biome palette too large".into()))?;
            buf.write_var_int(&count)?;
            for id in entries {
                buf.write_var_int(&id.into())?;
            }
        }
        NetworkPalette::Direct => {}
    }
    if version <= JavaMinecraftVersion::V_1_21_4 {
        buf.write_list(&network.packed_data, |buf, &packed| {
            buf.write_i64_be(packed)
        })?;
    } else {
        for &packed in &network.packed_data {
            buf.write_i64_be(packed)?;
        }
    }
    Ok(network.packed_data.len())
}
