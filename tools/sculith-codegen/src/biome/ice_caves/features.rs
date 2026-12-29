//! Share the existing deposit distributions so placement attempts stay in
//! sync with the rest of the overworld. Ice cave veins have a host rock pass.
use serde_json::{Value, json};
use std::collections::BTreeMap;

use super::ores;

const DECORATIONS: &[(&str, i32, i32)] = &[
    ("large_icicle", 48, 64),
    ("snow_layers", 16, 24),
    ("ice_crystals", 48, 64),
    ("icicle_cluster", 24, 64),
    ("ice_crevasse", 16, 16),
];

fn below(steps: u8, target: Value) -> Value {
    json!({
        "type":"minecraft:environment_scan","direction_of_search":"down","max_steps":steps,
        "allowed_search_condition":{"type":"minecraft:matching_block_tag","tag":"minecraft:air"},
        "target_condition":target,
    })
}

fn spread(radius: i32) -> Value {
    let axis = |r: i32| json!({"type":"minecraft:trapezoid","min":-r,"max":r,"plateau":0});
    json!({"type":"minecraft:offset","x":axis(radius),"y":axis(0),"z":axis(radius)})
}

fn placement(key: &str, min: i32, max: i32) -> Value {
    let count = if min == max {
        json!(min)
    } else {
        json!({"type":"minecraft:uniform","min_inclusive":min,"max_inclusive":max})
    };
    let (low, high) = if key == "ice_crevasse" {
        (json!({"above_bottom":24}), json!({"below_top":64}))
    } else {
        (json!({"above_bottom":0}), json!({"absolute":256}))
    };
    let mut modifiers = vec![
        json!({"type":"minecraft:count","count":count}),
        json!({"type":"minecraft:in_square"}),
        json!({"type":"minecraft:height_range","height":{"type":"minecraft:uniform","min_inclusive":low,"max_inclusive":high}}),
    ];
    match key {
        "snow_layers"|"ice_crystals"=>{
            let (attempts,radius,target)=if key=="snow_layers" {
                (32,4,json!({"type":"minecraft:solid"}))
            }else{
                (2,2,json!({"type":"minecraft:matching_blocks","blocks":"minecraft:packed_ice"}))
            };
            modifiers.extend([
                json!({"type":"minecraft:count","count":attempts}),
                spread(radius),
                below(32,target),
                json!({"type":"minecraft:offset","x":0,"y":1,"z":0}),
            ]);
        }
        "ice_crevasse"=>modifiers.push(below(8,json!({"type":"minecraft:matching_block_tag","tag":"minecraft:ice_crevasse_replaceables"}))),
        _=>{}
    }
    modifiers.push(json!({"type":"minecraft:biome"}));
    // Placed names may be plural while configured names refer to one crystal.
    let feature = if key == "ice_crystals" {
        "ice_crystal"
    } else {
        key
    };
    json!({"feature":format!("minecraft:{feature}"),"placement":modifiers})
}

pub(crate) fn placed(map: &mut BTreeMap<String, Value>) -> Result<(), String> {
    for (stem, key) in ores() {
        let mut placed = map[&format!("ore_{stem}")].clone();
        let base = placed["feature"]
            .as_str()
            .ok_or_else(|| format!("expected named ore placement {stem}"))?
            .trim_start_matches("minecraft:");
        placed["feature"] = json!(format!("minecraft:ice_cave_{base}"));
        assert!(map.insert(key, placed).is_none());
    }
    for &(key, min, max) in DECORATIONS {
        assert!(
            map.insert(key.to_owned(), placement(key, min, max))
                .is_none()
        );
    }
    Ok(())
}

fn tag(name: &str) -> Value {
    json!({"predicate_type":"minecraft:tag_match","tag":format!("minecraft:{name}")})
}
fn including_ice(other: &str) -> Value {
    json!({"predicate_type":"minecraft:any_of","rules":[tag(other),tag("ice_cave_ore_replaceables")]})
}

fn targets(shallow: &Value, deep: &Value, host: bool) -> Value {
    let transitional = if host {
        including_ice("height_specific_ore_replaceables")
    } else {
        tag("height_specific_ore_replaceables")
    };
    let high =
        json!({"predicate_type":"minecraft:height_match","min_inclusive":4,"max_inclusive":2031});
    json!([
        {"target":tag("stone_ore_replaceables"),"state":shallow},
        {"target":tag("deepslate_ore_replaceables"),"state":deep},
        {"target":{"predicate_type":"minecraft:all_of","rules":[high,transitional]},"state":shallow},
        {"target":transitional,"state":deep},
    ])
}

// The 26.3 source pack used two compound predicates for ordinary veins.
// In 26.4 both ordinary and ice-cave veins check the two stone tags first,
// then try the shallow tuff rule before its deep fallback.
fn update_ore_targets(feature: &mut Value) {
    if feature["type"] != "minecraft:ore" {
        return;
    }
    let Some([shallow, deep]) = feature["targets"].as_array().map(Vec::as_slice) else {
        return;
    };
    let transitional = |entry: &Value| {
        entry["target"]["predicate_type"] == "minecraft:any_of"
            && entry["target"]["rules"][0]["rules"][0]["tag"]
                == "minecraft:height_specific_ore_replaceables"
    };
    if transitional(shallow) && transitional(deep) {
        feature["targets"] = targets(&shallow["state"], &deep["state"], false);
    }
}

fn deposit(mut base: Value) -> Value {
    if base["targets"]
        .as_array()
        .is_some_and(|targets| targets.len() == 1)
    {
        // Gravel, diorite and andesite can replace cave ice directly.
        base["targets"][0]["target"] = including_ice("base_stone_overworld");
        return base;
    }
    let host = targets(
        &json!("minecraft:stone"),
        &json!("minecraft:deepslate"),
        true,
    );
    let rock = json!({"type":"minecraft:ore","size":20,"discard_chance_on_air_exposure":0.0,"targets":host});
    json!({"type":"minecraft:sequence","features":[{"feature":rock,"placement":[]},{"feature":base,"placement":[]}]})
}

pub(crate) fn configured(map: &mut BTreeMap<String, Value>) {
    for feature in map.values_mut() {
        update_ore_targets(feature);
    }
    for stem in [
        "coal",
        "coal_buried",
        "iron",
        "iron_small",
        "gold_buried",
        "redstone",
        "diamond_small",
        "diamond_medium",
        "diamond_large",
        "diamond_buried",
        "lapis",
        "lapis_buried",
        "copper_small",
        "gravel",
        "diorite",
        "andesite",
    ] {
        let base = map[&format!("ore_{stem}")].clone();
        assert!(
            map.insert(format!("ice_cave_ore_{stem}"), deposit(base))
                .is_none()
        );
    }
    for &(name, ..) in DECORATIONS {
        let key = if name == "ice_crystals" {
            "ice_crystal"
        } else {
            name
        };
        assert!(
            map.insert(
                key.to_owned(),
                json!({"type":"sculith:ice_cave","kind":name})
            )
            .is_none()
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn host_rock_precedes_the_vein_and_only_the_host_replaces_ice() -> Result<(), &'static str> {
        let mut iron: Value = serde_json::from_str(include_str!(
            "../../../../../assets/datapack/data/minecraft/worldgen/feature/ore_iron.json"
        ))
        .map_err(|_| "invalid iron feature")?;
        update_ore_targets(&mut iron);
        assert_eq!(iron["targets"][0]["target"], tag("stone_ore_replaceables"));
        assert_eq!(
            iron["targets"][1]["target"],
            tag("deepslate_ore_replaceables")
        );
        assert_eq!(iron["targets"][2]["target"]["rules"][0]["min_inclusive"], 4);
        let passes = deposit(iron.clone());
        let parts = passes["features"].as_array().ok_or("missing sequence")?;
        let rock = &parts[0]["feature"];
        let ore = &parts[1]["feature"];
        assert_eq!(ore, &iron);
        assert_eq!(rock["size"], 20);
        assert_eq!(ore["size"], 9);
        assert_eq!(
            rock["targets"][3]["target"]["rules"][1],
            tag("ice_cave_ore_replaceables")
        );
        assert_eq!(
            ore["targets"][3]["target"],
            tag("height_specific_ore_replaceables")
        );
        assert_eq!(ore["targets"][2]["state"], "minecraft:iron_ore");
        assert_eq!(ore["targets"][3]["state"], "minecraft:deepslate_iron_ore");
        Ok(())
    }
}
