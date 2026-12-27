//! A beam belongs to a single target. Stopping a goal (including its off
//! ticks) must clear the client-side beam before the next one can charge.
use std::sync::{Arc, PoisonError};

use sculith_data::{
    attributes::Attributes, damage::DamageType, entity::EntityStatus, tracked_data::guardian,
};
use sculith_protocol::bedrock::{
    client::set_actor_data::{MetadataValue, entity_data_key},
    server::actor_event::ActorEventID,
};
use sculith_util::{Difficulty, atomic_cell::AtomicCell};

use crate::entity::{
    Entity, EntityBase,
    ai::goal::{Controls, Goal},
    mob::{Mob, MobEntity, MobMetadata, metadata::JavaMetadataEntry},
};
use crate::plugin::api::events::entity::entity_target::TargetReason;

const WARMUP: u8 = 10;

/// Shared with spawn serialization so a viewer joining mid-charge sees the
/// same target as the players who received the original update.
#[derive(Clone, Default)]
pub(in crate::entity::mob) struct Beam(Arc<AtomicCell<Targets>>);

// BDS sends the actor's unique ID when the guardian locks on, then event
// 28 at the end of the warmup. Java starts drawing at that second step.
// Sculith assigns the actor ID as its Bedrock unique ID, including players.
#[derive(Clone, Copy, PartialEq, Eq, Default)]
struct Targets {
    bedrock: i32,
    java: i32,
}
impl Targets {
    fn metadata(self) -> MobMetadata {
        MobMetadata::new()
            .with_java_entry(JavaMetadataEntry::VarInt(
                guardian::DATA_ID_ATTACK_TARGET,
                self.java,
            ))
            .with_bedrock_data(
                entity_data_key::TARGET,
                MetadataValue::Int64(i64::from(self.bedrock)),
            )
    }
}
impl Beam {
    pub(in crate::entity::mob) fn register(&self, owner: &MobEntity, elder: bool) {
        owner.goals_selector.add_goal(
            2,
            Box::new(BeamAttack {
                beam: self.clone(),
                elder,
                locked: None,
                ticks: 0,
            }),
        );
    }

    pub(in crate::entity::mob) fn spawn(&self, owner: &MobEntity) -> MobMetadata {
        if owner.is_no_ai() {
            return Targets::default().metadata().no_ai(true);
        }
        self.0.load().metadata()
    }
    fn set(&self, owner: &Entity, next: Targets) {
        let old = self.0.swap(next);
        if old == next {
            return;
        }
        let mut data = MobMetadata::new();
        if old.bedrock != next.bedrock {
            data = data.with_bedrock_data(
                entity_data_key::TARGET,
                MetadataValue::Int64(i64::from(next.bedrock)),
            );
        }
        if old.java != next.java {
            data = data.with_java_entry(JavaMetadataEntry::VarInt(
                guardian::DATA_ID_ATTACK_TARGET,
                next.java,
            ));
        }
        data.send_to_viewers(owner);
    }
}

struct BeamAttack {
    beam: Beam,
    elder: bool,
    locked: Option<i32>,
    ticks: u8,
}

impl BeamAttack {
    fn eligible(&self, mob: &dyn Mob) -> Option<Arc<dyn EntityBase>> {
        let actor = mob.get_mob_entity();
        if actor.is_no_ai() || !actor.living_entity.is_alive() {
            return None;
        }
        let target = actor.get_target()?;
        let victim = target.get_entity();
        if !target.get_living_entity()?.is_alive() || !mob.can_attack(target.as_ref()) {
            return None;
        }
        let range = actor
            .living_entity
            .get_attribute_value(&Attributes::FOLLOW_RANGE);
        let squared = mob
            .get_entity()
            .pos
            .load()
            .squared_distance_to_vec(&victim.pos.load());
        if (!self.elder && squared <= 9.0)
            || squared > range * range
            || !mob.has_line_of_sight(victim)
        {
            return None;
        }
        Some(target)
    }

    fn clear(&mut self, mob: &dyn Mob) {
        self.ticks = 0;
        self.locked = None;
        self.beam.set(mob.get_entity(), Targets::default());
    }

    fn finish(&mut self, mob: &dyn Mob) {
        let previous = self.locked;
        self.clear(mob);
        // Packet or damage hooks can select a different victim.
        if let Some(current) = mob.get_mob_entity().get_target()
            && Some(current.get_entity().entity_id) == previous
        {
            mob.set_mob_target(None, TargetReason::ForgotTarget);
        }
    }

    fn strike(&self, mob: &dyn Mob, target: &dyn EntityBase) {
        let hard = mob.get_entity().world.load().level_info.load().difficulty == Difficulty::Hard;
        let magic = 1.0 + if hard { 2.0 } else { 0.0 } + if self.elder { 2.0 } else { 0.0 };
        target.damage_with_context(
            target,
            magic,
            DamageType::INDIRECT_MAGIC,
            None,
            Some(mob),
            Some(mob),
        );
        // Keep the two damage sources separate. Damage cooldowns, armor and
        // plugin cancellations are resolved by the regular combat pipeline.
        if self
            .eligible(mob)
            .is_some_and(|now| now.get_entity().entity_id == target.get_entity().entity_id)
        {
            mob.do_hurt_target(target);
        }
    }
}

impl Goal for BeamAttack {
    fn can_start(&mut self, mob: &dyn Mob) -> bool {
        self.eligible(mob).is_some()
    }

    fn should_continue(&mut self, mob: &dyn Mob) -> bool {
        self.locked.is_some()
            && self
                .eligible(mob)
                .is_some_and(|target| self.locked == Some(target.get_entity().entity_id))
    }

    fn start(&mut self, mob: &dyn Mob) {
        self.ticks = 0;
        self.locked = mob
            .get_mob_entity()
            .get_target()
            .map(|target| target.get_entity().entity_id);
    }

    fn stop(&mut self, mob: &dyn Mob) {
        self.finish(mob);
    }

    fn should_run_every_tick(&self) -> bool {
        true
    }

    fn tick(&mut self, mob: &dyn Mob) {
        // The selector reevaluates goals every other tick. Visibility, world
        // and game mode must still be checked on the actual impact tick.
        let Some(target) = self.eligible(mob) else {
            self.finish(mob);
            return;
        };
        let id = target.get_entity().entity_id;
        if self.locked != Some(id) {
            self.clear(mob);
            return;
        }
        let actor = mob.get_mob_entity();
        actor.steered().navigator().stop();
        actor
            .look_control
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .look_at_entity_with_range(&target, 90.0, 90.0);
        self.ticks += 1;
        let entity = mob.get_entity();
        if self.ticks == 1 {
            self.beam.set(
                entity,
                Targets {
                    bedrock: id,
                    java: 0,
                },
            );
        } else if self.ticks == WARMUP {
            self.beam.set(
                entity,
                Targets {
                    bedrock: id,
                    java: id,
                },
            );
            if !entity.is_silent() {
                entity.world.load().send_entity_status(
                    entity,
                    EntityStatus::GuardianAttackSound,
                    ActorEventID::GuardianAttackSound,
                );
            }
        } else if self.ticks >= WARMUP + if self.elder { 60 } else { 80 } {
            self.strike(mob, target.as_ref());
            self.finish(mob);
        }
    }

    fn controls(&self) -> Controls {
        Controls::MOVE | Controls::LOOK
    }
}
