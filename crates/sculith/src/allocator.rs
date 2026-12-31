//! Replaces the `malloc` of glibc with mimalloc for the whole process. Native plugins link their own
//! copy of the engine and free what the server allocates, so a Rust `#[global_allocator]`, which
//! only covers the server, would crash them.

// Linking the crate is enough: the symbols of an executable win over those of its libraries.
use libmimalloc_sys as _;

#[cfg(test)]
mod tests {
    use std::{
        ffi::{CStr, c_char, c_int, c_void},
        ptr,
    };

    type Align = unsafe extern "C" fn(*mut *mut c_void, usize, usize) -> c_int;

    unsafe extern "C" {
        fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
    }

    /// Searches the executable and then its libraries, like the loader does for a plugin.
    fn symbol(name: &CStr) -> *const c_void {
        // SAFETY: the name is a C string, and a null handle stands for the default search order.
        unsafe { dlsym(ptr::null_mut(), name.as_ptr()) }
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
