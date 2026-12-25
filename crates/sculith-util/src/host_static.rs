//! Statics that stay process-wide when a native plugin brings its own copy of the engine.

use std::{ops::Deref, ptr, sync::OnceLock};

/// A `static` that the server shares with native plugins.
///
/// A native plugin links the engine again and gets another set of every `static` with it. Its
/// copy of a `HostStatic` stands for the server's value from the moment the plugin is loaded, so
/// that functions running in either copy use the same counters and tables.
pub struct HostStatic<T: 'static> {
    own: T,
    host: OnceLock<&'static T>,
}

impl<T> HostStatic<T> {
    #[must_use]
    pub const fn new(own: T) -> Self {
        Self {
            own,
            host: OnceLock::new(),
        }
    }
}

impl<T> Deref for HostStatic<T> {
    type Target = T;

    fn deref(&self) -> &T {
        self.host.get().copied().unwrap_or(&self.own)
    }
}

/// Connects the copies of a [`HostStatic`] whatever its type is.
pub trait HostBinding: Sync {
    /// Address of the value this copy of the engine uses.
    fn address(&'static self) -> *const ();

    /// Uses the value at `host` instead of the own one from now on.
    ///
    /// # Safety
    /// `host` must come from [`Self::address`] of the same static in a copy of the engine that
    /// was built from the same source by the same compiler and stays loaded.
    unsafe fn bind(&'static self, host: *const ());
}

impl<T: Sync> HostBinding for HostStatic<T> {
    fn address(&'static self) -> *const () {
        ptr::from_ref::<T>(self).cast()
    }

    unsafe fn bind(&'static self, host: *const ()) {
        // SAFETY: the caller vouches for the type and the lifetime.
        let host = unsafe { &*host.cast::<T>() };
        // Loading the same library again finds its statics bound to the same server already.
        let _ = self.host.set(host);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU32, Ordering};

    use super::*;

    #[test]
    fn a_bound_copy_uses_the_value_of_the_server() {
        static SERVER: HostStatic<AtomicU32> = HostStatic::new(AtomicU32::new(5));
        static PLUGIN: HostStatic<AtomicU32> = HostStatic::new(AtomicU32::new(5));
        PLUGIN.store(9, Ordering::Relaxed);
        assert_eq!(SERVER.load(Ordering::Relaxed), 5);

        // SAFETY: both statics live as long as the process and have the same type.
        unsafe { PLUGIN.bind(SERVER.address()) };
        assert_eq!(PLUGIN.load(Ordering::Relaxed), 5);
        PLUGIN.fetch_add(1, Ordering::Relaxed);
        assert_eq!(SERVER.load(Ordering::Relaxed), 6);
        assert_eq!(PLUGIN.address(), SERVER.address());
    }
}
