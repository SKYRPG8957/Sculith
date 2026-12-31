use std::time::{Duration, Instant};

use sculith_data::{
    Block,
    block_properties::{
        BubbleColumnProperties, ComparatorProperties, Facing, HorizontalFacing, ObserverProperties,
        RedstoneLampProperties, RedstoneTorchProperties, RepeaterProperties,
    },
};
use sculith_util::math::{position::BlockPos, vector2::Vector2};
use sculith_world::{chunk::ChunkData, tick::TickPriority, world::BlockFlags};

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

fn load_circuit(world: &super::World, rows: i32) {
    let chunks = (0..rows).flat_map(|z| (0..=1).map(move |x| Vector2::new(x, z)));
    for chunk in chunks.clone() {
        world
            .level
            .loaded_chunks
            .insert(chunk, ChunkData::empty_sync(chunk.x, chunk.y));
    }
    world.set_force_loaded_chunks(chunks, true);
}

fn place_repeater(world: &super::World, pos: BlockPos, delay: u8) {
    world
        .level
        .set_block_state(&pos.down(), Block::STONE.default_state.id);
    let repeater = RepeaterProperties {
        delay,
        facing: HorizontalFacing::West,
        locked: false,
        powered: false,
    };
    world
        .level
        .set_block_state(&pos, repeater.to_state_id(&Block::REPEATER));
}

#[tokio::test]
async fn forty_simultaneous_repeaters_light_the_next_chunk_on_tick_two() -> std::io::Result<()> {
    let folder = tempfile::tempdir()?;
    let world = world(&folder);
    load_circuit(&world, 5);
    // More than one former 32-callback batch, with every output across a chunk edge.
    let gates = (0..40).map(|i| BlockPos::new(15, 64, 2 * i + 1));
    for pos in gates.clone() {
        place_repeater(&world, pos, 1);
        world
            .level
            .set_block_state(&pos.east(), Block::REDSTONE_LAMP.default_state.id);
        world.set_block_state(
            &pos.west(),
            Block::REDSTONE_BLOCK.default_state.id,
            BlockFlags::NOTIFY_ALL,
        );
    }
    for tick in 1..=2 {
        world.tick_chunks();
        for pos in gates.clone() {
            let lamp = RedstoneLampProperties::from_state_id(world.get_block_state_id(&pos.east()));
            assert_eq!(lamp.lit, tick == 2, "lamp at {pos:?} on tick {tick}");
        }
    }
    for pos in gates.clone() {
        world.set_block_state(
            &pos.west(),
            Block::AIR.default_state.id,
            BlockFlags::NOTIFY_ALL,
        );
    }
    for tick in 1..=6 {
        world.tick_chunks();
        for pos in gates.clone() {
            let gate = RepeaterProperties::from_state_id(world.get_block_state_id(&pos));
            let lamp = RedstoneLampProperties::from_state_id(world.get_block_state_id(&pos.east()));
            assert_eq!(gate.powered, tick < 2);
            assert_eq!(
                lamp.lit,
                tick < 6,
                "lamp at {pos:?} on tick {tick} after removing power"
            );
        }
    }
    world.level.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn short_inputs_preserve_both_repeater_edges_at_every_delay() -> std::io::Result<()> {
    let folder = tempfile::tempdir()?;
    let world = world(&folder);
    load_circuit(&world, 1);
    let gates = (1u8..=4).map(|delay| (BlockPos::new(15, 64, 3 * i32::from(delay)), delay));
    for (pos, delay) in gates.clone() {
        place_repeater(&world, pos, delay);
        world.set_block_state(
            &pos.west(),
            Block::REDSTONE_BLOCK.default_state.id,
            BlockFlags::NOTIFY_ALL,
        );
    }
    for tick in 1..=16 {
        world.tick_chunks();
        for (pos, delay) in gates.clone() {
            if tick == 1 {
                world.set_block_state(
                    &pos.west(),
                    Block::AIR.default_state.id,
                    BlockFlags::NOTIFY_ALL,
                );
            }
            let gate = RepeaterProperties::from_state_id(world.get_block_state_id(&pos));
            assert_eq!(
                gate.powered,
                (2 * delay..4 * delay).contains(&tick),
                "delay {delay}, tick {tick}"
            );
        }
    }
    world.level.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn comparator_observer_and_torch_change_on_the_second_game_tick() -> std::io::Result<()> {
    let folder = tempfile::tempdir()?;
    let world = world(&folder);
    load_circuit(&world, 1);
    let comparator = BlockPos::new(15, 64, 3);
    let observer = BlockPos::new(15, 64, 8);
    let support = BlockPos::new(15, 64, 13);
    let mut gate = ComparatorProperties::default(&Block::COMPARATOR);
    gate.facing = HorizontalFacing::West;
    world
        .level
        .set_block_state(&comparator.down(), Block::STONE.default_state.id);
    world.set_block_state(
        &comparator,
        gate.to_state_id(&Block::COMPARATOR),
        BlockFlags::NOTIFY_ALL,
    );
    let sensor = ObserverProperties {
        facing: Facing::West,
        powered: false,
    };
    world
        .level
        .set_block_state(&observer, sensor.to_state_id(&Block::OBSERVER));
    world
        .level
        .set_block_state(&support, Block::STONE.default_state.id);
    world
        .level
        .set_block_state(&support.up(), Block::REDSTONE_TORCH.default_state.id);
    for (input, powered) in [(&Block::REDSTONE_BLOCK, true), (&Block::AIR, false)] {
        for pos in [comparator.west(), observer.west()] {
            world.set_block_state(&pos, input.default_state.id, BlockFlags::NOTIFY_ALL);
        }
        let base = if powered { input } else { &Block::STONE };
        world.set_block_state(&support, base.default_state.id, BlockFlags::NOTIFY_ALL);
        for tick in 1..=4 {
            world.tick_chunks();
            let state = ComparatorProperties::from_state_id(world.get_block_state_id(&comparator));
            let pulse = ObserverProperties::from_state_id(world.get_block_state_id(&observer));
            let torch =
                RedstoneTorchProperties::from_state_id(world.get_block_state_id(&support.up()));
            let high = powered == (tick >= 2);
            assert_eq!(state.powered, high);
            assert_eq!(pulse.powered, (2..4).contains(&tick));
            assert_eq!(torch.lit, !high);
        }
    }
    world.level.shutdown().await;
    Ok(())
}
