use std::borrow::Cow;
use std::cell::{Cell, OnceCell};
use std::sync::atomic::{
    AtomicBool, AtomicU32,
    Ordering::{self, Relaxed},
};
use std::sync::{Arc, MutexGuard, OnceLock, RwLock, RwLockReadGuard, Weak};
use std::time::Instant;

use bytes::{BufMut, Bytes};
use rustc_hash::{FxHashMap, FxHashSet};
use sculith_data::data_component_impl::EquipmentSlot;
use sculith_data::effect::StatusEffect;
use sculith_data::entity::EntityType;
use sculith_data::item_stack::ItemStack;
use sculith_data::packet::CURRENT_MC_VERSION;
use sculith_protocol::bedrock::client::move_actor_delta::{
    CMoveActorDelta, MOVE_ACTOR_DELTA_FLAG_HAS_HEAD_YAW, MOVE_ACTOR_DELTA_FLAG_HAS_PITCH,
    MOVE_ACTOR_DELTA_FLAG_HAS_X, MOVE_ACTOR_DELTA_FLAG_HAS_Y, MOVE_ACTOR_DELTA_FLAG_HAS_YAW,
    MOVE_ACTOR_DELTA_FLAG_HAS_Z, MOVE_ACTOR_DELTA_FLAG_ON_GROUND,
};
use sculith_protocol::bedrock::client::remove_actor::CRemoveActor;
use sculith_protocol::bedrock::client::set_actor_data::{
    CSetActorData, PropertySyncData, SyncedActorDataList,
};
use sculith_protocol::bedrock::client::take_item_actor::CTakeItemActor;
use sculith_protocol::bedrock::client::{CAddActor, CMovePlayer, CSetActorMotion};
use sculith_protocol::codec::item_stack_seralizer::ItemStackSerializer;
use sculith_protocol::codec::var_int::VarInt;
use sculith_protocol::codec::var_long::VarLong;
use sculith_protocol::codec::var_ulong::VarULong;
use sculith_protocol::java::client::play::{
    CEntityPositionSync, CEntityVelocity, CHeadRot, CRemoveEntities, CSetEntityMetadata,
    CSetEquipment, CSetPassengers, CTakeItemEntity, CUpdateEntityPos, CUpdateEntityPosRot,
    CUpdateEntityRot, Metadata,
};
use sculith_protocol::{BClientPacket, ClientPacket};
use sculith_util::GameMode;
use sculith_util::atomic_cell::AtomicCell;
use sculith_util::math::vector2::Vector2;
use sculith_util::math::vector3::Vector3;
use sculith_util::math::{pack_degrees, position::chunk_section_from_pos};
use sculith_util::shard_map::{Entry, ShardMap, TryResult};
use sculith_util::version::JavaMinecraftVersion;
use sculith_world::cylindrical_chunk_iterator::Cylindrical;
use uuid::Uuid;

use crate::entity::attributes::bedrock_health_update;
use crate::entity::effect::bedrock_particles::BedrockEffectParticles;
use crate::entity::living::{LivingEntity, RegionalActorDelivery, RegionalEffectData};
use crate::entity::player::Player;
use crate::entity::projectile::arrow::ArrowEntity;
use crate::entity::{Entity, EntityBase, bedrock_actor_spawn_packet, item::ItemEntity};
use crate::net::ClientPlatform;
use crate::net::bedrock::BedrockClient;
use crate::net::chunk_sender::ChunkSender;
use crate::net::java::{JavaByVersion, JavaClient, SharedJavaPackets};
use crate::plugin::api::events::entity::entity_regain_health::EntityRegainHealthEvent;
use crate::plugin::server::packet::{BedrockConnectionPacketSentEvent, PacketSentEvent};
use crate::server::Server;
use crate::world::World;
use crate::world::chunker::{capped_view_distance, get_view_distance, view_distance_with_server};

use super::entity_passes;
use super::tick_phases::{self, Profile, ReadyChunks, TrackerPhases, TrackerVisibilityPhases};
use visibility::{ChunkView, ChunkViews, ViewBounds};

mod arrow_group;
mod arrow_removal;
mod player_velocity;
mod visibility;

pub(crate) use player_velocity::PlayerVelocities;

const MIN_MOVE_DISTANCE_SQUARED: f32 = 7.629_394_5e-6;
const MIN_INDEXED_PLAYER_VIEWS: usize = 16;
const MAX_READY_SNAPSHOT_CAPACITY: usize = 4096;
const BEDROCK_POSITION_FIELDS: u16 =
    MOVE_ACTOR_DELTA_FLAG_HAS_X | MOVE_ACTOR_DELTA_FLAG_HAS_Y | MOVE_ACTOR_DELTA_FLAG_HAS_Z;
const BEDROCK_ROTATION_FIELDS: u16 = MOVE_ACTOR_DELTA_FLAG_HAS_PITCH
    | MOVE_ACTOR_DELTA_FLAG_HAS_YAW
    | MOVE_ACTOR_DELTA_FLAG_HAS_HEAD_YAW;

thread_local! {
    static READY_SNAPSHOT: Cell<Vec<Arc<TrackedEntity>>> = const { Cell::new(Vec::new()) };
}

/// Vanilla `VecDeltaCodec.encode`: Java `Math.round` on the 1/4096
fn encode_pos(value: f64) -> i64 {
    (value * 4096.0 + 0.5).floor() as i64
}

/// The receiver adds these integers to its rounded base. Quantizing each
/// displacement independently would accumulate error over a long walk.
pub(crate) fn java_delta(base: Vector3<f64>, pos: Vector3<f64>) -> Option<Vector3<i16>> {
    let axis = |from, to| i16::try_from(encode_pos(to).checked_sub(encode_pos(from))?).ok();
    Some(Vector3::new(
        axis(base.x, pos.x)?,
        axis(base.y, pos.y)?,
        axis(base.z, pos.z)?,
    ))
}

/// Vanilla `ServerEntity.sendChanges` packet choice.
#[derive(Clone, Copy)]
enum MoveSync {
    Pos(Vector3<i16>),
    Rot,
    PosRot(Vector3<i16>),
    Absolute,
}

impl MoveSync {
    const fn sends_position(self) -> bool {
        !matches!(self, Self::Rot)
    }

    const fn sends_rotation(self) -> bool {
        !matches!(self, Self::Pos(_))
    }
}

#[derive(Clone, Copy)]
struct PlayerViewSnapshot<'a> {
    player: &'a Arc<Player>,
    entity_id: i32,
    pos: Vector3<f64>,
    watched: Cylindrical,
    view_distance: i32,
}

struct PlayerViews<'a> {
    players: Vec<PlayerViewSnapshot<'a>>,
    // A capture or an order-preserving subset of this exact allocation.
    #[expect(
        clippy::rc_buffer,
        reason = "The cache identifies the existing world roster allocation."
    )]
    roster: Option<&'a Arc<Vec<Arc<Player>>>>,
    index: OnceLock<Option<PlayerViewIndex>>,
    chunks: OnceLock<ChunkViews>,
    bounds: OnceLock<Option<ViewBounds>>,
    ready_at: OnceLock<Option<u64>>,
}

impl<'a> PlayerViews<'a> {
    const fn new(players: Vec<PlayerViewSnapshot<'a>>) -> Self {
        Self {
            players,
            roster: None,
            index: OnceLock::new(),
            chunks: OnceLock::new(),
            bounds: OnceLock::new(),
            ready_at: OnceLock::new(),
        }
    }

    #[expect(
        clippy::rc_buffer,
        reason = "Snapshots borrow the growable world roster and its allocation identity."
    )]
    fn capture(players: &'a Arc<Vec<Arc<Player>>>) -> Self {
        let mut views = Self::new(
            players
                .iter()
                .map(|player| {
                    let entity = player.get_entity();
                    PlayerViewSnapshot {
                        player,
                        entity_id: entity.entity_id,
                        pos: entity.pos.load(),
                        watched: player.watched_section.load(),
                        view_distance: get_view_distance(player).get() as i32,
                    }
                })
                .collect(),
        );
        views.roster = Some(players);
        views
    }

    /// A full match reuses the original roster and its cached visibility data.
    fn moved_subset(&self, moved_ids: &FxHashSet<i32>) -> Option<Self> {
        let moved = |view: &PlayerViewSnapshot<'_>| moved_ids.contains(&view.entity_id);
        // A moved tracker may no longer be present in this roster.
        if !self.players.is_empty()
            && moved_ids.len() >= self.players.len()
            && self.players.iter().all(moved)
        {
            return None;
        }
        let mut subset = Self::new(self.players.iter().copied().filter(moved).collect());
        subset.roster = self.roster;
        Some(subset)
    }

    fn all_ready(&self) -> bool {
        // Check the generation on both sides of the first scan. A concurrent
        // disconnect or spawn reset forces live checks for the rest of this pass.
        self.ready_at
            .get_or_init(|| {
                let before = crate::net::lifecycle::viewer_changes();
                self.players
                    .iter()
                    .all(|view| TrackedEntity::viewer_ready(view.player))
                    .then_some(before)
            })
            .is_some_and(|before| before == crate::net::lifecycle::viewer_changes())
    }

    fn index(&self) -> Option<&PlayerViewIndex> {
        self.index
            .get_or_init(|| {
                PlayerViewIndex::new(
                    self.players
                        .iter()
                        .map(|view| (view.player.gameprofile.id, view.pos, view.view_distance)),
                )
            })
            .as_ref()
    }

    fn bounds(&self) -> Option<&ViewBounds> {
        self.bounds
            .get_or_init(|| {
                ViewBounds::from_positions(
                    self.players
                        .iter()
                        .map(|view| (view.pos, view.view_distance)),
                )
            })
            .as_ref()
    }
}

/// Candidate views are indexed by horizontal position in this tick's snapshot.
struct PlayerViewIndex {
    by_x: Vec<(f64, usize)>,
    by_z: Vec<(f64, usize)>,
    by_uuid: FxHashMap<Uuid, usize>,
    max_view_distance: i32,
}

impl PlayerViewIndex {
    fn new(views: impl ExactSizeIterator<Item = (Uuid, Vector3<f64>, i32)>) -> Option<Self> {
        let mut by_x = Vec::with_capacity(views.len());
        let mut by_z = Vec::with_capacity(views.len());
        let mut by_uuid = FxHashMap::default();
        let mut max_view_distance = 0;
        for (index, (id, position, view_distance)) in views.enumerate() {
            if !position.x.is_finite() || !position.z.is_finite() {
                return None;
            }
            by_x.push((position.x, index));
            by_z.push((position.z, index));
            by_uuid.insert(id, index);
            max_view_distance = max_view_distance.max(view_distance);
        }
        by_x.sort_unstable_by(|a, b| a.0.total_cmp(&b.0));
        by_z.sort_unstable_by(|a, b| a.0.total_cmp(&b.0));
        Some(Self {
            by_x,
            by_z,
            by_uuid,
            max_view_distance,
        })
    }

    fn nearby(&self, position: Vector3<f64>, tracking_range: u32) -> Option<&[(f64, usize)]> {
        fn window(entries: &[(f64, usize)], center: f64, radius: f64) -> &[(f64, usize)] {
            let start = entries.partition_point(|&(coordinate, _)| coordinate < center - radius);
            let end = entries.partition_point(|&(coordinate, _)| coordinate <= center + radius);
            &entries[start..end]
        }
        if !position.x.is_finite() || !position.z.is_finite() {
            return None;
        }
        // A conservative boundary leaves exact range and view checks to the tracker.
        let view = i32::try_from(tracking_range)
            .ok()?
            .min(self.max_view_distance);
        let radius = f64::from(view) * 16.0 + 1.0;
        let x = window(&self.by_x, position.x, radius);
        let z = window(&self.by_z, position.z, radius);
        let nearby = if x.len() <= z.len() { x } else { z };
        (nearby.len() < self.by_x.len() / 2).then_some(nearby)
    }

    fn ordered_candidates(
        &self,
        nearby: &[(f64, usize)],
        paired: impl Iterator<Item = Uuid>,
    ) -> Vec<usize> {
        let mut candidates: Vec<_> = nearby.iter().map(|&(_, index)| index).collect();
        // Paired viewers outside the search window still need their removal check.
        candidates.extend(paired.filter_map(|id| self.by_uuid.get(&id).copied()));
        candidates.sort_unstable();
        candidates.dedup();
        candidates
    }
}

struct RegionalActorPackets {
    java: Vec<Bytes>,
    bedrock: Vec<Bytes>,
    bedrock_viewer_equipment: Option<[Bytes; 2]>,
}

/// Lives only for the initial viewer pass over one unpublished arrow.
#[derive(Default)]
struct ArrowSpawnPackets {
    bedrock: OnceCell<Option<Bytes>>,
    java: JavaByVersion<JavaArrowSpawn>,
    java_metadata: JavaPairingMetadata,
}

#[derive(Default)]
struct JavaArrowSpawn {
    initial: Option<[Option<Bytes>; 2]>,
    stationary: OnceCell<Option<SharedJavaPackets>>,
}

type JavaPairingMetadata = JavaByVersion<OnceCell<Option<Bytes>>>;

#[derive(Debug, PartialEq, Eq)]
enum ArrowPairing {
    SpawnOnly,
    Complete,
}

pub(super) enum RegionalPickup {
    Full(u8),
    Partial {
        taken: u8,
        remaining: u8,
        java_metadata: Option<Box<[u8]>>,
    },
}

#[derive(Default)]
struct ViewerCache {
    movement_recipients: OnceLock<Arc<FxHashSet<i32>>>,
    paired_roster: OnceLock<Weak<Vec<Arc<Player>>>>,
    java_clients: OnceLock<Arc<[Arc<ClientPlatform>]>>,
    bedrock_clients: OnceLock<Arc<[Arc<BedrockClient>]>>,
}

type PlayerMap = FxHashMap<Uuid, Arc<Player>>;

// A group of arrows can reach exactly the same players at spawn. Each
// tracker owns its decisions once a player enters or leaves its range.
enum ViewerMap {
    Owned(PlayerMap),
    Shared(Arc<PlayerMap>),
}

impl Default for ViewerMap {
    fn default() -> Self {
        Self::Owned(PlayerMap::default())
    }
}

impl std::ops::Deref for ViewerMap {
    type Target = PlayerMap;

    fn deref(&self) -> &PlayerMap {
        match self {
            Self::Owned(players) => players,
            Self::Shared(players) => players,
        }
    }
}

impl ViewerMap {
    fn edit(&mut self) -> &mut PlayerMap {
        match self {
            Self::Owned(players) => players,
            Self::Shared(players) => Arc::make_mut(players),
        }
    }

    fn share(&mut self) -> Arc<PlayerMap> {
        let players = match self {
            Self::Owned(players) => Arc::new(std::mem::take(players)),
            Self::Shared(players) => return players.clone(),
        };
        *self = Self::Shared(players.clone());
        players
    }
}

#[derive(Default)]
struct Viewers {
    players: ViewerMap,
    snapshot: OnceLock<Arc<[Arc<Player>]>>,
    // Keep a thin pointer in the existing cache slot of TrackedEntity.
    cache: OnceLock<Arc<ViewerCache>>,
}

const _: () = {
    use std::mem::{align_of, size_of};
    assert!(size_of::<ViewerMap>() == size_of::<PlayerMap>());
    assert!(align_of::<ViewerMap>() == align_of::<PlayerMap>());
    assert!(size_of::<OnceLock<Arc<ViewerCache>>>() == size_of::<OnceLock<Arc<FxHashSet<i32>>>>());
    assert!(
        align_of::<OnceLock<Arc<ViewerCache>>>() == align_of::<OnceLock<Arc<FxHashSet<i32>>>>()
    );
};

impl Viewers {
    fn insert(&mut self, id: Uuid, player: Arc<Player>) -> bool {
        if matches!(self.players, ViewerMap::Shared(_)) && self.players.contains_key(&id) {
            return false;
        }
        if let std::collections::hash_map::Entry::Vacant(slot) = self.players.edit().entry(id) {
            slot.insert(player);
            self.invalidate_snapshots();
            return true;
        }
        false
    }

    fn remove(&mut self, id: &Uuid) -> Option<Arc<Player>> {
        if matches!(self.players, ViewerMap::Shared(_)) && !self.players.contains_key(id) {
            return None;
        }
        let player = self.players.edit().remove(id)?;
        self.invalidate_snapshots();
        Some(player)
    }

    fn snapshot(&self) -> Arc<[Arc<Player>]> {
        self.snapshot
            .get_or_init(|| self.players.values().cloned().collect())
            .clone()
    }

    fn java_clients(&self) -> Arc<[Arc<ClientPlatform>]> {
        self.cache()
            .java_clients
            .get_or_init(|| {
                self.players
                    .values()
                    .filter(|p| matches!(p.client.as_ref(), ClientPlatform::Java(_)))
                    .map(|p| p.client.clone())
                    .collect()
            })
            .clone()
    }

    fn bedrock_clients(&self) -> Arc<[Arc<BedrockClient>]> {
        self.cache()
            .bedrock_clients
            .get_or_init(|| {
                self.players
                    .values()
                    .filter_map(|p| match p.client.as_ref() {
                        ClientPlatform::Bedrock(client) => Some(client.clone()),
                        ClientPlatform::Java(_) => None,
                    })
                    .collect()
            })
            .clone()
    }

    fn invalidate_snapshots(&mut self) {
        self.snapshot.take();
        self.cache.take();
    }

    fn cache(&self) -> &ViewerCache {
        self.cache.get_or_init(Arc::default)
    }

    #[expect(
        clippy::rc_buffer,
        reason = "The proof must match the allocation of the current world roster."
    )]
    fn is_roster_paired(&self, roster: &Arc<Vec<Arc<Player>>>) -> bool {
        self.cache
            .get()
            .and_then(|cache| cache.paired_roster.get())
            .is_some_and(|paired| std::ptr::eq(paired.as_ptr(), Arc::as_ptr(roster)))
    }

    // Call only while the initial pairing still holds the exclusive guard.
    // We started empty and added at most one entry per player, so equal
    // lengths prove every player was paired, including the last one.
    fn remember_initial_roster(&self, world: &World, players: &[Arc<Player>]) {
        if self.players.len() == players.len() {
            let roster = world.players.load();
            if std::ptr::eq(roster.as_slice(), players) {
                self.cache()
                    .paired_roster
                    .get_or_init(|| Arc::downgrade(&roster));
            }
        }
    }

    fn publish_movement(
        &self,
        mut send: impl FnMut(&Player) -> bool,
    ) -> (Option<Arc<FxHashSet<i32>>>, bool) {
        let players = self.players.values();
        let mut partial: Option<FxHashSet<i32>> = None;
        for (index, player) in players.clone().enumerate() {
            let sent = send(player);
            if let Some(received) = &mut partial {
                if sent {
                    received.insert(player.entity_id());
                }
            } else if !sent {
                // The unchanged map iterates in the same order. Every earlier send succeeded.
                partial = Some(players.clone().take(index).map(|p| p.entity_id()).collect());
            }
        }

        let received = partial.map_or_else(
            || {
                (!self.players.is_empty()).then(|| {
                    self.cache()
                        .movement_recipients
                        .get_or_init(|| {
                            Arc::new(self.players.values().map(|p| p.entity_id()).collect())
                        })
                        .clone()
                })
            },
            |partial| (!partial.is_empty()).then(|| Arc::new(partial)),
        );
        let all_queued = received.as_deref().map_or(0, FxHashSet::len) == self.players.len();
        (received, all_queued)
    }
}

fn try_ready_regional_viewer<'a>(
    player: &'a Player,
    world: &World,
    chunk: Vector2<i32>,
) -> Option<MutexGuard<'a, ChunkSender>> {
    let sender = player.chunk_sender.try_lock().ok()?;
    (player.can_simulate_in(world)
        && player
            .watched_section
            .load()
            .is_within_distance(chunk.x, chunk.y)
        && sender.is_chunk_ready(&chunk))
    .then_some(sender)
}

fn in_tracking_range(
    player_pos: Vector3<f64>,
    entity_pos: Vector3<f64>,
    player_distance: i32,
    tracking_range: u32,
) -> bool {
    let dx = player_pos.x - entity_pos.x;
    let dz = player_pos.z - entity_pos.z;
    let range = f64::from((tracking_range as i32).min(player_distance) * 16);
    dx.mul_add(dx, dz * dz) <= range * range
}

/// Spawn data prepared while a restored livestock actor is still private.
pub(super) struct RestoredMobSpawn {
    tracked: Arc<TrackedEntity>,
    java: SharedJavaPackets,
    bedrock: Bytes,
    position: Vector3<f64>,
    rotation: [f32; 4],
    health: f32,
    age: i32,
}

impl RestoredMobSpawn {
    pub(super) fn prepare(actor: &Arc<dyn EntityBase>) -> Option<Self> {
        let living = actor.get_living_entity()?;
        if !actor.has_client_representation()
            || living.is_dead_or_dying()
            || !living.active_effects.try_lock().ok()?.is_empty()
            || living
                .entity_equipment
                .try_lock()
                .ok()?
                .equipment
                .values()
                .any(|stack| !stack.is_empty())
        {
            return None;
        }
        let base = actor.get_entity();
        Some(Self {
            // The tracker initializes the Java pose baseline used by the spawn packet.
            tracked: EntityTracker::new_tracked_entity(actor),
            java: TrackedEntity::encode_restored_java_actor(
                actor.as_ref(),
                None,
                CURRENT_MC_VERSION,
            )?,
            bedrock: TrackedEntity::encode_restored_bedrock_actor(actor.as_ref(), None)?,
            position: base.pos.load(),
            rotation: base.bedrock_rotation(),
            health: living.health.load(),
            age: base.age.load(Relaxed),
        })
    }

    fn is_fresh(&self, base: &Entity, health: f32) -> bool {
        base.first_tick.load(Relaxed)
            && base.tick_count.load(Relaxed) == 0
            && base.pos.load() == self.position
            && base.bedrock_rotation() == self.rotation
            && base.age.load(Relaxed) == self.age
            && health.to_bits() == self.health.to_bits()
    }
}

#[derive(Default)]
struct RegionalMoveDelivery {
    viewers: usize,
    queued: usize,
}

impl RegionalMoveDelivery {
    fn reconcile(self, needs_sync: &AtomicBool, update: impl FnOnce()) {
        if self.queued == 0 {
            return;
        }
        // A partial send leaves two baselines. Queue a full pose before sending more deltas.
        let complete = self.queued == self.viewers;
        needs_sync.store(!complete, Relaxed);
        if complete {
            update();
        }
    }
}

pub struct TrackedEntity {
    pub entity: Arc<dyn EntityBase>,
    pub entity_id: i32,
    pub tracking_range: u32,
    pub update_interval: u32,
    pub track_deltas: bool,
    seen_by: RwLock<Viewers>,
    pending_spawns: AtomicU32,
    /// Bedrock players in `seen_by`. Updates hold its write lock.
    bedrock_watchers: AtomicU32,
    pub last_section_pos: AtomicCell<Vector3<i32>>,
    pos_dirty: AtomicBool,
    tick_count: AtomicU32,
    teleport_delay: AtomicU32,
    was_on_ground: AtomicBool,
    was_riding: AtomicBool,
    java_pose_needs_sync: AtomicBool,
    bedrock_pos: AtomicCell<Vector3<f64>>,
    /// Packed pitch, yaw, head yaw.
    bedrock_rot: AtomicCell<[u8; 3]>,
    bedrock_pose_needs_sync: AtomicBool,
}

impl TrackedEntity {
    #[must_use]
    pub fn new(
        entity: Arc<dyn EntityBase>,
        range: u32,
        update_interval: u32,
        track_deltas: bool,
    ) -> Self {
        let base = entity.get_entity();
        let entity_id = base.entity_id;
        let pos = base.pos.load();
        let on_ground = base.on_ground.load(Relaxed);
        let bedrock_pos = entity.bedrock_pos();
        let bedrock_rot = Self::bedrock_move_rotation(base);
        let rot = [
            pack_degrees(base.pitch.load()),
            pack_degrees(base.yaw.load()),
            pack_degrees(base.head_yaw.load()),
        ];
        // Vanilla `ServerEntity` ctor: sync state starts at the current values.
        base.last_sent_pos.store(pos);
        base.last_sent_velocity.store(base.velocity.load());
        base.last_sent_pitch.store(rot[0], Relaxed);
        base.last_sent_yaw.store(rot[1], Relaxed);
        base.last_sent_head_yaw.store(rot[2], Relaxed);
        let last_section_pos = chunk_section_from_pos(&base.block_pos.load());
        Self {
            entity,
            entity_id,
            tracking_range: range,
            update_interval,
            track_deltas,
            seen_by: RwLock::default(),
            pending_spawns: AtomicU32::new(0),
            bedrock_watchers: AtomicU32::new(0),
            last_section_pos: AtomicCell::new(last_section_pos),
            pos_dirty: AtomicBool::new(false),
            tick_count: AtomicU32::new(0),
            teleport_delay: AtomicU32::new(0),
            was_on_ground: AtomicBool::new(on_ground),
            was_riding: AtomicBool::new(false),
            java_pose_needs_sync: AtomicBool::new(false),
            bedrock_pos: AtomicCell::new(bedrock_pos),
            bedrock_rot: AtomicCell::new(bedrock_rot),
            bedrock_pose_needs_sync: AtomicBool::new(false),
        }
    }

    #[must_use]
    pub fn has_bedrock_watchers(&self) -> bool {
        self.bedrock_watchers.load(Relaxed) > 0
    }

    #[must_use]
    pub fn has_viewers(&self) -> bool {
        !self
            .seen_by
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .players
            .is_empty()
    }

    #[must_use]
    pub fn is_seen_by(&self, uuid: &Uuid) -> bool {
        self.seen_by
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .players
            .contains_key(uuid)
    }

    /// Vanilla `ServerEntity.sendChanges`. Non-player entities only.
    pub fn send_changes(&self, world: &World) {
        let entity = self.entity.get_entity();
        let _motion = entity.hold_actor_motion();
        if entity.is_removed() {
            return;
        }
        if entity.entity_type.mob {
            self.send_pending_bedrock_mob_particles(world);
        }
        self.send_bedrock_move(entity, world);
        let tick = self.tick_count.fetch_add(1, Relaxed);
        let needs_sync = entity.velocity_dirty.swap(false, Ordering::SeqCst);
        // Head yaw stays live every tick, only position/rotation sync is throttled.
        if tick.is_multiple_of(self.update_interval.max(1))
            || needs_sync
            || entity.synched_data.is_dirty()
            || self.java_pose_needs_sync.load(Relaxed)
        {
            let yaw = pack_degrees(entity.yaw.load());
            let pitch = pack_degrees(entity.pitch.load());
            let rot_changed = yaw != entity.last_sent_yaw.load(Relaxed)
                || pitch != entity.last_sent_pitch.load(Relaxed);

            if self.entity.is_passenger() {
                if rot_changed {
                    self.send_move(entity, MoveSync::Rot, yaw, pitch, world);
                    entity.last_sent_yaw.store(yaw, Relaxed);
                    entity.last_sent_pitch.store(pitch, Relaxed);
                }
                entity.last_sent_pos.store(entity.pos.load());
                entity.send_dirty_entity_data();
                self.was_riding.store(true, Relaxed);
            } else {
                let pos = entity.pos.load();
                let sync = self.pick_move(entity, pos, tick, rot_changed, needs_sync);
                if needs_sync || self.track_deltas || entity.is_fall_flying() {
                    self.send_motion(entity, world);
                }
                if let Some(sync) = sync {
                    self.send_move(entity, sync, yaw, pitch, world);
                }
                entity.send_dirty_entity_data();
                if let Some(sync) = sync {
                    if sync.sends_position() {
                        entity.last_sent_pos.store(pos);
                    }
                    if sync.sends_rotation() {
                        entity.last_sent_yaw.store(yaw, Relaxed);
                        entity.last_sent_pitch.store(pitch, Relaxed);
                    }
                }
                self.was_riding.store(false, Relaxed);
            }
        }

        // Vanilla `ServerEntity.sendChanges`: after the needsSync block, `syncVelocity`
        // (`hurtMarked`) sends motion to tracking players (and self, for players).
        if entity.sync_velocity.swap(false, Ordering::SeqCst) {
            self.send_motion(entity, world);
        }

        // Java `CHeadRot` is per-tick. Bedrock watchers of this entity get head yaw from
        // `send_bedrock_move` (`MoveActorDelta` HAS_HEAD_YAW), not from this packet.
        let head_yaw = pack_degrees(entity.head_yaw.load());
        if head_yaw != entity.last_sent_head_yaw.load(Relaxed) {
            self.send_to_tracking_players(&CHeadRot::new(VarInt(self.entity_id), head_yaw), world);
            entity.last_sent_head_yaw.store(head_yaw, Relaxed);
        }
    }

    fn pick_move(
        &self,
        entity: &Entity,
        pos: Vector3<f64>,
        tick: u32,
        rot_changed: bool,
        needs_sync: bool,
    ) -> Option<MoveSync> {
        let teleport_delay = self.teleport_delay.fetch_add(1, Relaxed) + 1;
        let base = entity.last_sent_pos.load();
        let send_pos = (pos - base).length_squared() >= f64::from(MIN_MOVE_DISTANCE_SQUARED)
            || tick.is_multiple_of(60);
        let force_absolute = self.java_pose_needs_sync.swap(false, Relaxed);
        let delta = java_delta(base, pos);
        let on_ground = entity.on_ground.load(Relaxed);
        let is_arrow = [
            &EntityType::ARROW,
            &EntityType::SPECTRAL_ARROW,
            &EntityType::TRIDENT,
        ]
        .contains(&entity.entity_type);

        match delta {
            Some(delta)
                if !force_absolute
                    && teleport_delay <= 400
                    && !self.was_riding.load(Relaxed)
                    && self.was_on_ground.load(Relaxed) == on_ground =>
            {
                // Keep the 60-tick correction. A quantized zero delta alone
                // cannot prove that a projectile stayed at the same position.
                if is_arrow
                    && (tick == 0 || !send_pos)
                    && !rot_changed
                    && !on_ground
                    && pos == base
                    && entity.has_no_gravity()
                    && !entity.synched_data.is_dirty()
                    && entity.velocity.load() == Vector3::new(0.0, 0.0, 0.0)
                    && entity.last_sent_velocity.load() == Vector3::new(0.0, 0.0, 0.0)
                    && (tick == 0 || Self::may_skip_arrow_repeat(entity, needs_sync))
                {
                    None
                } else if (send_pos && rot_changed) || is_arrow {
                    Some(MoveSync::PosRot(delta))
                } else if send_pos {
                    Some(MoveSync::Pos(delta))
                } else if rot_changed {
                    Some(MoveSync::Rot)
                } else {
                    None
                }
            }
            _ => {
                self.was_on_ground.store(on_ground, Relaxed);
                self.teleport_delay.store(0, Relaxed);
                Some(MoveSync::Absolute)
            }
        }
    }

    fn may_skip_arrow_repeat(entity: &Entity, needs_sync: bool) -> bool {
        if needs_sync
            || entity.sync_velocity.load(Relaxed)
            || entity.entity_type != &EntityType::ARROW
        {
            return false;
        }
        // A plugin may subscribe after the initial spawn and observe even
        // unchanged poses. Recheck the current server before each omission.
        entity
            .world
            .load()
            .server
            .upgrade()
            .is_some_and(|server| !server.plugin_manager.has_handlers::<PacketSentEvent>())
    }

    fn send_motion(&self, entity: &Entity, world: &World) {
        let velocity = entity.velocity.load();
        if entity.velocity_changed_since_sent() {
            entity.last_sent_velocity.store(velocity);
            self.send_to_tracking_players_editioned(
                &CEntityVelocity::new(VarInt(self.entity_id), velocity),
                &CSetActorMotion {
                    target_runtime_id: VarULong(self.entity_id as u64),
                    motion: velocity.to_f32_lossy(),
                    tick: VarULong(0),
                },
                world,
            );
        }
    }

    /// Java only -> Bedrock uses [`Self::send_bedrock_move`].
    fn send_move(&self, entity: &Entity, sync: MoveSync, yaw: u8, pitch: u8, world: &World) {
        let on_ground = entity.on_ground.load(Relaxed);
        let id = VarInt(self.entity_id);
        match sync {
            MoveSync::Pos(delta) => {
                self.send_to_tracking_players(&CUpdateEntityPos::new(id, delta, on_ground), world);
            }
            MoveSync::Rot => {
                self.send_to_tracking_players(
                    &CUpdateEntityRot::new(id, yaw, pitch, on_ground),
                    world,
                );
            }
            MoveSync::PosRot(delta) => self.send_to_tracking_players(
                &CUpdateEntityPosRot::new(id, delta, yaw, pitch, on_ground),
                world,
            ),
            MoveSync::Absolute => self.send_to_tracking_players(&self.absolute_move(entity), world),
        }
    }

    fn absolute_move(&self, entity: &Entity) -> impl ClientPacket + Sync + use<> {
        CEntityPositionSync::new(
            VarInt(self.entity_id),
            entity.pos.load(),
            entity.velocity.load(),
            entity.yaw.load(),
            entity.pitch.load(),
            entity.on_ground.load(Relaxed),
        )
        .with_head_yaw(entity.head_yaw.load())
    }

    fn bedrock_move_packet(
        &self,
        entity: &Entity,
        pos: Vector3<f64>,
        rot: [u8; 3],
        mut flags: u16,
    ) -> CMoveActorDelta {
        if entity.on_ground.load(Relaxed) {
            flags |= MOVE_ACTOR_DELTA_FLAG_ON_GROUND;
        }
        CMoveActorDelta::new(
            VarULong(self.entity_id as u64),
            flags,
            pos.x as f32,
            pos.y as f32,
            pos.z as f32,
            rot[0],
            rot[1],
            rot[2],
        )
    }

    /// Bedrock -> every tick, only changed fields.
    fn send_bedrock_move(&self, entity: &Entity, world: &World) {
        let pos = self.entity.bedrock_pos();
        let rot = Self::bedrock_move_rotation(entity);
        let last_pos = self.bedrock_pos.load();
        let last_rot = self.bedrock_rot.load();

        let passenger = self.entity.is_passenger();
        let mut flags = if !passenger && self.bedrock_pose_needs_sync.swap(false, Relaxed) {
            BEDROCK_POSITION_FIELDS | BEDROCK_ROTATION_FIELDS
        } else {
            0
        };
        if !passenger {
            for (now, last, flag) in [
                (pos.x, last_pos.x, MOVE_ACTOR_DELTA_FLAG_HAS_X),
                (pos.y, last_pos.y, MOVE_ACTOR_DELTA_FLAG_HAS_Y),
                (pos.z, last_pos.z, MOVE_ACTOR_DELTA_FLAG_HAS_Z),
            ] {
                if (now as f32).to_bits() != (last as f32).to_bits() {
                    flags |= flag;
                }
            }
        }
        for (i, flag) in [
            MOVE_ACTOR_DELTA_FLAG_HAS_PITCH,
            MOVE_ACTOR_DELTA_FLAG_HAS_YAW,
            MOVE_ACTOR_DELTA_FLAG_HAS_HEAD_YAW,
        ]
        .into_iter()
        .enumerate()
        {
            if rot[i] != last_rot[i] {
                flags |= flag;
            }
        }
        if flags == 0 {
            return;
        }

        if flags & BEDROCK_POSITION_FIELDS != 0 {
            self.bedrock_pos.store(pos);
        }
        self.bedrock_rot.store(rot);
        if !self.has_bedrock_watchers() {
            return;
        }
        self.send_to_tracking_players_bedrock(
            &self.bedrock_move_packet(entity, pos, rot, flags),
            world,
        );
    }

    fn bedrock_move_rotation(entity: &Entity) -> [u8; 3] {
        let [pitch, yaw, head_yaw, _] = entity.bedrock_rotation();
        [pitch, yaw, head_yaw].map(pack_degrees)
    }

    fn collect_indirect_passengers(
        entity: &Arc<dyn EntityBase>,
        result: &mut Vec<Arc<dyn EntityBase>>,
    ) {
        if let Ok(passengers) = entity.get_entity().passengers.try_lock() {
            for passenger in passengers.iter() {
                result.push(passenger.clone());
                Self::collect_indirect_passengers(passenger, result);
            }
        }
    }

    #[must_use]
    pub fn get_effective_range(&self) -> u32 {
        let mut effective_range = self.tracking_range;
        let mut passengers = Vec::new();
        Self::collect_indirect_passengers(&self.entity, &mut passengers);
        for passenger in passengers {
            let passenger_range = passenger.get_entity().entity_type.client_tracking_range;
            if passenger_range > effective_range {
                effective_range = passenger_range;
            }
        }
        effective_range
    }

    fn is_spectator(&self) -> bool {
        self.entity
            .get_player()
            .is_some_and(|player| player.gamemode.load() == GameMode::Spectator)
    }

    fn can_render(&self) -> bool {
        !self.entity.get_entity().is_removed() && self.entity.has_client_representation()
    }

    fn viewer_ready(player: &Player) -> bool {
        player.initial_spawn_complete.load(Ordering::Acquire) && !player.client.closed()
    }

    pub fn update_player(&self, player: &Arc<Player>, _world: &World) {
        if player.get_entity().entity_id == self.entity_id {
            return;
        }
        let entity_chunk = self.entity.get_entity().chunk_pos.load();
        if !player
            .watched_section
            .load()
            .is_within_distance(entity_chunk.x, entity_chunk.y)
        {
            self.remove_player(player);
            return;
        }
        let player_pos = player.get_entity().pos.load();
        let player_vd = get_view_distance(player).get() as i32;
        let entity_pos = self.entity.get_entity().pos.load();
        self.update_player_in_view(
            player,
            player_pos,
            player_vd,
            entity_chunk,
            entity_pos,
            self.get_effective_range(),
            true,
            || self.add_pairing(player),
        );
    }

    #[expect(clippy::too_many_arguments)]
    fn update_player_in_view(
        &self,
        player: &Arc<Player>,
        player_pos: Vector3<f64>,
        player_vd: i32,
        entity_chunk: Vector2<i32>,
        entity_pos: Vector3<f64>,
        effective_range: u32,
        chunk_changed: bool,
        add_pairing: impl FnOnce(),
    ) {
        if !Self::viewer_ready(player)
            || !self.can_render()
            || !in_tracking_range(player_pos, entity_pos, player_vd, effective_range)
            || (self.is_spectator() && player.gamemode.load() != GameMode::Spectator)
        {
            self.remove_player(player);
            return;
        }
        if !chunk_changed && self.is_seen_by(&player.gameprofile.id) {
            return;
        }

        // A newly visible actor follows the terrain packet, including after a crossing.
        let chunk_ready = player
            .chunk_sender
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_chunk_ready(&entity_chunk);
        if !chunk_ready {
            self.remove_player(player);
            return;
        }
        if chunk_changed && self.is_seen_by(&player.gameprofile.id) {
            return;
        }

        // A drop stays at the checked chunk while its spawn is queued.
        let base = self.entity.get_entity();
        let pairing = base.hold_actor_motion();
        if base.is_removed() {
            self.remove_player(player);
            return;
        }
        if pairing.is_some() && base.chunk_pos.load() != entity_chunk {
            return;
        }
        let inserted = {
            let mut viewers = self
                .seen_by
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let inserted = viewers.insert(player.gameprofile.id, player.clone());
            if inserted {
                self.pending_spawns.fetch_add(1, Relaxed);
                if matches!(player.client.as_ref(), ClientPlatform::Bedrock(_)) {
                    self.bedrock_watchers.fetch_add(1, Relaxed);
                }
            }
            inserted
        };
        if inserted {
            add_pairing();
            self.pending_spawns.fetch_sub(1, Ordering::Release);
        }
    }

    pub fn update_players(&self, players: &[Arc<Player>], _world: &World) {
        self.update_players_with_pairing(players, None, |player| self.add_pairing(player));
    }

    fn update_players_with_pairing(
        &self,
        players: &[Arc<Player>],
        server: Option<&Server>,
        mut add_pairing: impl FnMut(&Arc<Player>),
    ) {
        if players.is_empty() {
            return;
        }
        let entity_chunk = self.entity.get_entity().chunk_pos.load();
        let mut lazy_state: Option<(Vector3<f64>, u32)> = None;
        for player in players {
            let player_entity = player.get_entity();
            if player_entity.entity_id == self.entity_id {
                continue;
            }
            if !player
                .watched_section
                .load()
                .is_within_distance(entity_chunk.x, entity_chunk.y)
            {
                self.remove_player(player);
                continue;
            }
            let (entity_pos, effective_range) = *lazy_state.get_or_insert_with(|| {
                (
                    self.entity.get_entity().pos.load(),
                    self.get_effective_range(),
                )
            });
            let player_pos = player_entity.pos.load();
            let player_vd = view_distance_with_server(player, server).get() as i32;
            self.update_player_in_view(
                player,
                player_pos,
                player_vd,
                entity_chunk,
                entity_pos,
                effective_range,
                true,
                || add_pairing(player),
            );
        }
    }

    fn update_players_from_snapshots(&self, snapshots: &PlayerViews<'_>, chunk_changed: bool) {
        if snapshots.players.is_empty() {
            return;
        }
        let base = self.entity.get_entity();
        let entity_chunk = base.chunk_pos.load();
        let mut lazy_state: Option<(Vector3<f64>, u32)> = None;
        // A few moving viewers can reuse a pairing proved for their entire
        // roster. Size the spatial index by the actual subset, though.
        let index_worthwhile = snapshots.players.len() >= MIN_INDEXED_PLAYER_VIEWS;
        let large_roster = index_worthwhile
            || snapshots
                .roster
                .is_some_and(|roster| roster.len() >= MIN_INDEXED_PLAYER_VIEWS);
        let candidates = if large_roster && let Some(bounds) = snapshots.bounds() {
            let position = base.pos.load();
            // Passengers can only extend the base range. When it covers the
            // snapshot, defer walking the passenger tree until a pairing changes.
            let range = (!bounds.includes_all(position, self.tracking_range))
                .then(|| self.get_effective_range());
            // A roster inside the tightest circular range also fits both
            // conservative search windows. It can reconcile without an index.
            let all_in_range = range.is_none_or(|range| {
                range != self.tracking_range && bounds.includes_all(position, range)
            });
            if !all_in_range
                && let Some(range) = range
                && index_worthwhile
                && let Some(index) = snapshots.index()
                && let Some(nearby) = index.nearby(position, range)
            {
                lazy_state = Some((position, range));
                Some(index.ordered_candidates(
                    nearby,
                    self.viewers().iter().map(|viewer| viewer.gameprofile.id),
                ))
            } else {
                self.reconcile_dense_viewers(
                    snapshots,
                    entity_chunk,
                    position,
                    range,
                    chunk_changed,
                    all_in_range,
                );
                return;
            }
        } else {
            None
        };
        let mut check = |snap: &PlayerViewSnapshot<'_>| {
            if snap.entity_id == self.entity_id {
                return;
            }
            if !snap
                .watched
                .is_within_distance(entity_chunk.x, entity_chunk.y)
            {
                self.remove_player(snap.player);
                return;
            }
            let (entity_pos, effective_range) = *lazy_state.get_or_insert_with(|| {
                (
                    self.entity.get_entity().pos.load(),
                    self.get_effective_range(),
                )
            });
            self.update_player_in_view(
                snap.player,
                snap.pos,
                snap.view_distance,
                entity_chunk,
                entity_pos,
                effective_range,
                chunk_changed,
                || self.add_pairing(snap.player),
            );
        };
        if let Some(candidates) = candidates {
            tracing::trace!(
                target: "sculith::entity_tracking",
                entity = self.entity_id,
                roster = snapshots.players.len(),
                candidates = candidates.len(),
                "Narrowed entity visibility candidates"
            );
            for index in candidates {
                check(&snapshots.players[index]);
            }
        } else {
            for snap in &snapshots.players {
                check(snap);
            }
        }
    }

    fn reconcile_dense_viewers(
        &self,
        snapshots: &PlayerViews<'_>,
        chunk: Vector2<i32>,
        position: Vector3<f64>,
        range: Option<u32>,
        chunk_changed: bool,
        all_in_range: bool,
    ) {
        snapshots
            .chunks
            .get_or_init(ChunkViews::default)
            .with_chunk(
                chunk,
                snapshots.players.iter().map(|view| view.watched),
                |coverage| {
                    let first = if chunk_changed {
                        // A paired viewer can require removal if the destination terrain is pending.
                        0
                    } else {
                        let Some(first) = self.first_visibility_change(
                            snapshots,
                            coverage,
                            position,
                            range.unwrap_or(self.tracking_range),
                            all_in_range,
                        ) else {
                            return;
                        };
                        first
                    };

                    // A pairing callback can change a later viewer or the actor. Keep applying
                    // transitions in roster order with the live checks after the first change.
                    let range = range.unwrap_or_else(|| self.get_effective_range());
                    for (index, snap) in snapshots.players.iter().enumerate().skip(first) {
                        if snap.entity_id == self.entity_id {
                            continue;
                        }
                        if !coverage.watches(index) {
                            self.remove_player(snap.player);
                            continue;
                        }
                        self.update_player_in_view(
                            snap.player,
                            snap.pos,
                            snap.view_distance,
                            chunk,
                            position,
                            range,
                            chunk_changed,
                            || self.add_pairing(snap.player),
                        );
                    }
                },
            );
    }

    fn first_visibility_change(
        &self,
        snapshots: &PlayerViews<'_>,
        coverage: &ChunkView,
        position: Vector3<f64>,
        range: u32,
        all_in_range: bool,
    ) -> Option<usize> {
        let renderable = self.can_render();
        let spectator = self.is_spectator();
        let viewers = self
            .seen_by
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let roster_paired = snapshots
            .roster
            .is_some_and(|roster| viewers.is_roster_paired(roster));
        if roster_paired && renderable && !spectator && all_in_range && coverage.all_watched() {
            if snapshots.all_ready() {
                return None;
            }
            return snapshots.players.iter().position(|view| {
                view.entity_id != self.entity_id && !Self::viewer_ready(view.player)
            });
        }
        let mut all_paired = true;
        let first = snapshots
            .players
            .iter()
            .enumerate()
            .find_map(|(index, view)| {
                if view.entity_id == self.entity_id {
                    return None;
                }
                let paired =
                    roster_paired || viewers.players.contains_key(&view.player.gameprofile.id);
                all_paired &= paired;
                let visible = renderable
                    && coverage.watches(index)
                    && (all_in_range
                        || in_tracking_range(view.pos, position, view.view_distance, range))
                    && Self::viewer_ready(view.player)
                    && (!spectator || view.player.gamemode.load() == GameMode::Spectator);
                (paired != visible).then_some(index)
            });
        if first.is_none()
            && all_paired
            && !roster_paired
            && let Some(roster) = snapshots.roster
            && snapshots.players.len() == roster.len()
        {
            // Only a complete scan can establish membership for the roster.
            viewers
                .cache()
                .paired_roster
                .get_or_init(|| Arc::downgrade(roster));
        }
        first
    }

    fn encode_restored_java_actor(
        actor: &dyn EntityBase,
        item: Option<&ItemEntity>,
        version: JavaMinecraftVersion,
    ) -> Option<SharedJavaPackets> {
        Self::encode_restored_java_frames(actor, item, version).map(Into::into)
    }

    fn encode_restored_java_frames(
        actor: &dyn EntityBase,
        item: Option<&ItemEntity>,
        version: JavaMinecraftVersion,
    ) -> Option<Vec<Bytes>> {
        let mut packets = Vec::with_capacity(3);
        Self::append_restored_java_frames(actor, item, version, &mut packets)?;
        Some(packets)
    }

    fn append_restored_java_frames(
        actor: &dyn EntityBase,
        item: Option<&ItemEntity>,
        version: JavaMinecraftVersion,
        packets: &mut Vec<Bytes>,
    ) -> Option<()> {
        let base = actor.get_entity();
        packets.push(
            JavaClient::serialize_packet_for_version(&base.create_spawn_packet(), version).ok()?,
        );
        let metadata = if let Some(item) = item {
            Some(item.java_item_spawn_metadata(item.try_spawn_stack()?, version)?)
        } else {
            actor
                .java_spawn_metadata(version)
                .map(|data| CSetEntityMetadata::new(base.entity_id.into(), data))
        };
        if let Some(packet) = metadata {
            packets.push(JavaClient::serialize_packet_for_version(&packet, version).ok()?);
        }
        if actor.get_living_entity().is_some() {
            packets.push(
                JavaClient::serialize_packet_for_version(
                    &Self::initial_head_rotation(base),
                    version,
                )
                .ok()?,
            );
        }
        if let Some(packet) = Self::non_default_java_metadata(base, version) {
            packets.push(JavaClient::serialize_packet_for_version(&packet, version).ok()?);
        }
        Some(())
    }

    fn encode_restored_bedrock_actor(
        actor: &dyn EntityBase,
        item: Option<(&ItemEntity, bool)>,
    ) -> Option<Bytes> {
        let Some((item, legacy)) = item else {
            return Self::encode_bedrock_spawn(&bedrock_actor_spawn_packet(actor, true));
        };
        let mut data = Vec::new();
        BedrockClient::write_raw_packet(
            &item.bedrock_item_spawn_packet(&item.try_spawn_stack()?, legacy),
            &mut data,
        )
        .ok()?;
        Some(data.into())
    }

    fn encode_bedrock_spawn(packet: &CAddActor) -> Option<Bytes> {
        // An arrow's pose, identifier and base metadata fit in one allocation.
        let mut data = Vec::with_capacity(128);
        BedrockClient::write_raw_packet(packet, &mut data).ok()?;
        Some(data.into())
    }

    fn pair_stationary_arrow<'p>(
        &self,
        world: &World,
        server: &Server,
        players: &'p [Arc<Player>],
    ) -> Cow<'p, [Arc<Player>]> {
        let Some(_native) = server.plugin_manager.try_without_native_code() else {
            return Cow::Borrowed(players);
        };
        if server.plugin_manager.has_handlers::<PacketSentEvent>()
            || server
                .plugin_manager
                .has_handlers::<BedrockConnectionPacketSentEvent>()
        {
            return Cow::Borrowed(players);
        }
        arrow_group::ArrowRecipients::new(players).pair_one(self, world, server, players)
    }

    fn try_pair_restored_actor(
        &self,
        world: &World,
        chunk: Vector2<i32>,
        mob: Option<&RestoredMobSpawn>,
        java_recipients: &mut FxHashMap<u64, Arc<ClientPlatform>>,
    ) {
        let base = self.entity.get_entity();
        let position = base.pos.load();
        let item = (self.entity.as_ref() as &dyn std::any::Any).downcast_ref::<ItemEntity>();
        let mut java = None;
        let mut bedrock = [None, None];
        let players = world.players.load();
        for player in players.iter() {
            if player.waiting_for_vehicle(base.entity_uuid)
                || !in_tracking_range(
                    player.get_entity().pos.load(),
                    position,
                    get_view_distance(player).get() as i32,
                    self.tracking_range,
                )
            {
                continue;
            }
            // Keep the terrain ready and the viewer unpaired until the initial packets
            // are queued. Ordinary pairing will pick up anyone we could not serve.
            let Some(_chunk) = try_ready_regional_viewer(player, world, chunk) else {
                continue;
            };
            let Ok(mut viewers) = self.seen_by.try_write() else {
                continue;
            };
            if base.is_removed() || base.chunk_pos.load() != chunk {
                break;
            }
            if let Some(mob) = mob
                && !self
                    .entity
                    .get_living_entity()
                    .is_some_and(|living| mob.is_fresh(base, living.health.load()))
            {
                break;
            }
            if viewers.players.contains_key(&player.gameprofile.id) {
                continue;
            }
            let queued = match player.client.as_ref() {
                ClientPlatform::Java(client) if client.version.load().uses_26_4_layout() => {
                    let packets = mob.map_or_else(
                        || {
                            java.get_or_insert_with(|| {
                                Self::encode_restored_java_actor(
                                    self.entity.as_ref(),
                                    item,
                                    CURRENT_MC_VERSION,
                                )
                            })
                            .as_ref()
                        },
                        |mob| Some(&mob.java),
                    );
                    let queued =
                        packets.is_some_and(|packets| client.try_enqueue_shared_packets(packets));
                    if queued {
                        java_recipients.insert(client.id, player.client.clone());
                    }
                    queued
                }
                ClientPlatform::Bedrock(client) if client.is_current_protocol() => {
                    let data = mob.map_or_else(
                        || {
                            // Only item actors embed a versioned stack. Other actors
                            // still share one frame before identifier translation.
                            let legacy = item.is_some() && !client.uses_26_70_layout();
                            bedrock[usize::from(legacy)]
                                .get_or_insert_with(|| {
                                    Self::encode_restored_bedrock_actor(
                                        self.entity.as_ref(),
                                        item.map(|stack| (stack, legacy)),
                                    )
                                })
                                .as_ref()
                        },
                        |mob| Some(&mob.bedrock),
                    );
                    let queued = data.is_some_and(|data| {
                        client.try_enqueue_packet_data_unobserved(data.clone())
                    });
                    if queued {
                        self.bedrock_watchers.fetch_add(1, Relaxed);
                    }
                    queued
                }
                _ => false,
            };
            if queued {
                viewers.insert(player.gameprofile.id, player.clone());
            }
        }
    }

    fn initial_head_rotation(base: &Entity) -> CHeadRot {
        CHeadRot::new(
            base.entity_id.into(),
            (base.head_yaw.load() * 256.0 / 360.0).rem_euclid(256.0) as u8,
        )
    }

    fn non_default_java_metadata(
        base: &Entity,
        version: JavaMinecraftVersion,
    ) -> Option<CSetEntityMetadata> {
        base.synched_data
            .get_non_default_values_for_version(&version)
            .map(|data| CSetEntityMetadata::new(base.entity_id.into(), data))
    }

    fn encode_pairing_java_metadata(&self, version: JavaMinecraftVersion) -> Option<Bytes> {
        let packet = Self::non_default_java_metadata(self.entity.get_entity(), version)?;
        JavaClient::serialize_packet_for_version(&packet, version).ok()
    }

    fn attached_java_viewer(player: &Player, client: &JavaClient, server: &Server) -> bool {
        client
            .player
            .load()
            .as_deref()
            .is_some_and(|attached| std::ptr::eq(attached, player))
            && std::ptr::eq(player.get_entity().world.load().server.as_ptr(), server)
    }

    fn pairing_java_metadata(
        &self,
        player: &Player,
        client: &JavaClient,
        shared: Option<(&Server, &mut JavaPairingMetadata)>,
    ) -> Option<Bytes> {
        let version = client.version.load();
        let Some((server, cached)) = shared else {
            return self.encode_pairing_java_metadata(version.native_codec());
        };
        if version.is_native()
            && Self::attached_java_viewer(player, client, server)
            && let Some(_native_free) = server.plugin_manager.try_without_native_code()
            && !server.plugin_manager.has_handlers::<PacketSentEvent>()
        {
            return cached
                .get_mut(version)
                .get_or_init(|| self.encode_pairing_java_metadata(version))
                .clone();
        }
        *cached = JavaPairingMetadata::default();
        self.encode_pairing_java_metadata(version.native_codec())
    }

    pub fn add_pairing(&self, player: &Arc<Player>) {
        player.client.try_enqueue_spawn_packet(&self.entity);
        player.try_restore_vehicle(&self.entity);
        self.finish_pairing(player, None);
    }

    fn send_pairing_equipment(&self, living: &LivingEntity, client: &ClientPlatform) {
        use sculith_protocol::bedrock::{
            client::CMobArmorEquipment, server::inventory_transaction::WINDOW_ID_OFF_HAND,
        };

        // The viewer is already tracked, so a missed initial update won't be
        // retried. Release the slots before encoding or invoking packet hooks.
        let mut slots = living.snapshot_equipped_stacks();
        let subject = self.entity.get_player();
        // A player's equipment map may still contain the hand restored at login.
        // Read the selected hotbar slot after releasing the equipment lock.
        slots.retain(|(slot, stack)| {
            !stack.is_empty() && (subject.is_none() || *slot != EquipmentSlot::MAIN_HAND)
        });
        if let Some(subject) = subject {
            let held = subject.inventory().held_item();
            if !held.is_empty() {
                slots.insert(0, (EquipmentSlot::MAIN_HAND, held));
            }
        }
        if slots.is_empty() {
            return;
        }
        match client {
            ClientPlatform::Java(client) => {
                let equipment = slots
                    .into_iter()
                    .map(|(slot, stack)| (slot.discriminant(), ItemStackSerializer::from(stack)))
                    .collect();
                let packet = CSetEquipment::new(self.entity_id.into(), equipment);
                if let Ok(data) = client.serialize_packet(&packet) {
                    client.try_enqueue_packet(data);
                }
            }
            ClientPlatform::Bedrock(client) => {
                let stack_at = |slot: &EquipmentSlot| {
                    slots
                        .iter()
                        .find(|(s, _)| s == slot)
                        .map(|(_, stack)| stack)
                };
                for (slot, window) in [
                    (EquipmentSlot::MAIN_HAND, 0),
                    (EquipmentSlot::OFF_HAND, WINDOW_ID_OFF_HAND as u8),
                ] {
                    if let Some(stack) = stack_at(&slot) {
                        let packet = living.bedrock_hand_equipment(
                            stack,
                            window,
                            !client.uses_26_70_layout(),
                        );
                        if let Ok(data) = client.serialize_packet(&packet) {
                            client.try_enqueue_packet(data);
                        }
                    }
                }
                if slots.iter().any(|(slot, _)| slot.is_armor_slot()) {
                    let descriptor = |slot| {
                        stack_at(&slot)
                            .map(|stack| client.inventory_stack(stack))
                            .unwrap_or_default()
                    };
                    let armor = CMobArmorEquipment {
                        target_runtime_id: (self.entity_id as u64).into(),
                        head: descriptor(EquipmentSlot::HEAD),
                        chest: descriptor(EquipmentSlot::CHEST),
                        legs: descriptor(EquipmentSlot::LEGS),
                        feet: descriptor(EquipmentSlot::FEET),
                        body: descriptor(EquipmentSlot::BODY),
                    };
                    if let Ok(data) = client.serialize_packet(&armor) {
                        client.try_enqueue_packet(data);
                    }
                }
            }
        }
    }

    #[allow(clippy::too_many_lines)]
    fn finish_pairing(
        &self,
        player: &Arc<Player>,
        java_metadata: Option<(&Server, &mut JavaPairingMetadata)>,
    ) {
        let target_player = self.entity.get_player();
        if let Some(target_player) = target_player {
            let skin_parts = target_player.config.load().skin_parts;
            let target_entity = target_player.get_entity();
            let target_id = target_entity.entity_id;

            if let ClientPlatform::Java(client) = player.client.as_ref() {
                let version = client.version.load().native_codec();
                let mut buf = Vec::new();
                for meta in [
                    Metadata::new(
                        sculith_data::tracked_data::player::PLAYER_MODE_CUSTOMISATION,
                        skin_parts,
                    ),
                    Metadata::new(
                        sculith_data::tracked_data::player::PLAYER_MODE_CUSTOMIZATION_ID,
                        skin_parts,
                    ),
                ] {
                    let _ = meta.write(&mut buf, &version);
                }
                buf.put_u8(255);
                let meta_packet = CSetEntityMetadata::new(target_id.into(), buf.into());
                if let Ok(packet_data) =
                    JavaClient::serialize_packet_for_version(&meta_packet, version)
                {
                    client.try_enqueue_packet(packet_data);
                }

                let head_yaw = target_entity.head_yaw.load();
                // TODO: use `sculith_util::math::pack_degrees`.
                let head_rot_packet = CHeadRot::new(
                    target_id.into(),
                    (head_yaw * 256.0 / 360.0).rem_euclid(256.0) as u8,
                );
                if let Ok(data) = client.serialize_packet(&head_rot_packet) {
                    client.try_enqueue_packet(data);
                }
            }
        } else if self.entity.get_living_entity().is_some()
            && let ClientPlatform::Java(client) = player.client.as_ref()
        {
            let head_rot_packet = Self::initial_head_rotation(self.entity.get_entity());
            if let Ok(data) = client.serialize_packet(&head_rot_packet) {
                client.try_enqueue_packet(data);
            }
        }

        let vel = self.entity.get_entity().velocity.load();
        if vel.length_squared() > 1e-4 {
            match player.client.as_ref() {
                ClientPlatform::Java(client) => {
                    let motion = CEntityVelocity::new(self.entity_id.into(), vel);
                    if let Ok(data) = client.serialize_packet(&motion) {
                        client.try_enqueue_packet(data);
                    }
                }
                ClientPlatform::Bedrock(client) => {
                    let motion =
                        sculith_protocol::bedrock::client::set_actor_motion::CSetActorMotion {
                            target_runtime_id: (self.entity_id as u64).into(),
                            motion: vel.to_f32_lossy(),
                            tick: 0u64.into(),
                        };
                    if let Ok(data) = client.serialize_packet(&motion) {
                        client.try_enqueue_packet(data);
                    }
                }
            }
        }

        if let ClientPlatform::Java(client) = player.client.as_ref()
            && let Some(data) = self.pairing_java_metadata(player, client, java_metadata)
        {
            client.try_enqueue_packet(data);
        }

        if let Some(living) = self.entity.get_living_entity() {
            // The Bedrock AddPlayer path already queues hands and armor.
            let equipment_in_player_spawn = target_player.is_some()
                && matches!(player.client.as_ref(), ClientPlatform::Bedrock(_));
            if !equipment_in_player_spawn {
                self.send_pairing_equipment(living, player.client.as_ref());
            }

            if let Ok(effects_guard) = living.active_effects.try_lock() {
                for effect in effects_guard.values() {
                    if !player.client.supports_effect(effect.effect_type) {
                        continue;
                    }
                    match player.client.as_ref() {
                        ClientPlatform::Java(client) => {
                            let mut flags: i8 = 0;
                            if effect.ambient {
                                flags |= 0x01;
                            }
                            if effect.show_particles {
                                flags |= 0x02;
                            }
                            if effect.show_icon {
                                flags |= 0x04;
                            }
                            let pkt = sculith_protocol::java::client::play::CUpdateMobEffect::new(
                                self.entity_id.into(),
                                i32::from(effect.effect_type.id).into(),
                                i32::from(effect.amplifier).into(),
                                effect.duration.into(),
                                flags,
                            );
                            if let Ok(data) = client.serialize_packet(&pkt) {
                                client.try_enqueue_packet(data);
                            }
                        }
                        ClientPlatform::Bedrock(client) => {
                            let effect_id =
                                if living.entity.entity_type.mob && client.is_current_protocol() {
                                    BedrockEffectParticles::viewer_effect_id(effect.effect_type)
                                } else {
                                    effect.effect_type.to_bedrock_id()
                                };
                            let Some(effect_id) = effect_id else {
                                continue;
                            };
                            let tick = living.entity.world.load().get_world_age().max(0) as u64;
                            let pkt = sculith_protocol::bedrock::client::CMobEffect {
                                target_runtime_id: (self.entity_id as u64).into(),
                                event_id: sculith_protocol::bedrock::client::CMobEffect::EVENT_ADD,
                                effect_id: effect_id.into(),
                                effect_amplifier: i32::from(effect.amplifier).into(),
                                show_particles: effect.show_particles,
                                effect_duration_ticks: effect.duration.into(),
                                tick: tick.into(),
                                ambient: effect.ambient,
                            };
                            if let Ok(data) = client.serialize_packet(&pkt) {
                                client.try_enqueue_packet(data);
                            }
                        }
                    }
                }
            }
        }

        if let Ok(passengers) = self.entity.get_entity().passengers.try_lock()
            && !passengers.is_empty()
        {
            match player.client.as_ref() {
                ClientPlatform::Java(client) => {
                    let passenger_ids: Vec<VarInt> = passengers
                        .iter()
                        .map(|p| VarInt(p.get_entity().entity_id))
                        .collect();
                    let packet = CSetPassengers::new(VarInt(self.entity_id), &passenger_ids);
                    if let Ok(data) = client.serialize_packet(&packet) {
                        client.try_enqueue_packet(data);
                    }
                }
                ClientPlatform::Bedrock(client) => {
                    for (idx, p) in passengers.iter().enumerate() {
                        let link = sculith_protocol::bedrock::client::CSetActorLink {
                            link: sculith_protocol::bedrock::client::common::ActorLink {
                                ridden_unique_id: i64::from(self.entity_id).into(),
                                rider_unique_id: i64::from(p.get_entity().entity_id).into(),
                                link_type: if idx == 0 { 1 } else { 2 },
                                immediate: true,
                                rider_initiated: false,
                                vehicle_angular_velocity: 0.0,
                            },
                        };
                        if let Ok(data) = client.serialize_packet(&link) {
                            client.try_enqueue_packet(data);
                        }
                    }
                }
            }
        }

        if let Ok(vehicle_guard) = self.entity.get_entity().vehicle.try_lock()
            && let Some(vehicle) = vehicle_guard.as_ref().and_then(std::sync::Weak::upgrade)
            && let Ok(vehicle_passengers) = vehicle.get_entity().passengers.try_lock()
        {
            match player.client.as_ref() {
                ClientPlatform::Java(client) => {
                    let passenger_ids: Vec<VarInt> = vehicle_passengers
                        .iter()
                        .map(|p| VarInt(p.get_entity().entity_id))
                        .collect();
                    let packet =
                        CSetPassengers::new(VarInt(vehicle.get_entity().entity_id), &passenger_ids);
                    if let Ok(data) = client.serialize_packet(&packet) {
                        client.try_enqueue_packet(data);
                    }
                }
                ClientPlatform::Bedrock(client) => {
                    let vehicle_id = vehicle.get_entity().entity_id;
                    for (idx, p) in vehicle_passengers.iter().enumerate() {
                        if p.get_entity().entity_id == self.entity_id {
                            let link = sculith_protocol::bedrock::client::CSetActorLink {
                                link: sculith_protocol::bedrock::client::common::ActorLink {
                                    ridden_unique_id: i64::from(vehicle_id).into(),
                                    rider_unique_id: i64::from(self.entity_id).into(),
                                    link_type: if idx == 0 { 1 } else { 2 },
                                    immediate: true,
                                    rider_initiated: false,
                                    vehicle_angular_velocity: 0.0,
                                },
                            };
                            if let Ok(data) = client.serialize_packet(&link) {
                                client.try_enqueue_packet(data);
                            }
                        }
                    }
                }
            }
        }
    }

    fn item_frame(&self) -> Option<&crate::entity::decoration::item_frame::ItemFrameEntity> {
        let kind = self.entity.get_entity().entity_type.id;
        if kind != EntityType::ITEM_FRAME.id && kind != EntityType::GLOW_ITEM_FRAME.id {
            return None;
        }
        self.entity.cast_any().downcast_ref()
    }

    pub fn remove_pairing(&self, player: &Player) {
        let entity_ids = [self.entity_id.into()];
        match player.client.as_ref() {
            ClientPlatform::Java(client) => {
                let packet = CRemoveEntities::new(&entity_ids);
                if let Ok(data) = client.serialize_packet(&packet) {
                    client.try_enqueue_packet(data);
                }
            }
            ClientPlatform::Bedrock(client) => {
                client.retire_camera_attachment(Some(self.entity_id));
                if let Some(frame) = self.item_frame() {
                    frame.restore_bedrock_block(client);
                    return;
                }
                let packet = CRemoveActor::new(VarLong(i64::from(self.entity_id)));
                if let Ok(data) = client.serialize_packet(&packet) {
                    client.try_enqueue_packet(data);
                }
            }
        }
    }

    fn take_removal_viewers(&self) -> (Viewers, u32) {
        let mut guard = self
            .seen_by
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let bedrock_count = self.bedrock_watchers.swap(0, Relaxed);
        (std::mem::take(&mut *guard), bedrock_count)
    }

    pub fn broadcast_removed(&self, world: &World) {
        let (viewers, bedrock_count) = self.take_removal_viewers();
        // An unchanged arrow group shares the same immutable recipients. Pairing
        // edits detach its cache. Avoid building a fresh index for a lone actor.
        let shared =
            matches!(viewers.players, ViewerMap::Shared(_)) && viewers.cache.get().is_some();
        let start = tick_phases::RemovalPhases::start();
        let server = Some(&world.server);
        if viewers.players.len() != bedrock_count as usize {
            let ids = [self.entity_id.into()];
            let packet = CRemoveEntities::new(&ids);
            if shared {
                World::broadcast_java_clients_with_server(
                    &packet,
                    viewers
                        .java_clients()
                        .iter()
                        .filter_map(|client| client.java()),
                    server,
                );
            } else {
                World::broadcast_java_players_with_server(
                    &packet,
                    viewers.players.values(),
                    server,
                );
            }
        }
        let split = start.map(|_| Instant::now());
        if bedrock_count != 0
            && let Some(frame) = self.item_frame()
        {
            for client in viewers.bedrock_clients().iter() {
                client.retire_camera_attachment(Some(self.entity_id));
                frame.restore_bedrock_block(client);
            }
        } else if bedrock_count != 0 {
            let packet = CRemoveActor::new(VarLong(i64::from(self.entity_id)));
            let retire = |client: &&Arc<BedrockClient>| {
                client.retire_camera_attachment(Some(self.entity_id));
            };
            if shared {
                World::broadcast_bedrock_grouped_with_server(
                    &packet,
                    viewers.bedrock_clients().iter().inspect(retire),
                    server,
                );
            } else {
                World::broadcast_bedrock_grouped_with_server(
                    &packet,
                    viewers
                        .players
                        .values()
                        .filter_map(|player| player.client.bedrock())
                        .inspect(retire),
                    server,
                );
            }
        }
        tick_phases::RemovalPhases::record(start, split, |totals, java, bedrock| {
            totals.java += java;
            totals.bedrock += bedrock;
        });
    }

    fn try_regional_move_viewers(
        &self,
        chunk: Vector2<i32>,
    ) -> Option<RwLockReadGuard<'_, Viewers>> {
        let section = self.last_section_pos.load();
        if (section.x, section.z) != (chunk.x, chunk.y) {
            return None;
        }
        self.try_regional_pairings()
    }

    fn try_regional_pairings(&self) -> Option<RwLockReadGuard<'_, Viewers>> {
        // Keep each existing pairing alive until its frame is queued. Spawns run
        // outside this lock because their callbacks can themselves change viewers.
        let viewers = self.seen_by.try_read().ok()?;
        (self.pending_spawns.load(Ordering::Acquire) == 0).then_some(viewers)
    }

    pub(crate) fn with_bedrock_camera_viewer(
        &self,
        player: &Player,
        actor: &Entity,
        queue: impl FnOnce() -> bool,
    ) -> bool {
        let Some(viewers) = self.try_regional_pairings() else {
            return false;
        };
        if !std::ptr::eq(self.entity.get_entity(), actor)
            || self.entity.get_player().is_some_and(|target| {
                !target.has_stable_world_membership() || target.client.closed()
            })
            || self
                .entity
                .get_living_entity()
                .is_some_and(LivingEntity::is_dead_or_dying)
        {
            return false;
        }
        viewers
            .players
            .get(&player.gameprofile.id)
            .is_some_and(|viewer| std::ptr::eq(viewer.as_ref(), player))
            && queue()
    }

    #[allow(
        clippy::readonly_write_lock,
        reason = "Serialize actor retirement with camera pairing"
    )]
    pub(super) fn retire_bedrock_camera_viewers(&self) {
        // Explicit Bedrock respawn projection can remove a Java actor without removing its
        // pairing. Exclude concurrent camera attachments until the old cameras are detached.
        let viewers = self
            .seen_by
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for client in viewers
            .players
            .values()
            .filter_map(|viewer| viewer.client.bedrock())
        {
            client.retire_camera_attachment(Some(self.entity_id));
        }
    }

    /// The region holds the actor motion guard and its current chunk assignment.
    fn try_publish_actor_move(
        &self,
        world: &World,
        entity: &Entity,
        java_recipients: &mut FxHashMap<u64, Arc<ClientPlatform>>,
    ) {
        let chunk = entity.chunk_pos.load();
        let section = self.last_section_pos.load();
        let crossed_chunk = (section.x, section.z) != (chunk.x, chunk.y);
        if crossed_chunk
            && !entity.entity_type.mob
            && !crate::entity::projectile::regional::supports_regional_flight(entity.entity_type)
        {
            return;
        }
        // Full positions can reach already paired viewers before the world
        // refreshes the tracking section. The new chunk still has to be ready.
        let Some(viewers) = self.try_regional_pairings() else {
            return;
        };
        let pos = entity.pos.load();
        // A living actor's world tick count can stay fixed during regional travel.
        let send_java = (entity.entity_type.mob
            || entity
                .tick_count
                .load(Relaxed)
                .cast_unsigned()
                .is_multiple_of(self.update_interval.max(1)))
            && (self.java_pose_needs_sync.load(Relaxed)
                || (pos - entity.last_sent_pos.load()).length_squared()
                    >= f64::from(MIN_MOVE_DISTANCE_SQUARED));
        let bedrock_pos = self.entity.bedrock_pos();
        let send_bedrock = self.has_bedrock_watchers()
            && (self.bedrock_pose_needs_sync.load(Relaxed)
                || bedrock_pos.to_f32_lossy() != self.bedrock_pos.load().to_f32_lossy());
        if !send_java && !send_bedrock {
            return;
        }

        let bedrock_rot = Self::bedrock_move_rotation(entity);
        let mut java_packet = None;
        let mut bedrock_packet = None;
        let mut java = RegionalMoveDelivery::default();
        let mut bedrock = RegionalMoveDelivery::default();
        for player in viewers.players.values() {
            let in_range = !crossed_chunk
                || in_tracking_range(
                    player.get_entity().pos.load(),
                    pos,
                    get_view_distance(player).get() as i32,
                    self.tracking_range,
                );
            match player.client.as_ref() {
                ClientPlatform::Java(client) if send_java => {
                    java.viewers += 1;
                    if !in_range || !client.version.load().uses_26_4_layout() {
                        continue;
                    }
                    let Some(_chunk) = try_ready_regional_viewer(player, world, chunk) else {
                        continue;
                    };
                    let data = java_packet.get_or_insert_with(|| {
                        JavaClient::serialize_packet_for_version(
                            &self.absolute_move(entity),
                            CURRENT_MC_VERSION,
                        )
                    });
                    if data
                        .as_ref()
                        .is_ok_and(|data| client.try_enqueue_packet_data_unobserved(data.clone()))
                    {
                        java.queued += 1;
                        java_recipients
                            .entry(client.id)
                            .or_insert_with(|| player.client.clone());
                    }
                }
                ClientPlatform::Bedrock(client) if send_bedrock => {
                    bedrock.viewers += 1;
                    if !in_range || !client.is_current_protocol() {
                        continue;
                    }
                    let Some(_chunk) = try_ready_regional_viewer(player, world, chunk) else {
                        continue;
                    };
                    // Each included coordinate carries the full position on that axis.
                    let data = bedrock_packet.get_or_insert_with(|| {
                        client.serialize_packet(&self.bedrock_move_packet(
                            entity,
                            bedrock_pos,
                            bedrock_rot,
                            BEDROCK_POSITION_FIELDS | BEDROCK_ROTATION_FIELDS,
                        ))
                    });
                    bedrock.queued +=
                        usize::from(data.as_ref().is_ok_and(|data| {
                            client.try_enqueue_packet_data_unobserved(data.clone())
                        }));
                }
                _ => {}
            }
        }

        java.reconcile(&self.java_pose_needs_sync, || {
            self.update_regional_java_baseline(entity, pos);
        });
        bedrock.reconcile(&self.bedrock_pose_needs_sync, || {
            self.bedrock_pos.store(bedrock_pos);
            self.bedrock_rot.store(bedrock_rot);
        });
    }

    fn update_regional_java_baseline(&self, entity: &Entity, pos: Vector3<f64>) {
        entity.last_sent_pos.store(pos);
        entity
            .last_sent_yaw
            .store(pack_degrees(entity.yaw.load()), Relaxed);
        entity
            .last_sent_pitch
            .store(pack_degrees(entity.pitch.load()), Relaxed);
        self.was_on_ground
            .store(entity.on_ground.load(Relaxed), Relaxed);
        self.was_riding.store(false, Relaxed);
        self.teleport_delay.store(0, Relaxed);
    }

    fn try_publish_drop_removal(
        &self,
        world: &World,
        java_recipients: &mut FxHashMap<u64, Arc<ClientPlatform>>,
    ) {
        let Ok(mut viewers) = self.seen_by.try_write() else {
            return;
        };
        let mut java = None;
        let mut bedrock = None;
        let ids = [self.entity_id.into()];
        let mut sent = 0;
        // Successful recipients leave this set. The world drains remaining
        // viewers through the usual translated/observed broadcast.
        viewers.players.edit().retain(|_, player| {
            if !player.can_simulate_in(world) {
                return true;
            }
            let queued = match player.client.as_ref() {
                ClientPlatform::Java(client) if client.version.load().uses_26_4_layout() => {
                    let data = java.get_or_insert_with(|| {
                        JavaClient::serialize_packet_for_version(
                            &CRemoveEntities::new(&ids),
                            CURRENT_MC_VERSION,
                        )
                    });
                    let queued = data
                        .as_ref()
                        .is_ok_and(|data| client.try_enqueue_packet_data_unobserved(data.clone()));
                    if queued {
                        java_recipients
                            .entry(client.id)
                            .or_insert_with(|| player.client.clone());
                    }
                    queued
                }
                ClientPlatform::Bedrock(client) if client.is_current_protocol() => {
                    client.retire_camera_attachment(Some(self.entity_id));
                    let data = bedrock.get_or_insert_with(|| {
                        client.serialize_packet(&CRemoveActor::new(VarLong(i64::from(
                            self.entity_id,
                        ))))
                    });
                    let queued = data
                        .as_ref()
                        .is_ok_and(|data| client.try_enqueue_packet_data_unobserved(data.clone()));
                    if queued {
                        self.bedrock_watchers.fetch_sub(1, Relaxed);
                    }
                    queued
                }
                _ => false,
            };
            sent += usize::from(queued);
            !queued
        });
        if sent != 0 {
            viewers.invalidate_snapshots();
            tracing::trace!(
                entity = self.entity_id,
                actor_type = self.entity.get_entity().entity_type.resource_name,
                sent,
                "Published regional drop removal"
            );
        }
    }

    /// Vanilla `TrackedEntity.removePlayer`: despawn on the client, only if it was paired.
    pub fn remove_player(&self, player: &Player) {
        if self.remove_viewer(player) {
            self.remove_pairing(player);
        }
    }

    /// Forgets the player as a viewer without a removal packet; the client already dropped it.
    pub fn forget_player(&self, player: &Player) {
        self.remove_viewer(player);
    }

    fn remove_viewer(&self, player: &Player) -> bool {
        if !self
            .seen_by
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .players
            .contains_key(&player.gameprofile.id)
        {
            return false;
        }
        let mut viewers = self
            .seen_by
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(removed) = viewers.remove(&player.gameprofile.id) else {
            return false;
        };
        if matches!(removed.client.as_ref(), ClientPlatform::Bedrock(_)) {
            self.bedrock_watchers.fetch_sub(1, Relaxed);
        }
        true
    }

    pub(crate) fn viewers(&self) -> Arc<[Arc<Player>]> {
        self.seen_by
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .snapshot()
    }

    fn has_java_viewers(&self, viewers: &RwLockReadGuard<'_, Viewers>) -> bool {
        viewers.players.len() != self.bedrock_watchers.load(Relaxed) as usize
    }

    fn send_pending_bedrock_mob_particles(&self, world: &World) {
        let Some(living) = self.entity.get_living_entity() else {
            return;
        };
        living.publish_dirty_bedrock_effect_particles(|packed| {
            if self.has_bedrock_watchers() {
                let packet = BedrockEffectParticles::packet(self.entity_id, packed);
                let viewers = self.viewers();
                World::broadcast_bedrock_grouped(
                    &packet,
                    viewers
                        .iter()
                        .filter(|viewer| viewer.can_simulate_in(world))
                        .filter_map(|viewer| viewer.client.bedrock())
                        .filter(|client| client.is_current_protocol()),
                );
            }
        });
    }

    pub fn send_to_tracking_players<P: ClientPacket + Sync>(&self, packet: &P, world: &World) {
        let viewers = self
            .seen_by
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !self.has_java_viewers(&viewers) {
            return;
        }
        let java = viewers.java_clients();
        drop(viewers);
        World::broadcast_java_clients_with_server(
            packet,
            java.iter().filter_map(|client| client.java()),
            Some(&world.server),
        );
    }

    /// Build at most one equipment view per protocol, outside the viewer lock.
    pub(crate) fn send_bedrock_by_layout<P: BClientPacket>(
        &self,
        world: &World,
        make_packet: impl Fn(bool) -> P,
    ) {
        if !self.has_bedrock_watchers() {
            return;
        }
        let clients = self
            .seen_by
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .bedrock_clients();
        for legacy in [false, true] {
            let mut group = clients
                .iter()
                .filter(|client| client.uses_26_70_layout() != legacy)
                .peekable();
            if group.peek().is_some() {
                World::broadcast_bedrock_grouped_with_server(
                    &make_packet(legacy),
                    group,
                    Some(&world.server),
                );
            }
        }
    }

    pub fn send_to_tracking_players_bedrock<P: BClientPacket + Sync>(
        &self,
        packet: &P,
        world: &World,
    ) {
        if !self.has_bedrock_watchers() {
            return;
        }
        let viewers = self
            .seen_by
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let bedrock = viewers.bedrock_clients();
        drop(viewers);
        World::broadcast_bedrock_grouped_with_server(packet, bedrock.iter(), Some(&world.server));
    }

    pub fn send_to_tracking_players_editioned<J: ClientPacket + Sync, B: BClientPacket + Sync>(
        &self,
        je_packet: &J,
        be_packet: &B,
        world: &World,
    ) {
        let viewers = self
            .seen_by
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if viewers.players.is_empty() {
            return;
        }
        let java = self
            .has_java_viewers(&viewers)
            .then(|| viewers.java_clients());
        let bedrock = self
            .has_bedrock_watchers()
            .then(|| viewers.bedrock_clients());
        drop(viewers);
        if let Some(java) = java {
            World::broadcast_java_clients_with_server(
                je_packet,
                java.iter().filter_map(|client| client.java()),
                Some(&world.server),
            );
        }
        if let Some(bedrock) = bedrock {
            World::broadcast_bedrock_grouped_with_server(
                be_packet,
                bedrock.iter(),
                Some(&world.server),
            );
        }
    }

    pub(crate) fn send_to_tracking_players_editioned_with_java_followup<
        J1: ClientPacket + Sync,
        J2: ClientPacket + Sync,
        B: BClientPacket + Sync,
    >(
        &self,
        je_primary: &J1,
        je_followup: &J2,
        be_packet: &B,
        world: &World,
    ) {
        let viewers = self
            .seen_by
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if viewers.players.is_empty() {
            return;
        }
        let java = self
            .has_java_viewers(&viewers)
            .then(|| viewers.java_clients());
        let bedrock = self
            .has_bedrock_watchers()
            .then(|| viewers.bedrock_clients());
        drop(viewers);
        if let Some(java) = java {
            World::broadcast_java_clients_pair_with_server(
                je_primary,
                je_followup,
                java.iter().filter_map(|client| client.java()),
                Some(&world.server),
            );
        }
        if let Some(bedrock) = bedrock {
            World::broadcast_bedrock_grouped_with_server(
                be_packet,
                bedrock.iter(),
                Some(&world.server),
            );
        }
    }

    pub fn send_to_tracking_players_and_self<P: ClientPacket + Sync>(
        &self,
        packet: &P,
        world: &World,
    ) {
        self.send_to_tracking_players(packet, world);
        if let Some(player) = self.entity.get_player() {
            player.try_send_client_packet(packet);
        }
    }

    pub fn send_to_tracking_players_and_self_editioned<
        J: ClientPacket + Sync,
        B: BClientPacket + Sync,
    >(
        &self,
        je_packet: &J,
        be_packet: &B,
        world: &World,
    ) {
        self.send_to_tracking_players_editioned(je_packet, be_packet, world);
        if let Some(player) = self.entity.get_player() {
            player.try_enqueue_packet_editioned(je_packet, be_packet);
        }
    }

    pub fn send_to_tracking_players_filtered<P: ClientPacket + Sync, F: Fn(&Player) -> bool>(
        &self,
        packet: &P,
        world: &World,
        filter: F,
    ) {
        let viewers = self
            .seen_by
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !self.has_java_viewers(&viewers) {
            return;
        }
        let seen_by = viewers.snapshot();
        drop(viewers);
        World::broadcast_java_players_with_server(
            packet,
            seen_by.iter().filter(|p| filter(p)),
            Some(&world.server),
        );
    }

    pub fn send_to_tracking_players_filtered_editioned<
        J: ClientPacket + Sync,
        B: BClientPacket + Sync,
        F: Fn(&Player) -> bool,
    >(
        &self,
        je_packet: &J,
        be_packet: &B,
        world: &World,
        filter: F,
    ) {
        let viewers = self
            .seen_by
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if viewers.players.is_empty() {
            return;
        }
        let send_java = self.has_java_viewers(&viewers);
        let send_bedrock = self.has_bedrock_watchers();
        let seen_by = viewers.snapshot();
        drop(viewers);
        if !send_bedrock {
            if send_java {
                World::broadcast_java_players_with_server(
                    je_packet,
                    seen_by.iter().filter(|p| filter(p)),
                    Some(&world.server),
                );
            }
            return;
        }
        let mut java_recipients = Vec::new();
        let mut bedrock_recipients = Vec::new();
        for p in seen_by.iter().filter(|p| filter(p)) {
            match p.client.as_ref() {
                ClientPlatform::Java(java_client) if send_java => {
                    java_recipients.push(java_client);
                }
                ClientPlatform::Java(_) => {}
                ClientPlatform::Bedrock(be_client) => bedrock_recipients.push(be_client),
            }
        }
        if !java_recipients.is_empty() {
            World::broadcast_java_clients_with_server(
                je_packet,
                java_recipients.into_iter(),
                Some(&world.server),
            );
        }
        if !bedrock_recipients.is_empty() {
            World::broadcast_bedrock_grouped_with_server(
                be_packet,
                bedrock_recipients.into_iter(),
                Some(&world.server),
            );
        }
    }

    pub(crate) fn send_to_tracking_players_filtered_editioned_with_java_followup<
        J1: ClientPacket + Sync,
        J2: ClientPacket + Sync,
        B: BClientPacket + Sync,
        F: Fn(&Player) -> bool,
    >(
        &self,
        je_primary: &J1,
        je_followup: &J2,
        be_packet: &B,
        world: &World,
        filter: F,
    ) {
        let viewers = self
            .seen_by
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if viewers.players.is_empty() {
            return;
        }
        let send_java = self.has_java_viewers(&viewers);
        let send_bedrock = self.has_bedrock_watchers();
        let seen_by = viewers.snapshot();
        drop(viewers);
        if !send_bedrock {
            if send_java {
                World::broadcast_java_clients_pair_with_server(
                    je_primary,
                    je_followup,
                    seen_by
                        .iter()
                        .filter(|p| filter(p))
                        .filter_map(|p| p.client.java()),
                    Some(&world.server),
                );
            }
            return;
        }
        let mut java_recipients = Vec::new();
        let mut bedrock_recipients = Vec::new();
        for p in seen_by.iter().filter(|p| filter(p)) {
            match p.client.as_ref() {
                ClientPlatform::Java(java_client) if send_java => {
                    java_recipients.push(java_client);
                }
                ClientPlatform::Java(_) => {}
                ClientPlatform::Bedrock(be_client) => bedrock_recipients.push(be_client),
            }
        }
        if !java_recipients.is_empty() {
            World::broadcast_java_clients_pair_with_server(
                je_primary,
                je_followup,
                java_recipients.into_iter(),
                Some(&world.server),
            );
        }
        if !bedrock_recipients.is_empty() {
            World::broadcast_bedrock_grouped_with_server(
                be_packet,
                bedrock_recipients.into_iter(),
                Some(&world.server),
            );
        }
    }
}

struct ReadyView<'a> {
    viewer: i32,
    chunks: &'a [Vector2<i32>],
    indexed: Option<FxHashSet<Vector2<i32>>>,
}

impl<'a> ReadyView<'a> {
    fn new(viewer: i32, chunks: &'a [Vector2<i32>]) -> Self {
        Self {
            viewer,
            chunks,
            indexed: (chunks.len() > 4).then(|| chunks.iter().copied().collect()),
        }
    }

    fn contains(&self, chunk: Vector2<i32>) -> bool {
        self.indexed
            .as_ref()
            .map_or_else(|| self.chunks.contains(&chunk), |set| set.contains(&chunk))
    }

    fn can_skip(&self, entry: &TrackedEntity) -> bool {
        if entry.entity_id == self.viewer {
            return true;
        }
        let actor = entry.entity.as_ref() as &dyn std::any::Any;
        if let Some(player) = actor.downcast_ref::<Player>() {
            return !self.contains(player.living_entity.entity.chunk_pos.load());
        }
        actor
            .downcast_ref::<ArrowEntity>()
            .is_some_and(|arrow| !self.contains(arrow.entity.chunk_pos.load()))
    }
}

#[derive(Clone, Copy)]
enum Movement {
    Stationary,
    Entity,
    Player(i32),
}

pub struct EntityTracker {
    pub entity_map: ShardMap<i32, Arc<TrackedEntity>>,
}

impl Default for EntityTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl EntityTracker {
    #[must_use]
    pub fn new() -> Self {
        Self {
            entity_map: ShardMap::new(),
        }
    }

    #[must_use]
    pub fn get_tracked_entity(&self, entity_id: i32) -> Option<Arc<TrackedEntity>> {
        self.entity_map.get(&entity_id).map(|r| r.value().clone())
    }

    #[must_use]
    pub fn has_entity_with_id(&self, entity_id: i32) -> bool {
        self.entity_map.contains_key(&entity_id)
    }

    #[must_use]
    pub fn is_tracked_by_any_player(&self, entity_id: i32) -> bool {
        self.entity_map
            .get(&entity_id)
            .is_some_and(|t| t.has_viewers())
    }

    fn tracked_entities(&self) -> Vec<Arc<TrackedEntity>> {
        let mut tracked = Vec::new();
        self.collect_tracked_entities(&mut tracked, None);
        tracked
    }

    // Do not dispatch getters on plugin-defined entities while a map shard is locked.
    // The first possible pairing can move a later actor via a packet callback. From
    // that point on, capture the complete suffix and test positions as we deliver.
    fn collect_tracked_entities(
        &self,
        tracked: &mut Vec<Arc<TrackedEntity>>,
        mut ready: Option<&ReadyView<'_>>,
    ) -> usize {
        let mut scanned = 0;
        for shard in self.entity_map.shards() {
            scanned += shard.len();
            let mut values = shard.iter().map(|(_, entry)| entry);
            if let Some(view) = ready {
                let Some(first) = values.find(|entry| !view.can_skip(entry)) else {
                    continue;
                };
                tracked.push(first.clone());
                ready = None;
            }
            tracked.extend(values.cloned());
        }
        scanned
    }

    pub fn for_each_entity_tracked_by<F: FnMut(&Arc<dyn EntityBase>)>(
        &self,
        player: &Player,
        mut f: F,
    ) {
        for tracked in self.tracked_entities() {
            if !tracked.entity.get_entity().is_removed()
                && tracked.is_seen_by(&player.gameprofile.id)
            {
                f(&tracked.entity);
            }
        }
    }

    pub fn add_entity(&self, entity: &Arc<dyn EntityBase>, world: &World) {
        self.track_entity(entity, world, false);
    }

    pub(super) fn track_entity(
        &self,
        entity: &Arc<dyn EntityBase>,
        world: &World,
        unpublished: bool,
    ) {
        let base = entity.get_entity();
        if base.entity_type.client_tracking_range == 0 {
            return;
        }
        let (tracked, new_tracker) = self.register_tracker(entity, world);
        let players = world.players.load();
        if !unpublished
            || !new_tracker
            || players.len() < 2
            || !(entity.as_ref() as &dyn std::any::Any).is::<ArrowEntity>()
            || !std::ptr::eq(base.world.load().as_ref(), world)
        {
            tracked.update_players(players.as_ref(), world);
            return;
        }
        Self::track_unpublished_arrow(&tracked, entity, base, world, players.as_ref());
    }

    fn register_tracker(
        &self,
        entity: &Arc<dyn EntityBase>,
        world: &World,
    ) -> (Arc<TrackedEntity>, bool) {
        let base = entity.get_entity();
        let slot = self.entity_map.entry(base.entity_id);
        let new_tracker = matches!(slot, Entry::Vacant(_));
        let mut tracked = slot.or_insert_with(|| {
            world.entity_index.player_columns.tracking_changed();
            Self::new_tracked_entity(entity)
        });
        if !Arc::ptr_eq(&tracked.entity, entity) {
            *tracked = Self::new_tracked_entity(entity);
            world.entity_index.player_columns.tracking_changed();
        }
        (tracked.clone(), new_tracker)
    }

    fn track_unpublished_arrow(
        tracked: &TrackedEntity,
        entity: &Arc<dyn EntityBase>,
        base: &Entity,
        world: &World,
        players: &[Arc<Player>],
    ) {
        if players.len() > 4 {
            tracked
                .seen_by
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .players
                .edit()
                .reserve(players.len());
        }

        // New arrows are still outside the live entity list. Native code may
        // already hold an actor reference through the tracker, so only reuse
        // bytes while native code is absent and no pairing can mutate the actor.
        let server = world.server.upgrade();
        let server = server.as_deref();
        let remaining = server
            .filter(|_| players.len() >= MIN_INDEXED_PLAYER_VIEWS)
            .map_or(Cow::Borrowed(players), |server| {
                tracked.pair_stationary_arrow(world, server, players)
            });
        let players = remaining.as_ref();
        if players.is_empty() {
            return;
        }

        let mut share_spawn = true;
        let mut packets = ArrowSpawnPackets::default();
        let bedrock_conn_observed = server.is_some_and(|server| {
            server
                .plugin_manager
                .has_handlers::<BedrockConnectionPacketSentEvent>()
        });
        tracked.update_players_with_pairing(players, server, |player| {
            let restoring_vehicle = player.waiting_for_vehicle(base.entity_uuid);
            let shared = server
                .filter(|_| share_spawn && !restoring_vehicle)
                .and_then(|server| {
                    Self::enqueue_shared_arrow_spawn(
                        entity,
                        player,
                        server,
                        bedrock_conn_observed,
                        &mut packets,
                    )
                });
            if let Some(pairing) = shared {
                share_spawn = !player.try_restore_vehicle(&tracked.entity);
                if share_spawn && pairing == ArrowPairing::Complete {
                    return;
                }
                // Keep this separate from the spawn frames: velocity and ride restoration
                // can change the metadata or call a newly registered packet observer.
                let metadata = server
                    .filter(|_| share_spawn)
                    .map(|server| (server, &mut packets.java_metadata));
                tracked.finish_pairing(player, metadata);
            } else {
                packets = ArrowSpawnPackets::default();
                tracked.add_pairing(player);
                share_spawn &= !restoring_vehicle;
            }
        });
    }

    fn enqueue_shared_arrow_spawn(
        entity: &Arc<dyn EntityBase>,
        player: &Player,
        server: &Server,
        bedrock_conn_observed: bool,
        cached: &mut ArrowSpawnPackets,
    ) -> Option<ArrowPairing> {
        let native_free = server.plugin_manager.try_without_native_code()?;
        let base = entity.get_entity();
        match player.client.as_ref() {
            ClientPlatform::Bedrock(client)
                if client.is_current_protocol()
                    && !client.observes_play_packets_with_server(Some(server))
                    && (cached.bedrock.get().is_some() || Self::has_no_actor_links(base)) =>
            {
                let packet = cached.bedrock.get_or_init(|| {
                    client
                        .serialize_packet(&bedrock_actor_spawn_packet(entity.as_ref(), true))
                        .ok()
                });
                let packet = packet.as_ref()?;
                if !bedrock_conn_observed && client.belongs_to_server(server) {
                    // AddActor already includes metadata. Unmounted, stationary
                    // arrows have no motion, equipment or links to send afterwards.
                    let stationary = base.velocity.load().length_squared() <= 1e-4;
                    drop(native_free);
                    client.try_enqueue_play_packet_unobserved(packet.clone());
                    if stationary {
                        return Some(ArrowPairing::Complete);
                    }
                } else {
                    drop(native_free);
                    client.try_enqueue_packet_data_unobserved(packet.clone());
                }
                Some(ArrowPairing::SpawnOnly)
            }
            ClientPlatform::Java(client)
                if client.version.load().is_native()
                    && !server.plugin_manager.has_handlers::<PacketSentEvent>() =>
            {
                let version = client.version.load();
                let frames = cached.java.get_mut(version);
                if frames.initial.is_none()
                    && frames.stationary.get().is_none()
                    && !Self::has_no_actor_links(base)
                {
                    return None;
                }
                if base.velocity.load().length_squared() <= 1e-4
                    && TrackedEntity::attached_java_viewer(player, client, server)
                {
                    // Reserve the complete sequence once per viewer, preserving
                    // spawn, projectile metadata and non-default entity data order.
                    let packets = frames
                        .stationary
                        .get_or_init(|| {
                            TrackedEntity::encode_restored_java_actor(
                                entity.as_ref(),
                                None,
                                version,
                            )
                        })
                        .as_ref()?;
                    drop(native_free);
                    client.try_enqueue_shared_packets(packets);
                    return Some(ArrowPairing::Complete);
                }
                let packets = frames.initial.get_or_insert_with(|| {
                    base.java_initial_spawn_packets(entity.java_spawn_metadata(version), version)
                });
                drop(native_free);
                match packets {
                    [Some(spawn), Some(metadata)] => {
                        client.try_enqueue_current_packet_batch(&[spawn.clone(), metadata.clone()]);
                    }
                    [Some(single), None] | [None, Some(single)] => {
                        client.try_enqueue_current_packet_batch(std::slice::from_ref(single));
                    }
                    [None, None] => {}
                }
                Some(ArrowPairing::SpawnOnly)
            }
            _ => None,
        }
    }

    fn has_no_actor_links(base: &Entity) -> bool {
        base.passengers
            .try_lock()
            .is_ok_and(|links| links.is_empty())
            && base.vehicle.try_lock().is_ok_and(|link| link.is_none())
            && base.leashed_to.try_lock().is_ok_and(|link| link.is_none())
    }

    fn new_tracked_entity(entity: &Arc<dyn EntityBase>) -> Arc<TrackedEntity> {
        let kind = entity.get_entity().entity_type;
        Arc::new(TrackedEntity::new(
            entity.clone(),
            kind.client_tracking_range,
            kind.update_interval,
            kind.track_deltas,
        ))
    }

    pub(super) fn try_publish_restored_drop(
        &self,
        world: &World,
        entity: &Arc<dyn EntityBase>,
        chunk: Vector2<i32>,
        java_recipients: &mut FxHashMap<u64, Arc<ClientPlatform>>,
    ) {
        let base = entity.get_entity();
        base.try_with_unmounted_actor(|| {
            if !base.is_leashed() && base.velocity.load().length_squared() <= 1e-4 {
                self.try_track_regional_actor(world, entity, chunk, None, java_recipients);
            }
        });
    }

    pub(super) fn try_publish_new_drop(
        &self,
        world: &World,
        entity: &Arc<dyn EntityBase>,
        chunk: Vector2<i32>,
        java_recipients: &mut FxHashMap<u64, Arc<ClientPlatform>>,
    ) {
        let base = entity.get_entity();
        base.try_with_unmounted_actor(|| {
            if !base.is_leashed() && base.first_tick.load(Relaxed) {
                self.try_track_regional_actor(world, entity, chunk, None, java_recipients);
            }
        });
    }

    pub(super) fn try_publish_restored_mob(
        &self,
        world: &World,
        entity: &Arc<dyn EntityBase>,
        chunk: Vector2<i32>,
        spawn: &RestoredMobSpawn,
        java_recipients: &mut FxHashMap<u64, Arc<ClientPlatform>>,
    ) {
        let base = entity.get_entity();
        let Some(living) = entity.get_living_entity() else {
            return;
        };
        let (Ok(vehicle), Ok(passengers), Ok(leash)) = (
            base.vehicle.try_lock(),
            base.passengers.try_lock(),
            base.leashed_to.try_lock(),
        ) else {
            return;
        };
        let (Ok(equipment), Ok(effects)) = (
            living.entity_equipment.try_lock(),
            living.active_effects.try_lock(),
        ) else {
            return;
        };
        if vehicle.is_some()
            || !passengers.is_empty()
            || leash.is_some()
            || !effects.is_empty()
            || equipment.equipment.values().any(|stack| !stack.is_empty())
            || base.velocity.load().length_squared() > 1e-4
            || !spawn.is_fresh(base, living.health.load())
        {
            return;
        }
        self.try_track_regional_actor(world, entity, chunk, Some(spawn), java_recipients);
    }

    fn try_track_regional_actor(
        &self,
        world: &World,
        entity: &Arc<dyn EntityBase>,
        chunk: Vector2<i32>,
        mob: Option<&RestoredMobSpawn>,
        java_recipients: &mut FxHashMap<u64, Arc<ClientPlatform>>,
    ) {
        let base = entity.get_entity();
        if base.is_removed()
            || base.chunk_pos.load() != chunk
            || !std::ptr::eq(base.world.load().as_ref(), world)
        {
            return;
        }
        let Some(Entry::Vacant(slot)) = self.entity_map.try_entry(base.entity_id) else {
            return;
        };
        let tracked = mob.map_or_else(
            || Self::new_tracked_entity(entity),
            |spawn| spawn.tracked.clone(),
        );
        world.entity_index.player_columns.tracking_changed();
        slot.insert(tracked.clone());
        tracked.try_pair_restored_actor(world, chunk, mob, java_recipients);
    }

    /// Must only be called after the player's own `CLogin` packet has been sent.
    pub fn pair_new_player_with_tracked_entities(&self, player_arc: &Arc<Player>, world: &World) {
        let entity_id = player_arc.get_entity().entity_id;
        for tracked in self.tracked_entities() {
            if tracked.entity_id != entity_id {
                tracked.update_player(player_arc, world);
            }
        }
    }

    /// Vanilla `PlayerList.respawn` -> viewers drop the dead entity, then spawn it fresh.
    pub fn respawn_entity(&self, entity: &Arc<dyn EntityBase>, world: &World) {
        if let Some((_, tracked)) = self.entity_map.remove(&entity.get_entity().entity_id) {
            world.entity_index.player_columns.tracking_changed();
            tracked.broadcast_removed(world);
        }
        self.add_entity(entity, world);
    }

    /// Vanilla `PlayerList.respawn` recreates the player -> forget and re-pair it as a viewer.
    pub fn repair_respawned_player(&self, player: &Arc<Player>, world: &World) {
        let entity_id = player.get_entity().entity_id;
        for tracked in self.tracked_entities() {
            if tracked.entity_id != entity_id {
                tracked.forget_player(player);
                tracked.update_player(player, world);
            }
        }
    }

    /// Pairs entities in chunks whose packet was just queued for `player`.
    pub fn update_player_chunks(
        &self,
        player: &Arc<Player>,
        world: &World,
        chunks: &[Vector2<i32>],
    ) {
        if chunks.is_empty() {
            return;
        }
        let timing = tick_phases::sample_ready()
            .map(|profile| (profile, world.command_block_tick(), Instant::now()));
        let view = ReadyView::new(player.entity_id(), chunks);
        let snapshot_start = timing.map(|_| Instant::now());
        let mut scanned = READY_SNAPSHOT.try_with(Cell::take).unwrap_or_default();
        let scanned_count = if std::ptr::eq(self, std::ptr::from_ref(&world.entity_tracker))
            && world.entity_index.player_columns.known_empty(world, chunks)
        {
            0
        } else {
            self.collect_tracked_entities(&mut scanned, Some(&view))
        };
        let snapshot = snapshot_start.map(|start| start.elapsed());
        let mut matched = 0;
        // Drop each entry before advancing and leave the thread-local slot free for reentry.
        #[allow(
            clippy::iter_with_drain,
            reason = "The drained vector returns its allocation to the thread-local cache."
        )]
        for tracked in scanned.drain(..) {
            if tracked.entity_id != view.viewer
                && view.contains(tracked.entity.get_entity().chunk_pos.load())
            {
                if timing.is_some() {
                    matched += 1;
                }
                tracked.update_player(player, world);
            }
        }
        if scanned.capacity() <= MAX_READY_SNAPSHOT_CAPACITY {
            let _ = READY_SNAPSHOT.try_with(|scratch| scratch.set(scanned));
        } else {
            drop(scanned);
        }
        if let (Some((profile, tick, start)), Some(snapshot)) = (timing, snapshot) {
            profile.record_ready(ReadyChunks {
                world: world.uuid,
                tick,
                start,
                end: Instant::now(),
                snapshot,
                chunks: chunks.len(),
                scanned: scanned_count,
                matched,
            });
        }
    }

    pub fn remove_entity(&self, entity: &dyn EntityBase, world: &World) {
        self.remove_and_notify(entity, world, |tracked| tracked.broadcast_removed(world));
    }

    pub(super) fn remove_and_notify(
        &self,
        entity: &dyn EntityBase,
        world: &World,
        notify: impl FnOnce(&TrackedEntity),
    ) {
        let entity_id = entity.get_entity().entity_id;
        if let Some(player) = entity.get_player() {
            for tracked in self.tracked_entities() {
                tracked.remove_player(player);
            }
        }

        if let Some((_, tracked)) = self.entity_map.remove(&entity_id) {
            world.entity_index.player_columns.tracking_changed();
            notify(&tracked);
        }
    }

    pub(super) fn try_publish_regional_drop_removals(
        &self,
        world: &World,
        server: &Server,
        ids: FxHashSet<i32>,
    ) {
        if server.plugin_manager.has_handlers::<PacketSentEvent>() {
            return;
        }
        let mut java_recipients = FxHashMap::default();
        for id in ids {
            let TryResult::Present(entry) = self.entity_map.try_get(&id) else {
                continue;
            };
            let tracked = entry.value().clone();
            drop(entry);
            tracked.try_publish_drop_removal(world, &mut java_recipients);
        }
        Self::flush_regional_java_packets(java_recipients);
    }

    pub(super) fn try_publish_regional_item_pickup(
        &self,
        world: &World,
        item: &ItemEntity,
        collector: &Player,
        (taken, remainder): (u8, Option<ItemStack>),
        java_recipients: &mut FxHashMap<u64, Arc<ClientPlatform>>,
        commit: impl FnOnce() -> Option<()>,
    ) -> Option<RegionalActorDelivery> {
        let publish = |pickup| {
            self.try_publish_regional_pickup(
                world,
                item.get_entity(),
                collector,
                pickup,
                java_recipients,
                commit,
            )
        };
        let Some(remainder) = remainder else {
            return publish(RegionalPickup::Full(taken));
        };
        let remaining = remainder.item_count;
        item.try_publish_pickup_remainder(remainder, |java_metadata| {
            publish(RegionalPickup::Partial {
                taken,
                remaining,
                java_metadata,
            })
        })
    }

    pub(super) fn try_publish_regional_pickup(
        &self,
        world: &World,
        item: &Entity,
        collector: &Player,
        pickup: RegionalPickup,
        java_recipients: &mut FxHashMap<u64, Arc<ClientPlatform>>,
        commit: impl FnOnce() -> Option<()>,
    ) -> Option<RegionalActorDelivery> {
        let tracking = |entity: &Entity| match self.entity_map.try_get(&entity.entity_id) {
            TryResult::Present(entry)
                if std::ptr::eq(entry.value().entity.get_entity(), entity) =>
            {
                Some(entry.value().clone())
            }
            _ => None,
        };
        let chunk = item.chunk_pos.load();
        let item_tracking = tracking(item)?;
        let viewers = item_tracking.try_regional_move_viewers(chunk)?;
        let paired_collector = viewers.players.get(&collector.gameprofile.id)?;
        if !std::ptr::eq(paired_collector.as_ref(), collector) {
            return None;
        }
        let _ready = try_ready_regional_viewer(collector, world, chunk)?;
        let collector_tracking = tracking(collector.get_entity())?;
        let collector_viewers = collector_tracking.try_regional_pairings()?;
        // A pickup refers to two runtime IDs. Both spawns must precede the animation.
        if viewers.players.values().any(|viewer| {
            viewer.can_simulate_in(world)
                && !std::ptr::eq(viewer.as_ref(), collector)
                && collector_viewers
                    .players
                    .get(&viewer.gameprofile.id)
                    .is_none_or(|paired| !Arc::ptr_eq(paired, viewer))
        }) {
            return None;
        }
        Self::send_regional_to_viewers(
            world,
            None,
            Some(&viewers),
            java_recipients,
            || {
                let (taken, remaining, metadata) = match pickup {
                    RegionalPickup::Full(count) => (count, None, None),
                    RegionalPickup::Partial {
                        taken,
                        remaining,
                        java_metadata,
                    } => (taken, Some(remaining), java_metadata),
                };
                let take = CTakeItemEntity::new(
                    item.entity_id.into(),
                    collector.entity_id().into(),
                    VarInt(i32::from(taken)),
                );
                let mut java = Vec::with_capacity(1 + usize::from(metadata.is_some()));
                java.push(
                    JavaClient::serialize_packet_for_version(&take, CURRENT_MC_VERSION).ok()?,
                );
                if let Some(metadata) = metadata {
                    let packet = CSetEntityMetadata::new(item.entity_id.into(), metadata);
                    java.push(
                        JavaClient::serialize_packet_for_version(&packet, CURRENT_MC_VERSION)
                            .ok()?,
                    );
                }
                let mut bedrock = Vec::new();
                if let Some(remaining) = remaining {
                    BedrockClient::write_raw_packet(
                        &ItemEntity::bedrock_stack_size_update(item.entity_id, remaining),
                        &mut bedrock,
                    )
                    .ok()?;
                } else {
                    BedrockClient::write_raw_packet(
                        &CTakeItemActor {
                            item_runtime_id: VarULong(item.entity_id as u64),
                            actor_runtime_id: VarULong(collector.entity_id() as u64),
                        },
                        &mut bedrock,
                    )
                    .ok()?;
                }
                Some(RegionalActorPackets {
                    java,
                    bedrock: vec![Bytes::from(bedrock)],
                    bedrock_viewer_equipment: None,
                })
            },
            commit,
        )
    }

    pub(super) fn try_publish_regional_effect_changes(
        &self,
        world: &World,
        server: &Server,
        subject: &dyn EntityBase,
        expired: &[&'static StatusEffect],
        data: RegionalEffectData,
        java_recipients: &mut FxHashMap<u64, Arc<ClientPlatform>>,
    ) -> Option<RegionalActorDelivery> {
        if server.plugin_manager.has_handlers::<PacketSentEvent>()
            || server
                .plugin_manager
                .has_handlers::<BedrockConnectionPacketSentEvent>()
            || (data.health.is_some()
                && server
                    .plugin_manager
                    .has_handlers::<EntityRegainHealthEvent>())
        {
            return None;
        }
        let entity = subject.get_entity();
        let owner = subject.get_player();
        let owner_health = match owner.zip(data.health) {
            Some((player, health)) => {
                let client = player.client.bedrock()?;
                let packet = if let Some((food, saturation)) = health.food {
                    player.bedrock_health_packet(health.health, food, saturation, health.max_health)
                } else {
                    bedrock_health_update(entity.entity_id, health.health, health.max_health)
                };
                let bytes = client.serialize_packet(&packet).ok()?;
                Some((player, client, bytes, health))
            }
            None => None,
        };
        let mut delivery = self.try_send_regional_actor_packets(
            world,
            subject,
            java_recipients,
            || Self::encode_regional_effect_changes(entity, expired, data),
            || Some(()),
        )?;
        if let Some((player, client, bytes, health)) = owner_health {
            let queued = client.try_enqueue_packet_data_unobserved(bytes);
            // A failed enqueue must be retried by the world HUD update, even if
            // the old and new health round to the same value.
            player
                .last_sent_health
                .store(if queued { health.health as i32 } else { -1 }, Relaxed);
            if let Some((food, saturation)) = health.food {
                if queued {
                    player.last_sent_food.store(food, Relaxed);
                    player
                        .last_food_saturation
                        .store(saturation == 0.0, Relaxed);
                } else {
                    client.mark_regional_food_dirty();
                }
            }
            delivery.bedrock_queued &= queued;
        }
        Some(delivery)
    }

    pub(crate) fn try_publish_regional_maturation(
        &self,
        world: &World,
        subject: &dyn EntityBase,
        metadata: SyncedActorDataList,
        java: Option<Box<[u8]>>,
        java_recipients: &mut FxHashMap<u64, Arc<ClientPlatform>>,
        apply: impl FnOnce() -> Option<()>,
    ) -> Option<RegionalActorDelivery> {
        let entity_id = subject.get_entity().entity_id;
        self.try_send_regional_actor_packets(
            world,
            subject,
            java_recipients,
            || {
                let java = java
                    .map(|bytes| {
                        JavaClient::serialize_packet_for_version(
                            &CSetEntityMetadata::new(entity_id.into(), bytes),
                            CURRENT_MC_VERSION,
                        )
                    })
                    .transpose()
                    .ok()?
                    .into_iter()
                    .collect();
                let packet = CSetActorData {
                    target_runtime_id: VarULong(entity_id as u64),
                    actor_data: metadata,
                    synced_properties: PropertySyncData::default(),
                    tick: VarULong(0),
                };
                let mut bedrock = Vec::new();
                BedrockClient::write_raw_packet(&packet, &mut bedrock).ok()?;
                Some(RegionalActorPackets {
                    java,
                    bedrock: vec![Bytes::from(bedrock)],
                    bedrock_viewer_equipment: None,
                })
            },
            apply,
        )
    }

    pub(super) fn try_publish_regional_player_metadata(
        &self,
        world: &World,
        player: &Player,
        metadata: SyncedActorDataList,
        java: Option<Box<[u8]>>,
        empty_main_hand: bool,
        java_recipients: &mut FxHashMap<u64, Arc<ClientPlatform>>,
    ) -> Option<RegionalActorDelivery> {
        self.try_send_regional_actor_packets(
            world,
            player,
            java_recipients,
            || {
                let entity_id = player.entity_id();
                let mut java_packets = match java {
                    Some(data) => {
                        let packet = CSetEntityMetadata::new(entity_id.into(), data);
                        vec![
                            JavaClient::serialize_packet_for_version(&packet, CURRENT_MC_VERSION)
                                .ok()?,
                        ]
                    }
                    None => Vec::new(),
                };
                let packet = CSetActorData {
                    target_runtime_id: VarULong(entity_id as u64),
                    actor_data: metadata,
                    synced_properties: PropertySyncData::default(),
                    tick: VarULong(0),
                };
                let mut bytes = Vec::new();
                BedrockClient::write_raw_packet(&packet, &mut bytes).ok()?;
                let bedrock_viewer_equipment = if empty_main_hand {
                    let (java, bedrock) =
                        Self::encode_regional_main_hand(player, ItemStack::EMPTY)?;
                    java_packets.push(java);
                    Some(bedrock)
                } else {
                    None
                };
                Some(RegionalActorPackets {
                    java: java_packets,
                    bedrock: vec![Bytes::from(bytes)],
                    bedrock_viewer_equipment,
                })
            },
            || Some(()),
        )
    }

    pub(crate) fn try_publish_regional_main_hand(
        &self,
        world: &World,
        player: &Player,
        stack: &ItemStack,
        apply: impl FnOnce() -> Option<()>,
    ) -> Option<()> {
        let mut java_recipients = FxHashMap::default();
        self.try_send_regional_actor_packets(
            world,
            player,
            &mut java_recipients,
            || {
                let (java, bedrock) = Self::encode_regional_main_hand(player, stack)?;
                Some(RegionalActorPackets {
                    java: vec![java],
                    bedrock: Vec::new(),
                    bedrock_viewer_equipment: Some(bedrock),
                })
            },
            apply,
        )?;
        Self::flush_regional_java_packets(java_recipients);
        Some(())
    }

    fn encode_regional_main_hand(
        player: &Player,
        stack: &ItemStack,
    ) -> Option<(Bytes, [Bytes; 2])> {
        let hand = vec![(
            EquipmentSlot::MAIN_HAND.discriminant(),
            ItemStackSerializer::from(stack.clone()),
        )];
        let packet = CSetEquipment::new(player.entity_id().into(), hand);
        let java = JavaClient::serialize_packet_for_version(&packet, CURRENT_MC_VERSION).ok()?;
        let encode = |legacy| {
            let packet = player
                .living_entity
                .bedrock_hand_equipment(stack, 0, legacy);
            let mut data = Vec::new();
            BedrockClient::write_raw_packet(&packet, &mut data).ok()?;
            Some(Bytes::from(data))
        };
        let current = encode(false)?;
        let legacy = if stack.is_empty() {
            current.clone()
        } else {
            encode(true)?
        };
        Some((java, [current, legacy]))
    }

    fn try_send_regional_actor_packets(
        &self,
        world: &World,
        subject: &dyn EntityBase,
        java_recipients: &mut FxHashMap<u64, Arc<ClientPlatform>>,
        prepare: impl FnOnce() -> Option<RegionalActorPackets>,
        apply: impl FnOnce() -> Option<()>,
    ) -> Option<RegionalActorDelivery> {
        let entity = subject.get_entity();
        let tracked = match self.entity_map.try_get(&entity.entity_id) {
            TryResult::Present(entry) => Some(entry.value().clone()),
            TryResult::Absent => None,
            TryResult::Locked => return None,
        };
        let viewers = match &tracked {
            Some(tracked) if std::ptr::eq(tracked.entity.get_entity(), entity) => {
                Some(tracked.try_regional_pairings()?)
            }
            Some(_) => return None,
            None => None,
        };
        Self::send_regional_to_viewers(
            world,
            subject.get_player(),
            viewers.as_deref(),
            java_recipients,
            prepare,
            apply,
        )
    }

    fn send_regional_to_viewers(
        world: &World,
        owner: Option<&Player>,
        viewers: Option<&Viewers>,
        java_recipients: &mut FxHashMap<u64, Arc<ClientPlatform>>,
        prepare: impl FnOnce() -> Option<RegionalActorPackets>,
        apply: impl FnOnce() -> Option<()>,
    ) -> Option<RegionalActorDelivery> {
        let recipients = viewers
            .iter()
            .flat_map(|viewers| viewers.players.values().map(Arc::as_ref))
            .chain(owner)
            .filter(|player| player.can_simulate_in(world));
        if recipients
            .clone()
            .any(|player| match player.client.as_ref() {
                ClientPlatform::Java(client) => !client.version.load().uses_26_4_layout(),
                ClientPlatform::Bedrock(client) => !client.is_current_protocol(),
            })
        {
            return None;
        }
        if recipients.clone().next().is_none() {
            apply()?;
            return Some(RegionalActorDelivery::DELIVERED);
        }

        let packets = prepare()?;
        apply()?;
        // Keep each pairing pinned through queuing so actor data cannot
        // overtake a new spawn or an existing despawn.
        let mut delivery = RegionalActorDelivery::DELIVERED;
        for player in recipients {
            match player.client.as_ref() {
                ClientPlatform::Java(client) => {
                    if client.try_enqueue_current_packet_batch(&packets.java) {
                        java_recipients.insert(client.id, player.client.clone());
                    } else {
                        delivery.java_queued = false;
                    }
                }
                ClientPlatform::Bedrock(client) => {
                    for packet in &packets.bedrock {
                        delivery.bedrock_queued &=
                            client.try_enqueue_packet_data_unobserved(packet.clone());
                    }
                    // The owner's hotbar is managed by its local UI and inventory packets.
                    if let Some(views) = &packets.bedrock_viewer_equipment
                        && owner.is_none_or(|owner| !std::ptr::eq(owner, player))
                    {
                        let packet = &views[usize::from(!client.uses_26_70_layout())];
                        delivery.bedrock_queued &=
                            client.try_enqueue_packet_data_unobserved(packet.clone());
                    }
                }
            }
        }
        Some(delivery)
    }

    fn encode_regional_effect_changes(
        entity: &Entity,
        expired: &[&'static StatusEffect],
        data: RegionalEffectData,
    ) -> Option<RegionalActorPackets> {
        let mut java_packets = Vec::with_capacity(expired.len() + usize::from(data.java.is_some()));
        let mut bedrock_packets = Vec::with_capacity(usize::from(data.bedrock_particles.is_some()));
        for effect in expired {
            let (java, bedrock) = World::mob_effect_removal_packets(entity.entity_id, effect, 0);
            let java = JavaClient::serialize_packet_for_version(&java, CURRENT_MC_VERSION).ok()?;
            java_packets.push(java);
            if let Some(mut bedrock) = bedrock
                && World::route_current_mob_effect(entity, effect, &mut bedrock)
            {
                let mut bytes = Vec::new();
                BedrockClient::write_raw_packet(&bedrock, &mut bytes).ok()?;
                bedrock_packets.push(Bytes::from(bytes));
            }
        }
        if let Some(metadata) = data.java {
            let packet = CSetEntityMetadata::new(entity.entity_id.into(), metadata);
            java_packets
                .push(JavaClient::serialize_packet_for_version(&packet, CURRENT_MC_VERSION).ok()?);
        }
        if let Some(packed) = data.bedrock_particles {
            let packet = BedrockEffectParticles::packet(entity.entity_id, packed);
            let mut bytes = Vec::new();
            BedrockClient::write_raw_packet(&packet, &mut bytes).ok()?;
            bedrock_packets.push(Bytes::from(bytes));
        }

        if entity.entity_type == &EntityType::HORSE
            && let Some(health) = data.health
        {
            let packet = bedrock_health_update(entity.entity_id, health.health, health.max_health);
            let mut bytes = Vec::new();
            BedrockClient::write_raw_packet(&packet, &mut bytes).ok()?;
            bedrock_packets.push(Bytes::from(bytes));
        }
        Some(RegionalActorPackets {
            java: java_packets,
            bedrock: bedrock_packets,
            bedrock_viewer_equipment: None,
        })
    }

    pub(super) fn try_publish_regional_actor_move(
        &self,
        world: &World,
        server: &Server,
        actor: &Arc<dyn EntityBase>,
        java_recipients: &mut FxHashMap<u64, Arc<ClientPlatform>>,
    ) {
        if server.plugin_manager.has_handlers::<PacketSentEvent>() {
            return;
        }
        let entity = actor.get_entity();
        let TryResult::Present(entry) = self.entity_map.try_get(&entity.entity_id) else {
            return;
        };
        let tracked = entry.value().clone();
        drop(entry);
        if Arc::ptr_eq(&tracked.entity, actor) {
            tracked.try_publish_actor_move(world, entity, java_recipients);
        }
    }

    /// Returns the recipients that already have the pose and whether every pairing was served.
    pub(crate) fn try_publish_regional_player_move<J: ClientPacket>(
        &self,
        world: &World,
        entity: &Entity,
        movement: &J,
        head: Option<&CHeadRot>,
        bedrock_move: &CMovePlayer,
        java_recipients: &mut FxHashMap<u64, Arc<ClientPlatform>>,
    ) -> (Option<Arc<FxHashSet<i32>>>, bool) {
        let TryResult::Present(entry) = self.entity_map.try_get(&entity.entity_id) else {
            return (None, false);
        };
        let tracked = entry.value().clone();
        drop(entry);
        if entity.is_removed() || !std::ptr::eq(tracked.entity.get_entity(), entity) {
            return (None, false);
        }
        let chunk = entity.chunk_pos.load();
        // Player steps use absolute positions. An existing pairing can receive
        // them before the world refreshes the tracked section, once terrain is ready.
        let Some(viewers) = tracked.try_regional_pairings() else {
            return (None, false);
        };

        let mut java_packet = None;
        let mut send_bedrock = BedrockClient::regional_player_move(bedrock_move);
        viewers.publish_movement(|viewer| {
            let Some(_chunk) = try_ready_regional_viewer(viewer, world, chunk) else {
                return false;
            };
            match viewer.client.as_ref() {
                ClientPlatform::Java(client) if client.version.load().uses_26_4_layout() => {
                    let Some(packets) = java_packet
                        .get_or_insert_with(|| {
                            let movement = JavaClient::serialize_packet_for_version(
                                movement,
                                CURRENT_MC_VERSION,
                            )
                            .ok()?;
                            Some(if let Some(head) = head {
                                let head = JavaClient::serialize_packet_for_version(
                                    head,
                                    CURRENT_MC_VERSION,
                                )
                                .ok()?;
                                SharedJavaPackets::from([movement, head])
                            } else {
                                SharedJavaPackets::from([movement])
                            })
                        })
                        .as_ref()
                    else {
                        return false;
                    };
                    let queued = client.try_enqueue_shared_packets(packets);
                    if queued {
                        java_recipients
                            .entry(client.id)
                            .or_insert_with(|| viewer.client.clone());
                    }
                    queued
                }
                ClientPlatform::Bedrock(client) => send_bedrock(client),
                ClientPlatform::Java(_) => false,
            }
        })
    }

    pub(crate) fn flush_regional_java_packets(
        java_recipients: FxHashMap<u64, Arc<ClientPlatform>>,
    ) {
        // The world may still have Java's ordinary tick flush suspended.
        // Release this batch once per connection.
        for recipient in java_recipients.into_values() {
            if let ClientPlatform::Java(client) = recipient.as_ref() {
                client.flush_channel();
            }
        }
    }

    pub fn update_player_position(&self, player: &Arc<Player>, _world: &World) {
        let player_id = player.get_entity().entity_id;
        if let Some(tracked) = self.entity_map.get(&player_id) {
            tracked.pos_dirty.store(true, Relaxed);
        }
    }

    pub(crate) fn try_mark_player_position(&self, player: &Player) -> Option<()> {
        let TryResult::Present(tracked) = self.entity_map.try_get(&player.entity_id()) else {
            return None;
        };
        if !std::ptr::eq(tracked.entity.get_entity(), player.get_entity()) {
            return None;
        }
        tracked.pos_dirty.store(true, Relaxed);
        Some(())
    }

    pub fn update_entity_position(&self, entity: &dyn EntityBase, world: &World) {
        if let Some(tracked) = self.get_tracked_entity(entity.get_entity().entity_id) {
            let new_pos = chunk_section_from_pos(&entity.get_entity().block_pos.load());
            tracked.last_section_pos.store(new_pos);
            let players = world.players.load();
            tracked.update_players(players.as_ref(), world);
        }
    }

    pub fn update_all(&self, world: &World) {
        let _ = self.update_all_profiled(world, None);
    }

    pub(super) fn update_all_profiled(
        &self,
        world: &World,
        profile: Option<&Profile>,
    ) -> Option<TrackerPhases> {
        let measure = profile.is_some();
        let start = measure.then(Instant::now);
        let players = world.players.load();
        let all_snapshots = PlayerViews::capture(&players);

        let mut tracked_entities = self.tracked_entities();
        let snapshots_done = measure.then(Instant::now);

        let mut movement = vec![Movement::Stationary; tracked_entities.len()];
        entity_passes::visit(&mut movement, |index, moved| {
            let tracked = &tracked_entities[index];
            let new_pos = chunk_section_from_pos(&tracked.entity.get_entity().block_pos.load());
            let old_pos = tracked.last_section_pos.load();
            let section_changed = old_pos != new_pos;
            let sub_section_moved = tracked.pos_dirty.swap(false, Relaxed);
            if !section_changed && !sub_section_moved {
                return;
            }
            let chunk_changed = old_pos.x != new_pos.x || old_pos.z != new_pos.z;
            tracked.update_players_from_snapshots(&all_snapshots, chunk_changed);
            if section_changed {
                tracked.last_section_pos.store(new_pos);
            }
            *moved = if tracked.entity.get_player().is_some() {
                Movement::Player(tracked.entity_id)
            } else {
                Movement::Entity
            };
        });
        // Finish every moving actor before narrowing the roster for stationary actors.
        let moved_player_ids: FxHashSet<i32> = movement
            .iter()
            .filter_map(|change| match change {
                Movement::Player(id) => Some(*id),
                Movement::Stationary | Movement::Entity => None,
            })
            .collect();
        let moved_entities_done = profile
            .is_some_and(Profile::records_tracker_phases)
            .then(Instant::now);

        let (moved_viewer_count, reused_views) = if moved_player_ids.is_empty() {
            (0, false)
        } else {
            let subset = all_snapshots.moved_subset(&moved_player_ids);
            let moved_snapshots = subset.as_ref().unwrap_or(&all_snapshots);
            entity_passes::visit(&mut tracked_entities, |index, tracked| {
                if matches!(movement[index], Movement::Stationary) {
                    tracked.update_players_from_snapshots(moved_snapshots, false);
                }
            });
            (moved_snapshots.players.len(), subset.is_none())
        };

        let visibility_done = measure.then(Instant::now);
        entity_passes::visit(&mut tracked_entities, |_, tracked| {
            if tracked.entity.get_player().is_none() {
                tracked.send_changes(world);
            } else {
                tracked.send_pending_bedrock_mob_particles(world);
                if tracked.entity.get_entity().synched_data.is_dirty() {
                    tracked.entity.get_entity().send_dirty_entity_data();
                }
            }
        });
        let snapshots_done = snapshots_done?;
        let visibility_done = visibility_done?;
        Some(TrackerPhases {
            snapshot: snapshots_done.duration_since(start?),
            visibility: visibility_done.duration_since(snapshots_done),
            packets: visibility_done.elapsed(),
            visibility_detail: moved_entities_done.map(|split| TrackerVisibilityPhases {
                moved_entities: split.duration_since(snapshots_done),
                moved_viewers: visibility_done.duration_since(split),
                viewers: all_snapshots.players.len(),
                moved_viewer_count,
                reused_views,
            }),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn absolute_pose_keeps_the_tracked_mobs_unchanged_head()
    -> Result<(), Box<dyn std::error::Error>> {
        use sculith_protocol::packet::MultiVersionJavaPacket;
        use sculith_protocol::ser::NetworkReadExt;

        let directory = tempfile::tempdir()?;
        let world = crate::entity::ai::test_support::world(&directory);
        let actor = crate::entity::r#type::from_type(
            &EntityType::COW,
            Vector3::new(2.0, 64.0, 1.0),
            &world,
            Uuid::new_v4(),
        );
        let entity = actor.get_entity();
        let tracked = EntityTracker::new_tracked_entity(&actor);
        entity.head_yaw.store(90.0);
        entity.last_sent_head_yaw.store(pack_degrees(90.0), Relaxed);
        entity.yaw.store(-30.0);
        let pose = tracked.absolute_move(entity);
        entity.head_yaw.store(0.0);
        for version in [JavaMinecraftVersion::V_26_4, JavaMinecraftVersion::V_26_4_1] {
            let wire = pose.serialize_packet(&version)?;
            let mut bytes = wire.as_ref();
            assert_eq!(bytes.get_var_int()?.0, CEntityPositionSync::to_id(version));
            assert_eq!(bytes.get_var_int()?.0, entity.entity_id);
            assert_eq!(bytes.len(), 1 + 24 + 12 + 1);
            assert_eq!(&bytes[33..37], &90.0f32.to_be_bytes());
        }
        world.level.shutdown().await;
        Ok(())
    }

    #[test]
    fn separated_views_keep_outgoing_viewers_in_roster_order() {
        let index = PlayerViewIndex::new((0..20).map(|offset| {
            (
                Uuid::from_u128(offset as u128 + 1),
                Vector3::new(16.0, 0.0, f64::from(offset - 8) * 128.0),
                8,
            )
        }))
        .unwrap();
        let nearby = index.nearby(Vector3::new(16.0, 64.0, 0.0), 16).unwrap();
        let paired = [Uuid::from_u128(20), Uuid::from_u128(9), Uuid::from_u128(1)];
        assert_eq!(
            index.ordered_candidates(nearby, paired.into_iter()),
            [0, 7, 8, 9, 19]
        );
    }

    #[test]
    fn dense_player_views_use_the_full_roster() {
        let index = PlayerViewIndex::new((0..20).map(|offset| {
            (
                Uuid::from_u128(offset as u128 + 1),
                Vector3::new(f64::from(offset), 0.0, 0.0),
                4,
            )
        }))
        .unwrap();
        assert!(index.nearby(Vector3::new(10.0, 64.0, 0.0), 8).is_none());
    }

    pub(super) fn mark_viewer_terrain_sent(player: &Player, chunk: Vector2<i32>) {
        player
            .chunk_sender
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .mark_sent_out_of_band(chunk);
    }

    #[tokio::test]
    async fn ready_views_skip_unrelated_players_without_hiding_arrivals()
    -> Result<(), Box<dyn std::error::Error>> {
        let folder = tempfile::tempdir()?;
        let (_server, world, [bedrock, java], _) =
            crate::net::bedrock::mixed_block_session(&folder).await;
        let tracker = EntityTracker::new();
        for player in [&bedrock, &java] {
            tracker.register_tracker(&(player.clone() as Arc<dyn EntityBase>), &world);
        }
        let arrow = crate::entity::r#type::from_type(
            &EntityType::ARROW,
            java.get_entity().pos.load(),
            &world,
            Uuid::new_v4(),
        );
        tracker.register_tracker(&arrow, &world);
        let pos = java.get_entity().chunk_pos.load();
        let next = Vector2::new(pos.x + 1, pos.y);
        let mut snapshot = Vec::new();
        for chunks in [vec![next], vec![next; 5]] {
            let view = ReadyView::new(bedrock.entity_id(), &chunks);
            assert_eq!(
                tracker.collect_tracked_entities(&mut snapshot, Some(&view)),
                3
            );
            assert!(snapshot.is_empty());
        }
        let before = java.get_entity().pos.load();
        java.get_entity()
            .set_pos(before + Vector3::new(16.0, 0.0, 0.0));
        let columns = [next];
        let view = ReadyView::new(bedrock.entity_id(), &columns);
        assert_eq!(
            tracker.collect_tracked_entities(&mut snapshot, Some(&view)),
            3
        );
        assert!(
            snapshot
                .first()
                .is_some_and(|entry| entry.entity_id == java.entity_id())
        );
        java.get_entity().set_pos(before);
        arrow
            .get_entity()
            .set_pos(before + Vector3::new(16.0, 0.0, 0.0));
        snapshot.clear();
        tracker.collect_tracked_entities(&mut snapshot, Some(&view));
        assert!(
            snapshot
                .first()
                .is_some_and(|entry| entry.entity_id == arrow.get_entity().entity_id)
        );
        assert_eq!(tracker.tracked_entities().len(), 3);
        world.level.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn ready_chunks_reuse_storage_and_pair_a_tracker_after_it_moves()
    -> Result<(), Box<dyn std::error::Error>> {
        let folder = tempfile::tempdir()?;
        let (_server, world, [bedrock, _java], _) =
            crate::net::bedrock::mixed_block_session(&folder).await;
        let tracker = &world.entity_tracker;
        let home = Vector2::new(0, 0);
        let next = Vector2::new(1, 0);
        let radius = std::num::NonZeroU8::new(4).ok_or("invalid view radius")?;
        bedrock
            .watched_section
            .store(Cylindrical::new(home, radius));
        mark_viewer_terrain_sent(&bedrock, next);

        let actor = crate::entity::r#type::from_type(
            &EntityType::PIG,
            Vector3::new(10.5, 100.0, 10.5),
            &world,
            Uuid::new_v4(),
        );
        tracker.add_entity(&actor, &world);
        let tracked = tracker
            .get_tracked_entity(actor.get_entity().entity_id)
            .ok_or("pig was not tracked")?;
        let references = Arc::strong_count(&tracked);

        tracker.update_player_chunks(&bedrock, &world, &[next]);
        assert!(!tracked.is_seen_by(&bedrock.gameprofile.id));
        let spare = READY_SNAPSHOT.with(Cell::take);
        assert!(spare.is_empty());
        assert!(spare.capacity() > 0);
        let allocation = spare.as_ptr();
        assert_eq!(Arc::strong_count(&tracked), references);
        READY_SNAPSHOT.with(|cache| cache.set(spare));

        actor.get_entity().set_pos(Vector3::new(17.5, 100.0, 10.5));
        tracker.update_player_chunks(&bedrock, &world, &[next]);
        assert!(tracked.is_seen_by(&bedrock.gameprofile.id));
        let spare = READY_SNAPSHOT.with(Cell::take);
        assert!(spare.is_empty());
        assert_eq!(spare.as_ptr(), allocation);
        assert_eq!(Arc::strong_count(&tracked), references);
        world.level.shutdown().await;
        Ok(())
    }

    fn add_dense_viewers(
        players: &mut Vec<Arc<Player>>,
        bedrock: &Player,
        world: &Arc<World>,
        position: Vector3<f64>,
    ) {
        for index in players.len()..=MIN_INDEXED_PLAYER_VIEWS {
            let mut profile = bedrock.gameprofile.clone();
            profile.id = Uuid::new_v4();
            profile.name = format!("DenseViewer{index}");
            let player = Arc::new(Player::new(
                bedrock.client.clone(),
                profile,
                crate::net::PlayerConfig::default(),
                world,
                GameMode::Survival,
            ));
            player.get_entity().set_pos(position);
            player.initial_spawn_complete.store(true, Relaxed);
            players.push(player);
        }
    }

    #[tokio::test]
    async fn dense_tracking_skips_the_index_and_waits_for_viewer_terrain()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::net::bedrock::mixed_block_session;
        use std::num::NonZeroU8;

        let folder = tempfile::tempdir()?;
        let (_server, world, [bedrock, java], client) = mixed_block_session(&folder).await;
        let chunk = Vector2::new(0, 0);
        let radius = NonZeroU8::new(4).ok_or("invalid fixture view radius")?;
        let position = Vector3::new(10.5, 100.0, 10.5);
        let mut players = vec![bedrock.clone(), java.clone()];
        add_dense_viewers(&mut players, &bedrock, &world, position);
        for viewer in &players {
            viewer
                .watched_section
                .store(Cylindrical::new(chunk, radius));
        }
        let players = Arc::new(players);
        mark_viewer_terrain_sent(&bedrock, chunk);
        let snapshots = PlayerViews::capture(&players);
        let actor =
            crate::entity::r#type::from_type(&EntityType::ARROW, position, &world, Uuid::new_v4());
        let tracked = EntityTracker::new_tracked_entity(&actor);

        tracked.update_players_from_snapshots(&snapshots, false);
        assert!(snapshots.index.get().is_none());
        assert_eq!(tracked.viewers().len(), 1);
        assert!(tracked.is_seen_by(&bedrock.gameprofile.id));
        assert!(!tracked.is_seen_by(&java.gameprofile.id));

        let java_client = java.client.java().ok_or("expected a Java viewer")?;
        let queued_bytes = java_client.pending_bytes.load(Relaxed);
        mark_viewer_terrain_sent(&java, chunk);
        tracked.update_players_from_snapshots(&snapshots, false);
        assert!(snapshots.index.get().is_none());
        assert_eq!(tracked.viewers().len(), 2);
        assert!(tracked.is_seen_by(&java.gameprofile.id));
        assert!(java_client.pending_bytes.load(Relaxed) > queued_bytes);

        let stationary = players.last().ok_or("missing stationary viewer")?;
        let moved = players[..MIN_INDEXED_PLAYER_VIEWS]
            .iter()
            .map(|viewer| viewer.entity_id())
            .collect();
        let moved_views = snapshots
            .moved_subset(&moved)
            .ok_or("missing moved subset")?;
        assert!(
            moved_views
                .roster
                .is_some_and(|roster| Arc::ptr_eq(roster, &players))
        );
        for view in &moved_views.players {
            mark_viewer_terrain_sent(view.player, chunk);
        }
        let roster_is_paired = |roster: &Arc<Vec<Arc<Player>>>| {
            tracked
                .seen_by
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_roster_paired(roster)
        };
        tracked.update_players_from_snapshots(&moved_views, false);
        tracked.update_players_from_snapshots(&moved_views, false);
        assert_eq!(tracked.viewers().len(), MIN_INDEXED_PLAYER_VIEWS);
        assert!(!roster_is_paired(&players));

        mark_viewer_terrain_sent(stationary, chunk);
        tracked.update_players_from_snapshots(&snapshots, false);
        tracked.update_players_from_snapshots(&snapshots, false);
        assert_eq!(tracked.viewers().len(), players.len());
        assert!(roster_is_paired(&players));
        let rebuilt_roster = Arc::new(players.as_ref().clone());
        assert!(!roster_is_paired(&rebuilt_roster));

        tracked.update_players_from_snapshots(&moved_views, false);
        assert!(moved_views.ready_at.get().is_some_and(Option::is_some));
        java.initial_spawn_complete.store(false, Ordering::Release);
        assert!(!moved_views.all_ready());
        tracked.update_players_from_snapshots(&moved_views, false);
        assert!(!tracked.is_seen_by(&java.gameprofile.id));
        assert!(tracked.is_seen_by(&stationary.gameprofile.id));
        assert!(!roster_is_paired(&players));

        java.initial_spawn_complete.store(true, Ordering::Release);
        tracked.update_players_from_snapshots(&moved_views, false);
        tracked.update_players_from_snapshots(&moved_views, false);
        assert!(tracked.is_seen_by(&java.gameprofile.id));
        assert!(!roster_is_paired(&players));
        tracked.update_players_from_snapshots(&snapshots, false);
        assert!(roster_is_paired(&players));

        let live = PlayerViews::capture(&players);
        tracked.update_players_from_snapshots(&live, false);
        assert!(live.ready_at.get().is_some_and(Option::is_some));
        java_client.close();
        tracked.update_players_from_snapshots(&live, false);
        assert!(!tracked.is_seen_by(&java.gameprofile.id));
        assert!(tracked.is_seen_by(&bedrock.gameprofile.id));

        world.players.store(Arc::default());
        client.close().await;
        world.level.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn dense_viewers_skip_passenger_reads_only_inside_the_base_range()
    -> Result<(), Box<dyn std::error::Error>> {
        struct Rider {
            entity: Entity,
            reads: AtomicU32,
        }

        impl EntityBase for Rider {
            fn get_entity(&self) -> &Entity {
                self.reads.fetch_add(1, Relaxed);
                &self.entity
            }

            fn get_living_entity(&self) -> Option<&LivingEntity> {
                None
            }

            fn cast_any(&self) -> &dyn std::any::Any {
                self
            }
        }

        let folder = tempfile::tempdir()?;
        let (_server, world, [bedrock, java], client) =
            crate::net::bedrock::mixed_block_session(&folder).await;
        let chunk = Vector2::new(0, 0);
        let position = Vector3::new(10.5, 100.0, 10.5);
        let mut players = vec![bedrock.clone(), java.clone()];
        add_dense_viewers(&mut players, &bedrock, &world, position);
        let radius = std::num::NonZeroU8::new(8).ok_or("invalid view distance")?;
        for player in &players {
            player
                .watched_section
                .store(Cylindrical::new(chunk, radius));
            mark_viewer_terrain_sent(player, chunk);
        }
        let players = Arc::new(players);
        let capture = |distance: f64, view_distance: i32| {
            java.get_entity()
                .set_pos(position + Vector3::new(distance, 0.0, 0.0));
            let mut snapshots = PlayerViews::capture(&players);
            for view in &mut snapshots.players {
                view.view_distance = view_distance;
            }
            snapshots
        };
        let actor =
            crate::entity::r#type::from_type(&EntityType::ARROW, position, &world, Uuid::new_v4());
        let tracked = EntityTracker::new_tracked_entity(&actor);
        let edge = f64::from(tracked.tracking_range) * 16.0;
        let boundary = capture(edge, 8);
        tracked.update_players_from_snapshots(&boundary, false);
        assert_eq!(tracked.viewers().len(), players.len());

        let rider = Arc::new(Rider {
            entity: Entity::new(world.clone(), position, &EntityType::COW),
            reads: AtomicU32::new(0),
        });
        actor
            .get_entity()
            .add_passenger_silently(actor.clone(), rider.clone());
        rider.reads.store(0, Relaxed);
        tracked.update_players_from_snapshots(&boundary, false);
        tracked.update_players_from_snapshots(&boundary, false);
        assert_eq!(rider.reads.load(Relaxed), 0);
        assert!(boundary.index.get().is_none());
        assert!(tracked.is_seen_by(&java.gameprofile.id));

        // A terrain transition still needs the live range even for a dense roster.
        tracked.update_players_from_snapshots(&boundary, true);
        assert!(rider.reads.swap(0, Relaxed) > 0);
        let beyond = capture(edge + 0.25, 8);
        tracked.update_players_from_snapshots(&beyond, false);
        assert!(rider.reads.load(Relaxed) > 0);
        assert!(beyond.index.get().is_none());
        assert!(tracked.is_seen_by(&java.gameprofile.id));

        let capped = capture(edge + 0.25, 4);
        tracked.update_players_from_snapshots(&capped, false);
        assert!(!tracked.is_seen_by(&java.gameprofile.id));
        tracked.update_players_from_snapshots(&beyond, false);
        assert!(tracked.is_seen_by(&java.gameprofile.id));
        actor
            .get_entity()
            .remove_passenger_on_disconnect(rider.entity.entity_id);
        tracked.update_players_from_snapshots(&beyond, false);
        assert!(!tracked.is_seen_by(&java.gameprofile.id));
        assert!(tracked.is_seen_by(&bedrock.gameprofile.id));

        world.players.store(Arc::default());
        client.close().await;
        world.level.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn moving_arrows_and_viewers_reconcile_before_each_packet_pass()
    -> Result<(), Box<dyn std::error::Error>> {
        let folder = tempfile::tempdir()?;
        let (_server, world, [bedrock, java], client) =
            crate::net::bedrock::mixed_block_session(&folder).await;
        let chunk = Vector2::new(0, 0);
        let radius = std::num::NonZeroU8::new(4).ok_or("invalid view radius")?;
        let tracker = EntityTracker::new();
        for player in [&bedrock, &java] {
            player
                .watched_section
                .store(Cylindrical::new(chunk, radius));
            mark_viewer_terrain_sent(player, chunk);
            let actor: Arc<dyn EntityBase> = player.clone();
            tracker.entity_map.insert(
                player.entity_id(),
                EntityTracker::new_tracked_entity(&actor),
            );
        }

        let arrows = fresh_arrow_group(&world, 97);
        for (index, arrow) in arrows.iter().enumerate() {
            arrow.pos_dirty.store(index % 2 == 0, Relaxed);
            tracker.entity_map.insert(arrow.entity_id, arrow.clone());
        }
        tracker.update_player_position(&bedrock, &world);
        tracker.update_all(&world);
        for (index, arrow) in arrows.iter().enumerate() {
            // Moving arrows reconcile everyone. Still arrows see just the moving player.
            assert!(arrow.is_seen_by(&bedrock.gameprofile.id));
            assert_eq!(arrow.is_seen_by(&java.gameprofile.id), index % 2 == 0);
            assert!(!arrow.pos_dirty.load(Relaxed));
            assert_eq!(arrow.tick_count.load(Relaxed), 1);
        }

        tracker.update_player_position(&java, &world);
        tracker.update_all(&world);
        for arrow in &arrows {
            assert!(arrow.is_seen_by(&bedrock.gameprofile.id));
            assert!(arrow.is_seen_by(&java.gameprofile.id));
            assert_eq!(arrow.tick_count.load(Relaxed), 2);
        }
        world.players.store(Arc::default());
        client.close().await;
        world.level.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn small_moved_subset_reuses_only_complete_roster_pairings()
    -> Result<(), Box<dyn std::error::Error>> {
        let folder = tempfile::tempdir()?;
        let (_server, world, [bedrock, java], client) =
            crate::net::bedrock::mixed_block_session(&folder).await;
        let chunk = Vector2::new(0, 0);
        let radius = std::num::NonZeroU8::new(4).ok_or("invalid view radius")?;
        let position = Vector3::new(10.5, 100.0, 10.5);
        let mut players = vec![bedrock.clone(), java.clone()];
        add_dense_viewers(&mut players, &bedrock, &world, position);
        for player in &players {
            player
                .watched_section
                .store(Cylindrical::new(chunk, radius));
            mark_viewer_terrain_sent(player, chunk);
        }
        let players = Arc::new(players);
        let snapshots = PlayerViews::capture(&players);
        let moved = FxHashSet::from_iter([bedrock.entity_id(), java.entity_id()]);
        let subset = snapshots.moved_subset(&moved).ok_or("missing subset")?;
        let actor =
            crate::entity::r#type::from_type(&EntityType::ARROW, position, &world, Uuid::new_v4());
        let tracked = EntityTracker::new_tracked_entity(&actor);
        let paired = || {
            tracked
                .seen_by
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_roster_paired(&players)
        };

        tracked.update_players_from_snapshots(&subset, false);
        tracked.update_players_from_snapshots(&subset, false);
        assert_eq!(tracked.viewers().len(), 2);
        assert!(!paired());
        assert!(subset.ready_at.get().is_none());

        tracked.update_players_from_snapshots(&snapshots, false);
        tracked.update_players_from_snapshots(&snapshots, false);
        assert!(paired());
        tracked.update_players_from_snapshots(&subset, false);
        assert!(subset.ready_at.get().is_some_and(Option::is_some));
        assert!(subset.index.get().is_none());
        java.initial_spawn_complete.store(false, Ordering::Release);
        assert!(!subset.all_ready());
        tracked.update_players_from_snapshots(&subset, false);
        assert!(!tracked.is_seen_by(&java.gameprofile.id));
        assert!(tracked.is_seen_by(&bedrock.gameprofile.id));
        assert_eq!(tracked.viewers().len(), players.len() - 1);
        assert!(!paired());

        java.initial_spawn_complete.store(true, Ordering::Release);
        bedrock
            .get_entity()
            .set_pos(Vector3::new(4096.0, 100.0, 10.5));
        let separated = PlayerViews::capture(&players)
            .moved_subset(&moved)
            .ok_or("missing separated subset")?;
        tracked.update_players_from_snapshots(&separated, false);
        assert!(separated.index.get().is_none());
        assert!(!tracked.is_seen_by(&bedrock.gameprofile.id));
        assert!(tracked.is_seen_by(&java.gameprofile.id));
        assert_eq!(tracked.viewers().len(), players.len() - 1);
        assert!(!paired());

        world.players.store(Arc::default());
        client.close().await;
        world.level.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn moved_viewers_reuse_the_complete_roster_and_keep_subset_order()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::net::{PlayerConfig, bedrock::play_input_session};
        use std::io::Error;

        let folder = tempfile::tempdir()?;
        let (_server, world, first, client) = play_input_session(&folder).await;
        let viewer = |name: &str| {
            let mut profile = first.gameprofile.clone();
            profile.id = Uuid::new_v4();
            profile.name = name.into();
            Arc::new(Player::new(
                first.client.clone(),
                profile,
                PlayerConfig::default(),
                &world,
                GameMode::Survival,
            ))
        };
        let roster = [viewer("ThirdViewer"), first.clone(), viewer("SecondViewer")];
        let [third_id, first_id, second_id] = roster.each_ref().map(|player| player.entity_id());
        let players = Arc::new(roster.into());
        let all = PlayerViews::capture(&players);
        let index = all
            .index()
            .ok_or_else(|| Error::other("invalid test roster"))?;
        let stale = i32::MIN;

        let moved = FxHashSet::from_iter([first_id, second_id, third_id, stale]);
        let subset = all.moved_subset(&moved);
        assert!(subset.is_none());
        let selected = subset.as_ref().unwrap_or(&all);
        assert!(
            selected
                .index()
                .is_some_and(|other| std::ptr::eq(index, other))
        );

        let moved = FxHashSet::from_iter([first_id, stale, third_id]);
        assert_eq!(moved.len(), players.len());
        let selected = all
            .moved_subset(&moved)
            .ok_or_else(|| Error::other("stale viewer must not replace a live one"))?;
        let recipients: Vec<_> = selected.players.iter().map(|view| view.entity_id).collect();
        assert_eq!(recipients, [third_id, first_id]);

        let moved = FxHashSet::from_iter([stale]);
        assert!(
            all.moved_subset(&moved)
                .is_some_and(|views| views.players.is_empty())
        );
        let empty_roster = Arc::default();
        let empty = PlayerViews::capture(&empty_roster);
        assert!(empty.moved_subset(&moved).is_some());

        world.players.store(Arc::default());
        client.close().await;
        world.level.shutdown().await;
        Ok(())
    }

    fn check_initial_arrow_delivery(
        world: &World,
        players: &[Arc<Player>],
        arrows: &[Arc<dyn EntityBase>],
    ) -> Result<usize, Box<dyn std::error::Error>> {
        let mut expected_bytes = 0;
        let mut identities = std::collections::HashSet::new();
        let mut stacks = std::collections::HashSet::new();
        let pos = Vector3::new(11.5, 100.0, 8.5);
        let biome = world
            .level
            .get_rough_biome(&sculith_util::math::position::BlockPos::floored_v(pos));
        for arrow in arrows {
            let base = arrow.get_entity();
            assert!(identities.insert(base.entity_uuid));
            assert_eq!(base.pos.load(), pos);
            assert_eq!(base.current_biome.load().id, biome.id);
            let projectile = (arrow.as_ref() as &dyn std::any::Any)
                .downcast_ref::<ArrowEntity>()
                .ok_or("expected an arrow")?;
            let stack = projectile
                .item_stack
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            assert!(stacks.insert(stack.uid));
            assert_eq!(stack.item_count, 1);
            drop(stack);
            assert!(base.has_scoreboard_tag("group"));
            assert!(!base.synched_data.is_dirty());
            assert!(TrackedEntity::non_default_java_metadata(base, CURRENT_MC_VERSION).is_some());
            let tracked = world
                .entity_tracker
                .get_tracked_entity(base.entity_id)
                .ok_or("missing arrow tracker")?;
            assert_eq!(tracked.viewers().len(), players.len());
            for player in players {
                assert!(tracked.is_seen_by(&player.gameprofile.id));
            }
            expected_bytes += TrackedEntity::encode_restored_bedrock_actor(arrow.as_ref(), None)
                .ok_or("missing Bedrock spawn")?
                .len();
            tracked.send_changes(world);
        }
        Ok(expected_bytes)
    }

    #[tokio::test]
    async fn grouped_summons_keep_distinct_actors_and_only_pair_ready_viewers()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::block::entities::command_block::CommandBlockEntity;
        use crate::command::{CommandSender, CommandSource};
        use crate::net::bedrock::mixed_block_session;
        use sculith_command::node::MAX_FORK_GROUP;
        use sculith_util::{
            math::position::BlockPos, permission::PermissionLvl, text::TextComponent,
        };
        use std::num::NonZeroU8;

        let folder = tempfile::tempdir()?;
        let (server, world, players, bedrock) = mixed_block_session(&folder).await;
        let [first, second] = &players;
        let java = second.client.java().ok_or("missing Java client")?;
        java.set_player(second.clone());
        java.version.store(CURRENT_MC_VERSION);
        let position = Vector3::new(10.5, 100.0, 10.5);
        let mut roster = players.to_vec();
        add_dense_viewers(&mut roster, first, &world, position);
        let chunk = Vector2::new(0, 0);
        let radius = NonZeroU8::new(4).ok_or("invalid radius")?;
        for player in &roster {
            player.permission_lvl.store(PermissionLvl::Zero);
            player
                .watched_section
                .store(Cylindrical::new(chunk, radius));
        }
        mark_viewer_terrain_sent(first, chunk);
        mark_viewer_terrain_sent(second, chunk);
        world.players.store(Arc::new(roster));

        let block = Arc::new(CommandBlockEntity::new(
            BlockPos::new(10, 100, 10),
            true,
            false,
        ));
        let source = Arc::new(CommandSource::new(
            CommandSender::CommandBlock(block.clone(), world.clone()),
            world.clone(),
            None,
            position,
            Vector2::new(0.0, 0.0),
            "@".into(),
            TextComponent::text("@"),
            server.clone(),
        ));
        let dispatcher = server.command_dispatcher.load();
        let sources = vec![source.clone(); MAX_FORK_GROUP];
        let grouped = |input: &str| -> Option<i32> {
            let parsed = dispatcher.parse_input(input, &source);
            let context = parsed.context.build(input);
            context
                .command
                .as_ref()?
                .try_execute_group(&context, &sources)
        };
        let input = r#"summon minecraft:arrow 11 100 8 {Tags:["group"],NoGravity:1b}"#;
        let before = world.entities.load().len();
        assert_eq!(grouped(input), None);
        block.set_track_output(false);
        assert_eq!(
            grouped("summon minecraft:arrow 11 100 8 {Motion:[1d,0d,0d]}"),
            None
        );
        assert_eq!(world.entities.load().len(), before);

        let be_bytes = bedrock.pending_bytes.load(Relaxed);
        let java_packets = java.queued_packets_for_test().ok_or("missing Java queue")?;
        assert_eq!(grouped(input), Some(1));
        let entities = world.entities.load_full();
        assert_eq!(entities.len(), before + MAX_FORK_GROUP);
        let expected_bytes = check_initial_arrow_delivery(&world, &players, &entities[before..])?;
        assert_eq!(
            bedrock.pending_bytes.load(Relaxed) - be_bytes,
            expected_bytes
        );
        assert_eq!(java.queued_packets_for_test(), Some(java_packets + 1));
        let first = entities[before].get_entity();
        first.set_has_no_gravity(false);
        assert!(first.synched_data.is_dirty());
        first.send_dirty_entity_data();
        assert_eq!(java.queued_packets_for_test(), Some(java_packets + 2));
        check_grouped_viewer_departure(&world, &players[0], &entities[before..])?;
        verify_command_removals(&server, &world, &players, &entities[before..])?;
        java.clear_player();
        world.players.store(Arc::default());
        bedrock.close().await;
        world.level.shutdown().await;
        Ok(())
    }

    fn verify_command_removals(
        server: &Server,
        world: &World,
        players: &[Arc<Player>; 2],
        arrows: &[Arc<dyn EntityBase>],
    ) -> Result<(), Box<dyn std::error::Error>> {
        let java = players[1].client.java().ok_or("missing Java viewer")?;
        let bedrock = players[0]
            .client
            .bedrock()
            .ok_or("missing Bedrock viewer")?;
        let before = java.queued_packets_for_test().ok_or("missing Java queue")?;
        let mut expected_java = java.pending_bytes.load(Relaxed);
        let mut expected_bedrock = bedrock.pending_bytes.load(Relaxed);
        let ids: Vec<_> = arrows
            .iter()
            .map(|arrow| VarInt(arrow.get_entity().entity_id))
            .collect();
        // A changed audience starts a new group even for a Java viewer who
        // saw both sets. Bedrock still receives one removal per seen actor.
        for part in
            std::iter::once(&ids[..1]).chain(ids[1..].chunks(arrow_removal::JAVA_REMOVAL_IDS))
        {
            expected_java += java.serialize_packet(&CRemoveEntities::new(part))?.len();
        }
        for id in &ids[1..] {
            let packet = CRemoveActor::new(VarLong(i64::from(id.0)));
            expected_bedrock += bedrock.serialize_packet(&packet)?.len();
        }

        assert!(!World::try_kill_arrow_group(server, &arrows[..1]));
        assert!(World::try_kill_arrow_group(server, arrows));
        for arrow in arrows {
            let base = arrow.get_entity();
            assert!(base.is_removed());
            assert!(!world.entity_tracker.has_entity_with_id(base.entity_id));
            assert!(world.get_entity_by_id(base.entity_id).is_none());
        }
        // The first arrow lost the Bedrock viewer. The rest share one group.
        assert_eq!(java.queued_packets_for_test(), Some(before + 2));
        assert_eq!(java.pending_bytes.load(Relaxed), expected_java);
        assert_eq!(bedrock.pending_bytes.load(Relaxed), expected_bedrock);
        assert!(World::try_kill_arrow_group(server, arrows));
        assert_eq!(java.queued_packets_for_test(), Some(before + 2));
        assert_eq!(java.pending_bytes.load(Relaxed), expected_java);
        assert_eq!(bedrock.pending_bytes.load(Relaxed), expected_bedrock);
        Ok(())
    }

    fn check_grouped_viewer_departure(
        world: &World,
        player: &Player,
        arrows: &[Arc<dyn EntityBase>],
    ) -> Result<(), Box<dyn std::error::Error>> {
        let tracker = |arrow: &Arc<dyn EntityBase>| {
            world
                .entity_tracker
                .get_tracked_entity(arrow.get_entity().entity_id)
                .ok_or("missing arrow tracker")
        };
        let a = tracker(&arrows[0])?;
        let b = tracker(&arrows[1])?;
        let shared_clients = {
            let left = a
                .seen_by
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let right = b
                .seen_by
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            assert!(matches!(
                (&left.players, &right.players),
                (super::ViewerMap::Shared(a), super::ViewerMap::Shared(b)) if Arc::ptr_eq(a, b)
            ));
            Arc::ptr_eq(&left.bedrock_clients(), &right.bedrock_clients())
        };
        assert!(shared_clients);
        a.forget_player(player);
        assert!(!a.is_seen_by(&player.gameprofile.id));
        assert!(b.is_seen_by(&player.gameprofile.id));
        assert!(!a.has_bedrock_watchers());
        assert!(b.has_bedrock_watchers());
        assert_eq!(a.viewers().len() + 1, b.viewers().len());
        let left = a
            .seen_by
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let right = b
            .seen_by
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert!(left.bedrock_clients().is_empty());
        assert_eq!(right.bedrock_clients().len(), 1);
        Ok(())
    }

    #[tokio::test]
    async fn initial_arrow_pairing_certifies_only_a_complete_live_roster()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::net::bedrock::mixed_block_session;
        use std::num::NonZeroU8;

        let folder = tempfile::tempdir()?;
        let (server, world, players, bedrock) = mixed_block_session(&folder).await;
        let [first, second] = &players;
        let java = second.client.java().ok_or("missing Java client")?;
        java.set_player(second.clone());
        java.version.store(CURRENT_MC_VERSION);
        let roster = Arc::new(players.to_vec());
        world.players.store(roster.clone());
        let chunk = Vector2::new(0, 0);
        let radius = NonZeroU8::new(4).ok_or("invalid radius")?;
        for player in &players {
            player
                .watched_section
                .store(Cylindrical::new(chunk, radius));
        }
        let actor = crate::entity::r#type::from_type(
            &EntityType::ARROW,
            Vector3::new(10.5, 100.0, 10.5),
            &world,
            Uuid::new_v4(),
        );
        actor.get_entity().set_has_no_gravity(true);
        let tracked = EntityTracker::new_tracked_entity(&actor);
        let paired = || {
            tracked
                .seen_by
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_roster_paired(&roster)
        };
        mark_viewer_terrain_sent(first, chunk);
        assert!(
            tracked
                .pair_stationary_arrow(&world, &server, &roster)
                .is_empty()
        );
        assert!(tracked.is_seen_by(&first.gameprofile.id));
        assert!(!tracked.is_seen_by(&second.gameprofile.id));
        assert!(!paired());
        tracked.forget_player(first);

        mark_viewer_terrain_sent(second, chunk);
        assert!(
            tracked
                .pair_stationary_arrow(&world, &server, &players)
                .is_empty()
        );
        assert!(!paired());
        for player in &players {
            assert!(tracked.is_seen_by(&player.gameprofile.id));
            tracked.forget_player(player);
        }

        assert!(
            tracked
                .pair_stationary_arrow(&world, &server, &roster)
                .is_empty()
        );
        assert!(paired());
        let rejoined = Arc::new(players.to_vec());
        world.players.store(rejoined.clone());
        assert!(
            !tracked
                .seen_by
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_roster_paired(&rejoined)
        );
        tracked.forget_player(first);
        assert!(!paired());
        java.clear_player();
        world.players.store(Arc::default());
        bedrock.close().await;
        world.level.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn vehicle_or_removal_at_group_tail_defers_the_whole_viewer()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::net::bedrock::mixed_block_session;
        use sculith_nbt::{compound::NbtCompound, tag::NbtTag};
        use std::num::NonZeroU8;

        let folder = tempfile::tempdir()?;
        let (server, world, [player, _], bedrock) = mixed_block_session(&folder).await;
        let mut vehicle = NbtCompound::new();
        vehicle.put("Attach", NbtTag::IntArray(vec![0, 0, 0, 2]));
        let mut saved = NbtCompound::new();
        saved.put("RootVehicle", NbtTag::Compound(vehicle));
        let players = std::slice::from_ref(&player);
        let formats = arrow_group::ArrowRecipients::new(players);
        let make_group = || {
            [1, 2].map(|id| {
                let actor = crate::entity::r#type::from_type(
                    &EntityType::ARROW,
                    Vector3::new(10.5, 100.0, 10.5),
                    &world,
                    Uuid::from_u128(id),
                );
                actor.get_entity().set_has_no_gravity(true);
                EntityTracker::new_tracked_entity(&actor)
            })
        };
        let chunk = Vector2::new(0, 0);
        let radius = NonZeroU8::new(4).ok_or("invalid radius")?;
        let empty = NbtCompound::new();
        for (nbt, discard_tail, served) in
            [(&saved, false, 0), (&empty, true, 0), (&empty, false, 1)]
        {
            let trackers = make_group();
            player.read_custom_nbt(nbt);
            player
                .watched_section
                .store(Cylindrical::new(chunk, radius));
            mark_viewer_terrain_sent(&player, chunk);
            let before = bedrock.pending_bytes.load(Relaxed);
            let arrows = formats.prepare(&trackers).ok_or("missing arrow group")?;
            if discard_tail {
                assert!(trackers[1].entity.get_entity().mark_discarded());
            }
            assert_eq!(
                players.len() - arrows.deliver(&world, &server, players).len(),
                served
            );
            assert_eq!(bedrock.pending_bytes.load(Relaxed) > before, served == 1);
            for tracker in &trackers {
                assert_eq!(tracker.is_seen_by(&player.gameprofile.id), served == 1);
            }
            assert_eq!(
                player.waiting_for_vehicle(Uuid::from_u128(2)),
                served == 0 && !discard_tail
            );
        }
        bedrock.close().await;
        world.level.shutdown().await;
        Ok(())
    }

    pub(super) fn fresh_arrow_group(world: &Arc<World>, count: usize) -> Vec<Arc<TrackedEntity>> {
        (0..count)
            .map(|_| {
                let actor = crate::entity::r#type::from_type(
                    &EntityType::ARROW,
                    Vector3::new(10.5, 100.0, 10.5),
                    world,
                    Uuid::new_v4(),
                );
                actor.get_entity().set_has_no_gravity(true);
                EntityTracker::new_tracked_entity(&actor)
            })
            .collect()
    }

    #[tokio::test]
    async fn bedrock_arrow_frames_match_raw_actor_packets() -> Result<(), Box<dyn std::error::Error>>
    {
        let folder = tempfile::tempdir()?;
        let world = crate::entity::ai::test_support::world(&folder);
        let trackers = fresh_arrow_group(&world, 3);
        let mut expected = Vec::new();
        let mut actual = Vec::new();
        for tracker in &trackers {
            // Use the same packet for both writers. Rebuilding its metadata
            // would give the map a new iteration order.
            let packet = bedrock_actor_spawn_packet(tracker.entity.as_ref(), true);
            let mut raw = Vec::new();
            BedrockClient::write_raw_packet(&packet, &mut raw)?;
            expected.push(Bytes::from(raw));
            actual.push(TrackedEntity::encode_bedrock_spawn(&packet).ok_or("missing actor")?);
        }
        assert_eq!(actual, expected);
        world.level.shutdown().await;
        Ok(())
    }

    fn arrow_group_java_viewer(
        source: &Player,
        server: &Arc<Server>,
        world: &Arc<World>,
    ) -> Result<Arc<Player>, Box<dyn std::error::Error>> {
        use crate::net::{PacketRateLimiter, PlayerConfig, java::pending::PendingConnection};

        let pending = PendingConnection::from_transport(
            Box::new(tokio::io::empty()),
            Box::new(tokio::io::sink()),
            "127.0.0.1:0".parse()?,
            3,
            PacketRateLimiter::new(false, 0.0, 0.0),
            Arc::downgrade(server),
        );
        let mut profile = source.gameprofile.clone();
        profile.id = Uuid::new_v4();
        profile.name = "ArrowViewer".into();
        let config = PlayerConfig::default();
        let client = JavaClient::from_pending(pending, profile.clone(), config.clone());
        let viewer = Arc::new(Player::new(
            Arc::new(ClientPlatform::Java(client)),
            profile,
            config,
            world,
            GameMode::Survival,
        ));
        viewer.initial_spawn_complete.store(true, Relaxed);
        viewer.set_client_loaded(true);
        viewer.get_entity().set_pos(source.get_entity().pos.load());
        Ok(viewer)
    }

    fn arrow_group_wire_bytes(trackers: &[Arc<TrackedEntity>], viewer: &Player) -> Option<usize> {
        trackers.iter().try_fold(0, |bytes, tracker| {
            let actor = tracker.entity.as_ref();
            let size = match viewer.client.as_ref() {
                ClientPlatform::Java(client) => {
                    TrackedEntity::encode_restored_java_frames(actor, None, client.version.load())?
                        .iter()
                        .map(Bytes::len)
                        .sum::<usize>()
                }
                ClientPlatform::Bedrock(_) => {
                    TrackedEntity::encode_restored_bedrock_actor(actor, None)?.len()
                }
            };
            Some(bytes + size)
        })
    }

    fn queued_arrow_bytes(player: &Player) -> usize {
        match player.client.as_ref() {
            ClientPlatform::Java(connection) => connection.pending_bytes.load(Relaxed),
            ClientPlatform::Bedrock(connection) => connection.pending_bytes.load(Relaxed),
        }
    }

    fn check_deferred_viewers_before_a_disconnect(
        world: &Arc<World>,
        server: &Arc<Server>,
        players: &[Arc<Player>; 3],
    ) -> Result<(), Box<dyn std::error::Error>> {
        let formats = arrow_group::ArrowRecipients::new(players);
        // A failure later in the roster must neither swallow earlier stalled
        // viewers nor add any of them to the fallback twice.
        let trackers = fresh_arrow_group(world, 2);
        let before = players.each_ref().map(|p| queued_arrow_bytes(p));
        players[2]
            .client
            .java()
            .ok_or("missing Java viewer")?
            .clear_player();
        let retry = {
            let arrows = formats
                .prepare(&trackers)
                .ok_or("group preparation failed")?;
            let _first = players[0]
                .chunk_sender
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let _second = players[1]
                .chunk_sender
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            arrows.deliver(world, server, players)
        };
        assert!(
            retry
                .iter()
                .map(Arc::as_ptr)
                .eq(players.iter().map(Arc::as_ptr))
        );
        assert_eq!(players.each_ref().map(|p| queued_arrow_bytes(p)), before);
        assert!(trackers.iter().all(|tracker| !tracker.has_viewers()));
        Ok(())
    }

    #[tokio::test]
    async fn busy_terrain_defers_only_that_viewer_in_a_full_arrow_group()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::net::bedrock::mixed_block_session;
        use sculith_command::node::MAX_FORK_GROUP;
        use std::num::NonZeroU8;

        let folder = tempfile::tempdir()?;
        let (server, world, [bedrock, java], client) = mixed_block_session(&folder).await;
        let other = arrow_group_java_viewer(&java, &server, &world)?;
        let players = [java, bedrock, other];
        let chunk = Vector2::new(0, 0);
        let radius = NonZeroU8::new(4).ok_or("invalid radius")?;
        for player in &players {
            player
                .watched_section
                .store(Cylindrical::new(chunk, radius));
            mark_viewer_terrain_sent(player, chunk);
            if let Some(connection) = player.client.java() {
                connection.set_player(player.clone());
                connection
                    .version
                    .store(if Arc::ptr_eq(player, &players[0]) {
                        JavaMinecraftVersion::V_26_3
                    } else {
                        JavaMinecraftVersion::V_26_4
                    });
            }
        }
        world.players.store(Arc::new(players.to_vec()));
        let formats = arrow_group::ArrowRecipients::new(&players);
        for busy in &players {
            let trackers = fresh_arrow_group(&world, MAX_FORK_GROUP);
            let before = players.each_ref().map(|p| queued_arrow_bytes(p));
            let retry = {
                let arrows = formats
                    .prepare(&trackers)
                    .ok_or("group preparation failed")?;
                let _terrain = busy
                    .chunk_sender
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                arrows.deliver(&world, &server, &players)
            };
            assert_eq!(retry.len(), 1);
            assert!(Arc::ptr_eq(&retry[0], busy));

            let mut expected = before;
            for (i, player) in players.iter().enumerate() {
                let served = !Arc::ptr_eq(player, busy);
                for tracker in &trackers {
                    assert_eq!(tracker.is_seen_by(&player.gameprofile.id), served);
                }
                expected[i] +=
                    arrow_group_wire_bytes(&trackers, player).ok_or("encoding failed")?;
                assert_eq!(
                    queued_arrow_bytes(player),
                    if served { expected[i] } else { before[i] }
                );
            }
            for tracker in &trackers {
                tracker.update_players(&retry, &world);
                assert_eq!(tracker.viewers().len(), players.len());
                assert_eq!(tracker.bedrock_watchers.load(Relaxed), 1);
                for player in &players {
                    assert!(tracker.is_seen_by(&player.gameprofile.id));
                }
            }
            assert_eq!(players.each_ref().map(|p| queued_arrow_bytes(p)), expected);
            for tracker in &trackers {
                tracker.update_players(&players, &world);
            }
            assert_eq!(players.each_ref().map(|p| queued_arrow_bytes(p)), expected);
        }
        check_deferred_viewers_before_a_disconnect(&world, &server, &players)?;
        for player in &players {
            if let Some(connection) = player.client.java() {
                connection.clear_player();
            }
        }
        world.players.store(Arc::default());
        client.close().await;
        world.level.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn grouped_removals_reuse_the_roster_until_a_viewer_leaves()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::net::bedrock::mixed_block_session;
        use std::num::NonZeroU8;

        let folder = tempfile::tempdir()?;
        let (server, world, players, bedrock) = mixed_block_session(&folder).await;
        let java = players[1].client.java().ok_or("missing Java viewer")?;
        java.set_player(players[1].clone());
        java.version.store(CURRENT_MC_VERSION);
        let chunk = Vector2::new(0, 0);
        let radius = NonZeroU8::new(4).ok_or("invalid radius")?;
        for player in &players {
            player
                .watched_section
                .store(Cylindrical::new(chunk, radius));
            mark_viewer_terrain_sent(player, chunk);
        }
        let formats = arrow_group::ArrowRecipients::new(&players);
        let trackers = fresh_arrow_group(&world, 4);
        let group = formats
            .prepare(&trackers)
            .ok_or("group preparation failed")?;
        let deferred = group.deliver(&world, &server, &players);
        assert!(deferred.is_empty());

        let shared = trackers[0]
            .seen_by
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .cache
            .get()
            .cloned()
            .ok_or("missing shared viewer cache")?;
        assert!(shared.java_clients.get().is_none());
        assert!(shared.bedrock_clients.get().is_none());
        let pending = || {
            [
                bedrock.pending_bytes.load(Relaxed),
                java.pending_bytes.load(Relaxed),
            ]
        };
        let mut expected = pending();
        for (tracker, keep) in
            trackers
                .iter()
                .zip([[true, true], [false, true], [true, false], [true, true]])
        {
            for (player, include) in players.iter().zip(keep) {
                if !include {
                    tracker.forget_player(player);
                }
            }
            if keep[0] {
                let packet = CRemoveActor::new(VarLong(i64::from(tracker.entity_id)));
                expected[0] += bedrock.serialize_packet(&packet)?.len();
            }
            if keep[1] {
                let ids = [tracker.entity_id.into()];
                expected[1] += java.serialize_packet(&CRemoveEntities::new(&ids))?.len();
            }
            tracker.broadcast_removed(&world);
            assert_eq!(pending(), expected);
            assert!(shared.java_clients.get().is_some());
            assert!(shared.bedrock_clients.get().is_some());
            assert!(!tracker.has_viewers());
            assert!(!tracker.has_bedrock_watchers());
            tracker.broadcast_removed(&world);
            assert_eq!(pending(), expected);
        }
        java.clear_player();
        world.players.store(Arc::default());
        bedrock.close().await;
        world.level.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn initial_arrow_pairing_resumes_after_busy_terrain()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::net::bedrock::mixed_block_session;
        use std::num::NonZeroU8;

        let folder = tempfile::tempdir()?;
        let (server, world, players, bedrock) = mixed_block_session(&folder).await;
        let [first, second] = &players;
        let java = second.client.java().ok_or("missing Java client")?;
        java.set_player(second.clone());
        java.version.store(CURRENT_MC_VERSION);
        let chunk = Vector2::new(0, 0);
        let radius = NonZeroU8::new(4).ok_or("invalid radius")?;
        for player in &players {
            player
                .watched_section
                .store(Cylindrical::new(chunk, radius));
            mark_viewer_terrain_sent(player, chunk);
        }
        let actor = crate::entity::r#type::from_type(
            &EntityType::ARROW,
            Vector3::new(10.5, 100.0, 10.5),
            &world,
            Uuid::new_v4(),
        );
        let base = actor.get_entity();
        base.set_has_no_gravity(true);
        let tracked = EntityTracker::new_tracked_entity(&actor);
        let be_bytes = bedrock.pending_bytes.load(Relaxed);
        let java_bytes = java.pending_bytes.load(Relaxed);
        let next = {
            let _terrain = second
                .chunk_sender
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            tracked.pair_stationary_arrow(&world, &server, &players)
        };
        assert_eq!(next.len(), 1);
        assert!(Arc::ptr_eq(&next[0], second));
        assert!(tracked.is_seen_by(&first.gameprofile.id));
        assert!(!tracked.is_seen_by(&second.gameprofile.id));
        assert!(tracked.has_bedrock_watchers());
        let sent = bedrock.pending_bytes.load(Relaxed);
        assert!(sent > be_bytes);
        assert_eq!(java.pending_bytes.load(Relaxed), java_bytes);

        EntityTracker::track_unpublished_arrow(&tracked, &actor, base, &world, &next);
        assert!(tracked.is_seen_by(&second.gameprofile.id));
        assert_eq!(bedrock.pending_bytes.load(Relaxed), sent);
        assert!(java.pending_bytes.load(Relaxed) > java_bytes);

        java.clear_player();
        world.players.store(Arc::default());
        bedrock.close().await;
        world.level.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn idle_arrow_skips_only_redundant_java_updates() -> Result<(), Box<dyn std::error::Error>>
    {
        use crate::net::bedrock::mixed_block_session;
        use crate::plugin::{EventHandler, EventPriority};
        use std::num::NonZeroU8;

        struct Observer;
        impl EventHandler<PacketSentEvent> for Observer {}

        let folder = tempfile::tempdir()?;
        let (server, world, [_bedrock, java], bedrock_client) = mixed_block_session(&folder).await;
        let client = java.client.java().ok_or("expected a Java viewer")?;
        client.set_player(java.clone());
        client.version.store(CURRENT_MC_VERSION);
        let chunk = Vector2::new(0, 0);
        let radius = NonZeroU8::new(4).ok_or("invalid radius")?;
        java.watched_section.store(Cylindrical::new(chunk, radius));
        mark_viewer_terrain_sent(&java, chunk);
        let origin = Vector3::new(10.5, 100.0, 10.5);
        let actor =
            crate::entity::r#type::from_type(&EntityType::ARROW, origin, &world, Uuid::new_v4());
        let base = actor.get_entity();
        base.set_has_no_gravity(true);
        base.synched_data.clear_dirty();
        let tracked = EntityTracker::new_tracked_entity(&actor);
        let roster = std::slice::from_ref(&java);
        assert!(
            tracked
                .pair_stationary_arrow(&world, &server, roster)
                .is_empty()
        );
        assert!(tracked.is_seen_by(&java.gameprofile.id));
        let sent = |tick| {
            tracked.tick_count.store(tick, Relaxed);
            let before = client.pending_bytes.load(Relaxed);
            tracked.send_changes(&world);
            client.pending_bytes.load(Relaxed) > before
        };

        assert!(!sent(0));
        assert!(!sent(20));
        assert!(!sent(40));
        assert!(sent(60));
        base.velocity_dirty.store(true, Relaxed);
        assert!(sent(61));
        base.sync_velocity.store(true, Relaxed);
        assert!(sent(80));
        tracked.java_pose_needs_sync.store(true, Relaxed);
        assert!(sent(81));
        base.pos.store(origin + Vector3::new(0.000_01, 0.0, 0.0));
        assert!(sent(100));
        base.yaw.store(30.0);
        assert!(sent(140));
        assert!(!sent(160));

        server
            .plugin_manager
            .register(Arc::new(Observer), EventPriority::Normal, false);
        assert!(sent(200));
        client.clear_player();
        bedrock_client.close().await;
        world.level.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn stationary_arrow_batches_match_pairing_order_and_respect_motion()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::net::bedrock::mixed_block_session;

        let folder = tempfile::tempdir()?;
        let (server, world, [bedrock, java], bedrock_client) = mixed_block_session(&folder).await;
        let client = java.client.java().ok_or("expected a Java viewer")?;
        client.set_player(java.clone());
        client.version.store(CURRENT_MC_VERSION);
        let actor = crate::entity::r#type::from_type(
            &EntityType::ARROW,
            Vector3::new(10.5, 100.0, 10.5),
            &world,
            Uuid::new_v4(),
        );
        let base = actor.get_entity();
        base.set_has_no_gravity(true);
        let tracked = EntityTracker::new_tracked_entity(&actor);
        let spawn = |player: &Player, observed, cache: &mut ArrowSpawnPackets| {
            EntityTracker::enqueue_shared_arrow_spawn(&actor, player, &server, observed, cache)
        };
        let mut cache = ArrowSpawnPackets::default();
        let previous = JavaMinecraftVersion::V_26_3;
        for version in [CURRENT_MC_VERSION, previous] {
            client.version.store(version);
            assert!(cache.java.get(version).stationary.get().is_none());
            let mut expected = base
                .java_initial_spawn_packets(actor.java_spawn_metadata(version), version)
                .into_iter()
                .flatten()
                .collect::<Vec<_>>();
            expected.push(
                tracked
                    .encode_pairing_java_metadata(version)
                    .ok_or("missing no-gravity flag")?,
            );
            let before = client.pending_bytes.load(Relaxed);
            for _ in 0..2 {
                assert_eq!(
                    spawn(&java, false, &mut cache),
                    Some(ArrowPairing::Complete)
                );
                assert_eq!(
                    cache.java.get(version).stationary.get(),
                    Some(&Some(expected.clone().into()))
                );
            }
            assert_eq!(
                client.pending_bytes.load(Relaxed) - before,
                2 * expected.iter().map(Bytes::len).sum::<usize>()
            );
        }
        assert!(
            cache
                .java
                .values()
                .iter()
                .all(|frames| frames.stationary.get().is_some())
        );
        assert_eq!(
            spawn(&bedrock, false, &mut cache),
            Some(ArrowPairing::Complete)
        );
        assert_eq!(
            spawn(&bedrock, true, &mut cache),
            Some(ArrowPairing::SpawnOnly)
        );
        base.velocity.store(Vector3::new(0.1, 0.0, 0.0));
        let roster = std::slice::from_ref(&bedrock);
        assert_eq!(
            tracked.pair_stationary_arrow(&world, &server, roster).len(),
            roster.len()
        );
        let mut moving = ArrowSpawnPackets::default();
        for viewer in [&java, &bedrock] {
            assert_eq!(
                spawn(viewer, false, &mut moving),
                Some(ArrowPairing::SpawnOnly)
            );
        }
        assert!(moving.java.get(previous).initial.is_some());
        assert!(
            moving
                .java
                .values()
                .iter()
                .all(|v| v.stationary.get().is_none())
        );
        client.clear_player();
        world.players.store(Arc::default());
        bedrock_client.close().await;
        world.level.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn late_packet_observers_invalidate_shared_arrow_metadata()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::net::bedrock::mixed_block_session;
        use crate::plugin::{EventHandler, EventPriority};

        struct Observer;
        impl EventHandler<PacketSentEvent> for Observer {}

        let folder = tempfile::tempdir()?;
        let (server, world, [_bedrock, java], bedrock_client) = mixed_block_session(&folder).await;
        let client = java.client.java().ok_or("expected a Java viewer")?;
        client.set_player(java.clone());
        client.version.store(CURRENT_MC_VERSION);
        let actor = crate::entity::r#type::from_type(
            &EntityType::ARROW,
            Vector3::new(10.5, 100.0, 10.5),
            &world,
            Uuid::new_v4(),
        );
        let base = actor.get_entity();
        base.set_has_no_gravity(true);
        world.entity_tracker.add_entity(&actor, &world);
        let tracked = world
            .entity_tracker
            .get_tracked_entity(base.entity_id)
            .ok_or("missing unpublished arrow tracker")?;
        assert!(world.get_entity_by_id(base.entity_id).is_none());
        let mut cached = JavaPairingMetadata::default();
        let mut packets = ArrowSpawnPackets::default();
        assert_eq!(
            EntityTracker::enqueue_shared_arrow_spawn(&actor, &java, &server, false, &mut packets),
            Some(ArrowPairing::Complete)
        );
        let first = tracked
            .pairing_java_metadata(&java, client, Some((&server, &mut cached)))
            .ok_or("missing first metadata")?;
        let second = tracked
            .pairing_java_metadata(&java, client, Some((&server, &mut cached)))
            .ok_or("missing reused metadata")?;
        assert_eq!(first.as_ptr(), second.as_ptr());

        server
            .plugin_manager
            .register(Arc::new(Observer), EventPriority::Normal, false);
        base.set_has_no_gravity(false);
        let before = client.pending_bytes.load(Relaxed);
        let roster = std::slice::from_ref(&java);
        assert_eq!(
            tracked.pair_stationary_arrow(&world, &server, roster).len(),
            roster.len()
        );
        assert_eq!(
            EntityTracker::enqueue_shared_arrow_spawn(&actor, &java, &server, false, &mut packets),
            None
        );
        assert_eq!(client.pending_bytes.load(Relaxed), before);
        let observed = tracked
            .pairing_java_metadata(&java, client, Some((&server, &mut cached)))
            .ok_or("missing observer-path metadata")?;
        assert_ne!(first, observed);
        let arrows = [actor.clone(), actor.clone()];
        assert!(!World::try_kill_arrow_group(&server, &arrows));
        assert!(!base.is_removed());
        assert_eq!(
            Some(observed),
            tracked.encode_pairing_java_metadata(CURRENT_MC_VERSION)
        );
        assert!(cached.values().iter().all(|v| v.get().is_none()));

        client.clear_player();
        world.players.store(Arc::default());
        bedrock_client.close().await;
        world.level.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn java_motion_uses_the_current_viewer_editions() -> Result<(), Box<dyn std::error::Error>>
    {
        use crate::net::{PlayerConfig, bedrock::mixed_block_session};
        use std::num::NonZeroU8;

        let folder = tempfile::tempdir()?;
        let (_server, world, [bedrock, java], bedrock_client) = mixed_block_session(&folder).await;
        let chunk = Vector2::new(0, 0);
        let radius = NonZeroU8::new(4).ok_or("invalid fixture view radius")?;
        for viewer in [&bedrock, &java] {
            viewer
                .watched_section
                .store(Cylindrical::new(chunk, radius));
            viewer
                .chunk_sender
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .mark_sent_out_of_band(chunk);
        }
        let actor = crate::entity::r#type::from_type(
            &EntityType::ARROW,
            Vector3::new(10.5, 100.0, 10.5),
            &world,
            Uuid::new_v4(),
        );
        let tracked = EntityTracker::new_tracked_entity(&actor);
        let packet = CHeadRot::new(tracked.entity_id.into(), 1);
        tracked.update_player(&bedrock, &world);
        assert!(tracked.has_bedrock_watchers());
        tracked.send_to_tracking_players(&packet, &world);
        assert!(
            tracked
                .seen_by
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .snapshot
                .get()
                .is_none()
        );

        tracked.update_player(&java, &world);
        let java_client = java.client.java().ok_or("expected a Java viewer")?;
        let queued = java_client.pending_bytes.load(Relaxed);
        tracked.send_to_tracking_players(&packet, &world);
        assert!(java_client.pending_bytes.load(Relaxed) > queued);

        let stale_bedrock = Player::new(
            bedrock.client.clone(),
            java.gameprofile.clone(),
            PlayerConfig::default(),
            &world,
            GameMode::Survival,
        );
        tracked.forget_player(&stale_bedrock);
        assert!(tracked.has_bedrock_watchers());
        assert!(!tracked.is_seen_by(&java.gameprofile.id));
        let queued = java_client.pending_bytes.load(Relaxed);
        tracked.send_to_tracking_players(&packet, &world);
        assert_eq!(java_client.pending_bytes.load(Relaxed), queued);

        world.players.store(Arc::default());
        bedrock_client.close().await;
        world.level.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn removed_actor_notifies_each_paired_edition_once()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::net::bedrock::mixed_block_session;
        use std::num::NonZeroU8;

        let folder = tempfile::tempdir()?;
        let (_server, world, viewers, bedrock_client) = mixed_block_session(&folder).await;
        let java_client = viewers[1].client.java().ok_or("expected a Java viewer")?;
        let chunk = Vector2::new(0, 0);
        let radius = NonZeroU8::new(4).ok_or("invalid fixture view radius")?;
        for viewer in &viewers {
            viewer
                .watched_section
                .store(Cylindrical::new(chunk, radius));
            viewer
                .chunk_sender
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .mark_sent_out_of_band(chunk);
        }

        let queued_bytes = || {
            [
                bedrock_client.pending_bytes.load(Relaxed),
                java_client.pending_bytes.load(Relaxed),
            ]
        };
        for paired in [[false, false], [true, false], [false, true], [true, true]] {
            let actor = crate::entity::r#type::from_type(
                &EntityType::ARROW,
                Vector3::new(10.5, 100.0, 10.5),
                &world,
                Uuid::new_v4(),
            );
            let tracked = EntityTracker::new_tracked_entity(&actor);
            for (paired, viewer) in paired.into_iter().zip(&viewers) {
                if paired {
                    tracked.update_player(viewer, &world);
                }
                assert_eq!(tracked.is_seen_by(&viewer.gameprofile.id), paired);
            }

            let bedrock_remove = CRemoveActor::new(VarLong(i64::from(tracked.entity_id)));
            let java_ids = [tracked.entity_id.into()];
            let java_remove = CRemoveEntities::new(&java_ids);
            let packet_bytes = [
                bedrock_client.serialize_packet(&bedrock_remove)?.len(),
                JavaClient::serialize_packet_for_version(&java_remove, CURRENT_MC_VERSION)?.len(),
            ];
            let mut expected = queued_bytes();
            for ((total, paired), packet) in expected.iter_mut().zip(paired).zip(packet_bytes) {
                *total += usize::from(paired) * packet;
            }
            tracked.broadcast_removed(&world);
            assert_eq!(queued_bytes(), expected);
            assert!(!tracked.has_viewers());
            assert!(!tracked.has_bedrock_watchers());
            tracked.broadcast_removed(&world);
            assert_eq!(queued_bytes(), expected);
        }

        world.players.store(Arc::default());
        bedrock_client.close().await;
        world.level.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn world_pairing_reuses_a_tracker_created_by_a_region() {
        let folder = tempfile::tempdir().unwrap();
        let world = crate::entity::ai::test_support::world(&folder);
        let position = Vector3::new(8.0, 64.0, 8.0);
        let chunk = Vector2::new(0, 0);
        let actor = crate::entity::r#type::from_type(
            &EntityType::EXPERIENCE_ORB,
            position,
            &world,
            Uuid::new_v4(),
        );
        let id = actor.get_entity().entity_id;
        let mut recipients = FxHashMap::default();
        world
            .entity_tracker
            .try_publish_restored_drop(&world, &actor, chunk, &mut recipients);
        let first = world.entity_tracker.get_tracked_entity(id).unwrap();
        world.entity_tracker.add_entity(&actor, &world);
        let tracked = world.entity_tracker.get_tracked_entity(id).unwrap();
        assert!(Arc::ptr_eq(&first, &tracked));
        assert!(Arc::ptr_eq(&tracked.entity, &actor));
        assert!(recipients.is_empty());
        world.level.shutdown().await;
    }

    #[tokio::test]
    async fn regional_mobs_share_pairing_and_motion_across_java_patch_versions()
    -> Result<(), Box<dyn std::error::Error>> {
        use JavaMinecraftVersion::{V_26_3, V_26_4, V_26_4_1};
        use std::num::NonZeroU8;

        let folder = tempfile::tempdir()?;
        let (_server, world, [_, java], bedrock) =
            crate::net::bedrock::mixed_block_session(&folder).await;
        let client = java.client.java().ok_or("missing Java viewer")?;
        let chunk = Vector2::new(0, 0);
        java.watched_section.store(Cylindrical::new(
            chunk,
            NonZeroU8::new(4).ok_or("invalid radius")?,
        ));
        mark_viewer_terrain_sent(&java, chunk);
        for (version, shared) in [(V_26_4, true), (V_26_4_1, true), (V_26_3, false)] {
            client.version.store(version);
            let actor = crate::entity::r#type::from_type(
                &EntityType::COW,
                Vector3::new(10.5, 100.0, 10.5),
                &world,
                Uuid::new_v4(),
            );
            let spawn = RestoredMobSpawn::prepare(&actor).ok_or("missing restored mob")?;
            let mut recipients = FxHashMap::default();
            let before = client.pending_bytes.load(Relaxed);
            world.entity_tracker.try_publish_restored_mob(
                &world,
                &actor,
                chunk,
                &spawn,
                &mut recipients,
            );
            let tracked = &spawn.tracked;
            assert_eq!(tracked.is_seen_by(&java.gameprofile.id), shared);
            assert_eq!(recipients.contains_key(&client.id), shared);
            assert_eq!(client.pending_bytes.load(Relaxed) > before, shared);

            // The 26.3 fallback must still pair the viewer using its own registry.
            if !shared {
                tracked.update_player(&java, &world);
                assert!(tracked.is_seen_by(&java.gameprofile.id));
            }
            recipients.clear();
            let base = actor.get_entity();
            base.set_pos(Vector3::new(11.0, 100.0, 10.5));
            let before = client.pending_bytes.load(Relaxed);
            tracked.try_publish_actor_move(&world, base, &mut recipients);
            assert_eq!(recipients.contains_key(&client.id), shared);
            assert_eq!(client.pending_bytes.load(Relaxed) > before, shared);
        }
        world.players.store(Arc::default());
        client.close();
        bedrock.close().await;
        world.level.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn restored_mob_pairing_checks_pose_and_reuses_the_prepared_tracker() {
        let folder = tempfile::tempdir().unwrap();
        let world = crate::entity::ai::test_support::world(&folder);
        let chunk = Vector2::new(0, 0);
        let actor = crate::entity::r#type::from_type(
            &EntityType::COW,
            Vector3::new(8.0, 64.0, 8.0),
            &world,
            Uuid::new_v4(),
        );
        let id = actor.get_entity().entity_id;
        let stale = RestoredMobSpawn::prepare(&actor).unwrap();
        actor.get_entity().set_pos(Vector3::new(9.0, 64.0, 8.0));
        let mut recipients = FxHashMap::default();
        world.entity_tracker.try_publish_restored_mob(
            &world,
            &actor,
            chunk,
            &stale,
            &mut recipients,
        );
        assert!(world.entity_tracker.get_tracked_entity(id).is_none());

        let spawn = RestoredMobSpawn::prepare(&actor).unwrap();
        world.entity_tracker.try_publish_restored_mob(
            &world,
            &actor,
            chunk,
            &spawn,
            &mut recipients,
        );
        world.entity_tracker.add_entity(&actor, &world);
        let tracked = world.entity_tracker.get_tracked_entity(id).unwrap();
        assert!(Arc::ptr_eq(&tracked, &spawn.tracked));
        assert!(recipients.is_empty());
        world.level.shutdown().await;
    }

    #[test]
    fn a_partial_regional_move_keeps_the_baseline_until_a_full_send() {
        let needs_sync = AtomicBool::new(false);
        let mut baseline = 0;
        for (position, queued, pending, expected) in
            [(1, 1, true, 0), (2, 0, true, 0), (3, 2, false, 3)]
        {
            RegionalMoveDelivery { viewers: 2, queued }.reconcile(&needs_sync, || {
                baseline = position;
            });
            assert_eq!(needs_sync.load(Relaxed), pending);
            assert_eq!(baseline, expected);
        }
    }

    #[tokio::test]
    async fn viewer_cache_tracks_editioned_clients_and_leaves_snapshot_unset()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::net::bedrock::mixed_block_session;
        use std::num::NonZeroU8;

        fn with_viewers(tracked: &TrackedEntity, f: impl FnOnce(&Viewers)) {
            let viewers = tracked
                .seen_by
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            f(&viewers);
        }

        let folder = tempfile::tempdir()?;
        let (_server, world, [bedrock, java], bedrock_client) = mixed_block_session(&folder).await;
        let chunk = Vector2::new(0, 0);
        let radius = NonZeroU8::new(4).ok_or("invalid fixture view radius")?;
        for viewer in [&bedrock, &java] {
            viewer
                .watched_section
                .store(Cylindrical::new(chunk, radius));
            viewer
                .chunk_sender
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .mark_sent_out_of_band(chunk);
        }
        let actor = crate::entity::r#type::from_type(
            &EntityType::ARROW,
            Vector3::new(10.5, 100.0, 10.5),
            &world,
            Uuid::new_v4(),
        );
        let tracked = EntityTracker::new_tracked_entity(&actor);
        tracked.update_player(&bedrock, &world);
        tracked.update_player(&java, &world);

        let expected_bedrock = bedrock.client.bedrock().ok_or("expected Bedrock viewer")?;
        with_viewers(&tracked, |viewers| {
            let java_clients = viewers.java_clients();
            let bedrock_clients = viewers.bedrock_clients();
            assert_eq!(java_clients.len(), 1);
            assert_eq!(bedrock_clients.len(), 1);
            assert!(Arc::ptr_eq(&java_clients[0], &java.client));
            assert!(Arc::ptr_eq(&bedrock_clients[0], expected_bedrock));
            assert!(viewers.snapshot.get().is_none());
        });

        tracked.remove_player(&java);
        with_viewers(&tracked, |viewers| {
            assert!(viewers.java_clients().is_empty());
            assert_eq!(viewers.bedrock_clients().len(), 1);
            assert!(viewers.snapshot.get().is_none());
        });

        world.players.store(Arc::default());
        bedrock_client.close().await;
        world.level.shutdown().await;
        Ok(())
    }
}
