use std::{borrow::Cow, collections::BTreeMap};

use sculith_data::{
    data_component_impl::{EquipmentSlot, EquippableImpl},
    entity::EntityType,
    item::JavaToBedrockItemMapping,
    item_stack::ItemStack,
};
use sculith_nbt::{LIST_ID, compound::NbtCompound};

use super::{
    Error, Field, Fields, ItemCodec, NativeRow, Patches, StorageItemRegistry, equal, invalid,
    list_bytes, patch_list, read_saved_stack,
};

pub(super) const EQUIPMENT_SLOTS: usize = 5;
pub(super) type LegacyEquipment<'a> = [[Option<&'a NbtCompound>; 2]; EQUIPMENT_SLOTS];

const EQUIPMENT_NAMES: [&str; EQUIPMENT_SLOTS] = ["head", "chest", "legs", "feet", "offhand"];
const ARMOR: [&EquipmentSlot; 4] = [
    &EquipmentSlot::HEAD,
    &EquipmentSlot::CHEST,
    &EquipmentSlot::LEGS,
    &EquipmentSlot::FEET,
];
const ENDER_SLOTS: i8 = 27;

pub(super) const fn legacy_equipment_index(slot: i8) -> Option<(usize, usize)> {
    match slot {
        103 => Some((0, 0)),
        102 => Some((1, 0)),
        101 => Some((2, 0)),
        100 => Some((3, 0)),
        -106 => Some((4, 0)),
        39 => Some((0, 1)),
        38 => Some((1, 1)),
        37 => Some((2, 1)),
        36 => Some((3, 1)),
        40 => Some((4, 1)),
        _ => None,
    }
}

pub(super) fn update(
    fields: &Fields,
    raw: &[u8],
    saved: &NbtCompound,
    codec: &ItemCodec<'_>,
    legacy_equipment: LegacyEquipment<'_>,
    patches: &mut Patches,
) -> Result<(), Error> {
    let [head, chest, legs, feet, offhand] = read_equipment(saved, codec.items, legacy_equipment)?;
    if let Some(item) = &offhand
        && !can_export_offhand(item)
    {
        return Err(invalid(format!(
            "item {} is unsupported in Bedrock Offhand",
            item.item.registry_key
        )));
    }
    let ender = read_ender(saved, codec.items)?;
    let armor = [head, chest, legs, feet];
    update_positional(fields, raw, codec, "Armor", 5, &armor, patches)?;
    update_positional(fields, raw, codec, "Offhand", 1, &[offhand], patches)?;
    update_ender(fields, raw, codec, &ender, patches)
}

fn can_export_offhand(item: &ItemStack) -> bool {
    // Stock Bedrock 1.26.63 accepts these item identifiers in the offhand slot.
    JavaToBedrockItemMapping::from_java_item_id(item.item.id).is_some_and(|mapping| {
        matches!(
            mapping.bedrock_item.registry_key,
            "minecraft:shield"
                | "minecraft:totem_of_undying"
                | "minecraft:arrow"
                | "minecraft:firework_rocket"
                | "minecraft:nautilus_shell"
                | "minecraft:filled_map"
        )
    })
}

fn read_equipment(
    saved: &NbtCompound,
    items: &StorageItemRegistry,
    legacy: LegacyEquipment<'_>,
) -> Result<[Option<ItemStack>; EQUIPMENT_SLOTS], Error> {
    let modern = saved
        .get("equipment")
        .map(|tag| {
            tag.extract_compound()
                .ok_or_else(|| invalid("invalid Sculith equipment compound"))
        })
        .transpose()?;
    if let Some(modern) = modern {
        for (name, tag) in &modern.child_tags {
            if !EQUIPMENT_NAMES.contains(&name.as_ref())
                && !tag.extract_compound().is_some_and(|entry| {
                    entry.is_empty()
                        || ItemStack::read_item_stack(entry).is_some_and(|stack| stack.is_empty())
                })
            {
                return Err(invalid(format!(
                    "unsupported Sculith equipment slot {name}"
                )));
            }
        }
    }

    let mut equipment = [const { None }; EQUIPMENT_SLOTS];
    for (index, (name, legacy)) in EQUIPMENT_NAMES.into_iter().zip(legacy).enumerate() {
        // The live loader applies canonical named equipment after the legacy list.
        let item = if let Some(tag) = modern.and_then(|gear| gear.get(name)) {
            let entry = tag
                .extract_compound()
                .ok_or_else(|| invalid(format!("invalid Sculith equipment {name}")))?;
            read_equipment_item(entry, items, name)?
        } else {
            read_legacy_equipment(legacy, items, name)?
        };
        let Some(item) = item else {
            continue;
        };
        if let Some(expected) = ARMOR.get(index) {
            let wearable = item
                .get_data_component::<EquippableImpl>()
                .is_some_and(|equipment| {
                    equipment.slot.discriminant() == expected.discriminant()
                        && equipment
                            .allowed_entities
                            .as_ref()
                            .is_none_or(|entities| entities.contains(&EntityType::PLAYER))
                });
            if !wearable || item.item_count != 1 {
                return Err(invalid(format!(
                    "item cannot be equipped in Sculith armor slot {name}"
                )));
            }
        }
        equipment[index] = Some(item);
    }
    Ok(equipment)
}

fn read_equipment_item(
    entry: &NbtCompound,
    items: &StorageItemRegistry,
    name: &str,
) -> Result<Option<ItemStack>, Error> {
    if ItemStack::read_item_stack(entry).is_some_and(|item| item.is_empty()) {
        return Ok(None);
    }
    read_saved_stack(entry, items)
        .map(Some)
        .map_err(|reason| invalid(format!("Sculith equipment {name}: {reason}")))
}

fn read_legacy_equipment(
    entries: [Option<&NbtCompound>; 2],
    items: &StorageItemRegistry,
    name: &str,
) -> Result<Option<ItemStack>, Error> {
    match entries {
        [Some(first), Some(second)] => {
            let first = read_equipment_item(first, items, name)?;
            let second = read_equipment_item(second, items, name)?;
            if !equal(first.as_ref(), second.as_ref()) {
                return Err(invalid(format!(
                    "conflicting Sculith equipment aliases for {name}"
                )));
            }
            Ok(first)
        }
        [Some(entry), None] | [None, Some(entry)] => read_equipment_item(entry, items, name),
        [None, None] => Ok(None),
    }
}

fn read_ender(
    saved: &NbtCompound,
    items: &StorageItemRegistry,
) -> Result<BTreeMap<i8, ItemStack>, Error> {
    let entries = saved.get("EnderItems").map_or(Ok(&[][..]), |tag| {
        tag.extract_list()
            .ok_or_else(|| invalid("invalid Sculith EnderItems list"))
    })?;
    let mut ender = BTreeMap::new();
    for entry in entries {
        let item = entry
            .extract_compound()
            .ok_or_else(|| invalid("invalid Sculith ender chest item"))?;
        let slot = item
            .get_byte("Slot")
            .filter(|slot| (0..ENDER_SLOTS).contains(slot))
            .ok_or_else(|| invalid("Sculith ender chest slot must be between 0 and 26"))?;
        let item = read_saved_stack(item, items)
            .map_err(|reason| invalid(format!("Sculith ender chest slot {slot}: {reason}")))?;
        if ender.insert(slot, item).is_some() {
            return Err(invalid(format!(
                "duplicate Sculith ender chest slot {slot}"
            )));
        }
    }
    Ok(ender)
}

fn read_group<'a>(
    codec: &ItemCodec<'_>,
    raw: &'a [u8],
    field: Option<&Field>,
    name: &str,
    limit: i8,
    indexed: bool,
) -> Result<Vec<NativeRow<'a>>, Error> {
    let Some(field) = field else {
        return Ok(Vec::new());
    };
    if field.tag != LIST_ID {
        return Err(invalid(format!("invalid Bedrock {name} list")));
    }
    codec
        .read_rows(raw, field, limit, indexed)
        .map_err(|reason| invalid(format!("Bedrock {name}: {reason}")))
}

fn update_positional(
    fields: &Fields,
    raw: &[u8],
    codec: &ItemCodec<'_>,
    name: &str,
    limit: i8,
    desired: &[Option<ItemStack>],
    patches: &mut Patches,
) -> Result<(), Error> {
    let field = fields.get(name);
    let original = read_group(codec, raw, field, name, limit, false)?;
    if original
        .iter()
        .skip(desired.len())
        .any(|entry| entry.item.is_some())
    {
        return Err(invalid("unsupported Bedrock body equipment"));
    }
    let extends = desired.iter().skip(original.len()).any(Option::is_some);
    let count = if extends {
        limit as usize
    } else {
        original.len()
    };
    if count == 0 {
        return Ok(());
    }
    let rows = (0..count)
        .map(|index| {
            codec.render_row(
                original.get(index),
                desired.get(index).and_then(Option::as_ref),
                None,
            )
        })
        .collect::<Result<Vec<_>, _>>()?;
    patch_list(
        patches,
        raw,
        field,
        name,
        list_bytes(rows.iter().map(Cow::as_ref))?,
    )
}

fn update_ender(
    fields: &Fields,
    raw: &[u8],
    codec: &ItemCodec<'_>,
    desired: &BTreeMap<i8, ItemStack>,
    patches: &mut Patches,
) -> Result<(), Error> {
    let name = "EnderChestInventory";
    let field = fields.get(name);
    let original = read_group(codec, raw, field, name, ENDER_SLOTS, true)?;
    if original.is_empty() && desired.is_empty() {
        return Ok(());
    }
    // A newly materialized chest uses the stock dense form. Existing sparse
    // lists retain their layout and original row bytes.
    let projected = if original.is_empty() {
        (0..ENDER_SLOTS)
            .map(|slot| {
                codec
                    .render_row(None, desired.get(&slot), Some(slot))
                    .map(|row| (slot, row))
            })
            .collect::<Result<Vec<_>, _>>()?
    } else {
        codec.render_indexed(&original, desired)?
    };
    let payload = list_bytes(projected.iter().map(|(_, bytes)| bytes.as_ref()))?;
    patch_list(patches, raw, field, name, payload)
}
