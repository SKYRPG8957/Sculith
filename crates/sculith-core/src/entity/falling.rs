use crate::{
    block::{
        blocks::{
            brushable_block::BrushableBlock,
            dripstone::{impact_tip, with_waterlogged},
        },
        entities::brushable_block::BrushableBlockBlockEntity,
    },
    world::game_event::GameEventContext,
};
use sculith_data::BlockState;
use sculith_data::BlockStateId;
use sculith_data::damage::DamageType;
use sculith_data::entity::EntityType;
use sculith_data::fluid::Fluid;
use sculith_data::item::Item;
use sculith_data::item_stack::ItemStack;
use sculith_data::tag::{self, Taggable};
use sculith_data::world::WorldEvent;
use sculith_data::{Block, game_event::GameEvent};
use sculith_nbt::compound::NbtCompound;
use sculith_protocol::java::client::play::CBlockUpdate;
use sculith_protocol::{
    bedrock::client::{
        CUpdateBlock,
        level_event::{CLevelEvent, LevelEvent},
    },
    codec::var_int::VarInt,
};
use sculith_util::atomic_cell::AtomicCell;
use sculith_util::math::position::BlockPos;
use sculith_world::block::BlockStateCodec;
use sculith_world::world::BlockFlags;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use crate::{
    block::{blocks::falling::FallingBlock, registry::can_replace_with_other_block},
    entity::{Entity, EntityBase, living::LivingEntity},
    server::Server,
    world::World,
};

#[derive(Clone, Copy)]
struct SpikeFall {
    time: i32,
    distance: f64,
    damage_per_block: f32,
    damage_cap: i32,
    drop_item: bool,
    cancel_drop: bool,
}

impl SpikeFall {
    const fn new(damage_per_block: f32) -> Self {
        Self {
            time: 0,
            distance: 0.0,
            damage_per_block,
            damage_cap: 40,
            drop_item: true,
            cancel_drop: false,
        }
    }

    fn damage(self) -> f32 {
        let steps = (self.distance - 1.0).ceil().max(0.0) as f32;
        (steps * self.damage_per_block)
            .floor()
            .min(self.damage_cap as f32)
    }

    fn write(self, nbt: &mut NbtCompound) {
        nbt.put_int("Time", self.time);
        nbt.put_double("fall_distance", self.distance);
        nbt.put_bool("DropItem", self.drop_item);
        nbt.put_bool("CancelDrop", self.cancel_drop);
        nbt.put_bool("HurtEntities", self.damage_per_block > 0.0);
        nbt.put_float("FallHurtAmount", self.damage_per_block);
        nbt.put_int("FallHurtMax", self.damage_cap);
    }

    fn read(nbt: &NbtCompound) -> Self {
        let damage_per_block = nbt
            .get_float("FallHurtAmount")
            .filter(|amount| {
                amount.is_finite() && *amount > 0.0 && nbt.get_bool("HurtEntities") == Some(true)
            })
            .unwrap_or(0.0);
        Self {
            time: nbt.get_int("Time").unwrap_or(0).clamp(0, 600),
            distance: nbt
                .get_double("fall_distance")
                .filter(|d| d.is_finite() && *d > 0.0)
                .unwrap_or(0.0),
            damage_per_block,
            damage_cap: nbt.get_int("FallHurtMax").unwrap_or(40).clamp(0, 40),
            drop_item: nbt.get_bool("DropItem").unwrap_or(true),
            cancel_drop: nbt.get_bool("CancelDrop").unwrap_or(false),
        }
    }
}

pub struct FallingEntity {
    entity: Entity,
    block_state_id: AtomicCell<BlockStateId>,
    spike: AtomicCell<SpikeFall>,
    ticking_spike: AtomicBool,
}

impl FallingEntity {
    pub const fn new(mut entity: Entity, block_state_id: BlockStateId) -> Self {
        entity.blocks_building = true;
        Self {
            entity,
            block_state_id: AtomicCell::new(block_state_id),
            spike: AtomicCell::new(SpikeFall::new(0.0)),
            ticking_spike: AtomicBool::new(false),
        }
    }

    pub(crate) fn fall_speleothem(
        world: &Arc<World>,
        source: BlockPos,
        state: BlockStateId,
        damage_per_block: f32,
    ) -> bool {
        if !state.to_block().has_tag(&tag::Block::MINECRAFT_SPELEOTHEMS)
            || !Self::spike_enabled(world, state)
            || world.get_block_state_id_if_loaded(&source) != Some(state)
        {
            return false;
        }
        let support = world.get_block_state_id_if_loaded(&source.up());
        let dry = with_waterlogged(state, false);
        let replacement = World::replacement_after_break(state);
        let pos = source.0.to_f64().add_raw(0.5, 0.0, 0.5);
        let entity = Entity::new(world.clone(), pos, &EntityType::FALLING_BLOCK);
        entity
            .data
            .store(i32::from(dry.as_u16()), Ordering::Relaxed);
        let falling = Arc::new(Self::new(entity, dry));
        falling.spike.store(SpikeFall::new(damage_per_block));
        world.spawn_entity_with_init(
            falling,
            || {
                world.get_block_state_id_if_loaded(&source.up()) == support
                    && world
                        .set_block_state_if(&source, replacement, BlockFlags::NOTIFY_ALL, |old| {
                            old == state
                        })
                        .is_some()
            },
            EntityBase::init_data_tracker,
        )
    }

    fn spike_enabled(world: &World, state: BlockStateId) -> bool {
        world.server.upgrade().is_some_and(|server| {
            server.content.entity(&EntityType::FALLING_BLOCK)
                && Item::from_id(state.to_block().item_id)
                    .is_some_and(|item| server.content.item(item))
        })
    }

    fn tick_spike(&self, caller: &dyn EntityBase, state: BlockStateId) {
        let entity = &self.entity;
        let world = entity.world.load_full();
        if entity.is_removed() {
            return;
        }
        let before = entity.pos.load();
        if !World::is_valid(entity.block_pos.load()) || !Self::spike_enabled(&world, state) {
            entity.remove();
            return;
        }
        let mut fall = self.spike.load();
        fall.time += 1;
        // Fluid contact at the start of the step scales the entire descent,
        // including the clipped movement that reaches the floor.
        entity.update_fluid_interaction(caller);
        if entity.is_removed() || !Arc::ptr_eq(&world, &entity.world.load()) {
            return;
        }
        let mut velocity = entity.velocity.load();
        if !entity.has_no_gravity() {
            velocity.y -= self.get_gravity();
        }
        entity.velocity.store(velocity);
        entity.move_entity(caller, velocity);
        entity.tick_block_collisions(caller);
        if entity.is_removed() || !Arc::ptr_eq(&world, &entity.world.load()) {
            return;
        }
        let pos = entity.block_pos.load();
        if !world.is_in_build_limit(pos) {
            entity.remove();
            return;
        }
        fall.distance += (before.y - entity.pos.load().y).max(0.0);
        if entity.is_in_water()
            || world
                .get_block(&pos)
                .has_tag(&tag::Block::MINECRAFT_FALL_DAMAGE_RESETTING)
        {
            fall.distance = 0.0;
        } else if entity.is_in_liquid() {
            fall.distance *= 0.5;
        }
        let grounded = entity.on_ground.load(Ordering::Relaxed);
        let damage = fall.damage();
        if grounded {
            fall.distance = 0.0;
        }
        self.spike.store(fall);
        let mut movement = entity.velocity.load();
        if grounded {
            movement = movement.multiply(0.7, -0.5, 0.7);
        }
        entity.velocity.store(movement.multiply(0.98, 0.98, 0.98));
        if grounded {
            if damage > 0.0 {
                self.hurt_at_landing(&world, pos, damage);
            }
            if world.get_block(&pos) != &Block::MOVING_PISTON {
                self.finish_spike(&world, pos, state, fall, true);
            }
        } else if fall.time > 600 || (fall.time > 100 && pos.0.y <= world.get_bottom_y()) {
            self.finish_spike(&world, pos, state, fall, false);
        }
    }

    fn hurt_at_landing(&self, world: &Arc<World>, pos: BlockPos, damage: f32) {
        let bounds = self.entity.bounding_box.load();
        for target in world.projectile_targets_at_box(&bounds, false) {
            if self.entity.is_removed()
                || self.entity.block_pos.load() != pos
                || !Arc::ptr_eq(world, &self.entity.world.load())
            {
                break;
            }
            let base = target.get_entity();
            if base.is_removed()
                || !Arc::ptr_eq(world, &base.world.load())
                || !bounds.intersects(&base.bounding_box.load())
                || !target
                    .get_living_entity()
                    .is_some_and(LivingEntity::is_alive)
                || target.is_spectator()
                || target
                    .get_player()
                    .is_some_and(|p| p.is_creative() || !p.can_tick_in(world))
            {
                continue;
            }
            target.damage_with_context(
                target.as_ref(),
                damage,
                DamageType::FALLING_STALACTITE,
                Some(self.entity.pos.load()),
                Some(self),
                Some(self),
            );
        }
    }

    fn finish_spike(
        &self,
        world: &Arc<World>,
        pos: BlockPos,
        state: BlockStateId,
        fall: SpikeFall,
        landed: bool,
    ) {
        // Damage and spawn callbacks may move or discard the actor. Only the
        // successful removal may place the block or publish a drop.
        if !world.remove_entity_into(self, |claim| {
            if self.entity.block_pos.load() == pos
                && Arc::ptr_eq(world, &self.entity.world.load())
                && self.block_state_id.load() == state
            {
                claim();
            }
        }) || !Self::spike_enabled(world, state)
        {
            return;
        }
        let Some(cell) = world.get_block_state_id_if_loaded(&pos) else {
            return;
        };
        if landed && !fall.cancel_drop && Self::place_spike(world, pos, state, cell) {
            return;
        }
        let block = state.to_block();
        if !fall.cancel_drop {
            let Some(item) = Item::from_id(block.item_id) else {
                return;
            };
            if !fall.drop_item
                || !world.level_info.load().game_rules.entity_drops
                || !world.allows_entity(&EntityType::ITEM)
                || !world.try_drop_stack(&pos, ItemStack::new(1, item), || {
                    world.level_info.load().game_rules.entity_drops
                        && Self::spike_enabled(world, state)
                        && world.get_block_state_id_if_loaded(&pos) == Some(cell)
                })
            {
                return;
            }
        }
        if landed && !self.entity.is_silent() {
            let event = if block == &Block::ICICLE {
                WorldEvent::SoundIcicleLand
            } else if block == &Block::SULFUR_SPIKE {
                WorldEvent::SoundSulfurSpikeLand
            } else {
                WorldEvent::SoundPointedDripstoneLand
            };
            world.sync_world_event(event, pos, 0);
            for packet in Self::bedrock_impact(block, pos) {
                world.broadcast_to_chunk_bedrock(pos.chunk_position(), &packet);
            }
        }
    }

    fn bedrock_impact(block: &Block, pos: BlockPos) -> [CLevelEvent; 2] {
        let hash = BlockState::to_be_network_id(impact_tip(block)) as i32;
        [
            LevelEvent::ParticlesDestroyBlockNoSound,
            LevelEvent::SoundPointedDripstoneLand,
        ]
        .map(|event| CLevelEvent {
            event_id: VarInt(event as i32),
            // BDS uses integer block coordinates for both impact events.
            position: pos.0.to_f64().to_f32_lossy(),
            data: VarInt(hash),
        })
    }

    fn place_spike(
        world: &Arc<World>,
        pos: BlockPos,
        state: BlockStateId,
        cell: BlockStateId,
    ) -> bool {
        let (below, support) = world.get_block_and_state(&pos.down());
        if !can_replace_with_other_block(cell.to_block(), cell.to_state())
            || FallingBlock::can_fall_through(support, below)
            || !world.block_registry.can_place_at(
                None,
                Some(world),
                world.as_ref(),
                None,
                state.to_block(),
                state.to_state(),
                &pos,
                None,
                None,
            )
        {
            return false;
        }
        let (fluid, fluid_state) = World::fluid_state_from_block_state(cell);
        let placed = with_waterlogged(
            state,
            fluid_state.is_source && fluid.matches_type(&Fluid::WATER),
        );
        world
            .set_block_state_if(&pos, placed, BlockFlags::NOTIFY_ALL, |old| old == cell)
            .is_some()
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
        let state = self.block_state_id.load();
        if state.to_block().has_tag(&tag::Block::MINECRAFT_SPELEOTHEMS) {
            if !self.ticking_spike.swap(true, Ordering::Acquire) {
                self.tick_spike(caller, state);
                self.ticking_spike.store(false, Ordering::Release);
            }
            return;
        }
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
        } else if state.to_block().has_tag(&tag::Block::MINECRAFT_SPELEOTHEMS) {
            nbt.put_compound("BlockState", BlockStateCodec::state_to_nbt(state));
            self.spike.load().write(nbt);
        }
    }

    fn read_custom_nbt(&self, nbt: &NbtCompound) {
        if let Some(state) = nbt
            .get_compound("BlockState")
            .and_then(BlockStateCodec::state_from_nbt)
            && (BrushableBlock::supports(state.to_block())
                || state.to_block().has_tag(&tag::Block::MINECRAFT_SPELEOTHEMS))
        {
            if state.to_block().has_tag(&tag::Block::MINECRAFT_SPELEOTHEMS) {
                self.spike.store(SpikeFall::read(nbt));
            }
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
