use super::*;
use crate::data::VanillaData;
use crate::entity::mob::spawn::RANDOM_SPAWN_BONUS_ID;
use crate::plugin::entity::creature_spawn::CreatureSpawnEvent;
use crate::plugin::entity::entity_spawn::EntitySpawnEvent;
use crate::plugin::{BoxFuture, EventHandler, EventPriority};
use crate::server::Server;
use crate::world::{WorldPortal, spawn_list_for_tick};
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

async fn generate(
    world: &Arc<World>,
    column: Vector2<i32>,
    kind: &'static EntityType,
) -> TestResult<BlockPos> {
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
// of the unmodified 28-entry fortress table, respectively.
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn full_pack_structure_clusters_survive_reopening_seed_zero() -> TestResult {
    let directory = tempfile::tempdir()?;
    crate::content::install_for_test(&directory)?;
    let server = open(&directory).await?;
    let overworld = server.get_world_from_dimension(&Dimension::OVERWORLD);
    let nether = server.get_world_from_dimension(&Dimension::THE_NETHER);
    let (tower, _) = find_nearest_structure_start(
        BlockPos::new(0, 0, 0),
        &StructureSet::PILLAGER_OUTPOSTS,
        &[StructureKeys::PillagerOutpost],
        8,
        &overworld.level.world_gen(),
    )
    .ok_or("no seed-zero outpost within eight placement regions")?;
    // The bridge and the monument are in the seed-zero structure starts fixture.
    let fortress = Vector2::new(-95, 1);
    let monument = Vector2::new(-71, -15);
    let bridge = generate(&nether, fortress, &EntityType::WITHER_SKELETON).await?;
    let ocean = generate(&overworld, monument, &EntityType::GUARDIAN).await?;
    let post = generate(&overworld, tower.chunk_position(), &EntityType::PILLAGER).await?;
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
