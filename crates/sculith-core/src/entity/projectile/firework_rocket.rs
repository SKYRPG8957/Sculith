use crate::entity::projectile::owner::ProjectileOwner;
use crate::{
    entity::{Entity, EntityBase, projectile::ThrownItemEntity},
    server::Server,
    world::World,
};
use sculith_data::damage::DamageType;
use sculith_data::data_component_impl::FireworksImpl;
use sculith_data::entity::EntityStatus;
use sculith_data::item::Item;
use sculith_data::item_stack::ItemStack;
use sculith_data::sound::{Sound, SoundCategory};
use sculith_protocol::bedrock::server::actor_event::ActorEventID;
use sculith_protocol::codec::item_stack_seralizer::ItemStackSerializer;
use sculith_protocol::codec::optional_int::OptionalInt;
use sculith_util::{
    math::vector3::Vector3,
    random::{RandomGenerator, RandomImpl, get_seed, xoroshiro128::Xoroshiro},
};
use std::sync::{
    RwLock,
    atomic::{AtomicBool, AtomicU32, Ordering},
};

const GRAVITY: f64 = 0.0;

pub struct FireworkRocketEntity {
    pub entity: ThrownItemEntity,
    life: AtomicU32,
    life_time: AtomicU32,
    item_stack: RwLock<ItemStack>,
    attached_to_entity: Option<i32>,
    shot_at_angle: AtomicBool,
}

impl FireworkRocketEntity {
    fn compute_lifetime(stack: &ItemStack, random: &mut RandomGenerator) -> u32 {
        let flight_count = 1 + stack
            .get_data_component::<FireworksImpl>()
            .map_or(0, |fw| fw.flight_duration.max(0) as u32);
        10 * flight_count + random.next_bounded_i32(6) as u32 + random.next_bounded_i32(7) as u32
    }

    pub fn new(entity: Entity) -> Self {
        Self::new_with_stack(entity, ItemStack::new(1, &Item::FIREWORK_ROCKET))
    }

    pub fn new_with_stack(entity: Entity, stack: ItemStack) -> Self {
        let mut random = RandomGenerator::Xoroshiro(Xoroshiro::from_seed(get_seed()));
        let life_time = Self::compute_lifetime(&stack, &mut random);

        entity.store_velocity(Vector3::new(
            random.next_triangular(0.0, 0.002_297),
            0.05,
            random.next_triangular(0.0, 0.002_297),
        ));
        Self {
            entity: ThrownItemEntity {
                entity,
                owner: ProjectileOwner::none(),
                gravity: GRAVITY,
            },
            life: 0.into(),
            life_time: life_time.into(),
            item_stack: RwLock::new(stack),
            attached_to_entity: None,
            shot_at_angle: AtomicBool::new(false),
        }
    }

    pub fn new_with_owner(entity: Entity, owner: &Entity, stack: ItemStack) -> Self {
        let mut rocket = Self::new_with_stack(entity, stack);
        rocket.entity.owner = ProjectileOwner::new(Some(owner));
        rocket
    }

    pub fn new_shot(entity: Entity, shooter: &Entity) -> Self {
        Self::new_shot_with_stack(entity, shooter, ItemStack::new(1, &Item::FIREWORK_ROCKET))
    }

    pub fn new_shot_with_stack(entity: Entity, shooter: &Entity, stack: ItemStack) -> Self {
        let mut random = RandomGenerator::Xoroshiro(Xoroshiro::from_seed(get_seed()));
        let life_time = Self::compute_lifetime(&stack, &mut random);

        let thrown = ThrownItemEntity::new(entity, shooter, GRAVITY);
        thrown.entity.store_velocity(Vector3::new(
            random.next_triangular(0.0, 0.002_297),
            0.05,
            random.next_triangular(0.0, 0.002_297),
        ));

        Self {
            entity: thrown,
            life: 0.into(),
            life_time: life_time.into(),
            item_stack: RwLock::new(stack),
            attached_to_entity: Some(shooter.entity_id),
            shot_at_angle: AtomicBool::new(false),
        }
    }

    pub fn new_shot_at_angle(entity: Entity, shooter: &Entity, stack: ItemStack) -> Self {
        let mut random = RandomGenerator::Xoroshiro(Xoroshiro::from_seed(get_seed()));
        let life_time = Self::compute_lifetime(&stack, &mut random);

        let thrown = ThrownItemEntity::new(entity, shooter, GRAVITY);
        Self {
            entity: thrown,
            life: 0.into(),
            life_time: life_time.into(),
            item_stack: RwLock::new(stack),
            attached_to_entity: None,
            shot_at_angle: AtomicBool::new(true),
        }
    }

    pub fn set_shot_at_angle(&self, shot_at_angle: bool) {
        self.shot_at_angle.store(shot_at_angle, Ordering::Relaxed);
    }

    pub fn explode_and_remove(&self, world: &World) {
        let entity = self.get_entity();
        if entity.is_removed() {
            return;
        }
        if let Some(server) = world.server.upgrade() {
            let mut event =
                crate::plugin::api::events::entity::firework_explode::FireworkExplodeEvent {
                    entity_id: entity.entity_id,
                    cancelled: false,
                };
            server.plugin_manager.fire_blocking(&server, &mut event);
            if event.cancelled {
                // The fuse has expired even if the explosion is suppressed.
                entity.remove();
                return;
            }
        }
        world.send_entity_status(
            entity,
            EntityStatus::FireworksExplode,
            ActorEventID::FireworksExplode,
        );
        self.deal_explosion_damage(world);

        entity.remove();
    }

    fn deal_explosion_damage(&self, world: &World) {
        let explosion_count = {
            let stack = self
                .item_stack
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            stack
                .get_data_component::<FireworksImpl>()
                .map_or(0, |fw| fw.explosions.len())
        };
        if explosion_count == 0 {
            return;
        }

        let damage_amount = 5.0 + (explosion_count as f32) * 2.0;
        let entity = self.get_entity();
        let owner = self.entity.owner.get(world);

        if let Some(attached_id) = self.attached_to_entity
            && let Some(attached) = world.get_entity_by_id(attached_id)
        {
            let _ = attached.damage_with_context(
                attached.as_ref(),
                damage_amount,
                DamageType::FIREWORKS,
                Some(entity.pos.load()),
                Some(self),
                owner.as_deref(),
            );
        }

        let rocket_pos = entity.pos.load();
        let search_box = entity.bounding_box.load().expand(5.0, 5.0, 5.0);
        let mut targets = world.get_entities_at_box(&search_box);
        for player in world.get_players_at_box(&search_box) {
            targets.push(player as std::sync::Arc<dyn EntityBase>);
        }

        for target in targets {
            let target_entity = target.get_entity();
            if target_entity.entity_id == entity.entity_id
                || Some(target_entity.entity_id) == self.attached_to_entity
                || target.get_living_entity().is_none()
            {
                continue;
            }
            let target_pos = target_entity.pos.load();
            let dist_sq = rocket_pos.squared_distance_to_vec(&target_pos);
            if dist_sq > 25.0 {
                continue;
            }
            let dist = dist_sq.sqrt();
            let damage = damage_amount * ((5.0 - dist) / 5.0).max(0.0).sqrt() as f32;
            if damage > 0.0 {
                let _ = target.damage_with_context(
                    target.as_ref(),
                    damage,
                    DamageType::FIREWORKS,
                    Some(rocket_pos),
                    Some(self),
                    owner.as_deref(),
                );
            }
        }
    }
}

impl EntityBase for FireworkRocketEntity {
    fn hurt_knockback_direction(&self, hurt: &Entity) -> Option<(f64, f64)> {
        super::knockback_away_from(self.get_entity(), hurt)
    }

    fn get_projectile_owner(&self) -> Option<&ProjectileOwner> {
        Some(&self.entity.owner)
    }

    fn init_data_tracker(&self) {
        let entity = self.get_entity();
        let stack = self
            .item_stack
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        entity.set_synced_data(
            sculith_data::tracked_data::firework_rocket::ID_FIREWORKS_ITEM,
            ItemStackSerializer::from(stack),
        );
        if let Some(attached_id) = self.attached_to_entity {
            entity.set_synced_data(
                sculith_data::tracked_data::firework_rocket::ATTACHED_TO_TARGET,
                OptionalInt(Some(attached_id)),
            );
        }
        if self.shot_at_angle.load(Ordering::Relaxed) {
            entity.set_synced_data(
                sculith_data::tracked_data::firework_rocket::SHOT_AT_ANGLE,
                true,
            );
        }
    }

    fn tick(&self, caller: &dyn EntityBase, server: &Server) {
        let entity = self.get_entity();
        let world = entity.world.load();
        if let Some(shooter_id) = self.attached_to_entity {
            // An attached firework follows its owner. A second, independent
            // thrown-projectile step can hit terrain before the boost is applied.
            entity.tick(caller, server);
            if entity.is_removed() {
                return;
            }
            self.entity.owner.tick(entity);
            let Some(actor) = world.get_entity_by_id(shooter_id).filter(|actor| {
                let owner = actor.get_entity();
                owner.is_alive()
                    && self.entity.owner.matches(owner)
                    && std::sync::Arc::ptr_eq(&world, &owner.world.load())
                    && actor
                        .get_living_entity()
                        .is_none_or(crate::entity::living::LivingEntity::is_alive)
            }) else {
                entity.remove();
                return;
            };
            let shooter = actor.get_entity();
            if shooter.is_fall_flying() {
                let rotation = shooter.rotation().to_f64();
                let motion = shooter.known_movement();
                shooter.set_velocity(motion + (rotation * 0.1 + (rotation * 1.5 - motion) * 0.5));
            }
            if !std::sync::Arc::ptr_eq(&world, &shooter.world.load()) {
                entity.remove();
                return;
            }
            entity.set_pos(shooter.pos.load());
            entity.store_velocity(shooter.velocity.load());
        } else {
            self.entity.process_tick(caller, server);
            if entity.is_removed() {
                return;
            }
            if !self.shot_at_angle.load(Ordering::Relaxed) {
                let mut velocity = entity.velocity.load();
                velocity.x *= 1.15;
                velocity.z *= 1.15;
                velocity.y += 0.04;
                entity.set_velocity(velocity);
            }
        }

        let current_life = self.life.fetch_add(1, Ordering::Relaxed);
        if current_life == 0 && !entity.silent.load(Ordering::Relaxed) {
            world.play_sound_fine(
                Sound::EntityFireworkRocketLaunch,
                SoundCategory::Ambient,
                &entity.pos.load(),
                3.0,
                1.0,
            );
        }
        if current_life > self.life_time.load(Ordering::Relaxed) {
            self.explode_and_remove(&world);
        }
    }

    fn get_entity(&self) -> &crate::entity::Entity {
        &self.entity.entity
    }

    fn get_living_entity(&self) -> Option<&crate::entity::living::LivingEntity> {
        None
    }

    fn cast_any(&self) -> &dyn std::any::Any {
        self
    }

    fn on_hit(&self, _hit: crate::entity::projectile::ProjectileHit) {
        let world = self.get_entity().world.load();
        self.explode_and_remove(&world);
    }
}
