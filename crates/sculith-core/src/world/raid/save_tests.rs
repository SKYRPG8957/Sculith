use super::{BlockPos, Difficulty, Raid, Raids, World};
use crate::{
    entity::{ai::test_support::world, r#type::from_type},
    net::bedrock::mixed_content_session,
};
use sculith_data::{damage::DamageType, entity::EntityType};
use std::{
    fs,
    sync::{Arc, MutexGuard, PoisonError},
};
use uuid::Uuid;

type TestResult = Result<(), Box<dyn std::error::Error>>;
const FILE: &str = ".sculith-raids.json";
const CENTER: BlockPos = BlockPos::new(263, 95, 5);

fn state(world: &World) -> MutexGuard<'_, Raids> {
    world.raids.lock().unwrap_or_else(PoisonError::into_inner)
}

async fn watch(world: &Arc<World>) {
    let pos = CENTER.chunk_position();
    assert!(world.level.get_entity_chunk(pos).await.is_ok());
    world.level.mark_chunks_as_newly_watched(&[pos]);
    world.queue_entity_chunk_changes([pos]);
    world.apply_entity_chunk_changes();
}

// The last captain in a bonus wave. Use a real chunk record, not a second copy
// of the mob in the raid file.
fn start(world: &Arc<World>, captain: Uuid, hero: Uuid) -> Result<Uuid, &'static str> {
    let mut raid = Raid::new(7, CENTER, Difficulty::Easy);
    raid.set_raid_omen_level(3);
    raid.started = true;
    raid.groups_spawned = 4;
    raid.raid_cooldown_ticks = 0;
    raid.ticks_active = 93;
    raid.add_hero_of_the_village(hero);
    raid.players_in_raid.insert(hero);
    let actor = from_type(&EntityType::PILLAGER, CENTER.to_f64(), world, captain);
    actor
        .get_mob()
        .and_then(|mob| mob.as_raider())
        .ok_or("missing raider")?
        .set_patrol_leader(true);
    raid.join_raid(4, captain, &actor);
    raid.group_to_leader_map.insert(4, captain);
    assert!(world.spawn_entity(actor));
    let bar = raid.bossbar.uuid;
    let mut raids = state(world);
    raids.next_id = 11;
    raids.raid_map.insert(7, raid);
    Ok(bar)
}

async fn leave_and_return(arena: &Arc<World>, captain: Uuid) {
    let pos = CENTER.chunk_position();
    arena.queue_entity_chunk_changes(arena.level.mark_chunks_as_not_watched([pos]));
    arena.apply_entity_chunk_changes();
    assert!(arena.get_entity_by_uuid(captain).is_none());
    for _ in 0..80 {
        Raids::tick_world(arena);
    }
    assert!(
        state(arena)
            .get(7)
            .is_some_and(|raid| !raid.is_over() && raid.get_total_raiders_alive() == 1)
    );
    watch(arena).await;
    for _ in 0..20 {
        Raids::tick_world(arena);
    }
}

#[tokio::test]
async fn raid_rejoins_the_saved_wave_only_after_its_chunk_activates() -> TestResult {
    let root = tempfile::tempdir()?;
    let captain = Uuid::new_v4();
    let hero = Uuid::new_v4();
    let arena = world(&root);
    let file = arena.level.level_folder.dim_folder.join(FILE);
    watch(&arena).await;
    let bar = start(&arena, captain, hero)?;
    arena.save().await?;
    assert!(file.is_file());
    state(&arena).get_mut(7).ok_or("missing raid")?.ticks_active += 1;
    arena.shutdown().await;
    drop(arena);

    let arena = world(&root);
    for _ in 0..100 {
        Raids::tick_world(&arena);
    }
    {
        let active = state(&arena);
        let raid = active.get(7).ok_or("lost active raid")?;
        assert_eq!(active.next_id, 11);
        assert_eq!(raid.center, CENTER);
        assert_eq!(raid.ticks_active, 94);
        assert_eq!(
            (raid.raid_omen_level, raid.groups_spawned, raid.num_groups),
            (3, 4, 3)
        );
        assert_eq!(raid.group_to_leader_map.get(&4), Some(&captain));
        assert_eq!(raid.get_total_raiders_alive(), 1);
        assert!(raid.heroes_of_the_village.contains(&hero));
        assert!(raid.players_in_raid.is_empty());
        assert_ne!(raid.bossbar.uuid, bar);
        assert!(!raid.is_over());
    };
    assert!(arena.get_entity_by_uuid(captain).is_none());
    watch(&arena).await;
    for _ in 0..40 {
        Raids::tick_world(&arena);
    }
    let actor = arena
        .get_entity_by_uuid(captain)
        .ok_or("lost saved captain")?;
    let raider = actor
        .get_mob()
        .and_then(|mob| mob.as_raider())
        .ok_or("wrong mob")?;
    assert!(raider.is_captain());
    assert_eq!(raider.get_raider_data().raid_id.load(), Some(7));
    assert_eq!(raider.get_wave(), 4);
    assert_eq!(arena.entities.load().len(), 1);
    assert!(
        state(&arena)
            .get(7)
            .is_some_and(|raid| raid.ticks_active > 94)
    );
    drop(actor);
    leave_and_return(&arena, captain).await;
    let actor = arena
        .get_entity_by_uuid(captain)
        .ok_or("captain missing on return")?;
    actor
        .get_living_entity()
        .ok_or("missing living actor")?
        .on_death(DamageType::ARROW, None, None);
    for _ in 0..46 {
        Raids::tick_world(&arena);
    }
    assert!(state(&arena).get(7).is_some_and(Raid::is_victory));
    drop(actor);
    arena.shutdown().await;
    drop(arena);

    let arena = world(&root);
    assert!(state(&arena).get(7).is_some_and(Raid::is_victory));
    for _ in 0..600 {
        Raids::tick_world(&arena);
    }
    assert!(state(&arena).raid_map.is_empty());
    arena.shutdown().await;
    drop(arena);
    let arena = world(&root);
    assert!(state(&arena).raid_map.is_empty());
    assert_eq!(
        state(&arena).create_or_extend_raid(CENTER, &arena),
        Some(12)
    );
    arena.level.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn raid_countdown_belongs_to_one_world_and_waits_for_the_village() -> TestResult {
    let root = tempfile::tempdir()?;
    let other = tempfile::tempdir()?;
    let a = world(&root);
    let b = world(&other);
    assert_eq!(state(&a).create_or_extend_raid(CENTER, &a), Some(1));
    {
        let mut active = state(&a);
        let raid = active.get_mut(1).ok_or("missing raid")?;
        raid.raid_cooldown_ticks = 17;
        raid.wave_spawn_pos = Some(CENTER);
    };
    a.shutdown().await;
    b.shutdown().await;
    assert!(!b.level.level_folder.dim_folder.join(FILE).exists());
    drop((a, b));
    let a = world(&root);
    let b = world(&other);
    for _ in 0..45 {
        Raids::tick_world(&a);
    }
    assert!(a.entities.load().is_empty());
    assert!(state(&b).raid_map.is_empty());
    {
        let active = state(&a);
        let raid = active.get(1).ok_or("lost countdown")?;
        assert_eq!(raid.raid_cooldown_ticks, 17);
        assert_eq!(raid.wave_spawn_pos, Some(CENTER));
    };
    watch(&a).await;
    for _ in 0..40 {
        Raids::tick_world(&a);
    }
    assert!(
        state(&a)
            .get(1)
            .is_some_and(|raid| raid.groups_spawned == 1 && raid.get_total_raiders_alive() > 0)
    );
    a.shutdown().await;
    b.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn raid_save_fails_closed_and_never_replaces_a_broken_or_newer_file() -> TestResult {
    let root = tempfile::tempdir()?;
    let arena = world(&root);
    let file = arena.level.level_folder.dim_folder.join(FILE);
    assert_eq!(state(&arena).create_or_extend_raid(CENTER, &arena), Some(1));
    arena.save().await?;
    let good = fs::read(&file)?;
    // A callback can request a save while the tick owns the authoritative map.
    let live = {
        let mut slot = state(&arena);
        slot.deferred_deaths = Some(Vec::new());
        std::mem::take(&mut slot.raid_map)
    };
    assert!(arena.save().await.is_err());
    assert_eq!(fs::read(&file)?, good);
    {
        let mut slot = state(&arena);
        slot.deferred_deaths = None;
        slot.raid_map = live;
    };
    let tmp = file.with_extension("tmp");
    fs::create_dir(&tmp)?;
    state(&arena)
        .get_mut(1)
        .ok_or("missing raid")?
        .raid_cooldown_ticks = 139;
    assert!(arena.save().await.is_err());
    assert_eq!(fs::read(&file)?, good);
    fs::remove_dir(&tmp)?;
    arena.save().await?;
    assert_ne!(fs::read(&file)?, good);
    let mut future: serde_json::Value = serde_json::from_slice(&good)?;
    future["version"] = 2.into();
    let future = serde_json::to_vec(&future)?;
    fs::write(&file, &future)?;
    assert!(arena.save().await.is_err());
    arena.shutdown().await;
    drop(arena);
    assert_eq!(fs::read(&file)?, future);
    for bytes in [future, b"{".to_vec()] {
        fs::write(&file, &bytes)?;
        let arena = world(&root);
        assert!(state(&arena).raid_map.is_empty());
        assert_eq!(state(&arena).create_or_extend_raid(CENTER, &arena), None);
        arena.shutdown().await;
        assert_eq!(fs::read(&file)?, bytes);
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn raid_partial_pack_parks_only_saved_members_until_the_pack_returns() -> TestResult {
    let dir = tempfile::tempdir()?;
    crate::content::install_for_test(&dir)?;
    let captain = Uuid::new_v4();
    let other = Uuid::new_v4();
    let file = {
        let (server, arena, _, client) = mixed_content_session(&dir, "raids").await;
        let path = arena.level.level_folder.dim_folder.join(FILE);
        watch(&arena).await;
        start(&arena, captain, Uuid::new_v4())?;
        // A legacy mob with a stale RaidId is not a member of the saved wave.
        let actor = from_type(&EntityType::PILLAGER, CENTER.to_f64(), &arena, other);
        let raider = actor
            .get_mob()
            .and_then(|mob| mob.as_raider())
            .ok_or("not a raider")?;
        raider.get_raider_data().raid_id.store(Some(7));
        raider.set_wave(4);
        assert!(arena.spawn_entity(actor));
        arena.save().await?;
        arena.players.store(Arc::default());
        client.close().await;
        server.shutdown().await;
        path
    };
    let saved = fs::read(&file)?;
    for modules in ["mob_pillager", "raids"] {
        let (server, arena, _, client) = mixed_content_session(&dir, modules).await;
        watch(&arena).await;
        assert!(arena.get_entity_by_uuid(other).is_some());
        assert_eq!(
            arena.get_entity_by_uuid(captain).is_some(),
            modules == "raids"
        );
        assert_eq!(state(&arena).get(7).is_some(), modules == "raids");
        arena.save().await?;
        arena.players.store(Arc::default());
        client.close().await;
        server.shutdown().await;
        if modules == "mob_pillager" {
            assert_eq!(fs::read(&file)?, saved);
        }
    }
    Ok(())
}
