use super::{network, rate, rules, search};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashSet};
use std::net::IpAddr;
use std::sync::LazyLock;
use std::time::Instant;

#[derive(Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
enum RequestKind {
    Document,
    Script,
    Speech,
    Audio,
    Book,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
enum PageKind {
    Directory,
    Chapter,
    Feed,
}

#[derive(Deserialize)]
#[serde(
    tag = "action",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
enum Policy {
    Selector {
        rule: String,
        count: Option<i32>,
    },
    RegexRows {
        rule: String,
        text: String,
    },
    RegexFilter {
        pattern: String,
        values: Vec<String>,
    },
    Replace {
        pattern: String,
        replacement: String,
        text: String,
        first: bool,
    },
    BookUrl {
        pattern: String,
        url: String,
    },
    SpeechContent {
        pattern: String,
        mime: String,
    },
    WordCount {
        value: String,
    },
    ChapterHtml {
        value: String,
    },
    RssResource {
        url: String,
        blacklist: Option<String>,
        whitelist: Option<String>,
    },
    Address {
        address: IpAddr,
    },
    Request {
        kind: RequestKind,
        method: String,
        headers: Vec<(String, String)>,
        #[serde(default)]
        speech_login: bool,
    },
    Redirect {
        kind: RequestKind,
        method: String,
        status: u16,
        origin: String,
        target: String,
        authenticated: bool,
    },
    Session {
        origin: String,
        target: String,
        active: bool,
        enabled: bool,
        revision: Option<i64>,
    },
    Rate {
        key: String,
        rule: Option<String>,
    },
    Batch {
        count: usize,
        limit: Option<usize>,
    },
    Search {
        key: String,
        precision: bool,
        rows: Vec<(String, String, String)>,
    },
    Pages {
        kind: PageKind,
        seen: Vec<String>,
        links: Vec<String>,
        next_chapter: Option<String>,
    },
}

fn public(address: IpAddr) -> bool {
    match address.to_canonical() {
        IpAddr::V4(ip) => {
            let [a, b, c, _] = ip.octets();
            !(ip.is_private()
                || ip.is_loopback()
                || ip.is_link_local()
                || ip.is_documentation()
                || a == 0
                || a >= 224
                || (a == 100 && (64..=127).contains(&b))
                || (a == 192 && b == 0 && c == 0)
                || (a == 198 && matches!(b, 18 | 19)))
        }
        IpAddr::V6(ip) => {
            let [a, b, ..] = ip.segments();
            (0x2000..=0x3fff).contains(&a)
                && !(a == 0x2001 && (b < 0x200 || b == 0xdb8))
                && a != 0x2002
                && a != 0x3fff
        }
    }
}

fn pages(
    kind: PageKind,
    seen: Vec<String>,
    links: Vec<String>,
    next_chapter: Option<String>,
) -> Result<Value, &'static str> {
    let (limit, error) = match kind {
        PageKind::Directory => (100, "目录翻页重复或过多"),
        PageKind::Chapter => (50, "正文翻页重复或过多"),
        PageKind::Feed => (100, "订阅翻页重复或过多"),
    };
    let count = seen.len();
    if count == 0 || count > limit {
        return Err(error);
    }
    let mut visited: HashSet<_> = seen.into_iter().collect();
    if visited.len() != count {
        return Err(error);
    }
    let mut result = Vec::new();
    let first = count == 1 && !matches!(kind, PageKind::Feed);
    let fan_out = network::page_action(links.len() as i32, first, false, false) == 2;
    for link in links {
        if Some(&link) == next_chapter.as_ref() {
            break;
        }
        if visited.insert(link.clone()) {
            if visited.len() > limit {
                if matches!(kind, PageKind::Feed) {
                    break;
                }
                return Err(error);
            }
            result.push(link);
        } else if !fan_out && !matches!(kind, PageKind::Feed) {
            return Err(error);
        }
        if !fan_out {
            break;
        }
    }
    Ok(json!({"links":result, "fanOut":fan_out}))
}

fn regex_rows(rule: &str, mut text: String) -> Result<Value, &'static str> {
    let start = Instant::now();
    let too_large = "正则提取内容过长或结果过多";
    let invalid = "正则表达式无效或过于复杂";
    if text.len() > 16 << 20 || rule.len() > 65536 {
        return Err(too_large);
    }
    let mut patterns = rule.split("&&").filter(|p| !p.trim().is_empty()).peekable();
    let mut size = 0usize;
    let mut count = 0;
    while let Some(pattern) = patterns.next() {
        let rule = rules::bounded_regex(pattern).map_err(|_| invalid)?;
        let last = patterns.peek().is_none();
        let mut rows = Vec::new();
        let mut next = String::new();
        for matched in rule.captures_iter(&text) {
            let matched = matched.map_err(|_| invalid)?;
            count += matched.len();
            if count > 250_000 || start.elapsed().as_secs() >= 3 {
                return Err(too_large);
            }
            if last {
                let mut row = Vec::with_capacity(matched.len());
                for group in matched.iter() {
                    let value = group.map_or("", |m| m.as_str());
                    size += value.len();
                    if size > 16 << 20 {
                        return Err(too_large);
                    }
                    row.push(value);
                }
                rows.push(row);
            } else {
                next.push_str(matched.get(0).ok_or(invalid)?.as_str());
            }
        }
        if last || next.is_empty() {
            return Ok(json!({"rows":rows}));
        }
        text = next;
    }
    Err(invalid)
}

fn plan(policy: Policy) -> Result<Value, &'static str> {
    Ok(match policy {
        Policy::RegexRows { rule, text } => return regex_rows(&rule, text),
        Policy::RegexFilter { pattern, values } => {
            let invalid = "选择器正则表达式无效或过于复杂";
            if values.len() > 100_000 || values.iter().map(String::len).sum::<usize>() > 16 << 20 {
                return Err("选择器内容过长或结果过多");
            }
            let start = Instant::now();
            let rule = rules::bounded_regex(&pattern).map_err(|_| invalid)?;
            let mut indexes = Vec::new();
            for (index, text) in values.iter().enumerate() {
                if rule.is_match(text).map_err(|_| invalid)? {
                    indexes.push(index);
                }
                if start.elapsed().as_secs() >= 3 {
                    return Err(invalid);
                }
            }
            json!({"indexes":indexes})
        }
        Policy::Replace {
            pattern,
            replacement,
            text,
            first,
        } => {
            let value = super::database::Store::source_replace(&text, pattern, replacement, first)
                .map_err(|_| "书源替换失败，规则或结果超出限制")?;
            json!({"text":value})
        }
        Policy::Selector { rule, count } => {
            if rule.len() > 8192 || count.is_some_and(|n| !(0..=100_000).contains(&n)) {
                return Err("选择器或结果过长");
            }
            let units = rule.encode_utf16().collect::<Vec<_>>();
            let spec = rules::selector_specs(&units).map_err(|_| "选择器索引无效")?;
            let mut result = json!({"end":spec[0]});
            if let Some(len) = count
                && spec[1] != 32
            {
                if (spec.len() / 3) * len as usize > 8_000_000 {
                    return Err("选择器区间过多");
                }
                result["indexes"] = json!(
                    rules::selector_indexes(len, &spec[2..], spec[1] == 33)
                        .map_err(|_| "选择器区间无效")?
                );
            }
            result
        }
        Policy::BookUrl { pattern, url } => {
            if pattern.is_empty() || pattern.len() > 8192 {
                return Err("详情地址匹配规则为空或过长");
            }
            let matched = fancy_regex::RegexBuilder::new(&format!(r"\A(?:{pattern})\z"))
                .backtrack_limit(100_000)
                .delegate_size_limit(2 << 20)
                .build()
                .and_then(|rule| rule.is_match(&url))
                .map_err(|_| "详情地址匹配规则错误或过于复杂")?;
            json!({"matched":matched})
        }
        Policy::SpeechContent { pattern, mime } => {
            // HttpReadAloudService checks the complete MIME type before the
            // first playback byte. Bound regex work for imported rules.
            let mime = mime.split(';').next().unwrap_or_default().trim();
            let matched = if mime.is_empty() {
                true
            } else if mime.starts_with("text/") || mime == "application/json" {
                false
            } else if pattern.trim().is_empty() {
                true
            } else {
                let invalid = "朗读音频类型规则错误或过于复杂";
                if pattern.len() > 8192 || mime.len() > 1024 {
                    return Err(invalid);
                }
                fancy_regex::RegexBuilder::new(&format!(r"\A(?:{pattern})\z"))
                    .backtrack_limit(100_000)
                    .delegate_size_limit(2 << 20)
                    .build()
                    .and_then(|rule| rule.is_match(mime))
                    .map_err(|_| invalid)?
            };
            json!({"matched":matched})
        }
        Policy::WordCount { value } => {
            json!({"label":super::books::word_count_label(0, Some(&value))})
        }
        Policy::ChapterHtml { value } => {
            use funread_app_core::html;
            if value.len() > 32 << 20 {
                return Err("正文过大");
            }
            let formatted =
                html::format_html(&value.encode_utf16().collect::<Vec<_>>(), true, true, |c| {
                    Some(c.is_numeric())
                })
                .ok_or("正文解析失败")?;
            let decoded = formatted
                .contains(&38)
                .then(|| html::unescape_html4(&formatted))
                .flatten();
            let body = String::from_utf16_lossy(decoded.as_deref().unwrap_or(&formatted));
            // Indentation belongs to the rendering layer, including after changing styles.
            let mut text = String::with_capacity(body.len());
            for line in body.split_inclusive('\n') {
                text.push_str(line.strip_prefix("　　").unwrap_or(line));
            }
            json!({"text": text})
        }
        Policy::RssResource {
            url,
            blacklist,
            whitelist,
        } => {
            // ReadRssActivity gives a non-empty blacklist precedence over the whitelist.
            let mut allowed = true;
            for (deny, patterns) in [(true, blacklist), (false, whitelist)] {
                let Some(patterns) = patterns else { continue };
                if patterns.len() > 65536 || url.len() > 65536 {
                    return Err("订阅资源规则或地址过长");
                }
                let mut rules = patterns
                    .split(',')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .peekable();
                if rules.peek().is_none() {
                    continue;
                }
                allowed = deny;
                for (index, rule) in rules.enumerate() {
                    if index >= 128 || rule.len() > 8192 {
                        return Err("订阅资源规则过多或过长");
                    }
                    if url.starts_with(rule)
                        || fancy_regex::RegexBuilder::new(&format!(r"\A(?:{rule})\z"))
                            .backtrack_limit(100_000)
                            .delegate_size_limit(2 << 20)
                            .build()
                            .and_then(|regex| regex.is_match(&url))
                            .unwrap_or(false)
                    {
                        allowed = !deny;
                        break;
                    }
                }
                break;
            }
            json!({"allowed":allowed})
        }
        Policy::Address { address } => json!({"allowed": public(address)}),
        Policy::Session {
            origin,
            target,
            active,
            enabled,
            revision,
        } => {
            let secure = target.strip_prefix("https://").is_some_and(|host| {
                !host.is_empty()
                    && !host.contains(['@', '/', '?', '#'])
                    && !host.contains(char::is_whitespace)
            });
            json!({"allowed": secure && active && enabled && revision.is_some() && origin == target})
        }
        Policy::Request {
            kind,
            method,
            headers,
            speech_login,
        } => {
            let method = method.to_ascii_uppercase();
            match method.as_str() {
                "GET" => {}
                "HEAD" if kind == RequestKind::Book => {}
                "POST" if !matches!(kind, RequestKind::Script | RequestKind::Book) => {}
                _ => return Err("请求方法不支持"),
            }
            let mut safe = BTreeMap::new();
            for (key, value) in headers {
                let name = key.to_ascii_lowercase();
                if matches!(
                    name.as_str(),
                    "accept" | "accept-language" | "user-agent" | "content-type"
                ) {
                    if value.contains(char::is_control) || value.len() > 8192 {
                        return Err("请求头无效");
                    }
                    safe.insert(name, value);
                }
            }
            let (seconds, mib) = match kind {
                RequestKind::Script => (35, 4),
                RequestKind::Book if method == "HEAD" => (12, 0),
                RequestKind::Audio | RequestKind::Book => (900, 512),
                _ => (35, 16),
            };
            // A speech login is a separate per-engine user action. A source
            // script or an arbitrary Cookie rule cannot opt into a session.
            let session = match kind {
                RequestKind::Script => false,
                RequestKind::Speech => speech_login,
                _ => true,
            };
            json!({"method": method, "headers":safe, "maxRequests":6,
                "timeout":seconds, "limit":mib << 20, "session":session})
        }
        Policy::Redirect {
            kind,
            method,
            status,
            origin,
            target,
            authenticated,
        } => {
            if !matches!(status, 301..=303 | 307..=308)
                || !matches!(method.as_str(), "GET" | "POST")
            {
                return Err("重定向无效");
            }
            if matches!(kind, RequestKind::Speech)
                && method == "POST"
                && matches!(status, 307..=308)
            {
                return Err("拒绝重复提交朗读正文");
            }
            if origin != target {
                if authenticated {
                    return Err("登录请求不可跨站跳转");
                }
                match kind {
                    RequestKind::Script => return Err("脚本请求不可跨站跳转"),
                    RequestKind::Speech => return Err("在线朗读服务不可跨站跳转"),
                    _ if method == "POST" && status != 303 => return Err("拒绝跨站重发数据"),
                    _ => {}
                }
            }
            json!({"method":if matches!(status,301..=303) {"GET"} else {method.as_str()}})
        }
        Policy::Batch { count, limit } => {
            // AppConfig.threadCount defaults to 16, AppConst.MAX_THREAD limits the pool to 9.
            json!({"workers":count.min(limit.unwrap_or(16).clamp(1,9))})
        }
        Policy::Search {
            key,
            precision,
            rows,
        } => {
            let rows: Vec<_> = rows
                .into_iter()
                .map(|(name, author, source)| search::Row {
                    name: name.into_bytes(),
                    author: author.into_bytes(),
                    origins: vec![source.as_bytes().to_vec()],
                    source: source.into_bytes(),
                })
                .collect();
            let order = search::merge(key.as_bytes(), precision, 0, &rows);
            let (first, links) = order[1..].split_at(order[0] as usize);
            let mut groups = vec![Vec::new(); rows.len()];
            for &i in first {
                groups[i as usize].push(i);
            }
            for &[i, other] in links.as_chunks::<2>().0 {
                groups[i as usize].push(other);
            }
            json!({"groups":first.iter().map(|&i| &groups[i as usize]).collect::<Vec<_>>()})
        }
        Policy::Rate { key, rule } => {
            static START: LazyLock<Instant> = LazyLock::new(Instant::now);
            let now = START.elapsed().as_millis() as i64;
            let delay = rate::source_wait(key.as_bytes(), rule.as_deref().map(str::as_bytes), now);
            json!({"delay":delay.max(0), "release":delay == 0 && rule.is_some()})
        }
        Policy::Pages {
            kind,
            seen,
            links,
            next_chapter,
        } => return pages(kind, seen, links, next_chapter),
    })
}

pub(super) fn decide(input: &[u8]) -> Option<String> {
    let result =
        plan(serde_json::from_slice(input).ok()?).unwrap_or_else(|error| json!({"error":error}));
    serde_json::to_string(&result).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn apply(value: Value) -> Value {
        serde_json::from_str(&decide(value.to_string().as_bytes()).unwrap()).unwrap()
    }

    #[test]
    fn selector_regex_finds_substrings_in_separate_fields_with_a_single_bounded_pattern() {
        let filter = |pattern: &str| {
            apply(
                json!({"action":"regexFilter","pattern":pattern,"values":["小雪","起始","雪","雪山",""]}),
            )
        };
        assert_eq!(filter("雪")["indexes"], json!([0, 2, 3]));
        assert_eq!(filter("^雪(?!山)")["indexes"], json!([2]));
        assert_eq!(filter("^$")["indexes"], json!([4]));
        assert!(filter("(")["error"].is_string());
        assert!(filter(&"x".repeat(8193))["error"].is_string());
    }

    #[test]
    fn selectors_retain_utf16_prefix_and_check_ranges_before_allocating() {
        let select = |rule, count| apply(json!({"action":"selector", "rule":rule, "count":count}));
        assert_eq!(select("a[data-x=12]", 1), json!({"end":12}));
        assert_eq!(
            select("text.😀[-1:0:2,2]", 5),
            json!({"end":7,"indexes":[4,2,0]})
        );
        assert_eq!(select("tag.p!0:-1", 4), json!({"end":5,"indexes":[1,2]}));
        assert!(select("p.0", i32::MAX).get("error").is_some());
        assert!(select("p[1:2:]", 3).get("error").is_some());
    }

    #[test]
    fn source_regex_chains_keep_empty_captures_and_replace_only_the_requested_match() {
        let rows = apply(
            json!({"action":"regexRows", "rule":r"<b>.*?</b>&&(\d+)(字)?", "text":"1<b>2字</b>3<b>4</b>"}),
        );
        assert_eq!(rows["rows"], json!([["2字", "2", "字"], ["4", "4", ""]]));
        let replace = |pattern, first| {
            apply(json!({"action":"replace", "pattern":pattern,
            "first":first,"replacement":"【$1】","text":"前12中34后"}))
        };
        assert_eq!(replace(r"(\d+)", false)["text"], "前【12】中【34】后");
        assert_eq!(replace(r"(\d+)", true)["text"], "【12】");
        assert_eq!(replace(r"(没找到)", true)["text"], "");
        assert_eq!(replace("(", true)["text"], "【$1】");
        assert_eq!(replace("(", false)["text"], "前12中34后");
        assert!(regex_rows("(", "x".into()).is_err());
    }

    #[test]
    fn chapter_html_formats_blocks_before_decoding_entities_and_preserves_image_tags() {
        let raw = "<article>甲&amp;乙<!-- hidden --><hr><i>丙</i>&#128512;<img src=\"a\"></article>&lt;图&gt;";
        let result = apply(json!({"action":"chapterHtml","value":raw}));
        assert_eq!(result["text"], "甲&乙\n丙😀<img src=\"a\">\n<图>");
    }

    #[test]
    fn source_book_patterns_match_the_whole_address() {
        let check = |pattern| {
            apply(json!({"action":"bookUrl","url":"https://reader.test/45","pattern":pattern}))
        };
        assert_eq!(check(r"https://reader\.test/\d+")["matched"], true);
        assert_eq!(check(r"\d+")["matched"], false);
        assert!(check("[").get("error").is_some());
        assert_eq!(
            apply(json!({"action":"wordCount","value":"15623"}))["label"],
            "1.6万字"
        );
    }

    #[test]
    fn rss_resources_accept_prefix_or_full_regex_and_prefer_blacklist() {
        let allowed = |blacklist: &str, whitelist: &str| {
            apply(json!({
                "action":"rssResource","url":"https://feed.invalid/img/12.png",
                "blacklist":blacklist,"whitelist":whitelist
            }))["allowed"]
                .as_bool()
        };
        assert_eq!(allowed("", ""), Some(true));
        assert_eq!(
            allowed(" https://feed.invalid/img ,", "https://"),
            Some(false)
        );
        assert_eq!(
            allowed("https://other.invalid", "https://other.invalid"),
            Some(true)
        );
        assert_eq!(allowed("[,.*[/]img/\\d+\\.png", ""), Some(false));
        assert_eq!(
            allowed("", r"https://feed\.invalid/img/\d+\.png"),
            Some(true)
        );
        assert_eq!(allowed(" , ", r"\d+\.png"), Some(false));
        assert_eq!(allowed("", "["), Some(false));
        assert_eq!(allowed("", &"x,".repeat(129)), None);
    }

    #[test]
    fn addresses_are_checked_after_dns_including_mapped_and_transition_addresses() {
        for ip in [
            "::",
            "192.168.0.1",
            "::ffff:10.1.2.3",
            "127.0.0.1",
            "100.65.0.1",
            "fe80::2",
            "2001:db8::1",
            "2002:7f00:1::",
        ] {
            assert!(!public(ip.parse().unwrap()), "{ip}");
        }
        for ip in ["1.1.1.1", "::ffff:8.8.8.8", "2606:4700:4700::1111"] {
            assert!(public(ip.parse().unwrap()), "{ip}");
        }
        assert!(decide(br#"{"action":"address","address":"localhost"}"#).is_none());
    }

    #[test]
    fn login_requires_one_secure_active_source_with_a_revision() {
        let session = |target: &str, active: bool, revision: Option<i64>| {
            apply(json!({"action":"session","origin":"https://example.org",
                "target":target,"enabled":true,"active":active,"revision":revision}))
        };
        assert_eq!(
            session("https://example.org", true, Some(0))["allowed"],
            true
        );
        assert_eq!(
            session("https://example.org", false, Some(1))["allowed"],
            false
        );
        assert_eq!(session("https://example.org", true, None)["allowed"], false);
        assert_eq!(
            session("https://example.org:444", true, Some(1))["allowed"],
            false
        );
        for origin in [
            "http://example.org",
            "https://bad@example.org",
            "https://",
            "https://example.org?",
        ] {
            let result = apply(json!({"action":"session","origin":origin,"target":origin,
                "active":true,"enabled":true,"revision":1}));
            assert_eq!(result["allowed"], false);
        }
    }

    #[test]
    fn request_limits_and_headers_are_owned_by_the_api() {
        let request = |kind: &str, method: &str, name: &str| {
            apply(json!({
            "action":"request","kind":kind,"method":method,"headers":[
                ["User-Agent","first"],["USER-Agent",name],["Cookie","blocked"],["Authorization","blocked"]
            ]}))
        };
        let plan = request("document", "post", "last");
        assert_eq!(plan["headers"], json!({"user-agent":"last"}));
        assert_eq!(plan["method"], "POST");
        assert_eq!(plan["limit"], 16 << 20);
        assert_eq!(request("script", "GET", "ok")["session"], false);
        assert_eq!(request("audio", "GET", "ok")["limit"], 512 << 20);
        assert_eq!(request("book", "GET", "ok")["limit"], 512 << 20);
        assert_eq!(request("book", "HEAD", "ok")["limit"], 0);
        assert!(request("book", "POST", "ok")["error"].is_string());
        assert!(request("document", "HEAD", "ok")["error"].is_string());
        assert!(request("speech", "DELETE", "ok")["error"].is_string());
        assert!(request("script", "POST", "ok")["error"].is_string());
        assert!(request("document", "GET", "a\r\nb")["error"].is_string());
    }

    #[test]
    fn speech_limits_logins_and_validates_audio_before_streaming() {
        let request = |kind: &str, enabled: bool| {
            apply(json!({
                "action":"request", "kind":kind, "method":"GET", "speechLogin":enabled,
                "headers":[["Cookie","synthetic"],["X-NLS-Token","synthetic"]]
            }))
        };
        assert_eq!(request("speech", false)["session"], false);
        assert_eq!(request("speech", true)["session"], true);
        assert_eq!(request("speech", true)["headers"], json!({}));
        assert_eq!(request("script", true)["session"], false);
        let content = |pattern: &str, mime: &str| {
            apply(json!({"action":"speechContent","pattern":pattern,"mime":mime}))
        };
        assert_eq!(
            content("audio/(wav|mpeg)", "audio/mpeg; charset=utf-8")["matched"],
            true
        );
        assert_eq!(content("audio/mpeg", "audio/mpeg2")["matched"], false);
        assert_eq!(content("audio/mpeg", "")["matched"], true);
        assert_eq!(content(".*", "text/html")["matched"], false);
        assert_eq!(content("", "application/json")["matched"], false);
        assert!(content("(", "audio/wav")["error"].is_string());
    }

    #[test]
    fn cross_origin_redirects_never_resend_secrets() {
        let redirect = |kind: &str, status: u16, authenticated: bool, target: &str| {
            apply(json!({
                "action":"redirect","kind":kind,"status":status,"authenticated":authenticated,
                "origin":"https://one","target":target,"method":"POST"
            }))
        };
        assert_eq!(
            redirect("document", 307, true, "https://one")["method"],
            "POST"
        );
        assert_eq!(
            redirect("document", 303, false, "https://two")["method"],
            "GET"
        );
        assert!(redirect("document", 307, false, "https://two")["error"].is_string());
        assert!(redirect("document", 303, true, "https://two")["error"].is_string());
        for kind in ["script", "speech"] {
            assert!(redirect(kind, 303, false, "https://two")["error"].is_string());
        }
        for status in [307, 308] {
            assert!(redirect("speech", status, false, "https://one")["error"].is_string());
        }
        assert_eq!(
            redirect("speech", 303, false, "https://one")["method"],
            "GET"
        );
    }

    #[test]
    fn page_lists_stop_at_the_next_chapter_and_bound_each_chain() {
        let page = |seen: Value, links: Value| {
            apply(
                json!({"action":"pages","kind":"chapter","seen":seen,"links":links,"nextChapter":"end"}),
            )
        };
        assert_eq!(
            page(json!(["a"]), json!(["a", "b", "b", "c", "end", "d"]))["links"],
            json!(["b", "c"])
        );
        assert_eq!(
            page(json!(["a", "b"]), json!(["c", "d"]))["links"],
            json!(["c"])
        );
        assert!(page(json!(["a", "b"]), json!(["a"]))["error"].is_string());
        let seen: Vec<_> = (0..50).map(|n| n.to_string()).collect();
        assert!(page(json!(seen), json!(["50"]))["error"].is_string());
        assert_eq!(page(json!(seen), json!(["end"]))["links"], json!([]));
    }

    #[test]
    fn search_groups_keep_distinct_origins_and_exact_titles_first() {
        let rows = json!([
            ["雪山", "甲", "a"],
            ["雪", "乙", "b"],
            ["雪山", "甲", "c"],
            ["雪山", "甲", "a"],
            ["海", "甲", "d"],
            ["江", "雪", "f"]
        ]);
        assert_eq!(
            apply(json!({"action":"search","key":"雪","precision":true,"rows":rows}))["groups"],
            json!([[1], [5], [0, 2]])
        );
        assert_eq!(
            apply(json!({"action":"batch","count":10,"limit":2}))["workers"],
            2
        );
    }

    #[test]
    fn concurrency_is_bounded_and_interval_reservations_are_released() {
        for (size, workers) in [(0, 0), (3, 3), (500, 9)] {
            assert_eq!(
                apply(json!({"action":"batch","count":size}))["workers"],
                workers
            );
        }
        for (limit, workers) in [(0, 1), (1, 1), (7, 7), (9, 9), (999, 9)] {
            assert_eq!(
                apply(json!({"action":"batch","count":10,"limit":limit}))["workers"],
                workers
            );
        }
        let reserve = || apply(json!({"action":"rate","key":"reserve-test","rule":"30000"}));
        assert_eq!(reserve()["release"], true);
        assert_eq!(reserve()["delay"], 30000);
        assert_eq!(
            apply(json!({"action":"rate","key":"reserve-test"}))["release"],
            false
        );
        assert_eq!(reserve()["release"], false);
    }
}
