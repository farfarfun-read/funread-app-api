use funread_app_core::codec::trim_utf16;
use funread_app_core::content::{regex_line_end, regex_space};
use serde_json::{Value, json};
use std::collections::HashSet;

// DirectLinkUpload sends a single JSON document. Keep both directions in
// memory so a server-supplied entry name is never used as a local path.
pub(super) fn shared_json_archive(bytes: &[u8]) -> Option<String> {
    use base64::{Engine, engine::general_purpose::STANDARD};
    use std::io::{Cursor, Read, Write};

    const LIMIT: usize = 8 << 20;
    fn name_ok(name: &str) -> bool {
        (6..=255).contains(&name.len())
            && name.to_ascii_lowercase().ends_with(".json")
            && !name.contains(['/', '\\', ':'])
            && !name.chars().any(char::is_control)
    }
    if bytes.len() > 12 << 20 {
        return None;
    }
    let (name, encoded): (Option<String>, &str) = serde_json::from_slice(bytes).ok()?;
    let data = STANDARD.decode(encoded).ok()?;
    if data.is_empty() || data.len() > LIMIT {
        return None;
    }
    let json = if name.is_some() {
        data
    } else {
        let mut zip = zip::ZipArchive::new(Cursor::new(data)).ok()?;
        if zip.len() != 1 {
            return None;
        }
        let file = zip.by_index(0).ok()?;
        let size = file.size();
        if !file.is_file() || !name_ok(&file.name().ok()?) || size == 0 || size > LIMIT as u64 {
            return None;
        }
        let mut json = Vec::new();
        file.take(size + 1).read_to_end(&mut json).ok()?;
        if json.len() as u64 != size {
            return None;
        }
        json
    };
    if !matches!(json.trim_ascii_start().first()?, b'[' | b'{') {
        return None;
    }
    serde_json::from_slice::<serde::de::IgnoredAny>(&json).ok()?;
    let Some(name) = name else {
        return Some(STANDARD.encode(json));
    };
    if !name_ok(&name) {
        return None;
    }
    let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
    let options = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated);
    zip.start_file(name, options).ok()?;
    zip.write_all(&json).ok()?;
    let result = zip.finish().ok()?.into_inner();
    (result.len() <= LIMIT).then(|| STANDARD.encode(result))
}

pub fn route(path: &[u8], host: &[u8]) -> &'static str {
    match (path, host) {
        (b"/bookSource", _) | (b"/importonline", b"booksource") => "bookSource",
        (b"/rssSource", _) | (b"/importonline", b"rsssource") => "rssSource",
        (b"/replaceRule", _) | (b"/importonline", b"replace") => "replaceRule",
        (b"/textTocRule", _) => "txtRule",
        (b"/httpTTS", _) => "httpTts",
        (b"/dictRule", _) => "dictRule",
        (b"/theme", _) => "theme",
        (b"/readConfig", _) => "readConfig",
        (b"/addToBookshelf", _) => "addToBookshelf",
        _ => "detect",
    }
}

pub fn import_kind(keys: impl Iterator<Item = Option<Vec<u8>>>) -> Option<&'static str> {
    let fields = [
        "bookSourceUrl",
        "sourceUrl",
        "pattern",
        "themeName",
        "showRule",
        "name",
        "rule",
        "url",
    ];
    let mut found = [false; 8];
    let mut legacy_replacement = false;
    for key in keys {
        let key = key?;
        legacy_replacement |= key == b"regex";
        if let Some(index) = fields.iter().position(|s| s.as_bytes() == key) {
            found[index] = true;
        }
    }
    Some(match found {
        [true, ..] => "bookSource",
        [_, true, ..] => "rssSource",
        [_, _, true, ..] => "replaceRule",
        [_, _, _, true, ..] => "theme",
        [_, _, _, _, true, ..] => "dictRule",
        [.., true, true, _] => "txtRule",
        [.., true, _, true] => "httpTts",
        _ if legacy_replacement => "replaceRule",
        _ => "",
    })
}

// ReplaceAnalyzer only falls back to the legacy fields for an empty pattern.
// A legacy row without enable/isRegex is disabled and matches literal text.
fn replacement_row(row: Value) -> Result<Value, &'static str> {
    if row["pattern"].as_str().is_some_and(|v| !v.is_empty()) {
        return Ok(row);
    }
    let pattern = row["regex"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or("缺少替换规则")?;
    let text = |key: &str| match &row[key] {
        Value::Null => Ok(None),
        Value::String(value) => Ok(Some(value.clone())),
        value @ (Value::Bool(_) | Value::Number(_)) => Ok(Some(value.to_string())),
        _ => Err("旧替换规则格式无效"),
    };
    let flag = |key: &str| -> Result<bool, &'static str> {
        Ok(text(key)?.is_some_and(|s| s.eq_ignore_ascii_case("true")))
    };
    let order = text("serialNumber")?
        .map(|s| s.parse::<i32>())
        .transpose()
        .map_err(|_| "规则排序无效")?;
    let mut rule = json!({
        "pattern": pattern,
        "name": text("replaceSummary")?.unwrap_or_default(),
        "replacement": text("replacement")?.unwrap_or_default(),
        "isRegex": flag("isRegex")?,
        "isEnabled": flag("enable")?,
        "order": order.unwrap_or(0),
        "scopeTitle": false, "scopeContent": true, "timeoutMillisecond": 3000,
    });
    if let Some(scope) = text("useTo")? {
        rule["scope"] = scope.into();
    }
    if let Some(id) = text("id")? {
        rule["id"] = id.parse::<i64>().map_err(|_| "规则编号无效")?.into();
    }
    Ok(rule)
}

pub(super) fn reviewed_replacement(row: Value, base: &Value) -> Result<Value, &'static str> {
    let mut row = replacement_row(row)?;
    let fields = row.as_object_mut().ok_or("无效的替换规则")?;
    fields.entry("name").or_insert_with(|| "".into());
    fields.entry("replacement").or_insert_with(|| "".into());
    fields.entry("isRegex").or_insert(true.into());
    fields.entry("scopeContent").or_insert(true.into());
    fields.entry("scopeTitle").or_insert(false.into());
    fields.entry("timeoutMillisecond").or_insert(3000.into());
    fields
        .entry("order")
        .or_insert_with(|| base["order"].as_i64().unwrap_or(i64::from(i32::MIN)).into());
    fields
        .entry("isEnabled")
        .or_insert_with(|| base["isEnabled"].as_bool().unwrap_or(true).into());
    Ok(row)
}

pub(super) fn replacement_rows(data: Value) -> Result<Vec<Value>, &'static str> {
    let Value::Array(rows) = data else {
        return Ok(vec![replacement_row(data)?]);
    };
    if rows.len() > 5000 {
        return Err("单次导入限 5000 条规则");
    }
    let mut result = Vec::with_capacity(rows.len());
    for row in rows {
        let row = replacement_row(row)?;
        let pattern = row["pattern"].as_str().ok_or("无效的替换规则")?;
        if row["isRegex"] != false
            && row["isRegex"] != 0
            && (pattern.ends_with('|') && !pattern.ends_with("\\|")
                || super::rules::bounded_regex(pattern).is_err())
        {
            continue;
        }
        result.push(row);
    }
    Ok(result)
}

pub fn append_group(old: &[u16], group: &[u16]) -> Vec<u16> {
    let mut seen = HashSet::new();
    // A newly entered group is one value, even if it contains separators.
    old.split(|&c| matches!(c, 44 | 59 | 0xff0c | 0xff1b))
        .map(trim_utf16)
        .filter(|name| !name.is_empty())
        .chain([group])
        .filter(|name| seen.insert(*name))
        .collect::<Vec<_>>()
        .join(&44)
}

pub fn picker_type(ext: &[u8]) -> u8 {
    match ext {
        b"*" => 1,
        b"txt" | b"xml" => 2,
        _ => 0,
    }
}

pub fn share_has_link(text: &[u16], unicode: bool) -> bool {
    // The original checks each whitespace-delimited token against http.+, not URL syntax.
    text.split(|&c| regex_space(c, unicode)).any(|word| {
        word.len() > 4
            && word.starts_with(&[104, 116, 116, 112])
            && !word[4..]
                .iter()
                .any(|c| matches!(c, 0x85 | 0x2028 | 0x2029))
    })
}

// HandleFileContract mode and action IDs also appear in custom Android intents.
pub fn picker_actions(mode: i32) -> &'static [i32] {
    match mode {
        0 => &[0, 10, 112],
        1 => &[1, 11],
        2 => &[0, 112],
        3 => &[111, 0, 10, 112],
        4 => &[4, 1, 11],
        _ => &[],
    }
}

pub fn file_name(name: &[u16]) -> bool {
    !trim_utf16(name).is_empty()
        && !matches!(name, [46] | [46, 46])
        && !name.iter().any(|c| matches!(c, 0 | 47 | 92))
}

pub fn file_kind(name: &[u16], extra_breaks: bool, fold_i: bool) -> i32 {
    let Some(dot) = name.iter().rposition(|&c| c == 46) else {
        return 0;
    };
    let extension = &name[dot + 1..];
    if !(2..=4).contains(&extension.len())
        || name[..dot].iter().any(|&c| regex_line_end(c, extra_breaks))
    {
        return 0;
    }
    let mut lower = [0; 4];
    for (out, &unit) in lower.iter_mut().zip(extension) {
        *out = match unit {
            0x130 | 0x131 if fold_i => b'i',
            0..=127 => (unit as u8).to_ascii_lowercase(),
            _ => return 0,
        };
    }
    match &lower[..extension.len()] {
        b"txt" | b"epub" | b"umd" | b"pdf" | b"mobi" | b"azw3" | b"azw" => 1,
        b"zip" | b"rar" | b"7z" => 2,
        _ => 0,
    }
}

// EditorKind and EditorInput ordinals. Only book sources accept links and old rule names.
pub fn editor_input(kind: i32, raw: &[u16]) -> i32 {
    if kind == 0 && http_url(raw) {
        return 1;
    }
    let text = trim_utf16(raw);
    let format = match (kind, text) {
        (0..=2, [123, .., 125]) => 2,
        (0 | 2, [91, .., 93]) => 3,
        _ => return 0,
    };
    let contains = |key: &[u8]| {
        text.windows(key.len())
            .any(|part| part.iter().copied().eq(key.iter().map(|&c| u16::from(c))))
    };
    if kind == 0 && (contains(b"ruleSearchUrl") || contains(b"ruleFindUrl")) {
        format + 2
    } else {
        format
    }
}

pub fn http_url(url: &[u16]) -> bool {
    let matches = |scheme: &[u8]| {
        url.len() >= scheme.len()
            && url.iter().zip(scheme).all(|(&c, b)| {
                // Kotlin's ignoreCase also folds the long s in https.
                (c == 0x17f && *b == b's')
                    || u8::try_from(c).is_ok_and(|ascii| ascii.eq_ignore_ascii_case(b))
            })
    };
    matches(b"http://") || matches(b"https://")
}

// Deleting history must also work for entries from older versions with arbitrary text.
pub fn history_action(value: &[u16], known: bool, remove: bool) -> i32 {
    match (remove, known) {
        (true, true) => -1,
        (false, false) if http_url(value) => 1,
        _ => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_replacements_use_the_android_defaults_and_filter_invalid_arrays() {
        let kind = |keys: &[&str]| import_kind(keys.iter().map(|k| Some(k.as_bytes().to_vec())));
        assert_eq!(kind(&["regex", "replaceSummary"]), Some("replaceRule"));
        assert_eq!(kind(&["regex", "bookSourceUrl"]), Some("bookSource"));
        assert_eq!(kind(&["name", "rule", "regex"]), Some("txtRule"));
        let modern = json!({"pattern":"新","regex":"旧","isEnabled":false,"enable":true});
        let old = json!({"pattern":"","regex":"旧","id":"-12","replaceSummary":"排版","replacement":"新",
            "useTo":"书名","serialNumber":"-7","isRegex":true,"enable":"true","name":"不用","isEnabled":false});
        let rows = replacement_rows(
            json!([modern,old,{"regex":"["},{"regex":"(","isRegex":true},
            {"pattern":"错|"},{"pattern":"尾\\|"}]),
        )
        .unwrap();
        assert_eq!(rows.len(), 4);
        assert_eq!(rows[0], modern);
        assert_eq!(
            rows[1],
            json!({"id":-12,"order":-7,"pattern":"旧","name":"排版","replacement":"新",
            "scope":"书名","isRegex":true,"isEnabled":true,"scopeTitle":false,"scopeContent":true,"timeoutMillisecond":3000})
        );
        assert_eq!(rows[2]["isEnabled"], false);
        assert_eq!(rows[2]["isRegex"], false);
        assert!(rows[2].get("id").is_none());
        assert_eq!(rows[3]["pattern"], "尾\\|");
        assert!(replacement_rows(json!({"regex":"(","isRegex":true})).is_ok());
        for bad in [
            json!({"regex":""}),
            json!({"regex":"x","id":"unrelated"}),
            json!({"regex":"x","enable":{}}),
        ] {
            assert!(replacement_rows(bad).is_err());
        }
    }

    #[test]
    fn shared_json_requires_one_bounded_document_without_paths() {
        use base64::{Engine, engine::general_purpose::STANDARD};
        use std::io::{Cursor, Write};

        let convert = |name: Option<&str>, data: &[u8]| {
            let input = serde_json::to_vec(&(name, STANDARD.encode(data))).unwrap();
            shared_json_archive(&input).map(|s| STANDARD.decode(s).unwrap())
        };
        let json = r#"[{"name":"小雪"}]"#.as_bytes();
        let zipped = convert(Some("books.json"), json).unwrap();
        assert_eq!(convert(None, &zipped).unwrap(), json);
        assert!(convert(Some("books.json"), b"invalid").is_none());
        for name in ["../x.json", "C:\\x.json", "x.txt", "x\n.json"] {
            assert!(convert(Some(name), json).is_none());
        }
        let pack = |names: &[&str], body: &[u8]| {
            let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
            for &name in names {
                zip.start_file(name, zip::write::SimpleFileOptions::default())
                    .unwrap();
                zip.write_all(body).unwrap();
            }
            zip.finish().unwrap().into_inner()
        };
        assert!(convert(None, &pack(&["../x.json"], json)).is_none());
        assert!(convert(None, &pack(&["x.json", "y.json"], json)).is_none());
        let mut big = vec![b' '; (8 << 20) + 1];
        big[..2].copy_from_slice(b"{}");
        assert!(convert(None, &pack(&["x.json"], &big)).is_none());
    }

    #[test]
    fn editor_routes_match_the_supported_input_formats() {
        let route = |kind, s: &str| editor_input(kind, &s.encode_utf16().collect::<Vec<_>>());
        assert_eq!(route(0, "HTTPſ://example"), 1);
        assert_eq!(route(0, "　{ruleFindUrl} "), 4);
        assert_eq!(route(0, "[{ruleSearchUrl}]"), 5);
        assert_eq!(route(1, "{ruleFindUrl}"), 2);
        assert_eq!(route(1, "[{}]"), 0);
        assert_eq!(route(2, "[{}]"), 3);
        assert_eq!(route(2, "https://example"), 0);
        assert_eq!(route(5, "{}"), 0);
    }

    #[test]
    fn plain_text_links_follow_the_receivers_case_sensitive_pattern() {
        let matches = |s: &str| share_has_link(&s.encode_utf16().collect::<Vec<_>>(), true);
        assert!(matches("书名　httpx"));
        assert!(matches("line\nhttps://example.invalid"));
        assert!(!matches("HTTP://example.invalid http"));
        assert!(!matches("前缀http://example.invalid"));
    }

    #[test]
    fn import_names_are_single_nonblank_components() {
        let valid = |s: &str| file_name(&s.encode_utf16().collect::<Vec<_>>());
        for name in ["", "　", ".", "..", "/dir", "x/../雪", "a\\b", "a\0b", "a/"] {
            assert!(!valid(name));
        }
        assert!(valid("第一卷 😀.epub"));
        assert!(valid(".hidden"));
    }

    #[test]
    fn imports_use_only_the_last_extension() {
        let kind = |s: &str| file_kind(&s.encode_utf16().collect::<Vec<_>>(), true, false);
        assert_eq!(kind("雪😀.zip.ePub"), 1);
        assert_eq!(kind(".7Z"), 2);
        assert_eq!(kind("mobi"), 0);
        assert_eq!(kind("book.txt "), 0);
        assert_eq!(kind("book.zİp"), 0);
        assert_eq!(kind("one\ntwo.rar"), 0);
        assert_eq!(kind("one\x0ctwo.zip"), 0);
        let name: Vec<_> = "one\x0ctwo.zİp".encode_utf16().collect();
        assert_eq!(file_kind(&name, false, true), 2);
        assert_eq!(file_kind(&[0xd800, 46, 84, 120, 116], true, false), 1);
    }

    #[test]
    fn online_history_ignores_pasted_rules_and_keeps_duplicate_order() {
        let url: Vec<_> = "HtTpS://example.invalid".encode_utf16().collect();
        assert_eq!(history_action(&url, false, false), 1);
        assert_eq!(history_action(&url, true, false), 0);
        assert_eq!(history_action(&[123, 125], false, false), 0);
        assert_eq!(history_action(&[123, 125], true, true), -1);
        assert_eq!(history_action(&url, false, true), 0);
    }

    #[test]
    fn imported_groups_retain_insertion_order() {
        let units = |s: &str| s.encode_utf16().collect::<Vec<_>>();
        let append_group = |old: &str, group: &str| {
            String::from_utf16(&append_group(&units(old), &units(group))).unwrap()
        };
        assert_eq!(append_group("a； b; a，", "a"), "a,b");
        assert_eq!(append_group(" a ;b ", "a,b"), "a,b,a,b");
        assert_eq!(append_group("\u{1c}雪\u{85}", "雪"), "雪\u{85},雪");
    }
}
