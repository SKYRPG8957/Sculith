use super::BowAttackGoal;
use crate::{
    entity::{
        Entity, EntityBase,
        ai::goal::goal_selector::GoalSelector,
        bedrock_actor_spawn_packet,
        mob::Mob,
        projectile::{
            ProjectileHit,
            arrow::{ArrowEntity, ArrowPickup},
            hit_target_or_deflect_self,
        },
        r#type::from_type,
    },
    net::bedrock::mixed_content_session,
    plugin::{
        BoxFuture, EventHandler, EventPriority,
        api::events::entity::{
            entity_shoot_bow::EntityShootBowEvent, entity_spawn::EntitySpawnEvent,
            projectile_hit::ProjectileHitEvent, projectile_launch::ProjectileLaunchEvent,
        },
    },
    server::Server,
    world::World,
};
use sculith_data::{
    Block, data_component_impl::EquipmentSlot, effect::StatusEffect, entity::EntityType,
    item::Item, item_stack::ItemStack,
};
use sculith_nbt::compound::NbtCompound;
use sculith_protocol::{
    VarInt,
    bedrock::client::set_actor_data::{MetadataValue, entity_data_key},
};
use sculith_util::{
    Difficulty,
    math::{position::BlockPos, vector3::Vector3},
    version::JavaMinecraftVersion,
};
use sculith_world::world::BlockFlags;
use std::sync::{
    Arc, Weak,
    atomic::{AtomicU8, Ordering::Relaxed},
};
use uuid::Uuid;

type Check = Result<(), Box<dyn std::error::Error>>;
const ARCHERS: &str = "mob_skeleton,mob_bogged,mob_parched,pigs";

async fn run(modules: &str, check: impl FnOnce(&Arc<Server>, &Arc<World>) -> Check) -> Check {
    let folder = tempfile::tempdir()?;
    crate::content::install_for_test(&folder)?;
    let (server, world, [_, java], client) = mixed_content_session(&folder, modules).await;
    world.set_difficulty(Difficulty::Normal);
    let result = check(&server, &world);
    world.players.store(Arc::default());
    java.client.java().ok_or("Java session")?.close();
    client.close().await;
    world.level.shutdown().await;
    result
}

fn actor(world: &Arc<World>, kind: &'static EntityType, x: f64) -> Arc<dyn EntityBase> {
    let actor = from_type(kind, Vector3::new(x, 100.0, 6.5), world, Uuid::new_v4());
    assert!(world.spawn_entity(actor.clone()));
    actor
}

fn arrows(world: &World) -> Vec<Arc<dyn EntityBase>> {
    world
        .entities
        .load()
        .iter()
        .filter(|e| e.get_entity().entity_type == &EntityType::ARROW && e.get_entity().is_alive())
        .cloned()
        .collect()
}

fn ticking(mob: &dyn Mob, ticks: i32) {
    let selector = &mob.get_mob_entity().goals_selector;
    for _ in 0..ticks {
        GoalSelector::tick(selector, mob);
        assert!(selector.is_running::<BowAttackGoal>());
    }
}

fn expect_one_arrow(world: &World) {
    let shots = arrows(world);
    assert_eq!(shots.len(), 1);
    shots[0].get_entity().remove();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn archer_reload_and_fifteen_block_strafe_distance_follow_the_live_goal() -> Check {
    run(ARCHERS, |_, world| {
        for (kind, normal, hard) in [
            (&EntityType::SKELETON, 40, 20),
            (&EntityType::STRAY, 40, 20),
            (&EntityType::BOGGED, 70, 50),
            (&EntityType::PARCHED, 70, 50),
        ] {
            for (difficulty, reload) in [
                (Difficulty::Easy, normal),
                (Difficulty::Normal, normal),
                (Difficulty::Hard, hard),
            ] {
                world.set_difficulty(difficulty);
                let archer = actor(world, kind, 0.25);
                let mob = archer.get_mob().ok_or("missing archer")?;
                assert!(BowAttackGoal::is_holding_bow(mob), "{}", kind.resource_name);
                let target = actor(world, &EntityType::PIG, 15.25);
                mob.get_mob_entity().set_target(Some(target.clone()));
                // First tick starts drawing. The twentieth visible tick stops navigation.
                ticking(mob, 19);
                assert!(!mob.is_navigator_idle());
                ticking(mob, 1);
                assert!(mob.is_navigator_idle());
                assert!(arrows(world).is_empty());
                ticking(mob, 1);
                expect_one_arrow(world);

                // Fifteen blocks is the movement threshold, not a projectile cut-off.
                target.get_entity().set_pos(Vector3::new(15.5, 100.0, 6.5));
                ticking(mob, reload + 19);
                assert!(!mob.is_navigator_idle());
                assert!(
                    arrows(world).is_empty(),
                    "early second shot for {}",
                    kind.resource_name
                );
                ticking(mob, 1);
                expect_one_arrow(world);
                archer.get_entity().remove();
                target.get_entity().remove();
            }
        }
        Ok(())
    })
    .await
}

fn java_color(shot: &dyn EntityBase, version: JavaMinecraftVersion) -> Option<i32> {
    let data = shot.java_spawn_metadata(version)?;
    let start = data.windows(2).position(|pair| pair == [11, 1])?;
    let mut remaining = &data[start + 2..];
    let color = VarInt::decode(&mut remaining).ok()?.0;
    (remaining == [255]).then_some(color)
}

fn check_views(shot: &dyn EntityBase, effect: &StatusEffect, display: i8) {
    for current in [false, true] {
        let packet = bedrock_actor_spawn_packet(shot, current);
        assert!(
            matches!(packet.actor_data.0.get(&entity_data_key::CUSTOM_DISPLAY),
            Some(MetadataValue::Byte(value)) if *value == display)
        );
    }
    for version in [JavaMinecraftVersion::V_26_3, JavaMinecraftVersion::V_26_4] {
        assert_eq!(java_color(shot, version), Some(effect.color));
    }
}

fn impact(shot: &dyn EntityBase, victim: &Arc<dyn EntityBase>, server: &Server) {
    let hit = ProjectileHit::Entity {
        entity: victim.clone(),
        hit_pos: victim.get_entity().pos.load(),
        normal: Vector3::new(-1.0, 0.0, 0.0),
    };
    hit_target_or_deflect_self(shot, hit, server);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn archer_payload_survives_save_and_matches_effects_and_both_editions() -> Check {
    run(ARCHERS, |server, world| {
        for (kind, effect, duration, display) in [
            (&EntityType::STRAY, &StatusEffect::SLOWNESS, 600, 18),
            (&EntityType::BOGGED, &StatusEffect::POISON, 100, 26),
            (&EntityType::PARCHED, &StatusEffect::WEAKNESS, 600, 35),
        ] {
            let source = actor(world, kind, 4.5);
            let target = actor(world, &EntityType::PIG, 9.5);
            let mob = source.get_mob().ok_or("archer")?;
            mob.get_mob_entity().set_target(Some(target.clone()));
            ticking(mob, 21);
            let shots = arrows(world);
            assert_eq!(shots.len(), 1);
            let arrow = shots[0]
                .cast_any()
                .downcast_ref::<ArrowEntity>()
                .ok_or("arrow")?;
            assert!(arrow.owner.matches(source.get_entity()));
            assert_eq!(arrow.pickup, ArrowPickup::Disallowed);
            assert_eq!(
                arrow.get_weapon_item().ok_or("missing weapon")?.item.id,
                Item::BOW.id
            );
            check_views(arrow, effect, display);

            let mut saved = NbtCompound::new();
            arrow.write_custom_nbt(&mut saved);
            let restored = ArrowEntity::new(
                Entity::new(world.clone(), arrow.entity.pos.load(), &EntityType::ARROW),
                None,
            );
            restored.read_custom_nbt(&saved);
            check_views(&restored, effect, display);
            let saved_stack = restored
                .item_stack
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            assert_eq!(saved_stack.item.id, Item::ARROW.id);
            assert_eq!(
                crate::item::potion::PotionContents::read_potion_effects(&saved_stack),
                [(effect, duration, 0, false, true, true)]
            );
            std::mem::drop(saved_stack);
            // Fix only damage and velocity, so a random enchantment cannot kill the test animal.
            arrow.set_base_damage(1.0);
            arrow.entity.velocity.store(Vector3::new(1.0, 0.0, 0.0));
            let living = target.get_living_entity().ok_or("pig")?;
            let before = living.health.load();
            impact(arrow, &target, server);
            assert!(living.health.load() < before);
            assert!(arrow.entity.is_removed());
            let actual = living
                .get_effect(effect)
                .ok_or("missing special arrow effect")?;
            assert_eq!((actual.amplifier, actual.duration), (0, duration));
            for other in [
                &StatusEffect::WEAKNESS,
                &StatusEffect::POISON,
                &StatusEffect::SLOWNESS,
            ] {
                assert_eq!(living.has_effect(other), effect == other);
            }
            source.get_entity().remove();
            target.get_entity().remove();
        }
        Ok(())
    })
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn archer_effect_resistance_is_species_specific_and_normal_arrows_stay_plain() -> Check {
    run(ARCHERS, |server, world| {
        for (kind, effect, resisted) in [
            (&EntityType::PARCHED, &StatusEffect::WEAKNESS, true),
            (&EntityType::BOGGED, &StatusEffect::POISON, true),
            (&EntityType::STRAY, &StatusEffect::SLOWNESS, false),
        ] {
            let source = actor(world, kind, 4.5);
            let target = actor(world, kind, 9.5);
            let mob = source.get_mob().ok_or("archer")?;
            mob.get_mob_entity().set_target(Some(target.clone()));
            BowAttackGoal::shoot(mob, &target);
            let shots = arrows(world);
            assert_eq!(shots.len(), 1);
            let living = target.get_living_entity().ok_or("target")?;
            let before = living.health.load();
            impact(shots[0].as_ref(), &target, server);
            assert!(living.health.load() < before);
            assert_eq!(living.has_effect(effect), !resisted);
            source.get_entity().remove();
            target.get_entity().remove();
        }
        let source = actor(world, &EntityType::SKELETON, 4.5);
        let target = actor(world, &EntityType::PIG, 9.5);
        let mob = source.get_mob().ok_or("skeleton")?;
        mob.get_mob_entity().set_target(Some(target));
        ticking(mob, 21);
        let shots = arrows(world);
        assert_eq!(shots.len(), 1);
        let plain = shots[0].as_ref();
        assert_eq!(java_color(plain, JavaMinecraftVersion::V_26_4), None);
        assert!(plain.entity_bedrock_spawn_metadata().is_none());
        Ok(())
    })
    .await
}

struct ShotGate {
    shooter: Weak<dyn EntityBase>,
    mode: AtomicU8,
    launch: AtomicU8,
    shoot: AtomicU8,
    spawn: AtomicU8,
    hit: AtomicU8,
}

fn arm(actor: &dyn EntityBase, item: &'static Item) {
    if let Some(living) = actor.get_living_entity() {
        living
            .entity_equipment
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .put(&EquipmentSlot::MAIN_HAND, ItemStack::new(1, item));
    }
}

impl ShotGate {
    fn install(server: &Server, actor: &Arc<dyn EntityBase>) -> Arc<Self> {
        let gate = Arc::new(Self {
            shooter: Arc::downgrade(actor),
            mode: AtomicU8::new(0),
            launch: AtomicU8::new(0),
            shoot: AtomicU8::new(0),
            spawn: AtomicU8::new(0),
            hit: AtomicU8::new(0),
        });
        let manager = &server.plugin_manager;
        manager.register::<ProjectileLaunchEvent, _>(gate.clone(), EventPriority::Normal, true);
        manager.register::<EntityShootBowEvent, _>(gate.clone(), EventPriority::Normal, true);
        manager.register::<EntitySpawnEvent, _>(gate.clone(), EventPriority::Normal, true);
        manager.register::<ProjectileHitEvent, _>(gate.clone(), EventPriority::Normal, true);
        gate
    }

    fn counts(&self) -> [u8; 4] {
        [&self.launch, &self.shoot, &self.spawn, &self.hit].map(|count| count.load(Relaxed))
    }
}

impl EventHandler<ProjectileLaunchEvent> for ShotGate {
    fn handle_blocking<'a>(
        &'a self,
        _: &'a Arc<Server>,
        event: &'a mut ProjectileLaunchEvent,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            self.launch.fetch_add(1, Relaxed);
            event.cancelled = self.mode.load(Relaxed) == 1;
        })
    }
}

impl EventHandler<EntityShootBowEvent> for ShotGate {
    fn handle_blocking<'a>(
        &'a self,
        _: &'a Arc<Server>,
        event: &'a mut EntityShootBowEvent,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            self.shoot.fetch_add(1, Relaxed);
            event.cancelled = self.mode.load(Relaxed) == 2;
        })
    }
}

impl EventHandler<EntitySpawnEvent> for ShotGate {
    fn handle_blocking<'a>(
        &'a self,
        _: &'a Arc<Server>,
        event: &'a mut EntitySpawnEvent,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            if event.entity_type == EntityType::ARROW.id.to_string() {
                self.spawn.fetch_add(1, Relaxed);
                match self.mode.load(Relaxed) {
                    3 => event.cancelled = true,
                    5 => {
                        if let Some(source) = self.shooter.upgrade() {
                            arm(source.as_ref(), &Item::WOODEN_SWORD);
                        }
                    }
                    _ => (),
                }
            }
        })
    }
}

impl EventHandler<ProjectileHitEvent> for ShotGate {
    fn handle_blocking<'a>(
        &'a self,
        _: &'a Arc<Server>,
        event: &'a mut ProjectileHitEvent,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            self.hit.fetch_add(1, Relaxed);
            event.cancelled = self.mode.load(Relaxed) == 4;
        })
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn archer_callbacks_run_once_and_reject_late_weapon_changes_and_vetoes() -> Check {
    run("mob_stray,pigs", |server, world| {
        let source = actor(world, &EntityType::STRAY, 4.5);
        let target = actor(world, &EntityType::PIG, 9.5);
        let mob = source.get_mob().ok_or("stray")?;
        mob.get_mob_entity().set_target(Some(target.clone()));
        let gate = ShotGate::install(server, &source);
        for (mode, counts) in [
            (1, [1, 0, 0, 0]),
            (2, [2, 1, 0, 0]),
            (3, [3, 2, 1, 0]),
            (5, [4, 3, 2, 0]),
        ] {
            gate.mode.store(mode, Relaxed);
            BowAttackGoal::shoot(mob, &target);
            assert!(arrows(world).is_empty());
            assert_eq!(gate.counts(), counts);
        }

        assert!(!BowAttackGoal::is_holding_bow(mob));
        BowAttackGoal::shoot(mob, &target);
        assert_eq!(gate.counts(), [4, 3, 2, 0]);
        assert!(arrows(world).is_empty());
        arm(source.as_ref(), &Item::BOW);
        gate.mode.store(4, Relaxed);
        BowAttackGoal::shoot(mob, &target);
        let shots = arrows(world);
        assert_eq!(shots.len(), 1);
        let before = target.get_living_entity().ok_or("pig")?.health.load();
        let piercing = shots[0]
            .cast_any()
            .downcast_ref::<ArrowEntity>()
            .ok_or("arrow")?;
        piercing.set_pierce_level(1);
        impact(piercing, &target, server);
        assert_eq!(gate.counts(), [5, 4, 3, 1]);
        let living = target.get_living_entity().ok_or("pig")?;
        assert_eq!(living.health.load(), before);
        assert!(!living.has_effect(&StatusEffect::SLOWNESS));
        assert!(arrows(world).is_empty());
        Ok(())
    })
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn disabled_archer_does_not_start_projectile_callbacks() -> Check {
    run("pigs", |server, world| {
        let target = actor(world, &EntityType::PIG, 9.5);
        let source = from_type(
            &EntityType::STRAY,
            Vector3::new(4.5, 100.0, 6.5),
            world,
            Uuid::new_v4(),
        );
        assert!(!world.spawn_entity(source.clone()));
        world.add_entity_silent(source.clone());
        arm(source.as_ref(), &Item::BOW);
        let mob = source.get_mob().ok_or("stray")?;
        mob.get_mob_entity().set_target(Some(target.clone()));
        let gate = ShotGate::install(server, &source);
        BowAttackGoal::shoot(mob, &target);
        assert_eq!(gate.counts(), [0; 4]);
        assert!(arrows(world).is_empty());
        Ok(())
    })
    .await
}

fn wall(mob: &dyn Mob, world: &Arc<World>, block: &Block) {
    for y in 100..104 {
        world.set_block_state(
            &BlockPos::new(7, y, 6),
            block.default_state.id,
            BlockFlags::SKIP_BLOCK_ADDED_CALLBACK | BlockFlags::UPDATE_KNOWN_SHAPE,
        );
    }
    mob.get_mob_entity()
        .sensing
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .tick();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn archer_holds_draw_through_short_cover_and_resets_after_sixty_hidden_ticks() -> Check {
    run("mob_skeleton,pigs", |_, world| {
        let target = actor(world, &EntityType::PIG, 9.5);
        for hidden in [20, 61] {
            let source = actor(world, &EntityType::SKELETON, 4.5);
            let mob = source.get_mob().ok_or("skeleton")?;
            mob.get_mob_entity().set_target(Some(target.clone()));
            ticking(mob, 5);
            wall(mob, world, &Block::STONE);
            assert!(!mob.has_line_of_sight(target.get_entity()));
            ticking(mob, hidden);
            assert!(arrows(world).is_empty());
            wall(mob, world, &Block::AIR);
            assert!(mob.has_line_of_sight(target.get_entity()));
            if hidden > 60 {
                ticking(mob, 20);
                assert!(arrows(world).is_empty());
            }
            ticking(mob, 1);
            expect_one_arrow(world);
            source.get_entity().remove();
        }
        Ok(())
    })
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn explicit_archer_gear_survives_registration_and_targets_cannot_cross_worlds() -> Check {
    let directory = tempfile::tempdir()?;
    let other = crate::entity::ai::test_support::world(&directory);
    let result = run(ARCHERS, |server, world| {
        let source = from_type(
            &EntityType::PARCHED,
            Vector3::new(4.5, 100.0, 6.5),
            world,
            Uuid::new_v4(),
        );
        arm(source.as_ref(), &Item::WOODEN_SWORD);
        assert!(world.spawn_entity(source.clone()));
        let mob = source.get_mob().ok_or("parched")?;
        assert_eq!(
            BowAttackGoal::main_hand_item(mob).item.id,
            Item::WOODEN_SWORD.id
        );
        arm(source.as_ref(), &Item::BOW);
        let foreign = from_type(
            &EntityType::PIG,
            Vector3::new(6.5, 100.0, 6.5),
            &other,
            Uuid::new_v4(),
        );
        let local = actor(world, &EntityType::PIG, 6.5);
        let gate = ShotGate::install(server, &source);
        mob.get_mob_entity().set_target(Some(foreign.clone()));
        BowAttackGoal::shoot(mob, &foreign);
        mob.get_mob_entity().set_target(Some(local.clone()));
        source.get_entity().remove();
        BowAttackGoal::shoot(mob, &local);
        assert_eq!(gate.counts(), [0; 4]);
        assert!(arrows(world).is_empty());
        Ok(())
    })
    .await;
    other.level.shutdown().await;
    result
}
