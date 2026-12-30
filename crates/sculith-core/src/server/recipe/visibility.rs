use bytes::Bytes;
use sculith_inventory::crafting::recipe_provider::RecipeProvider;
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

use sculith_protocol::bedrock::client::BedrockRecipe;
use sculith_protocol::java::client::play::{CRecipeBookAdd, CRecipeBookRemove};
use sculith_util::version::JavaMinecraftVersion;

use super::{RecipeManager, command_recipe_id};
use crate::{
    entity::player::Player,
    net::{ClientPlatform, bedrock::BedrockClient, java::JavaClient},
    server::Server,
};

fn bedrock_key(row: &BedrockRecipe) -> (&str, &str) {
    match row {
        BedrockRecipe::Shaped(row) => (&row.block, &row.recipe_id),
        BedrockRecipe::Shapeless(row) => (&row.block, &row.recipe_id),
    }
}

impl RecipeManager {
    pub(crate) fn java_choices(&self, version: JavaMinecraftVersion) -> Vec<String> {
        let mut choices = self.command_recipe_ids();
        choices.extend(
            CRecipeBookAdd::builtin_recipes(version.native_codec(), |item| self.item_enabled(item))
                .map(|(_, key)| key.to_owned()),
        );
        choices.sort_unstable();
        choices.dedup();
        choices
    }

    pub(crate) fn bedrock_choices(&self, legacy: bool) -> Vec<String> {
        let mut data = crate::net::bedrock::recipe::crafting_data(self, legacy);
        let dynamic = std::mem::take(&mut data.recipes);
        // The bundled table follows the server's immutable content profile.
        // Dynamic and winter rows already have the viewer's protocol layout.
        let mut choices = self.table_keys[usize::from(legacy)]
            .get_or_init(|| {
                let mut names = Vec::new();
                if let Err(err) = data.filter_table(|name| {
                    if sculith_util::identifier::Identifier::parse(name).is_ok() {
                        names.push(name.to_owned());
                    }
                    true
                }) {
                    tracing::warn!(legacy, ?err, "Could not list Bedrock crafting table");
                    names.clear();
                }
                names
            })
            .clone();
        choices.extend(dynamic.iter().filter_map(|row| {
            let (_, name) = bedrock_key(row);
            sculith_util::identifier::Identifier::parse(name)
                .ok()
                .map(|id| id.to_string())
        }));
        choices
    }
}

fn canonical(name: &str) -> &str {
    name.strip_prefix("minecraft:").unwrap_or(name)
}

// These are session book preferences, never a grant of permission to craft.
// Keys, unlike display and network IDs, survive a catalogue refresh.
#[derive(Default, Clone, PartialEq, Eq)]
struct RecipeFilter {
    hide_all: bool,
    exceptions: BTreeSet<String>,
    // Bedrock's wildcard is scoped to the table. An explicitly hidden
    // station recipe stays hidden even after a table-wide grant.
    hidden_stations: BTreeSet<String>,
}

impl RecipeFilter {
    fn visible(&self, key: &str) -> bool {
        self.hide_all == self.exceptions.contains(canonical(key))
    }

    fn apply(&mut self, change: &Change<'_>) {
        match change {
            Change::Refresh => {}
            Change::All(give) => {
                self.hide_all = !*give;
                self.exceptions.clear();
            }
            Change::Keys { give, keys } => {
                for &key in keys {
                    if *give == self.hide_all {
                        self.exceptions.insert(key.to_owned());
                    } else {
                        self.exceptions.remove(key);
                    }
                }
            }
        }
    }
}

// A packet hook can call /recipe on the same player. A nested replacement
// would arrive before the packet that triggered the hook and be lost.
#[derive(Default)]
pub struct RecipeView {
    sending: AtomicBool,
    filter: Mutex<RecipeFilter>,
}
struct Sending<'a>(&'a AtomicBool);

impl Drop for Sending<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

impl RecipeView {
    fn begin(&self) -> Option<Sending<'_>> {
        self.sending
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .ok()
            .map(|_| Sending(&self.sending))
    }
}

#[derive(Eq, PartialEq, Ord, PartialOrd)]
enum BookCodec {
    Java(JavaMinecraftVersion),
    Bedrock { legacy: bool },
}

enum Change<'a> {
    Refresh,
    All(bool),
    Keys { give: bool, keys: BTreeSet<&'a str> },
}

/// Encoded data may be shared for the same command and protocol. Delivery
/// still goes through each player's observers and outgoing queue.
pub struct BookUpdate<'a> {
    change: Change<'a>,
    revision: u64,
    common: BTreeMap<BookCodec, (Bytes, usize, RecipeFilter)>,
}

impl<'a> BookUpdate<'a> {
    pub(super) const fn refresh() -> Self {
        Self {
            change: Change::Refresh,
            revision: 0,
            common: BTreeMap::new(),
        }
    }

    pub(crate) fn all(give: bool) -> Self {
        Self {
            change: Change::All(give),
            ..Self::refresh()
        }
    }

    pub(crate) fn keys(give: bool, names: impl IntoIterator<Item = &'a str>) -> Self {
        Self {
            change: Change::Keys {
                give,
                keys: names.into_iter().map(canonical).collect(),
            },
            ..Self::refresh()
        }
    }

    pub(crate) fn send(&mut self, server: &Server, player: &Player) -> Option<usize> {
        let revision = server.recipe_manager.recipe_revision();
        if self.revision != revision {
            self.common.clear();
            self.revision = revision;
        }
        let view = &player.recipe_view;
        let Some(_sending) = view.begin() else {
            if matches!(self.change, Change::Refresh) {
                // A command currently owns this connection. Retry just the
                // pending refresh next tick, after the observer returns.
                server.recipe_manager.changed.store(true, Ordering::Release);
            }
            return None;
        };
        let mut filter = view
            .filter
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let codec = match player.client.as_ref() {
            ClientPlatform::Java(client) => {
                let version = client.version.load();
                if version < JavaMinecraftVersion::V_1_21_2 {
                    return matches!(self.change, Change::Refresh).then_some(0);
                }
                if matches!(self.change, Change::Refresh)
                    && !server.advanced_config.recipe.send_recipes
                {
                    return Some(0);
                }
                BookCodec::Java(version.native_codec())
            }
            ClientPlatform::Bedrock(client) => BookCodec::Bedrock {
                legacy: !client.uses_26_70_layout(),
            },
        };
        // Cache only identical views. A hidden personal row must never leak
        // into another viewer's replacement packet.
        let shared = filter.hidden_stations.is_empty()
            && (matches!(self.change, Change::All(_))
                || (!filter.hide_all && filter.exceptions.is_empty()));
        let (data, count, filter) = if let Some(hit) = self.common.get(&codec).filter(|_| shared) {
            hit.clone()
        } else {
            filter.apply(&self.change);
            let (bytes, count) = match player.client.as_ref() {
                ClientPlatform::Java(client) => self.java(server, client, &filter),
                ClientPlatform::Bedrock(client) => self.bedrock(server, client, &mut filter),
            }?;
            let encoded = (bytes, count, filter);
            if shared {
                self.common.insert(codec, encoded.clone());
            }
            encoded
        };
        if server.recipe_manager.recipe_revision() != revision {
            return None;
        }
        let queued = match player.client.as_ref() {
            ClientPlatform::Java(client) => client.try_enqueue_recipe_book(data),
            ClientPlatform::Bedrock(client) => client.try_enqueue_recipe_book(data),
        };
        if !queued {
            return None;
        }
        if !matches!(self.change, Change::Refresh) {
            *view
                .filter
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = filter;
        }
        Some(count)
    }

    fn java(
        &self,
        server: &Server,
        client: &JavaClient,
        filter: &RecipeFilter,
    ) -> Option<(Bytes, usize)> {
        let version = client.version.load().native_codec();
        let book = server.recipe_manager.java_book();
        let replace = matches!(self.change, Change::Refresh);
        let full = matches!(self.change, Change::All(_))
            || (replace && filter.exceptions.is_empty() && !filter.hide_all);
        let enabled = |item: &sculith_data::item::Item| server.content.item(item);
        let mut builtin = Vec::new();
        let mut ids = Vec::new();
        let mut rows = Vec::new();
        let (ids, rows) = if full {
            (book.ids(), book.recipes())
        } else {
            let mut missing = match &self.change {
                Change::Keys { keys, .. } if keys.is_empty() => return None,
                Change::Keys { keys, .. } => Some(keys.clone()),
                _ => None,
            };
            let mut include = |name: Option<&str>| match &self.change {
                Change::Keys { keys, .. } => name.is_some_and(|key| {
                    let key = canonical(key);
                    if let Some(left) = &mut missing {
                        left.remove(key);
                    }
                    keys.contains(key)
                }),
                _ => name.map_or(!filter.hide_all, |key| filter.visible(key)),
            };
            for (id, key) in CRecipeBookAdd::builtin_recipes(version, enabled) {
                if include(Some(key)) {
                    builtin.push(id);
                }
            }
            for (display, row) in book.iter() {
                if include(command_recipe_id(row)) {
                    ids.push(display);
                    rows.push(row.clone());
                }
            }
            if missing.is_some_and(|keys| !keys.is_empty()) {
                return None;
            }
            (ids.as_slice(), rows.as_slice())
        };
        if matches!(
            self.change,
            Change::All(false) | Change::Keys { give: false, .. }
        ) {
            if full {
                builtin.extend(CRecipeBookAdd::builtin_display_ids(version, enabled));
            }
            builtin.extend(ids.iter().map(|id| id.display));
            let packet = CRecipeBookRemove::new(&builtin);
            return client
                .serialize_packet(&packet)
                .ok()
                .map(|data| (data, builtin.len()));
        }
        let count = rows.len()
            + if full && !replace {
                CRecipeBookAdd::builtin_display_ids(version, enabled).count()
            } else {
                builtin.len()
            };
        let packet = CRecipeBookAdd::new(replace, rows);
        let encoded = if full {
            client.serialize_packet(&packet.with_display_ids(enabled, ids, true))
        } else {
            client.serialize_packet(&packet.with_selected_ids(enabled, ids, &builtin))
        };
        encoded
            .inspect_err(|err| {
                tracing::warn!(?version, ?err, "Could not encode Java recipe book");
            })
            .ok()
            .map(|data| (data, count))
    }

    fn bedrock(
        &self,
        server: &Server,
        client: &BedrockClient,
        filter: &mut RecipeFilter,
    ) -> Option<(Bytes, usize)> {
        let legacy = !client.uses_26_70_layout();
        let mut packet = crate::net::bedrock::recipe::crafting_data(&server.recipe_manager, legacy);
        // The stock data uses always-unlocked rows. Replace the visible
        // catalogue, keeping the station, smithing and potion tables intact.
        let mut missing = match &self.change {
            Change::Keys { keys, .. } if keys.is_empty() => return None,
            Change::Keys { keys, .. } => Some(keys.clone()),
            _ => None,
        };
        // Plugin stations share the same wire packet, but are addressable
        // individually. Leave every unrelated cooking and stonecutting row alone.
        if missing.is_some() || !filter.hidden_stations.is_empty() {
            packet.recipes.retain(|row| {
                let (block, id) = bedrock_key(row);
                if block == "crafting_table" {
                    return true;
                }
                let id = canonical(id);
                if let Change::Keys { give, keys } = &self.change
                    && keys.contains(id)
                {
                    if let Some(left) = &mut missing {
                        left.remove(id);
                    }
                    if *give {
                        filter.hidden_stations.remove(id);
                    } else {
                        filter.hidden_stations.insert(id.to_owned());
                    }
                }
                !filter.hidden_stations.contains(id)
            });
        }
        let count = if filter.hide_all
            || !filter.exceptions.is_empty()
            || !matches!(self.change, Change::Refresh)
        {
            let (kept, hidden) = packet
                .filter_table(|name| {
                    if let Some(keys) = &mut missing {
                        keys.remove(canonical(name));
                    }
                    filter.visible(name)
                })
                .inspect_err(|err| {
                    tracing::warn!(legacy, ?err, "Could not select Bedrock recipe rows");
                })
                .ok()?;
            if missing.is_some_and(|keys| !keys.is_empty()) {
                return None;
            }
            match &self.change {
                Change::All(true) => kept,
                Change::All(false) => hidden,
                Change::Keys { keys, .. } => keys.len(),
                Change::Refresh => 0,
            }
        } else {
            0
        };
        client
            .serialize_packet(&packet)
            .inspect_err(|err| {
                tracing::warn!(legacy, ?err, "Could not encode Bedrock recipe book");
            })
            .ok()
            .map(|data| (data, count))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn choices_contain_builtin_keys_for_each_connection() {
        let manager = RecipeManager::new();
        for legacy in [true, false] {
            assert!(
                manager
                    .bedrock_choices(legacy)
                    .iter()
                    .any(|name| name == "minecraft:scaffolding")
            );
        }
        for version in [
            JavaMinecraftVersion::V_26_3,
            JavaMinecraftVersion::V_26_4,
            JavaMinecraftVersion::V_26_4_1,
        ] {
            let choices = manager.java_choices(version);
            assert!(choices.iter().any(|name| name == "minecraft:birch_planks"));
            assert!(choices.iter().any(|name| name == "minecraft:baked_potato"));
        }
    }

    #[test]
    fn observer_cannot_reenter_the_same_players_book() {
        let a = RecipeView::default();
        let b = RecipeView::default();
        let update = a.begin();
        assert!(update.is_some());
        assert!(a.begin().is_none());
        assert!(a.filter.try_lock().is_ok());
        assert!(b.begin().is_some());
        drop(update);
        assert!(a.begin().is_some());
    }

    #[test]
    fn book_changes_are_personal_and_survive_registry_refresh() {
        let mut a = RecipeFilter::default();
        let b = a.clone();
        a.apply(&BookUpdate::keys(false, ["minecraft:oak_planks", "oak_planks"]).change);
        assert!(!a.visible("oak_planks"));
        assert!(b.visible("minecraft:oak_planks"));
        assert!(a.visible("pack:oak_planks"));
        assert_eq!(a.exceptions.len(), 1);
        a.apply(&BookUpdate::all(false).change);
        a.apply(&BookUpdate::keys(true, ["pack:token"]).change);
        a.apply(&BookUpdate::refresh().change);
        assert!(a.visible("pack:token"));
        assert!(!a.visible("pack:other"));
        a.apply(&BookUpdate::all(true).change);
        assert!(a == b);
    }
}
