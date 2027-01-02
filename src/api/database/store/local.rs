use super::{Result, Store};
use crate::api::database::ImportOptions;
use encoding_rs::Encoding;
use funread_app_core::{content, epub_read::Epub, html, mobi::Mobi, text_file, umd::Umd};
use regex::Regex;
use rusqlite::params;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::LazyLock;
use std::time::{SystemTime, UNIX_EPOCH};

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
    words: Option<String>,
}

fn select_text_rule(
    file: &mut File,
    original: Option<&mut OriginalText>,
    rules: &[(&str, fancy_regex::Regex)],
) -> Result<Option<usize>> {
    if rules.is_empty() {
        return Ok(None);
    }
    let mut sample = Vec::new();
    if let Some(raw) = original {
        // A 512000-byte GBK sample can occupy substantially more space in the UTF-8 copy.
        raw.file
            .by_ref()
            .take(512_000 - raw.first)
            .read_to_end(&mut sample)?;
        raw.file.seek(SeekFrom::Start(raw.first))?;
        let mut decoded = String::with_capacity(sample.len() * 4 + 8);
        if !raw.decoder().push(&sample, false, &mut decoded) {
            return Err("无法读取目录样本".into());
        }
        sample = decoded.into_bytes();
    } else {
        Read::by_ref(file).take(512_000).read_to_end(&mut sample)?;
        file.rewind()?;
    }
    let mut scores = vec![(0, 0); rules.len()];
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
            for ((_, rule), (score, last)) in rules.iter().zip(&mut scores) {
                if let Ok(Some(m)) = rule.find_from_pos(&input, usize::from(pos != 0)) {
                    let base = pos - i32::from(pos != 0);
                    let start = base + input[..m.start()].encode_utf16().count() as i32;
                    let end = start + m.as_str().encode_utf16().count() as i32;
                    if let Some([hits, next]) = text_file::rule_hits(&[start, end], *last) {
                        *score += hits;
                        *last = next;
                    }
                }
            }
        }
        pos += line.encode_utf16().count() as i32;
    }
    // Android accepts a single hit and keeps the first rule when scores tie.
    Ok(scores
        .iter()
        .enumerate()
        .rev()
        .filter(|(_, (score, _))| *score > 0)
        .max_by_key(|(_, (score, _))| score)
        .map(|(index, _)| index))
}

fn text_path(path: &Path, href: &str) -> Result<std::path::PathBuf> {
    let Some(label) = href.strip_prefix("charset:") else {
        return Ok(path.to_owned());
    };
    let codec = Encoding::for_label(label.as_bytes()).ok_or("未知文本编码")?;
    let name = if label == "GB2312" {
        label
    } else {
        codec.name()
    };
    Ok(path.with_extension(format!("{name}.utf8")))
}

// The WHATWG decoder aliases GB2312 to GBK. Reuse the strict export table so a
// round trip preserves both punctuation and byte offsets, even at a chunk edge.
enum TextDecoder {
    Gb2312(Option<u8>),
    Other(encoding_rs::Decoder),
}

impl TextDecoder {
    fn push(&mut self, bytes: &[u8], last: bool, output: &mut String) -> bool {
        match self {
            Self::Gb2312(lead) => {
                static TABLE: LazyLock<std::collections::HashMap<[u8; 2], char>> =
                    LazyLock::new(|| {
                        crate::database::GB2312
                            .iter()
                            .map(|(&ch, &pair)| (pair, ch))
                            .collect()
                    });
                for &byte in bytes {
                    if let Some(first) = lead.take() {
                        let Some(&ch) = TABLE.get(&[first, byte]) else {
                            return false;
                        };
                        output.push(ch);
                    } else if byte.is_ascii() {
                        output.push(char::from(byte));
                    } else {
                        *lead = Some(byte);
                    }
                }
                !last || lead.is_none()
            }
            Self::Other(decoder) => {
                let (status, n, invalid) = decoder.decode_to_string(bytes, output, last);
                !invalid && n == bytes.len() && status == encoding_rs::CoderResult::InputEmpty
            }
        }
    }
}

// The reader stores UTF-8 offsets, but Android measures both chapter limits in source bytes.
#[derive(Clone, Copy)]
struct TextOffset {
    utf8: u64,
    source: u64,
}

struct OriginalText {
    file: BufReader<File>,
    encoding: &'static Encoding,
    gb2312: bool,
    first: u64,
    at: u64,
    end: u64,
}

impl OriginalText {
    fn open(path: &Path, encoding: &'static Encoding, gb2312: bool) -> Result<Option<Self>> {
        // The UTF-8 copy already excludes any BOM.
        if encoding == encoding_rs::UTF_8 {
            return Ok(None);
        }
        let mut file = BufReader::new(File::open(path)?);
        let end = file.get_ref().metadata()?.len();
        let first = Encoding::for_bom(file.fill_buf()?).map_or(0, |(_, n)| n);
        file.consume(first);
        Ok(Some(Self {
            file,
            encoding,
            gb2312,
            first: first as u64,
            at: first as u64,
            end,
        }))
    }

    fn utf16(&self) -> bool {
        self.encoding == encoding_rs::UTF_16LE || self.encoding == encoding_rs::UTF_16BE
    }

    fn decoder(&self) -> TextDecoder {
        if self.gb2312 {
            TextDecoder::Gb2312(None)
        } else {
            TextDecoder::Other(self.encoding.new_decoder_without_bom_handling())
        }
    }

    fn next_line(&mut self, units: u64) -> Result<()> {
        if self.utf16() {
            self.at = self.first + units * 2;
        } else {
            // Other supported encodings keep line feeds as single ASCII bytes.
            let consumed = self.file.skip_until(b'\n')?;
            if consumed == 0 {
                return Err("原文件与解码副本不符".into());
            }
            self.at += consumed as u64;
        }
        if self.at > self.end {
            return Err("原文件与解码副本不符".into());
        }
        Ok(())
    }

    fn title_bytes(&self, title: &str) -> u64 {
        if self.utf16() {
            title.encode_utf16().count() as u64 * 2
        } else if self.gb2312 {
            title
                .chars()
                .map(|ch| if ch.is_ascii() { 1 } else { 2 })
                .sum()
        } else {
            self.encoding.encode(title).0.len() as u64
        }
    }
}

impl Entry {
    fn identity(&self) -> (&str, &str, bool) {
        (&self.href, &self.title, self.volume)
    }

    fn check_text_offset(&self, source: &Path, offset: u64) -> Result<()> {
        let (start, end) = self.bytes.ok_or("缺少章节范围")?;
        let mut file = File::open(source)?;
        file.seek(SeekFrom::Start(start))?;
        let mut body = String::new();
        if file.take(end - start).read_to_string(&mut body)? as u64 != end - start
            || offset > body.encode_utf16().count() as u64
        {
            return Err("书签或进度超出新章节，已保留原目录".into());
        }
        Ok(())
    }

    fn text(title: String, start: u64, end: u64, units: u64, count: u64) -> Result<Self> {
        Ok(Self {
            title,
            bytes: Some((start, end)),
            words: Some(crate::api::books::word_count_label(count.try_into()?, None)),
            units,
            ..Self::default()
        })
    }
}

fn plain_entries(
    file: &mut File,
    original: Option<&mut OriginalText>,
    start: TextOffset,
    end: TextOffset,
    title: Option<&str>,
    mut units: u64,
) -> Result<Vec<Entry>> {
    let from = start.source.try_into()?;
    let to = end.source.try_into()?;
    let rows = if let Some(raw) = original {
        raw.file.seek(SeekFrom::Start(start.source))?;
        let mut decoder = raw.decoder();
        let mut decoded = String::new();
        let mut consumed = start.source;
        // Carry an unfinished scalar across raw byte windows. The callback accumulates
        // corresponding UTF-8 byte lengths, including the short tail merged by the core.
        text_file::plain_chapters(&mut raw.file, from, to, |part| {
            if part.is_empty() {
                return Some(0);
            }
            decoded.clear();
            decoded.reserve(part.len() * 4 + 8);
            consumed += part.len() as u64;
            decoder
                .push(part, consumed == end.source, &mut decoded)
                .then_some(decoded.len() as i32)
        })
    } else {
        file.seek(SeekFrom::Start(start.utf8))?;
        text_file::plain_chapters(&mut *file, from, to, |part| Some(part.len() as i32))
    }
    .ok_or("文本分章失败")?;
    let mut entries = Vec::with_capacity(rows.len());
    let mut cursor = start.utf8;
    let mut boundary = cursor;
    for [block, number, _, _, bytes] in rows {
        boundary += bytes as u64;
        let mut limit = boundary;
        // A 512000-byte window may end inside an unbroken UTF-8 line.
        if limit < end.utf8 {
            file.seek(SeekFrom::Start(limit))?;
            let mut byte = [0];
            while file.read(&mut byte)? != 0 && byte[0] & 0xc0 == 0x80 {
                limit += 1;
            }
        }
        if limit > end.utf8 {
            return Err("原文件与解码副本不符".into());
        }
        if cursor < limit {
            file.seek(SeekFrom::Start(cursor))?;
            let mut part = String::new();
            Read::by_ref(file)
                .take(limit - cursor)
                .read_to_string(&mut part)?;
            let count = part.encode_utf16().count() as u64;
            let name = match title {
                Some(name) => format!("{name}({})", entries.len() + 1),
                None => format!("第{block}章({number})"),
            };
            entries.push(Entry::text(name, cursor, limit, units, count)?);
            units += count;
            cursor = limit;
        }
    }
    if cursor != end.utf8 {
        return Err("分章内容不完整".into());
    }
    Ok(entries)
}

impl Directory {
    fn title_from_name(&mut self, filename: &str, credits: Option<&[String; 2]>) {
        let stem = filename.rsplit_once('.').map_or(filename, |(name, _)| name);
        let units: Vec<_> = stem.encode_utf16().collect();
        let clean = |text: &[u16], author: bool| {
            String::from_utf16_lossy(&content::strip_credit(text, author, true, true))
                .trim_matches(|c| c <= ' ')
                .to_owned()
        };
        let (name, author) = if let Some([name, author]) = credits {
            (name.clone(), author.clone())
        } else if let Some([a, b, c, d, e, f]) = content::file_credits(&units, true) {
            let author = [
                &units[a as usize..b as usize],
                &units[e as usize..f as usize],
            ]
            .concat();
            (
                String::from_utf16_lossy(&units[c as usize..d as usize]),
                clean(&author, true),
            )
        } else {
            let name = clean(&units, false);
            let rest: Vec<_> = stem.replace(&name, "").encode_utf16().collect();
            let mut author = clean(&rest, true);
            if author.encode_utf16().count() == units.len() {
                author.clear();
            }
            (name, author)
        };
        if self.title.trim().is_empty() {
            self.title = if name.trim().is_empty() {
                stem.trim().to_owned()
            } else {
                name
            };
        }
        if self.author.trim().is_empty() {
            self.author = author;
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
        let (dir, copy) = Self::stage_text(path, patterns, charset, explicit, split)?;
        if let Some(copy) = copy {
            copy.persist(text_path(path, &dir.chapters[0].href)?)?;
        }
        Ok(dir)
    }

    fn stage_text(
        path: &Path,
        patterns: &[String],
        charset: Option<&str>,
        explicit: bool,
        split: bool,
    ) -> Result<(Self, Option<tempfile::NamedTempFile>)> {
        let mut file = BufReader::new(File::open(path)?);
        let mut prefix = Vec::new();
        file.by_ref().take(8192).read_to_end(&mut prefix)?;
        if prefix.is_empty() {
            return Err("空文件".into());
        }
        file.rewind()?;
        let bom = Encoding::for_bom(&prefix).map(|(e, _)| e);
        let encoding = match charset {
            Some("UTF-16" | "Unicode") => Some(if bom == Some(encoding_rs::UTF_16LE) {
                encoding_rs::UTF_16LE
            } else {
                encoding_rs::UTF_16BE
            }),
            Some(name) => Encoding::for_label_no_replacement(name.as_bytes()),
            None => bom.or_else(|| {
                Encoding::for_label(funread_app_core::charset::detect(&prefix).as_bytes())
            }),
        }
        .ok_or("未知文本编码")?;
        if bom.is_some_and(|codec| codec != encoding) {
            return Err("指定编码与文件头不符".into());
        }
        let gb2312 = charset.is_some_and(|name| name.eq_ignore_ascii_case("GB2312"));
        let mut decoder = if gb2312 {
            TextDecoder::Gb2312(None)
        } else {
            TextDecoder::Other(encoding.new_decoder_with_bom_removal())
        };
        let mut temp = tempfile::NamedTempFile::new_in(path.parent().ok_or("缺少导入目录")?)?;
        let mut bytes = [0u8; 32 * 1024];
        let mut output = String::with_capacity(bytes.len() * 4);
        loop {
            let n = file.read(&mut bytes)?;
            if charset == Some("ASCII") && !bytes[..n].is_ascii() {
                return Err("文件包含非 ASCII 字符".into());
            }
            if !decoder.push(&bytes[..n], n == 0, &mut output) {
                return Err("文本解码失败，请检查文件编码".into());
            }
            temp.write_all(output.as_bytes())?;
            output.clear();
            if n == 0 {
                break;
            }
        }
        temp.as_file().sync_all()?;
        let mut dir = Self::text_chapters(
            temp.reopen()?,
            patterns,
            &mut [],
            explicit,
            split,
            OriginalText::open(path, encoding, gb2312)?,
        )?;
        dir.charset = Some(charset.unwrap_or(encoding.name()).to_owned());
        // Keep the original bytes for later charset changes, including Markdown.
        if encoding != encoding_rs::UTF_8 || bom.is_some() {
            let href = format!(
                "charset:{}",
                if gb2312 { "GB2312" } else { encoding.name() }
            );
            for chapter in &mut dir.chapters {
                chapter.href.clone_from(&href);
            }
            return Ok((dir, Some(temp)));
        }
        Ok((dir, None))
    }

    fn text_chapters(
        mut file: File,
        patterns: &[String],
        previous: &mut [u64],
        explicit: bool,
        split: bool,
        mut original: Option<OriginalText>,
    ) -> Result<Self> {
        static HEADING: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(
            r"(?i)^(?:序章|楔子|终章|尾声|番外|前言|后记|第\s{0,4}[0-9０-９〇零一二两三四五六七八九十百千万壹贰叁肆伍陆柒捌玖拾佰仟]+\s{0,4}[卷章节回话部篇集]|chapter\s+\d+)"
        ).unwrap()
        });
        let mut custom = Vec::new();
        for pattern in patterns.iter().filter(|p| !p.is_empty()) {
            let rule = fancy_regex::RegexBuilder::new(&format!("(?m){pattern}"))
                .backtrack_limit(100_000)
                .delegate_size_limit(2 << 20)
                .build();
            match rule {
                Ok(regex) => custom.push((pattern.as_str(), regex)),
                Err(error) if explicit => return Err(error.into()),
                Err(_) => continue,
            }
        }
        let mut bytes = [0u8; 32 * 1024];
        let length = file.metadata()?.len();
        let first = TextOffset {
            utf8: 0,
            source: original.as_ref().map_or(0, |s| s.first),
        };
        let last = TextOffset {
            utf8: length,
            source: original.as_ref().map_or(length, |s| s.end),
        };
        if previous.last().is_some_and(|&n| n != length) || (explicit && custom.len() != 1) {
            return Err("原文件长度或目录规则已变更".into());
        }
        let selected = if explicit {
            Some(0)
        } else {
            select_text_rule(&mut file, original.as_mut(), &custom)?
        };
        let mut boundary = 0;
        let mut headings = Vec::new();
        let mut units = 0_u64;
        let mut line_start = 0;
        let mut offset = 0;
        let mut beginning = true;
        let mut intro_end = 0;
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
                                        .1
                                        .find_from_pos(
                                            &format!("\n{}", raw.trim_end_matches('\r')),
                                            1,
                                        )
                                        .is_ok_and(|m| m.is_some()),
                                    Some(i) => custom[i].1.is_match(raw.trim_end_matches('\r'))?,
                                    None => patterns.is_empty() && HEADING.is_match(text),
                                };
                            if heading {
                                let from = offset - title.len() as u64 - u64::from(byte == b'\n');
                                if headings.is_empty() && !beginning && from > 0 {
                                    intro_end = from;
                                    headings.push((first, "前言".to_owned(), 0, false));
                                }
                                let start = TextOffset {
                                    utf8: from,
                                    source: original.as_ref().map_or(from, |s| s.at),
                                };
                                headings.push((start, text.to_owned(), line_start, true));
                            } else if let Some(last) = headings.last_mut() {
                                last.3 = false;
                            }
                            beginning = false;
                        }
                    } else {
                        beginning = false;
                        if let Some(last) = headings.last_mut() {
                            last.3 = false;
                        }
                    }
                    if byte == b'\n'
                        && let Some(raw) = original.as_mut()
                    {
                        raw.next_line(units)?;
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
        if (explicit && headings.is_empty())
            || (!previous.is_empty() && boundary + 1 != previous.len())
        {
            return Err("未找到匹配的章节或旧目录不完整，保留原目录".into());
        }
        if let Some(last) = previous.last_mut() {
            *last = units;
        }
        if let Some(heading) = headings.first_mut() {
            heading.0 = first;
            heading.2 = 0;
        }
        let mut description = String::new();
        if intro_end > 0 {
            let mut bytes = vec![0; intro_end.min(2000) as usize];
            file.rewind()?;
            file.read_exact(&mut bytes)?;
            let mut remaining = 500;
            for c in String::from_utf8_lossy(&bytes).chars() {
                if remaining < c.len_utf16() {
                    break;
                }
                remaining -= c.len_utf16();
                description.push(c);
            }
        }
        let mut chapters = Vec::new();
        if headings.is_empty() {
            chapters = plain_entries(&mut file, original.as_mut(), first, last, None, 0)?;
        } else {
            for (i, &(start, ref title, position, blank)) in headings.iter().enumerate() {
                let next = headings.get(i + 1);
                let end = next.map_or(last, |h| h.0);
                if !split || end.source - start.source <= 102_400 {
                    let count = next.map_or(units, |h| h.2) - position;
                    let mut chapter =
                        Entry::text(title.clone(), start.utf8, end.utf8, position, count)?;
                    chapter.volume = blank && next.is_some();
                    chapters.push(chapter);
                    continue;
                }
                // Retain the title range so bookmarks can move back when splitting is turned off.
                file.seek(SeekFrom::Start(start.utf8))?;
                let mut prefix = vec![0; title.len()];
                file.read_exact(&mut prefix)?;
                let mut body = start;
                let mut at = position;
                if prefix == title.as_bytes() {
                    let bytes = title.len() as u64;
                    body.utf8 += bytes;
                    body.source += original
                        .as_ref()
                        .map_or(bytes, |raw| raw.title_bytes(title));
                    let count = title.encode_utf16().count() as u64;
                    chapters.push(Entry::text(
                        title.clone(),
                        start.utf8,
                        body.utf8,
                        position,
                        count,
                    )?);
                    at += count;
                }
                chapters.extend(plain_entries(
                    &mut file,
                    original.as_mut(),
                    body,
                    end,
                    Some(title),
                    at,
                )?);
            }
        }
        Ok(Self {
            chapters,
            description,
            words: Some(crate::api::books::word_count_label(units.try_into()?, None)),
            toc_rule: selected.map(|i| custom[i].0.to_owned()),
            ..Self::default()
        })
    }

    fn read(
        path: &Path,
        filename: &str,
        patterns: &[String],
        pages: Option<usize>,
        options: &ImportOptions,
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
            "txt" | "md" => match &options.charset {
                Some(charset) => Self::decode_text(path, patterns, Some(charset), false, true)?,
                None => Self::text(path, patterns)?,
            },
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
        directory.title_from_name(filename, options.credits.as_ref());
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
            words: None,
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

const PDF_CHAPTER_SIZE: usize = 10;

impl Store {
    // Existing Android directories already contain one row per chapter.
    pub(super) fn rows_per_chapter(&self, origin: &str, url: &str) -> Result<i32> {
        if origin == "loc_book"
            && extension(Path::new(url)) == "pdf"
            && self
                .db
                .prepare_cached(
                    "SELECT 1 FROM chapters WHERE bookUrl=? AND [index]=0 AND title='第 1 页'",
                )?
                .exists([url])?
        {
            Ok(PDF_CHAPTER_SIZE as i32)
        } else {
            Ok(1)
        }
    }
}

pub(super) fn android_pdf_progress(page: usize, hidden: bool) -> (usize, String, usize) {
    let chapter = page / PDF_CHAPTER_SIZE;
    let offset = page % PDF_CHAPTER_SIZE;
    let title = format!("分段_{chapter}");
    let heading = if hidden || offset == 0 {
        0
    } else {
        title.encode_utf16().count() + 1
    };
    (chapter, title, heading + 2 * offset)
}

// TextChapterLayout appends one placeholder and one paragraph break per PDF image.
pub(super) fn pdf_progress(
    count: usize,
    index: usize,
    title: Option<&str>,
    pos: usize,
    hidden: bool,
) -> Result<usize> {
    let Some(title) = title.filter(|s| s.starts_with("分段_")) else {
        if index < count
            && title.is_none_or(|s| s.is_empty() || s == format!("第 {} 页", index + 1))
        {
            return Ok(index);
        }
        return Err("无法定位原 PDF 页码，已保留原书".into());
    };
    if title != format!("分段_{index}") {
        return Err("PDF 分段与目录位置不符，已保留原书".into());
    }
    let heading = if hidden {
        0
    } else {
        title.encode_utf16().count() + 1
    };
    let offset = pos.saturating_sub(heading) / 2;
    index
        .checked_mul(PDF_CHAPTER_SIZE)
        .and_then(|n| n.checked_add(offset))
        .filter(|&page| offset < PDF_CHAPTER_SIZE && page < count)
        .ok_or_else(|| "PDF 分段或进度越界，已保留原书".into())
}

pub(super) fn valid_archive_name(name: &str) -> bool {
    name.len() <= 2048
        && !name.contains(['/', '\\'])
        && !name.contains(char::is_control)
        && matches!(extension(Path::new(name)).as_str(), "zip" | "7z" | "rar")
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
    let root = doc.root_element().range();
    let mut from = fragment(start, root.start);
    let to = fragment(stop, root.end);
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
        Regex::new(r"(?is)<(?:head|style|script)\b[^>]*>.*?</(?:head|style|script)>|<\?xml\b.*?\?>|<!DOCTYPE\b[^>]*>").unwrap()
    });
    let visible = HIDDEN.replace_all(text, "");
    let units = html::format_html(
        &visible.encode_utf16().collect::<Vec<_>>(),
        false,
        true,
        |ch| Some(ch.is_numeric()),
    )
    .ok_or("正文解析失败")?;
    // Decode after stripping tags so &lt;img&gt; remains literal text.
    let decoded = units
        .contains(&38)
        .then(|| html::unescape_html4(&units))
        .flatten();
    Ok(String::from_utf16_lossy(
        decoded.as_deref().unwrap_or(&units),
    ))
}

#[test]
fn exported_epub_prologue_and_entities_do_not_change_illustration_anchors() -> Result<()> {
    let page = r#"<?xml version="1.0"?><!DOCTYPE html><html><head><title>Title</title></head><body>甲&amp;😀<img src="a.png"/>&lt;乙&gt;</body></html>"#;
    let part = epub_part(page, "", "", 0)?;
    let text = markup(&part)?;
    assert_eq!(text.trim(), "甲&😀<乙>");
    let mut images = Illustrations::default();
    collect_images("OPS/p.xhtml", &part, 0, &mut images);
    let at = text.split_once('<').unwrap().0.encode_utf16().count();
    assert_eq!(
        illustration_offsets(&part, &images.starts, &text),
        Some(vec![at])
    );
    assert_eq!(
        markup("<?xml version='1.0'?><!DOCTYPE html><br>甲&amp;乙")?.trim(),
        "甲&乙"
    );
    Ok(())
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
        options: ImportOptions,
    ) -> Result<impl FnOnce(&mut Store) -> Result<String>> {
        if options.credits.as_ref().is_some_and(|[name, author]| {
            name.trim().is_empty()
                || [name, author]
                    .iter()
                    .any(|v| v.len() > 4096 || v.contains(char::is_control))
        }) || options.charset.as_ref().is_some_and(|name| name.len() > 64)
            || options.archive_name.as_ref().is_some_and(|name| {
                (previous.is_some() && options.web_file.is_none()) || !valid_archive_name(name)
            })
            || (previous.is_some() && !options.groups.is_empty())
            || (options.remote_revision.is_some()
                && (previous.is_none()
                    || options.credits.is_some()
                    || filename.contains(['/', '\\'])))
            || options.groups.keys().any(|id| id.count_ones() != 1)
        {
            return Err("书名、编码或导入分组无效".into());
        }
        let mut dir = Directory::read(Path::new(&url), &filename, patterns, pages, &options)?;
        if let Some(web) = &options.web_file {
            if previous.is_some() != web.saved_revision.is_some()
                || options.remote_revision.is_some()
                || filename.contains(['/', '\\'])
                || filename.contains(char::is_control)
                || web.name.trim().is_empty()
                || [&web.name, &web.author]
                    .iter()
                    .any(|s| s.len() > 4096 || s.contains(char::is_control))
                || web.intro.as_ref().is_some_and(|s| s.len() > 1 << 20)
                || [&web.cover_url, &web.custom_cover_url]
                    .into_iter()
                    .flatten()
                    .any(|s| {
                        s.len() > 8192
                            || s.contains(char::is_control)
                            || !(s.is_empty()
                                || s == "use_default_cover"
                                || s.starts_with("https://")
                                || s.starts_with("http://"))
                    })
            {
                return Err("在线书籍资料无效".into());
            }
            dir.title.clone_from(&web.name);
            if !web.author.trim().is_empty() {
                dir.author.clone_from(&web.author);
            }
            if let Some(intro) = &web.intro
                && !intro.trim().is_empty()
            {
                dir.description.clone_from(intro);
            }
        }
        Ok(move |store: &mut Store| {
            store.import_target(&url)?;
            store.begin()?;
            let write = || -> Result<()> {
                let db = &store.db;
                if let Some(web) = &options.web_file
                    && (!matches!(
                        store.source_for_result(&web.origin, web.revision, web.from_explore),
                        Ok((_, 3, _))
                    ) || store.source_variable(&web.origin)? != web.source_variable)
                {
                    return Err("书源已变更，请刷新后重试".into());
                }
                if let Some([old, name, author]) = &previous {
                    let root = Path::new(db.path().ok_or("书库已关闭")?)
                        .parent()
                        .ok_or("无效书库")?
                        .join("books");
                    if let Some(revision) = options.remote_revision {
                        if !db.prepare_cached(
                            "SELECT 1 FROM books WHERE bookUrl=? AND originName=? AND lastCheckTime=?
                             AND (origin='loc_book' OR origin GLOB 'webDav::*')",
                        )?.exists(params![old, filename, revision])? {
                            return Err("书籍已变更，请刷新后重试".into());
                        }
                        if store.has_chapter_edits(old)? {
                            return Err("本地章节已有修改，已保留原书".into());
                        }
                        // The staged copy is always a fresh file. Never overwrite the previous
                        // file or a file referenced by an upgraded Android row.
                        if fs::canonicalize(&url)? != Path::new(&url)
                            || Path::new(&url).parent() == Path::new(old).parent()
                        {
                            return Err("新旧书籍目录不能相同".into());
                        }
                        if store.reversed_toc(old)?
                            && db
                                .prepare_cached("SELECT 1 FROM chapters WHERE bookUrl=?")?
                                .exists([old])?
                        {
                            store.reverse_entries(old)?;
                        }
                    } else if Path::new(old).starts_with(root) || store.managed(old).is_ok() {
                        return Err("不能替换已导入的本地文件".into());
                    }
                    // Preserve progress, bookmarks and groups when a saved file source is
                    // resolved. Never attach to a normal online book or discard chapters.
                    let web = options.web_file.as_ref();
                    let (saved,title,pos):(usize,Option<String>,usize) = db.query_row(
                        "SELECT durChapterIndex,durChapterTitle,durChapterPos FROM books WHERE bookUrl=?1 AND name=?2 AND author=?3
                         AND ((?5 IS NULL AND (origin='loc_book' OR (?4 AND origin GLOB 'webDav::*')))
                          OR (origin=?5 AND lastCheckTime=?6 AND (type & 1024)=0 AND (type=3 OR (type & 488) IN (128,136))
                              AND NOT EXISTS(SELECT 1 FROM chapters WHERE bookUrl=?1)))",
                        params![old,name,author,options.remote_revision.is_some(),web.map(|w| &w.origin),
                            web.and_then(|w| w.saved_revision)], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?)))?;
                    let pdf = extension(Path::new(&url)) == "pdf";
                    let locate =
                        |index: usize, title: Option<&str>, position: usize| -> Result<usize> {
                            if pdf {
                                return pdf_progress(
                                    dir.chapters.len(),
                                    index,
                                    title,
                                    position,
                                    options.pdf_title_hidden,
                                );
                            }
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
                    let position = locate(saved, title.as_deref(), pos)?;
                    let mut marks=db.prepare("SELECT time,chapterIndex,chapterName,chapterPos FROM bookmarks WHERE bookName=? AND bookAuthor=?")?;
                    let records = marks
                        .query_map((name, author), |r| {
                            Ok((
                                r.get::<_, i64>(0)?,
                                r.get::<_, usize>(1)?,
                                r.get::<_, String>(2)?,
                                r.get::<_, usize>(3)?,
                            ))
                        })?
                        .collect::<rusqlite::Result<Vec<_>>>()?;
                    for (time, index, title, offset) in records {
                        let dest = locate(index, Some(&title), offset)?;
                        db.execute(
                            "UPDATE bookmarks SET chapterIndex=?,chapterName=?,chapterPos=? WHERE time=?",
                            params![dest, dir.chapters[dest].title, if pdf {0} else {offset},time],
                        )?;
                    }
                    db.execute("DELETE FROM chapters WHERE bookUrl=?", [old])?;
                    db.execute("UPDATE books SET bookUrl=?,originName=?,origin='loc_book',type=264 | (type & 512),totalChapterNum=?,durChapterIndex=?,durChapterTitle=?,latestChapterTitle=?,lastCheckTime=?,durChapterPos=? WHERE bookUrl=?",
                        params![url,filename,dir.chapters.len(),position,dir.chapters[position].title,dir.chapters.last().map(|r|&r.title),now,if pdf {0} else {pos},old])?;
                    if let Some(web) = web {
                        db.execute("UPDATE books SET canUpdate=0,tocUrl='',variable=NULL,
                            intro=coalesce(nullif(?,''),intro),coverUrl=coalesce(nullif(?,''),coverUrl) WHERE bookUrl=?",
                            params![dir.description,web.cover_url,url])?;
                    }
                } else {
                    if db.query_row(
                        &store.catalog.queries["Book.hasByNameAndAuthor"],
                        (&dir.title, &dir.author),
                        |r| r.get::<_, bool>(0),
                    )? {
                        return Err("书架中已有同名同作者书籍".into());
                    }
                    let order = store.top_book_order()?;
                    let mask = options.groups.keys().fold(0_i64, |mask, id| mask | id);
                    store.confirm_groups(mask, &options.groups)?;
                    db.execute(
                    "INSERT INTO books(bookUrl,originName,name,author,intro,type,totalChapterNum,durChapterTitle,latestChapterTitle,
                     latestChapterTime,lastCheckTime,durChapterTime,canUpdate,[order],[group],coverUrl,customCoverUrl)
                     VALUES(?1,?2,?3,?4,?5,264,?6,?7,?8,?9,?9,?9,0,?10,?11,?12,?13)",
                    params![url,filename,dir.title,dir.author,dir.description,dir.chapters.len(),
                        dir.chapters.first().map(|r|&r.title),dir.chapters.last().map(|r|&r.title),now,order,mask,
                        options.web_file.as_ref().and_then(|w| w.cover_url.as_deref()),
                        options.web_file.as_ref().and_then(|w| w.custom_cover_url.as_deref())])?;
                }
                if let Some(archive) = &options.archive_name {
                    db.execute(
                        "UPDATE books SET type=type | 512,readConfig=json_set(coalesce(nullif(readConfig,''),'{}'),'$.archiveName',?) WHERE bookUrl=?",
                        (archive, &url),
                    )?;
                }
                if let Some(charset) = dir.charset {
                    db.execute(
                        "UPDATE books SET charset=?,tocUrl=?,wordCount=? WHERE bookUrl=?",
                        (charset, dir.toc_rule.unwrap_or_default(), dir.words, &url),
                    )?;
                }
                store.insert_entries(&url, &dir.chapters, false, None)?;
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

    fn insert_entries(
        &self,
        url: &str,
        entries: &[Entry],
        rebuilt: bool,
        keys: Option<&[String]>,
    ) -> Result<()> {
        let mut insert = self.db.prepare_cached(
            "INSERT INTO chapters(bookUrl,[index],url,title,isVolume,baseUrl,isVip,isPay,resourceUrl,start,end,wordCount)
             VALUES(?1,?2,?3,?4,?5,'',0,0,?6,?7,?8,?9)")?;
        for (index, entry) in entries.iter().enumerate() {
            let key = match (keys, rebuilt, entry.bytes) {
                (Some(keys), _, _) => keys[index].clone(),
                (_, true, Some((start, end))) => {
                    format!("{url}#{index}:{start}-{end}:{}", entry.href)
                }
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

    // Structured books have no stable byte ranges. Only carry chapter keys to
    // an unambiguous match, since local edits and title options use those keys.
    fn refresh_local(
        &self,
        url: &str,
        key: &str,
        rule: &str,
        pages: Option<usize>,
    ) -> Result<usize> {
        let db = &self.db;
        let (name, author, filename, saved, pos, title, charset, split) = db.query_row(
            "SELECT name,author,originName,durChapterIndex,durChapterPos,durChapterTitle,charset,
             CASE WHEN json_valid(readConfig) THEN coalesce(json_extract(readConfig,'$.splitLongChapter'),1) ELSE 1 END
             FROM books WHERE bookUrl=? AND origin='loc_book' AND coalesce(tocUrl,'')=?",
            (url, rule),
            |r| Ok((r.get::<_,String>(0)?, r.get::<_,String>(1)?, r.get::<_,String>(2)?,
                r.get::<_,usize>(3)?, r.get::<_,usize>(4)?, r.get::<_,Option<String>>(5)?,
                r.get::<_,Option<String>>(6)?, r.get::<_,bool>(7)?)),
        )?;
        let mut old = Vec::new();
        let mut used = HashSet::new();
        {
            let mut stmt = db.prepare(&self.catalog.queries["BookChapter.getChapterList"])?;
            let mut rows = stmt.query([url])?;
            while let Some(row) = rows.next()? {
                let id = row.get::<_, String>("url")?;
                if row.get::<_, usize>("index")? != old.len()
                    || id.is_empty()
                    || !used.insert(id.clone())
                {
                    return Err("原目录序号或章节地址无效，已保留原目录".into());
                }
                old.push((
                    id,
                    Entry {
                        title: row.get("title")?,
                        href: row
                            .get::<_, Option<String>>("resourceUrl")?
                            .unwrap_or_default(),
                        volume: row.get("isVolume")?,
                        ..Entry::default()
                    },
                ));
            }
        }
        if (old.is_empty() && !key.is_empty()) || (!old.is_empty() && !used.contains(key)) {
            return Err("目录已变更，请重新打开书籍".into());
        }
        if self.has_chapter_edits(url)? {
            return Err("本书有已编辑的章名或正文，已保留原目录".into());
        }
        let path = Path::new(url);
        let mut decoded = None;
        let mut dir = match extension(path).as_str() {
            // A replaced file no longer shares byte ranges with the old catalog.
            kind @ ("txt" | "md") => {
                if rule.len() > 8192 {
                    return Err("请选择有效的目录规则".into());
                }
                let patterns = if rule.is_empty() {
                    self.toc_patterns()?
                } else {
                    vec![rule.to_owned()]
                };
                // Older Markdown imports replaced the source with UTF-8 but kept the old label.
                let raw = kind == "txt" || old.iter().any(|(_, c)| c.href.starts_with("charset:"));
                let (dir, copy) = Directory::stage_text(
                    path,
                    &patterns,
                    charset.as_deref().filter(|s| raw && !s.is_empty()),
                    !rule.is_empty(),
                    split,
                )?;
                decoded = copy;
                dir
            }
            _ => Directory::read(path, &filename, &[], pages, &ImportOptions::default())?,
        };
        let chapters = &mut dir.chapters;
        if chapters.is_empty()
            || chapters
                .iter()
                .any(|c| c.bytes.is_some_and(|(a, b)| b - a > 64 << 20))
        {
            return Err("目录为空或章节过长，已保留原目录".into());
        }
        if self.reversed_toc(url)? {
            chapters.reverse();
        }
        if dir.words.is_none()
            && old.len() == chapters.len()
            && old
                .iter()
                .zip(chapters.iter())
                .all(|((_, a), b)| a.identity() == b.identity())
        {
            return Ok(chapters.len());
        }

        let mut keys = vec![String::new(); chapters.len()];
        let mut moved = Vec::with_capacity(old.len());
        let mut titles = HashMap::new();
        if old.is_empty() {
            for (index, chapter) in chapters.iter().enumerate() {
                titles
                    .entry(chapter.title.as_str())
                    .and_modify(|v| *v = None)
                    .or_insert(Some(index));
            }
        } else {
            let mut target = HashMap::new();
            for (index, chapter) in chapters.iter().enumerate() {
                target
                    .entry(chapter.identity())
                    .and_modify(|v| *v = None)
                    .or_insert(Some(index));
            }
            for (id, chapter) in &old {
                let index = target
                    .remove(&chapter.identity())
                    .flatten()
                    .ok_or("章节缺失或重复，已保留原目录")?;
                keys[index].clone_from(id);
                moved.push(index);
            }
        }
        let mut next = 0;
        for id in keys.iter_mut().filter(|id| id.is_empty()) {
            loop {
                *id = format!("{url}#refresh:{next}");
                next += 1;
                if !used.contains(id) {
                    break;
                }
            }
        }
        let locate = |index: usize, title: Option<&str>| -> Result<usize> {
            let dest = if old.is_empty() {
                title.and_then(|t| titles.get(t)).copied().flatten()
            } else {
                moved.get(index).copied()
            };
            dest.ok_or_else(|| "无法确定书签或阅读进度对应的章节，已保留原目录".into())
        };
        let current = if old.is_empty()
            && saved == 0
            && pos == 0
            && title.as_deref().is_none_or(str::is_empty)
        {
            0
        } else {
            locate(saved, title.as_deref())?
        };
        let mut max_pos = HashMap::from([(current, pos)]);
        let mut marks = db.prepare("SELECT time,chapterIndex,chapterName,chapterPos FROM bookmarks WHERE bookName=? AND bookAuthor=?")?;
        let records = marks
            .query_map((&name, &author), |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, usize>(3)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for (time, index, title, offset) in records {
            let dest = locate(index, Some(&title))?;
            max_pos
                .entry(dest)
                .and_modify(|v| *v = (*v).max(offset))
                .or_insert(offset);
            db.execute(
                "UPDATE bookmarks SET chapterIndex=?,chapterName=? WHERE time=?",
                params![dest, chapters[dest].title, time],
            )?;
        }
        db.execute("DELETE FROM chapters WHERE bookUrl=?", [url])?;
        self.insert_entries(url, chapters, true, Some(&keys))?;
        db.execute(
            "UPDATE books SET totalChapterNum=?,durChapterIndex=?,durChapterTitle=?,latestChapterTitle=?,
             charset=coalesce(?,charset),tocUrl=coalesce(?,tocUrl),wordCount=coalesce(?,wordCount) WHERE bookUrl=?",
            params![chapters.len(), current, chapters[current].title, chapters.last().map(|c| &c.title),
                dir.charset,dir.toc_rule,dir.words,url],
        )?;
        // chapter_file needs the new physical order. A failed check rolls the
        // entire transaction back, including bookmark and book updates.
        for (index, offset) in max_pos {
            if offset > 0 && chapters[index].bytes.is_some() {
                let source = decoded.as_ref().map_or(path, |file| file.path());
                chapters[index].check_text_offset(source, offset as u64)?;
            } else if offset > 0 {
                let read =
                    self.chapter_file(url.to_owned(), index.try_into()?, &keys[index], true)?;
                if offset > read()?.0.encode_utf16().count() {
                    return Err("书签或进度超出新章节，已保留原目录".into());
                }
            }
        }
        if let Some(copy) = decoded {
            // Never replace a still-readable decoded copy on a failed remap.
            copy.persist(text_path(path, &chapters[0].href)?)?;
        }
        Ok(chapters.len())
    }

    pub(super) fn reindex_text(&self, input: &[u8], action: &str) -> Result<usize> {
        #[derive(serde::Deserialize)]
        struct Request(String, String, String, #[serde(default)] Option<usize>);
        let mut pages = None;
        let change_charset = action == "changeCharset";
        let (url, key, value): (String, String, String) = if action == "splitLongChapter" {
            let (url, key, split): (String, String, bool) = serde_json::from_slice(input)?;
            let rule = self.db.query_row(
                "UPDATE books SET readConfig=json_patch(coalesce(readConfig,'{}'),
                 json_object('splitLongChapter',json(?))) WHERE bookUrl=? AND origin='loc_book'
                 RETURNING coalesce(tocUrl,'')",
                params![split.to_string(), url],
                |r| r.get(0),
            )?;
            (url, key, rule)
        } else if action == "refreshText" || change_charset {
            let Request(url, key, rule, count) = serde_json::from_slice(input)?;
            pages = count;
            (url, key, rule)
        } else {
            serde_json::from_slice(input)?
        };
        self.managed(&url)?;
        let path = Path::new(&url);
        let format = extension(path);
        if path.is_symlink() || path.parent().is_some_and(Path::is_symlink) {
            return Err("文件不在本地书库中".into());
        }
        if change_charset {
            if value.len() > 64
                || value.contains(char::is_control)
                || (value != "Unicode"
                    && Encoding::for_label_no_replacement(value.as_bytes()).is_none())
            {
                return Err("未知文本编码".into());
            }
            // Android reloads the directory, but only plain text uses the book's charset.
            if !matches!(format.as_str(), "txt" | "md") {
                let rule: String = self.db.query_row(
                    "UPDATE books SET charset=? WHERE bookUrl=? AND origin='loc_book'
                     RETURNING coalesce(tocUrl,'')",
                    (&value, &url),
                    |row| row.get(0),
                )?;
                return self.refresh_local(&url, &key, &rule, pages);
            }
        }
        if action == "refreshText" {
            let modified: i64 = path
                .metadata()?
                .modified()?
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis()
                .try_into()?;
            let latest: i64 = self.db.query_row(
                "SELECT latestChapterTime FROM books WHERE bookUrl=? AND origin='loc_book'",
                [&url],
                |r| r.get(0),
            )?;
            let now: i64 = SystemTime::now()
                .duration_since(UNIX_EPOCH)?
                .as_millis()
                .try_into()?;
            self.db.execute(
                "UPDATE books SET latestChapterTime=? WHERE bookUrl=?",
                (now.max(modified), &url),
            )?;
            match format.as_str() {
                "txt" | "md" if !key.is_empty() && modified <= latest => (),
                "txt" | "md" | "epub" | "umd" | "mobi" | "azw" | "azw3" | "pdf" => {
                    return self.refresh_local(&url, &key, &value, pages);
                }
                _ => return Err("此格式不支持刷新目录".into()),
            }
        }
        if (format != "txt" && action != "refreshText" && !change_charset)
            || (value.is_empty() && !matches!(action, "splitLongChapter" | "refreshText"))
            || value.len() > 8192
        {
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
        if self.has_chapter_edits(&url)? {
            return Err("本书有已编辑的章名或正文，已保留原目录".into());
        }
        let mut stmt = db.prepare(&self.catalog.queries["BookChapter.getChapterList"])?;
        let mut rows = stmt.query([&url])?;
        let mut offsets = vec![0];
        let mut current = false;
        let mut href = String::new();
        let mut previous = Vec::new();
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
            let end = row.get("end")?;
            if action == "refreshText" {
                previous.push((
                    row.get::<_, String>("title")?,
                    end,
                    row.get::<_, bool>("isVolume")?,
                    row.get::<_, Option<String>>("wordCount")?,
                ));
            }
            offsets.push(end);
        }
        if !current {
            return Err("目录已变更，请重新打开书籍".into());
        }
        let rule: String = if change_charset || action == "refreshText" {
            let saved: String = db.query_row(
                "SELECT coalesce(tocUrl,'') FROM books WHERE bookUrl=?",
                [&url],
                |r| r.get(0),
            )?;
            if !change_charset && saved != value {
                return Err("目录规则已变更，请刷新后重试".into());
            }
            saved
        } else {
            value.clone()
        };
        let patterns = if rule.is_empty() {
            self.toc_patterns()?
        } else {
            vec![rule.clone()]
        };
        let dir = if change_charset {
            Directory::decode_text(path, &patterns, Some(&value), !rule.is_empty(), split)?
        } else {
            let mut dir = Directory::text_chapters(
                File::open(text_path(path, &href)?)?,
                &patterns,
                &mut offsets,
                !rule.is_empty(),
                split,
                match href.strip_prefix("charset:") {
                    Some(label) => OriginalText::open(
                        path,
                        Encoding::for_label(label.as_bytes()).ok_or("未知文本编码")?,
                        label == "GB2312",
                    )?,
                    None => None,
                },
            )?;
            for chapter in &mut dir.chapters {
                chapter.href.clone_from(&href);
            }
            dir
        };
        let pattern = dir.toc_rule.unwrap_or(rule);
        let chapters = dir.chapters;
        // A Web refresh of an unchanged file must not invalidate the reader's chapter keys.
        if action == "refreshText"
            && pattern == value
            && previous.len() == chapters.len()
            && previous
                .iter()
                .zip(&chapters)
                .all(|((title, end, volume, words), chapter)| {
                    *title == chapter.title
                        && Some(*end) == chapter.bytes.map(|v| v.1)
                        && *volume == chapter.volume
                        && *words == chapter.words
                })
        {
            if reversed {
                self.reverse_entries(&url)?;
            }
            return Ok(chapters.len());
        }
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
                    chapter.check_text_offset(&text_path(path, &chapter.href)?, pos)?;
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
        self.insert_entries(&url, &chapters, true, None)?;
        db.execute(
            "UPDATE books SET tocUrl=?,totalChapterNum=?,durChapterIndex=?,durChapterPos=?,
             durChapterTitle=?,latestChapterTitle=?,charset=coalesce(?,charset),wordCount=?,
             intro=coalesce(nullif(?,''),intro) WHERE bookUrl=?",
            params![
                pattern,
                chapters.len(),
                index,
                pos,
                chapters[index].title,
                chapters.last().map(|c| &c.title),
                dir.charset,
                dir.words,
                dir.description,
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
            let source = if matches!(extension(path).as_str(), "txt" | "md") {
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
fn epub_refresh_relinks_reversed_chapters_and_rolls_back_unmatched_entries() -> Result<()> {
    use zip::{ZipWriter, write::SimpleFileOptions};

    let root = tempfile::tempdir()?;
    let mut store = Store::open(
        root.path().join("funread.db").to_str().unwrap(),
        true,
        "zh_CN",
        str::cmp,
    )?;
    let path = root.path().join("books/one/book.epub");
    fs::create_dir_all(path.parent().unwrap())?;
    let url = path.to_str().unwrap();
    let write = |ids: &str| -> Result<()> {
        let mut zip = ZipWriter::new(File::create(&path)?);
        let mut page = |name: &str, text: &str| -> Result<()> {
            zip.start_file(name, SimpleFileOptions::default())?;
            zip.write_all(text.as_bytes())?;
            Ok(())
        };
        page(
            "META-INF/container.xml",
            r#"<container><rootfiles><rootfile full-path="OPS/book.opf"/></rootfiles></container>"#,
        )?;
        let mut nav = String::from("<nav><ol>");
        let mut manifest = String::from(r#"<item id="nav" href="nav.xhtml" properties="nav"/>"#);
        let mut spine = String::new();
        let mut files = HashSet::new();
        for id in ids.chars() {
            nav.push_str(&format!(r#"<li><a href="{id}.xhtml">{id}</a></li>"#));
            if files.insert(id) {
                manifest.push_str(&format!(r#"<item id="{id}" href="{id}.xhtml"/>"#));
                spine.push_str(&format!(r#"<itemref idref="{id}"/>"#));
                page(
                    &format!("OPS/{id}.xhtml"),
                    &format!("<html><body>😀{id}正文</body></html>"),
                )?;
            }
        }
        page(
            "OPS/book.opf",
            &format!("<package><manifest>{manifest}</manifest><spine>{spine}</spine></package>"),
        )?;
        page("OPS/nav.xhtml", &format!("{nav}</ol></nav>"))?;
        zip.finish()?;
        Ok(())
    };
    write("ab")?;
    Store::prepare_import(
        url.into(),
        "山水.epub".into(),
        100,
        &[],
        None,
        None,
        ImportOptions::default(),
    )?(&mut store)?;
    let key = format!("{url}#1");
    let refresh = |key: &str| serde_json::to_vec(&(url, key, ""));
    store.db.execute_batch(
        "UPDATE books SET name='自定书名',durChapterPos=3,readConfig='{\"reverseToc\":true}';
         INSERT INTO bookmarks SELECT 9,name,author,1,2,'b','b','笔记' FROM books;",
    )?;
    store.reverse_entries(url)?;
    let state = |store: &Store| -> Result<(String, usize, usize, usize, usize, String)> {
        Ok(store.db.query_row(
            "SELECT name,durChapterIndex,durChapterPos,chapterIndex,chapterPos,
             (SELECT group_concat(title,'') FROM (SELECT title FROM chapters ORDER BY [index]))
             FROM books,bookmarks",
            [],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                ))
            },
        )?)
    };
    store.application("refreshText", &refresh(&key)?)?;
    let charset = |label: &str| serde_json::to_vec(&(url, &key, label));
    let bytes = fs::read(&path)?;
    store.application("changeCharset", &charset("GBK")?)?;
    assert_eq!(fs::read(&path)?, bytes);
    assert!(
        store
            .application("changeCharset", &charset("invalid")?)
            .is_err()
    );
    assert_eq!(state(&store)?, ("自定书名".into(), 1, 3, 0, 2, "ba".into()));
    write("axby")?;
    for stale in ["", "stale"] {
        assert!(store.application("refreshText", &refresh(stale)?).is_err());
    }
    store.application("refreshText", &refresh(&key)?)?;
    assert!(store.reversed_toc(url)?);
    assert_eq!(
        state(&store)?,
        ("自定书名".into(), 3, 3, 1, 2, "ybxa".into())
    );
    assert!(
        store.chapter_file(url.into(), 1, &key, false)?()?
            .0
            .contains("😀b正文")
    );
    let original = state(&store)?;
    for invalid in ["axy", "axbyb"] {
        write(invalid)?;
        assert!(store.application("refreshText", &refresh(&key)?).is_err());
        assert_eq!(state(&store)?, original);
    }
    write("axbcy")?;
    store
        .db
        .execute("UPDATE bookmarks SET chapterPos=999", [])?;
    let invalid = state(&store)?;
    assert!(store.application("refreshText", &refresh(&key)?).is_err());
    assert_eq!(state(&store)?, invalid);
    store.db.execute("UPDATE bookmarks SET chapterPos=2", [])?;
    store.application("refreshText", &refresh(&key)?)?;
    assert_eq!(
        state(&store)?,
        ("自定书名".into(), 4, 3, 2, 2, "ycbxa".into())
    );
    store.application(
        "editChapter",
        &serde_json::to_vec(&(url, 2, &key, (), "手写正文", ("b", "手改标题")))?,
    )?;
    write("axbcyd")?;
    assert!(store.application("refreshText", &refresh(&key)?).is_err());
    assert!(
        store
            .application("changeCharset", &charset("UTF-8")?)
            .is_err()
    );
    assert!(
        store
            .db
            .prepare("SELECT 1 FROM books WHERE charset='GBK'")?
            .exists([])?
    );
    assert_eq!(
        store.chapter_file(url.into(), 2, &key, false)?()?.0,
        "手写正文"
    );
    assert_eq!(state(&store)?.5, "yc手改标题xa");
    Ok(())
}

#[test]
fn failed_refresh_of_replaced_text_keeps_decoded_copy_and_timestamp() -> Result<()> {
    let root = tempfile::tempdir()?;
    let mut store = Store::open(
        root.path().join("funread.db").to_str().unwrap(),
        true,
        "zh_CN",
        str::cmp,
    )?;
    let path = root.path().join("books/one/book.txt");
    fs::create_dir_all(path.parent().unwrap())?;
    let url = path.to_str().unwrap();
    fs::write(&path, "\u{feff}第一章 山\n一段😀\n第二章 水\n山水相逢")?;
    Store::prepare_import(
        url.into(),
        "山水.txt".into(),
        100,
        &[],
        None,
        None,
        ImportOptions::default(),
    )?(&mut store)?;
    let key = format!("{url}#1");
    let input = serde_json::to_vec(&(url, &key, ""))?;
    store.db.execute_batch(
        "UPDATE books SET durChapterIndex=1,durChapterTitle='第二章 水',durChapterPos=9;",
    )?;
    fs::write(&path, "\u{feff}第一章 山\n开头\n第二章 水\n短")?;
    assert!(
        store
            .application("refreshText", &input)
            .unwrap_err()
            .to_string()
            .contains("超出新章节")
    );
    assert_eq!(
        store
            .db
            .query_row("SELECT latestChapterTime FROM books", [], |r| r
                .get::<_, i64>(0))?,
        100
    );
    assert_eq!(
        store.chapter_file(url.into(), 1, &key, false)?()?.0,
        "第二章 水\n山水相逢"
    );
    fs::write(&path, "\u{feff}第一章 山\n开头\n第二章 水\n换了新的内容")?;
    store.application("refreshText", &input)?;
    assert_eq!(
        store.chapter_file(url.into(), 1, &key, false)?()?.0,
        "第二章 水\n换了新的内容"
    );
    Ok(())
}

#[test]
fn empty_local_directory_recovers_unique_titles_without_rewriting_markdown() -> Result<()> {
    for ext in ["txt", "md"] {
        let root = tempfile::tempdir()?;
        let mut store = Store::open(
            root.path().join("funread.db").to_str().unwrap(),
            true,
            "zh_CN",
            str::cmp,
        )?;
        let path = root.path().join(format!("books/one/book.{ext}"));
        fs::create_dir_all(path.parent().unwrap())?;
        let url = path.to_str().unwrap();
        let text = "第一章 山\n😀正文\n第二章 水\n终点";
        fs::write(&path, text)?;
        Store::prepare_import(
            url.into(),
            format!("山水.{ext}"),
            100,
            &[],
            None,
            None,
            ImportOptions::default(),
        )?(&mut store)?;
        let empty = serde_json::to_vec(&(url, "", ""))?;
        let old = serde_json::to_vec(&(url, format!("{url}#0"), ""))?;
        store.application("refreshText", &old)?;
        assert!(store.application("refreshText", &empty).is_err());
        store.db.execute_batch(
            "UPDATE books SET durChapterIndex=1,durChapterPos=3,durChapterTitle='第二章 水',readConfig='{\"reverseToc\":true}';
             INSERT INTO bookmarks SELECT 9,name,author,0,6,'第一章 山','正文','笔记' FROM books;
             DELETE FROM chapters;",
        )?;
        assert!(store.application("refreshText", &old).is_err());
        fs::write(&path, format!("{text}\n第二章 水\n重名"))?;
        assert!(store.application("refreshText", &empty).is_err());
        assert_eq!(
            store
                .db
                .query_row("SELECT count(*) FROM chapters", [], |r| r
                    .get::<_, usize>(0))?,
            0
        );
        fs::write(&path, text)?;
        store.application("refreshText", &empty)?;
        let progress: (usize, usize, usize, usize) = store.db.query_row(
            "SELECT durChapterIndex,durChapterPos,chapterIndex,chapterPos FROM books,bookmarks",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )?;
        assert_eq!(progress, (0, 3, 1, 6));
        assert_eq!(fs::read_to_string(&path)?, text);
    }
    Ok(())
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
    let commit = Store::prepare_import(
        url.into(),
        "山水.txt".into(),
        100,
        &[],
        None,
        None,
        ImportOptions::default(),
    )?;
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
fn gb2312_import_preserves_its_own_punctuation_and_rejects_extensions() -> Result<()> {
    let root = tempfile::tempdir()?;
    let path = root.path().join("book.txt");
    let mut bytes = vec![b'a'; 32 * 1024 - 1];
    bytes.extend([0xa1, 0xa4, 0xa1, 0xaa, 0xd6, 0xd0]);
    fs::write(&path, &bytes)?;
    let read = |label| Directory::decode_text(&path, &[], Some(label), false, true);
    let dir = read("GB2312")?;
    let strict = text_path(&path, &dir.chapters[0].href)?;
    let expected = format!("{}・―中", "a".repeat(32 * 1024 - 1));
    assert_eq!(fs::read_to_string(&strict)?, expected);
    assert_eq!(
        dir.chapters.last().unwrap().bytes.unwrap().1,
        expected.len() as u64
    );
    let gbk = read("GBK")?;
    let copy = text_path(&path, &gbk.chapters[0].href)?;
    assert_ne!(copy, strict);
    assert!(fs::read_to_string(copy)?.ends_with("·—中"));
    assert_eq!(fs::read(&path)?, bytes);
    for invalid in [vec![0x81, 0x40], vec![0xd6], vec![0xa1, 0x0a], vec![0x80]] {
        fs::write(&path, invalid)?;
        assert!(read("GB2312").is_err());
    }
    assert_eq!(fs::read_to_string(strict)?, expected);
    fs::write(&path, "\u{feff}正文")?;
    assert!(read("UTF-16").is_err());
    Ok(())
}

#[test]
fn charset_change_preserves_raw_bytes_and_rollback_keeps_readable_chapters() -> Result<()> {
    check_text_charset("txt")?;
    check_text_charset("md")
}

#[cfg(test)]
fn check_text_charset(ext: &str) -> Result<()> {
    let root = tempfile::tempdir()?;
    let db = root.path().join("funread.db");
    let mut store = Store::open(db.to_str().unwrap(), true, "zh_CN", str::cmp)?;
    let dir = root.path().join("books/document");
    fs::create_dir_all(&dir)?;
    let path = dir.join(format!("book.{ext}"));
    let url = path.to_str().unwrap();
    let text = "第一章 雨\n清晨的小路。\n第二章 风\n回家。";
    let bytes = encoding_rs::GBK.encode(text).0;
    fs::write(&path, &bytes)?;
    Store::prepare_import(
        url.into(),
        format!("雨.{ext}"),
        1,
        &[],
        None,
        None,
        ImportOptions::default(),
    )?(&mut store)?;
    let args = serde_json::to_vec(&(url, format!("{url}#0"), "GBK"))?;
    assert_eq!(fs::read(&path)?, bytes.as_ref());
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
    Store::prepare_import(
        url.into(),
        "山水.txt".into(),
        100,
        &[],
        None,
        None,
        ImportOptions::default(),
    )?(&mut store)?;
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
    let key: String = store
        .db
        .query_row("SELECT url FROM chapters WHERE [index]=0", [], |r| r.get(0))?;
    let refresh = |rule: &str| serde_json::to_vec(&(url, &key, rule));
    assert!(
        store
            .application("refreshText", &args("^第一章|^尾声")?)
            .is_err()
    );
    assert!(
        store
            .application("refreshText", &refresh("^第二章")?)
            .is_err()
    );
    store.application("refreshText", &refresh("^第一章|^尾声")?)?;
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
    let original = if reversed { "尾声" } else { "第一章 山" };
    let rename =
        |before: &str, after: &str| serde_json::to_vec(&(url, 0, &key, (), (), (before, after)));
    store.application("editChapter", &rename(original, "手改标题")?)?;
    assert!(
        store
            .application("refreshText", &refresh("^第一章|^尾声")?)
            .is_err()
    );
    assert_eq!(store.reversed_toc(url)?, reversed);
    store.application("editChapter", &rename("手改标题", original)?)?;
    store.application("refreshText", &refresh("^第一章|^尾声")?)?;
    assert!(!store.has_chapter_edits(url)?);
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
            ImportOptions::default(),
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
    Store::prepare_import(
        url.into(),
        "长篇.txt".into(),
        100,
        &[],
        None,
        None,
        ImportOptions::default(),
    )?(&mut store)?;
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

#[test]
fn gbk_reindex_uses_original_threshold_and_preserves_progress_and_bookmarks() -> Result<()> {
    let root = tempfile::tempdir()?;
    let db = root.path().join("funread.db");
    let mut store = Store::open(db.to_str().unwrap(), true, "zh_CN", str::cmp)?;
    let dir = root.path().join("books/local");
    fs::create_dir_all(&dir)?;
    let path = dir.join("book.txt");
    let url = path.to_str().unwrap();
    let first = format!("第一章\n{}\n", "春天的山".repeat(12_799));
    assert_eq!(encoding_rs::GBK.encode(&first).0.len(), 102_400);
    assert!(first.len() > 102_400);
    let text = format!("{first}第二章 水\n{}第三章 雪\n完", "甲乙\n".repeat(22_000));
    let bytes = encoding_rs::GBK.encode(&text).0;
    fs::write(&path, &bytes)?;
    Store::prepare_import(
        url.into(),
        "长篇.txt".into(),
        1,
        &["^第".into()],
        None,
        None,
        ImportOptions::default(),
    )?(&mut store)?;
    let key = |store: &Store| -> Result<String> {
        Ok(store
            .db
            .query_row("SELECT url FROM chapters WHERE [index]=0", [], |r| r.get(0))?)
    };
    let check = |store: &Store| -> Result<()> {
        let first_key = key(store)?;
        assert_eq!(
            store.chapter_file(url.into(), 0, &first_key, false)?()?.0,
            first
        );
        let (title, words, part): (String, String, String) = store.db.query_row(
            "SELECT title,wordCount,url FROM chapters WHERE [index]=2",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?;
        assert_eq!(title, "第二章 水(1)");
        assert_eq!(words, "6144字");
        let body = store.chapter_file(url.into(), 2, &part, false)?()?.0;
        assert_eq!(body, format!("\n{}甲乙", "甲乙\n".repeat(2047)));
        Ok(())
    };
    check(&store)?;
    store.db.execute_batch(
        "UPDATE books SET durChapterIndex=3,durChapterPos=17;
         INSERT INTO bookmarks SELECT 9,name,author,3,18,'第二章 水(2)','乙','笔记' FROM books;",
    )?;
    for (action, value) in [
        ("reindexText", serde_json::json!("^第")),
        ("splitLongChapter", serde_json::json!(false)),
        ("changeCharset", serde_json::json!("GBK")),
        ("splitLongChapter", serde_json::json!(true)),
    ] {
        store.application(action, &serde_json::to_vec(&(url, key(&store)?, &value))?)?;
        let saved: (usize, usize, usize, usize) = store.db.query_row(
            "SELECT durChapterIndex,durChapterPos,chapterIndex,chapterPos FROM books,bookmarks",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )?;
        if action == "reindexText" || value == true {
            check(&store)?;
            assert_eq!(saved, (3, 17, 3, 18));
        } else {
            assert_eq!(saved, (1, 6144 + 5 + 17, 1, 6144 + 5 + 18));
        }
    }
    let bad = serde_json::to_vec(&(url, key(&store)?, "UTF-8"))?;
    assert!(store.application("changeCharset", &bad).is_err());
    check(&store)?;
    assert_eq!(fs::read(&path)?, bytes.as_ref());
    Ok(())
}

#[test]
fn utf16_long_chapters_split_inside_shorter_utf8_copy_without_losing_surrogates() -> Result<()> {
    let root = tempfile::tempdir()?;
    let path = root.path().join("book.txt");
    let text = format!("Chapter 1\n{}", "a😀b\n".repeat(11_000));
    assert!(text.len() < 102_400);
    for le in [true, false] {
        let bytes: Vec<u8> = std::iter::once(0xfeff)
            .chain(text.encode_utf16())
            .flat_map(|unit| {
                if le {
                    unit.to_le_bytes()
                } else {
                    unit.to_be_bytes()
                }
            })
            .collect();
        fs::write(&path, bytes)?;
        let dir = Directory::decode_text(&path, &["^Chapter".into()], Some("UTF-16"), true, true)?;
        let chapters = &dir.chapters;
        assert_eq!(chapters[0].title, "Chapter 1");
        assert_eq!(chapters[1].title, "Chapter 1(1)");
        assert_eq!(chapters[1].words.as_deref(), Some("5120字"));
        let mut cursor = 0;
        let mut units = 0;
        for entry in chapters {
            let (start, end) = entry.bytes.unwrap();
            assert_eq!(start, cursor);
            assert_eq!(entry.units, units);
            units += text[start as usize..end as usize].encode_utf16().count() as u64;
            cursor = end;
        }
        assert_eq!(cursor, text.len() as u64);
    }
    Ok(())
}

#[test]
fn gb18030_plain_chapters_keep_the_block_number_and_unbroken_scalars() -> Result<()> {
    let root = tempfile::tempdir()?;
    let path = root.path().join("book.txt");
    let text = format!("a{}", "😀".repeat(130_000));
    fs::write(&path, encoding_rs::GB18030.encode(&text).0)?;
    let dir = Directory::decode_text(&path, &[], Some("GB18030"), false, true)?;
    assert_eq!(dir.chapters.len(), 2);
    let offset = dir.chapters[0].bytes.unwrap().1;
    assert_eq!(dir.chapters[0].title, "第1章(1)");
    assert_eq!(dir.chapters[1].title, "第2章(1)");
    assert!(text.is_char_boundary(offset as usize));
    assert_eq!(dir.chapters[1].bytes, Some((offset, text.len() as u64)));
    assert_eq!(dir.chapters[1].words.as_deref(), Some("4002字"));
    Ok(())
}

#[test]
fn automatic_rule_uses_original_byte_window_and_skips_invalid_rules() -> Result<()> {
    let root = tempfile::tempdir()?;
    let path = root.path().join("book.txt");
    let text = format!("{}\nChapter 1\n正文", "雪".repeat(180_000));
    let rules = ["[".to_owned(), "^Chapter .+$".to_owned()];
    fs::write(&path, encoding_rs::GBK.encode(&text).0)?;
    let gbk = Directory::decode_text(&path, &rules, Some("GBK"), false, false)?;
    assert_eq!(gbk.toc_rule.as_ref(), rules.get(1));
    assert_eq!(gbk.chapters[1].title, "Chapter 1");
    assert_eq!(gbk.chapters[1].bytes.unwrap().0, 540_001);
    assert!(Directory::decode_text(&path, &rules[..1], Some("GBK"), true, true).is_err());
    let text = format!("{}\nChapter 1\n正文", "x".repeat(260_000));
    let bytes: Vec<u8> = text.encode_utf16().flat_map(u16::to_le_bytes).collect();
    fs::write(&path, bytes)?;
    let utf16 = Directory::decode_text(&path, &rules, Some("UTF-16LE"), false, false)?;
    assert!(utf16.toc_rule.is_none());
    assert!(
        utf16
            .chapters
            .iter()
            .all(|entry| entry.title != "Chapter 1")
    );
    Ok(())
}

#[test]
fn automatic_txt_rule_accepts_one_match_and_marks_only_empty_nonfinal_volumes() -> Result<()> {
    let root = tempfile::tempdir()?;
    let path = root.path().join("book.txt");
    let intro = format!("{}😀\n", "春".repeat(499));
    let one = format!("{intro}【开卷】\n字");
    fs::write(&path, &one)?;
    let rule = r"^【.*】$".to_owned();
    let dir = Directory::text(&path, std::slice::from_ref(&rule))?;
    assert_eq!(dir.description, "春".repeat(499));
    assert_eq!(dir.toc_rule.as_ref(), Some(&rule));
    assert_eq!(dir.words, Some(format!("{}字", one.encode_utf16().count())));
    assert_eq!(dir.chapters[0].title, "前言");
    assert_eq!(dir.chapters[1].title, "【开卷】");
    let text = "\n第一卷\n　 \n第一章\n正文\n第二章";
    fs::write(&path, text)?;
    let dir = Directory::text(&path, &["^第".into()])?;
    let volumes: Vec<_> = dir.chapters.iter().map(|entry| entry.volume).collect();
    assert_eq!(volumes, [true, false, false]);
    assert_eq!(dir.chapters[0].bytes.unwrap().0, 0);
    Ok(())
}

#[test]
fn split_long_chapter_without_saved_rule_preserves_text_and_rolls_back_stale_changes() -> Result<()>
{
    for headings in [true, false] {
        let root = tempfile::tempdir()?;
        let file = root.path().join("funread.db");
        let mut store = Store::open(file.to_str().unwrap(), true, "zh_CN", str::cmp)?;
        let dir = root.path().join("books/local");
        fs::create_dir_all(&dir)?;
        let path = dir.join("book.txt");
        let url = path.to_str().unwrap();
        let title = if headings { "第一章\n" } else { "" };
        let text = format!("{title}{}", "山😀水\n".repeat(11_000));
        fs::write(&path, &text)?;
        Store::prepare_import(
            url.into(),
            "书.txt".into(),
            1,
            &[],
            None,
            None,
            ImportOptions::default(),
        )?(&mut store)?;
        let initial: (String, String, usize) = store.db.query_row(
            "SELECT tocUrl,wordCount,totalChapterNum FROM books",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?;
        assert_eq!(initial.0, "");
        assert_eq!(initial.1, "5.5万字");
        assert!(initial.2 > 1);
        store.db.execute_batch(
            "UPDATE books SET durChapterIndex=1,durChapterPos=7;
             INSERT INTO bookmarks SELECT 11,name,author,1,8,'小节','山','笔记' FROM books;",
        )?;
        for split in [false, true] {
            let key: String =
                store
                    .db
                    .query_row("SELECT url FROM chapters WHERE [index]=0", [], |row| {
                        row.get(0)
                    })?;
            store.application("splitLongChapter", &serde_json::to_vec(&(url, key, split))?)?;
            let stale = serde_json::to_vec(&(url, "已失效", !split))?;
            assert!(store.application("splitLongChapter", &stale).is_err());
            let saved: (bool, usize, usize, usize, usize, usize) = store.db.query_row(
                "SELECT json_extract(readConfig,'$.splitLongChapter'),totalChapterNum,
                 durChapterIndex,durChapterPos,chapterIndex,chapterPos FROM books,bookmarks",
                [],
                |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                    ))
                },
            )?;
            if !split && headings {
                assert_eq!(saved, (false, 1, 0, 10, 0, 11));
            } else {
                assert_eq!(saved, (split, initial.2, 1, 7, 1, 8));
            }
        }
        assert_eq!(fs::read_to_string(path)?, text);
    }
    Ok(())
}

#[test]
fn local_import_uses_android_filename_patterns_and_embedded_metadata_first() {
    for (stem, title, author) in [
        ("《雪山》作者：甲 著", "雪山", "甲"),
        ("甲《雪山》", "雪山", "甲"),
        ("雪山 作者：甲 著", "雪山", "甲"),
        ("雪山 by 甲", "雪山", "甲"),
        ("雪山 甲 著", "雪山", "甲"),
        ("人间.一页", "人间.一页", ""),
    ] {
        let mut directory = Directory::default();
        directory.title_from_name(&format!("{stem}.txt"), None);
        assert_eq!(directory.title, title);
        assert_eq!(directory.author, author);
    }
    let mut directory = Directory {
        title: "内嵌标题".into(),
        ..Directory::default()
    };
    directory.title_from_name(
        "《旧标题》作者：甲.epub",
        Some(&["脚本标题".into(), "乙".into()]),
    );
    assert_eq!(directory.title, "内嵌标题");
    assert_eq!(directory.author, "乙");
}

#[test]
fn import_options_apply_charset_and_group_snapshot_atomically() -> Result<()> {
    let root = tempfile::tempdir()?;
    let path = root.path().join("books/local/book.txt");
    fs::create_dir_all(path.parent().unwrap())?;
    let mut store = Store::open(
        root.path().join("funread.db").to_str().unwrap(),
        true,
        "zh_CN",
        str::cmp,
    )?;
    store.db.execute_batch(
        "INSERT INTO book_groups(groupId,groupName,[order]) VALUES
      (1,'古籍',1),(-9223372036854775808,'收藏',2);",
    )?;
    let raw = encoding_rs::GBK.encode("初春\n山间小路").0;
    fs::write(&path, raw)?;
    let prepare = |charset: &str| {
        let settings: ImportOptions = serde_json::from_value(serde_json::json!({
            "credits":["山中","乙"], "charset": charset, "groups":{"1":"古籍","-9223372036854775808":"收藏"}
        }))?;
        Store::prepare_import(
            path.to_str().unwrap().into(),
            "乙-山中.txt".into(),
            1,
            &[],
            None,
            None,
            settings,
        )
    };
    assert!(prepare("UTF-8").is_err());
    let commit = prepare("GBK")?;
    store.db.execute(
        "UPDATE book_groups SET groupName='其他' WHERE groupId=1",
        [],
    )?;
    assert!(commit(&mut store).is_err());
    assert!(!store.db.prepare("SELECT 1 FROM books")?.exists([])?);
    store.db.execute(
        "UPDATE book_groups SET groupName='古籍' WHERE groupId=1",
        [],
    )?;
    prepare("GBK")?(&mut store)?;
    assert!(store.db.prepare("SELECT 1 FROM books WHERE name='山中' AND author='乙' AND originName='乙-山中.txt' AND charset='GBK' AND [group]=?")?.exists([i64::MIN | 1])?);
    Ok(())
}
#[test]
fn web_file_import_checks_source_before_merging_display_fields() -> Result<()> {
    let root = tempfile::tempdir()?;
    let mut store = Store::open(
        root.path().join("funread.db").to_str().unwrap(),
        true,
        "zh_CN",
        str::cmp,
    )?;
    let setup = serde_json::json!([false, false, 11, [{
        "bookSourceUrl":"s", "bookSourceName":"下载", "bookSourceType":3,
    }]]);
    store.application("importSources", &serde_json::to_vec(&setup)?)?;
    let prepare = |file: &str, revision: i64| {
        let path = root.path().join("books").join(file).join("book.txt");
        fs::create_dir_all(path.parent().unwrap())?;
        fs::write(&path, "春天的故事")?;
        let options = serde_json::from_value(serde_json::json!({
            "webFile":{"origin":"s","revision":revision,"sourceVariable":"变量",
            "name":"雪山","author":"","intro":"网络简介","coverUrl":"https://site/cover.png",
            "customCoverUrl":"use_default_cover"}
        }))?;
        Store::prepare_import(
            path.to_str().unwrap().into(),
            "原名 作者：甲.txt".into(),
            15,
            &[],
            None,
            None,
            options,
        )
    };
    assert!(prepare("a", 11)?(&mut store).is_err());
    store.application("saveVariable", &serde_json::to_vec(&("s", "", "变量"))?)?;
    assert!(prepare("b", 10)?(&mut store).is_err());
    let commit = prepare("c", 11)?;
    store.db.execute("UPDATE book_sources SET enabled=0", [])?;
    assert!(commit(&mut store).is_err());
    assert!(!store.db.prepare("SELECT 1 FROM books")?.exists([])?);
    store.db.execute("UPDATE book_sources SET enabled=1", [])?;
    prepare("d", 11)?(&mut store)?;
    assert!(prepare("e", 11)?(&mut store).is_err());
    assert!(
        store
            .db
            .prepare(
                "SELECT 1 FROM books WHERE name='雪山' AND author='甲' AND intro='网络简介'
         AND coverUrl='https://site/cover.png' AND customCoverUrl='use_default_cover'
         AND type=264 AND origin='loc_book' AND canUpdate=0 AND variable IS NULL"
            )?
            .exists([])?
    );
    assert_eq!(
        store
            .db
            .query_row("SELECT count(*) FROM chapters", [], |r| r.get::<_, i32>(0))?,
        1
    );
    Ok(())
}

#[test]
fn web_file_import_rechecks_the_discovery_switch_on_commit() -> Result<()> {
    let root = tempfile::tempdir()?;
    let mut store = Store::open(
        root.path().join("funread.db").to_str().unwrap(),
        true,
        "zh_CN",
        str::cmp,
    )?;
    let setup = serde_json::json!([false, false, 11, [{
        "bookSourceUrl":"s", "bookSourceName":"发现", "bookSourceType":3,
        "enabled":false, "enabledExplore":true, "exploreUrl":"/explore"
    }]]);
    store.application("importSources", &serde_json::to_vec(&setup)?)?;
    let path = root.path().join("books/discovery/book.txt");
    fs::create_dir_all(path.parent().unwrap())?;
    fs::write(&path, "泉水叮咚")?;
    let prepare = |explore: bool| {
        let options = serde_json::from_value(serde_json::json!({
            "webFile":{"origin":"s","revision":11,"sourceVariable":"","fromExplore":explore,
            "name":"山泉","author":"乙"}
        }))?;
        Store::prepare_import(
            path.to_str().unwrap().into(),
            "山泉.txt".into(),
            15,
            &[],
            None,
            None,
            options,
        )
    };
    assert!(prepare(false)?(&mut store).is_err());
    let stale = prepare(true)?;
    store
        .db
        .execute("UPDATE book_sources SET enabled=1,enabledExplore=0", [])?;
    assert!(stale(&mut store).is_err());
    store.db.execute(
        "UPDATE book_sources SET enabled=0,enabledExplore=1,exploreUrl=' '",
        [],
    )?;
    assert!(prepare(true)?(&mut store).is_err());
    assert!(!store.db.prepare("SELECT 1 FROM books")?.exists([])?);
    store
        .db
        .execute("UPDATE book_sources SET exploreUrl='/explore'", [])?;
    prepare(true)?(&mut store)?;
    assert!(
        store
            .db
            .prepare("SELECT 1 FROM books WHERE origin='loc_book' AND type=264")?
            .exists([])?
    );
    Ok(())
}

#[test]
fn saved_file_source_resolves_once_without_replacing_any_other_book() -> Result<()> {
    use serde_json::json;
    let root = tempfile::tempdir()?;
    let mut store = Store::open(
        root.path().join("funread.db").to_str().unwrap(),
        true,
        "zh_CN",
        str::cmp,
    )?;
    let setup = json!([false,false,11,[{"bookSourceUrl":"s","bookSourceName":"下载","bookSourceType":3},
                                    {"bookSourceUrl":"web","bookSourceName":"普通","bookSourceType":0}]]);
    store.application("importSources", &serde_json::to_vec(&setup)?)?;
    let mut args = json!([{"origin":"s","name":"云","author":"甲","bookUrl":"detail","tocUrl":""}, [],11,null,12]);
    for action in ["previewOnline", "switchOnline", "autoRefresh"] {
        assert!(
            store
                .online_book(action, &serde_json::to_vec(&args)?)
                .is_err()
        );
    }
    args[0]["origin"] = json!("web");
    assert!(
        store
            .online_book("onlineBook", &serde_json::to_vec(&args)?)
            .is_err()
    );
    args[0]["origin"] = json!("s");
    assert_eq!(
        store.online_book("onlineBook", &serde_json::to_vec(&args)?)?,
        0
    );
    assert!(store.db.prepare("SELECT 1 FROM books WHERE type=136 AND canUpdate=0 AND totalChapterNum=0 AND variable IS NULL")?.exists([])?);
    let path = root.path().join("books").join("web").join("book.txt");
    fs::create_dir_all(path.parent().unwrap())?;
    fs::write(&path, "云开雾散")?;
    let prepare = |revision: i64| {
        let options = serde_json::from_value(json!({
            "archiveName":"云.zip",
            "webFile":{"origin":"s","revision":11,"savedRevision":revision,"sourceVariable":"",
            "name":"云","author":"甲","intro":"介绍"}
        }))?;
        Store::prepare_import(
            path.to_str().unwrap().into(),
            "云.txt".into(),
            15,
            &[],
            None,
            Some(["detail".into(), "云".into(), "甲".into()]),
            options,
        )
    };
    assert!(prepare(10)?(&mut store).is_err());
    let stale = prepare(12)?;
    store.db.execute("UPDATE books SET type=8", [])?;
    assert!(stale(&mut store).is_err());
    store.db.execute(r#"UPDATE books SET type=128,[group]=1,durChapterPos=2,readConfig='{"splitLongChapter":false}'"#,[])?;
    let second = prepare(12)?;
    prepare(12)?(&mut store)?;
    assert!(second(&mut store).is_err());
    assert!(store.db.prepare("SELECT 1 FROM books WHERE origin='loc_book' AND name='云' AND author='甲' AND
        [group]=1 AND durChapterPos=2 AND intro='介绍' AND totalChapterNum=1 AND type=776 AND
        json_extract(readConfig,'$.archiveName')='云.zip' AND json_extract(readConfig,'$.splitLongChapter')=0")?.exists([])?);
    Ok(())
}

#[test]
fn remote_reimport_rechecks_revision_and_preserves_progress_marks_and_edits() -> Result<()> {
    let root = tempfile::tempdir()?;
    let mut store = Store::open(
        root.path().join("funread.db").to_str().unwrap(),
        true,
        "zh_CN",
        str::cmp,
    )?;
    let make = |name: &str| -> Result<String> {
        let dir = root.path().join("books").join(name);
        fs::create_dir_all(&dir)?;
        Ok(dir.join("book.txt").to_str().unwrap().to_owned())
    };
    let old = make("old")?;
    let next = make("new")?;
    fs::write(&old, "第一章 山\n山\n第二章 水\n文")?;
    fs::write(&next, "第一章 山\n新\n第二章 河\n河\n第二章 水\n新版")?;
    Store::prepare_import(
        old.clone(),
        "山水.txt".into(),
        10,
        &[],
        None,
        None,
        ImportOptions::default(),
    )?(&mut store)?;
    store.db.execute_batch(
        "UPDATE books SET durChapterIndex=1,durChapterTitle='第二章 水',durChapterPos=2,
         readConfig='{\"reverseToc\":true}';
         INSERT INTO bookmarks SELECT 99,name,author,1,1,'第二章 水','文','笔记' FROM books;",
    )?;
    store.reverse_entries(&old)?;
    let reimport = |revision: Option<i64>, filename: &str| {
        Store::prepare_import(
            next.clone(),
            filename.into(),
            30,
            &[],
            None,
            Some([old.clone(), "山水".into(), String::new()]),
            ImportOptions {
                remote_revision: revision,
                ..Default::default()
            },
        )
    };
    assert!(reimport(None, "山水.txt")?(&mut store).is_err());
    assert!(reimport(Some(9), "山水.txt")?(&mut store).is_err());
    assert!(reimport(Some(10), "无关.txt")?(&mut store).is_err());
    let key = format!("{old}#1");
    let edit = serde_json::to_vec(&(&old, 0, &key, (), "修改", ()))?;
    store.application("editChapter", &edit)?;
    assert!(reimport(Some(10), "山水.txt")?(&mut store).is_err());
    assert_eq!(store.chapter_edit(&old, 0, &key)?.as_deref(), Some("修改"));
    let clear = serde_json::to_vec(&(&old, 0, &key, "修改", (), ()))?;
    store.application("editChapter", &clear)?;
    reimport(Some(10), "山水.txt")?(&mut store)?;
    assert!(
        store
            .db
            .prepare(
                "SELECT 1 FROM books,bookmarks WHERE bookUrl=? AND totalChapterNum=3
             AND durChapterIndex=0 AND durChapterTitle='第二章 水' AND durChapterPos=2
             AND chapterIndex=0 AND chapterPos=1 AND content='笔记'",
            )?
            .exists([&next])?
    );
    assert!(store.reversed_toc(&next)?);
    assert_eq!(fs::read_to_string(old)?, "第一章 山\n山\n第二章 水\n文");
    Ok(())
}
