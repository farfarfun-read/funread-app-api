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

impl Store {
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
                "audioChapter" => self.audio_chapter(input)?,
                "fileOwner" => self.file_owner(input)?,
                "pendingProgress" => self.pending_progress(input)?,
                "replacements" => self.all_replacements()?,
                "sourceGroups" => {
                    serde_json::to_vec(&self.source_groups(serde_json::from_slice(input)?)?)?
                }
                "searchSources" => self.search_sources(serde_json::from_slice(input)?)?,
                "cachedMedia" => self.media_list(input)?,
                "liveMedia" => self.live_media()?,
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
                    let selected = crate::api::chapters::source_chapter(
                        index, total, &title, &titles, false,
                    )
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

    fn source_variable(&self, url: &str) -> Result<String> {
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

    fn change(&self, action: &str, input: &[u8]) -> Result<Vec<u8>> {
        let queries = &self.catalog.queries;
        let count = match action {
            "reindexText" | "changeCharset" => {
                self.reindex_text(input, action == "changeCharset")?
            }
            "reverseToc" => self.reverse_toc(input)?,
            "splitLongChapter" => {
                let (url, key, split): (String, String, bool) = serde_json::from_slice(input)?;
                let rule: String = self.db.query_row(
                    "UPDATE books SET readConfig=json_patch(coalesce(readConfig,'{}'),
                     json_object('splitLongChapter',json(?))) WHERE bookUrl=? AND origin='loc_book'
                     RETURNING coalesce(tocUrl,'')",
                    params![split.to_string(), url],
                    |r| r.get(0),
                )?;
                if rule.is_empty() {
                    return Err("请先选择 TXT 目录规则".into());
                }
                self.reindex_text(&serde_json::to_vec(&(url, key, rule))?, false)?
            }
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
            "cacheText" | "cacheMedia" | "refreshAfter" | "refreshAll" => {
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
                count
            }
            "clearText" => {
                let (url,): (String,) = serde_json::from_slice(input)?;
                self.clear_text(&url)?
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
            "cacheCandidates" => self.cache_candidates(input)?,
            "onlineBook" | "previewOnline" | "switchOnline" | "autoRefresh" => {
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
            "editSource" | "reviewSources" => {
                let (rss, rows, mut revision): (bool, Vec<(Value, Value)>, i64) =
                    if action == "editSource" {
                        let (rss, base, draft, now): (bool, Value, Value, i64) =
                            serde_json::from_slice(input)?;
                        if base.is_null() {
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
                for (base, draft) in rows {
                    let url = draft[key].as_str().ok_or("缺少来源地址")?;
                    if base.is_null() {
                        if query.exists([url])? {
                            return Err("来源已存在，请重新打开".into());
                        }
                    } else {
                        if draft[key] != base[key] {
                            return Err("编辑时不可变更来源地址".into());
                        }
                        let mut result = query.query([url])?;
                        let row = result.next()?.ok_or("来源已删除")?;
                        for field in row.as_ref().column_names() {
                            use rusqlite::types::ValueRef;
                            let same = match row.get_ref(field)? {
                                ValueRef::Null => base[field].is_null(),
                                ValueRef::Integer(i) => {
                                    base[field] == i
                                        || base[field].as_bool().is_some_and(|v| i == i64::from(v))
                                }
                                ValueRef::Text(s) => {
                                    base[field].as_str().map(str::as_bytes) == Some(s)
                                }
                                _ => false,
                            };
                            if !same {
                                return Err("来源已变更，请重新打开".into());
                            }
                        }
                        revision = revision.max(
                            base["lastUpdateTime"]
                                .as_i64()
                                .unwrap_or_default()
                                .saturating_add(1),
                        );
                    }
                    drafts.push(draft);
                }
                self.import_sources(&serde_json::to_vec(&(rss, true, revision, drafts))?)?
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
                let count=self.db.execute("UPDATE httpTTS SET name=?,url=?,contentType=?,header=?,jsLib=?,lastUpdateTime=? WHERE id=? AND lastUpdateTime=?",
                    params![name,url,draft["contentType"].as_str(),draft["header"].as_str(),draft["jsLib"].as_str(),now,id,revision])?;
                if count != 1 {
                    return Err("语音服务已变更".into());
                }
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
                                "saveReplacement",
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
                            let version = time.max(revision.unwrap_or_default().saturating_add(1));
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
                }
                let feed: Feed = serde_json::from_slice(input)?;
                let exists: bool = self.db.query_row(
                    "SELECT EXISTS(SELECT 1 FROM rssSources WHERE sourceUrl=? AND lastUpdateTime=? AND enabled=1)",
                    (feed.origin, feed.revision), |row|row.get(0))?;
                if !exists {
                    return Err("订阅源已变更，请重新打开".into());
                }
                return self.save_articles(input);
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
                let (origin, link, revision, content): (String, String, i64, String) =
                    serde_json::from_slice(input)?;
                let count=self.db.execute("UPDATE rssArticles SET content=?1 WHERE origin=?2 AND link=?3 AND EXISTS(SELECT 1 FROM rssSources WHERE sourceUrl=?2 AND lastUpdateTime=?4 AND enabled=1)",params![content,origin,link,revision])?;
                if count != 1 {
                    return Err("文章或订阅源已变更".into());
                }
                self.db.execute(
                    "UPDATE rssStars SET content=? WHERE origin=? AND link=?",
                    params![content, origin, link],
                )?;
                count
            }
            "starArticle" => {
                let (origin, link, time): (String, String, i64) = serde_json::from_slice(input)?;
                let count = self.db.execute(
                    "INSERT INTO rssStars(origin,sort,title,starTime,link,pubDate,description,content,image,variable)
                     SELECT origin,sort,title,?3,link,pubDate,description,content,image,variable FROM rssArticles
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
            "progress" => {
                let (url, source, kind, chapter, index, pos, time): (
                    String,
                    String,
                    i32,
                    String,
                    i32,
                    i32,
                    i64,
                ) = serde_json::from_slice(input)?;
                let title: String = self.db.query_row(
                    "SELECT title FROM chapters WHERE bookUrl=? AND [index]=? AND url=?",
                    params![url, index, chapter],
                    |r| r.get(0),
                )?;
                let count = self.db.execute(
                    &queries["Book.saveReaderProgress"],
                    params![time, index, pos, title, url, source, kind & 504, chapter],
                )?;
                if count != 1 {
                    return Err("阅读进度或目录已变更".into());
                }
                count
            }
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
                self.db
                    .execute(&queries["RssStar.edit"], (title, group, time, origin, link))?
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
