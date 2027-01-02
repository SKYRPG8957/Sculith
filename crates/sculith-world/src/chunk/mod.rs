use crate::chunk::format::LightContainer;
use crate::lighting::runtime::sky_light_to_neighbor;
use crate::lighting::{SkyShape, sky_filter};
use crate::tick::{OrderedTick, ScheduledTick, scheduler::ChunkTickScheduler};
use palette::{BiomePalette, BlockPalette, has_random_ticking_fluid};
use rustc_hash::{FxHashMap, FxHashSet};
use sculith_data::block_properties::{blocks_movement, has_random_ticks, is_air};
use sculith_data::chunk::ChunkStatus;
use sculith_data::fluid::Fluid;
use sculith_data::tag::Block::MINECRAFT_LEAVES;
use sculith_data::{Block, BlockDirection, BlockState, BlockStateId};
use sculith_nbt::compound::NbtCompound;
use sculith_util::math::{position::BlockPos, vector3::Vector3};

use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU64;
use std::sync::{MutexGuard, RwLock, RwLockReadGuard, RwLockWriteGuard, TryLockError};
use thiserror::Error;

pub mod biome;
use biome::BiomeSection;
mod build_access;
pub use build_access::BuildAccess;
mod paired_change;
pub use paired_change::BlockChange;
mod deferred_fluid;
pub mod format;
pub mod io;
pub mod palette;
mod regional_fluid;
mod structure_spawns;
pub use regional_fluid::{DownwardWaterTick, RegionalFluid, RegionalFluidTick, RegionalWaterTick};
pub(crate) use structure_spawns::SavedStructures;
pub use structure_spawns::structure_spawners;

// TODO
pub const CHUNK_WIDTH: usize = BlockPalette::SIZE;
pub const CHUNK_AREA: usize = CHUNK_WIDTH * CHUNK_WIDTH;
pub const BIOME_VOLUME: usize = BiomePalette::VOLUME;
pub const SUBCHUNK_VOLUME: usize = CHUNK_AREA * CHUNK_WIDTH;

#[derive(Error, Debug)]
pub enum ChunkReadingError {
    #[error("Io error: {0}")]
    IoError(std::io::Error),
    #[error("Invalid header")]
    InvalidHeader,
    #[error("Region is invalid")]
    RegionIsInvalid,
    #[error("Compression error {0}")]
    Compression(CompressionError),
    #[error("Tried to read chunk which does not exist")]
    ChunkNotExist,
    #[error("Failed to parse chunk from bytes: {0}")]
    ParsingError(ChunkParsingError),
}

#[derive(Error, Debug)]
pub enum ChunkWritingError {
    #[error("Io error: {0}")]
    IoError(std::io::Error),
    #[error("Compression error {0}")]
    Compression(CompressionError),
    #[error("Chunk serializing error: {0}")]
    ChunkSerializingError(String),
}

#[derive(Error, Debug)]
pub enum CompressionError {
    #[error("Compression scheme not recognised")]
    UnknownCompression,
    #[error("Error while working with zlib compression: {0}")]
    ZlibError(std::io::Error),
    #[error("Error while working with Gzip compression: {0}")]
    GZipError(std::io::Error),
    #[error("Error while working with LZ4 compression: {0}")]
    LZ4Error(std::io::Error),
    #[error("Error while working with zstd compression: {0}")]
    ZstdError(std::io::Error),
}

// Clone here cause we want to clone a snapshot of the chunk so we don't block writing for too long
pub struct ChunkData {
    pub section: ChunkSections,
    /// See `https://minecraft.wiki/w/Heightmap` for more info
    pub heightmap: std::sync::Mutex<ChunkHeightmaps>,
    pub x: i32,
    pub z: i32,
    pub block_ticks: ChunkTickScheduler<&'static Block>,
    pub fluid_ticks: ChunkTickScheduler<&'static Fluid>,
    pub pending_block_entities: std::sync::Mutex<FxHashMap<BlockPos, NbtCompound>>,
    /// Published Bedrock block actor changes, pinned by the pending-block-entity lock.
    pub block_actor_revision: AtomicU64,
    pub light_engine: std::sync::Mutex<ChunkLight>,
    pub light_populated: AtomicBool,
    pub status: ChunkStatus,
    pub blending_data: Option<crate::generation::blender::blending_data::BlendingData>,
    pub dirty: AtomicBool,
    pub inhabited_time: AtomicU64,
    pub custom_data: std::sync::Mutex<NbtCompound>,
}

pub struct ChunkEntityData {
    /// Chunk X
    pub x: i32,
    /// Chunk Z
    pub z: i32,
    pub data: std::sync::Mutex<Vec<NbtCompound>>,
    /// Set once the serialized entities have been consumed and spawned. From then on the
    /// live entity list is the source of truth and `data` is rebuilt from it on every save.
    pub live: AtomicBool,

    pub dirty: AtomicBool,
}

pub type BedrockSectionBlobs = std::sync::Arc<[(u64, bytes::Bytes)]>;

/// Palettes of a live chunk plus their last Bedrock wire representation.
/// Taking a palette write lock changes its generation before the lock is released.
pub struct SectionPalettes<P> {
    palettes: RwLock<Box<[P]>>,
    revision: AtomicU64,
    tick_layers: AtomicU64,
    wire: [std::sync::Mutex<Option<(u64, BedrockSectionBlobs)>>; 2],
}

impl<P> SectionPalettes<P> {
    #[must_use]
    pub fn new(palettes: Box<[P]>) -> Self {
        Self {
            palettes: RwLock::new(palettes),
            revision: AtomicU64::new(0),
            tick_layers: AtomicU64::new(0),
            wire: Default::default(),
        }
    }

    pub fn read(&self) -> std::sync::LockResult<std::sync::RwLockReadGuard<'_, Box<[P]>>> {
        self.palettes.read()
    }

    pub fn write(&self) -> std::sync::LockResult<std::sync::RwLockWriteGuard<'_, Box<[P]>>> {
        let guard = self.palettes.write();
        self.mark_changed();
        guard
    }

    pub(crate) fn try_read(&self) -> Option<RwLockReadGuard<'_, Box<[P]>>> {
        match self.palettes.try_read() {
            Ok(guard) => Some(guard),
            Err(TryLockError::Poisoned(error)) => Some(error.into_inner()),
            Err(TryLockError::WouldBlock) => None,
        }
    }

    fn try_write_unmarked(&self) -> Option<RwLockWriteGuard<'_, Box<[P]>>> {
        match self.palettes.try_write() {
            Ok(guard) => Some(guard),
            Err(TryLockError::Poisoned(error)) => Some(error.into_inner()),
            Err(TryLockError::WouldBlock) => None,
        }
    }

    fn mark_changed(&self) {
        self.tick_layers
            .store(0, std::sync::atomic::Ordering::Release);
        self.revision
            .fetch_add(1, std::sync::atomic::Ordering::Release);
    }

    pub fn bedrock_blobs(
        &self,
        encode: impl FnOnce(&[P]) -> std::io::Result<Vec<(u64, bytes::Bytes)>>,
    ) -> std::io::Result<BedrockSectionBlobs> {
        self.bedrock_blobs_for_protocol(false, encode)
    }

    // A revision can have different palette bytes and blob hashes on each protocol.
    pub fn bedrock_blobs_for_protocol(
        &self,
        legacy: bool,
        encode: impl FnOnce(&[P]) -> std::io::Result<Vec<(u64, bytes::Bytes)>>,
    ) -> std::io::Result<BedrockSectionBlobs> {
        let palettes = self
            .read()
            .map_err(|_| std::io::Error::other("palette lock poisoned"))?;
        let revision = self.revision.load(std::sync::atomic::Ordering::Relaxed);
        let mut cache = self.wire[usize::from(legacy)]
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some((saved, bytes)) = cache.as_ref()
            && *saved == revision
        {
            return Ok(bytes.clone());
        }
        let bytes: BedrockSectionBlobs = encode(&palettes)?.into();
        *cache = Some((revision, bytes.clone()));
        Ok(bytes)
    }
}

#[derive(Clone, Copy)]
pub(crate) struct RandomTickLayers(u32);

impl RandomTickLayers {
    pub(crate) const fn at(self, y: usize) -> (bool, bool) {
        let flags = self.0 >> (2 * y);
        (flags & 1 != 0, flags & 2 != 0)
    }
}

impl SectionPalettes<BlockPalette> {
    /// Cache one section when it is the only source of random ticks. The high
    /// word is the section mask, the low word holds the layer flags. An
    /// uncacheable grid is remembered until the next palette write.
    pub(crate) fn single_tick_section(&self, mask: u32) -> Option<RandomTickLayers> {
        use std::sync::atomic::Ordering::{Acquire, Release};

        if !mask.is_power_of_two() {
            return None;
        }
        let key = u64::from(mask) << 32;
        let cached = self.tick_layers.load(Acquire);
        if cached != 0 {
            return (cached >> 32 == u64::from(mask)).then_some(RandomTickLayers(cached as u32));
        }
        // Publish before releasing the read lock. A writer cannot invalidate
        // the summary and then have this reader put the stale flags back.
        let sections = self
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let flags = sections
            .get(mask.trailing_zeros() as usize)?
            .random_tick_layers();
        self.tick_layers.store(
            flags.map_or(u64::MAX, |bits| key | u64::from(bits)),
            Release,
        );
        flags.map(RandomTickLayers)
    }
}

/// Last completed step within the shared Minecraft terrain status. Adjacent
/// features can already have written ore into a carved, unfinished column.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
#[repr(u8)]
pub(crate) enum TerrainStep {
    #[default]
    Noise = 0,
    Surface = 1,
    Carvers = 2,
}

/// Represents pure block data for a chunk.
/// Subchunks are vertical portions of a chunk. They are 16 blocks tall.
/// There are currently 24 subchunks per chunk.
///
/// A chunk can be:
/// - Subchunks: 24 separate subchunks are stored.
pub struct ChunkSections {
    pub count: usize,
    pub block_sections: SectionPalettes<BlockPalette>,
    pub random_tick_sections: RwLock<Option<Box<[RandomTickSectionCache]>>>,
    pub randomly_ticking_mask: std::sync::atomic::AtomicU32,
    pub biome_sections: SectionPalettes<BiomeSection>,
    structure_spawns: std::sync::OnceLock<Box<[structure_spawns::SpawnVolume]>>,
    pub(crate) saved_structures: Option<std::sync::Arc<SavedStructures>>,
    pub(crate) terrain_step: TerrainStep,
    pub min_y: i32,
}

#[derive(Default, Clone, Copy)]
pub struct RandomTickSectionCache {
    pub random_ticking_block_count: u16,
    pub random_ticking_fluid_count: u16,
}

impl RandomTickSectionCache {
    #[must_use]
    pub const fn is_randomly_ticking(&self) -> bool {
        self.random_ticking_block_count > 0 || self.random_ticking_fluid_count > 0
    }
}

impl ChunkSections {
    /// Generations of the two palettes that contribute to a Bedrock terrain packet.
    #[must_use]
    pub fn terrain_revision(&self) -> (u64, u64) {
        use std::sync::atomic::Ordering::Acquire;
        (
            self.block_sections.revision.load(Acquire),
            self.biome_sections.revision.load(Acquire),
        )
    }

    #[cfg(test)]
    #[must_use]
    pub fn dump_blocks(&self) -> Vec<BlockStateId> {
        self.block_sections
            .read()
            .unwrap()
            .iter()
            .flat_map(|section| section.iter())
            .collect()
    }

    #[cfg(test)]
    #[must_use]
    pub fn dump_biomes(&self) -> Vec<u8> {
        self.biome_sections
            .read()
            .unwrap()
            .iter()
            .flat_map(|section| section.quarts().iter())
            .collect()
    }
}

#[derive(Default, Clone)]
pub struct ChunkLight {
    pub sky_light: Box<[LightContainer]>,
    pub block_light: Box<[LightContainer]>,
}

#[derive(Clone, Copy)]
pub(crate) enum RegionalBlockLighting {
    Preserve,
    LocalOpaque { has_skylight: bool },
}

#[derive(Debug, Clone, Copy)]
pub enum ChunkHeightmapType {
    WorldSurface = 0,
    MotionBlocking = 1,
    MotionBlockingNoLeaves = 2,
}
impl TryFrom<usize> for ChunkHeightmapType {
    type Error = &'static str;

    fn try_from(value: usize) -> Result<Self, Self::Error> {
        match value {
            0 => Ok(Self::WorldSurface),
            1 => Ok(Self::MotionBlocking),
            2 => Ok(Self::MotionBlockingNoLeaves),
            _ => Err("Invalid usize value for ChunkHeightmapType. The value should be 0~2."),
        }
    }
}

impl ChunkHeightmapType {
    #[must_use]
    pub fn is_opaque(&self, block_state: &BlockState) -> bool {
        let block = block_state.id.to_block_id();
        match self {
            Self::WorldSurface => !block_state.is_air(),
            Self::MotionBlocking => blocks_movement(block_state, block) || block_state.is_liquid(),
            Self::MotionBlockingNoLeaves => {
                (blocks_movement(block_state, block) || block_state.is_liquid())
                    && !block.has_tag(MINECRAFT_LEAVES)
            }
        }
    }
}

fn retains_block_indexes(old: BlockStateId, new: BlockStateId) -> bool {
    has_random_ticks(old) == has_random_ticks(new)
        && has_random_ticking_fluid(old) == has_random_ticking_fluid(new)
        && old.to_state().block_entity_type == new.to_state().block_entity_type
        && sculith_data::poi_type::PoiType::from_state_id(old.as_u16())
            == sculith_data::poi_type::PoiType::from_state_id(new.as_u16())
}

fn retains_heightmaps(old: &BlockState, new: &BlockState) -> bool {
    [
        ChunkHeightmapType::WorldSurface,
        ChunkHeightmapType::MotionBlocking,
        ChunkHeightmapType::MotionBlockingNoLeaves,
    ]
    .iter()
    .all(|kind| kind.is_opaque(old) == kind.is_opaque(new))
}

fn retains_block_bookkeeping(old: BlockStateId, new: BlockStateId) -> bool {
    retains_block_indexes(old, new)
        && old.to_state().collision_shapes == new.to_state().collision_shapes
        && retains_heightmaps(old.to_state(), new.to_state())
}

#[derive(Debug, Clone)]
pub struct ChunkHeightmaps {
    pub world_surface: Option<Box<[i64]>>,
    pub motion_blocking: Option<Box<[i64]>>,
    pub motion_blocking_no_leaves: Option<Box<[i64]>>,
}

impl ChunkHeightmaps {
    /// Longs a heightmap occupies: 256 columns of 9 bits, 7 columns per long.
    pub const LONGS: usize = 37;

    fn update_for_block(
        &mut self,
        position: Vector3<i32>,
        state: &BlockState,
        min_y: i32,
        get_block: impl Fn(i32) -> &'static BlockState,
    ) {
        for kind in [
            ChunkHeightmapType::WorldSurface,
            ChunkHeightmapType::MotionBlocking,
            ChunkHeightmapType::MotionBlockingNoLeaves,
        ] {
            self.update(
                kind, position.x, position.y, position.z, state, min_y, &get_block,
            );
        }
    }

    pub fn set(&mut self, heightmap: ChunkHeightmapType, x: i32, z: i32, height: i32, min_y: i32) {
        let data = match heightmap {
            ChunkHeightmapType::WorldSurface => &mut self.world_surface,
            ChunkHeightmapType::MotionBlocking => &mut self.motion_blocking,
            ChunkHeightmapType::MotionBlockingNoLeaves => &mut self.motion_blocking_no_leaves,
        };

        let data = data.get_or_insert_with(|| vec![0; Self::LONGS].into_boxed_slice());

        let local_x = (x & 15) as usize;
        let local_z = (z & 15) as usize;
        let column_idx = local_z * 16 + local_x;

        // In Minecraft 1.16+, height is stored as (y - min_y + 1). 0 means below min_y.
        // It uses 9 bits per value, packed such that they do not cross u64 boundaries.
        // 64 / 9 = 7 values per u64.
        let val = (height - min_y + 1).max(0) as u64;

        let array_idx = column_idx / 7;
        let shift = (column_idx % 7) * 9;

        let mask = 0x1FFu64 << shift;

        let mut current = data[array_idx] as u64;
        current = (current & !mask) | ((val & 0x1FF) << shift);
        data[array_idx] = current as i64;
    }

    #[must_use]
    pub fn get(&self, heightmap: ChunkHeightmapType, x: i32, z: i32, min_y: i32) -> i32 {
        let data = match heightmap {
            ChunkHeightmapType::WorldSurface => &self.world_surface,
            ChunkHeightmapType::MotionBlocking => &self.motion_blocking,
            ChunkHeightmapType::MotionBlockingNoLeaves => &self.motion_blocking_no_leaves,
        };

        let Some(data) = data else {
            return min_y - 1;
        };

        let local_x = (x & 15) as usize;
        let local_z = (z & 15) as usize;
        let column_idx = local_z * 16 + local_x;

        let array_idx = column_idx / 7;
        let shift = (column_idx % 7) * 9;

        let current = data[array_idx] as u64;
        let val = (current >> shift) & 0x1FF;

        (val as i32) + min_y - 1
    }

    #[expect(clippy::too_many_arguments)]
    pub fn update<F>(
        &mut self,
        heightmap_type: ChunkHeightmapType,
        local_x: i32,
        local_y: i32,
        local_z: i32,
        block_state: &BlockState,
        min_y: i32,
        get_block: F,
    ) -> bool
    where
        F: Fn(i32) -> &'static BlockState,
    {
        let first_available = self.get(heightmap_type, local_x, local_z, min_y) + 1;
        if local_y <= first_available - 2 {
            return false;
        }

        if heightmap_type.is_opaque(block_state) {
            if local_y >= first_available {
                self.set(heightmap_type, local_x, local_z, local_y, min_y);
                return true;
            }
        } else if first_available - 1 == local_y {
            for y in (min_y..local_y).rev() {
                let state = get_block(y);
                if heightmap_type.is_opaque(state) {
                    self.set(heightmap_type, local_x, local_z, y, min_y);
                    return true;
                }
            }
            self.set(heightmap_type, local_x, local_z, min_y - 1, min_y);
            return true;
        }

        false
    }
}

/// The Heightmap for a completely empty chunk
impl Default for ChunkHeightmaps {
    fn default() -> Self {
        Self {
            motion_blocking: None,
            motion_blocking_no_leaves: None,
            world_surface: None,
        }
    }
}

impl ChunkSections {
    #[must_use]
    pub fn build_random_tick_sections_cache(
        block_sections: &[BlockPalette],
    ) -> (Option<Box<[RandomTickSectionCache]>>, u32) {
        let mut mask = 0;
        let mut has_ticks = false;
        let cache = block_sections
            .iter()
            .enumerate()
            .map(|(i, section)| {
                let (random_ticking_block_count, random_ticking_fluid_count) =
                    section.random_ticking_counts();
                if random_ticking_block_count > 0 || random_ticking_fluid_count > 0 {
                    mask |= 1 << i;
                    has_ticks = true;
                }
                RandomTickSectionCache {
                    random_ticking_block_count,
                    random_ticking_fluid_count,
                }
            })
            .collect::<Vec<_>>()
            .into_boxed_slice();

        if has_ticks {
            (Some(cache), mask)
        } else {
            (None, 0)
        }
    }

    #[must_use]
    pub fn new(num_sections: usize, min_y: i32) -> Self {
        let block_sections = vec![BlockPalette::default(); num_sections].into_boxed_slice();
        let (random_tick_sections, randomly_ticking_mask) =
            Self::build_random_tick_sections_cache(&block_sections);
        let biome_sections =
            vec![BiomeSection::from(BiomePalette::default()); num_sections].into_boxed_slice();

        Self {
            count: num_sections,
            block_sections: SectionPalettes::new(block_sections),
            random_tick_sections: RwLock::new(random_tick_sections),
            randomly_ticking_mask: std::sync::atomic::AtomicU32::new(randomly_ticking_mask),
            biome_sections: SectionPalettes::new(biome_sections),
            structure_spawns: std::sync::OnceLock::new(),
            saved_structures: None,
            terrain_step: TerrainStep::default(),
            min_y,
        }
    }

    #[must_use]
    pub(crate) fn from_palettes(
        block_sections: Box<[BlockPalette]>,
        biome_sections: Box<[BiomePalette]>,
        min_y: i32,
    ) -> Self {
        assert_eq!(
            block_sections.len(),
            biome_sections.len(),
            "block and biome section counts must match"
        );
        let count = block_sections.len();
        let biome_sections = biome_sections
            .into_vec()
            .into_iter()
            .map(BiomeSection::from)
            .collect();
        let (random_tick_sections, randomly_ticking_mask) =
            Self::build_random_tick_sections_cache(&block_sections);

        Self {
            count,
            block_sections: SectionPalettes::new(block_sections),
            random_tick_sections: RwLock::new(random_tick_sections),
            randomly_ticking_mask: std::sync::atomic::AtomicU32::new(randomly_ticking_mask),
            biome_sections: SectionPalettes::new(biome_sections),
            structure_spawns: std::sync::OnceLock::new(),
            saved_structures: None,
            terrain_step: TerrainStep::default(),
            min_y,
        }
    }

    #[must_use]
    pub fn get_block_absolute_y(
        &self,
        relative_x: usize,
        y: i32,
        relative_z: usize,
    ) -> Option<BlockStateId> {
        let y = y - self.min_y;
        if y < 0 {
            None
        } else {
            let relative_y = y as usize;
            self.get_relative_block(relative_x, relative_y, relative_z)
        }
    }

    pub(crate) fn read_block_from_palettes(
        &self,
        palettes: &[BlockPalette],
        relative: Vector3<i32>,
    ) -> Option<BlockStateId> {
        let y = usize::try_from(relative.y.checked_sub(self.min_y)?).ok()?;
        Some(palettes.get(y / BlockPalette::SIZE)?.get(
            relative.x as usize,
            y % BlockPalette::SIZE,
            relative.z as usize,
        ))
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "Local bounding box coordinates and visitor closure"
    )]
    pub fn for_each_non_air_block_in_local_box(
        &self,
        min_x: usize,
        max_x: usize,
        min_y: i32,
        max_y: i32,
        min_z: usize,
        max_z: usize,
        mut visit: impl FnMut(usize, i32, usize, BlockStateId) -> std::ops::ControlFlow<()>,
    ) -> std::ops::ControlFlow<()> {
        let max_x = max_x.min(BlockPalette::SIZE - 1);
        let max_z = max_z.min(BlockPalette::SIZE - 1);
        if min_x > max_x || min_z > max_z || min_y > max_y {
            return std::ops::ControlFlow::Continue(());
        }

        let palettes = self
            .block_sections
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if palettes.is_empty() {
            return std::ops::ControlFlow::Continue(());
        }
        let world_max_y = self.min_y + (palettes.len() * BlockPalette::SIZE) as i32 - 1;
        let y_start = min_y.max(self.min_y);
        let y_end = max_y.min(world_max_y);
        if y_start > y_end {
            return std::ops::ControlFlow::Continue(());
        }

        let first_section = ((y_start - self.min_y) as usize) / BlockPalette::SIZE;
        let last_section = ((y_end - self.min_y) as usize) / BlockPalette::SIZE;
        for (section_idx, section) in palettes
            .iter()
            .enumerate()
            .take(last_section + 1)
            .skip(first_section)
        {
            let section_base_y = self.min_y + (section_idx * BlockPalette::SIZE) as i32;
            let ly_start = (y_start.max(section_base_y) - section_base_y) as usize;
            let ly_end = (y_end.min(section_base_y + BlockPalette::SIZE as i32 - 1)
                - section_base_y) as usize;
            match section {
                BlockPalette::Homogeneous(id) => {
                    if is_air(*id) {
                        continue;
                    }
                    for ly in ly_start..=ly_end {
                        let y = section_base_y + ly as i32;
                        for z in min_z..=max_z {
                            for x in min_x..=max_x {
                                visit(x, y, z, *id)?;
                            }
                        }
                    }
                }
                BlockPalette::Heterogeneous(_) => {
                    for ly in ly_start..=ly_end {
                        let y = section_base_y + ly as i32;
                        for z in min_z..=max_z {
                            for x in min_x..=max_x {
                                let id = section.get(x, ly, z);
                                if !is_air(id) {
                                    visit(x, y, z, id)?;
                                }
                            }
                        }
                    }
                }
            }
        }
        std::ops::ControlFlow::Continue(())
    }

    pub fn set_block_absolute_y(
        &self,
        relative_x: usize,
        y: i32,
        relative_z: usize,
        block_state_id: BlockStateId,
    ) -> BlockStateId {
        let y = y - self.min_y;
        if y < 0 {
            return Block::AIR.default_state.id;
        }
        let relative_y = y as usize;
        self.set_block_no_heightmap_update(relative_x, relative_y, relative_z, block_state_id)
    }

    #[must_use]
    pub fn get_rough_biome_absolute_y(
        &self,
        relative_x: usize,
        y: i32,
        relative_z: usize,
    ) -> Option<u8> {
        let palettes = self
            .biome_sections
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.read_rough_biome_from_palettes(&palettes, relative_x, y, relative_z)
    }

    /// Samples an already loaded chunk without waiting for a biome write.
    pub fn try_get_rough_biome(&self, relative: Vector3<i32>) -> Option<u8> {
        let palettes = self.biome_sections.try_read()?;
        self.read_rough_biome_from_palettes(
            &palettes,
            relative.x as usize,
            relative.y,
            relative.z as usize,
        )
    }

    pub(crate) fn read_rough_biome_from_palettes(
        &self,
        palettes: &[BiomeSection],
        relative_x: usize,
        y: i32,
        relative_z: usize,
    ) -> Option<u8> {
        let y = usize::try_from(y.checked_sub(self.min_y)?).ok()?;
        Some(
            palettes
                .get(y / BlockPalette::SIZE)?
                .block(relative_x & 15, y & 15, relative_z & 15),
        )
    }

    /// Gets the given block in the chunk
    fn get_relative_block(
        &self,
        relative_x: usize,
        relative_y: usize,
        relative_z: usize,
    ) -> Option<BlockStateId> {
        debug_assert!(relative_x < BlockPalette::SIZE);
        debug_assert!(relative_z < BlockPalette::SIZE);

        let section_index = relative_y / BlockPalette::SIZE;
        let relative_y = relative_y % BlockPalette::SIZE;
        self.block_sections
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(section_index)
            .map(|section| section.get(relative_x, relative_y, relative_z))
    }

    /// Sets the given block in the chunk, returning the old block state ID
    #[inline]
    pub fn set_relative_block(
        &self,
        relative_x: usize,
        relative_y: usize,
        relative_z: usize,
        block_state_id: BlockStateId,
    ) -> BlockStateId {
        self.set_block_no_heightmap_update(relative_x, relative_y, relative_z, block_state_id)
    }

    /// Sets the given block in the chunk, returning the old block
    /// Contrary to `set_block` this does not update the heightmap.
    ///
    /// Only use this if you know you don't need to update the heightmap
    /// or if you manually set the heightmap in `empty_with_heightmap`
    pub fn set_block_no_heightmap_update(
        &self,
        relative_x: usize,
        relative_y: usize,
        relative_z: usize,
        block_state_id: BlockStateId,
    ) -> BlockStateId {
        self.set_block_if_no_heightmap_update(
            relative_x,
            relative_y,
            relative_z,
            block_state_id,
            |_| true,
        )
        .unwrap_or(BlockStateId::AIR)
    }

    /// Like `set_block_no_heightmap_update`, but only sets the block when `condition` accepts
    /// the current state. The check and the write share one lock, so no other write can land
    /// in between. Returns the replaced state, or `None` when nothing was written.
    pub fn set_block_if_no_heightmap_update(
        &self,
        relative_x: usize,
        relative_y: usize,
        relative_z: usize,
        block_state_id: BlockStateId,
        condition: impl FnOnce(BlockStateId) -> bool,
    ) -> Option<BlockStateId> {
        self.set_checked_block(
            relative_x,
            relative_y,
            relative_z,
            block_state_id,
            BuildAccess::Unrestricted,
            condition,
        )
    }

    fn set_checked_block(
        &self,
        relative_x: usize,
        relative_y: usize,
        relative_z: usize,
        block_state_id: BlockStateId,
        access: BuildAccess,
        condition: impl FnOnce(BlockStateId) -> bool,
    ) -> Option<BlockStateId> {
        debug_assert!(relative_x < BlockPalette::SIZE);
        debug_assert!(relative_z < BlockPalette::SIZE);

        let section_index = relative_y / BlockPalette::SIZE;

        // Keep lock order consistent to avoid deadlocks: block sections first, then random-tick cache.
        let mut sections = self
            .block_sections
            .palettes
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !access.permits(
            &sections,
            relative_x,
            relative_y,
            relative_z,
            block_state_id,
        ) {
            return None;
        }
        let relative_y = relative_y % BlockPalette::SIZE;
        let mut random_tick_sections_guard = self
            .random_tick_sections
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        if let Some(section) = sections.get_mut(section_index) {
            if !condition(section.get(relative_x, relative_y, relative_z)) {
                return None;
            }
            self.block_sections.mark_changed();
            let replaced_block_state_id =
                section.set(relative_x, relative_y, relative_z, block_state_id);
            if replaced_block_state_id == block_state_id {
                return Some(replaced_block_state_id);
            }

            self.update_random_tick_cache(
                &mut random_tick_sections_guard,
                section_index,
                replaced_block_state_id,
                block_state_id,
            );

            return Some(replaced_block_state_id);
        }
        None
    }

    fn update_random_tick_cache(
        &self,
        cache: &mut Option<Box<[RandomTickSectionCache]>>,
        section: usize,
        old: BlockStateId,
        new: BlockStateId,
    ) {
        use std::sync::atomic::Ordering::Relaxed;

        let random_block = has_random_ticks(new);
        let random_fluid = has_random_ticking_fluid(new);
        if (random_block || random_fluid) && cache.is_none() {
            *cache = Some(vec![RandomTickSectionCache::default(); self.count].into_boxed_slice());
        }
        let Some(cache) = cache else { return };
        let entry = &mut cache[section];
        if has_random_ticks(old) {
            entry.random_ticking_block_count = entry.random_ticking_block_count.saturating_sub(1);
        }
        if has_random_ticking_fluid(old) {
            entry.random_ticking_fluid_count = entry.random_ticking_fluid_count.saturating_sub(1);
        }
        if random_block {
            entry.random_ticking_block_count = entry.random_ticking_block_count.saturating_add(1);
        }
        if random_fluid {
            entry.random_ticking_fluid_count = entry.random_ticking_fluid_count.saturating_add(1);
        }

        let mask = self.randomly_ticking_mask.load(Relaxed);
        let bit = 1 << section;
        self.randomly_ticking_mask.store(
            if entry.is_randomly_ticking() {
                mask | bit
            } else {
                mask & !bit
            },
            Relaxed,
        );
    }

    pub fn set_relative_biome(
        &self,
        relative_x: usize,
        relative_y: usize,
        relative_z: usize,
        biome_id: u8,
    ) {
        debug_assert!(relative_x < BiomePalette::SIZE);
        debug_assert!(relative_z < BiomePalette::SIZE);

        let section_index = relative_y / BiomePalette::SIZE;
        let relative_y = relative_y % BiomePalette::SIZE;
        if let Some(section) = self
            .biome_sections
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get_mut(section_index)
        {
            section.set(relative_x, relative_y, relative_z, biome_id);
        }
    }

    #[must_use]
    pub fn get_noise_biome(
        &self,
        index: usize,
        scale_x: usize,
        scale_y: usize,
        scale_z: usize,
    ) -> Option<u8> {
        debug_assert!(scale_x < BiomePalette::SIZE);
        debug_assert!(scale_z < BiomePalette::SIZE);
        self.biome_sections
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(index)
            .map(|section| section.get(scale_x, scale_y, scale_z))
    }

    #[must_use]
    pub fn get_top_y(&self, relative_x: usize, relative_z: usize, first_y: i32) -> Option<i32> {
        debug_assert!(relative_x < BlockPalette::SIZE);
        debug_assert!(relative_z < BlockPalette::SIZE);

        let mut y = first_y;
        while y >= self.min_y {
            if let Some(block_state_id) = self.get_block_absolute_y(relative_x, y, relative_z)
                && !is_air(block_state_id)
            {
                return Some(y);
            }
            y -= 1;
        }
        None
    }
}

impl ChunkData {
    /// Replace matching biome cells in local quart coordinates. The result
    /// counts command matches and indicates whether the palette actually changed.
    /// One write lock keeps the edit atomic relative to disk and network readers.
    pub fn set_biomes(
        &self,
        cells: &[(usize, usize, usize)],
        target: u8,
        replace: Option<&[u8]>,
    ) -> (usize, bool) {
        if sculith_data::biome::Biome::from_id(target).is_none() {
            return (0, false);
        }
        let sections = &self.section.biome_sections;
        let mut palettes = sections
            .palettes
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut matched = 0;
        let mut changed = false;
        for &(x, y, z) in cells {
            if x >= BiomePalette::SIZE || z >= BiomePalette::SIZE {
                continue;
            }
            let Some(palette) = palettes.get_mut(y / BiomePalette::SIZE) else {
                continue;
            };
            let layer = y % BiomePalette::SIZE;
            let previous = palette.get(x, layer, z);
            if replace.is_some_and(|ids| !ids.contains(&previous)) {
                continue;
            }
            matched += 1;
            changed |= palette.set(x, layer, z, target);
        }
        if changed {
            sections.mark_changed();
            self.dirty.store(true, std::sync::atomic::Ordering::Release);
        }
        (matched, changed)
    }

    #[must_use]
    pub fn block_actor_revision(&self) -> u64 {
        self.block_actor_revision
            .load(std::sync::atomic::Ordering::Acquire)
    }

    /// Publishes a block actor change and marks the chunk for saving. The edit
    /// must not call gameplay callbacks or acquire a palette lock.
    pub fn edit_block_actors(
        &self,
        edit: impl FnOnce(&mut FxHashMap<BlockPos, NbtCompound>) -> bool,
    ) -> bool {
        let mut pending = self
            .pending_block_entities
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let changed = edit(&mut pending);
        if changed {
            self.block_actor_revision
                .fetch_add(1, std::sync::atomic::Ordering::Release);
            self.dirty.store(true, std::sync::atomic::Ordering::Relaxed);
        }
        changed
    }

    /// Pins published block actors through packet admission without waiting for an edit.
    pub fn try_with_current_block_actors<R>(
        &self,
        revision: u64,
        apply: impl FnOnce() -> R,
    ) -> Option<R> {
        let _actors = self.pending_block_entities.try_lock().ok()?;
        (self.block_actor_revision() == revision).then(apply)
    }

    #[must_use]
    pub fn empty(x: i32, z: i32) -> Self {
        Self {
            section: ChunkSections::new(24, -64),
            heightmap: std::sync::Mutex::new(ChunkHeightmaps::default()),
            x,
            z,
            block_ticks: ChunkTickScheduler::default(),
            fluid_ticks: ChunkTickScheduler::default(),
            block_actor_revision: AtomicU64::new(0),
            pending_block_entities: std::sync::Mutex::new(FxHashMap::default()),
            light_engine: std::sync::Mutex::new(ChunkLight::default()),
            light_populated: std::sync::atomic::AtomicBool::new(false),
            status: ChunkStatus::Full,
            blending_data: None,
            dirty: std::sync::atomic::AtomicBool::new(false),
            inhabited_time: std::sync::atomic::AtomicU64::new(0),
            custom_data: std::sync::Mutex::new(NbtCompound::new()),
        }
    }

    #[must_use]
    pub fn empty_sync(x: i32, z: i32) -> std::sync::Arc<Self> {
        std::sync::Arc::new(Self::empty(x, z))
    }

    /// Returns the replaced block state ID
    pub fn set_block_absolute_y(
        &self,
        relative_x: usize,
        y: i32,
        relative_z: usize,
        block_state_id: BlockStateId,
    ) -> BlockStateId {
        self.set_block_absolute_y_if(relative_x, y, relative_z, block_state_id, |_| true)
            .unwrap_or(Block::AIR.default_state.id)
    }

    /// Sets the block only when `condition` accepts the current state, atomically.
    /// Returns the replaced block state ID, or `None` when nothing was written.
    pub fn set_block_absolute_y_if(
        &self,
        relative_x: usize,
        y: i32,
        relative_z: usize,
        block_state_id: BlockStateId,
        condition: impl FnOnce(BlockStateId) -> bool,
    ) -> Option<BlockStateId> {
        self.set_block_with_access_if(
            relative_x,
            y,
            relative_z,
            block_state_id,
            BuildAccess::Unrestricted,
            condition,
        )
    }

    /// Resolve access and the expected block against the same palette generation.
    pub fn set_block_with_access_if(
        &self,
        relative_x: usize,
        y: i32,
        relative_z: usize,
        block_state_id: BlockStateId,
        access: BuildAccess,
        condition: impl FnOnce(BlockStateId) -> bool,
    ) -> Option<BlockStateId> {
        let relative_y = usize::try_from(y.checked_sub(self.section.min_y)?).ok()?;
        let old = self.section.set_checked_block(
            relative_x,
            relative_y,
            relative_z,
            block_state_id,
            access,
            condition,
        )?;
        if old != block_state_id {
            self.update_heightmap(relative_x, relative_y, relative_z);
        }
        Some(old)
    }

    /// Compares and writes two vertically adjacent block states under one palette lock.
    /// The changes must preserve lighting, heightmaps and the chunk's block indexes.
    pub fn set_vertical_block_pair_if(
        &self,
        lower: BlockPos,
        changes: [(BlockStateId, BlockStateId); 2],
    ) -> Option<bool> {
        let mut sections = self
            .section
            .block_sections
            .palettes
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.apply_vertical_block_pair(&mut sections, lower, changes, &|_| None, &|| true, &|_| {
            true
        })
    }

    /// Places two blocks in the same column if both destinations and their
    /// support still match. World callbacks and lighting run after this write.
    pub fn place_vertical_block_pair_if(
        &self,
        lower: BlockPos,
        support: BlockStateId,
        changes: [(BlockStateId, BlockStateId); 2],
    ) -> bool {
        self.place_vertical_block_pair_with_access_if(
            lower,
            support,
            changes,
            BuildAccess::Unrestricted,
        )
    }

    /// Both destinations must accept this edit before either is written.
    pub fn place_vertical_block_pair_with_access_if(
        &self,
        lower: BlockPos,
        support: BlockStateId,
        changes: [(BlockStateId, BlockStateId); 2],
        access: BuildAccess,
    ) -> bool {
        let BlockPos(pos) = lower;
        let (Some(down), Some(up)) = (pos.y.checked_sub(1), pos.y.checked_add(1)) else {
            return false;
        };
        let upper = BlockPos::new(pos.x, up, pos.z);
        let below = BlockPos::new(pos.x, down, pos.z);
        let mut sections = self
            .section
            .block_sections
            .palettes
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let positions = [lower, upper];
        let local = lower.chunk_relative_position();
        let Some(y) = local
            .y
            .checked_sub(self.section.min_y)
            .and_then(|y| usize::try_from(y).ok())
        else {
            return false;
        };
        if !changes.iter().enumerate().all(|(dy, change)| {
            access.permits(
                &sections,
                local.x as usize,
                y + dy,
                local.z as usize,
                change.1,
            )
        }) {
            return false;
        }
        for (position, expected) in [
            (below, support),
            (lower, changes[0].0),
            (upper, changes[1].0),
        ] {
            if self.read_block_during_edit(&sections, position, &|_| None) != Some(expected) {
                return false;
            }
        }
        let mut tick_sections = self
            .section
            .random_tick_sections
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.section.block_sections.mark_changed();
        for (position, (expected, state)) in positions.into_iter().zip(changes) {
            self.write_regional_block(&mut sections, position, state);
            let y = (position.0.y - self.section.min_y) as usize;
            self.section.update_random_tick_cache(
                &mut tick_sections,
                y / BlockPalette::SIZE,
                expected,
                state,
            );
        }
        self.dirty.store(true, std::sync::atomic::Ordering::Relaxed);
        drop(tick_sections);
        drop(sections);

        self.update_heightmap(local.x as usize, y, local.z as usize);
        self.update_heightmap(local.x as usize, y + 1, local.z as usize);
        true
    }

    pub(crate) fn try_apply_vertical_block_pair(
        &self,
        lower: BlockPos,
        changes: [(BlockStateId, BlockStateId); 2],
        read_neighbor: &dyn Fn(BlockPos) -> Option<BlockStateId>,
        can_commit: &dyn Fn() -> bool,
        validate: &impl Fn(&dyn Fn(BlockPos) -> Option<BlockStateId>) -> bool,
    ) -> Option<bool> {
        let mut sections = self.section.block_sections.try_write_unmarked()?;
        self.apply_vertical_block_pair(
            &mut sections,
            lower,
            changes,
            read_neighbor,
            can_commit,
            validate,
        )
    }

    fn apply_vertical_block_pair(
        &self,
        sections: &mut [BlockPalette],
        lower: BlockPos,
        changes: [(BlockStateId, BlockStateId); 2],
        read_neighbor: &dyn Fn(BlockPos) -> Option<BlockStateId>,
        can_commit: &dyn Fn() -> bool,
        validate: &impl Fn(&dyn Fn(BlockPos) -> Option<BlockStateId>) -> bool,
    ) -> Option<bool> {
        let chunk = lower.chunk_position();
        if (chunk.x, chunk.y) != (self.x, self.z) {
            return None;
        }
        let upper = BlockPos::new(lower.0.x, lower.0.y.checked_add(1)?, lower.0.z);
        let positions = [lower, upper];
        let read = |pos| self.read_block_during_edit(sections, pos, read_neighbor);
        for (pos, (expected, replacement)) in positions.into_iter().zip(changes) {
            if read(pos)? != expected {
                return can_commit().then_some(false);
            }
            let (old, new) = (expected.to_state(), replacement.to_state());
            if !retains_block_indexes(expected, replacement)
                || !retains_heightmaps(old, new)
                || crate::lighting::LightEngine::has_different_light_properties(old, new)
            {
                return None;
            }
        }
        if !validate(&read) || !can_commit() {
            return None;
        }
        if changes
            .iter()
            .any(|(expected, replacement)| expected != replacement)
        {
            self.section.block_sections.mark_changed();
            for (position, (_, state)) in positions.into_iter().zip(changes) {
                self.write_regional_block(sections, position, state);
            }
            self.dirty.store(true, std::sync::atomic::Ordering::Relaxed);
        }
        Some(true)
    }

    fn read_block_during_edit(
        &self,
        sections: &[BlockPalette],
        pos: BlockPos,
        read_neighbor: &dyn Fn(BlockPos) -> Option<BlockStateId>,
    ) -> Option<BlockStateId> {
        let (chunk, relative) = pos.chunk_and_chunk_relative_position();
        if (chunk.x, chunk.y) == (self.x, self.z) {
            self.section.read_block_from_palettes(sections, relative)
        } else {
            read_neighbor(pos)
        }
    }

    pub(crate) fn try_apply_block_edit(
        &self,
        position: BlockPos,
        (expected, replacement): (BlockStateId, BlockStateId),
        read_neighbor: &dyn Fn(BlockPos) -> Option<BlockStateId>,
        can_commit: &dyn Fn() -> bool,
        validate: &impl Fn(&dyn Fn(BlockPos) -> Option<BlockStateId>) -> bool,
        lighting: RegionalBlockLighting,
    ) -> Option<bool> {
        let mut sections = self.section.block_sections.try_write_unmarked()?;
        let read = |pos| self.read_block_during_edit(&sections, pos, read_neighbor);
        let old = read(position)?;
        if old != expected {
            return can_commit().then_some(false);
        }
        if old == replacement {
            return can_commit().then_some(true);
        }
        // Protected placements and breaks return to the normal path for the
        // player's builder permission. Toggling a lever or door remains allowed.
        if old == BlockStateId::AIR || replacement == BlockStateId::AIR {
            let local = position.chunk_relative_position();
            let y = usize::try_from(local.y.checked_sub(self.section.min_y)?).ok()?;
            if !BuildAccess::Player.permits(
                &sections,
                local.x as usize,
                y,
                local.z as usize,
                replacement,
            ) {
                return None;
            }
        }
        let old_state = old.to_state();
        let new_state = replacement.to_state();
        if !retains_block_indexes(old, replacement) {
            return None;
        }
        let relative = position.chunk_relative_position();
        let mut light =
            if crate::lighting::LightEngine::has_different_light_properties(old_state, new_state) {
                let RegionalBlockLighting::LocalOpaque { has_skylight } = lighting else {
                    return None;
                };
                let placing = old == BlockStateId::AIR;
                let opaque = if placing {
                    new_state
                } else if replacement == BlockStateId::AIR {
                    old_state
                } else {
                    return None;
                };
                if opaque.opacity != 15 || opaque.luminance != 0 {
                    return None;
                }
                Some(self.try_opaque_edit_light(position, placing, has_skylight, &read)?)
            } else {
                None
            };
        if !validate(&read) {
            return None;
        }
        let heightmap = if retains_heightmaps(old_state, new_state) {
            None
        } else {
            // A concurrent heightmap refresh can hold the map while reading palettes.
            Some(self.heightmap.try_lock().ok()?)
        };
        if !can_commit() {
            return None;
        }
        self.section.block_sections.mark_changed();
        self.write_regional_block(&mut sections, position, replacement);
        if let Some((lighting, Some(sky))) = &mut light {
            let y = (relative.y - self.section.min_y) as usize;
            lighting.sky_light[y / CHUNK_WIDTH].set(
                relative.x as usize,
                y % CHUNK_WIDTH,
                relative.z as usize,
                *sky,
            );
        }
        if let Some(mut heightmap) = heightmap {
            heightmap.update_for_block(relative, new_state, self.section.min_y, |y| {
                self.section
                    .read_block_from_palettes(&sections, Vector3::new(relative.x, y, relative.z))
                    .unwrap_or(BlockStateId::AIR)
                    .to_state()
            });
        }
        self.dirty.store(true, std::sync::atomic::Ordering::Relaxed);
        Some(true)
    }

    pub(crate) fn try_apply_timed_block_property(
        &self,
        tick: &ScheduledTick<&'static Block>,
        order: u64,
        (old, new): (BlockStateId, BlockStateId),
        read_neighbor: &dyn Fn(BlockPos) -> Option<BlockStateId>,
        can_commit: &dyn Fn() -> bool,
        validate: &impl Fn(&dyn Fn(BlockPos) -> Option<BlockStateId>) -> bool,
    ) -> Option<()> {
        let position = tick.position;
        let column = position.chunk_position();
        if (column.x, column.y) != (self.x, self.z)
            || old == new
            || old.to_block() != tick.value
            || new.to_block() != tick.value
            || !retains_block_bookkeeping(old, new)
            || crate::lighting::LightEngine::has_different_light_properties(
                old.to_state(),
                new.to_state(),
            )
        {
            return None;
        }
        let mut sections = self.section.block_sections.try_write_unmarked()?;
        let read = |pos| self.read_block_during_edit(&sections, pos, read_neighbor);
        if read(position) != Some(old) || !validate(&read) {
            return None;
        }
        // Save readers acquire the palette before the timer. Hold both through the commit.
        self.block_ticks.try_schedule_new_with(tick, order, || {
            if !can_commit() {
                return None;
            }
            self.section.block_sections.mark_changed();
            self.write_regional_block(&mut sections, position, new);
            self.dirty.store(true, std::sync::atomic::Ordering::Relaxed);
            Some(())
        })
    }

    /// The caller pins runtime propagation while the neighborhood is checked.
    fn try_opaque_edit_light(
        &self,
        position: BlockPos,
        placing: bool,
        has_skylight: bool,
        block: &dyn Fn(BlockPos) -> Option<BlockStateId>,
    ) -> Option<(MutexGuard<'_, ChunkLight>, Option<u8>)> {
        if !self
            .light_populated
            .load(std::sync::atomic::Ordering::Relaxed)
        {
            return None;
        }
        let light = self.light_engine.try_lock().ok()?;
        let mut local = position.chunk_relative_position();
        local.y -= self.section.min_y;
        let read = |sections: &[LightContainer], cell: Vector3<i32>| {
            let (x, y, z) = (
                usize::try_from(cell.x).ok()?,
                usize::try_from(cell.y).ok()?,
                usize::try_from(cell.z).ok()?,
            );
            if x >= CHUNK_WIDTH || z >= CHUNK_WIDTH {
                return None;
            }
            Some(sections.get(y / CHUNK_WIDTH)?.get(x, y % CHUNK_WIDTH, z))
        };
        let sky = if has_skylight {
            read(&light.sky_light, local)?
        } else {
            0
        };
        if read(&light.block_light, local)? != 0 || (sky != 0 && (!placing || sky != 15)) {
            return None;
        }
        let mut adjacent_sky = [0; 6];
        for (direction, stored) in BlockDirection::all().into_iter().zip(&mut adjacent_sky) {
            let neighbor = local + direction.to_offset();
            if read(&light.block_light, neighbor)? != 0 {
                return None;
            }
            if has_skylight && (!placing || sky != 0) {
                *stored = read(&light.sky_light, neighbor)?;
            }
        }
        let after = if placing {
            // A skylight decrease would follow any darker lit neighbor and the column below.
            if BlockDirection::all()
                .into_iter()
                .zip(adjacent_sky)
                .any(|(direction, nearby)| {
                    nearby != 0 && (direction == BlockDirection::Down || nearby != 15)
                })
            {
                return None;
            }
            0
        } else if has_skylight {
            Self::sky_after_local_removal(position, adjacent_sky, block)?
        } else {
            0
        };
        Some((light, (after != sky).then_some(after)))
    }

    fn sky_after_local_removal(
        position: BlockPos,
        adjacent_sky: [u8; 6],
        block: &dyn Fn(BlockPos) -> Option<BlockStateId>,
    ) -> Option<u8> {
        let above_light = adjacent_sky[usize::from(BlockDirection::Up.to_index())];
        let neighbor = |direction: BlockDirection| {
            block(position.offset(direction.to_offset())).map(BlockStateId::to_state)
        };
        let sky = if above_light == 15 {
            if sky_filter(neighbor(BlockDirection::Up)?).1 == SkyShape::Bottom {
                return None;
            }
            15
        } else {
            // A closed cell above rules out direct sun without scanning the column.
            let above = neighbor(BlockDirection::Up)?;
            if !above.can_occlude() && above.opacity == 0 {
                return None;
            }
            adjacent_sky.into_iter().max()?.saturating_sub(1)
        };
        for (direction, existing) in BlockDirection::all().into_iter().zip(adjacent_sky) {
            if sky > existing
                && sky_light_to_neighbor(sky, direction, neighbor(direction)?) > existing
            {
                return None;
            }
        }
        Some(sky)
    }

    // The decision already read these coordinates from the locked palettes.
    fn write_regional_block(
        &self,
        sections: &mut [BlockPalette],
        position: BlockPos,
        state: BlockStateId,
    ) {
        let relative = position.chunk_relative_position();
        let y = (relative.y - self.section.min_y) as usize;
        sections[y / BlockPalette::SIZE].set(
            relative.x as usize,
            y % BlockPalette::SIZE,
            relative.z as usize,
            state,
        );
    }

    /// Commits a ready batch of isolated block property changes. Each decision reads
    /// the same chunk snapshot. A rejected decision leaves the entire batch ready.
    pub fn apply_ready_block_properties(
        &self,
        limit: usize,
        update: impl Fn(
            &Block,
            BlockPos,
            BlockStateId,
            &dyn Fn(BlockPos) -> Option<BlockStateId>,
        ) -> Option<BlockStateId>,
    ) -> Option<Vec<(BlockPos, BlockStateId, BlockStateId)>> {
        let mut sections = self
            .section
            .block_sections
            .palettes
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.commit_ready_block_properties(&mut sections, limit, |_| None, || true, update, false)
    }

    pub(crate) fn try_apply_ready_block_properties(
        &self,
        limit: usize,
        read_neighbor: impl Fn(BlockPos) -> Option<BlockStateId>,
        can_commit: impl Fn() -> bool,
        update: impl Fn(
            &Block,
            BlockPos,
            BlockStateId,
            &dyn Fn(BlockPos) -> Option<BlockStateId>,
        ) -> Option<BlockStateId>,
        allow_prefix: bool,
    ) -> Option<Vec<(BlockPos, BlockStateId, BlockStateId)>> {
        let mut sections = self.section.block_sections.try_write_unmarked()?;
        self.commit_ready_block_properties(
            &mut sections,
            limit,
            read_neighbor,
            can_commit,
            update,
            allow_prefix,
        )
    }

    fn commit_ready_block_properties(
        &self,
        sections: &mut [BlockPalette],
        limit: usize,
        read_neighbor: impl Fn(BlockPos) -> Option<BlockStateId>,
        can_commit: impl Fn() -> bool,
        update: impl Fn(
            &Block,
            BlockPos,
            BlockStateId,
            &dyn Fn(BlockPos) -> Option<BlockStateId>,
        ) -> Option<BlockStateId>,
        allow_prefix: bool,
    ) -> Option<Vec<(BlockPos, BlockStateId, BlockStateId)>> {
        // Save readers take the palette before the timer ring. This order keeps
        // the state change and timer removal in the same stored snapshot.
        let mut commit = |ready: &[OrderedTick<&'static Block>]| {
            let read = |pos| self.read_block_during_edit(sections, pos, &read_neighbor);
            let plan = |tick: &OrderedTick<&'static Block>| {
                let position = tick.position;
                let block = tick.value;
                let (chunk, relative) = position.chunk_and_chunk_relative_position();
                if (chunk.x, chunk.y) != (self.x, self.z) {
                    return None;
                }
                let old = self.section.read_block_from_palettes(sections, relative)?;
                if Block::from_state_id(old) != block {
                    return None;
                }
                let new = update(block, position, old, &read)?;
                (old == new
                    || (Block::from_state_id(new) == block && retains_block_bookkeeping(old, new)))
                .then_some((position, old, new))
            };
            let mut changes = Vec::with_capacity(ready.len());
            let mut completed = 0;
            for tick in ready {
                let Some((position, old, new)) = plan(tick) else {
                    if !allow_prefix {
                        return None;
                    }
                    break;
                };
                completed += 1;
                if old != new {
                    changes.push((position, old, new));
                }
            }
            if completed == 0 || !can_commit() {
                return None;
            }
            if !changes.is_empty() {
                self.section.block_sections.mark_changed();
            }
            for &(position, _, new) in &changes {
                self.write_regional_block(sections, position, new);
            }
            self.dirty.store(true, std::sync::atomic::Ordering::Relaxed);
            Some((completed, changes))
        };
        if allow_prefix {
            self.block_ticks.apply_ready_prefix(limit, commit)
        } else {
            self.block_ticks
                .apply_ready_batch(limit, |ready| commit(ready).map(|(_, changes)| changes))
        }
    }

    /// Sets multiple blocks in the chunk at absolute Y coordinates in a single batch.
    ///
    /// This acquires section write locks and heightmap locks once across all updates,
    /// significantly speeding up bulk block modifications.
    ///
    /// Returns a list of `(relative_x, y, relative_z, replaced_block_state_id)`.
    pub fn set_blocks_batch(
        &self,
        updates: impl IntoIterator<Item = (usize, i32, usize, BlockStateId)>,
    ) -> Vec<(usize, i32, usize, BlockStateId)> {
        let min_y = self.section.min_y;
        let mut results = Vec::new();

        let mut sections = self
            .section
            .block_sections
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut random_tick_sections_guard = self
            .section
            .random_tick_sections
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        let mut changed_columns = FxHashSet::default();
        let mut modified = false;

        for (rel_x, y, rel_z, new_state_id) in updates {
            let y_rel = y - min_y;
            if y_rel < 0 {
                continue;
            }
            let rel_y = y_rel as usize;
            let section_index = rel_y / BlockPalette::SIZE;
            let sub_y = rel_y % BlockPalette::SIZE;

            if let Some(section) = sections.get_mut(section_index) {
                let replaced_id = section.set(rel_x, sub_y, rel_z, new_state_id);
                if replaced_id != new_state_id {
                    modified = true;
                    changed_columns.insert((rel_x, rel_z));
                    self.section.update_random_tick_cache(
                        &mut random_tick_sections_guard,
                        section_index,
                        replaced_id,
                        new_state_id,
                    );
                }
                results.push((rel_x, y, rel_z, replaced_id));
            }
        }

        if modified {
            self.dirty.store(true, std::sync::atomic::Ordering::Relaxed);
        }

        drop(sections);
        drop(random_tick_sections_guard);

        if !changed_columns.is_empty() {
            let mut heightmap = self
                .heightmap
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let highest_non_empty_subchunk = self.get_highest_non_empty_subchunk();
            for (x, z) in changed_columns {
                self.populate_heightmaps(&mut heightmap, highest_non_empty_subchunk, x, z);
            }
        }

        results
    }

    fn update_heightmap(&self, relative_x: usize, relative_y: usize, relative_z: usize) {
        let mut heightmap = self
            .heightmap
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // Another edit can replace the block before this column update runs.
        let palettes = self
            .section
            .block_sections
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let min_y = self.section.min_y;
        let position = Vector3::new(
            relative_x as i32,
            relative_y as i32 + min_y,
            relative_z as i32,
        );
        let block_at = |y| {
            self.section
                .read_block_from_palettes(&palettes, Vector3::new(position.x, y, position.z))
                .unwrap_or(BlockStateId::AIR)
                .to_state()
        };
        heightmap.update_for_block(position, block_at(position.y), min_y, block_at);
    }

    /// Gets the given block in the chunk
    #[inline]
    #[must_use]
    pub fn get_relative_block(
        &self,
        relative_x: usize,
        relative_y: usize,
        relative_z: usize,
    ) -> Option<BlockStateId> {
        self.section
            .get_relative_block(relative_x, relative_y, relative_z)
    }

    /// Sets the given block in the chunk
    #[inline]
    pub fn set_relative_block(
        &mut self,
        relative_x: usize,
        relative_y: usize,
        relative_z: usize,
        block_state_id: BlockStateId,
    ) {
        self.section
            .set_relative_block(relative_x, relative_y, relative_z, block_state_id);
        self.update_heightmap(relative_x, relative_y, relative_z);
    }

    /// Sets the given block in the chunk, returning the old block
    /// Contrary to `set_block` this does not update the heightmap.
    ///
    /// Only use this if you know you don't need to update the heightmap
    /// or if you manually set the heightmap in `empty_with_heightmap`
    #[inline]
    pub fn set_block_no_heightmap_update(
        &mut self,
        relative_x: usize,
        relative_y: usize,
        relative_z: usize,
        block_state_id: BlockStateId,
    ) {
        self.section
            .set_relative_block(relative_x, relative_y, relative_z, block_state_id);
    }

    //TODO: Tracking heightmaps update.
    pub fn calculate_heightmap(&self) -> ChunkHeightmaps {
        let highest_non_empty_subchunk = self.get_highest_non_empty_subchunk();
        let mut heightmaps = ChunkHeightmaps::default();

        for x in 0..16 {
            for z in 0..16 {
                self.populate_heightmaps(&mut heightmaps, highest_non_empty_subchunk, x, z);
            }
        }

        // log::info!("WorldSurface:");
        // heightmaps.log_heightmap(ChunkHeightmapType::WorldSurface, self.section.min_y);
        // log::info!("MotionBlocking:");
        // heightmaps.log_heightmap(ChunkHeightmapType::MotionBlocking, self.section.min_y);
        // log::info!("min_y: {}", self.section.min_y);
        heightmaps
    }

    #[inline]
    fn populate_heightmaps(
        &self,
        heightmaps: &mut ChunkHeightmaps,
        start_sub_chunk: usize,
        x: usize,
        z: usize,
    ) {
        let start_height = (start_sub_chunk as i32) * 16 - self.section.min_y.abs() + 15;
        let mut has_found = [false, false, false];

        for y in (self.section.min_y..=start_height).rev() {
            let Some(state_id) = self.section.get_block_absolute_y(x, y, z) else {
                continue;
            };
            let block_state = BlockState::from_id(state_id);

            for hm_type in [
                ChunkHeightmapType::WorldSurface,
                ChunkHeightmapType::MotionBlocking,
                ChunkHeightmapType::MotionBlockingNoLeaves,
            ] {
                let idx = hm_type as usize;
                if !has_found[idx] && hm_type.is_opaque(block_state) {
                    heightmaps.set(hm_type, x as i32, z as i32, y, self.section.min_y);
                    has_found[idx] = true;
                }
            }

            if has_found.iter().all(|&found| found) {
                return;
            }
        }

        for (idx, is_set) in has_found.iter().enumerate() {
            if !(*is_set) && let Ok(hm_type) = idx.try_into() {
                heightmaps.set(
                    hm_type,
                    x as i32,
                    z as i32,
                    self.section.min_y - 1,
                    self.section.min_y,
                );
            }
        }
    }

    #[must_use]
    pub fn get_highest_non_empty_subchunk(&self) -> usize {
        self.section
            .block_sections
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .enumerate()
            .rev()
            .find(|(_, sub)| !sub.has_only_air())
            .map_or(0, |(idx, _)| idx)
    }
}

#[derive(Error, Debug)]
pub enum ChunkParsingError {
    #[error("Failed reading chunk status {0}")]
    FailedReadStatus(sculith_nbt::Error),
    #[error("The chunk isn't generated yet")]
    ChunkNotGenerated,
    #[error("Error deserializing chunk: {0}")]
    ErrorDeserializingChunk(String),
}

#[derive(Error, Debug)]
pub enum ChunkSerializingError {
    #[error("Error serializing chunk: {0}")]
    ErrorSerializingChunk(sculith_nbt::Error),
}

#[cfg(test)]
mod tests {
    use super::{ChunkData, ChunkHeightmapType, ChunkLight, ChunkSections, RegionalBlockLighting};
    use crate::chunk::{format::LightContainer, io::Dirtiable, palette::BlockPalette};
    use crate::tick::{ScheduledTick, TickPriority};
    use sculith_data::{
        Block, BlockStateId,
        block_properties::{
            DoubleBlockHalf, LeverLikeProperties, OakDoorLikeProperties, has_random_ticks, is_air,
        },
    };
    use sculith_util::math::{position::BlockPos, vector2::Vector2};
    use std::sync::atomic::Ordering::Relaxed;

    #[test]
    fn cached_layers_match_each_cell_until_an_edit() -> Result<(), &'static str> {
        use super::SectionPalettes;
        use super::palette::has_random_ticking_fluid;

        let rows = [
            Block::GRASS_BLOCK.default_state.id,
            Block::LAVA.default_state.id,
            BlockStateId::AIR,
        ];
        let grid: Vec<_> = (0..BlockPalette::VOLUME)
            .map(|i| rows[(i / 16 % 16) % rows.len()])
            .collect();
        let palette = BlockPalette::from_layered_section(&grid).ok_or("layered column")?;
        let palettes =
            SectionPalettes::new(vec![BlockPalette::default(), palette].into_boxed_slice());
        assert!(palettes.single_tick_section(0).is_none());
        assert!(palettes.single_tick_section(3).is_none());
        for _ in 0..2 {
            let layers = palettes.single_tick_section(2).ok_or("layer snapshot")?;
            for (i, &state) in grid.iter().enumerate() {
                assert_eq!(
                    layers.at(i / 16 % 16),
                    (has_random_ticks(state), has_random_ticking_fluid(state))
                );
            }
        }
        assert!(palettes.single_tick_section(1).is_none());
        palettes.write().map_err(|_| "edit")?[1].set(3, 0, 7, BlockStateId::AIR);
        assert!(palettes.single_tick_section(2).is_none());
        let mut edit = palettes.try_write_unmarked().ok_or("regional lock")?;
        edit[1] = BlockPalette::Homogeneous(Block::LAVA.default_state.id);
        palettes.mark_changed();
        drop(edit);
        let layers = palettes.single_tick_section(2).ok_or("replaced section")?;
        assert_eq!(
            layers.at(15),
            (has_random_ticks(rows[1]), has_random_ticking_fluid(rows[1]))
        );
        Ok(())
    }

    #[test]
    fn timed_property_edit_keeps_state_and_timer_together() {
        let chunk = ChunkData::empty(0, 0);
        let block = &Block::STONE_BUTTON;
        let mut properties = LeverLikeProperties::default(block);
        properties.powered = false;
        let unpressed = properties.to_state_id(block);
        properties.powered = true;
        let pressed = properties.to_state_id(block);
        let position = BlockPos::new(3, 80, 7);
        chunk.set_block_absolute_y(3, 80, 7, unpressed);
        let tick = ScheduledTick {
            delay: 20,
            priority: TickPriority::Normal,
            position,
            value: block,
        };
        let read = || chunk.section.get_block_absolute_y(3, 80, 7);
        let edit = |change, owns: bool| {
            chunk.try_apply_timed_block_property(&tick, 1, change, &|_| None, &|| owns, &|_| true)
        };
        assert_eq!(edit((unpressed, pressed), false), None);
        assert_eq!(read(), Some(unpressed));
        assert!(!chunk.block_ticks.is_scheduled(position, block));
        assert_eq!(edit((unpressed, pressed), true), Some(()));
        assert_eq!(read(), Some(pressed));
        assert_eq!(edit((pressed, unpressed), true), None);
        assert_eq!(read(), Some(pressed));
        let ticks = chunk.block_ticks.to_vec();
        assert_eq!(ticks.len(), 1);
        assert_eq!(ticks[0].delay, 20);
    }

    #[test]
    fn vertical_pair_rejects_a_stale_companion_across_sections() {
        let chunk = ChunkData::empty(0, 0);
        let lower = BlockPos::new(3, -49, 7);
        let mut properties = OakDoorLikeProperties::default(&Block::OAK_DOOR);
        properties.open = false;
        properties.half = DoubleBlockHalf::Lower;
        let lower_closed = properties.to_state_id(&Block::OAK_DOOR);
        properties.open = true;
        let lower_open = properties.to_state_id(&Block::OAK_DOOR);
        properties.half = DoubleBlockHalf::Upper;
        let upper_open = properties.to_state_id(&Block::OAK_DOOR);
        properties.open = false;
        let upper_closed = properties.to_state_id(&Block::OAK_DOOR);

        chunk.set_block_absolute_y(3, -49, 7, lower_closed);
        chunk.set_block_absolute_y(3, -48, 7, upper_closed);
        let revision = chunk.section.terrain_revision();
        let changes = [(lower_closed, lower_open), (upper_closed, upper_open)];
        let stale = [changes[0], (upper_open, upper_closed)];
        assert_eq!(chunk.set_vertical_block_pair_if(lower, stale), Some(false));
        assert_eq!(
            chunk.section.get_block_absolute_y(3, -49, 7),
            Some(lower_closed)
        );
        assert_eq!(
            chunk.section.get_block_absolute_y(3, -48, 7),
            Some(upper_closed)
        );
        assert_eq!(chunk.section.terrain_revision(), revision);

        assert_eq!(chunk.set_vertical_block_pair_if(lower, changes), Some(true));
        assert_eq!(
            chunk.section.get_block_absolute_y(3, -49, 7),
            Some(lower_open)
        );
        assert_eq!(
            chunk.section.get_block_absolute_y(3, -48, 7),
            Some(upper_open)
        );
        assert_ne!(chunk.section.terrain_revision(), revision);
    }

    #[test]
    fn a_published_block_actor_change_defers_an_older_terrain_snapshot() {
        let chunk = ChunkData::empty(0, 0);
        let pos = BlockPos::new(3, 64, 3);
        let old_actor_revision = chunk.block_actor_revision();
        let palette_revision = chunk.section.terrain_revision();
        let mut tag = sculith_nbt::compound::NbtCompound::new();
        tag.put_string("id", "minecraft:sign".into());
        chunk.edit_block_actors(|pending| {
            pending.insert(pos, tag);
            assert_eq!(
                chunk.try_with_current_block_actors(old_actor_revision, || ()),
                None
            );
            true
        });

        assert_eq!(chunk.section.terrain_revision(), palette_revision);
        assert_eq!(
            chunk.try_with_current_block_actors(old_actor_revision, || ()),
            None
        );
        assert_eq!(
            chunk.try_with_current_block_actors(chunk.block_actor_revision(), || ()),
            Some(())
        );
    }

    #[test]
    fn regional_edit_checks_the_expected_state_and_current_owner() {
        let chunk = ChunkData::empty(0, 0);
        let pos = BlockPos::new(3, 64, 3);
        let stone = Block::STONE.default_state.id;
        let gold = Block::GOLD_BLOCK.default_state.id;
        let air = Block::AIR.default_state.id;
        chunk.set_block_absolute_y(3, 64, 3, stone);
        let apply = |expected, replacement, owns| {
            chunk.try_apply_block_edit(
                pos,
                (expected, replacement),
                &|_| None,
                &|| owns,
                &|_| true,
                RegionalBlockLighting::Preserve,
            )
        };

        assert_eq!(apply(stone, gold, false), None);
        assert_eq!(apply(air, gold, true), Some(false));
        assert_eq!(apply(stone, air, true), None);
        assert_eq!(chunk.section.get_block_absolute_y(3, 64, 3), Some(stone));
        assert_eq!(apply(stone, gold, true), Some(true));
        assert_eq!(apply(stone, gold, true), Some(false));
        assert_eq!(chunk.section.get_block_absolute_y(3, 64, 3), Some(gold));
    }

    #[test]
    fn regional_edit_updates_heightmaps_with_its_palette() {
        let chunk = ChunkData::empty(0, 0);
        let position = BlockPos::new(3, 64, 3);
        let stone = Block::STONE.default_state.id;
        let air = Block::AIR.default_state.id;
        let glass = Block::GLASS.default_state.id;
        chunk.set_block_absolute_y(3, 63, 3, stone);
        let apply = |old, new| {
            chunk.try_apply_block_edit(
                position,
                (old, new),
                &|_| None,
                &|| true,
                &|_| true,
                RegionalBlockLighting::Preserve,
            )
        };
        let original_revision = chunk.section.terrain_revision();
        let heightmap = chunk.heightmap.lock().unwrap();
        assert_eq!(apply(air, glass), None);
        assert_eq!(chunk.section.terrain_revision(), original_revision);
        drop(heightmap);
        for (old, new) in [(air, glass), (glass, air)] {
            assert_eq!(apply(old, new), Some(true));
            assert_eq!(chunk.section.get_block_absolute_y(3, 64, 3), Some(new));
            let recomputed = chunk.calculate_heightmap();
            let heightmap = chunk.heightmap.lock().unwrap();
            for kind in [
                ChunkHeightmapType::WorldSurface,
                ChunkHeightmapType::MotionBlocking,
                ChunkHeightmapType::MotionBlockingNoLeaves,
            ] {
                assert_eq!(
                    heightmap.get(kind, 3, 3, -64),
                    recomputed.get(kind, 3, 3, -64)
                );
            }
        }
        // Resume an ordinary column update after a region replaces its palette write.
        chunk.section.set_block_absolute_y(3, 64, 3, glass);
        assert_eq!(apply(glass, air), Some(true));
        let min_y = chunk.section.min_y;
        chunk.update_heightmap(3, (64 - min_y) as usize, 3);
        assert_eq!(
            chunk
                .heightmap
                .lock()
                .unwrap()
                .get(ChunkHeightmapType::WorldSurface, 3, 3, min_y),
            63,
        );
    }

    fn lit_chunk() -> ChunkData {
        let chunk = ChunkData::empty(0, 0);
        let sections = chunk.section.block_sections.read().unwrap().len();
        *chunk.light_engine.lock().unwrap() = ChunkLight {
            sky_light: vec![LightContainer::new_empty(15); sections].into_boxed_slice(),
            block_light: vec![LightContainer::new_empty(0); sections].into_boxed_slice(),
        };
        chunk.light_populated.store(true, Relaxed);
        chunk
    }

    fn place_opaque(chunk: &ChunkData, position: BlockPos, owns: bool) -> Option<bool> {
        chunk.try_apply_block_edit(
            position,
            (BlockStateId::AIR, Block::STONE.default_state.id),
            &|_| None,
            &|| owns,
            &|_| true,
            RegionalBlockLighting::LocalOpaque { has_skylight: true },
        )
    }

    #[test]
    fn regional_opaque_placement_saves_terrain_height_and_light_together() {
        let chunk = lit_chunk();
        let target = BlockPos::new(3, -48, 3);
        chunk.set_block_absolute_y(3, -49, 3, Block::STONE.default_state.id);
        let initial_revision = chunk.section.terrain_revision();
        let mut light = chunk.light_engine.lock().unwrap();
        light.sky_light[0].set(3, 15, 3, 0);
        assert_eq!(place_opaque(&chunk, target, true), None);
        drop(light);
        assert_eq!(place_opaque(&chunk, target, false), None);
        assert!(!chunk.is_dirty());
        assert_eq!(chunk.section.terrain_revision(), initial_revision);
        assert_eq!(
            chunk.light_engine.lock().unwrap().sky_light[1].get(3, 0, 3),
            15
        );

        assert_eq!(place_opaque(&chunk, target, true), Some(true));
        assert!(chunk.is_dirty());
        assert_ne!(chunk.section.terrain_revision(), initial_revision);
        for bytes in [chunk.internal_to_bytes(), chunk.internal_to_pump_bytes()] {
            let saved = ChunkData::internal_from_bytes(&bytes, Vector2::new(0, 0)).unwrap();
            assert_eq!(
                saved.section.get_block_absolute_y(3, -48, 3),
                Some(Block::STONE.default_state.id)
            );
            assert_eq!(
                saved
                    .heightmap
                    .lock()
                    .unwrap()
                    .get(ChunkHeightmapType::WorldSurface, 3, 3, -64),
                -48,
            );
            let saved_light = saved.light_engine.lock().unwrap();
            assert_eq!(saved_light.sky_light[1].get(3, 0, 3), 0);
            assert_eq!(saved_light.sky_light[1].get(4, 0, 3), 15);
            assert_eq!(saved_light.sky_light[1].get(3, 1, 3), 15);
        }
    }

    #[test]
    fn regional_opaque_placement_defers_when_light_can_propagate() {
        let chunk = lit_chunk();
        let target = BlockPos::new(3, -48, 3);
        let initial_revision = chunk.section.terrain_revision();
        // A shaft extends through the lit cell into the section below it.
        assert_eq!(place_opaque(&chunk, target, true), None);
        let mut light = chunk.light_engine.lock().unwrap();
        light.sky_light[0].set(3, 15, 3, 0);
        light.sky_light[1].set(4, 0, 3, 14);
        drop(light);
        assert_eq!(place_opaque(&chunk, target, true), None);
        let mut light = chunk.light_engine.lock().unwrap();
        light.sky_light[1].set(4, 0, 3, 15);
        light.block_light[1].set(4, 0, 3, 12);
        drop(light);
        assert_eq!(place_opaque(&chunk, target, true), None);
        assert_eq!(place_opaque(&chunk, BlockPos::new(0, -48, 3), true), None);
        assert_eq!(chunk.section.terrain_revision(), initial_revision);
        assert!(!chunk.is_dirty());
        assert_eq!(
            chunk.section.get_block_absolute_y(3, -48, 3),
            Some(BlockStateId::AIR)
        );
    }

    #[test]
    fn regional_opaque_removal_opens_the_cell_to_sunlight_and_saves_it() {
        let chunk = lit_chunk();
        let target = BlockPos::new(3, -48, 3);
        let stone = Block::STONE.default_state.id;
        chunk.set_block_absolute_y(3, -49, 3, stone);
        chunk.set_block_absolute_y(3, -48, 3, stone);
        let mut light = chunk.light_engine.lock().unwrap();
        light.sky_light[0].set(3, 15, 3, 0);
        light.sky_light[1].set(3, 0, 3, 0);
        drop(light);
        let apply = |owns| {
            chunk.try_apply_block_edit(
                target,
                (stone, BlockStateId::AIR),
                &|_| None,
                &|| owns,
                &|_| true,
                RegionalBlockLighting::LocalOpaque { has_skylight: true },
            )
        };
        let revision = chunk.section.terrain_revision();
        assert_eq!(apply(false), None);
        assert_eq!(chunk.section.terrain_revision(), revision);
        assert_eq!(apply(true), Some(true));
        assert!(chunk.is_dirty());
        assert_ne!(chunk.section.terrain_revision(), revision);
        assert_eq!(apply(true), Some(false));
        for bytes in [chunk.internal_to_bytes(), chunk.internal_to_pump_bytes()] {
            let saved = ChunkData::internal_from_bytes(&bytes, Vector2::new(0, 0)).unwrap();
            assert_eq!(
                saved.section.get_block_absolute_y(3, -48, 3),
                Some(BlockStateId::AIR)
            );
            assert_eq!(
                saved
                    .heightmap
                    .lock()
                    .unwrap()
                    .get(ChunkHeightmapType::WorldSurface, 3, 3, -64),
                -49,
            );
            let light = saved.light_engine.lock().unwrap();
            assert_eq!(light.sky_light[1].get(3, 0, 3), 15);
            assert_eq!(light.sky_light[1].get(4, 0, 3), 15);
            assert_eq!(light.sky_light[0].get(3, 15, 3), 0);
        }
    }

    #[test]
    fn regional_opaque_removal_defers_when_it_would_relight_a_shaft() {
        let chunk = lit_chunk();
        let target = BlockPos::new(3, -48, 3);
        let stone = Block::STONE.default_state.id;
        chunk.set_block_absolute_y(3, -48, 3, stone);
        let mut light = chunk.light_engine.lock().unwrap();
        light.sky_light[0].set(3, 15, 3, 0);
        light.sky_light[1].set(3, 0, 3, 0);
        drop(light);
        let revision = chunk.section.terrain_revision();
        assert_eq!(
            chunk.try_apply_block_edit(
                target,
                (stone, BlockStateId::AIR),
                &|_| None,
                &|| true,
                &|_| true,
                RegionalBlockLighting::LocalOpaque { has_skylight: true },
            ),
            None
        );
        assert_eq!(chunk.section.terrain_revision(), revision);
        assert!(!chunk.is_dirty());
        assert_eq!(chunk.section.get_block_absolute_y(3, -48, 3), Some(stone));
        assert_eq!(
            chunk.light_engine.lock().unwrap().sky_light[1].get(3, 0, 3),
            0
        );
    }

    #[test]
    fn random_tick_cache_initializes_from_palette_contents() {
        let mut sections = vec![BlockPalette::default(), BlockPalette::default()];
        sections[1].set(0, 0, 0, Block::LAVA.default_state.id);

        let (cache, _mask) = ChunkSections::build_random_tick_sections_cache(&sections);
        let cache = cache.unwrap();
        assert!(!cache[0].is_randomly_ticking());
        assert!(cache[1].random_ticking_fluid_count > 0);
        assert!(cache[1].is_randomly_ticking());
    }

    #[test]
    fn random_tick_cache_updates_on_block_mutation() {
        let min_y = -64;
        let sections = ChunkSections::new(1, min_y);

        assert!(
            sections
                .random_tick_sections
                .read()
                .unwrap()
                .as_ref()
                .is_none_or(|c| !c[0].is_randomly_ticking()),
            "fresh sections should not be randomly ticking"
        );

        let random_block_state = Block::WHEAT.default_state.id;
        assert!(
            has_random_ticks(random_block_state),
            "test requires a known randomly ticking block state"
        );

        sections.set_block_absolute_y(0, min_y, 0, random_block_state);
        {
            let cache = sections.random_tick_sections.read().unwrap();
            let cache = cache.as_ref().unwrap();
            assert_eq!(cache[0].random_ticking_block_count, 1);
            assert_eq!(cache[0].random_ticking_fluid_count, 0);
            assert!(cache[0].is_randomly_ticking());
        };

        sections.set_block_absolute_y(0, min_y, 0, Block::STONE.default_state.id);
        {
            let cache = sections.random_tick_sections.read().unwrap();
            let cache = cache.as_ref().unwrap();
            assert_eq!(cache[0].random_ticking_block_count, 0);
            assert_eq!(cache[0].random_ticking_fluid_count, 0);
            assert!(!cache[0].is_randomly_ticking());
        };

        sections.set_block_absolute_y(0, min_y, 0, Block::LAVA.default_state.id);
        {
            let cache = sections.random_tick_sections.read().unwrap();
            let cache = cache.as_ref().unwrap();
            assert!(cache[0].random_ticking_fluid_count > 0);
            assert!(cache[0].is_randomly_ticking());
        }
    }

    #[test]
    fn heightmap_is_opaque() {
        use crate::chunk::ChunkHeightmapType;

        let air = Block::AIR.default_state;
        let stone = Block::STONE.default_state;
        let leaves = Block::OAK_LEAVES.default_state;
        let water = Block::WATER.default_state;

        // WORLD_SURFACE: Everything except air
        assert!(!ChunkHeightmapType::WorldSurface.is_opaque(air));
        assert!(ChunkHeightmapType::WorldSurface.is_opaque(stone));
        assert!(ChunkHeightmapType::WorldSurface.is_opaque(leaves));
        assert!(ChunkHeightmapType::WorldSurface.is_opaque(water));

        // MOTION_BLOCKING: Blocks movement OR is liquid
        assert!(!ChunkHeightmapType::MotionBlocking.is_opaque(air));
        assert!(ChunkHeightmapType::MotionBlocking.is_opaque(stone));
        assert!(ChunkHeightmapType::MotionBlocking.is_opaque(leaves)); // Leaves block movement
        assert!(ChunkHeightmapType::MotionBlocking.is_opaque(water)); // Water is liquid

        // MOTION_BLOCKING_NO_LEAVES: Blocks movement OR is liquid, but NOT leaves
        assert!(!ChunkHeightmapType::MotionBlockingNoLeaves.is_opaque(air));
        assert!(ChunkHeightmapType::MotionBlockingNoLeaves.is_opaque(stone));
        assert!(!ChunkHeightmapType::MotionBlockingNoLeaves.is_opaque(leaves)); // Excludes leaves
        assert!(ChunkHeightmapType::MotionBlockingNoLeaves.is_opaque(water)); // Water is liquid
    }

    #[test]
    fn chunk_custom_data() {
        use sculith_nbt::tag::NbtTag;

        let chunk = super::ChunkData::empty(0, 0);
        assert!(!chunk.has_custom_data("my_plugin", "test_key"));
        assert_eq!(chunk.get_custom_data("my_plugin", "test_key"), None);

        chunk.set_custom_data(
            "my_plugin",
            "test_key",
            NbtTag::String("hello_sculith".into()),
        );
        assert!(chunk.has_custom_data("my_plugin", "test_key"));
        assert_eq!(
            chunk.get_custom_data("my_plugin", "test_key"),
            Some(NbtTag::String("hello_sculith".into()))
        );

        chunk.set_custom_data("my_plugin", "number_key", NbtTag::Int(42));
        assert_eq!(
            chunk.get_custom_data("my_plugin", "number_key"),
            Some(NbtTag::Int(42))
        );

        chunk.remove_custom_data("my_plugin", "test_key");
        assert!(!chunk.has_custom_data("my_plugin", "test_key"));
        assert!(chunk.has_custom_data("my_plugin", "number_key"));
    }

    #[test]
    fn for_each_non_air_block_in_local_box_skips_air_clamps_bounds_and_breaks() {
        let sections = ChunkSections::new(2, -64);
        let stone = Block::STONE.default_state.id;
        let cave_air = Block::CAVE_AIR.default_state.id;
        let void_air = Block::VOID_AIR.default_state.id;

        let mut visited = Vec::new();
        let flow =
            sections.for_each_non_air_block_in_local_box(0, 15, -64, -33, 0, 15, |x, y, z, id| {
                visited.push((x, y, z, id));
                std::ops::ControlFlow::Continue(())
            });
        assert!(flow.is_continue());
        assert!(visited.is_empty());

        // Cover Homogeneous(stone) in section 1 (-48..=-33) and Heterogeneous in section 0 (-64..=-49).
        sections
            .block_sections
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)[1] =
            BlockPalette::Homogeneous(stone);
        sections.set_block_absolute_y(1, -60, 2, cave_air);
        sections.set_block_absolute_y(2, -60, 2, void_air);
        sections.set_block_absolute_y(3, -60, 2, stone);

        visited.clear();
        let flow =
            sections.for_each_non_air_block_in_local_box(0, 20, -80, -47, 0, 20, |x, y, z, id| {
                visited.push((x, y, z, id));
                std::ops::ControlFlow::Continue(())
            });
        assert!(flow.is_continue());
        assert!(visited.contains(&(3, -60, 2, stone)));
        assert!(!visited.iter().any(|&(_, _, _, id)| is_air(id)));
        assert!(
            visited
                .iter()
                .all(|&(x, y, z, _)| x < 16 && z < 16 && (-64..=-47).contains(&y))
        );
        assert_eq!(
            visited.iter().filter(|&&(_, y, _, _)| y == -48).count(),
            16 * 16
        );

        let mut stopped = 0;
        let flow =
            sections.for_each_non_air_block_in_local_box(0, 15, -64, -40, 0, 15, |_, _, _, _| {
                stopped += 1;
                std::ops::ControlFlow::Break(())
            });
        assert!(flow.is_break());
        assert_eq!(stopped, 1);
    }
}
