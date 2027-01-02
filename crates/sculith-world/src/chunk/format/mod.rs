use std::{
    borrow::Cow,
    path::PathBuf,
    str::FromStr,
    sync::atomic::{AtomicBool, AtomicU64, Ordering},
};

use bytes::{Buf, BufMut, Bytes};
use rustc_hash::FxHashMap;
use sculith_data::{Block, BlockId, BlockStateId, chunk::ChunkStatus, fluid::Fluid};
use sculith_nbt::compound::NbtCompound;
use sculith_util::resource_location::{FromResourceLocation, ResourceLocation, ToResourceLocation};

use crate::{
    chunk::{
        ChunkEntityData, ChunkReadingError, ChunkSerializingError,
        format::anvil::{SingleChunkDataSerializer, WORLD_DATA_VERSION},
        io::{Dirtiable, file_manager::PathFromLevelFolder},
    },
    generation::section_coords,
    level::LevelFolder,
    tick::{ScheduledTick, TickPriority, scheduler::ChunkTickScheduler},
};
use sculith_util::math::position::BlockPos;
use sculith_util::math::vector2::Vector2;

use super::{
    ChunkData, ChunkHeightmaps, ChunkLight, ChunkParsingError, ChunkSections, TerrainStep,
    deferred_fluid::DATA_KEY as DEFERRED_FLUID_DATA_KEY,
    palette::{BiomePalette, BlockPalette},
};
pub mod anvil;
mod header_journal;
pub mod linear;
pub mod pump;

// Java 26.4 saves the lowercase key. Older worlds and prior Sculith
// releases wrote the legacy capitalized spelling.
fn status_name(root: &NbtCompound) -> &str {
    root.get_string("status")
        .or_else(|| root.get_string("Status"))
        .unwrap_or("minecraft:empty")
}

pub(super) fn stored_chunk_status(root: &NbtCompound) -> ChunkStatus {
    match status_name(root) {
        "minecraft:structure_starts" => ChunkStatus::StructureStarts,
        "minecraft:structure_references" => ChunkStatus::StructureReferences,
        "minecraft:biomes" => ChunkStatus::Biomes,
        "minecraft:terrain" | "minecraft:noise" | "minecraft:surface" | "minecraft:carvers" => {
            ChunkStatus::Terrain
        }
        "minecraft:features" => ChunkStatus::Features,
        "minecraft:initialize_light" => ChunkStatus::InitializeLight,
        "minecraft:light" => ChunkStatus::Light,
        "minecraft:spawn" => ChunkStatus::Spawn,
        "minecraft:full" => ChunkStatus::Full,
        _ => ChunkStatus::Empty,
    }
}

pub(super) fn region_or_journal_exists(path: &std::path::Path) -> std::io::Result<bool> {
    Ok(path.try_exists()? || header_journal::path(path).try_exists()?)
}

const CUSTOM_DATA_TAG: &str = "SculithCustomData";
const PUMP_STRUCTURES: u8 = 1 << 5;
// Pump v1 kept the two high bits clear. Keep status 4 and the offsets of all
// following fields so existing readers can still decode these columns.
const PUMP_TERRAIN_SHIFT: u32 = 6;
const TERRAIN_STEP_TAG: &str = "SculithTerrainStep";

impl TerrainStep {
    fn decode(value: i32) -> Result<Self, ChunkParsingError> {
        match value {
            0 => Ok(Self::Noise),
            1 => Ok(Self::Surface),
            2 => Ok(Self::Carvers),
            _ => Err(ChunkParsingError::ErrorDeserializingChunk(format!(
                "Unsupported terrain step {value}"
            ))),
        }
    }

    fn from_anvil(root: &NbtCompound) -> Result<Self, ChunkParsingError> {
        match status_name(root) {
            "minecraft:surface" => Ok(Self::Surface),
            "minecraft:carvers" => Ok(Self::Carvers),
            "minecraft:terrain" if root.has(TERRAIN_STEP_TAG) => {
                let value = root.get_int(TERRAIN_STEP_TAG).ok_or_else(|| {
                    ChunkParsingError::ErrorDeserializingChunk("Invalid terrain step".into())
                })?;
                Self::decode(value)
            }
            // Older Sculith saves cannot tell whether surface work finished.
            // Skipping it on a noise-only column would leave raw stone exposed.
            _ => Ok(Self::Noise),
        }
    }
}

// Pump columns may carry two independent length-prefixed compounds. Bound
// each decoder to its own field so a bad length cannot consume the next one.
fn read_pump_compound(buf: &mut &[u8]) -> Result<NbtCompound, ChunkParsingError> {
    if buf.remaining() < 4 {
        return Err(ChunkParsingError::ErrorDeserializingChunk(
            "Missing Pump compound length".into(),
        ));
    }
    let len = buf.get_u32() as usize;
    let data = buf.get(..len).ok_or_else(|| {
        ChunkParsingError::ErrorDeserializingChunk("Truncated Pump compound".into())
    })?;
    let mut cursor = std::io::Cursor::new(data);
    let mut reader = sculith_nbt::deserializer::NbtReadHelperJava::new(&mut cursor);
    let nbt = sculith_nbt::Nbt::read_unnamed(&mut reader)
        .map_err(|e| ChunkParsingError::ErrorDeserializingChunk(e.to_string()))?;
    buf.advance(len);
    Ok(nbt.root_tag)
}
pub(super) const MAX_PUMP_SECTIONS: usize = 256;

impl SingleChunkDataSerializer for ChunkData {
    #[inline]
    fn from_bytes(bytes: &Bytes, pos: Vector2<i32>) -> Result<Self, ChunkReadingError> {
        Self::internal_from_bytes(bytes, pos).map_err(ChunkReadingError::ParsingError)
    }

    #[inline]
    fn to_bytes(&self) -> Result<Bytes, ChunkSerializingError> {
        Ok(self.internal_to_bytes())
    }

    #[inline]
    fn to_pump_bytes(&self) -> Result<Bytes, ChunkSerializingError> {
        Ok(self.internal_to_pump_bytes())
    }

    #[inline]
    fn position(&self) -> (i32, i32) {
        (self.x, self.z)
    }
}

impl PathFromLevelFolder for ChunkData {
    #[inline]
    fn file_path(folder: &LevelFolder, file_name: &str) -> PathBuf {
        folder.region_folder.join(file_name)
    }
}

impl Dirtiable for ChunkData {
    #[inline]
    fn mark_dirty(&self, flag: bool) {
        self.dirty.store(flag, Ordering::Relaxed);
    }

    #[inline]
    fn is_dirty(&self) -> bool {
        self.dirty.load(Ordering::Relaxed)
    }
}

/// The section stores `Y` as a byte, short, int or long depending on who wrote
/// the file. The datafixer writes ints. Reading only bytes would map every int
/// section to `Y = 0`, and they would overwrite each other.
fn section_y(section: &NbtCompound) -> i32 {
    use sculith_nbt::tag::NbtTag;

    match section.get("Y") {
        Some(NbtTag::Byte(value)) => i32::from(*value),
        Some(NbtTag::Short(value)) => i32::from(*value),
        Some(NbtTag::Int(value)) => *value,
        Some(NbtTag::Long(value)) => i32::try_from(*value).unwrap_or(0),
        _ => 0,
    }
}

/// What vanilla does when `yPos` is missing, for example after it upgrades a
/// world in place: the lowest section that stores biomes, and never above 0.
/// That gives `-4` in the Overworld and `0` in the Nether and End, which are
/// the section minimums of those dimensions.
fn lowest_biome_section_y(root_tag: &NbtCompound) -> Option<i32> {
    let sections = root_tag.get_list("sections")?;
    sections
        .iter()
        .filter_map(|tag| match tag {
            sculith_nbt::tag::NbtTag::Compound(compound) if compound.has("biomes") => {
                Some(section_y(compound))
            }
            _ => None,
        })
        .min()
        .map(|y| y.min(0))
}

// Java's MoveNoiseBiomesFix separated the 4³ noise samples from the 16³
// block biomes. Only a uniform section can round-trip through either layout.
const BLOCK_BIOMES_DATA_VERSION: i32 = 5116;

fn check_biome_storage(section: &NbtCompound, block_biomes: bool) -> Result<(), ChunkParsingError> {
    use sculith_nbt::tag::NbtTag;

    let invalid = |reason: &str| {
        ChunkParsingError::ErrorDeserializingChunk(format!(
            "Unsupported biome storage at section Y={}: {reason}",
            section_y(section)
        ))
    };
    if section.has("noise_biomes") {
        return Err(invalid("separate noise_biomes"));
    }
    let Some(biomes) = section.get_compound("biomes") else {
        if section.has("biomes") || (block_biomes && section.has("block_states")) {
            return Err(invalid("missing or invalid biome container"));
        }
        // Light-only sections have no biome data.
        return Ok(());
    };
    let entries = match biomes.get("palette") {
        Some(NbtTag::List(values)) => values.len(),
        Some(NbtTag::ByteArray(values)) => values.len(),
        Some(NbtTag::IntArray(values)) => values.len(),
        _ => return Err(invalid("missing or invalid palette")),
    };
    if !(1..=BiomePalette::VOLUME).contains(&entries) {
        return Err(invalid("palette does not fit a quart section"));
    }
    if block_biomes {
        let Some([NbtTag::String(name)]) = biomes.get_list("palette") else {
            return Err(invalid("block-resolution biome palette"));
        };
        if sculith_data::biome::Biome::from_name(name.strip_prefix("minecraft:").unwrap_or(name))
            .is_none()
        {
            return Err(invalid("unknown biome"));
        }
    }

    // A region may contain chunks with missing or stale DataVersion tags.
    // The quart decoder would silently discard any remaining packed words.
    let words = match biomes.get("data") {
        None => 0,
        Some(NbtTag::LongArray(data)) => data.len(),
        _ => return Err(invalid("invalid packed biome data")),
    };
    let expected = if entries == 1 {
        0
    } else {
        let bits = usize::from(sculith_util::encompassing_bits(entries));
        BiomePalette::VOLUME.div_ceil(u64::BITS as usize / bits)
    };
    if words != expected {
        return Err(invalid("packed data does not fit a quart section"));
    }
    Ok(())
}

fn extract_u16_array(tag: &sculith_nbt::tag::NbtTag) -> Option<Box<[BlockStateId]>> {
    match tag {
        sculith_nbt::tag::NbtTag::IntArray(arr) => Some(
            arr.iter()
                .map(|&x| BlockStateId::new_or_air(x as u16))
                .collect(),
        ),
        sculith_nbt::tag::NbtTag::ByteArray(arr) => Some(
            arr.iter()
                .map(|&x| BlockStateId::new_or_air(x as u16))
                .collect(),
        ),
        sculith_nbt::tag::NbtTag::LongArray(arr) => Some(
            arr.iter()
                .map(|&x| BlockStateId::new_or_air(x as u16))
                .collect(),
        ),
        sculith_nbt::tag::NbtTag::List(list) => {
            let ids: Box<[BlockStateId]> = list
                .iter()
                .map(|t| match t {
                    sculith_nbt::tag::NbtTag::Int(x) => BlockStateId::new_or_air(*x as u16),
                    sculith_nbt::tag::NbtTag::Short(x) => BlockStateId::new_or_air(*x as u16),
                    sculith_nbt::tag::NbtTag::Byte(x) => BlockStateId::new_or_air(*x as u16),
                    sculith_nbt::tag::NbtTag::Long(x) => BlockStateId::new_or_air(*x as u16),
                    sculith_nbt::tag::NbtTag::String(s) => {
                        let entry =
                            crate::generation::structure::template::PaletteEntry::new(s.to_string());
                        if let Some(state) =
                            crate::generation::structure::template::BlockStateResolver::resolve_simple(
                                &entry,
                            )
                        {
                            return state.id;
                        }
                        BlockStateId::AIR
                    }
                    sculith_nbt::tag::NbtTag::Compound(compound) => {
                        if let Ok(entry) =
                            crate::generation::structure::template::PaletteEntry::from_nbt_compound(
                                compound,
                            )
                            && let Some(state) =
                                crate::generation::structure::template::BlockStateResolver::resolve_simple(
                                    &entry,
                                )
                        {
                            return state.id;
                        }
                        BlockStateId::AIR
                    }
                    _ => BlockStateId::AIR,
                })
                .collect();
            Some(ids)
        }
        _ => None,
    }
}

fn extract_u8_array(tag: &sculith_nbt::tag::NbtTag) -> Option<Box<[u8]>> {
    match tag {
        sculith_nbt::tag::NbtTag::ByteArray(arr) => Some(arr.iter().map(|&x| x as u8).collect()),
        sculith_nbt::tag::NbtTag::IntArray(arr) => Some(arr.iter().map(|&x| x as u8).collect()),
        sculith_nbt::tag::NbtTag::List(list) => {
            let bytes: Box<[u8]> = list
                .iter()
                .map(|t| match t {
                    sculith_nbt::tag::NbtTag::Byte(x) => *x as u8,
                    sculith_nbt::tag::NbtTag::Int(x) => *x as u8,
                    sculith_nbt::tag::NbtTag::Short(x) => *x as u8,
                    sculith_nbt::tag::NbtTag::String(s) => {
                        let name = s.strip_prefix("minecraft:").unwrap_or(s);
                        sculith_data::biome::Biome::from_name(name).map_or(0, |b| b.id)
                    }
                    _ => 0,
                })
                .collect();
            Some(bytes)
        }
        _ => None,
    }
}

fn parse_scheduled_tick<T>(nbt: &sculith_nbt::compound::NbtCompound) -> Option<ScheduledTick<T>>
where
    T: FromResourceLocation,
{
    let x = nbt.get_int("x")?;
    let y = nbt.get_int("y")?;
    let z = nbt.get_int("z")?;
    let delay = nbt.get_int("t")? as u8;
    let priority = TickPriority::try_from(nbt.get_int("p")?).ok()?;
    let res_loc_str = nbt.get_string("i")?;
    let res_loc = ResourceLocation::from_str(res_loc_str).ok()?;
    let value = T::from_resource_location(&res_loc)?;
    Some(ScheduledTick {
        delay,
        priority,
        position: BlockPos::new(x, y, z),
        value,
    })
}

impl ChunkData {
    #[allow(clippy::too_many_lines)]
    pub fn internal_from_bytes(
        chunk_data: &[u8],
        position: Vector2<i32>,
    ) -> Result<Self, ChunkParsingError> {
        if chunk_data.starts_with(&pump::PUMP_CHUNK_MAGIC) {
            return Self::internal_from_pump_bytes(chunk_data, position);
        }

        let is_named = chunk_data.len() >= 3
            && chunk_data[0] == 0x0a
            && chunk_data[1] == 0x00
            && chunk_data[2] == 0x00;

        let mut cursor = std::io::Cursor::new(chunk_data);
        let mut reader = sculith_nbt::deserializer::NbtReadHelperJava::new(&mut cursor);
        let nbt = if is_named {
            sculith_nbt::Nbt::read(&mut reader)
        } else {
            sculith_nbt::Nbt::read_unnamed(&mut reader)
        }
        .map_err(|e| ChunkParsingError::ErrorDeserializingChunk(e.to_string()))?;

        let mut root_tag = nbt.root_tag;

        let x_pos = root_tag.get_int("xPos").ok_or_else(|| {
            ChunkParsingError::ErrorDeserializingChunk("Missing xPos".to_string())
        })?;
        let z_pos = root_tag.get_int("zPos").ok_or_else(|| {
            ChunkParsingError::ErrorDeserializingChunk("Missing zPos".to_string())
        })?;

        if x_pos != position.x || z_pos != position.y {
            return Err(ChunkParsingError::ErrorDeserializingChunk(format!(
                "Expected data for chunk {},{} but got it for {},{}!",
                position.x, position.y, x_pos, z_pos,
            )));
        }

        // Vanilla omits yPos when it upgrades a world in place. It uses the
        // dimension minimum for such chunks, which is the lowest section that
        // stores biomes. Do the same instead of rejecting the chunk.
        let min_y_section = match root_tag.get_int("yPos") {
            Some(y_pos) => y_pos,
            None => lowest_biome_section_y(&root_tag).ok_or_else(|| {
                ChunkParsingError::ErrorDeserializingChunk("Missing yPos".to_string())
            })?,
        };

        // Section indices are bytes in this format, and the loops below already
        // treat them as such. Reject a yPos outside that range instead of
        // truncating it, because the untruncated value sizes the vectors below.
        let Ok(min_y_section) = i8::try_from(min_y_section) else {
            return Err(ChunkParsingError::ErrorDeserializingChunk(format!(
                "yPos {min_y_section} is outside the range of a section index"
            )));
        };

        if matches!(
            status_name(&root_tag),
            "minecraft:noise_biomes" | "noise_biomes"
        ) {
            return Err(ChunkParsingError::ErrorDeserializingChunk(
                "Unsupported noise_biomes generation stage".into(),
            ));
        }
        let block_biomes = root_tag
            .get_int("DataVersion")
            .is_some_and(|version| version >= BLOCK_BIOMES_DATA_VERSION);
        let mut max_y_section = min_y_section;
        if let Some(sections_list) = root_tag.get_list("sections") {
            for section_tag in sections_list {
                if let sculith_nbt::tag::NbtTag::Compound(section_compound) = section_tag {
                    // Check even sections the height filter below would discard.
                    check_biome_storage(section_compound, block_biomes)?;
                    let y = section_y(section_compound) as i8;
                    if y > max_y_section {
                        max_y_section = y;
                    }
                }
            }
        }

        let section_count =
            (i32::from(max_y_section) - i32::from(min_y_section) + 1).max(0) as usize;
        let mut block_lights = vec![LightContainer::Empty(0); section_count];
        let mut sky_lights = vec![LightContainer::Empty(0); section_count];
        let mut block_palettes = vec![BlockPalette::default(); section_count];
        let mut biome_palettes = vec![BiomePalette::default(); section_count];

        if let Some(sections_list) = root_tag.get_list("sections") {
            for section_tag in sections_list {
                if let sculith_nbt::tag::NbtTag::Compound(section_compound) = section_tag {
                    let y = section_y(section_compound);
                    let Ok(index) = usize::try_from(y.saturating_sub(i32::from(min_y_section)))
                    else {
                        continue;
                    };
                    if index >= section_count {
                        continue;
                    }

                    let block_light = section_compound
                        .get("BlockLight")
                        .and_then(|tag| tag.extract_byte_array())
                        .map(|arr| -> Box<[u8]> {
                            // SAFETY: `arr` is an `i8` slice (`&[i8]`). `u8` and `i8` have identical memory layout, alignment (1 byte), and lifetime.
                            unsafe {
                                Box::from(std::slice::from_raw_parts(
                                    arr.as_ptr().cast::<u8>(),
                                    arr.len(),
                                ))
                            }
                        });

                    let sky_light = section_compound
                        .get("SkyLight")
                        .and_then(|tag| tag.extract_byte_array())
                        .map(|arr| -> Box<[u8]> {
                            // SAFETY: `arr` is an `i8` slice (`&[i8]`). `u8` and `i8` have identical memory layout, alignment (1 byte), and lifetime.
                            unsafe {
                                Box::from(std::slice::from_raw_parts(
                                    arr.as_ptr().cast::<u8>(),
                                    arr.len(),
                                ))
                            }
                        });

                    // Discard truncated arrays before constructing the section.
                    block_lights[index] = block_light
                        .filter(|data| data.len() == LightContainer::ARRAY_SIZE)
                        .map_or(LightContainer::Empty(0), LightContainer::new);
                    sky_lights[index] = sky_light
                        .filter(|data| data.len() == LightContainer::ARRAY_SIZE)
                        .map_or(LightContainer::Empty(0), LightContainer::new);

                    if let Some(bs_compound) = section_compound.get_compound("block_states") {
                        let data = bs_compound
                            .get_long_array("data")
                            .map(|arr| arr.to_vec().into_boxed_slice());
                        let palette = bs_compound
                            .get("palette")
                            .and_then(extract_u16_array)
                            .unwrap_or_else(|| vec![BlockStateId::AIR].into_boxed_slice());

                        block_palettes[index] =
                            BlockPalette::from_disk_nbt(ChunkSectionBlockStates { data, palette });
                    } else {
                        block_palettes[index] = BlockPalette::default();
                    }

                    if let Some(b_compound) = section_compound.get_compound("biomes") {
                        let data = b_compound
                            .get_long_array("data")
                            .map(|arr| arr.to_vec().into_boxed_slice());
                        let palette = b_compound
                            .get("palette")
                            .and_then(extract_u8_array)
                            .unwrap_or_else(|| vec![0].into_boxed_slice());

                        biome_palettes[index] =
                            BiomePalette::from_disk_nbt(ChunkSectionBiomes { data, palette });
                    } else {
                        biome_palettes[index] = BiomePalette::default();
                    }
                }
            }
        }

        // Assemble the LightEngine
        let light_engine = ChunkLight {
            block_light: block_lights.into_boxed_slice(),
            sky_light: sky_lights.into_boxed_slice(),
        };

        // Assemble the ChunkSections
        let min_y = section_coords::section_to_block(i32::from(min_y_section));
        let mut section = ChunkSections::from_palettes(
            block_palettes.into_boxed_slice(),
            biome_palettes.into_boxed_slice(),
            min_y,
        );

        let heightmaps = root_tag.get_compound("Heightmaps").map_or(
            ChunkHeightmaps {
                world_surface: None,
                motion_blocking: None,
                motion_blocking_no_leaves: None,
            },
            // A heightmap of the wrong length is dropped rather than stored:
            // every reader indexes it by column and would run off the end.
            |h_compound| ChunkHeightmaps {
                world_surface: h_compound
                    .get_long_array("WORLD_SURFACE")
                    .filter(|a| a.len() == ChunkHeightmaps::LONGS)
                    .map(|a| a.to_vec().into_boxed_slice()),
                motion_blocking: h_compound
                    .get_long_array("MOTION_BLOCKING")
                    .filter(|a| a.len() == ChunkHeightmaps::LONGS)
                    .map(|a| a.to_vec().into_boxed_slice()),
                motion_blocking_no_leaves: h_compound
                    .get_long_array("MOTION_BLOCKING_NO_LEAVES")
                    .filter(|a| a.len() == ChunkHeightmaps::LONGS)
                    .map(|a| a.to_vec().into_boxed_slice()),
            },
        );
        let mut block_ticks = Vec::new();
        if let Some(list) = root_tag.get_list("block_ticks") {
            for tag in list {
                if let sculith_nbt::tag::NbtTag::Compound(compound) = tag
                    && let Some(tick) = parse_scheduled_tick::<&'static Block>(compound)
                {
                    block_ticks.push(tick);
                }
            }
        }

        let mut fluid_ticks = Vec::new();
        if let Some(list) = root_tag.get_list("fluid_ticks") {
            for tag in list {
                if let sculith_nbt::tag::NbtTag::Compound(compound) = tag
                    && let Some(tick) = parse_scheduled_tick::<&'static Fluid>(compound)
                {
                    fluid_ticks.push(tick);
                }
            }
        }

        let mut block_entities = FxHashMap::default();
        if let Some(list) = root_tag.get_list("block_entities") {
            for tag in list {
                if let sculith_nbt::tag::NbtTag::Compound(nbt) = tag
                    && let Some(x) = nbt.get_int("x")
                    && let Some(y) = nbt.get_int("y")
                    && let Some(z) = nbt.get_int("z")
                {
                    block_entities.insert(BlockPos::new(x, y, z), nbt.clone());
                }
            }
        }

        let light_correct = root_tag.get_bool("isLightOn").unwrap_or(false);

        let status = stored_chunk_status(&root_tag);
        if status == ChunkStatus::Terrain {
            section.terrain_step = TerrainStep::from_anvil(&root_tag)?;
        }

        if let Some(tag) = root_tag.child_tags.remove("structures") {
            // The optional structures field cannot invalidate the rest of a
            // playable column. A present non-compound means no saved starts.
            let data = match tag {
                sculith_nbt::tag::NbtTag::Compound(data) => data,
                _ => NbtCompound::new(),
            };
            section.saved_structures = Some(super::SavedStructures::from_tag(data));
        }
        let mut custom_data = root_tag
            .get_compound(CUSTOM_DATA_TAG)
            .or_else(|| root_tag.get_compound("PumpkinCustomData"))
            .or_else(|| root_tag.get_compound("BukkitValues"))
            .cloned()
            .unwrap_or_default();
        section.restore_block_biomes(&mut custom_data)?;

        Ok(Self {
            section,
            heightmap: std::sync::Mutex::new(heightmaps),
            x: position.x,
            z: position.y,
            // This chunk is read from disk, so it has not been modified
            dirty: AtomicBool::new(false),
            block_ticks: ChunkTickScheduler::from_iter(block_ticks),
            fluid_ticks: ChunkTickScheduler::from_iter(fluid_ticks),
            block_actor_revision: AtomicU64::new(0),
            pending_block_entities: std::sync::Mutex::new(block_entities),
            light_engine: std::sync::Mutex::new(light_engine),
            light_populated: AtomicBool::new(light_correct),
            status,
            blending_data: None,
            inhabited_time: AtomicU64::new(root_tag.get_long("InhabitedTime").unwrap_or(0) as u64),
            custom_data: std::sync::Mutex::new(custom_data),
        })
    }

    pub(crate) fn snapshot_fluid_ticks_and_custom_data(
        &self,
        biomes: &[super::biome::BiomeSection],
    ) -> (Vec<ScheduledTick<&'static Fluid>>, NbtCompound) {
        let (ticks, mut data) = {
            let data = self
                .custom_data
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            (self.fluid_ticks.to_vec(), data.clone())
        };
        self.section.save_block_biomes(biomes, &mut data);
        (ticks, data)
    }

    #[allow(clippy::too_many_lines)]
    pub fn internal_to_bytes(&self) -> Bytes {
        use sculith_nbt::tag::NbtTag;

        fn extract_light_ref(light: Option<&LightContainer>) -> Option<&[u8]> {
            match light {
                Some(LightContainer::Full(data)) => Some(data.as_ref()),
                _ => None,
            }
        }

        let is_light_correct = self
            .light_populated
            .load(std::sync::atomic::Ordering::Relaxed);

        let block_entities_nbt = {
            let entities_guard = self
                .pending_block_entities
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            entities_guard.values().cloned().collect::<Vec<_>>()
        };

        let light_lock = self
            .light_engine
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let heightmap_lock = self
            .heightmap
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let block_lock = self
            .section
            .block_sections
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let biome_lock = self
            .section
            .biome_sections
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        let min_section_y = (self.section.min_y >> 4) as i8;

        let mut root_compound = NbtCompound::new();
        root_compound.put_int("DataVersion", WORLD_DATA_VERSION);
        root_compound.put_int("xPos", self.x);
        root_compound.put_int("zPos", self.z);
        root_compound.put_int("yPos", section_coords::block_to_section(self.section.min_y));

        let status_str = match self.status {
            ChunkStatus::Empty => "minecraft:empty",
            ChunkStatus::StructureStarts => "minecraft:structure_starts",
            ChunkStatus::StructureReferences => "minecraft:structure_references",
            ChunkStatus::Biomes => "minecraft:biomes",
            ChunkStatus::Terrain => "minecraft:terrain",
            ChunkStatus::Features => "minecraft:features",
            ChunkStatus::InitializeLight => "minecraft:initialize_light",
            ChunkStatus::Light => "minecraft:light",
            ChunkStatus::Spawn => "minecraft:spawn",
            ChunkStatus::Full => "minecraft:full",
        };
        root_compound.put_string("status", status_str.to_owned());
        root_compound.put_string("Status", status_str.to_owned());
        if self.status == ChunkStatus::Terrain {
            root_compound.put_int(TERRAIN_STEP_TAG, i32::from(self.section.terrain_step as u8));
        }

        let mut heightmaps_compound = NbtCompound::new();
        if let Some(ref arr) = heightmap_lock.world_surface {
            heightmaps_compound.put("WORLD_SURFACE", NbtTag::LongArray(arr.to_vec()));
        }
        if let Some(ref arr) = heightmap_lock.motion_blocking {
            heightmaps_compound.put("MOTION_BLOCKING", NbtTag::LongArray(arr.to_vec()));
        }
        if let Some(ref arr) = heightmap_lock.motion_blocking_no_leaves {
            heightmaps_compound.put("MOTION_BLOCKING_NO_LEAVES", NbtTag::LongArray(arr.to_vec()));
        }
        root_compound.put_compound("Heightmaps", heightmaps_compound);

        let mut sections_list = Vec::new();
        for i in 0..self.section.count {
            let mut section_comp = NbtCompound::new();
            let y_val = i as i8 + min_section_y;
            section_comp.put_byte("Y", y_val);

            // block_states
            let block_states_nbt = block_lock[i].to_disk_nbt();
            let mut bs_comp = NbtCompound::new();
            if let Some(ref data_arr) = block_states_nbt.data {
                bs_comp.put("data", NbtTag::LongArray(data_arr.to_vec()));
            }
            let palette_tags: Vec<NbtTag> = block_states_nbt
                .palette
                .iter()
                .map(|&id| {
                    let block = Block::from_state_id(id);
                    let mut comp = NbtCompound::new();
                    let name = if block.name.starts_with("minecraft:") {
                        block.name.to_string()
                    } else {
                        format!("minecraft:{}", block.name)
                    };
                    comp.put_string("id", name);
                    if let Some(props) = block.properties(id) {
                        let prop_vec = props.to_props();
                        if !prop_vec.is_empty() {
                            let mut props_comp = NbtCompound::new();
                            for p in prop_vec {
                                props_comp.put_string(p.key_str(), p.value_str().to_string());
                            }
                            comp.put_compound("properties", props_comp);
                        }
                    }
                    NbtTag::Compound(comp)
                })
                .collect();
            bs_comp.put_list("palette", palette_tags);
            section_comp.put_compound("block_states", bs_comp);

            // biomes
            let biomes_nbt = biome_lock[i].quarts().to_disk_nbt();
            let mut b_comp = NbtCompound::new();
            if let Some(ref data_arr) = biomes_nbt.data {
                b_comp.put("data", NbtTag::LongArray(data_arr.to_vec()));
            }
            let biome_palette_tags: Vec<NbtTag> = biomes_nbt
                .palette
                .iter()
                .map(|&val| {
                    let name = sculith_data::biome::Biome::from_id(val)
                        .map_or("plains", |b| b.registry_id);
                    let full_name = if name.starts_with("minecraft:") {
                        name.to_string()
                    } else {
                        format!("minecraft:{name}")
                    };
                    NbtTag::String(full_name.into())
                })
                .collect();
            b_comp.put_list("palette", biome_palette_tags);
            section_comp.put_compound("biomes", b_comp);

            // block_light
            if let Some(light_data) = extract_light_ref(light_lock.block_light.get(i)) {
                let bytes: Box<[i8]> = light_data.iter().map(|&x| x as i8).collect();
                section_comp.put("BlockLight", NbtTag::ByteArray(bytes));
            }

            // sky_light
            if let Some(light_data) = extract_light_ref(light_lock.sky_light.get(i)) {
                let bytes: Box<[i8]> = light_data.iter().map(|&x| x as i8).collect();
                section_comp.put("SkyLight", NbtTag::ByteArray(bytes));
            }

            sections_list.push(NbtTag::Compound(section_comp));
        }
        root_compound.put_list("sections", sections_list);

        let mut block_ticks_list = Vec::new();
        for tick in self.block_ticks.to_vec() {
            let mut tick_comp = NbtCompound::new();
            tick_comp.put_int("x", tick.position.0.x);
            tick_comp.put_int("y", tick.position.0.y);
            tick_comp.put_int("z", tick.position.0.z);
            tick_comp.put_int("t", tick.delay as i32);
            tick_comp.put_int("p", tick.priority as i32);
            tick_comp.put_string("i", tick.value.to_resource_location());
            block_ticks_list.push(NbtTag::Compound(tick_comp));
        }
        root_compound.put_list("block_ticks", block_ticks_list);

        let (fluid_ticks, custom_data) = self.snapshot_fluid_ticks_and_custom_data(&biome_lock);
        let mut fluid_ticks_list = Vec::new();
        for tick in fluid_ticks {
            let mut tick_comp = NbtCompound::new();
            tick_comp.put_int("x", tick.position.0.x);
            tick_comp.put_int("y", tick.position.0.y);
            tick_comp.put_int("z", tick.position.0.z);
            tick_comp.put_int("t", tick.delay as i32);
            tick_comp.put_int("p", tick.priority as i32);
            tick_comp.put_string("i", tick.value.to_resource_location());
            fluid_ticks_list.push(NbtTag::Compound(tick_comp));
        }
        root_compound.put_list("fluid_ticks", fluid_ticks_list);

        let mut block_entities_list = Vec::new();
        for entity_comp in block_entities_nbt {
            block_entities_list.push(NbtTag::Compound(entity_comp));
        }
        root_compound.put_list("block_entities", block_entities_list);

        root_compound.put_bool("isLightOn", is_light_correct);
        root_compound.put_long(
            "InhabitedTime",
            self.inhabited_time.load(Ordering::Relaxed) as i64,
        );

        if let Some(saved) = &self.section.saved_structures {
            root_compound.put_compound("structures", saved.tag.clone());
        }
        if !custom_data.is_empty() {
            root_compound.put_compound(CUSTOM_DATA_TAG, custom_data);
        }

        let nbt = sculith_nbt::Nbt::from(root_compound);
        nbt.write()
    }

    #[allow(clippy::too_many_lines)]
    pub fn internal_to_pump_bytes(&self) -> Bytes {
        const PUMP_CHUNK_VERSION: u8 = 1;

        let is_light_correct = self.light_populated.load(Ordering::Relaxed);
        let block_entities_nbt = {
            let entities_guard = self
                .pending_block_entities
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            entities_guard.values().cloned().collect::<Vec<_>>()
        };

        let light_lock = self
            .light_engine
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let heightmap_lock = self
            .heightmap
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let block_lock = self
            .section
            .block_sections
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let biome_lock = self
            .section
            .biome_sections
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (fluid_ticks, custom_data) = self.snapshot_fluid_ticks_and_custom_data(&biome_lock);

        let ws = heightmap_lock
            .world_surface
            .as_deref()
            .filter(|a| a.len() == ChunkHeightmaps::LONGS);
        let mb = heightmap_lock
            .motion_blocking
            .as_deref()
            .filter(|a| a.len() == ChunkHeightmaps::LONGS);
        let mbnl = heightmap_lock
            .motion_blocking_no_leaves
            .as_deref()
            .filter(|a| a.len() == ChunkHeightmaps::LONGS);
        let has_custom = !custom_data.is_empty();

        let mut flags = u8::from(is_light_correct);
        if ws.is_some() {
            flags |= 1 << 1;
        }
        if mb.is_some() {
            flags |= 1 << 2;
        }
        if mbnl.is_some() {
            flags |= 1 << 3;
        }
        if has_custom {
            flags |= 1 << 4;
        }
        if self.section.saved_structures.is_some() {
            flags |= PUMP_STRUCTURES;
        }

        let status_u8 = match self.status {
            ChunkStatus::Empty => 0,
            ChunkStatus::StructureStarts => 1,
            ChunkStatus::StructureReferences => 2,
            ChunkStatus::Biomes => 3,
            ChunkStatus::Terrain => {
                flags |= (self.section.terrain_step as u8) << PUMP_TERRAIN_SHIFT;
                4
            }
            ChunkStatus::Features => 5,
            ChunkStatus::InitializeLight => 6,
            ChunkStatus::Light => 7,
            ChunkStatus::Spawn => 8,
            ChunkStatus::Full => 9,
        };

        let mut out = Vec::with_capacity(16 * 1024);
        out.extend_from_slice(&pump::PUMP_CHUNK_MAGIC);
        out.put_u8(PUMP_CHUNK_VERSION);
        out.put_i32(WORLD_DATA_VERSION);
        out.put_i32(self.x);
        out.put_i32(self.z);
        out.put_i32(self.section.min_y);
        out.put_u8(status_u8);
        out.put_u8(flags);
        out.put_u64(self.inhabited_time.load(Ordering::Relaxed));

        for hm in [ws, mb, mbnl].into_iter().flatten() {
            for &val in hm {
                out.put_i64(val);
            }
        }

        out.put_u16(self.section.count as u16);
        for i in 0..self.section.count {
            block_lock[i].write_pump_binary(&mut out);
            biome_lock[i].quarts().write_pump_binary(&mut out);

            let bl = match light_lock.block_light.get(i) {
                Some(LightContainer::Full(data)) if data.len() == LightContainer::ARRAY_SIZE => {
                    Some(data.as_ref())
                }
                _ => None,
            };
            let sl = match light_lock.sky_light.get(i) {
                Some(LightContainer::Full(data)) if data.len() == LightContainer::ARRAY_SIZE => {
                    Some(data.as_ref())
                }
                _ => None,
            };
            let mut light_flags = 0u8;
            if bl.is_some() {
                light_flags |= 1;
            }
            if sl.is_some() {
                light_flags |= 2;
            }
            out.put_u8(light_flags);
            if let Some(data) = bl {
                out.extend_from_slice(data);
            }
            if let Some(data) = sl {
                out.extend_from_slice(data);
            }
        }

        let block_ticks = self.block_ticks.to_vec();
        out.put_u32(block_ticks.len() as u32);
        for tick in block_ticks {
            out.put_i32(tick.position.0.x);
            out.put_i32(tick.position.0.y);
            out.put_i32(tick.position.0.z);
            out.put_u8(tick.delay);
            out.put_i8(tick.priority as i32 as i8);
            out.put_u16(tick.value.id.as_u16());
        }

        out.put_u32(fluid_ticks.len() as u32);
        for tick in fluid_ticks {
            out.put_i32(tick.position.0.x);
            out.put_i32(tick.position.0.y);
            out.put_i32(tick.position.0.z);
            out.put_u8(tick.delay);
            out.put_i8(tick.priority as i32 as i8);
            out.put_u16(tick.value.id);
        }

        out.put_u32(block_entities_nbt.len() as u32);
        for entity_comp in block_entities_nbt {
            let bytes = sculith_nbt::Nbt::new(String::new(), entity_comp).write_unnamed();
            out.put_u32(bytes.len() as u32);
            out.extend_from_slice(&bytes);
        }

        if has_custom {
            let bytes = sculith_nbt::Nbt::new(String::new(), custom_data).write_unnamed();
            out.put_u32(bytes.len() as u32);
            out.extend_from_slice(&bytes);
        }
        if let Some(saved) = &self.section.saved_structures {
            let bytes = sculith_nbt::Nbt::new(String::new(), saved.tag.clone()).write_unnamed();
            out.put_u32(bytes.len() as u32);
            out.extend_from_slice(&bytes);
        }

        out.into()
    }

    #[allow(clippy::too_many_lines)]
    pub fn internal_from_pump_bytes(
        chunk_data: &[u8],
        position: Vector2<i32>,
    ) -> Result<Self, ChunkParsingError> {
        const HEADER_MIN_LEN: usize = 4 + 1 + 4 + 4 + 4 + 4 + 1 + 1 + 8;
        const MAX_TICKS: usize = 65_536;
        const MAX_BLOCK_ENTITIES: usize = 65_536;

        if chunk_data.len() < HEADER_MIN_LEN || chunk_data[..4] != pump::PUMP_CHUNK_MAGIC {
            return Err(ChunkParsingError::ErrorDeserializingChunk(
                "Invalid pump chunk header".into(),
            ));
        }

        let mut buf = &chunk_data[4..];
        let version = buf.get_u8();
        if version != 1 {
            return Err(ChunkParsingError::ErrorDeserializingChunk(format!(
                "Unsupported pump chunk version {version}"
            )));
        }

        let _data_version = buf.get_i32();
        let x_pos = buf.get_i32();
        let z_pos = buf.get_i32();
        if x_pos != position.x || z_pos != position.y {
            return Err(ChunkParsingError::ErrorDeserializingChunk(format!(
                "Expected data for chunk {},{} but got it for {},{}!",
                position.x, position.y, x_pos, z_pos,
            )));
        }

        let min_y = buf.get_i32();
        let status_u8 = buf.get_u8();
        let flags = buf.get_u8();
        let inhabited_time = buf.get_u64();

        let status = match status_u8 {
            1 => ChunkStatus::StructureStarts,
            2 => ChunkStatus::StructureReferences,
            3 => ChunkStatus::Biomes,
            4 => ChunkStatus::Terrain,
            5 => ChunkStatus::Features,
            6 => ChunkStatus::InitializeLight,
            7 => ChunkStatus::Light,
            8 => ChunkStatus::Spawn,
            9 => ChunkStatus::Full,
            _ => ChunkStatus::Empty,
        };
        let light_correct = (flags & 1) != 0;

        let read_heightmap =
            |buf: &mut &[u8], present: bool| -> Result<Option<Box<[i64]>>, ChunkParsingError> {
                if !present {
                    return Ok(None);
                }
                if buf.remaining() < ChunkHeightmaps::LONGS * 8 {
                    return Err(ChunkParsingError::ErrorDeserializingChunk(
                        "Unexpected EOF reading heightmap".into(),
                    ));
                }
                let mut hm = Vec::with_capacity(ChunkHeightmaps::LONGS);
                for _ in 0..ChunkHeightmaps::LONGS {
                    hm.push(buf.get_i64());
                }
                Ok(Some(hm.into_boxed_slice()))
            };

        let heightmaps = ChunkHeightmaps {
            world_surface: read_heightmap(&mut buf, (flags & (1 << 1)) != 0)?,
            motion_blocking: read_heightmap(&mut buf, (flags & (1 << 2)) != 0)?,
            motion_blocking_no_leaves: read_heightmap(&mut buf, (flags & (1 << 3)) != 0)?,
        };

        if buf.remaining() < 2 {
            return Err(ChunkParsingError::ErrorDeserializingChunk(
                "Unexpected EOF reading section count".into(),
            ));
        }
        let section_count = buf.get_u16() as usize;
        if section_count > MAX_PUMP_SECTIONS {
            return Err(ChunkParsingError::ErrorDeserializingChunk(format!(
                "Section count {section_count} exceeds maximum {MAX_PUMP_SECTIONS}"
            )));
        }

        let mut block_palettes = Vec::with_capacity(section_count);
        let mut biome_palettes = Vec::with_capacity(section_count);
        let mut block_lights = Vec::with_capacity(section_count);
        let mut sky_lights = Vec::with_capacity(section_count);

        for _ in 0..section_count {
            block_palettes.push(BlockPalette::read_pump_binary(&mut buf)?);
            biome_palettes.push(BiomePalette::read_pump_binary(&mut buf)?);

            if !buf.has_remaining() {
                return Err(ChunkParsingError::ErrorDeserializingChunk(
                    "Unexpected EOF reading section light flags".into(),
                ));
            }
            let light_flags = buf.get_u8();
            let block_light = if (light_flags & 1) != 0 {
                if buf.remaining() < LightContainer::ARRAY_SIZE {
                    return Err(ChunkParsingError::ErrorDeserializingChunk(
                        "Unexpected EOF reading block light".into(),
                    ));
                }
                let light =
                    LightContainer::from_packed(Cow::Borrowed(&buf[..LightContainer::ARRAY_SIZE]));
                buf.advance(LightContainer::ARRAY_SIZE);
                light
            } else {
                LightContainer::Empty(0)
            };
            let sky_light = if (light_flags & 2) != 0 {
                if buf.remaining() < LightContainer::ARRAY_SIZE {
                    return Err(ChunkParsingError::ErrorDeserializingChunk(
                        "Unexpected EOF reading sky light".into(),
                    ));
                }
                let light =
                    LightContainer::from_packed(Cow::Borrowed(&buf[..LightContainer::ARRAY_SIZE]));
                buf.advance(LightContainer::ARRAY_SIZE);
                light
            } else {
                LightContainer::Empty(0)
            };
            block_lights.push(block_light);
            sky_lights.push(sky_light);
        }

        let mut section = ChunkSections::from_palettes(
            block_palettes.into_boxed_slice(),
            biome_palettes.into_boxed_slice(),
            min_y,
        );
        let light_engine = ChunkLight {
            block_light: block_lights.into_boxed_slice(),
            sky_light: sky_lights.into_boxed_slice(),
        };

        if buf.remaining() < 4 {
            return Err(ChunkParsingError::ErrorDeserializingChunk(
                "Unexpected EOF reading block tick count".into(),
            ));
        }
        let block_tick_count = buf.get_u32() as usize;
        if block_tick_count > MAX_TICKS || buf.remaining() < block_tick_count * 16 {
            return Err(ChunkParsingError::ErrorDeserializingChunk(
                "Invalid block tick count".into(),
            ));
        }
        let mut block_ticks = Vec::with_capacity(block_tick_count);
        for _ in 0..block_tick_count {
            let x = buf.get_i32();
            let y = buf.get_i32();
            let z = buf.get_i32();
            let delay = buf.get_u8();
            let priority = i32::from(buf.get_i8());
            let raw_id = buf.get_u16();
            if let Ok(priority) = TickPriority::try_from(priority)
                && let Some(block_id) = BlockId::new(raw_id)
            {
                block_ticks.push(ScheduledTick {
                    delay,
                    priority,
                    position: BlockPos::new(x, y, z),
                    value: Block::from_id(block_id),
                });
            }
        }

        if buf.remaining() < 4 {
            return Err(ChunkParsingError::ErrorDeserializingChunk(
                "Unexpected EOF reading fluid tick count".into(),
            ));
        }
        let fluid_tick_count = buf.get_u32() as usize;
        if fluid_tick_count > MAX_TICKS || buf.remaining() < fluid_tick_count * 16 {
            return Err(ChunkParsingError::ErrorDeserializingChunk(
                "Invalid fluid tick count".into(),
            ));
        }
        let mut fluid_ticks = Vec::with_capacity(fluid_tick_count);
        for _ in 0..fluid_tick_count {
            let x = buf.get_i32();
            let y = buf.get_i32();
            let z = buf.get_i32();
            let delay = buf.get_u8();
            let priority = i32::from(buf.get_i8());
            let raw_id = buf.get_u16();
            if let Ok(priority) = TickPriority::try_from(priority)
                && let Some(fluid) = Fluid::from_id(raw_id)
            {
                fluid_ticks.push(ScheduledTick {
                    delay,
                    priority,
                    position: BlockPos::new(x, y, z),
                    value: fluid,
                });
            }
        }

        if buf.remaining() < 4 {
            return Err(ChunkParsingError::ErrorDeserializingChunk(
                "Unexpected EOF reading block entity count".into(),
            ));
        }
        let be_count = buf.get_u32() as usize;
        if be_count > MAX_BLOCK_ENTITIES {
            return Err(ChunkParsingError::ErrorDeserializingChunk(
                "Invalid block entity count".into(),
            ));
        }
        let mut block_entities = FxHashMap::default();
        for _ in 0..be_count {
            if buf.remaining() < 4 {
                return Err(ChunkParsingError::ErrorDeserializingChunk(
                    "Unexpected EOF reading block entity length".into(),
                ));
            }
            let len = buf.get_u32() as usize;
            if buf.remaining() < len {
                return Err(ChunkParsingError::ErrorDeserializingChunk(
                    "Unexpected EOF reading block entity payload".into(),
                ));
            }
            let mut cursor = std::io::Cursor::new(&buf[..len]);
            let mut reader = sculith_nbt::deserializer::NbtReadHelperJava::new(&mut cursor);
            let nbt = sculith_nbt::Nbt::read_unnamed(&mut reader)
                .map_err(|e| ChunkParsingError::ErrorDeserializingChunk(e.to_string()))?
                .root_tag;
            buf.advance(len);
            if let Some(x) = nbt.get_int("x")
                && let Some(y) = nbt.get_int("y")
                && let Some(z) = nbt.get_int("z")
            {
                block_entities.insert(BlockPos::new(x, y, z), nbt);
            }
        }

        let mut custom_data = if (flags & (1 << 4)) != 0 {
            read_pump_compound(&mut buf)?
        } else {
            NbtCompound::default()
        };
        section.restore_block_biomes(&mut custom_data)?;
        if status == ChunkStatus::Terrain {
            section.terrain_step = TerrainStep::decode(i32::from(flags >> PUMP_TERRAIN_SHIFT))?;
        }
        if flags & PUMP_STRUCTURES != 0 {
            let data = read_pump_compound(&mut buf)?;
            section.saved_structures = Some(super::SavedStructures::from_tag(data));
        }

        Ok(Self {
            section,
            heightmap: std::sync::Mutex::new(heightmaps),
            x: position.x,
            z: position.y,
            dirty: AtomicBool::new(false),
            block_ticks: ChunkTickScheduler::from_iter(block_ticks),
            fluid_ticks: ChunkTickScheduler::from_iter(fluid_ticks),
            block_actor_revision: AtomicU64::new(0),
            pending_block_entities: std::sync::Mutex::new(block_entities),
            light_engine: std::sync::Mutex::new(light_engine),
            light_populated: AtomicBool::new(light_correct),
            status,
            blending_data: None,
            inhabited_time: AtomicU64::new(inhabited_time),
            custom_data: std::sync::Mutex::new(custom_data),
        })
    }

    pub fn set_custom_data(&self, namespace: &str, key: &str, value: sculith_nbt::tag::NbtTag) {
        let mut custom_data = self
            .custom_data
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if namespace == DEFERRED_FLUID_DATA_KEY
            && matches!(
                custom_data.get(namespace),
                Some(sculith_nbt::tag::NbtTag::IntArray(_))
            )
        {
            return;
        }

        let mut namespace_data = custom_data
            .child_tags
            .remove(namespace)
            .and_then(|tag| match tag {
                sculith_nbt::tag::NbtTag::Compound(compound) => Some(compound),
                _ => None,
            })
            .unwrap_or_default();

        namespace_data.child_tags.insert(key.into(), value);
        custom_data.child_tags.insert(
            namespace.into(),
            sculith_nbt::tag::NbtTag::Compound(namespace_data),
        );
        self.dirty.store(true, Ordering::Relaxed);
    }

    pub fn get_custom_data(&self, namespace: &str, key: &str) -> Option<sculith_nbt::tag::NbtTag> {
        let custom_data = self
            .custom_data
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        custom_data
            .get(namespace)?
            .extract_compound()?
            .get(key)
            .cloned()
    }

    pub fn remove_custom_data(&self, namespace: &str, key: &str) {
        let mut custom_data = self
            .custom_data
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if namespace == DEFERRED_FLUID_DATA_KEY
            && matches!(
                custom_data.get(namespace),
                Some(sculith_nbt::tag::NbtTag::IntArray(_))
            )
        {
            return;
        }

        let Some(sculith_nbt::tag::NbtTag::Compound(mut namespace_data)) =
            custom_data.child_tags.remove(namespace)
        else {
            return;
        };

        namespace_data.child_tags.remove(key);
        if !namespace_data.is_empty() {
            custom_data.child_tags.insert(
                namespace.into(),
                sculith_nbt::tag::NbtTag::Compound(namespace_data),
            );
        }
        self.dirty.store(true, Ordering::Relaxed);
    }

    pub fn has_custom_data(&self, namespace: &str, key: &str) -> bool {
        self.get_custom_data(namespace, key).is_some()
    }
}

impl PathFromLevelFolder for ChunkEntityData {
    #[inline]
    fn file_path(folder: &LevelFolder, file_name: &str) -> PathBuf {
        folder.entities_folder.join(file_name)
    }
}

impl Dirtiable for ChunkEntityData {
    #[inline]
    fn mark_dirty(&self, flag: bool) {
        self.dirty.store(flag, Ordering::Relaxed);
    }

    #[inline]
    fn is_dirty(&self) -> bool {
        self.dirty.load(Ordering::Relaxed)
    }
}

impl SingleChunkDataSerializer for ChunkEntityData {
    #[inline]
    fn from_bytes(bytes: &Bytes, pos: Vector2<i32>) -> Result<Self, ChunkReadingError> {
        Self::internal_from_bytes(bytes, pos).map_err(ChunkReadingError::ParsingError)
    }

    #[inline]
    fn to_bytes(&self) -> Result<Bytes, ChunkSerializingError> {
        Ok(self.internal_to_bytes())
    }

    #[inline]
    fn position(&self) -> (i32, i32) {
        (self.x, self.z)
    }
}

impl ChunkEntityData {
    fn internal_from_bytes(
        chunk_data: &[u8],
        position: Vector2<i32>,
    ) -> Result<Self, ChunkParsingError> {
        use sculith_nbt::tag::NbtTag;

        let is_named = chunk_data.len() >= 3
            && chunk_data[0] == 0x0a
            && chunk_data[1] == 0x00
            && chunk_data[2] == 0x00;
        let mut cursor = std::io::Cursor::new(chunk_data);
        let mut reader = sculith_nbt::deserializer::NbtReadHelperJava::new(
            sculith_nbt::deserializer::NbtStreamReader(&mut cursor),
        );
        let nbt = if is_named {
            sculith_nbt::Nbt::read(&mut reader)
        } else {
            sculith_nbt::Nbt::read_unnamed(&mut reader)
        }
        .map_err(|e| ChunkParsingError::ErrorDeserializingChunk(e.to_string()))?;

        let invalid = |field: &str| {
            ChunkParsingError::ErrorDeserializingChunk(format!(
                "Invalid {field} in entity chunk {},{}",
                position.x, position.y
            ))
        };
        // The legacy split coordinates and Java's two-element array both
        // identify the same slot when present. Neither defaults to the origin.
        let expected = [position.x, position.y];
        match nbt.get("Position") {
            Some(NbtTag::IntArray(coords)) if coords.as_slice() == expected => {}
            None if nbt.get("Position-X").is_some() => {}
            _ => return Err(invalid("Position")),
        }
        match (nbt.get("Position-X"), nbt.get("Position-Z")) {
            (None, None) => {}
            (Some(NbtTag::Int(x)), Some(NbtTag::Int(z))) if [*x, *z] == expected => {}
            _ => return Err(invalid("legacy position")),
        }

        let Some(NbtTag::List(records)) = nbt.get("Entities") else {
            return Err(invalid("Entities"));
        };
        let entities = records
            .iter()
            .map(|record| match record {
                NbtTag::Compound(actor) => Ok(actor.clone()),
                _ => Err(invalid("entity list entry")),
            })
            .collect::<Result<_, _>>()?;

        Ok(Self {
            x: position.x,
            z: position.y,
            data: std::sync::Mutex::new(entities),
            live: AtomicBool::new(false),
            dirty: AtomicBool::new(false),
        })
    }

    fn internal_to_bytes(&self) -> Bytes {
        let data = self
            .data
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Self::encode_records(Vector2::new(self.x, self.z), &data)
    }

    pub(crate) fn encode_records(pos: Vector2<i32>, records: &[NbtCompound]) -> Bytes {
        let mut root = NbtCompound::new();
        root.put_int("DataVersion", WORLD_DATA_VERSION);
        root.put(
            "Position",
            sculith_nbt::tag::NbtTag::IntArray(vec![pos.x, pos.y]),
        );
        let entities_tag: Vec<sculith_nbt::tag::NbtTag> = records
            .iter()
            .map(|c| sculith_nbt::tag::NbtTag::Compound(c.clone()))
            .collect();
        root.put_list("Entities", entities_tag);

        let nbt = sculith_nbt::Nbt::from(root);
        nbt.write()
    }

    /// Live records replace the old image. Dormant records can only be replaced by UUID.
    pub fn merge_records(data: &mut Vec<NbtCompound>, live: bool, fresh: Vec<NbtCompound>) {
        if live {
            *data = fresh;
            return;
        }
        for record in fresh {
            if let Some(uuid) = record.get_uuid("UUID") {
                data.retain(|existing| existing.get_uuid("UUID") != Some(uuid));
            }
            data.push(record);
        }
    }
}

#[derive(Clone)]
pub struct ChunkSectionBiomes {
    pub(crate) data: Option<Box<[i64]>>,
    pub(crate) palette: Box<[u8]>,
}

#[derive(Clone)]
pub struct ChunkSectionBlockStates {
    pub(crate) data: Option<Box<[i64]>>,
    pub(crate) palette: Box<[BlockStateId]>,
}

#[derive(Debug, Clone)]
pub enum LightContainer {
    Empty(u8),
    // An explicit all-bright or all-dark section still sets the Java and
    // on-disk light masks. Only the backing bytes may be shared.
    Full(Cow<'static, [u8]>),
}

impl LightContainer {
    pub const DIM: usize = 16;
    pub const ARRAY_SIZE: usize = Self::DIM * Self::DIM * Self::DIM / 2;

    #[must_use]
    pub fn new_empty(default: u8) -> Self {
        assert!(default <= 15, "Default value must be between 0 and 15");
        Self::Empty(default)
    }

    #[must_use]
    pub fn new(data: Box<[u8]>) -> Self {
        assert!(
            data.len() == Self::ARRAY_SIZE,
            "Data length must be {}",
            Self::ARRAY_SIZE
        );
        Self::from_packed(Cow::Owned(data.into_vec()))
    }

    fn from_packed(data: Cow<'_, [u8]>) -> Self {
        let first = data[0];
        if first >> 4 == (first & 15) && data.iter().all(|&byte| byte == first) {
            return Self::new_filled(first & 15);
        }
        Self::Full(Cow::Owned(data.into_owned()))
    }

    #[must_use]
    pub fn new_filled(default: u8) -> Self {
        static PLANES: [[u8; LightContainer::ARRAY_SIZE]; 16] = {
            let mut planes = [[0; LightContainer::ARRAY_SIZE]; 16];
            let mut level = 0;
            while level < planes.len() {
                planes[level] = [level as u8 * 0x11; LightContainer::ARRAY_SIZE];
                level += 1;
            }
            planes
        };
        Self::Full(Cow::Borrowed(&PLANES[usize::from(default)]))
    }

    #[must_use]
    pub const fn is_empty(&self) -> bool {
        matches!(self, Self::Empty(_))
    }

    #[inline]
    const fn index(x: usize, y: usize, z: usize) -> usize {
        y * 16 * 16 + z * 16 + x
    }

    #[inline]
    #[must_use]
    pub fn get(&self, x: usize, y: usize, z: usize) -> u8 {
        match self {
            Self::Full(data) => {
                let index = Self::index(x, y, z);
                (data[index >> 1] >> (4 * (index & 1))) & 0x0F
            }
            Self::Empty(default) => *default,
        }
    }

    #[inline]
    pub fn set(&mut self, x: usize, y: usize, z: usize, value: u8) {
        match self {
            Self::Full(data) => {
                let index = Self::index(x, y, z);
                let shift = 4 * (index & 1);
                let mask = 0x0F << shift;
                let old = data[index >> 1];
                let next = (old & !mask) | (value << shift);
                if old != next {
                    data.to_mut()[index >> 1] = next;
                }
            }
            Self::Empty(default) => {
                if value != *default {
                    *self = Self::new_filled(*default);
                    self.set(x, y, z, value);
                }
            }
        }
    }

    #[inline]
    pub fn set_column_y_range(
        &mut self,
        x: usize,
        z: usize,
        y_start: usize,
        y_end: usize,
        value: u8,
    ) {
        if y_start >= y_end {
            return;
        }
        match self {
            Self::Full(data) => {
                let shift = 4 * (x & 1);
                let mask = 0x0F << shift;
                let val = (value & 0x0F) << shift;
                if matches!(data, Cow::Borrowed(_))
                    && (y_start..y_end).all(|y| data[Self::index(x, y, z) >> 1] & mask == val)
                {
                    return;
                }
                let data = data.to_mut();
                let mut byte_idx = (y_start * 256 + z * 16 + x) >> 1;
                for _ in y_start..y_end {
                    data[byte_idx] = (data[byte_idx] & !mask) | val;
                    byte_idx += 128;
                }
            }
            Self::Empty(default) => {
                if value != *default {
                    *self = Self::new_filled(*default);
                    self.set_column_y_range(x, z, y_start, y_end, value);
                }
            }
        }
    }

    #[inline]
    pub fn fill(&mut self, value: u8) {
        *self = Self::new_filled(value);
    }
}

impl Default for LightContainer {
    fn default() -> Self {
        Self::new_empty(15)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sculith_data::{
        Block,
        block_properties::{RedstoneOreLikeProperties, TargetProperties},
    };
    use sculith_nbt::compound::NbtCompound;
    use sculith_nbt::tag::NbtTag;

    #[test]
    fn actor_records_require_coordinates_and_a_list_of_compounds() -> Result<(), ChunkParsingError>
    {
        let pos = Vector2::new(0, 0);
        let decode = |root: NbtCompound| {
            let bytes = sculith_nbt::Nbt::from(root).write();
            ChunkEntityData::internal_from_bytes(&bytes, pos)
        };
        let mut missing = NbtCompound::new();
        missing.put_list("Entities", Vec::new());
        assert!(decode(missing.clone()).is_err());
        for coords in [vec![], vec![0], vec![0, 1], vec![0, 0, 0]] {
            let mut root = missing.clone();
            root.put("Position", NbtTag::IntArray(coords));
            assert!(decode(root).is_err());
        }
        let mut legacy = missing;
        legacy.put_int("Position-X", 0);
        assert!(decode(legacy.clone()).is_err());
        legacy.put_int("Position-Z", 0);
        decode(legacy.clone())?;
        legacy.put("Position", NbtTag::IntArray(vec![1, 0]));
        assert!(decode(legacy).is_err());

        let mut current = NbtCompound::new();
        current.put("Position", NbtTag::IntArray(vec![0, 0]));
        assert!(decode(current.clone()).is_err());
        let mut scalar = current.clone();
        scalar.put_int("Entities", 0);
        assert!(decode(scalar).is_err());
        current.put_list("Entities", vec![NbtTag::Int(42)]);
        assert!(decode(current).is_err());
        for actors in [vec![], vec![NbtCompound::new()]] {
            let bytes = ChunkEntityData::encode_records(pos, &actors);
            let chunk = ChunkEntityData::internal_from_bytes(&bytes, pos)?;
            assert_eq!(
                *chunk
                    .data
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner),
                actors
            );
        }
        Ok(())
    }

    #[test]
    fn explicit_uniform_light_shares_bytes_and_isolates_writes() -> Result<(), &'static str> {
        for level in 0..=15 {
            let mut first = LightContainer::new_filled(level);
            let second = LightContainer::new(vec![level * 0x11; LightContainer::ARRAY_SIZE].into());
            first.set(3, 0, 1, level);
            first.set_column_y_range(2, 1, 0, 16, level);
            let (LightContainer::Full(Cow::Borrowed(a)), LightContainer::Full(Cow::Borrowed(b))) =
                (&first, &second)
            else {
                return Err("equal light allocated a private array");
            };
            assert!(std::ptr::eq(*a, *b));
            assert_eq!(a.len(), LightContainer::ARRAY_SIZE);
            let mut third = first.clone();
            first.set(3, 0, 1, 15 - level);
            third.set_column_y_range(2, 1, 1, 16, 15 - level);
            for y in 0..16 {
                assert_eq!(first.get(2, y, 1), level);
                assert_eq!(first.get(3, y, 1), if y == 0 { 15 - level } else { level });
                assert_eq!(second.get(3, y, 1), level);
                assert_eq!(third.get(3, y, 1), level);
                assert_eq!(third.get(2, y, 1), if y == 0 { level } else { 15 - level });
            }
            first.fill(level);
            assert!(matches!(first, LightContainer::Full(Cow::Borrowed(_))));
        }
        Ok(())
    }

    #[test]
    fn explicit_light_keeps_its_pump_masks_and_nibbles() -> Result<(), &'static str> {
        let chunk = ChunkData::empty(0, 0);
        *chunk.light_engine.lock().map_err(|_| "light")? = ChunkLight {
            sky_light: vec![LightContainer::new_filled(15); chunk.section.count].into(),
            block_light: vec![LightContainer::new_filled(0); chunk.section.count].into(),
        };
        let full = chunk.internal_to_pump_bytes();
        let loaded =
            ChunkData::internal_from_pump_bytes(&full, Vector2::new(0, 0)).map_err(|_| "read")?;
        assert_eq!(loaded.internal_to_pump_bytes(), full);
        let mut light = loaded.light_engine.lock().map_err(|_| "loaded light")?;
        assert!(matches!(
            light.block_light[0],
            LightContainer::Full(Cow::Borrowed(_))
        ));
        assert!(matches!(
            light.sky_light[0],
            LightContainer::Full(Cow::Borrowed(_))
        ));
        light.sky_light[0].set(15, 15, 15, 7);
        light.block_light[0].set(0, 0, 0, 1);
        drop(light);
        let changed = loaded.internal_to_pump_bytes();
        assert_eq!(full.len(), changed.len());
        assert_eq!(full.iter().zip(&changed).filter(|(a, b)| a != b).count(), 2);
        let reloaded = ChunkData::internal_from_pump_bytes(&changed, Vector2::new(0, 0))
            .map_err(|_| "reload")?;
        assert_eq!(reloaded.internal_to_pump_bytes(), changed);
        Ok(())
    }

    #[test]
    fn regional_batch_saves_the_blocks_and_timers_together() {
        let lamp_pos = BlockPos::new(1, 64, 3);
        let target_pos = BlockPos::new(5, 64, 3);
        let chunk_position = lamp_pos.chunk_position();
        let lamp = &Block::REDSTONE_LAMP;
        let target = &Block::TARGET;
        let lit = RedstoneOreLikeProperties { lit: true }.to_state_id(lamp);
        let dark = RedstoneOreLikeProperties { lit: false }.to_state_id(lamp);
        let powered = TargetProperties { r#power: 15 }.to_state_id(target);
        let inactive = TargetProperties { r#power: 0 }.to_state_id(target);
        let chunk = ChunkData::empty(chunk_position.x, chunk_position.y);
        chunk.set_block_absolute_y(1, 64, 3, lit);
        chunk.set_block_absolute_y(5, 64, 3, powered);
        for (position, value, priority) in [
            (target_pos, target, TickPriority::Normal),
            (lamp_pos, lamp, TickPriority::High),
        ] {
            chunk.block_ticks.schedule_tick(
                &ScheduledTick {
                    position,
                    value,
                    delay: 0,
                    priority,
                },
                0,
            );
        }
        assert_eq!(chunk.block_ticks.advance(), Some(target));

        let check_save = |lamp_state, target_state, has_timer| {
            for bytes in [chunk.internal_to_bytes(), chunk.internal_to_pump_bytes()] {
                let saved = ChunkData::internal_from_bytes(&bytes, chunk_position).unwrap();
                assert_eq!(
                    saved.section.get_block_absolute_y(1, 64, 3),
                    Some(lamp_state)
                );
                assert_eq!(
                    saved.section.get_block_absolute_y(5, 64, 3),
                    Some(target_state)
                );
                assert_eq!(saved.block_ticks.is_scheduled(lamp_pos, lamp), has_timer);
                assert_eq!(
                    saved.block_ticks.is_scheduled(target_pos, target),
                    has_timer
                );
            }
        };
        assert_eq!(
            chunk.apply_ready_block_properties(2, |block, _, _, read| {
                if block == lamp {
                    Some(dark)
                } else {
                    read(BlockPos::new(16, 64, 3))
                }
            }),
            None
        );
        check_save(lit, powered, true);

        assert_eq!(
            chunk.apply_ready_block_properties(2, |block, _, _, read| {
                assert_eq!(read(lamp_pos), Some(lit));
                Some(if block == lamp { dark } else { inactive })
            }),
            Some(vec![(lamp_pos, lit, dark), (target_pos, powered, inactive)])
        );
        check_save(dark, inactive, false);
    }

    #[test]
    fn java_26_3_chunk_saves_current_palette_keys() {
        let source = include_bytes!("../../../tests/fixtures/java26_3/chunk_0_0.nbt");
        let chunk = ChunkData::internal_from_bytes(source, Vector2::new(0, 0)).unwrap();
        assert_eq!(
            chunk.section.get_block_absolute_y(2, -60, 2),
            Some(Block::DIAMOND_BLOCK.default_state.id)
        );
        let bytes = chunk.internal_to_bytes();
        let mut cursor = std::io::Cursor::new(bytes.as_ref());
        let mut reader = sculith_nbt::deserializer::NbtReadHelperJava::new(&mut cursor);
        let saved = sculith_nbt::Nbt::read(&mut reader).unwrap();
        let sections = saved.get_list("sections").unwrap();
        let mut has_marker = false;
        for section in sections {
            let palette = section
                .extract_compound()
                .unwrap()
                .get_compound("block_states")
                .unwrap()
                .get_list("palette")
                .unwrap();
            for entry in palette {
                let entry = entry.extract_compound().unwrap();
                let name = entry.get_string("id").unwrap();
                has_marker |= name == "minecraft:diamond_block";
                assert!(!entry.has("Name"));
                assert!(!entry.has("Properties"));
                if name == "minecraft:grass_block" {
                    assert_eq!(
                        entry
                            .get_compound("properties")
                            .unwrap()
                            .get_string("snowy"),
                        Some("false")
                    );
                }
            }
        }
        assert!(has_marker);
    }

    fn test_section(y: i32, block: &str, with_biomes: bool) -> NbtCompound {
        let mut block_states = NbtCompound::new();
        let mut air = NbtCompound::new();
        air.put_string("Name", "minecraft:air".to_string());
        let mut solid = NbtCompound::new();
        solid.put_string("Name", block.to_string());
        block_states.put(
            "palette",
            NbtTag::List(vec![NbtTag::Compound(air), NbtTag::Compound(solid)]),
        );
        block_states.put("data", NbtTag::LongArray(vec![1; 256]));

        let mut section = NbtCompound::new();
        section.put_int("Y", y);
        section.put("block_states", NbtTag::Compound(block_states));
        if with_biomes {
            let mut biomes = NbtCompound::new();
            biomes.put(
                "palette",
                NbtTag::List(vec![NbtTag::String("minecraft:plains".into())]),
            );
            section.put("biomes", NbtTag::Compound(biomes));
        }
        section
    }

    fn test_chunk(sections: Vec<NbtCompound>) -> sculith_nbt::Nbt {
        let mut root = NbtCompound::new();
        root.put_int("DataVersion", 5023);
        root.put_int("xPos", 0);
        root.put_int("zPos", 0);
        root.put_string("Status", "minecraft:full".to_string());
        root.put(
            "sections",
            NbtTag::List(sections.into_iter().map(NbtTag::Compound).collect()),
        );
        sculith_nbt::Nbt::new(String::new(), root)
    }

    fn biome_section(names: &[&str], words: Vec<i64>) -> NbtCompound {
        let mut biomes = NbtCompound::new();
        biomes.put_list(
            "palette",
            names
                .iter()
                .map(|name| NbtTag::String(format!("minecraft:{name}").into()))
                .collect(),
        );
        if !words.is_empty() {
            biomes.put("data", NbtTag::LongArray(words));
        }
        let mut section = test_section(0, "minecraft:stone", false);
        section.put_compound("biomes", biomes);
        section
    }

    fn assert_unreadable_biomes(source: sculith_nbt::Nbt) {
        for bytes in [source.clone().write(), source.write_unnamed()] {
            assert!(matches!(
                ChunkData::from_bytes(&bytes, Vector2::new(0, 0)),
                Err(ChunkReadingError::ParsingError(
                    ChunkParsingError::ErrorDeserializingChunk(reason)
                )) if reason.contains("biome")
            ));
        }
    }

    #[test]
    fn block_biomes_never_load_as_the_first_64_samples() {
        // Only block 4095 differs. The quart decoder used to lose it on save.
        let mut words = vec![0; 64];
        words[63] = i64::MIN;
        let names = ["plains", "desert"];
        let section = biome_section(&names, words);
        for version in [Some(5136), Some(5141), Some(WORLD_DATA_VERSION), None] {
            let mut source = test_chunk(vec![section.clone()]);
            if let Some(version) = version {
                source.root_tag.put_int("DataVersion", version);
            } else {
                source.root_tag.child_tags.remove("DataVersion");
            }
            assert_unreadable_biomes(source);
        }

        // A truncated block container can have exactly the quart array length.
        let mut truncated = test_chunk(vec![biome_section(&names, vec![1])]);
        truncated.root_tag.put_int("DataVersion", 5116);
        assert_unreadable_biomes(truncated);
        let mut unknown = test_chunk(vec![biome_section(&["unknown_biome"], Vec::new())]);
        unknown.root_tag.put_int("DataVersion", 5141);
        assert_unreadable_biomes(unknown);
    }

    #[test]
    fn mixed_region_conversion_preserves_unsupported_biome_bytes()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::chunk::io::{
            RegionFile,
            converter::{RegionFormat, convert_region},
        };
        use anvil::AnvilRegion;
        use pump::PumpFile;
        use sculith_config::chunk::{AnvilChunkConfig, ChunkConfig};

        let dir = tempfile::tempdir()?;
        let pos = Vector2::new(0, 0);
        let path = dir.path().join(AnvilRegion::file_name(pos));
        let mut newer = test_chunk(vec![biome_section(&["plains", "desert"], vec![1; 64])]);
        newer.root_tag.put_int("DataVersion", 5141);
        let original = newer.write();
        let mut supported = test_chunk(vec![test_section(0, "minecraft:stone", true)]);
        supported.root_tag.put_int("xPos", 1);
        let config = AnvilChunkConfig::default();
        let mut region = AnvilRegion::open(&path, pos)?;
        region.stage_chunk(0, AnvilRegion::encode_chunk(original.clone(), &config)?);
        region.stage_chunk(1, AnvilRegion::encode_chunk(supported.write(), &config)?);
        region.flush(true)?;
        drop(region);

        convert_region(&path, RegionFormat::Anvil, pos, &ChunkConfig::Pump, false)?;
        let pump = PumpFile::open(&dir.path().join(PumpFile::file_name(pos)), pos)?;
        let read = |index| {
            let raw = pump
                .read_chunk(index)?
                .ok_or(ChunkReadingError::ChunkNotExist)?;
            PumpFile::decode_chunk(raw)
        };
        let preserved = read(0)?;
        assert_eq!(preserved, original);
        assert!(matches!(
            ChunkData::from_bytes(&preserved, pos),
            Err(ChunkReadingError::ParsingError(_))
        ));
        let converted = read(1)?;
        assert!(converted.starts_with(&pump::PUMP_CHUNK_MAGIC));
        ChunkData::from_bytes(&converted, Vector2::new(1, 0))?;
        Ok(())
    }

    #[test]
    fn noise_biomes_never_fall_back_to_an_empty_chunk() {
        let mut section = test_section(-1, "minecraft:stone", true);
        let mut noise = NbtCompound::new();
        noise.put_list("palette", vec![NbtTag::String("minecraft:desert".into())]);
        section.put_compound("noise_biomes", noise);
        let mut source = test_chunk(vec![section, test_section(0, "minecraft:air", true)]);
        // A section below yPos would be skipped by the normal palette loop.
        source.root_tag.put_int("yPos", 0);
        assert_unreadable_biomes(source);

        let mut partial = test_chunk(vec![test_section(0, "minecraft:air", true)]);
        partial
            .root_tag
            .put_string("status", "minecraft:noise_biomes".into());
        assert_unreadable_biomes(partial);
    }

    #[test]
    fn quart_padding_and_uniform_block_biomes_survive_storage() -> Result<(), ChunkParsingError> {
        use sculith_data::biome::Biome;

        // Five entries need three bits. The last quart occupies a fourth word.
        let names = ["plains", "desert", "forest", "ocean", "frozen_ocean"];
        let quart = test_chunk(vec![biome_section(&names, vec![0, 0, 0, 4])]);
        let mut uniform = test_chunk(vec![biome_section(&["frozen_ocean"], Vec::new())]);
        uniform.root_tag.put_int("DataVersion", 5141);
        let pos = Vector2::new(0, 0);
        for (source, first) in [(quart, Biome::PLAINS.id), (uniform, Biome::FROZEN_OCEAN.id)] {
            let chunk = ChunkData::internal_from_bytes(&source.write(), pos)?;
            for bytes in [chunk.internal_to_bytes(), chunk.internal_to_pump_bytes()] {
                let saved = ChunkData::internal_from_bytes(&bytes, pos)?;
                assert_eq!(
                    saved.section.get_rough_biome_absolute_y(0, 0, 0),
                    Some(first)
                );
                assert_eq!(
                    saved.section.get_rough_biome_absolute_y(15, 15, 15),
                    Some(Biome::FROZEN_OCEAN.id)
                );
            }
        }
        Ok(())
    }

    #[test]
    fn terrain_progress_survives_each_storage_format() -> Result<(), Box<dyn std::error::Error>> {
        use crate::{
            chunk_system::chunk_state::{Chunk, StagedChunkEnum as Stage},
            generation::{get_world_gen, proto_chunk::ProtoChunk},
        };
        use sculith_config::lighting::LightingEngineConfig;
        use sculith_data::dimension::Dimension;
        use sculith_util::{math::vector3::Vector3, world_seed::Seed};

        let world = get_world_gen(
            Seed(0),
            Dimension::OVERWORLD,
            false,
            Vec::new(),
            String::new(),
        );
        let pos = Vector2::new(274, -57);
        let cell = Vector3::new(4399, -35, -898);
        for stage in [
            Stage::Noise,
            Stage::Surface,
            Stage::Carvers,
            Stage::Features,
        ] {
            let mut proto = ProtoChunk::new(pos.x, pos.y, &world);
            proto.stage = stage;
            // A neighbor's ore vein can reach a carved column before its own features run.
            proto.set_block_state(cell.x, cell.y, cell.z, Block::TUFF.default_state);
            let mut staged = Chunk::Proto(Box::new(proto));
            staged.upgrade_to_level_chunk(&Dimension::OVERWORLD, &LightingEngineConfig::Default);
            let Chunk::Level(chunk) = staged else {
                return Err("expected a snapshot for storage".into());
            };
            for (format, saved) in [
                ("Anvil", chunk.internal_to_bytes()),
                ("Pump", chunk.internal_to_pump_bytes()),
            ] {
                let restored = ChunkData::internal_from_bytes(&saved, pos)?;
                let resumed = ProtoChunk::from_chunk_data(&restored, &world);
                assert_eq!(resumed.stage, stage, "{format}");
                assert_eq!(
                    resumed.get_block_state(&cell),
                    Block::TUFF.default_state.id,
                    "{format}"
                );
            }
        }
        Ok(())
    }

    #[test]
    fn terrain_progress_reads_legacy_steps_and_unspecified_terrain()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::{
            chunk_system::chunk_state::StagedChunkEnum as Stage,
            generation::{get_world_gen, proto_chunk::ProtoChunk},
        };
        use sculith_data::dimension::Dimension;
        use sculith_util::world_seed::Seed;

        let world = get_world_gen(
            Seed(0),
            Dimension::OVERWORLD,
            false,
            Vec::new(),
            String::new(),
        );
        for (name, expected) in [
            ("terrain", Stage::Noise),
            ("noise", Stage::Noise),
            ("surface", Stage::Surface),
            ("carvers", Stage::Carvers),
        ] {
            for field in ["status", "Status"] {
                let mut saved = test_chunk(vec![test_section(-1, "minecraft:stone", true)]);
                saved.root_tag.put_int("yPos", -4);
                saved
                    .root_tag
                    .put_string(field, format!("minecraft:{name}"));
                let data = ChunkData::internal_from_bytes(&saved.write(), Vector2::new(0, 0))?;
                let resumed = ProtoChunk::from_chunk_data(&data, &world);
                assert_eq!(resumed.stage, expected, "{field}={name}");
                // Stone reaches Y=-1 at x=0. At x=1 the entire column is air.
                assert_eq!(resumed.top_block_height_exclusive(0, 0), 0);
                assert_eq!(resumed.top_block_wg_height_exclusive(0, 0), 0);
                assert_eq!(resumed.top_motion_blocking_block_height_exclusive(0, 0), 0);
                assert_eq!(
                    resumed.top_motion_blocking_block_no_leaves_height_exclusive(0, 0),
                    0
                );
                assert_eq!(resumed.top_block_wg_height_exclusive(1, 0), -64);
            }
        }
        Ok(())
    }

    #[test]
    fn terrain_progress_rejects_unknown_steps() -> Result<(), Box<dyn std::error::Error>> {
        let pos = Vector2::new(0, 0);
        let mut saved = test_chunk(vec![test_section(-1, "minecraft:stone", true)]);
        saved
            .root_tag
            .put_string("Status", "minecraft:terrain".to_owned());
        let chunk = ChunkData::internal_from_bytes(&saved.clone().write(), pos)?;
        let mut pump = chunk.internal_to_pump_bytes().to_vec();
        // Magic, version, four i32 fields and the status precede the flags.
        let flag_index = pump::PUMP_CHUNK_MAGIC.len() + 1 + 4 * size_of::<i32>() + 1;
        let flags = pump.get_mut(flag_index).ok_or("missing Pump flags")?;
        assert_eq!(*flags >> PUMP_TERRAIN_SHIFT, 0);
        *flags |= 3 << PUMP_TERRAIN_SHIFT;
        assert!(ChunkData::internal_from_bytes(&pump, pos).is_err());
        for tag in [
            NbtTag::Int(3),
            NbtTag::Int(-1),
            NbtTag::String("unknown".into()),
        ] {
            saved.root_tag.put(TERRAIN_STEP_TAG, tag);
            assert!(ChunkData::internal_from_bytes(&saved.clone().write(), pos).is_err());
        }
        Ok(())
    }

    #[test]
    fn java_chunk_status_survives_new_and_legacy_worlds() -> Result<(), Box<dyn std::error::Error>>
    {
        use sculith_nbt::deserializer::NbtReadHelperJava;
        let pos = Vector2::new(0, 0);
        let mut source = test_chunk(vec![test_section(-1, "minecraft:stone", true)]);
        let legacy = ChunkData::internal_from_bytes(&source.clone().write(), pos)?;
        assert_eq!(legacy.status, ChunkStatus::Full);
        source.root_tag.child_tags.remove("Status");
        source.root_tag.put_int("DataVersion", 5141);
        source
            .root_tag
            .put_string("status", "minecraft:full".to_owned());
        let loaded = ChunkData::internal_from_bytes(&source.write(), pos)?;
        assert_eq!(loaded.status, ChunkStatus::Full);
        let bytes = loaded.internal_to_bytes();
        let mut reader = NbtReadHelperJava::new(std::io::Cursor::new(bytes.as_ref()));
        let saved = sculith_nbt::Nbt::read(&mut reader)?;
        for key in ["status", "Status"] {
            assert_eq!(saved.root_tag.get_string(key), Some("minecraft:full"));
        }
        Ok(())
    }

    #[test]
    fn ice_caves_round_trip_in_a_mixed_anvil_and_pump_palette() -> Result<(), ChunkParsingError> {
        let mut section = test_section(-1, "minecraft:stone", false);
        let mut biomes = NbtCompound::new();
        let names = ["ice_spikes", "ice_caves", "plains", "wooded_badlands"];
        biomes.put_list(
            "palette",
            names
                .into_iter()
                .map(|name| NbtTag::String(format!("minecraft:{name}").into()))
                .collect(),
        );
        // The first four quart cells have two-bit indices 0, 1, 2, 3 along X.
        biomes.put("data", NbtTag::LongArray(vec![0b11_10_01_00, 0]));
        section.put_compound("biomes", biomes);
        let mut source = test_chunk(vec![section]);
        source.root_tag.put_int("DataVersion", WORLD_DATA_VERSION);
        let position = Vector2::new(0, 0);
        let check = |chunk: &ChunkData| {
            for (x, id) in [27, 67, 41, 66].into_iter().enumerate() {
                assert_eq!(
                    chunk.section.get_rough_biome_absolute_y(x * 4, -16, 0),
                    Some(id)
                );
            }
        };

        let chunk = ChunkData::internal_from_bytes(&source.write(), position)?;
        check(&chunk);
        let restored =
            ChunkData::internal_from_pump_bytes(&chunk.internal_to_pump_bytes(), position)?;
        check(&restored);
        let saved = restored.internal_to_bytes();
        let name = b"minecraft:ice_caves";
        assert!(saved.windows(name.len()).any(|window| window == name));
        check(&ChunkData::internal_from_bytes(&saved, position)?);
        Ok(())
    }

    #[test]
    fn pump_biome_ids_before_ice_caves_still_resolve() -> Result<(), ChunkParsingError> {
        use sculith_data::chunk::Biome;

        // A v1 column encoded independently of the current biome registry.
        // Inserting ice_caves alphabetically would shift IDs starting at 27.
        let mut raw = b"PCHK".to_vec();
        raw.put_u8(1);
        raw.put_i32(5023);
        raw.put_i32(0);
        raw.put_i32(0);
        raw.put_i32(-64);
        raw.put_u8(9); // full
        raw.put_u8(0); // no optional fields
        raw.put_u64(0); // inhabited time
        raw.put_u16(4);
        for id in [27, 41, 54, 66] {
            // Homogeneous air, homogeneous biome, no light arrays.
            raw.extend_from_slice(&[0, 0, 0, 0, id, 0]);
        }
        raw.extend_from_slice(&[0; 12]); // no ticks or block entities

        let loaded = ChunkData::internal_from_bytes(&raw, Vector2::new(0, 0))?;
        for (y, name) in [
            (-64, "ice_spikes"),
            (-48, "plains"),
            (-32, "sulfur_caves"),
            (-16, "wooded_badlands"),
        ] {
            let id = loaded.section.get_rough_biome_absolute_y(0, y, 0);
            assert_eq!(
                id.and_then(Biome::from_id).map(|biome| biome.registry_id),
                Some(name)
            );
        }
        Ok(())
    }

    #[test]
    fn anvil_chunk_rewrites_legacy_custom_data_under_the_current_key()
    -> Result<(), Box<dyn std::error::Error>> {
        let position = Vector2::new(0, 0);
        let mut source = test_chunk(vec![test_section(-4, "minecraft:stone", true)]);
        for (tag, value) in [
            ("BukkitValues", 1),
            ("PumpkinCustomData", 2),
            (CUSTOM_DATA_TAG, 3),
        ] {
            let mut custom = NbtCompound::new();
            custom.put_int("example:counter", value);
            source.root_tag.put_compound(tag, custom);

            let chunk = ChunkData::internal_from_bytes(&source.clone().write(), position)?;
            let bytes = chunk.internal_to_bytes();
            let mut cursor = std::io::Cursor::new(bytes.as_ref());
            let mut reader = sculith_nbt::deserializer::NbtReadHelperJava::new(&mut cursor);
            let saved = sculith_nbt::Nbt::read(&mut reader)?;
            assert_eq!(
                saved
                    .get_compound(CUSTOM_DATA_TAG)
                    .and_then(|custom| custom.get_int("example:counter")),
                Some(value)
            );
            assert!(!saved.has("PumpkinCustomData"));
            assert!(!saved.has("BukkitValues"));
        }
        Ok(())
    }

    #[test]
    fn chunk_without_y_pos_uses_the_lowest_biome_section() {
        use crate::chunk::ChunkData;
        use sculith_util::math::vector2::Vector2;

        // The datafixer writes Y as an int, so the test must too.
        let bytes = test_chunk(vec![test_section(-4, "minecraft:stone", true)]).write();
        let chunk =
            ChunkData::from_bytes(&bytes, Vector2::new(0, 0)).expect("chunk without yPos parses");
        assert_eq!(
            chunk.section.get_block_absolute_y(0, -64, 0),
            Some(Block::STONE.default_state.id)
        );
    }

    #[test]
    fn chunk_with_int_y_sections_keeps_every_section() {
        use crate::chunk::ChunkData;
        use sculith_util::math::vector2::Vector2;

        let bytes = test_chunk(vec![
            test_section(-4, "minecraft:stone", true),
            test_section(0, "minecraft:dirt", true),
        ])
        .write();
        let chunk = ChunkData::from_bytes(&bytes, Vector2::new(0, 0)).expect("int Y chunk parses");
        assert_eq!(
            chunk.section.get_block_absolute_y(0, -64, 0),
            Some(Block::STONE.default_state.id)
        );
        assert_eq!(
            chunk.section.get_block_absolute_y(0, 0, 0),
            Some(Block::DIRT.default_state.id)
        );
    }

    #[test]
    fn chunk_with_mixed_numeric_y_tags_keeps_sections() {
        use crate::chunk::ChunkData;
        use sculith_util::math::vector2::Vector2;

        // What a real upgraded chunk looks like: the map's own sections store Y
        // as a byte, the datafixer writes ints. The int section must still land
        // at its own height instead of collapsing to Y = 0.
        let mut byte_section = test_section(-4, "minecraft:air", true);
        byte_section.put_byte("Y", -4);

        let bytes = test_chunk(vec![
            byte_section,
            test_section(0, "minecraft:stone", true),
            test_section(4, "minecraft:dirt", true),
        ])
        .write();
        let chunk =
            ChunkData::from_bytes(&bytes, Vector2::new(0, 0)).expect("mixed Y chunk parses");
        assert_eq!(
            chunk.section.get_block_absolute_y(0, 0, 0),
            Some(Block::STONE.default_state.id)
        );
        assert_eq!(
            chunk.section.get_block_absolute_y(0, 64, 0),
            Some(Block::DIRT.default_state.id)
        );
    }

    #[test]
    fn fallback_ignores_light_only_sections_below_zero() {
        use crate::chunk::ChunkData;
        use sculith_util::math::vector2::Vector2;

        // Old worlds keep a light grid at Y = -1 after the upgrade. It has no
        // biomes and must not decide where the chunk starts.
        let mut light_section = NbtCompound::new();
        light_section.put_byte("Y", -1);
        light_section.put(
            "BlockLight",
            NbtTag::ByteArray(vec![0x0Fi8; 2048].into_boxed_slice()),
        );

        let bytes = test_chunk(vec![
            light_section,
            test_section(0, "minecraft:stone", true),
        ])
        .write();
        let chunk =
            ChunkData::from_bytes(&bytes, Vector2::new(0, 0)).expect("light section ignored");
        assert_eq!(
            chunk.section.get_block_absolute_y(0, 0, 0),
            Some(Block::STONE.default_state.id)
        );
        assert_eq!(chunk.section.get_block_absolute_y(0, -1, 0), None);
    }

    #[test]
    fn fallback_never_goes_above_zero() {
        use crate::chunk::ChunkData;
        use sculith_util::math::vector2::Vector2;

        let bytes = test_chunk(vec![test_section(1, "minecraft:stone", true)]).write();
        let chunk = ChunkData::from_bytes(&bytes, Vector2::new(0, 0)).expect("caps at zero");
        // The only section sits at Y=1, so the cap has to bring the chunk down
        // to Y=0. Without the cap the chunk would start at Y=1 and a block at
        // Y=0 would be out of range.
        assert_eq!(
            chunk.section.get_block_absolute_y(0, 0, 0),
            Some(Block::AIR.default_state.id)
        );
        assert_eq!(
            chunk.section.get_block_absolute_y(0, 16, 0),
            Some(Block::STONE.default_state.id)
        );
    }

    #[test]
    fn chunk_without_y_pos_or_biomes_still_fails() {
        use crate::chunk::ChunkData;
        use sculith_util::math::vector2::Vector2;

        let mut light_section = NbtCompound::new();
        light_section.put_byte("Y", -1);
        light_section.put(
            "BlockLight",
            NbtTag::ByteArray(vec![0x0Fi8; 2048].into_boxed_slice()),
        );

        let bytes = test_chunk(vec![light_section]).write();
        let Err(error) = ChunkData::from_bytes(&bytes, Vector2::new(0, 0)) else {
            panic!("chunk without yPos and without biomes must fail");
        };
        assert!(format!("{error:?}").contains("Missing yPos"));
    }

    #[test]
    fn extract_u16_array_from_vanilla_compound_palette() {
        let mut entry1 = NbtCompound::new();
        entry1.put_string("Name", "minecraft:stone".to_string());

        let mut entry2 = NbtCompound::new();
        entry2.put_string("Name", "minecraft:repeater".to_string());
        let mut props = NbtCompound::new();
        props.put_string("facing", "north".to_string());
        props.put_string("delay", "2".to_string());
        props.put_string("locked", "false".to_string());
        props.put_string("powered", "false".to_string());
        entry2.put_compound("Properties", props);

        let list_tag = NbtTag::List(vec![NbtTag::Compound(entry1), NbtTag::Compound(entry2)]);
        let result = extract_u16_array(&list_tag).expect("should extract palette");

        assert_eq!(result.len(), 2);
        assert_eq!(result[0], Block::STONE.default_state.id);

        let repeater_state = Block::REPEATER
            .from_properties(&[
                sculith_data::Property::Facing(sculith_data::block_properties::Facing::North),
                sculith_data::Property::Delay(2),
                sculith_data::Property::Locked(false),
                sculith_data::Property::Powered(false),
            ])
            .to_state_id(&Block::REPEATER);
        assert_eq!(result[1], repeater_state);
    }

    #[test]
    fn extract_u8_array_from_vanilla_string_palette() {
        let list_tag = NbtTag::List(vec![
            NbtTag::String("minecraft:plains".to_string().into()),
            NbtTag::String("minecraft:the_void".to_string().into()),
        ]);
        let result = extract_u8_array(&list_tag).expect("should extract biome palette");

        assert_eq!(result.len(), 2);
        assert_eq!(
            result[0],
            sculith_data::biome::Biome::from_name("plains").unwrap().id
        );
        assert_eq!(
            result[1],
            sculith_data::biome::Biome::from_name("the_void")
                .unwrap()
                .id
        );
    }
}
