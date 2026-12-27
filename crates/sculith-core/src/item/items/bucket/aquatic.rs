//! Capture and release are exchanges. Neither the actor nor its bucket may be
//! discarded until the other side (including a possible item drop) is accepted.
use super::{BucketUse, apply_mob_bucket_components, get_mob_for_bucket, record_fill};
use crate::{
    entity::{
        ageable::AgeableMob,
        bucketable::Bucketable,
        mob::{
            Mob,
            spawn::{EntitySpawnReason, finalize_spawn},
        },
        passive::{
            animal::{Animal, finish_love, grow_after_feeding},
            axolotl::AxolotlEntity,
        },
    },
    plugin::api::events::{
        entity::creature_spawn::CreatureSpawnReason,
        player::player_bucket_entity::PlayerBucketEntityEvent,
    },
};
use crate::{
    entity::{player::Player, r#type::from_type},
    world::World,
};
use sculith_data::{
    data_component_impl::EquipmentSlot, entity::EntityType, item::Item, item_stack::ItemStack,
    sound::SoundCategory, statistic::StatisticCategory,
};
use sculith_util::{
    GameMode, Hand,
    math::{position::BlockPos, vector3::Vector3},
};
use std::sync::Arc;
use uuid::Uuid;

impl BucketUse<'_> {
    fn available(&self) -> bool {
        self.actor.can_tick_in(self.snapshot.world())
            && self.actor.has_stable_world_membership()
            && self.actor.living_entity.is_alive()
            && self.actor.gamemode.load() == self.mode
            && self.mode != GameMode::Spectator
            && self.actor.inventory.get_selected_slot() == self.slot
    }

    // Runs inside the removal claim or the checked block write. Never wait
    // for inventory access, run callbacks or send packets under either lock.
    fn exchange(&self, result: Option<&ItemStack>, claim: impl FnOnce() -> bool) -> bool {
        let inventory = &self.actor.inventory;
        let Ok(mut main) = inventory.main_inventory.try_write() else {
            return false;
        };
        let mut equipment = if self.hand == Hand::Left {
            let Ok(guard) = inventory.entity_equipment.try_lock() else {
                return false;
            };
            Some(guard)
        } else {
            None
        };
        if !self.available() {
            return false;
        }
        let index = usize::from(self.slot);
        let mut held = equipment.as_ref().map_or_else(
            || main[index].clone(),
            |slots| slots.get(&EquipmentSlot::OFF_HAND),
        );
        if held.is_empty()
            || held.uid != self.snapshot.stack.uid
            || !held.are_equal(&self.snapshot.stack)
        {
            return false;
        }
        let creative = self.mode == GameMode::Creative;
        let separate = creative || held.item_count > 1;
        let spare = if separate && result.is_some() {
            let Some(slot) = main.iter().position(ItemStack::is_empty) else {
                return false;
            };
            Some(slot)
        } else {
            None
        };
        if !claim() {
            return false;
        }
        if let Some(result) = result {
            if let Some(slot) = spare {
                main[slot] = result.clone();
            } else {
                held = result.clone();
            }
        }
        if !creative {
            if separate {
                held.decrement(1);
            }
            if let Some(slots) = &mut equipment {
                slots.put(&EquipmentSlot::OFF_HAND, held);
            } else {
                main[index] = held;
            }
        }
        true
    }

    fn may_interact(&self, mob: &dyn Bucketable) -> bool {
        let world = self.snapshot.world();
        let entity = mob.get_entity();
        self.available()
            && self.current(world)
            && entity.is_alive()
            && !mob.get_mob_entity().living_entity.is_dead_or_dying()
            && Arc::ptr_eq(&entity.world.load_full(), world)
            && world
                .get_entity_by_id(entity.entity_id)
                .is_some_and(|target| std::ptr::eq(target.get_entity(), entity))
            && self.actor.can_interact_with_entity(mob, 1.0)
    }

    fn return_water(&self) -> bool {
        let water = ItemStack::new(1, &Item::WATER_BUCKET);
        // Creative use keeps the fish bucket and grants at most one water bucket.
        let skip = self.mode == GameMode::Creative && {
            let offhand = self.actor.inventory.get_stack_in_hand(Hand::Left);
            let main = self
                .actor
                .inventory
                .main_inventory
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            offhand.are_equal(&water)
                || main.iter().any(|stack| stack.are_equal(&water))
                || !main.iter().any(ItemStack::is_empty)
        };
        self.exchange((!skip).then_some(&water), || true)
    }

    fn feed(&self, target: &AxolotlEntity) -> bool {
        let Some(server) = self.snapshot.world().server.upgrade() else {
            return false;
        };
        if !server.content.entity(&EntityType::AXOLOTL)
            || !server.content.item(&Item::WATER_BUCKET)
            || !server.content.item(&Item::TROPICAL_FISH_BUCKET)
            || !target.is_food(&self.snapshot.stack)
            || !self.may_interact(target)
        {
            return false;
        }

        let adult_ready = || target.mob_entity.is_breeding_ready() && target.can_fall_in_love();
        if adult_ready() {
            let Some(ticks) = target.approve_love(Some(self.actor.entity_id()), 600) else {
                return false;
            };
            if !self.may_interact(target) || !adult_ready() || !self.return_water() {
                return false;
            }
            finish_love(&target.mob_entity, self.actor, ticks);
        } else if target.can_age_up() && self.return_water() {
            grow_after_feeding(&target.mob_entity, target);
        } else {
            return false;
        }

        target.play_eating_sound();
        if self.mode != GameMode::Creative {
            self.actor.increment_stat(
                StatisticCategory::Used,
                i32::from(Item::TROPICAL_FISH_BUCKET.id),
                1,
            );
        }
        if self.mode == GameMode::Creative || self.snapshot.stack.item_count > 1 {
            self.actor.sync_inventory_to_client();
        }
        true
    }

    fn collect(&self, mob: &dyn Bucketable) -> bool {
        let world = self.snapshot.world();
        let Some(server) = world.server.upgrade() else {
            return false;
        };
        if !server.content.item(&Item::WATER_BUCKET)
            || !server.content.item(mob.bucket_item())
            || !server.content.entity(mob.get_entity().entity_type)
            || !self.may_interact(mob)
        {
            return false;
        }
        let mut event = PlayerBucketEntityEvent {
            player: self.actor.clone(),
            entity_id: mob.get_entity().entity_id,
            bucket_item: mob.bucket_item().registry_key.to_string(),
            cancelled: false,
        };
        server.plugin_manager.fire_blocking(&server, &mut event);
        if event.cancelled || !self.may_interact(mob) {
            return false;
        }
        let mut bucket = ItemStack::new(1, mob.bucket_item());
        mob.save_to_bucket_tag(&mut bucket);
        let drop_needed = (self.mode == GameMode::Creative || self.snapshot.stack.item_count > 1)
            && self
                .actor
                .inventory
                .main_inventory
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .iter()
                .all(|slot| !slot.is_empty());
        let take = |result: Option<&ItemStack>| {
            world.remove_entity_into(mob, |claim| {
                self.exchange(result, claim);
            })
        };
        if drop_needed {
            world.try_drop_stack(&BlockPos::floored_v(self.actor.position()), bucket, || {
                self.may_interact(mob) && take(None)
            })
        } else {
            take(Some(&bucket))
        }
    }
}

pub fn feed_axolotl(
    target: &AxolotlEntity,
    player: &Arc<Player>,
    stack: &mut ItemStack,
    hand: Hand,
) -> bool {
    let usage = BucketUse::new(player, hand);
    let fed = !stack.is_empty()
        && usage.snapshot.stack.uid == stack.uid
        && usage.snapshot.stack.are_equal(stack)
        && usage.feed(target);
    if !fed {
        usage.snapshot.correct(player);
    }
    // A love-mode hook may have selected a new item. Never dispatch that
    // replacement to the item registry as a second action on this actor.
    *stack = player.inventory.get_stack_in_hand(hand);
    fed || stack.uid != usage.snapshot.stack.uid || !stack.are_equal(&usage.snapshot.stack)
}

pub fn capture(player: &Arc<Player>, stack: &mut ItemStack, mob: &dyn Bucketable, hand: Hand) {
    let usage = BucketUse::new(player, hand);
    if !stack.is_empty()
        && usage.snapshot.stack.uid == stack.uid
        && usage.snapshot.stack.are_equal(stack)
        && usage.collect(mob)
    {
        let world = usage.snapshot.world();
        let entity = mob.get_entity();
        if !entity.is_silent() {
            world.play_sound(
                mob.pickup_sound(),
                SoundCategory::Neutral,
                &entity.pos.load(),
            );
        }
        if entity.is_leashed() {
            entity.unleash();
            if !entity.is_leashed() {
                world.drop_stack(&entity.block_pos.load(), ItemStack::new(1, &Item::LEAD));
            }
        }
        record_fill(player, mob.bucket_item());
        if usage.mode != GameMode::Creative {
            player.increment_stat(StatisticCategory::Used, i32::from(Item::WATER_BUCKET.id), 1);
        }
        if usage.mode == GameMode::Creative || usage.snapshot.stack.item_count > 1 {
            player.sync_inventory_to_client();
        }
    } else {
        usage.snapshot.correct(player);
    }
    // Both network handlers write their local stack after the interaction.
    *stack = player.inventory.get_stack_in_hand(hand);
}

pub(super) fn debit(user: Option<&BucketUse<'_>>) -> bool {
    user.is_none_or(|usage| {
        if get_mob_for_bucket(usage.snapshot.stack.item).is_none() {
            return true;
        }
        let result = (usage.mode != GameMode::Creative).then(|| ItemStack::new(1, &Item::BUCKET));
        usage.exchange(result.as_ref(), || true)
    })
}

pub(super) fn release(
    world: &Arc<World>,
    kind: &'static EntityType,
    stack: &ItemStack,
    pos: BlockPos,
    user: Option<&BucketUse<'_>>,
    commit: impl FnOnce() -> bool,
) -> bool {
    let at = Vector3::new(
        f64::from(pos.0.x) + 0.5,
        f64::from(pos.0.y),
        f64::from(pos.0.z) + 0.5,
    );
    let mob = from_type(kind, at, world, Uuid::new_v4());
    finalize_spawn(&mob, world, EntitySpawnReason::Bucket, None);
    apply_mob_bucket_components(stack, mob.as_ref(), user.map(|u| u.actor.as_ref()));
    if !world.spawn_creature_if(
        mob.clone(),
        CreatureSpawnReason::Bucket,
        user.map(|u| u.actor.clone()),
        commit,
    ) {
        return false;
    }
    if let Some(fish) = mob.get_mob().and_then(|mob| mob.as_fish()) {
        fish.play_ambient_sound();
    }
    true
}
