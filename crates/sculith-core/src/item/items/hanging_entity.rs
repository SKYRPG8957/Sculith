use std::any::Any;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use crate::block::registry::BlockActionResult;
use crate::entity::Entity;
use crate::entity::decoration::item_frame::ItemFrameEntity;
use crate::entity::decoration::painting::PaintingEntity;
use crate::entity::player::{ItemUseSnapshot, Player};
use crate::item::{ItemBehaviour, ItemMetadata};
use crate::server::Server;
use sculith_data::data_component_impl::PaintingVariantImpl;
use sculith_data::entity::EntityType;
use sculith_data::game_event::GameEvent;
use sculith_data::item::Item;
use sculith_data::item_stack::ItemStack;
use sculith_data::painting_variant::PaintingVariant;
use sculith_data::sound::{Sound, SoundCategory};
use sculith_data::{Block, BlockDirection};
use sculith_util::math::position::BlockPos;
use sculith_util::math::vector3::Vector3;

pub struct HangingEntityItem;

impl ItemMetadata for HangingEntityItem {
    fn ids() -> Box<[u16]> {
        [
            Item::PAINTING.id,
            Item::ITEM_FRAME.id,
            Item::GLOW_ITEM_FRAME.id,
        ]
        .into()
    }
}

impl HangingEntityItem {
    fn place_frame(
        player: &Player,
        item: &mut ItemStack,
        location: BlockPos,
        face: BlockDirection,
        target_pos: BlockPos,
        pos: Vector3<f64>,
    ) -> BlockActionResult {
        let world = player.world();
        if !world.is_in_build_limit(target_pos) {
            return BlockActionResult::Fail;
        }
        let (support_block, support_state) = world.get_block_and_state(&location);
        let hands = [sculith_util::Hand::Right, sculith_util::Hand::Left]
            .map(|hand| ItemUseSnapshot::new(player, hand));
        let can_hang = || {
            hands.iter().all(|snapshot| snapshot.unchanged(player))
                && player.may_apply_item_to_block(item, support_block)
                && world.item_build_access(player, target_pos).is_some()
                && world.get_block_state_id_if_loaded(&location) == Some(support_state.id)
                && world
                    .get_block_state_id_if_loaded(&target_pos)
                    .is_some_and(|state| state.to_state().is_air())
                && ItemFrameEntity::at_block(&world, target_pos).is_none()
        };
        if !can_hang() {
            return BlockActionResult::Fail;
        }
        let is_diode = face.is_horizontal()
            && (support_block == &Block::REPEATER || support_block == &Block::COMPARATOR);
        if !support_state.is_side_solid(face) && !support_state.is_solid() && !is_diode {
            return BlockActionResult::Consume;
        }

        let entity_type = if item.item.id == Item::GLOW_ITEM_FRAME.id {
            &EntityType::GLOW_ITEM_FRAME
        } else {
            &EntityType::ITEM_FRAME
        };

        let frame_pos = pos.sub(
            &face
                .to_offset()
                .to_f64()
                .multiply(0.46875, 0.46875, 0.46875),
        );
        let entity = Entity::new(world.clone(), frame_pos, entity_type);
        let frame = ItemFrameEntity::new(entity);
        crate::item::items::spawn_egg::apply_entity_variant(item, &frame, Some(player));
        frame.set_facing(face);
        let sound = frame.get_place_sound();
        let frame_arc = Arc::new(frame);
        if !world.spawn_entity_with_init(
            frame_arc,
            can_hang,
            crate::entity::EntityBase::init_data_tracker,
        ) {
            return BlockActionResult::Fail;
        }
        world.play_sound(sound, SoundCategory::Blocks, &frame_pos);
        world.emit_game_event(GameEvent::EntityPlace.name(), frame_pos);

        item.decrement_unless_creative(player.gamemode.load(), 1);
        BlockActionResult::Success
    }
}

impl ItemBehaviour for HangingEntityItem {
    fn use_on_block(
        &self,
        item: &mut ItemStack,
        player: &Player,
        location: BlockPos,
        face: BlockDirection,
        _cursor_pos: Vector3<f32>,
        _block: &Block,
        _server: &Server,
    ) -> BlockActionResult {
        let world = player.world();
        let target_pos = location.offset(face.to_offset());
        let pos = Vector3::new(
            f64::from(target_pos.0.x) + 0.5,
            f64::from(target_pos.0.y) + 0.5,
            f64::from(target_pos.0.z) + 0.5,
        );

        if item.item.id == Item::PAINTING.id {
            if face == BlockDirection::Up || face == BlockDirection::Down {
                return BlockActionResult::Fail;
            }

            let variant = if let Some(comp) = item.get_data_component::<PaintingVariantImpl>() {
                if let Some(v) = PaintingVariant::from_name(&comp.value) {
                    if !PaintingEntity::painting_fits(&world, location, face, v) {
                        return BlockActionResult::Consume;
                    }
                    v
                } else {
                    return BlockActionResult::Consume;
                }
            } else {
                let Some(v) = PaintingEntity::choose_variant(&world, location, face) else {
                    return BlockActionResult::Consume;
                };
                v
            };

            let spawn_pos = PaintingEntity::calculate_center_pos(
                location,
                face,
                variant.width(),
                variant.height(),
            );
            let entity = Entity::new(world.clone(), spawn_pos, &EntityType::PAINTING);
            entity
                .data
                .store(i32::from(face.to_index()), Ordering::Relaxed);
            let painting = Arc::new(PaintingEntity::new_with_variant(entity, variant));
            crate::item::items::spawn_egg::apply_entity_variant(
                item,
                painting.as_ref(),
                Some(player),
            );
            world.play_sound(
                Sound::EntityPaintingPlace,
                SoundCategory::Blocks,
                &spawn_pos,
            );
            world.emit_game_event(GameEvent::EntityPlace.name(), spawn_pos);
            world.spawn_entity(painting);
        } else {
            return Self::place_frame(player, item, location, face, target_pos, pos);
        }
        item.decrement_unless_creative(player.gamemode.load(), 1);
        BlockActionResult::Success
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}
