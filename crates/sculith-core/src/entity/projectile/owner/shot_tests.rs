use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering::Relaxed},
};

use futures::future::BoxFuture;
use sculith_data::{Block, entity::EntityType, item::Item, item_stack::ItemStack};
use sculith_util::{
    GameMode,
    math::{position::BlockPos, vector3::Vector3},
};
use sculith_world::world::BlockFlags;

use super::{Entity, EntityBase, Player, Server, World};
use crate::{
    entity::projectile::arrow::{ArrowEntity, ArrowPickup},
    net::bedrock::mixed_block_session,
    plugin::{
        EventHandler,
        api::events::{EventPriority, world::generic_game::GenericGameEvent},
    },
};

const NEAR: BlockPos = BlockPos::new(12, 101, 13);
const FAR: BlockPos = BlockPos::new(2, 101, 2);

fn place_sensor(world: &Arc<World>, pos: BlockPos) {
    world.set_block_state(
        &pos,
        Block::SCULK_SENSOR.default_state.id,
        BlockFlags::FORCE_STATE,
    );
}

fn pending_vibration(world: &World, pos: BlockPos) -> Option<String> {
    world
        .get_block_entity_nbt(&pos)?
        .get_compound("listener")?
        .get_compound("selector")?
        .get_compound("event")?
        .get_string("game_event")
        .map(str::to_owned)
}

fn shoot(server: &Server, world: &Arc<World>, player: &Player) -> ArrowEntity {
    let arrow = ArrowEntity::new_shot(
        Entity::new(world.clone(), player.position(), &EntityType::ARROW),
        player.get_entity(),
        &ItemStack::new(1, &Item::ARROW),
        ArrowPickup::Disallowed,
    );
    // Clear the shooter's hitbox before a spectator switches back to survival.
    arrow.entity.velocity.store(Vector3::new(0.0, 0.0, -1.5));
    arrow.tick(&arrow, server);
    arrow
}

#[tokio::test]
async fn unobserved_shot_checks_owner_and_only_signals_on_first_tick() -> std::io::Result<()> {
    let root = tempfile::tempdir()?;
    let (server, world, [_, player], client) = mixed_block_session(&root).await;
    place_sensor(&world, NEAR);
    assert!(!server.plugin_manager.has_handlers::<GenericGameEvent>());

    player.gamemode.store(GameMode::Spectator);
    let silent = shoot(&server, &world, &player);
    player.gamemode.store(GameMode::Survival);
    silent.tick(&silent, &server);
    assert_eq!(pending_vibration(&world, NEAR), None);
    shoot(&server, &world, &player);
    assert_eq!(
        pending_vibration(&world, NEAR).as_deref(),
        Some("minecraft:projectile_shoot")
    );

    world.players.store(Arc::default());
    client.close().await;
    world.level.shutdown().await;
    Ok(())
}

#[derive(Default)]
struct ShotHooks {
    shots: AtomicUsize,
    observations: AtomicUsize,
}

impl EventHandler<GenericGameEvent> for ShotHooks {
    fn handle_blocking<'a>(
        &'a self,
        _: &'a Arc<Server>,
        event: &'a mut GenericGameEvent,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            if event.event_key == "test:external" {
                event.event_key = "minecraft:block_activate".into();
                return;
            }
            assert_eq!(event.event_key, "projectile_shoot");
            match self.shots.fetch_add(1, Relaxed) {
                0 => event.cancelled = true,
                1 => event.event_key = "test:unknown".into(),
                _ => {
                    event.event_key = "minecraft:projectile_land".into();
                    event.position = FAR.up().to_centered_f64();
                }
            }
        })
    }

    fn handle<'a>(&'a self, _: &'a Arc<Server>, event: &'a GenericGameEvent) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            match self.observations.fetch_add(1, Relaxed) {
                0 => assert!(event.cancelled),
                1 => assert_eq!(event.event_key, "test:unknown"),
                2 | 3 => {
                    assert_eq!(event.event_key, "minecraft:projectile_land");
                    assert_eq!(event.position, FAR.up().to_centered_f64());
                }
                _ => assert_eq!(event.event_key, "minecraft:block_activate"),
            }
        })
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shot_hooks_run_before_observers_and_control_sensor_delivery() -> std::io::Result<()> {
    let root = tempfile::tempdir()?;
    let (server, world, [_, player], client) = mixed_block_session(&root).await;
    place_sensor(&world, NEAR);
    place_sensor(&world, FAR);
    let hooks = Arc::new(ShotHooks::default());
    server.plugin_manager.register::<GenericGameEvent, _>(
        hooks.clone(),
        EventPriority::Normal,
        false,
    );
    server.plugin_manager.register::<GenericGameEvent, _>(
        hooks.clone(),
        EventPriority::Normal,
        true,
    );

    let cancelled = shoot(&server, &world, &player);
    cancelled.tick(&cancelled, &server);
    assert_eq!(hooks.shots.load(Relaxed), 1);
    shoot(&server, &world, &player);
    player.gamemode.store(GameMode::Spectator);
    shoot(&server, &world, &player);
    assert_eq!(pending_vibration(&world, FAR), None);
    player.gamemode.store(GameMode::Survival);
    shoot(&server, &world, &player);
    assert_eq!(pending_vibration(&world, NEAR), None);
    assert_eq!(
        pending_vibration(&world, FAR).as_deref(),
        Some("minecraft:projectile_land")
    );

    // Plugins can still map arbitrary external keys to known events.
    world.emit_game_event("test:external", NEAR.up().to_centered_f64());
    assert_eq!(
        pending_vibration(&world, NEAR).as_deref(),
        Some("minecraft:block_activate")
    );
    assert_eq!(hooks.shots.load(Relaxed), 4);
    assert_eq!(hooks.observations.load(Relaxed), 5);

    world.players.store(Arc::default());
    client.close().await;
    world.level.shutdown().await;
    Ok(())
}
