//! Network IDs only. Saves, Bedrock conversions and plugins use the stable server registries.
use crate::java_ids;
use sculith_util::version::JavaMinecraftVersion;

#[cfg(feature = "block")]
impl crate::BlockStateId {
    #[must_use]
    pub const fn java_id(self, version: JavaMinecraftVersion) -> u16 {
        match version {
            JavaMinecraftVersion::V_26_4 => java_ids::BLOCK_STATE[self.as_u16() as usize],
            _ => self.java_26_3_id(),
        }
    }
}

#[cfg(feature = "item")]
impl crate::item::Item {
    #[must_use]
    pub const fn java_id(&self, version: JavaMinecraftVersion) -> u16 {
        match version {
            JavaMinecraftVersion::V_26_4 => java_ids::ITEM[self.id as usize],
            _ => self.java_26_3_id(),
        }
    }

    #[must_use]
    pub fn from_java_id(id: u16, version: JavaMinecraftVersion) -> Option<&'static Self> {
        let local = match version {
            JavaMinecraftVersion::V_26_4 => *java_ids::ITEM_FROM_WIRE.get(usize::from(id))?,
            _ => id,
        };
        let item = Self::from_id(local)?;
        (item.java_id(version) == id).then_some(item)
    }
}

#[cfg(feature = "data_component")]
impl crate::data_component::DataComponent {
    #[must_use]
    pub const fn java_id(self, version: JavaMinecraftVersion) -> u8 {
        match version {
            JavaMinecraftVersion::V_26_4 => {
                java_ids::DATA_COMPONENT_TYPE[self.to_id() as usize] as u8
            }
            _ => self.to_id(),
        }
    }

    #[must_use]
    pub fn from_java_id(id: u8, version: JavaMinecraftVersion) -> Option<Self> {
        let local = if version == JavaMinecraftVersion::V_26_4 {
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
        (JavaMinecraftVersion::V_26_4, _) => java_ids::ENTITY_TYPE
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
    match version {
        JavaMinecraftVersion::V_26_4 => java_ids::BLOCK.get(usize::from(id)).copied().unwrap_or(id),
        _ => id,
    }
}

#[must_use]
pub fn menu(id: i32, version: JavaMinecraftVersion) -> i32 {
    match version {
        JavaMinecraftVersion::V_26_4 => java_ids::MENU
            .get(id as usize)
            .map_or(id, |&value| i32::from(value)),
        _ => id,
    }
}

#[must_use]
pub fn particle(id: i32, version: JavaMinecraftVersion) -> i32 {
    match version {
        JavaMinecraftVersion::V_26_4 => java_ids::PARTICLE_TYPE
            .get(id as usize)
            .map_or(id, |&value| i32::from(value)),
        _ => id,
    }
}

#[must_use]
pub fn sound(id: u16, version: JavaMinecraftVersion) -> Option<u16> {
    match version {
        JavaMinecraftVersion::V_26_4 => java_ids::SOUND_EVENT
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
    if version != JavaMinecraftVersion::V_26_4 {
        return id;
    }
    let table: &[u16] = match key {
        RegistryKey::Item => &java_ids::ITEM,
        RegistryKey::Block => &java_ids::BLOCK,
        RegistryKey::EntityType => &java_ids::ENTITY_TYPE,
        RegistryKey::Fluid => &java_ids::FLUID,
        _ => return id,
    };
    table.get(usize::from(id)).copied().unwrap_or(id)
}
