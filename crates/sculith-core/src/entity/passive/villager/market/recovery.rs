//! Save the real buyer while the merchant is still open. Loading a new
//! player from that file must not depend on the original merchant surviving.
use super::{
    Arc, EntityBase, Item, ItemStack, Mob, NbtCompound, POS, Player, PoisonError, Relaxed, Result,
    ScreenHandler, SlotActionType, mixed_content_session, screen, trader,
};
use crate::{data::player_server::ServerPlayerData, net::PlayerConfig, server::Server};
use sculith_data::{
    data_component_impl::MapIdImpl,
    statistic::{CustomStatistic, StatisticCategory},
};
use sculith_inventory::player::player_inventory::PlayerInventory;
use sculith_protocol::{
    bedrock::{
        network_item::{ContainerName as Name, FullContainerName},
        server::item_stack_request::{
            ItemStackRequest, ItemStackRequestAction as Action, ItemStackRequestSlotInfo as Info,
            SItemStackRequest,
        },
    },
    codec::{item_stack_seralizer::OptionalItemStackHash, var_int::VarInt},
    java::server::play::SClickSlot,
};
use sculith_util::GameMode;

mod overflow;
mod packet;
mod reentrant;

const INPUTS: &str = "SculithMerchantInputs";

fn restore(template: &Player, image: &mut NbtCompound) -> Player {
    let mut fresh = Player::new(
        template.client.clone(),
        template.gameprofile.clone(),
        PlayerConfig::default(),
        &template.world(),
        GameMode::Survival,
    );
    ServerPlayerData::restore(&mut fresh, image);
    assert!(image.get_compound(INPUTS).is_none());
    fresh
}

async fn read(server: &Arc<Server>, player: &Player) -> Result<NbtCompound> {
    let id = player.save_id;
    let server = server.clone();
    tokio::task::spawn_blocking(move || server.player_data_storage.load_data(&id))
        .await??
        .ok_or_else(|| "missing player save".into())
}

fn purchase(player: &Arc<Player>, server: &Arc<Server>, window: u8, output: &ItemStack) {
    if let Some(client) = player.client.bedrock() {
        let slot = |container_name, slot_id, stack_id| Info {
            container_name: FullContainerName {
                container_name,
                dynamic_id: None,
            },
            slot_id,
            stack_id,
        };
        client.handle_item_stack_request(
            player,
            SItemStackRequest {
                requests: vec![ItemStackRequest {
                    request_id: VarInt(-1),
                    actions: vec![Action::Take {
                        count: 1,
                        source: slot(Name::CreatedOutput, 50, output.uid.get()),
                        destination: slot(Name::CombinedHotBarAndInventory, 2, 0),
                    }],
                    filter_strings: Vec::new(),
                    filter_cause: 0,
                }],
            },
        );
    } else {
        // Leave the paid result on the cursor while the second remains a preview.
        player.on_slot_click(
            SClickSlot {
                sync_id: VarInt(i32::from(window)),
                revision: VarInt(0),
                slot: 2,
                button: 0,
                mode: SlotActionType::Pickup,
                length_of_array: VarInt(0),
                array_of_changed_slots: Vec::new(),
                carried_item: OptionalItemStackHash(None),
            },
            server,
        );
    }
}

fn check_player(player: &Player, map: &ItemStack, sales: u32) {
    assert_eq!(player.inventory.count_item(&Item::EMERALD), 24 - 12 * sales);
    assert_eq!(player.inventory.count_item(&Item::COMPASS), 2 - sales);
    assert_eq!(player.inventory.count_item(map.item), sales);
    if sales > 0 {
        assert!(
            (0..PlayerInventory::MAIN_SIZE).any(|i| player.inventory.get_slot(i).are_equal(map))
        );
    }
    assert_eq!(player.get_experience_level(), 7);
    assert_eq!(
        player.get_stat(
            StatisticCategory::Custom,
            CustomStatistic::TradedWithVillager as i32
        ),
        sales as i32
    );
    assert!(
        ServerPlayerData::capture(player)
            .1
            .get_compound(INPUTS)
            .is_none()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn merchant_save_recovers_only_unused_inputs_before_and_after_a_purchase() -> Result {
    let dir = tempfile::tempdir()?;
    crate::content::install_for_test(&dir)?;
    let (server, world, players, client) = mixed_content_session(&dir, "all").await;
    let storage = &server.player_data_storage;
    for player in &players {
        let merchant = trader(&world, 5, 0, 2);
        let id = server.try_next_map_id().ok_or("map ID")?;
        let _registered = server.map_manager.create_world_map(id, &world, 10, 10, 2);
        let map = {
            let mut map = ItemStack::new(1, &Item::BURIED_TRIAL_CHAMBERS_MAP);
            map.set_data_component(MapIdImpl { id });
            let mut offers = merchant
                .offers
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            offers[0].cost_b = Some(ItemStack::new(1, &Item::COMPASS).into());
            offers[0].output = map.clone().into();
            map
        };
        player.set_experience_level(7, false);
        player
            .inventory
            .set_slot(0, ItemStack::new(24, &Item::EMERALD));
        player
            .inventory
            .set_slot(1, ItemStack::new(2, &Item::COMPASS));
        assert!(merchant.mob_interact(player, &mut ItemStack::EMPTY.clone()));
        let window = screen(player, |h| {
            h.set_selected_offer(0);
            assert!(h.inventory.get_stack(2).are_equal(&map));
            assert!(ServerPlayerData::capture_backup(player).is_err());
            h.sync_id()
        })?;
        let old = player
            .current_screen_handler
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        for sales in 0..=1 {
            if sales == 1 {
                purchase(player, &server, window, &map);
            }
            storage.save_all_players(&server).await?;
            let mut image = read(&server, player).await?;
            assert_eq!(
                image
                    .get_compound(INPUTS)
                    .ok_or("lost inputs")?
                    .child_tags
                    .len(),
                2
            );
            let fresh = restore(player, &mut image);
            check_player(&fresh, &map, sales);
            assert_eq!(merchant.xp.load(Relaxed), 10 * sales as i32);
            assert_eq!(player.inventory.count_item(&Item::EMERALD), 0);
            screen(player, |h| {
                assert_eq!(h.offers[0].uses, sales as i32);
                assert_eq!(
                    u32::from(h.inventory.get_stack(0).item_count),
                    24 - 12 * sales
                );
                assert_eq!(u32::from(h.inventory.get_stack(1).item_count), 2 - sales);
                assert!(h.inventory.get_stack(2).are_equal(&map));
            })?;
            storage.extract_data_and_save_player(&fresh).await?;
            let mut again = read(&server, player).await?;
            assert!(again.get_compound(INPUTS).is_none());
            check_player(&restore(player, &mut again), &map, sales);
        }
        // Retaining a handle to the old menu must not make a refund replayable.
        player.close_handled_screen();
        storage.save_all_players(&server).await?;
        let mut after_close = read(&server, player).await?;
        assert!(after_close.get_compound(INPUTS).is_none());
        check_player(&restore(player, &mut after_close), &map, 1);
        drop(old);
    }
    world.players.store(Arc::default());
    client.close().await;
    server.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn merchant_payment_cannot_be_captured_by_two_buyers() -> Result {
    let dir = tempfile::tempdir()?;
    crate::content::install_for_test(&dir)?;
    let (server, world, [buyer, second], client) = mixed_content_session(&dir, "all").await;
    let merchant = trader(&world, 5, 0, 1);
    buyer
        .inventory
        .set_slot(0, ItemStack::new(12, &Item::EMERALD));
    assert!(merchant.mob_interact(&buyer, &mut ItemStack::EMPTY.clone()));
    screen(&buyer, |menu| menu.set_selected_offer(0))?;
    // Simulate an outer factory call resuming after an inventory-open hook
    // has already opened the same villager for a different player.
    assert!(
        second
            .open_handled_screen(merchant.as_ref(), None)
            .is_none()
    );
    server.player_data_storage.save_all_players(&server).await?;
    let restored = restore(&buyer, &mut read(&server, &buyer).await?);
    assert_eq!(restored.inventory.count_item(&Item::EMERALD), 12);
    assert!(read(&server, &second).await?.get_compound(INPUTS).is_none());
    buyer.close_handled_screen();
    assert!(
        second
            .open_handled_screen(merchant.as_ref(), None)
            .is_some()
    );
    screen(&second, |menu| assert!(menu.inventory.is_empty()))?;
    second.close_handled_screen();
    world.players.store(Arc::default());
    client.close().await;
    server.shutdown().await;
    Ok(())
}

fn emeralds(count: u8) -> ItemStack {
    let mut stack = ItemStack::new(count, &Item::EMERALD);
    stack.set_custom_name("Reserved".to_owned());
    stack.set_repair_cost(7);
    stack
}

fn check_cursor_refund(player: &Player, image: &NbtCompound) -> Result {
    let mut without_cursor = image.clone();
    without_cursor.child_tags.remove("SculithCursor");
    let refunded = restore(player, &mut without_cursor);
    let saved = ServerPlayerData::capture(&refunded).1;
    let held = saved
        .get_compound("SculithCursor")
        .and_then(ItemStack::read_item_stack)
        .ok_or("empty cursor")?;
    assert!(held.are_equal(&emeralds(3)));
    let remaining = saved.get_compound(INPUTS).ok_or("missing compass")?;
    assert!(remaining.get_compound("first").is_none());
    assert_eq!(
        remaining
            .get_compound("second")
            .and_then(ItemStack::read_item_stack)
            .ok_or("lost compass")?
            .item,
        &Item::COMPASS
    );
    // Neither a forged result nor an oversized payment is eligible for recovery.
    let mut malformed = image.clone();
    let mut payment = NbtCompound::new();
    for (key, count) in [("first", 65), ("second", 0), ("result", 1)] {
        let mut item = NbtCompound::new();
        ItemStack::new(count, &Item::DIAMOND).write_item_stack(&mut item);
        payment.put_compound(key, item);
    }
    malformed.put_compound(INPUTS, payment);
    let result = restore(player, &mut malformed);
    assert!(
        ServerPlayerData::capture(&result)
            .1
            .get_compound(INPUTS)
            .is_none()
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn merchant_partial_refund_preserves_full_cursor_and_survives_a_second_disconnect() -> Result
{
    let dir = tempfile::tempdir()?;
    crate::content::install_for_test(&dir)?;
    let (server, world, [_, player], client) = mixed_content_session(&dir, "all").await;
    let storage = &server.player_data_storage;
    let merchant = trader(&world, 5, 0, 2);
    assert!(merchant.mob_interact(&player, &mut ItemStack::EMPTY.clone()));
    for i in 0..PlayerInventory::MAIN_SIZE {
        player
            .inventory
            .set_slot(i, ItemStack::new(64, &Item::STONE));
    }
    player.inventory.set_slot(0, emeralds(60));
    let held = ItemStack::new(2, &Item::DIAMOND);
    screen(&player, |h| {
        h.inventory.set_stack(0, emeralds(7));
        h.inventory.set_stack(1, ItemStack::new(1, &Item::COMPASS));
        *h.get_behaviour()
            .cursor_stack
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = held.clone();
    })?;
    storage.save_all_players(&server).await?;
    let mut image = read(&server, &player).await?;
    check_cursor_refund(&player, &image)?;
    let fresh = restore(&player, &mut image);
    assert!(fresh.inventory.get_slot(0).are_equal(&emeralds(64)));
    assert_eq!(fresh.inventory.count_item(&Item::COMPASS), 0);
    storage.extract_data_and_save_player(&fresh).await?;
    let mut again = read(&server, &fresh).await?;
    let next = Arc::new(restore(&fresh, &mut again));
    for i in 1..=3 {
        player.inventory.set_slot(i, ItemStack::EMPTY.clone());
    }
    player.close_handled_screen();
    next.initial_spawn_complete.store(true, Relaxed);
    next.set_client_loaded(true);
    next.get_entity().set_pos(POS);
    world.players.store(Arc::new(vec![next.clone()]));
    assert!(merchant.mob_interact(&next, &mut ItemStack::EMPTY.clone()));
    screen(&next, |h| {
        assert!(h.inventory.get_stack(0).are_equal(&emeralds(3)));
        assert_eq!(h.inventory.get_stack(1).item, &Item::COMPASS);
        assert!(
            h.get_behaviour()
                .cursor_stack
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .are_equal(&held)
        );
    })?;
    next.client.java().ok_or("Java client")?.close();
    next.prepare_world_departure();
    storage.extract_data_and_save_player(&next).await?;
    let mut disconnected = read(&server, &next).await?;
    let recovered = restore(&next, &mut disconnected);
    assert!(recovered.inventory.get_slot(0).are_equal(&emeralds(64)));
    assert_eq!(
        recovered.get_stat(StatisticCategory::Dropped, i32::from(Item::COMPASS.id)),
        0
    );
    for i in 1..=3 {
        recovered.inventory.set_slot(i, ItemStack::EMPTY.clone());
    }
    storage.extract_data_and_save_player(&recovered).await?;
    let mut available = read(&server, &recovered).await?;
    let refunded = restore(&recovered, &mut available);
    assert_eq!(refunded.inventory.count_item(&Item::EMERALD), 67);
    assert_eq!(refunded.inventory.count_item(&Item::COMPASS), 1);
    assert_eq!(refunded.inventory.count_item(&Item::DIAMOND), 2);
    assert!(
        ServerPlayerData::capture(&refunded)
            .1
            .get_compound(INPUTS)
            .is_none()
    );
    world.players.store(Arc::default());
    client.close().await;
    server.shutdown().await;
    Ok(())
}
