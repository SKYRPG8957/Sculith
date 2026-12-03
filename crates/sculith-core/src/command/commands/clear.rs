use std::sync::Arc;

use sculith_data::data_component_impl::EquipmentSlot;
use sculith_data::item_stack::ItemStack;
use sculith_data::translation;
use sculith_inventory::player::player_inventory::PlayerInventory;
use sculith_util::PermissionLvl;
use sculith_util::permission::{Permission, PermissionDefault, PermissionRegistry};
use sculith_util::text::TextComponent;

use crate::command::argument_builder::{ArgumentBuilder, argument, command};
use crate::command::argument_types::core::integer::IntegerArgumentType;
use crate::command::argument_types::entity::EntityArgumentType;
use crate::command::argument_types::item_predicate::{ItemPredicate, ItemPredicateArgumentType};
use crate::command::context::command_context::CommandContext;
use crate::command::context::command_source::CommandSource;
use crate::command::errors::command_syntax_error::CommandSyntaxError;
use crate::command::errors::error_types::CommandErrorType;
use crate::command::node::dispatcher::CommandDispatcher;
use crate::command::node::{CommandExecutor, CommandExecutorResult};
use crate::entity::player::Player;

const DESCRIPTION: &str = "Clear your inventory or that of target(s).";
const PERMISSION: &str = "minecraft:command.clear";

const ERROR_SINGLE: CommandErrorType<1> = CommandErrorType::new(
    translation::java::CLEAR_FAILED_SINGLE,
    translation::java::CLEAR_FAILED_SINGLE,
);

const ERROR_MULTIPLE: CommandErrorType<1> = CommandErrorType::new(
    translation::java::CLEAR_FAILED_MULTIPLE,
    translation::java::CLEAR_FAILED_MULTIPLE,
);

const ERROR_NOT_PLAYER: CommandErrorType<0> = CommandErrorType::new(
    translation::java::PERMISSIONS_REQUIRES_PLAYER,
    translation::java::PERMISSIONS_REQUIRES_PLAYER,
);

const MAX_NO_UPPER_LIMIT: i32 = -1;
const MAX_NO_CLEAR_BUT_SIMULATE: i32 = 0;

fn clear_player_inventory(
    inventory: &PlayerInventory,
    item: &ItemPredicate,
    max: i32,
) -> (i32, Vec<(EquipmentSlot, ItemStack)>) {
    let mut count: i32 = 0;
    let simulate = max == MAX_NO_CLEAR_BUT_SIMULATE;
    let mut max: i32 = max;
    let mut is_done: bool = false;
    let selected_slot = usize::from(inventory.get_selected_slot());
    let mut changed_held = None;

    {
        let mut main_inv = inventory
            .main_inventory
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for (index, slot) in main_inv.iter_mut().enumerate() {
            let before = count;
            test_and_clear(&mut count, &mut max, item, slot, &mut is_done);
            if index == selected_slot && !simulate && count > before {
                changed_held = Some(slot.clone());
            }
            if is_done {
                break;
            }
        }
    }

    let mut equipment_updates = Vec::new();
    if !is_done || changed_held.is_some() {
        let mut entity_equipment_lock = inventory
            .entity_equipment
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(stack) = changed_held {
            entity_equipment_lock.put(&EquipmentSlot::MAIN_HAND, stack.clone());
            equipment_updates.push((EquipmentSlot::MAIN_HAND, stack));
        }
        for (slot, stack) in &mut entity_equipment_lock.equipment {
            if is_done {
                break;
            }
            // Main hand mirrors the selected hotbar slot for entity equipment updates.
            if *slot == EquipmentSlot::MAIN_HAND {
                continue;
            }
            let before = count;
            test_and_clear(&mut count, &mut max, item, stack, &mut is_done);
            if !simulate && count > before {
                equipment_updates.push((slot.clone(), stack.clone()));
            }
        }
    }

    (count, equipment_updates)
}

fn test_and_clear(
    count: &mut i32,
    max: &mut i32,
    item: &ItemPredicate,
    slot_lock: &mut ItemStack,
    is_done: &mut bool,
) {
    if item.test(slot_lock) {
        let item_count = slot_lock.item_count as i32;
        if *max == MAX_NO_CLEAR_BUT_SIMULATE {
            *count += item_count;
        } else if *max == MAX_NO_UPPER_LIMIT {
            *count += item_count;
            *slot_lock = ItemStack::EMPTY.clone();
        } else {
            let taken = i32::min(*max, item_count);
            *count += taken;
            if taken == item_count {
                *slot_lock = ItemStack::EMPTY.clone();
            } else {
                slot_lock.decrement(taken as u8);
            }
            *max -= taken;
            *is_done = *max == 0;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Mutex, PoisonError};

    use sculith_data::item::Item;
    use sculith_inventory::entity_equipment::EntityEquipment;

    use super::*;

    #[test]
    fn clear_counts_the_restored_hotbar_stack_once() {
        let equipment = Arc::new(Mutex::new(EntityEquipment::new()));
        let inventory = PlayerInventory::new(equipment.clone(), Arc::default());
        let held = ItemStack::new(11, &Item::EMERALD);
        inventory.set_slot(0, held.clone());
        {
            let mut equipment = equipment.lock().unwrap_or_else(PoisonError::into_inner);
            equipment.put(&EquipmentSlot::MAIN_HAND, held);
            equipment.put(&EquipmentSlot::OFF_HAND, ItemStack::new(2, &Item::EMERALD));
        }

        let predicate = ItemPredicate::Item(&Item::EMERALD);
        let (count, updates) = clear_player_inventory(&inventory, &predicate, 0);
        assert_eq!(count, 13);
        assert!(updates.is_empty());
        assert_eq!(inventory.held_item().item_count, 11);

        let (count, updates) = clear_player_inventory(&inventory, &predicate, 4);
        assert_eq!(count, 4);
        assert_eq!(inventory.held_item().item_count, 7);
        assert!(
            matches!(updates.as_slice(), [(slot, stack)] if *slot == EquipmentSlot::MAIN_HAND && stack.item_count == 7)
        );

        let equipment = equipment.lock().unwrap_or_else(PoisonError::into_inner);
        assert_eq!(equipment.get(&EquipmentSlot::MAIN_HAND).item_count, 7);
        assert_eq!(equipment.get(&EquipmentSlot::OFF_HAND).item_count, 2);
    }
}

fn clear_inventory(
    source: &CommandSource,
    players: &[Arc<Player>],
    predicate: &ItemPredicate,
    max_count: i32,
) -> Result<i32, CommandSyntaxError> {
    let mut total_count = 0;

    for player in players {
        let _inventory_edit = player.hold_bedrock_inventory_edit();
        let (count, equipment_updates) =
            clear_player_inventory(player.inventory(), predicate, max_count);
        total_count += count;
        if max_count != MAX_NO_CLEAR_BUT_SIMULATE && count > 0 {
            player.sync_inventory_to_client();
            player
                .living_entity
                .send_equipment_changes(&equipment_updates);
        }
    }

    if total_count == 0 {
        if players.len() == 1 {
            let player_name = players[0].gameprofile.name.clone();
            Err(ERROR_SINGLE.create_without_context(TextComponent::text(player_name)))
        } else {
            Err(ERROR_MULTIPLE
                .create_without_context(TextComponent::text(players.len().to_string())))
        }
    } else {
        if max_count == 0 {
            if players.len() == 1 {
                let player_name = players[0].gameprofile.name.clone();
                source.send_feedback(
                    TextComponent::translate_cross(
                        translation::java::COMMANDS_CLEAR_TEST_SINGLE,
                        translation::java::COMMANDS_CLEAR_TEST_SINGLE,
                        [
                            TextComponent::text(total_count.to_string()),
                            TextComponent::text(player_name),
                        ],
                    ),
                    true,
                );
            } else {
                source.send_feedback(
                    TextComponent::translate_cross(
                        translation::java::COMMANDS_CLEAR_TEST_MULTIPLE,
                        translation::java::COMMANDS_CLEAR_TEST_MULTIPLE,
                        [
                            TextComponent::text(total_count.to_string()),
                            TextComponent::text(players.len().to_string()),
                        ],
                    ),
                    true,
                );
            }
        } else if players.len() == 1 {
            let player_name = players[0].gameprofile.name.clone();
            source.send_feedback(
                TextComponent::translate_cross(
                    translation::java::COMMANDS_CLEAR_SUCCESS_SINGLE,
                    translation::java::COMMANDS_CLEAR_SUCCESS_SINGLE,
                    [
                        TextComponent::text(total_count.to_string()),
                        TextComponent::text(player_name),
                    ],
                ),
                true,
            );
        } else {
            source.send_feedback(
                TextComponent::translate_cross(
                    translation::java::COMMANDS_CLEAR_SUCCESS_MULTIPLE,
                    translation::java::COMMANDS_CLEAR_SUCCESS_MULTIPLE,
                    [
                        TextComponent::text(total_count.to_string()),
                        TextComponent::text(players.len().to_string()),
                    ],
                ),
                true,
            );
        }

        Ok(total_count)
    }
}

#[derive(Clone, Copy)]
enum ClearStep {
    CallerOnly,
    TargetsOnly,
    WithItem,
    WithMaxCount,
}

struct ClearExecutor {
    step: ClearStep,
}

impl CommandExecutor for ClearExecutor {
    fn execute(&self, context: &CommandContext) -> CommandExecutorResult {
        match self.step {
            ClearStep::CallerOnly => {
                let player = context
                    .source
                    .output
                    .as_player()
                    .ok_or_else(|| ERROR_NOT_PLAYER.create_without_context())?;
                clear_inventory(
                    &context.source,
                    std::slice::from_ref(&player),
                    &ItemPredicate::Any,
                    -1,
                )
            }
            ClearStep::TargetsOnly => {
                let targets = EntityArgumentType::get_players(context, "targets")?;
                clear_inventory(&context.source, &targets, &ItemPredicate::Any, -1)
            }
            ClearStep::WithItem => {
                let targets = EntityArgumentType::get_players(context, "targets")?;
                let item = ItemPredicateArgumentType::get(context, "item")?;
                clear_inventory(&context.source, &targets, &item, -1)
            }
            ClearStep::WithMaxCount => {
                let targets = EntityArgumentType::get_players(context, "targets")?;
                let item = ItemPredicateArgumentType::get(context, "item")?;
                let max_count = IntegerArgumentType::get(context, "maxCount")?;
                clear_inventory(&context.source, &targets, &item, max_count)
            }
        }
    }
}

pub fn register(dispatcher: &mut CommandDispatcher, registry: &PermissionRegistry) {
    registry.register_permission_or_panic(Permission::new(
        PERMISSION,
        DESCRIPTION,
        PermissionDefault::Op(PermissionLvl::Two),
    ));

    dispatcher.register(
        command("clear", DESCRIPTION)
            .requires(PERMISSION)
            .executes(ClearExecutor {
                step: ClearStep::CallerOnly,
            })
            .then(
                argument("targets", EntityArgumentType::Players)
                    .executes(ClearExecutor {
                        step: ClearStep::TargetsOnly,
                    })
                    .then(
                        argument("item", ItemPredicateArgumentType)
                            .executes(ClearExecutor {
                                step: ClearStep::WithItem,
                            })
                            .then(
                                argument("maxCount", IntegerArgumentType::with_min(0)).executes(
                                    ClearExecutor {
                                        step: ClearStep::WithMaxCount,
                                    },
                                ),
                            ),
                    ),
            ),
    );
}
