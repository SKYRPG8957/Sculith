use crate::entity::projectile::owner::ProjectileOwner;
use std::sync::atomic::Ordering::Relaxed;
use std::sync::{Arc, RwLock};

use crate::{
    entity::{
        Entity, EntityBase,
        projectile::{ProjectileHit, ThrownItemEntity},
    },
    server::Server,
    world::World,
};
use sculith_data::{
    Block, Property,
    data_component_impl::{PotionContentsImpl, PotionDurationScaleImpl},
    entity::EntityType,
    game_event::GameEvent,
    item_stack::ItemStack,
    potion::Potion,
    sound::{Sound, SoundCategory},
    tag::{self, Taggable},
    world::WorldEvent,
};
use sculith_protocol::bedrock::client::level_event::{CLevelEvent, LevelEvent};
use sculith_protocol::bedrock::client::set_actor_data::{
    MetadataValue, SyncedActorDataList, entity_data_key,
};
use sculith_protocol::codec::var_int::VarInt;
use sculith_protocol::java::client::play::CWorldEvent;
use sculith_util::math::vector3::Vector3;
use sculith_util::math::{boundingbox::BoundingBox, vector2::Vector2};
use sculith_util::math::{position::BlockPos, vector2::to_chunk_pos};
use sculith_world::world::BlockFlags;

const GRAVITY: f64 = 0.05;

pub struct SplashPotionEntity {
    pub thrown: ThrownItemEntity,
    pub item_stack: RwLock<ItemStack>,
}

impl SplashPotionEntity {
    pub fn new(entity: Entity) -> Self {
        entity.set_velocity(Vector3::new(0.0, 0.1, 0.0));
        let thrown = ThrownItemEntity {
            entity,
            owner: ProjectileOwner::none(),
            gravity: GRAVITY,
        };

        Self {
            thrown,
            item_stack: RwLock::new(ItemStack::new(1, &sculith_data::item::Item::SPLASH_POTION)),
        }
    }

    pub fn new_shot(entity: Entity, shooter: &Entity) -> Self {
        let thrown = ThrownItemEntity::new(entity, shooter, GRAVITY);
        thrown.entity.set_velocity(Vector3::new(0.0, 0.1, 0.0));
        Self {
            thrown,
            item_stack: RwLock::new(ItemStack::new(1, &sculith_data::item::Item::SPLASH_POTION)),
        }
    }

    pub fn set_item_stack(&self, item_stack: ItemStack) {
        let mut write = self
            .item_stack
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *write = item_stack;
    }

    pub fn hurts_water_sensitive_entities(&self) -> bool {
        let stack = self
            .item_stack
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        plain_potion(&stack).is_some_and(|potion| {
            tagged(
                potion,
                tag::Potion::MINECRAFT_HURTS_WATER_SENSITIVE_ENTITIES,
            )
        })
    }
}

fn plain_potion(stack: &ItemStack) -> Option<&'static Potion> {
    let contents = stack.get_data_component::<PotionContentsImpl>()?;
    if !contents.custom_effects.is_empty() {
        return None;
    }
    Potion::from_id(u8::try_from(contents.potion_id?).ok()?)
}

fn tagged(potion: &Potion, (names, ids): tag::Tag) -> bool {
    names.contains(&potion.name) || ids.contains(&u16::from(potion.id))
}

fn douse(world: &Arc<World>, pos: BlockPos) {
    let (block, state) = world.get_block_and_state(&pos);
    if block.has_tag(&tag::Block::MINECRAFT_FIRE) {
        world.set_block_state(&pos, Block::AIR.default_state.id, BlockFlags::NOTIFY_ALL);
        return;
    }
    let campfire = block.has_tag(&tag::Block::MINECRAFT_CAMPFIRES);
    if !campfire
        && !block.has_tag(&tag::Block::MINECRAFT_CANDLES)
        && !block.has_tag(&tag::Block::MINECRAFT_CANDLE_CAKES)
    {
        return;
    }
    let Some(properties) = block.properties(state.id) else {
        return;
    };
    let mut properties = properties.to_props();
    let Some(lit) = properties
        .iter_mut()
        .find(|p| matches!(p, Property::Lit(true)))
    else {
        return;
    };
    *lit = Property::Lit(false);
    let unlit = block.from_properties(&properties).to_state_id(block);
    world.set_block_state(&pos, unlit, BlockFlags::NOTIFY_ALL);
    if campfire {
        world.sync_world_event(WorldEvent::SoundExtinguishFire, pos, 0);
    } else {
        world.play_sound(
            Sound::BlockCandleExtinguish,
            SoundCategory::Blocks,
            &pos.to_centered_f64(),
        );
    }
    world.emit_game_event(GameEvent::BlockChange.name(), pos.to_centered_f64());
}

fn impact_box(projectile: &Entity, hit: Vector3<f64>) -> BoundingBox {
    projectile
        .bounding_box
        .load()
        .shift(hit - projectile.pos.load())
}

/// Both thrown variants use the same block face and entity query. Water is
/// measured from the actor's feet, while potion effects use bounding boxes.
fn apply_water_impact(source: &dyn EntityBase, hit: &ProjectileHit, stack: &ItemStack) {
    let Some(potion) = plain_potion(stack) else {
        return;
    };
    let projectile = source.get_entity();
    let world = projectile.world.load();
    if tagged(potion, tag::Potion::MINECRAFT_DOUSES_FIRE)
        && let ProjectileHit::Block {
            pos,
            face,
            world_border: false,
            ..
        } = hit
    {
        let center = pos.offset(face.to_offset());
        for target in [
            center,
            *pos,
            center.north(),
            center.south(),
            center.east(),
            center.west(),
        ] {
            douse(&world, target);
        }
    }
    let hurts = tagged(
        potion,
        tag::Potion::MINECRAFT_HURTS_WATER_SENSITIVE_ENTITIES,
    );
    let extinguishes = tagged(potion, tag::Potion::MINECRAFT_EXTINGUISHES_ENTITIES);
    let rehydrates = tagged(potion, tag::Potion::MINECRAFT_REHYDRATES_AXOLOTLS);
    if !hurts && !extinguishes && !rehydrates {
        return;
    }
    let owner = source
        .get_projectile_owner()
        .and_then(|owner| owner.get(&world));
    let position = hit.hit_pos();
    let area = impact_box(projectile, position).expand(4.0, 2.0, 4.0);
    for target in world.get_all_at_box(&area) {
        let Some(living) = target.get_living_entity() else {
            continue;
        };
        if target.is_spectator() || !living.is_alive() {
            continue;
        }
        let actor = target.get_entity();
        if rehydrates && actor.entity_type == &EntityType::AXOLOTL {
            let air = actor.air_supply.load(Relaxed).saturating_add(1800);
            actor.set_air_supply(air.min(target.get_max_air_supply()));
        }
        if actor.pos.load().squared_distance_to_vec(&position) >= 16.0 {
            continue;
        }
        if hurts && target.is_sensitive_to_water() {
            target.damage_with_context(
                target.as_ref(),
                1.0,
                sculith_data::damage::DamageType::INDIRECT_MAGIC,
                None,
                Some(source),
                owner.as_deref(),
            );
        }
        if extinguishes && living.is_alive() && actor.is_on_fire() {
            actor.extinguish();
            actor.set_on_fire(false);
        }
    }
}

pub(super) fn broadcast_impact(
    source: &dyn EntityBase,
    hit: &ProjectileHit,
    stack: &ItemStack,
    effects: &[(
        &'static sculith_data::effect::StatusEffect,
        i32,
        u8,
        bool,
        bool,
        bool,
    )],
) -> BlockPos {
    let world = source.get_entity().world.load();
    let hit_pos = hit.hit_pos();
    apply_water_impact(source, hit, stack);

    world.send_entity_status(
        source.get_entity(),
        sculith_data::entity::EntityStatus::Death,
        sculith_protocol::bedrock::server::actor_event::ActorEventID::Death,
    );

    let color = crate::item::potion::PotionContents::blend_color(stack, effects);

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
    let bedrock_splash = CLevelEvent {
        event_id: VarInt(LevelEvent::ParticlesPotionSplash as i32),
        position: hit_pos.to_f32_lossy(),
        data: VarInt(crate::item::potion::PotionContents::to_bedrock_argb(color)),
    };
    world.broadcast_to_chunk_editioned(
        to_chunk_pos(&Vector2::new(block_pos.0.x, block_pos.0.z)),
        &CWorldEvent::new(event_id, block_pos, color, false),
        &bedrock_splash,
    );
    block_pos
}

impl EntityBase for SplashPotionEntity {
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

        // Sync the item stack
        entity.set_synced_data(
            sculith_data::tracked_data::splash_potion::ITEM_STACK,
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

    fn on_hit(&self, hit: ProjectileHit) {
        let world = self.get_entity().world.load();
        let hit_pos = hit.hit_pos();

        let stack = self
            .item_stack
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let effects =
            crate::item::potion::PotionContents::effects_for_pack(&stack, world.full_vanilla);
        let block_pos = broadcast_impact(self, &hit, &stack, &effects);
        if effects.is_empty() {
            return;
        }
        let projectile = self.get_entity();
        let bounds = impact_box(projectile, hit_pos);
        let area = bounds.expand(4.0, 2.0, 4.0);
        let margin = super::compute_margin(projectile);
        let mut affected = Vec::new();
        for candidate in world.get_all_at_box(&area) {
            let actor = candidate.get_entity();
            let Some(living) = candidate.get_living_entity() else {
                continue;
            };
            if candidate.is_spectator()
                || !living.is_alive()
                || actor.entity_type == &EntityType::ARMOR_STAND
                || actor.entity_type == &EntityType::ENDER_DRAGON
            {
                continue;
            }
            let target = actor.bounding_box.load().expand_all(margin);
            // Clamp independently on each axis so overlapping boxes have zero distance.
            let distance = bounds.squared_magnitude(target.closest_point_to(bounds.get_center()));
            if distance < 16.0 {
                affected.push((candidate, 1.0 - distance.sqrt() / 4.0));
            }
        }

        if let Some(server) = world.server.upgrade()
            && let Some(event) = server.plugin_manager.fire_blocking_lazy(&server, || {
                use crate::plugin::api::events::entity::potion_splash::PotionSplashEvent;
                let ids = affected
                    .iter()
                    .map(|(actor, _)| actor.get_entity().entity_id)
                    .collect();
                PotionSplashEvent::new(
                    self.get_entity().entity_id,
                    block_pos,
                    stack.item.registry_key.to_string(),
                    ids,
                )
            })
        {
            if event.cancelled {
                return;
            }
            let allowed: std::collections::HashSet<_> =
                event.affected_entities.into_iter().collect();
            affected.retain(|(actor, _)| allowed.contains(&actor.get_entity().entity_id));
        }

        let duration_scale = stack
            .get_data_component::<PotionDurationScaleImpl>()
            .map_or(1.0, |component| component.scale);
        let owner = self.thrown.owner.get(&world);
        for (cand, scale) in affected {
            if let Some(living) = cand.get_living_entity() {
                crate::item::potion::PotionContents::apply_splash_to(
                    living,
                    &effects,
                    scale,
                    duration_scale,
                    crate::entity::living::EffectSource {
                        direct: self,
                        owner: owner.as_deref(),
                    },
                );
            }
        }
    }
}

#[cfg(test)]
mod tests;
