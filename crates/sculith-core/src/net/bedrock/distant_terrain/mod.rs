//! Packet-only distant terrain for Bedrock clients with the six terrain models.
mod cache;
mod region;
mod rotation;
mod surface;
mod view;
mod warm;

pub(crate) use cache::DistantTerrainCache;
pub use cache::{
    CachedTerrainDetail, CachedTerrainMaterial, CachedTerrainSnapshot, CachedTerrainSurface,
};

pub use warm::TerrainWarmError;
pub(crate) use warm::warm_world;

use self::{
    region::{Atlas, Grid, Region},
    rotation::{REGION_LIMIT, Rotation},
    surface::{MATERIALS, Summary, Surface, summarize},
    view::{Tile, View},
};
use super::BedrockClient;
use crate::{
    entity::{EntityBase, player::Player},
    net::ClientPlatform,
    server::Server,
    world::chunker::{bedrock_view_is_current, get_view_distance},
};
use bytes::Bytes;
use sculith_protocol::{
    bedrock::client::{
        CAddActor, CMoveActorAbsolute, CRemoveActor, MetadataValue, SyncedActorDataList,
        entity_data_key,
    },
    codec::{var_long::VarLong, var_ulong::VarULong},
};
use sculith_util::math::{vector2::Vector2, vector3::Vector3};
use sculith_world::{
    chunk::{
        ChunkData,
        io::{converter::RegionFormat, file_manager::LevelFileIO},
    },
    level::Level,
};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    io,
    sync::{Arc, Weak, atomic::Ordering, mpsc},
    thread,
    time::{Duration, Instant},
};

pub struct DistantTerrain {
    server: Weak<Server>,
    stop: mpsc::Sender<()>,
    thread: thread::JoinHandle<()>,
}

impl DistantTerrain {
    pub(crate) fn enabled(server: &Server) -> bool {
        let config = &server.advanced_config;
        config.networking.bedrock.enabled
            && config
                .resource_pack
                .shared
                .as_ref()
                .is_some_and(|p| p.required)
            && server.shared_resources.as_ref().is_some_and(|pack| {
                MATERIALS.iter().all(|name| {
                    let id = format!("sculith:lod_{name}");
                    pack.model(&id).is_some_and(|entry| entry.bedrock == id)
                })
            })
    }

    pub fn start(server: &Arc<Server>) -> io::Result<Option<Self>> {
        if !Self::enabled(server) {
            return Ok(None);
        }
        let server = Arc::downgrade(server);
        let worker_server = server.clone();
        let (stop, receiver) = mpsc::channel();
        let thread = thread::Builder::new()
            .name("Sculith distant terrain".into())
            .spawn(move || {
                let mut terrain = HashMap::new();
                let mut shown = HashMap::new();
                while receiver.recv_timeout(Duration::from_millis(200))
                    == Err(mpsc::RecvTimeoutError::Timeout)
                {
                    let Some(server) = worker_server.upgrade() else {
                        break;
                    };
                    update(&server, &mut terrain, &mut shown);
                }
            })?;
        tracing::info!("Enabled packet-only Bedrock distant terrain");
        Ok(Some(Self {
            server,
            stop,
            thread,
        }))
    }

    pub fn stop(self) {
        let _ = self.stop.send(());
        if self.thread.join().is_err() {
            tracing::error!("Distant terrain worker exited unexpectedly");
        }
        if let Some(server) = self.server.upgrade() {
            server.distant_terrain_cache.publish(HashMap::new());
        }
    }
}

const LIVE_SAMPLES: usize = 12;

#[derive(Default)]
struct Survey {
    regions: BTreeMap<Grid, Region>,
    live: HashMap<Grid, (Weak<ChunkData>, u64, Summary)>,
    check_files: Option<Instant>,
    scan_cursor: usize,
    live_cursor: Option<Grid>,
    rotation: Rotation,
}

impl Survey {
    fn collect(&mut self, level: &Level, views: &HashSet<View>, generate: bool) -> Atlas {
        let mut wanted = HashMap::<Grid, i32>::new();
        for p in views {
            for (coord, d) in p.regions() {
                wanted
                    .entry(coord)
                    .and_modify(|old| *old = (*old).min(d))
                    .or_insert(d);
            }
        }
        let region_of = |(x, z): Grid| (x.div_euclid(32), z.div_euclid(32));
        // Reuse live samples on the next turn without retaining another region
        // reader. Only the selected regions contribute rows to the shared atlas.
        self.live.retain(|&p, _| wanted.contains_key(&region_of(p)));
        let check_files = generate
            && self
                .check_files
                .is_none_or(|t| t.elapsed() >= Duration::from_secs(2));
        let wanted = self.rotation.select(wanted.into_iter().collect(), |coord| {
            self.regions
                .get(&coord)
                .is_some_and(|r| !check_files || r.needs_turn())
        });
        let keep: HashSet<_> = wanted.iter().map(|&(c, _)| c).collect();
        self.regions.retain(|k, _| keep.contains(k));
        if generate {
            self.read_saved(level, &wanted, check_files);
            if self.live.len() > REGION_LIMIT * 1024 - LIVE_SAMPLES {
                self.live.retain(|&p, _| keep.contains(&region_of(p)));
            }
            self.sample_loaded(level, &keep, views);
        }
        let mut rows = Atlas::new();
        for r in self.regions.values() {
            r.add_rows(&mut rows);
        }
        self.live.retain(|coord, (owner, _, _)| {
            owner.strong_count() > 0
                || self
                    .regions
                    .get(&(coord.0.div_euclid(32), coord.1.div_euclid(32)))
                    .is_some_and(Region::pending)
        });
        rows.extend(
            self.live
                .iter()
                .filter_map(|(&p, (_, _, s))| keep.contains(&region_of(p)).then_some((p, *s))),
        );
        rows
    }

    fn unavailable(&self, tile: Tile, rows: &Atlas, level: &Level) -> bool {
        // All footprints are aligned within one 32x32-chunk region.
        let key = (tile.x.div_euclid(512), tile.z.div_euclid(512));
        let Some(region) = self.regions.get(&key) else {
            return true;
        };
        let mut pending = region.pending();
        for (x, z) in tile.columns() {
            if rows.contains_key(&(x, z)) {
                return false;
            }
            pending = pending || level.loaded_chunks.get(&Vector2::new(x, z)).is_some();
        }
        pending
    }

    fn read_saved(&mut self, level: &Level, wanted: &[(Grid, i32)], check_files: bool) {
        let kind = match level.chunk_saver.as_ref() {
            LevelFileIO::Anvil(_) => RegionFormat::Anvil,
            LevelFileIO::Linear(_) => RegionFormat::Linear,
            LevelFileIO::Pump(_) => RegionFormat::Pump,
        };
        for &(k, _) in wanted {
            match self.regions.entry(k) {
                std::collections::btree_map::Entry::Vacant(slot) => slot
                    .insert(Region::new(&level.level_folder, level.seed.0, kind, k))
                    .refresh(),
                std::collections::btree_map::Entry::Occupied(mut slot) if check_files => {
                    slot.get_mut().refresh();
                }
                std::collections::btree_map::Entry::Occupied(_) => {}
            }
        }
        if check_files {
            self.check_files = Some(Instant::now());
        }
        let mut pending: Vec<_> = self.regions.values_mut().filter(|r| r.pending()).collect();
        let start = Instant::now();
        for _ in 0..12 {
            if pending.is_empty() || start.elapsed() >= Duration::from_millis(8) {
                break;
            }
            let index = self.scan_cursor % pending.len();
            self.scan_cursor = self.scan_cursor.wrapping_add(1);
            pending[index].step();
            if !pending[index].pending() {
                pending.swap_remove(index);
            }
        }
    }

    // A permanently dirty edit site must not monopolize every sample. Give
    // the first slot to the next coordinate even when the time cap cuts the
    // pass short, then keep the existing changed-first, nearest-first order.
    fn select_live(&mut self, dirty: &mut Vec<(bool, i32, Grid)>) {
        let Some((index, &(_, _, next))) = dirty
            .iter()
            .enumerate()
            .min_by_key(|(_, row)| (self.live_cursor.is_some_and(|last| row.2 <= last), row.2))
        else {
            return;
        };
        self.live_cursor = Some(next);
        dirty.swap(0, index);
        if dirty.len() > LIVE_SAMPLES {
            dirty[1..].select_nth_unstable(LIVE_SAMPLES - 1);
            dirty.truncate(LIVE_SAMPLES);
        }
        dirty[1..].sort_unstable();
    }

    fn sample_loaded(&mut self, level: &Level, keep: &HashSet<Grid>, views: &HashSet<View>) {
        // Only sample chunks the game already loaded. Never acquire a ticket for LOD.
        let mut dirty = level.loaded_chunks.filter_map(|pos, chunk| {
            let (x, z) = (pos.x, pos.y);
            if !keep.contains(&(x.div_euclid(32), z.div_euclid(32))) {
                return None;
            }
            let rev = chunk.section.terrain_revision().0;
            let old = self.live.get(&(x, z));
            old.is_none_or(|(c, r, _)| *r != rev || c.as_ptr() != Arc::as_ptr(chunk))
                .then(|| {
                    let distance = views
                        .iter()
                        .map(|v| (x - v.center.0).abs().max((z - v.center.1).abs()))
                        .min()
                        .unwrap_or_default();
                    (old.is_none(), distance, (x, z))
                })
        });
        self.select_live(&mut dirty);
        let start = Instant::now();
        for (_, _, coord) in dirty {
            if start.elapsed() >= Duration::from_millis(6) {
                break;
            }
            let Some(chunk) = level
                .loaded_chunks
                .get(&Vector2::new(coord.0, coord.1))
                .map(|c| c.clone())
            else {
                continue;
            };
            let rev = chunk.section.terrain_revision().0;
            let summary = summarize(&chunk);
            if chunk.section.terrain_revision().0 == rev {
                self.live
                    .insert(coord, (Arc::downgrade(&chunk), rev, summary));
            }
        }
    }
}

#[derive(Clone, Copy, Hash, PartialEq, Eq)]
enum Action {
    Add(Surface),
    Move(i32),
    Remove,
}

fn packet(client: &BedrockClient, tile: Tile, action: Action) -> io::Result<Bytes> {
    let id = tile.actor();
    let pos = |y: i32| {
        Vector3::new(
            (tile.x + i32::from(tile.width) / 2) as f32,
            y as f32,
            (tile.z + i32::from(tile.width) / 2) as f32,
        )
    };
    match action {
        Action::Remove => client.serialize_packet(&CRemoveActor::new(VarLong(id as i64))),
        Action::Move(y) => client.serialize_packet(&CMoveActorAbsolute {
            actor_runtime_id: VarULong(id),
            header: CMoveActorAbsolute::FLAG_TELEPORT,
            position: pos(y),
            rotation_x: 0,
            rotation_y: sculith_util::math::pack_degrees(tile.yaw()),
            rotation_y_head: sculith_util::math::pack_degrees(tile.yaw()),
        }),
        Action::Add(s) => {
            let mut data = SyncedActorDataList::new();
            data.0.insert(
                entity_data_key::SCALE,
                MetadataValue::Float(f32::from(tile.width)),
            );
            data.0
                .insert(entity_data_key::WIDTH, MetadataValue::Float(0.0));
            data.0
                .insert(entity_data_key::HEIGHT, MetadataValue::Float(0.0));
            client.serialize_packet(&CAddActor {
                target_actor_id: VarLong(id as i64),
                target_runtime_id: VarULong(id),
                actor_type: format!("sculith:lod_{}", MATERIALS[usize::from(s.material)]),
                position: pos(s.y),
                velocity: Vector3::default(),
                rotation: Vector2::new(0.0, tile.yaw()),
                y_body_rotation: tile.yaw(),
                y_head_rotation: tile.yaw(),
                attributes_list: Vec::new(),
                actor_data: data,
                synced_properties: sculith_protocol::bedrock::client::PropertySyncData::default(),
                actor_links: Vec::new(),
                passenger_of_block: None,
            })
        }
    }
}

fn replaces_tile(frame: &Bytes, tile: Tile, action: Action) -> bool {
    use sculith_protocol::{codec::var_uint::VarUInt, packet::Packet, serial::PacketRead};

    let mut data = frame.as_ref();
    let Ok(id) = VarUInt::read(&mut data) else {
        return false;
    };
    let actor = tile.actor();
    match action {
        Action::Add(_) => {
            id.0 == CAddActor::PACKET_ID as u32
                && VarLong::read(&mut data).is_ok_and(|key| key.0 == actor as i64)
                && VarULong::read(&mut data).is_ok_and(|key| key.0 == actor)
        }
        Action::Move(_) => {
            id.0 == CMoveActorAbsolute::PACKET_ID as u32
                && VarULong::read(&mut data).is_ok_and(|key| key.0 == actor)
        }
        Action::Remove => {
            id.0 == CRemoveActor::PACKET_ID as u32
                && VarLong::read(&mut data).is_ok_and(|key| key.0 == actor as i64)
        }
    }
}

type Tiles = BTreeMap<Tile, Surface>;
#[derive(Default)]
struct Presented {
    client: Weak<BedrockClient>,
    epoch: u32,
    tiles: BTreeMap<Tile, (u32, Surface)>,
    focus: Option<Grid>,
}

impl Presented {
    /// Reuse only actors already delivered on this stream. Never invent rows
    /// for the public atlas, or overlap new terrain with an older coarse tile.
    fn retain_deferred(
        &self,
        epoch: u32,
        view: View,
        wanted: &Tiles,
        unavailable: impl Fn(Tile) -> bool,
    ) -> Option<Tiles> {
        let mut keep = Vec::new();
        for (&tile, &(shown, surface)) in &self.tiles {
            if shown == epoch
                && !wanted.contains_key(&tile)
                && view.can_retain(tile)
                && unavailable(tile)
                && !wanted.keys().any(|&new| tile.overlaps(new))
            {
                keep.push((tile, surface));
            }
        }
        if keep.is_empty() {
            return None;
        }
        keep.extend(wanted.iter().map(|(&tile, &surface)| (tile, surface)));
        Some(view.limit_tiles(keep))
    }

    fn sync(
        &mut self,
        player: &Player,
        client: &BedrockClient,
        epoch: u32,
        view: View,
        wanted: &Tiles,
        frames: &mut HashMap<(Tile, Action), Bytes>,
    ) {
        let published = view.chunk_view();
        let current = || {
            !client.is_closed()
                && client.chunk_view_published()
                && player.chunk_send_epoch.load(Ordering::Relaxed) == epoch
                && player.watched_section.load() == published
        };
        if !current() {
            return;
        }
        self.focus = Some(view.focus);
        let mut actions = Vec::new();
        for (&k, &(shown_epoch, old)) in &self.tiles {
            if shown_epoch != epoch || wanted.get(&k).is_none_or(|s| s.material != old.material) {
                actions.push((k, Action::Remove));
            }
        }
        for (&k, &s) in wanted {
            match self
                .tiles
                .get(&k)
                .filter(|(shown_epoch, old)| *shown_epoch == epoch && old.material == s.material)
            {
                Some((_, old)) if old.y == s.y => {}
                Some(_) => actions.push((k, Action::Move(s.y))),
                None => actions.push((k, Action::Add(s))),
            }
        }
        if actions.is_empty() {
            self.epoch = epoch;
            return;
        }
        let mut translated = Vec::with_capacity(actions.len());
        for (k, a) in actions {
            if !current() {
                return;
            }
            let buf = match frames.entry((k, a)) {
                std::collections::hash_map::Entry::Occupied(slot) => slot.into_mut(),
                std::collections::hash_map::Entry::Vacant(slot) => match packet(client, k, a) {
                    Ok(b) => slot.insert(b),
                    Err(error) => {
                        tracing::debug!(%error,"Could not encode distant terrain");
                        return;
                    }
                },
            };
            let packets = client.translate_outgoing(buf.clone(), true);
            let delivered =
                packets.0.is_some() || packets.1.iter().any(|frame| replaces_tile(frame, k, a));
            translated.push((k, a, delivered, packets));
        }
        let _guard = player
            .chunk_sender
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !current() {
            return;
        }
        for (tile, action, delivered, packets) in translated {
            // A rejected removal still owns its actor ID and one budget slot.
            if matches!(action, Action::Add(_))
                && (self.tiles.contains_key(&tile) || self.tiles.len() >= view.budget)
            {
                continue;
            }
            if !client.queue_play_translation(packets) {
                return;
            }
            if !delivered {
                continue;
            }
            match action {
                Action::Remove => {
                    self.tiles.remove(&tile);
                }
                Action::Move(y) => {
                    if let Some((_, surface)) = self.tiles.get_mut(&tile) {
                        surface.y = y;
                    }
                }
                Action::Add(surface) => {
                    self.tiles.insert(tile, (epoch, surface));
                }
            }
        }
        self.epoch = epoch;
    }
}

fn update(
    server: &Server,
    terrain: &mut HashMap<uuid::Uuid, Survey>,
    shown: &mut HashMap<u64, Presented>,
) {
    let mut active = HashSet::new();
    let mut published = HashMap::new();
    let mut frames = HashMap::new();
    let ticks = server.tick_count.load(Ordering::Relaxed);
    let last_tick = ticks.checked_sub(1).map_or(0, |n| {
        server.get_tick_times_nanos_copy()[n.rem_euclid(100) as usize]
    });
    let generate = last_tick < 50_000_000 && server.get_mspt() < 45.0;
    for world in server.worlds.load().iter() {
        let mut clients = Vec::new();
        let mut views = HashSet::new();
        let players = world.players.load();
        for player in players.iter() {
            let ClientPlatform::Bedrock(client) = player.client.as_ref() else {
                continue;
            };
            if client.is_closed()
                || !player.bedrock_spawned.load(Ordering::Acquire)
                || !client.is_current_protocol()
                || !client.chunk_view_published()
            {
                continue;
            }
            let epoch = player.chunk_send_epoch.load(Ordering::Relaxed);
            if !Arc::ptr_eq(world, &player.world()) {
                continue;
            }
            let chunks = player.watched_section.load();
            if !bedrock_view_is_current(player, chunks) {
                continue;
            }
            let memory = client.client_data.load();
            let budget = match memory.as_ref().as_ref().map(|d| d.memory_tier) {
                Some(0 | 1) => 12,
                Some(2) => 20,
                _ => 32,
            };
            let previous = shown
                .get(&client.id)
                .filter(|old| old.epoch == epoch)
                .and_then(|old| old.focus);
            let pos = player.get_entity().block_pos.load().0;
            let view = View::from_chunk_view(chunks, get_view_distance(player), budget)
                .at_block(pos.x, pos.z, previous);
            views.insert(view);
            clients.push((player, client, epoch, view));
        }
        if clients.is_empty() {
            continue;
        }
        active.insert(world.uuid);
        let survey = terrain.entry(world.uuid).or_default();
        let rows = survey.collect(&world.level, &views, generate);
        let selected: HashMap<_, _> = views.into_iter().map(|v| (v, v.select(&rows))).collect();
        for (player, client, epoch, v) in clients {
            let state = shown.entry(client.id).or_insert_with(|| Presented {
                client: Arc::downgrade(client),
                ..Presented::default()
            });
            let wanted = &selected[&v];
            let retained = if survey.rotation.used() {
                state.retain_deferred(epoch, v, wanted, |tile| {
                    survey.unavailable(tile, &rows, &world.level)
                })
            } else {
                None
            };
            state.sync(
                player,
                client,
                epoch,
                v,
                retained.as_ref().unwrap_or(wanted),
                &mut frames,
            );
        }
        if !rows.is_empty() {
            published.insert(world.uuid, CachedTerrainSnapshot::from_atlas(rows));
        }
    }
    server.distant_terrain_cache.publish(published);
    terrain.retain(|w, _| active.contains(w));
    shown.retain(|_, state| state.client.upgrade().is_some_and(|c| !c.is_closed()));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plugin::{BoxFuture, EventHandler, EventPriority, server::packet::PacketSentEvent};
    use sculith_protocol::packet::Packet;
    use sculith_world::cylindrical_chunk_iterator::Cylindrical;
    use std::{num::NonZeroU8, sync::atomic::AtomicI32};

    struct CancelOnce(AtomicI32);

    impl EventHandler<PacketSentEvent> for CancelOnce {
        fn handle_blocking<'a>(
            &'a self,
            _: &'a Arc<Server>,
            event: &'a mut PacketSentEvent,
        ) -> BoxFuture<'a, ()> {
            Box::pin(async move {
                if self
                    .0
                    .compare_exchange(event.packet_id, -1, Ordering::Relaxed, Ordering::Relaxed)
                    .is_ok()
                {
                    event.cancelled = true;
                    event.extra_packets.push((1, Bytes::from_static(b"notice")));
                }
            })
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cancelled_tile_actions_keep_the_last_delivered_actor()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        let (server, world, player, client) = super::super::play_input_session(&root).await;
        client.set_player(player.clone());
        let mut receiver = client
            .outgoing_packet_queue_recv
            .lock()
            .await
            .take()
            .ok_or("missing queue")?;
        let filter = Arc::new(CancelOnce(AtomicI32::new(CAddActor::PACKET_ID)));
        server.plugin_manager.register::<PacketSentEvent, _>(
            filter.clone(),
            EventPriority::Normal,
            true,
        );
        let radius = NonZeroU8::new(2).ok_or("invalid radius")?;
        let published = Cylindrical::new(Vector2::new(0, 0), radius);
        player.watched_section.store(published);
        client.publish_chunk_view(client.begin_chunk_view());
        let view = View::from_chunk_view(published, radius, 12);
        let tile = Tile {
            x: 160,
            z: 0,
            width: 16,
        };
        let mut state = Presented::default();
        let mut show = |y| {
            let epoch = player.chunk_send_epoch.load(Ordering::Relaxed);
            state.sync(
                &player,
                &client,
                epoch,
                view,
                &Tiles::from([(tile, Surface { y, material: 1 })]),
                &mut HashMap::new(),
            );
            let mut frames = Vec::new();
            while let Ok(packet) = receiver.try_recv() {
                if let Some((id, _)) = super::super::split_raw_packet(&packet.data) {
                    frames.push(i32::from(id));
                }
            }
            frames
        };
        assert_eq!(show(40), [1]);
        assert_eq!(show(41), [CAddActor::PACKET_ID]);
        filter
            .0
            .store(CMoveActorAbsolute::PACKET_ID, Ordering::Relaxed);
        assert_eq!(show(42), [1]);
        assert_eq!(show(42), [CMoveActorAbsolute::PACKET_ID]);
        filter.0.store(CRemoveActor::PACKET_ID, Ordering::Relaxed);
        player.chunk_send_epoch.fetch_add(1, Ordering::Relaxed);
        assert_eq!(show(42), [1]);
        assert_eq!(show(42), [CRemoveActor::PACKET_ID, CAddActor::PACKET_ID]);
        assert!(show(42).is_empty());
        client.clear_player();
        world.players.store(Arc::default());
        client.close().await;
        world.level.shutdown().await;
        Ok(())
    }
}

#[cfg(test)]
mod rotation_tests;
