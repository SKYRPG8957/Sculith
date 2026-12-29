//! Network IDs only. Saves, Bedrock conversions and plugins use the stable server registries.
use crate::java_ids;
use sculith_util::version::JavaMinecraftVersion;

#[cfg(feature = "block")]
impl crate::BlockStateId {
    #[must_use]
    pub const fn java_id(self, version: JavaMinecraftVersion) -> u16 {
        match version {
            JavaMinecraftVersion::V_26_4 | JavaMinecraftVersion::V_26_4_1 => {
                // Server-only markers use their visual proxy in both Java registries.
                let id = self.as_u16() as usize;
                let local = if id < java_ids::BLOCK_STATE.len() {
                    id
                } else {
                    let fallback = self.java_26_3_id() as usize;
                    // Playlist states extend the saved palette after the build markers.
                    // Each precedes its non-playlist counterpart on the 26.4 wire.
                    if self.to_block_id().as_u16() == crate::BlockId::JUKEBOX.as_u16() {
                        return java_ids::BLOCK_STATE[fallback] - 1;
                    }
                    fallback
                };
                java_ids::BLOCK_STATE[local]
            }
            _ => self.java_26_3_id(),
        }
    }
}

#[cfg(feature = "item")]
impl crate::item::Item {
    #[must_use]
    pub const fn java_id(&self, version: JavaMinecraftVersion) -> u16 {
        match version {
            JavaMinecraftVersion::V_26_4 | JavaMinecraftVersion::V_26_4_1 => {
                java_ids::ITEM[self.id as usize]
            }
            _ => self.java_26_3_id(),
        }
    }

    #[must_use]
    pub fn from_java_id(id: u16, version: JavaMinecraftVersion) -> Option<&'static Self> {
        let local = match version {
            JavaMinecraftVersion::V_26_4 | JavaMinecraftVersion::V_26_4_1 => {
                *java_ids::ITEM_FROM_WIRE.get(usize::from(id))?
            }
            _ => id,
        };
        let item = Self::from_id(local)?;
        (item.java_id(version) == id).then_some(item)
    }
}

#[cfg(feature = "jukebox_song")]
impl crate::jukebox_song::JukeboxSong {
    /// Use the same legacy disc as the item registry for older Java clients.
    #[must_use]
    pub const fn java_id(self, version: JavaMinecraftVersion) -> u32 {
        match self {
            Self::Flurry if !version.uses_26_4_layout() => Self::Cat.get_id(),
            _ => self.get_id(),
        }
    }

    #[must_use]
    pub fn from_java_id(id: u32, version: JavaMinecraftVersion) -> Option<Self> {
        Self::from_id(id).filter(|song| song.java_id(version) == id)
    }
}

#[cfg(feature = "data_component")]
impl crate::data_component::DataComponent {
    #[must_use]
    pub const fn java_id(self, version: JavaMinecraftVersion) -> u8 {
        match version {
            JavaMinecraftVersion::V_26_4 | JavaMinecraftVersion::V_26_4_1 => {
                java_ids::DATA_COMPONENT_TYPE[self.to_id() as usize] as u8
            }
            _ => self.to_id(),
        }
    }

    #[must_use]
    pub fn from_java_id(id: u8, version: JavaMinecraftVersion) -> Option<Self> {
        let local = if version.uses_26_4_layout() {
            // 26.4 inserts dispense_behavior. Do not decode it as a different component.
            java_ids::DATA_COMPONENT_TYPE
                .binary_search(&u16::from(id))
                .ok()? as u8
        } else {
            id
        };
        Self::try_from_id(local)
    }
}

#[cfg(feature = "entity_type")]
#[must_use]
pub fn entity_type(id: u16, version: JavaMinecraftVersion) -> u16 {
    use crate::entity_type::EntityType;
    match (version, id) {
        (JavaMinecraftVersion::V_26_4 | JavaMinecraftVersion::V_26_4_1, _) => java_ids::ENTITY_TYPE
            .get(usize::from(id))
            .copied()
            .unwrap_or(id),
        (_, x) if x == EntityType::FROSTBITE.id => EntityType::ZOMBIE.id,
        (_, x) if x == EntityType::ICE_BALL.id => EntityType::SNOWBALL.id,
        _ => id,
    }
}

#[must_use]
pub fn block(id: u16, version: JavaMinecraftVersion) -> u16 {
    #[cfg(feature = "block")]
    let id = match crate::BlockId::new(id) {
        Some(crate::BlockId::ALLOW) => crate::BlockId::LIME_CONCRETE.as_u16(),
        Some(crate::BlockId::DENY) => crate::BlockId::RED_CONCRETE.as_u16(),
        _ => id,
    };
    match version {
        JavaMinecraftVersion::V_26_4 | JavaMinecraftVersion::V_26_4_1 => {
            java_ids::BLOCK.get(usize::from(id)).copied().unwrap_or(id)
        }
        _ => id,
    }
}

#[must_use]
pub fn menu(id: i32, version: JavaMinecraftVersion) -> i32 {
    match version {
        JavaMinecraftVersion::V_26_4 | JavaMinecraftVersion::V_26_4_1 => java_ids::MENU
            .get(id as usize)
            .map_or(id, |&value| i32::from(value)),
        _ => id,
    }
}

#[must_use]
pub fn particle(id: i32, version: JavaMinecraftVersion) -> i32 {
    match version {
        JavaMinecraftVersion::V_26_4 | JavaMinecraftVersion::V_26_4_1 => java_ids::PARTICLE_TYPE
            .get(id as usize)
            .map_or(id, |&value| i32::from(value)),
        _ => id,
    }
}

#[must_use]
pub fn sound(id: u16, version: JavaMinecraftVersion) -> Option<u16> {
    match version {
        JavaMinecraftVersion::V_26_4 | JavaMinecraftVersion::V_26_4_1 => java_ids::SOUND_EVENT
            .get(usize::from(id))
            .copied()
            .filter(|&wire| wire != u16::MAX),
        _ => Some(id),
    }
}

#[cfg(feature = "tag")]
#[must_use]
pub fn tag_entry(key: crate::tag::RegistryKey, id: u16, version: JavaMinecraftVersion) -> u16 {
    use crate::tag::RegistryKey;
    if key == RegistryKey::Block {
        return block(id, version);
    }
    if !version.uses_26_4_layout() {
        return id;
    }
    let table: &[u16] = match key {
        RegistryKey::Item => &java_ids::ITEM,
        RegistryKey::EntityType => &java_ids::ENTITY_TYPE,
        RegistryKey::Fluid => &java_ids::FLUID,
        _ => return id,
    };
    table.get(usize::from(id)).copied().unwrap_or(id)
}

#[cfg(all(test, feature = "block"))]
mod tests {
    use super::{JavaMinecraftVersion, block};
    use crate::{Block, BlockState};

    #[test]
    fn jukebox_playlist_states_round_trip_without_shifting_older_ids() -> Result<(), &'static str> {
        use crate::{Property, PropertyKey, block_properties::JukeboxLikeProperties};

        let jukebox = &Block::JUKEBOX;
        assert_eq!(jukebox.default_state.id.as_u16(), 8634);
        assert_eq!(jukebox.states.len(), 4);
        assert_eq!(Block::OAK_FENCE.states[0].id.as_u16(), 8635);
        assert_eq!(Block::ALLOW.default_state.id.as_u16(), 37838);
        assert_eq!(Block::DENY.default_state.id.as_u16(), 37839);
        let key = PropertyKey::from_str("playlist_mode").ok_or("missing playlist_mode")?;
        for (record, playlist, saved, legacy, current) in [
            (true, true, 37840, 8633, 9044),
            (true, false, 8633, 8633, 9045),
            (false, true, 37841, 8634, 9046),
            (false, false, 8634, 8634, 9047),
        ] {
            let mode = Property::from_key_value_str(key, if playlist { "true" } else { "false" })
                .ok_or("cannot parse playlist_mode")?;
            let state = jukebox
                .from_properties(&[Property::HasRecord(record), mode])
                .to_state_id(jukebox);
            assert_eq!(state.as_u16(), saved);
            assert_eq!(state.to_block_id(), jukebox.id);
            assert_eq!(state.to_state().id, state);
            let props = JukeboxLikeProperties::from_state_id(state);
            assert_eq!((props.has_record, props.playlist_mode), (record, playlist));
            let decoded = jukebox
                .properties(state)
                .ok_or("missing jukebox properties")?;
            assert_eq!(
                jukebox
                    .from_properties(&decoded.to_props())
                    .to_state_id(jukebox),
                state
            );
            assert_eq!(state.java_id(JavaMinecraftVersion::V_26_3), legacy);
            assert_eq!(state.java_id(JavaMinecraftVersion::V_26_4), current);
            assert_eq!(state.java_id(JavaMinecraftVersion::V_26_4_1), current);
            let bedrock = BlockState::to_be_network_id(state);
            assert_eq!(bedrock, 1_605_519_270);
            assert_eq!(BlockState::legacy_bedrock_network_id(bedrock), bedrock);
        }
        // Existing palettes without a playlist key must restore the old states.
        for (record, saved) in [(true, 8633), (false, 8634)] {
            let props = jukebox.from_properties(&[Property::HasRecord(record)]);
            assert_eq!(props.to_state_id(jukebox).as_u16(), saved);
        }
        Ok(())
    }

    #[test]
    fn build_markers_preserve_server_and_bedrock_identity() {
        for (marker, proxy) in [
            (&Block::ALLOW, &Block::LIME_CONCRETE),
            (&Block::DENY, &Block::RED_CONCRETE),
        ] {
            let state = marker.default_state.id;
            assert_ne!(state, proxy.default_state.id);
            assert_eq!(Block::from_state_id(state).id, marker.id);
            let hash = BlockState::to_be_network_id(state);
            assert_ne!(
                hash,
                BlockState::to_be_network_id(Block::AIR.default_state.id)
            );
            assert_ne!(hash, BlockState::to_be_network_id(proxy.default_state.id));
            assert_eq!(BlockState::legacy_bedrock_network_id(hash), hash);
            for version in [
                JavaMinecraftVersion::V_26_3,
                JavaMinecraftVersion::V_26_4,
                JavaMinecraftVersion::V_26_4_1,
            ] {
                assert_eq!(
                    state.java_id(version),
                    proxy.default_state.id.java_id(version)
                );
                assert_eq!(
                    block(marker.id.as_u16(), version),
                    block(proxy.id.as_u16(), version)
                );
            }
        }
        assert_ne!(
            BlockState::to_be_network_id(Block::ALLOW.default_state.id),
            BlockState::to_be_network_id(Block::DENY.default_state.id)
        );
    }
}
