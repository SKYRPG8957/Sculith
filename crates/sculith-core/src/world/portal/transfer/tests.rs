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

const START: BlockPos = BlockPos::new(24, 80, 24);
const EXIT: BlockPos = BlockPos::new(3, 80, 3);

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

async fn watch(world: &Arc<World>, pos: Vector2<i32>) {
    world.level.mark_chunks_as_newly_watched(&[pos]);
    let chunk = world.level.get_entity_chunk(pos).await;
    world.queue_entity_chunk_changes([pos]);
    world.apply_entity_chunk_changes();
    assert!(chunk.live.load(Relaxed));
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
async fn nested_portal_riders_move_once_and_reload_only_at_the_exit() -> TestResult {
    use crate::entity::EntityBase;

    let root = tempfile::tempdir()?;
    crate::content::install_for_test(&root)?;
    let (server, home, nether) = session(&root).await?;
    preload(&home, START);
    preload(&nether, EXIT);
    NetherPortal::build_portal_frame(&home, START, HorizontalAxis::X, false);
    NetherPortal::build_portal_frame(&nether, EXIT, HorizontalAxis::Z, false);
    watch(&home, START.chunk_position()).await;
    watch(&nether, EXIT.chunk_position()).await;
    let actors = chain(&home);
    let ids = actors.each_ref().map(|actor| actor.get_entity().entity_uuid);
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
    watch(&home, START.chunk_position()).await;
    watch(&nether, EXIT.chunk_position()).await;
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
    watch(&nether, EXIT.chunk_position()).await;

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
    let ids = actors.each_ref().map(|actor| actor.get_entity().entity_uuid);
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
    watch(&nether, EXIT.chunk_position()).await;
    assert_tree(&nether, ids)?;
    home.shutdown().await;
    nether.shutdown().await;
    Ok(())
}
