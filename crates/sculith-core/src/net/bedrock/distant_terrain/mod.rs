//! Packet-only distant terrain for Bedrock clients with the six terrain models.
mod cache;
mod optional_budget;
mod prefetch;
mod region;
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
    optional_budget::{OptionalBudget, SurveyPass, TickSample, timing_headroom},
    region::{Atlas, Grid, Region},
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
    collections::{BTreeMap, BinaryHeap, HashMap, HashSet},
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
        config.extensions.bedrock_distant_terrain
            && config.networking.bedrock.enabled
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
        let speculative = server.advanced_config.extensions.allows_terrain_prefetch();
        let server = Arc::downgrade(server);
        let worker_server = server.clone();
        let (stop, receiver) = mpsc::channel();
        let thread = thread::Builder::new()
            .name("Sculith distant terrain".into())
            .spawn(move || {
                let mut terrain = HashMap::new();
                let mut shown = HashMap::new();
                let mut optional = OptionalBudget::default();
                let mut prefetch = speculative.then(SummaryPrefetch::default);
                let mut world_cursor = 0;
                while receiver.recv_timeout(Duration::from_millis(200))
                    == Err(mpsc::RecvTimeoutError::Timeout)
                {
                    let Some(server) = worker_server.upgrade() else {
                        break;
                    };
                    let mut budget = optional.observe(tick_sample(&server));
                    update(
                        &server,
                        &mut terrain,
                        &mut shown,
                        &mut budget,
                        world_cursor,
                        prefetch.as_mut(),
                    );
                    world_cursor = world_cursor.wrapping_add(1);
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

#[derive(Default)]
struct SummaryPrefetch {
    previous: Option<(uuid::Uuid, u64, View)>,
    last_attempt: Option<Instant>,
    warm: Option<(uuid::Uuid, Grid, Instant, Region)>,
}

impl SummaryPrefetch {
    fn observe(
        &mut self,
        current: Option<(uuid::Uuid, u64, View, &Level)>,
        budget: &mut SurveyPass,
    ) {
        let now = Instant::now();
        if self
            .warm
            .as_ref()
            .is_some_and(|entry| now.duration_since(entry.2) > Duration::from_secs(4))
        {
            self.warm = None;
        }
        let previous = self.previous.take();
        let Some((world, viewer, view, level)) = current else {
            return;
        };
        self.previous = Some((world, viewer, view));
        let Some((old_world, old_viewer, old_view)) = previous else {
            return;
        };
        if !budget.allows_prefetch()
            || self.warm.is_some()
            || world != old_world
            || viewer != old_viewer
            || view.radius != old_view.radius
            || self
                .last_attempt
                .is_some_and(|t| now.duration_since(t) < Duration::from_secs(2))
        {
            return;
        }
        let Some(coord) = prefetch::forward_region(old_view.center, view.center, view.radius.get())
        else {
            return;
        };
        if !budget.take_refresh() {
            return;
        }
        self.last_attempt = Some(now);
        let format = match level.chunk_saver.as_ref() {
            LevelFileIO::Anvil(_) => RegionFormat::Anvil,
            LevelFileIO::Linear(_) => RegionFormat::Linear,
            LevelFileIO::Pump(_) => RegionFormat::Pump,
        };
        let mut region = Region::new(&level.level_folder, level.seed.0, format, coord);
        if region.prefetch_existing() {
            self.warm = Some((world, coord, now, region));
        }
    }

    fn take_demand(&mut self, world: uuid::Uuid, coord: Grid) -> Option<Region> {
        if !self
            .warm
            .as_ref()
            .is_some_and(|item| item.0 == world && item.1 == coord)
        {
            return None;
        }
        let (_, _, when, region) = self.warm.take()?;
        (when.elapsed() <= Duration::from_secs(4) && region.prefetch_is_current()).then_some(region)
    }
}

struct SurveyRegion {
    region: Region,
    checked_at: Instant,
}

#[derive(Default)]
struct Survey {
    regions: BTreeMap<Grid, SurveyRegion>,
    live: HashMap<Grid, (Weak<ChunkData>, u64, Summary)>,
    scan_cursor: usize,
}

impl Survey {
    fn collect(
        &mut self,
        level: &Level,
        views: &HashSet<View>,
        budget: &mut SurveyPass,
        world: uuid::Uuid,
        prefetch: Option<&mut SummaryPrefetch>,
    ) -> Atlas {
        let mut wanted = HashMap::<Grid, i32>::new();
        for p in views {
            for (coord, d) in p.regions() {
                wanted
                    .entry(coord)
                    .and_modify(|old| *old = (*old).min(d))
                    .or_insert(d);
            }
        }
        let mut wanted: Vec<_> = wanted.into_iter().collect();
        wanted.sort_unstable_by_key(|&(coord, d)| (d, coord));
        wanted.truncate(32);
        let keep: HashSet<_> = wanted.iter().map(|&(c, _)| c).collect();
        self.regions.retain(|k, _| keep.contains(k));
        self.live
            .retain(|&(x, z), _| keep.contains(&(x.div_euclid(32), z.div_euclid(32))));
        if budget.can_check_saved() {
            self.read_saved(level, &wanted, budget, world, prefetch);
        }
        if budget.summary_slots() != 0 {
            self.sample_loaded(level, &keep, views, budget);
        }
        let mut rows = Atlas::new();
        for r in self.regions.values() {
            r.region.add_rows(&mut rows);
        }
        self.live.retain(|coord, (owner, _, _)| {
            owner.strong_count() > 0
                || self
                    .regions
                    .get(&(coord.0.div_euclid(32), coord.1.div_euclid(32)))
                    .is_some_and(|region| region.region.pending())
        });
        rows.extend(self.live.iter().map(|(&p, (_, _, s))| (p, *s)));
        rows
    }

    fn read_saved(
        &mut self,
        level: &Level,
        wanted: &[(Grid, i32)],
        budget: &mut SurveyPass,
        world: uuid::Uuid,
        mut prefetch: Option<&mut SummaryPrefetch>,
    ) {
        let kind = match level.chunk_saver.as_ref() {
            LevelFileIO::Anvil(_) => RegionFormat::Anvil,
            LevelFileIO::Linear(_) => RegionFormat::Linear,
            LevelFileIO::Pump(_) => RegionFormat::Pump,
        };
        let start = Instant::now();
        for &(coord, _) in wanted {
            if self.regions.get(&coord).is_some_and(|entry| {
                start.saturating_duration_since(entry.checked_at) < Duration::from_secs(2)
            }) {
                continue;
            }
            if start.elapsed() >= Duration::from_millis(4) || !budget.take_refresh() {
                break;
            }
            if !self.regions.contains_key(&coord)
                && let Some(region) = prefetch
                    .as_deref_mut()
                    .and_then(|cache| cache.take_demand(world, coord))
            {
                self.regions.insert(
                    coord,
                    SurveyRegion {
                        region,
                        checked_at: Instant::now(),
                    },
                );
                continue;
            }
            let entry = self.regions.entry(coord).or_insert_with(|| SurveyRegion {
                region: Region::new(&level.level_folder, level.seed.0, kind, coord),
                checked_at: start,
            });
            entry.region.refresh();
            entry.checked_at = Instant::now();
        }
        let mut pending: Vec<_> = self
            .regions
            .values_mut()
            .map(|entry| &mut entry.region)
            .filter(|region| region.pending())
            .collect();
        let start = Instant::now();
        while !pending.is_empty()
            && start.elapsed() < Duration::from_millis(8)
            && budget.take_decode()
        {
            let index = self.scan_cursor % pending.len();
            self.scan_cursor = self.scan_cursor.wrapping_add(1);
            pending[index].step();
            if !pending[index].pending() {
                pending.swap_remove(index);
            }
        }
    }

    fn sample_loaded(
        &mut self,
        level: &Level,
        keep: &HashSet<Grid>,
        views: &HashSet<View>,
        budget: &mut SurveyPass,
    ) {
        // Only sample chunks the game already loaded. Never acquire a ticket for LOD.
        let slots = budget.summary_slots();
        let mut dirty = BinaryHeap::with_capacity(slots);
        for entry in level.loaded_chunks.iter() {
            let (x, z) = (entry.key().x, entry.key().y);
            if !keep.contains(&(x.div_euclid(32), z.div_euclid(32))) {
                continue;
            }
            let chunk = entry.value();
            let rev = chunk.section.terrain_revision().0;
            let old = self.live.get(&(x, z));
            if old.is_none_or(|(c, r, _)| *r != rev || c.as_ptr() != Arc::as_ptr(chunk)) {
                let distance = views
                    .iter()
                    .map(|v| (x - v.center.0).abs().max((z - v.center.1).abs()))
                    .min()
                    .unwrap_or_default();
                let candidate = (old.is_none(), distance, (x, z));
                if dirty.len() < slots {
                    dirty.push(candidate);
                } else if dirty.peek().is_some_and(|farthest| candidate < *farthest)
                    && let Some(mut farthest) = dirty.peek_mut()
                {
                    *farthest = candidate;
                }
            }
        }
        let start = Instant::now();
        for (_, _, coord) in dirty.into_sorted_vec() {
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
            if !budget.take_summary() {
                break;
            }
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

type Tiles = BTreeMap<Tile, Surface>;
#[derive(Default)]
struct Presented {
    client: Weak<BedrockClient>,
    epoch: u32,
    tiles: Tiles,
    focus: Option<Grid>,
}

impl Presented {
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
        for (&k, &old) in &self.tiles {
            if self.epoch != epoch || wanted.get(&k).is_none_or(|s| s.material != old.material) {
                actions.push((k, Action::Remove));
            }
        }
        for (&k, &s) in wanted {
            match self
                .tiles
                .get(&k)
                .filter(|old| self.epoch == epoch && old.material == s.material)
            {
                Some(old) if old.y == s.y => {}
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
            translated.push(client.translate_outgoing(buf.clone(), true));
        }
        let _guard = player
            .chunk_sender
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !current() {
            return;
        }
        for (packet, extras) in translated {
            let ok = match packet {
                Some(p) => client.queue_translated_packet(p, extras),
                None => client.queue_extra_packets(extras),
            };
            if !ok {
                return;
            }
        }
        self.epoch = epoch;
        self.tiles.clone_from(wanted);
    }
}

fn tick_sample(server: &Server) -> TickSample {
    let completed = u32::try_from(server.tick_count.load(Ordering::Relaxed)).unwrap_or_default();
    let times = server.get_tick_times_nanos_copy();
    let after = u32::try_from(server.tick_count.load(Ordering::Relaxed)).unwrap_or_default();
    let (average_ns, peak_ns) = timing_headroom(completed, after, &times).unwrap_or_default();
    TickSample {
        completed,
        average_ns,
        peak_ns,
        period_ns: server.tick_rate_manager.nanoseconds_per_tick(),
        sprinting: server.tick_rate_manager.is_sprinting(),
    }
}

fn update(
    server: &Server,
    terrain: &mut HashMap<uuid::Uuid, Survey>,
    shown: &mut HashMap<u64, Presented>,
    budget: &mut SurveyPass,
    world_cursor: usize,
    mut prefetch: Option<&mut SummaryPrefetch>,
) {
    let mut active = HashSet::new();
    let mut published = HashMap::new();
    let mut frames = HashMap::new();
    let mut next_prefetch = None;
    let worlds = server.worlds.load();
    let offset = world_cursor.checked_rem(worlds.len()).unwrap_or_default();
    // A world at the beginning of the snapshot cannot consume first dibs
    // on the shared optional budget every time.
    for world in worlds.iter().cycle().skip(offset).take(worlds.len()) {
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
        if prefetch.is_some()
            && next_prefetch.is_none()
            && let [(_, client, _, view)] = clients.as_slice()
        {
            next_prefetch = Some((world.uuid, client.id, *view, world.level.as_ref()));
        }
        active.insert(world.uuid);
        let rows = terrain.entry(world.uuid).or_default().collect(
            &world.level,
            &views,
            budget,
            world.uuid,
            prefetch.as_deref_mut(),
        );
        let selected: HashMap<_, _> = views.into_iter().map(|v| (v, v.select(&rows))).collect();
        for (player, client, epoch, v) in clients {
            shown
                .entry(client.id)
                .or_insert_with(|| Presented {
                    client: Arc::downgrade(client),
                    ..Presented::default()
                })
                .sync(player, client, epoch, v, &selected[&v], &mut frames);
        }
        if !rows.is_empty() {
            published.insert(world.uuid, CachedTerrainSnapshot::from_atlas(rows));
        }
    }
    server.distant_terrain_cache.publish(published);
    if let Some(cache) = prefetch {
        cache.observe(next_prefetch, budget);
    }
    terrain.retain(|w, _| active.contains(w));
    shown.retain(|_, state| state.client.upgrade().is_some_and(|c| !c.is_closed()));
}
