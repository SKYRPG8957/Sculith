use std::time::{Duration, Instant};

use sculith_data::{Block, BlockStateId, fluid::Fluid};
use sculith_util::math::position::BlockPos;
use sculith_world::{chunk::ChunkData, tick::TickPriority};

use crate::{entity::ai::test_support::world, server::TickDeadline};

#[tokio::test]
async fn a_stale_fluid_tick_cannot_spread_its_replacement_across_the_region_edge()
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
    for wall in [
        source.down(),
        BlockPos::new(14, 64, 8),
        BlockPos::new(15, 64, 7),
        BlockPos::new(15, 64, 9),
    ] {
        world
            .level
            .set_block_state(&wall, Block::STONE.default_state.id);
    }

    world
        .level
        .set_block_state(&source, Block::WATER.default_state.id);
    world.schedule_fluid_tick(&Fluid::FLOWING_WATER, source, 0, TickPriority::Normal);
    world
        .level
        .set_block_state(&source, Block::LAVA.default_state.id);
    // Still-fluid identifiers are also used by persisted and plugin-scheduled ticks.
    world.schedule_fluid_tick(&Fluid::LAVA, source, 1, TickPriority::Normal);
    world.tick_chunks_inner(false);

    let layout = world.region_layout.load_full();
    let missing_region = || std::io::Error::other("missing western region");
    let owner = layout.active_owner(west).ok_or_else(missing_region)?;
    let extent = layout.chunks(owner).ok_or_else(missing_region)?;
    assert_ne!(layout.active_owner(east), Some(owner));
    let first = TickDeadline {
        at: Instant::now(),
        period: Duration::from_millis(50),
    };
    world.advance_region_time(owner, extent, first);
    world.tick_chunks_inner(false);
    assert_eq!(world.get_block_state_id(&destination), BlockStateId::AIR);
    assert!(!world.is_fluid_tick_scheduled(&source, &Fluid::FLOWING_WATER));
    assert!(world.is_fluid_tick_scheduled(&source, &Fluid::LAVA));

    let second = TickDeadline {
        at: first.at + first.period,
        ..first
    };
    world.advance_region_time(owner, extent, second);
    world.tick_chunks_inner(false);
    assert!(world.get_fluid(&destination).matches_type(&Fluid::LAVA));
    Ok(())
}
