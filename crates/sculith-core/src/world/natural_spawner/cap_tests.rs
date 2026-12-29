use super::*;
use crate::entity::ai::test_support;
use crate::net::bedrock::mixed_content_session;
use sculith_util::text::TextComponent;
use std::convert::Infallible;

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn local_count(state: &SpawnState, id: i32) -> i32 {
    state
        .local_mob_cap_calculator
        .player_mob_counts
        .get(&id)
        .map_or(0, |counts| counts.0[MobCategory::MONSTER.id].load(Relaxed))
}

fn refresh(world: &World) -> Arc<SpawnState> {
    world.update_active_chunks();
    world.spawn_state.load_full()
}

fn clear_actors(world: &World) {
    for actor in world.entities.load_full().iter() {
        world.remove_entity(actor.as_ref());
    }
    let state = world.spawn_state.load();
    assert_eq!(state.ticking_monsters.load(Relaxed), 0);
    let census = &state.mob_category_counts.0[MobCategory::MONSTER.id];
    assert_eq!(census.load(Relaxed), 0);
}

fn zombie(world: &Arc<World>, chunk_x: i32, index: i32) -> Arc<dyn EntityBase> {
    let x = f64::from(chunk_x * 16 + index % 16) + 0.5;
    let z = f64::from(index / 16) + 0.5;
    let pos = Vector3::new(x, 100.0, z);
    tests::natural_monster(world, &EntityType::ZOMBIE, pos)
}

#[tokio::test]
async fn watched_monsters_use_slots_only_while_in_simulation() -> TestResult {
    let folder = tempfile::tempdir()?;
    crate::content::install_for_test(&folder)?;
    let (server, world, [bedrock, java], client) = mixed_content_session(&folder, "all").await;
    let traveler = bedrock.get_entity();
    let monsters = &MobCategory::MONSTER;
    let far = Vector2::new(12, 0);
    let chunk = ChunkData::empty_sync(far.x, far.y);
    world.level.loaded_chunks.insert(far, chunk);
    let _ = world.level.mark_chunks_as_newly_watched(&[far]);
    world.players.store(Arc::new(vec![bedrock.clone()]));
    traveler.set_pos(Vector3::new(8.0, 100.0, 8.0));
    for index in 0..monsters.max {
        world.add_entity_silent(zombie(&world, far.x, index));
    }
    let kept = zombie(&world, far.x, monsters.max);
    kept.get_mob()
        .ok_or("expected a zombie")?
        .get_mob_entity()
        .set_persistence_required();
    let name = TextComponent::text("Kept");
    kept.get_entity().set_custom_name(name);
    world.add_entity_silent(kept.clone());

    // A full cap is visible twelve chunks east but cannot tick or despawn.
    let away = refresh(&world);
    assert!(world.level.is_chunk_watched(&far));
    let count = away.mob_category_counts.0[monsters.id].load(Relaxed);
    assert_eq!(count, monsters.max);
    assert_eq!(away.ticking_monsters.load(Relaxed), 0);
    assert!(away.can_spawn_for_category_global(monsters));
    let near = BlockPos::new(40, 100, 8);
    assert!(away.can_spawn(&EntityType::ZOMBIE, &near, &world));

    // Six chunks away is within 128 blocks but beyond Bedrock's four-chunk
    // simulation distance. A Java player can own that column independently.
    traveler.set_pos(Vector3::new(104.0, 100.0, 8.0));
    let edge = refresh(&world);
    assert_eq!(edge.ticking_monsters.load(Relaxed), 0);
    assert_eq!(local_count(&edge, bedrock.entity_id()), 0);
    let outside = BlockPos::new(200, 100, 8);
    assert!(!edge.can_spawn(&EntityType::ZOMBIE, &outside, &world));

    traveler.set_pos(Vector3::new(8.0, 100.0, 8.0));
    java.get_entity().set_pos(Vector3::new(136.0, 100.0, 8.0));
    world
        .players
        .store(Arc::new(vec![bedrock.clone(), java.clone()]));
    let shared = refresh(&world);
    assert!(shared.can_spawn_for_category_global(monsters));
    assert_eq!(local_count(&shared, bedrock.entity_id()), 0);
    assert_eq!(local_count(&shared, java.entity_id()), monsters.max);
    // At ten chunks the Java player still owns the column even though
    // only the Bedrock player is close enough to trigger a new group.
    let edge = BlockPos::new(-24, 100, 8);
    assert!(!shared.can_spawn(&EntityType::ZOMBIE, &edge, &world));
    let west = BlockPos::new(-40, 100, 8);
    let east = BlockPos::new(72, 100, 8);
    assert!(shared.can_spawn(&EntityType::ZOMBIE, &west, &world));
    assert!(!shared.can_spawn(&EntityType::ZOMBIE, &east, &world));

    world.players.store(Arc::new(vec![bedrock.clone()]));
    for x in [200.0, 8.0, 200.0] {
        traveler.set_pos(Vector3::new(x, 100.0, 8.0));
        let state = refresh(&world);
        assert_eq!(state.can_spawn_for_category_global(monsters), x == 8.0);
        assert_eq!(world.entities.load().len(), monsters.max as usize + 1);
        assert!(!kept.get_entity().is_removed());
    }

    world.players.store(Arc::default());
    clear_actors(&world);
    client.close().await;
    world.level.shutdown().await;
    server.stop();
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn spectator_shares_monster_caps_without_attracting_spawns() -> TestResult {
    let folder = tempfile::tempdir()?;
    crate::content::install_for_test(&folder)?;
    let (server, world, [bedrock, java], client) = mixed_content_session(&folder, "all").await;
    let monsters = &MobCategory::MONSTER;
    let column = Vector2::new(0, 0);
    java.gamemode.store(GameMode::Spectator);
    java.get_entity().set_pos(Vector3::new(8.5, 100.0, 8.5));
    bedrock.gamemode.store(GameMode::Survival);
    bedrock.get_entity().set_pos(Vector3::new(56.5, 100.0, 8.5));
    world.players.store(Arc::new(vec![java.clone()]));
    let solo = refresh(&world);
    let caps = &solo.local_mob_cap_calculator;
    assert_eq!(
        &*caps.players_for(&world, column, true),
        &[java.entity_id()]
    );
    assert!(caps.get_players_near(&world, column).is_empty());
    assert!(!caps.accepts_monster(&world, column));
    assert!(!solo.can_spawn_for_category_global(monsters));

    world
        .players
        .store(Arc::new(vec![bedrock.clone(), java.clone()]));
    let shared = refresh(&world);
    let caps = &shared.local_mob_cap_calculator;
    assert_eq!(
        &*caps.get_players_near(&world, column),
        &[bedrock.entity_id()]
    );
    let area = caps.area(column).ok_or("missing spawn roster")?;
    assert_eq!(area.nearest(8.5, 100.0, 8.5), Some(48.0 * 48.0));
    assert!(caps.accepts_monster(&world, column));
    // Only Java ticks four chunks west of the shared column.
    for _ in 0..monsters.max {
        caps.add_mob(Vector2::new(-4, 0), &world, monsters);
    }
    assert_eq!(local_count(&shared, java.entity_id()), monsters.max);
    assert_eq!(local_count(&shared, bedrock.entity_id()), 0);
    assert!(!caps.accepts_monster(&world, column));
    assert!(shared.can_spawn_for_category_global(monsters));
    world.players.store(Arc::default());
    java.client.java().ok_or("no Java client")?.close();
    client.close().await;
    world.level.shutdown().await;
    server.stop();
    Ok(())
}

#[tokio::test]
async fn removal_releases_the_original_monster_charge_after_movement() -> TestResult {
    let folder = tempfile::tempdir()?;
    let world = test_support::world(&folder);
    let players = tests::roster(&[(8.0, 64.0, 8.0), (200.0, 64.0, 8.0)]);
    let mut state = SpawnState::empty();
    state.set_spawnable_chunk_count(2 * MAGIC_NUMBER);
    state.local_mob_cap_calculator.active_players = Some(Arc::new(players));
    let first = Vector3::new(8.0, 64.0, 8.0);
    let second = Vector3::new(200.0, 64.0, 8.0);
    let skeleton = tests::natural_monster(&world, &EntityType::SKELETON, first);
    let base = skeleton.get_entity();
    let valley = &Biome::SOUL_SAND_VALLEY;
    base.current_biome.store(Arc::new(valley));
    let near = zombie(&world, 12, 0);
    let far = Vector3::new(400.0, 64.0, 8.0);
    let distant = tests::natural_monster(&world, &EntityType::SKELETON, far);
    let far_base = distant.get_entity();
    far_base.current_biome.store(Arc::new(valley));
    for actor in [&skeleton, &near, &distant] {
        state.add_entity(&world, actor.as_ref());
    }
    assert_eq!(state.ticking_monsters.load(Relaxed), 2);
    assert_eq!((local_count(&state, 0), local_count(&state, 1)), (1, 1));
    let pos = BlockPos::floored_v(first);
    let charges = &state.spawn_potential;
    let potential = |p| charges.get_potential_energy_change(&p, 1.0);
    assert!(potential(pos).is_infinite());
    // All live actors still contribute to biome density.
    let far_pos = BlockPos::floored_v(far);
    assert!(potential(far_pos).is_infinite());

    // Moving into a player's area cannot free another actor's slot.
    far_base.set_pos(second);
    state.remove_entity(&world, distant.as_ref());
    assert!(potential(far_pos).is_finite());
    assert_eq!(state.ticking_monsters.load(Relaxed), 2);
    assert_eq!(local_count(&state, 1), 1);

    base.set_pos(second);
    base.current_biome.store(Arc::new(&Biome::PLAINS));
    state.remove_entity(&world, skeleton.as_ref());
    assert_eq!(local_count(&state, 0), 0);
    assert_eq!(local_count(&state, 1), 1);
    assert_eq!(potential(pos), 0.0);
    near.get_entity().set_pos(far);
    state.remove_entity(&world, near.as_ref());
    assert_eq!(state.ticking_monsters.load(Relaxed), 0);
    assert_eq!(local_count(&state, 1), 0);
    let count = &state.mob_category_counts.0[MobCategory::MONSTER.id];
    assert_eq!(count.load(Relaxed), 0);
    world.level.shutdown().await;
    Ok(())
}

// The first X roll moves two blocks east. Later offsets cancel so a second
// group returns to the vacant origin. Both rolls select a blaze on the bridge.
struct FirstGroupOffset(u8);

impl FirstGroupOffset {
    fn byte(&mut self) -> u8 {
        self.0 = self.0.saturating_add(1);
        if self.0 == 2 { 0x80 } else { 0x40 }
    }
}

impl rand::TryRng for FirstGroupOffset {
    type Error = Infallible;

    fn try_next_u32(&mut self) -> Result<u32, Self::Error> {
        Ok(u32::from_ne_bytes([self.byte(); 4]))
    }

    fn try_next_u64(&mut self) -> Result<u64, Self::Error> {
        Ok(u64::from_ne_bytes([self.byte(); 8]))
    }

    fn try_fill_bytes(&mut self, dst: &mut [u8]) -> Result<(), Self::Error> {
        dst.fill(self.byte());
        Ok(())
    }
}

#[tokio::test]
async fn fortress_cluster_rechecks_the_last_local_and_global_slots() -> TestResult {
    let monsters = &MobCategory::MONSTER;
    let west = Vector2::new(-93, 1);
    let east = Vector2::new(-83, 1);
    let chunks = crate::world::natural_spawn_chunk_count([west, east].into_iter());
    let limit = monsters.max * chunks / MAGIC_NUMBER;
    // First exhaust only the west player's allowance, then only the world limit.
    let full = monsters.max - 1;
    for (left, right) in [(full, 0), (limit - monsters.max, full)] {
        let folder = tempfile::tempdir()?;
        let world = test_support::world_in_dimension(&folder, Dimension::THE_NETHER);
        let origin = BlockPos::new(-1518, 55, 27);
        let shifted = BlockPos::new(-1516, 55, 27);
        let chunk = tests::structure_column(&world, origin)?;
        for x in [2, 4] {
            chunk.set_block_absolute_y(x, 54, 11, Block::NETHER_BRICKS.default_state.id);
        }
        assert!(tests::eligible(&world, &origin, &EntityType::BLAZE));
        assert!(tests::eligible(&world, &shifted, &EntityType::BLAZE));

        let players = tests::roster(&[(-1480.0, 55.0, 24.0), (-1320.0, 55.0, 24.0)]);
        let mut state = SpawnState::empty();
        state.set_spawnable_chunk_count(chunks);
        state.local_mob_cap_calculator.active_players = Some(Arc::new(players));
        let state = Arc::new(state);
        world.spawn_state.store(state.clone());
        for (column, count) in [(west, left), (east, right)] {
            for index in 0..count {
                world.add_entity_silent(zombie(&world, column.x, index));
            }
        }
        assert_eq!(local_count(&state, 0), left);
        assert_eq!(local_count(&state, 1), right);
        assert!(state.can_spawn(&EntityType::BLAZE, &origin, &world));
        let column = origin.chunk_position();
        spawn_cluster(
            monsters,
            &world,
            origin,
            column,
            &state,
            false,
            state.local_mob_cap_calculator.area(column),
            &mut FirstGroupOffset(0),
        );
        let live = world.entities.load_full();
        assert_eq!(live.len(), (left + right + 1) as usize);
        let blaze = live.last().ok_or("missing natural blaze")?.get_entity();
        assert_eq!(blaze.entity_type, &EntityType::BLAZE);
        assert_eq!(blaze.block_pos.load(), shifted);
        assert_eq!(local_count(&state, 0), left + 1);
        assert!(!state.can_spawn(&EntityType::BLAZE, &origin, &world));
        assert_eq!(state.can_spawn_for_category_global(monsters), right == 0);
        clear_actors(&world);
        world.level.shutdown().await;
    }
    Ok(())
}

#[tokio::test]
async fn ticking_squares_share_slots_without_extending_the_spawn_radius() -> TestResult {
    let directory = tempfile::tempdir()?;
    let world = test_support::world(&directory);
    let monsters = &MobCategory::MONSTER;
    let player = |entity_id, x, z, simulation_distance| ActiveSpawnPlayer {
        entity_id,
        spectator: false,
        simulation_distance,
        pos: Vector3::new(x, 64.0, z),
    };
    for crowd in [0, 32] {
        // At distance nine a player at chunk 7 can own chunk 16. These
        // columns used to fall two cells apart in the eight-chunk index.
        for (sim, origin, edge) in [(6, 0, 6), (9, 7, 16)] {
            let start = origin * 16;
            let target = edge * 16;
            let mid = f64::from(start) + 8.5;
            let corner = Vector2::new(edge, edge);
            let mut players = vec![player(1, mid, mid, sim)];
            for id in 0..crowd {
                players.push(player(id + 3, -4096.0, -4096.0, sim));
            }
            let caps_for = |active| LocalMobCapCalculator {
                active_players: Some(Arc::new(SpawnRoster::new(active, true))),
                per_player_monsters: true,
                ..Default::default()
            };
            let one = caps_for(players.clone());
            assert_eq!(&*one.players_for(&world, corner, true), &[1]);
            assert!(!one.accepts_monster(&world, corner));
            let x = f64::from(target) + 8.5;
            players.push(player(2, x, x - 48.0, sim));
            let shared = caps_for(players.clone());
            assert_eq!(&*shared.players_for(&world, corner, true), &[1, 2]);
            assert!(shared.accepts_monster(&world, corner));
            for _ in 0..monsters.max {
                shared.add_mob(Vector2::new(origin - 1, origin), &world, monsters);
            }
            assert!(shared.has_room(2, monsters));
            assert!(!shared.can_spawn(monsters, &world, corner));
            assert!(!shared.accepts_monster(&world, corner));
            let beyond = Vector2::new(edge + 1, edge);
            assert_eq!(&*shared.players_for(&world, beyond, true), &[2]);
            assert!(shared.accepts_monster(&world, beyond));

            // Crossing west of the origin includes the negative X boundary.
            players[0].pos.x = f64::from(start) - 0.5;
            assert_eq!(&*caps_for(players).players_for(&world, corner, true), &[2]);
        }
    }
    Ok(())
}

/// Paper 26.4.1 build 93, two players. Move the west player across X=0
/// and the zombie across the last simulated chunk of each square. A fixed
/// observer in the east must retain the charge even when the west loses it.
#[tokio::test]
async fn monster_charges_follow_each_players_simulation_edge() -> TestResult {
    let directory = tempfile::tempdir()?;
    let world = test_support::world(&directory);
    let actor = tests::natural_monster(&world, &EntityType::ZOMBIE, Vector3::new(8.5, 180.0, 8.5));
    // simulation distance, west X, zombie X/Z, west's share
    for (distance, west, x, z, share) in [
        (9, 8.5, 120.5, 8.5, 1),
        (9, 8.5, 136.5, 8.5, 1),
        (9, 8.5, 152.5, 8.5, 1),
        (9, 8.5, 152.5, 152.5, 1),
        (9, 8.5, 168.5, 8.5, 0),
        (6, 8.5, 104.5, 104.5, 1),
        (6, 0.5, 104.5, 104.5, 1),
        (6, -0.5, 104.5, 104.5, 0),
        (6, 8.5, 111.5, 104.5, 1),
        (6, 8.5, 112.5, 104.5, 0),
        (9, -0.5, 120.5, 8.5, 1),
        (9, 8.5, 136.5, 136.5, 1),
        (9, 8.5, 159.5, 8.5, 1),
        (9, 8.5, 160.5, 8.5, 0),
    ] {
        let player = |entity_id, x, z| ActiveSpawnPlayer {
            entity_id,
            spectator: false,
            simulation_distance: distance,
            pos: Vector3::new(x, 180.0, z),
        };
        let players = vec![player(1, west, 8.5), player(2, 104.5, 56.5)];
        let caps = LocalMobCapCalculator {
            active_players: Some(Arc::new(SpawnRoster::new(players, true))),
            per_player_monsters: true,
            ..Default::default()
        };
        let state = SpawnState::with_caps(289, caps);
        actor.get_entity().set_pos(Vector3::new(x, 180.0, z));
        state.add_entity(&world, actor.as_ref());
        let counts = || [local_count(&state, 1), local_count(&state, 2)];
        assert_eq!(
            counts(),
            [share, 1],
            "sim {distance} west {west} mob {x} {z}"
        );
        assert_eq!(state.ticking_monsters.load(Relaxed), 1);
        state.remove_entity(&world, actor.as_ref());
        assert_eq!(counts(), [0, 0]);
        assert_eq!(state.ticking_monsters.load(Relaxed), 0);
    }
    Ok(())
}
