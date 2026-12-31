//! One Bedrock request is the commit boundary, including the cursor and result callbacks.
//! Hold the menu lock while planning. The plan is sparse because almost every transfer
//! touches just two stacks, even in large menus.
use super::super::player_inventory::merge_stacks;
use super::{
    BedrockClient, ContainerName as Name, FullContainerName, ItemStack, ItemStackRequest,
    ItemStackRequestSlotInfo as Info, MerchantScreenHandler, Player, ScreenHandler, SlotUpdate,
    WindowType, get_output_screen_slot, get_slot_stack, is_result_payment_slot,
    map_bedrock_container_slot, merchant_destination, merchant_result, record_merchant_updates,
    record_specialized_container_input_updates, record_update, refresh_specialized_screen_results,
    request_slot_accepts, same_request_slot, touches_unroutable_slot, update_slot_stack,
};
use sculith_protocol::bedrock::server::item_stack_request::ItemStackRequestAction as Action;

mod result;
use result::{Delivery, Selection};

pub(super) enum Outcome<'a> {
    Applied(Vec<SlotUpdate>, Vec<ItemStack>),
    // Spawning the trade result requires dropping the menu lock for plugin callbacks.
    TradeDrop(&'a Info),
}

type Check<T = ()> = Result<T, ()>;

struct Change<'a> {
    address: &'a Info,
    stack: ItemStack,
}

#[derive(Default)]
struct Plan<'a> {
    changes: Vec<Change<'a>>,
    drops: Vec<ItemStack>,
    paid: Vec<(usize, ItemStack)>,
    selection: Option<Selection<'a>>,
    delivery: Option<Delivery>,
    reports: Vec<SlotUpdate>,
}

fn report(updates: &mut Vec<SlotUpdate>, name: Name, slot_id: u8, stack: &ItemStack) {
    record_update(
        updates,
        FullContainerName {
            container_name: name,
            dynamic_id: None,
        },
        slot_id,
        stack,
    );
}

const fn prediction(action: &Action) -> bool {
    matches!(
        action,
        Action::CraftResultsDeprecated { .. }
            | Action::CraftReserved { .. }
            | Action::Create { .. }
            | Action::LabTableCombine
            | Action::CraftNonImplemented
    )
}

pub(super) fn apply<'a>(
    client: &BedrockClient,
    player: &Player,
    screen: &mut dyn ScreenHandler,
    request: &'a ItemStackRequest,
) -> Check<Outcome<'a>> {
    let operation = client.check_input(|| {
        if player.is_spectator()
            || !player.can_use_screen(screen)
            || request
                .actions
                .iter()
                .any(|action| touches_unroutable_slot(screen, action))
        {
            return Err(());
        }
        exclusive_operation(screen, &request.actions)
    })??;
    // Menu callbacks and all changes to live inventories stay outside the read guard.
    if let Some(operation) = operation {
        return settle_exclusive(player, screen, operation);
    }
    let plan = client.check_input(|| {
        let mut plan = Plan::default();
        for action in &request.actions {
            plan.stage(client, player, screen, request, action)?;
        }
        Ok::<_, ()>(plan)
    })??;
    plan.commit(player, screen, request)
}

fn payment_notice(screen: &dyn ScreenHandler, action: &Action) -> bool {
    let Action::Consume { source, .. } = action else {
        return false;
    };
    matches!(
        screen.window_type(),
        Some(WindowType::Merchant | WindowType::Enchantment)
    ) && is_result_payment_slot(screen, source)
        && get_output_screen_slot(screen, source).is_none()
}

fn exclusive_operation<'a>(
    screen: &dyn ScreenHandler,
    actions: &'a [Action],
) -> Check<Option<&'a Action>> {
    if !matches!(
        screen.window_type(),
        Some(WindowType::Merchant | WindowType::Enchantment)
    ) {
        return Ok(None);
    }
    let mut operation = None;
    let mut changes = 0;
    for action in actions {
        if prediction(action) || payment_notice(screen, action) {
            continue;
        }
        changes += 1;
        match action {
            Action::CraftRecipe { .. } | Action::CraftRecipeAuto { .. } => operation = Some(action),
            Action::Take { source, .. }
            | Action::Place { source, .. }
            | Action::Drop { source, .. }
                if merchant_result(screen, source) =>
            {
                operation = Some(action);
            }
            _ => {}
        }
    }
    if operation.is_some() && changes != 1 {
        return Err(());
    }
    Ok(operation)
}

fn settle_exclusive<'a>(
    player: &Player,
    screen: &mut dyn ScreenHandler,
    operation: &'a Action,
) -> Check<Outcome<'a>> {
    let mut updates = Vec::new();
    match operation {
        Action::CraftRecipe { recipe_id, .. } | Action::CraftRecipeAuto { recipe_id, .. } => {
            if let Some(merchant) = screen.as_any_mut().downcast_mut::<MerchantScreenHandler>() {
                let trade = recipe_id.0.saturating_sub(1) as usize;
                merchant.offers.get(trade).ok_or(())?;
                merchant.set_selected_offer(trade);
                record_merchant_updates(merchant, &mut updates, None);
            } else {
                let button = if recipe_id.0 < 3 {
                    recipe_id.0
                } else {
                    recipe_id.0 - 1
                };
                if button > 2
                    || screen.get_behaviour().slots.len() < 2
                    || !screen.on_button_click(player, button as i32)
                {
                    return Err(());
                }
                for (index, name) in [Name::EnchantingInput, Name::EnchantingMaterial]
                    .into_iter()
                    .enumerate()
                {
                    report(
                        &mut updates,
                        name,
                        index as u8,
                        &screen.get_behaviour().slots[index].get_cloned_stack(),
                    );
                }
            }
        }
        Action::Drop { count, source, .. } => {
            let output = get_slot_stack(screen, source);
            if output.is_empty() || output.item_count != *count {
                return Err(());
            }
            return Ok(Outcome::TradeDrop(source));
        }
        Action::Take {
            count,
            source,
            destination,
        }
        | Action::Place {
            count,
            source,
            destination,
        } => {
            let merchant = screen
                .as_any_mut()
                .downcast_mut::<MerchantScreenHandler>()
                .ok_or(())?;
            let output = get_slot_stack(merchant, source);
            let stack = merchant_destination(merchant, destination, &output, *count).ok_or(())?;
            if output.is_empty() || !merchant.complete_bedrock_trade(player) {
                return Err(());
            }
            update_slot_stack(player, merchant, destination, stack.clone());
            record_merchant_updates(merchant, &mut updates, Some(source));
            record_update(
                &mut updates,
                destination.container_name.clone(),
                destination.slot_id,
                &stack,
            );
        }
        _ => return Err(()),
    }
    Ok(Outcome::Applied(updates, Vec::new()))
}

impl<'a> Plan<'a> {
    fn read(&self, screen: &dyn ScreenHandler, info: &Info) -> ItemStack {
        self.changes
            .iter()
            .find(|edit| same_request_slot(screen, info, edit.address))
            .map_or_else(|| get_slot_stack(screen, info), |edit| edit.stack.clone())
    }

    fn put(
        &mut self,
        screen: &dyn ScreenHandler,
        address: &'a Info,
        mut stack: ItemStack,
    ) -> Check {
        if self.delivery.is_some() && is_result_payment_slot(screen, address) {
            return Err(());
        }
        if stack.is_empty() {
            stack = ItemStack::EMPTY.clone();
        }
        if let Some(edit) = self
            .changes
            .iter_mut()
            .find(|edit| same_request_slot(screen, edit.address, address))
        {
            edit.stack = stack;
        } else {
            self.changes.push(Change { address, stack });
        }
        Ok(())
    }

    fn can_take(screen: &dyn ScreenHandler, player: &Player, info: &Info) -> Check {
        let name = info.container_name.container_name;
        if name == Name::Cursor {
            return Ok(());
        }
        let index = map_bedrock_container_slot(screen, name, info.slot_id).ok_or(())?;
        let slot = screen.get_behaviour().slots.get(index).ok_or(())?;
        slot.can_take_items(player).then_some(()).ok_or(())
    }

    fn take(
        &mut self,
        screen: &dyn ScreenHandler,
        player: &Player,
        info: &'a Info,
        count: u8,
    ) -> Check<ItemStack> {
        if count == 0 {
            return Err(());
        }
        let output = get_output_screen_slot(screen, info);
        if let Some(index) = output
            && !result::already_paid(screen)
        {
            if self
                .changes
                .iter()
                .any(|edit| is_result_payment_slot(screen, edit.address))
            {
                return Err(());
            }
            if self.delivery.is_none() {
                self.delivery = Some(Delivery::new(
                    player,
                    screen,
                    index,
                    self.selection.as_ref(),
                )?);
            }
            return self.delivery.as_mut().ok_or(())?.take(index, count);
        }

        Self::can_take(screen, player, info)?;
        let mut stack = self.read(screen, info);
        if stack.is_empty() || count > stack.item_count {
            return Err(());
        }
        let taken = stack.copy_with_count(count);
        if let Some(index) = output {
            self.paid.push((index, taken.clone()));
        }
        stack.decrement(count);
        self.put(screen, info, stack)?;
        Ok(taken)
    }

    fn transfer(
        &mut self,
        screen: &dyn ScreenHandler,
        player: &Player,
        source: &'a Info,
        dest: &'a Info,
        count: u8,
    ) -> Check {
        if same_request_slot(screen, source, dest) {
            return Err(());
        }
        let taken = self.take(screen, player, source, count)?;
        let next = merge_stacks(&taken, self.read(screen, dest), count).ok_or(())?;
        if !request_slot_accepts(screen, dest, &next) {
            return Err(());
        }
        self.put(screen, dest, next)
    }

    fn swap(
        &mut self,
        screen: &dyn ScreenHandler,
        player: &Player,
        left: &'a Info,
        right: &'a Info,
    ) -> Check {
        if get_output_screen_slot(screen, left).is_some()
            || get_output_screen_slot(screen, right).is_some()
        {
            return Err(());
        }
        let a = self.read(screen, left);
        let b = self.read(screen, right);
        Self::can_take(screen, player, left)?;
        Self::can_take(screen, player, right)?;
        if !request_slot_accepts(screen, left, &b) || !request_slot_accepts(screen, right, &a) {
            return Err(());
        }
        self.put(screen, left, b)?;
        self.put(screen, right, a)
    }

    fn stage(
        &mut self,
        client: &BedrockClient,
        player: &Player,
        screen: &dyn ScreenHandler,
        request: &'a ItemStackRequest,
        action: &'a Action,
    ) -> Check {
        match action {
            Action::Take {
                count,
                source,
                destination,
            }
            | Action::Place {
                count,
                source,
                destination,
            } => {
                self.transfer(screen, player, source, destination, *count)?;
            }
            Action::Swap { slot1, slot2 } => self.swap(screen, player, slot1, slot2)?,
            Action::Drop { count, source, .. } => {
                let taken = self.take(screen, player, source, *count)?;
                self.drops.push(taken);
            }
            Action::Destroy { count, source } | Action::Consume { count, source } => {
                if get_output_screen_slot(screen, source).is_some() {
                    return Err(());
                }
                // Result slots, not client consumption notices, debit the ingredients.
                if payment_notice(screen, action)
                    || (matches!(action, Action::Consume { .. })
                        && (self.selection.is_some() || self.delivery.is_some())
                        && is_result_payment_slot(screen, source))
                {
                    return Ok(());
                }
                self.take(screen, player, source, *count)?;
            }
            Action::Optional { .. }
            | Action::Grindstone { .. }
            | Action::Loom { .. }
            | Action::CraftRecipe { .. }
            | Action::CraftRecipeAuto { .. } => {
                if self.selection.is_some() || self.delivery.is_some() {
                    return Err(());
                }
                self.selection = Some(Selection::prepare(client, player, screen, request, action)?);
            }
            Action::MineBlock { hotbar_slot, .. } => {
                let index = u8::try_from(hotbar_slot.0).map_err(|_| ())?;
                let slot = map_bedrock_container_slot(screen, Name::HotBar, index).ok_or(())?;
                report(
                    &mut self.reports,
                    Name::HotBar,
                    index,
                    &screen
                        .get_behaviour()
                        .slots
                        .get(slot)
                        .ok_or(())?
                        .get_cloned_stack(),
                );
            }
            _ if prediction(action) => {}
            _ => return Err(()),
        }
        Ok(())
    }

    fn commit(
        mut self,
        player: &Player,
        screen: &mut dyn ScreenHandler,
        request: &ItemStackRequest,
    ) -> Check<Outcome<'a>> {
        if self
            .delivery
            .as_ref()
            .is_some_and(|delivery| !delivery.complete())
            || (self.delivery.is_none()
                && self
                    .selection
                    .as_ref()
                    .is_some_and(Selection::requires_delivery))
        {
            return Err(());
        }
        if let Some(selection) = self.selection.as_ref() {
            selection.apply(player, screen)?;
        }
        // The result callback may place a crafting remainder into a free storage slot.
        // Reserve every destination first so that a remainder cannot be overwritten.
        for change in self.changes {
            update_slot_stack(player, screen, change.address, change.stack);
        }
        for (index, stack) in self.paid {
            screen.get_behaviour().slots[index].on_take_item(player, &stack);
        }
        if let Some(delivery) = self.delivery {
            delivery.settle(player, screen, &mut self.reports);
        }
        let filters = if matches!(self.selection, Some(Selection::Rename(_))) {
            &[][..]
        } else {
            request.filter_strings.as_slice()
        };
        refresh_specialized_screen_results(player, screen, filters, &mut self.reports);
        // Read back final values so aliases and next-result previews agree.
        let mut report_slot = |info: &Info| {
            record_update(
                &mut self.reports,
                info.container_name.clone(),
                info.slot_id,
                &get_slot_stack(screen, info),
            );
        };
        for action in &request.actions {
            match action {
                Action::Take {
                    source,
                    destination,
                    ..
                }
                | Action::Place {
                    source,
                    destination,
                    ..
                }
                | Action::Swap {
                    slot1: source,
                    slot2: destination,
                } => {
                    report_slot(source);
                    report_slot(destination);
                }
                Action::Drop { source, .. }
                | Action::Consume { source, .. }
                | Action::Destroy { source, .. } => report_slot(source),
                _ => {}
            }
        }
        Ok(Outcome::Applied(self.reports, self.drops))
    }
}
