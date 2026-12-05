use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed},
    },
    time::{Duration, Instant},
};

use futures::future::BoxFuture;
use sculith_config::{
    AdvancedConfiguration, BasicConfiguration, telemetry::TelemetryConfig, world::WorldPreset,
};
use sculith_data::{Block, BlockDirection, BlockStateId, fluid::Fluid};
use sculith_util::math::position::BlockPos;
use sculith_world::{chunk::ChunkData, tick::TickPriority};

use crate::{
    data::VanillaData,
    entity::ai::test_support::world,
    plugin::{
        EventHandler,
        api::events::{
            EventPriority,
            block::{block_break::BlockBreakEvent, block_from_to::BlockFromToEvent},
        },
    },
    server::{Server, TickDeadline},
    world::World,
};

fn load_walled_channel(world: &World, source: BlockPos, destination: BlockPos) {
    let west = source.chunk_position();
    let east = destination.chunk_position();
    for chunk in [west, east] {
        world
            .level
            .loaded_chunks
            .insert(chunk, ChunkData::empty_sync(chunk.x, chunk.y));
    }
    world.set_force_loaded_chunks([west], true);
    for side in [
        BlockDirection::Down,
        BlockDirection::West,
        BlockDirection::North,
        BlockDirection::South,
    ] {
        world.level.set_block_state(
            &source.offset(side.to_offset()),
            Block::STONE.default_state.id,
        );
    }
}

#[tokio::test]
async fn a_stale_fluid_tick_cannot_spread_its_replacement_across_the_region_edge()
-> std::io::Result<()> {
    let folder = tempfile::tempdir()?;
    let world = world(&folder);
    let source = BlockPos::new(15, 64, 8);
    let destination = BlockPos::new(16, 64, 8);
    let west = source.chunk_position();
    let east = destination.chunk_position();
    load_walled_channel(&world, source, destination);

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

struct WaterFlowObserver {
    destination: BlockPos,
    cancel_flow: AtomicBool,
    cancel_break: AtomicBool,
    flows: AtomicUsize,
    breaks: AtomicUsize,
}

impl EventHandler<BlockFromToEvent> for WaterFlowObserver {
    fn handle_blocking<'a>(
        &'a self,
        _: &'a Arc<Server>,
        event: &'a mut BlockFromToEvent,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async {
            if event.to_pos == self.destination && event.block == &Block::WATER {
                self.flows.fetch_add(1, Relaxed);
                event.cancelled = self.cancel_flow.load(Relaxed);
            }
        })
    }
}

impl EventHandler<BlockBreakEvent> for WaterFlowObserver {
    fn handle_blocking<'a>(
        &'a self,
        _: &'a Arc<Server>,
        event: &'a mut BlockBreakEvent,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async {
            if event.block_position == self.destination && event.block == &Block::TORCH {
                self.breaks.fetch_add(1, Relaxed);
                event.cancelled = self.cancel_break.load(Relaxed);
            }
        })
    }
}

async fn flat_test_server(
    folder: &tempfile::TempDir,
) -> Result<Arc<Server>, sculith_world::world_info::WorldInfoError> {
    let mut advanced = AdvancedConfiguration::default();
    advanced.world.generator = WorldPreset::Flat;
    advanced.networking.bedrock.online_mode = false;
    Server::new(
        BasicConfiguration {
            default_level_name: folder.path().join("world").to_string_lossy().into_owned(),
            allow_nether: false,
            allow_end: false,
            ..Default::default()
        },
        advanced,
        TelemetryConfig::default(),
        VanillaData::default(),
        Vec::new(),
    )
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fluid_and_break_callbacks_can_protect_a_torch_across_the_region_edge()
-> Result<(), Box<dyn std::error::Error>> {
    let folder = tempfile::tempdir()?;
    let server = flat_test_server(&folder).await?;
    let world = server.worlds.load()[0].clone();
    let source = BlockPos::new(15, 64, 8);
    let destination = BlockPos::new(16, 64, 8);
    let west = source.chunk_position();
    let east = destination.chunk_position();
    load_walled_channel(&world, source, destination);
    world
        .level
        .set_block_state(&destination.down(), Block::STONE.default_state.id);
    world
        .level
        .set_block_state(&source, Block::WATER.default_state.id);
    let torch = Block::TORCH.default_state.id;
    world.level.set_block_state(&destination, torch);
    world.tick_chunks_inner(false);
    let layout = world.region_layout.load_full();
    let missing_region = || std::io::Error::other("missing western region");
    let owner = layout.active_owner(west).ok_or_else(missing_region)?;
    let extent = layout.chunks(owner).ok_or_else(missing_region)?;
    assert_ne!(layout.active_owner(east), Some(owner));

    let observer = Arc::new(WaterFlowObserver {
        destination,
        cancel_flow: AtomicBool::default(),
        cancel_break: AtomicBool::default(),
        flows: AtomicUsize::default(),
        breaks: AtomicUsize::default(),
    });
    server.plugin_manager.register::<BlockFromToEvent, _>(
        observer.clone(),
        EventPriority::Normal,
        true,
    );
    server.plugin_manager.register::<BlockBreakEvent, _>(
        observer.clone(),
        EventPriority::Normal,
        true,
    );

    let water = &Fluid::FLOWING_WATER;
    let period = Duration::from_millis(50);
    let mut at = Instant::now();
    for (step, (cancel_flow, cancel_break, expected_breaks)) in
        [(true, false, 0), (false, true, 1), (false, false, 2)]
            .into_iter()
            .enumerate()
    {
        observer.cancel_flow.store(cancel_flow, Relaxed);
        observer.cancel_break.store(cancel_break, Relaxed);
        world.schedule_fluid_tick(water, source, 0, TickPriority::Normal);
        world.advance_region_time(owner, extent, TickDeadline { at, period });
        at += period;
        assert!(world.is_fluid_tick_scheduled(&source, water));
        world.tick_chunks_inner(false);
        assert_eq!(observer.flows.load(Relaxed), step + 1);
        assert_eq!(observer.breaks.load(Relaxed), expected_breaks);

        let saved_bytes = world
            .level
            .read_chunk_sync(&east, |chunk| chunk.internal_to_bytes())
            .ok_or_else(|| std::io::Error::other("missing eastern chunk"))?;
        let saved = ChunkData::internal_from_bytes(&saved_bytes, east)?;
        let state = world.get_block_state_id(&destination);
        assert_eq!(saved.section.get_block_absolute_y(0, 64, 8), Some(state));
        let ticks = saved.fluid_ticks.to_vec();
        if cancel_flow || cancel_break {
            assert_eq!(state, torch);
            assert!(world.entities.load().is_empty());
            assert!(ticks.is_empty());
        } else {
            assert!(world.get_fluid(&destination).matches_type(water));
            assert_eq!(ticks.len(), 1);
            assert!(ticks[0].position == destination && ticks[0].value == water);
            assert_eq!(ticks[0].priority, TickPriority::Normal);
            assert_eq!(ticks[0].delay, 4);
        }
    }
    world.level.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn present_outlets_flow_and_missing_outlets_resume_when_terrain_is_loaded()
-> Result<(), Box<dyn std::error::Error>> {
    let folder = tempfile::tempdir()?;
    let server = flat_test_server(&folder).await?;
    let world = server.worlds.load()[0].clone();
    let known = BlockPos::new(15, 64, 4);
    let waiting = BlockPos::new(15, 64, 8);
    let stale = BlockPos::new(15, 64, 12);
    let west = known.chunk_position();
    let east = known.east().chunk_position();
    let water = &Fluid::FLOWING_WATER;
    let load = |pos| {
        tokio::time::timeout(
            Duration::from_secs(30),
            world.level.get_or_fetch_chunk(pos, |_| ()),
        )
    };
    world.set_force_loaded_chunks([west], true);
    load(west).await?;
    assert!(!world.level.is_chunk_loaded(&east));

    let stone = Block::STONE.default_state.id;
    for source in [known, waiting, stale] {
        for wall in [source.down(), source.north(), source.south()] {
            world.level.set_block_state(&wall, stone);
        }
        world
            .level
            .set_block_state(&source, Block::WATER.default_state.id);
        world.schedule_fluid_tick(water, source, 0, TickPriority::Normal);
    }
    // The open western route has a hole beyond its first block. A fake hole
    // in the unloaded eastern column would win over it in the slope search.
    for wall in [known.west().down(), waiting.west(), stale.west()] {
        world.level.set_block_state(&wall, stone);
    }

    world.tick_chunks_inner(false);
    let mut at = Instant::now();
    let period = Duration::from_millis(50);
    let mut advance = || {
        let layout = world.region_layout.load_full();
        let missing_region = || std::io::Error::other("missing western region");
        let owner = layout.active_owner(west).ok_or_else(missing_region)?;
        let extent = layout.chunks(owner).ok_or_else(missing_region)?;
        assert_eq!(layout.active_owner(east), None);
        world.advance_region_time(owner, extent, TickDeadline { at, period });
        at += period;
        world.tick_chunks_inner(false);
        Ok::<_, std::io::Error>(())
    };
    advance()?;
    assert!(world.get_fluid(&known.west()).matches_type(water));
    assert_eq!(world.get_block_state_id_if_loaded(&waiting.east()), None);
    assert!(!world.is_fluid_tick_scheduled(&waiting, water));
    advance()?;
    assert_eq!(world.get_block_state_id_if_loaded(&waiting.east()), None);
    assert!(!world.is_fluid_tick_scheduled(&waiting, water));
    world.level.set_block_state(&stale, BlockStateId::AIR);

    // Keep the destination resident without activating its own region.
    world.update_force_loaded_tickets([east], true);
    load(east).await?;
    assert_eq!(world.get_block_state_id(&waiting.east()), BlockStateId::AIR);
    world.update_active_chunks();
    advance()?;
    assert!(world.get_fluid(&waiting.east()).matches_type(water));
    assert!(world.is_fluid_tick_scheduled(&waiting.east(), water));
    assert_eq!(world.get_block_state_id(&stale.east()), BlockStateId::AIR);
    assert!(!world.is_fluid_tick_scheduled(&stale.east(), water));

    world.update_force_loaded_tickets([east], false);
    world.level.shutdown().await;
    Ok(())
}
