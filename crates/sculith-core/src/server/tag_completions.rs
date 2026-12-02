use std::collections::{BTreeMap, HashSet};
use std::sync::{Arc, Mutex, PoisonError, Weak};

use bytes::Bytes;
use rustc_hash::FxHashMap;
use sculith_protocol::bedrock::client::{CUpdateSoftEnum, SoftEnumAction};
use uuid::Uuid;

use crate::net::{ClientPlatform, bedrock::BedrockClient};

pub const TAG_VALUES_ENUM_NAME: &str = "TagValues";

#[derive(Default)]
pub struct TagCompletions {
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    values: BTreeMap<String, usize>,
    offline_players: FxHashMap<Uuid, HashSet<String>>,
    subscribers: FxHashMap<u64, Weak<ClientPlatform>>,
}

impl TagCompletions {
    pub(crate) fn snapshot(&self) -> Vec<String> {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .values
            .keys()
            .cloned()
            .collect()
    }

    pub(crate) fn change<'a>(
        &self,
        removed: impl IntoIterator<Item = &'a str>,
        added: impl IntoIterator<Item = &'a str>,
    ) {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .change(removed, added);
    }

    pub(crate) fn resume_player(&self, id: Uuid, tags: &HashSet<String>) {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .resume_player(id, tags);
    }

    pub(crate) fn park_player(&self, id: Uuid, tags: &HashSet<String>) {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .park_player(id, tags);
    }

    pub(crate) fn queue_catalog(
        &self,
        connection: &Arc<ClientPlatform>,
        client: &BedrockClient,
        catalog_values: Option<&[String]>,
        queue: impl FnOnce() -> bool,
    ) -> bool {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        // Packet observers ran before entering this lock. Queue the catalog and any correction
        // together so a first/last-membership update cannot overtake them.
        if catalog_values.is_none() {
            state.subscribers.remove(&client.id);
        }
        if !queue() {
            return false;
        }
        if let Some(values) = catalog_values {
            state
                .subscribers
                .insert(client.id, Arc::downgrade(connection));
            if !state.values.keys().eq(values) {
                state.send_current(client);
            }
        }
        true
    }

    pub(crate) fn send_current(&self, client: &BedrockClient) {
        let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if state.subscribers.contains_key(&client.id) {
            state.send_current(client);
        }
    }

    pub(crate) fn unsubscribe(&self, client_id: u64) {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .subscribers
            .remove(&client_id);
    }
}

impl State {
    fn resume_player(&mut self, id: Uuid, tags: &HashSet<String>) {
        let previous = self.offline_players.remove(&id).unwrap_or_default();
        self.change(
            previous.difference(tags).map(String::as_str),
            tags.difference(&previous).map(String::as_str),
        );
    }

    fn park_player(&mut self, id: Uuid, tags: &HashSet<String>) {
        // A parked set still holds its existing references. Replace any older parked set.
        if let Some(previous) = self.offline_players.remove(&id) {
            self.change(previous.iter().map(String::as_str), []);
        }
        if !tags.is_empty() {
            self.offline_players.insert(id, tags.clone());
        }
    }

    fn change<'a>(
        &mut self,
        removed: impl IntoIterator<Item = &'a str>,
        added: impl IntoIterator<Item = &'a str>,
    ) {
        let mut disappeared = Vec::new();
        let mut appeared = Vec::new();
        for tag in removed {
            if let Some(count) = self.values.get_mut(tag) {
                *count -= 1;
                if *count == 0
                    && let Some((name, _)) = self.values.remove_entry(tag)
                {
                    disappeared.push(name);
                }
            }
        }
        for tag in added {
            if let Some(count) = self.values.get_mut(tag) {
                *count += 1;
            } else {
                let tag = tag.to_owned();
                self.values.insert(tag.clone(), 1);
                appeared.push(tag);
            }
        }
        self.publish(disappeared, SoftEnumAction::Remove);
        self.publish(appeared, SoftEnumAction::Add);
    }

    fn publish(&mut self, mut values: Vec<String>, action: SoftEnumAction) {
        if values.is_empty() || self.subscribers.is_empty() {
            return;
        }
        values.sort_unstable();
        if let Some(data) = serialize_update(values, action) {
            self.subscribers.retain(|_, connection| {
                connection.upgrade().is_some_and(|connection| {
                    let ClientPlatform::Bedrock(client) = connection.as_ref() else {
                        return false;
                    };
                    !client.is_closed() && client.queue_translated_packet(data.clone(), Vec::new())
                })
            });
        }
    }

    fn send_current(&self, client: &BedrockClient) {
        if let Some(data) =
            serialize_update(self.values.keys().cloned().collect(), SoftEnumAction::Set)
        {
            client.queue_translated_packet(data, Vec::new());
        }
    }
}

fn serialize_update(values: Vec<String>, action: SoftEnumAction) -> Option<Bytes> {
    let packet = CUpdateSoftEnum {
        enum_name: TAG_VALUES_ENUM_NAME.to_owned(),
        values,
        action,
    };
    let mut bytes = Vec::new();
    if let Err(error) = BedrockClient::write_raw_packet(&packet, &mut bytes) {
        tracing::warn!(%error, "Could not serialize Bedrock tag completion");
        return None;
    }
    Some(bytes.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tag_values_follow_shared_membership_and_reconcile_saved_player_data() {
        let mut state = State::default();
        let player = Uuid::from_u128(1);
        let saved = HashSet::from(["Common".to_owned(), "Persisted".to_owned()]);

        state.change([], ["Common"]);
        state.resume_player(player, &saved);
        assert_eq!(state.values.get("Common"), Some(&2));
        assert_eq!(state.values.get("Persisted"), Some(&1));
        state.park_player(player, &saved);
        state.change(["Common"], []);
        assert_eq!(state.values.get("Common"), Some(&1));
        assert_eq!(state.values.get("Persisted"), Some(&1));

        let restored = HashSet::from(["Persisted".to_owned(), "Restored".to_owned()]);
        state.resume_player(player, &restored);
        assert!(!state.values.contains_key("Common"));
        assert_eq!(state.values.get("Persisted"), Some(&1));
        assert_eq!(state.values.get("Restored"), Some(&1));
        assert!(state.offline_players.is_empty());

        state.change(["Restored", "Persisted"], []);
        assert!(state.values.is_empty());
    }
}
