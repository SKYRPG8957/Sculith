use sculith_data::entity::EntityType;
use sculith_nbt::{compound::NbtCompound, tag::NbtTag};
use sculith_util::math::position::BlockPos;

use super::storage;

pub(super) const BEDROCK_ID: &str = "MobSpawner";
const JAVA_ID: &str = "minecraft:mob_spawner";
const PARAMETERS: [&str; 7] = [
    "Delay",
    "MinSpawnDelay",
    "MaxSpawnDelay",
    "SpawnCount",
    "SpawnRange",
    "MaxNearbyEntities",
    "RequiredPlayerRange",
];
const DISPLAY_DEFAULTS: [(&str, f32); 3] = [
    ("DisplayEntityHeight", 1.8),
    ("DisplayEntityScale", 1.0),
    ("DisplayEntityWidth", 0.8),
];

pub(super) fn import(native: &NbtCompound, position: BlockPos) -> Result<NbtCompound, String> {
    if native.get_string("id") != Some(BEDROCK_ID) {
        return Err("invalid spawner block entity id".into());
    }
    if let Some(field) = native.child_tags.keys().find(|field| {
        let field: &str = field.as_ref();
        !matches!(
            field,
            "id" | "x" | "y" | "z" | "EntityIdentifier" | "BlockEntityVersion" | "isMovable"
        ) && !PARAMETERS.contains(&field)
            && !DISPLAY_DEFAULTS.iter().any(|(name, _)| *name == field)
    }) {
        return Err(format!("unsupported spawner field {field}"));
    }
    if !matches!(
        native.get("BlockEntityVersion"),
        None | Some(NbtTag::Byte(0) | NbtTag::Short(0) | NbtTag::Int(0))
    ) {
        return Err("unsupported spawner block entity version".into());
    }
    if !matches!(native.get("isMovable"), None | Some(NbtTag::Byte(0))) {
        return Err("unsupported spawner movement setting".into());
    }
    for (field, expected) in DISPLAY_DEFAULTS {
        if let Some(tag) = native.get(field)
            && !matches!(tag, NbtTag::Float(value) if value.to_bits() == expected.to_bits())
        {
            return Err(format!("unsupported spawner display setting {field}"));
        }
    }

    let identifier = native
        .get_string("EntityIdentifier")
        .ok_or("invalid spawner EntityIdentifier")?;
    let is_direct_mob = identifier
        .strip_prefix("minecraft:")
        .and_then(|name| EntityType::from_name(name).filter(|mob| mob.resource_name == name))
        .is_some_and(|mob| mob.mob && mob.summonable);
    if !is_direct_mob {
        return Err(format!("unsupported spawner mob {identifier}"));
    }

    let values = read_parameters(native)?;
    let mut saved = NbtCompound::new();
    saved.put_string("id", JAVA_ID.into());
    saved.put_int("x", position.0.x);
    saved.put_int("y", position.0.y);
    saved.put_int("z", position.0.z);
    for (field, value) in PARAMETERS.into_iter().zip(values) {
        saved.put_short(field, value);
    }
    let mut entity = NbtCompound::new();
    entity.put_string("id", identifier.into());
    let mut spawn_data = NbtCompound::new();
    spawn_data.put_compound("entity", entity);
    saved.put_compound("SpawnData", spawn_data);
    Ok(saved)
}

/// Applies supported changes in place. `Ok(false)` lets the caller copy the original bytes.
pub(super) fn update(
    native: &mut NbtCompound,
    previous: &NbtCompound,
    current: &NbtCompound,
) -> Result<bool, String> {
    let position = storage::position(native).ok_or("invalid spawner position")?;
    if &import(native, position)? != previous {
        return Err("native spawner does not match the imported state".into());
    }
    let values = read_parameters(current)?;
    if previous.child_tags.len() != current.child_tags.len()
        || previous.child_tags.iter().any(|(field, value)| {
            !PARAMETERS.contains(&field.as_ref()) && current.get(field) != Some(value)
        })
    {
        return Err("unsupported change to spawner mob or saved data".into());
    }

    let mut changed = false;
    for (field, value) in PARAMETERS.into_iter().zip(values) {
        if native.get_short(field) != Some(value) {
            native.put_short(field, value);
            changed = true;
        }
    }
    Ok(changed)
}

fn read_parameters(compound: &NbtCompound) -> Result<[i16; PARAMETERS.len()], String> {
    let mut values = [0; PARAMETERS.len()];
    for (field, value) in PARAMETERS.into_iter().zip(&mut values) {
        *value = compound
            .get_short(field)
            .ok_or_else(|| format!("invalid spawner short {field}"))?;
        let minimum = if field == "Delay" { -1 } else { 0 };
        if *value < minimum {
            return Err(format!("invalid spawner value {field}={value}"));
        }
    }
    let [_, minimum, maximum, ..] = values;
    if minimum > maximum {
        return Err("spawner MinSpawnDelay exceeds MaxSpawnDelay".into());
    }
    Ok(values)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stock() -> (NbtCompound, BlockPos) {
        let position = BlockPos::new(186, -11, 122);
        let mut native = NbtCompound::new();
        native.put_string("id", BEDROCK_ID.into());
        native.put_string("EntityIdentifier", "minecraft:spider".into());
        native.put_int("x", position.0.x);
        native.put_int("y", position.0.y);
        native.put_int("z", position.0.z);
        native.put_int("BlockEntityVersion", 0);
        for (field, value) in DISPLAY_DEFAULTS {
            native.put_float(field, value);
        }
        for (field, value) in PARAMETERS.into_iter().zip([20, 200, 800, 4, 4, 6, 16]) {
            native.put_short(field, value);
        }
        (native, position)
    }

    #[test]
    fn imports_stock_spawner_with_signed_short_parameters() -> Result<(), String> {
        let (mut native, position) = stock();
        native.put_short("Delay", -1);
        let saved = import(&native, position)?;
        assert_eq!(saved.child_tags.len(), 12);
        assert_eq!(saved.get_string("id"), Some(JAVA_ID));
        assert_eq!(storage::position(&saved), Some(position));
        assert_eq!(read_parameters(&saved)?, [-1, 200, 800, 4, 4, 6, 16]);
        let spawn_data = saved.get_compound("SpawnData").ok_or("missing SpawnData")?;
        let entity = spawn_data
            .get_compound("entity")
            .ok_or("missing spawn entity")?;
        assert_eq!(spawn_data.child_tags.len(), 1);
        assert_eq!(entity.child_tags.len(), 1);
        assert_eq!(entity.get_string("id"), Some("minecraft:spider"));
        native.put_int("Delay", -1);
        assert!(import(&native, position).is_err());
        native.put_short("Delay", -2);
        assert!(import(&native, position).is_err());
        native.put_short("Delay", 20);
        native.put_float("DisplayEntityScale", 2.0);
        assert!(import(&native, position).is_err());
        native.put_float("DisplayEntityScale", 1.0);
        native.put_string("EntityIdentifier", "minecraft:arrow".into());
        assert!(import(&native, position).is_err());
        Ok(())
    }

    #[test]
    fn exports_only_supported_parameter_changes() -> Result<(), String> {
        let (mut native, position) = stock();
        let previous = import(&native, position)?;
        let original = native.clone();
        assert!(!update(&mut native, &previous, &previous)?);
        assert_eq!(native, original);

        let mut current = previous.clone();
        let mut expected = original.clone();
        for (field, value) in PARAMETERS.into_iter().zip([73, 201, 801, 2, 5, 7, 17]) {
            current.put_short(field, value);
            expected.put_short(field, value);
        }

        let mut custom = current.clone();
        custom.put_list("SpawnPotentials", vec![]);
        let mut reversed_delays = current.clone();
        reversed_delays.put_short("MaxSpawnDelay", 50);
        let mut changed_mob = native.clone();
        changed_mob.put_string("EntityIdentifier", "minecraft:zombie".into());
        assert!(update(&mut native, &previous, &custom).is_err());
        assert!(update(&mut native, &previous, &reversed_delays).is_err());
        assert!(update(&mut native, &previous, &import(&changed_mob, position)?).is_err());
        assert_eq!(native, original);

        assert!(update(&mut native, &previous, &current)?);
        assert_eq!(native, expected);
        assert_eq!(import(&native, position)?, current);
        Ok(())
    }
}
