use super::{Result, Store, bookshelf};
use crate::api::{books, chapters, progress};
use rusqlite::params;

impl Store {
    pub(super) fn save_progress(&self, args: &[u8]) -> Result<usize> {
        #[derive(serde::Deserialize)]
        struct Progress(
            String,
            String,
            i32,
            String,
            i32,
            i32,
            i64,
            #[serde(default)] Option<i32>,
        );
        let Progress(url, source, kind, chapter, index, pos, time, duration) =
            serde_json::from_slice(args)?;
        let (title, track): (String, bool) = self.db.query_row(
            "SELECT title, isVolume=0 AND [start] IS NULL FROM chapters WHERE bookUrl=? AND [index]=? AND url=?",
            params![url, index, chapter],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        let queries = &self.catalog.queries;
        let count = self.db.execute(
            &queries["Book.saveReaderProgress"],
            params![time, index, pos, title, url, source, kind & 504, chapter],
        )?;
        if count != 1 {
            return Err("阅读进度或目录已变更".into());
        }
        // The same column stores byte offsets for text files. Only online audio
        // tracks can supply a duration, in the transaction that saved progress.
        if let Some(ms) = duration {
            if !track || kind & books::MEDIA_AND_LOCAL != books::source_type(1, false) || ms <= 0 {
                return Err("音频章节或时长无效".into());
            }
            if self.db.execute(
                &queries["BookChapter.setAudioDuration"],
                params![ms, url, index, chapter, ms],
            )? != 1
            {
                return Err("音频章节已变更".into());
            }
        }
        Ok(count)
    }

    pub(super) fn book_simulation(&self, args: &[u8]) -> Result<usize> {
        #[derive(serde::Deserialize)]
        struct Form {
            book: [String; 4],
            config: Option<String>,
            enabled: bool,
            date: bookshelf::Day,
            start: Option<i32>,
            daily: Option<i32>,
        }
        let Form {
            book: [url, origin, name, author],
            config,
            enabled,
            date: (year, month, day),
            start,
            daily,
        } = serde_json::from_slice(args)?;
        if !(1..=9999).contains(&year)
            || !(1..=12).contains(&month)
            || !(1..=chapters::month_length(year, month)).contains(&day)
            || [start, daily]
                .into_iter()
                .flatten()
                .any(|n| !(0..=99999).contains(&n))
        {
            return Err("模拟追读日期或章数无效".into());
        }
        let (kind, total): (i32, i32) = self.db.query_row(
            "SELECT type,totalChapterNum FROM books WHERE bookUrl=? AND readConfig IS ?",
            params![url, config],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        let step = self.rows_per_chapter(&origin, &url)?;
        let total = total.saturating_add(step - 1) / step;
        let [first, count] =
            chapters::chapter_options(true, start.unwrap_or(-1), daily.unwrap_or(-1), total);
        let changed = self.db.execute(
            &self.catalog.queries["Book.setSimulation"],
            params![
                url,
                origin,
                name,
                author,
                books::is_local(kind, &origin),
                first,
                count,
                year,
                month,
                day,
                enabled.to_string()
            ],
        )?;
        if changed != 1 {
            return Err("书籍已变更，请重新打开".into());
        }
        Ok(changed)
    }

    pub(super) fn pending_progress(&self, args: &[u8]) -> Result<Vec<u8>> {
        let files: Vec<(String, i64)> = serde_json::from_slice(args)?;
        let newer = progress::downloads(
            files
                .into_iter()
                .map(|(name, time)| (name.encode_utf16().collect(), time))
                .collect(),
        );
        let mut stmt = self.db.prepare_cached(&self.catalog.queries["Book.all"])?;
        let mut out = vec![b'['];
        serde_json::to_writer(&mut out, &stmt.column_names().collect::<Vec<_>>())?;
        let mut rows = stmt.query([])?;
        while let Some(book) = rows.next()? {
            let name = book.get_ref("name")?.as_str()?;
            let author = book.get_ref("author")?.as_str()?;
            let key = progress::file_name(
                &name.encode_utf16().collect::<Vec<_>>(),
                &author.encode_utf16().collect::<Vec<_>>(),
            );
            if newer(&key, book.get("syncTime")?) {
                Self::append_row(&mut out, book)?;
            }
        }
        out.push(b']');
        Ok(out)
    }

    pub(super) fn audio_chapter(&self, input: &[u8]) -> Result<Vec<u8>> {
        let (url, start, limit): (String, i32, i32) = serde_json::from_slice(input)?;
        if !(0..limit).contains(&start) {
            return Err("目录已变更".into());
        }
        let mut stmt = self.db.prepare_cached(
            &self.catalog.queries["BookChapter.getChapterListByBookUrlAndStartAndEnd"],
        )?;
        let mut rows = stmt.query(params![url, start, limit - 1])?;
        for index in start..limit {
            let row = rows.next()?.ok_or("目录已变更")?;
            if row.get::<_, i32>("index")? != index {
                return Err("目录已变更".into());
            }
            if !row.get::<_, bool>("isVolume")? {
                let mut out = Vec::new();
                Self::append_record(&mut out, row)?;
                return Ok(out);
            }
        }
        Err("当前分卷没有音频章节".into())
    }

    pub(super) fn reader(&self, mode: &str, args: &[u8]) -> Result<Vec<u8>> {
        let (url, active, today): (String, Option<i32>, bookshelf::Day) =
            serde_json::from_slice(args)?;
        let query = match mode {
            "text" if url.is_empty() => "Book.lastReadBook",
            "manga" if url.is_empty() => "Book.lastManga",
            "text" | "audio" | "manga" | "cache" => "Book.getBook",
            _ => return Err("Invalid reader".into()),
        };
        // Keep the book cursor open so all reads share one SQLite snapshot, including
        // when this call runs inside an existing transaction.
        let mut stmt = self.db.prepare_cached(&self.catalog.queries[query])?;
        let mut rows = if query == "Book.getBook" {
            stmt.query([url])?
        } else {
            stmt.query([])?
        };
        let Some(book) = rows.next()? else {
            return Ok(b"[]".to_vec());
        };
        let key = book.get_ref("bookUrl")?.as_str()?;
        let origin = book.get_ref("origin")?.as_str()?;
        let saved = book.get::<_, i32>("durChapterIndex")?;
        let count = self
            .db
            .prepare_cached(&self.catalog.queries["BookChapter.getChapterCount"])?
            .query_row([key], |r| r.get::<_, i32>(0))?;
        let mut visible = bookshelf::visible(
            book.get("totalChapterNum")?,
            count,
            book.get_ref("readConfig")?.as_str_or_null()?,
            today,
            self.rows_per_chapter(origin, key)?,
        );
        let mut position = book.get::<_, i32>("durChapterPos")?.max(0);
        let requested = if mode == "audio" {
            active.unwrap_or(saved)
        } else {
            saved
        };
        let simulated = matches!(mode, "text" | "manga" | "audio");
        let limit = if simulated {
            visible = visible.clamp(0, count);
            visible
        } else {
            count
        };
        let index = requested.clamp(0, (limit - 1).max(0));
        if simulated && index != saved {
            position = 0;
        }
        let mut out = format!("[{count},{index},{visible},{position},").into_bytes();
        Self::append_record(&mut out, book)?;
        out.push(b',');
        if matches!(mode, "text" | "cache") && books::is_local(book.get("type")?, origin) {
            out.extend_from_slice(b"null");
        } else {
            let mut source = self
                .db
                .prepare_cached(&self.catalog.queries["BookSource.getBookSource"])?;
            out.extend(Self::read_rows(&mut source, [origin], true)?);
        }
        if matches!(mode, "audio" | "text") {
            let mut chapter = self
                .db
                .prepare_cached(&self.catalog.queries["BookChapter.getChapter"])?;
            out.push(b',');
            // For text, only the originally saved chapter can match an existing layout.
            let lookup = if mode == "text" { saved } else { index };
            out.extend(Self::read_rows(&mut chapter, params![key, lookup], true)?);
        }
        out.push(b']');
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    #[test]
    fn audio_duration_follows_valid_progress_and_never_overwrites_text_ranges() -> Result<()> {
        let mut db = Store::open(":memory:", true, "zh_CN", str::cmp)?;
        db.db.execute_batch(
            "INSERT INTO books(bookUrl,name,origin,type,durChapterTime) VALUES
             ('a','audio','src',32,0),('t','text','loc_book',264,0),('c','comic','src',64,0);
             INSERT INTO chapters(url,title,isVolume,baseUrl,bookUrl,[index],isVip,isPay,[start],[end]) VALUES
             ('track','A',0,'','a',0,0,0,NULL,NULL),('vol','V',1,'','a',1,0,0,NULL,NULL),
             ('chapter','T',0,'','t',0,0,0,64,4096),('page','C',0,'','c',0,0,0,NULL,NULL);",
        )?;
        db.application("progress", br#"["a","src",32,"track",0,100,40,7523]"#)?;
        db.application("progress", br#"["a","src",32,"track",0,201,41]"#)?;
        for invalid in [
            r#"["a","src",32,"track",0,100,38,999]"#,
            r#"["a","src",32,"track",0,100,45,-1]"#,
            r#"["a","src",32,"track",0,100,45,0]"#,
            r#"["a","src",32,"vol",1,0,45,999]"#,
            r#"["a","src",32,"old",0,100,45,999]"#,
            r#"["t","loc_book",264,"chapter",0,100,45,999]"#,
            r#"["t","loc_book",32,"chapter",0,100,45,999]"#,
            r#"["c","src",64,"page",0,100,45,999]"#,
        ] {
            assert!(db.application("progress", invalid.as_bytes()).is_err());
        }
        let saved = |url| {
            db.db.query_row(
                "SELECT b.durChapterTime,b.durChapterPos,c.[end] FROM books b JOIN chapters c
                 ON c.bookUrl=b.bookUrl AND c.[index]=0 WHERE b.bookUrl=?",
                [url],
                |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, i32>(1)?,
                        r.get::<_, Option<i64>>(2)?,
                    ))
                },
            )
        };
        assert_eq!(saved("a")?, (41, 201, Some(7523)));
        assert_eq!(saved("t")?, (0, 0, Some(4096)));
        assert_eq!(saved("c")?, (0, 0, None));
        Ok(())
    }

    #[test]
    fn simulation_checks_book_date_and_fields_and_keeps_other_options() -> Result<()> {
        let mut db = Store::open(":memory:", true, "zh_CN", str::cmp)?;
        db.db.execute(
            r#"INSERT INTO books(bookUrl,name,totalChapterNum,readConfig)
               VALUES('b','book',19,'{"pageAnim":2}')"#,
            [],
        )?;
        let mut input = json!({
            "book":["b","loc_book","book",""],"config":"{\"pageAnim\":2}",
            "enabled":true,"date":[2025,2,29],"daily":null,"start":null
        });
        let save = |db: &mut Store, data: &Value| {
            db.application("bookSimulation", data.to_string().as_bytes())
        };
        assert!(save(&mut db, &input).is_err());
        input["date"] = json!([2024, 2, 29]);
        input["daily"] = json!(100000);
        assert!(save(&mut db, &input).is_err());
        input["daily"] = Value::Null;
        input["book"][2] = json!("stale");
        assert!(save(&mut db, &input).is_err());
        input["book"][2] = json!("book");
        save(&mut db, &input)?;
        assert!(save(&mut db, &input).is_err());
        let config: String = db
            .db
            .query_row("SELECT readConfig FROM books", [], |row| row.get(0))?;
        assert_eq!(
            serde_json::from_str::<Value>(&config)?,
            json!({"pageAnim":2,"readSimulating":true,"startChapter":0,"dailyChapters":19,
                "startDate":{"year":2024,"month":2,"day":29}})
        );
        Ok(())
    }

    #[test]
    fn reader_settings_merge_only_owned_fields_and_reject_stale_engines() -> Result<()> {
        let db = Store::open(":memory:", false, "zh_CN", str::cmp)?;
        db.db.execute(
            "INSERT INTO books(bookUrl,name,readConfig) VALUES ('b','book','null')",
            [],
        )?;
        let q = &db.catalog.queries;
        let speech = |old: Option<&str>, new: Option<&str>| {
            db.db.execute(
                &q["Book.setSpeech"],
                params!["b", "loc_book", "book", "", true, old, new],
            )
        };
        let options = |style: Option<&str>, replace: Option<&str>| {
            db.db.execute(
                &q["Book.setReaderOptions"],
                params!["b", "loc_book", 1, "true", style, replace, i64::MAX],
            )
        };
        assert_eq!(speech(None, Some("voice"))?, 1);
        assert_eq!(speech(None, Some("stale"))?, 0);
        assert_eq!(options(Some("SINGLE"), Some("false"))?, 1);
        assert_eq!(options(Some("SINGLE"), Some("false"))?, 0);
        db.db.execute(
            &q["Book.setSimulation"],
            params![
                "b", "loc_book", "book", "", true, 2, 4, 2026, 12, 27, "true"
            ],
        )?;
        assert_eq!(options(None, None)?, 1);
        let config: String = db
            .db
            .query_row("SELECT readConfig FROM books", [], |r| r.get(0))?;
        assert_eq!(
            serde_json::from_str::<Value>(&config)?,
            json!({
                "pageAnim":1,"reSegment":true,"delTag":i64::MAX,"ttsEngine":"voice",
                "startChapter":2,"dailyChapters":4,"startDate":{"year":2026,"month":12,"day":27},
                "readSimulating":true
            })
        );
        assert_eq!(speech(Some("voice"), None)?, 1);
        assert_eq!(speech(Some("voice"), None)?, 0);
        Ok(())
    }

    #[test]
    fn pending_progress_filters_duplicates_and_preserves_shelf_order() -> Result<()> {
        let mut db = Store::open(":memory:", false, "zh_CN", str::cmp)?;
        db.db.execute_batch(
            "INSERT INTO books(bookUrl,name,author,syncTime) VALUES
            ('a','雪 /','甲',1),('b','book','b',2),('c','third','c',3),('d','missing','d',0)",
        )?;
        let input =
            r#"[["third_c.json",4],["book_b.json",9],["雪%20__甲.json",2],["book_b.json",2]]"#;
        let rows: Value =
            serde_json::from_slice(&db.call("pendingProgress", "", input.as_bytes())?)?;
        assert_eq!(rows.as_array().unwrap().len(), 3);
        assert_eq!(rows[1][0], "a");
        assert_eq!(rows[2][0], "c");
        Ok(())
    }

    #[test]
    fn cache_identity_handles_previews_and_local_offsets() -> Result<()> {
        let db = Store::open(":memory:", false, "zh_CN", str::cmp)?;
        let current =
            |key: &str, title: &str, local: bool, start: Option<i64>, end: Option<i64>| {
                db.db.query_row(
                    &db.catalog.queries["BookChapter.cacheCurrent"],
                    params!["b", 0, key, title, local, start, end, local],
                    |r| r.get::<_, bool>(0),
                )
            };
        assert!(current("one", "title", false, None, None)?);
        assert!(!current("one", "title", true, None, None)?);
        db.db
            .execute("INSERT INTO books(bookUrl,name) VALUES ('b','book')", [])?;
        assert!(current("one", "title", true, None, None)?);
        db.db.execute(
            "INSERT INTO chapters(url,title,isVolume,baseUrl,bookUrl,[index],isVip,isPay)
            VALUES ('one','title',0,'','b',0,0,0)",
            [],
        )?;
        assert!(current("one", "title", true, None, None)?);
        assert!(!current("one", "renamed", false, None, None)?);
        assert!(!current("other", "title", false, None, None)?);
        db.db.execute("UPDATE chapters SET [start]=3,[end]=8", [])?;
        assert!(current("one", "title", true, Some(3), Some(8))?);
        assert!(!current("one", "title", true, None, Some(8))?);
        assert!(!current("one", "title", true, Some(3), Some(9))?);
        assert!(current("one", "title", false, None, None)?);
        Ok(())
    }

    #[test]
    fn audio_skips_only_contiguous_volumes_in_the_visible_range() -> Result<()> {
        let mut db = Store::open(":memory:", false, "zh_CN", str::cmp)?;
        db.db.execute_batch("INSERT INTO books(bookUrl,name,origin) VALUES ('b','book','src');
            INSERT INTO chapters(url,title,isVolume,baseUrl,bookUrl,[index],isVip,isPay)
            VALUES ('intro','I',1,'','b',0,0,0),('part','II',1,'','b',1,0,0),('one','雪',0,'','b',2,0,0)")?;
        let data: Value = serde_json::from_slice(&db.call("audioChapter", "", br#"["b",0,3]"#)?)?;
        assert_eq!(data[1][0], "one");
        assert_eq!(
            db.call("audioChapter", "", br#"["b",0,2]"#)
                .unwrap_err()
                .to_string(),
            "当前分卷没有音频章节"
        );
        db.db.execute("DELETE FROM chapters WHERE url='part'", [])?;
        assert_eq!(
            db.call("audioChapter", "", br#"["b",0,3]"#)
                .unwrap_err()
                .to_string(),
            "目录已变更"
        );
        let next = |index| {
            db.db.query_row(
                &db.catalog.queries["BookChapter.nextUrl"],
                params!["b", index],
                |r| r.get::<_, String>(0),
            )
        };
        assert_eq!(next(1)?, "intro");
        assert_eq!(next(2)?, "one");
        let checked = |title: &str, local: bool| {
            db.db.query_row(
                &db.catalog.queries["BookChapter.checked"],
                params![
                    "b",
                    "src",
                    "book",
                    "",
                    local,
                    2,
                    "one",
                    title,
                    None::<i64>,
                    None::<i64>
                ],
                |r| r.get::<_, i32>(0),
            )
        };
        assert_eq!(checked("雪", false)?, 1);
        assert_eq!(checked("I", false)?, 0);
        assert!(checked("雪", true).is_err());
        db.db
            .execute("UPDATE chapters SET [start]=0 WHERE url='one'", [])?;
        assert_eq!(checked("雪", false)?, 0);
        db.db.execute("DELETE FROM chapters WHERE url='one'", [])?;
        assert_eq!(checked("雪", false)?, -1);
        Ok(())
    }

    #[test]
    fn media_requires_the_current_book_chapter_and_requested_source() -> Result<()> {
        let db = Store::open(":memory:", false, "zh_CN", str::cmp)?;
        db.db.execute_batch(
            "INSERT INTO books(bookUrl,name,author,origin,type) VALUES ('b','name','a','src',64);
            INSERT INTO chapters(url,title,isVolume,baseUrl,bookUrl,[index],isVip,isPay)
            VALUES ('one','title',0,'','b',0,0,0);",
        )?;
        let current = |kind: i32, key: &str, source: bool, local: bool| -> Result<bool> {
            let mut query = db
                .db
                .prepare_cached(&db.catalog.queries["BookChapter.currentMedia"])?;
            Ok(query.exists(params![
                "b", "src", "name", "a", kind, 0, key, source, local
            ])?)
        };
        assert!(current(64, "one", false, false)?);
        assert!(!current(64, "one", true, false)?);
        assert!(!current(64, "stale", false, false)?);
        assert!(!current(32, "one", false, false)?);
        assert!(!current(320, "one", false, true)?);
        db.db.execute("INSERT INTO book_sources(bookSourceUrl,bookSourceName,bookSourceType,lastUpdateTime,respondTime,weight)
            VALUES ('src','source',0,1,0,0)", [])?;
        assert!(current(64, "one", true, false)?);
        Ok(())
    }

    #[test]
    fn reader_snapshot_preserves_source_chapter_and_resume_rules() -> Result<()> {
        let mut db = Store::open(":memory:", false, "zh_CN", str::cmp)?;
        db.db.execute_batch("INSERT INTO books(bookUrl,name,origin,type,durChapterIndex,durChapterTime) VALUES
            ('雪','雪','src',8,1,100), ('local','local','src',264,0,99), ('online','online','src',64,5,120),
            ('image','image','src',320,0,200), ('sound','sound','src',32,9,122);
            INSERT INTO chapters(url,title,isVolume,baseUrl,bookUrl,[index],isVip,isPay)
            VALUES ('one','甲',0,'','雪',0,0,0), ('two','乙',0,'','雪',1,0,0),
                   ('track','曲',0,'','sound',0,0,0);
            INSERT INTO book_sources(bookSourceUrl,bookSourceName,bookSourceType,lastUpdateTime,respondTime,weight)
            VALUES ('src','来源',0,1,0,0);")?;
        fn load(db: &mut Store, mode: &str, url: &str, index: Option<i32>) -> Result<Value> {
            Ok(serde_json::from_slice(&db.call(
                "reader",
                mode,
                &serde_json::to_vec(&(url, index, (2026, 12, 27)))?,
            )?)?)
        }
        assert_eq!(load(&mut db, "text", "missing", None)?, json!([]));
        let text = load(&mut db, "text", "", None)?;
        assert_eq!(text[0], 2);
        assert_eq!(text[4][1][0], "雪");
        assert_eq!(text[5][1][0], "src");
        assert_eq!(text[6][1][0], "two");
        assert!(load(&mut db, "text", "local", None)?[5].is_null());
        assert_eq!(load(&mut db, "manga", "", None)?[4][1][0], "online");
        assert_eq!(load(&mut db, "audio", "sound", None)?[6][1][0], "track");
        assert_eq!(load(&mut db, "audio", "雪", Some(-1))?[6][1][0], "one");
        db.call("begin", "", &[])?;
        db.db
            .execute("DELETE FROM chapters WHERE bookUrl='雪'", [])?;
        assert_eq!(load(&mut db, "text", "雪", None)?[0], 0);
        db.call("rollback", "", &[])?;
        assert_eq!(load(&mut db, "text", "雪", None)?, text);
        db.db.execute(
            r#"UPDATE books SET durChapterPos=11,totalChapterNum=8,
            readConfig='{"readSimulating":true,"dailyChapters":1}' WHERE bookUrl='雪'"#,
            [],
        )?;
        let limited = load(&mut db, "text", "雪", None)?;
        assert_eq!(limited[1], 0);
        assert_eq!(limited[2], 1);
        assert_eq!(limited[3], 0);
        assert_eq!(limited[6][1][0], "two");
        let comic = load(&mut db, "manga", "雪", None)?;
        assert_eq!(
            &comic.as_array().unwrap()[..4],
            &limited.as_array().unwrap()[..4]
        );
        let audio = load(&mut db, "audio", "雪", Some(1))?;
        assert_eq!(
            &audio.as_array().unwrap()[..4],
            &limited.as_array().unwrap()[..4]
        );
        assert_eq!(audio[6][1][0], "one");
        assert_eq!(load(&mut db, "cache", "雪", None)?[1], 1);
        Ok(())
    }
}
