pub(crate) mod bedrock_particles;
pub mod hunger;
pub mod infested;
pub mod oozing;
pub mod poison;
pub mod raid_omen;
pub mod regeneration;
pub mod saturation;
pub mod weaving;
pub mod wind_charged;
pub mod wither;

use sculith_data::damage::DamageType;
use sculith_data::effect::StatusEffect;
use sculith_data::potion::Effect;
use sculith_nbt::compound::NbtCompound;
use sculith_nbt::tag::NbtTag;
use tracing::warn;

use crate::entity::living::LivingEntity;
use crate::entity::{NBTStorage, NBTStorageInit};

pub trait MobEffect: Send + Sync {
    /// Returns true if `apply_effect_tick` should be called for the current tick and duration.
    fn should_apply_effect_tick(&self, _duration: i32, _amplifier: u8) -> bool {
        false
    }

    /// Applies periodic/tick-based effect logic on a living entity.
    fn apply_effect_tick(&self, _living: &LivingEntity, _amplifier: u8) {}

    /// Called when an entity carrying this effect is hurt.
    fn on_mob_hurt(
        &self,
        _living: &LivingEntity,
        _amplifier: u8,
        _damage_type: &DamageType,
        _damage_amount: f32,
    ) {
    }

    /// Called when an entity carrying this effect dies.
    fn on_mob_death(&self, _living: &LivingEntity, _amplifier: u8, _damage_type: &DamageType) {}
}

// Command instances of instant effects can have a duration greater than
// one tick. Reuse the same healing, undead inversion and damage rules.
struct InstantHealthOrDamage(&'static StatusEffect);

impl MobEffect for InstantHealthOrDamage {
    fn should_apply_effect_tick(&self, _duration: i32, _amplifier: u8) -> bool {
        true
    }

    fn apply_effect_tick(&self, living: &LivingEntity, amplifier: u8) {
        living.apply_instant_effect(self.0, amplifier, None, None);
    }
}

static HEAL: InstantHealthOrDamage = InstantHealthOrDamage(&StatusEffect::INSTANT_HEALTH);
static HARM: InstantHealthOrDamage = InstantHealthOrDamage(&StatusEffect::INSTANT_DAMAGE);

pub static REGENERATION: regeneration::RegenerationMobEffect = regeneration::RegenerationMobEffect;
pub static POISON: poison::PoisonMobEffect = poison::PoisonMobEffect;
pub static WITHER: wither::WitherMobEffect = wither::WitherMobEffect;
pub static HUNGER: hunger::HungerMobEffect = hunger::HungerMobEffect;
pub static SATURATION: saturation::SaturationMobEffect = saturation::SaturationMobEffect;
pub static RAID_OMEN: raid_omen::RaidOmenMobEffect = raid_omen::RaidOmenMobEffect;
pub static INFESTED: infested::InfestedMobEffect = infested::InfestedMobEffect;
pub static OOZING: oozing::OozingMobEffect = oozing::OozingMobEffect;
pub static WEAVING: weaving::WeavingMobEffect = weaving::WeavingMobEffect;
pub static WIND_CHARGED: wind_charged::WindChargedMobEffect = wind_charged::WindChargedMobEffect;

pub(super) fn ticking_effect(
    kind: &'static StatusEffect,
    living: &LivingEntity,
) -> Option<&'static dyn MobEffect> {
    if kind == &StatusEffect::HUNGER && living.entity.world.load().full_vanilla {
        return Some(&hunger::VanillaHunger);
    }
    get_mob_effect(kind)
}

#[must_use]
pub fn get_mob_effect(effect: &'static StatusEffect) -> Option<&'static dyn MobEffect> {
    if effect == &StatusEffect::REGENERATION {
        Some(&REGENERATION)
    } else if effect == &StatusEffect::POISON {
        Some(&POISON)
    } else if effect == &StatusEffect::WITHER {
        Some(&WITHER)
    } else if effect == &StatusEffect::HUNGER {
        Some(&HUNGER)
    } else if effect == &StatusEffect::SATURATION {
        Some(&SATURATION)
    } else if effect == &StatusEffect::INSTANT_HEALTH {
        Some(&HEAL)
    } else if effect == &StatusEffect::INSTANT_DAMAGE {
        Some(&HARM)
    } else if effect == &StatusEffect::RAID_OMEN {
        Some(&RAID_OMEN)
    } else if effect == &StatusEffect::INFESTED {
        Some(&INFESTED)
    } else if effect == &StatusEffect::OOZING {
        Some(&OOZING)
    } else if effect == &StatusEffect::WEAVING {
        Some(&WEAVING)
    } else if effect == &StatusEffect::WIND_CHARGED {
        Some(&WIND_CHARGED)
    } else {
        None
    }
}

impl NBTStorage for Effect {
    fn write_nbt(&self, nbt: &mut NbtCompound) {
        nbt.put("id", self.effect_type.minecraft_name);
        write_effect_details(self, nbt);
    }
}

// Java's nested hidden_effect inherits the id of the visible instance.
pub(super) fn write_effect_details(effect: &Effect, nbt: &mut NbtCompound) {
    if effect.amplifier > 0 {
        nbt.put_int("amplifier", i32::from(effect.amplifier));
    }
    nbt.put_int("duration", effect.duration);
    if effect.ambient {
        nbt.put_bool("ambient", true);
    }
    if !effect.show_particles {
        nbt.put_bool("show_particles", false);
    }
    nbt.put_bool("show_icon", effect.show_icon);
}

impl NBTStorageInit for Effect {
    fn create_from_nbt(nbt: &mut NbtCompound) -> Option<Self> {
        read_effect(nbt)
    }
}

pub(super) fn read_effect(nbt: &NbtCompound) -> Option<Effect> {
    let Some(id) = nbt.get_string("id") else {
        warn!("Unable to read effect. Effect id is not present");
        return None;
    };
    let Some(kind) = StatusEffect::from_minecraft_name(id) else {
        warn!("Unable to read effect. Unknown effect type: {id}");
        return None;
    };
    read_effect_details(kind, nbt)
}

pub(super) fn read_effect_details(
    effect_type: &'static StatusEffect,
    nbt: &NbtCompound,
) -> Option<Effect> {
    let amplifier = match nbt.get("amplifier") {
        Some(NbtTag::Byte(value)) => *value as u8,
        Some(NbtTag::Int(value)) => u8::try_from(*value).ok()?,
        None => 0,
        _ => return None,
    };
    let duration = nbt.get_int("duration").unwrap_or(0);
    if duration < -1 {
        return None;
    }
    let show_particles = nbt.get_bool("show_particles").unwrap_or(true);
    Some(Effect {
        effect_type,
        duration,
        amplifier,
        ambient: nbt.get_bool("ambient").unwrap_or(false),
        show_particles,
        show_icon: nbt.get_bool("show_icon").unwrap_or(show_particles),
        blend: false,
    })
}
