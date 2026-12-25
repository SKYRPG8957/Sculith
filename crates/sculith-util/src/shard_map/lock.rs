//! The lock of one shard.

use std::sync::{
    Condvar, Mutex, PoisonError,
    atomic::{AtomicU32, Ordering},
};

use crossbeam::utils::Backoff;

/// Tells whoever releases the lock that threads may be asleep.
const SLEEPERS: u32 = 1 << 31;
/// Number of holders while a writer has the lock.
const WRITER: u32 = SLEEPERS - 1;

/// A read-write lock that favors readers and wakes threads without any state outside of it.
#[repr(C)]
pub struct RawShardLock {
    /// The number of holders and the [`SLEEPERS`] flag.
    state: AtomicU32,
    /// Held from setting the flag until falling asleep.
    dozing: Mutex<()>,
    released: Condvar,
}

impl RawShardLock {
    /// Adds `holders` if there are at most `others`.
    fn try_acquire(&self, holders: u32, others: u32) -> bool {
        let mut state = self.state.load(Ordering::Relaxed);
        while state & !SLEEPERS <= others {
            match self.state.compare_exchange_weak(
                state,
                state + holders,
                Ordering::Acquire,
                Ordering::Relaxed,
            ) {
                Ok(_) => return true,
                Err(actual) => state = actual,
            }
        }
        false
    }

    #[cold]
    fn acquire(&self, holders: u32, others: u32) {
        let backoff = Backoff::new();
        while !backoff.is_completed() {
            backoff.snooze();
            if self.try_acquire(holders, others) {
                return;
            }
        }
        let mut dozing = self.dozing.lock().unwrap_or_else(PoisonError::into_inner);
        loop {
            // A release after this sees the flag, and the attempt sees every release before it.
            self.state.fetch_or(SLEEPERS, Ordering::Relaxed);
            if self.try_acquire(holders, others) {
                return;
            }
            dozing = self
                .released
                .wait(dozing)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }

    #[cold]
    fn wake_all(&self) {
        self.state.fetch_and(!SLEEPERS, Ordering::Relaxed);
        // A thread whose flag this cleared keeps the mutex until it sleeps, so wait for that
        // before notifying. A flag set after this stays for the next release.
        drop(self.dozing.lock().unwrap_or_else(PoisonError::into_inner));
        self.released.notify_all();
    }

    /// Whether the next release wakes threads.
    #[cfg(test)]
    pub fn has_sleepers(&self) -> bool {
        self.state.load(Ordering::Relaxed) & SLEEPERS != 0
    }
}

// SAFETY: A writer only gets in while nobody holds the lock, and then no reader fits in.
unsafe impl lock_api::RawRwLock for RawShardLock {
    const INIT: Self = Self {
        state: AtomicU32::new(0),
        dozing: Mutex::new(()),
        released: Condvar::new(),
    };

    type GuardMarker = lock_api::GuardNoSend;

    fn try_lock_shared(&self) -> bool {
        self.try_acquire(1, WRITER - 2)
    }

    fn lock_shared(&self) {
        if !self.try_lock_shared() {
            self.acquire(1, WRITER - 2);
        }
    }

    unsafe fn unlock_shared(&self) {
        if self.state.fetch_sub(1, Ordering::Release) == SLEEPERS + 1 {
            self.wake_all();
        }
    }

    fn try_lock_exclusive(&self) -> bool {
        self.try_acquire(WRITER, 0)
    }

    fn lock_exclusive(&self) {
        if !self.try_lock_exclusive() {
            self.acquire(WRITER, 0);
        }
    }

    unsafe fn unlock_exclusive(&self) {
        if self.state.fetch_sub(WRITER, Ordering::Release) & SLEEPERS != 0 {
            self.wake_all();
        }
    }
}
