use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};

use crate::entity::player::{
    Player,
    maps::{MapImage, map_id},
};
use crate::entity::{Entity, EntityBase, living::LivingEntity};
use sculith_data::BlockDirection;
use sculith_data::damage::DamageType;
use sculith_data::entity::EntityType;
use sculith_data::game_event::GameEvent;
use sculith_data::item::Item;
use sculith_data::item_stack::ItemStack;
use sculith_data::sound::Sound;
use sculith_inventory::player::player_inventory::PlayerInventory;
use sculith_nbt::compound::NbtCompound;
use sculith_protocol::codec::item_stack_seralizer::ItemStackSerializer;
use sculith_protocol::java::client::play::{CSetEntityMetadata, Metadata};
use sculith_util::Hand;
use sculith_util::atomic_cell::AtomicCell;
use sculith_util::math::vector3::Vector3;

mod bedrock;

/// An item frame or glow item frame.
///
/// Holds the displayed item and its rotation so that comparators can read the
/// frame's analog output and so frames from vanilla worlds keep their data
/// across save cycles.
pub struct ItemFrameEntity {
    entity: Entity,
    item_stack: Mutex<ItemStack>,
    /// Rotation of the displayed item, always in `0..8`.
    rotation: AtomicU8,
    /// The direction the frame faces, i.e. the axis pointing away from the
    /// block it hangs on. Stored as the vanilla 3D direction index
    /// (0 = down, 1 = up, 2 = north, 3 = south, 4 = west, 5 = east).
    facing: AtomicU8,
    item_drop_chance: AtomicCell<f32>,
    invisible: AtomicBool,
    fixed: AtomicBool,
}

impl ItemFrameEntity {
    /// Facing used when a frame is created without NBT, matching vanilla.
    const DEFAULT_FACING: BlockDirection = BlockDirection::South;

    pub fn new(entity: Entity) -> Self {
        let facing = Self::DEFAULT_FACING.to_index();
        // The spawn packet reads the direction from the entity data field, so
        // it has to agree with `facing` or the frame spawns facing elsewhere.
        entity.data.store(i32::from(facing), Ordering::Relaxed);
        Self {
            entity,
            item_stack: Mutex::new(ItemStack::EMPTY.clone()),
            rotation: AtomicU8::new(0),
            facing: AtomicU8::new(facing),
            item_drop_chance: AtomicCell::new(1.0),
            invisible: AtomicBool::new(false),
            fixed: AtomicBool::new(false),
        }
    }

    pub const fn is_glow(&self) -> bool {
        self.entity.entity_type.id == EntityType::GLOW_ITEM_FRAME.id
    }

    pub const fn get_add_item_sound(&self) -> Sound {
        if self.is_glow() {
            Sound::EntityGlowItemFrameAddItem
        } else {
            Sound::EntityItemFrameAddItem
        }
    }

    pub const fn get_remove_item_sound(&self) -> Sound {
        if self.is_glow() {
            Sound::EntityGlowItemFrameRemoveItem
        } else {
            Sound::EntityItemFrameRemoveItem
        }
    }

    pub const fn get_rotate_item_sound(&self) -> Sound {
        if self.is_glow() {
            Sound::EntityGlowItemFrameRotateItem
        } else {
            Sound::EntityItemFrameRotateItem
        }
    }

    pub const fn get_break_sound(&self) -> Sound {
        if self.is_glow() {
            Sound::EntityGlowItemFrameBreak
        } else {
            Sound::EntityItemFrameBreak
        }
    }

    pub const fn get_place_sound(&self) -> Sound {
        if self.is_glow() {
            Sound::EntityGlowItemFramePlace
        } else {
            Sound::EntityItemFramePlace
        }
    }

    pub fn get_facing(&self) -> BlockDirection {
        BlockDirection::from_index(self.facing.load(Ordering::Relaxed))
            .unwrap_or(Self::DEFAULT_FACING)
    }

    pub fn set_facing(&self, facing: BlockDirection) {
        let index = facing.to_index();
        self.facing.store(index, Ordering::Relaxed);
        self.entity.data.store(i32::from(index), Ordering::Relaxed);
    }

    pub fn get_item(&self) -> ItemStack {
        self.item_stack
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    pub fn set_item(&self, mut item_stack: ItemStack, update_neighbours: bool) {
        if !item_stack.is_empty() {
            item_stack.item_count = 1;
        }

        let play_sound = !item_stack.is_empty();
        let mapped = map_id(&item_stack).is_some();
        let previous = {
            let mut held = self
                .item_stack
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            std::mem::replace(&mut *held, item_stack)
        };
        self.update_item(
            play_sound,
            update_neighbours,
            mapped || map_id(&previous).is_some(),
        );
    }

    fn map_image(&self) -> Option<MapImage> {
        let stack = self.get_item();
        map_id(&stack)?;
        let server = self.entity.world.load().server.upgrade()?;
        MapImage::for_frame(&server, &stack)
    }

    fn update_item(&self, play_sound: bool, update_neighbours: bool, map_changed: bool) {
        self.entity.set_synced_data(
            sculith_data::tracked_data::item_frame::ITEM,
            ItemStackSerializer::from(self.get_item()),
        );
        if map_changed {
            self.refresh_map();
        }
        self.update_bedrock(if play_sound {
            bedrock::Change::Fill
        } else {
            bedrock::Change::Empty
        });
        if play_sound {
            self.entity.play_sound(self.get_add_item_sound());
        }

        if update_neighbours {
            let world = self.entity.world.load();
            let pos = self.entity.block_pos.load();
            world.update_neighbors(&pos, None);
        }
    }

    pub fn get_rotation(&self) -> u8 {
        self.rotation.load(Ordering::Relaxed) % 8
    }

    pub fn set_rotation(&self, rotation: u8, update_neighbours: bool) {
        let rot = rotation % 8;
        self.rotation.store(rot, Ordering::Relaxed);

        self.entity.set_synced_data(
            sculith_data::tracked_data::item_frame::ROTATION,
            i32::from(rot),
        );
        self.update_bedrock(bedrock::Change::Rotate);

        if update_neighbours {
            let world = self.entity.world.load();
            let pos = self.entity.block_pos.load();
            world.update_neighbors(&pos, None);
        }
    }

    pub fn get_drop_chance(&self) -> f32 {
        self.item_drop_chance.load()
    }

    pub fn set_drop_chance(&self, chance: f32) {
        self.item_drop_chance.store(chance);
    }

    pub fn is_fixed(&self) -> bool {
        self.fixed.load(Ordering::Relaxed)
    }

    pub fn set_fixed(&self, fixed: bool) {
        self.fixed.store(fixed, Ordering::Relaxed);
    }

    pub fn is_invisible(&self) -> bool {
        self.invisible.load(Ordering::Relaxed)
    }

    pub fn set_invisible(&self, invisible: bool) {
        self.invisible.store(invisible, Ordering::Relaxed);
    }

    pub fn get_frame_item_stack(&self) -> ItemStack {
        if self.is_glow() {
            ItemStack::new(1, &Item::GLOW_ITEM_FRAME)
        } else {
            ItemStack::new(1, &Item::ITEM_FRAME)
        }
    }

    pub fn get_frame_item_stack_with_data(&self) -> ItemStack {
        let mut stack = self.get_frame_item_stack();
        if let Some(custom_name) = self.entity.custom_name.load().as_ref().clone() {
            stack.set_custom_name(custom_name.to_pretty_console());
        }
        stack
    }

    pub fn get_pick_result(&self) -> ItemStack {
        let framed_stack = self.get_item();
        if framed_stack.is_empty() {
            self.get_frame_item_stack_with_data()
        } else {
            framed_stack
        }
    }

    /// The comparator signal this frame produces.
    ///
    /// Vanilla: `getItem().isEmpty() ? 0 : getRotation() % 8 + 1`.
    pub fn get_analog_output(&self) -> u8 {
        if self
            .item_stack
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_empty()
        {
            0
        } else {
            self.rotation.load(Ordering::Relaxed) % 8 + 1
        }
    }

    /// Reserve an empty frame and charge exactly one original stack before
    /// any equipment, neighbor or packet callback can re-enter the interaction.
    fn use_frame(&self, player: &Player, held: &mut ItemStack, hand: Option<Hand>) -> bool {
        if self.is_fixed()
            || self.entity.is_removed()
            || (hand.is_some()
                && self
                    .entity
                    .world
                    .load()
                    .item_build_access(player, self.entity.block_pos.load())
                    .is_none())
        {
            return false;
        }
        let mut displayed = self
            .item_stack
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !displayed.is_empty() {
            drop(displayed);
            self.set_rotation(self.get_rotation() + 1, true);
            self.entity.play_sound(self.get_rotate_item_sound());
            return true;
        }
        if held.is_empty() {
            return false;
        }
        let item = held.copy_with_count(1);
        let item_id = item.item.id;
        let changed = if player.is_creative() {
            None
        } else {
            let remaining = if held.item_count == 1 {
                ItemStack::EMPTY.clone()
            } else {
                let mut stack = held.clone();
                stack.decrement(1);
                stack
            };
            let charged = if let Some(hand) = hand {
                let slot = match hand {
                    Hand::Right => usize::from(player.inventory().get_selected_slot()),
                    Hand::Left => PlayerInventory::OFF_HAND_SLOT,
                };
                if !player
                    .inventory()
                    .replace_slot_if_unchanged(slot, held, remaining.clone())
                {
                    return false;
                }
                Some(slot)
            } else {
                None
            };
            *held = remaining;
            charged
        };
        *displayed = item;
        drop(displayed);
        if let Some(slot) = changed {
            player.increment_stat(
                sculith_data::statistic::StatisticCategory::Used,
                i32::from(item_id),
                1,
            );
            player.sync_hand_slot(slot, held.clone());
        }
        self.update_item(true, true, map_id(&self.get_item()).is_some());
        true
    }

    /// The displayed stack stays in its frame during both spawn callbacks.
    /// Nested interactions can win the transfer, but never spawn a second copy.
    fn remove_displayed(&self, creative: bool) -> bool {
        let stack = self.get_item();
        if stack.is_empty() || self.is_fixed() {
            return false;
        }
        let world = self.entity.world.load_full();
        let pos = self.entity.block_pos.load();
        let rotation = self.get_rotation();
        let take = || {
            if self.entity.is_removed()
                || self.is_fixed()
                || self.get_rotation() != rotation
                || self.entity.block_pos.load() != pos
                || !Arc::ptr_eq(&world, &self.entity.world.load())
            {
                return false;
            }
            let mut current = self
                .item_stack
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if current.uid != stack.uid || !current.are_equal(&stack) {
                return false;
            }
            *current = ItemStack::EMPTY.clone();
            true
        };
        let removed = if !creative && rand::random::<f32>() < self.get_drop_chance() {
            world.try_drop_stack(&pos, stack.clone(), take)
        } else {
            take()
        };
        if removed {
            self.update_item(false, true, map_id(&stack).is_some());
        }
        removed
    }

    pub fn drop_item(&self, caused_by: Option<&dyn EntityBase>, with_frame: bool) {
        if self.is_fixed() {
            return;
        }
        let creative = caused_by
            .and_then(EntityBase::get_player)
            .is_some_and(Player::is_creative);
        if !with_frame {
            self.remove_displayed(creative);
            return;
        }
        let item_stack = std::mem::replace(
            &mut *self
                .item_stack
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            ItemStack::EMPTY.clone(),
        );
        if creative {
            return;
        }
        let world = self.entity.world.load();
        let pos = self.entity.block_pos.load();
        world.drop_stack(&pos, self.get_frame_item_stack_with_data());
        if !item_stack.is_empty() && rand::random::<f32>() < self.get_drop_chance() {
            world.drop_stack(&pos, item_stack);
        }
    }
}

impl EntityBase for ItemFrameEntity {
    fn can_hit(&self) -> bool {
        true
    }

    fn write_custom_nbt(&self, nbt: &mut NbtCompound) {
        let item = self
            .item_stack
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !item.is_empty() {
            let mut item_compound = NbtCompound::new();
            item.write_item_stack(&mut item_compound);
            nbt.put_compound("Item", item_compound);
        }
        nbt.put_float("ItemDropChance", self.item_drop_chance.load());
        nbt.put_byte("ItemRotation", self.rotation.load(Ordering::Relaxed) as i8);
        nbt.put_byte("Facing", self.facing.load(Ordering::Relaxed) as i8);
        nbt.put_bool("Invisible", self.invisible.load(Ordering::Relaxed));
        nbt.put_bool("Fixed", self.fixed.load(Ordering::Relaxed));
    }

    fn read_custom_nbt(&self, nbt: &NbtCompound) {
        if let Some(item_compound) = nbt.get_compound("Item")
            && let Some(stack) = ItemStack::read_item_stack(item_compound)
        {
            *self
                .item_stack
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = stack;
        }
        self.rotation.store(
            (nbt.get_byte("ItemRotation").unwrap_or(0) as u8) % 8,
            Ordering::Relaxed,
        );
        let facing = nbt.get_byte("Facing").unwrap_or(0) as u8 % 6;
        self.facing.store(facing, Ordering::Relaxed);
        // The spawn packet's data field carries the frame's direction.
        self.entity.data.store(i32::from(facing), Ordering::Relaxed);
        self.item_drop_chance
            .store(nbt.get_float("ItemDropChance").unwrap_or(1.0));
        self.invisible.store(
            nbt.get_bool("Invisible").unwrap_or(false),
            Ordering::Relaxed,
        );
        self.fixed
            .store(nbt.get_bool("Fixed").unwrap_or(false), Ordering::Relaxed);
    }

    fn get_entity(&self) -> &Entity {
        &self.entity
    }

    fn get_living_entity(&self) -> Option<&LivingEntity> {
        None
    }

    fn init_data_tracker(&self) {
        let item_serializer = ItemStackSerializer::from(
            self.item_stack
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone(),
        );
        let rotation = self.get_rotation() as i32;

        self.entity.set_synced_data(
            sculith_data::tracked_data::item_frame::ITEM,
            item_serializer,
        );
        self.entity
            .set_synced_data(sculith_data::tracked_data::item_frame::ROTATION, rotation);
    }

    fn send_bedrock_spawn_packet(&self, client: &crate::net::bedrock::BedrockClient) {
        self.project(client);
    }

    fn send_java_spawn_packet(&self, client: &crate::net::java::JavaClient) {
        let spawn_packet = self.entity.create_spawn_packet();
        if let Ok(data) = client.serialize_packet(&spawn_packet) {
            client.try_enqueue_packet(data);
        }

        let ver = client.version.load().native_codec();
        let item_serializer = ItemStackSerializer::from(
            self.item_stack
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone(),
        );
        let rotation = self.get_rotation() as i32;

        let mut data = Vec::new();
        let meta_item = Metadata::new(
            sculith_data::tracked_data::item_frame::ITEM,
            item_serializer,
        );
        let meta_rot = Metadata::new(sculith_data::tracked_data::item_frame::ROTATION, rotation);

        if meta_item.write(&mut data, &ver).is_ok() && meta_rot.write(&mut data, &ver).is_ok() {
            data.push(255);
            let meta_packet = CSetEntityMetadata::new(self.entity.entity_id.into(), data.into());
            if let Ok(meta_data) = client.serialize_packet(&meta_packet) {
                client.try_enqueue_packet(meta_data);
                if let Some(image) = self.map_image() {
                    image.java(client);
                }
            }
        }
    }

    fn interact(&self, player: &Arc<Player>, item_stack: &mut ItemStack) -> bool {
        self.use_frame(player, item_stack, None)
    }

    fn interact_with_hand(
        &self,
        player: &Arc<Player>,
        stack: &mut ItemStack,
        hand: Hand,
    ) -> Option<bool> {
        let used = self.use_frame(player, stack, Some(hand));
        // The general Java and Bedrock handlers write the returned hand back.
        // Preserve edits made by equipment or packet listeners.
        *stack = player.inventory().get_stack_in_hand(hand);
        Some(used)
    }

    fn damage_with_context(
        &self,
        _caller: &dyn EntityBase,
        _amount: f32,
        damage_type: DamageType,
        _position: Option<Vector3<f64>>,
        source: Option<&dyn EntityBase>,
        cause: Option<&dyn EntityBase>,
    ) -> bool {
        if self.entity.is_removed()
            || source
                .and_then(EntityBase::get_player)
                .is_some_and(|player| {
                    self.entity
                        .world
                        .load()
                        .item_build_access(player, self.entity.block_pos.load())
                        .is_none()
                })
        {
            return false;
        }
        let attacker = cause.or(source);
        let fixed = self.is_fixed();
        let is_creative_player = source.is_some_and(|s| {
            s.cast_any()
                .downcast_ref::<Player>()
                .is_some_and(Player::is_creative)
        });
        let bypasses_invuln =
            damage_type == DamageType::OUT_OF_WORLD || damage_type == DamageType::GENERIC_KILL;

        if fixed {
            if !bypasses_invuln && !is_creative_player {
                return false;
            }
            self.drop_item(source, true);
            self.entity.remove();
            self.entity
                .emit_game_event_from(attacker, GameEvent::EntityDie);
            return true;
        }

        let has_item = !self.get_item().is_empty();
        let is_explosion =
            damage_type == DamageType::EXPLOSION || damage_type == DamageType::PLAYER_EXPLOSION;

        if !is_explosion && has_item {
            if !self.remove_displayed(is_creative_player) {
                return false;
            }
            self.entity.play_sound(self.get_remove_item_sound());
            self.entity
                .emit_game_event_from(attacker, GameEvent::BlockChange);
        } else {
            self.drop_item(source, true);
            self.entity.play_sound(self.get_break_sound());
            self.entity.remove();
            self.entity
                .emit_game_event_from(attacker, GameEvent::EntityDie);
        }
        true
    }

    fn cast_any(&self) -> &dyn std::any::Any {
        self
    }
}

#[cfg(test)]
mod tests;
