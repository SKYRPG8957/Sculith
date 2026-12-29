//! Exercise actual Bedrock and Java result requests, including two vetoes while a
//! second purchase of the same map remains available.
use super::{Result, mixed_content_session, screen, trader};
use crate::{
    entity::{item::ItemEntity, mob::Mob, player::Player},
    plugin::{
        BoxFuture, EventHandler,
        api::events::{
            EventPriority, entity::entity_spawn::EntitySpawnEvent,
            player::player_drop_item::PlayerDropItemEvent,
        },
    },
    server::Server,
};
use sculith_data::{
    data_component_impl::MapIdImpl, entity::EntityType, item::Item, item_stack::ItemStack,
    statistic::StatisticCategory,
};
use sculith_inventory::screen_handler::ScreenHandler;
use sculith_protocol::{
    bedrock::{
        network_item::{ContainerName as Name, FullContainerName},
        server::item_stack_request::{
            ItemStackRequest, ItemStackRequestAction as Action, ItemStackRequestSlotInfo as Info,
            SItemStackRequest,
        },
    },
    codec::{item_stack_seralizer::OptionalItemStackHash, var_int::VarInt},
    java::server::play::{SClickSlot, SlotActionType},
};
use std::sync::{
    Arc, PoisonError, Weak,
    atomic::{AtomicBool, AtomicI32, AtomicUsize, Ordering::Relaxed},
};

#[derive(Default)]
struct Gate {
    drops: AtomicUsize,
    spawns: AtomicUsize,
    last_id: AtomicI32,
    buyer: Weak<Player>,
    orbs: AtomicUsize,
    locked: AtomicBool,
    delivered: AtomicBool,
}

impl EventHandler<PlayerDropItemEvent> for Gate {
    fn handle_blocking<'a>(
        &'a self,
        _: &'a Arc<Server>,
        event: &'a mut PlayerDropItemEvent,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            match self.drops.fetch_add(1, Relaxed) {
                0 => event.cancelled = true,
                4 => event.player.close_handled_screen(),
                _ => {}
            }
        })
    }
}

impl EventHandler<EntitySpawnEvent> for Gate {
    fn handle_blocking<'a>(
        &'a self,
        _: &'a Arc<Server>,
        event: &'a mut EntitySpawnEvent,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            if event.entity_type == EntityType::EXPERIENCE_ORB.id.to_string() {
                // A real listener could close the screen here. Probe both locks
                // without hanging the test when the callback is reentrant.
                if let Some(buyer) = self.buyer.upgrade() {
                    let available = buyer
                        .current_screen_handler
                        .try_lock()
                        .is_ok_and(|screen| screen.try_lock().is_ok());
                    self.locked.fetch_or(!available, Relaxed);
                    self.delivered.store(
                        buyer.inventory.get_slot(2).item == &Item::BURIED_TRIAL_CHAMBERS_MAP,
                        Relaxed,
                    );
                }
                self.orbs.fetch_add(1, Relaxed);
                return;
            }
            if let Some(buyer) = self.buyer.upgrade() {
                let available = buyer
                    .current_screen_handler
                    .try_lock()
                    .is_ok_and(|screen| screen.try_lock().is_ok());
                self.locked.fetch_or(!available, Relaxed);
            }
            self.last_id.store(event.entity_id, Relaxed);
            if self.spawns.fetch_add(1, Relaxed) == 0 {
                event.cancelled = true;
            }
        })
    }
}

fn slot(name: Name, slot_id: u8, stack_id: i32) -> Info {
    Info {
        container_name: FullContainerName {
            container_name: name,
            dynamic_id: None,
        },
        slot_id,
        stack_id,
    }
}

fn request(id: i32, action: Action) -> SItemStackRequest {
    SItemStackRequest {
        requests: vec![ItemStackRequest {
            request_id: VarInt(id),
            actions: vec![action],
            filter_strings: Vec::new(),
            filter_cause: 0,
        }],
    }
}

fn register_gate(server: &Server, player: &Arc<Player>) -> Arc<Gate> {
    let gate = Arc::new(Gate {
        buyer: Arc::downgrade(player),
        ..Gate::default()
    });
    server.plugin_manager.register::<PlayerDropItemEvent, _>(
        gate.clone(),
        EventPriority::Normal,
        true,
    );
    server.plugin_manager.register::<EntitySpawnEvent, _>(
        gate.clone(),
        EventPriority::Normal,
        true,
    );
    gate
}

fn configure_map_trade(merchant: &super::VillagerEntity, id: i32) -> ItemStack {
    let mut map = ItemStack::new(1, &Item::BURIED_TRIAL_CHAMBERS_MAP);
    map.set_data_component(MapIdImpl { id });
    let mut offers = merchant
        .offers
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    offers[0].reward_exp = true;
    offers[0].output = map.clone().into();
    offers[0].cost_b = Some(ItemStack::new(1, &Item::COMPASS).into());
    map
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bedrock_map_drops_only_charge_for_spawned_results_and_keep_the_next_preview() -> Result {
    let dir = tempfile::tempdir()?;
    crate::content::install_for_test(&dir)?;
    let (server, world, [player, _], client) = mixed_content_session(&dir, "all").await;
    let merchant = trader(&world, 5, 0, 4);
    let id = server.try_next_map_id().ok_or("map ID")?;
    let _registered = server.map_manager.create_world_map(id, &world, 10, 10, 2);
    let map = configure_map_trade(&merchant, id);
    assert!(merchant.mob_interact(&player, &mut ItemStack::EMPTY.clone()));
    screen(&player, |h| {
        h.inventory.set_stack(0, ItemStack::new(48, &Item::EMERALD));
        h.inventory.set_stack(1, ItemStack::new(4, &Item::COMPASS));
        h.update_result_slot();
    })?;
    let gate = register_gate(&server, &player);
    let drop_map = |request_id, name| {
        let action = Action::Drop {
            source: slot(name, 50, map.uid.get()),
            count: 1,
            randomly: false,
        };
        client.handle_item_stack_request(&player, request(request_id, action));
    };
    let mut last = None;
    for (request_id, name, sales) in [
        (-1, Name::CreatedOutput, 0),
        (-2, Name::Trade2ResultPreview, 0),
        (-3, Name::TradeResultPreview, 1),
        (-4, Name::CreatedOutput, 2),
    ] {
        let orbs = gate.orbs.load(Relaxed);
        drop_map(request_id, name);
        assert_eq!(gate.orbs.load(Relaxed) > orbs, sales > 0);
        screen(&player, |h| {
            assert_eq!(h.offers[0].uses, i32::from(sales));
            assert_eq!(h.inventory.get_stack(0).item_count, 48 - 12 * sales);
            assert_eq!(h.inventory.get_stack(1).item_count, 4 - sales);
            assert!(h.inventory.get_stack(2).are_equal(&map));
        })?;
        let entity_id = gate.last_id.load(Relaxed);
        if sales > 0 {
            assert_ne!(last.replace(entity_id), Some(entity_id));
            let actor = world
                .get_entity_by_id(entity_id)
                .ok_or("missing paid map")?;
            let item = actor
                .cast_any()
                .downcast_ref::<ItemEntity>()
                .ok_or("wrong drop")?;
            let stack = item.get_item_stack().try_lock().map_err(|_| "busy drop")?;
            assert!(stack.are_equal(&map));
            assert_ne!(stack.uid, map.uid);
        } else if request_id == -2 {
            assert!(world.get_entity_by_id(entity_id).is_none());
        }
    }
    // The other result alias resolves to the same paid slot.
    assert!(!gate.delivered.load(Relaxed));
    client.handle_item_stack_request(
        &player,
        request(
            -5,
            Action::Take {
                count: 1,
                source: slot(Name::CraftingOutputPreview, 50, map.uid.get()),
                destination: slot(Name::CombinedHotBarAndInventory, 2, 0),
            },
        ),
    );
    assert!(player.inventory.get_slot(2).are_equal(&map));
    assert!(!gate.locked.load(Relaxed));
    assert!(gate.delivered.load(Relaxed));
    // The last hook closes the menu. Its payment returns to the inventory.
    let orbs = gate.orbs.load(Relaxed);
    drop_map(-6, Name::Trade2ResultPreview);
    assert_eq!(gate.orbs.load(Relaxed), orbs);
    assert_eq!(gate.drops.load(Relaxed), 5);
    assert_eq!(gate.spawns.load(Relaxed), 3);
    assert_eq!(merchant.xp.load(Relaxed), 30);
    assert_eq!(
        merchant
            .offers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)[0]
            .uses,
        3
    );
    assert_eq!(player.inventory.count_item(&Item::EMERALD), 12);
    assert_eq!(player.inventory.count_item(&Item::COMPASS), 1);
    assert_eq!(player.inventory.count_item(map.item), 1);
    assert_eq!(
        player.get_stat(StatisticCategory::Dropped, i32::from(map.item.id)),
        2
    );
    world.players.store(Arc::default());
    client.close().await;
    server.shutdown().await;
    Ok(())
}

fn throw(player: &Arc<Player>, server: &Arc<Server>, window: u8, button: i8) {
    player.on_slot_click(
        SClickSlot {
            sync_id: VarInt(i32::from(window)),
            revision: VarInt(0),
            slot: 2,
            button,
            mode: SlotActionType::Throw,
            length_of_array: VarInt(0),
            array_of_changed_slots: Vec::new(),
            carried_item: OptionalItemStackHash(None),
        },
        server,
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn java_map_throw_waits_for_spawn_and_charges_once_per_drop() -> Result {
    let dir = tempfile::tempdir()?;
    crate::content::install_for_test(&dir)?;
    let (server, world, [_, player], client) = mixed_content_session(&dir, "all").await;
    let merchant = trader(&world, 5, 0, 3);
    let id = server.try_next_map_id().ok_or("map ID")?;
    let _registered = server.map_manager.create_world_map(id, &world, 10, 10, 2);
    let map = configure_map_trade(&merchant, id);
    assert!(merchant.mob_interact(&player, &mut ItemStack::EMPTY.clone()));
    let (window, cursor) = screen(&player, |h| {
        h.inventory.set_stack(0, ItemStack::new(36, &Item::EMERALD));
        h.inventory.set_stack(1, ItemStack::new(3, &Item::COMPASS));
        h.update_result_slot();
        (h.sync_id(), h.get_behaviour().cursor_stack.clone())
    })?;
    let gate = register_gate(&server, &player);
    let held = ItemStack::new(1, &Item::DIAMOND);
    *cursor.lock().unwrap_or_else(PoisonError::into_inner) = held.clone();
    throw(&player, &server, window, 0);
    assert_eq!(gate.drops.load(Relaxed), 0);
    assert!(
        cursor
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .are_equal(&held)
    );
    *cursor.lock().unwrap_or_else(PoisonError::into_inner) = ItemStack::EMPTY.clone();

    let mut last = None;
    // PlayerDropItemEvent rejects Q, EntitySpawnEvent rejects Ctrl-Q. Retry both.
    for (button, spawns, sales) in [(0, 0, 0), (1, 1, 0), (0, 2, 1), (1, 3, 2)] {
        let orbs = gate.orbs.load(Relaxed);
        throw(&player, &server, window, button);
        assert!(!gate.locked.load(Relaxed));
        assert_eq!(gate.spawns.load(Relaxed), spawns);
        assert_eq!(gate.orbs.load(Relaxed) > orbs, sales > 0);
        assert_eq!(
            player.get_stat(StatisticCategory::Dropped, i32::from(map.item.id)),
            i32::from(sales)
        );
        screen(&player, |h| {
            assert_eq!(h.offers[0].uses, i32::from(sales));
            assert_eq!(h.inventory.get_stack(0).item_count, 36 - 12 * sales);
            assert_eq!(h.inventory.get_stack(1).item_count, 3 - sales);
            assert!(h.inventory.get_stack(2).are_equal(&map));
        })?;
        let entity_id = gate.last_id.load(Relaxed);
        if sales > 0 {
            assert_ne!(last.replace(entity_id), Some(entity_id));
            let entity = world
                .get_entity_by_id(entity_id)
                .ok_or("missing paid drop")?;
            let dropped = entity
                .cast_any()
                .downcast_ref::<ItemEntity>()
                .ok_or("not an item")?;
            let stack = dropped
                .get_item_stack()
                .try_lock()
                .map_err(|_| "busy drop")?;
            assert!(stack.are_equal(&map));
            assert_ne!(stack.uid, map.uid);
        } else if spawns == 1 {
            assert!(world.get_entity_by_id(entity_id).is_none());
        }
    }
    // The final drop callback closes the merchant and returns unspent inputs.
    throw(&player, &server, window, 1);
    assert_eq!(gate.spawns.load(Relaxed), 3);
    assert_eq!(merchant.xp.load(Relaxed), 20);
    assert_eq!(player.inventory.count_item(&Item::EMERALD), 12);
    assert_eq!(player.inventory.count_item(&Item::COMPASS), 1);
    assert_eq!(player.inventory.count_item(map.item), 0);
    world.players.store(Arc::default());
    client.close().await;
    server.shutdown().await;
    Ok(())
}

struct EditDuringSpawn {
    buyer: Weak<Player>,
    attempts: AtomicUsize,
    last_id: AtomicI32,
}

impl EventHandler<EntitySpawnEvent> for EditDuringSpawn {
    fn handle_blocking<'a>(
        &'a self,
        _: &'a Arc<Server>,
        event: &'a mut EntitySpawnEvent,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            if event.entity_type != EntityType::ITEM.id.to_string() {
                return;
            }
            self.last_id.store(event.entity_id, Relaxed);
            let Some(player) = self.buyer.upgrade() else {
                return;
            };
            let Ok(current) = player.current_screen_handler.try_lock() else {
                return;
            };
            let Ok(screen) = current.try_lock() else {
                return;
            };
            let menu = screen.get_behaviour();
            if self.attempts.fetch_add(1, Relaxed) == 0 {
                // Identical payment, different identity. The old action no longer owns it.
                menu.slots[1].set_stack(ItemStack::new(1, &Item::COMPASS));
            } else {
                *menu
                    .cursor_stack
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner) = ItemStack::new(1, &Item::DIAMOND);
            }
        })
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn java_map_throw_rechecks_payment_identity_and_empty_cursor_after_spawn_hook() -> Result {
    let dir = tempfile::tempdir()?;
    crate::content::install_for_test(&dir)?;
    let (server, world, [_, player], client) = mixed_content_session(&dir, "all").await;
    let merchant = trader(&world, 5, 0, 1);
    let id = server.try_next_map_id().ok_or("map ID")?;
    let _registered = server.map_manager.create_world_map(id, &world, 10, 10, 2);
    let map = configure_map_trade(&merchant, id);
    assert!(merchant.mob_interact(&player, &mut ItemStack::EMPTY.clone()));
    let (window, original_id) = screen(&player, |h| {
        h.inventory.set_stack(0, ItemStack::new(12, &Item::EMERALD));
        h.inventory.set_stack(1, ItemStack::new(1, &Item::COMPASS));
        h.update_result_slot();
        (h.sync_id(), h.inventory.get_stack(1).uid)
    })?;
    let gate = Arc::new(EditDuringSpawn {
        buyer: Arc::downgrade(&player),
        attempts: AtomicUsize::default(),
        last_id: AtomicI32::default(),
    });
    server.plugin_manager.register::<EntitySpawnEvent, _>(
        gate.clone(),
        EventPriority::Normal,
        true,
    );
    for button in [0, 1] {
        throw(&player, &server, window, button);
        assert!(world.get_entity_by_id(gate.last_id.load(Relaxed)).is_none());
        screen(&player, |h| {
            assert_eq!(h.offers[0].uses, 0);
            assert_eq!(h.inventory.get_stack(0).item_count, 12);
            assert_ne!(h.inventory.get_stack(1).uid, original_id);
            assert_eq!(h.inventory.get_stack(1).item, &Item::COMPASS);
            assert!(h.inventory.get_stack(2).are_equal(&map));
            let cursor = h
                .get_behaviour()
                .cursor_stack
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            assert_eq!(cursor.is_empty(), button == 0);
            if button == 1 {
                assert_eq!(cursor.item, &Item::DIAMOND);
            }
        })?;
    }
    assert_eq!(gate.attempts.load(Relaxed), 2);
    assert_eq!(merchant.xp.load(Relaxed), 0);
    assert_eq!(
        player.get_stat(StatisticCategory::Dropped, i32::from(map.item.id)),
        0
    );
    player.close_handled_screen();
    world.players.store(Arc::default());
    client.close().await;
    server.shutdown().await;
    Ok(())
}
