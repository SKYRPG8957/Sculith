use super::{BlockPos, DragonFight, DragonRespawnStage, World};
use crate::entity::ai::test_support::world_in_dimension;
use sculith_data::dimension::Dimension;
use std::{
    fs,
    sync::{MutexGuard, PoisonError},
};
use uuid::Uuid;

type TestResult = Result<(), Box<dyn std::error::Error>>;
const FILE: &str = ".sculith-dragon-fight.json";

fn state(world: &World) -> Result<MutexGuard<'_, DragonFight>, &'static str> {
    Ok(world
        .dragon_fight
        .as_ref()
        .ok_or("End fight is missing")?
        .lock()
        .unwrap_or_else(PoisonError::into_inner))
}

#[tokio::test]
async fn end_progress_survives_save_and_shutdown_without_respawning_the_clear() -> TestResult {
    let root = tempfile::tempdir()?;
    let portal = BlockPos::new(0, 69, 0);
    let id = Uuid::new_v4();
    let arena = world_in_dimension(&root, Dimension::THE_END.clone());
    let file = arena.level.level_folder.dim_folder.join(FILE);
    let previous_bar = {
        let mut fight = state(&arena)?;
        fight.needs_state_scanning = false;
        fight.previously_killed = true;
        fight.dragon_killed = false;
        fight.dragon_uuid = Some(id);
        fight.exit_portal_location = Some(portal);
        fight.gateways = vec![2, 15, 6];
        fight.alive_crystals = 7;
        fight.skip_arena_loaded_check();
        fight.bossbar_uuid
    };
    arena.save().await?;
    assert!(file.is_file());
    let running = fs::read(&file)?;
    {
        let mut fight = state(&arena)?;
        fight.gateways.pop();
        fight.dragon_killed = true;
        fight.dragon_uuid = None;
    };
    arena.shutdown().await;
    drop(arena);
    let cleared = fs::read(&file)?;
    assert_ne!(running, cleared);
    let reopened = world_in_dimension(&root, Dimension::THE_END.clone());
    {
        let fight = state(&reopened)?;
        assert!(!fight.needs_state_scanning && fight.dragon_killed && fight.previously_killed);
        assert_eq!(fight.dragon_uuid, None);
        assert_eq!(fight.exit_portal_location, Some(portal));
        assert_eq!(fight.gateways, [2, 15]);
        assert!(!fight.skip_arena_loaded_check);
        assert_eq!(fight.alive_crystals, 0);
        assert_ne!(fight.bossbar_uuid, previous_bar);
    };
    reopened.level.shutdown().await;
    drop(reopened);
    fs::write(&file, running)?;
    let restored = world_in_dimension(&root, Dimension::THE_END.clone());
    {
        let fight = state(&restored)?;
        assert!(fight.previously_killed && !fight.dragon_killed);
        assert_eq!(fight.dragon_uuid, Some(id));
        assert_eq!(fight.gateways, [2, 15, 6]);
    };
    restored.level.shutdown().await;
    let other = world_in_dimension(&root, Dimension::OVERWORLD.clone());
    other.shutdown().await;
    assert!(!other.level.level_folder.dim_folder.join(FILE).exists());
    Ok(())
}

#[tokio::test]
async fn end_progress_keeps_four_crystals_and_does_not_restock_gateways() -> TestResult {
    let root = tempfile::tempdir()?;
    let ids: Vec<_> = (0..4).map(|_| Uuid::new_v4()).collect();
    let world = world_in_dimension(&root, Dimension::THE_END.clone());
    {
        let mut fight = state(&world)?;
        fight.needs_state_scanning = false;
        fight.previously_killed = true;
        fight.dragon_killed = true;
        fight.exit_portal_location = Some(BlockPos::new(0, 65, 0));
        fight.respawn_stage = Some(DragonRespawnStage::SummoningPillars);
        fight.respawn_time = 119;
        fight.respawn_crystals.clone_from(&ids);
        fight.remove_all_gateways();
    };
    world.shutdown().await;
    drop(world);
    let restored = world_in_dimension(&root, Dimension::THE_END.clone());
    {
        let mut fight = state(&restored)?;
        assert_eq!(
            fight.respawn_stage,
            Some(DragonRespawnStage::SummoningPillars)
        );
        assert_eq!(fight.respawn_time, 119);
        assert_eq!(fight.respawn_crystals, ids);
        assert!(fight.gateways.is_empty());
        fight.spawn_new_gateway(&restored);
        assert!(fight.gateways.is_empty());
    };
    restored.level.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn end_progress_stops_after_twenty_and_ignores_duplicate_kill_callbacks() -> TestResult {
    let root = tempfile::tempdir()?;
    let world = world_in_dimension(&root, Dimension::THE_END.clone());
    {
        let mut fight = state(&world)?;
        fight.remove_all_gateways();
        fight.spawn_new_gateway(&world);
        assert!(fight.gateways.is_empty());
        fight.dragon_killed = true;
        fight.previously_killed = true;
        fight.gateways = vec![10, 2];
        fight.set_dragon_killed(&world, Uuid::new_v4());
        assert_eq!(fight.gateways, [10, 2]);
    };
    world.level.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn end_progress_never_replaces_a_damaged_record_with_a_new_fight() -> TestResult {
    let root = tempfile::tempdir()?;
    let world = world_in_dimension(&root, Dimension::THE_END.clone());
    let file = world.level.level_folder.dim_folder.join(FILE);
    world.level.shutdown().await;
    drop(world);
    let broken = br#"{"version":1,"gateways":[3,3],"previously_killed":true}"#;
    fs::create_dir_all(file.parent().ok_or("missing parent")?)?;
    fs::write(&file, broken)?;
    let restored = world_in_dimension(&root, Dimension::THE_END.clone());
    assert!(restored.dragon_fight.is_none());
    restored.shutdown().await;
    assert_eq!(fs::read(file)?, broken);
    Ok(())
}

#[tokio::test]
async fn stale_dragon_hint_finds_the_saved_uuid_without_activating_other_actors() -> TestResult {
    use super::{ActiveDragon, chunks::DragonChunks};
    use sculith_data::entity::EntityType;
    use sculith_nbt::compound::NbtCompound;
    use sculith_util::math::{vector2::Vector2, vector3::Vector3};
    use std::time::Duration;

    let root = tempfile::tempdir()?;
    let world = world_in_dimension(&root, Dimension::THE_END.clone());
    let target = Uuid::new_v4();
    let other = Uuid::new_v4();
    for (x, id) in [(0, other), (1, target)] {
        let dragon = crate::entity::r#type::from_type(
            &EntityType::ENDER_DRAGON,
            Vector3::new(f64::from(x) * 16.0 + 0.5, 90.0, 0.5),
            &world,
            id,
        );
        let mut record = NbtCompound::new();
        dragon.write_nbt(&mut record);
        let chunk = world.level.get_entity_chunk(Vector2::new(x, 0)).await?;
        chunk.data.lock().map_err(|_| "data")?.push(record);
    }
    let active = ActiveDragon {
        uuid: target,
        center: Vector2::new(0, 0),
    };
    let mut chunks = DragonChunks::with_hint(Some(Vector2::new(-1, 0)));
    assert!(chunks.restoring(&world, &active));
    tokio::time::timeout(Duration::from_secs(10), async {
        while chunks.restoring(&world, &active) {
            world.apply_entity_chunk_changes();
            tokio::task::yield_now().await;
        }
    })
    .await?;
    assert_eq!(chunks.last, Some(Vector2::new(1, 0)));
    assert!(world.get_entity_by_uuid(target).is_some());
    assert!(world.get_entity_by_uuid(other).is_none());
    assert!(!world.level.is_chunk_watched(&active.center));
    assert!(!world.level.is_chunk_watched(&Vector2::new(-1, 0)));
    chunks.suspend();
    world.apply_entity_chunk_changes();
    world.level.shutdown().await;
    Ok(())
}
