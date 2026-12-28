use std::collections::HashMap;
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
use sculith_util::math::boundingbox::BoundingBox;
use sculith_util::math::vector3::Vector3;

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
    /// map of `entity_id` -> ticks remaining until that entity can be affected again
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

    #[allow(clippy::new_ret_no_self)]
    pub fn new(entity: Entity) -> Arc<dyn EntityBase> {
        entity
            .no_physics
            .store(true, std::sync::atomic::Ordering::Relaxed);
        let cloud = Self {
            entity,
            item_stack: Mutex::new(ItemStack::new(0, &sculith_data::item::Item::GLASS_BOTTLE)),
            effects: Mutex::new(Vec::new()),
            radius: Mutex::new(3.0),
            duration: Mutex::new(600), // default for lingering potions
            age: Mutex::new(0),
            reapplication_delay: Mutex::new(20),
            reapplication_map: Mutex::new(HashMap::new()),
            radius_on_tick: Mutex::new(-3.0 / 600.0), // default for lingering potions
            radius_on_use: Mutex::new(0.0),
            duration_on_use: Mutex::new(0),
            wait_time: Mutex::new(20),
            owner: EntityReference::none(),
        };

        Arc::new(cloud)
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
        entity
            .no_physics
            .store(true, std::sync::atomic::Ordering::Relaxed);
        let cloud = Self {
            entity,
            item_stack: Mutex::new(item_stack),
            effects: Mutex::new(effects_in),
            radius: Mutex::new(radius_in),
            duration: Mutex::new(duration_in),
            age: Mutex::new(0),
            reapplication_delay: Mutex::new(reapplication_delay_in),
            reapplication_map: Mutex::new(HashMap::new()),
            radius_on_tick: Mutex::new(-radius_in / (duration_in as f32).max(1.0)),
            radius_on_use: Mutex::new(radius_on_use_in),
            duration_on_use: Mutex::new(duration_on_use_in),
            wait_time: Mutex::new(wait_time_in),
            owner: EntityReference::none(),
        };

        Arc::new(cloud)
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

    fn is_waiting(&self) -> bool {
        let age = *self
            .age
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let wait = *self
            .wait_time
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        age < wait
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
        let is_dragon_breath = self
            .item_stack
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .item
            .id
            == Item::DRAGON_BREATH.id;
        let color = self.bedrock_argb_color();

        let meta = if is_dragon_breath {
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

        self.entity.set_synced_data(
            sculith_data::tracked_data::area_effect_cloud::RADIUS,
            radius,
        );

        self.entity.set_synced_data(
            sculith_data::tracked_data::area_effect_cloud::WAITING,
            self.is_waiting(),
        );
    }

    fn entity_bedrock_spawn_metadata(&self) -> Option<SyncedActorDataList> {
        let radius = *self
            .radius
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let color = self.bedrock_argb_color();
        let mut meta = SyncedActorDataList::new();
        meta.set(entity_data_key::DATA_RADIUS, MetadataValue::Float(radius));
        meta.set(
            entity_data_key::DATA_WAITING,
            MetadataValue::Byte(i8::from(self.is_waiting())),
        );
        // 서버가 반경 축소와 수명을 직접 제어하므로 클라이언트 자동 축소를 비활성화한다.
        meta.set(entity_data_key::DATA_DURATION, MetadataValue::Int(i32::MAX));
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

    #[allow(clippy::too_many_lines)]
    #[allow(clippy::semicolon_outside_block)]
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
        if age > duration {
            self.entity.remove();
            return;
        }
        let wait_time = *self
            .wait_time
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        // When the waiting period ends, notify clients so they render full particles
        if age == wait_time && wait_time > 0 {
            self.entity.set_synced_data(
                sculith_data::tracked_data::area_effect_cloud::WAITING,
                false,
            );
            let mut actor_data = SyncedActorDataList::new();
            actor_data.set(entity_data_key::DATA_WAITING, MetadataValue::Byte(0));
            self.send_bedrock_actor_data(actor_data);
        }

        if age < wait_time {
            // Respect waiting/grace period
            return;
        }

        // Update radius
        {
            let mut radius = self
                .radius
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let delta = *self
                .radius_on_tick
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            *radius = (*radius + delta).min(Self::MAX_RADIUS);
            let current_radius = *radius;
            if current_radius < Self::MINIMAL_RADIUS {
                self.entity.remove();
                return;
            }

            // Send new radius
            drop(radius);
            self.entity.set_synced_data(
                sculith_data::tracked_data::area_effect_cloud::RADIUS,
                current_radius,
            );
            if age % 5 == 0 {
                let mut actor_data = SyncedActorDataList::new();
                actor_data.set(
                    entity_data_key::DATA_RADIUS,
                    MetadataValue::Float(current_radius),
                );
                self.send_bedrock_actor_data(actor_data);
            }
        }

        // Tick down reapplication map
        {
            let mut map = self
                .reapplication_map
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            map.retain(|_, v| {
                *v -= 1;
                *v > 0
            });
        }

        // Apply effects to nearby entities if eligible
        let pos = self.entity.pos.load();
        let r = *self
            .radius
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) as f64;
        let min = Vector3::new(pos.x - r, pos.y - r, pos.z - r);
        let max = Vector3::new(pos.x + r, pos.y + r, pos.z + r);
        let aabb = BoundingBox::new(min, max);
        let world = self.entity.world.load();
        let lingering_potion = self
            .item_stack
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .item
            == &Item::LINGERING_POTION;

        let mut candidates = world.get_entities_at_box(&aabb);
        let players = world.get_players_at_box(&aabb);
        for p in players {
            candidates.push(p as Arc<dyn EntityBase>);
        }

        for cand in candidates {
            let cand_clone = cand.clone();

            // Skip self and other `AreaEffectCloud` entities
            if cand_clone.get_entity().entity_id == self.get_entity().entity_id {
                continue;
            }
            if *cand_clone.get_entity().entity_type
                == sculith_data::entity::EntityType::AREA_EFFECT_CLOUD
                || *cand_clone.get_entity().entity_type
                    == sculith_data::entity::EntityType::ENDER_DRAGON
                || !cand_clone.get_entity().is_alive()
                || cand_clone.is_spectator()
            {
                continue;
            }

            // Determine candidate id early
            let ent_id = cand_clone.get_entity().entity_id;

            {
                let map = self
                    .reapplication_map
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if map.contains_key(&ent_id) {
                    continue;
                }
            }

            let radius_f = *self
                .radius
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                as f64;
            let pos_e = cand_clone.get_entity().pos.load();
            let dx = pos_e.x - pos.x;
            let dy = pos_e.y - pos.y;
            let dz = pos_e.z - pos.z;
            let dist = (dx * dx + dy * dy + dz * dz).sqrt();
            if dist > radius_f {
                continue;
            }

            let scale = if lingering_potion {
                1.0
            } else {
                1.0f32 - (dist as f32 / radius_f as f32)
            };

            // Decide whether this contact will actually apply an effect
            let effs_clone = self
                .effects
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            let mut will_apply = false;

            // Only living entities can receive effects
            if let Some(living_ref) = cand_clone.get_living_entity() {
                for (eff, _, _, _, _, _) in &effs_clone {
                    // Instant effects always apply
                    let is_instant = eff.id
                        == sculith_data::effect::StatusEffect::INSTANT_DAMAGE.id
                        || eff.id == sculith_data::effect::StatusEffect::INSTANT_HEALTH.id;
                    if is_instant {
                        will_apply = true;
                        break;
                    }

                    // Only apply if entity does not already have that effect
                    if !living_ref.has_effect(eff) {
                        will_apply = true;
                        break;
                    }
                }
            }

            // If nothing would be applied, skip
            if !will_apply {
                continue;
            }

            // Apply scaled effects
            if let Some(living) = cand_clone.get_living_entity() {
                let owner = self.owner.get(&world);
                crate::item::potion::PotionContents::apply_effects_to(
                    living,
                    effs_clone,
                    scale,
                    crate::item::potion::PotionApplicationSource::AreaEffectCloud,
                    Some(crate::entity::living::EffectSource {
                        direct: self,
                        owner: owner.as_deref(),
                    }),
                );
            }

            // Set reapplication delay for this entity
            let delay = *self
                .reapplication_delay
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            self.reapplication_map
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(ent_id, delay);

            // Apply radius-on-use (shrink)
            let radius_on_use = *self
                .radius_on_use
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if radius_on_use != 0.0 {
                let mut radius_lock = self
                    .radius
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                *radius_lock += radius_on_use;
                let current_radius = *radius_lock;
                if current_radius < 0.5 {
                    drop(radius_lock);
                    self.entity.remove();
                    return;
                }
                drop(radius_lock);

                // Send updated radius to clients
                self.entity.set_synced_data(
                    sculith_data::tracked_data::area_effect_cloud::RADIUS,
                    current_radius,
                );
                let mut actor_data = SyncedActorDataList::new();
                actor_data.set(
                    entity_data_key::DATA_RADIUS,
                    MetadataValue::Float(current_radius),
                );
                self.send_bedrock_actor_data(actor_data);
            }

            // Apply duration-on-use (shorten lifespan)
            let duration_on_use = *self
                .duration_on_use
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if duration_on_use != 0 {
                let mut duration_lock = self
                    .duration
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if *duration_lock != -1 {
                    *duration_lock = duration_lock.saturating_add(duration_on_use);
                    if *duration_lock <= 0 {
                        drop(duration_lock);
                        self.entity.remove();
                        return;
                    }
                }
            }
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
