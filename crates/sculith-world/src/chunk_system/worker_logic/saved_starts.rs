use super::{
    Chunk, ChunkData, ChunkPos, FileIO, Level, RecvChunk, SavedStarts, SavedStructures,
    StagedChunkEnum, process_loaded_chunk, read_saved_starts,
};
use sculith_config::world::LevelConfig;
use sculith_data::{dimension::Dimension, entity::MobCategory};
use sculith_nbt::{compound::NbtCompound, tag::NbtTag};
use sculith_util::math::position::BlockPos;
use std::sync::{Arc, atomic::Ordering::Relaxed};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
const FORTRESS: &str = "minecraft:fortress";
const INSIDE: BlockPos = BlockPos::new(-1518, 55, 27);

fn origin() -> ChunkPos {
    ChunkPos::new(-96, 1)
}

fn pack(pos: ChunkPos) -> i64 {
    i64::from(pos.x as u32) | (i64::from(pos.y) << 32)
}

fn start_tag() -> NbtCompound {
    start_with_id(Some(FORTRESS))
}

fn start_with_id(id: Option<&str>) -> NbtCompound {
    let mut piece = NbtCompound::new();
    piece.put("BB", NbtTag::IntArray(vec![-1534, 50, 23, -1516, 60, 30]));
    let mut start = NbtCompound::new();
    if let Some(id) = id {
        start.put_string("id", id.to_owned());
    }
    start.put_int("ChunkX", origin().x);
    start.put_int("ChunkZ", origin().y);
    start.put_list("Children", vec![NbtTag::Compound(piece)]);
    let mut starts = NbtCompound::new();
    starts.put_compound(FORTRESS, start);
    // Starts which do not affect the spawn picker still have to round-trip.
    starts.put_string("other:custom", "keep".to_owned());
    let mut data = NbtCompound::new();
    data.put_compound("starts", starts);
    data
}

fn references() -> NbtCompound {
    let here = INSIDE.chunk_position();
    let mut refs = NbtCompound::new();
    let remote = ChunkPos::new(i32::MAX, i32::MIN);
    refs.put(
        FORTRESS,
        NbtTag::LongArray(vec![
            pack(origin()),
            pack(origin()),
            pack(remote),
            pack(here),
        ]),
    );
    let mut data = NbtCompound::new();
    data.put_compound("References", refs);
    data.put_compound("starts", NbtCompound::new());
    data
}

fn column(pos: ChunkPos, data: NbtCompound) -> Result<ChunkData> {
    let mut chunk = ChunkData::empty(pos.x, pos.y);
    chunk.light_populated.store(true, Relaxed);
    let original = SavedStructures::from_tag(data);
    chunk.section.saved_structures = Some(original.clone());
    chunk.set_custom_data("test", "value", NbtTag::Int(5));

    let java = ChunkData::internal_from_bytes(&chunk.internal_to_bytes(), pos)?;
    let saved = java.internal_to_pump_bytes();
    assert!(ChunkData::internal_from_pump_bytes(&saved[..saved.len() - 1], pos).is_err());
    let decoded = ChunkData::internal_from_pump_bytes(&saved, pos)?;
    let reopened = ChunkData::internal_from_bytes(&decoded.internal_to_bytes(), pos)?;
    let tag = reopened
        .section
        .saved_structures
        .as_ref()
        .ok_or("lost Java structures")?;
    assert_eq!(tag.tag, original.tag);
    assert_eq!(
        reopened.get_custom_data("test", "value"),
        Some(NbtTag::Int(5))
    );
    Ok(reopened)
}

fn fortress(chunk: &ChunkData, at: BlockPos) -> bool {
    let spawns = chunk
        .structure_spawners_at(at, MobCategory::MONSTER.id)
        .unwrap_or_default();
    ["minecraft:blaze", "minecraft:wither_skeleton"]
        .iter()
        .all(|name| spawns.iter().any(|s| s.r#type == *name))
}

#[test]
fn saved_fortress_uses_the_start_key_when_java_omits_the_id() -> Result<()> {
    let pos = origin();
    for (id, present) in [
        (None, true),
        (Some(FORTRESS), true),
        (Some("INVALID"), false),
        (Some("minecraft:monument"), false),
    ] {
        let chunk = column(pos, start_with_id(id))?;
        let saved = chunk
            .section
            .saved_structures
            .as_ref()
            .ok_or("missing starts")?;
        saved.resolve(pos, &SavedStarts::default());
        assert_eq!(fortress(&chunk, BlockPos::new(-1530, 55, 25)), present);
    }
    Ok(())
}

#[tokio::test]
async fn saved_fortress_pieces_override_the_current_seed_across_chunk_edges() -> Result<()> {
    let folder = tempfile::tempdir()?;
    let level = Level::from_root_folder(
        &LevelConfig::default(),
        folder.path().to_path_buf(),
        1,
        Dimension::THE_NETHER,
    );
    let pos = INSIDE.chunk_position();
    let source = Arc::new(column(origin(), start_tag())?);
    source.dirty.store(true, Relaxed);
    level
        .chunk_saver
        .save_chunks(&level.level_folder, vec![(origin(), source)])
        .await?;
    level.chunk_saver.flush_all().await?;

    let target = column(pos, references())?;
    let mut cache = SavedStarts::default();
    read_saved_starts(&target, &level, &mut cache).await;
    assert_eq!(cache.len(), 2);
    assert_eq!(cache[&pos].neighbours(pos), [origin()]);
    let loaded = process_loaded_chunk(Arc::new(target), &level, &cache);
    let RecvChunk::IO(Chunk::Level(chunk)) = loaded.result else {
        return Err("expected a complete column".into());
    };
    assert!(fortress(&chunk, INSIDE));
    assert!(!fortress(&chunk, INSIDE.add(3, 0, 0)));
    assert!(!fortress(&chunk, INSIDE.add(0, 6, 0)));
    level.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn saved_empty_structures_do_not_recreate_seed_zero_fortress_spawns() -> Result<()> {
    let folder = tempfile::tempdir()?;
    let level = Level::from_root_folder(
        &LevelConfig::default(),
        folder.path().to_path_buf(),
        0,
        Dimension::THE_NETHER,
    );
    for data in [NbtCompound::new(), references()] {
        let target = column(INSIDE.chunk_position(), data)?;
        let loaded = process_loaded_chunk(Arc::new(target), &level, &SavedStarts::default());
        let RecvChunk::IO(Chunk::Level(chunk)) = loaded.result else {
            return Err("expected a complete column".into());
        };
        assert!(!fortress(&chunk, INSIDE));
    }
    level.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn saved_start_survives_relighting_and_another_java_save() -> Result<()> {
    let folder = tempfile::tempdir()?;
    let level = Level::from_root_folder(
        &LevelConfig::default(),
        folder.path().to_path_buf(),
        1,
        Dimension::OVERWORLD,
    );
    let target = column(origin(), start_tag())?;
    target.light_populated.store(false, Relaxed);
    let loaded = process_loaded_chunk(Arc::new(target), &level, &SavedStarts::default());
    let RecvChunk::IO(mut state) = loaded.result else {
        return Err("expected stored terrain".into());
    };
    let Chunk::Proto(proto) = &mut state else {
        return Err("expected relighting".into());
    };
    proto.stage = StagedChunkEnum::Full;
    state.upgrade_to_level_chunk(level.world_gen.load().dimension(), &level.lighting_config);
    let Chunk::Level(chunk) = state else {
        return Err("expected a relit column".into());
    };
    assert!(fortress(&chunk, BlockPos::new(-1530, 55, 25)));
    let saved = ChunkData::internal_from_bytes(&chunk.internal_to_bytes(), origin())?;
    assert_eq!(
        saved.section.saved_structures.as_ref().map(|s| &s.tag),
        Some(&start_tag())
    );
    level.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn partial_terrain_uses_newly_generated_pieces_after_promotion_and_reload() -> Result<()> {
    let folder = tempfile::tempdir()?;
    let config = LevelConfig {
        generate_structures: Some(true),
        ..LevelConfig::default()
    };
    let level = Level::from_root_folder(
        &config,
        folder.path().to_path_buf(),
        0,
        Dimension::THE_NETHER,
    );
    let pos = INSIDE.chunk_position();
    let mut target = column(pos, NbtCompound::new())?;
    target.status = sculith_data::chunk::ChunkStatus::Terrain;
    let loaded = process_loaded_chunk(Arc::new(target), &level, &SavedStarts::default());
    let RecvChunk::IO(mut state) = loaded.result else {
        return Err("expected unfinished terrain".into());
    };
    let Chunk::Proto(proto) = &mut state else {
        return Err("expected a proto chunk".into());
    };
    assert!(proto.saved_structures.is_none());
    assert!(!proto.structure_references.is_empty());
    proto.stage = StagedChunkEnum::Full;
    state.upgrade_to_level_chunk(level.world_gen.load().dimension(), &level.lighting_config);
    let Chunk::Level(chunk) = state else {
        return Err("expected a completed column".into());
    };
    assert!(fortress(&chunk, INSIDE));
    let saved = ChunkData::internal_from_pump_bytes(&chunk.internal_to_pump_bytes(), pos)?;
    assert!(saved.section.saved_structures.is_none());
    let loaded = process_loaded_chunk(Arc::new(saved), &level, &SavedStarts::default());
    let RecvChunk::IO(Chunk::Level(reloaded)) = loaded.result else {
        return Err("expected saved terrain".into());
    };
    assert!(fortress(&reloaded, INSIDE));
    level.shutdown().await;
    Ok(())
}

#[test]
fn malformed_optional_structure_tag_preserves_the_built_column() -> Result<()> {
    let pos = INSIDE.chunk_position();
    let chunk = ChunkData::empty(pos.x, pos.y);
    let stone = sculith_data::Block::STONE.default_state.id;
    chunk.set_block_absolute_y(3, 64, 7, stone);
    let bytes = chunk.internal_to_bytes();
    let mut cursor = std::io::Cursor::new(bytes.as_ref());
    let mut reader = sculith_nbt::deserializer::NbtReadHelperJava::new(&mut cursor);
    let mut nbt = sculith_nbt::Nbt::read(&mut reader)?;
    nbt.root_tag.put_int("structures", 1);
    let restored = ChunkData::internal_from_bytes(&nbt.write(), pos)?;
    let saved = ChunkData::internal_from_pump_bytes(&restored.internal_to_pump_bytes(), pos)?;
    assert_eq!(saved.section.get_block_absolute_y(3, 64, 7), Some(stone));
    let empty = saved
        .section
        .saved_structures
        .as_ref()
        .ok_or("missing structures")?;
    assert!(empty.tag.is_empty());
    Ok(())
}
