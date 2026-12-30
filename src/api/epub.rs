fn paragraphs(text: &str, space: impl Fn(char) -> bool + Copy) -> String {
    let mut html = String::with_capacity(text.len());
    for line in text.split('\n') {
        let line = line.trim_matches(space);
        if line.is_empty() {
            continue;
        }
        let image = line
            .get(..4)
            .filter(|tag| tag.eq_ignore_ascii_case("<img"))
            .and_then(|_| line[4..].strip_prefix(space))
            .and_then(|rest| rest.strip_suffix('>'))
            .filter(|attrs| !attrs.is_empty() && !attrs.contains('>'));
        if let Some(attrs) = image {
            // The original greedy capture includes the slash of a self-closing tag.
            html.push_str("<div class=\"duokan-image-single\"><img class=\"picture-80\" ");
            html.push_str(attrs);
            html.push_str("/></div>");
        } else {
            html.push_str("<p>");
            html.push_str(line);
            html.push_str("</p>");
        }
    }
    html
}

type IllustrationResult<T> = Result<T, Box<dyn std::error::Error>>;

// A private-use code point keeps digit and letter replacement rules out of image indices.
const IMAGE_MARKER: u32 = 0xf0000;

pub(crate) fn illustrations(
    body: &str,
    offsets: &[usize],
    inline: bool,
    mut path: impl FnMut(usize, usize) -> IllustrationResult<String>,
) -> IllustrationResult<(String, Vec<String>)> {
    let mut text = String::with_capacity(body.len());
    let mut images = Vec::new();
    let mut chars = body.chars();
    let (mut units, mut line) = (0, 0);
    for (index, &offset) in offsets.iter().enumerate() {
        while units < offset {
            let ch = chars.next().ok_or("章节插图位置越界")?;
            text.push(ch);
            units += ch.len_utf16();
            line += usize::from(ch == '\n');
        }
        if units != offset {
            return Err("章节插图位置无效".into());
        }
        images.push(path(index, line)?);
        if inline {
            if index >= 0xfffe {
                return Err("章节插图过多".into());
            }
            text.push('\0');
            text.push(char::from_u32(IMAGE_MARKER + index as u32).ok_or("章节插图编号无效")?);
            text.push('\0');
        }
    }
    text.extend(chars);
    Ok((text, images))
}

pub(crate) fn chapter(model: &str, title: &str, body: &str, images: &[String]) -> Option<String> {
    use funread_app_core::epub_write::escape;
    let mut lines = String::new();
    for line in body.lines() {
        let line = line.trim();
        let mut parts = line.split('\0');
        let start = lines.len();
        lines.push_str(&escape(parts.next()?));
        while let Some(index) = parts.next() {
            if index.len() != 4 {
                return None;
            }
            let id = (index.chars().next()? as u32).checked_sub(IMAGE_MARKER)?;
            let path = images.get(id as usize)?;
            let rest = parts.next()?;
            if !path.is_empty() {
                lines.push_str(&format!(r#"<img src="../{}" alt=""/>"#, escape(path)));
            }
            lines.push_str(&escape(rest));
        }
        // paragraphs() closes a single-image tag, inline images close themselves.
        if lines[start..]
            .strip_prefix("<img ")
            .and_then(|img| img.strip_suffix("/>"))
            .is_some_and(|attrs| !attrs.contains('>'))
        {
            lines.remove(lines.len() - 2);
        }
        lines.push('\n');
    }
    render(model, &[escape(title), lines], true)
}

pub fn render(model: &str, fields: &[String], unicode: bool) -> Option<String> {
    let space = |c: char| c.is_whitespace() && (unicode || c.is_ascii());
    match fields {
        [title, text] => {
            let title = title.replace('🔒', "");
            let mut heading = title.clone();
            if let Some(i) = title.find(space) {
                let end = title.len() - title[i..].trim_start_matches(space).len();
                heading.replace_range(i..end, "</span><br />");
            }
            if heading.contains("</span>") {
                heading.insert_str(0, "<span class=\"chapter-sequence-number\">");
            }
            Some(
                model
                    .replace("{title}", &heading)
                    .replace("{ori_title}", &title)
                    .replace("{content}", &paragraphs(text, space)),
            )
        }
        [name, author, intro, genre, words] => Some(
            model
                .replace("{name}", name)
                .replace("{author}", author)
                .replace("{kind}", genre)
                .replace("{wordCount}", words)
                .replace("{intro}", &paragraphs(intro, space)),
        ),
        _ => None,
    }
}

// Only tags contained in one source line participate in TXT and EPUB export.
pub fn export_images(text: &[u16]) -> Vec<i32> {
    let mut result = Vec::new();
    let mut start = 0;
    for (number, line) in text.split(|&u| u == 10).enumerate() {
        let end = start + line.len() as i32;
        for &[_, _, from, to] in funread_app_core::html::image_ranges(line)
            .as_chunks::<4>()
            .0
        {
            result.extend([number as i32, start, end, start + from, start + to]);
        }
        start = end.saturating_add(1);
    }
    result
}

// The first half of each volume is chapter generation, the second half is ZIP writing.
pub fn export_progress(
    chapters: i32,
    selected: i32,
    completed: i32,
    count: i32,
    total: i32,
    written: i32,
) -> i32 {
    let ratio = if total > 0 {
        f64::from(written) / f64::from(total)
    } else {
        0.0
    };
    let done = f64::from(completed) + f64::from(count) * (1.0 + ratio) / 2.0;
    (f64::from(chapters) * done / f64::from(selected)) as i32
}

fn export_range(item: &str) -> Option<(&str, &str)> {
    let (start, end) = item.split_once('-').unwrap_or((item, item));
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    (digits(start) && digits(end)).then_some((start, end))
}

pub fn valid_scope(text: &str) -> bool {
    text.split(',').all(|item| export_range(item).is_some())
}

#[derive(Debug, PartialEq)]
pub struct ExportPlan {
    pub(crate) reversed: Vec<i32>,
    pub(crate) chapters: Vec<i32>,
    pub(crate) size: usize,
}

pub fn plan(text: &str, count: i32, size: i32) -> Option<ExportPlan> {
    if size <= 0 || count < 0 {
        return None;
    }
    let mut intervals = Vec::new();
    let mut reversed = Vec::new();
    for (index, item) in text.split(',').enumerate() {
        let (first, last) = export_range(item)?;
        let start = first.parse::<i32>().ok()?;
        let end = last.parse::<i32>().ok()?;
        if start > end {
            reversed.push(index.try_into().ok()?);
        } else if start == 0 {
            return None;
        } else if start <= count {
            intervals.push((start - 1, end.min(count)));
        }
    }
    intervals.sort_unstable();
    let mut chapters = Vec::new();
    let mut next = 0;
    for (start, end) in intervals {
        chapters.extend(start.max(next)..end);
        next = next.max(end);
    }
    Some(ExportPlan {
        reversed,
        chapters,
        size: size as usize,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exported_chapters_keep_utf16_offsets_without_exposing_untrusted_markup() {
        let (text, images) = illustrations(
            "甲😀乙\n\n<video/>",
            &[3, 3, 5, 5, 6],
            true,
            |i, line| {
                assert_eq!(line, [0, 0, 1, 1, 2][i]);
                Ok(if i < 3 {
                    format!("Images/{i}.jpg")
                } else {
                    String::new()
                })
            },
        )
        .unwrap();
        let html = chapter(
            "<html><h1>{title}</h1>{content}</html>",
            "🔒第1章 月&山",
            &text.replace('甲', "甲方").replace(['0', '1', '2'], ""),
            &images,
        )
        .unwrap();
        let doc = roxmltree::Document::parse(&html).unwrap();
        assert!(html.contains("甲方😀<img"));
        assert!(html.contains("duokan-image-single"));
        assert!(html.contains("&lt;video/&gt;"));
        assert!(!html.contains('🔒'));
        assert_eq!(
            doc.descendants().filter(|n| n.has_tag_name("img")).count(),
            3
        );
        assert!(illustrations("😀", &[1], false, |_, _| Ok(String::new())).is_err());
        assert!(illustrations("甲", &[2], true, |_, _| Ok(String::new())).is_err());
        assert!(chapter("{content}", "", "\0x\0", &images).is_none());
    }

    #[test]
    fn exported_image_offsets_are_per_line_and_use_utf16() {
        let text: Vec<_> = "😀\n\n<img src='x'>\n<img\n src='y'>"
            .encode_utf16()
            .collect();
        assert_eq!(export_images(&text), [2, 4, 17, 14, 15]);
        assert_eq!(export_progress(5, 3, 0, 2, 0, 0), 1);
        assert_eq!(export_progress(5, 3, 0, 2, 10, 10), 3);
        assert_eq!(export_progress(5, 3, 2, 1, 10, 10), 5);
    }

    #[test]
    fn custom_export_clips_and_merges_before_materializing_ranges() {
        let result = plan("3,1-2,5-2,2-2147483647", 4, 2).unwrap();
        assert_eq!(result.chapters, [0, 1, 2, 3]);
        assert_eq!(result.reversed, [2]);
        assert_eq!(plan("1,", 9, 1), None);
        assert_eq!(plan("0-2", 9, 1), None);
        assert_eq!(plan("1", 9, 0), None);
        assert!(valid_scope("0,5-2"));
    }

    #[test]
    fn only_chapter_titles_strip_lock_markers() {
        let fields = ["🔒Part  1".into(), "🔒".into()];
        let html = render("{ori_title}{content}", &fields, false).unwrap();
        assert_eq!(html, "Part  1<p>🔒</p>");
    }

    #[test]
    fn single_images_and_inline_images_are_distinct() {
        let text = " a<img x> \r\n<IMG x/>\n \n　雪";
        let body = paragraphs(text, char::is_whitespace);
        let image = "<div class=\"duokan-image-single\"><img class=\"picture-80\" x//></div>";
        assert_eq!(body, format!("<p>a<img x></p>{image}<p>雪</p>"));
    }
}
