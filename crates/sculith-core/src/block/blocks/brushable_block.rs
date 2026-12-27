use std::sync::Arc;

use sculith_data::attributes::Attributes;
use sculith_data::block_properties::SuspiciousSandLikeProperties;
use sculith_data::item::Item;
use sculith_data::sound::{Sound, SoundCategory};
use sculith_data::world::WorldEvent;
use sculith_data::{Block, BlockDirection, BlockId, BlockStateId};
use sculith_util::math::position::BlockPos;
use sculith_world::{tick::TickPriority, world::BlockFlags};

use crate::block::blocks::falling::FallingBlock;
use crate::block::entities::{
    BlockEntity,
    brushable_block::{BrushClock, BrushProgress, BrushableBlockBlockEntity},
};
use crate::block::{
    BlockBehaviour, BlockMetadata, GetStateForNeighborUpdateArgs, OnPlaceArgs, OnScheduledTickArgs,
    PlacedArgs,
};
use crate::entity::{
    EntityBase,
    falling::FallingEntity,
    player::{ItemUseSnapshot, Player, advancement::trigger::AdvancementTrigger},
};
use crate::plugin::api::events::{block::block_brush::BlockBrushEvent, world::LootGenerateEvent};
use crate::world::{World, loot::LootContextParameters};

pub struct BrushableBlock;

impl BlockMetadata for BrushableBlock {
    fn ids() -> Box<[BlockId]> {
        [BlockId::SUSPICIOUS_SAND, BlockId::SUSPICIOUS_GRAVEL].into()
    }
}

type Brusher<'a> = Option<(&'a Player, &'a ItemUseSnapshot)>;

struct DigSite<'a> {
    world: &'a Arc<World>,
    pos: &'a BlockPos,
    block: &'a Block,
    state: BlockStateId,
    actor: Arc<dyn BlockEntity>,
}

impl<'a> DigSite<'a> {
    fn at(world: &'a Arc<World>, pos: &'a BlockPos, block: &'a Block) -> Option<Self> {
        let state = world.get_block_state_id_if_loaded(pos)?;
        if state.to_block() != block || !BrushableBlock::supports(block) {
            return None;
        }
        let actor = world.get_block_entity(pos)?;
        Some(Self {
            world,
            pos,
            block,
            state,
            actor,
        })
    }

    fn still_current(&self, state: BlockStateId) -> bool {
        self.world.get_block_state_id_if_loaded(self.pos) == Some(state)
            && self
                .world
                .get_block_entity(self.pos)
                .is_some_and(|current| Arc::ptr_eq(&self.actor, &current))
    }

    fn allowed(&self, user: Brusher<'_>) -> bool {
        let Some(server) = self.world.server.upgrade() else {
            return false;
        };
        let item = if self.block.id == BlockId::SUSPICIOUS_GRAVEL {
            &Item::SUSPICIOUS_GRAVEL
        } else {
            &Item::SUSPICIOUS_SAND
        };
        if !server.content.item(&Item::BRUSH) || !server.content.item(item) {
            return false;
        }
        let Some((player, held)) = user else {
            return true;
        };
        if !player.may_apply_item_to_block(&held.stack, self.block)
            || self.world.item_build_access(player, *self.pos).is_none()
        {
            return false;
        }
        !server.plugin_manager.has_handlers::<BlockBrushEvent>()
            || ItemUseSnapshot::check_block_hook(self.world, player, |actor| {
                let mut event =
                    BlockBrushEvent::new(*self.pos, self.world.clone(), actor, held.stack.clone());
                server.plugin_manager.fire_blocking(&server, &mut event);
                !event.cancelled
            })
    }

    fn replace(&self, next: BlockStateId, user: Brusher<'_>) -> bool {
        if !self.still_current(self.state) {
            return false;
        }
        if let Some((player, held)) = user {
            if !held.unchanged(player)
                || !player.living_entity.is_alive()
                || !player.can_interact_with_block_at(self.pos, 0.0)
                || !player.may_apply_item_to_block(&held.stack, self.block)
                || self.world.item_build_access(player, *self.pos).is_none()
                || !self
                    .world
                    .get_player_by_uuid(player.gameprofile.id)
                    .is_some_and(|live| std::ptr::eq(live.as_ref(), player))
            {
                return false;
            }
            return next == self.state
                || self.world.set_block_from_item(
                    player,
                    *self.pos,
                    self.state,
                    next,
                    BlockFlags::NOTIFY_ALL,
                );
        }
        next == self.state
            || self
                .world
                .set_block_state_if(self.pos, next, BlockFlags::NOTIFY_ALL, |old| {
                    old == self.state
                })
                .is_some()
    }

    fn select_table(&self, original: String) -> Option<String> {
        let server = self.world.server.upgrade()?;
        if let Some(event) = server
            .plugin_manager
            .fire_blocking_lazy(&server, || LootGenerateEvent::new(original.clone()))
        {
            return (!event.cancelled).then_some(event.loot_table);
        }
        Some(original)
    }

    fn expose(&self, data: &mut BrushProgress, user: Brusher<'_>) -> bool {
        if let Some(table) = data.table.take() {
            let Some(loot) = self.world.get_loot_table(&table) else {
                return false;
            };
            let seed = if data.seed == 0 {
                rand::random()
            } else {
                data.seed
            };
            let params = LootContextParameters {
                world: Some(self.world),
                position: Some(self.pos.to_centered_f64()),
                this_entity: user.map(|(player, _)| player as &dyn EntityBase),
                luck: user.map_or(0.0, |(player, _)| {
                    player.living_entity.get_attribute_value(&Attributes::LUCK) as f32
                }),
                tool: user.map(|(_, held)| held.stack.clone()),
                ..Default::default()
            };
            // The content filter can omit a generated item. Do not consume the site's seed then.
            let Some(first) = loot
                .generate_loot_with_context(seed, &params)
                .into_iter()
                .next()
            else {
                return false;
            };
            data.item = Some(first);
            data.seed = 0;
        }
        // A placed block without a table or a saved stack is genuinely empty.
        data.item.as_ref().is_none_or(|item| {
            self.world
                .server
                .upgrade()
                .is_some_and(|server| server.content.item(item.item))
        })
    }

    fn record(
        &self,
        actor: &BrushableBlockBlockEntity,
        progress: BrushProgress,
        user: Brusher<'_>,
    ) -> bool {
        let mut props = SuspiciousSandLikeProperties::from_state_id(self.state);
        props.dusted = match progress.hits {
            0 => 0,
            1 | 2 => 1,
            3..=5 => 2,
            _ => 3,
        };
        let next = props.to_state_id(self.block);
        if !self.replace(next, user) || !self.still_current(next) {
            return false;
        }
        let active = progress.hits > 0;
        actor.commit(progress);
        if active {
            self.world.schedule_block_tick(
                self.state.to_block(),
                *self.pos,
                2,
                TickPriority::Normal,
            );
        }
        if self.state == next {
            self.world
                .add_block_entity_nbt(*self.pos, &self.world.block_entity_save_data(actor));
        } else {
            self.world.update_block_entity(&self.actor);
        }
        true
    }

    fn finish(
        &self,
        progress: BrushProgress,
        user: Brusher<'_>,
        unchanged: impl FnOnce() -> bool,
    ) -> bool {
        let gravel = self.block.id == BlockId::SUSPICIOUS_GRAVEL;
        let replacement = if gravel { &Block::GRAVEL } else { &Block::SAND };
        let commit = || unchanged() && self.replace(replacement.default_state.id, user);
        let success = if let Some(item) = progress.item {
            let side = progress
                .direction
                .and_then(BlockDirection::from_index)
                .unwrap_or(BlockDirection::Up);
            self.world
                .try_drop_stack(&self.pos.offset(side.to_offset()), item, commit)
        } else {
            commit()
        };
        if success {
            self.world.sync_world_event(
                WorldEvent::ParticlesAndSoundBrushBlockComplete,
                *self.pos,
                i32::from(self.state.as_u16()),
            );
            let sound = if gravel {
                Sound::ItemBrushBrushingGravelComplete
            } else {
                Sound::ItemBrushBrushingSandComplete
            };
            self.world
                .play_sound(sound, SoundCategory::Blocks, &self.pos.to_centered_f64());
        }
        success
    }

    fn decay(&self, actor: &BrushableBlockBlockEntity) {
        let mut progress = actor.progress();
        if progress.hits == 0 {
            return;
        }
        let now = self.world.get_world_age();
        if now < progress.clock.reset_at {
            self.world.schedule_block_tick(
                self.state.to_block(),
                *self.pos,
                2,
                TickPriority::Normal,
            );
            return;
        }
        progress.hits = (progress.hits - 2).max(0);
        if progress.hits == 0 {
            progress.direction = None;
            progress.clock = BrushClock::default();
        } else {
            progress.clock.reset_at = now.saturating_add(4);
        }
        self.record(actor, progress, None);
    }
}

impl BrushableBlock {
    pub(crate) const fn supports(block: &Block) -> bool {
        matches!(
            block.id,
            BlockId::SUSPICIOUS_SAND | BlockId::SUSPICIOUS_GRAVEL
        )
    }

    pub fn brush(world: &Arc<World>, pos: &BlockPos, block: &Block) {
        Self::stroke(world, pos, block, BlockDirection::Up, None);
    }

    /// A held brush pays durability only when this call actually completes the excavation.
    pub(crate) fn stroke(
        world: &Arc<World>,
        pos: &BlockPos,
        block: &Block,
        face: BlockDirection,
        user: Brusher<'_>,
    ) -> bool {
        let Some(site) = DigSite::at(world, pos, block) else {
            return false;
        };
        let Some(actor) = site
            .actor
            .as_any()
            .downcast_ref::<BrushableBlockBlockEntity>()
        else {
            return false;
        };
        let Some(_permit) = actor.reserve() else {
            return false;
        };
        let now = world.get_world_age();
        let original = actor.progress();
        let unchanged = || actor.still_matches(&original);
        let mut progress = original.clone();
        if !site.allowed(user) || !site.still_current(site.state) || !unchanged() {
            return false;
        }
        let reset_at = now.saturating_add(40);
        if now < progress.clock.cooldown_until {
            if progress.clock.reset_at < reset_at {
                progress.clock.reset_at = reset_at;
                site.record(actor, progress, user);
            }
            return false;
        }
        if let Some(key) = progress.table.take() {
            let Some(selected) = site.select_table(key) else {
                return false;
            };
            if !site.still_current(site.state) || !unchanged() {
                return false;
            }
            progress.table = Some(selected);
        }
        let table = progress.table.clone();
        if !site.expose(&mut progress, user) {
            return false;
        }
        progress.direction.get_or_insert(face.to_index());
        progress.clock.cooldown_until = now.saturating_add(10);
        progress.clock.reset_at = reset_at;
        progress.hits += 1;
        if progress.hits >= 10 {
            return site.finish(progress, user, unchanged);
        }
        if site.record(actor, progress, user) {
            if let (Some((player, _)), Some(loot_table_id)) = (user, table) {
                player.trigger_advancement(AdvancementTrigger::PlayerGeneratesContainerLoot {
                    loot_table_id,
                });
            }
            let sound = if block.id == BlockId::SUSPICIOUS_GRAVEL {
                Sound::ItemBrushBrushingGravel
            } else {
                Sound::ItemBrushBrushingSand
            };
            world.play_sound(sound, SoundCategory::Blocks, &pos.to_centered_f64());
        }
        false
    }
}

impl BlockBehaviour for BrushableBlock {
    fn on_place(&self, args: OnPlaceArgs<'_>) -> BlockStateId {
        args.block.default_state.id
    }

    fn placed(&self, args: PlacedArgs<'_>) {
        if args.world.get_block_entity(args.position).is_none() {
            args.world
                .add_block_entity(Arc::new(BrushableBlockBlockEntity::new(*args.position)));
        }
        FallingBlock::placed_with_delay(&args, 2);
    }

    fn get_state_for_neighbor_update(
        &self,
        args: GetStateForNeighborUpdateArgs<'_>,
    ) -> BlockStateId {
        FallingBlock::get_state_for_neighbor_update_with_delay(&args, 2)
    }

    fn on_scheduled_tick(&self, args: OnScheduledTickArgs<'_>) {
        if let Some(site) = DigSite::at(args.world, args.position, args.block)
            && let Some(actor) = site
                .actor
                .as_any()
                .downcast_ref::<BrushableBlockBlockEntity>()
        {
            let Some(_permit) = actor.reserve() else {
                args.world
                    .schedule_block_tick(args.block, *args.position, 2, TickPriority::Normal);
                return;
            };
            site.decay(actor);
        }
        let (block, state) = args.world.get_block_and_state(&args.position.down());
        if !FallingBlock::can_fall_through(state, block) || args.position.0.y < args.world.min_y {
            return;
        }
        let state = args.world.get_block_state(args.position);
        if state.id.to_block() == args.block {
            FallingEntity::replace_spawn(args.world, *args.position, state.id);
        }
    }
}
