use super::{
    Action, ContainerName, FullContainerName, InventoryPlan, ItemStack, Player, SlotInfo, Target,
};
use sculith_inventory::smithing_table_screen_handler::SmithingTableScreenHandler;
use sculith_protocol::bedrock::client::smithing_recipe_matches;

// Sculith's menu order is template, equipment, addition. Bedrock stores these
// in the player's UI, with the template last. CreatedOutput (50) is transient.
pub const SMITHING_INPUTS: [(ContainerName, u8); 3] = [
    (ContainerName::SmithingTableTemplate, 53),
    (ContainerName::SmithingTableInput, 51),
    (ContainerName::SmithingTableMaterial, 52),
];

pub(super) fn input_index(slot: &SlotInfo) -> Option<usize> {
    SMITHING_INPUTS.iter().position(|&(name, index)| {
        name == slot.container_name.container_name && index == slot.slot_id
    })
}

fn result_transfer<'a>(actions: &'a [Action], before: &[ItemStack]) -> Result<&'a Action, ()> {
    let mut consume = [false; 3];
    let mut transfer = None;
    for action in actions {
        match action {
            Action::Consume { count: 1, source } if source.container_name.dynamic_id.is_none() => {
                let index = input_index(source).ok_or(())?;
                if consume[index]
                    || (source.stack_id > 0 && before[index].uid.get() != source.stack_id)
                {
                    return Err(());
                }
                consume[index] = true;
            }
            Action::Take {
                count: 1, source, ..
            }
            | Action::Place {
                count: 1, source, ..
            }
            | Action::Drop {
                count: 1, source, ..
            } if transfer.is_none()
                && source.container_name.container_name == ContainerName::CreatedOutput
                && source.slot_id == 50 =>
            {
                transfer = Some(action);
            }
            // A predicted result is never trusted for its count, item or components.
            Action::CraftResultsDeprecated { .. } => {}
            _ => return Err(()),
        }
    }
    // Explicit consumes describe the same payment as the recipe. Apply it
    // once, whether the client spelled it out or only submitted the recipe.
    if consume != [false; 3] && consume != [true; 3] {
        return Err(());
    }
    transfer.ok_or(())
}

impl InventoryPlan {
    pub(super) fn apply_smithing(
        &mut self,
        player: &Player,
        table: &SmithingTableScreenHandler,
        actions: &[Action],
    ) -> Result<(), ()> {
        let [
            Action::CraftRecipe {
                recipe_id,
                repetitions,
            }
            | Action::CraftRecipeAuto {
                recipe_id,
                repetitions,
            },
            tail @ ..,
        ] = actions
        else {
            return self.apply(player, table, actions);
        };
        if self.creative || *repetitions != 1 {
            return Err(());
        }
        let [template, base, addition, preview, ..] = self.before.as_slice() else {
            return Err(());
        };
        let output = table.result_for(template, base, addition).ok_or(())?;
        if output.item_count != 1
            || !output.are_equal(preview)
            || !smithing_recipe_matches(recipe_id.0, output.item, output.item.id == base.item.id)
            || !self.slots[3].can_take_items(player)
        {
            return Err(());
        }
        let transfer = result_transfer(tail, &self.before)?;
        self.clicked_slot = Some(3);
        self.created = output.clone();
        self.smithing = Some(output);
        self.apply(player, table, std::slice::from_ref(transfer))?;
        if !self.created.is_empty() {
            return Err(());
        }
        for (index, (name, slot_id)) in SMITHING_INPUTS.into_iter().enumerate() {
            let input = Target::Slot(index);
            self.can_take(player, input)?;
            let mut stack = self.get(input);
            stack.decrement(1);
            let slot = SlotInfo {
                container_name: FullContainerName {
                    container_name: name,
                    dynamic_id: None,
                },
                slot_id,
                stack_id: 0,
            };
            self.put(input, stack, &slot);
        }
        Ok(())
    }
}
