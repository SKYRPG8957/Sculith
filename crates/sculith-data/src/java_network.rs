//! The server's indices are stable. Only per-connection registry payloads vary.
use crate::registry::{REGISTRY_V_26_3, Registry, RegistryEntryData};
use sculith_util::version::JavaMinecraftVersion;

#[rustfmt::skip]
#[path = "generated/java_network.rs"]
mod wire;

#[path = "java_network_tags.rs"]
mod tags;

pub use tags::{NETWORK_TAGS, NetworkTags};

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
/// New client entries normally follow custom entries to preserve server IDs.
/// The jukebox has a stable server ID for its new entry as well.
pub fn prepare(registries: &mut Vec<Registry>, version: JavaMinecraftVersion, known_core: bool) {
    let current = version.uses_26_4_layout();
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
            // Both events and item holders refer to the same zero-based song
            // registry. Preserve the legacy prefix, the chosen pack payload,
            // and the relative order of the remaining custom entries.
            if table.id == "minecraft:jukebox_song"
                && let Some(offset) = entries[custom_start..]
                    .iter()
                    .position(|entry| entry.entry_id == "minecraft:flurry")
            {
                entries[custom_start..=custom_start + offset].rotate_right(1);
            }
        }
    }
}

#[cfg(all(
    test,
    feature = "jukebox_song",
    feature = "item",
    feature = "data_component"
))]
mod tests {
    use super::*;
    use crate::{
        data_component_impl::JukeboxPlayableImpl, item::Item, item_stack::ItemStack,
        jukebox_song::JukeboxSong,
    };
    use JavaMinecraftVersion::{V_26_3, V_26_4, V_26_4_1};

    #[test]
    fn jukebox_registry_keeps_old_ids_and_current_pack_overrides() -> Result<(), &'static str> {
        let key = "minecraft:jukebox_song";
        let flurry = JukeboxSong::Flurry;
        assert_eq!(flurry.get_id(), 22);
        for version in [V_26_3, V_26_4, V_26_4_1] {
            for known in [false, true] {
                for replace in [false, true] {
                    let mut songs = Registry::get_synced(version)
                        .into_iter()
                        .find(|reg| reg.registry_id == key)
                        .ok_or("missing jukebox registry")?;
                    assert_eq!(songs.registry_entries.len(), 22);
                    let custom = |name: &str| RegistryEntryData {
                        entry_id: name.to_owned(),
                        data: Some(vec![10, 0].into_boxed_slice()),
                    };
                    songs.registry_entries.push(custom("example:first"));
                    if replace {
                        songs.registry_entries.push(custom(flurry.registry_key()));
                    }
                    songs.registry_entries.push(custom("other:last"));
                    let mut registries = vec![songs];
                    prepare(&mut registries, version, known);
                    let entries = &registries[0].registry_entries;
                    for (id, entry) in entries.iter().take(22).enumerate() {
                        let song =
                            JukeboxSong::from_java_id(id as u32, version).ok_or("legacy disc")?;
                        assert_eq!(song.registry_key(), entry.entry_id);
                    }
                    if version.uses_26_4_layout() {
                        let item = &entries[22];
                        assert_eq!(item.entry_id, flurry.registry_key());
                        if replace {
                            assert_eq!(item, &custom(flurry.registry_key()));
                        } else {
                            assert_eq!(item.data.is_none(), known);
                        }
                        assert_eq!(
                            &entries[23..],
                            &[custom("example:first"), custom("other:last")]
                        );
                    } else {
                        assert_eq!(entries[22], custom("example:first"));
                        assert_eq!(entries.len(), if replace { 25 } else { 24 });
                        assert!(JukeboxSong::from_java_id(22, version).is_none());
                    }
                }
            }
        }
        Ok(())
    }

    #[test]
    fn flurry_metadata_matches_the_synced_entry_and_legacy_disc()
    -> Result<(), Box<dyn std::error::Error>> {
        use sculith_nbt::{Nbt, deserializer::NbtReadHelperJava};
        let song = JukeboxSong::Flurry;
        let entry = wire::TABLES
            .iter()
            .find(|table| table.id == "minecraft:jukebox_song")
            .and_then(|table| {
                table
                    .entries
                    .iter()
                    .find(|entry| entry.id == song.registry_key())
            })
            .ok_or("missing Flurry metadata")?;
        let mut reader = NbtReadHelperJava::new(std::io::Cursor::new(entry.current));
        let data = Nbt::read_unnamed(&mut reader)?.root_tag;
        assert_eq!(
            data.get_float("length_in_seconds"),
            Some(song.length_in_seconds() as f32)
        );
        assert_eq!(
            data.get_int("comparator_output"),
            Some(i32::from(song.comparator_output()))
        );
        let item = ItemStack::new(1, &Item::MUSIC_DISC_FLURRY);
        let playable = item
            .get_data_component::<JukeboxPlayableImpl>()
            .ok_or("missing disc metadata")?;
        assert_eq!(playable.song, song.registry_key());
        assert_eq!(
            JukeboxPlayableImpl::read_data(
                &crate::data_component_impl::DataComponentImpl::write_data(playable)
            )
            .as_ref(),
            Some(playable)
        );
        assert_eq!(item.item.java_id(V_26_3), Item::MUSIC_DISC_CAT.id);
        assert_eq!(song.java_id(V_26_3), JukeboxSong::Cat.get_id());
        assert_eq!(song.java_id(V_26_4_1), 22);
        Ok(())
    }
}
