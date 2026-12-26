use crate::{
    block::{
        blocks::fire::{FireBlockBase, fire::FireBlock},
        registry::BlockActionResult,
    },
    entity::player::{ItemUseSnapshot, Player},
    plugin::api::events::block::block_ignite::BlockIgniteEvent,
    world::{World, portal::nether::NetherPortal},
};
use rand::{RngExt, rng};
use sculith_data::{
    Block, BlockDirection, BlockStateId,
    block_properties::HorizontalAxis,
    dimension::Dimension,
    game_event::GameEvent,
    item::Item,
    item_stack::ItemStack,
    sound::{Sound, SoundCategory},
    tag::{self, Taggable},
};
use sculith_util::{GameMode, math::position::BlockPos};
use sculith_world::{tick::TickPriority, world::BlockFlags};
use std::sync::Arc;

pub struct Ignition;

impl Ignition {
    pub(super) fn use_from_player(
        item: &mut ItemStack,
        player: &Player,
        location: BlockPos,
        face: BlockDirection,
        block: &Block,
    ) -> BlockActionResult {
        let world = player.world();
        let Some(clicked) = world
            .get_block_state_id_if_loaded(&location)
            .filter(|id| id.to_block() == block)
        else {
            return BlockActionResult::Fail;
        };
        let ignited = Self::try_ignite_block(
            |world, pos, old, new| {
                if !Self::place_from_player(&world, player, (location, clicked), pos, old, new) {
                    return false;
                }
                Self::finish(&world, player, item, pos, pos == location);
                true
            },
            &world,
            location,
            location.offset(face.to_offset()),
            block,
        );
        if ignited {
            BlockActionResult::Success
        } else {
            BlockActionResult::Fail
        }
    }

    fn allow_ignite(
        world: &Arc<World>,
        player: &Player,
        pos: BlockPos,
        fire: &'static Block,
    ) -> bool {
        let Some(server) = world.server.upgrade() else {
            return false;
        };
        if !server.plugin_manager.has_handlers::<BlockIgniteEvent>() {
            return true;
        }
        ItemUseSnapshot::check_block_hook(world, player, |live| {
            let mut event = BlockIgniteEvent::new(pos, fire, Some(live));
            server.plugin_manager.fire_blocking(&server, &mut event);
            !event.cancelled
        })
    }

    fn place_from_player(
        world: &Arc<World>,
        player: &Player,
        (location, clicked): (BlockPos, BlockStateId),
        pos: BlockPos,
        old: BlockStateId,
        new: BlockStateId,
    ) -> bool {
        if !Arc::ptr_eq(world, &player.world()) || world.item_build_access(player, pos).is_none() {
            return false;
        }
        let regular = new.to_block() == &Block::FIRE;
        let frame = || {
            if regular
                && (world.dimension == Dimension::OVERWORLD
                    || world.dimension == Dimension::THE_NETHER)
            {
                NetherPortal::get_new_portal(world, &pos, HorizontalAxis::X)
            } else {
                None
            }
        };
        let before = frame();
        let fire = if new.to_block() == &Block::SOUL_FIRE {
            &Block::SOUL_FIRE
        } else {
            &Block::FIRE
        };
        if !Self::allow_ignite(world, player, pos, fire)
            || world.get_block_state_id_if_loaded(&location) != Some(clicked)
            || world.get_block_state_id_if_loaded(&pos) != Some(old)
        {
            return false;
        }
        // A hook must not turn a rejected portal into a fire, or vice versa.
        let after = frame();
        let shape = |p: &NetherPortal| (p.lower_corner(), p.axis(), p.width(), p.height());
        if before.as_ref().map(shape) != after.as_ref().map(shape) {
            return false;
        }
        if let Some(portal) = after {
            return portal.try_create_from_item(world, player, pos, old);
        }
        if pos != location {
            let kind = FireBlockBase::get_fire_type(world, &pos);
            if !FireBlockBase::can_place_at(world, &pos)
                || FireBlock.get_state_for_position(world, &kind, &pos) != new
            {
                return false;
            }
        }
        // FireBlock::placed would look up the frame again without player permissions.
        // Schedule its normal fire tick only once the guarded write succeeds.
        let flags = if regular {
            BlockFlags::NOTIFY_ALL | BlockFlags::SKIP_BLOCK_ADDED_CALLBACK
        } else {
            BlockFlags::NOTIFY_ALL
        };
        if !world.set_block_from_item(player, pos, old, new, flags) {
            return false;
        }
        if regular {
            world.schedule_block_tick(
                &Block::FIRE,
                pos,
                FireBlock::get_fire_tick_delay() as u8,
                TickPriority::Normal,
            );
        }
        true
    }

    fn finish(
        world: &Arc<World>,
        player: &Player,
        item: &mut ItemStack,
        pos: BlockPos,
        in_place: bool,
    ) {
        let mode = player.gamemode.load();
        if item.item == &Item::FIRE_CHARGE {
            let pitch = (rng().random::<f32>() - rng().random::<f32>()).mul_add(0.2, 1.0);
            world.play_sound_fine(
                Sound::ItemFirechargeUse,
                SoundCategory::Blocks,
                &pos.to_centered_f64(),
                1.0,
                pitch,
            );
            item.decrement_unless_creative(mode, 1);
        } else {
            let pitch = rng().random::<f32>().mul_add(0.4, 0.8);
            world.play_sound_raw_expect(
                player,
                Sound::ItemFlintandsteelUse as u16,
                SoundCategory::Blocks,
                &pos.to_centered_f64(),
                1.0,
                pitch,
            );
            if mode != GameMode::Creative {
                let _ = item.damage_item(1);
            }
        }
        let event = if in_place {
            GameEvent::BlockChange
        } else {
            GameEvent::BlockPlace
        };
        world.emit_game_event(event.name(), pos.to_f64());
    }

    /// Lights `block` at `location` itself if it can be lit (campfires, candles, candle
    /// cakes), otherwise places a fire block at `fire_pos`.
    pub fn ignite_block<F>(
        ignite_logic: F,
        world: &Arc<World>,
        location: BlockPos,
        fire_pos: BlockPos,
        block: &Block,
    ) -> bool
    where
        F: FnOnce(Arc<World>, BlockPos, BlockStateId),
    {
        Self::try_ignite_block(
            |world, pos, _, state| {
                ignite_logic(world, pos, state);
                true
            },
            world,
            location,
            fire_pos,
            block,
        )
    }

    /// Charge a player's hand only if the destination was actually changed.
    pub(crate) fn try_ignite_block<F>(
        ignite_logic: F,
        world: &Arc<World>,
        location: BlockPos,
        fire_pos: BlockPos,
        block: &Block,
    ) -> bool
    where
        F: FnOnce(Arc<World>, BlockPos, BlockStateId, BlockStateId) -> bool,
    {
        let fire_block = FireBlockBase::get_fire_type(world, &fire_pos);

        let state_id = world.get_block_state_id(&location);

        if let Some(new_state_id) = can_be_lit(block, state_id) {
            return ignite_logic(world.clone(), location, state_id, new_state_id);
        }

        let previous = world.get_block_state_id(&fire_pos);
        let state_id = FireBlock.get_state_for_position(world, &fire_block, &fire_pos);
        if FireBlockBase::can_place_at(world, &fire_pos) {
            return ignite_logic(world.clone(), fire_pos, previous, state_id);
        }

        false
    }
}

fn can_be_lit(block: &Block, state_id: BlockStateId) -> Option<BlockStateId> {
    // Vanilla only lights the clicked block itself for campfires, candles and candle cakes.
    // See `CampfireBlock::canLight`, `CandleBlock::canLight` and `CandleCakeBlock::canLight`.
    // Everything else that merely carries a `lit` property (furnaces, redstone lamps, copper
    // bulbs, ...) must fall through to placing a fire block instead.
    if !block.has_tag(&tag::Block::MINECRAFT_CAMPFIRES)
        && !block.has_tag(&tag::Block::MINECRAFT_CANDLES)
        && !block.has_tag(&tag::Block::MINECRAFT_CANDLE_CAKES)
    {
        return None;
    }

    let mut props = block.properties(state_id)?.to_props();

    if props
        .iter()
        .any(|p| matches!(p, sculith_data::Property::Waterlogged(true)))
    {
        return None;
    }

    let value = props.iter_mut().find_map(|p| match p {
        sculith_data::Property::Lit(lit) => Some(lit),
        _ => None,
    })?;
    if *value {
        return None;
    }

    *value = true;
    Some(block.from_properties(&props).to_state_id(block))
}
