use super::{Result, Snapshot, TABLES, Value};
use std::collections::{BTreeMap, HashSet};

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

fn preferences(bytes: &[u8]) -> Result<Value> {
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
        let raw = node.attribute("value").unwrap_or_default();
        let value = match node.tag_name().name() {
            "boolean" => Value::from(raw.parse::<bool>()?),
            "int" => Value::from(raw.parse::<i32>()?),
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
                        | "exportCharset"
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
        <string name="searchScope">仙侠,历史</string>
        <boolean name="changeSourceLoadToc" value="true"/>
        <int name="system_typefaces" value="2"/>
        <string name="episodeExportFileName">书名-分卷</string>
        <string name="fontFolder">content://private</string>
    </map>"#;
    assert_eq!(
        preferences(xml.as_bytes())?,
        serde_json::json!({
            "searchGroup":"仙侠", "searchScope":"仙侠,历史",
            "changeSourceLoadToc":true, "system_typefaces":2, "episodeExportFileName":"书名-分卷"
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
        let file = format!("{}.json", filename(table));
        // Android backups only include bookshelf metadata, never chapters or private book files.
        if table != "chapters" && !skip(table) && names.contains(&file) {
            let records: Vec<Value> = serde_json::from_slice(&read(&file)?)?;
            for mut record in records {
                if !record.is_object() {
                    return Err(format!("备份记录格式无效 {file}").into());
                }
                if table == "books"
                    && (record["origin"].is_null() || record["origin"] == "loc_book")
                {
                    if skip("local") {
                        continue;
                    }
                    // Only retain identity and progress. A backup must never select a file to read.
                    let id = serde_json::to_string(&(&record["name"], &record["author"]))?;
                    record["bookUrl"] = Value::String(format!("pending-local:{id}"));
                    record["origin"] = Value::from("loc_book");
                    record["tocUrl"] = Value::from("");
                    record["type"] = Value::from(264);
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
        preferences(&read("config.xml")?)?
    } else {
        serde_json::json!({})
    };
    if !skip("settings") {
        for key in ["readConfig", "shareReadConfig", "themeConfig"] {
            let file = format!("{key}.json");
            if names.contains(&file) {
                let bytes = read(&file)?;
                if bytes.len() <= 1024 * 1024 {
                    settings[key] = serde_json::from_slice(&bytes)?;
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
    })
}

pub(super) fn export(table: &'static str, bytes: &[u8]) -> Result<(&'static str, Vec<u8>)> {
    let rows: super::Rows = serde_json::from_slice(bytes)?;
    let columns = &rows[0];
    let mut records = Vec::new();
    for row in rows.iter().skip(1) {
        if table == "books" && row[super::index(columns, "origin")?] == "loc_book" {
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
        records.push(record);
    }
    Ok((filename(table), serde_json::to_vec(&records)?))
}
