use std::any::Any;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};

use rand::RngExt;
use sculith_data::data_component_impl::JukeboxPlayableImpl;
use sculith_data::item_stack::ItemStack;
use sculith_data::jukebox_song::JukeboxSong;
use sculith_nbt::compound::NbtCompound;
use sculith_util::math::position::BlockPos;

use crate::block::blocks::jukebox::JukeboxBlock;
use crate::block::entities::BlockEntity;
use crate::world::World;
use sculith_inventory::{Clearable, Inventory, PropertyDelegate};

mod playlist;

// The cursor must be serialized with the item from the same rotation.
struct RecordSlot {
    item: ItemStack,
    cursor: Option<i32>,
}

/// Matches vanilla's `JukeboxBlockEntity`
pub struct JukeboxBlockEntity {
    position: BlockPos,
    world: OnceLock<Weak<World>>,
    record_stack: Mutex<RecordSlot>,
    /// Ticks since the current song started playing
    ticks_since_song_started: AtomicU64,
    /// Length of the current song in ticks (0 if not playing)
    song_length_ticks: AtomicU64,
    dirty: AtomicBool,
    comparator_dirty: AtomicBool,
}

const RECORD_ITEM_NBT_KEY: &str = "RecordItem";
const PLAYLIST_POSITION_NBT_KEY: &str = "playlist_position";
const TICKS_SINCE_SONG_STARTED_NBT_KEY: &str = "ticks_since_song_started";

impl BlockEntity for JukeboxBlockEntity {
    fn resource_location(&self) -> &'static str {
        Self::ID
    }

    fn get_position(&self) -> BlockPos {
        self.position
    }

    fn from_nbt(nbt: &NbtCompound, position: BlockPos) -> Self
    where
        Self: Sized,
    {
        let record_stack = nbt
            .get_compound(RECORD_ITEM_NBT_KEY)
            .and_then(ItemStack::read_item_stack)
            .unwrap_or_else(|| ItemStack::EMPTY.clone());

        let (ticks_since_song_started, song_length_ticks) = if let Some(raw_ticks) =
            nbt.get_long(TICKS_SINCE_SONG_STARTED_NBT_KEY)
            && raw_ticks >= 0
            && let Some(song) = record_stack
                .get_data_component::<JukeboxPlayableImpl>()
                .and_then(|p| p.song.rsplit(':').next())
                .and_then(JukeboxSong::from_name)
        {
            let ticks = raw_ticks as u64;
            let end_ticks = song.length_in_ticks() + Self::SONG_END_PADDING_TICKS;
            if ticks < end_ticks {
                (ticks, end_ticks)
            } else {
                (0, 0)
            }
        } else {
            (0, 0)
        };

        Self {
            position,
            world: OnceLock::new(),
            record_stack: Mutex::new(RecordSlot {
                item: record_stack,
                cursor: nbt.get_int(PLAYLIST_POSITION_NBT_KEY),
            }),
            ticks_since_song_started: AtomicU64::new(ticks_since_song_started),
            song_length_ticks: AtomicU64::new(song_length_ticks),
            dirty: AtomicBool::new(false),
            comparator_dirty: AtomicBool::new(false),
        }
    }

    fn write_nbt(&self, nbt: &mut NbtCompound) {
        let record = self
            .record_stack
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(position) = record.cursor {
            nbt.put_int(PLAYLIST_POSITION_NBT_KEY, position);
        }
        if !record.item.is_empty() {
            let mut record_nbt = NbtCompound::new();
            record.item.write_item_stack(&mut record_nbt);
            nbt.put(RECORD_ITEM_NBT_KEY, record_nbt);
        }

        if self.song_length_ticks.load(Ordering::Relaxed) > 0 {
            let ticks = self.ticks_since_song_started.load(Ordering::Relaxed);
            nbt.put_long(TICKS_SINCE_SONG_STARTED_NBT_KEY, ticks as i64);
        }
    }

    fn tick(&self, world: &Arc<World>) {
        self.world.get_or_init(|| Arc::downgrade(world));
        let song_length = self.song_length_ticks.load(Ordering::Relaxed);
        if song_length > 0 {
            let ticks = self.ticks_since_song_started.load(Ordering::Relaxed);
            if ticks >= song_length {
                self.finish_song(true);
            } else {
                if ticks.is_multiple_of(20) {
                    world.emit_game_event(
                        sculith_data::game_event::GameEvent::JukeboxPlay.name(),
                        self.position.to_centered_f64(),
                    );
                    let random_color = rand::rng().random_range(0..4) as f32 / 24.0;
                    world.spawn_particle(
                        sculith_util::math::vector3::Vector3::new(
                            f64::from(self.position.0.x) + 0.5,
                            f64::from(self.position.0.y) + 1.2,
                            f64::from(self.position.0.z) + 0.5,
                        ),
                        sculith_util::math::vector3::Vector3::new(random_color, 0.0, 0.0),
                        1.0,
                        0,
                        sculith_data::particle::Particle::Note,
                    );
                }
                self.ticks_since_song_started
                    .fetch_add(1, Ordering::Relaxed);
            }
        } else if self.advance_playlist(world) {
            world.update_neighbors(&self.position, None);
        }
    }

    fn is_comparator_dirty(&self) -> bool {
        self.comparator_dirty.load(Ordering::Relaxed)
    }

    fn clear_comparator_dirty(&self) {
        self.comparator_dirty.store(false, Ordering::Relaxed);
    }

    fn is_dirty(&self) -> bool {
        self.dirty.load(Ordering::Relaxed)
    }

    fn chunk_data_nbt(&self) -> Option<NbtCompound> {
        let mut nbt = NbtCompound::new();
        // update_block_entity also persists this payload. Preserve the cursor
        // and omit the timer for a stopped record, just like the disk form.
        self.write_nbt(&mut nbt);
        Some(nbt)
    }

    fn bedrock_block_actor_data(
        &self,
        _state_id: sculith_data::BlockStateId,
    ) -> Option<NbtCompound> {
        let record_guard = self.record_stack.lock().ok();
        let record = record_guard.as_ref().map(|slot| &slot.item);
        Some(build_jukebox_actor(
            self.position,
            record,
            self.ticks_since_song_started.load(Ordering::Relaxed),
        ))
    }

    fn set_world(&self, world: Weak<World>) {
        let _ = self.world.set(world);
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn to_property_delegate(self: Arc<Self>) -> Option<Arc<dyn PropertyDelegate>> {
        Some(self)
    }

    fn get_inventory(self: Arc<Self>) -> Option<Arc<dyn Inventory>> {
        Some(self)
    }

    fn on_block_replaced(self: Arc<Self>, world: &Arc<World>, position: &BlockPos) {
        self.world.get_or_init(|| Arc::downgrade(world));
        let record = self.clear_record();
        if !record.is_empty() {
            let spawn_pos = sculith_util::math::vector3::Vector3::new(
                f64::from(position.0.x) + 0.5 + rand::rng().random_range(-0.35..0.35),
                f64::from(position.0.y) + 1.01,
                f64::from(position.0.z) + 0.5 + rand::rng().random_range(-0.35..0.35),
            );
            let entity = crate::entity::Entity::new(
                world.clone(),
                spawn_pos,
                &sculith_data::entity::EntityType::ITEM,
            );
            let item_entity = Arc::new(crate::entity::item::ItemEntity::new(entity, record));
            world.spawn_entity(item_entity);
        }
    }
}

impl JukeboxBlockEntity {
    pub const ID: &'static str = "minecraft:jukebox";
    pub const SONG_END_PADDING_TICKS: u64 = 20;

    #[must_use]
    pub fn new(position: BlockPos) -> Self {
        Self {
            position,
            world: OnceLock::new(),
            record_stack: Mutex::new(RecordSlot {
                item: ItemStack::EMPTY.clone(),
                cursor: None,
            }),
            ticks_since_song_started: AtomicU64::new(0),
            song_length_ticks: AtomicU64::new(0),
            dirty: AtomicBool::new(false),
            comparator_dirty: AtomicBool::new(false),
        }
    }

    /// Get the current record stack
    pub fn get_record(&self) -> ItemStack {
        self.record_stack
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .item
            .clone()
    }

    // A playlist tick may have filled the slot since the player checked HAS_RECORD.
    // Do not split the held stack until we own the empty slot.
    pub(in crate::block) fn try_insert_record(
        &self,
        song: JukeboxSong,
        take: impl FnOnce() -> ItemStack,
    ) -> bool {
        let Ok(mut slot) = self.record_stack.try_lock() else {
            return false;
        };
        if !slot.item.is_empty() {
            return false;
        }
        slot.item = take();
        self.start_playing(song.length_in_ticks() + Self::SONG_END_PADDING_TICKS);
        true
    }

    /// Set the record stack - matches vanilla's `setStack()`
    /// Note: The caller is responsible for updating block state and playing music
    pub fn set_record(&self, stack: ItemStack) {
        self.record_stack
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .item = stack;
        self.mark_dirty();
    }

    /// Clear the stack and return what was there - used for dropping
    pub fn clear_record(&self) -> ItemStack {
        let taken = {
            let mut slot = self
                .record_stack
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            std::mem::replace(&mut slot.item, ItemStack::EMPTY.clone())
        };
        self.stop_playing();
        taken
    }

    /// Start playing a song with the given length in ticks
    pub fn start_playing(&self, length_in_ticks: u64) {
        self.ticks_since_song_started.store(0, Ordering::Relaxed);
        self.song_length_ticks
            .store(length_in_ticks, Ordering::Relaxed);
        self.mark_dirty();
    }

    /// Stop playing the current song
    pub fn stop_playing(&self) {
        self.finish_song(false);
    }

    fn finish_song(&self, advance: bool) {
        self.ticks_since_song_started.store(0, Ordering::Relaxed);
        let playing = self.song_length_ticks.swap(0, Ordering::Relaxed) != 0;
        if playing && let Some(world) = self.world.get().and_then(Weak::upgrade) {
            world.emit_game_event(
                sculith_data::game_event::GameEvent::JukeboxStopPlay.name(),
                self.position.to_centered_f64(),
            );
            world.sync_world_event(
                sculith_data::world::WorldEvent::SoundStopJukeboxSong,
                self.position,
                0,
            );
            if advance {
                self.advance_playlist(&world);
            }
            world.update_neighbors(&self.position, None);
        }
        self.mark_dirty();
    }

    /// Check if a song is currently playing
    pub fn is_playing(&self) -> bool {
        // The timer can reach its end one tick before the stop event.
        // Keep redstone powered through that boundary, including a rotation.
        self.song_length_ticks.load(Ordering::Relaxed) != 0
    }

    fn mark_dirty(&self) {
        self.dirty.store(true, Ordering::Relaxed);
        self.comparator_dirty.store(true, Ordering::Relaxed);
    }
}

/// Implements single-slot inventory for jukebox (matches vanilla's `SingleStackInventory`)
// The menu reads the last source slot. The client combines it with the chest
// contents to find the next disc, so the server must not advance it here.
impl PropertyDelegate for JukeboxBlockEntity {
    fn get_property(&self, index: i32) -> i32 {
        if index != 0 {
            return 0;
        }
        self.record_stack
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .cursor
            .filter(|slot| (0..27).contains(slot))
            .unwrap_or(-1)
    }

    fn set_property(&self, _index: i32, _value: i32) {}

    fn get_properties_size(&self) -> i32 {
        1
    }
}

impl Inventory for JukeboxBlockEntity {
    fn size(&self) -> usize {
        1
    }

    fn is_empty(&self) -> bool {
        self.record_stack
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .item
            .is_empty()
    }

    fn get_stack(&self, _slot: usize) -> ItemStack {
        self.get_record()
    }

    fn remove_stack(&self, _slot: usize) -> ItemStack {
        let taken = self.clear_record();
        if !taken.is_empty()
            && let Some(world) = self.world.get().and_then(Weak::upgrade)
        {
            let (block, state) = world.get_block_and_state_id(&self.position);
            if block == &sculith_data::Block::JUKEBOX {
                let state_id = JukeboxBlock::with_record(state, false);
                world.set_block_state(
                    &self.position,
                    state_id,
                    sculith_world::world::BlockFlags::NOTIFY_ALL,
                );
                world.emit_game_event(
                    sculith_data::game_event::GameEvent::BlockChange.name(),
                    self.position.to_centered_f64(),
                );
            }
        }
        self.mark_dirty();
        taken
    }

    fn remove_stack_specific(&self, _slot: usize, _amount: u8) -> ItemStack {
        // Jukebox only holds one item, so remove the whole stack
        self.remove_stack(0)
    }

    fn set_stack(&self, _slot: usize, stack: ItemStack) {
        let inserted = !stack.is_empty();
        let playable_song = stack
            .get_data_component::<sculith_data::data_component_impl::JukeboxPlayableImpl>()
            .and_then(|playable| playable.song.rsplit(':').next())
            .and_then(sculith_data::jukebox_song::JukeboxSong::from_name);
        self.record_stack
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .item = stack;
        if let Some(world) = self.world.get().and_then(Weak::upgrade) {
            let (block, state) = world.get_block_and_state_id(&self.position);
            if block == &sculith_data::Block::JUKEBOX {
                let state_id = JukeboxBlock::with_record(state, inserted);
                world.set_block_state(
                    &self.position,
                    state_id,
                    sculith_world::world::BlockFlags::NOTIFY_ALL,
                );
                if !inserted || JukeboxBlock::playlist_container(&world, &self.position).is_none() {
                    world.emit_game_event(
                        sculith_data::game_event::GameEvent::BlockChange.name(),
                        self.position.to_centered_f64(),
                    );
                }
                if inserted && let Some(song) = playable_song {
                    self.start_playing(song.length_in_ticks() + Self::SONG_END_PADDING_TICKS);
                    world.sync_world_event(
                        sculith_data::world::WorldEvent::SoundPlayJukeboxSong,
                        self.position,
                        song.get_id() as i32,
                    );
                    world.update_neighbors(&self.position, None);
                } else {
                    self.stop_playing();
                }
            }
        } else if inserted && let Some(song) = playable_song {
            self.start_playing(song.length_in_ticks() + Self::SONG_END_PADDING_TICKS);
        } else {
            self.stop_playing();
        }
        self.mark_dirty();
    }

    fn get_max_count_per_stack(&self) -> u8 {
        1
    }

    fn is_valid_slot_for(&self, slot: usize, stack: &ItemStack) -> bool {
        slot == 0
            && stack
                .get_data_component::<sculith_data::data_component_impl::JukeboxPlayableImpl>()
                .is_some()
            && self.is_empty()
    }

    fn can_transfer_to(
        &self,
        hopper_inventory: &dyn Inventory,
        _slot: usize,
        _stack: &ItemStack,
    ) -> bool {
        (0..hopper_inventory.size()).any(|i| hopper_inventory.get_stack(i).is_empty())
    }

    fn mark_dirty(&self) {
        self.dirty.store(true, Ordering::Relaxed);
        self.comparator_dirty.store(true, Ordering::Relaxed);
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

impl Clearable for JukeboxBlockEntity {
    fn clear(&self) {
        self.clear_record();
    }
}

/// Builds the Bedrock block-actor NBT for jukeboxes.
#[must_use]
pub fn build_jukebox_actor(
    position: BlockPos,
    record: Option<&ItemStack>,
    ticks_since_song_started: u64,
) -> NbtCompound {
    let mut builder = super::bedrock::BedrockBlockActorBuilder::new("Jukebox", position)
        .put_long("TicksSinceSongStarted", ticks_since_song_started as i64);

    if let Some(record_stack) = record
        && !record_stack.is_empty()
    {
        let mut rec_nbt = NbtCompound::new();
        rec_nbt.put_string(
            "Name",
            super::bedrock::bedrock_item_name(record_stack.item.registry_key),
        );
        rec_nbt.put_byte("Count", 1);
        builder = builder.put_compound("RecordItem", rec_nbt);
    }

    builder.finish()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::entity::{Entity, ai::test_support::world, passive::allay::AllayEntity};
    use sculith_data::{entity::EntityType, item::Item};
    use sculith_util::math::{vector2::Vector2, vector3::Vector3};

    #[test]
    fn jukebox_keeps_optional_playlist_position_on_reload() {
        for position in [None, Some(0), Some(26)] {
            let mut input = NbtCompound::new();
            if let Some(index) = position {
                input.put_int(PLAYLIST_POSITION_NBT_KEY, index);
            }
            let entity = JukeboxBlockEntity::from_nbt(&input, BlockPos::new(0, 64, 0));
            let mut saved = NbtCompound::new();
            entity.write_nbt(&mut saved);
            assert_eq!(saved.get_int(PLAYLIST_POSITION_NBT_KEY), position);
        }
    }

    #[test]
    fn jukebox_actor_builder() {
        let pos = BlockPos::new(8, 64, 8);
        let record = ItemStack::new(1, &Item::MUSIC_DISC_CAT);
        let nbt = build_jukebox_actor(pos, Some(&record), 100);
        assert_eq!(nbt.get_string("id"), Some("Jukebox"));
        assert_eq!(nbt.get_long("TicksSinceSongStarted"), Some(100));
        let rec = nbt.get_compound("RecordItem").expect("RecordItem missing");
        assert_eq!(rec.get_string("Name"), Some("minecraft:music_disc_cat"));
    }

    #[tokio::test]
    async fn removing_the_record_through_inventory_stops_allay_dancing()
    -> Result<(), Box<dyn std::error::Error>> {
        let folder = tempfile::tempdir()?;
        let world = world(&folder);
        world.level.loaded_chunks.insert(
            Vector2::new(0, 0),
            sculith_world::chunk::ChunkData::empty_sync(0, 0),
        );
        let allay = AllayEntity::new(Entity::new(
            world.clone(),
            Vector3::new(1.5, 64.0, 0.5),
            &EntityType::ALLAY,
        ));
        world.add_entity_silent(allay.clone());
        let jukebox = JukeboxBlockEntity::new(BlockPos::new(0, 64, 0));
        jukebox.start_playing(100);
        jukebox.tick(&world);
        assert!(allay.is_dancing());
        jukebox.remove_stack(0);
        assert!(!allay.is_dancing());
        world.level.shutdown().await;
        Ok(())
    }
}
