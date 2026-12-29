use super::*;
use crate::data::VanillaData;
use crate::entity::Entity;
use crate::entity::mob::spawn::RANDOM_SPAWN_BONUS_ID;
use crate::net::java::{JavaClient, pending::PendingConnection};
use crate::net::{ClientPlatform, GameProfile, PacketRateLimiter, PlayerConfig};
use crate::plugin::entity::creature_spawn::CreatureSpawnEvent;
use crate::plugin::entity::entity_spawn::EntitySpawnEvent;
use crate::plugin::{BoxFuture, EventHandler, EventPriority};
use crate::server::Server;
use crate::world::{WorldPortal, spawn_list_for_tick};
use rand::{SeedableRng, rngs::StdRng};
use sculith_config::{AdvancedConfiguration, BasicConfiguration, TelemetryConfig};
use sculith_data::attributes::Attributes;
use sculith_data::structures::{StructureKeys, StructureSet};
use sculith_util::world_seed::Seed;
use sculith_world::chunk_system::worker_logic::{RecvChunk, io_read_work};
use sculith_world::chunk_system::{Chunk, StagedChunkEnum, generate_single_chunk};
use sculith_world::generation::generator::structure_finder::find_nearest_structure_start;
use std::convert::Infallible;
use tempfile::TempDir;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

// Seed-zero columns in the structure starts fixture.
const FORTRESS: Vector2<i32> = Vector2::new(-95, 1);
const MONUMENT: Vector2<i32> = Vector2::new(-71, -15);

fn outpost(world: &World) -> TestResult<Vector2<i32>> {
    let (tower, _) = find_nearest_structure_start(
        BlockPos::new(0, 0, 0),
        &StructureSet::PILLAGER_OUTPOSTS,
        &[StructureKeys::PillagerOutpost],
        8,
        &world.level.world_gen(),
    )
    .ok_or("no seed-zero outpost within eight placement regions")?;
    Ok(tower.chunk_position())
}

async fn open(directory: &TempDir) -> TestResult<Arc<Server>> {
    let basic = BasicConfiguration {
        seed: Seed(0),
        vanilla_modules: "all".into(),
        packs_directory: directory.path().join("packs"),
        default_level_name: directory
            .path()
            .join("world")
            .to_string_lossy()
            .into_owned(),
        allow_chat_reports: false,
        allow_nether: true,
        allow_end: false,
        ..BasicConfiguration::default()
    };
    let mut advanced = AdvancedConfiguration::default();
    advanced.networking.bedrock.online_mode = false;
    advanced.advancement.enabled = false;
    let server = Server::new(
        basic,
        advanced,
        TelemetryConfig::default(),
        VanillaData::default(),
        Vec::new(),
    )
    .await?;
    assert!(server.content.full_vanilla);
    Ok(server)
}

// Stay within one generated column and the same height range as sample_origin.
// Require covered water so the guardian's open-sky penalty cannot affect the test.
fn spawn_site(
    world: &Arc<World>,
    chunk: &ChunkData,
    kind: &'static EntityType,
) -> TestResult<BlockPos> {
    let west = chunk.x << 4;
    let north = chunk.z << 4;
    for x in west..west + 16 {
        for z in north..north + 16 {
            let top = chunk
                .heightmap
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get(ChunkHeightmapType::WorldSurface, x, z, world.min_y);
            for y in (world.min_y + 1..=top + 1).rev() {
                let pos = BlockPos::new(x, y, z);
                if chunk.structure_spawners_at(pos, kind.category.id).is_none() {
                    continue;
                }
                if kind == &EntityType::GUARDIAN {
                    let roof = world.get_block_state(&pos.up().up());
                    if roof.is_liquid() || roof.opacity == 0 || y + 2 >= world.sea_level {
                        continue;
                    }
                }
                if kind == &EntityType::WITHER_SKELETON
                    && world.get_block(&pos.down()) != &Block::NETHER_BRICKS
                {
                    continue;
                }
                let state = origin_state(world, chunk, pos);
                if !state.is_solid_block()
                    && !state.is_full_cube()
                    && tests::eligible(world, &pos, kind)
                {
                    return Ok(pos);
                }
            }
        }
    }
    let name = kind.resource_name;
    Err(format!("no natural {name} site in column at {west}, {north}").into())
}

fn lit_column(world: &Arc<World>, column: Vector2<i32>) -> TestResult<Arc<ChunkData>> {
    // Generate terrain, structure blocks and lighting. Skip the separate
    // generation-time mob pass to isolate natural spawns (including guardians).
    let mut chunk = generate_single_chunk(
        &world.level.world_gen(),
        &WorldPortal(world.clone()),
        column.x,
        column.y,
        StagedChunkEnum::Lighting,
    );
    let Chunk::Proto(proto) = &mut chunk else {
        return Err("expected a lit proto chunk".into());
    };
    proto.stage = StagedChunkEnum::Full;
    chunk.upgrade_to_level_chunk(&world.dimension, &world.get_lighting_config());
    let Chunk::Level(chunk) = chunk else {
        return Err("expected full chunk".into());
    };
    world.level.loaded_chunks.insert(column, chunk.clone());
    Ok(chunk)
}

async fn generate(
    world: &Arc<World>,
    column: Vector2<i32>,
    kind: &'static EntityType,
) -> TestResult<BlockPos> {
    let chunk = lit_column(world, column)?;
    let site = spawn_site(world, &chunk, kind)?;
    world.level.write_chunks(vec![(column, chunk)]).await;
    Ok(site)
}

async fn reload(world: &World, pos: BlockPos) -> TestResult {
    let column = pos.chunk_position();
    assert!(!world.level.is_chunk_loaded(&column));
    // Use the actual read worker, closing the request queue after one column.
    // A missing save would yield a proto chunk and must fail before generation.
    let (requests, queue) = tokio::sync::mpsc::channel(1);
    requests.send(vec![column]).await?;
    drop(requests);
    let (send, received) = crossbeam::channel::bounded(1);
    io_read_work(
        Arc::new(tokio::sync::Mutex::new(queue)),
        send,
        world.level.clone(),
        Arc::default(),
    )
    .await;
    let (loaded, RecvChunk::IO(Chunk::Level(chunk))) = received.try_recv()? else {
        return Err("expected saved full chunk without regeneration".into());
    };
    assert_eq!(loaded, column);
    world.level.loaded_chunks.insert(column, chunk);
    Ok(())
}

// Identical offset rolls cancel, pinning every attempt to one block. The
// quarter and five-eighths rolls land in the blaze and wither skeleton bands
// of the fortress table (total weight 28), respectively.
struct FixedRoll(u8);

impl rand::TryRng for FixedRoll {
    type Error = Infallible;

    fn try_next_u32(&mut self) -> Result<u32, Self::Error> {
        Ok(u32::from_ne_bytes([self.0; 4]))
    }

    fn try_next_u64(&mut self) -> Result<u64, Self::Error> {
        Ok(u64::from_ne_bytes([self.0; 8]))
    }

    fn try_fill_bytes(&mut self, dst: &mut [u8]) -> Result<(), Self::Error> {
        dst.fill(self.0);
        Ok(())
    }
}

#[test]
fn nether_spawn_weights_cover_the_biome_rolls_without_changing_group_sizes() -> TestResult {
    let entries = Biome::NETHER_WASTES.spawners.monster;
    let total: u32 = entries.iter().map(|entry| entry.weight).sum();
    assert_eq!(total, 168);
    // The five entries have widths 50, 100, 2, 1 and 15. Sample a roll
    // in each interval, including the single slot reserved for an enderman.
    for (roll, expected) in [
        (0, "minecraft:ghast"),
        (70, "minecraft:ghast"),
        (80, "minecraft:zombified_piglin"),
        (225, "minecraft:zombified_piglin"),
        (229, "minecraft:magma_cube"),
        (231, "minecraft:enderman"),
        (240, "minecraft:piglin"),
    ] {
        let chosen = weighted_spawner(entries, &mut FixedRoll(roll)).ok_or("empty nether table")?;
        assert_eq!(chosen.r#type, expected, "roll {roll}");
    }
    let group = weighted_spawner(Biome::CRIMSON_FOREST.spawners.monster, &mut FixedRoll(64))
        .ok_or("missing crimson forest entry")?;
    assert_eq!(
        (group.r#type, group.min_count, group.max_count),
        ("minecraft:hoglin", 3, 4)
    );
    assert!(weighted_spawner(&[], &mut FixedRoll(0)).is_none());
    Ok(())
}

fn attempt(world: &Arc<World>, pos: BlockPos, roll: u8) {
    let category = &MobCategory::MONSTER;
    assert_eq!(world.level.seed.0, 0);
    let column = pos.chunk_position();
    let Vector3 { x, y, z } = pos.0;
    let player = (f64::from(x + 40), f64::from(y), f64::from(z));
    let mut state = SpawnState::empty();
    state.set_spawnable_chunk_count(MAGIC_NUMBER);
    state.local_mob_cap_calculator.active_players = Some(Arc::new(tests::roster(&[player])));
    let state = Arc::new(state);
    world.spawn_state.store(state.clone());
    let categories = spawn_list_for_tick(world, &state, true, true);
    assert!(categories.contains(&category));
    assert!(state.can_spawn_for_category_local(world, category, column));
    spawn_cluster(
        category,
        world,
        pos,
        column,
        &state,
        false,
        state.local_mob_cap_calculator.area(column),
        &mut FixedRoll(roll),
    );
}

fn monster_count(world: &World) -> i32 {
    let state = world.spawn_state.load();
    state.mob_category_counts.0[MobCategory::MONSTER.id].load(Relaxed)
}

fn check_spawn(world: &Arc<World>, pos: BlockPos, kind: &'static EntityType) -> TestResult {
    let roll = if kind == &EntityType::WITHER_SKELETON {
        0xa0
    } else {
        0x40
    };
    attempt(world, pos, roll);
    // Every subsequent attempt hits the first actor's occupied bounding box.
    let entities = world.entities.load_full();
    assert_eq!(entities.len(), 1, "{} at {pos:?}", kind.resource_name);
    let actor = &entities[0];
    let base = actor.get_entity();
    assert_eq!(base.entity_type, kind);
    assert_eq!(base.block_pos.load(), pos);
    assert!(world.entity_tracker.has_entity_with_id(base.entity_id));
    assert_eq!(monster_count(world), 1);
    let living = actor.get_living_entity().ok_or("expected a living mob")?;
    let finalized = living
        .attributes
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(&Attributes::FOLLOW_RANGE.id)
        .is_some_and(|range| {
            range
                .modifiers
                .iter()
                .any(|modifier| modifier.id == RANDOM_SPAWN_BONUS_ID)
        });
    assert!(finalized);
    world.remove_entity(actor.as_ref());
    assert_eq!(monster_count(world), 0);
    assert!(world.entities.load().is_empty());
    Ok(())
}

#[derive(Default)]
struct Veto {
    creature: AtomicI32,
    entity: AtomicI32,
}

impl EventHandler<EntitySpawnEvent> for Veto {
    fn handle_blocking<'a>(
        &'a self,
        _: &'a Arc<Server>,
        event: &'a mut EntitySpawnEvent,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            let id = event.entity_id;
            assert!(!event.world.entity_tracker.has_entity_with_id(id));
            self.entity.store(id, Relaxed);
            event.cancelled = true;
        })
    }
}

impl EventHandler<CreatureSpawnEvent> for Veto {
    fn handle_blocking<'a>(
        &'a self,
        _: &'a Arc<Server>,
        event: &'a mut CreatureSpawnEvent,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            assert_eq!(event.spawn_reason, "natural");
            assert_eq!(event.entity_type, "blaze");
            assert!(event.player.is_none());
            self.creature.store(event.entity_id, Relaxed);
            event.cancelled = true;
        })
    }
}

fn check_vetoes(server: &Server, world: &Arc<World>, bridge: BlockPos) {
    let hooks = Arc::new(Veto::default());
    let manager = &server.plugin_manager;
    manager.register::<EntitySpawnEvent, _>(hooks.clone(), EventPriority::Normal, true);
    attempt(world, bridge, 0x40);
    let entity = hooks.entity.load(Relaxed);
    assert_ne!(entity, 0);
    assert!(!world.entity_tracker.has_entity_with_id(entity));
    assert!(world.entities.load().is_empty());
    assert_eq!(monster_count(world), 0);

    manager.register::<CreatureSpawnEvent, _>(hooks.clone(), EventPriority::Normal, true);
    attempt(world, bridge, 0x40);
    let creature = hooks.creature.load(Relaxed);
    assert_ne!(creature, 0);
    assert_eq!(hooks.entity.load(Relaxed), entity);
    assert!(!world.entity_tracker.has_entity_with_id(creature));
    assert!(world.entities.load().is_empty());
    assert_eq!(monster_count(world), 0);
}

fn survival_player(
    server: &Arc<Server>,
    world: &Arc<World>,
    column: Vector2<i32>,
) -> TestResult<Arc<Player>> {
    let (stream, _peer) = tokio::io::duplex(4096);
    let (read, write) = tokio::io::split(stream);
    let pending = PendingConnection::from_transport(
        Box::new(read),
        Box::new(write),
        "127.0.0.1:0".parse()?,
        1,
        PacketRateLimiter::new(false, 0.0, 0.0),
        Arc::downgrade(server),
    );
    let profile = GameProfile {
        id: Uuid::new_v4(),
        name: "Explorer".into(),
        properties: ArcCell::default(),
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
    // The entire column is outside the 24-block exclusion and inside simulation.
    let x = f64::from((column.x << 4) + 48);
    let z = f64::from((column.y << 4) + 8);
    player.get_entity().set_pos(Vector3::new(x, 64.0, z));
    world.players.store(Arc::new(vec![player.clone()]));
    world.update_active_chunks();
    Ok(player)
}

// Replay only the first candidate after a normal pass. Later candidates can
// depend on unrelated mobs' light checks or open-water guardian rolls.
fn is_first_candidate(world: &World, chunk: &ChunkData, seed: u64, base: &Entity) -> bool {
    let kind = base.entity_type;
    let pos = base.block_pos.load();
    let column = Vector2::new(chunk.x, chunk.z);
    let origin_seed = StdRng::seed_from_u64(seed).random();
    let mut origins = Xoroshiro::from_seed(origin_seed);
    let origin = sample_origin(world.min_y, column, chunk, &mut origins);
    let mut group = StdRng::seed_from_u64(seed + 1);
    if group.random::<f32>() == 0.0 {
        return false;
    }
    let mut offset = || group.random_range(0..6) - group.random_range(0..6);
    let first = BlockPos::new(origin.0.x + offset(), origin.0.y, origin.0.z + offset());
    if pos != first || pos == origin || pos.chunk_position() != column {
        return false;
    }
    let Some(table) = chunk.structure_spawners_at(pos, MobCategory::MONSTER.id) else {
        return false;
    };
    let Some(selected) = weighted_spawner(table, &mut group) else {
        return false;
    };
    if selected.r#type.strip_prefix("minecraft:") != Some(kind.resource_name) {
        return false;
    }

    if kind == &EntityType::GUARDIAN {
        let covered = (pos.0.y + 1..world.sea_level).any(|y| {
            let block = world.get_block_state(&BlockPos::new(pos.0.x, y, pos.0.z));
            !block.is_liquid() && block.opacity > 0
        });
        if !covered {
            return false;
        }
        assert!(world.get_fluid(&pos).has_tag(&MINECRAFT_WATER));
        assert!(world.get_fluid(&pos.down()).has_tag(&MINECRAFT_WATER));
    } else if kind == &EntityType::PILLAGER {
        assert!(world.get_block_light_level(&pos).is_some_and(|n| n <= 8));
        assert!(is_valid_spawn_floor(
            world.get_block_state(&pos.down()),
            kind
        ));
    } else {
        if world.get_block(&pos.down()) != &Block::NETHER_BRICKS {
            return false;
        }
        if kind == &EntityType::WITHER_SKELETON {
            assert_eq!(world.get_sky_light_level(&pos), 0);
            assert!(world.get_max_local_raw_brightness(&pos) <= 7);
        }
    }
    assert!(world.is_space_empty(base.bounding_box.load()));
    assert!(world.entity_tracker.has_entity_with_id(base.entity_id));
    true
}

fn sample_monsters(
    server: &Arc<Server>,
    world: &Arc<World>,
    column: Vector2<i32>,
    expected: &[&'static EntityType],
) -> TestResult {
    assert_eq!(world.level.seed.0, 0);
    let chunk = lit_column(world, column)?;
    let player = survival_player(server, world, column)?;
    let state = world.spawn_state.load_full();
    let monsters = &MobCategory::MONSTER;
    let categories = spawn_list_for_tick(world, &state, false, true);
    assert_eq!(categories, [monsters]);
    assert_eq!(state.spawnable_chunk_count, MAGIC_NUMBER);
    assert!(
        world
            .active_chunks
            .read()
            .map_err(|_| "active chunks")?
            .contains(&column)
    );
    assert!(state.can_spawn_for_category_local(world, monsters, column));
    let check_counts = |count| {
        let local = state
            .local_mob_cap_calculator
            .player_mob_counts
            .get(&player.entity_id())
            .map_or(0, |counts| counts.0[monsters.id].load(Relaxed));
        assert_eq!(local, count);
        assert_eq!(state.ticking_monsters.load(Relaxed), count);
        assert_eq!(monster_count(world), count);
    };
    check_counts(0);
    let mut missing = expected.to_vec();
    // Each pass gets fresh origin and group streams. Removing its actors
    // keeps a random earlier group from consuming the next pass's sites.
    for pass in 0..131_072 {
        let seed = pass * 2;
        let mut stream = seed;
        spawn_for_chunk_with(world, column, &chunk, &state, &categories, false, || {
            let random = StdRng::seed_from_u64(stream);
            stream += 1;
            random
        });
        let live = world.entities.load_full();
        let Some(first) = live.first() else {
            continue;
        };
        let base = first.get_entity();
        let kind = base.entity_type;
        if missing.contains(&kind) && is_first_candidate(world, &chunk, seed, base) {
            let charges = state.monster_charges.lock().map_err(|_| "charges")?;
            assert!(charges.contains_key(&base.entity_id));
            let count = i32::try_from(charges.len())?;
            drop(charges);
            assert!((1..=monsters.max).contains(&count));
            check_counts(count);
            missing.retain(|candidate| *candidate != kind);
        }
        for actor in live.iter() {
            world.remove_entity(actor.as_ref());
        }
        check_counts(0);
        if missing.is_empty() {
            break;
        }
    }
    world.players.store(Arc::default());
    world.update_active_chunks();
    let empty = world.spawn_state.load();
    assert!(!empty.can_spawn_for_category_local(world, monsters, column));
    assert!(!empty.can_spawn_for_category_global(monsters));
    player.client.java().ok_or("missing Java client")?.close();
    if let Some(kind) = missing.first() {
        return Err(format!("no sampled {} in {column:?}", kind.resource_name).into());
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn survival_roster_samples_seed_zero_structure_monsters() -> TestResult {
    let directory = tempfile::tempdir()?;
    crate::content::install_for_test(&directory)?;
    let server = open(&directory).await?;
    let overworld = server.get_world_from_dimension(&Dimension::OVERWORLD);
    let nether = server.get_world_from_dimension(&Dimension::THE_NETHER);
    sample_monsters(
        &server,
        &nether,
        FORTRESS,
        &[&EntityType::BLAZE, &EntityType::WITHER_SKELETON],
    )?;
    sample_monsters(&server, &overworld, MONUMENT, &[&EntityType::GUARDIAN])?;
    let tower = outpost(&overworld)?;
    sample_monsters(&server, &overworld, tower, &[&EntityType::PILLAGER])?;
    server.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn full_pack_structure_clusters_survive_reopening_seed_zero() -> TestResult {
    let directory = tempfile::tempdir()?;
    crate::content::install_for_test(&directory)?;
    let server = open(&directory).await?;
    let overworld = server.get_world_from_dimension(&Dimension::OVERWORLD);
    let nether = server.get_world_from_dimension(&Dimension::THE_NETHER);
    let tower = outpost(&overworld)?;
    let bridge = generate(&nether, FORTRESS, &EntityType::WITHER_SKELETON).await?;
    let ocean = generate(&overworld, MONUMENT, &EntityType::GUARDIAN).await?;
    let post = generate(&overworld, tower, &EntityType::PILLAGER).await?;
    check_spawn(&nether, bridge, &EntityType::BLAZE)?;
    check_spawn(&nether, bridge, &EntityType::WITHER_SKELETON)?;
    check_spawn(&overworld, ocean, &EntityType::GUARDIAN)?;
    check_spawn(&overworld, post, &EntityType::PILLAGER)?;
    check_vetoes(&server, &nether, bridge);
    server.shutdown().await;
    drop(server);

    let reopened = open(&directory).await?;
    let overworld = reopened.get_world_from_dimension(&Dimension::OVERWORLD);
    let nether = reopened.get_world_from_dimension(&Dimension::THE_NETHER);
    reload(&nether, bridge).await?;
    reload(&overworld, ocean).await?;
    reload(&overworld, post).await?;
    check_spawn(&nether, bridge, &EntityType::BLAZE)?;
    check_spawn(&nether, bridge, &EntityType::WITHER_SKELETON)?;
    check_spawn(&overworld, ocean, &EntityType::GUARDIAN)?;
    check_spawn(&overworld, post, &EntityType::PILLAGER)?;
    reopened.shutdown().await;
    Ok(())
}

// Only the player's platform is loaded during the reset. Every mob is within
// 32 blocks, so neither distance nor the random despawn roll can free a slot.
fn fill_monster_cap(world: &Arc<World>, player: &Player) -> TestResult {
    use crate::entity::mob::zombie::zombie_villager::ZombieVillagerEntity;
    use sculith_util::text::TextComponent;

    let chunk = tests::structure_column(world, player.get_entity().block_pos.load())?;
    for x in 0..16 {
        for z in 0..16 {
            chunk.set_block_absolute_y(x, 63, z, Block::STONE.default_state.id);
        }
    }
    let position = |i: i32| {
        let x = f64::from(i % 12) + 1.5;
        let z = f64::from(i / 12) - 6.5;
        player.position() + Vector3::new(x, 0.0, z)
    };
    let patient = ZombieVillagerEntity::new(Entity::new(
        world.clone(),
        position(0),
        &EntityType::ZOMBIE_VILLAGER,
    ));
    EntitySpawnReason::Natural.record_origin(patient.as_ref());
    patient.start_converting(None, 200);
    assert!(patient.is_converting());
    world.add_entity_silent(patient);

    let mut kinds = [
        &EntityType::BLAZE,
        &EntityType::WITHER_SKELETON,
        &EntityType::GUARDIAN,
        &EntityType::PILLAGER,
        &EntityType::WARDEN,
        &EntityType::HOGLIN,
        &EntityType::PIGLIN_BRUTE,
        &EntityType::ZOMBIFIED_PIGLIN,
        &EntityType::PIGLIN,
        &EntityType::SHULKER,
    ]
    .into_iter();
    let cap = MobCategory::MONSTER.max;
    for i in 1..cap {
        let kind = kinds.next().unwrap_or(&EntityType::ZOMBIE);
        world.add_entity_silent(tests::natural_monster(world, kind, position(i)));
    }
    let named = tests::natural_monster(world, &EntityType::ZOMBIE, position(cap));
    let name = TextComponent::text("Keeper");
    named.get_entity().set_custom_name(name);
    named
        .get_mob()
        .ok_or("expected a zombie")?
        .get_mob_entity()
        .set_persistence_required();
    world.add_entity_silent(named);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn full_pack_fortress_uses_the_last_local_slot_across_overlapping_spawn_areas() -> TestResult
{
    let directory = tempfile::tempdir()?;
    crate::content::install_for_test(&directory)?;
    let server = open(&directory).await?;
    let world = server.get_world_from_dimension(&Dimension::THE_NETHER);
    let west = survival_player(&server, &world, FORTRESS)?;
    // Separate the two simulation squares at each player's position, while
    // keeping the eight-chunk spawn areas overlapped between them.
    let distance = i32::from(chunker::simulation_distance(&west, &server.advanced_config));
    let east = survival_player(
        &server,
        &world,
        Vector2::new(FORTRESS.x + distance + 1, FORTRESS.y),
    )?;
    world
        .players
        .store(Arc::new(vec![east.clone(), west.clone()]));

    // Leave one local slot on either side. All existing monsters stay
    // outside the other player's 128-block radius for the entire pass.
    let monsters = &MobCategory::MONSTER;
    let existing = monsters.max - 1;
    let position = |player: &Player, sign: f64, i: i32| {
        let dx = f64::from(i % 12) + 1.5;
        let dz = f64::from(i / 12) - 3.0;
        player.position() + Vector3::new(sign * dx, 0.0, dz)
    };
    for (player, sign) in [(&west, -1.0), (&east, 1.0)] {
        for i in 0..existing {
            let pos = position(player, sign, i);
            world.add_entity_silent(tests::natural_monster(&world, &EntityType::ZOMBIE, pos));
        }
    }
    world.update_active_chunks();
    let state = world.spawn_state.load_full();
    let local = |player: &Player| {
        state
            .local_mob_cap_calculator
            .player_mob_counts
            .get(&player.entity_id())
            .map_or(0, |counts| counts.0[monsters.id].load(Relaxed))
    };
    assert_eq!(local(&west), existing);
    assert_eq!(local(&east), existing);
    assert_eq!(state.ticking_monsters.load(Relaxed), 2 * existing);
    let area_cap = monsters.max * state.spawnable_chunk_count / MAGIC_NUMBER;
    assert!(area_cap < 2 * existing);
    assert_eq!(spawn_list_for_tick(&world, &state, false, true), [monsters]);
    let chunk = lit_column(&world, FORTRESS)?;
    let bridge = spawn_site(&world, &chunk, &EntityType::WITHER_SKELETON)?;
    spawn_cluster(
        monsters,
        &world,
        bridge,
        FORTRESS,
        &state,
        false,
        state.local_mob_cap_calculator.area(FORTRESS),
        &mut FixedRoll(0x40),
    );
    let actors = world.entities.load_full();
    let blaze = actors
        .iter()
        .map(|a| a.get_entity())
        .find(|a| a.entity_type == &EntityType::BLAZE)
        .ok_or("missing fortress blaze with a free local slot")?;
    assert_eq!(blaze.block_pos.load(), bridge);
    assert_eq!(local(&west), monsters.max);
    assert_eq!(local(&east), existing);
    assert!(state.can_spawn_for_category_global(monsters));
    assert!(!state.can_spawn(&EntityType::BLAZE, &bridge, &world));
    let last = position(&east, 1.0, existing);
    world.add_entity_silent(tests::natural_monster(&world, &EntityType::ZOMBIE, last));
    assert!(!state.can_spawn_for_category_global(monsters));
    assert_eq!(monster_count(&world), 2 * monsters.max);

    world
        .players
        .store(Arc::new(vec![west.clone(), east.clone()]));
    world.tick(&server);
    assert_eq!(blaze.tick_count.load(Relaxed), 1);
    assert!(!blaze.is_removed());
    world.players.store(Arc::default());
    for player in [west, east] {
        player.client.java().ok_or("missing Java client")?.close();
    }
    server.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn peaceful_tick_releases_the_monster_cap_for_fortress_spawns() -> TestResult {
    use sculith_util::Difficulty;

    let directory = tempfile::tempdir()?;
    crate::content::install_for_test(&directory)?;
    let server = open(&directory).await?;
    let world = server.get_world_from_dimension(&Dimension::THE_NETHER);
    let player = survival_player(&server, &world, FORTRESS)?;
    fill_monster_cap(&world, &player)?;
    let monsters = &MobCategory::MONSTER;
    let initial = world.entities.load_full();
    let full = world.spawn_state.load_full();
    assert!(world.should_spawn_monsters());
    assert_eq!(initial.len(), monsters.max as usize + 1);
    assert_eq!(monster_count(&world), monsters.max);
    assert!(!full.can_spawn_for_category_global(monsters));
    let local = full.can_spawn_for_category_local(&world, monsters, FORTRESS);
    assert!(!local);

    server.set_difficulty(Difficulty::Peaceful, true);
    world.tick(&server);
    assert!(!world.should_spawn_monsters());
    assert!(!player.get_entity().is_removed());
    for actor in initial.iter() {
        let base = actor.get_entity();
        let kind = base.entity_type;
        let kept = kind == &EntityType::PIGLIN || kind == &EntityType::SHULKER;
        let tracked = world.entity_tracker.has_entity_with_id(base.entity_id);
        assert_eq!(base.is_removed(), !kept, "{}", kind.resource_name);
        assert_eq!(tracked, kept);
    }
    assert_eq!(monster_count(&world), 2);
    assert_eq!(world.spawn_state.load().ticking_monsters.load(Relaxed), 2);

    server.set_difficulty(Difficulty::Normal, true);
    world.tick(&server);
    assert!(world.should_spawn_monsters());
    let state = world.spawn_state.load_full();
    assert!(state.can_spawn_for_category_global(monsters));
    let local = state.can_spawn_for_category_local(&world, monsters, FORTRESS);
    assert!(local);

    // Load the bridge after the random pass so no earlier group can take the site.
    let chunk = lit_column(&world, FORTRESS)?;
    let bridge = spawn_site(&world, &chunk, &EntityType::WITHER_SKELETON)?;
    spawn_cluster(
        monsters,
        &world,
        bridge,
        FORTRESS,
        &state,
        false,
        state.local_mob_cap_calculator.area(FORTRESS),
        &mut FixedRoll(0x40),
    );
    let live = world.entities.load_full();
    let blaze = live
        .iter()
        .map(|actor| actor.get_entity())
        .find(|base| base.entity_type == &EntityType::BLAZE)
        .ok_or("missing fortress blaze after leaving Peaceful")?;
    assert_eq!(blaze.block_pos.load(), bridge);
    assert_eq!(blaze.tick_count.load(Relaxed), 0);
    world.tick(&server);
    assert_eq!(blaze.tick_count.load(Relaxed), 1);
    assert!(!blaze.is_removed());
    world.players.store(Arc::default());
    player.client.java().ok_or("missing Java client")?.close();
    server.shutdown().await;
    Ok(())
}
