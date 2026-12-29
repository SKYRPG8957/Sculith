//! An [`Arc`] that can be replaced while other threads keep reading it.
//!
//! A native plugin links its own copy of the engine and then works on the server's objects
//! directly, so everything both sides synchronize through has to live inside those objects.
//! A list of readers in a process-wide `static` exists once per copy: a plugin replacing a value
//! would not see the server threads that are reading it and would free it under them.

use std::{
    fmt,
    marker::PhantomData,
    mem::{self, ManuallyDrop},
    ops::Deref,
    ptr,
    sync::{
        Arc, Weak,
        atomic::{AtomicPtr, Ordering},
    },
    thread,
};

#[cfg(not(target_pointer_width = "64"))]
compile_error!("ArcCell counts readers in the unused upper bits of a 64-bit address");

/// One counted guard. Kernels keep user space below 48 bits unless a program asks for more, which
/// leaves the upper 16 bits of an address for the count.
const BORROW: usize = 1 << 48;
/// Android's allocator tags the top byte of every address and checks it when freeing.
const COUNT_BITS: u32 = if cfg!(target_os = "android") { 8 } else { 16 };
const COUNT: usize = ((1 << COUNT_BITS) - 1) * BORROW;
/// A load that finds this many guards clears the count. Other readers may
/// still run before it settles the outstanding references.
const SETTLE_AT: usize = 1 << (COUNT_BITS - 2);

/// A shared value that can be read without waiting for a writer.
///
/// Reading does not touch the reference count of the [`Arc`], so threads reading different cells
/// do not contend, not even when all of those cells hold the same value.
#[repr(transparent)]
pub struct ArcCell<T> {
    /// The address of the installed value, which the cell owns one reference to, and the number
    /// of guards relying on that reference. All changes are read-modify-write operations, so an
    /// acquiring read synchronizes with every release before it.
    state: AtomicPtr<T>,
    owned: PhantomData<Arc<T>>,
}

/// Keeps the value that [`ArcCell::load`] found alive.
///
/// A guard is either counted in its cell or owns a reference, because writers hand a reference to
/// every counted guard before they replace the value. Guards of the same value are
/// interchangeable: it does not matter which one gives back the count and which the reference.
pub struct ArcGuard<'cell, T> {
    cell: &'cell ArcCell<T>,
    value: ManuallyDrop<Arc<T>>,
}

fn address<T>(state: *mut T) -> *mut T {
    state.map_addr(|bits| bits & !COUNT)
}

fn borrows<T>(state: *mut T) -> usize {
    (state.addr() & COUNT) / BORROW
}

impl<T> ArcCell<T> {
    #[must_use]
    pub fn new(value: Arc<T>) -> Self {
        Self {
            state: AtomicPtr::new(Self::install(value)),
            owned: PhantomData,
        }
    }

    #[must_use]
    pub fn from_pointee(value: T) -> Self {
        Self::new(Arc::new(value))
    }

    /// Turns `value` into the state of a cell that owns it and has no guards.
    fn install(value: Arc<T>) -> *mut T {
        let value = Arc::into_raw(value).cast_mut();
        assert!(
            value.addr() & COUNT == 0,
            "a shared value lies outside the 48-bit address range"
        );
        value
    }

    /// Borrows the current value. The guard keeps showing it when the cell changes.
    #[must_use]
    pub fn load(&self) -> ArcGuard<'_, T> {
        let state = loop {
            if let Ok(state) = self.try_borrow() {
                break state;
            }
            // A settling reader may be descheduled. Never wrap the count
            // into the address while waiting for it to run.
            thread::yield_now();
        };
        // SAFETY: the address came from `Arc::into_raw`. The cell owns a reference to it, and the
        // borrow added above makes a writer add another one before that reference goes away.
        let value = unsafe { Arc::from_raw(address(state)) };
        let guard = ArcGuard {
            cell: self,
            value: ManuallyDrop::new(value),
        };
        if borrows(state) < SETTLE_AT {
            guard
        } else {
            self.settle(guard)
        }
    }

    /// Counts one more guard and returns the state before that. Fails if the count is full.
    fn try_borrow(&self) -> Result<*mut T, *mut T> {
        self.state
            .try_update(Ordering::SeqCst, Ordering::Relaxed, |state| {
                (borrows(state) < COUNT / BORROW).then(|| state.map_addr(|bits| bits + BORROW))
            })
    }

    /// Clears a high count by reinstalling the value, which gives every guard its own reference.
    #[cold]
    fn settle<'cell>(&'cell self, guard: ArcGuard<'cell, T>) -> ArcGuard<'cell, T> {
        let value = Arc::clone(&guard);
        // Losing against another writer is fine, because that also cleared the count.
        drop(self.replace(guard, Arc::clone(&value)));
        ArcGuard {
            cell: self,
            value: ManuallyDrop::new(value),
        }
    }

    /// Returns the current value with its own reference.
    #[must_use]
    pub fn load_full(&self) -> Arc<T> {
        Arc::clone(&self.load())
    }

    /// Whether the cell still holds this allocation at the instant of the load.
    /// The weak reference prevents address reuse without keeping the value alive.
    /// This compares identity only and does not grant access to the value.
    #[must_use]
    pub fn is_current(&self, snapshot: &Weak<T>) -> bool {
        ptr::eq(
            address(self.state.load(Ordering::Acquire)),
            snapshot.as_ptr(),
        )
    }

    /// Installs `new` if the value of `current` is still installed and returns the reference the
    /// cell had. Otherwise returns `new`.
    fn replace(&self, current: ArcGuard<'_, T>, new: Arc<T>) -> Result<Arc<T>, Arc<T>> {
        let old = Arc::as_ptr(&current.value);
        let new = Self::install(new);
        // References added for the counted guards other than `current`.
        let mut added = 0;
        let mut state = self.state.load(Ordering::Acquire);
        let unused = loop {
            if !ptr::eq(address(state), old) {
                drop(current);
                break None;
            }
            // A guard can be dropped as soon as the exchange is visible, so its reference has to
            // exist before.
            while added + 1 < borrows(state) {
                // SAFETY: `old` came from `Arc::into_raw` and `current` keeps it alive.
                unsafe { Arc::increment_strong_count(old) };
                added += 1;
            }
            match self
                .state
                .compare_exchange_weak(state, new, Ordering::SeqCst, Ordering::Acquire)
            {
                Ok(_) => {
                    // The cleared count included `current`, or `current` owned a reference that
                    // is now left over. In both cases one guard fewer needs a reference.
                    mem::forget(current);
                    break Some(added + 1 - borrows(state));
                }
                Err(actual) => state = actual,
            }
        };

        for _ in 0..unused.unwrap_or(added) {
            // SAFETY: each of these references was added above or belonged to `current`.
            unsafe { Arc::decrement_strong_count(old) };
        }
        if unused.is_some() {
            // SAFETY: the successful exchange took this reference from the cell.
            Ok(unsafe { Arc::from_raw(old) })
        } else {
            // SAFETY: `new` was never installed, so this is still the reference passed in.
            Err(unsafe { Arc::from_raw(new) })
        }
    }

    /// Installs `value` and returns the previous one.
    pub fn swap(&self, mut value: Arc<T>) -> Arc<T> {
        loop {
            match self.replace(self.load(), value) {
                Ok(previous) => return previous,
                Err(rejected) => value = rejected,
            }
        }
    }

    pub fn store(&self, value: Arc<T>) {
        drop(self.swap(value));
    }

    /// Installs what `update` makes of the current value and returns that current value.
    ///
    /// `update` runs again whenever another writer was faster.
    pub fn rcu<R: Into<Arc<T>>>(&self, mut update: impl FnMut(&Arc<T>) -> R) -> Arc<T> {
        loop {
            let current = self.load();
            let value = update(&current).into();
            if let Ok(previous) = self.replace(current, value) {
                return previous;
            }
        }
    }
}

impl<T> Drop for ArcCell<T> {
    fn drop(&mut self) {
        // SAFETY: guards borrow the cell, so none is left and only the cell's reference remains.
        drop(unsafe { Arc::from_raw(address(*self.state.get_mut())) });
    }
}

impl<T> Drop for ArcGuard<'_, T> {
    fn drop(&mut self) {
        let value = Arc::as_ptr(&self.value);
        // Acquire makes the reference a writer added for this guard visible before it is dropped.
        let mut state = self.cell.state.load(Ordering::Acquire);
        while ptr::eq(address(state), value) && borrows(state) > 0 {
            match self.cell.state.compare_exchange_weak(
                state,
                state.map_addr(|bits| bits - BORROW),
                Ordering::Release,
                Ordering::Acquire,
            ) {
                Ok(_) => return,
                Err(actual) => state = actual,
            }
        }
        // SAFETY: the count is gone, so this guard owns a reference. It is not used again.
        unsafe { ManuallyDrop::drop(&mut self.value) };
    }
}

impl<T> Deref for ArcGuard<'_, T> {
    type Target = Arc<T>;

    fn deref(&self) -> &Self::Target {
        &self.value
    }
}

impl<T: Default> Default for ArcCell<T> {
    fn default() -> Self {
        Self::from_pointee(T::default())
    }
}

impl<T: fmt::Debug> fmt::Debug for ArcCell<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("ArcCell").field(&*self.load()).finish()
    }
}

impl<T: fmt::Debug> fmt::Debug for ArcGuard<'_, T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&**self, f)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn weak_identity_ignores_reader_counts_and_detects_copy_on_write() {
        let cell = ArcCell::from_pointee(7);
        let snapshot = Arc::downgrade(&cell.load());
        let readers = [cell.load(), cell.load()];
        assert!(cell.is_current(&snapshot));
        assert!(!cell.is_current(&Weak::new()));
        let old = cell.swap(Arc::new(7));
        assert!(!cell.is_current(&snapshot));
        drop(readers);
        cell.store(old);
        assert!(cell.is_current(&snapshot));

        let mut old = cell.swap(Arc::new(8));
        assert_eq!(Arc::strong_count(&old), 1);
        assert!(Arc::get_mut(&mut old).is_none());
        *Arc::make_mut(&mut old) = 9;
        cell.store(old);
        assert!(snapshot.upgrade().is_none());
        assert!(!cell.is_current(&snapshot));
        assert_eq!(**cell.load(), 9);
    }

    #[test]
    fn a_full_count_does_not_overflow() {
        let cell = ArcCell::from_pointee(1);
        // As if this many threads were loading the value at the same time.
        cell.state.fetch_byte_add(COUNT, Ordering::Relaxed);
        assert!(cell.try_borrow().is_err());

        cell.state.fetch_byte_sub(BORROW, Ordering::Relaxed);
        assert!(cell.try_borrow().is_ok());
        assert_eq!(borrows(cell.state.load(Ordering::Relaxed)), COUNT / BORROW);

        cell.state.fetch_byte_sub(COUNT, Ordering::Relaxed);
        assert_eq!(Arc::into_inner(cell.swap(Arc::new(2))), Some(1));
    }
}
