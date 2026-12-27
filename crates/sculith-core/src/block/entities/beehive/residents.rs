use super::BeehiveBlockEntity;
use crate::{
    entity::{Entity, EntityBase, passive::bee::BeeEntity},
    plugin::api::events::entity::{
        entity_change_block::EntityChangeBlockEvent, entity_enter_block::EntityEnterBlockEvent,
    },
    world::World,
};
use rand::RngExt;
use sculith_data::{
    BlockId, BlockStateId,
    block_properties::BeeNestLikeProperties,
    entity::EntityType,
    game_event::GameEvent,
    sound::{Sound, SoundCategory},
};
use sculith_nbt::{compound::NbtCompound, tag::NbtTag};
use sculith_util::math::position::BlockPos;
use sculith_world::{chunk::io::Dirtiable, world::BlockFlags};
use std::sync::{Arc, PoisonError, atomic::Ordering::Relaxed};

const WITH_NECTAR: i32 = 2400;
const WITHOUT_NECTAR: i32 = 600;

// 26.3 BeeData keeps the animal's traits, never its old location, identity or riders.
// Apply the same restrictions to bees restored from an item or an older world.
fn resident_data(mut data: NbtCompound) -> NbtCompound {
    for key in [
        "Air",
        "drop_chances",
        "equipment",
        "Brain",
        "CanPickUpLoot",
        "DeathTime",
        "fall_distance",
        "FallFlying",
        "Fire",
        "HurtTime",
        "LeftHanded",
        "Motion",
        "NoGravity",
        "OnGround",
        "PortalCooldown",
        "Pos",
        "Rotation",
        "sleeping_pos",
        "CannotEnterHiveTicks",
        "TicksSincePollination",
        "CropsGrownSincePollination",
        "hive_pos",
        "Passengers",
        "leash",
        "UUID",
        "Leash",
        "UUIDMost",
        "UUIDLeast",
    ] {
        data.child_tags.remove(key);
    }
    data
}

fn bee_data(tag: &NbtCompound) -> Option<&NbtCompound> {
    let data = tag
        .get_compound("entity_data")
        .or_else(|| tag.get_compound("EntityData"))?;
    matches!(data.get_string("id"), Some("minecraft:bee" | "bee")).then_some(data)
}

fn position_state(world: &World, position: &BlockPos) -> Option<BlockStateId> {
    world
        .get_block_state_id_if_loaded(position)
        .filter(|state| matches!(state.to_block().id, BlockId::BEEHIVE | BlockId::BEE_NEST))
}

fn home_exit(world: &World, position: &BlockPos, state: BlockStateId) -> Option<BlockPos> {
    if world.bees_stay_in_hive(position) {
        return None;
    }
    let exit = position.offset(
        BeeNestLikeProperties::from_state_id(state)
            .facing
            .to_offset(),
    );
    let front = world.get_block_state_if_loaded(&exit)?;
    front
        .get_block_collision_shapes()
        .next()
        .is_none()
        .then_some(exit)
}

fn released_data(entry: &NbtCompound, data: &NbtCompound) -> NbtCompound {
    let time = entry
        .get_int("ticks_in_hive")
        .or_else(|| entry.get_int("TicksInHive"))
        .unwrap_or(0);
    let mut data = resident_data(data.clone());
    if let Some(age) = data.get_int("Age") {
        let updated = if age < 0 {
            age.saturating_add(time).min(0)
        } else {
            age.saturating_sub(time).max(0)
        };
        data.put_int("Age", updated);
    }
    if let Some(love) = data.get_int("InLove") {
        data.put_int("InLove", love.saturating_sub(time).max(0));
    }
    data.put_bool("HasNectar", false);
    data
}

impl BeehiveBlockEntity {
    pub(crate) fn has_room(&self) -> bool {
        self.bees
            .try_lock()
            .is_ok_and(|bees| bees.as_ref().is_none_or(|list| list.len() < Self::CAPACITY))
    }

    // The live actor can be replaced with the same block state during a plugin callback.
    // Do not resolve a missing actor from disk while holding a palette or removal guard.
    fn edit_live(&self, world: &World, edit: impl FnOnce(&mut Vec<NbtTag>) -> bool) -> bool {
        let Some(actors) = world
            .block_entities
            .try_get(&self.position.chunk_position())
            .present()
        else {
            return false;
        };
        let Some(owner) = actors
            .get(&self.position)
            .and_then(|entity| entity.as_any().downcast_ref::<Self>())
        else {
            return false;
        };
        if !std::ptr::eq(owner, self) {
            return false;
        }
        let Ok(mut bees) = self.bees.try_lock() else {
            return false;
        };
        edit(bees.get_or_insert_with(Vec::new))
    }

    pub(crate) fn admit(&self, world: &Arc<World>, bee: &BeeEntity) {
        let base = bee.get_entity();
        if !self.has_room() || !world.allows_entity(&EntityType::BEE) {
            return;
        }
        let mut event = EntityEnterBlockEvent::new(base.entity_id, self.position);
        if let Some(server) = world.server.upgrade() {
            server.plugin_manager.fire_blocking(&server, &mut event);
        }
        if event.cancelled
            || event.block_pos != self.position
            || event.entity_id != base.entity_id
            || !bee.can_work()
            || bee.cannot_enter_hive_ticks.load(Relaxed) > 0
            || base
                .pos
                .load()
                .squared_distance_to_vec(&self.position.to_centered_f64())
                >= 4.0
            || !Arc::ptr_eq(&base.world.load_full(), world)
            || position_state(world, &self.position).is_none()
            || !world
                .get_entity_by_id(base.entity_id)
                .is_some_and(|live| std::ptr::eq(live.get_entity(), base))
        {
            return;
        }
        let mut data = NbtCompound::new();
        bee.write_nbt(&mut data);
        let mut entry = NbtCompound::new();
        entry.put_int(
            "min_ticks_in_hive",
            if bee.has_nectar() {
                WITH_NECTAR
            } else {
                WITHOUT_NECTAR
            },
        );
        entry.put_int("ticks_in_hive", 0);
        entry.put_compound("entity_data", resident_data(data));
        let moved = world.remove_entity_into(bee, |claim| {
            self.edit_live(world, |list| {
                if list.len() >= Self::CAPACITY || !claim() {
                    return false;
                }
                list.push(NbtTag::Compound(entry));
                true
            });
        });
        if !moved {
            return;
        }
        if let Some(flower) = bee.flower_pos.load() {
            let mut saved = self
                .flower_pos
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if saved.is_none() || rand::random() {
                *saved = Some(flower);
            }
        }
        self.changed(world, Sound::BlockBeehiveEnter);
    }

    fn changed(&self, world: &World, sound: Sound) {
        if let Some(owner) = world.get_block_entity(&self.position)
            && owner
                .as_any()
                .downcast_ref::<Self>()
                .is_some_and(|current| std::ptr::eq(current, self))
        {
            world.update_block_entity(&owner);
        }
        let pos = self.position.to_centered_f64();
        world.play_sound(sound, SoundCategory::Blocks, &pos);
        world.emit_game_event(GameEvent::BlockChange.name(), pos);
    }

    pub(super) fn advance_residents(&self, world: &Arc<World>) {
        let mut ready = [false; Self::CAPACITY];
        {
            let Ok(mut saved) = self.bees.try_lock() else {
                return;
            };
            let Some(list) = saved.as_mut() else { return };
            if list.is_empty() || !world.allows_entity(&EntityType::BEE) {
                return;
            }
            for (entry, due) in list.iter_mut().zip(&mut ready) {
                let NbtTag::Compound(tag) = entry else {
                    continue;
                };
                let Some(minimum) = tag
                    .get_int("min_ticks_in_hive")
                    .or_else(|| tag.get_int("MinOccupationTicks"))
                else {
                    continue;
                };
                let slot = if tag.has("ticks_in_hive") {
                    "ticks_in_hive"
                } else {
                    "TicksInHive"
                };
                let Some(NbtTag::Int(ticks)) = tag.child_tags.get_mut(slot) else {
                    continue;
                };
                if minimum < 0 || *ticks < 0 {
                    continue;
                }
                // Vanilla tests the old value, then increments the stored timer.
                *due = *ticks > minimum && (*ticks - minimum - 1) % 20 == 0;
                *ticks = ticks.saturating_add(1);
            }
        }
        if !ready.contains(&true) {
            return;
        }
        // A rejected exit remains in the hive. Retry it once a second instead of
        // constructing a mob and entering plugin code on each blocked tick.
        for (index, due) in ready.into_iter().enumerate().rev() {
            if !due {
                continue;
            }
            let Some(state) = position_state(world, &self.position) else {
                return;
            };
            let Some(exit) = home_exit(world, &self.position, state) else {
                return;
            };
            let entry = self
                .bees
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .as_ref()
                .and_then(|bees| bees.get(index))
                .cloned();
            if let Some(NbtTag::Compound(resident)) = entry {
                self.release(world, index, &resident, state, exit);
            }
        }
    }

    fn release(
        &self,
        world: &Arc<World>,
        index: usize,
        entry: &NbtCompound,
        state: BlockStateId,
        exit: BlockPos,
    ) {
        let Some(data) = bee_data(entry) else { return };
        let has_nectar = data.get_bool("HasNectar") == Some(true);
        let data = released_data(entry, data);
        let bee = BeeEntity::new(Entity::new(
            world.clone(),
            self.position.to_centered_f64(),
            &EntityType::BEE,
        ));
        bee.read_nbt_non_mut(&data);
        bee.hive_pos.store(Some(self.position));
        if bee.flower_pos.load().is_none() && rand::rng().random_range(0..10) != 0 {
            bee.flower_pos.store(
                *self
                    .flower_pos
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner),
            );
        }
        let base = bee.get_entity();
        base.set_has_no_gravity(true);
        let mut props = BeeNestLikeProperties::from_state_id(state);
        let direction = props.facing.to_offset().to_f64();
        let distance = 0.55 + f64::from(base.width()) / 2.0;
        base.set_pos(self.position.to_centered_f64().add_raw(
            direction.x * distance,
            -f64::from(base.height()) / 2.0,
            direction.z * distance,
        ));
        let replacement = if has_nectar && props.honey_level < 5 {
            let amount = if rand::rng().random_range(0..100) == 0 {
                2
            } else {
                1
            };
            props.honey_level = (props.honey_level + amount).min(5);
            let block = state.to_block();
            let target = format!(
                "minecraft:{}[honey_level={}]",
                block.name, props.honey_level
            );
            if let Some(server) = world.server.upgrade()
                && server
                    .plugin_manager
                    .fire_blocking_lazy(&server, || {
                        EntityChangeBlockEvent::new(base.entity_id, self.position, target.clone())
                    })
                    .is_some_and(|event| {
                        event.cancelled
                            || event.block_pos != self.position
                            || event.new_block != target
                    })
            {
                return;
            }
            props.to_state_id(block)
        } else {
            state
        };

        let added = world.spawn_entity_with_init(
            bee,
            || {
                if home_exit(world, &self.position, state) != Some(exit) {
                    return false;
                }
                // Move the exact resident and update the level under the same block
                // comparison, after both hooks. No callbacks run under either lock.
                world
                    .write_block_state_if(&self.position, replacement, |chunk, current| {
                        if current != state {
                            return false;
                        }
                        self.edit_live(world, |list| {
                            if list.get(index).and_then(NbtTag::extract_compound) != Some(entry) {
                                return false;
                            }
                            list.remove(index);
                            chunk.mark_dirty(true);
                            true
                        })
                    })
                    .is_some()
            },
            EntityBase::init_data_tracker,
        );
        if added {
            if state != replacement {
                world.on_block_state_set(
                    &self.position,
                    state,
                    replacement,
                    BlockFlags::NOTIFY_ALL,
                );
            }
            self.changed(world, Sound::BlockBeehiveExit);
        }
    }
}
