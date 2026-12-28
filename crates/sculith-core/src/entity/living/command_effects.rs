use crate::{
    command::CommandSender, entity::r#type::from_type, net::bedrock::mixed_content_session,
};
use sculith_data::{effect::StatusEffect, entity::EntityType};
use sculith_nbt::compound::NbtCompound;
use std::sync::Arc;
use uuid::Uuid;

type TestResult = Result<(), Box<dyn std::error::Error>>;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn saturation_command_counts_ticks_across_save_and_clear_on_both_editions() -> TestResult {
    let root = tempfile::tempdir()?;
    crate::content::install_for_test(&root)?;
    let (server, world, players, client) = mixed_content_session(&root, "all").await;
    let source = CommandSender::Console.into_source(&server);
    let dispatcher = server.command_dispatcher.load_full();
    let run = |line: &str| {
        dispatcher
            .execute_input(line, &source)
            .map_err(|error| format!("{line} failed: {error:?}"))
    };
    for player in &players {
        player.set_food_level(6);
        player.set_saturation(0.0);
    }

    let kind = &StatusEffect::SATURATION;
    assert_eq!(run("effect give @a minecraft:saturation 5")?, 2);
    for player in &players {
        let living = &player.living_entity;
        assert_eq!(player.get_food_level(), 6);
        assert_eq!(living.get_effect(kind).ok_or("missing pulses")?.duration, 5);
        for tick in 1..=5 {
            living.tick_effects(Some(player), None);
            assert_eq!(player.get_food_level(), 6 + tick);
            assert!((player.get_saturation() - 2.0 * f32::from(tick)).abs() < f32::EPSILON);
            if tick == 2 {
                let mut save = NbtCompound::new();
                living.write_living_nbt(&mut save);
                assert!(living.remove_effect(kind));
                living.read_saved_effects(&save);
                assert_eq!(living.get_effect(kind).ok_or("lost pulses")?.duration, 3);
            }
        }
        assert!(!living.has_effect(kind));
        living.tick_effects(Some(player), None);
        assert_eq!(player.get_food_level(), 11);
    }
    assert_eq!(run("effect give @a minecraft:saturation infinite")?, 2);
    for player in &players {
        player.living_entity.tick_effects(Some(player), None);
        assert_eq!(player.get_food_level(), 12);
        assert_eq!(player.get_effect(kind).ok_or("finite pulses")?.duration, -1);
    }
    assert_eq!(run("effect clear @a minecraft:saturation")?, 2);
    assert_eq!(run("effect give @a minecraft:saturation")?, 2);
    for player in &players {
        assert_eq!(player.get_food_level(), 13);
        assert!(!player.has_effect(kind));
    }
    world.players.store(Arc::default());
    players[1].client.java().ok_or("missing Java")?.close();
    client.close().await;
    world.level.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn living_targets_use_ticks_for_healing_and_seconds_for_speed() -> TestResult {
    let root = tempfile::tempdir()?;
    crate::content::install_for_test(&root)?;
    let (server, world, players, client) = mixed_content_session(&root, "all").await;
    let source = CommandSender::Console.into_source(&server);
    let dispatcher = server.command_dispatcher.load_full();
    let run = |line: &str| {
        dispatcher
            .execute_input(line, &source)
            .map_err(|error| format!("{line} failed: {error:?}"))
    };
    let pig = from_type(
        &EntityType::PIG,
        players[0].position(),
        &world,
        Uuid::new_v4(),
    );
    world.add_entity_silent(pig.clone());
    let living = pig.get_living_entity().ok_or("not a living target")?;
    living.set_health(1.0);
    assert_eq!(run("effect give @e[type=pig] instant_health 2")?, 1);
    for health in [5.0, 9.0, 9.0] {
        living.tick_effects(None, None);
        assert!((living.health.load() - health).abs() < f32::EPSILON);
    }
    assert!(!living.has_effect(&StatusEffect::INSTANT_HEALTH));
    let effect = &StatusEffect::SPEED;
    assert_eq!(run("effect give @e[type=pig] speed 2")?, 1);
    assert_eq!(living.get_effect(effect).ok_or("no speed")?.duration, 40);
    assert_eq!(run("effect give @e[type=pig] speed 5")?, 1);
    assert_eq!(living.get_effect(effect).ok_or("no refresh")?.duration, 100);
    assert!(run("effect give @e[type=pig] speed 1").is_err());
    assert_eq!(run("effect clear @e[type=pig]")?, 1);
    assert!(!living.has_effect(effect));
    world.players.store(Arc::default());
    players[1].client.java().ok_or("missing Java")?.close();
    client.close().await;
    world.level.shutdown().await;
    Ok(())
}
