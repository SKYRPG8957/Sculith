use super::{DEATH_TIMER_MAX, EnderDragonEntity, EnderDragonPhase};
use crate::{
    data::VanillaData,
    entity::{Entity, EntityBase},
    server::Server,
    world::World,
};
use sculith_config::{
    AdvancedConfiguration, BasicConfiguration, telemetry::TelemetryConfig, world::WorldPreset,
};
use sculith_data::{Block, dimension::Dimension, entity::EntityType};
use sculith_nbt::compound::NbtCompound;
use sculith_util::math::{position::BlockPos, vector2::Vector2, vector3::Vector3};
use sculith_world::{chunk::ChunkData, world::BlockFlags};
use std::sync::Arc;
type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

const CENTER: BlockPos = BlockPos::new(0, 65, 0);
const EXIT: BlockPos = BlockPos::new(1, 65, 0);
const EGG: BlockPos = BlockPos::new(0, 69, 0);

pub(super) async fn end(directory: &tempfile::TempDir) -> TestResult<(Arc<Server>, Arc<World>)> {
    crate::content::install_for_test(directory)?;
    let basic = BasicConfiguration {
        default_level_name: directory
            .path()
            .join("world")
            .to_string_lossy()
            .into_owned(),
        packs_directory: directory.path().join("packs"),
        vanilla_modules: "all".into(),
        allow_end: true,
        allow_nether: false,
        ..Default::default()
    };
    let mut cfg = AdvancedConfiguration::default();
    cfg.networking.bedrock.enabled = false;
    cfg.world.generator = WorldPreset::Flat;
    let server = Server::new(
        basic,
        cfg,
        TelemetryConfig::default(),
        VanillaData::default(),
        Vec::new(),
    )
    .await?;
    let world = server
        .worlds
        .load()
        .iter()
        .find(|w| w.dimension == Dimension::THE_END)
        .cloned()
        .ok_or("no End world")?;
    for x in [-1, 0, 5, 6] {
        for z in -1..=0 {
            world
                .level
                .loaded_chunks
                .entry(Vector2::new(x, z))
                .or_insert_with(|| {
                    let mut chunk = ChunkData::empty(x, z);
                    chunk.section.min_y = world.min_y;
                    Arc::new(chunk)
                });
        }
    }
    Ok((server, world))
}

fn kill_at_podium(world: &Arc<World>) -> TestResult<Arc<EnderDragonEntity>> {
    let dragon = EnderDragonEntity::new(Entity::new(
        world.clone(),
        Vector3::new(0.5, 70.0, 0.5),
        &EntityType::ENDER_DRAGON,
    ));
    assert!(world.spawn_entity(dragon.clone()));
    {
        let mut state = world
            .dragon_fight
            .as_ref()
            .ok_or("missing fight")?
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.needs_state_scanning = false;
        state.dragon_killed = false;
        state.dragon_uuid = Some(dragon.get_entity().entity_uuid);
        state.gateways = vec![0];
        state.exit_portal_location = Some(CENTER);
        state.spawn_exit_portal(world, false);
    };
    dragon.set_fight_origin(CENTER);
    assert_eq!(world.get_block(&EXIT), &Block::AIR);
    dragon.kill(dragon.as_ref());
    let phase = *dragon
        .phase
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    assert_eq!(phase, EnderDragonPhase::Dying);
    Ok(dragon)
}

fn experience(world: &World) -> u32 {
    let mut total = 0;
    for entity in world.entities.load().iter() {
        if entity.get_entity().entity_type == &EntityType::EXPERIENCE_ORB {
            let mut nbt = NbtCompound::new();
            entity.write_custom_nbt(&mut nbt);
            total += nbt.get_short("Value").unwrap_or_default() as u32;
        }
    }
    total
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn death_completes_both_fights_with_one_egg_and_exact_xp() -> TestResult {
    let folder = tempfile::tempdir()?;
    let (server, world) = end(&folder).await?;
    for (first, total) in [(true, 12_000u32), (false, 500)] {
        let before = experience(&world);
        let dragon = kill_at_podium(&world)?;
        for tick in 1..DEATH_TIMER_MAX {
            dragon.tick(dragon.as_ref(), &server);
            assert!(
                !dragon.get_entity().is_removed(),
                "discarded on tick {tick}"
            );
            if tick == 150 {
                assert_eq!(experience(&world), before);
            }
        }
        assert_eq!(world.get_block(&EXIT), &Block::AIR);
        assert_eq!(experience(&world), before + total * 72 / 100);
        dragon.tick(dragon.as_ref(), &server);
        assert!(dragon.get_entity().is_removed());
        assert_eq!(experience(&world), before + total);
        assert_eq!(world.get_block(&EXIT), &Block::END_PORTAL);
        assert_eq!(
            world.get_block(&BlockPos::new(96, 75, 0)),
            &Block::END_GATEWAY
        );
        assert_eq!(world.get_block(&EGG) == &Block::DRAGON_EGG, first);
        if first {
            world.set_block_state(
                &EGG,
                Block::AIR.default_state.id,
                BlockFlags::NOTIFY_LISTENERS,
            );
        }
        dragon.tick(dragon.as_ref(), &server);
        assert_eq!(experience(&world), before + total);
    }
    server.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn parked_death_reopens_at_tick_160_and_finishes_the_first_fight_once() -> TestResult {
    async fn watch_podium(world: &Arc<World>) {
        let pos = CENTER.chunk_position();
        assert!(world.level.get_entity_chunk(pos).await.is_ok());
        world.level.mark_chunks_as_newly_watched(&[pos]);
        world.queue_entity_chunk_changes([pos]);
        world.apply_entity_chunk_changes();
    }

    let folder = tempfile::tempdir()?;
    let id = {
        let (server, world) = end(&folder).await?;
        watch_podium(&world).await;
        let dragon = kill_at_podium(&world)?;
        let id = dragon.get_entity().entity_uuid;
        for _ in 0..160 {
            dragon.tick(dragon.as_ref(), &server);
        }
        // Two payments, on ticks 155 and 160, are already in the same chunk.
        assert_eq!(experience(&world), 1_920);
        let pos = CENTER.chunk_position();
        let retired = world.level.mark_chunks_as_not_watched([pos]);
        world.queue_entity_chunk_changes(retired);
        world.apply_entity_chunk_changes();
        assert!(world.get_entity_by_uuid(id).is_none());
        assert_eq!(experience(&world), 0);
        server.shutdown().await;
        id
    };

    let (server, world) = end(&folder).await?;
    watch_podium(&world).await;
    let actor = world.get_entity_by_uuid(id).ok_or("missing boss")?;
    let dragon = actor
        .cast_any()
        .downcast_ref::<EnderDragonEntity>()
        .ok_or("wrong actor")?;
    assert!(dragon.is_dying());
    assert!(dragon.flight_target().is_none());
    assert_eq!(experience(&world), 1_920);
    for _ in 161..DEATH_TIMER_MAX {
        dragon.tick(dragon, &server);
    }
    assert!(!dragon.get_entity().is_removed());
    assert_eq!(experience(&world), 8_640);
    assert_eq!(world.get_block(&EXIT), &Block::AIR);
    dragon.tick(dragon, &server);
    assert!(dragon.get_entity().is_removed());
    assert_eq!(experience(&world), 12_000);
    assert_eq!(world.get_block(&EGG), &Block::DRAGON_EGG);
    assert_eq!(world.get_block(&EXIT), &Block::END_PORTAL);
    assert_eq!(
        world.get_block(&BlockPos::new(96, 75, 0)),
        &Block::END_GATEWAY
    );
    world.set_block_state(
        &EGG,
        Block::AIR.default_state.id,
        BlockFlags::NOTIFY_LISTENERS,
    );
    dragon.tick(dragon, &server);
    assert_eq!(world.get_block(&EGG), &Block::AIR);
    assert_eq!(experience(&world), 12_000);
    server.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn living_dragons_expose_and_restore_java_phases_without_replaying_death() -> TestResult {
    let folder = tempfile::tempdir()?;
    let (server, world) = end(&folder).await?;
    let fresh = || {
        EnderDragonEntity::new(Entity::new(
            world.clone(),
            CENTER.to_f64(),
            &EntityType::ENDER_DRAGON,
        ))
    };
    for id in [0, 1, 2, 3, 4, 5, 6, 7, 8, 10] {
        let dragon = fresh();
        let mut input = NbtCompound::new();
        input.put_float("Health", 200.0);
        input.put_int("DragonPhase", id);
        dragon.read_nbt_non_mut(&input);
        assert_eq!(dragon.current_phase().network_id(), id);
        let mut record = NbtCompound::new();
        dragon.write_nbt(&mut record);
        assert_eq!(record.get_int("DragonPhase"), Some(id));
        assert_eq!(record.get_int("DragonDeathTime"), None);
        let restored = fresh();
        restored.read_nbt_non_mut(&record);
        assert_eq!(restored.current_phase(), dragon.current_phase());
    }
    for id in [-1, 9, 11, i32::MAX] {
        let mut input = NbtCompound::new();
        input.put_float("Health", 120.0);
        input.put_int("DragonPhase", id);
        let dragon = fresh();
        dragon.read_nbt_non_mut(&input);
        assert_eq!(dragon.current_phase(), EnderDragonPhase::Circling);
    }
    server.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn death_saves_preserve_the_approach_and_respect_restored_health() -> TestResult {
    let folder = tempfile::tempdir()?;
    let (server, world) = end(&folder).await?;
    let dragon = kill_at_podium(&world)?;
    dragon.get_entity().set_pos(Vector3::new(8.5, 100.0, 8.5));
    dragon.tick(dragon.as_ref(), &server);
    let goal = dragon.flight_target().ok_or("no approach")?;
    let mut record = NbtCompound::new();
    dragon.write_nbt(&mut record);
    assert_eq!(record.get_int("DragonPhase"), Some(9));
    assert_eq!(record.get_int("DragonDeathTime"), Some(1));
    let restore = |nbt: &NbtCompound| {
        let base = Entity::new(world.clone(), CENTER.to_f64(), &EntityType::ENDER_DRAGON);
        let actor = EnderDragonEntity::new(base);
        actor.read_nbt_non_mut(nbt);
        actor
    };
    let resumed = restore(&record);
    assert_eq!(resumed.flight_target(), Some(goal));
    record.put_float("Health", 120.0);
    assert!(!restore(&record).is_dying());

    let mut legacy = NbtCompound::new();
    legacy.put_float("Health", 0.0);
    let dead = restore(&legacy);
    assert!(dead.is_dying());
    let elapsed = *dead.dragon_death_time.lock().map_err(|_| "timer")?;
    assert_eq!(elapsed, DEATH_TIMER_MAX - 1);
    server.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_mob_drops_suppresses_dragon_xp_but_keeps_exit() -> TestResult {
    let folder = tempfile::tempdir()?;
    let (server, world) = end(&folder).await?;
    world.level_info.rcu(|info| {
        let mut updated = (**info).clone();
        updated.game_rules.mob_drops = false;
        updated
    });
    let dragon = kill_at_podium(&world)?;
    *dragon
        .dragon_death_time
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = 154;
    for _ in 155..=DEATH_TIMER_MAX {
        dragon.tick(dragon.as_ref(), &server);
        assert_eq!(experience(&world), 0);
    }
    assert!(dragon.get_entity().is_removed());
    assert_eq!(world.get_block(&EXIT), &Block::END_PORTAL);
    server.shutdown().await;
    Ok(())
}
