mod chest;
pub mod command_block;
pub(crate) mod container;
mod furnace;
mod hopper;
mod rideable;
mod spawner;
mod tnt;

use std::sync::Arc;
use std::sync::atomic::Ordering;

use rand::RngExt;

use crate::entity::projectile::abstract_arrow::is_abstract_arrow;
use crate::{
    entity::{
        Entity, EntityBase,
        living::LivingEntity,
        player::{Player, PlayerInput},
    },
    server::Server,
    world::World,
};
use sculith_data::Block;
use sculith_data::block_properties::{PoweredRailLikeProperties, RailShapeStraight};
use sculith_data::damage::DamageType;
use sculith_data::entity::EntityType;
use sculith_data::item::Item;
use sculith_data::item_stack::ItemStack;
use sculith_data::tag::{self, Taggable};
use sculith_inventory::Inventory;
use sculith_nbt::compound::NbtCompound;
use sculith_util::GameMode;
use sculith_util::math::position::BlockPos;
use sculith_util::math::vector3::Vector3;

use crate::entity::vehicle::vehicle::VehicleEntity;
use chest::ChestMinecart;
use command_block::CommandBlockMinecart;
use container::MinecartInventory;
use furnace::FurnaceMinecart;
use hopper::HopperMinecart;
use rideable::RideableMinecart;
use spawner::SpawnerMinecart;
use tnt::TntMinecart;

const fn get_exits(
    shape: sculith_data::block_properties::RailShape,
) -> (Vector3<f64>, Vector3<f64>) {
    use sculith_data::block_properties::RailShape;
    match shape {
        RailShape::NorthSouth => (Vector3::new(0.0, 0.0, -1.0), Vector3::new(0.0, 0.0, 1.0)),
        RailShape::EastWest => (Vector3::new(-1.0, 0.0, 0.0), Vector3::new(1.0, 0.0, 0.0)),
        RailShape::AscendingEast => (Vector3::new(-1.0, 0.0, 0.0), Vector3::new(1.0, 1.0, 0.0)),
        RailShape::AscendingWest => (Vector3::new(1.0, 0.0, 0.0), Vector3::new(-1.0, 1.0, 0.0)),
        RailShape::AscendingNorth => (Vector3::new(0.0, 0.0, 1.0), Vector3::new(0.0, 1.0, -1.0)),
        RailShape::AscendingSouth => (Vector3::new(0.0, 0.0, -1.0), Vector3::new(0.0, 1.0, 1.0)),
        RailShape::SouthEast => (Vector3::new(0.0, 0.0, 1.0), Vector3::new(1.0, 0.0, 0.0)),
        RailShape::SouthWest => (Vector3::new(0.0, 0.0, 1.0), Vector3::new(-1.0, 0.0, 0.0)),
        RailShape::NorthWest => (Vector3::new(0.0, 0.0, -1.0), Vector3::new(-1.0, 0.0, 0.0)),
        RailShape::NorthEast => (Vector3::new(0.0, 0.0, -1.0), Vector3::new(1.0, 0.0, 0.0)),
    }
}

fn powered_boost(
    world: &World,
    pos: &BlockPos,
    shape: RailShapeStraight,
    mut velocity: Vector3<f64>,
) -> Option<Vector3<f64>> {
    let speed = velocity.x.hypot(velocity.z);
    if speed > 0.01 {
        let scale = (speed + 0.06).min(0.4) / speed;
        return Some(velocity.multiply(scale, 1.0, scale));
    }

    // A stopped cart needs a redstone conductor at one end of the track.
    // Its visual yaw may point across the track or straight into that wall.
    let conductor = |end| world.get_block_state(&end).is_solid_block();
    match shape {
        RailShapeStraight::EastWest if conductor(pos.west()) => velocity.x = 0.02,
        RailShapeStraight::EastWest if conductor(pos.east()) => velocity.x = -0.02,
        RailShapeStraight::NorthSouth if conductor(pos.north()) => velocity.z = 0.02,
        RailShapeStraight::NorthSouth if conductor(pos.south()) => velocity.z = -0.02,
        _ => return None,
    }
    Some(velocity)
}

const GRAVITY: f64 = 0.04;
const RAIL_HEIGHT_OFFSET: f64 = 0.0625;

pub struct MinecartEntity {
    pub vehicle: VehicleEntity,
    kind: MinecartKind,
}

enum MinecartKind {
    Rideable(RideableMinecart),
    Chest(ChestMinecart),
    CommandBlock(CommandBlockMinecart),
    Furnace(FurnaceMinecart),
    Hopper(HopperMinecart),
    Spawner(SpawnerMinecart),
    Tnt(TntMinecart),
    Other,
}

impl MinecartEntity {
    pub fn new(mut entity: Entity) -> Self {
        entity.blocks_building = true;
        let kind = match entity.entity_type.id {
            id if id == EntityType::MINECART.id => MinecartKind::Rideable(RideableMinecart),
            id if id == EntityType::CHEST_MINECART.id => MinecartKind::Chest(ChestMinecart::new()),
            id if id == EntityType::COMMAND_BLOCK_MINECART.id => {
                MinecartKind::CommandBlock(CommandBlockMinecart::new())
            }
            id if id == EntityType::FURNACE_MINECART.id => {
                MinecartKind::Furnace(FurnaceMinecart::new())
            }
            id if id == EntityType::HOPPER_MINECART.id => {
                MinecartKind::Hopper(HopperMinecart::new())
            }
            id if id == EntityType::SPAWNER_MINECART.id => {
                MinecartKind::Spawner(SpawnerMinecart::new())
            }
            id if id == EntityType::TNT_MINECART.id => MinecartKind::Tnt(TntMinecart::new()),
            _ => MinecartKind::Other,
        };
        Self {
            vehicle: VehicleEntity::new(entity),
            kind,
        }
    }

    /// Whether a tick can act anywhere in the world.
    pub(crate) fn has_global_tick_reach(&self) -> bool {
        match &self.kind {
            MinecartKind::CommandBlock(_) => true,
            MinecartKind::Tnt(minecart) => minecart.has_custom_blast(),
            _ => false,
        }
    }

    #[must_use]
    pub const fn command_block(&self) -> Option<&CommandBlockMinecart> {
        match &self.kind {
            MinecartKind::CommandBlock(minecart) => Some(minecart),
            _ => None,
        }
    }

    const fn container(&self) -> Option<&Arc<MinecartInventory>> {
        match &self.kind {
            MinecartKind::Chest(minecart) => Some(minecart.inventory()),
            MinecartKind::Hopper(minecart) => Some(minecart.inventory()),
            _ => None,
        }
    }

    const fn drop_item(&self) -> &'static Item {
        match &self.kind {
            MinecartKind::Chest(_) => &Item::CHEST_MINECART,
            MinecartKind::Furnace(_) => &Item::FURNACE_MINECART,
            MinecartKind::Hopper(_) => &Item::HOPPER_MINECART,
            MinecartKind::Tnt(_) => &Item::TNT_MINECART,
            MinecartKind::Rideable(_)
            | MinecartKind::CommandBlock(_)
            | MinecartKind::Spawner(_)
            | MinecartKind::Other => &Item::MINECART,
        }
    }
}

const LOWERED_PASSENGER_ATTACHMENT: Vector3<f64> = Vector3::new(0.0, 0.0, 0.0);

impl EntityBase for MinecartEntity {
    fn passenger_attachment_point(
        &self,
        passenger: &dyn EntityBase,
        _index: usize,
    ) -> Option<Vector3<f64>> {
        let passenger_type = passenger.get_entity().entity_type;
        (passenger_type == &EntityType::VILLAGER || passenger_type == &EntityType::WANDERING_TRADER)
            .then_some(LOWERED_PASSENGER_ATTACHMENT)
    }

    fn write_custom_nbt(&self, nbt: &mut NbtCompound) {
        match &self.kind {
            MinecartKind::Chest(minecart) => minecart.write_nbt(nbt),
            MinecartKind::CommandBlock(minecart) => minecart.write_nbt(nbt),
            MinecartKind::Furnace(minecart) => minecart.write_nbt(nbt),
            MinecartKind::Hopper(minecart) => minecart.write_nbt(nbt),
            MinecartKind::Spawner(minecart) => minecart.write_nbt(nbt),
            MinecartKind::Tnt(minecart) => minecart.write_nbt(nbt),
            MinecartKind::Rideable(_) | MinecartKind::Other => {}
        }
    }

    fn read_custom_nbt(&self, nbt: &NbtCompound) {
        match &self.kind {
            MinecartKind::Chest(minecart) => minecart.read_nbt(nbt),
            MinecartKind::CommandBlock(minecart) => minecart.read_nbt(&self.vehicle.entity, nbt),
            MinecartKind::Furnace(minecart) => minecart.read_nbt(nbt),
            MinecartKind::Hopper(minecart) => minecart.read_nbt(nbt),
            MinecartKind::Spawner(minecart) => minecart.read_nbt(nbt),
            MinecartKind::Tnt(minecart) => minecart.read_nbt(nbt),
            MinecartKind::Rideable(_) | MinecartKind::Other => {}
        }
    }

    #[allow(clippy::too_many_lines)]
    fn tick(&self, caller: &dyn EntityBase, _server: &Server) {
        self.vehicle.tick();
        match &self.kind {
            MinecartKind::Furnace(minecart) => minecart.tick(&self.vehicle.entity),
            MinecartKind::CommandBlock(minecart) => minecart.step_tick(),
            _ => {}
        }

        let world = self.vehicle.entity.world.load();
        let pos = self.vehicle.entity.pos.load();
        let mut block_pos = BlockPos(Vector3::new(
            pos.x.floor() as i32,
            pos.y.floor() as i32,
            pos.z.floor() as i32,
        ));

        let (mut block, mut state_id) = world.get_block_and_state_id(&block_pos);

        let mut is_powered_rail = block.id == Block::POWERED_RAIL.id;
        let mut is_activator_rail = block.id == Block::ACTIVATOR_RAIL.id;
        let mut is_on_rails = is_powered_rail
            || is_activator_rail
            || block.id == Block::RAIL.id
            || block.id == Block::DETECTOR_RAIL.id;

        // If not on rails at current Y level, check the block directly below
        if !is_on_rails {
            let below_block_pos = BlockPos(Vector3::new(
                block_pos.0.x,
                block_pos.0.y - 1,
                block_pos.0.z,
            ));
            let (below_block, below_state_id) = world.get_block_and_state_id(&below_block_pos);
            if below_block.id == Block::RAIL.id
                || below_block.id == Block::POWERED_RAIL.id
                || below_block.id == Block::DETECTOR_RAIL.id
                || below_block.id == Block::ACTIVATOR_RAIL.id
            {
                block_pos = below_block_pos;
                block = below_block;
                state_id = below_state_id;
                is_powered_rail = block.id == Block::POWERED_RAIL.id;
                is_activator_rail = block.id == Block::ACTIVATOR_RAIL.id;
                is_on_rails = true;
            }
        }

        if block.id == Block::DETECTOR_RAIL.id
            && let Some(server) = world.server.upgrade()
        {
            world.block_registry.on_entity_collision(
                block,
                &world,
                self,
                &block_pos,
                world.get_block_state(&block_pos),
                &server,
            );
        }

        let mut powered_shape = None;
        if is_powered_rail || is_activator_rail {
            let props = PoweredRailLikeProperties::from_state_id(state_id);
            if is_activator_rail && let MinecartKind::Hopper(minecart) = &self.kind {
                minecart.set_enabled(!props.powered);
            }

            if props.powered {
                if is_powered_rail {
                    powered_shape = Some(props.shape);
                } else {
                    match &self.kind {
                        MinecartKind::CommandBlock(minecart) => {
                            minecart.activate(&self.vehicle.entity);
                        }
                        MinecartKind::Tnt(minecart) => {
                            minecart.prime(&self.vehicle.entity, 80);
                        }
                        MinecartKind::Rideable(_) => {
                            // Dismount fires plugin hooks and takes the passenger lock again.
                            // Snapshot the IDs before calling it, including for carts just spawned.
                            let cart = &self.vehicle.entity;
                            let riders: Vec<_> = cart
                                .passengers
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                .iter()
                                .map(|rider| rider.get_entity().entity_id)
                                .collect();
                            for rider in riders {
                                cart.remove_passenger(rider);
                            }
                            if self.vehicle.get_hurt_time() == 0 {
                                self.vehicle.set_hurt_dir(-self.vehicle.get_hurt_dir());
                                self.vehicle.set_hurt_time(10);
                                self.vehicle.set_damage(50.0);
                                self.vehicle.send_wobble_metadata();
                            }
                        }
                        _ => {}
                    }
                }
            } else if is_powered_rail {
                let mut velocity = self.vehicle.entity.velocity.load();
                velocity = velocity.multiply(0.5, 0.5, 0.5);
                if velocity.length() < 0.01 {
                    velocity = Vector3::new(0.0, 0.0, 0.0);
                }
                self.vehicle.entity.velocity.store(velocity);
                self.vehicle.entity.send_velocity();
            }
        }

        if let MinecartKind::Tnt(minecart) = &self.kind
            && minecart.tick(self)
        {
            return;
        }

        let mut velocity = self.vehicle.entity.velocity.load();

        let mut has_driver = false;
        let mut driver_input = PlayerInput::empty();
        let mut driver_yaw = 0.0f32;

        if let Ok(passengers) = self.vehicle.entity.passengers.try_lock()
            && let Some(passenger) = passengers.first()
            && let Some(player) = passenger.get_player()
        {
            driver_input = player.player_input();
            driver_yaw = player.get_entity().yaw.load();
            has_driver = true;
        }

        if has_driver && is_on_rails {
            let forward = driver_input.contains(PlayerInput::FORWARD);
            let backward = driver_input.contains(PlayerInput::BACKWARD);

            let mut force_dir = Vector3::new(0.0, 0.0, 0.0);
            if forward {
                let yaw_rad = f64::from(driver_yaw).to_radians();
                force_dir.x = -yaw_rad.sin();
                force_dir.z = yaw_rad.cos();
            } else if backward {
                let yaw_rad = f64::from(driver_yaw).to_radians();
                force_dir.x = yaw_rad.sin();
                force_dir.z = -yaw_rad.cos();
            }

            if forward || backward {
                velocity.x += force_dir.x * 0.02;
                velocity.z += force_dir.z * 0.02;

                let speed = velocity.x.hypot(velocity.z);
                if speed > 0.15 {
                    #[allow(clippy::suboptimal_flops)]
                    let old_speed = self
                        .vehicle
                        .entity
                        .velocity
                        .load()
                        .x
                        .hypot(self.vehicle.entity.velocity.load().z);

                    let max_speed = old_speed.clamp(0.15, 0.4);
                    if speed > max_speed {
                        velocity.x = (velocity.x / speed) * max_speed;
                        velocity.z = (velocity.z / speed) * max_speed;
                    }
                }
                self.vehicle.entity.velocity.store(velocity);
                self.vehicle.entity.send_velocity();
            }
        }

        let mut velocity = self.vehicle.entity.velocity.load();

        if is_on_rails {
            use sculith_data::block_properties::{RailLikeProperties, RailShape};

            let shape = if block.id == Block::RAIL.id {
                let props = RailLikeProperties::from_state_id(state_id);
                props.shape
            } else {
                let props = PoweredRailLikeProperties::from_state_id(state_id);
                match props.shape {
                    RailShapeStraight::NorthSouth => RailShape::NorthSouth,
                    RailShapeStraight::EastWest => RailShape::EastWest,
                    RailShapeStraight::AscendingEast => RailShape::AscendingEast,
                    RailShapeStraight::AscendingWest => RailShape::AscendingWest,
                    RailShapeStraight::AscendingNorth => RailShape::AscendingNorth,
                    RailShapeStraight::AscendingSouth => RailShape::AscendingSouth,
                }
            };

            let pos = self.vehicle.entity.pos.load();
            let block_center_bottom = Vector3::new(
                f64::from(block_pos.0.x) + 0.5,
                f64::from(block_pos.0.y),
                f64::from(block_pos.0.z) + 0.5,
            );

            let (exit0, exit1) = get_exits(shape);
            let exit0 = exit0.multiply(0.5, 0.5, 0.5);
            let exit1 = exit1.multiply(0.5, 0.5, 0.5);

            let in_corner = exit0.x != exit1.x && exit0.z != exit1.z;
            let mut target_position = pos;

            if in_corner {
                let from0to1 = exit1 - exit0;
                let from0topos = pos - block_center_bottom - exit0;
                let dot_num = from0to1.dot(&from0topos);
                let dot_den = from0to1.dot(&from0to1);
                if dot_den != 0.0 {
                    let travel_vector_from0 =
                        from0to1.multiply(dot_num / dot_den, dot_num / dot_den, dot_num / dot_den);
                    target_position = block_center_bottom.add(&exit0).add(&travel_vector_from0);
                }
            } else {
                let z_snap = (exit0.x - exit1.x).abs() > 1e-5;
                let x_snap = (exit0.z - exit1.z).abs() > 1e-5;
                if x_snap {
                    target_position.x = block_center_bottom.x;
                }
                if z_snap {
                    target_position.z = block_center_bottom.z;
                }
            }

            target_position.y = match shape {
                RailShape::AscendingEast
                | RailShape::AscendingWest
                | RailShape::AscendingNorth
                | RailShape::AscendingSouth => pos.y,
                _ => f64::from(block_pos.0.y) + RAIL_HEIGHT_OFFSET,
            };
            self.vehicle.entity.set_pos(target_position);

            let horizontal_in_direction = Vector3::new(exit1.x, 0.0, exit1.z);
            let mut horizontal_out_direction = Vector3::new(exit0.x, 0.0, exit0.z);

            if velocity.dot(&horizontal_out_direction) < velocity.dot(&horizontal_in_direction) {
                horizontal_out_direction = horizontal_in_direction;
            }

            let out_position = block_center_bottom.add(&horizontal_out_direction).add(
                &horizontal_out_direction
                    .normalize()
                    .multiply(1e-5, 1e-5, 1e-5),
            );

            let mut towards_out = out_position - target_position;
            towards_out.y = 0.0;
            let towards_length = towards_out.length();
            if towards_length > 1e-5 {
                towards_out = towards_out.normalize();
                let speed = velocity.x.hypot(velocity.z);
                velocity = towards_out.multiply(speed, speed, speed);
            }

            velocity.y = 0.0;
            self.vehicle.entity.velocity.store(velocity);
        } else if !self.vehicle.entity.on_ground.load(Ordering::Relaxed) {
            velocity.y -= GRAVITY;
            self.vehicle.entity.velocity.store(velocity);
        }

        if velocity.length() > 0.001 {
            let entity = &self.vehicle.entity;
            let intended = entity.pos.load() + velocity;
            self.move_entity(caller, velocity);

            let collided = entity.horizontal_collision.load(Ordering::Relaxed);
            if let MinecartKind::Tnt(minecart) = &self.kind
                && collided
                && velocity.x.mul_add(velocity.x, velocity.z * velocity.z) >= 0.01
            {
                minecart.explode(
                    self,
                    velocity.x.mul_add(velocity.x, velocity.z * velocity.z),
                    None,
                );
                return;
            }

            // TNT uses the incoming speed. Drag and the next rail boost
            // must not restore motion along an axis stopped by the wall.
            if is_on_rails && collided {
                let end = entity.pos.load();
                if (end.x - intended.x).abs() > 1e-7 {
                    velocity.x = 0.0;
                }
                if (end.z - intended.z).abs() > 1e-7 {
                    velocity.z = 0.0;
                }
            }

            #[allow(clippy::useless_let_if_seq)]
            let mut friction = 0.95; // Vanilla minecart air drag

            if is_on_rails {
                let has_passengers = self
                    .vehicle
                    .entity
                    .passengers
                    .try_lock()
                    .is_ok_and(|p| !p.is_empty());
                friction = if has_passengers { 0.99 } else { 0.96 };
            } else {
                let below_block_pos = BlockPos(Vector3::new(
                    block_pos.0.x,
                    block_pos.0.y - 1,
                    block_pos.0.z,
                ));
                let below_block = world.get_block(&below_block_pos);

                let is_on_ground = self.vehicle.entity.on_ground.load(Ordering::Relaxed)
                    || (below_block.id != Block::AIR.id
                        && below_block.id != Block::WATER.id
                        && below_block.id != Block::LAVA.id);
                let is_in_water = self.vehicle.entity.touching_water.load(Ordering::Relaxed)
                    || below_block.id == Block::WATER.id;

                if is_on_ground {
                    friction = 0.5;
                } else if is_in_water {
                    friction = 0.95;
                }
            }

            let mut next_vel = if is_on_rails && let MinecartKind::Furnace(minecart) = &self.kind {
                minecart.velocity(&self.vehicle.entity, velocity)
            } else if is_on_rails && let Some(inventory) = self.container() {
                container::velocity(&self.vehicle.entity, inventory, velocity)
            } else {
                velocity.multiply(friction, friction, friction)
            };
            if next_vel.length() < 0.005 {
                next_vel = Vector3::new(0.0, 0.0, 0.0);
            }
            self.vehicle.entity.velocity.store(next_vel);
            if next_vel.length_squared() == 0.0 {
                self.vehicle.entity.send_velocity();
            }
        }

        // Rail acceleration is applied after movement and drag for the next tick.
        let entity = &self.vehicle.entity;
        if let Some(shape) = powered_shape
            && let Some(boost) = powered_boost(&world, &block_pos, shape, entity.velocity.load())
        {
            entity.velocity.store(boost);
            entity.send_velocity();
        }

        match &self.kind {
            MinecartKind::Hopper(minecart) => minecart.tick(&self.vehicle.entity),
            MinecartKind::Spawner(minecart) => minecart.tick(&self.vehicle.entity),
            _ => {}
        }
    }

    fn get_entity(&self) -> &Entity {
        &self.vehicle.entity
    }

    fn get_living_entity(&self) -> Option<&LivingEntity> {
        None
    }

    fn has_container_inventory(&self) -> bool {
        self.container().is_some()
    }

    fn get_container_inventory(&self) -> Option<Arc<dyn Inventory>> {
        let container = self.container()?;
        container
            .ready_for_transfer(&self.vehicle.entity)
            .then(|| container.clone() as Arc<dyn Inventory>)
    }

    fn is_pushable(&self) -> bool {
        true
    }

    #[allow(clippy::too_many_lines)]
    fn push(&self, entity: &dyn EntityBase) {
        let self_entity = self.get_entity();
        let other_entity = entity.get_entity();

        if self_entity.no_physics.load(Ordering::Relaxed)
            || other_entity.no_physics.load(Ordering::Relaxed)
        {
            return;
        }

        {
            let passengers = self_entity
                .passengers
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if passengers
                .iter()
                .any(|p| p.get_entity().entity_id == other_entity.entity_id)
            {
                return;
            }
        }
        {
            let passengers = other_entity
                .passengers
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if passengers
                .iter()
                .any(|p| p.get_entity().entity_id == self_entity.entity_id)
            {
                return;
            }
        }

        let mut xa = other_entity.pos.load().x - self_entity.pos.load().x;
        let mut za = other_entity.pos.load().z - self_entity.pos.load().z;
        let mut dd = xa * xa + za * za;
        if dd >= 1.0E-4 {
            dd = dd.sqrt();
            xa /= dd;
            za /= dd;
            let mut pow = 1.0 / dd;
            if pow > 1.0 {
                pow = 1.0;
            }
            xa *= pow;
            za *= pow;
            xa *= 0.1;
            za *= 0.1;
            xa *= 0.5;
            za *= 0.5;

            let is_other_minecart = other_entity.entity_type.id == EntityType::MINECART.id
                || other_entity.entity_type.id == EntityType::CHEST_MINECART.id
                || other_entity.entity_type.id == EntityType::COMMAND_BLOCK_MINECART.id
                || other_entity.entity_type.id == EntityType::FURNACE_MINECART.id
                || other_entity.entity_type.id == EntityType::HOPPER_MINECART.id
                || other_entity.entity_type.id == EntityType::SPAWNER_MINECART.id
                || other_entity.entity_type.id == EntityType::TNT_MINECART.id;

            if is_other_minecart {
                let xo = self_entity.velocity.load().x;
                let zo = self_entity.velocity.load().z;

                let dir = Vector3::new(xo, 0.0, zo).normalize();
                let facing = Vector3::new(
                    f64::from(self_entity.yaw.load().to_radians().cos()),
                    0.0,
                    f64::from(self_entity.yaw.load().to_radians().sin()),
                )
                .normalize();

                let dot = dir.dot(&facing).abs();
                if dot >= 0.8 {
                    let vel = self_entity.velocity.load();
                    let ovel = other_entity.velocity.load();

                    let is_self_furnace =
                        self_entity.entity_type.id == EntityType::FURNACE_MINECART.id;
                    let is_other_furnace =
                        other_entity.entity_type.id == EntityType::FURNACE_MINECART.id;

                    if is_other_furnace && !is_self_furnace {
                        self_entity.velocity.store(vel.multiply(0.2, 1.0, 0.2));
                        let mut new_self_vel = self_entity.velocity.load();
                        new_self_vel.x += ovel.x - xa;
                        new_self_vel.z += ovel.z - za;
                        self_entity.velocity.store(new_self_vel);
                        self_entity.send_velocity();

                        other_entity.velocity.store(ovel.multiply(0.95, 1.0, 0.95));
                        other_entity.send_velocity();
                    } else if !is_other_furnace && is_self_furnace {
                        other_entity.velocity.store(ovel.multiply(0.2, 1.0, 0.2));
                        let mut new_other_vel = other_entity.velocity.load();
                        new_other_vel.x += vel.x + xa;
                        new_other_vel.z += vel.z + za;
                        other_entity.velocity.store(new_other_vel);
                        other_entity.send_velocity();

                        self_entity.velocity.store(vel.multiply(0.95, 1.0, 0.95));
                        self_entity.send_velocity();
                    } else {
                        #[allow(clippy::manual_midpoint)]
                        let xdd = (ovel.x + vel.x) / 2.0;
                        #[allow(clippy::manual_midpoint)]
                        let zdd = (ovel.z + vel.z) / 2.0;

                        self_entity.velocity.store(vel.multiply(0.2, 1.0, 0.2));
                        let mut new_self_vel = self_entity.velocity.load();
                        new_self_vel.x += xdd - xa;
                        new_self_vel.z += zdd - za;
                        self_entity.velocity.store(new_self_vel);
                        self_entity.send_velocity();

                        other_entity.velocity.store(ovel.multiply(0.2, 1.0, 0.2));
                        let mut new_other_vel = other_entity.velocity.load();
                        new_other_vel.x += xdd + xa;
                        new_other_vel.z += zdd + za;
                        other_entity.velocity.store(new_other_vel);
                        other_entity.send_velocity();
                    }
                }
            } else {
                // Vanilla `AbstractMinecart.push`
                self_entity.push_by(Vector3::new(-xa, 0.0, -za));
                other_entity.push_by(Vector3::new(xa / 4.0, 0.0, za / 4.0));
            }
        }
    }

    fn is_collidable(&self, _entity: Option<Box<dyn EntityBase>>) -> bool {
        true
    }

    fn init_data_tracker(&self) {
        self.vehicle.send_wobble_metadata();
        match &self.kind {
            MinecartKind::CommandBlock(minecart) => {
                minecart.init_data_tracker(&self.vehicle.entity);
            }
            MinecartKind::Furnace(minecart) => {
                minecart.init_data_tracker(&self.vehicle.entity);
            }
            _ => {}
        }
    }

    fn can_hit(&self) -> bool {
        self.vehicle.entity.is_alive()
    }

    fn damage_with_context(
        &self,
        _caller: &dyn EntityBase,
        amount: f32,
        damage_type: DamageType,
        _position: Option<Vector3<f64>>,
        source: Option<&dyn EntityBase>,
        cause: Option<&dyn EntityBase>,
    ) -> bool {
        let creative = source
            .and_then(EntityBase::get_player)
            .is_some_and(|player| player.gamemode.load() == GameMode::Creative);

        if let MinecartKind::Tnt(minecart) = &self.kind
            && let Some(projectile) = source
            && is_abstract_arrow(projectile.get_entity().entity_type)
            && projectile.get_entity().is_on_fire()
        {
            let world = self.vehicle.entity.world.load();
            let cause =
                cause.and_then(|cause| world.get_entity_by_id(cause.get_entity().entity_id));
            minecart.explode(
                self,
                projectile.get_entity().velocity.load().length_squared(),
                cause,
            );
            if self.vehicle.entity.is_removed() {
                return true;
            }
        }

        let will_break = self.vehicle.entity.is_alive()
            && (creative || self.vehicle.get_damage() + amount * 10.0 > 40.0);

        if let MinecartKind::Tnt(minecart) = &self.kind
            && will_break
            && !creative
        {
            let velocity = self.vehicle.entity.velocity.load();
            let speed_squared = velocity.x.mul_add(velocity.x, velocity.z * velocity.z);
            let ignites = damage_type.has_tag(&tag::DamageType::MINECRAFT_IS_FIRE)
                || damage_type.has_tag(&tag::DamageType::MINECRAFT_IS_EXPLOSION)
                || self.vehicle.entity.fire_ticks.load(Ordering::Relaxed) > 0;
            if ignites || speed_squared >= 0.01 {
                self.vehicle.apply_damage_wobble(amount);
                let fuse = rand::rng().random_range(0..20) + rand::rng().random_range(0..20);
                if self
                    .vehicle
                    .entity
                    .world
                    .load()
                    .level_info
                    .load()
                    .game_rules
                    .tnt_explodes
                {
                    minecart.prime(&self.vehicle.entity, fuse);
                } else {
                    minecart.set_fuse(fuse);
                }
                return true;
            }
        }

        self.vehicle.damage_with_drops(
            amount,
            source,
            self.container().map(Arc::as_ref),
            Some(self.drop_item()),
        )
    }

    fn interact(&self, player: &Arc<Player>, item_stack: &mut ItemStack) -> bool {
        match &self.kind {
            MinecartKind::Chest(minecart) => {
                minecart.interact(&self.vehicle.entity, player);
                true
            }
            MinecartKind::CommandBlock(_) => CommandBlockMinecart::interact(player),
            MinecartKind::Furnace(minecart) => {
                minecart.interact(&self.vehicle.entity, player, item_stack)
            }
            MinecartKind::Hopper(minecart) => {
                minecart.interact(&self.vehicle.entity, player);
                true
            }
            MinecartKind::Rideable(_) => RideableMinecart::interact(&self.vehicle.entity, player),
            MinecartKind::Spawner(_) | MinecartKind::Tnt(_) | MinecartKind::Other => false,
        }
    }

    fn move_entity(&self, caller: &dyn EntityBase, motion: Vector3<f64>) {
        let to_position = self.vehicle.entity.pos.load().add(&motion);
        self.vehicle.entity.move_entity(caller, motion);
        let entity_id = self.vehicle.entity.entity_id;
        let world = self.vehicle.entity.world.load().clone();
        if let Some(dyn_self) = world.get_entity_by_id(entity_id) {
            let should_continue = dyn_self.push_entities(caller);
            if should_continue {
                let current_pos = dyn_self.get_entity().pos.load();
                let back_motion = to_position.sub(&current_pos);
                dyn_self.get_entity().move_entity(caller, back_motion);
            }
        }
    }

    fn cast_any(&self) -> &dyn std::any::Any {
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::entity::ai::test_support::world;
    use sculith_util::text::TextComponent;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    #[tokio::test]
    async fn activator_rails_dismount_both_editions_only_when_powered() -> TestResult {
        use sculith_world::world::BlockFlags;

        let dir = tempfile::tempdir()?;
        crate::content::install_for_test(&dir)?;
        let (server, world, [bedrock, java], client) =
            crate::net::bedrock::mixed_content_session(&dir, "all").await;
        let pos = BlockPos::new(4, 64, 4);
        let flags = BlockFlags::SKIP_BLOCK_ADDED_CALLBACK | BlockFlags::UPDATE_KNOWN_SHAPE;
        world.set_block_state(&pos.down(), Block::STONE.default_state.id, flags);
        for rider in [bedrock, java.clone()] {
            let start = Vector3::new(4.5, 64.0 + RAIL_HEIGHT_OFFSET, 4.5);
            let cart = Arc::new(MinecartEntity::new(Entity::new(
                world.clone(),
                start,
                &EntityType::MINECART,
            )));
            world.spawn_entity_non_save(cart.clone());
            let vehicle = cart.get_entity();
            let passenger = rider.get_entity();
            let rail = &Block::ACTIVATOR_RAIL;
            let mut state = PoweredRailLikeProperties::default(rail);
            state.powered = false;
            world.set_block_state(&pos, state.to_state_id(rail), flags);
            vehicle.add_passenger(cart.clone(), rider.clone());
            cart.tick(cart.as_ref(), &server);
            assert!(vehicle.has_passenger(passenger.entity_id));
            assert!(passenger.has_vehicle());

            state.powered = true;
            world.set_block_state(&pos, state.to_state_id(rail), flags);
            cart.tick(cart.as_ref(), &server);
            assert!(!vehicle.has_passengers());
            assert!(!passenger.has_vehicle());
            assert_eq!(passenger.riding_cooldown.load(Ordering::Relaxed), 60);
            world.remove_entity(cart.as_ref());
        }

        world.players.store(Arc::default());
        java.client.java().ok_or("missing Java session")?.close();
        client.close().await;
        world.level.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn powered_rails_launch_stopped_carts_away_from_the_end_stop() -> TestResult {
        use RailShapeStraight::{AscendingEast, EastWest, NorthSouth};
        use sculith_world::world::BlockFlags;

        let dir = tempfile::tempdir()?;
        crate::content::install_for_test(&dir)?;
        let (server, world, [_, java], client) =
            crate::net::bedrock::mixed_content_session(&dir, "all").await;
        let pos = BlockPos::new(4, 64, 4);
        let start = Vector3::new(4.5, 64.0 + RAIL_HEIGHT_OFFSET, 4.5);
        let flags = BlockFlags::SKIP_BLOCK_ADDED_CALLBACK | BlockFlags::UPDATE_KNOWN_SHAPE;
        world.set_block_state(&pos.down(), Block::REDSTONE_BLOCK.default_state.id, flags);
        for (shape, end, wall, powered, x, z) in [
            (EastWest, pos.west(), &Block::STONE, true, 0.02, 0.0),
            (EastWest, pos.east(), &Block::STONE, true, -0.02, 0.0),
            (NorthSouth, pos.north(), &Block::STONE, true, 0.0, 0.02),
            (NorthSouth, pos.south(), &Block::STONE, true, 0.0, -0.02),
            (EastWest, pos.west(), &Block::AIR, true, 0.0, 0.0),
            (EastWest, pos.west(), &Block::GLASS, true, 0.0, 0.0),
            (EastWest, pos.north(), &Block::STONE, true, 0.0, 0.0),
            (EastWest, pos.west(), &Block::STONE, false, 0.0, 0.0),
            (AscendingEast, pos.west(), &Block::STONE, true, 0.0, 0.0),
        ] {
            let mut rail = PoweredRailLikeProperties::default(&Block::POWERED_RAIL);
            rail.shape = shape;
            rail.powered = powered;
            world.set_block_state(&pos, rail.to_state_id(&Block::POWERED_RAIL), flags);
            world.set_block_state(&end, wall.default_state.id, flags);
            let entity = Entity::new(world.clone(), start, &EntityType::MINECART);
            let cart = MinecartEntity::new(entity);
            let expected = Vector3::new(x, 0.0, z);
            cart.tick(&cart, &server);
            let launch = cart.get_entity().velocity.load();
            assert!((launch - expected).length_squared() < 1e-12);
            cart.tick(&cart, &server);
            let movement = cart.get_entity().pos.load() - start;
            assert!((movement - expected).length_squared() < 1e-12);
            if expected.length_squared() > 0.0 {
                let velocity = cart.get_entity().velocity.load();
                assert!(velocity.dot(&expected) > expected.length_squared());

                // Enter the stop with speed. The first tick clips the
                // movement and relaunches, the next must leave the wall.
                let entity = Entity::new(world.clone(), start, &EntityType::MINECART);
                let incoming = Arc::new(MinecartEntity::new(entity));
                world.spawn_entity_non_save(incoming.clone());
                let base = incoming.get_entity();
                base.velocity.store(expected * -10.0);
                incoming.tick(incoming.as_ref(), &server);
                assert!(base.horizontal_collision.load(Ordering::Relaxed));
                assert!((base.velocity.load() - expected).length_squared() < 1e-12);
                let contact = base.pos.load();
                incoming.tick(incoming.as_ref(), &server);
                assert!((base.pos.load() - contact).dot(&expected) > 0.0);
                world.remove_entity(incoming.as_ref());
            }
            world.set_block_state(&end, Block::AIR.default_state.id, flags);
        }

        world.players.store(Arc::default());
        java.client.java().ok_or("missing Java session")?.close();
        client.close().await;
        world.level.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn command_block_minecart_nbt_and_activation_cooldown() -> TestResult {
        let folder = tempfile::tempdir()?;
        let world = world(&folder);
        let cart = MinecartEntity::new(Entity::new(
            world.clone(),
            Vector3::new(0.5, 64.0, 0.5),
            &EntityType::COMMAND_BLOCK_MINECART,
        ));

        let mut nbt = NbtCompound::new();
        nbt.put_string("Command", "Searge".to_string());
        nbt.put_bool("TrackOutput", true);
        nbt.put_long("LastExecution", 12);
        cart.read_nbt_non_mut(&nbt);

        let Some(cb) = cart.command_block() else {
            return Err("expected CommandBlockMinecart".into());
        };
        assert_eq!(cb.get_command(), "Searge");
        assert_eq!(cb.get_success_count(), 0);

        // Fewer than 4 ticks elapsed since `last_activated` (0): must not activate.
        for _ in 0..3 {
            cb.step_tick();
            cb.activate(&cart.vehicle.entity);
        }
        assert_eq!(cb.get_success_count(), 0);

        // Tick 4 reaches ACTIVATION_DELAY (4) and triggers the command.
        cb.step_tick();
        cb.activate(&cart.vehicle.entity);
        assert_eq!(cb.get_success_count(), 1);
        assert_eq!(
            cb.get_last_output_or_empty(),
            TextComponent::text("#itzlipofutzli")
        );

        let mut saved = NbtCompound::new();
        cart.write_nbt(&mut saved);
        assert_eq!(saved.get_string("Command"), Some("Searge"));
        assert_eq!(saved.get_int("SuccessCount"), Some(1));
        assert_eq!(saved.get_bool("TrackOutput"), Some(true));
        assert!(saved.get("LastOutput").is_some());

        // Setting TrackOutput=false clears LastOutput on load and omits it on save.
        let mut no_track = saved.clone();
        no_track.put_bool("TrackOutput", false);
        cart.read_nbt_non_mut(&no_track);
        let mut saved_no_track = NbtCompound::new();
        cart.write_nbt(&mut saved_no_track);
        assert!(saved_no_track.get("LastOutput").is_none());

        world.level.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn spawner_minecart_nbt_roundtrip() -> TestResult {
        let folder = tempfile::tempdir()?;
        let world = world(&folder);
        let cart = MinecartEntity::new(Entity::new(
            world.clone(),
            Vector3::new(0.5, 64.0, 0.5),
            &EntityType::SPAWNER_MINECART,
        ));

        let mut spawn_entity = NbtCompound::new();
        spawn_entity.put_string("id", "minecraft:pig".to_string());
        let mut spawn_data = NbtCompound::new();
        spawn_data.put_compound("entity", spawn_entity);
        let mut rules = NbtCompound::new();
        rules.put_int("sky_light_limit", 15);
        spawn_data.put_compound("custom_spawn_rules", rules);

        let mut nbt = NbtCompound::new();
        nbt.put_short("Delay", 45);
        nbt.put_short("MinSpawnDelay", 100);
        nbt.put_short("MaxSpawnDelay", 300);
        nbt.put_short("SpawnCount", 2);
        nbt.put_short("SpawnRange", 3);
        nbt.put_short("MaxNearbyEntities", 5);
        nbt.put_short("RequiredPlayerRange", 12);
        nbt.put_compound("SpawnData", spawn_data);

        cart.read_nbt_non_mut(&nbt);

        let mut saved = NbtCompound::new();
        cart.write_nbt(&mut saved);
        assert_eq!(saved.get_short("Delay"), Some(45));
        assert_eq!(saved.get_short("MinSpawnDelay"), Some(100));
        assert_eq!(saved.get_short("MaxSpawnDelay"), Some(300));
        assert_eq!(saved.get_short("SpawnCount"), Some(2));
        assert_eq!(saved.get_short("SpawnRange"), Some(3));
        assert_eq!(saved.get_short("MaxNearbyEntities"), Some(5));
        assert_eq!(saved.get_short("RequiredPlayerRange"), Some(12));
        assert_eq!(
            saved
                .get_compound("SpawnData")
                .and_then(|data| data.get_compound("custom_spawn_rules"))
                .and_then(|rules| rules.get_int("sky_light_limit")),
            Some(15)
        );
        assert_eq!(
            saved
                .get_compound("SpawnData")
                .and_then(|d| d.get_compound("entity"))
                .and_then(|e| e.get_string("id")),
            Some("minecraft:pig")
        );

        world.level.shutdown().await;
        Ok(())
    }
}
