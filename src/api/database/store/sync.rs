use super::{Result, Store, bookshelf, local};
use crate::api::{
    books,
    progress::{self, Action, BookProgress},
};
use rusqlite::params;
use serde::Deserialize;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Book {
    book_url: String,
    origin: String,
    name: String,
    author: String,
    #[serde(rename = "type")]
    kind: i32,
    sync_time: i64,
    dur_chapter_index: i32,
    dur_chapter_pos: i32,
    dur_chapter_title: Option<String>,
    dur_chapter_time: i64,
    #[serde(default)]
    pdf_title_hidden: bool,
}

#[derive(Clone, Copy, Deserialize, PartialEq)]
#[serde(rename_all = "lowercase")]
enum ReaderDirection {
    Pull,
    Overwrite,
    Sync,
}

impl Store {
    pub(super) fn remote_progress(&self, input: &[u8], preview: bool) -> Result<Vec<u8>> {
        #[derive(Deserialize)]
        struct Request(
            Book,
            Option<String>,
            i64,
            #[serde(default)] Option<bookshelf::Day>,
            #[serde(default)] Option<ReaderDirection>,
        );
        let Request(book, remote, now, reader_day, direction) = serde_json::from_slice(input)?;
        if direction.is_some() && reader_day.is_none() {
            return Err("手动同步缺少阅读日期".into());
        }
        let chapters = self.db.query_row(
            &self.catalog.queries["BookChapter.getChapterCount"],
            [&book.book_url],
            |r| r.get::<_, i32>(0),
        )?;
        let local = (book.dur_chapter_index, book.dur_chapter_pos);
        if local.0 < 0 || local.0 >= chapters || local.1 < 0 {
            return Err("本地阅读进度超出目录".into());
        }
        let units = |s: &str| s.encode_utf16().collect::<Vec<_>>();
        // An upgraded Android directory may already be in ten-page chapters.
        let pdf = book.origin == "loc_book"
            && book.book_url.to_ascii_lowercase().ends_with(".pdf")
            && self
                .db
                .prepare_cached(
                    "SELECT 1 FROM chapters WHERE bookUrl=? AND [index]=0 AND title='第 1 页'",
                )?
                .exists([&book.book_url])?;
        let mut remote = remote
            .map(|text| BookProgress::decode(&units(&text)).ok_or("远程阅读进度无效"))
            .transpose()?;
        let chapter_title = |row: &BookProgress<Vec<u16>>| -> Result<String> {
            let title: String = self.db.query_row(
                "SELECT title FROM chapters WHERE bookUrl=? AND [index]=?",
                (&book.book_url, row.dur_chapter_index),
                |r| r.get(0),
            )?;
            if row
                .dur_chapter_title
                .as_ref()
                .is_some_and(|old| !old.is_empty() && old != &units(&title))
            {
                return Err("章节标题不匹配，请先更新目录".into());
            }
            Ok(title)
        };
        if let Some(row) = &mut remote {
            if row.name != units(&book.name) || row.author != units(&book.author) {
                return Err("远端书名或作者不匹配".into());
            }
            if row.dur_chapter_index < 0
                || row.dur_chapter_index >= chapters
                || row.dur_chapter_pos < 0
            {
                return Err("远程阅读进度超出目录".into());
            }
            if pdf {
                let title = row
                    .dur_chapter_title
                    .as_deref()
                    .map(String::from_utf16)
                    .transpose()?;
                // Earlier Flutter uploads used physical pages at position zero.
                if row.dur_chapter_pos != 0
                    && !title.as_deref().is_some_and(|s| s.starts_with("分段_"))
                {
                    return Err("无法确认远端 PDF 进度对应的页码".into());
                }
                let page = local::pdf_progress(
                    chapters as usize,
                    row.dur_chapter_index as usize,
                    title.as_deref(),
                    row.dur_chapter_pos as usize,
                    book.pdf_title_hidden,
                )?;
                row.dur_chapter_index = page as i32;
                row.dur_chapter_pos = 0;
                row.dur_chapter_title = Some(units(&format!("第 {} 页", page + 1)));
            }
            if matches!(
                direction,
                Some(ReaderDirection::Overwrite | ReaderDirection::Sync)
            ) {
                chapter_title(row)?;
            }
        }
        let position = remote
            .as_ref()
            .map(|r| (r.dur_chapter_index, r.dur_chapter_pos));
        // Reader menu commands are directional. Neither a missing download nor
        // a server position ahead of the reader may silently reverse the action.
        let decision = match (direction, position) {
            (Some(ReaderDirection::Pull), None) => return Ok(br#"["missing"]"#.to_vec()),
            (Some(ReaderDirection::Pull), Some(other)) if other != local => Action::Notify,
            (Some(ReaderDirection::Overwrite), _) => Action::Upload,
            _ => progress::decide(0, position, local, chapters),
        };
        if decision == Action::Upload {
            if direction != Some(ReaderDirection::Overwrite)
                && remote.is_some_and(|r| r.dur_chapter_time > book.dur_chapter_time)
            {
                return Err("远端记录时间较新，未覆盖".into());
            }
            let mut data = BookProgress {
                name: units(&book.name),
                author: units(&book.author),
                dur_chapter_index: local.0,
                dur_chapter_pos: local.1,
                dur_chapter_time: book.dur_chapter_time,
                dur_chapter_title: book.dur_chapter_title.as_deref().map(units),
            };
            if pdf {
                let (chapter, title, pos) =
                    local::android_pdf_progress(local.0 as usize, book.pdf_title_hidden);
                data.dur_chapter_index = chapter as i32;
                data.dur_chapter_title = Some(units(&title));
                data.dur_chapter_pos = pos as i32;
            }
            let text = data.upload_json(false).ok_or("无法导出阅读进度")?;
            return Ok(serde_json::to_vec(&("upload", text))?);
        }
        if decision == Action::Notify {
            let row = remote.ok_or("远程进度缺失")?;
            if let Some(today) = reader_day {
                let visible = self.db.query_row(
                    "SELECT totalChapterNum, readConfig FROM books WHERE bookUrl=?",
                    [&book.book_url],
                    |r| {
                        Ok(bookshelf::visible(
                            r.get(0)?,
                            chapters,
                            r.get_ref(1)?.as_str_or_null()?,
                            today,
                        ))
                    },
                )?;
                if row.dur_chapter_index >= visible {
                    return Ok(br#"["hidden"]"#.to_vec());
                }
            }
            let older = local != (0, 0) && row.dur_chapter_time < book.dur_chapter_time;
            if older && direction.is_none() {
                return Err("本地记录时间较新，未覆盖".into());
            }
            let title = chapter_title(&row)?;
            if preview {
                if let Some(direction) = direction {
                    return Ok(serde_json::to_vec(&(
                        "download",
                        title,
                        row.dur_chapter_pos,
                        direction == ReaderDirection::Sync
                            || (row.dur_chapter_index, row.dur_chapter_pos) < local
                            || older,
                    ))?);
                }
                return Ok(serde_json::to_vec(&(
                    "download",
                    title,
                    row.dur_chapter_pos,
                ))?);
            }
            let count = self.db.execute(
                &self.catalog.queries["Book.applyDownloadedProgress"],
                params![
                    row.dur_chapter_index,
                    row.dur_chapter_pos,
                    title,
                    row.dur_chapter_time,
                    now,
                    book.book_url,
                    book.origin,
                    book.name,
                    book.author,
                    books::is_local(book.kind, &book.origin),
                    book.sync_time,
                    local.0,
                    local.1,
                    book.dur_chapter_title,
                    book.dur_chapter_time
                ],
            )?;
            if count != 1 {
                return Err("阅读进度已变更，请重新同步".into());
            }
            return Ok(br#"["download"]"#.to_vec());
        }
        if preview {
            return Ok(br#"["equal"]"#.to_vec());
        }
        let count = self.db.execute(
            &self.catalog.queries["Book.markProgressSynced"],
            params![
                now,
                book.book_url,
                book.origin,
                book.name,
                book.author,
                book.dur_chapter_title,
                local.0,
                local.1,
                book.dur_chapter_time
            ],
        )?;
        if count != 1 {
            return Err("阅读进度已变更，请重新同步".into());
        }
        Ok(br#"["equal"]"#.to_vec())
    }
}

#[test]
fn pdf_sync_round_trips_heading_offsets_and_rejects_pages_outside_the_chapter() -> Result<()> {
    for hidden in [false, true] {
        for page in 0..103 {
            let (chapter, title, pos) = local::android_pdf_progress(page, hidden);
            assert_eq!(
                local::pdf_progress(103, chapter, Some(&title), pos, hidden)?,
                page
            );
        }
        let (_, title, pos) = local::android_pdf_progress(102, hidden);
        assert_eq!(pos, if hidden { 4 } else { 10 });
        assert_eq!(
            local::pdf_progress(103, 10, Some(&title), pos + 1, hidden)?,
            102
        );
        assert!(local::pdf_progress(103, 10, Some(&title), pos + 2, hidden).is_err());
        assert!(local::pdf_progress(103, 9, Some(&title), pos, hidden).is_err());
        assert!(local::pdf_progress(103, 0, Some("分段_0"), 25, hidden).is_err());
        assert_eq!(local::pdf_progress(103, 8, Some("第 9 页"), 0, hidden)?, 8);
    }
    Ok(())
}

#[test]
fn preview_does_not_change_the_chapter_or_sync_timestamp() -> Result<()> {
    let mut store = Store::open(":memory:", true, "zh_CN", str::cmp)?;
    store.db.execute_batch(
        "INSERT INTO books(bookUrl,origin,name) VALUES('b','s','test');
        INSERT INTO chapters(bookUrl,[index],url,baseUrl,title,isVolume,isVip,isPay)
        VALUES ('b',0,'a','','first',0,0,0), ('b',1,'b','','second',0,0,0);",
    )?;
    let book = serde_json::json!({"bookUrl":"b","origin":"s","name":"test","author":"","type":0,
        "syncTime":0,"durChapterIndex":0,"durChapterPos":0,"durChapterTime":0});
    let remote = serde_json::json!({"name":"test","author":"","durChapterIndex":1,"durChapterPos":8,
        "durChapterTime":100,"durChapterTitle":"second"});
    let input = serde_json::to_vec(&(&book, remote.to_string(), 200))?;
    assert_eq!(
        store.application("previewProgress", &input)?,
        r#"[["download","second",8],[]]"#
    );
    store.db.execute(
        r#"UPDATE books SET totalChapterNum=2,readConfig='{"readSimulating":true,"dailyChapters":1}'"#,
        [],
    )?;
    let limited = serde_json::to_vec(&(book, remote.to_string(), 200, [2026, 12, 29]))?;
    assert_eq!(
        store.application("previewProgress", &limited)?,
        r#"[["hidden"],[]]"#
    );
    assert_eq!(store.remote_progress(&limited, false)?, br#"["hidden"]"#);
    assert_eq!(
        store.application("previewProgress", &input)?,
        r#"[["download","second",8],[]]"#
    );
    assert_eq!(
        store
            .db
            .query_row("SELECT durChapterIndex,syncTime FROM books", [], |r| Ok((
                r.get::<_, i32>(0)?,
                r.get::<_, i64>(1)?
            )))?,
        (0, 0)
    );
    Ok(())
}

#[test]
fn reader_progress_only_moves_in_the_selected_direction_and_rechecks_the_book() -> Result<()> {
    let store = Store::open(":memory:", true, "zh_CN", str::cmp)?;
    store.db.execute_batch(
        "INSERT INTO books(bookUrl,origin,name,totalChapterNum,durChapterIndex,durChapterPos,durChapterTime)
        VALUES('b','s','test',2,1,12,300);
        INSERT INTO chapters(bookUrl,[index],url,baseUrl,title,isVolume,isVip,isPay)
        VALUES ('b',0,'a','','first',0,0,0), ('b',1,'b','','second',0,0,0);",
    )?;
    let book = serde_json::json!({"bookUrl":"b","origin":"s","name":"test","author":"","type":0,
        "syncTime":0,"durChapterIndex":1,"durChapterPos":12,"durChapterTime":300});
    let remote = |index: i32, title: &str, pos: i32, time: i64| {
        serde_json::json!({"name":"test","author":"","durChapterIndex":index,"durChapterPos":pos,
            "durChapterTime":time,"durChapterTitle":title})
        .to_string()
    };
    let request = |value: Option<String>, direction: &str| {
        serde_json::to_vec(&(&book, value, 400, [2026, 12, 30], direction))
    };
    let pull = request(Some(remote(0, "first", 7, 100)), "pull")?;
    assert_eq!(
        store.remote_progress(&pull, true)?,
        br#"["download","first",7,true]"#
    );
    assert_eq!(
        store.remote_progress(&request(None, "pull")?, false)?,
        br#"["missing"]"#
    );
    let newer = remote(1, "second", 24, 600);
    assert_eq!(
        store.remote_progress(&request(Some(newer.clone()), "sync")?, true)?,
        br#"["download","second",24,true]"#
    );
    assert!(
        store
            .remote_progress(&request(Some(remote(0, "first", 0, 600)), "sync")?, true)
            .is_err()
    );
    assert_eq!(
        store.remote_progress(&request(Some(newer.clone()), "pull")?, true)?,
        br#"["download","second",24,false]"#
    );
    let upload = store.remote_progress(&request(Some(newer), "overwrite")?, true)?;
    let (action, body): (String, String) = serde_json::from_slice(&upload)?;
    assert_eq!(action, "upload");
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&body)?["durChapterPos"],
        12
    );
    for mode in ["pull", "overwrite", "sync"] {
        let wrong = request(Some(remote(0, "wrong", 0, 0)), mode)?;
        assert!(store.remote_progress(&wrong, true).is_err());
    }
    assert_eq!(store.remote_progress(&pull, false)?, br#"["download"]"#);
    assert!(store.remote_progress(&pull, false).is_err());
    assert_eq!(
        store.db.query_row(
            "SELECT durChapterIndex,durChapterPos,syncTime FROM books",
            [],
            |r| Ok((
                r.get::<_, i32>(0)?,
                r.get::<_, i32>(1)?,
                r.get::<_, i64>(2)?
            ))
        )?,
        (0, 7, 400)
    );
    Ok(())
}
