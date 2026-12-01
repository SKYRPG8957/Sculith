use crate::entity::living::{EffectSource, LivingEntity};
use pumpkin_data::{
    data_component_impl::PotionContentsImpl, effect::StatusEffect, item_stack::ItemStack,
    potion::Potion,
};

/// Utilities for reading potion contents from an `ItemStack` and applying effects.
pub struct PotionContents;

/// Source context for applying potion effects (affects scaling rules).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum PotionApplicationSource {
    /// Normal application (drinking / splash)
    Normal,
    /// `AreaEffectCloud` application (shorter durations and weaker instant potency)
    AreaEffectCloud,
    Arrow,
}

impl PotionApplicationSource {
    const fn instant_scale(self, scale: f32) -> Option<f32> {
        match self {
            Self::AreaEffectCloud => Some(scale * 0.5),
            Self::Arrow => None,
            Self::Normal => Some(scale),
        }
    }

    const fn duration_scale(self, scale: f32) -> f32 {
        match self {
            Self::AreaEffectCloud => scale * 0.25,
            Self::Arrow | Self::Normal => scale,
        }
    }
}

impl PotionContents {
    /// Read effects from an `ItemStack`'s `PotionContents` data component.
    #[must_use]
    pub fn read_potion_effects(
        stack: &ItemStack,
    ) -> Vec<(&'static StatusEffect, i32, u8, bool, bool, bool)> {
        let Some(contents) = stack.get_data_component::<PotionContentsImpl>() else {
            return Vec::new();
        };

        let mut effects = Vec::new();
        if let Some(potion) = contents
            .potion_id
            .and_then(|id| u8::try_from(id).ok())
            .and_then(Potion::from_id)
        {
            // Bedrock keeps the longer durations for these built-in variants.
            // The shared rule applies regardless of the edition using the item.
            let duration = match potion.name {
                "long_poison" | "long_regeneration" => Some(2400),
                "strong_poison" => Some(450),
                _ => None,
            };
            effects.extend(potion.effects.iter().map(|effect| {
                (
                    effect.effect_type,
                    duration.unwrap_or(effect.duration),
                    effect.amplifier,
                    effect.ambient,
                    effect.show_particles,
                    effect.show_icon,
                )
            }));
        }

        for custom in &contents.custom_effects {
            if let Some(effect_type) = StatusEffect::from_minecraft_name(&custom.effect_id) {
                effects.push((
                    effect_type,
                    custom.duration,
                    custom.amplifier as u8,
                    custom.ambient,
                    custom.show_particles,
                    custom.show_icon,
                ));
            }
        }
        effects
    }

    /// Apply instant or duration effects to a target living entity.
    pub fn apply_effects_to(
        target: &LivingEntity,
        effects: Vec<(&'static StatusEffect, i32, u8, bool, bool, bool)>,
        scale: f32,
        source: PotionApplicationSource,
        effect_source: Option<EffectSource<'_>>,
    ) {
        for (effect_type, duration, amplifier, ambient, show_particles, show_icon) in effects {
            // Like vanilla, instant effects are applied once and never added to the active
            // effects, where they would linger.
            if !target.apply_instant_effect(
                effect_type,
                amplifier,
                source.instant_scale(scale).map(f64::from),
                effect_source,
            ) {
                // Duration scaling
                let duration_scale = source.duration_scale(scale);

                let dur = if duration == -1 {
                    -1
                } else {
                    ((duration as f32) * duration_scale).max(1.0) as i32
                };
                let eff = pumpkin_data::potion::Effect {
                    effect_type,
                    duration: dur,
                    amplifier,
                    ambient,
                    show_particles,
                    show_icon,
                    blend: false,
                };
                target.add_effect(eff);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        Potion, PotionApplicationSource, PotionContents, PotionContentsImpl, StatusEffect,
    };
    use pumpkin_data::data_component_impl::PotionDurationScaleImpl;
    use pumpkin_data::item::Item;
    use pumpkin_data::item_stack::ItemStack;

    #[test]
    fn shared_potion_variants_follow_bedrock_durations() {
        use pumpkin_data::data_component_impl::StatusEffectInstance;

        for (potion, effect, duration, amplifier) in [
            (&Potion::LONG_POISON, &StatusEffect::POISON, 2400, 0),
            (
                &Potion::LONG_REGENERATION,
                &StatusEffect::REGENERATION,
                2400,
                0,
            ),
            (&Potion::STRONG_POISON, &StatusEffect::POISON, 450, 1),
            (&Potion::SWIFTNESS, &StatusEffect::SPEED, 3600, 0),
        ] {
            let mut stack = ItemStack::new(1, &Item::POTION);
            stack.set_data_component(PotionContentsImpl {
                potion_id: Some(i32::from(potion.id)),
                custom_color: None,
                custom_effects: vec![StatusEffectInstance {
                    effect_id: StatusEffect::POISON.minecraft_name.into(),
                    duration: 31,
                    amplifier: 2,
                    ambient: true,
                    show_particles: false,
                    show_icon: false,
                }],
                custom_name: None,
            });
            let effects = PotionContents::read_potion_effects(&stack);
            assert_eq!(
                effects,
                [
                    (effect, duration, amplifier, false, true, true),
                    (&StatusEffect::POISON, 31, 2, true, false, false),
                ],
                "{}",
                potion.name
            );
        }
    }

    #[test]
    fn tipped_arrow_scale_shortens_duration_without_reducing_instant_potency() {
        let tipped_arrow = ItemStack::new(1, &Item::TIPPED_ARROW);
        let scale = tipped_arrow
            .get_data_component::<PotionDurationScaleImpl>()
            .expect("tipped arrows should define a potion duration scale")
            .scale;

        assert_eq!(PotionApplicationSource::Arrow.duration_scale(scale), 0.125);
        assert_eq!(
            (160.0 * PotionApplicationSource::Arrow.duration_scale(scale)) as i32,
            20
        );
        assert_eq!(PotionApplicationSource::Arrow.instant_scale(scale), None);
    }
}
