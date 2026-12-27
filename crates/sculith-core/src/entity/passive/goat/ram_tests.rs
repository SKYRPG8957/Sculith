use super::GoatEntity;
use crate::{
    entity::{
        Entity, EntityBase,
        ageable::AgeableMob,
        ai::brain::memory::types::RAM_COOLDOWN_TICKS,
        bedrock_actor_spawn_packet,
        r#type::{from_type, load_entity},
    },
    net::bedrock::mixed_content_session,
    plugin::{
        BoxFuture, EventHandler, EventPriority,
        api::events::entity::{entity_spawn::EntitySpawnEvent, item_spawn::ItemSpawnEvent},
    },
    server::Server,
    world::World,
};
use sculith_data::{Block, data_component_impl::InstrumentImpl, entity::EntityType, item::Item};
use sculith_nbt::compound::NbtCompound;
use sculith_protocol::{
    bedrock::client::{
        CAddActor,
        set_actor_data::{MetadataValue, entity_data_key},
    },
    serial::{PacketRead, PacketWrite},
};
use sculith_util::math::{position::BlockPos, vector3::Vector3};
use sculith_world::world::BlockFlags;
use std::sync::{
    Arc, PoisonError,
    atomic::{AtomicU8, Ordering::Relaxed},
};
use uuid::Uuid;

type Result = std::result::Result<(), Box<dyn std::error::Error>>;
const START: BlockPos = BlockPos::new(3, 96, 6);
const TARGET: BlockPos = BlockPos::new(10, 96, 6);
const WALL: BlockPos = BlockPos::new(11, 96, 6);

fn put(world: &Arc<World>, p: BlockPos, block: &Block) {
    world.set_block_state(
        &p,
        block.default_state.id,
        BlockFlags::SKIP_BLOCK_ADDED_CALLBACK | BlockFlags::UPDATE_KNOWN_SHAPE,
    );
}

fn lane(world: &Arc<World>) -> (Arc<GoatEntity>, Arc<dyn EntityBase>) {
    for x in 2..=12 {
        put(world, BlockPos::new(x, 95, 6), &Block::DIRT);
    }
    put(world, WALL, &Block::STONE);
    let goat = GoatEntity::new(Entity::from_uuid(
        Uuid::from_u128(1),
        world.clone(),
        START.to_f64(),
        &EntityType::GOAT,
    ));
    let cow = from_type(&EntityType::COW, TARGET.to_f64(), world, Uuid::new_v4());
    assert!(world.spawn_entity(goat.clone()));
    assert!(world.spawn_entity(cow.clone()));
    (goat, cow)
}

// Only the cooldown and actor setup are forced. The selector, steering, collision,
// damage and item events all run through ordinary mob ticks.
fn charge(server: &Server, goat: &dyn EntityBase, cow: &dyn EntityBase, dodge: bool) -> Result {
    let entity = goat.get_entity();
    let mob = goat.get_mob().ok_or("not a mob")?;
    entity.set_pos(START.to_f64());
    entity.set_velocity(Vector3::default());
    entity.on_ground.store(true, Relaxed);
    cow.get_entity().set_pos(TARGET.to_f64());
    mob.get_mob_entity()
        .with_brain(mob, |brain| brain.erase(RAM_COOLDOWN_TICKS.id()));
    let mut lowering = None;
    let mut moved = false;
    for tick in 0..110 {
        goat.tick(goat, server);
        let x = entity.pos.load().x;
        // Official BDS, actor metadata 92, bit 33.
        let lowered = entity.bedrock_flags_two.load(Relaxed) & (1i64 << 33) != 0;
        if lowered {
            lowering.get_or_insert(tick);
        }
        if x > START.to_f64().x + 0.5 && !moved {
            assert!(tick - lowering.ok_or("moved without warning")? >= 20);
            moved = true;
            if dodge {
                cow.get_entity().set_pos(Vector3::new(10.5, 96.0, 10.5));
            }
        }
        if !lowered && lowering.is_some() {
            assert!(moved && x > 9.0, "charge ended at x={x}");
            assert!(
                mob.get_mob_entity()
                    .brain_has_memory_value(RAM_COOLDOWN_TICKS.id())
            );
            return Ok(());
        }
    }
    Err(format!(
        "no completed ram at {:?}, lowered at {lowering:?}",
        entity.pos.load()
    )
    .into())
}

fn drops(world: &World) -> Vec<String> {
    world
        .entities
        .load()
        .iter()
        .filter_map(|entity| {
            let item = entity.get_item_entity()?;
            let stack = item
                .get_item_stack()
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            assert_eq!((stack.item, stack.item_count), (&Item::GOAT_HORN, 1));
            Some(
                stack
                    .get_data_component::<InstrumentImpl>()
                    .map_or_else(String::new, |c| c.instrument.to_string()),
            )
        })
        .collect()
}

fn horns(goat: &dyn EntityBase, expected: i32) -> Result {
    for current in [false, true] {
        let mut bytes = Vec::new();
        bedrock_actor_spawn_packet(goat, current).write(&mut bytes)?;
        let mut body = bytes.as_slice();
        let add = CAddActor::read(&mut body)?;
        assert!(body.is_empty());
        assert_eq!(add.actor_type, "minecraft:goat");
        // Captured on BDS 1.26.63.1. Both protocols use key 122 and an Int.
        assert_eq!(entity_data_key::GOAT_HORN_COUNT, 122);
        assert!(
            matches!(add.actor_data.0.get(&122),Some(MetadataValue::Int(value)) if *value==expected)
        );
    }
    Ok(())
}

#[tokio::test]
async fn rams_hit_once_and_kids_only_grow_visible_horns_as_adults() -> Result {
    for baby in [false, true] {
        let dir = tempfile::tempdir()?;
        crate::content::install_for_test(&dir)?;
        let (server, world, _players, client) = mixed_content_session(&dir, "all").await;
        let (goat, cow) = lane(&world);
        if baby {
            goat.set_age(-300);
        }
        let target = cow.get_living_entity().ok_or("cow not living")?;
        let health = target.health.load();
        charge(&server, goat.as_ref(), cow.as_ref(), false)?;
        assert_eq!(health - target.health.load(), if baby { 1.0 } else { 2.0 });
        assert!(cow.get_entity().velocity.load().x > 0.0);
        assert!(drops(&world).is_empty());
        horns(goat.as_ref(), if baby { 0 } else { 2 })?;
        if baby {
            charge(&server, goat.as_ref(), cow.as_ref(), true)?;
            assert!(drops(&world).is_empty());
            goat.set_age(-1);
            goat.ageable_ai_step();
            horns(goat.as_ref(), 2)?;
            assert!(goat.has_left_horn() && goat.has_right_horn());
        }
        world.players.store(Arc::default());
        client.close().await;
        server.shutdown().await;
    }
    Ok(())
}

#[tokio::test]
async fn dodged_rams_break_one_horn_at_a_time_and_keep_the_tune_after_reload() -> Result {
    for (screaming, tune) in [
        (false, "minecraft:seek_goat_horn"),
        (true, "minecraft:yearn_goat_horn"),
    ] {
        let dir = tempfile::tempdir()?;
        crate::content::install_for_test(&dir)?;
        let (server, world, _players, client) = mixed_content_session(&dir, "all").await;
        let (goat, cow) = lane(&world);
        goat.set_screaming(screaming);
        charge(&server, goat.as_ref(), cow.as_ref(), true)?;
        assert_eq!(drops(&world), [tune]);
        assert_ne!(goat.has_left_horn(), goat.has_right_horn());
        horns(goat.as_ref(), 1)?;
        let mut saved = NbtCompound::new();
        goat.write_nbt(&mut saved);
        let remaining = saved
            .get_compound("Brain")
            .and_then(|b| b.get_compound("memories"))
            .and_then(|m| m.get_compound("minecraft:ram_cooldown_ticks"))
            .and_then(|c| c.get_int("value"))
            .ok_or("missing ram cooldown")?;
        assert!((if screaming { 99..=300 } else { 599..=6000 }).contains(&remaining));
        world.remove_entity(goat.as_ref());
        let restored = load_entity(&EntityType::GOAT, START.to_f64(), &saved, &world);
        assert!(world.spawn_entity(restored.clone()));
        let mob = restored.get_mob().ok_or("reloaded goat not living")?;
        assert_eq!(
            mob.get_mob_entity()
                .with_brain(mob, |b| b.get(RAM_COOLDOWN_TICKS).copied()),
            Some(remaining)
        );
        horns(restored.as_ref(), 1)?;
        put(&world, WALL, &Block::AIR);
        put(&world, WALL.up(), &Block::OAK_LOG);
        for _ in 0..2 {
            charge(&server, restored.as_ref(), cow.as_ref(), true)?;
            assert_eq!(drops(&world), [tune, tune]);
            horns(restored.as_ref(), 0)?;
        }
        world.players.store(Arc::default());
        client.close().await;
        server.shutdown().await;
    }
    Ok(())
}

struct Cancel(AtomicU8);
impl EventHandler<ItemSpawnEvent> for Cancel {
    fn handle_blocking<'a>(
        &'a self,
        _: &'a Arc<Server>,
        event: &'a mut ItemSpawnEvent,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            if self.0.load(Relaxed) == 1 {
                event.cancelled = true;
            }
        })
    }
}
impl EventHandler<EntitySpawnEvent> for Cancel {
    fn handle_blocking<'a>(
        &'a self,
        _: &'a Arc<Server>,
        event: &'a mut EntitySpawnEvent,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            if self.0.load(Relaxed) == 2 {
                event.cancelled = true;
            }
        })
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn non_breaking_blocks_cancelled_drops_and_missing_horn_module_preserve_both_horns() -> Result
{
    for modules in ["all", "entity.goat,entity.cow"] {
        let dir = tempfile::tempdir()?;
        crate::content::install_for_test(&dir)?;
        let (server, world, _players, client) = mixed_content_session(&dir, modules).await;
        let (goat, cow) = lane(&world);
        let hook = Arc::new(Cancel(AtomicU8::new(0)));
        server.plugin_manager.register::<ItemSpawnEvent, _>(
            hook.clone(),
            EventPriority::Normal,
            true,
        );
        server.plugin_manager.register::<EntitySpawnEvent, _>(
            hook.clone(),
            EventPriority::Normal,
            true,
        );
        for (phase, wall) in [
            (0, &Block::COBBLESTONE),
            (1, &Block::STONE),
            (2, &Block::STONE),
            (0, &Block::PACKED_ICE),
        ] {
            put(&world, WALL, wall);
            hook.0.store(phase, Relaxed);
            charge(&server, goat.as_ref(), cow.as_ref(), true)?;
            let committed = modules == "all" && *wall == Block::PACKED_ICE;
            assert_eq!(drops(&world).len(), usize::from(committed));
            horns(goat.as_ref(), if committed { 1 } else { 2 })?;
        }
        world.players.store(Arc::default());
        client.close().await;
        server.shutdown().await;
    }
    Ok(())
}
