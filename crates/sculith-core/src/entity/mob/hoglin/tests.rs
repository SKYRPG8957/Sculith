use super::HoglinEntity;
use crate::{
    entity::{
        Entity, EntityBase,
        ageable::{AgeableMob, BABY_START_AGE},
        ai::goal::{Goal, breed::BreedGoal, goal_selector::GoalSelector},
        mob::{Mob, zoglin::ZoglinEntity},
        player::Player,
    },
    net::bedrock::mixed_content_session,
    plugin::{
        BoxFuture, EventHandler, EventPriority,
        api::events::entity::{
            entity_breed::EntityBreedEvent, entity_enter_love_mode::EntityEnterLoveModeEvent,
            entity_spawn::EntitySpawnEvent, entity_transform::EntityTransformEvent,
        },
    },
    server::Server,
    world::World,
};
use sculith_data::{
    attributes::Attributes,
    entity::EntityType,
    item::Item,
    item_stack::ItemStack,
    statistic::{CustomStatistic, StatisticCategory},
};
use sculith_nbt::compound::NbtCompound;
use sculith_util::{GameMode, Hand, math::vector3::Vector3};
use std::sync::{
    Arc, Weak,
    atomic::{AtomicBool, Ordering::Relaxed},
};

type Check = Result<(), Box<dyn std::error::Error>>;

async fn run(
    modules: &str,
    check: impl FnOnce(&Arc<Server>, &Arc<World>, &[Arc<Player>; 2]) -> Check,
) -> Check {
    let directory = tempfile::tempdir()?;
    crate::content::install_for_test(&directory)?;
    let (server, world, players, client) = mixed_content_session(&directory, modules).await;
    for player in &players {
        player.gamemode.store(GameMode::Survival);
        player.inventory.set_selected_slot(3);
    }
    let result = check(&server, &world, &players);
    world.players.store(Arc::default());
    players[1].client.java().ok_or("no Java client")?.close();
    client.close().await;
    world.level.shutdown().await;
    result
}

fn hoglin(world: &Arc<World>, x: f64) -> Arc<HoglinEntity> {
    HoglinEntity::new(Entity::new(
        world.clone(),
        Vector3::new(x, 100.0, 10.5),
        &EntityType::HOGLIN,
    ))
}

fn pair(world: &Arc<World>) -> [Arc<HoglinEntity>; 2] {
    let parents = [hoglin(world, 10.75), hoglin(world, 11.5)];
    for parent in &parents {
        assert!(world.spawn_entity(parent.clone()));
    }
    parents
}

fn live(world: &World, kind: &EntityType) -> Vec<Arc<dyn EntityBase>> {
    world
        .entities
        .load()
        .iter()
        .filter(|actor| actor.get_entity().entity_type == kind && actor.get_entity().is_alive())
        .cloned()
        .collect()
}

fn bred(player: &Player) -> i32 {
    player
        .stats
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(
            StatisticCategory::Custom,
            CustomStatistic::AnimalsBred as i32,
        )
}

fn save(actor: &dyn EntityBase) -> NbtCompound {
    let mut nbt = NbtCompound::new();
    actor.write_custom_nbt(&mut nbt);
    nbt
}

// The Java packet handler falls back to the main hand for older interactions.
fn use_hand(target: &dyn EntityBase, player: &Arc<Player>, hand: Hand) {
    let mut stack = player.inventory.get_stack_in_hand(hand);
    if target
        .interact_with_hand(player, &mut stack, hand)
        .is_some()
    {
        player.inventory.set_stack_in_hand(hand, stack);
    } else {
        stack = player.inventory.held_item();
        target.interact(player, &mut stack);
        player.inventory.set_held_item(stack);
    }
}

fn fungi(count: u8) -> ItemStack {
    ItemStack::new(count, &Item::CRIMSON_FUNGUS)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hoglins_breed_once_with_crimson_fungus_and_reload_both_timers() -> Check {
    run("mob_hoglin", |_, world, [bedrock, java]| {
        let [first, second] = pair(world);
        assert!(first.remove_when_far_away(256.0));
        bedrock
            .inventory
            .set_held_item(ItemStack::new(2, &Item::WARPED_FUNGUS));
        use_hand(first.as_ref(), bedrock, Hand::Right);
        assert!(!first.is_in_love());
        assert_eq!(bedrock.inventory.held_item().item_count, 2);

        bedrock.inventory.set_held_item(fungi(2));
        use_hand(first.as_ref(), bedrock, Hand::Right);
        use_hand(first.as_ref(), bedrock, Hand::Right);
        assert_eq!(bedrock.inventory.held_item().item_count, 1);
        let saved = save(first.as_ref());
        assert_eq!(saved.get_bool("PersistenceRequired"), Some(true));
        assert_eq!(saved.get_int("InLove"), Some(600));
        assert_eq!(saved.get_uuid("LoveCause"), Some(bedrock.gameprofile.id));
        first.reset_love();
        first.read_custom_nbt(&saved);
        assert!(first.is_in_love());

        java.gamemode.store(GameMode::Creative);
        java.inventory.set_stack_in_hand(Hand::Left, fungi(3));
        use_hand(second.as_ref(), java, Hand::Left);
        assert!(second.is_in_love());
        assert_eq!(java.inventory.get_stack_in_hand(Hand::Left).item_count, 3);
        let selector = &first.mob_entity.goals_selector;
        GoalSelector::tick(selector, first.as_ref());
        assert!(selector.is_running::<BreedGoal>());
        for _ in 1..BreedGoal::new(0.6).get_tick_count(60) {
            GoalSelector::tick(selector, first.as_ref());
        }
        assert_eq!(bred(bedrock), 1);
        assert_eq!(bred(java), 0);
        assert!(!live(world, &EntityType::EXPERIENCE_ORB).is_empty());
        let actors = live(world, &EntityType::HOGLIN);
        assert_eq!(actors.len(), 3);
        let baby = actors
            .iter()
            .find(|actor| actor.get_entity().age.load(Relaxed) < 0)
            .ok_or("missing hoglin calf")?;
        let child = save(baby.as_ref());
        assert_eq!(child.get_int("Age"), Some(BABY_START_AGE));
        assert_eq!(child.get_bool("PersistenceRequired"), Some(true));
        assert_eq!(child.get_int("InLove"), Some(0));

        for parent in [first, second] {
            let cooldown = save(parent.as_ref());
            assert_eq!(cooldown.get_int("Age"), Some(6000));
            assert_eq!(cooldown.get_int("InLove"), Some(0));
            parent.read_custom_nbt(&cooldown);
            use_hand(parent.as_ref(), bedrock, Hand::Right);
            assert_eq!(bedrock.inventory.held_item().item_count, 1);
            assert!(!parent.is_breeding_ready());
            parent.ageable_ai_step();
            assert_eq!(parent.get_age(), 5999);
        }
        Ok(())
    })
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hoglin_growth_obeys_age_lock_and_only_consumes_the_selected_hand() -> Check {
    run("mob_hoglin", |_, world, [_, java]| {
        let calf = hoglin(world, 11.0);
        calf.set_age(-4000);
        assert!(world.spawn_entity(calf.clone()));
        java.inventory.set_held_item(fungi(4));
        java.inventory
            .set_stack_in_hand(Hand::Left, ItemStack::new(1, &Item::STONE));
        use_hand(calf.as_ref(), java, Hand::Left);
        assert_eq!(calf.get_age(), -4000);
        java.inventory.set_stack_in_hand(Hand::Left, fungi(2));
        calf.set_age_locked(true);
        use_hand(calf.as_ref(), java, Hand::Left);
        assert_eq!(calf.get_age(), -4000);
        assert_eq!(java.inventory.get_stack_in_hand(Hand::Left).item_count, 2);
        calf.set_age_locked(false);
        use_hand(calf.as_ref(), java, Hand::Left);
        assert_eq!(java.inventory.held_item().item_count, 4);
        assert_eq!(java.inventory.get_stack_in_hand(Hand::Left).item_count, 1);
        assert_eq!(calf.get_age(), -3600);
        assert!(!calf.is_in_love());
        let loaded = hoglin(world, 11.0);
        loaded.read_custom_nbt(&save(calf.as_ref()));
        assert!(loaded.is_baby());
        assert_eq!(loaded.get_age(), -3600);
        assert!(loaded.mob_entity.persistence_required.load(Relaxed));
        loaded.set_age(-1);
        loaded.ageable_ai_step();
        assert!(!loaded.is_baby());
        assert!(
            (loaded
                .mob_entity
                .living_entity
                .get_attribute_base(&Attributes::ATTACK_DAMAGE)
                - 6.0)
                .abs()
                < f64::EPSILON
        );
        Ok(())
    })
    .await
}

struct LoveHook {
    player: Weak<Player>,
    replace: AtomicBool,
}

impl EventHandler<EntityEnterLoveModeEvent> for LoveHook {
    fn handle_blocking<'a>(
        &'a self,
        _: &'a Arc<Server>,
        event: &'a mut EntityEnterLoveModeEvent,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            if self.replace.load(Relaxed) {
                if let Some(player) = self.player.upgrade() {
                    player
                        .inventory
                        .set_stack_in_hand(Hand::Left, ItemStack::new(3, &Item::EMERALD));
                }
            } else {
                event.cancelled = true;
            }
        })
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hoglin_love_hook_cannot_consume_a_replacement_or_start_cancelled_love() -> Check {
    run("mob_hoglin", |server, world, [_, java]| {
        let parent = hoglin(world, 11.0);
        assert!(world.spawn_entity(parent.clone()));
        let hook = Arc::new(LoveHook {
            player: Arc::downgrade(java),
            replace: AtomicBool::new(false),
        });
        server
            .plugin_manager
            .register::<EntityEnterLoveModeEvent, _>(hook.clone(), EventPriority::Normal, true);
        java.inventory.set_stack_in_hand(Hand::Left, fungi(2));
        use_hand(parent.as_ref(), java, Hand::Left);
        assert!(!parent.is_in_love());
        assert_eq!(java.inventory.get_stack_in_hand(Hand::Left).item_count, 2);

        hook.replace.store(true, Relaxed);
        use_hand(parent.as_ref(), java, Hand::Left);
        let now = java.inventory.get_stack_in_hand(Hand::Left);
        assert_eq!(now.item.id, Item::EMERALD.id);
        assert_eq!(now.item_count, 3);
        assert!(!parent.is_in_love());
        assert!(!parent.mob_entity.persistence_required.load(Relaxed));
        Ok(())
    })
    .await
}

struct VetoBreeding;

impl EventHandler<EntityBreedEvent> for VetoBreeding {
    fn handle_blocking<'a>(
        &'a self,
        _: &'a Arc<Server>,
        event: &'a mut EntityBreedEvent,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            event.cancelled = true;
        })
    }
}

struct VetoFirstTransform(AtomicBool);

impl EventHandler<EntityTransformEvent> for VetoFirstTransform {
    fn handle_blocking<'a>(
        &'a self,
        _: &'a Arc<Server>,
        event: &'a mut EntityTransformEvent,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            event.cancelled = self.0.swap(false, Relaxed);
        })
    }
}

enum SpawnHook {
    CancelOnce(Arc<AtomicBool>),
    RemoveParent(Weak<HoglinEntity>),
}

impl EventHandler<EntitySpawnEvent> for SpawnHook {
    fn handle_blocking<'a>(
        &'a self,
        _: &'a Arc<Server>,
        event: &'a mut EntitySpawnEvent,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            if event.entity_type == EntityType::HOGLIN.id.to_string()
                || event.entity_type == EntityType::ZOGLIN.id.to_string()
            {
                match self {
                    Self::CancelOnce(veto) => event.cancelled = veto.swap(false, Relaxed),
                    Self::RemoveParent(parent) => {
                        if let Some(mate) = parent.upgrade() {
                            mate.get_entity().remove();
                        }
                    }
                }
            }
        })
    }
}

fn veto_next_spawn(server: &Server) -> Arc<AtomicBool> {
    let armed = Arc::new(AtomicBool::new(true));
    server.plugin_manager.register::<EntitySpawnEvent, _>(
        Arc::new(SpawnHook::CancelOnce(armed.clone())),
        EventPriority::Normal,
        true,
    );
    armed
}

fn try_pair(first: &HoglinEntity, second: &HoglinEntity, player: &Player) {
    for actor in [first, second] {
        actor
            .mob_entity
            .set_love_ticks(600, Some(player.gameprofile.id));
    }
    BreedGoal::breed(first, second, None);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancelled_hoglin_spawn_and_breed_grant_no_baby_experience_or_stat() -> Check {
    run("mob_hoglin", |server, world, [bedrock, _]| {
        let [first, second] = pair(world);
        let armed = veto_next_spawn(server);
        try_pair(&first, &second, bedrock);
        assert!(!armed.load(Relaxed));
        assert_eq!(bred(bedrock), 0);
        assert_eq!(live(world, &EntityType::HOGLIN).len(), 2);
        assert!(live(world, &EntityType::EXPERIENCE_ORB).is_empty());

        for actor in [&first, &second] {
            assert_eq!(save(actor.as_ref()).get_int("Age"), Some(6000));
            actor.set_breeding_cooldown(0);
        }
        server.plugin_manager.register::<EntityBreedEvent, _>(
            Arc::new(VetoBreeding),
            EventPriority::Normal,
            true,
        );
        try_pair(&first, &second, bedrock);
        assert_eq!(bred(bedrock), 0);
        assert_eq!(live(world, &EntityType::HOGLIN).len(), 2);
        assert!(live(world, &EntityType::EXPERIENCE_ORB).is_empty());
        for actor in [first, second] {
            assert!(!actor.is_in_love());
            assert_eq!(save(actor.as_ref()).get_int("Age"), Some(6000));
        }
        Ok(())
    })
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hoglin_child_spawn_rechecks_both_parents_after_plugins() -> Check {
    run("mob_hoglin", |server, world, [bedrock, _]| {
        let [first, second] = pair(world);
        server.plugin_manager.register::<EntitySpawnEvent, _>(
            Arc::new(SpawnHook::RemoveParent(Arc::downgrade(&second))),
            EventPriority::Normal,
            true,
        );
        try_pair(&first, &second, bedrock);
        assert!(!second.get_entity().is_alive());
        assert_eq!(live(world, &EntityType::HOGLIN).len(), 1);
        assert_eq!(bred(bedrock), 0);
        assert!(live(world, &EntityType::EXPERIENCE_ORB).is_empty());
        Ok(())
    })
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hoglin_zombification_retries_a_veto_without_loss_and_preserves_baby_state() -> Check {
    run("mob_hoglin", |server, world, [bedrock, _]| {
        let original = hoglin(world, 11.0);
        original.set_age(-4000);
        original.set_immune_to_zombification(true);
        original.time_in_overworld.store(300, Relaxed);
        original.mob_tick(original.as_ref());
        assert_eq!(original.time_in_overworld.load(Relaxed), 0);
        original.set_immune_to_zombification(false);
        original.time_in_overworld.store(299, Relaxed);
        let calf = hoglin(world, 11.0);
        calf.read_custom_nbt(&save(original.as_ref()));
        assert!(world.spawn_entity(calf.clone()));
        bedrock.inventory.set_held_item(fungi(2));
        use_hand(calf.as_ref(), bedrock, Hand::Right);
        calf.mob_tick(calf.as_ref());
        assert_eq!(calf.time_in_overworld.load(Relaxed), 300);
        let transform = Arc::new(VetoFirstTransform(AtomicBool::new(true)));
        server.plugin_manager.register::<EntityTransformEvent, _>(
            transform.clone(),
            EventPriority::Normal,
            true,
        );
        let armed = veto_next_spawn(server);
        calf.mob_tick(calf.as_ref());
        assert!(!transform.0.load(Relaxed));
        assert!(armed.load(Relaxed));
        assert!(calf.get_entity().is_alive());
        calf.mob_tick(calf.as_ref());
        assert!(!armed.load(Relaxed));
        assert!(calf.get_entity().is_alive());
        assert!(live(world, &EntityType::ZOGLIN).is_empty());
        calf.mob_tick(calf.as_ref());
        calf.mob_tick(calf.as_ref());
        assert!(!calf.get_entity().is_alive());
        assert!(live(world, &EntityType::HOGLIN).is_empty());
        let result = live(world, &EntityType::ZOGLIN);
        assert_eq!(result.len(), 1);
        let undead = result[0]
            .cast_any()
            .downcast_ref::<ZoglinEntity>()
            .ok_or("missing zoglin")?;
        assert!(undead.is_baby());
        assert!(undead.as_animal().is_none());
        assert!(undead.mob_entity.persistence_required.load(Relaxed));
        use_hand(undead, bedrock, Hand::Right);
        assert!(!undead.is_in_love());
        assert_eq!(bedrock.inventory.held_item().item_count, 1);
        Ok(())
    })
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hoglin_goal_cannot_finish_with_a_zombified_partner() -> Check {
    run("mob_hoglin", |_, world, [bedrock, _]| {
        let [first, second] = pair(world);
        for actor in [&first, &second] {
            actor
                .mob_entity
                .set_love_ticks(600, Some(bedrock.gameprofile.id));
        }
        let mut goal = BreedGoal::new(0.6);
        assert!(goal.can_start(first.as_ref()));
        goal.start(first.as_ref());
        for _ in 1..goal.get_tick_count(60) {
            goal.tick(first.as_ref());
        }
        second.time_in_overworld.store(300, Relaxed);
        second.mob_tick(second.as_ref());
        assert_eq!(live(world, &EntityType::ZOGLIN).len(), 1);
        assert!(!goal.should_continue(first.as_ref()));
        // An already scheduled goal tick may race the conversion.
        goal.tick(first.as_ref());
        assert_eq!(live(world, &EntityType::HOGLIN).len(), 1);
        assert!(live(world, &EntityType::EXPERIENCE_ORB).is_empty());
        assert_eq!(bred(bedrock), 0);
        Ok(())
    })
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn disabled_hoglin_content_keeps_fungus_and_cannot_replace_a_saved_actor() -> Check {
    run("pigs", |_, world, [bedrock, _]| {
        let old = hoglin(world, 11.0);
        assert!(!world.spawn_entity(old.clone()));
        world.add_entity_silent(old.clone());
        bedrock.inventory.set_held_item(fungi(2));
        use_hand(old.as_ref(), bedrock, Hand::Right);
        assert_eq!(bedrock.inventory.held_item().item_count, 2);
        assert!(!old.is_in_love());
        old.time_in_overworld.store(300, Relaxed);
        old.mob_tick(old.as_ref());
        assert!(old.get_entity().is_alive());
        assert!(live(world, &EntityType::ZOGLIN).is_empty());
        Ok(())
    })
    .await
}
