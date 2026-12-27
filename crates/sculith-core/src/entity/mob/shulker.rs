use std::sync::atomic::{AtomicI32, AtomicU8, Ordering};
use std::sync::{Arc, Weak};

use sculith_data::BlockDirection;
use sculith_data::attributes::Attributes;
use sculith_data::damage::DamageType;
use sculith_data::entity::EntityType;
use sculith_data::game_event::GameEvent;
use sculith_data::sound::{Sound, SoundCategory};
use sculith_data::tag::{self, Taggable};
use sculith_data::world::WorldEvent;
use sculith_nbt::compound::NbtCompound;
use sculith_protocol::bedrock::client::set_actor_data::{
    MetadataValue, SyncedActorDataList, entity_data_flag, entity_data_key,
};
use sculith_protocol::codec::var_int::VarInt;
use sculith_protocol::java::client::play::CEntityPositionSync;
use sculith_util::Difficulty;
use sculith_util::atomic_cell::AtomicCell;
use sculith_util::math::boundingbox::BoundingBox;
use sculith_util::math::position::BlockPos;
use sculith_util::math::vector3::Vector3;

use rand::RngExt;

use crate::entity::ai::behavior::hunting::{self, Hunt};
use crate::entity::ai::goal::look_around::RandomLookAroundGoal;
use crate::entity::ai::goal::look_at_entity::LookAtEntityGoal;
use crate::entity::ai::goal::revenge::RevengeGoal;
use crate::entity::ai::goal::{Controls, Goal};
use crate::entity::ai::target_match::TargetMatch;
use crate::entity::attributes::{Modifier, ModifierOperation};
use crate::entity::mob::{Mob, MobEntity};
use crate::entity::projectile::abstract_arrow::is_abstract_arrow;
use crate::entity::projectile::shulker_bullet::ShulkerBulletEntity;
use crate::entity::{Entity, EntityBase};
use crate::plugin::api::events::entity::projectile_launch::ProjectileLaunchEvent;
use crate::world::World;
use crate::world::game_event::GameEventContext;

const DEFAULT_ATTACH_FACE: BlockDirection = BlockDirection::Down;
const NO_COLOR: u8 = 16;
const PEEK_PER_TICK: f32 = 0.05;
const MAX_TELEPORT_DISTANCE: i32 = 8;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Axis {
    X = 0,
    Y = 1,
    Z = 2,
}

trait BlockDirectionExt {
    fn axis_of(self) -> Axis;
}

impl BlockDirectionExt for BlockDirection {
    fn axis_of(self) -> Axis {
        match self {
            Self::East | Self::West => Axis::X,
            Self::Up | Self::Down => Axis::Y,
            Self::North | Self::South => Axis::Z,
        }
    }
}

const SHULKER_HUNTS: &[Hunt] = &[
    Hunt::new(2, TargetMatch::Type(&EntityType::PLAYER), true).gated_by(can_shoot),
    Hunt::new(3, TargetMatch::Enemy, true)
        .gated_by(|mob| can_shoot(mob) && mob.get_team_name().is_some())
        .matching(|hunter, target, _world| {
            let Some(shell) = hunter.cast_any().downcast_ref::<ShulkerEntity>() else {
                return false;
            };
            // The team defense goal searches a slab along the attachment axis.
            let range = hunter
                .get_mob_entity()
                .living_entity
                .get_attribute_value(&Attributes::FOLLOW_RANGE);
            let bounds = hunter.get_entity().bounding_box.load();
            let area = match shell.get_attach_face().axis_of() {
                Axis::X => bounds.expand(4.0, range, range),
                Axis::Y => bounds.expand(range, 4.0, range),
                Axis::Z => bounds.expand(range, range, 4.0),
            };
            area.intersects(&target.entity.bounding_box.load())
        }),
];

fn can_shoot(mob: &dyn Mob) -> bool {
    let actor = mob.get_mob_entity();
    let world = actor.living_entity.entity.world.load();
    !actor.is_no_ai()
        && actor.living_entity.is_alive()
        && world.level_info.load().difficulty != Difficulty::Peaceful
        && world.allows_entity(&EntityType::SHULKER_BULLET)
        && world.allows_entity(&EntityType::SHULKER)
}

pub struct ShulkerEntity {
    pub mob_entity: MobEntity,
    attach_face: AtomicU8,
    peek_amount: AtomicU8,
    color: AtomicU8,
    current_peek_amount: AtomicCell<f32>,
    prev_peek_amount: AtomicCell<f32>,
}

impl ShulkerEntity {
    pub fn new(entity: Entity) -> Arc<Self> {
        let mob_entity = MobEntity::new(entity);
        let shulker = Self {
            mob_entity,
            attach_face: AtomicU8::new(DEFAULT_ATTACH_FACE as u8),
            peek_amount: AtomicU8::new(0),
            color: AtomicU8::new(NO_COLOR),
            current_peek_amount: AtomicCell::new(0.0),
            prev_peek_amount: AtomicCell::new(0.0),
        };
        shulker.update_armor();
        let mob_arc = Arc::new(shulker);
        let mob_weak: Weak<dyn Mob> = {
            let mob_arc: Arc<dyn Mob> = mob_arc.clone();
            Arc::downgrade(&mob_arc)
        };

        {
            let goal_selector = &mob_arc.mob_entity.goals_selector;
            let target_selector = &mob_arc.mob_entity.target_selector;

            goal_selector.add_goal(
                1,
                LookAtEntityGoal::with_default(mob_weak, &EntityType::PLAYER, 8.0),
            );
            goal_selector.add_goal(
                4,
                Box::new(ShulkerAttackGoal::new(Arc::downgrade(&mob_arc))),
            );
            goal_selector.add_goal(7, Box::new(ShulkerPeekGoal::new(Arc::downgrade(&mob_arc))));
            goal_selector.add_goal(8, Box::new(RandomLookAroundGoal::default()));

            target_selector.add_goal(
                1,
                Box::new(
                    RevengeGoal::new(true)
                        .ignoring(|entity_type| entity_type == &EntityType::SHULKER)
                        .alerting_others(),
                ),
            );
            hunting::apply(target_selector, &mob_arc.mob_entity, SHULKER_HUNTS);
        };

        mob_arc
    }

    pub fn get_attach_face(&self) -> BlockDirection {
        BlockDirection::try_from(i32::from(self.attach_face.load(Ordering::Relaxed)))
            .unwrap_or(DEFAULT_ATTACH_FACE)
    }

    fn store_face(&self, face: BlockDirection) -> bool {
        self.attach_face.store(face as u8, Ordering::Relaxed);
        self.get_entity().set_synced_data(
            sculith_data::tracked_data::shulker::ATTACH_FACE_ID,
            VarInt(face as i32),
        )
    }

    pub fn set_attach_face(&self, face: BlockDirection) {
        if self.store_face(face) {
            if self.current_peek_amount.load() > 0.0 {
                let entity = self.get_entity();
                entity.bounding_box.store(self.shell_box(
                    entity.pos.load(),
                    face,
                    self.current_peek_amount.load(),
                ));
            }
            self.send_shell_data();
        }
    }

    pub fn get_color(&self) -> Option<u8> {
        let c = self.color.load(Ordering::Relaxed);
        (c < NO_COLOR).then_some(c)
    }

    pub fn set_color(&self, color: Option<u8>) {
        let val = color.unwrap_or(NO_COLOR).min(NO_COLOR);
        self.color.store(val, Ordering::Relaxed);
        if self
            .get_entity()
            .set_synced_data(sculith_data::tracked_data::shulker::COLOR, val as i8)
        {
            self.send_shell_data();
        }
    }

    pub fn get_raw_peek(&self) -> u8 {
        self.peek_amount.load(Ordering::Relaxed)
    }

    fn shell_data(&self) -> SyncedActorDataList {
        let entity = self.get_entity();
        let mut data = SyncedActorDataList::new();
        let color = self.get_color().map_or(NO_COLOR, |c| 15 - c);
        data.set(
            entity_data_key::VARIANT,
            MetadataValue::Int(i32::from(color)),
        );
        data.set(
            entity_data_key::PEEK_ID,
            MetadataValue::Int(i32::from(self.get_raw_peek())),
        );
        // Bedrock 2225 uses a byte for the face and a short for the attached state.
        data.set(
            entity_data_key::ATTACH_FACE,
            MetadataValue::Byte(self.get_attach_face() as i8),
        );
        data.set(
            entity_data_key::ATTACHED,
            MetadataValue::Short(i16::from(!entity.has_vehicle())),
        );
        data.set(
            entity_data_key::ATTACHED_POSITION,
            MetadataValue::ItemPos(entity.block_pos.load()),
        );
        let target = self
            .mob_entity
            .get_target()
            .filter(|_| self.get_raw_peek() == 100);
        let target_id = target.map_or(0, |actor| i64::from(actor.get_entity().entity_id));
        data.set(entity_data_key::TARGET, MetadataValue::Int64(target_id));
        data.set(
            entity_data_key::FLAGS_TWO,
            MetadataValue::Int64(entity.bedrock_flags_two.load(Ordering::Relaxed)),
        );
        data.set_actor_flag(
            entity_data_flag::FACING_TARGET_TO_RANGE_ATTACK,
            target_id != 0,
        );
        data
    }

    fn send_shell_data(&self) {
        let entity = self.get_entity();
        if entity
            .world
            .load()
            .entity_tracker
            .get_tracked_entity(entity.entity_id)
            .is_some_and(|tracked| tracked.has_bedrock_watchers())
        {
            entity.send_bedrock_actor_data(&self.shell_data());
        }
    }

    fn update_armor(&self) {
        // Use the regular combat path, including toughness, breach and bypass tags.
        const COVERED: &str = "minecraft:covered";
        self.mob_entity
            .living_entity
            .update_attribute(&Attributes::ARMOR, |armor| {
                if self.is_closed() {
                    armor.add_or_replace_modifier(Modifier {
                        id: COVERED.to_owned(),
                        amount: 20.0,
                        operation: ModifierOperation::Add,
                    });
                } else {
                    armor.remove_modifier(COVERED);
                }
            });
    }

    fn store_peek(&self, amount: u8) -> bool {
        self.peek_amount.store(amount, Ordering::Relaxed);
        self.update_armor();
        self.get_entity()
            .set_synced_data(sculith_data::tracked_data::shulker::PEEK_ID, amount)
    }

    fn sync_peek(&self, amount: u8) {
        if self.store_peek(amount) {
            self.send_shell_data();
        }
    }

    pub fn set_raw_peek(&self, amount: u8) {
        let amount = amount.min(100);
        let old = self.get_raw_peek();
        if amount == old {
            return;
        }
        self.sync_peek(amount);
        if old != 0 && amount != 0 {
            return;
        }
        let entity = self.get_entity();
        let world = entity.world.load();
        let pos = entity.pos.load();
        let (sound, event) = if amount == 0 {
            (Sound::EntityShulkerClose, GameEvent::ContainerClose)
        } else {
            (Sound::EntityShulkerOpen, GameEvent::ContainerOpen)
        };
        if !entity.is_silent() {
            world.play_sound_fine(sound, SoundCategory::Hostile, &pos, 1.0, 1.0);
        }
        world.emit_game_event_with_context(
            event.name(),
            pos,
            &GameEventContext {
                source_entity: Some(self),
            },
        );
    }

    pub fn is_closed(&self) -> bool {
        self.peek_amount.load(Ordering::Relaxed) == 0
    }

    fn update_peek_amount(&self) -> bool {
        let current = self.current_peek_amount.load();
        self.prev_peek_amount.store(current);
        let target = f32::from(self.get_raw_peek()) * 0.01;

        if (current - target).abs() < 1e-6 {
            return false;
        }

        let new = if current > target {
            (current - PEEK_PER_TICK).max(target)
        } else {
            (current + PEEK_PER_TICK).min(target)
        };

        self.current_peek_amount.store(new);
        true
    }

    fn shell_box(&self, position: Vector3<f64>, face: BlockDirection, peek: f32) -> BoundingBox {
        let entity = self.get_entity();
        let size = entity.entity_dimension.load();
        let base = Entity::make_bounding_box(entity.entity_type, position, &size);
        let offset = face.opposite().to_offset();
        // The lid eases in and out over twenty ticks.
        let extension =
            f64::from(size.width) * 0.5 * (1.0 - (f64::from(peek) * std::f64::consts::PI).cos());
        base.expand_towards(
            f64::from(offset.x) * extension,
            f64::from(offset.y) * extension,
            f64::from(offset.z) * extension,
        )
    }

    fn move_lid(&self) {
        let entity = self.get_entity();
        let pos = entity.pos.load();
        let face = self.get_attach_face();
        let old = self.shell_box(pos, face, self.prev_peek_amount.load());
        let new = self.shell_box(pos, face, self.current_peek_amount.load());
        entity.bounding_box.store(new);
        if self.current_peek_amount.load() <= self.prev_peek_amount.load() {
            return;
        }
        let mut swept = new;
        match face {
            BlockDirection::Down => swept.min.y = old.max.y,
            BlockDirection::Up => swept.max.y = old.min.y,
            BlockDirection::North => swept.min.z = old.max.z,
            BlockDirection::South => swept.max.z = old.min.z,
            BlockDirection::West => swept.min.x = old.max.x,
            BlockDirection::East => swept.max.x = old.min.x,
        }
        let delta = (new.max - old.max) + (new.min - old.min);
        for other in entity.world.load().get_all_at_box(&swept) {
            let body = other.get_entity();
            if body.entity_type == &EntityType::SHULKER
                || body.no_physics.load(Ordering::Relaxed)
                || body.is_removed()
                || other.is_spectator()
                || entity.is_passenger_of_same_vehicle(body)
            {
                continue;
            }
            let motion = body.collide(delta, other.as_ref()).movement;
            if motion.length_squared() <= 1.0e-12 {
                continue;
            }
            if let Some(player) = other.get_player() {
                // A player controls its own movement. Avoid teleporting it every lid tick.
                let velocity = body.velocity.load();
                let direction = motion.normalize();
                let missing = motion.length() - velocity.dot(&direction);
                if missing > 0.0 {
                    player.set_velocity(velocity + direction * missing);
                }
            } else {
                body.move_pos(motion);
            }
        }
    }

    fn find_attachable_face(&self, pos: &BlockPos) -> Option<BlockDirection> {
        BlockDirection::all()
            .into_iter()
            .find(|&face| self.can_stay_at(pos, face))
    }

    fn can_stay_at(&self, pos: &BlockPos, face: BlockDirection) -> bool {
        let world = self.get_entity().world.load();
        let support = pos.offset(face.to_offset());
        if !world
            .get_block_state_if_loaded(pos)
            .is_some_and(sculith_data::BlockState::is_air)
            || !world
                .get_block_state_if_loaded(&support)
                .is_some_and(|state| state.is_side_solid(face.opposite()))
        {
            return false;
        }
        let bounds = self.shell_box(pos.to_f64(), face, 1.0).contract_all(1.0e-6);
        let min = bounds.min_block_pos().0;
        let max = bounds.max_block_pos().0;
        world.has_chunks_at(min.x, min.z, max.x, max.z) && world.no_collision(self, bounds)
    }

    fn find_new_attachment(&self) {
        let pos = self.get_entity().block_pos.load();
        if let Some(dir) = self.find_attachable_face(&pos) {
            self.set_attach_face(dir);
        } else {
            self.teleport_somewhere();
        }
    }

    fn candidates(&self) -> impl Iterator<Item = BlockPos> {
        let base = self.get_entity().block_pos.load().0;
        (0..5).map(move |_| {
            let mut rng = rand::rng();
            let mut offset = || rng.random_range(-MAX_TELEPORT_DISTANCE..=MAX_TELEPORT_DISTANCE);
            BlockPos::new(base.x + offset(), base.y + offset(), base.z + offset())
        })
    }

    pub fn teleport_somewhere(&self) -> bool {
        self.teleport_to_first(self.candidates())
    }

    fn teleport_to_first(&self, candidates: impl IntoIterator<Item = BlockPos>) -> bool {
        let entity = self.get_entity();
        let world = entity.world.load();
        if self.mob_entity.is_no_ai()
            || !self.mob_entity.living_entity.is_alive()
            || !world.allows_entity(&EntityType::SHULKER)
        {
            return false;
        }
        let old = entity.block_pos.load();
        for pos in candidates {
            if pos == old
                || pos.0.y <= world.get_bottom_y()
                || !world
                    .worldborder
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .contains_block(pos.0.x, pos.0.z)
            {
                continue;
            }
            let Some(face) = self.find_attachable_face(&pos) else {
                continue;
            };
            if world
                .get_block(&pos.offset(face.to_offset()))
                .has_tag(&tag::Block::MINECRAFT_SHULKER_DOES_NOT_TELEPORT_TO)
            {
                continue;
            }
            self.relocate(&world, old, pos, face);
            return true;
        }
        false
    }

    fn relocate(&self, world: &World, origin: BlockPos, pos: BlockPos, face: BlockDirection) {
        let entity = self.get_entity();
        let old_pos = entity.pos.load();
        if let Some(vehicle) = entity.get_vehicle() {
            vehicle
                .get_entity()
                .remove_passenger_before_teleport(entity.entity_id);
        }
        let new_pos = pos.to_f64();
        entity.velocity.store(Vector3::default());
        entity.set_pos(new_pos);
        self.mob_entity.set_target(None);
        self.current_peek_amount.store(0.0);
        self.prev_peek_amount.store(0.0);
        self.store_face(face);
        self.store_peek(0);
        // The anchor changed even when neither the face nor the lid changed.
        self.send_shell_data();
        world.send_to_tracking_players(
            entity,
            &CEntityPositionSync::new(
                entity.entity_id.into(),
                new_pos,
                Vector3::default(),
                entity.yaw.load(),
                entity.pitch.load(),
                entity.on_ground.load(Ordering::Relaxed),
            )
            .with_head_yaw(entity.head_yaw.load()),
        );
        entity.last_sent_pos.store(new_pos);
        world.emit_game_event_with_context(
            GameEvent::Teleport.name(),
            old_pos,
            &GameEventContext {
                source_entity: Some(self),
            },
        );
        if !entity.is_silent() {
            let delta = pos.0 - origin.0;
            world.sync_world_event(
                WorldEvent::ParticlesShulkerTeleport,
                origin,
                (delta.x + 8) << 16 | (delta.y + 8) << 8 | (delta.z + 8),
            );
            world.play_sound_fine(
                Sound::EntityShulkerTeleport,
                SoundCategory::Hostile,
                &old_pos,
                1.0,
                1.0,
            );
        }
    }

    fn duplicate_after_hit(&self, candidates: impl IntoIterator<Item = BlockPos>) {
        let entity = self.get_entity();
        let world = entity.world.load();
        if self.is_closed() || !world.allows_entity(&EntityType::SHULKER_BULLET) {
            return;
        }
        let home = entity.pos.load();
        let face = self.get_attach_face();
        let neighborhood = entity.bounding_box.load().expand_all(8.0);
        if !self.teleport_to_first(candidates) {
            return;
        }
        let population = world
            .get_entities_of_type_at_box(&neighborhood, |kind| kind == &EntityType::SHULKER)
            .iter()
            .filter(|actor| {
                actor
                    .get_living_entity()
                    .is_some_and(crate::entity::living::LivingEntity::is_alive)
            })
            .count();
        if rand::random::<f32>() < population.saturating_sub(1) as f32 / 5.0 {
            return;
        }
        let child = crate::entity::r#type::from_type(
            &EntityType::SHULKER,
            home,
            &world,
            uuid::Uuid::new_v4(),
        );
        if let Some(shell) = child.cast_any().downcast_ref::<Self>() {
            shell.set_color(self.get_color());
            shell.set_attach_face(face);
            world.spawn_entity(child);
        }
    }

    fn react_to_hit(
        &self,
        damage_type: DamageType,
        source: Option<&dyn EntityBase>,
        candidates: impl IntoIterator<Item = BlockPos>,
    ) {
        if self.fleeing() {
            self.teleport_to_first(candidates);
        } else if damage_type == DamageType::MOB_PROJECTILE
            && source
                .is_some_and(|actor| actor.get_entity().entity_type == &EntityType::SHULKER_BULLET)
        {
            self.duplicate_after_hit(candidates);
        }
    }

    fn fleeing(&self) -> bool {
        let living = &self.mob_entity.living_entity;
        living.is_alive()
            && living.health.load() < living.get_max_health() * 0.5
            && rand::rng().random_range(0..4) == 0
    }

    pub fn on_shulker_damage(&self) {
        if self.fleeing() {
            self.teleport_somewhere();
        }
    }
}

impl Mob for ShulkerEntity {
    fn mob_bedrock_spawn_metadata(&self) -> Option<SyncedActorDataList> {
        Some(self.shell_data())
    }

    fn apply_mob_target(&self, target: Option<Arc<dyn EntityBase>>) {
        self.mob_entity.set_target(target);
        if self.get_raw_peek() == 100 {
            self.send_shell_data();
        }
    }

    fn mob_write_nbt(&self, nbt: &mut NbtCompound) {
        nbt.put_byte("AttachFace", self.get_attach_face() as i8);
        nbt.put_byte("Peek", self.get_raw_peek() as i8);
        nbt.put_byte("Color", self.color.load(Ordering::Relaxed) as i8);
    }

    fn mob_read_nbt(&self, nbt: &NbtCompound) {
        if let Some(face) = nbt
            .get_int("AttachFace")
            .or_else(|| nbt.get_byte("AttachFace").map(i32::from))
        {
            self.set_attach_face(BlockDirection::try_from(face).unwrap_or(DEFAULT_ATTACH_FACE));
        }
        if let Some(peek) = nbt.get_byte("Peek").or_else(|| nbt.get_byte("PeekAmount")) {
            self.sync_peek(peek.clamp(0, 100) as u8);
        } else {
            self.update_armor();
        }
        if let Some(color) = nbt.get_byte("Color") {
            self.set_color(u8::try_from(color).ok());
        }
    }

    fn mob_remove_nbt(&self, removed: &[Box<str>]) {
        for key in removed {
            match &**key {
                "AttachFace" => self.set_attach_face(DEFAULT_ATTACH_FACE),
                "Peek" | "PeekAmount" => self.sync_peek(0),
                "Color" => self.set_color(None),
                _ => {}
            }
        }
    }

    fn remove_when_far_away(&self, _distance_sq: f64) -> bool {
        false
    }

    fn can_be_leashed(&self) -> bool {
        false
    }

    fn mob_is_pushable(&self) -> bool {
        false
    }

    fn mob_is_pushed_by_fluids(&self) -> bool {
        false
    }

    fn mob_knockback(
        &self,
        _power: f64,
        _x: f64,
        _z: f64,
        _source: Option<&Entity>,
        _damage: f32,
        _comes_from_effect: bool,
    ) -> bool {
        true
    }

    fn travel(&self, _caller: &dyn EntityBase) -> bool {
        // Attached shulkers do not drift after taking damage or levitation.
        self.get_entity().velocity.store(Vector3::default());
        true
    }

    fn get_mob_entity(&self) -> &MobEntity {
        &self.mob_entity
    }

    fn get_mob_gravity(&self) -> f64 {
        0.0
    }

    fn mob_tick(&self, _caller: &dyn EntityBase) {
        let entity = self.get_entity();
        if !self.mob_entity.living_entity.is_alive() {
            return;
        }
        entity.velocity.store(Vector3::default());
        let pos = entity.block_pos.load();
        if !entity.has_vehicle() && !self.can_stay_at(&pos, self.get_attach_face()) {
            self.find_new_attachment();
        }
        if self.update_peek_amount() {
            self.move_lid();
        }
    }

    fn on_damage(&self, damage_type: DamageType, source: Option<&dyn EntityBase>) {
        self.react_to_hit(damage_type, source, self.candidates());
    }

    fn pre_damage(&self, damage_type: DamageType, source: Option<&dyn EntityBase>) -> bool {
        !(self.is_closed()
            && (damage_type == DamageType::ARROW
                || source.is_some_and(|actor| is_abstract_arrow(actor.get_entity().entity_type))))
    }
}

struct ShulkerAttackGoal {
    shulker: Weak<ShulkerEntity>,
    attack_cooldown: AtomicI32,
}

impl ShulkerAttackGoal {
    const fn new(shulker: Weak<ShulkerEntity>) -> Self {
        Self {
            shulker,
            attack_cooldown: AtomicI32::new(20),
        }
    }
}

impl Goal for ShulkerAttackGoal {
    fn controls(&self) -> Controls {
        Controls::MOVE | Controls::LOOK
    }

    fn can_start(&mut self, mob: &dyn Mob) -> bool {
        can_shoot(mob)
            && mob.get_mob_entity().get_target().is_some_and(|target| {
                target
                    .get_living_entity()
                    .is_some_and(crate::entity::living::LivingEntity::is_alive)
                    && !(mob as &dyn EntityBase).is_allied_to(target.as_ref())
            })
    }

    fn should_continue(&mut self, mob: &dyn Mob) -> bool {
        self.can_start(mob)
    }

    fn start(&mut self, _mob: &dyn Mob) {
        self.attack_cooldown.store(20, Ordering::Relaxed);
        if let Some(shulker) = self.shulker.upgrade() {
            shulker.set_raw_peek(100);
        }
    }

    fn stop(&mut self, _mob: &dyn Mob) {
        if let Some(shulker) = self.shulker.upgrade() {
            shulker.set_raw_peek(0);
        }
    }

    fn should_run_every_tick(&self) -> bool {
        true
    }

    fn tick(&mut self, mob: &dyn Mob) {
        let Some(shulker) = self.shulker.upgrade() else {
            return;
        };
        let mob_entity = mob.get_mob_entity();
        let Some(target) = mob_entity.get_target() else {
            return;
        };
        let entity = &mob_entity.living_entity.entity;
        let shulker_pos = entity.pos.load();
        let victim = target.get_entity();
        if !can_shoot(mob)
            || !target
                .get_living_entity()
                .is_some_and(crate::entity::living::LivingEntity::is_alive)
            || (mob as &dyn EntityBase).is_allied_to(target.as_ref())
            || shulker_pos.squared_distance_to_vec(&victim.pos.load()) >= 400.0
        {
            mob_entity.set_target(None);
            return;
        }
        mob_entity.look_at_entity(target.as_ref(), 180.0, 180.0);
        if self.attack_cooldown.fetch_sub(1, Ordering::Relaxed) > 1 {
            return;
        }
        self.attack_cooldown.store(
            20 + mob.get_random().random_range(0..10) * 10,
            Ordering::Relaxed,
        );
        let world = entity.world.load();
        let bullet = ShulkerBulletEntity::new(
            entity,
            victim.entity_id,
            victim.pos.load(),
            shulker.get_attach_face().axis_of(),
        );
        if let Some(server) = world.server.upgrade()
            && server
                .plugin_manager
                .fire_blocking_lazy(&server, || {
                    ProjectileLaunchEvent::new(bullet.entity.entity_id, Some(entity.entity_id))
                })
                .is_some_and(|event| event.cancelled)
        {
            return;
        }
        // Plugins may cancel a spawn, kill the shooter or change its target.
        if !can_shoot(mob)
            || mob_entity
                .get_target()
                .is_none_or(|live| !Arc::ptr_eq(&live, &target))
            || !world.spawn_entity(Arc::new(bullet))
            || entity.is_silent()
        {
            return;
        }
        let pitch =
            1.0 + (mob.get_random().random::<f32>() - mob.get_random().random::<f32>()) * 0.2;
        world.play_sound_fine(
            Sound::EntityShulkerShoot,
            SoundCategory::Hostile,
            &shulker_pos,
            2.0,
            pitch,
        );
    }
}

struct ShulkerPeekGoal {
    shulker: Weak<ShulkerEntity>,
    peek_time: AtomicI32,
}

impl ShulkerPeekGoal {
    const fn new(shulker: Weak<ShulkerEntity>) -> Self {
        Self {
            shulker,
            peek_time: AtomicI32::new(0),
        }
    }
}

impl Goal for ShulkerPeekGoal {
    fn can_start(&mut self, mob: &dyn Mob) -> bool {
        let Some(shulker) = self.shulker.upgrade() else {
            return false;
        };
        let has_target = mob.get_mob_entity().get_target().is_some();
        if has_target {
            return false;
        }
        if mob.get_random().random_range(0..40) != 0 {
            return false;
        }
        let pos = mob.get_mob_entity().living_entity.entity.block_pos.load();
        let face = shulker.get_attach_face();
        shulker.can_stay_at(&pos, face)
    }

    fn should_continue(&mut self, mob: &dyn Mob) -> bool {
        let has_target = mob.get_mob_entity().get_target().is_some();
        !has_target && self.peek_time.load(Ordering::Relaxed) > 0
    }

    fn start(&mut self, mob: &dyn Mob) {
        let duration = 20 * (1 + mob.get_random().random_range(0..3));
        self.peek_time.store(duration, Ordering::Relaxed);
        if let Some(shulker) = self.shulker.upgrade() {
            shulker.set_raw_peek(30);
        }
    }

    fn stop(&mut self, _mob: &dyn Mob) {
        let Some(shulker) = self.shulker.upgrade() else {
            return;
        };
        let has_target = shulker.mob_entity.get_target().is_some();
        if !has_target {
            shulker.set_raw_peek(0);
        }
    }

    fn tick(&mut self, _mob: &dyn Mob) {
        self.peek_time.fetch_sub(1, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests;
