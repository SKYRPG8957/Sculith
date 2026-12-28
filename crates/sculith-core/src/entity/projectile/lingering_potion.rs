use crate::entity::projectile::owner::ProjectileOwner;
use std::sync::RwLock;

use crate::entity::projectile::splash_potion::apply_water_impact;
use crate::{
    entity::{Entity, EntityBase, projectile::ThrownItemEntity},
    server::Server,
};
use sculith_data::entity::EntityStatus;
use sculith_data::item_stack::ItemStack;
use sculith_protocol::bedrock::client::level_event::{CLevelEvent, LevelEvent};
use sculith_protocol::bedrock::client::set_actor_data::{
    MetadataValue, SyncedActorDataList, entity_data_flag, entity_data_key,
};
use sculith_protocol::bedrock::server::actor_event::ActorEventID;
use sculith_protocol::codec::var_int::VarInt;
use sculith_protocol::java::client::play::CWorldEvent;
use sculith_util::math::position::BlockPos;
use sculith_util::math::vector2::{Vector2, to_chunk_pos};
use sculith_util::math::vector3::Vector3;
use uuid::Uuid;

const GRAVITY: f64 = 0.05;

pub struct LingeringPotionEntity {
    pub thrown: ThrownItemEntity,
    pub item_stack: RwLock<ItemStack>,
}

impl LingeringPotionEntity {
    pub fn new(entity: Entity) -> Self {
        entity.set_velocity(Vector3::new(0.0, 0.1, 0.0));
        let thrown = ThrownItemEntity {
            entity,
            owner: ProjectileOwner::none(),
            gravity: GRAVITY,
        };

        Self {
            thrown,
            item_stack: RwLock::new(ItemStack::new(
                1,
                &sculith_data::item::Item::LINGERING_POTION,
            )),
        }
    }

    pub fn new_shot(entity: Entity, shooter: &Entity) -> Self {
        let thrown = ThrownItemEntity::new(entity, shooter, GRAVITY);
        thrown.entity.set_velocity(Vector3::new(0.0, 0.1, 0.0));
        Self {
            thrown,
            item_stack: RwLock::new(ItemStack::new(
                1,
                &sculith_data::item::Item::LINGERING_POTION,
            )),
        }
    }

    pub fn set_item_stack(&self, item_stack: ItemStack) {
        let mut write = self
            .item_stack
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *write = item_stack;
    }
}

impl EntityBase for LingeringPotionEntity {
    fn hurt_knockback_direction(&self, hurt: &Entity) -> Option<(f64, f64)> {
        super::knockback_away_from(self.get_entity(), hurt)
    }

    fn get_projectile_owner(&self) -> Option<&ProjectileOwner> {
        Some(&self.thrown.owner)
    }

    fn init_data_tracker(&self) {
        let entity = self.get_entity();
        let stack = self
            .item_stack
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        // Sync the item stack so the client renders the correct potion type
        entity.set_synced_data(
            sculith_data::tracked_data::lingering_potion::ITEM_STACK,
            sculith_protocol::codec::item_stack_seralizer::ItemStackSerializer::from(stack.clone()),
        );
    }

    fn entity_bedrock_spawn_metadata(&self) -> Option<SyncedActorDataList> {
        let stack = self
            .item_stack
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let aux = crate::item::potion::PotionContents::bedrock_potion_aux(&stack).unwrap_or(0);
        let mut meta = SyncedActorDataList::new();
        meta.set(entity_data_key::AUX_VALUE_DATA, MetadataValue::Short(aux));
        meta.set_actor_flag(entity_data_flag::LINGERING, true);
        Some(meta)
    }

    fn tick(&self, caller: &dyn EntityBase, server: &Server) {
        self.thrown.process_tick(caller, server);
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

    fn on_hit(&self, hit: crate::entity::projectile::ProjectileHit) {
        let world = self.get_entity().world.load();
        let hit_pos = hit.hit_pos();

        // Read stored item stack and compute potion effects
        let stack = self
            .item_stack
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();

        // Play impact particles
        world.send_entity_status(self.get_entity(), EntityStatus::Death, ActorEventID::Death);

        let effects =
            crate::item::potion::PotionContents::effects_for_pack(&stack, world.full_vanilla);
        let color = crate::item::potion::PotionContents::blend_color(&stack, &effects);
        let has_instant = effects.iter().any(|(e, _, _, _, _, _)| {
            e.id == sculith_data::effect::StatusEffect::INSTANT_DAMAGE.id
                || e.id == sculith_data::effect::StatusEffect::INSTANT_HEALTH.id
        });
        let event_id = if has_instant { 2007 } else { 2002 };
        let block_pos = BlockPos(Vector3::new(
            hit_pos.x.floor() as i32,
            hit_pos.y.floor() as i32,
            hit_pos.z.floor() as i32,
        ));
        let chunk_pos = to_chunk_pos(&Vector2::new(block_pos.0.x, block_pos.0.z));
        let bedrock_splash = CLevelEvent {
            event_id: VarInt(LevelEvent::ParticlesPotionSplash as i32),
            position: hit_pos.to_f32_lossy(),
            data: VarInt(crate::item::potion::PotionContents::to_bedrock_argb(color)),
        };
        world.broadcast_to_chunk_editioned(
            chunk_pos,
            &CWorldEvent::new(event_id, block_pos, color, false),
            &bedrock_splash,
        );

        apply_water_impact(self, &hit, &stack);
        if effects.is_empty() {
            return;
        }

        if let Some(server) = world.server.upgrade() {
            let mut event = crate::plugin::api::events::entity::lingering_potion_splash::LingeringPotionSplashEvent::new(
                self.get_entity().entity_id,
                block_pos,
                stack.item.registry_key.to_string(),
            );
            server.plugin_manager.fire_blocking(&server, &mut event);
            if event.cancelled {
                return;
            }
        }

        // A direct hit centers the cloud at the victim's feet. The
        // particles still mark the projectile's point of impact.
        let origin = match &hit {
            crate::entity::projectile::ProjectileHit::Entity { entity, .. } => {
                entity.get_entity().pos.load()
            }
            _ => hit_pos,
        };
        let cloud_entity = crate::entity::Entity::from_uuid(
            Uuid::new_v4(),
            world.clone(),
            origin,
            &sculith_data::entity::EntityType::AREA_EFFECT_CLOUD,
        );
        let shooter = self.thrown.owner.get(&world);
        let owner = shooter
            .as_deref()
            .and_then(EntityBase::get_living_entity)
            .map(|living| &living.entity);
        let cloud = crate::entity::area_effect_cloud::AreaEffectCloudEntity::lingering(
            cloud_entity, stack, effects, owner,
        );
        world.spawn_entity(cloud);
    }
}
