use super::WitchEntity;
use crate::{
    entity::{
        EntityBase,
        ai::goal::goal_selector::GoalSelector,
        mob::{Mob, RangedAttackMob},
        projectile::{ProjectileHit, splash_potion::SplashPotionEntity},
        r#type::from_type,
    },
    net::bedrock::mixed_content_session,
    plugin::{
        BoxFuture, EventHandler, EventPriority,
        api::events::entity::{
            entity_spawn::EntitySpawnEvent,
            entity_target::{EntityTargetEvent, TargetReason},
            potion_splash::PotionSplashEvent,
            projectile_launch::ProjectileLaunchEvent,
        },
    },
    server::Server,
    world::{
        World,
        raid::{Raid, RaidStatus},
    },
};
use sculith_data::{
    Block, data_component_impl::PotionContentsImpl, effect::StatusEffect, entity::EntityType,
    potion::Potion,
};
use sculith_protocol::bedrock::client::set_actor_data::{MetadataValue, entity_data_key};
use sculith_util::{
    difficulty::Difficulty,
    math::{position::BlockPos, vector3::Vector3},
};
use sculith_world::world::BlockFlags;
use std::sync::{
    Arc, PoisonError,
    atomic::{AtomicU8, Ordering::Relaxed},
};
use uuid::Uuid;

type Check = Result<(), Box<dyn std::error::Error>>;
type Actor = Arc<dyn EntityBase>;

fn member(
    world: &Arc<World>,
    kind: &'static EntityType,
    x: f64,
    raid_id: i32,
    health: f32,
) -> Actor {
    let actor = from_type(kind, Vector3::new(x, 100.0, 10.5), world, Uuid::new_v4());
    world.add_entity_silent(actor.clone());
    if let Some(living) = actor.get_living_entity() {
        living.set_health(health);
    }
    let mut raids = world.raids.lock().unwrap_or_else(PoisonError::into_inner);
    let raid = raids
        .raid_map
        .entry(raid_id)
        .or_insert_with(|| Raid::new(raid_id, BlockPos::new(5, 100, 10), Difficulty::Normal));
    raid.started = true;
    raid.groups_spawned = 1;
    raid.join_raid(1, actor.get_entity().entity_uuid, &actor);
    actor
}

fn witch(actor: &Actor) -> Result<&WitchEntity, &'static str> {
    actor
        .cast_any()
        .downcast_ref::<WitchEntity>()
        .ok_or("missing witch")
}

fn select(mage: &WitchEntity, tick: i32) {
    mage.get_entity().tick_count.store(tick, Relaxed);
    GoalSelector::tick(&mage.mob_entity.target_selector, mage);
}

fn targeting(mage: &WitchEntity, target: &Actor) -> bool {
    mage.mob_entity
        .get_target()
        .is_some_and(|current| Arc::ptr_eq(&current, target))
}

fn projectiles(world: &World) -> Vec<Actor> {
    world
        .entities
        .load()
        .iter()
        .filter(|actor| {
            actor.get_entity().entity_type == &EntityType::SPLASH_POTION
                && !actor.get_entity().is_removed()
        })
        .cloned()
        .collect()
}

fn thrown(
    world: &World,
    mage: &WitchEntity,
    potion: &Potion,
    aux: i16,
) -> Result<Actor, Box<dyn std::error::Error>> {
    let mut shots = projectiles(world);
    assert_eq!(shots.len(), 1);
    let shot = shots.pop().ok_or("no potion")?;
    let splash = shot
        .cast_any()
        .downcast_ref::<SplashPotionEntity>()
        .ok_or("missing splash actor")?;
    assert!(splash.thrown.owner.matches(mage.get_entity()));
    let stack = splash
        .item_stack
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    assert_eq!(
        stack
            .get_data_component::<PotionContentsImpl>()
            .and_then(|data| data.potion_id),
        Some(i32::from(potion.id))
    );
    let data = shot
        .entity_bedrock_spawn_metadata()
        .ok_or("missing Bedrock potion metadata")?;
    assert!(
        matches!(data.0.get(&entity_data_key::AUX_VALUE_DATA),Some(MetadataValue::Short(value)) if *value==aux)
    );
    Ok(shot)
}

fn impact(shot: &Actor, patient: &Actor) {
    // The trajectory has random spread. Deliver a direct impact to test the real splash resolver.
    let hit_pos = patient.get_entity().pos.load();
    shot.get_entity().set_pos(hit_pos);
    shot.on_hit(ProjectileHit::Entity {
        entity: patient.clone(),
        hit_pos,
        normal: Vector3::new(0.0, 1.0, 0.0),
    });
    shot.get_entity().remove();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn active_raid_prioritizes_injured_roster_then_resumes_player_combat() -> Check {
    let dir = tempfile::tempdir()?;
    crate::content::install_for_test(&dir)?;
    let (server, world, [bedrock, java], client) = mixed_content_session(&dir, "all").await;
    bedrock.get_entity().set_pos(Vector3::new(3.5, 100.0, 10.5));
    java.get_entity().set_pos(Vector3::new(1.5, 100.0, 10.5));
    let player: Actor = bedrock;
    let caster = member(&world, &EntityType::WITCH, 5.5, 1, 26.0);
    let mage = witch(&caster)?;
    let _witch = member(&world, &EntityType::WITCH, 5.9, 1, 2.0);
    let _other = member(&world, &EntityType::PILLAGER, 6.5, 2, 2.0);
    let _unhurt = member(&world, &EntityType::VINDICATOR, 7.5, 1, 100.0);
    let stranger = member(&world, &EntityType::PILLAGER, 8.5, 2, 1.0);
    // Copying the raid ID in NBT does not join the active roster.
    stranger
        .get_mob()
        .and_then(Mob::as_raider)
        .ok_or("missing raider")?
        .get_raider_data()
        .raid_id
        .store(Some(1));
    let patient = member(&world, &EntityType::PILLAGER, 10.5, 1, 4.0);
    mage.mob_entity.set_target(Some(player.clone()));
    select(mage, 0);
    assert!(targeting(mage, &patient));
    GoalSelector::tick(&mage.mob_entity.goals_selector, mage);
    for tick in 1..=60 {
        select(mage, tick);
        GoalSelector::tick_goals(&mage.mob_entity.goals_selector, mage, false);
    }
    let shot = thrown(&world, mage, &Potion::HEALING, 21)?;
    assert!(mage.mob_entity.get_target().is_none());
    impact(&shot, &patient);
    let living = patient.get_living_entity().ok_or("missing patient")?;
    assert_eq!(living.health.load(), 8.0);
    living.set_health(living.get_max_health());
    select(mage, 99);
    assert!(mage.mob_entity.get_target().is_none());
    for tick in 100..356 {
        select(mage, tick);
        if targeting(mage, &player) {
            break;
        }
    }
    assert!(targeting(mage, &player));
    mage.perform_ranged_attack(&player, 1.0);
    let _enemy = thrown(&world, mage, &Potion::POISON, 25)?;
    assert!(targeting(mage, &player));
    world.players.store(Arc::default());
    client.close().await;
    server.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn raid_throws_regeneration_only_at_a_visible_current_injured_ally() -> Check {
    let dir = tempfile::tempdir()?;
    crate::content::install_for_test(&dir)?;
    let (server, world, _, client) = mixed_content_session(&dir, "all").await;
    let caster = member(&world, &EntityType::WITCH, 4.5, 1, 26.0);
    let mage = witch(&caster)?;
    let ally = member(&world, &EntityType::EVOKER, 9.5, 1, 5.0);
    let living = ally.get_living_entity().ok_or("missing ally")?;
    let wall = BlockPos::new(7, 101, 10);
    world.set_block_state(&wall, Block::STONE.default_state.id, BlockFlags::NOTIFY_ALL);
    select(mage, 0);
    assert!(!targeting(mage, &ally));
    world.set_block_state(&wall, Block::AIR.default_state.id, BlockFlags::NOTIFY_ALL);
    select(mage, 10);
    assert!(targeting(mage, &ally));
    mage.set_drinking_potion(true);
    mage.perform_ranged_attack(&ally, 1.0);
    assert!(projectiles(&world).is_empty());
    mage.set_drinking_potion(false);
    mage.perform_ranged_attack(&ally, 1.0);
    let shot = thrown(&world, mage, &Potion::REGENERATION, 28)?;
    impact(&shot, &ally);
    assert!(living.has_effect(&StatusEffect::REGENERATION));
    assert!(!living.has_effect(&StatusEffect::POISON));
    for status in [RaidStatus::Victory, RaidStatus::Loss, RaidStatus::Stopped] {
        world
            .raids
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get_mut(1)
            .ok_or("raid")?
            .status = status;
        mage.mob_entity.set_target(Some(ally.clone()));
        mage.perform_ranged_attack(&ally, 1.0);
        assert!(projectiles(&world).is_empty());
    }
    world.players.store(Arc::default());
    client.close().await;
    server.shutdown().await;
    Ok(())
}
struct Gate {
    mode: AtomicU8,
    requests: AtomicU8,
    ally: Actor,
    enemy: i32,
}

impl EventHandler<EntityTargetEvent> for Gate {
    fn handle_blocking<'a>(
        &'a self,
        _: &'a Arc<Server>,
        event: &'a mut EntityTargetEvent,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            if event.reason == TargetReason::ClosestEntity
                && event.target_id == Some(self.ally.get_entity().entity_id)
            {
                self.requests.fetch_add(1, Relaxed);
                match self.mode.load(Relaxed) {
                    1 => event.cancelled = true,
                    2 => event.target_id = Some(self.enemy),
                    _ => {}
                }
            }
        })
    }
}

impl EventHandler<ProjectileLaunchEvent> for Gate {
    fn handle_blocking<'a>(
        &'a self,
        _: &'a Arc<Server>,
        event: &'a mut ProjectileLaunchEvent,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            event.cancelled = self.mode.load(Relaxed) == 3;
        })
    }
}

impl EventHandler<EntitySpawnEvent> for Gate {
    fn handle_blocking<'a>(
        &'a self,
        _: &'a Arc<Server>,
        event: &'a mut EntitySpawnEvent,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            if event.entity_type == EntityType::SPLASH_POTION.id.to_string() {
                assert!(event.world.raids.try_lock().is_ok());
                match self.mode.load(Relaxed) {
                    4 => event.cancelled = true,
                    5 => {
                        if let Some(living) = self.ally.get_living_entity() {
                            living.set_health(living.get_max_health());
                        }
                    }
                    _ => {}
                }
            }
        })
    }
}

impl EventHandler<PotionSplashEvent> for Gate {
    fn handle_blocking<'a>(
        &'a self,
        _: &'a Arc<Server>,
        event: &'a mut PotionSplashEvent,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            event.cancelled = self.mode.load(Relaxed) == 6;
        })
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn target_interception_and_potion_vetoes_cannot_turn_a_heal_into_an_attack() -> Check {
    let dir = tempfile::tempdir()?;
    crate::content::install_for_test(&dir)?;
    let (server, world, [player, other], client) = mixed_content_session(&dir, "all").await;
    other.get_entity().set_pos(Vector3::new(14.5, 100.0, 10.5));
    player.get_entity().set_pos(Vector3::new(2.5, 100.0, 10.5));
    let enemy: Actor = player;
    let caster = member(&world, &EntityType::WITCH, 5.5, 1, 26.0);
    let mage = witch(&caster)?;
    let ally = member(&world, &EntityType::VINDICATOR, 10.5, 1, 2.0);
    let living = ally.get_living_entity().ok_or("missing ally")?;
    // Establish the ordinary lower-priority hunt before a wounded raider appears.
    living.set_health(living.get_max_health());
    for tick in 0..256 {
        select(mage, tick);
        if targeting(mage, &enemy) {
            break;
        }
    }
    assert!(targeting(mage, &enemy));
    living.set_health(2.0);
    let gate = Arc::new(Gate {
        mode: AtomicU8::new(1),
        requests: AtomicU8::new(0),
        ally: ally.clone(),
        enemy: enemy.get_entity().entity_id,
    });
    server.plugin_manager.register::<EntityTargetEvent, _>(
        gate.clone(),
        EventPriority::Normal,
        true,
    );
    server.plugin_manager.register::<ProjectileLaunchEvent, _>(
        gate.clone(),
        EventPriority::Normal,
        true,
    );
    server.plugin_manager.register::<EntitySpawnEvent, _>(
        gate.clone(),
        EventPriority::Normal,
        true,
    );
    server.plugin_manager.register::<PotionSplashEvent, _>(
        gate.clone(),
        EventPriority::Normal,
        true,
    );
    select(mage, 260);
    assert_eq!(gate.requests.load(Relaxed), 1);
    assert!(targeting(mage, &enemy));
    gate.mode.store(2, Relaxed);
    select(mage, 370);
    assert_eq!(gate.requests.load(Relaxed), 2);
    assert!(targeting(mage, &enemy));
    // A running ranged goal may still pass its previous target for one tick.
    mage.perform_ranged_attack(&ally, 1.0);
    assert!(projectiles(&world).is_empty());
    for mode in 3..=6 {
        gate.mode.store(mode, Relaxed);
        living.set_health(2.0);
        mage.mob_entity.set_target(Some(ally.clone()));
        mage.perform_ranged_attack(&ally, 1.0);
        if mode < 6 {
            assert!(projectiles(&world).is_empty());
        } else {
            let shot = thrown(&world, mage, &Potion::HEALING, 21)?;
            impact(&shot, &ally);
            assert_eq!(living.health.load(), 2.0);
        }
    }
    assert_eq!(living.health.load(), 2.0);
    world.players.store(Arc::default());
    client.close().await;
    server.shutdown().await;
    Ok(())
}
