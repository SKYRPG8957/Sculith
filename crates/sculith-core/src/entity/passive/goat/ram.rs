//! Straight runs use the normal movement controls. Only the approach is pathfound,
//! so a dodging target cannot steer a charge or make the goat turn around a wall.
use super::GoatEntity;
use crate::{
    enchantment::EnchantmentHelper,
    entity::{
        EntityBase,
        ageable::AgeableMob,
        ai::{
            brain::memory::types::RAM_COOLDOWN_TICKS,
            goal::{Controls, Goal},
            pathfinder::NavigatorGoal,
            target_match::{SearchArea, TargetMatch},
            target_predicate::TargetPredicate,
        },
        combat::knockback_after_resistance,
        mob::Mob,
    },
    item::items::goat_horn::GoatHornItem,
    plugin::api::events::entity::entity_target::TargetReason,
    world::World,
};
use rand::RngExt;
use sculith_data::{
    Block, BlockDirection,
    attributes::Attributes,
    damage::DamageType,
    effect::StatusEffect,
    entity::{EntityStatus, EntityType},
    item::Item,
    sound::Sound,
    tag::{self, Taggable},
};
use sculith_protocol::{
    bedrock::{
        client::set_actor_data::entity_data_flag,
        server::actor_event::{ActorEventID, SActorEvent},
    },
    codec::{var_int::VarInt, var_ulong::VarULong},
};
use sculith_util::math::{position::BlockPos, vector3::Vector3};
use std::sync::{Arc, PoisonError, Weak, atomic::Ordering::Relaxed};

const RANGE: f64 = 16.0;
const PREPARE: u8 = 20;
const HEAD_LOWERED: i64 = 1i64 << (entity_data_flag::RAM_ATTACK - 64);

fn walkable(world: &World, pos: BlockPos) -> bool {
    let clear = |at| {
        world.get_block_state_id_if_loaded(&at).is_some_and(|id| {
            !id.is_waterlogged()
                && ![
                    &Block::WATER,
                    &Block::LAVA,
                    &Block::POWDER_SNOW,
                    &Block::FIRE,
                    &Block::SOUL_FIRE,
                ]
                .contains(&id.to_block())
                && id.to_state().get_block_collision_shapes().next().is_none()
        })
    };
    world
        .get_block_state_id_if_loaded(&pos.down())
        .is_some_and(|id| id.is_side_solid(BlockDirection::Up))
        && clear(pos)
        && clear(pos.up())
}

/// Pick the closest of the four farthest walkable starts, as in `PrepareRamNearestTarget`.
fn start_of_run(world: &World, pos: Vector3<f64>, target: BlockPos) -> Option<BlockPos> {
    if !walkable(world, target) {
        return None;
    }
    [(1, 0), (-1, 0), (0, 1), (0, -1)]
        .into_iter()
        .filter_map(|(x, z)| {
            let mut start = None;
            for i in 1..=7 {
                let at = target.offset(Vector3::new(i * x, 0, i * z));
                if !walkable(world, at) {
                    break;
                }
                if i >= 4 {
                    start = Some(at);
                }
            }
            start.filter(|at| {
                world
                    .worldborder
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .contains_block(at.0.x, at.0.z)
            })
        })
        .min_by(|a, b| {
            pos.squared_distance_to_vec(&a.to_f64())
                .total_cmp(&pos.squared_distance_to_vec(&b.to_f64()))
        })
}

fn breaks_horn(world: &World, pos: &BlockPos) -> bool {
    world.get_block_state_id_if_loaded(pos).is_some_and(|id| {
        id.to_block()
            .has_tag(&tag::Block::MINECRAFT_SNAPS_GOAT_HORN)
    })
}

impl GoatEntity {
    pub(super) fn reset_ram_cooldown(&self, failed: bool) {
        let range = if self.is_screaming() {
            100..=300
        } else {
            600..=6000
        };
        let delay = if failed {
            *range.start()
        } else {
            self.get_random().random_range(range)
        };
        self.mob_entity
            .with_brain(self, |b| b.set(RAM_COOLDOWN_TICKS, delay));
    }

    fn ready(&self) -> bool {
        let entity = self.get_entity();
        self.mob_entity.living_entity.is_alive()
            && !self.mob_entity.is_no_ai()
            && !self.is_passenger()
            && !entity.has_passengers()
            && !entity.is_leashed()
            && self.mob_entity.love_ticks.load(Relaxed) == 0
            && entity.world.load().allows_entity(&EntityType::GOAT)
    }

    fn eligible(&self, world: &World, target: &dyn EntityBase) -> bool {
        let candidate = target.get_entity();
        let pos = candidate.block_pos.load();
        candidate.entity_type != &EntityType::GOAT
            && (candidate.entity_type != &EntityType::ARMOR_STAND
                || world.level_info.load().game_rules.mob_griefing)
            && TargetPredicate::create_attackable()
                .set_base_max_distance(RANGE)
                .test(world, Some(self), target)
            && world
                .worldborder
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .contains_block(pos.0.x, pos.0.z)
    }

    fn nearest(&self, distance: f64) -> Option<Arc<dyn EntityBase>> {
        let entity = self.get_entity();
        let world = entity.world.load();
        let area = SearchArea::from_feet(entity, distance, distance);
        TargetMatch::Any.find_nearest(&world, &area, |target| self.eligible(&world, target))
    }

    fn lower_head(&self, lower: bool) {
        let entity = self.get_entity();
        let old = if lower {
            entity.bedrock_flags_two.fetch_or(HEAD_LOWERED, Relaxed)
        } else {
            entity.bedrock_flags_two.fetch_and(!HEAD_LOWERED, Relaxed)
        };
        if (old & HEAD_LOWERED != 0) == lower {
            return;
        }
        entity.send_bedrock_flags_two();
        entity.world.load().send_entity_status(
            entity,
            if lower {
                EntityStatus::StartRam
            } else {
                EntityStatus::EndRam
            },
            ActorEventID::None,
        );
    }

    fn break_horn(&self, world: &Arc<World>, surface: BlockPos) -> bool {
        if self.is_baby()
            || world
                .server
                .upgrade()
                .is_some_and(|s| !s.content.item(&Item::GOAT_HORN))
        {
            return false;
        }
        let horn = match (self.has_left_horn(), self.has_right_horn()) {
            (false, false) => return false,
            (true, false) => &self.has_left_horn,
            (true, true) if self.get_random().random::<bool>() => &self.has_left_horn,
            _ => &self.has_right_horn,
        };
        let entity = self.get_entity();
        let here = entity.block_pos.load();
        let screaming = self.is_screaming();
        let item = GoatHornItem::from_goat(entity.entity_uuid, screaming);
        // Item and entity hooks can both cancel, move the goat or replace the wall.
        // Reserve exactly one horn only when the item is ready to enter this world.
        let dropped = world.try_drop_stack(&here, item, || {
            self.ready()
                && !self.is_baby()
                && entity.block_pos.load() == here
                && Arc::ptr_eq(&entity.world.load(), world)
                && self.is_screaming() == screaming
                && breaks_horn(world, &surface)
                && horn.compare_exchange(true, false, Relaxed, Relaxed).is_ok()
        });
        if dropped {
            self.publish_horns();
        }
        dropped
    }

    fn strike(&self, target: &dyn EntityBase, direction: Vector3<f64>) {
        let entity = self.get_entity();
        let world = entity.world.load_full();
        world.send_to_tracking_players_bedrock(
            entity,
            &SActorEvent {
                target_runtime_id: VarULong(entity.entity_id as u64),
                event_id: ActorEventID::StartAttacking,
                data: VarInt(0),
                fire_at_position: None,
            },
        );
        let living = &self.mob_entity.living_entity;
        let damage = living.get_attribute_value(&Attributes::ATTACK_DAMAGE) as f32;
        if !target.damage_with_context(
            target,
            damage,
            DamageType::MOB_ATTACK_NO_AGGRO,
            None,
            Some(entity),
            Some(entity),
        ) {
            return;
        }
        EnchantmentHelper::on_post_attack(self, target.get_entity(), &living.held_item(self));
        let Some(victim) = target.get_living_entity() else {
            return;
        };
        if !Arc::ptr_eq(&victim.entity.world.load(), &world) || victim.entity.is_removed() {
            return;
        }
        let effect = |kind| {
            living
                .get_effect(kind)
                .map_or(0.0, |e| f64::from(e.amplifier) + 1.0)
        };
        let speed = (f64::from(living.get_speed()) * 1.65).clamp(0.2, 3.0)
            + 0.25 * (effect(&StatusEffect::SPEED) - effect(&StatusEffect::SLOWNESS));
        let strength = speed * if self.is_baby() { 1.0 } else { 2.5 };
        let (x, z) = (-direction.x, -direction.z);
        if !target
            .get_mob()
            .is_some_and(|m| m.mob_knockback(strength, x, z, Some(entity), damage, false))
        {
            let resistance = victim.get_attribute_value(&Attributes::KNOCKBACK_RESISTANCE);
            victim.entity.apply_knockback(
                knockback_after_resistance(strength, resistance),
                x,
                z,
                Some(entity),
            );
        }
    }
}

#[derive(Clone, Copy, Default)]
enum Phase {
    #[default]
    Idle,
    Position {
        start: BlockPos,
        target: BlockPos,
        waiting: u8,
    },
    Charge {
        edge: Vector3<f64>,
        direction: Vector3<f64>,
    },
}

#[derive(Default)]
pub(super) struct RamGoal {
    phase: Phase,
    candidate: Option<Weak<dyn EntityBase>>,
    elapsed: u16,
    retry: u8,
}

impl RamGoal {
    fn finish(&mut self, goat: &GoatEntity) {
        if matches!(self.phase, Phase::Idle) {
            return;
        }
        goat.reset_ram_cooldown(matches!(self.phase, Phase::Position { .. }));
        self.phase = Phase::Idle;
        goat.mob_entity.steered().navigator().stop();
        goat.lower_head(false);
        goat.set_mob_target(None, TargetReason::ForgotTarget);
    }

    fn aim(&mut self, goat: &GoatEntity, at: &dyn EntityBase) -> bool {
        let entity = goat.get_entity();
        let world = entity.world.load();
        let target = at.get_entity().block_pos.load();
        if !goat.eligible(&world, at) {
            return false;
        }
        let Some(start) = start_of_run(&world, entity.pos.load(), target) else {
            return false;
        };
        self.phase = Phase::Position {
            start,
            target,
            waiting: 0,
        };
        true
    }

    fn position(&mut self, goat: &GoatEntity, start: BlockPos, target: BlockPos, waiting: u8) {
        let Some(victim) = goat.mob_entity.get_target() else {
            return self.finish(goat);
        };
        let entity = goat.get_entity();
        if !goat.eligible(&entity.world.load(), victim.as_ref()) {
            return self.finish(goat);
        }
        if victim.get_entity().block_pos.load() != target {
            goat.lower_head(false);
            goat.mob_entity.steered().navigator().stop();
            if !self.aim(goat, victim.as_ref()) {
                self.finish(goat);
            }
            return;
        }
        goat.mob_entity.look_at_entity(victim.as_ref(), 30.0, 30.0);
        if entity.block_pos.load() != start {
            if waiting > 0 {
                goat.lower_head(false);
                self.phase = Phase::Position {
                    start,
                    target,
                    waiting: 0,
                };
            }
            if self.elapsed % 10 == 1 {
                goat.mob_entity
                    .steered()
                    .navigator()
                    .set_progress(NavigatorGoal::new(entity.pos.load(), start.to_f64(), 1.25));
            }
            return;
        }
        if waiting == 0 {
            goat.mob_entity.steered().navigator().stop();
            goat.lower_head(true);
        }
        if waiting < PREPARE {
            self.phase = Phase::Position {
                start,
                target,
                waiting: waiting + 1,
            };
            return;
        }
        let direction = (target.to_f64() - start.to_f64()).normalize();
        let edge = target.to_f64() + direction * 0.5;
        self.phase = Phase::Charge { edge, direction };
        self.elapsed = 0;
        goat.play_entity_sound(
            if goat.is_screaming() {
                Sound::EntityGoatScreamingPrepareRam
            } else {
                Sound::EntityGoatPrepareRam
            },
            1.0,
            1.0,
        );
        self.charge(goat, edge, direction);
    }

    fn charge(&mut self, goat: &GoatEntity, edge: Vector3<f64>, direction: Vector3<f64>) {
        let entity = goat.get_entity();
        let world = entity.world.load_full();
        let here = entity.pos.load();
        let mut broken = false;
        // Check actual overlapping bodies before the two blocks in front of the
        // horns. The player can dodge, and another actor can intercept the charge.
        if let Some(victim) = goat.nearest(0.0) {
            goat.strike(victim.as_ref(), direction);
        } else {
            // The horn contacts the containing block. Rounding a centered run
            // would select the neighboring lane on the perpendicular axis.
            let front = BlockPos::floored_v(here + direction);
            if let Some(surface) = [front, front.up()]
                .into_iter()
                .find(|p| breaks_horn(&world, p))
            {
                broken = goat.break_horn(&world, surface);
            } else {
                let delta = edge - here;
                if delta.x * direction.x + delta.z * direction.z <= 0.35
                    || entity.horizontal_collision.load(Relaxed)
                    || self.elapsed >= 200
                {
                    return self.finish(goat);
                }
                goat.mob_entity
                    .steered()
                    .move_control()
                    .set_wanted_position(edge.x, edge.y, edge.z, 3.0);
                return;
            }
        }
        goat.play_entity_sound(
            if goat.is_screaming() {
                Sound::EntityGoatScreamingRamImpact
            } else {
                Sound::EntityGoatRamImpact
            },
            1.0,
            1.0,
        );
        if broken {
            goat.play_entity_sound(Sound::EntityGoatHornBreak, 1.0, 1.0);
        }
        self.finish(goat);
    }
}

impl Goal for RamGoal {
    fn controls(&self) -> Controls {
        Controls::MOVE | Controls::LOOK
    }
    fn should_run_every_tick(&self) -> bool {
        true
    }
    fn can_start(&mut self, mob: &dyn Mob) -> bool {
        let Some(goat) = mob.cast_any().downcast_ref::<GoatEntity>() else {
            return false;
        };
        if self.retry > 0 {
            self.retry -= 1;
            return false;
        }
        if !goat.mob_entity.with_brain(goat, |brain| {
            brain.get(RAM_COOLDOWN_TICKS).is_none_or(|v| *v <= 0)
        }) || !goat.ready()
            || !goat.get_entity().on_ground.load(Relaxed)
        {
            return false;
        }
        let candidate = goat.mob_entity.get_target().or_else(|| goat.nearest(RANGE));
        let Some(target) = candidate else {
            self.retry = 10;
            return false;
        };
        self.candidate = Some(Arc::downgrade(&target));
        true
    }
    fn start(&mut self, mob: &dyn Mob) {
        let Some(goat) = mob.cast_any().downcast_ref::<GoatEntity>() else {
            return;
        };
        let Some(target) = self.candidate.take().and_then(|c| c.upgrade()) else {
            return;
        };
        let reason = if target.get_player().is_some() {
            TargetReason::ClosestPlayer
        } else {
            TargetReason::ClosestEntity
        };
        self.elapsed = 0;
        if !goat.set_mob_target(Some(target), reason) {
            goat.reset_ram_cooldown(true);
            return;
        }
        if !goat
            .mob_entity
            .get_target()
            .is_some_and(|v| self.aim(goat, v.as_ref()))
        {
            goat.reset_ram_cooldown(true);
            goat.set_mob_target(None, TargetReason::ForgotTarget);
        }
    }
    fn should_continue(&mut self, _mob: &dyn Mob) -> bool {
        !matches!(self.phase, Phase::Idle)
    }
    fn stop(&mut self, mob: &dyn Mob) {
        if let Some(goat) = mob.cast_any().downcast_ref::<GoatEntity>() {
            self.finish(goat);
        }
    }
    fn tick(&mut self, mob: &dyn Mob) {
        let Some(goat) = mob.cast_any().downcast_ref::<GoatEntity>() else {
            return;
        };
        if !goat.ready() {
            return self.finish(goat);
        }
        self.elapsed += 1;
        match self.phase {
            Phase::Idle => {}
            Phase::Position { .. } if self.elapsed > 160 => self.finish(goat),
            Phase::Position {
                start,
                target,
                waiting,
            } => self.position(goat, start, target, waiting),
            Phase::Charge { edge, direction } => self.charge(goat, edge, direction),
        }
    }
}
