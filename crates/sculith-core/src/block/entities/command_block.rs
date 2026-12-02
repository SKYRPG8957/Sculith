use std::sync::{
    Mutex as StdMutex, MutexGuard,
    atomic::{AtomicBool, AtomicU32, Ordering},
};

use sculith_nbt::compound::NbtCompound;
use sculith_util::math::position::BlockPos;

use super::BlockEntity;

mod delayed;
pub(crate) use delayed::{MAX_CHAIN_STEPS, PENDING_COMMANDS_TAG, PendingCommands, PendingWake};

pub(crate) const REPEAT_COUNTDOWN_TAG: &str = "SculithRepeatCountdown";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct CommandBlockTiming {
    delay: u32,
    execute_on_first_tick: bool,
}

impl CommandBlockTiming {
    pub(crate) const fn new(delay: i32, execute_on_first_tick: bool) -> Self {
        Self {
            delay: if delay > 0 { delay as u32 } else { 0 },
            execute_on_first_tick,
        }
    }

    pub(crate) const fn has_delay(self) -> bool {
        self.delay != 0
    }

    pub(crate) const fn delay(self) -> u32 {
        self.delay
    }

    fn read(nbt: &NbtCompound) -> Self {
        Self::new(
            nbt.get_int("TickDelay").unwrap_or_default(),
            nbt.get_bool("ExecuteOnFirstTick").unwrap_or(false),
        )
    }

    fn write(self, nbt: &mut NbtCompound) {
        nbt.put_int("TickDelay", self.delay.cast_signed());
        nbt.put_bool("ExecuteOnFirstTick", self.execute_on_first_tick);
    }
}

#[derive(Clone, Copy, Default)]
pub(crate) struct RepeatCountdown {
    remaining: u32,
    last_world_tick: u64,
}

pub(crate) enum RepeatWake {
    Idle,
    Waiting,
    Due,
}

impl RepeatCountdown {
    pub(crate) const fn start(timing: CommandBlockTiming, tick: u64) -> Self {
        Self {
            remaining: if timing.execute_on_first_tick {
                1
            } else {
                timing.delay
            },
            last_world_tick: tick,
        }
    }

    pub(crate) const fn is_armed(self) -> bool {
        self.remaining != 0
    }

    const fn advance(&mut self, timing: CommandBlockTiming, tick: u64) -> RepeatWake {
        if !self.is_armed() {
            return RepeatWake::Idle;
        }
        if self.last_world_tick == tick {
            return RepeatWake::Waiting;
        }
        self.last_world_tick = tick;
        self.remaining -= 1;
        if self.remaining != 0 {
            return RepeatWake::Waiting;
        }

        self.remaining = timing.delay;
        RepeatWake::Due
    }
}

// todo: CustomName, LastExecution, UpdateLastExecution
pub struct CommandBlockEntity {
    pub position: BlockPos,
    pub powered: AtomicBool,
    pub condition_met: AtomicBool,
    pub auto: AtomicBool,
    pub dirty: AtomicBool,
    pub command: StdMutex<String>,
    pub last_output: StdMutex<String>,
    pub track_output: AtomicBool,
    pub success_count: AtomicU32,
    pub(crate) timing: CommandBlockTiming,
    pub(crate) repeat_countdown: StdMutex<RepeatCountdown>,
    pub(crate) pending: StdMutex<PendingCommands>,
}

impl CommandBlockEntity {
    pub const ID: &'static str = "minecraft:command_block";
    #[must_use]
    pub const fn new(position: BlockPos, track_output: bool, is_chain: bool) -> Self {
        Self {
            position,
            powered: AtomicBool::new(false),
            condition_met: AtomicBool::new(false),
            auto: AtomicBool::new(is_chain),
            dirty: AtomicBool::new(false),
            command: StdMutex::new(String::new()),
            last_output: StdMutex::new(String::new()),
            track_output: AtomicBool::new(track_output),
            success_count: AtomicU32::new(0),
            timing: CommandBlockTiming::new(0, false),
            repeat_countdown: StdMutex::new(RepeatCountdown {
                remaining: 0,
                last_world_tick: 0,
            }),
            pending: StdMutex::new(PendingCommands::empty()),
        }
    }

    pub(crate) fn is_active(&self) -> bool {
        self.powered.load(Ordering::Relaxed) || self.auto.load(Ordering::Relaxed)
    }

    pub(crate) fn countdown(&self) -> RepeatCountdown {
        *self
            .repeat_countdown
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(crate) fn set_countdown(&self, countdown: RepeatCountdown) {
        *self
            .repeat_countdown
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = countdown;
    }

    pub(crate) fn advance_repeat(&self, tick: u64) -> RepeatWake {
        let mut countdown = self
            .repeat_countdown
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !self.is_active() {
            *countdown = RepeatCountdown::default();
        }
        countdown.advance(self.timing, tick)
    }

    pub(crate) fn write_countdown(&self, nbt: &mut NbtCompound) {
        if self.timing.has_delay() {
            let remaining = self.countdown().remaining.cast_signed();
            if let Some(tag) = nbt.child_tags.get_mut(REPEAT_COUNTDOWN_TAG) {
                *tag = sculith_nbt::tag::NbtTag::Int(remaining);
            } else {
                nbt.put_int(REPEAT_COUNTDOWN_TAG, remaining);
            }
        }
    }

    pub(crate) fn pending_commands(&self) -> MutexGuard<'_, PendingCommands> {
        self.pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(crate) fn set_command_text(&self, text: &str) {
        let mut command = self
            .command
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        command.clear();
        command.push_str(text);
    }

    pub(crate) fn write_timers(&self, nbt: &mut NbtCompound) {
        if self.timing.has_delay() {
            self.write_countdown(nbt);
            self.pending_commands().write(nbt);
        }
    }

    fn write_sync_nbt(&self, nbt: &mut NbtCompound) {
        self.timing.write(nbt);
        nbt.put_bool("auto", self.auto.load(Ordering::SeqCst));
        nbt.put_string(
            "Command",
            self.command
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .to_string(),
        );
        nbt.put_bool("conditionMet", self.condition_met.load(Ordering::SeqCst));
        nbt.put_string(
            "LastOutput",
            self.last_output
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .to_string(),
        );
        nbt.put_bool("powered", self.powered.load(Ordering::SeqCst));
        nbt.put_bool("TrackOutput", self.track_output.load(Ordering::SeqCst));
        nbt.put_bool("UpdateLastExecution", false);
        nbt.put_int(
            "SuccessCount",
            self.success_count.load(Ordering::SeqCst).cast_signed(),
        );
    }
}

impl BlockEntity for CommandBlockEntity {
    fn resource_location(&self) -> &'static str {
        Self::ID
    }
    fn get_position(&self) -> BlockPos {
        self.position
    }

    fn from_nbt(nbt: &sculith_nbt::compound::NbtCompound, position: BlockPos) -> Self
    where
        Self: Sized,
    {
        let condition_met = AtomicBool::new(nbt.get_bool("conditionMet").unwrap_or(false));
        let auto = AtomicBool::new(nbt.get_bool("auto").unwrap_or(false));
        let powered = AtomicBool::new(nbt.get_bool("powered").unwrap_or(false));
        let command = StdMutex::new(nbt.get_string("Command").unwrap_or("").to_string());
        let track_output_val = nbt.get_bool("TrackOutput").unwrap_or(true);
        let last_output_str = if track_output_val {
            nbt.get_string("LastOutput").unwrap_or("").to_string()
        } else {
            String::new()
        };
        let last_output = StdMutex::new(last_output_str);
        let track_output = AtomicBool::new(track_output_val);
        let success_count =
            AtomicU32::new(nbt.get_int("SuccessCount").unwrap_or(0).cast_unsigned());
        let timing = CommandBlockTiming::read(nbt);
        let pending = PendingCommands::read(nbt, timing.delay());
        let remaining = nbt
            .get_int(REPEAT_COUNTDOWN_TAG)
            .and_then(|value| u32::try_from(value).ok())
            .filter(|&remaining| remaining <= timing.delay)
            .unwrap_or_default();

        Self {
            position,
            condition_met,
            auto,
            powered,
            command,
            last_output,
            track_output,
            success_count,
            dirty: AtomicBool::new(false),
            timing,
            repeat_countdown: StdMutex::new(RepeatCountdown {
                remaining,
                last_world_tick: 0,
            }),
            pending: StdMutex::new(pending),
        }
    }

    fn write_nbt(&self, nbt: &mut NbtCompound) {
        self.write_sync_nbt(nbt);
    }

    fn chunk_data_nbt(&self) -> Option<NbtCompound> {
        let mut nbt = NbtCompound::new();
        self.write_sync_nbt(&mut nbt);
        Some(nbt)
    }

    fn bedrock_block_actor_data(
        &self,
        state_id: sculith_data::BlockStateId,
    ) -> Option<NbtCompound> {
        let conditional =
            sculith_data::block_properties::CommandBlockProperties::from_state_id(state_id)
                .conditional;
        let command = self
            .command
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let last_output = self
            .last_output
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let mut actor = build_command_block_actor(
            self.position,
            &command,
            None,
            self.auto.load(Ordering::Relaxed),
            self.condition_met.load(Ordering::Relaxed),
            conditional,
            self.powered.load(Ordering::Relaxed),
            self.success_count.load(Ordering::Relaxed),
            self.track_output.load(Ordering::Relaxed),
            &last_output,
        );
        self.timing.write(&mut actor);
        Some(actor)
    }

    fn is_dirty(&self) -> bool {
        self.dirty.load(Ordering::Relaxed)
    }

    fn on_nbt_loaded(
        &self,
        world: &std::sync::Arc<crate::world::World>,
        previous: Option<&dyn BlockEntity>,
    ) {
        let previous = previous.and_then(|prev| prev.as_any().downcast_ref::<Self>());
        crate::block::blocks::command::CommandBlock::on_entity_loaded(
            world,
            self,
            &self.position,
            previous,
        );
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

/// Builds the Bedrock block-actor NBT for command blocks.
#[expect(clippy::too_many_arguments, clippy::fn_params_excessive_bools)]
#[must_use]
pub fn build_command_block_actor(
    position: BlockPos,
    command: &str,
    custom_name: Option<&str>,
    auto: bool,
    condition_met: bool,
    conditional: bool,
    powered: bool,
    success_count: u32,
    track_output: bool,
    last_output: &str,
) -> NbtCompound {
    super::bedrock::BedrockBlockActorBuilder::new("CommandBlock", position)
        .movable(false)
        .custom_name(custom_name)
        .put_string("Command", command)
        .put_bool("auto", auto)
        .put_bool("conditionMet", condition_met)
        .put_bool("conditionalMode", conditional)
        .put_bool("powered", powered)
        .put_int("SuccessCount", success_count as i32)
        .put_bool("TrackOutput", track_output)
        .put_string("LastOutput", last_output)
        .finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repeating_countdown_preserves_first_execution_and_period() {
        for (first_tick, first_due) in [(false, 300), (true, 1)] {
            let timing = CommandBlockTiming::new(300, first_tick);
            let mut timer = RepeatCountdown::start(timing, 7);
            for step in 0..=first_due + 300 {
                let wake = timer.advance(timing, step + 7);
                assert_eq!(
                    matches!(wake, RepeatWake::Due),
                    step == first_due || step == first_due + 300
                );
                assert!(matches!(
                    timer.advance(timing, step + 7),
                    RepeatWake::Waiting
                ));
            }
        }
    }

    #[test]
    fn repeating_timing_loads_old_worlds_and_keeps_countdown_out_of_actor_data()
    -> Result<(), std::io::Error> {
        let pos = BlockPos::new(6, 64, 6);
        let old = CommandBlockEntity::from_nbt(&NbtCompound::new(), pos);
        assert_eq!(old.timing, CommandBlockTiming::default());
        assert!(!old.countdown().is_armed());

        let mut nbt = NbtCompound::new();
        nbt.put_int("TickDelay", 300);
        nbt.put_bool("ExecuteOnFirstTick", true);
        nbt.put_int(REPEAT_COUNTDOWN_TAG, 200);
        let block = CommandBlockEntity::from_nbt(&nbt, pos);
        let mut save = NbtCompound::new();
        block.write_nbt(&mut save);
        assert!(!save.child_tags.contains_key(REPEAT_COUNTDOWN_TAG));
        block.write_countdown(&mut save);
        assert_eq!(save, {
            block.write_nbt(&mut nbt);
            nbt
        });

        let actor = block
            .bedrock_block_actor_data(
                sculith_data::Block::REPEATING_COMMAND_BLOCK
                    .default_state
                    .id,
            )
            .ok_or_else(|| std::io::Error::other("missing command block actor"))?;
        assert_eq!(actor.get_int("TickDelay"), Some(300));
        assert_eq!(actor.get_byte("ExecuteOnFirstTick"), Some(1));
        assert!(!actor.child_tags.contains_key(REPEAT_COUNTDOWN_TAG));

        save.put_int("TickDelay", -300);
        let invalid = CommandBlockEntity::from_nbt(&save, pos);
        assert!(!invalid.timing.has_delay());
        assert!(!invalid.countdown().is_armed());
        Ok(())
    }

    #[test]
    fn command_block_actor_builder() {
        let pos = BlockPos::new(6, 64, 6);
        let nbt = build_command_block_actor(
            pos,
            "say hi",
            Some("Cmd"),
            true,
            true,
            false,
            false,
            1,
            true,
            "hi",
        );
        assert_eq!(nbt.get_string("id"), Some("CommandBlock"));
        assert_eq!(nbt.get_string("Command"), Some("say hi"));
        assert_eq!(nbt.get_string("CustomName"), Some("Cmd"));
        assert_eq!(nbt.get_bool("auto"), Some(true));
        assert_eq!(nbt.get_bool("conditionMet"), Some(true));
        assert_eq!(nbt.get_bool("conditionalMode"), Some(false));
        assert_eq!(nbt.get_bool("powered"), Some(false));
        assert_eq!(nbt.get_int("SuccessCount"), Some(1));
        assert_eq!(nbt.get_bool("isMovable"), Some(false));
    }
}
