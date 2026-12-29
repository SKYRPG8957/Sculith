use std::{
    collections::{BTreeMap, BTreeSet, HashSet},
    fs,
};

use crate::biome::ice_caves;
use crate::block::BlockAssets;
use crate::entity_type::EntityType;
use crate::fluid::Fluid;
use crate::item::Item;
use heck::ToPascalCase;
use proc_macro2::TokenStream;
use quote::{ToTokens, format_ident, quote};

// Builder that generates an enum with `from_string` and `identifier_string` methods.
pub struct EnumCreator {
    /// Name of the enum to generate (converted to PascalCase).
    pub name: String,
    /// Set of variant names (converted to PascalCase for the enum variants).
    pub values: BTreeSet<String>,
}

impl ToTokens for EnumCreator {
    /// Emits the enum definition and its `from_string`/`identifier_string` impl block.
    fn to_tokens(&self, tokens: &mut TokenStream) {
        let name = format_ident!("{}", self.name.to_pascal_case());

        let variants = self.values.iter().map(|v| {
            let variant_name = format_ident!("{}", v.to_pascal_case());
            quote! { #variant_name }
        });

        let all_variants = self.values.iter().map(|v| {
            let variant_name = format_ident!("{}", v.to_pascal_case());
            quote! { Self::#variant_name }
        });

        let is_network_synced_cat = |v: &str| -> bool {
            if v == "villager_trade" || v == "trade_set" {
                return false;
            }
            if v.starts_with("worldgen/") && v != "worldgen/biome" {
                return false;
            }
            true
        };

        let network_variants = self
            .values
            .iter()
            .filter(|v| is_network_synced_cat(v))
            .map(|v| {
                let variant_name = format_ident!("{}", v.to_pascal_case());
                quote! { Self::#variant_name }
            });

        let unsynced_arms = self
            .values
            .iter()
            .filter(|v| !is_network_synced_cat(v))
            .map(|v| {
                let variant_name = format_ident!("{}", v.to_pascal_case());
                quote! { Self::#variant_name => false }
            });

        let from_string_arms = self.values.iter().map(|v| {
            let variant_name = format_ident!("{}", v.to_pascal_case());
            quote! { #v => Some(Self::#variant_name) }
        });

        let to_string_arms = self.values.iter().map(|v| {
            let variant_name = format_ident!("{}", v.to_pascal_case());
            quote! { Self::#variant_name => #v }
        });

        tokens.extend(quote! {
            #[derive(Eq, PartialEq, Hash, Debug, Clone, Copy)]
            pub enum #name {
                #(#variants),*
            }

            impl #name {
                pub const ALL: &[Self] = &[
                    #(#all_variants),*
                ];

                pub const NETWORK_KEYS: &[Self] = &[
                    #(#network_variants),*
                ];

                #[must_use]
                pub const fn is_network_synced(&self) -> bool {
                    match self {
                        #(#unsynced_arms,)*
                        _ => true,
                    }
                }

                #[must_use]
                pub const fn is_valid_for_version(&self, _version: JavaMinecraftVersion) -> bool {
                    self.is_network_synced()
                }

                #[must_use]
                pub fn from_string(s: &str) -> Option<Self> {
                    match s {
                        #(#from_string_arms,)*
                        _ => None,
                    }
                }

                #[must_use]
                pub const fn identifier_string(&self) -> &str {
                    match self {
                        #(#to_string_arms),*
                    }
                }
            }
        });
    }
}

fn load_datapack_registry_ids(dir: &std::path::Path) -> BTreeMap<String, u16> {
    let mut id_map = BTreeMap::new();
    if dir.is_dir() {
        let mut entries: Vec<_> = fs::read_dir(dir)
            .into_iter()
            .flatten()
            .filter_map(Result::ok)
            .filter(|e| e.path().extension().is_some_and(|ext| ext == "json"))
            .collect();
        entries.sort_by_key(|e| e.path());
        for (i, entry) in entries.iter().enumerate() {
            let stem = entry
                .path()
                .file_stem()
                .unwrap()
                .to_string_lossy()
                .into_owned();
            id_map.insert(format!("minecraft:{stem}"), i as u16);
            id_map.insert(stem, i as u16);
        }
    }
    id_map
}

fn load_datapack_tags(
    data_dir: &std::path::Path,
) -> BTreeMap<String, BTreeMap<String, Vec<String>>> {
    let mut raw_categories: BTreeMap<String, BTreeMap<String, Vec<String>>> = BTreeMap::new();

    fn walk_namespace_tags(
        dir: &std::path::Path,
        tags_dir: &std::path::Path,
        namespace: &str,
        raw: &mut BTreeMap<String, BTreeMap<String, Vec<String>>>,
    ) {
        if let Ok(entries) = fs::read_dir(dir) {
            let mut entries: Vec<_> = entries.flatten().collect();
            entries.sort_by_key(|e| e.path());
            for entry in entries {
                let path = entry.path();
                if path.is_dir() {
                    walk_namespace_tags(&path, tags_dir, namespace, raw);
                } else if path.extension().is_some_and(|ext| ext == "json") {
                    if path.file_name().is_some_and(|n| n == "_list.json") {
                        continue;
                    }
                    let rel = path.strip_prefix(tags_dir).unwrap();
                    let components: Vec<_> = rel
                        .iter()
                        .map(|c| c.to_string_lossy().into_owned())
                        .collect();
                    if components.is_empty() {
                        continue;
                    }
                    let (category, tag_rel_path) =
                        if components[0] == "worldgen" && components.len() >= 2 {
                            let sub = match components[1].as_str() {
                                "biomes" => "biome",
                                "feature" => "configured_feature",
                                s => s,
                            };
                            let cat = format!("worldgen/{sub}");
                            let rest = components[2..].join("/");
                            let tag_stem = rest.trim_end_matches(".json").to_string();
                            (cat, tag_stem)
                        } else {
                            let cat_norm = match components[0].as_str() {
                                "blocks" => "block",
                                "items" => "item",
                                "fluids" => "fluid",
                                "entity_types" => "entity_type",
                                "game_events" => "game_event",
                                "biomes" => "biome",
                                s => s,
                            };
                            let rest = components[1..].join("/");
                            let tag_stem = rest.trim_end_matches(".json").to_string();
                            (cat_norm.to_string(), tag_stem)
                        };

                    let tag_name = format!("{namespace}:{tag_rel_path}");
                    if let Ok(content) = fs::read_to_string(&path) {
                        #[derive(serde::Deserialize)]
                        struct TagFile {
                            values: Vec<serde_json::Value>,
                        }
                        if let Ok(tag_file) = serde_json::from_str::<TagFile>(&content) {
                            let mut values = Vec::new();
                            for val in tag_file.values {
                                if let Some(s) = val.as_str() {
                                    values.push(s.to_string());
                                } else if let Some(id) = val.get("id").and_then(|i| i.as_str()) {
                                    values.push(id.to_string());
                                }
                            }
                            raw.entry(category).or_default().insert(tag_name, values);
                        }
                    }
                }
            }
        }
    }

    if let Ok(entries) = fs::read_dir(data_dir) {
        let mut entries: Vec<_> = entries.flatten().collect();
        entries.sort_by_key(|e| e.path());
        for entry in entries {
            let namespace = entry.file_name().to_string_lossy().into_owned();
            let tags_dir = entry.path().join("tags");
            if tags_dir.is_dir() {
                walk_namespace_tags(&tags_dir, &tags_dir, &namespace, &mut raw_categories);
            }
        }
    }

    // Recursively resolve references for each category
    let mut resolved_categories: BTreeMap<String, BTreeMap<String, Vec<String>>> = BTreeMap::new();

    for (cat, tag_map) in &raw_categories {
        let mut cat_resolved = BTreeMap::new();

        fn resolve_tag(
            tag_name: &str,
            tag_map: &BTreeMap<String, Vec<String>>,
            visited: &mut HashSet<String>,
        ) -> Vec<String> {
            if visited.contains(tag_name) {
                return Vec::new();
            }
            visited.insert(tag_name.to_string());
            let mut result = Vec::new();
            if let Some(raw_values) = tag_map.get(tag_name) {
                for v in raw_values {
                    if let Some(sub_tag) = v.strip_prefix('#') {
                        let full_sub = if sub_tag.contains(':') {
                            sub_tag.to_string()
                        } else {
                            format!("minecraft:{sub_tag}")
                        };
                        let mut sub_visited = visited.clone();
                        for child in resolve_tag(&full_sub, tag_map, &mut sub_visited) {
                            if !result.contains(&child) {
                                result.push(child);
                            }
                        }
                    } else {
                        let clean = v.strip_prefix("minecraft:").unwrap_or(v).to_string();
                        if !result.contains(&clean) {
                            result.push(clean);
                        }
                    }
                }
            }
            result
        }

        for tag_name in tag_map.keys() {
            let mut visited = HashSet::new();
            let resolved = resolve_tag(tag_name, tag_map, &mut visited);
            cat_resolved.insert(tag_name.clone(), resolved);
        }

        resolved_categories.insert(cat.clone(), cat_resolved);
    }

    resolved_categories
}

// java_network.py extracts this snapshot independently of the Rust generators.
// Reuse its resolved memberships, but never put a connection's IDs in simulation tags.
#[path = "../../../crates/sculith-data/src/java_network_tags.rs"]
mod java_network_tags;

type TagMap = BTreeMap<String, Vec<String>>;

fn static_tags(
    key: &str,
    table: &java_network_tags::NetworkTags,
    ranges: &crate::java_ids::Ranges,
    local_ids: &BTreeMap<String, u16>,
) -> Result<TagMap, String> {
    let mut names = BTreeMap::new();
    let group = ranges
        .get(key)
        .ok_or_else(|| format!("missing {key} ranges"))?;
    let local_names: BTreeMap<_, _> = local_ids
        .iter()
        .filter(|(name, _)| !name.contains(':'))
        .map(|(name, id)| (*id, name))
        .collect();
    for &[start, end, wire] in group {
        for id in start..=end {
            let name = local_names
                .get(&id)
                .ok_or_else(|| format!("unknown local {key} ID {id}"))?;
            let id = wire
                .checked_add(id - start)
                .ok_or_else(|| format!("overflow in {key} ranges"))?;
            if names.insert(id, *name).is_some() {
                return Err(format!("duplicate {key} ID {id} in 26.4"));
            }
        }
    }
    let mut entries = TagMap::new();
    for &(name, members) in table.tags {
        let values = members
            .iter()
            .map(|id| {
                names
                    .get(id)
                    .copied()
                    .cloned()
                    .ok_or_else(|| format!("unknown {key} ID {id} in {name}"))
            })
            .collect::<Result<Vec<_>, _>>()?;
        entries.insert(name.to_owned(), values);
    }
    Ok(entries)
}

// Dynamic Java tag members are indices into the advertised registry order,
// not local (persistent) biome IDs. Keep the lists in the received order.
fn ordered_tags(
    table: &java_network_tags::NetworkTags,
    ids: &BTreeMap<String, u16>,
) -> Result<TagMap, String> {
    let local = table
        .order
        .iter()
        .map(|&entry| {
            let name = entry.strip_prefix("minecraft:").unwrap_or(entry);
            if !ids.contains_key(name) {
                return Err(format!("unknown local {} entry {entry}", table.id));
            }
            Ok(name)
        })
        .collect::<Result<Vec<_>, _>>()?;
    table
        .tags
        .iter()
        .map(|&(name, members)| {
            let values = members
                .iter()
                .map(|&id| {
                    local
                        .get(usize::from(id))
                        .map(|s| (*s).to_owned())
                        .ok_or_else(|| format!("unknown {} ID {id} in {name}", table.id))
                })
                .collect::<Result<Vec<_>, _>>()?;
            Ok((name.to_owned(), values))
        })
        .collect()
}

/// Generates the `TokenStream` for the `Tag` type, `RegistryKey` enum, tag
/// modules, and the `Taggable` trait with its lookup helpers.
pub(crate) fn build() -> TokenStream {
    // --- Load Global Assets ---
    let blocks_assets: BlockAssets =
        serde_json::from_str(&fs::read_to_string("../../assets/blocks.json").unwrap())
            .expect("Failed to parse blocks.json");
    let mut block_id_map: BTreeMap<String, u16> = BTreeMap::new();
    for b in &blocks_assets.blocks {
        block_id_map.insert(b.name.clone(), b.id.0);
        block_id_map.insert(format!("minecraft:{}", b.name), b.id.0);
    }

    let items: BTreeMap<String, Item> =
        serde_json::from_str(&fs::read_to_string("../../assets/items.json").unwrap())
            .expect("Failed to parse items.json");
    let mut item_id_map: BTreeMap<String, u16> = BTreeMap::new();
    for (name, item) in &items {
        item_id_map.insert(name.clone(), item.id);
        item_id_map.insert(format!("minecraft:{name}"), item.id);
    }

    let fluids: Vec<Fluid> =
        serde_json::from_str(&fs::read_to_string("../../assets/fluids.json").unwrap())
            .expect("Failed to parse fluids.json");
    let mut fluid_id_map: BTreeMap<String, u16> = BTreeMap::new();
    for f in &fluids {
        fluid_id_map.insert(f.name.clone(), f.id);
        fluid_id_map.insert(format!("minecraft:{}", f.name), f.id);
    }

    let entities: BTreeMap<String, EntityType> =
        serde_json::from_str(&fs::read_to_string("../../assets/entities.json").unwrap())
            .expect("Failed to parse entities.json");
    let mut entity_id_map: BTreeMap<String, u16> = BTreeMap::new();
    for (name, entity) in &entities {
        entity_id_map.insert(name.clone(), entity.id);
        entity_id_map.insert(format!("minecraft:{name}"), entity.id);
    }

    let game_events: Vec<crate::game_event::GameEvent> =
        serde_json::from_str(&fs::read_to_string("../../assets/game_event.json").unwrap())
            .expect("Failed to parse game_event.json");
    let mut game_event_id_map: BTreeMap<String, u16> = BTreeMap::new();
    for (i, event) in game_events.iter().enumerate() {
        let name = &event.name;
        game_event_id_map.insert(name.clone(), i as u16);
        game_event_id_map.insert(format!("minecraft:{name}"), i as u16);
    }

    #[derive(serde::Deserialize)]
    struct PotionEntry {
        id: u8,
    }
    let potions: BTreeMap<String, PotionEntry> =
        serde_json::from_str(&fs::read_to_string("../../assets/potion.json").unwrap())
            .expect("Failed to parse potion.json");
    let mut potion_id_map: BTreeMap<String, u16> = BTreeMap::new();
    for (name, potion) in &potions {
        potion_id_map.insert(name.clone(), u16::from(potion.id));
        potion_id_map.insert(format!("minecraft:{name}"), u16::from(potion.id));
    }

    let mut poi_id_map: BTreeMap<String, u16> = BTreeMap::new();
    for (name, definition) in crate::poi_type::read_poi_types() {
        poi_id_map.insert(name.clone(), u16::from(definition.id()));
        poi_id_map.insert(format!("minecraft:{name}"), u16::from(definition.id()));
    }

    let data_dir = std::path::Path::new("../../assets/datapack/data");
    let legacy = load_datapack_tags(data_dir);
    let Ok(ranges) = crate::java_ids::ranges() else {
        return quote! { compile_error!("Invalid Java 26.4 registry ranges"); };
    };
    let mut all_registry_keys = BTreeSet::new();
    let mut latest_tag_modules = Vec::new();
    let mut latest_match_arms = Vec::new();
    let mut legacy_match_arms = Vec::new();
    for (key, previous) in legacy {
        all_registry_keys.insert(key.clone());
        let key_pascal = format_ident!("{}", key.to_pascal_case());
        let dict_name = format_ident!("{}_TAGS", key.to_pascal_case().to_uppercase());
        let mut dynamic;
        let ids = match key.as_str() {
            "block" => &block_id_map,
            "item" => &item_id_map,
            "fluid" => &fluid_id_map,
            "entity_type" => &entity_id_map,
            "game_event" => &game_event_id_map,
            "potion" => &potion_id_map,
            "point_of_interest_type" => &poi_id_map,
            _ => {
                let dir = data_dir.join("minecraft").join(&key);
                dynamic = if dir.is_dir() {
                    load_datapack_registry_ids(&dir)
                } else {
                    BTreeMap::new()
                };
                if key == "worldgen/biome" {
                    let name = ice_caves::NAME;
                    let id = u16::from(ice_caves::ID);
                    assert!(dynamic.insert(name.to_owned(), id).is_none());
                    assert!(dynamic.insert(format!("minecraft:{name}"), id).is_none());
                }
                &dynamic
            }
        };
        let mut current = previous.clone();
        let ordered = key == "worldgen/biome";
        let versioned = ordered || matches!(key.as_str(), "block" | "item" | "entity_type");
        if versioned {
            let Some(table) = java_network_tags::NETWORK_TAGS.iter().find(|table| {
                table.id.strip_prefix("minecraft:") == Some(&key)
                    && table.order.is_empty() != ordered
            }) else {
                let message = format!("missing Java 26.4 tags for {key}");
                return quote! { compile_error!(#message); };
            };
            let tags = if ordered {
                ordered_tags(table, ids)
            } else {
                static_tags(&key, table, &ranges, ids)
            };
            match tags {
                Ok(tags) => current.extend(tags),
                Err(message) => return quote! { compile_error!(#message); },
            }
        }
        let mut tag_entries = Vec::new();
        let mut tag_map_entries = Vec::new();
        let mut old_entries = Vec::new();
        for (tag_name, values) in current {
            let tag_const_name = format_ident!(
                "{}",
                tag_name.replace([':', '/', '.', '-'], "_").to_uppercase()
            );
            let constant = quote! { &#key_pascal::#tag_const_name };
            let current_ids = values.iter().filter_map(|name| ids.get(name));
            tag_entries.push(quote! {
                pub const #tag_const_name: Tag = (&[#(#values),*], &[#(#current_ids),*]);
            });
            tag_map_entries.push(quote! { #tag_name => #constant });
            // Keep the exact 26.3 tag set and member order for old connections.
            // Identical lists reference the same static slice.
            if versioned && let Some(old) = previous.get(&tag_name) {
                if old == &values {
                    old_entries.push(quote! { #tag_name => #constant });
                } else {
                    let old_ids = old.iter().filter_map(|name| ids.get(name));
                    old_entries.push(quote! { #tag_name => &(&[#(#old),*], &[#(#old_ids),*]) });
                }
            }
        }
        latest_tag_modules.push(quote! {
            #[allow(non_snake_case)]
            pub mod #key_pascal {
                use super::Tag;
                #(#tag_entries)*
            }
            static #dict_name: phf::Map<&'static str, &'static Tag> = phf::phf_map! {
                #(#tag_map_entries),*
            };
        });
        latest_match_arms.push(quote! { RegistryKey::#key_pascal => &#dict_name });
        if versioned {
            let old_name = format_ident!("{dict_name}_26_3");
            latest_tag_modules.push(quote! {
                static #old_name: phf::Map<&'static str, &'static Tag> = phf::phf_map! {
                    #(#old_entries),*
                };
            });
            legacy_match_arms.push(quote! { RegistryKey::#key_pascal => return Some(&#old_name) });
        }
    }

    // --- Generate RegistryKey Enum ---
    let registry_key_enum = EnumCreator {
        name: "RegistryKey".to_string(),
        values: all_registry_keys.into_iter().collect(),
    }
    .to_token_stream();

    quote! {
        use sculith_util::version::JavaMinecraftVersion;

        pub type Tag = (&'static [&'static str], &'static [u16]);

        #registry_key_enum

        #(#latest_tag_modules)*

        #[must_use]
        pub const fn get_latest_map(key: RegistryKey) -> &'static phf::Map<&'static str, &'static Tag> {
            match key {
                #(#latest_match_arms,)*
            }
        }

        #[must_use]
        pub fn get_tag_values(tag_category: RegistryKey, tag: &str) -> Option<&'static [&'static str]> {
            get_latest_map(tag_category).get(tag).map(|t| t.0)
        }

        #[must_use]
        pub fn get_tag_ids(tag_category: RegistryKey, tag: &str) -> Option<&'static [u16]> {
            get_latest_map(tag_category).get(tag).map(|t| t.1)
        }

        #[must_use]
        pub const fn get_registry_key_tags(version: JavaMinecraftVersion, tag_category: RegistryKey) -> Option<&'static phf::Map<&'static str, &'static Tag>> {
            if !tag_category.is_valid_for_version(version) {
                return None;
            }
            if !version.uses_26_4_layout() {
                match tag_category {
                    #(#legacy_match_arms,)*
                    _ => {}
                }
            }
            Some(get_latest_map(tag_category))
        }


        pub trait Taggable {
            fn tag_key() -> RegistryKey;
            fn registry_key(&self) -> &str;
            fn registry_id(&self) -> u16;

            #[must_use]
            fn is_tagged_with(&self, tag: &str) -> Option<bool> {
                let tag = tag.strip_prefix('#').unwrap_or(tag);
                let items = get_tag_ids(Self::tag_key(), tag).or_else(|| {
                    if !tag.contains(':') {
                        let mut full = String::with_capacity(10 + tag.len());
                        full.push_str("minecraft:");
                        full.push_str(tag);
                        get_tag_ids(Self::tag_key(), &full)
                    } else if let Some(stripped) = tag.strip_prefix("minecraft:") {
                        get_tag_ids(Self::tag_key(), stripped)
                    } else {
                        None
                    }
                })?;
                Some(items.contains(&self.registry_id()))
            }

            #[must_use]
            fn has_tag(&self, tag: &'static Tag) -> bool {
                tag.1.contains(&self.registry_id())
            }

            #[must_use]
            fn get_tag_values(tag: &str) -> Option<&'static [&'static str]> {
                let tag = tag.strip_prefix('#').unwrap_or(tag);
                get_tag_values(Self::tag_key(), tag).or_else(|| {
                    if !tag.contains(':') {
                        let mut full = String::with_capacity(10 + tag.len());
                        full.push_str("minecraft:");
                        full.push_str(tag);
                        get_tag_values(Self::tag_key(), &full)
                    } else if let Some(stripped) = tag.strip_prefix("minecraft:") {
                        get_tag_values(Self::tag_key(), stripped)
                    } else {
                        None
                    }
                })
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{TagMap, java_network_tags, ordered_tags};
    use std::collections::BTreeMap;

    #[test]
    fn latest_cave_tags_use_local_names_even_when_the_id_is_not_the_wire_index()
    -> Result<(), String> {
        let table = java_network_tags::NETWORK_TAGS
            .iter()
            .find(|r| r.id == "minecraft:worldgen/biome")
            .ok_or("worldgen/biome table missing")?;
        let mut ids = BTreeMap::new();
        for (i, name) in table
            .order
            .iter()
            .filter(|&&v| v != "minecraft:ice_caves")
            .enumerate()
        {
            ids.insert(
                name.trim_start_matches("minecraft:").to_owned(),
                u16::try_from(i).map_err(|e| e.to_string())?,
            );
        }
        ids.insert("ice_caves".to_owned(), 67);
        let tags: TagMap = ordered_tags(table, &ids)?;
        let caves = &tags["minecraft:is_cave"];
        assert_eq!(
            caves.iter().map(|n| ids[n]).collect::<Vec<_>>(),
            [31, 11, 16, 54, 67]
        );
        let includes_ice = |values: &Vec<String>| values.iter().any(|name| name == "ice_caves");
        assert_eq!(tags.values().filter(|list| includes_ice(list)).count(), 13);
        assert!(includes_ice(&tags["minecraft:is_overworld"]));
        assert!(includes_ice(
            &tags["minecraft:spawns_cold_variants_underground"]
        ));
        assert!(!includes_ice(&tags["minecraft:water_on_map_outlines"]));
        ids.remove("ice_caves");
        assert!(ordered_tags(table, &ids).is_err());
        Ok(())
    }
}
