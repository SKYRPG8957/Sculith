//! Server-side content. Wire registries and save IDs remain stable across profiles.
//! A profile is resolved before worlds open and is immutable for that server's lifetime.
use std::{
    collections::{HashMap, HashSet},
    fs::File,
    io::{self, Read},
    path::Path,
};

use sculith_data::{
    entity::EntityType,
    item::Item,
    tag::{Taggable, get_tag_ids},
};
use sculith_nbt::compound::NbtCompound;
use serde::Deserialize;

const FILE: &str = "sculith-vanilla.scpack";
const MAX_BYTES: u64 = 256 * 1024;
const MAX_MODULES: usize = 256;
const REGISTRY: &str = "26.3";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Pack {
    id: String,
    registry: String,
    items: Vec<String>,
    entities: Vec<String>,
    modules: Vec<Module>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Module {
    id: String,
    #[serde(default)]
    requires: Vec<String>,
    #[serde(default)]
    items: Vec<String>,
    #[serde(default)]
    entities: Vec<String>,
    #[serde(default)]
    features: Vec<Feature>,
    #[serde(default)]
    immune_to_freezing: Vec<String>,
    #[serde(default)]
    immune_to_poison: Vec<String>,
    #[serde(default)]
    immune_to_weakness: Vec<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Feature {
    VillagerTrading,
    SnowballKnockback,
}

#[derive(Default, Debug)]
struct Enabled(Vec<bool>);

impl Enabled {
    fn add(&mut self, id: u16) {
        let index = usize::from(id);
        if self.0.len() <= index {
            self.0.resize(index + 1, false);
        }
        self.0[index] = true;
    }

    fn has(&self, id: u16) -> bool {
        self.0.get(usize::from(id)) == Some(&true)
    }

    fn count(&self) -> usize {
        self.0.iter().filter(|&&enabled| enabled).count()
    }
}

/// Resolved once, so hot paths only look up small integer IDs.
#[derive(Debug, Default)]
pub struct Content {
    items: Enabled,
    entities: Enabled,
    pub(crate) full_vanilla: bool,
    pub(crate) villager_trading: bool,
    pub(crate) snowball_knockback: bool,
    pub(crate) immune_to_freezing: HashSet<u16>,
    pub(crate) immune_to_poison: HashSet<u16>,
    pub(crate) immune_to_weakness: HashSet<u16>,
    modules: Vec<String>,
}

impl Content {
    fn base() -> Self {
        let mut profile = Self::default();
        for entity in [
            &EntityType::PLAYER,
            &EntityType::ITEM,
            &EntityType::EXPERIENCE_ORB,
            &EntityType::FALLING_BLOCK,
            &EntityType::ARROW,
            &EntityType::ZOMBIE,
            &EntityType::ARMOR_STAND,
            &EntityType::BLOCK_DISPLAY,
            &EntityType::ITEM_DISPLAY,
            &EntityType::TEXT_DISPLAY,
            &EntityType::INTERACTION,
            &EntityType::MARKER,
        ] {
            profile.entities.add(entity.id);
        }
        for item in [
            &Item::AIR,
            &Item::BOW,
            &Item::ARROW,
            &Item::SHIELD,
            &Item::WOODEN_SWORD,
            &Item::IRON_SWORD,
            &Item::IRON_PICKAXE,
            &Item::IRON_AXE,
            &Item::IRON_SHOVEL,
            &Item::STONE,
            &Item::DIRT,
            &Item::GRASS_BLOCK,
            &Item::COBBLESTONE,
            &Item::BEDROCK,
            &Item::OAK_LOG,
            &Item::OAK_PLANKS,
            &Item::STICK,
            &Item::CRAFTING_TABLE,
            &Item::CHEST,
            &Item::FURNACE,
            &Item::TORCH,
            &Item::GLASS,
            &Item::BARRIER,
            &Item::COMMAND_BLOCK,
            &Item::REPEATING_COMMAND_BLOCK,
            &Item::CHAIN_COMMAND_BLOCK,
            &Item::LEVER,
            &Item::REDSTONE_BLOCK,
            &Item::APPLE,
            &Item::BREAD,
            &Item::ROTTEN_FLESH,
            &Item::IRON_INGOT,
            &Item::GOLD_INGOT,
            &Item::EMERALD,
            &Item::COAL,
            &Item::ZOMBIE_SPAWN_EGG,
            &Item::ARMOR_STAND,
            &Item::STRING,
            &Item::FEATHER,
            &Item::FLINT,
        ] {
            profile.items.add(item.id);
        }
        profile
    }

    /// `auto` is the only mode that treats an absent pack as a normal base install.
    pub fn load(directory: &Path, selection: &str) -> io::Result<Self> {
        let selection = selection.trim();
        if selection == "none" {
            return Ok(Self::base());
        }
        let path = directory.join(FILE);
        let input = match File::open(&path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound && selection == "auto" => {
                return Ok(Self::base());
            }
            other => {
                other.map_err(|e| io::Error::new(e.kind(), format!("{}: {e}", path.display())))?
            }
        };
        let mut bytes = Vec::new();
        input.take(MAX_BYTES + 1).read_to_end(&mut bytes)?;
        Self::parse(&bytes, selection).map_err(|e| invalid(format!("{}: {e}", path.display())))
    }

    fn parse(bytes: &[u8], selection: &str) -> io::Result<Self> {
        if bytes.len() as u64 > MAX_BYTES {
            return Err(invalid("Sculith pack exceeds 256 KiB"));
        }
        let text = std::str::from_utf8(bytes).map_err(invalid)?;
        let (magic, body) = text
            .split_once('\n')
            .ok_or_else(|| invalid("Missing pack header"))?;
        if magic.trim_end_matches('\r') != "SCULITH-PACK/1" {
            return Err(invalid("Expected SCULITH-PACK/1"));
        }
        let pack: Pack = serde_json::from_str(body).map_err(invalid)?;
        if pack.id != "sculith-vanilla" || pack.registry != REGISTRY {
            return Err(invalid(format!(
                "Expected sculith-vanilla for registry {REGISTRY}"
            )));
        }
        let items = catalog(&pack.items, "item", |k| {
            Item::from_registry_key(k).map(|v| v.id)
        })?;
        let entities = catalog(&pack.entities, "entity", |k| {
            EntityType::from_name(k).map(|v| v.id)
        })?;
        let order = pack.order()?;
        let mut result = Self::base();
        let mut selected = HashSet::new();
        let all = matches!(selection, "auto" | "all");
        result.full_vanilla = all;
        if all {
            for id in items.values() {
                result.items.add(*id);
            }
            for id in entities.values() {
                result.entities.add(*id);
            }
        } else {
            let mut seen = HashSet::new();
            for key in selection.split(',').map(str::trim) {
                if !seen.insert(key) {
                    return Err(invalid(format!(
                        "Duplicate vanilla-modules selector '{key}'"
                    )));
                }
                if let Some(item) = key.strip_prefix("item.") {
                    result.items.add(lookup(&items, item)?);
                } else if let Some(entity) = key.strip_prefix("entity.") {
                    result.entities.add(lookup(&entities, entity)?);
                } else if order.iter().any(|module| module.id == key) {
                    selected.insert(key);
                } else {
                    return Err(invalid(format!("Unknown vanilla-modules selector '{key}'")));
                }
            }
        }
        // Visit dependents first. A diamond requires each shared module only once.
        for module in order.into_iter().rev() {
            let active = all || selected.contains(module.id.as_str());
            if active {
                selected.extend(module.requires.iter().map(String::as_str));
                result.modules.push(module.id.clone());
            }
            // Validate even inactive modules, so a typo cannot be hidden by selection.
            for name in &module.items {
                let id = lookup(&items, name)?;
                if active {
                    result.items.add(id);
                }
            }
            for name in &module.entities {
                let id = lookup(&entities, name)?;
                if active {
                    result.entities.add(id);
                }
            }
            for (names, dest) in [
                (&module.immune_to_freezing, &mut result.immune_to_freezing),
                (&module.immune_to_poison, &mut result.immune_to_poison),
                (&module.immune_to_weakness, &mut result.immune_to_weakness),
            ] {
                resolve_immunity(names, &entities, active, dest)?;
            }
            if active {
                for feature in &module.features {
                    match feature {
                        Feature::VillagerTrading => result.villager_trading = true,
                        Feature::SnowballKnockback => result.snowball_knockback = true,
                    }
                }
            }
        }
        result.modules.sort_unstable();
        result.validate()?;
        Ok(result)
    }

    /// An inactive passenger parks the entire vehicle. Splitting the tree would
    /// lose the mount relationship and could duplicate a passenger on re-enable.
    pub(crate) fn can_restore(&self, record: &NbtCompound) -> bool {
        fn allowed(profile: &Content, record: &NbtCompound, depth: u8) -> bool {
            let Some(kind) = record.get_string("id").and_then(EntityType::from_name) else {
                return false;
            };
            if depth >= 64 || !profile.entity(kind) {
                return false;
            }
            // A filled frame owns its item. Park the entire saved record while
            // the item is disabled; an empty frame legitimately has no Item.
            if (kind.id == EntityType::ITEM.id
                || kind.id == EntityType::ITEM_FRAME.id
                || kind.id == EntityType::GLOW_ITEM_FRAME.id)
                && let Some(item) = record
                    .get_compound("Item")
                    .and_then(|stack| stack.get_string("id"))
                && !Item::from_registry_key(item).is_some_and(|item| profile.item(item))
            {
                return false;
            }
            record
                .get_list("Passengers")
                .unwrap_or_default()
                .iter()
                .all(|tag| {
                    tag.extract_compound()
                        .is_some_and(|child| allowed(profile, child, depth + 1))
                })
        }
        allowed(self, record, 0)
    }

    fn validate(&self) -> io::Result<()> {
        if self.villager_trading
            && (!self.entity(&EntityType::VILLAGER) || !self.item(&Item::EMERALD))
        {
            return Err(invalid("Trading requires villagers and emeralds"));
        }
        if self.snowball_knockback
            && (!self.entity(&EntityType::SNOWBALL) || !self.item(&Item::SNOWBALL))
        {
            return Err(invalid(
                "Snowball knockback requires snowball items and entities",
            ));
        }
        Ok(())
    }

    #[must_use]
    pub fn item(&self, item: &Item) -> bool {
        self.items.has(item.id)
    }

    #[must_use]
    pub fn entity(&self, entity: &EntityType) -> bool {
        self.entities.has(entity.id)
    }
}

impl std::fmt::Display for Content {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} entities, {} items, {} modules",
            self.entities.count(),
            self.items.count(),
            self.modules.len()
        )?;
        if !self.modules.is_empty() {
            write!(f, " [{}]", self.modules.join(", "))?;
        }
        Ok(())
    }
}

impl Pack {
    /// Topological order without recursive descent into untrusted dependencies.
    fn order(&self) -> io::Result<Vec<&Module>> {
        if self.modules.len() > MAX_MODULES {
            return Err(invalid("Too many content modules"));
        }
        let mut ids = HashSet::new();
        for m in &self.modules {
            if !identifier(&m.id)
                || matches!(m.id.as_str(), "auto" | "all" | "none")
                || !ids.insert(m.id.as_str())
            {
                return Err(invalid(format!("Invalid or duplicate module '{}'", m.id)));
            }
        }
        let mut result = Vec::new();
        let mut resolved = HashSet::new();
        while result.len() < self.modules.len() {
            let before = result.len();
            for m in &self.modules {
                if !resolved.contains(m.id.as_str())
                    && m.requires.iter().all(|key| resolved.contains(key.as_str()))
                {
                    resolved.insert(m.id.as_str());
                    result.push(m);
                }
            }
            if result.len() == before {
                let pending: Vec<_> = ids.difference(&resolved).copied().collect();
                return Err(invalid(format!(
                    "Missing or cyclic module dependencies: {pending:?}"
                )));
            }
        }
        Ok(result)
    }
}

fn identifier(key: &str) -> bool {
    !key.is_empty()
        && key.len() <= 96
        && key
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'_')
}

fn catalog<'a>(
    keys: &'a [String],
    kind: &str,
    find: impl Fn(&str) -> Option<u16>,
) -> io::Result<HashMap<&'a str, u16>> {
    let mut ids = HashMap::new();
    for key in keys {
        let id = find(key).ok_or_else(|| invalid(format!("Unknown {kind} '{key}'")))?;
        if !identifier(key) || ids.insert(key.as_str(), id).is_some() {
            return Err(invalid(format!("Invalid or duplicate {kind} '{key}'")));
        }
    }
    Ok(ids)
}

fn lookup(catalog: &HashMap<&str, u16>, key: &str) -> io::Result<u16> {
    catalog
        .get(key)
        .copied()
        .ok_or_else(|| invalid(format!("'{key}' is missing from the pack catalogue")))
}

fn resolve_immunity(
    names: &[String],
    entities: &HashMap<&str, u16>,
    active: bool,
    dest: &mut HashSet<u16>,
) -> io::Result<()> {
    for name in names {
        if let Some(tag) = name.strip_prefix('#') {
            let ids = get_tag_ids(EntityType::tag_key(), &format!("minecraft:{tag}"))
                .ok_or_else(|| invalid(format!("Unknown immunity tag '{name}'")))?;
            if active {
                dest.extend(ids);
            }
        } else {
            let id = lookup(entities, name)?;
            if active {
                dest.insert(id);
            }
        }
    }
    Ok(())
}

fn invalid(message: impl std::fmt::Display) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.to_string())
}

#[cfg(test)]
mod tests;

#[cfg(test)]
const DISTRIBUTION: &[u8] =
    include_bytes!("../../../../packs/sculith-vanilla/sculith-vanilla.scpack");

#[cfg(test)]
pub(crate) fn install_for_test(folder: &tempfile::TempDir) -> io::Result<()> {
    let directory = folder.path().join("packs");
    std::fs::create_dir_all(&directory)?;
    std::fs::write(directory.join(FILE), DISTRIBUTION)
}
