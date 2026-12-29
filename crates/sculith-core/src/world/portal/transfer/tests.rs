use super::{Actor, Arc, BlockPos, Relaxed, Server, TeleportTransition, Vector2, World};
use crate::{
    data::VanillaData,
    entity::r#type::from_type,
    world::portal::{NetherPortal, roundtrip::preload},
};
use sculith_config::{
    AdvancedConfiguration, BasicConfiguration, telemetry::TelemetryConfig, world::WorldPreset,
};
use sculith_data::{block_properties::HorizontalAxis, dimension::Dimension, entity::EntityType};
use sculith_util::math::vector3::Vector3;
use std::time::Duration;
use uuid::Uuid;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

const START: BlockPos = BlockPos::new(64, 80, 64);
const EXIT: BlockPos = BlockPos::new(8, 80, 8);

async fn session(root: &tempfile::TempDir) -> TestResult<(Arc<Server>, Arc<World>, Arc<World>)> {
    let basic = BasicConfiguration {
        vanilla_modules: "all".into(),
        packs_directory: root.path().join("packs"),
        default_level_name: root.path().join("world").to_string_lossy().into_owned(),
        allow_chat_reports: false,
        allow_nether: true,
        allow_end: false,
        ..Default::default()
    };
    let mut advanced = AdvancedConfiguration::default();
    advanced.world.generator = WorldPreset::Flat;
    advanced.networking.bedrock.online_mode = false;
    let server = Server::new(
        basic,
        advanced,
        TelemetryConfig::default(),
        VanillaData::default(),
        Vec::new(),
    )
    .await?;
    let home = server.get_world_from_dimension(&Dimension::OVERWORLD);
    let nether = server
        .find_sibling_dimension(&home, &Dimension::THE_NETHER)
        .ok_or("missing nether")?;
    server.tick_rate_manager.set_frozen(&server, true);
    server.tick_rate_manager.tick();
    Ok((server, home, nether))
}

async fn watch(world: &Arc<World>, pos: Vector2<i32>) -> TestResult {
    world.level.mark_chunks_as_newly_watched(&[pos]);
    let chunk = world.level.get_entity_chunk(pos).await?;
    world.queue_entity_chunk_changes([pos]);
    world.apply_entity_chunk_changes();
    assert!(chunk.live.load(Relaxed));
    Ok(())
}

fn chain(world: &Arc<World>) -> [Actor; 3] {
    let pos = START.0.to_f64().add_raw(0.5, 0.0, 0.5);
    let actors = [&EntityType::PIG, &EntityType::COW, &EntityType::CHICKEN]
        .map(|kind| from_type(kind, pos, world, Uuid::new_v4()));
    for actor in &actors {
        world.add_entity_silent(actor.clone());
    }
    for pair in actors.windows(2) {
        pair[0]
            .get_entity()
            .add_passenger_silently(pair[0].clone(), pair[1].clone());
    }
    actors
}

fn assert_tree(world: &World, ids: [Uuid; 3]) -> TestResult {
    let mut parent: Option<Actor> = None;
    for uuid in ids {
        let actor = world.get_entity_by_uuid(uuid).ok_or("missing traveler")?;
        let base = actor.get_entity();
        assert!(!base.is_removed());
        assert!(std::ptr::eq(base.world.load().as_ref(), world));
        assert!(world.entity_tracker.has_entity_with_id(base.entity_id));
        assert_eq!(base.chunk_pos.load(), EXIT.chunk_position());
        let vehicle = base.get_vehicle();
        assert_eq!(vehicle.is_some(), parent.is_some());
        if let Some(expected) = parent {
            assert!(Arc::ptr_eq(&vehicle.ok_or("rider detached")?, &expected));
        }
        parent = Some(actor);
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_waiting_portal_trip_stops_before_shutdown_joins_world_tasks() -> TestResult {
    use crate::world::portal::{PortalProcessor, PortalType};

    let root = tempfile::tempdir()?;
    crate::content::install_for_test(&root)?;
    let (server, home, nether) = session(&root).await?;
    preload(&home, START);
    preload(&nether, EXIT);
    let actors = chain(&home);
    let id = actors[0].get_entity().entity_id;
    let builder = nether.portal_creation.lock().await;
    let portal = PortalProcessor::new(PortalType::Nether, START, nether.clone());
    let trip = portal.travel(home.clone(), id, server.stop_token.clone());
    tokio::pin!(trip);
    assert!(futures::poll!(&mut trip).is_pending());
    server.stop();
    assert!(futures::poll!(&mut trip).is_ready());
    drop(builder);
    assert!(home.get_entity_by_id(id).is_some());
    assert!(nether.get_entity_by_id(id).is_none());
    assert!(!nether.level.is_chunk_watched(&EXIT.chunk_position()));
    tokio::time::timeout(Duration::from_secs(10), server.shutdown()).await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_portal_waits_for_its_own_nether_even_with_an_identical_default_exit() -> TestResult {
    use crate::{block::OnEntityCollisionArgs, entity::EntityBase};

    let root = tempfile::tempdir()?;
    crate::content::install_for_test(&root)?;
    let (server, home, default_nether) = session(&root).await?;
    let arena = server.try_create_world("arena".into(), Dimension::OVERWORLD)?;
    for (world, pos) in [(&arena, START), (&default_nether, EXIT)] {
        preload(world, pos);
        NetherPortal::build_portal_frame(world, pos, HorizontalAxis::X, false);
        watch(world, pos.chunk_position()).await?;
    }

    let id = Uuid::new_v4();
    let touch = START.0.to_f64().add_raw(0.5, 0.0, 0.5);
    let actor = from_type(&EntityType::PIG, touch, &arena, id);
    arena.add_entity_silent(actor.clone());
    let block = arena.get_block(&START);
    let portal = arena
        .block_registry
        .block_behaviour(block.id)
        .ok_or("missing portal behaviour")?;
    let collide = || {
        portal.on_entity_collision(OnEntityCollisionArgs {
            server: &server,
            world: &arena,
            block,
            state: arena.get_block_state(&START),
            position: &START,
            entity: actor.as_ref(),
        });
    };
    collide();
    let base = actor.get_entity();
    assert!(
        base.portal_manager
            .lock()
            .map_err(|_| "poisoned portal manager")?
            .is_none()
    );

    let destination = server.try_create_world("arena".into(), Dimension::THE_NETHER)?;
    preload(&destination, EXIT);
    NetherPortal::build_portal_frame(&destination, EXIT, HorizontalAxis::X, false);
    watch(&destination, EXIT.chunk_position()).await?;
    collide();
    base.tick(actor.as_ref(), &server);
    tokio::time::timeout(Duration::from_secs(10), async {
        while arena.get_entity_by_uuid(id).is_some() {
            tokio::task::yield_now().await;
            server.tick();
        }
    })
    .await?;
    let arrived = destination
        .get_entity_by_uuid(id)
        .ok_or("missing arrival")?;
    assert!(Arc::ptr_eq(&actor, &arrived));
    assert!(default_nether.get_entity_by_uuid(id).is_none());
    assert!(home.get_entity_by_uuid(id).is_none());
    server.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn return_search_scales_the_last_contact_before_the_next_move() -> TestResult {
    use crate::entity::EntityBase;

    let root = tempfile::tempdir()?;
    crate::content::install_for_test(&root)?;
    let (server, home, nether) = session(&root).await?;
    let entrance = BlockPos::new(0, 80, 2);
    let exit = BlockPos::new(14, 80, 15);
    preload(&home, entrance);
    preload(&home, BlockPos::new(123, 80, 132));
    preload(&nether, exit);
    NetherPortal::build_portal_frame(&home, entrance, HorizontalAxis::X, false);
    NetherPortal::build_portal_frame(&nether, exit, HorizontalAxis::X, false);
    watch(&home, entrance.chunk_position()).await?;
    let touch = Vector3::new(15.0, 80.0, 16.25);
    watch(&nether, BlockPos::floored_v(touch).chunk_position()).await?;
    let actor = from_type(&EntityType::PIG, touch, &nether, Uuid::new_v4());
    nether.add_entity_silent(actor.clone());
    let base = actor.get_entity();
    let contact = BlockPos::new(15, 80, 15);
    assert!(base.bounding_box.load().min.z < 16.0);
    base.try_use_portal(home.clone(), contact);
    // At contact the original frame is exactly 128 blocks from the
    // scaled position. The next movement pushes it out of search range.
    base.set_pos(Vector3::new(15.375, 80.0, 16.5));
    assert!(base.bounding_box.load().min.z > 16.0);
    base.tick(actor.as_ref(), &server);
    tokio::time::timeout(Duration::from_secs(10), async {
        while nether.get_entity_by_uuid(base.entity_uuid).is_some() {
            tokio::task::yield_now().await;
            server.tick();
        }
    })
    .await?;
    let returned = home
        .get_entity_by_uuid(base.entity_uuid)
        .ok_or("missing return")?;
    assert!(Arc::ptr_eq(&returned, &actor));
    let pos = base.pos.load();
    assert!((pos.x - 1.0).abs() < 1e-6, "{pos:?}");
    assert!((pos.z - 3.0).abs() < 1e-6, "{pos:?}");
    home.shutdown().await;
    nether.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nested_portal_riders_move_once_and_reload_only_at_the_exit() -> TestResult {
    use crate::entity::EntityBase;

    let root = tempfile::tempdir()?;
    crate::content::install_for_test(&root)?;
    let (server, home, nether) = session(&root).await?;
    preload(&home, START);
    preload(&nether, EXIT);
    NetherPortal::build_portal_frame(&home, START, HorizontalAxis::X, false);
    NetherPortal::build_portal_frame(&nether, EXIT, HorizontalAxis::Z, false);
    watch(&home, START.chunk_position()).await?;
    watch(&nether, EXIT.chunk_position()).await?;
    let actors = chain(&home);
    let ids = actors
        .each_ref()
        .map(|actor| actor.get_entity().entity_uuid);
    let vehicle = actors[0].get_entity();
    vehicle.store_velocity(Vector3::new(0.0, 0.0, 0.25));
    vehicle.try_use_portal(nether.clone(), START);
    vehicle.tick(actors[0].as_ref(), &server);
    tokio::time::timeout(Duration::from_secs(10), async {
        while home.get_entity_by_uuid(ids[0]).is_some() {
            tokio::task::yield_now().await;
            server.tick();
        }
    })
    .await?;
    assert_tree(&nether, ids)?;
    assert_eq!(vehicle.yaw.load(), 90.0);
    assert!((vehicle.velocity.load().x + 0.25).abs() < 1.0e-8);
    for actor in &actors {
        let base = actor.get_entity();
        assert!(!home.entity_tracker.has_entity_with_id(base.entity_id));
        assert!(home.get_entity_by_id(base.entity_id).is_none());
        assert!(base.portal_cooldown.load(Relaxed) > 0);
        let live = nether.get_entity_by_id(base.entity_id).ok_or("actor ID")?;
        assert!(Arc::ptr_eq(actor, &live));
    }
    home.shutdown().await;
    nether.shutdown().await;
    drop(server);

    let (_reopened, home, nether) = session(&root).await?;
    watch(&home, START.chunk_position()).await?;
    watch(&nether, EXIT.chunk_position()).await?;
    assert_tree(&nether, ids)?;
    for id in ids {
        assert!(home.get_entity_by_uuid(id).is_none());
    }
    home.shutdown().await;
    nether.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_busy_snapshot_defers_the_whole_tree_and_a_duplicate_rejects_it() -> TestResult {
    let root = tempfile::tempdir()?;
    crate::content::install_for_test(&root)?;
    let (server, home, nether) = session(&root).await?;
    preload(&home, START);
    preload(&nether, EXIT);
    let actors = chain(&home);
    let request = || TeleportTransition {
        new_world: nether.clone(),
        position: EXIT.0.to_f64().add_raw(0.5, 0.0, 0.5),
        yaw: Some(0.0),
        pitch: None,
    };
    request().send(home.clone(), actors[0].clone(), 0.0).await;
    let snapshot = nether.try_entity_snapshot().ok_or("busy snapshot")?;
    server.tick();
    assert!(nether.level.is_chunk_watched(&EXIT.chunk_position()));
    drop(snapshot);
    watch(&nether, EXIT.chunk_position()).await?;

    let collision = from_type(
        &EntityType::PIG,
        request().position,
        &nether,
        actors[2].get_entity().entity_uuid,
    );
    nether.add_entity_silent(collision.clone());
    server.tick();
    let duplicate = nether
        .get_entity_by_id(collision.get_entity().entity_id)
        .ok_or("duplicate was overwritten")?;
    assert!(Arc::ptr_eq(&duplicate, &collision));
    for actor in &actors {
        let base = actor.get_entity();
        assert!(home.get_entity_by_id(base.entity_id).is_some());
        assert!(home.entity_tracker.has_entity_with_id(base.entity_id));
        assert!(Arc::ptr_eq(&base.world.load(), &home));
    }
    assert!(
        nether
            .get_entity_by_id(actors[0].get_entity().entity_id)
            .is_none()
    );
    nether.remove_entity(collision.as_ref());
    request().send(home.clone(), actors[0].clone(), 0.0).await;
    server.tick();
    let ids = actors
        .each_ref()
        .map(|actor| actor.get_entity().entity_uuid);
    assert_tree(&nether, ids)?;
    let released = nether
        .level
        .mark_chunks_as_not_watched([EXIT.chunk_position()]);
    assert_eq!(released, [EXIT.chunk_position()]);
    nether.queue_entity_chunk_changes(released);
    nether.apply_entity_chunk_changes();
    for id in ids {
        assert!(nether.get_entity_by_uuid(id).is_none());
    }
    watch(&nether, EXIT.chunk_position()).await?;
    assert_tree(&nether, ids)?;
    home.shutdown().await;
    nether.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn saved_passenger_conflict_prevents_the_entire_portal_transfer() -> TestResult {
    let root = tempfile::tempdir()?;
    crate::content::install_for_test(&root)?;
    let (server, home, nether) = session(&root).await?;
    preload(&home, START);
    preload(&nether, EXIT);
    watch(&home, START.chunk_position()).await?;
    let actors = chain(&home);

    let pos = EXIT.chunk_position();
    let chunk = nether.level.get_entity_chunk(pos).await?;
    let position = EXIT.0.to_f64().add_raw(0.5, 0.0, 0.5);
    let parent_id = Uuid::new_v4();
    let parent = from_type(&EntityType::PIG, position, &nether, parent_id);
    let shared = actors[2].get_entity().entity_uuid;
    let child = from_type(&EntityType::COW, position, &nether, shared);
    parent
        .get_entity()
        .add_passenger_silently(parent.clone(), child);
    let mut record = sculith_nbt::compound::NbtCompound::new();
    parent.write_nbt(&mut record);
    chunk
        .data
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .push(record);
    assert!(!chunk.live.load(Relaxed));

    TeleportTransition {
        new_world: nether.clone(),
        position,
        yaw: None,
        pitch: None,
    }
    .send(home.clone(), actors[0].clone(), 0.0)
    .await;
    nether.level.mark_chunks_as_newly_watched(&[pos]);
    server.tick();
    server.tick();
    assert!(chunk.live.load(Relaxed));
    for actor in &actors {
        let id = actor.get_entity().entity_id;
        let original = home.get_entity_by_id(id).ok_or("missing source actor")?;
        assert!(Arc::ptr_eq(&original, actor));
        assert!(nether.get_entity_by_id(id).is_none());
    }
    let restored = nether.get_entity_by_uuid(shared).ok_or("missing rider")?;
    let mount = restored
        .get_entity()
        .get_vehicle()
        .ok_or("detached rider")?;
    assert_eq!(mount.get_entity().entity_uuid, parent_id);
    assert_eq!(restored.get_entity().entity_type, &EntityType::COW);
    let released = nether.level.mark_chunks_as_not_watched([pos]);
    assert_eq!(released, [pos]);
    nether.queue_entity_chunk_changes(released);
    home.shutdown().await;
    nether.shutdown().await;
    Ok(())
}

async fn read_java_arrival(peer: &mut tokio::io::DuplexStream) -> TestResult {
    use sculith_data::packet::CURRENT_MC_VERSION;
    use sculith_protocol::{
        MultiVersionJavaPacket, ServerPacket,
        java::{
            client::play::{CPlayerPosition, CRespawn},
            packet_decoder::TCPNetworkDecoder,
        },
    };

    let mut decoder = TCPNetworkDecoder::new(peer);
    let mut respawns = 0;
    loop {
        let packet = decoder.get_raw_packet().await?;
        if packet.id == CRespawn::to_id(CURRENT_MC_VERSION) {
            respawns += 1;
        } else if packet.id == CPlayerPosition::to_id(CURRENT_MC_VERSION) {
            let mut bytes = packet.payload.as_ref();
            let arrival = CPlayerPosition::read(&mut bytes, &CURRENT_MC_VERSION)?;
            assert!(bytes.is_empty());
            assert_eq!(respawns, 1);
            assert_eq!(arrival.position, EXIT.0.to_f64().add_raw(3.5, 0.0, 0.5));
            return Ok(());
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mixed_riders_remount_only_after_both_world_changes_commit() -> TestResult {
    mixed_portal_arrivals(true).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn delayed_portal_arrivals_refresh_both_players_at_commit() -> TestResult {
    mixed_portal_arrivals(false).await
}

async fn send_to_arena(home: &Arc<World>, arena: &Arc<World>, roots: &[Actor]) {
    for (index, root) in roots.iter().enumerate() {
        TeleportTransition {
            new_world: arena.clone(),
            position: EXIT.0.to_f64().add_raw(0.5 + 3.0 * index as f64, 0.0, 0.5),
            yaw: Some(90.0),
            pitch: None,
        }
        .send(home.clone(), root.clone(), 90.0)
        .await;
    }
}

async fn mixed_portal_arrivals(mounted: bool) -> TestResult {
    use crate::entity::EntityBase;

    let folder = tempfile::tempdir()?;
    crate::content::install_for_test(&folder)?;
    let (stream, mut peer) = tokio::io::duplex(4096);
    let (server, home, players, client) =
        crate::net::bedrock::mixed_session_with_java(&folder, "all", false, Some(stream)).await;
    let java = players[1].client.java().ok_or("missing Java")?;
    java.set_player(players[1].clone());
    let arena = server.try_create_world("arena".into(), Dimension::OVERWORLD)?;
    assert_ne!(home.uuid, arena.uuid);
    server.tick_rate_manager.set_frozen(&server, true);
    server.tick_rate_manager.tick();
    preload(&arena, EXIT);
    watch(&home, Vector2::new(0, 0)).await?;
    watch(&arena, EXIT.chunk_position()).await?;
    let roots = players.each_ref().map(|player| -> Actor {
        player.bedrock_spawned.store(true, Relaxed);
        if !mounted {
            return player.clone();
        }
        let mount = from_type(&EntityType::PIG, player.position(), &home, Uuid::new_v4());
        home.add_entity_silent(mount.clone());
        mount
            .get_entity()
            .add_passenger_silently(mount.clone(), player.clone());
        mount
    });

    send_to_arena(&home, &arena, &roots).await;
    // The original cooldown expired during travel. Queueing the transfer
    // must not refresh it in the departing world.
    for player in &players {
        assert_eq!(player.get_entity().portal_cooldown.load(Relaxed), 0);
    }
    // Even when the world is frozen, connected players can tick while
    // the other client finishes loading or a rider waits to remount.
    let mut committed = [false; 2];
    let mut advance = || {
        server.tick();
        for (seen, player) in committed.iter_mut().zip(&players) {
            if !*seen && Arc::ptr_eq(&player.world(), &arena) {
                assert_eq!(player.get_entity().portal_cooldown.load(Relaxed), 10);
                *seen = true;
            }
        }
    };
    advance();
    if mounted {
        for mount in &roots {
            assert!(Arc::ptr_eq(&mount.get_entity().world.load(), &arena));
        }
        for player in &players {
            assert!(!player.get_entity().has_vehicle());
        }
    }
    let remount = async {
        let mut ticks = tokio::time::interval(Duration::from_millis(5));
        while players.iter().any(|p| {
            !Arc::ptr_eq(&p.world(), &arena)
                || !p.has_stable_world_membership()
                || (mounted && !p.get_entity().has_vehicle())
        }) {
            ticks.tick().await;
            advance();
        }
    };
    let transfer = async { tokio::join!(remount, read_java_arrival(&mut peer)) };
    let ((), received) = tokio::time::timeout(Duration::from_secs(15), transfer).await?;
    received?;
    assert_eq!(committed, [true, true]);
    client.check_arrival_packet(&players[0], EXIT.0.to_f64().add_raw(0.5, 0.0, 0.5))?;
    for (player, root) in players.iter().zip(&roots) {
        assert!(Arc::ptr_eq(&player.world(), &arena));
        assert!(player.has_stable_world_membership());
        let entity = player.get_entity();
        if mounted {
            let seat = entity.get_vehicle().ok_or("rider detached")?;
            assert!(Arc::ptr_eq(&seat, root));
        } else {
            assert!(!entity.has_vehicle());
        }
        let id = player.get_entity().entity_id;
        assert!(home.get_player_by_id(id).is_none());
        let arrived = arena
            .get_player_by_id(id)
            .ok_or("missing destination player")?;
        assert!(Arc::ptr_eq(&arrived, player));
        if mounted {
            root.get_entity().remove_passenger_on_disconnect(id);
        }
    }
    arena.players.store(Arc::default());
    java.clear_player();
    java.close();
    client.close().await;
    home.level.shutdown().await;
    arena.level.shutdown().await;
    Ok(())
}
