use crate::entity::projectile::owner::{EntityReference, ProjectileOwner};
use crate::plugin::api::events::entity::{
    entity_damage::EntityDamageEvent, projectile_hit::ProjectileHitEvent,
};
use sculith_nbt::compound::NbtCompound;
use sculith_protocol::bedrock::client::set_actor_data::{
    MetadataValue, SyncedActorDataList, entity_data_key,
};
use std::sync::Arc;
use std::sync::atomic::{AtomicI32, Ordering};

use rand::RngExt;
use sculith_data::damage::DamageType;
use sculith_data::effect::StatusEffect;
use sculith_data::entity::EntityType;
use sculith_data::particle::Particle;
use sculith_data::potion::Effect;
use sculith_data::sound::{Sound, SoundCategory};
use sculith_util::atomic_cell::AtomicCell;
use sculith_util::math::position::BlockPos;
use sculith_util::math::vector3::Vector3;
use uuid::Uuid;

use crate::entity::mob::shulker::Axis;
use crate::entity::projectile::{
    ProjectileHit, get_hit_result_on_move_vector, hit_target_or_deflect_with,
    rotate_towards_movement,
};
use crate::entity::{Entity, EntityBase};
use crate::server::Server;
use crate::world::game_event::GameEventContext;
use sculith_data::game_event::GameEvent;
use sculith_util::Difficulty;
use sculith_world::clip::ClipBlock;

// Direction ordinal constants
const DIR_DOWN: u8 = 0;
const DIR_UP: u8 = 1;
const DIR_NORTH: u8 = 2;
const DIR_SOUTH: u8 = 3;
const DIR_WEST: u8 = 4;
const DIR_EAST: u8 = 5;
const DIR_NONE: u8 = 255;

const SPEED: f64 = 0.15;
/// How fast a bullet without a target falls.
const GRAVITY: f64 = 0.04;

pub struct ShulkerBulletEntity {
    pub entity: Entity,
    pub owner: ProjectileOwner,
    /// Runtime IDs change on chunk reload. Use the same UUID reference as projectile owners.
    target: EntityReference,
    /// Current movement direction (direction ordinal, or `DIR_NONE`)
    current_dir: AtomicU8,
    /// How many ticks remain on the current axis segment
    flight_steps: AtomicI32,
    /// Steering velocity components (updated each tick)
    target_delta_x: AtomicCell<f64>,
    target_delta_y: AtomicCell<f64>,
    target_delta_z: AtomicCell<f64>,
}

use std::sync::atomic::AtomicU8;

impl ShulkerBulletEntity {
    pub fn new(
        owner: &Entity,
        target_id: i32,
        target_pos: Vector3<f64>,
        invalid_axis: Axis,
    ) -> Self {
        let world = owner.world.load();

        // Position at the center of the shulker's bounding box
        let bb = owner.bounding_box.load();
        let origin = Vector3::new(
            f64::midpoint(bb.min.x, bb.max.x),
            f64::midpoint(bb.min.y, bb.max.y),
            f64::midpoint(bb.min.z, bb.max.z),
        );

        let entity = Entity::from_uuid(
            Uuid::new_v4(),
            (*world).clone(),
            origin,
            &EntityType::SHULKER_BULLET,
        );

        let target = world.get_entity_by_id(target_id);
        let height = target
            .as_ref()
            .map_or(1.0, |actor| actor.get_entity().height());
        let bullet = Self {
            entity,
            owner: ProjectileOwner::new(Some(owner)),
            target: EntityReference::new(target.as_ref().map(|actor| actor.get_entity())),
            current_dir: AtomicU8::new(DIR_UP),
            flight_steps: AtomicI32::new(0),
            target_delta_x: AtomicCell::new(0.0),
            target_delta_y: AtomicCell::new(0.0),
            target_delta_z: AtomicCell::new(0.0),
        };

        // Prime target_delta and flight_steps so movement begins on tick 1.
        let avoid_axis = invalid_axis as u8;
        bullet.select_next_dir(avoid_axis, target_pos, height);

        bullet
    }

    fn select_next_dir(&self, avoid_axis: u8, target: Vector3<f64>, height: f32) {
        let pos = self.entity.pos.load();
        let cur_bp = self.entity.block_pos.load();
        let world = self.entity.world.load();
        let half_height = f64::from(height) * 0.5;
        let tbp = BlockPos::floored(target.x, target.y + half_height, target.z);
        let center = tbp.to_centered_f64();
        let (aim, selected_dir) = if pos.squared_distance_to_vec(&center) >= 4.0 {
            let mut options = [DIR_NONE; 3];
            let mut count = 0;
            for (axis, delta, negative, positive) in [
                (Axis::X, tbp.0.x - cur_bp.0.x, DIR_WEST, DIR_EAST),
                (Axis::Y, tbp.0.y - cur_bp.0.y, DIR_DOWN, DIR_UP),
                (Axis::Z, tbp.0.z - cur_bp.0.z, DIR_NORTH, DIR_SOUTH),
            ] {
                if axis as u8 == avoid_axis || delta == 0 {
                    continue;
                }
                let dir = if delta < 0 { negative } else { positive };
                if is_empty_block(&world, &cur_bp, dir) {
                    options[count] = dir;
                    count += 1;
                }
            }
            // If options empty, pick a random direction (up to 5 tries for an
            // unobstructed one); ignore avoidAxis in this fallback.
            let sel = if count == 0 {
                let mut r = Self::random_dir();
                for _ in 0..4 {
                    if is_empty_block(&world, &cur_bp, r) {
                        break;
                    }
                    r = Self::random_dir();
                }
                r
            } else {
                options[rand::rng().random_range(0..count)]
            };

            (
                pos.add_raw(
                    f64::from(dir_step_x_s(sel)),
                    f64::from(dir_step_y_s(sel)),
                    f64::from(dir_step_z_s(sel)),
                ),
                sel,
            )
        } else {
            (
                Vector3::new(center.x, f64::from(tbp.0.y) + half_height, center.z),
                DIR_NONE,
            )
        };

        let delta = (aim - pos).normalize() * SPEED;
        self.target_delta_x.store(delta.x);
        self.target_delta_y.store(delta.y);
        self.target_delta_z.store(delta.z);
        self.current_dir.store(selected_dir, Ordering::Relaxed);
        let steps = 10 + rand::rng().random_range(0..5) * 10;
        self.flight_steps.store(steps, Ordering::Relaxed);
    }

    fn random_dir() -> u8 {
        rand::rng().random_range(0u8..6)
    }
}

// Free-standing step helpers (used inside async closures that can't capture self.*)
const fn dir_step_x_s(dir: u8) -> i32 {
    match dir {
        DIR_EAST => 1,
        DIR_WEST => -1,
        _ => 0,
    }
}
const fn dir_step_y_s(dir: u8) -> i32 {
    match dir {
        DIR_UP => 1,
        DIR_DOWN => -1,
        _ => 0,
    }
}
const fn dir_step_z_s(dir: u8) -> i32 {
    match dir {
        DIR_SOUTH => 1,
        DIR_NORTH => -1,
        _ => 0,
    }
}

/// Returns the axis ordinal (0=X, 1=Y, 2=Z) of a direction.
/// Returns 255 for `DIR_NONE` or any unknown value.
const fn dir_axis(dir: u8) -> u8 {
    match dir {
        DIR_EAST | DIR_WEST => 0,
        DIR_UP | DIR_DOWN => 1,
        DIR_NORTH | DIR_SOUTH => 2,
        _ => 255,
    }
}

/// `true` if the block one step in `dir` from `from` is air (the bullet
/// can pass through it). Unloaded chunks are treated as empty.
fn is_empty_block(world: &crate::world::World, from: &BlockPos, dir: u8) -> bool {
    let nb = BlockPos::new(
        from.0.x + dir_step_x_s(dir),
        from.0.y + dir_step_y_s(dir),
        from.0.z + dir_step_z_s(dir),
    );
    world
        .get_block_state_if_loaded(&nb)
        .is_none_or(sculith_data::BlockState::is_air)
}

impl ShulkerBulletEntity {
    /// Removes the bullet and lets vibration listeners know.
    fn destroy(&self) {
        let entity = &self.entity;
        entity.remove();
        entity.world.load().emit_game_event_with_context(
            GameEvent::EntityDamage.name(),
            entity.pos.load(),
            &GameEventContext {
                source_entity: Some(self),
            },
        );
    }

    /// Create a `ShulkerBulletEntity` from a pre-existing Entity (e.g. loaded from
    /// disk or spawned via the /summon command with no context).
    pub const fn orphan(entity: Entity) -> Self {
        Self {
            entity,
            owner: ProjectileOwner::none(),
            target: EntityReference::none(),
            current_dir: AtomicU8::new(DIR_NONE),
            flight_steps: AtomicI32::new(0),
            target_delta_x: AtomicCell::new(0.0),
            target_delta_y: AtomicCell::new(0.0),
            target_delta_z: AtomicCell::new(0.0),
        }
    }
}

impl ShulkerBulletEntity {
    fn accepts_hit(&self, hit: &ProjectileHit) -> bool {
        let entity = &self.entity;
        let world = entity.world.load();
        if entity.is_removed() || !world.allows_entity(&EntityType::SHULKER_BULLET) {
            return false;
        }
        if let Some(server) = world.server.upgrade()
            && server
                .plugin_manager
                .fire_blocking_lazy(&server, || {
                    let victim = match hit {
                        ProjectileHit::Entity { entity: target, .. } => {
                            Some(target.get_entity().entity_id)
                        }
                        ProjectileHit::Block { .. } => None,
                    };
                    ProjectileHitEvent::new(entity.entity_id, hit.hit_pos(), victim)
                })
                .is_some_and(|event| event.cancelled)
        {
            return false;
        }
        if entity.is_removed() || !Arc::ptr_eq(&world, &entity.world.load()) {
            return false;
        }
        match hit {
            ProjectileHit::Entity { entity: target, .. } => {
                !target.get_entity().is_removed()
                    && Arc::ptr_eq(&world, &target.get_entity().world.load())
            }
            ProjectileHit::Block {
                pos, world_border, ..
            } => *world_border || !world.get_block_state(pos).is_air(),
        }
    }

    fn apply_hit(&self, hit: &ProjectileHit) {
        let entity = &self.entity;
        let world = entity.world.load();
        if entity.is_removed() {
            return;
        }
        match hit {
            ProjectileHit::Entity { entity: target, .. } => {
                if target.get_entity().is_removed()
                    || !Arc::ptr_eq(&world, &target.get_entity().world.load())
                {
                    return;
                }
                let owner = self
                    .owner
                    .get(&world)
                    .filter(|owner| owner.get_living_entity().is_some());
                let hurt = target.damage_with_context(
                    target.as_ref(),
                    4.0,
                    DamageType::MOB_PROJECTILE,
                    None,
                    Some(self),
                    owner.as_deref(),
                );
                if hurt
                    && let Some(living) = target.get_living_entity()
                    && living.is_alive()
                {
                    living.add_effect(Effect {
                        effect_type: &StatusEffect::LEVITATION,
                        duration: 200,
                        amplifier: 0,
                        ambient: false,
                        show_particles: true,
                        show_icon: true,
                        blend: false,
                    });
                }
            }
            ProjectileHit::Block { .. } => {
                let pos = entity.pos.load();
                world.spawn_particle(
                    pos,
                    Vector3::new(0.2, 0.2, 0.2),
                    0.0,
                    2,
                    Particle::Explosion,
                );
                world.play_sound_fine(
                    Sound::EntityShulkerBulletHit,
                    SoundCategory::Hostile,
                    &pos,
                    1.0,
                    1.0,
                );
            }
        }
        self.destroy();
    }
}

impl EntityBase for ShulkerBulletEntity {
    fn can_hit(&self) -> bool {
        true
    }

    fn get_projectile_owner(&self) -> Option<&ProjectileOwner> {
        Some(&self.owner)
    }

    fn get_entity(&self) -> &Entity {
        &self.entity
    }

    fn get_living_entity(&self) -> Option<&crate::entity::living::LivingEntity> {
        None
    }
    fn cast_any(&self) -> &dyn std::any::Any {
        self
    }

    fn entity_bedrock_spawn_metadata(&self) -> Option<SyncedActorDataList> {
        let owner = self.owner.get(&self.entity.world.load())?;
        let mut data = SyncedActorDataList::new();
        data.set(
            entity_data_key::OWNER,
            MetadataValue::Int64(i64::from(owner.get_entity().entity_id)),
        );
        Some(data)
    }

    fn write_custom_nbt(&self, nbt: &mut NbtCompound) {
        self.target.write_nbt(nbt, "Target");
        let direction = self.current_dir.load(Ordering::Relaxed);
        if direction <= DIR_EAST {
            nbt.put_byte("Dir", direction as i8);
        }
        nbt.put_int("Steps", self.flight_steps.load(Ordering::Relaxed));
        nbt.put_double("TXD", self.target_delta_x.load());
        nbt.put_double("TYD", self.target_delta_y.load());
        nbt.put_double("TZD", self.target_delta_z.load());
    }

    fn read_custom_nbt(&self, nbt: &NbtCompound) {
        self.target.read_nbt(nbt, "Target");
        if let Some(direction) = nbt
            .get_int("Dir")
            .or_else(|| nbt.get_byte("Dir").map(i32::from))
        {
            let dir = u8::try_from(direction)
                .ok()
                .filter(|&id| id <= DIR_EAST)
                .unwrap_or(DIR_NONE);
            self.current_dir.store(dir, Ordering::Relaxed);
        }
        if let Some(steps) = nbt.get_int("Steps") {
            self.flight_steps.store(steps.max(0), Ordering::Relaxed);
        }
        for (key, axis) in [
            ("TXD", &self.target_delta_x),
            ("TYD", &self.target_delta_y),
            ("TZD", &self.target_delta_z),
        ] {
            if let Some(value) = nbt.get_double(key).filter(|v| v.is_finite()) {
                axis.store(value.clamp(-1.0, 1.0));
            }
        }
    }

    fn remove_custom_nbt(&self, removed: &[Box<str>]) {
        for key in removed {
            match &**key {
                "Target" => self.target.clear(),
                "Dir" => self.current_dir.store(DIR_NONE, Ordering::Relaxed),
                "Steps" => self.flight_steps.store(0, Ordering::Relaxed),
                "TXD" => self.target_delta_x.store(0.0),
                "TYD" => self.target_delta_y.store(0.0),
                "TZD" => self.target_delta_z.store(0.0),
                _ => {}
            }
        }
    }

    /// Any accepted damage destroys the bullet.
    fn damage_with_context(
        &self,
        _caller: &dyn EntityBase,
        amount: f32,
        damage_type: DamageType,
        _position: Option<Vector3<f64>>,
        _source: Option<&dyn EntityBase>,
        cause: Option<&dyn EntityBase>,
    ) -> bool {
        let entity = &self.entity;
        let world = entity.world.load();
        if entity.is_invulnerable_to(&damage_type, cause)
            || !world.allows_entity(&EntityType::SHULKER_BULLET)
        {
            return false;
        }
        if let Some(server) = world.server.upgrade()
            && server
                .plugin_manager
                .fire_blocking_lazy(&server, || {
                    EntityDamageEvent::new(entity.entity_id, damage_type, amount)
                })
                .is_some_and(|event| {
                    event.cancelled || !event.damage.is_finite() || event.damage <= 0.0
                })
        {
            return false;
        }
        if entity.is_removed() {
            return false;
        }
        let pos = entity.pos.load();
        world.play_sound_fine(
            Sound::EntityShulkerBulletHurt,
            SoundCategory::Hostile,
            &pos,
            1.0,
            1.0,
        );
        world.spawn_particle(pos, Vector3::new(0.2, 0.2, 0.2), 0.0, 15, Particle::Crit);
        self.destroy();
        true
    }

    fn on_hit(&self, hit: ProjectileHit) {
        if self.accepts_hit(&hit) {
            self.apply_hit(&hit);
        }
    }

    fn tick(&self, caller: &dyn EntityBase, server: &Server) {
        let entity = &self.entity;
        let world = entity.world.load();
        // Bullets vanish on peaceful before they move.
        if world.level_info.load().difficulty == Difficulty::Peaceful
            || !world.allows_entity(&EntityType::SHULKER_BULLET)
        {
            entity.remove();
            return;
        }
        entity.tick(caller, server);
        if entity.is_removed() {
            return;
        }
        self.owner.tick(entity);

        let target = self.target.get(&world).filter(|actor| {
            let body = actor.get_entity();
            !body.is_removed()
                && Arc::ptr_eq(&world, &body.world.load())
                && !actor.is_spectator()
                && actor
                    .get_living_entity()
                    .is_none_or(crate::entity::living::LivingEntity::is_alive)
        });
        let mut vel = entity.velocity.load();
        if target.is_some() {
            let tdx = (self.target_delta_x.load() * 1.025).clamp(-1.0, 1.0);
            let tdy = (self.target_delta_y.load() * 1.025).clamp(-1.0, 1.0);
            let tdz = (self.target_delta_z.load() * 1.025).clamp(-1.0, 1.0);
            self.target_delta_x.store(tdx);
            self.target_delta_y.store(tdy);
            self.target_delta_z.store(tdz);
            vel.x += (tdx - vel.x) * 0.2;
            vel.y += (tdy - vel.y) * 0.2;
            vel.z += (tdz - vel.z) * 0.2;
        } else {
            if self.target.uuid().is_some() {
                self.target.clear();
            }
            if !entity.has_no_gravity() {
                vel.y -= GRAVITY;
            }
        }
        entity.velocity.store(vel);

        let hit = get_hit_result_on_move_vector(
            caller,
            |other| {
                other.can_be_hit_by_projectile()
                    && self.owner.can_hit(&world, other.get_entity())
                    && !other.get_entity().no_physics.load(Ordering::Relaxed)
            },
            ClipBlock::Collider,
        );
        entity.set_pos(entity.pos.load() + vel);
        entity.tick_block_collisions(caller);

        if let Some(hit) = hit
            && entity.is_alive()
        {
            hit_target_or_deflect_with(
                caller,
                hit,
                server,
                |candidate| self.accepts_hit(candidate),
                |accepted| self.apply_hit(&accepted),
            );
        }
        rotate_towards_movement(entity, 0.5);

        let Some(target) = target else {
            return;
        };
        if entity.is_removed() {
            return;
        }
        let victim = target.get_entity();
        let target_pos = victim.pos.load();
        let height = victim.height();
        let steps = self.flight_steps.load(Ordering::Relaxed);
        if steps > 0 {
            self.flight_steps.store(steps - 1, Ordering::Relaxed);
            if steps == 1 {
                let dir = self.current_dir.load(Ordering::Relaxed);
                self.select_next_dir(dir_axis(dir), target_pos, height);
            }
        }
        let dir = self.current_dir.load(Ordering::Relaxed);
        if dir != DIR_NONE {
            let pos = entity.block_pos.load();
            let end = victim.block_pos.load().0;
            let axis = dir_axis(dir);
            let aligned = match axis {
                0 => pos.0.x == end.x,
                1 => pos.0.y == end.y,
                _ => pos.0.z == end.z,
            };
            if aligned || !is_empty_block(&world, &pos, dir) {
                self.select_next_dir(axis, target_pos, height);
            }
        }
    }
}
