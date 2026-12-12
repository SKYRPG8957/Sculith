//! Livestock variant properties sent before the first Bedrock actor spawn.
use std::sync::LazyLock;

use sculith_nbt::{compound::NbtCompound, tag::NbtTag};
use sculith_protocol::bedrock::client::{
    CSyncActorProperty,
    set_actor_data::{CSetActorData, PropertySyncData, SyncedActorDataList},
};
use sculith_protocol::codec::var_ulong::VarULong;

use crate::entity::mob::Mob;

const CLIMATES: &[&str] = &["temperate", "warm", "cold"];

pub static COW: LazyLock<Variants> =
    LazyLock::new(|| Variants::new("minecraft:cow", &["default", "moody"]));
pub static PIG: LazyLock<Variants> =
    LazyLock::new(|| Variants::new("minecraft:pig", &["default", "big", "mini"]));
pub static CHICKEN: LazyLock<Variants> =
    LazyLock::new(|| Variants::new("minecraft:chicken", &["default", "picky"]));

pub struct Variants {
    pub definition: CSyncActorProperty,
    sounds: &'static [&'static str],
}

impl Variants {
    fn new(kind: &str, sounds: &'static [&'static str]) -> Self {
        let enum_property = |name: &str, values: &[&str]| {
            let mut property = NbtCompound::new();
            property.put_string("name", name.to_owned());
            property.put_int("type", 3);
            property.put_list(
                "enum",
                values
                    .iter()
                    .map(|&value| NbtTag::String(value.into()))
                    .collect(),
            );
            NbtTag::Compound(property)
        };
        let mut definition = NbtCompound::new();
        definition.put_string("type", kind.to_owned());
        definition.put_list(
            "properties",
            vec![
                enum_property("minecraft:climate_variant", CLIMATES),
                enum_property("minecraft:sound_variant", sounds),
            ],
        );
        Self {
            definition: CSyncActorProperty { definition },
            sounds,
        }
    }

    /// Java registry IDs may be reordered by a datapack. Bedrock uses the enum
    /// positions advertised at login, with Java's classic sound at index zero.
    pub(super) fn properties(&self, climate: &str, sound: &str) -> PropertySyncData {
        let index = |values: &[&str], name: &str| {
            let path = name.strip_prefix("minecraft:").unwrap_or(name);
            values.iter().position(|&v| v == path).unwrap_or_default() as i32
        };
        PropertySyncData {
            int_entries_list: [
                (0, index(CLIMATES, climate)),
                (1, index(self.sounds, sound)),
            ]
            .into(),
            ..PropertySyncData::default()
        }
    }
}

pub(super) fn send_update(mob: &dyn Mob) {
    let entity = mob.get_entity();
    entity.world.load().send_to_tracking_players_bedrock(
        entity,
        &CSetActorData {
            target_runtime_id: VarULong(entity.entity_id as u64),
            actor_data: SyncedActorDataList::default(),
            synced_properties: mob.mob_bedrock_spawn_properties(),
            tick: VarULong(0),
        },
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::entity::{
        Entity,
        ai::test_support::world,
        bedrock_actor_spawn_packet,
        passive::{chicken::ChickenEntity, pig::PigEntity},
    };
    use sculith_data::entity::EntityType;
    use sculith_protocol::{
        bedrock::client::CAddActor,
        serial::{PacketRead, PacketWrite},
    };
    use sculith_util::math::vector3::Vector3;

    #[test]
    fn java_variant_names_follow_the_advertised_property_order()
    -> Result<(), Box<dyn std::error::Error>> {
        for (group, actor, sounds) in [
            (&PIG, "minecraft:pig", &["default", "big", "mini"][..]),
            (&CHICKEN, "minecraft:chicken", &["default", "picky"]),
            (&COW, "minecraft:cow", &["default", "moody"]),
        ] {
            let mut bytes = Vec::new();
            group.definition.write(&mut bytes)?;
            let definition = CSyncActorProperty::read(&mut bytes.as_slice())?.definition;
            assert_eq!(definition.get_string("type"), Some(actor));
            let properties = definition
                .get_list("properties")
                .ok_or("missing properties")?;
            assert_eq!(properties.len(), 2);
            for (property, (name, values)) in properties.iter().zip([
                (
                    "minecraft:climate_variant",
                    &["temperate", "warm", "cold"][..],
                ),
                ("minecraft:sound_variant", sounds),
            ]) {
                let prop = property.extract_compound().ok_or("invalid property")?;
                assert_eq!(prop.get_string("name"), Some(name));
                assert_eq!(prop.get_int("type"), Some(3));
                let variants = prop.get_list("enum").ok_or("missing enum")?;
                let strings: Option<Vec<_>> = variants.iter().map(NbtTag::extract_string).collect();
                assert_eq!(strings.as_deref(), Some(values));
            }
            assert_eq!(
                group
                    .properties("other:unknown", "classic")
                    .int_entries_list,
                std::collections::HashMap::from([(0, 0), (1, 0)])
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn pig_and_chicken_use_bedrock_ordinals_after_save_and_reload()
    -> Result<(), Box<dyn std::error::Error>> {
        let folder = tempfile::tempdir()?;
        let world = world(&folder);
        let make = |kind| Entity::new(world.clone(), Vector3::new(0.0, 64.0, 0.0), kind);
        for (kind, name, sound, expected) in [
            (&EntityType::PIG, "minecraft:pig", "big", 1),
            (&EntityType::PIG, "minecraft:pig", "mini", 2),
            (&EntityType::CHICKEN, "minecraft:chicken", "picky", 1),
        ] {
            let create = || -> std::sync::Arc<dyn Mob> {
                if kind == &EntityType::PIG {
                    PigEntity::new(make(kind))
                } else {
                    ChickenEntity::new(make(kind))
                }
            };
            let actor = create();
            actor.mob_set_variant_name("minecraft:cold");
            actor.mob_set_sound_variant_name(sound);
            let mut save = NbtCompound::new();
            actor.mob_write_nbt(&mut save);
            assert_eq!(save.get_string("variant"), Some("minecraft:cold"));
            let restored = create();
            restored.mob_read_nbt(&save);
            for current in [true, false] {
                let mut bytes = Vec::new();
                bedrock_actor_spawn_packet(restored.as_ref(), current).write(&mut bytes)?;
                let spawn = CAddActor::read(&mut bytes.as_slice())?;
                assert_eq!(spawn.actor_type, name);
                assert_eq!(
                    spawn.synced_properties.int_entries_list,
                    std::collections::HashMap::from([(0, 2), (1, expected)])
                );
            }
        }
        world.level.shutdown().await;
        Ok(())
    }
}
