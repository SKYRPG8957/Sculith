use std::sync::{
    Arc, PoisonError,
    atomic::{AtomicBool, AtomicI32, AtomicI64, AtomicU8, Ordering},
};

use crate::entity::{
    Entity, EntityBase, living::LivingEntity, mob::equipment::is_equippable_in_slot, player::Player,
};
use sculith_data::item_stack::ItemStack;
use sculith_data::{
    Block,
    damage::DamageType,
    data_component_impl::{EquipmentSlot, EquipmentType, EquippableImpl},
    entity::{EntityStatus, EntityType},
    game_event::GameEvent,
    item::Item,
    sound::{Sound, SoundCategory},
    tag::{self, Taggable},
};
use sculith_inventory::player::player_inventory::PlayerInventory;
use sculith_nbt::{compound::NbtCompound, tag::NbtTag};
use sculith_protocol::bedrock::server::actor_event::ActorEventID;
use sculith_util::atomic_cell::AtomicCell;
use sculith_util::math::{
    boundingbox::EntityDimensions, euler_angle::EulerAngle, vector3::Vector3,
};
use sculith_util::{GameMode, Hand};

#[derive(Debug, Clone, Copy)]
pub struct PackedRotation {
    pub head: EulerAngle,
    pub body: EulerAngle,
    pub left_arm: EulerAngle,
    pub right_arm: EulerAngle,
    pub left_leg: EulerAngle,
    pub right_leg: EulerAngle,
}

impl Default for PackedRotation {
    fn default() -> Self {
        Self {
            head: EulerAngle::new(0.0, 0.0, 0.0),
            body: EulerAngle::new(0.0, 0.0, 0.0),
            left_arm: EulerAngle::new(-10.0, 0.0, -10.0),
            right_arm: EulerAngle::new(-15.0, 0.0, 10.0),
            left_leg: EulerAngle::new(-1.0, 0.0, -1.0),
            right_leg: EulerAngle::new(1.0, 0.0, 1.0),
        }
    }
}

impl From<PackedRotation> for NbtTag {
    fn from(val: PackedRotation) -> Self {
        let mut compound = NbtCompound::new();
        compound.put("Head", val.head);
        compound.put("Body", val.body);
        compound.put("LeftArm", val.left_arm);
        compound.put("RightArm", val.right_arm);
        compound.put("LeftLeg", val.left_leg);
        compound.put("RightLeg", val.right_leg);
        Self::Compound(compound)
    }
}

impl From<NbtTag> for PackedRotation {
    #[expect(clippy::unnecessary_fallible_conversions)]
    fn from(tag: NbtTag) -> Self {
        if let NbtTag::Compound(compound) = tag {
            fn get_rotation(
                compound: &NbtCompound,
                key: &'static str,
                default: EulerAngle,
            ) -> EulerAngle {
                compound
                    .get(key)
                    .and_then(|tag| tag.clone().try_into().ok())
                    .unwrap_or(default)
            }

            let default = Self::default();

            Self {
                head: get_rotation(&compound, "Head", default.head),
                body: get_rotation(&compound, "Body", default.body),
                left_arm: get_rotation(&compound, "LeftArm", default.left_arm),
                right_arm: get_rotation(&compound, "RightArm", default.right_arm),
                left_leg: get_rotation(&compound, "LeftLeg", default.left_leg),
                right_leg: get_rotation(&compound, "RightLeg", default.right_leg),
            }
        } else {
            Self::default()
        }
    }
}

pub struct ArmorStandEntity {
    living_entity: LivingEntity,

    armor_stand_flags: AtomicU8,
    breaking: AtomicBool,
    last_hit_time: AtomicI64,
    disabled_slots: AtomicI32,

    rotation: AtomicCell<PackedRotation>,
}

impl ArmorStandEntity {
    pub fn new(entity: Entity) -> Self {
        let living_entity = LivingEntity::new(entity);
        let packed_rotation = PackedRotation::default();

        Self {
            living_entity,
            armor_stand_flags: AtomicU8::new(0),
            breaking: AtomicBool::new(false),
            last_hit_time: AtomicI64::new(0),
            disabled_slots: AtomicI32::new(0),
            rotation: AtomicCell::new(packed_rotation),
        }
    }

    pub fn set_small(&self, small: bool) {
        self.set_bit_field(ArmorStandFlags::Small, small);
    }

    pub fn is_small(&self) -> bool {
        (self.armor_stand_flags.load(Ordering::Relaxed) & ArmorStandFlags::Small as u8) != 0
    }

    pub fn set_show_arms(&self, show_arms: bool) {
        self.set_bit_field(ArmorStandFlags::ShowArms, show_arms);
    }

    pub fn should_show_arms(&self) -> bool {
        (self.armor_stand_flags.load(Ordering::Relaxed) & ArmorStandFlags::ShowArms as u8) != 0
    }

    pub fn set_hide_base_plate(&self, hide_base_plate: bool) {
        self.set_bit_field(ArmorStandFlags::HideBasePlate, hide_base_plate);
    }

    pub fn should_show_base_plate(&self) -> bool {
        (self.armor_stand_flags.load(Ordering::Relaxed) & ArmorStandFlags::HideBasePlate as u8) == 0
    }

    pub fn set_marker(&self, marker: bool) {
        self.set_bit_field(ArmorStandFlags::Marker, marker);
    }

    pub fn is_marker(&self) -> bool {
        (self.armor_stand_flags.load(Ordering::Relaxed) & ArmorStandFlags::Marker as u8) != 0
    }

    fn set_bit_field(&self, bit_field: ArmorStandFlags, set: bool) {
        let current = self.armor_stand_flags.load(Ordering::Relaxed);
        let new_value = if set {
            current | bit_field as u8
        } else {
            current & !(bit_field as u8)
        };
        self.armor_stand_flags.store(new_value, Ordering::Relaxed);
        self.update_dimensions();
    }

    /// Vanilla `ArmorStand.getDefaultDimensions`: a marker has no size, a small stand half.
    fn update_dimensions(&self) {
        let dimensions = if self.is_marker() {
            EntityDimensions::new(0.0, 0.0, 0.0)
        } else if self.is_small() {
            let size = Entity::type_dimensions(&EntityType::ARMOR_STAND).scale(0.5);
            EntityDimensions::new(size.width, size.height, 0.9875)
        } else {
            Entity::type_dimensions(&EntityType::ARMOR_STAND)
        };
        self.living_entity.entity.set_default_dimensions(dimensions);
    }

    pub fn can_use_slot(&self, slot: &EquipmentSlot) -> bool {
        !matches!(slot, EquipmentSlot::Body(_) | EquipmentSlot::Saddle(_))
            && !self.is_slot_disabled(slot)
    }

    pub fn is_slot_disabled(&self, slot: &EquipmentSlot) -> bool {
        let disabled_slots = self.disabled_slots.load(Ordering::Relaxed);
        let slot_bit = 1 << slot.get_offset_entity_slot_id(0);

        (disabled_slots & slot_bit) != 0
            || (slot.slot_type() == EquipmentType::Hand && !self.should_show_arms())
    }

    pub fn set_slot_disabled(&self, slot: &EquipmentSlot, disabled: bool) {
        let slot_bit = 1 << slot.get_offset_entity_slot_id(0);
        let current = self.disabled_slots.load(Ordering::Relaxed);

        let new_val = if disabled {
            current | slot_bit
        } else {
            current & !slot_bit
        };

        self.disabled_slots.store(new_val, Ordering::Relaxed);
    }

    pub fn is_invisible(&self) -> bool {
        self.get_entity().invisible.load(Ordering::Relaxed)
    }

    pub fn pack_rotation(&self) -> PackedRotation {
        self.rotation.load()
    }

    pub fn unpack_rotation(&self, packed: &PackedRotation) {
        self.rotation.store(packed.to_owned());
    }

    fn exchange_armor(
        &self,
        held: &ItemStack,
        mode: GameMode,
        replace_held: impl FnOnce(ItemStack) -> bool,
    ) -> Option<(&'static EquipmentSlot, ItemStack)> {
        let slot = held.get_data_component::<EquippableImpl>()?.slot;
        if held.is_empty()
            || slot.slot_type() != EquipmentType::HumanoidArmor
            || !self.can_use_slot(slot)
            || !is_equippable_in_slot(self.get_entity().entity_type, held, slot)
        {
            return None;
        }

        let mut equipment = self
            .living_entity
            .entity_equipment
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if self.breaking.load(Ordering::Acquire)
            || self.get_entity().is_removed()
            || self.is_marker()
        {
            return None;
        }
        let previous = equipment.get(slot);
        // DisabledSlots has separate groups for swapping occupied slots and filling empty slots.
        let offset = if previous.is_empty() { 16 } else { 8 };
        let disabled = self.disabled_slots.load(Ordering::Relaxed);
        if disabled & (1 << slot.get_offset_entity_slot_id(offset)) != 0
            || (!previous.is_empty()
                && (held.item_count != 1 || previous.are_items_and_components_equal(held)))
        {
            return None;
        }

        let remaining = if previous.is_empty() {
            let mut remaining = held.clone();
            remaining.decrement_unless_creative(mode, 1);
            remaining
        } else {
            previous
        };
        // Commit against the live hand before replacing the pinned stand slot.
        if !replace_held(remaining) {
            return None;
        }
        let equipped = held.copy_with_count(1);
        equipment.put(slot, equipped.clone());
        Some((slot, equipped))
    }

    fn exchange_player_armor(
        &self,
        player: &Player,
        held: &ItemStack,
        hand: Hand,
    ) -> Option<(usize, &'static EquipmentSlot, ItemStack)> {
        let _inventory_edit = player.hold_bedrock_inventory_edit();
        let mode = player.gamemode.load();
        if mode == GameMode::Spectator
            || !Arc::ptr_eq(&self.get_entity().world.load(), &player.world())
            || (player.client.bedrock().is_some() && player.get_entity().is_sneaking())
        {
            return None;
        }

        let inventory = player.inventory();
        let index = match hand {
            Hand::Right => usize::from(inventory.get_selected_slot()),
            Hand::Left => PlayerInventory::OFF_HAND_SLOT,
        };
        let (slot, equipped) = self.exchange_armor(held, mode, |remaining| {
            inventory.replace_slot_if_unchanged(index, held, remaining)
        })?;
        Some((index, slot, equipped))
    }

    fn remove_broken(&self, attacker: Option<&dyn EntityBase>) {
        let entity = self.get_entity();
        entity.remove();
        entity.emit_game_event_from(attacker, GameEvent::EntityDie);
    }

    fn break_and_drop_items(&self) {
        let entity = self.get_entity();
        //let name = entity.custom_name.unwrap_or(entity.get_name());

        //TODO: i am stupid! let armor_stand_item = ItemStack::new_with_component(1, &Item::ARMOR_STAND, vec![(DataComponent::CustomName, self.get_custom_name())]);
        let armor_stand_item = ItemStack::new(1, &Item::ARMOR_STAND);
        entity
            .world
            .load()
            .drop_stack(&entity.block_pos.load(), armor_stand_item);

        self.on_break();
    }

    fn on_break(&self) {
        let entity = self.get_entity();
        let world = entity.world.load();
        world.play_sound(
            Sound::EntityArmorStandBreak,
            SoundCategory::Neutral,
            &entity.pos.load(),
        );

        let equipment = std::mem::take(
            &mut self
                .living_entity
                .entity_equipment
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .equipment,
        );
        let pos = entity.block_pos.load();
        for stack in equipment.into_values().filter(|stack| !stack.is_empty()) {
            world.drop_stack(&pos, stack);
        }
    }

    /// Spawns break particles at the armor stand's position.
    fn spawn_break_particles(entity: &Entity) {
        let world = entity.world.load();
        let pos = entity.pos.load();
        let width = entity.width();
        let height = entity.height();

        // ArmorStand.showBreakingParticles
        world.spawn_block_particle(
            Vector3::new(pos.x, pos.y + f64::from(height) / 1.5, pos.z),
            Vector3::new(width / 4.0, height / 4.0, width / 4.0),
            0.05,
            10,
            Block::OAK_PLANKS.default_state.id.as_u16(),
        );
    }
}

impl EntityBase for ArmorStandEntity {
    fn can_hit(&self) -> bool {
        !self.get_entity().is_removed() && !self.is_marker()
    }

    fn can_be_seen_by_anyone(&self) -> bool {
        !self.is_invisible() && !self.is_marker()
    }

    fn interact_with_hand(
        &self,
        player: &Arc<Player>,
        held: &mut ItemStack,
        hand: Hand,
    ) -> Option<bool> {
        let (index, slot, equipped) = self.exchange_player_armor(player, held, hand)?;
        player.inventory_changed.store(true, Ordering::Relaxed);
        self.living_entity
            .send_equipment_changes(&[(slot.clone(), equipped)]);
        player.sync_hand_slot(index, player.inventory().get_slot(index));
        // Packet observers may have updated or switched the hand during publication.
        *held = player.inventory().get_stack_in_hand(hand);
        Some(true)
    }

    fn write_custom_nbt(&self, nbt: &mut NbtCompound) {
        let disabled_slots = self.disabled_slots.load(Ordering::Relaxed);
        // ...

        nbt.put_bool("Invisible", self.is_invisible());
        nbt.put_bool("Small", self.is_small());
        nbt.put_bool("ShowArms", self.should_show_arms());
        nbt.put_int("DisabledSlots", disabled_slots);
        nbt.put_bool("NoBasePlate", !self.should_show_base_plate());
        if self.is_marker() {
            nbt.put_bool("Marker", true);
        }

        nbt.put("Pose", self.pack_rotation());
    }

    fn read_custom_nbt(&self, nbt: &NbtCompound) {
        let mut flags = 0u8;
        // ...

        if let Some(invisible) = nbt.get_bool("Invisible")
            && invisible
        {
            self.get_entity().set_invisible(invisible);
        }

        if let Some(small) = nbt.get_bool("Small")
            && small
        {
            flags |= ArmorStandFlags::Small as u8;
        }

        if let Some(show_arms) = nbt.get_bool("ShowArms")
            && show_arms
        {
            flags |= ArmorStandFlags::ShowArms as u8;
        }

        if let Some(disabled_slots) = nbt.get_int("DisabledSlots") {
            self.disabled_slots.store(disabled_slots, Ordering::Relaxed);
        }

        if let Some(no_base_plate) = nbt.get_bool("NoBasePlate") {
            if !no_base_plate {
                flags |= ArmorStandFlags::HideBasePlate as u8;
            }
        } else {
            flags |= ArmorStandFlags::HideBasePlate as u8;
        }

        if let Some(marker) = nbt.get_bool("Marker")
            && marker
        {
            flags |= ArmorStandFlags::Marker as u8;
        }

        self.armor_stand_flags.store(flags, Ordering::Relaxed);
        self.update_dimensions();

        if let Some(pose_tag) = nbt.get("Pose") {
            let packed: PackedRotation = pose_tag.clone().into();
            self.unpack_rotation(&packed);
        }
    }

    fn get_entity(&self) -> &Entity {
        &self.living_entity.entity
    }

    fn get_living_entity(&self) -> Option<&LivingEntity> {
        Some(&self.living_entity)
    }

    fn kill(&self, _caller: &dyn EntityBase) {
        if !self.get_entity().is_removed() && !self.breaking.swap(true, Ordering::AcqRel) {
            self.remove_broken(None);
        }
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
        let entity = self.get_entity();
        if entity.is_removed() {
            return false;
        }

        let world = entity.world.load();

        let mob_griefing_gamerule = {
            let game_rules = &world.level_info.load().game_rules;
            game_rules.mob_griefing
        };

        // Vanilla: only mob attackers are stopped by `mobGriefing`.
        if !mob_griefing_gamerule && cause.is_some_and(|cause| cause.get_mob().is_some()) {
            return false;
        }

        let attacker = cause.or(source);
        if damage_type.has_tag(&tag::DamageType::MINECRAFT_BYPASSES_INVULNERABILITY) {
            if !self.breaking.swap(true, Ordering::AcqRel) {
                self.remove_broken(attacker);
            }
            return false;
        }

        if entity.is_invulnerable_to(&damage_type, cause) || self.is_invisible() || self.is_marker()
        {
            return false;
        }

        if damage_type.has_tag(&tag::DamageType::MINECRAFT_IS_EXPLOSION) {
            if self.breaking.swap(true, Ordering::AcqRel) {
                return false;
            }
            self.on_break();
            self.remove_broken(attacker);
            return false;
        }

        // TODO: IGNITES_ARMOR_STANDS (in_fire, campfire) - set on fire
        // TODO: BURNS_ARMOR_STANDS (on_fire) - reduce health

        let can_break = damage_type.has_tag(&tag::DamageType::MINECRAFT_CAN_BREAK_ARMOR_STAND);
        let always_kills =
            damage_type.has_tag(&tag::DamageType::MINECRAFT_ALWAYS_KILLS_ARMOR_STANDS);

        if !can_break && !always_kills {
            return false;
        }

        if let Some(attacker) = attacker
            && let Some(player) = attacker.get_player()
        {
            if !player
                .abilities
                .try_lock()
                .is_ok_and(|a| a.allow_modify_world)
            {
                return false;
            } else if player.is_creative() {
                if self.breaking.swap(true, Ordering::AcqRel) {
                    return false;
                }
                Self::spawn_break_particles(entity);
                self.remove_broken(Some(attacker));
                return true;
            }
        }

        let time = world
            .level_time
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .query_gametime();

        if time - self.last_hit_time.load(Ordering::Relaxed) > 5 && !always_kills {
            world.send_entity_status(entity, EntityStatus::ArmorstandWobble, ActorEventID::None);
            world.play_sound(
                Sound::EntityArmorStandHit,
                SoundCategory::Neutral,
                &entity.block_pos.load().to_f64(),
            );
            self.last_hit_time.store(time, Ordering::Relaxed);
            self.living_entity
                .record_damage_source(damage_type, attacker, world.get_world_age());
            entity.emit_game_event_from(attacker, GameEvent::EntityDamage);
        } else {
            if self.breaking.swap(true, Ordering::AcqRel) {
                return false;
            }
            Self::spawn_break_particles(entity);
            world.play_sound(
                Sound::EntityArmorStandBreak,
                SoundCategory::Neutral,
                &entity.block_pos.load().to_f64(),
            );
            self.break_and_drop_items();
            self.remove_broken(attacker);
        }

        true
    }

    fn get_gravity(&self) -> f64 {
        0.08
    }

    fn cast_any(&self) -> &dyn std::any::Any {
        self
    }
}

pub enum ArmorStandFlags {
    /// Small armor stand Flag
    Small = 1,
    /// Show arms Flag
    ShowArms = 4,
    /// Hide base plate fLag
    HideBasePlate = 8,
    /// Marker Flag
    Marker = 16,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::entity::ai::test_support::world;

    #[tokio::test]
    async fn armor_exchange_consumes_one_stack_and_respects_locked_slots()
    -> Result<(), Box<dyn std::error::Error>> {
        let folder = tempfile::tempdir()?;
        let world = world(&folder);
        let stand = ArmorStandEntity::new(Entity::new(
            world.clone(),
            Vector3::new(0.5, 64.0, 0.5),
            &EntityType::ARMOR_STAND,
        ));
        let exchange = |stack: &mut ItemStack, mode| {
            stand.exchange_armor(&stack.clone(), mode, |remaining| {
                *stack = remaining;
                true
            })
        };
        let chest = EquipmentSlot::CHEST;
        let mut diamond = ItemStack::new(1, &Item::DIAMOND_CHESTPLATE);
        stand
            .disabled_slots
            .store(1 << chest.get_offset_entity_slot_id(16), Ordering::Relaxed);
        assert!(exchange(&mut diamond, GameMode::Survival).is_none());
        assert_eq!(diamond.item_count, 1);

        stand.disabled_slots.store(0, Ordering::Relaxed);
        assert!(
            stand
                .exchange_armor(&diamond, GameMode::Survival, |_| false)
                .is_none()
        );
        let (slot, equipped) = exchange(&mut diamond, GameMode::Survival)
            .ok_or("empty chest slot did not accept armor")?;
        assert!(*slot == chest);
        assert_eq!(equipped.item, &Item::DIAMOND_CHESTPLATE);
        assert!(diamond.is_empty());
        assert!(exchange(&mut diamond, GameMode::Survival).is_none());

        let mut gold = ItemStack::new(1, &Item::GOLDEN_CHESTPLATE);
        stand
            .disabled_slots
            .store(1 << chest.get_offset_entity_slot_id(8), Ordering::Relaxed);
        assert!(exchange(&mut gold, GameMode::Survival).is_none());
        assert_eq!(gold.item, &Item::GOLDEN_CHESTPLATE);

        stand.disabled_slots.store(0, Ordering::Relaxed);
        let (_, equipped) = exchange(&mut gold, GameMode::Survival)
            .ok_or("occupied chest slot did not exchange armor")?;
        assert_eq!(equipped.item, &Item::GOLDEN_CHESTPLATE);
        assert_eq!(gold.item, &Item::DIAMOND_CHESTPLATE);
        assert_eq!(gold.item_count, 1);

        let mut boots = ItemStack::new(1, &Item::IRON_BOOTS);
        assert!(exchange(&mut boots, GameMode::Creative).is_some());
        assert_eq!(boots.item_count, 1);
        stand.breaking.store(true, Ordering::Release);
        assert!(exchange(&mut gold, GameMode::Survival).is_none());
        world.level.shutdown().await;
        Ok(())
    }
}
