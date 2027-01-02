mod horse_jump;
mod input_scope;
pub use input_scope::reading_client_input;
pub mod nethernet;
pub mod play;
pub(crate) mod recipe;
use crossbeam::queue::SegQueue;
use std::{
    collections::{HashMap, VecDeque},
    io::{Cursor, Error, Write},
    net::SocketAddr,
    sync::{
        Arc, Weak,
        atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use tracing::{debug, error, warn};

use bytes::Bytes;
use futures::FutureExt;
use sculith_config::networking::compression::CompressionInfo;
use sculith_inventory::screen_handler::ScreenHandler;
use sculith_protocol::{
    BClientPacket, PacketDecodeError, RawPacket,
    bedrock::{
        SubClient,
        client::{
            add_player::CAddPlayer,
            client_cache_miss_response::{CClientCacheMissResponse, MissingBlobData},
            disconnect::CDisconnect,
            modal_form_request::CModalFormRequest,
            network_chunk_publisher_update::CNetworkChunkPublisherUpdate,
        },
        network_stack_latency::NetworkStackLatency,
        packet_decoder::BedrockBatchDecoder,
        packet_encoder::{BedrockBatchEncoder, is_canonical_actor_removal, is_section_update},
        server::{
            actor_event::SActorEvent, actor_pick_request::SActorPickRequest, animate::SAnimate,
            block_actor_data::SBlockActorData, block_pick_request::SBlockPickRequest,
            client_cache_blob_status::SClientCacheBlobStatus,
            client_cache_status::SClientCacheStatus,
            client_movement_prediction_sync::SClientMovementPredictionSync,
            command_block_update::SCommandBlockUpdate, command_request::SCommandRequest,
            container_close::SContainerClose, cursor_item_drag::SCursorItemDrag, emote::SEmote,
            emote_list::SEmoteList, interact::SInteract,
            inventory_transaction::SInventoryTransaction, item_stack_request::SItemStackRequest,
            loading_screen::SLoadingScreen, login::SLogin, map_info_request::SMapInfoRequest,
            matchmaking_cancel::SMatchmakingCancel, mob_equipment::SMobEquipment,
            modal_form_response::SModalFormResponse,
            packet_violation_warning::SPacketViolationWarning, player_action::SPlayerAction,
            player_auth_input::SPlayerAuthInput, player_hotbar::SPlayerHotbar,
            register_audio_content::SRegisterAudioContent, request_ability::SRequestAbility,
            request_chunk_radius::SRequestChunkRadius,
            request_network_settings::SRequestNetworkSettings,
            resource_pack_chunk_request::SResourcePackChunkRequest,
            resource_pack_client_response::SResourcePackClientResponse, respawn::SRespawn,
            set_local_player_as_initialized::SSetLocalPlayerAsInitialized,
            set_player_inventory_options::SSetPlayerInventoryOptions,
            stonecutter_set_recipe::SStonecutterSetRecipe, text::SText,
        },
    },
    packet::Packet,
    serial::{PacketRead, PacketReadSlice, PacketWrite},
};
use tokio::{
    sync::mpsc::{Receiver, Sender, error::SendError},
    sync::{Mutex, RwLock, oneshot},
    task::JoinHandle,
};

use tokio_util::task::TaskTracker;

#[cfg(test)]
mod beacon_tests;
pub mod blob_cache;
mod camera;
#[cfg(test)]
mod cartography_tests;
pub(crate) mod chunk_delivery;
mod compatibility;
pub mod distant_terrain;
mod experience_pickup;
#[cfg(test)]
mod fireball_wire;
mod item_cooldown;
#[cfg(test)]
mod item_request_tests;
mod item_use;
pub mod level_chunk;
pub mod login;
mod mining;
mod outgoing_timing;
mod packet_observers;
mod packet_queue;
mod play_ingress;
#[cfg(test)]
mod plugin_sound_wire;
pub(crate) mod rejoin_respawn;
mod shared_spawns;
#[cfg(test)]
mod smithing_tests;
mod spawn_status;
mod spawn_wakes;
#[cfg(test)]
pub(crate) use play_ingress::tests::{
    mixed_block_session, mixed_content_session, mixed_session_with_java, mixed_session_with_links,
    play_input_session,
};
pub(crate) use spawn_wakes::{ActorDelivery, with_command_spawns};
pub mod versions;
#[cfg(test)]
mod warden_wire;
use self::level_chunk::CLevelChunk;
use self::nethernet::NetherNetSession;
use self::packet_queue::{PacketReceiver, PacketSender};
use crate::{
    entity::player::Player,
    net::{
        ChunkSender, DisconnectReason, MAX_PENDING_BYTES, PacketHandlerResult, PacketObserverHint,
        PacketRateLimiter, TERRAIN_QUEUE_BYTES,
        chunk_sender::{ChunkSendOutcome, DeliveryFailure, terrain_trace_start},
        decrement_pending_bytes,
        lifecycle::CloseSignal,
        sent_events::{self, SentEvents},
        try_reserve_pending_bytes,
    },
    plugin::{
        PacketType,
        api::events::world::chunk_send::ChunkSend,
        server::packet::{
            BedrockConnectionPacketReceivedEvent, BedrockConnectionPacketSentEvent, PacketSentEvent,
        },
    },
    server::{
        Server,
        player_commands::{PlayerCommandIngress, submit_inbound_player_command},
    },
    world::{
        scoreboard::{
            ScoreboardCompletion,
            bedrock_hud::{self, Hud},
            holder_completions,
        },
        ticking_area_completions,
    },
};
use sculith_protocol::{bedrock::server::login::ClientData, codec::var_uint::VarUInt};
use sculith_util::PermissionLvl;
use sculith_util::arc_cell::ArcCell;
use sculith_util::atomic_cell::AtomicCell;
use sculith_util::math::vector2::Vector2;
use sculith_util::version::BedrockMinecraftVersion;
#[cfg(test)]
use sculith_world::CURRENT_BEDROCK_MC_PROTOCOL;
use sculith_world::level::SyncChunk;
pub use versions::BedrockVersions;

pub struct OutgoingPacket {
    pub data: Bytes,
    pub completion: Option<oneshot::Sender<()>>,
}

impl From<Bytes> for OutgoingPacket {
    fn from(data: Bytes) -> Self {
        Self::normal(data)
    }
}

impl OutgoingPacket {
    pub const fn normal(data: Bytes) -> Self {
        Self {
            data,
            completion: None,
        }
    }

    pub const fn priority(data: Bytes, completion: oneshot::Sender<()>) -> Self {
        Self {
            data,
            completion: Some(completion),
        }
    }
}

/// Actor updates encoded once for a single native Bedrock layout. Packet
/// boundaries stay intact for the writer's frame limits and byte accounting.
pub(crate) struct ActorBatch {
    shared: Option<Arc<shared_spawns::Spawns<Bytes>>>,
    frames: Arc<[Bytes]>,
    byte_len: usize,
    winter_layout: bool,
}

// A crowded tick can contain both a position and a velocity for each visible actor.
// The byte limit in outgoing_frame still applies to every frame.
const MAX_BATCH_PACKETS: usize = 256;
const MAX_BATCH_FRAME_BYTES: usize = 8192;
const RETAINED_BATCH_CAPACITY: usize = 16 * 1024;

// Terrain and gameplay share an ordered stream. Leave room for gameplay while
// there is already a small window of data waiting in the queue or at SCTP.
const TERRAIN_SEND_WINDOW_BYTES: usize = 8 * 1024;
const TERRAIN_CREDIT_POLL_INTERVAL: Duration = Duration::from_millis(20);

// Network settings, own impulses, teleports and game actions bypass the motion timer.
fn ordinary_pose(packet: &OutgoingPacket, own_runtime_id: Option<u64>) -> bool {
    remote_pose_target(packet, own_runtime_id).is_some()
}

fn remote_pose_target(packet: &OutgoingPacket, own_runtime_id: Option<u64>) -> Option<u64> {
    use sculith_data::bedrock_packet::{MOVE_ACTOR_DELTA, MOVE_PLAYER, SET_ACTOR_MOTION};
    use sculith_protocol::codec::var_ulong::VarULong;
    if packet.completion.is_some() {
        return None;
    }
    let own = own_runtime_id?;
    let (&id, mut data) = packet.data.split_first()?;
    let kind = i32::from(id);
    if !matches!(kind, MOVE_PLAYER | MOVE_ACTOR_DELTA | SET_ACTOR_MOTION) {
        return None;
    }
    let target = VarULong::read(&mut data).ok()?.0;
    if target == own {
        return None;
    }
    let ordinary = match kind {
        MOVE_PLAYER => matches!(data.get(24..), Some([0, 0..=1, 0, 0, 0])),
        MOVE_ACTOR_DELTA => matches!(data.last_chunk::<5>(), Some([0..=1, 0, 0, 0, 1])),
        // Own knockback and corrections can share this ID even at tick zero.
        SET_ACTOR_MOTION => data.len() == 13 && data[12] == 0,
        _ => false,
    };
    ordinary.then_some(target)
}

// Only the player collision path marks these frames. A damage impulse
// with identical bytes must remain a barrier. Recheck the viewer at drain.
fn collision_push_target(packet: &OutgoingPacket, own_id: Option<u64>) -> Option<u64> {
    use sculith_protocol::codec::var_ulong::VarULong;

    let own = own_id?;
    let (&header, mut data) = packet.data.split_first()?;
    if packet.completion.is_some()
        || i32::from(header) != sculith_data::bedrock_packet::SET_ACTOR_MOTION
    {
        return None;
    }
    let actor = VarULong::read(&mut data).ok()?.0;
    let mut tick = data.get(12..)?;
    (actor == own && VarULong::read(&mut tick).ok()?.0 != 0 && tick.is_empty()).then_some(actor)
}

fn is_level_chunk(packet: &OutgoingPacket) -> bool {
    packet
        .data
        .first()
        .is_some_and(|&id| i32::from(id) == sculith_data::bedrock_packet::LEVEL_CHUNK)
}

fn roster_add(packet: &OutgoingPacket) -> bool {
    use sculith_protocol::bedrock::client::player_list::CPlayerList;
    // A single-entry PlayerList carries VarUInt(1) for the entry count
    // and VarUInt(1) for the Add variant before its u8 action.
    packet.completion.is_none()
        && matches!(packet.data.as_ref(), [id, 1, 1, action, ..]
            if i32::from(*id) == sculith_data::bedrock_packet::PLAYER_LIST
                && *action == CPlayerList::ACTION_ADD)
}

fn is_actor_spawn(frame: &[u8]) -> bool {
    frame
        .first()
        .is_some_and(|&id| i32::from(id) == sculith_data::bedrock_packet::ADD_ACTOR)
}

// With staggered inputs, several small motion frames can otherwise reach
// SCTP in a single tick. Only extend a window opened just after a flush.
fn remote_pose_wait(since_flush: Duration) -> Duration {
    Duration::from_millis(16)
        .saturating_sub(since_flush)
        .clamp(Duration::from_millis(5), Duration::from_millis(12))
}

async fn gather_outgoing_packets(
    receiver: &mut PacketReceiver<OutgoingPacket>,
    packets: &mut Vec<OutgoingPacket>,
    wait: Duration,
    own_id: Option<u64>,
) {
    let deadline = tokio::time::sleep(wait);
    tokio::pin!(deadline);
    while packets.len() < MAX_BATCH_PACKETS {
        let start = packets.len();
        tokio::select! {
            biased;
            () = &mut deadline => {
                receiver.finish_motion(packets, MAX_BATCH_PACKETS - start);
                break;
            },
            count = receiver.recv_motion(packets, MAX_BATCH_PACKETS - start, own_id) => {
                if count == 0 || !packets[start..].iter().all(|p| ordinary_pose(p, own_id)) {
                    break;
                }
            }
        }
    }
}

fn actor_spawn_frame_room(packets: &[OutgoingPacket]) -> Option<usize> {
    let mut room = MAX_BATCH_FRAME_BYTES;
    let prefix = VarUInt::MAX_SIZE.get();
    for packet in packets {
        if packet.completion.is_some() || !is_actor_spawn(&packet.data) {
            return None;
        }
        room = room.checked_sub(packet.data.len() + prefix)?;
    }
    (room > prefix).then_some(room)
}

fn refill_ready_actor_spawns(
    receiver: &mut PacketReceiver<OutgoingPacket>,
    packets: &mut Vec<OutgoingPacket>,
    next: usize,
) -> bool {
    let limit = MAX_BATCH_PACKETS - packets.len();
    let tail = &packets[next..];
    if limit == 0 || tail.is_empty() || actor_spawn_frame_room(tail).is_none() {
        return false;
    }
    // Keep the FIFO tail and take only packets already published while the
    // previous frame was sent. A pending recv_many consumes nothing.
    let _ = receiver.recv_many(packets, limit).now_or_never();
    true
}

/// Selects the next frame and returns its packet count and already-reserved bytes.
fn outgoing_frame(packets: &[OutgoingPacket]) -> (usize, usize) {
    let prefix_size = VarUInt::MAX_SIZE.get();
    // Skins are often larger than an entire gameplay batch. Group only
    // consecutive list additions already in the FIFO, never a completion.
    if packets.len() > 1 && roster_add(&packets[0]) {
        let mut bytes = packets[0].data.len();
        let mut count = 1;
        for packet in &packets[1..] {
            let next = bytes + packet.data.len();
            if next + (count + 1) * prefix_size > BedrockBatchEncoder::MAX_ROSTER_BATCH_BYTES
                || !roster_add(packet)
            {
                break;
            }
            bytes = next;
            count += 1;
        }
        if count > 1 {
            return (count, bytes);
        }
    }

    let mut frame_len = packets.len();
    let mut size = 0;
    for (index, packet) in packets.iter().enumerate() {
        let len = packet.data.len() + prefix_size;
        if packet.completion.is_some() || len > MAX_BATCH_FRAME_BYTES - size {
            if index == 0 {
                return (1, packet.data.len());
            }
            frame_len = index;
            break;
        }
        size += len;
    }
    // A summon burst leaves many identical spawn frames ready for several
    // viewers. Extend only a full, homogeneous prefix already in this drain.
    // Never wait for more packets or cross a completion or a gameplay frame.
    let limit = packets.len().min(MAX_BATCH_PACKETS);
    if frame_len < limit
        && is_actor_spawn(&packets[frame_len].data)
        && packets[..frame_len]
            .iter()
            .all(|packet| is_actor_spawn(&packet.data))
    {
        for packet in &packets[frame_len..limit] {
            let len = packet.data.len() + prefix_size;
            if packet.completion.is_some()
                || !is_actor_spawn(&packet.data)
                || len > BedrockBatchEncoder::MAX_ACTOR_BATCH_BYTES - size
            {
                break;
            }
            size += len;
            frame_len += 1;
        }
    }
    let queued_bytes = size - frame_len * prefix_size;
    let group = &packets[..frame_len];
    let [first, .., last] = group else {
        return (frame_len, queued_bytes);
    };
    let terrain_first = is_level_chunk(first);
    if terrain_first == is_level_chunk(last) {
        return (frame_len, queued_bytes);
    }
    let Some(split) = group
        .iter()
        .position(|packet| is_level_chunk(packet) != terrain_first)
    else {
        return (frame_len, queued_bytes);
    };
    let (leading, trailing) = group.split_at(split);
    let terrain = if terrain_first { leading } else { trailing };
    // A single transition lets viewers reuse terrain while gameplay stays in one frame.
    if terrain.len() >= 4
        && trailing
            .iter()
            .all(|packet| is_level_chunk(packet) != terrain_first)
    {
        return (split, leading.iter().map(|packet| packet.data.len()).sum());
    }
    (frame_len, queued_bytes)
}

/// Active resource pack staged for chunk streaming to this client.
#[derive(Clone)]
pub struct BedrockStreamingPack {
    pub pack_id: String,
    pub chunk_size: u32,
    pub chunk_count: u32,
    pub total_size: u64,
    pub data: Arc<[u8]>,
}

pub(crate) type TranslatedPacket = sent_events::FilteredPacket;

pub(crate) struct DeferredPlayPacket {
    pub(crate) data: Bytes,
    pending_bytes: Arc<AtomicUsize>,
    reserved: usize,
}

impl Drop for DeferredPlayPacket {
    fn drop(&mut self) {
        decrement_pending_bytes(&self.pending_bytes, self.reserved);
    }
}

fn retains_command_choices(mut bytes: &[u8], enum_name: &str, expected: &[String]) -> bool {
    use sculith_protocol::bedrock::client::available_commands::{CAvailableCommands, arg_flags};

    if !VarUInt::read(&mut bytes).is_ok_and(|id| id.0 == CAvailableCommands::PACKET_ID as u32) {
        return false;
    }
    let Ok(catalog) = CAvailableCommands::read(&mut bytes) else {
        return false;
    };
    let Some((index, mut choices)) = catalog
        .soft_enums
        .into_iter()
        .enumerate()
        .find(|(_, values)| values.enum_name == enum_name)
    else {
        return false;
    };
    choices.enum_options.sort_unstable();
    let symbol = arg_flags::ARG_FLAG_VALID | arg_flags::ARG_FLAG_SOFT_ENUM | index as u32;
    choices.enum_options == expected
        && catalog.commands.iter().any(|command| {
            command.overloads.iter().any(|overload| {
                overload
                    .parameter_data
                    .iter()
                    .any(|parameter| parameter.parse_symbol == symbol)
            })
        })
}
type TerrainDelivery = (Vector2<i32>, u64);

#[derive(Clone, Copy)]
struct TrackedTerrain<'a> {
    sender: &'a ChunkSender,
    deliveries: Option<&'a [TerrainDelivery]>,
}

pub(crate) struct CommandCatalogChoices<'a> {
    pub(crate) tag_values: Option<&'a [String]>,
    pub(crate) holder_values: Option<&'a [String]>,
    pub(crate) ticking_area_names: bool,
    pub(crate) plugin_lists: [bool; 2],
    pub(crate) permission: PermissionLvl,
}

fn retains_queued_command_choices(
    original: &Bytes,
    translated: &Bytes,
    extras: &[Bytes],
    enum_name: &str,
    expected: &[String],
) -> bool {
    let catalog = extras
        .iter()
        .rev()
        .find(|frame| {
            VarUInt::read(&mut frame.as_ref())
                .is_ok_and(|id| id.0 == sculith_data::bedrock_packet::AVAILABLE_COMMANDS as u32)
        })
        .unwrap_or(translated);
    (catalog.as_ptr() == original.as_ptr() && catalog.len() == original.len())
        || retains_command_choices(catalog.as_ref(), enum_name, expected)
}

impl TrackedTerrain<'_> {
    fn admits(&self, position: Vector2<i32>) -> bool {
        self.deliveries.map_or_else(
            || self.sender.is_chunk_sent(&position),
            |deliveries| {
                deliveries.iter().any(|(pos, token)| {
                    *pos == position && self.sender.still_awaits_bedrock_delivery(*pos, *token)
                })
            },
        )
    }
}

#[derive(Clone)]
struct TerrainPreparation {
    player: Weak<Player>,
    activity: Arc<ClientActivity>,
    epoch: Option<u32>,
    tracked: Option<(u64, Arc<[TerrainDelivery]>)>,
}

impl TerrainPreparation {
    fn is_current(&self) -> bool {
        self.epoch.is_none_or(|expected| {
            self.player
                .upgrade()
                .is_some_and(|player| player.chunk_send_epoch.load(Ordering::Relaxed) == expected)
        })
    }

    fn retains_column(&self, chunk: &SyncChunk) -> bool {
        let Some((revision, deliveries)) = &self.tracked else {
            return true;
        };
        if self.activity.chunk_view_revision.load(Ordering::Acquire) == *revision {
            return true;
        }
        let Some(player) = self.player.upgrade() else {
            return false;
        };
        // The retained part of an old batch can finish. Re-entering a retired
        // column assigns a new token even if the published view matches again.
        let sender = player
            .chunk_sender
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        TrackedTerrain {
            sender: &sender,
            deliveries: Some(deliveries),
        }
        .admits(Vector2::new(chunk.x, chunk.z))
    }
}

struct PreparedTerrain<P> {
    revision: (u64, u64),
    actor_revision: u64,
    packet: P,
    blobs: Vec<level_chunk::ChunkBlob>,
}

/// Frames a raw Bedrock packet as `VarUInt(packet_id) + payload` for the outgoing queue.
#[must_use]
pub fn frame_raw_packet(packet_id: i32, payload: &[u8]) -> Option<Bytes> {
    let id = u16::try_from(packet_id).ok()?;
    let id_varint = VarUInt(u32::from(id));
    let mut buf = Vec::with_capacity(id_varint.written_size() + payload.len());
    id_varint.write(&mut buf).ok()?;
    buf.extend_from_slice(payload);
    Some(Bytes::from(buf))
}

/// Splits an internal `VarUInt(packet_id) + payload` buffer back into `(packet_id, payload)`.
#[must_use]
pub fn split_raw_packet(packet_data: &Bytes) -> Option<(u16, Bytes)> {
    let mut reader = &packet_data[..];
    let packet_id = VarUInt::read(&mut reader).ok()?.0;
    let packet_id = u16::try_from(packet_id).ok()?;
    let payload = packet_data.slice(packet_data.len() - reader.len()..);
    Some((packet_id, payload))
}

fn matches_player_spawn(frame: &Bytes, spawn: &CAddPlayer) -> bool {
    let Some((packet_id, payload)) = split_raw_packet(frame) else {
        return false;
    };
    if packet_id != CAddPlayer::PACKET_ID as u16 {
        return false;
    }
    let mut data = payload.as_ref();
    CAddPlayer::read(&mut data).is_ok_and(|parsed| {
        data.is_empty()
            && parsed.uuid == spawn.uuid
            && parsed.target_runtime_id.0 == spawn.target_runtime_id.0
    })
}

fn deliver_sent_events(player: &Arc<Player>) -> bool {
    let Some(client) = player.client.bedrock().cloned() else {
        return false;
    };
    let Some(server) = client.server.upgrade() else {
        return false;
    };
    let connection = client.clone();
    client
        .spawn_task(async move { sent_events::deliver(connection.as_ref(), &server).await })
        .is_some()
}

impl sent_events::Connection for BedrockClient {
    type Packet = OutgoingPacket;

    fn sent_events(&self) -> &SentEvents<OutgoingPacket> {
        &self.sent_events
    }

    async fn run_callbacks(&self, data: Bytes) -> TranslatedPacket {
        // The plugin may have been unloaded since the packet was sent.
        let Some((server, mut event)) = self.prepare_play_sent_event(&data, true) else {
            return (Some(data), Vec::new());
        };
        server.plugin_manager.fire(&server, &mut event).await;
        Self::finish_play_sent_event(data, &event)
    }

    fn without_callbacks(&self, data: Bytes) -> Option<Bytes> {
        self.is_current_protocol().then_some(data)
    }

    fn publish(&self, packet: OutgoingPacket, reserved: usize) {
        self.send_outgoing(packet, reserved);
    }

    fn publish_filtered(&self, (packet, extras): TranslatedPacket) {
        let packet = packet.map(|packet| self.encode_native_frame(packet));
        for frame in packet.into_iter().chain(extras) {
            let published = self.reserve_bytes(frame.len()).is_some_and(|reserved| {
                self.send_outgoing(OutgoingPacket::normal(frame), reserved)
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

struct CursorDrag {
    screen: Weak<std::sync::Mutex<dyn ScreenHandler>>,
    world: Weak<crate::world::World>,
}

struct ClientActivity {
    last_seen: AtomicCell<Instant>,
    // `None` after the client acknowledges its initial spawn.
    join_forms: std::sync::Mutex<Option<Vec<CModalFormRequest>>>,
    dimension_ack_pending: AtomicBool,
    preparing_spawn: AtomicBool,
    camera_attachment: std::sync::OnceLock<std::sync::Mutex<Option<i32>>>,
    horse_jump: std::sync::Mutex<horse_jump::HorseJumpInput>,
    packet_observers: std::sync::OnceLock<packet_observers::PacketObservers>,
    pack_stack_sent: Mutex<bool>,
    inbound_epoch: AtomicU64,
    inbound_queue: SegQueue<play_ingress::ReceivedPlayInput>,
    walk_between_ticks: AtomicBool,
    probe_between_ticks: AtomicBool,
    inbound_head: std::sync::Mutex<Option<play_ingress::QueuedPlayInput>>,
    regional_work: std::sync::Mutex<()>,
    inventory_edits: crate::server::PlayerInventoryEdits,
    sent_teleport_id: AtomicCell<Option<i32>>,
    chunk_view_revision: AtomicU64,
    published_chunk_view: AtomicU64,
    last_chunk_step: AtomicCell<Option<Instant>>,
    last_food_drain: AtomicCell<Option<Instant>>,
    last_food_regeneration: AtomicCell<Option<Instant>>,
    regional_food_dirty: AtomicBool,
    last_breath_step: AtomicCell<Option<Instant>>,
    regional_air_dirty: AtomicBool,
    experience_pickup: AtomicCell<Option<experience_pickup::PickupClock>>,
    item_cooldown: AtomicCell<Option<item_cooldown::ItemCooldownClock>>,
    food_use: AtomicCell<Option<item_use::FoodUseClock>>,
    food_use_metadata_dirty: AtomicBool,
    mining: std::sync::Mutex<Option<mining::MiningClock>>,
    // Native plugins and the server enqueue updates on the same view.
    scoreboard_hud: std::sync::OnceLock<std::sync::Mutex<Hud>>,
    // Presence changes only need the custom board lock for personal viewers.
    personal_scoreboard_hud: AtomicBool,
    start_scoreboard_delivery: fn(&Arc<BedrockClient>) -> bool,
}

pub struct BedrockClient {
    pub id: u64,
    session: Arc<NetherNetSession>,
    /// The client's IP address.
    pub address: SocketAddr,
    pub player: ArcCell<Option<Arc<Player>>>,
    pub protocol_version: AtomicU32,
    pub version: AtomicCell<BedrockMinecraftVersion>,
    pub client_data: ArcCell<Option<Arc<ClientData>>>,
    server: std::sync::Weak<Server>,
    /// All Bedrock clients
    /// This list is used to remove the client if the connection gets closed
    pub be_clients: Arc<Mutex<HashMap<SocketAddr, Arc<Self>>>>,

    tasks: TaskTracker,
    rt_handle: tokio::runtime::Handle,
    outgoing_packet_queue_send: PacketSender<OutgoingPacket>,
    /// FIFO queue of serialized packets for the network
    outgoing_packet_queue_recv: Mutex<Option<PacketReceiver<OutgoingPacket>>>,

    /// Tracks total buffered payload bytes in the outgoing queues.
    pub pending_bytes: Arc<AtomicUsize>,
    /// Packets on their way to `outgoing_packet_queue_send` that wait for plugins.
    pub(crate) sent_events: SentEvents<OutgoingPacket>,
    listed_players: std::sync::Mutex<HashMap<uuid::Uuid, Bytes>>,

    /// The packet encoder for outgoing packets.
    network_writer: Arc<RwLock<BedrockBatchEncoder>>,
    /// The packet decoder for incoming packets.
    network_reader: Mutex<BedrockBatchDecoder>,

    /// The next form ID to use for custom forms.
    pub next_form_id: AtomicU32,
    pub inventory_opened: AtomicBool,
    cursor_drag: std::sync::Mutex<Option<CursorDrag>>,
    /// Last processed `PlayerAuthInput` tick. Motion for the own player must carry it.
    pub input_tick: AtomicU64,
    /// Client predicted velocity from the last `PlayerAuthInput`. Pushes build on it.
    pub client_delta: AtomicCell<sculith_util::math::vector3::Vector3<f64>>,
    /// World age of the last server motion sent to the own player.
    pub own_motion_age: AtomicCell<i64>,
    /// `PlayerAuthInput` tick tagged on that last own-player `SetActorMotion`.
    pub own_motion_tick: AtomicU64,
    /// Push velocity the client carries from the server's motions.
    pub push_residual: std::sync::Mutex<crate::entity::player::client_push::PushResidual>,
    /// Ids and send times of unanswered `NetworkStackLatency` probes, oldest first.
    pending_latencies: std::sync::Mutex<VecDeque<(u64, Instant)>>,
    next_latency_id: AtomicU64,
    last_latency_send: AtomicCell<Instant>,
    /// Inputs since the last teleport without reaching it. Resent past a threshold.
    pub teleport_unconfirmed_inputs: AtomicU32,
    /// Network position of the last own teleport `MovePlayer`, which the client must reach.
    pub teleport_sent_pos: AtomicCell<sculith_util::math::vector3::Vector3<f32>>,
    /// Separate from normal vitals caching so the first rejected use always gets corrected.
    last_food_rejection_tick: AtomicCell<Option<i32>>,
    pub client_cache_supported: AtomicBool,
    pub blob_cache: std::sync::Mutex<blob_cache::BlobCache>,
    shared_pack: ArcCell<Option<Arc<crate::resource_pack::SharedPack>>>,
    pub streaming_packs: std::sync::Mutex<HashMap<String, BedrockStreamingPack>>,
    initial_spawn_started: AtomicBool,
    /// Stops producers and wakes the writer to drain its FIFO.
    closing: CloseSignal,
    activity: Arc<ClientActivity>,
    incoming_game_packet_send: Sender<RawPacket>,
    incoming_game_packet_recv: Mutex<Option<Receiver<RawPacket>>>,
    /// Packet rate limiter for incoming client packets.
    pub packet_limiter: PacketRateLimiter,
}

impl BedrockClient {
    /// Allocates an edition-specific form ID below the shared API's reserved range.
    pub fn allocate_form_id(&self) -> Option<u32> {
        self.next_form_id
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |next| {
                (next < crate::entity::player::forms::SHARED_FORM_BIT).then(|| next + 1)
            })
            .ok()
    }

    #[must_use]
    pub fn new(
        id: u64,
        session: Arc<NetherNetSession>,
        address: SocketAddr,
        be_clients: Arc<Mutex<HashMap<SocketAddr, Arc<Self>>>>,
        packet_limiter: PacketRateLimiter,
        server: std::sync::Weak<Server>,
    ) -> Self {
        let (send, recv) = packet_queue::channel();
        let (incoming_send, incoming_recv) = tokio::sync::mpsc::channel(4096);
        let rt_handle = tokio::runtime::Handle::current();
        let pending_bytes = Arc::new(AtomicUsize::new(0));
        Self {
            id,
            session,
            player: ArcCell::new(Arc::new(None)),
            address,
            protocol_version: AtomicU32::new(0),
            version: AtomicCell::new(BedrockMinecraftVersion::Unknown),
            client_data: ArcCell::new(Arc::new(None)),
            server,
            be_clients,
            network_writer: Arc::new(RwLock::new(BedrockBatchEncoder::new())),
            network_reader: Mutex::new(BedrockBatchDecoder::new()),
            tasks: TaskTracker::new(),
            rt_handle,
            outgoing_packet_queue_send: send,
            outgoing_packet_queue_recv: Mutex::new(Some(recv)),
            sent_events: SentEvents::new(pending_bytes.clone(), deliver_sent_events),
            pending_bytes,
            listed_players: std::sync::Mutex::default(),
            next_form_id: AtomicU32::new(0),
            inventory_opened: AtomicBool::new(false),
            cursor_drag: std::sync::Mutex::new(None),
            input_tick: AtomicU64::new(0),
            client_delta: AtomicCell::new(sculith_util::math::vector3::Vector3::default()),
            own_motion_age: AtomicCell::new(i64::MIN),
            own_motion_tick: AtomicU64::new(0),
            push_residual: std::sync::Mutex::default(),
            pending_latencies: std::sync::Mutex::new(VecDeque::new()),
            next_latency_id: AtomicU64::new(1),
            last_latency_send: AtomicCell::new(Instant::now()),
            teleport_unconfirmed_inputs: AtomicU32::new(0),
            teleport_sent_pos: AtomicCell::new(sculith_util::math::vector3::Vector3::default()),
            last_food_rejection_tick: AtomicCell::new(None),
            client_cache_supported: AtomicBool::new(false),
            blob_cache: std::sync::Mutex::new(blob_cache::BlobCache::new()),
            shared_pack: ArcCell::default(),
            streaming_packs: std::sync::Mutex::new(HashMap::new()),
            initial_spawn_started: AtomicBool::new(false),
            closing: CloseSignal::default(),
            activity: Arc::new(ClientActivity {
                last_seen: AtomicCell::new(Instant::now()),
                join_forms: std::sync::Mutex::new(Some(Vec::new())),
                dimension_ack_pending: AtomicBool::new(false),
                preparing_spawn: AtomicBool::new(false),
                camera_attachment: std::sync::OnceLock::new(),
                horse_jump: std::sync::Mutex::default(),
                packet_observers: std::sync::OnceLock::new(),
                pack_stack_sent: Mutex::new(false),
                inbound_epoch: AtomicU64::new(0),
                inbound_queue: SegQueue::new(),
                walk_between_ticks: AtomicBool::new(false),
                probe_between_ticks: AtomicBool::new(false),
                inbound_head: std::sync::Mutex::default(),
                regional_work: std::sync::Mutex::default(),
                inventory_edits: crate::server::PlayerInventoryEdits::default(),
                sent_teleport_id: AtomicCell::new(None),
                chunk_view_revision: AtomicU64::new(0),
                published_chunk_view: AtomicU64::new(0),
                last_chunk_step: AtomicCell::new(None),
                last_food_drain: AtomicCell::new(None),
                last_food_regeneration: AtomicCell::new(None),
                regional_food_dirty: AtomicBool::new(false),
                last_breath_step: AtomicCell::new(None),
                regional_air_dirty: AtomicBool::new(false),
                experience_pickup: AtomicCell::new(None),
                item_cooldown: AtomicCell::new(None),
                food_use: AtomicCell::new(None),
                food_use_metadata_dirty: AtomicBool::new(false),
                mining: std::sync::Mutex::default(),
                scoreboard_hud: std::sync::OnceLock::new(),
                personal_scoreboard_hud: AtomicBool::new(false),
                start_scoreboard_delivery: bedrock_hud::start_delivery,
            }),
            incoming_game_packet_send: incoming_send,
            incoming_game_packet_recv: Mutex::new(Some(incoming_recv)),
            packet_limiter,
        }
    }

    pub async fn get_packet(&self) -> Option<RawPacket> {
        let mut guard = self.incoming_game_packet_recv.lock().await;
        let recv = guard.as_mut()?;
        tokio::select! {
            () = self.await_close_interrupt() => None,
            packet = recv.recv() => packet,
        }
    }

    // Pose reordering depends on the native packet layout and the viewer's identity.
    fn native_viewer_id(&self) -> Option<u64> {
        if !self.is_current_protocol() {
            return None;
        }
        self.player.load().as_deref().map(|p| p.entity_id() as u64)
    }

    async fn next_outgoing(
        &self,
        writer: &mut packet_queue::PendingWrites<'_>,
        interval: &mut tokio::time::Interval,
    ) -> usize {
        // An early pose can finish while the same group still owns its
        // reservation. Do not dequeue another group over it.
        if let Some(active) = &writer.spawns {
            return active.frames.len();
        }
        let receiver = &mut writer.receiver;
        loop {
            tokio::select! {
                count = receiver.recv_writer(&mut writer.packets, &mut writer.spawns) => return count,
                () = self.closing.wait(), if !receiver.is_closed() => receiver.close(),
                _ = interval.tick() => {
                    if !self.tick_connection().await || receiver.is_closed() && receiver.is_empty() {
                        return 0;
                    }
                }
            }
        }
    }

    pub fn start_outgoing_packet_task(self: &Arc<Self>) {
        use shared_spawns::SpawnOrder;

        let client = self.clone();
        self.spawn_task(async move {
            let Some(receiver) = client.outgoing_packet_queue_recv.lock().await.take() else { return; };
            let mut writer = packet_queue::PendingWrites::new(receiver, &client.pending_bytes);
            let mut interval = tokio::time::interval(std::time::Duration::from_millis(100));
            let mut frames = Vec::with_capacity(64);
            let mut encoded = Vec::new();
            let mut last_motion_batch: Option<Instant> = None;
            let mut spawns = shared_spawns::SpawnPacer::default();
            loop {
                let count = client.next_outgoing(&mut writer, &mut interval).await;
                if count == 0 {
                    break;
                }
                let receiver = &mut writer.receiver;
                let packets = &mut writer.packets;
                let own_id = client.native_viewer_id();
                let mut order = SpawnOrder::ActorsFirst;
                let mut may_refill = if let Some(batch) = &writer.spawns {
                    if own_id.is_some() && !receiver.is_closed() {
                        tokio::select! {
                            () = client.closing.wait() => receiver.close(),
                            ready = spawns.poll_motion(batch, client.id, receiver, packets, own_id) => {
                                order = ready;
                            }
                        }
                    }
                    // Do not delay the motion tail or expand the next group.
                    false
                } else {
                    let can_wait = |packet: &OutgoingPacket| ordinary_pose(packet, own_id);
                    if count < MAX_BATCH_PACKETS && packets.iter().all(can_wait) {
                        let idle = last_motion_batch.map_or(Duration::MAX, |at| at.elapsed());
                        gather_outgoing_packets(receiver, packets, remote_pose_wait(idle), own_id).await;
                        last_motion_batch = Some(Instant::now());
                    }
                    own_id.is_some() && packets.len() < MAX_BATCH_PACKETS
                };
                while writer.sent < packets.len()
                    || (order != SpawnOrder::MotionOnly && writer.spawns.is_some())
                {
                    if let Some(batch) = &writer.spawns
                        && (order == SpawnOrder::ActorsFirst || writer.sent == packets.len())
                    {
                        let result = client.send_spawns(batch, own_id).await;
                        decrement_pending_bytes(&client.pending_bytes, batch.byte_len);
                        writer.spawns = None;
                        if let Err(error) = result {
                            drop(writer);
                            warn!("Failed to send Bedrock spawn batch to {}: {error}", client.address);
                            client.closing.close();
                            client.finish_close().await;
                            return;
                        }
                        continue;
                    }
                    let next = writer.sent;
                    let (frame_len, queued) = outgoing_frame(&packets[next..]);
                    let end = next + frame_len;
                    let group = &mut packets[next..end];
                    let sent = client.send_batch(group, own_id, &mut frames, &mut encoded).await;
                    decrement_pending_bytes(&client.pending_bytes, queued);
                    writer.sent = end;
                    match sent {
                        Ok(true) => for packet in group {
                            if let Some(done) = packet.completion.take() { let _ = done.send(()); }
                        },
                        Ok(false) => {}
                        Err(error) => {
                            drop(writer);
                            warn!("Failed to send Bedrock batch to {}: {error}", client.address);
                            client.closing.close();
                            client.finish_close().await;
                            return;
                        }
                    }
                    if may_refill && !client.closing.is_closed()
                        && refill_ready_actor_spawns(receiver, packets, end)
                    {
                        may_refill = false;
                    }
                }
                writer.sent = 0;
                packets.clear();
            }
            drop(writer);
            // Synchronous kicks queue the final disconnect, then request a drain.
            if client.closing.is_closed() && !client.session.is_closed() {
                let _ = client.session.flush_reliable(std::time::Duration::from_secs(1)).await;
            }
            client.closing.close();
            client.finish_close().await;
        });
    }

    async fn send_batch(
        &self,
        group: &[OutgoingPacket],
        viewer_runtime_id: Option<u64>,
        frames: &mut Vec<(u16, Bytes)>,
        encoded: &mut Vec<u8>,
    ) -> Result<bool, String> {
        let timing = outgoing_timing::BatchTiming::sample(self.id, viewer_runtime_id, group);
        frames.clear();
        let writer = *self.network_writer.read().await;
        if let [packet] = group
            && let Some(encoded) = writer
                .try_share_large_frame(&packet.data)
                .map_err(|e| e.to_string())?
        {
            self.session.send(&encoded[1..]).await?;
            return Ok(true);
        }
        encoded.clear();
        // Broadcasts already share the complete header and payload across viewers.
        // A single pack chunk can reuse its separately cached compressed frame below.
        let single_framed = matches!(group, [packet] if is_level_chunk(packet)
            || is_actor_spawn(&packet.data) || is_canonical_actor_removal(&packet.data)
            || is_section_update(&packet.data));
        if (group.len() < 2 && !single_framed)
            || !writer
                .try_write_framed_game_packets(
                    group.iter().map(|packet| packet.data.as_ref()),
                    &mut *encoded,
                )
                .map_err(|e| e.to_string())?
        {
            for packet in group {
                if let Some(frame) = split_raw_packet(&packet.data) {
                    frames.push(frame);
                } else {
                    warn!(
                        "Dropping malformed outgoing Bedrock packet for {}",
                        self.address
                    );
                }
            }
            if frames.is_empty() {
                return Ok(false);
            }
            if let [(id, body)] = frames.as_slice()
                && i32::from(*id) == sculith_data::bedrock_packet::RESOURCE_PACK_CHUNK_DATA
                && body.len() <= crate::resource_pack::BEDROCK_PACK_CHUNK_SIZE as usize + 512
                && let Some(pack) = self.shared_pack.load().as_ref().clone()
            {
                let encoded = pack
                    .chunk_frame(writer, body)
                    .await
                    .map_err(|e| e.to_string())?;
                self.session.send(encoded.as_ref()).await?;
                return Ok(true);
            }
            writer
                .write_game_packets(frames, SubClient::Main, SubClient::Main, &mut *encoded)
                .map_err(|e| e.to_string())?;
        }
        let payload = &encoded[1..];
        let prepared_ns = timing.as_ref().map(|_| outgoing_timing::unix_ns());
        self.session.send(payload).await?;
        if let Some((timing, prepared_ns)) = timing.zip(prepared_ns) {
            timing
                .record_accepted(self, prepared_ns, payload.len())
                .await;
        }
        if encoded.capacity() > RETAINED_BATCH_CAPACITY {
            *encoded = Vec::new();
        }
        Ok(true)
    }

    fn idle_timeout_reached(&self, idle: Duration) -> bool {
        if idle <= Duration::from_secs(10) {
            return false;
        }
        // While downloading, the client may stay silent until a reliable chunk arrives.
        if idle < Duration::from_secs(60)
            && !self
                .streaming_packs
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_empty()
        {
            return false;
        }
        // A newly admitted player is waiting for the roster, terrain and PlayerSpawn
        // on the same ordered stream. Local initialization ends this grace period
        // permanently, even on later world changes. Only inbound data resets idle.
        let loading = idle < Duration::from_secs(30)
            && self.initial_spawn_started.load(Ordering::Acquire)
            && self.player.load().is_some()
            && self
                .activity
                .join_forms
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_some();
        !loading
    }

    async fn tick_connection(&self) -> bool {
        let seen = self.activity.last_seen.load();
        let idle = seen.elapsed();
        if self.idle_timeout_reached(idle) && self.activity.last_seen.load() == seen {
            let columns = self.player.load().as_deref().and_then(|player| {
                let sender = player.chunk_sender.try_lock().ok()?;
                Some((sender.ready_chunks_count(), sender.sent_chunks_count()))
            });
            self.session
                .idle_timeout(idle, self.pending_bytes.load(Ordering::Acquire), columns);
            debug!("Bedrock client {} timed out", self.address);
            self.close().await;
            return false;
        }
        true
    }

    pub async fn process_nethernet_packet(self: &Arc<Self>, server: &Arc<Server>, packet: Bytes) {
        self.activity.last_seen.store(Instant::now());
        if let Err(error) = self.process_batch(server, packet).await {
            self.session.stage("rejected reason=batch_decode");
            error!(
                "Failed to handle NetherNet payload for {}: {error}",
                self.address
            );
            self.kick(DisconnectReason::BadPacket, error.to_string())
                .await;
        }
    }

    pub fn nethernet_public_key(&self) -> Option<&sculith_auth::p384::PublicKey> {
        self.session.client_public_key()
    }

    pub async fn set_compression(&self, compression: CompressionInfo) {
        self.set_inbound_compression(compression.threshold).await;
        self.set_outbound_compression(compression).await;
    }

    async fn set_inbound_compression(&self, threshold: u32) {
        self.network_reader
            .lock()
            .await
            .set_compression(threshold as usize);
    }

    async fn set_outbound_compression(&self, compression: CompressionInfo) {
        self.network_writer
            .write()
            .await
            .set_compression((compression.threshold as usize, compression.level));
    }

    pub async fn set_prefixed_compression(&self, prefixed: bool) {
        self.network_reader
            .lock()
            .await
            .set_prefixed_compression(prefixed);

        self.network_writer
            .write()
            .await
            .set_prefixed_compression(prefixed);
    }

    pub fn try_kick(&self, reason: DisconnectReason, message: String) {
        self.session.disconnect(reason);
        warn!("Closing connection for {}: {message}", self.address);
        let packet = CDisconnect::new(reason as i32, message);
        if let Some(data) = self
            .serialize_packet(&packet)
            .ok()
            .and_then(|data| self.translate_blocking(data, false, false).0)
        {
            let packet_len = data.len();
            let _ = self.pending_bytes.fetch_add(packet_len, Ordering::AcqRel);
            // Closing drops what still waits for plugins.
            self.send_outgoing(OutgoingPacket::normal(data), packet_len);
        }
        self.closing.close();
    }

    pub async fn kick(&self, reason: DisconnectReason, message: String) {
        self.session.disconnect(reason);
        warn!("Closing connection for {}: {message}", self.address);
        self.send_last(&CDisconnect::new(reason as i32, message))
            .await;
        let _ = self
            .session
            .flush_reliable(std::time::Duration::from_secs(1))
            .await;
        self.close().await;
    }

    pub async fn kick_explicit(
        &self,
        reason: DisconnectReason,
        message: String,
        skip_message: bool,
        filtered_message: String,
        send_packet: bool,
    ) {
        self.session.disconnect(reason);
        warn!("Closing connection for {}: {message}", self.address);
        if send_packet {
            self.send_last(&CDisconnect {
                reason: sculith_protocol::codec::var_int::VarInt(reason as i32),
                skip_message,
                message,
                filtered_message,
            })
            .await;
            let _ = self
                .session
                .flush_reliable(std::time::Duration::from_secs(1))
                .await;
        }
        self.close().await;
    }

    /// Queues the chunks and reports which were sent and why the others were not.
    /// With an `epoch`, chunks are dropped if the player's chunk epoch moved on (world change)
    /// while they were being encoded.
    pub async fn send_chunks(&self, chunks: &[SyncChunk], epoch: Option<u32>) -> ChunkSendOutcome {
        self.send_chunk_payloads(chunks, epoch, None).await
    }

    pub(crate) async fn send_dispatched_chunks(
        &self,
        chunks: &[SyncChunk],
        epoch: u32,
        view_revision: u64,
        deliveries: Arc<[TerrainDelivery]>,
    ) -> ChunkSendOutcome {
        self.send_chunk_payloads(chunks, Some(epoch), Some((view_revision, deliveries)))
            .await
    }

    fn use_client_cache_for_batch(&self, server: &Server) -> bool {
        server.advanced_config.networking.bedrock.chunk_caching
            && self.client_cache_supported.load(Ordering::Relaxed)
            && self
                .blob_cache
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .use_hashes_for_next_batch()
    }

    async fn send_chunk_payloads(
        &self,
        chunks: &[SyncChunk],
        epoch: Option<u32>,
        tracked: Option<(u64, Arc<[TerrainDelivery]>)>,
    ) -> ChunkSendOutcome {
        let mut outcome = ChunkSendOutcome::default();
        let player = self.player.load_full();
        let Some(player) = player.as_ref() else {
            debug!(
                "send_chunks: player not set yet, deferring {} chunks",
                chunks.len()
            );
            return outcome;
        };
        let Some(server) = player.world().server.upgrade() else {
            return outcome;
        };
        if let Some(epoch) = epoch
            && !self.wait_for_terrain_credit(player, epoch).await
        {
            return outcome;
        }

        let preparation = TerrainPreparation {
            player: Arc::downgrade(player),
            activity: self.activity.clone(),
            epoch,
            tracked,
        };
        let current = || !self.closing.is_closed() && preparation.is_current();
        let world = player.world();
        let valid_chunks = if server.plugin_manager.has_handlers::<ChunkSend>() {
            let Some(valid) = ChunkSend::filter_while(&server, &world, chunks, current).await
            else {
                return outcome;
            };
            outcome.record_cancelled(chunks, &valid);
            std::borrow::Cow::Owned(valid)
        } else {
            std::borrow::Cow::Borrowed(chunks)
        };
        if valid_chunks.is_empty() {
            return outcome;
        }
        let bedrock_dimension = if world.dimension == sculith_data::dimension::Dimension::THE_NETHER
        {
            1
        } else if world.dimension == sculith_data::dimension::Dimension::THE_END {
            2
        } else {
            0
        };
        let cache_enabled = self.use_client_cache_for_batch(&server);
        let Some(encoded_payloads) = self
            .prepare_admissible_chunk_payloads(
                &server.compute_pool,
                world.clone(),
                &valid_chunks,
                bedrock_dimension,
                cache_enabled,
                &preparation,
            )
            .await
        else {
            return outcome;
        };
        let Some(translated_chunks) = self
            .translate_chunk_payloads(encoded_payloads, &valid_chunks, &preparation)
            .await
        else {
            return outcome;
        };

        // Checked and queued under the sender lock: a world change resets the sender under it
        // before queueing `CChangeDimension`, so no old-world chunk can land behind that packet
        let sender = epoch.map(|_| {
            player
                .chunk_sender
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
        });
        if self.closing.is_closed()
            || epoch.is_some_and(|epoch| player.chunk_send_epoch.load(Ordering::Relaxed) != epoch)
        {
            outcome.failed.extend(
                valid_chunks
                    .iter()
                    .map(|chunk| (Vector2::new(chunk.x, chunk.z), DeliveryFailure::Deferred)),
            );
            return outcome;
        }

        self.queue_translated_chunks(
            &world,
            &valid_chunks,
            translated_chunks,
            sender.as_deref().map(|sender| TrackedTerrain {
                sender,
                deliveries: preparation
                    .tracked
                    .as_ref()
                    .map(|(_, deliveries)| deliveries.as_ref()),
            }),
            &mut outcome,
        );
        outcome
    }

    async fn wait_for_terrain_credit(&self, player: &Player, epoch: u32) -> bool {
        let waiting = terrain_trace_start();
        let ready = loop {
            if self.closing.is_closed() || player.chunk_send_epoch.load(Ordering::Relaxed) != epoch
            {
                break false;
            }
            let queued = self.pending_bytes.load(Ordering::Acquire);
            if queued < TERRAIN_SEND_WINDOW_BYTES {
                let Some(outstanding) = self.session.reliable_outstanding_bytes().await else {
                    break false;
                };
                if outstanding < TERRAIN_SEND_WINDOW_BYTES - queued {
                    break !self.closing.is_closed()
                        && player.chunk_send_epoch.load(Ordering::Relaxed) == epoch;
                }
            }
            tokio::select! {
                () = self.closing.wait() => break false,
                () = tokio::time::sleep(TERRAIN_CREDIT_POLL_INTERVAL) => {}
            }
        };
        if let Some(waiting) = waiting {
            tracing::trace!(
                target: "sculith::terrain",
                edition = "bedrock",
                phase = "credit",
                connection = self.id,
                elapsed_us = waiting.elapsed().as_micros(),
                ready,
                "Terrain transport credit"
            );
        }
        ready
    }

    async fn prepare_admissible_chunk_payloads(
        &self,
        workers: &rayon::ThreadPool,
        world: Arc<crate::world::World>,
        valid_chunks: &[SyncChunk],
        bedrock_dimension: i32,
        cache_enabled: bool,
        preparation: &TerrainPreparation,
    ) -> Option<Vec<Option<PreparedTerrain<Bytes>>>> {
        let prepared = self
            .prepare_chunk_payloads(
                workers,
                world.clone(),
                valid_chunks,
                bedrock_dimension,
                cache_enabled,
                preparation,
            )
            .await?;
        if !cache_enabled
            || self
                .blob_cache
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .can_store(prepared.iter().flatten().flat_map(|terrain| &terrain.blobs))
        {
            return Some(prepared);
        }

        // Keep every unanswered hash available while a slow client catches up.
        // Packet observers must see the inline frame on the first pass.
        drop(prepared);
        self.prepare_chunk_payloads(
            workers,
            world,
            valid_chunks,
            bedrock_dimension,
            false,
            preparation,
        )
        .await
    }

    async fn prepare_chunk_payloads(
        &self,
        workers: &rayon::ThreadPool,
        world: Arc<crate::world::World>,
        valid_chunks: &[SyncChunk],
        bedrock_dimension: i32,
        cache_enabled: bool,
        preparation: &TerrainPreparation,
    ) -> Option<Vec<Option<PreparedTerrain<Bytes>>>> {
        if self.closing.is_closed() || !preparation.is_current() {
            return None;
        }
        let lookup = terrain_trace_start();
        let mut encoded_payloads = Vec::with_capacity(valid_chunks.len());
        let mut misses = Vec::new();
        let mut cache_hits = 0;
        for chunk in valid_chunks {
            if !preparation.retains_column(chunk) {
                encoded_payloads.push(None);
                continue;
            }
            let revision = chunk.section.terrain_revision();
            let actor_revision = chunk.block_actor_revision();
            let framed = if cache_enabled {
                None
            } else {
                world.bedrock_chunk_frames[usize::from(!self.uses_26_70_layout())]
                    .get(chunk, bedrock_dimension)
                    .filter(|_| !world.chunk_has_block_entities(chunk))
            };
            if framed.is_none() {
                misses.push((encoded_payloads.len(), chunk.clone()));
            } else {
                cache_hits += 1;
            }
            encoded_payloads.push(framed.map(|packet| PreparedTerrain {
                revision,
                actor_revision,
                packet,
                blobs: Vec::new(),
            }));
        }
        if let Some(lookup) = lookup {
            tracing::trace!(
                target: "sculith::terrain",
                edition = "bedrock",
                phase = "lookup",
                connection = self.id,
                elapsed_us = lookup.elapsed().as_micros(),
                columns = valid_chunks.len(),
                cache_hits,
                "Bedrock terrain cache lookup"
            );
        }

        if !misses.is_empty() {
            let results = self
                .encode_missing_chunk_payloads(
                    workers,
                    world,
                    misses,
                    bedrock_dimension,
                    cache_enabled,
                    preparation.clone(),
                )
                .await?;
            for (index, terrain) in results {
                encoded_payloads[index] = Some(terrain);
            }
        }
        (!self.closing.is_closed() && preparation.is_current()).then_some(encoded_payloads)
    }

    async fn encode_missing_chunk_payloads(
        &self,
        workers: &rayon::ThreadPool,
        world: Arc<crate::world::World>,
        misses: Vec<(usize, SyncChunk)>,
        bedrock_dimension: i32,
        cache_enabled: bool,
        preparation: TerrainPreparation,
    ) -> Option<Vec<(usize, PreparedTerrain<Bytes>)>> {
        let legacy = !self.uses_26_70_layout();
        let (tx, rx) = oneshot::channel();
        let queued = terrain_trace_start();
        let connection = self.id;
        workers.spawn(move || {
            let started = queued.map(|queued| (queued.elapsed(), Instant::now()));
            let requested = misses.len();
            let mut results = Vec::with_capacity(requested);
            let mut cache_hits = 0;
            let obsolete = || tx.is_closed() || !preparation.is_current();
            for (index, chunk) in misses {
                if obsolete() {
                    return;
                }
                if !preparation.retains_column(&chunk) {
                    continue;
                }
                let revision = chunk.section.terrain_revision();
                let actor_revision = chunk.block_actor_revision();
                let actors = world.bedrock_chunk_block_actors(&chunk);
                if obsolete() {
                    return;
                }
                // Other viewers may have encoded this chunk while this job was queued.
                if !cache_enabled
                    && actors.is_empty()
                    && let Some(packet) = world.bedrock_chunk_frames[usize::from(legacy)]
                        .get(&chunk, bedrock_dimension)
                {
                    cache_hits += 1;
                    results.push((
                        index,
                        PreparedTerrain {
                            revision,
                            actor_revision,
                            packet,
                            blobs: Vec::new(),
                        },
                    ));
                    continue;
                }
                match CLevelChunk::encode_chunk_for_protocol(
                    &chunk,
                    bedrock_dimension,
                    cache_enabled,
                    &actors,
                    legacy,
                ) {
                    Ok((payload, blobs)) => {
                        if let Some(packet) = frame_raw_packet(CLevelChunk::PACKET_ID, &payload) {
                            if !cache_enabled && actors.is_empty() {
                                world.bedrock_chunk_frames[usize::from(legacy)].insert(
                                    &chunk,
                                    bedrock_dimension,
                                    revision,
                                    &packet,
                                );
                            }
                            results.push((
                                index,
                                PreparedTerrain {
                                    revision,
                                    actor_revision,
                                    packet,
                                    blobs,
                                },
                            ));
                        }
                    }
                    Err(error) => {
                        error!(%error, x=chunk.x, z=chunk.z, "Failed to serialize Bedrock chunk");
                    }
                }
            }
            if let Some((wait, started)) = started {
                tracing::trace!(
                    target: "sculith::terrain",
                    edition = "bedrock",
                    phase = "encode",
                    connection,
                    worker_wait_us = wait.as_micros(),
                    elapsed_us = started.elapsed().as_micros(),
                    requested,
                    prepared = results.len(),
                    cache_hits,
                    "Terrain encoding batch"
                );
            }
            let _ = tx.send(results);
        });
        tokio::select! {
            biased;
            () = self.closing.wait() => None,
            results = rx => Some(results.unwrap_or_default()),
        }
    }

    async fn translate_chunk_payloads(
        &self,
        encoded_payloads: Vec<Option<PreparedTerrain<Bytes>>>,
        chunks: &[SyncChunk],
        preparation: &TerrainPreparation,
    ) -> Option<Vec<Option<PreparedTerrain<TranslatedPacket>>>> {
        let mut translated_chunks = Vec::with_capacity(encoded_payloads.len());
        for (terrain, chunk) in encoded_payloads.into_iter().zip(chunks) {
            if self.closing.is_closed() || !preparation.is_current() {
                return None;
            }
            if !preparation.retains_column(chunk) {
                translated_chunks.push(None);
                continue;
            }
            let Some(PreparedTerrain {
                revision,
                actor_revision,
                packet,
                blobs,
            }) = terrain
            else {
                translated_chunks.push(None);
                continue;
            };
            let packet = self.translate_outgoing_async(packet, true).await;
            translated_chunks.push(Some(PreparedTerrain {
                revision,
                actor_revision,
                packet,
                blobs,
            }));
        }
        Some(translated_chunks)
    }

    // A filter can cancel the primary packet and put a replacement among the extras.
    // Only inspect native replacement frames. Translators can use a different packet ID.
    fn retain_replacement_column(
        &self,
        terrain: &mut PreparedTerrain<TranslatedPacket>,
        pos: Vector2<i32>,
        dimension: i32,
    ) -> bool {
        use sculith_protocol::bedrock::client::level_chunk::CLevelChunkPayload;

        let extras = &terrain.packet.1;
        if !self.is_current_protocol() {
            return !extras.is_empty();
        }
        let replacement = extras.iter().find_map(|frame| {
            let mut data = frame.as_ref();
            if VarUInt::read(&mut data).ok()?.0 != CLevelChunk::PACKET_ID as u32 {
                return None;
            }
            let column = CLevelChunkPayload::read_slice(&mut data).ok()?;
            (column.chunk_x.0 == pos.x
                && column.chunk_z.0 == pos.y
                && column.dimension.0 == dimension
                && data.is_empty())
            .then_some(column)
        });
        terrain.blobs.retain(|(hash, _)| {
            replacement
                .as_ref()
                .is_some_and(|chunk| chunk.cache_enabled && chunk.blob_hashes.contains(hash))
        });
        replacement.is_some()
    }

    fn queue_translated_chunks(
        &self,
        world: &crate::world::World,
        chunks: &[SyncChunk],
        translated_chunks: Vec<Option<PreparedTerrain<TranslatedPacket>>>,
        tracked: Option<TrackedTerrain<'_>>,
        outcome: &mut ChunkSendOutcome,
    ) {
        for (chunk, translated) in chunks.iter().zip(translated_chunks) {
            let pos = Vector2::new(chunk.x, chunk.z);
            if tracked.is_some_and(|view| !view.admits(pos)) {
                continue;
            }
            let Some(mut terrain) = translated else {
                outcome.failed.push((pos, DeliveryFailure::Unencodable));
                continue;
            };
            let revision = terrain.revision;
            let actor_revision = terrain.actor_revision;
            // Extras still have to follow the plugin's ordering and queue budget.
            let has_column = terrain.packet.0.is_some()
                || self.retain_replacement_column(
                    &mut terrain,
                    pos,
                    crate::entity::player::bedrock_dimension_id(&world.dimension),
                );
            let queue = || {
                if !has_column && terrain.packet.1.is_empty() {
                    return Err(DeliveryFailure::Cancelled);
                }
                self.queue_terrain_chunk(terrain, tracked.is_some())?;
                has_column.then_some(()).ok_or(DeliveryFailure::Cancelled)
            };
            let delivery = if tracked.is_some() {
                world
                    .level
                    .try_with_current_terrain(chunk, revision, || {
                        chunk.try_with_current_block_actors(actor_revision, queue)
                    })
                    .flatten()
                    .unwrap_or(Err(DeliveryFailure::Deferred))
            } else {
                queue()
            };
            match delivery {
                Ok(()) => outcome.sent.push(pos),
                Err(failure) => outcome.failed.push((pos, failure)),
            }
        }
    }

    fn queue_terrain_chunk(
        &self,
        terrain: PreparedTerrain<TranslatedPacket>,
        tracked: bool,
    ) -> Result<(), DeliveryFailure> {
        let (packet, extras) = terrain.packet;
        let bytes = packet
            .iter()
            .chain(&extras)
            .try_fold(0usize, |total, packet| total.checked_add(packet.len()))
            .filter(|&total| total <= MAX_PENDING_BYTES)
            .ok_or(DeliveryFailure::Unencodable)?;
        let limit = if tracked {
            // A single large column can be admitted when the queue is empty.
            TERRAIN_QUEUE_BYTES.max(bytes)
        } else {
            MAX_PENDING_BYTES
        };
        // A cache reply can arrive as soon as the writer takes a frame.
        // Keep admission and publication under the same guard as cache replies.
        let cache = (bytes != 0 && !terrain.blobs.is_empty()).then(|| {
            self.blob_cache
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
        });
        if self.is_closed()
            || cache
                .as_ref()
                .is_some_and(|cache| !cache.can_store(terrain.blobs.iter()))
            || (bytes != 0 && !try_reserve_pending_bytes(&self.pending_bytes, bytes, limit))
        {
            return Err(DeliveryFailure::Deferred);
        }
        let mut remaining = bytes;
        for packet in packet.into_iter().chain(extras) {
            let length = packet.len();
            remaining -= length;
            if !self.queue_outgoing(OutgoingPacket::normal(packet), length) {
                decrement_pending_bytes(&self.pending_bytes, remaining);
                return Err(DeliveryFailure::Deferred);
            }
        }
        if let Some(mut cache) = cache {
            cache.store_promised(terrain.blobs);
        }
        tracing::trace!(
            target: "sculith::terrain",
            edition = "bedrock",
            phase = "queue",
            connection = self.id,
            columns = 1,
            payload_bytes = bytes,
            "Terrain accepted by the writer queue"
        );
        Ok(())
    }

    pub fn set_player(&self, player: Arc<Player>) {
        self.player.store(Arc::new(Some(player)));
    }

    pub fn clear_player(&self) {
        self.player.store(Arc::new(None));
        self.clear_terrain_loads();
        self.forget_camera_attachment();
        rejoin_respawn::forget(self);
        holder_completions::unsubscribe(self);
        ticking_area_completions::unsubscribe(self);
        if let Some(server) = self.server.upgrade() {
            server.plugin_manager.command_choices.unsubscribe(self.id);
        }
    }

    pub(crate) fn is_current_protocol(&self) -> bool {
        self.current_protocol().is_some()
    }

    fn current_protocol(&self) -> Option<u32> {
        let protocol = self.protocol_version.load(Ordering::Relaxed);
        (protocol == 0 || sculith_world::is_native_bedrock_protocol(protocol)).then_some(protocol)
    }

    pub(crate) fn scoreboard_hud(&self) -> &std::sync::OnceLock<std::sync::Mutex<Hud>> {
        &self.activity.scoreboard_hud
    }

    pub(crate) fn has_personal_scoreboard_hud(&self) -> bool {
        self.activity
            .personal_scoreboard_hud
            .load(Ordering::Acquire)
    }

    pub(crate) fn set_personal_scoreboard_hud(&self, personal: bool) {
        self.activity
            .personal_scoreboard_hud
            .store(personal, Ordering::Release);
    }

    pub(crate) fn start_scoreboard_delivery(self: &Arc<Self>) -> bool {
        // Start the worker in the executable even when a native library queues a frame.
        (self.activity.start_scoreboard_delivery)(self)
    }

    /// Serialized by the player's abilities and hunger lock.
    pub(crate) fn claim_food_drain(&self, deadline: Option<crate::server::TickDeadline>) -> bool {
        crate::server::TickDeadline::claim(&self.activity.last_food_drain, deadline)
    }

    pub(crate) fn claim_food_regeneration(
        &self,
        deadline: Option<crate::server::TickDeadline>,
    ) -> bool {
        crate::server::TickDeadline::claim(&self.activity.last_food_regeneration, deadline)
    }

    /// The caller holds the player's abilities lock for the entire food edit.
    pub(crate) fn commit_regional_regeneration(
        &self,
        deadline: crate::server::TickDeadline,
        spends_exhaustion: bool,
        apply: impl FnOnce() -> bool,
    ) -> bool {
        let available = |clock: &AtomicCell<Option<Instant>>| {
            clock
                .load()
                .is_none_or(|previous| deadline.follows(previous))
        };
        if !available(&self.activity.last_food_regeneration)
            || spends_exhaustion && !available(&self.activity.last_food_drain)
            || !apply()
        {
            return false;
        }
        self.activity
            .last_food_regeneration
            .store(Some(deadline.at));
        if spends_exhaustion {
            self.activity.last_food_drain.store(Some(deadline.at));
        }
        true
    }

    pub(crate) fn mark_regional_food_dirty(&self) {
        self.activity
            .regional_food_dirty
            .store(true, Ordering::Release);
    }

    pub(crate) fn take_regional_food_dirty(&self) -> bool {
        self.activity
            .regional_food_dirty
            .swap(false, Ordering::AcqRel)
    }

    /// Serialized by the player's living entity edit guard.
    pub(crate) fn breath_deadline(&self) -> &AtomicCell<Option<Instant>> {
        &self.activity.last_breath_step
    }

    pub(crate) fn mark_regional_air_dirty(&self) {
        self.activity
            .regional_air_dirty
            .store(true, Ordering::Release);
    }

    pub(crate) fn take_regional_air_dirty(&self) -> bool {
        self.activity
            .regional_air_dirty
            .swap(false, Ordering::AcqRel)
    }

    /// The server and the player if plugins have to see this packet.
    fn sent_event_target(
        &self,
        packet_data: &Bytes,
        observe: bool,
    ) -> Option<(Arc<Server>, Arc<Player>)> {
        let current_version = self.is_current_protocol();
        if current_version && !observe {
            return None;
        }
        let player_guard = self.player.load();
        let player = (**player_guard).as_ref()?;
        let server = {
            let world = player.living_entity.entity.world.load();
            world.server.upgrade().or_else(|| self.server.upgrade())
        }?;
        let (packet_id, _) = split_raw_packet(packet_data)?;
        server
            .plugin_manager
            .observes_packet::<PacketSentEvent>(PacketType::bedrock(packet_id.into()))
            .then(|| (server, player.clone()))
    }

    fn prepare_play_sent_event(
        &self,
        packet_data: &Bytes,
        observe: bool,
    ) -> Option<(Arc<Server>, PacketSentEvent)> {
        let (server, player) = self.sent_event_target(packet_data, observe)?;
        let (packet_id, payload) = split_raw_packet(packet_data)?;
        let event = PacketSentEvent::new_raw(player, i32::from(packet_id), payload);
        Some((server, event))
    }

    fn finish_play_sent_event(packet_data: Bytes, event: &PacketSentEvent) -> TranslatedPacket {
        let extras = event
            .extra_packets
            .iter()
            .filter_map(|(id, payload)| frame_raw_packet(*id, payload))
            .collect();
        if event.cancelled {
            return (None, extras);
        }
        if split_raw_packet(&packet_data).is_some_and(|(id, payload)| {
            event.packet_id == i32::from(id) && event.payload == payload
        }) {
            return (Some(packet_data), extras);
        }
        (frame_raw_packet(event.packet_id, &event.payload), extras)
    }

    fn prepare_connection_sent_event(
        &self,
        packet_data: &Bytes,
    ) -> Option<(Arc<Server>, BedrockConnectionPacketSentEvent)> {
        if self.player.load().is_some() {
            return None;
        }
        let server = self.server.upgrade()?;
        if !server
            .plugin_manager
            .has_handlers::<BedrockConnectionPacketSentEvent>()
        {
            return None;
        }
        let (packet_id, payload) = split_raw_packet(packet_data)?;
        let event = BedrockConnectionPacketSentEvent::new(
            self.id,
            self.protocol_version.load(Ordering::Relaxed),
            self.version.load(),
            i32::from(packet_id),
            payload,
        );
        Some((server, event))
    }

    fn finish_connection_sent_event(event: &BedrockConnectionPacketSentEvent) -> TranslatedPacket {
        let extras = event
            .extra_packets
            .iter()
            .filter_map(|(id, payload)| frame_raw_packet(*id, payload))
            .collect();
        if event.cancelled {
            return (None, extras);
        }
        (frame_raw_packet(event.packet_id, &event.payload), extras)
    }

    /// Runs the packet callbacks right away. The caller must not hold a lock
    /// that one of them can need.
    fn translate_outgoing(&self, packet_data: Bytes, observe: bool) -> TranslatedPacket {
        self.translate_blocking(packet_data, observe, true)
    }

    /// With `in_turn` the packets before this one go through their callbacks first.
    fn translate_blocking(
        &self,
        packet_data: Bytes,
        observe: bool,
        in_turn: bool,
    ) -> TranslatedPacket {
        if let Some((server, mut event)) = self.prepare_play_sent_event(&packet_data, observe) {
            if in_turn {
                self.sent_events.wait_for_turn(&server);
            }
            server.plugin_manager.fire_blocking(&server, &mut event);
            return Self::finish_play_sent_event(packet_data, &event);
        }
        self.translate_before_play(packet_data)
    }

    /// Runs the callbacks of a packet that is sent before the player exists.
    fn translate_before_play(&self, packet_data: Bytes) -> TranslatedPacket {
        if let Some((server, mut event)) = self.prepare_connection_sent_event(&packet_data) {
            server.plugin_manager.fire_blocking(&server, &mut event);
            return Self::finish_connection_sent_event(&event);
        }
        (Some(packet_data), Vec::new())
    }

    pub(crate) async fn translate_outgoing_async(
        &self,
        packet_data: Bytes,
        observe: bool,
    ) -> TranslatedPacket {
        self.translate_async(packet_data, observe, true).await
    }

    async fn translate_async(
        &self,
        packet_data: Bytes,
        observe: bool,
        in_turn: bool,
    ) -> TranslatedPacket {
        if self.sent_events.is_too_deep() {
            return (
                sent_events::Connection::without_callbacks(self, packet_data),
                Vec::new(),
            );
        }
        if let Some((server, mut event)) = self.prepare_play_sent_event(&packet_data, observe) {
            if in_turn {
                self.sent_events.turn(&server).await;
            }
            server.plugin_manager.fire(&server, &mut event).await;
            return Self::finish_play_sent_event(packet_data, &event);
        }
        if let Some((server, mut event)) = self.prepare_connection_sent_event(&packet_data) {
            server.plugin_manager.fire(&server, &mut event).await;
            return Self::finish_connection_sent_event(&event);
        }
        (Some(packet_data), Vec::new())
    }

    fn reserve_bytes(&self, packet_len: usize) -> Option<usize> {
        if self.is_closed() {
            return None;
        }
        let prev_bytes = self.pending_bytes.fetch_add(packet_len, Ordering::AcqRel);
        let new_bytes = prev_bytes.saturating_add(packet_len);

        if new_bytes > MAX_PENDING_BYTES {
            decrement_pending_bytes(&self.pending_bytes, packet_len);
            if !self.is_closed() {
                warn!(
                    "Bedrock client {} outbound packet buffer overflow ({} bytes > {} bytes). Closing connection.",
                    self.address, new_bytes, MAX_PENDING_BYTES
                );
                self.closing.close();
            }
            return None;
        }
        Some(packet_len)
    }

    pub(crate) fn reserve_deferred_play_packet(&self, data: Bytes) -> Option<DeferredPlayPacket> {
        // Small frames also consume a queue entry while a packet handler is pending.
        let reserved = self.reserve_bytes(data.len().max(64))?;
        Some(DeferredPlayPacket {
            data,
            pending_bytes: self.pending_bytes.clone(),
            reserved,
        })
    }

    /// Keeps the order with packets that wait for plugins.
    fn queue_outgoing(&self, packet: OutgoingPacket, packet_len: usize) -> bool {
        self.sent_events.follow(packet, packet_len, |packet| {
            self.send_outgoing(packet, packet_len)
        })
    }

    fn send_outgoing(&self, packet: OutgoingPacket, packet_len: usize) -> bool {
        if outgoing_timing::enabled(self.id) {
            return self.queue_outgoing_sampled(packet, packet_len);
        }
        self.publish_outgoing(packet, packet_len)
    }

    fn publish_outgoing(&self, packet: OutgoingPacket, packet_len: usize) -> bool {
        if let Err(err) = self
            .outgoing_packet_queue_send
            .send_classified(packet, ordinary_pose)
        {
            self.rollback_outgoing(packet_len, err);
            return false;
        }
        true
    }

    #[cold]
    #[inline(never)]
    fn queue_outgoing_sampled(&self, packet: OutgoingPacket, packet_len: usize) -> bool {
        let timing = outgoing_timing::QueuedSpawn::sample_enabled(&packet.data);
        let queued = self.publish_outgoing(packet, packet_len);
        if queued && let Some(timing) = timing {
            timing.record_queued(self.id);
        }
        queued
    }

    #[cold]
    #[inline(never)]
    fn rollback_outgoing(&self, packet_len: usize, err: SendError<OutgoingPacket>) {
        decrement_pending_bytes(&self.pending_bytes, packet_len);
        if !self.is_closed() {
            error!("Failed to add packet to the outgoing packet queue for client: {err}");
        }
        drop(err);
    }

    fn queue_extra_packets(&self, extras: Vec<Bytes>) -> bool {
        for extra in extras {
            let Some(packet_len) = self.reserve_bytes(extra.len()) else {
                return false;
            };
            if !self.queue_outgoing(OutgoingPacket::normal(extra), packet_len) {
                return false;
            }
        }
        !self.is_closed()
    }

    pub(crate) fn queue_translated_packet(&self, packet_data: Bytes, extras: Vec<Bytes>) -> bool {
        let packet_data = self.encode_native_frame(packet_data);
        let Some(packet_len) = self.reserve_bytes(packet_data.len()) else {
            return false;
        };
        if !self.queue_outgoing(OutgoingPacket::normal(packet_data), packet_len) {
            return false;
        }
        if !extras.is_empty() {
            self.queue_extra_packets(extras);
        }
        true
    }

    pub(crate) fn observes_play_packets(&self) -> bool {
        self.observes_play_packets_with_server(None)
    }

    pub(crate) fn observes_play_packets_with_server(&self, server: Option<&Server>) -> bool {
        if let Some(server) = server
            && std::ptr::eq(self.server.as_ptr(), server)
        {
            return server.plugin_manager.has_handlers::<PacketSentEvent>();
        }
        self.server
            .upgrade()
            .is_none_or(|server| server.plugin_manager.has_handlers::<PacketSentEvent>())
    }

    /// The skin entry must reach the same ordered channel before `AddPlayer`. A
    /// changed skin or a reconnected player produces a fresh shared Bytes allocation.
    pub(crate) fn ensure_listed(&self, subject: &Player) -> bool {
        let Ok(bytes) = subject.bedrock_roster_bytes() else {
            return false;
        };
        let id = subject.gameprofile.id;
        if self.is_closed() {
            return false;
        }
        if !self.is_current_protocol()
            || self.player.load().is_none()
            || self.observes_play_packets()
        {
            self.forget_listed(id);
            return self.try_enqueue_packet_data(bytes);
        }
        let mut known = self
            .listed_players
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if known
            .get(&id)
            .is_some_and(|prior| prior.as_ptr() == bytes.as_ptr())
        {
            return true;
        }
        if self.queue_translated_packet(bytes.clone(), Vec::new()) {
            known.insert(id, bytes);
            return true;
        }
        false
    }

    pub(crate) fn forget_listed(&self, id: uuid::Uuid) {
        self.listed_players
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&id);
    }

    pub async fn enqueue_packet(&self, packet_data: Bytes) {
        self.enqueue_packet_data(packet_data).await;
    }

    pub fn try_enqueue_packet(&self, packet_data: Bytes) {
        self.try_enqueue_packet_data(packet_data);
    }

    /// Queues a clientbound packet to be sent to the connected client.
    pub async fn enqueue_packet_data(&self, packet_data: Bytes) -> bool {
        if self.player.load().is_some() {
            return self.try_enqueue_packet_data(packet_data);
        }
        if self.is_closed() {
            return false;
        }
        let translated = self.translate_outgoing_async(packet_data, true).await;
        self.queue_play_translation(translated)
    }

    /// Run packet callbacks before taking the sender lock. Even a cancelled
    /// publisher can carry extras which must still be queued in order.
    pub(crate) async fn prepare_chunk_publisher(
        &self,
        view: &CNetworkChunkPublisherUpdate,
    ) -> Option<(TranslatedPacket, bool)> {
        if self.is_closed() {
            return None;
        }
        let packet = self.serialize_packet(view).ok()?;
        let translated = self.translate_outgoing_async(packet.clone(), true).await;
        let mut frames = translated.0.iter().chain(&translated.1);
        let published = if self.is_current_protocol() {
            // A hook may replace the primary frame or append a second publisher.
            // The client uses the last publisher before the terrain starts.
            frames
                .rev()
                .find_map(|frame| {
                    if frame == &packet {
                        return Some(true);
                    }
                    let mut data = frame.as_ref();
                    let id = VarUInt::read(&mut data).ok()?;
                    (id.0 == CNetworkChunkPublisherUpdate::PACKET_ID as u32).then(|| {
                        CNetworkChunkPublisherUpdate::read(&mut data).is_ok_and(|replacement| {
                            replacement.pos_for_view == view.pos_for_view
                                && replacement.new_radius == view.new_radius
                                && data.is_empty()
                        })
                    })
                })
                .unwrap_or(false)
        } else {
            // A translator may emit a different packet ID for the negotiated layout.
            frames.next().is_some()
        };
        Some((translated, published))
    }

    pub(crate) fn queue_play_translation(&self, (packet_data, extras): TranslatedPacket) -> bool {
        match packet_data {
            Some(packet_data) => self.queue_translated_packet(packet_data, extras),
            None => self.queue_extra_packets(extras),
        }
    }

    pub(crate) fn try_enqueue_player_spawn(&self, spawn: &CAddPlayer) -> bool {
        if self.is_closed() {
            return false;
        }
        let Ok(packet_data) = self.serialize_packet(spawn) else {
            return false;
        };
        let translated = self.translate_outgoing(packet_data.clone(), true);
        let mut frames = translated.0.iter().chain(&translated.1);
        let has_spawn = if self.is_current_protocol() {
            frames.any(|frame| {
                (frame.as_ptr() == packet_data.as_ptr() && frame.len() == packet_data.len())
                    || matches_player_spawn(frame, spawn)
            })
        } else {
            // The registered translator supplies the negotiated version's spawn layout.
            frames.next().is_some()
        };
        self.queue_play_translation(translated) && has_spawn
    }

    pub(crate) fn packet_observer_hint(&self) -> Option<PacketObserverHint<'_>> {
        PacketObserverHint::capture(&self.server)
    }

    pub(crate) fn try_enqueue_broadcast(
        &self,
        packet: Bytes,
        hint: Option<&PacketObserverHint<'_>>,
    ) -> bool {
        if self.can_share_broadcast(hint) {
            return self.queue_translated_packet(packet, Vec::new());
        }
        self.try_enqueue_packet_data(packet)
    }

    /// Arrows cannot push a player on contact. Keep that distinction at
    /// enqueue time, before a push and a hit become the same wire packet.
    pub(crate) fn enqueue_collision_push(
        &self,
        motion: &sculith_protocol::bedrock::client::CSetActorMotion,
    ) {
        if self.pending_bytes.load(Ordering::Relaxed) <= MAX_BATCH_FRAME_BYTES
            || motion.tick.0 == 0
            || self.native_viewer_id() != Some(motion.target_runtime_id.0)
            || !self.can_share_broadcast(self.packet_observer_hint().as_ref())
        {
            self.try_enqueue_client_packet(motion);
            return;
        }
        let data = match self.serialize_packet(motion) {
            Ok(data) => self.encode_native_frame(data),
            Err(err) => {
                error!("Failed to serialize a Bedrock collision push: {err}");
                return;
            }
        };
        let Some(reserved) = self.reserve_bytes(data.len()) else {
            return;
        };
        // A push waiting for earlier plugin callbacks keeps ordinary FIFO
        // order. Only a direct enqueue can pass a stationary spawn group.
        self.sent_events
            .follow(OutgoingPacket::normal(data), reserved, |packet| {
                if let Err(err) = self
                    .outgoing_packet_queue_send
                    .send_collision_push(packet.data)
                {
                    self.rollback_outgoing(reserved, err);
                    return false;
                }
                true
            });
    }

    /// Retain separate packet boundaries so remote poses can share the
    /// writer's existing motion deadline. Translated and observed connections
    /// must process every packet, even after cancellation of a previous one.
    pub(crate) fn enqueue_watcher_velocities(
        &self,
        frames: impl Iterator<Item = Bytes>,
        observers: Option<&PacketObserverHint<'_>>,
        scratch: &mut Vec<OutgoingPacket>,
    ) {
        if !self.can_share_broadcast(observers)
            || outgoing_timing::enabled(self.id)
            || self.sent_events.is_busy()
        {
            for frame in frames {
                self.try_enqueue_broadcast(frame, observers);
            }
            return;
        }
        scratch.clear();
        // The sender serializes only SetActorMotion here. Both Bedrock
        // layouts use its original bytes, including the runtime ID and tick.
        scratch.extend(frames.map(OutgoingPacket::normal));
        // At most 64 fixed-size actor motions. A failed reservation closes
        // this connection only, as with the individual packet path.
        let bytes = scratch.iter().map(|packet| packet.data.len()).sum();
        if !scratch.is_empty()
            && let Some(reserved) = self.reserve_bytes(bytes)
            && let Err(error) = self
                .outgoing_packet_queue_send
                .send_classified_batch(scratch, ordinary_pose)
        {
            self.rollback_outgoing(reserved, error);
        }
    }

    pub(crate) fn can_share_broadcast(&self, hint: Option<&PacketObserverHint<'_>>) -> bool {
        // A stale audience may contain a player that already changed worlds.
        // Only bypass hooks for a live owner with the same current handler map.
        let Some(hint) = hint else {
            return false;
        };
        self.is_current_protocol()
            && self.player.load().as_deref().is_some_and(|player| {
                let world = player.living_entity.entity.world.load();
                world.server.strong_count() != 0
                    && hint.has_packet_observers(&world.server) == Some(false)
            })
    }

    /// `false` when the packet was dropped instead of queued. Packet callbacks
    /// run later, so the caller may hold any lock.
    pub fn try_enqueue_packet_data(&self, packet_data: Bytes) -> bool {
        self.try_enqueue_packet_data_inner(packet_data, true)
    }

    /// Ordinary packets allow observers to cancel the original and send
    /// unrelated extras. Updating a player's book requires the book itself.
    pub(crate) fn try_enqueue_recipe_book(&self, data: Bytes) -> bool {
        if self.is_closed() {
            return false;
        }
        let (primary, extras) = self.translate_outgoing(data, true);
        let Some(frame) = primary else {
            self.queue_extra_packets(extras);
            return false;
        };
        let is_book = split_raw_packet(&frame)
            .is_some_and(|(id, _)| i32::from(id) == sculith_data::bedrock_packet::CRAFTING_DATA);
        self.queue_translated_packet(frame, extras) && is_book
    }

    pub(crate) fn try_enqueue_command_catalog(
        &self,
        packet_data: Bytes,
        server: &Server,
        connection: &Arc<crate::net::ClientPlatform>,
        choices: &CommandCatalogChoices<'_>,
    ) -> bool {
        if !self.is_current_protocol() {
            return self.try_enqueue_packet_data(packet_data);
        }
        if self.is_closed() {
            return false;
        }
        let (translated, extras) = self.translate_outgoing(packet_data.clone(), true);
        // A packet observer can replace the catalog or take over the dynamic choices.
        let tag_values = choices.tag_values.filter(|values| {
            translated.as_ref().is_some_and(|catalog| {
                (catalog.as_ptr() == packet_data.as_ptr() && catalog.len() == packet_data.len())
                    || retains_command_choices(
                        catalog.as_ref(),
                        crate::server::tag_completions::TAG_VALUES_ENUM_NAME,
                        values,
                    )
            })
        });
        let retains = |name: &str, values: &[String]| {
            translated.as_ref().is_some_and(|catalog| {
                retains_queued_command_choices(&packet_data, catalog, &extras, name, values)
            })
        };
        let has_holders = choices
            .holder_values
            .is_some_and(|values| retains(ScoreboardCompletion::Holder.name(), values));
        let has_names =
            choices.ticking_area_names && retains(ticking_area_completions::ENUM_NAME, &[]);
        let plugin_lists = std::array::from_fn(|index| {
            choices.plugin_lists[index]
                && retains(crate::command::client_suggestions::PLUGIN_ENUMS[index], &[])
        });
        if (has_holders || has_names || plugin_lists.contains(&true))
            && self
                .player
                .load()
                .as_deref()
                .is_none_or(|player| player.permission_lvl.load() != choices.permission)
        {
            return false;
        }
        let client = connection.bedrock();
        // A late observer cancellation must pass the permission check before replacing subscriptions.
        let enqueue_packets = || match translated {
            Some(catalog) => self.queue_translated_packet(catalog, extras),
            None => self.queue_extra_packets(extras),
        };
        let enqueue = || {
            server
                .tag_completions
                .queue_catalog(connection, self, tag_values, || {
                    if let Some(client) = client {
                        holder_completions::queue_catalog(
                            client,
                            has_holders,
                            choices.permission,
                            enqueue_packets,
                        )
                    } else {
                        enqueue_packets()
                    }
                })
        };
        if let Some(client) = client {
            server.plugin_manager.command_choices.queue_catalog(
                server,
                client,
                plugin_lists,
                || {
                    ticking_area_completions::queue_catalog(
                        client,
                        has_names,
                        choices.permission,
                        enqueue,
                    )
                },
            )
        } else {
            enqueue()
        }
    }

    /// Like [`Self::try_enqueue_packet_data`] without firing `PacketSentEvent` on current-version
    /// clients, while still running version translation for legacy clients.
    pub fn try_enqueue_packet_data_unobserved(&self, packet_data: Bytes) -> bool {
        self.try_enqueue_packet_data_inner(packet_data, false)
    }

    /// One regional pose, after the caller has ruled out play packet observers.
    /// Both supported layouts use the same `MovePlayer` wire format.
    pub(crate) fn regional_player_move(
        movement: &sculith_protocol::bedrock::client::CMovePlayer,
    ) -> impl FnMut(&Self) -> bool {
        use sculith_world::{BEDROCK_26_63_PROTOCOL, BEDROCK_26_70_PROTOCOL};

        let mut frame = None;
        move |client| {
            let Some(protocol) = client.current_protocol() else {
                return false;
            };
            let Ok(data) = frame.get_or_insert_with(|| client.serialize_packet(movement)) else {
                return false;
            };
            if !matches!(protocol, BEDROCK_26_63_PROTOCOL | BEDROCK_26_70_PROTOCOL)
                || client.player.load().is_none()
            {
                // An unbound connection can still have connection-level packet hooks.
                return client.try_enqueue_packet_data_unobserved(data.clone());
            }
            let Some(bytes) = client.reserve_bytes(data.len()) else {
                return false;
            };
            client.queue_outgoing(OutgoingPacket::normal(data.clone()), bytes)
        }
    }

    pub(crate) fn belongs_to_server(&self, server: &Server) -> bool {
        std::ptr::eq(self.server.as_ptr(), server)
    }

    pub(crate) fn prepare_initial_actors<'a>(
        &self,
        data: impl Iterator<Item = Option<&'a Bytes>>,
    ) -> Option<ActorBatch> {
        self.prepare_actor_batch(data, is_actor_spawn)
    }

    fn prepare_actor_batch<'a>(
        &self,
        data: impl Iterator<Item = Option<&'a Bytes>>,
        accepts: fn(&[u8]) -> bool,
    ) -> Option<ActorBatch> {
        let winter_layout = self.uses_26_70_layout();
        let mut frames = Vec::with_capacity(data.size_hint().0);
        let mut byte_len = 0usize;
        for frame in data {
            let frame = frame?;
            if !accepts(frame) {
                return None;
            }
            let packet = self.encode_native_frame(frame.clone());
            byte_len = byte_len.checked_add(packet.len())?;
            frames.push(packet);
        }
        if frames.is_empty() {
            return None;
        }
        let frames = Arc::from(frames);
        Some(ActorBatch {
            shared: shared_spawns::Spawns::prepare(&frames, byte_len),
            frames,
            byte_len,
            winter_layout,
        })
    }

    /// Keep the individual `RemoveActor` frames in command order. An attached
    /// camera must detach immediately before its own actor leaves the client.
    pub(crate) fn actor_removals(
        frames: &[(i32, Bytes)],
        hint: Option<&PacketObserverHint<'_>>,
    ) -> impl FnMut(&Self) {
        let mut layouts = [None, None];
        let mut delivery = ActorDelivery::begin(frames.len());
        move |client| {
            if client.activity.camera_attachment.get().is_none() && client.can_share_broadcast(hint)
            {
                let cached = &mut layouts[usize::from(client.uses_26_70_layout())];
                if cached.is_none() {
                    *cached = client.prepare_actor_batch(
                        frames.iter().map(|(_, data)| Some(data)),
                        is_canonical_actor_removal,
                    );
                }
                if let Some(group) = cached
                    && client.try_enqueue_actor_batch(group, &mut delivery)
                {
                    return;
                }
            }
            for (id, frame) in frames {
                client.retire_camera_attachment(Some(*id));
                client.try_enqueue_broadcast(frame.clone(), hint);
            }
        }
    }

    /// Only share the batch when no packet hooks are active. Tracing samples
    /// individual actors with the single timestamp of their queue entry.
    pub(crate) fn try_enqueue_actor_batch(
        &self,
        group: &ActorBatch,
        delivery: &mut ActorDelivery,
    ) -> bool {
        if !self.is_current_protocol()
            || group.winter_layout != self.uses_26_70_layout()
            || self.sent_events.is_busy()
        {
            return false;
        }
        let Some(bytes) = self.reserve_bytes(group.byte_len) else {
            return false;
        };
        let queued_ns = outgoing_timing::enabled(self.id).then(outgoing_timing::unix_ns);
        if let Err(err) = self.outgoing_packet_queue_send.send_group(
            &group.frames,
            group.shared.as_ref(),
            delivery,
        ) {
            self.rollback_outgoing(bytes, err);
            return false;
        }
        if let Some(queued_ns) = queued_ns {
            outgoing_timing::record_group(self.id, &group.frames, queued_ns);
        }
        true
    }

    /// Direct enqueue for current-version Play packets when the caller already verified no
    /// packet or connection observers apply.
    pub(crate) fn try_enqueue_play_packet_unobserved(&self, packet_data: Bytes) -> bool {
        if self.is_current_protocol() {
            return self.queue_translated_packet(packet_data, Vec::new());
        }
        self.try_enqueue_packet_data_unobserved(packet_data)
    }

    /// Queues an already-formatted raw Bedrock packet (`packet_id` + client-version `payload`)
    /// directly onto the wire queue without firing `PacketSentEvent`.
    pub fn try_enqueue_raw_packet_direct(&self, packet_id: u16, payload: &[u8]) -> bool {
        let Some(packet_data) = frame_raw_packet(i32::from(packet_id), payload) else {
            return false;
        };
        let Some(packet_len) = self.reserve_bytes(packet_data.len()) else {
            return false;
        };
        self.queue_outgoing(OutgoingPacket::normal(packet_data), packet_len)
    }

    fn try_enqueue_packet_data_inner(&self, packet_data: Bytes, observe: bool) -> bool {
        if !observe && self.is_current_protocol() && self.player.load().is_some() {
            return self.queue_translated_packet(packet_data, Vec::new());
        }
        if self.is_closed() {
            return false;
        }
        if let Some((server, player)) = self.sent_event_target(&packet_data, observe) {
            // Small packets also take up an entry while they wait.
            return self
                .reserve_bytes(packet_data.len().max(64))
                .is_some_and(|reserved| {
                    self.sent_events
                        .defer(&server, &player, packet_data, reserved)
                });
        }
        // Not `translate_outgoing`, which would run callbacks here if a plugin has just registered.
        let translated = self.translate_before_play(packet_data);
        self.queue_play_translation(translated)
    }

    pub fn write_raw_packet<P: BClientPacket>(
        packet: &P,
        mut writer: impl Write,
    ) -> Result<(), Error> {
        VarUInt(P::PACKET_ID as u32).write(&mut writer)?;
        packet.write_packet(writer)
    }

    pub async fn write_game_packet<P: BClientPacket>(
        &self,
        packet: &P,
        write: impl Write,
    ) -> Result<(), Error> {
        let mut packet_payload = Vec::new();
        packet.write_packet(&mut packet_payload)?;

        let encoder = self.network_writer.read().await;
        encoder.write_game_packet(
            P::PACKET_ID as u16,
            SubClient::Main,
            SubClient::Main,
            &packet_payload,
            write,
        )
    }

    pub fn serialize_packet<P: BClientPacket>(&self, packet: &P) -> Result<Bytes, Error> {
        // Avoid growing the buffer while writing the velocity vector.
        // Larger IDs, ticks and teleports can still grow past the hint.
        let capacity = match P::PACKET_ID {
            sculith_data::bedrock_packet::MOVE_PLAYER => 40,
            sculith_data::bedrock_packet::SET_ACTOR_MOTION => 24,
            _ => 0,
        };
        let mut buf = Vec::with_capacity(capacity);
        Self::write_raw_packet(packet, &mut buf)?;
        Ok(buf.into())
    }

    pub async fn send_packet<P: BClientPacket>(&self, packet: &P) {
        match self.serialize_packet(packet) {
            Ok(data) => self.send_game_packet(data).await,
            Err(err) => error!("Failed to serialize Bedrock packet: {err}"),
        }
    }

    pub async fn enqueue_client_packet<P: BClientPacket>(&self, packet: &P) {
        match self.serialize_packet(packet) {
            Ok(data) => self.enqueue_packet(data).await,
            Err(err) => error!("Failed to serialize Bedrock packet: {err}"),
        }
    }

    pub fn try_enqueue_client_packet<P: BClientPacket>(&self, packet: &P) {
        match self.serialize_packet(packet) {
            Ok(data) => self.try_enqueue_packet(data),
            Err(err) => error!("Failed to serialize Bedrock packet: {err}"),
        }
    }

    async fn send_and_wait_translated(
        &self,
        (packet_data, extras): TranslatedPacket,
        queue: fn(&Self, OutgoingPacket, usize) -> bool,
    ) {
        if self.is_closed() {
            return;
        }
        let mut packets = Vec::with_capacity(usize::from(packet_data.is_some()) + extras.len());
        if let Some(packet_data) = packet_data {
            packets.push(self.encode_native_frame(packet_data));
        }
        packets.extend(extras);
        let Some(last_packet) = packets.pop() else {
            return;
        };
        for packet in packets {
            let Some(packet_len) = self.reserve_bytes(packet.len()) else {
                return;
            };
            if !queue(self, OutgoingPacket::normal(packet), packet_len) {
                return;
            }
        }
        let Some(last_len) = self.reserve_bytes(last_packet.len()) else {
            return;
        };
        let (tx, rx) = oneshot::channel();
        if queue(self, OutgoingPacket::priority(last_packet, tx), last_len) {
            let _ = rx.await;
        }
    }

    /// Writes the disconnect packet ahead of everything that waits for plugins,
    /// because closing the connection drops that.
    async fn send_last(&self, packet: &CDisconnect) {
        match self.serialize_packet(packet) {
            Ok(data) => {
                let translated = self.translate_async(data, true, false).await;
                self.send_and_wait_translated(translated, Self::send_outgoing)
                    .await;
            }
            Err(err) => error!("Failed to serialize Bedrock packet: {err}"),
        }
    }

    pub async fn send_game_packet(&self, packet_data: Bytes) {
        if self.is_closed() {
            return;
        }
        if self
            .server
            .upgrade()
            .is_some_and(|server| self.sent_events.is_behind_caller(&server))
        {
            // The writer gets to this packet only after the caller has returned.
            self.try_enqueue_packet_data(packet_data);
            return;
        }
        let translated = self.translate_outgoing_async(packet_data, true).await;
        self.send_and_wait_translated(translated, Self::queue_outgoing)
            .await;
    }

    pub async fn close(&self) {
        if self.closing.close() {
            self.finish_close().await;
        }
    }

    async fn finish_close(&self) {
        self.clear_terrain_loads();
        rejoin_respawn::forget(self);
        bedrock_hud::forget(self);
        holder_completions::unsubscribe(self);
        ticking_area_completions::unsubscribe(self);
        if let Some(server) = self.server.upgrade() {
            server.tag_completions.unsubscribe(self.id);
            server.plugin_manager.command_choices.unsubscribe(self.id);
        }
        self.session.close().await;
        let mut clients = self.be_clients.lock().await;
        if clients
            .get(&self.address)
            .is_some_and(|c| std::ptr::eq(c.as_ref(), self))
        {
            clients.remove(&self.address);
        }
    }

    pub async fn await_tasks(&self) {
        self.tasks.close();
        self.tasks.wait().await;
    }

    pub fn is_closed(&self) -> bool {
        self.closing.is_closed() || self.session.is_closed()
    }

    pub fn enqueue_spawn_packet(&self, entity: &dyn crate::entity::EntityBase) {
        entity.send_bedrock_spawn_packet(self);
    }

    async fn process_batch(
        self: &Arc<Self>,
        server: &Arc<Server>,
        payload: Bytes,
    ) -> Result<(), Error> {
        let decoder = *self.network_reader.lock().await;
        if self.is_closed() {
            return Ok(());
        }
        let body = decoder
            .decode_nethernet_batch(payload)
            .map_err(Error::other)?;
        let mut cursor = Cursor::new(body);

        while (cursor.position() as usize) < cursor.get_ref().len() {
            let game_packet = decoder.get_game_packet(&mut cursor).map_err(Error::other)?;

            if !self.packet_limiter.check_packet() {
                warn!(
                    "Bedrock client {} exceeded packet rate limit (rate: {}/s)",
                    self.address,
                    self.packet_limiter.max_rate()
                );
                self.kick(
                    DisconnectReason::Kicked,
                    server
                        .advanced_config
                        .networking
                        .bedrock
                        .packet_limiter
                        .kick_message
                        .clone(),
                )
                .await;
                return Err(Error::other("Packet rate limit exceeded"));
            }

            self.handle_game_packet(game_packet).await?;
        }

        Ok(())
    }

    async fn handle_game_packet(&self, packet: RawPacket) -> Result<(), Error> {
        if let Err(err) = self.incoming_game_packet_send.send(packet).await {
            debug!("Failed to send game packet to session task: {err}");
        }
        Ok(())
    }

    async fn translate_incoming_login(
        &self,
        server: &Arc<Server>,
        packet: RawPacket,
    ) -> Option<RawPacket> {
        if !server
            .plugin_manager
            .has_handlers::<BedrockConnectionPacketReceivedEvent>()
        {
            return Some(packet);
        }
        let mut event = BedrockConnectionPacketReceivedEvent::new(
            self.id,
            self.protocol_version.load(Ordering::Relaxed),
            self.version.load(),
            packet.id,
            packet.payload,
        );
        server.plugin_manager.fire(server, &mut event).await;
        (!event.cancelled).then_some(RawPacket {
            id: event.packet_id,
            payload: event.payload,
        })
    }

    pub async fn handle_login_sequence(
        self: &Arc<Self>,
        server: &Arc<Server>,
    ) -> PacketHandlerResult {
        while let Some(packet) = self.get_packet().await {
            // Pre-1.19.30 clients send SLogin directly without SRequestNetworkSettings.
            if self.protocol_version.load(Ordering::Relaxed) == 0
                && packet.id == SLogin::PACKET_ID
                && let Some(bytes) = packet.payload.get(..4)
                && let Ok(bytes) = <[u8; 4]>::try_from(bytes)
            {
                let client_protocol = i32::from_be_bytes(bytes);
                if !self
                    .admit_legacy_login_protocol(client_protocol, server)
                    .await
                {
                    return PacketHandlerResult::Stop;
                }
            }

            let Some(packet) = self.translate_incoming_login(server, packet).await else {
                continue;
            };
            let payload = &mut Cursor::new(&packet.payload);
            match packet.id {
                SRequestNetworkSettings::PACKET_ID => {
                    let packet = match SRequestNetworkSettings::read(payload) {
                        Ok(p) => p,
                        Err(err) => {
                            error!("Failed to read SRequestNetworkSettings: {err}");
                            continue;
                        }
                    };
                    self.session.protocol(packet.client_network_version);
                    if !self.handle_request_network_settings(packet, server).await {
                        self.session.stage("rejected reason=protocol");
                        return PacketHandlerResult::Stop;
                    }
                }
                SLogin::PACKET_ID => {
                    self.session.stage("login_received");
                    let packet = match SLogin::read(payload) {
                        Ok(p) => p,
                        Err(err) => {
                            error!("Failed to read SLogin: {err}");
                            self.kick(DisconnectReason::BadPacket, err.to_string())
                                .await;
                            return PacketHandlerResult::Stop;
                        }
                    };
                    match self.handle_login(packet, server).await {
                        Ok(result) => {
                            self.session.stage(match result {
                                PacketHandlerResult::ReadyToPlay(..) => "login_accepted",
                                PacketHandlerResult::Stop => "login_stopped",
                            });
                            return result;
                        }
                        Err(err) => {
                            self.kick(DisconnectReason::Unknown, err.to_string()).await;
                            return PacketHandlerResult::Stop;
                        }
                    }
                }
                _ => {
                    debug!(
                        "Received unexpected game packet {} during login sequence",
                        packet.id
                    );
                }
            }
        }
        PacketHandlerResult::Stop
    }

    pub async fn progress_player_packets(self: &Arc<Self>, player: &Arc<Player>) {
        self.session.stage("player_registered");
        while let Some(packet) = self.get_packet().await {
            self.enqueue_play_input(player, packet);
        }
    }

    pub fn handle_play_packet(
        self: &Arc<Self>,
        player: &Arc<Player>,
        server: &Arc<Server>,
        packet: &RawPacket,
    ) -> Result<(), Error> {
        let mut spin_attack_prediction = None;
        self.handle_queued_play_packet(player, server, packet, &mut spin_attack_prediction, None)?;
        self.reconcile_spin_attack_prediction(player, spin_attack_prediction);
        Ok(())
    }

    #[allow(clippy::too_many_lines)]
    pub(crate) fn handle_queued_play_packet(
        self: &Arc<Self>,
        player: &Arc<Player>,
        server: &Arc<Server>,
        packet: &RawPacket,
        spin_attack_prediction: &mut Option<bool>,
        commands: Option<PlayerCommandIngress<'_>>,
    ) -> Result<(), Error> {
        let payload = &packet.payload[..];
        let reader = &mut &payload[..];
        match packet.id {
            SClientCacheStatus::PACKET_ID => {
                let packet = self.read_input(|| SClientCacheStatus::read(reader))?;
                self.client_cache_supported
                    .store(packet.is_cache_supported, Ordering::Relaxed);
            }
            SClientCacheBlobStatus::PACKET_ID => {
                let packet = self.read_input(|| SClientCacheBlobStatus::read(reader))?;
                self.handle_client_cache_blob_status(packet);
            }
            SResourcePackClientResponse::PACKET_ID => {
                let packet = self.read_input(|| SResourcePackClientResponse::read(reader))?;
                let client = self.clone();
                let server_c = server.clone();
                server.spawn_task(async move {
                    client
                        .handle_resource_pack_response(packet, &server_c)
                        .await;
                });
            }
            SResourcePackChunkRequest::PACKET_ID => {
                let packet = self.read_input(|| SResourcePackChunkRequest::read(reader))?;
                let client = self.clone();
                let server_c = server.clone();
                server.spawn_task(async move {
                    client
                        .handle_resource_pack_chunk_request(packet, &server_c)
                        .await;
                });
            }
            SPlayerAuthInput::PACKET_ID => {
                let packet = self.read_input(|| SPlayerAuthInput::read(reader))?;
                self.apply_player_auth_input(player, packet, server, spin_attack_prediction, None);
            }
            SMapInfoRequest::PACKET_ID => {
                let request = self.read_input(|| SMapInfoRequest::read(reader))?;
                if reader.is_empty()
                    && let Some(id) = request.map_id()
                {
                    player.request_bedrock_map(server, self, id);
                }
            }
            SRequestChunkRadius::PACKET_ID => {
                let packet = self.read_input(|| SRequestChunkRadius::read(reader))?;
                self.handle_request_chunk_radius(player, &packet);
            }
            SInventoryTransaction::PACKET_ID => {
                let packet = self.read_input(|| SInventoryTransaction::read(reader))?;
                self.handle_inventory_action(player, packet);
            }
            SItemStackRequest::PACKET_ID => {
                let packet = self.read_input(|| SItemStackRequest::read(reader))?;
                self.handle_item_stack_request(player, packet);
            }
            SInteract::PACKET_ID => {
                let packet = self.read_input(|| SInteract::read(reader))?;
                self.handle_interaction(player, &packet);
            }
            SContainerClose::PACKET_ID => {
                let packet = self.read_input(|| SContainerClose::read(reader))?;
                self.handle_container_close(player, &packet);
            }
            SText::PACKET_ID => {
                let text = self.read_input(|| SText::read(reader))?;
                let client = self.clone();
                let player_c = player.clone();
                let server_c = server.clone();
                player.spawn_task(async move {
                    client.handle_chat_message(&server_c, &player_c, text).await;
                });
            }
            SCommandRequest::PACKET_ID => {
                let req = self.read_input(|| SCommandRequest::read(reader))?;
                let command = req.command.strip_prefix('/').unwrap_or(&req.command);
                submit_inbound_player_command(server, player, command, commands);
            }
            SCommandBlockUpdate::PACKET_ID => {
                let update = self.read_input(|| SCommandBlockUpdate::read_slice(reader))?;
                if self.uses_26_70_layout() {
                    // The server owns the output, including whether it contains raw JSON.
                    let _last_output_is_raw_message = bool::read(reader)?;
                }
                play::command_block::apply_update(player, &update);
            }
            SSetLocalPlayerAsInitialized::PACKET_ID => {
                self.handle_set_local_player_as_initialized(
                    player,
                    &self.read_input(|| SSetLocalPlayerAsInitialized::read(reader))?,
                );
            }
            SSetPlayerInventoryOptions::PACKET_ID => {
                let _ = self.read_input(|| SSetPlayerInventoryOptions::read(reader))?;
                // Ignore for now
            }
            SCursorItemDrag::PACKET_ID => {
                self.handle_cursor_drag(
                    player,
                    &self.read_input(|| SCursorItemDrag::read(reader))?,
                );
            }
            SStonecutterSetRecipe::PACKET_ID => {
                let packet = self.read_input(|| SStonecutterSetRecipe::read(reader))?;
                self.handle_stonecutter_set_recipe(player, &packet);
            }
            SMatchmakingCancel::PACKET_ID => {
                let _ = self.read_input(|| SMatchmakingCancel::read(reader))?;
                // Ignore for now
            }
            SRegisterAudioContent::PACKET_ID => {
                let _ = self.read_input(|| SRegisterAudioContent::read(reader))?;
                // Ignore for now
            }
            SPlayerAction::PACKET_ID => {
                let packet = self.read_input(|| SPlayerAction::read(reader))?;
                self.apply_player_action(
                    player,
                    server,
                    packet.action,
                    packet.block_position,
                    spin_attack_prediction,
                );
            }
            SRespawn::PACKET_ID => {
                let packet = self.read_input(|| SRespawn::read(reader))?;
                self.handle_respawn(player, &packet);
            }
            SAnimate::PACKET_ID => {
                self.handle_animate(player, &self.read_input(|| SAnimate::read(reader))?);
            }
            SActorEvent::PACKET_ID => {
                self.handle_actor_event(player, &self.read_input(|| SActorEvent::read(reader))?);
            }
            SEmote::PACKET_ID => {
                self.handle_emote(player, self.read_input(|| SEmote::read_slice(reader))?);
            }
            SEmoteList::PACKET_ID => {
                self.handle_emote_list(player, &self.read_input(|| SEmoteList::read(reader))?);
            }
            SModalFormResponse::PACKET_ID => {
                let form_resp = self.read_input(|| SModalFormResponse::read(reader))?;
                self.handle_modal_form_response(player, server, form_resp);
            }
            // Ignore for now; movement is client authoritative, so there is no prediction to sync
            SLoadingScreen::PACKET_ID | SClientMovementPredictionSync::PACKET_ID => {}
            SBlockPickRequest::PACKET_ID => {
                let packet = self.read_input(|| SBlockPickRequest::read(reader))?;
                self.handle_block_pick_request(player, &packet);
            }
            SActorPickRequest::PACKET_ID => {
                let packet = self.read_input(|| SActorPickRequest::read(reader))?;
                self.handle_actor_pick_request(player, &packet);
            }
            SBlockActorData::PACKET_ID => {
                let packet = self.read_input(|| SBlockActorData::read(reader))?;
                self.handle_block_actor_data(player, &packet);
            }
            SRequestAbility::PACKET_ID => {
                self.handle_request_ability(
                    player,
                    &self.read_input(|| SRequestAbility::read(reader))?,
                );
            }
            NetworkStackLatency::PACKET_ID => {
                self.handle_network_stack_latency(
                    player,
                    self.read_input(|| NetworkStackLatency::read(reader))?,
                );
            }
            SMobEquipment::PACKET_ID => {
                let packet = self.read_input(|| SMobEquipment::read(reader))?;
                self.handle_mob_equipment(server, player, &packet);
            }
            SPlayerHotbar::PACKET_ID => {
                let packet = self.read_input(|| SPlayerHotbar::read(reader))?;
                self.handle_player_hotbar(server, player, &packet);
            }
            SPacketViolationWarning::PACKET_ID => {
                let warning = self.read_input(|| SPacketViolationWarning::read(reader))?;
                warn!(
                    violation_type = warning.violation_type.0,
                    violation_severity = warning.violation_severity.0,
                    violation_packet_id = warning.violation_packet_id.0,
                    violation_context = %warning.violation_context,
                    "Bedrock client rejected a server packet"
                );
            }
            id => {
                if let Some(name) = sculith_data::bedrock_packet::packet_name(id) {
                    debug!(
                        packet_id = id,
                        name, "Bedrock packet has no gameplay handler"
                    );
                } else {
                    warn!(packet_id = id, "Unknown Bedrock packet");
                }
            }
        }
        Ok(())
    }

    pub fn handle_client_cache_blob_status(&self, packet: SClientCacheBlobStatus) {
        self.apply_client_cache_blob_status(packet, true);
    }

    fn apply_client_cache_blob_status(&self, packet: SClientCacheBlobStatus, observe: bool) {
        let mut miss_hashes = packet.miss_hashes;
        let missing_blobs = {
            let mut cache = self
                .blob_cache
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            for hash in packet.hit_hashes {
                cache.remove(hash);
            }
            let mut missing_blobs = Vec::with_capacity(miss_hashes.len());
            miss_hashes.retain(|&hash| {
                let Some(blob) = cache.get(hash) else {
                    warn!("Client requested missing blob {hash:#x} not found in server cache");
                    return false;
                };
                missing_blobs.push(MissingBlobData {
                    blob_id: hash,
                    blob_data: blob.clone(),
                });
                true
            });
            missing_blobs
        };
        if !missing_blobs.is_empty() {
            let packet = CClientCacheMissResponse { missing_blobs };
            match blob_cache::share_blob_reply(packet) {
                Ok(frame) => {
                    let (reply, extras) = self.translate_outgoing(frame.clone(), observe);
                    match reply {
                        Some(reply) if reply == frame => {
                            let mut cache = self
                                .blob_cache
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                            if self.queue_translated_packet(reply, extras) {
                                for hash in miss_hashes {
                                    cache.mark_answered(hash);
                                }
                            }
                        }
                        Some(reply) => {
                            self.queue_translated_packet(reply, extras);
                        }
                        None => {
                            self.queue_extra_packets(extras);
                        }
                    }
                }
                Err(error) => error!("Failed to serialize Bedrock packet: {error}"),
            }
        }
    }

    pub async fn await_close_interrupt(&self) {
        self.closing.wait().await;
    }

    pub async fn get_packet_payload(&self, packet: Vec<u8>) -> Option<Vec<u8>> {
        let mut network_reader = *self.network_reader.lock().await;
        tokio::select! {
            () = self.await_close_interrupt() => {
                debug!("Canceling player packet processing");
                None
            },
            packet_result = network_reader.get_packet_payload(packet) => {
                match packet_result {
                    Ok(packet) => Some(packet),
                    Err(err) => {
                        if !matches!(err, PacketDecodeError::ConnectionClosed) {
                            debug!("Failed to decode packet from client: {err}");
                            let text = format!("Error while reading incoming packet {err}");
                            self.kick(DisconnectReason::BadPacket, text).await;
                        }
                        None
                    }
                }
            }
        }
    }

    #[cfg(test)]
    pub(crate) async fn packets_seen(&self) {
        self.sent_events.passed().await;
    }

    pub fn spawn_task<F>(&self, task: F) -> Option<JoinHandle<F::Output>>
    where
        F: Future + Send + 'static,
        F::Output: Send + 'static,
    {
        if self.closing.is_closed() {
            None
        } else {
            Some(self.tasks.spawn_on(task, &self.rt_handle))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sculith_protocol::bedrock::client::biome_definition_list::CBiomeDefinitionList;

    mod sent_events;

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn pairing_releases_equipment_before_sending_a_consistent_snapshot()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::plugin::{BoxFuture, EventHandler, EventPriority};
        use sculith_data::{
            data_component_impl::EquipmentSlot, entity::EntityType, item::Item,
            item_stack::ItemStack,
        };
        use sculith_inventory::entity_equipment::EntityEquipment;
        use sculith_util::math::vector3::Vector3;

        struct Unequip(Arc<std::sync::Mutex<EntityEquipment>>);
        impl EventHandler<PacketSentEvent> for Unequip {
            fn handle_blocking<'a>(
                &'a self,
                _: &'a Arc<Server>,
                event: &'a mut PacketSentEvent,
            ) -> BoxFuture<'a, ()> {
                Box::pin(async move {
                    // A second observer or a plugin must be able to read the slots
                    // even while the first observer's hand packet is being sent.
                    if event.packet_id == sculith_data::bedrock_packet::MOB_EQUIPMENT {
                        self.0
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .equipment
                            .clear();
                    }
                })
            }
        }

        let root = tempfile::tempdir()?;
        let (server, world, player, client) = play_input_session(&root).await;
        client.set_player(player.clone());
        let actor = crate::entity::r#type::from_type(
            &EntityType::ZOMBIE,
            Vector3::new(6.0, 64.0, 0.0),
            &world,
            uuid::Uuid::new_v4(),
        );
        world.entity_tracker.add_entity(&actor, &world);
        let tracker = world
            .entity_tracker
            .get_tracked_entity(actor.get_entity().entity_id)
            .ok_or("missing tracker")?;
        let living = actor.get_living_entity().ok_or("missing living entity")?;
        let main = ItemStack::new(1, &Item::SNOWBALL);
        let off = ItemStack::new(1, &Item::STICK);
        {
            let mut slots = living
                .entity_equipment
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            slots.put(&EquipmentSlot::MAIN_HAND, main.clone());
            slots.put(&EquipmentSlot::OFF_HAND, off.clone());
            slots.put(
                &EquipmentSlot::HEAD,
                ItemStack::new(1, &Item::DIAMOND_HELMET),
            )
        };
        let legacy = !client.uses_26_70_layout();
        let expected = [
            client.serialize_packet(&living.bedrock_hand_equipment(&main, 0, legacy))?,
            client.serialize_packet(&living.bedrock_hand_equipment(&off, 119, legacy))?,
            client.serialize_packet(&living.bedrock_armor_packet(&[], legacy))?,
        ];
        let mut queue = client
            .outgoing_packet_queue_recv
            .lock()
            .await
            .take()
            .ok_or("missing queue")?;
        while queue.try_recv().is_ok() {}
        server.plugin_manager.register(
            Arc::new(Unequip(living.entity_equipment.clone())),
            EventPriority::Normal,
            true,
        );
        tracker.add_pairing(&player);
        client.packets_seen().await;
        let packets: Vec<_> = std::iter::from_fn(|| queue.try_recv().ok())
            .map(|packet| packet.data)
            .filter(|data| expected.contains(data))
            .collect();
        assert_eq!(packets, expected);
        assert!(
            living
                .entity_equipment
                .try_lock()
                .is_ok_and(|slots| slots.equipment.is_empty())
        );
        world.level.shutdown().await;
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn broadcasts_follow_the_receiving_players_packet_handlers()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::plugin::{BoxFuture, EventHandler, EventPriority};
        use sculith_protocol::bedrock::client::set_time::CSetTime;

        struct CancelTime;
        impl EventHandler<PacketSentEvent> for CancelTime {
            fn handle_blocking<'a>(
                &'a self,
                _: &'a Arc<Server>,
                event: &'a mut PacketSentEvent,
            ) -> BoxFuture<'a, ()> {
                Box::pin(async move {
                    if event.packet_id == sculith_data::bedrock_packet::SET_TIME {
                        event.cancelled = true;
                    }
                })
            }
        }

        let a = tempfile::tempdir()?;
        let b = tempfile::tempdir()?;
        let (source, world, player, first) = play_input_session(&a).await;
        let (destination, next, moved, later) = play_input_session(&b).await;
        first.set_player(player.clone());
        later.set_player(moved.clone());
        // The source still holds the old audience during a transfer.
        world.players.store(Arc::new(vec![player, moved]));
        let mut first_queue = first
            .outgoing_packet_queue_recv
            .lock()
            .await
            .take()
            .ok_or("missing first queue")?;
        let mut later_queue = later
            .outgoing_packet_queue_recv
            .lock()
            .await
            .take()
            .ok_or("missing later queue")?;
        let time = CSetTime::new(1234);
        let encoded = first.serialize_packet(&time)?;
        let drain = |queue: &mut PacketReceiver<OutgoingPacket>| {
            std::iter::from_fn(|| queue.try_recv().ok())
                .map(|packet| packet.data)
                .collect::<Vec<_>>()
        };
        drop(drain(&mut first_queue));
        drop(drain(&mut later_queue));
        world.broadcast_bedrock_all(&time);
        assert_eq!(drain(&mut first_queue), std::slice::from_ref(&encoded));
        assert_eq!(drain(&mut later_queue), std::slice::from_ref(&encoded));

        destination
            .plugin_manager
            .register(Arc::new(CancelTime), EventPriority::Normal, true);
        world.broadcast_bedrock_all(&time);
        later.packets_seen().await;
        assert_eq!(drain(&mut first_queue), [encoded]);
        assert!(drain(&mut later_queue).is_empty());
        world.players.store(Arc::default());
        next.players.store(Arc::default());
        first.clear_player();
        later.clear_player();
        source.shutdown().await;
        destination.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn spawn_observer_lookup_checks_server_identity_and_current_handlers()
    -> std::io::Result<()> {
        use crate::plugin::{EventHandler, EventPriority};

        struct Observer;
        impl EventHandler<PacketSentEvent> for Observer {}

        let directory = tempfile::tempdir()?;
        let (server, _, _, client) = play_input_session(&directory).await;
        assert!(!client.observes_play_packets_with_server(Some(&server)));

        let address = SocketAddr::from((std::net::Ipv4Addr::LOCALHOST, 0));
        let detached = BedrockClient::new(
            2,
            NetherNetSession::test_session(address).await,
            address,
            Arc::default(),
            PacketRateLimiter::new(false, 0.0, 0.0),
            Weak::new(),
        );
        assert!(detached.observes_play_packets_with_server(Some(&server)));
        server
            .plugin_manager
            .register(Arc::new(Observer), EventPriority::Normal, false);
        assert!(client.observes_play_packets_with_server(Some(&server)));

        detached.close().await;
        server.shutdown().await;
        Ok(())
    }

    #[test]
    fn last_queued_catalog_controls_score_holder_updates() -> std::io::Result<()> {
        use sculith_protocol::bedrock::client::{
            CommandPermissionLevel,
            available_commands::{
                CAvailableCommands, CommandData, OverloadData, ParamData, SoftEnumData, arg_flags,
            },
        };
        let make_catalog = |enum_name: &str| -> std::io::Result<Bytes> {
            let packet = CAvailableCommands {
                enum_values: Vec::new(),
                chained_subcommand_values: Vec::new(),
                post_fixes: Vec::new(),
                enum_data: Vec::new(),
                chained_subcommand_data: Vec::new(),
                commands: vec![CommandData {
                    name: "holder_test".to_owned(),
                    description: String::new(),
                    flags: 0,
                    permission_level: CommandPermissionLevel::Any.into(),
                    alias_enum: -1,
                    command_data_chained_subcommand_indexes: Vec::new(),
                    overloads: vec![OverloadData {
                        is_chaining: false,
                        parameter_data: vec![ParamData {
                            name: "holder".to_owned(),
                            parse_symbol: arg_flags::ARG_FLAG_VALID | arg_flags::ARG_FLAG_SOFT_ENUM,
                            is_optional: false,
                            options: 0,
                        }],
                    }],
                }],
                soft_enums: vec![SoftEnumData {
                    enum_name: enum_name.to_owned(),
                    enum_options: Vec::new(),
                }],
                constraints: Vec::new(),
            };
            let mut frame = Vec::new();
            BedrockClient::write_raw_packet(&packet, &mut frame)?;
            Ok(frame.into())
        };
        let original = make_catalog(ScoreboardCompletion::Holder.name())?;
        let replacement = make_catalog("PluginHolderChoices")?;
        assert!(retains_queued_command_choices(
            &original,
            &original,
            &[],
            ScoreboardCompletion::Holder.name(),
            &[]
        ));
        assert!(!retains_queued_command_choices(
            &original,
            &original,
            std::slice::from_ref(&replacement),
            ScoreboardCompletion::Holder.name(),
            &[],
        ));
        let last = make_catalog(ScoreboardCompletion::Holder.name())?;
        assert!(retains_queued_command_choices(
            &original,
            &original,
            &[replacement, last, Bytes::new()],
            ScoreboardCompletion::Holder.name(),
            &[],
        ));
        Ok(())
    }

    type PluginUpdates = [Option<Vec<String>>; 2];

    fn drain_plugin_choices(
        receiver: &mut PacketReceiver<OutgoingPacket>,
    ) -> std::io::Result<([bool; 2], PluginUpdates)> {
        use crate::command::client_suggestions::PLUGIN_ENUMS;
        use sculith_protocol::bedrock::client::{
            CUpdateSoftEnum, SoftEnumAction,
            available_commands::{CAvailableCommands, arg_flags},
        };
        let mut installed = [false; 2];
        let mut changes: PluginUpdates = [None, None];
        while let Ok(packet) = receiver.try_recv() {
            let Some((id, payload)) = split_raw_packet(&packet.data) else {
                continue;
            };
            if i32::from(id) == CUpdateSoftEnum::PACKET_ID {
                let update = CUpdateSoftEnum::read(&mut payload.as_ref())?;
                if let Some(i) = PLUGIN_ENUMS
                    .iter()
                    .position(|&name| name == update.enum_name)
                {
                    assert_eq!(update.action, SoftEnumAction::Set);
                    assert!(changes[i].replace(update.values).is_none());
                }
            } else if i32::from(id) == sculith_data::bedrock_packet::AVAILABLE_COMMANDS {
                let catalog = CAvailableCommands::read(&mut payload.as_ref())?;
                for (slot, data) in catalog.soft_enums.iter().enumerate() {
                    let Some(i) = PLUGIN_ENUMS.iter().position(|&name| name == data.enum_name)
                    else {
                        continue;
                    };
                    // No file or plugin names may be bundled in the catalog itself.
                    assert!(data.enum_options.is_empty());
                    let symbol =
                        arg_flags::ARG_FLAG_VALID | arg_flags::ARG_FLAG_SOFT_ENUM | slot as u32;
                    let verb = ["load", "unload"][i];
                    assert!(catalog.commands.iter().any(|command| {
                        command.name == "plugin"
                            && command.overloads.iter().any(|overload| {
                                matches!(overload.parameter_data.as_slice(), [literal, argument]
                                    if literal.name == verb && argument.parse_symbol == symbol)
                            })
                    }));
                    assert!(!installed[i]);
                    installed[i] = true;
                }
            }
        }
        Ok((installed, changes))
    }

    #[tokio::test]
    async fn plugin_choices_follow_the_catalog_and_live_admin_permission() -> std::io::Result<()> {
        use sculith_world::{BEDROCK_26_63_PROTOCOL, BEDROCK_26_70_PROTOCOL};

        let directory = tempfile::tempdir()?;
        let (server, world, player, client) = play_input_session(&directory).await;
        client.set_player(player.clone());
        let choices = &server.plugin_manager.command_choices;
        let mut queued = client.outgoing_packet_queue_recv.lock().await;
        let receiver = queued
            .as_mut()
            .ok_or_else(|| Error::other("missing Bedrock queue"))?;
        let mut drain = || drain_plugin_choices(receiver);
        let no_change: ([bool; 2], PluginUpdates) = ([false; 2], [None, None]);
        let cleared: ([bool; 2], PluginUpdates) =
            ([false; 2], [Some(Vec::new()), Some(Vec::new())]);
        let permission = "sculith:command.plugin";
        for protocol in [BEDROCK_26_63_PROTOCOL, BEDROCK_26_70_PROTOCOL] {
            client.protocol_version.store(protocol, Ordering::Relaxed);
            player.permission_lvl.store(PermissionLvl::Zero);
            choices.replace(
                &server,
                vec!["my pack.wasm".into(), "my pack.wasm".into()],
                vec!["길드".into()],
            );
            server.send_player_commands(&player);
            assert_eq!(drain()?, no_change);

            // Explicit roles are the same on Java and Bedrock, including revocation.
            server
                .permission_manager
                .set_permission(player.gameprofile.id, permission, true);
            server.send_player_commands(&player);
            assert_eq!(drain()?.0, [true; 2]);
            server
                .permission_manager
                .unset_permission(&player.gameprofile.id, permission);
            server.send_player_commands(&player);
            assert_eq!(drain()?, cleared);

            player.permission_lvl.store(PermissionLvl::Three);
            server.send_player_commands(&player);
            assert_eq!(
                drain()?,
                (
                    [true; 2],
                    [
                        Some(vec!["\"my pack.wasm\"".to_owned()]),
                        Some(vec!["\"길드\"".to_owned()])
                    ]
                )
            );
            choices.replace(&server, vec![], vec!["active".into()]);
            assert_eq!(
                drain()?,
                (
                    [false; 2],
                    [Some(Vec::<String>::new()), Some(vec!["active".to_owned()])]
                )
            );
            choices.replace(&server, vec![], vec!["active".into()]);
            assert_eq!(drain()?, no_change);

            server
                .permission_manager
                .set_permission(player.gameprofile.id, permission, false);
            server.send_player_commands(&player);
            assert_eq!(drain()?, cleared);
            choices.replace(&server, vec!["other.wasm".into()], vec![]);
            assert_eq!(drain()?, no_change);
            server
                .permission_manager
                .unset_permission(&player.gameprofile.id, permission);
            server.send_player_commands(&player);
            assert_eq!(drain()?.0, [true; 2]);

            // Losing OP takes effect even before the next command catalog is built.
            player.permission_lvl.store(PermissionLvl::Zero);
            choices.replace(&server, vec!["next.wasm".into()], vec![]);
            assert_eq!(drain()?, cleared);
            server.send_player_commands(&player);
            assert_eq!(drain()?, no_change);
        }
        drop(queued);
        client.clear_player();
        client.close().await;
        world.players.store(Arc::default());
        world.level.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn score_holder_choices_follow_the_installed_catalog_and_live_board()
    -> std::io::Result<()> {
        use crate::world::scoreboard::{
            NoTarget, ScoreboardObjective, refresh_score_holder_completions,
        };
        use sculith_protocol::{
            bedrock::client::{CUpdateSoftEnum, SoftEnumAction},
            java::client::play::RenderType,
        };
        use sculith_util::{PermissionLvl, text::TextComponent};

        let directory = tempfile::tempdir()?;
        let (server, world, player, client) = play_input_session(&directory).await;
        client.set_player(player.clone());
        client
            .protocol_version
            .store(CURRENT_BEDROCK_MC_PROTOCOL, Ordering::Relaxed);
        let mut names: Vec<_> = (0..300).map(|index| format!("Holder{index:03}")).collect();
        names.insert(0, "#숨김".into());
        {
            let mut board = world
                .scoreboard
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            board.add_objective(
                &NoTarget,
                ScoreboardObjective::new(
                    "points",
                    TextComponent::empty(),
                    RenderType::Integer,
                    None,
                    "dummy",
                ),
            );
            for name in names
                .iter()
                .map(String::as_str)
                .chain(["*", "@s", "two words"])
            {
                board.set_score_value(&NoTarget, name, "points", 1);
            }
        }

        let mut queued = client.outgoing_packet_queue_recv.lock().await;
        let receiver = queued
            .as_mut()
            .ok_or_else(|| Error::other("missing Bedrock queue"))?;
        let mut drain = || -> std::io::Result<(bool, Vec<CUpdateSoftEnum>)> {
            let enum_name = ScoreboardCompletion::Holder.name();
            let mut installed = false;
            let mut updates = Vec::new();
            while let Ok(packet) = receiver.try_recv() {
                installed |= retains_command_choices(&packet.data, enum_name, &[]);
                if let Some((id, payload)) = split_raw_packet(&packet.data)
                    && i32::from(id) == CUpdateSoftEnum::PACKET_ID
                {
                    let update = CUpdateSoftEnum::read(&mut payload.as_ref())?;
                    if update.enum_name == enum_name {
                        updates.push(update);
                    }
                }
            }
            Ok((installed, updates))
        };

        player.permission_lvl.store(PermissionLvl::Zero);
        server.send_player_commands(&player);
        assert_eq!(drain()?, (false, Vec::new()));
        player.permission_lvl.store(PermissionLvl::Four);
        server.send_player_commands(&player);
        let (catalog, updates) = drain()?;
        assert!(catalog);
        assert_eq!(updates.len(), 1);
        assert_eq!(updates[0].action, SoftEnumAction::Set);
        assert_eq!(updates[0].values, names);

        refresh_score_holder_completions(&server);
        assert_eq!(drain()?, (false, Vec::new()));
        world
            .scoreboard
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove_score(&NoTarget, "#숨김", "points");
        refresh_score_holder_completions(&server);
        let (_, updates) = drain()?;
        assert_eq!(updates.len(), 1);
        assert_eq!(updates[0].values, names[1..]);
        player.permission_lvl.store(PermissionLvl::Zero);
        server.send_player_commands(&player);
        world
            .scoreboard
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .set_score_value(&NoTarget, "#new", "points", 1);
        refresh_score_holder_completions(&server);
        assert_eq!(drain()?, (false, Vec::new()));
        drop(queued);
        client.clear_player();
        client.close().await;
        world.players.store(Arc::default());
        world.level.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn queued_terrain_encodes_only_columns_still_in_the_view() {
        use crate::net::chunk_sender::{PreparedBatch, PreparedChunk};
        use sculith_world::chunk::ChunkData;

        let directory = tempfile::tempdir().unwrap();
        let (_server, world, player, client) = play_input_session(&directory).await;
        let retained = ChunkData::empty_sync(0, 0);
        let departed = ChunkData::empty_sync(1, 0);
        let epoch = player.chunk_send_epoch.load(Ordering::Relaxed);
        let revision = client.begin_chunk_view();
        let dispatch = |chunks: &[SyncChunk]| -> Arc<[TerrainDelivery]> {
            let batch = PreparedBatch {
                chunks: chunks
                    .iter()
                    .map(|chunk| PreparedChunk {
                        position: Vector2::new(chunk.x, chunk.z),
                        chunk: chunk.clone(),
                    })
                    .collect(),
                epoch_snapshot: epoch,
                target_version: sculith_data::packet::CURRENT_MC_VERSION,
            };
            let mut sender = player.chunk_sender.lock().unwrap();
            for chunk in &batch.chunks {
                sender.enqueue_chunk(chunk.position);
            }
            sender
                .commit_bedrock_batch(&batch, epoch)
                .into_iter()
                .map(|chunk| (chunk.position, chunk.delivery_token))
                .collect()
        };
        let deliveries = dispatch(&[retained.clone(), departed.clone()]);
        let preparation = TerrainPreparation {
            player: Arc::downgrade(&player),
            activity: client.activity.clone(),
            epoch: Some(epoch),
            tracked: Some((revision, deliveries.clone())),
        };

        // Queue the old batch behind a busy worker before replacing its view.
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(1)
            .build()
            .unwrap();
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (resume_tx, resume_rx) = std::sync::mpsc::channel();
        pool.spawn(move || {
            started_tx.send(()).unwrap();
            let _ = resume_rx.recv();
        });
        started_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap();
        let mut result = std::pin::pin!(client.encode_missing_chunk_payloads(
            &pool,
            world.clone(),
            vec![(0, retained), (1, departed.clone())],
            0,
            false,
            preparation,
        ));
        assert!(futures::poll!(result.as_mut()).is_pending());

        client.begin_chunk_view();
        let position = deliveries[1].0;
        player
            .chunk_sender
            .lock()
            .unwrap()
            .unload_chunk(&player.client, position);
        // The same coordinate becomes visible again, now with a new delivery.
        client.begin_chunk_view();
        let reentered = dispatch(&[departed]);
        assert_ne!(deliveries[1].1, reentered[0].1);
        resume_tx.send(()).unwrap();

        let encoded = tokio::time::timeout(std::time::Duration::from_secs(5), result)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            encoded.iter().map(|(index, _)| *index).collect::<Vec<_>>(),
            [0]
        );
        assert!(
            player
                .chunk_sender
                .lock()
                .unwrap()
                .still_awaits_bedrock_delivery(position, reentered[0].1)
        );

        world.players.store(Arc::default());
        client.close().await;
        world.level.shutdown().await;
    }
    #[tokio::test]
    async fn obsolete_terrain_dispatch_skips_encoding_and_keeps_the_shared_cache_empty()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::sync::mpsc;

        let folder = tempfile::tempdir()?;
        let (_server, world, player, client) = play_input_session(&folder).await;
        let chunk = sculith_world::chunk::ChunkData::empty_sync(0, 0);
        let chunks = [chunk.clone()];
        let workers = rayon::ThreadPoolBuilder::new().num_threads(1).build()?;
        let (release, blocked) = mpsc::channel();
        let (entered, ready) = oneshot::channel();
        workers.spawn(move || {
            let _ = entered.send(());
            let _ = blocked.recv_timeout(Duration::from_secs(5));
        });
        ready.await?;

        let epoch = player.chunk_send_epoch.load(Ordering::Relaxed);
        let old = TerrainPreparation {
            player: Arc::downgrade(&player),
            activity: client.activity.clone(),
            epoch: Some(epoch),
            tracked: None,
        };
        let mut pending = std::pin::pin!(client.prepare_chunk_payloads(
            &workers,
            world.clone(),
            &chunks,
            0,
            false,
            &old,
        ));
        assert!(futures::poll!(pending.as_mut()).is_pending());
        player.chunk_send_epoch.fetch_add(1, Ordering::Relaxed);
        release.send(())?;
        assert!(pending.await.is_none());
        assert!(
            world
                .bedrock_chunk_frames
                .iter()
                .all(|cache| cache.get(&chunk, 0).is_none())
        );

        let current = TerrainPreparation {
            epoch: Some(epoch.wrapping_add(1)),
            ..old.clone()
        };
        let active = client
            .prepare_chunk_payloads(&workers, world.clone(), &chunks, 0, false, &current)
            .await
            .ok_or("active terrain dispatch was canceled")?;
        assert!(active[0].is_some());
        let slot = usize::from(!client.uses_26_70_layout());
        assert!(world.bedrock_chunk_frames[slot].get(&chunk, 0).is_some());
        assert!(
            world.bedrock_chunk_frames[1 - slot]
                .get(&chunk, 0)
                .is_none()
        );
        world.players.store(Arc::default());
        client.close().await;
        world.level.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn initial_load_grace_ends_on_first_valid_spawn_ack() -> std::io::Result<()> {
        use sculith_protocol::codec::var_ulong::VarULong;
        let folder = tempfile::tempdir()?;
        let (_server, world, player, client) = play_input_session(&folder).await;
        let quiet = Duration::from_secs(11);
        assert!(!client.idle_timeout_reached(Duration::from_secs(10)));
        assert!(client.idle_timeout_reached(quiet));
        client.initial_spawn_started.store(true, Ordering::Release);
        assert!(client.idle_timeout_reached(quiet));
        client.set_player(player.clone());
        assert!(!client.idle_timeout_reached(quiet));
        assert!(client.idle_timeout_reached(Duration::from_secs(30)));
        let initialized = SSetLocalPlayerAsInitialized {
            player_id: VarULong(player.entity_id() as u64),
        };
        // A premature ack must not end the grace period.
        client.handle_set_local_player_as_initialized(&player, &initialized);
        assert!(!client.idle_timeout_reached(quiet));
        player.bedrock_spawned.store(true, Ordering::Release);
        client.handle_set_local_player_as_initialized(&player, &initialized);
        assert!(client.idle_timeout_reached(quiet));
        player.bedrock_spawned.store(false, Ordering::Release);
        assert!(client.idle_timeout_reached(quiet));
        client.clear_player();
        world.level.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn food_healing_and_drain_share_deadlines_across_owners() {
        use crate::server::TickDeadline;

        let address = "127.0.0.1:0".parse().unwrap();
        let client = BedrockClient::new(
            1,
            NetherNetSession::test_session(address).await,
            address,
            Arc::new(Mutex::new(HashMap::new())),
            PacketRateLimiter::new(false, 0.0, 0.0),
            Weak::new(),
        );
        let at = Instant::now();
        let period = Duration::from_millis(50);
        let first = TickDeadline { at, period };
        assert!(client.claim_food_drain(Some(first)));
        assert!(!client.claim_food_drain(Some(first)));
        assert!(!client.claim_food_drain(Some(TickDeadline {
            at: at + Duration::from_millis(49),
            period,
        })));
        assert!(client.claim_food_drain(Some(TickDeadline {
            at: at + period,
            period
        })));
        assert!(client.claim_food_drain(None));
        assert!(client.claim_food_drain(Some(first)));
        assert!(!client.commit_regional_regeneration(first, true, || {
            panic!("An earlier drain has already claimed this deadline");
        }));
        let second = TickDeadline {
            at: at + period,
            period,
        };
        assert!(!client.commit_regional_regeneration(second, true, || false));
        assert!(client.commit_regional_regeneration(second, true, || true));
        assert!(!client.claim_food_drain(Some(second)));
        assert!(!client.claim_food_regeneration(Some(second)));
        let third = TickDeadline {
            at: at + period * 2,
            period,
        };
        assert!(client.commit_regional_regeneration(third, false, || true));
        assert!(client.claim_food_drain(Some(third)));
        assert!(!client.claim_food_regeneration(Some(third)));
        client.close().await;
    }

    #[tokio::test]
    async fn draining_a_kick_releases_the_peer_and_preserves_a_replacement() {
        let address = "127.0.0.1:0".parse().unwrap();
        let clients = Arc::new(Mutex::new(HashMap::new()));
        let make_client = |id, session| {
            Arc::new(BedrockClient::new(
                id,
                session,
                address,
                clients.clone(),
                PacketRateLimiter::new(false, 0.0, 0.0),
                Weak::new(),
            ))
        };
        let old = make_client(1, NetherNetSession::test_session(address).await);
        let new = make_client(2, NetherNetSession::test_session(address).await);
        clients.lock().await.insert(address, old.clone());
        old.start_outgoing_packet_task();
        old.try_kick(DisconnectReason::Kicked, "leaving".into());
        // On this current-thread runtime the old writer has yet to handle the queued kick.
        clients.lock().await.insert(address, new.clone());
        tokio::time::timeout(std::time::Duration::from_secs(3), old.await_tasks())
            .await
            .unwrap();
        assert!(old.session.is_closed());
        assert!(Arc::ptr_eq(&clients.lock().await[&address], &new));
        assert!(!new.is_closed());
        new.close().await;
        assert!(clients.lock().await.is_empty());
    }

    #[test]
    fn own_position_updates_never_wait_for_remote_motion() -> Result<(), Box<dyn std::error::Error>>
    {
        use sculith_protocol::{
            bedrock::client::{CMoveActorDelta, CMovePlayer},
            codec::var_ulong::VarULong,
        };
        use sculith_util::math::vector3::Vector3;

        let player = CMovePlayer::new(
            VarULong(300),
            Vector3::default(),
            0.0,
            0.0,
            0.0,
            CMovePlayer::MODE_NORMAL,
            true,
            VarULong(0),
            0,
            0,
            VarULong(0),
        );
        let delta = CMoveActorDelta::new(VarULong(300), 0, 0.0, 0.0, 0.0, 0, 0, 0);
        let mut normal = Vec::new();
        let mut actor = Vec::new();
        BedrockClient::write_raw_packet(&player, &mut normal)?;
        BedrockClient::write_raw_packet(&delta, &mut actor)?;
        for raw in [normal, actor] {
            let packet = OutgoingPacket::normal(raw.into());
            assert!(ordinary_pose(&packet, Some(12)));
            assert!(!ordinary_pose(&packet, Some(300)));
            assert!(!ordinary_pose(&packet, None));
        }
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cancelled_book_still_queues_the_observers_extra_packet()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::plugin::{BoxFuture, EventHandler, EventPriority};
        use sculith_data::bedrock_packet::{CRAFTING_DATA, SET_TIME};

        struct CancelBook;
        impl EventHandler<PacketSentEvent> for CancelBook {
            fn handle_blocking<'a>(
                &'a self,
                _: &'a Arc<Server>,
                event: &'a mut PacketSentEvent,
            ) -> BoxFuture<'a, ()> {
                Box::pin(async move {
                    if event.packet_id == CRAFTING_DATA {
                        event.cancelled = true;
                        event.extra_packets.push((SET_TIME, vec![0].into()));
                    }
                })
            }
        }
        let root = tempfile::tempdir()?;
        let (server, world, player, client) = play_input_session(&root).await;
        server
            .plugin_manager
            .register(Arc::new(CancelBook), EventPriority::Normal, true);
        let mut receiver = client
            .outgoing_packet_queue_recv
            .lock()
            .await
            .take()
            .ok_or("missing Bedrock queue")?;
        while receiver.try_recv().is_ok() {}
        client.set_player(player);
        let raw = frame_raw_packet(CRAFTING_DATA, &[]).ok_or("book frame")?;
        assert!(!client.try_enqueue_recipe_book(raw));
        let extra = receiver.try_recv()?;
        assert_eq!(Some(extra.data), frame_raw_packet(SET_TIME, &[0]));
        assert!(receiver.try_recv().is_err());
        client.clear_player();
        world.level.shutdown().await;
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn regional_player_move_shares_only_bound_native_poses()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::plugin::{BoxFuture, EventHandler, EventPriority};
        use sculith_protocol::{bedrock::client::CMovePlayer, codec::var_ulong::VarULong};

        struct CancelUnboundMove;
        impl EventHandler<BedrockConnectionPacketSentEvent> for CancelUnboundMove {
            fn handle_blocking<'a>(
                &'a self,
                _: &'a Arc<Server>,
                event: &'a mut BedrockConnectionPacketSentEvent,
            ) -> BoxFuture<'a, ()> {
                Box::pin(async move {
                    if event.packet_id == CMovePlayer::PACKET_ID {
                        event.cancelled = true;
                    }
                })
            }
        }

        let root = tempfile::tempdir()?;
        let (server, world, player, client) = play_input_session(&root).await;
        server
            .plugin_manager
            .register(Arc::new(CancelUnboundMove), EventPriority::Normal, true);
        let mut receiver = client
            .outgoing_packet_queue_recv
            .lock()
            .await
            .take()
            .ok_or("missing Bedrock queue")?;
        while receiver.try_recv().is_ok() {}
        let baseline = client.pending_bytes.load(Ordering::Acquire);
        let mut movement = player.bedrock_move_packet(CMovePlayer::MODE_NORMAL, true, 0);
        movement.player_runtime_id = VarULong(300);
        let raw = client.serialize_packet(&movement)?;
        let mut publish = BedrockClient::regional_player_move(&movement);
        client.set_player(player.clone());
        let mut previous: Option<Bytes> = None;
        for protocol in [2225, 2259] {
            client.protocol_version.store(protocol, Ordering::Relaxed);
            assert!(publish(&client));
            let packet = receiver.try_recv()?;
            assert_eq!(packet.data, client.encode_native_frame(raw.clone()));
            assert!(ordinary_pose(&packet, Some(12)));
            assert!(!ordinary_pose(&packet, Some(300)));
            if let Some(first) = &previous {
                assert_eq!(first.as_ptr(), packet.data.as_ptr());
            } else {
                previous = Some(packet.data);
            }
        }
        let reserved = baseline + 2 * raw.len();
        assert_eq!(client.pending_bytes.load(Ordering::Acquire), reserved);
        client.protocol_version.store(1, Ordering::Relaxed);
        assert!(!publish(&client));
        assert!(receiver.try_recv().is_err());
        client.protocol_version.store(2259, Ordering::Relaxed);
        client.clear_player();
        // The connection observer cancels even after the shared frame is cached.
        assert!(publish(&client));
        assert!(receiver.try_recv().is_err());
        assert_eq!(client.pending_bytes.load(Ordering::Acquire), reserved);
        client.set_player(player);
        receiver.close();
        assert!(!publish(&client));
        assert_eq!(client.pending_bytes.load(Ordering::Acquire), reserved);
        client.clear_player();
        world.level.shutdown().await;
        Ok(())
    }

    #[test]
    fn remote_motion_wait_is_bounded_and_resets_after_idle() {
        for (idle, delay) in [(0, 12), (1, 12), (7, 9), (11, 5), (50, 5)] {
            assert_eq!(
                remote_pose_wait(Duration::from_millis(idle)),
                Duration::from_millis(delay)
            );
        }
    }

    #[test]
    fn watcher_velocity_waits_only_for_a_remote_untimed_actor() {
        use sculith_protocol::{
            bedrock::client::set_actor_motion::CSetActorMotion, codec::var_ulong::VarULong,
        };
        use sculith_util::math::vector3::Vector3;

        let mut motion = CSetActorMotion {
            target_runtime_id: VarULong(300),
            motion: Vector3::new(1.0, 2.0, -3.0),
            tick: VarULong(0),
        };
        let mut raw = Vec::new();
        BedrockClient::write_raw_packet(&motion, &mut raw).unwrap();
        let packet = OutgoingPacket::normal(raw.clone().into());
        assert!(ordinary_pose(&packet, Some(12)));
        assert!(!ordinary_pose(&packet, Some(300)));
        assert!(!ordinary_pose(&packet, None));
        assert!(!ordinary_pose(
            &OutgoingPacket::priority(packet.data, oneshot::channel().0),
            Some(12)
        ));
        raw.pop();
        assert!(!ordinary_pose(
            &OutgoingPacket::normal(raw.into()),
            Some(12)
        ));

        motion.tick = VarULong(128);
        let mut timed = Vec::new();
        BedrockClient::write_raw_packet(&motion, &mut timed).unwrap();
        assert!(!ordinary_pose(
            &OutgoingPacket::normal(timed.into()),
            Some(12)
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn remote_poses_flush_at_the_original_deadline_and_own_velocity_breaks_the_wait()
    -> Result<(), Box<dyn std::error::Error>> {
        use sculith_data::bedrock_packet::SET_ACTOR_MOTION;
        use std::task::{Context, Waker};

        let motion = |id: u8| {
            let mut payload = [0; 14];
            payload[0] = id;
            frame_raw_packet(SET_ACTOR_MOTION, &payload).ok_or("invalid velocity")
        };
        let (tx, mut rx) = packet_queue::channel();
        let remote = motion(2)?;
        let own = motion(1)?;
        let delay = Duration::from_millis(5);
        let mut packets = vec![OutgoingPacket::normal(remote.clone())];
        let gather = gather_outgoing_packets(&mut rx, &mut packets, delay, Some(1));
        let mut waiting = Box::pin(gather);
        assert!(
            waiting
                .as_mut()
                .poll(&mut Context::from_waker(Waker::noop()))
                .is_pending()
        );
        tx.send_classified(OutgoingPacket::normal(remote.clone()), ordinary_pose)
            .map_err(|_| "queue closed")?;
        tokio::time::advance(delay).await;
        waiting.await;
        assert_eq!(packets.len(), 2);
        assert!(rx.is_empty());
        assert_eq!(packets[1].data, remote);

        let start = tokio::time::Instant::now();
        tx.send_classified(OutgoingPacket::normal(remote.clone()), ordinary_pose)
            .map_err(|_| "queue closed")?;
        tx.send_classified(OutgoingPacket::normal(own.clone()), ordinary_pose)
            .map_err(|_| "queue closed")?;
        gather_outgoing_packets(&mut rx, &mut packets, delay, Some(1)).await;
        assert_eq!(tokio::time::Instant::now(), start);
        assert_eq!(packets.len(), 4);
        assert_eq!(packets[2].data, remote);
        assert_eq!(packets[3].data, own);
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn ready_spawn_refill_preserves_fifo_and_priority()
    -> Result<(), Box<dyn std::error::Error>> {
        use sculith_data::bedrock_packet::{ADD_ACTOR, DISCONNECT};

        let actor = |value| frame_raw_packet(ADD_ACTOR, &[value]).ok_or("invalid actor frame");
        let (first, second, third) = (actor(1)?, actor(2)?, actor(3)?);
        let (sender, mut receiver) = packet_queue::channel();
        let mut packets = vec![
            OutgoingPacket::normal(first.clone()),
            OutgoingPacket::normal(second.clone()),
        ];
        let start = tokio::time::Instant::now();
        assert!(refill_ready_actor_spawns(&mut receiver, &mut packets, 1));
        assert_eq!(packets.len(), 2);
        assert_eq!(tokio::time::Instant::now(), start);

        let kick = frame_raw_packet(DISCONNECT, &[]).ok_or("invalid disconnect frame")?;
        let (completion, _) = oneshot::channel();
        sender.send(OutgoingPacket::normal(third.clone()))?;
        sender.send(OutgoingPacket::priority(kick.clone(), completion))?;
        assert!(refill_ready_actor_spawns(&mut receiver, &mut packets, 1));
        assert_eq!(tokio::time::Instant::now(), start);
        assert_eq!(
            packets
                .iter()
                .map(|packet| &packet.data)
                .collect::<Vec<_>>(),
            [&first, &second, &third, &kick]
        );
        assert_eq!(
            outgoing_frame(&packets[1..]),
            (2, second.len() + third.len())
        );
        assert_eq!(outgoing_frame(&packets[3..]), (1, kick.len()));
        assert!(packets[3].completion.is_some());
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn ready_spawn_refill_respects_frame_room_and_drain_limit()
    -> Result<(), Box<dyn std::error::Error>> {
        use sculith_data::bedrock_packet::ADD_ACTOR;

        let actor = frame_raw_packet(ADD_ACTOR, &[0; 4090]).ok_or("invalid actor frame")?;
        let (sender, mut receiver) = packet_queue::channel();
        let mut packets = vec![
            OutgoingPacket::normal(actor.clone()),
            OutgoingPacket::normal(actor.clone()),
        ];
        sender.send(OutgoingPacket::normal(actor.clone()))?;
        let start = tokio::time::Instant::now();
        assert!(!refill_ready_actor_spawns(&mut receiver, &mut packets, 0));
        assert_eq!(tokio::time::Instant::now(), start);
        assert_eq!(outgoing_frame(&packets), (2, actor.len() * 2));
        assert_eq!(receiver.len(), 1);
        assert_eq!(receiver.try_recv()?.data, actor);

        let small = frame_raw_packet(ADD_ACTOR, &[1]).ok_or("invalid small actor frame")?;
        let mut packets: Vec<_> = (1..MAX_BATCH_PACKETS)
            .map(|_| OutgoingPacket::normal(small.clone()))
            .collect();
        sender.send(OutgoingPacket::normal(small))?;
        sender.send(OutgoingPacket::normal(actor.clone()))?;
        assert!(refill_ready_actor_spawns(
            &mut receiver,
            &mut packets,
            MAX_BATCH_PACKETS - 2,
        ));
        assert_eq!(packets.len(), MAX_BATCH_PACKETS);
        assert_eq!(receiver.try_recv()?.data, actor);
        assert_eq!(tokio::time::Instant::now(), start);
        Ok(())
    }

    #[test]
    fn extended_actor_batches_end_before_completions_and_unrelated_frames()
    -> Result<(), Box<dyn std::error::Error>> {
        use sculith_data::bedrock_packet::{ADD_ACTOR, MOVE_PLAYER};

        let actor = frame_raw_packet(ADD_ACTOR, &[0; 79]).ok_or("invalid actor frame")?;
        let pose = frame_raw_packet(MOVE_PLAYER, &[0; 79]).ok_or("invalid pose frame")?;
        let stride = actor.len() + VarUInt::MAX_SIZE.get();
        let normal = MAX_BATCH_FRAME_BYTES / stride;
        let extended = BedrockBatchEncoder::MAX_ACTOR_BATCH_BYTES / stride;
        assert!(normal + 3 < extended && extended < MAX_BATCH_PACKETS);
        let mut packets: Vec<_> = (0..MAX_BATCH_PACKETS)
            .map(|_| OutgoingPacket::normal(actor.clone()))
            .collect();
        assert_eq!(outgoing_frame(&packets), (extended, extended * actor.len()));
        let stop = normal + 3;
        let (completion, _done) = oneshot::channel();
        packets[stop] = OutgoingPacket::priority(actor.clone(), completion);
        assert_eq!(outgoing_frame(&packets), (stop, stop * actor.len()));
        assert_eq!(outgoing_frame(&packets[stop..]), (1, actor.len()));
        packets[stop] = OutgoingPacket::normal(pose.clone());
        assert_eq!(outgoing_frame(&packets), (stop, stop * actor.len()));
        packets[1] = OutgoingPacket::normal(pose);
        assert_eq!(outgoing_frame(&packets), (normal, normal * actor.len()));
        Ok(())
    }

    #[tokio::test]
    async fn roster_batches_keep_packet_order_and_priority_boundaries() -> std::io::Result<()> {
        use sculith_data::bedrock_packet::{MOVE_PLAYER, PLAYER_LIST};
        use sculith_protocol::bedrock::client::player_list::CPlayerList;
        let folder = tempfile::tempdir()?;
        let (_server, world, player, _client) = play_input_session(&folder).await;
        let skin = player.bedrock_roster_bytes()?;
        let len = skin.len();
        assert!(len > MAX_BATCH_FRAME_BYTES);
        assert_eq!(
            BedrockBatchEncoder::MAX_ROSTER_BATCH_BYTES / (len + VarUInt::MAX_SIZE.get()),
            3
        );
        let mut group: Vec<_> = (0..5)
            .map(|_| OutgoingPacket::normal(skin.clone()))
            .collect();
        assert_eq!(outgoing_frame(&group), (3, 3 * len));
        assert_eq!(outgoing_frame(&group[3..]), (2, 2 * len));
        group[2].completion = Some(oneshot::channel().0);
        assert_eq!(outgoing_frame(&group), (2, 2 * len));
        assert_eq!(outgoing_frame(&group[2..]), (1, len));
        group[1].data = Bytes::from(vec![PLAYER_LIST as u8, 1, 0, CPlayerList::ACTION_REMOVE]);
        assert_eq!(outgoing_frame(&group), (1, len));
        group[1].data = Bytes::from(vec![MOVE_PLAYER as u8, 0]);
        assert_eq!(outgoing_frame(&group), (1, len));
        world.level.shutdown().await;
        Ok(())
    }

    #[test]
    fn draining_a_crowded_tick_keeps_frame_size_and_completion_boundaries() {
        let mut packets: Vec<_> = (0..MAX_BATCH_PACKETS)
            .map(|_| OutgoingPacket::normal(Bytes::from_static(&[0; 32])))
            .collect();
        let (first, queued) = outgoing_frame(&packets);
        assert!(first > 64 && first < MAX_BATCH_PACKETS);
        assert_eq!(queued, first * 32);
        assert_eq!(
            outgoing_frame(&packets[first..]),
            (packets.len() - first, (packets.len() - first) * 32)
        );
        packets[3].completion = Some(oneshot::channel().0);
        assert_eq!(outgoing_frame(&packets), (3, 96));
        assert_eq!(outgoing_frame(&packets[3..]), (1, 32));
        packets[0] = OutgoingPacket::normal(Bytes::from_static(&[0; 8192]));
        assert_eq!(outgoing_frame(&packets), (1, 8192));
    }

    #[test]
    fn only_splits_long_terrain_runs_at_one_boundary() {
        use sculith_data::bedrock_packet::{LEVEL_CHUNK, MOVE_PLAYER};

        let packet = |id| {
            let bytes = if id == LEVEL_CHUNK { 6 } else { 2 };
            let mut data = vec![0; bytes];
            data[0] = id as u8;
            OutgoingPacket::normal(data.into())
        };
        let mut queue = std::iter::repeat_with(|| packet(LEVEL_CHUNK))
            .take(4)
            .collect::<Vec<_>>();
        queue.push(packet(MOVE_PLAYER));
        assert_eq!(outgoing_frame(&queue), (4, 24));
        assert_eq!(outgoing_frame(&queue[1..]), (4, 20));
        queue.rotate_right(1);
        assert_eq!(outgoing_frame(&queue), (1, 2));
        queue.push(packet(MOVE_PLAYER));
        assert_eq!(outgoing_frame(&queue), (6, 28));
        queue.push(packet(LEVEL_CHUNK));
        assert_eq!(outgoing_frame(&queue), (7, 34));
    }

    #[tokio::test]
    async fn rejected_normal_and_sampled_sends_restore_pending_bytes()
    -> Result<(), Box<dyn std::error::Error>> {
        let address = "127.0.0.1:0".parse()?;
        let client = BedrockClient::new(
            1,
            NetherNetSession::test_session(address).await,
            address,
            Arc::new(Mutex::new(HashMap::new())),
            PacketRateLimiter::new(false, 0.0, 0.0),
            Weak::new(),
        );
        let mut receiver = client
            .outgoing_packet_queue_recv
            .lock()
            .await
            .take()
            .ok_or("missing Bedrock queue")?;
        assert!(client.queue_translated_packet(Bytes::from_static(&[1, 2, 3]), Vec::new()));
        receiver.close();

        let rejected = Bytes::from_static(&[4, 5]);
        let bytes = client
            .reserve_bytes(rejected.len())
            .ok_or("reserve failed")?;
        assert!(!client.queue_outgoing(OutgoingPacket::normal(rejected.clone()), bytes));
        assert_eq!(client.pending_bytes.load(Ordering::Acquire), 3);

        let bytes = client
            .reserve_bytes(rejected.len())
            .ok_or("reserve failed")?;
        assert!(!client.queue_outgoing_sampled(OutgoingPacket::normal(rejected), bytes));
        assert_eq!(client.pending_bytes.load(Ordering::Acquire), 3);
        assert_eq!(receiver.try_recv()?.data, Bytes::from_static(&[1, 2, 3]));
        assert!(receiver.try_recv().is_err());
        client.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn actor_group_keeps_wire_order_and_reserves_only_the_viewers_layout()
    -> Result<(), Box<dyn std::error::Error>> {
        use sculith_data::bedrock_packet::ADD_ACTOR;

        let address = "127.0.0.1:0".parse()?;
        let client = BedrockClient::new(
            16,
            NetherNetSession::test_session(address).await,
            address,
            Arc::new(Mutex::new(HashMap::new())),
            PacketRateLimiter::new(false, 0.0, 0.0),
            Weak::new(),
        );
        let mut rx = client
            .outgoing_packet_queue_recv
            .lock()
            .await
            .take()
            .ok_or("missing writer")?;
        let actor = |id: u8, name: &str| {
            let mut body = vec![id * 2, id, name.len() as u8];
            body.extend_from_slice(name.as_bytes());
            body.extend_from_slice(&[0xff, id]);
            frame_raw_packet(ADD_ACTOR, &body).ok_or("actor header")
        };
        let frames = [
            actor(1, "minecraft:frostbite")?,
            actor(8, "minecraft:arrow")?,
        ];
        let mut delivery = ActorDelivery::begin(frames.len());
        client.protocol_version.store(2225, Ordering::Relaxed);
        let old = client
            .prepare_initial_actors(frames.iter().map(Some))
            .ok_or("previous layout")?;
        let legacy = [actor(1, "minecraft:zombie")?, frames[1].clone()];
        assert_eq!(old.frames.as_ref(), legacy);
        assert!(client.try_enqueue_actor_batch(&old, &mut delivery));
        assert_eq!(Arc::strong_count(&old.frames), 2);
        client.protocol_version.store(2259, Ordering::Relaxed);
        assert!(!client.try_enqueue_actor_batch(&old, &mut delivery));
        assert!(
            client
                .prepare_initial_actors([Some(&frames[0]), None].into_iter())
                .is_none()
        );
        let new = client
            .prepare_initial_actors(frames.iter().map(Some))
            .ok_or("current layout")?;
        // Sampling one viewer must not force that viewer and all subsequent
        // viewers back through individual actor pairing.
        tracing::subscriber::with_default(tracing_subscriber::registry(), || {
            assert!(outgoing_timing::enabled(client.id));
            assert!(client.try_enqueue_actor_batch(&new, &mut delivery));
            assert_eq!(Arc::strong_count(&new.frames), 2);
        });
        rx.close();
        assert!(!client.try_enqueue_actor_batch(&new, &mut delivery));
        let expected = legacy.iter().chain(&frames).map(Bytes::len).sum::<usize>();
        assert_eq!(client.pending_bytes.load(Ordering::Acquire), expected);
        for data in legacy.into_iter().chain(frames) {
            assert_eq!(rx.try_recv()?.data, data);
        }
        assert_eq!(Arc::strong_count(&old.frames), 1);
        assert_eq!(Arc::strong_count(&new.frames), 1);
        assert!(rx.is_empty());
        client.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn native_contact_pushes_keep_their_input_tick_and_yield_to_damage()
    -> Result<(), Box<dyn std::error::Error>> {
        use sculith_protocol::{bedrock::client::CSetActorMotion, codec::var_ulong::VarULong};
        use sculith_util::math::vector3::Vector3;

        for protocol in [2259, 2225] {
            let folder = tempfile::tempdir()?;
            let (_server, world, player, client) = play_input_session(&folder).await;
            client.set_player(player.clone());
            client.protocol_version.store(protocol, Ordering::Relaxed);
            let own = client.native_viewer_id().ok_or("missing player")?;
            let mut rx = client
                .outgoing_packet_queue_recv
                .lock()
                .await
                .take()
                .ok_or("missing writer")?;
            let before = client.pending_bytes.load(Ordering::Acquire);
            let mut body = vec![2];
            VarULong(own + 1).write(&mut body)?;
            body.push(15);
            body.extend_from_slice(b"minecraft:arrow");
            body.resize(96, 0);
            let actor = frame_raw_packet(sculith_data::bedrock_packet::ADD_ACTOR, &body)
                .ok_or("invalid actor")?;
            let group = client
                .prepare_initial_actors(std::iter::repeat_n(Some(&actor), 96))
                .ok_or("invalid group")?;
            assert!(client.try_enqueue_actor_batch(&group, &mut ActorDelivery::begin(96)));
            let mut active = None;
            let mut poses = Vec::new();
            assert_eq!(rx.recv_writer(&mut poses, &mut active).await, 96);
            let batch = active.ok_or("missing shared actors")?;
            assert_eq!(batch.first_id, own + 1);

            let motion = Vector3::new(0.125, 0.0, -0.25);
            client.input_tick.store(300, Ordering::Relaxed);
            player.living_entity.entity.push_impulse.store(motion);
            player.send_velocity_changes();
            player.send_own_velocity(motion);

            let expected = client.serialize_packet(&CSetActorMotion {
                target_runtime_id: VarULong(own),
                motion: motion.to_f32_lossy(),
                tick: VarULong(300),
            })?;
            rx.collect_older_poses(&mut poses, Some(own), &batch);
            assert_eq!(poses.len(), 1);
            assert_eq!(poses[0].data, expected);
            assert_eq!(rx.try_recv()?.data, expected);
            assert!(rx.is_empty());
            let reserved = batch.byte_len + expected.len() * 2;
            assert_eq!(
                client.pending_bytes.load(Ordering::Acquire),
                before + reserved
            );
            decrement_pending_bytes(&client.pending_bytes, reserved);
            client.clear_player();
            client.close().await;
            world.level.shutdown().await;
        }
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn watcher_velocities_preserve_wire_order_and_new_observers()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::plugin::{BoxFuture, EventHandler, EventPriority};
        use sculith_protocol::{bedrock::client::CSetActorMotion, codec::var_ulong::VarULong};
        use sculith_util::math::vector3::Vector3;

        struct CancelMiddle(AtomicUsize);
        impl EventHandler<PacketSentEvent> for CancelMiddle {
            fn handle_blocking<'a>(
                &'a self,
                _: &'a Arc<Server>,
                event: &'a mut PacketSentEvent,
            ) -> BoxFuture<'a, ()> {
                Box::pin(async move {
                    if event.packet_id == sculith_data::bedrock_packet::SET_ACTOR_MOTION {
                        event.cancelled = self.0.fetch_add(1, Ordering::Relaxed) == 1;
                    }
                })
            }
        }

        let folder = tempfile::tempdir()?;
        let (server, world, player, client) = play_input_session(&folder).await;
        client.set_player(player);
        let mut rx = client
            .outgoing_packet_queue_recv
            .lock()
            .await
            .take()
            .ok_or("missing writer")?;
        let hint = PacketObserverHint::capture(&world.server);
        let mut scratch = Vec::new();
        let mut total = client.pending_bytes.load(Ordering::Acquire);
        let encode = |id, tick| {
            client.serialize_packet(&CSetActorMotion {
                target_runtime_id: VarULong(id),
                motion: Vector3::new(-0.25, 0.4, 0.25),
                tick: VarULong(tick),
            })
        };
        let frames = [encode(31, 0)?, encode(300, 0)?, encode(90_000, 0)?];
        let own = encode(1, 37)?;
        for protocol in [2259, 2225] {
            client.protocol_version.store(protocol, Ordering::Relaxed);
            assert!(client.can_share_broadcast(hint.as_ref()));
            client.enqueue_watcher_velocities(frames.iter().cloned(), hint.as_ref(), &mut scratch);
            assert!(client.try_enqueue_packet_data(own.clone()));
            for frame in frames.iter().chain([&own]) {
                let native = client.encode_native_frame(frame.clone());
                assert_eq!(&native, frame);
                assert_eq!(rx.try_recv()?.data, native);
                total += frame.len();
            }
            assert!(rx.is_empty());
        }
        let observer = Arc::new(CancelMiddle(AtomicUsize::new(0)));
        server
            .plugin_manager
            .register(observer.clone(), EventPriority::Normal, true);
        assert!(!client.can_share_broadcast(hint.as_ref()));
        client.enqueue_watcher_velocities(frames.iter().cloned(), hint.as_ref(), &mut scratch);
        client.packets_seen().await;
        assert_eq!(observer.0.load(Ordering::Relaxed), 3);
        for frame in [&frames[0], &frames[2]] {
            assert_eq!(rx.try_recv()?.data, *frame);
            total += frame.len();
        }
        assert!(rx.is_empty());
        assert_eq!(client.pending_bytes.load(Ordering::Acquire), total);
        client.clear_player();
        client.close().await;
        world.level.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn batched_arrow_removals_preserve_camera_order_and_wire_bytes()
    -> Result<(), Box<dyn std::error::Error>> {
        use sculith_protocol::bedrock::client::CCameraInstruction;
        use sculith_protocol::bedrock::client::remove_actor::CRemoveActor;
        use sculith_protocol::codec::var_long::VarLong;

        let folder = tempfile::tempdir()?;
        let (_server, world, player, client) = play_input_session(&folder).await;
        client.set_player(player);
        let mut rx = client
            .outgoing_packet_queue_recv
            .lock()
            .await
            .take()
            .ok_or("missing writer")?;
        let hint = PacketObserverHint::capture(&world.server);
        assert!(client.can_share_broadcast(hint.as_ref()));
        let mut frames = Vec::new();
        for id in [4, 300, 90_000] {
            let packet = CRemoveActor::new(VarLong(i64::from(id)));
            frames.push((id, client.serialize_packet(&packet)?));
        }
        let mut remove = BedrockClient::actor_removals(&frames, hint.as_ref());
        let mut total = client.pending_bytes.load(Ordering::Acquire);
        for protocol in [2259, 2225] {
            client.protocol_version.store(protocol, Ordering::Relaxed);
            remove(&client);
            for (_, data) in &frames {
                assert_eq!(rx.try_recv()?.data, *data);
                total += data.len();
            }
            assert!(rx.is_empty());
        }
        let attachment = &client.activity.camera_attachment;
        attachment.get_or_init(|| std::sync::Mutex::new(Some(300)));
        let detach = client.serialize_packet(&CCameraInstruction::detach_from_entity())?;
        remove(&client);
        for (id, data) in &frames {
            if *id == 300 {
                assert_eq!(rx.try_recv()?.data, detach);
                total += detach.len();
            }
            assert_eq!(rx.try_recv()?.data, *data);
            total += data.len();
        }
        assert!(rx.is_empty());
        assert_eq!(client.pending_bytes.load(Ordering::Acquire), total);
        drop(remove);
        client.clear_player();
        client.close().await;
        world.level.shutdown().await;
        Ok(())
    }

    #[test]
    fn raw_packet_framing_roundtrips_high_and_0xfe_packet_ids() {
        for id in [1i32, 143, 254, 300, 416, 1023] {
            let payload = [0xAA, 0xBB, 0xCC];
            let framed = frame_raw_packet(id, &payload).expect("valid packet id");
            let (decoded_id, decoded_payload) =
                split_raw_packet(&framed).expect("split framed packet");
            assert_eq!(i32::from(decoded_id), id);
            assert_eq!(&decoded_payload[..], &payload[..]);
        }
        assert!(frame_raw_packet(-1, &[]).is_none());
        assert!(frame_raw_packet(i32::from(u16::MAX) + 1, &[]).is_none());
    }

    #[test]
    fn write_raw_packet_preserves_multi_byte_packet_ids() {
        let mut buf = Vec::new();
        BedrockClient::write_raw_packet(&CBiomeDefinitionList, &mut buf).unwrap();
        let bytes = Bytes::from(buf);
        let (packet_id, _) = split_raw_packet(&bytes).expect("split CBiomeDefinitionList");
        assert_eq!(i32::from(packet_id), CBiomeDefinitionList::PACKET_ID);
    }

    #[tokio::test]
    async fn departed_bedrock_delivery_cannot_queue_after_the_view_returns()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::net::{
            ClientPlatform,
            chunk_sender::{PreparedBatch, PreparedChunk},
        };

        let address = "127.0.0.1:0".parse()?;
        let client = Arc::new(BedrockClient::new(
            1,
            NetherNetSession::test_session(address).await,
            address,
            Arc::new(Mutex::new(HashMap::new())),
            PacketRateLimiter::new(false, 0.0, 0.0),
            Weak::new(),
        ));
        let mut receiver = client
            .outgoing_packet_queue_recv
            .lock()
            .await
            .take()
            .unwrap();
        let folder = tempfile::tempdir()?;
        let world = crate::entity::ai::test_support::world(&folder);
        let position = Vector2::new(0, 0);
        let chunk = sculith_world::chunk::ChunkData::empty_sync(0, 0);
        world.level.loaded_chunks.insert(position, chunk.clone());
        let batch = PreparedBatch {
            chunks: vec![PreparedChunk {
                position,
                chunk: chunk.clone(),
            }],
            epoch_snapshot: 0,
            target_version: sculith_data::packet::CURRENT_MC_VERSION,
        };
        let mut sender = ChunkSender::new();
        sender.enqueue_chunk(position);
        let first = sender.commit_bedrock_batch(&batch, 0)[0].delivery_token;
        let platform = ClientPlatform::Bedrock(client.clone());
        sender.unload_chunk(&platform, position);
        sender.enqueue_chunk(position);
        let second = sender.commit_bedrock_batch(&batch, 0)[0].delivery_token;
        assert!(sender.is_chunk_sent(&position));

        let mut outcome = ChunkSendOutcome::default();
        for (token, data) in [
            (first, Bytes::from_static(b"departed")),
            (second, Bytes::from_static(b"returned")),
        ] {
            client.queue_translated_chunks(
                &world,
                std::slice::from_ref(&chunk),
                vec![Some(PreparedTerrain {
                    revision: chunk.section.terrain_revision(),
                    actor_revision: chunk.block_actor_revision(),
                    packet: (Some(data.clone()), Vec::new()),
                    blobs: vec![(token, data)],
                })],
                Some(TrackedTerrain {
                    sender: &sender,
                    deliveries: Some(&[(position, token)]),
                }),
                &mut outcome,
            );
        }
        assert_eq!(outcome.sent, [position]);
        assert_eq!(receiver.try_recv()?.data, Bytes::from_static(b"returned"));
        assert!(receiver.try_recv().is_err());
        let cached = {
            let cache = client.blob_cache.lock().unwrap();
            (cache.get(first).is_some(), cache.get(second).is_some())
        };
        assert_eq!(cached, (false, true));
        client.close().await;
        world.level.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn cancelled_terrain_only_delivers_a_matching_replacement()
    -> Result<(), Box<dyn std::error::Error>> {
        use sculith_world::chunk::ChunkData;

        let folder = tempfile::tempdir()?;
        let (_server, world, player, client) = play_input_session(&folder).await;
        let mut receiver = client
            .outgoing_packet_queue_recv
            .lock()
            .await
            .take()
            .ok_or("outgoing receiver missing")?;
        let pos = Vector2::new(-5, 7);
        let chunk = ChunkData::empty_sync(pos.x, pos.y);
        let (body, blobs) = CLevelChunk::encode_chunk(&chunk, 0, true, &[])?;
        let (inline, _) = CLevelChunk::encode_chunk(&chunk, 0, false, &[])?;
        let (other, _) = CLevelChunk::encode_chunk(&chunk, 1, false, &[])?;
        let id = CLevelChunk::PACKET_ID;
        let original = frame_raw_packet(id, &body).ok_or("invalid chunk")?;
        let mut event = PacketSentEvent::new_raw(player.clone(), id, Bytes::from(body));
        event.cancelled = true;
        let queue = |event: &PacketSentEvent| {
            let mut outcome = ChunkSendOutcome::default();
            client.queue_translated_chunks(
                &world,
                std::slice::from_ref(&chunk),
                vec![Some(PreparedTerrain {
                    revision: chunk.section.terrain_revision(),
                    actor_revision: chunk.block_actor_revision(),
                    packet: BedrockClient::finish_play_sent_event(original.clone(), event),
                    blobs: blobs.clone(),
                })],
                None,
                &mut outcome,
            );
            outcome
        };
        let cached = || {
            let cache = client
                .blob_cache
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            cache.len()
        };

        let empty = queue(&event);
        assert!(empty.sent.is_empty());
        assert_eq!(empty.failure(pos), DeliveryFailure::Cancelled);
        assert!(receiver.try_recv().is_err());
        let extra = Bytes::from_static(b"notice");
        event.extra_packets = vec![(1, extra.clone()), (id, Bytes::from(other.clone()))];
        let unrelated = queue(&event);
        assert!(unrelated.sent.is_empty());
        assert_eq!(unrelated.failure(pos), DeliveryFailure::Cancelled);
        assert_eq!(
            receiver.try_recv()?.data,
            frame_raw_packet(1, &extra).ok_or("invalid extra")?
        );
        assert_eq!(
            receiver.try_recv()?.data,
            frame_raw_packet(id, &other).ok_or("invalid column")?
        );
        assert_eq!(cached(), 0);

        event.extra_packets = vec![(id, Bytes::from(inline.clone()))];
        assert_eq!(queue(&event).sent, [pos]);
        assert_eq!(
            receiver.try_recv()?.data,
            frame_raw_packet(id, &inline).ok_or("invalid inline")?
        );
        assert_eq!(cached(), 0);
        event.extra_packets = vec![(id, event.payload.clone())];
        assert_eq!(queue(&event).sent, [pos]);
        assert_eq!(receiver.try_recv()?.data, original);
        assert!(cached() > 0);
        assert!(receiver.try_recv().is_err());
        world.players.store(Arc::default());
        client.close().await;
        world.level.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn cache_pressure_sends_inline_terrain_without_dropping_unanswered_blobs()
    -> Result<(), Box<dyn std::error::Error>> {
        use super::{blob_cache::MAX_BLOB_CACHE_BYTES, level_chunk::CLevelChunk};
        use sculith_world::chunk::ChunkData;

        let folder = tempfile::tempdir()?;
        let (server, world, player, client) = play_input_session(&folder).await;
        let mut receiver = client
            .outgoing_packet_queue_recv
            .lock()
            .await
            .take()
            .ok_or("outgoing receiver missing")?;
        let chunk = ChunkData::empty_sync(5, 7);
        let chunks = std::slice::from_ref(&chunk);
        let prep = TerrainPreparation {
            player: Arc::downgrade(&player),
            activity: client.activity.clone(),
            epoch: None,
            tracked: None,
        };
        let prepare = || async {
            client
                .prepare_admissible_chunk_payloads(
                    &server.compute_pool,
                    world.clone(),
                    chunks,
                    0,
                    true,
                    &prep,
                )
                .await
                .and_then(|columns| columns.into_iter().next().flatten())
                .ok_or("column not prepared")
        };
        let cached = prepare().await?;
        assert!(!cached.blobs.is_empty());
        let promised_hash = (0..=u64::try_from(cached.blobs.len())?)
            .find(|candidate| cached.blobs.iter().all(|(hash, _)| hash != candidate))
            .ok_or("could not choose a distinct hash")?;
        client
            .blob_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(promised_hash, Bytes::from(vec![1; MAX_BLOB_CACHE_BYTES]));

        let translate = |terrain: PreparedTerrain<Bytes>| PreparedTerrain {
            revision: terrain.revision,
            actor_revision: terrain.actor_revision,
            packet: (Some(terrain.packet), Vec::new()),
            blobs: terrain.blobs,
        };
        // Capacity can change after preparing the original cached frame.
        assert_eq!(
            client.queue_terrain_chunk(translate(cached), true),
            Err(DeliveryFailure::Deferred)
        );
        assert!(receiver.try_recv().is_err());

        let inline = prepare().await?;
        assert!(inline.blobs.is_empty());
        let (body, _) = CLevelChunk::encode_chunk(&chunk, 0, false, &[])?;
        let expected =
            frame_raw_packet(CLevelChunk::PACKET_ID, &body).ok_or("invalid packet id")?;
        assert_eq!(client.queue_terrain_chunk(translate(inline), true), Ok(()));
        assert_eq!(receiver.try_recv()?.data, expected);
        let (has_promised_blob, cached_bytes) = {
            let cache = client
                .blob_cache
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            (cache.get(promised_hash).is_some(), cache.bytes())
        };
        assert!(has_promised_blob);
        assert_eq!(cached_bytes, MAX_BLOB_CACHE_BYTES);
        world.players.store(Arc::default());
        client.close().await;
        world.level.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn terrain_pressure_defers_the_bundle_without_installing_blob_hashes()
    -> Result<(), Box<dyn std::error::Error>> {
        let address = "127.0.0.1:0".parse()?;
        let client = BedrockClient::new(
            1,
            NetherNetSession::test_session(address).await,
            address,
            Arc::new(Mutex::new(HashMap::new())),
            PacketRateLimiter::new(false, 0.0, 0.0),
            Weak::new(),
        );
        let mut receiver = client
            .outgoing_packet_queue_recv
            .lock()
            .await
            .take()
            .unwrap();
        let chunk = Bytes::from_static(b"chunk");
        let extension = Bytes::from_static(b"extra");
        let terrain = || PreparedTerrain {
            revision: (0, 0),
            actor_revision: 0,
            packet: (Some(chunk.clone()), vec![extension.clone()]),
            blobs: vec![(7, Bytes::from_static(b"cached"))],
        };
        let existing = TERRAIN_QUEUE_BYTES - chunk.len();
        client.pending_bytes.store(existing, Ordering::Release);
        assert_eq!(
            client.queue_terrain_chunk(terrain(), true),
            Err(DeliveryFailure::Deferred)
        );
        assert_eq!(client.pending_bytes.load(Ordering::Acquire), existing);
        assert!(client.blob_cache.lock().unwrap().get(7).is_none());
        assert!(receiver.try_recv().is_err());
        assert!(client.try_enqueue_raw_packet_direct(1, b"gameplay"));
        assert!(
            split_raw_packet(&receiver.try_recv()?.data)
                .is_some_and(|(id, payload)| id == 1 && payload.as_ref() == b"gameplay")
        );
        assert!(!client.is_closed());

        client.pending_bytes.store(0, Ordering::Release);
        client
            .queue_terrain_chunk(terrain(), true)
            .expect("queue room available");
        assert_eq!(receiver.try_recv()?.data, chunk);
        assert_eq!(receiver.try_recv()?.data, extension);
        assert_eq!(
            client.pending_bytes.load(Ordering::Acquire),
            chunk.len() + extension.len()
        );
        assert!(client.blob_cache.lock().unwrap().get(7).is_some());
        client.close().await;
        Ok(())
    }
}
