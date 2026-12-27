use super::EvokerEntity;
use crate::{
    entity::{
        Entity, EntityBase,
        mob::{Mob, vex::VexEntity},
        projectile::evoker_fangs::EvokerFangsEntity,
    },
    world::World,
};
use sculith_data::{
    BlockDirection,
    entity::EntityType,
    sound::Sound,
    tag::{self, Taggable},
};
use sculith_util::math::{position::BlockPos, vector3::Vector3};
use std::{
    f64::consts::{PI, TAU},
    sync::Arc,
};

impl EvokerEntity {
    fn illager_friend(&self, other: &dyn EntityBase) -> bool {
        self.is_on_same_team(other)
            || (other
                .get_entity()
                .entity_type
                .has_tag(&tag::EntityType::MINECRAFT_ILLAGER_FRIENDS)
                && self.get_team_name().is_none()
                && other.get_team_name().is_none())
    }

    pub(super) fn friend(&self, other: &dyn EntityBase) -> bool {
        self.illager_friend(other)
            || other
                .cast_any()
                .downcast_ref::<VexEntity>()
                .and_then(VexEntity::summoner)
                .is_some_and(|owner| {
                    owner.get_entity().entity_uuid == self.get_entity().entity_uuid
                        || self.illager_friend(owner.as_ref())
                })
    }

    fn enemy(&self, world: &Arc<World>) -> Option<Arc<dyn EntityBase>> {
        let caster = self.get_entity();
        let target = self.mob_entity.get_target()?;
        let victim = target.get_entity();
        // Normal target selection handles sight and unseen memory. A spell remains
        // bound to the same live world entries across reentrant spawn callbacks.
        if !self.mob_entity.living_entity.is_alive()
            || !self.can_attack(target.as_ref())
            || !Arc::ptr_eq(&caster.world.load(), world)
            || !Arc::ptr_eq(&victim.world.load(), world)
            || !world
                .get_entity_by_id(caster.entity_id)
                .is_some_and(|actor| std::ptr::eq(actor.get_entity(), caster))
            || !world
                .get_entity_by_id(victim.entity_id)
                .is_some_and(|actor| Arc::ptr_eq(&actor, &target))
        {
            return None;
        }
        Some(target)
    }

    pub(super) fn can_cast_at_target(&self, kind: &'static EntityType) -> bool {
        let world = self.get_entity().world.load_full();
        world.allows_entity(kind) && self.enemy(&world).is_some()
    }

    pub(super) fn summon_vexes(&self) {
        let caster = self.get_entity();
        let world = caster.world.load_full();
        let Some(enemy) = self.enemy(&world) else {
            return;
        };
        let valid = || {
            self.enemy(&world)
                .is_some_and(|current| Arc::ptr_eq(&current, &enemy))
        };
        let origin = caster.block_pos.load();
        if !world.is_in_build_limit(origin) || !world.allows_entity(&EntityType::VEX) {
            return;
        }
        let mut spawned = false;
        for _ in 0..3 {
            if !valid() {
                break;
            }
            let offset = || rand::random_range(-2..=2);
            let pos = origin.add(offset(), 1, offset());
            if !world.is_in_build_limit(pos) {
                continue;
            }
            let vex = VexEntity::summoned(&world, pos, caster);
            spawned |= world.spawn_entity_with_init(vex, valid, EntityBase::init_data_tracker);
        }
        if spawned {
            caster.play_sound(Sound::EntityEvokerCastSpell);
        }
    }

    pub(super) fn cast_fangs(&self) {
        let caster = self.get_entity();
        let world = caster.world.load_full();
        if !world.allows_entity(&EntityType::EVOKER_FANGS) {
            return;
        }
        let Some(enemy) = self.enemy(&world) else {
            return;
        };
        let valid = || {
            self.enemy(&world)
                .is_some_and(|current| Arc::ptr_eq(&current, &enemy))
        };
        let pos = caster.pos.load();
        let target = enemy.get_entity().pos.load();
        let angle = (target.z - pos.z).atan2(target.x - pos.x);
        let low = (pos.y.min(target.y).floor() as i32)
            .saturating_sub(1)
            .max(world.get_bottom_y());
        let high = ((pos.y.max(target.y) + 1.0).floor() as i32).min(world.get_top_y());
        let mut spawned = false;
        let mut place = |reach: f64, yaw: f64, warmup: u32| {
            let x = yaw.cos().mul_add(reach, pos.x);
            let z = yaw.sin().mul_add(reach, pos.z);
            if let Some(at) = fang_position(&world, x, z, low, high)
                && valid()
            {
                let entity = Entity::new(world.clone(), at, &EntityType::EVOKER_FANGS);
                let fang =
                    EvokerFangsEntity::new(entity, warmup, yaw.to_degrees() as f32, Some(caster));
                spawned |= world.spawn_entity_with_init(
                    Arc::new(fang),
                    valid,
                    EntityBase::init_data_tracker,
                );
            }
        };
        if pos.squared_distance_to_vec(&target) < 9.0 {
            for i in 0..5 {
                place(1.5, angle + f64::from(i) * TAU / 5.0, 0);
            }
            for i in 0..8 {
                place(2.5, angle + f64::from(i) * TAU / 8.0 + PI * 0.4, 3);
            }
        } else {
            for i in 0..16 {
                place(1.25 * f64::from(i + 1), angle, i);
            }
        }
        if spawned {
            caster.play_sound(Sound::EntityEvokerCastSpell);
        }
    }
}

fn fang_position(world: &World, x: f64, z: f64, low: i32, high: i32) -> Option<Vector3<f64>> {
    // Descend only in the spell's vertical span and never generate missing chunks.
    for y in (low..=high).rev() {
        let at = BlockPos::new(x.floor() as i32, y, z.floor() as i32);
        if world
            .get_block_state_id_if_loaded(&at.down())?
            .is_side_solid(BlockDirection::Up)
        {
            let state = world.get_block_state_id_if_loaded(&at)?.to_state();
            let offset = state
                .get_block_collision_shapes()
                .map(|box_| box_.max.y)
                .fold(0.0, f64::max);
            return Some(Vector3::new(x, f64::from(y) + offset, z));
        }
    }
    None
}
