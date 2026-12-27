use std::sync::Arc;

use crate::block::registry::BlockActionResult;
use crate::entity::Entity;
use crate::entity::decoration::end_crystal::EndCrystalEntity;
use crate::entity::player::Player;
use crate::item::{ItemBehaviour, ItemMetadata};
use crate::server::Server;
use sculith_data::entity::EntityType;
use sculith_data::game_event::GameEvent;
use sculith_data::item::Item;
use sculith_data::item_stack::ItemStack;
use sculith_data::{Block, BlockDirection};
use sculith_util::math::boundingbox::BoundingBox;
use sculith_util::math::position::BlockPos;
use sculith_util::math::vector3::Vector3;

pub struct EndCrystalItem;

impl ItemMetadata for EndCrystalItem {
    fn ids() -> Box<[u16]> {
        [Item::END_CRYSTAL.id].into()
    }
}

impl ItemBehaviour for EndCrystalItem {
    fn use_on_block(
        &self,
        item: &mut ItemStack,
        player: &Player,
        location: BlockPos,
        _face: BlockDirection,
        _cursor_pos: Vector3<f32>,
        _block: &Block,
        _server: &Server,
    ) -> BlockActionResult {
        let world = player.world();
        let block = world.get_block(&location);
        if block != &Block::OBSIDIAN && block != &Block::BEDROCK {
            return BlockActionResult::Fail;
        }

        let location = location.up();
        let location_vec = location.0.to_f64();
        let bounding_box = BoundingBox::new(
            Vector3::new(location_vec.x, location_vec.y, location_vec.z),
            Vector3::new(
                location_vec.x + 1.0,
                location_vec.y + 2.0,
                location_vec.z + 1.0,
            ),
        );

        if !world.get_block_state(&location).is_air()
            || !world.get_entities_at_box(&bounding_box).is_empty()
            || !world.get_players_at_box(&bounding_box).is_empty()
        {
            return BlockActionResult::Fail;
        }

        let spawn_pos = Vector3::new(location_vec.x + 0.5, location_vec.y, location_vec.z + 0.5);
        let entity = Entity::new(world.clone(), spawn_pos, &EntityType::END_CRYSTAL);
        let end_crystal = Arc::new(EndCrystalEntity::new(entity));
        end_crystal.set_show_bottom(false);
        if !world.spawn_entity(end_crystal) {
            return BlockActionResult::Fail;
        }
        world.emit_game_event(GameEvent::EntityPlace.name(), location.to_f64());
        item.decrement_unless_creative(player.gamemode.load(), 1);

        if let Some(ref fight_mutex) = world.dragon_fight
            && let Ok(mut fight) = fight_mutex.lock()
        {
            fight.try_respawn(&world);
        }

        BlockActionResult::Success
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}
