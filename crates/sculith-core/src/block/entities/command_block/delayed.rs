use std::collections::VecDeque;
use std::sync::{
    LazyLock,
    atomic::{AtomicU64, Ordering},
};

use sculith_nbt::{compound::NbtCompound, tag::NbtTag};
use uuid::Uuid;

pub const PENDING_COMMANDS_TAG: &str = "SculithPendingCommands";
pub const MAX_CHAIN_STEPS: u16 = u16::MAX;

const MAX_PENDING_CHAIN_PULSES: usize = MAX_CHAIN_STEPS as usize;
const CHAIN_CLOCK_TAG: &str = "Elapsed";
const CHAIN_PULSES_TAG: &str = "Pulses";
const SNAPSHOT_SESSION_TAG: &str = "SnapshotSession";
const SNAPSHOT_REVISION_TAG: &str = "SnapshotRevision";

static SNAPSHOT_SESSION: LazyLock<Uuid> = LazyLock::new(Uuid::new_v4);
static NEXT_SNAPSHOT_REVISION: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Default)]
pub struct PendingCommands {
    last_world_tick: Option<u64>,
    kind: PendingKind,
}

#[derive(Clone, Default)]
enum PendingKind {
    #[default]
    Idle,
    Impulse(u32),
    Chain(ChainQueue),
}

#[derive(Clone)]
struct ChainQueue {
    elapsed: u64,
    pulses: VecDeque<ChainPulse>,
    revision: u64,
}

#[derive(Clone, Copy)]
struct ChainPulse {
    due_at: u64,
    remaining_steps: u16,
}

pub enum PendingWake {
    Idle,
    Waiting,
    Impulse,
    Chain(u16),
}

impl PendingCommands {
    pub(crate) const fn empty() -> Self {
        Self {
            last_world_tick: None,
            kind: PendingKind::Idle,
        }
    }

    pub(crate) const fn impulse(delay: u32, tick: u64) -> Self {
        if !valid_delay(delay) {
            return Self::empty();
        }
        Self {
            last_world_tick: Some(tick),
            kind: PendingKind::Impulse(delay),
        }
    }

    pub(crate) const fn has_impulse(&self) -> bool {
        matches!(self.kind, PendingKind::Impulse(_))
    }

    pub(crate) const fn has_chain(&self) -> bool {
        matches!(self.kind, PendingKind::Chain(_))
    }

    pub(crate) fn enqueue_chain(&mut self, delay: u32, tick: u64, remaining_steps: u16) -> bool {
        if !valid_delay(delay) {
            return false;
        }

        match &mut self.kind {
            PendingKind::Impulse(_) => false,
            PendingKind::Idle => {
                self.last_world_tick = Some(tick);
                self.kind = PendingKind::Chain(ChainQueue {
                    elapsed: 0,
                    pulses: VecDeque::from([ChainPulse {
                        due_at: u64::from(delay),
                        remaining_steps,
                    }]),
                    revision: next_snapshot_revision(),
                });
                true
            }
            PendingKind::Chain(queue) => {
                // The existing ready callback may still run this world tick. A pulse
                // arriving this tick starts counting with the following callback.
                let before_wake = self.last_world_tick != Some(tick);
                queue.enqueue(delay, before_wake, remaining_steps)
            }
        }
    }

    pub(crate) fn wake(&mut self, tick: u64) -> PendingWake {
        if matches!(self.kind, PendingKind::Idle) {
            return PendingWake::Idle;
        }
        if self.last_world_tick == Some(tick) {
            return PendingWake::Waiting;
        }
        self.last_world_tick = Some(tick);
        match &mut self.kind {
            PendingKind::Idle => PendingWake::Idle,
            PendingKind::Impulse(remaining) => {
                *remaining -= 1;
                if *remaining == 0 {
                    self.kind = PendingKind::Idle;
                    PendingWake::Impulse
                } else {
                    PendingWake::Waiting
                }
            }
            PendingKind::Chain(queue) => {
                let due = queue.advance();
                if queue.pulses.is_empty() {
                    self.kind = PendingKind::Idle;
                }
                due.map_or(PendingWake::Waiting, PendingWake::Chain)
            }
        }
    }

    pub(crate) fn read(nbt: &NbtCompound, delay: u32) -> Self {
        if !valid_delay(delay) {
            return Self::empty();
        }
        let kind = match nbt.get(PENDING_COMMANDS_TAG) {
            Some(NbtTag::Int(remaining)) => u32::try_from(*remaining)
                .ok()
                .filter(|&remaining| (1..=delay).contains(&remaining))
                .map(PendingKind::Impulse),
            Some(NbtTag::Compound(saved)) => ChainQueue::read(saved, delay).map(PendingKind::Chain),
            _ => None,
        };
        Self {
            last_world_tick: None,
            kind: kind.unwrap_or_default(),
        }
    }

    pub(crate) fn write(&self, nbt: &mut NbtCompound) {
        match &self.kind {
            PendingKind::Idle => {
                nbt.child_tags.remove(PENDING_COMMANDS_TAG);
            }
            PendingKind::Impulse(remaining) => {
                if let Some(NbtTag::Int(saved)) = nbt.child_tags.get_mut(PENDING_COMMANDS_TAG) {
                    *saved = remaining.cast_signed();
                } else {
                    nbt.put_int(PENDING_COMMANDS_TAG, remaining.cast_signed());
                }
            }
            PendingKind::Chain(queue) => {
                if let Some(NbtTag::Compound(saved)) = nbt.child_tags.get_mut(PENDING_COMMANDS_TAG)
                {
                    queue.write(saved);
                } else {
                    let mut saved = NbtCompound::new();
                    queue.write(&mut saved);
                    nbt.put_compound(PENDING_COMMANDS_TAG, saved);
                }
            }
        }
    }
}

impl ChainQueue {
    fn enqueue(&mut self, delay: u32, before_wake: bool, remaining_steps: u16) -> bool {
        let remaining = u64::from(delay) + u64::from(before_wake);
        let Some(due_at) = self
            .elapsed
            .checked_add(remaining)
            .filter(|&due_at| i64::try_from(due_at).is_ok())
        else {
            return false;
        };
        if let Some(last) = self.pulses.back()
            && last.due_at >= due_at
        {
            // Bedrock runs a delayed block at most once on the same due tick.
            return last.due_at == due_at;
        }
        if self.pulses.len() >= MAX_PENDING_CHAIN_PULSES {
            return false;
        }
        self.pulses.push_back(ChainPulse {
            due_at,
            remaining_steps,
        });
        self.revision = next_snapshot_revision();
        true
    }

    fn advance(&mut self) -> Option<u16> {
        self.elapsed += 1;
        if self
            .pulses
            .front()
            .is_none_or(|pulse| pulse.due_at != self.elapsed)
        {
            return None;
        }
        let due = self.pulses.pop_front()?;
        self.revision = next_snapshot_revision();
        Some(due.remaining_steps)
    }

    fn read(nbt: &NbtCompound, delay: u32) -> Option<Self> {
        let elapsed = u64::try_from(nbt.get_long(CHAIN_CLOCK_TAG)?).ok()?;
        let (saved, trailing) = nbt.get_long_array(CHAIN_PULSES_TAG)?.as_chunks::<2>();
        if saved.is_empty() || !trailing.is_empty() || saved.len() > MAX_PENDING_CHAIN_PULSES {
            return None;
        }

        let mut pulses = VecDeque::with_capacity(saved.len());
        let max_remaining = u64::from(delay) + 1;
        let mut previous_due = elapsed;
        for &[deadline, budget] in saved {
            let due_at = u64::try_from(deadline).ok()?;
            let remaining = due_at.checked_sub(elapsed)?;
            if !(1..=max_remaining).contains(&remaining) || due_at <= previous_due {
                return None;
            }
            let remaining_steps = u16::try_from(budget).ok()?;
            pulses.push_back(ChainPulse {
                due_at,
                remaining_steps,
            });
            previous_due = due_at;
        }
        Some(Self {
            elapsed,
            pulses,
            revision: next_snapshot_revision(),
        })
    }

    fn write(&self, nbt: &mut NbtCompound) {
        if let Some(NbtTag::Long(saved)) = nbt.child_tags.get_mut(CHAIN_CLOCK_TAG) {
            *saved = self.elapsed.cast_signed();
        } else {
            nbt.put_long(CHAIN_CLOCK_TAG, self.elapsed.cast_signed());
        }
        // Between arrivals and deliveries only the cursor moves. Scope revisions
        // to this process so a disk image from an earlier run cannot alias an update.
        let revision = self.revision.cast_signed();
        if nbt.get_long(SNAPSHOT_REVISION_TAG) == Some(revision)
            && nbt.get_uuid(SNAPSHOT_SESSION_TAG) == Some(*SNAPSHOT_SESSION)
        {
            return;
        }
        let saved = self
            .pulses
            .iter()
            .flat_map(|pulse| [pulse.due_at.cast_signed(), i64::from(pulse.remaining_steps)])
            .collect();
        nbt.put(CHAIN_PULSES_TAG, NbtTag::LongArray(saved));
        nbt.put_long(SNAPSHOT_REVISION_TAG, revision);
        nbt.put_uuid(SNAPSHOT_SESSION_TAG, *SNAPSHOT_SESSION);
    }
}

const fn valid_delay(delay: u32) -> bool {
    delay > 0 && delay <= i32::MAX.cast_unsigned()
}

fn next_snapshot_revision() -> u64 {
    NEXT_SNAPSHOT_REVISION.fetch_add(1, Ordering::Relaxed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn impulse_waits_and_clears_only_once_after_restore() {
        let mut timer = PendingCommands::impulse(3, 7);
        assert!(timer.has_impulse());
        assert!(matches!(timer.wake(7), PendingWake::Waiting));
        assert!(matches!(timer.wake(8), PendingWake::Waiting));
        assert!(!timer.enqueue_chain(3, 8, 0));
        let mut nbt = NbtCompound::new();
        timer.write(&mut nbt);
        assert_eq!(nbt.get_int(PENDING_COMMANDS_TAG), Some(2));

        let mut restored = PendingCommands::read(&nbt, 3);
        assert!(matches!(restored.wake(0), PendingWake::Waiting));
        assert!(matches!(restored.wake(0), PendingWake::Waiting));
        assert!(matches!(restored.wake(1), PendingWake::Impulse));
        assert!(matches!(restored.wake(2), PendingWake::Idle));
        restored.write(&mut nbt);
        assert!(nbt.get(PENDING_COMMANDS_TAG).is_none());
    }

    #[test]
    fn chain_pulses_keep_due_order_across_same_tick_arrivals_and_restore() {
        let mut timer = PendingCommands::empty();
        assert!(timer.enqueue_chain(3, 10, 8));
        assert!(timer.has_chain());
        assert!(matches!(timer.wake(10), PendingWake::Waiting));
        assert!(matches!(timer.wake(11), PendingWake::Waiting));
        assert!(timer.enqueue_chain(3, 12, 7));
        let mut nbt = NbtCompound::new();
        timer.write(&mut nbt);
        assert!(PendingCommands::read(&nbt, 3).has_chain());
        assert!(matches!(timer.wake(12), PendingWake::Waiting));
        assert!(timer.enqueue_chain(3, 12, 6));
        assert!(matches!(timer.wake(12), PendingWake::Waiting));
        assert!(matches!(timer.wake(13), PendingWake::Chain(8)));
        assert!(timer.enqueue_chain(3, 13, 5));

        timer.write(&mut nbt);
        let mut restored = PendingCommands::read(&nbt, 3);
        assert!(matches!(restored.wake(100), PendingWake::Waiting));
        assert!(matches!(restored.wake(101), PendingWake::Chain(7)));
        assert!(matches!(restored.wake(101), PendingWake::Waiting));
        assert!(matches!(restored.wake(102), PendingWake::Chain(5)));
        assert!(matches!(restored.wake(102), PendingWake::Idle));
        restored.write(&mut nbt);
        assert!(nbt.get(PENDING_COMMANDS_TAG).is_none());
    }

    #[test]
    fn chain_waiting_updates_the_clock_without_rewriting_the_pulses() -> std::io::Result<()> {
        let mut timer = PendingCommands::empty();
        assert!(timer.enqueue_chain(300, 0, 9));
        let mut nbt = NbtCompound::new();
        timer.write(&mut nbt);
        let before = nbt
            .get_compound(PENDING_COMMANDS_TAG)
            .ok_or_else(|| std::io::Error::other("missing chain snapshot"))?;
        let revision = before.get_long(SNAPSHOT_REVISION_TAG);
        let pulses = before.get_long_array(CHAIN_PULSES_TAG).map(<[i64]>::as_ptr);

        assert!(matches!(timer.wake(1), PendingWake::Waiting));
        timer.write(&mut nbt);
        let after = nbt
            .get_compound(PENDING_COMMANDS_TAG)
            .ok_or_else(|| std::io::Error::other("missing chain snapshot"))?;
        assert_eq!(after.get_long(CHAIN_CLOCK_TAG), Some(1));
        assert_eq!(after.get_long(SNAPSHOT_REVISION_TAG), revision);
        assert_eq!(
            after.get_long_array(CHAIN_PULSES_TAG).map(<[i64]>::as_ptr),
            pulses
        );
        Ok(())
    }

    #[test]
    fn malformed_and_out_of_range_durable_timers_are_ignored() {
        let mut nbt = NbtCompound::new();
        for remaining in [0, -1, 301] {
            nbt.put_int(PENDING_COMMANDS_TAG, remaining);
            assert!(!PendingCommands::read(&nbt, 300).has_impulse());
        }
        for invalid in [
            vec![],
            vec![19],
            vec![5, 0],
            vec![307, 0],
            vec![20, -1],
            vec![19, 1, 18, 0],
            vec![19, 1, 19, 0],
            vec![20; (MAX_PENDING_CHAIN_PULSES + 1) * 2],
        ] {
            let mut saved = NbtCompound::new();
            saved.put_long(CHAIN_CLOCK_TAG, 5);
            saved.put(CHAIN_PULSES_TAG, NbtTag::LongArray(invalid));
            nbt.put_compound(PENDING_COMMANDS_TAG, saved);
            assert!(!PendingCommands::read(&nbt, 300).has_chain());
        }
    }

    #[test]
    fn chain_queue_is_bounded_independently_of_the_full_delay() {
        let delay = i32::MAX.cast_unsigned();
        let mut timer = PendingCommands::empty();
        assert!(timer.enqueue_chain(delay, 0, 0));
        for tick in 1..MAX_PENDING_CHAIN_PULSES {
            assert!(matches!(timer.wake(tick as u64), PendingWake::Waiting));
            assert!(timer.enqueue_chain(delay, tick as u64, MAX_CHAIN_STEPS));
        }
        let limit = MAX_PENDING_CHAIN_PULSES as u64;
        assert!(timer.enqueue_chain(delay, limit - 1, 0));
        assert!(!timer.enqueue_chain(delay, limit, 0));
        assert!(!timer.enqueue_chain(0, 0, 0));
        let mut nbt = NbtCompound::new();
        timer.write(&mut nbt);
        assert!(PendingCommands::read(&nbt, delay).has_chain());
        assert!(!PendingCommands::read(&nbt, 0).has_chain());
        assert!(!PendingCommands::read(&nbt, u32::MAX).has_chain());
    }
}
