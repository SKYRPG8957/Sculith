//! Item stack requests a modified client can send, checked against the shared inventory.

use super::*;
use crate::block::blocks::lectern::LecternBlock;
use sculith_data::{Block, item::Item, item_stack::ItemStack};
use sculith_protocol::{
    bedrock::{
        network_item::{ContainerName as Name, FullContainerName},
        server::item_stack_request::{
            ItemStackRequest, ItemStackRequestAction as Action, ItemStackRequestSlotInfo,
            SItemStackRequest,
        },
    },
    codec::{var_int::VarInt, var_uint::VarUInt},
};
use sculith_util::math::position::BlockPos;
use sculith_world::world::BlockFlags;

type TestResult = Result<(), Box<dyn std::error::Error>>;

struct Menu {
    _directory: tempfile::TempDir,
    _server: Arc<crate::server::Server>,
    world: Arc<crate::world::World>,
    player: Arc<Player>,
    client: Arc<BedrockClient>,
}

impl Menu {
    async fn open(block: &'static Block) -> Result<Self, Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        crate::content::install_for_test(&directory)?;
        let (server, world, [player, _], client) = mixed_content_session(&directory, "all").await;
        let position = BlockPos::new(10, 100, 11);
        world.set_block_state(&position, block.default_state.id, BlockFlags::FORCE_STATE);
        if block == &Block::LECTERN {
            LecternBlock::set_has_book(&world, &position, true);
        }
        if block != &Block::AIR {
            let factory = server
                .block_registry
                .get_screen_handler_factory(block, &player, &position, &server, &world)
                .ok_or("menu")?;
            player
                .open_handled_screen(factory.as_ref(), Some(position))
                .ok_or("open menu")?;
        }
        Ok(Self {
            _directory: directory,
            _server: server,
            world,
            player,
            client,
        })
    }

    fn slot(&self, index: usize) -> ItemStack {
        let screen = self
            .player
            .current_screen_handler
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let screen = screen
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        screen.get_behaviour().slots[index].get_cloned_stack()
    }

    fn set_slot(&self, index: usize, stack: ItemStack) {
        let screen = self
            .player
            .current_screen_handler
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let screen = screen
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        screen.get_behaviour().slots[index].set_stack(stack);
    }

    fn cursor(&self) -> ItemStack {
        let screen = self
            .player
            .current_screen_handler
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let screen = screen
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        screen
            .get_behaviour()
            .cursor_stack
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    fn send(&self, actions: Vec<Action>) {
        self.client.handle_item_stack_request(
            &self.player,
            SItemStackRequest {
                requests: vec![ItemStackRequest {
                    request_id: VarInt(-1),
                    actions,
                    filter_strings: Vec::new(),
                    filter_cause: 0,
                }],
            },
        );
    }

    /// Everything of this kind the player could end up owning.
    fn owned(&self, item: &Item) -> u32 {
        let count = |stack: &ItemStack| {
            if stack.item.id == item.id {
                u32::from(stack.item_count)
            } else {
                0
            }
        };
        let held: u32 = (0..36)
            .map(|index| count(&self.player.inventory.get_slot(index)))
            .sum();
        let dropped: u32 = self
            .world
            .entities
            .load()
            .iter()
            .filter_map(|entity| {
                entity
                    .cast_any()
                    .downcast_ref::<crate::entity::item::ItemEntity>()
                    .map(|entity| {
                        count(
                            &entity
                                .get_item_stack()
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner),
                        )
                    })
            })
            .sum();
        held + dropped + count(&self.cursor())
    }
}

const fn at(container_name: Name, slot_id: u8) -> ItemStackRequestSlotInfo {
    ItemStackRequestSlotInfo {
        container_name: FullContainerName {
            container_name,
            dynamic_id: None,
        },
        slot_id,
        stack_id: 0,
    }
}

const fn place(
    count: u8,
    source: ItemStackRequestSlotInfo,
    destination: ItemStackRequestSlotInfo,
) -> Action {
    Action::Place {
        count,
        source,
        destination,
    }
}

const fn output() -> ItemStackRequestSlotInfo {
    at(Name::CreatedOutput, 50)
}

/// A recipe turning one stone into one item, with that item.
fn stone_recipe(menu: &Menu) -> Result<(VarUInt, &'static Item), Box<dyn std::error::Error>> {
    for recipe in sculith_data::bedrock_recipe::STONECUTTER_RECIPES {
        menu.set_slot(0, ItemStack::new(1, &Item::STONE));
        let id = VarUInt(recipe.network_id);
        menu.send(vec![
            Action::CraftRecipe {
                recipe_id: VarUInt(id.0),
                repetitions: 1,
            },
            place(1, output(), at(Name::HotBar, 0)),
        ]);
        let crafted = menu.player.inventory.get_slot(0);
        menu.player.inventory.set_slot(0, ItemStack::EMPTY.clone());
        if crafted.item_count == 1 && menu.slot(0).is_empty() {
            return Ok((id, crafted.item));
        }
    }
    Err("no stonecutter recipe for stone".into())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unknown_slots_are_refused_without_touching_items() -> TestResult {
    for block in [&Block::AIR, &Block::LECTERN, &Block::ANVIL] {
        let menu = Menu::open(block).await?;
        menu.player
            .inventory
            .set_slot(0, ItemStack::new(3, &Item::DIAMOND));
        for name in [
            Name::HotBar,
            Name::Inventory,
            Name::CombinedHotBarAndInventory,
            Name::LevelEntity,
        ] {
            for id in [46, 200, u8::MAX] {
                menu.send(vec![place(1, at(name, id), at(Name::Cursor, 0))]);
                menu.send(vec![place(1, at(Name::HotBar, 0), at(name, id))]);
                menu.send(vec![Action::Swap {
                    slot1: at(Name::HotBar, 0),
                    slot2: at(name, id),
                }]);
                assert_eq!(menu.player.inventory.get_slot(0).item_count, 3);
                assert!(menu.cursor().is_empty());
            }
        }
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn moving_a_stack_onto_itself_keeps_its_size() -> TestResult {
    let menu = Menu::open(&Block::ANVIL).await?;
    menu.set_slot(0, ItemStack::new(20, &Item::DIAMOND));
    let input = || at(Name::AnvilInput, 0);
    menu.send(vec![place(20, input(), input())]);
    assert_eq!(menu.slot(0).item_count, 20);

    // The same hotbar stack has two addresses.
    menu.player
        .inventory
        .set_slot(0, ItemStack::new(20, &Item::EMERALD));
    menu.send(vec![
        place(1, input(), at(Name::Cursor, 0)),
        place(
            20,
            at(Name::HotBar, 0),
            at(Name::CombinedHotBarAndInventory, 0),
        ),
    ]);
    assert_eq!(menu.owned(&Item::EMERALD), 20);
    assert_eq!(menu.slot(0).item_count, 20);
    assert!(menu.cursor().is_empty());

    menu.send(vec![place(1, input(), at(Name::Cursor, 0))]);
    assert_eq!(menu.slot(0).item_count, 19);
    menu.send(vec![place(1, at(Name::Cursor, 0), at(Name::Cursor, 0))]);
    assert_eq!(menu.cursor().item_count, 1);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stacks_stay_within_their_item_limit() -> TestResult {
    let menu = Menu::open(&Block::ANVIL).await?;
    let totem = || ItemStack::new(1, &Item::TOTEM_OF_UNDYING);
    let input = || at(Name::AnvilInput, 0);
    menu.set_slot(0, totem());
    menu.player.inventory.set_slot(0, totem());
    menu.send(vec![place(1, input(), at(Name::HotBar, 0))]);
    assert_eq!(menu.slot(0).item_count, 1);
    assert_eq!(menu.player.inventory.get_slot(0).item_count, 1);

    menu.set_slot(0, ItemStack::new(40, &Item::DIAMOND));
    menu.player
        .inventory
        .set_slot(1, ItemStack::new(30, &Item::DIAMOND));
    menu.send(vec![place(40, input(), at(Name::HotBar, 1))]);
    assert_eq!(menu.slot(0).item_count, 40);
    assert_eq!(menu.player.inventory.get_slot(1).item_count, 30);
    // Filling the stack exactly is an ordinary move.
    menu.send(vec![place(34, input(), at(Name::HotBar, 1))]);
    assert_eq!(menu.slot(0).item_count, 6);
    assert_eq!(menu.player.inventory.get_slot(1).item_count, 64);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stonecutting_pays_for_every_result() -> TestResult {
    let menu = Menu::open(&Block::STONECUTTER).await?;
    let (recipe_id, result) = stone_recipe(&menu)?;
    let craft = |repetitions| Action::CraftRecipe {
        recipe_id: VarUInt(recipe_id.0),
        repetitions,
    };

    menu.set_slot(0, ItemStack::new(1, &Item::STONE));
    menu.send(vec![craft(64), place(64, output(), at(Name::HotBar, 0))]);
    assert_eq!(menu.owned(result), 0);
    assert_eq!(menu.slot(0).item_count, 1);

    // The client reports the input it used. The craft has charged it already.
    menu.set_slot(0, ItemStack::new(8, &Item::STONE));
    menu.send(vec![
        craft(5),
        Action::Consume {
            count: 5,
            source: at(Name::StonecutterInput, 0),
        },
        place(5, output(), at(Name::HotBar, 0)),
    ]);
    assert_eq!(menu.owned(result), 5);
    assert_eq!(menu.slot(0).item_count, 3);

    // The menu previews its next result while input remains.
    menu.send(vec![
        craft(1),
        place(
            1,
            at(Name::StonecutterResultPreview, 1),
            at(Name::HotBar, 0),
        ),
        place(1, output(), at(Name::HotBar, 0)),
    ]);
    menu.send(vec![
        craft(1),
        place(1, output(), at(Name::HotBar, 0)),
        place(1, output(), at(Name::HotBar, 0)),
        place(1, output(), at(Name::HotBar, 0)),
    ]);
    assert_eq!(menu.owned(result), 5);
    assert_eq!(menu.slot(0).item_count, 3);
    menu.send(vec![
        craft(3),
        place(1, output(), at(Name::HotBar, 0)),
        place(2, output(), at(Name::Cursor, 0)),
    ]);
    assert_eq!(menu.player.inventory.get_slot(0).item_count, 6);
    assert_eq!(menu.cursor().item_count, 2);
    assert_eq!(menu.owned(result), 8);
    assert!(menu.slot(0).is_empty());
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn result_drops_commit_only_after_the_whole_request_succeeds() -> TestResult {
    let menu = Menu::open(&Block::STONECUTTER).await?;
    let (recipe_id, result) = stone_recipe(&menu)?;
    menu.set_slot(0, ItemStack::new(1, &Item::STONE));
    let drop = || Action::Drop {
        count: 1,
        source: output(),
        randomly: false,
    };
    let craft = || Action::CraftRecipe {
        recipe_id: VarUInt(recipe_id.0),
        repetitions: 1,
    };
    menu.send(vec![craft(), drop(), drop(), drop()]);
    assert_eq!(menu.owned(result), 0);
    assert_eq!(menu.slot(0).item_count, 1);
    menu.send(vec![craft(), drop()]);
    assert_eq!(menu.owned(result), 1);
    assert!(menu.slot(0).is_empty());
    Ok(())
}

/// A grindstone turning two pickaxes into one, and every pickaxe around it but the preview.
async fn grindstone() -> Result<Menu, Box<dyn std::error::Error>> {
    let menu = Menu::open(&Block::GRINDSTONE).await?;
    for index in 0..2 {
        menu.set_slot(index, ItemStack::new(1, &Item::IRON_PICKAXE));
    }
    menu.send(vec![grind()]);
    assert_eq!(menu.slot(2).item_count, 1);
    Ok(menu)
}

const fn grind() -> Action {
    Action::Grindstone {
        recipe_id: VarUInt(0),
        repair_cost: VarInt(0),
        repetitions: 1,
    }
}

fn pickaxes(menu: &Menu) -> u32 {
    let inputs: u32 = (0..2)
        .map(|index| u32::from(menu.slot(index).item_count))
        .sum();
    inputs + menu.owned(&Item::IRON_PICKAXE)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_result_cannot_replace_the_input_that_pays_for_it() -> TestResult {
    let menu = grindstone().await?;
    let result = || at(Name::GrindstoneResultPreview, 2);
    menu.set_slot(1, ItemStack::EMPTY.clone());
    for input in [
        at(Name::GrindstoneInput, 0),
        at(Name::GrindstoneAdditional, 1),
    ] {
        menu.set_slot(0, ItemStack::new(1, &Item::IRON_PICKAXE));
        menu.set_slot(1, ItemStack::new(1, &Item::IRON_PICKAXE));
        menu.send(vec![grind(), place(1, result(), input)]);
        assert_eq!(pickaxes(&menu), 2);
    }
    menu.send(vec![grind(), place(1, result(), at(Name::HotBar, 0))]);
    assert_eq!(pickaxes(&menu), 1);
    assert_eq!(menu.player.inventory.get_slot(0).item_count, 1);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_result_is_paid_with_the_inputs_it_was_made_from() -> TestResult {
    let take_input = |index: u8| {
        let name = if index == 0 {
            Name::GrindstoneInput
        } else {
            Name::GrindstoneAdditional
        };
        place(1, at(name, index), at(Name::HotBar, 4 + index))
    };
    for result in [
        at(Name::GrindstoneResultPreview, 2),
        at(Name::CreatedOutput, 50),
        at(Name::LevelEntity, 2),
    ] {
        let menu = grindstone().await?;
        menu.send(vec![
            take_input(0),
            take_input(1),
            place(1, result, at(Name::HotBar, 0)),
        ]);
        assert_eq!(pickaxes(&menu), 2);
        assert_eq!(menu.slot(0).item_count, 1);
        assert_eq!(menu.slot(1).item_count, 1);
        assert_eq!(menu.slot(2).item_count, 1);
        assert!(menu.player.inventory.get_slot(4).is_empty());
        assert!(menu.player.inventory.get_slot(5).is_empty());
    }

    // Another name for the result slot does not make it free.
    let menu = grindstone().await?;
    menu.send(vec![place(
        1,
        at(Name::LevelEntity, 2),
        at(Name::HotBar, 0),
    )]);
    assert_eq!(pickaxes(&menu), 1);
    let menu = grindstone().await?;
    menu.send(vec![Action::Drop {
        count: 1,
        source: at(Name::LevelEntity, 2),
        randomly: false,
    }]);
    assert_eq!(pickaxes(&menu), 1);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn menu_moves_share_the_cursor_and_commit_as_one_request() -> TestResult {
    let menu = Menu::open(&Block::ANVIL).await?;
    menu.set_slot(0, ItemStack::new(6, &Item::DIAMOND));
    menu.player
        .inventory
        .set_slot(1, ItemStack::new(1, &Item::EMERALD));
    let original = menu.slot(0);
    let transfer = |dest| {
        vec![
            place(4, at(Name::AnvilInput, 0), at(Name::Cursor, 0)),
            place(2, at(Name::Cursor, 0), at(Name::HotBar, 0)),
            place(
                2,
                at(Name::Cursor, 0),
                at(Name::CombinedHotBarAndInventory, dest),
            ),
        ]
    };
    menu.send(transfer(1));
    assert_eq!(menu.slot(0).uid, original.uid);
    assert!(menu.slot(0).are_equal(&original));
    assert!(menu.cursor().is_empty());
    assert!(menu.player.inventory.get_slot(0).is_empty());
    assert_eq!(menu.player.inventory.get_slot(1).item.id, Item::EMERALD.id);
    menu.send(transfer(0));
    assert_eq!(menu.slot(0).item_count, 2);
    assert!(menu.cursor().is_empty());
    let stored = menu.player.inventory.get_slot(0);
    assert_eq!(stored.item.id, Item::DIAMOND.id);
    assert_eq!(stored.item_count, 4);
    Ok(())
}
