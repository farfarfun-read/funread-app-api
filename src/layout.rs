use funread_app_core::{page_motion, selection::page_hit};

#[unsafe(no_mangle)]
pub extern "C" fn funread_reader_target(kind: i32, manga: bool) -> i32 {
    crate::api::books::reader(kind, manga)
}

#[unsafe(no_mangle)]
pub extern "C" fn funread_line_style(
    optimize: bool,
    overflow: bool,
    text_only: bool,
    message: bool,
    spacing: bool,
    reading: bool,
    hits: bool,
    ink: bool,
    normal: bool,
    image: bool,
) -> i32 {
    funread_app_core::typography::line_style(
        optimize,
        overflow,
        text_only,
        message,
        spacing,
        (reading, i32::from(hits)),
        (ink, normal, image),
    )
}

#[unsafe(no_mangle)]
pub extern "C" fn funread_reader_touch(
    previous: i32,
    event: i32,
    dx: f32,
    dy: f32,
    slop: i32,
    selected: bool,
    dragged: bool,
) -> i32 {
    page_motion::touch(previous, event, [dx, dy], slop, selected, dragged) as i32
}

#[unsafe(no_mangle)]
pub extern "C" fn funread_horizontal_drag(
    sx: f32,
    sy: f32,
    x: f32,
    y: f32,
    pointers: i32,
    threshold: i32,
    direction: i32,
    last: f32,
) -> i32 {
    page_motion::horizontal_drag([sx, sy], [x, y], pointers, threshold, direction, last)
}

#[unsafe(no_mangle)]
pub extern "C" fn funread_page_drag(x: f32, y: f32, threshold: i32) -> bool {
    page_motion::drag(x, y, threshold)
}

#[unsafe(no_mangle)]
pub extern "C" fn funread_fling_pixels(time: f32, distance: i32) -> i32 {
    page_motion::fling_pixels(time, distance)
}

/// # Safety
/// Flutter keeps the three doubles of the motion buffer pinned for this leaf call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn funread_auto_page_step(
    motion: *mut [f64; 3],
    height: i32,
    seconds: i32,
    elapsed: i64,
    scroll: bool,
) -> bool {
    funread_app_core::auto_page::step(unsafe { &mut *motion }, height, seconds, elapsed, scroll)
}

/// # Safety
/// Flutter supplies writable, aligned storage for 23 floats during this leaf call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn funread_curl_geometry(
    width: f32,
    cx: f32,
    cy: f32,
    x: f32,
    y: f32,
    output: *mut [f32; 23],
) {
    unsafe { output.write(page_motion::curl_geometry(width, cx, cy, x, y)) };
}

/// # Safety
/// Flutter supplies count layout integers and four separate writable result integers.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn funread_page_hit(
    data: *const i32,
    count: usize,
    result: *mut [i32; 4],
    x: f32,
    y: f32,
    offset: f32,
    drag: bool,
    half: i32,
) -> bool {
    if data.is_null() || result.is_null() || count > isize::MAX as usize / 4 {
        return false;
    }
    let layout = unsafe { std::slice::from_raw_parts(data, count) };
    let Some(hit) = page_hit(layout, x, y, offset, drag, half) else {
        return false;
    };
    unsafe { result.write(hit) };
    true
}

#[unsafe(no_mangle)]
pub extern "C" fn funread_selection_anchor(expanded: bool, top: i32, bottom: i32, end: i32) -> i32 {
    funread_app_core::selection::anchor(expanded, top, bottom, end)
}

/// # Safety
/// Flutter pins count words and advances, and a separate buffer for count + 1
/// pairs of UTF-16 end offsets and f32 width bits for the duration of this call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn funread_zh_lines(
    words: *const i32,
    advances: *const f32,
    count: usize,
    width: f32,
    chinese: f32,
    indent: usize,
    output: *mut i32,
) -> usize {
    if count == 0
        || count >= isize::MAX as usize / 8
        || words.is_null()
        || advances.is_null()
        || output.is_null()
        || !width.is_finite()
        || !chinese.is_finite()
        || width <= 0.0
        || chinese <= 0.0
        || indent > count
    {
        return 0;
    }
    let words = unsafe { std::slice::from_raw_parts(words, count) };
    let advances = unsafe { std::slice::from_raw_parts(advances, count) };
    let mut length = 0_i32;
    for (&word, &advance) in words.iter().zip(advances) {
        if word > 0xffff || word == -1 || !advance.is_finite() || advance < 0.0 {
            return 0;
        }
        let Some(end) = length.checked_add(if word < 0 { !word } else { 1 }) else {
            return 0;
        };
        length = end;
    }
    let Some(mut rows) =
        funread_app_core::typography::zh_lines(words, advances, width, chinese, indent)
    else {
        return 0;
    };
    // Android counts carried words at paragraph end. Flutter needs all UTF-16
    // units there, including a final surrogate pair or combining sequence.
    let size = rows.len();
    if size < 2 || size / 2 > count + 1 {
        return 0;
    }
    rows[size - 2] = length;
    unsafe { output.copy_from_nonoverlapping(rows.as_ptr(), size) };
    size / 2
}

/// # Safety
/// Flutter supplies one aligned eight-float buffer containing press and drag coordinates.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn funread_turn_frame(
    width: i32,
    height: i32,
    forward: bool,
    simulation: bool,
    speed: i32,
    drag: i32,
    data: *mut [f32; 8],
) {
    let [px, py, sx, sy, x, y, _, _] = unsafe { data.read() };
    let frame = page_motion::turn_frame(
        [width, height],
        [px, py],
        (drag != 0).then_some([sx, sy, x, y]),
        forward,
        drag.unsigned_abs() == 2,
        simulation,
        speed,
    );
    unsafe { data.write(frame) };
}

/// # Safety
/// Flutter supplies writable, aligned storage for three floats during this leaf call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn funread_turn_layers(
    width: i32,
    offset: f32,
    forward: bool,
    cover: bool,
    output: *mut [f32; 3],
) -> bool {
    let Some(layers) = page_motion::turn_layers(width, offset, forward, cover) else {
        return false;
    };
    unsafe { output.write(layers) };
    true
}

/// # Safety
/// Flutter supplies count packed layout integers and a separate writable array of seven cursor integers.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn funread_drag_cursor(
    layout: *const i32,
    count: usize,
    state: *mut [i32; 7],
    x: f32,
    y: f32,
) -> bool {
    if layout.is_null() || state.is_null() || count > isize::MAX as usize / 4 {
        return false;
    }
    let layout = unsafe { std::slice::from_raw_parts(layout, count) };
    funread_app_core::selection::drag_cursor(layout, unsafe { &mut *state }, x, y).is_some()
}

#[cfg(test)]
mod tests {
    use super::funread_zh_lines;

    #[test]
    fn chinese_breaks_keep_paired_punctuation_and_complete_utf16_clusters() {
        let mut output = [0; 10];
        let mut lines = |words: &[i32; 4]| {
            let length = unsafe {
                funread_zh_lines(
                    words.as_ptr(),
                    [10.0; 4].as_ptr(),
                    4,
                    20.0,
                    10.0,
                    0,
                    output.as_mut_ptr(),
                )
            };
            output[..length * 2]
                .iter()
                .step_by(2)
                .copied()
                .collect::<Vec<_>>()
        };
        assert_eq!(lines(&[1, '！' as i32, '》' as i32, !2]), [3, 5]);
        assert_eq!(lines(&[1, 2, '。' as i32, !2]), [1, 3, 5]);
        assert!(lines(&[1, 2, 3, -1]).is_empty());
    }
}
