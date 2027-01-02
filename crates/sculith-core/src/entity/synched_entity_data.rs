use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use bytes::BufMut;
use sculith_data::meta_data_type::MetaDataType;
use sculith_data::packet::CURRENT_MC_VERSION;
use sculith_data::tracked_data::{TrackedData, TrackedId, living_entity};
use sculith_protocol::java::client::play::{CSetEntityMetadata, Metadata, MetadataSerializer};
use sculith_protocol::ser::WritingError;
use sculith_protocol::{ClientPacket, MultiVersionJavaPacket};
use sculith_util::version::JavaMinecraftVersion;

/// A single tracker publication can go to both Java layouts. The packet ID alone
/// cannot translate registry references already serialized inside metadata (e.g. slots).
pub(crate) struct PublishedMetadata {
    current: CSetEntityMetadata,
    previous: PreviousMetadata,
}

enum PreviousMetadata {
    Same,
    Different(CSetEntityMetadata),
    Absent,
}

impl PublishedMetadata {
    pub(crate) fn encode(
        id: i32,
        encode: impl Fn(JavaMinecraftVersion) -> Option<Box<[u8]>>,
    ) -> Option<Self> {
        let current = encode(CURRENT_MC_VERSION)?;
        // A publication can contain just one field introduced in 26.4.
        // Never treat a missing 26.3 payload as "reuse the current bytes".
        let previous = match encode(JavaMinecraftVersion::V_26_3) {
            Some(data) if data == current => PreviousMetadata::Same,
            Some(data) => PreviousMetadata::Different(CSetEntityMetadata::new(id.into(), data)),
            None => PreviousMetadata::Absent,
        };
        Some(Self {
            current: CSetEntityMetadata::new(id.into(), current),
            previous,
        })
    }
}

impl MultiVersionJavaPacket for PublishedMetadata {
    fn to_id(version: JavaMinecraftVersion) -> i32 {
        CSetEntityMetadata::to_id(version)
    }
}

impl ClientPacket for PublishedMetadata {
    fn write_packet_data(
        &self,
        write: impl std::io::Write,
        version: &JavaMinecraftVersion,
    ) -> Result<(), WritingError> {
        let packet = if version.uses_26_4_layout() {
            &self.current
        } else {
            match &self.previous {
                PreviousMetadata::Same => &self.current,
                PreviousMetadata::Different(packet) => packet,
                PreviousMetadata::Absent => return Err(WritingError::UnsupportedVersion(*version)),
            }
        };
        packet.write_packet_data(write, version)
    }
}

pub trait ErasedSerializer: Send + Sync {
    fn write(
        &self,
        index: TrackedId,
        r#type: MetaDataType,
        writer: &mut dyn std::io::Write,
        version: &JavaMinecraftVersion,
    ) -> Result<(), WritingError>;

    fn write_canonical(&self, index: TrackedId, r#type: MetaDataType) -> Vec<u8>;
}

struct SerializerHolder<T> {
    value: T,
}

impl<T: MetadataSerializer + Clone + Send + Sync + 'static> ErasedSerializer
    for SerializerHolder<T>
{
    fn write(
        &self,
        index: TrackedId,
        r#type: MetaDataType,
        writer: &mut dyn std::io::Write,
        version: &JavaMinecraftVersion,
    ) -> Result<(), WritingError> {
        let meta = Metadata::new_raw(index, r#type, &self.value);
        meta.write(writer, version)
    }

    fn write_canonical(&self, index: TrackedId, r#type: MetaDataType) -> Vec<u8> {
        let mut buf = Vec::new();
        let meta = Metadata::new_raw(index, r#type, &self.value);
        // Newly introduced fields have no legacy bytes to compare for dirty updates.
        let _ = meta.write(&mut buf, &CURRENT_MC_VERSION);
        buf
    }
}

pub struct DataItem {
    pub tracked: TrackedData,
    pub serializer: Box<dyn ErasedSerializer>,
    pub canonical_bytes: Vec<u8>,
    pub dirty: bool,
    pub is_default: bool,
}

impl DataItem {
    fn new<T: MetadataSerializer + Clone + Send + Sync + 'static>(
        tracked: TrackedData,
        value: T,
        is_default: bool,
    ) -> Self {
        let holder = SerializerHolder { value };
        Self {
            tracked,
            canonical_bytes: holder.write_canonical(tracked.id, tracked.r#type),
            serializer: Box::new(holder),
            dirty: !is_default,
            is_default,
        }
    }
}

pub struct SynchedEntityData {
    items: Mutex<HashMap<TrackedData, DataItem>>,
    is_dirty: AtomicBool,
}

/// The ordinary setter must preserve dirty values on live entities. A uniquely
/// owned command arrow can write its entire initial snapshot before publication.
pub(super) enum TrackerInit<'a> {
    Shared(&'a super::Entity),
    Unpublished(&'a mut HashMap<TrackedData, DataItem>),
}

impl<'a> TrackerInit<'a> {
    pub(super) fn unpublished_arrow(
        data: &'a mut SynchedEntityData,
        spectral: bool,
    ) -> Option<Self> {
        use sculith_data::tracked_data::entity::{
            DATA_AIR_SUPPLY_ID, DATA_NO_GRAVITY, DATA_SILENT,
        };

        let items = data.items.get_mut().ok()?;
        // Summon may seed these base values even for just Tags and NoGravity.
        // Keep existing projectile fields and other metadata on the normal path.
        if items.len() > 3
            || items
                .keys()
                .any(|key| !matches!(*key, DATA_AIR_SUPPLY_ID | DATA_NO_GRAVITY | DATA_SILENT))
        {
            return None;
        }
        items.reserve(if spectral { 3 } else { 4 });
        for item in items.values_mut() {
            item.dirty = false;
        }
        *data.is_dirty.get_mut() = false;
        Some(Self::Unpublished(items))
    }

    pub(super) fn set<T: MetadataSerializer + Clone + Send + Sync + 'static>(
        &mut self,
        tracked: TrackedData,
        value: T,
    ) {
        match self {
            Self::Shared(entity) => {
                entity.set_synced_data(tracked, value);
            }
            Self::Unpublished(items) => {
                // Non-default even for zeroes. Later viewers still need this frame.
                let mut item = DataItem::new(tracked, value, false);
                item.dirty = false;
                items.insert(tracked, item);
            }
        }
    }
}

impl Default for SynchedEntityData {
    fn default() -> Self {
        Self::new()
    }
}

impl SynchedEntityData {
    /// An empty tracker; values are added by [`Self::define`] and [`Self::set`].
    #[must_use]
    pub fn new() -> Self {
        Self {
            items: Mutex::new(HashMap::new()),
            is_dirty: AtomicBool::new(false),
        }
    }

    pub(super) fn arrow_base(air: i32, silent: bool, no_gravity: bool) -> Self {
        use sculith_data::tracked_data::entity::{
            DATA_AIR_SUPPLY_ID, DATA_NO_GRAVITY, DATA_SILENT,
        };
        use sculith_protocol::codec::var_int::VarInt;

        // Three base fields and up to four projectile fields, all unpublished.
        let mut items = HashMap::with_capacity(7);
        let mut initial = TrackerInit::Unpublished(&mut items);
        initial.set(DATA_AIR_SUPPLY_ID, VarInt(air));
        initial.set(DATA_SILENT, silent);
        initial.set(DATA_NO_GRAVITY, no_gravity);
        Self {
            items: Mutex::new(items),
            is_dirty: AtomicBool::new(false),
        }
    }

    /// Registers a tracked value with the default the client already assumes, so it
    /// is only sent once something actually sets it.
    pub fn define<T: MetadataSerializer + Clone + Send + Sync + 'static>(
        &self,
        tracked: TrackedData,
        value: T,
    ) {
        let item = DataItem::new(tracked, value, true);
        let mut items = self
            .items
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        items.insert(tracked, item);
    }

    /// Stores a tracked value and marks it dirty, returning whether it differs from
    /// the value that was already stored.
    pub fn set<T: MetadataSerializer + Clone + Send + Sync + 'static>(
        &self,
        tracked: TrackedData,
        value: T,
    ) -> bool {
        let holder = SerializerHolder { value };
        let new_canonical = holder.write_canonical(tracked.id, tracked.r#type);

        let mut items = self
            .items
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(item) = items.get_mut(&tracked) {
            if item.canonical_bytes == new_canonical {
                return false;
            }
            item.canonical_bytes = new_canonical;
            item.serializer = Box::new(holder);
            item.dirty = true;
            item.is_default = false;
        } else {
            items.insert(
                tracked,
                DataItem {
                    tracked,
                    serializer: Box::new(holder),
                    canonical_bytes: new_canonical,
                    dirty: true,
                    is_default: false,
                },
            );
        }
        self.is_dirty.store(true, Ordering::Release);
        true
    }

    /// Whether any value changed since the last [`Self::clear_dirty`].
    #[must_use]
    pub fn is_dirty(&self) -> bool {
        self.is_dirty.load(Ordering::Acquire)
    }

    /// Serializes the values that changed since the last [`Self::clear_dirty`], or
    /// `None` when nothing changed.
    pub fn pack_dirty_for_version(&self, version: &JavaMinecraftVersion) -> Option<Box<[u8]>> {
        if !self.is_dirty.load(Ordering::Acquire) {
            return None;
        }

        let items = self
            .items
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Self::pack_values(items.values().filter(|item| item.dirty), *version)
    }

    /// Takes one publication batch and records whether it contains the watched value.
    pub(super) fn take_dirty(
        &self,
        id: i32,
        watched: TrackedData,
    ) -> (Option<PublishedMetadata>, bool) {
        let mut items = self
            .items
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let watched_dirty = items.get(&watched).is_some_and(|item| item.dirty);
        let bytes = PublishedMetadata::encode(id, |version| {
            Self::pack_values(items.values().filter(|item| item.dirty), version)
        });
        self.clear_items(&mut items);
        (bytes, watched_dirty)
    }

    /// Commits the changed effect and health fields after the sender accepts the batch.
    /// Fields whose publication failed stay dirty for the ordinary tracker pass.
    pub(super) fn try_publish_effect_data<T: MetadataSerializer + Clone + Send + Sync + 'static>(
        &self,
        particles: Option<(T, Option<bool>)>,
        health: Option<f32>,
        publish: impl FnOnce(Option<Box<[u8]>>) -> Option<bool>,
    ) -> bool {
        let (particles, ambient) = particles.map_or((None, None), |(particles, ambient)| {
            (
                Some(DataItem::new(
                    living_entity::EFFECT_PARTICLES,
                    particles,
                    false,
                )),
                ambient,
            )
        });
        self.try_publish_items(
            [
                particles,
                ambient.map(|ambient| {
                    DataItem::new(living_entity::EFFECT_AMBIENCE_ID, ambient, false)
                }),
                health.map(|health| DataItem::new(living_entity::DATA_HEALTH_ID, health, false)),
            ]
            .into_iter()
            .flatten(),
            publish,
        )
    }

    pub(super) fn try_publish_value<T: MetadataSerializer + Clone + Send + Sync + 'static>(
        &self,
        tracked: TrackedData,
        value: T,
        publish: impl FnOnce(Option<Box<[u8]>>) -> Option<bool>,
    ) -> bool {
        self.try_publish_items([DataItem::new(tracked, value, false)], publish)
    }

    fn try_publish_items(
        &self,
        changes: impl IntoIterator<Item = DataItem>,
        publish: impl FnOnce(Option<Box<[u8]>>) -> Option<bool>,
    ) -> bool {
        let Ok(mut items) = self.items.try_lock() else {
            return false;
        };
        let changes: Vec<_> = changes
            .into_iter()
            .filter(|change| {
                items.get(&change.tracked).is_none_or(|current| {
                    current.dirty || current.canonical_bytes != change.canonical_bytes
                })
            })
            .collect();
        let bytes = Self::pack_values(changes.iter(), CURRENT_MC_VERSION);
        let Some(delivered) = publish(bytes) else {
            return false;
        };
        for mut change in changes {
            change.dirty = !delivered;
            items.insert(change.tracked, change);
        }
        self.is_dirty
            .store(items.values().any(|item| item.dirty), Ordering::Release);
        true
    }

    fn pack_values<'a>(
        items: impl Iterator<Item = &'a DataItem>,
        version: JavaMinecraftVersion,
    ) -> Option<Box<[u8]>> {
        let mut buf = Vec::new();
        let mut has_any = false;

        for item in items {
            let before_len = buf.len();
            if item
                .serializer
                .write(item.tracked.id, item.tracked.r#type, &mut buf, &version)
                .is_ok()
                && buf.len() > before_len
            {
                has_any = true;
            }
        }

        if !has_any {
            return None;
        }

        buf.put_u8(255);
        Some(buf.into_boxed_slice())
    }

    /// Marks every value as sent.
    pub fn clear_dirty(&self) {
        let mut items = self
            .items
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.clear_items(&mut items);
    }

    fn clear_items(&self, items: &mut HashMap<TrackedData, DataItem>) {
        for item in items.values_mut() {
            item.dirty = false;
        }
        self.is_dirty.store(false, Ordering::Release);
    }

    /// Serializes every value that differs from the default the client assumes, or
    /// `None` when they are all still at their default.
    pub fn get_non_default_values_for_version(
        &self,
        version: &JavaMinecraftVersion,
    ) -> Option<Box<[u8]>> {
        let items = self
            .items
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Self::pack_values(items.values().filter(|item| !item.is_default), *version)
    }
}

#[cfg(test)]
mod test {
    use sculith_data::tracked_data::player::PLAYER_MODE_CUSTOMISATION;
    use sculith_protocol::codec::var_int::VarInt;

    use super::*;

    #[test]
    fn zombie_villager_fields_follow_the_viewers_zombie_layout()
    -> Result<(), Box<dyn std::error::Error>> {
        use super::super::passive::villager::VillagerData;
        use JavaMinecraftVersion::{V_26_3, V_26_4, V_26_4_1};
        use sculith_data::tracked_data::zombie_villager::{
            DATA_CONVERTING_ID, DATA_VILLAGER_DATA, DATA_VILLAGER_DATA_FINALIZED,
        };

        let check = |data: &SynchedEntityData,
                     field: TrackedData,
                     legacy: &[u8],
                     current: &[u8]|
         -> Result<(), Box<dyn std::error::Error>> {
            let (published, touched) = data.take_dirty(42, field);
            assert!(touched);
            let published = published.ok_or("missing zombie villager update")?;
            for (version, expected) in [(V_26_3, legacy), (V_26_4, current), (V_26_4_1, current)] {
                let mut dirty = Vec::new();
                published.write_packet_data(&mut dirty, &version)?;
                assert_eq!(dirty.first(), Some(&42));
                assert_eq!(dirty.get(1..), Some(expected));
                assert_eq!(
                    data.get_non_default_values_for_version(&version).as_deref(),
                    Some(expected)
                );
            }
            Ok(())
        };

        let curing = SynchedEntityData::new();
        assert!(curing.set(DATA_CONVERTING_ID, true));
        check(
            &curing,
            DATA_CONVERTING_ID,
            &[19, 8, 1, 255],
            &[20, 8, 1, 255],
        )?;

        let profession = SynchedEntityData::new();
        assert!(profession.set(
            DATA_VILLAGER_DATA,
            VillagerData {
                r#type: VarInt(1),
                profession: VarInt(3),
                level: VarInt(2),
            }
        ));
        check(
            &profession,
            DATA_VILLAGER_DATA,
            &[20, 18, 1, 3, 2, 255],
            &[21, 18, 1, 3, 2, 255],
        )?;

        let finalized = SynchedEntityData::new();
        assert!(finalized.set(DATA_VILLAGER_DATA_FINALIZED, true));
        check(
            &finalized,
            DATA_VILLAGER_DATA_FINALIZED,
            &[21, 8, 1, 255],
            &[22, 8, 1, 255],
        )
    }

    #[test]
    fn published_frame_item_uses_the_viewers_registry() -> Result<(), Box<dyn std::error::Error>> {
        use JavaMinecraftVersion::{V_26_3, V_26_4, V_26_4_1};
        use sculith_data::{item::Item, item_stack::ItemStack, tracked_data::item_frame::ITEM};
        use sculith_protocol::codec::item_stack_seralizer::ItemStackSerializer;

        let data = SynchedEntityData::new();
        let stack = ItemStackSerializer::from(ItemStack::new(1, &Item::ICE_BALL));
        assert!(data.set(ITEM, stack));
        let (published, dirty) = data.take_dirty(42, ITEM);
        assert!(dirty);
        let published = published.ok_or("missing dirty frame item")?;
        let encode = |version: JavaMinecraftVersion| -> Result<_, Box<dyn std::error::Error>> {
            let mut packet = Vec::new();
            published.write_packet_data(&mut packet, &version)?;
            let direct = data
                .get_non_default_values_for_version(&version)
                .ok_or("missing frame metadata")?;
            assert_eq!(packet.first(), Some(&42));
            assert_eq!(packet.get(1..), Some(direct.as_ref()));
            Ok(packet)
        };
        let current = encode(V_26_4)?;
        assert_eq!(current, encode(V_26_4_1)?);
        assert_ne!(current, encode(V_26_3)?);
        Ok(())
    }

    #[test]
    fn regional_effect_publication_preserves_other_dirty_fields() {
        let data = SynchedEntityData::new();
        let particles = living_entity::EFFECT_PARTICLES;
        let ambient = living_entity::EFFECT_AMBIENCE_ID;
        data.set(PLAYER_MODE_CUSTOMISATION, 0x7fu8);
        data.set(particles, VarInt(0));
        data.set(ambient, false);
        let before = data.pack_dirty_for_version(&CURRENT_MC_VERSION);

        assert!(!data.try_publish_effect_data(Some((VarInt(0), Some(true))), Some(7.0), |_| None));
        assert_eq!(data.pack_dirty_for_version(&CURRENT_MC_VERSION), before);

        let mut expected = DataItem::new(particles, VarInt(0), false).canonical_bytes;
        expected.extend(DataItem::new(ambient, true, false).canonical_bytes);
        let health = living_entity::DATA_HEALTH_ID;
        expected.extend(DataItem::new(health, 7.0f32, false).canonical_bytes);
        expected.push(255);
        assert!(
            data.try_publish_effect_data(Some((VarInt(0), Some(true))), Some(7.0), |bytes| {
                assert_eq!(bytes.as_deref(), Some(expected.as_slice()));
                Some(true)
            })
        );
        let items = data.items.lock().unwrap();
        assert!(items[&PLAYER_MODE_CUSTOMISATION].dirty);
        assert!(!items[&particles].dirty && !items[&ambient].dirty && !items[&health].dirty);
        drop(items);

        assert!(
            data.try_publish_effect_data(Some((VarInt(0), Some(false))), Some(8.0), |_| Some(
                false
            ))
        );
        let items = data.items.lock().unwrap();
        assert!(items[&PLAYER_MODE_CUSTOMISATION].dirty && items[&ambient].dirty);
        assert!(!items[&particles].dirty && items[&health].dirty);
    }

    /// Core serializes current metadata IDs for every client. The protocol translator
    /// maps them for older clients.
    #[test]
    fn a_set_value_is_serialized_for_every_version() {
        let data = SynchedEntityData::new();
        data.define(PLAYER_MODE_CUSTOMISATION, 0u8);
        assert!(data.set(PLAYER_MODE_CUSTOMISATION, 0x7Fu8));

        let current = data.get_non_default_values_for_version(&JavaMinecraftVersion::V_26_3);
        let legacy = data.get_non_default_values_for_version(&JavaMinecraftVersion::V_1_20_5);
        assert!(current.is_some());
        assert_eq!(current, legacy);
        assert_eq!(
            data.pack_dirty_for_version(&JavaMinecraftVersion::V_1_20_5),
            current
        );
    }

    /// A value still at the default the client assumes is not sent.
    #[test]
    fn default_values_are_not_serialized() {
        let data = SynchedEntityData::new();
        data.define(PLAYER_MODE_CUSTOMISATION, 0u8);

        assert!(
            data.get_non_default_values_for_version(&JavaMinecraftVersion::V_26_3)
                .is_none()
        );
    }
}
