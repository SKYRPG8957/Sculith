use super::{Controls, Goal};
use crate::entity::EntityBase;
use crate::entity::ai::pathfinder::NavigatorGoal;
use crate::entity::mob::Mob;
use std::sync::{Arc, Weak};

pub struct OcelotAttackGoal {
    goal_control: Controls,
    target: Option<Weak<dyn EntityBase>>,
    attack_time: i32,
}

impl Default for OcelotAttackGoal {
    fn default() -> Self {
        Self::new()
    }
}

impl OcelotAttackGoal {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            goal_control: Controls::MOVE.union(Controls::LOOK),
            target: None,
            attack_time: 0,
        }
    }

    fn shares_world(mob: &dyn Mob, target: &dyn EntityBase) -> bool {
        Arc::ptr_eq(
            &mob.get_entity().world.load(),
            &target.get_entity().world.load(),
        )
    }
}

impl Goal for OcelotAttackGoal {
    fn can_start(&mut self, mob: &dyn Mob) -> bool {
        let target = mob.get_mob_entity().get_target();
        let Some(target) = target else {
            return false;
        };

        if !target.get_entity().is_alive() {
            return false;
        }

        self.target = Some(Arc::downgrade(&target));
        true
    }

    fn should_continue(&mut self, mob: &dyn Mob) -> bool {
        let Some(target) = self.target.as_ref().and_then(Weak::upgrade) else {
            return false;
        };

        if !target.get_entity().is_alive() || !Self::shares_world(mob, target.as_ref()) {
            return false;
        }

        let mob_pos = mob.get_entity().pos.load();
        let target_pos = target.get_entity().pos.load();
        let dist_sq = mob_pos.squared_distance_to_vec(&target_pos);

        if dist_sq > 225.0 {
            return false;
        }

        let is_idle = mob.is_navigator_idle();

        !is_idle || mob.get_mob_entity().get_target().is_some()
    }

    fn stop(&mut self, mob: &dyn Mob) {
        // A light tick can stop pursuit before the selector releases its controls.
        if self.target.take().is_none() {
            return;
        }
        let steered = mob.get_mob_entity().steered();
        let mut navigator = steered.navigator();
        navigator.stop();
    }

    fn should_run_every_tick(&self) -> bool {
        true
    }

    fn tick(&mut self, mob: &dyn Mob) {
        let Some(target) = self.target.as_ref().and_then(Weak::upgrade) else {
            return;
        };
        if !Self::shares_world(mob, target.as_ref()) {
            self.stop(mob);
            return;
        }

        let mob_entity = mob.get_mob_entity();
        mob_entity
            .look_control
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .look_at_entity_with_range(&target, 30.0, 30.0);

        let bb_width = mob.get_entity().entity_dimension.load().width;
        let melee_radius_sq = (bb_width * 2.0) * (bb_width * 2.0);
        let mob_pos = mob.get_entity().pos.load();
        let target_pos = target.get_entity().pos.load();
        let dist_sq = mob_pos.squared_distance_to_vec(&target_pos);

        let speed_modifier = if dist_sq > f64::from(melee_radius_sq) && dist_sq < 16.0 {
            1.33
        } else if dist_sq < 225.0 {
            0.6
        } else {
            0.8
        };

        // Plugins can stop the mob while it attacks, so its navigator is not kept locked.
        mob_entity
            .steered()
            .navigator()
            .set_progress(NavigatorGoal::new(mob_pos, target_pos, speed_modifier));

        self.attack_time = (self.attack_time - 1).max(0);
        if dist_sq <= f64::from(melee_radius_sq) && self.attack_time <= 0 {
            self.attack_time = 20;
            mob.get_mob_entity().living_entity.swing_hand();
            let damaged = mob
                .get_mob_entity()
                .try_attack(mob.get_entity(), target.as_ref());
            if damaged {
                mob.on_attack(target.as_ref());
            }
        }
    }

    fn controls(&self) -> Controls {
        self.goal_control
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering::Relaxed},
    };

    use sculith_data::dimension::Dimension;
    use sculith_data::entity::EntityType;
    use sculith_util::math::vector3::Vector3;

    use super::OcelotAttackGoal;
    use crate::entity::EntityBase;
    use crate::entity::ai::{goal::goal_selector::GoalSelector, pathfinder::NavigatorGoal};
    use crate::entity::r#type::from_type;
    use crate::net::bedrock::play_input_session;
    use crate::plugin::{
        BoxFuture, EventHandler, EventPriority,
        api::events::entity::entity_damage::EntityDamageEvent,
    };
    use crate::server::Server;

    struct StopHunter {
        hunter: Arc<dyn EntityBase>,
        stopped: Arc<AtomicBool>,
    }

    impl EventHandler<EntityDamageEvent> for StopHunter {
        fn handle_blocking<'a>(
            &'a self,
            _server: &'a Arc<Server>,
            _event: &'a mut EntityDamageEvent,
        ) -> BoxFuture<'a, ()> {
            Box::pin(async {
                // A plugin would wait for the lock.
                if let Some(mob) = self.hunter.get_mob()
                    && let Ok(mut navigator) = mob.get_mob_entity().navigator.try_lock()
                {
                    navigator.stop();
                    self.stopped.store(true, Relaxed);
                }
            })
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_plugin_can_stop_a_cat_while_it_attacks() -> Result<(), Box<dyn std::error::Error>> {
        let folder = tempfile::tempdir()?;
        let (server, world, _, client) = play_input_session(&folder).await;
        let pos = Vector3::new(2.5, 64.0, 2.5);
        let near = pos + Vector3::new(0.5, 0.0, 0.0);
        let cat = from_type(&EntityType::CAT, pos, &world, uuid::Uuid::new_v4());
        let rabbit = from_type(&EntityType::RABBIT, near, &world, uuid::Uuid::new_v4());
        let stopped = Arc::new(AtomicBool::new(false));
        let plugin = Arc::new(StopHunter {
            hunter: cat.clone(),
            stopped: stopped.clone(),
        });
        let manager = &server.plugin_manager;
        manager.register(plugin, EventPriority::Normal, true);

        let mob = cat.get_mob().ok_or("a cat is a mob")?;
        mob.get_mob_entity().set_target(Some(rabbit.clone()));
        let selector = GoalSelector::default();
        selector.add_goal(0, Box::new(OcelotAttackGoal::new()));
        GoalSelector::tick(&selector, mob);
        assert!(stopped.load(Relaxed));
        assert!(mob.is_navigator_idle());

        world.players.store(Arc::default());
        client.close().await;
        world.level.shutdown().await;
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn feline_pursuit_stops_when_prey_moves_to_another_world()
    -> Result<(), Box<dyn std::error::Error>> {
        let folder = tempfile::tempdir()?;
        let (server, source, _, client) = play_input_session(&folder).await;
        let destination = server.try_create_world("arena".into(), Dimension::OVERWORLD)?;
        assert_eq!(source.dimension, destination.dimension);
        assert_ne!(source.uuid, destination.uuid);

        let origin = Vector3::new(2.5, 64.0, 2.5);
        let near = origin + Vector3::new(0.5, 0.0, 0.0);
        for (hunter_type, prey_type, run_light_tick_first) in [
            (&EntityType::OCELOT, &EntityType::CHICKEN, true),
            (&EntityType::CAT, &EntityType::RABBIT, false),
        ] {
            let hunter = from_type(hunter_type, origin, &source, uuid::Uuid::new_v4());
            let prey = from_type(
                prey_type,
                origin + Vector3::new(3.0, 0.0, 0.0),
                &source,
                uuid::Uuid::new_v4(),
            );
            let mob = hunter.get_mob().ok_or("the hunter should be a mob")?;
            let health = &prey
                .get_living_entity()
                .ok_or("the prey should be alive")?
                .health;
            let original_health = health.load();
            mob.get_mob_entity().set_target(Some(prey.clone()));
            let selector = GoalSelector::default();
            selector.add_goal(0, Box::new(OcelotAttackGoal::new()));
            GoalSelector::tick(&selector, mob);
            assert!(selector.is_running::<OcelotAttackGoal>());
            assert!(!mob.is_navigator_idle());
            assert_eq!(health.load(), original_health);

            prey.get_entity().set_world(destination.clone());
            prey.get_entity().set_pos(near);
            if run_light_tick_first {
                GoalSelector::tick_goals(&selector, mob, false);
                assert!(mob.is_navigator_idle());
                assert!(selector.is_running::<OcelotAttackGoal>());
                mob.get_mob_entity()
                    .steered()
                    .navigator()
                    .set_progress(NavigatorGoal::new(
                        origin,
                        origin + Vector3::new(0.0, 0.0, 4.0),
                        0.8,
                    ));
            }
            GoalSelector::tick(&selector, mob);
            assert!(!selector.is_running::<OcelotAttackGoal>());
            assert_eq!(mob.is_navigator_idle(), !run_light_tick_first);
            assert_eq!(health.load(), original_health);

            prey.get_entity().set_world(source.clone());
            mob.get_mob_entity().set_target(Some(prey.clone()));
            GoalSelector::tick(&selector, mob);
            assert!(selector.is_running::<OcelotAttackGoal>());
            assert!(health.load() < original_health);
        }

        source.players.store(Arc::default());
        client.close().await;
        destination.level.shutdown().await;
        source.level.shutdown().await;
        Ok(())
    }
}
