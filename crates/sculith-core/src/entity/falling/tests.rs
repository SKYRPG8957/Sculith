use crate::{
    block::{
        OnScheduledTickArgs,
        entities::{BlockEntity, brushable_block::BrushableBlockBlockEntity},
    },
    entity::{EntityBase, r#type::load_entity_from_nbt},
    net::bedrock::mixed_content_session,
    plugin::{
        BoxFuture, EventHandler, EventPriority, api::events::entity::entity_spawn::EntitySpawnEvent,
    },
    server::Server,
    world::World,
};
use sculith_data::{Block, entity::EntityType, item::Item, item_stack::ItemStack};
use sculith_nbt::compound::NbtCompound;
use sculith_util::math::position::BlockPos;
use sculith_world::{block::BlockStateCodec, world::BlockFlags};
use std::sync::{
    Arc,
    atomic::{AtomicU8, Ordering::Relaxed},
};

type Result = std::result::Result<(), Box<dyn std::error::Error>>;
const SOURCE: BlockPos = BlockPos::new(10, 99, 10);

struct Intervene(AtomicU8);
impl EventHandler<EntitySpawnEvent> for Intervene {
    fn handle_blocking<'a>(
        &'a self,
        _: &'a Arc<Server>,
        event: &'a mut EntitySpawnEvent,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            if event.entity_type == EntityType::FALLING_BLOCK.id.to_string() {
                match self.0.load(Relaxed) {
                    1 => event.cancelled = true,
                    2 => {
                        event.world.set_block_state(
                            &SOURCE.down(),
                            Block::STONE.default_state.id,
                            BlockFlags::NOTIFY_ALL,
                        );
                    }
                    3 => treasure(&event.world, &Item::DIAMOND),
                    _ => {}
                }
            }
        })
    }
}

fn treasure(world: &World, item: &'static Item) {
    let mut stack = NbtCompound::new();
    ItemStack::new(1, item).write_item_stack(&mut stack);
    let mut tag = NbtCompound::new();
    tag.put_compound("item", stack);
    world.add_block_entity(Arc::new(BrushableBlockBlockEntity::from_nbt(&tag, SOURCE)));
}

fn check_fall(world: &Arc<World>, block: &Block) -> Result {
    world
        .block_registry
        .block_behaviour(block.id)
        .ok_or("missing falling behaviour")?
        .on_scheduled_tick(OnScheduledTickArgs {
            world,
            block,
            position: &SOURCE,
        });
    Ok(())
}

fn falling(world: &World) -> Option<Arc<dyn EntityBase>> {
    world
        .entities
        .load()
        .iter()
        .find(|actor| {
            actor.get_entity().entity_type == &EntityType::FALLING_BLOCK
                && !actor.get_entity().is_removed()
        })
        .cloned()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rejected_or_changed_brushable_fall_keeps_the_current_actor() -> Result {
    let dir = tempfile::tempdir()?;
    crate::content::install_for_test(&dir)?;
    let (server, world, _, client) = mixed_content_session(&dir, "all").await;
    let plugin = Arc::new(Intervene(AtomicU8::new(1)));
    server.plugin_manager.register::<EntitySpawnEvent, _>(
        plugin.clone(),
        EventPriority::Normal,
        true,
    );
    let block = &Block::SUSPICIOUS_SAND;
    world.set_block_state(&SOURCE, block.default_state.id, BlockFlags::NOTIFY_ALL);
    treasure(&world, &Item::EMERALD);
    for (mode, item) in [
        (1, &Item::EMERALD),
        (2, &Item::EMERALD),
        (3, &Item::DIAMOND),
    ] {
        plugin.0.store(mode, Relaxed);
        world.set_block_state(
            &SOURCE.down(),
            Block::AIR.default_state.id,
            BlockFlags::NOTIFY_ALL,
        );
        check_fall(&world, block)?;
        assert_eq!(world.get_block(&SOURCE), block);
        let saved = world
            .get_block_entity_nbt(&SOURCE)
            .ok_or("lost buried actor")?;
        assert_eq!(
            saved
                .get_compound("item")
                .and_then(ItemStack::read_item_stack)
                .ok_or("lost buried item")?
                .item,
            item
        );
        assert!(falling(&world).is_none());
    }
    world.players.store(Arc::default());
    client.close().await;
    server.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn suspicious_material_shatters_without_loot_while_ordinary_sand_lands() -> Result {
    let dir = tempfile::tempdir()?;
    crate::content::install_for_test(&dir)?;
    let (server, world, _, client) = mixed_content_session(&dir, "all").await;
    let landing = SOURCE.down().down();
    world.set_block_state(
        &landing.down(),
        Block::STONE.default_state.id,
        BlockFlags::NOTIFY_ALL,
    );
    for block in [
        &Block::SUSPICIOUS_SAND,
        &Block::SUSPICIOUS_GRAVEL,
        &Block::SAND,
    ] {
        let suspicious = block != &Block::SAND;
        world.set_block_state(&SOURCE, block.default_state.id, BlockFlags::NOTIFY_ALL);
        if suspicious {
            treasure(&world, &Item::EMERALD);
        }
        check_fall(&world, block)?;
        assert_eq!(world.get_block(&SOURCE), &Block::AIR);
        assert!(world.get_block_entity(&SOURCE).is_none());
        let actor = falling(&world).ok_or("falling entity not spawned")?;
        if suspicious {
            let mut saved = NbtCompound::new();
            actor.write_nbt(&mut saved);
            let loaded = load_entity_from_nbt(&saved, actor.get_entity().pos.load(), &world)
                .ok_or("cannot restore falling entity")?;
            let mut restored = NbtCompound::new();
            loaded.write_nbt(&mut restored);
            assert_eq!(
                restored
                    .get_compound("BlockState")
                    .and_then(BlockStateCodec::state_from_nbt),
                Some(block.default_state.id)
            );
            assert_eq!(
                loaded.get_entity().data.load(Relaxed),
                i32::from(block.default_state.id.as_u16())
            );
            assert!(restored.get_compound("TileEntityData").is_none());
        }
        for _ in 0..40 {
            if actor.get_entity().is_removed() {
                break;
            }
            actor.tick(actor.as_ref(), &server);
        }
        assert!(actor.get_entity().is_removed());
        let expected = if suspicious {
            &Block::AIR
        } else {
            &Block::SAND
        };
        assert_eq!(world.get_block(&landing), expected);
        assert!(world.get_block_entity(&landing).is_none());
        assert!(
            world
                .entities
                .load()
                .iter()
                .all(|entity| entity.get_item_entity().is_none())
        );
    }
    world.players.store(Arc::default());
    client.close().await;
    server.shutdown().await;
    Ok(())
}
