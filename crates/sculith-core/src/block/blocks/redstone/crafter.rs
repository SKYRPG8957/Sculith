use rand::{Rng, RngExt, rng};
use std::sync::Arc;
use std::sync::Mutex;

use crate::block::blocks::redstone::block_receives_redstone_power;
use crate::block::entities::crafter::CrafterBlockEntity;
use crate::block::entities::hopper::HopperBlockEntity;
use crate::block::registry::BlockActionResult;
use crate::block::{
    BlockBehaviour, GetComparatorOutputArgs, GetScreenHandlerFactoryArgs, NormalUseArgs,
    OnNeighborUpdateArgs, OnPlaceArgs, OnScheduledTickArgs, PlacedArgs,
};
use crate::entity::Entity;
use crate::entity::item::ItemEntity;
use crate::entity::player::advancement::trigger::AdvancementTrigger;
use crate::world::World;
use sculith_data::block_properties::{CrafterLikeProperties, HorizontalFacing, Orientation};
use sculith_data::entity::EntityType;
use sculith_data::item::Item;
use sculith_data::item_stack::ItemStack;
use sculith_data::translation;
use sculith_data::world::WorldEvent;
use sculith_data::{Block, BlockDirection, BlockStateId, FacingExt};
use sculith_inventory::crafter_screen_handler::CrafterScreenHandler;
use sculith_inventory::crafting::crafting_screen_handler::match_crafting_recipe;
use sculith_inventory::crafting::recipe_provider::RecipeProvider;
use sculith_inventory::crafting::recipes::RecipeInputInventory;
use sculith_inventory::player::player_inventory::PlayerInventory;
use sculith_inventory::screen_handler::{
    InventoryPlayer, ScreenHandlerFactory, SharedScreenHandler,
};
use sculith_inventory::{Inventory, PropertyDelegate};
use sculith_macros::sculith_block;
use sculith_util::math::position::BlockPos;
use sculith_util::math::vector3::Vector3;
use sculith_util::text::TextComponent;
use sculith_world::tick::TickPriority;
use sculith_world::world::BlockFlags;

mod delivery;

struct CrafterScreenFactory {
    crafter: Arc<CrafterBlockEntity>,
    recipe_manager: Arc<crate::server::RecipeManager>,
}

impl ScreenHandlerFactory for CrafterScreenFactory {
    fn create_screen_handler(
        &self,
        sync_id: u8,
        player_inventory: &Arc<PlayerInventory>,
        player: &dyn InventoryPlayer,
    ) -> Option<SharedScreenHandler> {
        let container: Arc<dyn RecipeInputInventory> = self.crafter.clone();
        let property_delegate: Arc<dyn PropertyDelegate> = self.crafter.clone();
        let recipe_provider: Arc<dyn RecipeProvider> = self.recipe_manager.clone();
        let handler = CrafterScreenHandler::new(
            sync_id,
            player_inventory,
            container,
            property_delegate,
            Some(recipe_provider),
            player.is_spectator(),
        );
        let screen_handler_arc = Arc::new(Mutex::new(handler));

        Some(screen_handler_arc as SharedScreenHandler)
    }

    fn get_display_name(&self) -> TextComponent {
        sculith_macros::translate_cross!(
            translation::java::CONTAINER_CRAFTER,
            translation::bedrock::CONTAINER_CRAFTER
        )
    }
}

fn triangle<R: Rng>(rng: &mut R, min: f64, max: f64) -> f64 {
    (rng.random::<f64>() - rng.random::<f64>()).mul_add(max, min)
}

const fn orientation_to_front(orientation: Orientation) -> BlockDirection {
    match orientation {
        Orientation::DownEast
        | Orientation::DownNorth
        | Orientation::DownSouth
        | Orientation::DownWest => BlockDirection::Down,
        Orientation::UpEast | Orientation::UpNorth | Orientation::UpSouth | Orientation::UpWest => {
            BlockDirection::Up
        }
        Orientation::NorthUp => BlockDirection::North,
        Orientation::SouthUp => BlockDirection::South,
        Orientation::WestUp => BlockDirection::West,
        Orientation::EastUp => BlockDirection::East,
    }
}

const fn to_normal_direction(direction: BlockDirection) -> Vector3<f64> {
    match direction {
        BlockDirection::North => Vector3::new(0., 0., -1.),
        BlockDirection::East => Vector3::new(1., 0., 0.),
        BlockDirection::South => Vector3::new(0., 0., 1.),
        BlockDirection::West => Vector3::new(-1., 0., 0.),
        BlockDirection::Up => Vector3::new(0., 1., 0.),
        BlockDirection::Down => Vector3::new(0., -1., 0.),
    }
}

const fn to_data3d(direction: BlockDirection) -> i32 {
    match direction {
        BlockDirection::Down => 0,
        BlockDirection::Up => 1,
        BlockDirection::North => 2,
        BlockDirection::South => 3,
        BlockDirection::West => 4,
        BlockDirection::East => 5,
    }
}

#[sculith_block("minecraft:crafter")]
pub struct CrafterBlock;

impl CrafterBlock {
    pub const CRAFTING_TICK_DELAY: u8 = 4;
    pub const MAX_CRAFTING_TICKS: i32 = 6;

    fn dispense_from(world: &Arc<World>, pos: &BlockPos, block: &Block) {
        let Some(block_entity) = world.get_block_entity(pos) else {
            return;
        };
        let Some(crafter) = block_entity.as_any().downcast_ref::<CrafterBlockEntity>() else {
            return;
        };

        let (current, state) = world.get_block_and_state_id(pos);
        if current != &Block::CRAFTER {
            return;
        }
        let orientation = CrafterLikeProperties::from_state_id(state).orientation;
        let server = world.server.upgrade();
        let grid = crafter.recipe_grid();
        let recipe = match_crafting_recipe(
            &grid,
            server
                .as_deref()
                .map(|s| &*s.recipe_manager as &dyn RecipeProvider),
        );
        let Some(recipe) = recipe.filter(|result| {
            result.count > 0
                && Item::from_registry_key(
                    result
                        .item_id
                        .strip_prefix("minecraft:")
                        .unwrap_or(&result.item_id),
                )
                .is_some()
        }) else {
            world.sync_world_event(WorldEvent::SoundCrafterFail, *pos, 0);
            return;
        };

        let mut result = recipe.to_item_stack();
        let recipe_id = format!("minecraft:{}", result.item.registry_key);
        if let Some(server) = &server {
            crate::world::map::resolve_map_post_processing(&mut result, server);
            let mut event =
                crate::plugin::api::events::block::crafter_craft::CrafterCraftEvent::new(
                    *pos,
                    world.clone(),
                    result,
                );
            server.plugin_manager.fire_blocking(server, &mut event);
            if event.cancelled {
                return;
            }
            result = event.result;
        }

        if result.is_empty() {
            return;
        }
        let inputs = grid
            .items
            .into_inner()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut outputs = vec![result];
        for (slot, ingredient) in inputs.iter().enumerate() {
            if !ingredient.is_empty()
                && let Some(remainder) = recipe.remaining_item_for_slot(slot, ingredient)
                && !remainder.is_empty()
            {
                outputs.push(remainder);
            }
        }
        if server
            .as_ref()
            .is_some_and(|server| outputs.iter().any(|stack| !server.content.item(stack.item)))
            || !delivery::deliver(world, crafter, &inputs, orientation, outputs)
        {
            return;
        }

        // Callbacks may have lowered power or replaced the block. Only change
        // the animation property on the original, still-live crafter.
        let (current, state) = world.get_block_and_state_id(pos);
        if current == &Block::CRAFTER && crafter.is_live(world) {
            let mut props = CrafterLikeProperties::from_state_id(state);
            crafter.set_crafting_ticks_remaining(Self::MAX_CRAFTING_TICKS);
            props.crafting = true;
            world.set_block_state(pos, props.to_state_id(block), BlockFlags::NOTIFY_LISTENERS);
        }
        let center_pos = pos.to_centered_f64();
        let players = world.players.load();
        for player in players.iter() {
            let p = player.position();
            if (p.x - center_pos.x).abs() <= 8.5
                && (p.y - center_pos.y).abs() <= 8.5
                && (p.z - center_pos.z).abs() <= 8.5
            {
                player.trigger_advancement(AdvancementTrigger::CrafterRecipeCrafted {
                    recipe_id: recipe_id.clone(),
                });
            }
        }
    }

    fn make_drop(
        world: &Arc<World>,
        pos: &BlockPos,
        drop_stack: ItemStack,
        direction: BlockDirection,
    ) -> Arc<ItemEntity> {
        let facing_normal = to_normal_direction(direction);
        let mut spawn_pos = pos.to_centered_f64().add(&(facing_normal * 0.7));
        spawn_pos.y -= match direction {
            BlockDirection::Up | BlockDirection::Down => 0.125,
            _ => 0.15625,
        };

        let entity = Entity::new(world.clone(), spawn_pos, &EntityType::ITEM);
        let rd = rng().random::<f64>().mul_add(0.1, 0.2);
        let velocity = Vector3::new(
            triangle(&mut rng(), facing_normal.x * rd, 0.017_227_5 * 6.),
            triangle(&mut rng(), 0.2, 0.017_227_5 * 6.),
            triangle(&mut rng(), facing_normal.z * rd, 0.017_227_5 * 6.),
        );

        Arc::new(ItemEntity::new_with_velocity(
            entity, drop_stack, velocity, 40,
        ))
    }
}

impl BlockBehaviour for CrafterBlock {
    fn normal_use(&self, args: NormalUseArgs<'_>) -> BlockActionResult {
        if let Some(factory) = self.get_screen_handler_factory(GetScreenHandlerFactoryArgs {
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

    fn get_screen_handler_factory(
        &self,
        args: GetScreenHandlerFactoryArgs<'_>,
    ) -> Option<Box<dyn ScreenHandlerFactory>> {
        let block_entity = args.world.get_block_entity(args.position)?;
        let crafter = Arc::downcast::<CrafterBlockEntity>(block_entity).ok()?;
        Some(Box::new(CrafterScreenFactory {
            crafter,
            recipe_manager: args.server.recipe_manager.clone(),
        }))
    }

    fn on_place(&self, args: OnPlaceArgs<'_>) -> BlockStateId {
        let mut props = CrafterLikeProperties::default(args.block);
        let facing = args
            .player
            .living_entity
            .entity
            .get_facing()
            .opposite()
            .to_block_direction();
        let horizontal = args.player.living_entity.entity.get_horizontal_facing();
        props.orientation = match facing {
            BlockDirection::Down => match horizontal {
                HorizontalFacing::North => Orientation::DownSouth,
                HorizontalFacing::South => Orientation::DownNorth,
                HorizontalFacing::East => Orientation::DownWest,
                HorizontalFacing::West => Orientation::DownEast,
            },
            BlockDirection::Up => match horizontal {
                HorizontalFacing::North => Orientation::UpNorth,
                HorizontalFacing::South => Orientation::UpSouth,
                HorizontalFacing::East => Orientation::UpEast,
                HorizontalFacing::West => Orientation::UpWest,
            },
            BlockDirection::North => Orientation::NorthUp,
            BlockDirection::South => Orientation::SouthUp,
            BlockDirection::East => Orientation::EastUp,
            BlockDirection::West => Orientation::WestUp,
        };
        props.triggered = block_receives_redstone_power(args.world, args.position);
        props.to_state_id(args.block)
    }

    fn placed(&self, args: PlacedArgs<'_>) {
        let state = args.world.get_block_state(args.position);
        let props = CrafterLikeProperties::from_state_id(state.id);
        let crafter_block_entity = CrafterBlockEntity::new(*args.position);
        crafter_block_entity.set_triggered(props.triggered);
        args.world.add_block_entity(Arc::new(crafter_block_entity));

        if props.triggered {
            args.world.schedule_block_tick(
                args.block,
                *args.position,
                super::tick_offset(Self::CRAFTING_TICK_DELAY),
                TickPriority::Normal,
            );
        }
    }

    fn on_neighbor_update(&self, args: OnNeighborUpdateArgs<'_>) {
        let powered = block_receives_redstone_power(args.world, args.position);
        let mut props =
            CrafterLikeProperties::from_state_id(args.world.get_block_state(args.position).id);

        if powered && !props.triggered {
            props.triggered = true;
            args.world.schedule_block_tick(
                args.block,
                *args.position,
                super::tick_offset(Self::CRAFTING_TICK_DELAY),
                TickPriority::Normal,
            );
            args.world.set_block_state(
                args.position,
                props.to_state_id(args.block),
                BlockFlags::NOTIFY_LISTENERS,
            );
            if let Some(be) = args.world.get_block_entity(args.position)
                && let Some(crafter) = be.as_any().downcast_ref::<CrafterBlockEntity>()
            {
                crafter.set_triggered(true);
            }
        } else if !powered && props.triggered {
            props.triggered = false;
            props.crafting = false;
            args.world.set_block_state(
                args.position,
                props.to_state_id(args.block),
                BlockFlags::NOTIFY_LISTENERS,
            );
            if let Some(be) = args.world.get_block_entity(args.position)
                && let Some(crafter) = be.as_any().downcast_ref::<CrafterBlockEntity>()
            {
                crafter.set_triggered(false);
            }
        }
    }

    fn on_scheduled_tick(&self, args: OnScheduledTickArgs<'_>) {
        Self::dispense_from(args.world, args.position, args.block);
    }

    fn get_comparator_output(&self, args: GetComparatorOutputArgs<'_>) -> Option<u8> {
        if let Some(block_entity) = args.world.get_block_entity(args.position) {
            let crafter = block_entity.as_any().downcast_ref::<CrafterBlockEntity>()?;
            Some(crafter.get_redstone_signal())
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests;
