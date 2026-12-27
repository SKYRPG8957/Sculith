use std::{
    any::Any,
    sync::{
        Arc,
        atomic::Ordering::{AcqRel, Acquire},
    },
};

use crate::{
    enchantment::helper::EnchantmentHelper,
    entity::{
        Entity, EntityBase,
        player::{ItemUseSnapshot, Player},
        projectile::fishing_bobber::FishingBobberEntity,
    },
    item::{ItemBehaviour, ItemMetadata},
    plugin::player::fish::PlayerFishState,
    world::game_event::GameEventContext,
};
use sculith_data::{
    data_component_impl::EquipmentSlot,
    entity::EntityType,
    game_event::GameEvent,
    item::Item,
    sound::{Sound, SoundCategory},
    statistic::StatisticCategory,
};
use sculith_util::{Hand, math::vector3::Vector3};

pub struct FishingRodItem;

impl ItemMetadata for FishingRodItem {
    fn ids() -> Box<[u16]> {
        Box::new([Item::FISHING_ROD.id])
    }
}

impl FishingRodItem {
    const CASTING: i32 = -2;

    fn cast(
        player: &Arc<Player>,
        snapshot: &ItemUseSnapshot,
        yaw: f32,
        pitch: f32,
        hand: Hand,
    ) -> bool {
        let world = snapshot.world();
        let rod = &snapshot.stack;
        let lure = (EnchantmentHelper::modify_fishing_time_reduction(rod, 0.0) * 20.0) as i32;
        let luck = EnchantmentHelper::modify_fishing_luck_bonus(rod, 0.0);
        let (sin, cos) = (-yaw.to_radians()).sin_cos();
        let direction = Vector3::new(
            f64::from(sin),
            f64::from((-pitch.clamp(-89.9, 89.9).to_radians().tan()).clamp(-5.0, 5.0)),
            f64::from(cos),
        );
        let pos = player
            .eye_position()
            .add_raw(direction.x * 0.3, 0.0, direction.z * 0.3);
        let entity = Entity::new(world.clone(), pos, &EntityType::FISHING_BOBBER);
        let scale = 0.6 / direction.length() + 0.5;
        let spread =
            || 0.010_336_5f64.mul_add(rand::random::<f64>() - rand::random::<f64>(), scale);
        entity.set_velocity(direction.multiply(spread(), spread(), spread()));
        let hook = FishingBobberEntity::cast(entity, player, hand, lure, luck);
        let id = hook.entity.entity_id;
        let valid = || {
            player.can_tick_in(world)
                && player.living_entity.is_alive()
                && snapshot.unchanged(player)
                && player.position().squared_distance_to_vec(&pos) <= 32.0 * 32.0
                && world
                    .get_player_by_uuid(player.gameprofile.id)
                    .is_some_and(|live| Arc::ptr_eq(&live, player))
        };
        if hook
            .fish_event(player, PlayerFishState::Fishing, hand, None, 0)
            .is_none()
            || !valid()
        {
            return false;
        }
        world.spawn_entity_with_init(
            Arc::new(hook),
            || {
                valid()
                    && player
                        .fishing_bobber
                        .compare_exchange(Self::CASTING, id, AcqRel, Acquire)
                        .is_ok()
            },
            EntityBase::init_data_tracker,
        )
    }

    fn use_rod(player: &Arc<Player>, snapshot: &ItemUseSnapshot, yaw: f32, pitch: f32, hand: Hand) {
        let world = snapshot.world();
        let line = &player.fishing_bobber;
        let previous = line.load(Acquire);
        if previous == Self::CASTING {
            return;
        }
        let (sound, volume, event) = if previous != -1
            && let Some(actor) = world.get_entity_by_id(previous)
            && let Some(hook) = actor.cast_any().downcast_ref::<FishingBobberEntity>()
            && hook.owner.matches(player.get_entity())
            && !hook.entity.is_removed()
        {
            let Some(damage) = hook.reel(player, snapshot, hand) else {
                snapshot.correct(player);
                return;
            };
            if damage > 0 && snapshot.unchanged(player) {
                let slot = if hand == Hand::Left {
                    EquipmentSlot::OFF_HAND
                } else {
                    EquipmentSlot::MAIN_HAND
                };
                player.damage_item_in_slot(&slot, damage);
            }
            (
                Sound::EntityFishingBobberRetrieve,
                1.0,
                GameEvent::ItemInteractFinish,
            )
        } else {
            // Claim the line before firing callbacks. A stale id after a transfer
            // can be replaced, but never remove an unrelated actor by that id.
            if line
                .compare_exchange(previous, Self::CASTING, AcqRel, Acquire)
                .is_err()
            {
                return;
            }
            if !Self::cast(player, snapshot, yaw, pitch, hand) {
                let _ = line.compare_exchange(Self::CASTING, -1, AcqRel, Acquire);
                snapshot.correct(player);
                return;
            }
            player.increment_stat(StatisticCategory::Used, i32::from(Item::FISHING_ROD.id), 1);
            (
                Sound::EntityFishingBobberThrow,
                0.5,
                GameEvent::ItemInteractStart,
            )
        };
        world.play_sound_fine(
            sound,
            SoundCategory::Neutral,
            &player.position(),
            volume,
            0.4 / rand::random::<f32>().mul_add(0.4, 0.8),
        );
        world.emit_game_event_with_context(
            event.name(),
            player.position(),
            &GameEventContext {
                source_entity: Some(player.as_ref()),
            },
        );
    }
}

impl ItemBehaviour for FishingRodItem {
    fn normal_use(&self, item: &Item, player: &Player) {
        let (yaw, pitch) = player.rotation();
        self.normal_use_with_hand(item, player, yaw, pitch, Hand::Right);
    }

    fn normal_use_with_hand(&self, item: &Item, player: &Player, yaw: f32, pitch: f32, hand: Hand) {
        let snapshot = ItemUseSnapshot::new(player, hand);
        let world = snapshot.world();
        // A module may include rods in its own trade list without enabling fishing.
        if item.id != Item::FISHING_ROD.id
            || !yaw.is_finite()
            || !pitch.is_finite()
            || snapshot.stack.is_empty()
            || snapshot.stack.item.id != item.id
            || player.is_spectator()
            || !player.can_tick_in(world)
            || !player.living_entity.is_alive()
            || !world.server.upgrade().is_some_and(|server| {
                server.content.item(item) && server.content.entity(&EntityType::FISHING_BOBBER)
            })
        {
            return;
        }
        if let Some(owner) = world.get_player_by_uuid(player.gameprofile.id)
            && std::ptr::eq(owner.as_ref(), player)
        {
            Self::use_rod(&owner, &snapshot, yaw, pitch, hand);
        }
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}
