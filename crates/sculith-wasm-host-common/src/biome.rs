//! The 0.1 and 0.2 bindings have distinct Rust types but the same frozen WIT enum.

/// Define both directions against named variants. Registry order and numeric
/// biome IDs can then change independently of an already compiled plugin.
#[macro_export]
macro_rules! legacy_biome_conversions {
    ($wit:ty, $encode:ident, $decode:ident $(,)?) => {
        $crate::legacy_biome_conversions! {
            @variants $wit, $encode, $decode;
            Badlands => BADLANDS,
            BambooJungle => BAMBOO_JUNGLE,
            BasaltDeltas => BASALT_DELTAS,
            Beach => BEACH,
            BirchForest => BIRCH_FOREST,
            CherryGrove => CHERRY_GROVE,
            ColdOcean => COLD_OCEAN,
            CrimsonForest => CRIMSON_FOREST,
            DappledForest => DAPPLED_FOREST,
            DarkForest => DARK_FOREST,
            DeepColdOcean => DEEP_COLD_OCEAN,
            DeepDark => DEEP_DARK,
            DeepFrozenOcean => DEEP_FROZEN_OCEAN,
            DeepLukewarmOcean => DEEP_LUKEWARM_OCEAN,
            DeepOcean => DEEP_OCEAN,
            Desert => DESERT,
            DripstoneCaves => DRIPSTONE_CAVES,
            EndBarrens => END_BARRENS,
            EndHighlands => END_HIGHLANDS,
            EndMidlands => END_MIDLANDS,
            ErodedBadlands => ERODED_BADLANDS,
            FlowerForest => FLOWER_FOREST,
            Forest => FOREST,
            FrozenOcean => FROZEN_OCEAN,
            FrozenPeaks => FROZEN_PEAKS,
            FrozenRiver => FROZEN_RIVER,
            Grove => GROVE,
            IceSpikes => ICE_SPIKES,
            JaggedPeaks => JAGGED_PEAKS,
            Jungle => JUNGLE,
            LukewarmOcean => LUKEWARM_OCEAN,
            LushCaves => LUSH_CAVES,
            MangroveSwamp => MANGROVE_SWAMP,
            Meadow => MEADOW,
            MushroomFields => MUSHROOM_FIELDS,
            NetherWastes => NETHER_WASTES,
            Ocean => OCEAN,
            OldGrowthBirchForest => OLD_GROWTH_BIRCH_FOREST,
            OldGrowthPineTaiga => OLD_GROWTH_PINE_TAIGA,
            OldGrowthSpruceTaiga => OLD_GROWTH_SPRUCE_TAIGA,
            PaleGarden => PALE_GARDEN,
            Plains => PLAINS,
            River => RIVER,
            Savanna => SAVANNA,
            SavannaPlateau => SAVANNA_PLATEAU,
            SmallEndIslands => SMALL_END_ISLANDS,
            SnowyBeach => SNOWY_BEACH,
            SnowyPlains => SNOWY_PLAINS,
            SnowySlopes => SNOWY_SLOPES,
            SnowyTaiga => SNOWY_TAIGA,
            SoulSandValley => SOUL_SAND_VALLEY,
            SparseJungle => SPARSE_JUNGLE,
            StonyPeaks => STONY_PEAKS,
            StonyShore => STONY_SHORE,
            SulfurCaves => SULFUR_CAVES,
            SunflowerPlains => SUNFLOWER_PLAINS,
            Swamp => SWAMP,
            Taiga => TAIGA,
            TheEnd => THE_END,
            TheVoid => THE_VOID,
            WarmOcean => WARM_OCEAN,
            WarpedForest => WARPED_FOREST,
            WindsweptForest => WINDSWEPT_FOREST,
            WindsweptGravellyHills => WINDSWEPT_GRAVELLY_HILLS,
            WindsweptHills => WINDSWEPT_HILLS,
            WindsweptSavanna => WINDSWEPT_SAVANNA,
            WoodedBadlands => WOODED_BADLANDS,
        }
    };
    (@variants $wit:ty, $encode:ident, $decode:ident; $($variant:ident => $key:ident,)+) => {
        pub(crate) fn $encode(biome: &::sculith_data::biome::Biome) -> ::wasmtime::Result<$wit> {
            type Wit = $wit;
            $(const $key: &str = ::sculith_data::biome::Biome::$key.registry_id;)+

            let name = biome.registry_id.strip_prefix("minecraft:").unwrap_or(biome.registry_id);
            // Ice caves have no discriminant in either of these interfaces.
            if name == "ice_caves" {
                return Ok(Wit::FrozenOcean);
            }
            match name {
                $($key => Ok(Wit::$variant),)+
                _ => Err(::wasmtime::Error::msg(format!("Unknown biome: {}", biome.registry_id))),
            }
        }

        pub(crate) const fn $decode(biome: $wit) -> &'static ::sculith_data::biome::Biome {
            type Wit = $wit;
            match biome {
                $(Wit::$variant => &::sculith_data::biome::Biome::$key,)+
            }
        }
    };
}

impl crate::state::ChunkBuffer {
    /// Write a biome to a generation buffer. Validate the block height before
    /// converting to quart coordinates so the first cell never spans below `min_y`.
    pub fn set_biome(&self, x: u8, y: i32, z: u8, biome: &sculith_data::biome::Biome) {
        if x >= 16 || z >= 16 {
            return;
        }
        let mut proto = self
            .proto_chunk
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(y) = y
            .checked_sub(i32::from(proto.bottom_y()))
            .filter(|relative| (0..i32::from(proto.height())).contains(relative))
        else {
            return;
        };
        let index =
            proto.local_biome_pos_to_biome_index(i32::from(x) >> 2, y >> 2, i32::from(z) >> 2);
        if let Some(cell) = proto.flat_biome_map.get_mut(index) {
            *cell = biome.id;
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::state::ChunkBuffer;
    use sculith_data::{biome::Biome, dimension::Dimension};
    use sculith_util::world_seed::Seed;
    use sculith_world::{
        ProtoChunk,
        generation::generator::{WorldGenerator, flat::FlatGenerator},
    };
    use std::sync::{Arc, Mutex, PoisonError};

    #[test]
    fn chunk_buffer_checks_block_height_before_converting_to_quarts() {
        let generator = WorldGenerator::Flat(Box::new(FlatGenerator::new(
            Seed(0),
            Dimension::OVERWORLD,
            Vec::new(),
            "minecraft:plains".to_owned(),
        )));
        let proto = ProtoChunk::new(0, 0, &generator);
        let bottom = i32::from(proto.bottom_y());
        let top = bottom + i32::from(proto.height());
        let buffer = ChunkBuffer {
            x: 0,
            z: 0,
            min_y: bottom,
            height: u32::from(proto.height()),
            proto_chunk: Arc::new(Mutex::new(proto)),
        };
        for y in [i32::MIN, bottom - 3, bottom - 2, bottom - 1, top, i32::MAX] {
            buffer.set_biome(0, y, 0, &Biome::DESERT);
        }
        buffer.set_biome(16, bottom, 0, &Biome::DESERT);
        buffer.set_biome(0, bottom, 16, &Biome::DESERT);
        {
            let proto = buffer
                .proto_chunk
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            assert!(
                proto
                    .flat_biome_map
                    .iter()
                    .all(|&cell| cell == Biome::PLAINS.id)
            );
        }

        buffer.set_biome(0, bottom, 0, &Biome::DESERT);
        buffer.set_biome(15, top - 1, 15, &Biome::FROZEN_OCEAN);
        let proto = buffer
            .proto_chunk
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        assert_eq!(proto.flat_biome_map.first(), Some(&Biome::DESERT.id));
        assert_eq!(proto.flat_biome_map.last(), Some(&Biome::FROZEN_OCEAN.id));
    }
}
