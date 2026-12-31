mod cartography;
pub use cartography::CARTOGRAPHY_INPUTS;
mod smithing;
pub use smithing::SMITHING_INPUTS;

use std::{
    borrow::Cow,
    io::Cursor,
    sync::{Arc, Mutex, Weak, atomic::Ordering::Relaxed},
    time::Instant,
};

use base64::Engine as _;
use bytes::Bytes;
use sculith_data::{
    data_component_impl::{BlocksAttacksImpl, EnchantmentsImpl, StoredEnchantmentsImpl},
    item::{Item, JavaToBedrockItemMapping},
    item_stack::{ItemStack, bedrock},
    statistic::StatisticCategory,
};
use sculith_inventory::{
    beacon_screen_handler::BeaconScreenHandler,
    cartography_table_screen_handler::{CartographyTableScreenHandler, record_cartography},
    container_click::SLOT_INDEX_OUTSIDE,
    crafting::{
        crafting_inventory::CraftingInventory,
        crafting_screen_handler::{CraftingTableScreenHandler, match_crafting_recipe},
        recipe_provider::RecipeProvider,
    },
    double::DoubleInventory,
    entity_equipment::EntityEquipment,
    generic_container_screen_handler::GenericContainerScreenHandler,
    inventory::Inventory,
    player::{player_inventory::PlayerInventory, player_screen_handler::PlayerScreenHandler},
    screen_handler::{ClickType, InventoryPlayer, ScreenHandler, SharedScreenHandler},
    slot::Slot,
    smithing_table_screen_handler::{SmithingTableScreenHandler, record_smithing},
};
use sculith_protocol::{
    RawPacket,
    bedrock::{
        client::{inventory_slot::CInventorySlot, item_stack_response::CItemStackResponse},
        network_item::{
            ContainerName, FullContainerName, NetworkItemDescriptor, goat_horn_from_aux,
            potion_contents_from_bedrock,
        },
        server::{
            cursor_item_drag::{CURSOR_ITEM_DRAG_START, CURSOR_ITEM_DRAG_STOP, SCursorItemDrag},
            inventory_transaction::{InventoryAction, InventoryActionSource, WINDOW_ID_INVENTORY},
            item_stack_request::{
                ItemStackRequest, ItemStackRequestAction as Action,
                ItemStackRequestSlotInfo as SlotInfo, SItemStackRequest,
            },
        },
    },
    codec::{var_int::VarInt, var_uint::VarUInt},
    packet::Packet,
    serial::PacketRead,
};
use sculith_util::{GameMode, math::position::BlockPos};

use crate::{
    entity::player::Player,
    net::bedrock::{BedrockClient, CursorDrag, recipe},
    plugin::{
        inventory::{
            craft_item::CraftItemEvent, inventory_drag::InventoryDragEvent,
            inventory_interact::InventoryInteractEvent, prepare_item_craft::PrepareItemCraftEvent,
        },
        player::{
            inventory_interact::InventoryClickEvent, player_drop_item::PlayerDropItemEvent,
            player_statistic_increment::PlayerStatisticIncrementEvent,
        },
        server::packet::BedrockConnectionPacketSentEvent,
    },
    server::{Server, StorageTransferError},
    world::World,
};

use super::{
    CURSOR_SLOT, inventory_content_packet,
    item_stack_request::{
        BEACON_PAYMENT_SLOT, SlotUpdate, build_stack_response, map_bedrock_container_slot,
        record_update,
    },
};

const REGIONAL_INVENTORY_BYTES: usize = 256;
const REGIONAL_INVENTORY_ACTIONS: usize = 8;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Target {
    Slot(usize),
    Cursor,
    Created,
}

// Bind every request in the batch to the same storage or workstation screen.
pub(super) struct StorageContext {
    screen: Weak<Mutex<dyn ScreenHandler>>,
    world: Weak<World>,
    position: Option<BlockPos>,
}

impl StorageContext {
    pub(super) fn capture(player: &Player) -> Option<Self> {
        let screen = player
            .current_screen_handler
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let handler = screen
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let planned = handler.as_any().is::<GenericContainerScreenHandler>()
            || handler.as_any().is::<BeaconScreenHandler>()
            || handler.as_any().is::<SmithingTableScreenHandler>()
            || handler.as_any().is::<CartographyTableScreenHandler>();
        drop(handler);
        planned.then(|| Self {
            screen: Arc::downgrade(&screen),
            world: Arc::downgrade(&player.world()),
            position: player.open_container_pos.load(),
        })
    }

    pub(super) fn matches(
        &self,
        screen: &SharedScreenHandler,
        world: &World,
        position: Option<BlockPos>,
    ) -> bool {
        std::ptr::addr_eq(Arc::as_ptr(screen), self.screen.as_ptr())
            && std::ptr::eq(world, self.world.as_ptr())
            && position == self.position
    }
}

#[derive(Clone, Copy)]
struct CraftGrid {
    width: u8,
    first_slot: u8,
}

impl CraftGrid {
    const PERSONAL: Self = Self {
        width: 2,
        first_slot: 28,
    };

    fn current(handler: &dyn ScreenHandler) -> Option<Self> {
        if handler.as_any().is::<PlayerScreenHandler>() {
            Some(Self::PERSONAL)
        } else if handler.as_any().is::<CraftingTableScreenHandler>() {
            Some(Self {
                width: 3,
                first_slot: 32,
            })
        } else {
            None
        }
    }

    fn len(self) -> usize {
        usize::from(self.width) * usize::from(self.width)
    }
}

/// Both grid actions must resolve the output from the server's recipe and
/// consume exactly the staged inputs. Client result data is only a prediction.
pub(super) const fn grid_recipe_actions(actions: &[Action]) -> Option<(u32, u8, &[Action])> {
    match actions {
        [
            Action::CraftRecipe {
                recipe_id,
                repetitions,
            }
            | Action::CraftRecipeAuto {
                recipe_id,
                repetitions,
            },
            rest @ ..,
        ] => Some((recipe_id.0, *repetitions, rest)),
        _ => None,
    }
}

/// The fallback for recipes returning containers must use the same grid
/// boundaries and total-count limits as a staged craft.
pub(super) fn craft_grid_slots(handler: &dyn ScreenHandler) -> Option<(usize, usize)> {
    CraftGrid::current(handler).map(|grid| (grid.len(), usize::from(grid.first_slot)))
}

pub(super) const fn craft_count(output: &ItemStack, repetitions: u8) -> Option<u8> {
    if output.is_empty() || repetitions == 0 {
        return None;
    }
    output.item_count.checked_mul(repetitions)
}

struct ManualCraft {
    grid: CraftGrid,
    output: ItemStack,
    recipe_revision: u64,
    remaining_inputs: [u8; 9],
}

impl ManualCraft {
    fn prepare(
        grid: CraftGrid,
        inputs: &[ItemStack],
        repetitions: u8,
        provider: Option<&dyn RecipeProvider>,
    ) -> Result<Option<Self>, ()> {
        if inputs.len() != grid.len() || repetitions == 0 {
            return Err(());
        }
        let inventory = CraftingInventory {
            width: grid.width,
            height: grid.width,
            items: std::sync::RwLock::new(inputs.to_vec()),
        };
        let recipe_revision = provider.map_or(0, RecipeProvider::recipe_revision);
        let recipe = match_crafting_recipe(&inventory, provider).ok_or(())?;
        let mut output = recipe.to_item_stack();
        output.item_count = craft_count(&output, repetitions).ok_or(())?;
        let mut remaining_inputs = [0; 9];
        for (index, stack) in inputs.iter().enumerate().filter(|(_, s)| !s.is_empty()) {
            // Recipes with remainder placement still use the existing handler.
            if recipe.remaining_item_for_slot(index, stack).is_some() {
                return Ok(None);
            }
            if stack.item_count < repetitions {
                return Err(());
            }
            remaining_inputs[index] = repetitions;
        }
        Ok(Some(Self {
            grid,
            output,
            recipe_revision,
            remaining_inputs,
        }))
    }

    fn recipe_current(&self, provider: &dyn RecipeProvider) -> bool {
        self.recipe_revision == provider.recipe_revision()
    }

    fn input(&self, handler: &dyn ScreenHandler, info: &SlotInfo) -> Option<usize> {
        if info.container_name.dynamic_id.is_some()
            || info.container_name.container_name != ContainerName::CraftingInput
        {
            return None;
        }
        let index =
            map_bedrock_container_slot(handler, ContainerName::CraftingInput, info.slot_id)?
                .checked_sub(1)?;
        (index < self.grid.len()).then_some(index)
    }
}

struct InventoryPlan {
    world: Weak<World>,
    mode: GameMode,
    creative: bool,
    craft: Option<ManualCraft>,
    cartography: Option<Target>,
    smithing: Option<ItemStack>,
    cursor_placement: bool,
    clicked_slot: Option<usize>,
    click: Option<InventoryClickEvent>,
    screen: Weak<Mutex<dyn ScreenHandler>>,
    open_container_pos: Option<BlockPos>,
    slots: Vec<Arc<dyn Slot>>,
    before: Vec<ItemStack>,
    after: Vec<ItemStack>,
    cursor: Arc<Mutex<ItemStack>>,
    cursor_before: ItemStack,
    cursor_after: ItemStack,
    created: ItemStack,
    updates: Vec<SlotUpdate>,
    drops: Vec<ItemStack>,
    destroyed: Vec<Target>,
}

#[derive(PartialEq, Eq)]
pub(super) enum InventoryCommit {
    Applied,
    Rejected,
    Busy,
}

pub(super) struct WaitingStorageRequest {
    pub(super) request_id: VarInt,
    plan: Box<InventoryPlan>,
}

impl WaitingStorageRequest {
    pub(super) fn try_commit(
        &self,
        player: &Arc<Player>,
        before_deadline: bool,
    ) -> InventoryCommit {
        if before_deadline && can_resume_storage_request(player) {
            self.plan.commit(player, true)
        } else {
            InventoryCommit::Rejected
        }
    }
}

fn same_stack(a: &ItemStack, b: &ItemStack) -> bool {
    a.uid == b.uid && a.are_equal(b)
}

pub(super) fn merge_stacks(
    source: &ItemStack,
    mut destination: ItemStack,
    count: u8,
) -> Option<ItemStack> {
    if destination.is_empty() {
        Some(source.copy_with_count(count))
    } else if destination.are_items_and_components_equal(source) {
        destination.item_count = destination.item_count.checked_add(count)?;
        Some(destination)
    } else {
        None
    }
}

pub(super) fn stack_fits(slot: Option<&dyn Slot>, stack: &ItemStack) -> bool {
    stack.is_empty()
        || (stack.item_count <= stack.get_max_stack_size()
            && slot.is_none_or(|slot| {
                slot.can_insert(stack)
                    && stack.item_count <= slot.get_max_item_count_for_stack(stack)
            }))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PersonalSlot {
    Storage(usize),
    Crafting(usize),
    Cursor,
}

#[derive(Clone, Copy)]
struct PersonalInventoryContents<'a> {
    main: &'a [ItemStack; PlayerInventory::MAIN_SIZE],
    crafting: &'a [ItemStack],
    cursor: &'a ItemStack,
}

impl PersonalSlot {
    fn from_request(handler: &PlayerScreenHandler, slot: &SlotInfo) -> Option<Self> {
        if slot.container_name.dynamic_id.is_some() {
            return None;
        }
        let index = usize::from(slot.slot_id);
        match slot.container_name.container_name {
            ContainerName::HotBar if PlayerInventory::is_valid_hotbar_index(index) => {
                Some(Self::Storage(index))
            }
            ContainerName::Inventory | ContainerName::CombinedHotBarAndInventory
                if index < PlayerInventory::MAIN_SIZE =>
            {
                Some(Self::Storage(index))
            }
            ContainerName::CraftingInput => {
                let index = map_bedrock_container_slot(
                    handler,
                    ContainerName::CraftingInput,
                    slot.slot_id,
                )?
                .checked_sub(1)?;
                Some(Self::Crafting(index))
            }
            ContainerName::Cursor if index == 0 => Some(Self::Cursor),
            _ => None,
        }
    }

    fn stack<'a>(
        self,
        inventory: PersonalInventoryContents<'a>,
        changes: &'a [(Self, ItemStack)],
    ) -> &'a ItemStack {
        changes.iter().find(|(slot, _)| *slot == self).map_or_else(
            || match self {
                Self::Storage(index) => &inventory.main[index],
                Self::Crafting(index) => &inventory.crafting[index],
                Self::Cursor => inventory.cursor,
            },
            |(_, item)| item,
        )
    }

    fn screen_index(self, handler: &PlayerScreenHandler) -> Option<usize> {
        match self {
            Self::Storage(index) => {
                map_bedrock_container_slot(handler, ContainerName::Inventory, index as u8)
            }
            Self::Crafting(index) => Some(index + 1),
            Self::Cursor => None,
        }
    }
}

const fn matches_stack_id(info: &SlotInfo, stack: &ItemStack) -> bool {
    let actual_id = if stack.is_empty() { 0 } else { stack.uid.get() };
    info.stack_id == actual_id
}

struct RegionalInventoryPlan {
    changes: Vec<(PersonalSlot, ItemStack)>,
    updates: Vec<SlotUpdate>,
    crafted: Option<ItemStack>,
}

fn move_personal_stacks(
    source: &ItemStack,
    destination: &ItemStack,
    count: Option<u8>,
) -> Option<[ItemStack; 2]> {
    let Some(count) = count else {
        return Some([destination.clone(), source.clone()]);
    };
    if count == 0 || source.is_empty() || count > source.item_count {
        return None;
    }
    let mut remainder = source.clone();
    let merged = merge_stacks(source, destination.clone(), count)?;
    remainder.decrement(count);
    Some([remainder, merged])
}

impl RegionalInventoryPlan {
    fn prepare_request(
        request: &ItemStackRequest,
        handler: &PlayerScreenHandler,
        inventory: PersonalInventoryContents<'_>,
        server: &Server,
    ) -> Option<Self> {
        if !matches!(request.actions.first(), Some(Action::CraftRecipe { .. })) {
            return Self::prepare(request, handler, inventory);
        }
        let plugins = &server.plugin_manager;
        if plugins.has_handlers::<CraftItemEvent>()
            || plugins.has_handlers::<PrepareItemCraftEvent>()
            || plugins.has_handlers::<PlayerStatisticIncrementEvent>()
        {
            return None;
        }
        Self::prepare_craft(request, handler, inventory).filter(|plan| {
            plan.crafted
                .as_ref()
                .is_some_and(|stack| server.content.item(stack.item))
        })
    }

    fn stage(changes: &mut Vec<(PersonalSlot, ItemStack)>, slot: PersonalSlot, stack: ItemStack) {
        let stack = if stack.is_empty() {
            ItemStack::EMPTY.clone()
        } else {
            stack
        };
        if let Some((_, current)) = changes.iter_mut().find(|(existing, _)| *existing == slot) {
            *current = stack;
        } else {
            changes.push((slot, stack));
        }
    }

    fn prepare(
        request: &ItemStackRequest,
        handler: &PlayerScreenHandler,
        inventory: PersonalInventoryContents<'_>,
    ) -> Option<Self> {
        if !(1..=REGIONAL_INVENTORY_ACTIONS).contains(&request.actions.len()) {
            return None;
        }
        let mut changes = Vec::with_capacity(request.actions.len() * 2);
        let mut touched = Vec::with_capacity(changes.capacity());
        for action in &request.actions {
            let (from, to, count) = match action {
                Action::Take {
                    source,
                    destination,
                    count,
                }
                | Action::Place {
                    source,
                    destination,
                    count,
                } => (source, destination, Some(*count)),
                Action::Swap { slot1, slot2 } => (slot1, slot2, None),
                _ => return None,
            };
            let from_target = PersonalSlot::from_request(handler, from)?;
            let to_target = PersonalSlot::from_request(handler, to)?;
            if from_target == to_target {
                return None;
            }
            let first = from_target.stack(inventory, &changes);
            let second = to_target.stack(inventory, &changes);
            for (target, info, stack) in [(from_target, from, first), (to_target, to, second)] {
                // A negative ID for this request can refer to the result of an
                // earlier action on this same logical slot.
                let staged = info.stack_id < 0
                    && info.stack_id == request.request_id.0
                    && changes.iter().any(|(slot, _)| *slot == target);
                if !staged && !matches_stack_id(info, stack) {
                    return None;
                }
            }
            let [first, second] = move_personal_stacks(first, second, count)?;
            for (target, info, stack) in [(from_target, from, first), (to_target, to, second)] {
                let slot = if let Some(index) = target.screen_index(handler) {
                    Some(handler.get_behaviour().slots.get(index)?.as_ref())
                } else {
                    None
                };
                if !stack_fits(slot, &stack) {
                    return None;
                }
                Self::stage(&mut changes, target, stack);
                touched.push((target, info));
            }
        }
        let mut updates = Vec::with_capacity(touched.len());
        for (target, info) in touched {
            record_update(
                &mut updates,
                info.container_name.clone(),
                info.slot_id,
                target.stack(inventory, &changes),
            );
        }
        Some(Self {
            changes,
            updates,
            crafted: None,
        })
    }

    fn prepare_craft(
        request: &ItemStackRequest,
        handler: &PlayerScreenHandler,
        inventory: PersonalInventoryContents<'_>,
    ) -> Option<Self> {
        let [
            Action::CraftRecipe {
                recipe_id,
                repetitions,
            },
            actions @ ..,
        ] = request.actions.as_slice()
        else {
            return None;
        };
        // Dynamic IDs require the layout-specific catalogue in the world planner.
        if recipe_id.0 >= recipe::FIRST_DYNAMIC
            || request.actions.len() > REGIONAL_INVENTORY_ACTIONS
        {
            return None;
        }
        // Built-in matches take precedence in the world planner as well.
        let mut craft =
            ManualCraft::prepare(CraftGrid::PERSONAL, inventory.crafting, *repetitions, None)
                .ok()??;
        let mut changes = Vec::with_capacity(actions.len());
        let mut updates = Vec::with_capacity(actions.len());
        let mut delivered = false;
        for action in actions {
            match action {
                Action::Consume { count, source } if !delivered => {
                    let index = craft.input(handler, source)?;
                    let slot = PersonalSlot::Crafting(index);
                    let mut stack = slot.stack(inventory, &changes).clone();
                    if *count == 0
                        || !matches_stack_id(source, &stack)
                        || *count > craft.remaining_inputs[index]
                    {
                        return None;
                    }
                    craft.remaining_inputs[index] -= *count;
                    stack.decrement(*count);
                    record_update(
                        &mut updates,
                        source.container_name.clone(),
                        source.slot_id,
                        &stack,
                    );
                    Self::stage(&mut changes, slot, stack);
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
                } if !delivered => {
                    if *count != craft.output.item_count
                        || craft.remaining_inputs.iter().any(|&count| count != 0)
                        || source.container_name.container_name != ContainerName::CreatedOutput
                        || source.container_name.dynamic_id.is_some()
                    {
                        return None;
                    }
                    let target = PersonalSlot::from_request(handler, destination)?;
                    if matches!(target, PersonalSlot::Crafting(_)) {
                        return None;
                    }
                    let before = target.stack(inventory, &changes);
                    if !matches_stack_id(destination, before) {
                        return None;
                    }
                    let output = merge_stacks(&craft.output, before.clone(), *count)?;
                    let slot = target
                        .screen_index(handler)
                        .map(|index| handler.get_behaviour().slots[index].as_ref());
                    if !stack_fits(slot, &output) {
                        return None;
                    }
                    record_update(
                        &mut updates,
                        source.container_name.clone(),
                        source.slot_id,
                        ItemStack::EMPTY,
                    );
                    record_update(
                        &mut updates,
                        destination.container_name.clone(),
                        destination.slot_id,
                        &output,
                    );
                    Self::stage(&mut changes, target, output);
                    delivered = true;
                }
                Action::CraftResultsDeprecated { .. } => {}
                _ => return None,
            }
        }
        delivered.then_some(Self {
            changes,
            updates,
            crafted: Some(craft.output),
        })
    }

    fn apply(
        &self,
        main: &mut [ItemStack; PlayerInventory::MAIN_SIZE],
        crafting: &mut [ItemStack],
        cursor: &mut ItemStack,
    ) -> bool {
        let mut inventory_changed = false;
        for (target, stack) in &self.changes {
            let destination = match *target {
                PersonalSlot::Storage(index) => &mut main[index],
                PersonalSlot::Crafting(index) => &mut crafting[index],
                PersonalSlot::Cursor => &mut *cursor,
            };
            if !same_stack(destination, stack) {
                *destination = stack.clone();
                inventory_changed |= matches!(target, PersonalSlot::Storage(_));
            }
        }
        inventory_changed
    }
}

const fn player_container(info: &SlotInfo) -> bool {
    matches!(
        info.container_name.container_name,
        ContainerName::Inventory
            | ContainerName::CombinedHotBarAndInventory
            | ContainerName::HotBar
            | ContainerName::Armor
            | ContainerName::Offhand
            | ContainerName::Cursor
    )
}

pub(super) fn is_player_inventory_request(request: &ItemStackRequest) -> bool {
    request.actions.iter().all(|action| match action {
        Action::Take {
            source,
            destination,
            ..
        }
        | Action::Place {
            source,
            destination,
            ..
        } => player_container(source) && player_container(destination),
        Action::Swap { slot1, slot2 } => player_container(slot1) && player_container(slot2),
        Action::Drop { source, .. }
        | Action::Destroy { source, .. }
        | Action::Consume { source, .. } => player_container(source),
        _ => false,
    })
}

fn player_slot(player: &Player, slot: &dyn Slot) -> Option<usize> {
    let inventory: Arc<dyn Inventory> = player.inventory.clone();
    if !Arc::ptr_eq(&inventory, &slot.get_inventory()) {
        return None;
    }
    match slot.get_index() {
        index @ 0..9 => Some(36 + index),
        index @ 9..36 => Some(index),
        index @ 36..40 => Some(44 - index),
        40 => Some(45),
        _ => None,
    }
}

/// 크리에이티브 카탈로그의 Base64 Bedrock 디스크 NBT를 복원한다.
pub fn decode_bedrock_creative_nbt(nbt_b64: &str) -> sculith_nbt::Nbt {
    if nbt_b64.is_empty() {
        return sculith_nbt::Nbt::default();
    }
    let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(nbt_b64) else {
        return sculith_nbt::Nbt::default();
    };
    let mut cursor = Cursor::new(bytes.as_slice());
    let mut reader = sculith_nbt::deserializer::NbtReadHelperBedrockDisk::new(&mut cursor);
    sculith_nbt::Nbt::read(&mut reader).unwrap_or_default()
}

#[must_use]
pub fn creative_item(
    entry: &sculith_data::bedrock_creative::CreativeEntry,
    legacy: bool,
) -> Option<&'static Item> {
    // Both advertising an entry and fulfilling its network ID must use the
    // same rules. Freezing potions (47, 48) and their arrows arrived in 26.70.
    if legacy
        && ((bedrock::uses_potion_aux(entry.item_id) && entry.item_aux_value >= 47)
            || (entry.item_id == sculith_data::item::BedrockItem::ARROW.id
                && entry.item_aux_value >= 48))
    {
        return None;
    }
    let item = if bedrock::is_tipped_arrow(entry.item_id, entry.item_aux_value) {
        &Item::TIPPED_ARROW
    } else {
        JavaToBedrockItemMapping::from_bedrock(entry.item_id, entry.item_aux_value)?.java_item
    };
    // The generated vanilla mapping falls back to the base horn for unknown aux.
    // Advertise only variants that the server can actually grant.
    if item == &Item::GOAT_HORN && goat_horn_from_aux(entry.item_aux_value).is_none() {
        return None;
    }
    (!legacy || item.java_26_3_id() == item.id).then_some(item)
}

fn creative_stack(network_id: u32, legacy: bool) -> Option<ItemStack> {
    let index = network_id.checked_sub(1)? as usize;
    let entry = sculith_data::bedrock_creative::CREATIVE_ENTRIES.get(index)?;
    let item = creative_item(entry, legacy)?;
    let contents = potion_contents_from_bedrock(entry.item_id, entry.item_aux_value);
    let limit = ItemStack::static_new_java(1, item).get_max_stack_size();
    let mut stack = ItemStack::new(limit, item);
    if item == &Item::MAP {
        stack.set_map_tracking(entry.item_aux_value == 2);
    } else if item == &Item::GOAT_HORN {
        stack.set_data_component(goat_horn_from_aux(entry.item_aux_value)?);
    }
    if let Some(contents) = contents {
        stack.set_data_component(contents);
    }
    if !entry.nbt_b64.is_empty() {
        let nbt = decode_bedrock_creative_nbt(entry.nbt_b64);
        let enchantments = bedrock::enchantments_from_nbt(&nbt);
        if !enchantments.is_empty() {
            if item.id == Item::ENCHANTED_BOOK.id {
                stack.set_data_component(StoredEnchantmentsImpl {
                    enchantment: Cow::Owned(enchantments),
                });
            } else {
                stack.set_data_component(EnchantmentsImpl {
                    enchantment: Cow::Owned(enchantments),
                });
            }
        }
    }
    Some(stack)
}

impl InventoryPlan {
    fn prepare(
        player: &Arc<Player>,
        request: &ItemStackRequest,
        storage: Option<&StorageContext>,
        manual_craft: bool,
    ) -> Result<Option<Self>, ()> {
        let mode = player.gamemode.load();
        let creative = request
            .actions
            .iter()
            .any(|action| matches!(action, Action::CraftCreative { .. }));
        let screen = player
            .current_screen_handler
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let world = player.world();
        let open_container_pos = player.open_container_pos.load();
        if storage.is_some_and(|context| !context.matches(&screen, &world, open_container_pos)) {
            return Err(());
        }
        let handler = screen
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let grid = manual_craft
            .then(|| CraftGrid::current(&*handler))
            .flatten();
        if manual_craft && grid.is_none() {
            return Ok(None);
        }
        if mode == GameMode::Spectator
            || creative && (manual_craft || mode != GameMode::Creative)
            || !player.can_use_screen(&*handler)
        {
            return Err(());
        }
        let slots = handler.get_behaviour().slots.clone();
        let before: Vec<_> = slots.iter().map(|slot| slot.get_cloned_stack()).collect();
        let cursor = handler.get_behaviour().cursor_stack.clone();
        let cursor_before = cursor
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let (craft, actions) = if let Some(grid) = grid {
            let (id, repetitions, actions) = grid_recipe_actions(&request.actions).ok_or(())?;
            let server = world.server.upgrade().ok_or(())?;
            let inputs = before.get(1..=grid.len()).ok_or(())?;
            let Some(craft) = ManualCraft::prepare(
                grid,
                inputs,
                repetitions,
                Some(server.recipe_manager.as_ref()),
            )?
            else {
                return Ok(None);
            };
            if !server.content.item(craft.output.item) {
                return Err(());
            }
            if id >= recipe::FIRST_DYNAMIC {
                let client = player.client.bedrock().ok_or(())?;
                if !recipe::matches_dynamic_grid(
                    &server.recipe_manager,
                    id,
                    !client.uses_26_70_layout(),
                    inputs,
                    &craft.output,
                    repetitions,
                ) {
                    return Err(());
                }
            }
            (Some(craft), actions)
        } else {
            (None, request.actions.as_slice())
        };
        let mut plan = Self {
            world: Arc::downgrade(&world),
            mode,
            creative,
            clicked_slot: craft.as_ref().map(|_| 0),
            created: craft
                .as_ref()
                .map_or_else(|| ItemStack::EMPTY.clone(), |c| c.output.clone()),
            craft,
            cartography: None,
            smithing: None,
            cursor_placement: false,
            click: None,
            screen: Arc::downgrade(&screen),
            open_container_pos,
            slots,
            after: before.clone(),
            before,
            cursor,
            cursor_after: cursor_before.clone(),
            cursor_before,
            updates: Vec::new(),
            drops: Vec::new(),
            destroyed: Vec::new(),
        };
        plan.resolve(player, &*handler, request.request_id.0, actions)?;
        Ok(Some(plan))
    }

    fn resolve(
        &mut self,
        player: &Arc<Player>,
        handler: &dyn ScreenHandler,
        request_id: i32,
        actions: &[Action],
    ) -> Result<(), ()> {
        if let Some(table) = handler
            .as_any()
            .downcast_ref::<SmithingTableScreenHandler>()
        {
            self.apply_smithing(player, table, actions)?;
        } else if let Some(table) = handler
            .as_any()
            .downcast_ref::<CartographyTableScreenHandler>()
        {
            self.apply_cartography(player, table, request_id, actions)?;
        } else {
            self.apply(player, handler, actions)?;
        }
        if let Some(craft) = &self.craft
            && (!self.created.is_empty() || craft.remaining_inputs.iter().any(|&count| count != 0))
        {
            return Err(());
        }
        if !self.creative && (!actions.is_empty() || self.craft.is_some()) {
            self.click = Some(self.click_event(player, handler)?);
        }
        Ok(())
    }

    fn click_event(
        &self,
        player: &Arc<Player>,
        handler: &dyn ScreenHandler,
    ) -> Result<InventoryClickEvent, ()> {
        let (slot, clicked) = match self.clicked_slot {
            Some(index) => (
                i16::try_from(index).map_err(|_| ())?,
                Some(self.before[index].clone()),
            ),
            None => (SLOT_INDEX_OUTSIDE, None),
        };
        Ok(InventoryClickEvent::new(
            player,
            handler.window_type(),
            ClickType::Unknown,
            slot,
            slot,
            clicked,
            Some(self.cursor_before.clone()),
            -1,
        ))
    }

    fn apply(
        &mut self,
        player: &Player,
        handler: &dyn ScreenHandler,
        actions: &[Action],
    ) -> Result<(), ()> {
        let mut created = false;
        for action in actions {
            match action {
                Action::CraftCreative {
                    creative_item_id, ..
                } => {
                    if created {
                        return Err(());
                    }
                    let legacy = player
                        .client
                        .bedrock()
                        .is_some_and(|client| !client.uses_26_70_layout());
                    self.created = creative_stack(creative_item_id.0, legacy).ok_or(())?;
                    let server = player.world().server.upgrade().ok_or(())?;
                    if !server.content.item(self.created.item) {
                        return Err(());
                    }
                    created = true;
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
                    self.transfer(player, handler, *count, source, destination)?;
                }
                Action::Swap { slot1, slot2 } => {
                    let a = self.target(player, handler, slot1)?;
                    let b = self.target(player, handler, slot2)?;
                    if a == Target::Created || b == Target::Created {
                        return Err(());
                    }
                    let first = self.get(a);
                    let second = self.get(b);
                    self.can_take(player, a)?;
                    self.can_take(player, b)?;
                    self.can_put(handler, a, &second)?;
                    self.can_put(handler, b, &first)?;
                    self.put(a, second, slot1);
                    self.put(b, first, slot2);
                }
                Action::Consume { count, source } if self.craft.is_some() => {
                    let craft = self.craft.as_mut().ok_or(())?;
                    let index = craft.input(handler, source).ok_or(())?;
                    if *count == 0 || *count > craft.remaining_inputs[index] {
                        return Err(());
                    }
                    craft.remaining_inputs[index] -= *count;
                    let target = Target::Slot(index + 1);
                    let mut stack = self.get(target);
                    stack.decrement(*count);
                    self.put(target, stack, source);
                }
                Action::Destroy { count, source }
                | Action::Consume { count, source }
                | Action::Drop { count, source, .. } => {
                    if (matches!(action, Action::Destroy { .. }) && self.mode != GameMode::Creative)
                        || (matches!(action, Action::Consume { .. }) && !self.creative)
                    {
                        return Err(());
                    }
                    let from = self.target(player, handler, source)?;
                    let mut stack = self.get(from);
                    if *count == 0 || *count > stack.item_count {
                        return Err(());
                    }
                    self.can_take(player, from)?;
                    if matches!(action, Action::Drop { .. }) {
                        self.drops.push(stack.copy_with_count(*count));
                    }
                    stack.decrement(*count);
                    self.put(from, stack, source);
                    if matches!(action, Action::Destroy { .. }) && !self.destroyed.contains(&from) {
                        self.destroyed.push(from);
                    }
                }
                Action::CraftResultsDeprecated { .. } if self.creative || self.craft.is_some() => {}
                Action::Create { .. } if self.creative => {}
                _ => return Err(()),
            }
        }
        Ok(())
    }

    fn transfer(
        &mut self,
        player: &Player,
        handler: &dyn ScreenHandler,
        count: u8,
        source: &SlotInfo,
        destination: &SlotInfo,
    ) -> Result<(), ()> {
        let from = self.target(player, handler, source)?;
        let to = self.target(player, handler, destination)?;
        if to == Target::Created {
            return Err(());
        }
        let mut source_stack = self.get(from);
        if count == 0 || count > source_stack.item_count {
            return Err(());
        }
        if from == to {
            if let Target::Slot(index) = from {
                self.clicked_slot.get_or_insert(index);
            }
            return Ok(());
        }
        let destination_stack = self.get(to);
        // BDS retains a whole stack's network ID on an empty UI slot. A split
        // still gets a new ID so that two independent inputs cannot alias.
        let keep_id = handler.as_any().is::<CartographyTableScreenHandler>()
            || handler.as_any().is::<BeaconScreenHandler>();
        let dest = if keep_id && count == source_stack.item_count && destination_stack.is_empty() {
            source_stack.clone()
        } else {
            merge_stacks(&source_stack, destination_stack, count).ok_or(())?
        };
        self.can_put(handler, to, &dest)?;
        self.can_take(player, from)?;
        self.cursor_placement |= from == Target::Cursor && matches!(to, Target::Slot(_));
        source_stack.decrement(count);
        self.put(from, source_stack, source);
        self.put(to, dest, destination);
        Ok(())
    }

    fn target(
        &self,
        player: &Player,
        handler: &dyn ScreenHandler,
        info: &SlotInfo,
    ) -> Result<Target, ()> {
        let target = self.address(player, handler, info)?;
        // A positive ID refers to an acknowledged stack. Negative IDs can refer
        // to the client's own pending transfers into the beacon or cursor.
        let check_id = handler.as_any().is::<CartographyTableScreenHandler>()
            || (handler.as_any().is::<BeaconScreenHandler>() && info.stack_id > 0);
        if check_id && target != Target::Created && !matches_stack_id(info, &self.get(target)) {
            return Err(());
        }
        Ok(target)
    }
    fn address(
        &self,
        player: &Player,
        handler: &dyn ScreenHandler,
        info: &SlotInfo,
    ) -> Result<Target, ()> {
        if info.container_name.dynamic_id.is_some() {
            return Err(());
        }
        let name = info.container_name.container_name;
        if name == ContainerName::BeaconPayment
            && !self.creative
            && handler.as_any().is::<BeaconScreenHandler>()
        {
            return map_bedrock_container_slot(handler, name, info.slot_id)
                .map(Target::Slot)
                .ok_or(());
        }
        if let Some(index) = cartography::input_index(info)
            && handler.as_any().is::<CartographyTableScreenHandler>()
            && self.cartography.is_none()
            && !self.creative
        {
            return Ok(Target::Slot(index));
        }
        if let Some(index) = smithing::input_index(info)
            && handler.as_any().is::<SmithingTableScreenHandler>()
            && self.smithing.is_none()
            && !self.creative
        {
            return Ok(Target::Slot(index));
        }
        match name {
            ContainerName::CreatedOutput
                if self.creative
                    || self.craft.is_some()
                    || self.smithing.is_some()
                    || self.cartography.is_some() =>
            {
                return Ok(Target::Created);
            }
            ContainerName::Cursor if info.slot_id == 0 => return Ok(Target::Cursor),
            ContainerName::HotBar if info.slot_id >= 9 => return Err(()),
            ContainerName::Inventory
            | ContainerName::CombinedHotBarAndInventory
            | ContainerName::HotBar
            | ContainerName::Armor
            | ContainerName::Offhand => {}
            ContainerName::LevelEntity
                if !self.creative && handler.as_any().is::<GenericContainerScreenHandler>() => {}
            _ => return Err(()),
        }
        let index = map_bedrock_container_slot(handler, name, info.slot_id).ok_or(())?;
        let slot = self.slots.get(index).ok_or(())?;
        if name != ContainerName::LevelEntity {
            player_slot(player, slot.as_ref()).ok_or(())?;
        }
        Ok(Target::Slot(index))
    }

    fn get(&self, target: Target) -> ItemStack {
        match target {
            Target::Slot(index) => self.after[index].clone(),
            Target::Cursor => self.cursor_after.clone(),
            Target::Created => self.created.clone(),
        }
    }

    fn can_take(&self, player: &Player, target: Target) -> Result<(), ()> {
        if let Target::Slot(index) = target
            && !self.slots[index].can_take_items(player)
        {
            return Err(());
        }
        Ok(())
    }

    fn can_put(
        &self,
        handler: &dyn ScreenHandler,
        target: Target,
        stack: &ItemStack,
    ) -> Result<(), ()> {
        if let Target::Slot(index) = target
            && handler.as_any().is::<CartographyTableScreenHandler>()
            && cartography::extra_input(index, stack)
        {
            return stack_fits(None, stack).then_some(()).ok_or(());
        }

        let slot = match target {
            Target::Slot(index) => Some(self.slots[index].as_ref()),
            _ => None,
        };
        stack_fits(slot, stack).then_some(()).ok_or(())
    }

    fn put(&mut self, target: Target, stack: ItemStack, info: &SlotInfo) {
        if let Target::Slot(index) = target {
            self.clicked_slot.get_or_insert(index);
        }
        let stack = if stack.is_empty() {
            ItemStack::EMPTY.clone()
        } else {
            stack
        };
        match target {
            Target::Slot(index) => self.after[index] = stack.clone(),
            Target::Cursor => self.cursor_after = stack.clone(),
            Target::Created => self.created = stack.clone(),
        }
        record_update(
            &mut self.updates,
            info.container_name.clone(),
            info.slot_id,
            &stack,
        );
    }

    fn authorize(&self, player: &Arc<Player>, dragging: bool) -> bool {
        let Some(server) = self
            .world
            .upgrade()
            .and_then(|world| world.server.upgrade())
        else {
            return false;
        };
        if let Some(event) = &self.click {
            let mut event = event.clone();
            server.plugin_manager.fire_blocking(&server, &mut event);
            if event.cancelled {
                return false;
            }
        }
        if self.creative {
            for (index, stack) in self.after.iter().enumerate() {
                if !same_stack(stack, &self.before[index]) {
                    let Some(slot) = player_slot(player, self.slots[index].as_ref()) else {
                        return false;
                    };
                    if !player.allow_creative_change(slot as i16, stack) {
                        return false;
                    }
                }
            }
            if !same_stack(&self.cursor_before, &self.cursor_after)
                && !player.allow_creative_change(-1, &self.cursor_after)
            {
                return false;
            }
        } else {
            let mut event = InventoryInteractEvent::new(player.clone());
            server.plugin_manager.fire_blocking(&server, &mut event);
            if event.cancelled {
                return false;
            }
            if dragging {
                let mut event = InventoryDragEvent::new(player.clone());
                server.plugin_manager.fire_blocking(&server, &mut event);
                if event.cancelled {
                    return false;
                }
            }
            if let Some(output) = self
                .craft
                .as_ref()
                .map(|craft| &craft.output)
                .or_else(|| self.cartography.map(|_| &self.before[2]))
            {
                let identifier = output.item.registry_key.to_string();
                let mut event = CraftItemEvent::new(player.clone(), identifier.clone());
                let mut prepare = PrepareItemCraftEvent::new(player.clone(), identifier);
                server.plugin_manager.fire_blocking(&server, &mut event);
                server.plugin_manager.fire_blocking(&server, &mut prepare);
                if event.cancelled || prepare.cancelled {
                    return false;
                }
            }
            if let Some(output) = &self.smithing
                && !player.allow_smithing(&server, output)
            {
                return false;
            }
            // Destroy has no CraftCreative action, but still sets a creative slot.
            for target in &self.destroyed {
                let slot = match *target {
                    Target::Slot(index) => {
                        let Some(slot) = player_slot(player, self.slots[index].as_ref()) else {
                            return false;
                        };
                        slot as i16
                    }
                    Target::Cursor => -1,
                    Target::Created => return false,
                };
                if !player.allow_creative_change(slot, &self.get(*target)) {
                    return false;
                }
            }
        }
        for stack in &self.drops {
            if self.creative && !player.allow_creative_change(-1, stack) {
                return false;
            }
            let mut event = PlayerDropItemEvent::new(
                player.clone(),
                stack.item.registry_key.to_string(),
                stack.item_count,
            );
            server.plugin_manager.fire_blocking(&server, &mut event);
            if event.cancelled {
                return false;
            }
        }
        true
    }

    fn slots_current(&self, player: &Player, handler: &dyn ScreenHandler) -> bool {
        let cartography = handler.as_any().is::<CartographyTableScreenHandler>();
        if self.cartography.is_some()
            && (!cartography
                || !cartography::result(player, &self.before[0], &self.before[1])
                    .is_some_and(|result| result.are_equal(&self.before[2])))
        {
            return false;
        }
        let smithing = handler
            .as_any()
            .downcast_ref::<SmithingTableScreenHandler>();
        if let Some(result) = &self.smithing
            && !smithing
                .and_then(|table| {
                    table.result_for(&self.before[0], &self.before[1], &self.before[2])
                })
                .is_some_and(|current| current.are_equal(result))
        {
            return false;
        }
        for (index, before) in self.before.iter().enumerate() {
            let recipe_input = (smithing.is_some() && index < 4)
                || (cartography && index < 3)
                || self
                    .craft
                    .as_ref()
                    .is_some_and(|c| (1..=c.grid.len()).contains(&index));
            if (recipe_input || !same_stack(before, &self.after[index]))
                && (!Arc::ptr_eq(&self.slots[index], &handler.get_behaviour().slots[index])
                    || !same_stack(before, &self.slots[index].get_cloned_stack()))
            {
                return false;
            }
        }
        true
    }

    fn commit(&self, player: &Arc<Player>, checkpoint_required: bool) -> InventoryCommit {
        self.commit_with_drop(player, checkpoint_required, None)
    }

    // A craft listener can unregister the matched recipe without changing any inputs.
    fn craft_current(&self, world: &World) -> bool {
        self.craft.as_ref().is_none_or(|craft| {
            world
                .server
                .upgrade()
                .is_some_and(|server| craft.recipe_current(server.recipe_manager.as_ref()))
        })
    }

    fn commit_with_drop(
        &self,
        player: &Arc<Player>,
        checkpoint_required: bool,
        dropped: Option<&mut ItemStack>,
    ) -> InventoryCommit {
        let current = player
            .current_screen_handler
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let world = player.world();
        if !std::ptr::addr_eq(Arc::as_ptr(&current), self.screen.as_ptr())
            || !std::ptr::eq(world.as_ref(), self.world.as_ptr())
            || player.gamemode.load() != self.mode
            || player.open_container_pos.load() != self.open_container_pos
        {
            return InventoryCommit::Rejected;
        }
        let mut handler = current
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if handler.get_behaviour().slots.len() != self.slots.len()
            || !player.can_use_screen(&*handler)
        {
            return InventoryCommit::Rejected;
        }
        if !self.slots_current(player, &*handler) {
            return InventoryCommit::Rejected;
        }
        let cursor_changed = !same_stack(&self.cursor_before, &self.cursor_after);
        if cursor_changed && !Arc::ptr_eq(&self.cursor, &handler.get_behaviour().cursor_stack) {
            return InventoryCommit::Rejected;
        }
        let mut cursor = cursor_changed.then(|| {
            self.cursor
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
        });
        if let Some(cursor) = &cursor
            && !same_stack(cursor, &self.cursor_before)
        {
            return InventoryCommit::Rejected;
        }
        let transfer = if self.drops.is_empty()
            && self.crosses_storage_boundaries(&*handler, cursor_changed)
            && let Some(server) = world.server.upgrade()
        {
            match server.prepare_storage_transfer(player, &*handler) {
                Ok(transfer) => transfer,
                Err(StorageTransferError::Busy) => return InventoryCommit::Busy,
                Err(StorageTransferError::StaleContainer) => {
                    drop(cursor);
                    drop(handler);
                    // Closing the screen reacquires the active handler lock.
                    drop(current);
                    player.close_handled_screen();
                    return InventoryCommit::Rejected;
                }
            }
        } else {
            None
        };
        // A parked request already needed a checkpoint. Its original backing storage
        // may have been detached or disabled while it was waiting.
        if checkpoint_required && transfer.is_none() {
            return InventoryCommit::Rejected;
        }
        if !self.craft_current(&world) {
            return InventoryCommit::Rejected;
        }
        let Ok(resolved) = self.finish_map(player.as_ref(), dropped) else {
            return InventoryCommit::Rejected;
        };
        let finalized = |target: Target, fallback: &ItemStack| {
            resolved
                .as_ref()
                .filter(|(at, _)| *at == target)
                .map_or_else(|| fallback.clone(), |(_, stack)| stack.clone())
        };
        for (index, after) in self.after.iter().enumerate() {
            if !same_stack(&self.before[index], after) {
                let after = finalized(Target::Slot(index), after);
                self.slots[index].set_stack(after.clone());
                handler.set_received_stack(index, after);
            }
        }
        if let Some(table) = handler
            .as_any()
            .downcast_ref::<CartographyTableScreenHandler>()
        {
            cartography::refresh(table, player.as_ref());
        }
        if let Some(table) = handler
            .as_any()
            .downcast_ref::<SmithingTableScreenHandler>()
            && (0..3).any(|i| !same_stack(&self.before[i], &self.after[i]))
        {
            table.update_output();
        }
        if let Some(cursor) = &mut cursor {
            **cursor = finalized(Target::Cursor, &self.cursor_after);
        }
        if let Some(transfer) = transfer {
            transfer.record();
        }
        InventoryCommit::Applied
    }

    fn crosses_storage_boundaries(
        &self,
        handler: &dyn ScreenHandler,
        cursor_changed: bool,
    ) -> bool {
        let Some(storage) = handler
            .as_any()
            .downcast_ref::<GenericContainerScreenHandler>()
        else {
            return false;
        };
        let count = storage.inventory.size();
        if count > self.before.len() {
            return false;
        }
        let changed = |range: std::ops::Range<usize>| {
            self.before[range.clone()]
                .iter()
                .zip(&self.after[range])
                .any(|(before, after)| !same_stack(before, after))
        };
        if changed(0..count) && (cursor_changed || changed(count..self.before.len())) {
            return true;
        }
        storage
            .inventory
            .as_any()
            .downcast_ref::<DoubleInventory>()
            .is_some_and(|inventory| {
                let split = inventory.halves()[0].size();
                changed(0..split) && changed(split..count)
            })
    }

    fn execute(
        mut self,
        player: &Arc<Player>,
        dragging: bool,
        retry_until: Option<Instant>,
    ) -> Result<Option<Vec<SlotUpdate>>, Box<Self>> {
        let outcome = if self.authorize(player, dragging)
            && (retry_until.is_none() || can_resume_storage_request(player))
        {
            if self.cartography == Some(Target::Created)
                && let [output] = self.drops.as_slice()
            {
                if player.try_drop_cartography(output, || {
                    let mut resolved = output.clone();
                    (self.commit_with_drop(player, false, Some(&mut resolved))
                        == InventoryCommit::Applied)
                        .then_some(resolved)
                }) {
                    self.drops.clear();
                    InventoryCommit::Applied
                } else {
                    InventoryCommit::Rejected
                }
            } else if self.smithing.is_some()
                && let [output] = self.drops.as_slice()
            {
                if player.try_drop_smithing(output, || {
                    self.commit(player, false) == InventoryCommit::Applied
                }) {
                    self.drops.clear();
                    InventoryCommit::Applied
                } else {
                    InventoryCommit::Rejected
                }
            } else {
                self.commit(player, false)
            }
        } else {
            InventoryCommit::Rejected
        };
        if outcome == InventoryCommit::Busy
            && retry_until.is_some_and(|deadline| Instant::now() < deadline)
        {
            // The event holds the player, which owns the connection and its queued request.
            self.click = None;
            return Err(Box::new(self));
        }
        Ok(self.finish(player, outcome == InventoryCommit::Applied))
    }

    fn finish(self, player: &Arc<Player>, accepted: bool) -> Option<Vec<SlotUpdate>> {
        for (index, before) in self.before.iter().enumerate() {
            let current = self.slots[index].get_cloned_stack();
            if !before.are_equal(&current)
                && let Some(slot) = player_slot(player, self.slots[index].as_ref())
            {
                player.sync_screen_slot_equipment(slot, &current);
            }
        }
        if !accepted {
            return None;
        }
        if let Some(craft) = &self.craft {
            player.increment_stat(
                StatisticCategory::Crafted,
                i32::from(craft.output.item.id),
                i32::from(craft.output.item_count),
            );
            player.on_recipe_crafted(&craft.output);
        }
        if self.cartography.is_some() {
            record_cartography(player.as_ref(), &self.before[2]);
        }
        if let Some(output) = &self.smithing {
            record_smithing(player.as_ref(), output);
        }
        for stack in self.drops {
            player.drop_item(stack);
        }
        Some(self.updates)
    }
}

pub(super) fn can_resume_storage_request(player: &Player) -> bool {
    player.has_client_loaded()
        && player.has_stable_world_membership()
        && !player.living_entity.is_dead_or_dying()
}

impl BedrockClient {
    pub(super) fn matches_item_type_and_count(
        &self,
        desc: &NetworkItemDescriptor,
        stack: &ItemStack,
    ) -> bool {
        if stack.is_empty() {
            return desc.id.0 == 0 || desc.stack_size == 0;
        }
        // Client NBT and runtime state never replace data on the server's stack.
        let expected = NetworkItemDescriptor::for_protocol(stack, !self.uses_26_70_layout());
        desc.id == expected.id
            && desc.aux_value == expected.aux_value
            && desc.stack_size == expected.stack_size
    }

    pub(super) fn encode_personal_crafting_input(
        &self,
        index: usize,
        stack: &ItemStack,
    ) -> std::io::Result<Bytes> {
        self.serialize_inventory_slot(
            (
                CURSOR_SLOT.0,
                ContainerName::CraftingInput,
                u32::from(CraftGrid::PERSONAL.first_slot) + index as u32,
            ),
            stack,
        )
    }

    pub(super) fn encode_personal_inventory<'a>(
        &self,
        inventory: &PlayerInventory,
        equipment: &EntityEquipment,
        slots: impl Iterator<Item = &'a ItemStack>,
        cursor: &ItemStack,
    ) -> Option<Vec<Bytes>> {
        let content = self
            .serialize_packet(&inventory_content_packet(
                WINDOW_ID_INVENTORY as u32,
                ContainerName::Inventory,
                slots.map(|stack| self.inventory_stack(stack)).collect(),
            ))
            .ok()?;
        let cursor_packet = self.serialize_inventory_slot(CURSOR_SLOT, cursor).ok()?;
        let mut packets = vec![content, cursor_packet];
        for index in PlayerInventory::MAIN_SIZE..=PlayerInventory::OFF_HAND_SLOT {
            let stack = inventory
                .equipment_slots
                .get(&index)
                .map_or_else(|| ItemStack::EMPTY.clone(), |slot| equipment.get(slot));
            packets.push(self.encode_player_inventory_slot(index, &stack)?);
        }
        Some(packets)
    }

    fn encode_regional_inventory_reply(
        &self,
        request_id: VarInt,
        plan: &mut RegionalInventoryPlan,
        contents: PersonalInventoryContents<'_>,
        inventory: &PlayerInventory,
        equipment: &EntityEquipment,
    ) -> Option<(Bytes, Vec<Bytes>)> {
        let after = |target: PersonalSlot| target.stack(contents, &plan.changes);
        let response = self
            .serialize_packet(&CItemStackResponse {
                responses: vec![build_stack_response(
                    request_id,
                    0,
                    std::mem::take(&mut plan.updates),
                )],
            })
            .ok()?;
        let mut packets = self.encode_personal_inventory(
            inventory,
            equipment,
            (0..PlayerInventory::MAIN_SIZE).map(|index| after(PersonalSlot::Storage(index))),
            after(PersonalSlot::Cursor),
        )?;
        if plan.crafted.is_some() {
            for index in 0..CraftGrid::PERSONAL.len() {
                packets.push(
                    self.encode_personal_crafting_input(
                        index,
                        after(PersonalSlot::Crafting(index)),
                    )
                    .ok()?,
                );
            }
        }
        Some((response, packets))
    }

    pub(in crate::net::bedrock) const fn can_route_inventory(packet: &RawPacket) -> bool {
        packet.id == SItemStackRequest::PACKET_ID
            && packet.payload.len() <= REGIONAL_INVENTORY_BYTES
    }

    pub(super) fn inventory_request_can_run_on_region(
        &self,
        player: &Player,
        server: &Server,
    ) -> bool {
        let plugins = &server.plugin_manager;
        player.has_client_loaded()
            && !player.living_entity.is_dead_or_dying()
            && !server.stop_token.is_cancelled()
            && !server.tick_rate_manager.is_frozen()
            && !plugins.has_handlers::<InventoryClickEvent>()
            && !plugins.has_handlers::<InventoryInteractEvent>()
            && !plugins.has_handlers::<BedrockConnectionPacketSentEvent>()
            && self.cursor_drag.try_lock().is_ok_and(|drag| drag.is_none())
            // A full inventory refresh can toggle shield blocking. Keep that
            // side effect on the world when it can change the player's state.
            && !player.living_entity.entity.is_sneaking()
            && player.living_entity.item_in_use.try_lock().is_ok_and(|active| {
                active.as_ref().is_none_or(|stack| stack.get_data_component::<BlocksAttacksImpl>().is_none())
            })
    }

    pub(in crate::net::bedrock) fn try_regional_inventory_request(
        &self,
        player: &Player,
        server: &Server,
        packet: &RawPacket,
        owns_player: impl FnOnce() -> bool,
    ) -> Option<()> {
        if !Self::can_route_inventory(packet) {
            return None;
        }
        let mut payload = packet.payload.as_ref();
        let packet = self
            .read_input(|| SItemStackRequest::read(&mut payload))
            .ok()?;
        let [request] = packet.requests.as_slice() else {
            return None;
        };
        if !payload.is_empty() {
            return None;
        }
        self.try_apply_regional_inventory_request(player, server, request, owns_player)
    }

    #[expect(
        clippy::too_many_lines,
        reason = "Inventory and equipment guards span preparation, commit and publication"
    )]
    pub(in crate::net::bedrock) fn try_apply_regional_inventory_request(
        &self,
        player: &Player,
        server: &Server,
        request: &ItemStackRequest,
        owns_player: impl FnOnce() -> bool,
    ) -> Option<()> {
        let mode = player.gamemode.load();
        if !request.filter_strings.is_empty() || mode == GameMode::Spectator {
            return None;
        }
        let _inventory_edit = player.try_regional_inventory_edit()?;
        if !self.inventory_request_can_run_on_region(player, server) {
            return None;
        }
        let current = player.current_screen_handler.try_lock().ok()?;
        if !std::ptr::addr_eq(
            Arc::as_ptr(&current),
            Arc::as_ptr(&player.player_screen_handler),
        ) {
            return None;
        }
        let mut handler_guard = current.try_lock().ok()?;
        let handler = handler_guard
            .as_any_mut()
            .downcast_mut::<PlayerScreenHandler>()?;
        if !handler.can_use(player) {
            return None;
        }
        // Player checkpoints take these locks in the same order, so they see
        // the stacks before the move or after it, including the cursor.
        let cursor = handler.get_behaviour().cursor_stack.clone();
        let mut cursor = cursor.try_lock().ok()?;
        let mut crafting = handler.try_crafting_inputs()?;
        let mut main = player.inventory.main_inventory.try_write().ok()?;
        let equipment = player.inventory.entity_equipment.try_lock().ok()?;
        let inventory = PersonalInventoryContents {
            main: &main,
            crafting: &crafting,
            cursor: &cursor,
        };
        let Ok(plan) = self.check_input(|| {
            RegionalInventoryPlan::prepare_request(request, handler, inventory, server)
        }) else {
            return Some(());
        };
        let mut plan = plan?;
        let mut craft_accounting = if let Some(output) = &plan.crafted {
            let advancements = player.advancements.try_lock().ok()?;
            if advancements.has_crafting_listener(
                output.item.registry_key,
                (0..PlayerInventory::MAIN_SIZE)
                    .map(|index| PersonalSlot::Storage(index).stack(inventory, &plan.changes)),
                equipment.equipment.values(),
            ) {
                return None;
            }
            Some((advancements, player.stats.try_lock().ok()?))
        } else {
            None
        };
        let (response, packets) = self.encode_regional_inventory_reply(
            request.request_id,
            &mut plan,
            inventory,
            &player.inventory,
            &equipment,
        )?;

        let selected = player.inventory.get_selected_slot();
        let hand = PersonalSlot::Storage(usize::from(selected));
        let held = hand.stack(inventory, &[]);
        let hand_change = plan.changes.iter().find_map(|(target, next)| {
            (*target == hand && !same_stack(held, next)).then(|| (held.clone(), next.clone()))
        });
        let commit = || {
            if player.gamemode.load() != mode
                || player.inventory.get_selected_slot() != selected
                || !player.has_stable_world_membership()
                || !owns_player()
            {
                return None;
            }
            let inventory_changed = plan.apply(&mut main, &mut crafting, &mut cursor);
            if let (Some(output), Some((_, stats))) = (&plan.crafted, &mut craft_accounting) {
                stats.increment(
                    StatisticCategory::Crafted,
                    i32::from(output.item.id),
                    i32::from(output.item_count),
                );
            } else if inventory_changed {
                player.inventory_changed.store(true, Relaxed);
            }
            Some(())
        };
        if let Some((held, next)) = hand_change {
            // Item use tracks stack identity even when viewers would see the same item.
            let publish_equipment = !held.are_equal(&next);
            self.commit_regional_main_hand(
                player,
                server,
                &held,
                &next,
                publish_equipment,
                commit,
            )?;
        } else {
            commit()?;
        }
        drop(crafting);
        for (target, stack) in plan.changes {
            if let Some(index) = target.screen_index(handler) {
                handler.set_received_stack(index, stack);
            }
        }
        for packet in std::iter::once(response).chain(packets) {
            if !self.try_enqueue_packet_data_unobserved(packet) {
                break;
            }
        }
        tracing::trace!(player = %player.gameprofile.name, request_id = request.request_id.0, crafted = plan.crafted.is_some(), "Completed Bedrock inventory request on its region");
        Some(())
    }

    pub(in crate::net::bedrock) fn handle_cursor_drag(
        &self,
        player: &Player,
        packet: &SCursorItemDrag,
    ) {
        match packet.state {
            CURSOR_ITEM_DRAG_START => {
                let screen = player
                    .current_screen_handler
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone();
                let world = player.world();
                *self
                    .cursor_drag
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(CursorDrag {
                    screen: Arc::downgrade(&screen),
                    world: Arc::downgrade(&world),
                });
            }
            CURSOR_ITEM_DRAG_STOP => self.clear_cursor_drag(),
            _ => {}
        }
    }

    pub(crate) fn clear_cursor_drag(&self) {
        *self
            .cursor_drag
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    }

    pub(super) fn handle_inventory_request(
        &self,
        player: &Arc<Player>,
        request: &ItemStackRequest,
        storage: Option<&StorageContext>,
        retry_until: Option<Instant>,
    ) -> Option<WaitingStorageRequest> {
        let plan = self
            .check_input(|| InventoryPlan::prepare(player, request, storage, false))
            .ok()?;
        let outcome = plan.ok().flatten().map_or(Ok(None), |plan| {
            let dragging = plan.cursor_placement
                && !plan.creative
                && self
                    .cursor_drag
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .as_ref()
                    .is_some_and(|drag| {
                        std::ptr::addr_eq(drag.screen.as_ptr(), plan.screen.as_ptr())
                            && drag.world.ptr_eq(&plan.world)
                    });
            plan.execute(player, dragging, retry_until)
        });
        match outcome {
            Ok(updates) => {
                self.finish_inventory_request(player, request.request_id, updates);
                None
            }
            Err(plan) => Some(WaitingStorageRequest {
                request_id: request.request_id,
                plan,
            }),
        }
    }

    pub(super) fn finish_waiting_inventory_request(
        &self,
        player: &Arc<Player>,
        waiting: WaitingStorageRequest,
    ) {
        self.finish_inventory_request(
            player,
            waiting.request_id,
            waiting.plan.finish(player, true),
        );
    }

    fn finish_inventory_request(
        &self,
        player: &Arc<Player>,
        request_id: VarInt,
        updates: Option<Vec<SlotUpdate>>,
    ) {
        let (status, updates) = updates.map_or_else(|| (1, Vec::new()), |updates| (0, updates));
        self.try_enqueue_client_packet(&CItemStackResponse {
            responses: vec![build_stack_response(request_id, status, updates)],
        });
        self.resend_player_inventory(player);
    }

    pub(super) fn handle_manual_craft(
        &self,
        player: &Arc<Player>,
        request: &ItemStackRequest,
    ) -> bool {
        let Ok(plan) = self.check_input(|| InventoryPlan::prepare(player, request, None, true))
        else {
            return true;
        };
        let result = match plan {
            Ok(Some(plan)) => plan.execute(player, false, None).ok().flatten(),
            Ok(None) => return false,
            Err(()) => None,
        };
        let (status, updates) = result.map_or_else(|| (1, Vec::new()), |updates| (0, updates));
        self.try_enqueue_client_packet(&CItemStackResponse {
            responses: vec![build_stack_response(request.request_id, status, updates)],
        });
        self.resend_player_inventory(player);
        let screen = player
            .current_screen_handler
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let handler = screen
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(grid) = CraftGrid::current(&*handler) {
            for (index, slot) in handler
                .get_behaviour()
                .slots
                .iter()
                .skip(1)
                .take(grid.len())
                .enumerate()
            {
                self.try_enqueue_client_packet(&CInventorySlot {
                    container_id: VarUInt(124),
                    slot: VarUInt(u32::from(grid.first_slot) + index as u32),
                    full_container_name: Some(FullContainerName {
                        container_name: ContainerName::CraftingInput,
                        dynamic_id: None,
                    }),
                    storage_item: None,
                    item: self.inventory_stack(&slot.get_cloned_stack()),
                });
            }
        }
        true
    }

    pub(super) fn apply_legacy_inventory_drop(
        &self,
        player: &Arc<Player>,
        actions: &[InventoryAction],
    ) -> Option<Vec<SlotUpdate>> {
        let [first, second] = actions else {
            return None;
        };
        let (source, dropped) = match (
            InventoryActionSource::from(first.source_type),
            InventoryActionSource::from(second.source_type),
        ) {
            (InventoryActionSource::Container, InventoryActionSource::World) => (first, second),
            (InventoryActionSource::World, InventoryActionSource::Container) => (second, first),
            _ => return None,
        };
        if source.window_id != Some(WINDOW_ID_INVENTORY)
            || source.inventory_slot >= 36
            || dropped.inventory_slot != 0
            || (dropped.old_item.id.0 != 0 && dropped.old_item.stack_size != 0)
        {
            return None;
        }
        let count = u8::try_from(dropped.new_item.stack_size).ok()?;
        let slot = source.inventory_slot as u8;
        let request = ItemStackRequest {
            request_id: VarInt(0),
            actions: vec![Action::Drop {
                count,
                source: SlotInfo {
                    container_name: FullContainerName {
                        container_name: ContainerName::Inventory,
                        dynamic_id: None,
                    },
                    slot_id: slot,
                    stack_id: 0,
                },
                randomly: false,
            }],
            filter_strings: Vec::new(),
            filter_cause: 0,
        };
        let prepared = self
            .check_input(|| InventoryPlan::prepare(player, &request, None, false))
            .ok()?;
        let mut plan = prepared.ok()??;
        // Legacy hotbar drops do not carry an inventory click gesture.
        plan.click = None;
        let screen_slot = if slot < 9 {
            usize::from(slot) + 36
        } else {
            usize::from(slot)
        };
        let index = plan
            .slots
            .iter()
            .position(|slot| player_slot(player, slot.as_ref()) == Some(screen_slot))?;
        let actual = &plan.before[index];
        let remaining = actual.copy_with_count(actual.item_count.checked_sub(count)?);
        if !self.matches_item_type_and_count(&source.old_item, actual)
            || !self.matches_item_type_and_count(&source.new_item, &remaining)
            || !self.matches_item_type_and_count(&dropped.new_item, &actual.copy_with_count(count))
        {
            return None;
        }
        plan.execute(player, false, None).ok().flatten()
    }

    pub(super) fn resend_player_inventory(&self, player: &Player) {
        let slots = player
            .inventory
            .main_inventory
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .map(|stack| self.inventory_stack(stack))
            .collect();
        let current = player
            .current_screen_handler
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let (cursor, storage, workstation) = {
            let handler = current
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let behaviour = handler.get_behaviour();
            let storage = handler
                .as_any()
                .is::<GenericContainerScreenHandler>()
                .then(|| {
                    let count = behaviour
                        .slots
                        .len()
                        .saturating_sub(PlayerInventory::MAIN_SIZE);
                    (
                        behaviour.sync_id,
                        behaviour.slots[..count]
                            .iter()
                            .map(|slot| self.inventory_stack(&slot.get_cloned_stack()))
                            .collect(),
                    )
                });
            let inputs = if handler.as_any().is::<SmithingTableScreenHandler>() {
                &SMITHING_INPUTS[..]
            } else if handler.as_any().is::<BeaconScreenHandler>() {
                &[(ContainerName::BeaconPayment, BEACON_PAYMENT_SLOT)]
            } else if let Some(table) = handler
                .as_any()
                .downcast_ref::<CartographyTableScreenHandler>()
            {
                cartography::refresh(table, player);
                &CARTOGRAPHY_INPUTS[..]
            } else {
                &[]
            };
            let workstation: Vec<_> = inputs
                .iter()
                .enumerate()
                .map(|(i, &addr)| (addr, behaviour.slots[i].get_cloned_stack()))
                .collect();
            (behaviour.cursor_stack.clone(), storage, workstation)
        };
        let cursor = cursor
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let equipment: Vec<_> = (36..=40)
            .filter_map(|index| {
                super::bedrock_player_inventory_slot(index)
                    .map(|target| (target, player.inventory.get_slot(index)))
            })
            .collect();
        self.try_enqueue_client_packet(&inventory_content_packet(
            WINDOW_ID_INVENTORY as u32,
            ContainerName::Inventory,
            slots,
        ));
        if let Some((window, slots)) = storage {
            self.try_enqueue_client_packet(&inventory_content_packet(
                u32::from(window),
                ContainerName::LevelEntity,
                slots,
            ));
        }
        for ((name, slot), stack) in workstation {
            super::send_bedrock_inventory_slot(
                self,
                (CURSOR_SLOT.0, name, u32::from(slot)),
                &stack,
            );
        }
        super::send_bedrock_cursor_stack(self, &cursor);
        for (target, stack) in equipment {
            super::send_bedrock_inventory_slot(self, target, &stack);
        }
        player.update_bedrock_shield_sneaking();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sculith_data::{
        data_component_impl::PotionDurationScaleImpl, effect::StatusEffect, item::BedrockItem,
    };
    use sculith_inventory::{build_equipment_slots, entity_equipment::EntityEquipment};

    #[test]
    fn crafted_counts_reject_overflow_before_any_ingredients_are_taken() {
        let mut output = ItemStack::new(8, &Item::DIAMOND);
        output.set_custom_name("Festival token".to_owned());
        assert_eq!(craft_count(&output, 31), Some(248));
        assert_eq!(craft_count(&output, 32), None);
        assert_eq!(craft_count(&output, 0), None);
        assert_eq!(craft_count(ItemStack::EMPTY, 1), None);
        assert_eq!(output.item_count, 8);
        assert!(output.has_custom_name());
    }

    #[test]
    fn auto_and_manual_grid_requests_share_the_craft_plan() {
        let recipe_id = VarUInt(123);
        for kind in [
            Action::CraftRecipe {
                recipe_id,
                repetitions: 2,
            },
            Action::CraftRecipeAuto {
                recipe_id,
                repetitions: 2,
            },
        ] {
            let actions = [
                kind,
                Action::Consume {
                    count: 2,
                    source: SlotInfo {
                        container_name: FullContainerName {
                            container_name: ContainerName::CraftingInput,
                            dynamic_id: None,
                        },
                        slot_id: 28,
                        stack_id: 4,
                    },
                },
            ];
            assert!(matches!(
                grid_recipe_actions(&actions),
                Some((123, 2, [Action::Consume { count: 2, .. }]))
            ));
            assert!(grid_recipe_actions(&actions[1..]).is_none());
        }
    }

    #[test]
    fn plugin_reload_invalidates_a_staged_craft_even_with_the_same_recipe_id()
    -> Result<(), &'static str> {
        use crate::server::RecipeManager;
        use sculith_data::recipes::RecipeCategoryTypes;
        use sculith_protocol::codec::recipe::{
            DynamicRecipe, OwnedCraftingRecipe, OwnedRecipeIngredient, OwnedRecipeResult,
        };

        let manager = RecipeManager::new();
        let recipe = DynamicRecipe::Crafting(OwnedCraftingRecipe::Shapeless {
            recipe_id: Some("festival:token".into()),
            category: RecipeCategoryTypes::Misc,
            group: None,
            ingredients: vec![OwnedRecipeIngredient::Simple(
                "minecraft:nether_star".into(),
            )],
            result: OwnedRecipeResult::from(&ItemStack::new(1, &Item::DIAMOND)),
        });
        let grid = CraftGrid::PERSONAL;
        let mut inputs = vec![ItemStack::EMPTY.clone(); grid.len()];
        inputs[1] = ItemStack::new(1, &Item::NETHER_STAR);
        let prepare = || ManualCraft::prepare(grid, &inputs, 1, Some(&manager));
        manager.register_plugin_recipes("festival", [recipe.clone()]);
        let staged = prepare().map_err(|()| "denied")?.ok_or("missing craft")?;
        assert!(staged.recipe_current(&manager));
        assert!(manager.remove_plugin_recipes("festival"));
        assert!(!staged.recipe_current(&manager));
        assert!(prepare().is_err());
        manager.register_plugin_recipes("festival", [recipe]);
        assert!(!staged.recipe_current(&manager));
        let fresh = prepare().map_err(|()| "denied")?.ok_or("missing craft")?;
        assert!(fresh.recipe_current(&manager));
        Ok(())
    }

    #[test]
    fn repeated_plugin_crafts_keep_metadata_and_do_not_merge_with_plain_output()
    -> Result<(), &'static str> {
        use crate::server::RecipeManager;
        use sculith_data::recipes::RecipeCategoryTypes;
        use sculith_protocol::codec::recipe::{
            DynamicRecipe, OwnedCraftingRecipe, OwnedRecipeIngredient, OwnedRecipeResult,
        };

        let mut expected = ItemStack::new(2, &Item::DIAMOND);
        expected.set_custom_name("Festival token".to_owned());
        expected.set_custom_data("festival", "round", sculith_nbt::tag::NbtTag::Int(7));
        let manager = RecipeManager::new();
        manager.add_recipe(DynamicRecipe::Crafting(OwnedCraftingRecipe::Shapeless {
            recipe_id: Some("festival:token".into()),
            category: RecipeCategoryTypes::Misc,
            group: None,
            ingredients: vec![OwnedRecipeIngredient::Simple(
                "minecraft:nether_star".into(),
            )],
            result: OwnedRecipeResult::from(&expected),
        }));
        for grid in [
            CraftGrid::PERSONAL,
            CraftGrid {
                width: 3,
                first_slot: 32,
            },
        ] {
            let mut inputs = vec![ItemStack::EMPTY.clone(); grid.len()];
            inputs[1] = ItemStack::new(2, &Item::NETHER_STAR);
            let prepare = |n| ManualCraft::prepare(grid, &inputs, n, Some(&manager));
            assert!(prepare(0).is_err());
            assert!(prepare(3).is_err());
            let plan = prepare(2)
                .map_err(|()| "craft denied")?
                .ok_or("missing plan")?;
            assert_eq!(plan.remaining_inputs[1], 2);
            assert_eq!(plan.output.item_count, 4);
            assert!(plan.output.are_items_and_components_equal(&expected));
            assert_ne!(plan.output.uid, expected.uid);
            assert!(merge_stacks(&plan.output, ItemStack::new(1, &Item::DIAMOND), 4).is_none());
            let merged =
                merge_stacks(&plan.output, expected.clone(), 4).ok_or("named merge refused")?;
            assert_eq!(merged.item_count, 6);
            assert!(merged.are_items_and_components_equal(&expected));
            assert_eq!(merged.uid, expected.uid);
            let next = prepare(1)
                .map_err(|()| "second craft")?
                .ok_or("missing second plan")?;
            assert_ne!(next.output.uid, plan.output.uid);
        }
        Ok(())
    }

    #[test]
    fn creative_ids_require_the_same_layout_as_the_sent_entry() -> std::io::Result<()> {
        use sculith_data::{BlockState, bedrock_creative::CREATIVE_ENTRIES};

        for (item, aux, shared) in [
            (BedrockItem::SCAFFOLDING.id, 0, true),
            (BedrockItem::ICICLE.id, 0, false),
            (BedrockItem::ICE_BALL.id, 0, false),
            (BedrockItem::POTION.id, 46, true),
            (BedrockItem::POTION.id, 47, false),
            (BedrockItem::ARROW.id, 47, true),
            (BedrockItem::ARROW.id, 48, false),
        ] {
            let (index, entry) = CREATIVE_ENTRIES
                .iter()
                .enumerate()
                .find(|(_, e)| e.item_id == item && e.item_aux_value == aux)
                .ok_or_else(|| std::io::Error::other("missing creative entry"))?;
            let id = (index + 1) as u32;
            assert!(creative_stack(id, false).is_some());
            assert_eq!(creative_stack(id, true).is_some(), shared);
            if item == BedrockItem::SCAFFOLDING.id {
                assert_eq!(entry.block_state, 418_442_961);
                assert_eq!(
                    BlockState::legacy_bedrock_network_id(entry.block_state as u32),
                    2_498_125_071
                );
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn creative_goat_horns_use_catalog_variants_and_reject_mismatched_aux()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::net::{PacketRateLimiter, bedrock::nethernet::NetherNetSession};
        use sculith_data::{
            bedrock_creative::CREATIVE_ENTRIES, data_component_impl::InstrumentImpl,
        };

        let address = "127.0.0.1:0".parse()?;
        let client = BedrockClient::new(
            1,
            NetherNetSession::test_session(address).await,
            address,
            Arc::default(),
            PacketRateLimiter::new(false, 0.0, 0.0),
            Weak::new(),
        );
        for protocol in [2225, 2259] {
            client.protocol_version.store(protocol, Relaxed);
            let legacy = protocol == 2225;
            for (aux, name) in [
                "ponder", "sing", "seek", "feel", "admire", "call", "yearn", "dream",
            ]
            .into_iter()
            .enumerate()
            {
                let (index, entry) = CREATIVE_ENTRIES
                    .iter()
                    .enumerate()
                    .find(|(_, entry)| {
                        entry.item_id == BedrockItem::GOAT_HORN.id
                            && entry.item_aux_value == aux as u32
                    })
                    .ok_or("missing horn entry")?;
                let stack =
                    creative_stack((index + 1) as u32, legacy).ok_or("missing creative horn")?;
                assert_eq!((stack.item, stack.item_count), (&Item::GOAT_HORN, 1));
                let tune = stack
                    .get_data_component::<InstrumentImpl>()
                    .ok_or("missing instrument")?;
                assert_eq!(
                    tune.instrument.as_ref(),
                    format!("minecraft:{name}_goat_horn")
                );
                let mut packet = NetworkItemDescriptor::for_protocol(&stack, legacy);
                assert!(client.matches_item_type_and_count(&packet, &stack));
                for bad in [(aux as u32 + 1) % 8, 8, u32::MAX] {
                    packet.aux_value = VarUInt(bad);
                    assert!(!client.matches_item_type_and_count(&packet, &stack));
                }
                for bad in [8, u32::MAX] {
                    let mut invalid = *entry;
                    invalid.item_aux_value = bad;
                    assert!(creative_item(&invalid, legacy).is_none());
                }
            }
        }
        client.close().await;
        Ok(())
    }

    #[test]
    fn creative_bedrock_arrows_keep_their_tipped_effects() -> std::io::Result<()> {
        let arrow = |aux| -> std::io::Result<ItemStack> {
            let index = sculith_data::bedrock_creative::CREATIVE_ENTRIES
                .iter()
                .position(|entry| {
                    entry.item_id == BedrockItem::ARROW.id && entry.item_aux_value == aux
                })
                .ok_or_else(|| std::io::Error::other("creative arrow entry missing"))?;
            creative_stack((index + 1) as u32, false)
                .ok_or_else(|| std::io::Error::other("missing arrow stack"))
        };
        assert_eq!(arrow(0)?.item, &Item::ARROW);
        for (aux, effect, amplifier, duration) in [
            (26, &StatusEffect::POISON, 0, 112),
            (37, &StatusEffect::WITHER, 1, 100),
            (48, &StatusEffect::FREEZING, 0, 112),
            (49, &StatusEffect::FREEZING, 0, 225),
        ] {
            let stack = arrow(aux)?;
            assert_eq!(stack.item, &Item::TIPPED_ARROW);
            assert_eq!(NetworkItemDescriptor::from(&stack).aux_value, VarUInt(aux));
            let scale = stack
                .get_data_component::<PotionDurationScaleImpl>()
                .ok_or_else(|| std::io::Error::other("missing arrow duration scale"))?;
            let effects = crate::item::potion::PotionContents::read_potion_effects(&stack);
            assert_eq!(effects.len(), 1);
            assert_eq!(effects[0].0, effect);
            assert_eq!(effects[0].2, amplifier);
            assert_eq!((effects[0].1 as f32 * scale.scale) as i32, duration);
        }
        Ok(())
    }

    #[test]
    fn creative_bedrock_enchanted_books_keep_stored_enchantments() -> std::io::Result<()> {
        use sculith_data::enchantment::Enchantment;

        let group = sculith_data::bedrock_creative::CREATIVE_GROUPS
            .iter()
            .find(|group| group.name == "itemGroup.name.enchantedBook")
            .ok_or_else(|| std::io::Error::other("missing enchanted book group"))?;
        let group_nbt = decode_bedrock_creative_nbt(group.icon_nbt_b64);
        assert!(bedrock::enchantments_from_nbt(&group_nbt) == [(&Enchantment::PROTECTION, 1)]);

        let prot4_index = sculith_data::bedrock_creative::CREATIVE_ENTRIES
            .iter()
            .position(|entry| {
                if entry.item_id != BedrockItem::ENCHANTED_BOOK.id {
                    return false;
                }
                let nbt = decode_bedrock_creative_nbt(entry.nbt_b64);
                bedrock::enchantments_from_nbt(&nbt) == [(&Enchantment::PROTECTION, 4)]
            })
            .ok_or_else(|| std::io::Error::other("missing protection IV entry"))?;
        let stack = creative_stack((prot4_index + 1) as u32, false)
            .ok_or_else(|| std::io::Error::other("missing book stack"))?;
        assert_eq!(stack.item, &Item::ENCHANTED_BOOK);
        let stored = stack
            .get_data_component::<StoredEnchantmentsImpl>()
            .ok_or_else(|| std::io::Error::other("missing stored enchantments"))?;
        assert!(stored.enchantment.as_ref() == [(&Enchantment::PROTECTION, 4)]);

        let descriptor = NetworkItemDescriptor::from(&stack);
        assert!(
            bedrock::enchantments_from_nbt(&descriptor.nbt_data) == [(&Enchantment::PROTECTION, 4)]
        );
        Ok(())
    }

    #[test]
    fn regional_inventory_move_checks_both_slot_ids_before_writing() {
        let inventory = Arc::new(PlayerInventory::new(
            Arc::new(Mutex::new(EntityEquipment::new())),
            Arc::new(build_equipment_slots()),
        ));
        let handler = PlayerScreenHandler::new(&inventory, None, 0, None);
        let mut main = inventory.main_inventory.write().unwrap();
        main[10] = ItemStack::new(11, &Item::DIAMOND);
        let cursor = ItemStack::new(5, &Item::DIAMOND);
        let crafting = handler.try_crafting_inputs().unwrap();
        let contents = PersonalInventoryContents {
            main: &main,
            crafting: &crafting,
            cursor: &cursor,
        };
        let action = |count, source_id, cursor_id| Action::Take {
            count,
            source: SlotInfo {
                container_name: FullContainerName {
                    container_name: ContainerName::CombinedHotBarAndInventory,
                    dynamic_id: None,
                },
                slot_id: 10,
                stack_id: source_id,
            },
            destination: SlotInfo {
                container_name: FullContainerName {
                    container_name: ContainerName::Cursor,
                    dynamic_id: None,
                },
                slot_id: 0,
                stack_id: cursor_id,
            },
        };
        let source = main[10].uid.get();
        let target = cursor.uid.get();
        let plan = |action| {
            RegionalInventoryPlan::prepare(
                &ItemStackRequest {
                    request_id: VarInt(-7),
                    actions: vec![action],
                    filter_strings: Vec::new(),
                    filter_cause: 0,
                },
                &handler,
                contents,
            )
        };
        let valid = plan(action(3, source, target)).unwrap();
        let [(_, left), (_, held)] = valid.changes.as_slice() else {
            panic!("expected two changed slots");
        };
        assert_eq!((left.item_count, held.item_count), (8, 8));
        assert_eq!((left.uid.get(), held.uid.get()), (source, target));
        assert!(plan(action(3, 0, target)).is_none());
        assert!(plan(action(3, source, -7)).is_none());
        assert!(plan(action(12, source, target)).is_none());
        assert_eq!((main[10].item_count, cursor.item_count), (11, 5));
    }

    #[test]
    fn regional_inventory_batch_references_staged_slots_and_reports_final_counts() {
        let inventory = Arc::new(PlayerInventory::new(
            Arc::new(Mutex::new(EntityEquipment::new())),
            Arc::new(build_equipment_slots()),
        ));
        let handler = PlayerScreenHandler::new(&inventory, None, 0, None);
        let mut main = inventory.main_inventory.write().unwrap();
        main[10] = ItemStack::new(11, &Item::DIAMOND);
        main[11] = ItemStack::new(7, &Item::DIAMOND);
        let crafting = handler.try_crafting_inputs().unwrap();
        let contents = PersonalInventoryContents {
            main: &main,
            crafting: &crafting,
            cursor: ItemStack::EMPTY,
        };
        let slot = |container_name, slot_id, stack_id| SlotInfo {
            container_name: FullContainerName {
                container_name,
                dynamic_id: None,
            },
            slot_id,
            stack_id,
        };
        let request_id = -17;
        let request = |cursor_id, count, swap_id| ItemStackRequest {
            request_id: VarInt(request_id),
            filter_cause: 0,
            filter_strings: Vec::new(),
            actions: vec![
                Action::Take {
                    count: 3,
                    source: slot(
                        ContainerName::CombinedHotBarAndInventory,
                        10,
                        main[10].uid.get(),
                    ),
                    destination: slot(ContainerName::Cursor, 0, 0),
                },
                Action::Place {
                    count,
                    source: slot(ContainerName::Cursor, 0, cursor_id),
                    destination: slot(ContainerName::Inventory, 10, request_id),
                },
                Action::Swap {
                    slot1: slot(ContainerName::Cursor, 0, request_id),
                    slot2: slot(ContainerName::Inventory, 11, swap_id),
                },
            ],
        };
        let prepare = |cursor_id, count, swap_id| {
            RegionalInventoryPlan::prepare(&request(cursor_id, count, swap_id), &handler, contents)
        };
        let valid = prepare(request_id, 2, main[11].uid.get()).unwrap();
        let counts: Vec<_> = valid
            .updates
            .iter()
            .map(|update| (update.slot_id, update.count))
            .collect();
        assert_eq!(counts, [(10, 10), (0, 7), (10, 10), (11, 1)]);
        let cursor = PersonalSlot::Cursor.stack(contents, &valid.changes);
        assert_eq!(cursor.uid, main[11].uid);
        assert!(prepare(request_id - 2, 2, main[11].uid.get()).is_none());
        assert!(prepare(request_id, 4, main[11].uid.get()).is_none());
        assert!(prepare(request_id, 2, request_id).is_none());
        assert_eq!((main[10].item_count, main[11].item_count), (11, 7));
    }

    #[test]
    fn regional_hotbar_request_stages_aliases_as_one_screen_slot() {
        let inventory = Arc::new(PlayerInventory::new(
            Arc::new(Mutex::new(EntityEquipment::new())),
            Arc::new(build_equipment_slots()),
        ));
        let handler = PlayerScreenHandler::new(&inventory, None, 0, None);
        let mut main = inventory.main_inventory.write().unwrap();
        main[9] = ItemStack::new(5, &Item::STONE);
        let mut crafting = handler.try_crafting_inputs().unwrap();
        let mut cursor = ItemStack::EMPTY.clone();
        let slot = |container_name, slot_id, stack_id| SlotInfo {
            container_name: FullContainerName {
                container_name,
                dynamic_id: None,
            },
            slot_id,
            stack_id,
        };
        let request_id = -21;
        let mut request = ItemStackRequest {
            request_id: VarInt(request_id),
            filter_strings: Vec::new(),
            filter_cause: 0,
            actions: vec![
                Action::Take {
                    count: 4,
                    source: slot(ContainerName::Inventory, 9, main[9].uid.get()),
                    destination: slot(ContainerName::HotBar, 3, 0),
                },
                Action::Place {
                    count: 1,
                    source: slot(ContainerName::CombinedHotBarAndInventory, 3, request_id),
                    destination: slot(ContainerName::Cursor, 0, 0),
                },
            ],
        };
        let contents = PersonalInventoryContents {
            main: &main,
            crafting: &crafting,
            cursor: &cursor,
        };
        let plan = RegionalInventoryPlan::prepare(&request, &handler, contents).unwrap();
        let hotbar = PersonalSlot::Storage(3);
        assert_eq!(hotbar.screen_index(&handler), Some(39));
        assert_eq!(
            plan.updates
                .iter()
                .filter(|update| update.slot_id == 3)
                .map(|update| update.count)
                .collect::<Vec<_>>(),
            [3, 3]
        );
        request.actions.push(Action::Swap {
            slot1: slot(ContainerName::HotBar, 3, request_id),
            slot2: slot(ContainerName::Inventory, 3, request_id),
        });
        assert!(RegionalInventoryPlan::prepare(&request, &handler, contents).is_none());
        assert!(main[3].is_empty());
        assert!(plan.apply(&mut main, &mut crafting, &mut cursor));
        assert_eq!(
            (main[3].item_count, main[9].item_count, cursor.item_count),
            (3, 1, 1)
        );
    }

    #[test]
    fn regional_crafting_inputs_share_staged_state_across_slot_addresses() {
        let inventory = Arc::new(PlayerInventory::new(
            Arc::new(Mutex::new(EntityEquipment::new())),
            Arc::new(build_equipment_slots()),
        ));
        let handler = PlayerScreenHandler::new(&inventory, None, 0, None);
        let mut main = inventory.main_inventory.write().unwrap();
        main[10] = ItemStack::new(11, &Item::DIAMOND);
        main[11] = ItemStack::new(7, &Item::STICK);
        let crafting = handler.try_crafting_inputs().unwrap();
        let contents = PersonalInventoryContents {
            main: &main,
            crafting: &crafting,
            cursor: ItemStack::EMPTY,
        };
        let slot = |container_name, slot_id, stack_id| SlotInfo {
            container_name: FullContainerName {
                container_name,
                dynamic_id: None,
            },
            slot_id,
            stack_id,
        };
        let request_id = -17;
        let prepare = |crafting_id, swap_target| {
            RegionalInventoryPlan::prepare(
                &ItemStackRequest {
                    request_id: VarInt(request_id),
                    filter_cause: 0,
                    filter_strings: Vec::new(),
                    actions: vec![
                        Action::Take {
                            count: 3,
                            source: slot(ContainerName::Inventory, 10, main[10].uid.get()),
                            destination: slot(ContainerName::CraftingInput, 28, 0),
                        },
                        Action::Place {
                            count: 2,
                            source: slot(ContainerName::CraftingInput, 0, crafting_id),
                            destination: slot(ContainerName::Cursor, 0, 0),
                        },
                        Action::Swap {
                            slot1: slot(ContainerName::CraftingInput, 28, request_id),
                            slot2: swap_target,
                        },
                    ],
                },
                &handler,
                contents,
            )
        };
        let valid = prepare(
            request_id,
            slot(ContainerName::Inventory, 11, main[11].uid.get()),
        )
        .unwrap();
        let counts: Vec<_> = valid
            .updates
            .iter()
            .map(|update| {
                (
                    update.container_name.container_name,
                    update.slot_id,
                    update.count,
                )
            })
            .collect();
        assert_eq!(
            counts,
            [
                (ContainerName::Inventory, 10, 8),
                (ContainerName::CraftingInput, 28, 7),
                (ContainerName::CraftingInput, 0, 7),
                (ContainerName::Cursor, 0, 2),
                (ContainerName::Inventory, 11, 1),
            ],
        );
        assert_eq!(
            PersonalSlot::Crafting(0)
                .stack(contents, &valid.changes)
                .uid,
            main[11].uid,
        );
        assert!(
            prepare(
                request_id,
                slot(ContainerName::CraftingInput, 0, request_id)
            )
            .is_none()
        );
        assert!(
            prepare(
                request_id - 2,
                slot(ContainerName::Inventory, 11, main[11].uid.get())
            )
            .is_none()
        );
        assert!(crafting.iter().all(ItemStack::is_empty));
        assert_eq!((main[10].item_count, main[11].item_count), (11, 7));
    }

    #[test]
    fn regional_recipe_checks_complete_consumption_and_result_capacity() {
        let inventory = Arc::new(PlayerInventory::new(
            Arc::new(Mutex::new(EntityEquipment::new())),
            Arc::new(build_equipment_slots()),
        ));
        let handler = PlayerScreenHandler::new(&inventory, None, 0, None);
        let mut main = inventory.main_inventory.write().unwrap();
        main[10] = ItemStack::new(60, &Item::OAK_PLANKS);
        let mut inputs = handler.try_crafting_inputs().unwrap();
        inputs[0] = ItemStack::new(2, &Item::OAK_LOG);
        let slot = |container_name, slot_id, stack_id| SlotInfo {
            container_name: FullContainerName {
                container_name,
                dynamic_id: None,
            },
            slot_id,
            stack_id,
        };
        let prepare = |main: &[ItemStack; PlayerInventory::MAIN_SIZE], consume, deliver| {
            RegionalInventoryPlan::prepare_craft(
                &ItemStackRequest {
                    request_id: VarInt(-9),
                    filter_cause: 0,
                    filter_strings: Vec::new(),
                    actions: vec![
                        Action::CraftRecipe {
                            recipe_id: VarUInt(1),
                            repetitions: 1,
                        },
                        Action::Consume {
                            count: consume,
                            source: slot(ContainerName::CraftingInput, 28, inputs[0].uid.get()),
                        },
                        Action::Take {
                            count: deliver,
                            source: slot(ContainerName::CreatedOutput, 50, -10),
                            destination: slot(ContainerName::Inventory, 10, main[10].uid.get()),
                        },
                    ],
                },
                &handler,
                PersonalInventoryContents {
                    main,
                    crafting: &inputs,
                    cursor: ItemStack::EMPTY,
                },
            )
        };
        let plan = prepare(&main, 1, 4).unwrap();
        let contents = PersonalInventoryContents {
            main: &main,
            crafting: &inputs,
            cursor: ItemStack::EMPTY,
        };
        let remaining = PersonalSlot::Crafting(0).stack(contents, &plan.changes);
        let stored = PersonalSlot::Storage(10).stack(contents, &plan.changes);
        assert_eq!((remaining.item_count, stored.item_count), (1, 64));
        assert_eq!(remaining.uid, inputs[0].uid);
        assert_eq!(stored.uid, main[10].uid);
        let output = plan.crafted.unwrap();
        assert_eq!((output.item, output.item_count), (&Item::OAK_PLANKS, 4));

        assert!(prepare(&main, 0, 4).is_none());
        assert!(prepare(&main, 2, 4).is_none());
        assert!(prepare(&main, 1, 3).is_none());
        main[10].item_count = 61;
        assert!(prepare(&main, 1, 4).is_none());
        assert_eq!((inputs[0].item_count, main[10].item_count), (2, 61));
    }
}
