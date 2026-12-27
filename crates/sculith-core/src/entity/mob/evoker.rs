use sculith_protocol::bedrock::client::set_actor_data::entity_data_flag;
use std::sync::Mutex;
use std::sync::atomic::{AtomicI32, AtomicU8, Ordering};
use std::sync::{Arc, Weak};

use sculith_data::entity::EntityType;
use sculith_data::sound::Sound;
use sculith_nbt::compound::NbtCompound;
use sculith_util::math::vector3::Vector3;

use crate::entity::ai::behavior::fleeing::{self, Flee};
use crate::entity::ai::behavior::hunting::{self, Hunt};
use crate::entity::ai::target_match::TargetMatch;
use crate::entity::{
    Entity, EntityBase,
    ai::goal::{
        Controls, Goal, look_around::RandomLookAroundGoal, look_at_entity::LookAtEntityGoal,
        swim::SwimGoal, wander_around::WanderAroundGoal,
    },
    mob::{
        Mob, MobEntity,
        patrol::{PatrolData, PatrollingMonster},
        raider::{
            self, ObtainRaidLeaderBannerGoal, PathfindToRaidGoal, Raider, RaiderCelebrationGoal,
            RaiderData, RaiderMoveThroughVillageGoal,
        },
    },
};

mod spells;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum IllagerSpell {
    None = 0,
    SummonVex = 1,
    Fangs = 2,
    Wololo = 3,
    Disappear = 4,
    Blindness = 5,
}

impl IllagerSpell {
    #[must_use]
    pub const fn from_u8(val: u8) -> Self {
        match val {
            1 => Self::SummonVex,
            2 => Self::Fangs,
            3 => Self::Wololo,
            4 => Self::Disappear,
            5 => Self::Blindness,
            _ => Self::None,
        }
    }
}

const EVOKER_FLEES: &[Flee] = &[
    Flee::new(2, TargetMatch::Type(&EntityType::PLAYER), 8.0, 0.6, 1.0),
    raider::flee_creaking(3, 0.6, 1.0),
];

const EVOKER_HUNTS: &[Hunt] = &[
    Hunt::new(2, TargetMatch::Type(&EntityType::PLAYER), true).forget_unseen_after(300),
    Hunt::new(3, TargetMatch::VILLAGER_LIKE, false).forget_unseen_after(300),
    Hunt::new(3, TargetMatch::Type(&EntityType::IRON_GOLEM), false),
];

pub struct EvokerEntity {
    pub mob_entity: MobEntity,
    pub raider_data: RaiderData,
    spell_casting_tick_count: AtomicI32,
    current_spell: AtomicU8,
    wololo_target_id: Arc<Mutex<Option<i32>>>,
}

impl EvokerEntity {
    pub fn new(entity: Entity) -> Arc<Self> {
        let mob_entity = MobEntity::new(entity);
        let evoker = Self {
            mob_entity,
            raider_data: RaiderData::default(),
            spell_casting_tick_count: AtomicI32::new(0),
            current_spell: AtomicU8::new(IllagerSpell::None as u8),
            wololo_target_id: Arc::new(Mutex::new(None)),
        };
        let mob_arc = Arc::new(evoker);
        let mob_weak: Weak<Self> = Arc::downgrade(&mob_arc);
        let mob_interface_weak: Weak<dyn Mob> = {
            let mob_dyn: Arc<dyn Mob> = mob_arc.clone();
            Arc::downgrade(&mob_dyn)
        };

        {
            let goal_selector = &mob_arc.mob_entity.goals_selector;

            goal_selector.add_goal(0, Box::new(SwimGoal::default()));
            goal_selector.add_goal(1, Box::new(EvokerCastingSpellGoal::new(mob_weak.clone())));
            goal_selector.add_goal(2, Box::new(ObtainRaidLeaderBannerGoal));
            fleeing::apply(goal_selector, EVOKER_FLEES);
            goal_selector.add_goal(3, Box::new(RaiderMoveThroughVillageGoal::new(1.05)));
            goal_selector.add_goal(3, Box::new(PathfindToRaidGoal::default()));
            goal_selector.add_goal(4, Box::new(EvokerSummonSpellGoal::new(mob_weak.clone())));
            goal_selector.add_goal(5, Box::new(EvokerAttackSpellGoal::new(mob_weak.clone())));
            goal_selector.add_goal(6, Box::new(EvokerWololoSpellGoal::new(mob_weak)));
            goal_selector.add_goal(7, Box::new(RaiderCelebrationGoal));
            goal_selector.add_goal(8, Box::new(WanderAroundGoal::new(0.6)));
            goal_selector.add_goal(
                9,
                LookAtEntityGoal::with_default(mob_interface_weak, &EntityType::PLAYER, 3.0),
            );
            goal_selector.add_goal(10, Box::new(RandomLookAroundGoal::default()));

            let target_selector = &mob_arc.mob_entity.target_selector;
            target_selector.add_goal(1, raider::revenge_goal());
            hunting::apply(target_selector, &mob_arc.mob_entity, EVOKER_HUNTS);
        };

        mob_arc
    }

    pub fn is_casting_spell(&self) -> bool {
        self.spell_casting_tick_count.load(Ordering::Relaxed) > 0
    }

    pub fn set_is_casting_spell(&self, spell: IllagerSpell) {
        let previous = self.current_spell.swap(spell as u8, Ordering::Relaxed);
        if (previous == 0) != (spell == IllagerSpell::None) {
            self.get_entity()
                .set_bedrock_flag(entity_data_flag::CASTING, spell != IllagerSpell::None);
        }
        let entity = &self.mob_entity.living_entity.entity;
        entity.set_synced_data(
            sculith_data::tracked_data::evoker::SPELL_CASTING_ID,
            spell as u8 as i8,
        );
    }

    pub fn get_current_spell(&self) -> IllagerSpell {
        IllagerSpell::from_u8(self.current_spell.load(Ordering::Relaxed))
    }

    pub fn get_spell_casting_time(&self) -> i32 {
        self.spell_casting_tick_count.load(Ordering::Relaxed)
    }

    pub fn set_spell_casting_time(&self, ticks: i32) {
        self.spell_casting_tick_count
            .store(ticks, Ordering::Relaxed);
    }
}

impl Mob for EvokerEntity {
    fn can_attack(&self, target: &dyn EntityBase) -> bool {
        let caster: &dyn EntityBase = self;
        self.can_attack_base(target) && !caster.is_allied_to(target)
    }

    fn mob_considers_entity_as_ally(
        &self,
        other: &dyn EntityBase,
        _brain: Option<&crate::entity::ai::brain::BrainState>,
    ) -> Option<bool> {
        Some(self.friend(other))
    }

    fn as_patrolling_monster(&self) -> Option<&dyn PatrollingMonster> {
        Some(self)
    }

    fn as_raider(&self) -> Option<&dyn Raider> {
        Some(self)
    }

    fn mob_write_nbt(&self, nbt: &mut NbtCompound) {
        self.write_raider_nbt(nbt);
        nbt.put_int("SpellTicks", self.get_spell_casting_time());
    }

    fn mob_read_nbt(&self, nbt: &NbtCompound) {
        self.read_raider_nbt(nbt);
        if let Some(ticks) = nbt.get_int("SpellTicks") {
            self.set_spell_casting_time(ticks);
        }
    }

    fn get_mob_entity(&self) -> &MobEntity {
        &self.mob_entity
    }

    fn mob_tick(&self, _caller: &dyn EntityBase) {
        let ticks = self.spell_casting_tick_count.load(Ordering::Relaxed);
        if ticks > 0 {
            self.spell_casting_tick_count
                .store(ticks - 1, Ordering::Relaxed);
        }
    }
}

impl PatrollingMonster for EvokerEntity {
    fn get_patrol_data(&self) -> &PatrolData {
        &self.raider_data.patrol_data
    }
}

impl Raider for EvokerEntity {
    fn get_raider_data(&self) -> &RaiderData {
        &self.raider_data
    }

    fn get_celebrate_sound(&self) -> Sound {
        Sound::EntityEvokerCelebrate
    }
}

pub struct EvokerCastingSpellGoal {
    evoker: Weak<EvokerEntity>,
}

impl EvokerCastingSpellGoal {
    #[must_use]
    pub const fn new(evoker: Weak<EvokerEntity>) -> Self {
        Self { evoker }
    }
}

impl Goal for EvokerCastingSpellGoal {
    fn can_start(&mut self, _mob: &dyn Mob) -> bool {
        let Some(evoker) = self.evoker.upgrade() else {
            return false;
        };
        evoker.is_casting_spell()
    }

    fn should_continue(&mut self, _mob: &dyn Mob) -> bool {
        let Some(evoker) = self.evoker.upgrade() else {
            return false;
        };
        evoker.is_casting_spell()
    }

    fn start(&mut self, _mob: &dyn Mob) {
        if let Some(evoker) = self.evoker.upgrade() {
            evoker.mob_entity.steered().navigator().stop();
            evoker
                .mob_entity
                .living_entity
                .entity
                .velocity
                .store(Vector3::new(0.0, 0.0, 0.0));
        }
    }

    fn tick(&mut self, mob: &dyn Mob) {
        let body = mob.get_mob_entity();
        if let Some(enemy) = body.get_target() {
            body.look_control
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .look_at_entity_with_range(&enemy, 30.0, 30.0);
        }
    }

    fn stop(&mut self, _mob: &dyn Mob) {
        if let Some(evoker) = self.evoker.upgrade() {
            evoker.set_is_casting_spell(IllagerSpell::None);
        }
    }

    fn controls(&self) -> Controls {
        Controls::MOVE | Controls::LOOK
    }
}

pub struct EvokerAttackSpellGoal {
    evoker: Weak<EvokerEntity>,
    warmup_delay: i32,
    next_attack_tick: i32,
}

impl EvokerAttackSpellGoal {
    #[must_use]
    pub const fn new(evoker: Weak<EvokerEntity>) -> Self {
        Self {
            evoker,
            warmup_delay: 0,
            next_attack_tick: 0,
        }
    }
}

impl Goal for EvokerAttackSpellGoal {
    fn can_start(&mut self, _mob: &dyn Mob) -> bool {
        let Some(evoker) = self.evoker.upgrade() else {
            return false;
        };
        if evoker.is_casting_spell() {
            return false;
        }
        let entity = &evoker.mob_entity.living_entity.entity;
        if entity.tick_count.load(Ordering::Relaxed) < self.next_attack_tick {
            return false;
        }
        evoker.can_cast_at_target(&EntityType::EVOKER_FANGS)
    }

    fn should_continue(&mut self, _mob: &dyn Mob) -> bool {
        self.warmup_delay > 0
            && self
                .evoker
                .upgrade()
                .is_some_and(|caster| caster.can_cast_at_target(&EntityType::EVOKER_FANGS))
    }

    fn start(&mut self, _mob: &dyn Mob) {
        self.warmup_delay = self.get_tick_count(20);
        if let Some(evoker) = self.evoker.upgrade() {
            evoker.set_spell_casting_time(40);
            let age = evoker
                .mob_entity
                .living_entity
                .entity
                .tick_count
                .load(Ordering::Relaxed);
            self.next_attack_tick = age.saturating_add(100);
            evoker.set_is_casting_spell(IllagerSpell::Fangs);
            evoker
                .mob_entity
                .living_entity
                .entity
                .play_sound(Sound::EntityEvokerPrepareAttack);
        }
    }

    fn tick(&mut self, _mob: &dyn Mob) {
        self.warmup_delay -= 1;
        if self.warmup_delay == 0
            && let Some(evoker) = self.evoker.upgrade()
        {
            evoker.cast_fangs();
        }
    }
}

pub struct EvokerSummonSpellGoal {
    evoker: Weak<EvokerEntity>,
    warmup_delay: i32,
    next_attack_tick: i32,
}

impl EvokerSummonSpellGoal {
    #[must_use]
    pub const fn new(evoker: Weak<EvokerEntity>) -> Self {
        Self {
            evoker,
            warmup_delay: 0,
            next_attack_tick: 0,
        }
    }
}

impl Goal for EvokerSummonSpellGoal {
    fn can_start(&mut self, _mob: &dyn Mob) -> bool {
        let Some(evoker) = self.evoker.upgrade() else {
            return false;
        };
        if evoker.is_casting_spell() {
            return false;
        }
        let entity = &evoker.mob_entity.living_entity.entity;
        if entity.tick_count.load(Ordering::Relaxed) < self.next_attack_tick {
            return false;
        }
        if !evoker.can_cast_at_target(&EntityType::VEX) {
            return false;
        }

        // Count nearby Vexes
        let bb = entity.bounding_box.load().expand(16.0, 16.0, 16.0);
        let world = entity.world.load();
        let nearby = world.get_entities_at_box(&bb);
        let vex_count = nearby
            .iter()
            .filter(|e| e.get_entity().entity_type == &EntityType::VEX && e.can_be_seen_by_anyone())
            .count();

        let max_allowed = rand::random_range(1..=8);
        vex_count < max_allowed
    }

    fn should_continue(&mut self, _mob: &dyn Mob) -> bool {
        self.warmup_delay > 0
            && self
                .evoker
                .upgrade()
                .is_some_and(|caster| caster.can_cast_at_target(&EntityType::VEX))
    }

    fn start(&mut self, _mob: &dyn Mob) {
        self.warmup_delay = self.get_tick_count(20);
        if let Some(evoker) = self.evoker.upgrade() {
            evoker.set_spell_casting_time(100);
            let age = evoker
                .mob_entity
                .living_entity
                .entity
                .tick_count
                .load(Ordering::Relaxed);
            self.next_attack_tick = age.saturating_add(340);
            evoker.set_is_casting_spell(IllagerSpell::SummonVex);
            evoker
                .mob_entity
                .living_entity
                .entity
                .play_sound(Sound::EntityEvokerPrepareSummon);
        }
    }

    fn tick(&mut self, _mob: &dyn Mob) {
        self.warmup_delay -= 1;
        if self.warmup_delay == 0
            && let Some(evoker) = self.evoker.upgrade()
        {
            evoker.summon_vexes();
        }
    }
}

pub struct EvokerWololoSpellGoal {
    evoker: Weak<EvokerEntity>,
    warmup_delay: i32,
    next_attack_tick: i32,
}

impl EvokerWololoSpellGoal {
    #[must_use]
    pub const fn new(evoker: Weak<EvokerEntity>) -> Self {
        Self {
            evoker,
            warmup_delay: 0,
            next_attack_tick: 0,
        }
    }
}

impl Goal for EvokerWololoSpellGoal {
    fn can_start(&mut self, _mob: &dyn Mob) -> bool {
        let Some(evoker) = self.evoker.upgrade() else {
            return false;
        };
        if evoker.is_casting_spell() {
            return false;
        }
        let entity = &evoker.mob_entity.living_entity.entity;
        if entity.tick_count.load(Ordering::Relaxed) < self.next_attack_tick {
            return false;
        }
        let target = evoker.mob_entity.get_target();
        if target.is_some() {
            return false;
        }

        // Find blue sheep within 16 blocks
        let bb = entity.bounding_box.load().expand(16.0, 4.0, 16.0);
        let world = entity.world.load();
        let candidates = world.get_entities_at_box(&bb);

        for cand in candidates {
            if *cand.get_entity().entity_type == EntityType::SHEEP
                && let Some(sheep) = cand
                    .cast_any()
                    .downcast_ref::<crate::entity::passive::sheep::SheepEntity>()
            {
                // Blue color is 11 in Minecraft
                if sheep.get_color() == 11 {
                    *evoker
                        .wololo_target_id
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) =
                        Some(cand.get_entity().entity_id);
                    return true;
                }
            }
        }

        false
    }

    fn should_continue(&mut self, _mob: &dyn Mob) -> bool {
        self.warmup_delay > 0
    }

    fn start(&mut self, _mob: &dyn Mob) {
        self.warmup_delay = 40;
        if let Some(evoker) = self.evoker.upgrade() {
            evoker.set_spell_casting_time(60);
            let age = evoker
                .mob_entity
                .living_entity
                .entity
                .tick_count
                .load(Ordering::Relaxed);
            self.next_attack_tick = age + 140;
            evoker.set_is_casting_spell(IllagerSpell::Wololo);
            evoker
                .mob_entity
                .living_entity
                .entity
                .play_sound(Sound::EntityEvokerPrepareWololo);
        }
    }

    fn stop(&mut self, _mob: &dyn Mob) {
        if let Some(evoker) = self.evoker.upgrade() {
            *evoker
                .wololo_target_id
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        }
    }

    fn tick(&mut self, _mob: &dyn Mob) {
        self.warmup_delay -= 1;
        if self.warmup_delay == 0 {
            let Some(evoker) = self.evoker.upgrade() else {
                return;
            };
            let evoker_ent = &evoker.mob_entity.living_entity.entity;
            evoker_ent.play_sound(Sound::EntityEvokerCastSpell);

            let target_id = *evoker
                .wololo_target_id
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let Some(target_id) = target_id else {
                return;
            };

            let world = evoker_ent.world.load();
            let bb = evoker_ent.bounding_box.load().expand(16.0, 4.0, 16.0);
            let candidates = world.get_entities_at_box(&bb);

            for cand in candidates {
                if cand.get_entity().entity_id == target_id
                    && let Some(sheep) = cand
                        .cast_any()
                        .downcast_ref::<crate::entity::passive::sheep::SheepEntity>()
                {
                    // Convert color to Red (14)
                    sheep.set_color(14);
                    break;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests;
