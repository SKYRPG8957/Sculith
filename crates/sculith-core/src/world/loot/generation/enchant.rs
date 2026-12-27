use super::{Item, ItemStack, RandomImpl, Stack, Taggable, Xoroshiro};
use sculith_data::{
    Enchantment,
    data_component_impl::{
        EnchantableImpl, EnchantmentsImpl, MAX_ENCHANTMENT_LEVEL, StoredEnchantmentsImpl,
    },
};
use sculith_util::loot_table::LootEnchantOptions;

type Choice = (&'static Enchantment, i32);

fn candidates(stack: &ItemStack, options: &LootEnchantOptions) -> Vec<&'static Enchantment> {
    // Preserve registry/tag order for the table's RNG, including datapack
    // lists whose order differs from the enchantment registry.
    let mut values = match options {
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

fn add(stack: &mut ItemStack, (enchantment, level): Choice) {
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

fn edit(stack: &mut Stack, operation: impl FnOnce(&mut ItemStack)) {
    if stack.count <= 0 {
        return;
    }
    let mut item = ItemStack::new(1, stack.item);
    item.patch = std::mem::take(&mut stack.patch);
    operation(&mut item);
    if stack.item == &Item::BOOK && item.item == &Item::ENCHANTED_BOOK {
        stack.count = 1;
    }
    stack.item = item.item;
    stack.patch = item.patch;
}

// Unlike an enchanting roll, a table may explicitly combine normally
// exclusive enchantments, replace a lower level, or remove a level with zero.
pub(super) fn set(stack: &mut Stack, values: impl Iterator<Item = Choice>, additive: bool) {
    edit(stack, |item| {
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
    rng: &mut Xoroshiro,
    options: &LootEnchantOptions,
    only_compatible: bool,
) {
    edit(stack, |item| {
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

fn weighted(choices: &[Choice], rng: &mut Xoroshiro) -> Option<Choice> {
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

pub(super) fn with_levels(
    stack: &mut Stack,
    rng: &mut Xoroshiro,
    options: &LootEnchantOptions,
    levels: i32,
) {
    edit(stack, |item| {
        let Some(enchantable) = item.get_data_component::<EnchantableImpl>() else {
            return;
        };
        let bound = enchantable.value.max(0) / 4 + 1;
        let level = levels
            .saturating_add(1 + rng.next_bounded_i32(bound) + rng.next_bounded_i32(bound))
            as f32;
        let bonus = (rng.next_f32() + rng.next_f32() - 1.0) * 0.15;
        let mut power = ((level + level * bonus).round() as i32).max(1);
        let mut choices: Vec<_> = candidates(item, options)
            .into_iter()
            .filter(|enchantment| {
                item.item == &Item::BOOK || enchantment.is_primary_item(item.item)
            })
            .filter_map(|enchantment| {
                (1..=enchantment.max_level)
                    .rev()
                    .find(|&rank| {
                        (enchantment.min_cost.calculate(rank)
                            ..=enchantment.max_cost.calculate(rank))
                            .contains(&power)
                    })
                    .map(|rank| (enchantment, rank))
            })
            .collect();
        let Some(mut selected) = weighted(&choices, rng) else {
            return;
        };
        add(item, selected);
        // Vanilla checks the first extra roll at full power. Later rolls
        // halve the chance, not the levels of the remaining candidates.
        while rng.next_bounded_i32(50) <= power {
            choices.retain(|(candidate, _)| candidate.are_compatible(selected.0));
            let Some(extra) = weighted(&choices, rng) else {
                break;
            };
            selected = extra;
            add(item, extra);
            power /= 2;
        }
    });
}
