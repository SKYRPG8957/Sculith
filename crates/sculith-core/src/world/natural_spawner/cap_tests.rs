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
    from_type(&EntityType::ZOMBIE, pos, world, Uuid::new_v4())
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
    // Only Bedrock owns the west site. The east site is shared with a full player.
    let west = BlockPos::new(-24, 100, 8);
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
    let skeleton = from_type(&EntityType::SKELETON, first, &world, Uuid::new_v4());
    let base = skeleton.get_entity();
    let valley = &Biome::SOUL_SAND_VALLEY;
    base.current_biome.store(Arc::new(valley));
    let near = zombie(&world, 12, 0);
    let far = Vector3::new(400.0, 64.0, 8.0);
    let distant = from_type(&EntityType::SKELETON, far, &world, Uuid::new_v4());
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
