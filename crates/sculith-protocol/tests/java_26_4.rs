use sculith_data::{
    entity::EntityType,
    item::Item,
    java::entity_type,
    java_network::{NETWORK_TAGS, prepare},
    registry::{Registry, RegistryEntryData},
    tag::{self, RegistryKey, Taggable, get_registry_key_tags},
};
use sculith_protocol::{
    ServerPacket,
    java::server::login::{SKeyExchange, SOptionsApplied},
};
use sculith_util::{
    text::{TextComponent, hover::HoverEvent},
    version::JavaMinecraftVersion::{V_26_3, V_26_4},
};

#[test]
fn login_messages_have_exact_phase_boundaries() {
    let mut message = [42; 78];
    message[0] = 44;
    for size in [0, 44, 76, 78] {
        assert!(SKeyExchange::read(&mut &message[..size], &V_26_4).is_err());
    }
    let mut input = &message[..77];
    let result = SKeyExchange::read(&mut input, &V_26_4);
    assert!(result.is_ok_and(|key| key.public_key == [42; 44] && key.signature == [42; 32]));
    assert!(input.is_empty());
    assert!(SOptionsApplied::read(&mut &[1][..], &V_26_4).is_err());
    assert!(SOptionsApplied::read(&mut &[][..], &V_26_4).is_ok());
}

#[test]
fn winter_mobs_keep_one_identity_with_compatible_legacy_views() {
    assert_eq!(
        entity_type(EntityType::FROSTBITE.id, V_26_3),
        EntityType::ZOMBIE.id
    );
    assert_eq!(
        entity_type(EntityType::ICE_BALL.id, V_26_3),
        EntityType::SNOWBALL.id
    );
    assert_ne!(
        entity_type(EntityType::FROSTBITE.id, V_26_4),
        entity_type(EntityType::ZOMBIE.id, V_26_4)
    );
    assert_ne!(
        entity_type(EntityType::ICE_BALL.id, V_26_4),
        entity_type(EntityType::SNOWBALL.id, V_26_4)
    );
    assert_eq!(
        Item::FROSTBITE_SPAWN_EGG.java_id(V_26_3),
        Item::ZOMBIE_SPAWN_EGG.id
    );
}

#[test]
fn frostbite_uses_zombie_tags_without_leaking_into_older_registries() -> Result<(), &'static str> {
    for group in [
        &tag::EntityType::MINECRAFT_ZOMBIES,
        &tag::EntityType::MINECRAFT_UNDEAD,
        &tag::EntityType::MINECRAFT_BURN_IN_DAYLIGHT,
        &tag::EntityType::MINECRAFT_POWDER_SNOW_WALKABLE_MOBS,
    ] {
        assert!(EntityType::FROSTBITE.has_tag(group));
    }
    let old =
        get_registry_key_tags(V_26_3, RegistryKey::EntityType).ok_or("missing entity tags")?;
    assert!(
        old.values()
            .all(|tag| !tag.1.contains(&EntityType::FROSTBITE.id))
    );
    assert!(old["minecraft:zombies"].1.contains(&EntityType::ZOMBIE.id));
    Ok(())
}

#[test]
fn creative_item_ids_and_chat_hovers_follow_the_viewer() {
    for id in 0..1686 {
        let Some(item) = Item::from_java_id(id, V_26_4) else {
            assert!(Item::from_id(id).is_none(), "missing 26.4 item {id}");
            continue;
        };
        assert_eq!(item.java_id(V_26_4), id);
    }
    assert!(Item::from_java_id(u16::MAX, V_26_4).is_none());
    assert_eq!(Item::ICE_BALL.java_id(V_26_4), 1156);
    assert_eq!(Item::ICE_BALL.java_id(V_26_3), Item::SNOWBALL.id);
    assert_eq!(
        Item::from_java_id(1156, V_26_4).map(|item| item.id),
        Some(Item::ICE_BALL.id)
    );
    for (version, id, expected) in [
        (V_26_4, "minecraft:icicle", "minecraft:icicle"),
        (V_26_3, "minecraft:icicle", "minecraft:pointed_dripstone"),
        (V_26_3, "ice_ball", "minecraft:snowball"),
        (V_26_3, "plugin:icicle", "plugin:icicle"),
    ] {
        let component = TextComponent::text("item")
            .hover_event(HoverEvent::ShowItem {
                id: id.into(),
                count: Some(2),
                components: None,
            })
            .0
            .to_nbt_compound_for_version(&version);
        let hover = component.get_compound("hover_event");
        assert_eq!(hover.and_then(|data| data.get_string("id")), Some(expected));
        assert_eq!(hover.and_then(|data| data.get_int("count")), Some(2));
    }
}

#[test]
fn known_core_omits_only_vanilla_entries_and_keeps_custom_registry_ids() -> Result<(), &'static str>
{
    let mut original = Registry::get_synced(V_26_3);
    let key = "minecraft:worldgen/biome";
    let biome = original
        .iter_mut()
        .find(|reg| reg.registry_id == key)
        .ok_or("missing biome")?;
    let custom_index = biome.registry_entries.len();
    let override_data = Some(vec![10, 0].into_boxed_slice());
    biome
        .registry_entries
        .first_mut()
        .ok_or("empty biome registry")?
        .data
        .clone_from(&override_data);
    biome.registry_entries.push(RegistryEntryData {
        entry_id: "plugin:custom".to_owned(),
        data: override_data.clone(),
    });
    for known in [true, false] {
        for version in [V_26_3, V_26_4] {
            let mut registries = original.clone();
            prepare(&mut registries, version, known);
            let entries = &registries
                .iter()
                .find(|reg| reg.registry_id == key)
                .ok_or("missing biome")?
                .registry_entries;
            assert_eq!(entries[0].data, override_data);
            assert_eq!(entries[1].data.is_none(), known);
            assert_eq!(entries[custom_index].entry_id, "plugin:custom");
            assert_eq!(entries[custom_index].data, override_data);
            let addition = entries
                .iter()
                .position(|entry| entry.entry_id == "minecraft:ice_caves");
            if version == V_26_3 {
                assert!(addition.is_none());
                continue;
            }
            let number = addition.ok_or("missing ice caves")?;
            assert!(number > custom_index);
            assert_eq!(entries[number].data.is_none(), known);
            let tags = NETWORK_TAGS
                .iter()
                .find(|tag| tag.id == key)
                .ok_or("biome tags")?;
            let order = tags.remap(&registries).ok_or("unresolved tag membership")?;
            let vanilla = tags
                .order
                .iter()
                .position(|&entry| entry == "minecraft:ice_caves")
                .ok_or("unregistered ice caves")?;
            assert_eq!(order[vanilla], number);
        }
    }
    Ok(())
}
