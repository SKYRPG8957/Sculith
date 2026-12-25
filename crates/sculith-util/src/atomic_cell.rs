//! An atomic cell that the server and its native plugins can use together.

#![expect(
    clippy::disallowed_types,
    reason = "this cell only uses the operations that need no lock"
)]

use std::{
    fmt,
    mem::MaybeUninit,
    sync::atomic::{AtomicU32, Ordering, fence},
};

use crossbeam::{atomic, utils::Backoff};

#[cfg(test)]
mod tests;

/// The stamp while a thread has the value for itself. All other stamps are even.
const LOCKED: u32 = 1;

/// A value that threads always load and store as a whole.
///
/// Small values use a native atomic. For all others, the cell of `crossbeam` takes one of the 67
/// locks in a `static` table. A native plugin has its own table, so it could load a position of
/// which the server has stored only a part. Threads that tick different entities also slow each
/// other down when they share a lock. This cell has its own lock instead.
pub struct AtomicCell<T> {
    value: atomic::AtomicCell<T>,
    /// Changes with every store, so that a load notices it. No load takes long enough for the
    /// same stamp to come back.
    stamp: AtomicU32,
}

impl<T> AtomicCell<T> {
    const IS_NATIVE: bool = atomic::AtomicCell::<T>::is_lock_free();

    #[must_use]
    pub const fn new(value: T) -> Self {
        Self {
            value: atomic::AtomicCell::new(value),
            stamp: AtomicU32::new(0),
        }
    }
}

impl<T: Copy> AtomicCell<T> {
    #[inline]
    #[must_use]
    pub fn load(&self) -> T {
        if Self::IS_NATIVE {
            return self.value.load();
        }
        let stamp = self.stamp.load(Ordering::Acquire);
        if stamp != LOCKED {
            // SAFETY: the pointer is valid, and `MaybeUninit` allows the torn copy that a store at
            // the same time causes. The memory model has no rule for such a race. Like the cell of
            // `crossbeam`, this relies on the compiler to make the volatile copy exactly here.
            let copy = unsafe { self.value.as_ptr().cast::<MaybeUninit<T>>().read_volatile() };
            fence(Ordering::Acquire);
            if self.stamp.load(Ordering::Relaxed) == stamp {
                // SAFETY: no store began before the copy was complete.
                return unsafe { copy.assume_init() };
            }
        }
        self.load_locked()
    }

    #[cold]
    fn load_locked(&self) -> T {
        self.lock(|value| {
            // SAFETY: no other thread stores while the cell is locked.
            unsafe { value.read() }
        })
    }

    #[inline]
    pub fn store(&self, new: T) {
        if Self::IS_NATIVE {
            self.value.store(new);
        } else {
            self.swap(new);
        }
    }

    /// Stores `new` and returns the value it replaces.
    #[inline]
    pub fn swap(&self, new: T) -> T {
        if Self::IS_NATIVE {
            return self.value.swap(new);
        }
        self.lock(|value| {
            // SAFETY: only this thread uses the value while the cell is locked. Loads notice the
            // new stamp.
            unsafe { value.replace(new) }
        })
    }

    /// Stores the default value and returns the one it replaces.
    #[inline]
    pub fn take(&self) -> T
    where
        T: Default,
    {
        self.swap(T::default())
    }

    /// Stores `new` if the value is `current`. Returns the value before that, as an error if it
    /// was a different one.
    #[inline]
    pub fn compare_exchange(&self, current: T, new: T) -> Result<T, T>
    where
        T: Eq,
    {
        if Self::IS_NATIVE {
            return self.value.compare_exchange(current, new);
        }
        self.lock(|value| {
            // SAFETY: only this thread uses the value while the cell is locked. Loads notice the
            // new stamp.
            let found = unsafe { value.read() };
            if found != current {
                return Err(found);
            }
            // SAFETY: as above.
            unsafe { value.write(new) };
            Ok(found)
        })
    }

    /// Replaces the value with what `update` makes of it and returns the previous one. Returns
    /// the value as an error if `update` returns `None`.
    pub fn fetch_update(&self, mut update: impl FnMut(T) -> Option<T>) -> Result<T, T>
    where
        T: Eq,
    {
        let mut current = self.load();
        while let Some(new) = update(current) {
            match self.compare_exchange(current, new) {
                Ok(previous) => return Ok(previous),
                Err(actual) => current = actual,
            }
        }
        Err(current)
    }

    /// Lets `access` use the value while other threads wait.
    fn lock<R>(&self, access: impl FnOnce(*mut T) -> R) -> R {
        let backoff = Backoff::new();
        let stamp = loop {
            let stamp = self.stamp.swap(LOCKED, Ordering::Acquire);
            if stamp != LOCKED {
                break stamp;
            }
            backoff.snooze();
        };
        let _unlock = Unlock {
            stamp: &self.stamp,
            next: stamp.wrapping_add(2),
        };
        // A load that sees any part of a store below also sees the changed stamp.
        fence(Ordering::Release);
        access(self.value.as_ptr())
    }
}

/// Unlocks a cell, even if comparing its value panicked.
struct Unlock<'cell> {
    stamp: &'cell AtomicU32,
    next: u32,
}

impl Drop for Unlock<'_> {
    fn drop(&mut self) {
        self.stamp.store(self.next, Ordering::Release);
    }
}

impl AtomicCell<i32> {
    /// Adds `value`, wraps around on overflow and returns the previous value.
    pub fn fetch_add(&self, value: i32) -> i32 {
        self.value.fetch_add(value)
    }
}

impl<T: Default> Default for AtomicCell<T> {
    fn default() -> Self {
        Self::new(T::default())
    }
}

impl<T> From<T> for AtomicCell<T> {
    fn from(value: T) -> Self {
        Self::new(value)
    }
}

impl<T: Copy + fmt::Debug> fmt::Debug for AtomicCell<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("AtomicCell").field(&self.load()).finish()
    }
}
