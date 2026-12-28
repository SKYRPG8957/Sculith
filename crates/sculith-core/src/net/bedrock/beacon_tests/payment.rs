mod java;
mod recovery;

use super::{
    Arc, BedrockClient, BedrockFrames, Block, BlockFlags, BoxFuture, EventHandler, EventPriority,
    Item, ItemStack, POS, Player, Relaxed, Result, Server, WindowType, World, build_base,
    mixed_content_session,
};
use crate::plugin::player::inventory_interact::InventoryClickEvent;
use sculith_inventory::{Inventory, screen_handler::SharedScreenHandler};
use sculith_protocol::{
    bedrock::{
        network_item::{ContainerName as Name, FullContainerName},
        server::item_stack_request::{
            ItemStackRequest, ItemStackRequestAction as Action, ItemStackRequestSlotInfo as Slot,
            SItemStackRequest,
        },
    },
    codec::var_int::VarInt,
};
use sculith_util::GameMode;
use std::sync::atomic::{AtomicU8, AtomicUsize};

fn replace_beacon(world: &Arc<World>) {
    world.set_block_state(&POS, Block::AIR.default_state.id, BlockFlags::FORCE_STATE);
    world.set_block_state(
        &POS,
        Block::BEACON.default_state.id,
        BlockFlags::FORCE_STATE,
    );
}

fn open(server: &Server, player: &Arc<Player>) -> Result<()> {
    let factory = server
        .block_registry
        .get_screen_handler_factory(&Block::BEACON, player, &POS, server, &player.world())
        .ok_or("missing beacon factory")?;
    player
        .open_handled_screen(factory.as_ref(), Some(POS))
        .ok_or("missing beacon window")?;
    Ok(())
}

fn menu(player: &Player) -> Result<SharedScreenHandler> {
    Ok(player
        .current_screen_handler
        .try_lock()
        .map_err(|_| "busy player")?
        .clone())
}

fn payment(player: &Player) -> Result<ItemStack> {
    let current = menu(player)?;
    let handler = current.try_lock().map_err(|_| "busy menu")?;
    assert_eq!(handler.window_type(), Some(WindowType::Beacon));
    Ok(handler.get_behaviour().slots[0].get_stack())
}

fn slot(container_name: Name, slot_id: u8, stack_id: i32) -> Slot {
    Slot {
        container_name: FullContainerName {
            container_name,
            dynamic_id: None,
        },
        slot_id,
        stack_id,
    }
}

fn place(id: i32) -> Action {
    Action::Place {
        count: 1,
        source: slot(Name::HotBar, 0, id),
        destination: slot(Name::BeaconPayment, 27, 0),
    }
}

fn select(id: i32) -> Vec<Action> {
    vec![
        Action::BeaconPayment {
            primary_effect_id: VarInt(1),
            secondary_effect_id: VarInt(1),
        },
        Action::Destroy {
            count: 1,
            source: slot(Name::BeaconPayment, 27, id),
        },
    ]
}

fn send(
    player: &Arc<Player>,
    client: &BedrockClient,
    batch: Vec<Vec<Action>>,
    statuses: &[u8],
) -> Result<BedrockFrames> {
    let _ = BedrockFrames::read(client)?;
    let requests = (0..)
        .zip(batch)
        .map(|(i, actions)| ItemStackRequest {
            request_id: VarInt(-3 - 2 * i),
            actions,
            filter_strings: Vec::new(),
            filter_cause: 0,
        })
        .collect();
    client.handle_item_stack_request(player, SItemStackRequest { requests });
    let frames = BedrockFrames::read(client)?;
    assert_eq!(frames.responses.len(), statuses.len());
    for ((i, response), &status) in (0..).zip(&frames.responses).zip(statuses) {
        assert_eq!(response.client_request_id.0, -3 - 2 * i);
        assert_eq!(response.result, status);
    }
    Ok(frames)
}

#[derive(Default)]
struct Gate {
    action: AtomicU8,
    calls: AtomicUsize,
}

impl EventHandler<InventoryClickEvent> for Gate {
    fn handle_blocking<'a>(
        &'a self,
        server: &'a Arc<Server>,
        event: &'a mut InventoryClickEvent,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            assert_eq!(event.window_type, Some(WindowType::Beacon));
            assert!(payment(&event.player).is_ok());
            self.calls.fetch_add(1, Relaxed);
            match self.action.swap(0, Relaxed) {
                1 => event.cancelled = true,
                2 => {
                    event.player.close_handled_screen();
                    assert!(open(server, &event.player).is_ok());
                }
                3 => replace_beacon(&event.player.world()),
                _ => {}
            }
        })
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rejected_beacon_transfers_leave_the_whole_request_unapplied() -> Result<()> {
    let root = tempfile::tempdir()?;
    crate::content::install_for_test(&root)?;
    let (server, world, [player, java], client) = mixed_content_session(&root, "all").await;
    build_base(&world);
    replace_beacon(&world);
    open(&server, &player)?;
    let gate = Arc::new(Gate::default());
    server.plugin_manager.register::<InventoryClickEvent, _>(
        gate.clone(),
        EventPriority::Normal,
        true,
    );
    let stack = ItemStack::new(2, &Item::EMERALD);
    let id = stack.uid.get();
    player.inventory.set_held_item(stack);
    let rejected = |actions, statuses: &[u8]| -> Result<()> {
        let frames = send(&player, &client, actions, statuses)?;
        assert!(frames.slots.contains(&(124, 27, 0)));
        let held = player.inventory.held_item();
        assert_eq!((held.uid.get(), held.item_count), (id, 2));
        assert!(payment(&player)?.is_empty());
        Ok(())
    };

    // The first move fits. The next move would exceed the one-item limit.
    rejected(vec![vec![place(id), place(id)]], &[1])?;
    let swap = Action::Swap {
        slot1: slot(Name::HotBar, 0, id),
        slot2: slot(Name::BeaconPayment, 27, 0),
    };
    rejected(vec![vec![swap]], &[1])?;
    let stale = ItemStack::new(2, &Item::EMERALD).uid.get();
    rejected(vec![vec![place(stale)]], &[1])?;
    player.gamemode.store(GameMode::Spectator);
    rejected(vec![vec![place(id)]], &[1])?;
    player.gamemode.store(GameMode::Survival);
    assert_eq!(gate.calls.load(Relaxed), 0);

    gate.action.store(1, Relaxed);
    rejected(vec![vec![place(id)]], &[1])?;
    // A click callback can reopen the same block. The rest of the batch must
    // stay bound to the original menu and cannot spend from the new one.
    gate.action.store(2, Relaxed);
    rejected(vec![vec![place(id)], vec![place(id)]], &[1, 1])?;
    gate.action.store(3, Relaxed);
    rejected(vec![vec![place(id)]], &[1])?;
    assert_eq!(gate.calls.load(Relaxed), 3);
    player.close_handled_screen();
    world.players.store(Arc::default());
    java.client.java().ok_or("missing Java client")?.close();
    client.close().await;
    world.level.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn beacon_payments_are_private_and_can_only_be_spent_once() -> Result<()> {
    let root = tempfile::tempdir()?;
    crate::content::install_for_test(&root)?;
    let (server, world, [player, java], client) = mixed_content_session(&root, "all").await;
    build_base(&world);
    replace_beacon(&world);
    open(&server, &player)?;
    open(&server, &java)?;
    java.inventory
        .set_held_item(ItemStack::new(1, &Item::GOLD_INGOT));
    let moved = menu(&java)?
        .try_lock()
        .map_err(|_| "busy Java menu")?
        .quick_move(java.as_ref(), 28);
    assert!(!moved.is_empty());
    let other = payment(&java)?.uid;
    send(&player, &client, vec![select(other.get())], &[1])?;
    assert_eq!(payment(&java)?.uid, other);

    player
        .inventory
        .set_held_item(ItemStack::new(2, &Item::EMERALD));
    let deposit = || -> Result<i32> {
        let id = player.inventory.held_item().uid.get();
        let frames = send(&player, &client, vec![vec![place(id)]], &[0])?;
        assert!(frames.slots.contains(&(124, 27, 1)));
        assert_eq!(player.inventory.count(&Item::EMERALD), 1);
        let paid = frames.payment(-3, 1)?;
        assert_eq!(payment(&player)?.uid.get(), paid);
        Ok(paid)
    };
    let paid = deposit()?;
    let hotbar = player.inventory.held_item().uid.get();
    let withdraw = Action::Take {
        count: 1,
        source: slot(Name::BeaconPayment, 27, paid),
        destination: slot(Name::HotBar, 0, hotbar),
    };
    let returned = send(&player, &client, vec![vec![withdraw]], &[0])?;
    assert_eq!(returned.payment(-3, 0)?, 0);
    assert_eq!(player.inventory.count(&Item::EMERALD), 2);

    // The second action refers to the cursor prediction in request -3.
    let take = Action::Take {
        count: 1,
        source: slot(Name::HotBar, 0, hotbar),
        destination: slot(Name::Cursor, 0, 0),
    };
    let insert = Action::Place {
        count: 1,
        source: slot(Name::Cursor, 0, -3),
        destination: slot(Name::BeaconPayment, 27, 0),
    };
    let moved = send(&player, &client, vec![vec![take, insert]], &[0])?;
    let first = moved.payment(-3, 1)?;
    assert_eq!(player.inventory.count(&Item::EMERALD), 1);
    player.gamemode.store(GameMode::Spectator);
    send(&player, &client, vec![select(first)], &[1])?;
    player.gamemode.store(GameMode::Survival);
    assert_eq!(payment(&player)?.uid.get(), first);
    player.close_handled_screen();
    assert_eq!(player.inventory.count(&Item::EMERALD), 2);

    open(&server, &player)?;
    let second = deposit()?;
    assert_ne!(first, second);
    send(&player, &client, vec![select(first)], &[1])?;
    assert_eq!(payment(&player)?.uid.get(), second);
    send(
        &player,
        &client,
        vec![select(second), select(second)],
        &[0, 1],
    )?;
    assert!(payment(&player)?.is_empty());
    assert_eq!(payment(&java)?.uid, other);
    player.close_handled_screen();
    java.close_handled_screen();
    assert_eq!(player.inventory.count(&Item::EMERALD), 1);
    assert_eq!(java.inventory.count(&Item::GOLD_INGOT), 1);
    world.players.store(Arc::default());
    java.client.java().ok_or("missing Java client")?.close();
    client.close().await;
    world.level.shutdown().await;
    Ok(())
}
