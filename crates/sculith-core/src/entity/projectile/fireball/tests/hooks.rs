use super::*;
use crate::plugin::{
    BoxFuture, EventHandler,
    api::events::{
        EventPriority,
        block::block_ignite::BlockIgniteEvent,
        entity::{
            entity_combust_by_entity::EntityCombustByEntityEvent, entity_damage::EntityDamageEvent,
            entity_explode::EntityExplodeEvent, entity_spawn::EntitySpawnEvent,
            projectile_hit::ProjectileHitEvent, projectile_launch::ProjectileLaunchEvent,
        },
    },
};
use std::sync::atomic::AtomicUsize;

#[derive(Default)]
struct Gate {
    launches: AtomicUsize,
    spawns: AtomicUsize,
    hits: AtomicUsize,
    ignitions: AtomicUsize,
    burns: AtomicUsize,
    damage: AtomicUsize,
    blasts: AtomicUsize,
}

macro_rules! cancel_first {
    ($event:ty,$counter:ident) => {
        impl EventHandler<$event> for Gate {
            fn handle_blocking<'a>(
                &'a self,
                _: &'a Arc<Server>,
                event: &'a mut $event,
            ) -> BoxFuture<'a, ()> {
                Box::pin(async move {
                    if self.$counter.fetch_add(1, Relaxed) == 0 {
                        event.cancelled = true;
                    }
                })
            }
        }
    };
}

cancel_first!(ProjectileLaunchEvent, launches);
cancel_first!(EntitySpawnEvent, spawns);
cancel_first!(ProjectileHitEvent, hits);
cancel_first!(BlockIgniteEvent, ignitions);
cancel_first!(EntityCombustByEntityEvent, burns);
cancel_first!(EntityDamageEvent, damage);
cancel_first!(EntityExplodeEvent, blasts);

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn launch_and_spawn_denials_do_not_publish_or_retry_the_same_volley() -> Result {
    let a = Arena::new("mob_ghast").await?;
    let mob = a.ghast();
    let mut goal = GhastShootFireballGoal::new(Arc::downgrade(&mob));
    let gate = Arc::new(Gate::default());
    let pm = &a.server.plugin_manager;
    pm.register::<ProjectileLaunchEvent, _>(gate.clone(), EventPriority::Normal, true);
    pm.register::<EntitySpawnEvent, _>(gate.clone(), EventPriority::Normal, true);
    goal.start(&*mob);
    for cycle in 1..=3 {
        for _ in 0..if cycle == 1 { 20 } else { 60 } {
            goal.tick(&*mob);
        }
        assert_eq!(gate.launches.load(Relaxed), cycle);
        assert_eq!(gate.spawns.load(Relaxed), cycle - 1);
        assert_eq!(
            a.shots(&EntityType::FIREBALL).len(),
            usize::from(cycle == 3)
        );
    }
    a.close().await
}

const FLOOR: BlockPos = BlockPos::new(8, 99, 8);

fn griefing(world: &World, enabled: bool) {
    world.level_info.rcu(|old| {
        let mut settings = (**old).clone();
        settings.game_rules.mob_griefing = enabled;
        settings
    });
}

fn hit_floor(a: &Arena, shooter: &Entity, border: bool) {
    let shot = small(a, shooter);
    let hit = ProjectileHit::Block {
        pos: FLOOR,
        face: BlockDirection::Up,
        hit_pos: FLOOR.up().to_centered_f64(),
        normal: Vector3::new(0.0, 1.0, 0.0),
        world_border: border,
    };
    let _ = hit_target_or_deflect_self(&shot, hit, &a.server);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn blaze_ignition_checks_hit_fire_permission_and_actual_surface() -> Result {
    let a = Arena::new("mob_blaze").await?;
    let mob = a.blaze();
    let source = mob.get_entity();
    place(&a.world, FLOOR, &Block::SOUL_SOIL);
    let gate = Arc::new(Gate::default());
    let pm = &a.server.plugin_manager;
    pm.register::<ProjectileHitEvent, _>(gate.clone(), EventPriority::Normal, true);
    pm.register::<BlockIgniteEvent, _>(gate.clone(), EventPriority::Normal, true);
    griefing(&a.world, true);
    hit_floor(&a, source, false);
    assert_eq!(gate.hits.load(Relaxed), 1);
    assert_eq!(gate.ignitions.load(Relaxed), 0);
    assert!(a.world.get_block_state(&FLOOR.up()).is_air());
    hit_floor(&a, source, false);
    assert_eq!(gate.ignitions.load(Relaxed), 1);
    assert!(a.world.get_block_state(&FLOOR.up()).is_air());
    griefing(&a.world, false);
    hit_floor(&a, source, false);
    assert!(a.world.get_block_state(&FLOOR.up()).is_air());
    griefing(&a.world, true);
    hit_floor(&a, source, true);
    assert!(a.world.get_block_state(&FLOOR.up()).is_air());
    hit_floor(&a, source, false);
    assert_eq!(a.world.get_block(&FLOOR.up()), &Block::SOUL_FIRE);
    place(&a.world, FLOOR.up(), &Block::AIR);
    place(&a.world, FLOOR, &Block::STONE);
    hit_floor(&a, source, false);
    assert_eq!(a.world.get_block(&FLOOR.up()), &Block::FIRE);
    a.close().await
}

fn hit_player(a: &Arena, source: &Entity) {
    let shot = small(a, source);
    let hit = ProjectileHit::Entity {
        entity: a.java.clone(),
        hit_pos: a.java.position(),
        normal: Vector3::new(0.0, 0.0, 1.0),
    };
    let _ = hit_target_or_deflect_self(&shot, hit, &a.server);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn denied_damage_restores_fire_ticks_and_denied_combustion_keeps_damage() -> Result {
    let a = Arena::new("all").await?;
    let blaze = a.blaze();
    let gate = Arc::new(Gate::default());
    let pm = &a.server.plugin_manager;
    pm.register::<EntityDamageEvent, _>(gate.clone(), EventPriority::Normal, true);
    let source = blaze.get_entity();
    let target = a.java.get_entity();
    let health = a.java.living_entity.health.load();
    target.fire_ticks.store(17, Relaxed);
    hit_player(&a, source);
    assert_eq!(a.java.living_entity.health.load(), health);
    assert_eq!(target.fire_ticks.load(Relaxed), 17);
    pm.register::<EntityCombustByEntityEvent, _>(gate.clone(), EventPriority::Normal, true);
    hit_player(&a, source);
    assert_eq!(gate.burns.load(Relaxed), 1);
    assert_eq!(target.fire_ticks.load(Relaxed), 17);
    assert!(a.java.living_entity.health.load() < health);
    a.close().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn disabled_fireballs_do_not_ignite_blocks_even_if_a_projectile_is_supplied() -> Result {
    let a = Arena::new("none").await?;
    assert!(!a.world.allows_entity(&EntityType::SMALL_FIREBALL));
    place(&a.world, FLOOR, &Block::STONE);
    griefing(&a.world, true);
    hit_floor(&a, a.java.get_entity(), false);
    assert!(a.world.get_block_state(&FLOOR.up()).is_air());
    a.close().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ghast_fire_requires_a_spark_solid_ground_permission_and_consent() -> Result {
    let a = Arena::new("mob_ghast").await?;
    let mob = a.ghast();
    let shot = aimed(&a, mob.get_entity());
    let gate = Arc::new(Gate::default());
    a.server.plugin_manager.register::<BlockIgniteEvent, _>(
        gate.clone(),
        EventPriority::Normal,
        true,
    );
    let pos = FLOOR.up();
    let spark = |allow| shot.ignite_explosion(&a.world, [pos], || allow);
    griefing(&a.world, true);
    spark(true);
    place(&a.world, FLOOR, &Block::STONE);
    spark(false);
    griefing(&a.world, false);
    spark(true);
    assert_eq!(gate.ignitions.load(Relaxed), 0);
    assert!(a.world.get_block_state(&pos).is_air());
    griefing(&a.world, true);
    spark(true);
    assert_eq!(gate.ignitions.load(Relaxed), 1);
    assert!(a.world.get_block_state(&pos).is_air());
    spark(true);
    assert_eq!(a.world.get_block(&pos), &Block::FIRE);
    place(&a.world, pos, &Block::STONE);
    spark(true);
    assert_eq!(gate.ignitions.load(Relaxed), 2);
    assert_eq!(a.world.get_block(&pos), &Block::STONE);
    a.close().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_vetoed_or_non_griefing_ghast_blast_cannot_break_its_contact_block() -> Result {
    let a = Arena::new("mob_ghast").await?;
    let mob = a.ghast();
    let gate = Arc::new(Gate::default());
    a.server.plugin_manager.register::<EntityExplodeEvent, _>(
        gate.clone(),
        EventPriority::Normal,
        true,
    );
    let pos = BlockPos::new(3, 101, 3);
    place(&a.world, pos, &Block::WHITE_WOOL);
    let blast = || {
        let shot = aimed(&a, mob.get_entity());
        let hit_pos = pos.to_centered_f64();
        shot.get_entity().set_pos(hit_pos);
        let hit = ProjectileHit::Block {
            pos,
            face: BlockDirection::Up,
            hit_pos,
            normal: Vector3::new(0.0, 1.0, 0.0),
            world_border: false,
        };
        assert_eq!(
            hit_target_or_deflect_self(shot.as_ref(), hit, &a.server),
            HitOutcome::Hit
        );
    };
    griefing(&a.world, true);
    blast();
    assert_eq!(gate.blasts.load(Relaxed), 1);
    assert_eq!(a.world.get_block(&pos), &Block::WHITE_WOOL);
    griefing(&a.world, false);
    blast();
    assert_eq!(a.world.get_block(&pos), &Block::WHITE_WOOL);
    griefing(&a.world, true);
    blast();
    assert_eq!(gate.blasts.load(Relaxed), 3);
    assert!(a.world.get_block_state(&pos).is_air());
    a.close().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn returned_fireball_respects_explicit_immunity_and_damage_veto() -> Result {
    let a = Arena::new("all").await?;
    let ghast = a.ghast();
    let shot = aimed(&a, a.bedrock.get_entity());
    let gate = Arc::new(Gate::default());
    a.server.plugin_manager.register::<EntityDamageEvent, _>(
        gate.clone(),
        EventPriority::Normal,
        true,
    );
    let health = ghast.mob_entity.living_entity.health.load();
    let apply_hit = || hurt(&ghast, shot.as_ref(), a.bedrock.as_ref());
    ghast
        .get_entity()
        .set_damage_immunity(DamageType::FIREBALL, true);
    assert!(!apply_hit());
    assert_eq!(gate.damage.load(Relaxed), 0);
    ghast
        .get_entity()
        .set_damage_immunity(DamageType::FIREBALL, false);
    assert!(!apply_hit());
    assert_eq!(gate.damage.load(Relaxed), 1);
    assert_eq!(ghast.mob_entity.living_entity.health.load(), health);
    a.close().await
}
