use super::FishingBobberEntity;
use crate::{
    entity::{
        Entity, EntityBase,
        experience_orb::ExperienceOrbEntity,
        item::ItemEntity,
        player::{ItemUseSnapshot, Player, advancement::trigger::AdvancementTrigger},
    },
    plugin::player::fish::{PlayerFishEvent, PlayerFishState},
    world::loot::{LootContextParameters, LootTableHandle, generate_loot_from_handle},
};
use rand::RngExt;
use sculith_data::{
    attributes::Attributes,
    entity::{EntityStatus, EntityType},
    item::Item,
    item_stack::ItemStack,
    statistic::{CustomStatistic, StatisticCategory},
    tag::{self, Taggable},
};
use sculith_protocol::bedrock::server::ActorEventID;
use sculith_util::{Hand, math::vector3::Vector3};
use std::sync::{
    Arc,
    atomic::Ordering::{Acquire, Relaxed, Release},
};

impl FishingBobberEntity {
    pub(crate) fn fish_event(
        &self,
        player: &Arc<Player>,
        state: PlayerFishState,
        hand: Hand,
        caught: Option<&Entity>,
        xp: i32,
    ) -> Option<i32> {
        let server = self.entity.world.load().server.upgrade()?;
        let event = server.plugin_manager.fire_blocking_lazy(&server, || {
            PlayerFishEvent::new(
                player.clone(),
                caught.map(|actor| actor.entity_uuid),
                self.entity.entity_uuid,
                caught.map_or_else(String::new, |actor| {
                    actor.entity_type.resource_name.to_string()
                }),
                state,
                hand,
                xp,
            )
        });
        event.map_or(Some(xp), |event| {
            (!event.cancelled).then_some(event.exp_to_drop)
        })
    }

    pub fn reel_in(&self, player: &Player, rod: &ItemStack) -> i32 {
        let Some(owner) = self
            .owner
            .get_player(&self.entity.world.load())
            .filter(|owner| std::ptr::eq(owner.as_ref(), player))
        else {
            return 0;
        };
        for hand in Hand::all() {
            let snapshot = ItemUseSnapshot::new(player, hand);
            if rod.uid == snapshot.stack.uid && rod.are_equal(&snapshot.stack) {
                return self.reel(&owner, &snapshot, hand).unwrap_or_default();
            }
        }
        0
    }

    pub(crate) fn reel(
        &self,
        player: &Arc<Player>,
        use_item: &ItemUseSnapshot,
        hand: Hand,
    ) -> Option<i32> {
        if use_item.stack.item.id != Item::FISHING_ROD.id
            || self.entity.is_removed()
            || !self.owner.matches(player.get_entity())
            || self.retrieving.swap(true, Acquire)
        {
            return None;
        }
        let world = use_item.world();
        let valid = || {
            !self.entity.is_removed()
                && Arc::ptr_eq(world, &self.entity.world.load())
                && self.owner_in_range(player, world)
                && use_item.unchanged(player)
                && world
                    .get_player_by_uuid(player.gameprofile.id)
                    .is_some_and(|live| Arc::ptr_eq(&live, player))
        };
        if !valid() {
            self.discard(Some(player));
            return None;
        }
        // A synchronous plugin can call the rod again. Keep the hook claimed
        // until all checks, publication and removal are complete.
        let damage = self.resolve_reel(player, use_item, hand, valid);
        if damage.is_some() {
            self.discard(Some(player));
        } else {
            self.retrieving.store(false, Release);
        }
        damage
    }

    fn resolve_reel(
        &self,
        player: &Arc<Player>,
        use_item: &ItemUseSnapshot,
        hand: Hand,
        valid: impl Fn() -> bool,
    ) -> Option<i32> {
        let world = use_item.world();
        let hooked = self.hooked_entity_id.load(Relaxed);
        if hooked != 0
            && let Some(target) = world.get_entity_by_id(hooked)
        {
            let actor = target.get_entity();
            self.fish_event(player, PlayerFishState::CaughtEntity, hand, Some(actor), 0)?;
            if !valid()
                || actor.is_removed()
                || self.hooked_entity_id.load(Relaxed) != hooked
                || !Arc::ptr_eq(&actor.world.load(), world)
            {
                return None;
            }
            actor.add_velocity((player.position() - self.entity.pos.load()) * 0.1);
            world.send_entity_status(
                &self.entity,
                EntityStatus::FishingRodReelIn,
                ActorEventID::None,
            );
            return Some(if actor.entity_type == &EntityType::ITEM {
                3
            } else {
                5
            });
        }

        if self.in_ground.load(Relaxed) {
            self.fish_event(player, PlayerFishState::InGround, hand, None, 0)?;
            return valid().then_some(2);
        }
        if self.bite_countdown.load(Relaxed) > 0 && self.bobbing.load(Relaxed) {
            return self.land_catch(player, use_item, hand, valid);
        }
        self.fish_event(player, PlayerFishState::ReelIn, hand, None, 0)?;
        valid().then_some(0)
    }

    fn land_catch(
        &self,
        player: &Arc<Player>,
        use_item: &ItemUseSnapshot,
        hand: Hand,
        valid: impl Fn() -> bool,
    ) -> Option<i32> {
        let world = use_item.world();
        let pos = self.entity.pos.load();
        let params = LootContextParameters {
            position: Some(pos),
            tool: Some(use_item.stack.clone()),
            this_entity: Some(self),
            world: Some(world),
            luck: self.luck + player.living_entity.get_attribute_value(&Attributes::LUCK) as f32,
            ..Default::default()
        };
        let table = world
            .get_loot_table("minecraft:gameplay/fishing")
            .unwrap_or(LootTableHandle::Static(
                &sculith_data::loot_table::GAMEPLAY_FISHING,
            ));
        let seed = self.bite_seed.load(Relaxed);
        let catches = generate_loot_from_handle(&table, seed, &params);
        if catches.is_empty() {
            return Some(0);
        }
        let mut published = false;
        for stack in catches {
            if stack.is_empty() {
                continue;
            }
            let base = Entity::new(world.clone(), pos, &EntityType::ITEM);
            let Some(xp) = self.fish_event(
                player,
                PlayerFishState::CaughtFish,
                hand,
                Some(&base),
                rand::rng().random_range(1..=6),
            ) else {
                break;
            };
            let delta = player.position() - pos;
            let velocity = Vector3::new(
                delta.x * 0.1,
                delta.y.mul_add(0.1, delta.length().sqrt() * 0.08),
                delta.z * 0.1,
            );
            let item = stack.item;
            let drop = Arc::new(ItemEntity::new_with_velocity(base, stack, velocity, 0));
            let current = || {
                valid()
                    && self.bite_countdown.load(Relaxed) > 0
                    && self.bite_seed.load(Relaxed) == seed
            };
            if !current()
                || !world.spawn_entity_with_init(drop, current, EntityBase::init_data_tracker)
            {
                break;
            }
            published = true;
            if item.has_tag(&tag::Item::MINECRAFT_FISHES) {
                player.increment_stat(
                    StatisticCategory::Custom,
                    CustomStatistic::FishCaught as i32,
                    1,
                );
            }
            player.trigger_advancement(AdvancementTrigger::FishedItem {
                item_id: format!("minecraft:{}", item.registry_key),
            });
            // Bound the number of spawned orbs even when a plugin overrides XP.
            if xp > 0 {
                ExperienceOrbEntity::spawn(
                    world,
                    player.position().add_raw(0.0, 0.5, 0.5),
                    xp.min(i32::from(i16::MAX)) as u32,
                );
            }
        }
        // After a partial catch in a custom pool, never replay earlier drops.
        published.then_some(1)
    }
}
