use std::sync::Arc;
use std::sync::Mutex;

use sculith_data::translation;
use sculith_inventory::PropertyDelegate;
use sculith_inventory::beacon_screen_handler::create_beacon_handler;
use sculith_inventory::player::player_inventory::PlayerInventory;
use sculith_inventory::screen_handler::{
    InventoryPlayer, ScreenHandlerFactory, SharedScreenHandler,
};
use sculith_macros::sculith_block;
use sculith_util::text::TextComponent;

use crate::block::entities::beacon::BeaconBlockEntity;
use crate::block::registry::BlockActionResult;
use crate::block::{BlockBehaviour, GetScreenHandlerFactoryArgs, NormalUseArgs};

#[cfg(test)]
mod tests;

struct BeaconScreenFactory(Arc<dyn PropertyDelegate>);

impl ScreenHandlerFactory for BeaconScreenFactory {
    fn create_screen_handler(
        &self,
        sync_id: u8,
        player_inventory: &Arc<PlayerInventory>,
        _player: &dyn InventoryPlayer,
    ) -> Option<SharedScreenHandler> {
        let handler = create_beacon_handler(sync_id, player_inventory, self.0.clone());
        Some(Arc::new(Mutex::new(handler)))
    }

    fn get_display_name(&self) -> TextComponent {
        sculith_macros::translate_cross!(
            translation::java::CONTAINER_BEACON,
            translation::bedrock::CONTAINER_BEACON
        )
    }
}

#[sculith_block("minecraft:beacon")]
pub struct BeaconBlock;

impl BlockBehaviour for BeaconBlock {
    fn normal_use(&self, args: NormalUseArgs<'_>) -> BlockActionResult {
        self.get_screen_handler_factory(GetScreenHandlerFactoryArgs {
            server: args.server,
            world: args.world,
            block: args.block,
            position: args.position,
            player: args.player,
        })
        .map_or(BlockActionResult::Fail, |factory| {
            if args
                .player
                .open_handled_screen(factory.as_ref(), Some(*args.position))
                .is_some()
            {
                args.player.increment_stat(
                    sculith_data::statistic::StatisticCategory::Custom,
                    sculith_data::statistic::CustomStatistic::InteractWithBeacon as i32,
                    1,
                );
            }

            BlockActionResult::Success
        })
    }

    fn get_screen_handler_factory(
        &self,
        args: GetScreenHandlerFactoryArgs<'_>,
    ) -> Option<Box<dyn ScreenHandlerFactory>> {
        let block_entity = args.world.get_block_entity(args.position)?;
        let beacon = block_entity.as_any().downcast_ref::<BeaconBlockEntity>()?;
        beacon.refresh_levels(args.world);
        Some(Box::new(BeaconScreenFactory(
            block_entity.to_property_delegate()?,
        )))
    }
}
