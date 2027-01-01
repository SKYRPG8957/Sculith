use std::sync::atomic::{AtomicBool, AtomicUsize};

use sculith_data::{effect::StatusEffect, potion::Effect};

use super::{
    Arc, BedrockFrames, BedrockMinecraftVersion, BoxFuture, EntityBase, EventHandler,
    EventPriority, Java, JavaFrames, NetworkReadExt, POS, PacketSentEvent, Relaxed, Result, Server,
    close_clients, mixed_content_session, prepare_clients,
};
use crate::{
    block::entities::beacon::BeaconBlockEntity,
    plugin::api::events::entity::entity_potion_effect::EntityPotionEffectEvent,
};

#[derive(Default)]
struct Pulses {
    calls: AtomicUsize,
    cancel: AtomicBool,
}

impl EventHandler<EntityPotionEffectEvent> for Pulses {
    fn handle_blocking<'a>(
        &'a self,
        _: &'a Arc<Server>,
        event: &'a mut EntityPotionEffectEvent,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            if event.effect_name == StatusEffect::SPEED.translation_key && event.amplifier == 0 {
                self.calls.fetch_add(1, Relaxed);
                event.cancelled = self.cancel.load(Relaxed);
            }
        })
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_hidden_beacon_pulse_sends_one_modify_when_the_potion_expires() -> Result<()> {
    let root = tempfile::tempdir()?;
    crate::content::install_for_test(&root)?;
    let (server, world, [bedrock, java], client) = mixed_content_session(&root, "auto").await;
    prepare_clients(&java, &bedrock)?;
    java.client
        .java()
        .ok_or("missing Java client")?
        .version
        .store(Java::V_26_4_1);
    client.protocol_version.store(2259, Relaxed);
    client
        .version
        .store(BedrockMinecraftVersion::from_protocol(2259));
    let wire = Arc::new(JavaFrames::default());
    let pulses = Arc::new(Pulses::default());
    server
        .plugin_manager
        .register::<PacketSentEvent, _>(wire.clone(), EventPriority::Normal, true);
    server
        .plugin_manager
        .register::<EntityPotionEffectEvent, _>(pulses.clone(), EventPriority::Normal, true);
    world
        .level_time
        .try_lock()
        .map_err(|_| "busy clock")?
        .world_age = 80;
    let beacon = BeaconBlockEntity::new(POS);
    beacon
        .primary_effect
        .store(i32::from(StatusEffect::SPEED.id), Relaxed);
    let pulse = || {
        for player in [&bedrock, &java] {
            player.add_effect(Effect {
                effect_type: &StatusEffect::SPEED,
                duration: 1,
                amplifier: 2,
                ambient: false,
                show_particles: false,
                show_icon: false,
                blend: false,
            });
        }
        beacon.apply_effects(&world, 1);
    };
    let step = || {
        for player in [&bedrock, &java] {
            player.living_entity.tick(player.as_ref(), &server);
        }
    };
    pulse();
    let target = u64::try_from(bedrock.entity_id())?;
    let before = BedrockFrames::read(&client)?;
    assert!(
        before
            .effects
            .iter()
            .all(|(_, data)| data.first() != Some(&2))
    );
    java.client.packets_seen().await;
    wire.0.try_lock().map_err(|_| "busy Java capture")?.clear();
    step();
    assert_eq!(pulses.calls.load(Relaxed), 2);
    // The remaining 219 ticks are signed on Bedrock and unsigned on Java.
    let after = BedrockFrames::read(&client)?;
    let mut updates = after
        .effects
        .iter()
        .filter(|(id, _)| *id == target)
        .map(|(_, data)| data.as_slice());
    assert_eq!(
        updates.next(),
        Some([2, 2, 0, 1, 0xb6, 3, 80, 1].as_slice())
    );
    assert!(updates.next().is_none());
    java.client.packets_seen().await;
    let extra_effect = {
        let frames = wire.0.try_lock().map_err(|_| "busy Java capture")?;
        let mut effects = frames.iter().filter_map(|(id, body)| {
            let mut payload = body.as_ref();
            (*id == 136 && payload.get_var_int().ok()?.0 == java.entity_id()).then_some(payload)
        });
        assert_eq!(effects.next(), Some([0, 0, 0xdb, 1, 7].as_slice()));
        effects.next().is_some()
    };
    assert!(!extra_effect);

    pulses.cancel.store(true, Relaxed);
    pulse();
    step();
    step();
    assert_eq!(pulses.calls.load(Relaxed), 4);
    assert!(!java.has_effect(&StatusEffect::SPEED));
    assert!(!bedrock.has_effect(&StatusEffect::SPEED));
    close_clients(&world, &java, &bedrock, &client).await?;
    world.level.shutdown().await;
    Ok(())
}
