use crate::entity::projectile::owner::ProjectileOwner;
use sculith_protocol::bedrock::client::set_actor_data::SyncedActorDataList;
use std::sync::{Arc, atomic::Ordering};

use sculith_data::damage::DamageType;
use sculith_nbt::compound::NbtCompound;
use sculith_util::math::vector3::Vector3;

use crate::{
    entity::{
        Entity, EntityBase,
        projectile::{HurtingProjectile, ProjectileHit, ThrownItemEntity},
    },
    server::Server,
};

pub struct SmallFireballEntity {
    pub thrown: HurtingProjectile,
}

impl SmallFireballEntity {
    #[must_use]
    pub const fn new(entity: Entity) -> Self {
        let thrown = ThrownItemEntity {
            entity,
            owner: ProjectileOwner::none(),
            gravity: 0.0,
        };
        Self {
            thrown: HurtingProjectile::new(thrown, HurtingProjectile::DEFAULT_ACCELERATION_POWER),
        }
    }

    #[must_use]
    pub fn new_shot(entity: Entity, shooter: &Entity, direction: Vector3<f64>) -> Self {
        let thrown = HurtingProjectile::new(
            ThrownItemEntity::new(entity, shooter, 0.0),
            HurtingProjectile::DEFAULT_ACCELERATION_POWER,
        );
        thrown.assign_directional_movement(direction);
        Self { thrown }
    }
}

impl EntityBase for SmallFireballEntity {
    fn get_projectile_owner(&self) -> Option<&ProjectileOwner> {
        Some(&self.thrown.owner)
    }

    fn entity_bedrock_spawn_metadata(&self) -> Option<SyncedActorDataList> {
        super::fireball::owner_metadata(&self.thrown)
    }

    fn on_deflection(&self, by_attack: bool) {
        self.thrown.on_deflection(by_attack);
    }

    fn write_custom_nbt(&self, nbt: &mut NbtCompound) {
        self.thrown.write_nbt(nbt);
    }

    fn read_custom_nbt(&self, nbt: &NbtCompound) {
        self.thrown.read_nbt(nbt);
    }

    fn tick(&self, caller: &dyn EntityBase, server: &Server) {
        self.thrown.process_tick(
            caller,
            server,
            HurtingProjectile::INERTIA,
            HurtingProjectile::LIQUID_INERTIA,
            true,
            |_| true,
        );
    }

    fn get_entity(&self) -> &Entity {
        self.thrown.get_entity()
    }

    fn get_living_entity(&self) -> Option<&crate::entity::living::LivingEntity> {
        None
    }
    fn cast_any(&self) -> &dyn std::any::Any {
        self
    }

    fn on_hit(&self, hit: ProjectileHit) {
        let world = self.get_entity().world.load_full();
        if !world.allows_entity(self.get_entity().entity_type) {
            return;
        }
        match hit {
            ProjectileHit::Entity {
                ref entity,
                hit_pos,
                ..
            } => {
                let target = entity.get_entity();
                let shooter = self.thrown.owner.uuid();
                let owner = self.thrown.owner.get(&world);
                let ignition = self.ignite_victim(&world, entity.as_ref());
                let damage_type = if owner.is_some() {
                    DamageType::FIREBALL
                } else {
                    DamageType::UNATTRIBUTED_FIREBALL
                };
                let applied = !self.get_entity().is_removed()
                    && self.thrown.owner.uuid() == shooter
                    && Arc::ptr_eq(&world, &self.get_entity().world.load())
                    && entity.can_interact_with_level()
                    && Arc::ptr_eq(&world, &target.world.load())
                    && entity.damage_with_context(
                        entity.as_ref(),
                        5.0,
                        damage_type,
                        Some(hit_pos),
                        Some(self),
                        owner.as_deref(),
                    );
                if !applied && let Some((before, after)) = ignition {
                    let _ = target.fire_ticks.compare_exchange(
                        after,
                        before,
                        Ordering::Relaxed,
                        Ordering::Relaxed,
                    );
                }
            }
            ProjectileHit::Block {
                pos,
                face,
                world_border,
                ..
            } => {
                if !world_border {
                    self.ignite_contact(&world, pos.offset(face.to_offset()));
                }
            }
        }
    }
}
