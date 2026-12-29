use super::{Result, Store};
use encoding_rs::Encoding;
use funread_app_core::{content, epub_read::Epub, html, mobi::Mobi, text_file, umd::Umd};
use regex::Regex;
use rusqlite::params;
use serde_json::Value;
use std::fs::{self, File};
use std::io::{BufReader, Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::LazyLock;

#[derive(Default)]
struct Entry {
    title: String,
    href: String,
    volume: bool,
    bytes: Option<(u64, u64)>,
    words: Option<String>,
    units: u64,
}

#[derive(Default)]
struct Directory {
    title: String,
    author: String,
    description: String,
    chapters: Vec<Entry>,
    charset: Option<String>,
    toc_rule: Option<String>,
}

fn select_text_rule(file: &mut File, rules: &[fancy_regex::Regex]) -> Result<Option<usize>> {
    if rules.is_empty() {
        return Ok(None);
    }
    let mut sample = Vec::new();
    Read::by_ref(file).take(512_000).read_to_end(&mut sample)?;
    file.rewind()?;
    let mut scores = vec![(0, 0, 0); rules.len()];
    let mut pos = 0;
    for bytes in sample.split_inclusive(|&b| b == b'\n') {
        let Ok(line) = std::str::from_utf8(bytes) else {
            break; // The sample may stop inside the final UTF-8 character.
        };
        let raw = line.trim_end_matches(['\r', '\n']);
        if raw.len() <= 512 && !raw.trim().is_empty() && raw.trim().chars().count() <= 100 {
            let input = if pos == 0 {
                raw.to_owned()
            } else {
                format!("\n{raw}")
            };
            for (rule, (score, last, matches)) in rules.iter().zip(&mut scores) {
                if let Ok(Some(m)) = rule.find_from_pos(&input, usize::from(pos != 0)) {
                    let base = pos - i32::from(pos != 0);
                    let start = base + input[..m.start()].encode_utf16().count() as i32;
                    let end = start + m.as_str().encode_utf16().count() as i32;
                    if let Some([hits, next]) = text_file::rule_hits(&[start, end], *last) {
                        *score += hits;
                        *last = next;
                        *matches += 1;
                    }
                }
            }
        }
        pos += line.encode_utf16().count() as i32;
    }
    // Keep the existing fallback for isolated headings in short documents.
    Ok(scores
        .iter()
        .enumerate()
        .rev()
        .filter(|(_, (_, _, count))| *count >= 2)
        .max_by_key(|(_, (score, _, _))| score)
        .map(|(index, _)| index))
}

fn text_path(path: &Path, href: &str) -> Result<std::path::PathBuf> {
    let Some(label) = href.strip_prefix("charset:") else {
        return Ok(path.to_owned());
    };
    let codec = Encoding::for_label(label.as_bytes()).ok_or("未知文本编码")?;
    Ok(path.with_extension(format!("{}.utf8", codec.name())))
}

fn plain_ranges(file: &mut File, mut start: u64, end: u64) -> Result<Vec<(u64, u64)>> {
    file.seek(SeekFrom::Start(start))?;
    let rows =
        text_file::plain_chapters(&mut *file, start.try_into()?, end.try_into()?, |_| Some(0))
            .ok_or("文本分章失败")?;
    let mut ranges = Vec::with_capacity(rows.len());
    for [_, _, _, limit, _] in rows {
        let mut limit = limit as u64;
        // A window may end inside a UTF-8 scalar on an unbroken line.
        if limit < end {
            file.seek(SeekFrom::Start(limit))?;
            let mut byte = [0];
            while file.read(&mut byte)? != 0 && byte[0] & 0xc0 == 0x80 {
                limit += 1;
            }
        }
        if start < limit {
            ranges.push((start, limit));
            start = limit;
        }
    }
    if start != end {
        return Err("分章内容不完整".into());
    }
    Ok(ranges)
}

impl Directory {
    fn title_from_name(&mut self, filename: &str) {
        let stem = filename.rsplit_once('.').map_or(filename, |(name, _)| name);
        let units: Vec<_> = stem.encode_utf16().collect();
        if let Some([_, _, a, b, c, d]) = content::file_credits(&units, true) {
            if self.title.trim().is_empty() {
                self.title = String::from_utf16_lossy(&units[a as usize..b as usize])
                    .trim()
                    .to_owned();
            }
            if self.author.trim().is_empty() {
                self.author = String::from_utf16_lossy(&units[c as usize..d as usize])
                    .trim()
                    .to_owned();
            }
        }
        if self.title.trim().is_empty() {
            self.title = stem.trim().to_owned();
        }
    }

    fn text(path: &Path, patterns: &[String]) -> Result<Self> {
        Self::decode_text(path, patterns, None, false, true)
    }

    fn decode_text(
        path: &Path,
        patterns: &[String],
        charset: Option<&str>,
        explicit: bool,
        split: bool,
    ) -> Result<Self> {
        let mut file = BufReader::new(File::open(path)?);
        let mut prefix = Vec::new();
        file.by_ref().take(8192).read_to_end(&mut prefix)?;
        if prefix.is_empty() {
            return Err("空文件".into());
        }
        file.rewind()?;
        let bom = Encoding::for_bom(&prefix).map(|(e, _)| e);
        let encoding = match charset {
            Some("UTF-16" | "Unicode") => Some(bom.unwrap_or(encoding_rs::UTF_16BE)),
            Some(name) => Encoding::for_label_no_replacement(name.as_bytes()),
            None => bom.or_else(|| {
                Encoding::for_label(funread_app_core::charset::detect(&prefix).as_bytes())
            }),
        }
        .ok_or("未知文本编码")?;
        if bom.is_some_and(|codec| codec != encoding) {
            return Err("指定编码与文件头不符".into());
        }
        let mut decoder = encoding.new_decoder_with_bom_removal();
        let mut temp = tempfile::NamedTempFile::new_in(path.parent().ok_or("缺少导入目录")?)?;
        let mut bytes = [0u8; 32 * 1024];
        let mut output = String::with_capacity(bytes.len() * 4);
        loop {
            let n = file.read(&mut bytes)?;
            if charset == Some("ASCII") && !bytes[..n].is_ascii() {
                return Err("文件包含非 ASCII 字符".into());
            }
            let (status, consumed, invalid) =
                decoder.decode_to_string(&bytes[..n], &mut output, n == 0);
            if invalid || consumed != n || status != encoding_rs::CoderResult::InputEmpty {
                return Err("文本解码失败，请检查文件编码".into());
            }
            temp.write_all(output.as_bytes())?;
            output.clear();
            if n == 0 {
                break;
            }
        }
        temp.as_file().sync_all()?;
        let mut range = [0, temp.as_file().metadata()?.len()];
        let mut dir = Self::text_chapters(
            temp.reopen()?,
            patterns,
            if explicit { &mut range } else { &mut [] },
            split,
        )?;
        dir.charset = Some(charset.unwrap_or(encoding.name()).to_owned());
        // Keep original TXT bytes for future charset changes, even after a failed transaction.
        if extension(path) != "txt" {
            temp.persist(path)?;
        } else if encoding != encoding_rs::UTF_8 || bom.is_some() {
            let href = format!("charset:{}", encoding.name());
            temp.persist(text_path(path, &href)?)?;
            for chapter in &mut dir.chapters {
                chapter.href.clone_from(&href);
            }
        }
        Ok(dir)
    }

    fn text_chapters(
        mut file: File,
        patterns: &[String],
        previous: &mut [u64],
        split: bool,
    ) -> Result<Self> {
        static HEADING: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(
            r"(?i)^(?:序章|楔子|终章|尾声|番外|前言|后记|第\s{0,4}[0-9０-９〇零一二两三四五六七八九十百千万壹贰叁肆伍陆柒捌玖拾佰仟]+\s{0,4}[卷章节回话部篇集]|chapter\s+\d+)"
        ).unwrap()
        });
        let custom: Vec<_> = patterns
            .iter()
            .filter(|p| !p.is_empty())
            .map(|p| {
                fancy_regex::RegexBuilder::new(&format!("(?m){p}"))
                    .backtrack_limit(100_000)
                    .delegate_size_limit(2 << 20)
                    .build()
            })
            .collect::<std::result::Result<_, _>>()?;
        let mut bytes = [0u8; 32 * 1024];
        let length = file.metadata()?.len();
        let explicit = !previous.is_empty();
        let selected = if explicit {
            if custom.len() != 1 || previous.last() != Some(&length) {
                return Err("原文件长度或目录规则已变更".into());
            }
            Some(0)
        } else {
            select_text_rule(&mut file, &custom)?
        };
        let mut boundary = 0;
        let mut headings = Vec::new();
        let mut units = 0_u64;
        let mut line_start = 0;
        let mut offset = 0;
        let mut beginning = true;
        let mut title = Vec::new();
        let mut skip = false;
        while offset < length {
            let n = file.read(&mut bytes)?;
            if n == 0 {
                return Err("导入文件已变更".into());
            }
            for &byte in &bytes[..n] {
                if previous.get(boundary) == Some(&offset) {
                    if byte & 0xc0 == 0x80 {
                        return Err("旧章节边界无效".into());
                    }
                    previous[boundary] = units;
                    boundary += 1;
                }
                offset += 1;
                // Kotlin String.length counts UTF-16 units, including both halves of a pair.
                if byte & 0xc0 != 0x80 {
                    units += 1 + u64::from(byte >= 0xf0);
                }
                if byte == b'\n' || offset == length {
                    if byte != b'\n' && !skip {
                        title.push(byte);
                    }
                    if !skip {
                        let raw = std::str::from_utf8(&title)?;
                        let text = raw.trim();
                        if !text.is_empty() {
                            let heading = text.chars().count() <= 100
                                && match selected {
                                    Some(i) if line_start > 0 => custom[i]
                                        .find_from_pos(
                                            &format!("\n{}", raw.trim_end_matches('\r')),
                                            1,
                                        )
                                        .is_ok_and(|m| m.is_some()),
                                    Some(i) => custom[i].is_match(raw.trim_end_matches('\r'))?,
                                    None => {
                                        HEADING.is_match(text)
                                            || custom
                                                .iter()
                                                .any(|r| r.is_match(raw).unwrap_or(false))
                                    }
                                };
                            if heading {
                                let from = offset - title.len() as u64 - u64::from(byte == b'\n');
                                if headings.is_empty() && !beginning && from > 0 {
                                    headings.push((0, "前言".to_owned(), 0));
                                }
                                headings.push((from, text.to_owned(), line_start));
                            }
                            beginning = false;
                        }
                    } else {
                        beginning = false;
                    }
                    line_start = units;
                    title.clear();
                    skip = false;
                } else if title.len() < 512 {
                    title.push(byte);
                } else {
                    skip = true;
                }
            }
        }
        if beginning {
            return Err("空文件".into());
        }
        if explicit {
            if boundary + 1 != previous.len() || headings.is_empty() {
                return Err("未找到匹配的章节或旧目录不完整，保留原目录".into());
            }
            previous[boundary] = units;
            headings[0].0 = 0;
            headings[0].2 = 0;
        }
        if split && length > 102_400 && !headings.is_empty() {
            let mut expanded = Vec::new();
            for (i, (start, title, first)) in headings.iter().enumerate() {
                expanded.push(headings[i].clone());
                let end = headings.get(i + 1).map_or(length, |h| h.0);
                if end - start <= 102_400 {
                    continue;
                }
                // Keep the title's byte range so progress and bookmarks remain reversible.
                file.seek(SeekFrom::Start(*start))?;
                let mut prefix = vec![0; title.len()];
                file.read_exact(&mut prefix)?;
                let header = prefix == title.as_bytes();
                let body = start + if header { title.len() as u64 } else { 0 };
                let mut at = first
                    + if header {
                        title.encode_utf16().count() as u64
                    } else {
                        0
                    };
                if !header {
                    expanded.pop();
                }
                let ranges = plain_ranges(&mut file, body, end)?;
                for (j, (pos, limit)) in ranges.into_iter().enumerate() {
                    file.seek(SeekFrom::Start(pos))?;
                    let mut part = String::new();
                    Read::by_ref(&mut file)
                        .take(limit - pos)
                        .read_to_string(&mut part)?;
                    expanded.push((pos, format!("{title}({})", j + 1), at));
                    at += part.encode_utf16().count() as u64;
                }
            }
            headings = expanded;
        }
        let mut chapters = Vec::new();
        if headings.is_empty() {
            for (start, end) in plain_ranges(&mut file, 0, length)? {
                chapters.push(Entry {
                    title: format!("第{}章", chapters.len() + 1),
                    bytes: Some((start, end)),
                    ..Entry::default()
                });
            }
        } else {
            for (i, (start, title, first)) in headings.iter().enumerate() {
                let end = headings.get(i + 1).map_or(length, |h| h.0);
                let count = headings.get(i + 1).map_or(units, |h| h.2) - first;
                let words = if count > 10_000 {
                    let value = format!("{:.1}", count as f64 / 10_000.0);
                    format!("{}万字", value.trim_end_matches(".0"))
                } else {
                    format!("{count}字")
                };
                chapters.push(Entry {
                    title: title.clone(),
                    bytes: Some((*start, end)),
                    words: Some(words),
                    units: *first,
                    ..Entry::default()
                });
            }
        }
        Ok(Self {
            chapters,
            toc_rule: selected
                .and_then(|i| patterns.iter().filter(|p| !p.is_empty()).nth(i).cloned()),
            ..Self::default()
        })
    }

    fn read(
        path: &Path,
        filename: &str,
        patterns: &[String],
        pages: Option<usize>,
    ) -> Result<Self> {
        let reader = || File::open(path).map(BufReader::new);
        let mut directory = match extension(path).as_str() {
            "pdf" => {
                let count = pages
                    .filter(|n| (1..=50000).contains(n))
                    .ok_or("无效的 PDF 页数")?;
                let mut magic = [0_u8; 5];
                reader()?.read_exact(&mut magic)?;
                if &magic != b"%PDF-" {
                    return Err("无效的 PDF 文件".into());
                }
                Self {
                    chapters: (1..=count)
                        .map(|n| Entry {
                            title: format!("第 {n} 页"),
                            ..Entry::default()
                        })
                        .collect(),
                    ..Self::default()
                }
            }
            "txt" | "md" => Self::text(path, patterns)?,
            "umd" => {
                let book = Umd::read(reader()?)?;
                let meta = serde_json::to_value(&book)?;
                let mut result = Self::metadata(&meta);
                for title in meta["titles"].as_array().ok_or("UMD 目录无效")? {
                    result.chapters.push(Entry {
                        title: string(title),
                        ..Entry::default()
                    });
                }
                result
            }
            "epub" => {
                let book = Epub::open(reader()?).ok_or("EPUB 文件无效")?;
                let meta = serde_json::to_value(book)?;
                let mut result = Self::metadata(&meta);
                for row in meta["rows"].as_array().ok_or("EPUB 目录无效")? {
                    result.chapters.push(Entry {
                        title: string(&row["title"]),
                        href: string(&row["url"]),
                        volume: row["volume"] == true,
                        ..Entry::default()
                    });
                }
                result
            }
            "mobi" | "azw" | "azw3" => {
                let mut book = Mobi::open(reader()?, true).ok_or("MOBI 文件无效")?;
                let meta: Value = serde_json::from_slice(&book.bytes("").ok_or("MOBI 目录无效")?)?;
                let mut result = Self::metadata(&meta["metadata"]);
                let toc = meta["toc"].as_array().ok_or("MOBI 目录无效")?;
                if toc.is_empty() {
                    let sections: Vec<Value> =
                        serde_json::from_slice(&book.bytes("sections").ok_or("MOBI 分段无效")?)?;
                    for i in 0..sections.len() {
                        result.chapters.push(Entry {
                            href: format!("section/{i}"),
                            ..Entry::default()
                        });
                    }
                } else {
                    if let Some(first) = meta["preface"]["href"].as_str() {
                        result.chapters.push(Entry {
                            title: "前言".into(),
                            href: first.into(),
                            ..Entry::default()
                        });
                    }
                    for row in toc {
                        result.chapters.push(Entry {
                            title: string(&row["label"]),
                            href: string(&row["href"]),
                            volume: row["volume"] == true,
                            ..Entry::default()
                        });
                    }
                }
                result
            }
            _ => return Err("无法识别电子书格式".into()),
        };
        directory.title_from_name(filename);
        if directory.title.is_empty() || directory.chapters.is_empty() {
            return Err("书名或目录为空".into());
        }
        for (i, entry) in directory.chapters.iter_mut().enumerate() {
            if entry.title.trim().is_empty() {
                entry.title = format!("第{}章", i + 1);
            }
        }
        Ok(directory)
    }

    fn metadata(meta: &Value) -> Self {
        let author = meta["author"].as_array().map_or_else(
            || string(&meta["author"]),
            |names| {
                names
                    .iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join(", ")
            },
        );
        Self {
            title: string(&meta["title"]),
            author,
            description: string(&meta["description"]),
            chapters: Vec::new(),
            charset: None,
            toc_rule: None,
        }
    }
}

fn string(value: &Value) -> String {
    value.as_str().unwrap_or_default().trim().to_owned()
}

fn extension(path: &Path) -> String {
    path.extension()
        .and_then(|s| s.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase()
}

fn epub_part(page: &str, start: &str, stop: &str, tags: i64) -> Result<String> {
    let Ok(doc) = roxmltree::Document::parse_with_options(
        page,
        roxmltree::ParsingOptions {
            allow_dtd: true,
            nodes_limit: 500_000,
            entity_resolver: None,
        },
    ) else {
        // Some older EPUBs contain HTML void elements without an XML closing slash.
        static RUBY: LazyLock<Regex> =
            LazyLock::new(|| Regex::new(r"(?is)<(?:rp|rt)\b[^>]*>.*?</(?:rp|rt)\s*>").unwrap());
        static TITLE: LazyLock<Regex> =
            LazyLock::new(|| Regex::new(r"(?is)<h[1-6]\b[^>]*>.*?</h[1-6]\s*>").unwrap());
        let mut result = page.to_owned();
        for (bit, rule) in [(2, &TITLE), (4, &RUBY)] {
            if tags & bit != 0 {
                result = rule.replace_all(&result, "").into_owned();
            }
        }
        return Ok(result);
    };
    let fragment = |id: &str, fallback| {
        if id.is_empty() {
            return fallback;
        }
        doc.descendants()
            .find(|node| node.attribute("id") == Some(id) || node.attribute("name") == Some(id))
            .map_or(fallback, |node| node.range().start)
    };
    let mut from = fragment(start, 0);
    let to = fragment(stop, page.len());
    if from > to {
        return Err("EPUB 章节范围错误".into());
    }
    let mut visible = String::new();
    for node in doc.descendants().filter(roxmltree::Node::is_element) {
        let range = node.range();
        if range.start >= to {
            break;
        }
        if range.end <= from {
            continue;
        }
        let skip = match node.tag_name().name() {
            "title" | "head" | "style" | "script" => true,
            "rt" | "rp" => tags & 4 != 0,
            "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => tags & 2 != 0,
            _ => false,
        };
        if skip
            || node
                .attribute("style")
                .is_some_and(|s| s.contains("display:none"))
        {
            if from < range.start {
                visible.push_str(&page[from..range.start]);
            }
            from = range.end.min(to);
        }
    }
    visible.push_str(&page[from..to]);
    Ok(visible)
}

pub(super) type ChapterPage = (String, Vec<String>, Vec<usize>);

#[derive(Default)]
struct Illustrations {
    names: Vec<String>,
    starts: Vec<usize>,
}

// Keep the same plain text used by search, narration and saved bookmarks.
fn illustration_offsets(body: &str, starts: &[usize], text: &str) -> Option<Vec<usize>> {
    const MARK: char = '\u{fffc}';
    if starts.is_empty() || text.contains(MARK) {
        return None;
    }
    let mut marked = String::new();
    let mut last = 0;
    for &at in starts {
        marked.push_str(body.get(last..at)?);
        marked.push(MARK);
        last = at;
    }
    marked.push_str(body.get(last..)?);
    let mut original = text.chars();
    let mut offset = 0;
    let mut offsets = Vec::new();
    for ch in markup(&marked).ok()?.chars().filter(|c| !c.is_whitespace()) {
        if ch == MARK {
            offsets.push(offset);
            continue;
        }
        loop {
            let next = original.next()?;
            offset += next.len_utf16();
            if !next.is_whitespace() {
                if ch != next {
                    return None;
                }
                break;
            }
        }
    }
    (offsets.len() == starts.len() && original.all(char::is_whitespace)).then_some(offsets)
}

fn collect_images(page: &str, part: &str, base: usize, images: &mut Illustrations) {
    static IMG: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r#"(?is)<(?:img|image)\b[^>]*?\s(?:src|(?:xlink:)?href)\s*=\s*["']([^"']{1,4096})["']"#,
        )
        .unwrap()
    });
    for item in IMG
        .captures_iter(part)
        .take(2048usize.saturating_sub(images.names.len()))
    {
        if let Some(path) =
            funread_app_core::epub_read::resolve(page, &item[1].replace("&amp;", "&"))
        {
            let name = path.split('#').next().unwrap_or_default();
            if image_extension(name) {
                images.names.push(name.to_owned());
                images.starts.push(base + item.get(0).unwrap().start());
            }
        }
    }
}

fn image_extension(name: &str) -> bool {
    matches!(
        extension(Path::new(name)).as_str(),
        "jpg" | "jpeg" | "png" | "gif" | "webp" | "bmp" | "svg" | "svgz" | "avif"
    )
}

#[test]
fn short_text_prefers_first_tied_rule_and_keeps_preface() -> Result<()> {
    let root = tempfile::tempdir()?;
    let path = root.path().join("book.txt");
    fs::write(
        &path,
        "第一章 山中来信\n清晨\n第二章 渡口\n河边\n第三章 归来\n家",
    )?;
    let rules = [r"(?<=\s)第.章.*$".into(), r"^第.章.*$".into()];
    let book = Directory::text(&path, &rules)?;
    let titles: Vec<_> = book.chapters.iter().map(|c| c.title.as_str()).collect();
    assert_eq!(titles, ["前言", "第二章 渡口", "第三章 归来"]);
    assert_eq!(book.toc_rule.as_ref(), rules.first());
    assert_eq!(
        book.chapters[0].bytes,
        Some((0, "第一章 山中来信\n清晨\n".len() as u64))
    );
    Ok(())
}

#[test]
fn only_embedded_chapter_images_are_eligible() {
    let mut images = Illustrations::default();
    collect_images(
        "OPS/p/a.xhtml",
        r#"<img src="../images/a%20b.jpg"/><image xlink:href='雪.svg#fragment'/><img src="https://example.com/p.png"><img src="../../../a.png"><img src="text.xhtml">"#,
        0,
        &mut images,
    );
    assert_eq!(images.names, ["OPS/images/a b.jpg", "OPS/p/雪.svg"]);
}

#[test]
fn illustrations_keep_plain_utf16_offsets() -> Result<()> {
    let html = "甲😀<img src='a.png'/><p>乙</p><img src='b.png'/>";
    let mut images = Illustrations::default();
    collect_images("a.xhtml", html, 0, &mut images);
    let text = markup(html)?;
    let offsets = illustration_offsets(html, &images.starts, &text).unwrap();
    assert_eq!(offsets, [3, text.encode_utf16().count()]);
    assert_eq!(illustration_offsets(html, &images.starts, "已编辑"), None);
    Ok(())
}

#[test]
fn epub_fragment_filters_titles_and_pronunciation_before_collecting_images() -> Result<()> {
    let page = r#"<html><head><title>书名</title></head><body>开头<h2 id="a">标题<img src="a.png"/></h2>
        <ruby>山<rp>（</rp><rt>shān</rt><rp>）</rp></ruby>😀<img src="b.png"/>
        <div style="display:none">隐藏</div><h1 id="b">下一章</h1></body></html>"#;
    let part = epub_part(page, "a", "b", 6)?;
    let text = markup(&part)?;
    assert_eq!(text.trim(), "山😀");
    let mut images = Illustrations::default();
    collect_images("OPS/p.xhtml", &part, 0, &mut images);
    assert_eq!(images.names, ["OPS/b.png"]);
    assert_eq!(
        illustration_offsets(&part, &images.starts, &text),
        Some(vec![text.trim_end().encode_utf16().count()])
    );
    assert!(epub_part(page, "a", "b", 2)?.contains("shān"));
    assert!(epub_part(page, "a", "b", 4)?.contains("标题"));
    assert!(epub_part(page, "b", "a", 0).is_err());
    let broken = "<h1>甲</h1><br><ruby>乙<rt>yi</rt></ruby>";
    assert_eq!(epub_part(broken, "", "", 6)?, "<br><ruby>乙</ruby>");
    Ok(())
}

fn epub_body(
    mut book: Epub<BufReader<File>>,
    href: &str,
    next: &str,
    images: &mut Illustrations,
    tags: i64,
) -> Result<String> {
    let (start, fragment) = href.split_once('#').unwrap_or((href, ""));
    let (end, stop) = next.split_once('#').unwrap_or((next, ""));
    let paths = book
        .chapter_paths(start, end, !stop.is_empty())
        .ok_or("EPUB 章节不存在")?
        .to_owned();
    let mut body = String::new();
    for path in paths {
        let bytes = book.resource(&path).ok_or("EPUB 正文缺失")?;
        let encoding = Encoding::for_bom(&bytes).map_or(encoding_rs::UTF_8, |(e, _)| e);
        let page = encoding.decode(&bytes).0.replace("&nbsp;", "&#160;");
        let part = epub_part(
            &page,
            if path == start { fragment } else { "" },
            if path == end { stop } else { "" },
            tags,
        )?;
        if body.len().saturating_add(part.len()) > 64 << 20 {
            return Err("章节过大".into());
        }
        collect_images(&path, &part, body.len(), images);
        body.push_str(&part);
        body.push('\n');
    }
    Ok(body)
}

fn markup(text: &str) -> Result<String> {
    static HIDDEN: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?is)<(?:head|style|script)\b[^>]*>.*?</(?:head|style|script)>").unwrap()
    });
    let visible = HIDDEN.replace_all(text, "");
    let units = html::format_html(
        &visible.encode_utf16().collect::<Vec<_>>(),
        false,
        true,
        |ch| Some(ch.is_numeric()),
    )
    .ok_or("正文解析失败")?;
    Ok(String::from_utf16_lossy(&units))
}

impl Store {
    pub(super) fn managed(&self, url: &str) -> Result<()> {
        let root = Path::new(self.db.path().ok_or("未打开书库")?)
            .parent()
            .ok_or("无效书库")?
            .join("books");
        let file = fs::canonicalize(url)?;
        if !file.is_file()
            || file.parent().and_then(Path::parent) != Some(root.canonicalize()?.as_path())
        {
            return Err("文件不在本地书库中".into());
        }
        Ok(())
    }

    pub(crate) fn import_target(&self, url: &str) -> Result<()> {
        self.managed(url)?;
        if self
            .db
            .query_row(&self.catalog.queries["Book.has"], [url], |row| {
                row.get::<_, bool>(0)
            })?
        {
            return Err("书籍已存在".into());
        }
        Ok(())
    }

    pub(crate) fn toc_patterns(&self) -> Result<Vec<String>> {
        Ok(self
            .db
            .prepare_cached(&self.catalog.queries["TxtTocRule.enabled"])?
            .query_map([], |row| row.get("rule"))?
            .collect::<rusqlite::Result<_>>()?)
    }

    pub(crate) fn prepare_import(
        url: String,
        filename: String,
        now: i64,
        patterns: &[String],
        pages: Option<usize>,
        previous: Option<[String; 3]>,
    ) -> Result<impl FnOnce(&mut Store) -> Result<String>> {
        let dir = Directory::read(Path::new(&url), &filename, patterns, pages)?;
        Ok(move |store: &mut Store| {
            store.import_target(&url)?;
            store.begin()?;
            let write = || -> Result<()> {
                let db = &store.db;
                if let Some([old, name, author]) = &previous {
                    let root = Path::new(db.path().ok_or("书库已关闭")?)
                        .parent()
                        .ok_or("无效书库")?
                        .join("books");
                    if Path::new(old).starts_with(root) || store.managed(old).is_ok() {
                        return Err("不能替换已导入的本地文件".into());
                    }
                    let (saved,title):(usize,Option<String>) = db.query_row(
                        "SELECT durChapterIndex,durChapterTitle FROM books WHERE bookUrl=? AND origin='loc_book' AND name=? AND author=?",
                        params![old,name,author], |r| Ok((r.get(0)?,r.get(1)?)))?;
                    let locate = |index: usize, title: Option<&str>| -> Result<usize> {
                        if let Some(title) = title.filter(|v| !v.trim().is_empty())
                            && let Some((i, _)) = dir
                                .chapters
                                .iter()
                                .enumerate()
                                .filter(|(_, entry)| entry.title.trim() == title.trim())
                                .min_by_key(|(i, _)| i.abs_diff(index))
                        {
                            return Ok(i);
                        }
                        if index < dir.chapters.len() {
                            return Ok(index);
                        }
                        Err("所选文件缺少进度或书签对应的章节，已保留原书".into())
                    };
                    let position = locate(saved, title.as_deref())?;
                    let mut marks=db.prepare("SELECT time,chapterIndex,chapterName FROM bookmarks WHERE bookName=? AND bookAuthor=?")?;
                    let records = marks
                        .query_map((name, author), |r| {
                            Ok((
                                r.get::<_, i64>(0)?,
                                r.get::<_, usize>(1)?,
                                r.get::<_, String>(2)?,
                            ))
                        })?
                        .collect::<rusqlite::Result<Vec<_>>>()?;
                    for (time, index, title) in records {
                        let dest = locate(index, Some(&title))?;
                        db.execute(
                            "UPDATE bookmarks SET chapterIndex=?,chapterName=? WHERE time=?",
                            params![dest, dir.chapters[dest].title, time],
                        )?;
                    }
                    db.execute("DELETE FROM chapters WHERE bookUrl=?", [old])?;
                    db.execute("UPDATE books SET bookUrl=?,originName=?,type=264,totalChapterNum=?,durChapterIndex=?,durChapterTitle=?,latestChapterTitle=?,lastCheckTime=? WHERE bookUrl=?",
                        params![url,filename,dir.chapters.len(),position,dir.chapters[position].title,dir.chapters.last().map(|r|&r.title),now,old])?;
                } else {
                    if db.query_row(
                        &store.catalog.queries["Book.hasByNameAndAuthor"],
                        (&dir.title, &dir.author),
                        |r| r.get::<_, bool>(0),
                    )? {
                        return Err("书架中已有同名同作者书籍".into());
                    }
                    let order = store.top_book_order()?;
                    db.execute(
                    "INSERT INTO books(bookUrl,originName,name,author,intro,type,totalChapterNum,durChapterTitle,latestChapterTitle,
                     latestChapterTime,lastCheckTime,durChapterTime,canUpdate,[order]) VALUES(?1,?2,?3,?4,?5,264,?6,?7,?8,?9,?9,?9,0,?10)",
                    params![url,filename,dir.title,dir.author,dir.description,dir.chapters.len(),
                        dir.chapters.first().map(|r|&r.title),dir.chapters.last().map(|r|&r.title),now,order])?;
                }
                if let Some(charset) = dir.charset {
                    db.execute(
                        "UPDATE books SET charset=?,tocUrl=? WHERE bookUrl=?",
                        (charset, dir.toc_rule.unwrap_or_default(), &url),
                    )?;
                }
                store.insert_entries(&url, &dir.chapters, false)?;
                if store.reversed_toc(&url)? {
                    store.reverse_entries(&url)?;
                }
                Ok(())
            };
            let saved = write();
            let changes = store.end(saved.is_ok())?;
            saved?;
            Ok(format!(
                "[{},{}]",
                serde_json::to_string(&url)?,
                std::str::from_utf8(&changes)?
            ))
        })
    }

    fn insert_entries(&self, url: &str, entries: &[Entry], rebuilt: bool) -> Result<()> {
        let mut insert = self.db.prepare_cached(
            "INSERT INTO chapters(bookUrl,[index],url,title,isVolume,baseUrl,isVip,isPay,resourceUrl,start,end,wordCount)
             VALUES(?1,?2,?3,?4,?5,'',0,0,?6,?7,?8,?9)")?;
        for (index, entry) in entries.iter().enumerate() {
            let key = match (rebuilt, entry.bytes) {
                (true, Some((start, end))) => format!("{url}#{index}:{start}-{end}:{}", entry.href),
                _ => format!("{url}#{index}"),
            };
            insert.execute(params![
                url,
                index,
                key,
                entry.title,
                entry.volume,
                entry.href,
                entry.bytes.map(|v| v.0),
                entry.bytes.map(|v| v.1),
                entry.words
            ])?;
        }
        Ok(())
    }

    pub(super) fn reindex_text(&self, input: &[u8], change_charset: bool) -> Result<usize> {
        let (url, key, value): (String, String, String) = serde_json::from_slice(input)?;
        self.managed(&url)?;
        if !url.ends_with(".txt") || value.is_empty() || value.len() > 8192 {
            return Err("请选择有效的 TXT 编码或目录规则".into());
        }
        // TXT offsets are in file order. Restore the requested order within the same transaction.
        let reversed = self.reversed_toc(&url)?;
        if reversed {
            self.reverse_entries(&url)?;
        }
        let db = &self.db;
        let split: bool = db.query_row(
            "SELECT CASE WHEN json_valid(readConfig) THEN
             coalesce(json_extract(readConfig,'$.splitLongChapter'),1) ELSE 1 END
             FROM books WHERE bookUrl=?",
            [&url],
            |r| r.get(0),
        )?;
        let (name, author, index, pos): (String, String, usize, u64) = db.query_row(
            "SELECT name,author,durChapterIndex,durChapterPos FROM books
             WHERE bookUrl=? AND origin='loc_book'",
            [&url],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )?;
        if db
            .prepare("SELECT 1 FROM caches WHERE substr(key,1,length(?1))=?1")?
            .exists([format!("edit:{}", super::offline::prefix(&url))])?
        {
            return Err("本书有已编辑正文，已保留原目录".into());
        }
        let mut stmt = db.prepare(&self.catalog.queries["BookChapter.getChapterList"])?;
        let mut rows = stmt.query([&url])?;
        let mut offsets = vec![0];
        let mut current = false;
        let mut href = String::new();
        while let Some(row) = rows.next()? {
            if row.get::<_, usize>("index")? + 1 != offsets.len()
                || Some(&row.get::<_, u64>("start")?) != offsets.last()
            {
                return Err("原章节范围错误".into());
            }
            if row.get::<_, String>("url")? == key {
                current = true;
                href = row
                    .get::<_, Option<String>>("resourceUrl")?
                    .unwrap_or_default();
            }
            offsets.push(row.get("end")?);
        }
        if !current {
            return Err("目录已变更，请重新打开书籍".into());
        }
        let path = Path::new(&url);
        let (dir, pattern) = if change_charset {
            let rule: String = db.query_row(
                "SELECT coalesce(tocUrl,'') FROM books WHERE bookUrl=?",
                [&url],
                |r| r.get(0),
            )?;
            let patterns = if rule.is_empty() {
                self.toc_patterns()?
            } else {
                vec![rule.clone()]
            };
            let dir =
                Directory::decode_text(path, &patterns, Some(&value), !rule.is_empty(), split)?;
            let selected = dir.toc_rule.clone().unwrap_or(rule);
            (dir, selected)
        } else {
            let mut dir = Directory::text_chapters(
                File::open(text_path(path, &href)?)?,
                std::slice::from_ref(&value),
                &mut offsets,
                split,
            )?;
            for chapter in &mut dir.chapters {
                chapter.href.clone_from(&href);
            }
            (dir, value)
        };
        let chapters = dir.chapters;
        if chapters
            .iter()
            .any(|c| c.bytes.is_none_or(|(a, b)| b - a > 64 << 20))
        {
            return Err("新章节过长，请选择其它规则".into());
        }
        let locate = |i: usize, pos: u64| -> Result<(usize, u64)> {
            if change_charset {
                let chapter = chapters.get(i).ok_or("新编码下无法定位原章节")?;
                if pos > 0 {
                    let (start, end) = chapter.bytes.ok_or("缺少章节范围")?;
                    let mut file = File::open(text_path(path, &chapter.href)?)?;
                    file.seek(SeekFrom::Start(start))?;
                    let mut body = String::new();
                    file.take(end - start).read_to_string(&mut body)?;
                    if pos > body.encode_utf16().count() as u64 {
                        return Err("新编码下无法定位原书签或进度".into());
                    }
                }
                return Ok((i, pos));
            }
            let start = offsets.get(i).ok_or("章节不存在")?;
            let at = start.checked_add(pos).ok_or("位置越界")?;
            if offsets.get(i + 1).is_none_or(|&end| end < at) {
                return Err("书签或进度超出原章节，已保留原目录".into());
            }
            let dest = chapters.partition_point(|c| c.units <= at) - 1;
            Ok((dest, at - chapters[dest].units))
        };
        let (index, pos) = locate(index, pos)?;
        let mut marks = db.prepare(
            "SELECT time,chapterIndex,chapterPos FROM bookmarks WHERE bookName=? AND bookAuthor=?",
        )?;
        let records = marks
            .query_map((&name, &author), |r| {
                Ok((r.get::<_, i64>(0)?, r.get(1)?, r.get(2)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for (time, i, offset) in records {
            let (dest, position) = locate(i, offset)?;
            db.execute(
                "UPDATE bookmarks SET chapterIndex=?,chapterName=?,chapterPos=? WHERE time=?",
                params![dest, chapters[dest].title, position, time],
            )?;
        }
        db.execute("DELETE FROM chapters WHERE bookUrl=?", [&url])?;
        self.insert_entries(&url, &chapters, true)?;
        db.execute(
            "UPDATE books SET tocUrl=?,totalChapterNum=?,durChapterIndex=?,durChapterPos=?,
             durChapterTitle=?,latestChapterTitle=?,charset=coalesce(?,charset) WHERE bookUrl=?",
            params![
                pattern,
                chapters.len(),
                index,
                pos,
                chapters[index].title,
                chapters.last().map(|c| &c.title),
                dir.charset,
                url
            ],
        )?;
        if reversed {
            self.reverse_entries(&url)?;
        }
        Ok(chapters.len())
    }

    pub(crate) fn epub_image(
        &self,
        url: String,
        key: String,
    ) -> Result<impl FnOnce() -> Result<Vec<u8>> + use<>> {
        if !url.ends_with(".epub")
            || !image_extension(&key)
            || !self
                .db
                .prepare_cached("SELECT 1 FROM books WHERE bookUrl=? AND origin='loc_book'")?
                .exists([&url])?
        {
            return Err("无效的书内图片".into());
        }
        self.managed(&url)?;
        Ok(move || {
            let mut book = Epub::open(BufReader::new(File::open(url)?)).ok_or("EPUB 文件无效")?;
            let bytes = book
                .resource(&key)
                .filter(|b| b.len() <= 16 << 20)
                .ok_or("图片缺失或过大")?;
            Ok(bytes)
        })
    }

    pub(crate) fn chapter_file(
        &self,
        url: String,
        index: i32,
        key: &str,
        original: bool,
    ) -> Result<impl FnOnce() -> Result<ChapterPage> + use<>> {
        let step = if self.reversed_toc(&url)? { -1 } else { 1 };
        let (href, next, from, to, volume, physical, tags): (
            String,
            String,
            Option<u64>,
            Option<u64>,
            bool,
            usize,
            i64,
        ) = self.db.query_row(
            "SELECT coalesce(c.resourceUrl,''),coalesce(n.resourceUrl,''),c.start,c.end,c.isVolume,
             CASE WHEN ?4=-1 THEN b.totalChapterNum-1-c.[index] ELSE c.[index] END,
             CASE WHEN json_valid(b.readConfig) THEN
               CAST(coalesce(json_extract(b.readConfig,'$.delTag'),0) AS INTEGER) ELSE 0 END
             FROM chapters c JOIN books b ON c.bookUrl=b.bookUrl
             LEFT JOIN chapters n ON n.bookUrl=c.bookUrl AND n.[index]=c.[index]+?4
             WHERE b.bookUrl=?1 AND b.origin='loc_book' AND c.[index]=?2 AND c.url=?3",
            params![url, index, key, step],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                    r.get(6)?,
                ))
            },
        )?;
        self.managed(&url)?;
        let edit = if original {
            None
        } else {
            self.chapter_edit(&url, index, key)?
        };
        Ok(move || {
            let path = Path::new(&url);
            let source = if extension(path) == "txt" {
                text_path(path, &href)?
            } else {
                path.to_owned()
            };
            let mut file = BufReader::new(File::open(source)?);
            let mut images = Illustrations::default();
            let mut offsets = Vec::new();
            let text = match extension(path).as_str() {
                "txt" | "md" => {
                    let start = from.ok_or("章节起点缺失")?;
                    let count = to
                        .and_then(|end| end.checked_sub(start))
                        .filter(|&len| len <= 64 << 20)
                        .ok_or("章节范围错误")?;
                    file.seek(SeekFrom::Start(start))?;
                    let mut body = String::new();
                    if file.take(count).read_to_string(&mut body)? as u64 != count {
                        return Err("正文不完整".into());
                    }
                    body
                }
                "umd" => Umd::read(file)?.chapter(physical).ok_or("UMD 正文缺失")?,
                "epub" => {
                    let body = epub_body(
                        Epub::open(file).ok_or("EPUB 文件无效")?,
                        &href,
                        &next,
                        &mut images,
                        tags,
                    )?;
                    let text = markup(&body)?;
                    if edit.is_none() {
                        offsets =
                            illustration_offsets(&body, &images.starts, &text).unwrap_or_default();
                    }
                    text
                }
                "mobi" | "azw" | "azw3" if volume && href == next => String::new(),
                "mobi" | "azw" | "azw3" => {
                    let mut book = Mobi::open(file, true).ok_or("MOBI 文件无效")?;
                    let entry = if href.starts_with("section/") {
                        href
                    } else {
                        format!("chapter/{href}\n{next}")
                    };
                    markup(&String::from_utf8(
                        book.bytes(&entry).ok_or("MOBI 正文缺失")?,
                    )?)?
                }
                _ => return Err("无法识别电子书格式".into()),
            };
            Ok((edit.unwrap_or(text), images.names, offsets))
        })
    }
}

#[test]
fn picker_import_preserves_offsets_and_commits_only_complete_books() -> Result<()> {
    let root = tempfile::tempdir()?;
    let db = root.path().join("funread.db");
    let mut db = Store::open(db.to_str().unwrap(), true, "zh_CN", str::cmp)?;
    let directory = root.path().join("books").join("one");
    fs::create_dir_all(&directory)?;
    let path = directory.join("book.txt");
    let url = path.to_str().unwrap();
    let original = "第一章 山\n一段文字😀\r\n第二章 水\n完。";
    fs::write(&path, original)?;
    let commit = Store::prepare_import(url.into(), "山水.txt".into(), 100, &[], None, None)?;
    commit(&mut db)?;
    assert!(db.import_target(url).is_err());
    assert!(db.chapter_file(url.into(), 0, "stale", false).is_err());
    for (index, text) in ["第一章 山\n一段文字😀\r\n", "第二章 水\n完。"]
        .into_iter()
        .enumerate()
    {
        let read = db.chapter_file(url.into(), index as i32, &format!("{url}#{index}"), false)?;
        assert_eq!(read()?.0, text);
        let words: String = db.db.query_row(
            "SELECT wordCount FROM chapters WHERE bookUrl=?1 AND [index]=?2",
            params![url, index],
            |row| row.get(0),
        )?;
        assert_eq!(words, format!("{}字", text.encode_utf16().count()));
    }
    let key = format!("{url}#0");
    let edit = serde_json::to_vec(&(url, 0, &key, (), "本地修改", ()))?;
    db.application("editChapter", &edit)?;
    let read = |raw| db.chapter_file(url.into(), 0, &key, raw)?().map(|page| page.0);
    assert_eq!(read(true)?, "第一章 山\n一段文字😀\r\n");
    assert_eq!(read(false)?, "本地修改");
    fs::remove_file(&path)?;
    assert!(read(true).is_err());
    assert_eq!(db.chapter_edit(url, 0, &key)?.as_deref(), Some("本地修改"));
    Ok(())
}

#[test]
fn charset_change_preserves_raw_bytes_and_rollback_keeps_readable_chapters() -> Result<()> {
    let root = tempfile::tempdir()?;
    let db = root.path().join("funread.db");
    let mut store = Store::open(db.to_str().unwrap(), true, "zh_CN", str::cmp)?;
    let dir = root.path().join("books/document");
    fs::create_dir_all(&dir)?;
    let path = dir.join("book.txt");
    let url = path.to_str().unwrap();
    let text = "第一章 雨\n清晨的小路。\n第二章 风\n回家。";
    let bytes = encoding_rs::GBK.encode(text).0;
    fs::write(&path, &bytes)?;
    Store::prepare_import(url.into(), "雨.txt".into(), 1, &[], None, None)?(&mut store)?;
    let args = serde_json::to_vec(&(url, format!("{url}#0"), "GBK"))?;
    store.application("changeCharset", &args)?;
    let key: String = store
        .db
        .query_row("SELECT url FROM chapters WHERE [index]=0", [], |r| r.get(0))?;
    let bad = serde_json::to_vec(&(url, &key, "UTF-8"))?;
    assert!(store.application("changeCharset", &bad).is_err());
    assert_eq!(fs::read(&path)?, bytes.as_ref());
    let read = store.chapter_file(url.into(), 0, &key, false)?;
    assert_eq!(read()?.0, "第一章 雨\n清晨的小路。\n");
    Ok(())
}

#[test]
fn manual_txt_rule_moves_bookmarks_and_progress_without_rewriting_text() -> Result<()> {
    check_txt_rule(false)?;
    check_txt_rule(true)
}

#[cfg(test)]
fn check_txt_rule(reversed: bool) -> Result<()> {
    let root = tempfile::tempdir()?;
    let file = root.path().join("funread.db");
    let mut store = Store::open(file.to_str().unwrap(), true, "zh_CN", str::cmp)?;
    let dir = root.path().join("books/local");
    fs::create_dir_all(&dir)?;
    let path = dir.join("book.txt");
    let url = path.to_str().unwrap();
    let first = "第一章 山\n😀\r\n";
    let text = format!("{first}第二章 水\n尾声\n完。");
    fs::write(&path, &text)?;
    Store::prepare_import(url.into(), "山水.txt".into(), 100, &[], None, None)?(&mut store)?;
    store.db.execute_batch(
        "UPDATE books SET durChapterIndex=1,durChapterPos=2;
         INSERT INTO bookmarks SELECT 9,name,author,1,3,'第二章 水','水','笔记' FROM books;",
    )?;
    let args = |rule: &str| serde_json::to_vec(&(url, format!("{url}#1"), rule));
    assert!(store.application("reindexText", &args("^未命中")?).is_err());
    if reversed {
        store
            .db
            .execute("UPDATE books SET readConfig='{\"reverseToc\":true}'", [])?;
        let last = store.reverse_entries(url)? as i32 - 1;
        let read = store.chapter_file(url.into(), last, &format!("{url}#0"), false)?;
        assert_eq!(read()?.0, first);
    }
    store.application("reindexText", &args("^第一章|^尾声")?)?;
    assert_eq!(store.reversed_toc(url)?, reversed);
    if reversed {
        let title: String =
            store
                .db
                .query_row("SELECT title FROM chapters WHERE [index]=0", [], |r| {
                    r.get(0)
                })?;
        assert_eq!(title, "尾声");
    }
    let offset = first.encode_utf16().count();
    let saved: (usize, usize, usize, usize) = store.db.query_row(
        "SELECT durChapterIndex,durChapterPos,chapterIndex,chapterPos FROM books,bookmarks",
        [],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
    )?;
    let index = usize::from(reversed);
    assert_eq!(saved, (index, offset + 2, index, offset + 3));
    assert!(store.application("reindexText", &args("^第二章")?).is_err());
    assert_eq!(fs::read_to_string(path)?, text);
    Ok(())
}

#[test]
fn reconnect_legacy_document_preserves_progress_and_rolls_back_incomplete_files() -> Result<()> {
    let root = tempfile::tempdir()?;
    let mut store = Store::open(
        root.path().join("funread.db").to_str().unwrap(),
        true,
        "zh_CN",
        str::cmp,
    )?;
    store.db.execute_batch("INSERT INTO books(bookUrl,name,durChapterIndex,durChapterPos) VALUES('content://old','山水',1,3);
        INSERT INTO bookmarks(time,bookName,bookAuthor,chapterIndex,chapterPos,chapterName,bookText,content)
        VALUES(99,'山水','',0,1,'第二章 水','文','笔记');")?;
    let dir = root.path().join("books/new");
    fs::create_dir_all(&dir)?;
    let file = dir.join("book.txt");
    let url = file.to_str().unwrap();
    let attach = || {
        Store::prepare_import(
            url.into(),
            "山水.txt".into(),
            100,
            &[],
            None,
            Some(["content://old".into(), "山水".into(), "".into()]),
        )
    };
    fs::write(&file, "第一章 山\n一段文字")?;
    assert!(attach()?(&mut store).is_err());
    fs::write(&file, "第一章 山\n一段文字\n第二章 水\n完。")?;
    attach()?(&mut store)?;
    assert!(attach()?(&mut store).is_err());
    assert!(
        store
            .db
            .prepare(
                "SELECT 1 FROM books WHERE bookUrl=? AND durChapterIndex=1 AND durChapterPos=3"
            )?
            .exists([url])?
    );
    assert!(
        store
            .db
            .prepare("SELECT 1 FROM bookmarks WHERE chapterIndex=1 AND content='笔记'")?
            .exists([])?
    );
    Ok(())
}

#[test]
fn unbroken_utf8_lines_rejoin_at_scalar_boundaries() -> Result<()> {
    let root = tempfile::tempdir()?;
    let path = root.path().join("book.txt");
    let text = "山".repeat(180000);
    fs::write(&path, &text)?;
    let book = Directory::text(&path, &[])?;
    let mut cursor = 0;
    for chapter in book.chapters {
        let (start, end) = chapter.bytes.unwrap();
        assert_eq!(start, cursor);
        assert!(text.is_char_boundary(end as usize));
        cursor = end;
    }
    assert_eq!(cursor as usize, text.len());
    Ok(())
}

#[test]
fn split_long_txt_round_trip_preserves_utf16_positions() -> Result<()> {
    let root = tempfile::tempdir()?;
    let db = root.path().join("funread.db");
    let mut store = Store::open(db.to_str().unwrap(), true, "zh_CN", str::cmp)?;
    let dir = root.path().join("books/local");
    fs::create_dir_all(&dir)?;
    let path = dir.join("long.txt");
    let url = path.to_str().unwrap();
    let text = format!("第一章 山\n{}第二章 水\n尾声", "山😀水\n".repeat(11000));
    fs::write(&path, &text)?;
    Store::prepare_import(url.into(), "长篇.txt".into(), 100, &[], None, None)?(&mut store)?;
    store.db.execute_batch(
        "UPDATE books SET tocUrl='^第',durChapterIndex=1,durChapterPos=8;
         INSERT INTO bookmarks SELECT 9,name,author,1,10,'山','水','笔记' FROM books;",
    )?;
    for split in [false, true] {
        let key: String =
            store
                .db
                .query_row("SELECT url FROM chapters WHERE [index]=0", [], |r| r.get(0))?;
        store.application("splitLongChapter", &serde_json::to_vec(&(url, key, split))?)?;
        let saved: (usize, usize, usize, usize) = store.db.query_row(
            "SELECT durChapterIndex,durChapterPos,chapterIndex,chapterPos FROM books,bookmarks",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )?;
        assert_eq!(saved, if split { (1, 8, 1, 10) } else { (0, 13, 0, 15) });
    }
    assert_eq!(fs::read_to_string(path)?, text);
    Ok(())
}
