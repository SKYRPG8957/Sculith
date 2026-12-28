use super::{
    Arc, GameMode, Inventory, Item, ItemStack, POS, Player, Result, Server, VarInt, build_base,
    menu, mixed_content_session, open, payment, place, replace_beacon, select, send,
};
use crate::{data::player_server::ServerPlayerData, net::PlayerConfig};
use sculith_inventory::player::player_inventory::PlayerInventory;
use sculith_nbt::compound::NbtCompound;
use sculith_protocol::java::server::play::SSetBeacon;
use std::{sync::Mutex, time::Duration};
use tokio::time::timeout;

const PAYMENT: &str = "SculithBeaconPayment";

fn fresh_player(template: &Player, nbt: &mut NbtCompound) -> Player {
    let mut fresh = Player::new(
        template.client.clone(),
        template.gameprofile.clone(),
        PlayerConfig::default(),
        &template.world(),
        GameMode::Survival,
    );
    ServerPlayerData::restore(&mut fresh, nbt);
    fresh
}

fn has_saved_offer(player: &Player) -> bool {
    let (_, data) = ServerPlayerData::capture(player);
    data.get_compound(PAYMENT).is_some()
}

fn marked(count: u8, item: &'static Item) -> ItemStack {
    let mut stack = ItemStack::new(count, item);
    stack.set_custom_name("Pyramid".to_owned());
    stack.set_repair_cost(7);
    stack
}

fn deposit_java(player: &Player) -> Result<()> {
    if player.inventory.held_item().is_empty() {
        player.inventory.set_held_item(marked(1, &Item::GOLD_INGOT));
    }
    let moved = menu(player)?
        .try_lock()
        .map_err(|_| "busy Java menu")?
        .quick_move(player, 28);
    assert!(!moved.is_empty());
    assert!(player.inventory.held_item().is_empty());
    Ok(())
}

fn cursor(player: &Player) -> Result<Arc<Mutex<ItemStack>>> {
    let screen = menu(player)?;
    let handler = screen.try_lock().map_err(|_| "busy menu")?;
    Ok(handler.get_behaviour().cursor_stack.clone())
}

async fn read_save(server: &Arc<Server>, player: &Player) -> Result<NbtCompound> {
    let id = player.save_id;
    let server = server.clone();
    tokio::task::spawn_blocking(move || server.player_data_storage.load_data(&id))
        .await??
        .ok_or_else(|| "missing player file".into())
}

async fn check_private_offers(
    server: &Arc<Server>,
    java: &Player,
    bedrock: &Player,
) -> Result<()> {
    for (player, expected) in [
        (java, marked(1, &Item::GOLD_INGOT)),
        (bedrock, marked(2, &Item::EMERALD)),
    ] {
        let mut image = read_save(server, player).await?;
        let offer = payment(player)?;
        let saved = image
            .get_compound(PAYMENT)
            .and_then(ItemStack::read_item_stack)
            .ok_or("missing offer")?;
        assert!(saved.are_equal(&offer));
        let fresh = fresh_player(player, &mut image);
        assert!(image.get_compound(PAYMENT).is_none());
        let recovered = fresh.inventory.held_item();
        assert!(recovered.are_equal(&expected));
        assert_ne!(recovered.uid, offer.uid);
        let mut resaved = ServerPlayerData::capture(&fresh).1;
        assert!(resaved.get_compound(PAYMENT).is_none());
        let again = fresh_player(player, &mut resaved);
        assert_eq!(again.inventory.count(expected.item), expected.item_count);
        assert_eq!(payment(player)?.uid, offer.uid);
    }
    Ok(())
}

fn check_forced_replacement(server: &Server, java: &Arc<Player>) -> Result<()> {
    // A forced replacement returns the original payment once, even if an old
    // menu handle still exists when the next snapshot is captured.
    let previous = menu(java)?;
    let guard = previous.try_lock().map_err(|_| "busy menu")?;
    assert!(ServerPlayerData::capture_backup(java).is_err());
    drop(guard);
    open(server, java)?;
    assert!(payment(java)?.is_empty());
    assert_eq!(java.inventory.count(&Item::GOLD_INGOT), 1);
    assert!(!has_saved_offer(java));
    drop(previous);
    java.close_handled_screen();
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn private_offers_survive_player_saves_and_retire_with_the_paid_selection() -> Result<()> {
    let root = tempfile::tempdir()?;
    crate::content::install_for_test(&root)?;
    let (server, world, [bedrock, java], client) = mixed_content_session(&root, "auto").await;
    build_base(&world);
    replace_beacon(&world);
    open(&server, &java)?;
    open(&server, &bedrock)?;
    deposit_java(&java)?;
    bedrock.inventory.set_held_item(marked(2, &Item::EMERALD));
    let id = bedrock.inventory.held_item().uid.get();
    let paid = send(&bedrock, &client, vec![vec![place(id)]], &[0])?.payment(-3, 1)?;

    let storage = &server.player_data_storage;
    timeout(Duration::from_secs(15), storage.save_all_players(&server)).await??;
    check_private_offers(&server, &java, &bedrock).await?;

    check_forced_replacement(&server, &java)?;
    open(&server, &java)?;
    deposit_java(&java)?;
    assert!(has_saved_offer(&java));
    let java_client = java.client.java().ok_or("missing Java client")?;
    let select_speed = || {
        java_client.handle_set_beacon(
            &java,
            &SSetBeacon {
                primary_effect: Some(VarInt(0)),
                secondary_effect: None,
            },
        );
    };
    let fence = &storage.checkpoint;
    let busy = fence.try_read().ok_or("storage fence already held")?;
    select_speed();
    assert_eq!(payment(&java)?.item_count, 1);
    send(&bedrock, &client, vec![select(paid)], &[1])?;
    assert_eq!(payment(&bedrock)?.uid.get(), paid);
    assert!(
        world
            .get_block_entity_nbt(&POS)
            .ok_or("missing beacon")?
            .get_string("primary_effect")
            .is_none()
    );
    drop(busy);
    send(&bedrock, &client, vec![select(paid), select(paid)], &[0, 1])?;
    assert!(payment(&bedrock)?.is_empty());
    assert!(fence.is_pending());
    select_speed();
    select_speed();
    assert!(payment(&java)?.is_empty());
    java.close_handled_screen();
    bedrock.close_handled_screen();
    world.players.store(Arc::default());
    server.tick();
    let receipt = timeout(Duration::from_secs(15), fence.read_ready())
        .await?
        .ok_or("checkpoint did not finish")?;
    drop(receipt);
    let mut paid_image = read_save(&server, &bedrock).await?;
    assert!(paid_image.get_compound(PAYMENT).is_none());
    let fresh = fresh_player(&bedrock, &mut paid_image);
    let expected = marked(1, &Item::EMERALD);
    assert!(fresh.inventory.held_item().are_equal(&expected));
    let mut java_image = read_save(&server, &java).await?;
    assert!(java_image.get_compound(PAYMENT).is_none());
    let spent = fresh_player(&java, &mut java_image);
    assert_eq!(spent.inventory.count(&Item::GOLD_INGOT), 0);
    java_client.close();
    client.close().await;
    world.level.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn full_storage_preserves_the_cursor_and_one_deferred_offer() -> Result<()> {
    let root = tempfile::tempdir()?;
    crate::content::install_for_test(&root)?;
    let (server, world, [_, java], client) = mixed_content_session(&root, "auto").await;
    build_base(&world);
    replace_beacon(&world);
    open(&server, &java)?;
    deposit_java(&java)?;
    for slot in 0..PlayerInventory::MAIN_SIZE {
        java.inventory.set_slot(slot, ItemStack::new(64, &Item::STONE));
    }
    let mut image = ServerPlayerData::capture(&java).1;
    let recovered = fresh_player(&java, &mut image);
    let restored = cursor(&recovered)?;
    assert!(
        restored
            .try_lock()
            .map_err(|_| "busy restored cursor")?
            .are_equal(&marked(1, &Item::GOLD_INGOT))
    );
    assert_eq!(recovered.inventory.count(&Item::GOLD_INGOT), 0);
    *cursor(&java)?.try_lock().map_err(|_| "busy cursor")? = ItemStack::new(2, &Item::DIRT);
    let mut full = ServerPlayerData::capture(&java).1;
    let deferred = fresh_player(&java, &mut full);
    let mut again = ServerPlayerData::capture(&deferred).1;
    assert!(again.get_compound(PAYMENT).is_some());
    let next = Arc::new(fresh_player(&java, &mut again));
    open(&server, &next)?;
    assert!(payment(&next)?.are_equal(&marked(1, &Item::GOLD_INGOT)));
    assert!(
        cursor(&next)?
            .try_lock()
            .map_err(|_| "busy existing cursor")?
            .are_equal(&ItemStack::new(2, &Item::DIRT))
    );
    next.inventory.set_slot(0, ItemStack::EMPTY.clone());
    next.inventory.set_slot(1, ItemStack::EMPTY.clone());
    next.close_handled_screen();
    assert_eq!(next.inventory.count(&Item::DIRT), 2);
    assert_eq!(next.inventory.count(&Item::GOLD_INGOT), 1);
    assert!(!has_saved_offer(&next));
    java.inventory.set_slot(0, ItemStack::EMPTY.clone());
    java.inventory.set_slot(1, ItemStack::EMPTY.clone());
    java.close_handled_screen();

    for invalid in [
        ItemStack::new(1, &Item::STONE),
        ItemStack::new(2, &Item::EMERALD),
    ] {
        let mut data = NbtCompound::new();
        invalid.write_item_stack(&mut data);
        let mut malformed = ServerPlayerData::capture(&java).1;
        malformed.put_compound(PAYMENT, data);
        let restored = fresh_player(&java, &mut malformed);
        assert!(!has_saved_offer(&restored));
        assert_eq!(restored.inventory.count(&Item::EMERALD), 0);
        let carried = cursor(&restored)?;
        assert!(carried.try_lock().map_err(|_| "busy cursor")?.is_empty());
    }
    world.players.store(Arc::default());
    java.client.java().ok_or("missing Java client")?.close();
    client.close().await;
    world.level.shutdown().await;
    Ok(())
}
