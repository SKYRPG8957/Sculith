use rustc_hash::{FxHashMap, FxHashSet};
use std::io::{self, Cursor, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use tracing::{info, warn};

use flate2::Compression;
use flate2::read::ZlibDecoder;
use flate2::write::ZlibEncoder;
use rand::seq::SliceRandom;
use sculith_data::poi_type::PoiType;
use sculith_data::tag::{PointOfInterestType, Taggable};
use sculith_util::math::position::BlockPos;
use sculith_util::math::vector3::Vector3;
use serde::{Deserialize, Serialize};

mod record;
mod section_pos;

pub use record::{Occupancy, PoiRecord};
pub use section_pos::SectionPos;

/// POI type identifier for nether portals
pub const POI_TYPE_NETHER_PORTAL: &str = "minecraft:nether_portal";

/// MCA format constants
const SECTOR_SIZE: usize = 4096;
const REGION_SIZE: usize = 32;
const CHUNK_COUNT: usize = REGION_SIZE * REGION_SIZE;
const HEADER_SIZE: usize = SECTOR_SIZE * 2; // Location table + timestamp table

/// Compression type for MCA format
const COMPRESSION_ZLIB: u8 = 2;

const DATA_VERSION: i32 = crate::chunk::format::anvil::WORLD_DATA_VERSION;
const MAX_POI_BYTES: u64 = 16 * 1024 * 1024;

/// A single Point of Interest entry (serializable)
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PoiEntry {
    pub x: i32,
    pub y: i32,
    pub z: i32,
    #[serde(rename = "type")]
    pub poi_type: String,
    pub free_tickets: i32,
}

impl PoiEntry {
    #[must_use]
    pub fn new_portal(pos: BlockPos) -> Self {
        Self {
            x: pos.0.x,
            y: pos.0.y,
            z: pos.0.z,
            poi_type: POI_TYPE_NETHER_PORTAL.to_string(),
            free_tickets: 0,
        }
    }

    fn from_record(record: &sculith_nbt::compound::NbtCompound) -> Option<Self> {
        let [x, y, z] = if record.get("pos").is_some() {
            record.get_int_array("pos")?.try_into().ok()?
        } else {
            // Older Sculith saves used three separate integer fields.
            [
                record.get_int("x")?,
                record.get_int("y")?,
                record.get_int("z")?,
            ]
        };
        Some(Self {
            x,
            y,
            z,
            poi_type: record.get_string("type")?.to_string(),
            free_tickets: record.get_int("free_tickets").unwrap_or(0),
        })
    }

    #[must_use]
    pub const fn pos(&self) -> BlockPos {
        BlockPos(Vector3::new(self.x, self.y, self.z))
    }
}

/// POI section data (serializable) - vanilla format
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct PoiSectionData {
    #[serde(default)]
    pub valid: i8,
    #[serde(default)]
    pub records: Vec<PoiEntry>,
}

/// POI chunk data (serializable) - vanilla format
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct PoiChunkData {
    pub data_version: i32,
    /// Sections keyed by Y section coordinate (e.g., "-1", "0", "1", "4")
    pub sections: FxHashMap<String, PoiSectionData>,
}

/// The header is small and a single slot is at most 255 sectors. Keep
/// unedited Java chunks byte-for-byte, including fields Sculith does not use.
struct PoiFile {
    file: std::fs::File,
    header: [u8; HEADER_SIZE],
}

impl PoiFile {
    fn open(path: &Path) -> io::Result<Option<Self>> {
        let mut file = match std::fs::File::open(path) {
            Ok(file) => file,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(err),
        };
        let mut header = [0; HEADER_SIZE];
        file.read_exact(&mut header)?;
        Ok(Some(Self { file, header }))
    }

    fn read_slot(&mut self, index: usize) -> io::Result<Option<Vec<u8>>> {
        let offset = index * 4;
        let sector = u32::from_be_bytes([
            0,
            self.header[offset],
            self.header[offset + 1],
            self.header[offset + 2],
        ]);
        let count = usize::from(self.header[offset + 3]);
        if sector == 0 && count == 0 {
            return Ok(None);
        }
        if sector < 2 || count == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "bad POI location",
            ));
        }
        self.file
            .seek(SeekFrom::Start(u64::from(sector) * SECTOR_SIZE as u64))?;
        let mut chunk = vec![0; count * SECTOR_SIZE];
        self.file.read_exact(&mut chunk)?;
        Ok(Some(chunk))
    }
}

/// POI data for a single region (32x32 chunks) using MCA format
#[derive(Debug, Default)]
pub struct PoiRegion {
    /// Entries indexed by section, then by block position
    sections: FxHashMap<SectionPos, FxHashMap<(i32, i32, i32), PoiEntry>>,
    /// Sections with an entry that passes [`marks_village`]
    village_centers: FxHashSet<SectionPos>,
    /// Track which chunks are dirty
    dirty_chunks: FxHashSet<(i32, i32)>,
    invalid_sections: FxHashSet<SectionPos>,
    versions: FxHashMap<usize, i32>,
    read_only: FxHashSet<usize>,
    dirty: bool,
}

impl PoiRegion {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    const fn pos_key(pos: &BlockPos) -> (i32, i32, i32) {
        (pos.0.x, pos.0.y, pos.0.z)
    }

    /// Get chunk index in MCA file (0-1023)
    const fn chunk_index(chunk_x: i32, chunk_z: i32) -> usize {
        let local_x = chunk_x & 31;
        let local_z = chunk_z & 31;
        ((local_z << 5) | local_x) as usize
    }

    fn mark_dirty(&mut self, chunk_x: i32, chunk_z: i32) {
        self.dirty_chunks.insert((chunk_x, chunk_z));
        self.dirty = true;
    }

    fn section_entries(
        &self,
        section: SectionPos,
    ) -> Option<&FxHashMap<(i32, i32, i32), PoiEntry>> {
        self.sections.get(&section)
    }

    fn entry_at(&self, pos: &BlockPos) -> Option<&PoiEntry> {
        self.section_entries(SectionPos::of(pos))?
            .get(&Self::pos_key(pos))
    }

    fn change_free_tickets(&mut self, pos: &BlockPos, change: i32) -> bool {
        let section = SectionPos::of(pos);
        let Some(entry) = self
            .sections
            .get_mut(&section)
            .and_then(|entries| entries.get_mut(&Self::pos_key(pos)))
        else {
            return false;
        };
        entry.free_tickets += change;
        let marks_village = marks_village(entry);
        self.mark_dirty(pos.0.x >> 4, pos.0.z >> 4);
        self.update_village_center(section, marks_village);
        true
    }

    /// Call after a change to an entry of `section`, with whether it marks a village now.
    fn update_village_center(&mut self, section: SectionPos, marks_village_now: bool) {
        if marks_village_now {
            self.village_centers.insert(section);
        } else if self.village_centers.contains(&section)
            && !self
                .section_entries(section)
                .is_some_and(|entries| entries.values().any(marks_village))
        {
            self.village_centers.remove(&section);
        }
    }

    pub fn add(&mut self, entry: PoiEntry) {
        self.mark_dirty(entry.x >> 4, entry.z >> 4);
        let section = SectionPos::of(&entry.pos());
        let key = (entry.x, entry.y, entry.z);
        let marks_village = marks_village(&entry);
        self.sections.entry(section).or_default().insert(key, entry);
        self.update_village_center(section, marks_village);
    }

    pub fn remove(&mut self, pos: &BlockPos) -> bool {
        let section = SectionPos::of(pos);
        let key = Self::pos_key(pos);
        let removed = self
            .sections
            .get_mut(&section)
            .and_then(|entries| entries.remove(&key))
            .is_some();
        if removed {
            self.mark_dirty(pos.0.x >> 4, pos.0.z >> 4);
            self.update_village_center(section, false);
        }
        removed
    }

    #[must_use]
    pub fn get_all(&self) -> Vec<&PoiEntry> {
        self.sections
            .values()
            .flat_map(|entries| entries.values())
            .collect()
    }

    #[must_use]
    pub const fn is_dirty(&self) -> bool {
        self.dirty
    }

    pub fn mark_clean(&mut self) {
        self.dirty = false;
        self.dirty_chunks.clear();
    }

    /// Group entries by chunk, then create chunk NBT data
    fn get_chunk_data(&self, chunk_x: i32, chunk_z: i32) -> Option<PoiChunkData> {
        let mut sections: FxHashMap<String, PoiSectionData> = FxHashMap::default();

        for (section_pos, entries) in &self.sections {
            if entries.is_empty() || section_pos.x != chunk_x || section_pos.z != chunk_z {
                continue;
            }

            let section_key = section_pos.y.to_string();
            let section = sections
                .entry(section_key)
                .or_insert_with(|| PoiSectionData {
                    valid: i8::from(!self.invalid_sections.contains(section_pos)),
                    records: Vec::new(),
                });
            section.records.extend(entries.values().cloned());
        }

        if sections.is_empty() {
            None
        } else {
            Some(PoiChunkData {
                data_version: self
                    .versions
                    .get(&Self::chunk_index(chunk_x, chunk_z))
                    .copied()
                    .unwrap_or(DATA_VERSION),
                sections,
            })
        }
    }

    /// Compress chunk data to bytes
    fn compress_chunk_data(chunk_data: &PoiChunkData) -> std::io::Result<Vec<u8>> {
        let mut root = sculith_nbt::compound::NbtCompound::new();
        root.put_int("DataVersion", chunk_data.data_version);

        let mut sections_comp = sculith_nbt::compound::NbtCompound::new();
        for (sec_key, sec_data) in &chunk_data.sections {
            let mut sec_comp = sculith_nbt::compound::NbtCompound::new();
            sec_comp.put_byte("Valid", sec_data.valid);
            let mut rec_list = Vec::new();
            for rec in &sec_data.records {
                let mut rec_comp = sculith_nbt::compound::NbtCompound::new();
                rec_comp.put(
                    "pos",
                    sculith_nbt::tag::NbtTag::IntArray(vec![rec.x, rec.y, rec.z]),
                );
                // Keep the legacy fields readable by older Sculith servers.
                rec_comp.put_int("x", rec.x);
                rec_comp.put_int("y", rec.y);
                rec_comp.put_int("z", rec.z);
                rec_comp.put_string("type", rec.poi_type.clone());
                rec_comp.put_int("free_tickets", rec.free_tickets);
                rec_list.push(sculith_nbt::tag::NbtTag::Compound(rec_comp));
            }
            sec_comp.put_list("Records", rec_list);
            sections_comp.put_compound(sec_key, sec_comp);
        }
        root.put_compound("Sections", sections_comp);

        let uncompressed = sculith_nbt::Nbt::from(root).write();
        if uncompressed.len() as u64 > MAX_POI_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "oversized POI chunk",
            ));
        }
        let mut encoder = ZlibEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(&uncompressed)?;
        encoder.finish()
    }

    /// Decompress chunk data from bytes
    fn decompress_chunk_data(compressed: &[u8]) -> io::Result<(PoiChunkData, bool)> {
        let decoder = ZlibDecoder::new(compressed);
        let mut uncompressed = Vec::new();
        decoder
            .take(MAX_POI_BYTES + 1)
            .read_to_end(&mut uncompressed)?;
        if uncompressed.len() as u64 > MAX_POI_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "oversized POI chunk",
            ));
        }

        let mut cursor = Cursor::new(uncompressed);
        let mut reader = sculith_nbt::deserializer::NbtReadHelperJava::new(
            sculith_nbt::deserializer::NbtStreamReader(&mut cursor),
        );
        let nbt = sculith_nbt::Nbt::read(&mut reader)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e.to_string()))?;

        let data_version = nbt.get_int("DataVersion").unwrap_or(DATA_VERSION);
        let mut sections = FxHashMap::default();

        let mut complete = true;
        let Some(sec_tag) = nbt.get_compound("Sections") else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "missing POI sections",
            ));
        };
        for (key, tag) in &sec_tag.child_tags {
            let sculith_nbt::tag::NbtTag::Compound(section) = tag else {
                complete = false;
                continue;
            };
            let Some(list) = section.get_list("Records") else {
                complete = false;
                continue;
            };
            let mut valid = section.get_byte("Valid").unwrap_or(0);
            let mut records = Vec::new();
            for record in list {
                if let sculith_nbt::tag::NbtTag::Compound(data) = record
                    && let Some(entry) = PoiEntry::from_record(data)
                {
                    records.push(entry);
                } else {
                    // Read good neighbors but never replace a partially decoded slot.
                    complete = false;
                    valid = 0;
                }
            }
            sections.insert(key.to_string(), PoiSectionData { valid, records });
        }

        Ok((
            PoiChunkData {
                data_version,
                sections,
            },
            complete,
        ))
    }

    fn write_slot(&self, x: i32, z: i32) -> io::Result<Option<Vec<u8>>> {
        let Some(chunk) = self.get_chunk_data(x, z) else {
            return Ok(None);
        };
        let compressed = Self::compress_chunk_data(&chunk)?;
        let count = (compressed.len() + 5).div_ceil(SECTOR_SIZE);
        if count > usize::from(u8::MAX) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "POI slot too large",
            ));
        }
        let mut bytes = vec![0; count * SECTOR_SIZE];
        bytes[..4].copy_from_slice(&((compressed.len() + 1) as u32).to_be_bytes());
        bytes[4] = COMPRESSION_ZLIB;
        bytes[5..5 + compressed.len()].copy_from_slice(&compressed);
        Ok(Some(bytes))
    }

    pub fn save(&mut self, path: &Path) -> io::Result<()> {
        if !self.dirty {
            return Ok(());
        }
        let mut source = PoiFile::open(path)?;
        if source.is_none() && !self.read_only.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "cannot reconstruct a missing POI region with unreadable slots",
            ));
        }
        let mut changed = FxHashMap::default();
        let mut blocked = None;
        for &(x, z) in &self.dirty_chunks {
            let slot = Self::chunk_index(x, z);
            if self.read_only.contains(&slot) {
                blocked = Some((x, z));
            } else {
                changed.insert(slot, (x, z));
            }
        }
        let blocked_error = |(x, z)| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("cannot overwrite unreadable POI chunk ({x}, {z})"),
            )
        };
        if let Some(pos) = blocked
            && (changed.is_empty() || source.is_none())
        {
            return Err(blocked_error(pos));
        }
        if source.is_none() {
            for pos in self.sections.keys() {
                changed.insert(Self::chunk_index(pos.x, pos.z), (pos.x, pos.z));
            }
        }
        let folder = path.parent().unwrap_or_else(|| Path::new("."));
        std::fs::create_dir_all(folder)?;
        let mut output = tempfile::NamedTempFile::new_in(folder)?;
        output.seek(SeekFrom::Start(HEADER_SIZE as u64))?;
        let mut header = [0; HEADER_SIZE];
        let timestamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs() as u32)
            .to_be_bytes();
        let mut sector = 2u32;

        for index in 0..CHUNK_COUNT {
            let offset = index * 4;
            let time = SECTOR_SIZE + offset;
            let bytes = if let Some(&(x, z)) = changed.get(&index) {
                let Some(bytes) = self.write_slot(x, z)? else {
                    continue;
                };
                header[time..time + 4].copy_from_slice(&timestamp);
                bytes
            } else if let Some(original) = &mut source {
                let Some(bytes) = original.read_slot(index)? else {
                    continue;
                };
                header[time..time + 4].copy_from_slice(&original.header[time..time + 4]);
                bytes
            } else {
                continue;
            };
            let count = (bytes.len() / SECTOR_SIZE) as u32;
            header[offset..offset + 4].copy_from_slice(&((sector << 8) | count).to_be_bytes());
            output.write_all(&bytes)?;
            sector += count;
        }

        let existed = source.is_some();
        drop(source);
        if sector > 2 {
            output.rewind()?;
            output.write_all(&header)?;
            output.as_file().sync_data()?;
            output.persist(path).map_err(|e| e.error)?;
        } else if existed {
            std::fs::remove_file(path)?;
        }
        if let Some(pos) = blocked {
            self.dirty_chunks
                .retain(|&(x, z)| self.read_only.contains(&Self::chunk_index(x, z)));
            return Err(blocked_error(pos));
        }
        self.mark_clean();
        Ok(())
    }

    fn decode_slot(bytes: &[u8]) -> io::Result<(PoiChunkData, bool)> {
        let length = u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as usize;
        if bytes[4] != COMPRESSION_ZLIB || length < 1 || length > bytes.len() - 4 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid or unsupported POI slot",
            ));
        }
        Self::decompress_chunk_data(&bytes[5..4 + length])
    }

    fn file_region(path: &Path) -> Option<(i32, i32)> {
        let stem = path.file_stem()?.to_str()?.strip_prefix("r.")?;
        let (x, z) = stem.split_once('.')?;
        Some((x.parse().ok()?, z.parse().ok()?))
    }

    pub fn load(path: &Path) -> io::Result<Self> {
        let mut region = Self::new();
        // A local slot repeats every 512 blocks. An entry in the wrong region
        // would be discarded when rebuilding that slot from its real chunk.
        let owner = Self::file_region(path);
        let Some(mut source) = PoiFile::open(path)? else {
            return Ok(region);
        };
        for index in 0..CHUNK_COUNT {
            // Each slot has its own absolute offset. Keep searching after an
            // invalid extent, but never publish a replacement file unless the
            // original bytes of every untouched slot can be copied.
            let bytes = match source.read_slot(index) {
                Ok(Some(bytes)) => bytes,
                Ok(None) => continue,
                Err(err) => {
                    warn!("Failed to read POI chunk at index {index}: {err}");
                    region.read_only.insert(index);
                    continue;
                }
            };
            let (chunk, complete) = match Self::decode_slot(&bytes) {
                Ok(chunk) => chunk,
                Err(err) => {
                    warn!("Failed to parse POI chunk at index {index}: {err}");
                    region.read_only.insert(index);
                    continue;
                }
            };
            if !complete {
                region.read_only.insert(index);
            }
            region.versions.insert(index, chunk.data_version);
            for (key, section) in chunk.sections {
                let y = key.parse::<i32>().ok();
                for entry in section.records {
                    let pos = SectionPos::of(&entry.pos());
                    if Some(pos.y) != y
                        || Self::chunk_index(pos.x, pos.z) != index
                        || owner.is_some_and(|coords| coords != (pos.x >> 5, pos.z >> 5))
                    {
                        region.read_only.insert(index);
                        continue;
                    }
                    if section.valid == 0 {
                        region.invalid_sections.insert(pos);
                    }
                    let key = (entry.x, entry.y, entry.z);
                    let marks_village = marks_village(&entry);
                    region.sections.entry(pos).or_default().insert(key, entry);
                    region.update_village_center(pos, marks_village);
                }
            }
        }
        Ok(region)
    }
}

fn poi_type_string(poi_type: PoiType) -> String {
    format!("minecraft:{}", poi_type.name())
}

fn typed_record(entry: &PoiEntry) -> Option<PoiRecord> {
    Some(PoiRecord {
        pos: entry.pos(),
        poi_type: PoiType::from_name(&entry.poi_type)?,
        free_tickets: entry.free_tickets,
    })
}

/// An occupied village POI makes its section a village center.
fn marks_village(entry: &PoiEntry) -> bool {
    typed_record(entry).is_some_and(|record| {
        record
            .poi_type
            .has_tag(&PointOfInterestType::MINECRAFT_VILLAGE)
            && record.is_occupied()
    })
}

fn distance_sq(center: BlockPos, pos: BlockPos) -> i64 {
    let dx = i64::from(pos.0.x) - i64::from(center.0.x);
    let dy = i64::from(pos.0.y) - i64::from(center.0.y);
    let dz = i64::from(pos.0.z) - i64::from(center.0.z);
    dx * dx + dy * dy + dz * dz
}

fn sort_records(records: &mut [PoiRecord], center: BlockPos) {
    records.sort_unstable_by_key(|record| {
        (
            distance_sq(center, record.pos),
            record.pos.0.x,
            record.pos.0.y,
            record.pos.0.z,
        )
    });
}

/// Region-based POI storage using MCA format
pub struct PoiStorage {
    /// Path to the poi folder
    folder: PathBuf,
    /// Loaded regions, keyed by (`region_x`, `region_z`)
    regions: FxHashMap<(i32, i32), PoiRegion>,
}

impl PoiStorage {
    #[must_use]
    pub fn new(poi_folder: PathBuf) -> Self {
        Self {
            folder: poi_folder,
            regions: FxHashMap::default(),
        }
    }

    const fn region_coords(pos: &BlockPos) -> (i32, i32) {
        let chunk_x = pos.0.x >> 4;
        let chunk_z = pos.0.z >> 4;
        (chunk_x >> 5, chunk_z >> 5)
    }

    fn get_or_load_region(&mut self, rx: i32, rz: i32) -> &mut PoiRegion {
        let folder = &self.folder;
        self.regions.entry((rx, rz)).or_insert_with(|| {
            let path = folder.join(format!("r.{rx}.{rz}.mca"));
            PoiRegion::load(&path).unwrap_or_else(|e| {
                if path.exists() {
                    warn!("Failed to load POI region {}: {}", path.display(), e);
                }
                let mut blocked = PoiRegion::new();
                blocked.read_only.extend(0..CHUNK_COUNT);
                blocked
            })
        })
    }

    fn records_in_square(
        &mut self,
        predicate: &dyn Fn(PoiType) -> bool,
        center: BlockPos,
        radius: i32,
        occupancy: Occupancy,
    ) -> Vec<PoiRecord> {
        let min_x = center.0.x - radius;
        let max_x = center.0.x + radius;
        let min_z = center.0.z - radius;
        let max_z = center.0.z + radius;
        let min_section_x = min_x >> 4;
        let max_section_x = max_x >> 4;
        let min_section_z = min_z >> 4;
        let max_section_z = max_z >> 4;

        let mut records = Vec::new();
        for rx in (min_section_x >> 5)..=(max_section_x >> 5) {
            for rz in (min_section_z >> 5)..=(max_section_z >> 5) {
                let region = self.get_or_load_region(rx, rz);
                for (section, entries) in &region.sections {
                    if section.x < min_section_x
                        || section.x > max_section_x
                        || section.z < min_section_z
                        || section.z > max_section_z
                    {
                        continue;
                    }
                    for entry in entries.values() {
                        if entry.x < min_x || entry.x > max_x || entry.z < min_z || entry.z > max_z
                        {
                            continue;
                        }
                        let Some(record) = typed_record(entry) else {
                            continue;
                        };
                        if predicate(record.poi_type) && occupancy.test(&record) {
                            records.push(record);
                        }
                    }
                }
            }
        }
        records
    }

    pub fn add(&mut self, pos: BlockPos, poi_type: &str) {
        self.add_with_free_tickets(pos, poi_type, 0);
    }

    pub fn add_with_free_tickets(&mut self, pos: BlockPos, poi_type: &str, free_tickets: i32) {
        let (rx, rz) = Self::region_coords(&pos);
        let region = self.get_or_load_region(rx, rz);
        region.add(PoiEntry {
            x: pos.0.x,
            y: pos.0.y,
            z: pos.0.z,
            poi_type: poi_type.to_string(),
            free_tickets,
        });
    }

    pub fn add_portal(&mut self, pos: BlockPos) {
        self.add(pos, POI_TYPE_NETHER_PORTAL);
    }

    pub fn remove(&mut self, pos: &BlockPos) -> bool {
        let (rx, rz) = Self::region_coords(pos);
        let region = self.get_or_load_region(rx, rz);
        region.remove(pos)
    }

    pub fn add_poi(&mut self, pos: BlockPos, poi_type: PoiType) -> bool {
        let (rx, rz) = Self::region_coords(&pos);
        let region = self.get_or_load_region(rx, rz);
        if region
            .entry_at(&pos)
            .is_some_and(|entry| PoiType::from_name(&entry.poi_type) == Some(poi_type))
        {
            return false;
        }
        region.add(PoiEntry {
            x: pos.0.x,
            y: pos.0.y,
            z: pos.0.z,
            poi_type: poi_type_string(poi_type),
            free_tickets: poi_type.max_tickets(),
        });
        true
    }

    pub fn get_type(&mut self, pos: &BlockPos) -> Option<PoiType> {
        let (rx, rz) = Self::region_coords(pos);
        let region = self.get_or_load_region(rx, rz);
        let entry = region.entry_at(pos)?;
        PoiType::from_name(&entry.poi_type)
    }

    pub fn exists(&mut self, pos: &BlockPos, predicate: &dyn Fn(PoiType) -> bool) -> bool {
        self.get_type(pos).is_some_and(predicate)
    }

    pub fn get_records_in_square(
        &mut self,
        predicate: &dyn Fn(PoiType) -> bool,
        center: BlockPos,
        radius: i32,
        occupancy: Occupancy,
    ) -> Vec<PoiRecord> {
        let mut records = self.records_in_square(predicate, center, radius, occupancy);
        sort_records(&mut records, center);
        records
    }

    pub fn get_records_in_range(
        &mut self,
        predicate: &dyn Fn(PoiType) -> bool,
        center: BlockPos,
        radius: i32,
        occupancy: Occupancy,
    ) -> Vec<PoiRecord> {
        let radius_sqr = i64::from(radius) * i64::from(radius);
        let mut records = self.records_in_square(predicate, center, radius, occupancy);
        records.retain(|record| distance_sq(center, record.pos) <= radius_sqr);
        sort_records(&mut records, center);
        records
    }

    pub fn find_closest(
        &mut self,
        predicate: &dyn Fn(PoiType) -> bool,
        filter: &dyn Fn(BlockPos) -> bool,
        center: BlockPos,
        radius: i32,
        occupancy: Occupancy,
    ) -> Option<BlockPos> {
        self.get_records_in_range(predicate, center, radius, occupancy)
            .into_iter()
            .find(|record| filter(record.pos))
            .map(|record| record.pos)
    }

    pub fn find_closest_with_type(
        &mut self,
        predicate: &dyn Fn(PoiType) -> bool,
        center: BlockPos,
        radius: i32,
        occupancy: Occupancy,
    ) -> Option<(PoiType, BlockPos)> {
        self.get_records_in_range(predicate, center, radius, occupancy)
            .into_iter()
            .next()
            .map(|record| (record.poi_type, record.pos))
    }

    pub fn find_all_closest_first_with_type(
        &mut self,
        predicate: &dyn Fn(PoiType) -> bool,
        filter: &dyn Fn(BlockPos) -> bool,
        center: BlockPos,
        radius: i32,
        occupancy: Occupancy,
    ) -> Vec<(PoiType, BlockPos)> {
        self.get_records_in_range(predicate, center, radius, occupancy)
            .into_iter()
            .filter(|record| filter(record.pos))
            .map(|record| (record.poi_type, record.pos))
            .collect()
    }

    pub fn take(
        &mut self,
        predicate: &dyn Fn(PoiType) -> bool,
        filter: &dyn Fn(PoiType, BlockPos) -> bool,
        center: BlockPos,
        radius: i32,
    ) -> Option<BlockPos> {
        let record = self
            .get_records_in_range(predicate, center, radius, Occupancy::HasSpace)
            .into_iter()
            .find(|record| filter(record.poi_type, record.pos))?;
        self.acquire_ticket(&record.pos).then_some(record.pos)
    }

    pub fn get_random<R: rand::Rng + ?Sized>(
        &mut self,
        predicate: &dyn Fn(PoiType) -> bool,
        filter: &dyn Fn(BlockPos) -> bool,
        occupancy: Occupancy,
        center: BlockPos,
        radius: i32,
        rng: &mut R,
    ) -> Option<BlockPos> {
        let mut records = self.get_records_in_range(predicate, center, radius, occupancy);
        records.shuffle(rng);
        records
            .into_iter()
            .find(|record| filter(record.pos))
            .map(|record| record.pos)
    }

    pub fn release(&mut self, pos: &BlockPos) -> bool {
        let (rx, rz) = Self::region_coords(pos);
        let region = self.get_or_load_region(rx, rz);
        let Some(entry) = region.entry_at(pos) else {
            return false;
        };
        let Some(poi_type) = PoiType::from_name(&entry.poi_type) else {
            return false;
        };
        entry.free_tickets < poi_type.max_tickets() && region.change_free_tickets(pos, 1)
    }

    pub fn acquire_ticket(&mut self, pos: &BlockPos) -> bool {
        let (rx, rz) = Self::region_coords(pos);
        let region = self.get_or_load_region(rx, rz);
        let Some(entry) = region.entry_at(pos) else {
            return false;
        };
        PoiType::from_name(&entry.poi_type).is_some()
            && entry.free_tickets > 0
            && region.change_free_tickets(pos, -1)
    }

    pub const MAX_VILLAGE_DISTANCE: i32 = 6;

    /// Distance to the nearest village center, at most one more than the maximum.
    pub fn sections_to_village(&mut self, section: SectionPos) -> i32 {
        const REACH: i32 = PoiStorage::MAX_VILLAGE_DISTANCE;
        let mut nearest = REACH + 1;
        for rx in (section.x - REACH) >> 5..=(section.x + REACH) >> 5 {
            for rz in (section.z - REACH) >> 5..=(section.z + REACH) >> 5 {
                for center in &self.get_or_load_region(rx, rz).village_centers {
                    nearest = nearest.min(section.manhattan_distance(*center));
                }
            }
        }
        nearest
    }

    pub fn refresh_section(&mut self, section: SectionPos, found: &[(BlockPos, PoiType)]) {
        let region = self.get_or_load_region(section.x >> 5, section.z >> 5);

        if region.invalid_sections.remove(&section) {
            region.mark_dirty(section.x, section.z);
        }
        let found_positions: FxHashMap<(i32, i32, i32), PoiType> = found
            .iter()
            .map(|(pos, poi_type)| ((pos.0.x, pos.0.y, pos.0.z), *poi_type))
            .collect();

        let stale: Vec<(i32, i32, i32)> = region
            .section_entries(section)
            .map(|entries| {
                entries
                    .iter()
                    .filter_map(|(key, entry)| {
                        if PoiType::from_name(&entry.poi_type).is_none()
                            || found_positions.contains_key(key)
                        {
                            None
                        } else {
                            Some(*key)
                        }
                    })
                    .collect()
            })
            .unwrap_or_default();

        for key in stale {
            region.remove(&BlockPos(Vector3::new(key.0, key.1, key.2)));
        }

        for (pos, poi_type) in found {
            let unchanged = region
                .entry_at(pos)
                .is_some_and(|entry| PoiType::from_name(&entry.poi_type) == Some(*poi_type));
            if unchanged {
                continue;
            }
            region.add(PoiEntry {
                x: pos.0.x,
                y: pos.0.y,
                z: pos.0.z,
                poi_type: poi_type_string(*poi_type),
                free_tickets: poi_type.max_tickets(),
            });
        }
    }

    /// Get all POI positions within a square radius (for portal search)
    #[expect(clippy::similar_names)]
    pub fn get_in_square(
        &mut self,
        center: BlockPos,
        radius: i32,
        poi_type: Option<&str>,
    ) -> Vec<BlockPos> {
        let min_x = center.0.x - radius;
        let max_x = center.0.x + radius;
        let min_z = center.0.z - radius;
        let max_z = center.0.z + radius;

        // Calculate which regions we need to check
        let min_rx = (min_x >> 4) >> 5;
        let max_rx = (max_x >> 4) >> 5;
        let min_rz = (min_z >> 4) >> 5;
        let max_rz = (max_z >> 4) >> 5;

        let mut results = Vec::new();

        for rx in min_rx..=max_rx {
            for rz in min_rz..=max_rz {
                let region = self.get_or_load_region(rx, rz);
                for entry in region.get_all() {
                    if let Some(filter_type) = poi_type
                        && entry.poi_type != filter_type
                    {
                        continue;
                    }

                    let dx = (entry.x - center.0.x).abs();
                    let dz = (entry.z - center.0.z).abs();
                    if dx <= radius && dz <= radius {
                        results.push(entry.pos());
                    }
                }
            }
        }

        results
    }

    /// Finds the closest POI whose type matches `matches`, considering
    /// entries within `radius` blocks of `center` on the x/z axes (like
    /// vanilla's `PoiManager.findClosestWithType`: a chebyshev square gather
    /// followed by picking the smallest 3D squared distance).
    ///
    /// Returns the entry's position together with its type.
    pub fn find_closest_matching(
        &mut self,
        center: BlockPos,
        radius: i32,
        matches: impl Fn(&str) -> bool,
    ) -> Option<(BlockPos, String)> {
        self.find_closest_where(center, radius, |poi_type, _| matches(poi_type))
    }

    pub fn find_closest_where(
        &mut self,
        center: BlockPos,
        radius: i32,
        matches: impl Fn(&str, BlockPos) -> bool,
    ) -> Option<(BlockPos, String)> {
        let min_rx = ((center.0.x - radius) >> 4) >> 5;
        let max_rx = ((center.0.x + radius) >> 4) >> 5;
        let min_rz = ((center.0.z - radius) >> 4) >> 5;
        let max_rz = ((center.0.z + radius) >> 4) >> 5;

        let mut best: Option<(BlockPos, String, i64)> = None;

        for rx in min_rx..=max_rx {
            for rz in min_rz..=max_rz {
                let region = self.get_or_load_region(rx, rz);
                for entry in region.get_all() {
                    if (entry.x - center.0.x).abs() > radius
                        || (entry.z - center.0.z).abs() > radius
                        || !matches(&entry.poi_type, entry.pos())
                    {
                        continue;
                    }

                    let dx = i64::from(entry.x - center.0.x);
                    let dy = i64::from(entry.y - center.0.y);
                    let dz = i64::from(entry.z - center.0.z);
                    let distance_sq = dx * dx + dy * dy + dz * dz;

                    if best.as_ref().is_none_or(|(_, _, d)| distance_sq < *d) {
                        best = Some((entry.pos(), entry.poi_type.clone(), distance_sq));
                    }
                }
            }
        }

        best.map(|(pos, poi_type, _)| (pos, poi_type))
    }

    pub fn save_all(&mut self) -> std::io::Result<()> {
        std::fs::create_dir_all(&self.folder)?;

        let mut saved = 0;
        let mut failure = None;
        for ((rx, rz), region) in &mut self.regions {
            if region.is_dirty() {
                let path = self.folder.join(format!("r.{rx}.{rz}.mca"));
                match region.save(&path) {
                    Ok(()) => saved += 1,
                    Err(err) => {
                        warn!("Failed to save POI region {}: {err}", path.display());
                        failure.get_or_insert(err);
                    }
                }
            }
        }

        if saved > 0 {
            info!("Saved {saved} POI region(s)");
        }
        failure.map_or(Ok(()), Err)
    }

    /// Get count of loaded regions
    #[must_use]
    pub fn loaded_region_count(&self) -> usize {
        self.regions.len()
    }

    /// Get total POI count across all loaded regions
    #[must_use]
    pub fn total_poi_count(&self) -> usize {
        self.regions.values().map(|r| r.get_all().len()).sum()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn poi_entry() {
        let entry = PoiEntry::new_portal(BlockPos(Vector3::new(100, 64, 200)));
        assert_eq!(entry.x, 100);
        assert_eq!(entry.y, 64);
        assert_eq!(entry.z, 200);
        assert_eq!(entry.poi_type, POI_TYPE_NETHER_PORTAL);
    }

    #[test]
    fn poi_region() {
        let mut region = PoiRegion::new();
        region.add(PoiEntry::new_portal(BlockPos(Vector3::new(100, 64, 200))));
        region.add(PoiEntry::new_portal(BlockPos(Vector3::new(101, 64, 200))));

        assert_eq!(region.get_all().len(), 2);
        assert!(region.is_dirty());

        region.remove(&BlockPos(Vector3::new(100, 64, 200)));
        assert_eq!(region.get_all().len(), 1);
    }

    #[test]
    fn poi_find_closest_matching() {
        let mut storage = PoiStorage::new(std::env::temp_dir().join("sculith_poi_closest_test"));

        storage.add_portal(BlockPos(Vector3::new(100, 64, 100)));
        storage.add_portal(BlockPos(Vector3::new(120, 64, 100)));
        storage.add(BlockPos(Vector3::new(101, 64, 100)), "minecraft:home");

        let center = BlockPos(Vector3::new(105, 64, 100));
        let (pos, poi_type) = storage
            .find_closest_matching(center, 256, |t| t == POI_TYPE_NETHER_PORTAL)
            .unwrap();
        assert_eq!(pos, BlockPos(Vector3::new(100, 64, 100)));
        assert_eq!(poi_type, POI_TYPE_NETHER_PORTAL);

        // The overall closest one ignores the type filter mismatch above.
        let (pos, poi_type) = storage
            .find_closest_matching(center, 256, |_| true)
            .unwrap();
        assert_eq!(pos, BlockPos(Vector3::new(101, 64, 100)));
        assert_eq!(poi_type, "minecraft:home");

        assert!(
            storage
                .find_closest_matching(center, 256, |t| t == "minecraft:lodestone")
                .is_none()
        );
        // Out of horizontal range.
        assert!(
            storage
                .find_closest_matching(BlockPos(Vector3::new(1000, 64, 100)), 16, |_| true)
                .is_none()
        );
    }

    fn java_region(path: &Path, coords: Vec<i32>) -> io::Result<Vec<u8>> {
        use sculith_nbt::{compound::NbtCompound, tag::NbtTag};

        let mut portal = NbtCompound::new();
        portal.put("pos", NbtTag::IntArray(coords));
        portal.put_string("type", POI_TYPE_NETHER_PORTAL.to_owned());
        let mut old = NbtCompound::new();
        old.put_int("x", -514);
        old.put_int("y", 81);
        old.put_int("z", 31);
        old.put_string("type", "minecraft:home".to_owned());
        old.put_int("free_tickets", 1);
        let mut section = NbtCompound::new();
        section.put_list(
            "Records",
            vec![NbtTag::Compound(portal), NbtTag::Compound(old)],
        );
        let mut sections = NbtCompound::new();
        sections.put_compound("5", section);
        let mut root = NbtCompound::new();
        root.put_int("DataVersion", 4977);
        root.put_compound("Sections", sections);
        root.put_string("foreign", "leave this slot untouched".to_owned());
        let mut encoder = ZlibEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(&sculith_nbt::Nbt::from(root).write())?;
        let bytes = encoder.finish()?;
        assert!(bytes.len() + 5 <= SECTOR_SIZE);

        // Region (-2, 0), chunk (-33, 1) is local slot 63.
        let mut image = vec![0; HEADER_SIZE + SECTOR_SIZE];
        image[252..256].copy_from_slice(&[0, 0, 2, 1]);
        image[SECTOR_SIZE + 252..SECTOR_SIZE + 256].copy_from_slice(&42u32.to_be_bytes());
        let slot = &mut image[HEADER_SIZE..];
        slot[..4].copy_from_slice(&((bytes.len() + 1) as u32).to_be_bytes());
        slot[4] = COMPRESSION_ZLIB;
        slot[5..bytes.len() + 5].copy_from_slice(&bytes);
        std::fs::write(path, &image)?;
        Ok(image)
    }

    #[test]
    fn imported_portal_positions_survive_neighbor_saves_and_legacy_edits()
    -> Result<(), Box<dyn std::error::Error>> {
        use sculith_nbt::tag::NbtTag;

        let folder = tempfile::tempdir()?;
        let path = folder.path().join("r.-2.0.mca");
        let image = java_region(&path, vec![-513, 80, 31])?;
        let mut storage = PoiStorage::new(folder.path().to_owned());
        let pos = BlockPos::new(-513, 80, 31);
        let home = BlockPos::new(-514, 81, 31);
        let portals = Some(POI_TYPE_NETHER_PORTAL);
        assert_eq!(storage.get_in_square(pos, 0, portals), [pos]);
        assert_eq!(storage.get_type(&home), Some(PoiType::Home));
        storage.add_portal(BlockPos::new(-540, 80, 31));
        storage.save_all()?;
        let mut saved = PoiFile::open(&path)?.ok_or("missing region")?;
        assert_eq!(saved.read_slot(63)?.as_deref(), Some(&image[HEADER_SIZE..]));
        assert_eq!(saved.header[SECTOR_SIZE + 255], 42);
        drop(saved);

        let mut storage = PoiStorage::new(folder.path().to_owned());
        assert_eq!(storage.get_in_square(pos, 0, portals), [pos]);
        storage.add_portal(pos.up());
        storage.save_all()?;
        let region = PoiRegion::load(&path)?;
        assert_eq!(region.entry_at(&home).ok_or("lost home")?.free_tickets, 1);
        assert!(region.invalid_sections.contains(&SectionPos::of(&pos)));
        let chunk = region.get_chunk_data(-33, 1).ok_or("missing chunk")?;
        assert_eq!(chunk.data_version, 4977);
        let mut saved = PoiFile::open(&path)?.ok_or("missing region")?;
        let slot = saved.read_slot(63)?.ok_or("missing slot")?;
        let mut decoder = ZlibDecoder::new(&slot[5..]);
        let mut bytes = Vec::new();
        decoder.read_to_end(&mut bytes)?;
        let mut cursor = Cursor::new(bytes);
        let mut reader = sculith_nbt::deserializer::NbtReadHelperJava::new(
            sculith_nbt::deserializer::NbtStreamReader(&mut cursor),
        );
        let root = sculith_nbt::Nbt::read(&mut reader)?;
        let records = root
            .get_compound("Sections")
            .and_then(|s| s.get_compound("5"))
            .and_then(|s| s.get_list("Records"))
            .ok_or("missing records")?;
        assert_eq!(records.len(), 3);
        for tag in records {
            let NbtTag::Compound(record) = tag else {
                return Err("not a POI".into());
            };
            let coords = record.get_int_array("pos").ok_or("missing Java position")?;
            let actual = PoiEntry::from_record(record).ok_or("invalid position")?;
            assert_eq!(coords, [actual.x, actual.y, actual.z]);
        }
        Ok(())
    }

    #[test]
    fn malformed_portal_records_never_default_to_the_origin() {
        use sculith_nbt::{compound::NbtCompound, tag::NbtTag};

        let mut record = NbtCompound::new();
        record.put_string("type", POI_TYPE_NETHER_PORTAL.to_owned());
        record.put_int("x", 0);
        record.put_int("y", 0);
        assert!(PoiEntry::from_record(&record).is_none());
        record.put_int("z", 0);
        record.put("pos", NbtTag::IntArray(vec![0, 0]));
        assert!(PoiEntry::from_record(&record).is_none());
        record.put("pos", NbtTag::IntArray(vec![-33, -1, 19]));
        let actual = PoiEntry::from_record(&record).map(|entry| entry.pos());
        assert_eq!(actual, Some(BlockPos::new(-33, -1, 19)));
    }

    #[test]
    fn a_partial_portal_record_does_not_block_other_chunks_or_regions()
    -> Result<(), Box<dyn std::error::Error>> {
        check_protected_slot(vec![-513, 80])
    }

    #[test]
    fn matching_slot_in_another_region_does_not_allow_overwrite()
    -> Result<(), Box<dyn std::error::Error>> {
        check_protected_slot(vec![-1, 80, 31])?;
        check_protected_slot(vec![-513, 80, -481])
    }

    fn check_protected_slot(coords: Vec<i32>) -> Result<(), Box<dyn std::error::Error>> {
        let folder = tempfile::tempdir()?;
        let path = folder.path().join("r.-2.0.mca");
        let image = java_region(&path, coords)?;
        let mut storage = PoiStorage::new(folder.path().to_owned());
        let broken = BlockPos::new(-513, 80, 31);
        let neighbor = BlockPos::new(-540, 80, 31);
        let remote = BlockPos::new(512, 80, 31);
        let home = BlockPos::new(-514, 81, 31);
        assert_eq!(storage.get_type(&home), Some(PoiType::Home));
        for pos in [broken, neighbor, remote] {
            storage.add_portal(pos);
        }
        assert!(storage.save_all().is_err());
        let mut saved = PoiFile::open(&path)?.ok_or("missing region")?;
        assert_eq!(saved.read_slot(63)?.as_deref(), Some(&image[HEADER_SIZE..]));
        let mut reopened = PoiStorage::new(folder.path().to_owned());
        let portals = Some(POI_TYPE_NETHER_PORTAL);
        assert!(reopened.get_in_square(broken, 0, portals).is_empty());
        assert_eq!(reopened.get_type(&home), Some(PoiType::Home));
        for pos in [neighbor, remote] {
            assert_eq!(reopened.get_in_square(pos, 0, portals), [pos]);
        }
        Ok(())
    }

    #[test]
    fn bad_poi_extent_keeps_nearby_portals_visible_and_edits_pending() -> io::Result<()> {
        let folder = tempfile::tempdir()?;
        let path = folder.path().join("r.-2.0.mca");
        let portal = BlockPos::new(-513, 80, 31);
        let neighbor = BlockPos::new(-540, 80, 31);
        let filter = Some(POI_TYPE_NETHER_PORTAL);
        for entry in [[0, 0, 1, 1], [0, 0, 3, 1]] {
            let intact = java_region(&path, vec![-513, 80, 31])?;
            let mut broken = intact.clone();
            broken[..4].copy_from_slice(&entry);
            std::fs::write(&path, &broken)?;
            let mut storage = PoiStorage::new(folder.path().to_owned());
            assert_eq!(storage.get_in_square(portal, 0, filter), [portal]);
            storage.add_portal(neighbor);
            assert!(storage.save_all().is_err());
            assert_eq!(std::fs::read(&path)?, broken);

            std::fs::write(&path, intact)?;
            storage.save_all()?;
            let mut reopened = PoiStorage::new(folder.path().to_owned());
            for pos in [portal, neighbor] {
                assert_eq!(reopened.get_in_square(pos, 0, filter), [pos]);
            }
        }
        Ok(())
    }

    #[test]
    fn unsupported_portal_slots_fail_before_replacing_the_region() -> io::Result<()> {
        let folder = tempfile::tempdir()?;
        let path = folder.path().join("r.-2.0.mca");
        let mut image = java_region(&path, vec![-513, 80, 31])?;
        image[HEADER_SIZE + 4] = 127;
        std::fs::write(&path, &image)?;
        let mut storage = PoiStorage::new(folder.path().to_owned());
        storage.add_portal(BlockPos::new(-513, 80, 31));
        assert!(storage.save_all().is_err());
        assert_eq!(std::fs::read(path)?, image);
        Ok(())
    }

    #[test]
    fn poi_storage_mca() {
        let dir = std::env::temp_dir().join("sculith_poi_mca_test");
        let _ = std::fs::remove_dir_all(&dir);

        let mut storage = PoiStorage::new(dir.join("poi"));

        storage.add_portal(BlockPos(Vector3::new(100, 64, 100)));
        storage.add_portal(BlockPos(Vector3::new(110, 64, 100)));
        storage.add_portal(BlockPos(Vector3::new(1000, 64, 1000))); // Different region

        let results = storage.get_in_square(
            BlockPos(Vector3::new(105, 64, 100)),
            16,
            Some(POI_TYPE_NETHER_PORTAL),
        );
        assert_eq!(results.len(), 2);

        storage.save_all().unwrap();

        // Verify .mca file was created
        let mca_path = dir.join("poi").join("r.0.0.mca");
        assert!(mca_path.exists());

        // Reload and verify
        let mut storage2 = PoiStorage::new(dir.join("poi"));
        let results2 = storage2.get_in_square(
            BlockPos(Vector3::new(105, 64, 100)),
            16,
            Some(POI_TYPE_NETHER_PORTAL),
        );
        assert_eq!(results2.len(), 2);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn poi_ticket_round_trip() {
        let dir = std::env::temp_dir().join("sculith_poi_ticket_test");
        let _ = std::fs::remove_dir_all(&dir);
        let mut storage = PoiStorage::new(dir);

        let meeting = BlockPos(Vector3::new(0, 64, 0));
        let home = BlockPos(Vector3::new(5, 64, 0));
        assert!(storage.add_poi(meeting, PoiType::Meeting));
        assert!(storage.add_poi(home, PoiType::Home));

        let meeting_records = storage.get_records_in_range(
            &|poi_type| poi_type == PoiType::Meeting,
            meeting,
            1,
            Occupancy::Any,
        );
        assert_eq!(meeting_records.len(), 1);
        assert_eq!(
            meeting_records[0].free_tickets,
            PoiType::Meeting.max_tickets()
        );

        let center = BlockPos(Vector3::new(0, 64, 0));
        assert_eq!(
            storage.take(
                &|poi_type| poi_type == PoiType::Home,
                &|_, _| true,
                center,
                16
            ),
            Some(home)
        );
        assert_eq!(
            storage.take(
                &|poi_type| poi_type == PoiType::Home,
                &|_, _| true,
                center,
                16
            ),
            None
        );
        assert!(storage.release(&home));
        assert!(!storage.release(&home));
        assert!(storage.acquire_ticket(&home));
        assert!(!storage.acquire_ticket(&home));
    }

    #[test]
    fn poi_occupancy_filters() {
        let dir = std::env::temp_dir().join("sculith_poi_occupancy_test");
        let _ = std::fs::remove_dir_all(&dir);
        let mut storage = PoiStorage::new(dir);

        let meeting = BlockPos(Vector3::new(0, 64, 0));
        let home = BlockPos(Vector3::new(10, 64, 0));
        assert!(storage.add_poi(meeting, PoiType::Meeting));
        assert!(storage.add_poi(home, PoiType::Home));
        assert_eq!(
            storage.take(&|poi_type| poi_type == PoiType::Home, &|_, _| true, home, 1),
            Some(home)
        );

        let has_space = storage.get_records_in_range(&|_| true, meeting, 32, Occupancy::HasSpace);
        assert_eq!(has_space.len(), 1);
        assert_eq!(has_space[0].pos, meeting);

        let occupied = storage.get_records_in_range(&|_| true, meeting, 32, Occupancy::IsOccupied);
        assert_eq!(occupied.len(), 1);
        assert_eq!(occupied[0].pos, home);

        let any = storage.get_records_in_range(&|_| true, meeting, 32, Occupancy::Any);
        assert_eq!(any.len(), 2);
    }

    #[test]
    fn poi_sections_to_village() {
        let dir = std::env::temp_dir().join("sculith_poi_village_test");
        let _ = std::fs::remove_dir_all(&dir);
        let mut storage = PoiStorage::new(dir);

        let home = BlockPos(Vector3::new(0, 64, 0));
        assert!(storage.add_poi(home, PoiType::Home));
        let origin = SectionPos::of(&home);
        assert_eq!(
            storage.sections_to_village(origin),
            PoiStorage::MAX_VILLAGE_DISTANCE + 1
        );

        assert_eq!(
            storage.take(&|poi_type| poi_type == PoiType::Home, &|_, _| true, home, 1),
            Some(home)
        );
        assert_eq!(storage.sections_to_village(origin), 0);
        assert_eq!(
            storage.sections_to_village(SectionPos::new(origin.x + 3, origin.y, origin.z)),
            3
        );
        assert_eq!(
            storage.sections_to_village(SectionPos::new(origin.x, origin.y, origin.z + 6)),
            6
        );
        assert_eq!(
            storage.sections_to_village(SectionPos::new(origin.x, origin.y + 7, origin.z)),
            PoiStorage::MAX_VILLAGE_DISTANCE + 1
        );
    }

    #[test]
    fn village_distance_follows_every_poi_change() -> io::Result<()> {
        use rand::{RngExt, SeedableRng, rngs::StdRng};

        fn check(storage: &mut PoiStorage, around: SectionPos) {
            let is_village =
                |poi_type: PoiType| poi_type.has_tag(&PointOfInterestType::MINECRAFT_VILLAGE);
            let everywhere = BlockPos(Vector3::new(0, 0, 0));
            let occupied: Vec<SectionPos> = storage
                .get_records_in_square(&is_village, everywhere, 1024, Occupancy::IsOccupied)
                .iter()
                .map(|record| SectionPos::of(&record.pos))
                .collect();
            for dx in -8..=8 {
                for dz in -8..=8 {
                    let section = SectionPos::new(around.x + dx, around.y, around.z + dz);
                    let expected = occupied
                        .iter()
                        .map(|center| center.manhattan_distance(section))
                        .min()
                        .unwrap_or(i32::MAX)
                        .min(PoiStorage::MAX_VILLAGE_DISTANCE + 1);
                    assert_eq!(storage.sections_to_village(section), expected);
                }
            }
        }

        let dir = tempfile::tempdir()?;
        let mut storage = PoiStorage::new(dir.path().to_path_buf());
        let mut random = StdRng::seed_from_u64(3);
        // Four regions meet at the origin.
        let positions: Vec<BlockPos> = (0..48)
            .map(|_| {
                BlockPos(Vector3::new(
                    random.random_range(-60..60),
                    random.random_range(32..64),
                    random.random_range(-60..60),
                ))
            })
            .collect();
        for step in 0..600 {
            let pos = positions[random.random_range(0..positions.len())];
            match random.random_range(0..6) {
                0 => {
                    storage.add_poi(pos, PoiType::Home);
                }
                1 => {
                    storage.add_poi(pos, PoiType::NetherPortal);
                }
                2 | 3 => {
                    storage.acquire_ticket(&pos);
                }
                4 => {
                    storage.release(&pos);
                }
                _ => {
                    storage.remove(&pos);
                }
            }
            if step % 100 == 50 {
                let section = SectionPos::of(&pos);
                storage.refresh_section(section, &[(pos, PoiType::Meeting)]);
                storage.save_all()?;
                storage = PoiStorage::new(dir.path().to_path_buf());
            }
            if step % 5 == 0 {
                check(&mut storage, SectionPos::of(&pos));
            }
        }
        Ok(())
    }

    #[test]
    fn poi_refresh_section() {
        let dir = std::env::temp_dir().join("sculith_poi_refresh_test");
        let _ = std::fs::remove_dir_all(&dir);
        let mut storage = PoiStorage::new(dir);

        let keep = BlockPos(Vector3::new(1, 64, 1));
        let replace = BlockPos(Vector3::new(2, 64, 2));
        let stale = BlockPos(Vector3::new(3, 64, 3));
        let unknown = BlockPos(Vector3::new(4, 64, 4));
        let new = BlockPos(Vector3::new(5, 64, 5));

        assert!(storage.add_poi(keep, PoiType::Home));
        assert!(storage.add_poi(replace, PoiType::Home));
        assert!(storage.add_poi(stale, PoiType::Home));
        storage.add(unknown, "minecraft:unknown_poi");
        assert_eq!(
            storage.take(&|poi_type| poi_type == PoiType::Home, &|_, _| true, keep, 0),
            Some(keep)
        );

        let section = SectionPos::of(&keep);
        storage.refresh_section(
            section,
            &[
                (keep, PoiType::Home),
                (replace, PoiType::Meeting),
                (new, PoiType::Home),
            ],
        );

        assert_eq!(storage.get_type(&keep), Some(PoiType::Home));
        assert!(!storage.acquire_ticket(&keep));
        assert_eq!(storage.get_type(&replace), Some(PoiType::Meeting));
        let replaced = storage.get_records_in_range(
            &|poi_type| poi_type == PoiType::Meeting,
            replace,
            0,
            Occupancy::Any,
        );
        assert_eq!(replaced.len(), 1);
        assert_eq!(replaced[0].free_tickets, PoiType::Meeting.max_tickets());
        assert_eq!(storage.get_type(&stale), None);
        assert_eq!(
            storage.get_in_square(unknown, 0, Some("minecraft:unknown_poi")),
            vec![unknown]
        );
        assert_eq!(storage.get_type(&new), Some(PoiType::Home));
        assert!(storage.acquire_ticket(&new));
        assert_eq!(storage.total_poi_count(), 4);
    }

    #[test]
    fn poi_save_and_reload_typed() {
        let dir = std::env::temp_dir().join("sculith_poi_typed_reload_test");
        let _ = std::fs::remove_dir_all(&dir);

        let home = BlockPos(Vector3::new(0, 64, 0));
        let meeting = BlockPos(Vector3::new(20, 64, 0));
        let mut storage = PoiStorage::new(dir.join("poi"));
        assert!(storage.add_poi(home, PoiType::Home));
        assert!(storage.add_poi(meeting, PoiType::Meeting));
        assert_eq!(
            storage.take(&|poi_type| poi_type == PoiType::Home, &|_, _| true, home, 1),
            Some(home)
        );
        storage.save_all().unwrap();

        let mut reloaded = PoiStorage::new(dir.join("poi"));
        assert_eq!(reloaded.get_type(&home), Some(PoiType::Home));
        let home_records = reloaded.get_records_in_range(
            &|poi_type| poi_type == PoiType::Home,
            home,
            8,
            Occupancy::IsOccupied,
        );
        assert_eq!(home_records.len(), 1);
        assert_eq!(home_records[0].free_tickets, 0);
        let meeting_records = reloaded.get_records_in_range(
            &|poi_type| poi_type == PoiType::Meeting,
            home,
            32,
            Occupancy::Any,
        );
        assert_eq!(meeting_records.len(), 1);
        assert_eq!(
            meeting_records[0].free_tickets,
            PoiType::Meeting.max_tickets()
        );
        assert_eq!(
            reloaded.find_closest_with_type(
                &|poi_type| poi_type == PoiType::Meeting,
                home,
                32,
                Occupancy::Any
            ),
            Some((PoiType::Meeting, meeting))
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
