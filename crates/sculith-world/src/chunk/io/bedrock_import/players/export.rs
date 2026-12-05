use std::{collections::BTreeMap, io::Cursor, ops::Range, path::Path};

use leveldb::DB;
use sculith_data::entity::EntityType;
use sculith_nbt::{
    BYTE_ID, COMPOUND_ID, END_ID, FLOAT_ID, INT_ID, LIST_ID, SHORT_ID, STRING_ID,
    compound::NbtCompound,
    deserializer::{NbtReadHelper, NbtReadHelperBedrockDisk},
    serializer::{NbtWriteHelper, NbtWriteHelperBedrockDisk},
    tag::NbtTag,
};
use uuid::Uuid;

use super::{
    Error, MAX_PLAYER_BYTES, PlayerDataStorage, ResolvedPlayerLink, SAVED_WORLD_ROOT,
    SavedDimension, StorageItemRegistry, TerrainRegistry, checked_experience, finite_floats,
    invalid, load_bytes, position_as_feet, resolve_links,
};
use crate::chunk::io::bedrock_import::{PlayerInventoryScope, terrain::DiskBlockStates};

mod inventory;

const ATTRIBUTES: [(&str, f32); 6] = [
    ("minecraft:player.level", 24_791.0),
    ("minecraft:player.experience", 1.0),
    ("minecraft:health", 20.0),
    ("minecraft:player.hunger", 20.0),
    ("minecraft:player.saturation", 20.0),
    ("minecraft:player.exhaustion", 20.0),
];

/// Applies mapped Sculith profiles to a private copy of the Bedrock database.
pub(in crate::chunk::io::bedrock_import) fn export_selected(
    db: &DB,
    sculith: &Path,
    map: &Path,
    inventory_registries: Option<(
        &TerrainRegistry,
        &StorageItemRegistry,
        &DiskBlockStates,
        PlayerInventoryScope,
    )>,
) -> Result<usize, Error> {
    let (links, _) = resolve_links(db, map)?;
    let selected = links.len();
    let store = PlayerDataStorage::without_creating_directory(sculith.join("players/data"), true);
    for ResolvedPlayerLink {
        source,
        uuid,
        record_key,
    } in links
    {
        let (found, saved) = store
            .load_player_data(&uuid)
            .map_err(|reason| invalid(format!("could not read Sculith player {uuid}: {reason}")))?;
        if !found {
            return Err(invalid(format!("missing Sculith player {uuid}")));
        }
        let profile = Profile::read(&saved, uuid)
            .map_err(|reason| invalid(format!("Sculith player {uuid}: {reason}")))?;
        let raw = load_bytes(db, &record_key)?;
        let inventory = inventory_registries.map(|(terrain, items, blocks, scope)| {
            inventory::InventoryProjection {
                saved: &saved,
                terrain,
                items,
                blocks,
                full: scope == PlayerInventoryScope::Full,
            }
        });
        if let Some(record) = update_record(&raw, &profile, inventory)
            .map_err(|reason| invalid(format!("Bedrock player {source:?}: {reason}")))?
        {
            db.put(record_key.as_bytes(), &record)?;
        }
    }
    Ok(selected)
}

struct Profile {
    dimension: SavedDimension,
    position: [f32; 3],
    rotation: [f32; 2],
    level: i32,
    progress: f32,
    vitals: [f32; 4],
}

impl Profile {
    fn read(saved: &NbtCompound, uuid: Uuid) -> Result<Self, String> {
        if saved.has("UUID") && saved.get_uuid("UUID") != Some(uuid) {
            return Err("invalid or mismatched saved UUID".into());
        }
        if saved
            .get(SAVED_WORLD_ROOT)
            .is_some_and(|field| field.extract_string() != Some(""))
        {
            return Err("the player must be saved in the primary world".into());
        }
        if saved.has("RootVehicle")
            || saved.get("SleepTimer").is_some_and(|field| {
                field
                    .extract_short()
                    .is_none_or(|timer| (1..=99).contains(&timer))
            })
            || saved
                .get("DeathTime")
                .is_some_and(|field| field.extract_short() != Some(0))
        {
            return Err("seated, sleeping, or dead players are unsupported".into());
        }
        let dimension = [
            SavedDimension::Overworld,
            SavedDimension::Nether,
            SavedDimension::End,
        ]
        .into_iter()
        .find(|dimension| saved.get_string("Dimension") == Some(dimension.target().minecraft_name))
        .ok_or("missing or unsupported player dimension")?;
        let coordinates: &[NbtTag; 3] = saved
            .get_list("Pos")
            .and_then(|values| values.try_into().ok())
            .ok_or("invalid player position")?;
        let mut position = [0.0; 3];
        for (axis, coordinate) in position.iter_mut().zip(coordinates) {
            *axis = coordinate
                .extract_double()
                .filter(|value| value.is_finite())
                .ok_or("invalid player position")?;
        }
        let [x, y, z] = position;
        let position = [
            x as f32,
            (y + f64::from(EntityType::PLAYER.eye_height)) as f32,
            z as f32,
        ];
        position_as_feet(position)?;
        let rotation = finite_floats(saved, "Rotation").ok_or("invalid player rotation")?;
        let (level, progress, total) =
            checked_experience(saved.get_int("XpLevel"), saved.get_float("XpP"))?;
        if saved.has("XpTotal") && saved.get_int("XpTotal") != Some(total) {
            return Err("saved XpTotal does not match XpLevel and XpP".into());
        }
        let health = saved_vital(saved, "Health")?;
        if health <= 0.0 {
            return Err("dead players are unsupported".into());
        }
        let hunger = saved
            .get_int("foodLevel")
            .filter(|value| (0..=20).contains(value))
            .ok_or("invalid foodLevel, expected 0 to 20")?;
        let vitals = [
            health,
            hunger as f32,
            saved_vital(saved, "foodSaturationLevel")?,
            saved_vital(saved, "foodExhaustionLevel")?,
        ];
        Ok(Self {
            dimension,
            position,
            rotation,
            level,
            progress,
            vitals,
        })
    }
}

fn saved_vital(saved: &NbtCompound, key: &str) -> Result<f32, String> {
    saved
        .get_float(key)
        .filter(|value| (0.0..=20.0).contains(value))
        .ok_or_else(|| format!("invalid {key}, expected 0 to 20"))
}

type DiskReader<'a> = NbtReadHelperBedrockDisk<Cursor<&'a [u8]>>;
type Fields = BTreeMap<String, Field>;
type Patches = Vec<(Range<usize>, Vec<u8>)>;

struct Field {
    tag: u8,
    start: usize,
    payload: Range<usize>,
}

impl Field {
    fn reader<'a>(&self, bytes: &'a [u8]) -> DiskReader<'a> {
        NbtReadHelperBedrockDisk::new(Cursor::new(&bytes[self.payload.clone()]))
    }
}

// Keep the exact native encoding of every field outside the selected payloads.
fn read_fields(reader: &mut DiskReader<'_>) -> Result<(Fields, usize), Error> {
    let mut fields = BTreeMap::new();
    loop {
        let start = reader.reader().position() as usize;
        let tag = reader.get_u8()?;
        if tag == END_ID {
            return Ok((fields, start));
        }
        let name = reader.get_string()?;
        let payload_start = reader.reader().position() as usize;
        NbtTag::skip_data(reader, tag)?;
        let payload = payload_start..reader.reader().position() as usize;
        if fields
            .insert(
                name.into_owned(),
                Field {
                    tag,
                    start,
                    payload,
                },
            )
            .is_some()
        {
            return Err(invalid("duplicate Bedrock player field"));
        }
    }
}

fn field<'a>(fields: &'a Fields, key: &str, tag: u8) -> Result<&'a Field, Error> {
    fields
        .get(key)
        .filter(|field| field.tag == tag)
        .ok_or_else(|| invalid(format!("missing or invalid Bedrock player field {key}")))
}

fn read_native_fields(raw: &[u8]) -> Result<Fields, Error> {
    if raw.len() > MAX_PLAYER_BYTES {
        return Err(invalid("oversized Bedrock player record"));
    }
    let mut reader = NbtReadHelperBedrockDisk::new(Cursor::new(raw));
    if reader.get_u8()? != COMPOUND_ID || !reader.get_string()?.is_empty() {
        return Err(invalid("expected an unnamed Bedrock player compound"));
    }
    let (fields, _) = read_fields(&mut reader)?;
    if reader.reader().position() != raw.len() as u64 {
        return Err(invalid("trailing bytes after Bedrock player compound"));
    }
    Ok(fields)
}

fn update_record(
    raw: &[u8],
    profile: &Profile,
    inventory: Option<inventory::InventoryProjection<'_>>,
) -> Result<Option<Vec<u8>>, Error> {
    let fields = read_native_fields(raw)?;
    if field(&fields, "identifier", STRING_ID)?
        .reader(raw)
        .get_string()?
        != "minecraft:player"
    {
        return Err(invalid(
            "Bedrock player identifier must be minecraft:player",
        ));
    }
    validate_native_pose(&fields, raw)?;
    let dimension = field(&fields, "DimensionId", INT_ID)?;
    SavedDimension::from_disk(dimension.reader(raw).get_i32()?)?;
    let (position, position_range) = float_list(&fields, raw, "Pos")?;
    position_as_feet(position).map_err(invalid)?;
    let (_, rotation_range) = float_list::<2>(&fields, raw, "Rotation")?;
    let level = field(&fields, "PlayerLevel", INT_ID)?;
    let progress = field(&fields, "PlayerLevelProgress", FLOAT_ID)?;
    let (native_level, native_progress, _) = checked_experience(
        Some(level.reader(raw).get_i32()?),
        Some(progress.reader(raw).get_f32()?),
    )
    .map_err(invalid)?;

    let mut patches = Patches::new();
    patch(
        &mut patches,
        raw,
        dimension.payload.clone(),
        (profile.dimension as i32).to_le_bytes().into(),
    );
    patch(
        &mut patches,
        raw,
        position_range,
        floats_bytes(profile.position),
    );
    patch(
        &mut patches,
        raw,
        rotation_range,
        floats_bytes(profile.rotation),
    );
    patch(
        &mut patches,
        raw,
        level.payload.clone(),
        profile.level.to_le_bytes().into(),
    );
    patch(
        &mut patches,
        raw,
        progress.payload.clone(),
        profile.progress.to_le_bytes().into(),
    );
    update_attributes(
        &fields,
        raw,
        (native_level as f32, native_progress),
        profile,
        &mut patches,
    )?;
    if let Some(inventory) = inventory {
        require_empty_list(&fields, raw, "PlayerUIItems")?;
        inventory::update_inventory(&fields, raw, inventory, &mut patches)?;
    }
    apply_patches(raw, patches)
}

fn validate_native_pose(fields: &Fields, raw: &[u8]) -> Result<(), Error> {
    for key in ["Dead", "Sleeping", "Sitting"] {
        if fields.contains_key(key) && field(fields, key, BYTE_ID)?.reader(raw).get_i8()? != 0 {
            return Err(invalid(
                "seated, sleeping, or dead Bedrock players are unsupported",
            ));
        }
    }
    if fields.contains_key("DeathTime")
        && field(fields, "DeathTime", SHORT_ID)?
            .reader(raw)
            .get_i16()?
            != 0
    {
        return Err(invalid("dead Bedrock players are unsupported"));
    }
    require_empty_list(fields, raw, "LinksTag")
}

fn require_empty_list(fields: &Fields, raw: &[u8], key: &str) -> Result<(), Error> {
    let Some(list) = fields.get(key) else {
        return Ok(());
    };
    let mut reader = list.reader(raw);
    if list.tag != LIST_ID
        || !matches!(reader.get_u8()?, END_ID | COMPOUND_ID)
        || reader.get_i32()? != 0
    {
        return Err(invalid(format!(
            "non-empty or invalid Bedrock player {key} list"
        )));
    }
    Ok(())
}

fn float_list<const N: usize>(
    fields: &Fields,
    raw: &[u8],
    key: &str,
) -> Result<([f32; N], Range<usize>), Error> {
    let list = field(fields, key, LIST_ID)?;
    let mut reader = list.reader(raw);
    if reader.get_u8()? != FLOAT_ID || reader.get_i32()? != N as i32 {
        return Err(invalid(format!("invalid Bedrock player {key} list")));
    }
    let start = list.payload.start + reader.reader().position() as usize;
    let mut values = [0.0; N];
    for value in &mut values {
        *value = reader.get_f32()?;
        if !value.is_finite() {
            return Err(invalid(format!("non-finite Bedrock player {key}")));
        }
    }
    Ok((values, start..list.payload.end))
}

fn floats_bytes<const N: usize>(values: [f32; N]) -> Vec<u8> {
    values.into_iter().flat_map(f32::to_le_bytes).collect()
}

fn update_attributes(
    fields: &Fields,
    raw: &[u8],
    native_xp: (f32, f32),
    profile: &Profile,
    patches: &mut Patches,
) -> Result<(), Error> {
    let attrs = field(fields, "Attributes", LIST_ID)?;
    let mut reader = NbtReadHelperBedrockDisk::new(Cursor::new(raw));
    reader.reader().set_position(attrs.payload.start as u64);
    let [health, hunger, saturation, exhaustion] = profile.vitals;
    let values = [
        profile.level as f32,
        profile.progress,
        health,
        hunger,
        saturation,
        exhaustion,
    ];
    let expected = [Some(native_xp.0), Some(native_xp.1), None, None, None, None];
    let mut seen = [false; ATTRIBUTES.len()];
    if reader.get_u8()? != COMPOUND_ID {
        return Err(invalid("invalid Bedrock player Attributes list"));
    }
    let count = reader.get_i32()?;
    for _ in 0..count {
        let (fields, end) = read_fields(&mut reader)?;
        let mut name_reader = field(&fields, "Name", STRING_ID)?.reader(raw);
        let name = name_reader.get_string()?;
        let Some(index) = ATTRIBUTES.iter().position(|(key, _)| *key == name.as_ref()) else {
            continue;
        };
        if std::mem::replace(&mut seen[index], true) {
            return Err(invalid(format!(
                "duplicate Bedrock player attribute {name}"
            )));
        }
        update_current(
            &fields,
            raw,
            end,
            ATTRIBUTES[index],
            expected[index],
            values[index],
            patches,
        )?;
    }
    if reader.reader().position() != attrs.payload.end as u64 {
        return Err(invalid("invalid Bedrock player Attributes length"));
    }
    if let Some((name, _)) = ATTRIBUTES
        .iter()
        .zip(seen)
        .find_map(|(attr, found)| (!found).then_some(attr))
    {
        return Err(invalid(format!("missing Bedrock player attribute {name}")));
    }
    Ok(())
}

fn update_current(
    fields: &Fields,
    raw: &[u8],
    end: usize,
    (name, max): (&str, f32),
    expected: Option<f32>,
    value: f32,
    patches: &mut Patches,
) -> Result<(), Error> {
    let base = field(fields, "Base", FLOAT_ID)?.reader(raw).get_f32()?;
    let min = field(fields, "DefaultMin", FLOAT_ID)?
        .reader(raw)
        .get_f32()?;
    let native_max = field(fields, "DefaultMax", FLOAT_ID)?
        .reader(raw)
        .get_f32()?;
    let current = fields.get("Current");
    let old = if current.is_some() {
        field(fields, "Current", FLOAT_ID)?.reader(raw).get_f32()?
    } else {
        base
    };
    let native_range = min..=native_max;
    let projected_range = 0.0..=max;
    if !min.is_finite()
        || !native_max.is_finite()
        || min > native_max
        || !native_range.contains(&base)
        || !native_range.contains(&old)
        || !native_range.contains(&value)
        || !projected_range.contains(&old)
        || !projected_range.contains(&value)
        || expected.is_some_and(|number| number.to_bits() != old.to_bits())
        || (name == "minecraft:health" && old <= 0.0)
    {
        return Err(invalid(format!(
            "unsupported Bedrock player attribute {name}"
        )));
    }
    require_empty_list(fields, raw, "Modifiers")?;
    if old.to_bits() == value.to_bits() {
        return Ok(());
    }

    // Bedrock omits Current when the effective value equals Base.
    if let Some(current) = current {
        if value.to_bits() == base.to_bits() {
            patch(patches, raw, current.start..current.payload.end, Vec::new());
        } else {
            patch(
                patches,
                raw,
                current.payload.clone(),
                value.to_le_bytes().into(),
            );
        }
    } else if value.to_bits() != base.to_bits() {
        let mut bytes = Vec::new();
        let mut writer = NbtWriteHelperBedrockDisk::new(&mut bytes);
        writer.write_u8(FLOAT_ID)?;
        writer.write_string("Current")?;
        writer.write_f32(value)?;
        patch(patches, raw, end..end, bytes);
    }
    Ok(())
}

fn patch(patches: &mut Patches, raw: &[u8], range: Range<usize>, bytes: Vec<u8>) {
    if raw[range.clone()] != bytes {
        patches.push((range, bytes));
    }
}

fn apply_patches(raw: &[u8], mut patches: Patches) -> Result<Option<Vec<u8>>, Error> {
    if patches.is_empty() {
        return Ok(None);
    }
    patches.sort_unstable_by_key(|(range, _)| range.start);
    let mut output = Vec::with_capacity(raw.len());
    let mut previous = 0;
    for (range, bytes) in patches {
        output.extend_from_slice(&raw[previous..range.start]);
        output.extend(bytes);
        previous = range.end;
    }
    output.extend_from_slice(&raw[previous..]);
    if output.len() > MAX_PLAYER_BYTES {
        return Err(invalid("oversized exported Bedrock player record"));
    }
    Ok(Some(output))
}

#[cfg(test)]
mod tests;
