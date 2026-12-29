use std::sync::atomic::Ordering::Relaxed;

use super::*;
use crate::{
    block::{BlockPlacement, blocks::redstone::lever::LeverBlock, entities::BlockEntity},
    entity::{EntityBase, ai::test_support::world},
    net::bedrock::{BedrockClient, mixed_content_session},
};
use sculith_data::{block_properties::LeverLikeProperties, item::Item, item_stack::ItemStack};
use sculith_protocol::bedrock::client::CLevelEventGeneric;
use sculith_util::{
    Hand,
    math::{vector2::Vector2, vector3::Vector3},
};
use sculith_world::chunk::ChunkData;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

fn load_receiver_area(world: &World, pos: BlockPos) {
    let at = pos.chunk_position();
    for x in at.x - 1..=at.x + 1 {
        for z in at.y - 1..=at.y + 1 {
            let chunk = Vector2::new(x, z);
            if !world.level.is_chunk_loaded(&chunk) {
                world
                    .level
                    .loaded_chunks
                    .insert(chunk, ChunkData::empty_sync(x, z));
            }
            let mut active = world
                .active_chunks
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            Arc::make_mut(&mut *active).insert(chunk);
        }
    }
}

fn test_world(root: &tempfile::TempDir) -> Arc<World> {
    let world = world(root);
    load_receiver_area(&world, BlockPos::new(0, 64, 0));
    world
}

fn place_sensor(world: &Arc<World>, pos: BlockPos) {
    load_receiver_area(world, pos);
    world.set_block_state(
        &pos,
        Block::SCULK_SENSOR.default_state.id,
        BlockFlags::FORCE_STATE,
    );
}

fn tick(world: &Arc<World>, pos: BlockPos, ticks: u8) -> Result<()> {
    for _ in 0..ticks {
        world
            .level_time
            .try_lock()
            .map_err(|_| "busy clock")?
            .world_age += 1;
        let due = world
            .level
            .loaded_chunks
            .get(&pos.chunk_position())
            .ok_or("missing chunk")?
            .block_ticks
            .step_tick();
        for tick in due {
            if world.get_block(&tick.position) == tick.value
                && let Some(behavior) = world.block_registry.block_behaviour(tick.value.id)
            {
                behavior.on_scheduled_tick(OnScheduledTickArgs {
                    world,
                    block: tick.value,
                    position: &tick.position,
                });
            }
        }
        world
            .get_block_entity(&pos)
            .ok_or("missing sensor")?
            .tick(world);
    }
    Ok(())
}

fn assert_output(world: &World, pos: BlockPos, phase: SculkSensorPhase, power: u8, frequency: u8) {
    let (block, state) = world.get_block_and_state(&pos);
    assert_eq!(sculk_sensor_phase(block, state.id), phase);
    let sensor = SculkSensorBlock;
    let comparator = sensor.get_comparator_output(GetComparatorOutputArgs {
        world,
        block,
        state,
        position: &pos,
        direction: BlockDirection::East,
    });
    assert_eq!(comparator, Some(frequency));
    for direction in BlockDirection::all() {
        let args = || GetRedstonePowerArgs {
            world,
            block,
            state,
            position: &pos,
            direction,
        };
        // Tests place calibrated sensors facing north, with input on the south side.
        let input = block == &Block::CALIBRATED_SCULK_SENSOR && direction == BlockDirection::North;
        let weak = if input { 0 } else { power };
        let strong = if direction == BlockDirection::Up {
            power
        } else {
            0
        };
        assert_eq!(sensor.get_weak_redstone_power(args()), weak);
        assert_eq!(sensor.get_strong_redstone_power(args()), strong);
    }
}

#[tokio::test]
async fn lever_across_chunk_boundary_survives_reload_and_completes_both_timers() -> Result<()> {
    let root = tempfile::tempdir()?;
    let world = test_world(&root);
    let pos = BlockPos::new(14, 64, 6);
    let lever = pos.add(4, 0, 0);
    place_sensor(&world, pos);
    world
        .level
        .set_block_state(&lever.down(), Block::STONE.default_state.id);
    let mut props = LeverLikeProperties::default(&Block::LEVER);
    props.face = sculith_data::block_properties::AttachFace::Floor;
    props.powered = false;
    world
        .level
        .set_block_state(&lever, props.to_state_id(&Block::LEVER));
    assert!(world.block_toggle_has_listeners(lever, GameEvent::BlockActivate));
    assert!(!world.sensor_may_hear(pos.add(9, 0, 0)));
    LeverBlock::pull(&world, &lever);
    tick(&world, pos, 2)?;
    assert_output(&world, pos, SculkSensorPhase::Inactive, 0, 0);
    let nbt = world.get_block_entity_nbt(&pos).ok_or("sensor data")?;
    let listener = nbt.get_compound("listener").ok_or("missing signal")?;
    assert_eq!(listener.get_int("event_delay"), Some(2));
    world.add_block_entity(Arc::new(SculkSensorBlockEntity::from_nbt(&nbt, pos)));

    // A nearer explosion cannot displace a travelling vibration.
    world.emit_game_event(GameEvent::Explode.name(), pos.to_centered_f64());
    tick(&world, pos, 1)?;
    assert_output(&world, pos, SculkSensorPhase::Inactive, 0, 0);
    tick(&world, pos, 1)?;
    assert_output(&world, pos, SculkSensorPhase::Active, 8, 10);
    tick(&world, pos, 29)?;
    assert_output(&world, pos, SculkSensorPhase::Active, 8, 10);
    tick(&world, pos, 1)?;
    assert_output(&world, pos, SculkSensorPhase::Cooldown, 0, 0);
    LeverBlock::pull(&world, &lever);
    tick(&world, pos, 9)?;
    assert_output(&world, pos, SculkSensorPhase::Cooldown, 0, 0);
    tick(&world, pos, 1)?;
    assert_output(&world, pos, SculkSensorPhase::Inactive, 0, 0);
    world.level.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn wool_occludes_vibrations_and_candidates_rank_by_distance_then_frequency() -> Result<()> {
    let root = tempfile::tempdir()?;
    let world = test_world(&root);
    let pos = BlockPos::new(2, 64, 6);
    let blocker = pos.add(2, 0, 0);
    let origin = pos.add(4, 0, 0).to_centered_f64();
    place_sensor(&world, pos);
    world
        .level
        .set_block_state(&blocker, Block::WHITE_WOOL.default_state.id);
    world.emit_game_event(GameEvent::BlockPlace.name(), pos.to_centered_f64());
    world.emit_game_event(GameEvent::Explode.name(), origin);
    tick(&world, pos, 4)?;
    assert_output(&world, pos, SculkSensorPhase::Inactive, 0, 0);

    world
        .level
        .set_block_state(&blocker, Block::STONE.default_state.id);
    world.emit_game_event(GameEvent::Step.name(), origin);
    world.emit_game_event(GameEvent::BlockPlace.name(), origin);
    world.emit_game_event(
        GameEvent::Explode.name(),
        pos.add(5, 0, 0).to_centered_f64(),
    );
    tick(&world, pos, 4)?;
    assert_output(&world, pos, SculkSensorPhase::Active, 8, 13);
    world.level.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn only_committed_explosions_reach_a_sensor_across_chunk_edges() -> Result<()> {
    use crate::world::{BlockInteraction, Explosion};

    let root = tempfile::tempdir()?;
    let world = test_world(&root);
    let pos = BlockPos::new(14, 64, 6);
    let cover = pos.add(2, 0, 0);
    let origin = pos.add(4, 0, 0).to_centered_f64();
    let blast = Explosion::new(1.0, origin, BlockInteraction::Keep);
    place_sensor(&world, pos);

    assert!(!world.try_run_explosion(&blast, || false));
    tick(&world, pos, 4)?;
    assert_output(&world, pos, SculkSensorPhase::Inactive, 0, 0);

    world
        .level
        .set_block_state(&cover, Block::WHITE_WOOL.default_state.id);
    world.run_explosion(&blast);
    tick(&world, pos, 4)?;
    assert_output(&world, pos, SculkSensorPhase::Inactive, 0, 0);

    world
        .level
        .set_block_state(&cover, Block::AIR.default_state.id);
    world.run_explosion(&blast);
    tick(&world, pos, 3)?;
    assert_output(&world, pos, SculkSensorPhase::Inactive, 0, 0);
    tick(&world, pos, 1)?;
    assert_output(&world, pos, SculkSensorPhase::Active, 8, 15);
    world.level.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn calibration_filters_frequency_independently_of_distance_power() -> Result<()> {
    let root = tempfile::tempdir()?;
    let world = test_world(&root);
    let pos = BlockPos::new(2, 64, 6);
    let origin = pos.add(12, 0, 0).to_centered_f64();
    let block = &Block::CALIBRATED_SCULK_SENSOR;
    let mut props = CalibratedSculkSensorLikeProperties::default(block);
    props.facing = HorizontalFacing::North;
    world.set_block_state(&pos, props.to_state_id(block), BlockFlags::FORCE_STATE);
    world
        .level
        .set_block_state(&pos.add(0, 0, 1), Block::REDSTONE_BLOCK.default_state.id);
    assert!(world.sensor_may_hear(pos.add(16, 0, 0)));
    assert!(!world.sensor_may_hear(pos.add(17, 0, 0)));
    world.emit_game_event(GameEvent::BlockPlace.name(), origin);
    tick(&world, pos, 12)?;
    assert_output(&world, pos, SculkSensorPhase::Inactive, 0, 0);
    world.emit_game_event(GameEvent::Explode.name(), origin);
    tick(&world, pos, 12)?;
    assert_output(&world, pos, SculkSensorPhase::Active, 4, 15);
    tick(&world, pos, 10)?;
    assert_output(&world, pos, SculkSensorPhase::Cooldown, 0, 0);
    world.level.shutdown().await;
    Ok(())
}

async fn assert_bedrock_frames(client: &BedrockClient) -> Result<()> {
    let packet = CLevelEventGeneric::vibration(
        Vector3::new(2.5, 64.5, 6.5),
        Vector3::new(6.5, 64.5, 6.5),
        4.0,
    );
    let expected = b"\x7c\xd6\x1f\x0a\x06origin\x08\x04type\x04vec3\
        \x05\x01x\x00\x00\x20\x40\x05\x01y\x00\x00\x81\x42\
        \x05\x01z\x00\x00\xd0\x40\x00\x05\x05speed\x00\x00\xa0\x41\
        \x0a\x06target\x08\x04type\x04vec3\
        \x05\x01x\x00\x00\xd0\x40\x05\x01y\x00\x00\x81\x42\
        \x05\x01z\x00\x00\xd0\x40\x00\x05\x0atimeToLive\xcd\xcc\x4c\x3e\x00";
    for protocol in [2225, 2259] {
        client.protocol_version.store(protocol, Relaxed);
        let frame = client.serialize_packet(&packet)?;
        let (sent, extra) = client.translate_outgoing_async(frame, true).await;
        assert_eq!(sent.as_deref(), Some(expected.as_slice()));
        assert!(extra.is_empty());
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mixed_players_place_break_and_step_near_a_sensor() -> Result<()> {
    let root = tempfile::tempdir()?;
    crate::content::install_for_test(&root)?;
    let (server, world, [bedrock, java], client) = mixed_content_session(&root, "all").await;
    assert_bedrock_frames(&client).await?;
    let pos = BlockPos::new(5, 100, 12);
    let target = pos.add(4, 0, 0);
    place_sensor(&world, pos);
    world
        .level
        .set_block_state(&target.down(), Block::STONE.default_state.id);
    bedrock
        .inventory
        .set_slot(0, ItemStack::new(1, &Item::STONE));
    let placement = BlockPlacement {
        clicked_pos: target.down(),
        clicked_face: BlockDirection::Up,
        cursor_pos: Vector3::new(0.5, 1.0, 0.5),
        hand: Hand::Right,
    };
    let placed = world
        .block_registry
        .place_block(&bedrock, &Block::STONE, &server, &placement)
        .map_err(|_| "stone placement failed")?;
    assert_eq!(placed, Some((target, Block::STONE.default_state.id)));
    tick(&world, pos, 4)?;
    assert_output(&world, pos, SculkSensorPhase::Active, 8, 13);
    tick(&world, pos, 40)?;
    let flags = BlockFlags::NOTIFY_ALL | BlockFlags::SKIP_DROPS;
    assert!(world.break_block(&target, Some(&java), flags).is_some());
    tick(&world, pos, 4)?;
    assert_output(&world, pos, SculkSensorPhase::Active, 8, 12);
    tick(&world, pos, 40)?;

    let player = java.get_entity();
    player.set_pos(Vector3::new(9.5, 100.0, 12.5));
    player.on_ground.store(true, Relaxed);
    let step = || player.emit_client_movement(java.as_ref(), Vector3::new(2.0, 0.0, 0.0));
    player.set_sneaking(true);
    step();
    tick(&world, pos, 4)?;
    assert_output(&world, pos, SculkSensorPhase::Inactive, 0, 0);
    player.set_sneaking(false);
    world
        .level
        .set_block_state(&target.down(), Block::WHITE_WOOL.default_state.id);
    step();
    tick(&world, pos, 4)?;
    assert_output(&world, pos, SculkSensorPhase::Inactive, 0, 0);
    world
        .level
        .set_block_state(&target.down(), Block::STONE.default_state.id);
    step();
    tick(&world, pos, 4)?;
    assert_output(&world, pos, SculkSensorPhase::Active, 8, 1);
    tick(&world, pos, 40)?;

    player.set_sneaking(true);
    player.set_pos(pos.to_centered_f64());
    world.block_registry.on_entity_step(
        &Block::SCULK_SENSOR,
        &world,
        java.as_ref(),
        &pos,
        world.get_block_state(&pos),
        false,
    );
    tick(&world, pos, 1)?;
    assert_output(&world, pos, SculkSensorPhase::Active, 15, 1);

    world.players.store(Arc::default());
    java.client.java().ok_or("missing Java client")?.close();
    client.close().await;
    world.level.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn vertical_landings_vibrate_once_unless_sneaking_or_on_wool() -> Result<()> {
    let root = tempfile::tempdir()?;
    crate::content::install_for_test(&root)?;
    let (_server, world, [bedrock, java], client) = mixed_content_session(&root, "all").await;
    let pos = BlockPos::new(5, 100, 12);
    place_sensor(&world, pos);
    let floor = pos.add(4, -1, 0);
    world
        .level
        .set_block_state(&floor.add(1, 0, 0), Block::SLIME_BLOCK.default_state.id);
    for player in [&bedrock, &java] {
        let entity = player.get_entity();
        let land = || {
            entity.set_pos(Vector3::new(9.5, 100.5, 12.5));
            player.do_check_fall_damage(Vector3::new(0.0, -0.75, 0.0), false, false);
            entity.set_pos(Vector3::new(9.5, 100.0, 12.5));
            player.do_check_fall_damage(Vector3::new(0.0, -0.5, 0.0), true, false);
        };
        for (block, sneak) in [(&Block::STONE, true), (&Block::WHITE_WOOL, false)] {
            world.level.set_block_state(&floor, block.default_state.id);
            entity.set_sneaking(sneak);
            land();
            tick(&world, pos, 5)?;
            assert_output(&world, pos, SculkSensorPhase::Inactive, 0, 0);
        }

        world
            .level
            .set_block_state(&floor, Block::STONE.default_state.id);
        land();
        tick(&world, pos, 3)?;
        assert_output(&world, pos, SculkSensorPhase::Inactive, 0, 0);
        tick(&world, pos, 1)?;
        assert_output(&world, pos, SculkSensorPhase::Active, 8, 2);
        tick(&world, pos, 40)?;
        player.do_check_fall_damage(Vector3::default(), true, false);
        tick(&world, pos, 5)?;
        assert_output(&world, pos, SculkSensorPhase::Inactive, 0, 0);
    }
    world.players.store(Arc::default());
    java.client.java().ok_or("missing Java client")?.close();
    client.close().await;
    world.level.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn chest_lid_vibrates_only_for_first_and_last_non_spectator() -> Result<()> {
    use sculith_inventory::generic_container_screen_handler::create_generic_9x3;
    use sculith_inventory::screen_handler::ScreenHandler;
    use sculith_util::GameMode;

    let root = tempfile::tempdir()?;
    crate::content::install_for_test(&root)?;
    let (_server, world, [bedrock, java], client) = mixed_content_session(&root, "all").await;
    let pos = BlockPos::new(5, 100, 12);
    let target = pos.add(4, 0, 0);
    place_sensor(&world, pos);
    world.set_block_state(
        &target,
        Block::CHEST.default_state.id,
        BlockFlags::FORCE_STATE,
    );
    let chest = world.get_block_entity(&target).ok_or("missing chest")?;
    let slots = chest.clone().get_inventory().ok_or("missing chest slots")?;
    let advance = |phase, power, frequency| -> Result<()> {
        chest.tick(&world);
        tick(&world, pos, 4)?;
        assert_output(&world, pos, phase, power, frequency);
        tick(&world, pos, 40)
    };

    java.gamemode.store(GameMode::Spectator);
    let mut observer = create_generic_9x3(1, &java.inventory, slots.clone(), java.as_ref());
    advance(SculkSensorPhase::Inactive, 0, 0)?;
    java.gamemode.store(GameMode::Survival);
    observer.on_closed(java.as_ref());
    bedrock.gamemode.store(GameMode::Survival);
    let mut first = create_generic_9x3(1, &bedrock.inventory, slots.clone(), bedrock.as_ref());
    advance(SculkSensorPhase::Active, 8, 10)?;
    let mut second = create_generic_9x3(2, &java.inventory, slots, java.as_ref());
    advance(SculkSensorPhase::Inactive, 0, 0)?;
    first.on_closed(bedrock.as_ref());
    advance(SculkSensorPhase::Inactive, 0, 0)?;

    java.gamemode.store(GameMode::Spectator);
    second.on_closed(java.as_ref());
    advance(SculkSensorPhase::Active, 8, 9)?;

    world.players.store(Arc::default());
    java.client.java().ok_or("missing Java client")?.close();
    client.close().await;
    world.level.shutdown().await;
    Ok(())
}

fn place_shrieker(world: &Arc<World>, pos: BlockPos) {
    load_receiver_area(world, pos);
    let mut props = sculith_data::block_properties::SculkShriekerLikeProperties::default(
        &Block::SCULK_SHRIEKER,
    );
    props.can_summon = true;
    world.set_block_state(
        &pos,
        props.to_state_id(&Block::SCULK_SHRIEKER),
        BlockFlags::FORCE_STATE,
    );
}

fn shrieking(world: &World, pos: BlockPos) -> bool {
    sculith_data::block_properties::SculkShriekerLikeProperties::from_state_id(
        world.get_block_state(&pos).id,
    )
    .shrieking
}

fn tick_receivers(
    world: &Arc<World>,
    origin: BlockPos,
    receivers: &[BlockPos],
    count: u8,
) -> Result<()> {
    for _ in 0..count {
        tick(world, origin, 1)?;
        for pos in receivers {
            world
                .get_block_entity(pos)
                .ok_or("missing receiver")?
                .tick(world);
        }
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn player_steps_reach_shriekers_after_both_delays_and_reload() -> Result<()> {
    use crate::block::entities::sculk_shrieker::SculkShriekerBlockEntity;
    use sculith_nbt::compound::NbtCompound;

    for use_java in [false, true] {
        let root = tempfile::tempdir()?;
        crate::content::install_for_test(&root)?;
        let (_server, world, [bedrock, java], client) = mixed_content_session(&root, "all").await;
        world.set_difficulty(sculith_util::Difficulty::Normal);
        let player = if use_java { &java } else { &bedrock };
        let sensor = BlockPos::new(5, 100, 5);
        let origin = sensor.add(-4, 0, 0);
        let edge = sensor.add(8, 0, 0);
        let outside = sensor.add(9, 0, 0);
        let blocked = sensor.add(0, 0, 4);
        let receivers = [edge, outside, blocked];
        place_sensor(&world, sensor);
        for pos in receivers {
            place_shrieker(&world, pos);
        }
        world.set_block_state(
            &sensor.add(0, 0, 2),
            Block::WHITE_WOOL.default_state.id,
            BlockFlags::FORCE_STATE,
        );
        player.get_entity().set_pos(origin.to_centered_f64());
        world.emit_game_event_with_context(
            GameEvent::Step.name(),
            origin.to_centered_f64(),
            &GameEventContext {
                source_entity: Some(player.as_ref()),
            },
        );
        tick_receivers(&world, sensor, &receivers, 2)?;
        let mut first = NbtCompound::new();
        world
            .get_block_entity(&sensor)
            .ok_or("first leg missing")?
            .write_nbt(&mut first);
        world.add_block_entity(Arc::new(SculkSensorBlockEntity::from_nbt(&first, sensor)));
        tick_receivers(&world, sensor, &receivers, 2)?;
        assert_output(&world, sensor, SculkSensorPhase::Active, 8, 1);
        assert!(!shrieking(&world, edge));
        tick_receivers(&world, sensor, &receivers, 3)?;
        let mut second = NbtCompound::new();
        world
            .get_block_entity(&edge)
            .ok_or("second leg missing")?
            .write_nbt(&mut second);
        let pending = second.get_compound("listener").ok_or("missing click")?;
        assert_eq!(pending.get_int("event_delay"), Some(5));
        assert_eq!(
            pending
                .get_compound("event")
                .and_then(|event| event.get_uuid("source")),
            Some(player.get_entity().entity_uuid)
        );
        world.add_block_entity(Arc::new(SculkShriekerBlockEntity::from_nbt(&second, edge)));
        tick_receivers(&world, sensor, &receivers, 4)?;
        assert!(!shrieking(&world, edge));
        tick_receivers(&world, sensor, &receivers, 1)?;
        assert!(shrieking(&world, edge));
        assert!(!shrieking(&world, outside));
        assert!(!shrieking(&world, blocked));
        let tracker = player
            .warden_spawn_tracker
            .try_lock()
            .map_err(|_| "busy tracker")?
            .to_nbt();
        assert_eq!(tracker.get_int("warning_level"), Some(1));
        tick_receivers(&world, sensor, &receivers, 89)?;
        assert!(shrieking(&world, edge));
        tick_receivers(&world, sensor, &receivers, 1)?;
        assert!(!shrieking(&world, edge));

        world.players.store(Arc::default());
        java.client.java().ok_or("missing Java session")?.close();
        client.close().await;
        world.level.shutdown().await;
    }
    Ok(())
}

#[tokio::test]
async fn resonance_relays_frequency_from_the_amethyst_not_the_sensor() -> Result<()> {
    for (material, relay) in [(&Block::STONE, false), (&Block::AMETHYST_BLOCK, true)] {
        let root = tempfile::tempdir()?;
        let world = test_world(&root);
        let first = BlockPos::new(12, 100, 5);
        let second = first.add(7, 0, 0);
        let shrieker = first.add(0, 0, 3);
        place_sensor(&world, first);
        place_sensor(&world, second);
        place_shrieker(&world, shrieker);
        world.set_block_state(
            &first.east(),
            material.default_state.id,
            BlockFlags::FORCE_STATE,
        );
        // 11 blocks from the second sensor, outside its own listening radius.
        world.emit_game_event(
            GameEvent::Step.name(),
            first.add(-4, 0, 0).to_centered_f64(),
        );
        tick_receivers(&world, first, &[second, shrieker], 9)?;
        assert_output(&world, first, SculkSensorPhase::Active, 8, 1);
        assert_output(&world, second, SculkSensorPhase::Inactive, 0, 0);
        tick_receivers(&world, first, &[second, shrieker], 1)?;
        if relay {
            assert_output(&world, second, SculkSensorPhase::Active, 4, 1);
        } else {
            assert_output(&world, second, SculkSensorPhase::Inactive, 0, 0);
        }
        assert!(!shrieking(&world, shrieker));
        world.level.shutdown().await;
    }
    Ok(())
}

#[test]
fn resonance_preserves_every_frequency_and_uses_the_note_scale() {
    for (index, &(event, note)) in RESONANCE.iter().enumerate() {
        assert_eq!(usize::from(event.vibration_frequency()), index + 1);
        assert!((0.5..=2.0).contains(&NoteBlock::get_note_pitch(note)));
    }
}

#[tokio::test]
async fn an_isolated_force_ticket_only_releases_its_own_receiver() -> Result<()> {
    let root = tempfile::tempdir()?;
    let world = test_world(&root);
    let pos = BlockPos::new(5, 100, 5);
    place_sensor(&world, pos);
    world.set_force_loaded_chunks([Vector2::new(1, 0)], true);
    world.level.loaded_chunks.remove(&Vector2::new(-1, 1));
    world.emit_game_event(GameEvent::Step.name(), pos.add(4, 0, 0).to_centered_f64());
    tick(&world, pos, 5)?;
    assert_output(&world, pos, SculkSensorPhase::Inactive, 0, 0);
    world.set_force_loaded_chunks([pos.chunk_position()], true);
    tick(&world, pos, 1)?;
    assert_output(&world, pos, SculkSensorPhase::Active, 8, 1);
    world.level.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn waiting_vibration_survives_inactive_then_unloaded_neighbour() -> Result<()> {
    use sculith_nbt::compound::NbtCompound;

    let root = tempfile::tempdir()?;
    let world = test_world(&root);
    let pos = BlockPos::new(5, 100, 5);
    let edge = Vector2::new(-1, 1);
    place_sensor(&world, pos);
    let set_active = |enabled| -> Result<()> {
        let mut active = world.active_chunks.write().map_err(|_| "busy chunk set")?;
        let set = Arc::make_mut(&mut *active);
        if enabled {
            set.insert(edge);
        } else {
            set.remove(&edge);
        }
        Ok(())
    };
    set_active(false)?;
    world.emit_game_event(GameEvent::Step.name(), pos.add(4, 0, 0).to_centered_f64());
    tick(&world, pos, 7)?;
    assert_output(&world, pos, SculkSensorPhase::Inactive, 0, 0);
    let mut saved = NbtCompound::new();
    world
        .get_block_entity(&pos)
        .ok_or("missing waiting sensor")?
        .write_nbt(&mut saved);
    assert_eq!(
        saved
            .get_compound("listener")
            .and_then(|v| v.get_int("event_delay")),
        Some(0)
    );
    world.add_block_entity(Arc::new(SculkSensorBlockEntity::from_nbt(&saved, pos)));
    world.level.loaded_chunks.remove(&edge);
    set_active(true)?;
    tick(&world, pos, 2)?;
    assert_output(&world, pos, SculkSensorPhase::Inactive, 0, 0);
    world
        .level
        .loaded_chunks
        .insert(edge, ChunkData::empty_sync(edge.x, edge.y));
    tick(&world, pos, 1)?;
    assert_output(&world, pos, SculkSensorPhase::Active, 8, 1);
    world.level.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn projectile_impact_retains_its_shooter_but_not_across_departure() -> Result<()> {
    use crate::entity::{Entity, projectile::snowball::SnowballEntity};
    use sculith_nbt::compound::NbtCompound;

    for stay in [true, false] {
        let root = tempfile::tempdir()?;
        crate::content::install_for_test(&root)?;
        let (_server, world, [bedrock, java], client) = mixed_content_session(&root, "all").await;
        let sensor = BlockPos::new(6, 100, 6);
        let target = sensor.add(4, 0, 0);
        let hit = sensor.add(-3, 0, 0).to_centered_f64();
        place_sensor(&world, sensor);
        place_shrieker(&world, target);
        let shooter = bedrock.get_entity();
        {
            let ball = SnowballEntity::new_shot(
                Entity::new(world.clone(), hit, &EntityType::SNOWBALL),
                shooter,
            );
            world.emit_game_event_with_context(
                GameEvent::ProjectileLand.name(),
                hit,
                &GameEventContext {
                    source_entity: Some(&ball),
                },
            )
        };
        let mut data = NbtCompound::new();
        world
            .get_block_entity(&sensor)
            .ok_or("missing sensor")?
            .write_nbt(&mut data);
        let pending = data
            .get_compound("listener")
            .and_then(|info| info.get_compound("selector"))
            .and_then(|selection| selection.get_compound("event"))
            .ok_or("missing impact")?;
        assert_eq!(
            pending.get_uuid("projectile_owner"),
            Some(shooter.entity_uuid)
        );
        world.add_block_entity(Arc::new(SculkSensorBlockEntity::from_nbt(&data, sensor)));
        tick_receivers(&world, sensor, &[target], 3)?;
        assert_output(&world, sensor, SculkSensorPhase::Active, 10, 2);
        if !stay {
            world.players.store(Arc::default());
        }
        tick_receivers(&world, sensor, &[target], 4)?;
        assert_eq!(shrieking(&world, target), stay);
        world.players.store(Arc::default());
        java.client.java().ok_or("missing Java session")?.close();
        client.close().await;
        world.level.shutdown().await;
    }
    Ok(())
}
