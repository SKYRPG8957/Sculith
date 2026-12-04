use std::collections::BTreeMap;

use sculith_data::fluid::Fluid;
use sculith_nbt::{compound::NbtCompound, tag::NbtTag};
use sculith_util::math::vector2::Vector2;

use crate::{
    chunk::ChunkData,
    tick::{ScheduledTick, TickPriority},
};

use super::{
    ImportStats, MAX_TABLE_BLOCK_BYTES, SavedDimension, read_record, storage,
    terrain::TerrainRegistry,
};

pub(super) fn import_record(
    bytes: &[u8],
    dimension: SavedDimension,
    chunk: &mut ChunkData,
    registry: &TerrainRegistry,
    stats: &mut ImportStats,
) {
    // An unreadable optional record stays in the excluded LevelDB record count.
    let Ok(saved) = read_record(bytes, MAX_TABLE_BLOCK_BYTES, "pending tick", |field| {
        matches!(field, "currentTick" | "tickList")
    }) else {
        return;
    };
    let Some(entries) = saved.get_list("tickList") else {
        return;
    };
    let Some(clock) = read_tick_time(&saved, "currentTick") else {
        stats.pending_tick_entries_skipped += entries.len();
        return;
    };
    let mut ticks = BTreeMap::new();
    for tick in entries
        .iter()
        .filter_map(NbtTag::extract_compound)
        .filter_map(|entry| fluid_tick(entry, clock, dimension, chunk, registry))
    {
        let pos = tick.position.0;
        let delay = tick.delay;
        let existing = ticks.entry((pos.x, pos.y, pos.z)).or_insert(tick);
        existing.delay = existing.delay.min(delay);
    }
    let skipped = entries.len() - ticks.len();
    stats.pending_fluid_ticks_imported += ticks.len();
    stats.pending_tick_entries_skipped += skipped;
    if skipped == 0 {
        stats.other_records_excluded -= 1;
    }
    chunk.fluid_ticks = ticks.into_values().collect();
}

fn read_tick_time(saved: &NbtCompound, field: &str) -> Option<i64> {
    saved
        .get_long(field)
        .or_else(|| saved.get_int(field).map(i64::from))
}

fn fluid_tick(
    entry: &NbtCompound,
    clock: i64,
    dimension: SavedDimension,
    chunk: &ChunkData,
    registry: &TerrainRegistry,
) -> Option<ScheduledTick<&'static Fluid>> {
    let position = storage::position(entry)?;
    let pos = position.0;
    let min_y = dimension.target().min_y;
    let max_y = min_y + dimension.disk_sections() as i32 * 16;
    if position.chunk_position() != Vector2::new(chunk.x, chunk.z)
        || !(min_y..max_y).contains(&pos.y)
    {
        return None;
    }
    let remaining = read_tick_time(entry, "time")?.checked_sub(clock)?;
    // The first active step drains delay zero, including ticks due at clock + 1.
    let delay = u8::try_from(remaining.saturating_sub(1).max(0)).ok()?;
    let state = registry.block(entry.get_compound("blockState")?).ok()?;
    let fluid = Fluid::from_state_id(state)?.to_flowing();
    let current = chunk.section.get_block_absolute_y(
        pos.x.rem_euclid(16) as usize,
        pos.y,
        pos.z.rem_euclid(16) as usize,
    )?;
    // Liquid depth can change while a tick for the same fluid is queued.
    if fluid.id == Fluid::EMPTY.id || !Fluid::from_state_id(current)?.matches_type(fluid) {
        return None;
    }
    Some(ScheduledTick {
        delay,
        priority: TickPriority::Normal,
        position,
        value: fluid,
    })
}
