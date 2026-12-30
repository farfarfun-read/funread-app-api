use base64::{Engine, engine::general_purpose::STANDARD};
use encoding_rs::Encoding;
use regex::Regex;
use roxmltree::{Document, Node, ParsingOptions};
use serde_json::json;
use std::sync::LazyLock;

pub(super) fn decode(bytes: &[u8]) -> Option<String> {
    let (label, data): (&str, &str) = serde_json::from_slice(bytes).ok()?;
    let data = STANDARD.decode(data).ok()?;
    let encoding = Encoding::for_bom(&data)
        .map(|v| v.0)
        .or_else(|| Encoding::for_label(label.as_bytes()))
        .or_else(|| Encoding::for_label(funread_app_core::charset::detect(&data).as_bytes()))?;
    let (text, _, errors) = encoding.decode(&data);
    if errors {
        return None;
    }
    serde_json::to_string(&text).ok()
}

fn field(row: Node<'_, '_>, names: &[&str]) -> Option<String> {
    names.iter().find_map(|name| {
        let node = row
            .children()
            .find(|c| c.is_element() && c.tag_name().name().eq_ignore_ascii_case(name))?;
        let text = node
            .descendants()
            .filter(Node::is_text)
            .filter_map(|n| n.text())
            .collect::<String>();
        (!text.trim().is_empty()).then(|| text.trim().to_owned())
    })
}

fn embedded_image(body: &str) -> Option<&str> {
    static IMAGE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"(?i)<img\s[^>]*?\bsrc\s*=\s*(?:"([^"]+)"|'([^']+)')"#).unwrap()
    });
    let found = IMAGE.captures(body)?;
    let src = found.get(1).or_else(|| found.get(2))?.as_str().trim();
    (!src.is_empty()).then_some(src)
}

pub(super) fn parse(bytes: &[u8]) -> Option<String> {
    let body: String = serde_json::from_slice(bytes).ok()?;
    let xml = Document::parse_with_options(
        &body,
        ParsingOptions {
            nodes_limit: 250_000,
            ..ParsingOptions::default()
        },
    )
    .ok()?;
    if !["feed", "rss", "RDF"].iter().any(|name| {
        xml.root_element()
            .tag_name()
            .name()
            .eq_ignore_ascii_case(name)
    }) {
        return None;
    }
    let mut items = Vec::new();
    for row in xml.descendants().filter(|n| {
        let tag = n.tag_name().name();
        n.is_element() && (tag.eq_ignore_ascii_case("item") || tag.eq_ignore_ascii_case("entry"))
    }) {
        let link = row
            .children()
            .find_map(|child| {
                if child.tag_name().name().eq_ignore_ascii_case("link")
                    && child.attribute("rel").unwrap_or("alternate") == "alternate"
                {
                    child.attribute("href").map(str::to_owned)
                } else {
                    None
                }
            })
            .or_else(|| field(row, &["link", "guid", "id"]));
        let Some(link) = link else {
            continue;
        };
        let description = field(row, &["description", "summary"]);
        let content = field(row, &["encoded", "content"]);
        let image = row
            .children()
            .find_map(|node| {
                let tag = node.tag_name().name();
                if tag.eq_ignore_ascii_case("thumbnail")
                    || ((tag.eq_ignore_ascii_case("content")
                        || tag.eq_ignore_ascii_case("enclosure"))
                        && node
                            .attribute("type")
                            .is_some_and(|t| t.starts_with("image/")))
                {
                    node.attribute("url")
                } else {
                    None
                }
            })
            .or_else(|| description.as_deref().and_then(embedded_image))
            .or_else(|| content.as_deref().and_then(embedded_image));
        items.push(json!({
            "title": field(row, &["title"]).unwrap_or_else(||link.clone()), "link":link,
            "pubDate":field(row, &["pubDate","published","updated","date","time"]),
            "description":description, "content":content, "image":image,
        }));
    }
    serde_json::to_string(&items).ok()
}

#[test]
fn rss_time_and_embedded_images_are_used_without_replacing_an_explicit_cover() {
    let xml = r#"<RSS xmlns:content="http://purl.org/rss/1.0/modules/content/"><channel>
        <ITEM><TITLE>One</TITLE><LINK>/one</LINK><TIME>today</TIME>
        <description><![CDATA[<img src='/one.jpg'>]]></description></ITEM>
        <item><link>/two</link><content:encoded><![CDATA[<p>text</p><img alt="two" src="/two.png">]]></content:encoded></item>
        <item><link>/three</link><enclosure type="image/png" url="/cover.png"/>
        <description><![CDATA[<img src="/other.png">]]></description></item>
        </channel></RSS>"#;
    let parsed = parse(&serde_json::to_vec(xml).unwrap()).unwrap();
    let rows: serde_json::Value = serde_json::from_str(&parsed).unwrap();
    assert_eq!(rows[0]["title"], "One");
    assert_eq!(rows[0]["pubDate"], "today");
    assert_eq!(rows[0]["image"], "/one.jpg");
    assert_eq!(rows[1]["image"], "/two.png");
    assert_eq!(rows[2]["image"], "/cover.png");
}

#[test]
fn feeds_preserve_cdata_and_skip_self_links_and_dtds() {
    let xml = r#"<feed xmlns="http://www.w3.org/2005/Atom"><entry><title>A &amp; B</title><link rel="self" href="feed"/><link href="/read"/><content><![CDATA[<p>text</p>]]></content></entry></feed>"#;
    let parsed = parse(&serde_json::to_vec(xml).unwrap()).unwrap();
    let data: serde_json::Value = serde_json::from_str(&parsed).unwrap();
    assert_eq!(data[0]["title"], "A & B");
    assert_eq!(data[0]["link"], "/read");
    assert_eq!(data[0]["content"], "<p>text</p>");
    assert!(parse(br#""<!DOCTYPE rss [<!ENTITY x 'y'>]><rss>&x;</rss>""#).is_none());
}
