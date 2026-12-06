use super::chunk_state::{Chunk, StagedChunkEnum};
use super::generation_cache::Cache;
use super::{ChunkPos, HashMapType, IOLock};
use crate::ProtoChunk;
use crate::chunk::ChunkData;
use crate::chunk::format::LightContainer;
use crate::chunk::io::LoadedData::Loaded;
use crate::chunk::io::{FileIO, LoadedData, run_blocking};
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
    Generation(Cache),
    GenerationFailure {
        pos: ChunkPos,
        stage: StagedChunkEnum,
        error: String,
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

fn process_loaded_chunk(chunk: Arc<ChunkData>, level: &Level) -> ChunkCompletion {
    let position = ChunkPos::new(chunk.x, chunk.z);
    let full = chunk.status == ChunkStatus::Full;
    if full && !needs_relighting(&chunk, level.lighting_config) {
        return ChunkCompletion {
            position,
            result: RecvChunk::IO(Chunk::Level(chunk)),
            custom_data: None,
        };
    }

    let (fluid_ticks, custom_data) = chunk.snapshot_fluid_ticks_and_custom_data();
    let mut proto =
        ProtoChunk::from_chunk_data_with_fluid_ticks(&chunk, &level.world_gen.load(), fluid_ticks);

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

        for _ in 0..batch_len {
            let Some(data) = t_recv.recv().await else {
                break;
            };

            let completion = match data {
                Loaded(chunk) => {
                    let pos = ChunkPos::new(chunk.x, chunk.z);
                    let level = level.clone();
                    let result = run_blocking(move || process_loaded_chunk(chunk, &level)).await;
                    match result {
                        Ok(processed) => processed,
                        Err(err) => ChunkCompletion {
                            position: pos,
                            result: RecvChunk::GenerationFailure {
                                pos,
                                stage: StagedChunkEnum::Empty,
                                error: err.to_string(),
                            },
                            custom_data: None,
                        },
                    }
                }
                LoadedData::Missing(pos) | LoadedData::Error((pos, _)) => ChunkCompletion {
                    position: pos,
                    result: RecvChunk::IO(Chunk::Proto(Box::new(ProtoChunk::new(
                        pos.x,
                        pos.y,
                        &level.world_gen.load(),
                    )))),
                    custom_data: None,
                },
            };
            if !report(completion) {
                break;
            }
        }
        let _ = fetch_task.await;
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

pub(super) fn restore_chunk_custom_data(chunk: &ChunkData, custom_data: NbtCompound) {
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

pub(crate) async fn io_write_work(
    mut recv: tokio::sync::mpsc::Receiver<ChunkWriteBatch>,
    level: Arc<Level>,
    lock: IOLock,
) {
    let mut last_flush = Instant::now();
    loop {
        // Don't check cancel_token here (keep saving chunks)
        let received = tokio::time::timeout(REGION_FLUSH_INTERVAL, recv.recv()).await;
        let Some(access) = level.checkpoint_access().await else {
            break;
        };
        if last_flush.elapsed() >= REGION_FLUSH_INTERVAL {
            level.flush_due_regions().await;
            last_flush = Instant::now();
        }
        let ChunkWriteBatch {
            chunks: data,
            mut custom_data,
            completions,
            clock,
        } = match received {
            Ok(Some(data)) => data,
            Ok(None) => break,
            Err(_) => continue,
        };
        // debug!("io write thread receive chunks size {}", data.len());
        let positions = data.iter().map(|(pos, _)| *pos).collect::<Vec<_>>();
        let level_for_upgrade = level.clone();
        let upgrade_result = run_blocking(move || {
            let mut vec = Vec::with_capacity(data.len());
            for (pos, chunk) in data {
                match chunk {
                    Chunk::Level(chunk) => vec.push((pos, chunk)),
                    Chunk::Proto(chunk) => {
                        let mut temp = Chunk::Proto(chunk);
                        temp.upgrade_to_level_chunk(
                            level_for_upgrade.world_gen.load().dimension(),
                            &level_for_upgrade.lighting_config,
                        );
                        let Chunk::Level(chunk) = temp else { panic!() };
                        if let Some(data) = custom_data.remove(&pos) {
                            restore_chunk_custom_data(&chunk, *data);
                        }
                        vec.push((pos, chunk));
                    }
                }
            }
            vec
        })
        .await;
        let upgrade_failed = upgrade_result.is_err();
        let save_result = match upgrade_result {
            Ok(vec) => level
                .chunk_saver
                .save_chunks(&level.level_folder, vec)
                .await
                .map_err(|err| format!("Failed to save terrain chunks: {err}")),
            Err(_) => Err("Failed to upgrade chunks for saving".to_string()),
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
        error!("Chunk generation FAILED at {pos:?} ({stage:?}): World portal is not initialized");
        return RecvChunk::GenerationFailure {
            pos,
            stage,
            error: "World portal is not initialized".to_string(),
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
        cache // Return cache on success
    }));
    if let Some(started) = started {
        tracing::trace!(
            target: "sculith::terrain",
            phase = "generate",
            x = pos.x,
            z = pos.y,
            stage = ?stage,
            elapsed_us = started.elapsed().as_micros(),
            succeeded = result.is_ok(),
            "Terrain generation stage"
        );
    }

    match result {
        Ok(cache) => RecvChunk::Generation(cache),
        Err(payload) => {
            let msg = payload
                .downcast_ref::<&str>()
                .copied()
                .or_else(|| {
                    payload
                        .downcast_ref::<String>()
                        .map(std::string::String::as_str)
                })
                .unwrap_or("Unknown panic payload");

            error!("Chunk generation FAILED at {pos:?} ({stage:?}): {msg}");

            RecvChunk::GenerationFailure {
                pos,
                stage,
                error: msg.to_string(),
            }
        }
    }
}
