// ImportOldData adapts the flat Android format without running scripts or fetching links.
use regex::Regex;
use serde_json::{Value, json};
use std::sync::LazyLock;

fn rule(old: String) -> Option<String> {
    static VERBATIM: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)^(?:@css:|@xpath:|//|##|:)|@js:|<js>").unwrap());
    if old.trim().is_empty() {
        return None;
    }
    let body = old.strip_prefix('-').unwrap_or(&old);
    let body = body.strip_prefix('+').unwrap_or(body);
    if VERBATIM.is_match(body) {
        return Some(old);
    }
    let prefix = &old[..old.len() - body.len()];
    // The Android converter expands single # separators in the original expression.
    let mut text = if body.contains('#') && !body.contains("##") {
        old.replace('#', "##")
    } else {
        body.to_owned()
    };
    if text.contains('|') && !text.contains("||") {
        let end = text.find("##").unwrap_or(text.len());
        text = text[..end].replace('|', "||") + &text[end..];
    }
    if !text.contains("&&") && !text.contains("http") && !text.starts_with('/') {
        text = text.replace('&', "&&");
    }
    Some(format!("{prefix}{text}"))
}

fn pretty(value: &Value) -> String {
    serde_json::to_string_pretty(value)
        .unwrap()
        .replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029")
}

fn url(mut raw: String) -> Result<Option<String>, &'static str> {
    static HEADER: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)@header:\{[^\r\n]+?\}").unwrap());
    static EXPRESSION: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"\{\{[^\r\n]+?\}\}").unwrap());
    static PAGE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"<searchPage([-+]1)>|searchPage([-+]1)").unwrap());
    if raw.trim().is_empty() {
        return Ok(None);
    }
    if raw
        .get(..4)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("<js>"))
    {
        return Ok(Some(
            raw.replace("=searchKey", "={{key}}")
                .replace("=searchPage", "={{page}}"),
        ));
    }
    let mut options = json!({});
    if let Some(header) = HEADER.find(&raw) {
        options["headers"] = Value::from(&header.as_str()[8..]);
        raw = raw.replace(header.as_str(), "");
    }
    let mut parts = raw.split('|');
    let path = parts.next().unwrap_or_default();
    if let Some(charset) = parts.next() {
        options["charset"] = Value::from(charset.split('=').nth(1).ok_or("旧书源字符集格式无效")?);
    }
    // Preserve existing {{...}} expressions and literal $0, $1 in the URL.
    let convert = |part: &str| {
        let part = part
            .replace('{', "<")
            .replace('}', ">")
            .replace("searchKey", "{{key}}");
        PAGE.replace_all(&part, "{{page$1$2}}")
            .replace("searchPage", "{{page}}")
    };
    let mut converted = String::new();
    let mut start = 0;
    for item in EXPRESSION.find_iter(path) {
        converted.push_str(&convert(&path[start..item.start()]));
        converted.push_str(
            &item
                .as_str()
                .replace("searchKey", "key")
                .replace("searchPage", "page"),
        );
        start = item.end();
    }
    converted.push_str(&convert(&path[start..]));
    let mut parts = converted.split('@');
    let mut result = parts.next().unwrap_or_default().to_owned();
    if let Some(body) = parts.next() {
        options["method"] = Value::from("POST");
        options["body"] = Value::from(body);
    }
    if options != json!({}) {
        result.push(',');
        result.push_str(&pretty(&options));
    }
    Ok(Some(result))
}

fn explore_urls(raw: String) -> Result<Option<String>, &'static str> {
    static SEPARATOR: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(&&|\r?\n)+").unwrap());
    static INDENT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\n\s*").unwrap());
    if raw.starts_with("@js:") || raw.starts_with("<js>") {
        return Ok(Some(raw));
    }
    if !SEPARATOR.is_match(&raw) || raw.trim().is_empty() {
        return url(raw);
    }
    let mut list = Vec::new();
    for entry in SEPARATOR.split(&raw) {
        let item = url(entry.to_owned())?.unwrap_or_else(|| "null".into());
        list.push(INDENT.replace_all(&item, "").into_owned());
    }
    Ok(Some(list.join("\n")))
}

pub(super) fn normalize(old: Value) -> Result<Value, &'static str> {
    if old.get("ruleSearchUrl").is_none() && old.get("ruleFindUrl").is_none() {
        return Ok(old);
    }
    let text = |key: &str| match &old[key] {
        Value::Null => Ok(None),
        Value::String(s) => Ok(Some(s.clone())),
        v @ (Value::Number(_) | Value::Bool(_)) => Ok(Some(v.to_string())),
        _ => Err("旧书源字段格式无效"),
    };
    let explore = explore_urls(text("ruleFindUrl")?.unwrap_or_default())?;
    let mut source = json!({
        "bookSourceUrl": old["bookSourceUrl"].as_str().ok_or("书源地址无效")?,
        "bookSourceName": text("bookSourceName")?.unwrap_or_default(),
        "bookSourceComment": text("bookSourceComment")?.unwrap_or_default(),
        "customOrder": text("serialNumber")?.and_then(|n| n.parse::<i32>().ok()).unwrap_or(0),
        "bookSourceType": i32::from(text("bookSourceType")?.as_deref() == Some("AUDIO")),
        "enabled": !text("enable")?.is_some_and(|s| s.eq_ignore_ascii_case("false")),
        "enabledExplore": explore.as_ref().is_some_and(|s| !s.trim().is_empty()),
        "enabledCookieJar": true, "respondTime": 180000, "weight": 0, "lastUpdateTime": 0,
    });
    for field in [
        "bookSourceGroup",
        "loginUrl",
        "loginUi",
        "loginCheckJs",
        "coverDecodeJs",
    ] {
        if let Some(value) = text(field)? {
            source[field] = value.into();
        }
    }
    if let Some(pattern) = text("ruleBookUrlPattern")? {
        source["bookUrlPattern"] = pattern.into();
    }
    if let Some(ua) = text("httpUserAgent")?.filter(|s| !s.is_empty()) {
        source["header"] = pretty(&json!({"User-Agent":ua})).into();
    }
    if let Some(search) = url(text("ruleSearchUrl")?.unwrap_or_default())? {
        source["searchUrl"] = search.into();
    }
    if let Some(explore) = explore {
        source["exploreUrl"] = explore.into();
    }
    let fields = |prefix: &str, mapping: &[(&str, &str)]| -> Result<Value, &'static str> {
        let mut group = json!({});
        for &(name, suffix) in mapping {
            if let Some(value) = text(&format!("{prefix}{suffix}"))?.and_then(rule) {
                group[name] = value.into();
            }
        }
        Ok(group)
    };
    let list = [
        ("bookList", "List"),
        ("name", "Name"),
        ("author", "Author"),
        ("intro", "Introduce"),
        ("kind", "Kind"),
        ("bookUrl", "NoteUrl"),
        ("coverUrl", "CoverUrl"),
        ("lastChapter", "LastChapter"),
    ];
    source["ruleSearch"] = fields("ruleSearch", &list)?;
    source["ruleExplore"] = fields("ruleFind", &list)?;
    source["ruleBookInfo"] = fields(
        "rule",
        &[
            ("init", "BookInfoInit"),
            ("name", "BookName"),
            ("author", "BookAuthor"),
            ("intro", "Introduce"),
            ("kind", "BookKind"),
            ("coverUrl", "CoverUrl"),
            ("lastChapter", "BookLastChapter"),
            ("tocUrl", "ChapterUrl"),
        ],
    )?;
    source["ruleToc"] = fields(
        "rule",
        &[
            ("chapterList", "ChapterList"),
            ("chapterName", "ChapterName"),
            ("chapterUrl", "ContentUrl"),
            ("nextTocUrl", "ChapterUrlNext"),
        ],
    )?;
    source["ruleContent"] = fields(
        "rule",
        &[
            ("replaceRegex", "BookContentReplace"),
            ("nextContentUrl", "ContentUrlNext"),
        ],
    )?;
    let mut content = text("ruleBookContent")?.and_then(rule).unwrap_or_default();
    if content.starts_with('$') && !content.starts_with("$.") {
        content.remove(0);
    }
    source["ruleContent"]["content"] = content.into();
    Ok(source)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_only_flat_rules_and_leaves_script_expressions_inert() {
        let sample = json!({
            "bookSourceUrl":"s", "bookSourceType":"AUDIO", "enable":"false",
            "ruleSearchUrl":"/find@q=searchKey&p={searchPage+1}|charset=gbk@Header:{\"X\":\"A\"}",
            "ruleFindUrl":"推荐::/a?p=searchPage&&排行::/b/{{searchPage+2}}?q={{searchKey}}\r\n更多::/c/{a,b}",
            "ruleSearchName":"a@text|b@text#(甲|乙)#丙","ruleSearchIntroduce":"a&b",
            "ruleBookContent":"$article@text","ruleContentUrlNext":"@js:result + '#literal&x'",
            "ruleChapterList":"//a|//b", "ruleFindList":"@CSS:#list|other", "httpUserAgent":"a\u{2028}b"
        });
        let raw = crate::api::json(50, &serde_json::to_vec(&sample).unwrap()).unwrap();
        let row: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(row["bookSourceType"], 1);
        assert_eq!(row["enabled"], false);
        assert!(row.get("loginUrl").is_none());
        assert_eq!(row["enabledExplore"], true);
        let options = row["searchUrl"]
            .as_str()
            .unwrap()
            .strip_prefix("/find,")
            .unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(options).unwrap(),
            json!({
                "headers":"{\"X\":\"A\"}","charset":"gbk","method":"POST","body":"q={{key}}&p={{page+1}}"
            })
        );
        assert_eq!(
            row["exploreUrl"],
            "推荐::/a?p={{page}}\n排行::/b/{{page+2}}?q={{key}}\n更多::/c/<a,b>"
        );
        assert_eq!(
            row["ruleSearch"],
            json!({"name":"a@text||b@text##(甲|乙)##丙","intro":"a&&b"})
        );
        assert_eq!(
            row["ruleContent"],
            json!({"content":"article@text","nextContentUrl":"@js:result + '#literal&x'"})
        );
        assert_eq!(row["ruleToc"]["chapterList"], "//a|//b");
        assert_eq!(row["ruleExplore"]["bookList"], "@CSS:#list|other");
        assert!(row["header"].as_str().unwrap().contains("\\u2028"));
        assert_eq!(normalize(row.clone()).unwrap(), row);
        assert!(normalize(json!({"bookSourceUrl":"s","ruleFindUrl":"private|bad"})).is_err());
        assert!(normalize(json!({"bookSourceUrl":"s","ruleSearchUrl":[]})).is_err());
    }
}
