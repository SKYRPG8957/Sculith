use super::ZombieEntityBase;
use crate::entity::ai::goal::{Controls, Goal, ranged_attack::RangedAttackGoal};
use crate::entity::mob::{
    Mob, RangedAttackMob,
    equipment::RegionalDifficulty,
    spawn::{EntitySpawnReason, SpawnGroupData},
};
use crate::entity::projectile::snowball::{SnowballEntity, ball_sound_pitch};
use crate::entity::{Entity, EntityBase};
use crate::world::{SoundVariant, World};
use rand::RngExt;
use sculith_data::BlockState;
use sculith_data::data_component_impl::EquipmentSlot;
use sculith_data::effect::StatusEffect;
use sculith_data::entity::EntityType;
use sculith_data::item::Item;
use sculith_data::item_stack::ItemStack;
use sculith_data::potion::Effect;
use sculith_data::sound::{Sound, SoundCategory};
use sculith_data::world::WorldEvent;
use sculith_nbt::compound::NbtCompound;
use sculith_util::Difficulty;
use sculith_util::math::position::BlockPos;
use std::sync::Arc;

const THROW_RANGE: f32 = 16.0;

pub struct FrostbiteEntity {
    entity: Arc<ZombieEntityBase>,
}

impl FrostbiteEntity {
    pub fn new(entity: Entity) -> Arc<Self> {
        let actor = Arc::new(Self {
            entity: ZombieEntityBase::new(entity),
        });
        let ranged: Arc<dyn RangedAttackMob> = actor.clone();
        let goal = RangedAttackGoal::new(Arc::downgrade(&ranged), 1.0, 20, THROW_RANGE);
        actor
            .get_mob_entity()
            .add_goal(1, IceBallGoal(goal.while_pursuing()));
        actor
    }
}

impl Mob for FrostbiteEntity {
    crate::zombie_mob_hooks!(entity);

    fn wants_to_pick_up(&self, stack: &ItemStack) -> bool {
        super::wants_to_pick_up(self, stack)
    }

    fn get_ambient_sound(&self) -> Option<Sound> {
        self.get_entity().entity_type.ambient_sound
    }

    fn mob_play_step_sound(&self, _pos: &BlockPos, _state: &BlockState) {
        self.get_mob_entity().living_entity.make_sound(
            Sound::EntityZombieStep,
            self.sound_source(),
            0.15,
            1.0,
        );
    }

    fn finalize_spawn(
        &self,
        world: &Arc<World>,
        reason: EntitySpawnReason,
        group_data: Option<SpawnGroupData>,
    ) -> Option<SpawnGroupData> {
        self.entity
            .finalize_zombie_spawn(self, world, reason, group_data)
    }

    fn populate_default_equipment_slots(
        &self,
        _world: &Arc<World>,
        _difficulty: &RegionalDifficulty,
    ) {
        if self.get_random().random_bool(0.25) {
            self.get_mob_entity().set_item_slot(
                &EquipmentSlot::MAIN_HAND,
                ItemStack::new(1, &Item::ICE_BALL),
            );
        }
    }

    fn do_hurt_target(&self, target: &dyn EntityBase) -> bool {
        if !self.entity.do_hurt_target(self, target) {
            return false;
        }
        if let Some(living) = target.get_living_entity() {
            living.add_effect(Effect {
                effect_type: &StatusEffect::FREEZING,
                duration: 60,
                amplifier: 0,
                ambient: false,
                show_particles: true,
                show_icon: true,
                blend: false,
            });
        }
        true
    }

    fn post_tick(&self) {
        self.entity.tick_drowning(
            self,
            &EntityType::ZOMBIE,
            WorldEvent::SoundFrostbiteToZombie,
        );
    }

    fn mob_write_nbt(&self, nbt: &mut NbtCompound) {
        self.entity.write_nbt(nbt);
    }

    fn mob_read_nbt(&self, nbt: &NbtCompound) {
        self.entity.read_nbt(self, nbt);
    }
}

impl RangedAttackMob for FrostbiteEntity {
    fn perform_ranged_attack(&self, target: &Arc<dyn EntityBase>, _power: f32) {
        let shooter = self.get_entity();
        let world = shooter.world.load_full();
        let pos = shooter.pos.load();
        let ball = SnowballEntity::new_shot(
            Entity::new(world.clone(), pos, &EntityType::ICE_BALL),
            shooter,
        );
        let target = target.get_entity();
        let delta = target.pos.load() - ball.get_entity().pos.load();
        let height = f64::from(target.entity_dimension.load().height) / 3.0;
        let correction = delta.x.hypot(delta.z) * ball.thrown.gravity * 4.0;
        let uncertainty = 14.0 - 4.0 * f64::from(world.level_info.load().difficulty as u8);
        ball.thrown.set_velocity(
            delta.x,
            delta.y + height + correction,
            delta.z,
            1.6,
            uncertainty,
        );
        if !shooter.is_silent() {
            world.play_versioned_sound(
                &pos,
                1.0,
                SoundVariant::new(
                    "minecraft:entity.frostbite.throw",
                    SoundCategory::Hostile,
                    ball_sound_pitch(),
                ),
                Some(SoundVariant::new(
                    Sound::EntitySnowballThrow,
                    SoundCategory::Hostile,
                    1.0,
                )),
            );
        }
        world.spawn_entity(Arc::new(ball));
        self.get_mob_entity().living_entity.swing_hand();
    }
}

struct IceBallGoal(RangedAttackGoal);

impl IceBallGoal {
    // After the first throw, remain in ranged mode down to three blocks.
    // Re-entering at five prevents alternating goals at the melee boundary.
    fn in_range(distance_sq: f64, continuing: bool) -> bool {
        let min_sq = if continuing { 9.0 } else { 25.0 };
        (min_sq..=f64::from(THROW_RANGE * THROW_RANGE)).contains(&distance_sq)
    }

    fn can_throw(mob: &dyn Mob, continuing: bool) -> bool {
        let base = mob.get_mob_entity();
        let Some(target) = base.get_target() else {
            return false;
        };
        let distance = mob
            .get_entity()
            .pos
            .load()
            .squared_distance_to_vec(&target.get_entity().pos.load());
        Self::in_range(distance, continuing)
            && base
                .living_entity
                .entity_equipment
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get(&EquipmentSlot::MAIN_HAND)
                .item
                == &Item::ICE_BALL
    }
}

impl Goal for IceBallGoal {
    fn can_start(&mut self, mob: &dyn Mob) -> bool {
        Self::can_throw(mob, false) && self.0.can_start(mob)
    }

    fn start(&mut self, mob: &dyn Mob) {
        let (min, max) = match mob.get_entity().world.load().level_info.load().difficulty {
            Difficulty::Easy => (60, 60),
            Difficulty::Hard => (15, 30),
            Difficulty::Peaceful | Difficulty::Normal => (20, 40),
        };
        self.0.set_interval(min, max);
        self.0.start(mob);
    }

    fn should_continue(&mut self, mob: &dyn Mob) -> bool {
        Self::can_throw(mob, true) && self.0.should_continue(mob)
    }

    fn stop(&mut self, mob: &dyn Mob) {
        self.0.stop(mob);
    }

    fn tick(&mut self, mob: &dyn Mob) {
        self.0.tick(mob);
    }

    fn should_run_every_tick(&self) -> bool {
        self.0.should_run_every_tick()
    }

    fn controls(&self) -> Controls {
        self.0.controls()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn full_pack_spawns_a_zombie_that_freezes_both_editions() -> std::io::Result<()> {
        use crate::entity::r#type::from_type;
        use crate::net::bedrock::mixed_block_session;
        use sculith_util::math::vector3::Vector3;

        let folder = tempfile::tempdir()?;
        crate::content::install_for_test(&folder)?;
        let (_server, world, players, client) = mixed_block_session(&folder).await;
        let actor = from_type(
            &EntityType::FROSTBITE,
            Vector3::new(11.0, 100.0, 10.5),
            &world,
            uuid::Uuid::new_v4(),
        );
        let mob = actor
            .get_mob()
            .ok_or_else(|| std::io::Error::other("missing Frostbite mob"))?;
        assert!(mob.as_zombie().is_some());
        assert!(actor.get_entity().is_freeze_immune());
        assert_eq!(mob.get_mob_entity().living_entity.get_max_health(), 24.0);
        let size = actor.get_entity().entity_dimension.load();
        assert_eq!((size.width, size.height), (0.6, 1.95));
        for target in players {
            let pos = target.get_entity().pos.load() + Vector3::new(1.0, 0.0, 0.0);
            actor.get_entity().set_pos(pos);
            target
                .living_entity
                .hurt_cooldown
                .store(0, std::sync::atomic::Ordering::Relaxed);
            let before = target.living_entity.health.load();
            assert!(mob.do_hurt_target(target.as_ref()));
            assert!(target.living_entity.health.load() < before);
            let effect = target.living_entity.get_effect(&StatusEffect::FREEZING);
            assert_eq!(effect.map(|e| e.duration), Some(60));
        }
        client.close().await;
        world.level.shutdown().await;
        Ok(())
    }

    #[test]
    fn throws_only_inside_the_ranged_band_and_closes_to_melee() {
        assert!(IceBallGoal::in_range(256.0, false));
        assert!(IceBallGoal::in_range(25.0, false));
        assert!(!IceBallGoal::in_range(16.0, false));
        assert!(IceBallGoal::in_range(16.0, true));
        assert!(IceBallGoal::in_range(9.0, true));
        assert!(!IceBallGoal::in_range(8.99, true));
        assert!(!IceBallGoal::in_range(257.0, true));
    }
}
