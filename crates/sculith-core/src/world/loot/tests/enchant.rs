use crate::{
    data::datapack::loot_table_loader::parse_loot_table,
    world::loot::{
        DynamicLootTable, LootContextParameters, LootTableHandle, generate_loot_from_handle,
        get_loot_table,
    },
};
use sculith_data::{
    Enchantment,
    data_component_impl::{EnchantmentsImpl, StoredEnchantmentsImpl},
    item::Item,
    item_stack::ItemStack,
    tag::{Enchantment as EnchantmentTag, Taggable},
};
use sculith_nbt::compound::NbtCompound;
use std::collections::HashSet;

type Check = Result<(), &'static str>;

fn roll(item: &str, modifiers: &str, seed: i64) -> Result<ItemStack, &'static str> {
    let json = format!(
        r#"{{"pools":[{{"entries":[{{"type":"minecraft:item","name":"minecraft:{item}","modifier":[{modifiers}]}}]}}]}}"#
    );
    let table = parse_loot_table(&json).ok_or("invalid loot table")?;
    let items = LootTableHandle::Dynamic(table.into()).generate_loot(seed);
    assert_eq!(items.len(), 1);
    items.into_iter().next().ok_or("no loot")
}

fn check_level_roll(stack: &ItemStack) -> Check {
    let selected = &stack
        .get_data_component::<EnchantmentsImpl>()
        .ok_or("no enchantments")?
        .enchantment;
    assert!(!selected.is_empty(), "{}", stack.item.registry_key);
    for (index, &(enchantment, level)) in selected.iter().enumerate() {
        assert!(enchantment.has_tag(&EnchantmentTag::MINECRAFT_ON_RANDOM_LOOT));
        assert!(enchantment.is_primary_item(stack.item));
        assert!((1..=enchantment.max_level).contains(&level));
        assert!(
            selected[..index]
                .iter()
                .all(|(other, _)| enchantment.are_compatible(other))
        );
    }
    Ok(())
}

#[test]
fn loot_enchant_end_city_equipment_uses_the_generated_table_and_seed() -> Check {
    let handle = get_loot_table("minecraft:chests/end_city_treasure").ok_or("end city")?;
    let LootTableHandle::Static(builtin) = &handle else {
        return Err("missing generated data");
    };
    let dynamic = LootTableHandle::Dynamic(DynamicLootTable::from(*builtin).into());
    let equipment = [
        &Item::DIAMOND_SWORD,
        &Item::DIAMOND_SPEAR,
        &Item::DIAMOND_HELMET,
        &Item::DIAMOND_CHESTPLATE,
        &Item::DIAMOND_LEGGINGS,
        &Item::DIAMOND_BOOTS,
        &Item::DIAMOND_PICKAXE,
        &Item::DIAMOND_SHOVEL,
        &Item::IRON_SWORD,
        &Item::IRON_HELMET,
        &Item::IRON_CHESTPLATE,
        &Item::IRON_LEGGINGS,
        &Item::IRON_BOOTS,
        &Item::IRON_PICKAXE,
        &Item::IRON_SHOVEL,
    ];
    let mut seen = HashSet::new();
    let mut multiple = false;
    for seed in 0..256 {
        let drops = generate_loot_from_handle(&handle, seed, &LootContextParameters::default());
        let repeated = dynamic.generate_loot(seed);
        assert_eq!(drops.len(), repeated.len());
        for (stack, copy) in drops.iter().zip(&repeated) {
            assert!(stack.are_equal(copy));
            if equipment.contains(&stack.item) {
                check_level_roll(stack)?;
                seen.insert(stack.item.id);
                multiple |= stack
                    .get_data_component::<EnchantmentsImpl>()
                    .is_some_and(|data| data.enchantment.len() > 1);
            } else {
                assert!(
                    stack
                        .get_data_component::<EnchantmentsImpl>()
                        .is_none_or(|data| data.enchantment.is_empty())
                );
            }
        }
    }
    assert_eq!(seen.len(), equipment.len());
    assert!(multiple);
    Ok(())
}

#[test]
fn loot_enchant_book_roundtrips_from_real_trial_vault_rewards() -> Check {
    for key in [
        "chests/trial_chambers/reward_rare",
        "chests/trial_chambers/reward_ominous_rare",
    ] {
        let table = get_loot_table(key).ok_or("missing rare reward pool")?;
        let mut books = 0;
        let mut wind_burst = false;
        for seed in 0..128 {
            for item in table.generate_loot(seed) {
                assert_ne!(item.item.id, Item::BOOK.id);
                if item.item == &Item::ENCHANTED_BOOK {
                    let stored = item
                        .get_data_component::<StoredEnchantmentsImpl>()
                        .ok_or("no book enchantments")?;
                    assert_eq!(stored.enchantment.len(), 1);
                    if stored.enchantment[0].0 == &Enchantment::WIND_BURST {
                        assert_eq!(stored.enchantment[0].1, 1);
                        wind_burst = true;
                    }
                    let mut nbt = NbtCompound::new();
                    item.write_item_stack(&mut nbt);
                    let reloaded =
                        ItemStack::read_item_stack(&nbt).ok_or("bad enchanted book NBT")?;
                    assert!(item.are_equal(&reloaded));
                    books += 1;
                }
            }
        }
        assert!(books > 0, "{key}");
        assert_eq!(wind_burst, key.ends_with("ominous_rare"), "{key}");
    }
    Ok(())
}

#[test]
fn loot_enchant_sets_explicit_levels_including_add_replace_and_clear() -> Check {
    let armor = roll(
        "iron_chestplate",
        r#"{"type":"minecraft:set_enchantments","enchantments":{"minecraft:fire_protection":4,"minecraft:protection":4,"minecraft:mending":1}},
           {"type":"minecraft:set_enchantments","enchantments":{"minecraft:fire_protection":2}},
           {"type":"minecraft:set_enchantments","add":true,"enchantments":{"minecraft:fire_protection":1,"minecraft:protection":999,"minecraft:mending":-1}}"#,
        31,
    )?;
    assert_eq!(
        armor.get_enchantment_level(&Enchantment::FIRE_PROTECTION),
        3
    );
    assert_eq!(armor.get_enchantment_level(&Enchantment::PROTECTION), 255);
    assert_eq!(armor.get_enchantment_level(&Enchantment::MENDING), 0);
    let unknown = roll(
        "book",
        r#"{"type":"minecraft:set_enchantments","enchantments":{"other:missing":1}}"#,
        23,
    )?;
    assert_eq!(unknown.item, &Item::BOOK);
    Ok(())
}

#[test]
fn loot_enchant_levels_range_and_equipment_are_respected() -> Check {
    let ranged = r##"{"type":"minecraft:enchant_with_levels","levels":{"type":"minecraft:uniform","min":20,"max":39},"options":"#minecraft:on_random_loot"}"##;
    let mut variants = HashSet::new();
    for seed in 0..32 {
        let sword = roll("diamond_sword", ranged, seed)?;
        check_level_roll(&sword)?;
        assert!(sword.are_equal(&roll("diamond_sword", ranged, seed)?));
        variants.insert(sword.get_enchantment_level(&Enchantment::SHARPNESS));
    }
    assert!(variants.len() > 1);
    let single =
        r#"{"type":"minecraft:enchant_with_levels","levels":20,"options":"minecraft:sharpness"}"#;
    assert!(roll("iron_sword", single, 8)?.get_enchantment_level(&Enchantment::SHARPNESS) > 0);
    assert_eq!(
        roll("iron_axe", single, 8)?.get_enchantment_level(&Enchantment::SHARPNESS),
        0
    );
    let book = roll("book", single, 8)?;
    assert_eq!(book.item.id, Item::ENCHANTED_BOOK.id);
    assert!(
        book.get_data_component::<StoredEnchantmentsImpl>()
            .is_some_and(|data| data.enchantment.len() == 1)
    );
    Ok(())
}

#[test]
fn loot_enchant_respects_existing_equipment_and_option_lists() -> Check {
    let modifiers = r#"{"type":"minecraft:enchant_randomly","options":"minecraft:sharpness"},
        {"type":"minecraft:enchant_randomly","options":"minecraft:smite"},
        {"type":"minecraft:enchant_randomly","options":["minecraft:mending","minecraft:power"]},
        {"type":"minecraft:enchant_randomly","options":"minecraft:mending"}"#;
    let sword = roll("diamond_sword", modifiers, 0)?;
    assert_eq!(sword.get_enchantment_level(&Enchantment::MENDING), 1);
    assert!(sword.get_enchantment_level(&Enchantment::SHARPNESS) > 0);
    assert_eq!(sword.get_enchantment_level(&Enchantment::SMITE), 0);
    assert_eq!(sword.get_enchantment_level(&Enchantment::POWER), 0);
    assert_eq!(
        sword
            .get_data_component::<EnchantmentsImpl>()
            .ok_or("enchants")?
            .enchantment
            .len(),
        2
    );
    let forced = roll(
        "stick",
        r#"{"type":"minecraft:enchant_randomly","options":"minecraft:sharpness","only_compatible":false}"#,
        0,
    )?;
    assert!(forced.get_enchantment_level(&Enchantment::SHARPNESS) > 0);
    Ok(())
}

#[test]
fn loot_enchant_unregistered_or_empty_options_never_expand_to_all() -> Check {
    for options in [
        r##""#example:missing""##,
        r#""example:missing""#,
        "[]",
        "false",
    ] {
        for name in ["enchant_randomly", "enchant_with_levels"] {
            let invalid =
                format!(r#"{{"type":"minecraft:{name}","options":{options},"levels":20}}"#);
            assert!(roll("book", &invalid, 42)?.are_equal(&ItemStack::new(1, &Item::BOOK)));
        }
    }
    let blocked = r#"{"type":"minecraft:enchant_randomly","options":"minecraft:sharpness","conditions":[{"condition":"minecraft:random_chance","chance":0.0}]}"#;
    assert!(roll("diamond_sword", blocked, 7)?.are_equal(&ItemStack::new(1, &Item::DIAMOND_SWORD)));
    Ok(())
}
