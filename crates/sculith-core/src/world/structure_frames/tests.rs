use crate::{
    entity::{
        EntityBase, ai::test_support::world_in_dimension, decoration::item_frame::ItemFrameEntity,
    },
    net::bedrock::mixed_content_session,
    plugin::{
        BoxFuture, EventHandler, EventPriority, api::events::entity::entity_spawn::EntitySpawnEvent,
    },
    server::Server,
    world::{World, WorldPortal},
};
use sculith_data::{
    BlockDirection, chunk::Biome, dimension::Dimension, entity::EntityType, item::Item,
    item_stack::ItemStack,
};
use sculith_nbt::compound::NbtCompound;
use sculith_util::{
    math::{block_box::BlockBox, position::BlockPos, vector2::Vector2, vector3::Vector3},
    world_seed::Seed,
};
use sculith_world::{
    ProtoChunk,
    generation::{
        get_world_gen,
        structure::structures::{
            HeightSampler, StructureGenerator, StructureGeneratorContext, create_chunk_random,
            end_city::EndCityGenerator,
        },
    },
    world::WorldPortalExt,
};
use std::sync::{
    Arc, PoisonError,
    atomic::{AtomicUsize, Ordering::Relaxed},
};
use uuid::Uuid;

type Check<T = ()> = Result<T, Box<dyn std::error::Error>>;
const CHUNK: Vector2<i32> = Vector2::new(-306, -275);
const BLOCK: BlockPos = BlockPos::new(-4881, 128, -4399);

// Use the actual End City pieces and ship template. Pin only the height of
// the four terrain samples, avoiding generation of all surrounding chunks.
fn marker(world: &Arc<World>) -> Check<NbtCompound> {
    struct Island;
    impl HeightSampler for Island {
        fn estimate_height(&mut self, _: i32, _: i32) -> i32 {
            61
        }
    }
    let city = EndCityGenerator
        .get_structure_position(StructureGeneratorContext {
            seed: 12345,
            chunk_x: -298,
            chunk_z: -275,
            random: create_chunk_random(12345, -298, -275),
            sea_level: 63,
            min_y: 0,
            height: 256,
            height_sampler: Some(&mut Island),
            structure_key: None,
        })
        .ok_or("missing end city")?;
    let generator = get_world_gen(
        Seed(12345),
        Dimension::THE_END,
        false,
        Vec::new(),
        String::new(),
    );
    let mut chunk = ProtoChunk::new(CHUNK.x, CHUNK.y, &generator);
    let bounds = BlockBox::new(-4896, 0, -4400, -4881, 255, -4385);
    let portal = WorldPortal(world.clone());
    let mut rng = create_chunk_random(12345, CHUNK.x, CHUNK.y);
    for piece in &mut city
        .collector
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .pieces
    {
        piece.place(&mut chunk, &portal, &mut rng, 12345, &bounds);
    }
    assert_eq!(
        chunk
            .pending_block_entities
            .iter()
            .filter(|record| record.get_string("LootTable")
                == Some("minecraft:chests/end_city_treasure"))
            .count(),
        2
    );
    let mut frames = chunk
        .take_pending_structure_entities()
        .into_iter()
        .filter(|record| record.get_string("id") == Some("minecraft:item_frame"));
    let record = frames.next().ok_or("ship has no frame")?;
    assert!(frames.next().is_none());
    assert_eq!(
        record.get_int_array("block_pos"),
        Some(&[-4881, 128, -4399][..])
    );
    assert_eq!(
        record
            .get_compound("Item")
            .and_then(|stack| stack.get_string("id")),
        Some("minecraft:elytra")
    );
    Ok(record)
}

fn place(world: &Arc<World>, record: &NbtCompound) {
    WorldPortal(world.clone())
        .spawn_structure_entities(vec![(record.clone(), &Biome::END_HIGHLANDS)]);
}

fn frame(world: &World) -> Check<Arc<dyn EntityBase>> {
    let actors = world.entities.load();
    let mut frames = actors
        .iter()
        .filter(|actor| actor.get_entity().entity_type.id == EntityType::ITEM_FRAME.id);
    let actor = frames.next().ok_or("no item frame")?.clone();
    assert!(frames.next().is_none(), "duplicate ship frame");
    let base = actor.get_entity();
    assert_eq!(base.pos.load(), Vector3::new(-4880.96875, 128.5, -4398.5));
    assert_eq!(base.block_pos.load(), BLOCK);
    assert_eq!(base.chunk_pos.load(), CHUNK);
    let east = BlockDirection::East;
    assert_eq!(base.data.load(Relaxed), i32::from(east.to_index()));
    assert_eq!(as_frame(&actor)?.get_facing(), east);
    Ok(actor)
}

fn as_frame(actor: &Arc<dyn EntityBase>) -> Check<&ItemFrameEntity> {
    actor
        .cast_any()
        .downcast_ref()
        .ok_or_else(|| "wrong frame implementation".into())
}

fn watch(world: &Arc<World>) {
    world.level.mark_chunks_as_newly_watched(&[CHUNK]);
    world.queue_entity_chunk_changes([CHUNK]);
    world.apply_entity_chunk_changes();
}

async fn save(world: &Arc<World>, id: Uuid, occupied: bool) -> Check {
    world.queue_entity_chunk_changes(world.level.mark_chunks_as_not_watched([CHUNK]));
    world.apply_entity_chunk_changes();
    assert!(world.get_entity_by_uuid(id).is_none());
    let chunk = world.level.get_entity_chunk(CHUNK).await;
    let data = chunk.data.lock().unwrap_or_else(PoisonError::into_inner);
    assert_eq!(data.len(), 1);
    assert_eq!(data[0].get_uuid("UUID"), Some(id));
    assert_eq!(data[0].get_compound("Item").is_some(), occupied);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn end_ship_frame_survives_unwatch_and_reopening_the_same_level() -> Check {
    let folder = tempfile::tempdir()?;
    let (id, record) = {
        let world = world_in_dimension(&folder, Dimension::THE_END);
        world.level.spawn_entity_generation(CHUNK);
        watch(&world);
        let record = marker(&world)?;
        place(&world, &record);
        let id = frame(&world)?.get_entity().entity_uuid;
        save(&world, id, true).await?;
        world.level.shutdown().await;
        (id, record)
    };
    let world = world_in_dimension(&folder, Dimension::THE_END);
    let _ = world.level.get_entity_chunk(CHUNK).await;
    watch(&world);
    let restored = frame(&world)?;
    assert_eq!(restored.get_entity().entity_uuid, id);
    let elytra = as_frame(&restored)?.get_item();
    assert_eq!((elytra.item, elytra.item_count), (&Item::ELYTRA, 1));
    as_frame(&restored)?.set_item(ItemStack::EMPTY.clone(), false);
    save(&world, id, false).await?;
    watch(&world);
    place(&world, &record);
    let cleared = frame(&world)?;
    assert_eq!(cleared.get_entity().entity_uuid, id);
    assert!(as_frame(&cleared)?.get_item().is_empty());
    save(&world, id, false).await?;
    world.level.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn end_ship_partial_pack_parks_disabled_contents_but_restores_empty_frames() -> Check {
    let root = tempfile::tempdir()?;
    crate::content::install_for_test(&root)?;
    let (server, world, players, client) = mixed_content_session(&root, "decorations").await;
    let mut record = marker(&world)?;
    assert!(!server.content.item(&Item::ELYTRA));
    assert!(server.content.entity(&EntityType::ITEM_FRAME));
    assert!(server.content.entity(&EntityType::GLOW_ITEM_FRAME));
    place(&world, &record);
    assert!(
        !world
            .entities
            .load()
            .iter()
            .any(|actor| actor.get_entity().entity_type.id == EntityType::ITEM_FRAME.id)
    );
    let id = Uuid::new_v4();
    record.put_uuid("UUID", id);
    let chunk = world.level.get_entity_chunk(CHUNK).await;
    chunk
        .data
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .push(record.clone());
    watch(&world);
    assert!(world.get_entity_by_uuid(id).is_none());
    save(&world, id, true).await?;
    for kind in ["minecraft:item_frame", "minecraft:glow_item_frame"] {
        let mut empty = record.clone();
        empty.put_string("id", kind.to_owned());
        assert!(!server.content.can_restore(&empty));
        empty.child_tags.remove("Item");
        assert!(server.content.can_restore(&empty));
    }
    world.players.store(Arc::default());
    players[1].client.java().ok_or("no Java client")?.close();
    client.close().await;
    world.level.shutdown().await;
    Ok(())
}

struct VetoFirst(AtomicUsize);
impl EventHandler<EntitySpawnEvent> for VetoFirst {
    fn handle_blocking<'a>(
        &'a self,
        _: &'a Arc<Server>,
        event: &'a mut EntitySpawnEvent,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            if event.entity_type == EntityType::ITEM_FRAME.id.to_string() {
                event.cancelled = self.0.fetch_add(1, Relaxed) == 0;
            }
        })
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn end_ship_cancelled_spawn_retries_once_and_replays_never_refill() -> Check {
    let root = tempfile::tempdir()?;
    crate::content::install_for_test(&root)?;
    let (server, world, players, client) = mixed_content_session(&root, "end_cities").await;
    let record = marker(&world)?;
    let veto = Arc::new(VetoFirst(AtomicUsize::new(0)));
    server
        .plugin_manager
        .register(veto.clone(), EventPriority::Normal, true);
    place(&world, &record);
    assert_eq!(veto.0.load(Relaxed), 1);
    assert!(
        world
            .entities
            .load()
            .iter()
            .all(|actor| actor.get_entity().entity_type.id != EntityType::ITEM_FRAME.id)
    );
    place(&world, &record);
    let actor = frame(&world)?;
    assert_eq!(as_frame(&actor)?.get_item().item, &Item::ELYTRA);
    as_frame(&actor)?.set_item(ItemStack::EMPTY.clone(), false);
    place(&world, &record);
    assert!(as_frame(&frame(&world)?)?.get_item().is_empty());
    assert_eq!(veto.0.load(Relaxed), 2);
    world.players.store(Arc::default());
    players[1].client.java().ok_or("no Java client")?.close();
    client.close().await;
    world.level.shutdown().await;
    Ok(())
}
