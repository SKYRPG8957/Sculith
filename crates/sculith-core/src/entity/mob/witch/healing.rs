use crate::{
    entity::{
        Entity, EntityBase,
        ai::goal::{Controls, Goal, to_goal_ticks},
        mob::{Mob, raider::Raider},
    },
    plugin::api::events::entity::entity_target::TargetReason,
    world::{World, raid::RaidStatus},
};
use sculith_data::{attributes::Attributes, entity::EntityType, item::Item, potion::Potion};
use std::sync::{Arc, Weak, atomic::Ordering::Relaxed};

fn follow_range(mob: &dyn Mob) -> f64 {
    // The visual ray is capped at 128 even for a custom follow range.
    mob.get_mob_entity()
        .living_entity
        .get_attribute_value(&Attributes::FOLLOW_RANGE)
        .clamp(0.0, 128.0)
}

pub(super) fn live(world: &Arc<World>, entity: &Entity) -> bool {
    Arc::ptr_eq(world, &entity.world.load())
        && entity.is_alive()
        && world
            .get_entity_by_id(entity.entity_id)
            .is_some_and(|current| std::ptr::eq(current.get_entity(), entity))
}

fn same_raid(world: &World, witch: &dyn Raider, patient: &dyn Raider) -> bool {
    let Some(id) = witch.get_raider_data().raid_id.load() else {
        return false;
    };
    if patient.get_raider_data().raid_id.load() != Some(id) {
        return false;
    }
    // RaidId and Wave may come from a different world or an edited save.
    // No entity, ray or plugin calls while consulting the active roster.
    let members =
        [witch, patient].map(|member| (member.get_wave(), member.get_entity().entity_uuid));
    let Ok(raids) = world.raids.try_lock() else {
        return false;
    };
    raids.get(id).is_some_and(|raid| {
        raid.is_active()
            && raid.is_started()
            && raid.status == RaidStatus::Ongoing
            && members.iter().all(|(wave, id)| {
                raid.group_raider_map
                    .get(wave)
                    .is_some_and(|group| group.contains(id))
            })
    })
}

pub(super) fn potion(mob: &dyn Mob, target: &dyn EntityBase) -> Option<&'static Potion> {
    let witch = mob.as_raider()?;
    let patient = target.get_mob()?.as_raider()?;
    let entity = target.get_entity();
    let living = target.get_living_entity()?;
    let health = living.health.load();
    let source = mob.get_entity();
    let world = source.world.load_full();
    let range = follow_range(mob);
    if entity.entity_type == &EntityType::WITCH
        || health >= living.get_max_health()
        || !source.is_alive()
        || !mob.can_attack(target)
        || source
            .pos
            .load()
            .squared_distance_to_vec(&entity.pos.load())
            > range * range
        || !live(&world, entity)
        || !same_raid(&world, witch, patient)
        || !source.has_line_of_sight(entity)
    {
        return None;
    }
    Some(if health <= 4.0 {
        &Potion::HEALING
    } else {
        &Potion::REGENERATION
    })
}

#[derive(Default)]
pub(super) struct HealRaiderGoal {
    patient: Option<Weak<dyn EntityBase>>,
    previous: Option<Weak<dyn EntityBase>>,
    next_check: i32,
}

impl Goal for HealRaiderGoal {
    fn controls(&self) -> Controls {
        Controls::TARGET
    }

    fn can_start(&mut self, mob: &dyn Mob) -> bool {
        let witch = mob.get_entity();
        let now = witch.tick_count.load(Relaxed);
        if now < self.next_check || !mob.as_raider().is_some_and(Raider::has_active_raid) {
            return false;
        }
        // The vanilla 1-in-2 check runs on alternate ticks. Bound failed searches
        // to one local query per four ticks even in a crowded village.
        self.next_check = now.saturating_add(4);
        let world = witch.world.load_full();
        if !live(&world, witch)
            || !world.server.upgrade().is_some_and(|server| {
                server.content.entity(&EntityType::SPLASH_POTION)
                    && server.content.item(&Item::SPLASH_POTION)
            })
        {
            return false;
        }
        let range = follow_range(mob);
        let area = witch.bounding_box.load().expand(range, 4.0, range);
        let pos = witch.pos.load();
        self.patient = world
            .get_entities_at_box(&area)
            .into_iter()
            .filter(|candidate| potion(mob, candidate.as_ref()).is_some())
            .min_by(|a, b| {
                let distance = |actor: &dyn EntityBase| {
                    actor.get_entity().pos.load().squared_distance_to_vec(&pos)
                };
                distance(a.as_ref())
                    .total_cmp(&distance(b.as_ref()))
                    .then_with(|| a.get_entity().entity_id.cmp(&b.get_entity().entity_id))
            })
            .map(|actor| Arc::downgrade(&actor));
        if self.patient.is_none() {
            return false;
        }
        self.previous = mob
            .get_mob_entity()
            .get_target()
            .as_ref()
            .map(Arc::downgrade);
        true
    }

    fn start(&mut self, mob: &dyn Mob) {
        let previous = self.previous.take().and_then(|target| target.upgrade());
        let patient = self.patient.take().and_then(|target| target.upgrade());
        if !patient.is_some_and(|target| {
            potion(mob, target.as_ref()).is_some()
                && mob.set_mob_target(Some(target), TargetReason::ClosestEntity)
        }) {
            // A lower-priority hunt already stopped before this callback. A veto
            // must not discard its player, or overwrite a plugin-selected target.
            if let Some(player) = previous
                && player.get_player().is_some()
                && mob.get_mob_entity().get_target().is_none()
                && mob.can_attack(player.as_ref())
                && live(&mob.get_entity().world.load_full(), player.get_entity())
                && mob.get_entity().has_line_of_sight(player.get_entity())
            {
                mob.set_mob_target(Some(player), TargetReason::ClosestPlayer);
            }
            return;
        }
        // The event may redirect to an enemy, move the player or end the raid.
        if let Some(current) = mob.get_mob_entity().get_target() {
            if potion(mob, current.as_ref()).is_some() {
                self.patient = Some(Arc::downgrade(&current));
                self.next_check = mob
                    .get_entity()
                    .tick_count
                    .load(Relaxed)
                    .saturating_add(to_goal_ticks(200));
            } else if current.get_mob().and_then(Mob::as_raider).is_some() {
                mob.set_mob_target(None, TargetReason::ForgotTarget);
            }
        }
    }

    fn should_continue(&mut self, mob: &dyn Mob) -> bool {
        let Some(patient) = self.patient.as_ref().and_then(Weak::upgrade) else {
            return false;
        };
        if let Some(current) = mob.get_mob_entity().get_target() {
            return Arc::ptr_eq(&current, &patient) && potion(mob, current.as_ref()).is_some();
        }
        // The shot releases the patient immediately. Keep normal player acquisition
        // off for the remaining healing cooldown. Revenge still has priority 1.
        mob.get_entity().tick_count.load(Relaxed) < self.next_check
            && mob.as_raider().is_some_and(Raider::has_active_raid)
    }

    fn stop(&mut self, mob: &dyn Mob) {
        if let Some(patient) = self.patient.take().and_then(|target| target.upgrade())
            && mob
                .get_mob_entity()
                .get_target()
                .is_some_and(|current| Arc::ptr_eq(&current, &patient))
        {
            mob.set_mob_target(None, TargetReason::ForgotTarget);
        }
    }
}
