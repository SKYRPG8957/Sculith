use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, PoisonError, TryLockError};

use crate::entity::{
    Entity, EntityBase,
    ai::brain::memory::codec::{block_pos_from_tag, block_pos_to_tag},
    boss::ender_dragon::EnderDragonEntity,
    living::LivingEntity,
};
use crate::server::Server;
use crate::world::{Explosion, ExplosionInteraction};
use sculith_data::{
    damage::DamageType,
    tag::{self, Taggable},
};
use sculith_nbt::compound::NbtCompound;
use sculith_protocol::bedrock::client::set_actor_data::{
    MetadataValue, SyncedActorDataList, entity_data_flag, entity_data_key,
};
use sculith_util::math::{position::BlockPos, vector3::Vector3};
use uuid::Uuid;

#[derive(Clone, Copy)]
struct Beam {
    target: BlockPos,
    ritual: Option<Uuid>,
    pillar: bool,
}

impl Beam {
    fn read(nbt: &NbtCompound) -> Option<Self> {
        let target = match nbt.get("beam_target") {
            Some(tag) => block_pos_from_tag(tag)?,
            None => {
                let pos = nbt.get_compound("BeamTarget")?;
                BlockPos::new(pos.get_int("X")?, pos.get_int("Y")?, pos.get_int("Z")?)
            }
        };
        Some(Self {
            target,
            ritual: nbt.get_uuid("sculith:ritual"),
            pillar: nbt.get_bool("sculith:pillar").unwrap_or(false),
        })
    }
}

pub struct EndCrystalEntity {
    entity: Entity,
    beam: Mutex<Option<Beam>>,
    show_bottom: AtomicBool,
    pending_ritual_check: AtomicBool,
}

impl EndCrystalEntity {
    #[must_use]
    pub fn new(mut entity: Entity) -> Self {
        entity.blocks_building = true;
        entity.update_bedrock_base_flags(
            (1i64 << entity_data_flag::FIRE_IMMUNE) | (1i64 << entity_data_flag::SHOW_BOTTOM),
            true,
        );
        Self {
            entity,
            beam: Mutex::new(None),
            show_bottom: AtomicBool::new(true),
            pending_ritual_check: AtomicBool::new(false),
        }
    }

    pub fn set_show_bottom(&self, show_bottom: bool) {
        self.show_bottom.store(show_bottom, Ordering::Relaxed);
        self.entity
            .update_bedrock_base_flags(1i64 << entity_data_flag::SHOW_BOTTOM, show_bottom);
        self.entity.set_synced_data(
            sculith_data::tracked_data::end_crystal::SHOW_BOTTOM,
            show_bottom,
        );
    }

    pub fn show_bottom(&self) -> bool {
        self.show_bottom.load(Ordering::Relaxed)
    }

    pub fn set_beam_target(&self, target: Option<BlockPos>) {
        self.set_beam(target.map(|target| Beam {
            target,
            ritual: None,
            pillar: false,
        }));
    }

    pub(crate) fn aim_ritual_beam(&self, target: Option<BlockPos>, ritual: Uuid, pillar: bool) {
        self.set_beam(target.map(|target| Beam {
            target,
            ritual: Some(ritual),
            pillar,
        }));
    }

    fn set_beam(&self, beam: Option<Beam>) {
        let mut current = self.beam.lock().unwrap_or_else(PoisonError::into_inner);
        *current = beam;
        self.entity.set_synced_data(
            sculith_data::tracked_data::end_crystal::BEAM_TARGET,
            beam.map(|beam| beam.target),
        );
    }

    pub fn beam_target(&self) -> Option<BlockPos> {
        self.beam
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .map(|beam| beam.target)
    }

    // The ritual may have ended while this column was unloaded. Command
    // crystals have no ritual identity and keep their custom protection.
    fn check_restored_beam(&self) {
        let Some(beam) = *self.beam.lock().unwrap_or_else(PoisonError::into_inner) else {
            return;
        };
        let Some(id) = beam.ritual else {
            return;
        };
        let world = self.entity.world.load();
        if let Some(fight) = &world.dragon_fight {
            let state = match fight.try_lock() {
                Ok(fight) => fight,
                Err(TryLockError::Poisoned(error)) => error.into_inner(),
                Err(TryLockError::WouldBlock) => {
                    self.pending_ritual_check.store(true, Ordering::Release);
                    return;
                }
            };
            if state.is_respawning() && state.ritual_id == Some(id) {
                return;
            }
        }
        if beam.pillar {
            self.set_invulnerable(false);
        }
        self.set_beam(None);
    }

    fn maintain_fire(&self) {
        use crate::block::blocks::fire::{FireBlockBase, fire::FireBlock};
        use crate::plugin::api::events::block::block_ignite::BlockIgniteEvent;
        use sculith_data::Block;
        use sculith_world::world::BlockFlags;

        let world = self.entity.world.load();
        if world.dragon_fight.is_none() || self.entity.is_removed() {
            return;
        }
        let pos = self.entity.block_pos.load();
        let Some(old) = world.get_block_state_if_loaded(&pos) else {
            return;
        };
        if !old.is_air() || !world.is_open() {
            return;
        }
        let fire = if FireBlockBase::is_soul_fire(&world, &pos) {
            &Block::SOUL_FIRE
        } else {
            &Block::FIRE
        };
        if let Some(server) = world.server.upgrade()
            && server.plugin_manager.has_handlers::<BlockIgniteEvent>()
        {
            let mut event = BlockIgniteEvent::new(pos, fire, None);
            server.plugin_manager.fire_blocking(&server, &mut event);
            // A handler may move the crystal or replace the supporting block.
            if event.cancelled
                || !world.is_open()
                || self.entity.is_removed()
                || self.entity.block_pos.load() != pos
                || !std::sync::Arc::ptr_eq(&self.entity.world.load(), &world)
                || world.get_block_state_id_if_loaded(&pos) != Some(old.id)
                || FireBlockBase::get_fire_type(&world, &pos) != *fire
            {
                return;
            }
        }
        let state = if fire == &Block::SOUL_FIRE {
            fire.default_state.id
        } else {
            FireBlock.get_state_for_position(&world, fire, &pos)
        };
        let _ = world.set_block_state_if(&pos, state, BlockFlags::NOTIFY_ALL, |id| id == old.id);
    }

    pub fn set_invulnerable(&self, invulnerable: bool) {
        self.entity.set_invulnerable(invulnerable);
    }

    pub fn is_invulnerable(&self) -> bool {
        self.entity.invulnerable.load(Ordering::Relaxed)
    }
}

impl EntityBase for EndCrystalEntity {
    fn write_custom_nbt(&self, nbt: &mut NbtCompound) {
        nbt.put_bool("ShowBottom", self.show_bottom());
        if let Some(beam) = *self.beam.lock().unwrap_or_else(PoisonError::into_inner) {
            nbt.put("beam_target", block_pos_to_tag(beam.target));
            if let Some(id) = beam.ritual {
                nbt.put_uuid("sculith:ritual", id);
                nbt.put_bool("sculith:pillar", beam.pillar);
            }
        }
    }

    fn read_custom_nbt(&self, nbt: &NbtCompound) {
        self.set_show_bottom(nbt.get_bool("ShowBottom").unwrap_or(true));
        self.set_beam(Beam::read(nbt));
        self.check_restored_beam();
    }

    fn tick(&self, caller: &dyn EntityBase, server: &Server) {
        if self.pending_ritual_check.load(Ordering::Acquire)
            && self.pending_ritual_check.swap(false, Ordering::AcqRel)
        {
            self.check_restored_beam();
        }
        self.entity.tick(caller, server);
        self.maintain_fire();
    }

    fn entity_bedrock_spawn_metadata(&self) -> Option<SyncedActorDataList> {
        let mut metadata = SyncedActorDataList::new();
        metadata.set(
            entity_data_key::BLOCK_TARGET,
            MetadataValue::ItemPos(self.beam_target().unwrap_or(BlockPos::ZERO)),
        );
        Some(metadata)
    }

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
