use super::{BeeEntity, is_angry};
use crate::{
    block::entities::beehive::BeehiveBlockEntity,
    entity::{
        EntityBase,
        ai::{
            goal::{Controls, Goal},
            pathfinder::NavigatorGoal,
        },
        mob::Mob,
    },
    world::World,
};
use sculith_data::{
    entity::EntityType,
    sound::{Sound, SoundCategory},
    tag::{self, Taggable},
};
use sculith_util::math::{
    position::{BlockPos, OutwardIterator},
    vector2::Vector2,
    vector3::Vector3,
};
use sculith_world::clip::{ClipBlock, ClipContext, ClipFluid};
use std::sync::atomic::Ordering::Relaxed;

const HOME_RANGE: i32 = 20;
const FLOWER_RANGE: i32 = 5;
const POLLINATION_TICKS: u16 = 400;
const TRAVEL_TIMEOUT: u16 = 600;

#[derive(Clone, Copy)]
enum Visit {
    Flower(BlockPos),
    Hive(BlockPos),
}

#[derive(Default)]
pub(super) struct ForageGoal {
    visit: Option<Visit>,
    search: Option<OutwardIterator>,
    retry: u8,
    elapsed: u16,
    pollinating: u16,
}

fn flower(world: &World, pos: &BlockPos) -> bool {
    world
        .get_block_state_id_if_loaded(pos)
        .is_some_and(|state| {
            state
                .to_block()
                .has_tag(&tag::Block::MINECRAFT_BEE_ATTRACTIVE)
        })
}

fn near(from: &Vector3<f64>, pos: BlockPos) -> bool {
    from.squared_distance_to_vec(&pos.to_centered_f64()) <= 48.0 * 48.0
}

fn unobstructed(world: &World, from: Vector3<f64>, to: Vector3<f64>, target: BlockPos) -> bool {
    let hit = world.clip(&ClipContext::new(
        from,
        to,
        ClipBlock::Collider,
        ClipFluid::None,
    ));
    hit.is_miss || hit.block_pos == target
}

impl BeeEntity {
    pub(crate) fn can_work(&self) -> bool {
        let entity = self.get_entity();
        self.mob_entity.living_entity.is_alive()
            && !self.has_stung()
            && !is_angry(self)
            && !entity.is_leashed()
            && !entity.has_passengers()
            && !self.is_passenger()
            && self.mob_entity.get_target().is_none()
    }

    fn wants_home(&self, world: &World) -> bool {
        self.has_nectar()
            || self.ticks_without_nectar.load(Relaxed) > 3600
            || world.bees_stay_in_hive(&self.get_entity().block_pos.load())
    }

    fn locate_hive(&self, world: &World) -> Option<BlockPos> {
        let here = self.get_entity().pos.load();
        if let Some(home) = self.hive_pos.load()
            && near(&here, home)
            && world.get_block_entity(&home).and_then(|entity| {
                entity
                    .as_any()
                    .downcast_ref::<BeehiveBlockEntity>()
                    .map(BeehiveBlockEntity::has_room)
            }) == Some(true)
        {
            return Some(home);
        }
        // Search live block actors only. A 20-block radius covers at most 16
        // chunk maps and never loads POI files or requests a neighbouring chunk.
        let origin = self.get_entity().block_pos.load();
        let mut best = None;
        let mut distance = f64::from(HOME_RANGE * HOME_RANGE);
        for x in ((origin.0.x - HOME_RANGE) >> 4)..=((origin.0.x + HOME_RANGE) >> 4) {
            for z in ((origin.0.z - HOME_RANGE) >> 4)..=((origin.0.z + HOME_RANGE) >> 4) {
                let Some(chunk) = world.block_entities.try_get(&Vector2::new(x, z)).present()
                else {
                    continue;
                };
                for (pos, actor) in chunk.iter() {
                    let Some(hive) = actor.as_any().downcast_ref::<BeehiveBlockEntity>() else {
                        continue;
                    };
                    let d = here.squared_distance_to_vec(&pos.to_centered_f64());
                    if d <= distance && hive.has_room() {
                        distance = d;
                        best = Some(*pos);
                    }
                }
            }
        }
        self.hive_pos.store(best);
        best
    }
}

impl ForageGoal {
    fn locate_flower(&mut self, world: &World, bee: &BeeEntity) -> Option<BlockPos> {
        let entity = bee.get_entity();
        if let Some(pos) = bee.flower_pos.load()
            && near(&entity.pos.load(), pos)
            && flower(world, &pos)
        {
            return Some(pos);
        }
        let search = self.search.get_or_insert_with(|| {
            OutwardIterator::new(
                entity.block_pos.load(),
                FLOWER_RANGE,
                FLOWER_RANGE,
                FLOWER_RANGE,
            )
        });
        // Spread an empty 11x11x11 search over successive selector passes.
        for _ in 0..48 {
            let Some(pos) = search.next() else {
                self.search = None;
                self.retry = 20;
                break;
            };
            if flower(world, &pos) {
                self.search = None;
                bee.flower_pos.store(Some(pos));
                return Some(pos);
            }
        }
        None
    }

    fn approach(&self, bee: &BeeEntity, dest: Vector3<f64>) {
        if self.elapsed % 20 == 1 {
            let here = bee.get_entity().pos.load();
            bee.mob_entity
                .steered()
                .navigator()
                .set_progress(NavigatorGoal::new(here, dest, 1.0));
        }
    }
}

impl Goal for ForageGoal {
    fn controls(&self) -> Controls {
        Controls::MOVE | Controls::LOOK
    }

    fn should_run_every_tick(&self) -> bool {
        true
    }

    fn can_start(&mut self, mob: &dyn Mob) -> bool {
        if self.retry > 0 {
            self.retry -= 1;
            return false;
        }
        let Some(bee) = mob.cast_any().downcast_ref::<BeeEntity>() else {
            return false;
        };
        if !bee.can_work() {
            return false;
        }
        let world = bee.get_entity().world.load();
        if !world.allows_entity(&EntityType::BEE) {
            return false;
        }
        self.visit = if bee.wants_home(&world) {
            if bee.cannot_enter_hive_ticks.load(Relaxed) > 0 {
                return false;
            }
            self.search = None;
            let home = bee.locate_hive(&world);
            if home.is_none() {
                self.retry = 100;
            }
            home.map(Visit::Hive)
        } else {
            self.locate_flower(&world, bee).map(Visit::Flower)
        };
        self.visit.is_some()
    }

    fn start(&mut self, mob: &dyn Mob) {
        self.elapsed = 0;
        self.pollinating = 0;
        mob.get_entity().set_has_no_gravity(true);
    }

    fn should_continue(&mut self, mob: &dyn Mob) -> bool {
        self.visit.is_some()
            && mob
                .cast_any()
                .downcast_ref::<BeeEntity>()
                .is_some_and(BeeEntity::can_work)
    }

    fn stop(&mut self, mob: &dyn Mob) {
        self.visit = None;
        mob.get_mob_entity().steered().navigator().stop();
    }

    fn tick(&mut self, mob: &dyn Mob) {
        let Some(bee) = mob.cast_any().downcast_ref::<BeeEntity>() else {
            return;
        };
        let base = bee.get_entity();
        let world = base.world.load_full();
        let here = base.pos.load();
        self.elapsed += 1;
        if self.elapsed > TRAVEL_TIMEOUT {
            match self.visit.take() {
                Some(Visit::Flower(_)) => bee.flower_pos.store(None),
                Some(Visit::Hive(_)) => bee.hive_pos.store(None),
                None => {}
            }
            self.retry = 20;
            return;
        }
        match self.visit {
            Some(Visit::Flower(pos)) => {
                if !near(&here, pos) || !flower(&world, &pos) || bee.wants_home(&world) {
                    self.visit = None;
                    return;
                }
                let hover = pos.to_centered_f64().add_raw(0.0, 0.1, 0.0);
                let distance = here.squared_distance_to_vec(&hover);
                if distance > 1.0 || !unobstructed(&world, here, hover, pos) {
                    self.approach(bee, hover);
                    return;
                }
                let steered = bee.mob_entity.steered();
                steered.navigator().stop();
                if distance > 0.01 {
                    steered
                        .move_control()
                        .set_wanted_position(hover.x, hover.y, hover.z, 0.35);
                }
                self.pollinating += 1;
                if self.pollinating > POLLINATION_TICKS {
                    self.visit = None;
                    bee.set_has_nectar(true);
                    world.play_sound(Sound::EntityBeePollinate, SoundCategory::Neutral, &here);
                }
            }
            Some(Visit::Hive(pos)) => {
                if !near(&here, pos)
                    || !bee.wants_home(&world)
                    || bee.cannot_enter_hive_ticks.load(Relaxed) > 0
                {
                    self.visit = None;
                    return;
                }
                let center = pos.to_centered_f64();
                if here.squared_distance_to_vec(&center) >= 4.0
                    || !unobstructed(&world, here, center, pos)
                {
                    self.approach(bee, center);
                    return;
                }
                self.visit = None;
                self.retry = 20;
                if let Some(owner) = world.get_block_entity(&pos)
                    && let Some(hive) = owner.as_any().downcast_ref::<BeehiveBlockEntity>()
                {
                    hive.admit(&world, bee);
                }
            }
            None => {}
        }
    }
}
