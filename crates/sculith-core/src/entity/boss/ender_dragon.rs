use sculith_data::damage::DamageType;
use sculith_data::entity::EntityType;
use sculith_data::{
    BlockStateId,
    tag::{self, Taggable},
};
use sculith_nbt::compound::NbtCompound;
use sculith_protocol::{VarInt, bedrock::client::set_actor_data::entity_data_flag};
use sculith_util::math::{
    boundingbox::EntityDimensions, position::BlockPos, vector3::Vector3, wrap_degrees,
};
use sculith_world::{chunk::ChunkHeightmapType, world::BlockFlags};
use std::sync::atomic::{AtomicU8, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, Weak};

use crate::entity::{
    Entity, EntityBase,
    ai::brain::memory::codec::{block_pos_from_tag, block_pos_to_tag},
    living::LivingEntity,
    mob::{Mob, MobEntity},
    player::Player,
};
use crate::world::World;

mod flight;
pub mod flight_history;
pub mod phase;

use flight_history::DragonFlightHistory;
use phase::{EnderDragonPhase, PhaseManager};

pub const NODE_COUNT: usize = 24;
pub const NODE_Y: i32 = 105;
pub const NODE_REACH_SQ: f64 = 100.0;
pub const DEATH_TIMER_MAX: i32 = 200;
const DEATH_TARGET: &str = "sculith:death_target";
const PERCH_TICKS: &str = "sculith:perch_ticks";
const FLAME_COUNT: &str = "sculith:flame_count";
const BREATH_CLOUD: &str = "sculith:breath_cloud";
const BREATH_CLOUD_TICK: u32 = 10;
const BREATH_END_TICK: u32 = 200;
const BREATH_LIMIT: u8 = 4;
const GROWL_COOLDOWN_BASE: i32 = 200;
const FLAP_SPEED: f32 = 0.2;
pub const FLY_ACCEL: f64 = 0.1;
pub const FLY_SPEED: f64 = 0.6;
const ARENA_RADIUS: f64 = 192.0;

const NODE_ADJACENCY: [u32; NODE_COUNT] = [
    6146, 8197, 8202, 16404, 32808, 32848, 65696, 131392, 131712, 263424, 526848, 525313, 1581057,
    3166214, 2138120, 6373424, 4358208, 12910976, 9044480, 9706496, 15216640, 13688832, 11763712,
    8257536,
];

#[derive(Clone, Copy, Default, Debug)]
pub struct DragonNode {
    pub x: f64,
    pub y: f64,
    pub z: f64,
}

impl DragonNode {
    #[must_use]
    pub const fn new(x: f64, y: f64, z: f64) -> Self {
        Self { x, y, z }
    }

    #[inline]
    #[must_use]
    pub fn dist_sq(&self, other: &Self) -> f64 {
        let (dx, dy, dz) = (self.x - other.x, self.y - other.y, self.z - other.z);
        dx * dx + dy * dy + dz * dz
    }

    #[inline]
    #[must_use]
    pub fn dist_sq_vec(&self, v: Vector3<f64>) -> f64 {
        let (dx, dy, dz) = (self.x - v.x, self.y - v.y, self.z - v.z);
        dx * dx + dy * dy + dz * dz
    }

    #[inline]
    #[must_use]
    pub const fn as_vec3(&self) -> Vector3<f64> {
        Vector3::new(self.x, self.y, self.z)
    }
}

#[derive(PartialEq, Clone, Copy)]
struct OrderedFloat(f64);

impl Eq for OrderedFloat {}

impl PartialOrd for OrderedFloat {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for OrderedFloat {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.0.total_cmp(&other.0)
    }
}

#[must_use]
pub fn find_path(
    nodes: &[Option<DragonNode>; NODE_COUNT],
    from: usize,
    to: usize,
    final_node: Option<DragonNode>,
) -> Vec<usize> {
    if from == to && final_node.is_none() {
        return vec![];
    }

    let mut g = [f64::MAX; NODE_COUNT];
    let mut came_from = [NODE_COUNT; NODE_COUNT];
    let mut closed = [false; NODE_COUNT];
    let mut open: std::collections::BinaryHeap<(OrderedFloat, usize)> =
        std::collections::BinaryHeap::new();

    let h = |n: usize| -> f64 {
        if let Some(target) = final_node
            && let Some(node) = nodes[n]
        {
            return node.dist_sq(&target).sqrt();
        }
        match (nodes[n], nodes[to]) {
            (Some(a), Some(b)) => a.dist_sq(&b).sqrt(),
            _ => 0.0,
        }
    };

    g[from] = 0.0;
    open.push((OrderedFloat(-h(from)), from));

    'outer: while let Some((_, cur)) = open.pop() {
        if closed[cur] {
            continue;
        }
        if cur == to {
            break 'outer;
        }
        closed[cur] = true;

        let adj = NODE_ADJACENCY[cur];
        for nbr in 0..NODE_COUNT {
            if (adj >> nbr) & 1 == 0 || closed[nbr] {
                continue;
            }
            let (Some(cn), Some(nn)) = (nodes[cur], nodes[nbr]) else {
                continue;
            };
            let ng = g[cur] + cn.dist_sq(&nn).sqrt();
            if ng < g[nbr] {
                g[nbr] = ng;
                came_from[nbr] = cur;
                open.push((OrderedFloat(-(ng + h(nbr))), nbr));
            }
        }
    }

    let mut path = Vec::new();
    let mut cur = to;
    while cur != NODE_COUNT {
        path.push(cur);
        cur = came_from[cur];
    }
    path.reverse();
    if path.first() == Some(&from) {
        path.remove(0);
    }
    path
}

// Java creates these hitboxes locally in head, neck, body, tail and wing order.
const PART_SIZES: [(f32, f32); 8] = [
    (1.0, 1.0),
    (3.0, 3.0),
    (5.0, 3.0),
    (2.0, 2.0),
    (2.0, 2.0),
    (2.0, 2.0),
    (4.0, 2.0),
    (4.0, 2.0),
];
pub(crate) const DRAGON_ID_COUNT: i32 = PART_SIZES.len() as i32 + 1;

pub struct EnderDragonPart {
    pub entity: Entity,
    pub dragon_uuid: uuid::Uuid,
}

impl EnderDragonPart {
    pub const fn new(entity: Entity, dragon_uuid: uuid::Uuid) -> Self {
        Self {
            entity,
            dragon_uuid,
        }
    }

    // Called only after a Java attack misses the ordinary actor index. The
    // first registered predecessor must be the parent of this reserved ID.
    pub(crate) fn by_id(world: &World, id: i32) -> Option<Arc<dyn EntityBase>> {
        for offset in 1..DRAGON_ID_COUNT {
            let Some(actor) = world.get_entity_by_id(id.wrapping_sub(offset)) else {
                continue;
            };
            let dragon = actor.cast_any().downcast_ref::<EnderDragonEntity>()?;
            let part = dragon.parts.get((offset - 1) as usize)?;
            let base = &part.entity;
            if base.entity_id != id || base.is_removed() || !dragon.is_live_in(world) {
                return None;
            }
            return Some(part.clone());
        }
        None
    }
}

impl EntityBase for EnderDragonPart {
    fn get_entity(&self) -> &Entity {
        &self.entity
    }

    fn damage_with_context(
        &self,
        _caller: &dyn EntityBase,
        amount: f32,
        damage_type: DamageType,
        position: Option<Vector3<f64>>,
        source: Option<&dyn EntityBase>,
        cause: Option<&dyn EntityBase>,
    ) -> bool {
        let world = self.entity.world.load();
        let Some(actor) = world.get_entity_by_uuid(self.dragon_uuid) else {
            return false;
        };
        let Some(dragon) = actor.cast_any().downcast_ref::<EnderDragonEntity>() else {
            return false;
        };
        // A reloaded dragon can have the same UUID but a new set of parts.
        let is_hit = |part: &Arc<Self>| std::ptr::eq(part.as_ref(), self);
        let Some(index) = dragon.parts.iter().position(is_hit) else {
            return false;
        };
        if !dragon.is_live_in(&world) || self.entity.is_removed() {
            return false;
        }
        let damage = if index < 2 {
            amount
        } else {
            amount.mul_add(0.25, amount.min(1.0))
        };
        actor.damage_with_context(actor.as_ref(), damage, damage_type, position, source, cause)
    }

    fn cast_any(&self) -> &dyn std::any::Any {
        self
    }

    fn get_living_entity(&self) -> Option<&LivingEntity> {
        None
    }
    fn can_hit(&self) -> bool {
        true
    }
}

pub struct EnderDragonEntity {
    pub mob_entity: MobEntity,
    pub parts: Vec<Arc<EnderDragonPart>>,

    pub flight_history: Mutex<DragonFlightHistory>,
    pub flap_time: Mutex<f32>,
    pub o_flap_time: Mutex<f32>,

    pub in_wall: Mutex<bool>,
    pub dragon_death_time: Mutex<i32>,
    pub sitting_damage_received: Mutex<f32>,

    pub nodes_initialized: Mutex<bool>,

    pub fight_origin: Mutex<BlockPos>,

    pub phase_manager: PhaseManager,
    pub phase: Mutex<EnderDragonPhase>,
    pub growl_time: Mutex<i32>,
    pub yaw_rot_accel: Mutex<f32>,
    pub holding_pattern_clockwise: Mutex<bool>,
    pub target_location: Mutex<Option<Vector3<f64>>>,
    pub fireball_charge: Mutex<i32>,

    pub nodes: Mutex<[Option<DragonNode>; NODE_COUNT]>,
    pub path: Mutex<Vec<usize>>,
    pub target_node: Mutex<usize>,

    pub target_player: Mutex<Option<uuid::Uuid>>,
    phase_ticks: AtomicU32,
    flame_count: AtomicU8,
    breath_cloud: Mutex<Option<uuid::Uuid>>,
    // A reloaded crystal with the same saved UUID is a different connection.
    healing_crystal: Mutex<Option<Weak<dyn EntityBase>>>,
}

impl EnderDragonEntity {
    pub fn new(entity: Entity) -> Arc<Self> {
        entity.no_physics.store(true, Ordering::Relaxed);
        // The fight spawns a live-only actor without the usual tracker init hook.
        entity.set_synced_data(
            sculith_data::tracked_data::ender_dragon::PHASE,
            VarInt(EnderDragonPhase::Circling.network_id()),
        );
        let base_id = entity.entity_id;
        let dragon_uuid = entity.entity_uuid;
        let world = entity.world.load_full();

        let mut parts = Vec::with_capacity(PART_SIZES.len());
        for (index, (width, height)) in PART_SIZES.into_iter().enumerate() {
            let part_entity = Entity::from_uuid_with_id(
                base_id.wrapping_add(index as i32 + 1),
                uuid::Uuid::new_v4(),
                world.clone(),
                entity.pos.load(),
                &EntityType::ENDER_DRAGON,
            );
            let dimensions = EntityDimensions::new(width, height, height * 0.85);
            part_entity.set_default_dimensions(dimensions);
            parts.push(Arc::new(EnderDragonPart::new(part_entity, dragon_uuid)));
        }

        let dragon = Arc::new(Self {
            mob_entity: MobEntity::new(entity),
            parts,
            flight_history: Mutex::new(DragonFlightHistory::default()),
            flap_time: Mutex::new(0.0),
            o_flap_time: Mutex::new(0.0),
            in_wall: Mutex::new(false),
            dragon_death_time: Mutex::new(0),
            sitting_damage_received: Mutex::new(0.0),
            nodes_initialized: Mutex::new(false),
            fight_origin: Mutex::new(BlockPos::new(0, 128, 0)),
            phase_manager: PhaseManager::new(),
            phase: Mutex::new(EnderDragonPhase::Circling),
            growl_time: Mutex::new(GROWL_COOLDOWN_BASE),
            yaw_rot_accel: Mutex::new(0.0),
            holding_pattern_clockwise: Mutex::new(true),
            target_location: Mutex::new(None),
            fireball_charge: Mutex::new(0),
            nodes: Mutex::new([None; NODE_COUNT]),
            path: Mutex::new(Vec::new()),
            target_node: Mutex::new(0),
            target_player: Mutex::new(None),
            phase_ticks: AtomicU32::new(0),
            flame_count: AtomicU8::new(0),
            breath_cloud: Mutex::new(None),
            healing_crystal: Mutex::new(None),
        });
        dragon.tick_parts();
        dragon
    }

    pub(crate) fn is_live_in(&self, world: &World) -> bool {
        let living = &self.mob_entity.living_entity;
        !living.entity.is_removed()
            && !living.is_dead_or_dying()
            && !self.is_dying()
            && std::ptr::eq(living.entity.world.load().as_ref(), world)
    }

    /// Bedrock reports only the actor ID. Prefer the first part on the
    /// server-side sight line, or the nearest reachable part for off-centre
    /// touch input. The actor's enclosing box is never a damage surface.
    pub(crate) fn melee_part(&self, player: &Player, reach: f64) -> Option<&Arc<EnderDragonPart>> {
        if !reach.is_finite() || reach <= 0.0 || !self.is_live_in(&player.world()) {
            return None;
        }
        let eye = player.eye_position();
        let ray = player.get_looking_vector() * reach;
        let mut aimed = None;
        let mut first = f64::INFINITY;
        let mut closest = None;
        let mut distance = reach * reach;
        for part in &self.parts {
            if part.entity.is_removed() {
                continue;
            }
            let bounds = part.entity.bounding_box.load();
            let gap = bounds.squared_magnitude(eye);
            if !gap.is_finite() || gap >= reach * reach {
                continue;
            }
            if let Some(time) = bounds.ray_intersection(eye, ray)
                && time < first
            {
                first = time;
                aimed = Some(part);
            }
            if gap < distance {
                distance = gap;
                closest = Some(part);
            }
        }
        aimed.or(closest)
    }

    pub fn set_fight_origin(&self, pos: BlockPos) {
        if let (Ok(mut initialized), Ok(mut origin)) = (
            self.nodes_initialized.try_lock(),
            self.fight_origin.try_lock(),
        ) && *origin != pos
        {
            *origin = pos;
            *initialized = false;
        }
    }

    fn current_phase(&self) -> EnderDragonPhase {
        *self
            .phase
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(crate) fn is_dying(&self) -> bool {
        self.current_phase() == EnderDragonPhase::Dying
    }

    pub fn set_phase(&self, phase_type: EnderDragonPhase) {
        let mut phase_lock = self
            .phase
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let old = *phase_lock;
        if old == phase_type || old == EnderDragonPhase::Dying {
            return;
        }

        self.phase_manager.get_phase(old).end(self);
        let breath = self
            .breath_cloud
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        self.path
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
        self.set_flight_target(None);
        self.phase_ticks.store(0, Ordering::Relaxed);

        *phase_lock = phase_type;
        self.phase_manager.get_phase(phase_type).begin(self);
        let entity = &self.mob_entity.living_entity.entity;
        entity.set_synced_data(
            sculith_data::tracked_data::ender_dragon::PHASE,
            VarInt(phase_type.network_id()),
        );
        drop(phase_lock);

        if old.is_sitting() != phase_type.is_sitting() {
            entity.set_bedrock_flag(entity_data_flag::SITTING, phase_type.is_sitting());
        }
        if let Some(id) = breath {
            let world = entity.world.load();
            if let Some(cloud) = world.get_entity_by_uuid(id) {
                if phase::SitBreathingPhase::owns_cloud(entity.entity_uuid, cloud.as_ref()) {
                    cloud.get_entity().remove();
                }
            } else {
                world.defer_breath_cleanup(entity.entity_uuid, id);
            }
        }
    }

    fn restore_perch(&self, phase: EnderDragonPhase, nbt: &NbtCompound) {
        let breathing = phase == EnderDragonPhase::SitBreathing;
        if let Some(count) = nbt.get_int(FLAME_COUNT) {
            // Entering the breathing phase already counted this attack.
            let first = i32::from(breathing);
            let last = i32::from(BREATH_LIMIT) - i32::from(!breathing);
            self.flame_count
                .store(count.clamp(first, last) as u8, Ordering::Relaxed);
        }
        if let Some(ticks) = nbt.get_int(PERCH_TICKS) {
            let elapsed = ticks.clamp(0, (BREATH_END_TICK - 1) as i32) as u32;
            self.phase_ticks.store(elapsed, Ordering::Relaxed);
        }
        // The cloud can be restored from a different chunk after the dragon.
        // Resolve and validate its owner and kind only when the phase ends.
        if breathing
            && self.phase_ticks.load(Ordering::Relaxed) >= BREATH_CLOUD_TICK
            && nbt.has(BREATH_CLOUD)
        {
            *self
                .breath_cloud
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = nbt.get_uuid(BREATH_CLOUD);
        }
    }

    fn ensure_nodes_initialized(&self) {
        let mut initialized = self
            .nodes_initialized
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if *initialized {
            return;
        }

        let world = self.mob_entity.living_entity.entity.world.load();
        let fight_origin = self
            .fight_origin
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        let mut nodes = self
            .nodes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for i in 0..NODE_COUNT {
            let mut y_adjustment = 5;
            let node_x;
            let node_z;

            if i < 12 {
                node_x = fight_origin.0.x
                    + (60.0 * ((i as f32) * std::f32::consts::TAU / 12.0).cos()) as i32;
                node_z = fight_origin.0.z
                    + (60.0 * ((i as f32) * std::f32::consts::TAU / 12.0).sin()) as i32;
            } else if i < 20 {
                let multiplier = i - 12;
                node_x = fight_origin.0.x
                    + (40.0 * ((multiplier as f32) * std::f32::consts::TAU / 8.0).cos()) as i32;
                node_z = fight_origin.0.z
                    + (40.0 * ((multiplier as f32) * std::f32::consts::TAU / 8.0).sin()) as i32;
                y_adjustment += 10;
            } else {
                let multiplier = i - 20;
                node_x = fight_origin.0.x
                    + (20.0 * ((multiplier as f32) * std::f32::consts::TAU / 4.0).cos()) as i32;
                node_z = fight_origin.0.z
                    + (20.0 * ((multiplier as f32) * std::f32::consts::TAU / 4.0).sin()) as i32;
            }

            let height = world.get_heightmap_height(
                ChunkHeightmapType::MotionBlockingNoLeaves,
                node_x,
                node_z,
            );
            let node_y = 73.max(height + 1 + y_adjustment);
            nodes[i] = Some(DragonNode::new(node_x as f64, node_y as f64, node_z as f64));
        }

        *initialized = true;
    }

    pub fn find_closest_node(&self) -> usize {
        let pos = self.mob_entity.living_entity.entity.pos.load();
        self.find_closest_node_to(pos)
    }

    pub fn find_closest_node_to(&self, pos: Vector3<f64>) -> usize {
        self.ensure_nodes_initialized();
        let first = if self.crystal_count() == 0 { 12 } else { 0 };
        let nodes = self
            .nodes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        nodes
            .iter()
            .enumerate()
            .skip(first)
            .filter_map(|(i, n)| n.map(|n| (i, n.dist_sq_vec(pos))))
            .min_by(|a, b| a.1.total_cmp(&b.1))
            .map_or(first, |(i, _)| i)
    }

    #[inline]
    #[must_use]
    pub fn yaw_toward(from: Vector3<f64>, to: Vector3<f64>) -> f32 {
        // The dragon's head points along negative local Z.
        (to.x - from.x).atan2(from.z - to.z).to_degrees() as f32
    }

    pub fn move_relative(&self, speed: f32, relative_movement: Vector3<f64>) {
        let yaw = self.mob_entity.living_entity.entity.yaw.load();
        let movement = Self::get_relative_movement(relative_movement, speed, yaw);
        let entity = &self.mob_entity.living_entity.entity;
        let vel = entity.velocity.load();
        entity.velocity.store(vel + movement);
    }

    fn get_relative_movement(
        relative_movement: Vector3<f64>,
        speed: f32,
        yaw: f32,
    ) -> Vector3<f64> {
        let dist = relative_movement.length_squared();
        if dist < 1.0E-7 {
            return Vector3::new(0.0, 0.0, 0.0);
        }
        let vec = if dist > 1.0 {
            relative_movement.normalize()
        } else {
            relative_movement
        } * (speed as f64);
        let sin = (yaw * (std::f32::consts::PI / 180.0)).sin() as f64;
        let cos = (yaw * (std::f32::consts::PI / 180.0)).cos() as f64;
        Vector3::new(vec.x * cos - vec.z * sin, vec.y, vec.z * cos + vec.x * sin)
    }

    pub fn steer_toward(
        &self,
        pos: Vector3<f64>,
        target: Vector3<f64>,
        fly_speed: f32,
        turn_speed: f32,
    ) {
        let xdd = target.x - pos.x;
        let mut ydd = target.y - pos.y;
        let zdd = target.z - pos.z;
        let dist_sq = xdd * xdd + ydd * ydd + zdd * zdd;

        let horizontal_dist = xdd.hypot(zdd);
        if horizontal_dist > 0.0 {
            ydd = (ydd / horizontal_dist).clamp(-(fly_speed as f64), fly_speed as f64);
        }

        let entity = &self.mob_entity.living_entity.entity;
        let mut vel = entity.velocity.load();
        vel.y += ydd * 0.1;
        entity.velocity.store(vel);

        let yaw = wrap_degrees(entity.yaw.load());
        let aim_diff = target - pos;
        let aim = if aim_diff.length_squared() > 1e-6 {
            aim_diff.normalize()
        } else {
            Vector3::new(0.0, 0.0, 0.0)
        };

        let dir_vec = Vector3::new(
            (yaw * (std::f32::consts::PI / 180.0)).sin() as f64,
            vel.y,
            -(yaw * (std::f32::consts::PI / 180.0)).cos() as f64,
        );
        let dir = if dir_vec.length_squared() > 1e-6 {
            dir_vec.normalize()
        } else {
            Vector3::new(0.0, 0.0, 0.0)
        };

        let dot = (dir.dot(&aim) as f32 + 0.5).max(0.0) / 1.5;
        if xdd.abs() > 1.0E-5 || zdd.abs() > 1.0E-5 {
            let y_rot_d = wrap_degrees(Self::yaw_toward(pos, target) - yaw).clamp(-50.0, 50.0);

            let mut y_rot_a = self
                .yaw_rot_accel
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            *y_rot_a *= 0.8;
            *y_rot_a += y_rot_d * turn_speed;
            entity.yaw.store(yaw + *y_rot_a * 0.1);
        }

        let span = (2.0 / (dist_sq + 1.0)) as f32;
        self.move_relative(
            0.06 * (dot * span + (1.0 - span)),
            Vector3::new(0.0, 0.0, -1.0),
        );

        // Flight advances once before its own drag. Default mob travel would
        // apply a second set of drag coefficients and slide a perched dragon.
        let actual_vel = entity.velocity.load();
        // Obstacles shorten this step without draining the velocity carried
        // into the next one. Contact is sampled after moving all body parts.
        let step = if self.is_obstructed() {
            actual_vel * f64::from(0.8f32)
        } else {
            actual_vel
        };
        entity.move_entity(self, step);
        let actual_dir = if actual_vel.length_squared() > 1e-6 {
            actual_vel.normalize()
        } else {
            Vector3::new(0.0, 0.0, 0.0)
        };
        let slide = 0.8 + 0.15 * (actual_dir.dot(&dir) + 1.0) / 2.0;
        entity.velocity.store(Vector3::new(
            actual_vel.x * slide,
            actual_vel.y * f64::from(0.91f32),
            actual_vel.z * slide,
        ));
    }

    fn is_obstructed(&self) -> bool {
        *self
            .in_wall
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn update_flap_time(&self) {
        let sitting = self
            .phase
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_sitting();
        let mut flap = self
            .flap_time
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut o_flap = self
            .o_flap_time
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        *o_flap = *flap;
        *flap += if sitting {
            0.1
        } else if self.is_obstructed() {
            FLAP_SPEED * 0.5
        } else {
            FLAP_SPEED
        };
        if *flap > std::f32::consts::TAU {
            *flap -= std::f32::consts::TAU;
        }
    }

    fn tick_growl(&self) {
        if self
            .phase
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_sitting()
        {
            return;
        }
        let mut t = self
            .growl_time
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if *t > 0 {
            *t -= 1;
        } else {
            *t = GROWL_COOLDOWN_BASE + rand::random_range(0..100);
        }
    }

    fn attack_with_parts(&self, sitting: bool) {
        let living = &self.mob_entity.living_entity;
        if living.was_hurt_recently() || !living.is_alive() {
            return;
        }
        let world = living.entity.world.load();
        let origin = living.entity.pos.load();
        let in_place = || self.is_live_in(&world) && living.entity.pos.load() == origin;
        let center = self.parts[2].entity.bounding_box.load().get_center();
        let jaws = [0usize, 1].map(|i| self.parts[i].entity.bounding_box.load().expand_all(1.0));
        let wings = [6usize, 7].map(|i| {
            self.parts[i]
                .entity
                .bounding_box
                .load()
                .expand(4.0, 2.0, 4.0)
                .shift(Vector3::new(0.0, -2.0, 0.0))
        });
        let bounds = jaws[0].minmax(&jaws[1]).minmax(&wings[0]).minmax(&wings[1]);
        let attacker: &dyn EntityBase = self;
        for target in world.get_all_at_box(&bounds) {
            if !in_place() {
                return;
            }
            let Some(victim) = target.get_living_entity() else {
                continue;
            };
            let entity = &victim.entity;
            let eligible = || {
                living.can_attack(target.as_ref())
                    && !target.get_player().is_some_and(Player::is_creative)
            };
            if entity.entity_id == living.entity.entity_id || !eligible() {
                continue;
            }
            let hitbox = entity.bounding_box.load();
            let strikes = wings.iter().filter(|wing| wing.intersects(&hitbox)).count();
            if strikes > 0 {
                // The wings push from the body, even while the dragon is
                // perched. A target between the wings receives both pushes.
                let pos = entity.pos.load();
                let dx = pos.x - center.x;
                let dz = pos.z - center.z;
                let scale = 4.0 / (dx * dx + dz * dz).max(0.1);
                let push = Vector3::new(dx * scale, 0.2, dz * scale) * strikes as f64;
                let impulse = entity.fire_knockback_events(4.0, push, Some(&living.entity));
                // A handler can move either actor even within this world.
                if !in_place() {
                    return;
                }
                if !eligible() || entity.pos.load() != pos {
                    continue;
                }
                if let Some(impulse) = impulse {
                    entity.add_velocity(impulse);
                }
            }
            // Cooldown compares damage before armor. A wing followed by a
            // neck hit therefore absorbs armor twice on the two increments.
            let hurt = |amount| {
                if attacker.do_teams_allow_damage(target.as_ref()) {
                    target.damage_with_context(
                        target.as_ref(),
                        amount,
                        DamageType::MOB_ATTACK,
                        None,
                        Some(self),
                        Some(self),
                    );
                }
            };
            if !sitting
                && strikes > 0
                && victim.get_last_hurt_by_mob_timestamp()
                    < entity.tick_count.load(Ordering::Relaxed).saturating_sub(2)
            {
                hurt(5.0);
            }
            if jaws
                .iter()
                .any(|part| part.intersects(&entity.bounding_box.load()))
                && in_place()
                && eligible()
            {
                hurt(10.0);
            }
        }
    }

    fn select_healing_crystal(&self) {
        let actor = self.get_entity();
        let area = actor.bounding_box.load().expand_all(32.0);
        let origin = actor.pos.load();
        let nearest = actor
            .world
            .load()
            .get_entities_at_box(&area)
            .into_iter()
            .filter(|entity| {
                let crystal = entity.get_entity();
                crystal.entity_type == &EntityType::END_CRYSTAL && !crystal.is_removed()
            })
            .min_by(|a, b| {
                let distance = |crystal: &Entity| origin.distance_squared(crystal.pos.load());
                distance(a.get_entity()).total_cmp(&distance(b.get_entity()))
            });
        *self
            .healing_crystal
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            nearest.as_ref().map(Arc::downgrade);
    }

    fn tick_crystal_healing(&self) {
        let living = &self.mob_entity.living_entity;
        let actor = &living.entity;
        if actor.tick_count.load(Ordering::Relaxed) % 10 == 0
            && living.health.load() < living.get_max_health()
        {
            let linked = self
                .healing_crystal
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .as_ref()
                .and_then(Weak::upgrade);
            if let Some(crystal) = linked
                && !crystal.get_entity().is_removed()
                && actor
                    .world
                    .load()
                    .get_entity_by_uuid(crystal.get_entity().entity_uuid)
                    .is_some_and(|live| Arc::ptr_eq(&live, &crystal))
            {
                living.heal(1.0);
            }
        }
        if rand::random_range(0..10) == 0 {
            self.select_healing_crystal();
        }
    }

    fn tick_block_breaking(&self) {
        let world = self.mob_entity.living_entity.entity.world.load();
        let griefing = world.level_info.load().game_rules.mob_griefing;
        let mut obstructed = false;
        // Only the head, neck and body clear blocks. Keep checking all three
        // even if one touches an immune block. Wings and tails can hit actors.
        for part in self.parts.iter().take(3) {
            let bounds = part.entity.bounding_box.load();
            for pos in BlockPos::iterate(bounds.min_block_pos(), bounds.max_block_pos()) {
                let block = world.get_block(&pos);
                if block.is_air() || block.has_tag(&tag::Block::MINECRAFT_DRAGON_TRANSPARENT) {
                    continue;
                }
                if !griefing || block.has_tag(&tag::Block::MINECRAFT_DRAGON_IMMUNE) {
                    obstructed = true;
                } else {
                    world.set_block_state(&pos, BlockStateId::AIR, BlockFlags::NOTIFY_ALL);
                }
            }
        }
        *self
            .in_wall
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = obstructed;
    }

    fn tick_parts(&self) {
        let history = self
            .flight_history
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let p5 = history.get(5);
        let p10 = history.get(10);
        let p0 = history.get(0);

        let tilt = (p5.y - p10.y) as f32 * 10.0 * (std::f32::consts::PI / 180.0);
        let cc_tilt = tilt.cos() as f64;
        let ss_tilt = tilt.sin() as f64;

        let yaw = self.mob_entity.living_entity.entity.yaw.load();
        let rot1 = yaw * (std::f32::consts::PI / 180.0);
        let ss1 = rot1.sin() as f64;
        let cc1 = rot1.cos() as f64;

        let pos = self.mob_entity.living_entity.entity.pos.load();

        // Body
        self.parts[2]
            .entity
            .set_pos(Vector3::new(pos.x + ss1 * 0.5, pos.y, pos.z - cc1 * 0.5));

        // Wings
        self.parts[6].entity.set_pos(Vector3::new(
            pos.x + cc1 * 4.5,
            pos.y + 2.0,
            pos.z + ss1 * 4.5,
        ));
        self.parts[7].entity.set_pos(Vector3::new(
            pos.x - cc1 * 4.5,
            pos.y + 2.0,
            pos.z - ss1 * 4.5,
        ));

        let head_y_offset = if self
            .phase
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_sitting()
        {
            -1.0
        } else {
            p5.y - p0.y
        };

        let yaw_accel = *self
            .yaw_rot_accel
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let rot2 = (yaw - yaw_accel * 0.01) * (std::f32::consts::PI / 180.0);
        let ss2 = rot2.sin() as f64;
        let cc2 = rot2.cos() as f64;

        // Head & Neck
        self.parts[0].entity.set_pos(Vector3::new(
            pos.x + ss2 * 6.5 * cc_tilt,
            pos.y + head_y_offset + ss_tilt * 6.5,
            pos.z - cc2 * 6.5 * cc_tilt,
        ));
        self.parts[1].entity.set_pos(Vector3::new(
            pos.x + ss2 * 5.5 * cc_tilt,
            pos.y + head_y_offset + ss_tilt * 5.5,
            pos.z - cc2 * 5.5 * cc_tilt,
        ));

        // Tails
        for i in 0..3 {
            let pi = history.get(12 + i * 2);
            let rot = yaw * (std::f32::consts::PI / 180.0)
                + (pi.y_rot - p5.y_rot).rem_euclid(360.0).to_radians();
            let ss = rot.sin() as f64;
            let cc = rot.cos() as f64;
            let dd = (i + 1) as f64 * 2.0;

            self.parts[3 + i as usize].entity.set_pos(Vector3::new(
                pos.x - (ss1 * 1.5 + ss * dd) * cc_tilt,
                pos.y + (pi.y - p5.y) - (dd + 1.5) * ss_tilt + 1.5,
                pos.z + (cc1 * 1.5 + cc * dd) * cc_tilt,
            ));
        }
    }

    pub fn ai_step(&self) {
        if self.mob_entity.living_entity.entity.is_removed() {
            return;
        }
        self.ensure_nodes_initialized();
        self.update_flap_time();

        {
            let y = self.mob_entity.living_entity.entity.pos.load().y;
            let yaw = self.mob_entity.living_entity.entity.yaw.load();
            self.flight_history
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .record(y, yaw);
        };

        if !self.is_dying() {
            self.tick_growl();
            self.tick_crystal_healing();
        }

        {
            let world = self.mob_entity.living_entity.entity.world.load();
            if let Some(ref fight_mutex) = world.dragon_fight {
                let living = &self.mob_entity.living_entity;
                if let Ok(mut fight) = fight_mutex.lock() {
                    let custom_name = living.entity.custom_name.load();
                    fight.update_dragon(
                        &world,
                        living.entity.entity_uuid,
                        living.health.load(),
                        living.get_max_health(),
                        custom_name.as_ref().as_ref(),
                    );
                }
            }
        }

        let first = self.current_phase();
        self.phase_manager.get_phase(first).tick(self);
        // A transition gives the new phase a chance to acquire its own target
        // this tick. Never loop through an unbounded chain of phase changes.
        let next = self.current_phase();
        if next != first {
            self.phase_manager.get_phase(next).tick(self);
        }

        let entity = &self.mob_entity.living_entity.entity;
        if entity.is_removed() {
            return;
        }

        let phase_type = self.current_phase();
        let flying = !phase_type.is_sitting() && phase_type != EnderDragonPhase::Dying;
        if flying && let Some(target) = self.flight_target() {
            let phase = self.phase_manager.get_phase(phase_type);
            let speed = entity.velocity.load().horizontal_length() as f32;
            self.steer_toward(
                entity.pos.load(),
                target,
                phase.get_fly_speed(),
                phase.get_turn_speed(speed),
            );
        }
        entity.body_yaw.store(entity.yaw.load());
        entity.head_yaw.store(entity.yaw.load());
        self.tick_parts();
        if flying {
            self.tick_block_breaking();
        }
        if phase_type != EnderDragonPhase::Dying {
            self.attack_with_parts(phase_type.is_sitting());
        }
    }

    pub fn hurt(&self, damage: f32) {
        if self.current_phase().is_sitting() {
            let mut received = self
                .sitting_damage_received
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            *received += damage;
            if *received > self.mob_entity.living_entity.get_max_health() * 0.25 {
                *received = 0.0;
                drop(received);
                self.set_phase(EnderDragonPhase::TakingOff);
            }
        }
    }
}

impl Mob for EnderDragonEntity {
    fn get_mob_entity(&self) -> &MobEntity {
        &self.mob_entity
    }

    /// It looks for players and crystals across the whole arena.
    fn has_global_tick_reach(&self) -> bool {
        true
    }

    fn mob_write_nbt(&self, nbt: &mut NbtCompound) {
        let phase = self.current_phase();
        nbt.put_int("DragonPhase", phase.network_id());
        if phase.is_sitting() {
            nbt.put_int(PERCH_TICKS, self.phase_ticks.load(Ordering::Relaxed) as i32);
            nbt.put_int(
                FLAME_COUNT,
                i32::from(self.flame_count.load(Ordering::Relaxed)),
            );
            let breath = *self
                .breath_cloud
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(id) = breath {
                nbt.put_uuid(BREATH_CLOUD, id);
            }
        } else if phase == EnderDragonPhase::Dying {
            let elapsed = *self
                .dragon_death_time
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            nbt.put_int("DragonDeathTime", elapsed);
            if let Some(goal) = self.flight_target() {
                nbt.put(DEATH_TARGET, block_pos_to_tag(BlockPos::floored_v(goal)));
            }
        }
    }

    fn mob_read_nbt(&self, nbt: &NbtCompound) {
        // Health is authoritative. Stale phase data must never kill a live boss.
        if self.mob_entity.living_entity.health.load() <= 0.0 {
            // Older saves recorded no dragon timer. Finish the fight without
            // replaying XP installments that may already have been paid.
            let elapsed = nbt
                .get_int("DragonDeathTime")
                .filter(|&ticks| ticks >= 0)
                .unwrap_or(DEATH_TIMER_MAX - 1)
                .min(DEATH_TIMER_MAX);
            self.set_phase(EnderDragonPhase::Dying);
            *self
                .dragon_death_time
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = elapsed;
            // Only an unfinished approach has a target. The rising animation
            // must not turn back toward the podium after a reload.
            let goal = nbt.get(DEATH_TARGET).and_then(block_pos_from_tag);
            self.set_flight_target(goal.map(|pos| pos.to_f64()));
        } else if let Some(phase) = nbt
            .get_int("DragonPhase")
            .and_then(|id| self.phase_manager.phase_from_id(id))
            .filter(|phase| *phase != EnderDragonPhase::Dying)
        {
            // Re-enter through the normal transition so metadata and the
            // Bedrock sitting flag agree with the saved Java phase.
            self.set_phase(phase);
            if phase.is_sitting() {
                self.restore_perch(phase, nbt);
            }
        }
        // Placement is restored after construction, before the first AI tick.
        self.tick_parts();
    }

    fn mob_tick(&self, _caller: &dyn EntityBase) {
        // Dead actors no longer run travel, but the dragon owns its 200-tick death.
        if self.is_dying() {
            self.ai_step();
        }
    }

    fn travel(&self, _caller: &dyn EntityBase) -> bool {
        if !self.is_dying() {
            self.ai_step();
        }
        true
    }

    fn ticks_body_rotation(&self) -> bool {
        false
    }

    fn ticks_look_control(&self) -> bool {
        false
    }

    fn mob_hurt_server(
        &self,
        amount: f32,
        damage_type: DamageType,
        position: Option<Vector3<f64>>,
        source: Option<&dyn EntityBase>,
        cause: Option<&dyn EntityBase>,
    ) -> Option<bool> {
        let phase = self.current_phase();
        if phase == EnderDragonPhase::Dying {
            return Some(false);
        }
        // Java 26.4.1 adds thrown items to the projectiles deflected
        // while perching. The older shared registry lacks this damage tag.
        if phase.is_sitting()
            && [
                DamageType::ARROW.id,
                DamageType::THROWN.id,
                DamageType::TRIDENT.id,
                DamageType::WIND_CHARGE.id,
            ]
            .contains(&damage_type.id)
        {
            if let Some(projectile) = source {
                projectile.set_on_fire_for(1.0);
            }
            return Some(false);
        }
        // Zero-damage snowballs still reach the perched deflection above.
        if amount < 0.01 {
            return Some(false);
        }
        // An unowned arrow hits a flying dragon but cannot take health.
        // Returning true preserves piercing and ordinary projectile removal.
        if damage_type.id != DamageType::GENERIC_KILL.id
            && !damage_type.has_tag(&tag::DamageType::MINECRAFT_ALWAYS_HURTS_ENDER_DRAGONS)
            && cause.or(source).and_then(EntityBase::get_player).is_none()
        {
            return Some(true);
        }
        if !phase.is_sitting() {
            return None;
        }
        let living = &self.mob_entity.living_entity;
        let before = living.health.load();
        let applied =
            living.damage_with_context(self, amount, damage_type, position, source, cause);
        if applied {
            self.on_damage(damage_type, source);
            self.hurt((before - living.health.load()).max(0.0));
        }
        Some(applied)
    }

    fn requires_custom_persistence(&self) -> bool {
        true
    }

    fn on_die(&self, _source: Option<&dyn EntityBase>) {
        self.set_phase(EnderDragonPhase::Dying);
    }

    fn on_damage(&self, _damage_type: DamageType, _source: Option<&dyn EntityBase>) {
        let living = &self.mob_entity.living_entity;
        if living.health.load() <= 0.0 {
            self.set_phase(EnderDragonPhase::Dying);
        }
    }

    fn get_mob_gravity(&self) -> f64 {
        0.0
    }
}

pub trait Vector3Ext {
    fn distance_squared(self, other: Self) -> f64;
}

impl Vector3Ext for Vector3<f64> {
    fn distance_squared(self, other: Self) -> f64 {
        let (dx, dy, dz) = (self.x - other.x, self.y - other.y, self.z - other.z);
        dx * dx + dy * dy + dz * dz
    }
}

#[cfg(test)]
mod death_tests;
#[cfg(test)]
mod flight_tests;
