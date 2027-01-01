use sculith_protocol::java::client::play::{CChunkBatchEnd, CChunkBatchStart, CPlayDisconnect};
use sculith_world::level::SyncChunk;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicUsize, Ordering};
use std::time::{Instant, SystemTime, UNIX_EPOCH};
use std::{io::Write, sync::Arc};

use bytes::Bytes;
#[cfg(test)]
use sculith_data::packet::CURRENT_MC_VERSION;
use sculith_data::translation;
use sculith_protocol::java::server::play::{
    SAttack, SBlockEntityTagQuery, SBundleItemSelected, SChangeDifficulty, SChangeGameMode,
    SChatAck, SChatCommand, SChatCommandSigned, SChatMessage, SChunkBatch, SClickSlot,
    SClientCommand, SClientInformationPlay, SClientTickEnd, SCloseContainer, SCommandSuggestion,
    SConfigurationAcknowledged, SConfirmTeleport, SContainerButtonClick,
    SContainerSlotStateChanged, SCookieResponse as SPCookieResponse, SCustomPayload,
    SDebugSampleSubscription, SDebugSubscriptionRequest, SEditBook, SEntityTagQuery, SInteract,
    SJigsawGenerate, SLockDifficulty, SMoveVehicle, SPaddleBoat, SPickItemFromBlock, SPlaceRecipe,
    SPlayPingRequest, SPlayPong, SPlayResourcePack, SPlayerAbilities, SPlayerAction,
    SPlayerCommand, SPlayerInput, SPlayerLoaded, SPlayerPosition, SPlayerPositionRotation,
    SPlayerRotation, SPlayerSession, SRecipeBookChangeSettings, SRecipeBookSeenRecipe, SRenameItem,
    SSeenAdvancement, SSelectTrade, SSetBeacon, SSetCommandBlock, SSetCommandMinecart,
    SSetCreativeSlot, SSetGameRule, SSetHeldItem, SSetJigsawBlock, SSetPlayerGround,
    SSetStructureBlock, SSetTestBlock, SSpectateEntity, SSwingArm, STeleportToEntity,
    STestInstanceBlockAction, SUpdateSign, SUseItem, SUseItemOn,
};
use sculith_protocol::packet::MultiVersionJavaPacket;
use sculith_protocol::{
    ClientPacket, ConnectionState, PacketDecodeError, RawPacket, ServerPacket,
    codec::var_int::VarInt,
    java::{
        client::{config::CConfigDisconnect, login::CLoginDisconnect},
        packet_decoder::TCPNetworkDecoder,
        packet_encoder::TCPNetworkEncoder,
    },
    ser::{NetworkReadExt, NetworkWriteExt, WritingError},
};
use sculith_util::atomic_cell::AtomicCell;
use sculith_util::math::vector2::Vector2;
use sculith_util::text::TextComponent;
use sculith_util::version::JavaMinecraftVersion;
use tokio::{
    io::{AsyncRead, AsyncWrite, BufReader, BufWriter},
    sync::oneshot,
};
use tokio::{
    sync::mpsc::{UnboundedReceiver, UnboundedSender},
    task::JoinHandle,
};
use tokio_util::task::TaskTracker;
use tracing::{debug, error, warn};

/// The client-to-server half of a Java connection: a TCP socket, or an in-memory pipe when the
/// server is embedded in a client.
pub type JavaReadHalf = Box<dyn AsyncRead + Send + Sync + Unpin>;
/// The server-to-client half of a Java connection.
pub type JavaWriteHalf = Box<dyn AsyncWrite + Send + Sync + Unpin>;

pub mod chunk_data;
mod chunk_frame_cache;
pub mod handshake;
pub mod login;
mod outgoing;
pub mod pending;
pub mod play;
pub mod recipe_helper;
pub mod status;
pub mod versions;

use chunk_data::biomes::BiomeRegistry;
pub use chunk_data::{CChunkData, ChunkLightExt};
use outgoing::{DISCONNECT_FLUSH_TIMEOUT, OutgoingPacket, run_outgoing_packet_writer};
pub use versions::JavaVersions;

use pending::PendingConnection;
use sculith_util::arc_cell::ArcCell;

use crate::entity::player::Player;
use crate::net::ConnectionClose;
use crate::net::chunk_sender::{ChunkSendOutcome, DeliveryFailure};
use crate::net::sent_events::{self, FilteredPacket, SentEvents};
use crate::net::{
    ClientPlatform, GameProfile, MAX_PENDING_BYTES, PacketObserverHint, PacketRateLimiter,
    PlayerConfig, TERRAIN_QUEUE_BYTES, decrement_pending_bytes, try_reserve_pending_bytes,
};
use crate::plugin::api::events::world::chunk_send::ChunkSend;
use crate::plugin::player::player_custom_payload::PlayerCustomPayloadEvent;
use crate::plugin::{
    PacketType,
    server::packet::{PacketReceivedEvent, PacketSentEvent},
};
use crate::{
    error::SculithError,
    server::{
        Server,
        player_commands::{PlayerCommandIngress, submit_inbound_player_command},
    },
};

/// Packet id followed by its payload, as the outgoing writer expects it.
fn frame_packet(packet_id: i32, payload: &[u8]) -> Option<Bytes> {
    let mut framed = Vec::with_capacity(5 + payload.len());
    framed.write_var_int(&VarInt(packet_id)).ok()?;
    framed.extend_from_slice(payload);
    Some(framed.into())
}

pub(crate) struct PreparedOutgoingPacket {
    packet: Option<Bytes>,
    extras: Vec<Bytes>,
}

impl PreparedOutgoingPacket {
    const fn unchanged(packet: Bytes) -> Self {
        Self {
            packet: Some(packet),
            extras: Vec::new(),
        }
    }
}

fn deliver_sent_events(player: &Arc<Player>) -> bool {
    let Some(server) = player.world().server.upgrade() else {
        return false;
    };
    let connection = player.client.clone();
    connection.java().is_some_and(|client| {
        let connection = connection.clone();
        let delivery = async move {
            if let Some(client) = connection.java() {
                sent_events::deliver(client, &server).await;
            }
        };
        client.spawn_task(delivery).is_some()
    })
}

/// One lazy value per wire format. Sharing by raw client version would fragment
/// the cache for protocols translated by plugins.
#[derive(Default)]
pub(crate) struct JavaByVersion<T> {
    previous: T,
    current: T,
}

impl<T> JavaByVersion<T> {
    pub const fn get(&self, version: JavaMinecraftVersion) -> &T {
        match version.native_codec() {
            JavaMinecraftVersion::V_26_4 | JavaMinecraftVersion::V_26_4_1 => &self.current,
            _ => &self.previous,
        }
    }

    pub const fn get_mut(&mut self, version: JavaMinecraftVersion) -> &mut T {
        match version.native_codec() {
            JavaMinecraftVersion::V_26_4 | JavaMinecraftVersion::V_26_4_1 => &mut self.current,
            _ => &mut self.previous,
        }
    }

    pub const fn values(&self) -> [&T; 2] {
        [&self.previous, &self.current]
    }
}

/// Already encoded for viewers on one native protocol without packet observers.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct SharedJavaPackets {
    frames: Arc<[Bytes]>,
    byte_len: usize,
}

/// An initial pairing must contain every actor in order. Losing any frame
/// invalidates only this codec and leaves its viewers to ordinary pairing.
#[derive(Default)]
pub(crate) enum JavaPacketGroup {
    #[default]
    Unavailable,
    Frames(Vec<Bytes>),
    Shared(SharedJavaPackets),
}

impl JavaPacketGroup {
    pub(crate) fn append(&mut self, encode: impl FnOnce(&mut Vec<Bytes>) -> Option<()>) {
        if let Self::Frames(frames) = self
            && encode(frames).is_none()
        {
            *self = Self::Unavailable;
        }
    }

    pub(crate) fn shared(&mut self) -> Option<&SharedJavaPackets> {
        if let Self::Frames(frames) = self {
            *self = Self::Shared(std::mem::take(frames).into());
        }
        match self {
            Self::Shared(packets) => Some(packets),
            _ => None,
        }
    }
}

impl<const N: usize> From<[Bytes; N]> for SharedJavaPackets {
    fn from(frames: [Bytes; N]) -> Self {
        Self {
            byte_len: frames.iter().map(Bytes::len).sum(),
            frames: Arc::new(frames),
        }
    }
}

impl From<Vec<Bytes>> for SharedJavaPackets {
    fn from(frames: Vec<Bytes>) -> Self {
        Self {
            byte_len: frames.iter().map(Bytes::len).sum(),
            frames: frames.into(),
        }
    }
}

#[repr(C)]
pub struct JavaClient {
    pub id: u64,
    /// Native clients use the negotiated layout. Translation plugins receive
    /// the 26.3 layout for older client versions.
    pub version: AtomicCell<JavaMinecraftVersion>,
    /// The client's game profile information. Direct field (lock-free).
    pub gameprofile: GameProfile,
    /// The client's configuration settings. Lock-free `ArcCell`.
    pub config: ArcCell<PlayerConfig>,
    /// The Address used to connect to the Server, Sent in the Handshake. Direct field.
    pub server_address: String,
    /// The current connection state of the client (e.g., Handshaking, Status, Play).
    pub connection_state: AtomicCell<ConnectionState>,
    /// The client's IP address. Direct field (lock-free).
    pub address: SocketAddr,
    /// The client's brand or modpack information. Lock-free `ArcCell`.
    pub brand: ArcCell<Option<String>>,
    /// Associated player reference. Lock-free `ArcCell`.
    pub player: ArcCell<Option<Arc<Player>>>,
    /// A collection of tasks associated with this client. The tasks await completion when removing the client.
    tasks: TaskTracker,
    rt_handle: tokio::runtime::Handle,
    /// An notifier that is triggered when this client is closed.
    close_token: ConnectionClose,
    /// Per-connection FIFO of serialized packets (vanilla Netty eventLoop).
    /// Unbounded like vanilla; `MAX_PENDING_BYTES` is the limit.
    outgoing_packet_queue_send: UnboundedSender<OutgoingPacket>,
    /// Tracks total buffered payload bytes in the outgoing queue.
    pub pending_bytes: Arc<AtomicUsize>,
    /// Packets on their way to `outgoing_packet_queue_send` that wait for plugins.
    pub(crate) sent_events: SentEvents<OutgoingPacket>,
    outgoing_packet_queue_recv: Option<UnboundedReceiver<OutgoingPacket>>,
    /// The packet encoder for outgoing packets.
    network_writer: std::sync::Mutex<Option<TCPNetworkEncoder<BufWriter<JavaWriteHalf>>>>,
    /// The packet decoder for incoming packets.
    network_reader: std::sync::Mutex<Option<TCPNetworkDecoder<BufReader<JavaReadHalf>>>>,
    /// Keep Alive:
    ///
    /// Whether we are waiting for a response after sending a keep alive packet.
    pub wait_for_keep_alive: AtomicBool,
    /// Set to `true` when any movement packet is received this tick.
    /// On `SClientTickEnd` (≥1.21.4), if still `false`, the player's known
    /// movement is zeroed (they stood still). Matches vanilla's `receivedMovementThisTick`.
    pub received_movement_this_tick: AtomicBool,
    // Login snapshot. These fields fit the existing padding before keep_alive_id.
    biome_direct_bits: u8,
    ice_caves_id: i32,
    /// The keep alive packet payload we send. The client should respond with the same id.
    pub keep_alive_id: AtomicCell<i64>,
    /// The last time we sent a keep alive packet.
    pub last_keep_alive_time: AtomicCell<Instant>,
    /// The last time any packet was received from the client.
    pub last_packet_time: AtomicCell<Instant>,
    /// Recent in-flight keep alive IDs with their sent timestamps.
    pub pending_keep_alives: std::sync::Mutex<Vec<(i64, Instant)>>,

    pub packet_sequence: AtomicI32,
    // Login snapshot in the alignment gap before the packet limiter.
    jukebox_song_count: u32,
    /// Packet rate limiter for incoming client packets.
    pub packet_limiter: PacketRateLimiter,
    command_suggestions: std::sync::Mutex<play::command_suggestion::PendingCommandSuggestions>,
    secure_chat: std::sync::Mutex<play::secure_chat::Queue>,
    /// Vanilla `suspendFlushingOnServerThread`.
    suspend_flushing: Arc<AtomicBool>,
}

#[cfg(target_pointer_width = "64")]
const _: () = {
    use std::mem::{align_of, offset_of, size_of};
    let end = offset_of!(JavaClient, received_movement_this_tick) + size_of::<AtomicBool>();
    assert!(
        offset_of!(JavaClient, keep_alive_id)
            == end.next_multiple_of(align_of::<AtomicCell<i64>>())
    );
    let sequence_end = offset_of!(JavaClient, packet_sequence) + size_of::<AtomicI32>();
    assert!(
        offset_of!(JavaClient, packet_limiter)
            == sequence_end.next_multiple_of(align_of::<PacketRateLimiter>())
    );
};

impl sent_events::Connection for JavaClient {
    type Packet = OutgoingPacket;

    fn sent_events(&self) -> &SentEvents<OutgoingPacket> {
        &self.sent_events
    }

    async fn run_callbacks(&self, data: Bytes) -> FilteredPacket {
        // The plugin may have been unloaded since the packet was sent.
        let Some((server, player)) = self.sent_event_target(&data, true, None) else {
            return (Some(data), Vec::new());
        };
        let PreparedOutgoingPacket { packet, extras } = Self::filter(&server, player, data).await;
        (packet, extras)
    }

    fn without_callbacks(&self, data: Bytes) -> Option<Bytes> {
        self.version.load().is_native().then_some(data)
    }

    fn publish(&self, packet: OutgoingPacket, reserved: usize) {
        self.publish_outgoing(packet, reserved);
    }

    fn publish_filtered(&self, (packet, extras): FilteredPacket) {
        for frame in packet.into_iter().chain(extras) {
            let published = self.reserve_bytes(frame.len()).is_some_and(|reserved| {
                self.publish_outgoing(OutgoingPacket::normal(frame), reserved)
            });
            if !published {
                return;
            }
        }
    }

    async fn closed(&self) {
        self.await_close_interrupt().await;
    }
}

impl JavaClient {
    #[must_use]
    pub fn from_pending(
        pending: PendingConnection,
        gameprofile: GameProfile,
        config: PlayerConfig,
    ) -> Self {
        let (send, recv) = tokio::sync::mpsc::unbounded_channel();
        let biomes = pending
            .biome_registry
            .unwrap_or_else(|| BiomeRegistry::vanilla(pending.version.load()));
        let pending_bytes = Arc::new(AtomicUsize::new(0));

        Self {
            id: pending.id,
            gameprofile,
            config: ArcCell::from_pointee(config),
            server_address: pending.server_address,
            address: pending.address,
            connection_state: pending.connection_state,
            close_token: pending.close_token,
            tasks: TaskTracker::new(),
            rt_handle: tokio::runtime::Handle::current(),
            outgoing_packet_queue_send: send,
            outgoing_packet_queue_recv: Some(recv),
            sent_events: SentEvents::new(pending_bytes.clone(), deliver_sent_events),
            pending_bytes,
            version: pending.version,
            network_writer: std::sync::Mutex::new(Some(pending.network_writer)),
            network_reader: std::sync::Mutex::new(Some(pending.network_reader)),
            brand: ArcCell::from_pointee(pending.brand),
            player: ArcCell::from_pointee(None),
            wait_for_keep_alive: AtomicBool::new(false),
            received_movement_this_tick: AtomicBool::new(false),
            biome_direct_bits: biomes.direct_bits,
            ice_caves_id: biomes.ice_caves_id,
            keep_alive_id: AtomicCell::new(0),
            last_keep_alive_time: AtomicCell::new(Instant::now()),
            last_packet_time: AtomicCell::new(Instant::now()),
            pending_keep_alives: std::sync::Mutex::new(Vec::new()),
            packet_sequence: AtomicI32::new(-1),
            jukebox_song_count: pending.jukebox_song_count,
            packet_limiter: pending.packet_limiter,
            command_suggestions: std::sync::Mutex::default(),
            secure_chat: std::sync::Mutex::default(),
            suspend_flushing: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Vanilla `ServerCommonPacketListenerImpl.suspendFlushing`.
    pub fn suspend_flushing(&self) {
        self.suspend_flushing.store(true, Ordering::Release);
    }

    /// Vanilla `resumeFlushing`: queue `flushChannel` then lift the hold.
    pub fn resume_flushing(&self) {
        self.flush_channel();
        self.suspend_flushing.store(false, Ordering::Release);
    }

    #[cfg(test)]
    pub(crate) async fn packets_seen(&self) {
        self.sent_events.passed().await;
    }

    #[cfg(test)]
    pub(crate) fn queued_packets_for_test(&self) -> Option<usize> {
        self.outgoing_packet_queue_recv
            .as_ref()
            .map(UnboundedReceiver::len)
    }

    /// Flushes Channel even while suspended.
    pub fn flush_channel(&self) {
        // What waits for plugins is flushed as soon as it is out. The next tick
        // may have suspended flushing again by then.
        self.sent_events.follow(OutgoingPacket::Flush, 0, |_| true);
        if self
            .outgoing_packet_queue_send
            .send(OutgoingPacket::Flush)
            .is_err()
            && !self.close_token.is_cancelled()
        {
            warn!(
                "Failed to queue flush for client {}: channel closed",
                self.id
            );
            self.close();
        }
    }

    /// Detaches the player after a rejected join or completed disconnect.
    pub fn clear_player(&self) {
        self.player.store(Arc::new(None));
    }

    pub fn set_player(&self, player: Arc<Player>) {
        self.player.store(Arc::new(Some(player)));
    }

    pub async fn progress_player_packets(&self, player: &Arc<Player>, server: &Arc<Server>) {
        let Some(mut network_reader) = self
            .network_reader
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        else {
            return;
        };

        let keep_alive_time = server.advanced_config.networking.java.keep_alive_time;
        let mut keep_alive_interval =
            tokio::time::interval(std::time::Duration::from_secs(keep_alive_time.max(1)));
        let timeout_duration =
            std::time::Duration::from_secs(keep_alive_time.saturating_mul(2).max(1));

        // Skip the immediate first tick so we don't send a keep-alive the exact millisecond they join
        keep_alive_interval.tick().await;

        loop {
            tokio::select! {
                // KEEP-ALIVE TIMER
                _ = keep_alive_interval.tick() => {
                    // Check if the client has timed out on keep-alive responses or no packet activity
                    let has_timed_out = {
                        let pending = self
                            .pending_keep_alives
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        pending.iter().any(|(_, send_time)| send_time.elapsed() > timeout_duration)
                    } || (self.wait_for_keep_alive.load(Ordering::Relaxed) && self.last_keep_alive_time.load().elapsed() > timeout_duration)
                      || (self.last_packet_time.load().elapsed() > timeout_duration);

                    if has_timed_out {
                        self.kick(sculith_macros::translate_cross!(translation::java::DISCONNECT_TIMEOUT, translation::bedrock::DISCONNECT_TIMEOUT)).await;
                        break;
                    }

                    let keep_alive_id = i64::from(
                        SystemTime::now()
                            .duration_since(UNIX_EPOCH)
                            .unwrap_or_default()
                            .as_millis() as i32,
                    );

                    self.keep_alive_id.store(keep_alive_id);
                    self.wait_for_keep_alive.store(true, Ordering::Relaxed);
                    self.last_keep_alive_time.store(Instant::now());
                    {
                        let mut pending = self
                            .pending_keep_alives
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        pending.push((keep_alive_id, Instant::now()));
                        if pending.len() > 16 {
                            pending.remove(0);
                        }
                    }
                    let packet = sculith_protocol::java::client::play::CKeepAlive::new(keep_alive_id);
                    self.enqueue_client_packet(&packet).await;
                }

                () = self.close_token.cancelled() => {
                    break;
                }

                // INCOMING PACKETS
                packet_opt = self.get_packet_with_reader(&mut network_reader) => {
                    let Some(packet) = packet_opt else {
                        break;
                    };
                    self.last_packet_time.store(Instant::now());

                    if !self.packet_limiter.check_packet() {
                        warn!(
                            "Client {} ({}) exceeded packet rate limit (rate: {}/s)",
                            self.id,
                            self.gameprofile.name,
                            self.packet_limiter.max_rate()
                        );
                        self.kick(TextComponent::text(
                            server
                                .advanced_config
                                .networking
                                .java
                                .packet_limiter
                                .kick_message
                                .clone(),
                        ))
                        .await;
                        break;
                    }

                    player.inbound_packets.push(packet);
                }
            }
        }
    }

    pub async fn await_tasks(&self) {
        self.tasks.close();
        self.tasks.wait().await;
    }

    /// Spawns a task associated with this client. All tasks spawned with this method are awaited
    /// when the client. This means tasks should complete in a reasonable amount of time or select
    /// on `Self::await_close_interrupt` to cancel the task when the client is closed
    ///
    /// Returns an `Option<JoinHandle<F::Output>>`. If the client is closed, this returns `None`.
    pub fn spawn_task<F>(&self, task: F) -> Option<JoinHandle<F::Output>>
    where
        F: Future + Send + 'static,
        F::Output: Send + 'static,
    {
        if self.close_token.is_cancelled() {
            None
        } else {
            Some(self.tasks.spawn_on(task, &self.rt_handle))
        }
    }

    /// Queues the chunks and reports which were sent and why the others were not.
    pub async fn send_chunks(&self, chunks: &[SyncChunk]) -> ChunkSendOutcome {
        self.send_chunks_for_view(chunks, None).await
    }

    pub(crate) const fn biome_registry(&self, version: JavaMinecraftVersion) -> BiomeRegistry {
        BiomeRegistry {
            direct_bits: self.biome_direct_bits,
            ice_caves_id: if version.uses_26_4_layout() {
                self.ice_caves_id
            } else {
                sculith_data::biome::Biome::FROZEN_OCEAN.id as i32
            },
        }
    }

    fn encode_chunk_frame(
        chunk: &sculith_world::chunk::ChunkData,
        version: JavaMinecraftVersion,
        content: &crate::content::Content,
        biomes: BiomeRegistry,
    ) -> Option<Bytes> {
        let mut buf = Vec::with_capacity(32 * 1024);
        if let Err(err) = buf.write_var_int(&VarInt(CChunkData::to_id(version))) {
            error!("Failed to write chunk data id: {err:?}");
            return None;
        }
        if let Err(err) = chunk_data::CWorldChunkData(chunk, content, biomes)
            .write_packet_data(&mut buf, &version)
        {
            error!("Failed to write chunk data: {err:?}");
            return None;
        }
        Some(Bytes::from(buf))
    }

    pub(crate) async fn send_chunks_for_view(
        &self,
        chunks: &[SyncChunk],
        expected: Option<(&crate::world::World, u32)>,
    ) -> ChunkSendOutcome {
        let mut outcome = ChunkSendOutcome::default();
        let session = self.player.load_full();
        let Some(player) = session.as_ref() else {
            return outcome;
        };
        let world = player.world();
        let epoch = player.chunk_send_epoch.load(Ordering::Relaxed);
        if expected
            .is_some_and(|(origin, token)| token != epoch || !std::ptr::eq(world.as_ref(), origin))
        {
            return outcome;
        }
        let Some(server) = world.server.upgrade() else {
            return outcome;
        };
        let target = self.version.load();
        let stream = || {
            !self.is_closed()
                && self.version.load() == target
                && matches!(self.connection_state.load(), ConnectionState::Play)
                && Arc::ptr_eq(&session, &self.player.load_full())
        };
        let current = || {
            stream()
                && player.chunk_send_epoch.load(Ordering::Relaxed) == epoch
                && (expected.is_none()
                    || player.chunk_view_publication.load()
                        == crate::world::chunker::ViewPublication::Ready)
                && Arc::ptr_eq(&world, &player.world())
        };
        let valid_chunks = ChunkSend::filter(&server, &world, chunks).await;
        outcome.record_cancelled(chunks, &valid_chunks);
        if valid_chunks.is_empty() || !current() {
            return outcome;
        }
        let valid_positions: Vec<_> = valid_chunks
            .iter()
            .map(|chunk| Vector2::new(chunk.x, chunk.z))
            .collect();

        let (tx, rx) = oneshot::channel();
        let version = target.native_codec();
        let biomes = self.biome_registry(version);
        let content = server.content.clone();
        server.compute_pool.spawn(move || {
            let mut serialized = Vec::with_capacity(valid_chunks.len());
            for chunk in valid_chunks {
                let pos = Vector2::new(chunk.x, chunk.z);
                let frame = Self::encode_chunk_frame(&chunk, version, &content, biomes);
                serialized.push((pos, frame));
            }
            let _ = tx.send(serialized);
        });

        let Ok(serialized) = rx.await else {
            // Encoding task died -> counts as an encode failure for every chunk
            outcome.failed.extend(
                valid_positions
                    .into_iter()
                    .map(|pos| (pos, DeliveryFailure::Unencodable)),
            );
            return outcome;
        };
        if serialized.iter().all(|(_, data)| data.is_none()) {
            outcome.failed.extend(
                serialized
                    .into_iter()
                    .map(|(pos, _)| (pos, DeliveryFailure::Unencodable)),
            );
            return outcome;
        }

        let batched = target >= JavaMinecraftVersion::V_1_20_2;
        if batched {
            let Ok(start) = self.serialize_packet(&CChunkBatchStart) else {
                return outcome;
            };
            if !self.send_terrain_frame(player, start, current).await {
                return outcome;
            }
        }

        // A plugin may have moved the viewer while observing the previous frame.
        for (pos, chunk_data) in serialized {
            let Some(chunk_data) = chunk_data else {
                outcome.failed.push((pos, DeliveryFailure::Unencodable));
                continue;
            };
            if self.send_terrain_frame(player, chunk_data, current).await {
                outcome.sent.push(pos);
            } else {
                outcome.failed.push((pos, DeliveryFailure::Deferred));
            }
        }

        // Close an opened batch on the same stream even after a teleport.
        if batched
            && stream()
            && let Ok(end) = self.serialize_packet(&CChunkBatchEnd::new(outcome.sent.len() as u16))
        {
            self.send_terrain_frame(player, end, stream).await;
        }
        outcome
    }

    pub async fn enqueue_packet(&self, packet_data: Bytes) {
        self.enqueue_packet_data(packet_data).await;
    }

    #[allow(clippy::unused_async)]
    pub async fn enqueue_packet_data(&self, packet_data: Bytes) {
        self.try_enqueue_packet_data(packet_data);
    }

    /// Check the view again after callbacks and serialize admission with a sender reset.
    async fn send_terrain_frame(
        &self,
        player: &Player,
        data: Bytes,
        current: impl Fn() -> bool,
    ) -> bool {
        if !current() {
            return false;
        }
        let Some(prepared) = self.prepare_in_turn(data).await else {
            return false;
        };
        let completion = {
            let _sender = player
                .chunk_sender
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !current() {
                return false;
            }
            self.queue_for_completion(prepared, OutgoingPacket::high_priority)
        };
        self.wait_for_writer(completion).await
    }

    /// Runs the packet callbacks and version translation before the caller locks game state.
    /// Blocks until the packets before this one have gone through their callbacks.
    pub(crate) fn prepare_outgoing_packet(
        &self,
        packet_data: Bytes,
        observe: bool,
    ) -> Option<PreparedOutgoingPacket> {
        if self.close_token.is_cancelled() {
            return None;
        }
        let Some((server, player)) = self.sent_event_target(&packet_data, observe, None) else {
            return Some(PreparedOutgoingPacket::unchanged(packet_data));
        };
        self.sent_events.wait_for_turn(&server);
        Some(Self::filter_blocking(&server, player, packet_data))
    }

    /// [`Self::prepare_outgoing_packet`] for asynchronous code.
    pub(crate) async fn prepare_in_turn(
        &self,
        packet_data: Bytes,
    ) -> Option<PreparedOutgoingPacket> {
        if self.close_token.is_cancelled() {
            return None;
        }
        if self.sent_events.is_too_deep() {
            return sent_events::Connection::without_callbacks(self, packet_data)
                .map(PreparedOutgoingPacket::unchanged);
        }
        let Some((server, player)) = self.sent_event_target(&packet_data, true, None) else {
            return Some(PreparedOutgoingPacket::unchanged(packet_data));
        };
        self.sent_events.turn(&server).await;
        Some(Self::filter(&server, player, packet_data).await)
    }

    fn reserve_prepared_bytes(
        &self,
        PreparedOutgoingPacket { packet, extras }: PreparedOutgoingPacket,
    ) -> Option<(Bytes, usize, Vec<Bytes>)> {
        let Some(packet) = packet else {
            // Extra packets still go out when the packet itself was cancelled.
            self.queue_extra_packets(extras);
            return None;
        };
        let packet_len = self.reserve_bytes(packet.len())?;
        Some((packet, packet_len, extras))
    }

    /// Adds `packet_len` to the pending bytes. `None` (and the connection closed) on overflow.
    fn reserve_bytes(&self, packet_len: usize) -> Option<usize> {
        // Reserve first, release again if it does not fit.
        let prev_bytes = self.pending_bytes.fetch_add(packet_len, Ordering::AcqRel);
        let new_bytes = prev_bytes.saturating_add(packet_len);

        if new_bytes > MAX_PENDING_BYTES {
            decrement_pending_bytes(&self.pending_bytes, packet_len);
            if !self.close_token.is_cancelled() {
                warn!(
                    "Client {} outbound packet buffer overflow ({} bytes > {} bytes). Closing connection.",
                    self.id, new_bytes, MAX_PENDING_BYTES
                );
                self.close();
            }
            return None;
        }
        Some(packet_len)
    }

    /// Queues packets a `PacketSentEvent` handler added, already in the client's format.
    fn queue_extra_packets(&self, extras: Vec<Bytes>) -> bool {
        for extra in extras {
            let Some(packet_len) = self.reserve_bytes(extra.len()) else {
                return false;
            };
            if !self.queue_outgoing(OutgoingPacket::normal(extra), packet_len) {
                return false;
            }
        }
        true
    }

    /// A hook may cancel the center and send an equivalent replacement.
    /// On native connections, only the last center in the batch is effective.
    pub(crate) fn try_enqueue_chunk_center(
        &self,
        packet: PreparedOutgoingPacket,
        center: &Bytes,
    ) -> bool {
        let mut frames = packet.packet.iter().chain(&packet.extras);
        let published = if !self.version.load().is_native() {
            // A third-party translator can use a different ID and wire layout.
            frames.next().is_some()
        } else if packet.extras.is_empty() {
            packet.packet.as_ref() == Some(center)
        } else {
            let id = center.as_ref().get_var_int().ok();
            frames.rfind(|frame| frame.as_ref().get_var_int().ok() == id) == Some(center)
        };
        let queued = if packet.packet.is_some() {
            self.try_enqueue_prepared_packet(packet)
        } else {
            self.queue_extra_packets(packet.extras)
        };
        published && queued && !self.is_closed()
    }

    /// The server and the player if plugins have to see this packet.
    ///
    /// `PacketSentEvent` exposes each native version's ID and payload. A translation
    /// plugin admitting older clients rewrites both from the 26.3 format.
    /// `observe` is false for packets a plugin injected itself, to avoid echoing them back.
    fn sent_event_target(
        &self,
        packet_data: &Bytes,
        observe: bool,
        observers: Option<&PacketObserverHint<'_>>,
    ) -> Option<(Arc<Server>, Arc<Player>)> {
        let version = self.version.load();
        if version.is_native()
            && (!observe || !matches!(self.connection_state.load(), ConnectionState::Play))
        {
            return None;
        }
        let player_guard = self.player.load();
        let player = (**player_guard).as_ref()?;
        let world = player.living_entity.entity.world.load();
        // An earlier recipient's callback can move this player or add a listener.
        if observers.and_then(|hint| hint.has_packet_observers(&world.server)) == Some(false) {
            return None;
        }
        let server = world.server.upgrade()?;
        let packet = PacketType::java(version, packet_data.as_ref().get_var_int().ok()?.0);
        server
            .plugin_manager
            .observes_packet::<PacketSentEvent>(packet)
            .then(|| (server, player.clone()))
    }

    fn sent_event(player: Arc<Player>, packet_data: &Bytes) -> Option<PacketSentEvent> {
        let mut reader = &packet_data[..];
        let id = reader.get_var_int().ok()?.0;
        let payload = packet_data.slice(packet_data.len() - reader.len()..);
        Some(PacketSentEvent::new_raw(player, id, payload))
    }

    /// The packet is `None` when cancelled. The extra packets are sent either way.
    fn finish_sent_event(packet_data: Bytes, event: &PacketSentEvent) -> PreparedOutgoingPacket {
        let extras = event
            .extra_packets
            .iter()
            .filter_map(|(id, payload)| frame_packet(*id, payload))
            .collect();
        let packet = if event.cancelled {
            None
        } else {
            let mut reader = &packet_data[..];
            let id = reader.get_var_int().map(|id| id.0);
            if id.is_ok_and(|id| id == event.packet_id) && event.payload == reader {
                Some(packet_data)
            } else {
                frame_packet(event.packet_id, &event.payload)
            }
        };
        PreparedOutgoingPacket { packet, extras }
    }

    async fn filter(
        server: &Arc<Server>,
        player: Arc<Player>,
        packet_data: Bytes,
    ) -> PreparedOutgoingPacket {
        let Some(mut event) = Self::sent_event(player, &packet_data) else {
            return PreparedOutgoingPacket::unchanged(packet_data);
        };
        server.plugin_manager.fire(server, &mut event).await;
        Self::finish_sent_event(packet_data, &event)
    }

    fn filter_blocking(
        server: &Arc<Server>,
        player: Arc<Player>,
        packet_data: Bytes,
    ) -> PreparedOutgoingPacket {
        let Some(mut event) = Self::sent_event(player, &packet_data) else {
            return PreparedOutgoingPacket::unchanged(packet_data);
        };
        server.plugin_manager.fire_blocking(server, &mut event);
        Self::finish_sent_event(packet_data, &event)
    }

    pub fn try_enqueue_packet(&self, packet_data: Bytes) {
        self.try_enqueue_packet_data(packet_data);
    }

    /// `false` when the packet was dropped instead (closed, buffer full).
    /// Packet callbacks run later, so the caller may hold any lock.
    pub fn try_enqueue_packet_data(&self, packet_data: Bytes) -> bool {
        self.try_enqueue_packet_data_with_observer_hint(packet_data, None)
    }

    /// Runs the packet callbacks right away. Also `false` when one of them
    /// cancelled the packet. The caller must not hold a lock that a callback
    /// can need.
    pub(crate) fn try_enqueue_filtered(&self, packet_data: Bytes) -> bool {
        self.prepare_outgoing_packet(packet_data, true)
            .is_some_and(|packet| self.try_enqueue_prepared_packet(packet))
    }

    /// A listener can change the primary packet type while still sending a
    /// valid frame. Only commit the book filter if the update itself went out.
    pub(crate) fn try_enqueue_recipe_book(&self, data: Bytes) -> bool {
        self.try_enqueue_retaining_id(data)
    }

    pub(crate) fn try_enqueue_retaining_id(&self, data: Bytes) -> bool {
        let native = self.version.load().is_native();
        let Ok(id) = data.as_ref().get_var_int() else {
            return false;
        };
        let Some(packet) = self.prepare_outgoing_packet(data, true) else {
            return false;
        };
        // A protocol translator may assign its own packet IDs.
        let retained = packet
            .packet
            .as_ref()
            .is_some_and(|frame| !native || frame.as_ref().get_var_int().ok() == Some(id));
        self.try_enqueue_prepared_packet(packet) && retained && !self.is_closed()
    }

    pub(crate) fn try_enqueue_packet_data_with_observer_hint(
        &self,
        packet_data: Bytes,
        observers: Option<&PacketObserverHint<'_>>,
    ) -> bool {
        self.enqueue_with_callbacks(packet_data, true, observers)
    }

    fn enqueue_with_callbacks(
        &self,
        packet_data: Bytes,
        observe: bool,
        observers: Option<&PacketObserverHint<'_>>,
    ) -> bool {
        if self.close_token.is_cancelled() {
            return false;
        }
        match self.sent_event_target(&packet_data, observe, observers) {
            // Small packets also take up an entry while they wait.
            Some((server, player)) => {
                self.reserve_bytes(packet_data.len().max(64))
                    .is_some_and(|reserved| {
                        self.sent_events
                            .defer(&server, &player, packet_data, reserved)
                    })
            }
            None => {
                self.try_enqueue_prepared_packet(PreparedOutgoingPacket::unchanged(packet_data))
            }
        }
    }

    /// Recheck the viewer after preparing a shared payload. A handler can
    /// register between viewers, and a translator must see each original frame.
    pub(crate) fn can_share_broadcast(&self, observers: Option<&PacketObserverHint<'_>>) -> bool {
        if !self.version.load().is_native() {
            return false;
        }
        if !matches!(self.connection_state.load(), ConnectionState::Play) {
            return true;
        }
        let player_guard = self.player.load();
        (**player_guard).as_ref().is_none_or(|player| {
            observers.is_some_and(|hint| {
                hint.has_packet_observers(&player.living_entity.entity.world.load().server)
                    == Some(false)
            })
        })
    }

    pub(crate) fn try_enqueue_shared_with_observer_hint(
        &self,
        packets: &SharedJavaPackets,
        observers: Option<&PacketObserverHint<'_>>,
    ) -> bool {
        if self.close_token.is_cancelled() {
            return false;
        }
        if self.can_share_broadcast(observers) {
            return self.try_enqueue_shared_packets(packets);
        }
        // Cancellation of one frame must not skip callbacks for later frames.
        let mut queued = true;
        for frame in packets.frames.iter() {
            queued &= self.try_enqueue_packet_data_with_observer_hint(frame.clone(), observers);
        }
        queued
    }

    /// Like [`Self::try_enqueue_packet_data`] but does not fire `PacketSentEvent` for
    /// current-version clients. For packets that a plugin already observed itself.
    pub fn try_enqueue_packet_data_unobserved(&self, packet_data: Bytes) -> bool {
        self.enqueue_with_callbacks(packet_data, false, None)
    }

    /// Enqueues an already observed packet and its extras without invoking the plugin again.
    pub(crate) fn try_enqueue_prepared_packet(&self, packet: PreparedOutgoingPacket) -> bool {
        let Some((packet, packet_len, extras)) = self.reserve_prepared_bytes(packet) else {
            return false;
        };
        let queued = self.queue_outgoing(OutgoingPacket::normal(packet), packet_len);
        if queued {
            self.queue_extra_packets(extras);
        }
        queued
    }

    /// Keep related frames together even if a flush races the enqueue.
    pub(crate) fn try_enqueue_shared_packets(&self, packets: &SharedJavaPackets) -> bool {
        if self.close_token.is_cancelled() || !self.version.load().is_native() {
            return false;
        }
        let packet = match packets.frames.as_ref() {
            [] => return true,
            [single] => OutgoingPacket::normal(single.clone()),
            _ => OutgoingPacket::Shared(packets.frames.clone()),
        };
        let Some(reserved) = self.reserve_bytes(packets.byte_len) else {
            return false;
        };
        self.queue_outgoing(packet, reserved)
    }

    /// Reserve bytes for all current-version packets before queuing any of them.
    pub(crate) fn try_enqueue_current_packet_batch(&self, packets: &[Bytes]) -> bool {
        if self.close_token.is_cancelled() || !self.version.load().is_native() {
            return false;
        }
        let total = packets.iter().map(Bytes::len).sum();
        let Some(reserved) = self.reserve_bytes(total) else {
            return false;
        };
        self.enqueue_reserved_packet_batch(packets, reserved)
    }

    pub(crate) fn terrain_queue_room(&self) -> usize {
        TERRAIN_QUEUE_BYTES.saturating_sub(self.pending_bytes.load(Ordering::Acquire))
    }

    /// Queue one unmodified Java terrain batch. When the writer has no room, its
    /// chunks remain pending and the connection can continue to send play packets.
    pub(crate) fn try_enqueue_current_terrain_batch(&self, packets: &[Bytes]) -> bool {
        if self.close_token.is_cancelled() || !self.version.load().is_native() {
            return false;
        }
        let total = packets.iter().map(Bytes::len).sum::<usize>();
        if !try_reserve_pending_bytes(&self.pending_bytes, total, TERRAIN_QUEUE_BYTES) {
            return false;
        }
        self.enqueue_reserved_packet_batch(packets, total)
    }

    fn enqueue_reserved_packet_batch(&self, packets: &[Bytes], mut remaining: usize) -> bool {
        for packet in packets {
            remaining -= packet.len();
            if !self.queue_outgoing(OutgoingPacket::normal(packet.clone()), packet.len()) {
                decrement_pending_bytes(&self.pending_bytes, remaining);
                return false;
            }
        }
        true
    }

    /// Queues an already-formatted raw Java packet (`packet_id` + client-version `payload`)
    /// directly onto the wire queue without firing `PacketSentEvent`.
    pub fn try_enqueue_raw_packet_direct(&self, packet_id: i32, payload: &[u8]) -> bool {
        if self.close_token.is_cancelled() {
            return false;
        }
        let Some(packet_data) = frame_packet(packet_id, payload) else {
            return false;
        };
        let Some(packet_len) = self.reserve_bytes(packet_data.len()) else {
            return false;
        };
        self.queue_outgoing(OutgoingPacket::normal(packet_data), packet_len)
    }

    /// Keeps the order with packets that wait for plugins. `false` once the
    /// writer is gone. Then the connection is closed.
    fn queue_outgoing(&self, packet: OutgoingPacket, packet_len: usize) -> bool {
        self.sent_events.follow(packet, packet_len, |packet| {
            self.publish_outgoing(packet, packet_len)
        })
    }

    fn publish_outgoing(&self, packet: OutgoingPacket, packet_len: usize) -> bool {
        if self.outgoing_packet_queue_send.send(packet).is_ok() {
            return true;
        }
        decrement_pending_bytes(&self.pending_bytes, packet_len);
        // It is expected that the packet will fail if closed
        if !self.close_token.is_cancelled() {
            warn!(
                "Failed to add packet to the outgoing packet queue for client {}: channel closed",
                self.id
            );
            // Connection to the client closed since the stream is in an unknown state
            self.close();
        }
        false
    }

    pub async fn await_close_interrupt(&self) {
        self.close_token.cancelled().await;
    }

    pub async fn get_packet_with_reader(
        &self,
        network_reader: &mut TCPNetworkDecoder<BufReader<JavaReadHalf>>,
    ) -> Option<RawPacket> {
        tokio::select! {
            () = self.await_close_interrupt() => {
                debug!("Canceling player packet processing");
                None
            },
            packet_result = network_reader.get_raw_packet() => {
                match packet_result {
                    Ok(packet) => Some(packet),
                    Err(err) => {
                        if !matches!(err, PacketDecodeError::ConnectionClosed) {
                            debug!("Failed to decode packet from client {}: {}", self.id, err);
                            let text = format!("Error while reading incoming packet {err}");
                            self.kick(TextComponent::text(text)).await;
                        }
                        None
                    }
                }
            }
        }
    }

    /// Disconnect packet for the current state. `None` in handshake/status.
    fn serialize_disconnect(&self, reason: &TextComponent) -> Option<Bytes> {
        match self.connection_state.load() {
            ConnectionState::Login => {
                // TextComponent implements Serialize and writes in bytes instead of String
                let packet = CLoginDisconnect::new(
                    serde_json::to_string(&reason.0).unwrap_or_else(|_| String::new()),
                );
                self.serialize_packet(&packet).ok()
            }
            ConnectionState::Config => {
                let reason_text = reason.clone().get_text();
                let packet = CConfigDisconnect::new(&reason_text);
                self.serialize_packet(&packet).ok()
            }
            ConnectionState::Play => {
                let packet = CPlayDisconnect::new(reason);
                self.serialize_packet(&packet).ok()
            }
            _ => None,
        }
    }

    pub fn try_kick(&self, reason: &TextComponent) {
        // Closing drops what still waits for plugins, so this packet does not wait behind it.
        let data = self.serialize_disconnect(reason).and_then(|data| {
            match self.sent_event_target(&data, false, None) {
                Some((server, player)) => Self::filter_blocking(&server, player, data).packet,
                None => Some(data),
            }
        });
        if let Some(data) = data {
            let packet_len = data.len();
            let _ = self.pending_bytes.fetch_add(packet_len, Ordering::AcqRel);
            // The writer drains and flushes it after `close()`
            if self
                .outgoing_packet_queue_send
                .send(OutgoingPacket::normal(data))
                .is_err()
            {
                decrement_pending_bytes(&self.pending_bytes, packet_len);
                // Expected: the writer task is already gone.
                debug!(
                    "Disconnect packet for client {} dropped: outgoing packet queue closed",
                    self.id
                );
            }
        }
        let reason_text = reason.clone().get_text();
        warn!("Closing connection for {}: {reason_text}", self.id);
        self.close();
    }

    pub async fn kick(&self, reason: TextComponent) {
        self.kick_explicit(&reason, true).await;
    }

    pub async fn kick_explicit(&self, reason: &TextComponent, send_packet: bool) {
        if send_packet && let Some(data) = self.serialize_disconnect(reason) {
            // Stalled peer: never flushes -> Close anyway.
            let _ = tokio::time::timeout(DISCONNECT_FLUSH_TIMEOUT, self.send_last(data)).await;
        }
        let reason_text = reason.clone().get_text();
        warn!("Closing connection for {}: {reason_text}", self.id);
        self.close();
    }

    pub async fn send_packet_now(&self, packet: Bytes) {
        self.send_packet_now_data(packet).await;
    }

    /// Enqueue on the per-connection FIFO and wait until the writer has
    /// `write_frame`d into the `BufWriter`. Never waits for a TCP flush.
    /// `false` when the packet was dropped instead (cancelled, closed, buffer full).
    pub async fn send_packet_now_data(&self, packet: Bytes) -> bool {
        if self.is_behind_caller() {
            // The writer gets to this packet only after the caller has returned.
            return self.try_enqueue_packet_data(packet);
        }
        let completion = self.prepare_in_turn(packet).await.and_then(|prepared| {
            self.queue_for_completion(prepared, OutgoingPacket::high_priority)
        });
        self.wait_for_writer(completion).await
    }

    /// Writes the disconnect packet ahead of everything that waits for plugins,
    /// because closing the connection drops that.
    async fn send_last(&self, packet: Bytes) -> bool {
        let PreparedOutgoingPacket { packet, extras } =
            match self.sent_event_target(&packet, true, None) {
                Some((server, player)) => Self::filter(&server, player, packet).await,
                None => PreparedOutgoingPacket::unchanged(packet),
            };
        let completion = packet.and_then(|packet| {
            let reserved = self.reserve_bytes(packet.len())?;
            let (sender, completion) = oneshot::channel();
            self.publish_outgoing(OutgoingPacket::flushed(packet, sender), reserved)
                .then_some(completion)
        });
        sent_events::Connection::publish_filtered(self, (None, extras));
        self.wait_for_writer(completion).await
    }

    /// Whether the packets ahead may wait for the plugin that is the caller here.
    fn is_behind_caller(&self) -> bool {
        self.sent_events.is_busy()
            && (**self.player.load())
                .as_ref()
                .and_then(|player| player.world().server.upgrade())
                .is_some_and(|server| self.sent_events.is_behind_caller(&server))
    }

    fn queue_for_completion(
        &self,
        prepared: PreparedOutgoingPacket,
        make: fn(Bytes, oneshot::Sender<()>) -> OutgoingPacket,
    ) -> Option<oneshot::Receiver<()>> {
        let (packet, packet_len, extras) = self.reserve_prepared_bytes(prepared)?;
        let (tx, rx) = oneshot::channel();
        if !self.queue_outgoing(make(packet, tx), packet_len) {
            return None;
        }
        self.queue_extra_packets(extras);
        Some(rx)
    }

    async fn wait_for_writer(&self, completion: Option<oneshot::Receiver<()>>) -> bool {
        let Some(completion) = completion else {
            return false;
        };
        if completion.await.is_err() {
            self.close();
            return false;
        }
        true
    }

    pub fn write_packet_for_version<P: ClientPacket>(
        packet: &P,
        version: JavaMinecraftVersion,
        write: impl Write,
    ) -> Result<(), WritingError> {
        sculith_protocol::java::packet_encoder::write_packet(packet, &version, write)
    }

    pub fn serialize_packet_for_version<P: ClientPacket>(
        packet: &P,
        version: JavaMinecraftVersion,
    ) -> Result<Bytes, WritingError> {
        sculith_protocol::java::packet_encoder::serialize_packet(packet, &version)
    }

    pub fn serialize_packet<P: ClientPacket>(&self, packet: &P) -> Result<Bytes, WritingError> {
        Self::serialize_packet_for_version(packet, self.version.load().native_codec())
    }

    /// `false` when the packet was dropped instead (cancelled, closed, buffer full).
    pub fn try_send_packet<P: ClientPacket>(&self, packet: &P) -> bool {
        self.serialize_packet(packet)
            .is_ok_and(|data| self.try_enqueue_packet_data(data))
    }

    pub async fn send_packet<P: ClientPacket>(&self, packet: &P) {
        if let Ok(data) = self.serialize_packet(packet) {
            self.send_packet_now(data).await;
        }
    }

    pub async fn enqueue_client_packet<P: ClientPacket>(&self, packet: &P) {
        if let Ok(data) = self.serialize_packet(packet) {
            self.enqueue_packet(data).await;
        }
    }

    pub fn write_packet<P: ClientPacket>(
        &self,
        packet: &P,
        write: impl Write,
    ) -> Result<(), WritingError> {
        Self::write_packet_for_version(packet, self.version.load().native_codec(), write)
    }

    /// Handles an incoming packet, routing it to the appropriate handler based on the current connection state.
    ///
    /// This function takes a `RawPacket` and routes it to the corresponding handler based on the current connection state.
    /// It supports the following connection states:
    ///
    /// - **Handshake:** Handles handshake packets.
    /// - **Status:** Handles status request and ping packets.
    /// - **Login/Transfer:** Handles login and transfer packets.
    /// - **Config:** Handles configuration packets.
    pub fn start_outgoing_packet_task(&mut self) {
        let Some(packet_receiver) = self.outgoing_packet_queue_recv.take() else {
            return;
        };
        let close_token = self.close_token.clone();
        let pending_bytes = self.pending_bytes.clone();
        let Some(writer) = self
            .network_writer
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        else {
            return;
        };
        let id = self.id;
        let suspend_flushing = self.suspend_flushing.clone();
        let reuse_terrain_frames = self.version.load().is_native();
        self.spawn_task(async move {
            run_outgoing_packet_writer(
                packet_receiver,
                writer,
                close_token,
                suspend_flushing,
                pending_bytes,
                id,
                reuse_terrain_frames,
            )
            .await;
        });
    }

    /// Closes the connection to the client.
    ///
    /// This function marks the connection as closed using an atomic flag. It's generally preferable
    /// to use the `kick` function if you want to send a specific message to the client explaining the reason for the closure.
    /// However, use `close` in scenarios where sending a message is not critical or might not be possible (e.g., sudden connection drop).
    ///
    /// # Notes
    ///
    /// This function does not attempt to send any disconnect packets to the client.
    /// Packets already queued are still written and flushed, bounded by `DISCONNECT_FLUSH_TIMEOUT`.
    pub fn close(&self) {
        self.close_token.cancel();
    }

    pub fn is_closed(&self) -> bool {
        self.close_token.is_cancelled()
    }

    pub fn handle_play_packet(
        &self,
        player: &Arc<Player>,
        server: &Arc<Server>,
        packet: &RawPacket,
    ) -> Result<(), Box<dyn SculithError>> {
        self.handle_queued_play_packet(player, server, packet, None)
    }

    #[expect(clippy::too_many_lines)]
    pub(crate) fn handle_queued_play_packet(
        &self,
        player: &Arc<Player>,
        server: &Arc<Server>,
        packet: &RawPacket,
        commands: Option<PlayerCommandIngress<'_>>,
    ) -> Result<(), Box<dyn SculithError>> {
        // The multiversion plugin has converted older clients' packets to 26.3 by now.
        let version = self.version.load().native_codec();

        let event_payload;
        let (packet_id, mut payload) = if server
            .plugin_manager
            .observes_packet::<PacketReceivedEvent>(PacketType::java(version, packet.id))
        {
            let mut event =
                PacketReceivedEvent::new(player.clone(), packet.id, packet.payload.clone());
            server.plugin_manager.fire_blocking(server, &mut event);
            if event.cancelled {
                return Ok(());
            }
            event_payload = event.payload;
            (event.packet_id, &event_payload[..])
        } else {
            (packet.id, &packet.payload[..])
        };

        match packet_id {
            id if id == SConfirmTeleport::to_id(version) => {
                self.handle_confirm_teleport(
                    player,
                    &SConfirmTeleport::read(&mut payload, &version)?,
                );
            }
            id if id == SChangeGameMode::to_id(version) => {
                self.handle_change_game_mode(
                    player,
                    &SChangeGameMode::read(&mut payload, &version)?,
                );
            }
            id if id == SChatAck::to_id(version) => {
                let packet = SChatAck::read(&mut payload, &version)?;
                if server.basic_config.allow_chat_reports {
                    self.queue_chat(server, player, play::secure_chat::Pending::Ack(packet));
                } else {
                    self.handle_chat_ack(player, &packet);
                }
            }
            id if id == SChatCommand::to_id(version) => {
                let packet = SChatCommand::read(&mut payload, &version)?;
                submit_inbound_player_command(server, player, packet.command, commands);
            }
            id if id == SChatCommandSigned::to_id(version)
                && server.basic_config.allow_chat_reports =>
            {
                let signed = SChatCommandSigned::read(&mut payload, &version)?;
                self.queue_chat(server, player, play::secure_chat::Pending::command(&signed));
            }
            id if id == SChatCommandSigned::to_id(version) => {
                let mut signed_payload = payload;
                let command =
                    if let Ok(signed) = SChatCommandSigned::read(&mut signed_payload, &version) {
                        signed.command
                    } else {
                        SChatCommand::read(&mut payload, &version)?.command
                    };
                submit_inbound_player_command(server, player, command, commands);
            }
            id if id == SChatMessage::to_id(version) => {
                let packet = SChatMessage::read(&mut payload, &version)?;
                if server.basic_config.allow_chat_reports {
                    self.queue_chat(server, player, play::secure_chat::Pending::message(&packet));
                    return Ok(());
                }
                if let Some((commands, text)) = commands.zip(packet.message.strip_prefix('/')) {
                    submit_inbound_player_command(server, player, text, Some(commands));
                    return Ok(());
                }
                let msg = packet.message.to_string();
                let signature = packet.signature.map(<[u8]>::to_vec);
                let ack = packet.acknowledged.to_vec();
                let ts = packet.timestamp;
                let salt = packet.salt;
                let count = packet.message_count;
                let checksum = packet.checksum;
                let client_platform = player.client.clone();
                let player_c = player.clone();
                let server_c = server.clone();
                server.spawn_task(async move {
                    if let ClientPlatform::Java(client) = client_platform.as_ref() {
                        let packet = SChatMessage {
                            message: &msg,
                            timestamp: ts,
                            salt,
                            signature: signature.as_deref(),
                            message_count: count,
                            acknowledged: &ack,
                            checksum,
                        };
                        client
                            .handle_chat_message(&server_c, &player_c, packet)
                            .await;
                    }
                });
            }
            id if id == SClientInformationPlay::to_id(version) => {
                self.handle_client_information(
                    server,
                    player,
                    &SClientInformationPlay::read(&mut payload, &version)?,
                );
            }
            id if id == SClientCommand::to_id(version) => {
                self.handle_client_status(player, &SClientCommand::read(&mut payload, &version)?);
            }
            id if id == SPlayerInput::to_id(version) => {
                self.handle_player_input(
                    player,
                    &SPlayerInput::read(&mut payload, &version)?,
                    server,
                );
            }
            id if id == SMoveVehicle::to_id(version) => {
                self.handle_move_vehicle(player, &SMoveVehicle::read(&mut payload, &version)?);
            }
            id if id == SPaddleBoat::to_id(version) => {
                self.handle_paddle_boat(player, &SPaddleBoat::read(&mut payload, &version)?);
            }
            id if id == SInteract::to_id(version) => {
                self.handle_interact(player, &SInteract::read(&mut payload, &version)?, server);
            }
            id if id == SBundleItemSelected::to_id(version) => {
                self.handle_bundle_item_selected(
                    player,
                    &SBundleItemSelected::read(&mut payload, &version)?,
                );
            }
            id if id == SAttack::to_id(version) => {
                self.handle_attack(player, &SAttack::read(&mut payload, &version)?, server);
            }
            id if id == STeleportToEntity::to_id(version) => {
                self.handle_teleport_to_entity(
                    player,
                    &STeleportToEntity::read(&mut payload, &version)?,
                    server,
                );
            }
            id if id == sculith_protocol::java::server::play::SKeepAlive::to_id(version) => {
                self.handle_keep_alive(
                    player,
                    &sculith_protocol::java::server::play::SKeepAlive::read(
                        &mut payload,
                        &version,
                    )?,
                );
            }
            id if id == SClientTickEnd::to_id(version) => {
                self.handle_client_tick_end(player);
            }
            id if id == STestInstanceBlockAction::to_id(version) => {
                self.handle_test_instance_block_action(
                    player,
                    &STestInstanceBlockAction::read(&mut payload, &version)?,
                );
            }
            id if id == SSetTestBlock::to_id(version) => {
                self.handle_set_test_block(player, &SSetTestBlock::read(&mut payload, &version)?);
            }
            id if id == SDebugSubscriptionRequest::to_id(version) => {
                self.handle_debug_subscription_request(
                    player,
                    &SDebugSubscriptionRequest::read(&mut payload, &version)?,
                );
            }
            id if id == SDebugSampleSubscription::to_id(version) => {
                self.handle_debug_sample_subscription(
                    player,
                    &SDebugSampleSubscription::read(&mut payload, &version)?,
                );
            }
            id if id == SPlayerPosition::to_id(version) => {
                self.handle_position(
                    player,
                    server,
                    &SPlayerPosition::read(&mut payload, &version)?,
                );
            }
            id if id == SPlayerPositionRotation::to_id(version) => {
                self.handle_position_rotation(
                    player,
                    server,
                    &SPlayerPositionRotation::read(&mut payload, &version)?,
                );
            }
            id if id == SPlayerRotation::to_id(version) => {
                self.handle_rotation(
                    player,
                    server,
                    &SPlayerRotation::read(&mut payload, &version)?,
                );
            }
            id if id == SSetPlayerGround::to_id(version) => {
                self.handle_player_ground(
                    player,
                    server,
                    &SSetPlayerGround::read(&mut payload, &version)?,
                );
            }
            id if id == SPickItemFromBlock::to_id(version) => {
                self.handle_pick_item_from_block(
                    player,
                    &SPickItemFromBlock::read(&mut payload, &version)?,
                );
            }
            id if id
                == sculith_protocol::java::server::play::SPickItemFromEntity::to_id(version) =>
            {
                self.handle_pick_item_from_entity(
                    player,
                    &sculith_protocol::java::server::play::SPickItemFromEntity::read(
                        &mut payload,
                        &version,
                    )?,
                );
            }
            id if id == SPlayerAbilities::to_id(version) => {
                self.handle_player_abilities(
                    player,
                    &SPlayerAbilities::read(&mut payload, &version)?,
                    server,
                );
            }
            id if id == SPlayerAction::to_id(version) => {
                self.handle_player_action(
                    player,
                    &SPlayerAction::read(&mut payload, &version)?,
                    server,
                );
            }
            id if id == SSetCommandBlock::to_id(version) => {
                self.handle_set_command_block(
                    player,
                    &SSetCommandBlock::read(&mut payload, &version)?,
                );
            }
            id if id == SSetJigsawBlock::to_id(version) => {
                self.handle_set_jigsaw_block(
                    player,
                    &SSetJigsawBlock::read(&mut payload, &version)?,
                );
            }
            id if id == SJigsawGenerate::to_id(version) => {
                self.handle_jigsaw_generate(
                    player,
                    &SJigsawGenerate::read(&mut payload, &version)?,
                );
            }
            id if id == SPlayerCommand::to_id(version) => {
                self.handle_player_command(
                    player,
                    &SPlayerCommand::read(&mut payload, &version)?,
                    server,
                );
            }
            id if id == SPlayerLoaded::to_id(version) => {
                Self::handle_player_loaded(player);
            }
            id if id == SPlayPingRequest::to_id(version) => {
                self.handle_play_ping_request(&SPlayPingRequest::read(&mut payload, &version)?);
            }
            id if id == SClickSlot::to_id(version) => {
                player.on_slot_click(SClickSlot::read(&mut payload, &version)?, server);
            }
            id if id == SContainerButtonClick::to_id(version) => {
                player.on_container_button_click(&SContainerButtonClick::read(
                    &mut payload,
                    &version,
                )?);
            }
            id if id == SSetHeldItem::to_id(version) => {
                self.handle_set_held_item(
                    server,
                    player,
                    &SSetHeldItem::read(&mut payload, &version)?,
                );
            }
            id if id == SSetCreativeSlot::to_id(version) => {
                self.handle_creative_edit(
                    player,
                    SSetCreativeSlot::read_for_login(
                        &mut payload,
                        version,
                        self.jukebox_song_count,
                    )?,
                )?;
            }
            id if id == SSwingArm::to_id(version) => {
                self.handle_swing_arm(server, player, &SSwingArm::read(&mut payload, &version)?);
            }
            id if id == SUpdateSign::to_id(version) => {
                self.handle_sign_update(player, &SUpdateSign::read(&mut payload, &version)?);
            }
            id if id == SEditBook::to_id(version) => {
                self.handle_edit_book(player, &SEditBook::read(&mut payload, &version)?);
            }
            id if id == SUseItemOn::to_id(version) => {
                self.handle_use_item_on(
                    player,
                    &SUseItemOn::read(&mut payload, &version)?,
                    server,
                )?;
            }
            id if id == SUseItem::to_id(version) => {
                self.handle_use_item(player, &SUseItem::read(&mut payload, &version)?, server);
            }
            id if id == SCommandSuggestion::to_id(version) => {
                self.handle_command_suggestion(
                    player,
                    &SCommandSuggestion::read(&mut payload, &version)?,
                    server,
                );
            }
            id if id == SPCookieResponse::to_id(version) => {
                self.handle_cookie_response(&SPCookieResponse::read(&mut payload, &version)?);
            }
            id if id == SCloseContainer::to_id(version) => {
                let packet = SCloseContainer::read(&mut payload, &version)?;
                self.handle_close_container(player, &packet);
            }
            id if id == SChunkBatch::to_id(version) => {
                self.handle_chunk_batch(player, &SChunkBatch::read(&mut payload, &version)?);
            }
            id if id == SPlayerSession::to_id(version) => {
                let session = SPlayerSession::read(&mut payload, &version)?;
                if server.basic_config.allow_chat_reports {
                    self.queue_chat(server, player, play::secure_chat::Pending::Session(session));
                }
            }
            id if id == SCustomPayload::to_id(version) => {
                let payload = SCustomPayload::read(&mut payload, &version)?;
                let channel_str = payload.channel.to_string();
                let mut event = PlayerCustomPayloadEvent::new(
                    player.clone(),
                    channel_str.clone(),
                    Bytes::copy_from_slice(payload.data),
                );
                server.plugin_manager.fire_blocking(server, &mut event);

                if channel_str == "minecraft:register" {
                    if let Ok(channels_data) = std::str::from_utf8(payload.data) {
                        for ch in channels_data.split('\0') {
                            if !ch.is_empty() {
                                let mut reg_event = crate::plugin::api::events::player::player_register_channel::PlayerRegisterChannelEvent::new(
                                    player.clone(),
                                    ch.to_string(),
                                );
                                server.plugin_manager.fire_blocking(server, &mut reg_event);
                                let mut ch_event = crate::plugin::api::events::player::player_channel::PlayerChannelEvent {
                                    player: player.clone(),
                                    channel: ch.to_string(),
                                    cancelled: false,
                                };
                                server.plugin_manager.fire_blocking(server, &mut ch_event);
                            }
                        }
                    }
                } else if channel_str == "minecraft:unregister"
                    && let Ok(channels_data) = std::str::from_utf8(payload.data)
                {
                    for ch in channels_data.split('\0') {
                        if !ch.is_empty() {
                            let mut unreg_event = crate::plugin::api::events::player::player_unregister_channel::PlayerUnregisterChannelEvent::new(
                                player.clone(),
                                ch.to_string(),
                            );
                            server
                                .plugin_manager
                                .fire_blocking(server, &mut unreg_event);
                        }
                    }
                } else if channel_str == "minecraft:brand" {
                    use sculith_protocol::ser::NetworkReadSliceExt;
                    let mut brand_slice = payload.data;
                    if let Ok(brand) = brand_slice.get_str_bounded_borrowed(256) {
                        self.brand.store(Arc::new(Some(brand.to_string())));
                    }
                }
            }
            id if id == SRecipeBookChangeSettings::to_id(version) => {
                self.handle_recipe_book_change_settings(
                    server,
                    player,
                    &SRecipeBookChangeSettings::read(&mut payload, &version)?,
                );
            }
            id if id == SRecipeBookSeenRecipe::to_id(version) => {
                self.handle_recipe_book_seen_recipe(
                    server,
                    player,
                    &SRecipeBookSeenRecipe::read(&mut payload, &version)?,
                );
            }
            id if id == SRenameItem::to_id(version) => {
                player.on_rename_item(&SRenameItem::read(&mut payload, &version)?);
            }
            id if id == SPlaceRecipe::to_id(version) => {
                let packet = SPlaceRecipe::read(&mut payload, &version)?;
                self.handle_place_recipe(server, player, &packet);
            }
            id if id
                == sculith_protocol::java::server::play::SCustomClickAction::to_id(version) =>
            {
                let packet = sculith_protocol::java::server::play::SCustomClickAction::read(
                    &mut payload,
                    &version,
                )?;
                match player.java_form_response(packet.action_id, packet.payload) {
                    crate::entity::player::forms::FormReply::Valid { id, data } => {
                        player.fire_form_response(server, id, data);
                        return Ok(());
                    }
                    crate::entity::player::forms::FormReply::Invalid
                    | crate::entity::player::forms::FormReply::RetryBedrock { .. } => return Ok(()),
                    crate::entity::player::forms::FormReply::Unhandled => {}
                }
                let mut event = crate::plugin::api::events::dialog::dialog_click_action::DialogClickActionEvent::new(
                    player.clone(),
                    packet.action_id.to_string(),
                    packet.payload.map(Bytes::copy_from_slice),
                );
                server.plugin_manager.fire_blocking(server, &mut event);
            }
            id if id == SSelectTrade::to_id(version) => {
                self.handle_select_trade(player, &SSelectTrade::read(&mut payload, &version)?);
            }
            id if id == SSeenAdvancement::to_id(version) => {
                self.handle_seen_advancement(
                    player,
                    &SSeenAdvancement::read(&mut payload, &version)?,
                );
            }
            id if id == SPlayResourcePack::to_id(version) => {
                self.handle_play_resource_pack_response(
                    server,
                    player,
                    &SPlayResourcePack::read(&mut payload, &version)?,
                );
            }
            id if id == SPlayPong::to_id(version) => {
                self.handle_play_pong(player, &SPlayPong::read(&mut payload, &version)?);
            }
            id if id == SLockDifficulty::to_id(version) => {
                self.handle_lock_difficulty(
                    server,
                    player,
                    &SLockDifficulty::read(&mut payload, &version)?,
                );
            }
            id if id == SChangeDifficulty::to_id(version) => {
                self.handle_change_difficulty(
                    server,
                    player,
                    &SChangeDifficulty::read(&mut payload, &version)?,
                );
            }
            id if id == SSetBeacon::to_id(version) => {
                self.handle_set_beacon(player, &SSetBeacon::read(&mut payload, &version)?);
            }
            id if id == SContainerSlotStateChanged::to_id(version) => {
                self.handle_container_slot_state_changed(
                    player,
                    &SContainerSlotStateChanged::read(&mut payload, &version)?,
                );
            }
            id if id == SSpectateEntity::to_id(version) => {
                self.handle_spectate_entity(
                    player,
                    &SSpectateEntity::read(&mut payload, &version)?,
                );
            }
            id if id == SSetCommandMinecart::to_id(version) => {
                self.handle_set_command_minecart(
                    player,
                    &SSetCommandMinecart::read(&mut payload, &version)?,
                );
            }
            id if id == SSetStructureBlock::to_id(version) => {
                self.handle_set_structure_block(
                    player,
                    &SSetStructureBlock::read(&mut payload, &version)?,
                );
            }
            id if id == SSetGameRule::to_id(version) => {
                self.handle_set_game_rule(player, &SSetGameRule::read(&mut payload, &version)?);
            }
            id if id == SBlockEntityTagQuery::to_id(version) => {
                self.handle_block_entity_tag_query(
                    player,
                    &SBlockEntityTagQuery::read(&mut payload, &version)?,
                );
            }
            id if id == SEntityTagQuery::to_id(version) => {
                self.handle_entity_tag_query(
                    player,
                    &SEntityTagQuery::read(&mut payload, &version)?,
                );
            }
            id if id == SConfigurationAcknowledged::to_id(version) => {
                self.handle_configuration_acknowledged(player);
            }
            _ => {
                warn!("Failed to handle player packet id {}", packet_id);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::data::VanillaData;
    use crate::entity::EntityBase;
    use crate::plugin::{BoxFuture, EventHandler, EventPriority};
    use crate::world::World;
    use sculith_config::{AdvancedConfiguration, BasicConfiguration, TelemetryConfig};
    use sculith_data::dimension::Dimension;
    use sculith_protocol::java::client::play::{CEntityVelocity, CUpdateEntityPos, CUpdateTime};
    use sculith_util::GameMode;
    use sculith_util::math::vector3::Vector3;
    use sculith_world::cylindrical_chunk_iterator::Cylindrical;
    use std::num::NonZeroU8;
    use std::sync::{Mutex, PoisonError};

    mod sent_events;

    struct ObservePacket<F>(F);

    impl<F> EventHandler<PacketSentEvent> for ObservePacket<F>
    where
        F: Fn(&Arc<Server>, &mut PacketSentEvent) + Send + Sync + 'static,
    {
        fn handle_blocking<'a>(
            &'a self,
            server: &'a Arc<Server>,
            event: &'a mut PacketSentEvent,
        ) -> BoxFuture<'a, ()> {
            Box::pin(async move {
                (self.0)(server, event);
            })
        }
    }

    async fn packet_test_server(
        folder: &tempfile::TempDir,
    ) -> Result<Arc<Server>, Box<dyn std::error::Error>> {
        let basic = BasicConfiguration {
            default_level_name: folder.path().join("world").to_string_lossy().into_owned(),
            packs_directory: folder.path().join("packs"),
            allow_nether: false,
            allow_end: false,
            ..Default::default()
        };
        let mut advanced = AdvancedConfiguration::default();
        advanced.world.generator = sculith_config::world::WorldPreset::Flat;
        advanced.networking.bedrock.online_mode = false;
        Ok(Server::new(
            basic,
            advanced,
            TelemetryConfig::default(),
            VanillaData::default(),
            Vec::new(),
        )
        .await?)
    }

    fn packet_test_viewer(
        server: &Arc<Server>,
        world: &Arc<World>,
        id: u64,
    ) -> Result<(Arc<Player>, UnboundedReceiver<OutgoingPacket>), Box<dyn std::error::Error>> {
        let pending = PendingConnection::from_transport(
            Box::new(tokio::io::empty()),
            Box::new(tokio::io::sink()),
            SocketAddr::from(([127, 0, 0, 1], 0)),
            id,
            PacketRateLimiter::new(false, 0.0, 0.0),
            Arc::downgrade(server),
        );
        pending.connection_state.store(ConnectionState::Play);
        pending.version.store(CURRENT_MC_VERSION);
        let profile = GameProfile {
            id: uuid::Uuid::new_v4(),
            name: format!("Viewer{id}"),
            properties: ArcCell::default(),
            profile_actions: None,
        };
        let config = PlayerConfig::default();
        let mut client = JavaClient::from_pending(pending, profile.clone(), config.clone());
        let outgoing = client
            .outgoing_packet_queue_recv
            .take()
            .ok_or("Java packet queue missing")?;
        let viewer = Arc::new(Player::new(
            Arc::new(ClientPlatform::Java(client)),
            profile,
            config,
            world,
            GameMode::Survival,
        ));
        viewer.watched_section.store(Cylindrical::new(
            Vector2::new(0, 0),
            NonZeroU8::new(4).ok_or("invalid view distance")?,
        ));
        Ok((viewer, outgoing))
    }

    fn packet_test_frames(queue: &mut UnboundedReceiver<OutgoingPacket>) -> Vec<Bytes> {
        let mut frames = Vec::new();
        while let Ok(packet) = queue.try_recv() {
            match packet {
                OutgoingPacket::Data { data, .. } => frames.push(data),
                OutgoingPacket::Shared(batch) => frames.extend(batch.iter().cloned()),
                OutgoingPacket::Flush => {}
            }
        }
        frames
    }

    /// The frames that left for the client, once plugins have seen them all.
    async fn sent_frames(
        viewer: &Player,
        queue: &mut UnboundedReceiver<OutgoingPacket>,
    ) -> Vec<Bytes> {
        viewer.client.packets_seen().await;
        packet_test_frames(queue)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cancelled_java_map_retries_pixels_before_sending_cursor_only()
    -> Result<(), Box<dyn std::error::Error>> {
        use sculith_data::{data_component_impl::MapIdImpl, item::Item, item_stack::ItemStack};
        use sculith_protocol::java::client::play::CMapItemData;
        use std::sync::atomic::{AtomicBool, Ordering};

        let folder = tempfile::tempdir()?;
        crate::content::install_for_test(&folder)?;
        let server = packet_test_server(&folder).await?;
        let world = server.get_world_from_dimension(&Dimension::OVERWORLD);
        let (viewer, mut queue) = packet_test_viewer(&server, &world, 1)?;
        let client = viewer.client.java().ok_or("missing Java viewer")?;
        client.set_player(viewer.clone());
        let _ = server
            .map_manager
            .create_world_map(0, &world, 4096, 4096, 1);
        let mut stack = ItemStack::new(1, &Item::BURIED_TREASURE_MAP);
        stack.set_data_component(MapIdImpl { id: 0 });
        viewer.inventory().set_selected_slot(0);
        viewer.inventory().set_slot(0, stack);
        drop(packet_test_frames(&mut queue));

        let packet_id = CMapItemData::to_id(CURRENT_MC_VERSION);
        let cancelled = Arc::new(AtomicBool::new(false));
        let first = cancelled.clone();
        server.plugin_manager.register(
            Arc::new(ObservePacket(
                move |_: &Arc<Server>, event: &mut PacketSentEvent| {
                    if event.packet_id == packet_id && !first.swap(true, Ordering::Relaxed) {
                        event.cancelled = true;
                    }
                },
            )),
            EventPriority::Normal,
            true,
        );
        let mut sent = Vec::new();
        for tick in [1, 2, 3, 10] {
            viewer.tick_counter.store(tick, Ordering::Relaxed);
            viewer.tick_maps(&server);
            let lengths = sent_frames(&viewer, &mut queue)
                .await
                .into_iter()
                .filter(|data| data.first().copied().map(i32::from) == Some(packet_id))
                .map(|data| data.len())
                .collect::<Vec<_>>();
            sent.push(lengths);
        }
        assert!(cancelled.load(Ordering::Relaxed));
        assert!(sent[0].is_empty());
        assert!(matches!(sent[1].as_slice(), [len] if *len > 128 * 128));
        assert!(sent[2].is_empty());
        assert!(matches!(sent[3].as_slice(), [len] if *len < 128 * 128));

        client.clear_player();
        server.shutdown().await;
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn java_plugin_outline_and_broadcast_keep_each_viewers_packet_id_and_hooks()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::entity::player::JavaPlayer;
        use sculith_protocol::java::client::play::CSetEntityMetadata;
        use sculith_util::version::JavaMinecraftVersion::{V_26_3, V_26_4, V_26_4_1};

        let folder = tempfile::tempdir()?;
        let server = packet_test_server(&folder).await?;
        let world = server.get_world_from_dimension(&Dimension::OVERWORLD);
        let mut viewers = [
            (packet_test_viewer(&server, &world, 1)?, V_26_3, 0x65u8),
            (packet_test_viewer(&server, &world, 2)?, V_26_4, 0x66),
            (packet_test_viewer(&server, &world, 3)?, V_26_4_1, 0x66),
        ];
        let mut players = Vec::new();
        let glow = CSetEntityMetadata::new(VarInt(300), Box::new([0, 0, 0x40, 0xff]));
        for ((viewer, queue), version, _) in &mut viewers {
            let client = viewer.client.java().ok_or("missing Java viewer")?;
            client.set_player(viewer.clone());
            client.version.store(*version);
            players.push(viewer.clone());
            drop(packet_test_frames(queue));
            JavaPlayer(viewer).send_packet(&glow).await;
        }

        let edited = players[1].gameprofile.id;
        let cancelled = players[2].gameprofile.id;
        world.players.store(Arc::new(players));
        // These two share the same encoded broadcast. An edit for one recipient
        // must not reach the next one or skip their cancellation callback.
        server.plugin_manager.register(
            Arc::new(ObservePacket(
                move |_: &Arc<Server>, event: &mut PacketSentEvent| {
                    if event.player.gameprofile.id == edited {
                        event.payload = Bytes::from_static(&[0xac, 2, 0, 0, 0x48, 0xff]);
                    } else if event.player.gameprofile.id == cancelled {
                        event.cancelled = true;
                    }
                },
            )),
            EventPriority::Normal,
            true,
        );
        server.broadcast_packet_all(&glow);

        for ((viewer, queue), version, id) in &mut viewers {
            let mut expected = vec![Bytes::from(vec![*id, 0xac, 2, 0, 0, 0x40, 0xff])];
            if viewer.gameprofile.id != cancelled {
                let flags = if viewer.gameprofile.id == edited {
                    0x48
                } else {
                    0x40
                };
                expected.push(Bytes::from(vec![*id, 0xac, 2, 0, 0, flags, 0xff]));
            }
            assert_eq!(sent_frames(viewer, queue).await, expected, "{version:?}");
            viewer
                .client
                .java()
                .ok_or("missing Java viewer")?
                .clear_player();
        }
        world.players.store(Arc::new(Vec::new()));
        server.shutdown().await;
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn item_replace_targets_player_inventory_without_writing_crafting_or_hotbar_ghosts()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::command::CommandSender;
        use sculith_data::item::Item;
        use sculith_protocol::codec::item_stack_seralizer::ItemStackSerializer;
        use sculith_protocol::java::client::play::{CSetContainerSlot, CSetPlayerInventory};
        use sculith_util::version::JavaMinecraftVersion::{V_26_3, V_26_4};

        let folder = tempfile::tempdir()?;
        let server = packet_test_server(&folder).await?;
        let world = server.get_world_from_dimension(&Dimension::OVERWORLD);
        // The selector targets both versions at once. Resolve the main hand
        // on the target instead of reusing the first player's selected slot.
        let mut viewers = [
            (packet_test_viewer(&server, &world, 1)?, V_26_3, 0u8),
            (packet_test_viewer(&server, &world, 2)?, V_26_4, 4u8),
        ];
        let mut players = Vec::new();
        for ((player, _), version, selected) in &viewers {
            let client = player.client.java().ok_or("missing Java viewer")?;
            client.set_player(player.clone());
            client.version.store(*version);
            player.inventory().set_selected_slot(*selected);
            players.push(player.clone());
        }
        world.players.store(Arc::new(players));
        let dispatcher = server.command_dispatcher.load_full();
        let console = CommandSender::Console.into_source(&server);
        for (target, fixed) in [
            ("weapon.mainhand", None),
            ("weapon.offhand", Some(40)),
            ("armor.feet", Some(36)),
            ("armor.legs", Some(37)),
            ("armor.chest", Some(38)),
            ("armor.head", Some(39)),
            ("hotbar.8", Some(8)),
            ("inventory.0", Some(9)),
        ] {
            for ((player, queue), _, selected) in &mut viewers {
                let slot = fixed.unwrap_or(usize::from(*selected));
                assert!(player.inventory().get_slot(slot).is_empty(), "{target}");
                drop(packet_test_frames(queue));
            }
            let command = format!("item replace entity @a {target} with minecraft:glass");
            dispatcher
                .execute_input(&command, &console)
                .map_err(|e| e.message.get_text())?;
            for ((player, queue), version, selected) in &mut viewers {
                let slot = fixed.unwrap_or(usize::from(*selected));
                let client = player.client.java().ok_or("missing Java viewer")?;
                let item = player.inventory().get_slot(slot);
                assert_eq!(item.item.id, Item::GLASS.id, "{version:?} {target}");
                assert_eq!(item.item_count, 1);
                if fixed.is_none() {
                    assert!(
                        player
                            .inventory()
                            .get_slot(usize::from(4 - *selected))
                            .is_empty()
                    );
                }
                let stack = ItemStackSerializer::from(item);
                let direct = client
                    .serialize_packet(&CSetPlayerInventory::new((slot as i32).into(), &stack))?;
                let frames = packet_test_frames(queue);
                // Slots 9..35 happen to agree between both numbering schemes.
                if !(9..36).contains(&slot) {
                    let wrong = client.serialize_packet(&CSetContainerSlot::new(
                        0,
                        0,
                        slot as i16,
                        &stack,
                    ))?;
                    assert!(
                        !frames.contains(&wrong),
                        "{version:?} {target} leaked a raw inventory index into window 0"
                    );
                }
                assert!(
                    frames.contains(&direct),
                    "{version:?} {target} missing direct update"
                );
            }
        }
        for ((player, _), _, _) in &viewers {
            player
                .client
                .java()
                .ok_or("missing Java viewer")?
                .clear_player();
        }
        world.players.store(Arc::new(Vec::new()));
        server.shutdown().await;
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn replacing_a_java_recipe_update_does_not_confirm_the_original()
    -> Result<(), Box<dyn std::error::Error>> {
        use sculith_data::packet::clientbound::play::{RECIPE_BOOK_ADD, RECIPE_BOOK_REMOVE};

        let folder = tempfile::tempdir()?;
        let server = packet_test_server(&folder).await?;
        let world = server.get_world_from_dimension(&Dimension::OVERWORLD);
        let (viewer, mut queue) = packet_test_viewer(&server, &world, 1)?;
        let client = viewer.client.java().ok_or("missing Java client")?;
        client.set_player(viewer.clone());
        drop(packet_test_frames(&mut queue));
        let add = RECIPE_BOOK_ADD.to_id(CURRENT_MC_VERSION);
        let remove = RECIPE_BOOK_REMOVE.to_id(CURRENT_MC_VERSION);
        let book = frame_packet(add, &[0, 1]).ok_or("book frame")?;
        let changed = frame_packet(remove, &[0]).ok_or("replacement frame")?;
        assert!(client.try_enqueue_recipe_book(book.clone()));
        server.plugin_manager.register(
            Arc::new(ObservePacket(
                move |_: &Arc<Server>, event: &mut PacketSentEvent| {
                    if event.packet_id == add {
                        event.packet_id = remove;
                        event.payload = Bytes::from_static(&[0]);
                    }
                },
            )),
            EventPriority::Normal,
            true,
        );
        assert!(!client.try_enqueue_recipe_book(book.clone()));
        assert_eq!(packet_test_frames(&mut queue), vec![book, changed]);
        client.clear_player();
        server.shutdown().await;
        Ok(())
    }

    async fn center_chunk_frames(
        observe: impl Fn(&Arc<Server>, &mut PacketSentEvent) + Send + Sync + 'static,
        fail_writer: bool,
    ) -> Result<(ChunkSendOutcome, Vec<Bytes>, bool), Box<dyn std::error::Error>> {
        let folder = tempfile::tempdir()?;
        let server = packet_test_server(&folder).await?;
        let world = server.get_world_from_dimension(&Dimension::OVERWORLD);
        let (viewer, mut queue) = packet_test_viewer(&server, &world, 1)?;
        let client = viewer.client.java().ok_or("missing Java client")?;
        client.set_player(viewer.clone());
        drop(packet_test_frames(&mut queue));
        server.plugin_manager.register(
            Arc::new(ObservePacket(observe)),
            EventPriority::Normal,
            true,
        );
        let chunks = [sculith_world::chunk::ChunkData::empty_sync(-1, 3)];
        let delivery = client.send_chunks(&chunks);
        tokio::pin!(delivery);
        let mut frames = Vec::new();
        let result = loop {
            tokio::select! {
                outcome = &mut delivery => break outcome,
                message = queue.recv() => {
                    let Some(OutgoingPacket::Data {data, completion}) = message else {
                        return Err("missing individual Java frame".into());
                    };
                    let id = data.as_ref().get_var_int()?.0;
                    if fail_writer && id == CChunkData::to_id(CURRENT_MC_VERSION) {
                        drop(completion);
                        continue;
                    }
                    frames.push(data);
                    if let Some(outgoing::Completion::Framed(sent)) = completion {
                        let _ = sent.send(());
                    }
                }
            }
        };
        frames.extend(packet_test_frames(&mut queue));
        let closed = client.is_closed();
        client.clear_player();
        server.shutdown().await;
        Ok((result, frames, closed))
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cancelled_center_batch_start_suppresses_its_data_and_end()
    -> Result<(), Box<dyn std::error::Error>> {
        let (outcome, frames, closed) = center_chunk_frames(
            |_, event| {
                if event.packet_id == CChunkBatchStart::to_id(CURRENT_MC_VERSION) {
                    event.cancelled = true;
                }
            },
            false,
        )
        .await?;
        assert!(outcome.sent.is_empty());
        assert!(frames.is_empty());
        assert!(!closed);
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn center_chunk_callback_can_invalidate_the_world_before_enqueue()
    -> Result<(), Box<dyn std::error::Error>> {
        let (outcome, frames, closed) = center_chunk_frames(
            |_, event| {
                if event.packet_id == CChunkData::to_id(CURRENT_MC_VERSION) {
                    event
                        .player
                        .chunk_send_epoch
                        .fetch_add(1, Ordering::Relaxed);
                }
            },
            false,
        )
        .await?;
        assert!(outcome.sent.is_empty());
        assert_eq!(
            frames,
            [
                JavaClient::serialize_packet_for_version(&CChunkBatchStart, CURRENT_MC_VERSION)?,
                JavaClient::serialize_packet_for_version(
                    &CChunkBatchEnd::new(0),
                    CURRENT_MC_VERSION
                )?,
            ]
        );
        assert!(!closed);
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn failed_center_chunk_write_never_counts_as_delivery()
    -> Result<(), Box<dyn std::error::Error>> {
        let (outcome, frames, closed) = center_chunk_frames(|_, _| {}, true).await?;
        assert!(closed);
        assert!(outcome.sent.is_empty());
        assert_eq!(frames.len(), 1);
        Ok(())
    }

    fn check_player_equipment(
        frames: &[Bytes],
        version: JavaMinecraftVersion,
        subject: &Player,
        expected: &[(i8, u16, u8)],
    ) -> Result<(), Box<dyn std::error::Error>> {
        use sculith_protocol::java::client::play::CSetEquipment;

        let mut packets = 0;
        for frame in frames {
            let mut payload = frame.as_ref();
            if payload.get_var_int()?.0 != CSetEquipment::to_id(version) {
                continue;
            }
            let packet = CSetEquipment::read(&mut payload, &version)?;
            assert!(payload.is_empty());
            assert_eq!(packet.entity_id.0, subject.entity_id());
            let mut slots: Vec<_> = packet
                .equipment
                .iter()
                .map(|(slot, stack)| (*slot, stack.0.item.id, stack.0.item_count))
                .collect();
            slots.sort_unstable();
            assert_eq!(slots, expected, "{version:?} equipment");
            packets += 1;
        }
        assert_eq!(packets, 1, "{version:?} equipment packets");
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn java_player_pairing_sends_the_selected_hand_once_after_item_replace()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::command::CommandSender;
        use sculith_data::{data_component_impl::EquipmentSlot, item::Item, item_stack::ItemStack};
        use sculith_util::version::JavaMinecraftVersion::{V_26_3, V_26_4};

        let folder = tempfile::tempdir()?;
        let server = packet_test_server(&folder).await?;
        let world = server.get_world_from_dimension(&Dimension::OVERWORLD);
        let (viewer, mut queue) = packet_test_viewer(&server, &world, 1)?;
        let (subject, _other) = packet_test_viewer(&server, &world, 2)?;
        let client = viewer.client.java().ok_or("missing Java viewer")?;
        client.set_player(viewer.clone());
        viewer.initial_spawn_complete.store(true, Ordering::Release);
        viewer.set_client_loaded(true);
        let near = Vector3::new(8.5, 64.0, 8.5);
        viewer.get_entity().set_pos(near);
        viewer
            .chunk_sender
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .mark_sent_out_of_band(Vector2::new(0, 0));
        subject.get_entity().set_pos(Vector3::new(10.5, 64.0, 8.5));
        let inventory = subject.inventory();
        inventory.set_selected_slot(4);
        inventory.set_slot(4, ItemStack::new(1, &Item::STONE));
        inventory.set_slot(40, ItemStack::new(1, &Item::STICK));
        inventory.set_slot(39, ItemStack::new(1, &Item::DIAMOND_HELMET));
        // Loading player data also stores the original selected stack in entity equipment.
        let restored = inventory.held_item();
        inventory
            .entity_equipment
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .put(&EquipmentSlot::MAIN_HAND, restored);
        world
            .players
            .store(Arc::new(vec![viewer.clone(), subject.clone()]));
        drop(packet_test_frames(&mut queue));
        assert!(world.commit_initial_player(&subject));
        let initial = packet_test_frames(&mut queue);
        let tracker = world
            .entity_tracker
            .get_tracked_entity(subject.entity_id())
            .ok_or("missing tracked player")?;
        assert!(tracker.is_seen_by(&viewer.gameprofile.id));
        server
            .command_dispatcher
            .load_full()
            .execute_input(
                "item replace entity Viewer2 weapon.mainhand with minecraft:glass 3",
                &CommandSender::Console.into_source(&server),
            )
            .map_err(|e| e.message.get_text())?;
        assert_eq!(inventory.get_slot(4).item.id, Item::GLASS.id);
        let held = (0, Item::GLASS.id, 3);
        let off = (1, Item::STICK.id, 1);
        let helmet = (5, Item::DIAMOND_HELMET.id, 1);
        check_player_equipment(
            &packet_test_frames(&mut queue),
            CURRENT_MC_VERSION,
            &subject,
            &[held],
        )?;

        for (version, selected) in [(V_26_3, 4), (V_26_4, 4), (V_26_4, 5)] {
            client.version.store(version);
            viewer.get_entity().set_pos(Vector3::new(4096.5, 64.0, 8.5));
            tracker.update_player(&viewer, &world);
            assert!(!tracker.is_seen_by(&viewer.gameprofile.id));
            inventory.set_selected_slot(selected);
            viewer.get_entity().set_pos(near);
            tracker.update_player(&viewer, &world);
            assert!(tracker.is_seen_by(&viewer.gameprofile.id));
            let expected = [held, off, helmet];
            let start = usize::from(selected != 4);
            check_player_equipment(
                &packet_test_frames(&mut queue),
                version,
                &subject,
                &expected[start..],
            )?;
        }
        check_player_equipment(
            &initial,
            CURRENT_MC_VERSION,
            &subject,
            &[(0, Item::STONE.id, 1), off, helmet],
        )?;
        client.clear_player();
        world.players.store(Arc::default());
        server.shutdown().await;
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn distant_join_lists_player_and_delays_skin_layers_until_pairing()
    -> Result<(), Box<dyn std::error::Error>> {
        use sculith_data::packet::clientbound::play::{
            ADD_ENTITY, PLAYER_INFO_UPDATE, SET_ENTITY_DATA,
        };

        let folder = tempfile::tempdir()?;
        let server = packet_test_server(&folder).await?;
        let world = server.get_world_from_dimension(&Dimension::OVERWORLD);
        let (viewer, mut queue) = packet_test_viewer(&server, &world, 1)?;
        let (joining, _other) = packet_test_viewer(&server, &world, 2)?;
        viewer.initial_spawn_complete.store(true, Ordering::Release);
        viewer.set_client_loaded(true);
        viewer.get_entity().set_pos(Vector3::new(8.5, 64.0, 8.5));
        joining.get_entity().set_pos(Vector3::new(520.5, 64.0, 8.5));
        world
            .players
            .store(Arc::new(vec![viewer.clone(), joining.clone()]));
        let mut ids = || {
            packet_test_frames(&mut queue)
                .iter()
                .map(|frame| VarInt::decode(&mut frame.as_ref()).map(|id| id.0))
                .collect::<Result<Vec<_>, _>>()
        };
        assert!(world.commit_initial_player(&joining));
        let initial = ids()?;
        assert!(initial.contains(&PLAYER_INFO_UPDATE.to_id(CURRENT_MC_VERSION)));
        assert!(!initial.contains(&ADD_ENTITY.to_id(CURRENT_MC_VERSION)));
        assert!(!initial.contains(&SET_ENTITY_DATA.to_id(CURRENT_MC_VERSION)));

        viewer
            .chunk_sender
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .mark_sent_out_of_band(Vector2::new(0, 0));
        joining.get_entity().set_pos(Vector3::new(10.5, 64.0, 8.5));
        world
            .entity_tracker
            .get_tracked_entity(joining.entity_id())
            .ok_or("missing tracked player")?
            .update_player(&viewer, &world);
        let paired = ids()?;
        let spawn = paired
            .iter()
            .position(|&id| id == ADD_ENTITY.to_id(CURRENT_MC_VERSION))
            .ok_or("missing player spawn")?;
        assert!(paired[spawn + 1..].contains(&SET_ENTITY_DATA.to_id(CURRENT_MC_VERSION)));
        world.level.shutdown().await;
        server.stop();
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn shared_moves_honor_new_handlers_without_dropping_the_followup()
    -> Result<(), Box<dyn std::error::Error>> {
        let folder = tempfile::tempdir()?;
        let server = packet_test_server(&folder).await?;
        let world = server.get_world_from_dimension(&Dimension::OVERWORLD);
        let (player, mut queue) = packet_test_viewer(&server, &world, 1)?;
        let client = player.client.java().ok_or("missing viewer")?;
        client.set_player(player.clone());
        let hint = PacketObserverHint::capture(&world.server).ok_or("missing server")?;
        let movement = CUpdateEntityPos::new(VarInt(77), Vector3::new(3, -2, 1), true);
        let velocity = CEntityVelocity::new(VarInt(77), Vector3::new(0.25, 0.125, 0.0));
        let frames = [
            JavaClient::serialize_packet_for_version(&movement, CURRENT_MC_VERSION)?,
            JavaClient::serialize_packet_for_version(&velocity, CURRENT_MC_VERSION)?,
        ];
        let pair = SharedJavaPackets::from(frames.clone());
        drop(packet_test_frames(&mut queue));
        assert!(client.try_enqueue_shared_with_observer_hint(&pair, Some(&hint)));
        assert_eq!(queue.len(), 1);
        assert_eq!(packet_test_frames(&mut queue), frames);

        server.plugin_manager.register(
            Arc::new(ObservePacket(
                |_: &Arc<Server>, event: &mut PacketSentEvent| {
                    if event.packet_id == CUpdateEntityPos::to_id(CURRENT_MC_VERSION) {
                        event.cancelled = true;
                    }
                },
            )),
            EventPriority::Normal,
            true,
        );
        client.try_enqueue_shared_with_observer_hint(&pair, Some(&hint));
        assert_eq!(sent_frames(&player, &mut queue).await, frames[1..]);
        client.clear_player();
        server.shutdown().await;
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn shared_actor_packets_reserve_and_enqueue_as_one_unit()
    -> Result<(), Box<dyn std::error::Error>> {
        let folder = tempfile::tempdir()?;
        let server = packet_test_server(&folder).await?;
        let world = server.get_world_from_dimension(&Dimension::OVERWORLD);
        let (player, mut queue) = packet_test_viewer(&server, &world, 1)?;
        let client = player.client.java().ok_or("missing viewer")?;
        drop(packet_test_frames(&mut queue));
        let before = client.pending_bytes.load(Ordering::Relaxed);
        let frames = vec![Bytes::from_static(&[1, 2]), Bytes::from_static(&[3])];
        let batch = SharedJavaPackets::from(frames.clone());
        assert!(client.try_enqueue_shared_packets(&batch));
        assert_eq!(queue.len(), 1);
        assert_eq!(client.pending_bytes.load(Ordering::Relaxed), before + 3);
        assert_eq!(packet_test_frames(&mut queue), frames);

        // A closed writer must release only the new reservation.
        drop(queue);
        assert!(!client.try_enqueue_shared_packets(&batch));
        assert_eq!(client.pending_bytes.load(Ordering::Relaxed), before + 3);
        assert!(client.is_closed());
        server.shutdown().await;
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn grouped_arrow_frames_match_native_java_versions_across_a_closed_writer()
    -> Result<(), Box<dyn std::error::Error>> {
        use sculith_data::entity::EntityType;
        use sculith_util::version::JavaMinecraftVersion::{V_26_3, V_26_4, V_26_4_1};

        let folder = tempfile::tempdir()?;
        let server = packet_test_server(&folder).await?;
        let world = server.get_world_from_dimension(&Dimension::OVERWORLD);
        let position = Vector3::new(10.5, 100.0, 10.5);
        let mut viewers = Vec::new();
        for id in 1..=16 {
            let (viewer, mut queue) = packet_test_viewer(&server, &world, id)?;
            let client = viewer.client.java().ok_or("missing viewer")?;
            client.set_player(viewer.clone());
            client.version.store(match id % 3 {
                0 => V_26_4_1,
                1 => V_26_3,
                _ => V_26_4,
            });
            viewer.initial_spawn_complete.store(true, Ordering::Relaxed);
            viewer.set_client_loaded(true);
            viewer.get_entity().set_pos(position);
            viewer
                .chunk_sender
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .mark_sent_out_of_band(Vector2::new(0, 0));
            drop(packet_test_frames(&mut queue));
            let pending = client.pending_bytes.load(Ordering::Relaxed);
            viewers.push((viewer, queue, pending));
        }
        world.players.store(Arc::new(
            viewers.iter().map(|(p, _, _)| p.clone()).collect(),
        ));
        // Fail an enqueue after both formats have been shared. Only the remaining
        // viewers should need ordinary pairing, and none should see a partial group.
        let blocked = viewers.len() / 2;
        viewers[blocked].1.close();
        let start = world.entities.load().len();
        world
            .try_spawn_arrow_group(&server, 3, || {
                let actor = crate::entity::r#type::from_type(
                    &EntityType::ARROW,
                    position,
                    &world,
                    uuid::Uuid::new_v4(),
                );
                actor.get_entity().set_has_no_gravity(true);
                actor
            })
            .ok_or("arrow group was not used")?;
        let actors = world.entities.load_full();
        assert_eq!(actors.len(), start + 3);
        let mut shared = JavaByVersion::<Option<Arc<[Bytes]>>>::default();
        for (i, (viewer, mut queue, pending)) in viewers.into_iter().enumerate() {
            let client = viewer.client.java().ok_or("missing viewer")?;
            let reserved = client.pending_bytes.load(Ordering::Relaxed) - pending;
            if i == blocked {
                assert!(client.is_closed());
                assert!(queue.is_empty());
                assert_eq!(reserved, 0);
                client.clear_player();
                continue;
            }
            let actual = if i < blocked {
                assert_eq!(queue.len(), 1);
                let OutgoingPacket::Shared(frames) = queue.try_recv()? else {
                    return Err("expected one shared arrow group".into());
                };
                let cache = shared.get_mut(client.version.load());
                assert!(Arc::ptr_eq(
                    cache.get_or_insert_with(|| frames.clone()),
                    &frames
                ));
                frames.to_vec()
            } else {
                packet_test_frames(&mut queue)
            };
            assert_eq!(reserved, actual.iter().map(Bytes::len).sum::<usize>());
            for actor in &actors[start..] {
                let tracker = world
                    .entity_tracker
                    .get_tracked_entity(actor.get_entity().entity_id)
                    .ok_or("missing tracker")?;
                assert!(tracker.is_seen_by(&viewer.gameprofile.id));
                tracker.add_pairing(&viewer);
            }
            assert_eq!(actual, packet_test_frames(&mut queue));
            client.clear_player();
        }
        world.players.store(Arc::default());
        server.shutdown().await;
        Ok(())
    }

    #[test]
    fn initial_actor_group_keeps_metadata_adjacent_and_rejects_missing_frames()
    -> Result<(), Box<dyn std::error::Error>> {
        let first = [Bytes::from_static(&[1]), Bytes::from_static(&[2, 3])];
        let next = Bytes::from_static(&[4]);
        let mut group = JavaPacketGroup::Frames(Vec::with_capacity(3));
        group.append(|frames| {
            frames.extend_from_slice(&first);
            Some(())
        });
        group.append(|frames| {
            frames.push(next.clone());
            Some(())
        });
        let expected = SharedJavaPackets::from([first[0].clone(), first[1].clone(), next.clone()]);
        let all = group.shared().ok_or("missing group")?;
        assert_eq!(all.byte_len, 4);
        assert_eq!(all, &expected);

        // The second actor wrote its spawn but failed to encode metadata.
        // Neither the prefix nor a later successful actor may reach the queue.
        let mut incomplete = JavaPacketGroup::Frames(Vec::with_capacity(4));
        incomplete.append(|frames| {
            frames.extend(first);
            Some(())
        });
        incomplete.append(|frames| {
            frames.push(next);
            None
        });
        incomplete.append(|frames| {
            frames.push(Bytes::from_static(&[5]));
            Some(())
        });
        assert!(incomplete.shared().is_none());
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[expect(
        clippy::too_many_lines,
        reason = "This covers registration, world changes, server expiry and packet order."
    )]
    async fn chunk_broadcast_rechecks_packet_observers_for_each_viewer()
    -> Result<(), Box<dyn std::error::Error>> {
        let first_folder = tempfile::tempdir()?;
        let second_folder = tempfile::tempdir()?;
        let first_server = packet_test_server(&first_folder).await?;
        let second_server = packet_test_server(&second_folder).await?;
        let first_world = first_server.get_world_from_dimension(&Dimension::OVERWORLD);
        let second_world = second_server.get_world_from_dimension(&Dimension::OVERWORLD);
        let (first, mut first_queue) = packet_test_viewer(&first_server, &first_world, 1)?;
        let (later, mut later_queue) = packet_test_viewer(&first_server, &first_world, 2)?;
        let first_client = first.client.java().ok_or("expected a Java viewer")?;
        let later_client = later.client.java().ok_or("expected a Java viewer")?;

        let movement = CUpdateEntityPos::new(VarInt(77), Vector3::new(3, -2, 1), true);
        let movement_data =
            JavaClient::serialize_packet_for_version(&movement, CURRENT_MC_VERSION)?;
        let velocity = CEntityVelocity::new(VarInt(77), Vector3::new(0.25, 0.125, 0.0));
        let velocity_data =
            JavaClient::serialize_packet_for_version(&velocity, CURRENT_MC_VERSION)?;
        let mut payload = velocity_data.as_ref();
        let velocity_id = payload.get_var_int()?.0;
        let extra = (
            velocity_id,
            velocity_data.slice(velocity_data.len() - payload.len()..),
        );
        let movement_id = CUpdateEntityPos::to_id(CURRENT_MC_VERSION);
        let first_owner = Arc::as_ptr(&first_server).addr();
        let second_owner = Arc::as_ptr(&second_server).addr();
        let hint = PacketObserverHint::capture(&first_world.server).ok_or("missing server")?;
        assert_eq!(hint.has_packet_observers(&first_world.server), Some(false));
        assert_eq!(hint.has_packet_observers(&second_world.server), None);

        let seen = Arc::new(Mutex::new(Vec::new()));
        let record_packet = |server: &Arc<Server>, event: &PacketSentEvent| {
            (
                Arc::as_ptr(server).addr(),
                event.player.gameprofile.id,
                event.packet_id,
            )
        };
        let destination_observer = Arc::new(ObservePacket({
            let seen = seen.clone();
            let extra = extra.clone();
            move |server: &Arc<Server>, event: &mut PacketSentEvent| {
                seen.lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push(record_packet(server, event));
                event.cancelled = true;
                event.extra_packets.push(extra.clone());
            }
        }));
        first_server.plugin_manager.register(
            Arc::new(ObservePacket({
                let seen = seen.clone();
                let later = later.clone();
                let destination = second_world;
                move |server: &Arc<Server>, event: &mut PacketSentEvent| {
                    seen.lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .push(record_packet(server, event));
                    if event.packet_id == movement_id {
                        later.get_entity().set_world(destination.clone());
                        if let Some(server) = destination.server.upgrade() {
                            server.plugin_manager.register(
                                destination_observer.clone(),
                                EventPriority::Normal,
                                true,
                            );
                        }
                        event.extra_packets.push(extra.clone());
                    }
                }
            })),
            EventPriority::Normal,
            true,
        );
        first_client.set_player(first.clone());
        later_client.set_player(later.clone());
        drop(packet_test_frames(&mut first_queue));
        drop(packet_test_frames(&mut later_queue));

        assert_eq!(hint.has_packet_observers(&first_world.server), Some(true));
        assert!(!first_client.can_share_broadcast(Some(&hint)));
        let after_registration = first_client.sent_event_target(&velocity_data, true, Some(&hint));
        let observed = after_registration.is_some();
        drop(after_registration);
        // The callback for the first viewer moves the other one to another server.
        first_world.players.store(Arc::new(vec![first.clone()]));
        first_world.broadcast_to_chunk(Vector2::new(0, 0), &movement);
        let first_packets = sent_frames(&first, &mut first_queue).await;
        first_world.players.store(Arc::new(vec![later.clone()]));
        first_world.broadcast_to_chunk(Vector2::new(0, 0), &movement);
        let later_packets = sent_frames(&later, &mut later_queue).await;
        first_world.players.store(Arc::default());
        later_client.clear_player();
        first_server.shutdown().await;
        drop(first_server);
        let server_expired = first_world.server.upgrade().is_none();
        let after_expiry = first_client.sent_event_target(&velocity_data, true, Some(&hint));
        first_client.clear_player();
        second_server.shutdown().await;

        assert!(server_expired);
        assert!(observed);
        assert!(after_expiry.is_none());
        assert_eq!(first_packets, [movement_data, velocity_data.clone()]);
        assert_eq!(later_packets, [velocity_data]);
        assert_eq!(
            *seen.lock().unwrap_or_else(PoisonError::into_inner),
            [
                (first_owner, first.gameprofile.id, movement_id),
                (second_owner, later.gameprofile.id, movement_id),
            ],
        );
        Ok(())
    }

    #[tokio::test]
    async fn coordinated_ticks_publish_the_clients_world_age()
    -> Result<(), Box<dyn std::error::Error>> {
        let folder = tempfile::tempdir()?;
        let basic = BasicConfiguration {
            default_level_name: folder.path().join("world").to_string_lossy().into_owned(),
            allow_nether: false,
            allow_end: false,
            ..Default::default()
        };
        let mut advanced = AdvancedConfiguration::default();
        advanced.world.generator = sculith_config::world::WorldPreset::Flat;
        let server = Server::new(
            basic,
            advanced,
            TelemetryConfig::default(),
            VanillaData::default(),
            Vec::new(),
        )
        .await?;
        let main = server.get_world_from_dimension(&Dimension::OVERWORLD);
        let named = server.try_create_world("copy".into(), Dimension::OVERWORLD)?;
        let mut queues = Vec::new();
        for (id, world, age) in [(1, &main, 91), (2, &named, 691)] {
            world
                .level_time
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .world_age = age;
            let pending = PendingConnection::from_transport(
                Box::new(tokio::io::empty()),
                Box::new(tokio::io::sink()),
                std::net::SocketAddr::from(([127, 0, 0, 1], 0)),
                id,
                PacketRateLimiter::new(false, 0.0, 0.0),
                Arc::downgrade(&server),
            );
            pending.connection_state.store(ConnectionState::Play);
            let profile = GameProfile {
                id: uuid::Uuid::new_v4(),
                name: format!("Clock{id}"),
                properties: ArcCell::default(),
                profile_actions: None,
            };
            let config = PlayerConfig::default();
            let mut client = JavaClient::from_pending(pending, profile.clone(), config.clone());
            queues.push(
                client
                    .outgoing_packet_queue_recv
                    .take()
                    .ok_or("Java packet queue missing")?,
            );
            let player = Arc::new(Player::new(
                Arc::new(ClientPlatform::Java(client)),
                profile,
                config,
                world,
                GameMode::Survival,
            ));
            world.players.store(Arc::new(vec![player]));
        }

        server.tick_rate_manager.set_frozen(&server, true);
        let mut updates = Vec::new();
        for stepping in [false, true] {
            if stepping {
                assert!(server.tick_rate_manager.step_game_if_paused(&server, 1));
            }
            server.tick_rate_manager.tick();
            server.tick_count.store(19, Ordering::Relaxed);
            server.tick();
            for queue in &mut queues {
                let mut clock_packets = Vec::new();
                for data in packet_test_frames(queue) {
                    let mut payload = data.as_ref();
                    if payload.get_var_int()?.0 == CUpdateTime::to_id(CURRENT_MC_VERSION) {
                        clock_packets.push((payload.get_i64_be()?, payload.get_var_int()?.0));
                    }
                }
                updates.push(clock_packets);
            }
        }
        for world in [&main, &named] {
            world.players.store(Arc::default());
        }
        server.shutdown().await;

        assert_eq!(
            updates,
            [vec![(91, 0)], vec![(691, 0)], vec![(91, 0)], vec![(691, 0)]]
        );
        Ok(())
    }
}
