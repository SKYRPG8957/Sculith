use super::{
    Action, BedrockClient, CraftItemEvent, EventPriority, Gate, Item, ItemStack, Name, Player,
    Result, craft, map_id, mixed_content_session, open_table, place, send, slot, split_raw_packet,
    table,
};
use crate::item::{ItemBehaviour, items::map::MapItem};
use sculith_data::data_component_impl::MapIdImpl;
use sculith_nbt::compound::NbtCompound;
use sculith_protocol::{
    bedrock::network_item::NetworkItemStackDescriptor,
    codec::{var_int::VarInt, var_long::VarLong, var_uint::VarUInt},
    serial::PacketRead,
};
use sculith_util::Hand;
use std::sync::{Arc, atomic::Ordering::Relaxed};

const PAPER_AND_COMPASS: u32 = 1382;
const PAPER: u32 = 1383;

fn paper(player: &Arc<Player>, client: &BedrockClient) -> Result<()> {
    let stack = ItemStack::new(1, &Item::PAPER);
    let source = slot(Name::Inventory, 0, stack.uid.get());
    player.inventory.set_slot(0, stack);
    send(
        player,
        client,
        vec![Action::Place {
            count: 1,
            source,
            destination: slot(Name::CartographyInput, 12, 0),
        }],
        0,
    )?;
    Ok(())
}

fn restore(stack: &ItemStack) -> Result<ItemStack> {
    let mut tag = NbtCompound::new();
    stack.write_item_stack(&mut tag);
    ItemStack::read_item_stack(&tag).ok_or_else(|| "invalid saved map".into())
}

// Read the actor-reference count, not the pixel data or a local flag. A
// clear must send an explicit empty list even when no terrain changed.
fn player_markers(client: &BedrockClient, id: i32) -> Result<Vec<u32>> {
    let mut queue = client.outgoing_packet_queue_recv.try_lock()?;
    let receiver = queue.as_mut().ok_or("missing outbound queue")?;
    let mut markers = Vec::new();
    while let Ok(packet) = receiver.try_recv() {
        let (kind, body) = split_raw_packet(&packet.data).ok_or("bad frame")?;
        if kind != 67 {
            continue;
        }
        let mut body = body.as_ref();
        assert_eq!(VarLong::read(&mut body)?.0, i64::from(id) + 1);
        let _ = u8::read(&mut body)?;
        let _ = bool::read(&mut body)?;
        for _ in 0..3 {
            let _ = VarInt::read(&mut body)?;
        }
        assert!(!bool::read(&mut body)?);
        assert!(bool::read(&mut body)?);
        let _ = u8::read(&mut body)?;
        assert!(bool::read(&mut body)?);
        markers.push(VarUInt::read(&mut body)?.0);
    }
    Ok(markers)
}

fn check_empty(stack: &ItemStack, protocol: u32, aux: u32) -> Result<()> {
    assert_eq!((stack.item.id, stack.item_count), (Item::MAP.id, 1));
    assert!(stack.get_data_component::<MapIdImpl>().is_none());
    for map in [stack, &restore(stack)?] {
        let descriptor = NetworkItemStackDescriptor::for_protocol(map, protocol == 2225);
        assert_eq!(descriptor.aux_value.0, aux);
    }
    Ok(())
}

async fn check(protocol: u32) -> Result<()> {
    let root = tempfile::tempdir()?;
    crate::content::install_for_test(&root)?;
    let (server, world, [player, java], client) = mixed_content_session(&root, "all").await;
    client.protocol_version.store(protocol, Relaxed);
    let total = server.map_manager.maps.len();
    open_table(&player, &server)?;
    let gate = Arc::new(Gate::default());
    server
        .plugin_manager
        .register::<CraftItemEvent, _>(gate.clone(), EventPriority::Normal, true);
    paper(&player, &client)?;
    let inputs = table(&player)?;
    let order = |recipe| {
        let mut order = craft(&inputs, recipe);
        order.remove(2);
        order
    };
    send(&player, &client, order(PAPER_AND_COMPASS), 1)?;
    gate.action.store(1, Relaxed);
    send(&player, &client, order(PAPER), 1)?;
    assert!(player.inventory.get_slot(2).is_empty());
    assert_eq!(table(&player)?.map(|s| s.item_count), [1, 0, 1]);
    gate.action.store(0, Relaxed);
    let response = send(&player, &client, order(PAPER), 0)?;
    assert!(
        !response.responses[0]
            .containers
            .iter()
            .any(|c| c.full_container_name.container_name == Name::CartographyAdditional)
    );
    let plain = player.inventory.get_slot(2);
    check_empty(&plain, protocol, 0)?;
    player.inventory.set_slot(2, ItemStack::EMPTY.clone());
    place(
        &player,
        &client,
        [
            ItemStack::new(1, &Item::PAPER),
            ItemStack::new(1, &Item::COMPASS),
        ],
    )?;
    let inputs = table(&player)?;
    send(&player, &client, craft(&inputs, PAPER), 1)?;
    send(&player, &client, craft(&inputs, PAPER_AND_COMPASS), 0)?;
    let tracked = player.inventory.get_slot(2);
    check_empty(&tracked, protocol, 2)?;
    assert!(!plain.are_items_and_components_equal(&tracked));
    assert_eq!(server.map_manager.maps.len(), total);
    player.close_handled_screen();
    player.inventory.set_slot(2, ItemStack::EMPTY.clone());
    for (stack, expected) in [(&plain, 0), (&tracked, 1)] {
        player
            .inventory
            .set_stack_in_hand(Hand::Right, restore(stack)?);
        MapItem.normal_use(&Item::MAP, &player);
        let filled = player.inventory.get_stack_in_hand(Hand::Right);
        let id = map_id(&filled)?;
        player.tick_maps(&server);
        assert_eq!(player_markers(&client, id)?, [expected]);
        player.request_bedrock_map(&server, &client, id);
        assert_eq!(player_markers(&client, id)?, [expected]);
    }
    assert_eq!(server.map_manager.maps.len(), total + 2);
    world.players.store(Arc::default());
    java.client.java().ok_or("missing Java")?.close();
    client.close().await;
    world.level.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cartography_paper_maps_and_compass_survive_use_and_save_in_both_palettes() -> Result<()> {
    for protocol in [2225, 2259] {
        check(protocol).await?;
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cartography_same_id_clears_actor_on_both_hands_and_request() -> Result<()> {
    let root = tempfile::tempdir()?;
    crate::content::install_for_test(&root)?;
    let (server, world, [player, java], client) = mixed_content_session(&root, "all").await;
    client.protocol_version.store(2259, Relaxed);
    let tracked = super::new_map(&player, &server, 1)?;
    let id = map_id(&tracked)?;
    let mut plain = tracked.copy_with_count(1);
    plain.set_custom_data("sculith:map", "tracking", sculith_nbt::tag::NbtTag::Byte(0));
    player.tick_counter.store(1, Relaxed);
    for (main, off, expected) in [
        (&tracked, ItemStack::EMPTY, 1),
        (&tracked, &plain, 0),
        (&tracked, ItemStack::EMPTY, 1),
        (&plain, &tracked, 0),
        (&tracked, ItemStack::EMPTY, 1),
        (&plain, ItemStack::EMPTY, 0),
    ] {
        player
            .inventory
            .set_stack_in_hand(Hand::Right, main.clone());
        player.inventory.set_stack_in_hand(Hand::Left, off.clone());
        player.tick_maps(&server);
        assert_eq!(player_markers(&client, id)?, [expected]);
    }
    player.inventory.set_stack_in_hand(Hand::Left, tracked);
    player.request_bedrock_map(&server, &client, id);
    assert_eq!(player_markers(&client, id)?, [0]);
    world.players.store(Arc::default());
    java.client.java().ok_or("missing Java")?.close();
    client.close().await;
    world.level.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cartography_java_processing_preserves_bedrock_non_locator_state() -> Result<()> {
    let root = tempfile::tempdir()?;
    crate::content::install_for_test(&root)?;
    let (server, world, [native, java], client) = mixed_content_session(&root, "all").await;
    client.protocol_version.store(2259, Relaxed);
    let mut card = super::new_map(&native, &server, 1)?;
    card.set_custom_data("sculith:map", "tracking", sculith_nbt::tag::NbtTag::Byte(0));
    let window = open_table(&java, &server)?;
    for material in [&Item::PAPER, &Item::GLASS_PANE, &Item::MAP] {
        let old = map_id(&card)?;
        super::load_java(&java, &server, window, card, material);
        super::click(
            &java,
            &server,
            window,
            2,
            super::SlotActionType::QuickMove,
            0,
        );
        card = restore(&java.inventory.get_slot(8))?;
        java.inventory.set_slot(8, ItemStack::EMPTY.clone());
        let current = map_id(&card)?;
        assert_eq!(current == old, material.id == Item::MAP.id);
        assert_eq!(
            card.get_custom_data("sculith:map", "tracking"),
            Some(sculith_nbt::tag::NbtTag::Byte(0))
        );
        native
            .inventory
            .set_stack_in_hand(Hand::Right, card.clone());
        native.tick_counter.fetch_add(10, Relaxed);
        native.request_bedrock_map(&server, &client, current);
        assert_eq!(player_markers(&client, current)?, [0]);
        native
            .inventory
            .set_stack_in_hand(Hand::Right, ItemStack::EMPTY.clone());
    }
    java.close_handled_screen();
    world.players.store(Arc::default());
    java.client.java().ok_or("missing Java")?.close();
    client.close().await;
    world.level.shutdown().await;
    Ok(())
}

// BDS 1.26.63.1 advertises 2869 for this UUID, this table advertises 3291.
const ADD_COMPASS: u32 = 3291;

async fn check_upgrade(protocol: u32) -> Result<()> {
    use sculith_nbt::tag::NbtTag;
    let root = tempfile::tempdir()?;
    crate::content::install_for_test(&root)?;
    let (server, world, [player, java], client) = mixed_content_session(&root, "all").await;
    client.protocol_version.store(protocol, Relaxed);
    let mut plain = super::new_map(&player, &server, 1)?;
    plain.set_map_tracking(false);
    plain.set_custom_data("test:plugin", "mark", NbtTag::Int(73));
    let id = map_id(&plain)?;
    let count = server.map_manager.maps.len();
    open_table(&player, &server)?;
    let gate = Arc::new(Gate::default());
    server
        .plugin_manager
        .register::<CraftItemEvent, _>(gate.clone(), EventPriority::Normal, true);
    place(
        &player,
        &client,
        [plain.copy_with_count(2), ItemStack::new(2, &Item::COMPASS)],
    )?;
    let before = table(&player)?;
    assert_eq!(map_id(&before[2])?, id);
    assert!(before[2].map_tracks_players());
    for invalid in [PAPER_AND_COMPASS, super::LOCK, 2869] {
        send(&player, &client, craft(&before, invalid), 1)?;
    }
    assert_eq!(gate.calls.load(Relaxed), 0);
    gate.action.store(1, Relaxed);
    send(&player, &client, craft(&before, ADD_COMPASS), 1)?;
    assert_eq!(gate.calls.load(Relaxed), 1);
    assert!(player.inventory.get_slot(2).is_empty());
    assert!(
        table(&player)?
            .iter()
            .zip(&before)
            .all(|(live, initial)| live.uid == initial.uid && live.are_equal(initial))
    );

    gate.action.store(0, Relaxed);
    let accepted = send(&player, &client, craft(&before, ADD_COMPASS), 0)?;
    let output = player.inventory.get_slot(2);
    let [remaining, compass, preview] = table(&player)?;
    assert_eq!(
        (remaining.item_count, compass.item_count, output.item_count),
        (1, 1, 1)
    );
    assert!(remaining.are_equal(&plain));
    assert!(preview.are_equal(&output));
    assert_ne!(remaining.uid, output.uid);
    assert_eq!(accepted.map_uuid, Some(i64::from(id) + 1));
    let tracked = restore(&output)?;
    assert_eq!(map_id(&tracked)?, id);
    assert!(tracked.map_tracks_players());
    assert_eq!(
        tracked.get_custom_data("test:plugin", "mark"),
        Some(NbtTag::Int(73))
    );
    send(&player, &client, craft(&before, ADD_COMPASS), 1)?;
    assert!(player.inventory.get_slot(2).are_equal(&output));
    assert!(table(&player)?[0].are_equal(&plain));
    player.close_handled_screen();
    player.inventory.set_slot(2, ItemStack::EMPTY.clone());
    open_table(&player, &server)?;
    place(
        &player,
        &client,
        [tracked.clone(), ItemStack::new(1, &Item::COMPASS)],
    )?;
    let inputs = table(&player)?;
    assert!(inputs[2].is_empty());
    let mut forged = inputs;
    forged[2] = tracked.copy_with_count(1);
    send(&player, &client, craft(&forged, ADD_COMPASS), 1)?;
    assert!(player.inventory.get_slot(2).is_empty());
    assert_eq!(table(&player)?.map(|s| s.item_count), [1, 1, 0]);
    assert_eq!(server.map_manager.maps.len(), count);
    player.close_handled_screen();

    player.tick_counter.store(1, Relaxed);
    player.inventory.set_stack_in_hand(Hand::Right, tracked);
    for (off, expected) in [
        (ItemStack::EMPTY, 1),
        (&remaining, 0),
        (ItemStack::EMPTY, 1),
    ] {
        player.inventory.set_stack_in_hand(Hand::Left, off.clone());
        player.tick_maps(&server);
        assert_eq!(player_markers(&client, id)?, [expected]);
    }
    world.players.store(Arc::default());
    java.client.java().ok_or("missing Java")?.close();
    client.close().await;
    world.level.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cartography_upgrades_only_one_plain_card_with_the_same_map_id() -> Result<()> {
    for protocol in [2225, 2259] {
        check_upgrade(protocol).await?;
    }
    Ok(())
}
