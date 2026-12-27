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
    ser::NetworkReadExt,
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
