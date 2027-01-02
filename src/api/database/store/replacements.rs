use super::{Result, Store};
use crate::api::rules::bounded_regex;
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};

#[derive(Default, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
struct Replacement {
    // Android reflection exposes instance fields in DEX name order to Gson.
    #[serde(skip_serializing_if = "Option::is_none")]
    exclude_scope: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    group: Option<String>,
    id: i64,
    is_enabled: bool,
    is_regex: bool,
    name: String,
    order: i32,
    pattern: String,
    replacement: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    scope: Option<String>,
    scope_content: bool,
    scope_title: bool,
    timeout_millisecond: i64,
}

// Image positions are ordered UTF-16 boundaries. Advance once per span rather than
// inserting visible placeholder text that would change regex and reflow behavior.
struct ImagePositions<'a> {
    anchors: &'a mut [usize],
    next: usize,
    source: usize,
    target: usize,
}

impl<'a> ImagePositions<'a> {
    fn new(anchors: &'a mut [usize]) -> Self {
        Self {
            anchors,
            next: 0,
            source: 0,
            target: 0,
        }
    }

    fn advance(&mut self, old: usize, new: usize, same: bool) {
        while let Some(at) = self.anchors.get_mut(self.next) {
            if *at > self.source + old {
                break;
            }
            let distance = *at - self.source;
            *at = self.target + if same || distance == 0 { distance } else { new };
            self.next += 1;
        }
        self.source += old;
        self.target += new;
    }

    fn copy(&mut self, text: &str) {
        if self.next < self.anchors.len() {
            let units = text.encode_utf16().count();
            self.advance(units, units, true);
        }
    }

    fn replace(&mut self, before: &str, after: &str) {
        if self.next == self.anchors.len() {
            return;
        }
        // Keep the boundaries of an unchanged prefix or suffix inside a capture.
        let mut prefix = before
            .chars()
            .zip(after.chars())
            .take_while(|(a, b)| a == b)
            .map(|(c, _)| c.len_utf8())
            .sum::<usize>();
        if prefix == before.len() && prefix < after.len() {
            prefix -= before.chars().next_back().map_or(0, char::len_utf8);
        }
        self.copy(&before[..prefix]);
        let (before, after) = (&before[prefix..], &after[prefix..]);
        let suffix = before
            .chars()
            .rev()
            .zip(after.chars().rev())
            .take_while(|(a, b)| a == b)
            .map(|(c, _)| c.len_utf8())
            .sum::<usize>();
        let (removed, same) = before.split_at(before.len() - suffix);
        let inserted = &after[..after.len() - suffix];
        self.advance(
            removed.encode_utf16().count(),
            inserted.encode_utf16().count(),
            false,
        );
        self.copy(same);
    }
}

impl Replacement {
    fn apply(&self, text: &str, anchors: &mut [usize]) -> Result<String> {
        let pattern = self
            .is_regex
            .then(|| bounded_regex(&self.pattern))
            .transpose()?;
        self.substitute(text, anchors, pattern, false)
    }

    fn substitute(
        &self,
        text: &str,
        anchors: &mut [usize],
        pattern: Option<fancy_regex::Regex>,
        first: bool,
    ) -> Result<String> {
        const LIMIT: usize = 16 << 20;
        if self.pattern.is_empty() || self.replacement.len() > 65536 {
            return Err("替换内容或规则无效".into());
        }
        let mut output = String::new();
        let mut positions = ImagePositions::new(anchors);
        let append = |output: &mut String, part: &str| -> Result<()> {
            if part.len() > LIMIT - output.len() {
                return Err("替换结果过长".into());
            }
            output.push_str(part);
            Ok(())
        };
        let mut end = 0;
        if let Some(pattern) = pattern {
            use std::time::{Duration, Instant};
            let start = Instant::now();
            let timeout = if self.timeout_millisecond > 0 {
                self.timeout_millisecond.min(3000)
            } else {
                3000
            };
            static GROUP: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
                regex::Regex::new(r"\\(.)|\$(?:([0-9]+)|\{(\w+)\})").unwrap()
            });
            let refs: Vec<_> = GROUP.captures_iter(&self.replacement).collect();
            for matched in pattern.captures_iter(text) {
                let matched = matched?;
                if start.elapsed() > Duration::from_millis(timeout as u64) {
                    return Err("替换规则执行超时".into());
                }
                let span = matched.get(0).ok_or("匹配失败")?;
                let unchanged = &text[end..span.start()];
                append(&mut output, unchanged)?;
                positions.copy(unchanged);
                let replacement = output.len();
                let mut from = 0;
                for token in &refs {
                    let field = token.get(0).unwrap();
                    append(&mut output, &self.replacement[from..field.start()])?;
                    if let Some(literal) = token.get(1) {
                        append(&mut output, literal.as_str())?;
                    } else {
                        let value = if let Some(id) = token.get(2) {
                            matched.get(id.as_str().parse()?)
                        } else {
                            matched.name(&token[3])
                        };
                        if let Some(value) = value {
                            append(&mut output, value.as_str())?;
                        }
                    }
                    from = field.end();
                }
                append(&mut output, &self.replacement[from..])?;
                positions.replace(span.as_str(), &output[replacement..]);
                end = span.end();
                if first {
                    break;
                }
            }
        } else {
            for (offset, value) in text.match_indices(&self.pattern) {
                let unchanged = &text[end..offset];
                append(&mut output, unchanged)?;
                append(&mut output, &self.replacement)?;
                positions.copy(unchanged);
                positions.replace(value, &self.replacement);
                end = offset + value.len();
            }
        }
        append(&mut output, &text[end..])?;
        positions.copy(&text[end..]);
        Ok(output)
    }
}

fn same(a: &Option<String>, b: &Option<String>) -> bool {
    a.as_deref().unwrap_or_default() == b.as_deref().unwrap_or_default()
}

impl Replacement {
    fn read(r: &rusqlite::Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            id: r.get("id")?,
            name: r.get("name")?,
            group: r.get("group")?,
            pattern: r.get("pattern")?,
            replacement: r.get("replacement")?,
            scope: r.get("scope")?,
            scope_title: r.get("scopeTitle")?,
            scope_content: r.get("scopeContent")?,
            exclude_scope: r.get("excludeScope")?,
            is_enabled: r.get("isEnabled")?,
            is_regex: r.get("isRegex")?,
            timeout_millisecond: r.get("timeoutMillisecond")?,
            order: r.get("sortOrder")?,
        })
    }

    fn same_content(&self, base: &Self) -> bool {
        self.name == base.name
            && self.pattern == base.pattern
            && self.replacement == base.replacement
            && same(&self.scope, &base.scope)
            && same(&self.exclude_scope, &base.exclude_scope)
            && self.scope_title == base.scope_title
            && self.scope_content == base.scope_content
            && self.is_regex == base.is_regex
            && self.timeout_millisecond == base.timeout_millisecond
    }

    fn merge(&mut self, base: &Self, current: Self) -> Result<()> {
        let moved = !same(&self.group, &base.group);
        if base.id != self.id
            || !current.same_content(base)
            || (moved && current.group != base.group)
        {
            return Err("规则已变更，请重新打开".into());
        }
        self.order = current.order;
        self.is_enabled = current.is_enabled;
        if !moved {
            self.group = current.group;
        }
        // The text fields display NULL as an empty string.
        if same(&self.scope, &base.scope) {
            self.scope = current.scope;
        }
        if same(&self.exclude_scope, &base.exclude_scope) {
            self.exclude_scope = current.exclude_scope;
        }
        Ok(())
    }
}

fn export(rows: &[Replacement]) -> Result<Vec<u8>> {
    Ok(funread_app_core::codec::pretty_json(&rows, false)?.into_bytes())
}

fn character_type(c: char) -> Option<i32> {
    use std::sync::LazyLock;
    static PUNCT: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"\p{P}").unwrap());
    Some(if PUNCT.is_match(c.encode_utf8(&mut [0; 4])) {
        24
    } else {
        0
    })
}

fn reflow(text: &str, title: &str) -> Result<String> {
    use funread_app_core::reflow::{dictionary, reflow};
    let raw: Vec<_> = text.encode_utf16().collect();
    let title: Vec<_> = title.encode_utf16().collect();
    let words = dictionary(&raw, character_type).ok_or("无法分析对话")?;
    // Repeat the same sequence on every read so search and bookmarks retain their offsets.
    let mut state = 1_u32;
    let output = reflow(&raw, &title, true, &words, || {
        state = state.wrapping_mul(1664525).wrapping_add(1013904223);
        Some(f64::from(state) / 4294967296.0)
    })
    .ok_or("无法重新分段")?;
    Ok(String::from_utf16(&output)?)
}

fn reflow_positions(mut source: &str, mut target: &str, title: &str, anchors: &mut [usize]) {
    let mut map = ImagePositions::new(anchors);
    if let Some((first, body)) = source.split_once('\n')
        && first.trim_matches(|c| c <= ' ') == title.trim_matches(|c| c <= ' ')
    {
        map.advance(first.encode_utf16().count() + 1, 0, false);
        source = body;
    }
    // Reflow keeps the sequence of words. Whitespace and dialogue quotes can be
    // inserted, removed or normalized. Step by scalar to preserve surrogate pairs.
    let quote = |c| matches!(c, '"' | '“' | '”' | '\'' | '‘');
    while map.next < map.anchors.len() && !source.is_empty() && !target.is_empty() {
        let left = source.chars().next().unwrap();
        let right = target.chars().next().unwrap();
        if source.starts_with("&quot;") && quote(right) {
            map.advance(6, 1, false);
            source = &source[6..];
            target = &target[right.len_utf8()..];
        } else if left != right && (left.is_whitespace() || quote(left) && !quote(right)) {
            map.advance(left.len_utf16(), 0, false);
            source = &source[left.len_utf8()..];
        } else if left != right && (right.is_whitespace() || quote(right) && !quote(left)) {
            map.advance(0, right.len_utf16(), false);
            target = &target[right.len_utf8()..];
        } else {
            map.advance(left.len_utf16(), right.len_utf16(), left == right);
            source = &source[left.len_utf8()..];
            target = &target[right.len_utf8()..];
        }
    }
    map.advance(
        source.encode_utf16().count(),
        target.encode_utf16().count(),
        false,
    );
}

// Kotlin lines().joinToString("\n") { it.trim() } runs before content rules.
fn trim_paragraphs(mut text: &str, anchors: &mut [usize]) -> String {
    let mut positions = ImagePositions::new(anchors);
    let mut output = String::with_capacity(text.len());
    let space = |c: char| u16::try_from(c).is_ok_and(funread_app_core::codec::unicode_space);
    while !text.is_empty() {
        let end = text.find(['\r', '\n']).unwrap_or(text.len());
        let line = &text[..end];
        let left = line.trim_start_matches(space);
        let visible = left.trim_end_matches(space);
        positions.replace(&line[..line.len() - left.len()], "");
        positions.copy(visible);
        positions.replace(&left[visible.len()..], "");
        output.push_str(visible);
        if end == text.len() {
            break;
        }
        let sep = if text[end..].starts_with("\r\n") {
            2
        } else {
            1
        };
        positions.advance(sep, 1, false);
        output.push('\n');
        text = &text[end + sep..];
    }
    output
}

#[test]
fn reflow_joins_broken_lines_without_losing_supplementary_characters() -> Result<()> {
    assert_eq!(reflow("标题\n甲😀\n乙。\n丙", "标题")?, "甲😀乙。\n丙");
    Ok(())
}

type FilteredText = (String, Vec<i64>);

// The dictionary records UTF-16 boundaries after each length change. Mirror
// ReadingText._map so anchors remain in the unconverted coordinate space used
// by bookmarks, even when rules also shorten or expand the chapter.
type Conversion<'a> = (
    &'a funread_app_core::dictionary::Dictionary,
    &'a mut Vec<[usize; 2]>,
);

fn mapped_offset(changes: &[[usize; 2]], pos: usize, from: usize) -> usize {
    let index = changes.partition_point(|row| row[from] <= pos);
    let mut mapped = pos;
    if index > 0 {
        let last = changes[index - 1];
        mapped = pos - last[from] + last[1 - from];
    }
    if let Some(next) = changes.get(index) {
        mapped = mapped.min(next[1 - from]);
    }
    mapped
}

fn convert_then_filter(
    text: String,
    conversion: Conversion<'_>,
    anchors: &mut [usize],
    filter: impl FnOnce(String, &mut [usize]) -> Result<FilteredText>,
) -> Result<FilteredText> {
    let (dictionary, changes) = conversion;
    changes.clear();
    let converted = dictionary.convert(&text.encode_utf16().collect::<Vec<_>>(), changes);
    let display = String::from_utf16(&converted)?;
    if changes.is_empty() {
        return filter(display, anchors);
    }
    // Treat a length change as attached to the final character of its phrase.
    // Follow that suffix through trim and replacements alongside illustrations.
    // A removed or rewritten suffix no longer contributes its original delta.
    let mut positions = Vec::with_capacity(anchors.len() + 2 * changes.len());
    let mut images = Vec::with_capacity(anchors.len());
    let mut next = 0;
    let mut delta = 0_isize;
    let suffix = |end: usize, diff: isize| {
        let mut start = end.saturating_sub(1 + diff.max(0) as usize);
        if matches!(converted.get(start), Some(0xdc00..=0xdfff)) {
            start = start.saturating_sub(1);
        }
        start
    };
    for &[original, end] in changes.iter() {
        let diff = end as isize - original as isize - delta;
        delta += diff;
        for limit in [suffix(end, diff), end] {
            while let Some(&at) = anchors.get(next) {
                let mut at = mapped_offset(changes, at, 0);
                if matches!(converted.get(at), Some(0xdc00..=0xdfff)) {
                    at += 1;
                }
                if at > limit {
                    break;
                }
                images.push(positions.len());
                positions.push(at);
                next += 1;
            }
            positions.push(limit);
        }
    }
    for &at in &anchors[next..] {
        images.push(positions.len());
        positions.push(mapped_offset(changes, at, 0));
    }
    let result = filter(display, &mut positions)?;
    let output = result.0.encode_utf16().collect::<Vec<_>>();
    let mut image = images.iter().peekable();
    let mut boundaries = positions.iter().enumerate().filter_map(|(i, at)| {
        if image.next_if_eq(&&i).is_some() {
            None
        } else {
            Some(*at)
        }
    });
    let mut shift = 0;
    delta = 0;
    changes.retain_mut(|row| {
        let diff = row[1] as isize - row[0] as isize - delta;
        delta += diff;
        let before = suffix(row[1], diff)..row[1];
        let (start, end) = (boundaries.next().unwrap(), boundaries.next().unwrap());
        if start == end || output.get(start..end) != Some(&converted[before]) {
            return false;
        }
        shift += diff;
        *row = [(end as isize - shift) as usize, end];
        true
    });
    for (at, index) in anchors.iter_mut().zip(images) {
        *at = mapped_offset(changes, positions[index], 1);
    }
    Ok(result)
}

pub(crate) struct TextFilter {
    enabled: bool,
    segment: bool,
    rules: Vec<Replacement>,
}

impl TextFilter {
    pub(crate) fn apply(
        &self,
        mut text: String,
        chapter: Option<&str>,
        anchors: &mut [usize],
        conversion: Option<Conversion<'_>>,
    ) -> Result<FilteredText> {
        super::offline::validate_image_positions(&text, anchors)?;
        if let Some(name) = chapter.filter(|_| self.segment) {
            let next = reflow(&text, name)?;
            if !anchors.is_empty() && text != next {
                reflow_positions(&text, &next, name, anchors);
            }
            text = next;
        }
        let replace = |mut text: String, anchors: &mut [usize]| {
            let mut effective = Vec::new();
            if !self.enabled {
                return Ok((text, effective));
            }
            if chapter.is_some() {
                text = trim_paragraphs(&text, anchors);
            }
            for rule in &self.rules {
                if if chapter.is_none() {
                    rule.scope_title
                } else {
                    rule.scope_content
                } {
                    let next = rule.apply(&text, anchors).map_err(|e| {
                        format!("替换规则「{}」执行失败，请修改或停用。{e}", rule.name)
                    })?;
                    if next != text && (chapter.is_some() || !next.trim().is_empty()) {
                        effective.push(rule.id);
                        text = next;
                    }
                }
            }
            Ok((text, effective))
        };
        match conversion {
            Some((dictionary, _)) if chapter.is_none() => {
                let units =
                    dictionary.convert(&text.encode_utf16().collect::<Vec<_>>(), &mut Vec::new());
                replace(String::from_utf16(&units)?, anchors)
            }
            Some(data) => convert_then_filter(text, data, anchors, replace),
            None => replace(text, anchors),
        }
    }
}

impl Store {
    pub(crate) fn source_replace(
        text: &str,
        pattern: String,
        replacement: String,
        first: bool,
    ) -> Result<String> {
        if pattern.is_empty()
            || pattern.len() > 8192
            || replacement.len() > 65536
            || text.len() > 16 << 20
        {
            return Err("书源替换规则或内容无效".into());
        }
        let compiled = bounded_regex(&pattern).ok();
        // Android applies replaceFirst to the matched substring, dropping both surrounding spans.
        let input = if first {
            let Some(regex) = &compiled else {
                return Ok(replacement);
            };
            let Some(span) = regex.find(text)? else {
                return Ok(String::new());
            };
            span.as_str()
        } else {
            text
        };
        Replacement {
            pattern,
            replacement,
            ..Default::default()
        }
        .substitute(input, &mut [], compiled, first)
    }

    // Keep the original string for chapter search and bookmarks. Only hide its leading title in the reader.
    pub(crate) fn title_offset(text: &str, name: &str, raw: &str, display: &str) -> Option<usize> {
        let units: Vec<_> = text.encode_utf16().collect();
        let name: Vec<_> = name.encode_utf16().collect();
        for (title, flexible) in [(raw, true), (display, false)] {
            if title.trim().is_empty() || (!flexible && raw == display) {
                continue;
            }
            let title: Vec<_> = title.encode_utf16().collect();
            let end = funread_app_core::content::duplicate_title(
                &units,
                &name,
                &title,
                flexible,
                true,
                character_type,
            )?;
            if end > 0 && (end as usize) < units.len() {
                return Some(end as usize);
            }
        }
        None
    }

    pub(crate) fn filter_chapter(
        mut text: String,
        name: &str,
        title: &str,
        display: &str,
        anchors: &mut [usize],
        filter: impl FnOnce(String, Option<&str>, &mut [usize]) -> Result<FilteredText>,
    ) -> Result<(String, Vec<i64>, Option<usize>)> {
        // Detect the original heading before reflow and content-only rules can change it.
        // Keep its UTF-16 range so a search hit can still reveal the hidden heading.
        let Some(offset) = Self::title_offset(&text, name, title, display) else {
            let (body, effective) = filter(text, Some(title), anchors)?;
            return Ok((body, effective, None));
        };
        super::offline::validate_image_positions(&text, anchors)?;
        let mut units = 0;
        let start = text
            .char_indices()
            .find_map(|(byte, c)| {
                units += c.len_utf16();
                (units == offset).then_some(byte + c.len_utf8())
            })
            .ok_or("章节标题位置无效")?;
        let first = anchors.partition_point(|&at| at <= offset);
        let body_positions = &mut anchors[first..];
        for at in body_positions.iter_mut() {
            *at -= offset;
        }
        let (body, effective) = filter(text.split_off(start), Some(title), body_positions)?;
        for at in body_positions {
            *at += offset;
        }
        text.push_str(&body);
        Ok((text, effective, Some(offset)))
    }

    pub(crate) fn text_filter(
        &self,
        url: &str,
        name: &str,
        origin: &str,
        export: bool,
        use_replace: bool,
        default_replace: Option<bool>,
    ) -> Result<TextFilter> {
        let (replace, segment) = self.db.query_row(
            "SELECT CASE WHEN json_valid(readConfig) THEN json_extract(readConfig,'$.useReplaceRule') END,
             CASE WHEN json_valid(readConfig) THEN json_extract(readConfig,'$.reSegment') END
             FROM books WHERE bookUrl=? AND origin=?",
            (url, origin),
            |row| Ok((row.get::<_, Option<bool>>(0)?, row.get::<_, Option<bool>>(1)?)),
        ).optional()?.unwrap_or_default();
        let enabled = use_replace
            && replace
                .or(default_replace)
                .unwrap_or(!(origin == "loc_book" && url.ends_with(".epub")));
        let rules = if enabled {
            self.db
                .prepare_cached(&self.catalog.queries["ReplaceRule.findEnabledByScope"])?
                .query_map((name, origin, name, origin), Replacement::read)?
                .collect::<rusqlite::Result<Vec<_>>>()?
        } else {
            Vec::new()
        };
        Ok(TextFilter {
            enabled,
            segment: !export && segment == Some(true),
            rules,
        })
    }

    pub(crate) fn preview_replacement(input: &str) -> Result<String> {
        let (rule, text): (Replacement, String) = serde_json::from_str(input)?;
        Ok(serde_json::to_string(&rule.apply(&text, &mut [])?)?)
    }

    pub(super) fn all_replacements(&self) -> Result<Vec<u8>> {
        let mut stmt = self
            .db
            .prepare_cached(&self.catalog.queries["ReplaceRule.all"])?;
        let rows = stmt
            .query_map([], Replacement::read)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        export(&rows)
    }

    fn write_replacement(&self, query: &str, draft: Replacement) -> Result<()> {
        self.db.execute(
            &self.catalog.queries[query],
            params![
                draft.id,
                draft.name,
                draft.group,
                draft.pattern,
                draft.replacement,
                draft.scope,
                draft.scope_title,
                draft.scope_content,
                draft.exclude_scope,
                draft.is_enabled,
                draft.is_regex,
                draft.timeout_millisecond,
                draft.order
            ],
        )?;
        Ok(())
    }

    fn read_replacement(&self, id: i64) -> Result<Option<Replacement>> {
        let mut statement = self
            .db
            .prepare_cached(&self.catalog.queries["ReplaceRule.findById"])?;
        Ok(statement.query_row([id], Replacement::read).optional()?)
    }

    pub(super) fn replacement_rows(
        &self,
        query: &str,
        ungrouped: bool,
    ) -> Result<Vec<serde_json::Value>> {
        let shortcut = if ungrouped { 4 } else { 0 };
        let (mut stmt, text) =
            self.source_statement("replace_rules", query.to_owned(), shortcut)?;
        let params =
            rusqlite::params_from_iter(std::iter::repeat_n(text.as_str(), stmt.parameter_count()));
        stmt.query_map(params, Replacement::read)?
            .map(|row| Ok(serde_json::to_value(row?)?))
            .collect()
    }

    pub(crate) fn replacement(&self, id: i64) -> Result<String> {
        Ok(serde_json::to_string(&self.read_replacement(id)?)?)
    }

    fn selected_replacement(&self, row: &Replacement) -> Result<Replacement> {
        self.read_replacement(row.id)?
            .filter(|r| r.same_content(row))
            .ok_or_else(|| "所选规则已变更，请重新选择".into())
    }

    pub(super) fn change_replacements(&self, key: &str, input: &[u8]) -> Result<Vec<u8>> {
        let sql = &self.catalog.queries;
        match key {
            "saveReplacement" | "importReplacement" => {
                let (base, mut draft): (Option<Replacement>, Replacement) =
                    serde_json::from_slice(input)?;
                if draft.pattern.is_empty() {
                    return Err("替换规则为空".into());
                }
                draft.apply("", &mut [])?;
                let query = match (base, self.read_replacement(draft.id)?) {
                    (Some(base), Some(current)) if key == "importReplacement" => {
                        if base != current {
                            return Err("规则已变更，请重新预览".into());
                        }
                        if draft.order == i32::MIN {
                            draft.order = current.order;
                        }
                        "replace_rules.update"
                    }
                    (Some(base), Some(current)) => {
                        draft.merge(&base, current)?;
                        "replace_rules.update"
                    }
                    (Some(_), None) => return Err("规则已删除，请重新打开".into()),
                    (None, Some(_)) => return Err("规则已存在，请勿覆盖".into()),
                    (None, None) => {
                        if key != "importReplacement" || draft.order == i32::MIN {
                            draft.order = self
                                .edge("ReplaceRule", false)?
                                .checked_add(1)
                                .ok_or("规则序号超出范围")?;
                        }
                        "replace_rules.insert"
                    }
                };
                self.write_replacement(query, draft)?;
            }
            "webReplacement" => {
                let (mut row,): (Replacement,) = serde_json::from_slice(input)?;
                if row.order == i32::MIN {
                    row.order = self.edge("ReplaceRule", false)?.wrapping_add(1);
                }
                self.write_replacement("replace_rules.insert", row)?;
            }
            "timeoutReplacement" => {
                let (base,): (Replacement,) = serde_json::from_slice(input)?;
                let disable = self
                    .read_replacement(base.id)?
                    .is_some_and(|r| r.is_enabled && r.is_regex && r.same_content(&base));
                if disable {
                    self.db
                        .execute(&sql["ReplaceRule.enable"], (false, base.id))?;
                }
                return Ok(serde_json::to_vec(&[disable])?);
            }
            "exportReplacements" => {
                let (mut rows,): (Vec<Replacement>,) = serde_json::from_slice(input)?;
                for row in &mut rows {
                    *row = self.selected_replacement(row)?;
                }
                return export(&rows);
            }
            "moveReplacements" => {
                let (rows, top, mode): (Vec<Replacement>, bool, i32) =
                    serde_json::from_slice(input)?;
                let mut ids = Vec::with_capacity(rows.len());
                for row in &rows {
                    ids.push(self.selected_replacement(row)?.id);
                }
                return self.move_rules("ReplaceRule", ids, &vec![0; rows.len()], top, mode);
            }
            "enableReplacements" | "deleteReplacements" => {
                let (rows, enabled): (Vec<Replacement>, Option<bool>) =
                    serde_json::from_slice(input)?;
                if enabled.is_some() != (key == "enableReplacements") {
                    return Err("无效规则操作".into());
                }
                for row in rows {
                    let current = self.selected_replacement(&row)?;
                    if let Some(value) = enabled {
                        self.db
                            .execute(&sql["ReplaceRule.enable"], (value, row.id))?;
                    } else {
                        if current.group != row.group {
                            return Err("所选规则分组已变更，请重新选择".into());
                        }
                        self.db.execute(&sql["replace_rules.delete"], [row.id])?;
                    }
                }
            }
            _ => return Err("Unknown replacement operation".into()),
        }
        Ok(b"[]".to_vec())
    }
}

#[test]
fn title_offset_matches_the_book_prefix_and_keeps_search_positions() {
    let text = "《雪😀》 第1章\n\t正文";
    let offset = Store::title_offset(text, "雪😀", "第 1章", "第一章").unwrap();
    let units: Vec<_> = text.encode_utf16().collect();
    assert_eq!(String::from_utf16(&units[offset..]).unwrap(), "正文");
    assert_eq!(
        Store::title_offset("第一章\n雪", "书", "01", "第一章"),
        Some(4)
    );
    assert_eq!(Store::title_offset("序言", "书", "序言", "序言"), None);
    assert_eq!(Store::title_offset("一场雪", "书", "", "第 1 章"), None);
}

#[cfg(test)]
mod tests {
    use super::*;
    use funread_app_core::dictionary::Dictionary;
    use serde_json::{Value, json};

    #[test]
    fn convert_before_replacements_preserves_surrogates_image_positions_and_bookmarks() -> Result<()>
    {
        let db = Store::open(":memory:", false, "zh_CN", str::cmp)?;
        db.db.execute_batch(
            "INSERT INTO replace_rules(id,name,pattern,replacement,sortOrder,scopeContent,scopeTitle,isEnabled,isRegex)
             VALUES (1,'去除','广告','',1,1,0,1,0),(2,'保留标题','书','',2,0,1,1,0),
                    (3,'正文及标题','书','書页',3,1,1,1,0)",
        )?;
        let filter = db.text_filter("book", "test", "origin", false, true, None)?;
        let dict = Dictionary::load("㓆=𠗣\n書=书\n乙太網路=以太网", "").unwrap();
        let mut changes = Vec::new();
        let mut anchors = [0, 1, 3, 4, 5, 7, 11, 12];
        let result = filter.apply(
            " 广告㓆書😀乙太網路 ".into(),
            Some("title"),
            &mut anchors,
            Some((&dict, &mut changes)),
        )?;
        assert_eq!(result, ("𠗣書页😀以太网".into(), vec![1, 3]));
        assert_eq!(changes, [[1, 2], [9, 9]]);
        assert_eq!(anchors, [0, 0, 0, 1, 3, 5, 9, 9]);
        assert_eq!(mapped_offset(&changes, 1, 0), 2);
        assert_eq!(mapped_offset(&changes, 6, 1), 5);
        let title = filter.apply("書".into(), None, &mut [], Some((&dict, &mut changes)))?;
        assert_eq!(title, ("書页".into(), vec![3]));
        Ok(())
    }

    #[test]
    fn replacing_a_converted_word_drops_only_its_length_change() -> Result<()> {
        let db = Store::open(":memory:", false, "zh_CN", str::cmp)?;
        db.db.execute_batch(
            "INSERT INTO replace_rules(id,name,pattern,replacement,sortOrder,scopeContent,isEnabled,isRegex)
             VALUES (1,'修改','𠗣','*',1,1,1,0),(2,'移除','以太网','网络',2,1,1,0)",
        )?;
        let filter = db.text_filter("book", "test", "origin", false, true, None)?;
        let dict = Dictionary::load("㓆=𠗣\n乙太網路=以太网\n𠗣=㓆", "").unwrap();
        let mut changes = Vec::new();
        let mut anchors = [0, 1, 2, 6, 8];
        let result = filter.apply(
            "㓆甲乙太網路𠗣".into(),
            Some("title"),
            &mut anchors,
            Some((&dict, &mut changes)),
        )?;
        assert_eq!(result, ("*甲网络㓆".into(), vec![1, 2]));
        assert_eq!(changes, [[6, 5]]);
        assert_eq!(anchors, [0, 1, 2, 4, 6]);
        Ok(())
    }

    #[test]
    fn trim_before_content_rules_tracks_whitespace_empty_lines_and_crlf() {
        let mut anchors = [0, 1, 2, 4, 5, 6, 7, 8, 9, 10, 11, 12];
        let clean = trim_paragraphs("　甲😀 \r\n　\r乙\t\n", &mut anchors);
        assert_eq!(clean, "甲😀\n\n乙\n");
        assert_eq!(anchors, [0, 0, 1, 3, 3, 4, 4, 4, 5, 6, 6, 7]);
    }

    #[test]
    fn chapter_heading_is_detected_before_reflow_and_content_rules() -> Result<()> {
        let db = Store::open(":memory:", false, "zh_CN", str::cmp)?;
        db.db.execute_batch(
            r#"INSERT INTO books(bookUrl,origin,name,readConfig)
               VALUES('book','origin','雪😀','{"reSegment":true}');
               INSERT INTO replace_rules(id,name,pattern,replacement,sortOrder,scopeContent,isEnabled,isRegex)
               VALUES (1,'标题','第一章','',1,1,1,0),(2,'去除','广告','',2,1,1,0),(3,'强调','(甲)','【$1】',3,1,1,1)"#,
        )?;
        let filter = db.text_filter("book", "雪😀", "origin", false, true, None)?;
        let mut anchors = [0, 2, 4, 9, 10, 12, 13, 15, 16, 17];
        let text = "《雪😀》第一章\n甲😀\n广告甲。";
        let result = Store::filter_chapter(
            text.into(),
            "雪😀",
            "01",
            "第一章",
            &mut anchors,
            |body, title, anchors| filter.apply(body, title, anchors, None),
        )?;
        assert_eq!(
            result,
            (
                "《雪😀》第一章\n【甲】😀【甲】。".into(),
                vec![2, 3],
                Some(9)
            )
        );
        assert_eq!(anchors, [0, 2, 4, 9, 12, 14, 14, 14, 17, 18]);
        assert!(
            Store::filter_chapter(
                text.into(),
                "雪😀",
                "01",
                "第一章",
                &mut [3],
                |body, title, anchors| filter.apply(body, title, anchors, None)
            )
            .is_err()
        );
        Ok(())
    }

    #[test]
    fn images_follow_literal_and_regex_replacements_after_reflow() -> Result<()> {
        let db = Store::open(":memory:", false, "zh_CN", str::cmp)?;
        db.db.execute_batch(
            r#"INSERT INTO books(bookUrl,origin,name,readConfig)
               VALUES('book','origin','test','{"reSegment":true}');
               INSERT INTO replace_rules(id,name,pattern,replacement,sortOrder,scopeContent,isEnabled,isRegex)
               VALUES (1,'去除','广告','',1,1,1,0),(2,'强调','(甲)','【$1】',2,1,1,1)"#,
        )?;
        let filter = db.text_filter("book", "test", "origin", false, true, None)?;
        let mut anchors = [0, 2, 3, 4, 6, 7, 9, 10, 11, 12, 12, 13];
        let text = "标题\n甲😀\n广告甲。\n丙";
        let (filtered, ids) = filter.apply(text.into(), Some("标题"), &mut anchors, None)?;
        assert_eq!(
            (filtered.as_str(), ids),
            ("【甲】😀【甲】。\n丙", vec![1, 2])
        );
        assert_eq!(anchors, [0, 0, 0, 3, 5, 5, 5, 8, 9, 10, 10, 11]);
        for mut invalid in [vec![5], vec![6, 3], vec![14]] {
            assert!(
                filter
                    .apply(text.into(), Some("标题"), &mut invalid, None)
                    .is_err()
            );
        }
        Ok(())
    }

    #[test]
    fn reports_only_rules_changing_the_text_in_application_order() -> Result<()> {
        let db = Store::open(":memory:", false, "zh_CN", str::cmp)?;
        db.db.execute_batch(
            "INSERT INTO replace_rules(id,name,pattern,replacement,sortOrder,scopeContent,isEnabled)
             VALUES (3,'same','a','b',1,1,1),(2,'same','b','b',2,1,1),(1,'same','b','c',3,1,1)",
        )?;
        let filter = db.text_filter("book", "test", "origin", false, true, None)?;
        assert_eq!(
            filter.apply("a".into(), Some("chapter"), &mut [], None)?,
            ("c".into(), vec![3, 1])
        );
        let plain = db.text_filter("book", "test", "origin", true, false, Some(true))?;
        assert_eq!(
            plain.apply("a".into(), Some("chapter"), &mut [], None)?,
            ("a".into(), vec![])
        );
        let disabled = db.text_filter("book", "test", "origin", false, true, Some(false))?;
        assert_eq!(
            disabled.apply("a".into(), Some("chapter"), &mut [], None)?,
            ("a".into(), vec![])
        );
        db.db.execute(
            r#"INSERT INTO books(bookUrl,origin,name,readConfig)
               VALUES('book','origin','test','{"useReplaceRule":true}')"#,
            [],
        )?;
        let override_book = db.text_filter("book", "test", "origin", true, true, Some(false))?;
        assert_eq!(
            override_book
                .apply("a".into(), Some("chapter"), &mut [], None)?
                .0,
            "c"
        );
        Ok(())
    }

    #[test]
    fn web_rules_replace_by_id_and_append_only_when_order_is_unset() -> Result<()> {
        let mut db = Store::open(":memory:", false, "zh_CN", str::cmp)?;
        assert_eq!(db.call("allReplacements", "", &[])?, b"[]");
        db.db.execute(
            "INSERT INTO replace_rules(id,name,pattern,sortOrder) VALUES(1,'old','p',6)",
            [],
        )?;
        let mut rule: Value = serde_json::from_str(&db.replacement(1)?)?;
        db.call("begin", "", &[])?;
        for (id, order) in [(2, i32::MIN), (1, 4)] {
            rule["id"] = json!(id);
            rule["order"] = json!(order);
            rule["name"] = json!("新😀\u{2029}");
            db.call("rules", "webReplacement", &serde_json::to_vec(&[&rule])?)?;
        }
        db.call("commit", "", &[])?;
        let text = String::from_utf8(db.call("allReplacements", "", &[])?)?;
        assert!(text.contains("新😀\\u2029"));
        let all: Value = serde_json::from_str(&text)?;
        assert_eq!(all.as_array().unwrap().len(), 2);
        assert_eq!(all[0]["order"], 4);
        assert_eq!(all[1]["order"], 7);
        Ok(())
    }

    #[test]
    fn export_and_move_share_the_editor_snapshot_check() -> Result<()> {
        let mut s = Store::open(":memory:", false, "zh_CN", str::cmp)?;
        s.db.execute_batch(
            "INSERT INTO replace_rules(id, name, pattern) VALUES(1, 'A', 'a'),(2, 'B', 'b')",
        )?;
        let mut first: Value = serde_json::from_str(&s.replacement(1)?)?;
        let second: Value = serde_json::from_str(&s.replacement(2)?)?;
        s.db.execute(
            "UPDATE replace_rules SET [group]=?,isEnabled=0 WHERE id=1",
            ["<a>\u{2028}"],
        )?;
        s.call("begin", "", &[])?;
        let text = String::from_utf8(s.call(
            "rules",
            "exportReplacements",
            &serde_json::to_vec(&[[&second, &first]])?,
        )?)?;
        assert!(text.starts_with("[\n  {\n    \"id\": 2,\n    \"isEnabled\": true,"));
        assert!(text.contains("    \"group\": \"<a>\\u2028\",\n    \"id\": 1,"));
        assert!(text.contains(r#""group": "<a>\u2028""#));
        assert!(!text.contains("null"));
        assert_eq!(serde_json::from_str::<Value>(&text)?[1]["isEnabled"], false);
        s.call("commit", "", &[])?;
        first["name"] = json!("stale");
        for (key, args) in [
            ("exportReplacements", json!([[first]])),
            ("moveReplacements", json!([[second, first], false, 1])),
        ] {
            s.call("begin", "", &[])?;
            assert!(s.call("rules", key, &serde_json::to_vec(&args)?).is_err());
            assert!(s.call("commit", "", &[]).is_err());
        }
        Ok(())
    }

    #[test]
    fn editor_preserves_concurrent_group_and_order_and_rejects_late_results() -> Result<()> {
        let mut s = Store::open(":memory:", false, "zh_CN", str::cmp)?;
        let id = -9007199254740993i64;
        s.db.execute_batch("INSERT INTO replace_rules(id,name,pattern) VALUES(-9007199254740993,'A','a'),(2,'B','b')")?;
        let initial: Value = serde_json::from_str(&s.replacement(id)?)?;
        let second: Value = serde_json::from_str(&s.replacement(2)?)?;
        assert_eq!(initial["id"], id);
        let mut edited = initial.clone();
        edited["pattern"] = json!("aa");
        edited["scope"] = json!("");
        s.db.execute(
            "UPDATE replace_rules SET [group]='New', sortOrder=91 WHERE id=?",
            [id],
        )?;
        s.call("begin", "", &[])?;
        s.call(
            "rules",
            "saveReplacement",
            &serde_json::to_vec(&(&initial, &edited))?,
        )?;
        assert_eq!(
            s.call(
                "rules",
                "timeoutReplacement",
                &serde_json::to_vec(&[&initial])?
            )?,
            b"[false]"
        );
        s.call("commit", "", &[])?;
        let merged: Value = serde_json::from_str(&s.replacement(id)?)?;
        assert_eq!(merged["group"], "New");
        assert_eq!(merged["order"], 91);
        assert!(merged["scope"].is_null());
        assert_eq!(merged["pattern"], "aa");
        s.call("begin", "", &[])?;
        let batch = serde_json::to_vec(&json!([[second, initial], null]))?;
        assert!(s.call("rules", "deleteReplacements", &batch).is_err());
        assert!(s.call("commit", "", &[]).is_err());
        assert!(s.read_replacement(2)?.is_some());
        Ok(())
    }
}
