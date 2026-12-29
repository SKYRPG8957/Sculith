use rustc_hash::FxHashSet;
use std::sync::{
    Arc, Mutex, OnceLock, Weak,
    atomic::{AtomicU64, Ordering as AtomicOrdering},
};

mod preview;
pub(super) mod reward;

use rand::RngExt;
use sculith_data::block_properties::{TrialSpawnerLikeProperties, TrialSpawnerState};
use sculith_data::data_component_impl::EquipmentSlot;
use sculith_data::effect::StatusEffect;
use sculith_data::entity::EntityType;
#[cfg(test)]
use sculith_data::item::Item;
use sculith_data::item_stack::ItemStack;
use sculith_data::potion::Effect;
use sculith_data::sound::{Sound, SoundCategory};
use sculith_data::trial_spawner::TrialSpawnerKey;
use sculith_data::world::WorldEvent;
use sculith_nbt::compound::NbtCompound;
use sculith_nbt::tag::NbtTag;
use sculith_util::Difficulty;
use sculith_util::math::position::BlockPos;
use sculith_util::math::vector3::Vector3;
use uuid::Uuid;

use super::BlockEntity;
use crate::entity::EntityBase;
use crate::world::World;

/// Flame particle type used by trial spawners for world events.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrialSpawnerFlameParticle {
    Normal = 0,
    Ominous = 1,
}

impl TrialSpawnerFlameParticle {
    #[must_use]
    pub const fn encode(self) -> i32 {
        self as i32
    }

    #[must_use]
    pub const fn decode(data: i32) -> Self {
        if data == 1 {
            Self::Ominous
        } else {
            Self::Normal
        }
    }
}

/// Player detector strategies for the trial spawner.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum PlayerDetector {
    #[default]
    NoCreativePlayers,
    Sheep,
}

impl PlayerDetector {
    #[must_use]
    pub fn detect(&self, world: &World, spawner_pos: BlockPos, range: i32) -> Vec<Uuid> {
        let center = spawner_pos.to_centered_f64();
        let max_dist_sq = f64::from(range).powi(2);

        match self {
            Self::NoCreativePlayers => {
                let players = world.players.load();
                players
                    .iter()
                    .filter_map(|player| {
                        let mode = player.gamemode.load();
                        if mode == sculith_util::GameMode::Creative
                            || mode == sculith_util::GameMode::Spectator
                        {
                            return None;
                        }
                        let ent = player.get_entity();
                        if !player.living_entity.is_alive() {
                            return None;
                        }
                        let pos = ent.pos.load();
                        (pos.squared_distance_to_vec(&center) <= max_dist_sq)
                            .then_some(player.gameprofile.id)
                    })
                    .collect()
            }
            Self::Sheep => {
                let entities = world.entities.load();
                entities
                    .iter()
                    .filter_map(|e| {
                        let ent = e.get_entity();
                        (ent.entity_type.id == EntityType::SHEEP.id
                            && ent.is_alive()
                            && ent.pos.load().squared_distance_to_vec(&center) <= max_dist_sq)
                            .then_some(ent.entity_uuid)
                    })
                    .collect()
            }
        }
    }
}

/// Spawn data configuration for an entity to spawn.
#[derive(Clone, Debug)]
pub struct SpawnData {
    pub entity_type: Option<&'static EntityType>,
    pub custom_spawn_rules: Option<NbtCompound>,
    pub equipment: Option<NbtCompound>,
    pub raw_entity_nbt: Option<NbtCompound>,
}

impl Default for SpawnData {
    fn default() -> Self {
        Self {
            entity_type: Some(&EntityType::ZOMBIE),
            custom_spawn_rules: None,
            equipment: None,
            raw_entity_nbt: None,
        }
    }
}

impl SpawnData {
    #[must_use]
    pub const fn from_entity_type(entity_type: &'static EntityType) -> Self {
        Self {
            entity_type: Some(entity_type),
            custom_spawn_rules: None,
            equipment: None,
            raw_entity_nbt: None,
        }
    }

    #[must_use]
    pub fn from_nbt(nbt: &NbtCompound) -> Self {
        let entity_compound = nbt.get_compound("entity").cloned();
        let entity_type = entity_compound
            .as_ref()
            .and_then(|e| e.get_string("id"))
            .or_else(|| nbt.get_string("id"))
            .and_then(|id| EntityType::from_name(id.strip_prefix("minecraft:").unwrap_or(id)));

        Self {
            entity_type,
            custom_spawn_rules: nbt.get_compound("custom_spawn_rules").cloned(),
            equipment: nbt.get_compound("equipment").cloned(),
            raw_entity_nbt: entity_compound,
        }
    }

    pub fn write_nbt(&self, nbt: &mut NbtCompound) {
        if let Some(entity_type) = self.entity_type {
            let mut entity_compound = self.raw_entity_nbt.clone().unwrap_or_default();
            entity_compound.put_string("id", format!("minecraft:{}", entity_type.resource_name));
            nbt.put_compound("entity", entity_compound);
        }
        if let Some(rules) = &self.custom_spawn_rules {
            nbt.put_compound("custom_spawn_rules", rules.clone());
        }
        if let Some(equipment) = &self.equipment {
            nbt.put_compound("equipment", equipment.clone());
        }
    }
}

#[derive(Clone, Debug)]
pub struct WeightedSpawnData {
    pub data: SpawnData,
    pub weight: i32,
}

#[derive(Clone, Debug)]
pub struct WeightedLootTable {
    pub data: String,
    pub weight: i32,
}

/// Trial spawner configuration for a mode (normal or ominous).
#[derive(Clone, Debug)]
pub struct TrialSpawnerConfig {
    pub spawn_range: i32,
    pub total_mobs: f32,
    pub simultaneous_mobs: f32,
    pub total_mobs_added_per_player: f32,
    pub simultaneous_mobs_added_per_player: f32,
    pub ticks_between_spawn: i32,
    pub spawn_potentials: Vec<WeightedSpawnData>,
    pub loot_tables_to_eject: Vec<WeightedLootTable>,
    pub items_to_drop_when_ominous: Option<String>,
}

impl Default for TrialSpawnerConfig {
    fn default() -> Self {
        Self {
            spawn_range: 4,
            total_mobs: 6.0,
            simultaneous_mobs: 2.0,
            total_mobs_added_per_player: 2.0,
            simultaneous_mobs_added_per_player: 1.0,
            ticks_between_spawn: 40,
            spawn_potentials: vec![WeightedSpawnData {
                data: SpawnData::default(),
                weight: 1,
            }],
            loot_tables_to_eject: Self::default_loot(),
            items_to_drop_when_ominous: None,
        }
    }
}

impl From<&sculith_data::trial_spawner::TrialSpawnerConfigData> for TrialSpawnerConfig {
    fn from(data: &sculith_data::trial_spawner::TrialSpawnerConfigData) -> Self {
        let spawn_potentials = data
            .spawn_potentials
            .iter()
            .map(|sp| {
                let entity_type = EntityType::from_name(
                    sp.entity_id
                        .strip_prefix("minecraft:")
                        .unwrap_or(sp.entity_id),
                );
                let equipment = sp.equipment_loot_table.map(|loot_table| {
                    let mut cmp = NbtCompound::new();
                    cmp.put_string("loot_table", loot_table.to_string());
                    if let Some(chances) = sp.equipment_slot_drop_chances {
                        cmp.put_float("slot_drop_chances", chances);
                    }
                    cmp
                });
                WeightedSpawnData {
                    data: SpawnData {
                        entity_type,
                        custom_spawn_rules: None,
                        equipment,
                        raw_entity_nbt: None,
                    },
                    weight: sp.weight,
                }
            })
            .collect();

        // The generated registry represents an omitted field with an empty
        // slice. In the vanilla codec omission inherits the normal 1:1 pool.
        let loot_tables_to_eject = if data.loot_tables_to_eject.is_empty() {
            Self::default_loot()
        } else {
            data.loot_tables_to_eject
                .iter()
                .map(|lt| WeightedLootTable {
                    data: lt.loot_table.to_string(),
                    weight: lt.weight,
                })
                .collect()
        };

        Self {
            spawn_range: data.spawn_range,
            total_mobs: data.total_mobs,
            simultaneous_mobs: data.simultaneous_mobs,
            total_mobs_added_per_player: data.total_mobs_added_per_player,
            simultaneous_mobs_added_per_player: data.simultaneous_mobs_added_per_player,
            ticks_between_spawn: data.ticks_between_spawn,
            spawn_potentials,
            loot_tables_to_eject,
            items_to_drop_when_ominous: data.items_to_drop_when_ominous.map(ToString::to_string),
        }
    }
}

impl TrialSpawnerConfig {
    fn default_loot() -> Vec<WeightedLootTable> {
        [
            "minecraft:spawners/trial_chamber/consumables",
            "minecraft:spawners/trial_chamber/key",
        ]
        .into_iter()
        .map(|key| WeightedLootTable {
            data: key.into(),
            weight: 1,
        })
        .collect()
    }

    pub const DEFAULT_ITEMS_TO_DROP_WHEN_OMINOUS: &'static str =
        "minecraft:spawners/trial_chamber/items_to_drop_when_ominous";
    pub const TICKS_BETWEEN_ITEM_SPAWNERS: i64 = 160;

    // The generated key registry carries the mob IDs and weights, but not
    // IsBaby and Size from the vanilla room's spawn_potentials.entity tags.
    fn with_room_variants(mut self, name: &str) -> Self {
        let room = name
            .strip_suffix("/normal")
            .or_else(|| name.strip_suffix("/ominous"))
            .unwrap_or(name);
        let variant = TrialSpawnerKey::from_name(room);
        for (index, entry) in self.spawn_potentials.iter_mut().enumerate() {
            let Some(kind) = entry.data.entity_type else {
                continue;
            };
            let mut data = NbtCompound::new();
            match variant {
                Some(TrialSpawnerKey::SmallMeleeBabyZombie) => data.put_bool("IsBaby", true),
                Some(TrialSpawnerKey::SmallMeleeSlime) => {
                    data.put_int("Size", if index == 0 { 1 } else { 2 });
                }
                _ => break,
            }
            data.put_string("id", format!("minecraft:{}", kind.resource_name));
            entry.data.raw_entity_nbt = Some(data);
        }
        self
    }

    #[must_use]
    pub fn from_key(key: &str) -> Option<Self> {
        if let Some(cfg) = sculith_data::trial_spawner::get_trial_spawner_config(key) {
            return Some(Self::from(cfg).with_room_variants(key));
        }
        if let Some(trial_key) = TrialSpawnerKey::from_name(key) {
            return Some(Self::from(trial_key.normal_config()).with_room_variants(key));
        }
        let with_normal = format!("{key}/normal");
        if let Some(cfg) = sculith_data::trial_spawner::get_trial_spawner_config(&with_normal) {
            return Some(Self::from(cfg).with_room_variants(key));
        }
        None
    }

    #[must_use]
    pub fn from_ominous_key(key: &str) -> Option<Self> {
        if let Some(cfg) = sculith_data::trial_spawner::get_trial_spawner_config(key) {
            return Some(Self::from(cfg).with_room_variants(key));
        }
        if let Some(trial_key) = TrialSpawnerKey::from_name(key) {
            return Some(Self::from(trial_key.ominous_config()).with_room_variants(key));
        }
        let with_ominous = format!("{key}/ominous");
        if let Some(cfg) = sculith_data::trial_spawner::get_trial_spawner_config(&with_ominous) {
            return Some(Self::from(cfg).with_room_variants(key));
        }
        None
    }

    #[must_use]
    pub fn calculate_target_total_mobs(&self, player_count: usize) -> i32 {
        let additional = player_count.saturating_sub(1) as f32 * self.total_mobs_added_per_player;
        (self.total_mobs + additional).floor() as i32
    }

    #[must_use]
    pub fn calculate_target_simultaneous_mobs(&self, player_count: usize) -> i32 {
        let additional =
            player_count.saturating_sub(1) as f32 * self.simultaneous_mobs_added_per_player;
        (self.simultaneous_mobs + additional).floor() as i32
    }

    #[must_use]
    pub fn with_spawning(&self, entity_type: &'static EntityType) -> Self {
        let mut clone = self.clone();
        clone.spawn_potentials = vec![WeightedSpawnData {
            data: SpawnData::from_entity_type(entity_type),
            weight: 1,
        }];
        clone
    }

    #[must_use]
    pub fn pick_spawn_data(&self) -> Option<SpawnData> {
        if self.spawn_potentials.is_empty() {
            return Some(SpawnData::default());
        }
        self.pick_spawn_matching(|_| true)
    }

    fn pick_for_world(&self, world: &World) -> Option<SpawnData> {
        let server = world.server.upgrade();
        self.pick_spawn_matching(|entry| {
            entry.data.entity_type.is_some_and(|kind| {
                server
                    .as_ref()
                    .is_none_or(|server| server.content.entity(kind))
            })
        })
    }

    fn pick_spawn_matching(
        &self,
        enabled: impl Fn(&WeightedSpawnData) -> bool,
    ) -> Option<SpawnData> {
        let total_weight: i64 = self
            .spawn_potentials
            .iter()
            .filter(|p| enabled(p))
            .map(|p| i64::from(p.weight.max(1)))
            .sum();
        if total_weight == 0 {
            return None;
        }
        let mut roll = rand::rng().random_range(0..total_weight);
        for potential in self.spawn_potentials.iter().filter(|p| enabled(p)) {
            let weight = i64::from(potential.weight.max(1));
            if roll < weight {
                return Some(potential.data.clone());
            }
            roll -= weight;
        }
        None
    }

    #[must_use]
    pub fn pick_loot_table(&self) -> Option<String> {
        if self.loot_tables_to_eject.is_empty() {
            return None;
        }
        let total_weight: i64 = self
            .loot_tables_to_eject
            .iter()
            .map(|p| i64::from(p.weight.max(1)))
            .sum();
        if total_weight <= 0 {
            return self.loot_tables_to_eject.first().map(|p| p.data.clone());
        }
        let mut roll = rand::rng().random_range(0..total_weight);
        for loot in &self.loot_tables_to_eject {
            let weight = i64::from(loot.weight.max(1));
            if roll < weight {
                return Some(loot.data.clone());
            }
            roll -= weight;
        }
        self.loot_tables_to_eject.first().map(|p| p.data.clone())
    }

    #[must_use]
    pub fn from_nbt(nbt: &NbtCompound) -> Self {
        let mut cfg = Self::default();

        if let Some(v) = nbt.get_int("spawn_range") {
            cfg.spawn_range = v.clamp(1, 128);
        }
        if let Some(v) = nbt
            .get_float("total_mobs")
            .or_else(|| nbt.get_double("total_mobs").map(|d| d as f32))
            .or_else(|| nbt.get_int("total_mobs").map(|i| i as f32))
        {
            cfg.total_mobs = v;
        }
        if let Some(v) = nbt
            .get_float("simultaneous_mobs")
            .or_else(|| nbt.get_double("simultaneous_mobs").map(|d| d as f32))
            .or_else(|| nbt.get_int("simultaneous_mobs").map(|i| i as f32))
        {
            cfg.simultaneous_mobs = v;
        }
        if let Some(v) = nbt
            .get_float("total_mobs_added_per_player")
            .or_else(|| {
                nbt.get_double("total_mobs_added_per_player")
                    .map(|d| d as f32)
            })
            .or_else(|| nbt.get_int("total_mobs_added_per_player").map(|i| i as f32))
        {
            cfg.total_mobs_added_per_player = v;
        }
        if let Some(v) = nbt
            .get_float("simultaneous_mobs_added_per_player")
            .or_else(|| {
                nbt.get_double("simultaneous_mobs_added_per_player")
                    .map(|d| d as f32)
            })
            .or_else(|| {
                nbt.get_int("simultaneous_mobs_added_per_player")
                    .map(|i| i as f32)
            })
        {
            cfg.simultaneous_mobs_added_per_player = v;
        }
        if let Some(v) = nbt.get_int("ticks_between_spawn") {
            cfg.ticks_between_spawn = v;
        }

        if let Some(list) = nbt.get_list("spawn_potentials") {
            let potentials: Vec<WeightedSpawnData> = list
                .iter()
                .take(256)
                .filter_map(|tag| {
                    let compound = tag.extract_compound()?;
                    let data_compound = compound.get_compound("data")?;
                    let weight = compound.get_int("weight").unwrap_or(1);
                    Some(WeightedSpawnData {
                        data: SpawnData::from_nbt(data_compound),
                        weight,
                    })
                })
                .collect();
            if !potentials.is_empty() {
                cfg.spawn_potentials = potentials;
            }
        }

        if let Some(list) = nbt.get_list("loot_tables_to_eject") {
            cfg.loot_tables_to_eject = list
                .iter()
                .take(256)
                .filter_map(|tag| {
                    let compound = tag.extract_compound()?;
                    let data = compound.get_string("data")?.to_string();
                    let weight = compound.get_int("weight").unwrap_or(1);
                    Some(WeightedLootTable { data, weight })
                })
                .collect();
        }

        if let Some(drop) = nbt.get_string("items_to_drop_when_ominous") {
            cfg.items_to_drop_when_ominous = Some(drop.to_string());
        }

        cfg
    }

    pub fn write_nbt(&self, nbt: &mut NbtCompound) {
        nbt.put_int("spawn_range", self.spawn_range);
        nbt.put_float("total_mobs", self.total_mobs);
        nbt.put_float("simultaneous_mobs", self.simultaneous_mobs);
        nbt.put_float(
            "total_mobs_added_per_player",
            self.total_mobs_added_per_player,
        );
        nbt.put_float(
            "simultaneous_mobs_added_per_player",
            self.simultaneous_mobs_added_per_player,
        );
        nbt.put_int("ticks_between_spawn", self.ticks_between_spawn);

        let mut potentials_list = Vec::new();
        for pot in &self.spawn_potentials {
            let mut pot_cmp = NbtCompound::new();
            pot_cmp.put_int("weight", pot.weight);
            let mut data_cmp = NbtCompound::new();
            pot.data.write_nbt(&mut data_cmp);
            pot_cmp.put_compound("data", data_cmp);
            potentials_list.push(NbtTag::Compound(pot_cmp));
        }
        nbt.put("spawn_potentials", NbtTag::List(potentials_list));

        // An explicit empty list is distinct from an absent default.
        let mut loot_list = Vec::new();
        for loot in &self.loot_tables_to_eject {
            let mut loot_cmp = NbtCompound::new();
            loot_cmp.put_string("data", loot.data.clone());
            loot_cmp.put_int("weight", loot.weight);
            loot_list.push(NbtTag::Compound(loot_cmp));
        }
        nbt.put("loot_tables_to_eject", NbtTag::List(loot_list));

        if let Some(drop) = &self.items_to_drop_when_ominous {
            nbt.put_string("items_to_drop_when_ominous", drop.clone());
        }
    }
}

/// Combined normal and ominous configuration with shared range and cooldown parameters.
#[derive(Clone, Debug)]
pub struct TrialSpawnerFullConfig {
    pub normal: TrialSpawnerConfig,
    pub ominous: TrialSpawnerConfig,
    pub target_cooldown_length: i64,
    pub required_player_range: i32,
}

impl Default for TrialSpawnerFullConfig {
    fn default() -> Self {
        Self {
            normal: TrialSpawnerConfig::default(),
            ominous: TrialSpawnerConfig::default(),
            target_cooldown_length: 36000,
            required_player_range: 14,
        }
    }
}

impl TrialSpawnerFullConfig {
    #[must_use]
    pub fn from_key(key: &sculith_data::trial_spawner::TrialSpawnerKey) -> Self {
        Self {
            normal: TrialSpawnerConfig::from(key.normal_config()).with_room_variants(key.name()),
            ominous: TrialSpawnerConfig::from(key.ominous_config()).with_room_variants(key.name()),
            target_cooldown_length: 36000,
            required_player_range: 14,
        }
    }

    #[must_use]
    pub fn override_entity(&self, entity_type: &'static EntityType) -> Self {
        Self {
            normal: self.normal.with_spawning(entity_type),
            ominous: self.ominous.with_spawning(entity_type),
            target_cooldown_length: self.target_cooldown_length,
            required_player_range: self.required_player_range,
        }
    }

    #[must_use]
    pub fn from_nbt(nbt: &NbtCompound) -> Self {
        if let Some(key_str) = nbt.get_string("key").or_else(|| nbt.get_string("config"))
            && let Some(trial_key) = TrialSpawnerKey::from_name(key_str)
        {
            return Self::from_key(&trial_key);
        }

        let normal = nbt
            .get_compound("normal_config")
            .map(TrialSpawnerConfig::from_nbt)
            .or_else(|| {
                nbt.get_string("normal_config")
                    .and_then(TrialSpawnerConfig::from_key)
            })
            .unwrap_or_default();
        let ominous = nbt
            .get_compound("ominous_config")
            .map(TrialSpawnerConfig::from_nbt)
            .or_else(|| {
                nbt.get_string("ominous_config")
                    .and_then(TrialSpawnerConfig::from_ominous_key)
            })
            .unwrap_or_default();

        let target_cooldown_length = nbt
            .get_long("target_cooldown_length")
            .or_else(|| nbt.get_int("target_cooldown_length").map(i64::from))
            .unwrap_or(36000);

        let required_player_range = nbt.get_int("required_player_range").unwrap_or(14);

        Self {
            normal,
            ominous,
            target_cooldown_length,
            required_player_range,
        }
    }

    pub fn write_nbt(&self, nbt: &mut NbtCompound) {
        let mut normal_cmp = NbtCompound::new();
        self.normal.write_nbt(&mut normal_cmp);
        nbt.put_compound("normal_config", normal_cmp);

        let mut ominous_cmp = NbtCompound::new();
        self.ominous.write_nbt(&mut ominous_cmp);
        nbt.put_compound("ominous_config", ominous_cmp);

        nbt.put_long("target_cooldown_length", self.target_cooldown_length);
        nbt.put_int("required_player_range", self.required_player_range);
    }
}

#[derive(Clone, Default)]
struct DispensingCache(Option<Vec<(ItemStack, i32)>>);

impl std::fmt::Debug for DispensingCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("DispensingCache")
            .field(&self.0.as_ref().map(Vec::len))
            .finish()
    }
}

/// Dynamic state data tracking current progress of a trial spawner.
#[derive(Clone, Debug, Default)]
pub struct TrialSpawnerStateData {
    pub registered_players: FxHashSet<Uuid>,
    pub current_mobs: FxHashSet<Uuid>,
    pub cooldown_ends_at: i64,
    pub next_mob_spawns_at: i64,
    pub total_mobs_spawned: i32,
    pub next_spawn_data: Option<SpawnData>,
    pub ejecting_loot_table: Option<String>,
    dispensing: DispensingCache,
}

impl TrialSpawnerStateData {
    pub fn reset(&mut self) {
        self.registered_players.clear();
        self.current_mobs.clear();
        self.total_mobs_spawned = 0;
        self.next_mob_spawns_at = 0;
        self.cooldown_ends_at = 0;
        self.next_spawn_data = None;
        self.ejecting_loot_table = None;
        self.dispensing.0 = None;
    }

    pub fn reset_after_becoming_ominous(&mut self, game_time: i64) {
        self.current_mobs.clear();
        self.next_mob_spawns_at = game_time + TrialSpawner::DETECT_PLAYER_SPAWN_BUFFER;
        self.cooldown_ends_at = game_time + TrialSpawnerConfig::TICKS_BETWEEN_ITEM_SPAWNERS;
        self.total_mobs_spawned = 0;
        self.next_spawn_data = None;
        self.ejecting_loot_table = None;
        self.dispensing.0 = None;
    }

    pub fn get_dispensing_items(
        &mut self,
        world: &Arc<World>,
        config: &TrialSpawnerConfig,
        pos: BlockPos,
    ) -> &[(ItemStack, i32)] {
        if self.dispensing.0.is_none() {
            let key = config
                .items_to_drop_when_ominous
                .as_deref()
                .unwrap_or(TrialSpawnerConfig::DEFAULT_ITEMS_TO_DROP_WHEN_OMINOUS);
            let mut entries = Vec::new();
            if let Some(loot_table) = world.get_loot_table(key) {
                let low_res = BlockPos::new(
                    (pos.0.x as f32 / 30.0).floor() as i32,
                    (pos.0.y as f32 / 20.0).floor() as i32,
                    (pos.0.z as f32 / 30.0).floor() as i32,
                );
                let seed = (world.level.seed.0 as i64).wrapping_add(low_res.as_long());
                let drops = loot_table.generate_loot_with_context(
                    seed,
                    &crate::world::loot::LootContextParameters {
                        world: Some(world),
                        ..Default::default()
                    },
                );
                for drop in drops {
                    if !drop.is_empty() {
                        let weight = i32::from(drop.item_count).max(1);
                        entries.push((drop.copy_with_count(1), weight));
                    }
                }
            }
            self.dispensing.0 = Some(entries);
        }
        self.dispensing.0.as_deref().unwrap_or(&[])
    }

    #[must_use]
    pub fn has_mob_to_spawn(&self, config: &TrialSpawnerConfig) -> bool {
        if self
            .next_spawn_data
            .as_ref()
            .and_then(|d| d.entity_type)
            .is_some()
        {
            return true;
        }
        !config.spawn_potentials.is_empty()
    }

    pub fn get_or_create_next_spawn_data(
        &mut self,
        config: &TrialSpawnerConfig,
    ) -> Option<&SpawnData> {
        if self.next_spawn_data.is_none() {
            self.next_spawn_data = config.pick_spawn_data();
        }
        self.next_spawn_data.as_ref()
    }

    pub fn try_detect_players(
        &mut self,
        world: &World,
        spawner_pos: BlockPos,
        range: i32,
        detector: &PlayerDetector,
    ) -> bool {
        let detected = detector.detect(world, spawner_pos, range);
        let mut newly_detected = false;
        for uuid in detected {
            if self.registered_players.insert(uuid) {
                newly_detected = true;
            }
        }
        newly_detected
    }

    #[must_use]
    pub fn from_nbt(nbt: &NbtCompound) -> Self {
        let mut data = Self::default();

        let read_uuid_list = |name: &str| -> FxHashSet<Uuid> {
            let mut set = FxHashSet::default();
            if let Some(list) = nbt.get_list(name) {
                for tag in list {
                    match tag {
                        NbtTag::IntArray(arr) if arr.len() == 4 => {
                            let value = ((arr[0] as u128) << 96)
                                | (((arr[1] as u32) as u128) << 64)
                                | (((arr[2] as u32) as u128) << 32)
                                | ((arr[3] as u32) as u128);
                            set.insert(Uuid::from_u128(value));
                        }
                        NbtTag::String(s) => {
                            if let Ok(uuid) = Uuid::parse_str(s) {
                                set.insert(uuid);
                            }
                        }
                        _ => {}
                    }
                }
            }
            set
        };

        data.registered_players = read_uuid_list("registered_players");
        data.current_mobs = read_uuid_list("current_mobs");

        if let Some(v) = nbt
            .get_long("cooldown_ends_at")
            .or_else(|| nbt.get_int("cooldown_ends_at").map(i64::from))
        {
            data.cooldown_ends_at = v;
        }

        if let Some(v) = nbt
            .get_long("next_mob_spawns_at")
            .or_else(|| nbt.get_int("next_mob_spawns_at").map(i64::from))
        {
            data.next_mob_spawns_at = v;
        }

        if let Some(v) = nbt.get_int("total_mobs_spawned") {
            data.total_mobs_spawned = v;
        }

        if let Some(spawn_data_cmp) = nbt.get_compound("spawn_data") {
            data.next_spawn_data = Some(SpawnData::from_nbt(spawn_data_cmp));
        }

        if let Some(loot) = nbt.get_string("ejecting_loot_table") {
            data.ejecting_loot_table = Some(loot.to_string());
        }

        data
    }

    pub fn write_nbt(&self, nbt: &mut NbtCompound) {
        let write_uuid_list = |set: &FxHashSet<Uuid>| -> Vec<NbtTag> {
            set.iter()
                .map(|u| {
                    let value = u.as_u128();
                    NbtTag::IntArray(vec![
                        (value >> 96) as i32,
                        ((value >> 64) & 0xFFFF_FFFF) as i32,
                        ((value >> 32) & 0xFFFF_FFFF) as i32,
                        (value & 0xFFFF_FFFF) as i32,
                    ])
                })
                .collect()
        };

        nbt.put(
            "registered_players",
            NbtTag::List(write_uuid_list(&self.registered_players)),
        );
        nbt.put(
            "current_mobs",
            NbtTag::List(write_uuid_list(&self.current_mobs)),
        );
        nbt.put_long("cooldown_ends_at", self.cooldown_ends_at);
        nbt.put_long("next_mob_spawns_at", self.next_mob_spawns_at);
        nbt.put_int("total_mobs_spawned", self.total_mobs_spawned);

        if let Some(spawn_data) = &self.next_spawn_data {
            let mut spawn_cmp = NbtCompound::new();
            spawn_data.write_nbt(&mut spawn_cmp);
            nbt.put_compound("spawn_data", spawn_cmp);
        }

        if let Some(loot) = &self.ejecting_loot_table {
            nbt.put_string("ejecting_loot_table", loot.clone());
        }
    }
}

/// Core Trial Spawner engine and state machine logic.
#[derive(Clone, Default)]
pub struct TrialSpawner {
    pub data: TrialSpawnerStateData,
    pub config: TrialSpawnerFullConfig,
    pub player_detector: PlayerDetector,
    pub override_peaceful_and_mob_spawn_rule: bool,
    pub is_ominous: bool,
}

impl TrialSpawner {
    pub const DETECT_PLAYER_SPAWN_BUFFER: i64 = 40;
    pub const DEFAULT_TARGET_COOLDOWN_LENGTH: i64 = 36000;
    pub const DEFAULT_PLAYER_SCAN_RANGE: i32 = 14;
    pub const MAX_MOB_TRACKING_DISTANCE: f64 = 47.0;
    pub const MAX_MOB_TRACKING_DISTANCE_SQR: f64 = 47.0 * 47.0;
    pub const SPAWNING_AMBIENT_SOUND_CHANCE: f32 = 0.02;

    #[must_use]
    pub fn new(config: TrialSpawnerFullConfig, player_detector: PlayerDetector) -> Self {
        Self {
            data: TrialSpawnerStateData::default(),
            config,
            player_detector,
            override_peaceful_and_mob_spawn_rule: false,
            is_ominous: false,
        }
    }

    #[must_use]
    pub const fn active_config(&self) -> &TrialSpawnerConfig {
        if self.is_ominous {
            &self.config.ominous
        } else {
            &self.config.normal
        }
    }

    #[must_use]
    pub const fn normal_config(&self) -> &TrialSpawnerConfig {
        &self.config.normal
    }

    #[must_use]
    pub const fn ominous_config(&self) -> &TrialSpawnerConfig {
        &self.config.ominous
    }

    pub fn load(&mut self, nbt: &NbtCompound) {
        if let Some(spawner_data_cmp) = nbt.get_compound("spawner_data") {
            self.data = TrialSpawnerStateData::from_nbt(spawner_data_cmp);
        } else {
            self.data = TrialSpawnerStateData::from_nbt(nbt);
        }
        self.config = TrialSpawnerFullConfig::from_nbt(nbt);
    }

    pub fn store(&self, nbt: &mut NbtCompound) {
        self.config.write_nbt(nbt);
        self.data.write_nbt(nbt);
    }

    pub fn apply_ominous(&mut self, world: &Arc<World>, spawner_pos: BlockPos) {
        self.set_ominous(world, spawner_pos, true);
        world.sync_world_event(
            WorldEvent::ParticlesTrialSpawnerBecomeOminous,
            spawner_pos,
            1,
        );
        self.is_ominous = true;
        let game_time = world
            .level_time
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .query_gametime();

        for &id in &self.data.current_mobs {
            if let Some(entity) = world.get_entity_by_uuid(id) {
                let ent = entity.get_entity();
                let block_pos =
                    BlockPos::floored(ent.pos.load().x, ent.pos.load().y, ent.pos.load().z);
                world.sync_world_event(
                    WorldEvent::ParticlesTrialSpawnerSpawnMobAt,
                    block_pos,
                    TrialSpawnerFlameParticle::Normal.encode(),
                );
                world.remove_entity(entity.as_ref());
            }
        }

        self.data.reset_after_becoming_ominous(game_time);
        self.prepare_preview(world);
        self.data.next_mob_spawns_at =
            game_time + i64::from(self.active_config().ticks_between_spawn);
    }

    fn has_nearby_player(&self, world: &World, position: BlockPos) -> bool {
        let center = position.to_centered_f64();
        let radius_squared = f64::from(self.config.required_player_range).powi(2);
        world.players.load().iter().any(|player| {
            !matches!(
                player.gamemode.load(),
                sculith_util::GameMode::Creative | sculith_util::GameMode::Spectator
            ) && player.living_entity.is_alive()
                && player
                    .get_entity()
                    .pos
                    .load()
                    .squared_distance_to_vec(&center)
                    <= radius_squared
        })
    }

    fn convert_bad_omen(
        world: &Arc<World>,
        position: BlockPos,
        player: &crate::entity::player::Player,
    ) -> bool {
        let Some(omen) = player.get_effect(&StatusEffect::BAD_OMEN) else {
            return false;
        };
        let ticket = TrialTicket::capture(world, position);
        let duration = 18_000 * (i32::from(omen.amplifier) + 1);
        // Adding the replacement runs a cancellable effect hook. Never consume
        // Bad Omen if the hook vetoes it, replaces the room or transfers its player.
        player.add_effect(Effect {
            effect_type: &StatusEffect::TRIAL_OMEN,
            duration,
            amplifier: 0,
            ambient: false,
            show_particles: true,
            show_icon: true,
            blend: true,
        });
        if player
            .get_effect(&StatusEffect::TRIAL_OMEN)
            .is_none_or(|effect| effect.duration != duration || effect.amplifier != 0)
        {
            return false;
        }
        if !ticket.is_current(world)
            || !Arc::ptr_eq(world, &player.world())
            || player
                .get_effect(&StatusEffect::BAD_OMEN)
                .is_none_or(|current| {
                    current.amplifier != omen.amplifier || current.duration != omen.duration
                })
        {
            player.remove_effect(&StatusEffect::TRIAL_OMEN);
            return false;
        }
        player.remove_effect(&StatusEffect::BAD_OMEN)
    }

    pub fn try_detect_players(&mut self, world: &Arc<World>, spawner_pos: BlockPos) -> bool {
        let mut detected =
            self.player_detector
                .detect(world, spawner_pos, self.config.required_player_range);
        // Starting a trial and consuming an omen require sight. Once active,
        // joining an existing group is range-based, including behind cover.
        let first = self.data.registered_players.is_empty();
        let center = spawner_pos.to_centered_f64();
        if first && self.player_detector == PlayerDetector::NoCreativePlayers {
            detected.retain(|id| {
                world
                    .get_player_by_uuid(*id)
                    .is_some_and(|p| Self::in_line_of_sight(world, center, p.eye_position()))
            });
        }
        if !self.is_ominous {
            let mut ominous_player = None;
            for &uuid in &detected {
                if let Some(player) = world.get_player_by_uuid(uuid) {
                    let trial = player.has_effect(&StatusEffect::TRIAL_OMEN);
                    if !trial && !player.has_effect(&StatusEffect::BAD_OMEN) {
                        continue;
                    }
                    if !first && !Self::in_line_of_sight(world, center, player.eye_position()) {
                        continue;
                    }
                    ominous_player = Some((player, !trial));
                    if trial {
                        break;
                    }
                }
            }

            if let Some((player, has_bad_omen)) = ominous_player
                && (!has_bad_omen || Self::convert_bad_omen(world, spawner_pos, &player))
            {
                let eye_pos = player.eye_position();
                let eye_block_pos = BlockPos::floored(eye_pos.x, eye_pos.y, eye_pos.z);
                world.sync_world_event(
                    WorldEvent::ParticlesTrialSpawnerBecomeOminous,
                    eye_block_pos,
                    0,
                );
                self.apply_ominous(world, spawner_pos);
            }
        }

        let mut newly_detected = false;
        for uuid in detected {
            if self.data.registered_players.insert(uuid) {
                newly_detected = true;
            }
        }
        newly_detected
    }

    pub fn remove_ominous(&mut self, world: &Arc<World>, spawner_pos: BlockPos) {
        self.set_ominous(world, spawner_pos, false);
        self.is_ominous = false;
    }

    #[must_use]
    pub const fn is_ominous(&self) -> bool {
        self.is_ominous
    }

    #[must_use]
    pub const fn target_cooldown_length(&self) -> i64 {
        self.config.target_cooldown_length
    }

    #[must_use]
    pub const fn required_player_range(&self) -> i32 {
        self.config.required_player_range
    }

    pub fn get_state(&self, world: &World, spawner_pos: BlockPos) -> TrialSpawnerState {
        let (block, block_id) = world.get_block_and_state_id(&spawner_pos);
        if block.id == sculith_data::BlockId::TRIAL_SPAWNER {
            TrialSpawnerLikeProperties::from_state_id(block_id).trial_spawner_state
        } else {
            TrialSpawnerState::Inactive
        }
    }

    pub fn set_state(&self, world: &Arc<World>, spawner_pos: BlockPos, state: TrialSpawnerState) {
        let (block, block_id) = world.get_block_and_state_id(&spawner_pos);
        if block.id == sculith_data::BlockId::TRIAL_SPAWNER {
            let mut props = TrialSpawnerLikeProperties::from_state_id(block_id);
            if props.trial_spawner_state != state {
                props.trial_spawner_state = state;
                world.set_block_state(
                    &spawner_pos,
                    props.to_state_id(block),
                    sculith_world::world::BlockFlags::NOTIFY_ALL,
                );
            }
        }
    }

    pub fn set_ominous(&self, world: &Arc<World>, spawner_pos: BlockPos, ominous: bool) {
        let (block, block_id) = world.get_block_and_state_id(&spawner_pos);
        if block.id == sculith_data::BlockId::TRIAL_SPAWNER {
            let mut props = TrialSpawnerLikeProperties::from_state_id(block_id);
            if props.ominous != ominous {
                props.ominous = ominous;
                world.set_block_state(
                    &spawner_pos,
                    props.to_state_id(block),
                    sculith_world::world::BlockFlags::NOTIFY_ALL,
                );
            }
        }
    }

    #[must_use]
    pub fn can_spawn_in_level(&self, world: &World) -> bool {
        let level_info = world.level_info.load();
        if !level_info.game_rules.spawner_blocks_work {
            return false;
        }
        if self.override_peaceful_and_mob_spawn_rule {
            return true;
        }
        if level_info.difficulty == Difficulty::Peaceful {
            return false;
        }
        level_info.game_rules.spawn_mobs
    }

    #[allow(clippy::too_many_lines)]
    pub fn spawn_mob(&mut self, world: &Arc<World>, spawner_pos: BlockPos) -> Option<Uuid> {
        let (entity_type, spawn_range, equipment_loot_table, is_baby, slime_size, only_id) = {
            let active_cfg = if self.is_ominous {
                &self.config.ominous
            } else {
                &self.config.normal
            };
            let spawn_data = self.data.get_or_create_next_spawn_data(active_cfg);
            let ent_type = spawn_data.and_then(|sd| sd.entity_type)?;
            let equip = spawn_data.and_then(|sd| sd.equipment.clone());
            let raw = spawn_data.and_then(|sd| sd.raw_entity_nbt.as_ref());
            let baby = raw
                .and_then(|r| {
                    r.get_bool("IsBaby")
                        .or_else(|| r.get_byte("IsBaby").map(|b| b != 0))
                })
                .unwrap_or(false);
            let size = raw.and_then(|r| {
                r.get_int("Size")
                    .or_else(|| r.get_byte("Size").map(i32::from))
            });
            // finalizes only when the entity compound is just the id.
            let only_id = raw.is_none_or(|r| r.child_tags.len() <= 1);
            (ent_type, active_cfg.spawn_range, equip, baby, size, only_id)
        };

        if world
            .server
            .upgrade()
            .is_some_and(|server| !server.content.entity(entity_type))
        {
            return None;
        }
        let ticket = TrialTicket::capture(world, spawner_pos);
        let mut rng = rand::rng();

        let mut chosen_pos = None;
        for _ in 0..20 {
            let spawn_pos = Vector3::new(
                f64::from(spawner_pos.0.x)
                    + (rng.random::<f64>() - rng.random::<f64>()) * f64::from(spawn_range)
                    + 0.5,
                f64::from(spawner_pos.0.y + rng.random_range(0..3) - 1),
                f64::from(spawner_pos.0.z)
                    + (rng.random::<f64>() - rng.random::<f64>()) * f64::from(spawn_range)
                    + 0.5,
            );

            let bb = entity_type.get_spawn_bounding_box(spawn_pos.x, spawn_pos.y, spawn_pos.z);
            if !world.is_space_empty(bb) {
                continue;
            }

            let center = spawner_pos.to_centered_f64();
            if !Self::in_line_of_sight(world, center, spawn_pos) {
                continue;
            }

            if !crate::entity::r#type::check_spawn_rules(
                entity_type,
                world,
                &BlockPos::floored_v(spawn_pos),
                world.is_thundering(),
                crate::entity::mob::spawn::EntitySpawnReason::TrialSpawner,
            ) {
                continue;
            }

            chosen_pos = Some(spawn_pos);
            break;
        }

        let spawn_pos = chosen_pos?;
        let entity_uuid = Uuid::new_v4();
        let entity = crate::entity::r#type::from_type(entity_type, spawn_pos, world, entity_uuid);

        let yaw = rng.random::<f32>() * 360.0;
        entity.get_entity().set_rotation(yaw, 0.0);

        if is_baby && let Some(mob) = entity.get_mob() {
            // Each mob type syncs its own baby flag (zombie, piglin, ageable...); poking a
            // single tracked-data key here would send the wrong field type to some mobs.
            mob.spawn_as_baby();
        }

        if let Some(size) = slime_size
            && (entity_type == &EntityType::SLIME || entity_type == &EntityType::MAGMA_CUBE)
            && let Some(mob) = entity.get_mob()
        {
            let mut tag = NbtCompound::new();
            tag.put_int("Size", size.clamp(0, 126));
            mob.mob_read_nbt(&tag);
            let living = &mob.get_mob_entity().living_entity;
            living.health.store(living.get_max_health());
        }

        let mut event =
            crate::plugin::api::events::entity::trial_spawner_spawn::TrialSpawnerSpawnEvent::new(
                entity.get_entity().entity_id,
                spawner_pos,
            );
        if let Some(server) = world.server.upgrade() {
            server.plugin_manager.fire_blocking(&server, &mut event);
        }
        if event.cancelled {
            return None;
        }

        if only_id {
            crate::entity::mob::spawn::finalize_spawn(
                &entity,
                world,
                crate::entity::mob::spawn::EntitySpawnReason::TrialSpawner,
                None,
            );
        }
        if !world.spawn_entity_with_init(
            entity,
            || ticket.is_current(world),
            |entity| Self::init_trial_mob(world, entity, equipment_loot_table.as_ref()),
        ) {
            return None;
        }

        let flame_data = i32::from(self.is_ominous);
        world.sync_world_event(
            WorldEvent::ParticlesTrialSpawnerSpawn,
            spawner_pos,
            flame_data,
        );
        let spawn_block_pos = BlockPos::floored(spawn_pos.x, spawn_pos.y, spawn_pos.z);
        world.sync_world_event(
            WorldEvent::ParticlesTrialSpawnerSpawnMobAt,
            spawn_block_pos,
            flame_data,
        );

        Some(entity_uuid)
    }

    fn init_trial_mob(world: &World, entity: &dyn EntityBase, equipment: Option<&NbtCompound>) {
        let Some(mob) = entity.get_mob() else {
            entity.init_data_tracker();
            return;
        };
        crate::entity::mob::spawn::EntitySpawnReason::TrialSpawner.record_origin(entity);
        mob.get_mob_entity().set_persistence_required();
        let Some((settings, table)) = equipment.and_then(|cfg| {
            let table = world.get_loot_table(cfg.get_string("loot_table")?)?;
            Some((cfg, table))
        }) else {
            entity.init_data_tracker();
            return;
        };
        let chance = settings
            .get_float("slot_drop_chances")
            .filter(|val| val.is_finite());
        let server = world.server.upgrade();
        let living = &mob.get_mob_entity().living_entity;
        let items = table.generate_loot_with_context(
            rand::random(),
            &crate::world::loot::LootContextParameters {
                world: Some(world),
                this_entity: Some(entity),
                position: Some(entity.get_entity().pos.load()),
                ..Default::default()
            },
        );
        // Set explicit equipment once after both vetoes, before initial tracking.
        // The generic spawn initializer would reroll it, losing slot drop chances.
        for stack in items {
            if stack.is_empty() || server.as_ref().is_some_and(|s| !s.content.item(stack.item)) {
                continue;
            }
            let slot = stack
                .get_data_component::<sculith_data::data_component_impl::EquippableImpl>()
                .map_or(EquipmentSlot::MAIN_HAND, |eq| eq.slot.clone());
            living
                .entity_equipment
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .put(&slot, stack);
            if let Some(chance) = chance {
                living
                    .equipment_drop_chances
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .insert(slot, chance);
            }
        }
        living.apply_current_equipment_attribute_modifiers();
        mob.mob_init_data_tracker();
    }

    fn in_line_of_sight(world: &Arc<World>, origin: Vector3<f64>, dest: Vector3<f64>) -> bool {
        let hit = world.clip(&sculith_world::clip::ClipContext::new(
            dest,
            origin,
            sculith_world::clip::ClipBlock::Visual,
            sculith_world::clip::ClipFluid::None,
        ));
        let origin_block = BlockPos::floored(origin.x, origin.y, origin.z);
        hit.is_miss || hit.block_pos == origin_block
    }

    fn spawn_ominous_item_spawner(
        &mut self,
        world: &Arc<World>,
        spawner_pos: BlockPos,
        game_time: i64,
    ) {
        if game_time < self.data.cooldown_ends_at {
            return;
        }
        let config = self.active_config().clone();
        let dispensing = self.data.get_dispensing_items(world, &config, spawner_pos);
        let total_weight: i32 = dispensing.iter().map(|(_, w)| *w).sum();
        if total_weight <= 0 {
            return;
        }

        let mut rng = rand::rng();
        let mut roll = rng.random_range(0..total_weight);
        let mut chosen = None;
        for (stack, weight) in dispensing {
            if roll < *weight {
                chosen = Some(stack.clone());
                break;
            }
            roll -= *weight;
        }
        let Some(item_to_dispense) = chosen.filter(|s| !s.is_empty()) else {
            return;
        };

        if world
            .server
            .upgrade()
            .is_some_and(|server| !server.content.item(item_to_dispense.item))
        {
            return;
        }
        let Some(pos) = self.calculate_position_to_spawn_spawner(world, spawner_pos) else {
            return;
        };

        let item_spawner = crate::entity::ominous_item_spawner::OminousItemSpawnerEntity::create(
            world.clone(),
            pos,
            item_to_dispense,
        );
        if !world.spawn_entity(item_spawner) {
            return;
        }

        let pitch = (rng.random::<f32>() - rng.random::<f32>()).mul_add(0.2, 1.0);
        let sound_pos = BlockPos::floored_v(pos).to_centered_f64();
        world.play_sound_fine(
            Sound::BlockTrialSpawnerSpawnItemBegin,
            SoundCategory::Blocks,
            &sound_pos,
            1.0,
            pitch,
        );
        self.data.cooldown_ends_at = game_time + TrialSpawnerConfig::TICKS_BETWEEN_ITEM_SPAWNERS;
    }

    fn calculate_position_to_spawn_spawner(
        &self,
        world: &Arc<World>,
        spawner_pos: BlockPos,
    ) -> Option<Vector3<f64>> {
        let center = spawner_pos.to_centered_f64();
        let max_dist_sq = f64::from(self.config.required_player_range.pow(2));

        let nearby_players: Vec<(Vector3<f64>, f32)> = self
            .data
            .registered_players
            .iter()
            .filter_map(|&uuid| {
                let player = world.get_player_by_uuid(uuid)?;
                let mode = player.gamemode.load();
                if mode == sculith_util::GameMode::Creative
                    || mode == sculith_util::GameMode::Spectator
                {
                    return None;
                }
                let ent = player.get_entity();
                let pos = ent.pos.load();
                (ent.is_alive() && pos.squared_distance_to_vec(&center) <= max_dist_sq)
                    .then_some((pos, ent.height()))
            })
            .collect();
        if nearby_players.is_empty() {
            return None;
        }

        let nearby_mobs: Vec<(Vector3<f64>, f32)> = self
            .data
            .current_mobs
            .iter()
            .filter_map(|&uuid| {
                let entity = world.get_entity_by_uuid(uuid)?;
                let ent = entity.get_entity();
                let pos = ent.pos.load();
                (ent.is_alive() && pos.squared_distance_to_vec(&center) <= max_dist_sq)
                    .then_some((pos, ent.height()))
            })
            .collect();

        let mut rng = rand::rng();
        let eligible = if rng.random_bool(0.5) {
            &nearby_mobs
        } else {
            &nearby_players
        };
        if eligible.is_empty() {
            return None;
        }
        let (entity_pos, entity_height) = if eligible.len() == 1 {
            eligible[0]
        } else {
            eligible[rng.random_range(0..eligible.len())]
        };

        let try_spawn_pos = Vector3::new(
            entity_pos.x,
            entity_pos.y + f64::from(entity_height) + 2.0 + f64::from(rng.random_range(0..4)),
            entity_pos.z,
        );
        let hit = world.clip(&sculith_world::clip::ClipContext::new(
            entity_pos,
            try_spawn_pos,
            sculith_world::clip::ClipBlock::Visual,
            sculith_world::clip::ClipFluid::None,
        ));
        let down = hit
            .block_pos
            .to_centered_f64()
            .sub(&Vector3::new(0.0, 1.0, 0.0));
        let block_pos_down = BlockPos::floored_v(down);
        world
            .get_block_state(&block_pos_down)
            .collision_shapes
            .is_empty()
            .then_some(down)
    }

    pub fn eject_reward(
        &self,
        world: &Arc<World>,
        spawner_pos: BlockPos,
        ejecting_loot_table: Option<&str>,
    ) {
        Self::try_eject_reward(world, spawner_pos, ejecting_loot_table);
    }

    fn try_eject_reward(
        world: &Arc<World>,
        spawner_pos: BlockPos,
        ejecting_loot_table: Option<&str>,
    ) -> bool {
        // An intentionally empty pool (or missing table) never mints a free key.
        let Some(loot_table) = ejecting_loot_table.and_then(|id| world.get_loot_table(id)) else {
            return true;
        };
        let items = loot_table.generate_loot_with_context(
            rand::random(),
            &crate::world::loot::LootContextParameters {
                world: Some(world),
                position: Some(spawner_pos.to_centered_f64()),
                ..Default::default()
            },
        );
        if items.is_empty() {
            return true;
        }
        let ticket = TrialTicket::capture(world, spawner_pos);
        if !reward::eject(world, spawner_pos, items, || ticket.is_current(world)) {
            return false;
        }
        world.sync_world_event(WorldEvent::AnimationTrialSpawnerEjectItem, spawner_pos, 0);
        true
    }

    pub fn tick_server(&mut self, world: &Arc<World>, spawner_pos: BlockPos, is_ominous: bool) {
        self.is_ominous = is_ominous;
        let current_state = self.get_state(world, spawner_pos);

        let max_dist_sq = Self::MAX_MOB_TRACKING_DISTANCE_SQR;
        let center = spawner_pos.to_centered_f64();
        let mut removed = false;
        self.data.current_mobs.retain(|id| {
            if let Some(entity) = world.get_entity_by_uuid(*id) {
                let ent = entity.get_entity();
                if ent.is_alive()
                    && entity
                        .get_living_entity()
                        .is_none_or(crate::entity::living::LivingEntity::is_alive)
                    && ent.pos.load().squared_distance_to_vec(&center) <= max_dist_sq
                {
                    return true;
                }
            }
            removed = true;
            false
        });

        if removed {
            let game_time = world
                .level_time
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .query_gametime();
            self.data.next_mob_spawns_at =
                game_time + i64::from(self.active_config().ticks_between_spawn);
        }

        let ticket = TrialTicket::capture(world, spawner_pos);
        let next_state = self.tick_and_get_next(world, spawner_pos, current_state);
        if next_state != current_state && ticket.is_current(world) {
            self.set_state(world, spawner_pos, next_state);
        }
    }

    #[allow(clippy::too_many_lines)]
    fn tick_and_get_next(
        &mut self,
        world: &Arc<World>,
        spawner_pos: BlockPos,
        current_state: TrialSpawnerState,
    ) -> TrialSpawnerState {
        let game_time = world
            .level_time
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .query_gametime();
        let can_spawn = self.can_spawn_in_level(world);
        let has_mob = matches!(
            current_state,
            TrialSpawnerState::Inactive
                | TrialSpawnerState::WaitingForPlayers
                | TrialSpawnerState::Active
        ) && self.prepare_preview(world);

        match current_state {
            TrialSpawnerState::Inactive => {
                if can_spawn && has_mob {
                    TrialSpawnerState::WaitingForPlayers
                } else {
                    TrialSpawnerState::Inactive
                }
            }
            TrialSpawnerState::WaitingForPlayers => {
                if !can_spawn || !has_mob {
                    return TrialSpawnerState::Inactive;
                }

                let newly_detected = self.try_detect_players(world, spawner_pos);

                if self.data.registered_players.is_empty() {
                    TrialSpawnerState::WaitingForPlayers
                } else {
                    if newly_detected {
                        let player_count = self.data.registered_players.len() as i32;
                        let event = if self.is_ominous {
                            WorldEvent::ParticlesTrialSpawnerDetectPlayerOminous
                        } else {
                            WorldEvent::ParticlesTrialSpawnerDetectPlayer
                        };
                        world.sync_world_event(event, spawner_pos, player_count);
                        world.play_sound(
                            Sound::BlockTrialSpawnerDetectPlayer,
                            SoundCategory::Blocks,
                            &spawner_pos.to_f64(),
                        );
                        world.play_sound(
                            Sound::BlockTrialSpawnerOpenShutter,
                            SoundCategory::Blocks,
                            &spawner_pos.to_f64(),
                        );
                        self.data.next_mob_spawns_at = game_time + Self::DETECT_PLAYER_SPAWN_BUFFER;
                    }
                    TrialSpawnerState::Active
                }
            }
            TrialSpawnerState::Active => {
                if !can_spawn || !has_mob {
                    return TrialSpawnerState::Inactive;
                }

                if self.try_detect_players(world, spawner_pos) {
                    // Existing participants do not keep postponing the wave.
                    self.data.next_mob_spawns_at = self
                        .data
                        .next_mob_spawns_at
                        .max(game_time.saturating_add(Self::DETECT_PLAYER_SPAWN_BUFFER));
                    let event = if self.is_ominous {
                        WorldEvent::ParticlesTrialSpawnerDetectPlayerOminous
                    } else {
                        WorldEvent::ParticlesTrialSpawnerDetectPlayer
                    };
                    world.sync_world_event(
                        event,
                        spawner_pos,
                        self.data.registered_players.len() as i32,
                    );
                }
                if self.is_ominous {
                    self.spawn_ominous_item_spawner(world, spawner_pos, game_time);
                }

                let (total_mobs_needed, max_simultaneous, ticks_between_spawn) = {
                    let active_config = self.active_config();
                    (
                        active_config
                            .calculate_target_total_mobs(self.data.registered_players.len()),
                        active_config
                            .calculate_target_simultaneous_mobs(self.data.registered_players.len()),
                        active_config.ticks_between_spawn,
                    )
                };

                if self.data.total_mobs_spawned >= total_mobs_needed
                    && self.data.current_mobs.is_empty()
                {
                    self.data.cooldown_ends_at =
                        game_time.saturating_add(self.config.target_cooldown_length);
                    self.data.total_mobs_spawned = 0;
                    self.data.ejecting_loot_table = self.active_config().pick_loot_table();
                    self.data.next_mob_spawns_at = game_time + 40;
                    TrialSpawnerState::WaitingForRewardEjection
                } else {
                    if self.data.total_mobs_spawned < total_mobs_needed
                        && (self.data.current_mobs.len() as i32) < max_simultaneous
                        && game_time >= self.data.next_mob_spawns_at
                        && let Some(uuid) = self.spawn_mob(world, spawner_pos)
                    {
                        self.data.current_mobs.insert(uuid);
                        self.data.next_spawn_data = self.active_config().pick_for_world(world);
                        self.data.total_mobs_spawned += 1;
                        self.data.next_mob_spawns_at = game_time + i64::from(ticks_between_spawn);
                    }
                    TrialSpawnerState::Active
                }
            }
            TrialSpawnerState::WaitingForRewardEjection => {
                if game_time >= self.data.next_mob_spawns_at {
                    world.play_sound(
                        Sound::BlockTrialSpawnerOpenShutter,
                        SoundCategory::Blocks,
                        &spawner_pos.to_f64(),
                    );
                    // The first payout is at +60 from the last kill; further
                    // ejections occur every 30 ticks on the same table.
                    self.data.next_mob_spawns_at = self
                        .data
                        .cooldown_ends_at
                        .saturating_sub(self.config.target_cooldown_length)
                        .saturating_add(60);
                    TrialSpawnerState::EjectingReward
                } else {
                    TrialSpawnerState::WaitingForRewardEjection
                }
            }
            TrialSpawnerState::EjectingReward => {
                if game_time >= self.data.next_mob_spawns_at {
                    if let Some(player_id) = self.data.registered_players.iter().copied().next() {
                        self.data.next_mob_spawns_at = game_time.saturating_add(30);
                        if self.data.ejecting_loot_table.is_none() {
                            self.data.ejecting_loot_table = self.active_config().pick_loot_table();
                        }
                        if !Self::try_eject_reward(
                            world,
                            spawner_pos,
                            self.data.ejecting_loot_table.as_deref(),
                        ) {
                            return TrialSpawnerState::EjectingReward;
                        }
                        self.data.registered_players.remove(&player_id);
                        world.play_sound(
                            Sound::BlockTrialSpawnerEjectItem,
                            SoundCategory::Blocks,
                            &spawner_pos.to_f64(),
                        );
                        TrialSpawnerState::EjectingReward
                    } else {
                        world.play_sound(
                            Sound::BlockTrialSpawnerCloseShutter,
                            SoundCategory::Blocks,
                            &spawner_pos.to_f64(),
                        );
                        self.data.ejecting_loot_table = None;
                        TrialSpawnerState::Cooldown
                    }
                } else {
                    TrialSpawnerState::EjectingReward
                }
            }
            TrialSpawnerState::Cooldown => {
                if !self.is_ominous {
                    self.try_detect_players(world, spawner_pos);
                    if self.is_ominous {
                        self.data.total_mobs_spawned = 0;
                        self.data.next_mob_spawns_at =
                            game_time.saturating_add(Self::DETECT_PLAYER_SPAWN_BUFFER);
                        return TrialSpawnerState::Active;
                    }
                    // A passerby without an omen did not join another trial.
                    self.data.registered_players.clear();
                }

                if game_time >= self.data.cooldown_ends_at {
                    self.data.reset();
                    if self.is_ominous {
                        self.remove_ominous(world, spawner_pos);
                    }
                    TrialSpawnerState::WaitingForPlayers
                } else {
                    TrialSpawnerState::Cooldown
                }
            }
        }
    }

    pub fn override_entity_to_spawn(
        &mut self,
        entity_type: &'static EntityType,
        world: &Arc<World>,
        spawner_pos: BlockPos,
    ) {
        self.data.reset();
        self.config = self.config.override_entity(entity_type);
        self.set_state(world, spawner_pos, TrialSpawnerState::Inactive);
    }

    pub const fn set_player_detector(&mut self, player_detector: PlayerDetector) {
        self.player_detector = player_detector;
    }

    pub const fn override_peaceful_and_mob_spawn_rule(&mut self) {
        self.override_peaceful_and_mob_spawn_rule = true;
    }
}

/// Replacing an actor or using a spawn egg while a plugin runs invalidates
/// the old trial. Pin its allocation so a replacement can never compare equal.
struct TrialTicket {
    position: BlockPos,
    actor: Option<Arc<dyn BlockEntity>>,
    revision: u64,
}

impl TrialTicket {
    fn capture(world: &World, position: BlockPos) -> Self {
        let actor = world.get_block_entity(&position);
        let revision = actor
            .as_ref()
            .and_then(|owner| owner.as_any().downcast_ref::<TrialSpawnerBlockEntity>())
            .map_or(0, |live| live.revision.load(AtomicOrdering::Acquire));
        Self {
            position,
            actor,
            revision,
        }
    }

    fn is_current(&self, world: &World) -> bool {
        let Some(owner) = &self.actor else {
            return world.get_block_entity(&self.position).is_none();
        };
        owner
            .as_any()
            .downcast_ref::<TrialSpawnerBlockEntity>()
            .is_some_and(|actor| {
                actor.revision.load(AtomicOrdering::Acquire) == self.revision
                    && world
                        .get_block_entity(&self.position)
                        .is_some_and(|live| Arc::ptr_eq(&live, owner))
                    && world.get_block(&self.position).id == sculith_data::BlockId::TRIAL_SPAWNER
            })
    }
}

pub struct TrialSpawnerBlockEntity {
    pub position: BlockPos,
    pub trial_spawner: Mutex<TrialSpawner>,
    operation: reward::Operation,
    revision: AtomicU64,
    world: OnceLock<Weak<World>>,
}

impl BlockEntity for TrialSpawnerBlockEntity {
    fn set_world(&self, world: Weak<World>) {
        let _ = self.world.set(world);
    }

    fn bedrock_block_actor_data(&self, state: sculith_data::BlockStateId) -> Option<NbtCompound> {
        if state.to_block_id() == sculith_data::BlockId::TRIAL_SPAWNER {
            self.bedrock_preview()
        } else {
            None
        }
    }

    fn resource_location(&self) -> &'static str {
        Self::ID
    }

    fn get_position(&self) -> BlockPos {
        self.position
    }

    fn tick(&self, world: &Arc<World>) {
        let Some(_operation) = self.operation.enter() else {
            return;
        };
        let (block, state) = world.get_block_and_state_id(&self.position);
        if block.id != sculith_data::BlockId::TRIAL_SPAWNER {
            return;
        }
        let props = TrialSpawnerLikeProperties::from_state_id(state);
        let now = world.get_world_age();
        let ticket = TrialTicket::capture(world, self.position);
        let Some(actor) = &ticket.actor else {
            return;
        };
        if !actor
            .as_any()
            .downcast_ref::<Self>()
            .is_some_and(|live| std::ptr::eq(live, self))
        {
            return;
        }

        // Never hold the actor mutex during a world mutation or spawn hook.
        // NBT readers see the previous complete tick until the new one commits.
        let mut next = {
            let spawner = self
                .trial_spawner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            match props.trial_spawner_state {
                TrialSpawnerState::WaitingForRewardEjection | TrialSpawnerState::EjectingReward
                    if now < spawner.data.next_mob_spawns_at =>
                {
                    return;
                }
                TrialSpawnerState::Cooldown
                    if props.ominous && now < spawner.data.cooldown_ends_at =>
                {
                    return;
                }
                TrialSpawnerState::WaitingForPlayers
                    if spawner.player_detector == PlayerDetector::NoCreativePlayers
                        && spawner.data.registered_players.is_empty()
                        && spawner.can_spawn_in_level(world)
                        && spawner
                            .data
                            .next_spawn_data
                            .as_ref()
                            .is_some_and(|spawn| self.visible_type(spawn).is_some())
                        && !spawner.has_nearby_player(world, self.position) =>
                {
                    return;
                }
                _ => {}
            }
            spawner.clone()
        };
        next.tick_server(world, self.position, props.ominous);
        if !ticket.is_current(world) {
            return;
        }
        let changed = {
            let mut live = self
                .trial_spawner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if ticket.revision != self.revision.load(AtomicOrdering::Acquire) {
                return;
            }
            let changed = next.data.total_mobs_spawned != live.data.total_mobs_spawned
                || next.data.registered_players.len() != live.data.registered_players.len()
                || next.data.current_mobs.len() != live.data.current_mobs.len()
                || next.data.next_mob_spawns_at != live.data.next_mob_spawns_at
                || next.data.next_spawn_data.is_some() != live.data.next_spawn_data.is_some()
                || next.is_ominous != live.is_ominous;
            *live = next;
            changed
        };
        if changed {
            world.update_block_entity(actor);
        }
    }

    fn from_nbt(nbt: &NbtCompound, position: BlockPos) -> Self
    where
        Self: Sized,
    {
        let mut spawner = TrialSpawner::default();
        spawner.load(nbt);
        Self {
            position,
            operation: reward::Operation::default(),
            revision: AtomicU64::new(0),
            world: OnceLock::new(),
            trial_spawner: Mutex::new(spawner),
        }
    }

    fn write_nbt(&self, nbt: &mut NbtCompound) {
        if let Ok(spawner) = self.trial_spawner.lock() {
            spawner.store(nbt);
        }
    }

    fn chunk_data_nbt(&self) -> Option<NbtCompound> {
        self.trial_spawner.try_lock().ok().map(|spawner| {
            let mut nbt = NbtCompound::new();
            if let Some(spawn) = &spawner.data.next_spawn_data
                && let Some(kind) = self.visible_type(spawn)
            {
                nbt.put_compound(
                    "spawn_data",
                    Self::display_spawn(kind, spawn.raw_entity_nbt.as_ref()),
                );
            }
            nbt.put_long("next_mob_spawns_at", spawner.data.next_mob_spawns_at);
            nbt
        })
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

impl TrialSpawnerBlockEntity {
    pub const ID: &'static str = "minecraft:trial_spawner";

    #[must_use]
    pub fn new(position: BlockPos) -> Self {
        Self {
            position,
            operation: reward::Operation::default(),
            revision: AtomicU64::new(0),
            world: OnceLock::new(),
            trial_spawner: Mutex::new(TrialSpawner::default()),
        }
    }

    #[must_use]
    pub fn with_config(position: BlockPos, config: TrialSpawnerFullConfig) -> Self {
        Self {
            position,
            operation: reward::Operation::default(),
            revision: AtomicU64::new(0),
            world: OnceLock::new(),
            trial_spawner: Mutex::new(TrialSpawner::new(config, PlayerDetector::default())),
        }
    }

    #[must_use]
    pub fn from_key(position: BlockPos, key: &TrialSpawnerKey) -> Self {
        Self::with_config(position, TrialSpawnerFullConfig::from_key(key))
    }

    pub fn set_entity_type(&self, entity_type: &'static EntityType, world: &Arc<World>) {
        self.reconfigure(world, |config| config.override_entity(entity_type));
    }

    pub fn set_trial_spawner_key(&self, key: &TrialSpawnerKey, world: &Arc<World>) {
        self.reconfigure(world, |_| TrialSpawnerFullConfig::from_key(key));
    }

    fn reconfigure(
        &self,
        world: &Arc<World>,
        update: impl FnOnce(&TrialSpawnerFullConfig) -> TrialSpawnerFullConfig,
    ) {
        {
            let mut spawner = self
                .trial_spawner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            spawner.config = update(&spawner.config);
            spawner.data.reset();
            self.revision.fetch_add(1, AtomicOrdering::Release)
        };
        let (block, state) = world.get_block_and_state_id(&self.position);
        if block.id == sculith_data::BlockId::TRIAL_SPAWNER {
            let mut props = TrialSpawnerLikeProperties::from_state_id(state);
            props.trial_spawner_state = TrialSpawnerState::Inactive;
            world.set_block_state_if(
                &self.position,
                props.to_state_id(block),
                sculith_world::world::BlockFlags::NOTIFY_ALL,
                |current| current == state,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trial_spawner_config_scaling() {
        let config = TrialSpawnerConfig {
            total_mobs: 6.0,
            simultaneous_mobs: 2.0,
            total_mobs_added_per_player: 2.0,
            simultaneous_mobs_added_per_player: 1.0,
            ..Default::default()
        };

        // 1 player
        assert_eq!(config.calculate_target_total_mobs(1), 6);
        assert_eq!(config.calculate_target_simultaneous_mobs(1), 2);

        // 2 players
        assert_eq!(config.calculate_target_total_mobs(2), 8);
        assert_eq!(config.calculate_target_simultaneous_mobs(2), 3);

        // 3 players
        assert_eq!(config.calculate_target_total_mobs(3), 10);
        assert_eq!(config.calculate_target_simultaneous_mobs(3), 4);
    }

    #[test]
    fn trial_spawner_nbt_roundtrip() {
        let mut original = TrialSpawner::default();
        let test_uuid = Uuid::new_v4();
        original.data.registered_players.insert(test_uuid);
        original.data.total_mobs_spawned = 3;
        original.data.cooldown_ends_at = 12345;
        original.config.target_cooldown_length = 36000;
        original.config.required_player_range = 14;

        let mut nbt = NbtCompound::new();
        original.store(&mut nbt);

        let mut loaded = TrialSpawner::default();
        loaded.load(&nbt);

        assert_eq!(loaded.data.total_mobs_spawned, 3);
        assert_eq!(loaded.data.cooldown_ends_at, 12345);
        assert_eq!(loaded.config.target_cooldown_length, 36000);
        assert_eq!(loaded.config.required_player_range, 14);
        assert!(loaded.data.registered_players.contains(&test_uuid));
    }
}

#[cfg(test)]
mod progression;
