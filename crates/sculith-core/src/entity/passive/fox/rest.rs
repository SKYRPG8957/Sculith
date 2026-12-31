//! Daytime shelter, rest and threats that wake a fox.
use std::sync::atomic::Ordering::Relaxed;

use rand::RngExt;
use sculith_data::entity::{EntityType, MobCategory};

use super::{FoxEntity, as_fox, is_thundering, is_untrusted_player};
use crate::entity::{
    EntityBase,
    ai::goal::{Controls, Goal, GoalReach, flee_sun::FleeSunGoal, to_goal_ticks},
    mob::Mob,
    player::Player,
};

const SHELTER_INTERVAL: i32 = to_goal_ticks(100);
const SLEEP_INTERVAL: i32 = to_goal_ticks(140);

pub(super) struct SeekShelter {
    path: FleeSunGoal,
    remaining: i32,
}

impl SeekShelter {
    pub(super) const fn new() -> Self {
        Self {
            path: FleeSunGoal::new(1.25),
            remaining: SHELTER_INTERVAL,
        }
    }
}

impl Goal for SeekShelter {
    fn can_start(&mut self, mob: &dyn Mob) -> bool {
        let Some(fox) = as_fox(mob) else { return false };
        if fox.is_sleeping() || fox.is_defending() || fox.mob_entity.get_target().is_some() {
            return false;
        }
        let entity = fox.get_entity();
        let world = entity.world.load();
        let storm = is_thundering(&world);
        if !storm && self.remaining > 0 {
            self.remaining -= 1;
            return false;
        }
        self.remaining = SHELTER_INTERVAL;
        let pos = entity.block_pos.load();
        (storm || (world.is_bright_outside() && !world.is_village(&pos)))
            && world.can_see_sky(&pos)
            && self.path.find_shelter(mob)
    }

    fn should_continue(&mut self, mob: &dyn Mob) -> bool {
        mob.get_mob_entity().get_target().is_none() && self.path.should_continue(mob)
    }

    fn start(&mut self, mob: &dyn Mob) {
        if let Some(fox) = as_fox(mob) {
            fox.clear_states();
        }
        self.path.start(mob);
    }

    fn tick_reach(&self, mob: &dyn Mob, running: bool) -> Option<GoalReach> {
        self.path.tick_reach(mob, running)
    }

    fn controls(&self) -> Controls {
        Controls::MOVE
    }
}

fn alertable(fox: &FoxEntity, other: &dyn EntityBase) -> bool {
    let entity = other.get_entity();
    let kind = entity.entity_type;
    if !entity.is_alive() || kind == &EntityType::FOX {
        return false;
    }
    if let Some(player) = other.cast_any().downcast_ref::<Player>() {
        return !player.is_sleeping() && is_untrusted_player(fox, other);
    }
    kind == &EntityType::CHICKEN
        || kind == &EntityType::RABBIT
        || kind.category == &MobCategory::MONSTER
        || other
            .get_mob()
            .is_some_and(|mob| mob.as_tamable().is_some() && !mob.is_tamed())
}

pub(super) fn disturbed(fox: &FoxEntity) -> bool {
    let entity = fox.get_entity();
    let area = entity.bounding_box.load().expand(12.0, 6.0, 12.0);
    entity
        .world
        .load()
        .get_all_at_box(&area)
        .iter()
        .any(|other| alertable(fox, other.as_ref()))
}

pub(super) struct Sleep {
    remaining: i32,
}

impl Sleep {
    pub(super) fn new() -> Self {
        Self {
            remaining: rand::random_range(0..SLEEP_INTERVAL),
        }
    }

    fn can_rest(fox: &FoxEntity) -> bool {
        if fox.is_defending()
            || fox.is_pouncing()
            || fox.is_faceplanted()
            || fox.mob_entity.get_target().is_some()
        {
            return false;
        }
        let entity = fox.get_entity();
        let world = entity.world.load();
        let head = entity.get_eye_pos().to_block_pos();
        world.is_bright_outside()
            && !is_thundering(&world)
            && !entity.touching_water.load(Relaxed)
            && !entity.is_in_powder_snow()
            && !world.can_see_sky(&head)
            && fox.get_walk_target_value(&entity.block_pos.load()) >= 0.0
            && !disturbed(fox)
    }
}

impl Goal for Sleep {
    fn can_start(&mut self, mob: &dyn Mob) -> bool {
        let Some(fox) = as_fox(mob) else { return false };
        if fox.is_sleeping() {
            return true;
        }
        if !mob.is_navigator_idle() {
            return false;
        }
        if self.remaining > 0 {
            self.remaining -= 1;
            return false;
        }
        if !Self::can_rest(fox) {
            self.remaining = to_goal_ticks(20);
            return false;
        }
        true
    }

    fn should_continue(&mut self, mob: &dyn Mob) -> bool {
        as_fox(mob).is_some_and(|fox| fox.is_sleeping() && Self::can_rest(fox))
    }

    fn start(&mut self, mob: &dyn Mob) {
        if let Some(fox) = as_fox(mob) {
            fox.set_sitting(false);
            fox.set_crouching(false);
            fox.set_interested(false);
            fox.set_sleeping(true);
            let steered = fox.mob_entity.steered();
            steered.navigator().stop();
            let pos = fox.get_entity().pos.load();
            steered
                .move_control()
                .set_wanted_position(pos.x, pos.y, pos.z, 0.0);
        }
    }

    fn stop(&mut self, mob: &dyn Mob) {
        self.remaining = mob.get_random().random_range(0..SLEEP_INTERVAL);
        if let Some(fox) = as_fox(mob) {
            fox.set_sleeping(false);
        }
    }

    fn controls(&self) -> Controls {
        Controls::MOVE | Controls::LOOK | Controls::JUMP
    }

    fn tick_reach(&self, _mob: &dyn Mob, _running: bool) -> Option<GoalReach> {
        Some(GoalReach {
            entities: 12.0,
            players: 12.0,
            ..GoalReach::default()
        })
    }
}

#[derive(Default)]
pub(super) struct Perch {
    looks: u8,
    remaining: i32,
    direction: (f64, f64),
}

impl Perch {
    fn turn(&mut self, mob: &dyn Mob) {
        let mut rng = mob.get_random();
        self.direction = rng.random_range(0.0..std::f64::consts::TAU).sin_cos();
        self.remaining = to_goal_ticks(rng.random_range(80..100));
    }

    fn quiet(fox: &FoxEntity) -> bool {
        !fox.is_sleeping()
            && !fox.is_defending()
            && !fox.is_pouncing()
            && !fox.is_crouching()
            && !fox.is_faceplanted()
            && fox.mob_entity.get_target().is_none()
            && fox
                .mob_entity
                .living_entity
                .get_last_hurt_by_mob()
                .is_none()
            && fox.is_navigator_idle()
            && !disturbed(fox)
    }
}

impl Goal for Perch {
    fn can_start(&mut self, mob: &dyn Mob) -> bool {
        mob.get_random().random_bool(0.02) && as_fox(mob).is_some_and(Self::quiet)
    }

    fn should_continue(&mut self, mob: &dyn Mob) -> bool {
        self.looks > 0 && as_fox(mob).is_some_and(|fox| fox.is_sitting() && Self::quiet(fox))
    }

    fn start(&mut self, mob: &dyn Mob) {
        self.looks = mob.get_random().random_range(2..=4);
        self.turn(mob);
        if let Some(fox) = as_fox(mob) {
            fox.set_sitting(true);
            fox.mob_entity.steered().navigator().stop();
        }
    }

    fn tick(&mut self, mob: &dyn Mob) {
        self.remaining -= 1;
        if self.remaining <= 0 {
            self.looks = self.looks.saturating_sub(1);
            self.turn(mob);
        }
        let eye = mob.get_entity().get_eye_pos();
        mob.get_mob_entity()
            .look_control
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .look_at(
                mob,
                eye.x + self.direction.0,
                eye.y,
                eye.z + self.direction.1,
            );
    }

    fn stop(&mut self, mob: &dyn Mob) {
        if let Some(fox) = as_fox(mob) {
            fox.set_sitting(false);
        }
    }

    fn controls(&self) -> Controls {
        Controls::MOVE | Controls::LOOK
    }

    fn tick_reach(&self, mob: &dyn Mob, _running: bool) -> Option<GoalReach> {
        Some(GoalReach {
            entities: 12.0,
            players: 12.0,
            links: mob
                .get_mob_entity()
                .living_entity
                .get_last_hurt_by_mob_id()
                .into_iter()
                .collect(),
            ..GoalReach::default()
        })
    }
}

pub(super) const fn village_stroll() -> crate::entity::ai::goal::wander_around::WanderAroundGoal {
    use crate::entity::ai::{goal::wander_around::WanderAroundGoal, util::land_random_pos};
    use sculith_world::poi::SectionPos;
    WanderAroundGoal::with_interval(1.0, 200).with_position(
        |mob| {
            let entity = mob.get_entity();
            let world = entity.world.load();
            if !world.is_dark_outside() || !world.is_close_to_village(&entity.block_pos.load(), 2) {
                return None;
            }
            land_random_pos::get_pos_weighted(mob, 10, 7, |pos| {
                -f64::from(world.sections_to_village(SectionPos::of(&pos)))
            })
        },
        0.0,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::entity::Entity;
    use crate::net::bedrock::play_input_session;
    use sculith_util::math::vector3::Vector3;

    #[tokio::test]
    async fn fox_is_wary_of_an_unfamiliar_standing_player() -> Result<(), Box<dyn std::error::Error>>
    {
        let folder = tempfile::tempdir()?;
        let (_server, world, player, _client) = play_input_session(&folder).await;
        let fox = FoxEntity::new(Entity::new(
            world.clone(),
            Vector3::new(1.5, 64.0, 1.5),
            &EntityType::FOX,
        ));
        assert!(alertable(&fox, player.as_ref()));
        player.get_entity().set_sneaking(true);
        assert!(!alertable(&fox, player.as_ref()));
        player.get_entity().set_sneaking(false);
        fox.add_trusted(player.get_entity().entity_uuid);
        assert!(!alertable(&fox, player.as_ref()));
        let mut perch = Perch::default();
        perch.start(&*fox);
        assert!(fox.is_sitting());
        perch.stop(&*fox);
        assert!(!fox.is_sitting());
        let mut sleep = Sleep::new();
        sleep.start(&*fox);
        assert!(fox.is_sleeping());
        fox.get_entity().touching_water.store(true, Relaxed);
        assert!(!sleep.should_continue(&*fox));
        sleep.stop(&*fox);
        assert!(!fox.is_sleeping());
        world.level.shutdown().await;
        Ok(())
    }
}
