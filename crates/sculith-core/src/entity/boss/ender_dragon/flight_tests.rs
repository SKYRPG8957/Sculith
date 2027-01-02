use super::{EnderDragonEntity, EnderDragonPhase, Vector3Ext, death_tests::end};
use crate::{
    entity::{
        Entity, EntityBase, area_effect_cloud::AreaEffectCloudEntity, bedrock_actor_spawn_packet,
        decoration::end_crystal::EndCrystalEntity, player::Player,
    },
    net::{
        ClientPlatform, GameProfile, PacketRateLimiter, PlayerConfig,
        java::{JavaClient, pending::PendingConnection},
    },
    server::Server,
    world::World,
};
use sculith_data::{Block, damage::DamageType, entity::EntityType};
use sculith_protocol::bedrock::client::set_actor_data::{
    MetadataValue, entity_data_flag, entity_data_key,
};
use sculith_util::{
    Difficulty, GameMode,
    math::{position::BlockPos, vector3::Vector3},
    version::JavaMinecraftVersion,
};
use sculith_world::world::BlockFlags;
use std::sync::{Arc, atomic::Ordering::Relaxed};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

const CENTER: BlockPos = BlockPos::new(4, 65, 0);
const PERCH: Vector3<f64> = Vector3::new(4.5, 69.0, 0.5);

fn spawn(world: &Arc<World>, pos: Vector3<f64>) -> TestResult<Arc<EnderDragonEntity>> {
    let entity = Entity::new(world.clone(), pos, &EntityType::ENDER_DRAGON);
    let dragon = EnderDragonEntity::new(entity);
    assert!(world.spawn_entity(dragon.clone()));
    let mut fight = world
        .dragon_fight
        .as_ref()
        .ok_or("missing fight")?
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    fight.needs_state_scanning = false;
    fight.dragon_killed = false;
    fight.dragon_uuid = Some(dragon.get_entity().entity_uuid);
    fight.exit_portal_location = Some(CENTER);
    fight.spawn_exit_portal(world, false);
    dragon.set_fight_origin(CENTER);
    Ok(dragon)
}

fn join(server: &Arc<Server>, world: &Arc<World>, pos: Vector3<f64>) -> TestResult<Arc<Player>> {
    let (stream, _peer) = tokio::io::duplex(4096);
    let (read, write) = tokio::io::split(stream);
    let pending = PendingConnection::from_transport(
        Box::new(read),
        Box::new(write),
        "127.0.0.1:0".parse()?,
        2,
        PacketRateLimiter::new(false, 0.0, 0.0),
        Arc::downgrade(server),
    );
    let profile = GameProfile {
        id: uuid::Uuid::new_v4(),
        name: "DragonTarget".into(),
        properties: sculith_util::arc_cell::ArcCell::default(),
        profile_actions: None,
    };
    let client = JavaClient::from_pending(pending, profile.clone(), PlayerConfig::default());
    let player = Arc::new(Player::new(
        Arc::new(ClientPlatform::Java(client)),
        profile,
        PlayerConfig::default(),
        world,
        GameMode::Survival,
    ));
    player.initial_spawn_complete.store(true, Relaxed);
    player.set_client_loaded(true);
    player.get_entity().set_pos(pos);
    world.set_difficulty(Difficulty::Normal);
    world.players.store(Arc::new(vec![player.clone()]));
    Ok(player)
}

fn actor(world: &World, kind: &EntityType) -> Option<Arc<dyn EntityBase>> {
    world
        .entities
        .load()
        .iter()
        .find(|actor| actor.get_entity().entity_type == kind && !actor.get_entity().is_removed())
        .cloned()
}

fn check_clients(dragon: &EnderDragonEntity, phase: u8, sitting: bool) -> TestResult {
    for version in [JavaMinecraftVersion::V_26_3, JavaMinecraftVersion::V_26_4] {
        let metadata = dragon
            .get_entity()
            .synched_data
            .get_non_default_values_for_version(&version)
            .ok_or("missing phase metadata")?;
        assert!(metadata.windows(3).any(|entry| entry == [16, 1, phase]));
    }
    for current in [false, true] {
        let packet = bedrock_actor_spawn_packet(dragon, current);
        let flags = packet.actor_data.0.get(&entity_data_key::FLAGS);
        let Some(MetadataValue::Int64(bits)) = flags else {
            return Err("missing Bedrock actor flags".into());
        };
        assert_eq!(*bits & (1i64 << entity_data_flag::SITTING) != 0, sitting);
    }
    Ok(())
}

fn advance(dragon: &EnderDragonEntity, server: &Server, ticks: usize) {
    for _ in 0..ticks {
        dragon.tick(dragon, server);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_legacy_end_recovers_the_fight_without_restocking_destroyed_crystals() -> TestResult {
    use crate::world::dragon_fight::DragonFight;
    use sculith_util::math::vector2::Vector2;
    use std::time::Duration;

    let dir = tempfile::tempdir()?;
    let platform = Vector3::new(100.5, 65.0, 0.5);
    let remote = Vector2::new(-5, 0);
    let unrelated = Vector2::new(-11, 0);
    let (id, crystal, tower) = {
        let (server, world) = end(&dir).await?;
        let player = join(&server, &world, platform)?;
        let fight = world.dragon_fight.as_ref().ok_or("fight")?;
        fight.lock().map_err(|_| "lock")?.skip_arena_loaded_check();
        // An unrelated dragon in the same region file is outside the arena.
        let pet = EnderDragonEntity::new(Entity::new(
            world.clone(),
            Vector3::new(-168.5, 90.0, 6.5),
            &EntityType::ENDER_DRAGON,
        ));
        assert!(world.spawn_entity(pet.clone()));
        // A fresh dimension starts immediately, without probing actor columns.
        DragonFight::tick(fight, &world);
        let selected = fight.lock().map_err(|_| "lock")?.dragon_uuid();
        let id = selected.ok_or("id")?;
        assert_ne!(id, pet.get_entity().entity_uuid);
        let dragon = world.get_entity_by_uuid(id).ok_or("fresh dragon")?;
        let start = Vector3::new(-72.5, 90.0, 6.5);
        dragon.get_entity().set_pos(start);
        dragon
            .get_living_entity()
            .ok_or("living")?
            .set_health(117.0);
        let mut crystals: Vec<_> = world
            .entities
            .load()
            .iter()
            .filter(|e| e.get_entity().entity_type == &EntityType::END_CRYSTAL)
            .cloned()
            .collect();
        assert_eq!(crystals.len(), 10);
        let survivor = crystals.pop().ok_or("crystal")?;
        for destroyed in crystals {
            world.remove_entity(destroyed.as_ref());
        }
        let crystal = survivor.get_entity().entity_uuid;
        let tower = survivor.get_entity().chunk_pos.load();
        world.players.store(Arc::default());
        player.client.java().ok_or("Java session")?.close();
        server.shutdown().await;
        let folder = &world.level.level_folder.dim_folder;
        std::fs::remove_file(folder.join(".sculith-dragon-fight.json"))?;
        (id, crystal, tower)
    };

    let (server, world) = end(&dir).await?;
    let player = join(&server, &world, platform)?;
    let fight = world.dragon_fight.as_ref().ok_or("fight")?;
    fight.lock().map_err(|_| "lock")?.skip_arena_loaded_check();
    assert!(world.get_entity_by_uuid(id).is_none());
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            world.apply_entity_chunk_changes();
            DragonFight::tick(fight, &world);
            let scanning = fight
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .needs_state_scanning;
            if !scanning {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await?;
    let selected = fight.lock().map_err(|_| "lock")?.dragon_uuid();
    assert_eq!(selected, Some(id));
    let restored = world.get_entity_by_uuid(id).ok_or("saved dragon")?;
    let living = restored.get_living_entity().ok_or("health")?;
    assert_eq!(living.health.load(), 117.0);
    assert!(world.level.is_chunk_watched(&remote));
    assert!(world.level.get_entity_chunk_sync(&unrelated).is_none());
    let empty = Vector2::new(-4, 0);
    assert!(world.level.get_entity_chunk_sync(&empty).is_none());
    assert!(actor(&world, &EntityType::END_CRYSTAL).is_none());
    world.level.get_entity_chunk(tower).await?;
    world.level.mark_chunks_as_newly_watched(&[tower]);
    world.queue_entity_chunk_changes([tower]);
    world.apply_entity_chunk_changes();
    assert!(world.get_entity_by_uuid(crystal).is_some());
    assert_eq!(world.entities.load().len(), 2);

    world.players.store(Arc::default());
    player.client.java().ok_or("Java session")?.close();
    server.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn short_view_fight_reopens_the_same_dragon_and_releases_its_chunk() -> TestResult {
    use crate::world::dragon_fight::DragonFight;
    use sculith_util::math::vector2::Vector2;
    use sculith_world::chunk::ChunkData;
    use std::time::Duration;

    let dir = tempfile::tempdir()?;
    let remote = Vector2::new(-5, 0);
    let start = Vector3::new(-72.5, 90.0, 6.5);
    let platform = Vector3::new(100.5, 65.0, 0.5);
    let id = {
        let (server, world) = end(&dir).await?;
        let player = join(&server, &world, platform)?;
        world.level.get_entity_chunk(remote).await?;
        world.level.mark_chunks_as_newly_watched(&[remote]);
        world.queue_entity_chunk_changes([remote]);
        world.apply_entity_chunk_changes();
        let dragon = spawn(&world, start)?;
        let id = dragon.get_entity().entity_uuid;
        dragon.mob_entity.living_entity.set_health(117.0);
        let fight = world.dragon_fight.as_ref().ok_or("fight")?;
        fight.lock().map_err(|_| "lock")?.skip_arena_loaded_check();
        DragonFight::tick(fight, &world);

        // The last terrain viewer departs while the fight is still active.
        world.queue_entity_chunk_changes(world.level.mark_chunks_as_not_watched([remote]));
        world.apply_entity_chunk_changes();
        assert!(world.get_entity_by_uuid(id).is_some());
        world.players.store(Arc::default());
        DragonFight::tick(fight, &world);
        assert!(!world.level.is_chunk_watched(&remote));
        world.apply_entity_chunk_changes();
        assert!(world.get_entity_by_uuid(id).is_none());
        player.client.java().ok_or("no Java session")?.close();
        server.shutdown().await;
        id
    };

    let (server, world) = end(&dir).await?;
    let player = join(&server, &world, platform)?;
    let mut chunk = ChunkData::empty(remote.x, remote.y);
    chunk.section.min_y = world.min_y;
    world.level.loaded_chunks.insert(remote, Arc::new(chunk));
    let fight = world.dragon_fight.as_ref().ok_or("fight")?;
    let saved_id = {
        let mut state = fight.lock().map_err(|_| "lock")?;
        state.skip_arena_loaded_check();
        state.dragon_uuid()
    };
    assert_eq!(saved_id, Some(id));
    assert!(world.get_entity_by_uuid(id).is_none());
    assert!(!world.level.is_chunk_watched(&remote));
    DragonFight::tick(fight, &world);
    assert!(world.level.is_chunk_watched(&remote));
    let restored = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            world.apply_entity_chunk_changes();
            if let Some(actor) = world.get_entity_by_uuid(id) {
                break actor;
            }
            tokio::task::yield_now().await;
        }
    })
    .await?;
    assert_eq!(restored.get_entity().pos.load(), start);
    let living = restored.get_living_entity().ok_or("restored dragon")?;
    assert_eq!(living.health.load(), 117.0);
    world.tick(&server);
    assert_ne!(restored.get_entity().pos.load(), start);

    world.players.store(Arc::default());
    DragonFight::tick(fight, &world);
    assert!(!world.level.is_chunk_watched(&remote));
    player.client.java().ok_or("no Java session")?.close();
    server.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restored_dragon_and_its_attacks_tick_beyond_simulation_distance() -> TestResult {
    use crate::entity::projectile::dragon_fireball::DragonFireballEntity;
    use crate::entity::r#type::load_entity_from_nbt;
    use crate::world::dragon_fight::DragonFight;
    use sculith_nbt::compound::NbtCompound;
    use sculith_util::math::vector2::Vector2;
    use sculith_world::chunk::ChunkData;

    let dir = tempfile::tempdir()?;
    let (server, world) = end(&dir).await?;
    let player = join(&server, &world, Vector3::new(100.5, 65.0, 0.5))?;
    // The test player's simulation square ends at chunk -4. Chunk -5 is
    // inside the End fight's ticket, while chunk -9 is outside both.
    for x in [-5, -9] {
        let mut chunk = ChunkData::empty(x, 0);
        chunk.section.min_y = world.min_y;
        world
            .level
            .loaded_chunks
            .insert(Vector2::new(x, 0), Arc::new(chunk));
    }

    let start = Vector3::new(-72.5, 90.0, 6.5);
    let base = Entity::new(world.clone(), start, &EntityType::ENDER_DRAGON);
    let original = EnderDragonEntity::new(base);
    let id = original.get_entity().entity_uuid;
    let mut record = NbtCompound::new();
    original.write_nbt(&mut record);
    let dragon = load_entity_from_nbt(&record, start, &world).ok_or("failed to restore dragon")?;
    assert_eq!(dragon.get_entity().entity_uuid, id);
    world.spawn_entity_non_save(dragon.clone());
    let state = world.dragon_fight.as_ref().ok_or("missing fight")?;
    {
        let mut fight = state.lock().map_err(|_| "fight")?;
        fight.skip_arena_loaded_check();
        fight.needs_state_scanning = false;
        fight.dragon_killed = false;
        fight.dragon_uuid = Some(id);
        fight.exit_portal_location = Some(CENTER);
    };
    DragonFight::tick(state, &world);

    let base = Entity::new(world.clone(), start, &EntityType::ENDER_DRAGON);
    let other = EnderDragonEntity::new(base);
    assert!(world.spawn_entity(other.clone()));
    let fireball = |x| {
        let pos = Vector3::new(x, 90.0, 6.5);
        let entity = Entity::new(world.clone(), pos, &EntityType::DRAGON_FIREBALL);
        let shot = Arc::new(DragonFireballEntity::new_shot(
            entity,
            dragon.get_entity(),
            Vector3::new(1.0, 0.0, 0.0),
        ));
        assert!(world.spawn_entity(shot.clone()));
        shot
    };
    let shot = fireball(-67.5);
    let outside = fireball(-136.5);
    let cloud = AreaEffectCloudEntity::create_dragon_breath(
        Entity::new(world.clone(), start, &EntityType::AREA_EFFECT_CLOUD),
        Some(dragon.get_entity()),
    );
    assert!(world.spawn_entity(cloud.clone()));

    world.tick(&server);
    let remote = Vector2::new(-5, 0);
    let active = world.active_chunks.read().map_err(|_| "chunks")?.clone();
    assert!(!active.contains(&remote));
    assert_ne!(dragon.get_entity().pos.load(), start);
    assert!(shot.get_entity().pos.load().x > -67.5);
    assert!(cloud.get_entity().tick_count.load(Relaxed) > 0);
    assert_eq!(other.get_entity().tick_count.load(Relaxed), 0);
    assert_eq!(outside.get_entity().tick_count.load(Relaxed), 0);

    let ticks = || dragon.get_entity().tick_count.load(Relaxed);
    let before = ticks();
    world.players.store(Arc::default());
    world.tick(&server);
    assert_eq!(ticks(), before);
    world.players.store(Arc::new(vec![player.clone()]));
    state.lock().map_err(|_| "fight")?.dragon_killed = true;
    world.tick(&server);
    assert_eq!(ticks(), before);

    world.players.store(Arc::default());
    player.client.java().ok_or("no Java session")?.close();
    server.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fresh_orbit_reaches_both_attacks_without_a_crystal_hit() -> TestResult {
    use super::phase::CirclingPhase;

    for land in [true, false] {
        let dir = tempfile::tempdir()?;
        let (server, world) = end(&dir).await?;
        let target = if land {
            Vector3::new(4.5, 65.0, -8.5)
        } else {
            Vector3::new(4.5, 75.0, 1.5)
        };
        let player = join(&server, &world, target)?;
        world.set_block_state(
            &BlockPos::floored_v(target).down(),
            Block::END_STONE.default_state.id,
            BlockFlags::NOTIFY_LISTENERS,
        );
        let dragon = spawn(&world, Vector3::new(-35.5, 89.0, 0.5))?;
        assert_eq!(dragon.current_phase(), EnderDragonPhase::Circling);
        // Let the ordinary pathfinder and steering finish an entire route.
        // Control only the decision rolls at the first completed waypoint list.
        let mut odds = Vec::new();
        for _ in 0..1800 {
            let completed = dragon.flight_target().is_some()
                && dragon.needs_new_target()
                && dragon.path.lock().map_err(|_| "busy path")?.is_empty();
            if completed {
                CirclingPhase::follow_route(&dragon, |bound| {
                    odds.push(bound);
                    land || odds.len() == 2
                });
                break;
            }
            advance(&dragon, &server, 1);
        }
        let attack = if land {
            assert_eq!(odds, [3]);
            assert_eq!(dragon.current_phase(), EnderDragonPhase::LandingApproach);
            &EntityType::AREA_EFFECT_CLOUD
        } else {
            assert_eq!(odds, [3, 2]);
            assert_eq!(dragon.current_phase(), EnderDragonPhase::Strafing);
            &EntityType::DRAGON_FIREBALL
        };
        for _ in 0..1800 {
            advance(&dragon, &server, 1);
            if actor(&world, attack).is_some() {
                break;
            }
        }
        assert!(
            actor(&world, attack).is_some(),
            "no {} after orbit, phase {:?}",
            attack.resource_name,
            dragon.current_phase()
        );
        if land {
            assert!(dragon.get_entity().pos.load().distance_squared(PERCH) < 1.0);
            check_clients(&dragon, 5, true)?;
        }
        world.players.store(Arc::default());
        player.client.java().ok_or("no Java session")?.close();
        server.shutdown().await;
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn descent_uses_the_phase_limit_and_only_shortens_obstructed_steps() -> TestResult {
    let dir = tempfile::tempdir()?;
    let (server, world) = end(&dir).await?;
    let start = Vector3::new(4.5, 105.0, 0.5);
    let dragon = spawn(&world, start)?;
    let entity = dragon.get_entity();
    let target = Vector3::new(4.5, 75.0, -39.5);
    let obstacle = BlockPos::new(4, 105, 0);
    // Paper 26.4.1-94. The target slope is -0.75, so only the first
    // phase is speed limited. Drag acts on velocity, not displacement.
    for (speed, block, step, acceleration) in [
        (0.6, &Block::AIR, 1.0, -0.06),
        (1.5, &Block::AIR, 1.0, -0.075),
        (1.5, &Block::OBSIDIAN, 0.8, -0.075),
    ] {
        entity.set_pos(start);
        entity.yaw.store(0.0);
        entity.velocity.store(Vector3::new(0.0, -0.25, 0.0));
        dragon.tick_parts();
        world.set_block_state(
            &obstacle,
            block.default_state.id,
            BlockFlags::NOTIFY_LISTENERS,
        );
        dragon.tick_block_breaking();
        dragon.steer_toward(start, target, speed, 1.0);
        let vertical = -0.25 + acceleration;
        assert!((entity.pos.load().y - start.y - step * vertical).abs() < 1e-7);
        assert!((entity.velocity.load().y - 0.91 * vertical).abs() < 1e-7);
    }
    server.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dragon_clears_only_contacting_blocks_and_respects_protected_tags() -> TestResult {
    let dir = tempfile::tempdir()?;
    let (server, world) = end(&dir).await?;
    let dragon = spawn(&world, Vector3::new(4.5, 96.0, 0.5))?;
    dragon.get_entity().yaw.store(0.0);
    dragon.tick_parts();
    let head = dragon.parts[0].entity.bounding_box.load().min_block_pos();
    let body = BlockPos::new(4, 96, 0);
    let wing = BlockPos::new(10, 98, 0);
    let set = |pos, block: &Block| {
        world.set_block_state(pos, block.default_state.id, BlockFlags::NOTIFY_LISTENERS);
    };
    set(&head, &Block::CRYING_OBSIDIAN);
    set(&body, &Block::STONE);
    set(&wing, &Block::STONE);
    dragon.tick_block_breaking();
    assert!(dragon.is_obstructed());
    assert_eq!(world.get_block(&head), &Block::CRYING_OBSIDIAN);
    assert_eq!(world.get_block(&body), &Block::AIR);
    assert_eq!(world.get_block(&wing), &Block::STONE);
    set(&head, &Block::LIGHT);
    set(&body, &Block::STONE);
    dragon.tick_block_breaking();
    assert!(!dragon.is_obstructed());
    assert_eq!(world.get_block(&head), &Block::LIGHT);
    assert_eq!(world.get_block(&body), &Block::AIR);

    world.level_info.rcu(|old| {
        let mut settings = (**old).clone();
        settings.game_rules.mob_griefing = false;
        settings
    });
    set(&body, &Block::STONE);
    dragon.tick_block_breaking();
    assert!(dragon.is_obstructed());
    assert_eq!(world.get_block(&body), &Block::STONE);
    server.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn flying_across_the_arena_lands_on_the_pillar_and_takes_off_again() -> TestResult {
    let dir = tempfile::tempdir()?;
    let (server, world) = end(&dir).await?;
    let dragon = spawn(&world, Vector3::new(-35.5, 89.0, 0.5))?;
    let entity = dragon.get_entity();
    entity.velocity.store(Vector3::new(0.0, 0.0, -1.0));
    dragon.set_phase(EnderDragonPhase::LandingApproach);
    check_clients(&dragon, 2, false)?;
    let mut descended = false;
    for _ in 0..1400 {
        advance(&dragon, &server, 1);
        descended |= dragon.current_phase() == EnderDragonPhase::Landing;
        if dragon.current_phase() == EnderDragonPhase::SitScanning {
            break;
        }
    }
    assert!(descended);
    assert_eq!(dragon.current_phase(), EnderDragonPhase::SitScanning);
    check_clients(&dragon, 6, true)?;
    let landed = entity.pos.load();
    assert!(landed.distance_squared(PERCH) < 1.0);
    advance(&dragon, &server, 98);
    assert_eq!(entity.pos.load(), landed);
    assert_eq!(dragon.current_phase(), EnderDragonPhase::SitScanning);
    advance(&dragon, &server, 1);
    assert_eq!(dragon.current_phase(), EnderDragonPhase::TakingOff);
    check_clients(&dragon, 4, false)?;
    for _ in 0..100 {
        advance(&dragon, &server, 1);
        if dragon.current_phase() == EnderDragonPhase::Circling {
            break;
        }
    }
    assert_eq!(dragon.current_phase(), EnderDragonPhase::Circling);
    assert!(entity.pos.load().distance_squared(PERCH) >= 100.0);
    server.shutdown().await;
    Ok(())
}

fn check_perched_projectiles(dragon: &EnderDragonEntity, player: &Player) {
    let world = dragon.get_entity().world.load_full();
    let head = &dragon.parts[0];
    for (kind, damage, amount) in [
        (&EntityType::SNOWBALL, DamageType::THROWN, 0.0),
        (&EntityType::TRIDENT, DamageType::TRIDENT, 8.0),
        (&EntityType::WIND_CHARGE, DamageType::WIND_CHARGE, 1.0),
    ] {
        let shot = crate::entity::r#type::from_type(kind, PERCH, &world, uuid::Uuid::new_v4());
        assert!(!head.damage_with_context(
            head.as_ref(),
            amount,
            damage,
            None,
            Some(shot.as_ref()),
            Some(player),
        ));
        assert_eq!(shot.get_entity().fire_ticks.load(Relaxed), 20);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn live_projectiles_use_the_perched_head_and_miss_empty_wing_space() -> TestResult {
    use crate::entity::projectile::{
        ProjectileHit, abstract_arrow::AbstractArrow, arrow::ArrowEntity,
        get_hit_result_on_move_vector,
    };
    use sculith_util::math::boundingbox::BoundingBox;
    use sculith_world::clip::ClipBlock;

    let dir = tempfile::tempdir()?;
    let (server, world) = end(&dir).await?;
    let dragon = spawn(&world, PERCH)?;
    let parent = dragon.get_entity();
    parent.set_rotation(0.0, 0.0);
    dragon.set_phase(EnderDragonPhase::SitScanning);
    dragon.tick_parts();
    let head = &dragon.parts[0].entity;
    let center = head.bounding_box.load().get_center();
    let inside = BoundingBox::new(center, center).expand_all(0.1);
    assert!(!parent.bounding_box.load().intersects(&inside));
    let targets: Vec<_> = world
        .projectile_targets_at_box(&inside, true)
        .map(|actor| actor.get_entity().entity_id)
        .collect();
    assert_eq!(targets, [parent.entity_id]);
    let shoot = |from: Vector3<f64>, speed: f64, shooter: Option<&Entity>| {
        let base = Entity::new(world.clone(), from, &EntityType::ARROW);
        let arrow = Arc::new(ArrowEntity::new(base, shooter));
        arrow.set_velocity(0.0, 0.0, 1.0, speed, 0.0);
        assert!(world.spawn_entity(arrow.clone()));
        arrow
    };

    let health = &dragon.mob_entity.living_entity.health;
    let before = health.load();
    let start = center.add_raw(0.0, 0.0, -3.0);
    let arrow = shoot(start, 5.0, None);
    let end = start + arrow.get_entity().velocity.load();
    let hits = arrow.find_hit_entities(start, end);
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].0.get_entity().entity_id, head.entity_id);
    let hit = get_hit_result_on_move_vector(
        arrow.as_ref(),
        EntityBase::can_be_hit_by_projectile,
        ClipBlock::Collider,
    );
    let Some(ProjectileHit::Entity { entity, .. }) = hit else {
        return Err("nearest projectile trace missed the head".into());
    };
    assert_eq!(entity.get_entity().entity_id, head.entity_id);
    arrow.tick(arrow.as_ref(), &server);
    assert_eq!(arrow.entity.fire_ticks.load(Relaxed), 20);
    assert!(arrow.entity.velocity.load().z < 0.0);

    let above = PERCH.add_raw(4.5, 6.0, -10.0);
    let miss = shoot(above, 12.0, None);
    miss.tick(miss.as_ref(), &server);
    assert_eq!(miss.entity.pos.load(), above.add_raw(0.0, 0.0, 12.0));
    assert!(miss.entity.fire_ticks.load(Relaxed) <= 0);
    assert_eq!(health.load(), before);

    dragon.set_phase(EnderDragonPhase::Circling);
    dragon.tick_parts();
    let from = head
        .bounding_box
        .load()
        .get_center()
        .add_raw(0.0, 0.0, -3.0);
    let dispenser = shoot(from, 12.0, None);
    dispenser.set_pierce_level(2);
    dispenser.tick(dispenser.as_ref(), &server);
    assert!(dispenser.flight.has_pierced(parent));
    assert_eq!(health.load(), before);
    world.remove_entity(dispenser.as_ref());

    let player = join(&server, &world, Vector3::new(9.5, 68.0, 5.5))?;
    let piercing = shoot(from, 12.0, Some(player.get_entity()));
    piercing.set_pierce_level(2);
    piercing.tick(piercing.as_ref(), &server);
    assert!(piercing.flight.has_pierced(parent));
    assert!(!piercing.flight.has_pierced(head));
    assert!(!piercing.entity.is_removed());
    assert!(health.load() < before);
    world.players.store(Arc::default());
    player.client.java().ok_or("no Java session")?.close();
    server.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn perched_dragon_scans_roars_then_breathes_on_the_ground_until_driven_off() -> TestResult {
    use crate::entity::projectile::{
        ProjectileHit, arrow::ArrowEntity, hit_target_or_deflect_self,
    };

    let dir = tempfile::tempdir()?;
    let (server, world) = end(&dir).await?;
    let dragon = spawn(&world, PERCH)?;
    let player = join(&server, &world, Vector3::new(4.5, 65.0, -8.5))?;
    world.set_block_state(
        &BlockPos::new(4, 64, -9),
        Block::END_STONE.default_state.id,
        BlockFlags::NOTIFY_LISTENERS,
    );
    let shoot = |kind: &'static EntityType, target: Arc<dyn EntityBase>| {
        let hit_pos = target.get_entity().pos.load();
        let base = Entity::new(world.clone(), hit_pos, kind);
        let arrow = Arc::new(ArrowEntity::new(base, Some(player.get_entity())));
        arrow.set_velocity(0.0, 0.0, 1.0, 3.0, 0.0);
        assert!(world.spawn_entity(arrow.clone()));
        let hit = ProjectileHit::Entity {
            entity: target,
            hit_pos,
            normal: Vector3::new(0.0, 0.0, -1.0),
        };
        hit_target_or_deflect_self(arrow.as_ref(), hit, &server);
        arrow
    };
    let health = &dragon.mob_entity.living_entity.health;
    let airborne = health.load();
    let arrow = shoot(&EntityType::ARROW, dragon.parts[0].clone());
    assert!(arrow.get_entity().is_removed());
    let perched = health.load();
    assert!(perched < airborne);

    dragon.set_phase(EnderDragonPhase::Landing);
    advance(&dragon, &server, 25);
    assert_eq!(dragon.current_phase(), EnderDragonPhase::SitScanning);
    let arrow = shoot(&EntityType::ARROW, dragon.parts[0].clone());
    assert_eq!(arrow.get_entity().fire_ticks.load(Relaxed), 20);
    assert!(arrow.get_entity().velocity.load().z < 0.0);
    assert_eq!(health.load(), perched);
    advance(&dragon, &server, 1);
    assert_eq!(dragon.current_phase(), EnderDragonPhase::SitAttacking);
    check_clients(&dragon, 7, true)?;
    advance(&dragon, &server, 40);
    assert_eq!(dragon.current_phase(), EnderDragonPhase::SitBreathing);
    check_clients(&dragon, 5, true)?;
    advance(&dragon, &server, 8);
    assert!(actor(&world, &EntityType::AREA_EFFECT_CLOUD).is_none());
    advance(&dragon, &server, 1);
    let cloud = actor(&world, &EntityType::AREA_EFFECT_CLOUD).ok_or("missing breath")?;
    assert_eq!(
        cloud.get_entity().pos.load(),
        player.get_entity().pos.load()
    );
    let breath = cloud
        .cast_any()
        .downcast_ref::<AreaEffectCloudEntity>()
        .ok_or("wrong cloud type")?;
    assert!(breath.owner.matches(dragon.get_entity()));
    let spectral = shoot(&EntityType::SPECTRAL_ARROW, dragon.clone());
    assert_eq!(spectral.get_entity().fire_ticks.load(Relaxed), 20);
    check_perched_projectiles(&dragon, &player);
    assert_eq!(health.load(), perched);
    assert_eq!(dragon.current_phase(), EnderDragonPhase::SitBreathing);
    assert!(!cloud.get_entity().is_removed());
    let before = player.living_entity.health.load();
    for _ in 0..19 {
        cloud.tick(cloud.as_ref(), &server);
    }
    assert_eq!(player.living_entity.health.load(), before);
    cloud.tick(cloud.as_ref(), &server);
    assert!(player.living_entity.health.load() < before);

    assert!(dragon.damage_with_context(
        dragon.as_ref(),
        51.0,
        DamageType::GENERIC,
        None,
        Some(player.as_ref()),
        Some(player.as_ref()),
    ));
    assert_eq!(dragon.current_phase(), EnderDragonPhase::TakingOff);
    assert!(cloud.get_entity().is_removed());
    world.players.store(Arc::default());
    player.client.java().ok_or("no Java session")?.close();
    server.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restored_perched_breath_keeps_one_cloud_and_takes_off_on_schedule() -> TestResult {
    use crate::entity::r#type::load_entity_from_nbt;
    use sculith_nbt::compound::NbtCompound;

    let dir = tempfile::tempdir()?;
    let (server, world) = end(&dir).await?;
    let dragon = spawn(&world, PERCH)?;
    dragon.flame_count.store(3, Relaxed);
    dragon.set_phase(EnderDragonPhase::SitBreathing);
    advance(&dragon, &server, 30);
    let cloud = actor(&world, &EntityType::AREA_EFFECT_CLOUD).ok_or("missing breath")?;
    let id = cloud.get_entity().entity_uuid;
    let pos = cloud.get_entity().pos.load();
    assert_ne!(
        cloud.get_entity().chunk_pos.load(),
        dragon.get_entity().chunk_pos.load()
    );
    let mut saved_dragon = NbtCompound::new();
    let mut saved_cloud = NbtCompound::new();
    dragon.write_nbt(&mut saved_dragon);
    cloud.write_nbt(&mut saved_cloud);
    world.remove_entity(cloud.as_ref());
    world.remove_entity(dragon.as_ref());

    // The adjacent column can load several ticks later than the dragon.
    let restored = load_entity_from_nbt(&saved_dragon, PERCH, &world).ok_or("dragon")?;
    world.spawn_entity_non_save(restored.clone());
    let dragon = restored
        .cast_any()
        .downcast_ref::<EnderDragonEntity>()
        .ok_or("wrong boss")?;
    dragon.set_fight_origin(CENTER);
    check_clients(dragon, 5, true)?;
    advance(dragon, &server, 5);
    let cloud = load_entity_from_nbt(&saved_cloud, pos, &world).ok_or("breath")?;
    world.spawn_entity_non_save(cloud.clone());
    advance(dragon, &server, 5);
    let clouds = world
        .entities
        .load()
        .iter()
        .filter(|actor| actor.get_entity().entity_type == &EntityType::AREA_EFFECT_CLOUD)
        .map(|actor| actor.get_entity().entity_uuid)
        .collect::<Vec<_>>();
    assert_eq!(clouds, [id]);
    advance(dragon, &server, 159);
    assert!(!cloud.get_entity().is_removed());
    assert_eq!(dragon.current_phase(), EnderDragonPhase::SitBreathing);
    advance(dragon, &server, 1);
    assert_eq!(dragon.current_phase(), EnderDragonPhase::TakingOff);
    check_clients(dragon, 4, false)?;
    assert!(cloud.get_entity().is_removed());
    server.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn breath_ending_before_its_column_loads_only_discards_the_linked_cloud() -> TestResult {
    use crate::entity::r#type::load_entity_from_nbt;
    use sculith_nbt::compound::NbtCompound;

    let dir = tempfile::tempdir()?;
    let (server, world) = end(&dir).await?;
    let dragon = spawn(&world, PERCH)?;
    dragon.set_phase(EnderDragonPhase::SitBreathing);
    advance(&dragon, &server, 199);
    let cloud = actor(&world, &EntityType::AREA_EFFECT_CLOUD).ok_or("missing breath")?;
    let id = cloud.get_entity().entity_uuid;
    let pos = cloud.get_entity().pos.load();
    let column = cloud.get_entity().chunk_pos.load();
    assert_ne!(column, dragon.get_entity().chunk_pos.load());
    let mut saved_dragon = NbtCompound::new();
    dragon.write_nbt(&mut saved_dragon);
    let mut saved_cloud = NbtCompound::new();
    cloud.write_nbt(&mut saved_cloud);
    world.remove_entity(cloud.as_ref());
    world.remove_entity(dragon.as_ref());

    let restored = load_entity_from_nbt(&saved_dragon, PERCH, &world).ok_or("dragon")?;
    world.spawn_entity_non_save(restored.clone());
    let dragon = restored
        .cast_any()
        .downcast_ref::<EnderDragonEntity>()
        .ok_or("wrong boss")?;
    dragon.set_fight_origin(CENTER);
    advance(dragon, &server, 1);
    assert_eq!(dragon.current_phase(), EnderDragonPhase::SitScanning);

    let owner = dragon.get_entity();
    let other = Entity::new(world.clone(), PERCH, &EntityType::ENDER_DRAGON);
    let base = || Entity::new(world.clone(), pos, &EntityType::AREA_EFFECT_CLOUD);
    let potion = AreaEffectCloudEntity::new(base());
    potion
        .cast_any()
        .downcast_ref::<AreaEffectCloudEntity>()
        .ok_or("cloud")?
        .owner
        .set_uuid(Some(owner.entity_uuid));
    let unrelated = [
        AreaEffectCloudEntity::create_perched_dragon_breath(base(), &other),
        AreaEffectCloudEntity::create_dragon_breath(base(), Some(owner)),
        potion,
        AreaEffectCloudEntity::create_perched_dragon_breath(base(), owner),
    ];
    let mut records = vec![saved_cloud];
    for (index, target) in unrelated.iter().enumerate() {
        // Even a stale link to one of the first three cannot authorize
        // cleanup. The last is a new attack with its own UUID.
        if index < 3 {
            world.defer_breath_cleanup(owner.entity_uuid, target.get_entity().entity_uuid);
        }
        let mut record = NbtCompound::new();
        target.write_nbt(&mut record);
        records.push(record);
    }
    let chunk = world.level.get_entity_chunk(column).await?;
    chunk
        .data
        .lock()
        .map_err(|_| "entity chunk")?
        .extend(records);
    world.level.mark_chunks_as_newly_watched(&[column]);
    world.queue_entity_chunk_changes([column]);
    world.apply_entity_chunk_changes();
    assert!(world.get_entity_by_uuid(id).is_none());
    for target in unrelated {
        assert!(
            world
                .get_entity_by_uuid(target.get_entity().entity_uuid)
                .is_some()
        );
    }
    server.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn saved_breath_links_cannot_remove_unrelated_actors() -> TestResult {
    use sculith_nbt::compound::NbtCompound;

    let dir = tempfile::tempdir()?;
    let (server, world) = end(&dir).await?;
    let dragon = spawn(&world, PERCH)?;
    let other = Entity::new(world.clone(), PERCH, &EntityType::ENDER_DRAGON);
    let base = || Entity::new(world.clone(), PERCH, &EntityType::AREA_EFFECT_CLOUD);
    let potion = AreaEffectCloudEntity::new(base());
    potion
        .cast_any()
        .downcast_ref::<AreaEffectCloudEntity>()
        .ok_or("cloud")?
        .owner
        .set_uuid(Some(dragon.get_entity().entity_uuid));
    for target in [
        AreaEffectCloudEntity::create_perched_dragon_breath(base(), &other),
        AreaEffectCloudEntity::create_dragon_breath(base(), Some(dragon.get_entity())),
        potion,
        Arc::new(EndCrystalEntity::new(Entity::new(
            world.clone(),
            PERCH,
            &EntityType::END_CRYSTAL,
        ))),
    ] {
        assert!(world.spawn_entity(target.clone()));
        let mut input = NbtCompound::new();
        input.put_int("DragonPhase", EnderDragonPhase::SitBreathing.network_id());
        input.put_int(super::PERCH_TICKS, i32::MAX);
        input.put_int(super::FLAME_COUNT, i32::MAX);
        input.put_uuid(super::BREATH_CLOUD, target.get_entity().entity_uuid);
        dragon.read_nbt_non_mut(&input);
        assert_eq!(dragon.phase_ticks.load(Relaxed), 199);
        assert_eq!(dragon.flame_count.load(Relaxed), 4);
        dragon.set_phase(EnderDragonPhase::TakingOff);
        assert!(!target.get_entity().is_removed());
    }
    server.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plugins_can_redirect_or_cancel_wing_push_without_cancelling_contact_damage() -> TestResult
{
    use crate::plugin::{
        BoxFuture, EventHandler, EventPriority,
        api::events::entity::entity_knockback_by_entity::EntityKnockbackByEntityEvent,
    };
    use std::sync::atomic::AtomicUsize;

    struct Redirect {
        dragon: i32,
        actor: std::sync::Weak<EnderDragonEntity>,
        target: i32,
        seen: AtomicUsize,
    }

    impl EventHandler<EntityKnockbackByEntityEvent> for Redirect {
        fn handle_blocking<'a>(
            &'a self,
            _: &'a Arc<Server>,
            event: &'a mut EntityKnockbackByEntityEvent,
        ) -> BoxFuture<'a, ()> {
            Box::pin(async move {
                if event.hit_by_id == self.dragon
                    && event.entity_id == self.target
                    && event.force == 4.0
                {
                    match self.seen.fetch_add(1, Relaxed) {
                        0 => {
                            event.x = 0.0;
                            event.y = 0.5;
                            event.z = 0.0;
                        }
                        1 | 2 => event.cancelled = true,
                        _ => {
                            if let Some(actor) = self.actor.upgrade() {
                                actor.get_entity().set_pos(Vector3::new(14.5, 97.0, 8.5));
                            }
                        }
                    }
                }
            })
        }
    }

    let dir = tempfile::tempdir()?;
    let (server, world) = end(&dir).await?;
    let dragon = spawn(&world, PERCH)?;
    let player = join(&server, &world, dragon.parts[6].entity.pos.load())?;
    let body = player.get_entity();
    body.tick_count.store(10, Relaxed);
    let observer = Arc::new(Redirect {
        dragon: dragon.get_entity().entity_id,
        actor: Arc::downgrade(&dragon),
        target: body.entity_id,
        seen: AtomicUsize::new(0),
    });
    server
        .plugin_manager
        .register::<EntityKnockbackByEntityEvent, _>(observer.clone(), EventPriority::Normal, true);
    dragon.attack_with_parts(true);
    assert_eq!(body.velocity.load(), Vector3::new(0.0, 0.5, 0.0));
    assert_eq!(player.living_entity.health.load(), 20.0);
    body.store_velocity(Vector3::default());
    dragon.attack_with_parts(true);
    assert_eq!(body.velocity.load(), Vector3::default());
    dragon.attack_with_parts(false);
    assert_eq!(player.living_entity.health.load(), 15.0);
    assert_eq!(observer.seen.load(Relaxed), 3);

    body.tick_count.store(30, Relaxed);
    player.living_entity.hurt_cooldown.store(0, Relaxed);
    body.store_velocity(Vector3::default());
    dragon.attack_with_parts(false);
    assert_eq!(observer.seen.load(Relaxed), 4);
    assert_eq!(
        dragon.get_entity().pos.load(),
        Vector3::new(14.5, 97.0, 8.5)
    );
    assert_eq!(body.velocity.load(), Vector3::default());
    assert_eq!(player.living_entity.health.load(), 15.0);
    world.players.store(Arc::default());
    player.client.java().ok_or("no Java session")?.close();
    server.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dragon_wings_hit_before_the_neck_when_a_target_overlaps_both() -> TestResult {
    use sculith_data::attributes::Attributes;

    let dir = tempfile::tempdir()?;
    let (server, world) = end(&dir).await?;
    let dragon = spawn(&world, PERCH)?;
    dragon.get_entity().set_rotation(0.0, 0.0);
    dragon.tick_parts();
    let player = join(&server, &world, dragon.parts[1].entity.pos.load())?;
    player.get_entity().tick_count.store(10, Relaxed);
    let victim = &player.living_entity;
    victim.set_attribute_base(&Attributes::ARMOR, 15.0);
    dragon.attack_with_parts(false);
    assert!((victim.health.load() - 15.0).abs() < 1.0e-5);
    victim.hurt_cooldown.store(0, Relaxed);
    dragon.attack_with_parts(true);
    assert!((victim.health.load() - 9.0).abs() < 1.0e-5);
    world.players.store(Arc::default());
    player.client.java().ok_or("missing player")?.close();
    server.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dragon_contact_uses_the_jaws_and_wings_and_pauses_on_hurt() -> TestResult {
    let dir = tempfile::tempdir()?;
    let (server, world) = end(&dir).await?;
    let dragon = spawn(&world, PERCH)?;
    dragon.get_entity().set_rotation(0.0, 0.0);
    dragon.set_phase(EnderDragonPhase::SitScanning);
    dragon.tick_parts();
    let head = dragon.parts[0].entity.pos.load();
    let player = join(&server, &world, head)?;
    let victim = &player.living_entity;
    let body = player.get_entity();
    body.tick_count.store(40, Relaxed);
    dragon.ai_step();
    assert_eq!(victim.health.load(), 10.0);

    let wing = dragon.parts[6].entity.pos.load();
    body.set_pos(wing);
    body.store_velocity(Vector3::default());
    victim.hurt_cooldown.store(0, Relaxed);
    body.tick_count.store(45, Relaxed);
    dragon.attack_with_parts(true);
    assert_eq!(victim.health.load(), 10.0);
    let velocity = body.velocity.load();
    assert!(velocity.x > 0.0 && velocity.y > 0.0);
    assert!((velocity.y - 0.2).abs() < 1.0e-6);

    body.store_velocity(Vector3::default());
    let cooldown = &dragon.mob_entity.living_entity.hurt_cooldown;
    cooldown.store(20, Relaxed);
    dragon.attack_with_parts(false);
    assert_eq!(body.velocity.load(), Vector3::default());
    assert_eq!(victim.health.load(), 10.0);
    cooldown.store(0, Relaxed);
    body.set_pos(PERCH.add_raw(0.0, 0.0, 7.0));
    dragon.attack_with_parts(false);
    assert_eq!(victim.health.load(), 10.0);
    assert_eq!(body.velocity.load(), Vector3::default());
    body.set_pos(wing);
    victim.set_last_hurt_by_mob(Some(dragon.as_ref()));
    body.tick_count.store(47, Relaxed);
    dragon.attack_with_parts(false);
    assert_eq!(victim.health.load(), 10.0);
    body.tick_count.store(48, Relaxed);
    dragon.attack_with_parts(false);
    assert_eq!(victim.health.load(), 5.0);
    world.players.store(Arc::default());
    player.client.java().ok_or("no Java session")?.close();
    server.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn crystal_attacker_must_be_visible_before_a_strafe_can_fire() -> TestResult {
    let dir = tempfile::tempdir()?;
    let (server, world) = end(&dir).await?;
    let player = join(&server, &world, Vector3::new(4.5, 75.0, 1.5))?;
    let dragon = spawn(&world, Vector3::new(4.5, 75.0, 15.5))?;
    let crystal = Arc::new(EndCrystalEntity::new(Entity::new(
        world.clone(),
        Vector3::new(12.5, 80.0, 4.5),
        &EntityType::END_CRYSTAL,
    )));
    assert!(world.spawn_entity(crystal.clone()));
    assert!(crystal.damage_with_context(
        crystal.as_ref(),
        1.0,
        DamageType::EXPLOSION,
        None,
        Some(player.as_ref()),
        Some(player.as_ref()),
    ));
    assert_eq!(dragon.current_phase(), EnderDragonPhase::Strafing);
    check_clients(&dragon, 1, false)?;
    let wall = |block: &Block| {
        for y in 75..=84 {
            world.set_block_state(
                &BlockPos::new(4, y, 7),
                block.default_state.id,
                BlockFlags::NOTIFY_LISTENERS,
            );
        }
    };
    wall(&Block::OBSIDIAN);
    advance(&dragon, &server, 5);
    wall(&Block::AIR);
    advance(&dragon, &server, 4);
    assert!(actor(&world, &EntityType::DRAGON_FIREBALL).is_none());
    advance(&dragon, &server, 1);
    assert_eq!(dragon.current_phase(), EnderDragonPhase::Circling);
    let shot = actor(&world, &EntityType::DRAGON_FIREBALL).ok_or("missing fireball")?;
    let owner = shot.get_projectile_owner().ok_or("missing shooter")?;
    assert!(owner.matches(dragon.get_entity()));
    assert!(shot.get_entity().pos.load().y > 74.0);
    assert!(shot.get_entity().velocity.load().z < 0.0);
    for _ in 0..20 {
        shot.tick(shot.as_ref(), &server);
        if shot.get_entity().is_removed() {
            break;
        }
    }
    assert!(shot.get_entity().is_removed());
    assert!(actor(&world, &EntityType::AREA_EFFECT_CLOUD).is_some());

    dragon.start_strafe(&player);
    player.gamemode.store(GameMode::Spectator);
    advance(&dragon, &server, 1);
    assert_eq!(dragon.current_phase(), EnderDragonPhase::Circling);
    assert!(actor(&world, &EntityType::DRAGON_FIREBALL).is_none());
    world.players.store(Arc::default());
    player.client.java().ok_or("no Java session")?.close();
    server.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn java_dragon_hits_recheck_part_reach_and_reloaded_identity() -> TestResult {
    use crate::entity::r#type::load_entity_from_nbt;
    use sculith_data::{attributes::Attributes, packet::CURRENT_MC_VERSION};
    use sculith_nbt::compound::NbtCompound;
    use sculith_protocol::java::server::play::{ActionType, SAttack, SInteract};
    use sculith_protocol::{ClientPacket, MultiVersionJavaPacket, RawPacket, ServerPacket, VarInt};

    let dir = tempfile::tempdir()?;
    let (server, world) = end(&dir).await?;
    let player = join(&server, &world, PERCH)?;
    let client = player.client.java().ok_or("missing Java session")?;
    client.version.store(CURRENT_MC_VERSION);
    player
        .living_entity
        .set_attribute_base(&Attributes::ATTACK_DAMAGE, 8.0);

    let base = Entity::new(world.clone(), PERCH, &EntityType::ENDER_DRAGON);
    let id = base.entity_id;
    // Interleave a normal allocation before constructing the dragon.
    let other = Entity::new(world.clone(), PERCH, &EntityType::PIG);
    assert!(other.entity_id > id + 8);
    let dragon = EnderDragonEntity::new(base);
    world.spawn_entity_non_save(dragon.clone());
    let mut record = NbtCompound::new();
    dragon.write_nbt(&mut record);
    for (index, part) in dragon.parts.iter().enumerate() {
        let part_id = id + index as i32 + 1;
        assert_eq!(part.entity.entity_id, part_id);
        assert!(world.get_entity_by_id(part_id).is_none());
    }

    let mut payload = Vec::new();
    let entity_id = VarInt(id + 1);
    SAttack { entity_id }.write_packet_data(&mut payload, &CURRENT_MC_VERSION)?;
    let packet = RawPacket {
        id: SAttack::to_id(CURRENT_MC_VERSION),
        payload: payload.into(),
    };
    let hit_head = || {
        client
            .handle_play_packet(&player, &server, &packet)
            .map_err(|err| err.to_string())
    };
    let health = &dragon.mob_entity.living_entity.health;
    let before = health.load();
    let head: Arc<dyn EntityBase> = dragon.parts[0].clone();
    assert!(player.can_interact_with_entity(dragon.as_ref(), 1.0));
    assert!(!player.can_interact_with_entity(head.as_ref(), 1.0));
    // Charge a bare-handed attack before checking reach. A rejected attack
    // must leave that charge available for the first valid head hit.
    player.last_attacked_ticks.store(5, Relaxed);
    hit_head()?;
    assert_eq!(health.load(), before);
    assert_eq!(player.last_attacked_ticks.load(Relaxed), 5);
    player.get_entity().set_pos(Vector3::new(4.5, 68.0, -8.5));
    hit_head()?;
    assert_eq!(health.load(), before - 8.0);
    assert_eq!(player.last_attacked_ticks.load(Relaxed), 0);
    assert_eq!(player.living_entity.last_attacking_id.load(Relaxed), id);

    world.remove_entity(dragon.as_ref());
    let restored = load_entity_from_nbt(&record, Vector3::default(), &world).ok_or("dragon")?;
    world.spawn_entity_non_save(restored.clone());
    let body = restored.get_entity();
    assert_eq!(body.entity_uuid, dragon.get_entity().entity_uuid);
    let living = restored.get_living_entity().ok_or("living dragon")?;
    // Both an old packet and a retained event target must fail after removal.
    player.last_attacked_ticks.store(100, Relaxed);
    hit_head()?;
    player.attack_from_client(&server, &world, &head);
    assert_eq!(player.last_attacked_ticks.load(Relaxed), 100);
    assert!(!head.damage(head.as_ref(), 8.0, DamageType::PLAYER_ATTACK));
    assert_eq!(living.health.load(), before);
    assert!(!client.is_closed());

    // Older Java clients send body hits as an interaction. A body hit is
    // weaker than a hit to the head or neck.
    player.get_entity().set_pos(PERCH);
    let version = JavaMinecraftVersion::V_1_21_11;
    let mut payload = Vec::new();
    SInteract {
        entity_id: VarInt(body.entity_id + 3),
        r#type: VarInt(ActionType::Attack as i32),
        target_position: None,
        hand: None,
        sneaking: false,
    }
    .write_packet_data(&mut payload, &version)?;
    let attack = SInteract::read(&mut payload.as_slice(), &version)?;
    client.handle_interact(&player, &attack, &server);
    assert_eq!(living.health.load(), before - 3.0);
    assert_eq!(
        player.living_entity.last_attacking_id.load(Relaxed),
        body.entity_id
    );

    world.players.store(Arc::default());
    client.close();
    server.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn explosions_hit_each_dragon_part_without_stacking_on_the_body() -> TestResult {
    use crate::world::{BlockInteraction, Explosion, SimpleExplosionDamageCalculator};

    let dir = tempfile::tempdir()?;
    let (server, world) = end(&dir).await?;
    let dragon = spawn(&world, Vector3::new(0.5, 90.0, 0.5))?;
    let living = &dragon.mob_entity.living_entity;
    // Full exposure at the origin yields 7 * diameter + 1. Large blasts
    // overlap other parts. A small blast has to find the struck part alone.
    for (index, power, expected) in [
        (0, 4.0, 57.0),
        (5, 4.0, 15.25),
        (0, 0.5, 8.0),
        (5, 0.5, 3.0),
    ] {
        let origin = dragon.parts[index].entity.pos.load();
        let before = living.health.load();
        living.hurt_cooldown.store(0, Relaxed);
        let _ = Explosion::new(power, origin, BlockInteraction::Keep).explode(&world);
        assert_eq!(before - living.health.load(), expected, "part {index}");
    }

    let before = living.health.load();
    living.hurt_cooldown.store(0, Relaxed);
    let harmless = SimpleExplosionDamageCalculator::new(false, false, Some(0.0), None);
    let origin = dragon.parts[0].entity.pos.load();
    let _ = Explosion::new(4.0, origin, BlockInteraction::Keep)
        .with_damage_calculator(Arc::new(harmless))
        .explode(&world);
    assert_eq!(living.health.load(), before);
    server.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_the_linked_end_crystal_heals_and_hurts_the_dragon() -> TestResult {
    let dir = tempfile::tempdir()?;
    let (server, world) = end(&dir).await?;
    let dragon = spawn(&world, Vector3::new(0.5, 90.0, 0.5))?;
    let spawn_crystal = |x| {
        let crystal = Arc::new(EndCrystalEntity::new(Entity::new(
            world.clone(),
            Vector3::new(x, 90.0, 0.5),
            &EntityType::END_CRYSTAL,
        )));
        assert!(world.spawn_entity(crystal.clone()));
        crystal
    };
    // Keep both crystals outside the explosion radius of the dragon.
    let near = spawn_crystal(20.5);
    let far = spawn_crystal(-23.5);
    let living = &dragon.mob_entity.living_entity;
    living.set_health(120.0);
    dragon.select_healing_crystal();
    let step = |tick| {
        dragon.get_entity().tick_count.store(tick, Relaxed);
        dragon.tick_crystal_healing();
        living.health.load()
    };
    assert_eq!(step(9), 120.0);
    assert_eq!(step(10), 121.0);
    assert!(far.damage_with_context(far.as_ref(), 1.0, DamageType::EXPLOSION, None, None, None,));
    assert_eq!(living.health.load(), 121.0);
    assert!(!near.damage_with_context(
        near.as_ref(),
        1.0,
        DamageType::EXPLOSION,
        None,
        Some(dragon.as_ref()),
        Some(dragon.as_ref()),
    ));
    assert!(near.damage_with_context(
        near.as_ref(),
        1.0,
        DamageType::PLAYER_ATTACK,
        None,
        None,
        None,
    ));
    assert_eq!(living.health.load(), 111.0);
    assert_eq!(step(20), 111.0);
    server.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wind_charges_and_snowballs_reach_the_perched_head_in_flight() -> TestResult {
    use crate::entity::projectile::{
        ThrownItemEntity, owner::ProjectileOwner, snowball::SnowballEntity,
        wind_charge::WindChargeEntity,
    };

    let dir = tempfile::tempdir()?;
    let (server, world) = end(&dir).await?;
    let dragon = spawn(&world, PERCH)?;
    dragon.get_entity().set_rotation(0.0, 0.0);
    dragon.set_phase(EnderDragonPhase::SitScanning);
    dragon.tick_parts();
    let center = dragon.parts[0].entity.bounding_box.load().get_center();
    let from = center.add_raw(0.0, 0.0, -3.0);
    let health = &dragon.mob_entity.living_entity.health;
    let before = health.load();
    let snowball = SnowballEntity::new(Entity::new(world.clone(), from, &EntityType::SNOWBALL));
    let charge = WindChargeEntity::new_normal(ThrownItemEntity {
        entity: Entity::new(world.clone(), from, &EntityType::WIND_CHARGE),
        owner: ProjectileOwner::none(),
        gravity: 0.0,
    });
    let shots: [Arc<dyn EntityBase>; 2] = [Arc::new(snowball), Arc::new(charge)];
    for shot in shots {
        let entity = shot.get_entity();
        entity.set_velocity(Vector3::new(0.0, 0.0, 5.0));
        assert!(world.spawn_entity(shot.clone()));
        shot.tick(shot.as_ref(), &server);
        assert_eq!(entity.fire_ticks.load(Relaxed), 20);
        assert!(entity.is_removed());
        assert_eq!(health.load(), before);
        assert_eq!(dragon.current_phase(), EnderDragonPhase::SitScanning);
    }
    server.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn end_crystals_restore_fire_without_overwriting_plugin_edits() -> TestResult {
    use crate::plugin::{
        BoxFuture, EventHandler, EventPriority, api::events::block::block_ignite::BlockIgniteEvent,
    };
    use std::sync::{Weak, atomic::AtomicUsize};

    struct Intercept {
        world: Weak<World>,
        pos: BlockPos,
        calls: AtomicUsize,
    }

    impl EventHandler<BlockIgniteEvent> for Intercept {
        fn handle_blocking<'a>(
            &'a self,
            _: &'a Arc<Server>,
            event: &'a mut BlockIgniteEvent,
        ) -> BoxFuture<'a, ()> {
            Box::pin(async move {
                if event.block_pos != self.pos {
                    return;
                }
                assert!(event.player.is_none());
                match self.calls.fetch_add(1, Relaxed) {
                    0 => event.cancelled = true,
                    1 => {
                        if let Some(world) = self.world.upgrade() {
                            world.set_block_state(
                                &self.pos,
                                Block::STONE.default_state.id,
                                BlockFlags::NOTIFY_ALL,
                            );
                        }
                    }
                    2 => assert_eq!(event.igniting_block, &Block::FIRE),
                    _ => assert_eq!(event.igniting_block, &Block::SOUL_FIRE),
                }
            })
        }
    }

    let dir = tempfile::tempdir()?;
    let (server, world) = end(&dir).await?;
    let pos = BlockPos::new(6, 97, 6);
    let hook = Arc::new(Intercept {
        world: Arc::downgrade(&world),
        pos,
        calls: AtomicUsize::new(0),
    });
    server.plugin_manager.register::<BlockIgniteEvent, _>(
        hook.clone(),
        EventPriority::Normal,
        true,
    );
    let crystal = Arc::new(EndCrystalEntity::new(Entity::new(
        world.clone(),
        Vector3::new(6.5, 97.0, 6.5),
        &EntityType::END_CRYSTAL,
    )));
    assert!(world.spawn_entity(crystal.clone()));
    let set = |pos: BlockPos, block: &Block| {
        world.set_block_state(&pos, block.default_state.id, BlockFlags::NOTIFY_ALL);
    };
    set(pos.down(), &Block::OBSIDIAN);
    let tick = || crystal.tick(crystal.as_ref(), &server);
    tick();
    assert!(world.get_block_state(&pos).is_air());
    tick();
    tick();
    assert_eq!(world.get_block(&pos), &Block::STONE);
    assert_eq!(hook.calls.load(Relaxed), 2);
    set(pos, &Block::AIR);
    tick();
    tick();
    assert_eq!(world.get_block(&pos), &Block::FIRE);
    assert_eq!(hook.calls.load(Relaxed), 3);
    set(pos, &Block::AIR);
    set(pos.down(), &Block::SOUL_SOIL);
    tick();
    assert_eq!(world.get_block(&pos), &Block::SOUL_FIRE);
    assert_eq!(hook.calls.load(Relaxed), 4);
    assert!(!crystal.get_entity().is_removed());
    server.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn crystals_leave_overworld_obsidian_unlit() -> TestResult {
    use sculith_util::math::vector2::Vector2;
    use sculith_world::chunk::ChunkData;

    let dir = tempfile::tempdir()?;
    let (server, _) = end(&dir).await?;
    let world = server
        .worlds
        .load()
        .iter()
        .find(|world| world.dragon_fight.is_none())
        .cloned()
        .ok_or("missing overworld")?;
    world
        .level
        .loaded_chunks
        .entry(Vector2::new(0, 0))
        .or_insert_with(|| ChunkData::empty_sync(0, 0));
    let pos = BlockPos::new(6, 97, 6);
    world.set_block_state(
        &pos.down(),
        Block::OBSIDIAN.default_state.id,
        BlockFlags::NOTIFY_ALL,
    );
    world.set_block_state(&pos, Block::AIR.default_state.id, BlockFlags::NOTIFY_ALL);
    let crystal = Arc::new(EndCrystalEntity::new(Entity::new(
        world.clone(),
        Vector3::new(6.5, 97.0, 6.5),
        &EntityType::END_CRYSTAL,
    )));
    assert!(world.spawn_entity(crystal.clone()));
    crystal.tick(crystal.as_ref(), &server);
    assert_eq!(world.get_block(&pos.down()), &Block::OBSIDIAN);
    assert!(world.get_block_state(&pos).is_air());
    server.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn perched_scan_checks_visibility_before_picking_the_nearest_target() -> TestResult {
    use super::phase::{Phase, SitScanningPhase};

    let dir = tempfile::tempdir()?;
    let (server, world) = end(&dir).await?;
    let dragon = spawn(&world, PERCH)?;
    let near = join(&server, &world, PERCH + Vector3::new(12.0, 0.0, 0.0))?;
    let far = join(&server, &world, PERCH + Vector3::new(0.0, 0.0, 30.0))?;
    world
        .players
        .store(Arc::new(vec![near.clone(), far.clone()]));

    near.get_entity().set_invisible(true);
    dragon.set_phase(EnderDragonPhase::SitScanning);
    for _ in 0..99 {
        SitScanningPhase.tick(&dragon);
        assert_eq!(dragon.current_phase(), EnderDragonPhase::SitScanning);
    }
    SitScanningPhase.tick(&dragon);
    assert_eq!(dragon.current_phase(), EnderDragonPhase::Charging);
    assert_eq!(dragon.flight_target(), Some(far.get_entity().pos.load()));

    // A visible player exactly on the scan radius is eligible for breath.
    near.get_entity().set_invisible(false);
    near.get_entity()
        .set_pos(PERCH + Vector3::new(20.0, 0.0, 0.0));
    dragon.set_phase(EnderDragonPhase::SitScanning);
    for _ in 0..26 {
        SitScanningPhase.tick(&dragon);
    }
    assert_eq!(dragon.current_phase(), EnderDragonPhase::SitAttacking);
    Ok(())
}
