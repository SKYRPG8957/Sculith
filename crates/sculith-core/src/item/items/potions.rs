use rand::{RngExt, rng};
use std::sync::Arc;

use crate::block::registry::BlockActionResult;
use crate::entity::Entity;
use crate::entity::EntityBase;
use crate::entity::player::{ItemUseSnapshot, Player};
use crate::entity::projectile::{
    lingering_potion::LingeringPotionEntity, splash_potion::SplashPotionEntity,
};
use crate::item::{ItemBehaviour, ItemMetadata};
use crate::server::Server;
use sculith_data::data_component_impl::PotionContentsImpl;
use sculith_data::entity::EntityType;
use sculith_data::game_event::GameEvent;
use sculith_data::item::Item;
use sculith_data::item_stack::ItemStack;
use sculith_data::potion::Potion;
use sculith_data::sound::{Sound, SoundCategory};
use sculith_data::statistic::StatisticCategory;
use sculith_data::tag::Taggable;
use sculith_data::{Block, BlockDirection, tag};
use sculith_inventory::player::player_inventory::PlayerInventory;
use sculith_util::{GameMode, Hand};
use sculith_util::math::position::BlockPos;
use sculith_util::math::vector3::Vector3;
use sculith_world::world::BlockFlags;

#[cfg(test)]
mod tests;

pub struct PotionItem;
pub struct SplashPotionItem;
pub struct LingeringPotionItem;

impl ItemMetadata for PotionItem {
    fn ids() -> Box<[u16]> {
        [Item::POTION.id].into()
    }
}

impl ItemMetadata for SplashPotionItem {
    fn ids() -> Box<[u16]> {
        [Item::SPLASH_POTION.id].into()
    }
}

impl ItemMetadata for LingeringPotionItem {
    fn ids() -> Box<[u16]> {
        [Item::LINGERING_POTION.id].into()
    }
}

const ROLL: f32 = -20.0;
const POWER: f32 = 0.5;
const DIVERGENCE: f32 = 1.0;
const THROW_SOUND_VOLUME: f32 = 0.5;

#[derive(Clone, Copy)]
pub(crate) enum ThrownPotion {
    Splash,
    Lingering,
}

fn charge_throw(
    player: &Player,
    snapshot: &ItemUseSnapshot,
    slot: usize,
    mode: GameMode,
) -> bool {
    let world = snapshot.world();
    if !player.can_tick_in(world)
        || !player.living_entity.is_alive()
        || !snapshot.unchanged(player)
        || world
            .get_player_by_uuid(player.gameprofile.id)
            .is_none_or(|active| !std::ptr::eq(active.as_ref(), player))
    {
        return false;
    }
    if mode == GameMode::Creative {
        return true;
    }
    let mut remaining = snapshot.stack.clone();
    remaining.decrement_unless_creative(mode, 1);
    player
        .inventory
        .replace_slot_if_unchanged(slot, &snapshot.stack, remaining)
}

impl ThrownPotion {
    /// Return success to the registry so only a committed throw starts a cooldown.
    pub(crate) fn launch(
        self,
        player: &Player,
        hand: Hand,
        yaw: f32,
        pitch: f32,
        expected: Option<&ItemStack>,
    ) -> bool {
        let (item, entity_type, sound, category) = match self {
            Self::Splash => (
                &Item::SPLASH_POTION,
                &EntityType::SPLASH_POTION,
                Sound::EntitySplashPotionThrow,
                SoundCategory::Players,
            ),
            Self::Lingering => (
                &Item::LINGERING_POTION,
                &EntityType::LINGERING_POTION,
                Sound::EntityLingeringPotionThrow,
                SoundCategory::Neutral,
            ),
        };
        let snapshot = ItemUseSnapshot::new(player, hand);
        let world = snapshot.world();
        let mode = player.gamemode.load();
        if snapshot.stack.is_empty()
            || snapshot.stack.item.id != item.id
            || expected.is_some_and(|stack| {
                stack.uid != snapshot.stack.uid || !stack.are_equal(&snapshot.stack)
            })
            || mode == GameMode::Spectator
            || !player.living_entity.is_alive()
        {
            snapshot.correct(player);
            return false;
        }

        let slot = match hand {
            Hand::Right => usize::from(player.inventory.get_selected_slot()),
            Hand::Left => PlayerInventory::OFF_HAND_SLOT,
        };
        let position = player.position();
        let entity = Entity::new(world.clone(), position, entity_type);
        let payload = snapshot.stack.copy_with_count(1);
        let projectile: Arc<dyn EntityBase> = match self {
            Self::Splash => {
                let splash = SplashPotionEntity::new_shot(entity, player.get_entity());
                splash.set_item_stack(payload);
                splash
                    .thrown
                    .set_velocity_from(pitch, yaw, ROLL, POWER, DIVERGENCE);
                Arc::new(splash)
            }
            Self::Lingering => {
                let lingering = LingeringPotionEntity::new_shot(entity, player.get_entity());
                lingering.set_item_stack(payload);
                lingering
                    .thrown
                    .set_velocity_from(pitch, yaw, ROLL, POWER, DIVERGENCE);
                Arc::new(lingering)
            }
        };

        // Spawn observers can replace an identical stack, change hands or move
        // the player. Validate again after approval and before publication.
        if !world.spawn_entity_with_init(
            projectile,
            || charge_throw(player, &snapshot, slot, mode),
            EntityBase::init_data_tracker,
        ) {
            snapshot.correct(player);
            return false;
        }

        world.play_sound_fine(
            sound,
            category,
            &position,
            THROW_SOUND_VOLUME,
            0.4 / (rng().random::<f32>() * 0.4 + 0.8),
        );
        player.increment_stat(StatisticCategory::Used, i32::from(item.id), 1);
        player.sync_hand_slot(slot, player.inventory.get_slot(slot));
        true
    }
}

fn try_convert_to_mud(
    item: &mut ItemStack,
    player: &Player,
    location: BlockPos,
    face: BlockDirection,
    block: &Block,
) -> BlockActionResult {
    if face == BlockDirection::Down || !block.has_tag(&tag::Block::MINECRAFT_CONVERTIBLE_TO_MUD) {
        return BlockActionResult::Pass;
    }

    let is_water = item
        .get_data_component::<PotionContentsImpl>()
        .is_some_and(|pc| {
            pc.potion_id == Some(i32::from(Potion::WATER.id)) && pc.custom_effects.is_empty()
        });
    if !is_water {
        return BlockActionResult::Pass;
    }

    let world = player.world();
    let Some(state) = world
        .get_block_state_id_if_loaded(&location)
        .filter(|s| s.to_block() == block)
    else {
        return BlockActionResult::Fail;
    };
    if !world.set_block_from_item(
        player,
        location,
        state,
        Block::MUD.default_state.id,
        BlockFlags::NOTIFY_ALL,
    ) {
        return BlockActionResult::Fail;
    }
    world.play_sound(
        Sound::EntityGenericSplash,
        SoundCategory::Blocks,
        &location.to_f64(),
    );
    world.play_sound(
        Sound::ItemBottleEmpty,
        SoundCategory::Blocks,
        &location.to_f64(),
    );
    world.emit_game_event(GameEvent::FluidPlace.name(), location.to_f64());

    // Both editions count the original bottle in ItemUseSnapshot::finish_block_use.
    let mut glass_bottle = ItemStack::new(1, &Item::GLASS_BOTTLE);
    if item.item_count == 1 && player.gamemode.load() != GameMode::Creative {
        *item = glass_bottle;
    } else if player.gamemode.load() != GameMode::Creative {
        item.decrement(1);
        let was_added = player.inventory.insert_stack_anywhere(&mut glass_bottle);
        if !was_added && !glass_bottle.is_empty() {
            world.drop_stack(&player.position().to_block_pos(), glass_bottle);
        }
    }

    BlockActionResult::Success
}

impl ItemBehaviour for PotionItem {
    fn normal_use(&self, _item: &Item, _player: &Player) {
        // Drinking is handled by the consumable flow in the server (active hand + consumption tick).
    }

    fn use_on_block(
        &self,
        item: &mut ItemStack,
        player: &Player,
        location: BlockPos,
        face: BlockDirection,
        _cursor_pos: Vector3<f32>,
        block: &Block,
        _server: &Server,
    ) -> BlockActionResult {
        try_convert_to_mud(item, player, location, face, block)
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

impl ItemBehaviour for SplashPotionItem {
    fn use_on_block(
        &self,
        item: &mut ItemStack,
        player: &Player,
        location: BlockPos,
        face: BlockDirection,
        _cursor_pos: Vector3<f32>,
        block: &Block,
        _server: &Server,
    ) -> BlockActionResult {
        try_convert_to_mud(item, player, location, face, block)
    }

    fn normal_use(&self, item: &Item, player: &Player) {
        let (yaw, pitch) = player.rotation();
        self.normal_use_with_hand(item, player, yaw, pitch, Hand::Right);
    }

    fn normal_use_with_hand(
        &self,
        _item: &Item,
        player: &Player,
        yaw: f32,
        pitch: f32,
        hand: Hand,
    ) {
        ThrownPotion::Splash.launch(player, hand, yaw, pitch, None);
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

impl ItemBehaviour for LingeringPotionItem {
    fn use_on_block(
        &self,
        item: &mut ItemStack,
        player: &Player,
        location: BlockPos,
        face: BlockDirection,
        _cursor_pos: Vector3<f32>,
        block: &Block,
        _server: &Server,
    ) -> BlockActionResult {
        try_convert_to_mud(item, player, location, face, block)
    }

    fn normal_use(&self, item: &Item, player: &Player) {
        let (yaw, pitch) = player.rotation();
        self.normal_use_with_hand(item, player, yaw, pitch, Hand::Right);
    }

    fn normal_use_with_hand(
        &self,
        _item: &Item,
        player: &Player,
        yaw: f32,
        pitch: f32,
        hand: Hand,
    ) {
        ThrownPotion::Lingering.launch(player, hand, yaw, pitch, None);
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}
