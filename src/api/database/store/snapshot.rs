mod accounts;
mod android;
use super::{Result, Store, arguments};
use rusqlite::params_from_iter;
use serde_json::Value;
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs::{self, File},
    io::{Read, Write},
    path::{Path, PathBuf},
};
use tempfile::TempDir;
use zip::{ZipArchive, ZipWriter, write::SimpleFileOptions};

const ANDROID_CONFIGS: [&str; 5] = [
    "readConfig",
    "shareReadConfig",
    "themeConfig",
    "coverRule",
    "directLinkUploadRule",
];

const TABLES: &[&str] = &[
    "book_groups",
    "book_sources",
    "rssSources",
    "books",
    "chapters",
    "bookmarks",
    "replace_rules",
    "txtTocRules",
    "dictRules",
    "readRecord",
    "search_keywords",
    "rssStars",
    "ruleSubs",
    "keyboardAssists",
    "httpTTS",
];
const LIMIT: u64 = 128 << 20;
type Rows = Vec<Vec<Value>>;

// Only managed slots can be read from disk. Never use paths supplied by the manifest.
fn reader_files(settings: &Value) -> Vec<(String, u64)> {
    let style = &settings["readingStyle"];
    let mut files = Vec::new();
    for key in ["dayCover", "nightCover"] {
        if settings[key] == true {
            files.push((key.into(), 20 << 20));
        }
    }
    let font = |layout: &Value| {
        if layout["font"] != 3 {
            return None;
        }
        let name = match layout.get("fontSlot") {
            None => "reader-font".into(),
            Some(slot) => format!("reader-font-{}", slot.as_u64().filter(|&n| n <= 202)?),
        };
        Some((name, 32 << 20))
    };
    files.extend(font(style));
    files.extend(font(&style["sharedLayout"]));
    if let Some(styles) = style["styles"].as_array() {
        for (index, paper) in styles.iter().take(200).enumerate() {
            files.extend(font(&paper["layout"]));
            if paper["image"] == "custom" {
                let slot = paper["slot"].as_u64().filter(|&n| n < 200);
                let slot = slot.unwrap_or(index as u64);
                files.push((format!("paper-{slot}"), 20 << 20));
            }
        }
    }
    files.sort_unstable();
    files.dedup();
    files
}

#[test]
fn reader_paper_slots_survive_deleting_a_preceding_style() {
    let settings = serde_json::json!({"readingStyle":{"styles":[
        {"image":"custom","slot":27}, {"image":"custom","slot":"../secret"},
        {"image":"custom","slot":27}
    ]}});
    assert_eq!(
        reader_files(&settings),
        [("paper-1".into(), 20 << 20), ("paper-27".into(), 20 << 20)]
    );
}

fn field(row: &[Value], index: usize) -> Result<&str> {
    row.get(index)
        .and_then(Value::as_str)
        .ok_or_else(|| "备份字段无效".into())
}

fn index(names: &[Value], name: &str) -> Result<usize> {
    names
        .iter()
        .position(|s| s == name)
        .ok_or_else(|| "备份缺少必要字段".into())
}

fn file_type(key: &str) -> Result<&str> {
    match Path::new(key).extension().and_then(|v| v.to_str()) {
        Some(ext @ ("txt" | "md" | "epub" | "umd" | "mobi" | "azw" | "azw3" | "pdf")) => Ok(ext),
        _ => Err("不支持的书籍文件".into()),
    }
}

pub(crate) struct Snapshot {
    data: BTreeMap<String, Rows>,
    local: HashMap<String, (TempDir, String)>,
    settings: Value,
    android_pending: Option<usize>,
    edits: HashMap<String, HashMap<i32, String>>,
    renames: HashMap<String, HashMap<i32, String>>,
}

impl Store {
    pub(super) fn pdf_bookmark_pages(&self) -> Result<HashMap<i64, usize>> {
        // Only convert bookmarks tied to an actual per-page PDF row. Restored
        // Android marks without an attached file are already in chapter units.
        let mut query = self.db.prepare(
            "SELECT m.time,c.[index] FROM bookmarks m
             JOIN books b ON b.name=m.bookName AND b.author=m.bookAuthor
             JOIN chapters c ON c.bookUrl=b.bookUrl AND c.[index]=m.chapterIndex
             WHERE b.origin='loc_book' AND lower(b.bookUrl) LIKE '%.pdf' AND (b.type & 1024)=0
             AND c.title=m.chapterName AND c.title='第 '||(c.[index]+1)||' 页'
             AND NOT EXISTS(SELECT 1 FROM books other WHERE other.name=b.name
             AND other.author=b.author AND other.bookUrl!=b.bookUrl)",
        )?;
        Ok(query
            .query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, usize>(1)?)))?
            .collect::<rusqlite::Result<_>>()?)
    }

    fn android_pdf_bookmarks(&self, bytes: Vec<u8>, hidden: bool) -> Result<Vec<u8>> {
        let pages = self.pdf_bookmark_pages()?;
        if pages.is_empty() {
            return Ok(bytes);
        }
        let mut rows: Vec<Value> = serde_json::from_slice(&bytes)?;
        for mark in &mut rows {
            let Some(&page) = mark["time"].as_i64().and_then(|id| pages.get(&id)) else {
                continue;
            };
            let (chapter, title, position) = super::local::android_pdf_progress(page, hidden);
            mark["chapterIndex"] = chapter.into();
            mark["chapterPos"] = position.into();
            mark["chapterName"] = title.into();
        }
        Ok(serde_json::to_vec(&rows)?)
    }

    pub(crate) fn backup_root(&self) -> Result<PathBuf> {
        let file = Path::new(self.db.path().ok_or("书库已关闭")?);
        Ok(file.parent().ok_or("无效书库")?.join("backups"))
    }

    pub(crate) fn snapshot(
        &self,
        mut settings: Value,
        legacy: bool,
    ) -> Result<impl FnOnce() -> Result<String> + use<>> {
        // Credentials are never settings. Detach them before any manifest serialization.
        let accounts = settings
            .as_object_mut()
            .and_then(|fields| fields.remove("androidAccounts"));
        if !legacy && accounts.is_some() {
            return Err("仅原版备份可包含加密账号".into());
        }
        let root = self.backup_root()?;
        let _snapshot = self.read_snapshot()?;
        let mut data = BTreeMap::new();
        let mut size = 0;
        for &table in TABLES {
            if legacy && table == "chapters" {
                continue;
            }
            let filter = match table {
                "books" => " WHERE (type & 1024)=0",
                "chapters" => " WHERE bookUrl IN (SELECT bookUrl FROM books WHERE (type & 1024)=0)",
                _ => "",
            };
            let mut stmt = self
                .db
                .prepare(&format!("SELECT * FROM [{table}]{filter}"))?;
            let bytes = Self::read_rows(&mut stmt, [], false)?;
            let bytes = self.snapshot_versions(table, bytes)?;
            let (table, bytes) = if legacy {
                let (name, bytes) = android::export(table, &bytes, &settings)?;
                if table == "bookmarks" {
                    (
                        name,
                        self.android_pdf_bookmarks(
                            bytes,
                            settings["readConfig"][0]["titleMode"] == 2,
                        )?,
                    )
                } else {
                    (name, bytes)
                }
            } else {
                (table, bytes)
            };
            size += bytes.len() as u64;
            if size > LIMIT {
                return Err("备份元数据过大".into());
            }
            data.insert(table, bytes);
        }
        let mut files = Vec::new();
        let (manifest, mut metadata) = if legacy {
            let xml = settings
                .as_str()
                .or_else(|| settings["xml"].as_str())
                .ok_or("无效偏好设置")?;
            for key in ANDROID_CONFIGS {
                if let Some(value) = settings.get(key) {
                    let bytes = serde_json::to_vec(value)?;
                    if bytes.len() > 1024 * 1024 {
                        return Err("配置文件过大".into());
                    }
                    size += bytes.len() as u64;
                    data.insert(key, bytes);
                }
            }
            ("config.xml", xml.as_bytes().to_vec())
        } else {
            let books: Rows = serde_json::from_slice(&data["books"])?;
            let url = index(&books[0], "bookUrl")?;
            let origin = index(&books[0], "origin")?;
            for (id, row) in books.iter().skip(1).enumerate() {
                if field(row, origin)? == "loc_book" {
                    let path = field(row, url)?;
                    if path.starts_with("pending-local:") {
                        continue;
                    }
                    self.managed(path)
                        .map_err(|_| "请先打开原版书籍并重新关联本地文件")?;
                    file_type(path)?;
                    files.push((id, path.to_owned()));
                }
            }
            // Only export user edits tied to live chapters. Other cache entries can contain credentials.
            let chapter_changes = |kind: &str| -> Result<_> {
                let mut changes = BTreeMap::<String, BTreeMap<i32, String>>::new();
                let mut stmt = self.db.prepare(
                    "SELECT c.bookUrl,c.[index],t.value FROM chapters c
                     JOIN books b ON b.bookUrl=c.bookUrl AND (b.type & 1024)=0
                     JOIN caches t ON t.key=?1 || ':text:' || length(CAST(c.bookUrl AS BLOB)) || ':' || c.bookUrl || ':' || c.url",
                )?;
                let mut rows = stmt.query([kind])?;
                while let Some(row) = rows.next()? {
                    changes
                        .entry(row.get(0)?)
                        .or_default()
                        .insert(row.get(1)?, row.get(2)?);
                }
                Ok(changes)
            };
            let edits = chapter_changes("edit")?;
            let renames = chapter_changes("rename")?;
            let mut manifest = serde_json::json!({
                "schema":self.catalog.version,"settings":settings,"edits":edits
            });
            if !renames.is_empty() {
                manifest["renames"] = serde_json::to_value(renames)?;
            }
            ("manifest.json", serde_json::to_vec(&manifest)?)
        };
        if size + metadata.len() as u64 > LIMIT {
            return Err("备份元数据过大".into());
        }
        Ok(move || {
            // Derive keys outside the database lock, before creating any files.
            if let Some(options) = accounts {
                if let Some(bytes) = accounts::protect(&options, &mut metadata)? {
                    size += bytes.len() as u64;
                    data.insert("servers", bytes);
                }
                if size + metadata.len() as u64 > LIMIT {
                    return Err("备份元数据过大".into());
                }
            }
            fs::create_dir_all(&root)?;
            let tmp = tempfile::tempdir_in(&root)?;
            let path = tmp.path().join("FunRead.zip");
            let mut archive = ZipWriter::new(File::create_new(&path)?);
            let options = SimpleFileOptions::default();
            archive.start_file(manifest, options)?;
            archive.write_all(&metadata)?;
            for (table, bytes) in data {
                archive.start_file(format!("{table}.json"), options)?;
                archive.write_all(&bytes)?;
            }
            if !legacy {
                for (name, max) in reader_files(&settings) {
                    let source = root.parent().ok_or("无效书库")?.join(&name);
                    if !source.try_exists()? {
                        continue;
                    }
                    if !source.symlink_metadata()?.is_file() {
                        return Err("阅读资源路径无效".into());
                    }
                    archive.start_file(format!("reader/{name}"), options)?;
                    let n = std::io::copy(&mut File::open(source)?.take(max + 1), &mut archive)?;
                    if n == 0 || n > max {
                        return Err("阅读资源大小无效".into());
                    }
                }
            }
            for (id, path) in files {
                let mut file = File::open(path)?;
                archive.start_file(format!("books/{id}"), options.large_file(true))?;
                std::io::copy(&mut file, &mut archive)?;
            }
            archive.finish()?.sync_all()?;
            let path = path.to_str().ok_or("无效备份路径")?.to_owned();
            let _ = tmp.keep();
            Ok(format!("[{},[]]", serde_json::to_string(&path)?))
        })
    }

    fn open_snapshot(root: &Path, path: &str) -> Result<(ZipArchive<File>, HashSet<String>)> {
        let path = fs::canonicalize(path)?;
        if path.parent().and_then(Path::parent) != Some(root.canonicalize()?.as_path()) {
            return Err("请先把备份复制到应用目录".into());
        }
        let zip = ZipArchive::new(File::open(path)?)?;
        let mut names = HashSet::new();
        for name in zip.file_names() {
            if !names.insert(name?.into_owned()) {
                return Err("备份文件名重复".into());
            }
        }
        Ok((zip, names))
    }

    pub(crate) fn prepare_snapshot(
        root: PathBuf,
        path: &str,
        exclude: &[String],
    ) -> Result<Snapshot> {
        let (mut zip, names) = Self::open_snapshot(&root, path)?;
        let mut budget = LIMIT;
        let mut read = |name: &str| -> Result<Vec<u8>> {
            let file = zip.by_name(name)?;
            let size = file.size();
            budget = budget.checked_sub(size).ok_or("备份元数据过大")?;
            let mut bytes = Vec::new();
            file.take(size + 1).read_to_end(&mut bytes)?;
            if bytes.len() as u64 != size {
                return Err("备份文件不完整".into());
            }
            Ok(bytes)
        };
        if !names.contains("manifest.json") {
            return android::prepare(&names, read, exclude);
        }
        let mut metadata: Value = serde_json::from_slice(&read("manifest.json")?)?;
        if metadata["schema"] != super::CATALOG.as_ref().ok_or("未加载数据库")?.version {
            return Err("备份数据版本不符".into());
        }
        if !metadata["settings"].is_object() {
            return Err("无效的备份设置".into());
        }
        let mut data = BTreeMap::new();
        for &table in TABLES {
            if table == "search_keywords" && !names.contains("search_keywords.json") {
                continue;
            }
            let rows: Rows = serde_json::from_slice(&read(&format!("{table}.json"))?)?;
            if rows.is_empty() {
                return Err("备份缺少表结构".into());
            }
            data.insert(table.to_owned(), rows);
        }
        let skip = |key: &str| exclude.iter().any(|name| name == key);
        for (table, rows) in &mut data {
            if skip(table) || (table == "chapters" && skip("books")) {
                rows.truncate(1);
            }
        }
        if !skip("settings") {
            let stage = fs::canonicalize(path)?;
            let stage = stage.parent().ok_or("无效备份路径")?;
            if stage.parent() != Some(root.canonicalize()?.as_path()) {
                return Err("无效备份路径".into());
            }
            for (name, max) in reader_files(&metadata["settings"]) {
                let cover = matches!(name.as_str(), "dayCover" | "nightCover");
                if skip(if cover { "coverConfig" } else { "readConfig" }) {
                    continue;
                }
                let entry = format!("reader/{name}");
                if !names.contains(&entry) {
                    continue;
                }
                let file = zip.by_name(&entry)?;
                let size = file.size();
                if size == 0 || size > max {
                    return Err("阅读资源大小无效".into());
                }
                let mut output = File::create_new(stage.join(name))?;
                if std::io::copy(&mut file.take(size + 1), &mut output)? != size {
                    return Err("阅读资源不完整".into());
                }
            }
        }
        let books = &data["books"];
        let url = index(&books[0], "bookUrl")?;
        let origin = index(&books[0], "origin")?;
        let mut local = HashMap::new();
        let managed = root.parent().ok_or("书库路径无效")?.join("books");
        fs::create_dir_all(&managed)?;
        let mut remaining = 8u64 << 30;
        for (id, row) in books.iter().skip(1).enumerate() {
            let old = field(row, url)?;
            if field(row, origin)? != "loc_book" {
                continue;
            }
            if skip("local") || old.starts_with("pending-local:") {
                continue;
            }
            let ext = file_type(old)?;
            let file = zip.by_name(&format!("books/{id}"))?;
            let size = file.size();
            remaining = remaining.checked_sub(size).ok_or("备份书籍过大")?;
            let dir = tempfile::tempdir_in(&managed)?;
            let path = dir.path().join(format!("book.{ext}"));
            let mut output = File::create_new(&path)?;
            let n = std::io::copy(&mut file.take(size + 1), &mut output)?;
            if n != size || n == 0 {
                return Err("本地电子书备份不完整".into());
            }
            output.sync_all()?;
            let target = path.to_str().ok_or("无效书库路径")?.to_owned();
            if local.insert(old.to_owned(), (dir, target)).is_some() {
                return Err("备份中有重复书籍".into());
            }
        }
        if skip("local") {
            let rows = data.get_mut("books").ok_or("缺少图书表")?;
            let mut i = 0;
            rows.retain(|row| {
                i += 1;
                i == 1 || row.get(origin).and_then(Value::as_str) != Some("loc_book")
            });
        }
        let edits = match metadata.get_mut("edits") {
            Some(value) => serde_json::from_value(value.take())?,
            None => HashMap::new(),
        };
        let renames = match metadata.get_mut("renames") {
            Some(value) => serde_json::from_value(value.take())?,
            None => HashMap::new(),
        };
        Ok(Snapshot {
            android_pending: None,
            edits,
            renames,
            data,
            local,
            settings: if skip("settings") {
                serde_json::json!({})
            } else {
                metadata["settings"].clone()
            },
        })
    }

    pub(crate) fn restore_snapshot(&mut self, mut snapshot: Snapshot) -> Result<String> {
        self.begin()?;
        let mut accepted = HashSet::new();
        let mut restore = || -> Result<()> {
            let mut groups = 0i64;
            let now: i64 = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)?
                .as_millis()
                .try_into()?;
            for &table in TABLES {
                let Some(rows) = snapshot.data.remove(table) else {
                    continue;
                };
                let names = &rows[0];
                let schema = self
                    .db
                    .prepare(&format!("SELECT * FROM [{table}] LIMIT 0"))?;
                if !schema
                    .column_names()
                    .map(Value::from)
                    .eq(names.iter().cloned())
                {
                    return Err("备份字段与数据表不一致".into());
                }
                let sql =
                    self.catalog.queries[&format!("{table}.insert")].replacen("OR REPLACE", "", 1)
                        + " ON CONFLICT DO NOTHING";
                let mut stmt = self.db.prepare_cached(&sql)?;
                let versioned = match Self::import_id_column(table) {
                    Some(key) => Some((index(names, key)?, index(names, "lastUpdateTime")?)),
                    None => None,
                };
                for values in rows.iter().skip(1) {
                    if values.len() != names.len() {
                        return Err("备份行长度无效".into());
                    }
                    let mut row = values.clone();
                    if let Some((id, stamp)) = versioned {
                        // A backup carries a publication time, not a local session revision.
                        let key = row[id]
                            .as_str()
                            .map(str::to_owned)
                            .unwrap_or_else(|| row[id].to_string());
                        let version = now + i64::from(row[stamp] == now);
                        row[stamp] = version.into();
                        if stmt.execute(params_from_iter(arguments(row)?))? == 1 {
                            self.set_import_version(table, &key, version, Some(&values[stamp]))?;
                        }
                        continue;
                    } else if table == "book_groups" {
                        let id = row[index(names, "groupId")?].as_i64().ok_or("分组无效")?;
                        let name = field(&row, index(names, "groupName")?)?;
                        let clash:bool=self.db.query_row("SELECT EXISTS(SELECT 1 FROM book_groups WHERE groupId=?1 AND groupName!=?2)",(id,name),|r|r.get(0))?;
                        if id.count_ones() == 1 && !clash {
                            groups |= id;
                        }
                    } else if table == "books" {
                        let url = index(names, "bookUrl")?;
                        let old = field(&row, url)?.to_owned();
                        let name = field(&row, index(names, "name")?)?;
                        let author = field(&row, index(names, "author")?)?;
                        if name.trim().is_empty() || old.is_empty() {
                            return Err("备份中的书名或地址无效".into());
                        }
                        if self.db.query_row(
                            &self.catalog.queries["Book.hasByNameAndAuthor"],
                            (name, author),
                            |r| r.get::<_, bool>(0),
                        )? {
                            continue;
                        }
                        if let Some((_, new)) = snapshot.local.get(&old) {
                            row[url] = new.clone().into();
                        }
                        let mask = index(names, "group")?;
                        row[mask] = (row[mask].as_i64().ok_or("书籍分组无效")? & groups).into();
                        if stmt.execute(params_from_iter(arguments(row)?))? == 1 {
                            accepted.insert(old);
                        }
                        continue;
                    } else if table == "chapters" {
                        let owner = index(names, "bookUrl")?;
                        let old = field(&row, owner)?;
                        if !accepted.contains(old) {
                            continue;
                        }
                        let n = i32::try_from(
                            row[index(names, "index")?].as_u64().ok_or("章节编号无效")?,
                        )?;
                        let edit = snapshot
                            .edits
                            .get_mut(old)
                            .and_then(|edits| edits.remove(&n));
                        let previous = snapshot
                            .renames
                            .get_mut(old)
                            .and_then(|titles| titles.remove(&n));
                        if let Some((_, new)) = snapshot.local.get(old) {
                            row[owner] = new.clone().into();
                            row[index(names, "url")?] = format!("{new}#{n}").into();
                        }
                        if edit.is_some() || previous.is_some() {
                            // Replay the rename through the normal edit transaction so a
                            // future directory refresh still recognizes a manual title.
                            let rename = if let Some(before) = previous {
                                if before.trim().is_empty() || before.len() > 4096 {
                                    return Err("备份中的原章节标题无效".into());
                                }
                                let title = index(names, "title")?;
                                let after = field(&row, title)?.to_owned();
                                row[title] = before.clone().into();
                                Some((before, after))
                            } else {
                                None
                            };
                            let input = serde_json::to_vec(&(
                                field(&row, owner)?,
                                n,
                                field(&row, index(names, "url")?)?,
                                Value::Null,
                                edit,
                                rename,
                            ))?;
                            if stmt.execute(params_from_iter(arguments(row)?))? != 1 {
                                return Err("修改过的章节已存在".into());
                            }
                            self.edit_chapter(&input)?;
                            continue;
                        }
                    }
                    stmt.execute(params_from_iter(arguments(row)?))?;
                }
            }
            Ok(())
        };
        let result = restore();
        let changed = self.end(result.is_ok())?;
        result?;
        for (key, (dir, _)) in snapshot.local {
            if accepted.contains(&key) {
                let _ = dir.keep();
            }
        }
        let mut summary = serde_json::json!({"books":accepted.len(),"settings":snapshot.settings});
        if let Some(pending) = snapshot.android_pending {
            summary["androidLocalPending"] = pending.into();
        }
        Ok(format!("[{},{}]", summary, std::str::from_utf8(&changed)?))
    }
}

#[test]
fn android_skips_ignored_preferences_before_decoding_their_values() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let store = Store::open(
        dir.path().join("library.db").to_str().unwrap(),
        true,
        "zh_CN",
        str::cmp,
    )?;
    let root = store.backup_root()?;
    let stage = root.join("import");
    fs::create_dir_all(&stage)?;
    let file = stage.join("backup.zip");
    let mut zip = ZipWriter::new(File::create(&file)?);
    for (name, text) in [
        (
            "config.xml",
            r#"<map><int name="threadCount" value="broken"/><int name="ttsTimer" value="9"/></map>"#,
        ),
        ("readConfig.json", "["),
        ("shareReadConfig.json", "{"),
        ("themeConfig.json", "[]"),
        ("coverRule.json", "{}"),
    ] {
        zip.start_file(name, SimpleFileOptions::default())?;
        zip.write_all(text.as_bytes())?;
    }
    zip.finish()?;
    let load =
        |exclude: &[String]| Store::prepare_snapshot(root.clone(), file.to_str().unwrap(), exclude);
    assert!(load(&["readConfig".into()]).is_err());
    assert!(load(&["threadCount".into()]).is_err());
    let copy = load(&[
        "threadCount".into(),
        "readConfig".into(),
        "coverConfig".into(),
    ])?;
    assert_eq!(
        copy.settings,
        serde_json::json!({"ttsTimer":9, "themeConfig":[], "coverRule":{}})
    );
    Ok(())
}

#[test]
fn android_zip_converts_flat_sources_before_merging_without_overwriting_existing_rules()
-> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("library.db");
    let mut store = Store::open(path.to_str().unwrap(), true, "zh_CN", str::cmp)?;
    let root = store.backup_root()?;
    let stage = root.join("import");
    fs::create_dir_all(&stage)?;
    let file = stage.join("backup.zip");
    let write = |url: &str| -> Result<()> {
        let mut zip = ZipWriter::new(File::create(&file)?);
        zip.start_file("config.xml", SimpleFileOptions::default())?;
        zip.write_all(b"<map/>")?;
        zip.start_file("bookSource.json", SimpleFileOptions::default())?;
        serde_json::to_writer(
            &mut zip,
            &serde_json::json!([
                {"bookSourceUrl":"new","bookSourceName":"新","bookSourceType":0,
                 "lastUpdateTime":22,"respondTime":10,"weight":1,"ruleSearch":{"bookList":"ul li"}},
                {"bookSourceUrl":"old","bookSourceName":"旧","ruleSearchUrl":url,"ruleSearchList":"li|p",
                 "enable":false,"ruleBookContent":"$p@text","bookSourceType":"AUDIO"}
            ]),
        )?;
        zip.finish()?;
        Ok(())
    };
    let load =
        |exclude: &[String]| Store::prepare_snapshot(root.clone(), file.to_str().unwrap(), exclude);
    let count = |store: &Store| {
        store
            .db
            .query_row("SELECT count(*) FROM book_sources", [], |r| {
                r.get::<_, usize>(0)
            })
    };
    write("invalid|bad")?;
    assert!(load(&[]).is_err());
    store.restore_snapshot(load(&["book_sources".into()])?)?;
    assert_eq!(count(&store)?, 0);
    write("q=searchKey&p=searchPage")?;
    store.restore_snapshot(load(&[])?)?;
    write("replacement")?;
    store.restore_snapshot(load(&[])?)?;
    assert_eq!(count(&store)?, 2);
    let mut stmt = store.db.prepare(
        "SELECT bookSourceUrl,bookSourceType,enabled,searchUrl,ruleSearch,ruleContent FROM book_sources ORDER BY bookSourceUrl"
    )?;
    let mut rows = stmt.query([])?;
    let new = rows.next()?.unwrap();
    assert_eq!(new.get::<_, String>(4)?, r#"{"bookList":"ul li"}"#);
    let old = rows.next()?.unwrap();
    assert_eq!(old.get::<_, String>(0)?, "old");
    assert_eq!(old.get::<_, i64>(1)?, 1);
    assert_eq!(old.get::<_, i64>(2)?, 0);
    assert_eq!(old.get::<_, String>(3)?, "q={{key}}&p={{page}}");
    assert_eq!(old.get::<_, String>(4)?, r#"{"bookList":"li||p"}"#);
    assert_eq!(old.get::<_, String>(5)?, r#"{"content":"p@text"}"#);
    Ok(())
}

#[test]
fn android_zip_merges_online_books_skips_private_paths_and_ignores_secrets() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("library.db");
    let mut store = Store::open(path.to_str().unwrap(), true, "zh_CN", str::cmp)?;
    let root = store.backup_root()?;
    let stage = root.join("import");
    fs::create_dir_all(&stage)?;
    let file = stage.join("backup.zip");
    let mut zip = ZipWriter::new(File::create(&file)?);
    for (name, text) in [
        (
            "config.xml",
            r#"<map><string name="appTtsEngine">123</string><string name="keep_light">300</string><string name="screenOrientation">2</string><string name="language">tw</string><string name="doubleHorizontalPage">2</string><int name="ttsTimer" value="12"/><string name="webDavPassword">secret</string></map>"#,
        ),
        (
            "bookshelf.json",
            r#"[{"origin":"loc_book","bookUrl":"/other/private.txt","name":"旧书","durChapterPos":30},{"origin":"https://s","bookUrl":"https://s/b","name":"山","durChapterIndex":4,"readConfig":{"useReplaceRule":false}}]"#,
        ),
        (
            "replaceRule.json",
            r#"[{"id":8,"order":23,"name":"r","pattern":"a","regex":"忽略"},
                {"id":"17","replaceSummary":"旧排版","regex":"旧","replacement":"新","serialNumber":-9,"useTo":"山","enable":false},
                {"id":18,"regex":"(","isRegex":true},{"regex":"缺少编号","enable":true}]"#,
        ),
        (
            "searchHistory.json",
            r#"[{"word":"冬","usage":1,"lastUseTime":123}]"#,
        ),
        (
            "readConfig.json",
            r##"[{"textSize":22,"bgStr":"#FFFFFF"}]"##,
        ),
        ("servers.json", "secret"),
    ] {
        zip.start_file(name, SimpleFileOptions::default())?;
        zip.write_all(text.as_bytes())?;
    }
    zip.finish()?;
    let load =
        |exclude: &[String]| Store::prepare_snapshot(root.clone(), file.to_str().unwrap(), exclude);
    assert_eq!(
        store.application("hasDirectory", br#"["https://s/b"]"#)?,
        "[false,[]]"
    );
    let skipped = store.restore_snapshot(load(&["books".into(), "settings".into()])?)?;
    assert!(!skipped.contains("ttsTimer"));
    assert!(!skipped.contains("textSize"));
    let result: Value = serde_json::from_str(&store.restore_snapshot(load(&[])?)?)?;
    assert_eq!(
        result[0]["settings"],
        serde_json::json!({"appTtsEngine":"123","screenOrientation":"2","keep_light":"300","language":"tw","doubleHorizontalPage":"2","ttsTimer":12,"readConfig":[{"textSize":22,"bgStr":"#FFFFFF"}]})
    );
    assert_eq!(result[0]["androidLocalPending"], 1);
    assert_eq!(result[0]["books"], 2);
    assert!(
        store
            .db
            .prepare(
                "SELECT 1 FROM books WHERE bookUrl LIKE 'pending-local:%' AND durChapterPos=30"
            )?
            .exists([])?
    );
    store.restore_snapshot(load(&[])?)?;
    let row = store.db.query_row(
        "SELECT count(*),durChapterIndex,readConfig FROM books WHERE origin!='loc_book'",
        [],
        |r| {
            Ok((
                r.get::<_, i32>(0)?,
                r.get::<_, i32>(1)?,
                r.get::<_, String>(2)?,
            ))
        },
    )?;
    assert_eq!(row, (1, 4, r#"{"useReplaceRule":false}"#.into()));
    assert_eq!(
        store
            .db
            .query_row("SELECT sortOrder FROM replace_rules WHERE id=8", [], |r| {
                r.get::<_, i32>(0)
            })?,
        23
    );
    let rule = serde_json::json!({
        "uploadUrl":"https://example.invalid/upload",
        "downloadUrlRule":"$.msg","summary":"example","compress":true
    });
    let cover = serde_json::json!({
        "enable":false,"searchUrl":"https://example.invalid/?q={{key}}","coverRule":"img@src"
    });
    let write = store.snapshot(
        serde_json::json!({"xml":"<map/>","directLinkUploadRule":rule,"coverRule":cover}),
        true,
    )?;
    let exported: Value = serde_json::from_str(&write()?)?;
    let path = exported[0].as_str().unwrap();
    let (_, names) = Store::open_snapshot(&root, path)?;
    assert!(names.contains("directLinkUploadRule.json"));
    assert!(names.contains("coverRule.json"));
    let without = Store::prepare_snapshot(root.clone(), path, &["settings".into()])?;
    assert!(without.settings.get("directLinkUploadRule").is_none());
    assert!(without.settings.get("coverRule").is_none());
    let copy = Store::prepare_snapshot(root, path, &[])?;
    assert_eq!(copy.settings["directLinkUploadRule"], rule);
    assert_eq!(copy.settings["coverRule"], cover);
    assert_eq!(copy.data["search_keywords"].len(), 2);
    assert_eq!(copy.data["books"].len(), 2);
    let mut target = Store::open(":memory:", true, "zh_CN", str::cmp)?;
    target.restore_snapshot(copy)?;
    assert!(target.db.prepare(
        "SELECT 1 FROM replace_rules WHERE id=17 AND name='旧排版' AND sortOrder=-9 AND pattern='旧'
         AND replacement='新' AND scope='山' AND isEnabled=0 AND isRegex=0 AND scopeContent=1 AND scopeTitle=0"
    )?.exists([])?);
    assert!(
        !target
            .db
            .prepare("SELECT 1 FROM replace_rules WHERE id=18")?
            .exists([])?
    );
    assert!(
        target
            .db
            .prepare("SELECT 1 FROM replace_rules WHERE pattern='缺少编号' AND isEnabled=1")?
            .exists([])?
    );
    assert_eq!(
        target
            .db
            .query_row("SELECT sortOrder FROM replace_rules WHERE id=8", [], |r| {
                r.get::<_, i32>(0)
            })?,
        23
    );
    Ok(())
}

#[test]
fn android_pdf_segments_restore_the_last_page_and_round_trip_only_matched_bookmarks() -> Result<()>
{
    use crate::api::database::ImportOptions;
    for hidden in [false, true] {
        let root = tempfile::tempdir()?;
        let mut store = Store::open(
            root.path().join("funread.db").to_str().unwrap(),
            true,
            "zh_CN",
            str::cmp,
        )?;
        let path = root.path().join("books/one/book.pdf");
        fs::create_dir_all(path.parent().unwrap())?;
        fs::write(&path, "%PDF-1.5")?;
        let url = path.to_str().unwrap();
        let pos = if hidden { 4 } else { 9 };
        store.db.execute_batch(
            "INSERT INTO books(bookUrl,name,origin,originName,type,totalChapterNum,durChapterIndex,durChapterTitle)
             VALUES('pending-local:old','画册','loc_book','画册.pdf',264,3,2,'分段_2');
             INSERT INTO bookmarks VALUES(101,'画册','',2,0,'分段_2','末尾','备注');
             INSERT INTO bookmarks VALUES(102,'普通书','',2,4,'第二章','文本','');",
        )?;
        store
            .db
            .execute("UPDATE books SET durChapterPos=?", [pos])?;
        store
            .db
            .execute("UPDATE bookmarks SET chapterPos=? WHERE time=101", [pos])?;
        let attach = |count| {
            Store::prepare_import(
                url.into(),
                "画册.pdf".into(),
                200,
                &[],
                Some(count),
                Some(["pending-local:old".into(), "画册".into(), String::new()]),
                ImportOptions {
                    pdf_title_hidden: hidden,
                    ..Default::default()
                },
            )
        };
        assert!(attach(22)?(&mut store).is_err());
        assert_eq!(
            store.db.query_row(
                "SELECT chapterIndex FROM bookmarks WHERE time=101",
                [],
                |r| r.get::<_, usize>(0)
            )?,
            2
        );
        attach(23)?(&mut store)?;
        let saved:(usize,usize,String,usize,usize,String) = store.db.query_row(
            "SELECT durChapterIndex,durChapterPos,durChapterTitle,chapterIndex,chapterPos,chapterName
             FROM books,bookmarks WHERE time=101",[],
            |r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?,r.get(5)?)))?;
        assert_eq!(saved, (22, 0, "第 23 页".into(), 22, 0, "第 23 页".into()));
        let refresh = |n| serde_json::to_vec(&(url, format!("{url}#22"), "", n));
        assert!(store.application("refreshText", &refresh(0)?).is_err());
        assert!(store.application("refreshText", &refresh(22)?).is_err());
        store.application("refreshText", &refresh(24)?)?;
        let count: usize = store
            .db
            .query_row("SELECT totalChapterNum FROM books", [], |r| r.get(0))?;
        assert_eq!(count, 24);
        let sections: Vec<Value> = serde_json::from_str(&store.view(if hidden {
            "bookmarksNoTitle"
        } else {
            "bookmarks"
        })?)?;
        let marks: Vec<_> = sections.iter().map(|s| &s["entries"][0]).collect();
        let shown = marks.iter().find(|m| m["time"] == 101).unwrap();
        assert_eq!(shown["chapterIndex"], 2);
        assert_eq!(shown["chapterName"], "分段_2");
        assert_eq!(shown["chapterPos"], pos);
        assert_eq!(
            marks.iter().find(|m| m["time"] == 102).unwrap()["chapterName"],
            "第二章"
        );
        let settings = serde_json::json!({"xml":"<map/>","localProgress":true,"readConfig":[{"titleMode":if hidden {2}else{0}}]});
        let result: Value = serde_json::from_str(&store.snapshot(settings, true)?()?)?;
        let (mut zip, _) =
            Store::open_snapshot(&store.backup_root()?, result[0].as_str().unwrap())?;
        let shelf: Vec<Value> = serde_json::from_reader(zip.by_name("bookshelf.json")?)?;
        assert_eq!(shelf.len(), 1);
        assert_eq!(shelf[0]["durChapterIndex"], 2);
        assert_eq!(shelf[0]["durChapterTitle"], "分段_2");
        assert_eq!(shelf[0]["durChapterPos"], pos);
        assert_eq!(shelf[0]["totalChapterNum"], 3);
        assert_eq!(shelf[0]["latestChapterTitle"], "分段_2");
        assert!(!serde_json::to_string(&shelf)?.contains(url));
        let marks: Vec<Value> = serde_json::from_reader(zip.by_name("bookmark.json")?)?;
        let restored = marks.iter().find(|m| m["time"] == 101).unwrap();
        assert_eq!(restored["chapterName"], "分段_2");
        assert_eq!(restored["chapterIndex"], 2);
        assert_eq!(restored["chapterPos"], pos);
        let other = marks.iter().find(|m| m["time"] == 102).unwrap();
        assert_eq!(other["chapterName"], "第二章");
        assert_eq!(other["chapterPos"], 4);
    }
    Ok(())
}

#[test]
fn snapshot_keeps_only_live_chapter_edits_and_manual_titles() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("library.db");
    let mut store = Store::open(path.to_str().unwrap(), true, "zh_CN", str::cmp)?;
    store.db.execute_batch(
        "INSERT INTO books(bookUrl,origin,name,type,totalChapterNum)
         VALUES('书','s','book',8,2),('preview','s','trial',1032,1);
         INSERT INTO chapters(bookUrl,[index],url,title,baseUrl,isVolume,isVip,isPay)
         VALUES('书',0,'k','first','',0,0,0),('书',1,'j','second','',0,0,0),
               ('preview',0,'m','trial','',0,0,0);
         INSERT INTO caches VALUES('rename:text:3:书:orphan','ignore',0)",
    )?;
    store.application(
        "editChapter",
        r#"["书",0,"k",null,null,["first","changed"]]"#.as_bytes(),
    )?;
    store.application(
        "editChapter",
        r#"["书",1,"j",null,"custom",["second","edited"]]"#.as_bytes(),
    )?;
    store.application(
        "editChapter",
        br#"["preview",0,"m",null,"skip",["trial","skip"]]"#,
    )?;
    let result: Value = serde_json::from_str(&store.snapshot(serde_json::json!({}), false)?()?)?;
    let copy = Store::prepare_snapshot(store.backup_root()?, result[0].as_str().unwrap(), &[])?;
    assert_eq!(copy.renames.len(), 1);
    assert_eq!(copy.renames["书"].len(), 2);
    assert_eq!(copy.edits.len(), 1);
    assert_eq!(copy.edits["书"].len(), 1);
    let mut target = Store::open(":memory:", true, "zh_CN", str::cmp)?;
    target.restore_snapshot(copy)?;
    assert_eq!(target.chapter_edit("书", 0, "k")?, None);
    assert_eq!(
        target.chapter_edit("书", 1, "j")?.as_deref(),
        Some("custom")
    );
    assert!(
        target
            .db
            .prepare("SELECT 1 FROM caches WHERE key='rename:text:3:书:k' AND value='first'")?
            .exists([])?
    );
    target.application(
        "editChapter",
        r#"["书",1,"j","custom",null,["edited","second"]]"#.as_bytes(),
    )?;
    assert!(target.has_chapter_edits("书")?);
    target.application(
        "editChapter",
        r#"["书",0,"k",null,null,["changed","first"]]"#.as_bytes(),
    )?;
    assert!(!target.has_chapter_edits("书")?);
    Ok(())
}

#[test]
fn snapshot_stages_only_selected_reader_assets() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("library.db");
    let store = Store::open(path.to_str().unwrap(), true, "zh_CN", str::cmp)?;
    for name in [
        "reader-font",
        "reader-font-1",
        "reader-font-2",
        "reader-font-3",
        "paper-0",
        "paper-1",
        "dayCover",
        "nightCover",
    ] {
        fs::write(dir.path().join(name), name)?;
    }
    let settings = serde_json::json!({
        "dayCover":true, "nightCover":"../reader-font", "readingStyle":{
            "font":3, "sharedLayout":{"font":3, "fontSlot":1},
            "styles":[
                {"image":"custom","layout":{"font":3, "fontSlot":2}},
                {"image":"../reader-font","layout":{"font":3, "fontSlot":"../reader-font-3"}},
                {"layout":{"font":3, "fontSlot":1}},
                {"layout":{"font":1, "fontSlot":3}}
            ]
        }
    });
    let result: Value = serde_json::from_str(&store.snapshot(settings, false)?()?)?;
    let path = result[0].as_str().unwrap();
    let stage = Path::new(path).parent().unwrap();
    Store::prepare_snapshot(store.backup_root()?, path, &["settings".into()])?;
    assert!(!stage.join("reader-font").exists());
    assert!(!stage.join("reader-font-1").exists());
    Store::prepare_snapshot(store.backup_root()?, path, &["readConfig".into()])?;
    assert_eq!(fs::read(stage.join("dayCover"))?, b"dayCover");
    assert!(!stage.join("reader-font").exists());
    assert!(!stage.join("reader-font-1").exists());
    assert!(!stage.join("paper-0").exists());
    Store::prepare_snapshot(store.backup_root()?, path, &["coverConfig".into()])?;
    assert_eq!(fs::read(stage.join("reader-font"))?, b"reader-font");
    assert_eq!(fs::read(stage.join("reader-font-1"))?, b"reader-font-1");
    assert_eq!(fs::read(stage.join("reader-font-2"))?, b"reader-font-2");
    assert!(!stage.join("reader-font-3").exists());
    assert_eq!(fs::read(stage.join("paper-0"))?, b"paper-0");
    assert!(!stage.join("paper-1").exists());
    assert_eq!(fs::read(stage.join("dayCover"))?, b"dayCover");
    assert!(!stage.join("nightCover").exists());
    Ok(())
}
