use super::chunk_state::{Chunk, StagedChunkEnum};
use super::generation_cache::Cache;
use super::{ChunkPos, HashMapType, IOLock};
use crate::ProtoChunk;
use crate::chunk::format::LightContainer;
use crate::chunk::io::LoadedData::Loaded;
use crate::chunk::io::{FileIO, LoadedData, run_blocking};
use crate::chunk::{ChunkData, SavedStructures};
use crate::level::{Level, SaveCompletion};
use sculith_config::lighting::LightingEngineConfig;
use sculith_data::chunk::ChunkStatus;
use sculith_nbt::compound::NbtCompound;
use std::collections::hash_map::Entry;
use std::sync::Arc;
use std::sync::atomic::Ordering::Relaxed;
use std::time::{Duration, Instant};
use tracing::{debug, error, warn};

pub enum RecvChunk {
    IO(Chunk),
    ReadFailure(String),
    /// A worker always gives the chunks that it borrowed back, also after a failure.
    Generation {
        cache: Cache,
        failure: Option<String>,
    },
}

pub(super) struct ChunkCompletion {
    pub(super) position: ChunkPos,
    pub(super) result: RecvChunk,
    pub(super) custom_data: Option<Box<NbtCompound>>,
}

/// Checks if a chunk needs relighting based on the current lighting configuration
/// Returns true if the chunk has uniform lighting (from full/dark mode) but the server
/// is now running in default mode (which needs proper lighting calculation)
fn needs_relighting(chunk: &ChunkData, config: LightingEngineConfig) -> bool {
    if config != LightingEngineConfig::Default {
        return false;
    }

    // If the chunk says it's already lit, believe it.
    if chunk.light_populated.load(Relaxed) {
        return false;
    }

    let engine = chunk
        .light_engine
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);

    // Scan for any complex lighting data
    let has_complex_light = engine.sky_light.iter().any(|lc| match lc {
        LightContainer::Full(data) => data.iter().any(|&b| b != 0x00 && b != 0xFF),
        LightContainer::Empty(val) => *val != 0 && *val != 15,
    }) || engine.block_light.iter().any(|lc| match lc {
        LightContainer::Full(data) => data.iter().any(|&b| b != 0x00 && b != 0xFF),
        LightContainer::Empty(val) => *val != 0 && *val != 15,
    });

    // If it has complex light, we don't need to relight.
    !has_complex_light
}

type SavedStarts = HashMapType<ChunkPos, Arc<SavedStructures>>;

// Read only directly referenced starts. Using the file layer here avoids
// scheduling terrain generation or re-entering the loading graph for a
// mutual reference. The cache lives for one terrain read batch.
async fn read_saved_starts(chunk: &ChunkData, level: &Level, starts: &mut SavedStarts) {
    let Some(saved) = &chunk.section.saved_structures else {
        return;
    };
    let pos = ChunkPos::new(chunk.x, chunk.z);
    starts.insert(pos, Arc::clone(saved));
    let mut needed = saved.neighbours(pos);
    needed.retain(|p| !starts.contains_key(p));
    if needed.is_empty() {
        return;
    }
    let Some(_access) = level.checkpoint_terrain_read().await else {
        return;
    };
    // FileIO sends exactly one result per requested coordinate.
    let (tx, mut rx) = tokio::sync::mpsc::channel(needed.len());
    level
        .chunk_saver
        .fetch_chunks(&level.level_folder, &needed, tx)
        .await;
    while let Some(data) = rx.recv().await {
        match data {
            Loaded(other) => {
                if let Some(tag) = &other.section.saved_structures {
                    starts.insert(ChunkPos::new(other.x, other.z), Arc::clone(tag));
                }
            }
            LoadedData::Missing(_) => {}
            LoadedData::Error((at, err)) => {
                warn!("Could not read structure start at {at:?} for {pos:?}: {err}");
            }
        }
    }
}

fn process_loaded_chunk(
    chunk: Arc<ChunkData>,
    level: &Level,
    starts: &SavedStarts,
) -> ChunkCompletion {
    let position = ChunkPos::new(chunk.x, chunk.z);
    let full = chunk.status == ChunkStatus::Full;
    if chunk.saved_stage() >= StagedChunkEnum::Features
        && let Some(saved) = &chunk.section.saved_structures
    {
        saved.resolve(position, starts);
    }
    let generator = level.world_gen.load();
    if full && !needs_relighting(&chunk, level.lighting_config) {
        if chunk.section.saved_structures.is_none() {
            chunk.set_structure_spawns(&generator.spawn_structure_references(chunk.x, chunk.z));
        }
        return ChunkCompletion {
            position,
            result: RecvChunk::IO(Chunk::Level(chunk)),
            custom_data: None,
        };
    }

    let (fluid_ticks, custom_data) = {
        let biomes = chunk
            .section
            .biome_sections
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        chunk.snapshot_fluid_ticks_and_custom_data(&biomes)
    };
    let mut proto = ProtoChunk::from_chunk_data_with_fluid_ticks(&chunk, &generator, fluid_ticks);
    if proto.stage >= StagedChunkEnum::Features && proto.saved_structures.is_none() {
        proto.structure_references = generator.spawn_structure_references(chunk.x, chunk.z);
    }

    if full {
        debug!(
            "Chunk {position:?} has uniform lighting, downgrading to Features stage for relighting"
        );
        let section_count = proto.light.sky_light.len();
        proto.light.sky_light = (0..section_count)
            .map(|_| LightContainer::new_empty(15))
            .collect();
        proto.light.block_light = (0..section_count)
            .map(|_| LightContainer::new_empty(0))
            .collect();
        proto.stage = StagedChunkEnum::Features;
    }

    ChunkCompletion {
        position,
        result: RecvChunk::IO(Chunk::Proto(Box::new(proto))),
        custom_data: (!custom_data.is_empty()).then(|| Box::new(custom_data)),
    }
}

pub async fn io_read_work(
    recv: Arc<tokio::sync::Mutex<tokio::sync::mpsc::Receiver<Vec<ChunkPos>>>>,
    send: crossbeam::channel::Sender<(ChunkPos, RecvChunk)>,
    level: Arc<Level>,
    lock: IOLock,
) {
    read_chunks(
        recv,
        move |chunk| send.send((chunk.position, chunk.result)).is_ok(),
        level,
        lock,
    )
    .await;
}

async fn read_stored_column(
    chunk: Arc<ChunkData>,
    level: &Arc<Level>,
    starts: &mut Arc<SavedStarts>,
) -> ChunkCompletion {
    let position = ChunkPos::new(chunk.x, chunk.z);
    if chunk.section.saved_structures.is_some() && chunk.saved_stage() >= StagedChunkEnum::Features
    {
        read_saved_starts(&chunk, level, Arc::make_mut(starts)).await;
    }
    let linked = Arc::clone(starts);
    let level = level.clone();
    match run_blocking(move || process_loaded_chunk(chunk, &level, &linked)).await {
        Ok(processed) => processed,
        Err(err) => ChunkCompletion {
            position,
            result: RecvChunk::ReadFailure(err.to_string()),
            custom_data: None,
        },
    }
}

pub(super) async fn read_chunks(
    recv: Arc<tokio::sync::Mutex<tokio::sync::mpsc::Receiver<Vec<ChunkPos>>>>,
    report: impl Fn(ChunkCompletion) -> bool,
    level: Arc<Level>,
    lock: IOLock,
) {
    debug!("io read thread start");

    // Cleaner loop and async recv
    loop {
        let batch = {
            let mut lock_rx = recv.lock().await;
            lock_rx.recv().await
        };
        let Some(batch) = batch else {
            break;
        };
        for pos in &batch {
            // Lock handling
            loop {
                let notified = lock.1.notified();
                if !lock
                    .0
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .contains_key(pos)
                {
                    break;
                }
                tokio::select! {
                    () = notified => {}
                    () = level.cancel_token.cancelled() => return,
                }
            }
        }

        let (t_send, mut t_recv) = tokio::sync::mpsc::channel(1000);

        let batch_len = batch.len();
        // A failed read task may close the channel before returning every slot.
        let mut pending = batch.clone();
        let started =
            tracing::enabled!(target: "sculith::terrain", tracing::Level::TRACE).then(Instant::now);
        let level_clone = level.clone();

        let fetch_task = tokio::spawn(async move {
            let Some(_access) = level_clone.checkpoint_terrain_read().await else {
                return;
            };
            level_clone
                .chunk_saver
                .fetch_chunks(&level_clone.level_folder, &batch, t_send)
                .await;
        });

        let mut starts = Arc::new(SavedStarts::default());
        for _ in 0..batch_len {
            let Some(data) = t_recv.recv().await else {
                break;
            };

            let completion = match data {
                Loaded(chunk) => read_stored_column(chunk, &level, &mut starts).await,
                LoadedData::Error((position, error)) => ChunkCompletion {
                    position,
                    result: RecvChunk::ReadFailure(error.to_string()),
                    custom_data: None,
                },
                LoadedData::Missing(pos) => ChunkCompletion {
                    position: pos,
                    result: RecvChunk::IO(Chunk::Proto(Box::new(ProtoChunk::new(
                        pos.x,
                        pos.y,
                        &level.world_gen.load(),
                    )))),
                    custom_data: None,
                },
            };
            let Some(index) = pending.iter().position(|&pos| pos == completion.position) else {
                continue;
            };
            pending.swap_remove(index);
            if !report(completion) {
                return;
            }
        }
        let _ = fetch_task.await;
        for position in pending {
            if !report(ChunkCompletion {
                position,
                result: RecvChunk::ReadFailure("terrain read ended without a result".into()),
                custom_data: None,
            }) {
                return;
            }
        }
        if let Some(started) = started {
            tracing::trace!(
                target: "sculith::terrain",
                phase = "load",
                requested = batch_len,
                elapsed_us = started.elapsed().as_micros(),
                "Terrain load and decode batch"
            );
        }
    }
    debug!("io read thread stop");
}

/// How often the writer checks for region files with chunks waiting to be written.
const REGION_FLUSH_INTERVAL: Duration = Duration::from_secs(1);

pub(crate) struct ChunkWriteBatch {
    pub chunks: Vec<(ChunkPos, Chunk)>,
    pub custom_data: HashMapType<ChunkPos, Box<NbtCompound>>,
    pub completions: Vec<SaveCompletion>,
    pub clock: Option<crate::world_info::clock::WorldClockSnapshot>,
}

pub(super) fn restore_chunk_custom_data(chunk: &ChunkData, mut custom_data: NbtCompound) {
    if let Err(error) = chunk.section.restore_block_biomes(&mut custom_data) {
        // Keep the saved record if the destination dimension changed during relighting.
        tracing::error!(x = chunk.x, z = chunk.z, %error, "Could not restore block biomes");
    }
    let mut data = chunk
        .custom_data
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if data.is_empty() {
        *data = custom_data;
    } else {
        data.child_tags.extend(custom_data.child_tags);
    }
}

fn prepare_chunk_writes(
    chunks: Vec<(ChunkPos, Chunk)>,
    mut custom_data: HashMapType<ChunkPos, Box<NbtCompound>>,
    level: &Level,
) -> Result<Vec<(ChunkPos, Arc<ChunkData>)>, String> {
    let mut prepared = Vec::with_capacity(chunks.len());
    for (pos, mut chunk) in chunks {
        if matches!(&chunk, Chunk::Proto(_)) {
            chunk
                .upgrade_to_level_chunk(level.world_gen.load().dimension(), &level.lighting_config);
        }
        let Chunk::Level(chunk) = chunk else {
            return Err(format!("Failed to prepare chunk {pos:?} for saving"));
        };
        if let Some(data) = custom_data.remove(&pos) {
            restore_chunk_custom_data(&chunk, *data);
        }
        prepared.push((pos, chunk));
    }
    Ok(prepared)
}

pub(crate) async fn io_write_work(
    mut recv: tokio::sync::mpsc::Receiver<ChunkWriteBatch>,
    level: Arc<Level>,
    lock: IOLock,
) {
    let mut last_flush = Instant::now();
    loop {
        // Don't check cancel_token here (keep saving chunks)
        let received = tokio::time::timeout(REGION_FLUSH_INTERVAL, recv.recv()).await;
        let Some(access) = level.region_write_access().await else {
            break;
        };
        if last_flush.elapsed() >= REGION_FLUSH_INTERVAL {
            level.flush_due_regions().await;
            last_flush = Instant::now();
        }
        let ChunkWriteBatch {
            chunks: data,
            custom_data,
            completions,
            clock,
        } = match received {
            Ok(Some(data)) => data,
            Ok(None) => break,
            Err(_) => continue,
        };
        let positions = data.iter().map(|(pos, _)| *pos).collect::<Vec<_>>();
        let level_for_upgrade = level.clone();
        let upgrade_result =
            run_blocking(move || prepare_chunk_writes(data, custom_data, &level_for_upgrade))
                .await
                .map_err(|err| format!("Failed to upgrade chunks for saving: {err}"))
                .flatten();
        let upgrade_failed = upgrade_result.is_err();
        let save_result = match upgrade_result {
            Ok(vec) => level
                .chunk_saver
                .save_chunks(&level.level_folder, vec)
                .await
                .map_err(|err| format!("Failed to save terrain chunks: {err}")),
            Err(err) => Err(err),
        };
        if let Err(err) = &save_result {
            error!("{err}");
        }

        {
            let mut data = lock
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            for i in positions {
                match data.entry(i) {
                    Entry::Occupied(mut entry) => {
                        let rc = entry.get_mut();
                        if *rc <= 1 {
                            entry.remove();
                        } else {
                            *rc -= 1;
                        }
                    }
                    Entry::Vacant(_) => {
                        warn!(
                            "io_write: attempted to release missing lock entry for {:?}",
                            i
                        );
                    }
                }
            }
        }
        lock.1.notify_waiters();

        let mut result = if completions.is_empty() {
            save_result
        } else {
            save_result.and(level.flush_regions().await)
        };
        drop(access);
        if let Some(clock) = clock {
            let clock_result = level.persist_clock(clock).await;
            if let Err(err) = &clock_result {
                error!("{err}");
            }
            result = result.and(clock_result);
        }
        for completion in completions {
            let _ = completion.send(result.clone());
        }

        if upgrade_failed {
            break;
        }
    }
}

pub fn run_generation(
    pos: ChunkPos,
    mut cache: Cache,
    stage: StagedChunkEnum,
    level: &Level,
) -> RecvChunk {
    let portal = level.world_portal.load_full();
    let Some(portal_ref) = portal.as_deref() else {
        return RecvChunk::Generation {
            cache,
            failure: Some("World portal is not initialized".to_string()),
        };
    };
    let started =
        tracing::enabled!(target: "sculith::terrain", tracing::Level::TRACE).then(Instant::now);
    // Run generation with panic catching
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        cache.advance(
            stage,
            &level.world_gen.load(),
            portal_ref,
            &level.lighting_config,
        );
    }));
    let failure = match result {
        Ok(()) if cache.chunks[cache.chunks.len() / 2].get_stage_id() >= stage as u8 => None,
        // The generator of a plugin leaves the stage as it was when the plugin fails.
        Ok(()) => Some("The world generator did not finish the stage".to_string()),
        Err(payload) => Some(
            payload
                .downcast_ref::<&str>()
                .copied()
                .or_else(|| {
                    payload
                        .downcast_ref::<String>()
                        .map(std::string::String::as_str)
                })
                .unwrap_or("Unknown panic payload")
                .to_string(),
        ),
    };
    if let Some(started) = started {
        tracing::trace!(
            target: "sculith::terrain",
            phase = "generate",
            x = pos.x,
            z = pos.y,
            stage = ?stage,
            elapsed_us = started.elapsed().as_micros(),
            succeeded = failure.is_none(),
            "Terrain generation stage"
        );
    }
    RecvChunk::Generation { cache, failure }
}

#[cfg(test)]
mod saved_starts;

#[cfg(test)]
mod tests {
    use super::{Chunk, ChunkData, Level, RecvChunk, process_loaded_chunk};
    use sculith_config::world::LevelConfig;
    use sculith_data::{dimension::Dimension, entity::MobCategory};
    use sculith_util::math::position::BlockPos;
    use std::sync::Arc;
    use std::sync::atomic::Ordering::Relaxed;

    #[tokio::test]
    async fn restored_structure_spawns() -> Result<(), Box<dyn std::error::Error>> {
        let pos = BlockPos::new(-1518, 55, 27);
        let column = pos.chunk_position();
        let chunk = ChunkData::empty(column.x, column.y);
        chunk.light_populated.store(true, Relaxed);
        let saved = chunk.internal_to_pump_bytes();

        for (dimension, seed, enabled, expected) in [
            (Dimension::THE_NETHER, 0, true, true),
            (Dimension::THE_NETHER, 0, false, false),
            (Dimension::THE_NETHER, 1, true, false),
            (Dimension::THE_END, 0, true, false),
        ] {
            let folder = tempfile::tempdir()?;
            let config = LevelConfig {
                generate_structures: Some(enabled),
                ..LevelConfig::default()
            };
            let path = folder.path().to_path_buf();
            let level = Level::from_root_folder(&config, path, seed, dimension);
            let decoded = ChunkData::internal_from_pump_bytes(&saved, column)?;
            let loaded =
                process_loaded_chunk(Arc::new(decoded), &level, &super::SavedStarts::default());
            let RecvChunk::IO(Chunk::Level(chunk)) = loaded.result else {
                return Err("lit chunk should be ready without regeneration".into());
            };
            let table = chunk.structure_spawners_at(pos, MobCategory::MONSTER.id);
            let fortress = table
                .unwrap_or_default()
                .iter()
                .any(|entry| entry.r#type == "minecraft:blaze");
            assert_eq!(fortress, expected);
            assert_eq!(chunk.internal_to_pump_bytes(), saved);
            level.shutdown().await;
        }
        Ok(())
    }
}
