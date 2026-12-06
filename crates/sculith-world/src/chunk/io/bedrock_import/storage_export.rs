use std::{
    fs::{self, DirEntry},
    io::{Cursor, ErrorKind},
    path::Path,
};

use bytes::Bytes;
use sculith_data::item_stack::ItemStack;
use sculith_nbt::{
    Nbt,
    compound::NbtCompound,
    deserializer::{NbtReadHelper, NbtReadHelperBedrockDisk},
    tag::NbtTag,
};
use sculith_util::math::{position::BlockPos, vector2::Vector2};

use super::{
    AnvilLevelInfo, AnvilRegion, BLOCK_ENTITY, ChunkData, DB, Error, GeneratorPolicy, ImportStats,
    MAX_TABLE_BLOCK_BYTES, RegionFile, SavedDimension, TerrainSource, automatic_spawn_column,
    bedrock_db_options, copy_database, ensure_absent, index_chunks, invalid, new_destination,
    players, read_level, region_chunk_index, spawners,
    storage::{self, SLOTS, StorageItemRegistry},
    terrain::{DiskBlockStates, TerrainRegistry, export_column_blocks},
    ticking_areas, update_spawn_height, use_default_spawn_height, world_state,
};
use crate::{
    chunk::{
        ChunkReadingError,
        format::{linear::LinearV2File, pump::PumpFile},
        io::converter::RegionFormat,
    },
    level::LevelFolder,
    world_info::{LevelData, WorldInfoReader},
};

/// Selects additional shared world state to write into the new Bedrock copy.
#[expect(
    clippy::struct_excessive_bools,
    reason = "each flag selects an independent group of world data"
)]
#[derive(Clone, Copy, Debug, Default)]
pub struct StorageExportOptions {
    pub include_block_edits: bool,
    pub include_world_state: bool,
    pub include_ticking_areas: bool,
    pub include_spawner_state: bool,
}

/// Selects the player records and optionally their 36 inventory slots and hotbar selection.
#[derive(Clone, Copy, Debug)]
pub struct PlayerExportOptions<'a> {
    pub player_map: &'a Path,
    pub include_inventory: bool,
}

/// Groups the item slots that a mapped player export writes together.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlayerInventoryScope {
    Carried,
    Full,
}

#[derive(Clone, Copy)]
struct MappedPlayerExport<'a> {
    player_map: &'a Path,
    inventory: Option<PlayerInventoryScope>,
}

#[derive(Debug)]
pub struct StorageExportStats {
    pub containers_checked: usize,
    pub inventories_updated: usize,
    pub spawners_checked: usize,
    pub spawners_updated: usize,
    pub preserved: ImportStats,
}

#[derive(Debug)]
pub struct WorldEditsExportStats {
    pub storage: StorageExportStats,
    pub block_columns_updated: usize,
    pub ticking_areas_written: Option<usize>,
}

/// Copies a stopped Bedrock world and updates the inventories of its supported containers
/// from the corresponding stopped Sculith world. The new copy is published after validation.
pub fn export_storage(
    bedrock_source: &Path,
    sculith_source: &Path,
    destination: &Path,
) -> Result<StorageExportStats, Error> {
    export_world(
        bedrock_source,
        sculith_source,
        destination,
        StorageExportOptions::default(),
    )
    .map(|report| report.storage)
}

/// Also copies supported block edits within existing native columns. Preserves the source
/// biomes, entities and metadata, and publishes the destination only after validation.
pub fn export_world_edits(
    bedrock_source: &Path,
    sculith_source: &Path,
    destination: &Path,
) -> Result<WorldEditsExportStats, Error> {
    export_world(
        bedrock_source,
        sculith_source,
        destination,
        StorageExportOptions {
            include_block_edits: true,
            ..StorageExportOptions::default()
        },
    )
}

/// Copies a stopped Bedrock template and applies the selected Sculith changes.
pub fn export_world(
    bedrock_source: &Path,
    sculith_source: &Path,
    destination: &Path,
    options: StorageExportOptions,
) -> Result<WorldEditsExportStats, Error> {
    export_world_copy(bedrock_source, sculith_source, destination, options, None)
        .map(|(report, _)| report)
}

/// Updates explicitly mapped player state in the template copy and reports the number of players.
pub fn export_world_with_players(
    bedrock_source: &Path,
    sculith_source: &Path,
    destination: &Path,
    options: StorageExportOptions,
    player_map: &Path,
) -> Result<(WorldEditsExportStats, usize), Error> {
    export_world_with_player_options(
        bedrock_source,
        sculith_source,
        destination,
        options,
        PlayerExportOptions {
            player_map,
            include_inventory: false,
        },
    )
}

/// Applies the selected player export options and reports the number of mapped players.
pub fn export_world_with_player_options(
    bedrock_source: &Path,
    sculith_source: &Path,
    destination: &Path,
    options: StorageExportOptions,
    players: PlayerExportOptions<'_>,
) -> Result<(WorldEditsExportStats, usize), Error> {
    export_world_copy(
        bedrock_source,
        sculith_source,
        destination,
        options,
        Some(MappedPlayerExport {
            player_map: players.player_map,
            inventory: players
                .include_inventory
                .then_some(PlayerInventoryScope::Carried),
        }),
    )
}

/// Copies mapped player state and the requested groups of item slots.
pub fn export_world_with_player_inventory(
    bedrock_source: &Path,
    sculith_source: &Path,
    destination: &Path,
    options: StorageExportOptions,
    player_map: &Path,
    scope: PlayerInventoryScope,
) -> Result<(WorldEditsExportStats, usize), Error> {
    export_world_copy(
        bedrock_source,
        sculith_source,
        destination,
        options,
        Some(MappedPlayerExport {
            player_map,
            inventory: Some(scope),
        }),
    )
}

fn export_world_copy(
    bedrock_source: &Path,
    sculith_source: &Path,
    destination: &Path,
    options: StorageExportOptions,
    player_options: Option<MappedPlayerExport<'_>>,
) -> Result<(WorldEditsExportStats, usize), Error> {
    let template = bedrock_source.canonicalize()?;
    let sculith = sculith_source.canonicalize()?;
    crate::data::checkpoint::SaveCheckpoint::require_materialized(&sculith)?;
    let destination = new_destination(destination, &template)?;
    if destination.starts_with(&sculith) {
        return Err(invalid("destination must be outside the Sculith world"));
    }
    let terrain = TerrainRegistry::load()?;
    let wants_block_states = options.include_block_edits
        || player_options.is_some_and(|players| players.inventory.is_some());
    let block_states = wants_block_states
        .then(|| DiskBlockStates::load(&terrain))
        .transpose()?;
    let items = storage::read_import_registry(&sculith)?;
    if options.include_spawner_state && !items.supports_spawner_state() {
        return Err(invalid(
            "spawner export requires a Sculith world imported with spawner support",
        ));
    }
    let mut template_info =
        read_level(&template, &terrain, GeneratorPolicy::NormalIfUnspecified)?.info;
    let sculith_info = AnvilLevelInfo.read_world_info(&sculith)?;
    if template_info.world_gen_settings.seed != sculith_info.world_gen_settings.seed {
        return Err(invalid("the Bedrock and Sculith world seeds differ"));
    }

    let staging = tempfile::tempdir_in(
        destination
            .parent()
            .ok_or_else(|| invalid("invalid destination"))?,
    )?;
    let output = staging.path().join("world");
    fs::create_dir(&output)?;
    for entry in fs::read_dir(&template)? {
        let entry = entry?;
        if entry.file_name() != "db" {
            copy_world_entry(&entry, &output)?;
        }
    }
    // Compare automatic Y to the height the original Bedrock terrain would have imported.
    let resolve_spawn = options.include_world_state
        && automatic_spawn_column(&template_info).is_some()
        && (template_info.spawn_x, template_info.spawn_z)
            == (sculith_info.spawn_x, sculith_info.spawn_z);
    let database = output.join("db");
    copy_database(&template.join("db"), &database)?;
    let db = DB::open(database, bedrock_db_options())?;
    let players_selected = player_options.map_or(Ok(0), |options| {
        let inventory = block_states
            .as_ref()
            .zip(options.inventory)
            .map(|(blocks, scope)| (&terrain, &items, blocks, scope));
        players::export_selected(&db, &sculith, options.player_map, inventory)
    })?;
    let mut report = export_columns(
        &db,
        &sculith,
        &terrain,
        &items,
        block_states
            .as_ref()
            .filter(|_| options.include_block_edits),
        resolve_spawn.then_some(&mut template_info),
        options.include_spawner_state,
    )?;
    if options.include_world_state {
        if resolve_spawn {
            use_default_spawn_height(&mut template_info);
        }
        world_state::export(&output, &sculith, &template_info, &sculith_info)?;
    }
    if options.include_ticking_areas {
        report.ticking_areas_written = Some(ticking_areas::export(&db, &sculith)?);
    }
    if !options.include_block_edits
        && !options.include_world_state
        && !options.include_ticking_areas
        && report.storage.containers_checked == 0
        && report.storage.spawners_checked == 0
        && players_selected == 0
    {
        let message = if options.include_spawner_state {
            "the Bedrock world contains no supported storage containers or mob spawners"
        } else {
            "the Bedrock world contains no supported storage containers"
        };
        return Err(invalid(message));
    }
    db.close()?;
    ensure_absent(&destination)?;
    fs::rename(output, destination)?;
    Ok((report, players_selected))
}

fn export_columns(
    db: &DB,
    sculith: &Path,
    terrain: &TerrainRegistry,
    items: &StorageItemRegistry,
    block_states: Option<&DiskBlockStates>,
    mut template_spawn: Option<&mut LevelData>,
    include_spawner_state: bool,
) -> Result<WorldEditsExportStats, Error> {
    let mut preserved = ImportStats::default();
    let regions = index_chunks(db, &mut preserved, None, None, Err)?;
    let source = TerrainSource::new(db, terrain, items);
    let mut inventories_updated = 0;
    let mut spawners_updated = 0;
    let mut block_columns_updated = 0;
    for ((dimension, rx, rz), columns) in regions {
        let region_pos = Vector2::new(rx, rz);
        let folders = LevelFolder::for_dimension(sculith.to_path_buf(), &dimension.target());
        let mut region = None;
        for ((x, z), sections) in columns {
            let pos = Vector2::new(x, z);
            let mut key = [0; 13];
            let tag = dimension.write_column_prefix(pos, &mut key);
            key[tag] = BLOCK_ENTITY;
            let key = &key[..=tag];
            let record = source.get(key)?;
            let spawn = template_spawn.as_deref_mut().filter(|info| {
                dimension == SavedDimension::Overworld && automatic_spawn_column(info) == Some(pos)
            });
            if record.is_none() && block_states.is_none() && spawn.is_none() {
                continue;
            }
            let containers_before = preserved.containers_imported;
            let spawners_before = preserved.spawners_imported;
            let original = source
                .read_chunk(dimension, pos, sections, &mut preserved)
                .map_err(|error| dimension.chunk_error(pos, error))?;
            if let Some(info) = spawn {
                update_spawn_height(info, &original);
            }
            let has_selected_entities = preserved.containers_imported != containers_before
                || (include_spawner_state && preserved.spawners_imported != spawners_before);
            if !has_selected_entities && block_states.is_none() {
                continue;
            }
            let shared = read_storage_chunk(&mut region, &folders.region_folder, region_pos, pos)
                .map_err(|error| dimension.chunk_error(pos, error))?;
            if let Some(states) = block_states {
                let edited =
                    export_column_blocks(db, dimension, &original, &shared, states, terrain)
                        .map_err(|error| dimension.chunk_error(pos, error))?;
                block_columns_updated += usize::from(edited);
            }
            if has_selected_entities && let Some(record) = record {
                let (updated, edits) = export_record(
                    &record,
                    &original,
                    &shared,
                    terrain,
                    items,
                    include_spawner_state,
                )
                .map_err(|error| dimension.chunk_error(pos, error))?;
                if edits.inventories != 0 || edits.spawners != 0 {
                    db.put(key, &updated)?;
                    inventories_updated += edits.inventories;
                    spawners_updated += edits.spawners;
                }
            }
        }
    }
    Ok(WorldEditsExportStats {
        block_columns_updated,
        ticking_areas_written: None,
        storage: StorageExportStats {
            containers_checked: preserved.containers_imported,
            inventories_updated,
            spawners_checked: if include_spawner_state {
                preserved.spawners_imported
            } else {
                0
            },
            spawners_updated,
            preserved,
        },
    })
}

enum StorageRegion {
    Anvil(AnvilRegion),
    Linear(LinearV2File),
    Pump(PumpFile),
}

impl StorageRegion {
    fn open(folder: &Path, region: Vector2<i32>) -> Result<Self, Error> {
        let mut source = None;
        for format in [
            RegionFormat::Anvil,
            RegionFormat::Linear,
            RegionFormat::Pump,
        ] {
            let path = folder.join(format.file_name(region));
            match fs::metadata(&path) {
                Ok(metadata) if metadata.is_file() => {
                    if source.replace((format, path)).is_some() {
                        return Err(invalid("multiple Sculith formats for the matching region"));
                    }
                }
                Ok(_) => return Err(invalid(format!("not a region file: {}", path.display()))),
                Err(error) if error.kind() == ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
        }
        let (format, path) = source.ok_or_else(|| invalid("missing matching Sculith chunk"))?;
        Ok(match format {
            RegionFormat::Anvil => Self::Anvil(AnvilRegion::open_read_only(&path, region)?),
            RegionFormat::Linear => Self::Linear(LinearV2File::open(&path, region)?),
            RegionFormat::Pump => Self::Pump(PumpFile::open_read_only(&path, region)?),
        })
    }

    fn read_chunk(&self, pos: Vector2<i32>) -> Result<ChunkData, Error> {
        let index = region_chunk_index(pos);
        let bytes = match self {
            Self::Anvil(region) => decode_storage_chunk(region, index),
            Self::Linear(region) => decode_storage_chunk(region, index),
            Self::Pump(region) => decode_storage_chunk(region, index),
        }?;
        ChunkData::internal_from_bytes(&bytes, pos)
            .map_err(|error| Error::Read(ChunkReadingError::ParsingError(error)))
    }
}

fn decode_storage_chunk<R: RegionFile>(region: &R, index: usize) -> Result<Bytes, Error> {
    let raw = region
        .read_chunk(index)?
        .ok_or_else(|| invalid("missing matching Sculith chunk"))?;
    Ok(R::decode_chunk(raw)?)
}

fn read_storage_chunk(
    region: &mut Option<StorageRegion>,
    folder: &Path,
    region_pos: Vector2<i32>,
    pos: Vector2<i32>,
) -> Result<ChunkData, Error> {
    let region = match region {
        Some(region) => region,
        pending => pending.insert(StorageRegion::open(folder, region_pos)?),
    };
    region.read_chunk(pos)
}

fn copy_world_entry(entry: &DirEntry, output: &Path) -> Result<(), Error> {
    let destination = output.join(entry.file_name());
    let kind = entry.file_type()?;
    if kind.is_dir() {
        fs::create_dir(&destination)?;
        for child in fs::read_dir(entry.path())? {
            copy_world_entry(&child?, &destination)?;
        }
    } else if kind.is_file() {
        fs::copy(entry.path(), destination)?;
    } else {
        return Err(invalid("the Bedrock world contains a non-regular file"));
    }
    Ok(())
}

#[derive(Debug, Default)]
pub(super) struct RecordEdits {
    pub(super) inventories: usize,
    pub(super) spawners: usize,
}

pub(super) fn export_record(
    raw: &[u8],
    original: &ChunkData,
    shared: &ChunkData,
    terrain: &TerrainRegistry,
    items: &StorageItemRegistry,
    include_spawner_state: bool,
) -> Result<(Vec<u8>, RecordEdits), Error> {
    let baseline = original
        .pending_block_entities
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let entities = shared
        .pending_block_entities
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut reader = NbtReadHelperBedrockDisk::new(Cursor::new(raw));
    let mut output = Vec::with_capacity(raw.len());
    let mut edits = RecordEdits::default();
    let mut offset = 0;
    while offset < raw.len() {
        let mut saved = Nbt::read(&mut reader)?;
        let end = reader.reader().position() as usize;
        let is_spawner = saved.get_string("id") == Some(spawners::BEDROCK_ID);
        let origin = storage::position(&saved)
            .filter(|_| !is_spawner || include_spawner_state)
            .and_then(|pos| baseline.get(&pos).map(|entity| (pos, entity)));
        if let Some((position, previous)) = origin {
            let kind = if is_spawner { "spawner" } else { "container" };
            let current = entities
                .get(&position)
                .ok_or_else(|| invalid(format!("missing Sculith {kind} at {position}")))?;
            let invalid_entity =
                |reason| invalid(format!("Sculith {kind} at {position} ({reason})"));
            let changed = if is_spawner {
                storage::check_spawner_block(shared, position).map_err(invalid_entity)?;
                spawners::update(&mut saved.root_tag, previous, current).map_err(invalid_entity)?
            } else {
                if storage::has_pair_fields(&saved) {
                    storage::check_paired_chest_state(original, shared, position)
                        .map_err(invalid_entity)?;
                }
                replace_slots(
                    &mut saved.root_tag,
                    previous,
                    current,
                    shared,
                    position,
                    terrain,
                    items,
                )
                .map_err(invalid_entity)?
            };
            if changed {
                saved.write_to_writer_bedrock_disk(&mut output)?;
                if is_spawner {
                    edits.spawners += 1;
                } else {
                    edits.inventories += 1;
                }
                offset = end;
                continue;
            }
        }
        // Preserve unsupported and unchanged compounds, including their original tag encoding.
        output.extend_from_slice(&raw[offset..end]);
        offset = end;
    }
    if output.len() > MAX_TABLE_BLOCK_BYTES {
        return Err(invalid("oversized exported Bedrock block-entity record"));
    }
    Ok((output, edits))
}

fn replace_slots(
    saved: &mut NbtCompound,
    previous: &NbtCompound,
    current: &NbtCompound,
    shared: &ChunkData,
    position: BlockPos,
    terrain: &TerrainRegistry,
    items: &StorageItemRegistry,
) -> Result<bool, String> {
    let kind = saved
        .get_string("id")
        .ok_or("missing Bedrock container type")?;
    let container =
        storage::SavedContainer::from_bedrock_name(kind).ok_or("unsupported block entity type")?;
    if !storage::has_pair_fields(saved) {
        container.check_single_block(shared, position)?;
    }
    if current.get_string("id") != previous.get_string("id") {
        return Err("container type changed".into());
    }
    if let Some(field) = current
        .child_tags
        .iter()
        .filter_map(|(field, value)| match field.as_ref() {
            "id" | "x" | "y" | "z" | "Items" => None,
            "keepPacked" if matches!(value, NbtTag::Byte(0)) => None,
            "CustomName" if items.supports_named_containers() => None,
            "lit_total_time" | "lit_time_remaining" | "cooking_total_time"
            | "cooking_time_spent" | "RecipesUsed"
                if container.cooking.is_some() =>
            {
                None
            }
            _ => Some(field),
        })
        .min()
    {
        return Err(format!("unsupported Sculith container field {field:?}"));
    }
    if previous.get("CustomName") != current.get("CustomName") {
        return Err("container name changed".into());
    }
    let before = java_slots(previous, items, container.slots)?;
    let after = java_slots(current, items, container.slots)?;
    let unchanged = before
        .iter()
        .zip(&after)
        .all(|(before, after)| match (before, after) {
            (Some(before), Some(after)) => before.are_equal(after),
            (None, None) => true,
            _ => false,
        });
    if let Some(kind) = &container.cooking {
        let input = after[0].as_ref().map(|stack| stack.item);
        storage::validate_cooking_export(previous, current, kind, input, !unchanged)?;
    }
    if unchanged {
        return Ok(false);
    }
    let existing = saved.get_list("Items").unwrap_or_default();
    let mut encoded = Vec::new();
    for (slot, stack) in after.into_iter().enumerate() {
        let Some(stack) = stack else { continue };
        let prototype = existing
            .iter()
            .filter_map(NbtTag::extract_compound)
            .filter_map(|entry| {
                let index = usize::try_from(entry.get_byte("Slot")?).ok()?;
                let old = before.get(index)?.as_ref()?;
                old.are_items_and_components_equal(&stack)
                    .then_some((entry, index))
            })
            .min_by_key(|&(_, index)| index != slot)
            .map(|(entry, _)| entry);
        let mut entry = match prototype {
            Some(prototype) => prototype.clone(),
            None => storage::new_bedrock_stack(&stack, items)?,
        };
        entry.put_byte("Slot", slot as i8);
        entry.put_byte("Count", stack.item_count as i8);
        let decoded = storage::convert_stack(&entry, terrain, items)?;
        if !decoded.are_equal(&stack) {
            return Err(format!("slot {slot} has no reversible Bedrock mapping"));
        }
        encoded.push(NbtTag::Compound(entry));
    }
    saved.put_list("Items", encoded);
    Ok(true)
}

fn java_slots(
    entity: &NbtCompound,
    items: &StorageItemRegistry,
    limit: usize,
) -> Result<[Option<ItemStack>; SLOTS], String> {
    let entries = match entity.get("Items") {
        None => &[][..],
        Some(NbtTag::List(items)) => items.as_slice(),
        Some(_) => return Err("invalid Sculith Items list".into()),
    };
    let mut slots = [const { None }; SLOTS];
    for entry in entries {
        let entry = entry
            .extract_compound()
            .ok_or("invalid item in Sculith Items list")?;
        let slot = entry
            .get_byte("Slot")
            .and_then(|slot| usize::try_from(slot).ok())
            .filter(|&slot| slot < limit)
            .ok_or("invalid Sculith item slot")?;
        let stack = storage::read_sculith_stack(entry, items)
            .map_err(|error| format!("slot {slot}: {error}"))?;
        if slots[slot].replace(stack).is_some() {
            return Err(format!("duplicate Sculith item slot {slot}"));
        }
    }
    Ok(slots)
}
