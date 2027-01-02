use funread_app_core::encoding::unescape_component;
use roxmltree::{Document, Node};
use serde::Serialize;

#[derive(Serialize)]
struct Entry {
    href: String,
    name: String,
    directory: bool,
    size: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    etag: Option<String>,
    modified: String,
}

fn decode(s: &str) -> String {
    unescape_component(s).unwrap_or_else(|| s.to_owned())
}

// A multistatus can contain per-resource failures and separate successful
// and failed property groups for one resource. Only successful properties
// describe the revision the user can select.
fn success(node: Node<'_, '_>) -> bool {
    node.children()
        .find(|n| n.has_tag_name(("DAV:", "status")))
        .is_none_or(|status| {
            status
                .text()
                .and_then(|s| s.split_ascii_whitespace().nth(1))
                .and_then(|s| s.parse::<u16>().ok())
                .is_some_and(|code| (200..300).contains(&code))
        })
}

fn visible(response: Node<'_, '_>) -> bool {
    if !success(response) {
        return false;
    }
    let mut groups = response
        .children()
        .filter(|node| node.has_tag_name(("DAV:", "propstat")))
        .peekable();
    groups.peek().is_none() || groups.any(success)
}

fn entry(response: Node<'_, '_>) -> Option<Entry> {
    let tag = |name: &str| {
        response.descendants().find(|n| {
            n.has_tag_name(("DAV:", name))
                && n.ancestors()
                    .filter(|parent| parent.has_tag_name(("DAV:", "propstat")))
                    .all(success)
        })
    };
    let text = |name: &str| tag(name).and_then(|n| n.text()).unwrap_or_default().trim();
    let href = decode(
        response
            .children()
            .find(|n| n.has_tag_name(("DAV:", "href")))?
            .text()?
            .trim(),
    );
    let name = match text("displayname") {
        "" => href.trim_end_matches('/').rsplit('/').next()?.to_owned(),
        value => decode(value),
    };
    let directory = text("getcontenttype") == "httpd/unix-directory"
        || tag("resourcetype").is_some_and(|node| {
            node.descendants()
                .any(|n| n.has_tag_name(("DAV:", "collection")))
        });
    Some(Entry {
        href,
        name,
        directory,
        size: text("getcontentlength").parse().unwrap_or(0),
        etag: tag("getetag")
            .and_then(|n| n.text())
            .map(|s| s.trim().to_owned()),
        modified: text("getlastmodified").to_owned(),
    })
}

pub(super) fn listing(xml: &[u8]) -> Option<String> {
    let doc = Document::parse(std::str::from_utf8(xml).ok()?.trim()).ok()?;
    let root = doc.root_element();
    if !root.has_tag_name(("DAV:", "multistatus")) {
        return None;
    }
    let rows = root
        .children()
        .filter(|node| node.has_tag_name(("DAV:", "response")) && visible(*node))
        .map(entry)
        .collect::<Option<Vec<_>>>()?;
    serde_json::to_string(&rows).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    #[test]
    fn propfind_only_uses_successful_resource_and_property_groups() {
        let xml = r#"<multistatus xmlns="DAV:">
            <response><href>/books/denied.txt</href><status>HTTP/1.1 403 Forbidden</status></response>
            <response><href>/books/missing.zip</href>
              <propstat><prop><getetag>"wrong"</getetag></prop><status>HTTP/1.1 404 Not Found</status></propstat>
            </response>
            <response><href>/books/new.txt</href>
              <propstat><prop><getetag>"stale"</getetag><resourcetype><collection/></resourcetype></prop>
                <status>HTTP/1.1 404 Not Found</status></propstat>
              <propstat><prop><getetag>"ok"</getetag><getcontentlength>42</getcontentlength></prop>
                <status>HTTP/1.1 200 OK</status></propstat>
            </response>
        </multistatus>"#;
        assert_eq!(
            serde_json::from_str::<Value>(&listing(xml.as_bytes()).unwrap()).unwrap(),
            json!([{"href":"/books/new.txt","name":"new.txt","directory":false,"size":42,
            "etag":"\"ok\"","modified":""}])
        );
        assert!(listing(b"<html/>").is_none());
    }

    #[test]
    fn propfind_supports_default_and_mixed_namespaces_and_preserves_path_plus() {
        let xml = r#"<multistatus xmlns="DAV:" xmlns:d="DAV:" xmlns:x="other">
            <response><href>/root/sub/</href><resourcetype><d:collection/></resourcetype></response>
            <d:response><d:href>/root/雪+%20%25.txt</d:href><x:displayname>foreign</x:displayname>
              <d:displayname>%E4%B9%A6+%20A&amp;B.txt</d:displayname>
              <d:getcontentlength>5000000000</d:getcontentlength><d:getlastmodified>Thu, 01 Jan 1970 00:00:01 GMT</d:getlastmodified>
            </d:response>
            <d:response><href>/root/sub</href><getcontenttype>httpd/unix-directory</getcontenttype>
              <getcontentlength>bad</getcontentlength></d:response>
            <x:response><x:href>ignore</x:href></x:response>
        </multistatus>"#;
        assert_eq!(
            serde_json::from_str::<Value>(&listing(xml.as_bytes()).unwrap()).unwrap(),
            json!([
                {"href":"/root/sub/", "name":"sub", "directory":true, "size":0,"modified":""},
                {"href":"/root/雪+ %.txt","name":"书+ A&B.txt","directory":false,"size":5000000000i64,
                 "modified":"Thu, 01 Jan 1970 00:00:01 GMT"},
                {"href":"/root/sub","name":"sub","directory":true,"size":0,"modified":""},
            ])
        );
        assert!(listing(b"<response xmlns=\"DAV:\"/>").is_none());
        assert!(listing(b"<multistatus>").is_none());
    }
}
