use super::{BedrockClient, mixed_content_session, split_raw_packet};
use crate::entity::{
    Entity, EntityBase,
    ai::goal::{Goal, blaze_attack::BlazeShootFireballGoal},
    mob::{
        blaze::BlazeEntity,
        ghast::{GhastEntity, GhastShootFireballGoal},
    },
};
use sculith_data::entity::EntityType;
use sculith_util::math::{vector2::Vector2, vector3::Vector3};
use sculith_world::cylindrical_chunk_iterator::Cylindrical;
use std::{
    num::NonZeroU8,
    sync::{Arc, PoisonError, atomic::Ordering::Relaxed},
};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

fn sounds(client: &BedrockClient) -> Result<Vec<Vec<u8>>> {
    let mut queue = client.outgoing_packet_queue_recv.try_lock()?;
    let receiver = queue.as_mut().ok_or("no outgoing queue")?;
    let mut sounds = Vec::new();
    while let Ok(packet) = receiver.try_recv() {
        let (id, _) = split_raw_packet(&packet.data).ok_or("invalid frame")?;
        if matches!(id, 86 | 123) {
            sounds.push(packet.data.to_vec());
        }
    }
    Ok(sounds)
}

// Raw PlaySound at (12.5,100,2.5), signed coordinates in eighths of a block.
fn expected(protocol: u32, name: &str, volume: f32) -> Vec<u8> {
    let mut frame = vec![86, name.len() as u8];
    frame.extend_from_slice(name.as_bytes());
    frame.extend([200, 1, 192, 12, 40]);
    frame.extend(volume.to_le_bytes());
    frame.extend(1f32.to_le_bytes());
    frame.extend([1, 0, 0, 0]);
    if protocol == 2259 {
        frame.extend([0, 0]);
    }
    frame
}

async fn check(protocol: u32) -> Result<()> {
    let root = tempfile::tempdir()?;
    crate::content::install_for_test(&root)?;
    let (_server, world, [viewer, target], client) = mixed_content_session(&root, "all").await;
    client.protocol_version.store(protocol, Relaxed);
    let radius = NonZeroU8::new(4).ok_or("radius")?;
    let chunk = Vector2::new(0, 0);
    viewer
        .watched_section
        .store(Cylindrical::new(chunk, radius));
    viewer
        .chunk_sender
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .mark_sent_out_of_band(chunk);
    let origin = Vector3::new(12.5, 100.0, 2.5);
    let ghast = GhastEntity::new(Entity::new(world.clone(), origin, &EntityType::GHAST));
    assert!(world.spawn_entity(ghast.clone()));
    let tracker = world
        .entity_tracker
        .get_tracked_entity(ghast.get_entity().entity_id)
        .ok_or("ghast")?;
    tracker.update_player(&viewer, &world);
    assert!(tracker.is_seen_by(&viewer.gameprofile.id));
    ghast.mob_entity.set_target(Some(target.clone()));
    let mut goal = GhastShootFireballGoal::new(Arc::downgrade(&ghast));
    let _ = sounds(&client)?;
    for _ in 0..20 {
        goal.tick(ghast.as_ref());
    }
    assert_eq!(
        sounds(&client)?,
        [
            expected(protocol, "mob.ghast.charge", 5.0),
            expected(protocol, "mob.ghast.fireball", 0.7)
        ]
    );
    tracker.remove_player(&viewer);
    for _ in 0..60 {
        goal.tick(ghast.as_ref());
    }
    assert!(sounds(&client)?.is_empty());

    let blaze = BlazeEntity::new(Entity::new(world.clone(), origin, &EntityType::BLAZE));
    assert!(world.spawn_entity(blaze.clone()));
    let tracker = world
        .entity_tracker
        .get_tracked_entity(blaze.get_entity().entity_id)
        .ok_or("blaze")?;
    tracker.update_player(&viewer, &world);
    assert!(tracker.is_seen_by(&viewer.gameprofile.id));
    blaze.entity.set_target(Some(target.clone()));
    let mut goal = BlazeShootFireballGoal::new(Arc::downgrade(&blaze));
    let _ = sounds(&client)?;
    for _ in 0..73 {
        goal.tick(blaze.as_ref());
    }
    assert_eq!(
        sounds(&client)?,
        vec![expected(protocol, "mob.blaze.shoot", 2.0); 3]
    );
    blaze.get_entity().set_silent(true);
    for _ in 0..166 {
        goal.tick(blaze.as_ref());
    }
    assert!(sounds(&client)?.is_empty());
    tracker.remove_player(&viewer);
    world.players.store(Arc::default());
    target.client.java().ok_or("Java")?.close();
    client.close().await;
    world.level.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fireball_warning_and_shots_reach_tracked_bedrock_players_once() -> Result<()> {
    check(2225).await?;
    check(2259).await
}
