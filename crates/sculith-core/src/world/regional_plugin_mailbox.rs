//! One-shot, bounded handoff receipts from an actively ticking chunk owner.
//!
//! The receipt is a notification, not a lease or permission to mutate world
//! state. Plugin code runs on its own executor, never in the region tick.
use std::{
    collections::{BTreeMap, VecDeque},
    sync::{
        Mutex, PoisonError, TryLockError,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::sync::oneshot;

const MAX_PENDING: usize = 256;
const MAX_PER_CHUNK: usize = 16;
const MAX_DISPATCH_PER_POLL: usize = 8;
const TTL: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RegionalMailboxError {
    Full,
    TimedOut,
    WorldClosed,
}

/// Waiting for a receipt does not hold a simulation, chunk or topology lock.
pub struct RegionalHandoffReceipt {
    receiver: oneshot::Receiver<Result<[i32; 2], RegionalMailboxError>>,
    expires: Instant,
}

impl RegionalHandoffReceipt {
    /// Returns the chunk that was owned at publication time. This is not a
    /// current-ownership guarantee by the time plugin code uses the result.
    pub async fn wait(self) -> Result<[i32; 2], RegionalMailboxError> {
        tokio::time::timeout_at(tokio::time::Instant::from_std(self.expires), self.receiver)
            .await
            .map_err(|_| RegionalMailboxError::TimedOut)?
            .map_err(|_| RegionalMailboxError::WorldClosed)?
    }
}

struct Request {
    expires: Instant,
    sender: oneshot::Sender<Result<[i32; 2], RegionalMailboxError>>,
}

struct ChunkRequests {
    turn: u64,
    requests: VecDeque<Request>,
}

#[derive(Default)]
struct State {
    retired: bool,
    pending: usize,
    turn: u64,
    chunks: BTreeMap<[i32; 2], ChunkRequests>,
}

impl State {
    fn next_turn(&mut self) -> u64 {
        self.turn = self.turn.saturating_add(1);
        self.turn
    }

    fn reap(&mut self, now: Instant) {
        let mut removed = 0;
        self.chunks.retain(|_, entry| {
            let requests = &mut entry.requests;
            let before = requests.len();
            // Capture time and enqueue order can differ across callers.
            // Walk this bounded queue once, preserving FIFO among survivors.
            for _ in 0..before {
                let Some(request) = requests.pop_front() else {
                    break;
                };
                if request.expires <= now {
                    let _ = request.sender.send(Err(RegionalMailboxError::TimedOut));
                } else if !request.sender.is_closed() {
                    requests.push_back(request);
                }
            }
            removed += before - requests.len();
            !requests.is_empty()
        });
        self.pending -= removed;
    }
}

#[derive(Default)]
pub(super) struct RegionalPluginMailbox {
    state: Mutex<State>,
    pending: AtomicBool,
}

impl RegionalPluginMailbox {
    pub(super) fn has_pending(&self) -> bool {
        self.pending.load(Ordering::Acquire)
    }

    pub(super) fn offer(
        &self,
        chunk: [i32; 2],
        now: Instant,
    ) -> Result<RegionalHandoffReceipt, RegionalMailboxError> {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if state.retired {
            return Err(RegionalMailboxError::WorldClosed);
        }
        state.reap(now);
        if state.pending >= MAX_PENDING {
            return Err(RegionalMailboxError::Full);
        }
        let turn = state.next_turn();
        let requests = &mut state
            .chunks
            .entry(chunk)
            .or_insert_with(|| ChunkRequests {
                turn,
                requests: VecDeque::new(),
            })
            .requests;
        if requests.len() >= MAX_PER_CHUNK {
            return Err(RegionalMailboxError::Full);
        }
        let (sender, receiver) = oneshot::channel();
        let expires = now + TTL;
        requests.push_back(Request { expires, sender });
        state.pending += 1;
        self.pending.store(true, Ordering::Release);
        Ok(RegionalHandoffReceipt { receiver, expires })
    }

    /// Only called by an active regional tick. A competing enqueue or
    /// publication postpones this optional work rather than blocking the
    /// region. Check ownership a second time immediately before acceptance.
    pub(super) fn drain(&self, now: Instant, owns: impl Fn([i32; 2]) -> bool) {
        let mut state = match self.state.try_lock() {
            Ok(state) => state,
            Err(TryLockError::WouldBlock) => return,
            Err(TryLockError::Poisoned(err)) => err.into_inner(),
        };
        if state.pending == 0 {
            return;
        }
        state.reap(now);
        // Order chunks by their last service (or arrival if new), not by
        // coordinates. Per-chunk turns survive unrelated regions draining.
        let mut eligible = [(0, [0, 0]); MAX_PENDING];
        let mut count = 0;
        for (&chunk, entry) in &state.chunks {
            if owns(chunk) {
                eligible[count] = (entry.turn, chunk);
                count += 1;
            }
        }
        let eligible = &mut eligible[..count];
        eligible.sort_unstable();
        let mut dispatched = 0;
        for &mut (_, chunk) in eligible {
            let turn = state.next_turn();
            let Some(entry) = state.chunks.get_mut(&chunk) else {
                continue;
            };
            let before = dispatched;
            while dispatched < MAX_DISPATCH_PER_POLL && owns(chunk) {
                let Some(request) = entry.requests.pop_front() else {
                    break;
                };
                let _ = request.sender.send(Ok(chunk));
                dispatched += 1;
            }
            if entry.requests.is_empty() {
                state.chunks.remove(&chunk);
            } else if dispatched != before {
                entry.turn = turn;
            }
            if dispatched == MAX_DISPATCH_PER_POLL {
                break;
            }
        }
        state.pending -= dispatched;
        self.pending.store(state.pending != 0, Ordering::Release);
    }

    pub(super) fn retire(&self) {
        let chunks = {
            let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            state.retired = true;
            state.pending = 0;
            self.pending.store(false, Ordering::Release);
            std::mem::take(&mut state.chunks)
        };
        for request in chunks.into_values().flat_map(|entry| entry.requests) {
            let _ = request.sender.send(Err(RegionalMailboxError::WorldClosed));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pending_request_follows_current_owner_not_old_layout() -> Result<(), RegionalMailboxError> {
        let queue = RegionalPluginMailbox::default();
        let now = Instant::now();
        let chunk = [-17, 43];
        let mut ready = queue.offer(chunk, now)?;
        queue.drain(now, |_| false);
        assert!(matches!(
            ready.receiver.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
        let calls = std::cell::Cell::new(0);
        queue.drain(now, |_| {
            calls.set(calls.get() + 1);
            calls.get() == 1
        });
        assert!(matches!(
            ready.receiver.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
        queue.drain(now, |pos| pos == chunk);
        assert_eq!(ready.receiver.try_recv().ok(), Some(Ok(chunk)));
        Ok(())
    }

    #[test]
    fn cancelled_or_inactive_work_cannot_fill_the_queue_forever() -> Result<(), RegionalMailboxError>
    {
        let queue = RegionalPluginMailbox::default();
        let now = Instant::now();
        let mut receipts: Vec<_> = (0..MAX_PER_CHUNK)
            .map(|_| queue.offer([0, 0], now))
            .collect::<Result<_, _>>()?;
        assert!(matches!(
            queue.offer([0, 0], now),
            Err(RegionalMailboxError::Full)
        ));
        receipts.pop();
        let mut deferred = queue.offer([0, 0], now)?;
        queue.drain(now + TTL, |_| false);
        assert_eq!(
            deferred.receiver.try_recv().ok(),
            Some(Err(RegionalMailboxError::TimedOut))
        );
        let mut closed = queue.offer([1, 0], now + TTL)?;
        queue.retire();
        assert_eq!(
            closed.receiver.try_recv().ok(),
            Some(Err(RegionalMailboxError::WorldClosed))
        );
        assert!(matches!(
            queue.offer([0, 0], now + TTL),
            Err(RegionalMailboxError::WorldClosed)
        ));
        Ok(())
    }
    #[test]
    fn earlier_deadline_enqueued_late_never_publishes_success() -> Result<(), RegionalMailboxError>
    {
        let queue = RegionalPluginMailbox::default();
        let now = Instant::now();
        let chunk = [0, 0];
        // A caller can capture a time, then get the lock after a newer caller.
        let mut fresh = queue.offer(chunk, now + Duration::from_secs(1))?;
        let mut expired = queue.offer(chunk, now)?;
        queue.drain(now + TTL, |pos| pos == chunk);
        assert_eq!(fresh.receiver.try_recv().ok(), Some(Ok(chunk)));
        assert_eq!(
            expired.receiver.try_recv().ok(),
            Some(Err(RegionalMailboxError::TimedOut))
        );
        assert!(!queue.has_pending());
        Ok(())
    }

    #[test]
    fn busy_chunk_cannot_starve_another_owned_chunk() -> Result<(), RegionalMailboxError> {
        let queue = RegionalPluginMailbox::default();
        let now = Instant::now();
        let hot = [-1, 0];
        let cold = [2, 0];
        let foreign = [1, 0];
        let owned = |pos| pos == hot || pos == cold;
        let mut hot_receipts: Vec<_> = (0..MAX_PER_CHUNK)
            .map(|_| queue.offer(hot, now))
            .collect::<Result<_, _>>()?;
        let mut waiting = queue.offer(cold, now)?;
        let mut unrelated = queue.offer(foreign, now)?;
        queue.drain(now, owned);
        hot_receipts.drain(..MAX_DISPATCH_PER_POLL);
        for _ in 0..MAX_DISPATCH_PER_POLL {
            hot_receipts.push(queue.offer(hot, now)?);
        }
        // Another region draining its own work does not disturb fairness.
        queue.drain(now, |pos| pos == foreign);
        assert_eq!(unrelated.receiver.try_recv().ok(), Some(Ok(foreign)));
        queue.drain(now, owned);
        assert_eq!(waiting.receiver.try_recv().ok(), Some(Ok(cold)));
        Ok(())
    }

    #[test]
    fn ready_burst_is_bounded_and_idle_has_no_pending_work() -> Result<(), RegionalMailboxError> {
        let queue = RegionalPluginMailbox::default();
        let now = Instant::now();
        assert!(!queue.has_pending());
        let mut receipts: Vec<_> = (0..MAX_PER_CHUNK)
            .map(|_| queue.offer([0, 0], now))
            .collect::<Result<_, _>>()?;
        assert!(queue.has_pending());
        queue.drain(now, |_| true);
        assert!(queue.has_pending());
        for (index, receipt) in receipts.iter_mut().enumerate() {
            if index < MAX_DISPATCH_PER_POLL {
                assert_eq!(receipt.receiver.try_recv().ok(), Some(Ok([0, 0])));
            } else {
                assert!(matches!(
                    receipt.receiver.try_recv(),
                    Err(oneshot::error::TryRecvError::Empty)
                ));
            }
        }
        queue.drain(now, |_| true);
        assert!(!queue.has_pending());
        for receipt in receipts.iter_mut().skip(MAX_DISPATCH_PER_POLL) {
            assert_eq!(receipt.receiver.try_recv().ok(), Some(Ok([0, 0])));
        }
        Ok(())
    }
}
