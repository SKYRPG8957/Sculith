use super::{Choice, add, compatible, roll_from};
use crate::{
    Enchantment,
    enchantment_provider::{EnchantmentProvider, EnchantmentProviderKind},
    item::Item,
    item_stack::ItemStack,
};
use sculith_util::random::{RandomImpl, legacy_rand::LegacyRand};

fn cost_with_difficulty(
    rng: &mut impl RandomImpl,
    minimum: i32,
    span: i32,
    multiplier: f32,
) -> i32 {
    // Java samples both endpoints, after scaling the span by local difficulty.
    let span = (span as f32 * multiplier.clamp(0.0, 1.0)) as i32;
    if span <= 0 {
        return minimum;
    }
    minimum.saturating_add(rng.next_bounded_i32(span.saturating_add(1)))
}

fn by_cost(
    stack: &ItemStack,
    rng: &mut impl RandomImpl,
    enchantments: &[&'static Enchantment],
    cost: i32,
) -> Vec<Choice> {
    if cost <= 0 || enchantments.is_empty() {
        return Vec::new();
    }
    roll_from(stack, rng, cost, || {
        compatible(stack, enchantments.to_vec())
    })
}

impl EnchantmentProvider {
    fn roll_for_stack(
        &self,
        stack: &ItemStack,
        special_multiplier: f32,
        rng: &mut impl RandomImpl,
    ) -> Vec<Choice> {
        match self.kind {
            EnchantmentProviderKind::Single { enchantment, level } => vec![(enchantment, level)],
            EnchantmentProviderKind::ByCostWithDifficulty {
                enchantments,
                min_cost,
                max_cost_span,
            } => {
                let cost = cost_with_difficulty(rng, min_cost, max_cost_span, special_multiplier);
                by_cost(stack, rng, enchantments, cost)
            }
            EnchantmentProviderKind::ByCost { enchantments, cost } => {
                by_cost(stack, rng, enchantments, cost)
            }
        }
    }

    /// Evaluate this provider for an unmodified item.
    #[must_use]
    pub fn select_enchantments(&self, item: &'static Item, special_multiplier: f32) -> Vec<Choice> {
        self.roll_for_stack(
            &ItemStack::new(1, item),
            special_multiplier,
            &mut LegacyRand::from_seed(rand::random()),
        )
    }

    /// Retain the stack's components when selecting and applying enchantments.
    pub fn apply_to_stack(&self, stack: &mut ItemStack, special_multiplier: f32) {
        let mut rng = LegacyRand::from_seed(rand::random());
        for selection in self.roll_for_stack(stack, special_multiplier, &mut rng) {
            add(stack, selection);
        }
    }

    /// Select from a caller-supplied pool using the table's level and weight rules.
    #[must_use]
    pub fn select_by_cost(
        item: &'static Item,
        possible_enchantments: &[&'static Enchantment],
        initial_cost: i32,
    ) -> Vec<Choice> {
        by_cost(
            &ItemStack::new(1, item),
            &mut LegacyRand::from_seed(rand::random()),
            possible_enchantments,
            initial_cost,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spawn_cost_samples_the_inclusive_scaled_range() {
        let mut rng = LegacyRand::from_seed(1);
        for (multiplier, maximum) in [(0.0, 5), (0.5, 13), (1.0, 22)] {
            let costs: std::collections::BTreeSet<_> = (0..512)
                .map(|_| cost_with_difficulty(&mut rng, 5, 17, multiplier))
                .collect();
            assert_eq!(costs, (5..=maximum).collect());
        }
    }

    #[test]
    fn skeleton_bows_use_the_level_roll_and_can_stop_after_one_enchantment() {
        let provider = &EnchantmentProvider::MOB_SPAWN_EQUIPMENT;
        let bow = ItemStack::new(1, &Item::BOW);
        let mut rng = LegacyRand::from_seed(94);
        let mut single = false;
        let mut multiple = false;
        for _ in 0..256 {
            let low = provider.roll_for_stack(&bow, 0.0, &mut rng);
            // A bow at cost five never reaches Punch, Flame or Infinity.
            assert!(!low.is_empty());
            assert!(low.iter().all(|&(enchantment, level)| level == 1
                && (enchantment == &Enchantment::POWER
                    || enchantment == &Enchantment::UNBREAKING)));
            let high = provider.roll_for_stack(&bow, 1.0, &mut rng);
            single |= high.len() == 1;
            multiple |= high.len() > 1;
            for (pos, (entry, _)) in high.iter().enumerate() {
                assert!(
                    high[..pos]
                        .iter()
                        .all(|(previous, _)| previous.are_compatible(entry))
                );
            }
        }
        assert!(single && multiple);
    }

    #[test]
    fn a_low_cost_bow_does_not_get_flame_as_a_fallback() {
        let roll = EnchantmentProvider::select_by_cost(&Item::BOW, &[&Enchantment::FLAME], 5);
        assert!(roll.is_empty());
        let roll = EnchantmentProvider::select_by_cost(
            &Item::BOW,
            &[&Enchantment::FLAME, &Enchantment::POWER],
            5,
        );
        assert_eq!(roll.len(), 1);
        assert_eq!((roll[0].0.registry_key, roll[0].1), ("power", 1));
    }

    #[test]
    fn fixed_providers_and_existing_exclusions_survive_selection() {
        let mut bow = ItemStack::new(1, &Item::BOW);
        bow.enchant(&Enchantment::MENDING, 1);
        let mut rng = LegacyRand::from_seed(2);
        assert!(by_cost(&bow, &mut rng, &[&Enchantment::INFINITY], 24).is_empty());
        assert!(by_cost(&bow, &mut rng, &[&Enchantment::POWER], 0).is_empty());
        let sword = ItemStack::new(1, &Item::DIAMOND_SWORD);
        let fixed = EnchantmentProvider::ENDERMAN_LOOT_DROP.roll_for_stack(&sword, 0.0, &mut rng);
        assert_eq!(fixed.len(), 1);
        assert_eq!((fixed[0].0.registry_key, fixed[0].1), ("silk_touch", 1));
    }
}
