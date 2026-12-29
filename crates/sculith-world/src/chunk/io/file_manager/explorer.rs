//! Resolve Java explorer-map references without requesting terrain or publishing a chunk.
use super::{AnvilRegion, LevelFileIO, RegionEntry, RegionFile, region_chunk_index, region_of};
use crate::{
    chunk::{ChunkReadingError, format::region_or_journal_exists},
    chunk_system::ChunkPos,
    level::Level,
};
use futures::FutureExt;
use sculith_data::structures::StructureKeys;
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

fn referenced(structures: &NbtCompound, pos: ChunkPos, key: StructureKeys) -> bool {
    let Some(starts) = structures.get_compound("starts") else {
        return false;
    };
    let name = key.to_name();
    let Some(start) = starts
        .get_compound(&format!("minecraft:{name}"))
        .or_else(|| starts.get_compound(name))
    else {
        return false;
    };
    // Paper 26.4.1 omits the redundant id. Older columns may contain an INVALID start.
    start.get_int("ChunkX") == Some(pos.x)
        && start.get_int("ChunkZ") == Some(pos.y)
        && start
            .get_string("id")
            .is_none_or(|id| StructureKeys::from_name(id) == Some(key))
        && start.get_int("references").is_some_and(|n| n > 0)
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
                | (3, "ChunkX" | "ChunkZ" | "references", INT_ID)
                | (3, "id", STRING_ID)
        ) {
            saved.put(&name, NbtTag::deserialize_data(reader, tag)?);
        } else {
            NbtTag::skip_data(reader, tag)?;
        }
    }
}

fn from_nbt(bytes: &[u8], pos: ChunkPos, key: StructureKeys) -> io::Result<bool> {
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
        .is_some_and(|s| referenced(s, pos, key)))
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
        match self.loaded_chunks.try_get(&pos) {
            TryResult::Present(chunk) => {
                if let Some(saved) = &chunk.section.saved_structures {
                    return Ok(referenced(&saved.tag, pos, key));
                }
            }
            TryResult::Locked => return Err(ErrorKind::WouldBlock.into()),
            TryResult::Absent => {}
        }
        let LevelFileIO::Anvil(manager) = self.chunk_saver.as_ref() else {
            return Ok(false);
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
                return Ok(false);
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
            return Ok(chunk
                .section
                .saved_structures
                .as_ref()
                .is_some_and(|s| referenced(&s.tag, pos, key)));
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
        let Some(raw) = raw else { return Ok(false) };
        from_nbt(&raw.decode_limited(MAX_BYTES)?, pos, key)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        chunk::{ChunkData, SavedStructures},
        data::checkpoint::CheckpointFence,
    };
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
        root.put_compound("structures", structures(pos, count, None));
        root.put("sections", NbtTag::ByteArray(vec![0; 1024].into()));
        Nbt::from(root)
    }

    #[test]
    fn reads_only_the_requested_start_and_checks_the_column() -> Result {
        let pos = ChunkPos::new(-22, -20);
        let bytes = column(pos, 1).write_unnamed();
        assert!(from_nbt(&bytes, pos, KEY)?);
        assert!(!from_nbt(&bytes, pos, StructureKeys::BuriedTreasure)?);
        assert!(!from_nbt(&column(pos, 0).write(), pos, KEY)?);
        assert!(from_nbt(&bytes, ChunkPos::new(0, 0), KEY).is_err());
        assert!(from_nbt(&bytes[..bytes.len() - 1], pos, KEY).is_err());
        assert!(!referenced(&structures(pos, 1, Some("INVALID")), pos, KEY));
        assert!(referenced(
            &structures(pos, 1, Some("trial_chambers")),
            pos,
            KEY
        ));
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
