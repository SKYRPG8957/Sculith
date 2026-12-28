//! Persist the resolved effects, including the pack's chosen durations. The
//! per-target cooldown map holds runtime actor IDs and cannot cross a reload.

use super::{AreaEffectCloudEntity, EffectEntry, Item, ItemStack, NbtCompound, StatusEffect};
use crate::entity::NBTStorage;
use sculith_data::{data_component_impl::PotionContentsImpl, potion::Effect};
use sculith_nbt::tag::NbtTag;
use std::sync::{Mutex, MutexGuard, PoisonError};

const MAX_EFFECTS: usize = 128;
// Match the longest finite /effect duration (one million seconds).
const MAX_TICKS: i32 = 20_000_000;

fn field<T>(value: &Mutex<T>) -> MutexGuard<'_, T> {
    value.lock().unwrap_or_else(PoisonError::into_inner)
}

fn effect_tag(entry: EffectEntry) -> NbtTag {
    let (effect_type, duration, amplifier, ambient, show_particles, show_icon) = entry;
    let effect = Effect {
        effect_type,
        duration,
        amplifier,
        ambient,
        show_particles,
        show_icon,
        blend: false,
    };
    let mut data = NbtCompound::new();
    effect.write_nbt(&mut data);
    NbtTag::Compound(data)
}

fn read_effect(tag: &NbtTag) -> Option<EffectEntry> {
    let data = tag.extract_compound()?;
    let id = data.get_string("id").filter(|id| id.len() <= 128)?;
    Some((
        StatusEffect::from_minecraft_name(id)?,
        data.get_int("duration").unwrap_or(0).clamp(-1, MAX_TICKS),
        u8::try_from(data.get_int("amplifier").unwrap_or(0)).ok()?,
        data.get_bool("ambient").unwrap_or(false),
        data.get_bool("show_particles").unwrap_or(true),
        data.get_bool("show_icon").unwrap_or(true),
    ))
}

impl AreaEffectCloudEntity {
    pub(super) fn save_cloud(&self, nbt: &mut NbtCompound) {
        nbt.put_float("potion_duration_scale", self.potion_duration_scale());
        self.owner.write_nbt(nbt, "Owner");
        for (key, value) in [
            ("Age", &self.age),
            ("Duration", &self.duration),
            ("WaitTime", &self.wait_time),
            ("ReapplicationDelay", &self.reapplication_delay),
            ("DurationOnUse", &self.duration_on_use),
        ] {
            nbt.put_int(key, *field(value));
        }
        for (key, value) in [
            ("Radius", &self.radius),
            ("RadiusPerTick", &self.radius_on_tick),
            ("RadiusOnUse", &self.radius_on_use),
        ] {
            nbt.put_float(key, *field(value));
        }

        let effects = field(&self.effects)
            .iter()
            .take(MAX_EFFECTS)
            .copied()
            .map(effect_tag)
            .collect();
        let mut contents = NbtCompound::new();
        contents.put("custom_effects", NbtTag::List(effects));
        // Even a zero-count marker selects breath collection or potion potency.
        let stack = field(&self.item_stack);
        contents.put("sculith:source", stack.item.registry_key);
        contents.put_int("sculith:count", i32::from(stack.item_count));
        if let Some(color) = stack
            .get_data_component::<PotionContentsImpl>()
            .and_then(|potion| potion.custom_color)
        {
            contents.put_int("custom_color", color);
        }
        nbt.put_compound("potion_contents", contents);
    }

    pub(super) fn restore_cloud(&self, nbt: &NbtCompound) {
        self.owner.read_nbt(nbt, "Owner");
        if let Some(duration) = nbt.get_int("Duration") {
            // Only the explicit infinite duration may bypass the finite bounds.
            *field(&self.duration) = if duration == -1 {
                -1
            } else {
                duration.clamp(0, MAX_TICKS)
            };
        }
        for (key, value, min) in [
            ("Age", &self.age, 0),
            ("WaitTime", &self.wait_time, 0),
            ("ReapplicationDelay", &self.reapplication_delay, 0),
            ("DurationOnUse", &self.duration_on_use, -MAX_TICKS),
        ] {
            if let Some(saved) = nbt.get_int(key) {
                *field(value) = saved.clamp(min, MAX_TICKS);
            }
        }
        for (key, value, min) in [
            ("Radius", &self.radius, 0.0),
            ("RadiusPerTick", &self.radius_on_tick, -Self::MAX_RADIUS),
            ("RadiusOnUse", &self.radius_on_use, -Self::MAX_RADIUS),
        ] {
            if let Some(saved) = nbt.get_float(key).filter(|v| v.is_finite()) {
                *field(value) = saved.clamp(min, Self::MAX_RADIUS);
            }
        }

        let Some(contents) = nbt.get_compound("potion_contents") else {
            return;
        };
        if let Some(effects) = contents.get_list("custom_effects") {
            *field(&self.effects) = effects
                .iter()
                .take(MAX_EFFECTS)
                .filter_map(read_effect)
                .collect();
        }
        let item = match contents.get_string("sculith:source") {
            Some("dragon_breath") => &Item::DRAGON_BREATH,
            Some("lingering_potion") => &Item::LINGERING_POTION,
            Some("glass_bottle") => &Item::GLASS_BOTTLE,
            _ => return,
        };
        let count = contents.get_int("sculith:count").unwrap_or(0).clamp(0, 99);
        let mut stack = ItemStack::new(count as u8, item);
        if let Some(scale) = nbt
            .get_float("potion_duration_scale")
            .filter(|scale| scale.is_finite() && *scale >= 0.0)
        {
            stack.set_data_component(sculith_data::data_component_impl::PotionDurationScaleImpl {
                scale,
            });
        }
        if let Some(color) = contents.get_int("custom_color") {
            stack.set_data_component(PotionContentsImpl {
                potion_id: None,
                custom_color: Some(color),
                custom_effects: Vec::new(),
                custom_name: None,
            });
        }
        *field(&self.item_stack) = stack;
    }
}

#[cfg(test)]
mod tests {
    use super::{
        AreaEffectCloudEntity, Item, ItemStack, MAX_EFFECTS, MAX_TICKS, NbtCompound, NbtTag,
        PotionContentsImpl, StatusEffect, effect_tag, field,
    };
    use crate::entity::{Entity, ai::test_support::world};
    use sculith_data::entity::EntityType;
    use sculith_util::math::vector3::Vector3;

    #[tokio::test]
    async fn lingering_cloud_keeps_resolved_effects_and_bounds_partial_updates()
    -> Result<(), Box<dyn std::error::Error>> {
        let folder = tempfile::tempdir()?;
        let world = world(&folder);
        let pos = Vector3::default();
        let cloud_entity = || Entity::new(world.clone(), pos, &EntityType::AREA_EFFECT_CLOUD);
        let mut stack = ItemStack::new(0, &Item::LINGERING_POTION);
        stack.set_data_component(sculith_data::data_component_impl::PotionDurationScaleImpl {
            scale: 0.75,
        });
        stack.set_data_component(PotionContentsImpl {
            potion_id: None,
            custom_color: Some(0x123456),
            custom_effects: Vec::new(),
            custom_name: None,
        });
        let effect = (&StatusEffect::POISON, 450, 1, true, false, true);
        let cloud = AreaEffectCloudEntity::create(
            cloud_entity(),
            stack,
            vec![effect],
            300,
            2.5,
            10,
            5,
            -0.5,
            -100,
        );
        let mut record = NbtCompound::new();
        cloud.write_custom_nbt(&mut record);
        assert_eq!(record.get_float("potion_duration_scale"), Some(0.75));
        let loaded = AreaEffectCloudEntity::new(cloud_entity());
        loaded.read_custom_nbt(&record);
        let mut actual = NbtCompound::new();
        loaded.write_custom_nbt(&mut actual);
        assert_eq!(record, actual);

        let mut data = NbtCompound::new();
        data.put(
            "custom_effects",
            NbtTag::List(vec![effect_tag(effect); MAX_EFFECTS + 1]),
        );
        let mut patch = NbtCompound::new();
        patch.put_compound("potion_contents", data);
        patch.put_int("Age", i32::MAX);
        patch.put_float("Radius", f32::NAN);
        loaded.read_custom_nbt(&patch);
        let saved = loaded
            .cast_any()
            .downcast_ref::<AreaEffectCloudEntity>()
            .ok_or("cloud")?;
        assert_eq!(*field(&saved.age), MAX_TICKS);
        assert_eq!(*field(&saved.radius), 2.5);
        assert_eq!(*field(&saved.duration), 300);
        assert_eq!(field(&saved.effects).len(), MAX_EFFECTS);
        for (input, expected) in [(-1, -1), (i32::MIN, 0), (i32::MAX, MAX_TICKS)] {
            let mut patch = NbtCompound::new();
            patch.put_int("Duration", input);
            loaded.read_custom_nbt(&patch);
            assert_eq!(*field(&saved.duration), expected);
        }
        world.level.shutdown().await;
        Ok(())
    }
}
