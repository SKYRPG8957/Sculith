use super::*;
use crate::{
    command::CommandSender,
    entity::{mob::spawn::EntitySpawnReason, r#type::check_spawn_rules},
    net::bedrock::mixed_content_session,
};
use sculith_util::{Difficulty, GameMode};
use sculith_world::world::BlockFlags;

type TestResult = Result<(), Box<dyn std::error::Error>>;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn peaceful_population_rules_apply_before_summoning_or_editing_spawners() -> TestResult {
    let root = tempfile::tempdir()?;
    crate::content::install_for_test(&root)?;
    let (server, world, [bedrock, java], client) = mixed_content_session(&root, "all").await;
    server.set_scoped_difficulty(&world, Difficulty::Peaceful, true);
    let source = CommandSender::Console.into_source(&server);
    let dispatcher = server.command_dispatcher.load_full();
    let run = |line: &str| {
        dispatcher
            .execute_input(line, &source)
            .map_err(|error| format!("{line} failed: {error:?}"))
    };
    assert_eq!(run("summon minecraft:piglin 4 100 4")?, 1);
    assert_eq!(run("summon minecraft:shulker 5 100 4")?, 1);
    assert!(run("summon minecraft:blaze 6 100 4").is_err());

    let pos = BlockPos::new(8, 100, 8);
    let spawn_rule = |kind| {
        check_spawn_rules(kind, &world, &pos, false, EntitySpawnReason::Spawner)
    };
    assert!(spawn_rule(&EntityType::PIGLIN));
    assert!(!spawn_rule(&EntityType::HOGLIN));
    assert!(!spawn_rule(&EntityType::PIGLIN_BRUTE));

    world.set_block_state(
        &pos,
        Block::SPAWNER.default_state.id,
        BlockFlags::FORCE_STATE,
    );
    let actor = world.get_block_entity(&pos).ok_or("missing spawner")?;
    let spawner = actor
        .as_any()
        .downcast_ref::<MobSpawnerBlockEntity>()
        .ok_or("wrong spawner type")?;
    spawner.set_entity_type(&EntityType::PIGLIN);
    let use_egg = |player: &Player, egg: &mut ItemStack| {
        SpawnEggItem.use_on_block(
            egg,
            player,
            pos,
            BlockDirection::Up,
            Vector3::new(0.5, 1.0, 0.5),
            &Block::SPAWNER,
            &server,
        )
    };
    let mut egg = ItemStack::new(2, &Item::BLAZE_SPAWN_EGG);
    for player in [&bedrock, &java] {
        player.gamemode.store(GameMode::Survival);
        assert!(use_egg(player, &mut egg) == BlockActionResult::Fail);
        assert_eq!(egg.item_count, 2);
        assert_eq!(spawner.entity_type.load(), Some(&EntityType::PIGLIN));
    }
    server.set_scoped_difficulty(&world, Difficulty::Normal, true);
    assert!(spawn_rule(&EntityType::HOGLIN));
    assert!(spawn_rule(&EntityType::PIGLIN_BRUTE));
    assert_eq!(run("summon minecraft:blaze 6 100 4")?, 1);
    assert!(use_egg(&java, &mut egg) == BlockActionResult::Success);
    assert_eq!(egg.item_count, 1);
    assert_eq!(spawner.entity_type.load(), Some(&EntityType::BLAZE));

    world.players.store(Arc::default());
    java.client.java().ok_or("missing Java")?.close();
    client.close().await;
    world.level.shutdown().await;
    Ok(())
}
