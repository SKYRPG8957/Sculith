use super::RecipeManager;
use crate::{
    content::{Content, install_for_test},
    net::bedrock::recipe::{crafting_data, stonecutter_output_for_recipe_id},
};
use sculith_protocol::{
    bedrock::client::CCraftingDataPayload,
    serial::{PacketRead, PacketWrite},
};
use std::{io, sync::Arc};

fn profile(id: &str) -> io::Result<RecipeManager> {
    let root = tempfile::tempdir()?;
    install_for_test(&root)?;
    let active = Content::load(&root.path().join("packs"), id)?;
    Ok(RecipeManager::with_content(Arc::new(active)))
}
fn bytes(manager: &RecipeManager, legacy: bool) -> io::Result<Vec<u8>> {
    let mut data = Vec::new();
    crafting_data(manager, legacy).write(&mut data)?;
    Ok(data)
}
fn decode(manager: &RecipeManager, legacy: bool) -> io::Result<CCraftingDataPayload> {
    let raw = bytes(manager, legacy)?;
    let mut src = raw.as_slice();
    let packet = CCraftingDataPayload::read(&mut src)?;
    assert!(packet.clean_recipes && src.is_empty());
    Ok(packet)
}
fn shaped(packet: &CCraftingDataPayload, key: &str) -> Option<u32> {
    packet
        .shaped
        .iter()
        .find(|r| r.recipe_id == key)
        .map(|r| r.recipe_network_id.0)
}
#[test]
fn selected_bedrock_recipes_keep_network_ids_and_hide_missing_inputs_and_outputs() -> io::Result<()>
{
    let bare = profile("none")?;
    let all = profile("all")?;
    let fishing = profile("fishing")?;
    let ingredients = profile("item.wheat")?;
    for legacy in [false, true] {
        let default = RecipeManager::new();
        assert_eq!(bytes(&all, legacy)?, bytes(&default, legacy)?);
        let full = decode(&all, legacy)?;
        let minimal = decode(&bare, legacy)?;
        let rod = decode(&fishing, legacy)?;
        for name in ["minecraft:bow", "minecraft:stick"] {
            assert!(shaped(&full, name).is_some());
            assert_eq!(shaped(&minimal, name), shaped(&full, name));
        }
        for name in [
            "minecraft:brush",
            "minecraft:anvil",
            "minecraft:diamond_pickaxe",
            "minecraft:fishing_rod",
            "minecraft:bread",
        ] {
            assert!(shaped(&full, name).is_some());
            assert_eq!(shaped(&minimal, name), None, "{name}");
        }
        assert_eq!(
            shaped(&rod, "minecraft:fishing_rod"),
            shaped(&full, "minecraft:fishing_rod")
        );
        assert_eq!(
            shaped(&decode(&ingredients, legacy)?, "minecraft:bread"),
            shaped(&full, "minecraft:bread")
        );
        assert!(minimal.potions.is_empty() && minimal.potion_container_changes.is_empty());
        assert!(minimal.smithing_trim.is_empty() && minimal.smithing_transform.is_empty());
        assert!(!full.smithing_trim.is_empty() && !full.smithing_transform.is_empty());
        assert!(minimal.user_data_shapeless.len() < full.user_data_shapeless.len());
        assert_eq!(bytes(&all, legacy)?, bytes(&default, legacy)?);
    }
    Ok(())
}

#[test]
fn hidden_bedrock_stonecutting_id_cannot_be_selected_manually() -> io::Result<()> {
    let bare = profile("none")?;
    let all = profile("all")?;
    for legacy in [false, true] {
        let full = decode(&all, legacy)?;
        let absent = full
            .shapeless
            .iter()
            .find(|r| r.block == "stonecutter" && r.recipe_id.contains("stairs"))
            .ok_or_else(|| io::Error::other("stonecutter stairs"))?;
        let id = absent.recipe_network_id.0;
        assert!(stonecutter_output_for_recipe_id(Some(&all), id, legacy).is_some());
        assert_eq!(
            stonecutter_output_for_recipe_id(Some(&bare), id, legacy),
            None
        );
        let packet = decode(&bare, legacy)?;
        assert!(packet.shapeless.iter().all(|r| r.recipe_network_id.0 != id));
    }
    Ok(())
}

#[test]
fn smithing_profile_advertises_exact_upgrade_ids_and_one_trim() -> io::Result<()> {
    use sculith_data::item::{Item, JavaToBedrockItemMapping};
    use sculith_protocol::bedrock::client::smithing_recipe_matches;
    let selected = profile("smithing")?;
    for legacy in [false, true] {
        let book = decode(&selected, legacy)?;
        let all = decode(&RecipeManager::new(), legacy)?;
        assert_eq!(book.smithing_trim.len(), 1);
        assert_eq!(book.smithing_transform.len(), 12);
        assert_eq!(book.smithing_transform.len(), all.smithing_transform.len());
        let trim_id = book.smithing_trim[0].recipe_network_id.0;
        assert_eq!(trim_id, all.smithing_trim[0].recipe_network_id.0);
        assert!(smithing_recipe_matches(trim_id, &Item::IRON_HELMET, true));
        assert!(!smithing_recipe_matches(
            trim_id,
            &Item::NETHERITE_HELMET,
            false
        ));
        for (row, full) in book.smithing_transform.iter().zip(all.smithing_transform) {
            let id = row.recipe_network_id.0;
            let out = JavaToBedrockItemMapping::from_bedrock(
                i16::try_from(row.result.id.0).map_err(io::Error::other)?,
                row.result.aux_value.0,
            )
            .ok_or_else(|| io::Error::other("unknown smithing output"))?;
            assert_eq!(id, full.recipe_network_id.0);
            assert!(smithing_recipe_matches(id, out.java_item, false));
            assert!(!smithing_recipe_matches(id, out.java_item, true));
            assert!(!smithing_recipe_matches(id, &Item::IRON_SWORD, false));
        }
        assert!(book.potions.is_empty());
        assert_eq!(shaped(&book, "minecraft:fishing_rod"), None);
    }
    Ok(())
}

#[test]
fn untagged_bedrock_stacks_prefer_the_native_counterpart() -> io::Result<()> {
    use sculith_data::item::{Item, JavaToBedrockItemMapping as Mapping};

    for (item, alias) in [
        (&Item::STICK, &Item::DEBUG_STICK),
        (&Item::FILLED_MAP, &Item::ABANDONED_CAMP_MAP),
        (&Item::HOPPER_MINECART, &Item::FURNACE_MINECART),
        (&Item::ARROW, &Item::SPECTRAL_ARROW),
    ] {
        let pair = Mapping::from_java_item_id(item.id)
            .ok_or_else(|| io::Error::other("missing item mapping"))?;
        let other = Mapping::from_java_item_id(alias.id)
            .ok_or_else(|| io::Error::other("missing alias"))?;
        assert_eq!(pair.bedrock_item.id, other.bedrock_item.id);
        assert_eq!(pair.bedrock_data, other.bedrock_data);
        let untagged = Mapping::from_bedrock(other.bedrock_item.id, other.bedrock_data);
        assert_eq!(untagged.map(|m| m.java_item.id), Some(item.id));
        assert_eq!(other.java_item.id, alias.id);
    }
    Ok(())
}

#[test]
fn plugin_book_sends_the_named_result_and_lore_for_both_bedrock_protocols() -> io::Result<()> {
    use sculith_data::{item::Item, item_stack::ItemStack, recipes::RecipeCategoryTypes};
    use sculith_protocol::codec::recipe::{
        DynamicRecipe, OwnedCraftingRecipe, OwnedRecipeIngredient, OwnedRecipeResult,
    };
    use sculith_util::text::TextComponent;

    let manager = RecipeManager::new();
    let mut output = ItemStack::new(2, &Item::DIAMOND);
    output.set_custom_name("Festival token".into());
    output.set_lore(vec![TextComponent::text("Round seven")]);
    let result = OwnedRecipeResult::from(&output);
    output.remove_custom_name();
    let key = "festival:token";
    manager.add_recipe(DynamicRecipe::Crafting(OwnedCraftingRecipe::Shaped {
        recipe_id: Some(key.into()),
        category: RecipeCategoryTypes::Misc,
        group: None,
        show_notification: true,
        key: vec![(
            'S',
            OwnedRecipeIngredient::Simple("minecraft:nether_star".into()),
        )],
        pattern: vec!["S".into()],
        result,
    }));
    for legacy in [false, true] {
        let book = decode(&manager, legacy)?;
        let mut entries = book.shaped.iter().filter(|r| r.recipe_id == key);
        let recipe = entries
            .next()
            .ok_or_else(|| io::Error::other("missing entry"))?;
        assert!(entries.next().is_none());
        assert_eq!(recipe.output.len(), 1);
        let descriptor = &recipe.output[0];
        assert_eq!(descriptor.stack_size, 2);
        let display = descriptor
            .nbt_data
            .root_tag
            .get_compound("display")
            .ok_or_else(|| io::Error::other("missing display data"))?;
        assert_eq!(display.get_string("Name"), Some("Festival token"));
        let lore = display
            .get_list("Lore")
            .ok_or_else(|| io::Error::other("missing lore"))?;
        assert_eq!(
            lore,
            [sculith_nbt::tag::NbtTag::String("Round seven".into())]
        );
    }
    Ok(())
}
