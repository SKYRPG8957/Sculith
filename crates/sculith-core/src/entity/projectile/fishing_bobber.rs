use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicI32, AtomicI64, Ordering::Relaxed},
};

use crate::{
    entity::{
        Entity, EntityBase,
        living::LivingEntity,
        player::Player,
        projectile::{
            ProjectileHit, get_hit_result_on_move_vector, hit_target_or_deflect_self,
            owner::ProjectileOwner,
        },
    },
    server::Server,
    world::World,
};
use rand::RngExt;
use sculith_data::{
    entity::EntityType, fluid::Fluid, item::Item, tracked_data::fishing_bobber as tracked,
};
use sculith_protocol::bedrock::client::set_actor_data::{
    MetadataValue, SyncedActorDataList, entity_data_key,
};
use sculith_util::{
    Hand,
    atomic_cell::AtomicCell,
    math::{position::BlockPos, vector3::Vector3},
};
use sculith_world::clip::ClipBlock;

mod retrieve;
mod water;

pub struct FishingBobberEntity {
    pub entity: Entity,
    pub owner: ProjectileOwner,
    pub hooked_entity_id: AtomicI32,
    pub in_ground: AtomicBool,
    pub has_hit: AtomicBool,
    pub wait_countdown: AtomicI32,
    pub bite_countdown: AtomicI32,
    hand: Hand,
    luck: f32,
    lure_ticks: i32,
    approaching: AtomicI32,
    fish_angle: AtomicCell<f32>,
    open_water: AtomicBool,
    bobbing: AtomicBool,
    grounded_ticks: AtomicI32,
    bite_seed: AtomicI64,
    retrieving: AtomicBool,
}

impl FishingBobberEntity {
    const AIR_INERTIA: f64 = 0.92;
    const GRAVITY: f64 = 0.03;

    pub fn new(entity: Entity, owner: &Player) -> Self {
        Self::new_with_rod(entity, owner, 0)
    }

    pub fn new_with_rod(entity: Entity, owner: &Player, time_reduction: i32) -> Self {
        let mut owner_pos = owner.living_entity.entity.pos.load();
        owner_pos.y += owner.living_entity.entity.get_eye_height() - 0.1;
        entity.set_pos(owner_pos);
        Self::cast(entity, owner, Hand::Right, time_reduction, 0.0)
    }

    pub(crate) fn cast(
        entity: Entity,
        owner: &Player,
        hand: Hand,
        lure_ticks: i32,
        luck: f32,
    ) -> Self {
        entity.data.store(owner.entity_id(), Relaxed);
        let lure_ticks = lure_ticks.max(0);
        Self {
            entity,
            owner: ProjectileOwner::new(Some(owner.get_entity())),
            hooked_entity_id: AtomicI32::new(0),
            in_ground: AtomicBool::new(false),
            has_hit: AtomicBool::new(false),
            wait_countdown: AtomicI32::new(rand::rng().random_range(100..=600) - lure_ticks),
            bite_countdown: AtomicI32::new(0),
            hand,
            luck,
            lure_ticks,
            approaching: AtomicI32::new(0),
            fish_angle: AtomicCell::new(0.0),
            open_water: AtomicBool::new(true),
            bobbing: AtomicBool::new(false),
            grounded_ticks: AtomicI32::new(0),
            bite_seed: AtomicI64::new(0),
            retrieving: AtomicBool::new(false),
        }
    }

    fn discard(&self, player: Option<&Player>) {
        if let Some(player) = player {
            // A new cast may already have claimed this player after a world change.
            let _ =
                player
                    .fishing_bobber
                    .compare_exchange(self.entity.entity_id, -1, Relaxed, Relaxed);
        }
        if !self.entity.is_removed() {
            self.entity.remove();
        }
    }

    fn owner_in_range(&self, player: &Player, world: &World) -> bool {
        player.fishing_bobber.load(Relaxed) == self.entity.entity_id
            && self.owner.matches(player.get_entity())
            && player.can_tick_in(world)
            && player.living_entity.is_alive()
            && !player.is_spectator()
            && player
                .position()
                .squared_distance_to_vec(&self.entity.pos.load())
                <= 32.0 * 32.0
    }

    fn follow_hooked(&self, world: &World) -> bool {
        let id = self.hooked_entity_id.load(Relaxed);
        if id == 0 {
            return false;
        }
        if let Some(target) = world.get_entity_by_id(id)
            && !target.get_entity().is_removed()
        {
            let actor = target.get_entity();
            let mut point = actor.pos.load();
            point.y += actor.get_eye_height() * 0.8;
            self.entity.set_pos(point);
            return true;
        }
        self.set_hooked_entity(None);
        false
    }

    pub fn process_tick(&self, caller: &dyn EntityBase, server: &Server) {
        let entity = &self.entity;
        let world = entity.world.load_full();
        let player = self.owner.get_player(&world);
        let Some(owner) = player.as_ref().filter(|owner| {
            self.owner_in_range(owner, &world)
                && Hand::all().into_iter().any(|hand| {
                    owner.inventory().get_stack_in_hand(hand).item.id == Item::FISHING_ROD.id
                })
        }) else {
            self.discard(player.as_deref());
            return;
        };
        // The base tick updates fluid contact and the previous position.
        entity.tick(caller, server);
        if entity.is_removed() || !Arc::ptr_eq(&world, &entity.world.load()) {
            self.discard(Some(owner));
            return;
        }
        self.owner.tick(entity);
        if self.follow_hooked(&world) {
            return;
        }

        let point = entity.pos.load();
        let pos = BlockPos::containing(point.x, point.y, point.z);
        if let Some(state) = world.get_block_state_id_if_loaded(&pos) {
            let (fluid, water) = World::fluid_state_from_block_state(state);
            if fluid.matches_type(&Fluid::WATER) {
                self.in_ground.store(false, Relaxed);
                self.grounded_ticks.store(0, Relaxed);
                let surface =
                    f64::from(pos.0.y) + f64::from(world.get_fluid_height(&pos, fluid, &water));
                self.bob(caller, owner, &world, &pos, surface);
                return;
            }
        }
        if self.bobbing.swap(false, Relaxed) {
            self.reset_wait();
        }
        if self.in_ground.load(Relaxed) {
            if self.grounded_ticks.fetch_add(1, Relaxed) >= 1199 {
                self.discard(Some(owner));
            }
            return;
        }

        let hit = get_hit_result_on_move_vector(
            caller,
            |other| {
                (other.can_be_hit_by_projectile() && self.owner.can_hit(&world, other.get_entity()))
                    || (other.get_entity().is_alive()
                        && other.get_entity().entity_type == &EntityType::ITEM)
            },
            ClipBlock::Collider,
        );
        if let Some(hit) = hit {
            hit_target_or_deflect_self(caller, hit, server);
        }
        if entity.is_removed() || self.hooked_entity_id.load(Relaxed) != 0 {
            return;
        }
        let mut velocity = entity.velocity.load();
        velocity.y -= Self::GRAVITY;
        entity.move_entity(caller, velocity);
        if entity.on_ground.load(Relaxed) || entity.horizontal_collision.load(Relaxed) {
            self.in_ground.store(true, Relaxed);
            entity.velocity.store(Vector3::default());
        } else {
            entity.velocity.store(velocity * Self::AIR_INERTIA);
        }
    }

    fn set_hooked_entity(&self, target: Option<&Entity>) {
        let id = target.map_or(0, |actor| actor.entity_id);
        self.hooked_entity_id.store(id, Relaxed);
        self.entity
            .set_synced_data(tracked::HOOKED_ENTITY, if id == 0 { 0 } else { id + 1 });
        let mut data = SyncedActorDataList::new();
        data.set(entity_data_key::TARGET, MetadataValue::Int64(i64::from(id)));
        self.entity.send_bedrock_actor_data(&data);
    }
}

impl EntityBase for FishingBobberEntity {
    fn should_bounce_on_world_border(&self) -> bool {
        true
    }

    fn get_projectile_owner(&self) -> Option<&ProjectileOwner> {
        Some(&self.owner)
    }

    fn entity_bedrock_spawn_metadata(&self) -> Option<SyncedActorDataList> {
        let mut meta = SyncedActorDataList::new();
        meta.set(
            entity_data_key::OWNER,
            MetadataValue::Int64(i64::from(self.entity.data.load(Relaxed))),
        );
        meta.set(
            entity_data_key::TARGET,
            MetadataValue::Int64(i64::from(self.hooked_entity_id.load(Relaxed))),
        );
        meta.set(entity_data_key::WIDTH, MetadataValue::Float(0.5));
        meta.set(entity_data_key::HEIGHT, MetadataValue::Float(0.5));
        Some(meta)
    }

    fn get_entity(&self) -> &Entity {
        &self.entity
    }

    fn get_living_entity(&self) -> Option<&LivingEntity> {
        None
    }

    fn cast_any(&self) -> &dyn std::any::Any {
        self
    }

    fn on_hit(&self, hit: ProjectileHit) {
        self.has_hit.store(true, Relaxed);
        match hit {
            ProjectileHit::Entity { entity, .. } => {
                self.set_hooked_entity(Some(entity.get_entity()));
            }
            ProjectileHit::Block { hit_pos, .. } => {
                let entity = &self.entity;
                let distance = (hit_pos - entity.pos.load()).length();
                let velocity = entity.velocity.load().normalize() * distance;
                entity.velocity.store(velocity);
            }
        }
    }

    fn tick(&self, caller: &dyn EntityBase, server: &Server) {
        self.process_tick(caller, server);
    }
}

#[cfg(test)]
mod tests;
