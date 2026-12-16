//! Initial delivery of co-located, unpublished stationary arrows. The terrain
//! guard covers one viewer at a time, including the last frame of the group.
use super::{
    Arc, ArrowEntity, BedrockConnectionPacketSentEvent, Bytes, ClientPlatform, EntityBase,
    EntityTracker, JavaByVersion, JavaMinecraftVersion, MIN_INDEXED_PLAYER_VIEWS, Ordering,
    PacketSentEvent, Player, Relaxed, Server, SharedJavaPackets, TrackedEntity, Viewers, World,
    capped_view_distance, in_tracking_range,
};
use crate::plugin::api::events::entity::entity_spawn::EntitySpawnEvent;
use std::sync::RwLockWriteGuard;

#[path = "arrow_group_viewers.rs"]
mod batch_viewers;
use batch_viewers::{Attempt, ViewerBatch, attempt_viewers};

/// Determine the required encodings once before taking any terrain or viewer locks.
#[derive(Default)]
pub(super) struct ArrowRecipients {
    java: JavaByVersion<Option<JavaMinecraftVersion>>,
    bedrock: bool,
    count: usize,
}

impl ArrowRecipients {
    pub(super) fn new(players: &[Arc<Player>]) -> Self {
        let mut formats = Self {
            count: players.len(),
            ..Self::default()
        };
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
    viewers: RwLockWriteGuard<'a, Viewers>,
    java: JavaByVersion<Option<SharedJavaPackets>>,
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
                TrackedEntity::encode_restored_java_actor(actor, None, version);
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
        viewers.players.reserve(formats.count);
        Some(Self {
            tracker,
            viewers,
            java,
            bedrock,
        })
    }

    fn enqueue(
        &mut self,
        player: &Arc<Player>,
        delivery: &mut crate::net::bedrock::ActorDelivery,
    ) -> bool {
        let base = self.tracker.entity.get_entity();
        if base.is_removed() || player.waiting_for_vehicle(base.entity_uuid) {
            return false;
        }
        let std::collections::hash_map::Entry::Vacant(slot) =
            self.viewers.players.entry(player.gameprofile.id)
        else {
            return true;
        };
        match player.client.as_ref() {
            ClientPlatform::Java(client) => {
                if !self
                    .java
                    .get(client.version.load())
                    .as_ref()
                    .is_some_and(|packets| client.try_enqueue_shared_packets(packets))
                {
                    return false;
                }
            }
            ClientPlatform::Bedrock(client) => {
                if !self
                    .bedrock
                    .as_ref()
                    .is_some_and(|data| client.try_enqueue_initial_actor(data.clone(), delivery))
                {
                    return false;
                }
                self.tracker.bedrock_watchers.fetch_add(1, Relaxed);
            }
        }
        slot.insert(player.clone());
        true
    }
}

/// Return the prefix served without callbacks. If only some actors reached
/// the current viewer, their recorded pairings suppress duplicates on retry.
pub(super) fn deliver(
    arrows: &mut [InitialArrow<'_>],
    world: &World,
    server: &Server,
    players: &[Arc<Player>],
) -> usize {
    deliver_batch(arrows, world, server, players, false).prefix
}

fn deliver_batch(
    arrows: &mut [InitialArrow<'_>],
    world: &World,
    server: &Server,
    players: &[Arc<Player>],
    defer_contended: bool,
) -> ViewerBatch<Arc<Player>> {
    let Some(first) = arrows.first() else {
        return ViewerBatch::default();
    };
    let first = first.tracker;
    let base = first.entity.get_entity();
    let position = base.pos.load();
    let chunk = base.chunk_pos.load();
    if arrows.iter().skip(1).any(|item| {
        let other = item.tracker.entity.get_entity();
        other.pos.load() != position
            || other.chunk_pos.load() != chunk
            || item.tracker.tracking_range != first.tracking_range
    }) {
        return ViewerBatch::default();
    }
    let mut delivery = crate::net::bedrock::ActorDelivery::begin(arrows.len());
    let result = attempt_viewers(players, defer_contended, |player| {
        let Ok(terrain) = player.chunk_sender.try_lock() else {
            return Attempt::Contended;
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
            return Attempt::Continue;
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
        if !attached
            || !arrows
                .iter_mut()
                .all(|arrow| arrow.enqueue(player, &mut delivery))
        {
            return Attempt::Stop;
        }
        Attempt::Continue
    });
    if result.prefix == players.len() && result.deferred.is_empty() {
        for arrow in arrows {
            arrow.viewers.remember_initial_roster(world, players);
        }
    }
    result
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

        let mut trackers = Vec::with_capacity(count);
        let mut fresh = true;
        for entity in &entities {
            entity.init_data_tracker();
            self.spawn_state.load().add_entity(self, entity.as_ref());
            let (tracker, new) = self.entity_tracker.register_tracker(entity);
            fresh &= new;
            trackers.push(tracker);
        }
        let served = if fresh {
            let formats = ArrowRecipients::new(&players);
            trackers
                .iter()
                .map(|tracked| InitialArrow::prepare(tracked, &formats))
                .collect::<Option<Vec<_>>>()
                .map_or_else(ViewerBatch::default, |mut group| {
                    deliver_batch(&mut group, self, server, &players, true)
                })
        } else {
            ViewerBatch::default()
        };
        drop(native);
        if served.prefix != players.len() || !served.deferred.is_empty() {
            for tracker in trackers {
                tracker.update_players(&served.deferred, self);
                tracker.update_players(&players[served.prefix..], self);
            }
        }
        self.append_live_entities(&entities);
        for entity in &entities {
            self.finish_entity_registration(entity);
        }
        drop(registrations);
        Some(())
    }
}
