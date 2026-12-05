use std::fs;

use leveldb::Options;
use sculith_nbt::Nbt;
use serde_json::json;

use crate::chunk::io::bedrock_import::read_record;

use super::*;

fn saved_profile(uuid: Uuid) -> NbtCompound {
    let mut record = NbtCompound::new();
    record.put_uuid("UUID", uuid);
    record.put_string("Dimension", "minecraft:the_nether".into());
    record.put_list("Pos", [12.5, 70.0, -4.5].map(NbtTag::Double).into());
    record.put_list("Rotation", [85.0, -20.0].map(NbtTag::Float).into());
    record.put_int("XpLevel", 0);
    record.put_float("XpP", 0.0);
    record.put_int("XpTotal", 0);
    record.put_float("Health", 13.0);
    record.put_int("foodLevel", 14);
    record.put_float("foodSaturationLevel", 5.0);
    record.put_float("foodExhaustionLevel", 1.75);
    record.put_short("SleepTimer", 105);
    record
}

fn write_disk(name: &str, value: NbtCompound) -> Result<Vec<u8>, Error> {
    let mut bytes = Vec::new();
    Nbt::new(name.to_owned(), value).write_to_writer_bedrock_disk(&mut bytes)?;
    Ok(bytes)
}

fn native_player(name: &str) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
    let mut record = NbtCompound::new();
    record.put_string("identifier", "minecraft:player".into());
    record.put_long("UniqueID", 97854);
    record.put_int("DimensionId", 0);
    record.put_int("SpawnDimension", 0);
    record.put_int("SpawnX", 91);
    record.put_int("SpawnY", 75);
    record.put_int("SpawnZ", 98);
    record.put_list("Pos", [1.5, 64.0, 2.5].map(NbtTag::Float).into());
    record.put_list("Rotation", [0.0, 0.0].map(NbtTag::Float).into());
    record.put_list("PlayerUIItems", Vec::new());
    record.put_int("PlayerLevel", 4);
    record.put_float("PlayerLevelProgress", 7.0 / 15.0);
    record.put_int("EnchantmentSeed", -8192);
    let bases: [f32; 6] = [0.0, 0.0, 20.0, 20.0, 5.0, 0.0];
    let currents: [f32; 6] = [4.0, 7.0 / 15.0, 15.0, 20.0, 2.0, 0.0];
    let mut attrs = Vec::new();
    for (((key, max), base), current) in ATTRIBUTES.into_iter().zip(bases).zip(currents) {
        let mut entry = NbtCompound::new();
        entry.put_string("Name", key.to_owned());
        entry.put_float("Base", base);
        entry.put_float("DefaultMin", 0.0);
        entry.put_float("DefaultMax", max);
        if current.to_bits() != base.to_bits() {
            entry.put_float("Current", current);
        }
        attrs.push(NbtTag::Compound(entry));
    }
    record.put_list("Attributes", attrs);
    let mut stack = NbtCompound::new();
    stack.put_string("Name", "minecraft:diamond".into());
    stack.put_byte("Slot", 2);
    stack.put_byte("Count", 3);
    record.put_list("Inventory", vec![NbtTag::Compound(stack)]);
    let mut storage_key = NbtCompound::new();
    storage_key.put_string("StorageKey", "raw-key!".into());
    let mut internal = NbtCompound::new();
    internal.put_compound("EntityStorageKeyComponent", storage_key);
    record.put_compound("internalComponents", internal);
    let mut bytes = write_disk(name, record)?;
    // Entity storage keys are opaque even when carried in a TAG_String.
    let key = bytes
        .windows(8)
        .position(|window| window == b"raw-key!")
        .ok_or("missing storage key fixture")?;
    bytes[key] = 0xff;
    Ok(bytes)
}

#[test]
fn projects_pose_xp_and_vitals_only_into_the_selected_native_body()
-> Result<(), Box<dyn std::error::Error>> {
    let directory = tempfile::tempdir()?;
    let world = directory.path().join("shared");
    let map = directory.path().join("players.json");
    let uuid = Uuid::from_u128(1);
    let native = native_player("")?;
    let db = DB::open(directory.path().join("db"), Options::default())?;
    let mut alias_value = NbtCompound::new();
    alias_value.put_string("ServerId", "player_server_1".into());
    let alias = write_disk("", alias_value)?;
    db.put(b"player_1", &alias)?;
    db.put(b"player_server_1", &native)?;
    db.put(b"player_server_2", b"untouched body")?;
    let store = PlayerDataStorage::new(world.join("players/data"), true);
    store.save_player_data(&uuid, saved_profile(uuid))?;
    let save_path = store.get_player_data_path(&uuid);
    let saved = fs::read(&save_path)?;
    fs::write(
        &map,
        serde_json::to_vec(&json!([{"source":"player_1", "uuid":uuid}]))?,
    )?;
    assert_eq!(export_selected(&db, &world, &map, None)?, 1);
    let first_update = db
        .try_get(b"player_server_1")?
        .ok_or("missing exported player")?;
    assert_eq!(export_selected(&db, &world, &map, None)?, 1);
    assert_eq!(fs::read(&save_path)?, saved);
    assert_eq!(db.try_get(b"player_1")?.as_deref(), Some(alias.as_slice()));
    assert_eq!(
        db.try_get(b"player_server_2")?.as_deref(),
        Some(b"untouched body".as_slice())
    );
    let updated = db
        .try_get(b"player_server_1")?
        .ok_or("missing exported player")?;
    assert_eq!(updated, first_update);
    let before = read_native_fields(&native)?;
    let after = read_native_fields(&updated)?;
    let changed_fields = [
        "DimensionId",
        "Pos",
        "Rotation",
        "PlayerLevel",
        "PlayerLevelProgress",
        "Attributes",
    ];
    for (name, old) in &before {
        if !changed_fields.contains(&name.as_str()) {
            let new = after.get(name).ok_or("missing retained field")?;
            assert_eq!(
                native[old.start..old.payload.end],
                updated[new.start..new.payload.end],
                "{name}"
            );
        }
    }
    let exported = read_record(&updated, MAX_PLAYER_BYTES, "player", |name| {
        name != "internalComponents"
    })?;
    assert_eq!(exported.get_int("DimensionId"), Some(1));
    assert_eq!(exported.get_int("SpawnDimension"), Some(0));
    assert_eq!(
        exported.get_list("Pos"),
        Some(
            [12.5, 70.0 + EntityType::PLAYER.eye_height, -4.5]
                .map(NbtTag::Float)
                .as_slice()
        )
    );
    assert_eq!(
        exported.get_list("Rotation"),
        Some([85.0, -20.0].map(NbtTag::Float).as_slice())
    );
    assert_eq!(exported.get_int("PlayerLevel"), Some(0));
    assert_eq!(
        exported.get("PlayerLevelProgress"),
        Some(&NbtTag::Float(0.0))
    );
    let attrs = exported
        .get_list("Attributes")
        .ok_or("missing exported attributes")?;
    for ((attr, _), expected) in
        ATTRIBUTES
            .into_iter()
            .zip([None, None, Some(13.0), Some(14.0), None, Some(1.75)])
    {
        let entry = attrs
            .iter()
            .filter_map(NbtTag::extract_compound)
            .find(|entry| entry.get_string("Name") == Some(attr))
            .ok_or("missing exported attribute")?;
        assert_eq!(
            entry.get("Current").cloned(),
            expected.map(NbtTag::Float),
            "{attr}"
        );
    }
    db.close()?;
    Ok(())
}

#[test]
fn rejects_named_or_malformed_native_records() -> Result<(), Box<dyn std::error::Error>> {
    let uuid = Uuid::from_u128(1);
    let profile = Profile::read(&saved_profile(uuid), uuid)?;
    let named = native_player("named root")?;
    assert!(
        matches!(update_record(&named, &profile, None), Err(error) if error.to_string().contains("unnamed"))
    );
    let mut player = native_player("")?;
    player.pop();
    assert!(update_record(&player, &profile, None).is_err());
    Ok(())
}

#[test]
fn requires_saved_identity_and_unique_mapped_bodies() -> Result<(), Box<dyn std::error::Error>> {
    let directory = tempfile::tempdir()?;
    let world = directory.path().join("shared");
    let map = directory.path().join("players.json");
    let first = Uuid::from_u128(1);
    let second = Uuid::from_u128(2);
    let raw = native_player("")?;
    let db = DB::open(directory.path().join("db"), Options::default())?;
    let mut alias = NbtCompound::new();
    alias.put_string("ServerId", "player_server_1".into());
    db.put(b"player_1", &write_disk("", alias)?)?;
    db.put(b"player_server_1", &raw)?;
    fs::write(
        &map,
        serde_json::to_vec(&json!([{"source":"player_1", "uuid":first}]))?,
    )?;
    assert!(
        matches!(export_selected(&db, &world, &map, None), Err(error) if error.to_string().contains("missing Sculith player"))
    );
    assert!(!world.exists());
    let mut saved = saved_profile(first);
    saved.put_string("UUID", "invalid".into());
    PlayerDataStorage::new(world.join("players/data"), true).save_player_data(&first, saved)?;
    assert!(
        matches!(export_selected(&db, &world, &map, None), Err(error) if error.to_string().contains("invalid or mismatched saved UUID"))
    );
    fs::write(
        &map,
        serde_json::to_vec(&json!([
            {"source":"player_1", "uuid":first},
            {"source":"player_server_1", "uuid":second},
        ]))?,
    )?;
    assert!(
        matches!(export_selected(&db, &world, &map, None), Err(error) if error.to_string().contains("repeated Bedrock player record"))
    );
    assert_eq!(
        db.try_get(b"player_server_1")?.as_deref(),
        Some(raw.as_slice())
    );
    db.close()?;
    Ok(())
}
