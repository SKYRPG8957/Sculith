use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::entity::{
    Entity, EntityBase, boss::ender_dragon::EnderDragonEntity, living::LivingEntity,
};
use crate::world::{Explosion, ExplosionInteraction};
use sculith_data::{
    damage::DamageType,
    tag::{self, Taggable},
};
use sculith_util::math::{position::BlockPos, vector3::Vector3};

pub struct EndCrystalEntity {
    entity: Entity,
    beam_target: Mutex<Option<BlockPos>>,
    show_bottom: AtomicBool,
    invulnerable: AtomicBool,
}

impl EndCrystalEntity {
    #[must_use]
    pub const fn new(mut entity: Entity) -> Self {
        entity.blocks_building = true;
        Self {
            entity,
            beam_target: Mutex::new(None),
            show_bottom: AtomicBool::new(false),
            invulnerable: AtomicBool::new(false),
        }
    }

    pub fn set_show_bottom(&self, show_bottom: bool) {
        self.show_bottom.store(show_bottom, Ordering::Relaxed);
        self.entity.set_synced_data(
            sculith_data::tracked_data::end_crystal::SHOW_BOTTOM,
            show_bottom,
        );
    }

    pub fn show_bottom(&self) -> bool {
        self.show_bottom.load(Ordering::Relaxed)
    }

    pub fn set_beam_target(&self, beam_target: Option<BlockPos>) {
        *self
            .beam_target
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = beam_target;
        self.entity.set_synced_data(
            sculith_data::tracked_data::end_crystal::BEAM_TARGET,
            beam_target,
        );
    }

    pub fn beam_target(&self) -> Option<BlockPos> {
        *self
            .beam_target
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub fn set_invulnerable(&self, invulnerable: bool) {
        self.invulnerable.store(invulnerable, Ordering::Relaxed);
    }

    pub fn is_invulnerable(&self) -> bool {
        self.invulnerable.load(Ordering::Relaxed)
    }
}

impl EntityBase for EndCrystalEntity {
    fn can_hit(&self) -> bool {
        true
    }

    fn get_entity(&self) -> &Entity {
        &self.entity
    }

    fn get_living_entity(&self) -> Option<&LivingEntity> {
        None
    }

    fn damage_with_context(
        &self,
        _caller: &dyn EntityBase,
        _amount: f32,
        damage_type: DamageType,
        _position: Option<Vector3<f64>>,
        source: Option<&dyn EntityBase>,
        cause: Option<&dyn EntityBase>,
    ) -> bool {
        if self.entity.is_removed()
            || self.is_invulnerable()
            || cause
                .or(source)
                .is_some_and(|actor| actor.cast_any().is::<EnderDragonEntity>())
        {
            return false;
        }

        self.entity.remove();
        let world = self.entity.world.load();
        if !damage_type.has_tag(&tag::DamageType::MINECRAFT_IS_EXPLOSION) {
            let pos = self.entity.pos.load();
            let cause =
                cause.and_then(|cause| world.get_entity_by_id(cause.get_entity().entity_id));
            let explosion = Explosion::new(
                6.0,
                pos,
                world.get_block_interaction(ExplosionInteraction::Block),
            )
            .with_source(self);
            // Without an attacker nobody gets the credit.
            world.run_explosion(&explosion.with_indirect_source(cause));
        }

        if let Some(ref fight_mutex) = world.dragon_fight
            && let Ok(mut fight) = fight_mutex.lock()
        {
            fight.on_crystal_destroyed(&world, self.entity.entity_uuid);
            let dragon_id = fight.dragon_uuid();
            drop(fight);

            if let Some(id) = dragon_id
                && let Some(actor) = world.get_entity_by_uuid(id)
                && let Some(dragon) = actor.cast_any().downcast_ref::<EnderDragonEntity>()
            {
                let attacker = cause.or(source).and_then(EntityBase::get_player);
                dragon.on_crystal_destroyed(self, attacker);
            }
        }

        true
    }

    fn cast_any(&self) -> &dyn std::any::Any {
        self
    }
}
