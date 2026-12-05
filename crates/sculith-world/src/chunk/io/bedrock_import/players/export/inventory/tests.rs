use sculith_nbt::Nbt;

use crate::chunk::io::bedrock_import::{read_record, storage::item_registry};

use super::{
    super::{apply_patches, read_native_fields},
    *,
};

fn native_item(slot: Option<i8>, count: i8, picked_up: i8) -> NbtTag {
    named_native_item("minecraft:emerald", slot, count, picked_up)
}

fn named_native_item(name: &str, slot: Option<i8>, count: i8, picked_up: i8) -> NbtTag {
    let mut item = NbtCompound::new();
    item.put_string("Name", name.into());
    item.put_short("Damage", 0);
    item.put_byte("Count", count);
    item.put_byte("WasPickedUp", picked_up);
    if let Some(slot) = slot {
        item.put_byte("Slot", slot);
    }
    NbtTag::Compound(item)
}

fn template(hand_count: i8) -> Result<Vec<u8>, Error> {
    let mut native = NbtCompound::new();
    native.put_int("SelectedInventorySlot", 0);
    native.put_list("Inventory", vec![native_item(Some(0), 7, 1)]);
    native.put_list("Mainhand", vec![native_item(None, hand_count, 0)]);
    native.put_list("Armor", vec![native_item(None, 4, 0)]);
    native.put_list("EnderChestInventory", vec![native_item(Some(10), 3, 0)]);
    let mut raw = Vec::new();
    Nbt::new(String::new(), native).write_to_writer_bedrock_disk(&mut raw)?;
    Ok(raw)
}

fn sculith_item(slot: i8, name: &str, count: i32) -> NbtCompound {
    let mut item = NbtCompound::new();
    item.put_byte("Slot", slot);
    item.put_string("id", name.to_owned());
    item.put_int("count", count);
    item
}

fn desired(slot: Option<i32>, items: Vec<NbtCompound>) -> NbtCompound {
    let mut saved = NbtCompound::new();
    if let Some(slot) = slot {
        saved.put_int("SelectedItemSlot", slot);
    }
    saved.put_list(
        "Inventory",
        items.into_iter().map(NbtTag::Compound).collect(),
    );
    saved
}

fn project(raw: &[u8], saved: &NbtCompound, full: bool) -> Result<Option<Vec<u8>>, Error> {
    let terrain = TerrainRegistry::load()?;
    let items = item_registry();
    let blocks = DiskBlockStates::load(&terrain)?;
    let fields = read_native_fields(raw)?;
    let mut patches = Patches::new();
    update_inventory(
        &fields,
        raw,
        InventoryProjection {
            saved,
            terrain: &terrain,
            items: &items,
            blocks: &blocks,
            full,
        },
        &mut patches,
    )?;
    apply_patches(raw, patches)
}

#[test]
fn count_edits_touch_only_indexed_and_held_count_bytes() -> Result<(), Box<dyn std::error::Error>> {
    let original = template(7)?;
    let saved = desired(
        None,
        vec![
            sculith_item(0, "minecraft:emerald", 11),
            sculith_item(103, "minecraft:iron_helmet", 1),
        ],
    );
    let changed = project(&original, &saved, false)?.ok_or("expected a Bedrock count edit")?;
    assert_eq!(original.len(), changed.len());
    let bytes: Vec<_> = original
        .iter()
        .zip(&changed)
        .filter_map(|(&before, &after)| (before != after).then_some((before, after)))
        .collect();
    assert_eq!(bytes, [(7, 11), (7, 11)]);
    assert!(project(&changed, &saved, false)?.is_none());
    Ok(())
}

#[test]
fn switches_to_a_new_durable_item_then_clears_the_selected_slot()
-> Result<(), Box<dyn std::error::Error>> {
    let original = template(7)?;
    let emerald = sculith_item(0, "minecraft:emerald", 7);
    let mut blade = sculith_item(2, "minecraft:iron_sword", 1);
    let mut components = NbtCompound::new();
    components.put_int("minecraft:damage", 3);
    blade.put_compound("components", components);
    let stone = sculith_item(4, "minecraft:stone", 3);
    let saved = desired(Some(2), vec![emerald.clone(), blade, stone.clone()]);
    let changed = project(&original, &saved, false)?.ok_or("expected a Bedrock selection edit")?;
    let native = read_record(&changed, changed.len(), "player", |_| true)?;
    assert_eq!(native.get_int("SelectedInventorySlot"), Some(2));
    let held = native
        .get_list("Mainhand")
        .and_then(|rows| rows.first())
        .and_then(NbtTag::extract_compound)
        .ok_or("missing projected mainhand")?;
    assert_eq!(held.get_string("Name"), Some("minecraft:iron_sword"));
    assert_eq!(held.get_short("Damage"), Some(0));
    assert_eq!(
        held.get_compound("tag")
            .and_then(|tag| tag.get_int("Damage")),
        Some(3)
    );
    assert!(!held.has("Slot"));
    let placed = native
        .get_list("Inventory")
        .and_then(|rows| rows.get(1))
        .and_then(NbtTag::extract_compound)
        .ok_or("missing projected inventory row")?;
    assert_eq!(placed.get_byte("Slot"), Some(2));
    assert_eq!(placed.get("tag"), held.get("tag"));
    let placed_block = native
        .get_list("Inventory")
        .and_then(|rows| rows.get(2))
        .and_then(NbtTag::extract_compound)
        .ok_or("missing projected block item")?;
    assert_eq!(placed_block.get_byte("Slot"), Some(4));
    let block = placed_block
        .get_compound("Block")
        .ok_or("missing native Block")?;
    assert_eq!(block.get_string("name"), Some("minecraft:stone"));
    assert_eq!(
        TerrainRegistry::load()?.block(block)?,
        Block::STONE.default_state.id
    );

    let cleared = project(&changed, &desired(Some(2), vec![emerald, stone]), false)?
        .ok_or("expected a cleared Bedrock slot")?;
    let native = read_record(&cleared, cleared.len(), "player", |_| true)?;
    let empty = NbtTag::Compound(NbtCompound::new());
    assert_eq!(
        native.get_list("Mainhand"),
        Some(std::slice::from_ref(&empty))
    );
    let slot = native
        .get_list("Inventory")
        .and_then(|rows| rows.get(1))
        .and_then(NbtTag::extract_compound)
        .ok_or("missing canonical empty slot")?;
    assert_eq!(slot.get_byte("Slot"), Some(2));
    assert_eq!(slot.get_byte("Count"), Some(0));
    assert_eq!(slot.get_string("Name"), Some(""));
    Ok(())
}

#[test]
fn rejects_a_conflicting_native_mainhand() -> Result<(), Box<dyn std::error::Error>> {
    let original = template(6)?;
    let saved = desired(None, vec![sculith_item(0, "minecraft:emerald", 11)]);
    assert!(
        matches!(project(&original, &saved, false), Err(error) if error.to_string().contains("main hand differs"))
    );
    Ok(())
}

fn full_template() -> Result<Vec<u8>, Error> {
    let mut native = NbtCompound::new();
    native.put_int("SelectedInventorySlot", 0);
    native.put_list("Inventory", vec![native_item(Some(0), 7, 1)]);
    native.put_list("Mainhand", vec![native_item(None, 7, 0)]);
    let empty = NbtTag::Compound(NbtCompound::new());
    native.put_list(
        "Armor",
        vec![
            named_native_item("minecraft:golden_helmet", None, 1, 0),
            empty.clone(),
            empty.clone(),
            empty,
            named_native_item("", None, 0, 1),
        ],
    );
    native.put_list(
        "Offhand",
        vec![named_native_item("minecraft:shield", None, 1, 0)],
    );
    native.put_list(
        "EnderChestInventory",
        vec![named_native_item("minecraft:diamond_sword", Some(13), 1, 0)],
    );
    let mut raw = Vec::new();
    Nbt::new(String::new(), native).write_to_writer_bedrock_disk(&mut raw)?;
    Ok(raw)
}

fn indexed_item_name<'a>(body: &'a NbtCompound, group: &str, slot: i8) -> Option<&'a str> {
    body.get_list(group)?
        .iter()
        .filter_map(NbtTag::extract_compound)
        .find(|item| item.get_byte("Slot") == Some(slot))?
        .get_string("Name")
}

fn equipment_item(name: &str, count: i32) -> NbtCompound {
    let mut item = NbtCompound::new();
    item.put_string("id", name.into());
    item.put_int("count", count);
    item
}

#[test]
fn full_inventory_moves_stacks_and_uses_named_equipment() -> Result<(), Box<dyn std::error::Error>>
{
    let original = full_template()?;
    let mut saved = desired(
        Some(2),
        vec![
            sculith_item(2, "minecraft:diamond_sword", 1),
            sculith_item(4, "minecraft:golden_helmet", 1),
            sculith_item(5, "minecraft:shield", 1),
            sculith_item(103, "minecraft:diamond_helmet", 1),
            sculith_item(39, "minecraft:golden_helmet", 1),
            sculith_item(102, "minecraft:iron_chestplate", 1),
            sculith_item(38, "minecraft:iron_chestplate", 1),
            sculith_item(-106, "minecraft:shield", 1),
        ],
    );
    saved.put_list(
        "EnderItems",
        vec![NbtTag::Compound(sculith_item(26, "minecraft:emerald", 7))],
    );
    let mut equipment = NbtCompound::new();
    equipment.put_compound("head", equipment_item("minecraft:iron_helmet", 1));
    equipment.put_compound("offhand", equipment_item("minecraft:air", 0));
    saved.put_compound("equipment", equipment);

    let changed = project(&original, &saved, true)?.ok_or("expected full inventory edit")?;
    let native = read_record(&changed, changed.len(), "player", |_| true)?;
    for (group, slot, name) in [
        ("Inventory", 0, ""),
        ("Inventory", 2, "minecraft:diamond_sword"),
        ("Inventory", 4, "minecraft:golden_helmet"),
        ("Inventory", 5, "minecraft:shield"),
        ("EnderChestInventory", 13, ""),
        ("EnderChestInventory", 26, "minecraft:emerald"),
    ] {
        assert_eq!(indexed_item_name(&native, group, slot), Some(name));
    }
    let armor = native.get_list("Armor").ok_or("missing projected armor")?;
    assert_eq!(armor.len(), 5);
    assert_eq!(
        armor[0]
            .extract_compound()
            .and_then(|item| item.get_string("Name")),
        Some("minecraft:iron_helmet")
    );
    assert_eq!(
        armor[1]
            .extract_compound()
            .and_then(|item| item.get_string("Name")),
        Some("minecraft:iron_chestplate")
    );
    assert_eq!(armor[4], named_native_item("", None, 0, 1));
    let empty = NbtTag::Compound(NbtCompound::new());
    assert_eq!(
        native.get_list("Offhand"),
        Some(std::slice::from_ref(&empty))
    );
    let held = native
        .get_list("Mainhand")
        .and_then(|rows| rows.first())
        .and_then(NbtTag::extract_compound)
        .ok_or("missing projected Mainhand")?;
    assert_eq!(held.get_string("Name"), Some("minecraft:diamond_sword"));
    assert!(project(&changed, &saved, true)?.is_none());
    Ok(())
}

#[test]
fn rejects_invalid_ender_bounds_and_unproven_offhand_items()
-> Result<(), Box<dyn std::error::Error>> {
    let original = full_template()?;
    let mut saved = desired(None, vec![]);
    saved.put_list(
        "EnderItems",
        vec![NbtTag::Compound(sculith_item(27, "minecraft:emerald", 1))],
    );
    assert!(
        matches!(project(&original, &saved, true), Err(error) if error.to_string().contains("between 0 and 26"))
    );
    saved.put_list("EnderItems", Vec::new());
    let mut equipment = NbtCompound::new();
    equipment.put_compound("offhand", equipment_item("minecraft:apple", 1));
    saved.put_compound("equipment", equipment);
    assert!(
        matches!(project(&original, &saved, true), Err(error) if error.to_string().contains("apple is unsupported in Bedrock Offhand"))
    );
    Ok(())
}
