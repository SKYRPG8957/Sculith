use sculith_util::math::{position::BlockPos, vector2::Vector2};
use std::{
    num::NonZero,
    sync::{Arc, atomic::Ordering::Relaxed},
};

use sculith_protocol::{
    bedrock::client::network_chunk_publisher_update::CNetworkChunkPublisherUpdate,
    java::client::play::{CCenterChunk, CUnloadChunk},
    packet::Packet,
    serial::PacketWrite,
};
use sculith_world::chunk_system::ChunkLoading;
use sculith_world::cylindrical_chunk_iterator::Cylindrical;

use crate::{
    entity::{
        EntityBase,
        player::{HeldChunkTickets, Player},
    },
    net::{ChunkSender, ClientPlatform},
    server::Server,
    world::World,
};

const MIN_VIEW_DISTANCE: NonZero<u8> = NonZero::<u8>::MIN.saturating_add(1);

pub fn get_view_distance(player: &Player) -> NonZero<u8> {
    view_distance_with_server(player, None)
}

pub(super) fn view_distance_with_server(player: &Player, server: Option<&Server>) -> NonZero<u8> {
    let world = player.get_entity().world.load();
    // A viewer can change worlds while the tracker walks the roster.
    if let Some(server) = server
        && std::ptr::eq(world.server.as_ptr(), server)
    {
        return capped_view_distance(player, server);
    }
    let Some(server) = world.server.upgrade() else {
        return MIN_VIEW_DISTANCE;
    };
    capped_view_distance(player, &server)
}

pub(super) fn capped_view_distance(player: &Player, server: &Server) -> NonZero<u8> {
    let max_view_distance = match player.client.as_ref() {
        ClientPlatform::Java(_) => server.advanced_config.networking.java.view_distance,
        ClientPlatform::Bedrock(_) => server.advanced_config.networking.bedrock.view_distance,
    };
    player
        .config
        .load()
        .view_distance
        .clamp(MIN_VIEW_DISTANCE, max_view_distance)
}

pub(super) fn simulation_distance(
    player: &Player,
    config: &sculith_config::AdvancedConfiguration,
) -> u8 {
    match player.client.as_ref() {
        ClientPlatform::Java(_) => config.networking.java.simulation_distance.get(),
        ClientPlatform::Bedrock(_) => config.networking.bedrock.simulation_distance.get(),
    }
}

// Checks if the target chunk is within Chebyshev distance (L_infinity) of the center chunk.
#[must_use]
#[inline]
pub fn is_within_chebyshev_distance(
    center: Vector2<i32>,
    target: Vector2<i32>,
    distance: i32,
) -> bool {
    (target.x - center.x).abs().max((target.y - center.y).abs()) <= distance
}

const fn bedrock_view(pos: BlockPos, distance: NonZero<u8>) -> Cylindrical {
    Cylindrical::new(pos.chunk_position(), distance)
}

pub(crate) fn bedrock_view_is_current(player: &Player, published: Cylindrical) -> bool {
    let pos = player.get_entity().block_pos.load();
    bedrock_view(pos, get_view_distance(player)) == published
}

pub(crate) fn bedrock_column_in_view(view: Cylindrical, pos: Vector2<i32>) -> bool {
    let radius = NonZero::<i64>::from(view.view_distance).get();
    if radius <= 1 {
        return false;
    }
    let dx = i64::from(pos.x) - i64::from(view.center.x);
    let dz = i64::from(pos.y) - i64::from(view.center.y);
    dx * dx + dz * dz <= radius * radius
}

struct ColumnDelta {
    loading: Vec<Vector2<i32>>,
    unloading: Vec<Vector2<i32>>,
}

#[derive(Clone, Copy)]
enum ColumnSet {
    EntityWatch,
    BedrockTerrain,
}

impl ColumnSet {
    fn changes(self, old: Option<Cylindrical>, view: Cylindrical) -> ColumnDelta {
        ColumnDelta {
            loading: self.exclusive(view, old),
            unloading: old.map_or_else(Vec::new, |prior| self.exclusive(prior, Some(view))),
        }
    }

    fn exclusive(self, view: Cylindrical, other: Option<Cylindrical>) -> Vec<Vector2<i32>> {
        // Both editions watch the wider cylinder. Only the publisher circle
        // requests regular Bedrock terrain, so the two edges must stay separate.
        let exclusive = |pos: Vector2<i32>| match self {
            Self::EntityWatch => other.is_none_or(|old| !old.is_within_distance(pos.x, pos.y)),
            Self::BedrockTerrain => {
                bedrock_column_in_view(view, pos)
                    && other.is_none_or(|old| !bedrock_column_in_view(old, pos))
            }
        };
        if other == Some(view) {
            return Vec::new();
        }
        let Some(edge) = other.and_then(|other| self.edge(view, other)) else {
            if matches!(self, Self::BedrockTerrain)
                && let Some(offsets) = Self::terrain_offsets(view)
            {
                // The static circle is a subset of the centre-out watch LUT.
                // On registration, retries and larger jumps, avoid rescanning
                // and testing the wider cylinder for each player.
                let chunks = offsets.iter().map(|&(dx, dz)| {
                    Vector2::new(view.center.x + i32::from(dx), view.center.y + i32::from(dz))
                });
                return match other {
                    Some(old) => chunks
                        .filter(|&pos| !bedrock_column_in_view(old, pos))
                        .collect(),
                    None => chunks.collect(),
                };
            }
            return view
                .all_chunks_within()
                .filter(|&pos| exclusive(pos))
                .collect();
        };
        let absolute = |&(dx, dz): &(i8, i8)| {
            Vector2::new(view.center.x + i32::from(dx), view.center.y + i32::from(dz))
        };
        // Cache only relative offsets. Preserve the lookup table's centre-out order.
        edge.get_or_init(|| {
            Cylindrical::get_offsets(view.view_distance.get())
                .iter()
                .filter(|offset| exclusive(absolute(offset)))
                .copied()
                .collect()
        })
        .iter()
        .map(absolute)
        .collect()
    }

    fn terrain_offsets(view: Cylindrical) -> Option<&'static [(i8, i8)]> {
        use sculith_data::chunk_view_lut::MAX_VIEW_DISTANCE;
        static CIRCLES: [ColumnEdge; MAX_VIEW_DISTANCE as usize + 1] =
            [const { ColumnEdge::new() }; MAX_VIEW_DISTANCE as usize + 1];
        let radius = view.view_distance.get();
        let entry = CIRCLES.get(usize::from(radius))?;
        // Keep the original fallback for coordinates outside the normal
        // world range, where adding watch offsets could overflow.
        let border = i32::from(radius) + 2;
        for axis in [view.center.x, view.center.y] {
            if axis.checked_add(border).is_none() || axis.checked_sub(border).is_none() {
                return None;
            }
        }
        Some(entry.get_or_init(|| {
            let origin = Cylindrical::new(Vector2::new(0, 0), view.view_distance);
            Cylindrical::get_offsets(radius)
                .iter()
                .copied()
                .filter(|&(dx, dz)| {
                    bedrock_column_in_view(origin, Vector2::new(i32::from(dx), i32::from(dz)))
                })
                .collect()
        }))
    }

    fn edge(self, view: Cylindrical, other: Cylindrical) -> Option<&'static ColumnEdge> {
        use sculith_data::chunk_view_lut::MAX_VIEW_DISTANCE;
        type Table = [[ColumnEdge; 9]; MAX_VIEW_DISTANCE as usize + 1];
        const fn empty() -> Table {
            [const { [const { ColumnEdge::new() }; 9] }; MAX_VIEW_DISTANCE as usize + 1]
        }
        static WATCHES: Table = empty();
        static TERRAIN: Table = empty();
        let dx = i64::from(other.center.x) - i64::from(view.center.x);
        let dz = i64::from(other.center.y) - i64::from(view.center.y);
        if view.view_distance != other.view_distance || dx.abs() > 1 || dz.abs() > 1 {
            return None;
        }
        let direction = usize::try_from((dz + 1) * 3 + dx + 1).ok()?;
        match self {
            Self::EntityWatch => &WATCHES,
            Self::BedrockTerrain => &TERRAIN,
        }
        .get(NonZero::<usize>::from(view.view_distance).get())?
        .get(direction)
    }
}

type ColumnEdge = std::sync::OnceLock<Box<[(i8, i8)]>>;

fn bedrock_update_demand(
    registered: Option<Cylindrical>,
    next: Cylindrical,
    already_registered: bool,
    previous_published: bool,
) -> ColumnDelta {
    let mut demand =
        ColumnSet::BedrockTerrain.changes(if already_registered { None } else { registered }, next);
    // A prior view whose publisher failed to enqueue skipped loading its new
    // columns, so recompute the full loading set before republishing.
    if registered.is_some() && !already_registered && !previous_published {
        demand.loading = ColumnSet::BedrockTerrain.changes(None, next).loading;
    }
    demand
}

impl ColumnDelta {
    fn retire(&mut self, sender: &mut ChunkSender, unwatched: &[Vector2<i32>]) {
        for &pos in &self.unloading {
            sender.retire_chunk(pos);
        }
        // The entity watch extends beyond the publisher. A column sent outside
        // the normal batch can still be ready there. Include it in cache cleanup
        // exactly once, even when both boundaries leave the column together.
        for &pos in unwatched {
            if sender.is_chunk_sent(&pos) {
                sender.retire_chunk(pos);
                self.unloading.push(pos);
            }
        }
    }
}

fn desired_chunk_tickets(
    player: &Player,
    world: &World,
    view: Cylindrical,
    actual: Vector2<i32>,
) -> HeldChunkTickets {
    let generate = !player.is_spectator()
        || world
            .level_info
            .load()
            .game_rules
            .spectators_generate_chunks;
    HeldChunkTickets {
        view: generate.then(|| {
            (
                view.center,
                ChunkLoading::get_level_from_view_distance(
                    view.view_distance.get().saturating_add(1),
                ),
            )
        }),
        simulation: generate.then(|| {
            let distance = world
                .server
                .upgrade()
                .map_or(10, |s| simulation_distance(player, &s.advanced_config));
            (
                actual,
                ChunkLoading::get_level_from_simulation_distance(distance),
            )
        }),
    }
}

fn update_chunk_tickets(player: &Player, world: &World, view: Cylindrical, actual: Vector2<i32>) {
    let mut held = player
        .held_chunk_tickets
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let next = desired_chunk_tickets(player, world, view, actual);
    if *held == next {
        return;
    }
    let mut loading = world
        .level
        .chunk_loading
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    replace_chunk_tickets(&mut loading, &mut held, next);
}

fn replace_chunk_tickets(
    loading: &mut ChunkLoading,
    held: &mut HeldChunkTickets,
    next: HeldChunkTickets,
) {
    for (before, after) in [(held.view, next.view), (held.simulation, next.simulation)] {
        if before != after {
            if let Some((pos, level)) = after {
                loading.add_ticket(pos, level);
            }
            if let Some((pos, level)) = before {
                loading.remove_ticket(pos, level);
            }
        }
    }
    *held = next;
    loading.send_change();
}

pub(crate) struct EntityChunkWatchChanges {
    load: Vec<Vector2<i32>>,
    retire: Vec<Vector2<i32>>,
}

impl EntityChunkWatchChanges {
    pub(super) fn register(
        world: &World,
        loading: &[Vector2<i32>],
        unloading: &[Vector2<i32>],
    ) -> Self {
        Self {
            load: world.level.mark_chunks_as_newly_watched(loading),
            retire: world.level.mark_chunks_as_not_watched(unloading),
        }
    }

    pub(super) fn dispatch(self, world: &Arc<World>) {
        if !self.retire.is_empty() {
            world.queue_entity_chunk_changes(self.retire);
        }
        if !self.load.is_empty() {
            world.request_entity_chunks(self.load);
        }
    }
}

/// The watcher list can change before the outgoing center passes packet
/// hooks. In-flight publication must not recurse or release the next batch.
#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum ViewPublication {
    Ready,
    Preparing,
    Retry,
}

pub(crate) enum RegionalBedrockViewUpdate {
    Retained,
    Recentered(EntityChunkWatchChanges),
}

impl RegionalBedrockViewUpdate {
    pub(crate) fn dispatch(self, world: &Arc<World>, player: &Player) {
        if let Self::Recentered(changes) = self {
            changes.dispatch(world);
            if let Some(client) = player.client.bedrock()
                && let Some(registered) = client.player.load().as_ref().as_ref()
                && std::ptr::eq(registered.as_ref(), player)
            {
                world.offer_regional_terrain(client.id, registered);
            }
        }
    }
}

/// Advances the interest of a grounded Bedrock player moving within its owner.
pub(crate) fn try_advance_bedrock_view(
    player: &Player,
    world: &World,
    from: BlockPos,
) -> Option<RegionalBedrockViewUpdate> {
    let mut registered = player.registered_chunk_view.try_lock().ok()?;
    let mut held = player.held_chunk_tickets.try_lock().ok()?;
    let old = (*registered)?;
    if player.watched_section.load() != old {
        return None;
    }
    let pos = player.get_entity().block_pos.load();
    let actual = pos.chunk_position();
    let distance = get_view_distance(player);
    let view = bedrock_view(pos, distance);
    let next = desired_chunk_tickets(player, world, view, actual);
    if old == view && *held == next {
        world.entity_tracker.try_mark_player_position(player)?;
        return Some(RegionalBedrockViewUpdate::Retained);
    }
    let client = player.client.bedrock()?;
    if !client.chunk_view_published()
        || *held != desired_chunk_tickets(player, world, old, from.chunk_position())
        || next.simulation.is_none()
        || !bedrock_column_in_view(old, actual)
        || (old != view
            && (!player.has_stable_world_membership()
                || bedrock_view(from, distance) != old
                || !is_within_chebyshev_distance(old.center, view.center, 1)))
    {
        return None;
    }
    let mut sender = player.chunk_sender.try_lock().ok()?;
    if !sender.is_chunk_ready(&actual) {
        return None;
    }
    let mut loading = world.level.chunk_loading.try_lock().ok()?;
    world.entity_tracker.try_mark_player_position(player)?;
    if old == view {
        replace_chunk_tickets(&mut loading, &mut held, next);
        return Some(RegionalBedrockViewUpdate::Retained);
    }

    let mut publisher = Vec::new();
    bedrock_view_packet(view, pos).write(&mut publisher).ok()?;
    // Terrain and LOD commit under the sender lock. Keep the old view intact
    // until the queue accepts the publisher, then install its frontier.
    if !client.is_current_protocol()
        || client.observes_play_packets()
        || !client.try_enqueue_raw_packet_direct(
            CNetworkChunkPublisherUpdate::PACKET_ID as u16,
            &publisher,
        )
    {
        return None;
    }
    let revision = client.begin_chunk_view();
    let watch = ColumnSet::EntityWatch.changes(Some(old), view);
    let changes = EntityChunkWatchChanges::register(world, &watch.loading, &watch.unloading);
    let mut demand = ColumnSet::BedrockTerrain.changes(Some(old), view);
    client.retire_terrain_loads(&sender, &demand.unloading, &watch.unloading);
    demand.retire(&mut sender, &watch.unloading);
    for &pos in &demand.loading {
        sender.enqueue_chunk(pos);
    }
    replace_chunk_tickets(&mut loading, &mut held, next);
    *registered = Some(view);
    player.watched_section.store(view);
    client.publish_chunk_view(revision);
    Some(RegionalBedrockViewUpdate::Recentered(changes))
}

pub fn update_position(player: &Arc<Player>) {
    let world = player.world();
    let entity = player.get_entity();
    // Observe the latest view before applying a delta. Departure uses this
    // same guard, so it cannot release a view that has not been registered.
    let mut registered = player
        .registered_chunk_view
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if player.client.closed()
        || !Arc::ptr_eq(&world, &player.world())
        || (registered.is_none()
            && !world
                .players
                .load()
                .iter()
                .any(|active| Arc::ptr_eq(active, player)))
    {
        return;
    }
    let actual = entity.chunk_pos.load();
    let distance = get_view_distance(player);
    let pos = entity.block_pos.load();
    let new_cylindrical = match player.client.as_ref() {
        ClientPlatform::Java(_) => Cylindrical::new(actual, distance),
        ClientPlatform::Bedrock(_) => bedrock_view(pos, distance),
    };
    update_chunk_tickets(player, &world, new_cylindrical, actual);
    // Vanilla `ChunkMap.move` re-pairs on every move, including within one view.
    world.entity_tracker.update_player_position(player, &world);
    let state = player.chunk_view_publication.load();
    let previous_published = player.client.bedrock().map_or_else(
        || state == ViewPublication::Ready,
        |client| client.chunk_view_published(),
    );
    let already_registered = *registered == Some(new_cylindrical);
    if already_registered && (previous_published || state == ViewPublication::Preparing) {
        return;
    }
    player
        .chunk_view_publication
        .store(ViewPublication::Preparing);
    let publication = player
        .client
        .bedrock()
        .map(|client| (client, client.begin_chunk_view()));
    let previous = *registered;
    let mut demand = publication.map(|_| {
        bedrock_update_demand(
            previous,
            new_cylindrical,
            already_registered,
            previous_published,
        )
    });
    let watch = ColumnSet::EntityWatch.changes(previous, new_cylindrical);
    let changes = EntityChunkWatchChanges::register(&world, &watch.loading, &watch.unloading);
    if let Some(demand) = &mut demand {
        install_bedrock_view(player, new_cylindrical, demand, &watch.unloading);
    }
    *registered = Some(new_cylindrical);
    drop(registered);

    if let Some(((client, revision), demand)) = publication.zip(demand) {
        let packet = client.prepare_chunk_publisher(&bedrock_view_packet(new_cylindrical, pos));
        let mut sender = player
            .chunk_sender
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // A packet callback can publish a newer view before this one resumes.
        if client.chunk_view_revision() == revision && Arc::ptr_eq(&world, &player.world()) {
            if let Some((frames, published)) = packet
                && client.queue_play_translation(frames)
                && published
            {
                enqueue_current_bedrock_columns(player, &world, &mut sender, &demand.loading);
                client.publish_chunk_view(revision);
                player.chunk_view_publication.store(ViewPublication::Ready);
            } else {
                player.chunk_view_publication.store(ViewPublication::Retry);
            }
        }
    } else {
        publish_java_view(player, &world, previous, new_cylindrical, watch);
    }
    changes.dispatch(&world);
}

fn publish_java_view(
    player: &Player,
    world: &World,
    previous: Option<Cylindrical>,
    view: Cylindrical,
    mut demand: ColumnDelta,
) {
    let Some(client) = player.client.java() else {
        return;
    };
    let packet = client
        .serialize_packet(&CCenterChunk {
            chunk_x: view.center.x.into(),
            chunk_z: view.center.y.into(),
        })
        .ok()
        .and_then(|center| {
            let prepared = client.prepare_outgoing_packet(center.clone(), true)?;
            Some((prepared, center))
        });

    // A callback can teleport again while the center packet is being prepared.
    // The registered view owns world watches. Only the last published one owns
    // Java's sender demand, so a nested move must start from that earlier view.
    let registered = player
        .registered_chunk_view
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if *registered != Some(view)
        || player.chunk_view_publication.load() != ViewPublication::Preparing
        || !std::ptr::eq(player.world().as_ref(), world)
        || client.is_closed()
    {
        return;
    }
    let published = player.watched_section.load();
    let committed = (published.view_distance != NonZero::<u8>::MIN).then_some(published);
    if previous != committed {
        demand = ColumnSet::EntityWatch.changes(committed, view);
    }
    let mut sender = player
        .chunk_sender
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if !packet.is_some_and(|(packet, center)| client.try_enqueue_chunk_center(packet, &center)) {
        player.chunk_view_publication.store(ViewPublication::Retry);
        return;
    }
    if !demand.unloading.is_empty() {
        player.chunk_send_epoch.fetch_add(1, Relaxed);
        demand.unloading.retain(|&pos| sender.retire_chunk(pos));
    }
    for pos in demand.loading {
        sender.enqueue_chunk(pos);
    }
    player.watched_section.store(view);
    player.chunk_view_publication.store(ViewPublication::Ready);
    drop(sender);
    drop(registered);
    queue_java_chunk_unloads(player, world, &demand.unloading);
}

fn install_bedrock_view(
    player: &Player,
    view: Cylindrical,
    demand: &mut ColumnDelta,
    unwatched: &[Vector2<i32>],
) {
    // Share the sender lock with delivery and listener updates. Packet hooks
    // run after the old demand has been retired and this lock is released.
    let mut sender = player
        .chunk_sender
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(client) = player.client.bedrock() {
        client.retire_terrain_loads(&sender, &demand.unloading, unwatched);
    }
    demand.retire(&mut sender, unwatched);
    player.watched_section.store(view);
}

fn enqueue_current_bedrock_columns(
    player: &Player,
    world: &Arc<World>,
    sender: &mut ChunkSender,
    columns: &[Vector2<i32>],
) {
    // A packet hook can publish another view. Keep shared requests that
    // are still needed without re-enqueuing terrain from the obsolete view.
    if !Arc::ptr_eq(world, &player.world()) {
        return;
    }
    let current = player.watched_section.load();
    for &pos in columns {
        if bedrock_column_in_view(current, pos) && !sender.is_chunk_sent(&pos) {
            sender.enqueue_chunk(pos);
        }
    }
}

fn queue_java_chunk_unloads(player: &Player, world: &World, unloading: &[Vector2<i32>]) {
    let Some(client) = player.client.java() else {
        return;
    };
    let current = || !client.is_closed() && std::ptr::eq(player.world().as_ref(), world);
    for pos in unloading {
        if !current() {
            break;
        }
        let Some(packet) = client
            .serialize_packet(&CUnloadChunk::new(pos.x, pos.y))
            .ok()
            .and_then(|data| client.prepare_outgoing_packet(data, true))
        else {
            continue;
        };
        let sender = player
            .chunk_sender
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !current() {
            break;
        }
        // A same-world teleport can change the view during the callback. A column
        // already sent again must stay, while a replacement queued later follows this unload.
        if !sender.is_chunk_sent(pos) {
            client.try_enqueue_prepared_packet(packet);
        }
    }
}

fn bedrock_view_packet(view: Cylindrical, pos: BlockPos) -> CNetworkChunkPublisherUpdate {
    let origin = BlockPos::new(view.center.x * 16 + 8, pos.0.y, view.center.y * 16 + 8);
    CNetworkChunkPublisherUpdate::new(origin, u32::from(view.view_distance.get()) * 16)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    fn assert_inside_published_circle(packet: &CNetworkChunkPublisherUpdate, chunk: Vector2<i32>) {
        let radius = i64::from(packet.new_radius.0);
        let pub_x = i64::from(packet.pos_for_view.0.x);
        let pub_z = i64::from(packet.pos_for_view.0.z);

        let cx = i64::from(chunk.x) * 16 + 8;
        let cz = i64::from(chunk.y) * 16 + 8;
        let center_dx = cx - pub_x;
        let center_dz = cz - pub_z;
        assert!(
            center_dx * center_dx + center_dz * center_dz <= radius * radius,
            "chunk {chunk:?} center ({cx}, {cz}) exceeds publisher ({pub_x}, {pub_z}) radius {radius}"
        );

        let min_x = i64::from(chunk.x) * 16;
        let min_z = i64::from(chunk.y) * 16;
        let near_dx = pub_x - pub_x.clamp(min_x, min_x + 16);
        let near_dz = pub_z - pub_z.clamp(min_z, min_z + 16);
        assert!(
            near_dx * near_dx + near_dz * near_dz < radius * radius,
            "chunk {chunk:?} nearest corner not strictly inside publisher ({pub_x}, {pub_z}) radius {radius}"
        );
    }

    #[test]
    fn bedrock_columns_match_published_circle_across_all_radii() {
        for radius in 2..=sculith_data::chunk_view_lut::MAX_VIEW_DISTANCE {
            let requested = NonZero::new(radius).unwrap();
            let center = Vector2::new(-8, -12);
            let view = Cylindrical::new(center, requested);
            let edge_pos = BlockPos::new(center.x * 16, 70, center.y * 16);
            let packet = bedrock_view_packet(view, edge_pos);
            assert_eq!(
                packet.pos_for_view,
                BlockPos::new(center.x * 16 + 8, 70, center.y * 16 + 8)
            );
            assert_eq!(packet.new_radius.0, u32::from(radius) * 16);

            let lut: HashSet<_> = view.all_chunks_within().collect();
            let r = i64::from(radius);
            let mut expected = HashSet::new();
            for dx in -r..=r {
                for dz in -r..=r {
                    if dx * dx + dz * dz <= r * r {
                        expected.insert(Vector2::new(center.x + dx as i32, center.y + dz as i32));
                    }
                }
            }

            let demand = ColumnSet::BedrockTerrain.changes(None, view);
            assert!(demand.unloading.is_empty());
            let loaded: HashSet<_> = demand.loading.iter().copied().collect();
            assert_eq!(loaded.len(), demand.loading.len());
            assert_eq!(loaded, expected);
            assert!(loaded.iter().all(|pos| lut.contains(pos)));
            for &pos in &demand.loading {
                assert_inside_published_circle(&packet, pos);
            }
            if radius == 2 {
                assert_eq!(demand.loading.len(), 13);
            } else if radius == 16 {
                assert_eq!(demand.loading.len(), 797);
            }
        }
    }

    #[test]
    fn bedrock_continuous_travel_keeps_all_columns_inside_active_publisher() {
        let requested = NonZero::new(16).unwrap();
        let mut pos = BlockPos::new(103, 143, -27);
        let mut view = bedrock_view(pos, requested);
        let packet = bedrock_view_packet(view, pos);
        let initial = ColumnSet::BedrockTerrain.changes(None, view);
        for &col in &initial.loading {
            assert_inside_published_circle(&packet, col);
        }
        let mut client_held: HashSet<_> = initial.loading.into_iter().collect();

        // Leg 1: move east 32 chunks continuously.
        for _ in 0..32 {
            pos.0.x += 16;
            let next = bedrock_view(pos, requested);
            let pkt = bedrock_view_packet(next, pos);
            let demand = ColumnSet::BedrockTerrain.changes(Some(view), next);
            for &col in &demand.loading {
                assert_inside_published_circle(&pkt, col);
                assert!(client_held.insert(col));
            }
            for &col in &demand.unloading {
                assert!(!bedrock_column_in_view(next, col));
                client_held.remove(&col);
            }
            view = next;
        }
        assert_eq!(
            client_held,
            ColumnSet::BedrockTerrain
                .changes(None, view)
                .loading
                .into_iter()
                .collect::<HashSet<_>>()
        );

        // Leg 2: move southeast 20 chunks on both axes continuously.
        for _ in 0..20 {
            pos.0.x += 16;
            pos.0.z += 16;
            let next = bedrock_view(pos, requested);
            let pkt = bedrock_view_packet(next, pos);
            let demand = ColumnSet::BedrockTerrain.changes(Some(view), next);
            for &col in &demand.loading {
                assert_inside_published_circle(&pkt, col);
                assert!(client_held.insert(col));
            }
            for &col in &demand.unloading {
                assert!(!bedrock_column_in_view(next, col));
                client_held.remove(&col);
            }
            view = next;
        }
        let expected_final: HashSet<_> = ColumnSet::BedrockTerrain
            .changes(None, view)
            .loading
            .into_iter()
            .collect();
        assert_eq!(client_held, expected_final);
        assert_eq!(client_held.len(), 797);
    }

    #[test]
    fn bedrock_recenter_only_changes_published_columns() -> Result<(), &'static str> {
        // Use two origins so a cached edge cannot accidentally hold world coordinates.
        for radius in 2..=sculith_data::chunk_view_lut::MAX_VIEW_DISTANCE {
            let distance = NonZero::new(radius).ok_or("missing view radius")?;
            for (x, z) in [(-13, 4), (301, -407)] {
                let old = Cylindrical::new(Vector2::new(x, z), distance);
                for dz in -1..=1 {
                    for dx in -1..=1 {
                        let next = Cylindrical::new(Vector2::new(x + dx, z + dz), distance);
                        let edge = ColumnSet::BedrockTerrain.changes(Some(old), next);
                        let exclusive = |from: Cylindrical, other| {
                            from.all_chunks_within()
                                .filter(|&p| {
                                    bedrock_column_in_view(from, p)
                                        && !bedrock_column_in_view(other, p)
                                })
                                .collect::<Vec<_>>()
                        };
                        assert_eq!(edge.loading, exclusive(next, old));
                        assert_eq!(edge.unloading, exclusive(old, next));
                    }
                }
            }
        }
        Ok(())
    }

    #[test]
    fn bedrock_full_circle_cache_preserves_registration_and_jump_order()
    -> Result<(), &'static str> {
        for radius in 1..=64 {
            let distance = NonZero::new(radius).ok_or("missing radius")?;
            for (x, z) in [(0, 0), (-109, 240)] {
                let view = Cylindrical::new(Vector2::new(x, z), distance);
                let exact = |from: Cylindrical, other: Option<Cylindrical>| {
                    from.all_chunks_within()
                        .filter(|&pos| {
                            bedrock_column_in_view(from, pos)
                                && other.is_none_or(|old| !bedrock_column_in_view(old, pos))
                        })
                        .collect::<Vec<_>>()
                };
                let initial = ColumnSet::BedrockTerrain.changes(None, view);
                assert_eq!(initial.loading, exact(view, None));
                assert!(initial.unloading.is_empty());
                for (dx, dz) in [(-12, 9), (25, -50), (0, 0)] {
                    for next_radius in [radius, 1, 16, 32, 64] {
                        let next = Cylindrical::new(
                            Vector2::new(x + dx, z + dz),
                            NonZero::new(next_radius).ok_or("missing next radius")?,
                        );
                        let changes = ColumnSet::BedrockTerrain.changes(Some(view), next);
                        assert_eq!(changes.loading, exact(next, Some(view)));
                        assert_eq!(changes.unloading, exact(view, Some(next)));
                    }
                }
            }
        }
        Ok(())
    }

    #[test]
    fn watch_edges_match_the_full_scan_in_order() -> Result<(), &'static str> {
        for radius in 1..=sculith_data::chunk_view_lut::MAX_VIEW_DISTANCE {
            let distance = NonZero::new(radius).ok_or("missing radius")?;
            for (x, z) in [(5, -17), (-109, 240)] {
                let old = Cylindrical::new(Vector2::new(x, z), distance);
                let check = |next| {
                    let delta = ColumnSet::EntityWatch.changes(Some(old), next);
                    let (enter, leave) = Cylindrical::changed_chunks(old, next);
                    assert!(enter.eq(delta.loading));
                    assert!(leave.eq(delta.unloading));
                };
                for dz in -1..=1 {
                    for dx in -1..=1 {
                        check(Cylindrical::new(Vector2::new(x + dx, z + dz), distance));
                    }
                }
                check(Cylindrical::new(Vector2::new(x + 96, z - 77), distance));
                check(Cylindrical::new(old.center, NonZero::<u8>::MIN));
                let initial = ColumnSet::EntityWatch.changes(None, old);
                assert!(old.all_chunks_within().eq(initial.loading));
                assert!(initial.unloading.is_empty());
            }
        }
        Ok(())
    }

    #[test]
    fn bedrock_teleport_and_view_resize_retire_only_previously_requested_columns()
    -> Result<(), &'static str> {
        let radius = NonZero::new(16).ok_or("missing initial view")?;
        let old = Cylindrical::new(Vector2::new(-1, -1), radius);
        let far = Cylindrical::new(Vector2::new(100, 100), radius);
        let delta = ColumnSet::BedrockTerrain.changes(Some(old), far);
        assert_eq!(
            delta.loading,
            ColumnSet::BedrockTerrain.changes(None, far).loading
        );
        assert_eq!(
            delta.unloading,
            ColumnSet::BedrockTerrain.changes(None, old).loading
        );
        let small = Cylindrical::new(old.center, NonZero::new(2).ok_or("missing reduced view")?);
        let shrink = ColumnSet::BedrockTerrain.changes(Some(old), small);
        assert!(shrink.loading.is_empty());
        assert_eq!(shrink.unloading.len(), 797 - 13);
        let grow = ColumnSet::BedrockTerrain.changes(Some(small), old);
        assert_eq!(grow.loading, shrink.unloading);
        assert!(grow.unloading.is_empty());
        Ok(())
    }

    #[test]
    fn bedrock_retires_out_of_band_columns_when_their_watch_ends() -> Result<(), &'static str> {
        let radius = NonZero::new(2).ok_or("invalid radius")?;
        let old = Cylindrical::new(Vector2::new(0, 0), radius);
        let next = Cylindrical::new(Vector2::new(1, 0), radius);
        let extra = Vector2::new(-3, 0);
        let edge = Vector2::new(-2, 0);
        let (_, departed) = Cylindrical::changed_chunks(old, next);
        let departed: Vec<_> = departed.collect();
        let mut sender = ChunkSender::new();
        for pos in [extra, edge, next.center] {
            sender.mark_sent_out_of_band(pos);
        }
        let mut demand = ColumnSet::BedrockTerrain.changes(Some(old), next);
        let published = demand.unloading.len();
        assert!(!demand.unloading.contains(&extra));
        assert!(demand.unloading.contains(&edge));
        demand.retire(&mut sender, &departed);
        assert_eq!(demand.unloading.len(), published + 1);
        assert!(demand.unloading.contains(&extra));
        assert!(!sender.is_chunk_ready(&extra));
        assert!(!sender.is_chunk_ready(&edge));
        assert!(sender.is_chunk_ready(&next.center));
        Ok(())
    }

    #[test]
    fn bedrock_recentering_retires_and_reloads_departed_columns() {
        let radius = NonZero::new(16).unwrap();
        let old = Cylindrical::new(Vector2::new(0, 0), radius);
        let next = Cylindrical::new(Vector2::new(1, 0), radius);
        let edge = Vector2::new(-16, 0);
        let shared = Vector2::new(0, 0);
        assert!(bedrock_column_in_view(old, edge));
        assert!(!bedrock_column_in_view(next, edge));

        let east = ColumnSet::BedrockTerrain.changes(Some(old), next);
        assert!(east.unloading.contains(&edge));
        assert!(!east.unloading.contains(&shared));
        assert!(!east.loading.contains(&shared));
        let west = ColumnSet::BedrockTerrain.changes(Some(next), old);
        assert!(west.loading.contains(&edge));
        assert!(!west.loading.contains(&shared));
    }

    #[test]
    fn bedrock_terrain_recenters_on_move_teleport_or_radius_change() {
        let radius = NonZero::<u8>::new(16).unwrap();
        let start = bedrock_view(BlockPos::new(15, 70, 8), radius);
        assert_eq!(start.center, Vector2::new(0, 0));
        let moved = bedrock_view(BlockPos::new(16, 70, 8), radius);
        assert_eq!(moved.center, Vector2::new(1, 0));
        assert!(bedrock_view(BlockPos::new(31, 70, 8), radius) == moved);

        let far = BlockPos::new(-1025, 80, 1025);
        for r in [2, 3, 16, 31, 32] {
            let requested = NonZero::new(r).unwrap();
            let window = bedrock_view(far, requested);
            assert_eq!(window.center, far.chunk_position());
            assert_eq!(window.view_distance, requested);
        }
    }
}
