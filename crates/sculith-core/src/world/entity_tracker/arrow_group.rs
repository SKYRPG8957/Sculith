//! Initial delivery of co-located, unpublished stationary arrows. The terrain
//! guard covers one viewer at a time, including the last frame of the group.
use super::{
    Arc, ArrowEntity, BedrockConnectionPacketSentEvent, Bytes, ClientPlatform, Entity, EntityBase,
    EntityTracker, JavaByVersion, JavaMinecraftVersion, MIN_INDEXED_PLAYER_VIEWS, Ordering,
    PacketSentEvent, Player, Relaxed, Server, TrackedEntity, Viewers, World, capped_view_distance,
    in_tracking_range,
};
use crate::net::java::{JavaClient, JavaPacketGroup};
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
    complete_tracker: bool,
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

    // TrackerInit wrote all projectile fields, including spectral and tipped
    // arrow metadata. For a clean initial snapshot they would otherwise be
    // serialized and sent twice. Keep ordinary pairing for all other actors.
    fn append_java(
        &self,
        actor: &dyn EntityBase,
        version: JavaMinecraftVersion,
        frames: &mut Vec<Bytes>,
    ) -> Option<()> {
        let base = actor.get_entity();
        if self.complete_tracker
            && base.flags.load(Relaxed) == 0
            && !base.synched_data.is_dirty()
            && let Some(metadata) = TrackedEntity::non_default_java_metadata(base, version)
        {
            frames.push(
                JavaClient::serialize_packet_for_version(&base.create_spawn_packet(), version)
                    .ok()?,
            );
            frames.push(JavaClient::serialize_packet_for_version(&metadata, version).ok()?);
            return Some(());
        }
        TrackedEntity::append_restored_java_frames(actor, None, version, frames)
    }

    pub(super) fn prepare<'a>(
        &self,
        trackers: &'a [Arc<TrackedEntity>],
    ) -> Option<PreparedArrows<'a>> {
        let mut packets = SpawnPackets::new(self, trackers.len());
        let mut arrows = Vec::with_capacity(trackers.len());
        for tracker in trackers {
            arrows.push(InitialArrow::prepare(tracker, self, &mut packets)?);
        }
        Some(PreparedArrows { arrows, packets })
    }

    pub(super) fn pair_one<'p>(
        &self,
        tracker: &TrackedEntity,
        world: &World,
        server: &Server,
        players: &'p [Arc<Player>],
    ) -> Cow<'p, [Arc<Player>]> {
        let mut packets = SpawnPackets::new(self, 1);
        let Some(arrow) = InitialArrow::prepare(tracker, self, &mut packets) else {
            return Cow::Borrowed(players);
        };
        deliver(&mut [arrow], &mut packets, world, server, players)
    }
}

pub(super) struct PreparedArrows<'a> {
    arrows: Vec<InitialArrow<'a>>,
    packets: SpawnPackets,
}

impl PreparedArrows<'_> {
    pub(super) fn deliver<'p>(
        mut self,
        world: &World,
        server: &Server,
        players: &'p [Arc<Player>],
    ) -> Cow<'p, [Arc<Player>]> {
        deliver(&mut self.arrows, &mut self.packets, world, server, players)
    }
}

struct InitialArrow<'a> {
    tracker: &'a TrackedEntity,
    base: &'a Entity,
    viewers: RwLockWriteGuard<'a, Viewers>,
    bedrock: Option<Bytes>,
}

impl<'a> InitialArrow<'a> {
    fn prepare(
        tracker: &'a TrackedEntity,
        formats: &ArrowRecipients,
        packets: &mut SpawnPackets,
    ) -> Option<Self> {
        let actor = tracker.entity.as_ref();
        let base = actor.get_entity();
        let stationary = base.velocity.load().length_squared() <= 1e-4;
        if !stationary || !EntityTracker::has_no_actor_links(base) || !tracker.can_render() {
            return None;
        }
        for &version in formats.java.values().into_iter().flatten() {
            packets
                .java
                .get_mut(version)
                .append(|frames| formats.append_java(actor, version, frames));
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
            bedrock,
        })
    }
}

/// One queue operation per viewer. The tracker guards keep a group's pairings
/// private until every frame for that viewer is in the ordered output queue.
#[derive(Default)]
struct SpawnPackets {
    java: JavaByVersion<JavaPacketGroup>,
    bedrock: [Option<crate::net::bedrock::ActorBatch>; 2],
}

impl SpawnPackets {
    fn new(formats: &ArrowRecipients, count: usize) -> Self {
        let mut packets = Self::default();
        let per_arrow = if formats.complete_tracker { 2 } else { 3 };
        for &version in formats.java.values().into_iter().flatten() {
            *packets.java.get_mut(version) =
                JavaPacketGroup::Frames(Vec::with_capacity(per_arrow * count));
        }
        packets
    }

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
            ClientPlatform::Java(client) => self
                .java
                .get_mut(client.version.load())
                .shared()
                .is_some_and(|packets| client.try_enqueue_shared_packets(packets)),
            ClientPlatform::Bedrock(client) => {
                let cached = &mut self.bedrock[usize::from(client.uses_26_70_layout())];
                if cached.is_none() {
                    *cached =
                        client.prepare_initial_actors(arrows.iter().map(|a| a.bedrock.as_ref()));
                }
                cached
                    .as_ref()
                    .is_some_and(|packets| client.try_enqueue_actor_batch(packets, delivery))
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
fn deliver<'p>(
    arrows: &mut [InitialArrow<'_>],
    packets: &mut SpawnPackets,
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

/// The initial spawn includes all non-default values. Finish the clean
/// baseline before registration so later edits are never cleared by pairing.
fn initialize_unpublished_arrow(entity: &mut Arc<dyn EntityBase>) -> bool {
    if let Some(actor) = Arc::get_mut(entity)
        && let Some(arrow) = (actor as &mut dyn std::any::Any).downcast_mut::<ArrowEntity>()
        && arrow.try_init_unpublished_tracker()
    {
        return true;
    }
    entity.init_data_tracker();
    entity.get_entity().synched_data.clear_dirty();
    false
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
        let mut entities: Vec<_> = (0..count).map(|_| make()).collect();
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
        let mut complete_tracker = true;
        for entity in &mut entities {
            complete_tracker &= initialize_unpublished_arrow(entity);
            self.spawn_state.load().add_entity(self, entity.as_ref());
            let (tracker, new) = self.entity_tracker.register_tracker(entity, self);
            fresh &= new;
            trackers.push(tracker);
        }
        let track_ns = phase_ns(&mut clock);
        let (remaining, encode_ns) = if fresh {
            let mut formats = ArrowRecipients::new(&players);
            formats.complete_tracker = complete_tracker;
            let group = formats.prepare(&trackers);
            let encode_ns = phase_ns(&mut clock);
            let remaining = group.map_or(Cow::Borrowed(players.as_slice()), |group| {
                group.deliver(self, server, &players)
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

#[cfg(test)]
mod metadata;

#[cfg(test)]
mod tests {
    use super::{Arc, ArrowRecipients, Bytes, JavaMinecraftVersion, Relaxed};
    use crate::net::bedrock::mixed_block_session;
    use crate::world::entity_tracker::tests::{fresh_arrow_group, mark_viewer_terrain_sent};
    use sculith_util::math::vector2::Vector2;
    use sculith_world::cylindrical_chunk_iterator::Cylindrical;
    use std::num::NonZeroU8;

    #[tokio::test]
    async fn failed_java_frame_defers_the_viewer_without_a_partial_spawn()
    -> Result<(), Box<dyn std::error::Error>> {
        let folder = tempfile::tempdir()?;
        let (server, world, players, bedrock) = mixed_block_session(&folder).await;
        let java = players[1].client.java().ok_or("missing Java viewer")?;
        java.set_player(players[1].clone());
        let version = JavaMinecraftVersion::V_26_4_1;
        java.version.store(version);
        let chunk = Vector2::new(0, 0);
        let radius = NonZeroU8::new(4).ok_or("invalid radius")?;
        for player in &players {
            player
                .watched_section
                .store(Cylindrical::new(chunk, radius));
            mark_viewer_terrain_sent(player, chunk);
        }
        let trackers = fresh_arrow_group(&world, 3);
        let mut group = ArrowRecipients::new(&players)
            .prepare(&trackers)
            .ok_or("missing arrow group")?;
        let before = java.pending_bytes.load(Relaxed);
        let mut failed = false;
        group.packets.java.get_mut(version).append(|frames| {
            assert!(!frames.is_empty());
            frames.push(Bytes::from_static(&[1]));
            failed = true;
            None
        });
        assert!(failed);
        let retry = group.deliver(&world, &server, &players);
        assert_eq!(retry.len(), 1);
        assert!(Arc::ptr_eq(&retry[0], &players[1]));
        assert_eq!(java.pending_bytes.load(Relaxed), before);
        let served = bedrock.pending_bytes.load(Relaxed);
        for tracker in &trackers {
            assert!(tracker.is_seen_by(&players[0].gameprofile.id));
            assert!(!tracker.is_seen_by(&players[1].gameprofile.id));
            tracker.update_players(&retry, &world);
            assert!(tracker.is_seen_by(&players[1].gameprofile.id));
        }
        assert_eq!(bedrock.pending_bytes.load(Relaxed), served);
        assert!(java.pending_bytes.load(Relaxed) > before);
        java.clear_player();
        world.players.store(Arc::default());
        bedrock.close().await;
        world.level.shutdown().await;
        Ok(())
    }
}
