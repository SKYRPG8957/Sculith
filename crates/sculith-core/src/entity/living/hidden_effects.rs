use std::sync::{MutexGuard, PoisonError};

use rustc_hash::FxHashMap;
use sculith_data::{effect::StatusEffect, entity::EntityType, potion::Effect};
use sculith_nbt::compound::NbtCompound;

use super::LivingEntity;
use crate::entity::effect::{read_effect_details, write_effect_details};

#[cfg(test)]
mod tests;

/// Within a type, amplifiers strictly decrease and remaining durations strictly
/// increase. This bounds the chain at one instance per amplifier, even for NBT.
#[derive(Clone, Default)]
pub(super) struct HiddenEffects(Vec<Effect>);

const fn outlasts(duration: i32, other: i32) -> bool {
    other != -1 && (duration == -1 || duration > other)
}

impl LivingEntity {
    pub(super) fn stacks_potion_effect(&self, kind: &StatusEffect) -> bool {
        if self.entity.world.load().full_vanilla {
            return !kind.instantaneous;
        }
        self.entity.entity_type == &EntityType::PLAYER
            && matches!(
                kind.minecraft_name,
                "minecraft:speed"
                    | "minecraft:haste"
                    | "minecraft:jump_boost"
                    | "minecraft:resistance"
                    | "minecraft:strength"
                    | "minecraft:regeneration"
            )
    }

    // The active_effects lock always comes first, including snapshots and region ticks.
    pub(super) fn hidden(&self) -> Option<MutexGuard<'_, HiddenEffects>> {
        self.hidden_effects
            .get()
            .map(|hidden| hidden.lock().unwrap_or_else(PoisonError::into_inner))
    }

    fn queue_hidden(&self, effect: &Effect) {
        let mut hidden = self
            .hidden_effects
            .get_or_init(Default::default)
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if hidden.0.iter().any(|other| {
            other.effect_type == effect.effect_type
                && other.amplifier >= effect.amplifier
                && !outlasts(effect.duration, other.duration)
        }) {
            return;
        }
        hidden.0.retain(|other| {
            other.effect_type != effect.effect_type
                || other.amplifier > effect.amplifier
                || outlasts(other.duration, effect.duration)
        });
        let index = hidden
            .0
            .iter()
            .position(|other| {
                other.effect_type == effect.effect_type && other.amplifier < effect.amplifier
            })
            .unwrap_or(hidden.0.len());
        hidden.0.insert(index, effect.clone());
    }

    /// Only visible changes should apply modifiers or send effect packets.
    pub(super) fn merge_potion_effect(&self, current: &Effect, incoming: &Effect) -> bool {
        if current.duration == 0 {
            self.clear_hidden_effect(current.effect_type);
            return true;
        }
        if current.amplifier >= incoming.amplifier {
            if !outlasts(incoming.duration, current.duration) {
                return false;
            }
            if current.amplifier > incoming.amplifier {
                self.queue_hidden(incoming);
                return false;
            }
        }
        if outlasts(current.duration, incoming.duration) {
            self.queue_hidden(current);
        } else if let Some(mut hidden) = self.hidden() {
            // Extending a pulse can outlast one or more weaker layers.
            hidden.0.retain(|other| {
                other.effect_type != incoming.effect_type
                    || outlasts(other.duration, incoming.duration)
            });
        }
        true
    }

    pub(super) fn clear_hidden_effect(&self, kind: &StatusEffect) {
        if let Some(mut hidden) = self.hidden() {
            hidden.0.retain(|other| other.effect_type != kind);
        }
    }

    pub(super) fn restore_hidden_effects(&self, hidden: HiddenEffects) {
        if !hidden.0.is_empty() || self.hidden_effects.get().is_some() {
            *self
                .hidden_effects
                .get_or_init(Default::default)
                .lock()
                .unwrap_or_else(PoisonError::into_inner) = hidden;
        }
    }
}

impl HiddenEffects {
    pub(super) fn needs_promotion(
        &self,
        effects: &FxHashMap<&'static StatusEffect, Effect>,
    ) -> bool {
        self.0.iter().any(|hidden| {
            effects
                .get(hidden.effect_type)
                .is_some_and(|current| matches!(current.duration, 0 | 1))
        })
    }

    pub(super) fn tick(&mut self) {
        for hidden in &mut self.0 {
            if hidden.duration > 0 {
                hidden.duration -= 1;
            }
        }
    }

    pub(super) fn promote(
        &mut self,
        effects: &mut FxHashMap<&'static StatusEffect, Effect>,
        updates: &mut Vec<Effect>,
    ) {
        self.0.retain(|hidden| {
            let Some(current) = effects.get_mut(hidden.effect_type) else {
                return false;
            };
            if hidden.duration == 0 {
                return false;
            }
            if current.duration != 0 {
                return true;
            }
            current.clone_from(hidden);
            updates.push(hidden.clone());
            false
        });
    }

    pub(super) fn write(&self, kind: &StatusEffect, root: &mut NbtCompound) {
        let mut child = None;
        for effect in self
            .0
            .iter()
            .rev()
            .filter(|entry| entry.effect_type == kind)
        {
            let mut details = NbtCompound::new();
            write_effect_details(effect, &mut details);
            if let Some(next) = child {
                details.put_compound("hidden_effect", next);
            }
            child = Some(details);
        }
        if let Some(details) = child {
            root.put_compound("hidden_effect", details);
        }
    }

    pub(super) fn read(&mut self, visible: &Effect, root: &NbtCompound) {
        let kind = visible.effect_type;
        self.0.retain(|other| other.effect_type != kind);
        if visible.duration <= 0 {
            return;
        }
        let mut parent = root;
        let mut amplifier = visible.amplifier;
        let mut duration = visible.duration;
        while let Some(child) = parent.get_compound("hidden_effect") {
            let Some(effect) = read_effect_details(kind, child) else {
                break;
            };
            let wrong_id =
                child.get("id").is_some() && child.get_string("id") != Some(kind.minecraft_name);
            if wrong_id || effect.amplifier >= amplifier || !outlasts(effect.duration, duration) {
                break;
            }
            amplifier = effect.amplifier;
            duration = effect.duration;
            self.0.push(effect);
            parent = child;
        }
    }
}
