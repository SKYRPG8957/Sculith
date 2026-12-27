use super::{CopperGolemEntity, CopperGolemState};
use crate::{
    block::{
        blocks::chests::get_chest_inventory,
        entities::{chest::ChestBlockEntity, trapped_chest::TrappedChestBlockEntity},
    },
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
    Block, BlockStateId,
    block_properties::{ChestLikeProperties, ChestType},
    sound::{Sound, SoundCategory},
    tag::{self, Taggable},
};
use sculith_inventory::{Inventory, double::DoubleInventory};
use sculith_util::math::{position::BlockPos, vector2::Vector2};
use sculith_world::clip::{ClipBlock, ClipContext, ClipFluid};
use std::sync::{Arc, atomic::Ordering};

mod transfer;

const SEARCH_RADIUS: i32 = 32;
const VERTICAL_RANGE: i32 = 8;
const MAX_VISITS: usize = 10;
const INITIAL_DELAY: i32 = 60;
const IDLE_DELAY: i32 = 140;
const INTERACTION: u16 = 60;

#[derive(Default)]
pub(super) struct SortItems {
    target: Option<Target>,
    visited: Vec<BlockPos>,
    retry_at: i32,
}

struct Target {
    pos: BlockPos,
    state: BlockStateId,
    inventory: Arc<dyn Inventory>,
    take: bool,
    elapsed: u16,
    travel: u16,
}

impl Drop for Target {
    fn drop(&mut self) {
        if self.elapsed != 0 {
            self.inventory.on_close();
        }
    }
}

fn halves(inventory: &Arc<dyn Inventory>) -> impl Iterator<Item = &Arc<dyn Inventory>> {
    let (first, second) =
        inventory
            .as_any()
            .downcast_ref::<DoubleInventory>()
            .map_or((inventory, None), |pair| {
                let [first, second] = pair.halves();
                (first, Some(second))
            });
    std::iter::once(first).chain(second)
}

fn available(inventory: &Arc<dyn Inventory>, viewers: u16) -> bool {
    halves(inventory).all(|part| {
        part.as_any()
            .downcast_ref::<ChestBlockEntity>()
            .map_or_else(
                || {
                    part.as_any()
                        .downcast_ref::<TrappedChestBlockEntity>()
                        .is_some_and(|chest| {
                            chest.get_viewer_count() == viewers
                                && chest.metadata.get_lock().is_none()
                        })
                },
                |chest| chest.get_viewer_count() == viewers && chest.metadata.get_lock().is_none(),
            )
    })
}

fn can_sort(golem: &CopperGolemEntity) -> bool {
    let entity = golem.get_entity();
    golem.mob_entity.living_entity.is_alive()
        && !entity.is_removed()
        && !entity.is_leashed()
        && !golem.is_panicking()
        && !golem.mob_entity.is_no_ai()
}

impl Target {
    // Only consider actors in loaded chunks. Never query the world while
    // holding a shard guard or walk the entire 65 x 17 x 65 block volume.
    fn nearest(golem: &CopperGolemEntity, visited: &[BlockPos]) -> Option<Self> {
        let entity = golem.get_entity();
        let world = entity.world.load_full();
        let origin = entity.block_pos.load();
        let position = entity.pos.load();
        let take = golem
            .mob_entity
            .living_entity
            .held_item_from_equipment()
            .is_empty();
        let (radius, height) = if entity.has_vehicle() {
            (1, 1)
        } else {
            (SEARCH_RADIUS, VERTICAL_RANGE)
        };
        let mut closest = None;
        let mut distance = f64::INFINITY;
        let mut nearby = Vec::new();
        for x in (origin.0.x - radius) >> 4..=(origin.0.x + radius) >> 4 {
            for z in (origin.0.z - radius) >> 4..=(origin.0.z + radius) >> 4 {
                let chunk = Vector2::new(x, z);
                if !world.level.loaded_chunks.contains_key(&chunk) {
                    continue;
                }
                nearby.clear();
                if let Some(actors) = world.block_entities.get(&chunk) {
                    nearby.extend(actors.iter().filter_map(|(&pos, actor)| {
                        (pos.0.x.abs_diff(origin.0.x) <= radius as u32
                            && pos.0.z.abs_diff(origin.0.z) <= radius as u32
                            && pos.0.y.abs_diff(origin.0.y) <= height as u32
                            && !visited.contains(&pos)
                            && (actor.as_any().is::<ChestBlockEntity>()
                                || actor.as_any().is::<TrappedChestBlockEntity>()))
                        .then_some(pos)
                    }));
                }
                for &pos in &nearby {
                    let d = position.squared_distance_to_vec(&pos.to_centered_f64());
                    if d >= distance {
                        continue;
                    }
                    let Some(state) = world.get_block_state_id_if_loaded(&pos) else {
                        continue;
                    };
                    let block = state.to_block();
                    let matches = if take {
                        block.has_tag(&tag::Block::MINECRAFT_COPPER_CHESTS)
                    } else {
                        block == &Block::CHEST || block == &Block::TRAPPED_CHEST
                    };
                    if !matches {
                        continue;
                    }
                    let Some(inventory) = get_chest_inventory(&world, None, &pos, state, false)
                    else {
                        continue;
                    };
                    if ChestLikeProperties::from_state_id(state).r#type != ChestType::Single
                        && !inventory.as_any().is::<DoubleInventory>()
                    {
                        continue;
                    }
                    if !halves(&inventory).all(transfer::unlocked) {
                        continue;
                    }
                    if halves(&inventory)
                        .any(|part| transfer::position(part).is_none_or(|p| visited.contains(&p)))
                    {
                        continue;
                    }
                    closest = Some(Self {
                        pos,
                        state,
                        inventory,
                        take,
                        elapsed: 0,
                        travel: 0,
                    });
                    distance = d;
                }
            }
        }
        closest
    }

    fn current(&self, world: &Arc<World>, unpack: bool) -> bool {
        if world.get_block_state_id_if_loaded(&self.pos) != Some(self.state) {
            return false;
        }
        get_chest_inventory(world, unpack.then_some(world), &self.pos, self.state, false)
            .is_some_and(|live| {
                live.size() == self.inventory.size()
                    && halves(&live)
                        .zip(halves(&self.inventory))
                        .all(|(left, right)| Arc::ptr_eq(left, right))
            })
    }

    fn close_enough(&self, golem: &CopperGolemEntity, world: &World) -> bool {
        let entity = golem.get_entity();
        let center = self.pos.to_centered_f64();
        let pos = entity.pos.load();
        let reach = if self.elapsed == 0 { 1.6 } else { 2.7 };
        if (pos.x - center.x).abs() > reach
            || (pos.z - center.z).abs() > reach
            || (pos.y + 0.5 - center.y).abs() > reach
        {
            return false;
        }
        let sight = world.clip(&ClipContext::new(
            entity.get_eye_pos(),
            center,
            ClipBlock::Collider,
            ClipFluid::None,
        ));
        sight.is_miss || sight.block_pos == self.pos
    }

    fn approach(&mut self, golem: &CopperGolemEntity, world: &Arc<World>) -> Option<bool> {
        self.travel += 1;
        if self.travel > 400 || self.travel % 20 == 1 && !self.current(world, false) {
            return None;
        }
        let steered = golem.mob_entity.steered();
        if !self.close_enough(golem, world) {
            let mut navigator = steered.navigator();
            if self.travel == 1 || self.travel.is_multiple_of(20) && navigator.is_idle() {
                navigator.set_progress(NavigatorGoal::new(
                    golem.get_entity().pos.load(),
                    self.pos.up().to_centered_f64(),
                    1.0,
                ));
            }
            return Some(false);
        }
        steered.navigator().stop();
        if !available(&self.inventory, 0) {
            return Some(false);
        }
        if !self.current(world, true)
            || !can_sort(golem)
            || !self.current(world, false)
            || !available(&self.inventory, 0)
        {
            return None;
        }
        self.inventory.on_open();
        self.elapsed = 1;
        let state = match (self.take, self.plan(golem).is_some()) {
            (true, true) => CopperGolemState::GettingItem,
            (true, false) => CopperGolemState::GettingNoItem,
            (false, true) => CopperGolemState::DroppingItem,
            (false, false) => CopperGolemState::DroppingNoItem,
        };
        golem.set_state(state);
        Some(true)
    }

    fn interact(&mut self, golem: &CopperGolemEntity, world: &Arc<World>) -> Progress {
        if self.take
            != golem
                .mob_entity
                .living_entity
                .held_item_from_equipment()
                .is_empty()
        {
            return Progress::Skip;
        }
        if self.elapsed == 0 {
            match self.approach(golem, world) {
                None => return Progress::Skip,
                Some(false) => return Progress::Continue,
                Some(true) => {}
            }
        } else {
            self.elapsed += 1;
            if self.elapsed.is_multiple_of(10)
                && (!self.current(world, false)
                    || !self.close_enough(golem, world)
                    || !available(&self.inventory, 1))
            {
                return Progress::Skip;
            }
        }
        golem
            .mob_entity
            .look_control
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .look_at_position(golem, self.pos.to_centered_f64());
        if self.elapsed == 9 {
            let sound = match golem.get_state() {
                CopperGolemState::GettingItem => Sound::EntityCopperGolemNoItemGet,
                CopperGolemState::GettingNoItem => Sound::EntityCopperGolemNoItemNoGet,
                CopperGolemState::DroppingItem => Sound::EntityCopperGolemItemDrop,
                CopperGolemState::DroppingNoItem => Sound::EntityCopperGolemItemNoDrop,
                CopperGolemState::Idle => return Progress::Skip,
            };
            world.play_sound(
                sound,
                SoundCategory::Neutral,
                &golem.get_entity().pos.load(),
            );
        }
        if self.elapsed < INTERACTION {
            return Progress::Continue;
        }
        if self.transfer(golem, world) {
            Progress::Done
        } else {
            Progress::Skip
        }
    }
}

enum Progress {
    Continue,
    Skip,
    Done,
}

impl Goal for SortItems {
    fn can_start(&mut self, mob: &dyn Mob) -> bool {
        let Some(golem) = mob.cast_any().downcast_ref::<CopperGolemEntity>() else {
            return false;
        };
        let now = golem.get_entity().tick_count.load(Ordering::Relaxed);
        if now < self.retry_at.max(INITIAL_DELAY) || !can_sort(golem) {
            return false;
        }
        if self.visited.len() < MAX_VISITS {
            self.target = Target::nearest(golem, &self.visited);
            if self.target.is_some() {
                return true;
            }
        }
        self.visited.clear();
        self.retry_at = now.saturating_add(IDLE_DELAY);
        false
    }

    fn should_continue(&mut self, mob: &dyn Mob) -> bool {
        self.target.is_some()
            && mob
                .cast_any()
                .downcast_ref::<CopperGolemEntity>()
                .is_some_and(can_sort)
    }

    fn tick(&mut self, mob: &dyn Mob) {
        let Some(golem) = mob.cast_any().downcast_ref::<CopperGolemEntity>() else {
            return;
        };
        let Some(target) = self.target.as_mut() else {
            return;
        };
        let world = golem.get_entity().world.load_full();
        match target.interact(golem, &world) {
            Progress::Continue => return,
            Progress::Done => self.visited.clear(),
            Progress::Skip => self.visited.push(target.pos),
        }
        self.stop(mob);
    }

    fn stop(&mut self, mob: &dyn Mob) {
        if self.target.take().is_none() {
            return;
        }
        mob.get_mob_entity().steered().navigator().stop();
        if let Some(golem) = mob.cast_any().downcast_ref::<CopperGolemEntity>()
            && golem.get_state() != CopperGolemState::Idle
            && !golem.get_entity().is_removed()
        {
            golem.set_state(CopperGolemState::Idle);
        }
    }

    fn should_run_every_tick(&self) -> bool {
        true
    }
    fn controls(&self) -> Controls {
        Controls::MOVE | Controls::LOOK
    }
}
