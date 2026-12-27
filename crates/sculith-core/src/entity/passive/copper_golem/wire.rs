use super::{CopperGolemEntity, CopperGolemState, WeatherState};
use crate::entity::{Entity, ai::test_support::world, bedrock_actor_spawn_packet};
use sculith_data::entity::EntityType;
use sculith_protocol::{
    bedrock::client::CAddActor,
    serial::{PacketRead, PacketWrite},
};
use sculith_util::math::vector3::Vector3;

#[tokio::test]
async fn copper_spawn_matches_both_protocols_for_every_age_and_action()
-> Result<(), Box<dyn std::error::Error>> {
    let folder = tempfile::tempdir()?;
    let level = world(&folder);
    let golem = CopperGolemEntity::new(Entity::new(
        level.clone(),
        Vector3::new(8.5, 64.0, 8.5),
        &EntityType::COPPER_GOLEM,
    ));
    assert!(level.spawn_entity(golem.clone()));
    for age in 0..=3 {
        golem.set_weather_state(WeatherState::from_id(age));
        for action in 0..=4 {
            golem.set_state(CopperGolemState::from_id(action));
            for current in [false, true] {
                let mut bytes = Vec::new();
                bedrock_actor_spawn_packet(golem.as_ref(), current).write(&mut bytes)?;
                let mut body = bytes.as_slice();
                let add = CAddActor::read(&mut body)?;
                assert!(body.is_empty());
                assert_eq!(add.actor_type, "minecraft:copper_golem");
                let p = add.synced_properties.int_entries_list;
                assert_eq!(p.len(), 3);
                assert_eq!(p.get(&0), Some(&action));
                assert_eq!(p.get(&1), Some(&0));
                assert_eq!(p.get(&2), Some(&age));
            }
        }
    }
    level.level.shutdown().await;
    Ok(())
}

#[test]
fn copper_schema_uses_the_bedrock_enum_order() -> Result<(), Box<dyn std::error::Error>> {
    use sculith_protocol::bedrock::client::CSyncActorProperty;
    // BDS 1.26.63.1 SyncActorProperty payload for a copper golem.
    let mut wire = &[
        10, 0, 9, 10, 112, 114, 111, 112, 101, 114, 116, 105, 101, 115, 10, 6, 9, 4, 101, 110, 117,
        109, 8, 10, 4, 110, 111, 110, 101, 4, 116, 97, 107, 101, 9, 116, 97, 107, 101, 95, 102, 97,
        105, 108, 3, 112, 117, 116, 8, 112, 117, 116, 95, 102, 97, 105, 108, 8, 4, 110, 97, 109,
        101, 27, 109, 105, 110, 101, 99, 114, 97, 102, 116, 58, 99, 104, 101, 115, 116, 95, 105,
        110, 116, 101, 114, 97, 99, 116, 105, 111, 110, 3, 4, 116, 121, 112, 101, 6, 0, 8, 4, 110,
        97, 109, 101, 20, 109, 105, 110, 101, 99, 114, 97, 102, 116, 58, 104, 97, 115, 95, 102,
        108, 111, 119, 101, 114, 3, 4, 116, 121, 112, 101, 4, 0, 9, 4, 101, 110, 117, 109, 8, 8,
        10, 117, 110, 111, 120, 105, 100, 105, 122, 101, 100, 7, 101, 120, 112, 111, 115, 101, 100,
        9, 119, 101, 97, 116, 104, 101, 114, 101, 100, 8, 111, 120, 105, 100, 105, 122, 101, 100,
        8, 4, 110, 97, 109, 101, 25, 109, 105, 110, 101, 99, 114, 97, 102, 116, 58, 111, 120, 105,
        100, 97, 116, 105, 111, 110, 95, 108, 101, 118, 101, 108, 3, 4, 116, 121, 112, 101, 6, 0,
        8, 4, 116, 121, 112, 101, 22, 109, 105, 110, 101, 99, 114, 97, 102, 116, 58, 99, 111, 112,
        112, 101, 114, 95, 103, 111, 108, 101, 109, 0,
    ][..];
    let original = CSyncActorProperty::read(&mut wire)?;
    assert!(wire.is_empty());
    let mut bytes = Vec::new();
    super::GOLEM_PROPERTIES.write(&mut bytes)?;
    let mut actual = bytes.as_slice();
    let sent = CSyncActorProperty::read(&mut actual)?;
    assert!(actual.is_empty());
    assert_eq!(sent.definition, original.definition);
    Ok(())
}
