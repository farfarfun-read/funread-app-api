use funread_app_core::dictionary::Dictionary;
use std::sync::{Arc, Mutex};

static DICTIONARIES: [Mutex<Option<Arc<Dictionary>>>; 2] = [const { Mutex::new(None) }; 2];

pub(super) fn render(bytes: &[u8]) -> Option<String> {
    let (text, mode, indent, data): (String, u8, usize, Option<String>) =
        serde_json::from_slice(bytes).ok()?;
    if mode > 2 || indent > 4 {
        return None;
    }
    let mut offsets = Vec::new();
    let converted = if mode == 0 {
        text
    } else {
        let traditional = mode == 2;
        let mut slot = DICTIONARIES[usize::from(traditional)].lock().ok()?;
        if slot.is_none() {
            let Some(source) = data else {
                return Some("null".to_string());
            };
            let exclusions = if traditional {
                ""
            } else {
                include_str!("t2s-exclusions.txt")
            };
            *slot = Some(Arc::new(Dictionary::load(&source, exclusions)?));
        }
        let dict = slot.as_ref()?.clone();
        drop(slot);
        let units = dict.convert(&text.encode_utf16().collect::<Vec<_>>(), &mut offsets);
        String::from_utf16(&units).ok()?
    };
    let mut spaces = Vec::new();
    let displayed = if indent == 0 {
        converted
    } else {
        let mut body = String::new();
        let mut pos = 0;
        for line in converted.split_inclusive('\n') {
            if line.starts_with(|c: char| !c.is_whitespace()) {
                body.push_str(&"　".repeat(indent));
                spaces.push([pos, pos + indent * (spaces.len() + 1)]);
            }
            body.push_str(line);
            pos += line.encode_utf16().count();
        }
        body
    };
    serde_json::to_string(&(displayed, offsets, spaces)).ok()
}

pub(crate) fn clear() {
    for slot in &DICTIONARIES {
        if let Ok(mut guard) = slot.lock() {
            *guard = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rendered_offsets_follow_surrogates_and_skip_blank_lines() {
        let json = serde_json::to_vec(&(
            "㓆\n\n书",
            2,
            2,
            include_str!("../../assets/chinese/s2t.txt"),
        ))
        .unwrap();
        let result: serde_json::Value = serde_json::from_str(&render(&json).unwrap()).unwrap();
        assert_eq!(
            result,
            serde_json::json!(["　　𠗣\n\n　　書", [[1, 2]], [[0, 2], [4, 8]]])
        );
        clear();
    }

    #[test]
    fn reader_tables_cover_contextual_characters_and_exclusions() {
        for (data, exceptions, input, expected) in [
            (
                include_str!("../../assets/chinese/s2t.txt"),
                "",
                "干部 干杯 发型 发现 㓆",
                "幹部 乾杯 髮型 發現 𠗣",
            ),
            (
                include_str!("../../assets/chinese/t2s.txt"),
                include_str!("t2s-exclusions.txt"),
                "書 機車 槃 𠗣",
                "书 機車 槃 㓆",
            ),
        ] {
            let dict = Dictionary::load(data, exceptions).unwrap();
            let result = dict.convert(&input.encode_utf16().collect::<Vec<_>>(), &mut Vec::new());
            assert_eq!(String::from_utf16(&result).unwrap(), expected);
        }
    }
}
