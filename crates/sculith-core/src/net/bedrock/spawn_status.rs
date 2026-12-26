use std::sync::atomic::{AtomicBool, Ordering};

use sculith_protocol::{
    bedrock::{
        client::play_status::CPlayStatus,
        server::player_action::{PlayerActionType, SPlayerAction},
    },
    codec::{var_int::VarInt, var_ulong::VarULong},
};
use sculith_util::math::position::BlockPos;

use super::BedrockClient;
use crate::entity::player::Player;

struct SpawnPreparation<'a>(&'a AtomicBool);

impl Drop for SpawnPreparation<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SpawnSignal {
    AcknowledgeDimension,
    PlayerSpawn,
}

impl BedrockClient {
    /// A chunk task, a tick and a reentrant plugin may all try to start this
    /// handshake. Only the winning task prepares packets, without holding the
    /// sender lock while a plugin inspects or changes the view.
    pub(crate) fn try_queue_player_spawn(&self, player: &Player) -> bool {
        if player.bedrock_spawned.load(Ordering::Acquire) || self.is_closed() {
            return false;
        }
        let epoch = player.chunk_send_epoch.load(Ordering::Relaxed);
        if !player
            .chunk_sender
            .try_lock()
            .is_ok_and(|sender| sender.missing_spawn_columns() == 0)
            || self.activity.preparing_spawn.swap(true, Ordering::Acquire)
        {
            return false;
        }
        let _preparing = SpawnPreparation(&self.activity.preparing_spawn);
        if self.activity.dimension_ack_pending.load(Ordering::Acquire)
            && !self.queue_spawn_signal(player, epoch, SpawnSignal::AcknowledgeDimension)
        {
            return false;
        }
        self.queue_spawn_signal(player, epoch, SpawnSignal::PlayerSpawn)
    }

    fn queue_spawn_signal(&self, player: &Player, epoch: u32, signal: SpawnSignal) -> bool {
        let acknowledge = signal == SpawnSignal::AcknowledgeDimension;
        let current = || {
            !self.is_closed()
                && !player.bedrock_spawned.load(Ordering::Acquire)
                && player.chunk_send_epoch.load(Ordering::Relaxed) == epoch
                && self.activity.dimension_ack_pending.load(Ordering::Acquire) == acknowledge
                && self
                    .player
                    .load()
                    .as_deref()
                    .is_some_and(|owner| std::ptr::eq(owner, player))
        };
        if !current() {
            return false;
        }
        let data = match signal {
            SpawnSignal::AcknowledgeDimension => self.serialize_packet(&SPlayerAction {
                player_runtime_id: VarULong(player.entity_id() as u64),
                action: PlayerActionType::ChangeDimensionAck,
                block_position: BlockPos::new(0, 0, 0),
                result_pos: BlockPos::new(0, 0, 0),
                face: VarInt(0),
            }),
            SpawnSignal::PlayerSpawn => self.serialize_packet(&CPlayStatus::PlayerSpawn),
        };
        let Ok(data) = data else {
            return false;
        };
        let translated = self.translate_outgoing(data.clone(), true);
        let mut frames = translated.0.iter().chain(&translated.1);
        let delivered = if self.is_current_protocol() {
            frames.any(|frame| frame == &data)
        } else {
            frames.next().is_some()
        };

        // Changing worlds retires the epoch under this same lock. A callback
        // may have done that, cancelled the signal, or removed terrain.
        let sender = player
            .chunk_sender
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !current()
            || sender.missing_spawn_columns() != 0
            || !self.queue_play_translation(translated)
            || !delivered
        {
            return false;
        }
        match signal {
            SpawnSignal::AcknowledgeDimension => {
                self.activity
                    .dimension_ack_pending
                    .store(false, Ordering::Release);
            }
            SpawnSignal::PlayerSpawn => {
                self.session.stage("spawn_queued");
                player.client_loaded_timeout.store(0, Ordering::Relaxed);
                player.bedrock_spawned.store(true, Ordering::Release);
            }
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        net::bedrock::{play_input_session, split_raw_packet},
        plugin::{BoxFuture, EventHandler, EventPriority, server::packet::PacketSentEvent},
        server::Server,
    };
    use sculith_data::bedrock_packet::{PLAY_STATUS, PLAYER_ACTION};
    use sculith_util::math::vector2::Vector2;
    use std::sync::{Arc, PoisonError, atomic::AtomicUsize};

    struct InterruptSpawn(AtomicUsize);

    impl EventHandler<PacketSentEvent> for InterruptSpawn {
        fn handle_blocking<'a>(
            &'a self,
            _: &'a Arc<Server>,
            event: &'a mut PacketSentEvent,
        ) -> BoxFuture<'a, ()> {
            Box::pin(async move {
                if !matches!(event.packet_id, PLAYER_ACTION | PLAY_STATUS) {
                    return;
                }
                if let Some(client) = event.player.client.bedrock() {
                    assert!(!client.try_queue_player_spawn(&event.player));
                }
                match self.0.fetch_add(1, Ordering::Relaxed) {
                    0 | 3 => {
                        event.cancelled = true;
                        event
                            .extra_packets
                            .push((1, bytes::Bytes::from_static(b"notice")));
                    }
                    1 => {
                        event.cancelled = true;
                        event
                            .extra_packets
                            .push((event.packet_id, event.payload.clone()));
                    }
                    2 => {
                        event
                            .player
                            .chunk_send_epoch
                            .fetch_add(1, Ordering::Relaxed);
                    }
                    _ => {}
                }
            })
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn interrupted_spawn_retries_only_the_undelivered_control_frame()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let (server, world, player, client) = play_input_session(&directory).await;
        client.set_player(player.clone());
        let mut receiver = client
            .outgoing_packet_queue_recv
            .lock()
            .await
            .take()
            .ok_or("missing receiver")?;
        let hook = Arc::new(InterruptSpawn(AtomicUsize::new(0)));
        server.plugin_manager.register::<PacketSentEvent, _>(
            hook.clone(),
            EventPriority::Normal,
            true,
        );
        client.expect_dimension_ack();
        assert!(!client.try_queue_player_spawn(&player));
        assert_eq!(hook.0.load(Ordering::Relaxed), 0);
        {
            let mut sender = player
                .chunk_sender
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            for x in 0..5 {
                sender.mark_sent_out_of_band(Vector2::new(x, 0));
            }
        }
        for pending in [true, false, false] {
            assert!(!client.try_queue_player_spawn(&player));
            assert!(!player.bedrock_spawned.load(Ordering::Acquire));
            assert_eq!(
                client
                    .activity
                    .dimension_ack_pending
                    .load(Ordering::Acquire),
                pending
            );
        }
        assert!(client.try_queue_player_spawn(&player));
        assert!(!client.try_queue_player_spawn(&player));
        assert!(player.bedrock_spawned.load(Ordering::Acquire));
        assert_eq!(hook.0.load(Ordering::Relaxed), 5);
        let mut ids = Vec::new();
        while let Ok(frame) = receiver.try_recv() {
            ids.push(i32::from(
                split_raw_packet(&frame.data).ok_or("invalid packet")?.0,
            ));
        }
        assert_eq!(ids, [1, PLAYER_ACTION, 1, PLAY_STATUS]);
        client.clear_player();
        world.players.store(Arc::default());
        client.close().await;
        world.level.shutdown().await;
        Ok(())
    }
}
