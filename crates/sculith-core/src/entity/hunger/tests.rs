use super::HungerManager;
use crate::{entity::effect, net::bedrock::mixed_content_session, server::TickDeadline};
use sculith_data::effect::StatusEffect;
use std::{
    sync::Arc,
    time::{Duration, Instant},
};

type TestResult = Result<(), Box<dyn std::error::Error>>;

#[test]
fn only_full_food_and_positive_saturation_speed_up_recovery() {
    for (full, food, saturation, ticks, cost) in [
        (true, 20, 20.0, 10, 6.0),
        (true, 20, 0.5, 10, 0.5),
        (true, 20, 0.0, 80, 6.0),
        (true, 19, 5.0, 80, 6.0),
        (true, 18, 5.0, 80, 6.0),
        (false, 20, 20.0, 80, 6.0),
    ] {
        let mut timer = 0;
        for _ in 1..ticks {
            assert_eq!(
                HungerManager::regeneration_cost(&mut timer, food, saturation, full),
                None
            );
        }
        assert_eq!(
            HungerManager::regeneration_cost(&mut timer, food, saturation, full),
            Some(cost)
        );
        assert_eq!(timer, 0);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn food_and_exhaustion_follow_the_selected_pack_for_both_editions() -> TestResult {
    for modules in ["all", "none", "pigs"] {
        let folder = tempfile::tempdir()?;
        crate::content::install_for_test(&folder)?;
        let (server, world, players, client) = mixed_content_session(&folder, modules).await;
        let full = modules == "all";
        assert_eq!(world.full_vanilla, full);
        for player in &players {
            let food = &player.hunger_manager;
            let living = &player.living_entity;
            food.restart();
            living.set_health(11.0);
            let pulse =
                effect::ticking_effect(&StatusEffect::HUNGER, living).ok_or("missing Hunger")?;
            assert_eq!(pulse.should_apply_effect_tick(19, 99), full);
            assert!(pulse.should_apply_effect_tick(20, 99));
            pulse.apply_effect_tick(living, 99);
            assert_eq!(food.exhaustion.load(), if full { 0.5 } else { 10.0 });
            food.restart();
            for _ in 0..9 {
                food.tick(player);
            }
            assert_eq!(living.health.load(), 11.0);
            food.tick(player);
            if full {
                assert!((living.health.load() - (11.0 + 5.0 / 6.0)).abs() < 0.0001);
                assert_eq!((food.saturation.load(), food.exhaustion.load()), (5.0, 5.0));
                food.tick(player);
                assert_eq!((food.saturation.load(), food.exhaustion.load()), (4.0, 1.0));
                // Java 26.4.1 reaches 14.5 health with 1 exhaustion, then
                // needs 80 more ticks for the next point once saturation is gone.
                for _ in 11..169 {
                    food.tick(player);
                }
                assert!((living.health.load() - 14.5).abs() < 0.0001);
                assert_eq!((food.saturation.load(), food.exhaustion.load()), (0.0, 1.0));
                food.tick(player);
                assert!((living.health.load() - 15.5).abs() < 0.0001);
                assert_eq!(food.level.load(), 20);
                food.tick(player);
                assert_eq!(food.level.load(), 19);
            } else {
                for _ in 10..79 {
                    food.tick(player);
                }
                assert_eq!(living.health.load(), 11.0);
                food.tick(player);
                assert_eq!(living.health.load(), 12.0);
                assert_eq!((food.saturation.load(), food.exhaustion.load()), (4.0, 2.0));
            }
        }
        world.players.store(Arc::default());
        players[1].client.java().ok_or("missing Java")?.close();
        client.close().await;
        server.shutdown().await;
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn region_and_world_share_one_heal_and_defer_its_cost_together() -> TestResult {
    let folder = tempfile::tempdir()?;
    crate::content::install_for_test(&folder)?;
    let (server, world, players, client) = mixed_content_session(&folder, "all").await;
    let player = &players[0];
    let food = &player.hunger_manager;
    food.restart();
    food.tick_timer.store(9);
    food.saturation.store(20.0);
    player.living_entity.set_health(11.0);
    let first = TickDeadline {
        at: Instant::now(),
        period: Duration::from_millis(50),
    };
    let mut snapshot = None;
    assert!(food.regenerate_on_region(
        player,
        &client,
        first,
        || true,
        |data| {
            snapshot = data.health;
            Some(true)
        }
    ));
    let published = snapshot.ok_or("missing region health")?;
    assert_eq!(published.health, 12.0);
    assert_eq!(published.food, Some((20, 20.0)));
    food.tick_with_deadline(player, Some(first));
    assert_eq!(player.living_entity.health.load(), 12.0);
    assert_eq!(food.tick_timer.load(), 0);
    assert_eq!(
        (food.saturation.load(), food.exhaustion.load()),
        (20.0, 6.0)
    );
    let next = TickDeadline {
        at: first.at + first.period,
        ..first
    };
    food.tick_with_deadline(player, Some(next));
    assert_eq!(
        (food.saturation.load(), food.exhaustion.load()),
        (19.0, 2.0)
    );
    assert_eq!(food.tick_timer.load(), 1);
    world.players.store(Arc::default());
    players[1].client.java().ok_or("missing Java")?.close();
    client.close().await;
    server.shutdown().await;
    Ok(())
}
