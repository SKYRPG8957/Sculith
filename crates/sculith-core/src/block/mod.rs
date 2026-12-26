use sculith_data::tag::{self, Taggable};
use sculith_data::{Block, BlockId, BlockState};

use sculith_data::BlockStateId;
use sculith_util::math::{int_provider::IntProvider, position::BlockPos};
use sculith_util::random::{RandomGenerator, get_seed, xoroshiro128::Xoroshiro};

use crate::entity::experience_orb::ExperienceOrbEntity;
use crate::entity::player::Player;
use crate::world::World;
use crate::world::loot::LootContextParameters;
use std::sync::Arc;

pub mod blocks;
pub mod entities;
pub mod fluid;
pub mod registry;
pub mod viewer;

use crate::block::registry::BlockActionResult;
use crate::entity::EntityBase;
use crate::server::Server;
use sculith_data::BlockDirection;
use sculith_data::block_rotation::{Mirror, Rotation};
use sculith_data::data_component_impl::EquipmentSlot;
use sculith_data::item_stack::ItemStack;
use sculith_inventory::screen_handler::ScreenHandlerFactory;
use sculith_util::Hand;
use sculith_util::math::boundingbox::BoundingBox;
use sculith_util::math::vector3::Vector3;
use sculith_world::world::{BlockAccessor, BlockFlags};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PathComputationType {
    Land,
    Water,
    Air,
}

pub trait BlockMetadata {
    fn ids() -> Box<[BlockId]>;
}

pub trait FluidMetadata {
    fn ids() -> Box<[u16]>;
}

pub(crate) fn stop_vertical_movement_after_fall(entity: &dyn EntityBase) {
    let entity = entity.get_entity();
    let mut velocity = entity.velocity.load();
    velocity.y = 0.0;
    entity.velocity.store(velocity);
}

pub(crate) fn bounce_entity_after_fall(entity: &dyn EntityBase, bounce_multiplier: f64) {
    let base_entity = entity.get_entity();
    let mut velocity = base_entity.velocity.load();

    if base_entity.is_sneaking() {
        velocity.y = 0.0;
    } else if velocity.y < 0.0 {
        let entity_factor = if entity.get_living_entity().is_some() {
            1.0
        } else {
            0.8
        };
        velocity.y = -velocity.y * bounce_multiplier * entity_factor;
    }

    base_entity.velocity.store(velocity);
}

pub trait BlockBehaviour: Send + Sync {
    fn is_valid_bonemeal_target(&self, _args: BonemealArgs<'_>) -> bool {
        false
    }

    fn is_bonemeal_success(&self, _args: BonemealArgs<'_>) -> bool {
        true
    }

    /// Whether this attempt should spend bone meal and show particles.
    /// A veto or a failed commit must leave the stack unchanged. A normal
    /// random miss is handled by is_bonemeal_success before this call.
    fn perform_bonemeal(&self, _args: BonemealArgs<'_>) -> bool {
        false
    }

    fn normal_use(&self, _args: NormalUseArgs<'_>) -> BlockActionResult {
        BlockActionResult::Pass
    }

    fn get_screen_handler_factory(
        &self,
        _args: GetScreenHandlerFactoryArgs<'_>,
    ) -> Option<Box<dyn ScreenHandlerFactory>> {
        None
    }

    fn use_with_item(&self, _args: UseWithItemArgs<'_>) -> BlockActionResult {
        BlockActionResult::PassToDefaultBlockAction
    }

    fn on_entity_collision(&self, _args: OnEntityCollisionArgs<'_>) {}

    fn on_projectile_hit(&self, _args: OnProjectileHitArgs<'_>) {}

    /// Called when an entity is standing on / walking over the top face of this block.
    fn on_entity_step(&self, _args: OnEntityStepArgs<'_>) {}

    fn should_drop_items_on_explosion(&self) -> bool {
        true
    }

    fn explode(&self, _args: ExplodeArgs<'_>) {}

    /// Handles the block event, which is an event specific to a block with an integer ID and data.
    ///
    /// returns whether the event was handled successfully
    fn on_synced_block_event(&self, _args: OnSyncedBlockEventArgs<'_>) -> bool {
        false
    }

    /// getPlacementState in source code
    fn on_place(&self, args: OnPlaceArgs<'_>) -> BlockStateId {
        args.block.default_state.id
    }

    fn random_tick(&self, _args: RandomTickArgs<'_>) {}

    fn can_place_at(&self, _args: CanPlaceAtArgs<'_>) -> bool {
        true
    }

    fn can_update_at(&self, _args: CanUpdateAtArgs<'_>) -> bool {
        false
    }

    /// onBlockAdded in source code
    fn placed(&self, _args: PlacedArgs<'_>) {}

    fn player_placed(&self, _args: PlayerPlacedArgs<'_>) {}

    fn on_landed_upon(&self, args: OnLandedUponArgs<'_>) {
        if let Some(living) = args.entity.get_living_entity() {
            let reduced_fall_distance =
                args.fall_distance * (1.0 - args.block.fall_distance_reduction);
            living.handle_fall_damage(args.entity, reduced_fall_distance, 1.0);
        }
    }

    fn update_entity_movement_after_fall_on(&self, args: UpdateEntityMovementAfterFallOnArgs<'_>) {
        if args.block.bounce_restitution > 0.0 {
            bounce_entity_after_fall(args.entity, f64::from(args.block.bounce_restitution));
        } else {
            stop_vertical_movement_after_fall(args.entity);
        }
    }

    /// Called when a player starts digging this block, except in creative.
    fn attack(&self, _args: AttackArgs<'_>) {}

    fn broken(&self, _args: BrokenArgs<'_>) {}

    fn on_neighbor_update(&self, _args: OnNeighborUpdateArgs<'_>) {}

    /// Called if a block state is replaced or it replaces another state
    fn prepare(&self, _args: PrepareArgs<'_>) {}

    fn get_state_for_neighbor_update(
        &self,
        args: GetStateForNeighborUpdateArgs<'_>,
    ) -> BlockStateId {
        args.state_id
    }

    fn on_scheduled_tick(&self, _args: OnScheduledTickArgs<'_>) {}

    fn on_state_replaced(&self, _args: OnStateReplacedArgs<'_>) {}

    // --- Redstone/Comparator Methods ---

    /// Sides where redstone connects to
    fn emits_redstone_power(&self, _args: EmitsRedstonePowerArgs<'_>) -> bool {
        false
    }

    /// Weak redstone power, aka. block that should be powered needs to be directly next to the source block
    fn get_weak_redstone_power(&self, _args: GetRedstonePowerArgs<'_>) -> u8 {
        0
    }

    /// Strong redstone power. this can power a block that then gives power
    fn get_strong_redstone_power(&self, _args: GetRedstonePowerArgs<'_>) -> u8 {
        0
    }

    fn get_comparator_output(&self, _args: GetComparatorOutputArgs<'_>) -> Option<u8> {
        None
    }

    fn get_inside_collision_shape(&self, _args: GetInsideCollisionShapeArgs<'_>) -> BoundingBox {
        BoundingBox::full_block()
    }

    fn mirror(&self, block: &Block, state_id: BlockStateId, mirror: Mirror) -> &'static BlockState {
        block.mirror(state_id, mirror)
    }

    fn rotate(
        &self,
        block: &Block,
        state_id: BlockStateId,
        rotation: Rotation,
    ) -> &'static BlockState {
        block.rotate(state_id, rotation)
    }

    fn is_pathfindable(&self, state: &BlockState, computation_type: PathComputationType) -> bool {
        match computation_type {
            PathComputationType::Water => {
                World::get_fluid_from_state_id(state.id).has_tag(&tag::Fluid::MINECRAFT_WATER)
            }
            PathComputationType::Land | PathComputationType::Air => !state.is_full_cube(),
        }
    }
}

#[derive(Clone, Copy)]
pub struct BonemealArgs<'a> {
    /// Absent for dispenser and villager growth.
    pub player: Option<&'a Player>,
    pub world: &'a Arc<World>,
    pub block: &'a Block,
    pub position: &'a BlockPos,
    pub state_id: BlockStateId,
}

impl BonemealArgs<'_> {
    /// Growth hooks may replace either hand, move a player, remove the
    /// source block or add a marker. No inventory lock spans the callback.
    fn after_growth_hook(&self, allowed: impl FnOnce() -> bool) -> bool {
        use crate::entity::player::ItemUseSnapshot;
        let hands = self
            .player
            .map(|p| [Hand::Right, Hand::Left].map(|hand| ItemUseSnapshot::new(p, hand)));
        if !allowed()
            || self.world.get_block_state_id_if_loaded(self.position) != Some(self.state_id)
        {
            return false;
        }
        if let (Some(player), Some(hands)) = (self.player, hands) {
            return hands.iter().all(|hand| hand.unchanged(player))
                && self
                    .world
                    .get_player_by_uuid(player.gameprofile.id)
                    .is_some_and(|live| std::ptr::eq(live.as_ref(), player))
                && self.permits_growth(*self.position);
        }
        true
    }

    fn allow_structure_growth(
        &self,
        species: crate::plugin::api::events::world::structure_grow::TreeType,
        bone_meal: bool,
    ) -> bool {
        use crate::plugin::api::events::world::structure_grow::StructureGrowEvent;
        let Some(server) = self.world.server.upgrade() else {
            return self.player.is_none();
        };
        if !server.plugin_manager.has_handlers::<StructureGrowEvent>() {
            return true;
        }
        self.after_growth_hook(|| {
            let mut event = StructureGrowEvent::new(*self.position, species, bone_meal);
            server.plugin_manager.fire_blocking(&server, &mut event);
            !event.cancelled
        })
    }

    fn permits_growth(&self, position: BlockPos) -> bool {
        self.player
            .is_none_or(|p| self.world.item_build_access(p, position).is_some())
    }

    /// A successful click does not grant access to neighboring columns.
    pub(crate) fn plant(&self, pos: &BlockPos, state: BlockStateId, flags: BlockFlags) -> bool {
        let Some(player) = self.player else {
            self.world.set_block_state(pos, state, flags);
            return true;
        };
        let current = if pos == self.position {
            self.state_id
        } else if let Some(state) = self.world.get_block_state_id_if_loaded(pos) {
            state
        } else {
            return false;
        };
        self.world
            .set_block_from_item(player, *pos, current, state, flags)
    }

    /// Commit a stalk and its leaves together. Supports may be read-only.
    /// No neighbor callback can observe an intermediate plant.
    fn plant_column(
        &self,
        changes: &mut [sculith_world::chunk::BlockChange],
        guards: &[(BlockPos, BlockStateId)],
    ) -> bool {
        if let Some(player) = self.player {
            if !Arc::ptr_eq(self.world, &player.world()) {
                return false;
            }
            for change in changes.iter_mut() {
                let Some(access) = self.world.item_build_access(player, change.position) else {
                    return false;
                };
                change.access = access;
            }
        }
        if !self.world.level.try_change_block_group(changes, guards) {
            return false;
        }
        for change in changes {
            if change.expected != change.replacement {
                self.world.on_block_state_set(
                    &change.position,
                    change.expected,
                    change.replacement,
                    BlockFlags::NOTIFY_ALL,
                );
            }
        }
        true
    }

    fn grow_tall(&self, position: BlockPos, expected: BlockStateId, plant: &Block) -> bool {
        use sculith_data::block_properties::{DoubleBlockHalf, TallSeagrassLikeProperties};
        use sculith_world::chunk::{BlockChange, BuildAccess};

        let top = position.up();
        let Some(above) = self.world.get_block_state_id_if_loaded(&top) else {
            return false;
        };
        if plant == &Block::TALL_SEAGRASS {
            if above.to_block() != &Block::WATER {
                return false;
            }
        } else if !above.to_state().is_air() {
            return false;
        }
        let mut props = TallSeagrassLikeProperties::from_state_id(plant.default_state.id);
        props.half = DoubleBlockHalf::Lower;
        let lower = props.to_state_id(plant);
        props.half = DoubleBlockHalf::Upper;
        let upper = props.to_state_id(plant);
        let flags = BlockFlags::NOTIFY_LISTENERS | BlockFlags::SKIP_BLOCK_ADDED_CALLBACK;
        if let Some(player) = self.player {
            let pair = [
                BlockChange {
                    position,
                    expected,
                    replacement: lower,
                    access: BuildAccess::Player,
                },
                BlockChange {
                    position: top,
                    expected: above,
                    replacement: upper,
                    access: BuildAccess::Player,
                },
            ];
            self.world
                .commit_player_block_pair(player, pair, [flags; 2])
        } else {
            self.world.set_block_state(&position, lower, flags);
            self.world
                .set_block_state(&top, upper, BlockFlags::NOTIFY_LISTENERS);
            true
        }
    }
}

pub struct NormalUseArgs<'a> {
    pub server: &'a Server,
    pub world: &'a Arc<World>,
    pub block: &'a Block,
    pub position: &'a BlockPos,
    pub player: &'a Arc<Player>,
    pub hit: &'a BlockHitResult<'a>,
}

#[derive(Clone, Copy)]
pub struct GetScreenHandlerFactoryArgs<'a> {
    pub server: &'a Server,
    pub world: &'a Arc<World>,
    pub block: &'a Block,
    pub position: &'a BlockPos,
    pub player: &'a Arc<Player>,
}

pub struct UseWithItemArgs<'a> {
    pub server: &'a Server,
    pub world: &'a Arc<World>,
    pub block: &'a Block,
    pub position: &'a BlockPos,
    pub player: &'a Arc<Player>,
    pub hit: &'a BlockHitResult<'a>,
    pub item_stack: &'a mut ItemStack,
    pub equipment_slot: &'a EquipmentSlot,
}

pub struct BlockHitResult<'a> {
    pub face: &'a BlockDirection,
    pub cursor_pos: &'a Vector3<f32>,
}

impl BlockHitResult<'_> {
    /// Vanilla `SelectableSlotContainer.getHitSlot`.
    #[must_use]
    pub fn get_hit_slot(
        &self,
        block_facing: sculith_data::block_properties::HorizontalFacing,
        rows: usize,
        columns: usize,
    ) -> Option<usize> {
        use sculith_data::block_properties::HorizontalFacing;

        let hit_direction = self.face.to_horizontal_facing()?;
        if block_facing != hit_direction {
            return None;
        }
        let (rel_x, rel_y) = match hit_direction {
            HorizontalFacing::North => (1.0 - self.cursor_pos.x, self.cursor_pos.y),
            HorizontalFacing::South => (self.cursor_pos.x, self.cursor_pos.y),
            HorizontalFacing::West => (self.cursor_pos.z, self.cursor_pos.y),
            HorizontalFacing::East => (1.0 - self.cursor_pos.z, self.cursor_pos.y),
        };
        let row = Self::selectable_slot_section(1.0 - rel_y, rows);
        let column = Self::selectable_slot_section(rel_x, columns);
        Some(column + row * columns)
    }

    fn selectable_slot_section(relative_coordinate: f32, max_sections: usize) -> usize {
        let targeted_pixel = relative_coordinate * 16.0;
        let section_size = 16.0 / (max_sections as f32);
        ((targeted_pixel / section_size).floor() as isize).clamp(0, max_sections as isize - 1)
            as usize
    }
}

pub struct OnEntityCollisionArgs<'a> {
    pub server: &'a Server,
    pub world: &'a Arc<World>,
    pub block: &'a Block,
    pub state: &'a BlockState,
    pub position: &'a BlockPos,
    pub entity: &'a dyn EntityBase,
}

pub struct OnProjectileHitArgs<'a> {
    pub server: &'a Server,
    pub world: &'a Arc<World>,
    pub block: &'a Block,
    pub state: &'a BlockState,
    pub position: &'a BlockPos,
    pub projectile: &'a dyn EntityBase,
    pub hit_pos: &'a Vector3<f64>,
}

pub struct OnEntityStepArgs<'a> {
    pub world: &'a Arc<World>,
    pub block: &'a Block,
    pub state: &'a BlockState,
    pub position: &'a BlockPos,
    pub entity: &'a dyn EntityBase,
    pub below_supporting_block: bool,
}

pub struct ExplodeArgs<'a> {
    pub world: &'a Arc<World>,
    pub block: &'a Block,
    pub position: &'a BlockPos,
    pub explosion: &'a crate::world::Explosion<'a>,
}

pub struct OnSyncedBlockEventArgs<'a> {
    pub world: &'a Arc<World>,
    pub block: &'a Block,
    pub position: &'a BlockPos,
    pub r#type: u8,
    pub data: u8,
}

/// The player's block hit and held hand when using a block or placing an item.
pub struct BlockPlacement {
    pub clicked_pos: BlockPos,
    pub clicked_face: BlockDirection,
    pub cursor_pos: Vector3<f32>,
    pub hand: Hand,
}

pub struct OnPlaceArgs<'a> {
    pub server: &'a Server,
    pub world: &'a World,
    pub block: &'a Block,
    pub position: &'a BlockPos,
    pub direction: BlockDirection,
    pub player: &'a Player,
    pub replacing: BlockIsReplacing,
    pub placement: &'a BlockPlacement,
}

pub struct RandomTickArgs<'a> {
    pub world: &'a Arc<World>,
    pub block: &'a Block,
    pub position: &'a BlockPos,
}

pub struct CanPlaceAtArgs<'a> {
    pub server: Option<&'a Server>,
    pub world: Option<&'a World>,
    pub block_accessor: &'a dyn BlockAccessor,
    pub block: &'a Block,
    pub state: &'a BlockState,
    pub position: &'a BlockPos,
    pub direction: Option<BlockDirection>,
    pub player: Option<&'a Player>,
    pub placement: Option<&'a BlockPlacement>,
}

pub struct CanUpdateAtArgs<'a> {
    pub world: &'a World,
    pub block: &'a Block,
    pub state_id: BlockStateId,
    pub position: &'a BlockPos,
    pub direction: BlockDirection,
    pub player: &'a Player,
    pub placement: &'a BlockPlacement,
}

pub struct PlacedArgs<'a> {
    pub world: &'a Arc<World>,
    pub block: &'a Block,
    pub state_id: BlockStateId,
    pub old_state_id: BlockStateId,
    pub position: &'a BlockPos,
    pub notify: bool,
}

pub struct PlayerPlacedArgs<'a> {
    pub world: &'a Arc<World>,
    pub block: &'a Block,
    pub state_id: BlockStateId,
    pub position: &'a BlockPos,
    pub direction: BlockDirection,
    pub player: &'a Player,
}

pub struct OnLandedUponArgs<'a> {
    pub world: &'a Arc<World>,
    pub block: &'a Block,
    pub fall_distance: f32,
    pub entity: &'a dyn EntityBase,
}

pub struct UpdateEntityMovementAfterFallOnArgs<'a> {
    pub block: &'a Block,
    pub entity: &'a dyn EntityBase,
}

pub struct AttackArgs<'a> {
    pub world: &'a Arc<World>,
    pub block: &'a Block,
    pub state: &'a BlockState,
    pub position: &'a BlockPos,
    pub player: &'a Arc<Player>,
}

pub struct BrokenArgs<'a> {
    pub block: &'a Block,
    pub player: &'a Arc<Player>,
    pub position: &'a BlockPos,
    pub server: &'a Server,
    pub world: &'a Arc<World>,
    pub state: &'a BlockState,
}

pub struct OnNeighborUpdateArgs<'a> {
    pub world: &'a Arc<World>,
    pub block: &'a Block,
    pub position: &'a BlockPos,
    pub source_block: &'a Block,
    pub notify: bool,
}

pub struct PrepareArgs<'a> {
    pub world: &'a Arc<World>,
    pub block: &'a Block,
    pub state_id: BlockStateId,
    pub position: &'a BlockPos,
    pub flags: BlockFlags,
}

pub struct GetStateForNeighborUpdateArgs<'a> {
    pub world: &'a World,
    pub block: &'a Block,
    pub state_id: BlockStateId,
    pub position: &'a BlockPos,
    pub direction: BlockDirection,
    pub neighbor_position: &'a BlockPos,
    pub neighbor_state_id: BlockStateId,
}

pub struct OnScheduledTickArgs<'a> {
    pub world: &'a Arc<World>,
    pub block: &'a Block,
    pub position: &'a BlockPos,
}

pub struct OnStateReplacedArgs<'a> {
    pub world: &'a Arc<World>,
    pub block: &'a Block,
    pub old_state_id: BlockStateId,
    pub position: &'a BlockPos,
    pub moved: bool,
    /// The flags of the change that removed the block.
    pub flags: BlockFlags,
}

pub struct EmitsRedstonePowerArgs<'a> {
    pub block: &'a Block,
    pub state: &'a BlockState,
    pub direction: BlockDirection,
}

pub struct GetRedstonePowerArgs<'a> {
    pub world: &'a World,
    pub block: &'a Block,
    pub state: &'a BlockState,
    pub position: &'a BlockPos,
    pub direction: BlockDirection,
}

pub struct GetComparatorOutputArgs<'a> {
    pub world: &'a World,
    pub block: &'a Block,
    pub state: &'a BlockState,
    pub position: &'a BlockPos,
    /// Face of this block that the reading comparator sits against.
    pub direction: BlockDirection,
}

pub struct GetInsideCollisionShapeArgs<'a> {
    pub world: &'a World,
    pub block: &'a Block,
    pub state: &'a BlockState,
    pub position: &'a BlockPos,
}

#[derive(Clone)]
pub struct BlockEvent {
    pub pos: BlockPos,
    pub r#type: u8,
    pub data: u8,
}

pub fn drop_loot(
    world: &Arc<World>,
    block: &Block,
    pos: &BlockPos,
    experience: bool,
    params: &LootContextParameters,
) {
    let items = roll_block_drops(world, block, params);
    publish_block_drops(world, block, pos, experience, params, items, || {
        world.get_block_entity(pos)
    });
}

pub(crate) fn roll_block_drops(
    world: &Arc<World>,
    block: &Block,
    params: &LootContextParameters,
) -> Vec<ItemStack> {
    let Some(loot_table) = block.loot_table.and_then(|key| world.get_loot_table(key)) else {
        return Vec::new();
    };
    let params = LootContextParameters {
        world: Some(world),
        tool: Some(
            params
                .tool
                .clone()
                .unwrap_or_else(|| ItemStack::EMPTY.clone()),
        ),
        ..params.clone()
    };
    crate::world::loot::generate_loot_from_handle(&loot_table, rand::random(), &params)
}

pub(crate) fn publish_block_drops(
    world: &Arc<World>,
    block: &Block,
    pos: &BlockPos,
    experience: bool,
    params: &LootContextParameters,
    items: Vec<ItemStack>,
    block_entity: impl FnOnce() -> Option<Arc<dyn entities::BlockEntity>>,
) {
    if !items.is_empty() {
        let mut event = crate::plugin::block::block_drop_item::BlockDropItemEvent {
            block_pos: *pos,
            world: world.clone(),
            player: None,
            items,
            cancelled: false,
        };
        if let Some(server) = world.server.upgrade() {
            server.plugin_manager.fire_blocking(&server, &mut event);
        }
        if !event.cancelled {
            let block_entity = block_entity();
            for mut stack in event.items {
                if let Some(block_entity) = &block_entity
                    && Block::from_item_id(stack.item.id) == Some(block)
                {
                    block_entity.collect_item_components(&mut stack);
                }
                world.drop_stack(pos, stack);
            }
        }
    }

    if experience && let Some(experience) = block_experience_source(block, params.tool.as_ref()) {
        let amount = roll_block_experience(experience);
        if amount > 0 {
            let mut event = crate::plugin::block::block_exp::BlockExpEvent {
                block_pos: *pos,
                world: world.clone(),
                exp: amount,
            };
            if let Some(server) = world.server.upgrade() {
                server.plugin_manager.fire_blocking(&server, &mut event);
            }
            if event.exp > 0 {
                let spawn = if params.killed_by_player == Some(true) {
                    pos.to_centered_f64()
                } else {
                    pos.to_f64()
                };
                ExperienceOrbEntity::spawn(world, spawn, event.exp as u32);
            }
        }
    }
}

pub(crate) fn block_experience_source<'a>(
    block: &'a Block,
    tool: Option<&ItemStack>,
) -> Option<&'a IntProvider> {
    let source = &block.experience.as_ref()?.experience;
    let silk_touch = tool
        .is_some_and(|tool| tool.get_enchantment_level(&sculith_data::Enchantment::SILK_TOUCH) > 0);
    (!silk_touch).then_some(source)
}

pub(crate) fn roll_block_experience(source: &IntProvider) -> i32 {
    let mut random = RandomGenerator::Xoroshiro(Xoroshiro::from_seed(get_seed()));
    source.get(&mut random)
}

pub fn calc_block_breaking(player: &Player, state: &BlockState, block: &'static Block) -> f32 {
    let hardness = state.hardness;
    #[expect(clippy::float_cmp)]
    if hardness == -1.0 {
        // unbreakable
        return 0.0;
    }
    let can_harvest = player.can_harvest(state, block);
    block_breaking_progress(player.get_mining_speed(block), hardness, can_harvest)
}

pub(crate) fn block_breaking_progress(speed: f32, hardness: f32, can_harvest: bool) -> f32 {
    speed / hardness / if can_harvest { 30.0 } else { 100.0 }
}

#[derive(PartialEq, Eq, Debug)]
pub enum BlockIsReplacing {
    Itself(BlockStateId),
    Water(u8),
    Other,
    None,
}

impl BlockIsReplacing {
    #[must_use]
    /// Returns true if the block was a water source block.
    pub const fn water_source(&self) -> bool {
        match self {
            // Level 0 means the water is a source block
            Self::Water(level) => *level == 0,
            _ => false,
        }
    }
}

/// Vanilla `Block.isExceptionForConnection`.
#[must_use]
pub fn is_exception_for_connection(block: &Block) -> bool {
    block.has_tag(&tag::Block::MINECRAFT_LEAVES)
        || block == &Block::BARRIER
        || block == &Block::CARVED_PUMPKIN
        || block == &Block::JACK_O_LANTERN
        || block == &Block::MELON
        || block == &Block::PUMPKIN
        || block.has_tag(&tag::Block::MINECRAFT_SHULKER_BOXES)
}

/// Vanilla `Block.canSupportCenter`.
#[must_use]
pub fn can_support_center(
    block_accessor: &dyn BlockAccessor,
    pos: &BlockPos,
    direction: BlockDirection,
) -> bool {
    let (block, state) = block_accessor.get_block_and_state(pos);
    if direction == BlockDirection::Down
        && block.has_tag(&tag::Block::MINECRAFT_UNSTABLE_BOTTOM_CENTER)
    {
        return false;
    }
    state.is_center_solid(direction)
}

/// Vanilla `AbstractContainerMenu.getRedstoneSignalFromBlockEntity`: read a block
/// entity's own inventory as a comparator would.
#[must_use]
pub fn container_comparator_output(args: &GetComparatorOutputArgs<'_>) -> Option<u8> {
    let inventory = args
        .world
        .get_block_entity(args.position)?
        .get_inventory()?;
    Some(calculate_comparator_output(inventory.as_ref()))
}

pub fn calculate_comparator_output(inventory: &dyn sculith_inventory::Inventory) -> u8 {
    let size = inventory.size();
    if size == 0 {
        return 0;
    }
    let mut fill_sum = 0.0;
    let mut non_empty_count = 0;
    for i in 0..size {
        let stack = inventory.get_stack(i);
        if !stack.is_empty() {
            let max_stack = stack.get_max_stack_size() as f32;
            let count = stack.item_count as f32;
            fill_sum += count / max_stack;
            non_empty_count += 1;
        }
    }
    if non_empty_count == 0 {
        return 0;
    }
    let percentage = fill_sum / (size as f32);
    let output = 1.0 + percentage * 14.0;
    output.floor() as u8
}
