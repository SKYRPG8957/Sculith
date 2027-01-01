use super::{
    Arc, ArrowEntity, Entity, EntityBase, JavaMinecraftVersion as Java, Relaxed, TrackedEntity,
    World, initialize_unpublished_arrow,
};
use crate::{entity::bedrock_actor_spawn_packet, net::bedrock::split_raw_packet};
use sculith_data::{
    effect::StatusEffect, entity::EntityType, meta_data_type::MetaDataType, tracked_data::arrow,
};
use sculith_nbt::{compound::NbtCompound, tag::NbtTag};
use sculith_protocol::{
    MultiVersionJavaPacket, Packet,
    bedrock::client::{CAddActor, set_actor_data::entity_data_key},
    java::client::play::{CSetEntityMetadata, Metadata},
    ser::NetworkReadExt,
    serial::PacketRead,
};
use sculith_util::math::vector3::Vector3;
use std::collections::BTreeMap;
use uuid::Uuid;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
const VERSIONS: [Java; 3] = [Java::V_26_3, Java::V_26_4, Java::V_26_4_1];

fn actor(world: &Arc<World>, kind: &'static EntityType) -> ArrowEntity {
    // Neither copy is registered. Identical identities allow comparing spawn frames.
    let entity = Entity::from_uuid_with_id(
        77,
        Uuid::from_u128(91),
        world.clone(),
        Vector3::new(10.5, 100.0, 10.5),
        kind,
    );
    ArrowEntity::new(entity, None)
}

// Hash maps have independent iteration orders. Compare each typed field by its
// index, preserving the packet order and checking for duplicates or omissions.
fn java_fields(mut frame: &[u8], version: Java) -> Result<BTreeMap<u8, (i32, i32)>> {
    assert_eq!(frame.get_var_int()?.0, CSetEntityMetadata::to_id(version));
    assert_eq!(frame.get_var_int()?.0, 77);
    let mut fields = BTreeMap::new();
    loop {
        let index = frame.get_u8()?;
        if index == 255 {
            break;
        }
        let ty = frame.get_var_int()?.0;
        let value = if ty == MetaDataType::INT.id(version) {
            frame.get_var_int()?.0
        } else {
            assert!(
                ty == MetaDataType::BYTE.id(version) || ty == MetaDataType::BOOLEAN.id(version)
            );
            i32::from(frame.get_u8()?)
        };
        assert!(fields.insert(index, (ty, value)).is_none());
    }
    assert!(frame.is_empty());
    Ok(fields)
}

fn bedrock_fields(actor: &dyn EntityBase, current: bool) -> Result<BTreeMap<u32, Vec<u8>>> {
    let packet = bedrock_actor_spawn_packet(actor, current);
    let frame = TrackedEntity::encode_bedrock_spawn(&packet).ok_or("missing Bedrock arrow")?;
    let (id, payload) = split_raw_packet(&frame).ok_or("invalid Bedrock packet")?;
    assert_eq!(i32::from(id), CAddActor::PACKET_ID);
    let mut data = payload.as_ref();
    let parsed = CAddActor::read(&mut data)?;
    assert!(data.is_empty());
    assert_eq!(parsed.target_runtime_id.0, 77);
    assert_eq!(parsed.actor_type, packet.actor_type);
    let mut fields = BTreeMap::new();
    for (key, value) in parsed.actor_data.0 {
        let mut bytes = value.type_id().to_be_bytes().to_vec();
        value.write(&mut bytes)?;
        fields.insert(key, bytes);
    }
    assert_eq!(fields.len(), packet.actor_data.0.len());
    Ok(fields)
}

fn check_fresh(actor: &dyn EntityBase) -> Result<()> {
    let initialized = super::ArrowRecipients {
        complete_tracker: true,
        ..Default::default()
    };
    for version in VERSIONS {
        let mut fresh = Vec::new();
        initialized
            .append_java(actor, version, &mut fresh)
            .ok_or("missing initial metadata")?;
        let mut normal = Vec::new();
        super::ArrowRecipients::default()
            .append_java(actor, version, &mut normal)
            .ok_or("missing restored metadata")?;
        assert_eq!((fresh.len(), normal.len()), (2, 3));
        assert_eq!(fresh[0], normal[0]);
        let fields = java_fields(&fresh[1], version)?;
        assert_eq!(fields, java_fields(&normal[2], version)?);
        for (key, value) in java_fields(&normal[1], version)? {
            assert_eq!(fields.get(&key), Some(&value));
        }
    }
    Ok(())
}

fn check_unmerged(actor: &dyn EntityBase) -> Result<()> {
    let initialized = super::ArrowRecipients {
        complete_tracker: true,
        ..Default::default()
    };
    for version in VERSIONS {
        let mut actual = Vec::new();
        initialized
            .append_java(actor, version, &mut actual)
            .ok_or("missing changed arrow")?;
        let expected = TrackedEntity::encode_restored_java_frames(actor, None, version)
            .ok_or("missing ordinary arrow")?;
        assert_eq!(actual.len(), 3);
        assert_eq!(actual, expected);
    }
    Ok(())
}

fn check_pair(
    actual: &dyn EntityBase,
    ordinary: &dyn EntityBase,
    field_count: usize,
    colored: bool,
) -> Result<()> {
    ordinary.init_data_tracker();
    assert!(ordinary.get_entity().synched_data.is_dirty());
    ordinary.get_entity().synched_data.clear_dirty();
    let data = &actual.get_entity().synched_data;
    assert!(!data.is_dirty());
    for version in VERSIONS {
        assert!(data.pack_dirty_for_version(&version).is_none());
        let encode = |actor: &dyn EntityBase| {
            TrackedEntity::encode_restored_java_frames(actor, None, version)
                .ok_or("missing Java arrow")
        };
        let expected = encode(ordinary)?;
        let frames = encode(actual)?;
        assert_eq!((frames.len(), expected.len()), (3, 3));
        assert_eq!(frames[..2], expected[..2]);
        let fields = java_fields(&frames[2], version)?;
        assert_eq!(fields, java_fields(&expected[2], version)?);
        assert_eq!(fields.len(), field_count);
        for (key, value) in java_fields(&frames[1], version)? {
            assert_eq!(fields.get(&key), Some(&value));
        }
        if actual.get_entity().entity_type == &EntityType::ARROW {
            let color = if colored {
                StatusEffect::POISON.color
            } else {
                -1
            };
            assert_eq!(
                fields.get(&arrow::ID_EFFECT_COLOR.get(&version)),
                Some(&(MetaDataType::INT.id(version), color))
            );
        }
        assert_eq!(frames, encode(actual)?);
    }
    for current in [false, true] {
        let fields = bedrock_fields(actual, current)?;
        assert_eq!(fields, bedrock_fields(ordinary, current)?);
        assert_eq!(
            fields.contains_key(&entity_data_key::CUSTOM_DISPLAY),
            colored
        );
    }
    Ok(())
}

#[tokio::test]
async fn unpublished_arrow_metadata_matches_pairing_and_tracks_only_later_edits() -> Result<()> {
    let folder = tempfile::tempdir()?;
    let world = crate::entity::ai::test_support::world(&folder);
    let mut nbt = NbtCompound::new();
    nbt.put_list("Tags", vec![NbtTag::String("group".into())]);
    nbt.put_bool("NoGravity", true);
    let mut custom = nbt.clone();
    custom.put_bool("crit", true);
    custom.put_byte("PierceLevel", 2);
    custom.put_bool("inGround", true);
    for kind in [&EntityType::ARROW, &EntityType::SPECTRAL_ARROW] {
        for (input, pierce) in [(None, 0u8), (Some(&nbt), 0), (Some(&custom), 2)] {
            let colored = pierce != 0 && kind == &EntityType::ARROW;
            let create = || {
                let mut arrow = actor(&world, kind);
                if let Some(input) = input {
                    arrow.read_nbt_non_mut(input);
                }
                if colored {
                    arrow = arrow.with_effect(&StatusEffect::POISON, 100);
                }
                Arc::new(arrow) as Arc<dyn EntityBase>
            };
            let mut arrow = create();
            assert!(initialize_unpublished_arrow(&mut arrow));
            check_fresh(arrow.as_ref())?;
            let initial = if kind == &EntityType::ARROW { 4 } else { 3 };
            let count = initial + if input.is_some() { 3 } else { 0 };
            check_pair(arrow.as_ref(), create().as_ref(), count, colored)?;

            let base = arrow.get_entity();
            assert!(!base.set_synced_data(arrow::PIERCE_LEVEL, pierce));
            assert!(!base.synched_data.is_dirty());
            base.flags.store(0x40, Relaxed);
            check_unmerged(arrow.as_ref())?;
            base.flags.store(0, Relaxed);
            assert!(base.set_synced_data(arrow::PIERCE_LEVEL, 7u8));
            check_unmerged(arrow.as_ref())?;
            for version in VERSIONS {
                let mut expected = Vec::new();
                Metadata::new(arrow::PIERCE_LEVEL, 7u8).write(&mut expected, &version)?;
                expected.push(255);
                assert_eq!(
                    base.synched_data.pack_dirty_for_version(&version),
                    Some(expected.into_boxed_slice())
                );
            }
        }
    }
    world.level.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn shared_started_burning_or_preinitialized_arrows_use_the_ordinary_tracker() -> Result<()> {
    let folder = tempfile::tempdir()?;
    let world = crate::entity::ai::test_support::world(&folder);
    let fallback = |prepare: fn(&ArrowEntity), fields| -> Result<()> {
        let make = || {
            let arrow = actor(&world, &EntityType::ARROW);
            prepare(&arrow);
            Arc::new(arrow) as Arc<dyn EntityBase>
        };
        let mut arrow = make();
        assert!(!initialize_unpublished_arrow(&mut arrow));
        check_pair(arrow.as_ref(), make().as_ref(), fields, false)
    };
    fallback(|a| a.entity.fire_ticks.store(40, Relaxed), 5)?;
    fallback(|a| a.entity.set_custom_name_visible(true), 5)?;
    fallback(|a| a.set_critical(true), 4)?;
    fallback(|a| a.entity.tick_count.store(3, Relaxed), 4)?;
    let mut shared: Arc<dyn EntityBase> = Arc::new(actor(&world, &EntityType::SPECTRAL_ARROW));
    let alias = shared.clone();
    assert!(!initialize_unpublished_arrow(&mut shared));
    assert!(Arc::ptr_eq(&alias, &shared));
    check_pair(
        shared.as_ref(),
        &actor(&world, &EntityType::SPECTRAL_ARROW),
        3,
        false,
    )?;
    world.level.shutdown().await;
    Ok(())
}
