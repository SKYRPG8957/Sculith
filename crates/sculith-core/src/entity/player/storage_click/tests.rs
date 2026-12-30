use super::{InventoryInteractEvent, Player, Server, unchanged};
use crate::{
    block::entities::chest::ChestBlockEntity,
    net::bedrock::mixed_content_session,
    plugin::{BoxFuture, EventHandler, EventPriority},
};
use sculith_data::{Block, data_component_impl::MapIdImpl, item::Item, item_stack::ItemStack};
use sculith_inventory::{Inventory, generic_container_screen_handler::create_generic_9x3};
use sculith_protocol::{
    ConnectionState, RawPacket,
    java::server::play::{SClickSlot, SSetHeldItem},
    packet::MultiVersionJavaPacket,
};
use sculith_util::{
    math::position::BlockPos, text::TextComponent, version::JavaMinecraftVersion as Java,
};
use sculith_world::world::BlockFlags;
use std::sync::{
    Arc, Mutex, PoisonError,
    atomic::{AtomicUsize, Ordering::Relaxed},
};

type TestResult = Result<(), Box<dyn std::error::Error>>;
const POS: BlockPos = BlockPos::new(11, 100, 10);
const VERSION: Java = Java::V_26_4_1;

#[derive(Default)]
struct Authorizations(AtomicUsize);

impl EventHandler<InventoryInteractEvent> for Authorizations {
    fn handle_blocking<'a>(
        &'a self,
        _: &'a Arc<Server>,
        _: &'a mut InventoryInteractEvent,
    ) -> BoxFuture<'a, ()> {
        self.0.fetch_add(1, Relaxed);
        Box::pin(async {})
    }
}

fn open(player: &Player, chest: Arc<ChestBlockEntity>) {
    let menu = create_generic_9x3(1, &player.inventory, chest, player);
    player.open_handled_screen_direct(Arc::new(Mutex::new(menu)), &TextComponent::text("Chest"));
    player.open_container_pos.store(Some(POS));
}

fn click(player: &Player, action: u8) -> TestResult {
    let screen = player
        .current_screen_handler
        .try_lock()
        .map_err(|_| "busy player")?
        .clone();
    let handler = screen.try_lock().map_err(|_| "busy menu")?;
    let revision = u8::try_from(handler.get_behaviour().revision.load(Relaxed))?;
    assert!(revision < 128);
    // Vanilla click on chest slot 0 with no predicted changes.
    player.inbound_packets.push(RawPacket {
        id: SClickSlot::to_id(VERSION),
        payload: vec![1, revision, 0, 0, 0, action, 0, 0].into(),
    });
    Ok(())
}

#[derive(Clone, Copy)]
enum Case {
    Swap,
    Pickup,
    Replaced,
    NewHand,
    NewSlot,
    Cursor,
    Reopened,
    PluginChange,
    Expired,
}

fn disturb(
    case: Case,
    player: &Player,
    server: &Server,
    chest: &Arc<ChestBlockEntity>,
    replacement: &Arc<ChestBlockEntity>,
    map: &ItemStack,
) -> TestResult {
    match case {
        Case::NewHand => {
            let changed = map.copy_with_count(1);
            assert!(changed.are_equal(map));
            assert_ne!(changed.uid, map.uid);
            player.inventory.set_slot(0, changed);
        }
        Case::NewSlot => chest.set_stack(0, ItemStack::new(1, &Item::EMERALD)),
        Case::Cursor => {
            *player
                .inventory_cursor
                .lock()
                .unwrap_or_else(PoisonError::into_inner) = ItemStack::new(1, &Item::EMERALD);
        }
        Case::Replaced => player.world().add_block_entity(replacement.clone()),
        Case::Reopened => open(player, chest.clone()),
        Case::PluginChange => server.plugin_manager.register::<InventoryInteractEvent, _>(
            Arc::new(Authorizations::default()),
            EventPriority::Normal,
            true,
        ),
        Case::Expired => {
            let mut head = player
                .java_storage
                .head
                .try_lock()
                .map_err(|_| "busy click")?;
            head.as_mut().ok_or("missing pending click")?.until = std::time::Instant::now();
        }
        Case::Swap | Case::Pickup => {}
    }
    Ok(())
}

fn stacks(player: &Player, chest: &ChestBlockEntity) -> [ItemStack; 3] {
    let cursor = player
        .inventory_cursor
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    [chest.get_stack(0), player.inventory.get_slot(0), cursor]
}

async fn check(case: Case) -> TestResult {
    let directory = tempfile::tempdir()?;
    crate::content::install_for_test(&directory)?;
    let (server, world, [_, player], bedrock) = mixed_content_session(&directory, "all").await;
    let client = player.client.java().ok_or("missing Java client")?;
    client.connection_state.store(ConnectionState::Play);
    client.version.store(VERSION);
    client.set_player(player.clone());
    player
        .screen_handler_sync_handler
        .store_player(player.clone());
    player.inventory.set_selected_slot(0);
    assert!(player.has_client_loaded());
    assert!(player.can_interact_with_block_at(&POS, 4.0));
    let mut map = ItemStack::new(1, &Item::BURIED_TREASURE_MAP);
    map.set_data_component(MapIdImpl { id: 0 });
    world.set_block_state(&POS, Block::CHEST.default_state.id, BlockFlags::NOTIFY_ALL);
    let chest = Arc::new(ChestBlockEntity::new(POS));
    let pickup = matches!(case, Case::Pickup);
    if pickup {
        chest.set_stack(0, map.clone());
    } else {
        player.inventory.set_slot(0, map.clone());
    }
    world.add_block_entity(chest.clone());
    open(&player, chest.clone());

    let calls = Arc::new(Authorizations::default());
    if !pickup {
        server.plugin_manager.register::<InventoryInteractEvent, _>(
            calls.clone(),
            EventPriority::Normal,
            true,
        );
    }
    let busy = server
        .player_data_storage
        .checkpoint
        .try_read()
        .ok_or("busy fence")?;
    click(&player, if pickup { 0 } else { 2 })?;
    if !pickup {
        player.inbound_packets.push(RawPacket {
            id: SSetHeldItem::to_id(VERSION),
            payload: vec![0, 3].into(),
        });
    }
    let sent = client.queued_packets_for_test();
    for _ in 0..3 {
        player.process_inbound_packets();
        assert_eq!(client.queued_packets_for_test(), sent);
        assert!(player.java_storage.waiting());
        assert_eq!(player.inventory.get_selected_slot(), 0);
        assert_eq!(chest.get_stack(0).item_count, u8::from(pickup));
    }
    assert_eq!(calls.0.load(Relaxed), usize::from(!pickup));

    let replacement = Arc::new(ChestBlockEntity::new(POS));
    disturb(case, &player, &server, &chest, &replacement, &map)?;
    let before = stacks(&player, &chest);
    drop(busy);
    player.process_inbound_packets();
    assert!(!player.java_storage.waiting());
    assert_eq!(calls.0.load(Relaxed), usize::from(!pickup));
    assert_eq!(
        player.inventory.get_selected_slot(),
        if pickup { 0 } else { 3 }
    );
    assert!(replacement.get_stack(0).is_empty());
    let after = stacks(&player, &chest);
    match case {
        Case::Swap => {
            assert!(after[0].are_equal(&map));
            assert!(after[1].is_empty() && after[2].is_empty());
        }
        Case::Pickup => {
            assert!(after[0].is_empty() && after[1].is_empty());
            assert!(after[2].are_equal(&map));
        }
        _ => {
            assert!(before.iter().zip(&after).all(|(a, b)| unchanged(a, b)));
        }
    }
    client.clear_player();
    player.screen_handler_sync_handler.clear_player();
    world.players.store(Arc::default());
    client.close();
    bedrock.close().await;
    world.level.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn busy_swap_runs_once_before_the_next_hotbar_packet() -> TestResult {
    check(Case::Swap).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn busy_pickup_resumes_even_without_another_packet() -> TestResult {
    check(Case::Pickup).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deferred_swap_never_targets_a_replacement_or_expired_input() -> TestResult {
    for case in [
        Case::Replaced,
        Case::NewHand,
        Case::NewSlot,
        Case::Cursor,
        Case::Reopened,
        Case::PluginChange,
        Case::Expired,
    ] {
        check(case).await?;
    }
    Ok(())
}
