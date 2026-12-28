use std::{
    sync::{Arc, atomic::Ordering::Relaxed},
    time::{Duration, Instant},
};

use sculith_data::{attributes::Attributes, effect::StatusEffect, potion::Effect};
use sculith_nbt::{compound::NbtCompound, tag::NbtTag};
use sculith_util::{GameMode, math::position::BlockPos};

use super::HiddenEffects;
use crate::{
    block::entities::beacon::BeaconBlockEntity,
    data::player_server::ServerPlayerData,
    entity::player::Player,
    item::potion::{PotionApplicationSource, PotionContents},
    net::{PlayerConfig, bedrock::mixed_content_session},
    server::TickDeadline,
};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

fn potion(player: &Player, amplifier: u8, duration: i32) {
    PotionContents::apply_effects_to(
        &player.living_entity,
        vec![(
            &StatusEffect::SPEED,
            duration,
            amplifier,
            false,
            false,
            false,
        )],
        1.0,
        PotionApplicationSource::Normal,
        None,
    );
}

fn speed(player: &Player) -> Result<Effect> {
    player
        .get_effect(&StatusEffect::SPEED)
        .ok_or_else(|| "missing speed".into())
}

fn advance(player: &Player, ticks: usize) {
    for _ in 0..ticks {
        player.living_entity.tick_effects(Some(player), None);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn potion_and_beacon_in_either_order_resume_after_player_reload() -> Result<()> {
    let root = tempfile::tempdir()?;
    crate::content::install_for_test(&root)?;
    let (server, world, [bedrock, java], client) = mixed_content_session(&root, "auto").await;
    let beacon = BeaconBlockEntity::new(BlockPos::new(10, 100, 11));
    let id = i32::from(StatusEffect::SPEED.id);
    beacon.primary_effect.store(id, Relaxed);
    beacon.secondary_effect.store(id, Relaxed);
    potion(&bedrock, 0, 600);
    beacon.apply_effects(&world, 4);
    potion(&java, 0, 600);
    for player in [&bedrock, &java] {
        advance(player, 100);
        let visible = speed(player)?;
        assert_eq!((visible.amplifier, visible.duration), (1, 240));
        assert!(visible.ambient && visible.show_particles && visible.show_icon);

        let (_, mut image) = ServerPlayerData::capture(player);
        let Some([NbtTag::Compound(effect)]) = image.get_list("active_effects") else {
            return Err("expected one visible effect".into());
        };
        assert_eq!(effect.get_string("id"), Some("minecraft:speed"));
        let hidden = effect
            .get_compound("hidden_effect")
            .ok_or("missing layer")?;
        assert!(hidden.get("id").is_none());
        assert_eq!(hidden.get_int("duration"), Some(500));

        let mut fresh = Player::new(
            player.client.clone(),
            player.gameprofile.clone(),
            PlayerConfig::default(),
            &world,
            GameMode::Survival,
        );
        ServerPlayerData::restore(&mut fresh, &mut image);
        let movement = || {
            fresh
                .living_entity
                .get_attribute_value(&Attributes::MOVEMENT_SPEED)
        };
        let boosted = movement();
        advance(&fresh, 240);
        let resumed = speed(&fresh)?;
        assert_eq!((resumed.amplifier, resumed.duration), (0, 260));
        assert!(!resumed.ambient && !resumed.show_particles && !resumed.show_icon);
        let normal = movement();
        assert!(boosted > normal);
        advance(&fresh, 261);
        assert!(!fresh.has_effect(&StatusEffect::SPEED));
        assert!(movement() < normal);
    }
    world.players.store(Arc::default());
    java.client.java().ok_or("missing Java client")?.close();
    client.close().await;
    server.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hidden_layers_share_the_regional_deadline_and_clear_on_removal() -> Result<()> {
    let root = tempfile::tempdir()?;
    crate::content::install_for_test(&root)?;
    let (server, world, [player, java], client) = mixed_content_session(&root, "auto").await;
    let living = &player.living_entity;
    let first = TickDeadline {
        at: Instant::now(),
        period: Duration::from_millis(50),
    };
    let second = TickDeadline {
        at: first.at + first.period,
        ..first
    };
    potion(&player, 0, -1);
    potion(&player, 1, 4);
    potion(&player, 2, 2);
    potion(&player, 1, 3);
    assert!(living.advance_regional_effects(first, || true, |_, _| None));
    living.tick_effects(Some(&player), Some(first));
    assert_eq!(speed(&player)?.duration, 1);
    // Region delivery can remove effects, but only the world can reactivate one.
    assert!(!living.advance_regional_effects(second, || true, |_, _| None));
    living.tick_effects(Some(&player), Some(second));
    living.tick_effects(Some(&player), Some(second));
    let resumed = speed(&player)?;
    assert_eq!((resumed.amplifier, resumed.duration), (1, 2));
    advance(&player, 2);
    assert_eq!(speed(&player)?.duration, -1);

    potion(&player, 1, 3);
    assert!(player.remove_all_effects());
    potion(&player, 1, 1);
    advance(&player, 2);
    assert!(!player.has_effect(&StatusEffect::SPEED));

    potion(&player, 0, -1);
    potion(&player, 1, 30);
    let mut replacement = speed(&player)?;
    replacement.duration = 1;
    player.add_effect(replacement);
    advance(&player, 2);
    assert!(!player.has_effect(&StatusEffect::SPEED));

    world.players.store(Arc::default());
    java.client.java().ok_or("missing Java client")?.close();
    client.close().await;
    server.shutdown().await;
    Ok(())
}

#[test]
fn hidden_nbt_inherits_the_visible_kind_and_rejects_invalid_layers() {
    let visible = Effect {
        effect_type: &StatusEffect::HASTE,
        duration: 20,
        amplifier: 2,
        ambient: true,
        show_particles: true,
        show_icon: true,
        blend: false,
    };
    for (amplifier, duration, accepted) in [
        (1, 40, true),
        (2, 40, false),
        (0, 20, false),
        (256, 40, false),
    ] {
        let mut layer = NbtCompound::new();
        layer.put_int("amplifier", amplifier);
        layer.put_int("duration", duration);
        layer.put_bool("show_particles", false);
        let mut root = NbtCompound::new();
        root.put_compound("hidden_effect", layer);
        let mut hidden = HiddenEffects::default();
        hidden.read(&visible, &root);
        assert_eq!(hidden.0.len(), usize::from(accepted));
        if let Some(effect) = hidden.0.first() {
            assert_eq!(effect.effect_type, visible.effect_type);
            assert!(!effect.show_icon);
        }
    }
}
