use std::time::{Duration, Instant};

use sculith_data::{
    Block,
    block_properties::{
        BubbleColumnProperties, Facing, ObserverProperties, RedstoneLampProperties,
    },
};
use sculith_util::math::position::BlockPos;
use sculith_world::{chunk::ChunkData, tick::TickPriority};

use crate::{entity::ai::test_support::world, server::TickDeadline};

#[tokio::test]
async fn a_stale_block_tick_cannot_power_its_replacement_across_the_region_edge()
-> std::io::Result<()> {
    let folder = tempfile::tempdir()?;
    let world = world(&folder);
    let source = BlockPos::new(15, 64, 8);
    let destination = BlockPos::new(16, 64, 8);
    let west = source.chunk_position();
    let east = destination.chunk_position();
    for chunk in [west, east] {
        world
            .level
            .loaded_chunks
            .insert(chunk, ChunkData::empty_sync(chunk.x, chunk.y));
    }
    world.set_force_loaded_chunks([west], true);
    world.tick_chunks_inner(false);

    let observer = ObserverProperties {
        facing: Facing::West,
        powered: false,
    }
    .to_state_id(&Block::OBSERVER);
    let dark_lamp = RedstoneLampProperties { lit: false }.to_state_id(&Block::REDSTONE_LAMP);
    let lit_lamp = RedstoneLampProperties { lit: true }.to_state_id(&Block::REDSTONE_LAMP);
    world.level.set_block_state(&source, lit_lamp);
    world.schedule_block_tick(&Block::REDSTONE_LAMP, source, 0, TickPriority::Normal);
    world.level.set_block_state(&source, observer);
    world.level.set_block_state(&destination, dark_lamp);

    let water = BlockPos::new(15, 64, 12);
    world
        .level
        .set_block_state(&water.down(), Block::SOUL_SAND.default_state.id);
    world
        .level
        .set_block_state(&water, Block::WATER.default_state.id);
    world.schedule_block_tick(&Block::BUBBLE_COLUMN, water, 0, TickPriority::Normal);

    let layout = world.region_layout.load_full();
    let missing_region = || std::io::Error::other("missing western region");
    let owner = layout.active_owner(west).ok_or_else(missing_region)?;
    let extent = layout.chunks(owner).ok_or_else(missing_region)?;
    assert_ne!(layout.active_owner(east), Some(owner));
    world.advance_region_time(
        owner,
        extent,
        TickDeadline {
            at: Instant::now(),
            period: Duration::from_millis(50),
        },
    );
    world.tick_chunks_inner(false);
    assert!(!world.is_block_tick_scheduled(&source, &Block::REDSTONE_LAMP));
    assert_eq!(world.get_block_state_id(&source), observer);
    assert_eq!(world.get_block_state_id(&destination), dark_lamp);
    assert_eq!(
        world.get_block_state_id(&water),
        BubbleColumnProperties { drag: false }.to_state_id(&Block::BUBBLE_COLUMN)
    );
    Ok(())
}
