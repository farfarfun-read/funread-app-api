use super::{Result, Store};
use rusqlite::{OptionalExtension, params};
use serde_json::Value;

fn speech_choice(s: &str) -> bool {
    if s.len() > 2048 {
        return false;
    }
    if s.parse::<i64>().is_ok() {
        return true;
    }
    let Ok(item) = serde_json::from_str::<Value>(s) else {
        return false;
    };
    item["value"].as_str().is_some_and(|name| {
        name.len() <= 255
            && name
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"._".contains(&c))
    })
}

// Compare inside the write transaction. Enabling, regrouping and reordering
// can change a source without changing its local revision.
fn verify_source(row: &rusqlite::Row<'_>, base: &Value, web_book: bool) -> Result<()> {
    use rusqlite::types::ValueRef;
    for field in row.as_ref().column_names() {
        let same = match row.get_ref(field)? {
            ValueRef::Null => base[field].is_null(),
            ValueRef::Integer(i) => {
                base[field] == i || base[field].as_bool().is_some_and(|v| i == i64::from(v))
            }
            // The browser receives nested book rules as objects, not SQLite text.
            ValueRef::Text(s)
                if web_book
                    && base[field].is_object()
                    && matches!(
                        field,
                        "ruleSearch"
                            | "ruleExplore"
                            | "ruleBookInfo"
                            | "ruleToc"
                            | "ruleContent"
                            | "ruleReview"
                    ) =>
            {
                serde_json::from_slice::<Value>(s).is_ok_and(|parsed| parsed == base[field])
            }
            ValueRef::Text(s) => base[field].as_str().map(str::as_bytes) == Some(s),
            _ => false,
        };
        if !same {
            return Err("来源已变更，请重新打开".into());
        }
    }
    Ok(())
}

impl Store {
    pub(super) fn import_id_column(table: &str) -> Option<&'static str> {
        match table {
            "book_sources" => Some("bookSourceUrl"),
            "rssSources" => Some("sourceUrl"),
            "httpTTS" => Some("id"),
            _ => None,
        }
    }

    // lastUpdateTime is also the local revision used by sessions and in-flight requests.
    // Never accept an external timestamp as that revision. Keep only the current publication
    // time, matched to the exact revision written in the same transaction.
    pub(super) fn set_import_version(
        &self,
        table: &str,
        key: &str,
        revision: i64,
        published: Option<&Value>,
    ) -> Result<()> {
        let key = format!("importVersion:{table}:{key}");
        let time = published.and_then(|v| v.as_i64().or_else(|| v.as_str()?.trim().parse().ok()));
        if let Some(time) = time.filter(|&t| t >= 0 && t != revision) {
            self.db
                .prepare_cached("INSERT OR REPLACE INTO caches(key,value,deadline) VALUES(?,?,0)")?
                .execute((key, serde_json::to_string(&(revision, time))?))?;
        } else {
            self.db
                .prepare_cached("DELETE FROM caches WHERE key=?")?
                .execute([key])?;
        }
        Ok(())
    }

    fn import_versions(&self, table: &str, rows: &[(String, i64)]) -> Result<Vec<i64>> {
        if Self::import_id_column(table).is_none() {
            return Err("来源类型无效".into());
        }
        let mut query = self.db.prepare_cached(
            "SELECT value FROM caches WHERE key=? AND deadline=0
             AND typeof(value)='text' AND length(CAST(value AS BLOB))<=64",
        )?;
        rows.iter()
            .map(|(key, revision)| {
                let saved: Option<String> = query
                    .query_row([format!("importVersion:{table}:{key}")], |row| row.get(0))
                    .optional()?;
                let published = saved
                    .and_then(|s| serde_json::from_str::<(i64, i64)>(&s).ok())
                    .filter(|(local, time)| local == revision && *time >= 0);
                let time = published.map_or(*revision, |(_, time)| time);
                // Earlier Flutter builds used microseconds for speech-engine edits and exports.
                Ok(if table == "httpTTS" && time >= 1_000_000_000_000_000 {
                    time / 1000
                } else {
                    time
                })
            })
            .collect()
    }

    pub(super) fn snapshot_versions(&self, table: &str, bytes: Vec<u8>) -> Result<Vec<u8>> {
        let Some(key) = Self::import_id_column(table) else {
            return Ok(bytes);
        };
        let mut data: Vec<Vec<Value>> = serde_json::from_slice(&bytes)?;
        let Some((names, rows)) = data.split_first_mut() else {
            return Ok(bytes);
        };
        let column = |name: &str| {
            names
                .iter()
                .position(|field| field == name)
                .ok_or("来源字段缺失")
        };
        let id = column(key)?;
        let time = column("lastUpdateTime")?;
        let keys = rows
            .iter()
            .map(|row| {
                let key = row[id]
                    .as_str()
                    .map(str::to_owned)
                    .unwrap_or_else(|| row[id].to_string());
                (key, row[time].as_i64().unwrap_or_default())
            })
            .collect::<Vec<_>>();
        for (row, version) in rows.iter_mut().zip(self.import_versions(table, &keys)?) {
            row[time] = version.into();
        }
        Ok(serde_json::to_vec(&data)?)
    }

    pub(crate) fn application(&mut self, action: &str, input: &[u8]) -> Result<String> {
        let lookup = match action {
            "groups" => "BookGroup.show",
            "manageGroups" => "BookGroup.all",
            "refreshUrls" => "Book.refreshUrls",
            "books" => "Book.flowAll",
            "lastRead" => "Book.lastReadBook",
            "book" => "Book.getBook",
            "byName" => "Book.findByName",
            "byAuthor" => "Book.getBookByNameAndAuthor",
            "find" => "Book.flowSearch",
            "searchKeys" => "Book.searchKeys",
            "candidates" => "SearchBook.enabledByName",
            "chapters" => "BookChapter.getChapterList",
            "chapter" => "BookChapter.getChapter",
            "chapterSearch" => "BookChapter.search",
            "bookmarks" => "Bookmark.getByBook",
            "searchBookmarks" => "Bookmark.search",
            "history" => "SearchKeyword.flowByUsage",
            "recent" => "SearchKeyword.flowByTime",
            "searchHistory" => "SearchKeyword.flowSearch",
            "bookSources" => "BookSource.all",
            "usedBookSources" => "Book.getAllUseBookSource",
            "bookSource" => "BookSource.getBookSource",
            "enabledSources" => "BookSource.allEnabledPart",
            "rssSources" => "RssSource.all",
            "rssSource" => "RssSource.getByKey",
            "rssHistory" => "RssReadRecord.getRecords",
            "article" => "RssArticle.get",
            "favorite" => "RssStar.get",
            "speechEngines" => "HttpTTS.all",
            "servers" => "Server.all",
            _ => "",
        };
        let data = if !lookup.is_empty() {
            self.call("rows", lookup, input)?
        } else {
            match action {
                "text" | "audio" | "manga" | "cache" => self.reader(action, input)?,
                "details" => self.find_details(input)?,
                "historyArticle" => self.history_article(input)?,
                "audioChapter" => self.audio_chapter(input)?,
                "fileOwner" => self.file_owner(input)?,
                "pendingProgress" => self.pending_progress(input)?,
                "replacements" => self.all_replacements()?,
                "sourceGroups" => {
                    serde_json::to_vec(&self.source_groups(serde_json::from_slice(input)?)?)?
                }
                "importVersions" => {
                    let (table, rows): (&str, Vec<(String, i64)>) = serde_json::from_slice(input)?;
                    serde_json::to_vec(&self.import_versions(table, &rows)?)?
                }
                "searchSources" => self.search_sources(serde_json::from_slice(input)?)?,
                "cachedMedia" => self.media_list(input)?,
                "liveMedia" => self.live_media()?,
                "legacyCoverRule" => {
                    serde_json::from_slice::<[(); 0]>(input)?;
                    let rule: Option<String> = self
                        .db
                        .query_row(
                            "SELECT value FROM caches WHERE key='funreadCoverRuleConfig'
                         AND (deadline=0 OR deadline>unixepoch('subsec')*1000)
                         AND typeof(value)='text' AND length(CAST(value AS BLOB))<=1048576",
                            [],
                            |row| row.get(0),
                        )
                        .optional()?;
                    let saved = rule.and_then(|text| serde_json::from_str::<Value>(&text).ok());
                    serde_json::to_vec(&saved.map(|value| serde_json::json!({
                        "enable": value["enable"], "searchUrl": value["searchUrl"], "coverRule": value["coverRule"],
                    })))?
                }
                "downloadRange" => {
                    let (url,): (String,) = serde_json::from_slice(input)?;
                    let range: Option<String> = self
                        .db
                        .query_row(
                            "SELECT value FROM caches WHERE key='downloadRange:'||?",
                            [url],
                            |r| r.get(0),
                        )
                        .optional()?;
                    serde_json::to_vec(
                        &range
                            .map(|s| serde_json::from_str::<[String; 2]>(&s))
                            .transpose()?,
                    )?
                }
                "previewProgress" => self.remote_progress(input, true)?,
                "cachedPages" => self.cached_pages(input)?,
                "pictureChapters" => self.picture_chapters(input)?,
                "sourceChapter" => {
                    let (index, total, title, titles): (i32, i32, String, Vec<String>) =
                        serde_json::from_slice(input)?;
                    let selected =
                        crate::api::chapters::source_chapter(index, total, &title, &titles, false)
                            .ok_or("目录为空")?;
                    serde_json::to_vec(&selected)?
                }
                "hasChapterEdits" => {
                    let (url,): (String,) = serde_json::from_slice(input)?;
                    serde_json::to_vec(&self.has_chapter_edits(&url)?)?
                }
                "sourceVariable" => {
                    let (url,): (String,) = serde_json::from_slice(input)?;
                    serde_json::to_vec(&self.source_variable(&url)?)?
                }
                "hasDirectory" => {
                    let (url,): (String,) = serde_json::from_slice(input)?;
                    serde_json::to_vec(
                        &self
                            .db
                            .prepare_cached("SELECT 1 FROM chapters WHERE bookUrl=? LIMIT 1")?
                            .exists([url])?,
                    )?
                }
                "chapterEdit" => {
                    let (url, index, key): (String, i32, String) = serde_json::from_slice(input)?;
                    serde_json::to_vec(&self.chapter_edit(&url, index, &key)?)?
                }
                "cachedText" => {
                    let (url, index, key): (String, i32, String) = serde_json::from_slice(input)?;
                    serde_json::to_vec(&self.cached_text(&url, index, &key)?)?
                }
                "cachedChapter" => {
                    let (url, index, key): (String, i32, String) = serde_json::from_slice(input)?;
                    serde_json::to_vec(&self.cached_chapter(&url, index, &key)?)?
                }
                "settings" => {
                    let (page, sdk): (&str, i32) = serde_json::from_slice(input)?;
                    crate::api::preferences::layout(page, sdk)
                        .ok_or("Unknown settings page")?
                        .into_bytes()
                }
                "shrinkDatabase" => {
                    serde_json::from_slice::<[(); 0]>(input)?;
                    // SQLite's VACUUM manages its own transaction.
                    if self.in_transaction() || !self.db.is_autocommit() {
                        return Err("书库正在写入，请稍后重试".into());
                    }
                    self.db.execute("VACUUM", [])?;
                    b"null".to_vec()
                }
                _ => {
                    self.begin()?;
                    let result = self.change(action, input);
                    let changed = self.end(result.is_ok())?;
                    return Ok(format!(
                        "[{},{}]",
                        std::str::from_utf8(&result?)?,
                        std::str::from_utf8(&changed)?
                    ));
                }
            }
        };
        Ok(format!("[{},[]]", std::str::from_utf8(&data)?))
    }

    pub(super) fn source_variable(&self, url: &str) -> Result<String> {
        Ok(self
            .db
            .query_row(
                "SELECT value FROM caches WHERE key='sourceVariable_'||?",
                [url],
                |r| r.get(0),
            )
            .optional()?
            .unwrap_or_default())
    }

    fn record_source_check(&self, input: &[u8]) -> Result<Vec<u8>> {
        use crate::api::sources::{
            check_groups, check_time, edit_groups, invalid_groups, source_comment,
        };
        let units = |s: &str| s.encode_utf16().collect::<Vec<_>>();
        let (base, elapsed, timeout, search, discovery, issues): (
            Value,
            i64,
            i64,
            bool,
            bool,
            Vec<String>,
        ) = serde_json::from_slice(input)?;
        let url = base["bookSourceUrl"].as_str().ok_or("缺少书源地址")?;
        if elapsed < 0 || timeout <= 0 || elapsed.checked_add(timeout).is_none() {
            return Err("校验时间无效".into());
        }
        // Error comments are exported with the source. Reject raw HTTP or
        // script errors, which may contain private request or session data.
        for issue in &issues {
            let value = Some(issue.as_str());
            if !matches!(issue.as_str(), "网站失效" | "js失效" | "校验超时")
                && !(0..=3).any(|stage| {
                    (search && value == check_groups(stage, true, false))
                        || (discovery && value == check_groups(stage, false, false))
                })
            {
                return Err("校验结果无效".into());
            }
        }
        let mut query = self
            .db
            .prepare_cached(&self.catalog.queries["BookSource.getBookSource"])?;
        {
            let mut result = query.query([url])?;
            verify_source(result.next()?.ok_or("书源已删除")?, &base, false)?;
        }
        let previous = units(base["bookSourceGroup"].as_str().unwrap_or_default());
        let groups = edit_groups(&previous, &[], &[]);
        let mut removed = invalid_groups(&groups);
        for (enabled, query) in [(search, true), (discovery, false)] {
            if enabled {
                removed.push(44);
                removed.extend(check_groups(0, query, false).unwrap().encode_utf16());
            }
        }
        let retained = edit_groups(&groups, &removed, &[]);
        let updated = edit_groups(&retained, &[], &units(&issues.join(",")));
        let failures = invalid_groups(&updated);
        let group = (!updated.is_empty() || !base["bookSourceGroup"].is_null())
            .then(|| String::from_utf16(&updated))
            .transpose()?;
        let note = base["bookSourceComment"].as_str();
        let mut comment = source_comment(&units(note.unwrap_or_default()), None);
        if !failures.is_empty() {
            comment = source_comment(&comment, Some(&failures));
        }
        let comment = (!comment.is_empty() || note.is_some())
            .then(|| String::from_utf16(&comment))
            .transpose()?;
        let time = check_time(elapsed, timeout, failures.is_empty());
        // A check changes local metadata only. Reimporting the source would
        // invalidate cached chapters and change the author's publication date.
        self.db.execute(
            "UPDATE book_sources SET bookSourceGroup=?,bookSourceComment=?,respondTime=? WHERE bookSourceUrl=?",
            params![group, comment, time, url],
        )?;
        Self::read_rows(&mut query, [url], true)
    }

    fn change(&self, action: &str, input: &[u8]) -> Result<Vec<u8>> {
        let queries = &self.catalog.queries;
        let count = match action {
            "reindexText" | "refreshText" | "changeCharset" | "splitLongChapter" => {
                self.reindex_text(input, action)?
            }
            "reverseToc" => self.reverse_toc(input)?,
            "editChapter" => self.edit_chapter(input)?,
            "keepTitle" => self.set_keep_title(input)?,
            "bookSimulation" => self.book_simulation(input)?,
            "bookReflow" | "bookReplace" | "bookAnimation" | "bookSpeech" | "bookImageStyle"
            | "bookEpubTag" => {
                let (url, origin, config, mut value): (String, String, Option<String>, Value) =
                    serde_json::from_slice(input)?;
                let field = match action {
                    "bookSpeech"
                        if value.is_null() || value.as_str().is_some_and(speech_choice) =>
                    {
                        "ttsEngine"
                    }
                    "bookReflow" if value.is_boolean() => "reSegment",
                    "bookReplace" if value.is_boolean() => "useReplaceRule",
                    "bookEpubTag" if origin == "loc_book" && url.ends_with(".epub") => {
                        let tag @ (2 | 4) = value.as_i64().unwrap_or(0) else {
                            return Err("不支持的 EPUB 标签".into());
                        };
                        let current: Value =
                            serde_json::from_str(config.as_deref().unwrap_or("{}"))?;
                        value = Value::from(current["delTag"].as_i64().unwrap_or(0) ^ tag);
                        "delTag"
                    }
                    "bookImageStyle"
                        if matches!(
                            value.as_str(),
                            Some("DEFAULT" | "TEXT" | "FULL" | "SINGLE")
                        ) =>
                    {
                        "imageStyle"
                    }
                    "bookAnimation" if value.is_null() || matches!(value.as_i64(), Some(0..=4)) => {
                        "pageAnim"
                    }
                    _ => return Err("阅读选项无效".into()),
                };
                let mut patch = serde_json::json!({(field):value});
                if field == "imageStyle" && value == "SINGLE" {
                    patch["pageAnim"] = Value::from(0);
                }
                let count = self.db.execute(
                    "UPDATE books SET readConfig=json_patch(coalesce(readConfig,'{}'),?)
                     WHERE bookUrl=? AND origin=? AND readConfig IS ?",
                    params![patch.to_string(), url, origin, config],
                )?;
                if count != 1 {
                    return Err("书籍设置已变更".into());
                }
                count
            }
            "syncProgress" => return self.remote_progress(input, false),
            "clearExpired" => {
                let (now, search): (i64, bool) = serde_json::from_slice(input)?;
                if now < 0 {
                    return Err("无效的清理时间".into());
                }
                let mut count = self.db.execute(&queries["Cache.clearDeadline"], [now])?;
                if search {
                    count += self
                        .db
                        .execute(&queries["SearchBook.clearExpired"], [now - 86_400_000])?;
                }
                count
            }
            "mediaChapter" => self.media_chapter(input)?,
            "cacheText" | "prefetchText" | "cacheMedia" | "refreshAfter" | "refreshAll" => {
                self.store_chapter(action, input)?
            }
            "saveDownloadRange" => {
                let (url, first, last): (String, String, String) = serde_json::from_slice(input)?;
                let count = self.db.execute(
                    "INSERT OR REPLACE INTO caches(key,value,deadline)
                     SELECT 'downloadRange:'||?1,?4,0 WHERE EXISTS (
                         SELECT 1 FROM chapters a JOIN chapters b ON a.bookUrl=b.bookUrl
                         WHERE a.bookUrl=?1 AND a.url=?2 AND b.url=?3 AND a.[index]<=b.[index])",
                    params![url, first, last, serde_json::to_string(&[&first, &last])?],
                )?;
                if count != 1 {
                    return Err("下载目录已变更".into());
                }
                // Already-prefetched chapters are skipped by the downloader. Pin the
                // requested interval here before the first network request.
                self.db.execute(
                    "DELETE FROM caches WHERE key IN (
                     SELECT 'prefetch:' || ?1 || url FROM chapters WHERE bookUrl=?2 AND [index] BETWEEN
                      (SELECT [index] FROM chapters WHERE bookUrl=?2 AND url=?3) AND
                      (SELECT [index] FROM chapters WHERE bookUrl=?2 AND url=?4))",
                    params![super::offline::prefix(&url), url, first, last],
                )?;
                count
            }
            "clearPrefetch" => {
                serde_json::from_slice::<[(); 0]>(input)?;
                // Only remove entries explicitly marked speculative. Legacy caches,
                // manual downloads, edits and media have no such marker.
                self.db.execute(
                    "WITH marked AS (SELECT key,substr(key,10) AS text_key FROM caches
                        WHERE key GLOB 'prefetch:text:[0-9]*:*' AND value='1')
                     DELETE FROM caches WHERE key IN (
                        SELECT key FROM marked UNION ALL SELECT text_key FROM marked
                        UNION ALL SELECT 'img:' || text_key FROM marked)",
                    [],
                )?
            }
            "clearText" => {
                let (url,): (String,) = serde_json::from_slice(input)?;
                self.clear_text(&url)?
            }
            "clearSelectedCache" => {
                let books: Vec<[String; 4]> = serde_json::from_slice(input)?;
                let mut check = self.db.prepare_cached(
                    "SELECT type FROM books WHERE bookUrl=? AND origin=? AND name=? AND author=?",
                )?;
                let mut removed = 0;
                for [url, origin, name, author] in books {
                    let kind: i32 = check
                        .query_row(params![url, origin, name, author], |row| row.get(0))
                        .optional()?
                        .ok_or("书籍已变更，请重新选择")?;
                    if kind & crate::api::books::TEMPORARY != 0 {
                        return Err("试读书籍不能批量清理".into());
                    }
                    if !crate::api::books::is_local(kind, &origin) {
                        removed += self.clear_text(&url)?;
                    }
                }
                removed
            }
            "seedToc" => {
                if self
                    .db
                    .prepare_cached("SELECT 1 FROM txtTocRules")?
                    .exists([])?
                {
                    0
                } else {
                    self.db.execute(
                        "INSERT INTO txtTocRules(id,name,rule,example,serialNumber,enable)
                         SELECT value->>'id',value->>'name',value->>'rule',value->>'example',
                                value->>'serialNumber',value->>'enable' FROM json_each(?)",
                        [include_str!("../txtTocRule.json")],
                    )?
                }
            }
            "importSources" => self.import_sources(input)?,
            "clearCandidates" => {
                let rows: Vec<(String, String, i64)> = serde_json::from_slice(input)?;
                let mut delete = self
                    .db
                    .prepare_cached(&queries["SearchBook.deleteCandidate"])?;
                let mut count = 0;
                for row in rows {
                    count += delete.execute(row)?;
                }
                count
            }
            "cacheCandidates" | "updateCandidates" | "cacheCover" | "cacheSearch"
            | "cacheExplore" => self.cache_candidates(input, action)?,
            "onlineBook" | "addShelfBook" | "previewOnline" | "switchOnline" | "autoRefresh" => {
                self.online_book(action, input)?
            }
            "finishPreview" => {
                let (url, origin, name, author, revision, keep): (
                    String,
                    String,
                    String,
                    String,
                    i64,
                    bool,
                ) = serde_json::from_slice(input)?;
                let sql = if keep {
                    "UPDATE books SET type=type & ~1024"
                } else {
                    "DELETE FROM books"
                };
                let count = self.db.execute(
                    &format!(
                        "{sql} WHERE bookUrl=? AND origin=? AND name=? AND author=?
                        AND lastCheckTime=? AND (type & 1024)!=0 AND (type & 256)=0"
                    ),
                    (&url, origin, name, author, revision),
                )?;
                if count != 1 {
                    return Err("试读书籍已变更".into());
                }
                if !keep {
                    self.clear_text(&url)?;
                    self.remove_chapter_edits(&url)?;
                }
                count
            }
            "renameSourceGroup" => self.rename_source_group(input)?,
            "groupSources" | "addSourceGroups" | "removeSourceGroups" => {
                let (books, rows, group): (bool, Vec<Value>, String) =
                    serde_json::from_slice(input)?;
                let (sql, field) = if books {
                    (
                        "UPDATE book_sources SET bookSourceGroup=? WHERE bookSourceUrl=?",
                        "bookSourceGroup",
                    )
                } else {
                    (
                        "UPDATE rssSources SET sourceGroup=? WHERE sourceUrl=?",
                        "sourceGroup",
                    )
                };
                let names: Vec<_> = group.trim().encode_utf16().collect();
                if action != "groupSources" && crate::api::sources::group_ranges(&names).is_empty()
                {
                    return Err("请输入分组名称".into());
                }
                let mut update = self.db.prepare_cached(sql)?;
                for (base, row) in rows.iter().zip(self.selected_sources(books, &rows)?) {
                    if base[field].as_str() != row.group.as_deref() {
                        return Err("来源分组已变更，请重新选择".into());
                    }
                    if action == "groupSources" {
                        update.execute((group.trim(), row.url))?;
                        continue;
                    }
                    let current: Vec<_> =
                        row.group.as_deref().unwrap_or("").encode_utf16().collect();
                    let next = if action == "addSourceGroups" {
                        crate::api::sources::edit_groups(&current, &[], &names)
                    } else {
                        crate::api::sources::edit_groups(&current, &names, &[])
                    };
                    if next != current {
                        update.execute((String::from_utf16(&next)?, row.url))?;
                    }
                }
                rows.len()
            }
            "recordSourceCheck" => return self.record_source_check(input),
            "editSource" | "saveSourceDraft" | "reviewSources" => {
                let editing = action != "reviewSources";
                let (rss, rows, mut revision): (bool, Vec<(Value, Value)>, i64) = if editing {
                    let (rss, base, draft, now): (bool, Value, Value, i64) =
                        serde_json::from_slice(input)?;
                    if base.is_null() && action != "saveSourceDraft" {
                        return Err("缺少原来源".into());
                    }
                    (rss, vec![(base, draft)], now)
                } else {
                    serde_json::from_slice(input)?
                };
                let key = if rss { "sourceUrl" } else { "bookSourceUrl" };
                let sql = if rss {
                    "SELECT * FROM rssSources WHERE sourceUrl=?"
                } else {
                    "SELECT * FROM book_sources WHERE bookSourceUrl=?"
                };
                let mut query = self.db.prepare_cached(sql)?;
                let mut drafts = Vec::with_capacity(rows.len());
                for (base, mut draft) in rows {
                    let url = draft[key].as_str().ok_or("缺少来源地址")?;
                    if base.is_null() {
                        if query.exists([url])? {
                            return Err("来源已存在，请重新打开".into());
                        }
                    } else {
                        let previous = base[key].as_str().ok_or("缺少原来源地址")?;
                        if url != previous {
                            if !editing {
                                return Err("导入时不可变更来源地址".into());
                            }
                            if query.exists([url])? {
                                return Err("新地址已有来源，请先检查".into());
                            }
                        }
                        {
                            let mut result = query.query([previous])?;
                            let row = result.next()?.ok_or("来源已删除")?;
                            verify_source(row, &base, false)?;
                        }
                        revision = revision.max(
                            base["lastUpdateTime"]
                                .as_i64()
                                .unwrap_or_default()
                                .checked_add(1)
                                .ok_or("来源版本无效")?,
                        );
                        if url != previous {
                            // Keep cached articles and favorites on an explicit RSS edit.
                            // A collision or an invalid draft rolls back the entire edit.
                            if rss {
                                for op in ["RssStar.updateOrigin", "RssArticle.updateOrigin"] {
                                    self.db
                                        .prepare_cached(&self.catalog.queries[op])?
                                        .execute([url, previous])
                                        .map_err(|_| "收藏或缓存文章迁移失败，请检查新地址是否有重复链接")?;
                                }
                            }
                            self.remove_sources(&serde_json::to_vec(&(!rss, [previous]))?)?;
                        }
                    }
                    if editing {
                        draft
                            .as_object_mut()
                            .ok_or("来源格式无效")?
                            .remove("lastUpdateTime");
                    } else if draft["lastUpdateTime"].is_null() {
                        draft["lastUpdateTime"] = 0.into();
                    }
                    drafts.push(draft);
                }
                let inserted =
                    self.import_sources(&serde_json::to_vec(&(rss, true, revision, &drafts))?)?;
                if action == "saveSourceDraft" {
                    // Capture the exact base for the next save before releasing the
                    // transaction. A separate lookup could absorb a concurrent edit.
                    let url = drafts[0][key].as_str().ok_or("缺少来源地址")?;
                    return Self::read_rows(&mut query, [url], true);
                }
                if !editing && !rss && inserted != 0 {
                    self.normalize_sources()?;
                }
                inserted
            }
            "removeWebSources" => {
                // Only the service supplies revisions. The public lastUpdateTime
                // is the source author's timestamp and can survive an edit.
                let (rss, rows): (bool, Vec<(i64, Value)>) = serde_json::from_slice(input)?;
                let (table, key, lookup) = if rss {
                    ("rssSources", "sourceUrl", "RssSource.getByKey")
                } else {
                    ("book_sources", "bookSourceUrl", "BookSource.getBookSource")
                };
                let keys = rows
                    .iter()
                    .map(|(revision, base)| {
                        Ok((
                            base[key].as_str().ok_or("缺少来源地址")?.to_owned(),
                            *revision,
                        ))
                    })
                    .collect::<Result<Vec<_>>>()?;
                let published = self.import_versions(table, &keys)?;
                let mut query = self.db.prepare_cached(&queries[lookup])?;
                let mut urls = Vec::with_capacity(keys.len());
                for ((revision, mut base), time) in rows.into_iter().zip(published) {
                    if base["lastUpdateTime"] != time {
                        return Err("来源已变更，请刷新".into());
                    }
                    base["lastUpdateTime"] = revision.into();
                    let url = base[key].as_str().ok_or("缺少来源地址")?;
                    let mut result = query.query([url])?;
                    let row = result.next()?.ok_or("来源已删除")?;
                    verify_source(row, &base, !rss)?;
                    urls.push(url.to_owned());
                }
                self.remove_sources(&serde_json::to_vec(&(!rss, &urls))?)?;
                urls.len()
            }
            "removeSelected" => {
                let (books, rows): (bool, Vec<Value>) = serde_json::from_slice(input)?;
                let urls: Vec<_> = self
                    .selected_sources(books, &rows)?
                    .into_iter()
                    .map(|r| r.url)
                    .collect();
                self.remove_sources(&serde_json::to_vec(&(books, &urls))?)?;
                urls.len()
            }
            "editSpeech" => {
                let (id, revision, draft, now): (i64, i64, Value, i64) =
                    serde_json::from_slice(input)?;
                let name = draft["name"]
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or("需要引擎名称")?;
                let url = draft["url"]
                    .as_str()
                    .filter(|s| s.starts_with("https://"))
                    .ok_or("语音服务需要 HTTPS 地址")?;
                let now = now.max(revision.checked_add(1).ok_or("语音服务版本无效")?);
                let count=self.db.execute("UPDATE httpTTS SET name=?,url=?,contentType=?,header=?,jsLib=?,lastUpdateTime=? WHERE id=? AND lastUpdateTime=?",
                    params![name,url,draft["contentType"].as_str(),draft["header"].as_str(),draft["jsLib"].as_str(),now,id,revision])?;
                if count != 1 {
                    return Err("语音服务已变更".into());
                }
                self.set_import_version("httpTTS", &id.to_string(), now, None)?;
                count
            }
            "deleteSpeech" => {
                let (id, revision): (i64, i64) = serde_json::from_slice(input)?;
                let count = self.db.execute(
                    "DELETE FROM httpTTS WHERE id=? AND lastUpdateTime=?",
                    (id, revision),
                )?;
                if count != 1 {
                    return Err("语音服务已变更".into());
                }
                self.set_import_version("httpTTS", &id.to_string(), revision, None)?;
                count
            }
            "importRules" | "reviewRules" => {
                let (kind, rows, time): (String, Vec<(Value, Value)>, i64) =
                    if action == "reviewRules" {
                        serde_json::from_slice(input)?
                    } else {
                        let (kind, rows, time): (String, Vec<Value>, i64) =
                            serde_json::from_slice(input)?;
                        (
                            kind,
                            rows.into_iter().map(|row| (Value::Null, row)).collect(),
                            time,
                        )
                    };
                if rows.is_empty() || rows.len() > 5000 {
                    return Err("单次导入限 1–5000 项".into());
                }
                let mut seen = std::collections::HashSet::new();
                for (index, (base, mut row)) in rows.iter().cloned().enumerate() {
                    let generated = time.checked_add(index as i64).ok_or("无效的规则编号")?;
                    if kind == "replaceRule" {
                        row = crate::api::imports::reviewed_replacement(row, &base)?;
                    }
                    let id = if action == "reviewRules" && kind != "dictRule" {
                        match &row["id"] {
                            Value::Null => generated,
                            Value::String(s) => s.parse::<i64>()?,
                            value => value.as_i64().ok_or("无效的规则编号")?,
                        }
                    } else {
                        generated
                    };
                    let key = if kind == "dictRule" {
                        row["name"].as_str().ok_or("缺少词典名称")?.to_owned()
                    } else {
                        id.to_string()
                    };
                    if !seen.insert(key.clone()) {
                        return Err("所选规则有重复编号或名称".into());
                    }
                    if !row.is_object() {
                        return Err("无效的规则内容".into());
                    }
                    row["id"] = id.into();
                    match kind.as_str() {
                        "replaceRule" => {
                            self.change_replacements(
                                "importReplacement",
                                &serde_json::to_vec(&(base, row))?,
                            )?;
                        }
                        "txtRule" | "dictRule" => {
                            let toc = kind == "txtRule";
                            let original = if base.is_null() {
                                Value::Null
                            } else {
                                let current: Vec<Value> =
                                    serde_json::from_str(&self.rule_list(toc, Some(&key))?)?;
                                if current.as_slice() != [base] {
                                    return Err("规则已变更，请重新打开".into());
                                }
                                if toc {
                                    Value::from(id)
                                } else {
                                    Value::from(key)
                                }
                            };
                            self.rules(
                                if toc { "saveToc" } else { "saveDict" },
                                &serde_json::to_vec(&(&original, &row))?,
                            )?;
                            if toc && original.is_null() && row["enable"] == false {
                                self.db
                                    .execute(&queries["TxtTocRule.enable"], (false, id))?;
                            }
                            if !toc && original.is_null() && row["enabled"] == false {
                                self.db.execute(
                                    &queries["DictRule.enable"],
                                    (false, row["name"].as_str()),
                                )?;
                            }
                        }
                        "httpTts" => {
                            let name = row["name"]
                                .as_str()
                                .filter(|s| !s.trim().is_empty())
                                .ok_or("需要引擎名称")?;
                            let url = row["url"]
                                .as_str()
                                .filter(|s| s.starts_with("https://"))
                                .ok_or("语音服务需要 HTTPS 地址")?;
                            let field = |key: &str| match &row[key] {
                                Value::Null => None,
                                Value::String(s) => Some(s.clone()),
                                other => Some(other.to_string()),
                            };
                            let revision = base["lastUpdateTime"].as_i64();
                            if !base.is_null() && (base["id"] != id || revision.is_none()) {
                                return Err("无效的语音服务版本".into());
                            }
                            let version = time.max(
                                revision
                                    .unwrap_or_default()
                                    .checked_add(1)
                                    .ok_or("语音服务版本无效")?,
                            );
                            let fields = params![
                                id,
                                name,
                                url,
                                field("contentType"),
                                field("concurrentRate"),
                                field("loginUrl"),
                                field("loginUi"),
                                field("header"),
                                field("jsLib"),
                                row["enabledCookieJar"] == true,
                                field("loginCheckJs"),
                                version,
                                revision
                            ];
                            let changed = if revision.is_some() {
                                self.db.execute("UPDATE httpTTS SET name=?2,url=?3,contentType=?4,concurrentRate=?5,loginUrl=?6,loginUi=?7,header=?8,jsLib=?9,enabledCookieJar=?10,loginCheckJs=?11,lastUpdateTime=?12 WHERE id=?1 AND lastUpdateTime=?13", fields)?
                            } else {
                                self.db.execute("INSERT INTO httpTTS(id,name,url,contentType,concurrentRate,loginUrl,loginUi,header,jsLib,enabledCookieJar,loginCheckJs,lastUpdateTime) VALUES(?,?,?,?,?,?,?,?,?,?,?,?)", &fields[..12])?
                            };
                            if changed != 1 {
                                return Err("语音服务已变更".into());
                            }
                            self.set_import_version(
                                "httpTTS",
                                &id.to_string(),
                                version,
                                row.get("lastUpdateTime"),
                            )?;
                        }
                        _ => return Err("未知规则类型".into()),
                    }
                }
                rows.len()
            }
            "subscribe" => {
                #[derive(serde::Deserialize)]
                struct Feed<'a> {
                    origin: &'a str,
                    revision: i64,
                    #[serde(rename = "sourceVariable")]
                    variable: Option<String>,
                }
                let feed: Feed = serde_json::from_slice(input)?;
                if let Some(variable) = feed.variable
                    && self.source_variable(feed.origin)? != variable
                {
                    return Err("订阅源变量已变更，请重新打开".into());
                }
                let exists: bool = self.db.query_row(
                    "SELECT EXISTS(SELECT 1 FROM rssSources WHERE sourceUrl=? AND lastUpdateTime=? AND enabled=1)",
                    (feed.origin, feed.revision), |row|row.get(0))?;
                if !exists {
                    return Err("订阅源已变更，请重新打开".into());
                }
                return self.save_articles(input);
            }
            "saveBookCover" => {
                #[derive(serde::Deserialize)]
                struct Cover(
                    String,
                    String,
                    String,
                    String,
                    Option<String>,
                    String,
                    #[serde(default)] Option<i64>,
                );
                let Cover(url, origin, name, author, old, cover, lookup_time) =
                    serde_json::from_slice(input)?;
                let count = self.db.execute(
                    "UPDATE books SET customCoverUrl=?6 WHERE bookUrl=?1 AND origin=?2
                     AND name=?3 AND author=?4 AND customCoverUrl IS ?5 AND trim(?6)!=''
                     AND (?7 IS NULL OR (lastCheckTime=?7 AND trim(coalesce(coverUrl,''))=''
                          AND trim(coalesce(customCoverUrl,''))=''))",
                    params![url, origin, name, author, old, cover, lookup_time],
                )?;
                if count != 1 {
                    return Err("书籍或封面已变更，请重新打开".into());
                }
                count
            }
            "saveBookVariable" => {
                let (url, origin, name, author, old, value): (
                    String,
                    String,
                    String,
                    String,
                    Option<String>,
                    String,
                ) = serde_json::from_slice(input)?;
                if value.len() > 1024 * 1024 {
                    return Err("书籍变量过大".into());
                }
                let count = self.db.execute(
                    "UPDATE books SET variable=json_patch(coalesce(nullif(variable,''),'{}'),
                     json_object('custom',nullif(?6,'')))
                     WHERE bookUrl=?1 AND origin=?2 AND name=?3 AND author=?4 AND variable IS ?5
                     AND origin!='loc_book' AND json_type(coalesce(nullif(variable,''),'{}'))='object'",
                    params![url, origin, name, author, old, value],
                )?;
                if count != 1 {
                    return Err("书籍或变量已变更，请重新打开".into());
                }
                count
            }
            "saveVariable" => {
                let (url, old, value): (String, String, String) = serde_json::from_slice(input)?;
                if self.source_variable(&url)? != old || value.len() > 1024 * 1024 {
                    return Err("变量已变更或过大".into());
                }
                let count=self.db.execute("INSERT OR REPLACE INTO caches(key,value,deadline) SELECT 'sourceVariable_'||?1,?2,0 WHERE EXISTS(SELECT 1 FROM book_sources WHERE bookSourceUrl=?1 UNION ALL SELECT 1 FROM rssSources WHERE sourceUrl=?1)",(&url,value))?;
                if count != 1 {
                    return Err("来源已删除".into());
                }
                count
            }
            "articleStyle" | "clearArticles" => {
                let (origin, revision, previous): (String, i64, i32) =
                    serde_json::from_slice(input)?;
                let current = self.db.prepare_cached(
                    "SELECT 1 FROM rssSources WHERE sourceUrl=? AND lastUpdateTime=? AND articleStyle=?"
                )?.exists(params![origin,revision,previous])?;
                if !current {
                    return Err("订阅源已变更，请重新打开".into());
                }
                if action == "clearArticles" {
                    self.db.execute(&queries["RssArticle.delete"], [origin])?
                } else {
                    let next = match previous {
                        0 => 1,
                        1 => 2,
                        _ => 0,
                    };
                    self.db.execute(
                        "UPDATE rssSources SET articleStyle=? WHERE sourceUrl=?",
                        (next, origin),
                    )?
                }
            }
            "articleContent" => {
                #[derive(serde::Deserialize)]
                struct Body(
                    String,
                    String,
                    i64,
                    String,
                    #[serde(default)] Option<String>,
                    #[serde(default)] Option<String>,
                );
                let Body(origin, link, revision, content, variable, expected) =
                    serde_json::from_slice(input)?;
                if let Some(expected) = expected
                    && self.source_variable(&origin)? != expected
                {
                    return Err("订阅源变量已变更，请重新打开".into());
                }
                if !self.db.prepare_cached(
                    "SELECT 1 FROM rssSources WHERE sourceUrl=? AND lastUpdateTime=? AND enabled=1"
                )?.exists(params![origin, revision])? {
                    return Err("订阅源已变更，请重新打开".into());
                }
                let count = self.db.execute(
                    "UPDATE rssArticles SET content=?,variable=coalesce(?,variable) WHERE origin=? AND link=?",
                    params![content, variable, origin, link],
                )? + self.db.execute(
                    "UPDATE rssStars SET content=?,variable=coalesce(?,variable) WHERE origin=? AND link=?",
                    params![content, variable, origin, link],
                )?;
                if count == 0 {
                    return Err("文章或收藏已变更".into());
                }
                count
            }
            "starArticle" => {
                let (origin, link, time): (String, String, i64) = serde_json::from_slice(input)?;
                let count = self.db.execute(
                    "INSERT INTO rssStars(origin,sort,title,starTime,link,pubDate,description,content,image,[group],variable)
                     SELECT origin,sort,title,?3,link,pubDate,description,content,image,
                            CASE WHEN trim(coalesce([group],''))='' THEN '默认分组' ELSE [group] END,variable
                     FROM rssArticles
                     WHERE origin=?1 AND link=?2", (origin,link,time))?;
                if count == 0 {
                    return Err("订阅文章已变更".into());
                }
                count
            }
            "readArticle" => {
                let (link, title, time): (String, String, i64) = serde_json::from_slice(input)?;
                self.db.execute("INSERT OR REPLACE INTO rssReadRecords(record,title,readTime,read) VALUES(?,?,?,1)",
                    (link,title,time))?
            }
            "addBookmark" => {
                let (url, index, chapter, pos, text, note, now): (
                    String,
                    i32,
                    String,
                    i32,
                    String,
                    String,
                    i64,
                ) = serde_json::from_slice(input)?;
                let count = self.db.execute(
                    "INSERT INTO bookmarks(time,bookName,bookAuthor,chapterIndex,chapterPos,chapterName,bookText,content)
                     SELECT ?1,b.name,b.author,c.[index],?2,c.title,?3,?4 FROM books b JOIN chapters c ON b.bookUrl=c.bookUrl
                     WHERE b.bookUrl=?5 AND c.[index]=?6 AND c.url=?7 AND ?2>=0",
                     params![now,pos,text,note,url,index,chapter])?;
                if count != 1 {
                    return Err("书籍或章节已变更".into());
                }
                count
            }
            "refreshFailed" => {
                let (url, origin, name, author, time): (String, String, String, String, i64) =
                    serde_json::from_slice(input)?;
                self.db.execute(
                    &queries["Book.refreshFailed"],
                    (url, origin, name, author, time),
                )?
            }
            "orderSelectedBooks" => {
                let rows: Vec<([String; 4], i32)> = serde_json::from_slice(input)?;
                let mut slots: Vec<_> = rows.iter().map(|(_, order)| *order).collect();
                slots.sort_unstable();
                // Retain the visible slots so a filtered drag never renumbers hidden books.
                for i in 1..slots.len() {
                    slots[i] = slots[i].max(slots[i - 1].checked_add(1).ok_or("排序值超出范围")?);
                }
                let mut update = self.db.prepare_cached(
                    "UPDATE books SET [order]=? WHERE bookUrl=? AND origin=? AND name=? AND author=?
                     AND [order]=? AND (type & 1024)=0",
                )?;
                for (([url, origin, name, author], before), after) in rows.iter().zip(slots) {
                    if update.execute(params![after, url, origin, name, author, before])? != 1 {
                        return Err("书架已变更，请重新排序".into());
                    }
                }
                rows.len()
            }
            "removeBooks" => {
                let rows: Vec<[String; 4]> = serde_json::from_slice(input)?;
                for row in &rows {
                    self.change("removeBook", &serde_json::to_vec(row)?)?;
                }
                rows.len()
            }
            "editMetadata" => {
                let (original, draft): (Value, Value) = serde_json::from_slice(input)?;
                let fields: Vec<_> = self
                    .catalog
                    .book_fields
                    .iter()
                    .map(|key| &original[key])
                    .collect();
                return self.write_book("editBook", &serde_json::to_vec(&(fields, draft))?);
            }
            "removeBook" => {
                let (url, origin, name, author): (String, String, String, String) =
                    serde_json::from_slice(input)?;
                self.clear_text(&url)?;
                self.remove_chapter_edits(&url)?;
                let count = self.db.execute(
                    "DELETE FROM books WHERE bookUrl=? AND origin=? AND name=? AND author=?",
                    (url, origin, name, author),
                )?;
                if count != 1 {
                    return Err("书籍已变更".into());
                }
                count
            }
            "progress" => self.save_progress(input)?,
            "clearRecords" | "clearHistory" | "clearRssHistory" | "clearFavorites" => {
                let []: [Value; 0] = serde_json::from_slice(input)?;
                let key = match action {
                    "clearRecords" => "ReadRecord.clear",
                    "clearHistory" => "SearchKeyword.deleteAll",
                    "clearRssHistory" => "RssReadRecord.deleteAllRecord",
                    _ => "RssStar.deleteAll",
                };
                self.db.execute(&queries[key], [])?
            }
            "deleteRecord" => {
                let (name,): (String,) = serde_json::from_slice(input)?;
                self.db
                    .execute(&queries["ReadRecord.deleteByName"], [name])?
            }
            "deleteBookmark" | "deleteServer" => {
                let (id,): (i64,) = serde_json::from_slice(input)?;
                let key = if action == "deleteBookmark" {
                    "Bookmark.deleteByTime"
                } else {
                    "Server.delete"
                };
                self.db.execute(&queries[key], [id])?
            }
            "editBookmark" => {
                let (text, note, time): (String, String, i64) = serde_json::from_slice(input)?;
                self.db
                    .execute(&queries["Bookmark.updateText"], (text, note, time))?
            }
            "deleteHistory" => {
                let (word, usage, time): (String, i32, i64) = serde_json::from_slice(input)?;
                self.db.execute(
                    "DELETE FROM search_keywords WHERE word=? AND usage=? AND lastUseTime=?",
                    (word, usage, time),
                )?
            }
            "recordQuery" => {
                let (word, time): (String, i64) = serde_json::from_slice(input)?;
                if word.trim().is_empty() {
                    return Err("搜索词不能为空".into());
                }
                self.db
                    .execute(&queries["SearchKeyword.record"], (word, time))?
            }
            "deleteFavorite" => {
                let (origin, link): (String, String) = serde_json::from_slice(input)?;
                self.db
                    .execute(&queries["RssStar.deleteByOriginAndLink"], (origin, link))?
            }
            "deleteFavoriteGroup" => {
                let (group,): (String,) = serde_json::from_slice(input)?;
                self.db
                    .execute(&queries["RssStar.deleteByGroup"], [group])?
            }
            "editFavorite" => {
                let (title, group, time, origin, link): (String, String, i64, String, String) =
                    serde_json::from_slice(input)?;
                let count = self
                    .db
                    .execute(&queries["RssStar.edit"], (title, group, time, origin, link))?;
                if count == 0 {
                    return Err("收藏已删除".into());
                }
                count
            }
            "elapsed" | "saveGroup" | "deleteGroup" | "showGroup" | "orderGroups"
            | "confirmGroups" | "assignGroups" | "setGroups" | "setUpdates" | "setOrder"
            | "moveTop" | "saveDetails" | "importBook" | "switchSource" | "refreshDirectory"
            | "editBook" => return self.shelf(action, input),
            _ => return self.rules(action, input),
        };
        Ok(serde_json::to_vec(&count)?)
    }
}

#[test]
fn startup_expiry_obeys_search_preference_and_keeps_history_and_permanent_data() -> Result<()> {
    let mut db = Store::open(":memory:", true, "zh_CN", str::cmp)?;
    db.application(
        "importSources",
        br#"[false,false,1,[{"bookSourceUrl":"s","bookSourceName":"S"}]]"#,
    )?;
    for (url, time) in [("old", 9), ("day", 10), ("recent", 11)] {
        let args = serde_json::json!(["s",1,"A",time,[{"origin":"s","name":"A","bookUrl":url}]]);
        db.application("cacheCover", &serde_json::to_vec(&args)?)?;
    }
    db.db.execute_batch(
        "INSERT INTO caches(key,value,deadline) VALUES
         ('text:4:book1','offline',0),('sourceVariable_s','saved',0),
         ('expired','old',86400009),('boundary','current',86400010);
         INSERT INTO search_keywords(word,usage,lastUseTime) VALUES('A',5,1);",
    )?;
    assert!(db.application("clearExpired", b"[-1,true]").is_err());
    assert!(db.application("clearExpired", b"[86400010]").is_err());
    let keys = |db: &Store, sql: &str| -> rusqlite::Result<Vec<String>> {
        db.db.prepare(sql)?.query_map([], |r| r.get(0))?.collect()
    };
    let cache = "SELECT key FROM caches ORDER BY key";
    let candidates = "SELECT bookUrl FROM searchBooks ORDER BY time";
    db.application("clearExpired", b"[86400010,false]")?;
    assert_eq!(keys(&db, candidates)?, ["old", "day", "recent"]);
    assert_eq!(
        keys(&db, cache)?,
        ["boundary", "sourceVariable_s", "text:4:book1"]
    );
    db.db.execute_batch(
        "CREATE TEMP TRIGGER deny_expiry BEFORE DELETE ON searchBooks
         BEGIN SELECT RAISE(ABORT, 'busy'); END;",
    )?;
    assert!(db.application("clearExpired", b"[86400011,true]").is_err());
    assert_eq!(keys(&db, cache)?.len(), 3);
    db.db.execute_batch("DROP TRIGGER deny_expiry;")?;
    db.application("clearExpired", b"[86400010,true]")?;
    assert_eq!(keys(&db, candidates)?, ["day", "recent"]);
    assert_eq!(keys(&db, "SELECT word FROM search_keywords")?, ["A"]);
    Ok(())
}

#[test]
fn shrink_database_preserves_records_and_rejects_an_open_transaction() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("book.db");
    let mut db = Store::open(path.to_str().unwrap(), true, "zh_CN", str::cmp)?;
    db.application("elapsed", br#"["book",30,50]"#)?;
    db.db.execute_batch(
        "CREATE TABLE vacancy(data BLOB);
         INSERT INTO vacancy VALUES(zeroblob(262144));
         DROP TABLE vacancy;",
    )?;
    let free = |db: &Store| {
        db.db
            .query_row("PRAGMA freelist_count", [], |r| r.get::<_, i32>(0))
    };
    assert!(free(&db)? > 0);
    db.begin()?;
    assert!(db.application("shrinkDatabase", b"[]").is_err());
    assert!(db.in_transaction());
    db.end(false)?;
    assert!(db.application("shrinkDatabase", b"[1]").is_err());
    assert_eq!(db.application("shrinkDatabase", b"[]")?, "[null,[]]");
    assert_eq!(free(&db)?, 0);
    assert_eq!(db.records("", 0)?.total, 20);
    Ok(())
}

#[test]
fn flutter_actions_commit_changes_and_reject_unscoped_deletes() -> Result<()> {
    let mut db = Store::open(":memory:", true, "zh_CN", str::cmp)?;
    let apply = |db: &mut Store, action: &str, payload: &[u8]| -> Result<Value> {
        Ok(serde_json::from_str(&db.application(action, payload)?)?)
    };
    assert_eq!(
        apply(&mut db, "elapsed", br#"["book",30,50]"#)?[1][0],
        "readRecord"
    );
    assert!(db.application("clearRecords", br#"["book"]"#).is_err());
    assert_eq!(db.records("", 0)?.total, 20);
    assert!(!db.in_transaction());
    assert_eq!(apply(&mut db, "deleteRecord", br#"["book"]"#)?[0], 1);
    assert_eq!(db.records("", 0)?.total, 0);
    assert!(db.application("write", b"[]").is_err());
    assert_eq!(apply(&mut db, "groups", b"[]")?[0][0][0], "groupId");
    Ok(())
}

#[test]
fn epub_tag_toggles_keep_other_bits_and_reject_stale_settings() -> Result<()> {
    let mut db = Store::open(":memory:", true, "zh_CN", str::cmp)?;
    db.db.execute(
        "INSERT INTO books(bookUrl,origin,readConfig) VALUES ('x.epub','loc_book','{\"delTag\":9}')",
        [],
    )?;
    let update = |tag: i64| serde_json::to_vec(&("x.epub", "loc_book", r#"{"delTag":9}"#, tag));
    assert!(db.application("bookEpubTag", &update(6)?).is_err());
    db.application("bookEpubTag", &update(4)?)?;
    assert!(db.application("bookEpubTag", &update(2)?).is_err());
    let tags: i64 = db.db.query_row(
        "SELECT json_extract(readConfig,'$.delTag') FROM books",
        [],
        |row| row.get(0),
    )?;
    assert_eq!(tags, 13);
    Ok(())
}

#[test]
fn animation_preserves_book_settings_and_rejects_stale_edits() -> Result<()> {
    let mut db = Store::open(":memory:", true, "zh_CN", str::cmp)?;
    db.db.execute(
        "INSERT INTO books(bookUrl,origin,readConfig) VALUES ('a','b','{}')",
        [],
    )?;
    assert!(
        db.application("bookSpeech", br#"["a","b","{}","https://example.invalid"]"#)
            .is_err()
    );
    let update = br#"["a","b","{}",3]"#;
    assert!(
        db.application("bookAnimation", br#"["a","b","{}",5]"#)
            .is_err()
    );
    db.application("bookAnimation", update)?;
    assert!(db.application("bookAnimation", update).is_err());
    let mut config = serde_json::json!({"pageAnim":3});
    for (key, value) in [
        ("bookReflow", Value::Bool(true)),
        ("bookReplace", Value::Bool(false)),
        ("bookAnimation", Value::Null),
    ] {
        let input = serde_json::to_vec(&("a", "b", config.to_string(), value))?;
        db.application(key, &input)?;
        let saved: String = db
            .db
            .query_row("SELECT readConfig FROM books", [], |r| r.get(0))?;
        config = serde_json::from_str(&saved)?;
    }
    assert_eq!(
        config,
        serde_json::json!({"useReplaceRule":false,"reSegment":true})
    );
    let style = |value: &str| serde_json::to_vec(&("a", "b", config.to_string(), value));
    assert!(db.application("bookImageStyle", &style("OTHER")?).is_err());
    db.application("bookImageStyle", &style("SINGLE")?)?;
    let saved: String = db
        .db
        .query_row("SELECT readConfig FROM books", [], |row| row.get(0))?;
    assert_eq!(
        serde_json::from_str::<Value>(&saved)?,
        serde_json::json!({"useReplaceRule":false,"reSegment":true,"imageStyle":"SINGLE","pageAnim":0})
    );
    Ok(())
}

#[test]
fn checking_sources_preserves_rules_and_versions_and_rejects_stale_results() -> Result<()> {
    use serde_json::json;
    let mut db = Store::open(":memory:", true, "zh_CN", str::cmp)?;
    let input = json!([false, true, 101, [{
        "bookSourceUrl": "a", "bookSourceName": "A", "lastUpdateTime": 42, "customOrder": 23,
        "bookSourceGroup": "甲；乙，甲,网站失效,校验超时,搜索链接规则为空,发现规则为空",
        "bookSourceComment": "// Error: 旧错误\n\n用户\n\n备注", "ruleSearch":{"name":"h1"}
    }]]);
    db.application("importSources", &serde_json::to_vec(&input)?)?;
    let read = |db: &mut Store| -> Result<Value> {
        let rows: Vec<Vec<Value>> =
            serde_json::from_slice(&db.call("rows", "BookSource.all", b"[]")?)?;
        let mut result = json!({});
        for (name, value) in rows[0].iter().zip(&rows[1]) {
            result[name.as_str().unwrap()] = value.clone();
        }
        Ok(result)
    };
    let original = read(&mut db)?;
    let check = |db: &mut Store, data: Value| {
        db.application("recordSourceCheck", data.to_string().as_bytes())
    };
    for invalid in [
        json!([
            original,
            9,
            30,
            true,
            true,
            ["https://private.invalid/?key=123"]
        ]),
        json!([original, 9, 30, false, true, ["搜索失效"]]),
        json!([original, -1, 30, true, true, []]),
        json!([original, i64::MAX, 30, true, true, []]),
    ] {
        assert!(check(&mut db, invalid).is_err());
    }
    assert_eq!(read(&mut db)?, original);
    let failed = json!([original, 9, 30, true, false, ["搜索目录失效"]]);
    check(&mut db, failed.clone())?;
    let mut expected = original.clone();
    expected["bookSourceGroup"] = json!("甲,乙,发现规则为空,搜索目录失效");
    expected["bookSourceComment"] = json!("// Error: 搜索目录失效\n\n用户\n备注");
    expected["respondTime"] = json!(39);
    assert_eq!(read(&mut db)?, expected);
    assert!(check(&mut db, failed).is_err());
    check(
        &mut db,
        json!([expected, 5, 30, true, true, ["搜索链接规则为空"]]),
    )?;
    expected["bookSourceGroup"] = json!("甲,乙,搜索链接规则为空");
    expected["bookSourceComment"] = json!("用户\n备注");
    expected["respondTime"] = json!(5);
    assert_eq!(read(&mut db)?, expected);
    assert_eq!(
        db.import_versions("book_sources", &[("a".into(), 101)])?,
        [42]
    );
    db.db.execute(
        "UPDATE book_sources SET enabled=0 WHERE bookSourceUrl='a'",
        [],
    )?;
    assert!(check(&mut db, json!([expected, 1, 30, true, true, []])).is_err());
    expected["enabled"] = json!(0);
    assert_eq!(read(&mut db)?, expected);
    Ok(())
}

#[test]
fn web_deletion_checks_both_source_versions_and_all_rows_before_removal() -> Result<()> {
    use serde_json::json;
    for rss in [false, true] {
        let mut db = Store::open(":memory:", true, "zh_CN", str::cmp)?;
        let (table, key, name, lookup) = if rss {
            ("rssSources", "sourceUrl", "sourceName", "RssSource.all")
        } else {
            (
                "book_sources",
                "bookSourceUrl",
                "bookSourceName",
                "BookSource.all",
            )
        };
        let input = json!([rss, true, 101, [
            {key: "a", name: "A", "lastUpdateTime": 50, "customOrder": 0},
            {key: "b", name: "B", "lastUpdateTime": 51, "customOrder": 1,
             "ruleContent": if rss {json!("body")} else {json!({"content":"body", "nextContentUrl":"a"})}}
        ]]);
        db.application("importSources", &serde_json::to_vec(&input)?)?;
        let stored = db.call("rows", lookup, b"[]")?;
        let rows: Vec<Vec<Value>> = serde_json::from_slice(&db.snapshot_versions(table, stored)?)?;
        let as_object = |values: &[Value]| {
            let mut item = json!({});
            for (field, value) in rows[0].iter().zip(values) {
                item[field.as_str().unwrap()] = value.clone();
            }
            item["enabled"] = true.into();
            item
        };
        let mut batch = json!([
            rss,
            [[101, as_object(&rows[1])], [101, as_object(&rows[2])]]
        ]);
        if !rss {
            batch[1][1][1]["ruleContent"] = json!({"nextContentUrl":"a", "content":"body"});
        }
        let remove = |db: &mut Store, payload: &Value| {
            db.application("removeWebSources", payload.to_string().as_bytes())
        };
        for (field, value) in [
            ("lastUpdateTime", json!(101)),
            ("ruleContent", json!("other")),
        ] {
            let mut stale = batch.clone();
            stale[1][1][1][field] = value;
            assert!(remove(&mut db, &stale).is_err());
        }
        let mut wrong_revision = batch.clone();
        wrong_revision[1][1][0] = 99.into();
        assert!(remove(&mut db, &wrong_revision).is_err());
        db.db
            .execute(&format!("UPDATE {table} SET enabled=0 WHERE {key}='b'"), [])?;
        assert!(remove(&mut db, &batch).is_err());
        assert_eq!(db.import_versions(table, &[("a".into(), 101)])?, [50]);
        batch[1][1][1]["enabled"] = false.into();
        remove(&mut db, &batch)?;
        let remaining: Vec<Vec<Value>> = serde_json::from_slice(&db.call("rows", lookup, b"[]")?)?;
        assert_eq!(remaining.len(), 1);
        assert_eq!(db.import_versions(table, &[("a".into(), 101)])?, [101]);
    }
    Ok(())
}

#[test]
fn published_source_times_follow_commits_and_not_stale_or_deleted_revisions() -> Result<()> {
    use serde_json::json;
    let mut db = Store::open(":memory:", true, "zh_CN", str::cmp)?;
    let first = json!({"bookSourceUrl":"a","bookSourceName":"A","lastUpdateTime":"42"});
    let rss = json!({"sourceUrl":"a","sourceName":"R","lastUpdateTime":64});
    let add = json!([false, [[null, first]], 101]);
    db.application("reviewSources", &serde_json::to_vec(&add)?)?;
    db.application(
        "reviewSources",
        &serde_json::to_vec(&json!([true, [[null, rss]], 101]))?,
    )?;
    let versions =
        |store: &Store, kind: &str| store.import_versions(kind, &[("a".to_owned(), 101)]);
    assert_eq!(versions(&db, "book_sources")?, [42]);
    assert_eq!(versions(&db, "rssSources")?, [64]);
    assert_eq!(
        db.import_versions("book_sources", &[("a".into(), 102)])?,
        [102]
    );
    let ignored = json!([false, false, 321, [first]]);
    db.application("importSources", &serde_json::to_vec(&ignored)?)?;
    let failure = json!([false, true, 322, [first, {"bookSourceUrl":"b"}]]);
    assert!(
        db.application("importSources", &serde_json::to_vec(&failure)?)
            .is_err()
    );
    assert_eq!(versions(&db, "book_sources")?, [42]);
    assert!(db.source_for_result("a", 42, false).is_err());
    assert_eq!(db.source_for_result("a", 101, false)?.0, "A");
    db.application("removeSources", br#"[true,["a"]]"#)?;
    assert_eq!(versions(&db, "book_sources")?, [101]);
    assert_eq!(versions(&db, "rssSources")?, [64]);
    db.application(
        "reviewSources",
        br#"[false,[[null,{"bookSourceUrl":"a","bookSourceName":"NEW"}]],101]"#,
    )?;
    assert_eq!(versions(&db, "book_sources")?, [0]);
    db.db.execute(
        "UPDATE caches SET value='bad' WHERE key='importVersion:book_sources:a'",
        [],
    )?;
    assert_eq!(versions(&db, "book_sources")?, [101]);
    db.db.execute("DELETE FROM caches", [])?;
    assert_eq!(versions(&db, "rssSources")?, [101]);
    Ok(())
}

#[test]
fn speech_import_compares_milliseconds_and_keeps_revision_checks() -> Result<()> {
    let mut db = Store::open(":memory:", true, "zh_CN", str::cmp)?;
    let revision = 1_750_000_000_000_500_i64;
    let times = |store: &Store, time| store.import_versions("httpTTS", &[("7".to_owned(), time)]);
    assert_eq!(times(&db, revision)?, [1_750_000_000_000]);
    assert_eq!(times(&db, 1_750_000_000_000)?, [1_750_000_000_000]);
    db.application("reviewRules", br#"["httpTts",[[null,{"id":7,"name":"A","url":"https://a","lastUpdateTime":55}]],1750000000000500]"#)?;
    assert_eq!(times(&db, revision)?, [55]);
    assert!(db.application("deleteSpeech", b"[7,55]").is_err());
    assert_eq!(times(&db, revision)?, [55]);
    db.application(
        "editSpeech",
        br#"[7,1750000000000500,{"name":"B","url":"https://b"},1750000000000500]"#,
    )?;
    assert!(
        db.application("deleteSpeech", b"[7,1750000000000500]")
            .is_err()
    );
    assert_eq!(times(&db, revision)?, [1_750_000_000_000]);
    db.application("deleteSpeech", b"[7,1750000000000501]")?;
    Ok(())
}

#[test]
fn reviewed_books_only_normalize_duplicate_or_out_of_range_source_orders() -> Result<()> {
    use serde_json::json;
    let mut db = Store::open(":memory:", true, "zh_CN", str::cmp)?;
    let book = |url: &str, order: i32| json!({"bookSourceUrl":url,"bookSourceName":url,"customOrder":order,"lastUpdateTime":27});
    let orders = |db: &Store| -> Result<Vec<(String, i32)>> {
        Ok(db
            .db
            .prepare("SELECT bookSourceUrl,customOrder FROM book_sources ORDER BY customOrder")?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?)
    };
    let review = |db: &mut Store, row: Value| {
        db.application(
            "reviewSources",
            json!([false, [[null, row]], 88]).to_string().as_bytes(),
        )
    };
    review(&mut db, book("A", 99999))?;
    review(&mut db, book("B", -99999))?;
    assert_eq!(orders(&db)?, [("B".into(), -99999), ("A".into(), 99999)]);
    review(&mut db, book("C", 99999))?;
    assert_eq!(
        orders(&db)?,
        [("B".into(), 0), ("A".into(), 1), ("C".into(), 2)]
    );
    review(&mut db, book("D", -100000))?;
    review(&mut db, book("E", 100000))?;
    assert_eq!(
        orders(&db)?,
        [
            ("D".into(), 0),
            ("B".into(), 1),
            ("A".into(), 2),
            ("C".into(), 3),
            ("E".into(), 4)
        ]
    );
    assert_eq!(
        db.import_versions("book_sources", &[("A".into(), 88)])?,
        [27]
    );
    db.application(
        "importSources",
        &serde_json::to_vec(&json!([false, false, 42, [book("F", 4)]]))?,
    )?;
    db.application(
        "reviewSources",
        br#"[true,[[null,{"sourceUrl":"feed","sourceName":"RSS","customOrder":100000}]],33]"#,
    )?;
    assert_eq!(orders(&db)?.last(), Some(&("F".into(), 4)));
    assert_eq!(
        db.db
            .query_row("SELECT customOrder FROM rssSources", [], |r| r
                .get::<_, i32>(0))?,
        100000
    );
    db.db.execute_batch("CREATE TRIGGER reject_order BEFORE UPDATE OF customOrder ON book_sources BEGIN SELECT RAISE(ABORT,'busy'); END;")?;
    assert!(review(&mut db, book("G", 4)).is_err());
    assert_eq!(orders(&db)?.len(), 6);
    assert_eq!(
        db.import_versions("book_sources", &[("G".into(), 88)])?,
        [88]
    );
    Ok(())
}

#[test]
fn source_editor_saves_return_exact_snapshots_for_subsequent_changes() -> Result<()> {
    use serde_json::json;
    for rss in [false, true] {
        let mut db = Store::open(":memory:", true, "zh_CN", str::cmp)?;
        let (key, name) = if rss {
            ("sourceUrl", "sourceName")
        } else {
            ("bookSourceUrl", "bookSourceName")
        };
        let save = |db: &mut Store, base: Value, draft: Value| -> Result<Value> {
            let input = serde_json::to_vec(&json!([rss, base, draft, 30]))?;
            let (rows, _): (Vec<Vec<Value>>, Value) =
                serde_json::from_str(&db.application("saveSourceDraft", &input)?)?;
            assert_eq!(rows.len(), 2);
            let mut result = json!({});
            for (field, value) in rows[0].iter().zip(&rows[1]) {
                result[field.as_str().unwrap()] = value.clone();
            }
            Ok(result)
        };
        let new = json!({key: "first", name: "A", "lastUpdateTime": 42});
        let stored = save(&mut db, Value::Null, new.clone())?;
        assert_eq!(stored["lastUpdateTime"], 30);
        assert!(save(&mut db, Value::Null, new.clone()).is_err());
        let moved = save(&mut db, stored.clone(), json!({key: "second", name: "B"}))?;
        assert_eq!(moved[key], "second");
        assert_eq!(moved["lastUpdateTime"], 31);
        assert!(save(&mut db, stored, new.clone()).is_err());
        let updated = save(&mut db, moved.clone(), json!({key: "second", name: "C"}))?;
        assert_eq!(updated[name], "C");
        assert_eq!(updated["lastUpdateTime"], 32);
        assert!(save(&mut db, moved, new).is_err());
    }
    Ok(())
}

#[test]
fn only_explicit_edits_move_source_addresses_and_preserve_rss_content() -> Result<()> {
    use serde_json::json;
    for rss in [false, true] {
        let mut db = Store::open(":memory:", true, "zh_CN", str::cmp)?;
        let (key, name, lookup) = if rss {
            ("sourceUrl", "sourceName", "RssSource.all")
        } else {
            ("bookSourceUrl", "bookSourceName", "BookSource.all")
        };
        let initial = json!([rss, true, 30, [
            {key: "old", name: "A", "customOrder": 1, "lastUpdateTime": 9},
            {key: "taken", name: "B", "customOrder": 2}
        ]]);
        db.application("importSources", &serde_json::to_vec(&initial)?)?;
        let rows: Vec<Vec<Value>> = serde_json::from_slice(&db.call("rows", lookup, b"[]")?)?;
        let mut original = json!({});
        for (field, value) in rows[0].iter().zip(&rows[1]) {
            original[field.as_str().unwrap()] = value.clone();
        }
        db.db.execute_batch(
            "INSERT INTO caches(key,value,deadline) VALUES ('sourceVariable_old','v',0);
             INSERT INTO rssArticles(origin,sort,title,link,[order],read) VALUES ('old','s','article','link',1,0);
             INSERT INTO rssStars(origin,sort,title,starTime,link) VALUES ('old','s','saved',1,'link'),('conflict','s','keep',1,'link');",
        )?;
        let draft = |url, title| json!({key: url, name: title});
        let replacement = draft("new", "A2");
        let batch = json!([rss, [[original, replacement]], 40]);
        assert!(
            db.application("reviewSources", &serde_json::to_vec(&batch)?)
                .is_err()
        );
        let edit = |db: &mut Store, base: &Value, row: Value| {
            db.application(
                "editSource",
                json!([rss, base, row, 40]).to_string().as_bytes(),
            )
        };
        assert!(edit(&mut db, &original, draft("taken", "B")).is_err());
        assert!(edit(&mut db, &original, draft("new", "")).is_err());
        let mut stale = original.clone();
        stale["customOrder"] = 10.into();
        assert!(edit(&mut db, &stale, replacement.clone()).is_err());
        if rss {
            assert!(edit(&mut db, &original, draft("conflict", "A")).is_err());
        }
        assert_eq!(db.source_variable("old")?, "v");
        edit(&mut db, &original, replacement.clone())?;
        assert!(edit(&mut db, &original, replacement).is_err());
        assert_eq!(db.source_variable("old")?, "");
        let rows: Vec<Vec<Value>> = serde_json::from_slice(&db.call("rows", lookup, b"[]")?)?;
        let field = |name| rows[0].iter().position(|v| v == name).unwrap();
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[1][field(key)], "new");
        assert_eq!(rows[1][field(name)], "A2");
        assert_eq!(rows[1][field("lastUpdateTime")], 40);
        assert_eq!(rows[2][field(key)], "taken");
        for (table, title) in [("rssArticles", "article"), ("rssStars", "saved")] {
            let origin: String = db.db.query_row(
                &format!("SELECT origin FROM {table} WHERE title=?"),
                [title],
                |row| row.get(0),
            )?;
            assert_eq!(origin, if rss { "new" } else { "old" });
        }
    }
    Ok(())
}

#[test]
fn reviewed_import_checks_both_new_and_replaced_sources() -> Result<()> {
    use serde_json::json;
    let mut db = Store::open(":memory:", true, "zh_CN", str::cmp)?;
    let first = json!({"sourceUrl":"a","sourceName":"A"});
    let next = json!({"sourceUrl":"b","sourceName":"B"});
    let add = serde_json::to_vec(&json!([true, [[null, first]], 1]))?;
    db.application("reviewSources", &add)?;
    assert!(db.application("reviewSources", &add).is_err());
    let stale = json!([true, [[null, next], [first, first]], 2]);
    assert!(
        db.application("reviewSources", &serde_json::to_vec(&stale)?)
            .is_err()
    );
    assert_eq!(
        db.db
            .query_row("SELECT count(*) FROM rssSources", [], |row| row
                .get::<_, i64>(0))?,
        1
    );
    Ok(())
}

#[test]
fn reviewed_rules_keep_ids_and_abort_when_preview_changed() -> Result<()> {
    use serde_json::json;
    let mut db = Store::open(":memory:", true, "zh_CN", str::cmp)?;
    let rule = json!({"id":42,"name":"A","rule":"^A","enable":false});
    let add = json!(["txtRule", [[null, rule]], 1]);
    db.application("reviewRules", &serde_json::to_vec(&add)?)?;
    assert!(
        db.application("reviewRules", &serde_json::to_vec(&add)?)
            .is_err()
    );
    let rows: Vec<Value> = serde_json::from_str(&db.rule_list(true, Some("42"))?)?;
    let edited = json!({"id":42,"name":"B","rule":"^B"});
    let update = json!(["txtRule", [[rows[0], edited]], 2]);
    db.application("reviewRules", &serde_json::to_vec(&update)?)?;
    let stale = json!(["txtRule", [[null, {"id":43,"name":"C","rule":"C"}], [rows[0], rule]], 3]);
    assert!(
        db.application("reviewRules", &serde_json::to_vec(&stale)?)
            .is_err()
    );
    assert_eq!(db.rule_list(true, Some("43"))?, "[]");
    let saved: Value = serde_json::from_str(&db.rule_list(true, Some("42"))?)?;
    assert_eq!(saved[0]["name"], "B");
    assert_eq!(saved[0]["enabled"], false);
    Ok(())
}

#[test]
fn android_toc_defaults_keep_order_and_do_not_replace_local_rules() -> Result<()> {
    let mut db = Store::open(":memory:", true, "zh_CN", str::cmp)?;
    db.application("seedToc", b"[]")?;
    let rows: Vec<Value> = serde_json::from_str(&db.rule_list(true, None)?)?;
    assert_eq!(rows.len(), 26);
    assert_eq!(rows[0]["id"], "-1");
    assert_eq!(rows[25]["id"], "-100");
    assert_eq!(rows[25]["enabled"], false);
    assert_eq!(db.toc_patterns()?.len(), 12);
    for row in rows {
        fancy_regex::RegexBuilder::new(row["rule"].as_str().unwrap())
            .delegate_size_limit(2 << 20)
            .build()?;
    }
    db.db.execute("DELETE FROM txtTocRules WHERE id=-1", [])?;
    db.application("seedToc", b"[]")?;
    assert_eq!(db.rule_list(true, Some("-1"))?, "[]");
    Ok(())
}

#[test]
fn legacy_cover_rule_reads_only_the_active_public_fields() -> Result<()> {
    let mut db = Store::open(":memory:", false, "zh_CN", str::cmp)?;
    db.db.execute(
        "INSERT INTO caches VALUES ('funreadCoverRuleConfig',?,0)",
        [r#"{"enable":false,"searchUrl":"https://example.invalid","coverRule":"img@src","header":"private"}"#],
    )?;
    let rule: Value = serde_json::from_str(&db.application("legacyCoverRule", b"[]")?)?;
    assert_eq!(
        rule[0],
        serde_json::json!({
            "enable":false,"searchUrl":"https://example.invalid","coverRule":"img@src"
        })
    );
    db.db.execute("UPDATE caches SET deadline=1", [])?;
    assert_eq!(db.application("legacyCoverRule", b"[]")?, "[null,[]]");
    db.db
        .execute("UPDATE caches SET value='broken', deadline=0", [])?;
    assert_eq!(db.application("legacyCoverRule", b"[]")?, "[null,[]]");
    assert!(db.application("legacyCoverRule", br#"["other"]"#).is_err());
    Ok(())
}

#[test]
fn filtered_shelf_order_keeps_hidden_slots_and_rejects_stale_rows() -> Result<()> {
    let mut store = Store::open(":memory:", false, "zh_CN", str::cmp)?;
    store.db.execute_batch(
        "INSERT INTO books(bookUrl,origin,name,author,[order]) VALUES
         ('a','site','A','',-7),('b','site','B','',2),('c','site','C','',20),('d','site','D','',20);",
    )?;
    let rows = |before| {
        serde_json::to_vec(&serde_json::json!([
            [["c", "site", "C", ""], 20],
            [["d", "site", "D", ""], 20],
            [["a", "site", "A", ""], before]
        ]))
    };
    assert!(store.application("orderSelectedBooks", &rows(-6)?).is_err());
    store.application("orderSelectedBooks", &rows(-7)?)?;
    let mut stmt = store
        .db
        .prepare("SELECT [order] FROM books ORDER BY bookUrl")?;
    let orders = stmt
        .query_map([], |row| row.get(0))?
        .collect::<rusqlite::Result<Vec<i32>>>()?;
    assert_eq!(orders, [21, 2, -7, 20]);
    Ok(())
}
