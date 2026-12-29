use crate::block::PathComputationType;
use crate::entity::EntityBase;
use crate::entity::mob::spawn::{EntitySpawnReason, SpawnGroupData, finalize_spawn};
use crate::entity::player::Player;
use crate::entity::r#type::{check_spawn_rules, from_type};
use crate::plugin::api::events::entity::creature_spawn::CreatureSpawnReason;
use crate::server::Server;
use crate::world::{World, chunker};
use rand::{RngExt, rng};
use rustc_hash::FxHashMap;
use sculith_data::biome::Spawner;
use sculith_data::chunk::Biome;
use sculith_data::dimension::Dimension;
use sculith_data::entity::{EntityType, MobCategory, SpawnLocation};
use sculith_data::tag::Block::MINECRAFT_PREVENT_MOB_SPAWNING_INSIDE;
use sculith_data::tag::Fluid::{MINECRAFT_LAVA, MINECRAFT_WATER};
use sculith_data::tag::Taggable;
use sculith_data::tag::WorldgenBiome::MINECRAFT_REDUCE_WATER_AMBIENT_SPAWNS;
use sculith_data::{Block, BlockDirection, BlockState, SpawnFloorPredicate};
use sculith_util::GameMode;
use sculith_util::arc_cell::ArcCell;
use sculith_util::math::get_section_cord;
use sculith_util::math::position::BlockPos;
use sculith_util::math::vector2::Vector2;
use sculith_util::math::vector3::Vector3;
use sculith_util::random::xoroshiro128::Xoroshiro;
use sculith_util::random::{RandomImpl, get_seed};
use sculith_util::shard_map::ShardMap;
use sculith_world::chunk::{ChunkData, ChunkHeightmapType, structure_spawners};
use sculith_world::generation::proto_chunk::GenerationCache;
use std::fmt;
use std::sync::atomic::{AtomicI32, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use uuid::Uuid;

const MAGIC_NUMBER: i32 = 17 * 17;

pub(crate) const SPAWN_DISTANCE_CHUNK: u8 = 8;

pub struct MobCounts([AtomicI32; 8]);

impl Default for MobCounts {
    fn default() -> Self {
        Self(std::array::from_fn(|_| AtomicI32::new(0)))
    }
}

impl fmt::Debug for MobCounts {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_list()
            .entries(self.0.iter().map(|a| a.load(Relaxed)))
            .finish()
    }
}

impl Clone for MobCounts {
    fn clone(&self) -> Self {
        Self(std::array::from_fn(|i| {
            AtomicI32::new(self.0[i].load(Relaxed))
        }))
    }
}

impl MobCounts {
    #[inline]
    pub fn add(&self, category: &'static MobCategory) {
        self.0[category.id].fetch_add(1, Relaxed);
    }

    #[inline]
    pub fn remove(&self, category: &'static MobCategory) {
        self.0[category.id].fetch_sub(1, Relaxed);
    }

    #[inline]
    pub fn can_spawn(&self, category: &'static MobCategory) -> bool {
        self.0[category.id].load(Relaxed) < category.max
    }
}

#[derive(Clone, Copy)]
struct ActiveSpawnPlayer {
    entity_id: i32,
    spectator: bool,
    pos: Vector3<f64>,
    simulation_distance: u8,
}

#[derive(Clone, Copy)]
enum PlayerRange {
    Nearby,
    SpawnCandidate,
    MonsterCap,
}

impl ActiveSpawnPlayer {
    fn snapshot(player: &Player, server: Option<&Server>) -> Self {
        Self {
            entity_id: player.entity_id(),
            spectator: player.gamemode.load() == GameMode::Spectator,
            pos: player.position(),
            simulation_distance: server.map_or(SPAWN_DISTANCE_CHUNK, |server| {
                chunker::simulation_distance(player, &server.advanced_config)
            }),
        }
    }

    fn in_range(self, chunk: Vector2<i32>, range: PlayerRange) -> bool {
        // The full pack charges a monster to everyone ticking its column,
        // even in the corners beyond the circular spawn radius.
        if !matches!(range, PlayerRange::MonsterCap)
            && (self.spectator || LocalMobCapCalculator::calc_distance(chunk, &self.pos) >= 16384.0)
        {
            return false;
        }
        if matches!(range, PlayerRange::Nearby) {
            return true;
        }
        let center = BlockPos::floored_v(self.pos).chunk_position();
        let radius = u32::from(self.simulation_distance);
        center.x.abs_diff(chunk.x) <= radius && center.y.abs_diff(chunk.y) <= radius
    }
}

// A player in range of a chunk center is at most one tile away on each axis.
// Spectators share monster caps in the full pack but cannot attract spawns.
struct SpawnRoster {
    tile_chunks: i32,
    players: Box<[ActiveSpawnPlayer]>,
    tiles: FxHashMap<Vector2<i32>, Vec<ActiveSpawnPlayer>>,
}

impl SpawnRoster {
    fn new(players: Vec<ActiveSpawnPlayer>, per_player_monsters: bool) -> Self {
        // Keep the index at nine entries per player for any simulation distance.
        let mut tile_chunks = i32::from(SPAWN_DISTANCE_CHUNK);
        if per_player_monsters && players.len() >= 32 {
            for player in &players {
                tile_chunks = tile_chunks.max(i32::from(player.simulation_distance));
            }
        }
        let mut tiles = FxHashMap::<Vector2<i32>, Vec<ActiveSpawnPlayer>>::default();
        if players.len() >= 32 {
            for player in &players {
                let x = (player.pos.x.floor() as i32).div_euclid(tile_chunks * 16);
                let z = (player.pos.z.floor() as i32).div_euclid(tile_chunks * 16);
                for tx in x - 1..=x + 1 {
                    for tz in z - 1..=z + 1 {
                        tiles.entry(Vector2::new(tx, tz)).or_default().push(*player);
                    }
                }
            }
        }
        Self {
            tile_chunks,
            players: players.into_boxed_slice(),
            tiles,
        }
    }

    fn area(&self, chunk: Vector2<i32>) -> SpawnArea<'_> {
        let tile = Vector2::new(
            chunk.x.div_euclid(self.tile_chunks),
            chunk.y.div_euclid(self.tile_chunks),
        );
        let nearby = if self.tiles.is_empty() {
            &self.players[..]
        } else {
            self.tiles.get(&tile).map_or(&[][..], Vec::as_slice)
        };
        let tile_blocks = f64::from(self.tile_chunks * 16);
        let center = |n: i32| f64::from(n) * tile_blocks + tile_blocks * 0.5;
        SpawnArea {
            nearby,
            all: &self.players,
            tile_blocks,
            center: Vector2::new(center(tile.x), center(tile.y)),
        }
    }
}

#[derive(Clone, Copy)]
struct SpawnArea<'a> {
    nearby: &'a [ActiveSpawnPlayer],
    all: &'a [ActiveSpawnPlayer],
    center: Vector2<f64>,
    tile_blocks: f64,
}

impl SpawnArea<'_> {
    fn players_in_range(
        self,
        chunk: Vector2<i32>,
        range: PlayerRange,
    ) -> impl Iterator<Item = i32> {
        // Use the position snapshot shared with the tile index, even during a teleport.
        self.nearby
            .iter()
            .filter_map(move |player| player.in_range(chunk, range).then_some(player.entity_id))
    }

    fn nearest(self, x: f64, y: f64, z: f64) -> Option<f64> {
        let minimum = |players: &[ActiveSpawnPlayer]| {
            let mut best = f64::MAX;
            for player in players {
                if player.spectator {
                    continue;
                }
                let dx = x - player.pos.x;
                let dy = y - player.pos.y;
                let dz = z - player.pos.z;
                let distance = dx * dx + dy * dy + dz * dz;
                if distance < best {
                    best = distance;
                }
            }
            best
        };
        let mut best = minimum(self.nearby);
        if self.nearby.len() != self.all.len() {
            // The nine tiles cover a square. Group attempts can drift across its
            // boundary and a player on another floor may be farther in 3D.
            let offset = (x - self.center.x).abs().max((z - self.center.y).abs());
            let edge = 1.5 * self.tile_blocks - offset;
            if edge <= 0.0 || best >= edge * edge {
                best = minimum(self.all);
            }
        }
        (best < f64::MAX).then_some(best)
    }
}

const INLINE_PLAYERS: usize = 8;

enum NearbyPlayers {
    Inline([i32; INLINE_PLAYERS], usize),
    Shared(Arc<[i32]>),
}

impl std::ops::Deref for NearbyPlayers {
    type Target = [i32];

    fn deref(&self) -> &[i32] {
        match self {
            Self::Inline(ids, len) => &ids[..*len],
            Self::Shared(ids) => ids,
        }
    }
}

#[derive(Clone)]
pub struct LocalMobCapCalculator {
    player_mob_counts: ShardMap<i32, MobCounts>,
    players_near_chunk: ShardMap<(Vector2<i32>, bool), Arc<[i32]>>,
    active_players: Option<Arc<SpawnRoster>>,
    per_player_monsters: bool,
}

impl Default for LocalMobCapCalculator {
    fn default() -> Self {
        Self {
            player_mob_counts: ShardMap::new(),
            players_near_chunk: ShardMap::new(),
            active_players: None,
            per_player_monsters: false,
        }
    }
}

impl fmt::Debug for LocalMobCapCalculator {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LocalMobCapCalculator")
            .field("world", &"<skipped>")
            .finish()
    }
}

impl LocalMobCapCalculator {
    fn for_world(world: &World) -> Self {
        let server = world.server.upgrade();
        let players = world.players.load();
        let per_player_monsters = server
            .as_ref()
            .is_some_and(|server| server.content.full_vanilla);
        let mut active = Vec::with_capacity(players.len());
        for player in players.iter() {
            let snapshot = ActiveSpawnPlayer::snapshot(player, server.as_deref());
            if per_player_monsters || !snapshot.spectator {
                active.push(snapshot);
            }
        }
        Self {
            player_mob_counts: ShardMap::new(),
            players_near_chunk: ShardMap::new(),
            active_players: Some(Arc::new(SpawnRoster::new(active, per_player_monsters))),
            per_player_monsters,
        }
    }

    const fn calc_distance(chunk_pos: Vector2<i32>, player_pos: &Vector3<f64>) -> f64 {
        let dx = ((chunk_pos.x << 4) + 8) as f64 - player_pos.x;
        let dy = ((chunk_pos.y << 4) + 8) as f64 - player_pos.z;
        dx * dx + dy * dy
    }

    fn area(&self, chunk_pos: Vector2<i32>) -> Option<SpawnArea<'_>> {
        self.active_players
            .as_ref()
            .map(|roster| roster.area(chunk_pos))
    }

    fn nearest_live_player(world: &World, x: f64, y: f64, z: f64) -> Option<f64> {
        let players = world.players.load();
        let mut best = f64::MAX;
        for player in players.iter() {
            if player.gamemode.load() != GameMode::Spectator {
                let pos = player.position();
                let dx = x - pos.x;
                let dy = y - pos.y;
                let dz = z - pos.z;
                let distance = dx * dx + dy * dy + dz * dz;
                if distance < best {
                    best = distance;
                }
            }
        }
        (best < f64::MAX).then_some(best)
    }

    fn get_players_near(&self, world: &World, chunk_pos: Vector2<i32>) -> NearbyPlayers {
        self.players_for(world, chunk_pos, false)
    }

    fn players_for(&self, world: &World, chunk_pos: Vector2<i32>, ticking: bool) -> NearbyPlayers {
        let area = self.area(chunk_pos);
        let range = if !ticking {
            PlayerRange::Nearby
        } else if self.per_player_monsters {
            PlayerRange::MonsterCap
        } else {
            PlayerRange::SpawnCandidate
        };
        // A sparse column is usually visited only once before the next snapshot.
        // Skip both the per-column allocation and the shared cache in that case.
        if let Some(area) = area
            && area.nearby.len() <= INLINE_PLAYERS
        {
            let mut ids = [0; INLINE_PLAYERS];
            let mut len = 0;
            for id in area.players_in_range(chunk_pos, range) {
                ids[len] = id;
                len += 1;
            }
            return NearbyPlayers::Inline(ids, len);
        }
        let key = (chunk_pos, ticking);
        if let Some(players) = self.players_near_chunk.get(&key) {
            return NearbyPlayers::Shared(players.value().clone());
        }

        let mut players = Vec::new();
        if let Some(area) = area {
            players.extend(area.players_in_range(chunk_pos, range));
        } else {
            let server = world.server.upgrade();
            for player in world.players.load().iter() {
                let player = ActiveSpawnPlayer::snapshot(player, server.as_deref());
                if player.in_range(chunk_pos, range) {
                    players.push(player.entity_id);
                }
            }
        }
        let players: Arc<[i32]> = players.into();
        self.players_near_chunk.insert(key, players.clone());
        NearbyPlayers::Shared(players)
    }

    pub fn add_mob(&self, chunk_pos: Vector2<i32>, world: &World, category: &'static MobCategory) {
        let players = self.players_for(world, chunk_pos, category == &MobCategory::MONSTER);
        self.add_among(category, &players);
    }

    fn add_among(&self, category: &'static MobCategory, players: &[i32]) {
        for &player in players {
            self.player_mob_counts
                .entry(player)
                .or_default()
                .add(category);
        }
    }

    pub fn remove_mob(
        &self,
        chunk_pos: Vector2<i32>,
        world: &World,
        category: &'static MobCategory,
    ) {
        let players = self.players_for(world, chunk_pos, category == &MobCategory::MONSTER);
        self.remove_among(category, &players);
    }

    fn remove_among(&self, category: &'static MobCategory, players: &[i32]) {
        for &player in players {
            if let Some(count) = self.player_mob_counts.get(&player) {
                count.remove(category);
            }
        }
    }

    pub fn can_spawn(
        &self,
        category: &'static MobCategory,
        world: &World,
        chunk_pos: Vector2<i32>,
    ) -> bool {
        if self.per_player_monsters && category == &MobCategory::MONSTER {
            return self.accepts_monster(world, chunk_pos);
        }
        let players = self.players_for(world, chunk_pos, category == &MobCategory::MONSTER);
        self.can_spawn_among(category, &players)
    }

    fn has_room(&self, player: i32, category: &'static MobCategory) -> bool {
        self.player_mob_counts
            .get(&player)
            .is_none_or(|count| count.can_spawn(category))
    }

    fn can_spawn_among(&self, category: &'static MobCategory, players: &[i32]) -> bool {
        players.iter().any(|&id| self.has_room(id, category))
    }

    fn accepts_monster(&self, world: &World, column: Vector2<i32>) -> bool {
        if self.per_player_monsters
            && !self.area(column).is_some_and(|area| {
                area.nearby
                    .iter()
                    .any(|player| player.in_range(column, PlayerRange::SpawnCandidate))
            })
        {
            return false;
        }
        let owners = self.players_for(world, column, true);
        let monsters = &MobCategory::MONSTER;
        !owners.is_empty() && owners.iter().all(|&id| self.has_room(id, monsters))
    }
}

#[derive(Debug, Clone, Copy)]
struct PointCharge(BlockPos, f64);

impl PointCharge {
    /// Change in spawn potential this charge adds at `pos`.
    ///
    /// Widen before subtracting, like vanilla's `Vec3i.distSqr` does with `i2d`;
    /// multiplying in `i32` overflows past ~46341 blocks before any cast runs.
    fn get_potential_change(&self, pos: &BlockPos) -> f64 {
        let dx = self.0.0.x as f64 - pos.0.x as f64;
        let dy = self.0.0.y as f64 - pos.0.y as f64;
        let dz = self.0.0.z as f64 - pos.0.z as f64;
        let dist_sq = dx * dx + dy * dy + dz * dz;
        if dist_sq == 0.0 {
            f64::INFINITY
        } else {
            self.1 / dist_sq.sqrt()
        }
    }
}

#[derive(Default, Debug)]
struct PotentialCalculator(std::sync::Mutex<Vec<PointCharge>>);

impl Clone for PotentialCalculator {
    fn clone(&self) -> Self {
        Self(std::sync::Mutex::new(
            self.0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone(),
        ))
    }
}

impl PotentialCalculator {
    pub fn add_charge(&self, pos: &BlockPos, charge: f64) {
        if charge != 0.0 {
            self.0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(PointCharge(*pos, charge));
        }
    }

    pub fn remove_charge(&self, pos: &BlockPos, charge: f64) {
        if charge != 0.0 {
            let mut charges = self
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(idx) = charges.iter().position(|c| c.0 == *pos && c.1 == charge) {
                charges.swap_remove(idx);
            }
        }
    }

    pub fn get_potential_energy_change(&self, pos: &BlockPos, charge: f64) -> f64 {
        if charge == 0.0 {
            return 0.0;
        }
        let mut sum: f64 = 0.0;
        let charges = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for i in charges.iter() {
            sum += i.get_potential_change(pos);
        }
        sum * charge
    }
}

// Keep the full census and biome density separate from the natural monster
// cap. The stored position and the fixed player snapshot identify the same
// owners on removal, even if the actor has crossed a chunk or biome boundary.
type MonsterCharges = FxHashMap<i32, PointCharge>;

pub struct SpawnState {
    spawnable_chunk_count: i32,
    pub mob_category_counts: MobCounts,
    ticking_monsters: AtomicI32,
    monster_charges: Mutex<MonsterCharges>,
    spawn_potential: PotentialCalculator,
    local_mob_cap_calculator: LocalMobCapCalculator,
}

impl Clone for SpawnState {
    fn clone(&self) -> Self {
        Self {
            spawnable_chunk_count: self.spawnable_chunk_count,
            mob_category_counts: self.mob_category_counts.clone(),
            ticking_monsters: AtomicI32::new(self.ticking_monsters.load(Relaxed)),
            monster_charges: Mutex::new(
                self.monster_charges
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone(),
            ),
            spawn_potential: self.spawn_potential.clone(),
            local_mob_cap_calculator: self.local_mob_cap_calculator.clone(),
        }
    }
}

impl fmt::Debug for SpawnState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SpawnState")
            .field("spawnable_chunk_count", &self.spawnable_chunk_count)
            .field("mob_category_counts", &self.mob_category_counts)
            .field("ticking_monsters", &self.ticking_monsters)
            .field("spawn_potential", &self.spawn_potential)
            .field("local_mob_cap_calculator", &self.local_mob_cap_calculator)
            .finish_non_exhaustive()
    }
}

impl SpawnState {
    #[must_use]
    pub fn empty() -> Self {
        Self::with_caps(0, LocalMobCapCalculator::default())
    }

    fn with_caps(count: i32, caps: LocalMobCapCalculator) -> Self {
        Self {
            spawnable_chunk_count: count,
            mob_category_counts: MobCounts::default(),
            ticking_monsters: AtomicI32::new(0),
            monster_charges: Mutex::default(),
            spawn_potential: PotentialCalculator::default(),
            local_mob_cap_calculator: caps,
        }
    }

    pub const fn set_spawnable_chunk_count(&mut self, count: i32) {
        self.spawnable_chunk_count = count;
    }

    fn record_monster(records: &mut MonsterCharges, id: i32, site: PointCharge) -> bool {
        let std::collections::hash_map::Entry::Vacant(entry) = records.entry(id) else {
            return false;
        };
        entry.insert(site);
        true
    }

    pub fn add_entity(&self, world: &World, entity: &dyn EntityBase) {
        self.count_entity(world, entity, |id, site| {
            let mut records = self
                .monster_charges
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            Self::record_monster(&mut records, id, site)
        });
    }

    fn count_entity(
        &self,
        world: &World,
        entity: &dyn EntityBase,
        record: impl FnOnce(i32, PointCharge) -> bool,
    ) {
        if let Some(mob) = entity.get_mob()
            && (mob.get_mob_entity().persistence_required.load(Relaxed)
                || mob.requires_custom_persistence()
                || (self.local_mob_cap_calculator.per_player_monsters
                    && entity.get_entity().entity_type.category == &MobCategory::MONSTER
                    && (mob.get_mob_entity().is_non_natural_spawn()
                        // Riding and leashing only exempt a mob while attached.
                        || entity.is_passenger()
                        || entity.get_entity().is_leashed())))
        {
            return;
        }
        let base = entity.get_entity();
        let kind = base.entity_type;
        if kind.category == &MobCategory::MISC {
            return;
        }
        let pos = base.block_pos.load();
        let charge = base
            .current_biome
            .load()
            .spawn_costs
            .get(kind.resource_name)
            .map_or(0.0, |cost| cost.charge);
        let caps = &self.local_mob_cap_calculator;
        if kind.category == &MobCategory::MONSTER {
            if !record(base.entity_id, PointCharge(pos, charge)) {
                return;
            }
            let owners = caps.players_for(world, pos.chunk_position(), true);
            if !owners.is_empty() {
                self.ticking_monsters.fetch_add(1, Relaxed);
                caps.add_among(kind.category, &owners);
            }
        } else if entity.get_mob().is_some() || kind.mob {
            caps.add_mob(base.chunk_pos.load(), world, kind.category);
        }
        self.spawn_potential.add_charge(&pos, charge);
        self.mob_category_counts.add(kind.category);
    }

    pub fn remove_entity(&self, world: &World, entity: &dyn EntityBase) {
        let base_entity = entity.get_entity();
        let entity_type = base_entity.entity_type;
        if entity_type.category == &MobCategory::MONSTER {
            let record = self
                .monster_charges
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(&base_entity.entity_id);
            let Some(PointCharge(pos, cost)) = record else {
                return;
            };
            let caps = &self.local_mob_cap_calculator;
            let owners = caps.players_for(world, pos.chunk_position(), true);
            if !owners.is_empty() {
                self.ticking_monsters.fetch_sub(1, Relaxed);
                caps.remove_among(entity_type.category, &owners);
            }
            self.spawn_potential.remove_charge(&pos, cost);
            self.mob_category_counts.remove(entity_type.category);
            return;
        }
        if let Some(mob) = entity.get_mob()
            && (mob.get_mob_entity().persistence_required.load(Relaxed)
                || mob.requires_custom_persistence())
        {
            return;
        }
        if entity_type.category == &MobCategory::MISC {
            return;
        }
        let entity_pos = base_entity.block_pos.load();
        let biome = base_entity.current_biome.load();
        if let Some(cost) = biome.spawn_costs.get(entity_type.resource_name) {
            self.spawn_potential.remove_charge(&entity_pos, cost.charge);
        }
        if entity.get_mob().is_some() || entity_type.mob {
            self.local_mob_cap_calculator.remove_mob(
                base_entity.chunk_pos.load(),
                world,
                entity_type.category,
            );
        }
        self.mob_category_counts.remove(entity_type.category);
    }

    pub fn new(
        chunk_count: i32,
        entities: &ArcCell<Vec<Arc<dyn EntityBase>>>,
        world: &World,
    ) -> Self {
        let caps = LocalMobCapCalculator::for_world(world);
        let mut state = Self::with_caps(chunk_count, caps);
        // This snapshot is still private. Build the index without taking a
        // per-monster lock and publish it with the other live counters.
        let mut records = MonsterCharges::default();
        for entity in entities.load().iter() {
            state.count_entity(world, entity.as_ref(), |id, site| {
                Self::record_monster(&mut records, id, site)
            });
        }
        state.monster_charges = Mutex::new(records);
        state
    }

    #[inline]
    pub fn can_spawn_for_category_global(&self, category: &'static MobCategory) -> bool {
        let count = if category == &MobCategory::MONSTER {
            let caps = &self.local_mob_cap_calculator;
            // Overlapping eight-chunk footprints can contain independent
            // simulation areas. In the full pack, only a player who owns a
            // destination can exhaust its monster budget.
            if caps.per_player_monsters {
                return self.spawnable_chunk_count > 0
                    && caps.active_players.as_ref().is_some_and(|roster| {
                        roster
                            .players
                            .iter()
                            .any(|p| !p.spectator && caps.has_room(p.entity_id, category))
                    });
            }
            self.ticking_monsters.load(Relaxed)
        } else {
            self.mob_category_counts.0[category.id].load(Relaxed)
        };
        count < category.max * self.spawnable_chunk_count / MAGIC_NUMBER
    }

    pub fn can_spawn_for_category_local(
        &self,
        world: &Arc<World>,
        category: &'static MobCategory,
        chunk_pos: Vector2<i32>,
    ) -> bool {
        self.local_mob_cap_calculator
            .can_spawn(category, world, chunk_pos)
    }

    pub fn can_spawn(
        &self,
        entity_type: &'static EntityType,
        pos: &BlockPos,
        world: &Arc<World>,
    ) -> bool {
        // A group can cross into another player's area or use the last slot
        // after the origin passed its checks. Recheck every actual destination.
        let caps = &self.local_mob_cap_calculator;
        if entity_type.category == &MobCategory::MONSTER
            && (self.spawnable_chunk_count <= 0
                || (!caps.per_player_monsters
                    && !self.can_spawn_for_category_global(entity_type.category))
                || !caps.accepts_monster(world, pos.chunk_position()))
        {
            return false;
        }
        let biome = world.level.get_rough_biome(pos);
        biome
            .spawn_costs
            .get(entity_type.resource_name)
            .is_none_or(|cost| {
                self.spawn_potential
                    .get_potential_energy_change(pos, cost.charge)
                    <= cost.energy_budget
            })
    }
}

#[must_use]
pub fn get_filtered_spawning_categories(
    state: &SpawnState,
    spawn_friendlies: bool,
    spawn_enemies: bool,
    spawn_passives: bool,
) -> Vec<&'static MobCategory> {
    let mut ret = Vec::with_capacity(MobCategory::SPAWNING_CATEGORIES.len());
    for category in MobCategory::SPAWNING_CATEGORIES {
        let is_type_allowed = if category.is_friendly {
            spawn_friendlies
        } else {
            spawn_enemies
        };

        if !is_type_allowed {
            continue;
        }

        if category.is_persistent && !spawn_passives {
            continue;
        }

        if state.can_spawn_for_category_global(category) {
            ret.push(category);
        }
    }
    ret
}

pub fn spawn_for_chunk(
    world: &Arc<World>,
    chunk_pos: Vector2<i32>,
    chunk: &Arc<ChunkData>,
    spawn_state: &SpawnState,
    spawn_list: &Vec<&'static MobCategory>,
    is_thundering: bool,
) {
    spawn_for_chunk_with(
        world,
        chunk_pos,
        chunk,
        spawn_state,
        spawn_list,
        is_thundering,
        rng,
    );
}

// The factory keeps the group RNG lazy until an origin passes its checks.
fn spawn_for_chunk_with<R: rand::Rng>(
    world: &Arc<World>,
    chunk_pos: Vector2<i32>,
    chunk: &ChunkData,
    spawn_state: &SpawnState,
    spawn_list: &[&'static MobCategory],
    is_thundering: bool,
    mut rng: impl FnMut() -> R,
) {
    if spawn_list.is_empty() {
        return;
    }
    let caps = &spawn_state.local_mob_cap_calculator;
    let players = caps.get_players_near(world, chunk_pos);
    if players.is_empty() {
        return;
    }
    let area = caps.area(chunk_pos);
    let mut random = Xoroshiro::from_seed(rng().random());
    for category in spawn_list {
        // Keep the player list stable and recheck the live counters after each group.
        let has_room = if caps.per_player_monsters && *category == &MobCategory::MONSTER {
            caps.accepts_monster(world, chunk_pos)
        } else {
            caps.can_spawn_among(category, &players)
        };
        if has_room {
            let random_pos = sample_origin(world.min_y, chunk_pos, chunk, &mut random);
            if random_pos.0.y > world.min_y {
                let state = origin_state(world, chunk, random_pos);
                if !state.is_solid_block() && !state.is_full_cube() {
                    spawn_cluster(
                        category,
                        world,
                        random_pos,
                        chunk_pos,
                        spawn_state,
                        is_thundering,
                        area,
                        &mut rng(),
                    );
                }
            }
        }
    }
}

pub fn get_random_pos_within(
    min_y: i32,
    chunk_pos: &Vector2<i32>,
    chunk: &Arc<ChunkData>,
) -> BlockPos {
    sample_origin(
        min_y,
        *chunk_pos,
        chunk,
        &mut Xoroshiro::from_seed(get_seed()),
    )
}

// Only the origin belongs to the pinned chunk. Group offsets can cross a
// boundary and continue to use live lookups in the destination chunk.
fn origin_state(world: &World, chunk: &ChunkData, pos: BlockPos) -> &'static BlockState {
    let (column, local) = pos.chunk_and_chunk_relative_position();
    if column != Vector2::new(chunk.x, chunk.z) || !world.is_in_build_limit(pos) {
        return world.get_block_state(&pos);
    }
    let id = chunk
        .section
        .get_block_absolute_y(local.x as usize, local.y, local.z as usize)
        .unwrap_or(Block::AIR.default_state.id);
    BlockState::from_id(id)
}

fn sample_origin(
    min_y: i32,
    chunk_pos: Vector2<i32>,
    chunk: &ChunkData,
    rng: &mut Xoroshiro,
) -> BlockPos {
    let x = (chunk_pos.x << 4) + rng.next_bounded_i32(16);
    let z = (chunk_pos.y << 4) + rng.next_bounded_i32(16);
    let temp_y = chunk
        .heightmap
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(ChunkHeightmapType::WorldSurface, x, z, chunk.section.min_y)
        + 1;
    let y = rng.next_inbetween_i32(min_y, temp_y);
    BlockPos::new(x, y, z)
}

pub fn spawn_mobs_for_chunk_generation(
    world: &Arc<World>,
    cache: &mut dyn GenerationCache,
    biome: &'static Biome,
    chunk_x: i32,
    chunk_z: i32,
) {
    let mob_settings = &biome.spawners;
    let creatures = &mob_settings.creature;

    if creatures.is_empty() || !world.level_info.load().game_rules.spawn_mobs {
        return;
    }

    let xo = chunk_x << 4;
    let zo = chunk_z << 4;

    while rand::random::<f32>() < biome.creature_spawn_probability {
        let Some(spawner_data) = weighted_spawner(creatures, &mut rand::rng()) else {
            continue;
        };

        let count = spawner_data.min_count
            + rand::random_range(0..=(spawner_data.max_count - spawner_data.min_count).max(0));
        let name = spawner_data
            .r#type
            .strip_prefix("minecraft:")
            .unwrap_or(spawner_data.r#type);
        let Some(entity_type) = EntityType::from_name(name) else {
            return;
        };
        if !world.allows_entity(entity_type) {
            continue;
        }

        let mut x = xo + rand::random_range(0..16);
        let mut z = zo + rand::random_range(0..16);
        let start_x = x;
        let start_z = z;

        let mut group_data = None;
        for _ in 0..count {
            let mut success = false;

            for _ in 0..4 {
                if success {
                    break;
                }

                let pos = get_top_non_colliding_pos(world, cache, entity_type, x, z);

                if entity_type.summonable && is_spawn_position_ok_cache(cache, &pos, entity_type) {
                    let width = f64::from(entity_type.physical_dimensions(false).width);
                    let fx =
                        (f64::from(x)).clamp(f64::from(xo) + width, f64::from(xo) + 16.0 - width);
                    let fz =
                        (f64::from(z)).clamp(f64::from(zo) + width, f64::from(zo) + 16.0 - width);
                    let spawn_pos_f64 = Vector3::new(fx, f64::from(pos.0.y), fz);
                    let check_pos = BlockPos::new(fx.floor() as i32, pos.0.y, fz.floor() as i32);

                    if world.is_space_empty(entity_type.get_spawn_bounding_box(
                        fx,
                        f64::from(pos.0.y),
                        fz,
                    )) && check_spawn_rules(
                        entity_type,
                        world,
                        &check_pos,
                        false,
                        EntitySpawnReason::ChunkGeneration,
                    ) {
                        let entity = from_type(entity_type, spawn_pos_f64, world, Uuid::new_v4());
                        entity
                            .get_entity()
                            .set_rotation(rand::random::<f32>() * 360.0, 0.0);
                        group_data = finalize_spawn(
                            &entity,
                            world,
                            EntitySpawnReason::ChunkGeneration,
                            group_data,
                        );
                        world.spawn_entity_non_save(entity);
                        success = true;
                    }
                }

                x += rand::random_range(0..5) - rand::random_range(0..5);
                z += rand::random_range(0..5) - rand::random_range(0..5);
                while x < xo || x >= xo + 16 || z < zo || z >= zo + 16 {
                    x = start_x + rand::random_range(0..5) - rand::random_range(0..5);
                    z = start_z + rand::random_range(0..5) - rand::random_range(0..5);
                }
            }
        }
    }
}

pub fn get_top_non_colliding_pos(
    world: &World,
    cache: &dyn GenerationCache,
    entity_type: &'static EntityType,
    x: i32,
    z: i32,
) -> BlockPos {
    let mut y = cache.get_top_y(&entity_type.spawn_restriction.heightmap, x, z);
    let mut pos_vec = Vector3::new(x, y, z);
    let min_y = world.min_y;

    if world.dimension.has_ceiling {
        loop {
            y -= 1;
            pos_vec.y = y;
            if GenerationCache::get_block_state(cache, &pos_vec)
                .to_state()
                .is_air()
                || y <= min_y
            {
                break;
            }
        }

        loop {
            y -= 1;
            pos_vec.y = y;
            if !GenerationCache::get_block_state(cache, &pos_vec)
                .to_state()
                .is_air()
                || y <= min_y
            {
                break;
            }
        }
    }

    let pos = BlockPos::new(x, y, z);

    adjust_spawn_position_cache(cache, pos, entity_type)
}

pub fn adjust_spawn_position_cache(
    cache: &dyn GenerationCache,
    pos: BlockPos,
    entity_type: &'static EntityType,
) -> BlockPos {
    if matches!(
        entity_type.spawn_restriction.location,
        SpawnLocation::OnGround
    ) {
        let below = pos.down();
        let state = GenerationCache::get_block_state(cache, &below.0).to_state();

        if !state.is_full_cube() && !state.is_liquid() {
            return below;
        }
    }
    pos
}

pub fn adjust_spawn_position(
    world: &World,
    pos: BlockPos,
    entity_type: &'static EntityType,
) -> BlockPos {
    if matches!(
        entity_type.spawn_restriction.location,
        SpawnLocation::OnGround
    ) {
        let below = pos.down();
        let (block, state) = world.get_block_and_state(&below);
        if world
            .block_registry
            .is_pathfindable(block, state, PathComputationType::Land)
        {
            return below;
        }
    }
    pos
}

pub fn spawn_category_for_position(
    category: &'static MobCategory,
    world: &Arc<World>,
    pos: BlockPos,
    chunk_pos: &Vector2<i32>,
    spawn_state: &SpawnState,
    is_thundering: bool,
) {
    let state = world.get_block_state(&pos);
    if !state.is_solid_block() && !state.is_full_cube() {
        let area = spawn_state.local_mob_cap_calculator.area(*chunk_pos);
        spawn_cluster(
            category,
            world,
            pos,
            *chunk_pos,
            spawn_state,
            is_thundering,
            area,
            &mut rng(),
        );
    }
}

// Both cancellable events run before group state changes or a mob queues riders.
fn spawn_natural(
    world: &Arc<World>,
    entity: &Arc<dyn EntityBase>,
    group_data: &mut Option<SpawnGroupData>,
) -> bool {
    let commit = || {
        let previous = group_data.take();
        *group_data = finalize_spawn(entity, world, EntitySpawnReason::Natural, previous);
        true
    };
    world.spawn_creature_if(entity.clone(), CreatureSpawnReason::Natural, None, commit)
}

#[allow(clippy::too_many_lines)]
#[expect(clippy::too_many_arguments, reason = "share the player snapshot")]
fn spawn_cluster(
    category: &'static MobCategory,
    world: &Arc<World>,
    pos: BlockPos,
    chunk_pos: Vector2<i32>,
    spawn_state: &SpawnState,
    is_thundering: bool,
    area: Option<SpawnArea<'_>>,
    random: &mut impl rand::Rng,
) {
    let y_start = pos.0.y;
    let mut cluster_size = 0;

    for _ in 0..3 {
        let mut x = pos.0.x;
        let mut z = pos.0.z;
        let mut current_spawner: Option<&'static Spawner> = None;
        let mut max = (random.random::<f32>() * 4.0).ceil() as i32;
        let mut group_size = 0;
        let mut group_data = None;
        let mut ll = 0;

        while ll < max {
            x += random.random_range(0..6) - random.random_range(0..6);
            z += random.random_range(0..6) - random.random_range(0..6);
            let check_pos = BlockPos::new(x, y_start, z);
            let xx = f64::from(x) + 0.5;
            let zz = f64::from(z) + 0.5;

            let nearest_player_distance_sq = area.map_or_else(
                || LocalMobCapCalculator::nearest_live_player(world, xx, f64::from(y_start), zz),
                |a| a.nearest(xx, f64::from(y_start), zz),
            );

            if let Some(player_distance_sq) = nearest_player_distance_sq
                && is_right_distance_to_player_and_spawn_point(
                    world,
                    &check_pos,
                    &chunk_pos,
                    player_distance_sq,
                )
            {
                if current_spawner.is_none() {
                    let Some(spawner) = choose_spawner(world, category, &check_pos, random) else {
                        break;
                    };
                    current_spawner = Some(spawner);
                    max = spawner.min_count
                        + random.random_range(0..=(spawner.max_count - spawner.min_count).max(0));
                }

                let Some(spawner) = current_spawner else {
                    break;
                };
                let name = mob_name(spawner.r#type);
                let Some(entity_type) = EntityType::from_name(name) else {
                    break;
                };
                if !world.allows_entity(entity_type) {
                    break;
                }

                if valid_spawn_position(
                    world,
                    &check_pos,
                    category,
                    entity_type,
                    || {
                        spawn_table_at(world, category, &check_pos).is_some_and(|(_, entries)| {
                            entries.iter().any(|entry| same_group(spawner, entry))
                        })
                    },
                    player_distance_sq,
                    is_thundering,
                ) && spawn_state.can_spawn(entity_type, &check_pos, world)
                {
                    let spawn_pos_f64 = Vector3::new(xx, f64::from(y_start), zz);
                    let entity = from_type(entity_type, spawn_pos_f64, world, Uuid::new_v4());
                    entity
                        .get_entity()
                        .set_rotation(random.random::<f32>() * 360.0, 0.0);

                    let is_valid_for_mob = entity.get_mob().is_none_or(|mob| {
                        let despawn_dist = f64::from(entity_type.category.despawn_distance);
                        !(player_distance_sq > despawn_dist * despawn_dist
                            && mob.remove_when_far_away(player_distance_sq))
                    });

                    if is_valid_for_mob
                        && world.is_unobstructed(entity.get_entity())
                        && spawn_natural(world, &entity, &mut group_data)
                    {
                        cluster_size += 1;
                        group_size += 1;
                        let max_group_size_reached = entity
                            .get_mob()
                            .is_some_and(|mob| mob.is_max_group_size_reached(group_size));
                        if cluster_size >= entity_type.limit_per_chunk {
                            return;
                        }

                        if max_group_size_reached {
                            break;
                        }
                    }
                }
            }

            ll += 1;
        }
    }
}

#[must_use]
pub fn get_nearest_player(pos: &Vector3<f64>, player_positions: &[Vector3<f64>]) -> f64 {
    let mut min_dst_sq = f64::MAX;

    for player_pos in player_positions {
        let cur_dst_sq = player_pos.squared_distance_to_vec(pos);
        if cur_dst_sq < min_dst_sq {
            min_dst_sq = cur_dst_sq;
        }
    }
    min_dst_sq
}

#[must_use]
pub fn is_right_distance_to_player_and_spawn_point(
    world: &World,
    pos: &BlockPos,
    chunk_pos: &Vector2<i32>,
    nearest_player_distance_sq: f64,
) -> bool {
    if nearest_player_distance_sq <= 576.0 {
        return false;
    }

    if world.dimension == Dimension::OVERWORLD {
        let level_info = world.level_info.load();
        let dx = f64::from(level_info.spawn_x - pos.0.x);
        let dy = (f64::from(level_info.spawn_y) + 0.5) - f64::from(pos.0.y);
        let dz = f64::from(level_info.spawn_z - pos.0.z);
        if dx * dx + dy * dy + dz * dz < 576.0 {
            return false;
        }
    }

    let chunk_x = get_section_cord(pos.0.x);
    let chunk_z = get_section_cord(pos.0.z);
    let target_chunk = Vector2::new(chunk_x, chunk_z);
    target_chunk == *chunk_pos
        || (world
            .active_chunks
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains(&target_chunk)
            && world
                .worldborder
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .contains_block(pos.0.x, pos.0.z))
}

const fn biome_spawners(biome: &Biome, id: usize) -> &'static [Spawner] {
    match id {
        id if id == MobCategory::MONSTER.id => biome.spawners.monster,
        id if id == MobCategory::CREATURE.id => biome.spawners.creature,
        id if id == MobCategory::AMBIENT.id => biome.spawners.ambient,
        id if id == MobCategory::AXOLOTLS.id => biome.spawners.axolotls,
        id if id == MobCategory::UNDERGROUND_WATER_CREATURE.id => {
            biome.spawners.underground_water_creature
        }
        id if id == MobCategory::WATER_CREATURE.id => biome.spawners.water_creature,
        id if id == MobCategory::WATER_AMBIENT.id => biome.spawners.water_ambient,
        _ => biome.spawners.misc,
    }
}

// Resolve the target column, including offsets crossing a chunk boundary, in
// one loaded-chunk read for both the initial roll and each group member.
fn spawn_table_at(
    world: &World,
    category: &MobCategory,
    pos: &BlockPos,
) -> Option<(&'static Biome, &'static [Spawner])> {
    let (column, local) = pos.chunk_and_chunk_relative_position();
    world.level.read_chunk_sync(&column, |chunk| {
        let id = chunk
            .section
            .get_rough_biome_absolute_y(local.x as usize, local.y, local.z as usize)
            .unwrap_or(0);
        let biome = Biome::from_id(id).unwrap_or(&Biome::THE_VOID);
        let spawners = chunk
            .structure_spawners_at(*pos, category.id)
            .unwrap_or_else(|| biome_spawners(biome, category.id));
        (biome, spawners)
    })
}

// Skip a pass only when every possible outcome is disabled, keeping
// mixed biome and structure tables and their weights intact.
pub(super) fn supports_spawns(content: &crate::content::Content, category: &MobCategory) -> bool {
    type SpawnTypes = [Vec<&'static EntityType>; MobCategory::SPAWNING_CATEGORIES.len()];
    static SPAWN_TYPES: std::sync::LazyLock<SpawnTypes> = std::sync::LazyLock::new(|| {
        std::array::from_fn(|id| {
            let mut kinds = Vec::new();
            for entry in Biome::ALL
                .iter()
                .flat_map(|biome| biome_spawners(biome, id))
                .chain(structure_spawners(id))
            {
                let name = mob_name(entry.r#type);
                if let Some(kind) = EntityType::from_name(name)
                    && !kinds.contains(&kind)
                {
                    kinds.push(kind);
                }
            }
            kinds
        })
    });
    SPAWN_TYPES[category.id]
        .iter()
        .any(|kind| content.entity(kind))
}

fn mob_name(id: &str) -> &str {
    id.strip_prefix("minecraft:").unwrap_or(id)
}

// The roll selects a mob and its group size. Weight only affects the initial
// choice, so a pack can cross into a differently weighted table with that rule.
fn same_group(group: &Spawner, entry: &Spawner) -> bool {
    group.min_count == entry.min_count
        && group.max_count == entry.max_count
        && mob_name(group.r#type) == mob_name(entry.r#type)
}

#[must_use]
pub fn can_spawn_mob_at(
    world: &World,
    category: &'static MobCategory,
    spawner_type: &'static str,
    pos: &BlockPos,
) -> bool {
    let Some((_, spawners)) = spawn_table_at(world, category, pos) else {
        return false;
    };
    let target = mob_name(spawner_type);
    spawners
        .iter()
        .any(|entry| mob_name(entry.r#type) == target)
}

#[must_use]
pub fn get_random_spawn_mob_at(
    world: &Arc<World>,
    category: &'static MobCategory,
    block_pos: &BlockPos,
) -> Option<&'static Spawner> {
    choose_spawner(world, category, block_pos, &mut rng())
}

// The largest biome groups have only a handful of distinct entries. Walk
// the generated slice directly, without expanding weights or allocating a sampler.
fn weighted_spawner<'a>(
    entries: &'a [Spawner],
    random: &mut impl rand::Rng,
) -> Option<&'a Spawner> {
    let total: u64 = entries.iter().map(|entry| u64::from(entry.weight)).sum();
    if total == 0 {
        return None;
    }
    let mut roll = random.random_range(0..total);
    entries.iter().find(|entry| {
        let weight = u64::from(entry.weight);
        if roll < weight {
            return true;
        }
        roll -= weight;
        false
    })
}

fn choose_spawner(
    world: &World,
    category: &'static MobCategory,
    block_pos: &BlockPos,
    random: &mut impl rand::Rng,
) -> Option<&'static Spawner> {
    let (biome, spawners) = spawn_table_at(world, category, block_pos)?;
    if category == &MobCategory::WATER_AMBIENT
        && biome.has_tag(&MINECRAFT_REDUCE_WATER_AMBIENT_SPAWNS)
        && random.random::<f32>() < 0.98f32
    {
        None
    } else {
        weighted_spawner(spawners, random)
    }
}

#[must_use]
pub fn is_valid_spawn_position_for_type(
    world: &Arc<World>,
    block_pos: &BlockPos,
    category: &'static MobCategory,
    entity_type: &'static EntityType,
    spawner_type: &'static str,
    distance: f64,
    is_thundering: bool,
) -> bool {
    valid_spawn_position(
        world,
        block_pos,
        category,
        entity_type,
        || can_spawn_mob_at(world, category, spawner_type, block_pos),
        distance,
        is_thundering,
    )
}

fn valid_spawn_position(
    world: &Arc<World>,
    block_pos: &BlockPos,
    category: &MobCategory,
    entity_type: &'static EntityType,
    allowed_here: impl FnOnce() -> bool,
    distance: f64,
    is_thundering: bool,
) -> bool {
    if category == &MobCategory::MISC || entity_type.category == &MobCategory::MISC {
        return false;
    }
    if !entity_type.can_spawn_far_from_player
        && distance
            > f64::from(entity_type.category.despawn_distance)
                * f64::from(entity_type.category.despawn_distance)
    {
        return false;
    }
    if !entity_type.summonable || !allowed_here() {
        return false;
    }
    if !is_spawn_position_ok(world, block_pos, entity_type) {
        return false;
    }
    if !check_spawn_rules(
        entity_type,
        world,
        block_pos,
        is_thundering,
        EntitySpawnReason::Natural,
    ) {
        return false;
    }
    if !world.is_space_empty(entity_type.get_spawn_bounding_box(
        f64::from(block_pos.0.x) + 0.5,
        f64::from(block_pos.0.y),
        f64::from(block_pos.0.z) + 0.5,
    )) {
        return false;
    }
    true
}

#[must_use]
pub fn is_spawn_position_ok(
    world: &Arc<World>,
    block_pos: &BlockPos,
    entity_type: &'static EntityType,
) -> bool {
    let within_bounds = world
        .worldborder
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .contains_block(block_pos.0.x, block_pos.0.z);

    match entity_type.spawn_restriction.location {
        SpawnLocation::InLava => {
            within_bounds && world.get_fluid(block_pos).has_tag(&MINECRAFT_LAVA)
        }
        SpawnLocation::InWater => {
            if !within_bounds {
                return false;
            }
            let above_state = world.get_block_state(&block_pos.up());
            world.get_fluid(block_pos).has_tag(&MINECRAFT_WATER) && !above_state.is_solid_block()
        }
        SpawnLocation::OnGround => {
            if !within_bounds {
                return false;
            }
            let down = world.get_block_state(&block_pos.down());
            let up = world.get_block_state(&block_pos.up());
            let cur = world.get_block_state(block_pos);
            let is_valid_spawn_below = is_valid_spawn_floor(down, entity_type);

            if is_valid_spawn_below {
                is_valid_empty_spawn_block(cur, entity_type)
                    && is_valid_empty_spawn_block(up, entity_type)
            } else {
                false
            }
        }
        SpawnLocation::Unrestricted => true,
    }
}

#[must_use]
pub fn is_spawn_position_ok_cache(
    cache: &dyn GenerationCache,
    block_pos: &BlockPos,
    entity_type: &'static EntityType,
) -> bool {
    let pos_vec = block_pos.0;
    let state = GenerationCache::get_block_state(cache, &pos_vec).to_state();

    match entity_type.spawn_restriction.location {
        SpawnLocation::InLava => {
            state.is_liquid() && Block::from_state_id(state.id).has_tag(&MINECRAFT_LAVA)
        }
        SpawnLocation::InWater => {
            let above_pos = block_pos.up().0;
            let above_state = GenerationCache::get_block_state(cache, &above_pos).to_state();

            state.is_liquid()
                && Block::from_state_id(state.id).has_tag(&MINECRAFT_WATER)
                && !above_state.is_solid_block()
        }
        SpawnLocation::OnGround => {
            let down_pos = block_pos.down().0;
            let up_pos = block_pos.up().0;

            let down = GenerationCache::get_block_state(cache, &down_pos).to_state();
            let up = GenerationCache::get_block_state(cache, &up_pos).to_state();

            let is_valid_spawn_below = is_valid_spawn_floor(down, entity_type);

            if is_valid_spawn_below {
                is_valid_empty_spawn_block(state, entity_type)
                    && is_valid_empty_spawn_block(up, entity_type)
            } else {
                false
            }
        }
        SpawnLocation::Unrestricted => true,
    }
}

#[must_use]
pub fn is_valid_empty_spawn_block(
    state: &'static BlockState,
    entity_type: &'static EntityType,
) -> bool {
    if state.is_full_cube() {
        return false;
    }
    if state.is_liquid() {
        return false;
    }
    if Block::from_state_id(state.id).has_tag(&MINECRAFT_PREVENT_MOB_SPAWNING_INSIDE) {
        return false;
    }
    !is_block_dangerous(entity_type, state)
}

#[must_use]
pub(crate) fn is_valid_spawn_floor(
    state: &'static BlockState,
    entity_type: &'static EntityType,
) -> bool {
    match Block::from_state_id(state.id).spawn_floor_predicate() {
        SpawnFloorPredicate::Default => {
            state.is_side_solid(BlockDirection::Up) && state.luminance < 14
        }
        SpawnFloorPredicate::Never => false,
        SpawnFloorPredicate::Always => true,
        SpawnFloorPredicate::OcelotOrParrot => {
            entity_type == &EntityType::OCELOT || entity_type == &EntityType::PARROT
        }
        SpawnFloorPredicate::PolarBear => entity_type == &EntityType::POLAR_BEAR,
        SpawnFloorPredicate::FireImmune => entity_type.fire_immune,
    }
}

fn is_block_dangerous(entity_type: &'static EntityType, state: &'static BlockState) -> bool {
    let block = Block::from_state_id(state.id);
    if entity_type.id == EntityType::WITHER_SKELETON.id
        && block.has_tag(&sculith_data::tag::Block::MINECRAFT_WITHER_SKELETON_IMMUNE_TO)
    {
        return false;
    }
    if !entity_type.fire_immune && is_burning_block(block) {
        return true;
    }
    block.id == Block::WITHER_ROSE.id
        || block.id == Block::SWEET_BERRY_BUSH.id
        || block.id == Block::CACTUS.id
        || block.id == Block::POWDER_SNOW.id
}

fn is_burning_block(block: &Block) -> bool {
    block.has_tag(&sculith_data::tag::Block::MINECRAFT_FIRE)
        || block.id == Block::LAVA.id
        || block.id == Block::MAGMA_BLOCK.id
        || block.id == Block::LAVA_CAULDRON.id
        || block.id == Block::CAMPFIRE.id
        || block.id == Block::SOUL_CAMPFIRE.id
}

#[cfg(test)]
mod cap_tests;
#[cfg(test)]
mod source_tests;
#[cfg(test)]
mod structure_tests;

#[cfg(test)]
mod tests {
    use super::*;

    pub(super) fn natural_monster(
        world: &Arc<World>,
        kind: &'static EntityType,
        position: Vector3<f64>,
    ) -> Arc<dyn EntityBase> {
        let mob = from_type(kind, position, world, Uuid::new_v4());
        EntitySpawnReason::Natural.record_origin(mob.as_ref());
        mob
    }

    pub(super) fn roster(players: &[(f64, f64, f64)]) -> SpawnRoster {
        SpawnRoster::new(
            players
                .iter()
                .enumerate()
                .map(|(i, &(x, y, z))| ActiveSpawnPlayer {
                    entity_id: i as i32,
                    spectator: false,
                    simulation_distance: SPAWN_DISTANCE_CHUNK,
                    pos: Vector3::new(x, y, z),
                })
                .collect(),
            false,
        )
    }

    // Use the real placement and reference stages, then supply a controlled
    // floor and light in the promoted chunk instead of generating terrain.
    pub(super) fn structure_column(world: &World, at: BlockPos) -> std::io::Result<Arc<ChunkData>> {
        use sculith_world::ProtoChunk;
        use sculith_world::chunk_system::{Chunk, StagedChunkEnum};
        use sculith_world::generation::generator::WorldGenerator;

        let column = at.chunk_position();
        let generator = world.level.world_gen();
        let WorldGenerator::Noise(noise) = generator.as_ref() else {
            return Err(std::io::Error::other("expected a noise generator"));
        };
        let mut proto = ProtoChunk::new(column.x, column.y, &generator);
        proto.step_to_biomes(noise);
        proto.set_structure_starts(noise);
        proto.set_structure_references(noise);
        proto.stage = StagedChunkEnum::Full;
        let mut chunk = Chunk::Proto(Box::new(proto));
        chunk.upgrade_to_level_chunk(&world.dimension, &world.get_lighting_config());
        let Chunk::Level(chunk) = chunk else {
            return Err(std::io::Error::other("expected a promoted chunk"));
        };
        world.level.loaded_chunks.insert(column, chunk.clone());
        Ok(chunk)
    }

    pub(super) fn eligible(world: &Arc<World>, pos: &BlockPos, kind: &'static EntityType) -> bool {
        is_valid_spawn_position_for_type(
            world,
            pos,
            &MobCategory::MONSTER,
            kind,
            kind.resource_name,
            1600.0,
            false,
        )
    }

    #[tokio::test]
    async fn fortress_spawns_respect_pieces_live_floors_and_light() -> std::io::Result<()> {
        use crate::entity::ai::test_support::world_in_dimension;

        let folder = tempfile::tempdir()?;
        let world = world_in_dimension(&folder, Dimension::THE_NETHER);
        // The seed-zero fortress in structure_starts.json starts at (-96, 1).
        // Its bridge crosses the western edge of the next chunk.
        let bridge = BlockPos::new(-1518, 55, 27);
        let chunk = structure_column(&world, bridge)?;
        let monsters = &MobCategory::MONSTER;
        let (_, table) = spawn_table_at(&world, monsters, &bridge)
            .ok_or_else(|| std::io::Error::other("missing bridge column"))?;
        assert_eq!(table.len(), 5);
        assert_eq!(table.iter().map(|entry| entry.weight).sum::<u32>(), 28);
        for (name, weight, min, max) in [
            ("minecraft:blaze", 10, 2, 3),
            ("minecraft:wither_skeleton", 8, 5, 5),
        ] {
            let entry = table
                .iter()
                .find(|entry| entry.r#type == name)
                .ok_or_else(|| std::io::Error::other(format!("missing {name}")))?;
            assert_eq!(
                (entry.weight, entry.min_count, entry.max_count),
                (weight, min, max)
            );
        }
        let magma = table
            .iter()
            .find(|entry| entry.r#type == "minecraft:magma_cube")
            .ok_or_else(|| std::io::Error::other("missing magma cubes"))?;
        let matches = |biome: &Biome| {
            biome_spawners(biome, monsters.id)
                .iter()
                .any(|entry| same_group(magma, entry))
        };
        // Fortress and wastes both use groups of four, unlike basalt deltas (2–5).
        assert!(matches(&Biome::NETHER_WASTES));
        assert!(!matches(&Biome::BASALT_DELTAS));
        assert!(!eligible(&world, &bridge, &EntityType::BLAZE));
        chunk.set_block_absolute_y(2, 54, 11, Block::STONE.default_state.id);
        assert!(eligible(&world, &bridge, &EntityType::BLAZE));
        world.set_block_light_level(&bridge, 7);
        assert!(eligible(&world, &bridge, &EntityType::WITHER_SKELETON));
        chunk.set_block_absolute_y(2, 54, 11, Block::NETHERRACK.default_state.id);
        chunk.set_block_absolute_y(2, 55, 11, Block::WITHER_ROSE.default_state.id);
        assert!(eligible(&world, &bridge, &EntityType::WITHER_SKELETON));
        assert!(!eligible(&world, &bridge, &EntityType::BLAZE));
        world.set_block_light_level(&bridge, 8);
        assert!(!eligible(&world, &bridge, &EntityType::WITHER_SKELETON));

        let gap = BlockPos::new(-1506, 55, 17);
        assert!(!can_spawn_mob_at(&world, monsters, "blaze", &gap));
        chunk.set_block_absolute_y(14, 54, 1, Block::NETHER_BRICKS.default_state.id);
        assert!(can_spawn_mob_at(&world, monsters, "blaze", &gap));
        chunk.set_block_absolute_y(14, 54, 1, Block::RED_NETHER_BRICKS.default_state.id);
        assert!(!can_spawn_mob_at(&world, monsters, "blaze", &gap));
        world.level.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn outpost_spawns_extend_to_the_adjusted_boundary() -> std::io::Result<()> {
        use sculith_util::world_seed::Seed;
        use sculith_world::generation::generator::{VanillaGenerator, WorldGenerator};
        use sculith_world::world_info::BiomeSource;

        let folder = tempfile::tempdir()?;
        let world = crate::entity::ai::test_support::world(&folder);
        // Same tower as the jigsaw graph fixture. A fixed biome isolates the
        // placement test from unrelated changes to biome sampling.
        let plains = BiomeSource::Fixed {
            biome: "minecraft:plains".to_owned(),
            biome_type: "minecraft:fixed".to_owned(),
        };
        let generator = VanillaGenerator::new_with_all_settings(
            Seed(1_782_124_772_053_846_960),
            Dimension::OVERWORLD,
            None,
            Some(&plains),
            Some(&["pillager_outposts".to_owned()]),
        );
        let generator = WorldGenerator::Noise(Box::new(generator));
        world.level.set_world_gen(Arc::new(generator));
        let edge = BlockPos::new(1228, 69, -1304);
        let chunk = structure_column(&world, edge)?;
        let monsters = &MobCategory::MONSTER;
        let pick = get_random_spawn_mob_at(&world, monsters, &edge);
        assert_eq!(pick.map(|s| s.r#type), Some("minecraft:pillager"));
        assert!(!can_spawn_mob_at(&world, monsters, "zombie", &edge));
        let outside = BlockPos::new(1229, 69, -1304);
        assert!(!can_spawn_mob_at(&world, monsters, "pillager", &outside));
        chunk.set_block_absolute_y(12, 68, 8, Block::GRASS_BLOCK.default_state.id);
        world.set_block_light_level(&edge, 8);
        assert!(eligible(&world, &edge, &EntityType::PILLAGER));
        world.set_block_light_level(&edge, 9);
        assert!(!eligible(&world, &edge, &EntityType::PILLAGER));
        world.level.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn monument_spawns_only_guardians_in_deep_water() -> std::io::Result<()> {
        let folder = tempfile::tempdir()?;
        let world = crate::entity::ai::test_support::world(&folder);
        let pos = BlockPos::new(-1128, 50, -232);
        let chunk = structure_column(&world, pos)?;
        let monsters = &MobCategory::MONSTER;
        let pick = get_random_spawn_mob_at(&world, monsters, &pos);
        let blocked = chunk.structure_spawners_at(pos, MobCategory::AXOLOTLS.id);
        assert!(blocked.is_some_and(<[_]>::is_empty));
        let fish = chunk.structure_spawners_at(pos, MobCategory::WATER_AMBIENT.id);
        assert!(fish.is_none());
        let counts = pick.map(|s| (s.r#type, s.min_count, s.max_count));
        assert_eq!(counts, Some(("minecraft:guardian", 2, 4)));
        assert!(!can_spawn_mob_at(&world, monsters, "drowned", &pos));
        let above = BlockPos::new(-1128, 62, -232);
        assert!(!can_spawn_mob_at(&world, monsters, "guardian", &above));
        chunk.set_block_absolute_y(8, 50, 8, Block::WATER.default_state.id);
        assert!(!eligible(&world, &pos, &EntityType::GUARDIAN));
        chunk.set_block_absolute_y(8, 49, 8, Block::WATER.default_state.id);
        chunk.set_block_absolute_y(8, 52, 8, Block::PRISMARINE.default_state.id);
        assert!(eligible(&world, &pos, &EntityType::GUARDIAN));
        world.level.shutdown().await;
        Ok(())
    }

    #[test]
    fn spawn_areas_match_exhaustive_distances_across_borders_and_floors() {
        let mut positions: Vec<_> = (-32..32)
            .map(|i| (f64::from(i * 640), 64.0, -640.0))
            .collect();
        positions.extend([
            (-128.5, 64.0, -128.5),
            (-0.5, 310.0, -0.5),
            (128.0, 64.0, -0.5),
            (256.0, 64.0, 0.0),
        ]);
        let indexed = roster(&positions);
        let origin = indexed.area(Vector2::new(-1, -1));
        assert!(origin.nearby.len() < 4);
        // The closest player in 3D is outside these nine tiles.
        assert_eq!(origin.nearest(-0.5, 64.0, -0.5), Some(128.5 * 128.5));
        for size in [0, 1, 31, 32, positions.len()] {
            let index = roster(&positions[..size]);
            for x in [-129, -9, -8, -1, 0, 7, 8, 127] {
                let area = index.area(Vector2::new(x, -1));
                for offset in [-270.5, -18.5, 0.5, 15.5, 26.5, 291.5] {
                    let px = f64::from(x * 16) + offset;
                    for y in [-64.0, 64.0, 310.0] {
                        let expected = positions[..size]
                            .iter()
                            .map(|&(a, b, c)| {
                                (px - a) * (px - a) + (y - b) * (y - b) + (-0.5 - c) * (-0.5 - c)
                            })
                            .reduce(f64::min);
                        assert_eq!(area.nearest(px, y, -0.5), expected);
                    }
                }
            }
        }
    }

    #[tokio::test]
    async fn spawn_caps_keep_strict_radius_and_live_counts() -> std::io::Result<()> {
        let folder = tempfile::tempdir()?;
        let world = crate::entity::ai::test_support::world(&folder);
        let mut positions = vec![(119.5, 64.0, -8.0), (120.0, 64.0, -8.0)];
        positions.extend([(640.0, 64.0, 640.0); 32]);
        let caps = LocalMobCapCalculator {
            active_players: Some(Arc::new(roster(&positions))),
            ..Default::default()
        };
        let column = Vector2::new(-1, -1);
        let nearby = caps.get_players_near(&world, column);
        assert_eq!(&*nearby, &[0]);
        let category = &MobCategory::MONSTER;
        for _ in 0..category.max {
            assert!(caps.can_spawn_among(category, &nearby));
            caps.add_mob(column, &world, category);
        }
        assert!(!caps.can_spawn_among(category, &nearby));
        assert!(!caps.can_spawn(category, &world, column));
        caps.remove_mob(column, &world, category);
        assert!(caps.can_spawn_among(category, &nearby));
        world.level.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn sparse_spawn_queries_do_not_fill_a_per_chunk_cache() -> std::io::Result<()> {
        let folder = tempfile::tempdir()?;
        let world = crate::entity::ai::test_support::world(&folder);
        let mut positions: Vec<_> = (1..=48).map(|n| (f64::from(n * 640), 64.0, -9.0)).collect();
        positions.extend([(-8.5, 30.0, -8.0), (-8.0, 150.0, -8.0)]);
        let caps = LocalMobCapCalculator {
            active_players: Some(Arc::new(roster(&positions))),
            ..Default::default()
        };
        for x in -13..=12 {
            for z in -13..=12 {
                let column = Vector2::new(x, z);
                let nearby = caps.get_players_near(&world, column);
                let expected: Vec<_> = positions
                    .iter()
                    .enumerate()
                    .filter(|(_, (px, _, pz))| {
                        let dx = f64::from(x * 16 + 8) - px;
                        let dz = f64::from(z * 16 + 8) - pz;
                        dx * dx + dz * dz < 128.0 * 128.0
                    })
                    .map(|(id, _)| id as i32)
                    .collect();
                assert_eq!(&*nearby, expected.as_slice());
            }
        }
        assert!(caps.players_near_chunk.is_empty());
        world.level.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn crowded_spawn_queries_keep_all_players_and_recheck_caps() -> std::io::Result<()> {
        let folder = tempfile::tempdir()?;
        let world = crate::entity::ai::test_support::world(&folder);
        let caps = LocalMobCapCalculator {
            active_players: Some(Arc::new(roster(&[(8.0, 64.0, 8.0); 96]))),
            ..Default::default()
        };
        let category = &MobCategory::MONSTER;
        let column = Vector2::new(0, 0);
        let nearby = caps.get_players_near(&world, column);
        assert!(nearby.iter().copied().eq(0..96));
        for _ in 0..category.max {
            caps.add_mob(column, &world, category);
        }
        assert!(!caps.can_spawn_among(category, &nearby));
        if let Some(counts) = caps.player_mob_counts.get(&95) {
            counts.remove(category);
        }
        assert!(caps.can_spawn(category, &world, column));
        world.level.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn sampled_spawn_origins_follow_the_pinned_chunk_heightmap() -> std::io::Result<()> {
        let folder = tempfile::tempdir()?;
        let world = crate::entity::ai::test_support::world(&folder);
        let column = Vector2::new(-2, 1);
        let chunk = ChunkData::empty_sync(column.x, column.y);
        world.level.loaded_chunks.insert(column, chunk.clone());
        for x in 0..16 {
            for z in 0..16 {
                chunk.set_block_absolute_y(x, world.min_y, z, Block::STONE.default_state.id);
            }
        }
        let mut random = Xoroshiro::from_seed(19);
        let mut heights = [false; 2];
        for _ in 0..128 {
            let pos = sample_origin(world.min_y, column, &chunk, &mut random);
            assert_eq!(pos.chunk_and_chunk_relative_position().0, column);
            let height = (pos.0.y - world.min_y) as usize;
            heights[height] = true;
            let state = origin_state(&world, &chunk, pos);
            assert_eq!(state.id, world.get_block_state(&pos).id);
            assert_eq!(state.is_solid_block(), height == 0);
        }
        assert_eq!(heights, [true, true]);
        let outside = BlockPos::new(-16, world.min_y, 16);
        assert_eq!(
            origin_state(&world, &chunk, outside).id,
            world.get_block_state(&outside).id
        );
        world.level.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn spawn_passes_follow_the_selected_content() -> std::io::Result<()> {
        use crate::net::bedrock::mixed_content_session;
        for mode in ["none", "magma_cube", "pigs", "all"] {
            let root = tempfile::tempdir()?;
            crate::content::install_for_test(&root)?;
            let (server, world, _, client) = mixed_content_session(&root, mode).await;
            let mut state = SpawnState::empty();
            state.set_spawnable_chunk_count(289);
            world
                .level_time
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .load_from(1, 400);
            let categories = crate::world::spawn_list_for_tick(&world, &state, true, true);
            let expected = match mode {
                "none" | "magma_cube" => vec![&MobCategory::MONSTER],
                "pigs" => vec![&MobCategory::MONSTER, &MobCategory::CREATURE],
                _ => get_filtered_spawning_categories(&state, true, true, true),
            };
            assert_eq!(categories, expected, "{mode}");
            for kind in [
                &EntityType::BLAZE,
                &EntityType::WITHER_SKELETON,
                &EntityType::PILLAGER,
                &EntityType::GUARDIAN,
            ] {
                assert_eq!(world.allows_entity(kind), mode == "all");
            }
            assert!(crate::world::spawn_list_for_tick(&world, &state, false, false).is_empty());
            world.players.store(Arc::default());
            client.close().await;
            world.level.shutdown().await;
            server.stop();
        }
        Ok(())
    }

    #[tokio::test]
    async fn spawn_state_counts_entities_outside_active_chunks()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::entity::ai::test_support::world;

        let folder = tempfile::tempdir()?;
        let world = world(&folder);
        // The full census still includes entities outside the simulation area,
        // even when they cannot take a player's natural spawn slots.
        assert!(
            world
                .active_chunks
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_empty()
        );
        let entity = natural_monster(&world, &EntityType::ZOMBIE, Vector3::new(8.0, 64.0, 8.0));
        let entities = ArcCell::from_pointee(vec![entity]);

        let state = SpawnState::new(289, &entities, &world);

        assert_eq!(
            state.mob_category_counts.0[MobCategory::MONSTER.id].load(Relaxed),
            1
        );
        world.level.shutdown().await;
        Ok(())
    }

    #[test]
    fn potential_change_is_finite_beyond_i32_range() {
        let origin = BlockPos::new(0, 64, 0);
        for (far, distance) in [
            (BlockPos::new(46_342, 64, 0), 46_342.0),
            (
                BlockPos::new(40_000, 64, 40_000),
                40_000f64.hypot(40_000f64),
            ),
        ] {
            let change = PointCharge(far, 1.0).get_potential_change(&origin);

            assert_eq!(change, 1.0 / distance, "wrong potential for {far:?}");
        }
    }

    #[test]
    fn vanilla_spawn_floor_predicates_are_preserved() {
        for (block, entity_type, expected) in [
            (&Block::BEDROCK, &EntityType::CREEPER, false),
            (&Block::STONE, &EntityType::CREEPER, true),
            (&Block::GLASS, &EntityType::CREEPER, false),
            (&Block::OAK_LEAVES, &EntityType::OCELOT, true),
            (&Block::OAK_LEAVES, &EntityType::CREEPER, false),
            (&Block::ICE, &EntityType::POLAR_BEAR, true),
            (&Block::ICE, &EntityType::CREEPER, false),
            (&Block::MAGMA_BLOCK, &EntityType::BLAZE, true),
            (&Block::MAGMA_BLOCK, &EntityType::CREEPER, false),
            (&Block::JACK_O_LANTERN, &EntityType::CREEPER, true),
        ] {
            assert_eq!(
                is_valid_spawn_floor(block.default_state, entity_type),
                expected,
                "{}",
                block.name
            );
        }
    }
}
