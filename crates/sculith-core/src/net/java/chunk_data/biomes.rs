use sculith_data::{biome::Biome, registry::Registry};
use sculith_protocol::{
    codec::var_int::VarInt,
    ser::{NetworkWriteExt, WritingError},
};
use sculith_util::{encompassing_bits, version::JavaMinecraftVersion};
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

    pub(super) fn write(
        self,
        palette: &BiomePalette,
        buf: &mut Vec<u8>,
        version: JavaMinecraftVersion,
    ) -> Result<usize, WritingError> {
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
