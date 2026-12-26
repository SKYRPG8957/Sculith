use std::sync::Arc;

use crate::block::entities::BlockEntity;
use crate::block::entities::chest::ChestBlockEntity;
use crate::block::entities::trapped_chest::TrappedChestBlockEntity;
use sculith_data::BlockStateId;
use sculith_data::block_properties::{
    BlockProperties, ChestLikeProperties, ChestType, HorizontalFacing,
};
use sculith_data::entity::EntityPose;
use sculith_data::loot_table::get_loot_table;
use sculith_data::sound::Sound;
use sculith_data::tag::{self, Taggable};
use sculith_data::{Block, BlockDirection, translation};
use sculith_inventory::Inventory;
use sculith_inventory::double::DoubleInventory;
use sculith_inventory::generic_container_screen_handler::{create_generic_9x3, create_generic_9x6};
use sculith_inventory::player::player_inventory::PlayerInventory;
use sculith_inventory::screen_handler::{
    InventoryPlayer, ScreenHandlerFactory, SharedScreenHandler,
};
use sculith_macros::{sculith_block, sculith_block_from_tag};
use sculith_util::GameMode;
use sculith_util::math::boundingbox::BoundingBox;
use sculith_util::math::position::BlockPos;
use sculith_util::text::TextComponent;
use sculith_world::chunk::BlockChange;
use sculith_world::world::BlockFlags;
use std::sync::Mutex;

use crate::block::{
    BlockBehaviour, BlockPlacement, EmitsRedstonePowerArgs, GetComparatorOutputArgs,
    GetRedstonePowerArgs, GetScreenHandlerFactoryArgs, NormalUseArgs, OnPlaceArgs,
    OnSyncedBlockEventArgs, PathComputationType, PlacedArgs, RandomTickArgs,
    registry::BlockActionResult,
};
use crate::entity::EntityBase;
use crate::entity::passive::cat::CatEntity;
use crate::entity::passive::tamable::TamableAnimal;
use crate::entity::player::Player;
use crate::world::World;
use crate::world::loot::{LootContextParameters, fill_chest_inventory_handle};
use sculith_data::BlockState;

struct ChestScreenFactory {
    inventory: Arc<dyn Inventory>,
    loot_pending: bool,
}

impl ScreenHandlerFactory for ChestScreenFactory {
    fn create_screen_handler(
        &self,
        sync_id: u8,
        player_inventory: &Arc<PlayerInventory>,
        player: &dyn InventoryPlayer,
    ) -> Option<SharedScreenHandler> {
        if self.loot_pending && player.is_spectator() {
            return None;
        }

        let concrete_handler = if self.inventory.size() > 27 {
            create_generic_9x6(sync_id, player_inventory, self.inventory.clone(), player)
        } else {
            create_generic_9x3(sync_id, player_inventory, self.inventory.clone(), player)
        };

        let concrete_arc = Arc::new(Mutex::new(concrete_handler));

        Some(concrete_arc as SharedScreenHandler)
    }

    fn get_display_name(&self) -> TextComponent {
        if self.inventory.size() > 27 {
            sculith_macros::translate_cross!(
                translation::java::CONTAINER_CHESTDOUBLE,
                translation::bedrock::CONTAINER_CHESTDOUBLE
            )
        } else {
            sculith_macros::translate_cross!(
                translation::java::CONTAINER_CHEST,
                translation::bedrock::CONTAINER_CHEST
            )
        }
    }
}

// Shared chest behavior implementations
const LID_ANIMATION_EVENT_TYPE: u8 = 1;

pub(crate) fn is_chest(block: &Block) -> bool {
    ChestLikeProperties::handles_block_id(block.id)
}

// Derive the neighbor from the effective state, including item-supplied
// properties. A barrel or an ender chest can never be half of a double chest.
pub(crate) struct ChestLink {
    pub position: BlockPos,
    block: &'static Block,
    facing: HorizontalFacing,
    partner: ChestType,
}

impl ChestLink {
    pub(crate) fn for_half(position: BlockPos, state: BlockStateId) -> Option<Self> {
        let block = state.to_block();
        if !is_chest(block) {
            return None;
        }
        let properties = ChestLikeProperties::from_state_id(state);
        let direction = connection_direction(properties)?;
        Some(Self {
            position: position.offset(direction.to_offset()),
            block,
            facing: properties.facing,
            partner: properties.r#type.opposite(),
        })
    }

    fn with_type(
        &self,
        state: BlockStateId,
        expected: ChestType,
        desired: ChestType,
    ) -> Option<BlockStateId> {
        if state.to_block() != self.block {
            return None;
        }
        let mut other = ChestLikeProperties::from_state_id(state);
        if other.facing != self.facing || other.r#type != expected {
            return None;
        }
        other.r#type = desired;
        Some(other.to_state_id(self.block))
    }

    pub(crate) fn join(&self, world: &World, player: &Player) -> Option<BlockChange> {
        let expected = world.get_block_state_id_if_loaded(&self.position)?;
        Some(BlockChange {
            position: self.position,
            expected,
            replacement: self.with_type(expected, ChestType::Single, self.partner)?,
            access: world.item_build_access(player, self.position)?,
        })
    }

    pub(crate) fn split(&self, state: BlockStateId) -> Option<BlockStateId> {
        self.with_type(state, self.partner, ChestType::Single)
    }
}

const fn connection_direction(properties: ChestLikeProperties) -> Option<HorizontalFacing> {
    match properties.r#type {
        ChestType::Single => None,
        ChestType::Left => Some(properties.facing.rotate_clockwise()),
        ChestType::Right => Some(properties.facing.rotate_counter_clockwise()),
    }
}

pub(crate) fn correct_placement(player: &Player, world: &Arc<World>, placement: &BlockPlacement) {
    let clicked = placement.clicked_pos;
    if !Arc::ptr_eq(world, &player.world()) || !player.can_interact_with_block_at(&clicked, 1.0) {
        return;
    }
    // A replaceable click can predict either cell. Only re-send actual
    // adjacent chests, without opening or unpacking either inventory.
    let cells = [clicked, clicked.offset(placement.clicked_face.to_offset())];
    for pos in cells {
        if let Some(state) = world.get_block_state_id_if_loaded(&pos) {
            player.correct_predicted_block(world, pos, state);
        }
        for direction in BlockDirection::horizontal() {
            let other = pos.offset(direction.to_offset());
            if !cells.contains(&other)
                && let Some(state) = world.get_block_state_id_if_loaded(&other)
                && is_chest(state.to_block())
            {
                player.correct_predicted_block(world, other, state);
            }
        }
    }
}

fn on_place_chest_impl(args: &OnPlaceArgs<'_>) -> BlockStateId {
    let mut chest_props = ChestLikeProperties::default(args.block);
    chest_props.waterlogged = args.replacing.water_source();

    let (r#type, facing) = compute_chest_props(
        args.world,
        args.player,
        args.block,
        args.position,
        args.direction,
    );
    chest_props.facing = facing;
    chest_props.r#type = r#type;

    chest_props.to_state_id(args.block)
}

fn placed_chest_impl<E: BlockEntity + 'static>(
    args: &PlacedArgs<'_>,
    create_entity: impl FnOnce(BlockPos) -> E,
) {
    if args.world.get_block_entity(args.position).is_none() {
        let chest = create_entity(*args.position);
        args.world.add_block_entity(Arc::new(chest));
    }

    let chest_props = ChestLikeProperties::from_state_id(args.state_id);
    let Some(connected_towards) = connection_direction(chest_props) else {
        return;
    };

    if let Some(mut neighbor_props) = get_chest_properties_if_can_connect(
        args.world,
        args.block,
        args.position,
        chest_props.facing,
        connected_towards,
        ChestType::Single,
    ) {
        neighbor_props.r#type = chest_props.r#type.opposite();

        args.world.set_block_state(
            &args.position.offset(connected_towards.to_offset()),
            neighbor_props.to_state_id(args.block),
            BlockFlags::NOTIFY_LISTENERS,
        );
    }
}

fn paired_chest_position(
    world: &World,
    position: &BlockPos,
    block: &Block,
    properties: ChestLikeProperties,
) -> Option<BlockPos> {
    let direction = connection_direction(properties)?;
    get_chest_properties_if_can_connect(
        world,
        block,
        position,
        properties.facing,
        direction,
        properties.r#type.opposite(),
    )?;
    Some(position.offset(direction.to_offset()))
}

fn chest_actor_matches(block: &Block, entity: &dyn BlockEntity) -> bool {
    let expected = if block.id == Block::TRAPPED_CHEST.id {
        TrappedChestBlockEntity::ID
    } else {
        ChestBlockEntity::ID
    };
    entity.resource_location() == expected
}

/// Resolves the other live half only if the open inventory still uses both halves in order.
pub(crate) fn paired_chest_for_inventory(
    world: &World,
    position: &BlockPos,
    chest: &Arc<dyn BlockEntity>,
    inventory: &DoubleInventory,
) -> Option<Arc<dyn BlockEntity>> {
    let (block, state_id) = world.get_block_and_state_id(position);
    if !block.has_tag(&tag::Block::C_CHESTS_WOODEN)
        && !block.has_tag(&tag::Block::MINECRAFT_COPPER_CHESTS)
    {
        return None;
    }
    let properties = ChestLikeProperties::from_state_id(state_id);
    let partner =
        world.get_block_entity(&paired_chest_position(world, position, block, properties)?)?;
    if !chest_actor_matches(block, chest.as_ref()) || !chest_actor_matches(block, partner.as_ref())
    {
        return None;
    }
    let opened = chest.clone().get_inventory()?;
    let paired = partner.clone().get_inventory()?;
    let [first, second] = inventory.halves();
    let (expected_first, expected_second) = if properties.r#type == ChestType::Right {
        (&opened, &paired)
    } else {
        (&paired, &opened)
    };
    (Arc::ptr_eq(first, expected_first) && Arc::ptr_eq(second, expected_second)).then_some(partner)
}

/// Resolves a single or double chest inventory (`ChestBlock.getContainer`), optionally
/// ignoring obstruction checks (used by hoppers, droppers, and crafters).
pub(crate) fn get_chest_inventory(
    world: &World,
    unpack_world: Option<&Arc<World>>,
    position: &BlockPos,
    state_id: BlockStateId,
    ignore_being_blocked: bool,
) -> Option<Arc<dyn Inventory>> {
    let first_chest = world.get_block_entity(position)?;
    let block = Block::from_state_id(state_id);
    if !is_chest(block) || !chest_actor_matches(block, first_chest.as_ref()) {
        return None;
    }
    let chest_props = ChestLikeProperties::from_state_id(state_id);
    let neighbor = paired_chest_position(world, position, block, chest_props);

    if !ignore_being_blocked {
        if is_chest_blocked(world, position) {
            return None;
        }
        if let Some(neighbor) = neighbor
            && is_chest_blocked(world, &neighbor)
        {
            return None;
        }
    }

    let unpack_non_player = |entity: &Arc<dyn BlockEntity>, pos: &BlockPos| {
        if let Some(world_arc) = unpack_world
            && let Some((loot_key, seed)) = entity.take_loot_table()
            && let Some(table) = get_loot_table(&loot_key)
            && let Some(inv) = entity.clone().get_inventory()
        {
            fill_chest_inventory_handle(
                &inv,
                &crate::world::loot::LootTableHandle::Static(table),
                seed,
                &LootContextParameters {
                    world: Some(world_arc),
                    position: Some(pos.to_f64()),
                    ..Default::default()
                },
            );
            inv.mark_dirty();
        }
    };

    unpack_non_player(&first_chest, position);
    let first_inventory = first_chest.get_inventory()?;

    if let Some(neighbor) = neighbor
        && let Some(second_chest) = world.get_block_entity(&neighbor)
        && chest_actor_matches(block, second_chest.as_ref())
    {
        unpack_non_player(&second_chest, &neighbor);
        if let Some(second_inventory) = second_chest.get_inventory() {
            return Some(if matches!(chest_props.r#type, ChestType::Right) {
                DoubleInventory::new(first_inventory, second_inventory)
            } else {
                DoubleInventory::new(second_inventory, first_inventory)
            });
        }
    }

    Some(first_inventory)
}

/// Computes the comparator output for a chest, combining both halves for double chests.
fn get_chest_comparator_output(args: &GetComparatorOutputArgs<'_>) -> Option<u8> {
    let state = args.world.get_block_state_id(args.position);
    let Some(inventory) = get_chest_inventory(args.world, None, args.position, state, false) else {
        // Vanilla passes `ignoreBeingBlocked = false`, so a blocked half reads zero if a chest BE exists.
        return args
            .world
            .get_block_entity(args.position)
            .and_then(BlockEntity::get_inventory)
            .map(|_| 0);
    };
    Some(crate::block::calculate_comparator_output(
        inventory.as_ref(),
    ))
}

/// Returns a screen handler factory for opening a chest or double chest inventory.
///
/// Unpacks deferred loot tables on first open (for non-spectator players) and combines
/// connected inventories for double chests if neither chest half is obstructed.
fn get_chest_screen_handler_factory(
    args: GetScreenHandlerFactoryArgs<'_>,
) -> Option<Box<dyn ScreenHandlerFactory>> {
    let state = args.world.get_block_state_id_if_loaded(args.position)?;
    if state.to_block() != args.block
        || !is_chest(args.block)
        || is_chest_blocked(args.world, args.position)
    {
        return None;
    }
    let chest_props = ChestLikeProperties::from_state_id(state);
    let first = args.world.get_block_entity(args.position)?;
    if !chest_actor_matches(args.block, first.as_ref()) {
        return None;
    }

    // A stale left/right state must never open or unpack an unrelated
    // neighboring inventory, even for a spectator.
    let second = if chest_props.r#type == ChestType::Single {
        None
    } else {
        let position = paired_chest_position(args.world, args.position, args.block, chest_props)?;
        let actor = args.world.get_block_entity(&position)?;
        if !chest_actor_matches(args.block, actor.as_ref())
            || is_chest_blocked(args.world, &position)
        {
            return None;
        }
        Some((position, actor))
    };
    let unpack = |position: BlockPos, entity: &Arc<dyn BlockEntity>| {
        if let Some((loot_key, seed)) = entity.take_loot_table()
            && let Some(table) = get_loot_table(&loot_key)
            && let Some(inv) = entity.clone().get_inventory()
        {
            args.player.trigger_advancement(
                crate::entity::player::advancement::trigger::AdvancementTrigger::PlayerGeneratesContainerLoot {
                    loot_table_id: loot_key.clone(),
                },
            );
            fill_chest_inventory_handle(
                &inv,
                &crate::world::loot::LootTableHandle::Static(table),
                seed,
                &LootContextParameters {
                    world: Some(args.world),
                    position: Some(position.to_f64()),
                    this_entity: Some(args.player.as_ref()),
                    luck: args
                        .player
                        .living_entity
                        .get_attribute_value(&sculith_data::attributes::Attributes::LUCK)
                        as f32,
                    ..Default::default()
                },
            );
            inv.mark_dirty();
        }
    };

    if args.player.gamemode.load() != GameMode::Spectator {
        unpack(*args.position, &first);
        if let Some((position, actor)) = &second {
            unpack(*position, actor);
        }
    }
    let loot_pending = first.has_loot_table()
        || second
            .as_ref()
            .is_some_and(|(_, actor)| actor.has_loot_table());
    let first_inventory = first.get_inventory()?;
    let inventory = if let Some((_, actor)) = second {
        let second_inventory = actor.get_inventory()?;
        // Vanilla: chestType == ChestType.RIGHT ? DoubleBlockProperties.Type.FIRST : DoubleBlockProperties.Type.SECOND;
        if matches!(chest_props.r#type, ChestType::Right) {
            DoubleInventory::new(first_inventory, second_inventory)
        } else {
            DoubleInventory::new(second_inventory, first_inventory)
        }
    } else {
        first_inventory
    };

    Some(Box::new(ChestScreenFactory {
        inventory,
        loot_pending,
    }))
}

fn normal_use_chest_impl(args: &NormalUseArgs<'_>) -> BlockActionResult {
    let stat = if args.block.id == Block::TRAPPED_CHEST.id {
        sculith_data::statistic::CustomStatistic::TriggerTrappedChest
    } else {
        sculith_data::statistic::CustomStatistic::OpenChest
    };
    args.player.increment_stat(
        sculith_data::statistic::StatisticCategory::Custom,
        stat as i32,
        1,
    );

    if let Some(factory) = get_chest_screen_handler_factory(GetScreenHandlerFactoryArgs {
        server: args.server,
        world: args.world,
        block: args.block,
        position: args.position,
        player: args.player,
    }) {
        args.player
            .open_handled_screen(factory.as_ref(), Some(*args.position));
    }

    BlockActionResult::Success
}

#[sculith_block_from_tag("c:chests/wooden")]
pub struct ChestBlock;

impl BlockBehaviour for ChestBlock {
    fn on_place(&self, args: OnPlaceArgs<'_>) -> BlockStateId {
        on_place_chest_impl(&args)
    }

    fn on_synced_block_event(&self, args: OnSyncedBlockEventArgs<'_>) -> bool {
        args.r#type == LID_ANIMATION_EVENT_TYPE
    }

    fn placed(&self, args: PlacedArgs<'_>) {
        placed_chest_impl(&args, ChestBlockEntity::new);
    }

    fn normal_use(&self, args: NormalUseArgs<'_>) -> BlockActionResult {
        normal_use_chest_impl(&args)
    }

    fn get_screen_handler_factory(
        &self,
        args: GetScreenHandlerFactoryArgs<'_>,
    ) -> Option<Box<dyn ScreenHandlerFactory>> {
        get_chest_screen_handler_factory(args)
    }

    fn get_comparator_output(&self, args: GetComparatorOutputArgs<'_>) -> Option<u8> {
        get_chest_comparator_output(&args)
    }

    fn is_pathfindable(&self, _state: &BlockState, _computation_type: PathComputationType) -> bool {
        false
    }
}

/// Copper chests have the same behavior as wooden chests but also oxidize over time.
#[sculith_block_from_tag("minecraft:copper_chests")]
pub struct CopperChestBlock;

impl CopperChestBlock {
    pub(crate) fn get_hinge_sound(block: &Block, open: bool) -> Sound {
        let (open_sound, close_sound) = if block == &Block::WEATHERED_COPPER_CHEST
            || block == &Block::WAXED_WEATHERED_COPPER_CHEST
        {
            (
                Sound::BlockCopperChestWeatheredOpen,
                Sound::BlockCopperChestWeatheredClose,
            )
        } else if block == &Block::OXIDIZED_COPPER_CHEST
            || block == &Block::WAXED_OXIDIZED_COPPER_CHEST
        {
            (
                Sound::BlockCopperChestOxidizedOpen,
                Sound::BlockCopperChestOxidizedClose,
            )
        } else {
            (Sound::BlockCopperChestOpen, Sound::BlockCopperChestClose)
        };

        if open { open_sound } else { close_sound }
    }
}

impl
    crate::block::blocks::weathering_copper::ChangeOverTimeBlock<
        crate::block::blocks::weathering_copper::WeatherState,
    > for CopperChestBlock
{
    fn get_age(
        &self,
        block: &Block,
    ) -> Option<crate::block::blocks::weathering_copper::WeatherState> {
        crate::block::blocks::weathering_copper::get_weather_state(block)
    }

    fn get_chance_modifier(
        &self,
        age: crate::block::blocks::weathering_copper::WeatherState,
    ) -> f32 {
        crate::block::blocks::weathering_copper::get_chance_modifier(age)
    }

    fn get_next(&self, block: &Block) -> Option<&'static Block> {
        crate::block::blocks::weathering_copper::get_next(block)
    }

    fn get_previous(&self, block: &Block) -> Option<&'static Block> {
        crate::block::blocks::weathering_copper::get_previous(block)
    }

    fn get_first(&self, block: &Block) -> Option<&'static Block> {
        crate::block::blocks::weathering_copper::get_first(block)
    }
}

impl crate::block::blocks::weathering_copper::WeatheringCopper for CopperChestBlock {}

impl BlockBehaviour for CopperChestBlock {
    fn on_place(&self, args: OnPlaceArgs<'_>) -> BlockStateId {
        on_place_chest_impl(&args)
    }

    fn on_synced_block_event(&self, args: OnSyncedBlockEventArgs<'_>) -> bool {
        args.r#type == LID_ANIMATION_EVENT_TYPE
    }

    fn placed(&self, args: PlacedArgs<'_>) {
        placed_chest_impl(&args, ChestBlockEntity::new);
    }

    fn normal_use(&self, args: NormalUseArgs<'_>) -> BlockActionResult {
        normal_use_chest_impl(&args)
    }

    fn get_screen_handler_factory(
        &self,
        args: GetScreenHandlerFactoryArgs<'_>,
    ) -> Option<Box<dyn ScreenHandlerFactory>> {
        get_chest_screen_handler_factory(args)
    }

    fn random_tick(&self, args: RandomTickArgs<'_>) {
        let current_state_id = args.world.get_block_state_id(args.position);
        let chest_props = ChestLikeProperties::from_state_id(current_state_id);

        // Only oxidize LEFT or SINGLE chests (not RIGHT) to prevent double oxidation
        if chest_props.r#type == ChestType::Right {
            return;
        }

        // Only oxidize if no players are viewing the chest
        if let Some(block_entity) = args.world.get_block_entity(args.position)
            && let Some(chest_entity) = block_entity.as_any().downcast_ref::<ChestBlockEntity>()
            && chest_entity.get_viewer_count() > 0
        {
            return;
        }

        crate::block::blocks::weathering_copper::change_over_time(
            args.world,
            args.position,
            args.block,
        );
    }

    fn get_comparator_output(&self, args: GetComparatorOutputArgs<'_>) -> Option<u8> {
        get_chest_comparator_output(&args)
    }

    fn is_pathfindable(&self, _state: &BlockState, _computation_type: PathComputationType) -> bool {
        false
    }
}

/// Trapped chests have the same behavior as wooden chests but also emit redstone power based on viewer count.
#[sculith_block("minecraft:trapped_chest")]
pub struct TrappedChestBlock;

impl BlockBehaviour for TrappedChestBlock {
    fn on_place(&self, args: OnPlaceArgs<'_>) -> BlockStateId {
        on_place_chest_impl(&args)
    }

    fn on_synced_block_event(&self, args: OnSyncedBlockEventArgs<'_>) -> bool {
        args.r#type == LID_ANIMATION_EVENT_TYPE
    }

    fn placed(&self, args: PlacedArgs<'_>) {
        use crate::block::entities::trapped_chest::TrappedChestBlockEntity;
        placed_chest_impl(&args, TrappedChestBlockEntity::new);
    }

    fn normal_use(&self, args: NormalUseArgs<'_>) -> BlockActionResult {
        normal_use_chest_impl(&args)
    }

    fn get_screen_handler_factory(
        &self,
        args: GetScreenHandlerFactoryArgs<'_>,
    ) -> Option<Box<dyn ScreenHandlerFactory>> {
        get_chest_screen_handler_factory(args)
    }

    fn emits_redstone_power(&self, _args: EmitsRedstonePowerArgs<'_>) -> bool {
        true
    }

    fn get_weak_redstone_power(&self, args: GetRedstonePowerArgs<'_>) -> u8 {
        use crate::block::entities::trapped_chest::TrappedChestBlockEntity;

        // Get viewer count from this chest
        let viewer_count = if let Some(block_entity) = args.world.get_block_entity(args.position)
            && let Some(trapped_chest) = block_entity
                .as_any()
                .downcast_ref::<TrappedChestBlockEntity>()
        {
            trapped_chest.get_viewer_count()
        } else {
            0
        };

        viewer_count.min(15) as u8
    }

    fn get_strong_redstone_power(&self, args: GetRedstonePowerArgs<'_>) -> u8 {
        // Strong power emitted to the block beneath the trapped chest
        // The block below queries with direction Up (from below looking up at the chest)
        if args.direction == BlockDirection::Up {
            self.get_weak_redstone_power(args)
        } else {
            0
        }
    }

    fn get_comparator_output(&self, args: GetComparatorOutputArgs<'_>) -> Option<u8> {
        get_chest_comparator_output(&args)
    }

    fn is_pathfindable(&self, _state: &BlockState, _computation_type: PathComputationType) -> bool {
        false
    }
}

fn compute_chest_props(
    world: &World,
    player: &Player,
    block: &Block,
    block_pos: &BlockPos,
    face: BlockDirection,
) -> (ChestType, HorizontalFacing) {
    let player_facing = player.get_entity().get_horizontal_facing();
    let chest_facing = player_facing.opposite();

    if player.get_entity().pose.load() == EntityPose::Crouching {
        let Some(face) = face.to_horizontal_facing() else {
            return (ChestType::Single, chest_facing);
        };

        let (clicked_block, clicked_block_state) =
            world.get_block_and_state_id(&block_pos.offset(face.to_offset()));

        if clicked_block == block {
            let clicked_props = ChestLikeProperties::from_state_id(clicked_block_state);

            if clicked_props.r#type != ChestType::Single {
                return (ChestType::Single, chest_facing);
            }

            if clicked_props.facing.rotate_clockwise() == face {
                return (ChestType::Left, clicked_props.facing);
            } else if clicked_props.facing.rotate_counter_clockwise() == face {
                return (ChestType::Right, clicked_props.facing);
            }
        }

        return (ChestType::Single, chest_facing);
    }

    if get_chest_properties_if_can_connect(
        world,
        block,
        block_pos,
        chest_facing,
        chest_facing.rotate_clockwise(),
        ChestType::Single,
    )
    .is_some()
    {
        (ChestType::Left, chest_facing)
    } else if get_chest_properties_if_can_connect(
        world,
        block,
        block_pos,
        chest_facing,
        chest_facing.rotate_counter_clockwise(),
        ChestType::Single,
    )
    .is_some()
    {
        (ChestType::Right, chest_facing)
    } else {
        (ChestType::Single, chest_facing)
    }
}

fn get_chest_properties_if_can_connect(
    world: &World,
    block: &Block,
    block_pos: &BlockPos,
    facing: HorizontalFacing,
    direction: HorizontalFacing,
    wanted_type: ChestType,
) -> Option<ChestLikeProperties> {
    let (neighbor_block, neighbor_block_state) =
        world.get_block_and_state_id(&block_pos.offset(direction.to_offset()));

    if neighbor_block != block {
        return None;
    }

    let neighbor_props = ChestLikeProperties::from_state_id(neighbor_block_state);
    if neighbor_props.facing == facing && neighbor_props.r#type == wanted_type {
        return Some(neighbor_props);
    }

    None
}

fn is_chest_blocked(world: &World, block_pos: &BlockPos) -> bool {
    has_block_on_top(world, block_pos) || is_cat_sitting_on_chest(world, block_pos)
}
fn has_block_on_top(world: &World, block_pos: &BlockPos) -> bool {
    let above_pos = block_pos.up();
    let above_state = world.get_block_state(&above_pos);
    above_state.is_solid_block()
}

fn is_cat_sitting_on_chest(world: &World, block_pos: &BlockPos) -> bool {
    let search_box = BoundingBox::from_block(&block_pos.up());
    world.get_entities_at_box(&search_box).iter().any(|entity| {
        entity
            .cast_any()
            .downcast_ref::<CatEntity>()
            .is_some_and(TamableAnimal::is_in_sitting_pose)
    })
}

trait ChestTypeExt {
    fn opposite(&self) -> ChestType;
}

impl ChestTypeExt for ChestType {
    fn opposite(&self) -> Self {
        match self {
            Self::Single => Self::Single,
            Self::Left => Self::Right,
            Self::Right => Self::Left,
        }
    }
}
