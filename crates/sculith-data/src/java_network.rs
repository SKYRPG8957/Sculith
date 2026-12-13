//! The server's indices are stable. Only per-connection registry payloads vary.
use crate::registry::{REGISTRY_V_26_3, Registry, RegistryEntryData};
use sculith_util::version::JavaMinecraftVersion;

#[rustfmt::skip]
#[path = "generated/java_network.rs"]
mod wire;

#[rustfmt::skip]
#[path = "generated/java_tags.rs"]
mod tags;

pub use tags::TABLES as NETWORK_TAGS;

/// Static registry IDs are final. Dynamic IDs are positions in the vanilla order,
/// which may differ from the order already synchronized with this connection.
pub struct NetworkTags {
    pub id: &'static str,
    pub order: &'static [&'static str],
    pub tags: &'static [(&'static str, &'static [u16])],
}

impl NetworkTags {
    #[must_use]
    pub fn remap(&self, registries: &[Registry]) -> Option<Vec<usize>> {
        if self.order.is_empty() {
            return Some(Vec::new());
        }
        let registry = registries
            .iter()
            .find(|registry| registry.registry_id == self.id)?;
        let ids: std::collections::HashMap<_, _> = registry
            .registry_entries
            .iter()
            .enumerate()
            .map(|(index, entry)| (entry.entry_id.as_str(), index))
            .collect();
        self.order
            .iter()
            .map(|name| ids.get(name).copied())
            .collect()
    }
}

struct Entry {
    id: &'static str,
    previous: Option<&'static [u8]>,
    current: &'static [u8],
}

impl Entry {
    const fn same(id: &'static str, current: &'static [u8]) -> Self {
        Self::changed(id, current, current)
    }

    const fn changed(id: &'static str, current: &'static [u8], previous: &'static [u8]) -> Self {
        Self {
            id,
            previous: Some(previous),
            current,
        }
    }

    const fn added(id: &'static str, current: &'static [u8]) -> Self {
        Self {
            id,
            previous: None,
            current,
        }
    }
}

struct Table {
    id: &'static str,
    entries: &'static [Entry],
}

/// Replace only unchanged vanilla entries. A data pack can override even a built-in ID.
/// New client entries must follow custom entries or existing server IDs would shift.
pub fn prepare(registries: &mut Vec<Registry>, version: JavaMinecraftVersion, known_core: bool) {
    let current = version == JavaMinecraftVersion::V_26_4;
    for table in wire::TABLES {
        let existing = registries
            .iter()
            .position(|reg| reg.registry_id == table.id);
        let index = match existing {
            Some(index) => index,
            None if current && table.entries.iter().all(|entry| entry.previous.is_none()) => {
                registries.push(Registry {
                    registry_id: table.id.to_owned(),
                    registry_entries: Vec::with_capacity(table.entries.len()),
                });
                registries.len() - 1
            }
            None => continue,
        };
        let entries = &mut registries[index].registry_entries;
        let baseline = REGISTRY_V_26_3
            .iter()
            .find(|reg| table.id.strip_prefix("minecraft:") == Some(reg.registry_id));
        if let Some(baseline) = baseline {
            for (entry, original) in entries.iter_mut().zip(baseline.entries) {
                if entry.entry_id.strip_prefix("minecraft:") != Some(original.name)
                    || entry.data.as_deref() != Some(original.data)
                {
                    continue;
                }
                let Ok(i) = table
                    .entries
                    .binary_search_by_key(&entry.entry_id.as_str(), |x| x.id)
                else {
                    // Server-created entries such as chat_type/raw are never supplied by core.
                    continue;
                };
                let wire = &table.entries[i];
                entry.data = if known_core {
                    None
                } else if current {
                    Some(wire.current.into())
                } else {
                    wire.previous.map(Into::into)
                };
            }
        }
        if current {
            let custom_start = baseline
                .map_or(0, |reg| reg.entries.len())
                .min(entries.len());
            let custom_end = entries.len();
            for wire in table.entries.iter().filter(|wire| wire.previous.is_none()) {
                if !entries[custom_start..custom_end]
                    .iter()
                    .any(|entry| entry.entry_id == wire.id)
                {
                    entries.push(RegistryEntryData {
                        entry_id: wire.id.to_owned(),
                        data: (!known_core).then(|| wire.current.into()),
                    });
                }
            }
        }
    }
}
