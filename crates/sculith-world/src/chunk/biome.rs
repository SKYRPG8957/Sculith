//! The generator and older Java clients sample a 4³ grid. Keep its compact
//! representation unless an edit actually splits one of those cells.
use super::palette::{BeNetworkSerialization, BiomePalette, NetworkPalette, bedrock_palette_bits};
use super::{ChunkData, ChunkParsingError, ChunkSections};
use sculith_data::biome::Biome;
use sculith_nbt::{compound::NbtCompound, tag::NbtTag};
use std::sync::atomic::Ordering;

const SIDE: usize = 16;
const VOLUME: usize = SIDE * SIDE * SIDE;
const CELL: usize = SIDE / BiomePalette::SIZE;
const fn offset(x: usize, y: usize, z: usize) -> usize {
    (y * SIDE + z) * SIDE + x
}

#[derive(Clone)]
pub enum BiomeSection {
    Quarts(BiomePalette),
    Detailed(Box<BlockBiomes>),
}

#[derive(Clone)]
pub struct BlockBiomes {
    quarts: BiomePalette,
    ids: [u8; VOLUME],
}

impl BlockBiomes {
    #[must_use]
    pub const fn ids(&self) -> &[u8; VOLUME] {
        &self.ids
    }

    /// Map before deduplication. Multiple biomes can share a legacy wire ID.
    /// Up to 256 distinct input IDs fit in the u8 section index.
    pub fn remap<T: Eq>(&self, map: impl Fn(u8) -> T) -> (Vec<T>, [u8; 256]) {
        let mut palette = Vec::new();
        let mut seen = [false; 256];
        let mut indices = [0; 256];
        for &id in &self.ids {
            let i = usize::from(id);
            if !seen[i] {
                let mapped = map(id);
                let index = palette
                    .iter()
                    .position(|entry| *entry == mapped)
                    .unwrap_or_else(|| {
                        palette.push(mapped);
                        palette.len() - 1
                    });
                indices[i] = index as u8;
                seen[i] = true;
            }
        }
        (palette, indices)
    }

    fn bedrock(&self, legacy: bool) -> BeNetworkSerialization<u8> {
        let (palette, indices) = self.remap(|id| super::palette::bedrock_biome_id(id, legacy));
        if let [id] = palette.as_slice() {
            return BeNetworkSerialization {
                bits_per_entry: 0,
                palette: NetworkPalette::Single(*id),
                packed_data: Box::new([]),
            };
        }
        let bits_per_entry = bedrock_palette_bits(palette.len());
        let bits = usize::from(bits_per_entry);
        let per_word = 32 / bits;
        let mut words = vec![0u32; VOLUME.div_ceil(per_word)];
        // Bedrock scans Y first, then Z, then X. Java and the save use X, Z, Y.
        for (index, &id) in self.ids.iter().enumerate() {
            let wire = offset(index >> 8, index & 15, index >> 4 & 15);
            words[wire / per_word] |=
                u32::from(indices[usize::from(id)]) << (wire % per_word * bits);
        }
        BeNetworkSerialization {
            bits_per_entry,
            palette: NetworkPalette::Indirect(palette.into_boxed_slice()),
            packed_data: words.into_boxed_slice(),
        }
    }
}

impl From<BiomePalette> for BiomeSection {
    fn from(palette: BiomePalette) -> Self {
        Self::Quarts(palette)
    }
}

impl BiomeSection {
    #[must_use]
    pub fn quarts(&self) -> &BiomePalette {
        match self {
            Self::Quarts(palette) => palette,
            Self::Detailed(data) => &data.quarts,
        }
    }

    #[must_use]
    pub fn get(&self, x: usize, y: usize, z: usize) -> u8 {
        self.quarts().get(x, y, z)
    }

    #[must_use]
    pub fn block(&self, x: usize, y: usize, z: usize) -> u8 {
        match self {
            Self::Quarts(palette) => palette.get(x / CELL, y / CELL, z / CELL),
            Self::Detailed(data) => data.ids[offset(x, y, z)],
        }
    }

    #[must_use]
    pub fn convert_be_network_for_protocol(&self, legacy: bool) -> BeNetworkSerialization<u8> {
        match self {
            Self::Quarts(palette) => palette.convert_be_network_for_protocol(legacy),
            Self::Detailed(data) => data.bedrock(legacy),
        }
    }

    /// A quart edit overwrites all 64 blocks, including any previous fine edits.
    pub fn set(&mut self, x: usize, y: usize, z: usize, id: u8) -> bool {
        if let Self::Quarts(palette) = self {
            return palette.set(x, y, z, id) != id;
        }
        let min = [x, y, z].map(|n| n * CELL);
        self.fill(min, min.map(|n| n + CELL - 1), id, None) != 0
    }

    fn expand(palette: &BiomePalette) -> Box<BlockBiomes> {
        Box::new(BlockBiomes {
            quarts: palette.clone(),
            ids: std::array::from_fn(|i| {
                palette.get((i & 15) / CELL, (i >> 8) / CELL, (i >> 4 & 15) / CELL)
            }),
        })
    }

    // Project each 4³ cell at its low corner, just like the Bedrock importer.
    // Collapse back to quarts when the last nonuniform cell disappears.
    fn compact(&mut self) {
        let Self::Detailed(data) = self else { return };
        let mut split = false;
        for y in 0..BiomePalette::SIZE {
            for z in 0..BiomePalette::SIZE {
                for x in 0..BiomePalette::SIZE {
                    let start = offset(x * CELL, y * CELL, z * CELL);
                    let id = data.ids[start];
                    data.quarts.set(x, y, z, id);
                    if !split {
                        split = (0..CELL).any(|dy| {
                            (0..CELL).any(|dz| {
                                let row = start + offset(0, dy, dz);
                                data.ids[row..row + CELL].iter().any(|&entry| entry != id)
                            })
                        });
                    }
                }
            }
        }
        if !split {
            *self = Self::Quarts(std::mem::take(&mut data.quarts));
        }
    }

    fn fill(
        &mut self,
        min: [usize; 3],
        max: [usize; 3],
        target: u8,
        filter: Option<&[u8]>,
    ) -> usize {
        let matches = |id| id != target && filter.is_none_or(|ids| ids.contains(&id));
        let mut changed = 0;
        if let Self::Quarts(palette) = self {
            if min.iter().all(|&n| n % CELL == 0) && max.iter().all(|&n| n % CELL == CELL - 1) {
                for y in min[1] / CELL..=max[1] / CELL {
                    for z in min[2] / CELL..=max[2] / CELL {
                        for x in min[0] / CELL..=max[0] / CELL {
                            if matches(palette.get(x, y, z)) {
                                palette.set(x, y, z, target);
                                changed += CELL * CELL * CELL;
                            }
                        }
                    }
                }
                return changed;
            }
            *self = Self::Detailed(Self::expand(palette));
        }
        if let Self::Detailed(data) = self {
            for y in min[1]..=max[1] {
                for z in min[2]..=max[2] {
                    for id in &mut data.ids[offset(min[0], y, z)..=offset(max[0], y, z)] {
                        if matches(*id) {
                            *id = target;
                            changed += 1;
                        }
                    }
                }
            }
        }
        self.compact();
        changed
    }
}

impl ChunkData {
    /// Inclusive block coordinates relative to the bottom corner of this chunk.
    /// Publish the exact cells and the quart view as one terrain revision.
    pub fn fill_biome_blocks(
        &self,
        min: [usize; 3],
        max: [usize; 3],
        target: u8,
        filter: Option<&[u8]>,
    ) -> usize {
        if max[0] >= SIDE
            || max[2] >= SIDE
            || max[1] / SIDE >= self.section.count
            || min.iter().zip(max).any(|(&a, b)| a > b)
            || Biome::from_id(target).is_none()
        {
            return 0;
        }
        let sections = &self.section.biome_sections;
        let mut guard = sections
            .palettes
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut changed = 0;
        for index in min[1] / SIDE..=max[1] / SIDE {
            let bottom = index * SIDE;
            changed += guard[index].fill(
                [min[0], min[1].saturating_sub(bottom), min[2]],
                [max[0], (max[1] - bottom).min(SIDE - 1), max[2]],
                target,
                filter,
            );
        }
        if changed > 0 {
            sections.mark_changed();
            self.dirty.store(true, Ordering::Release);
        }
        changed
    }
}

// Store only split sections. Both native chunk encodings and the relighting
// handoff already carry this compound. Plugin namespaces are compounds, while
// this record is a list. No wire IDs or registration order survive a restart.
const BLOCK_BIOMES_TAG: &str = "sculith:block_biomes/v1";

impl ChunkSections {
    pub(super) fn save_block_biomes(&self, sections: &[BiomeSection], output: &mut NbtCompound) {
        let mut entries = Vec::new();
        for (i, section) in sections.iter().enumerate() {
            let BiomeSection::Detailed(data) = section else {
                continue;
            };
            let (ids, indices) = data.remap(|id| id);
            let palette = ids
                .into_iter()
                .map(|id| {
                    let name = Biome::from_id(id).map_or("plains", |b| b.registry_id);
                    let path = name.strip_prefix("minecraft:").unwrap_or(name);
                    NbtTag::String(format!("minecraft:{path}").into())
                })
                .collect();
            let cells = data
                .ids
                .iter()
                .map(|&id| indices[usize::from(id)] as i8)
                .collect();
            let mut record = NbtCompound::new();
            record.put_int("Y", self.min_y.div_euclid(SIDE as i32) + i as i32);
            record.put_list("palette", palette);
            record.put("cells", NbtTag::ByteArray(cells));
            entries.push(NbtTag::Compound(record));
        }
        if let Some(NbtTag::Compound(first)) = entries.first_mut() {
            // A plugin may already own this namespace on an older world.
            if let Some(namespace) = output.child_tags.remove(BLOCK_BIOMES_TAG) {
                first.put("namespace", namespace);
            }
            output.put_list(BLOCK_BIOMES_TAG, entries);
        }
    }

    pub(crate) fn restore_block_biomes(
        &self,
        input: &mut NbtCompound,
    ) -> Result<(), ChunkParsingError> {
        let Some(tag) = input.get(BLOCK_BIOMES_TAG) else {
            return Ok(());
        };
        let invalid = |reason: &str| {
            ChunkParsingError::ErrorDeserializingChunk(format!(
                "Invalid saved biome edits: {reason}"
            ))
        };
        let NbtTag::List(entries) = tag else {
            // A plain namespace predates the engine's list of block edits.
            return Ok(());
        };
        if entries.len() > self.count {
            return Err(invalid("too many sections"));
        }
        let mut decoded = Vec::with_capacity(entries.len());
        for entry in entries {
            let record = entry
                .extract_compound()
                .ok_or_else(|| invalid("expected section"))?;
            let index = record
                .get_int("Y")
                .and_then(|y| y.checked_sub(self.min_y.div_euclid(SIDE as i32)))
                .and_then(|delta| usize::try_from(delta).ok())
                .filter(|&i| i < self.count)
                .ok_or_else(|| invalid("section outside dimension"))?;
            if decoded.iter().any(|(i, _)| *i == index) {
                return Err(invalid("duplicate section"));
            }
            let names = record
                .get_list("palette")
                .filter(|v| (1..=256).contains(&v.len()))
                .ok_or_else(|| invalid("palette size"))?;
            let mut ids = Vec::with_capacity(names.len());
            for name in names {
                let biome = name
                    .extract_string()
                    .and_then(|key| key.strip_prefix("minecraft:"))
                    .and_then(Biome::from_name)
                    .ok_or_else(|| invalid("unknown biome"))?;
                ids.push(biome.id);
            }
            let cells = record
                .get_byte_array("cells")
                .filter(|v| v.len() == VOLUME)
                .ok_or_else(|| invalid("cell count"))?;
            let mut data = Box::new(BlockBiomes {
                quarts: BiomePalette::default(),
                ids: [0; VOLUME],
            });
            for (id, &cell) in data.ids.iter_mut().zip(cells) {
                *id = *ids
                    .get(usize::from(cell as u8))
                    .ok_or_else(|| invalid("palette index"))?;
            }
            let mut section = BiomeSection::Detailed(data);
            section.compact();
            decoded.push((index, section));
        }
        let mut sections = self
            .biome_sections
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for (i, section) in decoded {
            sections[i] = section;
        }
        drop(sections);
        if let Some(NbtTag::List(mut entries)) = input.child_tags.remove(BLOCK_BIOMES_TAG)
            && let Some(NbtTag::Compound(first)) = entries.first_mut()
            && let Some(namespace) = first.child_tags.remove("namespace")
        {
            input.put(BLOCK_BIOMES_TAG, namespace);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sculith_util::math::vector2::Vector2;

    const GRASS: u8 = Biome::PLAINS.id;
    const ICE: u8 = Biome::ICE_CAVES.id;
    const SWAMP: u8 = Biome::SWAMP.id;

    fn flat() -> ChunkData {
        let chunk = ChunkData::empty(-1, 2);
        chunk.fill_biome_blocks([0, 0, 0], [15, 31, 15], GRASS, None);
        chunk.dirty.store(false, Ordering::Relaxed);
        chunk
    }

    #[test]
    fn only_changed_blocks_publish_a_revision() -> Result<(), &'static str> {
        let chunk = flat();
        let initial = chunk.section.terrain_revision();
        let spot = [5, 15, 7];
        assert_eq!(chunk.fill_biome_blocks(spot, spot, SWAMP, Some(&[ICE])), 0);
        assert_eq!(chunk.fill_biome_blocks(spot, spot, GRASS, None), 0);
        assert_eq!(
            chunk.fill_biome_blocks(spot, [5, usize::MAX, 7], SWAMP, None),
            0
        );
        assert_eq!(chunk.section.terrain_revision(), initial);
        assert!(!chunk.dirty.load(Ordering::Acquire));
        assert_eq!(chunk.fill_biome_blocks(spot, spot, SWAMP, None), 1);
        assert!(chunk.dirty.load(Ordering::Acquire));
        assert_eq!(chunk.section.terrain_revision(), (initial.0, initial.1 + 1));
        assert_eq!(chunk.section.get_noise_biome(0, 1, 3, 1), Some(GRASS));
        assert_eq!(
            chunk.fill_biome_blocks([4, 12, 4], [7, 15, 7], ICE, Some(&[SWAMP])),
            1
        );
        assert_eq!(
            chunk.fill_biome_blocks([4, 12, 4], [7, 15, 7], ICE, None),
            63
        );
        assert_eq!(chunk.section.get_noise_biome(0, 1, 3, 1), Some(ICE));
        let guard = chunk
            .section
            .biome_sections
            .read()
            .map_err(|_| "biome lock")?;
        assert!(matches!(guard[0], BiomeSection::Quarts(_)));
        drop(guard);
        assert_eq!(chunk.fill_biome_blocks(spot, spot, SWAMP, None), 1);
        assert_eq!(chunk.set_biomes(&[(1, 3, 1)], ICE, None), (1, true));
        assert_eq!(
            chunk.section.get_rough_biome_absolute_y(5, -49, 7),
            Some(ICE)
        );
        Ok(())
    }

    #[test]
    fn block_biomes_and_plugin_data_survive_both_chunk_encodings() -> Result<(), ChunkParsingError>
    {
        let chunk = flat();
        chunk.set_custom_data(BLOCK_BIOMES_TAG, "owner", NbtTag::Int(12));
        chunk.set_custom_data("demo", "value", NbtTag::Int(28));
        assert_eq!(
            chunk.fill_biome_blocks([5, 15, 7], [6, 17, 11], ICE, None),
            30
        );
        for bytes in [chunk.internal_to_bytes(), chunk.internal_to_pump_bytes()] {
            let saved = ChunkData::internal_from_bytes(&bytes, Vector2::new(-1, 2))?;
            assert!(!saved.dirty.load(Ordering::Acquire));
            assert_eq!(
                saved.get_custom_data(BLOCK_BIOMES_TAG, "owner"),
                Some(NbtTag::Int(12))
            );
            assert_eq!(
                saved.get_custom_data("demo", "value"),
                Some(NbtTag::Int(28))
            );
            for y in 14..=18 {
                for z in 6..=12 {
                    for x in 4..=7 {
                        let inside =
                            (5..=6).contains(&x) && (15..=17).contains(&y) && (7..=11).contains(&z);
                        let id =
                            saved
                                .section
                                .get_rough_biome_absolute_y(x, saved.section.min_y + y, z);
                        assert_eq!(id, Some(if inside { ICE } else { GRASS }), "{x} {y} {z}");
                    }
                }
            }
        }
        Ok(())
    }

    #[test]
    fn a_bad_section_cannot_publish_a_partial_biome_restore() -> Result<(), &'static str> {
        let chunk = flat();
        let mut snapshot = NbtCompound::new();
        assert_eq!(
            chunk.fill_biome_blocks([0, 15, 0], [0, 16, 0], SWAMP, None),
            2
        );
        let guard = chunk
            .section
            .biome_sections
            .read()
            .map_err(|_| "biome lock")?;
        chunk.section.save_block_biomes(&guard, &mut snapshot);
        drop(guard);
        let Some(NbtTag::List(entries)) = snapshot.child_tags.get_mut(BLOCK_BIOMES_TAG) else {
            return Err("no sections saved");
        };
        let Some(NbtTag::Compound(second)) = entries.get_mut(1) else {
            return Err("missing second section");
        };
        second.put(
            "cells",
            NbtTag::ByteArray(vec![5; VOLUME].into_boxed_slice()),
        );
        let destination = flat();
        assert!(
            destination
                .section
                .restore_block_biomes(&mut snapshot)
                .is_err()
        );
        assert_eq!(
            destination.section.get_rough_biome_absolute_y(0, -49, 0),
            Some(GRASS)
        );
        assert!(snapshot.has(BLOCK_BIOMES_TAG));
        Ok(())
    }

    #[test]
    fn bedrock_traverses_y_first_and_coalesces_legacy_ice() -> Result<(), &'static str> {
        let mut section = BiomeSection::from(BiomePalette::Homogeneous(Biome::FROZEN_OCEAN.id));
        assert_eq!(section.fill([5, 6, 9], [5, 6, 9], ICE, None), 1);
        let current = section.convert_be_network_for_protocol(false);
        assert_eq!(current.bits_per_entry, 1);
        let NetworkPalette::Indirect(entries) = current.palette else {
            return Err("expected two biomes");
        };
        assert_eq!(entries.len(), 2);
        for (word, packed) in current.packed_data.iter().enumerate() {
            for bit in 0..32 {
                let inside = word * 32 + bit == 5 * 256 + 9 * 16 + 6;
                let expected = if inside {
                    Biome::ICE_CAVES
                } else {
                    Biome::FROZEN_OCEAN
                };
                assert_eq!(
                    entries[((packed >> bit) & 1) as usize],
                    expected.be_network_id
                );
            }
        }
        let old = section.convert_be_network_for_protocol(true);
        assert!(
            matches!(old.palette, NetworkPalette::Single(id) if id == Biome::FROZEN_OCEAN.be_network_id)
        );
        assert!(old.packed_data.is_empty());
        assert_eq!(section.block(5, 6, 9), ICE);
        Ok(())
    }
}
