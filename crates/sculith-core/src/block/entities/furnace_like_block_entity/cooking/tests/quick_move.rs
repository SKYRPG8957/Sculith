use super::named_cooking;
use crate::{entity::player::Player, server::Server};
use sculith_data::{Block, item::Item, item_stack::ItemStack};
use sculith_protocol::{
    bedrock::{
        network_item::{ContainerName, FullContainerName},
        server::item_stack_request::{
            ItemStackRequest, ItemStackRequestAction, ItemStackRequestSlotInfo, SItemStackRequest,
        },
    },
    codec::{
        item_stack_seralizer::OptionalItemStackHash,
        recipe::{DynamicRecipe, OwnedCookingRecipeType, OwnedRecipeIngredient},
        var_int::VarInt,
    },
    java::server::play::{SClickSlot, SlotActionType},
};
use sculith_util::math::position::BlockPos;
use sculith_world::world::BlockFlags;
use std::sync::Arc;

fn shift_hotbar(player: &Arc<Player>, server: &Arc<Server>, window: u8) {
    player.on_slot_click(
        SClickSlot {
            sync_id: VarInt(i32::from(window)),
            revision: VarInt(0),
            slot: 30,
            button: 0,
            mode: SlotActionType::QuickMove,
            length_of_array: VarInt(0),
            array_of_changed_slots: Vec::new(),
            carried_item: OptionalItemStackHash(None),
        },
        server,
    );
}

fn place_from_hotbar(request: i32, uid: i32, target: ContainerName) -> SItemStackRequest {
    let slot = |container_name, stack_id| ItemStackRequestSlotInfo {
        container_name: FullContainerName {
            container_name,
            dynamic_id: None,
        },
        slot_id: 0,
        stack_id,
    };
    SItemStackRequest {
        requests: vec![ItemStackRequest {
            request_id: VarInt(request),
            actions: vec![ItemStackRequestAction::Place {
                count: 1,
                source: slot(ContainerName::HotBar, uid),
                destination: slot(target, 0),
            }],
            filter_strings: Vec::new(),
            filter_cause: 0,
        }],
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dynamic_cooking_transfers_follow_live_recipes() -> Result<(), Box<dyn std::error::Error>> {
    let root = tempfile::tempdir()?;
    crate::content::install_for_test(&root)?;
    let (server, world, [bedrock, java], client) =
        crate::net::bedrock::mixed_content_session(&root, "all").await;
    let simple =
        |item: &Item| named_cooking(OwnedRecipeIngredient::Simple(item.registry_key.into()), 2);
    let cases = [
        (
            &Block::FURNACE,
            &Item::HEART_OF_THE_SEA,
            ContainerName::FurnaceIngredient,
            OwnedCookingRecipeType::Smelting(simple(&Item::HEART_OF_THE_SEA)),
        ),
        (
            &Block::BLAST_FURNACE,
            &Item::ECHO_SHARD,
            ContainerName::BlastFurnaceIngredient,
            OwnedCookingRecipeType::Blasting(simple(&Item::ECHO_SHARD)),
        ),
        (
            &Block::SMOKER,
            &Item::RED_CANDLE,
            ContainerName::SmokerIngredient,
            OwnedCookingRecipeType::Smoking(named_cooking(
                OwnedRecipeIngredient::Tagged("#minecraft:candles".into()),
                2,
            )),
        ),
    ];
    for (offset, (block, item, target, recipe)) in (0..).zip(cases) {
        let pos = BlockPos::new(10 + offset, 100, 11);
        world.set_block_state(&pos, block.default_state.id, BlockFlags::FORCE_STATE);
        let device = world.get_block_entity(&pos).ok_or("missing appliance")?;
        let slots = device.clone().get_inventory().ok_or("missing inventory")?;
        let open = |player: &Arc<Player>| {
            let factory = server
                .block_registry
                .get_screen_handler_factory(block, player, &pos, &server, &world)?;
            player.open_handled_screen(factory.as_ref(), Some(pos))
        };
        let window = open(&java).ok_or("missing Java menu")?;
        open(&bedrock).ok_or("missing Bedrock menu")?;
        server
            .recipe_manager
            .register_plugin_recipes("kiln", [DynamicRecipe::Cooking(recipe)]);

        // Bedrock supplies an explicit destination. Java must choose the same slot.
        bedrock.inventory.set_slot(0, ItemStack::new(1, item));
        let uid = bedrock.inventory.get_slot(0).uid.get();
        client.handle_item_stack_request(&bedrock, place_from_hotbar(-3 - 2 * offset, uid, target));
        assert!(bedrock.inventory.get_slot(0).is_empty());
        assert_eq!(slots.get_stack(0).item.id, item.id);
        assert_eq!(slots.get_stack(0).item_count, 1);

        java.inventory.set_slot(0, ItemStack::new(1, item));
        shift_hotbar(&java, &server, window);
        assert!(java.inventory.get_slot(0).is_empty());
        assert_eq!(slots.get_stack(0).item_count, 2);
        java.inventory.set_slot(0, ItemStack::new(1, &Item::COAL));
        shift_hotbar(&java, &server, window);
        assert_eq!(slots.get_stack(1).item.id, Item::COAL.id);
        for _ in 0..12 {
            device.tick(&world);
        }
        assert_eq!(slots.get_stack(0).item_count, 1);
        assert_eq!(slots.get_stack(2).item_count, 2);

        assert!(server.recipe_manager.remove_plugin_recipes("kiln"));
        java.inventory.set_slot(0, ItemStack::new(1, item));
        shift_hotbar(&java, &server, window);
        assert_eq!(slots.get_stack(0).item_count, 1);
        java.close_handled_screen();
        bedrock.close_handled_screen();
    }
    world.players.store(Arc::default());
    java.client.java().ok_or("missing Java client")?.close();
    client.close().await;
    world.level.shutdown().await;
    Ok(())
}
