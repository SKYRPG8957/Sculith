use crate::{
    entity::{
        Entity, EntityBase,
        area_effect_cloud::AreaEffectCloudEntity,
        r#type::{from_type, load_entity_from_nbt},
    },
    net::bedrock::{BedrockClient, mixed_content_session, split_raw_packet},
};
use sculith_data::{bedrock_packet::ADD_ACTOR, damage::DamageType, entity::EntityType, item::Item};
use sculith_nbt::compound::NbtCompound;
use sculith_protocol::{
    bedrock::client::{
        CAddActor,
        set_actor_data::{MetadataValue, entity_data_key},
    },
    serial::PacketRead,
};
use sculith_util::{Difficulty, math::vector3::Vector3};
use sculith_world::{BEDROCK_26_63_PROTOCOL, BEDROCK_26_70_PROTOCOL};
use std::sync::{Arc, atomic::Ordering::Relaxed};

type Check = Result<(), Box<dyn std::error::Error>>;

const WAIT: i32 = 20;
const DURATION: i32 = 600;

async fn check_breath_packet(client: &BedrockClient, cloud: &dyn EntityBase, age: i32) -> Check {
    let mut outgoing = client.outgoing_packet_queue_recv.lock().await;
    let receiver = outgoing.as_mut().ok_or("missing Bedrock queue")?;
    for protocol in [BEDROCK_26_63_PROTOCOL, BEDROCK_26_70_PROTOCOL] {
        client.protocol_version.store(protocol, Relaxed);
        client.enqueue_spawn_packet(cloud);
        let packet = loop {
            if let Some((id, data)) = split_raw_packet(&receiver.try_recv()?.data)
                && i32::from(id) == ADD_ACTOR
            {
                let mut body = data.as_ref();
                let packet = CAddActor::read(&mut body)?;
                if packet.target_runtime_id.0 == cloud.get_entity().entity_id as u64 {
                    assert!(body.is_empty());
                    break packet;
                }
            }
        };
        assert_eq!(packet.actor_type, "minecraft:area_effect_cloud");
        let data = &packet.actor_data.0;
        for (key, expected) in [
            (entity_data_key::DATA_WAITING, (WAIT - age).max(0)),
            (
                entity_data_key::DATA_DURATION,
                DURATION - (age - WAIT).max(0),
            ),
            (entity_data_key::DATA_PARTICLE, 49),
        ] {
            let Some(MetadataValue::Int(value)) = data.get(&key) else {
                return Err(format!("missing integer {key} for protocol {protocol}").into());
            };
            assert_eq!(*value, expected, "{protocol} at age {age}, key {key}");
        }
        let Some(MetadataValue::Float(radius)) = data.get(&entity_data_key::DATA_RADIUS) else {
            return Err("missing cloud radius".into());
        };
        let Some(MetadataValue::Float(width)) = data.get(&entity_data_key::WIDTH) else {
            return Err("missing cloud width".into());
        };
        assert_eq!(*radius > 3.0, age >= WAIT);
        assert_eq!(*width, *radius * 2.0);
        assert_eq!(*width, cloud.get_entity().width());
        if age == WAIT + DURATION - 1 {
            assert!((*radius - 7.0).abs() < 1e-4);
        }
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn late_bedrock_viewers_get_active_breath_at_the_wait_boundary_and_after_reload() -> Check {
    let dir = tempfile::tempdir()?;
    crate::content::install_for_test(&dir)?;
    let (server, world, [viewer, java], client) = mixed_content_session(&dir, "all").await;
    client.set_player(viewer);
    let pos = Vector3::new(8.5, 70.0, 8.5);
    let owner = Entity::new(world.clone(), pos, &EntityType::ENDER_DRAGON);
    let mut cloud = AreaEffectCloudEntity::create_dragon_breath(
        Entity::new(world.clone(), pos, &EntityType::AREA_EFFECT_CLOUD),
        Some(&owner),
    );
    cloud.init_data_tracker();
    for age in 1..=21 {
        cloud.tick(cloud.as_ref(), &server);
        if age != 1 && age < 19 {
            continue;
        }
        if age == 21 {
            let mut record = NbtCompound::new();
            cloud.write_nbt(&mut record);
            cloud = load_entity_from_nbt(&record, pos, &world).ok_or("missing cloud")?;
            cloud.init_data_tracker();
            let saved = cloud
                .cast_any()
                .downcast_ref::<AreaEffectCloudEntity>()
                .ok_or("wrong cloud type")?;
            assert!(saved.owner.matches(&owner));
            let stack = saved.item_stack.lock().map_err(|_| "item")?;
            assert_eq!(stack.item.id, Item::DRAGON_BREATH.id);
            assert_eq!(stack.item_count, 0);
        }
        check_breath_packet(&client, cloud.as_ref(), age).await?;
    }
    assert!(world.spawn_entity(cloud.clone()));
    let origin = java.position();
    let health = java.living_entity.health.load();
    java.get_entity().set_pos(pos.add_raw(2.5, 0.0, 0.0));
    for _ in 22..25 {
        cloud.tick(cloud.as_ref(), &server);
        assert_eq!(java.living_entity.health.load(), health);
    }
    cloud.tick(cloud.as_ref(), &server);
    assert_eq!(java.living_entity.health.load(), health - 6.0);
    java.get_entity().set_pos(origin);

    let last = WAIT + DURATION - 1;
    for _ in 25..last {
        cloud.tick(cloud.as_ref(), &server);
    }
    assert!(!cloud.get_entity().is_removed());
    let mut record = NbtCompound::new();
    cloud.write_nbt(&mut record);
    world.remove_entity(cloud.as_ref());
    let restored = load_entity_from_nbt(&record, pos, &world).ok_or("expired early")?;
    restored.init_data_tracker();
    check_breath_packet(&client, restored.as_ref(), last).await?;
    assert!(world.spawn_entity(restored.clone()));
    restored.tick(restored.as_ref(), &server);
    assert!(restored.get_entity().is_removed());

    world.players.store(Arc::default());
    java.client.java().ok_or("missing Java session")?.close();
    client.clear_player();
    client.close().await;
    server.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn perched_breath_checks_the_disk_height_cooldown_and_dragon_owner() -> Check {
    let dir = tempfile::tempdir()?;
    crate::content::install_for_test(&dir)?;
    let (server, world, [viewer, java], client) = mixed_content_session(&dir, "all").await;
    world.set_difficulty(Difficulty::Normal);
    let pos = Vector3::new(8.5, 70.0, 8.5);
    let dragon = from_type(&EntityType::ENDER_DRAGON, pos, &world, uuid::Uuid::new_v4());
    world.spawn_entity_non_save(dragon.clone());
    let cloud = AreaEffectCloudEntity::create_perched_dragon_breath(
        Entity::new(world.clone(), pos, &EntityType::AREA_EFFECT_CLOUD),
        dragon.get_entity(),
    );
    assert!(world.spawn_entity(cloud.clone()));
    let tick = || cloud.tick(cloud.as_ref(), &server);
    let edge = &viewer.living_entity;
    let other = &java.living_entity;
    let start = edge.health.load();
    let initial = other.health.load();
    // Both hitboxes intersect the square, but only the first center is in range.
    edge.entity.set_pos(pos.add_raw(3.0, 0.0, 4.0));
    other.entity.set_pos(pos.add_raw(3.0, 0.0, 4.125));
    for _ in 0..20 {
        tick();
    }
    assert_eq!(edge.health.load(), start - 3.0);
    assert_eq!(other.health.load(), initial);
    assert_eq!(
        edge.get_last_damage_source(),
        Some((DamageType::INDIRECT_MAGIC, dragon.get_entity().entity_id))
    );
    // Isolate the cloud's reapplication delay from the player's hurt cooldown.
    edge.hurt_cooldown.store(0, Relaxed);
    other.entity.set_pos(pos.add_raw(0.0, 0.5, 0.0));
    for _ in 20..25 {
        tick();
    }
    assert_eq!(other.health.load(), initial);
    other.entity.set_pos(pos.add_raw(2.5, 0.49, 0.0));
    for _ in 25..29 {
        tick();
    }
    assert_eq!(other.health.load(), initial);
    tick();
    assert_eq!(other.health.load(), initial - 3.0);
    for _ in 30..39 {
        tick();
    }
    assert_eq!(edge.health.load(), start - 3.0);
    tick();
    assert_eq!(edge.health.load(), start - 6.0);

    world.players.store(Arc::default());
    java.client.java().ok_or("missing Java session")?.close();
    client.close().await;
    server.shutdown().await;
    Ok(())
}
