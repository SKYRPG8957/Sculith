//! End Dragon fight manager. Handles the dragon lifecycle, end crystal
//! spawning, boss bar, gateway spawning, respawn sequence, and exit portal.
//!
//! Matches vanilla `net.minecraft.world.level.dimension.end.EnderDragonFight` behaviour
//! and `DragonRespawnStage`.

use std::sync::{Arc, Mutex};
use tracing::{debug, info};
use uuid::Uuid;

use sculith_data::{Block, entity::EntityType, world::WorldEvent};
use sculith_util::{
    math::{position::BlockPos, vector2::Vector2, vector3::Vector3},
    text::TextComponent,
};
use sculith_world::world::BlockFlags;

use super::{
    World,
    bossbar::{Bossbar, BossbarColor, BossbarDivisions, BossbarFlags},
};
use crate::entity::area_effect_cloud::AreaEffectCloudEntity;
use crate::entity::{Entity, EntityBase, decoration::end_crystal::EndCrystalEntity};

#[cfg(test)]
mod seed_tests;

// ── Constants (match vanilla exactly) ────────────────────────────────────────

pub const MAX_TICKS_BEFORE_DRAGON_RESPAWN: i32 = 1200;
pub const TIME_BETWEEN_CRYSTAL_SCANS: i32 = 100;
pub const TIME_BETWEEN_PLAYER_SCANS: i32 = 20;
pub const ARENA_SIZE_CHUNKS: i32 = 8;
pub const ARENA_TICKET_LEVEL: i32 = 9;
pub const GATEWAY_COUNT: usize = 20;
pub const GATEWAY_DISTANCE: f64 = 96.0;
pub const GATEWAY_Y: i32 = 75;
pub const DRAGON_SPAWN_Y: i32 = 128;
pub const ARENA_RADIUS: f64 = 192.0;
pub const EVENT_DISPLAY_NAME: &str = "entity.minecraft.ender_dragon";

// ── End Spike definition ─────────────────────────────────────────────────────

pub use sculith_world::generation::feature::features::end_spike::Spike as EndSpike;

// ── Respawn stage ─────────────────────────────────────────────────────────────

/// Mirrors vanilla `net.minecraft.world.level.dimension.end.DragonRespawnStage`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DragonRespawnStage {
    Start,
    PreparingToSummonPillars,
    SummoningPillars,
    SummoningDragon,
    End,
}

// Explosions synchronously call the damaged entity, including other crystals
// which call back into the fight. Only publish these actions after unlocking.
enum RitualEffect {
    Pillar(EndSpike, BlockPos, Uuid),
    Finish([Arc<dyn EntityBase>; 4]),
}

// ── DragonFight ───────────────────────────────────────────────────────────────

pub struct DragonFight {
    // ── Persistent state (SavedData in vanilla) ───────────────────────────────
    pub needs_state_scanning: bool,
    pub dragon_killed: bool,
    pub previously_killed: bool,
    pub respawn_stage: Option<DragonRespawnStage>,
    pub respawn_time: i32,
    pub dragon_uuid: Option<Uuid>,
    pub exit_portal_location: Option<BlockPos>,
    pub origin: BlockPos,
    pub gateways: Vec<i32>,
    pending_gateway: bool,
    arena: Option<super::end_chunks::EndChunks>,
    dragon_chunks: chunks::DragonChunks,
    legacy: legacy::Legacy,
    pub respawn_crystals: Vec<Uuid>,
    pub(crate) ritual_id: Option<Uuid>,
    ritual_columns: Option<chunks::RitualColumns>,

    // ── Transient counters & testing flags ────────────────────────────────────
    pub skip_arena_loaded_check: bool,
    pub alive_crystals: i32,
    ticks_since_dragon_seen: i32,
    ticks_since_crystals_scanned: i32,
    ticks_since_last_player_scan: i32,

    // ── Boss bar ──────────────────────────────────────────────────────────────
    bossbar_uuid: Uuid,
    bossbar_players: Vec<Uuid>,
}

/// A terrain ticket keeps the arena loaded, but the player simulation square
/// can be smaller than the dragon's orbit. Snapshot the fight once before the
/// parallel entity scan so its lock is never held while an actor ticks.
pub(super) struct ActiveDragon {
    uuid: Uuid,
    center: Vector2<i32>,
}

impl ActiveDragon {
    pub(super) fn snapshot(world: &World) -> Option<Self> {
        let fight = world
            .dragon_fight
            .as_ref()?
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let active = Self::for_fight(world, &fight)?;
        drop(fight);
        let dragon = world.get_entity_by_uuid(active.uuid)?;
        let base = dragon.get_entity();
        let chunk = base.chunk_pos.load();
        (base.entity_type == &EntityType::ENDER_DRAGON
            && !base.is_removed()
            && active.covers(chunk)
            && world.level.is_chunk_loaded(&chunk))
        .then_some(active)
    }

    fn for_fight(world: &World, fight: &DragonFight) -> Option<Self> {
        let uuid = fight.dragon_uuid?;
        if fight.dragon_killed
            || fight.respawn_stage.is_some()
            || (fight.arena.is_none() && !fight.skip_arena_loaded_check)
            || !fight.has_participant(world)
        {
            return None;
        }
        Some(Self {
            uuid,
            center: fight.origin.chunk_position(),
        })
    }

    const fn covers(&self, chunk: Vector2<i32>) -> bool {
        in_arena(self.center, chunk)
    }

    pub(super) fn includes(&self, actor: &dyn EntityBase, chunk: Vector2<i32>) -> bool {
        if !self.covers(chunk) {
            return false;
        }
        let base = actor.get_entity();
        if base.entity_type == &EntityType::ENDER_DRAGON {
            return base.entity_uuid == self.uuid;
        }
        if base.entity_type == &EntityType::DRAGON_FIREBALL {
            return actor
                .get_projectile_owner()
                .is_some_and(|owner| owner.uuid() == Some(self.uuid));
        }
        base.entity_type == &EntityType::AREA_EFFECT_CLOUD
            && actor
                .cast_any()
                .downcast_ref::<AreaEffectCloudEntity>()
                .is_some_and(|cloud| cloud.owner.uuid() == Some(self.uuid))
    }
}

const fn in_arena(center: Vector2<i32>, chunk: Vector2<i32>) -> bool {
    center.x.abs_diff(chunk.x) <= ARENA_SIZE_CHUNKS as u32
        && center.y.abs_diff(chunk.y) <= ARENA_SIZE_CHUNKS as u32
}

const fn on_spike(spike: &EndSpike, pos: Vector3<f64>) -> bool {
    let (x0, y0, z0, x1, y1, z1) = spike.top_bounding_box();
    pos.x >= x0 && pos.x <= x1 && pos.y >= y0 && pos.y <= y1 && pos.z >= z0 && pos.z <= z1
}

mod chunks;
mod legacy;
mod persistence;
pub(super) use persistence::Snapshot;

#[cfg(test)]
mod save_tests;

impl Default for DragonFight {
    fn default() -> Self {
        Self::new()
    }
}

impl DragonFight {
    #[must_use]
    pub fn new() -> Self {
        Self::new_with_seed(0, BlockPos::new(0, 0, 0))
    }

    #[must_use]
    pub fn new_with_seed(seed: u64, origin: BlockPos) -> Self {
        let gateways = Self::gateway_order(seed);

        Self {
            needs_state_scanning: true,
            dragon_killed: false,
            previously_killed: false,
            respawn_stage: None,
            respawn_time: 0,
            dragon_uuid: None,
            exit_portal_location: None,
            origin,
            gateways,
            pending_gateway: false,
            arena: None,
            dragon_chunks: chunks::DragonChunks::default(),
            legacy: legacy::Legacy::default(),
            respawn_crystals: Vec::new(),
            ritual_id: None,
            ritual_columns: None,
            skip_arena_loaded_check: false,
            alive_crystals: 0,
            ticks_since_dragon_seen: 0,
            ticks_since_crystals_scanned: 0,
            // Start above threshold so first tick with players triggers a scan
            ticks_since_last_player_scan: TIME_BETWEEN_PLAYER_SCANS + 1,
            bossbar_uuid: Uuid::new_v4(),
            bossbar_players: Vec::new(),
        }
    }

    fn gateway_order(seed: u64) -> Vec<i32> {
        use sculith_util::random::{RandomImpl, legacy_rand::LegacyRand};

        // Use the same shuffle for every seed, including a literal zero.
        let mut rng = LegacyRand::from_seed(seed);
        let mut order: Vec<i32> = (0..GATEWAY_COUNT as i32).collect();
        for i in (1..GATEWAY_COUNT).rev() {
            order.swap(i, rng.next_bounded_i32((i + 1) as i32) as usize);
        }
        order
    }

    pub fn init(&mut self, seed: u64, origin: BlockPos) {
        self.arena = None;
        self.ritual_columns = None;
        self.dragon_chunks = chunks::DragonChunks::default();
        self.origin = origin;
        if self.needs_state_scanning && self.gateways.len() == GATEWAY_COUNT {
            self.gateways = Self::gateway_order(seed);
        }
    }

    pub const fn skip_arena_loaded_check(&mut self) {
        self.skip_arena_loaded_check = true;
    }

    /// The historical seed-zero layout, retained for existing worlds and plugins.
    #[must_use]
    pub fn get_spikes() -> [EndSpike; 10] {
        sculith_world::generation::feature::features::end_spike::EndSpikeFeature::get_spikes_for_seed(0)
    }

    fn arena_spikes(world: &World) -> [EndSpike; 10] {
        use sculith_world::generation::feature::features::end_spike::EndSpikeFeature;

        let seed = world.level.seed.0;
        let mut spikes = EndSpikeFeature::get_spikes_for_seed(seed);
        if seed != 0 {
            // A partly explored End can contain both layouts. Never load a chunk
            // under the fight lock. The physical cap wins over a predicted height.
            let capped = |spike: &EndSpike| {
                let pos = BlockPos::new(spike.center_x, spike.height, spike.center_z);
                world
                    .get_block_state_id_if_loaded(&pos)
                    .is_some_and(|id| id.to_block() == &Block::BEDROCK)
            };
            for (spike, old) in spikes.iter_mut().zip(Self::get_spikes()) {
                if spike.height != old.height && !capped(spike) && capped(&old) {
                    *spike = old;
                }
            }
        }
        spikes
    }

    // ── Main tick ─────────────────────────────────────────────────────────────

    fn has_participant(&self, world: &World) -> bool {
        world.players.load().iter().any(|player| {
            !player.is_spectator()
                && player.living_entity.is_alive()
                && self.bossbar_players.contains(&player.gameprofile.id)
                && self.in_range(player.get_entity().pos.load())
        })
    }

    pub fn tick(fight_mutex: &Mutex<Self>, world: &Arc<World>) {
        let mut fight = fight_mutex
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        if !world.allows_entity(&EntityType::ENDER_DRAGON) {
            fight.arena = None;
            fight.ritual_columns = None;
            fight.dragon_chunks.suspend();
            fight.legacy.suspend();
            return;
        }
        // 1. Update boss-bar recipients every 20 ticks
        fight.ticks_since_last_player_scan += 1;
        if fight.ticks_since_last_player_scan >= TIME_BETWEEN_PLAYER_SCANS {
            fight.update_players(world);
            fight.ticks_since_last_player_scan = 0;
        }

        // Nothing to do without nearby players
        if fight.bossbar_players.is_empty()
            || (fight.respawn_stage.is_some()
                && !fight.skip_arena_loaded_check
                && world.players.load().is_empty())
        {
            fight.arena = None;
            fight.ritual_columns = None;
            fight.dragon_chunks.suspend();
            fight.legacy.suspend();
            return;
        }

        // Include the ring of gateways (96 blocks) even at short view distances.
        // Release the ticket at the first player scan that finds nobody here.
        if !fight.skip_arena_loaded_check && fight.arena.is_none() {
            fight.arena = Some(super::end_chunks::EndChunks::request(
                &world.level,
                fight.origin.chunk_position(),
                ARENA_SIZE_CHUNKS as u8,
            ));
        }
        if !fight.is_arena_loaded(world) {
            return;
        }

        if fight.needs_state_scanning && fight.recovering_legacy(world) {
            return;
        }
        if let Some(active) = ActiveDragon::for_fight(world, &fight) {
            if fight.dragon_chunks.restoring(world, &active) {
                return;
            }
        } else {
            fight.dragon_chunks.suspend();
            // Spectators and stale boss-bar recipients must not age out a
            // parked dragon before a participant can restore it.
            if fight.dragon_uuid.is_some() && !fight.dragon_killed {
                return;
            }
        }

        // 2. One-time state scan on the first populated tick
        if fight.needs_state_scanning {
            fight.scan_state(world);
            fight.needs_state_scanning = false;
        }

        if fight.pending_gateway {
            fight.spawn_new_gateway(world);
        }

        // 3. Respawn sequence
        if let Some(stage) = fight.respawn_stage {
            let effect = fight.tick_respawn_stage(world, stage);
            drop(fight);
            if let Some(effect) = effect {
                effect.apply(fight_mutex, world);
            }
            return;
        }

        // 4. Normal fight ticking
        if !fight.dragon_killed {
            fight.ticks_since_dragon_seen += 1;
            if fight.dragon_uuid.is_none()
                || fight.ticks_since_dragon_seen >= MAX_TICKS_BEFORE_DRAGON_RESPAWN
            {
                fight.find_or_create_dragon(world);
                fight.ticks_since_dragon_seen = 0;
            }

            fight.ticks_since_crystals_scanned += 1;
            if fight.ticks_since_crystals_scanned >= TIME_BETWEEN_CRYSTAL_SCANS {
                fight.update_crystal_count(world);
                fight.ticks_since_crystals_scanned = 0;
            }
        }
    }

    // ── State scanning ────────────────────────────────────────────────────────

    pub fn scan_state(&mut self, world: &Arc<World>) {
        info!("Scanning for legacy world dragon fight...");

        let active_portal_exists = Self::has_active_exit_portal(world);
        // Legacy Sculith saves had no record of which gateways had opened.
        self.gateways
            .retain(|&slot| world.get_block(&Self::gateway_position(slot)) != &Block::END_GATEWAY);

        if active_portal_exists {
            info!("Found that the dragon has been killed in this world already.");
            self.previously_killed = true;
        } else {
            info!("Found that the dragon has not yet been killed in this world.");
            self.previously_killed = false;
            if self.find_exit_portal(world).is_none() {
                self.spawn_exit_portal(world, false);
            }
            // An old fight may have both unloaded and destroyed crystals.
            // Only create a new set when there is no evidence it ever began.
            if self.dragon_uuid.is_none() && !self.legacy.had_crystals {
                self.spawn_crystals(world);
            }
        }

        let existing = self
            .arena_dragon(world)
            .map(|entity| (entity.get_entity().entity_uuid, entity));

        match existing {
            Some((uuid, _entity)) if !active_portal_exists => {
                info!("Found that there's a dragon still alive ({:?})", uuid);
                self.dragon_uuid = Some(uuid);
                self.dragon_killed = false;
            }
            Some((uuid, entity)) => {
                info!(
                    "Found that there's a dragon still alive ({:?}), but we have an active portal. Removing it.",
                    uuid
                );
                entity.get_entity().remove();
                self.dragon_uuid = None;
                self.dragon_killed = true;
            }
            None => {
                self.dragon_killed = true;
            }
        }

        if !self.previously_killed && self.dragon_killed {
            self.dragon_killed = false;
        }
    }

    /// Checks whether an active exit portal (`EndPortalBlockEntity`) exists within an 8-chunk radius
    /// of the origin, matching vanilla's `hasActiveExitPortal`.
    pub fn has_active_exit_portal(world: &Arc<World>) -> bool {
        for cx in -8i32..=8 {
            for cz in -8i32..=8 {
                let entities = world
                    .block_entities
                    .get(&Vector2::new(cx, cz))
                    .map(|m| m.values().cloned().collect::<Vec<_>>());
                if let Some(list) = entities {
                    for be in list {
                        if be
                            .as_any()
                            .is::<crate::block::entities::end_portal::EndPortalBlockEntity>()
                        {
                            return true;
                        }
                    }
                }
            }
        }
        false
    }

    // ── Exit portal pattern & discovery ───────────────────────────────────────

    fn matches_exit_portal_pattern(world: &Arc<World>, pos: BlockPos) -> bool {
        let check = |dx: i32, dy: i32, dz: i32| -> bool {
            let p = BlockPos::new(pos.0.x + dx, pos.0.y + dy, pos.0.z + dz);
            world.get_block(&p) == &Block::BEDROCK
        };

        // Central pillar (height 4: dy 0..=3)
        for dy in 0..=3 {
            if !check(0, dy, 0) {
                return false;
            }
        }

        // Rim at dy = 0
        for dx in -1..=1 {
            if !check(dx, 0, -3) || !check(dx, 0, 3) {
                return false;
            }
        }
        if !check(-2, 0, -2) || !check(2, 0, -2) || !check(-2, 0, 2) || !check(2, 0, 2) {
            return false;
        }
        if !check(-3, 0, -1)
            || !check(3, 0, -1)
            || !check(-3, 0, 0)
            || !check(3, 0, 0)
            || !check(-3, 0, 1)
            || !check(3, 0, 1)
        {
            return false;
        }

        // Bowl at dy = -1
        for dx in -1..=1 {
            if !check(dx, -1, -2) || !check(dx, -1, 2) {
                return false;
            }
        }
        for dz in -1..=1 {
            for dx in -2..=2 {
                if !check(dx, -1, dz) {
                    return false;
                }
            }
        }

        true
    }

    pub fn find_exit_portal(&mut self, world: &Arc<World>) -> Option<BlockPos> {
        if let Some(loc) = self.exit_portal_location
            && Self::matches_exit_portal_pattern(world, loc)
        {
            return Some(loc);
        }

        let origin_chunk_x = self.origin.0.x >> 4;
        let origin_chunk_z = self.origin.0.z >> 4;

        for cx in (-8 + origin_chunk_x)..=(8 + origin_chunk_x) {
            for cz in (-8 + origin_chunk_z)..=(8 + origin_chunk_z) {
                let entities = world
                    .block_entities
                    .get(&Vector2::new(cx, cz))
                    .map(|m| m.iter().map(|(p, be)| (*p, be.clone())).collect::<Vec<_>>());
                if let Some(list) = entities {
                    for (pos, be) in list {
                        if be
                            .as_any()
                            .is::<crate::block::entities::end_portal::EndPortalBlockEntity>()
                            || world.get_block(&pos) == &Block::END_PORTAL
                        {
                            let candidate = BlockPos::new(pos.0.x, pos.0.y, pos.0.z);
                            if Self::matches_exit_portal_pattern(world, candidate) {
                                self.exit_portal_location = Some(candidate);
                                return Some(candidate);
                            }
                        }
                    }
                }
            }
        }

        let top_y = world
            .get_top_block(Vector2::new(self.origin.0.x, self.origin.0.z))
            .max(100);
        for y in (40..=top_y).rev() {
            let candidate = BlockPos::new(self.origin.0.x, y, self.origin.0.z);
            if Self::matches_exit_portal_pattern(world, candidate) {
                self.exit_portal_location = Some(candidate);
                return Some(candidate);
            }
        }

        None
    }

    #[must_use]
    pub fn is_arena_loaded(&self, world: &Arc<World>) -> bool {
        if self.skip_arena_loaded_check {
            return true;
        }
        let center_chunk_x = self.origin.0.x >> 4;
        let center_chunk_z = self.origin.0.z >> 4;
        for dx in -ARENA_SIZE_CHUNKS..=ARENA_SIZE_CHUNKS {
            for dz in -ARENA_SIZE_CHUNKS..=ARENA_SIZE_CHUNKS {
                let cp = Vector2::new(center_chunk_x + dx, center_chunk_z + dz);
                if !world.level.is_chunk_loaded(&cp) {
                    return false;
                }
            }
        }
        true
    }

    // ── Dragon lifecycle ──────────────────────────────────────────────────────

    fn arena_dragon(&self, world: &World) -> Option<Arc<dyn EntityBase>> {
        let center = self.origin.chunk_position();
        world
            .entities
            .load()
            .iter()
            .filter(|actor| {
                let base = actor.get_entity();
                base.entity_type == &EntityType::ENDER_DRAGON
                    && !base.is_removed()
                    && in_arena(center, base.chunk_pos.load())
            })
            .max_by_key(|actor| self.dragon_uuid == Some(actor.get_entity().entity_uuid))
            .cloned()
    }

    pub fn find_or_create_dragon(&mut self, world: &Arc<World>) {
        if let Some(actor) = self.arena_dragon(world) {
            debug!("Haven't seen our dragon, but found another one to use.");
            self.dragon_uuid = Some(actor.get_entity().entity_uuid);
            self.ticks_since_dragon_seen = 0;
        } else {
            debug!("Haven't seen the dragon, respawning it");
            self.create_new_dragon(world);
        }
    }

    pub fn create_new_dragon(&mut self, world: &Arc<World>) -> Option<Uuid> {
        if !world.allows_entity(&EntityType::ENDER_DRAGON) {
            return None;
        }
        if !self.previously_killed && self.find_exit_portal(world).is_none() {
            self.spawn_exit_portal(world, false);
        }

        let uuid = Uuid::new_v4();
        let spawn_y = self.origin.0.y + DRAGON_SPAWN_Y;
        let position = Vector3::new(
            self.origin.0.x as f64 + 0.5,
            spawn_y as f64,
            self.origin.0.z as f64 + 0.5,
        );
        let dragon =
            crate::entity::r#type::from_type(&EntityType::ENDER_DRAGON, position, world, uuid);

        if let Some(dragon_entity) = dragon
            .cast_any()
            .downcast_ref::<crate::entity::boss::ender_dragon::EnderDragonEntity>(
        ) {
            dragon_entity.set_fight_origin(self.exit_portal_location.unwrap_or(self.origin));
        }

        world.spawn_entity_non_save(dragon);
        world.get_entity_by_uuid(uuid)?;
        self.dragon_uuid = Some(uuid);
        self.dragon_chunks.last = Some(self.origin.chunk_position());
        self.dragon_killed = false;
        info!("Spawned ender dragon {:?}.", uuid);
        Some(uuid)
    }

    pub fn update_dragon(
        &mut self,
        world: &Arc<World>,
        dragon_uuid: Uuid,
        health: f32,
        max_health: f32,
        custom_name: Option<&TextComponent>,
    ) {
        if Some(dragon_uuid) != self.dragon_uuid {
            return;
        }

        self.ticks_since_dragon_seen = 0;
        let fraction = if max_health > 0.0 {
            (health / max_health).clamp(0.0, 1.0)
        } else {
            0.0
        };
        self.update_bossbar_health(world, fraction);

        if let Some(name) = custom_name {
            self.update_bossbar_title(world, name);
        }

        if let Some(loc) = self.exit_portal_location
            && let Some(dragon_uuid) = self.dragon_uuid
            && let Some(e) = world
                .entities
                .load()
                .iter()
                .find(|e| e.get_entity().entity_uuid == dragon_uuid)
            && let Some(dragon) = e
                .cast_any()
                .downcast_ref::<crate::entity::boss::ender_dragon::EnderDragonEntity>()
        {
            dragon.set_fight_origin(loc);
        }
    }

    pub fn set_dragon_killed(&mut self, world: &Arc<World>, killed_uuid: Uuid) {
        if self.dragon_killed || self.dragon_uuid.is_some_and(|id| id != killed_uuid) {
            return;
        }

        self.update_bossbar_health(world, 0.0);
        self.remove_all_bossbar(world);

        // Activate the exit portal.
        self.spawn_exit_portal(world, true);

        // Spawn a new end gateway.
        self.spawn_new_gateway(world);

        // Place the dragon egg on the first kill.
        if !self.previously_killed {
            let podium_pos = self.exit_portal_location.unwrap_or(self.origin);
            let egg_pos = BlockPos::new(podium_pos.0.x, podium_pos.0.y + 4, podium_pos.0.z);
            world.set_block_state(
                &egg_pos,
                Block::DRAGON_EGG.default_state.id,
                BlockFlags::NOTIFY_LISTENERS,
            );
        }

        self.previously_killed = true;
        self.dragon_killed = true;
        self.dragon_uuid = None;
        self.dragon_chunks = chunks::DragonChunks::default();
    }

    pub fn update_crystal_count(&mut self, world: &Arc<World>) {
        self.ticks_since_crystals_scanned = 0;
        self.alive_crystals = 0;

        let spikes = Self::arena_spikes(world);
        let entities = world.entities.load();

        for spike in &spikes {
            let (min_x, min_y, min_z, max_x, max_y, max_z) = spike.top_bounding_box();
            for entity in entities.iter() {
                if entity.get_entity().entity_type == &EntityType::END_CRYSTAL {
                    let pos = entity.get_entity().pos.load();
                    if pos.x >= min_x
                        && pos.x <= max_x
                        && pos.y >= min_y
                        && pos.y <= max_y
                        && pos.z >= min_z
                        && pos.z <= max_z
                    {
                        self.alive_crystals += 1;
                    }
                }
            }
        }

        debug!("Found {} end crystals still alive.", self.alive_crystals);
    }

    // ── Crystal destruction ───────────────────────────────────────────────────

    pub fn on_crystal_destroyed(&mut self, world: &Arc<World>, crystal_uuid: Uuid) {
        if self.respawn_stage.is_some() && self.respawn_crystals.contains(&crystal_uuid) {
            self.abort_respawn_sequence(world);
        } else {
            self.update_crystal_count(world);
        }
    }

    pub fn abort_respawn_sequence(&mut self, world: &Arc<World>) {
        debug!("Aborting dragon respawn sequence.");
        for id in self.respawn_crystals.drain(..) {
            if let Some(entity) = world.get_entity_by_uuid(id)
                && let Some(crystal) = entity.cast_any().downcast_ref::<EndCrystalEntity>()
            {
                crystal.set_beam_target(None);
            }
        }
        self.respawn_stage = None;
        self.ritual_id = None;
        self.respawn_time = 0;
        self.reset_spike_crystals(world);
        self.ritual_columns = None;
        self.spawn_exit_portal(world, true);
    }

    // ── Respawn sequence ──────────────────────────────────────────────────────

    pub fn try_respawn(&mut self, world: &Arc<World>) {
        if !self.dragon_killed || self.respawn_stage.is_some() || !Self::ritual_enabled(world) {
            return;
        }

        let mut location = self.exit_portal_location;
        if location.is_none() {
            debug!("Tried to respawn, but need to find the portal first.");
            if let Some(found) = self.find_exit_portal(world) {
                debug!("Found the exit portal & saved its location for next time.");
                location = Some(found);
            } else {
                debug!("Couldn't find a portal, so we made one.");
                self.spawn_exit_portal(world, true);
                location = self.exit_portal_location;
            }
        }

        let Some(portal_loc) = location else {
            return;
        };

        let center = BlockPos::new(portal_loc.0.x, portal_loc.0.y + 1, portal_loc.0.z);
        let offsets = [
            (0, -3), // North
            (0, 3),  // South
            (-3, 0), // West
            (3, 0),  // East
        ];

        let entities = world.entities.load();
        let mut crystals = Vec::new();

        for (dx, dz) in offsets {
            let target_pos = BlockPos::new(center.0.x + dx, center.0.y, center.0.z + dz);
            let found = entities.iter().find(|e| {
                if !e.cast_any().is::<EndCrystalEntity>() || e.get_entity().is_removed() {
                    return false;
                }
                let pos = e.get_entity().pos.load();
                (pos.x - (target_pos.0.x as f64 + 0.5)).abs() < 1.5
                    && (pos.y - target_pos.0.y as f64).abs() < 1.5
                    && (pos.z - (target_pos.0.z as f64 + 0.5)).abs() < 1.5
            });

            if let Some(crystal) = found {
                crystals.push(crystal.get_entity().entity_uuid);
            } else {
                return;
            }
        }

        debug!("Found all crystals, respawning dragon.");
        self.respawn_dragon(world, crystals);
    }

    fn ritual_enabled(world: &World) -> bool {
        world.allows_entity(&EntityType::END_CRYSTAL)
            && world.allows_entity(&EntityType::ENDER_DRAGON)
    }

    fn ritual_crystals(world: &World, ids: &[Uuid]) -> Option<[Arc<dyn EntityBase>; 4]> {
        let [north, south, west, east] = ids else {
            return None;
        };
        let crystals = [
            world.get_entity_by_uuid(*north)?,
            world.get_entity_by_uuid(*south)?,
            world.get_entity_by_uuid(*west)?,
            world.get_entity_by_uuid(*east)?,
        ];
        for (index, entity) in crystals.iter().enumerate() {
            if ids[..index].contains(&ids[index])
                || entity.get_entity().is_removed()
                || !entity.cast_any().is::<EndCrystalEntity>()
            {
                return None;
            }
        }
        Some(crystals)
    }

    pub fn respawn_dragon(&mut self, world: &Arc<World>, crystals: Vec<Uuid>) {
        if !self.dragon_killed
            || self.respawn_stage.is_some()
            || !Self::ritual_enabled(world)
            || Self::ritual_crystals(world, &crystals).is_none()
        {
            return;
        }

        if let Some(loc) = self.find_exit_portal(world).or(self.exit_portal_location) {
            for dy in -1i32..=4 {
                for dx in -3i32..=3 {
                    for dz in -3i32..=3 {
                        let p = BlockPos::new(loc.0.x + dx, loc.0.y + dy, loc.0.z + dz);
                        let b = world.get_block(&p);
                        if b == &Block::BEDROCK || b == &Block::END_PORTAL {
                            world.set_block_state(
                                &p,
                                Block::END_STONE.default_state.id,
                                BlockFlags::NOTIFY_ALL,
                            );
                        }
                    }
                }
            }
        }

        self.respawn_stage = Some(DragonRespawnStage::Start);
        self.ritual_id = Some(Uuid::new_v4());
        self.ritual_columns = None;
        self.respawn_time = 0;
        self.spawn_exit_portal(world, false);
        self.respawn_crystals = crystals;
    }

    pub fn set_respawn_stage(&mut self, world: &Arc<World>, stage: DragonRespawnStage) {
        if self.respawn_stage.is_none() {
            tracing::warn!("Dragon respawn isn't in progress, can't skip ahead in the animation.");
            return;
        }

        self.respawn_time = 0;
        if stage == DragonRespawnStage::End {
            if self.create_new_dragon(world).is_none() {
                self.abort_respawn_sequence(world);
                return;
            }
            self.respawn_stage = None;
            self.ritual_id = None;
            self.respawn_crystals.clear();
            self.reset_spike_crystals(world);
            self.ritual_columns = None;
            self.update_crystal_count(world);
            // Nearby players have been tracked since the kill, without a bar.
            for player in world.players.load().iter() {
                if self.bossbar_players.contains(&player.gameprofile.id) {
                    player.send_bossbar(&self.make_bossbar());
                }
            }
        } else {
            self.respawn_stage = Some(stage);
        }
    }

    // Portal tickets keep terrain resident, but the last viewer can leave
    // before the next boss-bar scan and retire the entity chunks. A missing
    // UUID only proves loss when the possible pedestal chunks are active.
    fn lost_ritual_crystal(&self, world: &World) -> bool {
        if self.skip_arena_loaded_check {
            return true;
        }
        let Some(center) = self.exit_portal_location else {
            return true;
        };
        // Activation publishes chunk.live before adding its actors to the
        // registry. Sample both under the residency gate, without waiting
        // or retaining it through portal changes and plugin callbacks.
        let Ok(_snapshot) = world.entity_chunk_changes.snapshot.try_write() else {
            return false;
        };
        chunks::pedestal_columns(center).all(|pos| {
            world
                .level
                .try_with_watched_entity_chunk(pos, |chunk| {
                    chunk.live.load(std::sync::atomic::Ordering::Relaxed)
                }) == Some(true)
        }) && Self::ritual_crystals(world, &self.respawn_crystals).is_none()
    }

    fn ritual_columns_ready(&mut self, world: &Arc<World>) -> bool {
        let Some(portal) = self.exit_portal_location else {
            self.abort_respawn_sequence(world);
            return false;
        };
        self.ritual_columns
            .get_or_insert_with(|| chunks::RitualColumns::request(world, portal))
            .ready(world)
    }

    // Older fights saved the animation cursor but omitted crystal metadata.
    // Rebuild only the effects of completed ticks, without replaying a blast.
    fn restore_ritual_beams(
        world: &World,
        stage: DragonRespawnStage,
        time: i32,
        origin: BlockPos,
        ritual: Uuid,
        crystals: &[Arc<dyn EntityBase>; 4],
    ) {
        let spikes = Self::arena_spikes(world);
        let top = |spike: &EndSpike| BlockPos::new(spike.center_x, spike.height + 1, spike.center_z);
        let (completed, target) = match stage {
            DragonRespawnStage::Start => return,
            DragonRespawnStage::PreparingToSummonPillars => (0, origin),
            DragonRespawnStage::SummoningPillars => {
                let elapsed = time.clamp(0, 400) as usize;
                let target = elapsed
                    .checked_sub(1)
                    .and_then(|last| spikes.get(last / 40))
                    .map_or(origin, top);
                (elapsed / 40, target)
            }
            DragonRespawnStage::SummoningDragon | DragonRespawnStage::End => (spikes.len(), origin),
        };
        for actor in crystals {
            if let Some(crystal) = actor.cast_any().downcast_ref::<EndCrystalEntity>() {
                crystal.aim_ritual_beam(Some(target), ritual, false);
            }
        }
        if completed == 0 {
            return;
        }
        for actor in world.entities.load().iter() {
            if let Some(crystal) = actor.cast_any().downcast_ref::<EndCrystalEntity>()
                && !actor.get_entity().is_removed()
                && spikes.iter().take(completed).any(|spike| {
                    actor.get_entity().block_pos.load() == top(spike)
                })
            {
                crystal.set_show_bottom(true);
                crystal.set_invulnerable(true);
                crystal.aim_ritual_beam(Some(origin), ritual, true);
            }
        }
    }

    fn tick_respawn_stage(
        &mut self,
        world: &Arc<World>,
        stage: DragonRespawnStage,
    ) -> Option<RitualEffect> {
        if !self.skip_arena_loaded_check && !self.ritual_columns_ready(world) {
            return None;
        }
        let Some(crystals) = Self::ritual_crystals(world, &self.respawn_crystals) else {
            if self.lost_ritual_crystal(world) {
                self.abort_respawn_sequence(world);
            }
            return None;
        };
        // Stage changes reset the counter. Increment the old stage first so that
        // tick zero still runs for the first pillar and the final ascent.
        let time = self.respawn_time;
        self.respawn_time = time.saturating_add(1);
        let origin = BlockPos::new(
            self.origin.0.x,
            self.origin.0.y + DRAGON_SPAWN_Y,
            self.origin.0.z,
        );
        let ritual = if let Some(id) = self.ritual_id {
            id
        } else {
            let id = Uuid::new_v4();
            Self::restore_ritual_beams(world, stage, time, origin, id, &crystals);
            self.ritual_id = Some(id);
            id
        };
        let aim = |target| {
            for entity in &crystals {
                if let Some(crystal) = entity.cast_any().downcast_ref::<EndCrystalEntity>() {
                    crystal.aim_ritual_beam(target, ritual, false);
                }
            }
        };
        match stage {
            DragonRespawnStage::Start => {
                aim(Some(origin));
                self.set_respawn_stage(world, DragonRespawnStage::PreparingToSummonPillars);
            }
            DragonRespawnStage::PreparingToSummonPillars => {
                if time >= 100 {
                    self.set_respawn_stage(world, DragonRespawnStage::SummoningPillars);
                } else if matches!(time, 0 | 50..=52 | 95..) {
                    world.sync_world_event(WorldEvent::AnimationDragonSummonRoar, origin, 0);
                }
            }
            DragonRespawnStage::SummoningPillars => {
                if matches!(time % 40, 0 | 39) {
                    let index = (time / 40) as usize;
                    if let Some(&spike) = Self::arena_spikes(world).get(index) {
                        if time % 40 == 0 {
                            aim(Some(BlockPos::new(
                                spike.center_x,
                                spike.height + 1,
                                spike.center_z,
                            )));
                        } else {
                            return Some(RitualEffect::Pillar(spike, origin, ritual));
                        }
                    } else {
                        self.set_respawn_stage(world, DragonRespawnStage::SummoningDragon);
                    }
                }
            }
            DragonRespawnStage::SummoningDragon => {
                if time >= 100 {
                    self.set_respawn_stage(world, DragonRespawnStage::End);
                    if self.dragon_uuid.is_some() {
                        aim(None);
                        return Some(RitualEffect::Finish(crystals));
                    }
                } else if time == 0 {
                    aim(Some(origin));
                } else if !(5..80).contains(&time) {
                    world.sync_world_event(WorldEvent::AnimationDragonSummonRoar, origin, 0);
                }
            }
            DragonRespawnStage::End => {}
        }
        None
    }

    fn regenerate_spike(world: &Arc<World>, spike: &EndSpike, target: BlockPos, ritual: Uuid) {
        // Mirror the world generator's radius and replace only missing obsidian.
        let radius = spike.radius;
        for dx in -radius..=radius {
            for dz in -radius..=radius {
                if dx * dx + dz * dz > radius * radius + 1 {
                    continue;
                }
                for y in world.min_y..spike.height {
                    let pos = BlockPos::new(spike.center_x + dx, y, spike.center_z + dz);
                    if world.get_block_state(&pos).is_air() {
                        world.set_block_state(
                            &pos,
                            Block::OBSIDIAN.default_state.id,
                            BlockFlags::NOTIFY_LISTENERS,
                        );
                    }
                }
            }
        }
        let bedrock_pos = BlockPos::new(spike.center_x, spike.height, spike.center_z);
        world.set_block_state(
            &bedrock_pos,
            Block::BEDROCK.default_state.id,
            BlockFlags::NOTIFY_ALL,
        );

        let fire_pos = BlockPos::new(spike.center_x, spike.height + 1, spike.center_z);
        world.set_block_state(
            &fire_pos,
            Block::FIRE.default_state.id,
            BlockFlags::NOTIFY_ALL,
        );

        if spike.guarded {
            for dy in 0i32..=3 {
                for dx in -2i32..=2 {
                    for dz in -2i32..=2 {
                        let x_wall = dx.abs() == 2;
                        let z_wall = dz.abs() == 2;
                        let on_top = dy == 3;
                        if !x_wall && !z_wall && !on_top {
                            continue;
                        }
                        let x_edge = x_wall || on_top;
                        let z_edge = z_wall || on_top;

                        let mut props =
                            sculith_data::block_properties::OakFenceLikeProperties::default(
                                &Block::IRON_BARS,
                            );
                        props.north = x_edge && dz != 2;
                        props.south = x_edge && dz != -2;
                        props.west = z_edge && dx != 2;
                        props.east = z_edge && dx != -2;

                        let bar_state = props.to_state_id(&Block::IRON_BARS);
                        world.set_block_state(
                            &BlockPos::new(
                                spike.center_x + dx,
                                spike.height + dy,
                                spike.center_z + dz,
                            ),
                            bar_state,
                            BlockFlags::NOTIFY_ALL,
                        );
                    }
                }
            }
        }

        // A protected crystal can survive the pillar blast. Reuse it instead
        // of creating two healing sources at exactly the same coordinates.
        let existing = world
            .entities
            .load()
            .iter()
            .find(|actor| {
                actor.get_entity().entity_type == &EntityType::END_CRYSTAL
                    && !actor.get_entity().is_removed()
                    && actor.get_entity().block_pos.load() == fire_pos
            })
            .cloned();
        if let Some(actor) = existing
            && let Some(crystal) = actor.cast_any().downcast_ref::<EndCrystalEntity>()
        {
            crystal.set_show_bottom(true);
            crystal.set_invulnerable(true);
            crystal.aim_ritual_beam(Some(target), ritual, true);
            return;
        }

        let entity = Entity::new(
            world.clone(),
            Vector3::new(
                spike.center_x as f64 + 0.5,
                (spike.height + 1) as f64,
                spike.center_z as f64 + 0.5,
            ),
            &EntityType::END_CRYSTAL,
        );
        let crystal = Arc::new(EndCrystalEntity::new(entity));
        crystal.set_show_bottom(true);
        crystal.set_invulnerable(true);
        crystal.aim_ritual_beam(Some(target), ritual, true);
        world.spawn_entity_non_save(crystal);
    }

    pub fn reset_spike_crystals(&self, world: &Arc<World>) {
        let spikes = Self::arena_spikes(world);
        let entities = world.entities.load();

        for spike in &spikes {
            let (min_x, min_y, min_z, max_x, max_y, max_z) = spike.top_bounding_box();
            for entity in entities.iter() {
                if entity.get_entity().entity_type == &EntityType::END_CRYSTAL {
                    let p = entity.get_entity().pos.load();
                    if p.x >= min_x
                        && p.x <= max_x
                        && p.y >= min_y
                        && p.y <= max_y
                        && p.z >= min_z
                        && p.z <= max_z
                        && let Some(crystal) = entity.cast_any().downcast_ref::<EndCrystalEntity>()
                    {
                        crystal.set_invulnerable(false);
                        crystal.set_beam_target(None);
                    }
                }
            }
        }
    }

    // ── Gateway spawning ──────────────────────────────────────────────────────

    pub fn remove_all_gateways(&mut self) {
        self.gateways.clear();
        self.pending_gateway = false;
    }

    fn gateway_position(gateway: i32) -> BlockPos {
        let angle = 2.0
            * (-std::f64::consts::PI
                + (std::f64::consts::PI / GATEWAY_COUNT as f64) * f64::from(gateway));
        BlockPos::new(
            (GATEWAY_DISTANCE * angle.cos()).floor() as i32,
            GATEWAY_Y,
            (GATEWAY_DISTANCE * angle.sin()).floor() as i32,
        )
    }

    pub fn spawn_new_gateway(&mut self, world: &Arc<World>) {
        let Some(&slot) = self.gateways.last() else {
            self.pending_gateway = false;
            return;
        };
        let pos = Self::gateway_position(slot);
        self.pending_gateway = true;
        // The frame can straddle four chunks, including at the cardinal points.
        for dx in [-1, 1] {
            for dz in [-1, 1] {
                let column = BlockPos::new(pos.0.x + dx, pos.0.y, pos.0.z + dz).chunk_position();
                if !world.level.is_chunk_loaded(&column) {
                    return;
                }
            }
        }
        Self::spawn_new_gateway_at(world, pos);
        if world.get_block(&pos) == &Block::END_GATEWAY
            && world.get_block_entity(&pos).is_some_and(|b| {
                b.as_any()
                    .is::<crate::block::entities::end_gateway::EndGatewayBlockEntity>()
            })
        {
            self.gateways.pop();
            self.pending_gateway = false;
        }
    }

    pub fn spawn_new_gateway_at(world: &Arc<World>, pos: BlockPos) {
        world.sync_world_event(WorldEvent::AnimationEndGatewaySpawn, pos, 0);

        for dx in -1i32..=1 {
            for dy in -2i32..=2 {
                for dz in -1i32..=1 {
                    let same_x = dx == 0;
                    let same_y = dy == 0;
                    let same_z = dz == 0;
                    let end = dy.abs() == 2;
                    let target = BlockPos::new(pos.0.x + dx, pos.0.y + dy, pos.0.z + dz);

                    if same_x && same_y && same_z {
                        world.set_block_state(
                            &target,
                            Block::END_GATEWAY.default_state.id,
                            BlockFlags::NOTIFY_LISTENERS,
                        );
                    } else if same_y {
                        world.set_block_state(
                            &target,
                            Block::AIR.default_state.id,
                            BlockFlags::NOTIFY_LISTENERS,
                        );
                    } else if (end && same_x && same_z) || ((same_x || same_z) && !end) {
                        world.set_block_state(
                            &target,
                            Block::BEDROCK.default_state.id,
                            BlockFlags::NOTIFY_LISTENERS,
                        );
                    } else {
                        world.set_block_state(
                            &target,
                            Block::AIR.default_state.id,
                            BlockFlags::NOTIFY_LISTENERS,
                        );
                    }
                }
            }
        }
    }

    // ── Crystal spawning ──────────────────────────────────────────────────────

    pub fn spawn_crystals(&mut self, world: &Arc<World>) {
        let spikes = Self::arena_spikes(world);
        let entities = world.entities.load();
        for spike in &spikes {
            let already_has_crystal = entities.iter().any(|actor| {
                let entity = actor.get_entity();
                entity.entity_type == &EntityType::END_CRYSTAL && on_spike(spike, entity.pos.load())
            });

            if already_has_crystal {
                continue;
            }

            let crystal_entity = Entity::new(
                world.clone(),
                Vector3::new(
                    spike.center_x as f64 + 0.5,
                    (spike.height + 1) as f64,
                    spike.center_z as f64 + 0.5,
                ),
                &EntityType::END_CRYSTAL,
            );
            let crystal = Arc::new(EndCrystalEntity::new(crystal_entity));
            crystal.set_show_bottom(true);
            crystal.set_invulnerable(false);
            world.spawn_entity(crystal);
        }
    }

    // ── Exit portal ───────────────────────────────────────────────────────────

    pub fn spawn_exit_portal(&mut self, world: &Arc<World>, active: bool) {
        if self.exit_portal_location.is_none() {
            let mut portal_y = 65;
            for y in (50..=100).rev() {
                let b = world.get_block(&BlockPos::new(self.origin.0.x, y, self.origin.0.z));
                if b == &Block::END_STONE || b == &Block::BEDROCK {
                    portal_y = y;
                    break;
                }
            }

            self.exit_portal_location =
                Some(BlockPos::new(self.origin.0.x, portal_y, self.origin.0.z));
        }

        if let Some(loc) = self.exit_portal_location {
            super::end_podium::place(world, loc, active);
        }
    }

    // ── Boss-bar management ───────────────────────────────────────────────────

    fn make_bossbar(&self) -> Bossbar {
        Bossbar {
            uuid: self.bossbar_uuid,
            title: TextComponent::translate(
                "entity.minecraft.ender_dragon",
                Vec::<TextComponent>::new(),
            ),
            health: 1.0,
            color: BossbarColor::Pink,
            division: BossbarDivisions::NoDivision,
            flags: BossbarFlags::DRAGON_BAR | BossbarFlags::CREATE_FOG | BossbarFlags::DARKEN_SKY,
        }
    }

    fn update_bossbar_health(&self, world: &Arc<World>, health: f32) {
        for player in world.players.load().iter() {
            if self.bossbar_players.contains(&player.gameprofile.id) {
                player.update_bossbar_health(&self.bossbar_uuid, health);
            }
        }
    }

    fn update_bossbar_title(&self, world: &Arc<World>, title: &TextComponent) {
        for player in world.players.load().iter() {
            if self.bossbar_players.contains(&player.gameprofile.id) {
                player.update_bossbar_title(&self.bossbar_uuid, title.clone());
            }
        }
    }

    fn remove_all_bossbar(&mut self, world: &Arc<World>) {
        for player in world.players.load().iter() {
            if self.bossbar_players.contains(&player.gameprofile.id) {
                player.remove_bossbar(self.bossbar_uuid);
            }
        }
        self.bossbar_players.clear();
    }

    fn in_range(&self, pos: Vector3<f64>) -> bool {
        let dx = pos.x - f64::from(self.origin.0.x);
        let dy = pos.y - (f64::from(self.origin.0.y) + f64::from(DRAGON_SPAWN_Y));
        let dz = pos.z - f64::from(self.origin.0.z);
        dx * dx + dy * dy + dz * dz < ARENA_RADIUS * ARENA_RADIUS
    }

    fn update_players(&mut self, world: &Arc<World>) {
        let players = world.players.load();
        let current: Vec<Uuid> = players
            .iter()
            .filter(|p| self.in_range(p.get_entity().pos.load()))
            .map(|p| p.gameprofile.id)
            .collect();

        // Add newly-in-range players
        for &uid in &current {
            if !self.bossbar_players.contains(&uid) {
                if !self.dragon_killed
                    && let Some(p) = players.iter().find(|p| p.gameprofile.id == uid)
                {
                    p.send_bossbar(&self.make_bossbar());
                }
                self.bossbar_players.push(uid);
            }
        }

        // Remove out-of-range players
        let to_remove: Vec<Uuid> = self
            .bossbar_players
            .iter()
            .filter(|uid| !current.contains(uid))
            .copied()
            .collect();

        for uid in &to_remove {
            if let Some(player) = players.iter().find(|player| &player.gameprofile.id == uid) {
                player.remove_bossbar(self.bossbar_uuid);
            }
            self.bossbar_players.retain(|u| u != uid);
        }
    }

    // ── Public queries ────────────────────────────────────────────────────────

    #[must_use]
    pub const fn alive_crystals(&self) -> i32 {
        self.alive_crystals
    }

    #[must_use]
    pub const fn has_previously_killed_dragon(&self) -> bool {
        self.previously_killed
    }

    #[must_use]
    pub const fn is_respawning(&self) -> bool {
        self.respawn_stage.is_some()
    }

    #[must_use]
    pub const fn dragon_uuid(&self) -> Option<Uuid> {
        self.dragon_uuid
    }
}

impl RitualEffect {
    fn apply(self, fight: &Mutex<DragonFight>, world: &Arc<World>) {
        match self {
            Self::Pillar(spike, target, ritual) => {
                for dx in -10..=10 {
                    for dy in -10..=10 {
                        for dz in -10..=10 {
                            let pos = BlockPos::new(
                                spike.center_x + dx,
                                spike.height + dy,
                                spike.center_z + dz,
                            );
                            let block = world.get_block(&pos);
                            if block != &Block::BEDROCK
                                && block != &Block::OBSIDIAN
                                && block != &Block::AIR
                            {
                                world.set_block_state(
                                    &pos,
                                    Block::AIR.default_state.id,
                                    BlockFlags::NOTIFY_ALL,
                                );
                            }
                        }
                    }
                }
                world.explode(
                    Vector3::new(
                        f64::from(spike.center_x) + 0.5,
                        f64::from(spike.height),
                        f64::from(spike.center_z) + 0.5,
                    ),
                    5.0,
                    crate::world::ExplosionInteraction::Block,
                );
                // A callback may have destroyed a ritual crystal during the blast.
                let still_active = {
                    let state = fight
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    state.respawn_stage == Some(DragonRespawnStage::SummoningPillars)
                        && state.ritual_id == Some(ritual)
                };
                if still_active {
                    DragonFight::regenerate_spike(world, &spike, target, ritual);
                }
            }
            Self::Finish(crystals) => {
                for crystal in crystals {
                    let entity = crystal.get_entity();
                    world.explode_from(
                        crystal.as_ref(),
                        entity.pos.load(),
                        6.0,
                        crate::world::ExplosionInteraction::None,
                    );
                    if !entity.is_removed() {
                        entity.remove();
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod ritual_tests;
