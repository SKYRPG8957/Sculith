#[allow(clippy::wildcard_imports)]
use super::*;
use crate::entity::{living::LivingEntity, player::ItemUseSnapshot};
use sculith_util::version::JavaMinecraftVersion;

impl JavaClient {
    pub fn handle_use_item(&self, player: &Arc<Player>, use_item: &SUseItem, server: &Arc<Server>) {
        if !player.has_client_loaded() {
            return;
        }
        player.update_last_action_time();

        let Ok(hand) = Hand::from_packet_id(use_item.hand.0) else {
            self.try_kick(&TextComponent::text("InvalidHand"));
            return;
        };
        if self.version.load() >= JavaMinecraftVersion::V_1_21
            && (!use_item.yaw.is_finite() || !use_item.pitch.is_finite())
        {
            self.try_kick(&TextComponent::text("Invalid item use rotation"));
            return;
        }
        self.update_sequence(use_item.sequence.0);

        let snapshot = ItemUseSnapshot::new(player, hand);
        if !server.content.item(snapshot.stack.item) {
            snapshot.correct(player);
            return;
        }
        let mut item_in_hand = snapshot.stack.clone();

        let mut consume_event =
            crate::plugin::api::events::player::player_item_consume::PlayerItemConsumeEvent::new(
                player.clone(),
                item_in_hand.item.registry_key.to_string(),
            );
        server
            .plugin_manager
            .fire_blocking(server, &mut consume_event);
        if consume_event.cancelled || !snapshot.unchanged(player) {
            snapshot.correct(player);
            return;
        }

        let item_id = item_in_hand.item.id;

        let hit = player.world().clip(&sculith_world::clip::ClipContext::new(
            player.eye_position(),
            player.eye_position().add(
                &(Vector3::rotation_vector(f64::from(use_item.pitch), f64::from(use_item.yaw))
                    * 4.5),
            ),
            sculith_world::clip::ClipBlock::Outline,
            sculith_world::clip::ClipFluid::None,
        ));

        let mut event = if hit.is_miss {
            PlayerInteractEvent::new(player, InteractAction::RightClickAir, &Block::AIR, None)
        } else {
            let hit_pos = hit.block_pos;
            PlayerInteractEvent::new(
                player,
                InteractAction::RightClickBlock,
                player.world().get_block(&hit_pos),
                Some(hit_pos),
            )
        };
        let stack_for_use = item_in_hand.clone();
        let (use_yaw, use_pitch) = if self.version.load() >= JavaMinecraftVersion::V_1_21 {
            (use_item.yaw, use_item.pitch)
        } else {
            player.rotation()
        };
        server.plugin_manager.fire_blocking(server, &mut event);
        if event.cancelled || !snapshot.unchanged(player) {
            snapshot.correct(player);
            return;
        }
        // These items record a use only when the action succeeds.
        if item_id != Item::GOAT_HORN.id
            && item_id != Item::FIREWORK_ROCKET.id
            && item_id != Item::FISHING_ROD.id
            && server.item_registry.thrown_potion(item_id).is_none()
        {
            player.increment_stat(StatisticCategory::Used, item_id as i32, 1);
        }
        // Statistic callbacks can change the slot or replace a drink.
        if LivingEntity::is_drink(&item_in_hand) && !snapshot.unchanged(player) {
            snapshot.correct(player);
            return;
        }
        Self::prepare_hand_item_for_use(player, hand, &mut item_in_hand);
        server
            .item_registry
            .on_use_with_rotation(&stack_for_use, player, use_yaw, use_pitch, hand);
    }

    fn prepare_hand_item_for_use(player: &Arc<Player>, hand: Hand, held: &mut ItemStack) {
        let group = held
            .get_use_cooldown()
            .and_then(|c| c.cooldown_group.clone())
            .unwrap_or_else(|| held.item.registry_key.to_string());
        if player.is_on_cooldown(&group) {
            return;
        }

        if held.get_data_component::<ConsumableImpl>().is_some()
            || held.get_data_component::<BlocksAttacksImpl>().is_some()
            || held
                .get_data_component::<sculith_data::data_component_impl::KineticWeaponImpl>()
                .is_some()
        {
            // If its food we want to make sure we can actually consume it
            if let Some(food) = held.get_data_component::<FoodImpl>() {
                if player.can_eat(food.can_always_eat) {
                    player.living_entity.set_active_hand(
                        hand,
                        held.clone(),
                        held.get_max_use_time(),
                    );
                }
            } else {
                player
                    .living_entity
                    .set_active_hand(hand, held.clone(), held.get_max_use_time());
            }
        }
        player.try_equip_held_item(hand, held);
    }
}
