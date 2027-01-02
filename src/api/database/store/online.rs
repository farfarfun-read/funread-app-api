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
    custom_cover_url: Option<String>,
    #[serde(default)]
    reverse_toc: bool,
    #[serde(default)]
    from_explore: bool,
    kind: Option<String>,
    word_count: Option<String>,
    latest_chapter_title: Option<String>,
    variable: Option<String>,
    initial_variable: Option<String>,
}

fn validate_book_variable(data: Option<&str>) -> Result<()> {
    if let Some(data) = data
        && (data.len() > 1024 * 1024
            || serde_json::from_str::<serde_json::Map<String, Value>>(data).is_err())
    {
        return Err("无效的书籍变量".into());
    }
    Ok(())
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Chapter {
    url: String,
    title: String,
    base_url: Option<String>,
    variable: Option<String>,
    tag: Option<String>,
    volume: bool,
    vip: bool,
    pay: bool,
}

pub(super) fn validate_chapter_variable(data: Option<&str>) -> Result<()> {
    if let Some(data) = data
        && (data.len() > 65536
            || serde_json::from_str::<HashMap<String, String>>(data)?.len() > 128)
    {
        return Err("章节变量超出限制".into());
    }
    Ok(())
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
            let inserted = insert.execute(params_from_iter(arguments(values)?))?;
            if inserted == 1 {
                self.set_import_version(table, url, now, row.get("lastUpdateTime"))?;
            }
            changed += inserted;
        }
        Ok(changed)
    }

    pub(super) fn source_for_result(
        &self,
        origin: &str,
        revision: i64,
        explore: bool,
    ) -> Result<(String, i32, i32)> {
        // Android exposes discovery and search as independent source switches.
        Ok(self.db.query_row(
            "SELECT bookSourceName, bookSourceType, customOrder FROM book_sources
             WHERE bookSourceUrl=?1 AND lastUpdateTime=?2 AND
               CASE WHEN ?3 THEN enabledExplore=1 AND trim(exploreUrl)<>'' ELSE enabled=1 END",
            (origin, revision, explore),
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?)
    }

    pub(super) fn cache_candidates(&self, input: &[u8], action: &str) -> Result<usize> {
        let (origin, revision, name, now, rows): (String, i64, Option<String>, i64, Vec<Value>) =
            serde_json::from_slice(input)?;
        let explore = action == "cacheExplore";
        let action = if explore { "cacheSearch" } else { action };
        if (action == "cacheSearch") != name.is_none()
            || name.as_ref().is_some_and(|s| s.trim().is_empty())
            || now < revision
        {
            return Err("无效的换源结果".into());
        }
        let (label, kind, order) = self.source_for_result(&origin, revision, explore)?;
        if action == "cacheCandidates" {
            self.db.execute(
                "DELETE FROM searchBooks WHERE origin=? AND name=? AND time<=?",
                (&origin, &name, now),
            )?;
        }
        // Persist only display fields. Source sessions and book variables belong to their owners.
        let mut insert = self.db.prepare_cached(
            "INSERT INTO searchBooks(bookUrl,origin,originName,type,name,author,tocUrl,time,originOrder,
             intro,coverUrl,kind,wordCount,latestChapterTitle,chapterWordCountText,chapterWordCount,respondTime)
             VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?) ON CONFLICT(bookUrl) DO UPDATE
             SET time=excluded.time,coverUrl=coalesce(nullif(excluded.coverUrl,''),coverUrl),
                 tocUrl=CASE WHEN ?18='cacheSearch' AND excluded.tocUrl<>'' THEN excluded.tocUrl ELSE tocUrl END,
                 intro=CASE WHEN ?18='cacheSearch' THEN coalesce(nullif(excluded.intro,''),intro) ELSE intro END,
                 kind=CASE WHEN ?18='cacheSearch' THEN coalesce(nullif(excluded.kind,''),kind) ELSE kind END,
                 wordCount=CASE WHEN ?18='cacheSearch' THEN coalesce(nullif(excluded.wordCount,''),wordCount) ELSE wordCount END,
                 latestChapterTitle=CASE WHEN ?18='cacheSearch' THEN coalesce(nullif(excluded.latestChapterTitle,''),latestChapterTitle) ELSE latestChapterTitle END
             WHERE ?18<>'cacheCandidates' AND origin=excluded.origin AND name=excluded.name
             AND author=excluded.author AND time<=excluded.time",
        )?;
        let mut count = 0;
        for row in rows {
            let title = row["name"]
                .as_str()
                .filter(|s| !s.trim().is_empty())
                .ok_or("缺少书名")?;
            if row["origin"] != origin || name.as_ref().is_some_and(|s| s != title) {
                return Err("书源或书名不匹配".into());
            }
            let url = row["bookUrl"]
                .as_str()
                .filter(|u| !u.trim().is_empty())
                .ok_or("缺少书籍地址")?;
            // A filtered refresh owns only the returned rows. Other authors and
            // results written since this search began must survive.
            if action == "updateCandidates" {
                self.db.prepare_cached(
                    "DELETE FROM searchBooks WHERE bookUrl=? AND origin=? AND name=? AND time<=?",
                )?.execute((url, &origin, title, now))?;
            }
            count += insert.execute(params![
                url,
                origin,
                label,
                kind,
                title,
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
                action,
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
        if book.name.trim().is_empty() || url.is_empty() || book.origin == "loc_book" {
            return Err("书名、书籍地址或目录无效".into());
        }
        let explore = book.from_explore
            && previous.is_null()
            && matches!(action, "onlineBook" | "previewOnline");
        let (origin_name, source_type, _) =
            self.source_for_result(&book.origin, source_time, explore)?;
        // Bookshelf imports save search results or URL details before loading the
        // directory. Never let this path replace a saved book or clear its chapters.
        let shelf = action == "addShelfBook";
        if book.initial_variable.is_some()
            && (!matches!(action, "onlineBook" | "autoRefresh") || !previous.is_i64())
        {
            return Err("仅首次加载目录可补全书籍资料".into());
        }
        if shelf && (!previous.is_null() || !entries.is_empty() || book.from_explore) {
            return Err("书架导入只能新增书籍资料".into());
        }
        let file = source_type == 3;
        if file {
            if !(shelf || action == "onlineBook")
                || !previous.is_null()
                || !entries.is_empty()
                || !book.toc_url.is_empty()
                || book.variable.is_some()
            {
                return Err("文件书源只能先保存书籍资料".into());
            }
        } else if !(0..=2).contains(&source_type) || (!shelf && entries.is_empty()) {
            return Err("书源类型或目录无效".into());
        }
        let kind = books::source_type(source_type, false);
        if action == "previewOnline" && !previous.is_null() {
            return Err("试读不能覆盖已有书籍".into());
        }
        let mut words = HashMap::<String, String>::new();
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
                #[serde(default)] Option<String>,
            );
            let Previous(old, origin, name, author, time, discard_edits, change_type, variable) =
                serde_json::from_value(previous)?;
            if old == *url || name != book.name {
                return Err("请选择同名的其他版本".into());
            }
            let (index, title, total, original): (i32, Option<String>, i32, i32) = self
                .db
                .query_row(
                    "SELECT durChapterIndex,durChapterTitle,totalChapterNum,type FROM books
                 WHERE bookUrl=? AND origin=? AND name=? AND author=? AND lastCheckTime=?
                 AND ((type & 256)=0 OR (origin='loc_book' AND (type & 1024)=0))
                 AND (?6 IS NULL OR coalesce(variable,'')=?6)",
                    params![old, origin, name, author, time, variable],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                )
                .optional()?
                .ok_or("原书已变更，请重新打开")?;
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
            // A source may already have reversed its preview. Keep the saved book's reading order.
            if self.reversed_toc(&old)? != book.reverse_toc {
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
            if origin == "loc_book" {
                // Switching the shelf entry leaves the original file untouched. Encoding and
                // archive labels belong to that file, while the reading preferences carry over.
                self.db.execute(
                    "UPDATE books SET charset=NULL,readConfig=CASE WHEN json_valid(readConfig)
                     THEN json_remove(readConfig,'$.archiveName') ELSE readConfig END WHERE bookUrl=?",
                    [&old],
                )?;
            }
            self.db.execute("UPDATE books SET bookUrl=?,origin=?,originName=?,tocUrl=?,intro=?,coverUrl=?,type=?,author=?,
                totalChapterNum=?,durChapterIndex=?,durChapterTitle=?,latestChapterTitle=?,lastCheckTime=?,latestChapterTime=?,lastCheckCount=0,kind=?,wordCount=?,
                variable=CASE WHEN origin=? THEN variable ELSE NULL END WHERE bookUrl=?",
                params![url,book.origin,origin_name,book.toc_url,book.intro,book.cover_url,kind | (original & books::TEMPORARY),book.author,entries.len(),position,entries[position].title,entries.last().map(|c|&c.title),now,now,book.kind,book.word_count,book.origin,old])?;
        } else if let Some(old) = previous.as_i64() {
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
            // Complete the imported search result in the same transaction as its
            // first directory. Never change user overrides, identity or progress.
            if let Some(initial) = &book.initial_variable {
                let mut variable = book
                    .variable
                    .clone()
                    .or_else(|| (!initial.is_empty()).then(|| initial.clone()));
                if !initial.is_empty()
                    && let Some(custom) = serde_json::from_str::<Value>(initial)?.get("custom")
                {
                    let mut values = serde_json::from_str::<serde_json::Map<String, Value>>(
                        variable.as_deref().unwrap_or("{}"),
                    )?;
                    values.insert("custom".into(), custom.clone());
                    variable = Some(serde_json::to_string(&values)?);
                }
                validate_book_variable(variable.as_deref())?;
                if book.toc_url.trim().is_empty() || self.db.execute(
                    "UPDATE books SET intro=coalesce(nullif(?1,''),intro),coverUrl=coalesce(nullif(?2,''),coverUrl),
                     kind=coalesce(nullif(?3,''),kind),wordCount=coalesce(nullif(?4,''),wordCount),variable=?5,
                     readConfig=coalesce(readConfig,?10)
                     WHERE bookUrl=?6 AND name=?7 AND author=?8 AND coalesce(variable,'')=?9
                     AND tocUrl='' AND totalChapterNum=0 AND NOT EXISTS(SELECT 1 FROM chapters WHERE bookUrl=?6)",
                    params![book.intro,book.cover_url,book.kind,book.word_count,variable,url,book.name,book.author,initial,
                        book.reverse_toc.then_some(r#"{"reverseToc":true}"#)],
                )? != 1 {
                    return Err("书籍资料已变更，请重新打开".into());
                }
            }
            if self.reversed_toc(url)? != book.reverse_toc {
                entries.reverse();
            }
            let mut edited = self
                .db
                .prepare_cached(
                    "SELECT url,title FROM chapters c WHERE bookUrl=?1 AND EXISTS (
                 SELECT 1 FROM caches WHERE key IN ('edit:'||?2||c.url, 'rename:'||?2||c.url))",
                )?
                .query_map((url, super::offline::prefix(url)), |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                })?
                .collect::<rusqlite::Result<HashMap<_, _>>>()?;
            for entry in &mut entries {
                if let Some(title) = edited.remove(&entry.url) {
                    entry.title = title;
                }
            }
            if !edited.is_empty() {
                return Err("新目录缺少已编辑章节，已保留原目录".into());
            }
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
            words = self
                .db
                .prepare_cached(
                    "SELECT url,wordCount FROM chapters WHERE bookUrl=? AND wordCount IS NOT NULL",
                )?
                .query_map([url], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<rusqlite::Result<_>>()?;
            self.db
                .execute("DELETE FROM chapters WHERE bookUrl=?", [url])?;
        } else {
            if !previous.is_null()
                || !matches!(action, "onlineBook" | "addShelfBook" | "previewOnline")
            {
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
            validate_book_variable(book.variable.as_deref())?;
            self.db.execute("INSERT INTO books(bookUrl,tocUrl,origin,originName,name,author,intro,coverUrl,type,totalChapterNum,
                durChapterTitle,latestChapterTitle,latestChapterTime,lastCheckTime,[order],kind,wordCount,variable,customCoverUrl,readConfig,canUpdate)
                VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?13,?14,?15,?16,?17,?18,?19,?20)",
                params![url,book.toc_url,book.origin,origin_name,book.name,book.author,book.intro,book.cover_url,kind,entries.len(),
                    entries.first().map(|c|&c.title),entries.last().map(|c|&c.title).or(book.latest_chapter_title.as_ref()),now,self.top_book_order()?,book.kind,book.word_count,
                    book.variable,book.custom_cover_url,book.reverse_toc.then_some(r#"{"reverseToc":true}"#), !file])?;
        }
        let mut insert = self.db.prepare_cached(
            "INSERT INTO chapters(bookUrl,[index],url,title,isVolume,baseUrl,isVip,isPay,tag,wordCount,variable) VALUES(?,?,?,?,?,?,?,?,?,?,?)")?;
        for (index, entry) in entries.iter().enumerate() {
            if entry.title.trim().is_empty() || entry.url.trim().is_empty() {
                return Err("目录中有空标题或地址".into());
            }
            validate_chapter_variable(entry.variable.as_deref())?;
            insert.execute(params![
                url,
                index,
                entry.url,
                entry.title,
                entry.volume,
                entry.base_url.as_ref().unwrap_or(&book.toc_url),
                entry.vip,
                entry.pay,
                entry.tag,
                words.get(&entry.url),
                entry.variable
            ])?;
        }
        self.cleanup_media(url)?;
        Ok(if shelf { 1 } else { entries.len() })
    }
}

#[test]
fn shelf_import_defers_directory_without_allowing_overwrites() -> Result<()> {
    use serde_json::json;
    let mut db = Store::open(":memory:", true, "zh_CN", str::cmp)?;
    let add = json!([false,false,7,[{"bookSourceUrl":"s","bookSourceName":"本地回放"}]]);
    db.application("importSources", &serde_json::to_vec(&add)?)?;
    let book = json!({"bookUrl":"url","tocUrl":"","origin":"s","name":"风雨","author":"林舟",
        "latestChapterTitle":"第二章","variable":"{\"edition\":\"new\"}"});
    let shelf = json!([book, [], 7, null, 8]);
    let row = json!({"title":"第一章","url":"a","vip":false,"volume":false,"pay":false});
    let mut update = json!([book, [row], 7, 8, 9]);
    update[0]["tocUrl"] = json!("toc");
    for action in ["onlineBook", "previewOnline", "switchOnline", "autoRefresh"] {
        assert!(
            db.application(action, &serde_json::to_vec(&shelf)?)
                .is_err()
        );
    }
    for (index, data) in [(1, json!([row])), (2, json!(6)), (3, json!(8))] {
        let mut invalid = shelf.clone();
        invalid[index] = data;
        assert!(
            db.application("addShelfBook", &serde_json::to_vec(&invalid)?)
                .is_err()
        );
    }
    db.application("addShelfBook", &serde_json::to_vec(&shelf)?)?;
    let check = |db: &Store| {
        db.db.query_row(
        "SELECT totalChapterNum,tocUrl,latestChapterTitle,lastCheckTime,variable FROM books WHERE bookUrl='url'",
        [], |r| Ok((r.get::<_,i32>(0)?,r.get::<_,String>(1)?,r.get::<_,String>(2)?,r.get::<_,i64>(3)?,r.get::<_,String>(4)?)))
    };
    let variable = r#"{"edition":"new"}"#.to_string();
    assert_eq!(
        check(&db)?,
        (0, "".into(), "第二章".into(), 8, variable.clone())
    );
    for field in ["bookUrl", "name"] {
        let mut duplicate = shelf.clone();
        duplicate[0][field] = json!("other");
        assert!(
            db.application("addShelfBook", &serde_json::to_vec(&duplicate)?)
                .is_err()
        );
    }
    db.application("onlineBook", &serde_json::to_vec(&update)?)?;
    assert!(
        db.application("addShelfBook", &serde_json::to_vec(&update)?)
            .is_err()
    );
    assert!(
        db.application("onlineBook", &serde_json::to_vec(&update)?)
            .is_err()
    );
    assert_eq!(check(&db)?, (1, "toc".into(), "第一章".into(), 9, variable));
    Ok(())
}

#[test]
fn first_shelf_directory_updates_source_metadata_only_and_rolls_back_stale_or_invalid_data()
-> Result<()> {
    use serde_json::json;
    let mut db = Store::open(":memory:", true, "zh_CN", str::cmp)?;
    db.application(
        "importSources",
        &serde_json::to_vec(&json!(
            [false,false,7,[{"bookSourceUrl":"s","bookSourceName":"书源"}]]
        ))?,
    )?;
    let original = r#"{"custom":"保留","k":"旧"}"#;
    let mut book = json!({"bookUrl":"url","tocUrl":"","origin":"s","name":"风雨","author":"林舟",
        "intro":"搜索简介","variable":original});
    db.application(
        "addShelfBook",
        &serde_json::to_vec(&json!([book, [], 7, null, 8]))?,
    )?;
    db.db.execute(
        "UPDATE books SET customCoverUrl='本地图',customIntro='本地简介',durChapterPos=9,[group]=4",
        [],
    )?;
    book["initialVariable"] = json!(original);
    book["variable"] = json!(r#"{"custom":"远程","k":"新"}"#);
    book["tocUrl"] = json!("toc");
    book["intro"] = json!("详情简介");
    book["coverUrl"] = json!("详情图");
    book["kind"] = json!("小说");
    book["wordCount"] = json!("十万字");
    let row = json!({"title":"第一章","url":"a","vip":false,"volume":false,"pay":false});
    let update = json!([book, [row], 7, 8, 9]);
    let mut bad_chapter = update.clone();
    bad_chapter[1][0]["title"] = json!("");
    assert!(
        db.application("onlineBook", &serde_json::to_vec(&bad_chapter)?)
            .is_err()
    );
    for (field, value) in [
        ("variable", "[]"),
        ("initialVariable", ""),
        ("name", "另一本"),
        ("author", "另一个作者"),
        ("tocUrl", ""),
    ] {
        let mut bad = update.clone();
        bad[0][field] = json!(value);
        assert!(
            db.application("onlineBook", &serde_json::to_vec(&bad)?)
                .is_err()
        );
    }
    assert!(db.db.prepare("SELECT 1 FROM books WHERE intro='搜索简介' AND variable=? AND tocUrl='' AND totalChapterNum=0")?
        .exists([original])?);
    db.application("onlineBook", &serde_json::to_vec(&update)?)?;
    assert!(db.db.prepare(
        "SELECT 1 FROM books WHERE intro='详情简介' AND coverUrl='详情图' AND kind='小说' AND wordCount='十万字'
         AND customCoverUrl='本地图' AND customIntro='本地简介' AND durChapterPos=9 AND [group]=4
         AND json_extract(variable,'$.custom')='保留' AND json_extract(variable,'$.k')='新'
         AND tocUrl='toc' AND totalChapterNum=1 AND lastCheckTime=9")?.exists([])?);
    let mut replay = update;
    replay[3] = json!(9);
    replay[0]["initialVariable"] = json!(db.db.query_row(
        "SELECT variable FROM books",
        [],
        |r| r.get::<_, String>(0)
    )?);
    assert!(
        db.application("autoRefresh", &serde_json::to_vec(&replay)?)
            .is_err()
    );
    Ok(())
}

#[test]
fn imported_directory_respects_initial_reverse_and_preserves_a_local_choice() -> Result<()> {
    use serde_json::json;
    for (via_url, manual) in [(true, false), (false, false), (false, true)] {
        let mut db = Store::open(":memory:", true, "zh_CN", str::cmp)?;
        db.application(
            "importSources",
            &serde_json::to_vec(&json!(
                [false,false,7,[{"bookSourceUrl":"s","bookSourceName":"书源"}]]
            ))?,
        )?;
        let mut book = json!({"bookUrl":"url","origin":"s","name":"山河","author":"林舟",
            "tocUrl":if via_url {"toc"} else {""},"reverseToc":via_url});
        db.application(
            "addShelfBook",
            &serde_json::to_vec(&json!([book, [], 7, null, 8]))?,
        )?;
        if manual {
            db.db
                .execute(r#"UPDATE books SET readConfig='{"reverseToc":false}'"#, [])?;
        }
        book["tocUrl"] = json!("toc");
        book["reverseToc"] = json!(!via_url);
        if !via_url {
            book["initialVariable"] = json!("");
        }
        let row =
            |title: &str| json!({"title":title,"url":title,"vip":false,"volume":false,"pay":false});
        let mut chapters = vec![row("一"), row("二")];
        if !via_url {
            chapters.reverse();
        }
        db.application(
            "onlineBook",
            &serde_json::to_vec(&json!([book, chapters, 7, 8, 9]))?,
        )?;
        assert_eq!(db.reversed_toc("url")?, !manual);
        assert_eq!(
            db.db
                .query_row("SELECT title FROM chapters WHERE [index]=0", [], |r| r
                    .get::<_, String>(
                    0
                ))?,
            if manual { "一" } else { "二" }
        );
    }
    Ok(())
}

#[test]
fn renamed_online_title_survives_both_refreshes_until_restored() -> Result<()> {
    use serde_json::json;
    let mut db = Store::open(":memory:", true, "zh_CN", str::cmp)?;
    let add = json!([false,false,7,[{"bookSourceUrl":"s","bookSourceName":"源"}]]);
    db.application("importSources", &serde_json::to_vec(&add)?)?;
    let book = json!({"bookUrl":"url","tocUrl":"toc","origin":"s","name":"n","author":"a"});
    let row = |key: &str| json!({"title":key,"url":key,"vip":false,"volume":false,"pay":false});
    let create = json!([book, [row("a"), row("b")], 7, null, 8]);
    db.application("onlineBook", &serde_json::to_vec(&create)?)?;
    db.application("editChapter", br#"["url",1,"b",null,null,["b","manual"]]"#)?;
    assert!(db.has_chapter_edits("url")?);
    let missing = json!([book, [row("a"), row("c")], 7, 8, 9]);
    assert!(
        db.application("onlineBook", &serde_json::to_vec(&missing)?)
            .is_err()
    );
    db.application("addBookmark", br#"["url",1,"b",3,"quote","note",9]"#)?;
    let update = json!([book, [row("c"), row("a"), row("b")], 7, 8, 9]);
    db.application("onlineBook", &serde_json::to_vec(&update)?)?;
    let page = json!(["url", 2, "b", "s", 7, "fresh", [[], []], true,
        {"previousTitle":"manual","title":"source","variable":"{\"ref\":\"value\"}"}]);
    db.application("cacheText", &serde_json::to_vec(&page)?)?;
    assert!(db.db.prepare(
        "SELECT 1 FROM chapters c JOIN books b ON c.bookUrl=b.bookUrl
         JOIN bookmarks m ON c.[index]=m.chapterIndex
         WHERE c.url='b' AND c.title='manual' AND b.latestChapterTitle=c.title
         AND m.chapterName=c.title AND m.chapterPos=3 AND c.[index]=2 AND json_extract(c.variable,'$.ref')='value'",
    )?.exists([])?);
    assert_eq!(db.cached_text("url", 2, "b")?.as_deref(), Some("fresh"));
    db.application("editChapter", br#"["url",2,"b",null,null,["manual","b"]]"#)?;
    assert!(!db.has_chapter_edits("url")?);
    Ok(())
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
    db.application("cacheText", br#"["url",0,"a","s",7,"cached",[[],[]],true]"#)?;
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
    assert!(
        db.db
            .prepare("SELECT 1 FROM chapters WHERE [index]=2 AND wordCount='6字'")?
            .exists([])?
    );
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
fn confirmed_local_switch_keeps_file_progress_bookmarks_and_reading_preferences() -> Result<()> {
    use crate::api::database::ImportOptions;
    use serde_json::json;
    use std::fs;
    let root = tempfile::tempdir()?;
    let file = root.path().join("books/local/book.txt");
    fs::create_dir_all(file.parent().unwrap())?;
    let text = "第一章 山\n山间小路\n第二章 水\n春水初生";
    fs::write(&file, text)?;
    let mut db = Store::open(
        root.path().join("funread.db").to_str().unwrap(),
        true,
        "zh_CN",
        str::cmp,
    )?;
    let old = file.to_str().unwrap();
    let options: ImportOptions = serde_json::from_value(json!({
        "credits":["山水","乙"], "archiveName":"山水.zip", "charset":"UTF-8"
    }))?;
    Store::prepare_import(old.into(), "山水.txt".into(), 10, &[], None, None, options)?(&mut db)?;
    db.db.execute_batch(
        "UPDATE books SET durChapterIndex=1,durChapterPos=2,durChapterTime=25,durChapterTitle='第二章 水',
         [group]=4,[order]=-5,customIntro='自定',customCoverUrl='图',customTag='读完',
         readConfig=json_set(readConfig,'$.pageAnim',3);
         INSERT INTO bookmarks VALUES(90,'山水','乙',1,1,'第二章 水','春','笔记');",
    )?;
    let add = json!([false,false,7,[{"bookSourceUrl":"site","bookSourceName":"书站"}]]);
    db.application("importSources", &serde_json::to_vec(&add)?)?;
    let row = |key, title| json!({"url":key,"title":title,"vip":false,"volume":false,"pay":false});
    let switch = |revision, confirm, key| {
        serde_json::to_vec(&json!([
            {"bookUrl":"new","origin":"site","name":"山水","author":"乙","tocUrl":"toc"},
            [row("0","前言"),row("1","第一章 山"),row(key,"第二章 水")],
            7, [old,"loc_book","山水","乙",revision,false,confirm,""], 30
        ]))
    };
    // The duplicate chapter fails after moving bookmarks and replacing the book inside the transaction.
    for invalid in [
        switch(10, false, "2")?,
        switch(9, true, "2")?,
        switch(10, true, "1")?,
    ] {
        assert!(db.application("switchOnline", &invalid).is_err());
        assert!(db.db.prepare(
            "SELECT 1 FROM books,bookmarks WHERE bookUrl=? AND origin='loc_book' AND type=776
             AND durChapterIndex=1 AND chapterIndex=1 AND charset='UTF-8'
             AND json_extract(readConfig,'$.archiveName')='山水.zip'
             AND EXISTS(SELECT 1 FROM chapters c WHERE c.bookUrl=books.bookUrl)"
        )?.exists([old])?);
    }
    db.application("switchOnline", &switch(10, true, "2")?)?;
    assert!(db.db.prepare(
        "SELECT 1 FROM books,bookmarks WHERE bookUrl='new' AND origin='site' AND type=8
         AND [group]=4 AND [order]=-5 AND canUpdate=0 AND durChapterTime=25
         AND customIntro='自定' AND customCoverUrl='图' AND customTag='读完'
         AND charset IS NULL AND json_extract(readConfig,'$.archiveName') IS NULL
         AND json_extract(readConfig,'$.pageAnim')=3 AND durChapterIndex=2 AND durChapterPos=2
         AND chapterIndex=2 AND chapterPos=1 AND chapterName='第二章 水' AND durChapterTitle=chapterName
         AND (SELECT count(*) FROM chapters WHERE bookUrl='new')=3"
    )?.exists([])?);
    assert_eq!(fs::read_to_string(file)?, text);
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
    let mut other = row.clone();
    other["author"] = "乙".into();
    other["bookUrl"] = "b".into();
    other["chapterWordCountText"] = "章长".into();
    db.application("cacheCandidates", &save(7, json!([row, other]))?)?;
    other["coverUrl"] = "新封面".into();
    other["chapterWordCountText"] = Value::Null;
    db.application("cacheCover", &save(7, json!([other]))?)?;
    let matches = db.application("candidates", r#"["书"]"#.as_bytes())?;
    for text in ["甲", "乙", "章长", "新封面"] {
        assert!(matches.contains(text));
    }
    db.application("cacheCandidates", &save(7, json!([]))?)?;
    let matches = db.application("candidates", r#"["书"]"#.as_bytes())?;
    assert!(!matches.contains("甲"));
    Ok(())
}

#[test]
fn changing_sources_only_refreshes_visible_candidates_at_their_current_version() -> Result<()> {
    use serde_json::json;
    let mut db = Store::open(":memory:", true, "zh_CN", str::cmp)?;
    let source = json!({"bookSourceUrl":"s","bookSourceName":"测试"});
    db.application(
        "importSources",
        &serde_json::to_vec(&json!([false, false, 7, [source]]))?,
    )?;
    let row = |url, author| json!({"bookUrl":url,"origin":"s","name":"书","author":author});
    let save = |time, rows: Value| serde_json::to_vec(&json!(["s", 7, "书", time, rows]));
    let mut visible = row("a", "甲");
    let hidden = row("b", "乙");
    let newer = row("c", "丙");
    db.application(
        "cacheCandidates",
        &save(10, json!([visible, hidden, newer]))?,
    )?;
    db.application("updateCandidates", &save(12, json!([newer]))?)?;
    let clear = json!([["a", "s", 10], ["b", "other", 10], ["c", "s", 10]]);
    db.application("clearCandidates", &serde_json::to_vec(&clear)?)?;
    let read = r#"["书"]"#.as_bytes();
    let matches = db.application("candidates", read)?;
    assert!(!matches.contains("甲") && matches.contains("乙") && matches.contains("丙"));
    visible["chapterWordCountText"] = "新版".into();
    db.application("updateCandidates", &save(11, json!([visible]))?)?;
    visible["chapterWordCountText"] = "过期".into();
    db.application("updateCandidates", &save(10, json!([visible]))?)?;
    let broken = save(13, json!([visible, {"origin":"wrong","name":"书"}]))?;
    assert!(db.application("updateCandidates", &broken).is_err());
    let matches = db.application("candidates", read)?;
    for value in ["新版", "甲", "乙", "丙"] {
        assert!(matches.contains(value));
    }
    assert!(!matches.contains("过期"));
    Ok(())
}

#[test]
fn search_pages_preserve_other_matches_and_reject_stale_updates() -> Result<()> {
    use serde_json::json;
    let mut db = Store::open(":memory:", true, "zh_CN", str::cmp)?;
    let source = json!({"bookSourceUrl":"s","bookSourceName":"测试"});
    db.application(
        "importSources",
        &serde_json::to_vec(&json!([false, false, 7, [source]]))?,
    )?;
    let page = |time, rows: Value| serde_json::to_vec(&json!(["s", 7, null, time, rows]));
    let mut a = json!({"name":"甲","author":"一","bookUrl":"a","origin":"s",
        "intro":"初版","tocUrl":"目录","chapterWordCount":123,"variable":"private"});
    let b = json!({"name":"甲","author":"二","bookUrl":"b","origin":"s"});
    let c = json!({"name":"乙","author":"三","bookUrl":"c","origin":"s"});
    db.application("cacheSearch", &page(8, json!([a, b]))?)?;
    a["intro"] = "更新".into();
    a["tocUrl"] = "".into();
    a["chapterWordCount"] = Value::Null;
    db.application("cacheSearch", &page(10, json!([a, c]))?)?;
    a["intro"] = "迟到".into();
    db.application("cacheSearch", &page(9, json!([a]))?)?;
    a["author"] = "冒名".into();
    db.application("cacheSearch", &page(11, json!([a]))?)?;
    let read = |name: &str| serde_json::to_vec(&json!([name]));
    let matches = db.application("candidates", &read("甲")?)?;
    for text in ["更新", "一", "二", "目录", "123"] {
        assert!(matches.contains(text), "{matches}");
    }
    for text in ["初版", "迟到", "冒名"] {
        assert!(!matches.contains(text));
    }
    assert!(db.application("candidates", &read("乙")?)?.contains("三"));
    assert!(
        !db.db
            .prepare("SELECT 1 FROM searchBooks WHERE variable IS NOT NULL")?
            .exists([])?
    );
    a["origin"] = "foreign".into();
    let mut next = c.clone();
    next["intro"] = "部分".into();
    assert!(
        db.application("cacheSearch", &page(12, json!([next, a]))?)
            .is_err()
    );
    assert!(!db.application("candidates", &read("乙")?)?.contains("部分"));
    db.db
        .execute("UPDATE book_sources SET lastUpdateTime=12", [])?;
    assert!(
        db.application("cacheSearch", &page(13, json!([b]))?)
            .is_err()
    );
    Ok(())
}

#[test]
fn discovery_uses_its_own_source_switch_and_revision() -> Result<()> {
    use serde_json::json;
    let mut db = Store::open(":memory:", true, "zh_CN", str::cmp)?;
    let source = json!({"bookSourceUrl":"s","bookSourceName":"源","enabled":false,
        "enabledExplore":true,"exploreUrl":"推荐::/list"});
    db.application(
        "importSources",
        &serde_json::to_vec(&json!([false, false, 7, [source]]))?,
    )?;
    let row = json!({"bookUrl":"url","origin":"s","name":"书","author":"甲"});
    let page = serde_json::to_vec(&json!(["s", 7, null, 8, [row]]))?;
    let change = serde_json::to_vec(&json!(["s", 7, "书", 8, [row]]))?;
    assert!(db.application("cacheSearch", &page).is_err());
    assert!(db.application("cacheCandidates", &change).is_err());
    db.application("cacheExplore", &page)?;
    assert!(
        db.db
            .prepare("SELECT 1 FROM searchBooks WHERE origin='s' AND bookUrl='url'")?
            .exists([])?
    );
    db.db
        .execute("UPDATE book_sources SET enabledExplore=0, enabled=1", [])?;
    assert!(db.application("cacheExplore", &page).is_err());
    db.application("cacheSearch", &page)?;
    db.db.execute(
        "UPDATE book_sources SET enabledExplore=1, exploreUrl='   '",
        [],
    )?;
    assert!(db.application("cacheExplore", &page).is_err());
    db.db.execute(
        "UPDATE book_sources SET exploreUrl='/list', lastUpdateTime=8",
        [],
    )?;
    assert!(db.application("cacheExplore", &page).is_err());
    Ok(())
}

#[test]
fn choosing_a_cover_only_updates_the_matching_book_and_revision() -> Result<()> {
    use serde_json::json;
    let mut db = Store::open(":memory:", true, "zh_CN", str::cmp)?;
    let add = json!([false,false,7,[{"bookSourceUrl":"s","bookSourceName":"源"}]]);
    db.application("importSources", &serde_json::to_vec(&add)?)?;
    let book = json!({"bookUrl":"a","tocUrl":"list","origin":"s","name":"书","author":"甲",
        "coverUrl":"原图","customCoverUrl":"试读封面","variable":"{}","intro":"原简介"});
    let chapter = json!({"title":"第一章","url":"c","vip":false,"volume":false,"pay":false});
    let create = json!([book, [chapter], 7, null, 8]);
    db.application("previewOnline", &serde_json::to_vec(&create)?)?;
    let save = json!(["a", "s", "书", "甲", 8, true]);
    db.application("finishPreview", &serde_json::to_vec(&save)?)?;
    db.db.execute("UPDATE books SET durChapterPos=123", [])?;
    let input = serde_json::to_vec(&json!([
        "a",
        "s",
        "书",
        "甲",
        "试读封面",
        "use_default_cover"
    ]))?;
    db.application("saveBookCover", &input)?;
    assert!(db.application("saveBookCover", &input).is_err());
    let automatic = |time| serde_json::to_vec(&json!(["a", "s", "书", "甲", null, "规则图", time]));
    assert!(db.application("saveBookCover", &automatic(8)?).is_err());
    assert!(
        db.db
            .prepare(
                "SELECT 1 FROM books WHERE coverUrl='原图' AND customCoverUrl='use_default_cover'
         AND durChapterPos=123 AND variable='{}' AND intro='原简介' AND customIntro IS NULL"
            )?
            .exists([])?
    );
    db.db.execute("UPDATE books SET customCoverUrl=NULL", [])?;
    assert!(db.application("saveBookCover", &automatic(8)?).is_err());
    db.db.execute("UPDATE books SET coverUrl=NULL", [])?;
    assert!(db.application("saveBookCover", &automatic(7)?).is_err());
    db.application("saveBookCover", &automatic(8)?)?;
    assert!(
        db.db
            .prepare("SELECT 1 FROM books WHERE customCoverUrl='规则图' AND durChapterPos=123")?
            .exists([])?
    );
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
    let stale = json!([
        book,
        [chapter],
        7,
        ["a", "http://one", "书", "甲", 8, false, false, old],
        9
    ]);
    assert!(
        db.application("switchOnline", &serde_json::to_vec(&stale)?)
            .is_err()
    );
    assert_eq!(
        serde_json::from_str::<Value>(&read(&db)?.unwrap())?,
        updated
    );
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
