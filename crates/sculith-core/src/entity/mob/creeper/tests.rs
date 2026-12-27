use super::CreeperEntity;
use crate::{
    entity::{
        Entity, EntityBase, area_effect_cloud::AreaEffectCloudEntity,
        lightning::LightningBoltEntity, mob::Mob, player::Player, projectile::arrow::ArrowEntity,
        r#type::from_type,
    },
    net::bedrock::mixed_content_session,
    plugin::{
        BoxFuture, EventHandler, EventPriority,
        api::events::entity::{
            creeper_power::CreeperPowerEvent, entity_damage::EntityDamageEvent,
            entity_explode::EntityExplodeEvent, entity_spawn::EntitySpawnEvent,
            explosion_prime::ExplosionPrimeEvent, item_spawn::ItemSpawnEvent,
        },
    },
    server::Server,
    world::World,
};
use sculith_data::{
    damage::DamageType,
    effect::StatusEffect,
    entity::EntityType,
    item::Item,
    item_stack::ItemStack,
    potion::Effect,
    tag::{self, Taggable},
};
use sculith_nbt::compound::NbtCompound;
use sculith_protocol::bedrock::client::set_actor_data::{
    MetadataValue, entity_data_flag, entity_data_key,
};
use sculith_util::{Difficulty, GameMode, Hand, math::vector3::Vector3};
use std::sync::{
    Arc, Weak,
    atomic::{AtomicBool, AtomicU8, Ordering::Relaxed},
};
use uuid::Uuid;

type Check = Result<(), Box<dyn std::error::Error>>;
const TARGETS: &str = "mob_creeper,mob_skeleton,mob_wither_skeleton,mob_zombie,mob_piglin,pigs";

async fn run(
    modules: &str,
    check: impl FnOnce(&Arc<Server>, &Arc<World>, &[Arc<Player>; 2]) -> Check,
) -> Check {
    let folder = tempfile::tempdir()?;
    crate::content::install_for_test(&folder)?;
    let (server, world, players, client) = mixed_content_session(&folder, modules).await;
    world.set_difficulty(Difficulty::Normal);
    rules(&world, true);
    for player in &players {
        player.gamemode.store(GameMode::Spectator);
    }
    let result = check(&server, &world, &players);
    world.players.store(Arc::default());
    players[1]
        .client
        .java()
        .ok_or("missing Java client")?
        .close();
    client.close().await;
    world.level.shutdown().await;
    result
}

fn rules(world: &World, drops: bool) {
    world.level_info.rcu(|info| {
        let mut next = (**info).clone();
        next.game_rules.mob_griefing = false;
        next.game_rules.mob_drops = drops;
        next
    });
}

fn position(x: f64) -> Vector3<f64> {
    Vector3::new(x, 100.0, 2.5)
}

fn creeper(world: &Arc<World>, charged: bool) -> Arc<CreeperEntity> {
    let mob = CreeperEntity::new(Entity::new(
        world.clone(),
        position(2.5),
        &EntityType::CREEPER,
    ));
    mob.set_charged(charged);
    assert!(world.spawn_entity(mob.clone()));
    mob
}

fn target(world: &Arc<World>, kind: &'static EntityType) -> Arc<dyn EntityBase> {
    let actor = from_type(kind, position(3.5), world, Uuid::new_v4());
    assert!(world.spawn_entity(actor.clone()));
    actor
}

fn take_items(world: &World, matches: impl Fn(&Item) -> bool) -> Vec<&'static Item> {
    let mut found = Vec::new();
    for actor in world.entities.load_full().iter() {
        let Some(drop) = actor.get_item_entity() else {
            continue;
        };
        let stack = drop
            .get_item_stack()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if matches(stack.item) {
            found.extend(std::iter::repeat_n(
                stack.item,
                usize::from(stack.item_count),
            ));
        }
        actor.get_entity().remove();
    }
    found
}

fn heads(world: &World) -> Vec<&'static Item> {
    take_items(world, |item| {
        [
            &Item::PIGLIN_HEAD,
            &Item::CREEPER_HEAD,
            &Item::SKELETON_SKULL,
            &Item::WITHER_SKELETON_SKULL,
            &Item::ZOMBIE_HEAD,
        ]
        .contains(&item)
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn blast_falloff_uses_the_same_diameter_for_exposure_and_damage() -> Check {
    use crate::world::explosion::{
        BlockInteraction, DefaultExplosionDamageCalculator, Explosion, ExplosionDamageCalculator,
    };

    run(TARGETS, |_, world, _| {
        let victim = target(world, &EntityType::SKELETON);
        let damage = |distance: f64, exposure| {
            let blast = Explosion::new(3.0, position(3.5 + distance), BlockInteraction::Keep);
            DefaultExplosionDamageCalculator.get_entity_damage_amount(
                &blast,
                victim.as_ref(),
                exposure,
            )
        };
        for (distance, exposure, expected) in [
            (0.0, 1.0, 43.0),
            (3.0, 1.0, 16.75),
            (0.0, 0.5, 16.75),
            (6.0, 1.0, 1.0),
            (0.0, 0.0, 1.0),
        ] {
            assert!((damage(distance, exposure) - expected).abs() < f32::EPSILON);
        }
        Ok(())
    })
    .await
}

fn dead(target: &dyn EntityBase) -> bool {
    target
        .get_living_entity()
        .is_some_and(|living| living.dead.load(Relaxed))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn charged_blast_uses_each_vanilla_head_table_and_only_one_victim_per_blast() -> Check {
    run(TARGETS, |_, world, _| {
        for (kind, head) in [
            (&EntityType::CREEPER, &Item::CREEPER_HEAD),
            (&EntityType::SKELETON, &Item::SKELETON_SKULL),
            (&EntityType::WITHER_SKELETON, &Item::WITHER_SKELETON_SKULL),
            (&EntityType::ZOMBIE, &Item::ZOMBIE_HEAD),
            (&EntityType::PIGLIN, &Item::PIGLIN_HEAD),
        ] {
            let blast = creeper(world, true);
            let primary = target(world, kind);
            let secondary = target(world, kind);
            blast.explode();
            assert!(
                dead(primary.as_ref()) && dead(secondary.as_ref()),
                "{}",
                kind.resource_name
            );
            assert_eq!(heads(world), [head], "{}", kind.resource_name);
            primary.get_entity().remove();
            secondary.get_entity().remove();
            blast.explode();
            assert!(heads(world).is_empty());
        }
        Ok(())
    })
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ordinary_blast_unlisted_victims_and_disabled_mob_drops_produce_no_heads() -> Check {
    run(TARGETS, |_, world, _| {
        for (charged, drops, kind) in [
            (false, true, &EntityType::SKELETON),
            (true, true, &EntityType::PIG),
            (true, false, &EntityType::ZOMBIE),
        ] {
            rules(world, drops);
            let blast = creeper(world, charged);
            let victim = target(world, kind);
            blast.explode();
            assert!(dead(victim.as_ref()));
            assert!(heads(world).is_empty());
            victim.get_entity().remove();
        }
        Ok(())
    })
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn creeper_disc_pool_credits_the_archer_instead_of_the_projectile() -> Check {
    run(
        "mob_creeper,mob_skeleton,mob_bogged,mob_parched,pigs",
        |_, world, _| {
            for (kind, drops, count) in [
                (&EntityType::PIG, true, 0),
                (&EntityType::SKELETON, false, 0),
                (&EntityType::SKELETON, true, 1),
                (&EntityType::BOGGED, true, 1),
                (&EntityType::PARCHED, true, 1),
            ] {
                rules(world, drops);
                let victim = creeper(world, false);
                let shooter = target(world, kind);
                let arrow = ArrowEntity::new(
                    Entity::new(world.clone(), position(3.0), &EntityType::ARROW),
                    Some(shooter.get_entity()),
                );
                victim.damage_with_context(
                    victim.as_ref(),
                    100.0,
                    DamageType::ARROW,
                    None,
                    Some(&arrow),
                    Some(shooter.as_ref()),
                );
                assert!(dead(victim.as_ref()));
                let discs = take_items(world, |item| {
                    item.has_tag(&tag::Item::MINECRAFT_CREEPER_DROP_MUSIC_DISCS)
                });
                assert_eq!(discs.len(), count, "{}", kind.resource_name);
                shooter.get_entity().remove();
                victim.get_entity().remove();
            }
            Ok(())
        },
    )
    .await
}

fn affect(mob: &CreeperEntity) {
    mob.mob_entity.living_entity.add_effect(Effect {
        effect_type: &StatusEffect::SLOWNESS,
        duration: 400,
        amplifier: 1,
        ambient: true,
        show_particles: true,
        show_icon: false,
        blend: false,
    });
}

fn clouds(world: &World) -> Vec<Arc<dyn EntityBase>> {
    world
        .entities
        .load()
        .iter()
        .filter(|actor| {
            actor.get_entity().entity_type == &EntityType::AREA_EFFECT_CLOUD
                && actor.get_entity().is_alive()
        })
        .cloned()
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn active_creeper_effects_form_one_ownerless_cloud_with_a_delayed_quarter_duration() -> Check
{
    run("mob_creeper,pigs", |server, world, _| {
        creeper(world, false).explode();
        assert!(clouds(world).is_empty());
        let mob = creeper(world, true);
        affect(&mob);
        mob.explode();
        mob.explode();
        assert!(!mob.get_entity().is_alive());
        let all = clouds(world);
        assert_eq!(all.len(), 1);
        let cloud = all[0]
            .cast_any()
            .downcast_ref::<AreaEffectCloudEntity>()
            .ok_or("missing cloud actor")?;
        assert_eq!(cloud.entity.pos.load(), position(2.5));
        assert!(cloud.owner.uuid().is_none());
        assert_eq!(
            *cloud
                .duration
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            300
        );
        assert_eq!(
            *cloud
                .radius
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            2.5
        );
        let pig = target(world, &EntityType::PIG);
        let living = pig.get_living_entity().ok_or("missing target")?;
        for _ in 0..9 {
            cloud.tick(cloud, server);
        }
        assert!(!living.has_effect(&StatusEffect::SLOWNESS));
        cloud.tick(cloud, server);
        let applied = living
            .get_effect(&StatusEffect::SLOWNESS)
            .ok_or("no cloud effect")?;
        assert_eq!((applied.duration, applied.amplifier), (100, 1));
        assert!(applied.ambient && applied.show_particles && !applied.show_icon);
        let current = *cloud
            .radius
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert!((current - (2.0 - 2.5 / 300.0)).abs() < 1e-5);
        Ok(())
    })
    .await
}

struct ChangeRadius {
    source: Weak<CreeperEntity>,
    calls: AtomicU8,
}

impl EventHandler<ExplosionPrimeEvent> for ChangeRadius {
    fn handle_blocking<'a>(
        &'a self,
        _: &'a Arc<Server>,
        event: &'a mut ExplosionPrimeEvent,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            if self.calls.fetch_add(1, Relaxed) == 0
                && let Some(actor) = self.source.upgrade()
            {
                actor.explode();
            }
            event.radius = 0.0;
        })
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reentrant_prime_uses_the_approved_radius_once() -> Check {
    run("mob_creeper", |server, world, _| {
        let source = creeper(world, true);
        affect(&source);
        let victim = target(world, &EntityType::CREEPER);
        let hook = Arc::new(ChangeRadius {
            source: Arc::downgrade(&source),
            calls: AtomicU8::new(0),
        });
        server.plugin_manager.register::<ExplosionPrimeEvent, _>(
            hook.clone(),
            EventPriority::Normal,
            true,
        );
        source.explode();
        assert_eq!(hook.calls.load(Relaxed), 1);
        assert!(!source.get_entity().is_alive());
        assert!(!dead(victim.as_ref()));
        assert!(heads(world).is_empty());
        assert_eq!(clouds(world).len(), 1);
        Ok(())
    })
    .await
}

struct Veto(AtomicBool);

macro_rules! veto {
    ($event:ty) => {
        impl EventHandler<$event> for Veto {
            fn handle_blocking<'a>(
                &'a self,
                _: &'a Arc<Server>,
                event: &'a mut $event,
            ) -> BoxFuture<'a, ()> {
                Box::pin(async move {
                    if self.0.swap(false, Relaxed) {
                        event.cancelled = true;
                    }
                })
            }
        }
    };
}

veto!(ExplosionPrimeEvent);
veto!(EntityExplodeEvent);
veto!(CreeperPowerEvent);
veto!(EntityDamageEvent);
veto!(ItemSpawnEvent);
veto!(EntitySpawnEvent);

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn vetoes_before_prime_and_explosion_leave_the_creeper_reusable_without_partial_effects()
-> Check {
    run("mob_creeper", |server, world, _| {
        let mob = creeper(world, true);
        affect(&mob);
        let victim = target(world, &EntityType::CREEPER);
        let prime = Arc::new(Veto(AtomicBool::new(true)));
        let blast = Arc::new(Veto(AtomicBool::new(true)));
        server.plugin_manager.register::<ExplosionPrimeEvent, _>(
            prime.clone(),
            EventPriority::Normal,
            true,
        );
        server.plugin_manager.register::<EntityExplodeEvent, _>(
            blast.clone(),
            EventPriority::Normal,
            true,
        );
        mob.set_fuse(1);
        for still_armed in [true, false] {
            mob.set_ignited(true);
            mob.mob_tick(mob.as_ref());
            assert!(!prime.0.load(Relaxed));
            assert_eq!(blast.0.load(Relaxed), still_armed);
            assert!(mob.get_entity().is_alive());
            assert!(!mob.is_ignited() && !dead(mob.as_ref()));
            check_flags(&mob, false);
            assert_eq!(mob.fuse_speed.load(Relaxed), -1);
            assert_eq!(mob.current_fuse_time.load(Relaxed), 0);
            assert!(!dead(victim.as_ref()));
            assert!(clouds(world).is_empty());
            assert!(heads(world).is_empty());
        }
        mob.set_ignited(true);
        mob.mob_tick(mob.as_ref());
        assert!(!mob.get_entity().is_alive());
        assert!(dead(victim.as_ref()));
        assert_eq!(heads(world), [&Item::CREEPER_HEAD]);
        assert_eq!(clouds(world).len(), 1);
        Ok(())
    })
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn damage_item_and_cloud_vetoes_are_independent() -> Check {
    run("mob_creeper", |server, world, _| {
        let blast = creeper(world, true);
        affect(&blast);
        let victim = target(world, &EntityType::CREEPER);
        let damage = Arc::new(Veto(AtomicBool::new(true)));
        let spawn = Arc::new(Veto(AtomicBool::new(true)));
        server.plugin_manager.register::<EntityDamageEvent, _>(
            damage.clone(),
            EventPriority::Normal,
            true,
        );
        server.plugin_manager.register::<EntitySpawnEvent, _>(
            spawn.clone(),
            EventPriority::Normal,
            true,
        );
        blast.explode();
        assert!(!damage.0.load(Relaxed) && !spawn.0.load(Relaxed));
        assert!(!dead(victim.as_ref()));
        assert!(heads(world).is_empty());
        assert!(clouds(world).is_empty());
        assert!(!blast.get_entity().is_alive());

        let second = creeper(world, true);
        affect(&second);
        let item = Arc::new(Veto(AtomicBool::new(true)));
        server.plugin_manager.register::<ItemSpawnEvent, _>(
            item.clone(),
            EventPriority::Normal,
            true,
        );
        second.explode();
        assert!(!item.0.load(Relaxed));
        assert!(dead(victim.as_ref()));
        assert!(heads(world).is_empty());
        assert_eq!(clouds(world).len(), 1);
        Ok(())
    })
    .await
}

fn check_flags(mob: &CreeperEntity, ignited: bool) {
    let base = mob.get_entity().bedrock_metadata();
    let powered = (1i64 << entity_data_flag::POWERED) | (1i64 << entity_data_flag::CHARGED);
    let mask = powered
        | (1i64 << entity_data_flag::HAS_COLLISION)
        | (1i64 << entity_data_flag::HAS_GRAVITY);
    let lit = 1i64 << entity_data_flag::IGNITED;
    let check = |flags: Option<&MetadataValue>| {
        assert!(
            matches!(flags,Some(MetadataValue::Int64(bits)) if *bits & mask == mask && (*bits & lit != 0) == ignited)
        );
    };
    check(base.0.get(&entity_data_key::FLAGS));
    for current in [false, true] {
        let packet = crate::entity::bedrock_actor_spawn_packet(mob, current);
        check(packet.actor_data.0.get(&entity_data_key::FLAGS));
    }
}

fn nearby(world: &Arc<World>) -> Arc<CreeperEntity> {
    CreeperEntity::new(Entity::new(
        world.clone(),
        Vector3::new(11.0, 100.0, 10.5),
        &EntityType::CREEPER,
    ))
}

// Follow the hand-aware path and the legacy main-hand fallback used by the Java handler.
fn use_hand(mob: &CreeperEntity, player: &Arc<Player>, hand: Hand) {
    let mut stack = player.inventory.get_stack_in_hand(hand);
    if mob.interact_with_hand(player, &mut stack, hand).is_some() {
        player.inventory.set_stack_in_hand(hand, stack);
    } else {
        stack = player.inventory.held_item();
        crate::entity::EntityBase::interact(mob, player, &mut stack);
        player.inventory.set_held_item(stack);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lightning_and_hand_ignition_keep_saved_state_and_apply_one_correct_cost() -> Check {
    run("mob_creeper", |server, world, [bedrock, java]| {
        let mob = nearby(world);
        assert!(world.spawn_entity(mob.clone()));
        let veto = Arc::new(Veto(AtomicBool::new(true)));
        server.plugin_manager.register::<CreeperPowerEvent, _>(
            veto.clone(),
            EventPriority::Normal,
            true,
        );
        let bolt = LightningBoltEntity::new(Entity::new(
            world.clone(),
            mob.get_entity().pos.load(),
            &EntityType::LIGHTNING_BOLT,
        ));
        mob.on_lightning_strike(mob.as_ref(), &bolt);
        assert!(!veto.0.load(Relaxed) && !mob.is_charged());
        assert!(mob.mob_entity.living_entity.health.load() < 20.0);
        mob.on_lightning_strike(mob.as_ref(), &bolt);
        assert!(mob.is_charged());

        java.gamemode.store(GameMode::Survival);
        java.inventory
            .set_held_item(ItemStack::new(1, &Item::FLINT_AND_STEEL));
        java.inventory
            .set_stack_in_hand(Hand::Left, ItemStack::new(1, &Item::EMERALD));
        use_hand(&mob, java, Hand::Left);
        assert!(!mob.is_ignited());
        java.inventory
            .set_stack_in_hand(Hand::Left, ItemStack::new(2, &Item::FIRE_CHARGE));
        use_hand(&mob, java, Hand::Left);
        assert!(mob.is_ignited());
        assert_eq!(java.inventory.held_item().get_damage(), 0);
        assert_eq!(java.inventory.get_stack_in_hand(Hand::Left).item_count, 1);
        let mut nbt = NbtCompound::new();
        mob.write_custom_nbt(&mut nbt);
        let loaded = nearby(world);
        loaded.read_custom_nbt(&nbt);
        assert!(loaded.is_charged() && loaded.is_ignited());
        check_flags(&mob, true);
        check_flags(&loaded, true);

        mob.set_ignited(false);
        check_flags(&mob, false);
        bedrock.gamemode.store(GameMode::Creative);
        bedrock
            .inventory
            .set_held_item(ItemStack::new(1, &Item::FIRE_CHARGE));
        use_hand(&mob, bedrock, Hand::Right);
        assert!(mob.is_ignited());
        assert_eq!(bedrock.inventory.held_item().item_count, 1);
        mob.set_ignited(false);
        bedrock.gamemode.store(GameMode::Survival);
        let mut tool = ItemStack::new(1, &Item::FLINT_AND_STEEL);
        tool.set_damage(tool.get_max_damage().ok_or("undamageable tool")? - 1);
        bedrock.inventory.set_held_item(tool);
        use_hand(&mob, bedrock, Hand::Right);
        assert!(mob.is_ignited());
        assert!(bedrock.inventory.held_item().is_empty());
        Ok(())
    })
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn disabled_creepers_cannot_consume_igniters_or_explode_after_reload() -> Check {
    run("pigs", |_, world, [bedrock, _]| {
        let stale = nearby(world);
        assert!(!world.spawn_entity(stale.clone()));
        world.add_entity_silent(stale.clone());
        bedrock.gamemode.store(GameMode::Survival);
        bedrock
            .inventory
            .set_held_item(ItemStack::new(1, &Item::FLINT_AND_STEEL));
        use_hand(&stale, bedrock, Hand::Right);
        assert!(!stale.is_ignited());
        assert_eq!(bedrock.inventory.held_item().get_damage(), 0);
        affect(&stale);
        stale.explode();
        assert!(stale.get_entity().is_alive());
        assert!(!dead(stale.as_ref()));
        assert!(clouds(world).is_empty());
        Ok(())
    })
    .await
}
