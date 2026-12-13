use std::io::Write;

use crate::{ClientPacket, WritingError, ser::NetworkWriteExt};

use crate::codec::var_int::VarInt;
use sculith_data::{
    java_network::NETWORK_TAGS,
    packet::clientbound::config::UPDATE_TAGS,
    registry::Registry,
    tag::{RegistryKey, get_registry_key_tags},
};
use sculith_macros::java_packet;
use sculith_util::version::JavaMinecraftVersion;

#[java_packet(UPDATE_TAGS)]
pub struct CUpdateTags<'a> {
    pub tags: &'a [RegistryKey],
    registries: &'a [Registry],
}

impl<'a> CUpdateTags<'a> {
    #[must_use]
    pub const fn new(tags: &'a [RegistryKey]) -> Self {
        Self {
            tags,
            registries: &[],
        }
    }

    #[must_use]
    pub const fn with_registries(mut self, registries: &'a [Registry]) -> Self {
        self.registries = registries;
        self
    }

    fn write_current(&self, write: &mut impl Write) -> Result<(), WritingError> {
        // Only dynamic registries need translation. In particular, a custom entry
        // may sit between the old built-ins and newly appended 26.4 definitions.
        let groups: Vec<_> = NETWORK_TAGS
            .iter()
            .filter_map(|group| {
                let key = RegistryKey::from_string(group.id.strip_prefix("minecraft:")?);
                if key.is_some_and(|k| !self.tags.contains(&k)) {
                    return None;
                }
                Some((group, key, group.remap(self.registries)?))
            })
            .collect();
        let version = JavaMinecraftVersion::V_26_4;
        write.write_list(&groups, |p, (group, key, order)| {
            p.write_string(group.id)?;
            let extra = key
                .and_then(|k| get_registry_key_tags(version, k))
                .into_iter()
                .flat_map(|map| map.entries())
                .filter(|(name, _)| !name.starts_with("minecraft:"))
                .collect::<Vec<_>>();
            let count = group.tags.len() + extra.len();
            p.write_var_int(
                &count
                    .try_into()
                    .map_err(|_| WritingError::Message("too many registry tags".into()))?,
            )?;
            for &(name, ids) in group.tags {
                p.write_string_bounded(name, u16::MAX as usize)?;
                p.write_list(ids, |p, &id| {
                    let raw = usize::from(id);
                    let index = order.get(raw).copied().unwrap_or(raw);
                    p.write_var_int(
                        &index
                            .try_into()
                            .map_err(|_| WritingError::Message("invalid tag member".into()))?,
                    )
                })?;
            }
            if let Some(key) = key {
                for (name, tag) in extra {
                    p.write_string_bounded(name, u16::MAX as usize)?;
                    p.write_list(tag.1, |p, &id| {
                        p.write_var_int(&VarInt::from(sculith_data::java::tag_entry(
                            *key, id, version,
                        )))
                    })?;
                }
            }
            Ok(())
        })
    }
}

impl ClientPacket for CUpdateTags<'_> {
    fn write_packet_data(
        &self,
        mut write: impl Write,
        version: &JavaMinecraftVersion,
    ) -> Result<(), WritingError> {
        if *version == JavaMinecraftVersion::V_26_4 {
            return self.write_current(&mut write);
        }
        let valid_keys: Vec<_> = self
            .tags
            .iter()
            .copied()
            .filter(|key| key.is_valid_for_version(*version))
            .collect();

        write.write_list(&valid_keys, |p, &registry_key| {
            p.write_string(&format!("minecraft:{}", registry_key.identifier_string()))?;

            let Some(values) = get_registry_key_tags(*version, registry_key) else {
                // no tags defined for that registry key in this version
                // write an empty list and continue
                p.write_var_int(&VarInt::from(0))?;
                return Ok(());
            };
            p.write_var_int(&values.len().try_into().map_err(|_| {
                WritingError::Message(format!("{} isn't representable as a VarInt", values.len()))
            })?)?;

            for (key, values) in values.entries() {
                // This is technically a `ResourceLocation` but same thing
                p.write_string_bounded(key, u16::MAX as usize)?;
                p.write_list(values.1, |p, &id| {
                    p.write_var_int(&VarInt::from(sculith_data::java::tag_entry(
                        registry_key,
                        id,
                        *version,
                    )))
                })?;
            }

            Ok(())
        })
    }
}
