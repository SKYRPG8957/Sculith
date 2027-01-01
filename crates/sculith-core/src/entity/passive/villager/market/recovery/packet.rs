//! Exercise the real native packet listener and the public trade selection APIs.
use super::super::VillagerEntity;
use super::{
    Action, Arc, INPUTS, Item, ItemStack, ItemStackRequest, Mob, Player, Relaxed, Result,
    SItemStackRequest, Server, ServerPlayerData, VarInt, mixed_content_session, restore, screen,
    trader,
};
use crate::plugin::{
    BoxFuture, EventHandler,
    api::events::{EventPriority, server::packet::PacketSentEvent},
};
use sculith_data::{
    bedrock_packet,
    packet::{CURRENT_MC_VERSION, clientbound::play},
};
use sculith_protocol::{
    ConnectionState, codec::var_uint::VarUInt, java::server::play::SSelectTrade,
};
use std::sync::{Weak, atomic::AtomicU8};

fn select(buyer: &Arc<Player>) {
    if let Some(client) = buyer.client.java() {
        client.handle_select_trade(
            buyer,
            &SSelectTrade {
                selected_slot: VarInt(0),
            },
        );
    } else if let Some(client) = buyer.client.bedrock() {
        client.handle_item_stack_request(
            buyer,
            SItemStackRequest {
                requests: vec![ItemStackRequest {
                    request_id: VarInt(-1),
                    actions: vec![Action::CraftRecipe {
                        recipe_id: VarUInt(1),
                        repetitions: 1,
                    }],
                    filter_strings: Vec::new(),
                    filter_cause: 0,
                }],
            },
        );
    }
}

struct Redirect {
    other: Weak<VillagerEntity>,
    attempted: AtomicU8,
    accepted: AtomicU8,
}

impl EventHandler<PacketSentEvent> for Redirect {
    fn handle_blocking<'a>(
        &'a self,
        _: &'a Arc<Server>,
        event: &'a mut PacketSentEvent,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            let (open, close, shift) = if event.player.client.java().is_some() {
                (
                    play::OPEN_SCREEN.to_id(CURRENT_MC_VERSION),
                    play::CONTAINER_CLOSE.to_id(CURRENT_MC_VERSION),
                    0,
                )
            } else {
                (
                    bedrock_packet::CONTAINER_OPEN,
                    bedrock_packet::CONTAINER_CLOSE,
                    2,
                )
            };
            let bit = if event.packet_id == open {
                1 << shift
            } else if event.packet_id == close {
                2 << shift
            } else {
                return;
            };
            // Once for each packet and client. The screen may still be changing on
            // another thread, or the change is over and this one replaces it.
            if self.attempted.fetch_or(bit, Relaxed) & bit == 0
                && let Some(other) = self.other.upgrade()
                && event
                    .player
                    .open_handled_screen(other.as_ref(), None)
                    .is_some()
            {
                select(&event.player);
                self.accepted.fetch_or(bit, Relaxed);
            }
        })
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn merchant_packet_hooks_never_lose_or_copy_a_payment() -> Result {
    let dir = tempfile::tempdir()?;
    crate::content::install_for_test(&dir)?;
    let (server, world, [bedrock, java], client) = mixed_content_session(&dir, "all").await;
    let java_client = java.client.java().ok_or("missing Java player")?;
    java_client.version.store(CURRENT_MC_VERSION);
    java_client.connection_state.store(ConnectionState::Play);
    java_client.set_player(java.clone());
    client.set_player(bedrock.clone());

    let merchant = trader(&world, 5, 0, 1);
    let other = trader(&world, 5, 0, 1);
    let hook = Arc::new(Redirect {
        other: Arc::downgrade(&other),
        attempted: AtomicU8::new(0),
        accepted: AtomicU8::new(0),
    });
    server
        .plugin_manager
        .register::<PacketSentEvent, _>(hook.clone(), EventPriority::Normal, true);
    let trades_with = |accepted: bool| {
        assert_eq!(merchant.is_trading.load(Relaxed), !accepted);
        assert_eq!(other.is_trading.load(Relaxed), accepted);
    };
    for (buyer, open) in [(&java, 1), (&bedrock, 4)] {
        buyer
            .inventory
            .set_slot(0, ItemStack::new(12, &Item::EMERALD));
        assert!(merchant.mob_interact(buyer, &mut ItemStack::EMPTY.clone()));
        world.packets_seen().await;
        trades_with(hook.accepted.load(Relaxed) & open != 0);
        let mut image = ServerPlayerData::capture_backup(buyer)?.1;
        assert_eq!(
            restore(buyer, &mut image)
                .inventory
                .count_item(&Item::EMERALD),
            12
        );
        select(buyer);
        assert_eq!(buyer.inventory.count_item(&Item::EMERALD), 0);
        assert_eq!(screen(buyer, |h| h.inventory.get_stack(0).item_count)?, 12);
        buyer.close_handled_screen();
        world.packets_seen().await;
        // The hook had its turn for this packet too, so now the screen stays closed.
        buyer.close_handled_screen();
        world.packets_seen().await;
        assert!(!merchant.is_trading.load(Relaxed));
        assert!(!other.is_trading.load(Relaxed));
        assert_eq!(buyer.inventory.count_item(&Item::EMERALD), 12);
        assert!(
            ServerPlayerData::capture_backup(buyer)?
                .1
                .get_compound(INPUTS)
                .is_none()
        );
        // A normal subsequent open is still permitted.
        assert!(buyer.open_handled_screen(other.as_ref(), None).is_some());
        buyer.close_handled_screen();
    }
    world.packets_seen().await;
    assert_eq!(hook.attempted.load(Relaxed), 0b1111);
    java_client.clear_player();
    client.clear_player();
    world.players.store(Arc::default());
    client.close().await;
    server.shutdown().await;
    Ok(())
}
