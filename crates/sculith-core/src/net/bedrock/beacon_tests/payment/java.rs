use super::super::{Java, RawPacket, close_clients, prepare_clients};
use super::{
    Arc, BoxFuture, EventHandler, EventPriority, Gate, Inventory, InventoryClickEvent, Item,
    ItemStack, Player, Relaxed, Result, Server, build_base, menu, mixed_content_session, open,
    payment, replace_beacon,
};
use crate::plugin::api::events::{
    Cancellable, Payload,
    inventory::{CraftItemEvent, PrepareItemCraftEvent},
};
use sculith_protocol::{java::server::play::SClickSlot, packet::MultiVersionJavaPacket};
use std::sync::atomic::AtomicUsize;

#[derive(Default)]
struct CraftVeto(AtomicUsize);

impl<E: Payload + Cancellable> EventHandler<E> for CraftVeto {
    fn handle_blocking<'a>(
        &'a self,
        _server: &'a Arc<Server>,
        event: &'a mut E,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            self.0.fetch_add(1, Relaxed);
            event.set_cancelled(true);
        })
    }
}

fn shift_click(server: &Arc<Server>, player: &Arc<Player>, slot: u8) -> Result<()> {
    let client = player.client.java().ok_or("missing Java client")?;
    let (window, revision) = {
        let current = menu(player)?;
        let handler = current.try_lock().map_err(|_| "busy menu")?;
        let revision = handler.get_behaviour().revision.load(Relaxed);
        (handler.sync_id(), u8::try_from(revision)?)
    };
    // Both IDs fit a single VarInt byte here. QuickMove with no client predictions.
    assert!(revision < 128);
    let packet = RawPacket {
        id: SClickSlot::to_id(Java::V_26_4_1),
        payload: vec![window, revision, 0, slot, 0, 1, 0, 0].into(),
    };
    client
        .handle_play_packet(player, server, &packet)
        .map_err(|_| "Java beacon click failed".into())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn java_beacon_clicks_stay_with_the_original_payment_slot() -> Result<()> {
    let root = tempfile::tempdir()?;
    crate::content::install_for_test(&root)?;
    let (server, world, [bedrock, java], client) = mixed_content_session(&root, "all").await;
    prepare_clients(&java, &bedrock)?;
    let connection = java.client.java().ok_or("missing Java client")?;
    connection.version.store(Java::V_26_4_1);
    build_base(&world);
    replace_beacon(&world);
    open(&server, &java)?;
    let gate = Arc::new(Gate::default());
    let veto = Arc::new(CraftVeto::default());
    let plugins = &server.plugin_manager;
    plugins.register::<InventoryClickEvent, _>(gate.clone(), EventPriority::Normal, true);
    plugins.register::<CraftItemEvent, _>(veto.clone(), EventPriority::Normal, true);
    plugins.register::<PrepareItemCraftEvent, _>(veto.clone(), EventPriority::Normal, true);

    let emeralds = ItemStack::new(2, &Item::EMERALD);
    let id = emeralds.uid;
    java.inventory.set_held_item(emeralds);
    let reject = |action| -> Result<()> {
        gate.action.store(action, Relaxed);
        shift_click(&server, &java, 28)?;
        let held = java.inventory.held_item();
        assert_eq!((held.uid, held.item_count), (id, 2));
        assert!(payment(&java)?.is_empty());
        Ok(())
    };
    reject(1)?;
    reject(2)?;

    // Reuse the original numeric ID on reopen, as after a full menu ID cycle.
    let original = menu(&java)?;
    let window = java.screen_handler_sync_id.load(Relaxed);
    for _ in 1..100 {
        java.increment_screen_handler_sync_id();
    }
    reject(2)?;
    assert_eq!(java.screen_handler_sync_id.load(Relaxed), window);
    assert!(!Arc::ptr_eq(&original, &menu(&java)?));

    // A new block entity at the original position also invalidates the click.
    reject(3)?;
    java.close_handled_screen();
    open(&server, &java)?;

    // A stack of two travels between inventory sections without paying.
    shift_click(&server, &java, 28)?;
    assert!(java.inventory.held_item().is_empty());
    assert!(payment(&java)?.is_empty());
    assert_eq!(java.inventory.get_stack(9).item_count, 2);
    shift_click(&server, &java, 1)?;
    assert_eq!(java.inventory.held_item().item_count, 2);
    assert!(java.inventory.get_stack(9).is_empty());
    assert!(payment(&java)?.is_empty());

    java.inventory
        .set_stack(9, ItemStack::new(1, &Item::DIAMOND));
    shift_click(&server, &java, 1)?;
    let paid = payment(&java)?;
    assert_eq!((paid.item.id, paid.item_count), (Item::DIAMOND.id, 1));
    assert_eq!(java.inventory.count(&Item::DIAMOND), 0);

    // No replacement or consumption of a payment while the slot is full.
    java.inventory
        .set_stack(1, ItemStack::new(1, &Item::GOLD_INGOT));
    shift_click(&server, &java, 29)?;
    assert_eq!(java.inventory.get_stack(9).item.id, Item::GOLD_INGOT.id);
    assert_eq!(payment(&java)?.uid, paid.uid);
    shift_click(&server, &java, 0)?;
    assert!(payment(&java)?.is_empty());
    assert_eq!(java.inventory.count(&Item::DIAMOND), 1);
    assert_eq!(java.inventory.count(&Item::GOLD_INGOT), 1);
    assert_eq!(java.inventory.count(&Item::EMERALD), 2);
    assert_eq!(gate.calls.load(Relaxed), 9);
    assert_eq!(veto.0.load(Relaxed), 0);

    java.close_handled_screen();
    close_clients(&world, &java, &bedrock, &client).await?;
    world.level.shutdown().await;
    Ok(())
}
