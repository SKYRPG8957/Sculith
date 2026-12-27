use super::{Hand, Item, ItemBehaviour, ItemStack, MapItem};
use crate::{
    entity::item::ItemEntity,
    net::bedrock::mixed_content_session,
    plugin::{
        BoxFuture, EventHandler,
        api::events::{
            EventPriority,
            entity::{entity_spawn::EntitySpawnEvent, item_spawn::ItemSpawnEvent},
        },
    },
    server::Server,
};
use sculith_data::data_component_impl::MapIdImpl;
use std::sync::{
    Arc,
    atomic::{AtomicI32, AtomicUsize, Ordering::Relaxed},
};

#[derive(Default)]
struct Hooks {
    items: AtomicUsize,
    actors: AtomicUsize,
    last: AtomicI32,
}

impl EventHandler<ItemSpawnEvent> for Hooks {
    fn handle_blocking<'a>(
        &'a self,
        _: &'a Arc<Server>,
        event: &'a mut ItemSpawnEvent,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            if self.items.fetch_add(1, Relaxed) == 0 {
                event.cancelled = true;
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
            self.last.store(event.entity_id, Relaxed);
            if self.actors.fetch_add(1, Relaxed) == 0 {
                event.cancelled = true;
            }
        })
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn blank_map_drops_charge_one_sheet_only_after_spawn_approval()
-> Result<(), Box<dyn std::error::Error>> {
    let folder = tempfile::tempdir()?;
    crate::content::install_for_test(&folder)?;
    let (server, world, [be, java], client) = mixed_content_session(&folder, "cartography").await;
    let gate = Arc::new(Hooks::default());
    server
        .plugin_manager
        .register::<ItemSpawnEvent, _>(gate.clone(), EventPriority::Normal, true);
    server.plugin_manager.register::<EntitySpawnEvent, _>(
        gate.clone(),
        EventPriority::Normal,
        true,
    );
    be.inventory
        .main_inventory
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .fill(ItemStack::new(64, &Item::STONE));
    let mut sheet = ItemStack::new(2, &Item::MAP);
    sheet.set_map_tracking(false);
    be.inventory.set_held_item(sheet.clone());
    for _ in 0..2 {
        MapItem.normal_use(&Item::MAP, &be);
        assert!(be.inventory.held_item().are_equal(&sheet));
        assert!(server.map_manager.maps.is_empty());
    }
    MapItem.normal_use(&Item::MAP, &be);
    assert_eq!(be.inventory.held_item().item_count, 1);
    assert_eq!(server.map_manager.maps.len(), 1);
    let actor = world
        .get_entity_by_id(gate.last.load(Relaxed))
        .ok_or("missing drop")?;
    let drop = actor
        .cast_any()
        .downcast_ref::<ItemEntity>()
        .ok_or("not an item")?;
    let id = {
        let stack = drop
            .get_item_stack()
            .try_lock()
            .map_err(|_| "locked item")?;
        assert_eq!(stack.item.id, Item::FILLED_MAP.id);
        assert!(!stack.map_tracks_players());
        stack
            .get_data_component::<MapIdImpl>()
            .ok_or("no map id")?
            .id
    };
    assert_eq!(id, 0);
    assert!(server.map_manager.get_map(id).is_some());
    java.inventory
        .set_stack_in_hand(Hand::Left, ItemStack::new(2, &Item::MAP));
    MapItem.normal_use_with_hand(&Item::MAP, &java, 0.0, 0.0, Hand::Left);
    assert_eq!(java.inventory.get_stack_in_hand(Hand::Left).item_count, 1);
    assert_eq!(java.inventory.get_slot(0).item.id, Item::FILLED_MAP.id);
    MapItem.normal_use_with_hand(&Item::MAP, &java, 0.0, 0.0, Hand::Left);
    assert_eq!(
        java.inventory.get_stack_in_hand(Hand::Left).item.id,
        Item::FILLED_MAP.id
    );
    assert_eq!(server.map_manager.maps.len(), 3);
    world.players.store(Arc::default());
    java.client.java().ok_or("missing Java session")?.close();
    client.close().await;
    world.level.shutdown().await;
    Ok(())
}
