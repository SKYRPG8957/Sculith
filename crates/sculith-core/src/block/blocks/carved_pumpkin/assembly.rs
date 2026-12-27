use crate::{
    entity::{EntityBase, ai::test_support::world},
    net::bedrock::mixed_content_session,
    plugin::{
        BoxFuture, EventHandler,
        api::events::{EventPriority, entity::entity_spawn::EntitySpawnEvent},
    },
    server::Server,
    world::World,
};
use sculith_data::{Block, entity::EntityType};
use sculith_nbt::compound::NbtCompound;
use sculith_util::math::position::BlockPos;
use sculith_world::{chunk::ChunkData, world::BlockFlags};
use std::sync::{
    Arc,
    atomic::{AtomicU8, Ordering::Relaxed},
};

type Check = Result<(), Box<dyn std::error::Error>>;
const BASE: BlockPos = BlockPos::new(15, 90, 8);
fn load(world: &World) {
    for x in [0, 1] {
        world
            .level
            .loaded_chunks
            .entry(sculith_util::math::vector2::Vector2::new(x, 0))
            .or_insert_with(|| ChunkData::empty_sync(x, 0));
    }
}
fn put(world: &Arc<World>, pos: BlockPos, block: &Block) {
    world.set_block_state(&pos, block.default_state.id, BlockFlags::NOTIFY_LISTENERS);
}
fn actors(world: &World, kind: &EntityType) -> Vec<Arc<dyn EntityBase>> {
    world
        .entities
        .load()
        .iter()
        .filter(|a| a.get_entity().entity_type == kind)
        .cloned()
        .collect()
}
fn make_body(world: &Arc<World>, b: &Block) {
    for pos in [
        BASE,
        BASE.up(),
        BlockPos::new(14, 91, 8),
        BlockPos::new(16, 91, 8),
    ] {
        put(world, pos, b);
    }
}
fn finish(world: &Arc<World>, head: &Block) {
    if head == &Block::WITHER_SKELETON_SKULL {
        for x in [14, 16] {
            put(world, BlockPos::new(x, 92, 8), head);
        }
    }
    put(world, BASE.up().up(), head);
}

#[tokio::test]
async fn assembly_copper_makes_a_chest_at_the_original_oxidation_and_sets_the_mob() -> Check {
    let dir = tempfile::tempdir()?;
    let world = world(&dir);
    load(&world);
    for (i, (metal, chest)) in [
        (&Block::COPPER_BLOCK, &Block::COPPER_CHEST),
        (&Block::EXPOSED_COPPER, &Block::EXPOSED_COPPER_CHEST),
        (&Block::WEATHERED_COPPER, &Block::WEATHERED_COPPER_CHEST),
        (&Block::OXIDIZED_COPPER, &Block::OXIDIZED_COPPER_CHEST),
        (&Block::WAXED_COPPER_BLOCK, &Block::WAXED_COPPER_CHEST),
        (
            &Block::WAXED_EXPOSED_COPPER,
            &Block::WAXED_EXPOSED_COPPER_CHEST,
        ),
        (
            &Block::WAXED_WEATHERED_COPPER,
            &Block::WAXED_WEATHERED_COPPER_CHEST,
        ),
        (
            &Block::WAXED_OXIDIZED_COPPER,
            &Block::WAXED_OXIDIZED_COPPER_CHEST,
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let base = BlockPos::new(15, 90, 2 * i32::try_from(i)?);
        put(&world, base, metal);
        put(
            &world,
            base.up(),
            if i % 2 == 0 {
                &Block::CARVED_PUMPKIN
            } else {
                &Block::JACK_O_LANTERN
            },
        );
        assert_eq!(world.get_block(&base), chest);
        assert!(world.get_block_state(&base.up()).is_air());
        assert!(world.get_block_entity(&base).is_some());
        let golems = actors(&world, &EntityType::COPPER_GOLEM);
        assert_eq!(golems.len(), i + 1);
        let actor = golems
            .iter()
            .find(|e| e.get_entity().block_pos.load() == base.up())
            .ok_or("golem should stand on its chest")?;
        let mut nbt = NbtCompound::new();
        actor.write_nbt(&mut nbt);
        assert_eq!(nbt.get_int("weather_state"), Some(i32::try_from(i % 4)?));
    }
    world.level.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn assembly_disabling_a_mob_leaves_its_construction_intact() -> Check {
    let dir = tempfile::tempdir()?;
    crate::content::install_for_test(&dir)?;
    let (_server, world, [_bedrock, java], client) = mixed_content_session(&dir, "none").await;
    load(&world);
    make_body(&world, &Block::IRON_BLOCK);
    finish(&world, &Block::CARVED_PUMPKIN);
    assert!(actors(&world, &EntityType::IRON_GOLEM).is_empty());
    assert_eq!(world.get_block(&BASE), &Block::IRON_BLOCK);
    assert_eq!(world.get_block(&BASE.up().up()), &Block::CARVED_PUMPKIN);
    put(&world, BASE.up().up(), &Block::AIR);
    make_body(&world, &Block::SOUL_SOIL);
    finish(&world, &Block::WITHER_SKELETON_SKULL);
    assert!(actors(&world, &EntityType::WITHER).is_empty());
    assert_eq!(world.get_block(&BASE), &Block::SOUL_SOIL);
    assert_eq!(
        world.get_block(&BASE.up().up()),
        &Block::WITHER_SKELETON_SKULL
    );
    world.players.store(Arc::default());
    java.client.java().ok_or("Java")?.close();
    client.close().await;
    world.level.shutdown().await;
    Ok(())
}

struct Gate(AtomicU8);
impl EventHandler<EntitySpawnEvent> for Gate {
    fn handle_blocking<'a>(
        &'a self,
        _server: &'a Arc<Server>,
        event: &'a mut EntitySpawnEvent,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            match self.0.load(Relaxed) {
                1 => event.cancelled = true,
                2 => put(&event.world, BlockPos::new(16, 91, 8), &Block::STONE),
                _ => {}
            }
        })
    }
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn assembly_commits_once_across_chunk_edges_only_after_the_spawn_hook() -> Check {
    let dir = tempfile::tempdir()?;
    crate::content::install_for_test(&dir)?;
    let (server, world, [_bedrock, java], client) = mixed_content_session(&dir, "all").await;
    load(&world);
    let gate = Arc::new(Gate(AtomicU8::new(1)));
    server.plugin_manager.register::<EntitySpawnEvent, _>(
        gate.clone(),
        EventPriority::Normal,
        true,
    );
    for (material, head, kind) in [
        (
            &Block::IRON_BLOCK,
            &Block::CARVED_PUMPKIN,
            &EntityType::IRON_GOLEM,
        ),
        (
            &Block::SOUL_SAND,
            &Block::WITHER_SKELETON_SKULL,
            &EntityType::WITHER,
        ),
    ] {
        for mode in [1, 2, 0] {
            gate.0.store(mode, Relaxed);
            put(&world, BASE.up().up(), &Block::AIR);
            make_body(&world, material);
            finish(&world, head);
            let entities = actors(&world, kind);
            if mode == 0 {
                assert_eq!(entities.len(), 1);
                assert!(world.get_block_state(&BASE).is_air());
                assert!(world.get_block_state(&BASE.up().up()).is_air());
                let mut nbt = NbtCompound::new();
                entities[0].write_nbt(&mut nbt);
                if kind == &EntityType::IRON_GOLEM {
                    assert_eq!(nbt.get_bool("PlayerCreated"), Some(true));
                } else {
                    assert_eq!(nbt.get_int("Invul"), Some(220));
                }
            } else {
                assert!(entities.is_empty());
                assert_eq!(world.get_block(&BASE), material);
                assert_eq!(world.get_block(&BASE.up().up()), head);
                assert_eq!(
                    world.get_block(&BlockPos::new(16, 91, 8)),
                    if mode == 2 { &Block::STONE } else { material }
                );
            }
        }
    }
    world.players.store(Arc::default());
    java.client.java().ok_or("Java")?.close();
    client.close().await;
    world.level.shutdown().await;
    Ok(())
}
