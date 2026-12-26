//! An atomic cell that the server and its native plugins can use together.

#![expect(
    clippy::disallowed_types,
    reason = "this cell only uses the operations that need no lock"
)]

use std::{
    fmt,
    sync::atomic::{AtomicBool, Ordering},
};

use crossbeam::{atomic, utils::Backoff};

#[cfg(test)]
mod tests;

/// A value that threads always load and store as a whole.
///
/// Small values use a native atomic. For all others, the cell of `crossbeam` takes one of the 67
/// locks in a `static` table. A native plugin has its own table, so it could load a position of
/// which the server has stored only a part. Threads that tick different entities also slow each
/// other down when they share a lock. This cell has its own lock instead.
pub struct AtomicCell<T> {
    value: atomic::AtomicCell<T>,
    locked: AtomicBool,
}

impl<T> AtomicCell<T> {
    const IS_NATIVE: bool = atomic::AtomicCell::<T>::is_lock_free();

    #[must_use]
    pub const fn new(value: T) -> Self {
        Self {
            value: atomic::AtomicCell::new(value),
            locked: AtomicBool::new(false),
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
        // A volatile read can still race a non-atomic write. The reader
        // must own the same lock as the writer for the entire copy.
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
            // SAFETY: only this thread uses the value while the cell is locked.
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
            // SAFETY: only this thread uses the value while the cell is locked.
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
    #[inline]
    fn lock<R>(&self, access: impl FnOnce(*mut T) -> R) -> R {
        let backoff = Backoff::new();
        while self
            .locked
            .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            while self.locked.load(Ordering::Relaxed) {
                backoff.snooze();
            }
        }
        let _unlock = Unlock(&self.locked);
        access(self.value.as_ptr())
    }
}

/// A comparison may unwind while a cell is locked.
struct Unlock<'cell>(&'cell AtomicBool);

impl Drop for Unlock<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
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
