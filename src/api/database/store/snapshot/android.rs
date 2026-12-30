use super::{Result, Snapshot, TABLES, Value};
use std::collections::{BTreeMap, HashSet};

fn local_origin(origin: &Value) -> bool {
    origin.is_null()
        || origin.as_str().is_some_and(|value| {
            value == "loc_book" || value.starts_with("loc_book::") || value.starts_with("webDav::")
        })
}

fn filename(table: &str) -> &str {
    match table {
        "books" => "bookshelf",
        "book_sources" => "bookSource",
        "book_groups" => "bookGroup",
        "bookmarks" => "bookmark",
        "replace_rules" => "replaceRule",
        "txtTocRules" => "txtTocRule",
        "dictRules" => "dictRule",
        "rssStars" => "rssStar",
        "ruleSubs" => "sourceSub",
        "search_keywords" => "searchHistory",
        _ => table,
    }
}

fn preferences(bytes: &[u8], exclude: &[String]) -> Result<Value> {
    let xml = roxmltree::Document::parse(std::str::from_utf8(bytes)?)?;
    let root = xml.root_element();
    if !root.has_tag_name("map") {
        return Err("旧版偏好格式无效".into());
    }
    let mut values = serde_json::Map::new();
    for node in root.children().filter(|n| n.is_element()) {
        let Some(name) = node.attribute("name") else {
            continue;
        };
        if exclude.iter().any(|key| key == name) {
            continue;
        }
        let raw = node.attribute("value").unwrap_or_default();
        let value = match node.tag_name().name() {
            "boolean" => Value::from(raw.parse::<bool>()?),
            "int" => Value::from(raw.parse::<i32>()?),
            "long" if name == "remoteServerId" => Value::from(raw.parse::<i64>()?),
            "string"
                if matches!(
                    name,
                    "doubleHorizontalPage"
                        | "themeMode"
                        | "language"
                        | "screenOrientation"
                        | "keep_light"
                        | "defaultHomePage"
                        | "progressBarBehavior"
                        | "prevKeyCodes"
                        | "nextKeyCodes"
                        | "appTtsEngine"
                        | "mangaColorFilter"
                        | "mangaFooterConfig"
                        | "exportCharset"
                        | "bookImportFileName"
                        | "bookExportFileName"
                        | "episodeExportFileName"
                        | "searchGroup"
                        | "searchScope"
                ) =>
            {
                Value::from(node.text().unwrap_or_default())
            }
            _ => continue,
        };
        values.insert(name.to_owned(), value);
    }
    Ok(Value::Object(values))
}

#[test]
fn android_source_and_export_preferences() -> Result<()> {
    let xml = r#"<map>
        <string name="searchGroup">仙侠</string>
        <long name="remoteServerId" value="4611686018427387906"/>
        <long name="private" value="42"/>
        <boolean name="autoCheckNewBackup" value="false"/>
        <string name="searchScope">仙侠,历史</string>
        <boolean name="changeSourceLoadToc" value="true"/>
        <int name="system_typefaces" value="2"/>
        <string name="episodeExportFileName">书名-分卷</string>
        <string name="bookImportFileName">name=src; author=''</string>
        <int name="localBookImportSort" value="2" />
        <string name="mangaColorFilter">{"b":123}</string>
        <string name="mangaFooterConfig">{"hideFooter":true}</string>
        <string name="fontFolder">content://private</string>
    </map>"#;
    assert_eq!(
        preferences(xml.as_bytes(), &[])?,
        serde_json::json!({
            "searchGroup":"仙侠", "searchScope":"仙侠,历史",
            "remoteServerId":4611686018427387906_i64, "autoCheckNewBackup":false,
            "mangaColorFilter":r#"{"b":123}"#, "mangaFooterConfig":r#"{"hideFooter":true}"#,
            "changeSourceLoadToc":true, "system_typefaces":2, "episodeExportFileName":"书名-分卷",
            "bookImportFileName":"name=src; author=''", "localBookImportSort":2
        })
    );
    Ok(())
}

fn column(field: &Value, record: &Value) -> Result<Value> {
    let key = field["fieldPath"].as_str().ok_or("缺少原版字段名")?;
    let value = &record[key];
    if value.is_null() {
        if field["notNull"] == false {
            return Ok(Value::Null);
        }
        return match field["defaultValue"].as_str() {
            Some("''") => Ok(Value::from("")),
            Some(s) if s.starts_with('\x27') && s.ends_with('\x27') => {
                Ok(Value::from(&s[1..s.len() - 1]))
            }
            Some(n) => Ok(Value::from(n.parse::<i64>()?)),
            None => Err(format!("旧版备份缺少字段 {key}").into()),
        };
    }
    match field["affinity"].as_str() {
        Some("INTEGER") if value.is_i64() || value.is_boolean() => Ok(value.clone()),
        Some("TEXT") if value.is_string() => Ok(value.clone()),
        Some("TEXT") if value.is_object() || value.is_array() => Ok(Value::from(value.to_string())),
        _ => Err(format!("旧版备份字段类型不符 {key}").into()),
    }
}

pub(super) fn prepare(
    names: &HashSet<String>,
    mut read: impl FnMut(&str) -> Result<Vec<u8>>,
    exclude: &[String],
) -> Result<Snapshot> {
    if !names.contains("config.xml") && !names.contains("bookshelf.json") {
        return Err("不是可识别的趣读备份".into());
    }
    let skip = |table: &str| exclude.iter().any(|key| key == table);
    let schema: Value = serde_json::from_str(super::super::super::SCHEMA)?;
    let entities = schema["database"]["entities"]
        .as_array()
        .ok_or("缺少书库结构")?;
    let mut data = BTreeMap::new();
    let mut pending = 0;
    for &table in TABLES {
        let entity = entities
            .iter()
            .find(|e| e["tableName"] == table)
            .ok_or("缺少书库表")?;
        let fields = entity["fields"].as_array().ok_or("缺少书库字段")?;
        let mut rows = vec![fields.iter().map(|f| f["columnName"].clone()).collect()];
        let mut file = format!("{}.json", filename(table));
        if table == "replace_rules" && !names.contains(&file) {
            file = "myBookReplaceRule.json".to_owned();
        }
        // Android backups only include bookshelf metadata, never chapters or private book files.
        if table != "chapters" && !skip(table) && names.contains(&file) {
            let records: Vec<Value> = serde_json::from_slice(&read(&file)?)?;
            for mut record in records {
                if !record.is_object() {
                    return Err(format!("备份记录格式无效 {file}").into());
                }
                if table == "book_sources" {
                    record = crate::api::legacy_source::normalize(record)?;
                }
                if table == "replace_rules" && record.get("regex").is_some() {
                    let Some(rule) =
                        crate::api::imports::replacement_rows(Value::Array(vec![record]))?.pop()
                    else {
                        continue;
                    };
                    record = rule;
                    if record["id"].is_null() {
                        let now = std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)?
                            .as_millis();
                        record["id"] = i64::try_from(now + rows.len() as u128)?.into();
                    }
                }
                if table == "books" && local_origin(&record["origin"]) {
                    if skip("local") {
                        continue;
                    }
                    // Only retain identity and progress. A backup must never select a file to read.
                    let id = serde_json::to_string(&(
                        &record["name"],
                        record["author"].as_str().unwrap_or_default(),
                    ))?;
                    let mut kind = 264;
                    if let Some(config) = record["readConfig"].as_object_mut() {
                        config.remove("archiveName");
                    }
                    if let Some(archive) = record["origin"]
                        .as_str()
                        .and_then(|origin| origin.strip_prefix("loc_book::"))
                        .filter(|name| super::super::local::valid_archive_name(name))
                        && (record["readConfig"].is_null() || record["readConfig"].is_object())
                    {
                        record["readConfig"]["archiveName"] = Value::from(archive);
                        kind |= 512;
                    }
                    record["bookUrl"] = Value::String(format!("pending-local:{id}"));
                    record["origin"] = Value::from("loc_book");
                    record["tocUrl"] = Value::from("");
                    record["type"] = Value::from(kind);
                    pending += 1;
                }
                rows.push(
                    fields
                        .iter()
                        .map(|field| column(field, &record))
                        .collect::<Result<_>>()?,
                );
            }
        }
        data.insert(table.to_owned(), rows);
    }
    let mut settings = if !skip("settings") && names.contains("config.xml") {
        preferences(&read("config.xml")?, exclude)?
    } else {
        serde_json::json!({})
    };
    if !skip("settings") {
        for key in super::ANDROID_CONFIGS {
            if skip("readConfig") && matches!(key, "readConfig" | "shareReadConfig") {
                continue;
            }
            let file = format!("{key}.json");
            if names.contains(&file) {
                let bytes = read(&file)?;
                if bytes.len() <= 1024 * 1024 {
                    // Damaged optional rules must not block recovery of books.
                    settings[key] = match serde_json::from_slice(&bytes) {
                        Ok(value) => value,
                        Err(_) if matches!(key, "directLinkUploadRule" | "coverRule") => {
                            Value::Null
                        }
                        Err(error) => return Err(error.into()),
                    };
                }
            }
        }
    }
    Ok(Snapshot {
        data,
        settings,
        android_pending: Some(pending),
        local: Default::default(),
        edits: Default::default(),
        renames: Default::default(),
    })
}

#[test]
fn legacy_replacement_file_is_optional_and_never_shadows_the_current_file() -> Result<()> {
    let mut names = HashSet::from(["config.xml".to_owned(), "myBookReplaceRule.json".to_owned()]);
    let read = |path: &str| -> Result<Vec<u8>> {
        match path {
            "config.xml" => Ok(b"<map/>".to_vec()),
            "myBookReplaceRule.json" => {
                Ok(br#"[{"id":23,"regex":"[","replaceSummary":"old"}]"#.to_vec())
            }
            "replaceRule.json" => Ok(br#"[{"id":17,"name":"modern","pattern":"x"}]"#.to_vec()),
            _ => panic!("unexpected backup entry"),
        }
    };
    let legacy = prepare(&names, read, &[])?;
    let rules = &legacy.data["replace_rules"];
    assert_eq!(rules[1][super::index(&rules[0], "id")?], 23);
    assert_eq!(rules[1][super::index(&rules[0], "isEnabled")?], false);
    assert_eq!(rules[1][super::index(&rules[0], "isRegex")?], false);
    let skip = prepare(&names, read, &["replace_rules".into()])?;
    assert_eq!(skip.data["replace_rules"].len(), 1);
    names.insert("replaceRule.json".into());
    let modern = prepare(&names, read, &[])?;
    let rules = &modern.data["replace_rules"];
    assert_eq!(rules.len(), 2);
    assert_eq!(rules[1][super::index(&rules[0], "id")?], 17);
    Ok(())
}

#[test]
fn android_archives_keep_safe_names_and_progress_without_private_locations() -> Result<()> {
    let names = HashSet::from(["bookshelf.json".to_string()]);
    let archive = serde_json::to_vec(&serde_json::json!([{
        "origin": "loc_book::春.ZIP", "originName": "河.txt", "bookUrl": "/private/data",
        "name": "河", "durChapterIndex": 2, "durChapterPos": 14, "readConfig": {"splitLongChapter":false}
    }, {
        "origin": "loc_book::../private.7z", "originName": "山.txt", "bookUrl": "/private/books",
        "name": "山", "tocUrl": "content://private", "readConfig":{"archiveName":"../private.7z"}
    }, {
        "origin": "loc_book::湖.rar", "originName": "湖.txt", "name": "湖"
    }]))?;
    let snapshot = prepare(&names, |_| Ok(archive.clone()), &[])?;
    assert_eq!(snapshot.android_pending, Some(3));
    let books = &snapshot.data["books"];
    let field =
        |row: usize, key| super::index(&books[0], key).map(|index| books[row][index].clone());
    for row in 1..=3 {
        assert_eq!(field(row, "origin")?, "loc_book");
        assert_eq!(field(row, "type")?, if row == 2 { 264 } else { 264 | 512 });
        assert!(
            field(row, "bookUrl")?
                .as_str()
                .unwrap()
                .starts_with("pending-local:")
        );
    }
    assert_eq!(field(1, "durChapterIndex")?, 2);
    assert_eq!(field(1, "durChapterPos")?, 14);
    assert_eq!(
        serde_json::from_str::<Value>(field(1, "readConfig")?.as_str().unwrap())?,
        serde_json::json!({"archiveName":"春.ZIP","splitLongChapter":false})
    );
    assert_eq!(
        serde_json::from_str::<Value>(field(3, "readConfig")?.as_str().unwrap())?,
        serde_json::json!({"archiveName":"湖.rar"})
    );
    let text = serde_json::to_vec(books)?;
    assert!(!std::str::from_utf8(&text)?.contains("private"));
    assert_eq!(export("books", &text, &Value::Null)?.1, b"[]");
    let (_, saved) = export("books", &text, &serde_json::json!({"localProgress":true}))?;
    assert!(!std::str::from_utf8(&saved)?.contains("private"));
    let again = prepare(&names, |_| Ok(saved.clone()), &[])?;
    assert_eq!(again.android_pending, Some(3));
    assert_eq!(again.data["books"], *books);
    let skipped = prepare(&names, |_| Ok(archive.clone()), &["local".into()])?;
    assert_eq!(skipped.android_pending, Some(0));
    assert_eq!(skipped.data["books"].len(), 1);
    Ok(())
}

#[test]
fn remote_backup_never_uses_the_archived_address_or_file_as_a_live_source() -> Result<()> {
    let names = HashSet::from(["bookshelf.json".to_string()]);
    let archive = serde_json::to_vec(&serde_json::json!([{
        "origin": "webDav::https://user:pass@host.invalid/books/a.txt",
        "bookUrl": "content://other/private", "originName": "a.txt", "tocUrl": "sensitive",
        "name": "河", "durChapterPos": 14
    }]))?;
    let snapshot = prepare(&names, |_| Ok(archive.clone()), &[])?;
    assert_eq!(snapshot.android_pending, Some(1));
    let books = &snapshot.data["books"];
    let field = |key| super::index(&books[0], key).map(|index| books[1][index].clone());
    assert_eq!(field("origin")?, "loc_book");
    assert_eq!(field("originName")?, "a.txt");
    assert_eq!(field("durChapterPos")?, 14);
    let text = serde_json::to_string(&books)?;
    for value in ["content://", "sensitive", "host.invalid", "pass"] {
        assert!(!text.contains(value));
    }
    let mut local = serde_json::json!({
        "name":"河", "author":"", "origin":"webDav::https://host.invalid/private",
        "bookUrl":"content://private", "coverUrl":"/private/cover", "originName":"/private/河.txt",
        "variable":"private", "readConfig":{"archiveName":"../private.zip","ttsEngine":"/private/voice",
          "/private":true, "startDate":{"year":2026,"month":12,"day":28}, "imageStyle":"SINGLE", "pageAnim":0}
    });
    local_progress(&mut local, false)?;
    assert_eq!(local["origin"], "loc_book");
    assert!(
        local["bookUrl"]
            .as_str()
            .unwrap()
            .starts_with("pending-local:/")
    );
    assert!(!local.to_string().contains("private"));
    assert_eq!(
        local["readConfig"],
        serde_json::json!({
            "startDate":{"year":2026,"month":12,"day":28},"imageStyle":"SINGLE","pageAnim":0
        })
    );
    local["readConfig"] = serde_json::json!(["private"]);
    local_progress(&mut local, false)?;
    assert!(local["readConfig"].is_null());
    let skipped = prepare(&names, |_| Ok(archive.clone()), &["local".into()])?;
    assert_eq!(skipped.android_pending, Some(0));
    assert_eq!(skipped.data["books"].len(), 1);
    Ok(())
}

// Android looks up missing local books by originName. Do not give the receiving
// app a usable path, a WebDAV URL, or a private cover or download address.
fn local_progress(record: &mut Value, hidden: bool) -> Result<()> {
    use super::super::local::{android_pdf_progress, valid_archive_name};
    use sha2::{Digest, Sha256};

    let id = Sha256::digest(serde_json::to_vec(&(&record["name"], &record["author"]))?);
    let archive = record["readConfig"]["archiveName"]
        .as_str()
        .or_else(|| record["origin"].as_str()?.strip_prefix("loc_book::"))
        .filter(|name| valid_archive_name(name));
    let origin = archive.map_or_else(
        || "loc_book".to_string(),
        |name| format!("loc_book::{name}"),
    );
    let kind = if archive.is_some() { 264 | 512 } else { 264 };
    if record["bookUrl"]
        .as_str()
        .is_some_and(|url| url.ends_with(".pdf"))
        && let (Some(page), Some(count)) = (
            record["durChapterIndex"].as_u64(),
            record["totalChapterNum"].as_u64(),
        )
        && page < count
        && count <= 50000
        && (record["durChapterTitle"] == format!("第 {} 页", page + 1)
            || record["latestChapterTitle"] == format!("第 {count} 页"))
    {
        let (chapter, title, position) = android_pdf_progress(page as usize, hidden);
        let (last, latest, _) = android_pdf_progress(count as usize - 1, hidden);
        record["durChapterIndex"] = chapter.into();
        record["durChapterTitle"] = title.into();
        record["durChapterPos"] = position.into();
        record["totalChapterNum"] = (last + 1).into();
        record["latestChapterTitle"] = latest.into();
    }
    record
        .as_object_mut()
        .ok_or("无效本地书记录")?
        .retain(|key, _| {
            matches!(
                key.as_str(),
                "name"
                    | "author"
                    | "originName"
                    | "group"
                    | "order"
                    | "wordCount"
                    | "charset"
                    | "readConfig"
                    | "latestChapterTitle"
                    | "latestChapterTime"
                    | "totalChapterNum"
                    | "durChapterIndex"
                    | "durChapterTitle"
                    | "durChapterPos"
                    | "durChapterTime"
            )
        });
    if let Some(config) = record.get_mut("readConfig").and_then(Value::as_object_mut) {
        config.retain(|key, value| match key.as_str() {
            "pageAnim" | "delTag" | "startChapter" | "dailyChapters" => value.is_i64(),
            "reverseToc" | "reSegment" | "useReplaceRule" | "splitLongChapter"
            | "readSimulating" => value.is_boolean(),
            "imageStyle" => matches!(value.as_str(), Some("DEFAULT" | "FULL" | "SINGLE" | "TEXT")),
            "startDate" => value.as_object().is_some_and(|date| {
                date.len() == 3
                    && ["year", "month", "day"]
                        .iter()
                        .all(|key| value[*key].is_i64())
            }),
            _ => false,
        });
    } else if let Some(config) = record.get_mut("readConfig") {
        *config = Value::Null;
    }
    if record["originName"]
        .as_str()
        .is_some_and(|s| s.contains(['/', '\\', ':']) || s.contains(char::is_control))
    {
        record["originName"] = "".into();
    }
    record["bookUrl"] = format!("pending-local:/{id:x}").into();
    record["origin"] = origin.into();
    record["tocUrl"] = "".into();
    record["type"] = kind.into();
    Ok(())
}

pub(super) fn export(
    table: &'static str,
    bytes: &[u8],
    settings: &Value,
) -> Result<(&'static str, Vec<u8>)> {
    let rows: super::Rows = serde_json::from_slice(bytes)?;
    let columns = &rows[0];
    let mut records = Vec::new();
    for row in rows.iter().skip(1) {
        let local = table == "books" && local_origin(&row[super::index(columns, "origin")?]);
        if local && settings["localProgress"] != true {
            continue;
        }
        let mut record = serde_json::Map::new();
        for (column, value) in columns.iter().zip(row) {
            if value.is_null() {
                continue;
            }
            let mut key = column.as_str().ok_or("无效字段名")?;
            if table == "replace_rules" && key == "sortOrder" {
                key = "order";
            }
            let value = match key {
                "canUpdate" | "enableRefresh" | "show" | "enabled" | "enabledExplore"
                | "enabledCookieJar" | "singleUrl" | "enableJs" | "loadWithBaseUrl"
                | "scopeTitle" | "scopeContent" | "isEnabled" | "isRegex" | "autoUpdate"
                | "enable" => Value::Bool(value == 1),
                "readConfig" if table == "books" => {
                    serde_json::from_str(value.as_str().ok_or("无效阅读配置")?)?
                }
                "ruleExplore" | "ruleSearch" | "ruleBookInfo" | "ruleToc" | "ruleContent"
                | "ruleReview"
                    if table == "book_sources" =>
                {
                    serde_json::from_str(value.as_str().ok_or("无效书源规则")?)?
                }
                _ => value.clone(),
            };
            record.insert(key.to_owned(), value);
        }
        let mut record = Value::Object(record);
        if local {
            local_progress(&mut record, settings["readConfig"][0]["titleMode"] == 2)?;
        }
        records.push(record);
    }
    Ok((filename(table), serde_json::to_vec(&records)?))
}
