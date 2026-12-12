//! Resolve optional rule tags once per datapack reload. Simulation threads use
//! registry IDs and see a single snapshot, including when a pack is disabled.
use std::collections::{HashMap, HashSet};

use sculith_data::{
    entity::EntityType,
    item::Item,
    tag::{Taggable, get_tag_ids},
};

use super::tag_loader::DynamicTagEntry;

type Category = HashMap<String, DynamicTagEntry>;

#[derive(Default)]
pub struct GameplayTags {
    pub(crate) snowball_knockback: bool,
    pub(crate) immune_to_freezing: HashSet<u16>,
    pub(crate) immune_to_poison: HashSet<u16>,
    pub(crate) immune_to_weakness: HashSet<u16>,
}

impl GameplayTags {
    pub(super) fn from_tags(tags: &HashMap<String, Category>) -> Self {
        let entities = |name| resolve(tags.get("entity_type"), name, EntityType::from_name);
        let knockback = resolve(
            tags.get("item"),
            "minecraft:knocks_back_players_even_with_zero_damage",
            Item::from_registry_key,
        );
        Self {
            snowball_knockback: knockback.contains(&Item::SNOWBALL.registry_id()),
            immune_to_freezing: entities("minecraft:immune_to_freezing"),
            immune_to_poison: entities("minecraft:immune_to_poison"),
            immune_to_weakness: entities("minecraft:immune_to_weakness"),
        }
    }
}

fn resolve<T: Taggable + 'static>(
    category: Option<&Category>,
    root: &str,
    lookup: fn(&str) -> Option<&'static T>,
) -> HashSet<u16> {
    let mut ids = HashSet::new();
    let Some(tags) = category else {
        return ids;
    };
    let Some(entry) = tags.get(root) else {
        return ids;
    };
    // References can point to other packs or built-in tags. Expand each
    // loaded tag at most once, even for cyclic or deeply nested input.
    let mut seen = HashSet::from([entry.id.as_str()]);
    let mut pending = vec![entry];
    while let Some(tag) = pending.pop() {
        for value in &tag.values {
            if let Some(key) = value.strip_prefix('#') {
                let qualified;
                let key = if key.contains(':') {
                    key
                } else {
                    qualified = format!("minecraft:{key}");
                    &qualified
                };
                if let Some(child) = tags.get(key) {
                    if seen.insert(&child.id) {
                        pending.push(child);
                    }
                } else if let Some(builtin) = get_tag_ids(T::tag_key(), key) {
                    ids.extend(builtin);
                }
            } else if let Some(entry) = lookup(value) {
                ids.insert(entry.registry_id());
            }
        }
    }
    ids
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gameplay_tags_resolve_nested_references_once_and_clear_on_reload() {
        let entry = |name: &str, values: &[&str]| {
            let id = format!("minecraft:{name}");
            (
                id.clone(),
                DynamicTagEntry {
                    id,
                    values: values.iter().map(|s| (*s).to_owned()).collect(),
                },
            )
        };
        let tags = HashMap::from([(
            "entity_type".to_owned(),
            HashMap::from([
                entry("immune_to_freezing", &["#cold", "#minecraft:cold"]),
                entry(
                    "cold",
                    &[
                        "#minecraft:immune_to_freezing",
                        "#minecraft:undead",
                        "minecraft:cow",
                        "other:player",
                    ],
                ),
            ]),
        )]);
        let rules = GameplayTags::from_tags(&tags);
        assert!(rules.immune_to_freezing.contains(&EntityType::COW.id));
        assert!(rules.immune_to_freezing.contains(&EntityType::ZOMBIE.id));
        assert!(!rules.immune_to_freezing.contains(&EntityType::PLAYER.id));
        assert!(rules.immune_to_poison.is_empty());
        assert!(!rules.snowball_knockback);
        assert!(
            GameplayTags::from_tags(&HashMap::new())
                .immune_to_freezing
                .is_empty()
        );
    }
}
