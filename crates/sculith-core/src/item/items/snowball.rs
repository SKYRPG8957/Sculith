use std::sync::Arc;

use crate::entity::Entity;
use crate::entity::EntityBase;
use crate::entity::player::Player;
use crate::entity::projectile::snowball::{SnowballEntity, ball_sound_pitch};
use crate::item::{ItemBehaviour, ItemMetadata};
use crate::world::SoundVariant;
use sculith_data::entity::EntityType;
use sculith_data::item::Item;
use sculith_data::sound::{Sound, SoundCategory};
use sculith_data::statistic::StatisticCategory;

pub struct SnowBallItem;

impl ItemMetadata for SnowBallItem {
    fn ids() -> Box<[u16]> {
        [Item::SNOWBALL.id, Item::ICE_BALL.id].into()
    }
}

const POWER: f32 = 1.5;
const THROW_SOUND_VOLUME: f32 = 0.5;

impl ItemBehaviour for SnowBallItem {
    fn normal_use(&self, item: &Item, player: &Player) {
        let (yaw, pitch) = player.rotation();
        self.normal_use_with_hand(item, player, yaw, pitch, sculith_util::Hand::Right);
    }

    fn normal_use_with_hand(
        &self,
        item: &Item,
        player: &Player,
        yaw: f32,
        pitch: f32,
        hand: sculith_util::Hand,
    ) {
        let mut stack = match hand {
            sculith_util::Hand::Right => player.inventory.held_item(),
            sculith_util::Hand::Left => player.inventory.off_hand_item(),
        };
        if stack.is_empty() || stack.item.id != item.id {
            return;
        }

        let position = player.position();
        let world = player.world();
        let sound_pitch = ball_sound_pitch();
        let kind = if item.id == Item::ICE_BALL.id {
            world.play_versioned_sound(
                &position,
                THROW_SOUND_VOLUME,
                SoundVariant::new(
                    "minecraft:entity.ice_ball.throw",
                    SoundCategory::Players,
                    sound_pitch,
                ),
                Some(SoundVariant::new(
                    Sound::EntitySnowballThrow,
                    SoundCategory::Neutral,
                    sound_pitch,
                )),
            );
            &EntityType::ICE_BALL
        } else {
            world.play_sound_fine(
                Sound::EntitySnowballThrow,
                SoundCategory::Neutral,
                &position,
                THROW_SOUND_VOLUME,
                sound_pitch,
            );
            &EntityType::SNOWBALL
        };
        let entity = Entity::new(world.clone(), position, kind);
        let snowball = SnowballEntity::new_shot(entity, player.get_entity());
        snowball
            .thrown
            .set_velocity_from(pitch, yaw, 0.0, POWER, 1.0);
        world.spawn_entity(Arc::new(snowball));

        let item_id = stack.item.id;
        stack.decrement_unless_creative(player.gamemode.load(), 1);
        match hand {
            sculith_util::Hand::Right => player.inventory.set_held_item(stack),
            sculith_util::Hand::Left => player
                .inventory
                .set_stack_in_hand(sculith_util::Hand::Left, stack),
        }
        player.increment_stat(StatisticCategory::Used, i32::from(item_id), 1);
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}
