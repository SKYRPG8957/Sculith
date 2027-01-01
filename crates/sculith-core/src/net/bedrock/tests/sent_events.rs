//! Batches and shared broadcasts skip the packet callbacks. They must not
//! overtake a packet that a plugin still looks at.

use std::{error::Error, time::Duration};

use rustc_hash::FxHashSet;
use sculith_protocol::{
    bedrock::client::{
        CSetActorMotion, network_chunk_publisher_update::CNetworkChunkPublisherUpdate,
        remove_actor::CRemoveActor, set_time::CSetTime,
    },
    codec::{var_long::VarLong, var_ulong::VarULong},
};
use sculith_util::math::{position::BlockPos, vector3::Vector3};
use tokio::sync::Semaphore;

use super::*;
use crate::{
    entity::EntityBase,
    plugin::{BoxFuture, EventHandler, EventPriority},
    world::chunker,
};

/// Keeps every packet until the test lets it go.
struct Hold(Semaphore);

impl EventHandler<PacketSentEvent> for Hold {
    fn handle_blocking<'a>(
        &'a self,
        _server: &'a Arc<Server>,
        _event: &'a mut PacketSentEvent,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            if let Ok(permit) = self.0.acquire().await {
                permit.forget();
            }
        })
    }
}

fn sent_so_far(queue: &mut PacketReceiver<OutgoingPacket>) -> Vec<Bytes> {
    std::iter::from_fn(|| queue.try_recv().ok())
        .map(|packet| packet.data)
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn batches_do_not_overtake_a_packet_that_a_plugin_looks_at() -> Result<(), Box<dyn Error>> {
    let folder = tempfile::tempdir()?;
    let (server, world, player, client) = play_input_session(&folder).await;
    client.set_player(player);
    let mut queue = client
        .outgoing_packet_queue_recv
        .lock()
        .await
        .take()
        .ok_or("missing queue")?;
    let motion = |entity| {
        client.serialize_packet(&CSetActorMotion {
            target_runtime_id: VarULong(entity),
            motion: Vector3::new(-0.25, 0.4, 0.25),
            tick: VarULong(0),
        })
    };
    let removal = |entity| client.serialize_packet(&CRemoveActor::new(VarLong(entity)));
    let held = client.serialize_packet(&CSetTime::new(1234))?;
    let moved = [motion(31)?, motion(300)?];
    let removed = [(5, removal(5)?), (6, removal(6)?)];
    let last = motion(90_000)?;
    drop(sent_so_far(&mut queue));
    let pending_bytes = client.pending_bytes.load(Ordering::Relaxed);

    let hold = Arc::new(Hold(Semaphore::new(0)));
    let manager = &server.plugin_manager;
    manager.register(hold.clone(), EventPriority::Normal, true);
    assert!(client.try_enqueue_packet_data(held.clone()));
    // Without a listener the next packets take the paths without callbacks. That happens
    // when the plugin is unloaded while it still looks at the packet before.
    manager.handlers.store(Arc::default());
    let hint = PacketObserverHint::capture(&world.server);
    assert!(client.can_share_broadcast(hint.as_ref()));
    client.enqueue_watcher_velocities(moved.iter().cloned(), hint.as_ref(), &mut Vec::new());
    BedrockClient::actor_removals(&removed, hint.as_ref())(&client);
    assert!(client.try_enqueue_packet_data(last.clone()));
    assert!(sent_so_far(&mut queue).is_empty());

    hold.0.add_permits(1);
    client.packets_seen().await;
    let [(_, first), (_, second)] = removed;
    let [near, far] = moved;
    let expected = [held, near, far, first, second, last];
    assert_eq!(sent_so_far(&mut queue), expected);
    assert_eq!(manager.sent_packets.waiting.load(Ordering::Relaxed), 0);
    assert_eq!(
        client.pending_bytes.load(Ordering::Relaxed) - pending_bytes,
        expected.iter().map(Bytes::len).sum::<usize>()
    );
    client.clear_player();
    client.close().await;
    world.level.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_send_with_a_result_waits_for_its_turn_and_a_kick_does_not() -> Result<(), Box<dyn Error>>
{
    let folder = tempfile::tempdir()?;
    let (server, world, player, client) = play_input_session(&folder).await;
    client.set_player(player);
    let mut queue = client
        .outgoing_packet_queue_recv
        .lock()
        .await
        .take()
        .ok_or("missing queue")?;
    let time = |time| client.serialize_packet(&CSetTime::new(time));
    let (first, second, third) = (time(1)?, time(2)?, time(3)?);
    drop(sent_so_far(&mut queue));
    let hold = Arc::new(Hold(Semaphore::new(0)));
    let manager = &server.plugin_manager;
    manager.register(hold.clone(), EventPriority::Normal, true);

    assert!(client.try_enqueue_packet_data(first.clone()));
    let opener = tokio::spawn({
        let hold = hold.clone();
        async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            hold.0.add_permits(2);
        }
    });
    let translated = client.translate_outgoing(second.clone(), true);
    assert!(client.queue_play_translation(translated));
    assert_eq!(sent_so_far(&mut queue), [first, second]);
    opener.await?;

    // Nobody lets go of this one, but the player has to hear about the kick.
    assert!(client.try_enqueue_packet_data(third));
    assert_eq!(manager.sent_packets.waiting.load(Ordering::Relaxed), 1);
    client.try_kick(DisconnectReason::Kicked, "Bye".into());
    client.packets_seen().await;
    assert_eq!(manager.sent_packets.waiting.load(Ordering::Relaxed), 0);
    let kick = CDisconnect::new(DisconnectReason::Kicked as i32, "Bye".into());
    assert_eq!(sent_so_far(&mut queue), [client.serialize_packet(&kick)?]);
    client.clear_player();
    client.close().await;
    world.level.shutdown().await;
    Ok(())
}

/// Somebody who walks into new chunks must not hold up the game.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_tick_does_not_wait_until_plugins_have_seen_a_view() -> Result<(), Box<dyn Error>> {
    let folder = tempfile::tempdir()?;
    let (server, world, player, client) = play_input_session(&folder).await;
    client.set_player(player.clone());
    let mut queue = client
        .outgoing_packet_queue_recv
        .lock()
        .await
        .take()
        .ok_or("missing queue")?;
    drop(sent_so_far(&mut queue));
    let hold = Arc::new(Hold(Semaphore::new(0)));
    let manager = &server.plugin_manager;
    manager.register(hold.clone(), EventPriority::Normal, true);

    // A tick that waits should fail this test and not block it forever.
    let opener = tokio::spawn({
        let hold = hold.clone();
        async move {
            tokio::time::sleep(Duration::from_secs(5)).await;
            hold.0.add_permits(8);
        }
    });

    let held = client.serialize_packet(&CSetTime::new(1234))?;
    assert!(client.try_enqueue_packet_data(held.clone()));
    for x in [1024.5, 2048.5] {
        player.get_entity().set_pos(Vector3::new(x, 100.0, 8.5));
        chunker::update_position(&player);
        assert!(!client.chunk_view_published());
    }
    opener.abort();
    hold.0.add_permits(8);
    client.packets_seen().await;

    // The client only needs the view that the player has reached.
    assert!(client.chunk_view_published());
    let view = player.watched_section.load();
    let radius = u32::from(view.view_distance.get()) * 16;
    let publisher = CNetworkChunkPublisherUpdate::new(BlockPos::new(2056, 100, 8), radius);
    assert_eq!(
        sent_so_far(&mut queue),
        [held, client.serialize_packet(&publisher)?]
    );
    let requested = player
        .chunk_sender
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .pending_chunks
        .clone();
    let columns: FxHashSet<_> = view
        .all_chunks_within()
        .filter(|&column| chunker::bedrock_column_in_view(view, column))
        .collect();
    assert_eq!(requested, columns);

    client.clear_player();
    player.clean_up_chunk_tickets(&world.level);
    client.close().await;
    world.level.shutdown().await;
    Ok(())
}
