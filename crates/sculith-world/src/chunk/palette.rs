use std::{collections::HashMap, hash::Hash};

use sculith_data::{
    BlockState, BlockStateId,
    block_properties::{has_random_ticks, is_air, is_liquid},
    fluid::Fluid,
};
use sculith_util::{encompassing_bits, version::JavaMinecraftVersion};
use tracing::warn;

use super::format::{ChunkSectionBiomes, ChunkSectionBlockStates};

pub(crate) fn bedrock_palette_bits(palette_len: usize) -> u8 {
    match encompassing_bits(palette_len) {
        bits @ 0..=6 => bits,
        7..=8 => 8,
        _ => 16,
    }
}

/// 3d array indexed by y,z,x
type AbstractCube<T, const DIM: usize> = [[[T; DIM]; DIM]; DIM];

#[inline]
#[must_use]
pub fn has_random_ticking_fluid(id: BlockStateId) -> bool {
    Fluid::from_state_id(id).is_some_and(|fluid| Fluid::same_fluid_type(fluid.id, Fluid::LAVA.id))
}

/// Returns the block state for Bedrock's secondary water storage.
///
/// Java stores water inside waterlogged and aquatic block states, while Bedrock stores it in a
/// separate subchunk layer. Pure fluid blocks stay in the primary layer.
#[must_use]
pub fn bedrock_water_state(id: BlockStateId) -> BlockStateId {
    let state = BlockState::from_id(id);
    if state.is_waterlogged() || (state.is_liquid() && Fluid::from_state_id(id).is_none()) {
        sculith_data::Block::WATER.default_state.id
    } else {
        sculith_data::Block::AIR.default_state.id
    }
}

#[derive(Clone)]
pub struct HeterogeneousPaletteData<V: Hash + Eq + Copy, const DIM: usize> {
    storage: PaletteStorage<V, DIM>,
    palette: Vec<V>,
    counts: Vec<u16>,
}

#[derive(Clone)]
enum PaletteStorage<V, const DIM: usize> {
    Dense(Box<AbstractCube<V, DIM>>),
    Indexed(Indices<DIM>),
}

/// Horizontal layers occur in terrain, imported worlds and biome grids. Keep
/// the existing palette and counts, but store a single index for a uniform
/// plane. A partial edit materialises the usual Y/Z/X grid before remapping.
#[derive(Clone)]
enum Indices<const DIM: usize> {
    Grid(Box<AbstractCube<u8, DIM>>),
    Layers([u8; DIM]),
}

impl<const DIM: usize> Indices<DIM> {
    fn compact(grid: Box<AbstractCube<u8, DIM>>) -> Self {
        let mut layers = [0; DIM];
        for (layer, plane) in layers.iter_mut().zip(grid.iter()) {
            *layer = plane[0][0];
            if *plane != [[*layer; DIM]; DIM] {
                return Self::Grid(grid);
            }
        }
        Self::Layers(layers)
    }

    #[inline]
    fn get(&self, x: usize, y: usize, z: usize) -> usize {
        usize::from(match self {
            Self::Grid(grid) => grid[y][z][x],
            Self::Layers(layers) => layers[y],
        })
    }

    fn set(&mut self, x: usize, y: usize, z: usize, index: u8) {
        match self {
            Self::Grid(grid) => grid[y][z][x] = index,
            Self::Layers(layers) => {
                let mut grid = Box::new(layers.map(|entry| [[entry; DIM]; DIM]));
                grid[y][z][x] = index;
                *self = Self::Grid(grid);
            }
        }
    }

    fn remap(&mut self, old: usize, new: u8) {
        let entries = match self {
            Self::Grid(grid) => grid.as_flattened_mut().as_flattened_mut(),
            Self::Layers(layers) => layers.as_mut_slice(),
        };
        for index in entries {
            if usize::from(*index) == old {
                *index = new;
            }
        }
    }

    /// Pack the uniform Y planes directly. A word can straddle planes, but a
    /// palette index never straddles words. Padding and unused slots stay zero.
    fn pack_layers(layers: &[u8; DIM], bits: u8) -> Box<[i64]> {
        let bits = usize::from(bits);
        let per_word = 64 / bits;
        let plane = DIM * DIM;
        let mut output = vec![0i64; (DIM * plane).div_ceil(per_word)].into_boxed_slice();
        // One low bit per slot, including the 64 one-bit indices case.
        let ones = (u64::MAX >> (64 % bits)) / ((1u64 << bits) - 1);
        for (y, &index) in layers.iter().enumerate() {
            if index == 0 {
                continue;
            }
            debug_assert!(usize::from(index) < (1 << bits));
            let repeated = u64::from(index) * ones;
            let mut offset = y * plane;
            let end = offset + plane;
            if plane.is_multiple_of(per_word) {
                output[offset / per_word..end / per_word].fill(repeated as i64);
                continue;
            }
            while offset < end {
                let slot = offset % per_word;
                let count = (per_word - slot).min(end - offset);
                let low = u64::MAX >> (64 - count * bits);
                output[offset / per_word] |= ((repeated & low) << (slot * bits)) as i64;
                offset += count;
            }
        }
        output
    }

    fn flat(&self) -> std::borrow::Cow<'_, [u8]> {
        match self {
            Self::Grid(grid) => std::borrow::Cow::Borrowed(grid.as_flattened().as_flattened()),
            Self::Layers(layers) => std::borrow::Cow::Owned(
                layers
                    .iter()
                    .flat_map(|&i| std::iter::repeat_n(i, DIM * DIM))
                    .collect(),
            ),
        }
    }
}

impl<V: Hash + Eq + Copy + Default, const DIM: usize> HeterogeneousPaletteData<V, DIM> {
    #[inline]
    fn get(&self, x: usize, y: usize, z: usize) -> V {
        debug_assert!(x < DIM);
        debug_assert!(y < DIM);
        debug_assert!(z < DIM);

        match &self.storage {
            PaletteStorage::Dense(cube) => cube[y][z][x],
            PaletteStorage::Indexed(indices) => self.palette[indices.get(x, y, z)],
        }
    }

    /// Returns the Original
    fn set(&mut self, x: usize, y: usize, z: usize, value: V) -> V {
        debug_assert!(x < DIM);
        debug_assert!(y < DIM);
        debug_assert!(z < DIM);

        let original = self.get(x, y, z);
        if original == value {
            return original;
        }

        let original_index = self
            .palette
            .iter()
            .position(|v| v == &original)
            .unwrap_or(0);

        // Find or add the new value to the palette.
        let new_index = if let Some(new_index) = self.palette.iter().position(|v| v == &value) {
            self.counts[new_index] += 1;
            new_index
        } else {
            self.palette.push(value);
            self.counts.push(1);
            self.palette.len() - 1
        };

        // Handle storage upgrades or updates
        let mut upgraded = false;
        match &mut self.storage {
            PaletteStorage::Dense(cube) => {
                cube[y][z][x] = value;
            }
            PaletteStorage::Indexed(indices) => {
                if new_index <= 255 {
                    indices.set(x, y, z, new_index as u8);
                } else {
                    // Upgrade to Dense
                    let mut cube = Box::new([[[V::default(); DIM]; DIM]; DIM]);
                    for (i, v) in cube
                        .as_flattened_mut()
                        .as_flattened_mut()
                        .iter_mut()
                        .enumerate()
                    {
                        let y = i / (DIM * DIM);
                        let z = (i / DIM) % DIM;
                        let x = i % DIM;
                        *v = self.palette[indices.get(x, y, z)];
                    }
                    cube[y][z][x] = value;
                    self.storage = PaletteStorage::Dense(cube);
                    upgraded = true;
                }
            }
        }

        self.counts[original_index] -= 1;

        if self.counts[original_index] == 0 {
            let last_index = self.palette.len() - 1;
            // Remove from palette and counts Vecs if the count hits zero.
            self.palette.swap_remove(original_index);
            self.counts.swap_remove(original_index);

            if self.palette.capacity() > 16 && self.palette.len() < self.palette.capacity() / 2 {
                self.palette.shrink_to_fit();
                self.counts.shrink_to_fit();
            }

            // If we are indexed, we need to update all indices because swap_remove changed indices
            if !upgraded && let PaletteStorage::Indexed(indices) = &mut self.storage {
                indices.remap(last_index, original_index as u8);
            }
        }

        original
    }
}

/// A paletted container is a cube of registry ids. It uses a custom compression scheme based on how
/// may distinct registry ids are in the cube.
#[derive(Clone)]
pub enum PalettedContainer<V: Hash + Eq + Copy + Default, const DIM: usize> {
    Homogeneous(V),
    Heterogeneous(Box<HeterogeneousPaletteData<V, DIM>>),
}

impl<V: Hash + Eq + Copy + Default, const DIM: usize> PalettedContainer<V, DIM> {
    pub const SIZE: usize = DIM;
    pub const VOLUME: usize = DIM * DIM * DIM;

    fn from_cube(cube: Box<AbstractCube<V, DIM>>) -> Self {
        let mut palette: Vec<V> = Vec::new();
        let mut counts: Vec<u16> = Vec::new();

        // Iterate over the flattened cube to populate the palette and counts
        for val in cube.as_flattened().as_flattened() {
            if let Some(index) = palette.iter().position(|v| v == val) {
                // Value already exists, increment its count
                counts[index] += 1;
            } else {
                // New value, add it to the palette and start its count
                palette.push(*val);
                counts.push(1);
            }
        }

        if palette.len() == 1 {
            // Fast path: the cube is homogeneous, so we can store just one value
            Self::Homogeneous(palette[0])
        } else {
            // Heterogeneous cube, store the full data
            if palette.len() <= 256 && std::mem::size_of::<V>() > 1 {
                let mut indices = Box::new([[[0u8; DIM]; DIM]; DIM]);
                for (i, v) in cube.as_flattened().as_flattened().iter().enumerate() {
                    let idx = palette.iter().position(|p| p == v).unwrap_or(0);
                    indices.as_flattened_mut().as_flattened_mut()[i] = idx as u8;
                }
                Self::Heterogeneous(Box::new(HeterogeneousPaletteData {
                    storage: PaletteStorage::Indexed(Indices::compact(indices)),
                    palette,
                    counts,
                }))
            } else {
                Self::Heterogeneous(Box::new(HeterogeneousPaletteData {
                    storage: PaletteStorage::Dense(cube),
                    palette,
                    counts,
                }))
            }
        }
    }

    /// Builds a complete palette without paying the bookkeeping cost of individual mutations.
    #[expect(clippy::too_many_lines)]
    pub(crate) fn from_fn(mut value_at: impl FnMut(usize, usize, usize) -> V) -> Self {
        let first = value_at(0, 0, 0);
        let mut first_count: u16 = 1;
        let mut first_diff = None;

        'homogeneous: for y in 0..DIM {
            for z in 0..DIM {
                let x_start = usize::from(y == 0 && z == 0);
                for x in x_start..DIM {
                    let value = value_at(x, y, z);
                    if value == first {
                        first_count += 1;
                    } else {
                        first_diff = Some((x, y, z, value));
                        break 'homogeneous;
                    }
                }
            }
        }

        let Some((diff_x, diff_y, diff_z, second)) = first_diff else {
            return Self::Homogeneous(first);
        };

        let mut palette = Vec::with_capacity(16);
        palette.push(first);
        palette.push(second);
        let mut counts = Vec::<u16>::with_capacity(16);
        counts.push(first_count);
        counts.push(1);

        if std::mem::size_of::<V>() <= 1 {
            let mut cube = Box::new([[[first; DIM]; DIM]; DIM]);
            cube[diff_y][diff_z][diff_x] = second;
            let mut last_val = second;
            let mut last_idx = 1usize;

            for (y, plane) in cube.iter_mut().enumerate().skip(diff_y) {
                let z_start = if y == diff_y { diff_z } else { 0 };
                for (z, row) in plane.iter_mut().enumerate().skip(z_start) {
                    let x_start = if y == diff_y && z == diff_z {
                        diff_x + 1
                    } else {
                        0
                    };
                    for (x, cell) in row.iter_mut().enumerate().skip(x_start) {
                        let value = value_at(x, y, z);
                        *cell = value;
                        let index = if value == last_val {
                            last_idx
                        } else if let Some(idx) = palette.iter().position(|&e| e == value) {
                            last_val = value;
                            last_idx = idx;
                            idx
                        } else {
                            palette.push(value);
                            counts.push(0);
                            last_val = value;
                            last_idx = palette.len() - 1;
                            last_idx
                        };
                        counts[index] += 1;
                    }
                }
            }

            return Self::Heterogeneous(Box::new(HeterogeneousPaletteData {
                storage: PaletteStorage::Dense(cube),
                palette,
                counts,
            }));
        }

        let mut indices = Box::new([[[0u8; DIM]; DIM]; DIM]);
        indices[diff_y][diff_z][diff_x] = 1;
        let mut dense_cube: Option<Box<[[[V; DIM]; DIM]; DIM]>> = None;
        let mut last_val = second;
        let mut last_idx = 1usize;

        for y in diff_y..DIM {
            let z_start = if y == diff_y { diff_z } else { 0 };
            for z in z_start..DIM {
                let x_start = if y == diff_y && z == diff_z {
                    diff_x + 1
                } else {
                    0
                };
                for x in x_start..DIM {
                    let value = value_at(x, y, z);
                    let index = if value == last_val {
                        counts[last_idx] += 1;
                        last_idx
                    } else if value == first {
                        counts[0] += 1;
                        last_val = first;
                        last_idx = 0;
                        0
                    } else if let Some(idx) = palette.iter().position(|&e| e == value) {
                        counts[idx] += 1;
                        last_val = value;
                        last_idx = idx;
                        idx
                    } else {
                        palette.push(value);
                        counts.push(1);
                        let idx = palette.len() - 1;
                        last_val = value;
                        last_idx = idx;
                        if idx == 256 {
                            let mut cube = Box::new([[[first; DIM]; DIM]; DIM]);
                            for cy in 0..=y {
                                let cz_end = if cy == y { z + 1 } else { DIM };
                                for cz in 0..cz_end {
                                    let cx_end = if cy == y && cz == z { x } else { DIM };
                                    for cx in 0..cx_end {
                                        cube[cy][cz][cx] = palette[indices[cy][cz][cx] as usize];
                                    }
                                }
                            }
                            dense_cube = Some(cube);
                        }
                        idx
                    };

                    if let Some(cube) = &mut dense_cube {
                        cube[y][z][x] = value;
                    } else {
                        indices[y][z][x] = index as u8;
                    }
                }
            }
        }

        let storage = dense_cube.map_or_else(
            || PaletteStorage::Indexed(Indices::compact(indices)),
            PaletteStorage::Dense,
        );
        Self::Heterogeneous(Box::new(HeterogeneousPaletteData {
            storage,
            palette,
            counts,
        }))
    }

    fn bits_per_entry(&self) -> u8 {
        match self {
            Self::Homogeneous(_) => 0,
            Self::Heterogeneous(data) => encompassing_bits(data.counts.len()),
        }
    }

    pub fn to_palette_and_packed_data(&self, bits_per_entry: u8) -> (Box<[V]>, Box<[i64]>) {
        self.map_palette_and_pack(bits_per_entry, std::convert::identity)
    }

    fn map_palette_and_pack<T>(
        &self,
        bits_per_entry: u8,
        map: impl Fn(V) -> T,
    ) -> (Box<[T]>, Box<[i64]>) {
        match self {
            Self::Homogeneous(registry_id) => (Box::new([map(*registry_id)]), Box::new([])),
            Self::Heterogeneous(data) => {
                debug_assert!(bits_per_entry >= encompassing_bits(data.counts.len()));
                debug_assert!(bits_per_entry <= 15);

                // Don't use HashMap's here, because its slow
                let blocks_per_i64 = 64 / bits_per_entry;

                let packed_indices: Box<[i64]> = match &data.storage {
                    PaletteStorage::Dense(cube) => cube
                        .as_flattened()
                        .as_flattened()
                        .chunks(blocks_per_i64 as usize)
                        .map(|chunk| {
                            chunk.iter().enumerate().fold(0, |acc, (index, key)| {
                                let key_index =
                                    data.palette.iter().position(|&x| x == *key).unwrap_or(0);
                                debug_assert!((1 << bits_per_entry) > key_index);

                                let packed_offset_index =
                                    (key_index as u64) << (bits_per_entry as u64 * index as u64);
                                acc | packed_offset_index as i64
                            })
                        })
                        .collect(),
                    PaletteStorage::Indexed(Indices::Layers(layers)) => {
                        Indices::<DIM>::pack_layers(layers, bits_per_entry)
                    }
                    PaletteStorage::Indexed(Indices::Grid(grid)) => grid
                        .as_flattened()
                        .as_flattened()
                        .chunks(blocks_per_i64 as usize)
                        .map(|chunk| {
                            chunk.iter().enumerate().fold(0, |acc, (index, key_index)| {
                                let key_index = *key_index as usize;
                                debug_assert!((1 << bits_per_entry) > key_index);

                                let packed_offset_index =
                                    (key_index as u64) << (bits_per_entry as u64 * index as u64);
                                acc | packed_offset_index as i64
                            })
                        })
                        .collect(),
                };

                (
                    data.palette.iter().copied().map(map).collect(),
                    packed_indices,
                )
            }
        }
    }

    #[must_use]
    pub fn from_palette_and_packed_data(
        palette: &[V],
        packed_data: &[i64],
        minimum_bits_per_entry: u8,
    ) -> Self {
        if palette.is_empty() {
            warn!("No palette data! Defaulting...");
            return Self::Homogeneous(V::default());
        }

        if palette.len() == 1 {
            return Self::Homogeneous(palette[0]);
        }

        let bits_per_key = encompassing_bits(palette.len()).max(minimum_bits_per_entry);
        let index_mask = (1 << bits_per_key) - 1;
        let keys_per_i64 = 64 / bits_per_key;

        // Optimized path for indexed storage if palette is small enough
        if palette.len() <= 256 && std::mem::size_of::<V>() > 1 {
            let mut indices = Box::new([[[0u8; DIM]; DIM]; DIM]);
            let mut counts = vec![0u16; palette.len()];
            let indices_flat = indices.as_flattened_mut().as_flattened_mut();

            let mut packed_data_iter = packed_data.iter();
            let mut current_packed_word = *packed_data_iter.next().unwrap_or(&0);

            for (i, index_out) in indices_flat.iter_mut().enumerate().take(Self::VOLUME) {
                let bit_index_in_word = i % keys_per_i64 as usize;
                if bit_index_in_word == 0 && i > 0 {
                    current_packed_word = *packed_data_iter.next().unwrap_or(&0);
                }

                let lookup_index = ((current_packed_word as u64)
                    >> (bit_index_in_word as u64 * bits_per_key as u64))
                    & index_mask;

                let idx = lookup_index as usize;
                if idx < palette.len() {
                    *index_out = idx as u8;
                    counts[idx] += 1;
                } else {
                    warn!("Lookup index out of bounds! Defaulting...");
                    counts[0] += 1;
                }
            }

            return Self::Heterogeneous(Box::new(HeterogeneousPaletteData {
                storage: PaletteStorage::Indexed(Indices::compact(indices)),
                palette: palette.to_vec(),
                counts,
            }));
        }

        let mut decompressed_values = Vec::with_capacity(Self::VOLUME);

        let mut packed_data_iter = packed_data.iter();
        let mut current_packed_word = *packed_data_iter.next().unwrap_or(&0);

        for i in 0..Self::VOLUME {
            let bit_index_in_word = i % keys_per_i64 as usize;

            if bit_index_in_word == 0 && i > 0 {
                current_packed_word = *packed_data_iter.next().unwrap_or(&0);
            }

            let lookup_index = (current_packed_word as u64
                >> (bit_index_in_word as u64 * bits_per_key as u64))
                & index_mask;

            let value = palette
                .get(lookup_index as usize)
                .copied()
                .unwrap_or_else(|| {
                    warn!("Lookup index out of bounds! Defaulting...");
                    V::default()
                });

            decompressed_values.push(value);
        }

        // Now, with all decompressed values, build the counts.
        let mut counts = vec![0; palette.len()];

        for &value in &decompressed_values {
            // This is the key optimization: find the index in the palette Vec
            // and increment the corresponding count.
            if let Some(index) = palette.iter().position(|v| v == &value) {
                counts[index] += 1;
            } else {
                // This case should ideally not happen if the palette is complete.
                warn!("Decompressed value not found in palette!");
            }
        }

        let mut cube = Box::new([[[V::default(); DIM]; DIM]; DIM]);
        cube.as_flattened_mut()
            .as_flattened_mut()
            .copy_from_slice(&decompressed_values);

        Self::Heterogeneous(Box::new(HeterogeneousPaletteData {
            storage: PaletteStorage::Dense(cube),
            palette: palette.to_vec(),
            counts,
        }))
    }

    #[inline]
    pub fn get(&self, x: usize, y: usize, z: usize) -> V {
        match self {
            Self::Homogeneous(value) => *value,
            Self::Heterogeneous(data) => data.get(x, y, z),
        }
    }

    pub fn set(&mut self, x: usize, y: usize, z: usize, value: V) -> V {
        debug_assert!(x < Self::SIZE);
        debug_assert!(y < Self::SIZE);
        debug_assert!(z < Self::SIZE);

        match self {
            Self::Homogeneous(original) => {
                let original = *original;
                if value != original {
                    let mut cube = Box::new([[[original; DIM]; DIM]; DIM]);
                    cube[y][z][x] = value;
                    *self = Self::from_cube(cube);
                }
                original
            }
            Self::Heterogeneous(data) => {
                let original = data.set(x, y, z, value);
                if data.counts.len() == 1 {
                    *self = Self::Homogeneous(data.palette[0]);
                }
                original
            }
        }
    }

    /// Returns whether any stored value matches the predicate.
    #[must_use]
    pub fn contains_matching(&self, mut predicate: impl FnMut(V) -> bool) -> bool {
        match self {
            Self::Homogeneous(value) => predicate(*value),
            Self::Heterogeneous(data) => data
                .palette
                .iter()
                .zip(&data.counts)
                .any(|(&value, &count)| count > 0 && predicate(value)),
        }
    }

    pub fn iter(&self) -> Box<dyn Iterator<Item = V> + '_> {
        match self {
            Self::Homogeneous(registry_id) => {
                Box::new(std::iter::repeat_n(*registry_id, Self::VOLUME))
            }
            Self::Heterogeneous(data) => match &data.storage {
                PaletteStorage::Dense(cube) => {
                    Box::new(cube.as_flattened().as_flattened().iter().copied())
                }
                PaletteStorage::Indexed(Indices::Layers(layers)) => {
                    Box::new(layers.iter().flat_map(|&index| {
                        std::iter::repeat_n(data.palette[usize::from(index)], DIM * DIM)
                    }))
                }
                PaletteStorage::Indexed(Indices::Grid(indices)) => Box::new(
                    indices
                        .as_flattened()
                        .as_flattened()
                        .iter()
                        .map(|&idx| data.palette[idx as usize]),
                ),
            },
        }
    }

    pub fn is_empty(&self) -> bool {
        match self {
            Self::Homogeneous(value) => *value == V::default(),
            Self::Heterogeneous(_) => false,
        }
    }
}

impl<'a, V: Hash + Eq + Copy + Default, const DIM: usize> IntoIterator
    for &'a PalettedContainer<V, DIM>
{
    type Item = V;
    type IntoIter = Box<dyn Iterator<Item = Self::Item> + 'a>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

impl<V: Default + Hash + Eq + Copy, const DIM: usize> Default for PalettedContainer<V, DIM> {
    fn default() -> Self {
        Self::Homogeneous(V::default())
    }
}

pub(super) fn bedrock_biome_id(id: u8, legacy: bool) -> u8 {
    use sculith_data::biome::Biome;
    if legacy && id == Biome::ICE_CAVES.id {
        Biome::FROZEN_OCEAN.be_network_id
    } else {
        Biome::from_id(id).map_or(1, |b| b.be_network_id)
    }
}

impl BiomePalette {
    /// Direct palettes use this width for an unmodified vanilla registry.
    pub const DIRECT_BITS: u8 = BIOME_NETWORK_MAX_BITS;

    #[must_use]
    pub fn convert_network(&self) -> NetworkSerialization<u8> {
        self.encode_biomes(Self::DIRECT_BITS, std::convert::identity)
    }

    /// Java keeps the original biome IDs, but a pack can precede Ice Caves in
    /// the synchronized registry. Only the directly packed cells use its width.
    #[must_use]
    pub fn convert_java_network(
        &self,
        ice_caves_id: i32,
        direct_bits: u8,
    ) -> NetworkSerialization<i32> {
        use sculith_data::biome::Biome;

        let direct_bits = direct_bits.clamp(Self::DIRECT_BITS, 31);
        // A legacy projection can merge two entries. Rebuild the palette only
        // in that case, including when nine distinct biomes shrink to eight.
        if let Self::Heterogeneous(data) = self
            && let Ok(fallback) = u8::try_from(ice_caves_id)
            && fallback != Biome::ICE_CAVES.id
            && data.palette.contains(&Biome::ICE_CAVES.id)
            && data.palette.contains(&fallback)
        {
            return Self::from_fn(|x, y, z| {
                let id = data.get(x, y, z);
                if id == Biome::ICE_CAVES.id {
                    fallback
                } else {
                    id
                }
            })
            .encode_biomes(direct_bits, i32::from);
        }
        self.encode_biomes(direct_bits, |id| {
            if id == Biome::ICE_CAVES.id {
                ice_caves_id
            } else {
                i32::from(id)
            }
        })
    }

    fn encode_biomes<T: Into<i64>>(
        &self,
        direct_bits: u8,
        registry_id: impl Fn(u8) -> T,
    ) -> NetworkSerialization<T> {
        match self {
            Self::Homogeneous(id) => NetworkSerialization {
                bits_per_entry: 0,
                palette: NetworkPalette::Single(registry_id(*id)),
                packed_data: Box::new([]),
            },
            Self::Heterogeneous(data) => {
                let raw_bits_per_entry = encompassing_bits(data.counts.len());
                if raw_bits_per_entry > BIOME_NETWORK_MAX_MAP_BITS {
                    let bits_per_entry = direct_bits;
                    let values_per_i64 = 64 / bits_per_entry;
                    let mut packed_data =
                        Vec::with_capacity(Self::VOLUME.div_ceil(values_per_i64 as usize));
                    let mut current_idx = 0;
                    while current_idx < Self::VOLUME {
                        let mut acc = 0u64;
                        for i in 0..values_per_i64 as usize {
                            if current_idx + i < Self::VOLUME {
                                let y = (current_idx + i) / (Self::SIZE * Self::SIZE);
                                let z = ((current_idx + i) / Self::SIZE) % Self::SIZE;
                                let x = (current_idx + i) % Self::SIZE;
                                let value: i64 = registry_id(data.get(x, y, z)).into();
                                debug_assert!((0..(1i64 << bits_per_entry)).contains(&value));
                                acc |= (value as u64) << (bits_per_entry as u64 * i as u64);
                            }
                        }
                        packed_data.push(acc as i64);
                        current_idx += values_per_i64 as usize;
                    }

                    NetworkSerialization {
                        bits_per_entry,
                        palette: NetworkPalette::Direct,
                        packed_data: packed_data.into_boxed_slice(),
                    }
                } else {
                    let bits_per_entry = raw_bits_per_entry.max(BIOME_NETWORK_MIN_MAP_BITS);
                    let (palette, packed) = self.map_palette_and_pack(bits_per_entry, registry_id);

                    NetworkSerialization {
                        bits_per_entry,
                        palette: NetworkPalette::Indirect(palette),
                        packed_data: packed,
                    }
                }
            }
        }
    }

    #[must_use]
    pub fn convert_be_network(&self) -> BeNetworkSerialization<u8> {
        self.convert_be_network_for_protocol(false)
    }

    /// Protocol 2225 has no ice caves entry. Change the view, never the saved ID.
    #[must_use]
    pub fn convert_be_network_for_protocol(&self, legacy: bool) -> BeNetworkSerialization<u8> {
        let mapped = |id| bedrock_biome_id(id, legacy);
        match self {
            Self::Homogeneous(registry_id) => BeNetworkSerialization {
                bits_per_entry: 0,
                palette: NetworkPalette::Single(mapped(*registry_id)),
                packed_data: Box::new([]),
            },
            Self::Heterogeneous(data) => {
                let bits_per_entry = bedrock_palette_bits(data.palette.len());

                let key_to_index_map: HashMap<_, usize> = data
                    .palette
                    .iter()
                    .enumerate()
                    .map(|(index, key)| (*key, index))
                    .collect();
                // Biomes use four cells per axis. Resolve the palette lookup once
                // per biome cell before expanding each cell to the block grid.
                let indices: [[[u32; 4]; 4]; 4] = std::array::from_fn(|x| {
                    std::array::from_fn(|y| {
                        std::array::from_fn(|z| {
                            let key = data.get(x, z, y);
                            key_to_index_map.get(&key).copied().unwrap_or(0) as u32
                        })
                    })
                });

                let biomes_per_word = 32 / bits_per_entry;
                let volume: usize = 4096;
                let expected_word_count = volume.div_ceil(biomes_per_word as usize);
                let mut packed_data = Vec::with_capacity(expected_word_count);

                let mut current_word: u32 = 0;
                let mut current_index_in_word = 0;

                for x in 0..16 {
                    for y in 0..16 {
                        for z in 0..16 {
                            let key_index = indices[x / 4][y / 4][z / 4];
                            debug_assert!((1 << bits_per_entry) > key_index);

                            current_word |=
                                key_index << (bits_per_entry as u32 * current_index_in_word);
                            current_index_in_word += 1;

                            if current_index_in_word == biomes_per_word as u32 {
                                packed_data.push(current_word);
                                current_word = 0;
                                current_index_in_word = 0;
                            }
                        }
                    }
                }

                // Push any remaining bits if the volume isn't a multiple of biomes_per_word
                if current_index_in_word > 0 {
                    packed_data.push(current_word);
                }

                BeNetworkSerialization {
                    bits_per_entry,
                    palette: NetworkPalette::Indirect(
                        data.palette
                            .iter()
                            .copied()
                            .map(mapped)
                            .collect::<Vec<_>>()
                            .into_boxed_slice(),
                    ),
                    packed_data: packed_data.into_boxed_slice(),
                }
            }
        }
    }

    #[must_use]
    pub fn from_disk_nbt(nbt: ChunkSectionBiomes) -> Self {
        let palette = nbt.palette;

        Self::from_palette_and_packed_data(
            &palette,
            nbt.data.as_ref().unwrap_or(&Box::default()),
            BIOME_DISK_MIN_BITS,
        )
    }

    #[must_use]
    pub fn to_disk_nbt(&self) -> ChunkSectionBiomes {
        #[expect(clippy::unnecessary_min_or_max)]
        let bits_per_entry = self.bits_per_entry().max(BIOME_DISK_MIN_BITS);
        let (palette, packed_data) = self.to_palette_and_packed_data(bits_per_entry);
        ChunkSectionBiomes {
            data: if packed_data.is_empty() {
                None
            } else {
                Some(packed_data)
            },
            palette,
        }
    }
}

impl BlockPalette {
    /// A generated section is stored X/Y/Z. Compare all rows and all planes
    /// before taking the shortcut, including decorations added after terrain.
    pub(crate) fn from_layered_section(section: &[BlockStateId]) -> Option<Self> {
        let (planes, _) = section
            .get(..Self::VOLUME)?
            .as_chunks::<{ Self::SIZE * Self::SIZE }>();
        let (first, rest) = planes.split_first()?;
        let (rows, _) = first.as_chunks::<{ Self::SIZE }>();
        if rows.iter().any(|row| *row != [row[0]; Self::SIZE])
            || rest.iter().any(|plane| plane != first)
        {
            return None;
        }
        let mut palette = Vec::new();
        let mut counts = Vec::new();
        let mut layers = [0; Self::SIZE];
        for (index, row) in layers.iter_mut().zip(rows) {
            let state = row[0];
            let slot = palette
                .iter()
                .position(|&id| id == state)
                .unwrap_or_else(|| {
                    palette.push(state);
                    counts.push(0);
                    palette.len() - 1
                });
            counts[slot] += (Self::SIZE * Self::SIZE) as u16;
            *index = slot as u8;
        }
        if palette.len() == 1 {
            return Some(Self::Homogeneous(palette[0]));
        }
        Some(Self::Heterogeneous(Box::new(HeterogeneousPaletteData {
            storage: PaletteStorage::Indexed(Indices::Layers(layers)),
            palette,
            counts,
        })))
    }

    /// Bedrock reads Y first, so the same column repeats in every X/Z cell.
    /// A word boundary can land inside a column at 3, 5 or 6 bits per value.
    fn pack_bedrock_column(column: [u32; Self::SIZE], bits: u8) -> Box<[u32]> {
        let width = usize::from(bits);
        let per_word = 32 / width;
        let word_count = Self::VOLUME.div_ceil(per_word);
        let mut words = Vec::with_capacity(word_count);
        let mut y = 0;
        loop {
            let mut word = 0;
            for offset in 0..per_word {
                word |= column[y] << (offset * width);
                y = (y + 1) % Self::SIZE;
            }
            words.push(word);
            if y == 0 {
                break;
            }
        }
        while words.len() < word_count {
            let n = words.len().min(word_count - words.len());
            words.extend_from_within(..n);
        }
        let tail = Self::VOLUME % per_word;
        if tail != 0 {
            words[word_count - 1] &= (1 << (tail * width)) - 1;
        }
        words.into_boxed_slice()
    }

    /// Builds Bedrock's secondary water storage for blocks whose Java state also contains water.
    ///
    /// Bedrock expects mixed secondary storages to use a one-bit, air-first palette. The first
    /// entry is the default for every position not occupied by water.
    #[must_use]
    pub fn convert_be_water_network(&self) -> Option<BeNetworkSerialization<u32>> {
        let air = sculith_data::Block::AIR.default_state.id;
        let water = sculith_data::Block::WATER.default_state.id;
        match self {
            Self::Homogeneous(id) => {
                (bedrock_water_state(*id) != air).then_some(BeNetworkSerialization {
                    bits_per_entry: 0,
                    palette: NetworkPalette::Single(BlockState::to_be_network_id(water)),
                    packed_data: Box::new([]),
                })
            }
            Self::Heterogeneous(data) => {
                let water_states = data
                    .palette
                    .iter()
                    .map(|&id| bedrock_water_state(id) != air)
                    .collect::<Vec<_>>();
                if !water_states.iter().any(|&waterlogged| waterlogged) {
                    return None;
                }

                let key_to_index = match &data.storage {
                    PaletteStorage::Indexed(_) => HashMap::new(),
                    PaletteStorage::Dense(_) => data
                        .palette
                        .iter()
                        .enumerate()
                        .map(|(index, &id)| (id, index))
                        .collect(),
                };
                let mut packed_data = vec![0u32; Self::VOLUME / u32::BITS as usize];
                let mut output_index = 0;
                for x in 0..Self::SIZE {
                    for y in 0..Self::SIZE {
                        for z in 0..Self::SIZE {
                            let palette_index = match &data.storage {
                                PaletteStorage::Indexed(indices) => indices.get(x, z, y),
                                PaletteStorage::Dense(cube) => key_to_index[&cube[z][y][x]],
                            };
                            if water_states[palette_index] {
                                packed_data[output_index / u32::BITS as usize] |=
                                    1 << (output_index % u32::BITS as usize);
                            }
                            output_index += 1;
                        }
                    }
                }

                Some(BeNetworkSerialization {
                    bits_per_entry: 1,
                    palette: NetworkPalette::Indirect(Box::new([
                        BlockState::to_be_network_id(air),
                        BlockState::to_be_network_id(water),
                    ])),
                    packed_data: packed_data.into_boxed_slice(),
                })
            }
        }
    }

    #[must_use]
    pub fn convert_network(&self) -> NetworkSerialization<u16> {
        self.convert_java_network(JavaMinecraftVersion::V_26_3)
    }

    #[must_use]
    pub fn convert_java_network(&self, version: JavaMinecraftVersion) -> NetworkSerialization<u16> {
        match self {
            Self::Homogeneous(registry_id) => NetworkSerialization {
                bits_per_entry: 0,
                palette: NetworkPalette::Single(registry_id.java_id(version)),
                packed_data: Box::new([]),
            },
            Self::Heterogeneous(data) => {
                let raw_bits_per_entry = encompassing_bits(data.counts.len());
                if raw_bits_per_entry > BLOCK_NETWORK_MAX_MAP_BITS {
                    let bits_per_entry = BLOCK_NETWORK_MAX_BITS;
                    let values_per_i64 = 64 / bits_per_entry;
                    let mut packed_data =
                        Vec::with_capacity(Self::VOLUME.div_ceil(values_per_i64 as usize));
                    let mut current_idx = 0;
                    while current_idx < Self::VOLUME {
                        let mut acc = 0u64;
                        for i in 0..values_per_i64 as usize {
                            if current_idx + i < Self::VOLUME {
                                let y = (current_idx + i) / (Self::SIZE * Self::SIZE);
                                let z = ((current_idx + i) / Self::SIZE) % Self::SIZE;
                                let x = (current_idx + i) % Self::SIZE;
                                let value = data.get(x, y, z).java_id(version);
                                debug_assert!((1u32 << bits_per_entry) > u32::from(value));
                                acc |= (value as u64) << (bits_per_entry as u64 * i as u64);
                            }
                        }
                        packed_data.push(acc as i64);
                        current_idx += values_per_i64 as usize;
                    }

                    NetworkSerialization {
                        bits_per_entry,
                        palette: NetworkPalette::Direct,
                        packed_data: packed_data.into_boxed_slice(),
                    }
                } else {
                    let bits_per_entry = raw_bits_per_entry.max(BLOCK_NETWORK_MIN_MAP_BITS);
                    let (palette, packed) = self.to_palette_and_packed_data(bits_per_entry);

                    NetworkSerialization {
                        bits_per_entry,
                        palette: NetworkPalette::Indirect(
                            palette.iter().map(|v| v.java_id(version)).collect(),
                        ),
                        packed_data: packed,
                    }
                }
            }
        }
    }

    #[must_use]
    pub fn convert_be_network(&self) -> BeNetworkSerialization<u32> {
        match self {
            Self::Homogeneous(registry_id) => BeNetworkSerialization {
                bits_per_entry: 0,
                palette: NetworkPalette::Single(BlockState::to_be_network_id(*registry_id)),
                packed_data: Box::new([]),
            },
            Self::Heterogeneous(data) => {
                let bits_per_entry = bedrock_palette_bits(data.palette.len());

                let key_to_index_map: HashMap<_, usize> = data
                    .palette
                    .iter()
                    .enumerate()
                    .map(|(index, key)| (*key, index))
                    .collect();
                // Loaded palettes can repeat values. Preserve the existing last
                // matching index when translating their stored indices.
                let remapped_indices = match &data.storage {
                    PaletteStorage::Indexed(_) => data
                        .palette
                        .iter()
                        .map(|key| key_to_index_map[key])
                        .collect::<Vec<_>>(),
                    PaletteStorage::Dense(_) => Vec::new(),
                };

                let packed_data = if let PaletteStorage::Indexed(Indices::Layers(layers)) =
                    &data.storage
                {
                    Self::pack_bedrock_column(
                        layers.map(|key| remapped_indices[usize::from(key)] as u32),
                        bits_per_entry,
                    )
                } else {
                    let blocks_per_word = 32 / bits_per_entry;
                    let expected_word_count = Self::VOLUME.div_ceil(blocks_per_word as usize);
                    let mut packed_data = Vec::with_capacity(expected_word_count);

                    let mut current_word: u32 = 0;
                    let mut current_index_in_word = 0;

                    for x in 0..16 {
                        for y in 0..16 {
                            for z in 0..16 {
                                // Preserve the Bedrock axis order for both storage layouts.
                                let key_index = match &data.storage {
                                    PaletteStorage::Indexed(indices) => {
                                        remapped_indices[indices.get(x, z, y)]
                                    }
                                    PaletteStorage::Dense(cube) => {
                                        key_to_index_map.get(&cube[z][y][x]).copied().unwrap_or(0)
                                    }
                                };
                                debug_assert!((1 << bits_per_entry) > key_index);

                                current_word |= (key_index as u32)
                                    << (bits_per_entry as u32 * current_index_in_word);
                                current_index_in_word += 1;

                                if current_index_in_word == blocks_per_word as u32 {
                                    packed_data.push(current_word);
                                    current_word = 0;
                                    current_index_in_word = 0;
                                }
                            }
                        }
                    }

                    // Push any remaining bits if the volume isn't a multiple of blocks_per_word
                    if current_index_in_word > 0 {
                        packed_data.push(current_word);
                    }

                    packed_data.into_boxed_slice()
                };

                BeNetworkSerialization {
                    bits_per_entry,
                    palette: NetworkPalette::Indirect(
                        data.palette
                            .iter()
                            .map(|&id| BlockState::to_be_network_id(id))
                            .collect(),
                    ),
                    packed_data,
                }
            }
        }
    }

    /// Check if the entire chunk is filled with only air
    #[must_use]
    pub fn has_only_air(&self) -> bool {
        match self {
            Self::Homogeneous(id) => is_air(*id),
            Self::Heterogeneous(data) => data.palette.iter().all(|&id| is_air(id)),
        }
    }

    /// Two independent flags per Y. A partial edit materialises a grid, so
    /// a single column is representative only for these storage variants.
    pub(super) fn random_tick_layers(&self) -> Option<u32> {
        if let Self::Heterogeneous(data) = self
            && !matches!(data.storage, PaletteStorage::Indexed(Indices::Layers(_)))
        {
            return None;
        }
        let mut flags = 0;
        for y in 0..Self::SIZE {
            let state = self.get(0, y, 0);
            flags |= u32::from(has_random_ticks(state)) << (2 * y);
            flags |= u32::from(has_random_ticking_fluid(state)) << (2 * y + 1);
        }
        Some(flags)
    }

    #[must_use]
    pub fn random_ticking_counts(&self) -> (u16, u16) {
        match self {
            Self::Homogeneous(registry_id) => {
                let block_count = if has_random_ticks(*registry_id) {
                    Self::VOLUME as u16
                } else {
                    0
                };
                let fluid_count = if has_random_ticking_fluid(*registry_id) {
                    Self::VOLUME as u16
                } else {
                    0
                };
                (block_count, fluid_count)
            }
            Self::Heterogeneous(data) => data.palette.iter().zip(data.counts.iter()).fold(
                (0, 0),
                |(block_count, fluid_count), (registry_id, count)| {
                    let block_count = if has_random_ticks(*registry_id) {
                        block_count.saturating_add(*count)
                    } else {
                        block_count
                    };
                    let fluid_count = if has_random_ticking_fluid(*registry_id) {
                        fluid_count.saturating_add(*count)
                    } else {
                        fluid_count
                    };
                    (block_count, fluid_count)
                },
            ),
        }
    }

    #[must_use]
    pub fn non_air_block_count(&self) -> u16 {
        match self {
            Self::Homogeneous(registry_id) => {
                if is_air(*registry_id) {
                    0
                } else {
                    Self::VOLUME as u16
                }
            }
            Self::Heterogeneous(data) => data
                .palette
                .iter()
                .zip(data.counts.iter())
                .filter_map(|(registry_id, count)| (!is_air(*registry_id)).then_some(*count))
                .sum(),
        }
    }

    #[must_use]
    pub fn liquid_block_count(&self) -> u16 {
        match self {
            Self::Homogeneous(registry_id) => {
                if is_liquid(*registry_id) {
                    Self::VOLUME as u16
                } else {
                    0
                }
            }
            Self::Heterogeneous(data) => data
                .palette
                .iter()
                .zip(data.counts.iter())
                .filter_map(|(registry_id, count)| is_liquid(*registry_id).then_some(*count))
                .sum(),
        }
    }

    #[must_use]
    pub fn from_disk_nbt(nbt: ChunkSectionBlockStates) -> Self {
        let palette = nbt.palette;

        Self::from_palette_and_packed_data(
            &palette,
            nbt.data.as_ref().unwrap_or(&Box::default()),
            BLOCK_DISK_MIN_BITS,
        )
    }

    #[must_use]
    pub fn to_disk_nbt(&self) -> ChunkSectionBlockStates {
        let bits_per_entry = self.bits_per_entry().max(BLOCK_DISK_MIN_BITS);
        let (palette, packed_data) = self.to_palette_and_packed_data(bits_per_entry);
        ChunkSectionBlockStates {
            data: if packed_data.is_empty() {
                None
            } else {
                Some(packed_data)
            },
            palette,
        }
    }

    pub(crate) fn write_pump_binary(&self, out: &mut Vec<u8>) {
        use bytes::BufMut;

        match self {
            Self::Homogeneous(id) => {
                out.put_u8(0);
                out.put_u16(id.as_u16());
            }
            Self::Heterogeneous(data) => match &data.storage {
                PaletteStorage::Indexed(indices) => {
                    out.put_u8(1);
                    out.put_u16(data.palette.len() as u16);
                    for (&id, &count) in data.palette.iter().zip(&data.counts) {
                        out.put_u16(id.as_u16());
                        out.put_u16(count);
                    }
                    out.extend_from_slice(&indices.flat());
                }
                PaletteStorage::Dense(cube) => {
                    out.put_u8(2);
                    for &id in cube.as_flattened().as_flattened() {
                        out.put_u16(id.as_u16());
                    }
                }
            },
        }
    }

    pub(crate) fn read_pump_binary(buf: &mut &[u8]) -> Result<Self, super::ChunkParsingError> {
        use bytes::Buf;

        if !buf.has_remaining() {
            return Err(super::ChunkParsingError::ErrorDeserializingChunk(
                "Unexpected EOF reading block palette mode".into(),
            ));
        }
        match buf.get_u8() {
            0 => {
                if buf.remaining() < 2 {
                    return Err(super::ChunkParsingError::ErrorDeserializingChunk(
                        "Unexpected EOF reading homogeneous block palette".into(),
                    ));
                }
                Ok(Self::Homogeneous(BlockStateId::new_or_air(buf.get_u16())))
            }
            1 => {
                if buf.remaining() < 2 {
                    return Err(super::ChunkParsingError::ErrorDeserializingChunk(
                        "Unexpected EOF reading indexed block palette length".into(),
                    ));
                }
                let palette_len = buf.get_u16() as usize;
                if !(1..=256).contains(&palette_len)
                    || buf.remaining() < palette_len * 4 + Self::VOLUME
                {
                    return Err(super::ChunkParsingError::ErrorDeserializingChunk(
                        "Invalid indexed block palette length".into(),
                    ));
                }
                let mut palette = Vec::with_capacity(palette_len);
                for _ in 0..palette_len {
                    palette.push(BlockStateId::new_or_air(buf.get_u16()));
                    buf.advance(2);
                }
                if palette_len == 1 {
                    buf.advance(Self::VOLUME);
                    return Ok(Self::Homogeneous(palette[0]));
                }
                let mut indices = Box::new([[[0u8; Self::SIZE]; Self::SIZE]; Self::SIZE]);
                let flat = indices.as_flattened_mut().as_flattened_mut();
                flat.copy_from_slice(&buf[..Self::VOLUME]);
                buf.advance(Self::VOLUME);

                let mut counts = vec![0; palette_len];
                for idx in flat.iter_mut() {
                    if *idx as usize >= palette_len {
                        *idx = 0;
                    }
                    counts[*idx as usize] += 1;
                }
                Ok(Self::Heterogeneous(Box::new(HeterogeneousPaletteData {
                    storage: PaletteStorage::Indexed(Indices::compact(indices)),
                    palette,
                    counts,
                })))
            }
            2 => {
                if buf.remaining() < Self::VOLUME * 2 {
                    return Err(super::ChunkParsingError::ErrorDeserializingChunk(
                        "Unexpected EOF reading dense block palette".into(),
                    ));
                }
                let mut cube =
                    Box::new([[[BlockStateId::AIR; Self::SIZE]; Self::SIZE]; Self::SIZE]);
                for slot in cube.as_flattened_mut().as_flattened_mut() {
                    *slot = BlockStateId::new_or_air(buf.get_u16());
                }
                Ok(Self::from_cube(cube))
            }
            mode => Err(super::ChunkParsingError::ErrorDeserializingChunk(format!(
                "Unknown block palette mode {mode}"
            ))),
        }
    }
}

impl BiomePalette {
    pub(crate) fn write_pump_binary(&self, out: &mut Vec<u8>) {
        use bytes::BufMut;

        match self {
            Self::Homogeneous(id) => {
                out.put_u8(0);
                out.put_u8(*id);
            }
            Self::Heterogeneous(data) => {
                out.put_u8(1);
                out.put_u8(data.palette.len() as u8);
                for (&id, &count) in data.palette.iter().zip(&data.counts) {
                    out.put_u8(id);
                    out.put_u16(count);
                }
                match &data.storage {
                    PaletteStorage::Dense(cube) => {
                        out.extend_from_slice(cube.as_flattened().as_flattened());
                    }
                    PaletteStorage::Indexed(indices) => {
                        for &idx in indices.flat().as_ref() {
                            out.put_u8(data.palette.get(idx as usize).copied().unwrap_or(0));
                        }
                    }
                }
            }
        }
    }

    pub(crate) fn read_pump_binary(buf: &mut &[u8]) -> Result<Self, super::ChunkParsingError> {
        use bytes::Buf;

        if !buf.has_remaining() {
            return Err(super::ChunkParsingError::ErrorDeserializingChunk(
                "Unexpected EOF reading biome palette mode".into(),
            ));
        }
        match buf.get_u8() {
            0 => {
                if !buf.has_remaining() {
                    return Err(super::ChunkParsingError::ErrorDeserializingChunk(
                        "Unexpected EOF reading homogeneous biome palette".into(),
                    ));
                }
                Ok(Self::Homogeneous(buf.get_u8()))
            }
            1 => {
                if !buf.has_remaining() {
                    return Err(super::ChunkParsingError::ErrorDeserializingChunk(
                        "Unexpected EOF reading heterogeneous biome palette length".into(),
                    ));
                }
                let palette_len = buf.get_u8() as usize;
                if !(1..=Self::VOLUME).contains(&palette_len)
                    || buf.remaining() < palette_len * 3 + Self::VOLUME
                {
                    return Err(super::ChunkParsingError::ErrorDeserializingChunk(
                        "Invalid heterogeneous biome palette length".into(),
                    ));
                }
                let mut palette = Vec::with_capacity(palette_len);
                let mut counts = Vec::with_capacity(palette_len);
                let mut count_sum = 0u32;
                for _ in 0..palette_len {
                    palette.push(buf.get_u8());
                    let c = buf.get_u16();
                    counts.push(c);
                    count_sum += u32::from(c);
                }
                let mut cube = Box::new([[[0u8; Self::SIZE]; Self::SIZE]; Self::SIZE]);
                cube.as_flattened_mut()
                    .as_flattened_mut()
                    .copy_from_slice(&buf[..Self::VOLUME]);
                buf.advance(Self::VOLUME);
                if palette_len == 1 {
                    return Ok(Self::Homogeneous(palette[0]));
                }
                if count_sum != Self::VOLUME as u32 {
                    return Ok(Self::from_cube(cube));
                }
                Ok(Self::Heterogeneous(Box::new(HeterogeneousPaletteData {
                    storage: PaletteStorage::Dense(cube),
                    palette,
                    counts,
                })))
            }
            mode => Err(super::ChunkParsingError::ErrorDeserializingChunk(format!(
                "Unknown biome palette mode {mode}"
            ))),
        }
    }
}

/// Represents the different types of data encoding used in Minecraft's bit-packed chunk sections.
///
/// Minecraft uses a "Palette" system to compress chunk data. Instead of sending a full
/// 15-bit `BlockState` ID for every block, it sends a smaller index (e.g., 4 bits) that
/// points to a value in these palettes.
pub enum NetworkPalette<V> {
    /// **Single Value Palette (Bits per entry: 0)**
    ///
    /// Used when an entire chunk section (16x16x16) consists of only one type of block or biome.
    /// No data array follows this palette in the network buffer.
    Single(V),
    /// **Indirect Palette (Bits per entry: 1-8 for blocks, 1-3 for biomes)**
    ///
    /// A list of unique values present in the section. The data array contains indices
    /// pointing into this list.
    Indirect(Box<[V]>),
    /// **Direct Palette (Bits per entry: 15+ for blocks, 6+ for biomes)**
    ///
    /// Used when the section is too complex for a small palette. The data array
    /// contains global Registry IDs directly. No palette list is sent.
    Direct,
}

pub struct NetworkSerialization<V> {
    pub bits_per_entry: u8,
    pub palette: NetworkPalette<V>,
    pub packed_data: Box<[i64]>,
}

pub struct BeNetworkSerialization<V> {
    pub bits_per_entry: u8,
    pub palette: NetworkPalette<V>,
    pub packed_data: Box<[u32]>,
}

// According to the wiki, palette serialization for disk and network is different. Disk
// serialization always uses a palette if greater than one entry. Network serialization packs ids
// directly instead of using a palette above a certain bits-per-entry

// TODO: Do our own testing; do we really need to handle network and disk serialization differently?
pub type BlockPalette = PalettedContainer<BlockStateId, 16>;
const BLOCK_DISK_MIN_BITS: u8 = 4;
const BLOCK_NETWORK_MIN_MAP_BITS: u8 = 4;
const BLOCK_NETWORK_MAX_MAP_BITS: u8 = 8;
pub(crate) const BLOCK_NETWORK_MAX_BITS: u8 = 16;

pub type BiomePalette = PalettedContainer<u8, 4>;
const BIOME_DISK_MIN_BITS: u8 = 0;
const BIOME_NETWORK_MIN_MAP_BITS: u8 = 1;
const BIOME_NETWORK_MAX_MAP_BITS: u8 = 3;
pub(crate) const BIOME_NETWORK_MAX_BITS: u8 = 7;

#[cfg(test)]
mod tests {
    use super::{BlockPalette, NetworkPalette, PalettedContainer};
    use sculith_data::{Block, BlockStateId};

    #[test]
    fn matching_visits_distinct_values_after_mutations() {
        let mut palette = BlockPalette::default();
        let plate = Block::STONE_PRESSURE_PLATE.default_state.id;
        assert!(!palette.contains_matching(|state| state == plate));
        palette.set(1, 2, 3, plate);
        assert!(palette.contains_matching(|state| state == plate));
        let mut visited = Vec::new();
        assert!(!palette.contains_matching(|state| {
            visited.push(state);
            false
        }));
        assert_eq!(visited.len(), 2);
        palette.set(1, 2, 3, Block::AIR.default_state.id);
        assert!(!palette.contains_matching(|state| state == plate));
    }

    #[test]
    fn matching_ignores_unused_entries_in_packed_palettes() {
        let indexed =
            PalettedContainer::<u16, 2>::from_palette_and_packed_data(&[10, 20, 30], &[2], 2);
        assert!(indexed.contains_matching(|value| value == 10));
        assert!(indexed.contains_matching(|value| value == 30));
        assert!(!indexed.contains_matching(|value| value == 20));

        let dense =
            PalettedContainer::<u8, 2>::from_palette_and_packed_data(&[10, 20, 30], &[2], 2);
        assert!(dense.contains_matching(|value| value == 10));
        assert!(dense.contains_matching(|value| value == 30));
        assert!(!dense.contains_matching(|value| value == 20));
    }

    #[test]
    fn matching_includes_fallback_for_invalid_packed_indices() {
        let palette =
            PalettedContainer::<u16, 2>::from_palette_and_packed_data(&[10, 20, 30], &[0xffff], 2);
        assert!(palette.iter().all(|value| value == 10));
        assert!(palette.contains_matching(|value| value == 10));
        assert!(!palette.contains_matching(|value| value == 20 || value == 30));
    }

    #[test]
    fn matching_uses_stored_indices_when_binary_counts_are_incorrect()
    -> Result<(), Box<dyn std::error::Error>> {
        use bytes::BufMut;

        let plate = Block::STONE_PRESSURE_PLATE.default_state.id;
        let air = Block::AIR.default_state.id;
        let mut encoded = vec![1, 0, 2];
        encoded.put_u16(plate.as_u16());
        encoded.put_u16(0);
        encoded.put_u16(air.as_u16());
        encoded.put_u16(BlockPalette::VOLUME as u16);
        encoded.resize(encoded.len() + BlockPalette::VOLUME, 0);
        let palette = BlockPalette::read_pump_binary(&mut encoded.as_slice())?;
        assert!(palette.iter().all(|value| value == plate));
        assert!(palette.contains_matching(|value| value == plate));
        assert!(!palette.contains_matching(|value| value == air));
        Ok(())
    }

    fn network_palette_values(palette: NetworkPalette<u16>) -> Option<Box<[u16]>> {
        match palette {
            NetworkPalette::Single(value) => Some(Box::new([value])),
            NetworkPalette::Indirect(values) => Some(values),
            NetworkPalette::Direct => None,
        }
    }

    fn assert_bulk_matches_mutations(value_at: impl Fn(usize, usize, usize) -> BlockStateId) {
        let mut mutated = BlockPalette::default();
        for y in 0..BlockPalette::SIZE {
            for z in 0..BlockPalette::SIZE {
                for x in 0..BlockPalette::SIZE {
                    mutated.set(x, y, z, value_at(x, y, z));
                }
            }
        }
        let bulk = BlockPalette::from_fn(value_at);

        assert_eq!(
            mutated.iter().collect::<Vec<_>>(),
            bulk.iter().collect::<Vec<_>>()
        );
        assert_eq!(
            mutated.random_ticking_counts(),
            bulk.random_ticking_counts()
        );
        assert_eq!(mutated.non_air_block_count(), bulk.non_air_block_count());
        assert_eq!(mutated.liquid_block_count(), bulk.liquid_block_count());

        let mutated_network = mutated.convert_network();
        let bulk_network = bulk.convert_network();
        assert_eq!(mutated_network.bits_per_entry, bulk_network.bits_per_entry);
        assert_eq!(mutated_network.packed_data, bulk_network.packed_data);
        assert_eq!(
            network_palette_values(mutated_network.palette),
            network_palette_values(bulk_network.palette)
        );
    }

    #[test]
    fn bedrock_column_words_repeat_across_word_boundaries_and_clear_padding() {
        for bits in [1, 2, 3, 4, 5, 6, 8, 16] {
            let column = std::array::from_fn(|y| (y as u32 * 3277 + 5) & ((1 << bits) - 1));
            let words = BlockPalette::pack_bedrock_column(column, bits);
            let slots = 32 / usize::from(bits);
            let reference = (0..BlockPalette::VOLUME)
                .map(|i| column[i % 16])
                .collect::<Vec<_>>();
            let full = reference
                .chunks(slots)
                .map(|part| {
                    part.iter()
                        .enumerate()
                        .fold(0, |w, (i, &value)| w | (value << (i * usize::from(bits))))
                })
                .collect::<Vec<_>>();
            assert_eq!(&*words, full.as_slice(), "bits={bits}");
        }
    }

    #[test]
    fn generated_layers_require_identical_columns_and_keep_counts() -> Result<(), &'static str> {
        let mut section = vec![BlockStateId::AIR; BlockPalette::VOLUME];
        assert!(matches!(
            BlockPalette::from_layered_section(&section),
            Some(BlockPalette::Homogeneous(_))
        ));
        let blocks = [
            Block::STONE.default_state.id,
            Block::WATER.default_state.id,
            BlockStateId::AIR,
            Block::STONE.default_state.id,
            Block::LAVA.default_state.id,
        ];
        for (i, cell) in section.iter_mut().enumerate() {
            *cell = blocks[(i / 16 % 16) % blocks.len()];
        }
        let actual = BlockPalette::from_layered_section(&section).ok_or("missing layer palette")?;
        let expected = BlockPalette::from_fn(|x, y, z| section[(x * 16 + y) * 16 + z]);
        let mut direct = Vec::new();
        let mut reference = Vec::new();
        actual.write_pump_binary(&mut direct);
        expected.write_pump_binary(&mut reference);
        assert_eq!(direct, reference);
        assert_eq!(
            actual.convert_be_network().packed_data,
            expected.convert_be_network().packed_data
        );
        assert!(BlockPalette::from_layered_section(&section[..4095]).is_none());
        section[4095] = BlockStateId::AIR;
        assert!(BlockPalette::from_layered_section(&section).is_none());
        section[4095] = blocks[0];
        section[14] = BlockStateId::AIR;
        assert!(BlockPalette::from_layered_section(&section).is_none());
        Ok(())
    }

    #[test]
    fn packed_planes_match_each_slot_including_partial_and_straddling_words() {
        fn compare<const SIDE: usize>(bits: u8) {
            let mask = (1usize << bits) - 1;
            let layers = std::array::from_fn::<_, SIDE, _>(|y| ((y * 137 + 3) & mask) as u8);
            let packed = super::Indices::<SIDE>::pack_layers(&layers, bits);
            let per_word = 64 / usize::from(bits);
            let grid: Vec<u8> = layers
                .into_iter()
                .flat_map(|idx| std::iter::repeat_n(idx, SIDE * SIDE))
                .collect();
            let expected: Vec<i64> = grid
                .chunks(per_word)
                .map(|part| {
                    part.iter()
                        .rev()
                        .fold(0u64, |acc, i| (acc << bits) | u64::from(*i))
                        as i64
                })
                .collect();
            assert_eq!(&*packed, &expected, "side {SIDE} bits {bits}");
        }
        for bits in 1..=15 {
            compare::<4>(bits);
            compare::<16>(bits);
        }
    }

    #[test]
    fn uniform_planes_keep_original_indices_until_first_edit()
    -> Result<(), super::super::ChunkParsingError> {
        use super::{Indices, PaletteStorage};
        let layers = [
            BlockStateId::AIR,
            Block::GRASS_BLOCK.default_state.id,
            Block::LAVA.default_state.id,
            Block::STONE.default_state.id,
        ];
        let mut compact = BlockPalette::from_fn(|_, y, _| layers[y % 4]);
        let is_layered = |palette: &BlockPalette| {
            matches!(palette, BlockPalette::Heterogeneous(data)
            if matches!(data.storage,PaletteStorage::Indexed(Indices::Layers(_))))
        };
        assert!(is_layered(&compact));
        let mut full = compact.clone();
        // Using an existing entry does not alter the palette order.
        full.set(3, 5, 7, layers[0]);
        assert!(!is_layered(&full));
        assert_eq!(compact.get(3, 5, 7), layers[1]);
        full.set(3, 5, 7, layers[1]);
        assert!(compact.iter().eq(&full));
        assert_eq!(
            compact.convert_be_network().packed_data,
            full.convert_be_network().packed_data
        );
        assert_eq!(
            compact.to_palette_and_packed_data(5),
            full.to_palette_and_packed_data(5)
        );

        let mut bytes = Vec::new();
        full.write_pump_binary(&mut bytes);
        let mut packed = Vec::new();
        compact.write_pump_binary(&mut packed);
        assert_eq!(bytes, packed);
        let restored = BlockPalette::read_pump_binary(&mut packed.as_slice())?;
        assert!(is_layered(&restored));
        assert!(restored.iter().eq(&full));

        assert_eq!(compact.set(0, 1, 0, layers[1]), layers[1]);
        assert!(is_layered(&compact));
        for z in 0..16 {
            for x in 0..16 {
                for y in (1..16).step_by(4) {
                    compact.set(x, y, z, layers[0]);
                }
            }
        }
        assert!(!is_layered(&compact));
        assert!(!compact.contains_matching(|id| id == layers[1]));
        assert_eq!(compact.get(15, 15, 15), layers[3]);
        assert_eq!(compact.get(15, 13, 15), layers[0]);
        assert_eq!(compact.get(15, 14, 15), layers[2]);
        Ok(())
    }

    #[test]
    fn bulk_palette_matches_individual_mutations() {
        let states = [
            Block::AIR.default_state.id,
            Block::STONE.default_state.id,
            Block::WATER.default_state.id,
            Block::LAVA.default_state.id,
        ];
        assert_bulk_matches_mutations(|x, y, z| states[(x + y + z) % states.len()]);
    }

    #[test]
    fn bulk_palette_handles_homogeneous_sections() {
        assert_bulk_matches_mutations(|_, _, _| Block::STONE.default_state.id);
    }

    #[test]
    fn bulk_palette_handles_direct_network_palettes() {
        assert_bulk_matches_mutations(|x, y, z| {
            BlockStateId::new_or_air(((y * 256 + z * 16 + x) % 300) as u16)
        });
    }

    #[test]
    fn bedrock_palette_uses_supported_bit_widths() {
        let palette = BlockPalette::from_fn(|x, y, z| {
            BlockStateId::new(((y * 256 + z * 16 + x) % 65) as u16).unwrap()
        });
        let network = palette.convert_be_network();

        assert_eq!(network.bits_per_entry, 8);
        assert_eq!(network.packed_data.len(), 1024);
        assert!(matches!(network.palette, NetworkPalette::Indirect(values) if values.len() == 65));
    }

    #[test]
    fn bedrock_indexed_palette_keeps_last_matching_duplicate() {
        let air = Block::AIR.default_state.id;
        let stone = Block::STONE.default_state.id;
        let palette = BlockPalette::from_palette_and_packed_data(&[air, stone, air], &[], 2);
        let network = palette.convert_be_network();

        assert_eq!(network.bits_per_entry, 2);
        assert_eq!(
            &*network.packed_data,
            &[0xaaaa_aaaa; BlockPalette::VOLUME / 16]
        );
    }

    #[test]
    fn bedrock_water_palette_uses_bedrock_block_order() {
        let mut palette = BlockPalette::default();
        palette.set(1, 2, 3, Block::SEAGRASS.default_state.id);

        let network = palette.convert_be_water_network().unwrap();
        let (x, y, z) = (1, 2, 3);
        let bedrock_index = x * 256 + z * 16 + y;

        assert_eq!(network.bits_per_entry, 1);
        assert_eq!(
            network.packed_data[bedrock_index / 32],
            1 << (bedrock_index % 32)
        );
        assert_eq!(
            network
                .packed_data
                .iter()
                .filter(|&&word| word != 0)
                .count(),
            1
        );
    }
}
