use funread_app_core::barcode::scan;
use std::{
    ffi::{CString, c_char},
    ptr,
};

pub(crate) fn encode(input: &[u8]) -> Option<String> {
    use base64::Engine;
    // Keep the existing pairing-code input and dimensions. Android shares
    // source JSON as a 640px QR code with UTF-8, level L and a one-module margin.
    #[derive(serde::Deserialize)]
    #[serde(untagged, deny_unknown_fields)]
    enum Request {
        Pair(String),
        Share { source: String },
    }
    let (text, side) = match serde_json::from_slice(input).ok()? {
        Request::Pair(text) => (text, 240),
        Request::Share { source } if source.len() <= 2953 => (source, 640),
        Request::Share { .. } => return None,
    };
    let pixels = funread_app_core::barcode::encode(&text, side)?;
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

#[cfg(test)]
mod tests {
    use super::*;
    use base64::{Engine, engine::general_purpose::STANDARD};
    use serde_json::json;

    #[test]
    fn transfer_and_shared_sources_preserve_their_dimensions_and_unicode() {
        let text = r#"{"bookSourceName":"合成😀","bookSourceUrl":"https://example.invalid"}"#;
        for (request, size) in [(json!(text), 240), (json!({"source":text}), 640)] {
            let encoded = encode(request.to_string().as_bytes()).unwrap();
            let bytes = STANDARD
                .decode(serde_json::from_str::<String>(&encoded).unwrap())
                .unwrap();
            assert_eq!(bytes.len(), (size * size) as usize);
            assert_eq!(
                scan(&bytes, size, size, size as usize, false).as_deref(),
                Some(text)
            );
        }
        for request in [
            json!({"source":"雪".repeat(985)}),
            json!({"source":"", "size":1024}),
            json!({"source":null}),
        ] {
            assert!(encode(request.to_string().as_bytes()).is_none());
        }
    }
}
