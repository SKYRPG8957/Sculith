use std::sync::{
    Arc,
    atomic::{AtomicI32, Ordering::Relaxed},
};

use sculith_data::{
    Block,
    data_component_impl::IDSetContent,
    effect::StatusEffect,
    item_stack::ItemStack,
    sound::{Sound, SoundCategory},
    tag::Taggable,
};
use sculith_inventory::{PropertyDelegate, beacon_screen_handler::BeaconScreenHandler};
use sculith_nbt::compound::NbtCompound;
use sculith_util::math::{boundingbox::BoundingBox, position::BlockPos};
use sculith_util::text::TextComponent;
use sculith_world::chunk::ChunkHeightmapType;

use crate::{block::entities::BlockEntity, entity::player::Player, world::World};

pub struct BeaconBlockEntity {
    pub position: BlockPos,
    // Store registry IDs on both editions. Speed is zero, so only -1 means absent.
    pub primary_effect: AtomicI32,
    pub secondary_effect: AtomicI32,
    pub levels: AtomicI32,
    pub metadata: super::ContainerMetadata,
}

impl BeaconBlockEntity {
    pub const ID: &'static str = "minecraft:beacon";

    #[must_use]
    pub fn new(position: BlockPos) -> Self {
        Self {
            position,
            primary_effect: AtomicI32::new(-1),
            secondary_effect: AtomicI32::new(-1),
            levels: AtomicI32::new(0),
            metadata: super::ContainerMetadata::default(),
        }
    }

    #[must_use]
    pub const fn is_valid_primary_effect(id: i32, levels: i32) -> bool {
        (levels >= 1
            && (id == StatusEffect::SPEED.id as i32 || id == StatusEffect::HASTE.id as i32))
            || (levels >= 2
                && (id == StatusEffect::RESISTANCE.id as i32
                    || id == StatusEffect::JUMP_BOOST.id as i32))
            || (levels >= 3 && id == StatusEffect::STRENGTH.id as i32)
    }

    #[must_use]
    pub fn validate_effects(primary: Option<i32>, secondary: Option<i32>, levels: i32) -> bool {
        let regeneration = i32::from(StatusEffect::REGENERATION.id);
        primary.is_some_and(|id| {
            Self::is_valid_primary_effect(id, levels)
                && secondary
                    .is_none_or(|other| levels == 4 && (other == id || other == regeneration))
        })
    }

    pub(crate) fn open_beacon(
        player: &Player,
        menu: &BeaconScreenHandler,
    ) -> Option<Arc<dyn BlockEntity>> {
        let pos = player.open_container_pos.load()?;
        if !player.can_interact_with_block_at(&pos, 4.0) {
            return None;
        }
        let entity = player.world().get_block_entity(&pos)?;
        let delegate = entity.clone().to_property_delegate()?;
        // Replacing the beacon at the same coordinates invalidates the old menu.
        Arc::ptr_eq(&menu.beacon, &delegate).then_some(entity)
    }

    pub(crate) fn confirm_effects(
        player: &Arc<Player>,
        menu: &BeaconScreenHandler,
        primary: Option<i32>,
        secondary: Option<i32>,
    ) -> bool {
        let Some(entity) = Self::open_beacon(player, menu) else {
            return false;
        };
        let Some(beacon) = entity.as_any().downcast_ref::<Self>() else {
            return false;
        };
        let world = player.world();
        if player.is_spectator() {
            return false;
        }
        let (levels, clear) = beacon.refresh_levels(&world);
        if !Self::validate_effects(primary, secondary, levels) {
            return false;
        }
        let transfer = if player.beacon_payment_was_saved(menu) {
            let Some(server) = world.server.upgrade() else {
                return false;
            };
            let Ok(transfer) = server.prepare_saved_beacon_payment(player, entity.clone()) else {
                return false;
            };
            transfer
        } else {
            None
        };
        if !menu.consume_payment() {
            return false;
        }
        beacon.primary_effect.store(primary.unwrap_or(-1), Relaxed);
        beacon
            .secondary_effect
            .store(secondary.unwrap_or(-1), Relaxed);
        if let Some(transfer) = transfer {
            transfer.record();
        }
        world.update_block_entity(&entity);
        if clear {
            world.play_sound(
                Sound::BlockBeaconPowerSelect,
                SoundCategory::Blocks,
                &beacon.position.to_centered_f64(),
            );
        }
        true
    }

    /// Return the menu tier and whether the beam is clear. While obstructed, the
    /// beacon keeps its last visible tier, including zero before the first scan.
    pub(crate) fn refresh_levels(&self, world: &World) -> (i32, bool) {
        if !self.beam_clear(world) {
            return (self.levels.load(Relaxed), false);
        }
        let levels = self.update_base(world);
        if self.levels.swap(levels, Relaxed) != levels
            && let Some(entity) = world.get_block_entity(&self.position)
        {
            world.update_block_entity(&entity);
        }
        (levels, true)
    }

    #[must_use]
    pub fn update_base(&self, world: &World) -> i32 {
        let mut levels = 0;
        for layer in 1..=4 {
            if self.position.0.y - layer < world.dimension.min_y {
                break;
            }
            for dx in -layer..=layer {
                for dz in -layer..=layer {
                    let pos = self.position.add(dx, -layer, dz);
                    let block = world.get_block(&pos);
                    if !block.has_tag(&sculith_data::tag::Block::MINECRAFT_BEACON_BASE_BLOCKS) {
                        return levels;
                    }
                }
            }
            levels = layer;
        }
        levels
    }

    fn beam_clear(&self, world: &World) -> bool {
        let pos = self.position.0;
        let top = world.get_heightmap_height(ChunkHeightmapType::WorldSurface, pos.x, pos.z);
        // The Nether roof is the exception to the fully light-blocking rule.
        (pos.y + 1..=top.min(world.get_top_y())).all(|y| {
            let (block, state) = world.get_block_and_state(&BlockPos::new(pos.x, y, pos.z));
            state.opacity < 15 || block == &Block::BEDROCK
        })
    }

    fn effect(id: i32) -> Option<&'static StatusEffect> {
        StatusEffect::from_id(u16::try_from(id).ok()?)
    }

    pub fn apply_effects(&self, world: &World, levels: i32) {
        if levels > 0 && self.beam_clear(world) {
            self.apply_active_effects(world, levels);
        }
    }

    fn apply_active_effects(&self, world: &World, levels: i32) {
        let primary_id = self.primary_effect.load(Relaxed);
        let secondary_id = self.secondary_effect.load(Relaxed);
        // A smaller pyramid reduces range, duration and amplification. Only a
        // new payment checks the selected primary against the current tier.
        if !Self::is_valid_primary_effect(primary_id, 4) {
            return;
        }
        let Some(primary) = Self::effect(primary_id) else {
            return;
        };

        let duration = (9 + levels * 2) * 20;
        let amplifier = u8::from(levels == 4 && primary_id == secondary_id);
        let range = f64::from(levels * 10 + 10);
        let pos = self.position.0.to_f64();
        let bounds = BoundingBox::new_array(
            [pos.x - range, pos.y - range, pos.z - range],
            [
                pos.x + range + 1.0,
                pos.y + range + 1.0 + f64::from(world.dimension.height),
                pos.z + range + 1.0,
            ],
        );

        let players = world.players.load();
        for player in players.iter() {
            if player.is_spectator()
                || !bounds.intersects(&player.living_entity.entity.bounding_box.load())
            {
                continue;
            }

            player.trigger_advancement(
                crate::entity::player::advancement::trigger::AdvancementTrigger::ConstructBeacon {
                    level: levels,
                },
            );
            let apply = |effect_type, amplifier| {
                // A pulse can arrive after a stronger beacon in the same tick,
                // or while a potion is active. Preserve the better effect and
                // its original particle flags regardless of block tick order.
                if player.get_effect(effect_type).is_some_and(|current| {
                    current.duration != 0
                        && (current.amplifier > amplifier
                            || (current.amplifier == amplifier
                                && (current.duration == -1 || current.duration >= duration)))
                }) {
                    return;
                }
                player.add_effect(sculith_data::potion::Effect {
                    effect_type,
                    duration,
                    amplifier,
                    ambient: true,
                    show_particles: true,
                    show_icon: true,
                    blend: false,
                });
            };
            apply(primary, amplifier);
            if levels == 4 && secondary_id == i32::from(StatusEffect::REGENERATION.id) {
                apply(&StatusEffect::REGENERATION, 0);
            }
        }
    }
}

// BeaconMenu uses zero for no selection and registry ID + 1 for a selected effect.
impl PropertyDelegate for BeaconBlockEntity {
    fn get_property(&self, index: i32) -> i32 {
        match index {
            0 => self.levels.load(Relaxed),
            1 => self.primary_effect.load(Relaxed).saturating_add(1),
            2 => self.secondary_effect.load(Relaxed).saturating_add(1),
            _ => 0,
        }
    }

    fn set_property(&self, index: i32, value: i32) {
        match index {
            0 => self.levels.store(value.clamp(0, 4), Relaxed),
            1 => self.primary_effect.store(value.max(0) - 1, Relaxed),
            2 => self.secondary_effect.store(value.max(0) - 1, Relaxed),
            _ => {}
        }
    }

    fn get_properties_size(&self) -> i32 {
        3
    }
}

impl BlockEntity for BeaconBlockEntity {
    fn resource_location(&self) -> &'static str {
        Self::ID
    }

    fn get_position(&self) -> BlockPos {
        self.position
    }

    fn from_nbt(nbt: &NbtCompound, position: BlockPos) -> Self {
        let read_effect = |key: &str| {
            nbt.get_string(key)
                .and_then(|name| {
                    StatusEffect::from_minecraft_name(name)
                        .or_else(|| StatusEffect::from_name(name))
                })
                .or_else(|| Self::effect(nbt.get_int(key)?))
                .map_or(-1, |effect| i32::from(effect.id))
        };
        Self {
            position,
            primary_effect: AtomicI32::new(read_effect("primary_effect")),
            secondary_effect: AtomicI32::new(read_effect("secondary_effect")),
            levels: AtomicI32::new(nbt.get_int("Levels").unwrap_or(0).clamp(0, 4)),
            metadata: super::ContainerMetadata::from_nbt(nbt),
        }
    }

    fn write_nbt(&self, nbt: &mut NbtCompound) {
        for (key, id) in [
            ("primary_effect", &self.primary_effect),
            ("secondary_effect", &self.secondary_effect),
        ] {
            if let Some(effect) = Self::effect(id.load(Relaxed)) {
                nbt.put_string(key, effect.minecraft_name.to_string());
            }
        }
        nbt.put_int("Levels", self.levels.load(Relaxed));
        self.metadata.write_nbt(nbt);
    }

    fn apply_item_components(&self, stack: &ItemStack) {
        self.metadata.apply_item_components(stack);
    }

    fn collect_item_components(&self, stack: &mut ItemStack) {
        self.metadata.collect_name_only(stack);
    }

    fn collect_pick_item_components(&self, stack: &mut ItemStack) {
        self.metadata.collect_item_components(stack);
    }

    fn get_lock(&self) -> Option<sculith_data::data_component_impl::LockImpl> {
        self.metadata.get_lock()
    }

    fn get_custom_name(&self) -> Option<TextComponent> {
        self.metadata.get_custom_name()
    }

    fn tick(&self, world: &Arc<World>) {
        // The daylight cycle may be paused or changed independently of game time.
        if world.get_world_age() % 80 == 0 {
            let (levels, clear) = self.refresh_levels(world);
            if clear && levels > 0 {
                self.apply_active_effects(world, levels);
            }
        }
    }

    fn chunk_data_nbt(&self) -> Option<NbtCompound> {
        let mut nbt = NbtCompound::new();
        self.write_nbt(&mut nbt);
        Some(nbt)
    }

    fn bedrock_block_actor_data(
        &self,
        _state_id: sculith_data::BlockStateId,
    ) -> Option<NbtCompound> {
        let bedrock_id = |id: &AtomicI32| {
            Self::effect(id.load(Relaxed))
                .and_then(StatusEffect::to_bedrock_id)
                .unwrap_or(0)
        };
        let name = self.get_custom_name().map(TextComponent::get_text);
        let mut actor = build_beacon_actor(
            self.position,
            bedrock_id(&self.primary_effect),
            bedrock_id(&self.secondary_effect),
            name.as_deref(),
        );
        actor.put_int("Levels", self.levels.load(Relaxed));
        Some(actor)
    }

    fn to_property_delegate(self: Arc<Self>) -> Option<Arc<dyn PropertyDelegate>> {
        Some(self)
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

/// Builds the Bedrock block-actor NBT for beacons.
#[must_use]
pub fn build_beacon_actor(
    position: BlockPos,
    primary: i32,
    secondary: i32,
    custom_name: Option<&str>,
) -> NbtCompound {
    super::bedrock::BedrockBlockActorBuilder::new("Beacon", position)
        .movable(false)
        .custom_name(custom_name)
        .put_int("primary", primary.max(0))
        .put_int("secondary", secondary.max(0))
        .finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn beacon_pulses_respect_stronger_and_longer_effects_in_either_order()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::net::bedrock::mixed_content_session;
        use sculith_data::potion::Effect;

        let root = tempfile::tempdir()?;
        crate::content::install_for_test(&root)?;
        let (server, world, [bedrock, java], client) = mixed_content_session(&root, "all").await;
        let first = BeaconBlockEntity::new(BlockPos::new(9, 100, 11));
        let second = BeaconBlockEntity::new(BlockPos::new(12, 100, 11));
        let speed = &StatusEffect::SPEED;
        let id = i32::from(speed.id);
        first.primary_effect.store(id, Relaxed);
        second.primary_effect.store(id, Relaxed);
        second.secondary_effect.store(id, Relaxed);

        for weak_first in [true, false] {
            if weak_first {
                first.apply_effects(&world, 1);
            }
            second.apply_effects(&world, 4);
            if !weak_first {
                first.apply_effects(&world, 1);
            }
            for player in [&bedrock, &java] {
                let active = player.get_effect(speed).ok_or("expected Speed II")?;
                assert_eq!((active.amplifier, active.duration), (1, 340));
                assert!(player.living_entity.remove_effect(speed));
            }
        }

        for (amplifier, duration) in [(0, -1), (0, 600), (2, 40), (0, 10)] {
            for player in [&bedrock, &java] {
                player.add_effect(Effect {
                    effect_type: speed,
                    duration,
                    amplifier,
                    ambient: false,
                    show_particles: false,
                    show_icon: false,
                    blend: false,
                });
            }
            first.apply_effects(&world, 1);
            for player in [&bedrock, &java] {
                let active = player.get_effect(speed).ok_or("expected speed")?;
                if duration == 10 {
                    assert_eq!((active.amplifier, active.duration), (0, 220));
                } else {
                    assert_eq!((active.amplifier, active.duration), (amplifier, duration));
                    assert!(!active.ambient);
                    assert!(!active.show_particles);
                }
                assert!(player.living_entity.remove_effect(speed));
            }
        }
        world.players.store(Arc::default());
        java.client.java().ok_or("missing Java client")?.close();
        client.close().await;
        server.shutdown().await;
        Ok(())
    }

    #[test]
    fn beacon_actor_builder() {
        let pos = BlockPos::new(5, 64, 5);
        let nbt = build_beacon_actor(pos, 1, 1, None);
        assert_eq!(nbt.get_string("id"), Some("Beacon"));
        assert_eq!(nbt.get_int("primary"), Some(1));
        assert_eq!(nbt.get_int("secondary"), Some(1));
        assert_eq!(nbt.get_bool("isMovable"), Some(false));
    }
}
