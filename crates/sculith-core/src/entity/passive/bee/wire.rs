use super::BeeEntity;
use crate::{
    entity::{Entity, EntityBase, bedrock_actor_spawn_packet},
    net::bedrock::mixed_content_session,
    plugin::{BoxFuture, EventHandler, EventPriority, server::packet::PacketSentEvent},
    server::Server,
};
use sculith_data::{bedrock_packet::SET_ACTOR_DATA, entity::EntityType};
use sculith_protocol::{
    bedrock::client::{CAddActor, CSetActorData},
    serial::{PacketRead, PacketWrite},
};
use sculith_util::math::{vector2::Vector2, vector3::Vector3};
use sculith_world::cylindrical_chunk_iterator::Cylindrical;
use std::{
    num::NonZero,
    sync::{Arc, Mutex, PoisonError},
};

struct Updates(Mutex<Vec<Vec<u8>>>);

impl EventHandler<PacketSentEvent> for Updates {
    fn handle_blocking<'a>(
        &'a self,
        _: &'a Arc<Server>,
        event: &'a mut PacketSentEvent,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            if event.packet_id == SET_ACTOR_DATA && event.player.client.bedrock().is_some() {
                self.0
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push(event.payload.to_vec());
            }
        })
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bedrock_bee_spawns_and_live_transitions_use_the_nectar_boolean()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    crate::content::install_for_test(&dir)?;
    let (server, world, [viewer, _java], client) = mixed_content_session(&dir, "entity.bee").await;
    client.set_player(viewer.clone());
    let home = Vector2::new(0, 0);
    viewer.watched_section.store(Cylindrical::new(
        home,
        NonZero::new(4).ok_or("invalid view radius")?,
    ));
    viewer
        .chunk_sender
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .mark_sent_out_of_band(home);
    let bee = BeeEntity::new(Entity::new(
        world.clone(),
        Vector3::new(10.5, 100.0, 10.5),
        &EntityType::BEE,
    ));
    assert!(world.spawn_entity(bee.clone()));
    world
        .entity_tracker
        .update_player_chunks(&viewer, &world, &[home]);
    let id = bee.get_entity().entity_id as u64;
    let updates = Arc::new(Updates(Mutex::default()));
    server.plugin_manager.register::<PacketSentEvent, _>(
        updates.clone(),
        EventPriority::Normal,
        true,
    );
    for carrying in [false, true, true, false] {
        bee.set_has_nectar(carrying);
        for current in [false, true] {
            let mut bytes = Vec::new();
            bedrock_actor_spawn_packet(bee.as_ref(), current).write(&mut bytes)?;
            let mut body = bytes.as_slice();
            let add = CAddActor::read(&mut body)?;
            assert!(body.is_empty());
            assert_eq!(add.actor_type, "minecraft:bee");
            assert_eq!(add.target_runtime_id.0, id);
            let mut props = Vec::new();
            add.synced_properties.write(&mut props)?;
            assert_eq!(props, [1, 0, 2 * u8::from(carrying), 0]);
        }
    }
    world.packets_seen().await;
    let mut live = Vec::new();
    for payload in updates
        .0
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .iter()
    {
        let mut body = payload.as_slice();
        let packet = CSetActorData::read(&mut body)?;
        assert!(body.is_empty());
        if packet.target_runtime_id.0 == id
            && let Some(&value) = packet.synced_properties.int_entries_list.get(&0)
        {
            live.push(value);
        }
    }
    assert_eq!(live, [1, 0]);
    world.players.store(Arc::default());
    client.clear_player();
    client.close().await;
    server.shutdown().await;
    Ok(())
}

#[test]
fn nectar_definition_matches_bds_1_26_63() -> Result<(), Box<dyn std::error::Error>> {
    use sculith_protocol::bedrock::client::CSyncActorProperty;
    // BDS 1.26.63.1 SyncActorProperty, payload only. Compound order is arbitrary.
    let mut capture = &[
        10, 0, 9, 10, 112, 114, 111, 112, 101, 114, 116, 105, 101, 115, 10, 2, 8, 4, 110, 97, 109,
        101, 20, 109, 105, 110, 101, 99, 114, 97, 102, 116, 58, 104, 97, 115, 95, 110, 101, 99,
        116, 97, 114, 3, 4, 116, 121, 112, 101, 4, 0, 8, 4, 116, 121, 112, 101, 13, 109, 105, 110,
        101, 99, 114, 97, 102, 116, 58, 98, 101, 101, 0,
    ][..];
    let native = CSyncActorProperty::read(&mut capture)?;
    assert!(capture.is_empty());
    let mut bytes = Vec::new();
    super::NECTAR_PROPERTY.write(&mut bytes)?;
    let mut body = bytes.as_slice();
    let advertised = CSyncActorProperty::read(&mut body)?;
    assert!(body.is_empty());
    assert_eq!(advertised.definition, native.definition);
    Ok(())
}
