use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{Arc, Weak};

use rand::RngExt;
use sculith_data::BlockState;
use sculith_data::attributes::Attributes;
use sculith_data::entity::EntityType;
use sculith_data::item_stack::ItemStack;
use sculith_data::sound::{Sound, SoundCategory};
use sculith_data::statistic::StatisticCategory;
use sculith_data::tag::{self, Taggable};
use sculith_inventory::player::player_inventory::PlayerInventory;
use sculith_nbt::compound::NbtCompound;
use sculith_util::math::position::BlockPos;
use sculith_util::math::vector3::Vector3;
use sculith_util::{GameMode, Hand};

use crate::entity::mob::spawn::SpawnGroupData;
use crate::entity::{
    Entity, EntityBase,
    ageable::{AgeableData, AgeableMob},
    ai::goal::{
        active_target::ActiveTargetGoal, breed::BreedGoal, look_around::RandomLookAroundGoal,
        look_at_entity::LookAtEntityGoal, melee_attack::MeleeAttackGoal, revenge::RevengeGoal,
        swim::SwimGoal, wander_around::WanderAroundGoal,
    },
    mob::{Mob, MobEntity},
    passive::animal::{Animal, finish_love, grow_after_feeding},
    player::{ItemUseSnapshot, Player},
};
use crate::plugin::api::events::entity::entity_transform::EntityTransformEvent;
use crate::world::World;

pub struct HoglinEntity {
    pub mob_entity: MobEntity,
    pub immune_to_zombification: AtomicBool,
    pub time_in_overworld: AtomicI32,
    pub cannot_be_hunted: AtomicBool,
    pub ageable_data: AgeableData,
}

impl HoglinEntity {
    pub const CONVERSION_TIME: i32 = 300;
    pub const XP_REWARD: u32 = 5;
    pub const BABY_XP_REWARD: u32 = 3;

    pub fn new(entity: Entity) -> Arc<Self> {
        let mob_entity = MobEntity::new(entity);
        {
            let mut attributes = mob_entity
                .living_entity
                .attributes
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(health) = attributes.get_mut(&Attributes::MAX_HEALTH.id) {
                health.base_value = 40.0;
                health.dirty.store(true, Ordering::Relaxed);
            }
            if let Some(speed) = attributes.get_mut(&Attributes::MOVEMENT_SPEED.id) {
                speed.base_value = 0.3;
                speed.dirty.store(true, Ordering::Relaxed);
            }
            if let Some(knockback_res) = attributes.get_mut(&Attributes::KNOCKBACK_RESISTANCE.id) {
                knockback_res.base_value = 0.6;
                knockback_res.dirty.store(true, Ordering::Relaxed);
            }
            if let Some(attack_kb) = attributes.get_mut(&Attributes::ATTACK_KNOCKBACK.id) {
                attack_kb.base_value = 1.0;
                attack_kb.dirty.store(true, Ordering::Relaxed);
            }
            if let Some(damage) = attributes.get_mut(&Attributes::ATTACK_DAMAGE.id) {
                damage.base_value = 6.0;
                damage.dirty.store(true, Ordering::Relaxed);
            }
        }
        mob_entity.living_entity.health.store(40.0);

        let hoglin = Self {
            mob_entity,
            immune_to_zombification: AtomicBool::new(false),
            time_in_overworld: AtomicI32::new(0),
            cannot_be_hunted: AtomicBool::new(false),
            ageable_data: AgeableData::default(),
        };
        let mob_arc = Arc::new(hoglin);
        let mob_weak: Weak<dyn Mob> = {
            let mob_arc: Arc<dyn Mob> = mob_arc.clone();
            Arc::downgrade(&mob_arc)
        };

        {
            let goal_selector = &mob_arc.mob_entity.goals_selector;

            goal_selector.add_goal(0, Box::new(SwimGoal::default()));
            goal_selector.add_goal(2, BreedGoal::new(0.6));
            goal_selector.add_goal(4, Box::new(MeleeAttackGoal::new(1.0, true)));
            goal_selector.add_goal(5, Box::new(WanderAroundGoal::new(1.0)));
            goal_selector.add_goal(
                6,
                LookAtEntityGoal::with_default(mob_weak.clone(), &EntityType::PLAYER, 8.0),
            );
            goal_selector.add_goal(7, Box::new(RandomLookAroundGoal::default()));

            let target_selector = &mob_arc.mob_entity.target_selector;
            target_selector.add_goal(1, Box::new(RevengeGoal::new(true)));
            target_selector.add_goal(
                2,
                ActiveTargetGoal::with_default(&mob_arc.mob_entity, &EntityType::PLAYER, true),
            );
        };

        mob_arc
    }

    pub fn is_immune_to_zombification(&self) -> bool {
        self.immune_to_zombification.load(Ordering::Relaxed)
    }

    pub fn set_immune_to_zombification(&self, immune: bool) {
        self.immune_to_zombification
            .store(immune, Ordering::Relaxed);
        self.mob_entity.living_entity.entity.set_synced_data(
            sculith_data::tracked_data::hoglin::DATA_IMMUNE_TO_ZOMBIFICATION,
            immune,
        );
    }

    pub fn is_converting(&self, world: &World) -> bool {
        !self.is_immune_to_zombification()
            && !self.mob_entity.is_no_ai()
            && world.dimension.piglins_zombify
    }

    fn available_in(&self, world: &Arc<World>) -> bool {
        let entity = self.get_entity();
        self.mob_entity.living_entity.is_alive()
            && Arc::ptr_eq(&entity.world.load_full(), world)
            && world
                .get_entity_by_id(entity.entity_id)
                .is_some_and(|target| std::ptr::eq(target.get_entity(), entity))
    }

    fn may_feed(&self, player: &Arc<Player>, snapshot: &ItemUseSnapshot) -> bool {
        let world = snapshot.world();
        player.can_tick_in(world)
            && player.has_stable_world_membership()
            && player.living_entity.is_alive()
            && !player.is_spectator()
            && snapshot.unchanged(player)
            && world
                .get_player_by_uuid(player.gameprofile.id)
                .is_some_and(|actor| Arc::ptr_eq(&actor, player))
            && self.available_in(world)
            && player.can_interact_with_entity(self, 1.0)
    }

    fn try_feed(&self, player: &Arc<Player>, hand: Hand, snapshot: &ItemUseSnapshot) -> bool {
        let Some(server) = snapshot.world().server.upgrade() else {
            return false;
        };
        if !server.content.entity(&EntityType::HOGLIN)
            || !server.content.item(snapshot.stack.item)
            || !self.may_feed(player, snapshot)
        {
            return false;
        }
        let ready = || self.mob_entity.is_breeding_ready() && self.can_fall_in_love();
        let love = if ready() {
            let Some(ticks) = self.approve_love(Some(player.entity_id()), 600) else {
                return false;
            };
            if ticks <= 0 || !self.may_feed(player, snapshot) || !ready() {
                return false;
            }
            Some(ticks)
        } else if self.can_age_up() {
            None
        } else {
            return false;
        };

        let mode = player.gamemode.load();
        if mode != GameMode::Creative {
            let slot = match hand {
                Hand::Right => usize::from(player.inventory.get_selected_slot()),
                Hand::Left => PlayerInventory::OFF_HAND_SLOT,
            };
            let mut remaining = snapshot.stack.clone();
            remaining.decrement_unless_creative(mode, 1);
            if !player
                .inventory
                .replace_slot_if_unchanged(slot, &snapshot.stack, remaining)
            {
                return false;
            }
        }
        self.mob_entity.set_persistence_required();
        if let Some(ticks) = love {
            finish_love(&self.mob_entity, player, ticks);
        } else {
            grow_after_feeding(&self.mob_entity, self);
        }
        if mode != GameMode::Creative {
            player.increment_stat(
                StatisticCategory::Used,
                i32::from(snapshot.stack.item.id),
                1,
            );
        }
        true
    }

    fn feed(&self, player: &Arc<Player>, stack: &mut ItemStack, hand: Hand) -> bool {
        let snapshot = ItemUseSnapshot::new(player, hand);
        let accepted = !stack.is_empty()
            && stack.uid == snapshot.stack.uid
            && stack.are_equal(&snapshot.stack)
            && self.try_feed(player, hand, &snapshot);
        if !accepted {
            snapshot.correct(player);
        }
        // Hooks may change the selected item. Do not use a replacement a second time.
        *stack = player.inventory.get_stack_in_hand(hand);
        accepted || stack.uid != snapshot.stack.uid || !stack.are_equal(&snapshot.stack)
    }

    fn copy_zoglin_state(&self, zoglin: &dyn EntityBase) {
        let entity = self.get_entity();
        let zoglin_base = zoglin.get_entity();
        zoglin_base.set_rotation(entity.yaw.load(), entity.pitch.load());
        zoglin_base.head_yaw.store(entity.head_yaw.load());
        zoglin_base.velocity.store(entity.velocity.load());

        if let Some(living) = zoglin.get_living_entity() {
            living.set_health(self.mob_entity.living_entity.health.load());
        }

        if let Some(custom_name) = &**entity.custom_name.load() {
            zoglin_base.set_custom_name(custom_name.clone());
        }

        // ConversionType.SINGLE carries the age class and persistence, not courtship.
        if let Some(mob) = zoglin.get_mob() {
            if self.is_baby() {
                mob.spawn_as_baby();
            }
            if self.mob_entity.persistence_required.load(Ordering::Relaxed) {
                mob.get_mob_entity().set_persistence_required();
            }
        }
    }

    fn convert_to_zoglin(&self, world: &Arc<World>) {
        let entity = self.get_entity();
        let pos = entity.pos.load();
        if !world.allows_entity(&EntityType::HOGLIN)
            || !world.allows_entity(&EntityType::ZOGLIN)
            || !self.available_in(world)
        {
            return;
        }

        let zoglin =
            crate::entity::r#type::from_type(&EntityType::ZOGLIN, pos, world, uuid::Uuid::new_v4());

        let zoglin_base = zoglin.get_entity();
        if let Some(server) = world.server.upgrade()
            && server
                .plugin_manager
                .fire_blocking_lazy(&server, || {
                    EntityTransformEvent::new(
                        entity.entity_id,
                        zoglin_base.entity_id,
                        "piglin_zombified".to_owned(),
                    )
                })
                .is_some_and(|event| event.cancelled)
        {
            return;
        }

        let converted = world.spawn_entity_with_init(
            zoglin,
            || {
                if !self.available_in(world) {
                    return false;
                }
                world.remove_entity_into(self, |claim| {
                    if self.mob_entity.living_entity.is_alive()
                        && self.is_converting(world)
                        && self.time_in_overworld.load(Ordering::Relaxed) >= Self::CONVERSION_TIME
                        && entity.pos.load() == pos
                        && std::ptr::eq(entity.world.load().as_ref(), world.as_ref())
                    {
                        claim();
                    }
                })
            },
            |actor| {
                self.copy_zoglin_state(actor);
                actor.init_data_tracker();
            },
        );
        if converted && world.level_info.load().difficulty != sculith_util::Difficulty::Peaceful {
            world.play_sound(
                Sound::EntityHoglinConvertedToZombified,
                SoundCategory::Hostile,
                &pos,
            );
        }
    }
}

impl AgeableMob for HoglinEntity {
    fn get_ageable_data(&self) -> &AgeableData {
        &self.ageable_data
    }

    fn age_boundary_reached(&self) {
        let damage = if self.is_baby() { 0.5 } else { 6.0 };
        self.mob_entity
            .living_entity
            .set_attribute_base(&Attributes::ATTACK_DAMAGE, damage);
    }
}

impl Animal for HoglinEntity {
    fn is_food(&self, stack: &ItemStack) -> bool {
        stack.item.has_tag(&tag::Item::MINECRAFT_HOGLIN_FOOD)
    }

    fn can_fall_in_love(&self) -> bool {
        !self.mob_entity.is_in_love()
            && !self
                .mob_entity
                .brain_has_memory_value(crate::entity::ai::brain::memory::types::PACIFIED.id())
    }

    fn get_breed_offspring(&self, _partner: &dyn EntityBase) -> Arc<dyn EntityBase> {
        let entity = self.get_entity();
        let child = Self::new(Entity::new(
            entity.world.load_full(),
            entity.pos.load(),
            &EntityType::HOGLIN,
        ));
        child.mob_entity.set_persistence_required();
        child
    }
}

impl Mob for HoglinEntity {
    fn mob_play_step_sound(&self, _pos: &BlockPos, _state: &BlockState) {
        self.play_entity_sound(Sound::EntityHoglinStep, 0.15, 1.0);
    }

    fn get_mob_entity(&self) -> &MobEntity {
        &self.mob_entity
    }

    fn as_ageable(&self) -> Option<&dyn AgeableMob> {
        Some(self)
    }

    fn as_animal(&self) -> Option<&dyn Animal> {
        Some(self)
    }

    fn remove_when_far_away(&self, _distance_sq: f64) -> bool {
        true
    }

    fn mob_interact_with_hand(
        &self,
        player: &Arc<Player>,
        stack: &mut ItemStack,
        hand: Hand,
    ) -> Option<bool> {
        if self.is_food(stack) {
            return Some(self.feed(player, stack, hand));
        }
        if hand == Hand::Left && self.is_food(&player.inventory.held_item()) {
            return Some(EntityBase::interact(self, player, stack));
        }
        None
    }

    fn mob_interact(&self, player: &Arc<Player>, stack: &mut ItemStack) -> bool {
        if self.is_food(stack) {
            return self.feed(player, stack, Hand::Right);
        }
        self.animal_interact(player, stack)
    }

    fn finalize_spawn(
        &self,
        world: &Arc<World>,
        _reason: crate::entity::mob::spawn::EntitySpawnReason,
        group_data: Option<SpawnGroupData>,
    ) -> Option<SpawnGroupData> {
        if self.get_random().random::<f32>() < 0.2 {
            self.set_baby(true);
        }
        self.default_finalize_spawn(world, group_data)
    }

    fn should_drop_experience(&self) -> bool {
        true
    }

    fn get_base_experience_reward(&self) -> u32 {
        if self.is_baby() {
            Self::BABY_XP_REWARD
        } else {
            Self::XP_REWARD
        }
    }

    fn mob_write_nbt(&self, nbt: &mut NbtCompound) {
        if self.is_immune_to_zombification() {
            nbt.put_bool("IsImmuneToZombification", true);
        }
        let time = self.time_in_overworld.load(Ordering::Relaxed);
        if time > 0 {
            nbt.put_int("TimeInOverworld", time);
        }
        if self.cannot_be_hunted.load(Ordering::Relaxed) {
            nbt.put_bool("CannotBeHunted", true);
        }
    }

    fn mob_read_nbt(&self, nbt: &NbtCompound) {
        if let Some(immune) = nbt.get_bool("IsImmuneToZombification") {
            self.set_immune_to_zombification(immune);
        }
        if let Some(time) = nbt.get_int("TimeInOverworld") {
            self.time_in_overworld
                .store(time.clamp(0, Self::CONVERSION_TIME), Ordering::Relaxed);
        }
        if let Some(cannot_hunt) = nbt.get_bool("CannotBeHunted") {
            self.cannot_be_hunted.store(cannot_hunt, Ordering::Relaxed);
        }
    }

    fn mob_tick(&self, _caller: &dyn EntityBase) {
        let entity = &self.mob_entity.living_entity.entity;
        if !entity.is_alive() {
            return;
        }

        let world = entity.world.load();
        if self.is_converting(&world) {
            if self.time_in_overworld.load(Ordering::Relaxed) >= Self::CONVERSION_TIME {
                self.convert_to_zoglin(&world);
            } else {
                self.time_in_overworld.fetch_add(1, Ordering::Relaxed);
            }
        } else {
            self.time_in_overworld.store(0, Ordering::Relaxed);
        }
    }

    fn on_attack(&self, target: &dyn EntityBase) {
        // Vanilla HoglinBase.hurtAndThrowTarget: babies don't throw.
        if self.is_baby() {
            return;
        }
        throw_target(&self.mob_entity.living_entity.entity, target);
    }
}

/// Vanilla `HoglinBase.throwTarget`, shared with zoglins.
pub fn throw_target(attacker: &Entity, target: &dyn EntityBase) {
    let my_pos = attacker.pos.load();
    let target_pos = target.get_entity().pos.load();
    let dx = target_pos.x - my_pos.x;
    let dz = target_pos.z - my_pos.z;
    let dist = dx.hypot(dz).max(0.001);
    let target = target.get_entity();
    let _motion = target.hold_actor_motion();
    let vel = target.velocity.load();
    target.velocity.store(Vector3::new(
        vel.x + (dx / dist) * 0.5,
        0.5,
        vel.z + (dz / dist) * 0.5,
    ));
}

#[cfg(test)]
mod tests;
