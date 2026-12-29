//! Closing a full merchant menu can veto or redirect each item spawn.
use super::super::{VillagerEntity, World};
use super::{
    Arc, INPUTS, Item, ItemStack, Player, PlayerInventory, PoisonError, Relaxed, Result,
    ScreenHandler, Server, ServerPlayerData, StatisticCategory, emeralds, mixed_content_session,
    read, restore, screen, trader,
};
use crate::{
    entity::item::ItemEntity,
    plugin::{
        BoxFuture, EventHandler,
        api::events::{EventPriority, entity::entity_spawn::EntitySpawnEvent},
    },
};
use sculith_data::entity::EntityType;
use std::sync::{Mutex, Weak, atomic::AtomicBool};

#[derive(Default)]
struct Gate {
    buyer: Weak<Player>,
    replacement: Weak<VillagerEntity>,
    locked: AtomicBool,
    spawns: Mutex<Vec<i32>>,
}

impl EventHandler<EntitySpawnEvent> for Gate {
    fn handle_blocking<'a>(
        &'a self,
        _: &'a Arc<Server>,
        event: &'a mut EntitySpawnEvent,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            if event.entity_type != EntityType::ITEM.id.to_string() {
                return;
            }
            let Some(buyer) = self.buyer.upgrade() else {
                return;
            };
            let number = {
                let mut ids = self.spawns.lock().unwrap_or_else(PoisonError::into_inner);
                ids.push(event.entity_id);
                ids.len()
            };
            // Never hang a regressing build by re-entering a locked menu.
            if !buyer
                .current_screen_handler
                .try_lock()
                .is_ok_and(|s| s.try_lock().is_ok())
            {
                self.locked.store(true, Relaxed);
                event.cancelled = true;
                return;
            }
            if let Some(next) = self.replacement.upgrade() {
                if number == 1 {
                    assert!(buyer.open_handled_screen(next.as_ref(), None).is_some());
                }
            } else {
                // Only approve the three emeralds left after a partial merge.
                event.cancelled = number != 2;
            }
        })
    }
}

fn check_drops(world: &World, buyer: &Player, gate: &Gate, redirect: bool) -> Result {
    let ids = gate
        .spawns
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    assert_eq!(ids.len(), if redirect { 1 } else { 3 });
    assert!(world.get_entity_by_id(ids[0]).is_none());
    if redirect {
        screen(buyer, |h| {
            assert!(h.inventory.get_stack(0).are_equal(&emeralds(3)));
            assert_eq!(h.inventory.get_stack(1).item, &Item::COMPASS);
        })?;
    } else {
        assert!(world.get_entity_by_id(ids[2]).is_none());
        let entity = world.get_entity_by_id(ids[1]).ok_or("missing refund")?;
        let drop = entity
            .cast_any()
            .downcast_ref::<ItemEntity>()
            .ok_or("wrong refund")?;
        assert!(
            drop.get_item_stack()
                .try_lock()
                .map_err(|_| "locked refund")?
                .are_equal(&emeralds(3))
        );
    }
    for (item, count) in [
        (&Item::EMERALD, if redirect { 0 } else { 3 }),
        (&Item::COMPASS, 0),
        (&Item::DIAMOND, 0),
    ] {
        assert_eq!(
            buyer.get_stat(StatisticCategory::Dropped, i32::from(item.id)),
            count
        );
    }
    Ok(())
}

async fn check_full_close(redirect: bool) -> Result {
    let dir = tempfile::tempdir()?;
    crate::content::install_for_test(&dir)?;
    let (server, world, [bedrock, java], client) = mixed_content_session(&dir, "all").await;
    let buyer = if redirect { &bedrock } else { &java };
    let first = trader(&world, 5, 0, 1);
    let next = trader(&world, 5, 0, 1);
    let gate = Arc::new(Gate {
        buyer: Arc::downgrade(buyer),
        replacement: if redirect {
            Arc::downgrade(&next)
        } else {
            Weak::new()
        },
        ..Gate::default()
    });
    server.plugin_manager.register::<EntitySpawnEvent, _>(
        gate.clone(),
        EventPriority::Normal,
        true,
    );
    assert!(buyer.open_handled_screen(first.as_ref(), None).is_some());
    for index in 0..PlayerInventory::MAIN_SIZE {
        buyer
            .inventory
            .set_slot(index, ItemStack::new(64, &Item::STONE));
    }
    buyer.inventory.set_slot(0, emeralds(60));
    screen(buyer, |h| {
        h.inventory.set_stack(0, emeralds(7));
        h.inventory.set_stack(1, ItemStack::new(1, &Item::COMPASS));
        *h.get_behaviour()
            .cursor_stack
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = ItemStack::new(2, &Item::DIAMOND);
    })?;
    buyer.close_handled_screen();
    assert!(!gate.locked.load(Relaxed));
    assert!(!first.is_trading.load(Relaxed));
    assert_eq!(next.is_trading.load(Relaxed), redirect);
    assert!(buyer.inventory.get_slot(0).are_equal(&emeralds(64)));
    check_drops(&world, buyer, &gate, redirect)?;
    for index in 1..=3 {
        buyer.inventory.set_slot(index, ItemStack::EMPTY.clone());
    }
    server.player_data_storage.save_all_players(&server).await?;
    let fresh = restore(buyer, &mut read(&server, buyer).await?);
    assert_eq!(
        fresh.inventory.count_item(&Item::EMERALD),
        if redirect { 67 } else { 64 }
    );
    assert_eq!(fresh.inventory.count_item(&Item::COMPASS), 1);
    assert_eq!(fresh.inventory.count_item(&Item::DIAMOND), 2);
    assert!(
        ServerPlayerData::capture(&fresh)
            .1
            .get_compound(INPUTS)
            .is_none()
    );
    if redirect {
        buyer.close_handled_screen();
        assert!(!next.is_trading.load(Relaxed));
        assert_eq!(buyer.inventory.count_item(&Item::EMERALD), 67);
    }
    world.players.store(Arc::default());
    client.close().await;
    server.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn merchant_close_veto_retains_only_rejected_overflow() -> Result {
    check_full_close(false).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn merchant_close_reopened_in_spawn_hook_cannot_drop_the_same_payment() -> Result {
    check_full_close(true).await
}
