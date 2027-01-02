use std::sync::{
    Arc, Mutex,
    atomic::{AtomicI32, Ordering},
};

use sculith_data::{entity::EntityType, world::WorldEvent};
use sculith_nbt::compound::NbtCompound;
use sculith_util::atomic_cell::AtomicCell;
use sculith_util::math::{boundingbox::BoundingBox, position::BlockPos, vector3::Vector3};

mod lighting;
mod templates;
#[cfg(test)]
mod tests;

use templates::{Template, Templates};

use crate::{
    block::entities::BlockEntity, entity::EntityBase, entity::mob::spawn::finalize_spawn,
    world::World,
};

/// The same spawning cycle drives a fixed block and a moving minecart.
/// Only the block owns a position. The cart supplies its current cell each tick.
pub type MobSpawnerBlockEntity = Spawner<BlockPos>;
pub(crate) type MobileSpawner = Spawner<()>;

pub struct Spawner<P> {
    pub position: P,
    pub delay: AtomicI32,
    pub max_delay: i32,
    pub min_delay: i32,
    pub spawn_count: i32,
    pub spawn_range: i32,
    pub max_nearby_entities: i32,
    pub required_player_range: i32,
    pub entity_type: AtomicCell<Option<&'static EntityType>>,
    templates: Mutex<Templates>,
}

impl<P> Spawner<P> {
    pub const ID: &'static str = "minecraft:mob_spawner";
    pub const DEFAULT_DELAY: i32 = 20;
    pub const DEFAULT_MAX_SPAWN_DELAY: i32 = 800;
    pub const DEFAULT_MIN_SPAWN_DELAY: i32 = 200;
    pub const DEFAULT_SPAWN_COUNT: i32 = 4;
    pub const DEFAULT_SPAWN_RANGE: i32 = 4;
    pub const DEFAULT_MAX_NEARBY_ENTITIES: i32 = 6;
    pub const DEFAULT_REQUIRED_PLAYER_RANGE: i32 = 16;

    #[must_use]
    pub const fn new(position: P, entity_type: Option<&'static EntityType>) -> Self {
        Self {
            position,
            delay: AtomicI32::new(Self::DEFAULT_DELAY),
            max_delay: Self::DEFAULT_MAX_SPAWN_DELAY,
            min_delay: Self::DEFAULT_MIN_SPAWN_DELAY,
            spawn_count: Self::DEFAULT_SPAWN_COUNT,
            spawn_range: Self::DEFAULT_SPAWN_RANGE,
            max_nearby_entities: Self::DEFAULT_MAX_NEARBY_ENTITIES,
            required_player_range: Self::DEFAULT_REQUIRED_PLAYER_RANGE,
            entity_type: AtomicCell::new(entity_type),
            templates: Mutex::new(Templates::empty()),
        }
    }

    pub(crate) fn from_data(nbt: &NbtCompound, position: P) -> Self {
        let get_num = |name: &str| {
            nbt.get_short(name)
                .map(i32::from)
                .or_else(|| nbt.get_int(name))
                .or_else(|| nbt.get_byte(name).map(i32::from))
                .map(|n| n.clamp(i32::from(i16::MIN), i32::from(i16::MAX)))
        };

        let delay = get_num("Delay").unwrap_or(Self::DEFAULT_DELAY);
        let min_delay = get_num("MinSpawnDelay").unwrap_or(Self::DEFAULT_MIN_SPAWN_DELAY);
        let max_delay = get_num("MaxSpawnDelay").unwrap_or(Self::DEFAULT_MAX_SPAWN_DELAY);
        let spawn_count = get_num("SpawnCount").unwrap_or(Self::DEFAULT_SPAWN_COUNT);
        let spawn_range = get_num("SpawnRange").unwrap_or(Self::DEFAULT_SPAWN_RANGE);
        let max_nearby_entities =
            get_num("MaxNearbyEntities").unwrap_or(Self::DEFAULT_MAX_NEARBY_ENTITIES);
        let required_player_range =
            get_num("RequiredPlayerRange").unwrap_or(Self::DEFAULT_REQUIRED_PLAYER_RANGE);

        let templates = Templates::from_nbt(nbt);
        let entity_type = templates.current.as_ref().map(|t| t.kind).or_else(|| {
            nbt.get_string("EntityId")
                .and_then(EntityType::from_name)
                .filter(|kind| kind.summonable)
        });
        Self {
            position,
            delay: AtomicI32::new(delay),
            max_delay,
            min_delay,
            spawn_count,
            spawn_range,
            max_nearby_entities,
            required_player_range,
            entity_type: AtomicCell::new(entity_type),
            templates: Mutex::new(templates),
        }
    }

    pub fn write_spawner_nbt(&self, nbt: &mut NbtCompound) {
        let templates = self
            .templates
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let kind = self.entity_type.load();
        nbt.child_tags.remove("SpawnPotentials");
        nbt.child_tags.remove("SpawnData");
        nbt.child_tags.remove("EntityId");
        nbt.put_short("Delay", self.delay.load(Ordering::Relaxed) as i16);
        nbt.put_short("MinSpawnDelay", self.min_delay as i16);
        nbt.put_short("MaxSpawnDelay", self.max_delay as i16);
        nbt.put_short("SpawnCount", self.spawn_count as i16);
        nbt.put_short("SpawnRange", self.spawn_range as i16);
        nbt.put_short("MaxNearbyEntities", self.max_nearby_entities as i16);
        nbt.put_short("RequiredPlayerRange", self.required_player_range as i16);

        if templates
            .current
            .as_ref()
            .is_some_and(|t| Some(t.kind) == kind)
        {
            templates.write(nbt);
        } else if let Some(entity_type) = kind {
            let mut entity = NbtCompound::new();
            entity.put_string("id", format!("minecraft:{}", entity_type.resource_name));
            let mut data = NbtCompound::new();
            data.put_compound("entity", entity);
            nbt.put_compound("SpawnData", data);
        }
    }

    pub fn set_entity_type(&self, entity_type: &'static EntityType) {
        let mut templates = self
            .templates
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *templates = Templates::empty();
        self.entity_type.store(Some(entity_type));
    }

    fn is_current(&self, previous: &Template) -> bool {
        let templates = self
            .templates
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.entity_type.load() == Some(previous.kind)
            && templates
                .current
                .as_deref()
                .is_some_and(|t| std::ptr::eq(t, previous))
    }

    fn advance(&self, world: &World, previous: &Template) -> bool {
        let mut templates = self
            .templates
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if self.entity_type.load() != Some(previous.kind)
            || !templates
                .current
                .as_deref()
                .is_some_and(|t| std::ptr::eq(t, previous))
        {
            return false;
        }
        let Some(next) = templates.pick(|kind| world.allows_entity(kind)) else {
            return false;
        };
        if std::ptr::eq(next.as_ref(), previous) {
            return false;
        }
        self.entity_type.store(Some(next.kind));
        templates.current = Some(next);
        true
    }

    fn nearby_limit_reached(&self, world: &World, kind: &EntityType, position: BlockPos) -> bool {
        let max = self.max_nearby_entities.max(0) as usize;
        if max == 0 {
            return true;
        }
        if world.full_vanilla {
            let bounds =
                BoundingBox::from_block(&position).expand_all(f64::from(self.spawn_range.max(0)));
            return world
                .entity_index
                .query_types(world.entities.load_full(), bounds, |other| {
                    other.id == kind.id
                })
                .inspect(|actor| crate::world::entity_islands::check_reached(actor.get_entity()))
                .take(max)
                .count()
                == max;
        }
        let center = position.to_centered_f64();
        let radius = f64::from(self.spawn_range) * 2.0;
        world
            .entities
            .load()
            .iter()
            .filter(|actor| {
                let entity = actor.get_entity();
                if entity.entity_type.id != kind.id {
                    return false;
                }
                let pos = entity.pos.load();
                (pos.x - center.x).abs() <= radius
                    && (pos.z - center.z).abs() <= radius
                    && (pos.y - center.y).abs() <= 4.0
            })
            .take(max)
            .count()
            == max
    }

    pub(crate) fn tick_at(
        &self,
        world: &Arc<World>,
        position: BlockPos,
        attached: impl Fn() -> bool,
        on_change: impl FnOnce(),
        on_reset: impl FnOnce(),
    ) {
        let (entity_type, current) = {
            let templates = self
                .templates
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let Some(kind) = self.entity_type.load() else {
                return;
            };
            (
                kind,
                templates
                    .current
                    .as_ref()
                    .filter(|t| t.kind == kind)
                    .cloned(),
            )
        };
        let active = current.as_deref();
        let still_current = || {
            attached()
                && active.map_or_else(
                    || self.entity_type.load() == Some(entity_type),
                    |t| self.is_current(t),
                )
        };
        let advance = || {
            if attached() && active.is_some_and(|template| self.advance(world, template)) {
                on_change();
            }
        };
        if !world.allows_entity(entity_type) {
            advance();
            return;
        }

        let center = position.to_centered_f64();
        let radius_sq = f64::from(self.required_player_range).powi(2);
        let player_nearby = world.players.load().iter().any(|p| {
            let distance = p.get_entity().pos.load().squared_distance_to_vec(&center);
            if world.full_vanilla {
                !p.is_spectator()
                    && p.living_entity.is_alive()
                    && (self.required_player_range < 0 || distance < radius_sq)
            } else {
                distance <= radius_sq
            }
        });
        if !player_nearby {
            return;
        }
        let reset_delay = || {
            reset_spawner_delay(&self.delay, self.min_delay, self.max_delay, || {
                advance();
                on_reset();
            });
        };
        let remaining = self.delay.load(Ordering::Relaxed);
        if remaining < 0 {
            reset_delay();
            return;
        }
        if remaining > 0 {
            self.delay.fetch_sub(1, Ordering::Relaxed);
            return;
        }
        if self.spawn_wave(world, position, entity_type, active, &still_current) && still_current()
        {
            reset_delay();
        }
    }

    fn spawn_wave(
        &self,
        world: &Arc<World>,
        position: BlockPos,
        entity_type: &'static EntityType,
        active: Option<&Template>,
        still_current: &impl Fn() -> bool,
    ) -> bool {
        let mut reset = false;
        let mut recheck = true;
        // Bound per-tick work even if the NBT came from an unrestricted command.
        for _ in 0..self.spawn_count.min(64) {
            // Failed attempts cannot increase the population. Recount only
            // after a successful spawn to avoid overshooting the cap.
            if recheck && self.nearby_limit_reached(world, entity_type, position) {
                reset = true;
                break;
            }
            recheck = false;
            let Some(entity) =
                prepare_spawn(world, position, entity_type, self.spawn_range, active)
            else {
                continue;
            };
            let mut event =
                crate::plugin::api::events::entity::spawner_spawn::SpawnerSpawnEvent::new(
                    entity.get_entity().entity_id,
                    position,
                );
            if let Some(server) = world.server.upgrade() {
                server.plugin_manager.fire_blocking(&server, &mut event);
            }
            if !still_current() {
                return false;
            }
            reset = true;
            if event.cancelled {
                continue;
            }
            let added = if let Some(template) = active.filter(|t| t.customized()) {
                crate::entity::mob::spawn::EntitySpawnReason::Spawner
                    .record_origin(entity.as_ref());
                // A spawn callback can replace the template, even with the same mob ID.
                world.spawn_entity_with_init(entity, still_current, |entity| {
                    template.init(entity, world);
                })
            } else {
                finalize_spawn(
                    &entity,
                    world,
                    crate::entity::mob::spawn::EntitySpawnReason::Spawner,
                    None,
                );
                world.spawn_entity(entity)
            };
            if added {
                world.sync_world_event(WorldEvent::ParticlesMobblockSpawn, position, 0);
                recheck = world.full_vanilla;
            }
        }
        reset
    }
}

fn reset_spawner_delay<F: FnOnce()>(
    delay: &AtomicI32,
    min_delay: i32,
    max_delay: i32,
    on_reset: F,
) {
    delay.store(
        if max_delay <= min_delay {
            min_delay
        } else {
            min_delay + rand::random_range(0..max_delay - min_delay)
        },
        Ordering::Relaxed,
    );
    on_reset();
}

fn prepare_spawn(
    world: &Arc<World>,
    position: BlockPos,
    entity_type: &'static EntityType,
    spawn_range: i32,
    configured: Option<&Template>,
) -> Option<Arc<dyn EntityBase>> {
    let pos = position.0;

    let rules = configured.filter(|_| world.full_vanilla);
    let fixed = rules.and_then(|t| t.position);
    let spawn_pos = fixed.unwrap_or_else(|| {
        Vector3::new(
            f64::from(pos.x)
                + (rand::random::<f64>() - rand::random::<f64>()) * f64::from(spawn_range)
                + 0.5,
            f64::from(pos.y + rand::random_range(0..3) - 1),
            f64::from(pos.z)
                + (rand::random::<f64>() - rand::random::<f64>()) * f64::from(spawn_range)
                + 0.5,
        )
    });
    let bounds = configured
        .and_then(|template| template.larger_cube_bounds(spawn_pos))
        .unwrap_or_else(|| {
            entity_type.get_spawn_bounding_box(spawn_pos.x, spawn_pos.y, spawn_pos.z)
        });
    let pos = BlockPos::floored_v(spawn_pos);
    if !world.is_in_build_limit(pos) {
        return None;
    }
    // A template may point outside the spawner's ticking chunks. Never load
    // terrain on demand or treat a missing part of the hitbox as air.
    if fixed.is_some()
        && !world.has_chunks_at(
            bounds.min.x.floor() as i32,
            bounds.min.z.floor() as i32,
            bounds.max.x.floor() as i32,
            bounds.max.z.floor() as i32,
        )
    {
        return None;
    }
    if !world.is_space_empty(bounds) {
        return None;
    }
    // Apply custom light checks at the candidate's feet. Collision and
    // difficulty constraints still apply even with an empty override.
    let permitted = rules.and_then(|t| t.lighting).map_or_else(
        || {
            crate::entity::r#type::check_spawn_rules(
                entity_type,
                world,
                &pos,
                world.is_thundering(),
                crate::entity::mob::spawn::EntitySpawnReason::Spawner,
            )
        },
        |limits| {
            crate::entity::r#type::can_spawn_at_difficulty(entity_type, world)
                && limits.allows(world, &pos)
        },
    );
    if !permitted {
        return None;
    }
    let entity =
        crate::entity::r#type::from_type(entity_type, spawn_pos, world, uuid::Uuid::new_v4());
    let yaw = rand::random::<f32>() * 360.0;
    entity.get_entity().set_rotation(yaw, 0.0);

    Some(entity)
}

impl BlockEntity for MobSpawnerBlockEntity {
    fn resource_location(&self) -> &'static str {
        Self::ID
    }

    fn get_position(&self) -> BlockPos {
        self.position
    }

    fn tick(&self, world: &Arc<World>) {
        self.tick_at(
            world,
            self.position,
            || true,
            || {
                // A plugin may already have replaced the block during a spawn.
                if let Some(live) = world.get_block_entity(&self.position)
                    && live
                        .as_any()
                        .downcast_ref::<Self>()
                        .is_some_and(|value| std::ptr::eq(value, self))
                {
                    world.update_block_entity(&live);
                }
            },
            || world.add_synced_block_event(self.position, 1, 0),
        );
    }

    fn from_nbt(nbt: &NbtCompound, position: BlockPos) -> Self {
        Self::from_data(nbt, position)
    }

    fn write_nbt(&self, nbt: &mut NbtCompound) {
        self.write_spawner_nbt(nbt);
    }

    fn chunk_data_nbt(&self) -> Option<NbtCompound> {
        let mut final_nbt = NbtCompound::new();
        self.write_spawner_nbt(&mut final_nbt);
        Some(final_nbt)
    }

    fn bedrock_block_actor_data(
        &self,
        _state_id: sculith_data::BlockStateId,
    ) -> Option<NbtCompound> {
        let entity_id = self.entity_type.load().map_or_else(String::new, |et| {
            super::bedrock::bedrock_item_name(et.resource_name)
        });
        Some(
            super::bedrock::BedrockBlockActorBuilder::new("MobSpawner", self.position)
                .movable(false)
                .put_string("EntityIdentifier", entity_id)
                .put_short("Delay", self.delay.load(Ordering::Relaxed) as i16)
                .put_short("MinSpawnDelay", self.min_delay as i16)
                .put_short("MaxSpawnDelay", self.max_delay as i16)
                .put_short("SpawnCount", self.spawn_count as i16)
                .put_short("MaxNearbyEntities", self.max_nearby_entities as i16)
                .put_short("RequiredPlayerRange", self.required_player_range as i16)
                .put_short("SpawnRange", self.spawn_range as i16)
                .put_float("DisplayEntityWidth", 0.8)
                .put_float("DisplayEntityHeight", 1.8)
                .put_float("DisplayEntityScale", 1.0)
                .finish(),
        )
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}
