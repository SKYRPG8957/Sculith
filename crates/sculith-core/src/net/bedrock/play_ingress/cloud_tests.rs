use crate::{
    entity::{
        Entity, EntityBase, area_effect_cloud::AreaEffectCloudEntity, r#type::load_entity_from_nbt,
    },
    net::bedrock::{mixed_content_session, split_raw_packet},
};
use sculith_data::{bedrock_packet::ADD_ACTOR, entity::EntityType, item::Item};
use sculith_nbt::compound::NbtCompound;
use sculith_protocol::{
    bedrock::client::{
        CAddActor,
        set_actor_data::{MetadataValue, entity_data_key},
    },
    serial::PacketRead,
};
use sculith_util::math::vector3::Vector3;
use sculith_world::{BEDROCK_26_63_PROTOCOL, BEDROCK_26_70_PROTOCOL};
use std::sync::{Arc, atomic::Ordering::Relaxed};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn late_bedrock_viewers_get_active_breath_at_the_wait_boundary_and_after_reload()
-> Result<(), Box<dyn std::error::Error>> {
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
    {
        let mut outgoing = client.outgoing_packet_queue_recv.lock().await;
        let receiver = outgoing.as_mut().ok_or("missing Bedrock queue")?;
        for age in 1..=21 {
            cloud.tick(cloud.as_ref(), &server);
            if age < 19 {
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
            for protocol in [BEDROCK_26_63_PROTOCOL, BEDROCK_26_70_PROTOCOL] {
                client.protocol_version.store(protocol, Relaxed);
                client.enqueue_spawn_packet(cloud.as_ref());
                let payload = loop {
                    if let Some((id, data)) = split_raw_packet(&receiver.try_recv()?.data)
                        && i32::from(id) == ADD_ACTOR
                    {
                        break data;
                    }
                };
                let mut body = payload.as_ref();
                let packet = CAddActor::read(&mut body)?;
                assert!(body.is_empty());
                assert_eq!(packet.actor_type, "minecraft:area_effect_cloud");
                let data = &packet.actor_data.0;
                let Some(MetadataValue::Byte(waiting)) = data.get(&entity_data_key::DATA_WAITING)
                else {
                    return Err("missing cloud waiting flag".into());
                };
                assert_eq!(*waiting, i8::from(age < 20), "{protocol} at age {age}");
                let Some(MetadataValue::Float(radius)) = data.get(&entity_data_key::DATA_RADIUS)
                else {
                    return Err("missing cloud radius".into());
                };
                assert_eq!(*radius > 3.0, age >= 20);
            }
        }
    }
    assert!(world.spawn_entity(cloud.clone()));
    let origin = java.position();
    let health = java.living_entity.health.load();
    java.get_entity().set_pos(pos);
    cloud.tick(cloud.as_ref(), &server);
    assert_eq!(java.living_entity.health.load(), health - 6.0);
    java.get_entity().set_pos(origin);

    for _ in 22..AreaEffectCloudEntity::DRAGON_BREATH_DURATION {
        cloud.tick(cloud.as_ref(), &server);
    }
    assert!(!cloud.get_entity().is_removed());
    cloud.tick(cloud.as_ref(), &server);
    assert!(cloud.get_entity().is_removed());

    world.players.store(Arc::default());
    java.client.java().ok_or("missing Java session")?.close();
    client.clear_player();
    client.close().await;
    server.shutdown().await;
    Ok(())
}
