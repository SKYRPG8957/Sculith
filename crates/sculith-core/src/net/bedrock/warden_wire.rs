use super::{BedrockClient, mixed_content_session, split_raw_packet};
use crate::entity::{
    Entity, EntityBase,
    ai::test_support,
    mob::{Mob, warden::WardenEntity},
    player::Player,
};
use sculith_data::{Block, damage::DamageType, entity::EntityType};
use sculith_protocol::bedrock::client::set_actor_data::entity_data_flag;
use sculith_util::math::{position::BlockPos, vector2::Vector2, vector3::Vector3};
use sculith_world::cylindrical_chunk_iterator::Cylindrical;
use std::{
    num::NonZeroU8,
    sync::{Arc, PoisonError, atomic::Ordering::Relaxed},
};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
const ORIGIN: Vector3<f64> = Vector3::new(2.5, 100.0, 10.5);

// Read the actual per-client queue after packet hooks and version adaptation.
fn effects(client: &BedrockClient) -> Result<Vec<Vec<u8>>> {
    let mut queue = client.outgoing_packet_queue_recv.try_lock()?;
    let receiver = queue.as_mut().ok_or("missing client queue")?;
    let mut effects = Vec::new();
    while let Ok(packet) = receiver.try_recv() {
        let (id, _) = split_raw_packet(&packet.data).ok_or("invalid frame")?;
        if matches!(id, 86 | 118 | 123) {
            effects.push(packet.data.to_vec());
        }
    }
    Ok(effects)
}

// Independent Bedrock fixtures. PlaySound at (2.5,100,10.5) has signed eighth-block
// coordinates (20,800,84). Only 2259 has the two extra absent optional fields.
fn sound(protocol: u32, name: &str, volume: f32) -> Vec<u8> {
    let mut frame = vec![86, name.len() as u8];
    frame.extend_from_slice(name.as_bytes());
    frame.extend([40, 192, 12, 168, 1]);
    frame.extend(volume.to_le_bytes());
    frame.extend(1f32.to_le_bytes());
    frame.extend([1, 0, 0, 0]);
    if protocol == 2259 {
        frame.extend([0, 0]);
    }
    frame
}

fn beam(protocol: u32) -> Vec<Vec<u8>> {
    let mut frames = Vec::new();
    // A seven-block horizontal shot and the six positions beyond its victim.
    for step in 1..=13 {
        let mut frame = vec![118, 0, 1]; // Overworld, signed actor ID -1.
        for axis in [2.5 + step as f32, 101.6, 10.5] {
            frame.extend(axis.to_le_bytes());
        }
        frame.extend_from_slice(b"\x19minecraft:sonic_explosion\x00");
        frames.push(frame);
    }
    frames.push(sound(protocol, "mob.warden.sonic_boom", 3.0));
    frames
}

fn advance(w: &WardenEntity, count: i32) {
    for _ in 0..count {
        w.get_entity().tick_count.fetch_add(1, Relaxed);
        w.custom_server_ai_step(w);
    }
}

fn watch_spawn(viewer: &Player, radius: NonZeroU8) -> Cylindrical {
    let chunk = Vector2::new(0, 0);
    let view = Cylindrical::new(chunk, radius);
    viewer.watched_section.store(view);
    viewer
        .chunk_sender
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .mark_sent_out_of_band(chunk);
    view
}

async fn check(protocol: u32) -> Result<()> {
    let root = tempfile::tempdir()?;
    let other = tempfile::tempdir()?;
    crate::content::install_for_test(&root)?;
    let (_server, world, [viewer, java], client) = mixed_content_session(&root, "all").await;
    let foreign = test_support::world(&other);
    client.protocol_version.store(protocol, Relaxed);
    let radius = NonZeroU8::new(4).ok_or("radius")?;
    let view = watch_spawn(&viewer, radius);
    let w = WardenEntity::new(Entity::new(world.clone(), ORIGIN, &EntityType::WARDEN));
    assert!(world.spawn_entity(w.clone()));
    let tracked = world
        .entity_tracker
        .get_tracked_entity(w.get_entity().entity_id)
        .ok_or("untracked warden")?;
    tracked.update_player(&viewer, &world);
    assert!(tracked.is_seen_by(&viewer.gameprofile.id));
    let _ = effects(&client)?;
    let step = || w.mob_play_step_sound(&BlockPos::new(2, 99, 10), Block::STONE.default_state);
    step();
    assert_eq!(
        effects(&client)?,
        [sound(protocol, "mob.warden.step", 10.0)]
    );
    w.get_entity().set_silent(true);
    step();
    w.get_entity().set_silent(false);
    viewer
        .watched_section
        .store(Cylindrical::new(Vector2::new(50, 50), radius));
    step();
    viewer.watched_section.store(view);
    let previous = viewer.get_entity().pos.load();
    viewer
        .get_entity()
        .set_pos(ORIGIN + Vector3::new(161.0, 0.0, 0.0));
    step();
    viewer.get_entity().set_pos(previous);
    viewer.get_entity().world.store(foreign.clone());
    step();
    viewer.get_entity().world.store(world.clone());
    tracked.remove_player(&viewer);
    step();
    assert!(effects(&client)?.is_empty());
    tracked.update_player(&viewer, &world);
    assert!(tracked.is_seen_by(&viewer.gameprofile.id));

    let target = java.get_entity();
    target.set_pos(Vector3::new(9.5, 101.6 - target.get_eye_height(), 10.5));
    assert!(w.damage_with_context(
        w.as_ref(),
        1.0,
        DamageType::PLAYER_ATTACK,
        None,
        Some(java.as_ref()),
        Some(java.as_ref())
    ));
    advance(&w, 199);
    assert!(effects(&client)?.is_empty());
    advance(&w, 1);
    assert_eq!(
        effects(&client)?,
        [sound(protocol, "mob.warden.sonic_charge", 3.0)]
    );
    // Rejoining the tracking set restores the phase but must not replay the charge.
    tracked.remove_player(&viewer);
    tracked.update_player(&viewer, &world);
    assert!(tracked.is_seen_by(&viewer.gameprofile.id));
    advance(&w, 33);
    assert!(effects(&client)?.is_empty());
    advance(&w, 1);
    assert_eq!(effects(&client)?, beam(protocol));
    advance(&w, 26);
    assert!(effects(&client)?.is_empty());

    // A stale pairing must not send the next sound or beam across worlds.
    viewer.get_entity().world.store(foreign.clone());
    advance(&w, 40);
    assert_ne!(
        w.get_entity().bedrock_flags_two.load(Relaxed)
            & (1i64 << (entity_data_flag::SONIC_BOOM - 64)),
        0
    );
    advance(&w, 34);
    viewer.get_entity().world.store(world.clone());
    assert!(tracked.is_seen_by(&viewer.gameprofile.id));
    assert!(effects(&client)?.is_empty());

    tracked.remove_player(&viewer);
    world.players.store(Arc::default());
    java.client.java().ok_or("missing Java player")?.close();
    client.close().await;
    foreign.level.shutdown().await;
    world.level.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn warden_emits_one_tracked_sonic_wave_on_2225_and_2259() -> Result<()> {
    check(2225).await?;
    check(2259).await
}
