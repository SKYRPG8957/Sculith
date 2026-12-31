use super::{Item, RandomImpl, Stack};
use sculith_data::data_component_impl::{
    EnchantmentsImpl, MAX_ENCHANTMENT_LEVEL, StoredEnchantmentsImpl,
};
use sculith_inventory::enchanting::selection::{Choice, add, candidates, roll};
use sculith_util::loot_table::LootEnchantOptions;

// Unlike an enchanting roll, a table may explicitly combine normally
// exclusive enchantments, replace a lower level, or remove a level with zero.
pub(super) fn set(stack: &mut Stack, values: impl Iterator<Item = Choice>, additive: bool) {
    stack.edit(|item| {
        let mut values = values.peekable();
        if values.peek().is_none() {
            return;
        }
        if item.item == &Item::BOOK {
            item.item = &Item::ENCHANTED_BOOK;
        }
        let book = item.item == &Item::ENCHANTED_BOOK;
        let mut enchantment = if book {
            item.get_data_component::<StoredEnchantmentsImpl>()
                .map(|data| data.enchantment.clone())
        } else {
            item.get_data_component::<EnchantmentsImpl>()
                .map(|data| data.enchantment.clone())
        }
        .unwrap_or_default();
        let entries = enchantment.to_mut();
        for (key, amount) in values {
            let index = entries.iter().position(|(other, _)| *other == key);
            let previous = index.map_or(0, |i| entries[i].1);
            let level = if additive {
                previous.saturating_add(amount)
            } else {
                amount
            };
            let level = level.clamp(0, MAX_ENCHANTMENT_LEVEL);
            match (index, level) {
                (Some(i), 0) => {
                    entries.remove(i);
                }
                (Some(i), _) => entries[i].1 = level,
                (None, 0) => (),
                (None, _) => entries.push((key, level)),
            }
        }
        if book {
            item.set_data_component(StoredEnchantmentsImpl { enchantment });
        } else {
            item.set_data_component(EnchantmentsImpl { enchantment });
        }
    });
}

pub(super) fn randomly(
    stack: &mut Stack,
    rng: &mut impl RandomImpl,
    options: &LootEnchantOptions,
    only_compatible: bool,
) {
    stack.edit(|item| {
        let mut choices = candidates(item, options);
        if only_compatible && item.item != &Item::BOOK && item.item != &Item::ENCHANTED_BOOK {
            choices.retain(|candidate| candidate.can_enchant(item.item));
        }
        if choices.is_empty() {
            return;
        }
        let enchantment = choices[rng.next_bounded_i32(choices.len() as i32) as usize];
        let level = if enchantment.max_level > 1 {
            1 + rng.next_bounded_i32(enchantment.max_level)
        } else {
            1
        };
        add(item, (enchantment, level));
    });
}

pub(super) fn with_levels(
    stack: &mut Stack,
    rng: &mut impl RandomImpl,
    options: &LootEnchantOptions,
    levels: i32,
) {
    stack.edit(|item| {
        for choice in roll(item, rng, options, levels) {
            add(item, choice);
        }
    });
}
