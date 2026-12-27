use sculith_data::{
    damage::DamageType, data_component_impl::EquipmentSlot, entity::EntityType, item::Item,
    item_stack::ItemStack,
};
use sculith_nbt::compound::NbtCompound;
use sculith_util::{atomic_cell::AtomicCell, math::position::BlockPos};
use std::sync::{Arc, PoisonError, Weak, atomic::Ordering::Relaxed};
use uuid::Uuid;

use crate::entity::ai::behavior::hunting::{self, Hunt};
use crate::entity::ai::target_match::TargetMatch;
use crate::entity::mob::raider;
use crate::entity::{
    Entity, EntityBase,
    ai::{
        brain::memory::codec::{block_pos_from_tag, block_pos_to_tag},
        goal::{
            look_around::RandomLookAroundGoal, look_at_entity::LookAtEntityGoal, swim::SwimGoal,
        },
    },
    mob::{
        Mob, MobEntity,
        equipment::RegionalDifficulty,
        spawn::{EntitySpawnReason, SpawnGroupData},
    },
};
use crate::world::World;

mod flight;
mod targeting;

const VEX_HUNTS: &[Hunt] = &[Hunt::new(3, TargetMatch::Type(&EntityType::PLAYER), true)];

pub struct VexEntity {
    pub mob_entity: MobEntity,
    owner: AtomicCell<Option<Uuid>>,
    bound: AtomicCell<Option<BlockPos>>,
    life: AtomicCell<Option<i32>>,
}

impl VexEntity {
    pub fn new(entity: Entity) -> Arc<Self> {
        let mob_entity = MobEntity::new(entity);
        let vex = Self {
            mob_entity,
            owner: AtomicCell::new(None),
            bound: AtomicCell::new(None),
            life: AtomicCell::new(None),
        };
        let mob_arc = Arc::new(vex);
        let mob_weak: Weak<dyn Mob> = {
            let mob_arc: Arc<dyn Mob> = mob_arc.clone();
            Arc::downgrade(&mob_arc)
        };

        {
            let goal_selector = &mob_arc.mob_entity.goals_selector;

            goal_selector.add_goal(0, Box::new(SwimGoal::default()));
            goal_selector.add_goal(4, Box::new(flight::Flight::default()));
            goal_selector.add_goal(
                6,
                LookAtEntityGoal::with_default(mob_weak, &EntityType::PLAYER, 8.0),
            );
            goal_selector.add_goal(7, Box::new(RandomLookAroundGoal::default()));

            let target_selector = &mob_arc.mob_entity.target_selector;
            target_selector.add_goal(1, raider::revenge_goal());
            target_selector.add_goal(2, Box::new(targeting::CopyOwnerTarget::default()));
            hunting::apply(target_selector, &mob_arc.mob_entity, VEX_HUNTS);
        };

        mob_arc
    }

    pub(super) fn summoned(world: &Arc<World>, origin: BlockPos, owner: &Entity) -> Arc<Self> {
        let vex = Self::new(Entity::new(
            world.clone(),
            origin.to_f64(),
            &EntityType::VEX,
        ));
        vex.finalize_spawn(world, EntitySpawnReason::MobSummoned, None);
        vex.owner.store(Some(owner.entity_uuid));
        vex.bound.store(Some(origin));
        vex.life.store(Some(20 * rand::random_range(30..120)));
        vex
    }

    // Summons may load before their evoker. Never resolve the same UUID in a different world.
    pub(super) fn summoner(&self) -> Option<Arc<dyn EntityBase>> {
        let id = self.owner.load()?;
        let world = self.get_entity().world.load_full();
        world.get_entity_by_uuid(id).filter(|owner| {
            owner.get_entity().entity_type == &EntityType::EVOKER
                && Arc::ptr_eq(&world, &owner.get_entity().world.load())
                && owner.can_be_seen_by_anyone()
        })
    }
}

impl Mob for VexEntity {
    fn get_mob_entity(&self) -> &MobEntity {
        &self.mob_entity
    }

    fn can_attack(&self, other: &dyn EntityBase) -> bool {
        let entity = other.get_entity();
        self.get_entity().entity_id != entity.entity_id
            && self.owner.load() != Some(entity.entity_uuid)
            && self.can_attack_base(other)
            && !self.is_on_same_team(other)
            && !self
                .summoner()
                .is_some_and(|owner| owner.as_ref().is_allied_to(other))
    }

    fn finalize_spawn(
        &self,
        world: &Arc<World>,
        _reason: EntitySpawnReason,
        group: Option<SpawnGroupData>,
    ) -> Option<SpawnGroupData> {
        if world
            .server
            .upgrade()
            .is_some_and(|server| server.content.item(&Item::IRON_SWORD))
        {
            let living = &self.mob_entity.living_entity;
            living
                .entity_equipment
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .put(
                    &EquipmentSlot::MAIN_HAND,
                    ItemStack::new(1, &Item::IRON_SWORD),
                );
            living
                .equipment_drop_chances
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(EquipmentSlot::MAIN_HAND, 0.0);
            self.populate_default_equipment_enchantments(&RegionalDifficulty::at(
                world,
                self.get_entity().pos.load(),
            ));
        }
        self.default_finalize_spawn(world, group)
    }

    fn mob_tick(&self, caller: &dyn EntityBase) {
        let entity = self.get_entity();
        if !entity.has_no_gravity() {
            entity.set_has_no_gravity(true);
        }
        if self.life.fetch_update(|remaining| {
            let ticks = remaining?;
            Some(Some(if ticks <= 1 { 20 } else { ticks - 1 }))
        }) == Ok(Some(1))
        {
            caller.damage(caller, 1.0, DamageType::STARVE);
        }
    }

    // Keep normal travel and knockback. Only phase through blocks during the living tick.
    fn before_mob_ai_step(&self) {
        self.get_entity().no_physics.store(true, Relaxed);
    }
    fn post_tick(&self) {
        self.get_entity().no_physics.store(false, Relaxed);
    }
    fn on_climbable(&self) -> bool {
        false
    }
    fn should_check_fall_damage(&self) -> bool {
        false
    }

    fn mob_write_nbt(&self, nbt: &mut NbtCompound) {
        if let Some(owner) = self.owner.load() {
            nbt.put_uuid("owner", owner);
        }
        if let Some(bound) = self.bound.load() {
            nbt.put("bound_pos", block_pos_to_tag(bound));
        }
        if let Some(life) = self.life.load() {
            nbt.put_int("life_ticks", life);
        }
    }

    fn mob_read_nbt(&self, nbt: &NbtCompound) {
        if nbt.has("owner") {
            self.owner.store(nbt.get_uuid("owner"));
        }
        if let Some(value) = nbt.get("bound_pos") {
            self.bound.store(block_pos_from_tag(value));
        }
        if let Some(life) = nbt.get_int("life_ticks") {
            self.life.store(Some(life.max(1)));
        }
    }

    fn mob_remove_nbt(&self, removed: &[Box<str>]) {
        for key in removed {
            match key.as_ref() {
                "owner" => self.owner.store(None),
                "bound_pos" => self.bound.store(None),
                "life_ticks" => self.life.store(None),
                _ => {}
            }
        }
    }
}
