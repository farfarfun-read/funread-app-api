use super::{Result, Store, bookshelf};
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
}

impl Store {
    pub(super) fn remote_progress(&self, input: &[u8], preview: bool) -> Result<Vec<u8>> {
        #[derive(Deserialize)]
        struct Request(
            Book,
            Option<String>,
            i64,
            #[serde(default)] Option<bookshelf::Day>,
        );
        let Request(book, remote, now, reader_day) = serde_json::from_slice(input)?;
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
        let remote = remote
            .map(|text| BookProgress::decode(&units(&text)).ok_or("远程阅读进度无效"))
            .transpose()?;
        let position = remote
            .as_ref()
            .map(|r| (r.dur_chapter_index, r.dur_chapter_pos));
        if let Some(row) = &remote {
            if row.name != units(&book.name) || row.author != units(&book.author) {
                return Err("远端书名或作者不匹配".into());
            }
            if row.dur_chapter_index < 0
                || row.dur_chapter_index >= chapters
                || row.dur_chapter_pos < 0
            {
                return Err("远程阅读进度超出目录".into());
            }
        }
        let decision = progress::decide(0, position, local, chapters);
        if decision == Action::Upload {
            if remote.is_some_and(|r| r.dur_chapter_time > book.dur_chapter_time) {
                return Err("远端记录时间较新，未覆盖".into());
            }
            let data = BookProgress {
                name: units(&book.name),
                author: units(&book.author),
                dur_chapter_index: local.0,
                dur_chapter_pos: local.1,
                dur_chapter_time: book.dur_chapter_time,
                dur_chapter_title: book.dur_chapter_title.as_deref().map(units),
            };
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
            if local != (0, 0) && row.dur_chapter_time < book.dur_chapter_time {
                return Err("本地记录时间较新，未覆盖".into());
            }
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
            if preview {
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
