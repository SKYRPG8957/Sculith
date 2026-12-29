//! Monster origin affects the full pack's population budget, not whether a mob
//! can despawn. Exercise the actual command and configured spawner entry points.
use super::*;
use crate::{
    block::entities::{BlockEntity, mob_spawner::MobSpawnerBlockEntity},
    command::CommandSender,
    entity::r#type::load_entity,
    net::bedrock::mixed_content_session,
};
use sculith_nbt::compound::NbtCompound;
use sculith_world::world::WorldPortalExt;

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn spawn_cube(world: &Arc<World>, pos: BlockPos, configured: bool) {
    let mut entity = NbtCompound::new();
    entity.put_string("id", "minecraft:magma_cube".into());
    if configured {
        entity.put_int("Size", 1);
    }
    let mut data = NbtCompound::new();
    data.put_compound("entity", entity);
    let mut input = NbtCompound::new();
    input.put_short("Delay", 0);
    input.put_short("SpawnRange", 0);
    input.put_short("SpawnCount", 1);
    input.put_compound("SpawnData", data);
    MobSpawnerBlockEntity::from_nbt(&input, pos).tick(world);
}

fn assert_counts(world: &World, expected: i32) {
    let state = world.spawn_state.load();
    let category = MobCategory::MONSTER.id;
    assert_eq!(state.ticking_monsters.load(Relaxed), expected);
    assert_eq!(
        state.mob_category_counts.0[category].load(Relaxed),
        expected
    );
    for player in world.players.load().iter() {
        let local = state
            .local_mob_cap_calculator
            .player_mob_counts
            .get(&player.entity_id())
            .map_or(0, |counts| counts.0[category].load(Relaxed));
        assert_eq!(local, expected);
    }
}

fn round_trip(world: &Arc<World>, expected: i32) -> TestResult {
    let mut saved = Vec::new();
    for actor in world.entities.load_full().iter() {
        let mut nbt = NbtCompound::new();
        actor.write_nbt(&mut nbt);
        assert_ne!(nbt.get_bool("PersistenceRequired"), Some(true));
        saved.push((actor.get_entity().pos.load(), nbt));
        world.remove_entity(actor.as_ref());
    }
    assert_counts(world, 0);
    assert_eq!(
        saved
            .iter()
            .filter(|(_, nbt)| nbt.get_bool("SculithNonNaturalSpawn") == Some(true))
            .count(),
        8
    );
    for (position, nbt) in saved {
        let actor = load_entity(&EntityType::MAGMA_CUBE, position, &nbt, world);
        let mob = actor.get_mob().ok_or("missing restored cube")?;
        assert_eq!(
            mob.get_mob_entity().is_non_natural_spawn(),
            nbt.get_bool("SculithNonNaturalSpawn").unwrap_or(false)
        );
        world.add_entity_silent(actor);
    }
    assert_eq!(world.entities.load().len(), 12);
    assert_counts(world, expected);
    world.update_active_chunks();
    assert_counts(world, expected);
    Ok(())
}

async fn check_sources(modules: &str, excluded: bool) -> TestResult {
    let directory = tempfile::tempdir()?;
    crate::content::install_for_test(&directory)?;
    let (server, world, [_bedrock, java], client) =
        mixed_content_session(&directory, modules).await;
    world.update_active_chunks();
    let source = CommandSender::Console.into_source(&server);
    let dispatcher = server.command_dispatcher.load_full();
    for command in [
        "summon minecraft:magma_cube 2 100 2",
        "summon minecraft:magma_cube 2 100 7 {Size:1,NoAI:1b,SculithNonNaturalSpawn:0b}",
        "execute positioned 2 100 12 summon minecraft:magma_cube run time query gametime",
    ] {
        dispatcher
            .execute_input(command, &source)
            .map_err(|error| format!("{command} failed: {error:?}"))?;
    }
    assert_eq!(world.entities.load().len(), 3);
    spawn_cube(&world, BlockPos::new(6, 96, 5), false);
    spawn_cube(&world, BlockPos::new(6, 96, 12), true);
    assert_eq!(world.entities.load().len(), 5);
    let pos = Vector3::new(13.5, 96.0, 4.5);
    let kind = &EntityType::MAGMA_CUBE;
    // Both Wasm hosts pass a fresh entity straight to this Rust plugin API.
    let custom = from_type(kind, pos, &world, Uuid::new_v4());
    assert!(world.spawn_entity(custom));
    let egg = load_entity(kind, pos, &NbtCompound::new(), &world);
    assert!(world.spawn_creature(egg, CreatureSpawnReason::SpawnerEgg, None));
    let mut template = NbtCompound::new();
    template.put_string("id", "minecraft:magma_cube".into());
    crate::world::WorldPortal(world.clone())
        .spawn_structure_entities(vec![(template, &Biome::PLAINS)]);
    assert_eq!(world.entities.load().len(), 8);
    let initial = if excluded { 0 } else { 8 };
    assert_counts(&world, initial);

    let explicit = from_type(kind, pos, &world, Uuid::new_v4());
    assert!(world.spawn_creature(explicit, CreatureSpawnReason::Natural, None));
    let natural = from_type(kind, pos, &world, Uuid::new_v4());
    assert!(spawn_natural(&world, &natural, &mut None));
    let generated = from_type(kind, pos, &world, Uuid::new_v4());
    finalize_spawn(&generated, &world, EntitySpawnReason::ChunkGeneration, None);
    world.spawn_entity_non_save(generated);
    let legacy = load_entity(kind, pos, &NbtCompound::new(), &world);
    world.add_entity_silent(legacy);
    assert_counts(&world, initial + 4);
    round_trip(&world, initial + 4)?;
    world.players.store(Arc::default());
    java.client.java().ok_or("no Java client")?.close();
    client.close().await;
    world.level.shutdown().await;
    server.stop();
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn monster_sources_survive_reloading_and_rebuilding_full_pack_caps() -> TestResult {
    check_sources("all", true).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn partial_pack_records_sources_without_changing_monster_caps() -> TestResult {
    check_sources("magma_cube", false).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn full_pack_recounts_natural_monsters_after_dismount_or_unleash() -> TestResult {
    use crate::entity::r#type::self_and_passengers;

    let directory = tempfile::tempdir()?;
    crate::content::install_for_test(&directory)?;
    let (server, world, [bedrock, java], client) = mixed_content_session(&directory, "all").await;
    java.gamemode.store(GameMode::Spectator);
    world.update_active_chunks();

    // A restored spider jockey charges only the spider until the skeleton dismounts.
    let pos = Vector3::new(4.5, 96.0, 4.5);
    let spider = tests::natural_monster(&world, &EntityType::SPIDER, pos);
    let skeleton = tests::natural_monster(&world, &EntityType::SKELETON, pos);
    spider
        .get_entity()
        .add_passenger_silently(spider.clone(), skeleton);
    let mut saved = NbtCompound::new();
    spider.write_nbt(&mut saved);
    let mount = load_entity(&EntityType::SPIDER, pos, &saved, &world);
    let group = self_and_passengers(&mount);
    let [vehicle, rider] = group.as_slice() else {
        return Err("missing restored spider jockey".into());
    };
    assert!(rider.is_passenger());
    for actor in &group {
        world.add_entity_silent(actor.clone());
    }
    assert_counts(&world, 1);
    vehicle
        .get_entity()
        .remove_passenger_sync(rider.get_entity().entity_id);
    assert!(!rider.is_passenger());
    world.update_active_chunks();
    assert_counts(&world, 2);

    let hoglin = tests::natural_monster(&world, &EntityType::HOGLIN, pos);
    world.add_entity_silent(hoglin.clone());
    assert_counts(&world, 3);
    let holder: Arc<dyn EntityBase> = bedrock;
    hoglin.get_entity().attach_leash(&holder);
    world.update_active_chunks();
    assert_counts(&world, 2);
    hoglin.get_entity().remove_leash();
    world.update_active_chunks();
    assert_counts(&world, 3);

    world.players.store(Arc::default());
    java.client.java().ok_or("no Java client")?.close();
    client.close().await;
    world.level.shutdown().await;
    server.stop();
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn breaking_infested_stone_releases_a_living_silverfish_outside_the_cap() -> TestResult {
    use crate::block::{BlockBehaviour, BrokenArgs, blocks::infested::InfestedBlock};
    use sculith_data::Block;
    let directory = tempfile::tempdir()?;
    crate::content::install_for_test(&directory)?;
    let (server, world, [_bedrock, java], client) = mixed_content_session(&directory, "all").await;
    world.update_active_chunks();
    let pos = BlockPos::new(4, 96, 5);
    let release = || {
        InfestedBlock.broken(BrokenArgs {
            player: &java,
            server: &server,
            world: &world,
            position: &pos,
            block: &Block::INFESTED_STONE,
            state: Block::INFESTED_STONE.default_state,
        });
    };
    java.gamemode.store(GameMode::Creative);
    release();
    assert!(world.entities.load().is_empty());
    java.gamemode.store(GameMode::Survival);
    release();
    let actors = world.entities.load_full();
    assert_eq!(actors.len(), 1);
    let silver = actors.first().ok_or("missing silverfish")?;
    assert_eq!(silver.get_entity().entity_type, &EntityType::SILVERFISH);
    let mob = silver.get_mob().ok_or("silverfish has no mob AI")?;
    assert!(mob.get_mob_entity().is_non_natural_spawn());
    assert_counts(&world, 0);
    world.remove_entity(silver.as_ref());
    world.players.store(Arc::default());
    java.client.java().ok_or("no Java client")?.close();
    client.close().await;
    world.level.shutdown().await;
    server.stop();
    Ok(())
}
