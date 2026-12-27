use std::sync::{
    Arc, Mutex,
    atomic::{AtomicI32, Ordering},
};

use sculith_data::BlockState;
use sculith_data::{
    damage::DamageType, effect::StatusEffect, entity::EntityPose, potion::Effect, sound::Sound,
};
use sculith_nbt::compound::NbtCompound;
use sculith_util::math::{boundingbox::BoundingBox, position::BlockPos};
use sculith_util::{GameMode, math::vector3::Vector3};

use crate::entity::{
    Entity, EntityBase,
    ai::goal::{
        Controls, Goal, look_around::RandomLookAroundGoal, swim::SwimGoal,
        wander_around::WanderAroundGoal,
    },
    mob::{Mob, MobEntity},
};
use crate::world::{World, game_event::GameEventListener};

mod behavior;
mod presentation;
mod senses;
use senses::Senses;

const EMERGE_DURATION: i32 = 134;
const DARKNESS_DISPLAY_LIMIT: i32 = 200;
const DARKNESS_DURATION: i32 = 260;

pub struct WardenEntity {
    pub mob_entity: MobEntity,
    senses: Mutex<Senses>,
    emerge_ticks: Arc<AtomicI32>,
}

// Pose metadata alone does not select the Bedrock Warden animations. Change only
// its phase bits, including for viewers who begin tracking halfway through a phase.
fn sync_animation(entity: &Entity, charging: bool) {
    use sculith_protocol::bedrock::client::set_actor_data::entity_data_flag as flag;
    const EMERGE: i64 = 1 << (flag::EMERGING - 64);
    const ROAR: i64 = 1 << (flag::ROARING - 64);
    const SNIFF: i64 = 1 << (flag::SNIFFING - 64);
    const BOOM: i64 = 1 << (flag::SONIC_BOOM - 64);
    let phase = match entity.pose.load() {
        EntityPose::Emerging => EMERGE,
        EntityPose::Roaring => ROAR,
        EntityPose::Sniffing => SNIFF,
        _ if charging => BOOM,
        _ => 0,
    };
    if entity
        .bedrock_flags_two
        .try_update(Ordering::Relaxed, Ordering::Relaxed, |old| {
            let new = (old & !(EMERGE | ROAR | SNIFF | BOOM)) | phase;
            (old != new).then_some(new)
        })
        .is_ok()
    {
        entity.send_bedrock_flags_two();
    }
}

struct EmergeGoal {
    emerge_ticks: Arc<AtomicI32>,
}

impl Goal for EmergeGoal {
    fn can_start(&mut self, _mob: &dyn Mob) -> bool {
        self.emerge_ticks.load(Ordering::Relaxed) > 0
    }

    fn start(&mut self, mob: &dyn Mob) {
        mob.get_mob_entity().steered().navigator().stop();
    }

    fn stop(&mut self, mob: &dyn Mob) {
        let entity = &mob.get_mob_entity().living_entity.entity;
        if entity.pose.load() == EntityPose::Emerging {
            entity.set_pose(EntityPose::Standing);
        }
        sync_animation(entity, false);
    }

    fn tick(&mut self, _mob: &dyn Mob) {
        self.emerge_ticks.fetch_sub(1, Ordering::Relaxed);
    }

    fn should_run_every_tick(&self) -> bool {
        true
    }

    fn can_stop(&self) -> bool {
        false
    }

    fn controls(&self) -> Controls {
        Controls::MOVE | Controls::LOOK | Controls::JUMP | Controls::TARGET
    }
}

impl WardenEntity {
    pub fn new(entity: Entity) -> Arc<Self> {
        let mob_entity = MobEntity::new(entity);
        let emerge_ticks = Arc::new(AtomicI32::new(0));
        let warden = Self {
            mob_entity,
            senses: Mutex::default(),
            emerge_ticks: emerge_ticks.clone(),
        };
        let mob_arc = Arc::new(warden);
        let selector = &mob_arc.mob_entity.goals_selector;
        selector.add_goal(0, Box::new(EmergeGoal { emerge_ticks }));
        selector.add_goal(0, Box::new(SwimGoal::default()));
        selector.add_goal(1, Box::new(behavior::ListenAndFight));
        selector.add_goal(5, Box::new(WanderAroundGoal::new(0.5)));
        selector.add_goal(7, Box::new(RandomLookAroundGoal::default()));
        mob_arc
    }

    pub fn emerge(&self) {
        let entity = &self.mob_entity.living_entity.entity;
        entity.set_pose(EntityPose::Emerging);
        sync_animation(entity, false);
        self.emerge_ticks.store(EMERGE_DURATION, Ordering::Relaxed);
        self.warden_sound(Sound::EntityWardenEmerge, 5.0);
    }

    pub fn apply_darkness_around(world: &World, position: Vector3<f64>, radius: f64) {
        let bounds = BoundingBox::new(position, position).expand_all(radius);
        for player in world.get_players_at_box(&bounds) {
            if player.position().squared_distance_to_vec(&position) > radius * radius {
                continue;
            }
            if !matches!(
                player.gamemode.load(),
                GameMode::Survival | GameMode::Adventure
            ) {
                continue;
            }
            let current = player.living_entity.get_effect(&StatusEffect::DARKNESS);
            if current.is_some_and(|effect| {
                effect.duration < 0 || effect.duration >= DARKNESS_DISPLAY_LIMIT
            }) {
                continue;
            }
            let darkness = Effect {
                effect_type: &StatusEffect::DARKNESS,
                duration: DARKNESS_DURATION,
                amplifier: 0,
                ambient: false,
                show_particles: false,
                show_icon: false,
                blend: true,
            };
            player.send_effect(&darkness);
            player.living_entity.add_effect(darkness);
        }
    }
}

impl Mob for WardenEntity {
    fn for_each_game_event_listener(&self, visit: &mut dyn FnMut(&dyn GameEventListener)) {
        visit(self);
    }

    fn can_attack(&self, target: &dyn EntityBase) -> bool {
        self.valid_suspect(target)
    }

    fn custom_server_ai_step(&self, _caller: &dyn EntityBase) {
        self.tick_behavior();
    }

    fn do_push(&self, entity: &Arc<dyn EntityBase>) {
        self.touch(entity);
    }

    fn on_damage_with_context(
        &self,
        _damage_type: DamageType,
        source: Option<&dyn EntityBase>,
        cause: Option<&dyn EntityBase>,
    ) -> bool {
        self.retaliate(source, cause);
        true
    }

    fn mob_read_nbt(&self, nbt: &NbtCompound) {
        self.read_suspects(nbt);
    }

    fn mob_write_nbt(&self, nbt: &mut NbtCompound) {
        self.write_suspects(nbt);
    }

    fn mob_is_pushable(&self) -> bool {
        let pose = self.mob_entity.living_entity.entity.pose.load();
        pose != EntityPose::Digging
            && pose != EntityPose::Emerging
            && self.mob_entity.living_entity.is_pushable()
    }

    fn mob_play_step_sound(&self, _pos: &BlockPos, _state: &BlockState) {
        self.warden_sound(Sound::EntityWardenStep, 10.0);
    }

    fn get_mob_entity(&self) -> &MobEntity {
        &self.mob_entity
    }

    fn check_spawn_obstruction(&self, world: &World) -> bool {
        let entity = &self.mob_entity.living_entity.entity;
        let bounding_box = entity.bounding_box.load();
        !world.contains_any_liquid(bounding_box)
            && world.get_entities_at_box(&bounding_box).is_empty()
            && world.is_space_empty(bounding_box)
    }
}

#[cfg(test)]
mod tests;
