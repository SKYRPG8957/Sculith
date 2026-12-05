use std::{borrow::Cow, collections::BTreeMap, io::Cursor};

use sculith_data::{Block, item_stack::ItemStack};
use sculith_nbt::{
    BYTE_ID, COMPOUND_ID, END_ID, INT_ID, LIST_ID,
    compound::NbtCompound,
    deserializer::{NbtReadHelper, NbtReadHelperBedrockDisk},
    serializer::{NbtWriteHelper, NbtWriteHelperBedrockDisk},
    tag::NbtTag,
};

use super::{
    super::{Error, StorageItemRegistry, TerrainRegistry, invalid, stack},
    DiskReader, Field, Fields, Patches, field, patch, read_fields,
};
use crate::chunk::io::bedrock_import::{
    storage::{new_bedrock_stack, read_sculith_stack},
    terrain::DiskBlockStates,
};

const INVENTORY_SLOTS: i8 = 36;

mod full;

#[derive(Clone, Copy)]
pub(super) struct InventoryProjection<'a> {
    pub(super) saved: &'a NbtCompound,
    pub(super) terrain: &'a TerrainRegistry,
    pub(super) items: &'a StorageItemRegistry,
    pub(super) blocks: &'a DiskBlockStates,
    pub(super) full: bool,
}

pub(super) fn update_inventory(
    fields: &Fields,
    raw: &[u8],
    projection: InventoryProjection<'_>,
    patches: &mut Patches,
) -> Result<(), Error> {
    let InventoryProjection {
        saved,
        terrain,
        items,
        blocks,
        full,
    } = projection;
    let codec = ItemCodec {
        terrain,
        items,
        blocks,
    };
    let (desired, legacy_equipment) = read_sculith_slots(saved, items, full)?;
    update_carried(fields, raw, saved, &codec, &desired, patches)?;
    if full {
        full::update(fields, raw, saved, &codec, legacy_equipment, patches)?;
    }
    Ok(())
}

fn update_carried(
    fields: &Fields,
    raw: &[u8],
    saved: &NbtCompound,
    codec: &ItemCodec<'_>,
    desired: &BTreeMap<i8, ItemStack>,
    patches: &mut Patches,
) -> Result<(), Error> {
    let old_selected = field(fields, "SelectedInventorySlot", INT_ID)?;
    let previous = selected_slot(old_selected.reader(raw).get_i32()?)?;
    let selected = saved
        .get("SelectedItemSlot")
        .map_or(Some(0), NbtTag::extract_int)
        .ok_or_else(|| invalid("invalid Sculith SelectedItemSlot"))?;
    let selected = selected_slot(selected)?;
    let inventory = field(fields, "Inventory", LIST_ID)?;
    let original = codec.read_rows(raw, inventory, INVENTORY_SLOTS, true)?;
    let previous_held = original
        .iter()
        .find(|entry| entry.slot == Some(previous))
        .and_then(|entry| entry.item.as_ref());
    let held = desired.get(&selected);
    let mainhand = fields.get("Mainhand");
    let mut old_hand = Vec::new();
    if let Some(mainhand) = mainhand {
        if mainhand.tag != LIST_ID {
            return Err(invalid("invalid Bedrock Mainhand list"));
        }
        old_hand = codec.read_rows(raw, mainhand, 1, false)?;
        if old_hand
            .first()
            .is_some_and(|entry| !equal(entry.item.as_ref(), previous_held))
        {
            return Err(invalid(
                "Bedrock main hand differs from the selected hotbar slot",
            ));
        }
    }

    let projected = codec.render_indexed(&original, desired)?;
    if !projected.is_empty() {
        let payload = list_bytes(projected.iter().map(|(_, bytes)| bytes.as_ref()))?;
        patch(patches, raw, inventory.payload.clone(), payload);
    }
    patch(
        patches,
        raw,
        old_selected.payload.clone(),
        i32::from(selected).to_le_bytes().into(),
    );

    if previous != selected || !equal(previous_held, held) {
        let selected_row = projected
            .iter()
            .find(|(slot, _)| *slot == selected)
            .map(|(_, bytes)| bytes.as_ref());
        let mirror = if previous == selected {
            old_hand
                .first()
                .map(|entry| entry.keep_with_count(held))
                .transpose()?
                .flatten()
        } else {
            None
        };
        let mirror = match (mirror, held, selected_row) {
            (Some(bytes), _, _) => bytes,
            (None, None, _) => Cow::Borrowed(&[END_ID][..]),
            (None, Some(_), Some(row)) => Cow::Owned(without_slot(row)?),
            _ => return Err(invalid("missing projected Bedrock hotbar item")),
        };
        let payload = list_bytes(std::iter::once(mirror.as_ref()))?;
        patch_list(patches, raw, mainhand, "Mainhand", payload)?;
    }
    Ok(())
}

fn selected_slot(value: i32) -> Result<i8, Error> {
    i8::try_from(value)
        .ok()
        .filter(|slot| (0..9).contains(slot))
        .ok_or_else(|| invalid("selected hotbar slot must be between 0 and 8"))
}

fn read_sculith_slots<'a>(
    saved: &'a NbtCompound,
    items: &StorageItemRegistry,
    full: bool,
) -> Result<(BTreeMap<i8, ItemStack>, full::LegacyEquipment<'a>), Error> {
    let inventory = saved
        .get_list("Inventory")
        .ok_or_else(|| invalid("missing or invalid Sculith Inventory list"))?;
    let mut slots = BTreeMap::new();
    let mut legacy_equipment = [[None; 2]; full::EQUIPMENT_SLOTS];
    for entry in inventory {
        let entry = entry
            .extract_compound()
            .ok_or_else(|| invalid("invalid Sculith inventory item"))?;
        let slot = entry
            .get_byte("Slot")
            .ok_or_else(|| invalid("invalid Sculith inventory Slot"))?;
        if let Some((index, alias)) = full::legacy_equipment_index(slot) {
            if full && legacy_equipment[index][alias].replace(entry).is_some() {
                return Err(invalid(format!("duplicate Sculith equipment slot {slot}")));
            }
            continue;
        }
        if !(0..INVENTORY_SLOTS).contains(&slot) {
            return Err(invalid(format!(
                "unsupported Sculith inventory slot {slot}"
            )));
        }
        let item = read_saved_stack(entry, items)
            .map_err(|reason| invalid(format!("Sculith inventory slot {slot}: {reason}")))?;
        if slots.insert(slot, item).is_some() {
            return Err(invalid(format!("duplicate Sculith inventory slot {slot}")));
        }
    }
    Ok((slots, legacy_equipment))
}

fn read_saved_stack(entry: &NbtCompound, items: &StorageItemRegistry) -> Result<ItemStack, String> {
    let item = read_sculith_stack(entry, items)?;
    if item.item_count > item.get_max_stack_size() {
        return Err("item count exceeds its stack limit".into());
    }
    Ok(item)
}

fn equal(first: Option<&ItemStack>, second: Option<&ItemStack>) -> bool {
    match (first, second) {
        (Some(first), Some(second)) => first.are_equal(second),
        (None, None) => true,
        _ => false,
    }
}

struct NativeRow<'a> {
    bytes: &'a [u8],
    slot: Option<i8>,
    count: Option<usize>,
    item: Option<ItemStack>,
}

impl<'a> NativeRow<'a> {
    fn keep_with_count(&self, desired: Option<&ItemStack>) -> Result<Option<Cow<'a, [u8]>>, Error> {
        if equal(self.item.as_ref(), desired) {
            return Ok(Some(Cow::Borrowed(self.bytes)));
        }
        if let (Some(old), Some(new)) = (self.item.as_ref(), desired)
            && old.are_items_and_components_equal(new)
        {
            let index = self
                .count
                .ok_or_else(|| invalid("missing Bedrock inventory Count"))?;
            let mut bytes = self.bytes.to_vec();
            bytes[index] = new.item_count;
            return Ok(Some(Cow::Owned(bytes)));
        }
        Ok(None)
    }
}

struct ItemCodec<'a> {
    terrain: &'a TerrainRegistry,
    items: &'a StorageItemRegistry,
    blocks: &'a DiskBlockStates,
}

type IndexedRows<'a> = Vec<(i8, Cow<'a, [u8]>)>;

impl ItemCodec<'_> {
    fn render_indexed<'a>(
        &self,
        original: &[NativeRow<'a>],
        desired: &BTreeMap<i8, ItemStack>,
    ) -> Result<IndexedRows<'a>, Error> {
        let mut projected = Vec::with_capacity(original.len().max(desired.len()));
        let mut seen = [false; INVENTORY_SLOTS as usize];
        for entry in original {
            let slot = entry
                .slot
                .ok_or_else(|| invalid("missing Bedrock inventory slot"))?;
            seen[slot as usize] = true;
            projected.push((
                slot,
                self.render_row(Some(entry), desired.get(&slot), Some(slot))?,
            ));
        }
        for (&slot, item) in desired {
            if !seen[slot as usize] {
                projected.push((slot, self.render_row(None, Some(item), Some(slot))?));
            }
        }
        Ok(projected)
    }

    fn render_row<'a>(
        &self,
        original: Option<&NativeRow<'a>>,
        item: Option<&ItemStack>,
        slot: Option<i8>,
    ) -> Result<Cow<'a, [u8]>, Error> {
        if let Some(entry) = original
            && let Some(bytes) = entry.keep_with_count(item)?
        {
            return Ok(bytes);
        }
        Ok(Cow::Owned(self.write_row(item, slot)?))
    }

    fn read_rows<'a>(
        &self,
        raw: &'a [u8],
        list: &Field,
        limit: i8,
        indexed: bool,
    ) -> Result<Vec<NativeRow<'a>>, Error> {
        let mut reader = NbtReadHelperBedrockDisk::new(Cursor::new(raw));
        reader.reader().set_position(list.payload.start as u64);
        let item_tag = reader.get_u8()?;
        let count = usize::try_from(reader.get_i32()?)
            .ok()
            .filter(|&count| count <= limit as usize)
            .ok_or_else(|| invalid("invalid Bedrock inventory list length"))?;
        if item_tag != COMPOUND_ID && (item_tag != END_ID || count != 0) {
            return Err(invalid("expected Bedrock inventory item compounds"));
        }
        let mut rows = Vec::with_capacity(count);
        let mut slots = [false; INVENTORY_SLOTS as usize];
        for _ in 0..count {
            let row = self.read_row(&mut reader, raw, indexed.then_some(limit))?;
            if let Some(slot) = row.slot
                && std::mem::replace(&mut slots[slot as usize], true)
            {
                return Err(invalid(format!("duplicate Bedrock inventory slot {slot}")));
            }
            rows.push(row);
        }
        if reader.reader().position() != list.payload.end as u64 {
            return Err(invalid("invalid Bedrock inventory list payload"));
        }
        Ok(rows)
    }

    fn read_row<'a>(
        &self,
        reader: &mut DiskReader<'a>,
        raw: &'a [u8],
        slot_limit: Option<i8>,
    ) -> Result<NativeRow<'a>, Error> {
        let start = reader.reader().position() as usize;
        let (fields, end) = read_fields(reader)?;
        let bytes = &raw[start..=end];
        let slot = if let Some(limit) = slot_limit {
            let slot = field(&fields, "Slot", BYTE_ID)?.reader(raw).get_i8()?;
            if !(0..limit).contains(&slot) {
                return Err(invalid(format!("invalid Bedrock inventory slot {slot}")));
            }
            Some(slot)
        } else {
            if fields.contains_key("Slot") {
                return Err(invalid("positional Bedrock inventory item must omit Slot"));
            }
            None
        };
        let mut entry_reader = NbtReadHelperBedrockDisk::new(Cursor::new(bytes));
        let entry = NbtCompound::deserialize_content(&mut entry_reader)?;
        if entry.has("WasPickedUp") && entry.get_byte("WasPickedUp").is_none() {
            return Err(invalid("invalid Bedrock inventory WasPickedUp tag"));
        }
        let empty_shape = entry.is_empty()
            || (entry.get_string("Name") == Some("")
                && entry.get_byte("Count") == Some(0)
                && entry
                    .get("Damage")
                    .is_none_or(|value| value.extract_short() == Some(0))
                && fields.keys().all(|name| {
                    matches!(
                        name.as_str(),
                        "Name" | "Count" | "Damage" | "WasPickedUp" | "Slot"
                    )
                }));
        let item = stack(&NbtTag::Compound(entry), self.terrain, self.items).map_err(invalid)?;
        if item.is_none() && !empty_shape {
            return Err(invalid("unsupported Bedrock empty item metadata"));
        }
        let count = if item.is_some() {
            Some(field(&fields, "Count", BYTE_ID)?.payload.start - start)
        } else {
            None
        };
        Ok(NativeRow {
            bytes,
            slot,
            count,
            item,
        })
    }

    fn write_row(&self, item: Option<&ItemStack>, slot: Option<i8>) -> Result<Vec<u8>, Error> {
        let mut entry = if let Some(item) = item {
            let mut entry = new_bedrock_stack(item, self.items).map_err(invalid)?;
            if let Some(block) = Block::from_item_id(item.item.id)
                .filter(|block| block.name == item.item.registry_key)
            {
                entry.put_compound("Block", self.blocks.compound(block.default_state.id)?);
            }
            if item.get_max_damage().is_some() && item.get_damage() == 0 {
                let mut tag = entry.get_compound("tag").cloned().unwrap_or_default();
                tag.put_int("Damage", 0);
                entry.put_compound("tag", tag);
            }
            entry.put_byte(
                "Count",
                i8::try_from(item.item_count).map_err(|_| invalid("invalid Bedrock item count"))?,
            );
            entry.put_byte("WasPickedUp", 0);
            entry
        } else {
            let mut entry = NbtCompound::new();
            if slot.is_some() {
                entry.put_string("Name", String::new());
                entry.put_byte("Count", 0);
                entry.put_short("Damage", 0);
                entry.put_byte("WasPickedUp", 0);
            }
            entry
        };
        if let Some(slot) = slot {
            entry.put_byte("Slot", slot);
        }
        let decoded =
            stack(&NbtTag::Compound(entry.clone()), self.terrain, self.items).map_err(invalid)?;
        if !equal(decoded.as_ref(), item) {
            return Err(invalid(
                "player item has no reversible Bedrock representation",
            ));
        }
        let mut bytes = Vec::new();
        entry.serialize_content(&mut NbtWriteHelperBedrockDisk::new(&mut bytes))?;
        Ok(bytes)
    }
}

fn list_bytes<'a>(rows: impl ExactSizeIterator<Item = &'a [u8]>) -> Result<Vec<u8>, Error> {
    let mut bytes = Vec::new();
    let mut writer = NbtWriteHelperBedrockDisk::new(&mut bytes);
    writer.write_u8(COMPOUND_ID)?;
    writer.write_i32(
        i32::try_from(rows.len()).map_err(|_| invalid("too many Bedrock inventory entries"))?,
    )?;
    for row in rows {
        writer.write_slice(row)?;
    }
    Ok(bytes)
}

fn patch_list(
    patches: &mut Patches,
    raw: &[u8],
    field: Option<&Field>,
    name: &str,
    payload: Vec<u8>,
) -> Result<(), Error> {
    if let Some(field) = field {
        patch(patches, raw, field.payload.clone(), payload);
    } else {
        let mut tagged = Vec::new();
        let mut writer = NbtWriteHelperBedrockDisk::new(&mut tagged);
        writer.write_u8(LIST_ID)?;
        writer.write_string(name)?;
        writer.write_slice(&payload)?;
        let end = raw.len() - 1;
        patch(patches, raw, end..end, tagged);
    }
    Ok(())
}

fn without_slot(row: &[u8]) -> Result<Vec<u8>, Error> {
    let mut reader = NbtReadHelperBedrockDisk::new(Cursor::new(row));
    let (fields, _) = read_fields(&mut reader)?;
    let slot = field(&fields, "Slot", BYTE_ID)?;
    let mut mirror = Vec::with_capacity(row.len() - (slot.payload.end - slot.start));
    mirror.extend_from_slice(&row[..slot.start]);
    mirror.extend_from_slice(&row[slot.payload.end..]);
    Ok(mirror)
}

#[cfg(test)]
mod tests;
