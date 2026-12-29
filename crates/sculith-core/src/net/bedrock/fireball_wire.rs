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
    effects(client, &[86, 123])
}

fn effects(client: &BedrockClient, ids: &[u16]) -> Result<Vec<Vec<u8>>> {
    let mut queue = client.outgoing_packet_queue_recv.try_lock()?;
    let receiver = queue.as_mut().ok_or("no outgoing queue")?;
    let mut sounds = Vec::new();
    while let Ok(packet) = receiver.try_recv() {
        let (id, _) = split_raw_packet(&packet.data).ok_or("invalid frame")?;
        if ids.contains(&id) {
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

// LevelEvent with signed VarInt (0x4000 | 49), absolute f32 position, data 0.
fn breath(pos: Vector3<f64>) -> Vec<u8> {
    let mut frame = vec![25, 0xe2, 0x80, 2];
    for value in [pos.x, pos.y, pos.z] {
        frame.extend((value as f32).to_le_bytes());
    }
    frame.push(0);
    frame
}

async fn dragon_attack(protocol: u32) -> Result<()> {
    use crate::entity::{
        boss::ender_dragon::{EnderDragonEntity, phase::EnderDragonPhase},
        projectile::ProjectileHit,
    };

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
    let base = Entity::new(world.clone(), origin, &EntityType::ENDER_DRAGON);
    base.set_rotation(180.0, 0.0);
    let dragon = EnderDragonEntity::new(base);
    assert!(world.spawn_entity(dragon.clone()));
    let watch = |actor: &dyn EntityBase| -> Result<()> {
        let tracker = world
            .entity_tracker
            .get_tracked_entity(actor.get_entity().entity_id)
            .ok_or("missing actor tracker")?;
        tracker.update_player(&viewer, &world);
        assert!(tracker.is_seen_by(&viewer.gameprofile.id));
        Ok(())
    };
    watch(dragon.as_ref())?;
    let next = || effects(&client, &[25, 86, 123]);
    let _ = next()?;
    dragon.set_phase(EnderDragonPhase::SitAttacking);
    dragon.ai_step();
    dragon.ai_step();
    assert_eq!(next()?, [expected(protocol, "mob.enderdragon.growl", 2.5)]);

    dragon.set_phase(EnderDragonPhase::SitBreathing);
    for _ in 0..9 {
        dragon.ai_step();
    }
    let mouth = dragon.parts[0].entity.bounding_box.load().get_center();
    let yaw = f64::from(180.0f32.to_radians());
    let direction = Vector3::new(yaw.sin(), 0.0, -yaw.cos());
    let pulses = [0.5, 1.0, 1.5, 2.0].map(|step| breath(mouth + direction * step));
    assert_eq!(next()?, pulses);

    let phase = EnderDragonPhase::Strafing;
    dragon.set_phase(phase);
    *dragon.target_player.lock().map_err(|_| "target lock")? = Some(target.gameprofile.id);
    let attack = dragon.phase_manager.get_phase(phase);
    for _ in 0..5 {
        attack.tick(&dragon);
    }
    assert_eq!(next()?, [expected(protocol, "mob.ghast.fireball", 2.0)]);
    let shot = world
        .entities
        .load()
        .iter()
        .find(|actor| actor.get_entity().entity_type == &EntityType::DRAGON_FIREBALL)
        .cloned()
        .ok_or("missing dragon fireball")?;
    watch(shot.as_ref())?;
    shot.get_entity().set_pos(origin);
    let _ = next()?;
    shot.on_hit(ProjectileHit::Entity {
        entity: target.clone(),
        hit_pos: origin,
        normal: Vector3::new(0.0, 0.0, -1.0),
    });
    assert_eq!(
        next()?,
        [breath(origin), expected(protocol, "random.explode", 2.0)]
    );

    dragon.get_entity().set_silent(true);
    dragon.set_phase(EnderDragonPhase::SitAttacking);
    dragon.ai_step();
    assert!(next()?.is_empty());
    world.players.store(Arc::default());
    target.client.java().ok_or("Java")?.close();
    client.close().await;
    world.level.shutdown().await;
    Ok(())
}

async fn crystal_beam(protocol: u32) -> Result<()> {
    use crate::entity::decoration::end_crystal::EndCrystalEntity;
    use sculith_protocol::{
        bedrock::client::{
            add_actor::CAddActor,
            set_actor_data::{
                CSetActorData, MetadataValue, SyncedActorDataList, entity_data_flag,
                entity_data_key,
            },
        },
        serial::PacketRead,
    };
    use sculith_util::math::position::BlockPos;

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
    let pos = Vector3::new(12.5, 100.0, 2.5);
    let base = Entity::new(world.clone(), pos, &EntityType::END_CRYSTAL);
    let id = base.entity_id as u64;
    let crystal = Arc::new(EndCrystalEntity::new(base));
    let first = BlockPos::new(-32, 85, 17);
    crystal.set_beam_target(Some(first));
    let _ = effects(&client, &[13, 39])?;
    assert!(world.spawn_entity(crystal.clone()));
    let tracker = world
        .entity_tracker
        .get_tracked_entity(crystal.get_entity().entity_id)
        .ok_or("missing crystal")?;
    tracker.update_player(&viewer, &world);
    assert!(tracker.is_seen_by(&viewer.gameprofile.id));
    let mut packets = effects(&client, &[13])?;
    assert_eq!(packets.len(), 1);
    let frame = packets.pop().ok_or("missing spawn")?;
    let (_, body) = split_raw_packet(&frame.into()).ok_or("spawn header")?;
    let mut payload = body.as_ref();
    let spawn = CAddActor::read(&mut payload)?;
    assert!(payload.is_empty());
    assert_eq!(spawn.target_runtime_id.0, id);
    assert_eq!(spawn.actor_type, "minecraft:ender_crystal");
    let check = |data: &SyncedActorDataList, pos: BlockPos, bottom: bool| -> Result<()> {
        let Some(MetadataValue::ItemPos(aim)) = data.0.get(&entity_data_key::BLOCK_TARGET) else {
            return Err("missing beam target".into());
        };
        assert_eq!(*aim, pos);
        let Some(MetadataValue::Int64(flags)) = data.0.get(&entity_data_key::FLAGS) else {
            return Err("missing crystal flags".into());
        };
        assert_eq!(
            *flags & (1i64 << entity_data_flag::SHOW_BOTTOM) != 0,
            bottom
        );
        assert_ne!(*flags & (1i64 << entity_data_flag::FIRE_IMMUNE), 0);
        Ok(())
    };
    check(&spawn.actor_data, first, true)?;
    let top = BlockPos::new(0, 128, 0);
    for (aim, bottom) in [(Some(top), false), (None, true)] {
        crystal.set_beam_target(aim);
        crystal.set_show_bottom(bottom);
        crystal.get_entity().send_dirty_entity_data();
        let mut packets = effects(&client, &[39])?;
        assert_eq!(packets.len(), 1);
        let frame = packets.pop().ok_or("missing update")?;
        let (_, body) = split_raw_packet(&frame.into()).ok_or("update header")?;
        let mut payload = body.as_ref();
        let data = CSetActorData::read(&mut payload)?;
        assert!(payload.is_empty());
        assert_eq!(data.target_runtime_id.0, id);
        check(&data.actor_data, aim.unwrap_or(BlockPos::ZERO), bottom)?;
    }
    world.players.store(Arc::default());
    target.client.java().ok_or("Java")?.close();
    client.close().await;
    world.level.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn crystal_beams_retarget_and_clear_for_both_bedrock_protocols() -> Result<()> {
    crystal_beam(2225).await?;
    crystal_beam(2259).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dragon_attack_cues_reach_both_bedrock_protocols_in_phase_order() -> Result<()> {
    dragon_attack(2225).await?;
    dragon_attack(2259).await
}
