use std::{
    collections::{HashMap, HashSet},
    io::Cursor,
};

use sculith_data::{
    Block, BlockStateId,
    block_properties::{ChestLikeProperties, ChestType},
    recipes::CookingRecipeKind,
};
use sculith_nbt::{
    Nbt,
    compound::NbtCompound,
    deserializer::{NbtReadHelper, NbtReadHelperBedrockDisk},
    tag::NbtTag,
};
use sculith_util::math::{position::BlockPos, vector2::Vector2};

use super::{
    Error, ImportStats, MAX_TABLE_BLOCK_BYTES, invalid, spawners, terrain::TerrainRegistry,
};
use crate::chunk::ChunkData;

mod cooking;
mod items;
mod paired_chests;
pub(super) use cooking::validate_export as validate_cooking_export;
pub(super) use items::{
    StorageItemRegistry, convert_stack, item_registry, new_bedrock_stack, read_import_registry,
    read_sculith_stack, write_item_version,
};
pub(super) use paired_chests::has_pair_fields;

pub(super) const SLOTS: usize = 27;

pub(super) struct SavedContainer {
    block: &'static Block,
    id: &'static str,
    pub(super) slots: usize,
    pub(super) cooking: Option<CookingRecipeKind>,
}

impl SavedContainer {
    const CHEST: Self = Self {
        block: &Block::CHEST,
        id: "minecraft:chest",
        slots: SLOTS,
        cooking: None,
    };

    pub(super) fn from_bedrock_name(name: &str) -> Option<Self> {
        let (block, id, cooking) = match name {
            "Chest" => return Some(Self::CHEST),
            "Barrel" => (&Block::BARREL, "minecraft:barrel", None),
            "Furnace" => (
                &Block::FURNACE,
                "minecraft:furnace",
                Some(CookingRecipeKind::Smelting),
            ),
            "BlastFurnace" => (
                &Block::BLAST_FURNACE,
                "minecraft:blast_furnace",
                Some(CookingRecipeKind::Blasting),
            ),
            "Smoker" => (
                &Block::SMOKER,
                "minecraft:smoker",
                Some(CookingRecipeKind::Smoking),
            ),
            _ => return None,
        };
        let slots = if cooking.is_some() { 3 } else { SLOTS };
        Some(Self {
            block,
            id,
            slots,
            cooking,
        })
    }

    pub(super) fn check_single_block(
        &self,
        chunk: &ChunkData,
        position: BlockPos,
    ) -> Result<(), String> {
        check_single_container(chunk, self.block, position)
    }
}

struct SavedBlockEntities {
    records: Vec<(NbtCompound, Option<BlockPos>)>,
    positions: HashMap<BlockPos, usize>,
}

impl SavedBlockEntities {
    fn decode(bytes: &[u8]) -> Result<Self, Error> {
        if bytes.len() > MAX_TABLE_BLOCK_BYTES {
            return Err(invalid("oversized Bedrock block-entity record"));
        }
        let mut reader = NbtReadHelperBedrockDisk::new(Cursor::new(bytes));
        let mut positions = HashMap::new();
        let mut records = Vec::new();
        while reader.reader().position() < bytes.len() as u64 {
            let saved = Nbt::read(&mut reader)?.root_tag;
            let position = position(&saved);
            if let Some(position) = position
                && positions.insert(position, records.len()).is_some()
            {
                return Err(invalid(format!("duplicate block entity at {position}")));
            }
            records.push((saved, position));
        }

        Ok(Self { records, positions })
    }

    fn get(&self, position: BlockPos) -> Option<&NbtCompound> {
        self.positions
            .get(&position)
            .map(|&index| &self.records[index].0)
    }
}

pub(super) fn block_entity_at(
    bytes: &[u8],
    position: BlockPos,
) -> Result<Option<NbtCompound>, Error> {
    let mut saved = SavedBlockEntities::decode(bytes)?;
    Ok(saved
        .positions
        .get(&position)
        .map(|&index| saved.records.swap_remove(index).0))
}

pub(super) fn import_record(
    bytes: &[u8],
    chunk: &mut ChunkData,
    terrain: &TerrainRegistry,
    items: &StorageItemRegistry,
    stats: &mut ImportStats,
    mut read_neighbor: impl FnMut(BlockPos) -> Result<Option<(NbtCompound, BlockStateId)>, Error>,
) -> Result<bool, Error> {
    let saved_entities = SavedBlockEntities::decode(bytes)?;
    let mut merged = HashSet::new();
    let mut complete = true;
    let own_column = Vector2::new(chunk.x, chunk.z);
    for (saved, position) in &saved_entities.records {
        let kind = saved.get_string("id").unwrap_or("<missing id>");
        let position = *position;
        if items.supports_paired_chests()
            && kind == "Chest"
            && has_pair_fields(saved)
            && let Some(position) = position
        {
            if merged.contains(&position) {
                continue;
            }
            let linked = read_container_block(chunk, &Block::CHEST, position).and_then(|state| {
                paired_chests::paired_position(saved, position).map(|pair| (pair, state))
            });
            let neighbor = match linked {
                Ok((pair, _))
                    if pair.chunk_position() != own_column
                        && items.supports_cross_chunk_chests() =>
                {
                    read_neighbor(pair)?
                }
                _ => None,
            };
            let paired = linked.and_then(|(pair, state)| {
                let (partner, partner_state) = if pair.chunk_position() == own_column {
                    let partner = saved_entities
                        .get(pair)
                        .ok_or("missing paired chest record")?;
                    (partner, read_container_block(chunk, &Block::CHEST, pair)?)
                } else {
                    neighbor
                        .as_ref()
                        .map(|(partner, state)| (partner, *state))
                        .ok_or("missing compatible paired chest in adjacent chunk")?
                };
                paired_chests::convert(
                    paired_chests::SavedHalf {
                        record: saved,
                        position,
                        state,
                    },
                    paired_chests::SavedHalf {
                        record: partner,
                        position: pair,
                        state: partner_state,
                    },
                    terrain,
                    items,
                )
            });
            match paired {
                Ok(halves) => {
                    for half in halves
                        .into_iter()
                        .filter(|half| half.position.chunk_position() == own_column)
                    {
                        let BlockPos(pos) = half.position;
                        chunk.section.set_block_absolute_y(
                            pos.x.rem_euclid(16) as usize,
                            pos.y,
                            pos.z.rem_euclid(16) as usize,
                            half.state,
                        );
                        insert_block_entity(chunk, half.position, half.entity);
                        merged.insert(half.position);
                        stats.containers_imported += 1;
                    }
                }
                Err(reason) => {
                    stats.skip_block_entity(kind, Some(position), reason);
                    complete = false;
                }
            }
            continue;
        }
        match convert_single_record(saved, kind, position, chunk, terrain, items) {
            Ok((position, entity)) => {
                insert_block_entity(chunk, position, entity);
                if kind == spawners::BEDROCK_ID {
                    stats.spawners_imported += 1;
                } else {
                    stats.containers_imported += 1;
                }
            }
            Err(reason) => {
                stats.skip_block_entity(kind, position, reason);
                complete = false;
            }
        }
    }
    Ok(complete)
}

fn convert_single_record(
    saved: &NbtCompound,
    kind: &str,
    position: Option<BlockPos>,
    chunk: &ChunkData,
    terrain: &TerrainRegistry,
    items: &StorageItemRegistry,
) -> Result<(BlockPos, NbtCompound), String> {
    if kind == spawners::BEDROCK_ID && items.supports_spawner_state() {
        let position = position.ok_or("invalid spawner coordinates")?;
        check_spawner_block(chunk, position)?;
        let entity = spawners::import(saved, position)?;
        return Ok((position, entity));
    }
    let container = SavedContainer::from_bedrock_name(kind)
        .filter(|container| container.cooking.is_none() || items.supports_cooking_inventories())
        .ok_or("unsupported block entity type")?;
    let position = position.ok_or("invalid container coordinates")?;
    let entity = convert_container(saved, &container, position, chunk, terrain, items)?;
    Ok((position, entity))
}

fn insert_block_entity(chunk: &mut ChunkData, position: BlockPos, entity: NbtCompound) {
    chunk
        .pending_block_entities
        .get_mut()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(position, entity);
}

pub(super) fn position(saved: &NbtCompound) -> Option<BlockPos> {
    Some(BlockPos::new(
        saved.get_int("x")?,
        saved.get_int("y")?,
        saved.get_int("z")?,
    ))
}

pub(super) fn check_paired_chest_state(
    original: &ChunkData,
    shared: &ChunkData,
    position: BlockPos,
) -> Result<(), String> {
    let before = read_container_block(original, &Block::CHEST, position)?;
    let after = read_container_block(shared, &Block::CHEST, position)?;
    if before != after {
        return Err("paired chest state changed".into());
    }
    Ok(())
}

pub(super) fn check_spawner_block(chunk: &ChunkData, position: BlockPos) -> Result<(), String> {
    read_container_block(chunk, &Block::SPAWNER, position).map(drop)
}

fn read_container_block(
    chunk: &ChunkData,
    expected: &'static Block,
    position: BlockPos,
) -> Result<BlockStateId, String> {
    let BlockPos(pos) = position;
    if (pos.x.div_euclid(16), pos.z.div_euclid(16)) != (chunk.x, chunk.z) {
        return Err("container coordinates are outside its chunk".into());
    }
    let min_y = chunk.section.min_y;
    let max_y = min_y + 16 * chunk.section.count as i32;
    if !(min_y..max_y).contains(&pos.y) {
        return Err("container height is outside the world".into());
    }
    let state = chunk
        .section
        .get_block_absolute_y(
            pos.x.rem_euclid(16) as usize,
            pos.y,
            pos.z.rem_euclid(16) as usize,
        )
        .ok_or("container height is outside the world")?;
    if Block::from_state_id(state).id != expected.id {
        return Err("block state does not match the container type".into());
    }
    Ok(state)
}

fn check_single_container(
    chunk: &ChunkData,
    expected: &'static Block,
    position: BlockPos,
) -> Result<(), String> {
    let state = read_container_block(chunk, expected, position)?;
    if expected.id == Block::CHEST.id
        && ChestLikeProperties::from_state_id(state).r#type != ChestType::Single
    {
        return Err("only single chests are supported".into());
    }
    Ok(())
}

fn convert_container(
    saved: &NbtCompound,
    container: &SavedContainer,
    position: BlockPos,
    chunk: &ChunkData,
    terrain: &TerrainRegistry,
    items: &StorageItemRegistry,
) -> Result<NbtCompound, String> {
    container.check_single_block(chunk, position)?;
    convert_contents(saved, container, position, terrain, items, false)
}

fn convert_contents(
    saved: &NbtCompound,
    container: &SavedContainer,
    position: BlockPos,
    terrain: &TerrainRegistry,
    items: &StorageItemRegistry,
    paired: bool,
) -> Result<NbtCompound, String> {
    let BlockPos(pos) = position;
    if let Some(field) = saved
        .child_tags
        .keys()
        .filter(|field| match field.as_ref() {
            "id" | "x" | "y" | "z" | "Items" | "BlockEntityVersion" | "Findable" | "isMovable" => {
                false
            }
            "CustomName" => !items.supports_named_containers(),
            "pairx" | "pairz" | "pairlead" => !paired,
            "BurnDuration" | "BurnTime" | "CookTime" | "StoredXPInt" => container.cooking.is_none(),
            _ => true,
        })
        .min()
    {
        return Err(format!("unsupported container field {field:?}"));
    }
    if !matches!(
        saved.get("BlockEntityVersion"),
        None | Some(NbtTag::Byte(0) | NbtTag::Short(0) | NbtTag::Int(0))
    ) {
        return Err("unsupported block entity version".into());
    }
    let source_items = match saved.get("Items") {
        None => &[][..],
        Some(NbtTag::List(items)) => items.as_slice(),
        Some(_) => return Err("invalid Items list".into()),
    };
    let mut used = [false; SLOTS];
    let mut converted = Vec::with_capacity(source_items.len().min(container.slots));
    let mut cooking_input = None;
    for item in source_items {
        let source = item
            .extract_compound()
            .ok_or("invalid item in Items list")?;
        let slot = source
            .get_byte("Slot")
            .and_then(|slot| usize::try_from(slot).ok())
            .filter(|&slot| slot < container.slots)
            .ok_or("invalid item slot")?;
        if std::mem::replace(&mut used[slot], true) {
            return Err(format!("duplicate slot {slot}"));
        }
        let stack = convert_stack(source, terrain, items)
            .map_err(|error| format!("slot {slot}: {error}"))?;
        if slot == 0 {
            cooking_input = Some(stack.item);
        }
        let mut entry = NbtCompound::new();
        entry.put_byte("Slot", slot as i8);
        stack.write_item_stack(&mut entry);
        converted.push(NbtTag::Compound(entry));
    }
    let mut entity = NbtCompound::new();
    entity.put_string("id", container.id.to_owned());
    entity.put_int("x", pos.x);
    entity.put_int("y", pos.y);
    entity.put_int("z", pos.z);
    if let Some(name) = saved.get("CustomName") {
        let name = name.extract_string().ok_or("invalid container name")?;
        if u16::try_from(sculith_nbt::cesu8::to_java_cesu8(name).len()).is_err() {
            return Err("container name is too long for Java NBT".into());
        }
        entity.put_string("CustomName", name.to_owned());
    }
    if !converted.is_empty() {
        entity.put_list("Items", converted);
    }
    if let Some(kind) = &container.cooking {
        cooking::write_metadata(saved, &mut entity, kind, cooking_input)?;
    }
    Ok(entity)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn imports_spawner_only_at_its_matching_block() -> Result<(), Error> {
        let mut chunk = ChunkData::empty(1, -1);
        let position = BlockPos::new(17, -60, -1);
        let wrong_block = BlockPos::new(18, -60, -1);
        let other_column = BlockPos::new(17, -60, 15);
        chunk
            .section
            .set_block_absolute_y(1, -60, 15, Block::SPAWNER.default_state.id);
        let mut raw = Vec::new();
        for position in [position, wrong_block, other_column] {
            let mut native = NbtCompound::new();
            native.put_string("id", spawners::BEDROCK_ID.into());
            native.put_string("EntityIdentifier", "minecraft:spider".into());
            native.put_int("x", position.0.x);
            native.put_int("y", position.0.y);
            native.put_int("z", position.0.z);
            for (field, value) in [
                ("Delay", 20),
                ("MinSpawnDelay", 200),
                ("MaxSpawnDelay", 800),
                ("SpawnCount", 4),
                ("SpawnRange", 4),
                ("MaxNearbyEntities", 6),
                ("RequiredPlayerRange", 16),
            ] {
                native.put_short(field, value);
            }
            Nbt::from(native).write_to_writer_bedrock_disk(&mut raw)?;
        }

        let terrain = TerrainRegistry::load()?;
        let mut stats = ImportStats::default();
        assert!(!import_record(
            &raw,
            &mut chunk,
            &terrain,
            &item_registry(),
            &mut stats,
            |_| Ok(None)
        )?);
        assert_eq!(stats.spawners_imported, 1);
        assert_eq!(stats.containers_imported, 0);
        assert_eq!(stats.block_entities_skipped, 2);
        assert_eq!(
            stats
                .skipped_block_entity_examples
                .iter()
                .map(|entry| entry.position)
                .collect::<Vec<_>>(),
            [Some(wrong_block), Some(other_column)],
        );

        let pending = chunk
            .pending_block_entities
            .get_mut()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert_eq!(pending.len(), 1);
        assert_eq!(
            pending
                .get(&position)
                .and_then(|entity| entity.get_string("id")),
            Some("minecraft:mob_spawner")
        );
        assert_eq!(
            pending
                .get(&position)
                .and_then(|entity| entity.get_short("MinSpawnDelay")),
            Some(200)
        );
        Ok(())
    }
}
