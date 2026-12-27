use funread_app_core::barcode::scan;
use std::{
    ffi::{CString, c_char},
    ptr,
};

pub(crate) fn encode(text: &str) -> Option<String> {
    use base64::Engine;
    let pixels = funread_app_core::barcode::encode(text, 240)?;
    serde_json::to_string(&base64::engine::general_purpose::STANDARD.encode(pixels)).ok()
}

/// # Safety
/// The caller keeps the frame readable for len bytes until return. Free the result with funread_free.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn funread_scan(
    data: *const u8,
    len: usize,
    width: u32,
    height: u32,
    stride: usize,
    gallery: bool,
) -> *mut c_char {
    if data.is_null() || len > isize::MAX as usize {
        return ptr::null_mut();
    }
    let pixels = unsafe { std::slice::from_raw_parts(data, len) };
    // Contain malformed symbols at the native boundary and preserve NULs in decoded text.
    std::panic::catch_unwind(|| scan(pixels, width, height, stride, gallery))
        .ok()
        .flatten()
        .and_then(|text| serde_json::to_vec(&text).ok())
        .and_then(|bytes| CString::new(bytes).ok())
        .map_or(ptr::null_mut(), CString::into_raw)
}
