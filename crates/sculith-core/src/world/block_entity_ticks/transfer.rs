use super::BlockEntityTicks;
use crate::{
    block::entities::{chest::ChestBlockEntity, hopper::HopperBlockEntity},
    entity::ai::test_support::world,
};
use sculith_data::{Block, block_properties::FacingHopper, item::Item, item_stack::ItemStack};
use sculith_inventory::Inventory;
use sculith_util::math::position::BlockPos;
use sculith_world::{chunk::ChunkData, world::BlockFlags};
use std::sync::{Arc, PoisonError};

#[tokio::test]
async fn vertical_hopper_transfer_depends_on_which_end_is_installed_first()
-> Result<(), Box<dyn std::error::Error>> {
    let folder = tempfile::tempdir()?;
    let level = world(&folder);
    let dest = BlockPos::new(8, 100, 8);
    let chunk = dest.chunk_position();
    level
        .level
        .loaded_chunks
        .insert(chunk, ChunkData::empty_sync(0, 0));
    let lower = dest.up();
    let upper = lower.up();
    for pos in [dest, lower, upper] {
        let block = if pos == dest {
            &Block::CHEST
        } else {
            &Block::HOPPER
        };
        level.set_block_state(&pos, block.default_state.id, BlockFlags::NOTIFY_ALL);
    }

    // When the bottom hopper goes first it pulls the stone and starts its own
    // eight-tick cooldown. A push from above starts that cooldown *before* the
    // bottom hopper gets its first turn.
    for (trial, (order, first)) in [
        ([upper, lower], 8),
        ([lower, upper], 9),
        ([upper, lower], 8),
    ]
    .into_iter()
    .enumerate()
    {
        for pos in [lower, upper] {
            level.remove_block_entity(&pos);
        }
        let chest = Arc::new(ChestBlockEntity::new(dest));
        level.add_block_entity(chest.clone());
        let source = Arc::new(HopperBlockEntity::new(upper, FacingHopper::Down));
        let sink = Arc::new(HopperBlockEntity::new(lower, FacingHopper::Down));
        source.set_stack(0, ItemStack::new(31, &Item::STONE));
        for pos in order {
            level.add_block_entity(if pos == upper {
                source.clone()
            } else {
                sink.clone()
            });
        }
        let mut snapshot = BlockEntityTicks::default();
        let entries = level
            .block_entities
            .get(&chunk)
            .ok_or("missing hopper chunk")?;
        snapshot.add_chunk(&entries);
        drop(entries);
        let snapshot = snapshot.plan(|pos| level.get_block_state_id_if_loaded(pos));
        for tick in 1..=256 {
            level
                .level_time
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .world_age = i64::try_from(trial)? * 256 + tick;
            snapshot.for_each(|actor| actor.tick(&level));
            let received = i64::from(chest.get_stack(0).item_count);
            let expected = if tick < first {
                0
            } else {
                (1 + (tick - first) / 8).min(31)
            };
            assert_eq!(received, expected, "trial {trial} tick {tick}");
            assert_eq!(
                received
                    + i64::from(source.get_stack(0).item_count)
                    + i64::from(sink.get_stack(0).item_count),
                31
            );
        }
    }
    Ok(())
}

#[tokio::test]
async fn horizontal_transfer_preserves_cooldown_and_items_at_the_chunk_edge()
-> Result<(), Box<dyn std::error::Error>> {
    use sculith_data::block_properties::HopperLikeProperties;
    let folder = tempfile::tempdir()?;
    let level = world(&folder);
    let start = BlockPos::new(-1, 72, 0);
    let end = start.east();
    let output = end.east();
    let left = start.chunk_position();
    let right = end.chunk_position();
    for chunk in [left, right] {
        level
            .level
            .loaded_chunks
            .insert(chunk, ChunkData::empty_sync(chunk.x, chunk.y));
    }
    let east = HopperLikeProperties {
        facing: FacingHopper::East,
        enabled: true,
    }
    .to_state_id(&Block::HOPPER);
    level.set_block_state(
        &output,
        Block::CHEST.default_state.id,
        BlockFlags::NOTIFY_ALL,
    );
    for pos in [start, end] {
        level.set_block_state(&pos, east, BlockFlags::NOTIFY_ALL);
    }
    for (trial, source_first) in [false, true, true, false].into_iter().enumerate() {
        for pos in [start, end] {
            level.remove_block_entity(&pos);
        }
        let chest = Arc::new(ChestBlockEntity::new(output));
        level.add_block_entity(chest.clone());
        // Deliberately construct both with the old facing, then use the live block states.
        let source = Arc::new(HopperBlockEntity::new(start, FacingHopper::Down));
        let sink = Arc::new(HopperBlockEntity::new(end, FacingHopper::Down));
        source.set_stack(0, ItemStack::new(12, &Item::STONE));
        let actors = if source_first {
            [&source, &sink]
        } else {
            [&sink, &source]
        };
        for actor in actors {
            level.add_block_entity(actor.clone());
        }
        let mut ticks = BlockEntityTicks::default();
        for key in if trial % 2 == 0 {
            [left, right]
        } else {
            [right, left]
        } {
            let entries = level
                .block_entities
                .get(&key)
                .ok_or("missing horizontal hopper chunk")?;
            ticks.add_chunk(&entries);
        }
        let planned = ticks.plan(|pos| level.get_block_state_id_if_loaded(pos));
        for tick in 1i64..=104 {
            level
                .level_time
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .world_age = i64::try_from(trial)? * 128 + tick;
            planned.for_each(|actor| actor.tick(&level));
            let received = i64::from(chest.get_stack(0).item_count);
            assert_eq!(
                received
                    + i64::from(source.get_stack(0).item_count)
                    + i64::from(sink.get_stack(0).item_count),
                12
            );
            assert_eq!(received, (tick / 8).min(12), "trial {trial}, tick {tick}");
        }
    }
    Ok(())
}
