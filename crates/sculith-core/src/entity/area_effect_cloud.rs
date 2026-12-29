use std::collections::{HashMap, hash_map::Entry};
use std::sync::{Arc, Mutex};

use crate::{
    entity::{Entity, EntityBase, projectile::owner::EntityReference},
    server::Server,
};
use sculith_data::{effect::StatusEffect, item::Item};
use sculith_nbt::compound::NbtCompound;
use sculith_protocol::bedrock::client::set_actor_data::{
    CSetActorData, MetadataValue, PropertySyncData, SyncedActorDataList, entity_data_key,
};
use sculith_protocol::codec::var_ulong::VarULong;

type EffectEntry = (&'static StatusEffect, i32, u8, bool, bool, bool);
use sculith_data::item_stack::ItemStack;

mod persistence;

#[derive(Clone)]
struct ParticleMeta {
    particle_id: sculith_protocol::codec::var_int::VarInt,
    data: Box<[u8]>,
}

impl sculith_protocol::java::client::play::MetadataSerializer for ParticleMeta {
    fn write_metadata(
        &self,
        writer: &mut impl std::io::Write,
        _version: &sculith_util::version::JavaMinecraftVersion,
    ) -> Result<(), sculith_protocol::ser::WritingError> {
        use sculith_protocol::ser::NetworkWriteExt;
        writer.write_var_int(&self.particle_id)?;
        writer.write_slice(&self.data)
    }
}

/// The effect cloud entity that is spawned where a lingering potion lands.
pub struct AreaEffectCloudEntity {
    pub entity: Entity,
    /// Stored potion item stack (may be empty) to read effects from.
    pub item_stack: Mutex<ItemStack>,
    /// Active potion effects as tuples: (`StatusEffect`, `duration_ticks`, `amplifier`, `ambient`, `show_particles`, `show_icon`)
    pub effects: Mutex<Vec<EffectEntry>>,
    pub radius: Mutex<f32>,
    pub duration: Mutex<i32>,
    pub age: Mutex<i32>,
    /// ticks between reapplications to the same entity
    pub reapplication_delay: Mutex<i32>,
    /// The first cloud age at which each runtime entity ID can be affected again.
    pub reapplication_map: Mutex<HashMap<i32, i32>>,
    /// linear radius change per tick
    pub radius_on_tick: Mutex<f32>,
    /// radius change when an entity is affected
    pub radius_on_use: Mutex<f32>,
    /// duration change (ticks) when an entity is affected
    pub duration_on_use: Mutex<i32>,
    /// ticks to wait before the cloud becomes active and applies effects (grace period)
    pub wait_time: Mutex<i32>,
    pub owner: EntityReference,
}

impl AreaEffectCloudEntity {
    pub const DRAGON_BREATH_RADIUS: f32 = 3.0;
    pub const DRAGON_BREATH_END_RADIUS: f32 = 7.0;
    pub const DRAGON_BREATH_DURATION: i32 = 600;
    const MAX_RADIUS: f32 = 32.0;
    const MINIMAL_RADIUS: f32 = 0.5;
    const EFFECT_INTERVAL: i32 = 5;

    #[allow(clippy::new_ret_no_self)]
    pub fn new(entity: Entity) -> Arc<dyn EntityBase> {
        Self::create(
            entity,
            ItemStack::new(0, &Item::GLASS_BOTTLE),
            Vec::new(),
            600,
            3.0,
            20,
            20,
            0.0,
            0,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn create(
        entity: Entity,
        item_stack: ItemStack,
        effects_in: Vec<EffectEntry>,
        duration_in: i32,
        radius_in: f32,
        reapplication_delay_in: i32,
        wait_time_in: i32,
        radius_on_use_in: f32,
        duration_on_use_in: i32,
    ) -> Arc<dyn EntityBase> {
        let mut cloud =
            Self::potion_cloud(entity, item_stack, effects_in, duration_in, radius_in, None);
        cloud.reapplication_delay = Mutex::new(reapplication_delay_in);
        cloud.wait_time = Mutex::new(wait_time_in);
        cloud.radius_on_use = Mutex::new(radius_on_use_in);
        cloud.duration_on_use = Mutex::new(duration_on_use_in);
        Arc::new(cloud)
    }

    pub(crate) fn lingering(
        entity: Entity,
        stack: ItemStack,
        effects: Vec<EffectEntry>,
        owner: Option<&Entity>,
    ) -> Arc<dyn EntityBase> {
        Arc::new(Self::potion_cloud(entity, stack, effects, 600, 3.0, owner))
    }

    fn potion_cloud(
        entity: Entity,
        stack: ItemStack,
        effects: Vec<EffectEntry>,
        duration: i32,
        radius: f32,
        owner: Option<&Entity>,
    ) -> Self {
        entity
            .no_physics
            .store(true, std::sync::atomic::Ordering::Relaxed);
        Self {
            entity,
            item_stack: Mutex::new(stack),
            effects: Mutex::new(effects),
            radius: Mutex::new(radius),
            duration: Mutex::new(duration),
            age: Mutex::new(0),
            reapplication_delay: Mutex::new(20),
            reapplication_map: Mutex::new(HashMap::new()),
            radius_on_tick: Mutex::new(-radius / (duration as f32).max(1.0)),
            radius_on_use: Mutex::new(-0.5),
            duration_on_use: Mutex::new(0),
            wait_time: Mutex::new(10),
            owner: EntityReference::new(owner),
        }
    }

    /// Creates a Dragon's Breath cloud matching `DragonFireball.onHit`:
    /// radius grows from `3.0` to `7.0` over `600` ticks and applies Instant Damage II.
    pub fn create_dragon_breath(entity: Entity, owner: Option<&Entity>) -> Arc<dyn EntityBase> {
        let radius_per_tick = (Self::DRAGON_BREATH_END_RADIUS - Self::DRAGON_BREATH_RADIUS)
            / Self::DRAGON_BREATH_DURATION as f32;
        Self::dragon_breath(
            entity,
            owner,
            Self::DRAGON_BREATH_RADIUS,
            Self::DRAGON_BREATH_DURATION,
            radius_per_tick,
            1,
        )
    }

    /// A perched dragon breathes a stationary cloud with Instant Damage I.
    pub(crate) fn create_perched_dragon_breath(
        entity: Entity,
        owner: &Entity,
    ) -> Arc<dyn EntityBase> {
        Self::dragon_breath(entity, Some(owner), 5.0, 200, 0.0, 0)
    }

    fn dragon_breath(
        entity: Entity,
        owner: Option<&Entity>,
        radius: f32,
        duration: i32,
        radius_per_tick: f32,
        amplifier: u8,
    ) -> Arc<dyn EntityBase> {
        entity
            .no_physics
            .store(true, std::sync::atomic::Ordering::Relaxed);
        Arc::new(Self {
            entity,
            item_stack: Mutex::new(ItemStack::new(0, &sculith_data::item::Item::DRAGON_BREATH)),
            effects: Mutex::new(vec![(
                &StatusEffect::INSTANT_DAMAGE,
                1,
                amplifier,
                false,
                true,
                true,
            )]),
            radius: Mutex::new(radius),
            duration: Mutex::new(duration),
            age: Mutex::new(0),
            reapplication_delay: Mutex::new(20),
            reapplication_map: Mutex::new(HashMap::new()),
            radius_on_tick: Mutex::new(radius_per_tick),
            radius_on_use: Mutex::new(0.0),
            duration_on_use: Mutex::new(0),
            wait_time: Mutex::new(20),
            owner: EntityReference::new(owner),
        })
    }

    fn remaining_times(&self) -> (i32, i32) {
        let age = *self
            .age
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let wait = *self
            .wait_time
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let duration = *self
            .duration
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // A new viewer starts its local clock at zero. Preserve both the
        // remaining delay and the remaining active lifetime after that delay.
        let active_ticks = age.saturating_sub(wait).max(0);
        let remaining = if duration == -1 {
            i32::MAX
        } else {
            duration.saturating_sub(active_ticks).max(0)
        };
        (wait.saturating_sub(age).max(0), remaining)
    }

    fn is_dragon_breath(&self) -> bool {
        self.item_stack
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .item
            .id
            == Item::DRAGON_BREATH.id
    }

    fn write_bedrock_radius(data: &mut SyncedActorDataList, radius: f32) {
        data.set(entity_data_key::DATA_RADIUS, MetadataValue::Float(radius));
        data.set(entity_data_key::WIDTH, MetadataValue::Float(radius * 2.0));
    }

    fn sync_radius(&self, radius: f32, notify_bedrock: bool) {
        // Keep the half-block-high hitbox in the spatial index. Batch its
        // Bedrock width with the radius instead of sending two size packets.
        let width = radius * 2.0;
        if self.entity.width() != width {
            let _motion = self.entity.hold_actor_motion();
            let mut dimensions = Entity::type_dimensions(self.entity.entity_type);
            dimensions.width = width;
            self.entity.default_dimensions.store(Some(dimensions));
            self.entity.refresh_dimensions_into(None);
        }
        self.entity.set_synced_data(
            sculith_data::tracked_data::area_effect_cloud::RADIUS,
            radius,
        );
        if notify_bedrock {
            let mut data = SyncedActorDataList::new();
            Self::write_bedrock_radius(&mut data, radius);
            self.send_bedrock_actor_data(data);
        }
    }

    fn change_radius(&self, delta: f32, notify_bedrock: bool) -> bool {
        let radius = {
            let mut current = self
                .radius
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            *current = (*current + delta).min(Self::MAX_RADIUS);
            *current
        };
        if radius < Self::MINIMAL_RADIUS {
            return false;
        }
        // Bottle collection can shrink a stationary cloud between ticks.
        if delta != 0.0 || self.entity.width() != radius * 2.0 {
            self.sync_radius(radius, notify_bedrock || delta == 0.0);
        }
        true
    }

    fn after_application(&self) -> bool {
        let radius_change = *self
            .radius_on_use
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if radius_change != 0.0 && !self.change_radius(radius_change, true) {
            return false;
        }
        let duration_change = *self
            .duration_on_use
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if duration_change != 0 {
            let mut duration = self
                .duration
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if *duration != -1 {
                *duration = duration.saturating_add(duration_change);
                return *duration > 0;
            }
        }
        true
    }

    fn potion_duration_scale(&self) -> f32 {
        let stack = self
            .item_stack
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // Older worlds only recorded the item marker. Creeper clouds also
        // use a lingering potion with a zero count.
        let default = if stack.item == &Item::LINGERING_POTION {
            0.25
        } else {
            1.0
        };
        stack
            .get_data_component::<sculith_data::data_component_impl::PotionDurationScaleImpl>()
            .map(|component| component.scale)
            .filter(|scale| scale.is_finite() && *scale >= 0.0)
            .unwrap_or(default)
    }

    fn in_range(&self, target: &Entity) -> bool {
        let radius = *self
            .radius
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let delta = target.pos.load() - self.entity.pos.load();
        delta.x.mul_add(delta.x, delta.z * delta.z) <= f64::from(radius * radius)
            && self
                .entity
                .bounding_box
                .load()
                .intersects(&target.bounding_box.load())
    }

    /// Predict the recipients in traversal order before a plugin filters them.
    /// No radius, duration or cooldown is spent until the callback returns.
    fn pulse_ids(&self, targets: &[Arc<dyn EntityBase>]) -> Vec<i32> {
        use std::sync::PoisonError;

        let mut radius = *self.radius.lock().unwrap_or_else(PoisonError::into_inner);
        let mut duration = *self.duration.lock().unwrap_or_else(PoisonError::into_inner);
        let radius_cost = *self
            .radius_on_use
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let duration_cost = *self
            .duration_on_use
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let center = self.entity.pos.load();
        let mut ids = Vec::with_capacity(targets.len());
        for actor in targets {
            let target = actor.get_entity();
            let delta = target.pos.load() - center;
            if delta.x.mul_add(delta.x, delta.z * delta.z) > f64::from(radius * radius) {
                continue;
            }
            ids.push(target.entity_id);
            radius = (radius + radius_cost).min(Self::MAX_RADIUS);
            if radius < Self::MINIMAL_RADIUS {
                break;
            }
            if duration != -1 && duration_cost != 0 {
                duration = duration.saturating_add(duration_cost);
                if duration <= 0 {
                    break;
                }
            }
        }
        ids
    }

    fn pulse_targets(
        &self,
        world: &crate::world::World,
        effects: &[EffectEntry],
    ) -> Vec<Arc<dyn EntityBase>> {
        use crate::plugin::api::events::entity::area_effect_cloud_apply::AreaEffectCloudApplyEvent;
        use sculith_data::entity::EntityType;

        let mut targets = world.get_all_at_box(&self.entity.bounding_box.load());
        targets.retain(|actor| {
            let target = actor.get_entity();
            target.entity_type != &EntityType::ENDER_DRAGON
                && target.entity_type != &EntityType::ARMOR_STAND
                && !target.is_removed()
                && !actor.is_spectator()
                && self.in_range(target)
                && actor.get_living_entity().is_some_and(|living| {
                    // Effects may be refreshed even when already present.
                    living.is_alive()
                        && effects
                            .iter()
                            .any(|(effect, ..)| living.can_be_affected_by(effect))
                })
        });
        {
            let cooldowns = self
                .reapplication_map
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            targets.retain(|actor| !cooldowns.contains_key(&actor.get_entity().entity_id))
        };
        if !targets.is_empty()
            && let Some(server) = world.server.upgrade()
            && let Some(event) = server.plugin_manager.fire_blocking_lazy(&server, || {
                AreaEffectCloudApplyEvent::new(self.entity.entity_id, self.pulse_ids(&targets))
            })
        {
            if event.cancelled || self.entity.is_removed() {
                return Vec::new();
            }
            let allowed: std::collections::HashSet<_> =
                event.affected_entities.into_iter().collect();
            targets.retain(|actor| {
                let id = actor.get_entity().entity_id;
                allowed.contains(&id)
                    && world
                        .get_entity_by_id(id)
                        .is_some_and(|live| Arc::ptr_eq(&live, actor))
            });
        }
        targets
    }

    fn apply_effects(&self, age: i32) {
        self.reapplication_map
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .retain(|_, next| *next > age);
        let effects = self
            .effects
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if effects.is_empty() {
            return;
        }

        let world = self.entity.world.load();
        let targets = self.pulse_targets(&world, &effects);
        if targets.is_empty() {
            return;
        }
        let duration_scale = self.potion_duration_scale();
        let owner = self.owner.get(&world);
        for candidate in targets {
            let Some(living) = candidate.get_living_entity() else {
                continue;
            };
            let base = candidate.get_entity();
            // The callback can move a target and each application may shrink
            // the disk before the next target is reached.
            if base.is_removed()
                || !living.is_alive()
                || candidate.is_spectator()
                || !self.in_range(base)
            {
                continue;
            }

            let delay = *self
                .reapplication_delay
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            {
                let mut cooldowns = self
                    .reapplication_map
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let Entry::Vacant(entry) = cooldowns.entry(base.entity_id) else {
                    continue;
                };
                entry.insert(age.saturating_add(delay))
            };

            // The cloud source supplies half-strength instant effects at
            // every point in the disk. Only splash potions attenuate by range.
            crate::item::potion::PotionContents::apply_cloud_to(
                living,
                &effects,
                duration_scale,
                crate::entity::living::EffectSource {
                    direct: self,
                    owner: owner.as_deref(),
                },
            );
            if !self.after_application() {
                self.entity.remove();
                return;
            }
        }
    }

    fn bedrock_argb_color(&self) -> i32 {
        let stack = self
            .item_stack
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let effects = self
            .effects
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let rgb = crate::item::potion::PotionContents::blend_color(&stack, &effects);
        crate::item::potion::PotionContents::to_bedrock_argb(rgb)
    }

    fn send_bedrock_actor_data(&self, actor_data: SyncedActorDataList) {
        let world = self.entity.world.load();
        let tick = world.get_world_age().max(0) as u64;
        let packet = CSetActorData {
            target_runtime_id: VarULong(self.entity.entity_id as u64),
            actor_data,
            synced_properties: PropertySyncData::default(),
            tick: VarULong(tick),
        };
        world.send_to_tracking_players_bedrock(&self.entity, &packet);
    }
}

impl EntityBase for AreaEffectCloudEntity {
    fn write_custom_nbt(&self, nbt: &mut NbtCompound) {
        self.save_cloud(nbt);
    }

    fn read_custom_nbt(&self, nbt: &NbtCompound) {
        self.restore_cloud(nbt);
    }

    fn init_data_tracker(&self) {
        // Send initial radius and particle (color) so clients render correctly
        let radius = *self
            .radius
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let color = self.bedrock_argb_color();

        let meta = if self.is_dragon_breath() {
            ParticleMeta {
                particle_id: sculith_protocol::codec::var_int::VarInt(
                    sculith_data::particle::Particle::DragonBreath as i32,
                ),
                data: Box::new(1.0f32.to_be_bytes()),
            }
        } else {
            // Build raw particle option bytes for ENTITY_EFFECT
            let data_bytes = color.to_be_bytes();
            ParticleMeta {
                particle_id: sculith_protocol::codec::var_int::VarInt(
                    sculith_data::particle::Particle::EntityEffect as i32,
                ),
                data: Box::new(data_bytes),
            }
        };

        self.entity.set_synced_data(
            sculith_data::tracked_data::area_effect_cloud::PARTICLE,
            meta,
        );

        self.sync_radius(radius, false);
        self.entity.set_synced_data(
            sculith_data::tracked_data::area_effect_cloud::WAITING,
            self.remaining_times().0 > 0,
        );
    }

    fn entity_bedrock_spawn_metadata(&self) -> Option<SyncedActorDataList> {
        let radius = *self
            .radius
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let color = self.bedrock_argb_color();
        let mut meta = SyncedActorDataList::new();
        Self::write_bedrock_radius(&mut meta, radius);
        let (wait, duration) = self.remaining_times();
        // Cloudburst's codecs for 2225 and 2259 use signed integer ticks for both.
        meta.set(entity_data_key::DATA_WAITING, MetadataValue::Int(wait));
        meta.set(entity_data_key::DATA_DURATION, MetadataValue::Int(duration));
        if self.is_dragon_breath() {
            meta.set(
                entity_data_key::DATA_PARTICLE,
                MetadataValue::Int(super::particles::BEDROCK_DRAGON_BREATH),
            );
        }
        // Radius changes are authoritative on the server.
        meta.set(
            entity_data_key::DATA_CHANGE_RATE,
            MetadataValue::Float(f32::from_bits(1)),
        );
        meta.set(
            entity_data_key::DATA_CHANGE_ON_PICKUP,
            MetadataValue::Float(f32::from_bits(1)),
        );
        meta.set(entity_data_key::EFFECT_COLOR, MetadataValue::Int(color));
        meta.set(entity_data_key::EFFECT_AMBIENCE, MetadataValue::Byte(0));
        Some(meta)
    }

    fn tick(&self, _caller: &dyn EntityBase, _server: &Server) {
        let age = {
            let mut age = self
                .age
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            *age = age.saturating_add(1);
            *age
        };
        let duration = *self
            .duration
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let wait_time = *self
            .wait_time
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if duration != -1 && age >= wait_time.saturating_add(duration) {
            self.entity.remove();
            return;
        }
        if age < wait_time {
            return;
        }
        if age == wait_time {
            self.entity.set_synced_data(
                sculith_data::tracked_data::area_effect_cloud::WAITING,
                false,
            );
            let mut actor_data = SyncedActorDataList::new();
            actor_data.set(entity_data_key::DATA_WAITING, MetadataValue::Int(0));
            self.send_bedrock_actor_data(actor_data);
        }

        let pulse = age % Self::EFFECT_INTERVAL == 0;
        let delta = *self
            .radius_on_tick
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !self.change_radius(delta, pulse) {
            self.entity.remove();
        } else if pulse {
            self.apply_effects(age);
        }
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
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::net::bedrock::mixed_block_session;
    use sculith_data::entity::EntityType;
    use sculith_util::math::vector3::Vector3;
    use std::sync::PoisonError;

    #[tokio::test]
    async fn cloud_callbacks_see_the_reachable_disk_before_any_cost_is_charged()
    -> Result<(), Box<dyn std::error::Error>> {
        let folder = tempfile::tempdir()?;
        crate::content::install_for_test(&folder)?;
        let (_server, world, [bedrock, java], client) = mixed_block_session(&folder).await;
        let center = Vector3::new(8.5, 65.0, 8.5);
        let cloud = AreaEffectCloudEntity::potion_cloud(
            Entity::new(world.clone(), center, &EntityType::AREA_EFFECT_CLOUD),
            ItemStack::new(1, &Item::LINGERING_POTION),
            Vec::new(),
            600,
            3.0,
            None,
        );
        bedrock.get_entity().set_pos(center);
        java.get_entity().set_pos(center.add_raw(2.8, 0.0, 0.0));
        let mut targets: [Arc<dyn EntityBase>; 2] = [bedrock.clone(), java.clone()];
        assert_eq!(cloud.pulse_ids(&targets), [bedrock.entity_id()]);
        targets.reverse();
        assert_eq!(
            cloud.pulse_ids(&targets),
            [java.entity_id(), bedrock.entity_id()]
        );
        *cloud
            .duration_on_use
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = -600;
        assert_eq!(cloud.pulse_ids(&targets), [java.entity_id()]);
        assert_eq!(
            *cloud.radius.lock().unwrap_or_else(PoisonError::into_inner),
            3.0
        );
        assert_eq!(
            *cloud
                .duration
                .lock()
                .unwrap_or_else(PoisonError::into_inner),
            600
        );
        client.close().await;
        world.level.shutdown().await;
        Ok(())
    }
}
