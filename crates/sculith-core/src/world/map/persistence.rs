//! Shared map IDs live in the primary root. Each gzip member contains a version,
//! an ID watermark and length-prefixed metadata followed by fixed 128² rasters.
//! Validate the complete member (including the CRC) before publishing any IDs.
use super::{MAX_MAPS, MapData, MapDecoration, MapManager};
use flate2::{Compression, bufread::GzDecoder, write::GzEncoder};
use rustc_hash::FxHashSet;
use sculith_data::{dimension::Dimension, map_decoration::MapDecorationType};
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File},
    io::{self, BufRead, BufReader, BufWriter, Read, Write},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicUsize, Ordering},
    },
    time::SystemTime,
};
use tempfile::NamedTempFile;

const FILE: &str = ".sculith-maps.dat";
const MAGIC: &[u8; 6] = b"SCMAP\x01";
const MAX_METADATA: usize = 32 * 1024 * 1024;
const MAX_FILE: u64 = 168 * 1024 * 1024;

fn invalid(reason: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason)
}

#[derive(Default)]
pub(super) struct MapStorage {
    stamp: Mutex<Option<FileStamp>>,
    durable_revision: AtomicUsize,
    // IDs can be reserved in one order and paid out in another. A high-water
    // mark alone cannot prove that a particular inventory reference is safe.
    durable_ids: Mutex<Arc<FxHashSet<i32>>>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct FileStamp {
    size: u64,
    modified: SystemTime,
}

fn stamp(path: &Path) -> io::Result<Option<FileStamp>> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_file() && meta.len() <= MAX_FILE => Ok(Some(FileStamp {
            size: meta.len(),
            modified: meta.modified()?,
        })),
        Ok(_) => Err(invalid("invalid map file type or size")),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err),
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Header {
    id: i32,
    world: String,
    dimension: String,
    center: [i32; 2],
    scale: i8,
    locked: bool,
    fully_updated: bool,
    decorations: Vec<MapDecoration>,
}

fn valid_icons(icons: &[MapDecoration]) -> bool {
    icons.len() <= 256
        && icons.iter().all(|icon| {
            MapDecorationType::from_id(icon.icon_type as u32).is_some()
                && (0..16).contains(&icon.direction)
                && icon.display_name.as_ref().is_none_or(|s| s.len() <= 256)
        })
}

impl Header {
    fn validate(&self) -> io::Result<&'static Dimension> {
        if !(0..i32::MAX).contains(&self.id)
            || !(0..=4).contains(&self.scale)
            || self.center.iter().any(|v| v.unsigned_abs() > 30_002_048)
            || self.world.len() > 4096
            || self.world.contains('\0')
            || !valid_icons(&self.decorations)
        {
            return Err(invalid("invalid map ID, scale, center, world or marker"));
        }
        Dimension::from_name(&self.dimension).ok_or_else(|| invalid("unknown map dimension"))
    }

    fn capture(id: i32, map: &MapData) -> io::Result<Self> {
        // Check plugin-owned data before cloning any variable-length fields.
        let key = map
            .world_key
            .to_str()
            .ok_or_else(|| invalid("invalid map world key"))?;
        if key.len() > 4096 || !valid_icons(&map.decorations) {
            return Err(invalid("invalid map world or markers"));
        }
        let header = Self {
            id,
            world: if map.world_key.is_absolute() {
                key.to_owned()
            } else {
                key.replace(std::path::MAIN_SEPARATOR, "/")
            },
            dimension: map.dimension.minecraft_name.to_owned(),
            center: [map.center_x, map.center_z],
            scale: map.scale,
            locked: map.locked,
            fully_updated: map.fully_updated,
            decorations: map.decorations.clone(),
        };
        header.validate()?;
        Ok(header)
    }

    fn restore(self) -> io::Result<MapData> {
        let dim = self.validate()?;
        let mut map = MapData::new(dim.clone(), self.center[0], self.center[1], self.scale);
        // This key is only compared to an already loaded world. Never open it.
        map.world_key = PathBuf::from(self.world);
        map.locked = self.locked;
        map.fully_updated = self.fully_updated;
        map.decorations = self.decorations;
        Ok(map)
    }
}

fn bytes<const N: usize>(input: &mut impl Read) -> io::Result<[u8; N]> {
    let mut buffer = [0; N];
    input.read_exact(&mut buffer)?;
    Ok(buffer)
}

fn charge(budget: &mut usize, length: usize) -> io::Result<()> {
    *budget = budget
        .checked_sub(length)
        .ok_or_else(|| invalid("map metadata limit exceeded"))?;
    Ok(())
}

impl MapManager {
    pub(crate) fn read(root: &Path) -> io::Result<(Self, i32)> {
        let path = root.join(FILE);
        Self::read_file(&path).map_err(|e| {
            io::Error::new(e.kind(), format!("Failed to read {}: {e}", path.display()))
        })
    }

    fn read_file(path: &Path) -> io::Result<(Self, i32)> {
        let Some(saved) = stamp(path)? else {
            return Ok((Self::new(), 0));
        };
        let mut file = BufReader::new(File::open(path)?.take(MAX_FILE + 1));
        // We always write a fixed gzip header with no optional filename or comment.
        if !file.fill_buf()?.starts_with(&[0x1f, 0x8b, 8, 0]) {
            return Err(invalid("invalid map gzip header"));
        }
        let mut input = GzDecoder::new(file);
        if &bytes::<6>(&mut input)? != MAGIC {
            return Err(invalid("unsupported map format"));
        }
        let mut next = i32::from_le_bytes(bytes(&mut input)?);
        let count = usize::from(u16::from_le_bytes(bytes(&mut input)?));
        if next < 0 || count > MAX_MAPS {
            return Err(invalid("invalid map count or next ID"));
        }
        let maps = Self::new();
        let mut ids = FxHashSet::default();
        let mut metadata = MAX_METADATA;
        for _ in 0..count {
            let length = usize::from(u16::from_le_bytes(bytes(&mut input)?));
            charge(&mut metadata, length)?;
            let mut data = vec![0; length];
            input.read_exact(&mut data)?;
            let header: Header = serde_json::from_slice(&data)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
            let id = header.id;
            let mut map = header.restore()?;
            input.read_exact(map.colors.as_mut_slice())?;
            if maps.maps.insert(id, Arc::new(Mutex::new(map))).is_some() {
                return Err(invalid("duplicate map ID"));
            }
            ids.insert(id);
            next = next.max(id + 1);
        }
        if input.read(&mut [0])? != 0 || !input.into_inner().fill_buf()?.is_empty() {
            return Err(invalid("unexpected trailing map data"));
        }
        *maps
            .saved
            .stamp
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(saved);
        *maps
            .saved
            .durable_ids
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Arc::new(ids);
        Ok((maps, next))
    }

    pub(crate) fn pending_snapshot(&self, root: &Path, next: i32) -> Option<MapSnapshot> {
        let durable = self.saved.durable_revision.load(Ordering::Acquire);
        (self.catalog_revision.load(Ordering::Acquire) > durable).then(|| self.snapshot(root, next))
    }

    pub(crate) fn snapshot(&self, root: &Path, next: i32) -> MapSnapshot {
        // All insertions hold this lock. Pair the revision with a complete set of
        // handles even if a higher ID was paid out before a lower reservation.
        let _catalog = self.reserved.lock().unwrap_or_else(PoisonError::into_inner);
        MapSnapshot {
            revision: self.catalog_revision.load(Ordering::Acquire),
            path: root.join(FILE),
            saved: self.saved.clone(),
            next,
            // Clone only handles under the shard locks. Read each map separately
            // on the blocking writer, with no storage I/O under a map lock.
            entries: self.maps.filter_map(|&id, map| Some((id, map.clone()))),
        }
    }
}

pub struct MapSnapshot {
    path: PathBuf,
    saved: Arc<MapStorage>,
    revision: usize,
    next: i32,
    entries: Vec<(i32, Arc<Mutex<MapData>>)>,
}

impl MapSnapshot {
    pub(crate) fn write(self, wait: bool) -> io::Result<()> {
        self.persist(wait, false)
    }

    pub(crate) fn durable_ids(&self) -> Arc<FxHashSet<i32>> {
        self.saved
            .durable_ids
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub(crate) fn write_pending(self) -> io::Result<()> {
        self.persist(true, true)
    }

    fn persist(self, wait: bool, only_new: bool) -> io::Result<()> {
        // Player/transfer writers and world metadata have different fences. Serialize
        // the rename here, outside both capture paths. A delayed backup must never
        // replace a newer catalog with one lacking already-committed map IDs.
        let mut file = if wait {
            self.saved
                .stamp
                .lock()
                .map_err(|_| invalid("poisoned map writer"))?
        } else {
            self.saved
                .stamp
                .try_lock()
                .map_err(|_| io::Error::from(io::ErrorKind::WouldBlock))?
        };
        let durable = self.saved.durable_revision.load(Ordering::Acquire);
        if self.revision < durable || (only_new && self.revision == durable) {
            return Ok(());
        }
        let expected = *file;
        if stamp(&self.path)? != expected {
            return Err(invalid("map file changed since it was opened"));
        }
        if self.entries.is_empty() && expected.is_none() {
            return Ok(());
        }
        let root = self
            .path
            .parent()
            .ok_or_else(|| invalid("missing map storage root"))?;
        let mut temp = NamedTempFile::new_in(root)?;
        self.encode(temp.as_file_mut(), wait)?;
        temp.as_file().sync_all()?;
        if temp.as_file().metadata()?.len() > MAX_FILE || stamp(&self.path)? != expected {
            return Err(invalid(
                "map snapshot is too large or storage changed during save",
            ));
        }
        drop(temp.persist(&self.path).map_err(|err| err.error)?);
        *file = stamp(&self.path)?;
        #[cfg(unix)]
        File::open(root)?.sync_all()?;
        if self.revision > durable {
            let ids = Arc::new(self.entries.iter().map(|(id, _)| *id).collect());
            *self
                .saved
                .durable_ids
                .lock()
                .unwrap_or_else(PoisonError::into_inner) = ids;
            self.saved
                .durable_revision
                .store(self.revision, Ordering::Release);
        }
        Ok(())
    }

    fn encode(&self, writer: &mut File, wait: bool) -> io::Result<()> {
        if self.entries.len() > MAX_MAPS {
            return Err(invalid("too many maps"));
        }
        let mut output = GzEncoder::new(BufWriter::new(writer), Compression::fast());
        output.write_all(MAGIC)?;
        output.write_all(&self.next.to_le_bytes())?;
        output.write_all(&(self.entries.len() as u16).to_le_bytes())?;
        let mut metadata = MAX_METADATA;
        for (id, map) in &self.entries {
            let (header, colors) = {
                // A synchronous plugin save can be called from a map callback.
                // It must fail without waiting for a lock held by that caller.
                let data = if wait {
                    map.lock().map_err(|_| invalid("poisoned map lock"))?
                } else {
                    map.try_lock()
                        .map_err(|_| io::Error::from(io::ErrorKind::WouldBlock))?
                };
                (Header::capture(*id, &data)?, data.colors.clone())
            };
            let data = serde_json::to_vec(&header).map_err(io::Error::other)?;
            let length =
                u16::try_from(data.len()).map_err(|_| invalid("oversized map metadata"))?;
            charge(&mut metadata, data.len())?;
            output.write_all(&length.to_le_bytes())?;
            output.write_all(&data)?;
            output.write_all(colors.as_slice())?;
        }
        output.finish()?.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(path: &Path, count: u16, records: &[(i32, i8)]) -> io::Result<()> {
        let mut encoder = GzEncoder::new(File::create(path)?, Compression::fast());
        encoder.write_all(MAGIC)?;
        encoder.write_all(&0i32.to_le_bytes())?;
        encoder.write_all(&count.to_le_bytes())?;
        for &(id, scale) in records {
            let map = MapData::new(Dimension::OVERWORLD, 0, 0, 0);
            let mut header = Header::capture(0, &map)?;
            header.id = id;
            header.scale = scale;
            let data = serde_json::to_vec(&header).map_err(io::Error::other)?;
            encoder.write_all(&(data.len() as u16).to_le_bytes())?;
            encoder.write_all(&data)?;
            encoder.write_all(map.colors.as_slice())?;
        }
        encoder.finish()?;
        Ok(())
    }

    #[test]
    fn restart_rejects_invalid_scale_duplicate_ids_and_bad_boundaries() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join(FILE);
        for invalid in [[(-1, 0)], [(i32::MAX, 0)], [(0, -1)], [(0, 5)]] {
            fixture(&path, 1, &invalid)?;
            assert!(MapManager::read(dir.path()).is_err());
        }
        fixture(&path, 2, &[(8, 0), (8, 1)])?;
        assert!(MapManager::read(dir.path()).is_err());
        fixture(&path, MAX_MAPS as u16 + 1, &[])?;
        assert!(MapManager::read(dir.path()).is_err());
        fixture(&path, 1, &[(47, 4)])?;
        let (_, next) = MapManager::read(dir.path())?;
        assert_eq!(next, 48);
        let mut data = fs::read(&path)?;
        let crc = data.len() - 8;
        data[crc] ^= 1;
        fs::write(&path, &data)?;
        assert!(MapManager::read(dir.path()).is_err());
        data[crc] ^= 1;
        data.push(0);
        fs::write(&path, data)?;
        assert!(MapManager::read(dir.path()).is_err());
        Ok(())
    }
}
