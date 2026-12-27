use crate::{
    block::{
        blocks::brushable_block::BrushableBlock,
        entities::brushable_block::BrushableBlockBlockEntity,
    },
    world::game_event::GameEventContext,
};
use sculith_data::BlockState;
use sculith_data::BlockStateId;
use sculith_data::damage::DamageType;
use sculith_data::entity::EntityType;
use sculith_data::item::Item;
use sculith_data::item_stack::ItemStack;
use sculith_data::tag::{self, Taggable};
use sculith_data::{Block, game_event::GameEvent};
use sculith_nbt::compound::NbtCompound;
use sculith_protocol::bedrock::client::CUpdateBlock;
use sculith_protocol::java::client::play::CBlockUpdate;
use sculith_util::atomic_cell::AtomicCell;
use sculith_util::math::position::BlockPos;
use sculith_world::block::BlockStateCodec;
use sculith_world::world::BlockFlags;
use std::sync::{Arc, atomic::Ordering};

use crate::{
    block::{blocks::falling::FallingBlock, registry::can_replace_with_other_block},
    entity::{Entity, EntityBase, living::LivingEntity},
    server::Server,
    world::World,
};

pub struct FallingEntity {
    entity: Entity,
    block_state_id: AtomicCell<BlockStateId>,
}

impl FallingEntity {
    pub const fn new(mut entity: Entity, block_state_id: BlockStateId) -> Self {
        entity.blocks_building = true;
        Self {
            entity,
            block_state_id: AtomicCell::new(block_state_id),
        }
    }

    /// Replaced the current Block and Spawns a new Falling one (synchronous)
    pub fn replace_spawn(world: &Arc<World>, position: BlockPos, block_state: BlockStateId) {
        if BrushableBlock::supports(block_state.to_block()) {
            Self::fall_without_loot(world, position, block_state);
            return;
        }
        // Replace the original block, TODO: use fluid state
        world.set_block_state(
            &position,
            Block::AIR.default_state.id,
            BlockFlags::NOTIFY_ALL,
        );

        let position = position.0.to_f64().add_raw(0.5, 0.0, 0.5);
        let entity = Entity::new(world.clone(), position, &EntityType::FALLING_BLOCK);
        entity
            .data
            .store(i32::from(block_state.as_u16()), Ordering::Relaxed);
        let entity = Arc::new(Self::new(entity, block_state));
        world.spawn_entity_non_save(entity);
    }

    // Suspicious blocks lose their buried item on falling. Only consume the source
    // after the spawn hook, and keep a replacement installed by the callback.
    fn fall_without_loot(world: &Arc<World>, source: BlockPos, state: BlockStateId) {
        let Some(server) = world.server.upgrade() else {
            return;
        };
        if !server.content.item(&Item::BRUSH)
            || !Item::from_id(state.to_block().item_id)
                .is_some_and(|item| server.content.item(item))
        {
            return;
        }
        let Some(actor) = world.get_block_entity(&source) else {
            return;
        };
        let Some(brush) = actor.as_any().downcast_ref::<BrushableBlockBlockEntity>() else {
            return;
        };
        let Some(_permit) = brush.reserve() else {
            return;
        };
        let pos = source.0.to_f64().add_raw(0.5, 0.0, 0.5);
        let entity = Entity::new(world.clone(), pos, &EntityType::FALLING_BLOCK);
        entity
            .data
            .store(i32::from(state.as_u16()), Ordering::Relaxed);
        world.spawn_entity_with_init(
            Arc::new(Self::new(entity, state)),
            || {
                let (below, support) = world.get_block_and_state(&source.down());
                FallingBlock::can_fall_through(support, below)
                    && world
                        .get_block_entity(&source)
                        .is_some_and(|current| Arc::ptr_eq(&current, &actor))
                    && world
                        .set_block_state_if(
                            &source,
                            BlockStateId::AIR,
                            BlockFlags::NOTIFY_ALL,
                            |old| old == state,
                        )
                        .is_some()
            },
            EntityBase::init_data_tracker,
        );
    }

    fn shatter(&self, world: &World, caller: &dyn EntityBase, state: BlockStateId) {
        let center = self.entity.bounding_box.load().get_center();
        self.entity.remove();
        world.broadcast_destroy_block_particles(
            &BlockPos::floored_v(center),
            state,
            BlockStateId::AIR,
            None,
        );
        world.emit_game_event_with_context(
            GameEvent::BlockDestroy.name(),
            center,
            &GameEventContext {
                source_entity: Some(caller),
            },
        );
    }
}

impl EntityBase for FallingEntity {
    fn can_hit(&self) -> bool {
        !self.get_entity().is_removed()
    }

    fn tick(&self, caller: &dyn EntityBase, _server: &Server) {
        let entity = &self.entity;
        let mut velo = entity.velocity.load();
        velo.y -= self.get_gravity();

        entity.velocity.store(velo);

        entity.move_entity(caller, velo);
        entity.tick_block_collisions(caller);
        if entity.on_ground.load(Ordering::Relaxed) {
            entity.velocity.store(velo.multiply(0.7, -0.5, 0.7));
            let world = entity.world.load();
            let landing_pos = self.entity.block_pos.load();
            let (current_block, current_state) = world.get_block_and_state(&landing_pos);
            // Vanilla waits until a piston has finished moving a block through the landing cell.
            if current_block != &Block::MOVING_PISTON {
                let mut state_id = self.block_state_id.load();
                let block = Block::from_state_id(state_id);
                if BrushableBlock::supports(block) {
                    self.shatter(&world, caller, state_id);
                    return;
                }
                let (below_block, below_state) = world.get_block_and_state(&landing_pos.down());
                let may_replace = can_replace_with_other_block(current_block, current_state);
                let would_continue_falling =
                    FallingBlock::can_fall_through(below_state, below_block);
                let would_survive = world.block_registry.can_place_at(
                    None,
                    Some(&**world),
                    &**world,
                    None,
                    block,
                    state_id.to_state(),
                    &landing_pos,
                    None,
                    None,
                ) && !would_continue_falling;
                if may_replace && would_survive {
                    if block.has_tag(&tag::Block::MINECRAFT_CONCRETE_POWDERS)
                        && FallingBlock::should_solidify(&**world, &landing_pos)
                        && let Some(name) = block.name.strip_suffix("_powder")
                        && let Some(concrete) = Block::from_name(name)
                    {
                        state_id = concrete.default_state.id;
                    }
                    world.set_block_state(&landing_pos, state_id, BlockFlags::NOTIFY_ALL);
                    // block updates to watchers before the despawn, else a invisible block gap until the tick flush.
                    let placed = world.get_block_state_id(&landing_pos);
                    world.send_to_tracking_players_editioned(
                        entity,
                        &CBlockUpdate::new(landing_pos, i32::from(placed.as_u16()).into()),
                        &CUpdateBlock::new(landing_pos, BlockState::to_be_network_id(placed)),
                    );
                } else if world.level_info.load().game_rules.entity_drops
                    && let Some(item) = Item::from_id(block.item_id)
                {
                    entity.spawn_at_location(ItemStack::new(1, item));
                }
                self.entity.remove();
            }
        }

        entity.velocity.store(velo.multiply(0.98, 0.98, 0.98));
    }

    fn write_custom_nbt(&self, nbt: &mut NbtCompound) {
        let state = self.block_state_id.load();
        if BrushableBlock::supports(state.to_block()) {
            nbt.put_compound("BlockState", BlockStateCodec::state_to_nbt(state));
            nbt.put_bool("CancelDrop", true);
        }
    }

    fn read_custom_nbt(&self, nbt: &NbtCompound) {
        if let Some(state) = nbt
            .get_compound("BlockState")
            .and_then(BlockStateCodec::state_from_nbt)
            && BrushableBlock::supports(state.to_block())
        {
            self.block_state_id.store(state);
            self.entity
                .data
                .store(i32::from(state.as_u16()), Ordering::Relaxed);
        }
    }

    fn init_data_tracker(&self) {
        self.entity.set_synced_data(
            sculith_data::tracked_data::falling_block::START_POS,
            self.entity.block_pos.load(),
        );
    }

    fn get_entity(&self) -> &Entity {
        &self.entity
    }

    fn get_living_entity(&self) -> Option<&LivingEntity> {
        None
    }
    fn damage(&self, _caller: &dyn EntityBase, _amount: f32, _damage_type: DamageType) -> bool {
        false
    }

    fn get_gravity(&self) -> f64 {
        0.04
    }

    fn entity_bedrock_spawn_metadata(
        &self,
    ) -> Option<sculith_protocol::bedrock::client::set_actor_data::SyncedActorDataList> {
        let mut meta =
            sculith_protocol::bedrock::client::set_actor_data::SyncedActorDataList::new();
        let runtime_id = BlockState::to_be_network_id(self.block_state_id.load());
        meta.set(
            sculith_protocol::bedrock::client::set_actor_data::entity_data_key::VARIANT,
            sculith_protocol::bedrock::client::set_actor_data::MetadataValue::Int(
                runtime_id as i32,
            ),
        );
        Some(meta)
    }

    fn bedrock_y_offset(&self) -> f64 {
        0.49
    }

    fn cast_any(&self) -> &dyn std::any::Any {
        self
    }
}

#[cfg(test)]
mod tests;
