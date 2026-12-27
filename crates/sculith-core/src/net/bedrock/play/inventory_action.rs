#[allow(clippy::wildcard_imports)]
use super::*;
use crate::block::{BlockPlacement, registry::BlockActionResult};
use crate::entity::decoration::item_frame::ItemFrameEntity;
use crate::item::items::bucket::{is_fluid_bucket, use_bucket_on_block};
use crate::{entity::player::ItemUseSnapshot, item::registry::should_try_block_placement};
use sculith_data::item::Item;
use sculith_protocol::{
    bedrock::server::inventory_transaction::HandSlot,
    codec::item_stack_seralizer::ItemStackSerializer, java::client::play::CSetPlayerInventory,
};

pub(super) const SIMULATION_TICK_TRIGGER: u8 = 2;
const PREDICTED_SUCCESS: u8 = 1;

impl BedrockClient {
    fn correct_rejected_food_use(&self, player: &Player) {
        // Holding use can repeat rejected transactions. Limit prediction corrections
        // to every 20 ticks, without indefinitely trusting a previously sent snapshot.
        const CORRECTION_INTERVAL_TICKS: i32 = 20;
        let tick = player.tick_counter.load(Ordering::Relaxed);
        let recently_corrected = self.last_food_rejection_tick.load().is_some_and(|last| {
            tick >= last && tick.saturating_sub(last) < CORRECTION_INTERVAL_TICKS
        });
        let has_active_use = player
            .living_entity
            .item_in_use
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_some();
        if recently_corrected && !has_active_use {
            return;
        }
        if player.has_client_loaded() {
            self.last_food_rejection_tick.store(Some(tick));
        }
        player.living_entity.clear_active_hand();
        player.send_health();
    }

    fn correct_rejected_placement(
        player: &Player,
        world: &Arc<crate::world::World>,
        placement: &BlockPlacement,
        slot: VarInt,
        placed_block: &sculith_data::Block,
    ) {
        let clicked = placement.clicked_pos;
        if crate::block::blocks::bed::is_bed(placed_block) {
            crate::block::blocks::bed::correct_placement(player, world, placement);
        } else if crate::block::blocks::chests::is_chest(placed_block) {
            crate::block::blocks::chests::correct_placement(player, world, placement);
        } else if crate::block::blocks::vertical::handles(placed_block) {
            crate::block::blocks::vertical::correct_placement(player, world, placement);
        } else if Arc::ptr_eq(world, &player.world())
            && player.can_interact_with_block_at(&clicked, 1.0)
        {
            let adjacent = clicked.offset(placement.clicked_face.to_offset());
            for position in [clicked, adjacent] {
                if let Some(state) = world.get_block_state_id_if_loaded(&position) {
                    player.send_block_change(position, state.as_u16());
                }
            }
        }

        let stack = player.inventory().get_slot(slot.0 as usize);
        player.try_send_slot_set_packet(&CSetPlayerInventory::new(
            slot,
            &ItemStackSerializer::from(stack),
        ));
    }

    #[allow(clippy::too_many_lines, clippy::collapsible_if, clippy::unreachable)]
    pub(super) fn handle_item_transaction(&self, player: &Arc<Player>, data: TransactionData) {
        match data {
            TransactionData::Normal(_) | TransactionData::Mismatch(_) => {}
            TransactionData::UseItem(data) => {
                let world = player.world();
                let Some(server) = world.server.upgrade() else {
                    return;
                };

                if data.action_type.0 == 0 {
                    let Some(face) = BlockDirection::from_index(data.block_face) else {
                        return;
                    };
                    let placement = BlockPlacement {
                        clicked_pos: data.block_position,
                        clicked_face: face,
                        cursor_pos: data.click_position,
                        hand: Hand::Right,
                    };
                    let runtime = data.block_runtime_id.0;
                    let claimed_frame = ItemFrameEntity::is_frame_runtime(runtime);
                    let unknown_air = runtime == 0
                        && world
                            .get_block_state_if_loaded(&data.block_position)
                            .is_some_and(sculith_data::BlockState::is_air);
                    if claimed_frame || unknown_air {
                        let handled = data.trigger_type != SIMULATION_TICK_TRIGGER
                            && ItemFrameEntity::handle_bedrock_action(
                                self,
                                player,
                                &server,
                                data.block_position,
                                Some((&placement, runtime)),
                            );
                        if handled || claimed_frame {
                            return;
                        }
                    }
                    let snapshot = ItemUseSnapshot::new(player, Hand::Right);
                    let before_use = &snapshot.stack;
                    if (before_use.item.id == Item::FISHING_ROD.id
                        || is_fluid_bucket(before_use.item))
                        && data.trigger_type == SIMULATION_TICK_TRIGGER
                    {
                        return;
                    }
                    let Some(block) = snapshot.block_interaction(player, &server, &placement)
                    else {
                        return;
                    };
                    let world = snapshot.world();
                    if player.gamemode.load() == GameMode::Spectator {
                        if let Some(factory) = server.block_registry.get_screen_handler_factory(
                            block,
                            player,
                            &placement.clicked_pos,
                            &server,
                            world,
                        ) {
                            player
                                .open_handled_screen(factory.as_ref(), Some(placement.clicked_pos));
                        }
                        return;
                    }

                    let mut held_item = before_use.clone();
                    let result = if !player.get_entity().is_sneaking() || held_item.is_empty() {
                        server.block_registry.use_clicked_block(
                            player,
                            &server,
                            world,
                            block,
                            &placement,
                            &mut held_item,
                        )
                    } else {
                        BlockActionResult::Pass
                    };
                    if matches!(result, BlockActionResult::Fail) {
                        snapshot.correct_block_use(player, &placement, None);
                        return;
                    }
                    if result.consumes_action() {
                        if !held_item.are_equal(before_use) || !snapshot.unchanged(player) {
                            snapshot.record_block_use(player);
                        }
                        if !held_item.are_equal(before_use) {
                            if before_use.is_damageable() && held_item.is_empty() {
                                player.increment_stat(
                                    sculith_data::statistic::StatisticCategory::Broken,
                                    i32::from(before_use.item.id),
                                    1,
                                );
                                player.world().send_entity_status(
                                    player.get_entity(),
                                    crate::entity::equipment_break_status(
                                        &EquipmentSlot::MAIN_HAND,
                                    ),
                                    ActorEventID::None,
                                );
                            }
                            let selected = player.inventory().get_selected_slot() as usize;
                            player.inventory().set_held_item(held_item.clone());
                            player.sync_hand_slot(selected, held_item);
                        }
                        return;
                    }

                    if is_fluid_bucket(before_use.item) {
                        use_bucket_on_block(player, snapshot, placement.clicked_pos, face);
                        return;
                    }

                    if before_use.item.id == Item::GOAT_HORN.id
                        || (before_use.item.id == Item::FIREWORK_ROCKET.id
                            && player.get_entity().is_fall_flying())
                    {
                        if snapshot.unchanged(player) {
                            server.item_registry.on_use(before_use, player, Hand::Right);
                        } else {
                            snapshot.correct_block_use(player, &placement, None);
                        }
                        return;
                    }

                    // Cast or reel if the targeted block does not handle the interaction.
                    if before_use.item.id == Item::FISHING_ROD.id {
                        if snapshot.unchanged(player) {
                            server.item_registry.on_use(before_use, player, Hand::Right);
                        } else {
                            snapshot.correct_block_use(player, &placement, None);
                        }
                        return;
                    }

                    let mut stack = held_item;
                    if !stack.is_empty() {
                        let item_id = stack.item.id;
                        let before = stack.clone();
                        let item_result = server.item_registry.use_on_block(
                            &mut stack,
                            player,
                            data.block_position,
                            face,
                            data.click_position,
                            block,
                            &server,
                        );

                        if matches!(item_result, BlockActionResult::Fail) {
                            snapshot.correct_block_use(player, &placement, None);
                            return;
                        }
                        if should_try_block_placement(&item_result)
                            && let Some(placed_block) =
                                sculith_data::Block::from_item_id(stack.item.id)
                        {
                            let placed = server
                                .block_registry
                                .place_block_from_interaction(
                                    player,
                                    placed_block,
                                    &server,
                                    &placement,
                                    &snapshot,
                                )
                                .is_ok_and(|result| result.is_some());
                            if !placed {
                                // Leave callback changes to the player's held stack in place.
                                if !before.are_equal(&stack) && snapshot.unchanged(player) {
                                    player.inventory().set_held_item(stack);
                                }
                                if data.client_prediction == PREDICTED_SUCCESS {
                                    Self::correct_rejected_placement(
                                        player,
                                        world,
                                        &placement,
                                        data.hot_bar_slot,
                                        placed_block,
                                    );
                                }
                                return;
                            }
                            if !snapshot.unchanged(player) {
                                snapshot.correct(player);
                                return;
                            }
                            stack.decrement_unless_creative(player.gamemode.load(), 1);
                            snapshot.record_block_use(player);
                        } else if item_result.consumes_action() || !stack.are_equal(&before) {
                            snapshot.record_block_use(player);
                        }
                        if before.is_damageable() && stack.is_empty() {
                            player.increment_stat(
                                sculith_data::statistic::StatisticCategory::Broken,
                                item_id as i32,
                                1,
                            );
                            player.world().send_entity_status(
                                player.get_entity(),
                                crate::entity::equipment_break_status(&EquipmentSlot::MAIN_HAND),
                                ActorEventID::None,
                            );
                        }
                        player.inventory().set_held_item(stack);
                    }
                } else if data.action_type.0 == 1 {
                    // Click air / Use item
                    let hand = match data.hand {
                        HandSlot::Mainhand => Hand::Right,
                        HandSlot::Offhand => Hand::Left,
                    };
                    let snapshot = ItemUseSnapshot::new(player, hand);
                    if !server.content.item(snapshot.stack.item) {
                        snapshot.correct(player);
                        return;
                    }
                    if snapshot.stack.item.id == Item::FISHING_ROD.id
                        && data.trigger_type == SIMULATION_TICK_TRIGGER
                    {
                        return;
                    }
                    let mut held = snapshot.stack.clone();

                    let mut event = PlayerInteractEvent::new(
                        player,
                        InteractAction::RightClickAir,
                        &sculith_data::Block::AIR,
                        None,
                    );
                    server.plugin_manager.fire_blocking(&server, &mut event);
                    if event.cancelled || !snapshot.unchanged(player) {
                        snapshot.correct(player);
                        return;
                    }

                    // These items record a use only when the action succeeds.
                    if !held.is_empty()
                        && !is_fluid_bucket(held.item)
                        && held.item.id != Item::GOAT_HORN.id
                        && held.item.id != Item::FIREWORK_ROCKET.id
                        && held.item.id != Item::FISHING_ROD.id
                    {
                        player.increment_stat(
                            sculith_data::statistic::StatisticCategory::Used,
                            held.item.id as i32,
                            1,
                        );
                    }

                    let stack_for_use = held.clone();

                    {
                        let mut cooldown_active = false;
                        if let Some(cooldown) = held.get_use_cooldown() {
                            let group = cooldown
                                .cooldown_group
                                .clone()
                                .unwrap_or_else(|| held.item.registry_key.to_string());
                            if player.is_on_cooldown(&group) {
                                cooldown_active = true;
                            }
                        }

                        if !cooldown_active {
                            // Bedrock can repeat click-air while using an item. Do not
                            // restart its server-side use timer on these timed inputs.
                            let already_using =
                                player.living_entity.item_use_time.load(Ordering::Relaxed) > 0
                                    && player
                                        .living_entity
                                        .item_in_use
                                        .lock()
                                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                                        .as_ref()
                                        .is_some_and(|item| {
                                            item.are_items_and_components_equal(&held)
                                        });
                            if !already_using
                                && held.get_data_component::<ConsumableImpl>().is_some()
                            {
                                if held
                                    .get_data_component::<FoodImpl>()
                                    .is_none_or(|food| player.can_eat(food.can_always_eat))
                                {
                                    player.living_entity.start_bedrock_consumable(
                                        &server,
                                        player,
                                        self,
                                        hand,
                                        held.clone(),
                                    );
                                } else {
                                    // Correct predicted eating when the server's food
                                    // level is already full, even if it has not changed.
                                    self.correct_rejected_food_use(player);
                                }
                            }
                            player.try_equip_held_item(hand, &mut held);
                        }
                    }

                    server.item_registry.on_use(&stack_for_use, player, hand);
                }
            }
            TransactionData::UseItemOnEntity(data) => {
                let action = match data.action_type.0 {
                    // Bedrock does not distinguish an entity hit position here. ItemInteract is
                    // therefore exposed as the general Interact action rather than InteractAt.
                    0 | 2 => ActionType::Interact,
                    1 => ActionType::Attack,
                    action => {
                        tracing::warn!("invalid UseItemOnEntity action type {action}");
                        return;
                    }
                };
                let Ok(target_runtime_id) = i32::try_from(data.target_entity_runtime_id.0) else {
                    tracing::warn!(
                        "invalid UseItemOnEntity target runtime ID {}",
                        data.target_entity_runtime_id.0
                    );
                    return;
                };

                let world = player.world();
                let Some(target) = world.get_entity_by_id(target_runtime_id) else {
                    return;
                };
                // Frames have no Bedrock actor runtime ID. Their block action
                // checks pairing and reach before firing the entity event.
                if target.cast_any().is::<ItemFrameEntity>()
                    || !player.can_interact_with_entity(target.as_ref(), 1.0)
                {
                    return;
                }
                let Some(server) = world.server.upgrade() else {
                    return;
                };

                let mut event = PlayerInteractEntityEvent::new(
                    player,
                    target.clone(),
                    action,
                    None,
                    player.get_entity().is_sneaking(),
                );
                server.plugin_manager.fire_blocking(&server, &mut event);
                if event.cancelled {
                    return;
                }

                match event.action {
                    ActionType::Interact | ActionType::InteractAt => {
                        let mut stack = player.inventory().held_item();
                        if !server.content.item(stack.item) {
                            return;
                        }
                        let item_id = stack.item.id;
                        let before = stack.clone();
                        let native_interaction = event.target.interact_with_hand(
                            player,
                            &mut stack,
                            sculith_util::Hand::Right,
                        );
                        if !native_interaction
                            .unwrap_or_else(|| event.target.interact(player, &mut stack))
                        {
                            server
                                .item_registry
                                .use_on_entity(&mut stack, player, event.target);
                        }
                        if native_interaction.is_none() && !stack.are_equal(&before) {
                            player.increment_stat(
                                sculith_data::statistic::StatisticCategory::Used,
                                item_id as i32,
                                1,
                            );
                            if before.is_damageable() && stack.is_empty() {
                                player.increment_stat(
                                    sculith_data::statistic::StatisticCategory::Broken,
                                    item_id as i32,
                                    1,
                                );
                                player.world().send_entity_status(
                                    player.get_entity(),
                                    crate::entity::equipment_break_status(
                                        &EquipmentSlot::MAIN_HAND,
                                    ),
                                    ActorEventID::None,
                                );
                            }
                        }
                        player.inventory().set_held_item(stack);
                    }
                    ActionType::Attack => player.attack_from_client(&server, &world, &event.target),
                }
            }
            TransactionData::ReleaseItem(_data) => {
                let item_in_use = player
                    .living_entity
                    .item_in_use
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone();
                if let Some(stack) = item_in_use {
                    let Some(server) = player.world().server.upgrade() else {
                        return;
                    };
                    server.item_registry.on_stopped_using(&stack, player);
                }
                player.living_entity.clear_active_hand();
            }
        }
    }
}
