use std::sync::{Arc, Mutex, atomic::Ordering};

use super::redstone::block_receives_redstone_power;
use crate::block::entities::{
    BlockEntity,
    command_block::{
        CommandBlockEntity, CommandBlockTiming, MAX_CHAIN_STEPS, PendingCommands, PendingWake,
        RepeatCountdown, RepeatWake,
    },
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
    world::{World, with_registry_reuse_scope},
};

use sculith_data::block_properties::{CommandBlockLikeProperties, Facing};
use sculith_data::{Block, BlockId, BlockState, BlockStateId, FacingExt, Rotation};

use sculith_protocol::bedrock::client::{
    CBlockActorData,
    container_open::{CContainerOpen, COMMAND_BLOCK_CONTAINER_TYPE, COMMAND_BLOCK_EDITOR_ID},
};
use sculith_protocol::{codec::var_int::VarInt, java::client::play::CBlockEntityData};
use sculith_util::{GameMode, PermissionLvl, math::position::BlockPos};
use sculith_world::tick::TickPriority;
use sculith_world::world::BlockFlags;
use tracing::warn;

pub struct CommandBlock;

#[derive(Clone, Copy)]
pub(crate) struct CommandBlockEdit<'a> {
    pub block: &'static Block,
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
        let Some(old_actor) = world.get_block_entity(&pos) else {
            return false;
        };
        let Some(old_entity) = old_actor.as_any().downcast_ref::<CommandBlockEntity>() else {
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
        if state == old_state
            && timing.has_delay()
            && timing == old_entity.timing
            && edit.automatic == old_entity.auto.load(Ordering::Relaxed)
        {
            old_entity.set_command_text(command);
            old_entity.set_track_output(edit.track_output);
            old_entity.success_count.store(0, Ordering::Release);
            world.update_block_entity(&old_actor);
            return true;
        }
        let repeating = edit.block.id == BlockId::REPEATING_COMMAND_BLOCK;
        let active = edit.automatic || powered;
        let delayed_repeat = repeating && timing.has_delay();
        let manual_impulse = edit.block.id == BlockId::COMMAND_BLOCK && !edit.automatic;
        let disarming_delay =
            old_entity.timing.has_delay() && (!active || (manual_impulse && !timing.has_delay()));
        let previous = (old_kind == edit.block.id).then_some(old_entity);
        let countdown = if delayed_repeat && active {
            Self::edited_countdown(world, timing, previous)
        } else {
            RepeatCountdown::default()
        };
        let pending = Self::edited_pending(world, edit.block.id, timing, active, previous);
        let pending_armed = pending.has_impulse() || pending.has_chain();
        let block_entity = Arc::new(CommandBlockEntity {
            position: pos,
            powered: powered.into(),
            condition_met: (!disarming_delay && old_entity.condition_met.load(Ordering::Relaxed))
                .into(),
            auto: edit.automatic.into(),
            dirty: old_entity.dirty.load(Ordering::Relaxed).into(),
            command: Mutex::new(command.to_owned()),
            last_output: Mutex::new(if edit.track_output {
                old_entity.output_snapshot().1
            } else {
                String::new()
            }),
            track_output: edit.track_output.into(),
            success_count: 0u32.into(),
            timing,
            repeat_countdown: Mutex::new(countdown),
            pending: Mutex::new(pending),
        });
        let schedule_legacy = !timing.has_delay()
            && edit.block.id != BlockId::CHAIN_COMMAND_BLOCK
            && (edit.automatic || (powered && repeating));
        if schedule_legacy || (delayed_repeat && active) {
            Self::mark_condition_met(world, &block_entity, &pos);
        }
        world.add_block_entity(block_entity);
        if delayed_repeat && active {
            world.level.ensure_repeating_command_block_ready(pos);
        } else if pending_armed {
            world.level.ensure_command_block_ready(edit.block, pos);
        } else if schedule_legacy {
            Self::schedule_tick(world, edit.block, pos);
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

    fn edited_pending(
        world: &World,
        kind: BlockId,
        timing: CommandBlockTiming,
        active: bool,
        previous: Option<&CommandBlockEntity>,
    ) -> PendingCommands {
        if !timing.has_delay()
            || !active
            || !matches!(kind, BlockId::COMMAND_BLOCK | BlockId::CHAIN_COMMAND_BLOCK)
        {
            return PendingCommands::empty();
        }
        if let Some(previous) =
            previous.filter(|p| p.timing.delay() == timing.delay() && p.is_active())
        {
            return previous.pending_commands().clone();
        }
        if kind == BlockId::COMMAND_BLOCK {
            PendingCommands::impulse(timing.delay(), world.command_block_tick())
        } else {
            PendingCommands::empty()
        }
    }

    fn pending_for(command: &CommandBlockEntity, kind: BlockId) -> bool {
        let pending = command.pending_commands();
        match kind {
            BlockId::COMMAND_BLOCK => pending.has_impulse(),
            BlockId::CHAIN_COMMAND_BLOCK => pending.has_chain(),
            _ => false,
        }
    }

    pub(crate) fn restore_scheduled_tick(world: &World, command: &CommandBlockEntity) {
        if !command.timing.has_delay() {
            return;
        }
        let pos = command.position;
        let block = world.get_block(&pos);
        if block.id != BlockId::REPEATING_COMMAND_BLOCK {
            if Self::pending_for(command, block.id) {
                if command.is_active() {
                    world.level.ensure_command_block_ready(block, pos);
                } else {
                    *command.pending_commands() = PendingCommands::empty();
                    world.persist_command_block_timers(command);
                }
            }
            return;
        }
        if !command.is_active() {
            if command.countdown().is_armed() {
                command.set_countdown(RepeatCountdown::default());
                world.persist_command_block_timers(command);
            }
            return;
        }
        if !command.countdown().is_armed() {
            Self::mark_condition_met(world, command, &pos);
            command.set_countdown(RepeatCountdown::start(
                command.timing,
                world.command_block_tick(),
            ));
            world.persist_command_block_timers(command);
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
            if world.persist_command_block_timers(command_block) && countdown.is_armed() {
                world.level.ensure_repeating_command_block_ready(*pos);
            }
            return;
        }

        if command_block.timing.has_delay() {
            *command_block.pending_commands() = Self::edited_pending(
                world,
                block.id,
                command_block.timing,
                command_block.is_active(),
                previous,
            );
            if world.persist_command_block_timers(command_block)
                && Self::pending_for(command_block, block.id)
            {
                world.level.ensure_command_block_ready(block, *pos);
            }
            return;
        }

        let manual_impulse =
            block.id == BlockId::COMMAND_BLOCK && !command_block.auto.load(Ordering::Relaxed);
        if matches!(
            block.id,
            BlockId::COMMAND_BLOCK | BlockId::REPEATING_COMMAND_BLOCK
        ) && (!command_block.is_active() || manual_impulse)
            && previous.is_some_and(|prev| prev.timing.has_delay())
        {
            // A queued delayed wake can still arrive after the edit changes its timing to zero.
            command_block.condition_met.store(false, Ordering::Release);
            world.persist_command_block_timers(command_block);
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
                if world.persist_command_block_timers(command_block) && countdown.is_armed() {
                    world.level.ensure_repeating_command_block_ready(*pos);
                }
            }
            return;
        }
        if command_block.timing.has_delay() {
            if !command_block.auto.load(Ordering::Relaxed) {
                let start_impulse = powered && block.id == BlockId::COMMAND_BLOCK;
                if start_impulse {
                    *command_block.pending_commands() = PendingCommands::impulse(
                        command_block.timing.delay(),
                        world.command_block_tick(),
                    );
                } else if !powered {
                    *command_block.pending_commands() = PendingCommands::empty();
                }
                if world.persist_command_block_timers(command_block) && start_impulse {
                    world
                        .level
                        .ensure_command_block_ready(&Block::COMMAND_BLOCK, *pos);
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

            let dispatch = || {
                server
                    .command_dispatcher
                    .load()
                    .handle_command(&source, command);
            };
            if server.plugin_manager.try_without_native_code().is_some() {
                crate::net::bedrock::with_command_spawns(|| with_registry_reuse_scope(dispatch));
            } else {
                dispatch();
            }
        }
    }

    fn execute_current_command(
        server: &Arc<Server>,
        world: &Arc<World>,
        block_entity: &Arc<dyn BlockEntity>,
        command_entity: &CommandBlockEntity,
    ) {
        let previous = command_entity.success_count.load(Ordering::Acquire);
        let command = command_entity
            .command
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let dispatch_started =
            (tracing::enabled!(target: "sculith::benchmark", tracing::Level::TRACE)
                && !command.is_empty())
            .then(std::time::Instant::now);
        Self::execute(server, world.clone(), block_entity.clone(), &command);
        let success_count = command_entity.success_count.load(Ordering::Acquire);
        if let Some(start) = dispatch_started {
            let dispatch_ns = u64::try_from(start.elapsed().as_nanos()).unwrap_or(u64::MAX);
            let position = command_entity.position.0;
            tracing::trace!(
                target: "sculith::benchmark",
                "SCULITH_BENCH_COMMAND_WAVE world={} command_block_tick={} x={} y={} z={} success_count={} dispatch_ns={}",
                world.uuid,
                world.command_block_tick(),
                position.x,
                position.y,
                position.z,
                success_count.cast_signed(),
                dispatch_ns,
            );
        }
        if success_count != previous {
            world.persist_command_block_timers(command_entity);
        }
    }

    fn clear_success(world: &World, command: &CommandBlockEntity) {
        if command.success_count.swap(0, Ordering::AcqRel) != 0 {
            world.persist_command_block_timers(command);
        }
    }

    fn chain_execute(
        server: &Arc<Server>,
        world: &Arc<World>,
        start: BlockPos,
        mut remaining: u16,
    ) {
        let mut pos = start;
        while remaining != 0 {
            if !world.level_info.load().game_rules.command_blocks_work {
                return;
            }

            let (block, state_id) = world.get_block_and_state_id(&pos);
            if block.id != BlockId::CHAIN_COMMAND_BLOCK {
                return;
            }

            let Some(block_entity) = world.get_block_entity(&pos) else {
                warn!("Missing command block entity");
                return;
            };
            let Some(command_entity) = block_entity.as_any().downcast_ref::<CommandBlockEntity>()
            else {
                warn!("Block entity at {} is not a command block", pos);
                return;
            };
            let props = CommandBlockLikeProperties::from_state_id(state_id);
            remaining -= 1;

            if command_entity.is_active() {
                if command_entity.timing.has_delay() {
                    let queued = command_entity.pending_commands().enqueue_chain(
                        command_entity.timing.delay(),
                        world.command_block_tick(),
                        remaining,
                    );
                    if !queued {
                        warn!(position = %pos, "Command block chain reached its pending activation limit");
                    } else if world.persist_command_block_timers(command_entity) {
                        world.level.ensure_command_block_ready(block, pos);
                    }
                    return;
                }
                if Self::mark_condition_met(world, command_entity, &pos) {
                    Self::execute_current_command(server, world, &block_entity, command_entity);
                } else if props.conditional {
                    Self::clear_success(world, command_entity);
                }
            }

            pos = pos.offset(props.facing.to_block_direction().to_offset());
        }

        warn!("Command block chain reached its length limit of {MAX_CHAIN_STEPS}");
    }

    fn tick_pending_command(
        world: &Arc<World>,
        block: &'static Block,
        pos: &BlockPos,
        state_id: BlockStateId,
        block_entity: &Arc<dyn BlockEntity>,
        command: &CommandBlockEntity,
    ) {
        if !Self::pending_for(command, block.id) {
            return;
        }
        let wake = {
            let mut pending = command.pending_commands();
            if command.is_active() {
                pending.wake(world.command_block_tick())
            } else {
                *pending = PendingCommands::empty();
                PendingWake::Idle
            }
        };
        if !world.persist_command_block_timers(command) {
            return;
        }
        if Self::pending_for(command, block.id) {
            world.level.continue_command_block_tick(block, *pos);
        }

        let steps = match wake {
            PendingWake::Impulse => MAX_CHAIN_STEPS,
            PendingWake::Chain(steps) => steps,
            PendingWake::Idle | PendingWake::Waiting => return,
        };
        let Some(server) = world.server.upgrade() else {
            return;
        };

        let props = CommandBlockLikeProperties::from_state_id(state_id);
        let condition_met = Self::mark_condition_met(world, command, pos);
        if condition_met {
            Self::execute_current_command(&server, world, block_entity, command);
        } else if props.conditional {
            Self::clear_success(world, command);
        }
        if condition_met || block.id == BlockId::CHAIN_COMMAND_BLOCK {
            Self::chain_execute(
                &server,
                world,
                pos.offset(props.facing.to_block_direction().to_offset()),
                steps,
            );
        }
        world.update_neighbour_for_output_signal(pos, block);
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
        } else if let Some(nbt) = block_entity.chunk_data_nbt() {
            // The editor waits for this data. Only the operator who opened it may read the
            // command, so it never travels with the chunk or its block updates.
            args.player.try_send_client_packet(&CBlockEntityData::new(
                *args.position,
                VarInt(block_entity.get_id() as i32),
                sculith_nbt::Nbt::from(nbt).write_unnamed().as_ref().into(),
            ));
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

                if !command_blocks_work && !command_entity.timing.has_delay() {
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
            } else if command_entity.timing.has_delay()
                && Self::pending_for(command_entity, block.id)
            {
                args.world
                    .level
                    .continue_command_block_tick(block, *args.position);
            }
            return;
        }
        if !delayed_repeat && command_entity.timing.has_delay() {
            Self::tick_pending_command(
                args.world,
                block,
                args.position,
                state_id,
                &block_entity,
                command_entity,
            );
            return;
        }

        if delayed_repeat {
            match command_entity.advance_repeat(args.world.command_block_tick()) {
                RepeatWake::Idle => {
                    args.world.persist_command_block_timers(command_entity);
                    return;
                }
                RepeatWake::Waiting => {
                    if args.world.persist_command_block_timers(command_entity) {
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
            if !args.world.persist_command_block_timers(command_entity) {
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
            Self::execute_current_command(&server, args.world, &block_entity, command_entity);
            Self::chain_execute(
                &server,
                args.world,
                args.position
                    .offset(props.facing.to_block_direction().to_offset()),
                MAX_CHAIN_STEPS,
            );
        } else if props.conditional {
            Self::clear_success(args.world, command_entity);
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
            existing.set_track_output(send_command_feedback);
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
