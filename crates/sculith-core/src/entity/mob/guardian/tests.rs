use super::GuardianEntity;
use crate::entity::{
    Entity, EntityBase,
    ai::test_support::world,
    mob::{Mob, elder_guardian::ElderGuardianEntity},
    r#type::from_type,
};
use crate::world::World;
use sculith_data::{Block, entity::EntityType};
use sculith_protocol::{
    VarInt,
    bedrock::client::set_actor_data::{MetadataValue, entity_data_key},
};
use sculith_util::{
    math::{position::BlockPos, vector3::Vector3},
    version::JavaMinecraftVersion,
};
use sculith_world::{chunk::ChunkData, world::BlockFlags};
use std::sync::{Arc, atomic::Ordering::Relaxed};
use uuid::Uuid;

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn guardian(w: &Arc<World>, elder: bool) -> Arc<dyn Mob> {
    w.level.loaded_chunks.insert(
        BlockPos::new(6, 64, 2).chunk_position(),
        ChunkData::empty_sync(0, 0),
    );
    let kind = if elder {
        &EntityType::ELDER_GUARDIAN
    } else {
        &EntityType::GUARDIAN
    };
    let actor = Entity::new(w.clone(), Vector3::new(6.5, 64.0, 2.5), kind);
    let hunter: Arc<dyn Mob> = if elder {
        ElderGuardianEntity::new(actor)
    } else {
        GuardianEntity::new(actor)
    };
    hunter.init_data_tracker();
    hunter
}

fn prey(w: &Arc<World>, z: f64) -> Arc<dyn EntityBase> {
    from_type(
        &EntityType::IRON_GOLEM,
        Vector3::new(6.5, 64.0, z),
        w,
        Uuid::new_v4(),
    )
}

fn advance(actor: &dyn Mob, ticks: std::ops::RangeInclusive<i32>) {
    for tick in ticks {
        actor.get_entity().tick_count.store(tick, Relaxed);
        actor.get_mob_entity().server_ai_step(actor, actor);
    }
}

fn beam_target(actor: &dyn Mob) -> Option<i64> {
    if let MetadataValue::Int64(value) = actor
        .mob_bedrock_spawn_metadata()?
        .0
        .get(&entity_data_key::TARGET)?
    {
        Some(*value)
    } else {
        None
    }
}

fn java_target(actor: &dyn Mob, version: JavaMinecraftVersion) -> Option<i32> {
    let bytes = actor.mob_java_spawn_metadata(version)?;
    // 26.3/26.4 guardian attack target. Its data type is a VarInt.
    let mut tail = bytes.strip_prefix(&[17, 1])?;
    let id = VarInt::decode(&mut tail).ok()?.0;
    (tail == [255]).then_some(id)
}

#[tokio::test]
async fn beam_warms_up_tracks_and_hits_only_at_the_species_deadline() -> TestResult {
    for (elder, impact) in [(false, 90), (true, 70)] {
        let folder = tempfile::tempdir()?;
        crate::content::install_for_test(&folder)?;
        let (server, w, _players, client) =
            crate::net::bedrock::mixed_content_session(&folder, "all").await;
        w.players.store(Arc::default());
        let actor = guardian(&w, elder);
        let victim = prey(&w, 10.5);
        let health = &victim.get_living_entity().ok_or("missing victim")?.health;
        let hp = health.load();
        let id = victim.get_entity().entity_id;
        actor.get_mob_entity().set_target(Some(victim.clone()));
        advance(actor.as_ref(), 1..=9);
        assert_eq!(beam_target(actor.as_ref()), Some(i64::from(id)));
        assert_eq!(
            java_target(actor.as_ref(), JavaMinecraftVersion::V_26_4),
            Some(0)
        );
        advance(actor.as_ref(), 10..=10);
        assert_eq!(beam_target(actor.as_ref()), Some(i64::from(id)));
        for version in [JavaMinecraftVersion::V_26_3, JavaMinecraftVersion::V_26_4] {
            assert_eq!(java_target(actor.as_ref(), version), Some(id));
        }
        advance(actor.as_ref(), 11..=impact - 1);
        assert_eq!(beam_target(actor.as_ref()), Some(i64::from(id)));
        assert_eq!(hp, health.load());
        advance(actor.as_ref(), impact..=impact);
        assert!(health.load() < hp);
        assert!(actor.get_mob_entity().get_target().is_none());
        assert_eq!(beam_target(actor.as_ref()), Some(0));
        let remaining = health.load();
        advance(actor.as_ref(), impact + 1..=impact + 6);
        assert_eq!(remaining, health.load());
        client.close().await;
        server.shutdown().await;
    }
    Ok(())
}

#[tokio::test]
async fn beam_cannot_transfer_charge_or_damage_through_a_wall() -> TestResult {
    let folder = tempfile::tempdir()?;
    let w = world(&folder);
    let actor = guardian(&w, false);
    let original = prey(&w, 10.5);
    let next = prey(&w, 12.5);
    let hp = &next.get_living_entity().ok_or("missing victim")?.health;
    let before = hp.load();
    actor.get_mob_entity().set_target(Some(original.clone()));
    advance(actor.as_ref(), 1..=80);
    assert_eq!(
        beam_target(actor.as_ref()),
        Some(i64::from(original.get_entity().entity_id))
    );
    actor.get_mob_entity().set_target(Some(next.clone()));
    advance(actor.as_ref(), 81..=86);
    assert_ne!(
        beam_target(actor.as_ref()),
        Some(i64::from(original.get_entity().entity_id))
    );
    assert_eq!(
        java_target(actor.as_ref(), JavaMinecraftVersion::V_26_3),
        Some(0)
    );
    advance(actor.as_ref(), 87..=104);
    assert_eq!(hp.load(), before);
    assert_eq!(
        beam_target(actor.as_ref()),
        Some(i64::from(next.get_entity().entity_id))
    );
    for y in 64..=67 {
        w.set_block_state(
            &BlockPos::new(6, y, 6),
            Block::STONE.default_state.id,
            BlockFlags::SKIP_BLOCK_ADDED_CALLBACK | BlockFlags::UPDATE_KNOWN_SHAPE,
        );
    }
    advance(actor.as_ref(), 105..=189);
    assert_eq!(hp.load(), before);
    assert_eq!(beam_target(actor.as_ref()), Some(0));
    w.level.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn only_the_elder_can_charge_at_close_range() -> TestResult {
    for elder in [false, true] {
        let folder = tempfile::tempdir()?;
        let w = world(&folder);
        let actor = guardian(&w, elder);
        let near = prey(&w, 5.5);
        actor.get_mob_entity().set_target(Some(near.clone()));
        advance(actor.as_ref(), 1..=12);
        assert_eq!(beam_target(actor.as_ref()).is_some_and(|id| id > 0), elder);
        w.level.shutdown().await;
    }
    Ok(())
}
