use crate::block::UseWithItemArgs;
use crate::block::registry::BlockActionResult;
use crate::entity::Entity;
use crate::entity::item::ItemEntity;
use sculith_data::Block;
use sculith_data::block_properties::WallTorchLikeProperties;
use sculith_data::entity::EntityType;
use sculith_data::item::Item;
use sculith_data::item_stack::ItemStack;
use sculith_macros::sculith_block;
use sculith_world::world::BlockFlags;
use std::sync::Arc;

#[sculith_block("minecraft:pumpkin")]
pub struct PumpkinBlock;

impl crate::block::BlockBehaviour for PumpkinBlock {
    fn use_with_item(&self, args: UseWithItemArgs<'_>) -> BlockActionResult {
        if args.item_stack.item != &Item::SHEARS {
            return BlockActionResult::PassToDefaultBlockAction;
        }
        let mut props = WallTorchLikeProperties::default(&Block::CARVED_PUMPKIN);
        props.facing = args.hit.face.to_horizontal_facing().unwrap_or_else(|| {
            args.player
                .living_entity
                .entity
                .get_horizontal_facing()
                .opposite()
        });
        if !args.world.set_block_from_item(
            args.player,
            *args.position,
            Block::PUMPKIN.default_state.id,
            props.to_state_id(&Block::CARVED_PUMPKIN),
            BlockFlags::NOTIFY_ALL,
        ) {
            return BlockActionResult::Fail;
        }
        args.world.play_sound(
            sculith_data::sound::Sound::BlockPumpkinCarve,
            sculith_data::sound::SoundCategory::Blocks,
            &args.position.to_f64(),
        );
        let drop_pos = args.position.to_centered_f64();
        let drops = args
            .world
            .get_loot_table("minecraft:carve/pumpkin")
            .map_or_else(
                || vec![ItemStack::new(4, &Item::PUMPKIN_SEEDS)],
                |handle| {
                    let params = crate::world::loot::LootContextParameters {
                        world: Some(args.world),
                        position: Some(drop_pos),
                        this_entity: Some(args.player.as_ref() as &dyn crate::entity::EntityBase),
                        tool: Some(args.item_stack.clone()),
                        ..Default::default()
                    };
                    crate::world::loot::generate_loot_from_handle(&handle, rand::random(), &params)
                },
            );
        for drop_stack in drops {
            let entity = Entity::new(args.world.clone(), drop_pos, &EntityType::ITEM);
            let item_entity = Arc::new(ItemEntity::new(entity, drop_stack));
            args.world.spawn_entity(item_entity);
        }
        args.player.damage_item_in_slot(args.equipment_slot, 1);
        args.world.emit_game_event(
            sculith_data::game_event::GameEvent::Shear.name(),
            args.position.to_centered_f64(),
        );
        args.player.increment_stat(
            sculith_data::statistic::StatisticCategory::Used,
            i32::from(Item::SHEARS.id),
            1,
        );
        BlockActionResult::Success
    }
}
