use super::*;
use crate::{
    block::{blocks::redstone::dropper::DropperBlock, entities::dropper::DropperBlockEntity},
    net::bedrock::mixed_content_session,
    plugin::{
        BoxFuture, EventHandler, EventPriority,
        api::events::entity::{entity_spawn::EntitySpawnEvent, item_spawn::ItemSpawnEvent},
    },
    server::Server,
};
use std::sync::atomic::{AtomicI32, AtomicU8, Ordering::Relaxed};

const POS: BlockPos = BlockPos::new(8, 99, 9);
const SLOT: usize = 4;

struct Hooks {
    source: Arc<dyn Inventory>,
    step: AtomicU8,
    item: AtomicI32,
    entity: AtomicI32,
}

impl EventHandler<ItemSpawnEvent> for Hooks {
    fn handle_blocking<'a>(
        &'a self,
        _: &'a Arc<Server>,
        event: &'a mut ItemSpawnEvent,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            assert_eq!(event.item_name, Item::STONE.registry_key);
            assert_eq!(self.item.swap(event.entity_id, Relaxed), -1);
            assert_eq!(self.entity.load(Relaxed), -1);
            assert_eq!(self.source.get_stack(SLOT).item_count, 2);
            match self.step.load(Relaxed) {
                1 => event.cancelled = true,
                // Identical content with a new stack identity must survive the hook.
                3 => self.source.set_stack(SLOT, ItemStack::new(2, &Item::STONE)),
                _ => (),
            }
        })
    }
}

impl EventHandler<EntitySpawnEvent> for Hooks {
    fn handle_blocking<'a>(
        &'a self,
        _: &'a Arc<Server>,
        event: &'a mut EntitySpawnEvent,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            if event.entity_type != EntityType::ITEM.id.to_string() {
                return;
            }
            assert_eq!(self.item.load(Relaxed), event.entity_id);
            assert_eq!(self.entity.swap(event.entity_id, Relaxed), -1);
            match self.step.load(Relaxed) {
                2 => event.cancelled = true,
                4 => self
                    .source
                    .set_stack(SLOT, ItemStack::new(1, &Item::EMERALD)),
                _ => (),
            }
        })
    }
}

type Check = Result<(), Box<dyn std::error::Error>>;

async fn check_drop(block: &'static Block, behavior: &dyn BlockBehaviour) -> Check {
    let dir = tempfile::tempdir()?;
    crate::content::install_for_test(&dir)?;
    let (server, world, [_, java], client) = mixed_content_session(&dir, "all").await;
    let props = DispenserLikeProperties {
        facing: Facing::Up,
        triggered: true,
    };
    world.set_block_state(&POS, props.to_state_id(block), BlockFlags::NOTIFY_ALL);
    world.set_block_state(
        &POS.up(),
        Block::AIR.default_state.id,
        BlockFlags::NOTIFY_LISTENERS,
    );
    let source: Arc<dyn Inventory> = if block.id == Block::DISPENSER.id {
        let inventory = Arc::new(DispenserBlockEntity::new(POS));
        world.add_block_entity(inventory.clone());
        inventory
    } else {
        let inventory = Arc::new(DropperBlockEntity::new(POS));
        world.add_block_entity(inventory.clone());
        inventory
    };
    let hooks = Arc::new(Hooks {
        source,
        step: AtomicU8::new(0),
        item: AtomicI32::new(-1),
        entity: AtomicI32::new(-1),
    });
    server
        .plugin_manager
        .register::<ItemSpawnEvent, _>(hooks.clone(), EventPriority::Normal, true);
    server.plugin_manager.register::<EntitySpawnEvent, _>(
        hooks.clone(),
        EventPriority::Normal,
        true,
    );
    for step in 1..=5 {
        hooks.step.store(step, Relaxed);
        hooks.item.store(-1, Relaxed);
        hooks.entity.store(-1, Relaxed);
        let initial = ItemStack::new(2, &Item::STONE);
        hooks.source.set_stack(SLOT, initial.clone());
        behavior.on_scheduled_tick(OnScheduledTickArgs {
            world: &world,
            block,
            position: &POS,
        });
        let after = hooks.source.get_stack(SLOT);
        let id = hooks.item.load(Relaxed);
        assert_ne!(id, -1);
        assert_eq!(hooks.entity.load(Relaxed), if step == 1 { -1 } else { id });
        let entities = world.entities.load();
        let mut drops = entities.iter().filter_map(|e| e.get_item_entity());
        if step == 5 {
            assert_eq!(initial.uid, after.uid);
            assert!(after.are_equal(&ItemStack::new(1, &Item::STONE)));
            let drop = drops.next().ok_or("missing committed item")?;
            assert_eq!(drop.get_entity().entity_id, id);
            let stack = drop
                .get_item_stack()
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            assert!(stack.are_equal(&after));
        } else if step == 4 {
            assert!(after.are_equal(&ItemStack::new(1, &Item::EMERALD)));
        } else {
            assert!(after.are_equal(&initial));
            assert_eq!(after.uid == initial.uid, step != 3);
        }
        assert!(drops.next().is_none(), "unexpected drop in step {step}");
    }
    world.players.store(Arc::default());
    java.client.java().ok_or("missing Java client")?.close();
    client.close().await;
    world.level.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn scheduled_drops_commit_once_after_both_hooks() -> Check {
    check_drop(&Block::DISPENSER, &DispenserBlock).await?;
    check_drop(&Block::DROPPER, &DropperBlock).await
}
