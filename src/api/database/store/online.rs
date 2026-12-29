use super::{Result, Store, arguments};
use crate::api::{books, chapters};
use rusqlite::{OptionalExtension, params, params_from_iter};
use serde::Deserialize;
use serde_json::Value;
use std::collections::{HashMap, HashSet};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct OnlineBook {
    book_url: String,
    toc_url: String,
    origin: String,
    name: String,
    author: String,
    intro: Option<String>,
    cover_url: Option<String>,
    kind: Option<String>,
    word_count: Option<String>,
    variable: Option<String>,
}

#[derive(Deserialize)]
struct Chapter {
    url: String,
    title: String,
    volume: bool,
    vip: bool,
    pay: bool,
}

impl Store {
    pub(super) fn import_sources(&self, input: &[u8]) -> Result<usize> {
        let (rss, replace, now, sources): (bool, bool, i64, Vec<Value>) =
            serde_json::from_slice(input)?;
        let (table, key, name) = if rss {
            ("rssSources", "sourceUrl", "sourceName")
        } else {
            ("book_sources", "bookSourceUrl", "bookSourceName")
        };
        let fields = self.db.prepare(&format!("SELECT * FROM {table} LIMIT 0"))?;
        let columns: Vec<_> = fields.column_names().collect();
        let mut sql = self.catalog.queries[&format!("{table}.insert")].clone();
        if !replace {
            sql = sql.replacen("OR REPLACE", "OR IGNORE", 1);
        }
        let mut insert = self.db.prepare_cached(&sql)?;
        let mut seen = HashSet::new();
        let mut changed = 0;
        for row in &sources {
            let url = row[key].as_str().ok_or("缺少来源地址")?;
            if url.trim().is_empty()
                || url == "loc_book"
                || !seen.insert(url)
                || row[name].as_str().is_none_or(|s| s.trim().is_empty())
            {
                return Err("来源名称或地址无效，或地址重复".into());
            }
            let mut values = Vec::with_capacity(columns.len());
            for &field in &columns {
                let raw = &row[field];
                let value = match field {
                    "enabled" | "enabledExplore" | "enableJs" | "loadWithBaseUrl" | "singleUrl"
                    | "enabledCookieJar" => {
                        let default = field != "singleUrl";
                        match raw {
                            Value::Null => default.into(),
                            Value::Bool(_) => raw.clone(),
                            _ if *raw == 0 || *raw == 1 => raw.clone(),
                            _ => return Err(format!("无效开关 {field}").into()),
                        }
                    }
                    "respondTime" if raw.is_null() => 180000.into(),
                    "lastUpdateTime" => now.into(),
                    "customOrder" | "bookSourceType" | "weight" | "respondTime"
                    | "articleStyle" => {
                        if raw.is_null() {
                            0.into()
                        } else {
                            raw.as_i64().ok_or("来源数值无效")?.into()
                        }
                    }
                    "sourceIcon" if raw.is_null() => "".into(),
                    _ if raw.is_object() || raw.is_array() => serde_json::to_string(raw)?.into(),
                    _ => raw.clone(),
                };
                values.push(value);
            }
            changed += insert.execute(params_from_iter(arguments(values)?))?;
        }
        Ok(changed)
    }

    pub(super) fn cache_candidates(&self, input: &[u8]) -> Result<usize> {
        let (origin, revision, name, now, rows): (String, i64, String, i64, Vec<Value>) =
            serde_json::from_slice(input)?;
        if name.trim().is_empty() || now < revision {
            return Err("无效的换源结果".into());
        }
        let (label, kind, order): (String, i32, i32) = self.db.query_row(
            "SELECT bookSourceName,bookSourceType,customOrder FROM book_sources
             WHERE bookSourceUrl=? AND lastUpdateTime=? AND enabled=1",
            (&origin, revision),
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?;
        self.db.execute(
            "DELETE FROM searchBooks WHERE origin=? AND name=? AND time<=?",
            (&origin, &name, now),
        )?;
        // Persist only display fields. Source sessions and book variables belong to their owners.
        let mut insert = self.db.prepare_cached(
            "INSERT INTO searchBooks(bookUrl,origin,originName,type,name,author,tocUrl,time,originOrder,
             intro,coverUrl,kind,wordCount,latestChapterTitle,chapterWordCountText,chapterWordCount,respondTime)
             VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?) ON CONFLICT(bookUrl) DO NOTHING",
        )?;
        let mut count = 0;
        for row in rows {
            if row["origin"] != origin || row["name"] != name {
                return Err("书源或书名不匹配".into());
            }
            let url = row["bookUrl"]
                .as_str()
                .filter(|u| !u.trim().is_empty())
                .ok_or("缺少书籍地址")?;
            count += insert.execute(params![
                url,
                origin,
                label,
                kind,
                name,
                row["author"].as_str().unwrap_or_default(),
                row["tocUrl"].as_str().unwrap_or_default(),
                now,
                order,
                row["intro"].as_str(),
                row["coverUrl"].as_str(),
                row["kind"].as_str(),
                row["wordCount"].as_str(),
                row["latestChapterTitle"].as_str(),
                row["chapterWordCountText"].as_str(),
                row["chapterWordCount"].as_i64().unwrap_or(-1),
                row["respondTime"].as_i64().unwrap_or(-1),
            ])?;
        }
        Ok(count)
    }

    pub(super) fn online_book(&self, action: &str, input: &[u8]) -> Result<usize> {
        let (book, mut entries, source_time, previous, now): (
            OnlineBook,
            Vec<Chapter>,
            i64,
            Value,
            i64,
        ) = serde_json::from_slice(input)?;
        let url = &book.book_url;
        if entries.is_empty()
            || book.name.trim().is_empty()
            || url.is_empty()
            || book.origin == "loc_book"
        {
            return Err("书名、书籍地址或目录无效".into());
        }
        let (origin_name, source_type): (String, i32) = self.db.query_row(
            "SELECT bookSourceName,bookSourceType FROM book_sources WHERE bookSourceUrl=? AND lastUpdateTime=? AND enabled=1",
            (&book.origin,source_time), |row| Ok((row.get(0)?, row.get(1)?)))?;
        let kind = match source_type {
            0 => 8,
            1 => 32,
            2 => 64,
            _ => return Err("该书源提供文件下载，请使用本地导入".into()),
        };
        if action == "previewOnline" && !previous.is_null() {
            return Err("试读不能覆盖已有书籍".into());
        }
        if action == "switchOnline" {
            #[derive(Deserialize)]
            struct Previous(
                String,
                String,
                String,
                String,
                i64,
                #[serde(default)] bool,
                #[serde(default)] bool,
            );
            let Previous(old, origin, name, author, time, discard_edits, change_type) =
                serde_json::from_value(previous)?;
            if old == *url || name != book.name {
                return Err("请选择同名的其他版本".into());
            }
            let (index, title, total, original): (i32, Option<String>, i32, i32) = self.db.query_row(
                "SELECT durChapterIndex,durChapterTitle,totalChapterNum,type FROM books
                 WHERE bookUrl=? AND origin=? AND name=? AND author=? AND lastCheckTime=? AND (type & 256)=0",
                params![old, origin, name, author, time], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
                .optional()?.ok_or("原书已变更，请重新打开")?;
            if original & books::MEDIA_AND_LOCAL != kind && !change_type {
                return Err("书籍类型不一样，请确认换源".into());
            }
            if self
                .db
                .prepare_cached(
                    "SELECT 1 FROM books WHERE bookUrl!=? AND (bookUrl=? OR (name=? AND author=?))",
                )?
                .exists(params![old, url, name, book.author])?
            {
                return Err("目标书籍已在书架中".into());
            }
            if !discard_edits && self.has_chapter_edits(&old)? {
                return Err("本书已有本地修改，请确认后再换源".into());
            }
            if self.reversed_toc(&old)? {
                entries.reverse();
            }
            let titles: Vec<_> = entries.iter().map(|c| c.title.as_str()).collect();
            let position = chapters::source_chapter(
                index,
                total,
                title.as_deref().unwrap_or_default(),
                &titles,
                false,
            )
            .ok_or("新书源目录无效")?;
            let mut marks=self.db.prepare_cached("SELECT time,chapterIndex,chapterName FROM bookmarks WHERE bookName=? AND bookAuthor=?")?;
            let saved = marks
                .query_map((&name, &author), |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, i32>(1)?,
                        r.get::<_, String>(2)?,
                    ))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            for (stamp, index, title) in saved {
                let dest = chapters::source_chapter(index, total, &title, &titles, true)
                    .ok_or("新书源缺少书签对应章节，已保留原书")?;
                self.db.execute(
                    "UPDATE bookmarks SET chapterIndex=?,chapterName=?,bookAuthor=? WHERE time=?",
                    params![dest, titles[dest], book.author, stamp],
                )?;
            }
            self.clear_text(&old)?;
            self.remove_chapter_edits(&old)?;
            self.db
                .execute("DELETE FROM chapters WHERE bookUrl=?", [&old])?;
            self.db.execute("UPDATE books SET bookUrl=?,origin=?,originName=?,tocUrl=?,intro=?,coverUrl=?,type=?,author=?,
                totalChapterNum=?,durChapterIndex=?,durChapterTitle=?,latestChapterTitle=?,lastCheckTime=?,latestChapterTime=?,lastCheckCount=0,kind=?,wordCount=?,
                variable=CASE WHEN origin=? THEN variable ELSE NULL END WHERE bookUrl=?",
                params![url,book.origin,origin_name,book.toc_url,book.intro,book.cover_url,kind | (original & books::TEMPORARY),book.author,entries.len(),position,entries[position].title,entries.last().map(|c|&c.title),now,now,book.kind,book.word_count,book.origin,old])?;
        } else if let Some(old) = previous.as_i64() {
            if self.reversed_toc(url)? {
                entries.reverse();
            }
            if action == "autoRefresh"
                && !self
                    .db
                    .prepare_cached("SELECT 1 FROM books WHERE bookUrl=? AND canUpdate=1")?
                    .exists([url])?
            {
                return Err("已关闭更新".into());
            }
            let saved = self.db.query_row(
                "SELECT c.url,b.durChapterIndex FROM books b LEFT JOIN chapters c ON b.bookUrl=c.bookUrl
                AND b.durChapterIndex=c.[index] WHERE b.bookUrl=? AND origin=? AND lastCheckTime=? AND (type & 504)=?",
                params![url, book.origin, old, kind],
                |r| Ok((r.get::<_, Option<String>>(0)?, r.get::<_, usize>(1)?)))
                .optional()?.ok_or("书籍已变更，请重新打开")?;
            let by_url: HashMap<_, _> = entries
                .iter()
                .enumerate()
                .map(|(i, chapter)| (chapter.url.as_str(), i))
                .collect();
            let position = match saved.0 {
                Some(key) => *by_url
                    .get(key.as_str())
                    .ok_or("新目录没有当前阅读章节，已保留原目录")?,
                None => saved.1.min(entries.len() - 1),
            };
            // A new chapter at the front of a reversed directory shifts every bookmark.
            let mut marks = self.db.prepare_cached(
                "SELECT m.time,c.url FROM books b JOIN bookmarks m ON b.name=m.bookName AND b.author=m.bookAuthor
                 JOIN chapters c ON c.bookUrl=b.bookUrl AND c.[index]=m.chapterIndex WHERE b.bookUrl=?",
            )?;
            let saved_marks = marks
                .query_map([url], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            for (stamp, key) in saved_marks {
                let i = *by_url
                    .get(key.as_str())
                    .ok_or("新目录缺少书签章节，已保留原目录")?;
                self.db.execute(
                    "UPDATE bookmarks SET chapterIndex=?,chapterName=? WHERE time=?",
                    params![i, entries[i].title, stamp],
                )?;
            }
            self.db.execute(
                "UPDATE books SET type=type & ~16,lastCheckTime=?2,latestChapterTime=CASE WHEN latestChapterTitle IS NOT ?3 THEN ?2 ELSE latestChapterTime END,
                latestChapterTitle=?3,lastCheckCount=max(0,?4-totalChapterNum),totalChapterNum=?4,durChapterIndex=?5,
                durChapterTitle=?6,tocUrl=?7 WHERE bookUrl=?1",
                params![url,now,entries.last().map(|r| &r.title),entries.len(),position, entries[position].title,book.toc_url])?;
            self.db
                .execute("DELETE FROM chapters WHERE bookUrl=?", [url])?;
        } else {
            if !previous.is_null() || !matches!(action, "onlineBook" | "previewOnline") {
                return Err("无效的目录版本".into());
            }
            if self.db.query_row(
                &self.catalog.queries["Book.hasByNameAndAuthor"],
                (&book.name, &book.author),
                |r| r.get::<_, bool>(0),
            )? {
                return Err("书架中已有同名同作者书籍".into());
            }
            let kind = if action == "previewOnline" {
                kind | crate::api::books::TEMPORARY
            } else {
                kind
            };
            if let Some(data) = &book.variable
                && (data.len() > 1024 * 1024
                    || serde_json::from_str::<serde_json::Map<String, Value>>(data).is_err())
            {
                return Err("无效的书籍变量".into());
            }
            self.db.execute("INSERT INTO books(bookUrl,tocUrl,origin,originName,name,author,intro,coverUrl,type,totalChapterNum,
                durChapterTitle,latestChapterTitle,latestChapterTime,lastCheckTime,[order],kind,wordCount,variable)
                VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?13,?14,?15,?16,?17)",
                params![url,book.toc_url,book.origin,origin_name,book.name,book.author,book.intro,book.cover_url,kind,entries.len(),
                    entries[0].title,entries.last().map(|c|&c.title),now,self.top_book_order()?,book.kind,book.word_count,book.variable])?;
        }
        let mut insert = self.db.prepare_cached(
            "INSERT INTO chapters(bookUrl,[index],url,title,isVolume,baseUrl,isVip,isPay) VALUES(?,?,?,?,?,?,?,?)")?;
        for (index, entry) in entries.iter().enumerate() {
            if entry.title.trim().is_empty() || entry.url.trim().is_empty() {
                return Err("目录中有空标题或地址".into());
            }
            insert.execute(params![
                url,
                index,
                entry.url,
                entry.title,
                entry.volume,
                book.toc_url,
                entry.vip,
                entry.pay
            ])?;
        }
        self.cleanup_media(url)?;
        Ok(entries.len())
    }
}

#[test]
fn reversed_online_refresh_remaps_progress_and_bookmarks_by_url() -> Result<()> {
    use serde_json::json;
    let mut db = Store::open(":memory:", true, "zh_CN", str::cmp)?;
    let add = json!([false,false,7,[{"bookSourceUrl":"s","bookSourceName":"源"}]]);
    db.application("importSources", &serde_json::to_vec(&add)?)?;
    let book = json!({"bookUrl":"url","tocUrl":"toc","origin":"s","name":"n","author":"a"});
    let row = |key: &str| json!({"title":key,"url":key,"vip":false,"volume":false,"pay":false});
    let create = json!([book, [row("a"), row("b")], 7, null, 8]);
    db.application("onlineBook", &serde_json::to_vec(&create)?)?;
    db.application("addBookmark", br#"["url",1,"b",13,"text","note",50]"#)?;
    let reverse = br#"{"book":["url","s","n","a"],"revision":8,"anchor":[1,"b"],"reversed":true}"#;
    db.application("reverseToc", reverse)?;
    let update = json!([book, [row("a"), row("c")], 7, 8, 9]);
    assert!(
        db.application("onlineBook", &serde_json::to_vec(&update)?)
            .is_err()
    );
    let update = json!([book, [row("a"), row("b"), row("c")], 7, 8, 9]);
    db.application("onlineBook", &serde_json::to_vec(&update)?)?;
    let state: (i32, i32, i32, String) = db.db.query_row(
        "SELECT durChapterIndex,chapterIndex,chapterPos,latestChapterTitle FROM books,bookmarks",
        [],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
    )?;
    assert_eq!(state, (2, 1, 13, "a".to_owned()));
    Ok(())
}

#[test]
fn online_import_and_directory_refresh_are_atomic() -> Result<()> {
    use serde_json::json;
    let mut store = Store::open(":memory:", true, "zh_CN", str::cmp)?;
    let add = json!([false,false,7,[{"bookSourceUrl":"https://example.org","bookSourceName":"源","ruleToc":{"chapterName":"text"}}]]);
    store.application("importSources", &serde_json::to_vec(&add)?)?;
    let book = json!({"bookUrl":"novel","tocUrl":"toc","origin":"https://example.org","name":"书","author":"甲"});
    let row = |key: &str| json!({"title":key,"url":key,"vip":false,"volume":false,"pay":false});
    let create = json!([book, [row("a"), row("b")], 7, null, 8]);
    store.application("onlineBook", &serde_json::to_vec(&create)?)?;
    for invalid in [json!([row("b")]), json!([row("a"), row("a")])] {
        let update = json!([book, invalid, 7, 8, 10]);
        assert!(
            store
                .application("onlineBook", &serde_json::to_vec(&update)?)
                .is_err()
        );
    }
    let update = json!([book, [row("c"), row("a"), row("b")], 7, 8, 11]);
    store.application("onlineBook", &serde_json::to_vec(&update)?)?;
    assert_eq!(
        store
            .db
            .query_row("SELECT durChapterIndex FROM books", [], |row| row
                .get::<_, i32>(0))?,
        1
    );
    store.application("addBookmark", br#"["novel",1,"a",13,"text","note",50]"#)?;
    let mut next = book.clone();
    next["bookUrl"] = "next".into();
    let switch = |entries: Value| {
        serde_json::to_vec(&json!([
            next,
            entries,
            7,
            ["novel", "https://example.org", "书", "甲", 11],
            12
        ]))
    };
    assert!(
        store
            .application("switchOnline", &switch(json!([row("d")]))?)
            .is_err()
    );
    assert!(
        store
            .application("switchOnline", &switch(json!([row("a"), row("a")]))?)
            .is_err()
    );
    store.application("switchOnline", &switch(json!([row("a"), row("d")]))?)?;
    let state: (String, i32, i32, i32) = store.db.query_row(
        "SELECT bookUrl,durChapterIndex,chapterIndex,chapterPos FROM books,bookmarks",
        [],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
    )?;
    assert_eq!(state, ("next".to_string(), 0, 0, 13));
    let feed = json!([true,false,9,[{"sourceName":"订阅","sourceUrl":"https://example.org/rss"}]]);
    store.application("importSources", &serde_json::to_vec(&feed)?)?;
    assert_eq!(
        store
            .db
            .query_row("SELECT enabled FROM rssSources", [], |row| row
                .get::<_, i32>(0))?,
        1
    );
    Ok(())
}

#[test]
fn switching_source_moves_marks_and_progress_and_preserves_unconfirmed_edits() -> Result<()> {
    use serde_json::json;
    let mut db = Store::open(":memory:", true, "zh_CN", str::cmp)?;
    let sources = json!([false,false,7,[
        {"bookSourceUrl":"http://a","bookSourceName":"内网"},
        {"bookSourceUrl":"http://b","bookSourceName":"备用"}
    ]]);
    db.application("importSources", &serde_json::to_vec(&sources)?)?;
    let row = |key, title| json!({"title":title,"url":key,"vip":false,"volume":false,"pay":false});
    let book = json!({"bookUrl":"a","tocUrl":"toc","origin":"http://a","name":"来信","author":"作者：林舟"});
    let create = json!([
        book,
        [row("1", "第一章 春雨"), row("2", "第二章 渡口")],
        7,
        null,
        8
    ]);
    db.application("onlineBook", &serde_json::to_vec(&create)?)?;
    db.db.execute(
        "UPDATE books SET durChapterIndex=1,durChapterPos=55,durChapterTitle='第二章 渡口',type=24",
        [],
    )?;
    db.application("addBookmark", br#"["a",1,"2",12,"quote","note",90]"#)?;
    db.application(
        "editChapter",
        br#"{"url":"a","index":1,"key":"2","text":"draft"}"#,
    )?;
    let titles = ["前言", "第1章 春雨", "第２章 渡口【修订】"];
    let locate = json!([1, 2, "第二章 渡口", titles]);
    assert_eq!(
        db.application("sourceChapter", &serde_json::to_vec(&locate)?)?,
        "[2,[]]"
    );
    let switch = |discard| {
        serde_json::to_vec(&json!([
            {"bookUrl":"b","tocUrl":"list","origin":"http://b","name":"来信","author":"林舟"},
            [row("0",titles[0]),row("1",titles[1]),row("2",titles[2])],
            7, ["a","http://a","来信","作者：林舟",8,discard,false],9
        ]))
    };
    assert!(db.application("switchOnline", &switch(false)?).is_err());
    assert_eq!(db.chapter_edit("a", 1, "2")?.as_deref(), Some("draft"));
    db.application("switchOnline", &switch(true)?)?;
    assert!(!db.has_chapter_edits("a")?);
    assert!(db.db.prepare(
        "SELECT 1 FROM books b JOIN bookmarks m ON b.name=m.bookName AND b.author=m.bookAuthor
         WHERE b.bookUrl='b' AND b.author='林舟' AND b.type=8 AND durChapterIndex=2 AND durChapterPos=55
         AND m.chapterIndex=2 AND m.chapterPos=12 AND m.chapterName=? AND durChapterTitle=m.chapterName"
    )?.exists([titles[2]])?);
    Ok(())
}

#[test]
fn change_source_cache_checks_origin_revision_and_omits_private_fields() -> Result<()> {
    use serde_json::json;
    let mut db = Store::open(":memory:", true, "zh_CN", str::cmp)?;
    let source = json!({"bookSourceUrl":"http://one","bookSourceName":"主"});
    let sources = json!([false, false, 7, [source]]);
    db.application("importSources", &serde_json::to_vec(&sources)?)?;
    let row = json!({"name":"书","author":"甲","bookUrl":"a",
        "origin":"http://one","variable":"private"});
    let save = |revision: i64, rows: Value| {
        serde_json::to_vec(&json!(["http://one", revision, "书", 10, rows]))
    };
    db.application("cacheCandidates", &save(7, json!([row]))?)?;
    for input in [save(6, json!([]))?, save(7, json!([{"origin":"other"}]))?] {
        assert!(db.application("cacheCandidates", &input).is_err());
    }
    let matches = db.application("candidates", r#"["书"]"#.as_bytes())?;
    assert!(matches.contains("甲") && !matches.contains("private"));
    db.application("cacheCandidates", &save(7, json!([]))?)?;
    let matches = db.application("candidates", r#"["书"]"#.as_bytes())?;
    assert!(!matches.contains("甲"));
    Ok(())
}

#[test]
fn book_variable_is_scoped_to_a_book_and_preserves_other_keys() -> Result<()> {
    use serde_json::json;
    let mut db = Store::open(":memory:", true, "zh_CN", str::cmp)?;
    let sources = json!([false,false,7,[
        {"bookSourceUrl":"http://one","bookSourceName":"主"},
        {"bookSourceUrl":"http://two","bookSourceName":"备"}
    ]]);
    db.application("importSources", &serde_json::to_vec(&sources)?)?;
    let old = r#"{"custom":"一","other":"保留"}"#;
    let mut book = json!({"bookUrl":"a","tocUrl":"list","origin":"http://one","name":"书","author":"甲","variable":old});
    let chapter = json!({"title":"第一章","url":"c","vip":false,"volume":false,"pay":false});
    let create = json!([book, [chapter], 7, null, 8]);
    db.application("onlineBook", &serde_json::to_vec(&create)?)?;
    let edit = json!(["a", "http://one", "书", "甲", old, "二"]);
    let input = serde_json::to_vec(&edit)?;
    db.application("saveBookVariable", &input)?;
    assert!(db.application("saveBookVariable", &input).is_err());
    let read = |db: &Store| -> Result<Option<String>> {
        Ok(db
            .db
            .query_row("SELECT variable FROM books", [], |r| r.get(0))?)
    };
    let updated: Value = serde_json::from_str(&read(&db)?.unwrap())?;
    assert_eq!(updated, json!({"custom":"二","other":"保留"}));
    book["bookUrl"] = "b".into();
    book["origin"] = "http://two".into();
    let switch = json!([book, [chapter], 7, ["a", "http://one", "书", "甲", 8], 9]);
    db.application("switchOnline", &serde_json::to_vec(&switch)?)?;
    assert_eq!(read(&db)?, None);
    Ok(())
}

#[test]
fn preview_is_hidden_and_only_the_same_unsaved_revision_can_be_discarded() -> Result<()> {
    use serde_json::json;
    let mut db = Store::open(":memory:", true, "zh_CN", str::cmp)?;
    let source = json!([false,false,7,[{"bookSourceUrl":"http://lan","bookSourceName":"源"}]]);
    db.application("importSources", &serde_json::to_vec(&source)?)?;
    let book = json!({"bookUrl":"b","tocUrl":"list","origin":"http://lan","name":"书\"名","author":"甲","kind":"小说","wordCount":"12万"});
    let chapter = json!({"title":"第一章","url":"c","vip":false,"volume":false,"pay":false});
    let create = |time: i64| serde_json::to_vec(&json!([book, [chapter], 7, null, time]));
    let finish = |time: i64, keep: bool| {
        serde_json::to_vec(&json!(["b", "http://lan", "书\"名", "甲", time, keep]))
    };
    let empty = |result: String| {
        let rows: Value = serde_json::from_str(&result).unwrap();
        assert_eq!(rows[0].as_array().unwrap().len(), 1); // column names only
    };
    db.application("previewOnline", &create(1)?)?;
    empty(db.application("books", b"[]")?);
    empty(db.application("lastRead", b"[]")?);
    assert!(db.application("onlineBook", &create(2)?).is_err());
    db.application("finishPreview", &finish(1, false)?)?;
    empty(db.application("chapters", br#"["b"]"#)?);
    db.application("previewOnline", &create(2)?)?;
    assert!(db.application("finishPreview", &finish(1, false)?).is_err());
    db.application("finishPreview", &finish(2, true)?)?;
    assert!(db.application("finishPreview", &finish(2, false)?).is_err());
    let books: Value = serde_json::from_str(&db.application("books", b"[]")?)?;
    assert_eq!(books[0].as_array().unwrap().len(), 2);
    let saved: (i32, String, String) =
        db.db
            .query_row("SELECT type,kind,wordCount FROM books", [], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?))
            })?;
    assert_eq!(saved, (8, "小说".into(), "12万".into()));
    Ok(())
}
