use super::{network, rate, search};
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
    Address {
        address: IpAddr,
    },
    Request {
        kind: RequestKind,
        method: String,
        headers: Vec<(String, String)>,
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

fn plan(policy: Policy) -> Result<Value, &'static str> {
    Ok(match policy {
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
        } => {
            let method = method.to_ascii_uppercase();
            match method.as_str() {
                "GET" => {}
                "POST" if kind != RequestKind::Script => {}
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
                RequestKind::Audio => (900, 512),
                _ => (35, 16),
            };
            json!({"method": method, "headers":safe, "maxRequests":6,
                "timeout":seconds, "limit":mib << 20, "session":!matches!(kind,RequestKind::Script | RequestKind::Speech)})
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
            json!({"workers":count.min(limit.unwrap_or(4).clamp(1,4))})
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
        assert!(request("speech", "DELETE", "ok")["error"].is_string());
        assert!(request("script", "POST", "ok")["error"].is_string());
        assert!(request("document", "GET", "a\r\nb")["error"].is_string());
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
        for (size, workers) in [(0, 0), (3, 3), (500, 4)] {
            assert_eq!(
                apply(json!({"action":"batch","count":size}))["workers"],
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
