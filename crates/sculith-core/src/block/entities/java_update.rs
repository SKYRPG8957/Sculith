//! Java chunks and live updates share the same public fields. Never clone
//! a saved container or a plugin's unknown keys just to discard them later.
use sculith_nbt::compound::NbtCompound;

fn fields(source: &NbtCompound, keys: &[&str]) -> NbtCompound {
    // Reuse the snapshot's hash seed. A fresh seed would reorder even an
    // unchanged sign each time two chunk encoders filter its public fields.
    let mut tag = NbtCompound {
        child_tags: std::collections::HashMap::with_capacity_and_hasher(
            keys.len().min(source.child_tags.len()),
            source.child_tags.hasher().clone(),
        ),
    };
    for &key in keys {
        if let Some(value) = source.child_tags.get(key) {
            tag.put(key, value.clone());
        }
    }
    tag
}

fn display_entity(source: &NbtCompound, key: &str, update: &mut NbtCompound) {
    if let Some(entity) = source
        .get_compound(key)
        .and_then(|spawn| spawn.get_compound("entity"))
    {
        let mut data = NbtCompound::new();
        data.put_compound("entity", fields(entity, &["id", "IsBaby", "Size"]));
        update.put_compound(key, data);
    }
}

/// Inventory menus and the operator editor send their own contents after
/// the access check. Other blocks without public update tags return None.
#[must_use]
pub fn java_client_nbt(id: &str, source: &NbtCompound) -> Option<NbtCompound> {
    let kind = id.strip_prefix("minecraft:").unwrap_or(id);
    let keys: &[&str] = match kind {
        "banner" => &["CustomName", "patterns"],
        "beacon" => &["Levels", "primary_effect", "secondary_effect", "CustomName"],
        // The brush, trial and vault serializers already restrict their display
        // items to what has been revealed and is enabled for this world.
        "brushable_block" => &["item", "hit_direction"],
        "campfire" => &["Items"],
        "conduit" => &["Target"],
        "copper_golem_statue" => &["custom_name"],
        "creaking_heart" => &["creaking"],
        "decorated_pot" => &["sherds"],
        "end_gateway" => &["Age", "ExactTeleport", "exit_portal"],
        "hanging_sign" | "sign" => &["front_text", "back_text", "is_waxed"],
        "jigsaw" => &[
            "name",
            "target",
            "pool",
            "final_state",
            "joint",
            "placement_priority",
            "selection_priority",
        ],
        "mob_spawner" => &[
            "Delay",
            "MinSpawnDelay",
            "MaxSpawnDelay",
            "SpawnCount",
            "SpawnRange",
            "MaxNearbyEntities",
            "RequiredPlayerRange",
        ],
        "piston" => &["blockState", "facing", "progress", "extending", "source"],
        "potent_sulfur" => &["countdown"],
        "shelf" => &["Items", "align_items_to_bottom"],
        "skull" => &["profile", "note_block_sound", "custom_name"],
        "structure_block" => &[
            "author",
            "ignoreEntities",
            "integrity",
            "metadata",
            "mirror",
            "mode",
            "name",
            "posX",
            "posY",
            "posZ",
            "powered",
            "rotation",
            "seed",
            "showair",
            "showboundingbox",
            "sizeX",
            "sizeY",
            "sizeZ",
            "strict",
        ],
        "test_block" => &["mode", "message", "powered"],
        "test_instance_block" => &["data", "errors"],
        "trial_spawner" => &["next_mob_spawns_at"],
        "vault" => &["shared_data"],
        _ => return None,
    };
    let mut tag = fields(source, keys);
    match kind {
        "mob_spawner" => display_entity(source, "SpawnData", &mut tag),
        "trial_spawner" => display_entity(source, "spawn_data", &mut tag),
        _ => {}
    }
    Some(tag)
}

#[cfg(test)]
mod tests {
    use super::{NbtCompound, java_client_nbt};

    #[test]
    fn display_fields_are_specific_to_the_block_and_leave_saved_data_intact()
    -> Result<(), &'static str> {
        let mut saved = NbtCompound::new();
        saved.put_bool("is_waxed", true);
        saved.put_string("custom_plugin_state", "persistent".into());
        saved.put_list("Items", Vec::new());
        saved.put_compound("item", NbtCompound::new());
        saved.put_list("sherds", Vec::new());
        for id in [
            "chest",
            "minecraft:command_block",
            "lectern",
            "mod:sign",
            "unknown",
        ] {
            assert!(java_client_nbt(id, &saved).is_none());
        }
        for (id, key) in [
            ("sign", "is_waxed"),
            ("minecraft:hanging_sign", "is_waxed"),
            ("decorated_pot", "sherds"),
            ("minecraft:campfire", "Items"),
            ("shelf", "Items"),
        ] {
            let tag = java_client_nbt(id, &saved).ok_or("missing display data")?;
            assert_eq!(tag.child_tags.len(), 1);
            assert!(tag.child_tags.contains_key(key));
        }
        assert_eq!(saved.child_tags.len(), 5);
        assert_eq!(saved.get_string("custom_plugin_state"), Some("persistent"));
        Ok(())
    }

    #[test]
    fn encoding_the_same_sign_snapshot_keeps_its_wire_bytes()
    -> Result<(), Box<dyn std::error::Error>> {
        use sculith_nbt::serializer::NbtWriteHelperJava;
        let mut sign = NbtCompound::new();
        for side in ["front_text", "back_text"] {
            let mut text = NbtCompound::new();
            text.put_string("color", "black".into());
            text.put_bool("has_glowing_text", false);
            sign.put_compound(side, text);
        }
        sign.put_bool("is_waxed", true);
        let encode = |source: &NbtCompound| -> Result<Vec<u8>, Box<dyn std::error::Error>> {
            let tag = java_client_nbt("minecraft:sign", source).ok_or("missing sign")?;
            let mut bytes = Vec::new();
            tag.serialize_content(&mut NbtWriteHelperJava::new(&mut bytes))?;
            Ok(bytes)
        };
        let original = encode(&sign)?;
        for _ in 0..32 {
            assert_eq!(encode(&sign.clone())?, original);
        }
        sign.put_bool("is_waxed", false);
        assert_ne!(encode(&sign)?, original);
        Ok(())
    }

    #[test]
    fn spawner_preview_keeps_only_the_rendered_variant() -> Result<(), &'static str> {
        let mut entity = NbtCompound::new();
        entity.put_string("id", "minecraft:slime".into());
        entity.put_int("Size", 2);
        entity.put_string("private_state", "saved".into());
        let mut spawn = NbtCompound::new();
        spawn.put_compound("entity", entity);
        spawn.put_string("equipment", "saved".into());
        let mut source = NbtCompound::new();
        source.put_compound("SpawnData", spawn);
        let tag = java_client_nbt("minecraft:mob_spawner", &source).ok_or("missing spawner")?;
        let data = tag.get_compound("SpawnData").ok_or("missing spawn data")?;
        assert_eq!(data.child_tags.len(), 1);
        let actor = data.get_compound("entity").ok_or("missing actor")?;
        assert_eq!(actor.child_tags.len(), 2);
        assert_eq!(actor.get_int("Size"), Some(2));
        assert_eq!(actor.get_string("id"), Some("minecraft:slime"));
        Ok(())
    }
}
