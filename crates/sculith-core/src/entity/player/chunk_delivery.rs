use std::sync::{
    Arc, PoisonError,
    atomic::Ordering::{Acquire, Relaxed},
};

use sculith_world::cylindrical_chunk_iterator::Cylindrical;

use crate::{
    entity::EntityBase,
    net::{
        ChunkSender, ClientPlatform,
        bedrock::BedrockClient,
        chunk_sender::{DispatchedChunk, EncodedChunk, PreparedBatch, terrain_trace_start},
        java::JavaClient,
        sent_events::Work,
    },
    plugin::{server::packet::PacketSentEvent, world::chunk_send::ChunkSend},
    server::{Server, TickDeadline},
    world::{World, chunker},
};

use super::Player;

/// Java terrain that plugins have to see first.
pub struct ObservedTerrain {
    player: Arc<Player>,
    world: Arc<World>,
    batch: PreparedBatch,
    encoded: Vec<EncodedChunk>,
    view: Cylindrical,
}

impl ObservedTerrain {
    pub(crate) async fn send(self) {
        let Self {
            player,
            world,
            batch,
            encoded,
            view,
        } = self;
        let Some(client) = player.client.java() else {
            return;
        };
        let current_view = || {
            player.chunk_send_epoch.load(Relaxed) == batch.epoch_snapshot
                && player.watched_section.load() == view
        };
        let current_world = || Arc::ptr_eq(&player.world(), &world);
        let sent = ChunkSender::commit_observed_java_batch(
            &player.chunk_sender,
            &batch,
            &encoded,
            client,
            current_view,
            current_world,
        )
        .await;
        player
            .chunk_sender
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_observed = false;
        player.pair_entities_in_chunks(&world, &sent);
    }
}

impl Player {
    pub(super) fn enqueue_loaded_chunks(&self) {
        let Ok(listener) = self.chunk_listener.try_lock() else {
            return;
        };
        if listener.is_empty() {
            return;
        }
        let Ok(mut sender) = self.chunk_sender.try_lock() else {
            return;
        };
        let watched = self.watched_section.load();
        let bedrock = self.client.bedrock();
        let notices = listener.try_iter().filter(|&(pos, _)| {
            if bedrock.is_some() {
                chunker::bedrock_column_in_view(watched, pos)
            } else {
                watched.is_within_distance(pos.x, pos.y)
            }
        });
        if let Some(client) = bedrock.filter(|client| client.is_current_protocol()) {
            client.enqueue_terrain_loads(&mut sender, notices);
        } else {
            for (pos, _) in notices {
                sender.enqueue_chunk(pos);
            }
        }
    }

    pub(super) fn tick_chunk_delivery(&self, server: &Server, deadline: Option<TickDeadline>) {
        let world = self.world();
        let publication = self.chunk_view_publication.load();
        if publication != chunker::ViewPublication::Ready {
            // A stationary client may never issue another move. Retry before
            // checking the sender, which can be empty after a failed publisher.
            if publication == chunker::ViewPublication::Retry
                && self.tick_counter.load(Relaxed) % 5 == 0
                && self.can_tick_in(&world)
                && let Some(player) = world.get_player_by_uuid(self.gameprofile.id)
                && std::ptr::eq(player.as_ref(), self)
            {
                chunker::update_position(&player);
            }
            return;
        }
        match self.client.as_ref() {
            ClientPlatform::Java(client) => {
                self.tick_java_chunk_delivery(&world, client, server);
            }
            ClientPlatform::Bedrock(client) => {
                if !self
                    .chunk_sender
                    .try_lock()
                    .is_ok_and(|sender| sender.has_bedrock_chunk_work())
                {
                    return;
                }
                let offered = deadline.is_some()
                    && self.can_dispatch_regional_terrain(client, server)
                    && server.plugin_manager.try_without_native_code().is_some()
                    && world
                        .get_player_by_uuid(self.gameprofile.id)
                        .is_some_and(|player| {
                            std::ptr::eq(player.as_ref(), self)
                                && world.offer_regional_terrain(client.id, &player)
                        });
                if !offered {
                    self.tick_bedrock_chunk_delivery(&world, client, deadline, None);
                }
            }
        }
    }

    fn tick_java_chunk_delivery(&self, world: &Arc<World>, client: &JavaClient, server: &Server) {
        let version = client.version.load();
        let budgeted = version.is_native()
            && !server.plugin_manager.has_handlers::<ChunkSend>()
            && !server.plugin_manager.has_handlers::<PacketSentEvent>();
        if budgeted && client.terrain_queue_room() == 0 {
            return;
        }
        let preparing = terrain_trace_start();
        let Some((mut batch, view)) = self.chunk_sender.try_lock().ok().and_then(|mut sender| {
            if sender.is_observed {
                return None;
            }
            let epoch = self.chunk_send_epoch.load(Relaxed);
            let view = self.watched_section.load();
            sender
                .prepare_visible_batch(&world.level, view.center, view, epoch, version, usize::MAX)
                .map(|batch| (batch, view))
        }) else {
            return;
        };
        let epoch = batch.epoch_snapshot;
        if let Some(preparing) = preparing {
            tracing::trace!(
                target: "sculith::terrain",
                edition = "java",
                phase = "prepare",
                connection = client.id,
                elapsed_us = preparing.elapsed().as_micros(),
                columns = batch.chunks.len(),
                "Terrain selected for a batch"
            );
        }
        let current = || {
            !client.is_closed()
                && self.chunk_send_epoch.load(Relaxed) == epoch
                && self.watched_section.load() == view
        };
        let cancelled = match world.server.upgrade() {
            Some(server) if server.plugin_manager.has_handlers::<ChunkSend>() => {
                let Some(cancelled) =
                    ChunkSend::retain_blocking_while(&server, world, &mut batch.chunks, current)
                else {
                    return;
                };
                cancelled
            }
            _ => Vec::new(),
        };
        let Some(encoded) = ChunkSender::encode_current_batch_shared(
            &batch,
            world.encoded_chunk_cache.get(version),
            client.biome_registry(version),
            Some(&server.content),
            current,
        ) else {
            return;
        };
        let current_world = || Arc::ptr_eq(&self.world(), world);
        let sent = {
            let Ok(mut sender) = self.chunk_sender.try_lock() else {
                return;
            };
            if !current() || !current_world() || client.version.load() != version {
                return;
            }
            let current_epoch = self.chunk_send_epoch.load(Relaxed);
            sender.cancel_pending(&batch, current_epoch, &cancelled);
            if budgeted
                && !server.plugin_manager.has_handlers::<ChunkSend>()
                && !server.plugin_manager.has_handlers::<PacketSentEvent>()
            {
                sender.commit_current_java_batch(&batch, &encoded, client, current_epoch)
            } else {
                let player = client.player.load_full();
                let Some(player) = player
                    .as_ref()
                    .as_ref()
                    .filter(|player| std::ptr::eq(player.as_ref(), self))
                else {
                    return;
                };
                sender.is_observed = true;
                drop(sender);
                let terrain = ObservedTerrain {
                    player: player.clone(),
                    world: world.clone(),
                    batch,
                    encoded,
                    view,
                };
                client.sent_events.in_turn(player, Work::Terrain(terrain));
                return;
            }
        };
        self.pair_entities_in_chunks(world, &sent);
    }

    pub(crate) fn can_dispatch_regional_terrain(
        &self,
        client: &BedrockClient,
        server: &Server,
    ) -> bool {
        client.is_current_protocol()
            && self.bedrock_spawned.load(Acquire)
            && client.chunk_view_published()
            && chunker::bedrock_view_is_current(self, self.watched_section.load())
            && !server.tick_rate_manager.is_frozen()
            && !server.plugin_manager.has_handlers::<ChunkSend>()
            && !server.plugin_manager.has_handlers::<PacketSentEvent>()
    }

    pub(crate) fn tick_bedrock_chunk_delivery(
        &self,
        world: &Arc<World>,
        client: &Arc<BedrockClient>,
        deadline: Option<TickDeadline>,
        regional: Option<&dyn Fn() -> bool>,
    ) -> bool {
        let Ok(mut sender) = self.chunk_sender.try_lock() else {
            return true;
        };
        if !sender.has_bedrock_chunk_work() {
            return false;
        }
        let view_revision = client.chunk_view_revision();
        let view = self.watched_section.load();
        if !client.chunk_view_published()
            || regional.is_some_and(|owns| !owns() || !chunker::bedrock_view_is_current(self, view))
            || !client.claim_chunk_step(deadline)
        {
            return true;
        }

        let player_chunk = self.get_entity().chunk_pos.load();
        let epoch = self.chunk_send_epoch.load(Relaxed);
        let max_chunks = sender.bedrock_batch_limit(
            world.players.load().len(),
            self.bedrock_spawned.load(Acquire),
        );
        let preparing = terrain_trace_start();
        let batch = {
            // A first publication cannot contain returning terrain.
            let loads = if max_chunks > 0
                && sender.pending_chunks.len() > 1
                && view_revision > 1
                && view.view_distance.get() > 3
            {
                client.try_terrain_history()
            } else {
                None
            };
            let recent = loads.as_ref().and_then(|loads| loads.try_lock().ok());
            let prepare = if regional.is_some() {
                ChunkSender::prepare_regional_bedrock_batch
            } else {
                ChunkSender::prepare_bedrock_batch
            };
            prepare(
                &mut sender,
                &world.level,
                player_chunk,
                view,
                epoch,
                max_chunks,
                recent.as_deref(),
            )
        };
        let Some(batch) = batch else {
            return sender.has_bedrock_chunk_work();
        };
        if let Some(preparing) = preparing {
            tracing::trace!(
                target: "sculith::terrain",
                edition = "bedrock",
                phase = "prepare",
                connection = client.id,
                elapsed_us = preparing.elapsed().as_micros(),
                columns = batch.chunks.len(),
                "Terrain selected for a batch"
            );
        }
        if !client.chunk_view_published()
            || client.chunk_view_revision() != view_revision
            || regional.is_some_and(|owns| !owns())
        {
            return true;
        }
        let chunks = sender.commit_bedrock_batch(&batch, self.chunk_send_epoch.load(Relaxed));
        client.remember_terrain_loads(&chunks);
        let pending = sender.has_bedrock_chunk_work();
        drop(sender);
        if !chunks.is_empty() {
            if regional.is_some() {
                tracing::trace!(player = %self.gameprofile.name, chunks = chunks.len(), "Dispatched Bedrock terrain on its region");
            }
            self.send_bedrock_chunk_batch(
                world.clone(),
                client.clone(),
                chunks,
                epoch,
                view_revision,
            );
        }
        pending
    }

    fn send_bedrock_chunk_batch(
        &self,
        world: Arc<World>,
        client: Arc<BedrockClient>,
        chunks: Vec<DispatchedChunk>,
        epoch: u32,
        view_revision: u64,
    ) {
        let uuid = self.gameprofile.id;
        self.spawn_task(async move {
            let (deliveries, chunks): (Vec<_>, Vec<_>) = chunks
                .into_iter()
                .map(|chunk| ((chunk.position, chunk.delivery_token), chunk.chunk))
                .unzip();
            let deliveries: Arc<[_]> = deliveries.into();
            let outcome = client
                .send_dispatched_chunks(&chunks, epoch, view_revision, deliveries.clone())
                .await;
            let (deliveries, dropped): (Vec<_>, Vec<_>) = deliveries
                .iter()
                .copied()
                .partition(|(pos, _)| outcome.sent.contains(pos));
            let dropped: Vec<_> = dropped
                .into_iter()
                .map(|(pos, token)| (pos, token, outcome.failure(pos)))
                .collect();
            if let Some(player) = world.get_player_by_uuid(uuid).filter(|player| {
                player
                    .client
                    .bedrock()
                    .is_some_and(|active| Arc::ptr_eq(active, &client))
            }) {
                // A reset or re-enqueue assigns a new token before this task finishes.
                let mut sender = player
                    .chunk_sender
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                let mut ready = sender.fail_delivery(&dropped);
                client.forget_failed_terrain_loads(&sender, &dropped);
                ready.extend(sender.mark_delivered(&deliveries));
                drop(sender);
                player.pair_entities_in_chunks(&world, &ready);
                player.try_bedrock_spawn();
            }
        });
    }
}
