//! Replaces the `malloc` of glibc with mimalloc for the whole process. Native plugins link their own
//! copy of the engine and free what the server allocates, so a Rust `#[global_allocator]`, which
//! only covers the server, would crash them.

// Linking the crate is enough to replace `malloc`: the symbols of an executable win over those of its
// libraries.
use libmimalloc_sys::{mi_option_purge_delay, mi_option_set_default};

/// Return unused pages promptly after bursts of activity. An operator's
/// `MIMALLOC_PURGE_DELAY` still takes precedence.
pub fn return_freed_memory_at_once() {
    // SAFETY: this only stores a number, and the allocator may read it at any time.
    unsafe { mi_option_set_default(mi_option_purge_delay, 0) };
}

#[cfg(test)]
mod tests {
    use std::{
        ffi::{CStr, c_char, c_int, c_void},
        ptr,
    };

    type Align = unsafe extern "C" fn(*mut *mut c_void, usize, usize) -> c_int;

    unsafe extern "C" {
        fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
        fn mincore(start: *mut c_void, size: usize, pages: *mut u8) -> c_int;
    }

    /// Searches the executable and then its libraries, like the loader does for a plugin.
    fn symbol(name: &CStr) -> *const c_void {
        // SAFETY: the name is a C string, and a null handle stands for the default search order.
        unsafe { dlsym(ptr::null_mut(), name.as_ptr()) }
    }

    fn resident_pages(start: *mut c_void, size: usize) -> usize {
        let mut pages = vec![0; size / 4096];
        // SAFETY: the kernel checks the range and writes at most one byte for every 4 KiB of it.
        assert_eq!(unsafe { mincore(start, size, pages.as_mut_ptr()) }, 0);
        pages.iter().filter(|&page| page & 1 == 1).count()
    }

    fn check_immediate_purge() {
        // The largest page size there is. mimalloc itself returns blocks of 32 MiB or more at once.
        const PAGE: usize = 64 << 10;
        const SIZE: usize = 8 << 20;

        let mut block = vec![1u8; PAGE + SIZE];
        let offset = block.as_ptr().align_offset(PAGE);
        let start = block.as_mut_ptr().wrapping_add(offset).cast();
        let used = resident_pages(start, SIZE);
        drop(block);
        // The kernel may have reused a few pages by the time we sample again.
        assert!(resident_pages(start, SIZE) < used / 2);
    }

    #[test]
    fn freed_memory_returns_to_the_system() -> std::io::Result<()> {
        const EXPECTED: &str = "SCULITH_TEST_PURGE_DELAY";
        const TEST: &str = "allocator::tests::freed_memory_returns_to_the_system";
        if let Ok(expected) = std::env::var(EXPECTED) {
            super::return_freed_memory_at_once();
            // SAFETY: mimalloc exports this process-wide integer option.
            let delay = unsafe { libmimalloc_sys::mi_option_get(super::mi_option_purge_delay) };
            assert_eq!(delay.to_string(), expected);
            if delay == 0 {
                check_immediate_purge();
            }
            return Ok(());
        }

        // mimalloc reads the environment at startup. A fresh process also
        // keeps other tests from reusing the pages between free and mincore.
        for setting in [None, Some("0"), Some("250"), Some("1000"), Some("-1")] {
            let mut child = std::process::Command::new(std::env::current_exe()?);
            child.args(["--exact", TEST, "--test-threads=1"]);
            for (name, _) in std::env::vars_os() {
                if name.as_encoded_bytes().starts_with(b"MIMALLOC_") {
                    child.env_remove(name);
                }
            }
            if let Some(value) = setting {
                child.env("MIMALLOC_PURGE_DELAY", value);
            }
            let result = child.env(EXPECTED, setting.unwrap_or("0")).output()?;
            let stdout = String::from_utf8_lossy(&result.stdout);
            assert!(
                result.status.success() && stdout.contains(TEST),
                "purge delay {setting:?}: {stdout}\n{}",
                String::from_utf8_lossy(&result.stderr)
            );
        }
        Ok(())
    }

    #[test]
    fn plugins_find_the_allocator_of_the_server() {
        for (name, replacement) in [
            (c"malloc", libmimalloc_sys::mi_malloc as *const c_void),
            (c"calloc", libmimalloc_sys::mi_calloc as *const c_void),
            (c"realloc", libmimalloc_sys::mi_realloc as *const c_void),
            (c"free", libmimalloc_sys::mi_free as *const c_void),
        ] {
            assert_eq!(symbol(name), replacement, "{name:?}");
        }

        // Rust uses this one for large alignments. It is a wrapper with an address of its own.
        let align = symbol(c"posix_memalign");
        assert!(!align.is_null());
        let mut block = ptr::null_mut();
        // SAFETY: POSIX defines the signature, and the block is only freed if it is mimalloc's.
        unsafe {
            let align = std::mem::transmute::<*const c_void, Align>(align);
            assert_eq!(align(&raw mut block, 64, 64), 0);
            assert!(libmimalloc_sys::mi_any_heap_contains(block));
            libmimalloc_sys::mi_free(block);
        }
    }
}
