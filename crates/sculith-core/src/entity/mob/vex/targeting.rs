use super::VexEntity;
use crate::entity::{
    EntityBase,
    ai::goal::{Controls, Goal},
    mob::Mob,
};
use crate::plugin::api::events::entity::entity_target::TargetReason;
use sculith_data::attributes::Attributes;
use std::sync::{Arc, Weak};

type Actor = Arc<dyn EntityBase>;

pub(super) fn present(mob: &dyn Mob, target: &Actor) -> bool {
    let entity = target.get_entity();
    let world = mob.get_entity().world.load_full();
    Arc::ptr_eq(&world, &entity.world.load())
        && mob.can_attack(target.as_ref())
        && world
            .get_entity_by_id(entity.entity_id)
            .is_some_and(|current| Arc::ptr_eq(&current, target))
}

fn inherited(mob: &dyn Mob) -> Option<Actor> {
    let owner = mob.cast_any().downcast_ref::<VexEntity>()?.summoner()?;
    let target = owner.get_mob()?.get_mob_entity().get_target()?;
    let range = mob
        .get_mob_entity()
        .living_entity
        .get_attribute_value(&Attributes::FOLLOW_RANGE);
    // A vex can follow its summoner's target through walls. Its own player hunt still checks sight.
    (mob.get_entity()
        .pos
        .load()
        .squared_distance_to_vec(&target.get_entity().pos.load())
        <= range * range
        && present(mob, &target))
    .then_some(target)
}

#[derive(Default)]
pub(super) struct CopyOwnerTarget {
    requested: Option<Weak<dyn EntityBase>>,
    selected: Option<Weak<dyn EntityBase>>,
    previous: Option<Weak<dyn EntityBase>>,
}

impl CopyOwnerTarget {
    fn unchanged(&self, mob: &dyn Mob) -> bool {
        self.requested
            .as_ref()
            .and_then(Weak::upgrade)
            .is_some_and(|expected| {
                inherited(mob).is_some_and(|target| Arc::ptr_eq(&target, &expected))
            })
    }
}

impl Goal for CopyOwnerTarget {
    fn controls(&self) -> Controls {
        Controls::TARGET
    }

    fn can_start(&mut self, mob: &dyn Mob) -> bool {
        let Some(target) = inherited(mob) else {
            return false;
        };
        self.requested = Some(Arc::downgrade(&target));
        self.previous = mob
            .get_mob_entity()
            .get_target()
            .as_ref()
            .map(Arc::downgrade);
        true
    }

    fn start(&mut self, mob: &dyn Mob) {
        let previous = self.previous.take().and_then(|target| target.upgrade());
        let body = mob.get_mob_entity();
        if !self.unchanged(mob)
            || !mob.set_mob_target(
                self.requested.as_ref().and_then(Weak::upgrade),
                TargetReason::OwnerAttackedTarget,
            )
        {
            // The selector may already have stopped a lower priority player hunt.
            if let Some(player) = previous
                && player.get_player().is_some()
                && body.get_target().is_none()
                && present(mob, &player)
                && mob.has_line_of_sight(player.get_entity())
            {
                mob.set_mob_target(Some(player), TargetReason::ClosestPlayer);
            }
            return;
        }
        if let Some(actual) = body.get_target() {
            // Keep a plugin's redirect while the original request remains valid.
            if self.unchanged(mob) && present(mob, &actual) {
                self.selected = Some(Arc::downgrade(&actual));
            } else {
                mob.set_mob_target(None, TargetReason::ForgotTarget);
            }
        }
    }

    fn should_continue(&mut self, mob: &dyn Mob) -> bool {
        self.selected
            .as_ref()
            .and_then(Weak::upgrade)
            .is_some_and(|selected| {
                mob.get_mob_entity()
                    .get_target()
                    .is_some_and(|current| Arc::ptr_eq(&current, &selected))
                    && self.unchanged(mob)
                    && present(mob, &selected)
            })
    }

    fn stop(&mut self, mob: &dyn Mob) {
        self.requested = None;
        if let Some(selected) = self.selected.take().and_then(|target| target.upgrade())
            && mob
                .get_mob_entity()
                .get_target()
                .is_some_and(|current| Arc::ptr_eq(&current, &selected))
        {
            mob.set_mob_target(None, TargetReason::ForgotTarget);
        }
    }
}
