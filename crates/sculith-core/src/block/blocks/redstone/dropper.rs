use super::dispenser::{DispenserBlock, to_data3d};
use std::sync::Arc;
use std::sync::Mutex;

use crate::block::blocks::redstone::block_receives_redstone_power;
use crate::block::registry::BlockActionResult;
use crate::block::{
    BlockBehaviour, GetComparatorOutputArgs, GetScreenHandlerFactoryArgs, NormalUseArgs,
    OnNeighborUpdateArgs, OnPlaceArgs, OnScheduledTickArgs, PlacedArgs,
};
use crate::entity::EntityBase;

use crate::block::entities::dropper::DropperBlockEntity;
use crate::block::entities::hopper::HopperBlockEntity;
use sculith_data::BlockStateId;
use sculith_data::world::WorldEvent;
use sculith_data::{FacingExt, translation};
use sculith_inventory::Inventory;
use sculith_inventory::generic_container_screen_handler::create_generic_3x3;
use sculith_inventory::player::player_inventory::PlayerInventory;
use sculith_inventory::screen_handler::{
    InventoryPlayer, ScreenHandlerFactory, SharedScreenHandler,
};
use sculith_macros::sculith_block;
use sculith_util::text::TextComponent;
use sculith_world::tick::TickPriority;
use sculith_world::world::BlockFlags;

struct DropperScreenFactory(Arc<dyn Inventory>);

impl ScreenHandlerFactory for DropperScreenFactory {
    fn create_screen_handler(
        &self,
        sync_id: u8,
        player_inventory: &Arc<PlayerInventory>,
        player: &dyn InventoryPlayer,
    ) -> Option<SharedScreenHandler> {
        let handler = create_generic_3x3(sync_id, player_inventory, self.0.clone(), player);
        let screen_handler_arc = Arc::new(Mutex::new(handler));

        Some(screen_handler_arc as SharedScreenHandler)
    }

    fn get_display_name(&self) -> TextComponent {
        sculith_macros::translate_cross!(
            translation::java::CONTAINER_DROPPER,
            translation::bedrock::CONTAINER_DROPPER
        )
    }
}

#[sculith_block("minecraft:dropper")]
pub struct DropperBlock;

type DispenserLikeProperties = sculith_data::block_properties::DispenserLikeProperties;

impl BlockBehaviour for DropperBlock {
    fn normal_use(&self, args: NormalUseArgs<'_>) -> BlockActionResult {
        if let Some(factory) = self.get_screen_handler_factory(GetScreenHandlerFactoryArgs {
            server: args.server,
            world: args.world,
            block: args.block,
            position: args.position,
            player: args.player,
        }) {
            args.player.increment_stat(
                sculith_data::statistic::StatisticCategory::Custom,
                sculith_data::statistic::CustomStatistic::InspectDropper as i32,
                1,
            );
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
        let inventory = block_entity.get_inventory()?;
        Some(Box::new(DropperScreenFactory(inventory)))
    }

    fn on_place(&self, args: OnPlaceArgs<'_>) -> BlockStateId {
        let mut props = DispenserLikeProperties::default(args.block);
        props.facing = args.player.get_entity().get_facing().opposite();
        props.to_state_id(args.block)
    }

    fn placed(&self, args: PlacedArgs<'_>) {
        let dropper_block_entity = DropperBlockEntity::new(*args.position);
        args.world.add_block_entity(Arc::new(dropper_block_entity));
    }

    fn on_neighbor_update(&self, args: OnNeighborUpdateArgs<'_>) {
        let powered = block_receives_redstone_power(args.world, args.position)
            || block_receives_redstone_power(args.world, &args.position.up());

        let mut props =
            DispenserLikeProperties::from_state_id(args.world.get_block_state(args.position).id);

        if powered && !props.triggered {
            args.world.schedule_block_tick(
                args.block,
                *args.position,
                super::tick_offset(4),
                TickPriority::Normal,
            );
            props.triggered = true;
            args.world.set_block_state(
                args.position,
                props.to_state_id(args.block),
                BlockFlags::NOTIFY_LISTENERS,
            );
        } else if !powered && props.triggered {
            props.triggered = false;
            args.world.set_block_state(
                args.position,
                props.to_state_id(args.block),
                BlockFlags::NOTIFY_LISTENERS,
            );
        }
    }

    fn on_scheduled_tick(&self, args: OnScheduledTickArgs<'_>) {
        let (_block, state) = args.world.get_block_and_state(args.position);
        if let Some(block_entity) = args.world.get_block_entity(args.position) {
            let Some(dropper) = block_entity.as_any().downcast_ref::<DropperBlockEntity>() else {
                return;
            };

            if let Some((slot_index, mut item)) = dropper.get_random_slot() {
                let props = DispenserLikeProperties::from_state_id(state.id);
                let direction = props.facing.to_block_direction();
                let target_pos = args.position.offset(direction.to_offset());

                if let Some(container) =
                    HopperBlockEntity::get_container_at(args.world, &target_pos)
                {
                    let backup = item.clone();
                    let one_item = item.split(1);

                    if HopperBlockEntity::add_item(
                        Some(dropper),
                        container.as_ref(),
                        one_item,
                        Some(direction.opposite()),
                    )
                    .is_empty()
                    {
                        dropper.set_stack(slot_index, item);
                    } else {
                        dropper.set_stack(slot_index, backup);
                    }
                    return;
                }

                if !DispenserBlock::eject_item_if(
                    args.world,
                    args.position,
                    props.facing,
                    item.copy_with_count(1),
                    || {
                        let (block, state) = args.world.get_block_and_state(args.position);
                        if block.id != args.block.id
                            || DispenserLikeProperties::from_state_id(state.id).facing
                                != props.facing
                            || !args
                                .world
                                .get_block_entity(args.position)
                                .is_some_and(|live| Arc::ptr_eq(&live, &block_entity))
                        {
                            return false;
                        }
                        let Ok(mut slots) = dropper.items.try_write() else {
                            return false;
                        };
                        let current = &mut slots[slot_index];
                        if current.uid != item.uid || !current.are_equal(&item) {
                            return false;
                        }
                        current.decrement(1);
                        dropper.mark_dirty();
                        true
                    },
                ) {
                    return;
                }
                args.world
                    .sync_world_event(WorldEvent::SoundDispenserDispense, *args.position, 0);

                args.world.sync_world_event(
                    WorldEvent::ParticlesShootSmoke,
                    *args.position,
                    to_data3d(props.facing),
                );
            } else {
                args.world
                    .sync_world_event(WorldEvent::SoundDispenserFail, *args.position, 0);
            }
        }
    }

    fn get_comparator_output(&self, args: GetComparatorOutputArgs<'_>) -> Option<u8> {
        crate::block::container_comparator_output(&args)
    }
}
