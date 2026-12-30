use super::{BedrockClient, mixed_block_session, split_raw_packet};
use crate::{
    plugin::{BoxFuture, EventHandler, EventPriority, server::packet::PacketSentEvent},
    server::Server,
};
use bytes::Bytes;
use sculith_data::sound::{Sound, SoundCategory};
use sculith_protocol::{
    ConnectionState, MultiVersionJavaPacket,
    java::client::play::{CSoundEffect, CStopSound},
    ser::{NetworkReadExt, NetworkReadSliceExt},
};
use sculith_util::{math::vector3::Vector3, version::JavaMinecraftVersion};
use std::sync::{Arc, Mutex, PoisonError, atomic::Ordering::Relaxed};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
const POS: Vector3<f64> = Vector3::new(1.0, 2.0, 3.0);
const CATEGORY: SoundCategory = SoundCategory::Players;
const CUSTOM: &str = "guild:entity.experience_orb.pickup";
const ORB: &str = "minecraft:entity.experience_orb.pickup";
const ALIAS: &str = "ENTITY_EXPERIENCE_ORB_PICKUP";

#[derive(Default)]
struct JavaSounds(Mutex<Vec<(i32, Bytes)>>);

impl EventHandler<PacketSentEvent> for JavaSounds {
    fn handle_blocking<'a>(
        &'a self,
        _: &'a Arc<Server>,
        event: &'a mut PacketSentEvent,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            if let Some(client) = event.player.client.java() {
                let version = client.version.load();
                if event.packet_id == CSoundEffect::to_id(version)
                    || event.packet_id == CStopSound::to_id(version)
                {
                    self.0
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .push((event.packet_id, event.payload.clone()));
                }
            }
        })
    }
}

fn java_frames(observer: &JavaSounds, version: JavaMinecraftVersion) -> Result<()> {
    let packets = std::mem::take(&mut *observer.0.lock().unwrap_or_else(PoisonError::into_inner));
    let play = CSoundEffect::to_id(version);
    let stop = CStopSound::to_id(version);
    let ids: Vec<_> = packets.iter().map(|p| p.0).collect();
    assert_eq!(ids, [play, play, play, stop, play, stop, stop, stop]);
    for (index, sound) in [
        (0, Sound::EntityExperienceOrbPickup),
        (1, Sound::BlockNoteBlockPling),
    ] {
        let wire_id = sculith_data::java::sound(sound as u16, version).ok_or("Java sound")?;
        let mut data = packets[index].1.as_ref();
        assert_eq!(data.get_var_int()?.0, i32::from(wire_id) + 1);
        assert_eq!(data.get_var_int()?.0, CATEGORY as i32);
    }
    for (index, name) in [(2, ORB), (4, CUSTOM)] {
        let mut start = vec![0, u8::try_from(name.len())?];
        start.extend(name.as_bytes());
        start.extend([0, CATEGORY as u8]);
        assert!(packets[index].1.starts_with(&start));
        let mut end = vec![2, u8::try_from(name.len())?];
        end.extend(name.as_bytes());
        assert_eq!(packets[index + 1].1.as_ref(), end);
    }
    assert_eq!(packets[6].1.as_ref(), [1, CATEGORY as u8]);
    assert_eq!(packets[7].1.as_ref(), [0]);
    Ok(())
}

fn bedrock_frames(client: &BedrockClient, protocol: u32) -> Result<()> {
    let mut queue = client.outgoing_packet_queue_recv.try_lock()?;
    let rx = queue.as_mut().ok_or("Bedrock receiver")?;
    let mut packets = Vec::new();
    while let Ok(packet) = rx.try_recv() {
        let (id, _) = split_raw_packet(&packet.data).ok_or("Bedrock frame")?;
        if matches!(id, 86 | 87) {
            packets.push(packet.data);
        }
    }
    let expected = [
        (86, "random.orb"),
        (86, "note.pling"),
        (86, "random.orb"),
        (87, "random.orb"),
        (86, CUSTOM),
        (87, CUSTOM),
        (87, ""),
    ];
    assert_eq!(packets.len(), expected.len());
    for (packet, (id, name)) in packets.iter().zip(expected) {
        let mut frame = vec![id, u8::try_from(name.len())?];
        frame.extend(name.as_bytes());
        if id == 86 {
            frame.extend([16, 32, 48]); // signed eighth-block coordinates
            frame.extend(1.0f32.to_le_bytes());
            frame.extend(0.75f32.to_le_bytes());
            frame.extend([1, 0, 0, 0]);
            if protocol == 2259 {
                frame.extend([0, 0]);
            }
        } else {
            frame.extend([u8::from(name.is_empty()), 0]);
        }
        assert_eq!(packet.as_ref(), frame);
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plugin_sounds_preserve_selectors_on_player_and_world_packets() -> Result<()> {
    use JavaMinecraftVersion::{V_26_3, V_26_4, V_26_4_1};

    let dir = tempfile::tempdir()?;
    let (server, world, [bedrock, java], client) = mixed_block_session(&dir).await;
    let connection = java.client.java().ok_or("Java client")?;
    connection.connection_state.store(ConnectionState::Play);
    connection.set_player(java.clone());
    client.set_player(bedrock.clone());
    let observer = Arc::new(JavaSounds::default());
    server.plugin_manager.register::<PacketSentEvent, _>(
        observer.clone(),
        EventPriority::Normal,
        true,
    );
    for (protocol, version) in [(2225, V_26_3), (2259, V_26_4), (2259, V_26_4_1)] {
        connection.version.store(version);
        client.protocol_version.store(protocol, Relaxed);
        for player in [&java, &bedrock] {
            player.play_sound(
                Sound::EntityExperienceOrbPickup as u16,
                CATEGORY,
                &POS,
                1.0,
                0.75,
                1,
            );
        }
        world.play_plugin_sound(Sound::BlockNoteBlockPling, CATEGORY, &POS, 1.0, 0.75);
        world.play_custom_sound(ALIAS, CATEGORY, &POS, 1.0, 0.75);
        for player in [&java, &bedrock] {
            player.stop_sound(Some(ALIAS.into()), None);
            player.play_custom_sound(CUSTOM, CATEGORY, &POS, 1.0, 0.75);
            player.stop_sound(Some(CUSTOM.into()), None);
            player.stop_sound(None, Some(CATEGORY));
            player.stop_sound(None, None);
        }
        java_frames(&observer, version)?;
        bedrock_frames(&client, protocol)?;
    }
    connection.clear_player();
    client.clear_player();
    world.players.store(Arc::default());
    client.close().await;
    server.shutdown().await;
    Ok(())
}

fn trigger_ice_sounds(
    world: &Arc<crate::world::World>,
    player: &Arc<crate::entity::player::Player>,
) -> Result<()> {
    use crate::{
        entity::{
            Entity, EntityBase,
            mob::{Mob, RangedAttackMob, zombie::frostbite::FrostbiteEntity},
            projectile::{ProjectileHit, snowball::SnowballEntity},
        },
        item::{ItemBehaviour, items::snowball::SnowBallItem},
    };
    use sculith_data::{
        Block, BlockDirection, effect::StatusEffect, entity::EntityType, item::Item,
        item_stack::ItemStack, potion::Effect,
    };
    use sculith_util::math::position::BlockPos;

    let origin = Vector3::new(11.0, 100.0, 10.5);
    let mob = FrostbiteEntity::new(Entity::new(world.clone(), origin, &EntityType::FROSTBITE));
    let target: Arc<dyn EntityBase> = player.clone();
    mob.play_ambient_sound();
    mob.make_sound(EntityType::FROSTBITE.hurt_sound.ok_or("hurt")?);
    mob.make_sound(EntityType::FROSTBITE.death_sound.ok_or("death")?);
    mob.mob_play_step_sound(&BlockPos::new(11, 99, 10), Block::STONE.default_state);
    mob.perform_ranged_attack(&target, 1.0);
    mob.get_entity().set_silent(true);
    mob.play_ambient_sound();
    mob.perform_ranged_attack(&target, 1.0);
    mob.get_entity().set_silent(false);
    mob.get_entity().set_pos(Vector3::new(200.0, 100.0, 10.5));
    mob.play_ambient_sound();

    player
        .inventory
        .set_held_item(ItemStack::new(1, &Item::ICE_BALL));
    SnowBallItem.normal_use(&Item::ICE_BALL, player);
    for (kind, silent) in [
        (&EntityType::ICE_BALL, false),
        (&EntityType::ICE_BALL, true),
        (&EntityType::SNOWBALL, false),
    ] {
        let ball = SnowballEntity::new(Entity::new(world.clone(), origin, kind));
        ball.get_entity().set_silent(silent);
        ball.on_hit(ProjectileHit::Block {
            pos: BlockPos::new(11, 99, 10),
            face: BlockDirection::Up,
            hit_pos: Vector3::new(11.25, 100.0, 10.625),
            normal: Vector3::new(0.0, 1.0, 0.0),
            world_border: false,
        });
    }

    for duration in [60, 120] {
        player.living_entity.add_effect(Effect {
            effect_type: &StatusEffect::FREEZING,
            duration,
            amplifier: 0,
            ambient: false,
            show_particles: true,
            show_icon: true,
            blend: false,
        });
    }
    assert!(player.living_entity.remove_effect(&StatusEffect::FREEZING));
    Ok(())
}

fn ice_sound_frames(observer: &JavaSounds, version: JavaMinecraftVersion) -> Result<()> {
    use Sound::{
        EntitySnowballThrow, EntityZombieAmbient, EntityZombieDeath, EntityZombieHurt,
        EntityZombieStep,
    };
    use SoundCategory::{Hostile, Neutral, Players};
    let packets = std::mem::take(&mut *observer.0.lock().unwrap_or_else(PoisonError::into_inner));
    let modern = version.uses_26_4_layout();
    let mut packets = packets.into_iter();
    let mob = [88, 800, 84];
    let player = [100, 800, 84];
    let impact = [90, 800, 85];
    let throw = if modern { Players } else { Neutral };
    let frost = |event, old, volume| (event, Some(old), Hostile, mob, volume);
    let snowball = Some(EntitySnowballThrow);
    for (event, previous, category, position, volume) in [
        frost("entity.frostbite.ambient", EntityZombieAmbient, 1.0f32),
        frost("entity.frostbite.hurt", EntityZombieHurt, 1.0),
        frost("entity.frostbite.death", EntityZombieDeath, 1.0),
        frost("entity.frostbite.step", EntityZombieStep, 0.15),
        frost("entity.frostbite.throw", EntitySnowballThrow, 1.0),
        ("entity.ice_ball.throw", snowball, throw, player, 0.5),
        ("entity.ice_ball.break", None, Neutral, impact, 0.5),
        ("event.mob_effect.freezing", None, Players, player, 1.0),
    ] {
        if !modern && previous.is_none() {
            continue;
        }
        let (id, payload) = packets.next().ok_or(event)?;
        assert_eq!(id, CSoundEffect::to_id(version));
        let mut body = payload.as_ref();
        let holder = body.get_var_int()?.0;
        if modern {
            assert_eq!(holder, 0);
            assert_eq!(body.get_str_borrowed()?, format!("minecraft:{event}"));
            assert!(!body.get_bool()?);
        } else {
            assert_eq!(holder, previous.ok_or(event)? as i32 + 1);
        }
        assert_eq!(body.get_var_int()?.0, category as i32);
        assert_eq!(
            [body.get_i32_be()?, body.get_i32_be()?, body.get_i32_be()?],
            position
        );
        assert_eq!(body.get_f32_be()?.to_bits(), volume.to_bits());
        let pitch = body.get_f32_be()?;
        if event.starts_with("entity.ice_ball.") || (event == "entity.frostbite.throw" && modern) {
            assert!((0.4 / 1.2..=0.5).contains(&pitch));
        } else if matches!(
            event,
            "entity.frostbite.ambient" | "entity.frostbite.hurt" | "entity.frostbite.death"
        ) {
            assert!((0.8..=1.2).contains(&pitch));
        } else {
            assert_eq!(pitch.to_bits(), 1.0f32.to_bits());
        }
        let _seed = body.get_i64_be()?;
        assert!(body.is_empty());
    }
    assert!(
        packets.next().is_none(),
        "duplicate, silent or distant sound"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn frostbite_ice_ball_and_freezing_sounds_follow_the_listeners_version() -> Result<()> {
    use JavaMinecraftVersion::{V_26_3, V_26_4, V_26_4_1};
    let dir = tempfile::tempdir()?;
    crate::content::install_for_test(&dir)?;
    let (server, world, [bedrock, java], client) = mixed_block_session(&dir).await;
    let connection = java.client.java().ok_or("Java client")?;
    connection.connection_state.store(ConnectionState::Play);
    connection.set_player(java.clone());
    client.set_player(bedrock.clone());
    let observer = Arc::new(JavaSounds::default());
    server.plugin_manager.register::<PacketSentEvent, _>(
        observer.clone(),
        EventPriority::Normal,
        true,
    );
    for (protocol, version) in [(2225, V_26_3), (2259, V_26_4), (2259, V_26_4_1)] {
        connection.version.store(version);
        client.protocol_version.store(protocol, Relaxed);
        trigger_ice_sounds(&world, &java)?;
        ice_sound_frames(&observer, version)?;
        let mut queue = client.outgoing_packet_queue_recv.try_lock()?;
        let rx = queue.as_mut().ok_or("Bedrock receiver")?;
        while let Ok(packet) = rx.try_recv() {
            let (id, _) = split_raw_packet(&packet.data).ok_or("Bedrock frame")?;
            assert_ne!(i32::from(id), sculith_data::bedrock_packet::PLAY_SOUND);
        }
    }
    connection.clear_player();
    client.clear_player();
    world.players.store(Arc::default());
    client.close().await;
    server.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bedrock_zombie_conversion_sounds_match_the_source_and_client_version() -> Result<()> {
    use crate::entity::{EntityBase, r#type::from_type};
    use sculith_data::{Block, bedrock_packet::LEVEL_SOUND_EVENT, entity::EntityType};
    use sculith_nbt::compound::NbtCompound;
    use sculith_util::math::position::BlockPos;
    use sculith_world::world::BlockFlags;

    let dir = tempfile::tempdir()?;
    crate::content::install_for_test(&dir)?;
    let (server, world, [bedrock, _], client) = mixed_block_session(&dir).await;
    client.set_player(bedrock.clone());
    let pos = Vector3::new(4.5, 200.0, 4.5);
    let zombie = &EntityType::ZOMBIE;
    let husk = &EntityType::HUSK;
    let frostbite = &EntityType::FROSTBITE;
    let drowned = &EntityType::DROWNED;
    for (protocol, kind, wet, baby, silent, nearby, name) in [
        (2225, zombie, false, false, false, true, ""),
        (2225, drowned, false, true, false, true, ""),
        (2259, zombie, false, false, true, true, ""),
        (2259, zombie, false, false, false, false, ""),
        (
            2259,
            zombie,
            false,
            false,
            false,
            true,
            "convert_to_frostbite",
        ),
        (2259, drowned, false, true, false, true, "convert_to_zombie"),
        (
            2259,
            husk,
            false,
            true,
            false,
            true,
            "mob.husk.convert_to_zombie",
        ),
        (
            2259,
            frostbite,
            true,
            false,
            false,
            true,
            "convert_to_zombie",
        ),
        (
            2259,
            husk,
            true,
            false,
            false,
            true,
            "mob.husk.convert_to_zombie",
        ),
        (2259, zombie, true, true, false, true, "convert_to_drowned"),
        (
            2225,
            husk,
            true,
            false,
            false,
            true,
            "mob.husk.convert_to_zombie",
        ),
        (2225, zombie, true, false, false, true, "convert_to_drowned"),
    ] {
        client.protocol_version.store(protocol, Relaxed);
        bedrock.get_entity().set_pos(if nearby {
            pos
        } else {
            Vector3::new(120.0, 200.0, 4.5)
        });
        let actor = from_type(kind, pos, &world, uuid::Uuid::new_v4());
        assert!(world.spawn_entity(actor.clone()));
        let entity = actor.get_entity();
        let mob = actor.get_mob().ok_or("zombie variant")?;
        let mut nbt = NbtCompound::new();
        if wet {
            for y in [200, 201] {
                world.set_block_state(
                    &BlockPos::new(4, y, 4),
                    Block::WATER.default_state.id,
                    BlockFlags::empty(),
                );
            }
            nbt.put_int("DrownedConversionTime", 0);
        } else {
            entity.is_in_powder_snow.store(true, Relaxed);
            nbt.put_int("FrostbiteConversionTime", 0);
        }
        nbt.put_bool("IsBaby", baby);
        mob.mob_read_nbt(&nbt);
        entity.set_silent(silent);
        mob.post_tick();
        assert!(entity.is_removed());

        let mut queue = client.outgoing_packet_queue_recv.try_lock()?;
        let rx = queue.as_mut().ok_or("Bedrock receiver")?;
        let mut sounds = Vec::new();
        while let Ok(packet) = rx.try_recv() {
            let (id, data) = split_raw_packet(&packet.data).ok_or("Bedrock frame")?;
            if i32::from(id) == LEVEL_SOUND_EVENT {
                sounds.push(data);
            }
        }
        if name.is_empty() {
            assert!(sounds.is_empty());
            continue;
        }
        let actor_name = format!("minecraft:{}", kind.resource_name);
        let mut expected = vec![u8::try_from(name.len())?];
        expected.extend(name.as_bytes());
        let coords = [4.5f32, if baby { 200.48999 } else { 200.95 }, 4.5]
            .map(f32::to_le_bytes)
            .concat();
        expected.extend(coords);
        expected.extend([1, u8::try_from(actor_name.len())?]);
        expected.extend(actor_name.as_bytes());
        expected.extend([u8::from(baby), 0]);
        expected.extend(i64::from(entity.entity_id).to_le_bytes());
        expected.push(0);
        assert_eq!(sounds, [Bytes::from(expected)]);
    }
    client.clear_player();
    world.players.store(Arc::default());
    client.close().await;
    server.shutdown().await;
    Ok(())
}
