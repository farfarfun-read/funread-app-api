pub mod aloud;
pub mod backup;
mod bookmarks;
pub mod books;
pub mod cache;
pub mod chapters;
pub(crate) mod chinese;
pub(crate) mod complete;
pub(crate) mod database;
mod dav;
pub mod epub;
mod favorites;
mod feeds;
pub mod imports;
mod keyboard;
mod legacy_source;
pub mod maintenance;
pub mod manga;
pub mod network;
pub mod page_keys;
pub mod preferences;
pub mod progress;
pub mod rate;
pub mod reader_settings;
pub(crate) mod records;
pub mod rule_json;
pub mod rules;
mod script;
pub mod search;
pub mod shelf;
mod source_draft;
mod source_policy;
pub mod sources;
pub(crate) mod tap;
pub mod theme;
pub mod update;
pub mod web;

use funread_app_core::{codec, color, pages, svg};

pub(crate) fn json(operation: u32, bytes: &[u8]) -> Option<String> {
    match operation {
        #[cfg(not(target_os = "android"))]
        0 => records::page(bytes),
        #[cfg(not(target_os = "android"))]
        1 => bookmarks::sections(bytes),
        2 => bookmarks::markdown(bytes),
        #[cfg(not(target_os = "android"))]
        3 => favorites::groups(bytes),
        4 => favorites::edit(bytes),
        5 => bookmarks::book_markdown(bytes),
        6 => update::assets(bytes),
        51 => serde_json::to_string(
            &imports::replacement_rows(serde_json::from_slice(bytes).ok()?).ok()?,
        ),
        50 => serde_json::to_string(
            &legacy_source::normalize(serde_json::from_slice(bytes).ok()?).ok()?,
        ),
        49 => {
            let groups: Vec<String> = serde_json::from_slice(bytes).ok()?;
            let groups: Vec<_> = groups.into_iter().map(String::into_bytes).collect();
            serde_json::to_string(&backup::plan(&groups))
        }
        48 => serde_json::to_string(&imports::shared_json_archive(bytes)?),
        47 => {
            let (current, previous, ranges, limit): (i32, i32, Vec<[i32; 2]>, i32) =
                serde_json::from_slice(bytes).ok()?;
            serde_json::to_string(&manga::preload(current, previous, &ranges, limit))
        }
        46 => serde_json::to_string(&maintenance::diagnostic_archive(bytes)?),
        45 => {
            let [remote, local]: [String; 2] = serde_json::from_slice(bytes).ok()?;
            serde_json::to_string(
                &(update::version(
                    &remote.encode_utf16().collect::<Vec<_>>(),
                    &local.encode_utf16().collect::<Vec<_>>(),
                    true,
                    |_| -1,
                ) == 1),
            )
        }
        7 => manga::tones(bytes),
        19 => manga::footer(bytes),
        20 => return manga::matrix(bytes),
        21 => manga::presentation(bytes),
        23 => {
            let (height, lines): (i32, Vec<[f32; 2]>) = serde_json::from_slice(bytes).ok()?;
            serde_json::to_string(&pages::measured_pages(height, &lines)?)
        }
        24 => return feeds::parse(bytes),
        41 => {
            let [path, host]: [String; 2] = serde_json::from_slice(bytes).ok()?;
            serde_json::to_string(imports::route(path.as_bytes(), host.as_bytes()))
        }
        43 => return sources::management_order(bytes),
        44 => serde_json::to_string(&theme::export_reader_package(bytes)?),
        42 => {
            let data: &str = serde_json::from_slice(bytes).ok()?;
            serde_json::to_string(&theme::reader_package(data)?)
        }
        40 => {
            let [chapter, total, page, count]: [i32; 4] = serde_json::from_slice(bytes).ok()?;
            if !(0..total).contains(&chapter) || !(0..count).contains(&page) {
                return None;
            }
            let ratio = progress::reading_ratio(chapter, total, page, count);
            let percent = format!("{:.1}%", ratio * 100.0);
            let label = progress::reading_label(chapter, total, page, count, &percent);
            let [chapters, pages, combined] =
                progress::page_tips(chapter, total, page, count, true, label);
            serde_json::to_string(&(chapters, pages, label, combined))
        }
        39 => return source_policy::decide(bytes),
        38 => {
            let (text, mode): (String, i32) = serde_json::from_slice(bytes).ok()?;
            let tokens = rules::split_rule(&text.encode_utf16().collect::<Vec<_>>(), mode, false);
            let parts: Vec<_> = tokens.iter().map(|s| String::from_utf16_lossy(s)).collect();
            serde_json::to_string(&parts)
        }
        37 => {
            use base64::{Engine, engine::general_purpose::STANDARD};
            let input: String = serde_json::from_slice(bytes).ok()?;
            if input.len() > 24 << 20 {
                return None;
            }
            let svg = svg::Svg::parse(&STANDARD.decode(input).ok()?)?;
            let [w, h] = svg.target(2048, 2048)?;
            let mut pixels = vec![0u8; (w * h * 4) as usize];
            svg.render(&mut pixels, w as u32, h as u32)?;
            serde_json::to_string(&(w, h, STANDARD.encode(pixels)))
        }
        35 => return chinese::render(bytes),
        36 => {
            let (x, y, width, height, actions, playing): (f32, f32, f32, f32, [i32; 9], bool) =
                serde_json::from_slice(bytes).ok()?;
            serde_json::to_string(&tap::action(
                tap::tap_zone(x, y, width, height, false),
                &actions,
                playing,
            ))
        }
        33 => {
            let keys: Vec<String> = serde_json::from_slice(bytes).ok()?;
            serde_json::to_string(imports::import_kind(
                keys.into_iter().map(|s| Some(s.into_bytes())),
            )?)
        }
        31 => {
            let (name, author): (String, String) = serde_json::from_slice(bytes).ok()?;
            let path = progress::file_name(
                &name.encode_utf16().collect::<Vec<_>>(),
                &author.encode_utf16().collect::<Vec<_>>(),
            );
            serde_json::to_string(&String::from_utf16(&path).ok()?)
        }
        29 => return Some(script::execute(bytes)),
        30 => return script::parts(bytes),
        27 => return aloud::utterances(bytes),
        28 => {
            let [mode, index, count, draw]: [i32; 4] = serde_json::from_slice(bytes).ok()?;
            serde_json::to_string(&(
                aloud::next_audio_mode(mode),
                aloud::next_audio(mode, index, count, draw),
            ))
        }
        26 => return manga::chapter(bytes),
        25 => return feeds::decode(bytes),
        10 => return source_draft::edit(bytes),
        12 => return dav::listing(bytes),
        13 => return rule_json::editor_data(bytes),
        16 => return rule_json::clipboard(bytes),
        18 => return rule_json::replacement_clipboard(bytes),
        17 => serde_json::to_string(&tap::CELLS),
        15 => return sources::drag(bytes),
        _ => return None,
    }
    .ok()
}

pub(crate) fn light_theme(argb: u32) -> bool {
    let [_, r, g, b] = argb.to_be_bytes();
    color::luminance(r, g, b) >= 0.5
}

pub fn web_dav_root(url: &[u16], directory: &[u16]) -> Vec<u16> {
    let mut root = codec::trim_utf16(url).to_vec();
    if root.is_empty() {
        root.extend("https://dav.jianguoyun.com/dav/".encode_utf16());
    }
    let slash = u16::from(b'/');
    if root.last() != Some(&slash) {
        root.push(slash);
    }
    // Existing installations can have a directory with its own leading or trailing slash.
    let directory = codec::trim_utf16(directory);
    if !directory.is_empty() {
        root.extend_from_slice(directory);
        root.push(slash);
    }
    root
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalid_requests_never_produce_a_partial_result() {
        assert!(json(6, b"[]").is_none());
        for operation in 0..=5 {
            assert!(json(operation, b"{").is_none());
        }
    }

    #[test]
    fn default_root_and_explicit_slashes_match_existing_installations() {
        let root = |url: &str, dir: &str| {
            let url = url.encode_utf16().collect::<Vec<_>>();
            let dir = dir.encode_utf16().collect::<Vec<_>>();
            String::from_utf16(&web_dav_root(&url, &dir)).unwrap()
        };
        assert_eq!(root(" ", ""), "https://dav.jianguoyun.com/dav/");
        assert_eq!(root(" https://a ", " /雪/ "), "https://a//雪//");
    }
}

#[test]
fn page_progress_reserves_full_percentage_for_last_page() {
    assert_eq!(
        json(40, b"[0,1,9998,10000]").unwrap(),
        r#"["1/1","9999/10000","99.9%","9999/10000  99.9%"]"#
    );
    assert_eq!(
        json(40, b"[3,4,1,2]").unwrap(),
        r#"["4/4","2/2","100.0%","2/2  100.0%"]"#
    );
    assert!(json(40, b"[0,1,0,0]").is_none());
}
