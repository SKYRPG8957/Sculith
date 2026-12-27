//! Initial delivery of co-located, unpublished stationary arrows. The terrain
//! guard covers one viewer at a time, including the last frame of the group.
use super::{
    Arc, ArrowEntity, BedrockConnectionPacketSentEvent, Bytes, ClientPlatform, Entity, EntityBase,
    EntityTracker, JavaByVersion, JavaMinecraftVersion, MIN_INDEXED_PLAYER_VIEWS, Ordering,
    PacketSentEvent, Player, Relaxed, Server, SharedJavaPackets, TrackedEntity, Viewers, World,
    capped_view_distance, in_tracking_range,
};
use crate::plugin::api::events::entity::entity_spawn::EntitySpawnEvent;
use std::borrow::Cow;
use std::sync::RwLockWriteGuard;
use std::time::Instant;

fn phase_ns(clock: &mut Option<Instant>) -> u128 {
    clock.as_mut().map_or(0, |previous| {
        let now = Instant::now();
        let elapsed = now.duration_since(*previous);
        *previous = now;
        elapsed.as_nanos()
    })
}

/// Determine the required encodings once before taking any terrain or viewer locks.
#[derive(Default)]
pub(super) struct ArrowRecipients {
    java: JavaByVersion<Option<JavaMinecraftVersion>>,
    bedrock: bool,
}

impl ArrowRecipients {
    pub(super) fn new(players: &[Arc<Player>]) -> Self {
        let mut formats = Self::default();
        for player in players {
            match player.client.as_ref() {
                ClientPlatform::Java(client) => {
                    let version = client.version.load();
                    if version.is_native() {
                        *formats.java.get_mut(version) = Some(version);
                    }
                }
                ClientPlatform::Bedrock(_) => formats.bedrock = true,
            }
        }
        formats
    }
}

pub(super) struct InitialArrow<'a> {
    tracker: &'a TrackedEntity,
    base: &'a Entity,
    viewers: RwLockWriteGuard<'a, Viewers>,
    java: JavaByVersion<Option<Vec<Bytes>>>,
    bedrock: Option<Bytes>,
}

impl<'a> InitialArrow<'a> {
    pub(super) fn prepare(tracker: &'a TrackedEntity, formats: &ArrowRecipients) -> Option<Self> {
        let actor = tracker.entity.as_ref();
        let base = actor.get_entity();
        let stationary = base.velocity.load().length_squared() <= 1e-4;
        if !stationary || !EntityTracker::has_no_actor_links(base) || !tracker.can_render() {
            return None;
        }
        let mut java = JavaByVersion::default();
        for &version in formats.java.values().into_iter().flatten() {
            *java.get_mut(version) =
                TrackedEntity::encode_restored_java_frames(actor, None, version);
        }
        let bedrock = formats
            .bedrock
            .then(|| TrackedEntity::encode_restored_bedrock_actor(actor, None))
            .flatten();

        let mut viewers = tracker.seen_by.try_write().ok()?;
        if !viewers.players.is_empty() || tracker.pending_spawns.load(Ordering::Acquire) != 0 {
            return None;
        }
        viewers.invalidate_snapshots();
        Some(Self {
            tracker,
            base,
            viewers,
            java,
            bedrock,
        })
    }
}

/// One queue operation per viewer. The tracker guards keep a group's pairings
/// private until every frame for that viewer is in the ordered output queue.
#[derive(Default)]
struct SpawnPackets {
    java: JavaByVersion<Option<SharedJavaPackets>>,
    bedrock: [Option<crate::net::bedrock::InitialActors>; 2],
}

impl SpawnPackets {
    fn enqueue(
        &mut self,
        arrows: &mut [InitialArrow<'_>],
        player: &Arc<Player>,
        delivery: &mut crate::net::bedrock::ActorDelivery,
    ) -> bool {
        // The group is accepted as a unit. Read the wide, lock-backed UUID
        // once per viewer and leave any actual restore to ordinary pairing.
        let pending_vehicle = player.pending_vehicle_uuid();
        if arrows
            .iter()
            .any(|arrow| arrow.base.is_removed() || pending_vehicle == Some(arrow.base.entity_uuid))
        {
            return false;
        }
        // The fresh group starts empty and is always published as a unit.
        if arrows[0]
            .viewers
            .players
            .contains_key(&player.gameprofile.id)
        {
            return true;
        }
        let queued = match player.client.as_ref() {
            ClientPlatform::Java(client) => {
                let version = client.version.load();
                let cached = self.java.get_mut(version);
                if cached.is_none() {
                    // Delivery stops on failure. Ordinary pairing rebuilds
                    // the remaining viewers' frames from their trackers.
                    *cached = SharedJavaPackets::concatenate(
                        arrows
                            .iter_mut()
                            .map(|arrow| arrow.java.get_mut(version).take()),
                    );
                }
                cached
                    .as_ref()
                    .is_some_and(|packets| client.try_enqueue_shared_packets(packets))
            }
            ClientPlatform::Bedrock(client) => {
                let cached = &mut self.bedrock[usize::from(client.uses_26_70_layout())];
                if cached.is_none() {
                    *cached =
                        client.prepare_initial_actors(arrows.iter().map(|a| a.bedrock.as_ref()));
                }
                cached
                    .as_ref()
                    .is_some_and(|packets| client.try_enqueue_initial_actors(packets, delivery))
            }
        };
        if !queued {
            return false;
        }
        let first = &mut arrows[0];
        if matches!(player.client.as_ref(), ClientPlatform::Bedrock(_)) {
            first.tracker.bedrock_watchers.fetch_add(1, Relaxed);
        }
        first
            .viewers
            .players
            .edit()
            .insert(player.gameprofile.id, Arc::clone(player));
        true
    }
}

/// Return only viewers that still need normal pairing. A common failure
/// can borrow the untouched suffix. Only isolated terrain stalls need a list.
pub(super) fn deliver<'p>(
    arrows: &mut [InitialArrow<'_>],
    world: &World,
    server: &Server,
    players: &'p [Arc<Player>],
) -> Cow<'p, [Arc<Player>]> {
    let Some(first) = arrows.first() else {
        return Cow::Borrowed(players);
    };
    let base = first.base;
    let first = first.tracker;
    let position = base.pos.load();
    let chunk = base.chunk_pos.load();
    if arrows.iter().skip(1).any(|item| {
        let other = item.base;
        other.pos.load() != position
            || other.chunk_pos.load() != chunk
            || item.tracker.tracking_range != first.tracking_range
    }) {
        return Cow::Borrowed(players);
    }
    let mut packets = SpawnPackets::default();
    let mut delivery = crate::net::bedrock::ActorDelivery::begin(arrows.len());
    arrows[0].viewers.players.edit().reserve(players.len());
    let mut deferred = Vec::new();
    let mut suffix: &[_] = &[];
    for (index, player) in players.iter().enumerate() {
        let Ok(terrain) = player.chunk_sender.try_lock() else {
            // Terrain readiness belongs to this player. Restoring a vehicle
            // can change the actor before later viewers receive its spawn.
            if player.pending_vehicle_uuid().is_some() {
                suffix = &players[index..];
                break;
            }
            deferred.push(Arc::clone(player));
            continue;
        };
        if !player.can_simulate_in(world)
            || !player
                .watched_section
                .load()
                .is_within_distance(chunk.x, chunk.y)
            || !terrain.is_chunk_ready(&chunk)
            || !in_tracking_range(
                player.get_entity().pos.load(),
                position,
                i32::from(capped_view_distance(player, server).get()),
                first.tracking_range,
            )
        {
            continue;
        }
        let attached = match player.client.as_ref() {
            ClientPlatform::Java(client) => {
                client.version.load().is_native()
                    && TrackedEntity::attached_java_viewer(player, client, server)
            }
            ClientPlatform::Bedrock(client) => {
                client.is_current_protocol() && client.belongs_to_server(server)
            }
        };
        if !attached || !packets.enqueue(arrows, player, &mut delivery) {
            suffix = &players[index..];
            break;
        }
    }
    // Publish the complete accepted set under every tracker guard. Normal
    // pairing runs only after these guards and the native guard are gone.
    let Some((head, rest)) = arrows.split_first_mut() else {
        return Cow::Borrowed(players);
    };
    if deferred.is_empty() && suffix.is_empty() {
        head.viewers.remember_initial_roster(world, players);
    }
    if !rest.is_empty() && !head.viewers.players.is_empty() {
        let shared = head.viewers.players.share();
        let cache = head.viewers.cache.get_or_init(Arc::default);
        let bedrock = head.tracker.bedrock_watchers.load(Relaxed);
        for arrow in rest {
            arrow.viewers.players = super::ViewerMap::Shared(shared.clone());
            arrow.viewers.cache.get_or_init(|| cache.clone());
            arrow.tracker.bedrock_watchers.store(bedrock, Relaxed);
        }
    }
    if deferred.is_empty() {
        Cow::Borrowed(suffix)
    } else {
        deferred.extend_from_slice(suffix);
        Cow::Owned(deferred)
    }
}

impl World {
    /// Pure command forks only. Reserve all identities before the first
    /// publication. Once a tracker exists, finish the group on every path.
    pub(crate) fn try_spawn_arrow_group(
        &self,
        server: &Server,
        count: usize,
        make: impl Fn() -> Arc<dyn EntityBase>,
    ) -> Option<()> {
        let players = self.players.load();
        if !(2..=sculith_command::node::MAX_FORK_GROUP).contains(&count)
            || players.len() < MIN_INDEXED_PLAYER_VIEWS
            || !std::ptr::eq(self.server.as_ptr(), server)
        {
            return None;
        }
        let native = server.plugin_manager.try_without_native_code()?;
        if server.plugin_manager.has_handlers::<EntitySpawnEvent>()
            || server.plugin_manager.has_handlers::<PacketSentEvent>()
            || server
                .plugin_manager
                .has_handlers::<BedrockConnectionPacketSentEvent>()
        {
            return None;
        }
        let mut clock = crate::world::tick_phases::trace_entity_work().then(Instant::now);
        let entities: Vec<_> = (0..count).map(|_| make()).collect();
        let mut registrations = Vec::with_capacity(count);
        for entity in &entities {
            let base = entity.get_entity();
            if !(entity.as_ref() as &dyn std::any::Any).is::<ArrowEntity>()
                || !std::ptr::eq(base.world.load().as_ref(), self)
                || !server.content.entity(base.entity_type)
                || base.entity_type.client_tracking_range == 0
            {
                return None;
            }
            registrations.push(self.reserve_entity_registration(base.entity_uuid)?);
        }

        let reserve_ns = phase_ns(&mut clock);
        let mut trackers = Vec::with_capacity(count);
        let mut fresh = true;
        for entity in &entities {
            entity.init_data_tracker();
            // Nothing can see this arrow yet. Initial pairing includes every
            // non-default value. Start tracking edits before registration so
            // a later change can never be cleared by the initial send.
            entity.get_entity().synched_data.clear_dirty();
            self.spawn_state.load().add_entity(self, entity.as_ref());
            let (tracker, new) = self.entity_tracker.register_tracker(entity, self);
            fresh &= new;
            trackers.push(tracker);
        }
        let track_ns = phase_ns(&mut clock);
        let (remaining, encode_ns) = if fresh {
            let formats = ArrowRecipients::new(&players);
            let group = trackers
                .iter()
                .map(|tracked| InitialArrow::prepare(tracked, &formats))
                .collect::<Option<Vec<_>>>();
            let encode_ns = phase_ns(&mut clock);
            let remaining = group.map_or(Cow::Borrowed(players.as_slice()), |mut group| {
                deliver(&mut group, self, server, &players)
            });
            (remaining, encode_ns)
        } else {
            (Cow::Borrowed(players.as_slice()), 0)
        };
        drop(native);
        if !remaining.is_empty() {
            for tracker in trackers {
                tracker.update_players(&remaining, self);
            }
        }
        let deliver_ns = phase_ns(&mut clock);
        self.append_live_entities(&entities);
        for entity in &entities {
            self.finish_entity_registration(entity);
        }
        drop(registrations);
        if let Some(start) = clock {
            let publish_ns = start.elapsed().as_nanos();
            tracing::trace!(
                target: "sculith::benchmark",
                "SCULITH_BENCH_ARROW_GROUP world={} command_block_tick={} actors={} viewers={} fallback_viewers={} reserve_ns={reserve_ns} track_ns={track_ns} encode_ns={encode_ns} deliver_ns={deliver_ns} publish_ns={publish_ns}",
                self.uuid,
                self.command_block_tick(),
                count,
                players.len(),
                remaining.len(),
            );
        }
        Some(())
    }
}
