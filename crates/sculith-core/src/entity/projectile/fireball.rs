use super::HitOutcome;
use crate::entity::projectile::owner::ProjectileOwner;
use crate::{
    entity::mob::Mob, plugin::api::events::entity::projectile_launch::ProjectileLaunchEvent,
    world::World,
};
use sculith_protocol::bedrock::client::set_actor_data::{
    MetadataValue, SyncedActorDataList, entity_data_key,
};
use std::sync::{Arc, RwLock};

mod impact;
use std::sync::atomic::Ordering;

use sculith_data::damage::DamageType;
use sculith_data::item::Item;
use sculith_data::item_stack::ItemStack;
use sculith_nbt::compound::NbtCompound;
use sculith_protocol::codec::item_stack_seralizer::ItemStackSerializer;
use sculith_util::math::atomic_f32::AtomicF32;
use sculith_util::math::vector3::Vector3;

use crate::{
    entity::{
        Entity, EntityBase,
        projectile::{HurtingProjectile, ProjectileHit, ThrownItemEntity},
    },
    server::Server,
};

/// Java already receives its sound or level event. Bedrock uses the entity
/// events from sounds.json, spatialized at the shooter, once per volley step.
pub(in crate::entity) fn play_bedrock_volley(actor: &Entity, name: &str, volume: f32) {
    let world = actor.world.load_full();
    let Some(tracked) = world.entity_tracker.get_tracked_entity(actor.entity_id) else {
        return;
    };
    if !tracked.has_bedrock_watchers() || !std::ptr::eq(tracked.entity.get_entity(), actor) {
        return;
    }
    let pos = actor.pos.load();
    let Some(sound) =
        sculith_protocol::bedrock::client::CPlaySound::new(name.into(), &pos, volume, 1.0)
    else {
        return;
    };
    let chunk = actor.chunk_pos.load();
    let radius = f64::from(volume.max(1.0)) * 16.0;
    for player in tracked.viewers().iter() {
        if let Some(client) = player.client.bedrock()
            && !actor.is_removed()
            && !player.get_entity().is_removed()
            && player.initial_spawn_complete.load(Ordering::Acquire)
            && !player.client.closed()
            && Arc::ptr_eq(&actor.world.load(), &world)
            && Arc::ptr_eq(&player.get_entity().world.load(), &world)
            && player
                .watched_section
                .load()
                .is_within_distance(chunk.x, chunk.y)
            && player.position().squared_distance_to_vec(&pos) <= radius * radius
        {
            client.try_enqueue_client_packet(&sound);
        }
    }
}

/// Both vanilla volleys commit their cooldown even if a plugin vetoes a shot.
/// Recheck the shooter and line of sight after the final spawn callback.
pub(in crate::entity) fn launch(
    shooter: &dyn Mob,
    target: &Arc<dyn EntityBase>,
    shot: Arc<dyn EntityBase>,
) -> bool {
    let source = shooter.get_entity();
    let victim = target.get_entity();
    let world = source.world.load_full();
    let origin = source.pos.load();
    let aim = victim.pos.load();
    if !world.allows_entity(source.entity_type)
        || !world.allows_entity(shot.get_entity().entity_type)
    {
        return false;
    }
    if let Some(server) = world.server.upgrade()
        && server
            .plugin_manager
            .fire_blocking_lazy(&server, || {
                ProjectileLaunchEvent::new(shot.get_entity().entity_id, Some(source.entity_id))
            })
            .is_some_and(|event| event.cancelled)
    {
        return false;
    }
    world.spawn_entity_with_init(
        shot,
        || {
            shooter.can_interact_with_level()
                && target.can_interact_with_level()
                && Arc::ptr_eq(&world, &source.world.load())
                && Arc::ptr_eq(&world, &victim.world.load())
                && origin == source.pos.load()
                && aim == victim.pos.load()
                && shooter
                    .get_mob_entity()
                    .get_target()
                    .is_some_and(|live| Arc::ptr_eq(&live, target))
                && source.has_line_of_sight(victim)
        },
        EntityBase::init_data_tracker,
    )
}

pub(super) fn owner_metadata(shot: &HurtingProjectile) -> Option<SyncedActorDataList> {
    let world = shot.entity.world.load();
    let owner = shot.owner.get(&world)?;
    let entity = owner.get_entity();
    if entity.is_removed() || !Arc::ptr_eq(&world, &entity.world.load()) {
        return None;
    }
    let mut data = SyncedActorDataList::new();
    data.set(
        entity_data_key::OWNER,
        MetadataValue::Int64(i64::from(entity.entity_id)),
    );
    Some(data)
}

// Run the shared impact hook before the block, redirect or damage callback.
// Consume a vetoed collision. A projectile redirected by the hook keeps flying.
pub(super) fn intercept(
    projectile: &dyn EntityBase,
    hit: &ProjectileHit,
    world: &Arc<World>,
) -> Option<HitOutcome> {
    let actor = projectile.get_entity();
    if !world.allows_entity(actor.entity_type)
        || matches!(
            hit,
            ProjectileHit::Block {
                world_border: true,
                ..
            }
        )
    {
        return Some(HitOutcome::Hit);
    }
    let owner = projectile.get_projectile_owner()?;
    let shooter = owner.uuid();
    let origin = actor.pos.load();
    let state = match hit {
        ProjectileHit::Block { pos, .. } => world.get_block_state_id_if_loaded(pos),
        ProjectileHit::Entity { .. } => None,
    };
    let event = super::arrow_hit_event(actor, hit)?;
    if actor.is_removed()
        || !Arc::ptr_eq(world, &actor.world.load())
        || origin != actor.pos.load()
        || owner.uuid() != shooter
    {
        return Some(HitOutcome::Ignored);
    }
    let current = match hit {
        ProjectileHit::Block { pos, .. } => {
            state.is_some() && state == world.get_block_state_id_if_loaded(pos)
        }
        ProjectileHit::Entity { entity, .. } => {
            entity.can_interact_with_level()
                && Arc::ptr_eq(world, &entity.get_entity().world.load())
        }
    };
    (event.cancelled || !current).then_some(HitOutcome::Hit)
}

pub const DEFAULT_EXPLOSION_POWER: f32 = 1.0;

pub struct FireballEntity {
    pub thrown: HurtingProjectile,
    pub item_stack: RwLock<ItemStack>,
    pub explosion_power: AtomicF32,
}

impl FireballEntity {
    #[must_use]
    pub fn new(entity: Entity) -> Self {
        let thrown = ThrownItemEntity {
            entity,
            owner: ProjectileOwner::none(),
            gravity: 0.0,
        };
        Self::from_projectile(thrown)
    }

    /// Keeps the position of `entity`, the shooter places its fireballs itself.
    #[must_use]
    pub fn new_shot(entity: Entity, shooter: &Entity, direction: Vector3<f64>) -> Self {
        let fireball = Self::from_projectile(ThrownItemEntity::owned(entity, shooter, 0.0));
        fireball.thrown.assign_directional_movement(direction);
        fireball
    }

    fn from_projectile(thrown: ThrownItemEntity) -> Self {
        Self {
            thrown: HurtingProjectile::new(thrown, HurtingProjectile::DEFAULT_ACCELERATION_POWER),
            item_stack: RwLock::new(Self::get_default_item()),
            explosion_power: AtomicF32::new(DEFAULT_EXPLOSION_POWER),
        }
    }

    #[must_use]
    pub fn get_default_item() -> ItemStack {
        ItemStack::new(1, &Item::FIRE_CHARGE)
    }

    pub fn get_item(&self) -> ItemStack {
        self.item_stack
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    pub fn set_item(&self, source: ItemStack) {
        let new_item = if source.item_count == 0 {
            Self::get_default_item()
        } else {
            let mut item = source;
            item.item_count = 1;
            item
        };
        *self
            .item_stack
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = new_item.clone();

        self.get_entity().set_synced_data(
            sculith_data::tracked_data::fireball::ITEM_STACK,
            ItemStackSerializer::from(new_item),
        );
    }

    pub fn get_explosion_power(&self) -> f32 {
        self.explosion_power.load(Ordering::Relaxed)
    }

    pub fn set_explosion_power(&self, power: f32) {
        self.explosion_power.store(power, Ordering::Relaxed);
    }
}

impl EntityBase for FireballEntity {
    fn can_hit(&self) -> bool {
        super::is_redirectable(self.get_entity())
    }

    fn get_projectile_owner(&self) -> Option<&ProjectileOwner> {
        Some(&self.thrown.owner)
    }

    fn entity_bedrock_spawn_metadata(&self) -> Option<SyncedActorDataList> {
        owner_metadata(&self.thrown)
    }

    fn on_deflection(&self, by_attack: bool) {
        self.thrown.on_deflection(by_attack);
        if by_attack && let Some(data) = owner_metadata(&self.thrown) {
            self.get_entity().send_bedrock_actor_data(&data);
        }
    }

    fn write_custom_nbt(&self, nbt: &mut NbtCompound) {
        self.thrown.write_nbt(nbt);
        let mut item = NbtCompound::new();
        self.get_item().write_item_stack(&mut item);
        nbt.put_compound("Item", item);
        nbt.put_byte("ExplosionPower", self.get_explosion_power() as i8);
    }

    fn read_custom_nbt(&self, nbt: &NbtCompound) {
        self.thrown.read_nbt(nbt);
        self.set_item(
            nbt.get_compound("Item")
                .and_then(ItemStack::read_item_stack)
                .unwrap_or_else(Self::get_default_item),
        );
        self.set_explosion_power(f32::from(nbt.get_byte("ExplosionPower").unwrap_or(1)));
    }

    fn init_data_tracker(&self) {
        let entity = self.get_entity();
        let stack = self
            .item_stack
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        entity.set_synced_data(
            sculith_data::tracked_data::fireball::ITEM_STACK,
            ItemStackSerializer::from(stack.clone()),
        );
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
        let actor = self.get_entity();
        let origin = actor.pos.load();
        let shooter = self.thrown.owner.uuid();
        if actor.is_removed() || !world.allows_entity(actor.entity_type) {
            return;
        }
        if let ProjectileHit::Entity {
            ref entity,
            hit_pos,
            ..
        } = hit
        {
            let owner = self.thrown.owner.get(&world);
            let damage_type = if owner.is_some() {
                DamageType::FIREBALL
            } else {
                DamageType::UNATTRIBUTED_FIREBALL
            };
            entity.damage_with_context(
                entity.as_ref(),
                6.0,
                damage_type,
                Some(hit_pos),
                Some(self),
                owner.as_deref(),
            );
        }

        // A damage handler can remove, redirect or transfer the projectile.
        if actor.is_removed()
            || !Arc::ptr_eq(&world, &actor.world.load())
            || origin != actor.pos.load()
            || shooter != self.thrown.owner.uuid()
        {
            return;
        }
        world.explode_from(
            self,
            origin,
            self.get_explosion_power(),
            crate::world::ExplosionInteraction::Mob,
        );
    }
}

#[cfg(test)]
mod tests;
