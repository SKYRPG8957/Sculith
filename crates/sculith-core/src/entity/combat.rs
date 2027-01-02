use std::sync::Arc;
use std::sync::atomic::Ordering;

use crate::entity::EntityBase;
use crate::entity::decoration::armor_stand::ArmorStandEntity;
use crate::entity::living::LivingEntity;
use sculith_data::data_component::DataComponent;
use sculith_data::item_stack::ItemStack;
use sculith_data::tag::Taggable;
use sculith_data::world::WorldEvent;
use sculith_data::{
    Enchantment,
    attributes::Attributes,
    particle::Particle,
    sound::{Sound, SoundCategory},
};
use sculith_util::math::vector3::Vector3;

use crate::{
    entity::{Entity, player::Player},
    world::World,
};

/// Main-hand modifier above the player's base point of damage, measured on
/// Bedrock Dedicated Server 1.26.63.1. Stacks can override their own attributes.
pub(super) fn default_bedrock_melee_modifier(stack: &ItemStack) -> Option<f64> {
    if stack
        .patch
        .iter()
        .any(|(component, _)| *component == DataComponent::AttributeModifiers)
    {
        return None;
    }
    match stack.item.registry_key {
        "trident" => Some(8.0),
        "mace" => Some(5.0),
        name => {
            let (material, tool) = name.split_once('_')?;
            let tier = match material {
                "wooden" | "golden" => 0.0,
                "stone" | "copper" => 1.0,
                "iron" => 2.0,
                "diamond" => 3.0,
                "netherite" => 4.0,
                _ => return None,
            };
            let modifier = match tool {
                "sword" => 4.0,
                "axe" => 3.0,
                "pickaxe" | "hoe" => 2.0,
                "shovel" => 1.0,
                _ => return None,
            };
            Some(tier + modifier)
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttackType {
    Knockback,
    Critical,
    Sweeping,
    Strong,
    Weak,
}

impl AttackType {
    pub(super) fn for_weapon(
        player: &Player,
        charge: f32,
        weapon: &ItemStack,
        living_target: bool,
    ) -> Self {
        if charge <= 0.9 {
            return Self::Weak;
        }
        let entity = player.get_entity();
        if entity.is_sprinting() {
            return Self::Knockback;
        }
        if living_target && can_critical(&player.living_entity) {
            return Self::Critical;
        }

        // The full pack shares Java's sword sweep across both editions.
        if living_target
            && entity.on_ground.load(Ordering::Relaxed)
            && weapon.is_sword()
            && (player.client.java().is_some()
                || entity.world.load().full_vanilla
                || weapon.get_enchantment_level(&Enchantment::SWEEPING_EDGE) > 0)
        {
            let speed = player
                .living_entity
                .get_attribute_value(&Attributes::MOVEMENT_SPEED);
            if entity.known_movement().horizontal_length_squared() < (speed * 2.5).powi(2) {
                return Self::Sweeping;
            }
        }
        Self::Strong
    }
}

fn can_critical(attacker: &LivingEntity) -> bool {
    let entity = &attacker.entity;
    !entity.on_ground.load(Ordering::Relaxed)
        && attacker.fall_distance.load() > 0.0
        && !entity.has_vehicle()
        && !attacker.is_in_water()
        && !attacker.has_effect(&sculith_data::effect::StatusEffect::BLINDNESS)
        && !attacker.on_climbable()
}

fn sweep_target(
    attacker: &dyn EntityBase,
    primary: &dyn EntityBase,
    other: &dyn EntityBase,
) -> bool {
    let entity = other.get_entity();
    entity.entity_id != primary.get_entity().entity_id
        && !entity.is_removed()
        && !other.is_spectator()
        && other
            .get_living_entity()
            .is_some_and(|living| !living.is_dead_or_dying())
        && attacker
            .get_entity()
            .pos
            .load()
            .squared_distance_to_vec(&entity.pos.load())
            < 9.0
        && !attacker.is_allied_to(other)
        && !other
            .cast_any()
            .downcast_ref::<ArmorStandEntity>()
            .is_some_and(ArmorStandEntity::is_marker)
}

pub(super) fn sweep(
    world: &World,
    attacker: &Player,
    primary: &dyn EntityBase,
    weapon: &ItemStack,
    damage: f32,
    charge: f32,
    config: &sculith_config::PVPConfig,
) {
    let entity = attacker.get_entity();
    let level = weapon
        .get_enchantment_level(&Enchantment::SWEEPING_EDGE)
        .max(0) as f32;
    let mut ratio = level / (level + 1.0);
    if world.full_vanilla {
        let attribute = attacker
            .living_entity
            .get_attribute_value(&Attributes::SWEEPING_DAMAGE_RATIO);
        ratio = (ratio + attribute as f32).min(1.0);
    }
    let base = 1.0 + damage * ratio;
    let bounds = primary
        .get_entity()
        .bounding_box
        .load()
        .expand(1.0, 0.25, 1.0);
    for other in world.get_all_at_box(&bounds) {
        let target = other.as_ref();
        if !sweep_target(attacker, primary, target)
            || target
                .get_player()
                .is_some_and(|player| player.pvp_restriction(world, config).is_some())
        {
            continue;
        }
        let amount = if world.full_vanilla {
            crate::enchantment::EnchantmentHelper::modify_damage_against(
                weapon,
                f64::from(base),
                Some(target.get_entity().entity_type),
            ) as f32
                * charge
        } else {
            base
        };
        let old_velocity = target.get_entity().velocity.load();
        if target.damage_with_context(
            target,
            amount,
            sculith_data::damage::DamageType::PLAYER_ATTACK,
            None,
            Some(attacker),
            Some(attacker),
        ) {
            if config.knockback {
                apply_directional_knockback(entity, target, 0.4, amount);
            }
            sync_hit_player_velocity(target, old_velocity);
        }
    }
}

/// Checks smash eligibility, rejecting stale fall distance after a ground-only packet.
pub fn can_smash_attack(attacker: &LivingEntity) -> bool {
    attacker.fall_distance.load() > 1.5
        && !attacker.entity.on_ground.load(Ordering::Relaxed)
        && !attacker.entity.is_fall_flying()
}

/// Vanilla `MaceItem.getAttackDamageBonus`, before the enchantment part.
pub fn mace_smash_damage_bonus(fall_distance: f64) -> f64 {
    if fall_distance <= 3.0 {
        4.0 * fall_distance
    } else if fall_distance <= 8.0 {
        2.0f64.mul_add(fall_distance - 3.0, 12.0)
    } else {
        22.0 + fall_distance - 8.0
    }
}

/// Vanilla `MaceItem.knockback`: pushes everything near the victim away from it.
pub fn mace_smash_knockback(world: &World, attacker: &dyn EntityBase, victim: &dyn EntityBase) {
    let victim_entity = victim.get_entity();
    world.sync_world_event(
        WorldEvent::ParticlesSmashAttack,
        victim_entity.get_on_pos(),
        750,
    );

    let victim_pos = victim_entity.pos.load();
    let heavy = attacker
        .get_living_entity()
        .is_some_and(|living| living.fall_distance.load() > 5.0);
    let search_box = victim_entity.bounding_box.load().expand(3.5, 3.5, 3.5);
    let nearby_entities = world.get_entities_at_box(&search_box).into_iter().chain(
        world
            .get_players_at_box(&search_box)
            .into_iter()
            .map(|player| player as Arc<dyn EntityBase>),
    );

    for nearby in nearby_entities {
        let Some(nearby_living) = nearby.get_living_entity() else {
            continue;
        };
        if !mace_smash_can_knockback(attacker, victim, nearby.as_ref()) {
            continue;
        }
        let direction = nearby.get_entity().pos.load() - victim_pos;
        let resistance = nearby_living.get_attribute_value(&Attributes::KNOCKBACK_RESISTANCE);
        let power = (3.5 - direction.length())
            * f64::from(0.7f32)
            * if heavy { 2.0 } else { 1.0 }
            * (1.0 - resistance);
        if power > 0.0 {
            let push = direction.normalize() * power;
            let velocity = Vector3::new(push.x, f64::from(0.7f32), push.z);
            let entity = nearby.get_entity();
            if let Some(player) = nearby.get_player() {
                player.set_velocity(entity.velocity.load() + velocity);
            } else {
                entity.add_velocity(velocity);
            }
        }
    }
}

fn mace_smash_can_knockback(
    attacker: &dyn EntityBase,
    victim: &dyn EntityBase,
    nearby: &dyn EntityBase,
) -> bool {
    let nearby_entity = nearby.get_entity();
    let victim_entity = victim.get_entity();
    if nearby.is_spectator()
        || nearby_entity.entity_id == attacker.get_entity().entity_id
        || nearby_entity.entity_id == victim_entity.entity_id
        || attacker.is_allied_to(nearby)
    {
        return false;
    }
    // Vanilla checks the owner against the victim here, not the attacker.
    if let Some(mob) = nearby.get_mob()
        && mob.is_tamed()
        && victim.get_living_entity().is_some()
        && mob.get_owner_uuid() == Some(victim_entity.entity_uuid)
    {
        return false;
    }
    if nearby
        .cast_any()
        .downcast_ref::<ArmorStandEntity>()
        .is_some_and(ArmorStandEntity::is_marker)
    {
        return false;
    }
    if victim_entity
        .pos
        .load()
        .squared_distance_to_vec(&nearby_entity.pos.load())
        > 3.5 * 3.5
    {
        return false;
    }
    !nearby.get_player().is_some_and(|player| {
        player.is_creative()
            && player
                .abilities
                .lock()
                .is_ok_and(|abilities| abilities.flying)
    })
}

/// Scales a knockback `strength` by a living entity's knockback resistance,
/// mirroring vanilla `LivingEntity.knockback`: `strength *= 1.0 - resistance`.
/// A resistance of 1.0 (iron golem, warden, ...) cancels the knockback entirely.
pub fn knockback_after_resistance(strength: f64, resistance: f64) -> f64 {
    strength * (1.0 - resistance)
}

pub fn handle_knockback(attacker: &Entity, victim: &dyn EntityBase, strength: f64, damage: f32) {
    apply_directional_knockback(attacker, victim, strength * 0.5, damage);
    // Slow the attacker once for the primary knockback, never for each secondary victim.
    let velocity = attacker.velocity.load();
    attacker.velocity.store(velocity.multiply(0.6, 1.0, 0.6));
}

fn apply_directional_knockback(
    attacker: &Entity,
    victim: &dyn EntityBase,
    strength: f64,
    damage: f32,
) {
    let resistance = victim.get_living_entity().map_or(0.0, |living| {
        living.get_attribute_value(&Attributes::KNOCKBACK_RESISTANCE)
    });
    // Resistance is checked in `apply_knockback`, so full resistance still fires the events
    if strength > 0.0 {
        let yaw = attacker.yaw.load();
        let x = f64::from((yaw.to_radians()).sin());
        let z = f64::from(-(yaw.to_radians()).cos());
        let handled = victim
            .get_mob()
            .is_some_and(|mob| mob.mob_knockback(strength, x, z, Some(attacker), damage, false));
        if !handled {
            victim.get_entity().apply_knockback(
                knockback_after_resistance(strength, resistance),
                x,
                z,
                Some(attacker),
            );
        }
    }
}

/// End of vanilla `Player.causeExtraKnockback`: a hit player gets its knockback only for
/// itself, and the server keeps the old movement.
pub fn sync_hit_player_velocity(victim: &dyn EntityBase, old_movement: Vector3<f64>) {
    let Some(victim_player) = victim.get_player() else {
        return;
    };
    let entity = victim.get_entity();
    if !entity.sync_velocity.swap(false, Ordering::SeqCst) {
        return;
    }
    if let Some(velocity) = victim_player.fire_velocity_event(entity.velocity.load()) {
        victim_player.send_own_velocity(velocity);
    }
    entity.velocity.store(old_movement);
}

pub fn spawn_sweep_particle(attacker_entity: &Entity, world: &World, pos: &Vector3<f64>) {
    let yaw = attacker_entity.yaw.load();
    let d = -f64::from((yaw.to_radians()).sin());
    let e = f64::from((yaw.to_radians()).cos());

    let scale = 0.5;
    let body_y = f64::from(attacker_entity.height()).mul_add(scale, pos.y);

    world.spawn_particle(
        Vector3::new(pos.x + d, body_y, pos.z + e),
        Vector3::new(0.0, 0.0, 0.0),
        0.0,
        0,
        Particle::SweepAttack,
    );
}

pub fn player_attack_sound(pos: &Vector3<f64>, world: &World, attack_type: AttackType) {
    match attack_type {
        AttackType::Knockback => {
            world.play_sound(
                Sound::EntityPlayerAttackKnockback,
                SoundCategory::Players,
                pos,
            );
        }
        AttackType::Critical => {
            world.play_sound(Sound::EntityPlayerAttackCrit, SoundCategory::Players, pos);
        }
        AttackType::Sweeping => {
            world.play_sound(Sound::EntityPlayerAttackSweep, SoundCategory::Players, pos);
        }
        AttackType::Strong => {
            world.play_sound(Sound::EntityPlayerAttackStrong, SoundCategory::Players, pos);
        }
        AttackType::Weak => {
            world.play_sound(Sound::EntityPlayerAttackWeak, SoundCategory::Players, pos);
        }
    }
}

/// Damage reduction rules for the shared simulation.
pub struct CombatRules;

impl CombatRules {
    pub const MAX_ARMOR: f32 = 20.0;
    pub const ARMOR_PROTECTION_DIVIDER: f32 = 25.0;
    pub const BASE_ARMOR_TOUGHNESS: f32 = 2.0;
    pub const MIN_ARMOR_RATIO: f32 = 0.2;

    /// Calculates damage after armor, armor toughness and Breach.
    #[must_use]
    pub fn get_damage_after_absorb(
        damage: f32,
        total_armor: f32,
        armor_toughness: f32,
        breach_level: u32,
    ) -> f32 {
        let toughness = Self::BASE_ARMOR_TOUGHNESS + armor_toughness / 4.0;
        let real_armor = (total_armor - damage / toughness)
            .clamp(total_armor * Self::MIN_ARMOR_RATIO, Self::MAX_ARMOR);
        let mut armor_fraction = real_armor / Self::ARMOR_PROTECTION_DIVIDER;

        if breach_level > 0 {
            let mut effectiveness = 1.0f32;
            Enchantment::BREACH.modify_armor_effectiveness(breach_level as i32, &mut effectiveness);
            // Bedrock removes the enchantment's percentage points from the computed reduction.
            let penetration = 1.0 - effectiveness.clamp(0.0, 1.0);
            armor_fraction = (armor_fraction - penetration).max(0.0);
        }

        let damage_multiplier = 1.0 - armor_fraction;
        damage * damage_multiplier
    }

    /// Calculates damage after magic/enchantment armor reduction, mirroring vanilla `CombatRules.getDamageAfterMagicAbsorb`.
    #[must_use]
    pub fn get_damage_after_magic_absorb(damage: f32, total_magic_armor: f32) -> f32 {
        let real_armor = total_magic_armor.clamp(0.0, Self::MAX_ARMOR);
        damage * (1.0 - real_armor / Self::ARMOR_PROTECTION_DIVIDER)
    }
}

pub const RESET_DAMAGE_STATUS_TIME: i64 = 100;
pub const RESET_COMBAT_STATUS_TIME: i64 = 300;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FallLocation {
    Generic,
    Ladder,
    Vines,
    WeepingVines,
    TwistingVines,
    Scaffolding,
    OtherClimbable,
    Water,
}

impl FallLocation {
    #[must_use]
    pub const fn language_key(self) -> &'static str {
        match self {
            Self::Generic => "death.fell.accident.generic",
            Self::Ladder => "death.fell.accident.ladder",
            Self::Vines => "death.fell.accident.vines",
            Self::WeepingVines => "death.fell.accident.weeping_vines",
            Self::TwistingVines => "death.fell.accident.twisting_vines",
            Self::Scaffolding => "death.fell.accident.scaffolding",
            Self::OtherClimbable => "death.fell.accident.other_climbable",
            Self::Water => "death.fell.accident.water",
        }
    }

    pub fn get_current_fall_location(
        living: &crate::entity::living::LivingEntity,
        world: &World,
    ) -> Self {
        let pos = living
            .climbing_pos
            .load()
            .unwrap_or_else(|| living.entity.block_pos.load());
        let block = world.get_block(&pos);
        if block == &sculith_data::Block::LADDER
            || block.has_tag(&sculith_data::tag::Block::MINECRAFT_TRAPDOORS)
        {
            Self::Ladder
        } else if block == &sculith_data::Block::VINE {
            Self::Vines
        } else if block == &sculith_data::Block::WEEPING_VINES
            || block == &sculith_data::Block::WEEPING_VINES_PLANT
        {
            Self::WeepingVines
        } else if block == &sculith_data::Block::TWISTING_VINES
            || block == &sculith_data::Block::TWISTING_VINES_PLANT
        {
            Self::TwistingVines
        } else if block == &sculith_data::Block::SCAFFOLDING {
            Self::Scaffolding
        } else if living.entity.is_in_water() {
            Self::Water
        } else if block.has_tag(&sculith_data::tag::Block::MINECRAFT_CLIMBABLE) {
            Self::OtherClimbable
        } else {
            Self::Generic
        }
    }
}

#[derive(Clone)]
pub struct CombatEntry {
    pub damage_type: sculith_data::damage::DamageType,
    pub damage: f32,
    pub fall_location: Option<FallLocation>,
    pub fall_distance: f32,
    pub timestamp: i64,
    pub source_id: Option<i32>,
    pub attacker_id: Option<i32>,
    pub attacker_name: Option<sculith_util::text::TextComponent>,
    pub attacker_item_name: Option<sculith_util::text::TextComponent>,
    pub attacker_is_living: bool,
    pub attacker_is_player: bool,
}

#[derive(Default)]
pub struct CombatTracker {
    entries: Vec<CombatEntry>,
    last_damage_time: i64,
    combat_start_time: i64,
    combat_end_time: i64,
    in_combat: bool,
    taking_damage: bool,
}

impl CombatTracker {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[allow(clippy::too_many_arguments)]
    pub fn record_damage(
        &mut self,
        current_tick: i64,
        is_alive: bool,
        fall_distance: f32,
        fall_location: FallLocation,
        damage_type: sculith_data::damage::DamageType,
        damage: f32,
        source: Option<&dyn EntityBase>,
        cause: Option<&dyn EntityBase>,
    ) {
        self.recheck_status(current_tick, is_alive);

        let attacker = cause.or(source);
        let attacker_id = attacker.map(|e| e.get_entity().entity_id);
        let attacker_name = attacker.map(super::EntityBase::get_display_name);
        let attacker_is_living = attacker.is_some_and(|e| e.get_living_entity().is_some());
        let attacker_is_player = attacker.is_some_and(|e| {
            e.get_entity().entity_type == &sculith_data::entity::EntityType::PLAYER
        });

        // Check for custom named item in attacker's main hand
        let attacker_item_name =
            attacker.and_then(|e| {
                if let Some(player) = e.get_player() {
                    let hand_stack = player
                        .inventory()
                        .get_stack_in_hand(sculith_util::Hand::Right);
                    if !hand_stack.is_empty()
                    && let Some(custom_name) = hand_stack
                        .get_data_component::<sculith_data::data_component_impl::CustomNameImpl>()
                {
                    return Some(custom_name.name.clone());
                }
                } else if let Some(living) = e.get_living_entity() {
                    let equip_guard = living
                        .entity_equipment
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if let Some(stack) = equip_guard
                    .equipment
                    .get(&sculith_data::data_component_impl::EquipmentSlot::MAIN_HAND)
                    && !stack.is_empty()
                    && let Some(custom_name) = stack
                        .get_data_component::<sculith_data::data_component_impl::CustomNameImpl>()
                {
                    return Some(custom_name.name.clone());
                }
                }
                None
            });

        let entry = CombatEntry {
            damage_type,
            damage,
            fall_location: Some(fall_location),
            fall_distance,
            timestamp: current_tick,
            source_id: source.map(|e| e.get_entity().entity_id),
            attacker_id,
            attacker_name,
            attacker_item_name,
            attacker_is_living,
            attacker_is_player,
        };

        self.entries.push(entry);
        self.last_damage_time = current_tick;
        self.taking_damage = true;

        if !self.in_combat && is_alive && attacker_is_living {
            self.in_combat = true;
            self.combat_start_time = current_tick;
            self.combat_end_time = self.combat_start_time;
        }
    }

    pub fn recheck_status(&mut self, current_tick: i64, is_alive: bool) {
        let reset = if self.in_combat {
            RESET_COMBAT_STATUS_TIME
        } else {
            RESET_DAMAGE_STATUS_TIME
        };
        if self.taking_damage && (!is_alive || current_tick - self.last_damage_time > reset) {
            self.taking_damage = false;
            self.in_combat = false;
            self.combat_end_time = current_tick;
            self.entries.clear();
        }
    }

    #[must_use]
    pub const fn get_combat_duration(&self, current_tick: i64) -> i64 {
        if self.in_combat {
            current_tick - self.combat_start_time
        } else {
            self.combat_end_time - self.combat_start_time
        }
    }

    #[must_use]
    pub const fn is_in_combat(&self) -> bool {
        self.in_combat
    }

    #[must_use]
    pub fn has_player_attacker(&self) -> bool {
        self.entries.iter().any(|e| e.attacker_is_player)
    }

    #[must_use]
    pub fn get_killer_entry(&self) -> Option<&CombatEntry> {
        let mut best_living: Option<&CombatEntry> = None;
        let mut best_player: Option<&CombatEntry> = None;
        let mut max_living_dmg = 0.0f32;
        let mut max_player_dmg = 0.0f32;

        for entry in &self.entries {
            if entry.attacker_is_player && (best_player.is_none() || entry.damage > max_player_dmg)
            {
                max_player_dmg = entry.damage;
                best_player = Some(entry);
            }
            if entry.attacker_is_living && (best_living.is_none() || entry.damage > max_living_dmg)
            {
                max_living_dmg = entry.damage;
                best_living = Some(entry);
            }
        }

        if best_player.is_some() && max_player_dmg >= max_living_dmg / 3.0 {
            best_player
        } else {
            best_living
        }
    }

    #[must_use]
    pub fn get_death_message(
        &self,
        victim_name: sculith_util::text::TextComponent,
        kill_credit_name: Option<sculith_util::text::TextComponent>,
    ) -> sculith_util::text::TextComponent {
        if self.entries.is_empty() {
            return sculith_util::text::TextComponent::translate_cross(
                "death.attack.generic",
                "death.attack.generic",
                [victim_name],
            );
        }

        let killing_blow = &self.entries[self.entries.len() - 1];
        let killing_damage_type = killing_blow.damage_type;
        let knock_off_entry = self.get_most_significant_fall();

        match killing_damage_type.death_message_type {
            sculith_data::damage::DeathMessageType::FallVariants => {
                if let Some(knock_off) = knock_off_entry {
                    Self::get_fall_message(victim_name, knock_off, killing_blow)
                } else {
                    let loc = killing_blow.fall_location.unwrap_or(FallLocation::Generic);
                    sculith_util::text::TextComponent::translate_cross(
                        loc.language_key(),
                        loc.language_key(),
                        [victim_name],
                    )
                }
            }
            sculith_data::damage::DeathMessageType::IntentionalGameDesign => {
                let death_msg = format!("death.attack.{}", killing_damage_type.message_id);
                let link = sculith_util::text::TextComponent::text("[")
                    .add_child(sculith_util::text::TextComponent::translate_cross(
                        format!("{death_msg}.link"),
                        format!("{death_msg}.link"),
                        [],
                    ))
                    .add_child(sculith_util::text::TextComponent::text("]"))
                    .click_event(sculith_util::text::click::ClickEvent::OpenUrl {
                        url: "https://bugs.mojang.com/browse/MCPE-28723".into(),
                    })
                    .hover_event(sculith_util::text::hover::HoverEvent::show_text(
                        sculith_util::text::TextComponent::text("MCPE-28723"),
                    ));

                sculith_util::text::TextComponent::translate_cross(
                    format!("{death_msg}.message"),
                    format!("{death_msg}.message"),
                    [victim_name, link],
                )
            }
            sculith_data::damage::DeathMessageType::Default => {
                self.get_default_death_message(victim_name, killing_blow, kill_credit_name)
            }
        }
    }

    fn get_most_significant_fall(&self) -> Option<&CombatEntry> {
        let mut result = None;
        let mut alternative = None;
        let mut alt_damage = 0.0f32;
        let mut best_fall = 0.0f32;

        for i in 0..self.entries.len() {
            let entry = &self.entries[i];
            let previous = (i > 0).then(|| &self.entries[i - 1]);
            let damage_type = entry.damage_type;
            let is_fake_fall = damage_type
                .has_tag(&sculith_data::tag::DamageType::MINECRAFT_ALWAYS_MOST_SIGNIFICANT_FALL);
            let fall_distance = if is_fake_fall {
                f32::MAX
            } else {
                entry.fall_distance
            };

            if (damage_type.has_tag(&sculith_data::tag::DamageType::MINECRAFT_IS_FALL)
                || is_fake_fall)
                && fall_distance > 0.0
                && (result.is_none() || fall_distance > best_fall)
            {
                if i > 0 {
                    result = previous;
                } else {
                    result = Some(entry);
                }
                best_fall = fall_distance;
            }

            if entry.fall_location.is_some() && (alternative.is_none() || entry.damage > alt_damage)
            {
                alternative = Some(entry);
                alt_damage = entry.damage;
            }
        }

        if best_fall > 5.0 && result.is_some() {
            result
        } else if alt_damage > 5.0 && alternative.is_some() {
            alternative
        } else {
            None
        }
    }

    fn get_fall_message(
        victim_name: sculith_util::text::TextComponent,
        knock_off_entry: &CombatEntry,
        killing_blow: &CombatEntry,
    ) -> sculith_util::text::TextComponent {
        let knock_off_type = knock_off_entry.damage_type;
        if !knock_off_type.has_tag(&sculith_data::tag::DamageType::MINECRAFT_IS_FALL)
            && !knock_off_type
                .has_tag(&sculith_data::tag::DamageType::MINECRAFT_ALWAYS_MOST_SIGNIFICANT_FALL)
        {
            let killer_name = killing_blow.attacker_name.as_ref();
            let attacker_name = knock_off_entry.attacker_name.as_ref();
            let attacker_item = knock_off_entry.attacker_item_name.clone();

            if let Some(attacker_name) = attacker_name
                && (killer_name.is_none() || killer_name != Some(attacker_name))
            {
                Self::get_message_for_assisted_fall(
                    victim_name,
                    attacker_name.clone(),
                    attacker_item,
                    "death.fell.assist.item",
                    "death.fell.assist",
                )
            } else if let Some(killer_name) = killer_name {
                Self::get_message_for_assisted_fall(
                    victim_name,
                    killer_name.clone(),
                    killing_blow.attacker_item_name.clone(),
                    "death.fell.finish.item",
                    "death.fell.finish",
                )
            } else {
                sculith_util::text::TextComponent::translate_cross(
                    "death.fell.killer",
                    "death.fell.killer",
                    [victim_name],
                )
            }
        } else {
            let loc = knock_off_entry
                .fall_location
                .unwrap_or(FallLocation::Generic);
            sculith_util::text::TextComponent::translate_cross(
                loc.language_key(),
                loc.language_key(),
                [victim_name],
            )
        }
    }

    fn get_message_for_assisted_fall(
        victim_name: sculith_util::text::TextComponent,
        attacker_name: sculith_util::text::TextComponent,
        attacker_item: Option<sculith_util::text::TextComponent>,
        message_with_item: &'static str,
        message_without_item: &'static str,
    ) -> sculith_util::text::TextComponent {
        if let Some(item_name) = attacker_item {
            sculith_util::text::TextComponent::translate_cross(
                message_with_item,
                message_with_item,
                [victim_name, attacker_name, item_name],
            )
        } else {
            sculith_util::text::TextComponent::translate_cross(
                message_without_item,
                message_without_item,
                [victim_name, attacker_name],
            )
        }
    }

    fn get_default_death_message(
        &self,
        victim_name: sculith_util::text::TextComponent,
        killing_blow: &CombatEntry,
        kill_credit_name: Option<sculith_util::text::TextComponent>,
    ) -> sculith_util::text::TextComponent {
        let damage_type = killing_blow.damage_type;
        let msg_id = damage_type.message_id;

        if let Some(attacker_name) = &killing_blow.attacker_name {
            if let Some(item_name) = &killing_blow.attacker_item_name {
                sculith_util::text::TextComponent::translate_cross(
                    format!("death.attack.{msg_id}.item"),
                    format!("death.attack.{msg_id}.item"),
                    [victim_name, attacker_name.clone(), item_name.clone()],
                )
            } else {
                sculith_util::text::TextComponent::translate_cross(
                    format!("death.attack.{msg_id}"),
                    format!("death.attack.{msg_id}"),
                    [victim_name, attacker_name.clone()],
                )
            }
        } else if let Some(killer_name) = kill_credit_name.or_else(|| {
            self.get_killer_entry()
                .and_then(|k| k.attacker_name.clone())
        }) {
            sculith_util::text::TextComponent::translate_cross(
                format!("death.attack.{msg_id}.player"),
                format!("death.attack.{msg_id}.player"),
                [victim_name, killer_name],
            )
        } else {
            sculith_util::text::TextComponent::translate_cross(
                format!("death.attack.{msg_id}"),
                format!("death.attack.{msg_id}"),
                [victim_name],
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use sculith_data::item::Item;

    use super::*;

    #[test]
    fn vanilla_melee_damage_yields_to_explicit_stack_attributes() {
        let sword = ItemStack::new(1, &Item::IRON_SWORD);
        assert_eq!(default_bedrock_melee_modifier(&sword), Some(6.0));
        let axe = ItemStack::new(1, &Item::DIAMOND_AXE);
        assert_eq!(default_bedrock_melee_modifier(&axe), Some(6.0));
        let mut removed = sword;
        removed
            .patch
            .push((DataComponent::AttributeModifiers, None));
        assert_eq!(default_bedrock_melee_modifier(&removed), None);
        let spear = ItemStack::new(1, &Item::IRON_SPEAR);
        assert_eq!(default_bedrock_melee_modifier(&spear), None);
    }

    #[test]
    fn breach_subtracts_from_the_calculated_armor_fraction() {
        let baseline = CombatRules::get_damage_after_absorb(6.0, 20.0, 8.0, 0);
        let diamond = CombatRules::get_damage_after_absorb(6.0, 20.0, 8.0, 4);
        let iron = CombatRules::get_damage_after_absorb(6.0, 15.0, 0.0, 4);
        assert!((baseline - 1.56).abs() < 0.000_01);
        assert!((diamond - 5.16).abs() < 0.000_01);
        assert!((iron - 6.0).abs() < 0.000_01);
    }

    #[test]
    fn zero_resistance_keeps_full_strength() {
        assert_eq!(knockback_after_resistance(0.4, 0.0), 0.4);
    }

    #[test]
    fn full_resistance_cancels_knockback() {
        // Iron golem / warden have KNOCKBACK_RESISTANCE == 1.0.
        assert_eq!(knockback_after_resistance(0.4, 1.0), 0.0);
    }

    #[test]
    fn partial_resistance_scales_strength() {
        // Ravager has KNOCKBACK_RESISTANCE == 0.75.
        assert!((knockback_after_resistance(0.4, 0.75) - 0.1).abs() < 1e-9);
    }

    #[test]
    fn over_full_resistance_is_negative_so_callers_skip_it() {
        // Stacked armour modifiers can push resistance above 1.0; the result is
        // negative and callers guard on `strength > 0.0`.
        assert!(knockback_after_resistance(0.4, 1.2) < 0.0);
    }

    use crate::entity::ai::test_support::world;
    use sculith_data::{Block, effect::StatusEffect, entity::EntityType, potion::Effect};
    use sculith_util::math::position::BlockPos;
    use sculith_world::{chunk::ChunkData, world::BlockFlags};

    #[tokio::test]
    async fn falling_does_not_crit_while_climbing_swimming_blind_or_riding() -> std::io::Result<()>
    {
        let folder = tempfile::tempdir()?;
        let level = world(&folder);
        let pos = BlockPos::new(4, 64, 4);
        level
            .level
            .loaded_chunks
            .insert(pos.chunk_position(), ChunkData::empty_sync(0, 0));
        let entity = Entity::new(level.clone(), pos.to_centered_f64(), &EntityType::PLAYER);
        let attacker = Arc::new(LivingEntity::new(entity));
        attacker.fall_distance.store(2.0);
        attacker.entity.on_ground.store(false, Ordering::Relaxed);
        assert!(can_critical(&attacker));
        attacker
            .entity
            .touching_water
            .store(true, Ordering::Relaxed);
        assert!(!can_critical(&attacker));
        attacker
            .entity
            .touching_water
            .store(false, Ordering::Relaxed);
        level.set_block_state(&pos, Block::LADDER.default_state.id, BlockFlags::empty());
        assert!(!can_critical(&attacker));
        level.set_block_state(&pos, Block::AIR.default_state.id, BlockFlags::empty());
        assert!(can_critical(&attacker));
        attacker.add_effect(Effect {
            effect_type: &StatusEffect::BLINDNESS,
            duration: 20,
            amplifier: 0,
            ambient: false,
            show_particles: false,
            show_icon: false,
            blend: false,
        });
        assert!(!can_critical(&attacker));
        attacker.remove_effect(&StatusEffect::BLINDNESS);
        assert!(can_critical(&attacker));
        let mount = Arc::new(Entity::new(level, pos.to_centered_f64(), &EntityType::PIG));
        mount.add_passenger_silently(mount.clone(), attacker.clone());
        assert!(!can_critical(&attacker));
        Ok(())
    }

    #[tokio::test]
    async fn sweep_selects_living_opponents_inside_three_blocks_and_applies_one_push()
    -> std::io::Result<()> {
        use crate::world::scoreboard::{CollisionRule, NameTagVisibility, NoTarget, Team};
        use sculith_util::text::{TextComponent, color::NamedColor};
        let folder = tempfile::tempdir()?;
        let level = world(&folder);
        let at = |x| Vector3::new(x, 70.0, 0.0);
        let actor = |x| LivingEntity::new(Entity::new(level.clone(), at(x), &EntityType::ZOMBIE));
        let attacker = actor(0.0);
        let primary = actor(2.0);
        let nearby = actor(2.9);
        let ally = actor(2.1);
        level
            .scoreboard
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .add_team(
                &NoTarget,
                Team {
                    name: "allies".into(),
                    display_name: TextComponent::empty(),
                    options: 0,
                    nametag_visibility: NameTagVisibility::Always,
                    collision_rule: CollisionRule::Always,
                    color: NamedColor::White,
                    player_prefix: TextComponent::empty(),
                    player_suffix: TextComponent::empty(),
                    players: vec![attacker.get_scoreboard_name(), ally.get_scoreboard_name()],
                },
            );
        assert!(sweep_target(&attacker, &primary, &nearby));
        assert!(!sweep_target(&attacker, &primary, &primary));
        assert!(!sweep_target(&attacker, &primary, &attacker));
        assert!(!sweep_target(&attacker, &primary, &actor(3.0)));
        assert!(!sweep_target(&attacker, &primary, &ally));
        let item = Entity::new(level.clone(), at(2.0), &EntityType::ITEM);
        assert!(!sweep_target(&attacker, &primary, &item));
        let marker = ArmorStandEntity::new(Entity::new(level, at(2.0), &EntityType::ARMOR_STAND));
        marker.set_marker(true);
        assert!(!sweep_target(&attacker, &primary, &marker));
        attacker.entity.yaw.store(0.0);
        let motion = Vector3::new(0.1, 0.0, 0.0);
        attacker.entity.velocity.store(motion);
        apply_directional_knockback(&attacker.entity, &nearby, 0.4, 1.0);
        assert!((nearby.entity.velocity.load().z - 0.4).abs() < 0.0001);
        assert_eq!(attacker.entity.velocity.load(), motion);
        Ok(())
    }
}
