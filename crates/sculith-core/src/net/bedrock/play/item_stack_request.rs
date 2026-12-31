#[allow(clippy::wildcard_imports)]
use super::*;
use crate::block::entities::beacon::BeaconBlockEntity;
use crate::net::bedrock::recipe;
use sculith_data::screen::WindowType;
use sculith_inventory::mount_screen_handler::MountScreenHandler;
use sculith_inventory::{
    anvil::anvil_screen_handler::AnvilScreenHandler,
    beacon_screen_handler::BeaconScreenHandler,
    cartography_table_screen_handler::CartographyTableScreenHandler,
    grindstone_screen_handler::GrindstoneScreenHandler,
    loom_screen_handler::LoomScreenHandler,
    merchant::merchant_screen_handler::{MerchantScreenHandler, TradeRewards},
    smithing_table_screen_handler::SmithingTableScreenHandler,
    stonecutter_screen_handler::StonecutterScreenHandler,
};
use sculith_protocol::bedrock::{
    client::item_stack_response::{
        CItemStackResponse, ItemStackResponseContainerInfo, ItemStackResponseInfo,
        ItemStackResponseSlotInfo,
    },
    server::item_stack_request::{ItemStackRequest, ItemStackRequestSlotInfo, SItemStackRequest},
};
use std::{
    time::{Duration, Instant},
    vec::IntoIter,
};

use super::player_inventory::{
    InventoryCommit, StorageContext, WaitingStorageRequest, can_resume_storage_request,
    craft_count, stack_fits,
};

const STORAGE_REQUEST_WAIT: Duration = Duration::from_secs(1);

pub(in crate::net::bedrock) struct WaitingStorageBatch {
    current: WaitingStorageRequest,
    remaining: IntoIter<ItemStackRequest>,
    storage: StorageContext,
    retry_until: Instant,
}

impl BedrockClient {
    pub(in crate::net::bedrock) fn finish_inline_inventory(
        &self,
        player: &Arc<Player>,
        request: ItemStackRequest,
        position_is_current: bool,
    ) {
        if position_is_current
            && player.has_client_loaded()
            && !player.living_entity.is_dead_or_dying()
            && player.has_stable_world_membership()
        {
            self.handle_item_stack_request(
                player,
                SItemStackRequest {
                    requests: vec![request],
                },
            );
        } else {
            self.try_enqueue_client_packet(&CItemStackResponse {
                responses: vec![build_stack_response(request.request_id, 1, Vec::new())],
            });
            if player.has_client_loaded() && player.has_stable_world_membership() {
                self.resend_player_inventory(player);
            }
        }
    }

    pub fn handle_item_stack_request(&self, player: &Arc<Player>, packet: SItemStackRequest) {
        let _ = self.apply_stack_requests(player, packet, None);
    }

    pub(in crate::net::bedrock) fn start_queued_stack_requests(
        &self,
        player: &Arc<Player>,
        packet: SItemStackRequest,
    ) -> Option<Box<WaitingStorageBatch>> {
        self.apply_stack_requests(player, packet, Some(Instant::now() + STORAGE_REQUEST_WAIT))
            .map(Box::new)
    }

    fn apply_stack_requests(
        &self,
        player: &Arc<Player>,
        packet: SItemStackRequest,
        retry_until: Option<Instant>,
    ) -> Option<WaitingStorageBatch> {
        if let Some(storage) = StorageContext::capture(player) {
            self.apply_storage_requests(player, storage, packet.requests.into_iter(), retry_until)
        } else {
            self.apply_other_stack_requests(player, packet);
            None
        }
    }

    fn apply_storage_requests(
        &self,
        player: &Arc<Player>,
        storage: StorageContext,
        mut remaining: IntoIter<ItemStackRequest>,
        retry_until: Option<Instant>,
    ) -> Option<WaitingStorageBatch> {
        while let Some(request) = remaining.next() {
            if retry_until.is_some() && !can_resume_storage_request(player) {
                self.reject_storage_requests(player, request.request_id, remaining);
                return None;
            }
            // Confirmation spends the payment itself. Ordinary beacon transfers
            // go through the same atomic inventory plan as other workstations.
            if let Some(response) = beacon_payment_response(player, &storage, &request) {
                let rejected = response.result != 0;
                self.try_enqueue_client_packet(&CItemStackResponse {
                    responses: vec![response],
                });
                if rejected {
                    self.resend_player_inventory(player);
                }
                continue;
            }
            if let Some(current) =
                self.handle_inventory_request(player, &request, Some(&storage), retry_until)
                && let Some(retry_until) = retry_until
            {
                tracing::trace!(target: "sculith::inventory", request_id = request.request_id.0, "Bedrock storage transfer deferred while checkpoint is busy");
                return Some(WaitingStorageBatch {
                    current,
                    remaining,
                    storage,
                    retry_until,
                });
            }
        }
        None
    }

    pub(in crate::net::bedrock) fn resume_queued_stack_requests(
        &self,
        player: &Arc<Player>,
        waiting: Box<WaitingStorageBatch>,
    ) -> Option<Box<WaitingStorageBatch>> {
        let outcome = waiting
            .current
            .try_commit(player, Instant::now() < waiting.retry_until);
        if outcome == InventoryCommit::Busy {
            return Some(waiting);
        }
        let WaitingStorageBatch {
            current,
            remaining,
            storage,
            retry_until,
        } = *waiting;
        if outcome == InventoryCommit::Rejected {
            self.reject_storage_requests(player, current.request_id, remaining);
            return None;
        }
        self.finish_waiting_inventory_request(player, current);
        self.apply_storage_requests(player, storage, remaining, Some(retry_until))
            .map(Box::new)
    }

    fn reject_storage_requests(
        &self,
        player: &Player,
        first: VarInt,
        remaining: IntoIter<ItemStackRequest>,
    ) {
        self.try_enqueue_client_packet(&CItemStackResponse {
            responses: std::iter::once(first)
                .chain(remaining.map(|request| request.request_id))
                .map(|request_id| build_stack_response(request_id, 1, Vec::new()))
                .collect(),
        });
        if can_resume_storage_request(player) {
            self.resend_player_inventory(player);
        }
    }

    fn apply_other_stack_requests(&self, player: &Arc<Player>, packet: SItemStackRequest) {
        use sculith_protocol::bedrock::server::item_stack_request::ItemStackRequestAction;
        let planned =
            |request: &sculith_protocol::bedrock::server::item_stack_request::ItemStackRequest| {
                super::player_inventory::is_player_inventory_request(request)
                    || request.actions.iter().any(|action| {
                        matches!(action, ItemStackRequestAction::CraftCreative { .. })
                    })
            };
        let manual_craft = |request: &ItemStackRequest| {
            super::player_inventory::grid_recipe_actions(&request.actions).is_some()
        };
        if !packet
            .requests
            .iter()
            .any(|request| planned(request) || manual_craft(request))
        {
            self.handle_regular_stack_requests(player, packet);
            return;
        }
        // Preserve request order when planned and specialized operations share a batch.
        for request in packet.requests {
            if manual_craft(&request) && self.handle_manual_craft(player, &request) {
                continue;
            }
            if planned(&request) {
                let _ = self.handle_inventory_request(player, &request, None, None);
            } else {
                self.handle_regular_stack_requests(
                    player,
                    SItemStackRequest {
                        requests: vec![request],
                    },
                );
            }
        }
    }

    #[allow(clippy::too_many_lines)]
    fn handle_regular_stack_requests(
        &self,
        player: &Arc<Player>,
        packet: sculith_protocol::bedrock::server::item_stack_request::SItemStackRequest,
    ) {
        use sculith_protocol::bedrock::server::item_stack_request::ItemStackRequestAction;

        let (responses, inventory_updated, rejected, rewards) = {
            let current_screen_handler = player
                .current_screen_handler
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            let mut screen_handler = current_screen_handler
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);

            let mut responses = Vec::with_capacity(packet.requests.len());

            let mut current = true;
            let mut rejected = false;
            for mut request in packet.requests {
                if !current {
                    responses.push(build_stack_response(request.request_id, 1, Vec::new()));
                    continue;
                }
                let mut created_item: Option<ItemStack> = None;
                let mut crafting_inputs_consumed = false;
                let mut priced_inputs = result_inputs(&*screen_handler);
                let mut updates = Vec::new();
                let mut result = 0u8; // 0 = Success, 1 = Error

                // A table opened while a different request was being processed
                // must never reach the generic grid fallback (slot 0 is an input).
                if screen_handler.as_any().is::<BeaconScreenHandler>()
                    || screen_handler.as_any().is::<SmithingTableScreenHandler>()
                    || screen_handler
                        .as_any()
                        .is::<CartographyTableScreenHandler>()
                {
                    responses.push(build_stack_response(request.request_id, 1, Vec::new()));
                    continue;
                }
                if request
                    .actions
                    .iter()
                    .any(|action| touches_unroutable_slot(&*screen_handler, action))
                {
                    tracing::debug!("Item stack request targets an unavailable screen slot");
                    result = 1;
                    request.actions.clear();
                }

                for action in request.actions {
                    match action {
                        ItemStackRequestAction::CraftCreative { .. }
                        | ItemStackRequestAction::BeaconPayment { .. } => {
                            result = 1;
                            break;
                        }
                        ItemStackRequestAction::Take {
                            count,
                            source,
                            destination,
                        }
                        | ItemStackRequestAction::Place {
                            count,
                            source,
                            destination,
                        } => {
                            let mut source_stack =
                                get_slot_stack(&*screen_handler, &source, created_item.as_ref());
                            if source_stack.is_empty() && created_item.is_none() {
                                tracing::debug!("Source stack is empty in Take/Place");
                                result = 1;
                                break;
                            }
                            if same_request_slot(&*screen_handler, &source, &destination)
                                || takes_unpaid_result(
                                    &*screen_handler,
                                    &source,
                                    crafting_inputs_consumed,
                                    created_item.as_ref(),
                                    &priced_inputs,
                                )
                            {
                                result = 1;
                                break;
                            }
                            let count = count.min(source_stack.item_count);
                            if count > 0 {
                                if merchant_result(&*screen_handler, &source) {
                                    let Some(handler) = screen_handler
                                        .as_any_mut()
                                        .downcast_mut::<MerchantScreenHandler>()
                                    else {
                                        result = 1;
                                        break;
                                    };
                                    let Some(dest_stack) = merchant_destination(
                                        handler,
                                        &destination,
                                        &source_stack,
                                        count,
                                    ) else {
                                        result = 1;
                                        break;
                                    };
                                    if player.is_spectator()
                                        || !player.can_use_screen(handler)
                                        || !handler.complete_bedrock_trade(player.as_ref())
                                    {
                                        result = 1;
                                        break;
                                    }

                                    update_slot_stack(
                                        player,
                                        handler,
                                        &destination,
                                        dest_stack.clone(),
                                    );
                                    record_merchant_updates(handler, &mut updates, Some(&source));
                                    record_update(
                                        &mut updates,
                                        destination.container_name.clone(),
                                        destination.slot_id,
                                        &dest_stack,
                                    );
                                    continue;
                                }

                                let mut dest_stack = get_slot_stack(
                                    &*screen_handler,
                                    &destination,
                                    created_item.as_ref(),
                                );
                                if dest_stack.is_empty() {
                                    dest_stack = source_stack.copy_with_count(count);
                                } else if dest_stack.are_items_and_components_equal(&source_stack)
                                    && let Some(total) = dest_stack.item_count.checked_add(count)
                                {
                                    dest_stack.item_count = total;
                                } else {
                                    tracing::debug!(
                                        "Destination stack is not compatible with source stack"
                                    );
                                    result = 1;
                                    break;
                                }

                                if !request_slot_accepts(
                                    &*screen_handler,
                                    &destination,
                                    &dest_stack,
                                ) {
                                    result = 1;
                                    break;
                                }

                                let remaining_count = source_stack.item_count - count;
                                if let Some(out_slot) =
                                    get_output_screen_slot(&*screen_handler, &source)
                                    && !crafting_inputs_consumed
                                {
                                    let slot =
                                        screen_handler.get_behaviour().slots[out_slot].clone();
                                    // Paying for the result consumes the inputs, so writing the
                                    // merged stack back into one of them would restore it.
                                    if !slot.can_take_items(player.as_ref())
                                        || is_result_payment_slot(&*screen_handler, &destination)
                                    {
                                        result = 1;
                                        break;
                                    }
                                    // Result callbacks account for the items actually taken.
                                    source_stack.set_count(count);
                                    slot.on_take_item(player.as_ref(), &source_stack);
                                    priced_inputs = result_inputs(&*screen_handler);
                                    record_specialized_container_input_updates(
                                        &*screen_handler,
                                        &mut updates,
                                    );
                                }

                                source_stack.set_count(remaining_count);
                                if source.container_name.container_name
                                    == ContainerName::CreatedOutput
                                    && let Some(ref mut stack) = created_item
                                {
                                    stack.decrement(count);
                                    if stack.is_empty() {
                                        created_item = None;
                                    }
                                }
                                let source_stack = if source_stack.is_empty() {
                                    ItemStack::EMPTY.clone()
                                } else {
                                    source_stack
                                };

                                update_slot_stack(
                                    player,
                                    &mut *screen_handler,
                                    &source,
                                    source_stack.clone(),
                                );
                                update_slot_stack(
                                    player,
                                    &mut *screen_handler,
                                    &destination,
                                    dest_stack.clone(),
                                );

                                record_update(
                                    &mut updates,
                                    source.container_name.clone(),
                                    source.slot_id,
                                    &source_stack,
                                );
                                record_update(
                                    &mut updates,
                                    destination.container_name.clone(),
                                    destination.slot_id,
                                    &dest_stack,
                                );
                            }
                        }
                        ItemStackRequestAction::Swap { slot1, slot2 } => {
                            if get_output_screen_slot(&*screen_handler, &slot1).is_some()
                                || get_output_screen_slot(&*screen_handler, &slot2).is_some()
                            {
                                result = 1;
                                break;
                            }

                            let stack1 =
                                get_slot_stack(&*screen_handler, &slot1, created_item.as_ref());
                            let stack2 =
                                get_slot_stack(&*screen_handler, &slot2, created_item.as_ref());
                            if !request_slot_accepts(&*screen_handler, &slot1, &stack2)
                                || !request_slot_accepts(&*screen_handler, &slot2, &stack1)
                            {
                                result = 1;
                                break;
                            }

                            update_slot_stack(player, &mut *screen_handler, &slot1, stack2.clone());
                            update_slot_stack(player, &mut *screen_handler, &slot2, stack1.clone());

                            record_update(
                                &mut updates,
                                slot1.container_name.clone(),
                                slot1.slot_id,
                                &stack2,
                            );
                            record_update(
                                &mut updates,
                                slot2.container_name.clone(),
                                slot2.slot_id,
                                &stack1,
                            );
                        }
                        ItemStackRequestAction::Drop {
                            count,
                            source,
                            randomly: _,
                        } => {
                            let mut source_stack =
                                get_slot_stack(&*screen_handler, &source, created_item.as_ref());
                            if source_stack.is_empty()
                                || takes_unpaid_result(
                                    &*screen_handler,
                                    &source,
                                    crafting_inputs_consumed,
                                    created_item.as_ref(),
                                    &priced_inputs,
                                )
                            {
                                result = 1;
                                break;
                            }
                            if merchant_result(&*screen_handler, &source) {
                                if count != source_stack.item_count
                                    || player.is_spectator()
                                    || !player.can_use_screen(&*screen_handler)
                                {
                                    result = 1;
                                    break;
                                }
                                let Some(drop_result) =
                                    crate::entity::player::MerchantDrop::capture(
                                        player,
                                        &current_screen_handler,
                                        &*screen_handler,
                                    )
                                else {
                                    result = 1;
                                    break;
                                };
                                drop(screen_handler);
                                let paid = drop_result.drop_result(player);
                                current = Arc::ptr_eq(
                                    &current_screen_handler,
                                    &player
                                        .current_screen_handler
                                        .lock()
                                        .unwrap_or_else(std::sync::PoisonError::into_inner),
                                );
                                screen_handler = current_screen_handler
                                    .lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                                if !current || !paid {
                                    result = 1;
                                    break;
                                }
                                let Some(handler) = screen_handler
                                    .as_any()
                                    .downcast_ref::<MerchantScreenHandler>()
                                else {
                                    result = 1;
                                    break;
                                };
                                record_merchant_updates(handler, &mut updates, Some(&source));
                                continue;
                            }
                            if let Some(out_slot) =
                                get_output_screen_slot(&*screen_handler, &source)
                                && !crafting_inputs_consumed
                            {
                                let slot = screen_handler.get_behaviour().slots[out_slot].clone();
                                if !slot.can_take_items(player.as_ref()) {
                                    result = 1;
                                    break;
                                }
                                slot.on_take_item(
                                    player.as_ref(),
                                    &source_stack
                                        .copy_with_count(count.min(source_stack.item_count)),
                                );
                                priced_inputs = result_inputs(&*screen_handler);
                                record_specialized_container_input_updates(
                                    &*screen_handler,
                                    &mut updates,
                                );
                            }
                            let count = count.min(source_stack.item_count);
                            if count > 0 {
                                let dropped_stack = source_stack.copy_with_count(count);
                                player.drop_item(dropped_stack);

                                source_stack.decrement(count);
                                if source.container_name.container_name
                                    == ContainerName::CreatedOutput
                                    && let Some(ref mut stack) = created_item
                                {
                                    stack.decrement(count);
                                    if stack.is_empty() {
                                        created_item = None;
                                    }
                                }
                                let source_stack = if source_stack.is_empty() {
                                    ItemStack::EMPTY.clone()
                                } else {
                                    source_stack
                                };

                                update_slot_stack(
                                    player,
                                    &mut *screen_handler,
                                    &source,
                                    source_stack.clone(),
                                );

                                record_update(
                                    &mut updates,
                                    source.container_name.clone(),
                                    source.slot_id,
                                    &source_stack,
                                );
                            }
                        }
                        ItemStackRequestAction::Destroy { count, source }
                        | ItemStackRequestAction::Consume { count, source } => {
                            if screen_handler.window_type()
                                == Some(sculith_data::screen::WindowType::Merchant)
                                && matches!(
                                    source.container_name.container_name,
                                    ContainerName::TradeIngredient1
                                        | ContainerName::TradeIngredient2
                                        | ContainerName::Trade2Ingredient1
                                        | ContainerName::Trade2Ingredient2
                                )
                            {
                                // MerchantScreenHandler consumes both payment slots atomically when
                                // Bedrock subsequently takes the CreatedOutput result.
                                continue;
                            }
                            // The craft action already charged these inputs.
                            if crafting_inputs_consumed
                                && matches!(
                                    source.container_name.container_name,
                                    ContainerName::CraftingInput | ContainerName::StonecutterInput
                                )
                            {
                                let source_stack = get_slot_stack(
                                    &*screen_handler,
                                    &source,
                                    created_item.as_ref(),
                                );
                                record_update(
                                    &mut updates,
                                    source.container_name.clone(),
                                    source.slot_id,
                                    &source_stack,
                                );
                                continue;
                            }

                            let mut source_stack =
                                get_slot_stack(&*screen_handler, &source, created_item.as_ref());
                            if source_stack.is_empty() {
                                result = 1;
                                break;
                            }
                            let count = count.min(source_stack.item_count);
                            if count > 0 {
                                source_stack.decrement(count);
                                let source_stack = if source_stack.is_empty() {
                                    ItemStack::EMPTY.clone()
                                } else {
                                    source_stack
                                };

                                update_slot_stack(
                                    player,
                                    &mut *screen_handler,
                                    &source,
                                    source_stack.clone(),
                                );

                                record_update(
                                    &mut updates,
                                    source.container_name.clone(),
                                    source.slot_id,
                                    &source_stack,
                                );
                            }
                        }
                        ItemStackRequestAction::CraftRecipe {
                            recipe_id,
                            repetitions,
                        }
                        | ItemStackRequestAction::CraftRecipeAuto {
                            recipe_id,
                            repetitions,
                        } => {
                            if screen_handler.window_type()
                                == Some(sculith_data::screen::WindowType::Merchant)
                            {
                                let Some(handler) = screen_handler
                                    .as_any_mut()
                                    .downcast_mut::<MerchantScreenHandler>()
                                else {
                                    result = 1;
                                    break;
                                };
                                let trade = recipe_id.0.saturating_sub(1) as usize;
                                if trade >= handler.offers.len() {
                                    result = 1;
                                    break;
                                }
                                handler.set_selected_offer(trade);
                                record_merchant_updates(handler, &mut updates, None);
                                continue;
                            }

                            if screen_handler.window_type()
                                == Some(sculith_data::screen::WindowType::Stonecutter)
                            {
                                let Some(handler) = screen_handler
                                    .as_any_mut()
                                    .downcast_mut::<StonecutterScreenHandler>()
                                else {
                                    result = 1;
                                    break;
                                };
                                let input_stack = handler.input_inventory.get_stack(0);
                                if input_stack.is_empty() {
                                    result = 1;
                                    break;
                                }
                                let available = handler.get_available_recipes(&input_stack);
                                let server = player.world().server.upgrade();
                                let recipe_idx =
                                    crate::net::bedrock::recipe::stonecutter_output_for_recipe_id(
                                        server.as_deref().map(|s| s.recipe_manager.as_ref()),
                                        recipe_id.0,
                                        !self.uses_26_70_layout(),
                                    )
                                    .and_then(|(out_id, out_aux)| {
                                        available.iter().position(|r| {
                                            let item_id = r
                                                .result_id
                                                .strip_prefix("minecraft:")
                                                .unwrap_or(&r.result_id);
                                            sculith_data::item::Item::from_registry_key(item_id)
                                                .and_then(|item| {
                                                    sculith_data::item::JavaToBedrockItemMapping::from_java_item_id(
                                                        item.id,
                                                    )
                                                })
                                                .is_some_and(|m| {
                                                    m.bedrock_item.id == out_id
                                                        && m.bedrock_data == out_aux
                                                })
                                        })
                                    })
                                    .or_else(|| {
                                        ((recipe_id.0 as usize) < available.len())
                                            .then_some(recipe_id.0 as usize)
                                    });

                                let Some(idx) = recipe_idx else {
                                    result = 1;
                                    break;
                                };

                                handler.set_selected_recipe(idx as u8);
                                handler.update_output();

                                let output_slot = handler.get_behaviour().slots[1].clone();
                                let output_stack = output_slot.get_cloned_stack();
                                if output_stack.is_empty() {
                                    result = 1;
                                    break;
                                }

                                // Every repetition is paid with one input item.
                                let reps = repetitions.max(1);
                                let Some(total) = craft_count(&output_stack, reps)
                                    .filter(|_| reps <= input_stack.item_count)
                                else {
                                    result = 1;
                                    break;
                                };
                                created_item = Some(output_stack.copy_with_count(total));

                                for _ in 0..reps {
                                    output_slot.on_take_item(player.as_ref(), &output_stack);
                                }
                                crafting_inputs_consumed = true;

                                record_specialized_container_input_updates(
                                    &*screen_handler,
                                    &mut updates,
                                );
                                record_preview_update(
                                    &mut updates,
                                    ContainerName::StonecutterResultPreview,
                                    1,
                                    &output_stack,
                                );
                                continue;
                            }

                            if screen_handler.window_type()
                                == Some(sculith_data::screen::WindowType::Enchantment)
                            {
                                let button_id = if recipe_id.0 < 3 {
                                    recipe_id.0 as i32
                                } else {
                                    recipe_id.0.saturating_sub(1) as i32
                                };
                                if (0..3).contains(&button_id)
                                    && screen_handler.on_button_click(player.as_ref(), button_id)
                                {
                                    let enchanted_item =
                                        screen_handler.get_behaviour().slots[0].get_cloned_stack();
                                    let lapis_item =
                                        screen_handler.get_behaviour().slots[1].get_cloned_stack();
                                    record_update(
                                        &mut updates,
                                        FullContainerName {
                                            container_name: ContainerName::EnchantingInput,
                                            dynamic_id: None,
                                        },
                                        0,
                                        &enchanted_item,
                                    );
                                    record_update(
                                        &mut updates,
                                        FullContainerName {
                                            container_name: ContainerName::EnchantingMaterial,
                                            dynamic_id: None,
                                        },
                                        1,
                                        &lapis_item,
                                    );
                                } else {
                                    result = 1;
                                    break;
                                }
                                continue;
                            }

                            let Some((grid_size, bedrock_grid_start)) =
                                super::player_inventory::craft_grid_slots(&*screen_handler)
                            else {
                                result = 1;
                                break;
                            };
                            screen_handler.update_to_client();
                            let output_slot = screen_handler.get_behaviour().slots[0].clone();
                            let output_stack = output_slot.get_cloned_stack();
                            // Recipes returning containers bypass the staged inventory plan.
                            if recipe_id.0 >= recipe::FIRST_DYNAMIC {
                                let Some(server) = player.world().server.upgrade() else {
                                    result = 1;
                                    break;
                                };
                                let inputs: Vec<_> = screen_handler.get_behaviour().slots
                                    [1..=grid_size]
                                    .iter()
                                    .map(|slot| slot.get_cloned_stack())
                                    .collect();
                                if !recipe::matches_dynamic_grid(
                                    &server.recipe_manager,
                                    recipe_id.0,
                                    !self.uses_26_70_layout(),
                                    &inputs,
                                    &output_stack,
                                    1,
                                ) {
                                    result = 1;
                                    break;
                                }
                            }
                            let Some(total) = craft_count(&output_stack, repetitions)
                                .filter(|_| repetitions <= output_slot.get_max_item_count())
                            else {
                                result = 1;
                                break;
                            };
                            created_item = Some(output_stack.copy_with_count(total));
                            for _ in 0..repetitions {
                                output_slot.on_take_item(player.as_ref(), &output_stack);
                            }
                            crafting_inputs_consumed = true;
                            for i in 0..grid_size {
                                let stack =
                                    screen_handler.get_behaviour().slots[1 + i].get_cloned_stack();
                                record_update(
                                    &mut updates,
                                    FullContainerName {
                                        container_name: ContainerName::CraftingInput,
                                        dynamic_id: None,
                                    },
                                    (bedrock_grid_start + i) as u8,
                                    &stack,
                                );
                            }
                        }
                        ItemStackRequestAction::MineBlock {
                            hotbar_slot,
                            predicted_durability: _,
                            stack_id: _,
                        } => {
                            if (0..9).contains(&hotbar_slot.0)
                                && let Some(screen_slot) = map_bedrock_container_slot(
                                    &*screen_handler,
                                    ContainerName::HotBar,
                                    hotbar_slot.0 as u8,
                                )
                            {
                                let current_stack = screen_handler.get_behaviour().slots
                                    [screen_slot]
                                    .get_cloned_stack();
                                record_update(
                                    &mut updates,
                                    FullContainerName {
                                        container_name: ContainerName::HotBar,
                                        dynamic_id: None,
                                    },
                                    hotbar_slot.0 as u8,
                                    &current_stack,
                                );
                            }
                        }
                        ItemStackRequestAction::Optional {
                            recipe_id: _,
                            filter_string_index,
                        } => {
                            if screen_handler.window_type()
                                == Some(sculith_data::screen::WindowType::Anvil)
                                && let Some(anvil) = screen_handler
                                    .as_any_mut()
                                    .downcast_mut::<AnvilScreenHandler>()
                            {
                                let name = if filter_string_index >= 0
                                    && (filter_string_index as usize) < request.filter_strings.len()
                                {
                                    &request.filter_strings[filter_string_index as usize]
                                } else if let Some(first) = request.filter_strings.first() {
                                    first
                                } else {
                                    ""
                                };
                                anvil.set_item_name(name, player.has_infinite_materials());
                                let result_stack = anvil.inventory.get_stack(2);
                                priced_inputs = result_inputs(&*screen_handler);
                                record_preview_update(
                                    &mut updates,
                                    ContainerName::AnvilResultPreview,
                                    2,
                                    &result_stack,
                                );
                            }
                        }
                        ItemStackRequestAction::Grindstone {
                            recipe_id: _,
                            repair_cost: _,
                            repetitions: _,
                        } => {
                            if screen_handler.window_type()
                                == Some(sculith_data::screen::WindowType::Grindstone)
                                && let Some(grindstone) = screen_handler
                                    .as_any_mut()
                                    .downcast_mut::<GrindstoneScreenHandler>()
                            {
                                grindstone.create_result();
                                let result_stack = grindstone.inventory.get_stack(2);
                                priced_inputs = result_inputs(&*screen_handler);
                                record_preview_update(
                                    &mut updates,
                                    ContainerName::GrindstoneResultPreview,
                                    2,
                                    &result_stack,
                                );
                            }
                        }
                        ItemStackRequestAction::Loom {
                            pattern_id,
                            repetitions: _,
                        } => {
                            if screen_handler.window_type()
                                == Some(sculith_data::screen::WindowType::Loom)
                                && let Some(loom) = screen_handler
                                    .as_any_mut()
                                    .downcast_mut::<LoomScreenHandler>()
                            {
                                loom.select_pattern(&pattern_id);
                                let result_stack = loom.output_inventory.get_stack(0);
                                priced_inputs = result_inputs(&*screen_handler);
                                record_preview_update(
                                    &mut updates,
                                    ContainerName::LoomResultPreview,
                                    3,
                                    &result_stack,
                                );
                            }
                        }
                        ItemStackRequestAction::CraftResultsDeprecated { .. }
                        | ItemStackRequestAction::CraftReserved { .. }
                        | ItemStackRequestAction::Create { .. }
                        | ItemStackRequestAction::LabTableCombine
                        | ItemStackRequestAction::CraftNonImplemented => {
                            // Successful no-ops to prevent client-side transaction rollbacks
                        }
                    }
                }

                // A refused request may still have moved inputs before it stopped.
                refresh_specialized_screen_results(
                    player.as_ref(),
                    &mut *screen_handler,
                    &request.filter_strings,
                    &mut updates,
                );

                rejected |= result != 0;
                responses.push(build_stack_response(request.request_id, result, updates));
            }

            // Send updates to Java client
            if current && rejected {
                screen_handler.sync_state();
            } else if current {
                screen_handler.send_content_updates();
            }

            // Collect inventory updates if we modified player inventory
            let mut inventory_updated = false;
            for response in &responses {
                if response.result == 0 {
                    for info in &response.containers {
                        if info.full_container_name.container_name == ContainerName::Inventory
                            || info.full_container_name.container_name
                                == ContainerName::CombinedHotBarAndInventory
                            || info.full_container_name.container_name == ContainerName::HotBar
                        {
                            inventory_updated = true;
                        }
                    }
                }
            }

            let rewards = TradeRewards::take_from(&mut *screen_handler);
            (responses, inventory_updated, rejected, rewards)
        };

        // Send Bedrock specific responses and updates
        self.try_enqueue_client_packet(&CItemStackResponse { responses });

        if rejected {
            // Actions before the refused one stay applied, while the client rolls all of
            // them back. Show it the real slots again.
            self.resend_player_inventory(player);
        } else if inventory_updated {
            player.update_bedrock_shield_sneaking();
            let slots = player
                .inventory()
                .main_inventory
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .iter()
                .map(|stack| self.inventory_stack(stack))
                .collect();
            self.try_enqueue_client_packet(&CInventoryContent {
                container_id: VarUInt(0),
                slots,
                full_container_name: FullContainerName {
                    container_name: ContainerName::Inventory,
                    dynamic_id: None,
                },
                storage_item: NetworkItemStackDescriptor::default(),
            });
        }
        rewards.grant();
    }
}

pub(super) fn build_stack_response(
    request_id: VarInt,
    result: u8,
    updates: Vec<SlotUpdate>,
) -> ItemStackResponseInfo {
    let mut container_infos = Vec::new();
    if result == 0 {
        for update in updates {
            let container_info =
                container_infos
                    .iter_mut()
                    .find(|info: &&mut ItemStackResponseContainerInfo| {
                        info.full_container_name == update.container_name
                    });
            let slot_info = ItemStackResponseSlotInfo {
                requested_slot: update.slot_id,
                slot: update.slot_id,
                amount: update.count,
                item_stack_net_id: update.stack_id,
                custom_name: update.custom_name,
                filtered_custom_name: String::new(),
                durability_correction: VarInt(0),
            };
            if let Some(info) = container_info {
                info.slots.push(slot_info);
            } else {
                container_infos.push(ItemStackResponseContainerInfo {
                    full_container_name: update.container_name,
                    slots: vec![slot_info],
                });
            }
        }
    }
    ItemStackResponseInfo {
        result,
        client_request_id: request_id,
        containers: container_infos,
    }
}

pub(crate) const BEACON_PAYMENT_SLOT: u8 = 27;

fn beacon_payment_response(
    player: &Arc<Player>,
    storage: &StorageContext,
    request: &ItemStackRequest,
) -> Option<ItemStackResponseInfo> {
    use sculith_protocol::bedrock::server::item_stack_request::ItemStackRequestAction as Action;

    let [
        Action::BeaconPayment {
            primary_effect_id,
            secondary_effect_id,
        },
        rest @ ..,
    ] = request.actions.as_slice()
    else {
        return None;
    };
    let reject = || Some(build_stack_response(request.request_id, 1, Vec::new()));
    let screen = player
        .current_screen_handler
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    if !storage.matches(&screen, &player.world(), player.open_container_pos.load()) {
        return reject();
    }
    let mut handler = screen
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let menu = handler.as_any_mut().downcast_mut::<BeaconScreenHandler>()?;

    // The client normally follows BeaconPayment with Destroy. Validate that pair
    // before charging the menu, and never rely on a second client action to pay.
    let valid_tail = match rest {
        [] => true,
        [Action::Destroy { count: 1, source }] => {
            source.container_name.container_name == ContainerName::BeaconPayment
                && source.container_name.dynamic_id.is_none()
                && source.slot_id == BEACON_PAYMENT_SLOT
                && (source.stack_id <= 0
                    || source.stack_id == menu.get_behaviour().slots[0].get_stack().uid.get())
        }
        _ => false,
    };
    let primary = primary_effect_id.0;
    let secondary = secondary_effect_id.0;
    if !valid_tail
        || primary <= 0
        || secondary < 0
        || !BeaconBlockEntity::confirm_effects(
            player,
            menu,
            Some(primary - 1),
            (secondary > 0).then_some(secondary - 1),
        )
    {
        return reject();
    }
    menu.sync_state();
    let mut updates = Vec::new();
    record_update(
        &mut updates,
        FullContainerName {
            container_name: ContainerName::BeaconPayment,
            dynamic_id: None,
        },
        BEACON_PAYMENT_SLOT,
        ItemStack::EMPTY,
    );
    Some(build_stack_response(request.request_id, 0, updates))
}

/// Whether `action` touches a slot that does not resolve on the open screen.
/// Such requests are rejected whole, before any stack changes.
fn touches_unroutable_slot(
    screen_handler: &dyn ScreenHandler,
    action: &sculith_protocol::bedrock::server::item_stack_request::ItemStackRequestAction,
) -> bool {
    use sculith_protocol::bedrock::server::item_stack_request::ItemStackRequestAction as A;
    let slots = match action {
        A::Destroy { source, .. } | A::Consume { source, .. }
            if merchant_result(screen_handler, source) =>
        {
            return true;
        }
        A::Take {
            source,
            destination,
            ..
        }
        | A::Place {
            source,
            destination,
            ..
        } => [Some(source), Some(destination)],
        A::Swap { slot1, slot2 } => [Some(slot1), Some(slot2)],
        A::Drop { source, .. } | A::Destroy { source, .. } | A::Consume { source, .. } => {
            [Some(source), None]
        }
        _ => [None, None],
    };
    slots.into_iter().flatten().any(|slot| {
        let name = slot.container_name.container_name;
        // These two are not backed by a screen slot in every menu.
        !matches!(name, ContainerName::Cursor | ContainerName::CreatedOutput)
            && map_bedrock_container_slot(screen_handler, name, slot.slot_id).is_none()
    })
}

#[allow(clippy::too_many_lines)]
pub(crate) fn map_bedrock_container_slot(
    screen_handler: &dyn ScreenHandler,
    container_name: ContainerName,
    slot_id: u8,
) -> Option<usize> {
    let mount_equip_slot = screen_handler
        .as_any()
        .downcast_ref::<MountScreenHandler>()
        .and_then(|mount| mount.bedrock_equip_slot);
    let is_player_screen = screen_handler.window_type().is_none() && mount_equip_slot.is_none();
    let slot_count = screen_handler.get_behaviour().slots.len();
    let container_slots = slot_count.saturating_sub(PlayerInventory::MAIN_SIZE);

    if let Some(equip_slot) = mount_equip_slot {
        match container_name {
            ContainerName::HorseEquip => return Some(equip_slot),
            ContainerName::LevelEntity => {
                let slot = slot_id as usize + 1;
                return (slot >= MountScreenHandler::SLOT_INVENTORY_START
                    && slot < container_slots)
                    .then_some(slot);
            }
            _ => {}
        }
    }

    // Slot IDs come straight from the client, and callers index the screen with the result.
    match container_name {
        ContainerName::HotBar if slot_id >= 9 => None,
        ContainerName::HotBar
        | ContainerName::Inventory
        | ContainerName::CombinedHotBarAndInventory
            if slot_count < PlayerInventory::MAIN_SIZE =>
        {
            None
        }
        ContainerName::HotBar => {
            if is_player_screen {
                Some(36 + slot_id as usize)
            } else {
                Some(container_slots + 27 + slot_id as usize)
            }
        }
        ContainerName::Inventory | ContainerName::CombinedHotBarAndInventory => {
            if slot_id < 9 {
                if is_player_screen {
                    Some(36 + slot_id as usize)
                } else {
                    Some(container_slots + 27 + slot_id as usize)
                }
            } else if slot_id < 36 {
                if is_player_screen {
                    Some(slot_id as usize)
                } else {
                    Some(container_slots + (slot_id - 9) as usize)
                }
            } else {
                None
            }
        }
        // Armor and offhand live only on the player's own screen.
        ContainerName::Armor => (is_player_screen && slot_id < 4).then(|| 5 + slot_id as usize),
        ContainerName::Offhand => {
            (is_player_screen && u32::from(slot_id) <= super::OFF_HAND_BEDROCK_SLOT).then_some(45)
        }
        ContainerName::Cursor => None,
        ContainerName::CraftingInput => {
            if is_player_screen {
                if slot_id < 4 {
                    Some(1 + slot_id as usize)
                } else if (28..32).contains(&slot_id) {
                    Some(1 + (slot_id - 28) as usize)
                } else {
                    None
                }
            } else if screen_handler.window_type()
                == Some(sculith_data::screen::WindowType::Crafting)
            {
                if slot_id < 9 {
                    Some(1 + slot_id as usize)
                } else if (32..41).contains(&slot_id) {
                    Some(1 + (slot_id - 32) as usize)
                } else {
                    None
                }
            } else {
                None
            }
        }
        ContainerName::CraftingOutputPreview | ContainerName::CreatedOutput => {
            result_slot(screen_handler)
        }
        ContainerName::AnvilInput => matches!(
            screen_handler.window_type(),
            Some(sculith_data::screen::WindowType::Anvil)
        )
        .then_some(0),
        ContainerName::AnvilMaterial => matches!(
            screen_handler.window_type(),
            Some(sculith_data::screen::WindowType::Anvil)
        )
        .then_some(1),
        ContainerName::AnvilResultPreview => matches!(
            screen_handler.window_type(),
            Some(sculith_data::screen::WindowType::Anvil)
        )
        .then_some(2),
        ContainerName::BeaconPayment => (screen_handler.window_type() == Some(WindowType::Beacon)
            && slot_id == BEACON_PAYMENT_SLOT)
            .then_some(0),
        ContainerName::BrewingStandResult => (matches!(
            screen_handler.window_type(),
            Some(sculith_data::screen::WindowType::BrewingStand)
        ) && slot_id < 3)
            .then_some(slot_id as usize),
        ContainerName::BrewingStandInput => matches!(
            screen_handler.window_type(),
            Some(sculith_data::screen::WindowType::BrewingStand)
        )
        .then_some(3),
        ContainerName::BrewingStandFuel => matches!(
            screen_handler.window_type(),
            Some(sculith_data::screen::WindowType::BrewingStand)
        )
        .then_some(4),
        ContainerName::FurnaceIngredient
        | ContainerName::BlastFurnaceIngredient
        | ContainerName::SmokerIngredient => matches!(
            screen_handler.window_type(),
            Some(
                sculith_data::screen::WindowType::Furnace
                    | sculith_data::screen::WindowType::BlastFurnace
                    | sculith_data::screen::WindowType::Smoker
            )
        )
        .then_some(0),
        ContainerName::FurnaceFuel => matches!(
            screen_handler.window_type(),
            Some(
                sculith_data::screen::WindowType::Furnace
                    | sculith_data::screen::WindowType::BlastFurnace
                    | sculith_data::screen::WindowType::Smoker
            )
        )
        .then_some(1),
        ContainerName::FurnaceResult => matches!(
            screen_handler.window_type(),
            Some(
                sculith_data::screen::WindowType::Furnace
                    | sculith_data::screen::WindowType::BlastFurnace
                    | sculith_data::screen::WindowType::Smoker
            )
        )
        .then_some(2),
        ContainerName::EnchantingInput => matches!(
            screen_handler.window_type(),
            Some(sculith_data::screen::WindowType::Enchantment)
        )
        .then_some(0),
        ContainerName::EnchantingMaterial => matches!(
            screen_handler.window_type(),
            Some(sculith_data::screen::WindowType::Enchantment)
        )
        .then_some(1),
        ContainerName::GrindstoneInput => matches!(
            screen_handler.window_type(),
            Some(sculith_data::screen::WindowType::Grindstone)
        )
        .then_some(0),
        ContainerName::GrindstoneAdditional => matches!(
            screen_handler.window_type(),
            Some(sculith_data::screen::WindowType::Grindstone)
        )
        .then_some(1),
        ContainerName::GrindstoneResultPreview => matches!(
            screen_handler.window_type(),
            Some(sculith_data::screen::WindowType::Grindstone)
        )
        .then_some(2),
        ContainerName::LoomInput => matches!(
            screen_handler.window_type(),
            Some(sculith_data::screen::WindowType::Loom)
        )
        .then_some(0),
        ContainerName::LoomDye => matches!(
            screen_handler.window_type(),
            Some(sculith_data::screen::WindowType::Loom)
        )
        .then_some(1),
        ContainerName::LoomMaterial => matches!(
            screen_handler.window_type(),
            Some(sculith_data::screen::WindowType::Loom)
        )
        .then_some(2),
        ContainerName::LoomResultPreview => matches!(
            screen_handler.window_type(),
            Some(sculith_data::screen::WindowType::Loom)
        )
        .then_some(3),
        ContainerName::StonecutterInput => matches!(
            screen_handler.window_type(),
            Some(sculith_data::screen::WindowType::Stonecutter)
        )
        .then_some(0),
        ContainerName::StonecutterResultPreview => matches!(
            screen_handler.window_type(),
            Some(sculith_data::screen::WindowType::Stonecutter)
        )
        .then_some(1),
        ContainerName::CartographyInput => matches!(
            screen_handler.window_type(),
            Some(sculith_data::screen::WindowType::CartographyTable)
        )
        .then_some(0),
        ContainerName::CartographyAdditional => matches!(
            screen_handler.window_type(),
            Some(sculith_data::screen::WindowType::CartographyTable)
        )
        .then_some(1),
        ContainerName::CartographyResultPreview => matches!(
            screen_handler.window_type(),
            Some(sculith_data::screen::WindowType::CartographyTable)
        )
        .then_some(2),
        ContainerName::SmithingTableTemplate => matches!(
            screen_handler.window_type(),
            Some(sculith_data::screen::WindowType::Smithing)
        )
        .then_some(0),
        ContainerName::SmithingTableInput => matches!(
            screen_handler.window_type(),
            Some(sculith_data::screen::WindowType::Smithing)
        )
        .then_some(1),
        ContainerName::SmithingTableMaterial => matches!(
            screen_handler.window_type(),
            Some(sculith_data::screen::WindowType::Smithing)
        )
        .then_some(2),
        ContainerName::SmithingTableResultPreview => matches!(
            screen_handler.window_type(),
            Some(sculith_data::screen::WindowType::Smithing)
        )
        .then_some(3),
        ContainerName::TradeIngredient1 | ContainerName::Trade2Ingredient1 => matches!(
            screen_handler.window_type(),
            Some(sculith_data::screen::WindowType::Merchant)
        )
        .then_some(0),
        ContainerName::TradeIngredient2 | ContainerName::Trade2Ingredient2 => matches!(
            screen_handler.window_type(),
            Some(sculith_data::screen::WindowType::Merchant)
        )
        .then_some(1),
        ContainerName::TradeResultPreview | ContainerName::Trade2ResultPreview => matches!(
            screen_handler.window_type(),
            Some(sculith_data::screen::WindowType::Merchant)
        )
        .then_some(2),
        _ => ((slot_id as usize) < container_slots).then_some(slot_id as usize),
    }
    .filter(|&slot| slot < slot_count)
}

/// Whether both addresses resolve to the same stack, even through different container names.
fn same_request_slot(
    screen_handler: &dyn ScreenHandler,
    a: &ItemStackRequestSlotInfo,
    b: &ItemStackRequestSlotInfo,
) -> bool {
    let (a_name, b_name) = (
        a.container_name.container_name,
        b.container_name.container_name,
    );
    if a_name == ContainerName::Cursor || b_name == ContainerName::Cursor {
        return a_name == b_name;
    }
    let slot = map_bedrock_container_slot(screen_handler, a_name, a.slot_id);
    slot.is_some() && slot == map_bedrock_container_slot(screen_handler, b_name, b.slot_id)
}

/// Whether the addressed slot can hold `stack` as its whole content.
fn request_slot_accepts(
    screen_handler: &dyn ScreenHandler,
    info: &ItemStackRequestSlotInfo,
    stack: &ItemStack,
) -> bool {
    let name = info.container_name.container_name;
    if name == ContainerName::Cursor {
        return stack_fits(None, stack);
    }
    map_bedrock_container_slot(screen_handler, name, info.slot_id)
        .and_then(|index| screen_handler.get_behaviour().slots.get(index))
        .is_some_and(|slot| stack_fits(Some(slot.as_ref()), stack))
}

/// Whether the address is an input that taking this menu's result consumes.
fn is_result_payment_slot(
    screen_handler: &dyn ScreenHandler,
    info: &ItemStackRequestSlotInfo,
) -> bool {
    let inputs = match screen_handler.window_type() {
        // The furnace and brewing stand have already charged their inputs over time.
        Some(
            WindowType::Furnace
            | WindowType::BlastFurnace
            | WindowType::Smoker
            | WindowType::BrewingStand,
        ) => return false,
        Some(_) => screen_handler
            .get_behaviour()
            .slots
            .len()
            .saturating_sub(PlayerInventory::MAIN_SIZE),
        // The player's own screen has its craft result and grid ahead of armor and storage.
        None => 5,
    };
    map_bedrock_container_slot(
        screen_handler,
        info.container_name.container_name,
        info.slot_id,
    )
    .is_some_and(|slot| slot < inputs)
}

/// The inputs of a menu which keeps its computed result in a slot of its own.
fn result_inputs(screen_handler: &dyn ScreenHandler) -> Vec<ItemStack> {
    let slots = &screen_handler.get_behaviour().slots;
    match screen_handler.window_type() {
        Some(
            WindowType::Anvil
            | WindowType::Grindstone
            | WindowType::Stonecutter
            | WindowType::Loom
            | WindowType::CartographyTable
            | WindowType::Smithing,
        ) => slots
            .iter()
            .take(result_slot(screen_handler).unwrap_or(0))
            .map(|slot| slot.get_cloned_stack())
            .collect(),
        _ => Vec::new(),
    }
}

/// Whether the source is a result that nobody would pay for.
///
/// A craft action pays for `created_item` alone, while the menu may already preview the next
/// result. Without one, taking the result charges the menu's inputs, so these have to be the
/// `priced` ones it was computed from.
fn takes_unpaid_result(
    screen_handler: &dyn ScreenHandler,
    source: &ItemStackRequestSlotInfo,
    crafting_inputs_consumed: bool,
    created_item: Option<&ItemStack>,
    priced: &[ItemStack],
) -> bool {
    if get_output_screen_slot(screen_handler, source).is_none() {
        return false;
    }
    if crafting_inputs_consumed {
        return source.container_name.container_name != ContainerName::CreatedOutput
            || created_item.is_none();
    }
    let inputs = result_inputs(screen_handler);
    inputs.len() != priced.len()
        || inputs.iter().zip(priced).any(|(input, priced)| {
            input.item_count != priced.item_count
                || !(input.is_empty() || input.are_items_and_components_equal(priced))
        })
}

pub(crate) struct SlotUpdate {
    pub(crate) container_name: FullContainerName,
    pub(crate) slot_id: u8,
    pub(crate) count: u8,
    pub(crate) stack_id: VarInt,
    custom_name: String,
}

pub(crate) fn record_update(
    updates: &mut Vec<SlotUpdate>,
    container_name: FullContainerName,
    slot_id: u8,
    stack: &ItemStack,
) {
    let count = stack.item_count;
    let custom_name = sculith_protocol::bedrock::network_item::stack_response_name(stack);
    let stack_id = if stack.is_empty() {
        VarInt(0)
    } else {
        VarInt(stack.uid.get())
    };
    if let Some(existing) = updates
        .iter_mut()
        .find(|u| u.container_name == container_name && u.slot_id == slot_id)
    {
        existing.count = count;
        existing.stack_id = stack_id;
        existing.custom_name = custom_name;
    } else {
        updates.push(SlotUpdate {
            container_name,
            slot_id,
            count,
            stack_id,
            custom_name,
        });
    }
}

fn get_slot_stack(
    screen_handler: &dyn ScreenHandler,
    slot_info: &sculith_protocol::bedrock::server::item_stack_request::ItemStackRequestSlotInfo,
    created_item: Option<&ItemStack>,
) -> ItemStack {
    if let (ContainerName::CreatedOutput, Some(stack)) =
        (slot_info.container_name.container_name, created_item)
    {
        return stack.clone();
    }
    if slot_info.container_name.container_name == ContainerName::Cursor {
        return screen_handler
            .get_behaviour()
            .cursor_stack
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
    }
    map_bedrock_container_slot(
        screen_handler,
        slot_info.container_name.container_name,
        slot_info.slot_id,
    )
    .map_or_else(
        || ItemStack::EMPTY.clone(),
        |screen_slot| screen_handler.get_behaviour().slots[screen_slot].get_cloned_stack(),
    )
}

#[allow(clippy::unreachable)]
fn update_slot_stack(
    player: &Player,
    screen_handler: &mut dyn ScreenHandler,
    slot_info: &sculith_protocol::bedrock::server::item_stack_request::ItemStackRequestSlotInfo,
    new_stack: ItemStack,
) {
    if slot_info.container_name.container_name == ContainerName::Cursor {
        let mut cursor_lock = screen_handler
            .get_behaviour()
            .cursor_stack
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *cursor_lock = new_stack;
        return;
    }
    if let Some(screen_slot) = map_bedrock_container_slot(
        screen_handler,
        slot_info.container_name.container_name,
        slot_info.slot_id,
    ) {
        let is_player_screen = screen_handler.window_type().is_none();
        if is_player_screen {
            let current_stack =
                screen_handler.get_behaviour().slots[screen_slot].get_cloned_stack();
            if !current_stack.are_items_and_components_equal(&new_stack) {
                player.sync_screen_slot_equipment(screen_slot, &new_stack);
            }
        }

        screen_handler.get_behaviour().slots[screen_slot].set_stack(new_stack.clone());
        screen_handler.set_received_stack(screen_slot, new_stack);
    }
}

/// The slot holding what this menu produces from its inputs.
fn result_slot(screen_handler: &dyn ScreenHandler) -> Option<usize> {
    let Some(window_type) = screen_handler.window_type() else {
        return (!screen_handler.as_any().is::<MountScreenHandler>()).then_some(0);
    };
    match window_type {
        WindowType::Crafting => Some(0),
        WindowType::Stonecutter => Some(1),
        WindowType::Anvil
        | WindowType::Furnace
        | WindowType::BlastFurnace
        | WindowType::Smoker
        | WindowType::Grindstone
        | WindowType::Merchant
        | WindowType::CartographyTable => Some(2),
        WindowType::Loom | WindowType::Smithing => Some(3),
        _ => None,
    }
}

/// Resolves an address to a slot whose items have to be paid for or accounted when taken.
///
/// This goes by the slot itself, because clients can reach it through any container name.
fn get_output_screen_slot(
    screen_handler: &dyn ScreenHandler,
    source: &ItemStackRequestSlotInfo,
) -> Option<usize> {
    let slot = map_bedrock_container_slot(
        screen_handler,
        source.container_name.container_name,
        source.slot_id,
    )?;
    if screen_handler.window_type() == Some(WindowType::BrewingStand) {
        return (slot < 3).then_some(slot);
    }
    (result_slot(screen_handler) == Some(slot)).then_some(slot)
}

// Merchant previews have several network names. Every route to the
// virtual result must settle the two payment slots through the same menu.
fn merchant_result(screen: &dyn ScreenHandler, source: &ItemStackRequestSlotInfo) -> bool {
    screen.window_type() == Some(WindowType::Merchant)
        && map_bedrock_container_slot(screen, source.container_name.container_name, source.slot_id)
            == Some(2)
}

// A trade consumes both payment stacks at once. Plan delivery of the entire
// result before committing payment, stock, reputation or experience.
fn merchant_destination(
    handler: &MerchantScreenHandler,
    destination: &ItemStackRequestSlotInfo,
    result: &ItemStack,
    count: u8,
) -> Option<ItemStack> {
    if count == 0 || count != result.item_count {
        return None;
    }
    let container = destination.container_name.container_name;
    let limit = if container == ContainerName::Cursor {
        result.get_max_stack_size()
    } else {
        let index = map_bedrock_container_slot(handler, container, destination.slot_id)?;
        // The destination must not restore a payment consumed by this sale.
        if index < handler.get_behaviour().container_slots {
            return None;
        }
        let slot = handler.get_behaviour().slots.get(index)?;
        if !slot.can_insert(result) {
            return None;
        }
        slot.get_max_item_count_for_stack(result)
    };
    let mut existing = get_slot_stack(handler, destination, None);
    if existing.is_empty() {
        return (count <= limit).then(|| result.copy_with_count(count));
    }
    if !existing.are_items_and_components_equal(result) {
        return None;
    }
    let total = existing.item_count.checked_add(count)?;
    if total > limit {
        return None;
    }
    existing.set_count(total);
    Some(existing)
}

fn record_merchant_updates(
    handler: &MerchantScreenHandler,
    updates: &mut Vec<SlotUpdate>,
    source: Option<&ItemStackRequestSlotInfo>,
) {
    record_specialized_container_input_updates(handler, updates);
    // The previous result was taken, but the remaining payment may already
    // have produced a new preview. Both the UI and its source alias see it.
    let result = handler.inventory.get_stack(2);
    let preview = FullContainerName {
        container_name: ContainerName::Trade2ResultPreview,
        dynamic_id: None,
    };
    if let Some(source) = source
        && (source.container_name != preview || source.slot_id != 50)
    {
        record_update(
            updates,
            source.container_name.clone(),
            source.slot_id,
            &result,
        );
    }
    record_update(updates, preview, 50, &result);
}

fn record_preview_update(
    updates: &mut Vec<SlotUpdate>,
    container_name: ContainerName,
    screen_slot: u8,
    stack: &ItemStack,
) {
    for slot_id in [0, screen_slot, 50] {
        record_update(
            updates,
            FullContainerName {
                container_name,
                dynamic_id: None,
            },
            slot_id,
            stack,
        );
    }
}

#[allow(clippy::too_many_lines)]
fn record_specialized_container_input_updates(
    screen_handler: &dyn ScreenHandler,
    updates: &mut Vec<SlotUpdate>,
) {
    let Some(window_type) = screen_handler.window_type() else {
        return;
    };
    match window_type {
        WindowType::Anvil => {
            let slot0 = screen_handler.get_behaviour().slots[0].get_cloned_stack();
            let slot1 = screen_handler.get_behaviour().slots[1].get_cloned_stack();
            for slot_id in [0, 1] {
                record_update(
                    updates,
                    FullContainerName {
                        container_name: ContainerName::AnvilInput,
                        dynamic_id: None,
                    },
                    slot_id,
                    &slot0,
                );
                record_update(
                    updates,
                    FullContainerName {
                        container_name: ContainerName::AnvilMaterial,
                        dynamic_id: None,
                    },
                    slot_id,
                    &slot1,
                );
            }
        }
        WindowType::Grindstone => {
            let slot0 = screen_handler.get_behaviour().slots[0].get_cloned_stack();
            let slot1 = screen_handler.get_behaviour().slots[1].get_cloned_stack();
            for slot_id in [0, 1] {
                record_update(
                    updates,
                    FullContainerName {
                        container_name: ContainerName::GrindstoneInput,
                        dynamic_id: None,
                    },
                    slot_id,
                    &slot0,
                );
                record_update(
                    updates,
                    FullContainerName {
                        container_name: ContainerName::GrindstoneAdditional,
                        dynamic_id: None,
                    },
                    slot_id,
                    &slot1,
                );
            }
        }
        WindowType::Stonecutter => {
            let slot0 = screen_handler.get_behaviour().slots[0].get_cloned_stack();
            record_update(
                updates,
                FullContainerName {
                    container_name: ContainerName::StonecutterInput,
                    dynamic_id: None,
                },
                0,
                &slot0,
            );
        }
        WindowType::Loom => {
            let slot0 = screen_handler.get_behaviour().slots[0].get_cloned_stack();
            let slot1 = screen_handler.get_behaviour().slots[1].get_cloned_stack();
            let slot2 = screen_handler.get_behaviour().slots[2].get_cloned_stack();
            for slot_id in [0, 1, 2] {
                record_update(
                    updates,
                    FullContainerName {
                        container_name: ContainerName::LoomInput,
                        dynamic_id: None,
                    },
                    slot_id,
                    &slot0,
                );
                record_update(
                    updates,
                    FullContainerName {
                        container_name: ContainerName::LoomDye,
                        dynamic_id: None,
                    },
                    slot_id,
                    &slot1,
                );
                record_update(
                    updates,
                    FullContainerName {
                        container_name: ContainerName::LoomMaterial,
                        dynamic_id: None,
                    },
                    slot_id,
                    &slot2,
                );
            }
        }
        WindowType::CartographyTable => {
            let slot0 = screen_handler.get_behaviour().slots[0].get_cloned_stack();
            let slot1 = screen_handler.get_behaviour().slots[1].get_cloned_stack();
            for slot_id in [0, 1] {
                record_update(
                    updates,
                    FullContainerName {
                        container_name: ContainerName::CartographyInput,
                        dynamic_id: None,
                    },
                    slot_id,
                    &slot0,
                );
                record_update(
                    updates,
                    FullContainerName {
                        container_name: ContainerName::CartographyAdditional,
                        dynamic_id: None,
                    },
                    slot_id,
                    &slot1,
                );
            }
        }
        WindowType::Merchant => {
            let slot0 = screen_handler.get_behaviour().slots[0].get_cloned_stack();
            let slot1 = screen_handler.get_behaviour().slots[1].get_cloned_stack();
            record_update(
                updates,
                FullContainerName {
                    container_name: ContainerName::Trade2Ingredient1,
                    dynamic_id: None,
                },
                4,
                &slot0,
            );
            record_update(
                updates,
                FullContainerName {
                    container_name: ContainerName::Trade2Ingredient2,
                    dynamic_id: None,
                },
                5,
                &slot1,
            );
        }
        _ => {}
    }
}

#[allow(clippy::too_many_lines)]
fn refresh_specialized_screen_results(
    player: &Player,
    screen_handler: &mut dyn ScreenHandler,
    filter_strings: &[String],
    updates: &mut Vec<SlotUpdate>,
) {
    let Some(window_type) = screen_handler.window_type() else {
        return;
    };
    match window_type {
        WindowType::Anvil => {
            if let Some(anvil) = screen_handler
                .as_any_mut()
                .downcast_mut::<AnvilScreenHandler>()
            {
                let has_infinite = player.has_infinite_materials();
                if let Some(name) = filter_strings.first() {
                    anvil.set_item_name(name, has_infinite);
                } else {
                    anvil.create_result(has_infinite);
                }
                let result_stack = anvil.inventory.get_stack(2);
                record_preview_update(updates, ContainerName::AnvilResultPreview, 2, &result_stack);
            }
        }
        WindowType::Grindstone => {
            if let Some(grindstone) = screen_handler
                .as_any_mut()
                .downcast_mut::<GrindstoneScreenHandler>()
            {
                grindstone.create_result();
                let result_stack = grindstone.inventory.get_stack(2);
                record_preview_update(
                    updates,
                    ContainerName::GrindstoneResultPreview,
                    2,
                    &result_stack,
                );
            }
        }
        WindowType::Stonecutter => {
            if let Some(stonecutter) = screen_handler
                .as_any_mut()
                .downcast_mut::<StonecutterScreenHandler>()
            {
                stonecutter.update_output();
                let result_stack = stonecutter.output_inventory.get_stack(0);
                record_preview_update(
                    updates,
                    ContainerName::StonecutterResultPreview,
                    1,
                    &result_stack,
                );
            }
        }
        WindowType::Loom => {
            if let Some(loom) = screen_handler
                .as_any_mut()
                .downcast_mut::<LoomScreenHandler>()
            {
                loom.slots_changed();
                let result_stack = loom.output_inventory.get_stack(0);
                record_preview_update(updates, ContainerName::LoomResultPreview, 3, &result_stack);
            }
        }
        WindowType::CartographyTable => {
            if let Some(cartography) = screen_handler
                .as_any_mut()
                .downcast_mut::<CartographyTableScreenHandler>()
            {
                cartography.slots_changed();
                let result_stack = cartography.output_inventory.get_stack(0);
                record_preview_update(
                    updates,
                    ContainerName::CartographyResultPreview,
                    2,
                    &result_stack,
                );
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sculith_data::item::Item;
    use sculith_inventory::{
        SimpleInventory, build_equipment_slots,
        crafting::crafting_screen_handler::CraftingTableScreenHandler,
        entity_equipment::EntityEquipment,
    };
    use std::sync::Mutex;

    #[test]
    fn response_keeps_only_the_final_stack_name_and_clears_consumed_slots() -> std::io::Result<()> {
        use sculith_protocol::serial::{PacketRead, PacketWrite};
        let container = FullContainerName {
            container_name: ContainerName::Inventory,
            dynamic_id: None,
        };
        let mut stack = ItemStack::new(1, &Item::DIAMOND);
        stack.set_custom_name("Original".to_owned());
        let mut updates = Vec::new();
        record_update(&mut updates, container.clone(), 3, &stack);
        stack.set_custom_name("축제 토큰".to_owned());
        record_update(&mut updates, container.clone(), 4, &stack);
        record_update(&mut updates, container.clone(), 3, &stack);
        stack.decrement(1);
        record_update(&mut updates, container, 4, &stack);
        let response = build_stack_response(VarInt(-4), 0, updates);
        let mut bytes = Vec::new();
        response.write(&mut bytes)?;
        let mut payload = bytes.as_slice();
        let received = ItemStackResponseInfo::read(&mut payload)?;
        assert!(payload.is_empty());
        assert_eq!(received.containers.len(), 1);
        let slots = &received.containers[0].slots;
        assert_eq!(slots.len(), 2);
        assert_eq!(slots[0].custom_name, "축제 토큰");
        assert_eq!(slots[0].item_stack_net_id.0, stack.uid.get());
        assert!(slots[1].custom_name.is_empty());
        assert_eq!(slots[1].item_stack_net_id.0, 0);
        Ok(())
    }

    #[tokio::test]
    async fn crafting_table_maps_bedrock_player_inventory_after_its_ten_slots() {
        let inventory = Arc::new(PlayerInventory::new(
            Arc::new(Mutex::new(EntityEquipment::new())),
            Arc::new(build_equipment_slots()),
        ));
        let handler = CraftingTableScreenHandler::new(1, &inventory, None);
        assert_eq!(
            super::super::player_inventory::craft_grid_slots(&handler),
            Some((9, 32))
        );

        assert_eq!(
            map_bedrock_container_slot(&handler, ContainerName::Inventory, 26),
            Some(27)
        );
        assert_eq!(
            map_bedrock_container_slot(&handler, ContainerName::HotBar, 0),
            Some(37)
        );
        assert_eq!(
            map_bedrock_container_slot(&handler, ContainerName::CraftingInput, 32),
            Some(1)
        );
        assert_eq!(
            map_bedrock_container_slot(&handler, ContainerName::CraftingInput, 40),
            Some(9)
        );
    }

    fn merchant_menu() -> MerchantScreenHandler {
        let inventory = Arc::new(PlayerInventory::new(
            Arc::new(Mutex::new(EntityEquipment::new())),
            Arc::new(build_equipment_slots()),
        ));
        MerchantScreenHandler::new(1, &inventory, Arc::new(SimpleInventory::new(3)), vec![])
    }

    #[test]
    fn merchant_delivery_requires_room_for_the_whole_result() -> std::io::Result<()> {
        use sculith_data::data_component_impl::MapIdImpl;
        let handler = merchant_menu();
        let mut map = ItemStack::new(1, &Item::BURIED_TRIAL_CHAMBERS_MAP);
        map.set_data_component(MapIdImpl { id: 12 });
        for container in [
            ContainerName::CombinedHotBarAndInventory,
            ContainerName::Cursor,
        ] {
            let mut existing = map.copy_with_count(63);
            let destination = ItemStackRequestSlotInfo {
                container_name: FullContainerName {
                    container_name: container,
                    dynamic_id: None,
                },
                slot_id: 0,
                stack_id: existing.uid.get(),
            };
            for count in [63, 64, u8::MAX] {
                existing.set_count(count);
                if container == ContainerName::Cursor {
                    *handler
                        .get_behaviour()
                        .cursor_stack
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) = existing.clone();
                } else {
                    handler.get_behaviour().slots[30].set_stack(existing.clone());
                }
                let planned = merchant_destination(&handler, &destination, &map, 1);
                if count == 63 {
                    let merged =
                        planned.ok_or_else(|| std::io::Error::other("last map did not fit"))?;
                    assert_eq!(merged.item_count, 64);
                    assert_eq!(merged.uid, existing.uid);
                    let pair = map.copy_with_count(2);
                    assert!(merchant_destination(&handler, &destination, &pair, 2).is_none());
                    assert!(merchant_destination(&handler, &destination, &pair, 1).is_none());
                    let mut different = map.clone();
                    different.set_data_component(MapIdImpl { id: 13 });
                    assert!(merchant_destination(&handler, &destination, &different, 1).is_none());
                } else {
                    assert!(planned.is_none());
                }
                assert!(get_slot_stack(&handler, &destination, None).are_equal(&existing));
            }
        }
        Ok(())
    }

    #[test]
    fn merchant_response_keeps_the_next_preview_until_payment_runs_out() -> std::io::Result<()> {
        let handler = merchant_menu();
        let map = ItemStack::new(1, &Item::FILLED_MAP);
        for name in [
            ContainerName::Trade2ResultPreview,
            ContainerName::TradeResultPreview,
            ContainerName::CreatedOutput,
        ] {
            let source = ItemStackRequestSlotInfo {
                container_name: FullContainerName {
                    container_name: name,
                    dynamic_id: None,
                },
                slot_id: 50,
                stack_id: map.uid.get(),
            };
            let mut updates = Vec::new();
            for (result, expected_id) in [(&map, map.uid.get()), (ItemStack::EMPTY, 0)] {
                handler.inventory.set_stack(2, result.clone());
                record_merchant_updates(&handler, &mut updates, Some(&source));
                for container in [name, ContainerName::Trade2ResultPreview] {
                    let slot = updates
                        .iter()
                        .find(|slot| {
                            slot.container_name.container_name == container && slot.slot_id == 50
                        })
                        .ok_or_else(|| std::io::Error::other("missing trade result"))?;
                    assert_eq!(
                        (slot.count, slot.stack_id.0),
                        (result.item_count, expected_id)
                    );
                }
            }
        }
        Ok(())
    }

    #[test]
    fn item_stack_response_uses_the_authoritative_stack_id() {
        let stack = ItemStack::new(3, &Item::SPRUCE_DOOR);
        let container = FullContainerName {
            container_name: ContainerName::Cursor,
            dynamic_id: None,
        };
        let mut updates = Vec::new();

        record_update(&mut updates, container.clone(), 0, &stack);
        assert_eq!(updates[0].count, 3);
        assert_eq!(updates[0].stack_id, VarInt(stack.uid.get()));

        record_update(&mut updates, container, 0, ItemStack::EMPTY);
        assert_eq!(updates[0].count, 0);
        assert_eq!(updates[0].stack_id, VarInt(0));
    }

    #[tokio::test]
    async fn specialized_containers_map_output_slots_correctly() {
        let inventory = Arc::new(PlayerInventory::new(
            Arc::new(Mutex::new(EntityEquipment::new())),
            Arc::new(build_equipment_slots()),
        ));

        let make_slot = |container_name: ContainerName, slot_id: u8| ItemStackRequestSlotInfo {
            container_name: FullContainerName {
                container_name,
                dynamic_id: None,
            },
            slot_id,
            stack_id: 0,
        };

        // Stonecutter
        let stonecutter = StonecutterScreenHandler::new(1, &inventory, None);
        assert_eq!(
            get_output_screen_slot(
                &stonecutter,
                &make_slot(ContainerName::StonecutterResultPreview, 0)
            ),
            Some(1)
        );
        assert_eq!(
            get_output_screen_slot(&stonecutter, &make_slot(ContainerName::CreatedOutput, 0)),
            Some(1)
        );
        assert_eq!(
            get_output_screen_slot(&stonecutter, &make_slot(ContainerName::StonecutterInput, 0)),
            None
        );

        // Anvil
        let anvil_inv = Arc::new(SimpleInventory::new(3));
        let anvil = AnvilScreenHandler::new(1, &inventory, anvil_inv);
        assert_eq!(
            get_output_screen_slot(&anvil, &make_slot(ContainerName::AnvilResultPreview, 0)),
            Some(2)
        );
        assert_eq!(
            get_output_screen_slot(&anvil, &make_slot(ContainerName::CreatedOutput, 0)),
            Some(2)
        );
        assert_eq!(
            get_output_screen_slot(&anvil, &make_slot(ContainerName::AnvilInput, 0)),
            None
        );

        // Grindstone
        let grindstone_inv = Arc::new(SimpleInventory::new(3));
        let grindstone = GrindstoneScreenHandler::new(1, &inventory, grindstone_inv);
        assert_eq!(
            get_output_screen_slot(
                &grindstone,
                &make_slot(ContainerName::GrindstoneResultPreview, 0)
            ),
            Some(2)
        );
        assert_eq!(
            get_output_screen_slot(&grindstone, &make_slot(ContainerName::CreatedOutput, 0)),
            Some(2)
        );

        // Loom
        let loom = LoomScreenHandler::new(1, &inventory);
        assert_eq!(
            get_output_screen_slot(&loom, &make_slot(ContainerName::LoomResultPreview, 0)),
            Some(3)
        );
        assert_eq!(
            get_output_screen_slot(&loom, &make_slot(ContainerName::CreatedOutput, 0)),
            Some(3)
        );

        // Smithing Table
        let smithing = SmithingTableScreenHandler::new(1, &inventory, None);
        assert_eq!(
            get_output_screen_slot(
                &smithing,
                &make_slot(ContainerName::SmithingTableResultPreview, 0)
            ),
            Some(3)
        );
        assert_eq!(
            get_output_screen_slot(&smithing, &make_slot(ContainerName::CreatedOutput, 0)),
            Some(3)
        );

        // Cartography Table
        let cartography = CartographyTableScreenHandler::new(1, &inventory);
        assert_eq!(
            get_output_screen_slot(
                &cartography,
                &make_slot(ContainerName::CartographyResultPreview, 0)
            ),
            Some(2)
        );
        assert_eq!(
            get_output_screen_slot(&cartography, &make_slot(ContainerName::CreatedOutput, 0)),
            Some(2)
        );
    }
}
