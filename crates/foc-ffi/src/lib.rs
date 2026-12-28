//! Panic-safe C ABI for Dart/Flutter (`dart:ffi`), Swift/iOS and other hosts.
//! Mirrors docs/04: opaque `u64` handles, caller-allocated buffers where possible,
//! `catch_unwind` guards, thread-local `foc_last_error`. Links into `haven_native`
//! (`panic = "unwind"` required, see workspace Cargo.toml).

use std::cell::RefCell;
use std::collections::HashMap;
use std::ffi::{CStr, CString};
use std::os::raw::{c_char, c_int};
use std::panic::AssertUnwindSafe;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

static NEXT_HANDLE: AtomicU64 = AtomicU64::new(1);

struct CacheHandle {
    cache: foc_cache::FocCache,
    runtime: tokio::runtime::Runtime,
}

static HANDLES: Mutex<Option<HashMap<u64, CacheHandle>>> = Mutex::new(None);

thread_local! {
    static LAST_ERROR: RefCell<CString> = RefCell::new(CString::new("").unwrap());
}

fn set_error(msg: &str) {
    LAST_ERROR.with(|e| {
        *e.borrow_mut() = CString::new(msg).unwrap_or_else(|_| CString::new("error").unwrap());
    });
}

fn guard<T, F: FnOnce() -> Result<T, String>>(f: F) -> Result<T, String> {
    match std::panic::catch_unwind(AssertUnwindSafe(f)) {
        Ok(r) => r,
        Err(_) => Err("panic caught at FFI boundary".to_string()),
    }
}

fn with_cache<R, F: FnOnce(&mut CacheHandle) -> Result<R, String>>(handle: u64, f: F) -> Result<R, String> {
    let mut g = HANDLES.lock().map_err(|_| "handle registry poisoned".to_string())?;
    let map = g.as_mut().ok_or("no caches created")?;
    let h = map.get_mut(&handle).ok_or(format!("unknown handle {handle}"))?;
    f(h)
}

/// Create a cache. `cache_dir_utf8` may be NULL for RAM-only mode.
/// Returns handle (>0) or 0 on error (see `foc_last_error`).
#[no_mangle]
pub extern "C" fn foc_cache_new(cache_dir_utf8: *const c_char, smart_tv: c_int) -> u64 {
    match guard(|| {
        let dir: Option<std::path::PathBuf> = if cache_dir_utf8.is_null() {
            None
        } else {
            let s = unsafe { CStr::from_ptr(cache_dir_utf8) }.to_str().map_err(|e| e.to_string())?;
            Some(std::path::PathBuf::from(s))
        };
        let cfg = match (dir.clone(), smart_tv != 0) {
            (Some(d), true) => foc_cache::config::Config::smart_tv(d),
            (Some(d), false) => foc_cache::config::Config::desktop_or_mobile(d),
            (None, _) => foc_cache::config::Config::default(),
        };
        let cache = foc_cache::FocCache::new(cfg).map_err(|e| e.to_string().clone())?;
        let runtime = tokio::runtime::Runtime::new().map_err(|e| e.to_string())?;
        let id = NEXT_HANDLE.fetch_add(1, Ordering::SeqCst);
        let mut g = HANDLES.lock().map_err(|_| "poisoned".to_string())?;
        g.get_or_insert_with(HashMap::new).insert(id, CacheHandle { cache, runtime });
        Ok(id)
    }) {
        Ok(id) => id,
        Err(e) => {
            set_error(&e);
            0
        }
    }
}

/// Fetch a piece into a newly allocated buffer.
/// On success returns byte length (>=0) and sets `*out_ptr`; caller frees with `foc_free_bytes`.
/// On error returns -1 and sets thread-local error.
#[no_mangle]
pub extern "C" fn foc_cache_get(
    handle: u64,
    piece_cid_utf8: *const c_char,
    out_ptr: *mut *mut u8,
    out_len: *mut usize,
) -> c_int {
    match guard(|| {
        if piece_cid_utf8.is_null() || out_ptr.is_null() || out_len.is_null() {
            return Err("null argument".to_string());
        }
        let cid = unsafe { CStr::from_ptr(piece_cid_utf8) }.to_str().map_err(|e| e.to_string())?.to_string();
        let bytes = with_cache(handle, |h| {
            let pref = foc_cache::config::PieceRef::new(cid.clone(), 0, vec![]);
            h.runtime.block_on(h.cache.get(&pref)).map_err(|e| e.to_string())
        })?;
        let mut boxed = bytes.into_boxed_slice();
        let ptr = boxed.as_mut_ptr();
        let len = boxed.len();
        std::mem::forget(boxed);
        unsafe {
            *out_ptr = ptr;
            *out_len = len;
        }
        Ok(len as c_int)
    }) {
        Ok(n) => n,
        Err(e) => {
            set_error(&e);
            -1
        }
    }
}

/// Free a buffer returned by `foc_cache_get`.
#[no_mangle]
pub extern "C" fn foc_free_bytes(ptr: *mut u8, len: usize) {
    if ptr.is_null() {
        return;
    }
    let _ = guard(|| unsafe {
        let _ = Box::from_raw(std::slice::from_raw_parts_mut(ptr, len));
        Ok::<(), String>(())
    });
}

/// Thread-local last error message (NUL-terminated, valid until next FFI call on this thread).
#[no_mangle]
pub extern "C" fn foc_last_error() -> *const c_char {
    LAST_ERROR.with(|e| e.borrow().as_ptr())
}

/// Destroy a cache handle.
#[no_mangle]
pub extern "C" fn foc_cache_free(handle: u64) -> c_int {
    match guard(|| {
        let mut g = HANDLES.lock().map_err(|_| "poisoned".to_string())?;
        if let Some(map) = g.as_mut() {
            map.remove(&handle);
        }
        Ok(0)
    }) {
        Ok(n) => n,
        Err(e) => {
            set_error(&e);
            -1
        }
    }
}

/// FFI ABI version.
#[no_mangle]
pub extern "C" fn foc_abi_version() -> c_int {
    1
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::CString;

    #[test]
    fn cache_lifecycle() {
        let dir = std::env::temp_dir().join(format!("foc-ffi-test-{}", std::process::id()));
        let cdir = CString::new(dir.to_str().unwrap()).unwrap();
        let h = foc_cache_new(cdir.as_ptr(), 0);
        assert!(h > 0);
        assert_eq!(foc_cache_free(h), 0);
        // unknown handle errors cleanly
        let mut ptr: *mut u8 = std::ptr::null_mut();
        let mut len: usize = 0;
        let cid = CString::new("bafkzcibtest").unwrap();
        let rc = foc_cache_get(99999, cid.as_ptr(), &mut ptr, &mut len);
        assert_eq!(rc, -1);
        assert!(!foc_last_error().is_null());
    }
}
