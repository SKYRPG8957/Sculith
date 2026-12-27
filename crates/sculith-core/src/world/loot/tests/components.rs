use crate::{
    data::datapack::loot_table_loader::parse_loot_table,
    world::loot::{DynamicLootTable, LootTableHandle, get_loot_table},
};
use sculith_data::{
    data_component_impl::{
        InstrumentImpl, OminousBottleAmplifierImpl, PotionContentsImpl, TrimImpl,
    },
    item::Item,
    item_stack::ItemStack,
    potion::Potion,
};
use sculith_nbt::compound::NbtCompound;
use std::collections::BTreeSet;

type Check = Result<(), &'static str>;

fn with(item: &str, effects: &str) -> Result<ItemStack, &'static str> {
    let json = format!(
        r#"{{"pools":[{{"entries":[{{"type":"minecraft:item","name":"minecraft:{item}","modifier":[{effects}]}}]}}]}}"#
    );
    let table = parse_loot_table(&json).ok_or("invalid table")?;
    let result = LootTableHandle::Dynamic(table.into()).generate_loot(7);
    assert_eq!(result.len(), 1);
    result.into_iter().next().ok_or("missing item")
}

fn reload(stack: &ItemStack) -> Result<ItemStack, &'static str> {
    let mut nbt = NbtCompound::new();
    stack.write_item_stack(&mut nbt);
    ItemStack::read_item_stack(&nbt).ok_or("missing stack")
}

#[test]
fn loot_components_barter_gives_the_correct_potion_instead_of_an_empty_bottle() -> Check {
    let handle = get_loot_table("gameplay/piglin_bartering").ok_or("barter loot")?;
    let mut seen = BTreeSet::new();
    for seed in 0..2048 {
        for stack in handle.generate_loot(seed) {
            if stack.item == &Item::SPLASH_POTION || stack.item == &Item::POTION {
                let saved = reload(&stack)?;
                let id = saved
                    .get_data_component::<PotionContentsImpl>()
                    .and_then(|p| p.potion_id)
                    .ok_or("no potion")?;
                seen.insert((saved.item.id, id));
            }
        }
        if seen.len() == 3 {
            break;
        }
    }
    assert_eq!(
        seen,
        BTreeSet::from([
            (
                Item::SPLASH_POTION.id,
                i32::from(Potion::FIRE_RESISTANCE.id)
            ),
            (Item::POTION.id, i32::from(Potion::FIRE_RESISTANCE.id)),
            (Item::POTION.id, i32::from(Potion::WATER.id))
        ])
    );
    Ok(())
}

#[test]
fn loot_components_trial_bottles_have_their_own_level_ranges_after_save() -> Check {
    for (key, range) in [
        ("chests/trial_chambers/reward_common", 0..=1),
        ("chests/trial_chambers/reward_ominous_common", 2..=4),
    ] {
        let handle = get_loot_table(key).ok_or("no trial reward")?;
        let LootTableHandle::Static(source) = &handle else {
            return Err("not a generated table");
        };
        let loaded = LootTableHandle::Dynamic(DynamicLootTable::from(*source).into());
        let mut seen = BTreeSet::new();
        for seed in 0..1024 {
            let drops = handle.generate_loot(seed);
            let again = loaded.generate_loot(seed);
            assert!(
                drops.len() == again.len() && drops.iter().zip(&again).all(|(a, b)| a.are_equal(b))
            );
            for stack in drops {
                if stack.item == &Item::OMINOUS_BOTTLE {
                    let saved = reload(&stack)?;
                    seen.insert(
                        saved
                            .get_data_component::<OminousBottleAmplifierImpl>()
                            .map_or(0, |effect| effect.amplifier),
                    );
                }
            }
            if seen.len() == range.clone().count() {
                break;
            }
        }
        assert_eq!(seen, range.collect::<BTreeSet<_>>());
    }
    Ok(())
}

#[test]
fn loot_components_fishing_gear_keeps_damage_and_enchantments() -> Check {
    let handle = get_loot_table("gameplay/fishing/treasure").ok_or("treasure loot")?;
    let mut items = BTreeSet::new();
    for seed in 0..128 {
        for stack in handle.generate_loot(seed) {
            if stack.item == &Item::BOW || stack.item == &Item::FISHING_ROD {
                let saved = reload(&stack)?;
                let max = saved.get_max_damage().ok_or("durability")?;
                assert!(saved.get_damage() >= max * 3 / 4 && saved.get_damage() <= max);
                let enchanted = saved
                    .get_data_component::<sculith_data::data_component_impl::EnchantmentsImpl>()
                    .is_some_and(|p| !p.enchantment.is_empty());
                assert!(enchanted);
                items.insert(saved.item.id);
            }
        }
    }
    assert_eq!(items, BTreeSet::from([Item::BOW.id, Item::FISHING_ROD.id]));
    Ok(())
}

#[test]
fn loot_components_bound_fractional_durability_and_keep_unknown_data_out() -> Check {
    let half = with("bow", r#"{"type":"minecraft:set_damage","damage":0.5}"#)?;
    assert_eq!(
        half.get_damage(),
        half.get_max_damage().ok_or("durability")? / 2
    );
    let more = with(
        "bow",
        r#"{"type":"set_damage","damage":0.5},{"type":"set_damage","damage":0.25,"add":true}"#,
    )?;
    assert_eq!(more.get_damage(), half.get_damage() / 2);
    let full = with("bow", r#"{"type":"set_damage","damage":20}"#)?;
    assert_eq!(full.get_damage(), 0);
    let invalid = with("potion", r#"{"type":"set_potion","id":"other:water"}"#)?;
    assert_eq!(
        invalid
            .get_data_component::<PotionContentsImpl>()
            .and_then(|c| c.potion_id),
        None
    );
    Ok(())
}

#[test]
fn loot_components_outpost_horns_and_trial_trims_use_named_registry_entries() -> Check {
    let table = get_loot_table("chests/pillager_outpost").ok_or("outpost")?;
    let mut instruments = BTreeSet::new();
    for seed in 0..1024 {
        for horn in table.generate_loot(seed) {
            if horn.item == &Item::GOAT_HORN {
                let saved = reload(&horn)?;
                let name = &saved
                    .get_data_component::<InstrumentImpl>()
                    .ok_or("instrument")?
                    .instrument;
                instruments.insert(name.trim_start_matches("minecraft:").to_owned());
            }
        }
        if instruments.len() == 4 {
            break;
        }
    }
    assert_eq!(
        instruments,
        BTreeSet::from(
            [
                "ponder_goat_horn",
                "sing_goat_horn",
                "seek_goat_horn",
                "feel_goat_horn"
            ]
            .map(str::to_owned)
        )
    );
    let armor = with(
        "iron_helmet",
        r#"{"type":"set_components","components":{"minecraft:trim":{"material":"minecraft:copper","pattern":"minecraft:bolt"}}}"#,
    )?;
    let saved = reload(&armor)?;
    let trim = saved
        .get_data_component::<TrimImpl>()
        .ok_or("missing trim")?;
    assert_eq!(trim.material.extract_string(), Some("minecraft:copper"));
    assert_eq!(trim.pattern.extract_string(), Some("minecraft:bolt"));
    Ok(())
}
