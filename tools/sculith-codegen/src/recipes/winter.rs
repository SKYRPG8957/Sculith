//! Single-material recipes added after the base datapack. Derive both
//! stations from the same material families, including the shortcuts that
//! the stonecutter accepts from unpolished blocks.
use super::{
    CraftingShapedRecipeStruct, RecipeCategoryTypes, RecipeIngredientTypes, RecipeResultStruct,
    StonecuttingRecipeStruct,
};

fn ingredient(name: &str) -> RecipeIngredientTypes {
    RecipeIngredientTypes::Simple(format!("minecraft:{name}"))
}

fn output(name: &str, count: u8) -> RecipeResultStruct {
    RecipeResultStruct {
        id: Some(format!("minecraft:{name}")),
        count: Some(count),
        components: None,
    }
}

pub(super) fn recipes() -> (
    Vec<CraftingShapedRecipeStruct>,
    Vec<StonecuttingRecipeStruct>,
) {
    let mut crafting = Vec::new();
    let mut cutting = Vec::new();
    let mut add = |source: &str, name: &str, count, rows: &[&str], cuts: &[&str]| {
        crafting.push(CraftingShapedRecipeStruct {
            category: (!name.ends_with("_wall")).then_some(RecipeCategoryTypes::Building),
            group: None,
            show_notification: None,
            key: [("#".to_owned(), ingredient(source))].into(),
            pattern: rows.iter().map(|s| (*s).to_owned()).collect(),
            result: output(name, count),
        });
        for material in cuts {
            cutting.push(StonecuttingRecipeStruct {
                group: None,
                ingredient: ingredient(material),
                result: output(name, if name.ends_with("_slab") { 2 } else { 1 }),
            });
        }
    };

    let calcite = &["calcite"][..];
    let polished = &["calcite", "polished_calcite"][..];
    let bricks = &["calcite", "polished_calcite", "polished_calcite_bricks"][..];
    let ice = &["packed_ice", "packed_ice_bricks"][..];
    let square = &["##", "##"];
    let column = &["#", "#"];
    add("calcite", "calcite_pillar", 2, column, calcite);
    add("calcite", "polished_calcite", 4, square, calcite);
    add(
        "polished_calcite",
        "polished_calcite_bricks",
        4,
        square,
        polished,
    );
    add(
        "packed_ice",
        "packed_ice_bricks",
        4,
        square,
        &["packed_ice"],
    );
    add(
        "packed_ice_brick_slab",
        "chiseled_packed_ice",
        1,
        column,
        ice,
    );
    add("snow_block", "snow_bricks", 4, square, &[]);

    for (block, cuts) in [
        ("calcite", calcite),
        ("polished_calcite", polished),
        ("polished_calcite_bricks", bricks),
        ("packed_ice_bricks", ice),
        ("snow_bricks", &[]),
    ] {
        let stem = block.strip_suffix('s').unwrap_or(block);
        add(block, &format!("{stem}_slab"), 6, &["###"], cuts);
        add(
            block,
            &format!("{stem}_stairs"),
            4,
            &["#  ", "## ", "###"],
            cuts,
        );
        add(block, &format!("{stem}_wall"), 6, &["###", "###"], cuts);
    }
    (crafting, cutting)
}
