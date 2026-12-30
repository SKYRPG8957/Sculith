mod quick_move;

use super::*;
use crate::block::entities::BlockEntity;
use sculith_util::math::position::BlockPos;

fn named_cooking(input: OwnedRecipeIngredient, count: u8) -> OwnedCookingRecipe {
    let mut item = ItemStack::new(count, &Item::AMETHYST_SHARD);
    item.set_custom_name("Wasm token".to_owned());
    OwnedCookingRecipe {
        recipe_id: "sculith_probe:kiln".into(),
        category: sculith_data::recipes::RecipeCategoryTypes::Misc,
        group: None,
        ingredient: input,
        cooking_time: 12,
        experience: 1.75,
        result: sculith_protocol::codec::recipe::OwnedRecipeResult::from(&item),
    }
}

#[test]
fn a_partial_cooking_overlap_lists_only_usable_alternatives() -> Result<(), &'static str> {
    let smelt =
        |input| DynamicRecipe::Cooking(OwnedCookingRecipeType::Smelting(named_cooking(input, 2)));
    let entries = [
        smelt(OwnedRecipeIngredient::Simple("minecraft:echo_shard".into())),
        smelt(OwnedRecipeIngredient::OneOf(vec![
            "minecraft:raw_iron".into(),
            "minecraft:echo_shard".into(),
            "minecraft:heart_of_the_sea".into(),
        ])),
    ];
    let index = CookingIndex::build(entries.iter(), |_| true);
    let Some(DynamicRecipe::Cooking(OwnedCookingRecipeType::Smelting(shown))) =
        index.book_row(1, &entries[1])
    else {
        return Err("missing second recipe");
    };
    assert!(!shown.ingredient.match_item(&Item::RAW_IRON));
    assert!(!shown.ingredient.match_item(&Item::ECHO_SHARD));
    assert!(shown.ingredient.match_item(&Item::HEART_OF_THE_SEA));
    Ok(())
}

#[test]
fn dynamic_cooking_filters_invalid_or_inactive_recipes() -> Result<(), &'static str> {
    let recipe = named_cooking(
        OwnedRecipeIngredient::Tagged("#minecraft:candles".into()),
        5,
    );
    let station = CookingRecipeKind::Smoking;
    let entries = [
        DynamicRecipe::Cooking(OwnedCookingRecipeType::Smoking(recipe.clone())),
        DynamicRecipe::Cooking(OwnedCookingRecipeType::Smoking(named_cooking(
            OwnedRecipeIngredient::OneOf(vec![
                "unknown:item".into(),
                "minecraft:echo_shard".into(),
            ]),
            3,
        ))),
    ];
    let index = CookingIndex::build(entries.iter(), |_| true);
    let first = index
        .get(&station, Item::RED_CANDLE.id)
        .ok_or("no candle")?;
    let next = index
        .get(&station, Item::BLUE_CANDLE.id)
        .ok_or("no blue candle")?;
    assert!(Arc::ptr_eq(&first, &next));
    assert_eq!(first.result.item_count, 5);
    assert_eq!(
        index
            .get(&station, Item::ECHO_SHARD.id)
            .ok_or("one-of")?
            .result
            .item_count,
        3
    );
    assert!(
        index
            .get(&CookingRecipeKind::Smelting, Item::RED_CANDLE.id)
            .is_none()
    );

    for disabled in [Item::AMETHYST_SHARD.id, Item::RED_CANDLE.id] {
        let filtered = CookingIndex::build(entries.iter(), |item| item.id != disabled);
        assert!(filtered.get(&station, Item::RED_CANDLE.id).is_none());
    }
    for ticks in [0, -1, 65_536] {
        let mut invalid = recipe.clone();
        invalid.cooking_time = ticks;
        assert!(RegisteredCooking::new(&invalid, &|_| true).is_none());
    }
    for xp in [-0.5, f32::NAN, f32::INFINITY, 32_768.0] {
        let mut invalid = recipe.clone();
        invalid.experience = xp;
        assert!(RegisteredCooking::new(&invalid, &|_| true).is_none());
    }
    for count in [0, 65, 100] {
        let mut invalid = recipe.clone();
        invalid.result.count = count;
        assert!(RegisteredCooking::new(&invalid, &|_| true).is_none());
    }
    Ok(())
}

#[test]
fn saved_progress_belongs_to_the_exact_recipe() -> Result<(), &'static str> {
    let mut recipe = named_cooking(
        OwnedRecipeIngredient::Simple(Item::HEART_OF_THE_SEA.registry_key.into()),
        2,
    );
    let plan = |r: &OwnedCookingRecipe| {
        RegisteredCooking::new(r, &|_| true)
            .map(|entry| CookingPlan::Dynamic(Arc::new(entry)))
            .ok_or("missing recipe")
    };
    let original = plan(&recipe)?;
    let mut state = DynamicCooking::default();
    assert!(state.changed(Some(&original)));
    let mut nbt = NbtCompound::new();
    state.write(&mut nbt, 11);
    let mut spent = 11;
    let mut resumed = DynamicCooking::read(&nbt, &mut spent);
    assert_eq!(spent, 11);
    assert!(!resumed.changed(Some(&original)));
    assert!(resumed.changed(None));
    assert!(!resumed.changed(None));
    recipe.experience = 2.0;
    assert!(DynamicCooking::read(&nbt, &mut spent).changed(Some(&plan(&recipe)?)));
    recipe.experience = 1.75;
    recipe.result.count = 3;
    assert!(DynamicCooking::read(&nbt, &mut spent).changed(Some(&plan(&recipe)?)));
    recipe.result = sculith_protocol::codec::recipe::OwnedRecipeResult::from(&ItemStack::new(
        2,
        &Item::AMETHYST_SHARD,
    ));
    assert!(DynamicCooking::read(&nbt, &mut spent).changed(Some(&plan(&recipe)?)));
    let mut invalid = NbtCompound::new();
    invalid.put_compound("SculithCookingJob", NbtCompound::new());
    let mut partial = DynamicCooking::read(&invalid, &mut spent);
    assert_eq!(spent, 0);
    assert!(!partial.changed(None));
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dynamic_cooking_survives_save_and_removal() -> Result<(), Box<dyn std::error::Error>> {
    use crate::block::entities::block_entity_from_nbt;
    use sculith_data::Block;
    use sculith_world::world::BlockFlags;

    let root = tempfile::tempdir()?;
    crate::content::install_for_test(&root)?;
    let (server, world, [_, java], client) =
        crate::net::bedrock::mixed_content_session(&root, "all").await;
    for (block, input, station, count) in [
        (
            &Block::FURNACE,
            &Item::HEART_OF_THE_SEA,
            CookingRecipeKind::Smelting,
            2,
        ),
        (
            &Block::BLAST_FURNACE,
            &Item::ECHO_SHARD,
            CookingRecipeKind::Blasting,
            3,
        ),
        (
            &Block::SMOKER,
            &Item::NAUTILUS_SHELL,
            CookingRecipeKind::Smoking,
            4,
        ),
    ] {
        let pos = BlockPos::new(i32::from(count), 100, 11);
        let item = ItemStack::new(2, input);
        let recipe = named_cooking(
            OwnedRecipeIngredient::Simple(input.registry_key.into()),
            count,
        );
        let expected = recipe.result.to_item_stack().ok_or("missing result")?;
        server.recipe_manager.register_plugin_recipes(
            "kiln",
            [DynamicRecipe::Cooking(match &station {
                CookingRecipeKind::Smelting => OwnedCookingRecipeType::Smelting(recipe),
                CookingRecipeKind::Blasting => OwnedCookingRecipeType::Blasting(recipe),
                CookingRecipeKind::Smoking => OwnedCookingRecipeType::Smoking(recipe),
                CookingRecipeKind::CampfireCooking => return Err("unexpected campfire".into()),
            })],
        );
        world.set_block_state(&pos, block.default_state.id, BlockFlags::FORCE_STATE);
        let live = world.get_block_entity(&pos).ok_or("missing appliance")?;
        let inventory = live.clone().get_inventory().ok_or("missing inventory")?;
        inventory.set_stack(0, item.clone());
        inventory.set_stack(1, ItemStack::new(1, &Item::COAL));
        inventory.set_stack(2, ItemStack::new(1, &Item::AMETHYST_SHARD));
        live.tick(&world);
        assert!(inventory.get_stack(0).are_equal(&item));
        assert_eq!(inventory.get_stack(1).item_count, 1);
        inventory.set_stack(2, ItemStack::EMPTY.clone());
        for _ in 0..11 {
            live.tick(&world);
        }
        assert!(inventory.get_stack(2).is_empty());
        assert!(inventory.get_stack(1).is_empty());
        let mut saved = NbtCompound::new();
        live.write_internal(&mut saved);
        assert_eq!(saved.get_short("cooking_time_spent"), Some(11));
        let resumed = block_entity_from_nbt(&saved).ok_or("missing saved appliance")?;
        let slots = resumed
            .clone()
            .get_inventory()
            .ok_or("missing saved inventory")?;
        resumed.tick(&world);
        let output = slots.get_stack(2);
        assert!(output.are_equal(&expected));
        assert_ne!(output.uid, expected.uid);
        for _ in 0..12 {
            resumed.tick(&world);
        }
        assert!(slots.get_stack(0).is_empty());
        assert!(
            slots
                .get_stack(2)
                .are_equal(&expected.copy_with_count(count * 2))
        );
        let plan = CookingPlan::select(&world, &station, &item).ok_or("missing recipe")?;
        assert!(server.recipe_manager.remove_plugin_recipes("kiln"));
        assert!(!plan.current(&world, &station, &item));
        let mut completed = NbtCompound::new();
        resumed.write_internal(&mut completed);
        let xp = block_entity_from_nbt(&completed)
            .and_then(BlockEntity::to_experience_container)
            .ok_or("missing XP")?;
        assert_eq!(xp.extract_experience(), 3);
        assert_eq!(xp.extract_experience(), 0);
    }
    world.players.store(Arc::default());
    java.client.java().ok_or("missing Java client")?.close();
    client.close().await;
    world.level.shutdown().await;
    Ok(())
}
