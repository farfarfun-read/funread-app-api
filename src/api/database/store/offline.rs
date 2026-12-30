use super::{Result, Store};
use rusqlite::{OptionalExtension, params};
use std::path::PathBuf;

// Length-prefix the book URL so clearing a book also works with '#', '%' and nested URL prefixes.
pub(super) fn prefix(url: &str) -> String {
    format!("text:{}:{url}:", url.len())
}

fn media_prefix(url: &str) -> String {
    format!("media:{}:{url}:", url.len())
}

fn media_record(value: &str) -> Result<(String, usize, bool)> {
    let record: (String, usize, bool) = serde_json::from_str(value)?;
    let (id, count, audio) = &record;
    if id.len() != 36
        || !id.bytes().enumerate().all(|(i, b)| {
            if matches!(i, 8 | 13 | 18 | 23) {
                b == b'-'
            } else {
                b.is_ascii_hexdigit()
            }
        })
        || !(1..=4000).contains(count)
        || (*audio && *count != 1)
    {
        return Err("无效的离线媒体记录".into());
    }
    Ok(record)
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct ChapterChanges {
    previous_title: String,
    previous_variable: Option<String>,
    title: String,
    variable: Option<String>,
    previous_book_variable: Option<String>,
    book_variable: Option<String>,
}

pub(super) fn validate_image_positions(text: &str, anchors: &[usize]) -> Result<()> {
    if anchors.len() > 65536 || !anchors.is_sorted() {
        return Err("章节插图位置无效".into());
    }
    let mut units = text.encode_utf16().peekable();
    let mut at = 0;
    for &anchor in anchors {
        if units.by_ref().take(anchor - at).count() != anchor - at
            || matches!(units.peek(), Some(0xdc00..=0xdfff))
        {
            return Err("章节插图位置无效".into());
        }
        at = anchor;
    }
    Ok(())
}

impl Store {
    pub(super) fn reversed_toc(&self, url: &str) -> Result<bool> {
        Ok(self.db.query_row(
            "SELECT CASE WHEN json_valid(readConfig) THEN
             coalesce(json_extract(readConfig,'$.reverseToc'),0) ELSE 0 END
             FROM books WHERE bookUrl=?",
            [url],
            |r| r.get(0),
        )?)
    }

    pub(super) fn reverse_toc(&self, input: &[u8]) -> Result<usize> {
        #[derive(serde::Deserialize)]
        struct Request {
            book: [String; 4],
            revision: i64,
            anchor: (usize, String),
            reversed: bool,
        }
        let Request {
            book: [url, origin, name, author],
            revision,
            anchor: (index, key),
            reversed,
        } = serde_json::from_slice(input)?;
        if self.reversed_toc(&url)? == reversed {
            return Err("目录顺序已变更，请重新打开".into());
        }
        let count = self.db.execute(
            "UPDATE books SET readConfig=json_patch(coalesce(readConfig,'{}'),
             json_object('reverseToc',json(?1))) WHERE bookUrl=?2 AND origin=?3 AND name=?4 AND author=?5
             AND lastCheckTime=?6 AND EXISTS (SELECT 1 FROM chapters WHERE bookUrl=?2 AND [index]=?7 AND url=?8)",
            params![reversed.to_string(),url,origin,name,author,revision,index,key],
        )?;
        if count != 1 {
            return Err("目录已变更，请重新打开".into());
        }
        self.reverse_entries(&url)
    }

    // Keep chapter URLs unchanged: cached text, edits and media use those keys.
    pub(super) fn reverse_entries(&self, url: &str) -> Result<usize> {
        let n: usize = self.db.query_row(
            "SELECT count(*) FROM chapters WHERE bookUrl=? HAVING min([index])=0 AND max([index])=count(*)-1",
            [url],
            |r| r.get(0),
        ).optional()?.ok_or("目录为空或章节序号不连续")?;
        let invalid = self.db.prepare_cached(
            "SELECT 1 FROM bookmarks m JOIN books b ON b.name=m.bookName AND b.author=m.bookAuthor
             WHERE b.bookUrl=? AND (m.chapterIndex<0 OR m.chapterIndex>=?)",
        )?.exists((url, n))?;
        if invalid {
            return Err("书签对应的章节不存在，已保留原目录".into());
        }
        // Move through negative indices to respect the unique (bookUrl,index) constraint.
        self.db.execute(
            "UPDATE chapters SET [index]=-1-[index] WHERE bookUrl=?",
            [url],
        )?;
        self.db.execute(
            "UPDATE chapters SET [index]=?+[index] WHERE bookUrl=?",
            (n, url),
        )?;
        let count = self.db.execute(
            "UPDATE books SET durChapterIndex=?1-1-durChapterIndex,
             latestChapterTitle=(SELECT title FROM chapters WHERE bookUrl=?2 AND [index]=?1-1)
             WHERE bookUrl=?2 AND durChapterIndex>=0 AND durChapterIndex<?1 AND totalChapterNum=?1",
            (n, url),
        )?;
        if count != 1 {
            return Err("阅读进度或章节总数已变更，已保留原目录".into());
        }
        self.db.execute(
            "UPDATE bookmarks SET chapterIndex=?1-1-chapterIndex WHERE (bookName,bookAuthor)=
             (SELECT name,author FROM books WHERE bookUrl=?2)",
            (n, url),
        )?;
        self.db.execute(
            "UPDATE caches SET value=json_array(json_extract(value,'$[1]'),json_extract(value,'$[0]'))
             WHERE key='downloadRange:'||?",
            [url],
        )?;
        Ok(n)
    }

    pub(crate) fn export_root(&self) -> Result<PathBuf> {
        let file = PathBuf::from(self.db.path().ok_or("书库已关闭")?);
        Ok(file.parent().ok_or("无效书库路径")?.join("exports"))
    }

    pub(super) fn chapter_edit(&self, url: &str, index: i32, key: &str) -> Result<Option<String>> {
        Ok(self
            .db
            .query_row(
                "SELECT value FROM caches WHERE key=? AND EXISTS
             (SELECT 1 FROM chapters WHERE bookUrl=? AND [index]=? AND url=?)",
                params![format!("edit:{}{}", prefix(url), key), url, index, key],
                |row| row.get(0),
            )
            .optional()?)
    }

    fn update_chapter_words(&self, url: &str, index: i32, text: Option<&str>) -> Result<()> {
        let label = text
            .filter(|s| !s.is_empty())
            .map(|s| crate::api::books::word_count_label(s.encode_utf16().count() as i32, None));
        self.db.execute(
            "UPDATE chapters SET wordCount=?1 WHERE bookUrl=?2 AND [index]=?3
             AND EXISTS(SELECT 1 FROM books WHERE bookUrl=?2 AND origin!='loc_book' AND (type & 96)=0)",
            params![label, url, index],
        )?;
        Ok(())
    }

    pub(super) fn edit_chapter(&self, input: &[u8]) -> Result<usize> {
        #[derive(serde::Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Draft {
            url: String,
            index: i32,
            key: String,
            old: Option<String>,
            text: Option<String>,
            rename: Option<(String, String)>,
            #[serde(default)]
            count_words: bool,
        }
        let Draft {
            url,
            index,
            key,
            old,
            text,
            rename,
            count_words,
        } = serde_json::from_slice(input)?;
        if self.chapter_edit(&url, index, &key)? != old {
            return Err("章节修改已更新，请重新打开".into());
        }
        if let Some((before, after)) = rename {
            if after.trim().is_empty() || after.len() > 4096 {
                return Err("标题为空或过长".into());
            }
            if self.db.execute(
                "UPDATE chapters SET title=? WHERE bookUrl=? AND [index]=? AND url=? AND title=?",
                params![after, url, index, key, before],
            )? != 1
            {
                return Err("章节标题已变更".into());
            }
            // A title-only edit has no edited body. Remember the original
            // name until it is restored or the book's edits are discarded.
            let marker = format!("rename:{}{}", prefix(&url), key);
            self.db.execute(
                "INSERT OR IGNORE INTO caches(key,value,deadline)
                 SELECT ?,?,0 FROM books WHERE bookUrl=? AND origin!='loc_book'",
                params![marker, before, url],
            )?;
            self.db.execute(
                "DELETE FROM caches WHERE key=? AND value=?",
                params![marker, after],
            )?;
            self.update_chapter_title(&url, index, &after)?;
        }
        self.db.execute(
            "DELETE FROM caches WHERE key=?",
            [format!("prefetch:{}{}", prefix(&url), key)],
        )?;
        let id = format!("edit:{}{}", prefix(&url), key);
        if let Some(text) = text {
            if text.trim().is_empty() || text.len() > 32 << 20 {
                return Err("章节为空或过大".into());
            }
            let count = self.db.execute(
                "INSERT OR REPLACE INTO caches(key,value,deadline)
                 SELECT ?,?,0 FROM chapters WHERE bookUrl=? AND [index]=? AND url=?",
                params![id, text, url, index, key],
            )?;
            if count != 1 {
                return Err("章节已变更".into());
            }
            if count_words {
                self.update_chapter_words(&url, index, Some(&text))?;
            }
            Ok(count)
        } else if old.is_some() {
            let removed = self.db.execute("DELETE FROM caches WHERE key=?", [id])?;
            if count_words {
                let original = self.cached_text(&url, index, &key)?;
                self.update_chapter_words(&url, index, original.as_deref())?;
            }
            Ok(removed)
        } else {
            Ok(0)
        }
    }

    pub(super) fn has_chapter_edits(&self, url: &str) -> Result<bool> {
        Ok(self
            .db
            .prepare_cached(
                "SELECT 1 FROM caches WHERE substr(key,1,length(?1))=?1 OR substr(key,1,length(?2))=?2",
            )?
            .exists([format!("edit:{}", prefix(url)), format!("rename:{}", prefix(url))])?)
    }

    pub(super) fn remove_chapter_edits(&self, url: &str) -> Result<()> {
        self.db.execute(
            "DELETE FROM caches WHERE substr(key,1,length(?1))=?1 OR substr(key,1,length(?2))=?2
             OR substr(key,1,length(?3))=?3",
            [
                format!("edit:{}", prefix(url)),
                format!("nr:{}", prefix(url)),
                format!("rename:{}", prefix(url)),
            ],
        )?;
        Ok(())
    }

    pub(crate) fn keep_title(&self, url: &str, key: &str) -> Result<bool> {
        Ok(self
            .db
            .prepare_cached("SELECT 1 FROM caches WHERE key=?")?
            .exists([format!("nr:{}{}", prefix(url), key)])?)
    }

    pub(super) fn set_keep_title(&self, input: &[u8]) -> Result<usize> {
        let (url, index, key, keep): (String, i32, String, bool) = serde_json::from_slice(input)?;
        if !self
            .db
            .prepare_cached("SELECT 1 FROM chapters WHERE bookUrl=? AND [index]=? AND url=?")?
            .exists(params![url, index, key])?
        {
            return Err("章节已变更".into());
        }
        let id = format!("nr:{}{}", prefix(&url), key);
        Ok(if keep {
            self.db.execute(
                "INSERT OR REPLACE INTO caches(key,value,deadline) VALUES(?,'1',0)",
                [id],
            )?
        } else {
            self.db.execute("DELETE FROM caches WHERE key=?", [id])?
        })
    }

    pub(crate) fn cached_text(&self, url: &str, index: i32, key: &str) -> Result<Option<String>> {
        Ok(self.cached_chapter(url, index, key)?.map(|page| page.0))
    }

    pub(crate) fn cached_chapter(
        &self,
        url: &str,
        index: i32,
        key: &str,
    ) -> Result<Option<super::local::ChapterPage>> {
        Ok(self
            .cached_chapter_with_edit(url, index, key)?
            .map(|(page, _)| page))
    }

    // Read the edit marker and chapter in the same snapshot. Export must
    // distinguish user-entered literal entity text from old network responses.
    pub(crate) fn cached_chapter_with_edit(
        &self,
        url: &str,
        index: i32,
        key: &str,
    ) -> Result<Option<(super::local::ChapterPage, bool)>> {
        if let Some(text) = self.chapter_edit(url, index, key)? {
            return Ok(Some(((text, Vec::new(), Vec::new()), true)));
        }
        let row = self
            .db
            .query_row(
                "SELECT t.value, p.value FROM chapters c JOIN caches t ON t.key=?4 || c.url
             LEFT JOIN caches p ON p.key='img:' || t.key
             WHERE c.bookUrl=?1 AND c.[index]=?2 AND c.url=?3",
                params![url, index, key, prefix(url)],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?)),
            )
            .optional()?;
        let Some((text, images)) = row else {
            return Ok(None);
        };
        let (urls, anchors) = images
            .as_deref()
            .map(serde_json::from_str)
            .transpose()?
            .unwrap_or_default();
        Ok(Some(((text, urls, anchors), false)))
    }

    pub(crate) fn export_media(
        &self,
        url: &str,
        key: &str,
        pictures: usize,
    ) -> Result<Option<String>> {
        let value = self
            .db
            .query_row(
                "SELECT value FROM caches WHERE key=?",
                [format!("{}{}", media_prefix(url), key)],
                |r| r.get::<_, String>(0),
            )
            .optional()?;
        let Some(value) = value else { return Ok(None) };
        let (id, count, audio) = media_record(&value)?;
        if audio || count != pictures {
            return Err("章节插图缓存无效".into());
        }
        Ok(Some(id))
    }

    pub(super) fn media_list(&self, input: &[u8]) -> Result<Vec<u8>> {
        let (url,): (String,) = serde_json::from_slice(input)?;
        let mut stmt=self.db.prepare_cached(
            "SELECT c.[index],c.url,t.value FROM chapters c JOIN caches t ON t.key=?2 || c.url WHERE c.bookUrl=?1")?;
        let rows = stmt
            .query_map((&url, media_prefix(&url)), |r| {
                Ok((
                    r.get::<_, i32>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(serde_json::to_vec(&rows)?)
    }

    pub(super) fn cleanup_media(&self, url: &str) -> Result<()> {
        self.db.execute("DELETE FROM caches WHERE substr(key,1,length(?1))=?1
            AND NOT EXISTS(SELECT 1 FROM chapters c WHERE c.bookUrl=?2 AND c.url=substr(caches.key,length(?1)+1))",
            (media_prefix(url),url))?;
        Ok(())
    }

    pub(super) fn live_media(&self) -> Result<Vec<u8>> {
        let mut stmt = self
            .db
            .prepare_cached("SELECT value FROM caches WHERE key GLOB 'media:*'")?;
        let rows = stmt
            .query_map([], |r| r.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(serde_json::to_vec(&rows)?)
    }

    fn update_chapter_title(&self, url: &str, index: i32, title: &str) -> Result<()> {
        self.db.execute(
            "UPDATE books SET durChapterTitle=CASE WHEN durChapterIndex=?2 THEN ?3 ELSE durChapterTitle END,
             latestChapterTitle=CASE WHEN totalChapterNum=?2+1 THEN ?3 ELSE latestChapterTitle END
             WHERE bookUrl=?1 AND (durChapterIndex=?2 OR totalChapterNum=?2+1)",
            params![url, index, title],
        )?;
        self.db.execute(
            "UPDATE bookmarks SET chapterName=? WHERE chapterIndex=? AND (bookName,bookAuthor)=
             (SELECT name,author FROM books WHERE bookUrl=?)",
            params![title, index, url],
        )?;
        Ok(())
    }

    fn apply_chapter_changes(
        &self,
        url: &str,
        index: i32,
        key: &str,
        mut changes: ChapterChanges,
    ) -> Result<()> {
        if changes.title != changes.previous_title
            && self
                .db
                .prepare_cached("SELECT 1 FROM caches WHERE key IN ('edit:'||?1, 'rename:'||?1)")?
                .exists([format!("{}{}", prefix(url), key)])?
        {
            changes.title.clone_from(&changes.previous_title);
        }
        if changes.title.trim().is_empty() || changes.title.len() > 4096 {
            return Err("标题为空或过长".into());
        }
        super::online::validate_chapter_variable(changes.variable.as_deref())?;
        if self.db.execute(
            "UPDATE chapters SET title=?,variable=? WHERE bookUrl=? AND [index]=? AND url=?
             AND title=? AND variable IS ?",
            params![
                changes.title,
                changes.variable,
                url,
                index,
                key,
                changes.previous_title,
                changes.previous_variable
            ],
        )? != 1
        {
            return Err("章节标题或变量已变更，请重新打开".into());
        }
        if changes.previous_title != changes.title {
            self.update_chapter_title(url, index, &changes.title)?;
        }
        if let Some(value) = changes.book_variable {
            if value.len() > 1024 * 1024
                || serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(&value)
                    .is_err()
            {
                return Err("无效的书籍变量".into());
            }
            if self.db.execute(
                "UPDATE books SET variable=? WHERE bookUrl=? AND variable IS ? AND origin!='loc_book'",
                params![value, url, changes.previous_book_variable],
            )? != 1 {
                return Err("书籍变量已变更，请重新打开".into());
            }
        }
        Ok(())
    }

    pub(super) fn media_chapter(&self, input: &[u8]) -> Result<usize> {
        let (url, index, key, origin, revision, changes): (
            String,
            i32,
            String,
            String,
            i64,
            ChapterChanges,
        ) = serde_json::from_slice(input)?;
        if !self
            .db
            .prepare_cached(
                "SELECT 1 FROM books b JOIN book_sources s ON s.bookSourceUrl=b.origin
             WHERE b.bookUrl=? AND b.origin=? AND s.lastUpdateTime=? AND (b.type & 96)!=0",
            )?
            .exists(params![url, origin, revision])?
        {
            return Err("媒体书籍或来源已变更".into());
        }
        self.apply_chapter_changes(&url, index, &key, changes)?;
        Ok(1)
    }

    pub(super) fn store_chapter(&self, action: &str, input: &[u8]) -> Result<usize> {
        let media = action == "cacheMedia";
        #[derive(serde::Deserialize)]
        struct Page {
            url: String,
            index: i32,
            key: String,
            origin: String,
            revision: i64,
            body: String,
            #[serde(default)]
            pictures: (Vec<String>, Vec<usize>),
            #[serde(default)]
            count_words: bool,
            #[serde(default)]
            changes: Option<ChapterChanges>,
        }
        let Page {
            url,
            index,
            key,
            origin,
            revision,
            body,
            pictures,
            count_words,
            changes,
        } = serde_json::from_slice(input)?;
        let (links, anchors) = &pictures;
        if (body.trim().is_empty() && links.is_empty()) || body.len() > 32 << 20 {
            return Err("章节为空或过大".into());
        }
        if anchors.len() != links.len()
            || links.len() > 2048
            || !anchors.is_sorted()
            || links.iter().any(|link| {
                link.len() > 8192 || !(link.starts_with("https://") || link.starts_with("http://"))
            })
        {
            return Err("章节插图无效".into());
        }
        if !media && !links.is_empty() {
            validate_image_positions(&body, anchors)?;
        }
        if media {
            let (_, count, audio) = media_record(&body)?;
            if !links.is_empty()
                && (audio
                    || links.len() != count
                    || !self
                        .db
                        .prepare_cached("SELECT 1 FROM caches WHERE key=? AND value=?")?
                        .exists(params![
                            format!("img:{}{}", prefix(&url), key),
                            serde_json::to_string(&pictures)?
                        ])?)
            {
                return Err("章节插图已更新".into());
            }
        }
        let prefetch = action == "prefetchText";
        let text_id = format!("{}{}", prefix(&url), key);
        if prefetch
            && (changes.as_ref().is_some_and(|c| c.book_variable.is_some())
                || self
                    .db
                    .prepare_cached("SELECT 1 FROM caches WHERE key IN (?1,'edit:'||?1)")?
                    .exists([&text_id])?)
        {
            // Speculative reads never alter book variables or an explicit download/edit.
            return Ok(0);
        }
        // Invalidate the range only when the current chapter can be replaced in this transaction.
        if matches!(action, "refreshAfter" | "refreshAll") {
            let first = if action == "refreshAll" { 0 } else { index };
            self.db.execute(
                "DELETE FROM caches WHERE key IN
                 (SELECT ?1 || url FROM chapters WHERE bookUrl=?2 AND [index]>=?3
                  UNION ALL SELECT 'img:' || ?1 || url FROM chapters WHERE bookUrl=?2 AND [index]>=?3
                  UNION ALL SELECT 'prefetch:' || ?1 || url FROM chapters WHERE bookUrl=?2 AND [index]>=?3
                  UNION ALL SELECT ?4 || url FROM chapters WHERE bookUrl=?2 AND [index]>=?3
                  AND EXISTS(SELECT 1 FROM caches WHERE key='img:' || ?1 || chapters.url))",
                params![prefix(&url), url, first, media_prefix(&url)],
            )?;
        }
        let count=self.db.execute(
            "INSERT OR REPLACE INTO caches(key,value,deadline)
             SELECT ?1 || c.url, ?2, 0 FROM chapters c JOIN books b ON b.bookUrl=c.bookUrl
             JOIN book_sources s ON s.bookSourceUrl=b.origin
             WHERE c.bookUrl=?3 AND c.[index]=?4 AND c.url=?5 AND b.origin=?6 AND s.lastUpdateTime=?7",
             params![if media{media_prefix(&url)}else{prefix(&url)},body,url,index,key,origin,revision])?;
        if count != 1 {
            return Err("章节或来源已变更".into());
        }
        if prefetch {
            self.db.execute(
                "INSERT OR REPLACE INTO caches(key,value,deadline) VALUES('prefetch:'||?1,'1',0)",
                [&text_id],
            )?;
        } else {
            self.db
                .execute("DELETE FROM caches WHERE key='prefetch:'||?1", [&text_id])?;
        }
        if !media {
            if let Some(changes) = changes {
                self.apply_chapter_changes(&url, index, &key, changes)?;
            }
            if count_words
                && !self
                    .db
                    .prepare_cached("SELECT 1 FROM caches WHERE key='edit:'||?")?
                    .exists([&text_id])?
            {
                self.update_chapter_words(&url, index, Some(&body))?;
            }
            let id = format!("img:{}{}", prefix(&url), key);
            if self.db.execute("DELETE FROM caches WHERE key=?", [&id])? != 0 {
                self.db.execute(
                    "DELETE FROM caches WHERE key=?",
                    [format!("{}{}", media_prefix(&url), key)],
                )?;
            }
            if !links.is_empty() {
                self.db.execute(
                    "INSERT INTO caches(key,value,deadline) VALUES(?,?,0)",
                    params![id, serde_json::to_string(&pictures)?],
                )?;
            }
        }
        Ok(count)
    }

    pub(super) fn clear_text(&self, url: &str) -> Result<usize> {
        if url.is_empty() {
            return Err("书籍地址不能为空".into());
        }
        Ok(self.db.execute(
            "DELETE FROM caches WHERE substr(key,1,length(?1))=?1 OR substr(key,1,length(?2))=?2
             OR substr(key,1,4+length(?1))='img:'||?1 OR substr(key,1,9+length(?1))='prefetch:'||?1
             OR key='downloadRange:'||?3",
            [prefix(url), media_prefix(url), url.to_owned()],
        )?)
    }

    pub(super) fn picture_chapters(&self, input: &[u8]) -> Result<Vec<u8>> {
        let (url,): (String,) = serde_json::from_slice(input)?;
        let mut stmt = self.db.prepare_cached(
            "SELECT c.[index] FROM chapters c JOIN caches p ON p.key='img:' || ?2 || c.url
             WHERE c.bookUrl=?1 AND NOT EXISTS
             (SELECT 1 FROM caches e WHERE e.key='edit:' || ?2 || c.url)",
        )?;
        let indices = stmt
            .query_map((&url, prefix(&url)), |r| r.get::<_, i32>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(serde_json::to_vec(&indices)?)
    }

    pub(super) fn cached_pages(&self, input: &[u8]) -> Result<Vec<u8>> {
        let (url,): (String,) = serde_json::from_slice(input)?;
        let mut stmt = self.db.prepare_cached(
            "SELECT c.[index] FROM chapters c WHERE c.bookUrl=?1 AND EXISTS (
                SELECT 1 FROM caches t WHERE t.key IN (?2 || c.url, 'edit:' || ?2 || c.url)
            ) ORDER BY c.[index]",
        )?;
        let indices = stmt
            .query_map((&url, prefix(&url)), |r| r.get::<_, i32>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(serde_json::to_vec(&indices)?)
    }
}

#[test]
fn reverse_directory_keeps_identity_and_rolls_back_bad_bookmarks() -> Result<()> {
    let mut db = Store::open(":memory:", true, "zh_CN", str::cmp)?;
    db.db.execute_batch(
        "INSERT INTO books(bookUrl,origin,name,author,lastCheckTime,totalChapterNum,durChapterPos,readConfig)
         VALUES('b','s','n','a',8,3,42,'{\"pageAnim\":2}');
         INSERT INTO chapters(url,title,isVolume,baseUrl,bookUrl,[index],isVip,isPay)
         VALUES('a','A',0,'','b',0,0,0),('b','B',0,'','b',1,0,0),('c','C',0,'','b',2,0,0);
         INSERT INTO bookmarks VALUES(9,'n','a',2,3,'C','abc','note');",
    )?;
    db.application("saveDownloadRange", br#"["b","a","b"]"#)?;
    db.application("editChapter", br#"["b",0,"a",null,"changed",null]"#)?;
    let reverse = br#"{"book":["b","s","n","a"],"revision":8,"anchor":[0,"a"],"reversed":true}"#;
    let restore = br#"{"book":["b","s","n","a"],"revision":8,"anchor":[2,"a"],"reversed":false}"#;
    db.application("reverseToc", reverse)?;
    assert!(db.application("reverseToc", reverse).is_err());
    assert!(db.reversed_toc("b")?);
    assert_eq!(db.cached_text("b", 2, "a")?.as_deref(), Some("changed"));
    assert_eq!(
        db.application("downloadRange", br#"["b"]"#)?,
        r#"[["b","a"],[]]"#
    );
    let check = |index, mark| -> Result<bool> {
        Ok(db.db.query_row(
            "SELECT durChapterIndex=? AND durChapterPos=42 AND chapterIndex=? AND chapterPos=3
             AND json_extract(readConfig,'$.pageAnim')=2 FROM books,bookmarks",
            (index, mark),
            |r| r.get(0),
        )?)
    };
    assert!(check(2, 0)?);
    db.db.execute("UPDATE bookmarks SET chapterIndex=8", [])?;
    assert!(db.application("reverseToc", restore).is_err());
    assert!(db.reversed_toc("b")?);
    db.db.execute("UPDATE bookmarks SET chapterIndex=0", [])?;
    db.application("reverseToc", restore)?;
    assert!(!db.reversed_toc("b")?);
    assert_eq!(db.cached_text("b", 0, "a")?.as_deref(), Some("changed"));
    Ok(())
}

#[test]
fn online_content_metadata_commits_with_body_and_rejects_stale_or_speculative_writes() -> Result<()>
{
    use serde_json::json;
    let mut db = Store::open(":memory:", true, "zh_CN", str::cmp)?;
    let source = json!([false,false,7,[{"bookSourceUrl":"s","bookSourceName":"source"}]]);
    db.application("importSources", &serde_json::to_vec(&source)?)?;
    let book = json!({"bookUrl":"b","tocUrl":"toc","origin":"s","name":"book","author":"writer"});
    let initial = r#"{"id":"1"}"#;
    let mut chapter =
        json!({"url":"c","title":"old","baseUrl":"page2","vip":false,"volume":false,"pay":false});
    let create = |row: &serde_json::Value| serde_json::to_vec(&json!([book, [row], 7, null, 8]));
    for bad in [r#"{"x":1}"#.to_owned(), "a".repeat(65537)] {
        chapter["variable"] = bad.into();
        assert!(db.application("onlineBook", &create(&chapter)?).is_err());
    }
    chapter["variable"] = initial.into();
    db.application("onlineBook", &create(&chapter)?)?;
    db.application("addBookmark", br#"["b",0,"c",2,"text","note",50]"#)?;
    let changes = json!({"title":"new","previousTitle":"old","previousVariable":initial,
                         "variable":"{}","bookVariable":"{\"abc\":\"ok\"}"});
    let page = |changes: &serde_json::Value| {
        serde_json::to_vec(&json!([
            "b",
            0,
            "c",
            "s",
            7,
            "山😀",
            [[], []],
            true,
            changes
        ]))
    };
    let input = page(&changes)?;
    db.application("prefetchText", &input)?;
    assert_eq!(db.cached_text("b", 0, "c")?, None);
    db.application("cacheText", br#"["b",0,"c","s",7,"original"]"#)?;
    for field in [
        "previousTitle",
        "previousVariable",
        "previousBookVariable",
        "variable",
        "bookVariable",
    ] {
        let mut stale = changes.clone();
        stale[field] = "wrong".into();
        assert!(db.application("refreshAll", &page(&stale)?).is_err());
        assert_eq!(db.cached_text("b", 0, "c")?.as_deref(), Some("original"));
    }
    db.application("cacheText", &input)?;
    assert!(db.db.prepare(
        "SELECT 1 FROM chapters c,books b,bookmarks m WHERE c.title='new' AND c.baseUrl='page2'
         AND c.wordCount='3字' AND c.variable='{}' AND b.durChapterTitle='new'
         AND b.latestChapterTitle='new' AND json_extract(b.variable,'$.abc')='ok'
         AND m.chapterName='new' AND m.chapterPos=2"
    )?.exists([])?);
    assert_eq!(db.cached_text("b", 0, "c")?.as_deref(), Some("山😀"));
    Ok(())
}

#[test]
fn illustrated_text_is_atomic_and_keeps_image_urls_out_of_plain_text() -> Result<()> {
    let mut store = Store::open(":memory:", true, "zh_CN", str::cmp)?;
    store.db.execute_batch(
        "INSERT INTO book_sources(bookSourceUrl,bookSourceName,bookSourceType,lastUpdateTime,respondTime,weight)
         VALUES('s','source',0,7,0,0);
         INSERT INTO books(bookUrl,origin,name) VALUES('b','s','book');
         INSERT INTO chapters(bookUrl,[index],url,baseUrl,title,isVolume,isVip,isPay)
         VALUES('b',0,'c','','title',0,0,0)",
    )?;
    let link = "http://10.0.2.2/插图.png";
    let page = |text: &str, at: usize| {
        serde_json::to_vec(&("b", 0, "c", "s", 7, text, ([link], [at]), true))
    };
    store.application("cacheText", &page("山😀河", 3)?)?;
    for at in [2, 5] {
        assert!(
            store
                .application("refreshAll", &page("山😀河", at)?)
                .is_err()
        );
    }
    assert!(
        store
            .application("refreshAll", br#"["b",0,"c","s",6,"bad"]"#)
            .is_err()
    );
    assert_eq!(store.cached_text("b", 0, "c")?.as_deref(), Some("山😀河"));
    let expected = ("山😀河".into(), vec![link.to_owned()], vec![3]);
    assert_eq!(store.cached_chapter("b", 0, "c")?.unwrap(), expected);
    assert_eq!(store.picture_chapters(br#"["b"]"#)?, b"[0]");
    let media = r#"["01234567-0000-0000-0000-123456789abc",1,false]"#;
    assert!(store.application("cacheMedia", &page(media, 1)?).is_err());
    store.application("cacheMedia", &page(media, 3)?)?;
    assert_eq!(
        store.export_media("b", "c", 1)?.as_deref(),
        Some("01234567-0000-0000-0000-123456789abc")
    );
    assert!(store.export_media("b", "c", 2).is_err());
    assert!(store.export_media("other", "c", 1)?.is_none());
    assert!(
        store
            .db
            .prepare("SELECT 1 FROM chapters WHERE wordCount='4字'")?
            .exists([])?
    );
    store.application("editChapter", br#"["b",0,"c",null,"edited",null]"#)?;
    assert!(store.cached_chapter("b", 0, "c")?.unwrap().1.is_empty());
    assert_eq!(store.picture_chapters(br#"["b"]"#)?, b"[]");
    store.application("editChapter", br#"["b",0,"c","edited",null,null]"#)?;
    assert_eq!(store.cached_chapter("b", 0, "c")?.unwrap(), expected);
    store.application("cacheText", br#"["b",0,"c","s",7,"plain",[[],[]],false]"#)?;
    assert!(
        store
            .db
            .prepare("SELECT 1 FROM chapters WHERE wordCount='4字'")?
            .exists([])?
    );
    assert!(store.cached_chapter("b", 0, "c")?.unwrap().1.is_empty());
    assert_eq!(store.live_media()?, b"[]");
    store.application("cacheText", &page("", 0)?)?;
    assert_eq!(store.cached_chapter("b", 0, "c")?.unwrap().2, [0]);
    store.application("clearText", br#"["b"]"#)?;
    assert!(!store.db.prepare("SELECT 1 FROM caches")?.exists([])?);
    Ok(())
}

#[test]
fn refresh_range_keeps_book_edits_and_rolls_back_on_stale_source() -> Result<()> {
    let mut store = Store::open(":memory:", true, "zh_CN", str::cmp)?;
    store.db.execute_batch(
        "INSERT INTO book_sources(bookSourceUrl,bookSourceName,bookSourceType,lastUpdateTime,respondTime,weight)
         VALUES('s','source',0,7,0,0);
         INSERT INTO books(bookUrl,origin,name) VALUES('b','s','book')",
    )?;
    for (index, key) in ["a", "b", "c", "d"].iter().enumerate() {
        store.db.execute(
            "INSERT INTO chapters(bookUrl,[index],url,baseUrl,title,isVolume,isVip,isPay)
             VALUES('b',?1,?2,'',?2,0,0,0)",
            params![index, key],
        )?;
        store.application(
            "cacheText",
            &serde_json::to_vec(&("b", index, key, "s", 7, "old"))?,
        )?;
    }
    store.application("editChapter", br#"["b",3,"d",null,"edited",null]"#)?;
    store.application("keepTitle", br#"["b",2,"c",true]"#)?;
    assert!(
        store
            .application("refreshAll", br#"["b",1,"b","s",6,"bad"]"#)
            .is_err()
    );
    assert_eq!(store.cached_pages(br#"["b"]"#)?, b"[0,1,2,3]");
    let current = br#"["b",1,"b","s",7,"fresh"]"#;
    store.application("refreshAfter", current)?;
    assert_eq!(store.cached_pages(br#"["b"]"#)?, b"[0,1,3]");
    assert_eq!(store.cached_text("b", 1, "b")?.as_deref(), Some("fresh"));
    store.application("refreshAll", current)?;
    assert_eq!(store.cached_pages(br#"["b"]"#)?, b"[1,3]");
    assert_eq!(store.cached_text("b", 3, "d")?.as_deref(), Some("edited"));
    assert!(store.keep_title("b", "c")?);
    Ok(())
}

#[test]
fn clear_prefetch_keeps_explicit_downloads_edits_and_legacy_cache() -> Result<()> {
    let mut store = Store::open(":memory:", true, "zh_CN", str::cmp)?;
    store.db.execute_batch(
        "INSERT INTO book_sources(bookSourceUrl,bookSourceName,bookSourceType,lastUpdateTime,respondTime,weight)
         VALUES('s','source',0,7,0,0);
         INSERT INTO books(bookUrl,origin,name) VALUES('雪','s','book');
         INSERT INTO caches VALUES('cookie','unchanged',0),('text:1:x:old','legacy',0);",
    )?;
    for (i, key) in ["a", "b", "c", "d", "e"].into_iter().enumerate() {
        store.db.execute(
            "INSERT INTO chapters(bookUrl,[index],url,baseUrl,title,isVolume,isVip,isPay)
             VALUES('雪',?1,?2,'',?2,0,0,0)",
            params![i, key],
        )?;
        let page = serde_json::to_vec(&("雪", i, key, "s", 7, "body", (["https://s/p"], [0])))?;
        store.application(if i == 1 { "cacheText" } else { "prefetchText" }, &page)?;
        store.application("prefetchText", &page)?;
    }
    store.application("saveDownloadRange", r#"["雪","c","d"]"#.as_bytes())?;
    store.application(
        "editChapter",
        r#"["雪",4,"e",null,"modified",null]"#.as_bytes(),
    )?;
    assert!(store.application("clearPrefetch", b"[1]").is_err());
    assert!(store.cached_text("雪", 0, "a")?.is_some());
    store.application("clearPrefetch", b"[]")?;
    store.application("clearPrefetch", b"[]")?;
    assert!(store.cached_text("雪", 0, "a")?.is_none());
    for (index, key) in [(1, "b"), (2, "c"), (3, "d")] {
        assert_eq!(
            store.cached_text("雪", index, key)?.as_deref(),
            Some("body")
        );
    }
    assert_eq!(
        store.cached_text("雪", 4, "e")?.as_deref(),
        Some("modified")
    );
    let remaining: i32 = store.db.query_row(
        "SELECT count(*) FROM caches WHERE key IN
         ('cookie','text:1:x:old','img:text:3:雪:b','text:3:雪:e','downloadRange:雪')
         OR key='img:text:3:雪:a' OR key GLOB 'prefetch:*'",
        [],
        |row| row.get(0),
    )?;
    assert_eq!(remaining, 5);
    Ok(())
}

#[test]
fn selected_cache_cleanup_rechecks_books_and_preserves_edits_and_local_files() -> Result<()> {
    let mut store = Store::open(":memory:", true, "zh_CN", str::cmp)?;
    store.db.execute_batch(
        "INSERT INTO books(bookUrl,origin,name,type) VALUES
          ('a','src','one',8),('ab','src','two',8),('b','loc_book','local',256);
         INSERT INTO caches VALUES
          ('text:1:a:c','text',0),('edit:text:1:a:c','mine',0),('media:1:a:c','media',0),
          ('img:text:1:a:c','image',0),('prefetch:text:1:a:c','1',0),('downloadRange:a','range',0),
          ('text:2:ab:c','text',0),('text:1:b:c','local',0),('cookie','private',0);",
    )?;
    let keys = |store: &Store| -> Result<Vec<String>> {
        Ok(store
            .db
            .prepare("SELECT key FROM caches ORDER BY key")?
            .query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?)
    };
    let before = keys(&store)?;
    assert!(
        store
            .application(
                "clearSelectedCache",
                br#"[["a","src","one",""],["ab","src","changed",""]]"#
            )
            .is_err()
    );
    assert_eq!(keys(&store)?, before);
    store.application(
        "clearSelectedCache",
        br#"[["a","src","one",""],["b","loc_book","local",""]]"#,
    )?;
    assert_eq!(
        keys(&store)?,
        ["cookie", "edit:text:1:a:c", "text:1:b:c", "text:2:ab:c"]
    );
    Ok(())
}

#[test]
fn deleting_one_book_keeps_prefixed_books_and_nonreader_cache() -> Result<()> {
    let mut store = Store::open(":memory:", true, "zh_CN", str::cmp)?;
    store.db.execute_batch("INSERT INTO book_sources(bookSourceUrl,bookSourceName,bookSourceType,lastUpdateTime,respondTime,weight)
        VALUES('s','source',0,7,0,0);
        INSERT INTO caches VALUES('cookie','v',0)")?;
    let urls = ["a%", "a%:second"];
    for url in urls {
        store.db.execute(
            "INSERT INTO books(bookUrl,origin,name) VALUES(?1,'s',?1)",
            [url],
        )?;
        store.db.execute("INSERT INTO chapters(bookUrl,[index],url,baseUrl,title,isVolume,isVip,isPay) VALUES(?,0,'x','','a',0,0,0)",[url])?;
        store.application(
            "cacheText",
            &serde_json::to_vec(&(url, 0, "x", "s", 7, "snow"))?,
        )?;
    }
    assert!(
        store
            .application("cacheText", br#"["a%",0,"x","s",6,"wrong"]"#)
            .is_err()
    );
    assert!(
        store
            .application("cacheText", br#"["a%",0,"old","s",7,"wrong"]"#)
            .is_err()
    );
    assert!(
        store
            .application("saveDownloadRange", br#"["a%","x","stale"]"#)
            .is_err()
    );
    store.application("saveDownloadRange", br#"["a%","x","x"]"#)?;
    assert!(
        store
            .application("keepTitle", br#"["a%",0,"missing",true]"#)
            .is_err()
    );
    store.application("keepTitle", br#"["a%",0,"x",true]"#)?;
    assert!(store.keep_title(urls[0], "x")?);
    assert!(!store.keep_title(urls[1], "x")?);
    store.application("keepTitle", br#"["a%",0,"x",false]"#)?;
    assert!(!store.keep_title(urls[0], "x")?);
    assert_eq!(
        store.application("downloadRange", br#"["a%"]"#)?,
        r#"[["x","x"],[]]"#
    );
    let edit = br#"["a%",0,"x",null,"new",["a","b"]]"#;
    store.application("editChapter", edit)?;
    assert!(store.application("editChapter", edit).is_err());
    assert_eq!(store.cached_text(urls[0], 0, "x")?.as_deref(), Some("new"));
    assert_eq!(store.cached_pages(br#"["a%"]"#)?, b"[0]");
    store.application("clearText", br#"["a%"]"#)?;
    assert_eq!(
        store.application("downloadRange", br#"["a%"]"#)?,
        "[null,[]]"
    );
    assert_eq!(store.cached_pages(br#"["a%"]"#)?, b"[0]");
    assert_eq!(store.cached_text(urls[0], 0, "x")?.as_deref(), Some("new"));
    store.application("cacheText", br#"["a%",0,"x","s",7,"snow"]"#)?;
    store.application("editChapter", br#"["a%",0,"x","new",null,null]"#)?;
    assert_eq!(store.cached_text(urls[0], 0, "x")?.as_deref(), Some("snow"));
    store.application("clearText", br#"["a%"]"#)?;
    assert!(store.cached_text(urls[0], 0, "x")?.is_none());
    assert_eq!(store.cached_text(urls[1], 0, "x")?.as_deref(), Some("snow"));
    // Resetting or clearing only the text keeps the separate title edit.
    assert!(store.has_chapter_edits(urls[0])?);
    assert!(
        store
            .db
            .prepare("SELECT 1 FROM caches WHERE key='rename:text:2:a%:x' AND value='a'",)?
            .exists([])?
    );
    store.remove_chapter_edits(urls[0])?;
    assert!(!store.has_chapter_edits(urls[0])?);
    assert_eq!(
        store
            .db
            .query_row("SELECT count(*) FROM caches", [], |r| r.get::<_, i32>(0))?,
        2
    );
    Ok(())
}
