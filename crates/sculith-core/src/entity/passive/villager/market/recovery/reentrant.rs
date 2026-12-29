//! A plugin redirect must leave the replacement menu as the only payment owner.
use super::super::VillagerEntity;
use super::{
    Arc, INPUTS, Item, ItemStack, Player, Relaxed, Result, Server, ServerPlayerData,
    mixed_content_session, read, restore, screen, trader,
};
use crate::plugin::{
    BoxFuture, EventHandler,
    api::events::{
        EventPriority, inventory::inventory_open::InventoryOpenEvent,
        player::inventory_close::InventoryCloseEvent,
    },
};
use std::sync::{Weak, atomic::AtomicUsize};

struct Redirect {
    merchant: Weak<VillagerEntity>,
    calls: AtomicUsize,
}

impl Redirect {
    fn open_once(&self, player: &Player) {
        if self.calls.fetch_add(1, Relaxed) == 0
            && let Some(merchant) = self.merchant.upgrade()
            && player
                .open_handled_screen(merchant.as_ref(), None)
                .is_some()
        {
            assert!(screen(player, |h| h.set_selected_offer(0)).is_ok());
        }
    }
}

impl EventHandler<InventoryOpenEvent> for Redirect {
    fn handle_blocking<'a>(
        &'a self,
        _: &'a Arc<Server>,
        event: &'a mut InventoryOpenEvent,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move { self.open_once(&event.player) })
    }
}

impl EventHandler<InventoryCloseEvent> for Redirect {
    fn handle_blocking<'a>(
        &'a self,
        _: &'a Arc<Server>,
        event: &'a mut InventoryCloseEvent,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move { self.open_once(&event.player) })
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn merchant_redirect_during_open_or_close_keeps_only_the_replacement_payment() -> Result {
    let dir = tempfile::tempdir()?;
    crate::content::install_for_test(&dir)?;
    let (server, world, [bedrock, java], client) = mixed_content_session(&dir, "all").await;
    for buyer in [&java, &bedrock] {
        let previous = trader(&world, 5, 0, 1);
        let outer = trader(&world, 5, 0, 1);
        let replacement = trader(&world, 5, 0, 1);
        buyer
            .inventory
            .set_slot(0, ItemStack::new(12, &Item::EMERALD));
        let hook = Arc::new(Redirect {
            merchant: Arc::downgrade(&replacement),
            calls: AtomicUsize::new(0),
        });
        let closing = buyer.client.bedrock().is_some();
        if closing {
            assert!(buyer.open_handled_screen(previous.as_ref(), None).is_some());
            server.plugin_manager.register::<InventoryCloseEvent, _>(
                hook.clone(),
                EventPriority::Normal,
                true,
            );
        } else {
            server.plugin_manager.register::<InventoryOpenEvent, _>(
                hook.clone(),
                EventPriority::Normal,
                true,
            );
        }
        assert!(buyer.open_handled_screen(outer.as_ref(), None).is_none());
        assert_eq!(hook.calls.load(Relaxed), if closing { 1 } else { 2 });
        assert!(!previous.is_trading.load(Relaxed));
        assert!(!outer.is_trading.load(Relaxed));
        assert!(replacement.is_trading.load(Relaxed));
        assert_eq!(buyer.inventory.count_item(&Item::EMERALD), 0);
        screen(buyer, |h| {
            assert!(
                h.inventory
                    .get_stack(0)
                    .are_equal(&ItemStack::new(12, &Item::EMERALD))
            );
            assert_eq!(h.inventory.get_stack(2).item, &Item::ARROW);
        })?;

        // The simulation capture and a real out-of-band backup agree.
        let mut snapshot = ServerPlayerData::capture(buyer).1;
        assert_eq!(
            restore(buyer, &mut snapshot)
                .inventory
                .count_item(&Item::EMERALD),
            12
        );
        server.player_data_storage.save_all_players(&server).await?;
        let restored = restore(buyer, &mut read(&server, buyer).await?);
        assert_eq!(restored.inventory.count_item(&Item::EMERALD), 12);
        assert_eq!(restored.inventory.count_item(&Item::ARROW), 0);

        buyer.close_handled_screen();
        assert!(!replacement.is_trading.load(Relaxed));
        assert_eq!(buyer.inventory.count_item(&Item::EMERALD), 12);
        assert!(
            ServerPlayerData::capture_backup(buyer)?
                .1
                .get_compound(INPUTS)
                .is_none()
        );
    }
    world.players.store(Arc::default());
    client.close().await;
    server.shutdown().await;
    Ok(())
}
