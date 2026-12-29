//! Resolve Java explorer-map references without requesting terrain or publishing a chunk.
use super::{AnvilRegion, LevelFileIO, RegionEntry, RegionFile, region_chunk_index, region_of};
use crate::{
    chunk::{
        ChunkData, ChunkReadingError, SavedStructures,
        format::{region_or_journal_exists, stored_chunk_status},
    },
    chunk_system::ChunkPos,
    level::Level,
};
use futures::FutureExt;
use sculith_data::{chunk::ChunkStatus, structures::StructureKeys};
use sculith_nbt::{
    COMPOUND_ID, END_ID, INT_ID, NbtCompound, STRING_ID,
    deserializer::{NbtReadHelper, NbtReadHelperJava},
    tag::NbtTag,
};
use sculith_util::shard_map::TryResult;
use std::{
    fs::File,
    io::{self, Cursor, ErrorKind, Read},
    sync::Arc,
};

// Match Pump's per-column limit, including for external .mcc records.
const MAX_BYTES: usize = 64 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SavedStart {
    // Sculith terrain can omit structures entirely. Keep the generator's answer.
    Unknown,
    Missing,
    Unclaimed,
    Referenced,
}

impl SavedStart {
    fn from_structures(
        structures: &NbtCompound,
        pos: ChunkPos,
        key: StructureKeys,
        status: ChunkStatus,
    ) -> Self {
        let Some(starts) = structures.get_compound("starts") else {
            return Self::Unknown;
        };
        let name = key.to_name();
        let Some(start) = starts
            .get_compound(&format!("minecraft:{name}"))
            .or_else(|| starts.get_compound(name))
            .filter(|start| SavedStructures::matches_start(start, pos, key))
        else {
            // Earlier stages rebuild pieces when resumed. Only completed
            // features own the saved bounds, just as in ProtoChunk.
            return match status {
                ChunkStatus::Features
                | ChunkStatus::InitializeLight
                | ChunkStatus::Light
                | ChunkStatus::Spawn
                | ChunkStatus::Full => Self::Missing,
                _ => Self::Unknown,
            };
        };
        if start.get_int("references").is_some_and(|n| n > 0) {
            Self::Referenced
        } else {
            Self::Unclaimed
        }
    }

    fn from_chunk(chunk: &ChunkData, pos: ChunkPos, key: StructureKeys) -> Self {
        chunk
            .section
            .saved_structures
            .as_ref()
            .map_or(Self::Unknown, |saved| {
                Self::from_structures(&saved.tag, pos, key, chunk.status)
            })
    }

    const fn eligible(self, skip_existing: bool) -> bool {
        match self {
            Self::Missing => false,
            Self::Referenced => !skip_existing,
            Self::Unknown | Self::Unclaimed => true,
        }
    }
}

// Only descend through structures.starts.<key>. Skip sections, block entities,
// piece lists and the unrelated neighbour links under uppercase References.
fn fields<'a>(
    reader: &mut impl NbtReadHelper<'a>,
    key: StructureKeys,
    depth: u8,
) -> Result<NbtCompound, sculith_nbt::Error> {
    let mut saved = NbtCompound::new();
    loop {
        let tag = reader.get_u8()?;
        if tag == END_ID {
            return Ok(saved);
        }
        let name = reader.get_string()?;
        let descend = matches!((depth, &*name), (0, "structures") | (1, "starts"))
            || (depth == 2 && StructureKeys::from_name(&name) == Some(key));
        if descend && tag == COMPOUND_ID {
            saved.put_compound(&name, fields(reader, key, depth + 1)?);
        } else if matches!(
            (depth, &*name, tag),
            (0, "xPos" | "zPos", INT_ID)
                | (0, "status" | "Status", STRING_ID)
                | (3, "ChunkX" | "ChunkZ" | "references", INT_ID)
                | (3, "id", STRING_ID)
        ) {
            saved.put(&name, NbtTag::deserialize_data(reader, tag)?);
        } else {
            NbtTag::skip_data(reader, tag)?;
            if depth == 3 && &*name == "id" {
                // An invalid tag type must not look like an omitted Java id.
                saved.put("id", NbtTag::Byte(0));
            }
        }
    }
}

fn from_nbt(bytes: &[u8], pos: ChunkPos, key: StructureKeys) -> io::Result<SavedStart> {
    let data = bytes
        .strip_prefix(&[COMPOUND_ID, 0, 0])
        .or_else(|| bytes.strip_prefix(&[COMPOUND_ID]))
        .ok_or(ErrorKind::InvalidData)?;
    let mut reader = NbtReadHelperJava::new(Cursor::new(data));
    let root =
        fields(&mut reader, key, 0).map_err(|e| io::Error::new(ErrorKind::InvalidData, e))?;
    if root.get_int("xPos") != Some(pos.x) || root.get_int("zPos") != Some(pos.y) {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            "wrong Anvil column coordinates",
        ));
    }
    Ok(root
        .get_compound("structures")
        .map_or(SavedStart::Unknown, |structures| {
            SavedStart::from_structures(structures, pos, key, stored_chunk_status(&root))
        }))
}

fn read_error(error: ChunkReadingError) -> io::Error {
    match error {
        ChunkReadingError::IoError(err) => err,
        other => io::Error::new(ErrorKind::InvalidData, other),
    }
}

impl Level {
    /// Checks the Java start's reference count on the explorer generation worker.
    /// May perform synchronous file I/O. Busy terrain and failed reads are errors,
    /// never evidence that a structure is unclaimed.
    pub fn explorer_structure_referenced(
        &self,
        pos: ChunkPos,
        key: StructureKeys,
    ) -> io::Result<bool> {
        Ok(self.saved_explorer_start(pos, key)? == SavedStart::Referenced)
    }

    /// Reusable maps may point to an already claimed start, but never to a
    /// start explicitly missing from an existing Java column.
    pub fn explorer_structure_available(
        &self,
        pos: ChunkPos,
        key: StructureKeys,
        skip_existing: bool,
    ) -> io::Result<bool> {
        Ok(self.saved_explorer_start(pos, key)?.eligible(skip_existing))
    }

    fn saved_explorer_start(&self, pos: ChunkPos, key: StructureKeys) -> io::Result<SavedStart> {
        match self.loaded_chunks.try_get(&pos) {
            TryResult::Present(chunk) => return Ok(SavedStart::from_chunk(&chunk, pos, key)),
            TryResult::Locked => return Err(ErrorKind::WouldBlock.into()),
            TryResult::Absent => {}
        }
        let LevelFileIO::Anvil(manager) = self.chunk_saver.as_ref() else {
            return Ok(SavedStart::Unknown);
        };
        let access = self
            .checkpoint_terrain_read()
            .now_or_never()
            .flatten()
            .ok_or(ErrorKind::WouldBlock)?;
        let region = region_of(pos);
        let index = region_chunk_index(pos);
        let cached = manager
            .regions
            .try_lock()
            .map_err(|_| ErrorKind::WouldBlock)?
            .get(&region)
            .cloned();
        let entry = if let Some(entry) = cached {
            entry
        } else {
            let path = self
                .level_folder
                .region_folder
                .join(AnvilRegion::file_name(region));
            if !region_or_journal_exists(&path)? {
                return Ok(SavedStart::Unknown);
            }
            // Pin the same entry a concurrent save uses, but never install a
            // read-only file in the writer's OnceCell.
            let mut regions = manager
                .regions
                .try_lock()
                .map_err(|_| ErrorKind::WouldBlock)?;
            Arc::clone(
                regions
                    .entry(region)
                    .or_insert_with(|| Arc::new(RegionEntry::new(manager.now(), path, region))),
            )
        };
        let save = entry
            .save_lock
            .try_lock()
            .map_err(|_| ErrorKind::WouldBlock)?;
        let pending = entry
            .pending
            .try_lock()
            .map_err(|_| ErrorKind::WouldBlock)?
            .get(&index)
            .cloned();
        if let Some(chunk) = pending {
            return Ok(SavedStart::from_chunk(&chunk, pos, key));
        }
        let read = |file: &AnvilRegion| {
            file.read_chunk_with_external(index, |path| {
                let mut data = Vec::new();
                File::open(path)?
                    .take(MAX_BYTES as u64 + 1)
                    .read_to_end(&mut data)?;
                if data.len() > MAX_BYTES {
                    return Err(ErrorKind::InvalidData.into());
                }
                Ok(data)
            })
            .map_err(read_error)
        };
        let raw = if let Some(state) = entry.state() {
            let state = state.try_read().map_err(|_| ErrorKind::WouldBlock)?;
            read(&state.file)?
        } else {
            read(&AnvilRegion::open_read_only(&entry.path, region).map_err(read_error)?)?
        };
        drop(save);
        drop(access);
        let Some(raw) = raw else {
            return Ok(SavedStart::Unknown);
        };
        from_nbt(&raw.decode_limited(MAX_BYTES)?, pos, key)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::data::checkpoint::CheckpointFence;
    use sculith_config::{
        chunk::{AnvilChunkConfig, ChunkConfig},
        world::LevelConfig,
    };
    use sculith_data::dimension::Dimension;
    use sculith_nbt::Nbt;

    type Result = std::result::Result<(), Box<dyn std::error::Error>>;
    const KEY: StructureKeys = StructureKeys::TrialChambers;

    // The 26.4.1 start at (-22, -20) has no id tag. References with an
    // uppercase R describe neighbouring pieces, not map use.
    fn structures(pos: ChunkPos, count: i32, id: Option<&str>) -> NbtCompound {
        let mut start = NbtCompound::new();
        if let Some(id) = id {
            start.put_string("id", id.to_owned());
        }
        start.put_int("ChunkX", pos.x);
        start.put_int("ChunkZ", pos.y);
        start.put_int("references", count);
        let mut starts = NbtCompound::new();
        starts.put_compound("minecraft:trial_chambers", start);
        let mut neighbours = NbtCompound::new();
        neighbours.put("minecraft:trial_chambers", NbtTag::LongArray(vec![1]));
        let mut data = NbtCompound::new();
        data.put_compound("References", neighbours);
        data.put_compound("starts", starts);
        data
    }

    fn column(pos: ChunkPos, count: i32) -> Nbt {
        let mut root = NbtCompound::new();
        root.put_int("xPos", pos.x);
        root.put_int("zPos", pos.y);
        root.put_string("status", "minecraft:full".to_owned());
        root.put_compound("structures", structures(pos, count, None));
        root.put("sections", NbtTag::ByteArray(vec![0; 1024].into()));
        Nbt::from(root)
    }

    #[test]
    fn reads_only_the_requested_start_and_checks_the_column() -> Result {
        let pos = ChunkPos::new(-22, -20);
        let bytes = column(pos, 1).write_unnamed();
        assert_eq!(from_nbt(&bytes, pos, KEY)?, SavedStart::Referenced);
        assert_eq!(
            from_nbt(&bytes, pos, StructureKeys::BuriedTreasure)?,
            SavedStart::Missing
        );
        assert_eq!(
            from_nbt(&column(pos, 0).write(), pos, KEY)?,
            SavedStart::Unclaimed
        );
        assert!(from_nbt(&bytes, ChunkPos::new(0, 0), KEY).is_err());
        assert!(from_nbt(&bytes[..bytes.len() - 1], pos, KEY).is_err());
        assert_eq!(
            SavedStart::from_structures(
                &structures(pos, 1, Some("trial_chambers")),
                pos,
                KEY,
                ChunkStatus::Full
            ),
            SavedStart::Referenced
        );
        Ok(())
    }

    #[test]
    fn absent_metadata_and_explicitly_missing_starts_have_distinct_meanings() -> Result {
        let pos = ChunkPos::new(-22, -20);
        let mut root = column(pos, 0).root_tag;
        root.child_tags.remove("structures");
        let read = |root: &NbtCompound| from_nbt(&Nbt::from(root.clone()).write(), pos, KEY);
        assert_eq!(read(&root)?, SavedStart::Unknown);
        let mut empty = NbtCompound::new();
        empty.put_compound("starts", NbtCompound::new());
        for data in [
            empty,
            structures(pos, 1, Some("INVALID")),
            structures(ChunkPos::new(0, 0), 0, None),
        ] {
            root.put_compound("structures", data);
            assert_eq!(read(&root)?, SavedStart::Missing);
        }
        root.child_tags.remove("status");
        root.put_string("Status", "minecraft:full".to_owned());
        assert_eq!(read(&root)?, SavedStart::Missing);
        for partial in ["minecraft:empty", "minecraft:noise"] {
            root.put_string("status", partial.to_owned());
            assert_eq!(read(&root)?, SavedStart::Unknown);
        }
        for skip in [false, true] {
            assert!(SavedStart::Unknown.eligible(skip));
            assert!(SavedStart::Unclaimed.eligible(skip));
            assert!(!SavedStart::Missing.eligible(skip));
            assert_eq!(SavedStart::Referenced.eligible(skip), !skip);
        }
        Ok(())
    }

    #[tokio::test]
    async fn reads_cold_staged_pending_and_loaded_references_without_loading_terrain() -> Result {
        let dir = tempfile::tempdir()?;
        let fence = Arc::new(CheckpointFence::default());
        let config = LevelConfig {
            chunk: ChunkConfig::Anvil(AnvilChunkConfig::default()),
            generate_structures: Some(false),
            ..LevelConfig::default()
        };
        let level = Level::with_checkpoint_fence(
            &config,
            dir.path().to_owned(),
            0,
            Dimension::OVERWORLD,
            fence.clone(),
        );
        let LevelFileIO::Anvil(manager) = level.chunk_saver.as_ref() else {
            return Err("expected Anvil".into());
        };
        let pos = ChunkPos::new(-22, -20);
        let region = region_of(pos);
        let index = region_chunk_index(pos);
        let path = level
            .level_folder
            .region_folder
            .join(AnvilRegion::file_name(region));
        let probe = || level.explorer_structure_referenced(pos, KEY);
        assert!(!probe()?);
        assert!(!path.exists());
        std::fs::create_dir_all(&level.level_folder.region_folder)?;
        let encoded = |n| AnvilRegion::encode_chunk(column(pos, n).write(), &manager.config);
        let mut file = AnvilRegion::open(&path, region)?;
        assert!(encoded(1)?.decode_limited(64).is_err());
        file.stage_chunk(index, encoded(1)?);
        file.flush(true)?;
        drop(file);
        let original = std::fs::read(&path)?;
        assert!(probe()?);
        assert!(level.explorer_structure_available(pos, KEY, false)?);
        assert!(!level.explorer_structure_available(pos, KEY, true)?);
        assert!(!level.explorer_structure_available(pos, StructureKeys::BuriedTreasure, false)?);
        assert!(level.loaded_chunks.is_empty());
        assert_eq!(std::fs::read(&path)?, original);
        let entry = manager.entry(region, path);
        assert!(entry.state().is_none());
        entry.open().await?;
        let writer = entry.save_lock.try_lock()?;
        assert!(probe().is_err_and(|e| e.kind() == ErrorKind::WouldBlock));
        drop(writer);
        let checkpoint = fence.materialize_terrain().await;
        assert!(probe().is_err_and(|e| e.kind() == ErrorKind::WouldBlock));
        drop(checkpoint);
        fence.terrain_materialized();
        entry
            .state()
            .ok_or("missing region")?
            .try_write()
            .map_err(|_| "busy region")?
            .file
            .stage_chunk(index, encoded(0)?);
        assert!(!probe()?);
        let chunk = |count| {
            let mut data = ChunkData::empty(pos.x, pos.y);
            data.section.saved_structures =
                Some(SavedStructures::from_tag(structures(pos, count, None)));
            Arc::new(data)
        };
        entry
            .pending
            .try_lock()
            .map_err(|_| "busy pending writes")?
            .insert(index, chunk(1));
        assert!(probe()?);
        level.loaded_chunks.insert(pos, chunk(0));
        assert!(!probe()?);
        level.loaded_chunks.insert(pos, chunk(1));
        assert!(probe()?);
        // A loaded Sculith column without a Java starts table supersedes older writes.
        level
            .loaded_chunks
            .insert(pos, ChunkData::empty_sync(pos.x, pos.y));
        let writer = entry.save_lock.try_lock()?;
        assert!(level.explorer_structure_available(pos, KEY, true)?);
        drop(writer);
        level.loaded_chunks.remove(&pos);
        entry
            .pending
            .try_lock()
            .map_err(|_| "busy pending writes")?
            .remove(&index);
        level.shutdown().await;
        Ok(())
    }
}
