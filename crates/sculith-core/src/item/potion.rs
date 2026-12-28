use crate::entity::living::{EffectSource, LivingEntity};
use sculith_data::{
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
    /// 기본 물병 색상 (RGB)
    pub const WATER_COLOR: i32 = 0x385dc6;

    /// 물약 커스텀 색상 또는 효과 가중 평균 색상(RGB)을 계산한다.
    #[must_use]
    pub fn blend_color(
        stack: &ItemStack,
        effects: &[(&'static StatusEffect, i32, u8, bool, bool, bool)],
    ) -> i32 {
        if let Some(color) = stack
            .get_data_component::<PotionContentsImpl>()
            .and_then(|contents| contents.custom_color)
        {
            return color & 0x00ff_ffff;
        }
        if effects.is_empty() {
            return Self::WATER_COLOR;
        }
        let (mut r, mut g, mut b, mut total) = (0i64, 0i64, 0i64, 0i64);
        for (effect, _, amplifier, _, _, _) in effects {
            let weight = i64::from(*amplifier) + 1;
            r += weight * i64::from((effect.color >> 16) & 0xFF);
            g += weight * i64::from((effect.color >> 8) & 0xFF);
            b += weight * i64::from(effect.color & 0xFF);
            total += weight;
        }
        if total == 0 {
            Self::WATER_COLOR
        } else {
            (((r / total) as i32) << 16) | (((g / total) as i32) << 8) | ((b / total) as i32)
        }
    }

    /// RGB 색상을 Bedrock 패킷용 불투명 ARGB 정수로 변환한다.
    #[must_use]
    pub const fn to_bedrock_argb(rgb: i32) -> i32 {
        (rgb & 0x00ff_ffff) | -0x0100_0000
    }

    /// 물약 스택에서 Bedrock 투척/잔류/화살용 보조 변형 ID를 반환한다.
    #[must_use]
    pub fn bedrock_potion_aux(stack: &ItemStack) -> Option<i16> {
        let contents = stack.get_data_component::<PotionContentsImpl>()?;
        let aux = sculith_data::item_stack::bedrock::potion_aux_for_contents(
            sculith_data::item::BedrockItem::POTION.id,
            contents,
        )?;
        i16::try_from(aux).ok()
    }

    /// Read effects using the base engine's Bedrock durations.
    #[must_use]
    pub fn read_potion_effects(
        stack: &ItemStack,
    ) -> Vec<(&'static StatusEffect, i32, u8, bool, bool, bool)> {
        Self::effects_for_pack(stack, false)
    }

    #[must_use]
    pub(crate) fn effects_for_pack(
        stack: &ItemStack,
        full_vanilla: bool,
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
            // Resolve the world rule before splash, cloud or tipped-arrow scaling.
            let duration = match (full_vanilla, potion.name) {
                (false, "long_poison" | "long_regeneration") => Some(2400),
                (false, "strong_poison") => Some(450),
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
        let factor = source.duration_scale(scale);
        Self::apply_scaled(
            target,
            effects.into_iter(),
            source.instant_scale(scale).map(f64::from),
            |duration| Some(((duration as f32) * factor).max(1.0) as i32),
            effect_source,
        );
    }

    pub(crate) fn apply_cloud_to(
        target: &LivingEntity,
        effects: &[(&'static StatusEffect, i32, u8, bool, bool, bool)],
        duration_scale: f32,
        source: EffectSource<'_>,
    ) {
        Self::apply_scaled(
            target,
            effects.iter().copied(),
            Some(0.5),
            |duration| Some(((duration as f32) * duration_scale).max(1.0) as i32),
            Some(source),
        );
    }

    pub(crate) fn apply_splash_to(
        target: &LivingEntity,
        effects: &[(&'static StatusEffect, i32, u8, bool, bool, bool)],
        potency: f64,
        duration_scale: f32,
        source: EffectSource<'_>,
    ) {
        Self::apply_scaled(
            target,
            effects.iter().copied(),
            Some(potency),
            |duration| {
                let scaled = potency * f64::from(duration) * f64::from(duration_scale);
                let ticks = (scaled + 0.5) as i32;
                (ticks > 20).then_some(ticks)
            },
            Some(source),
        );
    }

    fn apply_scaled(
        target: &LivingEntity,
        effects: impl Iterator<Item = (&'static StatusEffect, i32, u8, bool, bool, bool)>,
        instant_scale: Option<f64>,
        scale_duration: impl Fn(i32) -> Option<i32>,
        source: Option<EffectSource<'_>>,
    ) {
        for (effect_type, duration, amplifier, ambient, show_particles, show_icon) in effects {
            // Instant effects use potency, never the item's duration multiplier.
            if target.apply_instant_effect(effect_type, amplifier, instant_scale, source) {
                continue;
            }
            let duration = if duration == -1 {
                -1
            } else if let Some(ticks) = scale_duration(duration) {
                ticks
            } else {
                continue;
            };
            target.add_potion_effect(sculith_data::potion::Effect {
                effect_type,
                duration,
                amplifier,
                ambient,
                show_particles,
                show_icon,
                blend: false,
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        Potion, PotionApplicationSource, PotionContents, PotionContentsImpl, StatusEffect,
    };
    use sculith_data::data_component_impl::PotionDurationScaleImpl;
    use sculith_data::item::Item;
    use sculith_data::item_stack::ItemStack;

    #[test]
    fn pack_durations_only_override_builtin_potion_effects() {
        use sculith_data::data_component_impl::StatusEffectInstance;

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
            let registered = PotionContents::effects_for_pack(&stack, true);
            let ticks = match potion.name {
                "long_poison" | "long_regeneration" => 1800,
                "strong_poison" => 432,
                _ => duration,
            };
            assert_eq!(registered[0], (effect, ticks, amplifier, false, true, true));
            assert_eq!(registered[1], effects[1]);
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

    #[test]
    fn bedrock_potion_aux_color_and_shorthand_snbt() {
        let tag = sculith_nbt::tag::NbtTag::String("minecraft:wind_charged".into());
        let shorthand = PotionContentsImpl::read_data(&tag);
        assert_eq!(
            shorthand.as_ref().and_then(|c| c.potion_id),
            Some(i32::from(Potion::WIND_CHARGED.id))
        );

        let mut stack = ItemStack::new(1, &Item::SPLASH_POTION);
        if let Some(contents) = shorthand {
            stack.set_data_component(contents);
        }
        assert_eq!(PotionContents::bedrock_potion_aux(&stack), Some(43));

        let effects = PotionContents::read_potion_effects(&stack);
        let rgb = PotionContents::blend_color(&stack, &effects);
        assert_eq!(rgb, StatusEffect::WIND_CHARGED.color & 0x00ff_ffff);
        assert_eq!(PotionContents::to_bedrock_argb(0x0012_3456), -0x00ed_cbaa);

        let water = ItemStack::new(1, &Item::SPLASH_POTION);
        assert_eq!(
            PotionContents::blend_color(&water, &[]),
            PotionContents::WATER_COLOR
        );
    }
}
