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
            // The 26.3 prefix stays ordered. New components are appended to the
            // stable table even if Java inserts them in the middle.
            if id == Self::DispenseBehavior.java_id(version) {
                return Some(Self::DispenseBehavior);
            }
            java_ids::DATA_COMPONENT_TYPE[..Self::DispenseBehavior.to_id() as usize]
                .binary_search(&u16::from(id))
                .ok()? as u8
        } else {
            id
        };
        Self::try_from_id(local).filter(|&ty| ty != Self::DispenseBehavior)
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

#[cfg(feature = "entity_type")]
#[must_use]
pub fn entity_type_from_java_id(id: u16, version: JavaMinecraftVersion) -> Option<u16> {
    let local = if version.uses_26_4_layout() {
        *java_ids::ENTITY_TYPE_FROM_WIRE.get(usize::from(id))?
    } else {
        id
    };
    crate::entity_type::EntityType::from_raw(local)?;
    (entity_type(local, version) == id).then_some(local)
}

#[must_use]
pub fn block(id: u16, version: JavaMinecraftVersion) -> u16 {
    #[cfg(feature = "block")]
    let id = match crate::BlockId::new(id) {
        Some(crate::BlockId::ALLOW) => crate::BlockId::LIME_CONCRETE.as_u16(),
        Some(crate::BlockId::DENY) => crate::BlockId::RED_CONCRETE.as_u16(),
        // Match the proxy already used for the same block in a legacy chunk.
        Some(block) if !version.uses_26_4_layout() => {
            let state = crate::Block::from_id(block).default_state.id;
            return crate::BlockStateId::new(state.java_26_3_id())
                .map_or(id, |proxy| proxy.to_block_id().as_u16());
        }
        _ => id,
    };
    if version.uses_26_4_layout() {
        java_ids::BLOCK.get(usize::from(id)).copied().unwrap_or(id)
    } else {
        id
    }
}

#[cfg(feature = "block")]
#[must_use]
pub fn block_from_java_id(id: u16, version: JavaMinecraftVersion) -> Option<u16> {
    let local = if version.uses_26_4_layout() {
        *java_ids::BLOCK_FROM_WIRE.get(usize::from(id))?
    } else {
        id
    };
    crate::BlockId::new(local)?;
    (block(local, version) == id).then_some(local)
}

#[must_use]
pub fn menu(id: i32, version: JavaMinecraftVersion) -> i32 {
    match version {
        JavaMinecraftVersion::V_26_4 | JavaMinecraftVersion::V_26_4_1 => java_ids::MENU
            .get(id as usize)
            .map_or(id, |&value| i32::from(value)),
        #[cfg(feature = "screen")]
        _ if id == crate::screen::WindowType::Jukebox as i32 => {
            crate::screen::WindowType::Generic9x3 as i32
        }
        _ => id,
    }
}

#[cfg(all(test, feature = "screen"))]
#[test]
fn playlist_menu_is_inserted_on_the_wire_only() {
    use crate::screen::WindowType;
    use JavaMinecraftVersion::{V_26_3, V_26_4, V_26_4_1};

    assert_eq!(WindowType::Stonecutter as i32, 24);
    assert_eq!(WindowType::Jukebox as i32, 25);
    for version in [V_26_3, V_26_4, V_26_4_1] {
        let current = version.uses_26_4_layout();
        assert_eq!(menu(WindowType::Generic9x3 as i32, version), 2);
        assert_eq!(
            menu(WindowType::Jukebox as i32, version),
            if current { 8 } else { 2 }
        );
        assert_eq!(
            menu(WindowType::Anvil as i32, version),
            if current { 9 } else { 8 }
        );
        assert_eq!(
            menu(WindowType::Stonecutter as i32, version),
            if current { 25 } else { 24 }
        );
    }
}

#[must_use]
pub fn particle(id: i32, version: JavaMinecraftVersion) -> i32 {
    match version {
        JavaMinecraftVersion::V_26_4 | JavaMinecraftVersion::V_26_4_1 => java_ids::PARTICLE_TYPE
            .get(id as usize)
            .map_or(id, |&value| i32::from(value)),
        // Freezing is appended after the 26.3 registry. Snowflake has the
        // same empty options and is available on older clients.
        _ if id == 128 => 104,
        _ => id,
    }
}

#[cfg(feature = "particle")]
#[must_use]
pub fn particle_from_java_id(
    id: i32,
    version: JavaMinecraftVersion,
) -> Option<crate::particle::Particle> {
    let wire = u16::try_from(id).ok()?;
    let local = if version.uses_26_4_layout() {
        // Prefer snowflake over the old item_snowball alias.
        u16::try_from(
            java_ids::PARTICLE_TYPE
                .iter()
                .rposition(|&entry| entry == wire)?,
        )
        .ok()?
    } else if wire < 128 {
        wire
    } else {
        return None;
    };
    crate::particle::Particle::from_id(local)
}

#[cfg(all(test, feature = "particle"))]
#[test]
fn freezing_uses_the_negotiated_registry_without_moving_plugin_ids() {
    use crate::particle::Particle;
    use JavaMinecraftVersion::{V_26_3, V_26_4, V_26_4_1};
    assert_eq!(Particle::from_name("freezing"), Some(Particle::Freezing));
    assert_eq!(Particle::SulfurCubeGoo.to_id(), 127);
    assert_eq!(Particle::Freezing.to_id(), 128);
    assert_eq!(
        particle(Particle::Freezing as i32, V_26_3),
        Particle::Snowflake as i32
    );
    for version in [V_26_4, V_26_4_1] {
        assert_eq!(particle(Particle::Freezing as i32, version), 31);
        assert_eq!(particle(Particle::ItemSnowball as i32, version), 104);
        let mut present = [false; 128];
        for local in 0..=128 {
            present[particle(local, version) as usize] = true;
        }
        assert!(present.into_iter().all(|seen| seen));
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

/// Convert a Java registry index (without the holder offset) to a stable sound.
/// The extra 26.4 events have names but no equivalent in the plugin enum.
#[must_use]
pub fn sound_from_java_id(id: u16, version: JavaMinecraftVersion) -> Option<u16> {
    if !version.uses_26_4_layout() {
        return (usize::from(id) < java_ids::SOUND_EVENT.len()).then_some(id);
    }
    java_ids::SOUND_EVENT_FROM_WIRE
        .get(usize::from(id))
        .copied()
        .filter(|&local| local != u16::MAX)
}

#[must_use]
pub fn extra_sound_name(id: u16, version: JavaMinecraftVersion) -> Option<&'static str> {
    if !version.uses_26_4_layout() {
        return None;
    }
    let index = java_ids::EXTRA_SOUNDS
        .binary_search_by_key(&id, |&(wire, _)| wire)
        .ok()?;
    Some(java_ids::EXTRA_SOUNDS[index].1)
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

#[cfg(all(test, feature = "sound"))]
mod sound_tests {
    use super::{JavaMinecraftVersion, extra_sound_name, sound, sound_from_java_id};
    use crate::sound::Sound;

    #[test]
    fn every_java_sound_resolves_to_one_stable_id_or_one_inline_name() {
        let old = JavaMinecraftVersion::V_26_3;
        for local in 0..Sound::NAMES.len() as u16 {
            assert_eq!(sound_from_java_id(local, old), Some(local));
            assert_eq!(extra_sound_name(local, old), None);
        }
        assert_eq!(sound_from_java_id(Sound::NAMES.len() as u16, old), None);
        for version in [JavaMinecraftVersion::V_26_4, JavaMinecraftVersion::V_26_4_1] {
            let mut names = std::collections::HashSet::new();
            for wire in 0..2049 {
                let local = sound_from_java_id(wire, version);
                let name = extra_sound_name(wire, version);
                assert_ne!(local.is_some(), name.is_some(), "Java sound {wire}");
                if let Some(id) = local {
                    assert_eq!(sound(id, version), Some(wire));
                } else if let Some(name) = name {
                    assert!(names.insert(name));
                    assert!(!Sound::NAMES.contains(&name.trim_start_matches("minecraft:")));
                }
            }
            assert_eq!(names.len(), 59);
            assert_eq!(
                extra_sound_name(1404, version),
                Some("minecraft:entity.frostbite.ambient")
            );
            assert_eq!(
                sound_from_java_id(450, version),
                Some(Sound::EntityExperienceOrbPickup as u16)
            );
            for bad in [2049, u16::MAX] {
                assert_eq!(sound_from_java_id(bad, version), None);
                assert_eq!(extra_sound_name(bad, version), None);
            }
        }
    }
}

#[cfg(all(test, feature = "entity_type"))]
#[test]
fn entity_sets_use_the_client_registry_and_reject_legacy_proxies_as_ids() {
    use JavaMinecraftVersion::{V_26_3, V_26_4, V_26_4_1};
    for (version, count) in [(V_26_3, 161), (V_26_4, 163), (V_26_4_1, 163)] {
        for wire in 0..count {
            assert_eq!(
                entity_type_from_java_id(wire, version).map(|id| entity_type(id, version)),
                Some(wire)
            );
        }
        for bad in [count, u16::MAX] {
            assert_eq!(entity_type_from_java_id(bad, version), None);
        }
    }
    assert_eq!(entity_type_from_java_id(68, V_26_4_1), Some(67));
    assert_eq!(entity_type_from_java_id(103, V_26_4_1), Some(101));
    assert_eq!(entity_type_from_java_id(161, V_26_4_1), Some(159));
}

#[cfg(all(test, feature = "block"))]
mod tests {
    use super::{JavaMinecraftVersion, block};
    use crate::{Block, BlockState};

    #[test]
    fn block_sets_share_terrain_fallbacks_and_only_accept_real_wire_ids() {
        use super::block_from_java_id;
        use JavaMinecraftVersion::{V_26_3, V_26_4, V_26_4_1};

        for (version, count) in [(V_26_3, 1286), (V_26_4, 1311), (V_26_4_1, 1311)] {
            for wire in 0..count {
                assert_eq!(
                    block_from_java_id(wire, version).map(|id| block(id, version)),
                    Some(wire)
                );
            }
            for bad in [count, 1311, 1312, u16::MAX] {
                assert_eq!(block_from_java_id(bad, version), None);
            }
        }
        for local in 1286..1311 {
            assert!(block(local, V_26_3) < 1286);
        }
        assert_eq!(block_from_java_id(336, V_26_4_1), Some(332));
        assert_eq!(block_from_java_id(1099, V_26_4), Some(1088));
    }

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
