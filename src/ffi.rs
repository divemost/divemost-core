//! C API for embedding the RIP core, mirroring the "simple C API" surface
//! of the product: version + process-a-file entry points.

use std::cell::RefCell;
use std::ffi::{c_char, CStr, CString};
use std::path::Path;

use crate::{color::ColorProfile, config::Config, input, raster::Raster};

thread_local! {
    /// Last error message from a failed FFI call (thread-local, NUL-terminated on read).
    static LAST_ERROR: RefCell<Option<CString>> = const { RefCell::new(None) };
}

fn set_last_error(msg: &str) {
    LAST_ERROR.with(|e| {
        *e.borrow_mut() = CString::new(msg).ok();
    });
}

/// Returns the last error message for this thread, or a static empty string.
/// Do not free.
#[no_mangle]
pub extern "C" fn hrip_last_error() -> *const c_char {
    static EMPTY: &[u8] = b"\0";
    LAST_ERROR.with(|e| {
        e.borrow()
            .as_ref()
            .map(|s| s.as_ptr())
            .unwrap_or(EMPTY.as_ptr() as *const c_char)
    })
}

/// Load a TOML config file. Returns 0 on success, non-zero on error.
///
/// # Safety
/// `path` must be a valid NUL-terminated C string.
/// (message available via hrip_last_error).
#[no_mangle]
pub unsafe extern "C" fn hrip_config_load(path: *const c_char) -> i32 {
    if path.is_null() {
        set_last_error("null path");
        return 1;
    }
    let s = unsafe { CStr::from_ptr(path) };
    let Ok(p) = s.to_str() else {
        set_last_error("invalid utf-8 path");
        return 2;
    };
    match Config::load(Path::new(p)) {
        Ok(_) => 0,
        Err(e) => {
            set_last_error(&e.to_string());
            3
        }
    }
}

/// Returns a static version string. Do not free.
#[no_mangle]
pub extern "C" fn divemost_rip_version() -> *const c_char {
    static VERSION: &[u8] = concat!(env!("CARGO_PKG_VERSION"), "\0").as_bytes();
    VERSION.as_ptr() as *const c_char
}

/// Rasterize a file. Returns 0 on success, non-zero error code otherwise.
///
/// # Safety
/// All pointers must be valid or null as documented.
/// On success, `out_planes` receives the number of colorant planes.
#[no_mangle]
pub unsafe extern "C" fn divemost_rip_process(
    path: *const c_char,
    cmyk: bool,
    out_width: *mut u32,
    out_height: *mut u32,
    out_planes: *mut u32,
) -> i32 {
    if path.is_null() {
        return 1;
    }
    let c_str = unsafe { CStr::from_ptr(path) };
    let Ok(s) = c_str.to_str() else { return 2 };
    let profile = if cmyk { ColorProfile::Cmyk } else { ColorProfile::Rgb };
    match input::load_page(Path::new(s))
        .map_err(|e| e.to_string())
        .and_then(|p| Raster::from_page(&p, profile).map_err(|e| e.to_string()))
    {
        Ok(r) => unsafe {
            if !out_width.is_null() {
                *out_width = r.width;
            }
            if !out_height.is_null() {
                *out_height = r.height;
            }
            if !out_planes.is_null() {
                *out_planes = r.planes.len() as u32;
            }
            0
        },
        Err(e) => {
            set_last_error(&e);
            3
        }
    }
}

/// Helper for callers that just want the version as a Rust string.
pub fn version_string() -> String {
    CString::from(unsafe { CStr::from_ptr(divemost_rip_version()) })
        .to_string_lossy()
        .into_owned()
}
