use std::sync::{Arc, Mutex, atomic::Ordering};

use super::redstone::block_receives_redstone_power;
use crate::block::entities::{
    BlockEntity,
    command_block::{CommandBlockEntity, CommandBlockTiming, RepeatCountdown, RepeatWake},
};
use crate::command::CommandSender;
use crate::entity::EntityBase;
use crate::net::ClientPlatform;
use crate::{
    block::{
        BlockBehaviour, BlockMetadata, CanPlaceAtArgs, NormalUseArgs, OnNeighborUpdateArgs,
        OnPlaceArgs, OnScheduledTickArgs, PlacedArgs, registry::BlockActionResult,
    },
    server::Server,
    world::World,
};

use sculith_data::block_properties::{CommandBlockLikeProperties, Facing};
use sculith_data::{Block, BlockId, BlockState, BlockStateId, FacingExt, Rotation};

use sculith_protocol::bedrock::client::{
    CBlockActorData,
    container_open::{CContainerOpen, COMMAND_BLOCK_CONTAINER_TYPE, COMMAND_BLOCK_EDITOR_ID},
};
use sculith_util::{GameMode, PermissionLvl, math::position::BlockPos};
use sculith_world::tick::TickPriority;
use sculith_world::world::BlockFlags;
use tracing::warn;

pub struct CommandBlock;

#[derive(Clone, Copy)]
pub(crate) struct CommandBlockEdit<'a> {
    pub block: &'a Block,
    pub command: &'a str,
    pub conditional: bool,
    pub automatic: bool,
    pub track_output: bool,
    pub timing: Option<CommandBlockTiming>,
}

impl CommandBlock {
    pub(crate) const fn is_kind(id: BlockId) -> bool {
        matches!(
            id,
            BlockId::COMMAND_BLOCK
                | BlockId::CHAIN_COMMAND_BLOCK
                | BlockId::REPEATING_COMMAND_BLOCK
        )
    }

    pub(crate) fn apply_edit(
        world: &Arc<World>,
        pos: BlockPos,
        edit: CommandBlockEdit<'_>,
    ) -> bool {
        let Some(old_state) = world.get_block_state_id_if_loaded(&pos) else {
            return false;
        };
        let old_kind = Block::from_state_id(old_state).id;
        if !Self::is_kind(old_kind) {
            return false;
        }
        let Some(old_entity) = world.get_block_entity(&pos) else {
            return false;
        };
        let Some(old_entity) = old_entity.as_any().downcast_ref::<CommandBlockEntity>() else {
            return false;
        };

        let mut properties = CommandBlockLikeProperties::from_state_id(old_state);
        properties.conditional = edit.conditional;
        let state = properties.to_state_id(edit.block);
        if state != old_state
            && world
                .set_block_state_if(
                    &pos,
                    state,
                    BlockFlags::NOTIFY_ALL | BlockFlags::SKIP_BLOCK_ADDED_CALLBACK,
                    |current| current == old_state,
                )
                .is_none()
        {
            return false;
        }

        let command = edit.command.strip_prefix('/').unwrap_or(edit.command);
        let powered = old_entity.powered.load(Ordering::Relaxed);
        let timing = edit.timing.unwrap_or(old_entity.timing);
        let repeating = edit.block.id == BlockId::REPEATING_COMMAND_BLOCK;
        let active = edit.automatic || powered;
        let delayed_repeat = repeating && timing.has_delay();
        let disarming_delay = repeating && old_entity.timing.has_delay() && !active;
        let countdown = if delayed_repeat && active {
            Self::edited_countdown(
                world,
                timing,
                (old_kind == BlockId::REPEATING_COMMAND_BLOCK).then_some(old_entity),
            )
        } else {
            RepeatCountdown::default()
        };
        let block_entity = Arc::new(CommandBlockEntity {
            position: pos,
            powered: powered.into(),
            condition_met: (!disarming_delay && old_entity.condition_met.load(Ordering::Relaxed))
                .into(),
            auto: edit.automatic.into(),
            dirty: old_entity.dirty.load(Ordering::Relaxed).into(),
            command: Mutex::new(command.to_owned()),
            last_output: Mutex::new(
                old_entity
                    .last_output
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone(),
            ),
            track_output: edit.track_output.into(),
            success_count: 0u32.into(),
            timing,
            repeat_countdown: Mutex::new(countdown),
        });
        let scheduled = edit.block.id != BlockId::CHAIN_COMMAND_BLOCK
            && (edit.automatic || (powered && edit.block.id == BlockId::REPEATING_COMMAND_BLOCK));
        if scheduled {
            Self::mark_condition_met(world, &block_entity, &pos);
        }
        world.add_block_entity(block_entity);
        if scheduled {
            if delayed_repeat {
                world.level.ensure_repeating_command_block_ready(pos);
            } else {
                Self::schedule_tick(world, edit.block, pos);
            }
        }
        true
    }

    fn schedule_tick(world: &World, block: &Block, position: BlockPos) {
        // The scheduler advances its cursor before running ready ticks.
        // Slot zero is the next simulation tick.
        let delay = u8::from(block.id != BlockId::REPEATING_COMMAND_BLOCK);
        world.schedule_block_tick(block, position, delay, TickPriority::Normal);
    }

    fn continue_repeating(world: &World, position: &BlockPos) {
        if world.get_block(position).id != BlockId::REPEATING_COMMAND_BLOCK {
            return;
        }
        // The command or chain may have edited this block's data while executing.
        let Some(entity) = world.get_block_entity(position) else {
            return;
        };
        let Some(command) = entity.as_any().downcast_ref::<CommandBlockEntity>() else {
            return;
        };
        if command.is_active() && (!command.timing.has_delay() || command.countdown().is_armed()) {
            world.level.continue_repeating_command_block_tick(*position);
        }
    }

    fn edited_countdown(
        world: &World,
        timing: CommandBlockTiming,
        previous: Option<&CommandBlockEntity>,
    ) -> RepeatCountdown {
        if let Some(previous) = previous.filter(|p| p.timing == timing && p.is_active()) {
            let countdown = previous.countdown();
            if countdown.is_armed() {
                return countdown;
            }
        }
        RepeatCountdown::start(timing, world.command_block_tick())
    }

    pub(crate) fn restore_repeating_tick(world: &World, command: &CommandBlockEntity) {
        let pos = command.position;
        if !command.timing.has_delay()
            || world.get_block(&pos).id != BlockId::REPEATING_COMMAND_BLOCK
        {
            return;
        }
        if !command.is_active() {
            if command.countdown().is_armed() {
                command.set_countdown(RepeatCountdown::default());
                world.persist_command_block_countdown(command);
            }
            return;
        }
        if !command.countdown().is_armed() {
            Self::mark_condition_met(world, command, &pos);
            command.set_countdown(RepeatCountdown::start(
                command.timing,
                world.command_block_tick(),
            ));
            world.persist_command_block_countdown(command);
        }
        world.level.ensure_repeating_command_block_ready(pos);
    }

    fn get_relative_facing(
        world: &World,
        pos: &BlockPos,
        dir: Facing,
    ) -> Option<(BlockPos, CommandBlockLikeProperties)> {
        let target_pos = pos.offset(dir.to_block_direction().to_offset());
        let (block, state_id) = world.get_block_and_state_id(&target_pos);
        if !Self::is_kind(block.id) {
            return None;
        }

        let props = CommandBlockLikeProperties::from_state_id(state_id);

        Some((target_pos, props))
    }

    /// Equivalent to vanilla `CommandBlockEntity.markConditionMet()`. Conditional
    /// command blocks inspect the command block behind their own facing direction.
    fn conditions_met(world: &World, pos: &BlockPos) -> bool {
        let (_block, state_id) = world.get_block_and_state_id(pos);
        let props = CommandBlockLikeProperties::from_state_id(state_id);

        if !props.conditional {
            return true;
        }

        let Some(before) = Self::get_relative_facing(world, pos, props.facing.opposite()) else {
            return false;
        };
        let Some(before_entity) = world.get_block_entity(&before.0) else {
            warn!("Command block has no matching entity");
            return false;
        };
        let Some(command_entity) = before_entity.as_any().downcast_ref::<CommandBlockEntity>()
        else {
            warn!("Block entity at {} is not a command block", before.0);
            return false;
        };

        command_entity.success_count.load(Ordering::Relaxed) > 0
    }

    fn mark_condition_met(
        world: &World,
        command_block: &CommandBlockEntity,
        pos: &BlockPos,
    ) -> bool {
        let condition_met = Self::conditions_met(world, pos);
        command_block
            .condition_met
            .store(condition_met, Ordering::Release);
        condition_met
    }

    pub(crate) fn on_entity_loaded(
        world: &World,
        command_block: &CommandBlockEntity,
        pos: &BlockPos,
        previous: Option<&CommandBlockEntity>,
    ) {
        let block = world.get_block(pos);
        if block.id == BlockId::REPEATING_COMMAND_BLOCK && command_block.timing.has_delay() {
            let countdown = if command_block.is_active() {
                Self::edited_countdown(world, command_block.timing, previous)
            } else {
                RepeatCountdown::default()
            };
            command_block.set_countdown(countdown);
            if world.persist_command_block_countdown(command_block) && countdown.is_armed() {
                world.level.ensure_repeating_command_block_ready(*pos);
            }
            return;
        }

        if block.id == BlockId::REPEATING_COMMAND_BLOCK
            && !command_block.is_active()
            && previous.is_some_and(|prev| prev.timing.has_delay())
        {
            // A queued delayed wake can still arrive after the edit changes its timing to zero.
            command_block.condition_met.store(false, Ordering::Release);
            world.persist_command_block_countdown(command_block);
        }

        // The ordinary Java path schedules an unpowered, newly automatic non-chain block.
        let previous_auto = previous.is_some_and(|prev| prev.auto.load(Ordering::Relaxed));
        if previous_auto
            || !command_block.auto.load(Ordering::Relaxed)
            || command_block.powered.load(Ordering::Relaxed)
        {
            return;
        }
        if !matches!(
            block.id,
            BlockId::COMMAND_BLOCK | BlockId::REPEATING_COMMAND_BLOCK
        ) {
            return;
        }
        Self::mark_condition_met(world, command_block, pos);
        Self::schedule_tick(world, block, *pos);
    }

    /// Mirrors vanilla CommandBlock.setPoweredAndUpdate: only a power edge mutates
    /// the powered state, and a REDSTONE-mode rising edge records the condition and
    /// schedules execution one tick later. Chain/automatic blocks do not schedule
    /// themselves from the edge.
    fn update(
        world: &World,
        block: &Block,
        command_block: &CommandBlockEntity,
        pos: &BlockPos,
        powered: bool,
    ) {
        let was_powered = command_block.powered.swap(powered, Ordering::Relaxed);
        if was_powered == powered {
            return;
        }

        if block.id == BlockId::REPEATING_COMMAND_BLOCK && command_block.timing.has_delay() {
            if !command_block.auto.load(Ordering::Relaxed) {
                let countdown = if powered {
                    Self::mark_condition_met(world, command_block, pos);
                    RepeatCountdown::start(command_block.timing, world.command_block_tick())
                } else {
                    RepeatCountdown::default()
                };
                command_block.set_countdown(countdown);
                if world.persist_command_block_countdown(command_block) && countdown.is_armed() {
                    world.level.ensure_repeating_command_block_ready(*pos);
                }
            }
            return;
        }
        if !powered
            || command_block.auto.load(Ordering::Relaxed)
            || block.id == Block::CHAIN_COMMAND_BLOCK.id
        {
            return;
        }

        Self::mark_condition_met(world, command_block, pos);
        Self::schedule_tick(world, block, *pos);
    }

    fn execute(
        server: &Arc<Server>,
        world: Arc<World>,
        block_entity: Arc<dyn BlockEntity>,
        command: &str,
    ) {
        let command_blocks_work = { world.level_info.load().game_rules.command_blocks_work };
        if !command_blocks_work {
            return;
        }

        let Ok(command_entity) = Arc::downcast::<CommandBlockEntity>(block_entity) else {
            warn!("Failed to downcast block entity to CommandBlockEntity");
            return;
        };

        command_entity.success_count.store(0, Ordering::Release);
        if !command.is_empty() {
            let source = CommandSender::CommandBlock(command_entity, world).into_source(server);

            server
                .command_dispatcher
                .load()
                .handle_command(&source, command);
        }
    }

    fn chain_execute(server: &Arc<Server>, world: &Arc<World>, start: BlockPos) {
        let mut i = u16::MAX;
        let mut pos = start;

        while i > 0 {
            let command_blocks_work = { world.level_info.load().game_rules.command_blocks_work };
            if !command_blocks_work {
                return;
            }
            let (block, state_id) = world.get_block_and_state_id(&pos);

            if block.id != Block::CHAIN_COMMAND_BLOCK.id {
                break;
            }
            let Some(block_entity) = world.get_block_entity(&pos) else {
                warn!("Missing command block entity");
                break;
            };

            let Some(command_entity) = block_entity.as_any().downcast_ref::<CommandBlockEntity>()
            else {
                warn!("Block entity at {} is not a command block", pos);
                break;
            };
            let powered = command_entity.powered.load(Ordering::Relaxed);
            let auto = command_entity.auto.load(Ordering::Relaxed);
            let props = CommandBlockLikeProperties::from_state_id(state_id);

            if powered || auto {
                let condition_met = Self::mark_condition_met(world, command_entity, &pos);
                if condition_met {
                    let command = command_entity
                        .command
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .clone();
                    let Some(entity) = world.get_block_entity(&pos) else {
                        warn!("Command block entity disappeared during execution");
                        break;
                    };
                    Self::execute(server, world.clone(), entity, &command);
                } else if props.conditional {
                    command_entity.success_count.store(0, Ordering::Release);
                }
            }

            // Vanilla follows each chain block's own FACING, allowing chains to turn.
            pos = pos.offset(props.facing.to_block_direction().to_offset());

            i -= 1;
            if i == 0 {
                warn!(
                    "Command block chain executed {} times (the maximum)!",
                    u16::MAX
                );
            }
        }
    }
}

impl BlockMetadata for CommandBlock {
    fn ids() -> Box<[BlockId]> {
        [
            BlockId::COMMAND_BLOCK,
            BlockId::CHAIN_COMMAND_BLOCK,
            BlockId::REPEATING_COMMAND_BLOCK,
        ]
        .into()
    }
}

impl BlockBehaviour for CommandBlock {
    fn on_place(&self, args: OnPlaceArgs<'_>) -> BlockStateId {
        let mut props = CommandBlockLikeProperties::default(args.block);
        props.facing = args.player.get_entity().get_facing().opposite();
        props.to_state_id(args.block)
    }

    fn normal_use(&self, args: NormalUseArgs<'_>) -> BlockActionResult {
        if args.player.permission_lvl.load() < PermissionLvl::Two {
            return BlockActionResult::Pass;
        }
        let Some(block_entity) = args.world.get_block_entity(args.position) else {
            return BlockActionResult::Pass;
        };
        if let ClientPlatform::Bedrock(client) = args.player.client.as_ref() {
            if !args.player.can_use_game_master_blocks() {
                return BlockActionResult::Pass;
            }
            let state = args.world.get_block_state_id(args.position);
            let Some(actor) = block_entity.bedrock_block_actor_data(state) else {
                return BlockActionResult::Pass;
            };
            client.try_enqueue_client_packet(&CBlockActorData::new(*args.position, actor));
            client.try_enqueue_client_packet(&CContainerOpen {
                container_id: COMMAND_BLOCK_EDITOR_ID,
                container_type: COMMAND_BLOCK_CONTAINER_TYPE,
                position: *args.position,
                target_entity_id: (-1i64).into(),
            });
        } else {
            args.world.update_block_entity(&block_entity);
        }
        BlockActionResult::SuccessServer
    }

    fn on_neighbor_update(&self, args: OnNeighborUpdateArgs<'_>) {
        {
            let command_blocks_work =
                { args.world.level_info.load().game_rules.command_blocks_work };
            if let Some(block_entity) = args.world.get_block_entity(args.position) {
                if block_entity.resource_location() != CommandBlockEntity::ID {
                    return;
                }
                let Some(command_entity) =
                    block_entity.as_any().downcast_ref::<CommandBlockEntity>()
                else {
                    warn!("Block entity at {} is not a command block", args.position);
                    return;
                };

                let delayed_repeat = args.block.id == BlockId::REPEATING_COMMAND_BLOCK
                    && command_entity.timing.has_delay();
                if !command_blocks_work && !delayed_repeat {
                    return;
                }

                Self::update(
                    args.world,
                    args.block,
                    command_entity,
                    args.position,
                    block_receives_redstone_power(args.world, args.position),
                );
            }
        }
    }

    fn on_scheduled_tick(&self, args: OnScheduledTickArgs<'_>) {
        let command_blocks_work = { args.world.level_info.load().game_rules.command_blocks_work };
        let (block, state_id) = args.world.get_block_and_state_id(args.position);
        if block.id != args.block.id {
            return;
        }
        let Some(block_entity) = args.world.get_block_entity(args.position) else {
            return;
        };
        if block_entity.resource_location() != CommandBlockEntity::ID {
            return;
        }

        let Some(command_entity) = block_entity.as_any().downcast_ref::<CommandBlockEntity>()
        else {
            warn!("Block entity at {} is not a command block", args.position);
            return;
        };
        let delayed_repeat =
            block.id == BlockId::REPEATING_COMMAND_BLOCK && command_entity.timing.has_delay();
        if !command_blocks_work {
            if delayed_repeat {
                Self::continue_repeating(args.world, args.position);
            }
            return;
        }
        if delayed_repeat {
            match command_entity.advance_repeat(args.world.command_block_tick()) {
                RepeatWake::Idle => {
                    args.world.persist_command_block_countdown(command_entity);
                    return;
                }
                RepeatWake::Waiting => {
                    if args.world.persist_command_block_countdown(command_entity) {
                        args.world
                            .level
                            .continue_repeating_command_block_tick(*args.position);
                    }
                    return;
                }
                RepeatWake::Due => {}
            }
        }
        let Some(server) = args.world.server.upgrade() else {
            return;
        };

        let props = CommandBlockLikeProperties::from_state_id(state_id);
        let was_condition_met = command_entity.condition_met.load(Ordering::Acquire);

        let should_execute = if delayed_repeat {
            let condition_met = Self::mark_condition_met(args.world, command_entity, args.position);
            if !args.world.persist_command_block_countdown(command_entity) {
                return;
            }
            condition_met
        } else if block == &Block::REPEATING_COMMAND_BLOCK {
            // Vanilla computes the next condition before using the condition captured
            // for this tick.
            Self::mark_condition_met(args.world, command_entity, args.position);
            was_condition_met
        } else if block == &Block::COMMAND_BLOCK {
            was_condition_met
        } else {
            // Sequence command blocks execute only as part of a chain.
            false
        };

        if should_execute {
            let command = command_entity
                .command
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            let world = args.world.clone();
            let position = *args.position;
            let facing = props.facing;
            Self::execute(&server, world.clone(), block_entity.clone(), &command);
            Self::chain_execute(
                &server,
                &world,
                position.offset(facing.to_block_direction().to_offset()),
            );
        } else if props.conditional {
            command_entity.success_count.store(0, Ordering::Release);
        }

        if block.id == BlockId::REPEATING_COMMAND_BLOCK {
            Self::continue_repeating(args.world, args.position);
        }

        args.world
            .update_neighbour_for_output_signal(args.position, block);
    }

    fn can_place_at(&self, args: CanPlaceAtArgs<'_>) -> bool {
        if let Some(player) = args.player
            && player.gamemode.load() == GameMode::Creative
        {
            return true;
        }

        false
    }

    fn placed(&self, args: PlacedArgs<'_>) {
        let send_command_feedback = args
            .world
            .level_info
            .load()
            .game_rules
            .send_command_feedback;

        let command_entity = if let Some(block_entity) = args.world.get_block_entity(args.position)
            && let Ok(existing) = Arc::downcast::<CommandBlockEntity>(block_entity)
        {
            existing
                .track_output
                .store(send_command_feedback, Ordering::Relaxed);
            if args.block.id == Block::CHAIN_COMMAND_BLOCK.id {
                existing.auto.store(true, Ordering::Relaxed);
            }
            existing
        } else {
            let entity = Arc::new(CommandBlockEntity::new(
                *args.position,
                send_command_feedback,
                args.block.id == Block::CHAIN_COMMAND_BLOCK.id,
            ));
            args.world.add_block_entity(entity.clone());
            entity
        };

        if args.world.level_info.load().game_rules.command_blocks_work {
            Self::update(
                args.world,
                args.block,
                &command_entity,
                args.position,
                block_receives_redstone_power(args.world, args.position),
            );
        }
    }

    fn get_comparator_output(&self, args: crate::block::GetComparatorOutputArgs<'_>) -> Option<u8> {
        {
            let entity = args.world.get_block_entity(args.position);

            entity.map_or_else(
                || {
                    warn!("Command block is missing its corresponding block entity");
                    None
                },
                |entity| {
                    let command_block_entity: Option<&CommandBlockEntity> =
                        entity.as_any().downcast_ref();
                    command_block_entity.map(|e| e.success_count.load(Ordering::Acquire) as u8)
                },
            )
        }
    }

    fn rotate(
        &self,
        block: &Block,
        state_id: BlockStateId,
        rotation: Rotation,
    ) -> &'static BlockState {
        let mut props = CommandBlockLikeProperties::from_state_id(state_id);
        props.facing = rotation
            .rotate(props.facing.to_block_direction())
            .to_facing();
        BlockState::from_id(props.to_state_id(block))
    }
}
