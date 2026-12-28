use crate::block::registry::BlockActionResult;
use crate::entity::EntityBase;
use crate::entity::mob::equipment::equip_on_target;
use crate::entity::player::Player;
use crate::server::Server;
use rustc_hash::FxHashMap;
use sculith_data::Block;
use sculith_data::BlockDirection;
use sculith_data::item::Item;
use sculith_data::item_stack::ItemStack;
use sculith_util::Hand;
use sculith_util::math::position::BlockPos;
use sculith_util::math::vector3::Vector3;
use std::sync::Arc;

use super::items::potions::{LingeringPotionItem, SplashPotionItem, ThrownPotion};
use super::{ItemBehaviour, ItemMetadata};

pub(crate) const fn should_try_block_placement(result: &BlockActionResult) -> bool {
    matches!(result, BlockActionResult::Pass)
}

#[derive(Default)]
pub struct ItemRegistry {
    items: FxHashMap<u16, Arc<dyn ItemBehaviour>>,
}

impl ItemRegistry {
    pub fn register<T: ItemBehaviour + ItemMetadata + 'static>(&mut self, item: T) {
        let val = Arc::new(item);
        self.items.reserve(T::ids().len());
        for i in T::ids() {
            self.items.insert(i, val.clone());
        }
    }

    /// Native thrown potions report success after the spawn event. A replacement
    /// behaviour retains the ordinary item dispatch and statistic handling.
    pub(crate) fn thrown_potion(&self, item_id: u16) -> Option<ThrownPotion> {
        if item_id != Item::SPLASH_POTION.id && item_id != Item::LINGERING_POTION.id {
            return None;
        }
        let behaviour = self.item_behaviour(item_id)?.as_any();
        if behaviour.is::<SplashPotionItem>() {
            return Some(ThrownPotion::Splash);
        }
        behaviour
            .is::<LingeringPotionItem>()
            .then_some(ThrownPotion::Lingering)
    }

    pub fn on_use(&self, stack: &ItemStack, player: &Player, hand: Hand) {
        let (yaw, pitch) = player.rotation();
        self.on_use_with_rotation(stack, player, yaw, pitch, hand);
    }

    pub fn on_use_with_rotation(
        &self,
        stack: &ItemStack,
        player: &Player,
        yaw: f32,
        pitch: f32,
        hand: Hand,
    ) {
        let item = stack.item;
        let cooldown = stack.get_use_cooldown();
        let cooldown_group = cooldown
            .and_then(|c| c.cooldown_group.clone())
            .unwrap_or_else(|| item.registry_key.to_string());

        if player.is_on_cooldown(&cooldown_group) {
            return;
        }

        if let Some(potion) = self.thrown_potion(item.id) {
            if !potion.launch(player, hand, yaw, pitch, Some(stack)) {
                return;
            }
        } else if let Some(item_behaviour) = self.item_behaviour(item.id) {
            item_behaviour.normal_use_with_hand(item, player, yaw, pitch, hand);
        } else if stack
            .get_data_component::<sculith_data::data_component_impl::KineticWeaponImpl>()
            .is_some()
        {
            crate::item::items::spear::SpearItem
                .normal_use_with_hand(item, player, yaw, pitch, hand);
        } else if stack
            .get_data_component::<sculith_data::data_component_impl::InstrumentImpl>()
            .is_some()
        {
            crate::item::items::goat_horn::GoatHornItem
                .normal_use_with_hand(item, player, yaw, pitch, hand);
        } else if stack
            .get_data_component::<sculith_data::data_component_impl::RecipesImpl>()
            .is_some()
        {
            crate::item::items::knowledge_book::KnowledgeBookItem
                .normal_use_with_hand(item, player, yaw, pitch, hand);
        }

        if let Some(cooldown) = cooldown
            && self.get_use_duration(item.id).is_none()
            && stack.get_max_use_time() == 0
        {
            player.start_cooldown(cooldown_group, (cooldown.seconds * 20.0) as i32);
        }
    }

    pub fn on_stopped_using(&self, stack: &ItemStack, player: &Player) {
        if let Some(behaviour) = self.item_behaviour(stack.item.id) {
            behaviour.on_stopped_using(stack, player);
        }
    }

    pub fn on_spear_jab(&self, stack: &ItemStack, player: &Player) {
        if let Some(behaviour) = self.item_behaviour(stack.item.id) {
            behaviour.on_spear_jab(stack, player);
        } else if stack
            .get_data_component::<sculith_data::data_component_impl::PiercingWeaponImpl>()
            .is_some()
        {
            crate::item::items::spear::SpearItem.on_spear_jab(stack, player);
        }
    }

    pub fn on_use_tick(
        &self,
        stack: &ItemStack,
        user: &dyn crate::entity::EntityBase,
        remaining_use_ticks: i32,
    ) {
        if let Some(behaviour) = self.item_behaviour(stack.item.id) {
            behaviour.on_use_tick(stack, user, remaining_use_ticks);
        } else if stack
            .get_data_component::<sculith_data::data_component_impl::KineticWeaponImpl>()
            .is_some()
        {
            crate::item::items::spear::SpearItem.on_use_tick(stack, user, remaining_use_ticks);
        }
    }

    /// Returns the item's use duration in ticks, as defined by its registered behaviour.
    /// Returns `None` if the item has no registered behaviour or its duration is 0.
    #[must_use]
    pub fn get_use_duration(&self, item_id: u16) -> Option<i32> {
        self.item_behaviour(item_id)
            .map(|b| b.get_use_duration())
            .filter(|&d| d > 0)
    }

    #[expect(clippy::too_many_arguments)]
    pub fn use_on_block(
        &self,
        stack: &mut ItemStack,
        player: &Player,
        location: BlockPos,
        face: BlockDirection,
        cursor_pos: Vector3<f32>,
        block: &Block,
        server: &Server,
    ) -> BlockActionResult {
        if !player.may_apply_item_to_block(stack, block) {
            return BlockActionResult::Fail;
        }
        let cooldown = stack.get_use_cooldown().cloned();
        let cooldown_group = cooldown
            .as_ref()
            .and_then(|c| c.cooldown_group.clone())
            .unwrap_or_else(|| stack.item.registry_key.to_string());

        if player.is_on_cooldown(&cooldown_group) {
            return BlockActionResult::Pass;
        }

        let item_behaviour = self.item_behaviour(stack.item.id);
        let result = if let Some(item_behaviour) = item_behaviour {
            item_behaviour.use_on_block(stack, player, location, face, cursor_pos, block, server)
        } else if let Some(bt) = stack
            .get_data_component::<sculith_data::data_component_impl::BlockTransformerImpl>()
            .map(|b| b.transformer.clone())
        {
            match bt.strip_prefix("minecraft:").unwrap_or(&bt) {
                "axe" => crate::item::items::axe::AxeItem
                    .use_on_block(stack, player, location, face, cursor_pos, block, server),
                "hoe" => crate::item::items::hoe::HoeItem
                    .use_on_block(stack, player, location, face, cursor_pos, block, server),
                "shovel" => crate::item::items::shovel::ShovelItem
                    .use_on_block(stack, player, location, face, cursor_pos, block, server),
                _ => BlockActionResult::Pass,
            }
        } else {
            BlockActionResult::Pass
        };

        if matches!(
            result,
            BlockActionResult::Success | BlockActionResult::SuccessServer
        ) && let Some(cooldown) = cooldown
        {
            player.start_cooldown(cooldown_group, (cooldown.seconds * 20.0) as i32);
        }

        result
    }

    pub fn use_on_entity(
        &self,
        stack: &mut ItemStack,
        player: &Player,
        entity: Arc<dyn EntityBase>,
    ) {
        if let Some(mob) = entity.get_mob()
            && equip_on_target(mob, player, stack)
        {
            return;
        }

        let item_behaviour = self.item_behaviour(stack.item.id);
        if let Some(item_behaviour) = item_behaviour {
            item_behaviour.use_on_entity(stack, player, entity);
        }
    }

    pub fn can_mine(&self, item: &Item, player: &Player) -> bool {
        if let Some(behaviour) = self.item_behaviour(item.id) {
            return behaviour.can_mine(player);
        }
        true
    }

    #[must_use]
    pub fn item_behaviour(&self, item: u16) -> Option<&Arc<dyn ItemBehaviour>> {
        self.items.get(&item)
    }
}

#[cfg(test)]
mod tests {
    use super::should_try_block_placement;
    use crate::block::registry::BlockActionResult;

    #[test]
    fn block_placement_only_follows_pass() {
        assert!(should_try_block_placement(&BlockActionResult::Pass));

        for result in [
            BlockActionResult::Success,
            BlockActionResult::SuccessServer,
            BlockActionResult::Consume,
            BlockActionResult::Fail,
            BlockActionResult::PassToDefaultBlockAction,
        ] {
            assert!(!should_try_block_placement(&result));
        }
    }
}
