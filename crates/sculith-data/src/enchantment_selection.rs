//! The enchanting table, loot and generated providers share one level roll.
//! Only a table removes one of the results from a book with multiple enchantments.

#[cfg(feature = "enchantment_provider")]
mod provider;

use crate::{
    Enchantment,
    data_component_impl::{EnchantableImpl, EnchantmentsImpl, StoredEnchantmentsImpl},
    item::Item,
    item_stack::ItemStack,
    tag::Taggable,
};
use sculith_util::{loot_table::LootEnchantOptions, random::RandomImpl};

pub type Choice = (&'static Enchantment, i32);

#[must_use]
pub fn candidates(stack: &ItemStack, options: &LootEnchantOptions) -> Vec<&'static Enchantment> {
    // Preserve registry/tag order for the table's RNG, including datapack
    // lists whose order differs from the enchantment registry.
    let values = match options {
        LootEnchantOptions::All => Enchantment::all().copied().collect(),
        LootEnchantOptions::Tag(name) => Enchantment::get_tag_values(name)
            .unwrap_or_default()
            .iter()
            .filter_map(|name| Enchantment::from_name(name))
            .collect(),
        LootEnchantOptions::Names(names) => {
            let mut explicit = Vec::new();
            for option in names.iter() {
                if let Some(enchantment) = Enchantment::from_name(option)
                    && !explicit.contains(&enchantment)
                {
                    explicit.push(enchantment);
                }
            }
            explicit
        }
    };
    compatible(stack, values)
}

fn compatible(
    stack: &ItemStack,
    mut values: Vec<&'static Enchantment>,
) -> Vec<&'static Enchantment> {
    // Earlier entry, pool or table modifiers may already have enchanted
    // this stack. An upgrade is legal, but a conflicting enchantment isn't.
    let existing = if stack.item == &Item::ENCHANTED_BOOK {
        stack
            .get_data_component::<StoredEnchantmentsImpl>()
            .map(|data| &data.enchantment)
    } else {
        stack
            .get_data_component::<EnchantmentsImpl>()
            .map(|data| &data.enchantment)
    };
    if let Some(existing) = existing
        && !existing.is_empty()
    {
        values.retain(|candidate| {
            existing
                .iter()
                .all(|(other, _)| candidate == other || candidate.are_compatible(other))
        });
    }
    values
}

pub fn add(stack: &mut ItemStack, (enchantment, level): Choice) {
    if stack.item == &Item::BOOK {
        stack.item = &Item::ENCHANTED_BOOK;
    }
    if stack.item != &Item::ENCHANTED_BOOK {
        stack.enchant(enchantment, level);
        return;
    }
    let Some(stored) = stack.get_data_component_mut::<StoredEnchantmentsImpl>() else {
        stack.set_data_component(StoredEnchantmentsImpl {
            enchantment: vec![(enchantment, level)].into(),
        });
        return;
    };
    let entries = stored.enchantment.to_mut();
    if let Some((_, previous)) = entries.iter_mut().find(|(value, _)| *value == enchantment) {
        *previous = (*previous).max(level);
    } else {
        entries.push((enchantment, level));
    }
}

fn weighted(choices: &[Choice], rng: &mut impl RandomImpl) -> Option<Choice> {
    let total: i32 = choices
        .iter()
        .map(|(enchantment, _)| enchantment.weight)
        .sum();
    if total <= 0 {
        return None;
    }
    let mut roll = rng.next_bounded_i32(total);
    choices.iter().copied().find(|(enchantment, _)| {
        roll -= enchantment.weight;
        roll < 0
    })
}

pub fn roll(
    item: &ItemStack,
    rng: &mut impl RandomImpl,
    options: &LootEnchantOptions,
    levels: i32,
) -> Vec<Choice> {
    roll_from(item, rng, levels, || candidates(item, options))
}

fn roll_from(
    item: &ItemStack,
    rng: &mut impl RandomImpl,
    levels: i32,
    pool: impl FnOnce() -> Vec<&'static Enchantment>,
) -> Vec<Choice> {
    let Some(enchantable) = item.get_data_component::<EnchantableImpl>() else {
        return Vec::new();
    };
    let bound = enchantable.value.max(0) / 4 + 1;
    let level =
        levels.saturating_add(1 + rng.next_bounded_i32(bound) + rng.next_bounded_i32(bound)) as f32;
    let bonus = (rng.next_f32() + rng.next_f32() - 1.0) * 0.15;
    let mut power = ((level + level * bonus).round() as i32).max(1);
    let mut choices: Vec<_> = pool()
        .into_iter()
        .filter(|enchantment| item.item == &Item::BOOK || enchantment.is_primary_item(item.item))
        .filter_map(|enchantment| {
            (1..=enchantment.max_level)
                .rev()
                .find(|&rank| {
                    (enchantment.min_cost.calculate(rank)..=enchantment.max_cost.calculate(rank))
                        .contains(&power)
                })
                .map(|rank| (enchantment, rank))
        })
        .collect();
    let Some(mut selected) = weighted(&choices, rng) else {
        return Vec::new();
    };
    let mut result = vec![selected];
    // Vanilla checks the first extra roll at full power. Later rolls
    // halve the chance, not the levels of the remaining candidates.
    while rng.next_bounded_i32(50) <= power {
        choices.retain(|(candidate, _)| candidate.are_compatible(selected.0));
        let Some(extra) = weighted(&choices, rng) else {
            break;
        };
        selected = extra;
        result.push(extra);
        power /= 2;
    }

    result
}
