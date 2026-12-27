use super::{
    Action, ContainerName, FullContainerName, InventoryPlan, ItemStack, Player, SlotInfo, Target,
};
use sculith_data::{
    bedrock_recipe::{SHAPELESS_COUNT, SHAPELESS_RECIPES, TAIL_SECTIONS},
    item::Item,
};
use sculith_inventory::cartography_table_screen_handler::{
    CartographyTableScreenHandler, cartography_map_state, cartography_result, finish_cartography,
};
use sculith_inventory::screen_handler::ScreenHandler;
use sculith_protocol::{
    bedrock::client::{BedrockMultiRecipe, BedrockShapelessRecipe},
    codec::var_uint::VarUInt,
    serial::PacketRead,
};
use std::sync::OnceLock;
use uuid::uuid;

pub const CARTOGRAPHY_INPUTS: [(ContainerName, u8); 2] = [
    (ContainerName::CartographyInput, 12),
    (ContainerName::CartographyAdditional, 13),
];

pub(super) fn input_index(slot: &SlotInfo) -> Option<usize> {
    CARTOGRAPHY_INPUTS.iter().position(|&(name, index)| {
        name == slot.container_name.container_name && index == slot.slot_id
    })
}

// Java's cartography slots must remain unchanged. Bedrock also places
// a single sheet of paper in the upper slot, optionally with a compass.
pub(super) const fn extra_input(index: usize, stack: &ItemStack) -> bool {
    match index {
        0 => stack.item.id == Item::PAPER.id,
        1 => stack.item.id == Item::COMPASS.id,
        _ => false,
    }
}

// Resolve the server's static IDs from the actual table sent in both palettes.
// A partial pack filters recipes without renumbering them.
fn blank_recipe_id(locator: bool) -> Option<u32> {
    static IDS: OnceLock<Option<[u32; 2]>> = OnceLock::new();
    let ids = IDS.get_or_init(|| {
        let mut data = &SHAPELESS_RECIPES[..];
        let (mut plain, mut tracked) = (None, None);
        for _ in 0..SHAPELESS_COUNT {
            let recipe = BedrockShapelessRecipe::read(&mut data).ok()?;
            if recipe.block != "cartography_table" {
                continue;
            }
            match recipe.recipe_id.as_str() {
                "minecraft:cartography_table_map" => plain = Some(recipe.recipe_network_id.0),
                "minecraft:cartography_table_locator_map" => {
                    tracked = Some(recipe.recipe_network_id.0);
                }
                _ => continue,
            }
            if let (Some(a), Some(b)) = (plain, tracked) {
                return Some([a, b]);
            }
        }
        None
    });
    ids.as_ref().map(|pair| pair[usize::from(locator)])
}

pub(super) fn result(player: &Player, map: &ItemStack, material: &ItemStack) -> Option<ItemStack> {
    if map.item.id == Item::PAPER.id {
        let locate = !material.is_empty();
        if map.is_empty()
            || map.item_count > map.get_max_stack_size()
            || (locate
                && (map.uid == material.uid
                    || material.item.id != Item::COMPASS.id
                    || material.item_count > material.get_max_stack_size()))
        {
            return None;
        }
        let mut result = ItemStack::new(1, &Item::MAP);
        result.set_map_tracking(locate);
        return Some(result);
    }
    if material.item.id == Item::COMPASS.id {
        if map.item.id != Item::FILLED_MAP.id || map.map_tracks_players() {
            return None;
        }
        // A compass changes only the card. Both cards still refer to the
        // same saved pixels and the original keeps its marker preference.
        cartography_map_state(player, map, material)?;
        let mut locator = map.copy_with_count(1);
        locator.set_map_tracking(true);
        return Some(locator);
    }
    cartography_result(player, map, material)
}

pub(super) fn refresh(table: &CartographyTableScreenHandler, player: &Player) {
    let slots = &table.get_behaviour().slots;
    let stack = result(
        player,
        &slots[0].get_cloned_stack(),
        &slots[1].get_cloned_stack(),
    )
    .unwrap_or_else(|| ItemStack::EMPTY.clone());
    if !stack.are_equal(&slots[2].get_cloned_stack()) {
        slots[2].set_stack(stack);
    }
}

// Multi-recipe numbers are specific to the server. Match the UUID (BDS
// 1.26.63.1) against the exact section advertised to both Bedrock versions.
fn matches_recipe(id: u32, map: &ItemStack, material: &ItemStack) -> Option<bool> {
    if map.item.id == Item::PAPER.id {
        return Some(id == blank_recipe_id(!material.is_empty())?);
    }
    let material = material.item;
    let expected = match material.id {
        v if v == Item::MAP.id => uuid!("442d85ed-8272-4543-a6f1-418f90ded05d"),
        v if v == Item::PAPER.id => uuid!("8b36268c-1829-483c-a0f1-993b7156a8f2"),
        v if v == Item::COMPASS.id => uuid!("98c84b38-1085-46bd-b1ce-dd38c159e6cc"),
        v if v == Item::GLASS_PANE.id => uuid!("602234e4-cac1-4353-8bb7-b1ebff70024b"),
        _ => return None,
    };
    let mut data = &TAIL_SECTIONS[..];
    for _ in 0..VarUInt::read(&mut data).ok()?.0 {
        let entry = BedrockMultiRecipe::read(&mut data).ok()?;
        if entry.recipe_network_id.0 == id {
            return Some(entry.uuid == expected);
        }
    }
    None
}

fn result_transfer<'a>(
    actions: &'a [Action],
    before: &[ItemStack],
    request_id: i32,
) -> Result<&'a Action, ()> {
    let mut paid = [false; 2];
    let mut transfer = None;
    for action in actions {
        match action {
            Action::Consume { count: 1, source } if source.container_name.dynamic_id.is_none() => {
                let index = input_index(source).ok_or(())?;
                if paid[index] || !super::matches_stack_id(source, &before[index]) {
                    return Err(());
                }
                paid[index] = true;
            }
            Action::Take { count, source, .. }
            | Action::Place { count, source, .. }
            | Action::Drop { count, source, .. }
                if transfer.is_none()
                    && *count == before[2].item_count
                    && source.container_name.dynamic_id.is_none()
                    && source.container_name.container_name == ContainerName::CreatedOutput
                    && source.slot_id == 50
                    && source.stack_id == request_id
                    && request_id < 0 =>
            {
                transfer = Some(action);
            }
            Action::CraftResultsDeprecated { .. } => {}
            _ => return Err(()),
        }
    }
    if paid != [false; 2] && paid != [true, !before[1].is_empty()] {
        return Err(());
    }
    transfer.ok_or(())
}

impl InventoryPlan {
    pub(super) fn apply_cartography(
        &mut self,
        player: &Player,
        table: &CartographyTableScreenHandler,
        request_id: i32,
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
        let [map, material, preview, ..] = self.before.as_slice() else {
            return Err(());
        };
        let output = result(player, map, material).ok_or(())?;
        let server = player.world().server.upgrade().ok_or(())?;
        if !output.are_equal(preview)
            || !server.content.item(map.item)
            || !server.content.item(material.item)
            || !server.content.item(output.item)
            || matches_recipe(recipe_id.0, map, material) != Some(true)
            || !self.slots[2].can_take_items(player)
        {
            return Err(());
        }
        let transfer = result_transfer(tail, &self.before, request_id)?;
        self.clicked_slot = Some(2);
        self.created = output;
        // The temporary result cannot be placed back in either input. Created
        // denotes a drop committed only after both drop and spawn approval.
        self.cartography = Some(Target::Created);
        if let Action::Take { destination, .. } | Action::Place { destination, .. } = transfer {
            self.cartography = Some(self.target(player, table, destination)?);
        }
        self.apply(player, table, std::slice::from_ref(transfer))?;
        if !self.created.is_empty() {
            return Err(());
        }
        for (index, (name, slot_id)) in CARTOGRAPHY_INPUTS.into_iter().enumerate() {
            if self.before[index].is_empty() {
                continue;
            }
            let input = Target::Slot(index);
            self.can_take(player, input)?;
            let mut stack = self.get(input);
            stack.decrement(1);
            let info = SlotInfo {
                container_name: FullContainerName {
                    container_name: name,
                    dynamic_id: None,
                },
                slot_id,
                stack_id: 0,
            };
            self.put(input, stack, &info);
        }
        Ok(())
    }

    /// Resolve a unique scale/lock ID only after rechecking the inputs and
    /// the destination. A clone keeps the original ID, including a merged stack.
    pub(super) fn finish_map(
        &self,
        player: &Player,
        dropped: Option<&mut ItemStack>,
    ) -> Result<Option<(Target, ItemStack)>, ()> {
        let Some(target) = self.cartography else {
            return Ok(None);
        };
        // Blank maps do not allocate saved pixels until their first use.
        if self.before[2].item.id == Item::MAP.id {
            return Ok(None);
        }
        if target == Target::Created {
            return finish_cartography(player, dropped.ok_or(())?)
                .then_some(None)
                .ok_or(());
        }
        let mut result = self.get(target);
        if !finish_cartography(player, &mut result) {
            return Err(());
        }
        Ok(Some((target, result)))
    }
}
