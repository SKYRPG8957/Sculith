use super::{WardenEntity, senses::ANGRY};
use crate::{
    entity::{
        EntityBase,
        ai::{
            goal::{Controls, Goal},
            pathfinder::NavigatorGoal,
        },
        mob::Mob,
    },
    plugin::api::events::entity::entity_target::TargetReason,
};
use sculith_data::{
    attributes::Attributes,
    damage::DamageType,
    entity::{EntityPose, EntityStatus},
    sound::Sound,
};
use sculith_protocol::bedrock::server::ActorEventID;
use sculith_util::math::vector3::Vector3;
use std::sync::{Arc, PoisonError, atomic::Ordering::Relaxed};
use uuid::Uuid;

const SNIFF_TICKS: i32 = 84;
const ROAR_TICKS: i32 = 84;
const BOOM_TICKS: i32 = 60;
const FIRE_TICK: i32 = 34;

#[derive(Copy, Clone, Default, PartialEq, Eq)]
pub(super) enum Action {
    #[default]
    Idle,
    Sniff,
    Roar(Uuid),
    Boom(Uuid),
}

// The selector arbitrates with ambient goals. Perception and combat run on every server AI step,
// independently of the alternating selector tick.
pub(super) struct ListenAndFight;

impl Goal for ListenAndFight {
    fn can_start(&mut self, mob: &dyn Mob) -> bool {
        let Some(warden) = mob.cast_any().downcast_ref::<WardenEntity>() else {
            return false;
        };
        let senses = warden.senses();
        senses.action != Action::Idle
            || senses.disturbance.is_some()
            || warden.mob_entity.is_attacking()
    }

    fn controls(&self) -> Controls {
        Controls::LOOK | Controls::MOVE
    }
}

impl WardenEntity {
    fn begin(&self, action: Action) {
        let entity = self.get_entity();
        {
            let mut senses = self.senses();
            senses.action = action;
            senses.started = entity.tick_count.load(Relaxed);
        };
        if matches!(action, Action::Sniff | Action::Roar(_)) {
            self.mob_entity.steered().navigator().stop();
        }
        let pose = match action {
            Action::Sniff => EntityPose::Sniffing,
            Action::Roar(_) => EntityPose::Roaring,
            _ => EntityPose::Standing,
        };
        if entity.pose.load() != pose {
            entity.set_pose(pose);
        }
        let charging = matches!(self.senses().action, Action::Boom(_));
        super::sync_animation(entity, charging);
    }

    fn face(&self, actor: &Arc<dyn EntityBase>) {
        self.mob_entity
            .look_control
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .look_at_entity_with_range(actor, 30.0, 30.0);
    }

    fn walk(&self, pos: Vector3<f64>, speed: f64) {
        let here = self.get_entity().pos.load();
        self.mob_entity
            .steered()
            .navigator()
            .set_progress(NavigatorGoal::new(here, pos, speed));
    }

    fn nearby_scent(&self) -> Option<Arc<dyn EntityBase>> {
        let entity = self.get_entity();
        let bounds = entity.bounding_box.load().expand_all(24.0);
        let here = entity.pos.load();
        entity
            .world
            .load()
            .get_all_at_box(&bounds)
            .into_iter()
            .filter_map(|actor| {
                let d = here.squared_distance_to_vec(&actor.get_entity().pos.load());
                (d <= 24.0 * 24.0 && self.valid_suspect(actor.as_ref())).then_some((actor, d))
            })
            .min_by(|a, b| {
                a.0.get_player()
                    .is_none()
                    .cmp(&b.0.get_player().is_none())
                    .then_with(|| a.1.total_cmp(&b.1))
            })
            .map(|(actor, _)| actor)
    }

    fn within(&self, actor: &dyn EntityBase, horizontal: f64) -> bool {
        let diff = self.get_entity().pos.load() - actor.get_entity().pos.load();
        diff.horizontal_length_squared() < horizontal * horizontal && diff.y.abs() < 20.0
    }

    fn finish_sniff(&self) {
        self.begin(Action::Idle);
        let Some(actor) = self.nearby_scent() else {
            return;
        };
        if self.within(actor.as_ref(), 6.0) {
            self.increase_anger(actor.as_ref(), 35, true);
        }
        if self.senses().disturbance.is_none() {
            self.investigate(actor.get_entity().pos.load());
        }
    }

    fn target(&self, actor: Arc<dyn EntityBase>, reason: TargetReason) {
        if !self.set_mob_target(Some(actor), reason) {
            return;
        }
        let Some(target) = self.mob_entity.get_target() else {
            return;
        };
        if !self.valid_suspect(target.as_ref()) {
            return;
        }
        self.begin(Action::Idle);
        self.mob_entity.set_attacking(true);
        let mut senses = self.senses();
        senses.disturbance = None;
        senses.boom_cooldown = 200;
    }

    pub(super) fn retaliate(
        &self,
        source: Option<&dyn EntityBase>,
        cause: Option<&dyn EntityBase>,
    ) {
        let Some(attacker) = cause.or(source) else {
            return;
        };
        if !self.increase_anger(attacker, 100, false) || self.mob_entity.get_target().is_some() {
            return;
        }
        let entity = attacker.get_entity();
        if (source.is_none_or(|direct| direct.get_entity().entity_uuid == entity.entity_uuid)
            || self
                .get_entity()
                .pos
                .load()
                .squared_distance_to_vec(&entity.pos.load())
                < 25.0)
            && let Some(target) = self.resolve(entity.entity_uuid)
        {
            self.target(target, TargetReason::TargetAttackedEntity);
        }
    }

    pub(super) fn tick_behavior(&self) {
        if !self.alert() {
            return;
        }
        let entity = self.get_entity();
        let tick = entity.tick_count.load(Relaxed);
        if tick.wrapping_add(entity.entity_id) % 120 == 0 {
            Self::apply_darkness_around(&entity.world.load_full(), entity.pos.load(), 20.0);
        }
        self.tick_senses(tick);
        let (action, age) = {
            let state = self.senses();
            (state.action, tick.wrapping_sub(state.started))
        };
        if let Some(target) = self.mob_entity.get_target() {
            let id = target.get_entity().entity_uuid;
            if self.senses().anger(id) >= ANGRY
                && self
                    .resolve(id)
                    .is_some_and(|current| Arc::ptr_eq(&current, &target))
            {
                self.fight(&target, action, age, tick);
                return;
            }
            self.set_mob_target(None, TargetReason::ForgotTarget);
        }
        if self.mob_entity.is_attacking() {
            self.mob_entity.set_attacking(false);
            self.mob_entity.steered().navigator().stop();
        }
        match action {
            Action::Boom(_) => {
                self.begin(Action::Idle);
            }
            Action::Roar(id) => {
                let Some(actor) = self
                    .resolve(id)
                    .filter(|_| self.senses().anger(id) >= ANGRY)
                else {
                    self.begin(Action::Idle);
                    return;
                };
                self.face(&actor);
                if age == 25 {
                    self.warden_sound(Sound::EntityWardenRoar, 3.0);
                }
                if age >= ROAR_TICKS {
                    self.begin(Action::Idle);
                    self.target(actor, TargetReason::Angry);
                }
                return;
            }
            Action::Idle | Action::Sniff => {}
        }

        if let Some(actor) = self.angriest() {
            self.begin(Action::Roar(actor.get_entity().entity_uuid));
            self.face(&actor);
            self.increase_anger(actor.as_ref(), 20, false);
            return;
        }
        if action == Action::Sniff {
            if age >= SNIFF_TICKS {
                self.finish_sniff();
            }
            return;
        }
        let (disturbance, ready) = {
            let state = self.senses();
            (state.disturbance, state.sniff_cooldown == 0)
        };
        if let Some((pos, left)) = disturbance {
            self.mob_entity
                .look_control
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .look_at_with_range(pos.x, pos.y, pos.z, 30.0, 30.0);
            if left % 10 == 0 {
                self.walk(pos, 0.7);
            }
        } else if ready && tick % 20 == 0 && self.nearby_scent().is_some() {
            self.senses().sniff_cooldown = rand::random_range(100..=200);
            self.begin(Action::Sniff);
            self.warden_sound(Sound::EntityWardenSniff, 5.0);
        }
    }

    fn fight(&self, target: &Arc<dyn EntityBase>, action: Action, age: i32, tick: i32) {
        self.face(target);
        let entity = target.get_entity();
        let melee = self.is_in_attack_range(target.as_ref()) && self.has_line_of_sight(entity);
        if !melee && tick % 10 == 0 {
            self.walk(entity.pos.load(), 1.2);
        }
        if let Action::Boom(id) = action {
            if id != entity.entity_uuid || age >= BOOM_TICKS {
                self.begin(Action::Idle);
                self.senses().boom_cooldown = 40;
            } else if age == FIRE_TICK && self.within(target.as_ref(), 15.0) {
                self.fire_boom(target.as_ref());
            }
            return;
        }
        if self.senses().boom_cooldown == 0 && self.within(target.as_ref(), 15.0) {
            self.begin(Action::Boom(entity.entity_uuid));
            self.get_entity().world.load().send_entity_status(
                self.get_entity(),
                EntityStatus::SonicCharge,
                ActorEventID::None,
            );
            self.warden_sound(Sound::EntityWardenSonicCharge, 3.0);
        } else if melee && self.senses().melee_cooldown == 0 {
            {
                let mut senses = self.senses();
                senses.melee_cooldown = 18;
                senses.boom_cooldown = 40;
            };
            self.mob_entity.living_entity.swing_hand();
            self.warden_sound(Sound::EntityWardenAttackImpact, 10.0);
            if self.do_hurt_target(target.as_ref()) {
                self.on_attack(target.as_ref());
            }
        }
    }

    fn fire_boom(&self, target: &dyn EntityBase) {
        let entity = self.get_entity();
        let start = entity.pos.load() + Vector3::new(0.0, 1.6, 0.0);
        let delta = target.get_eye_pos() - start;
        let direction = delta.normalize();
        self.sonic_beam(start, direction, delta.length());
        self.warden_sound(Sound::EntityWardenSonicBoom, 3.0);
        if target.damage_with_context(
            target,
            10.0,
            DamageType::SONIC_BOOM,
            None,
            Some(self),
            Some(self),
        ) && let Some(living) = target.get_living_entity()
        {
            let scale = 1.0 - living.get_attribute_value(&Attributes::KNOCKBACK_RESISTANCE);
            living.entity.push_by(
                Vector3::new(direction.x * 2.5, direction.y * 0.5, direction.z * 2.5) * scale,
            );
        }
    }
}
