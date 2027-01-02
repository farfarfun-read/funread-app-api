use super::{Result, Store, Value};
use aes_gcm::{
    Aes256Gcm, KeyInit,
    aead::{Aead, OsRng, rand_core::RngCore},
    aes::{
        Aes128,
        cipher::{BlockDecryptMut, block_padding::Pkcs7},
    },
};
use base64::{Engine, engine::general_purpose::STANDARD};
use md5::{Digest, Md5};
use sha2::Sha256;
use std::{
    io::{Read, Write},
    path::PathBuf,
};

fn account_cipher(password: &str, salt: &[u8]) -> Aes256Gcm {
    let mut key = [0; 32];
    pbkdf2::pbkdf2_hmac::<Sha256>(password.as_bytes(), salt, 100_000, &mut key);
    Aes256Gcm::new(&key.into())
}

// v1.3.1 BackupAES writes a separate salt and nonce for each protected field.
fn encrypt(plain: &[u8], password: &str) -> Result<String> {
    if plain.is_empty() || plain.len() > 768 * 1024 {
        return Err("账号配置为空或过大".into());
    }
    let mut header = [0u8; 28];
    OsRng
        .try_fill_bytes(&mut header)
        .map_err(|_| "无法生成备份随机数")?;
    let nonce: [u8; 12] = header[16..].try_into()?;
    let encrypted = account_cipher(password, &header[..16])
        .encrypt(&nonce.into(), plain)
        .map_err(|_| "无法保护备份账号")?;
    let field = format!("v2:{}", STANDARD.encode([&header[..], &encrypted].concat()));
    if field.len() > 1024 * 1024 {
        return Err("账号配置过大".into());
    }
    Ok(field)
}

pub(super) fn protect(options: &Value, metadata: &mut Vec<u8>) -> Result<Option<Vec<u8>>> {
    let password = options["password"]
        .as_str()
        .filter(|value| !value.trim().is_empty())
        .ok_or("请先设置本地密码")?;
    let servers = match options.get("servers") {
        Some(Value::Array(rows)) if !rows.is_empty() => {
            Some(encrypt(&serde_json::to_vec(rows)?, password)?.into_bytes())
        }
        None => None,
        _ => return Err("远程书库列表无效".into()),
    };
    if let Some(secret) = options.get("syncPassword") {
        let xml = std::str::from_utf8(metadata)?;
        let document = roxmltree::Document::parse(xml)?;
        let map = document.root_element();
        if !map.has_tag_name("map")
            || !xml.ends_with("</map>")
            || map
                .children()
                .any(|n| n.attribute("name") == Some("web_dav_password"))
        {
            return Err("备份偏好设置无效".into());
        }
        let field = encrypt(secret.as_str().ok_or("同步密码无效")?.as_bytes(), password)?;
        metadata.truncate(metadata.len() - "</map>".len());
        write!(
            metadata,
            r#"<string name="web_dav_password">{field}</string></map>"#
        )?;
        if metadata.len() > 1024 * 1024 {
            return Err("账号配置过大".into());
        }
    } else if servers.is_none() {
        return Err("没有已保存的账号".into());
    }
    Ok(servers)
}

fn decrypt(field: &str, password: &str) -> Option<String> {
    let bytes = if let Some(encoded) = field.strip_prefix("v2:") {
        let payload = STANDARD.decode(encoded).ok()?;
        if payload.len() < 44 {
            return None;
        }
        let nonce: [u8; 12] = payload[16..28].try_into().ok()?;
        account_cipher(password, &payload[..16])
            .decrypt(&nonce.into(), &payload[28..])
            .ok()?
    } else {
        // Android's pre-v2 format is unauthenticated. Never write new backups in this format.
        let key = format!("{:x}", Md5::digest(password.as_bytes()));
        let mut data = STANDARD.decode(field).ok()?;
        ecb::Decryptor::<Aes128>::new_from_slice(&key.as_bytes()[..16])
            .ok()?
            .decrypt_padded_mut::<Pkcs7>(&mut data)
            .ok()?
            .to_vec()
    };
    String::from_utf8(bytes).ok()
}

impl Store {
    pub(crate) fn backup_accounts(root: PathBuf, file: &str, password: &str) -> Result<String> {
        let (mut zip, names) = Self::open_snapshot(&root, file)?;
        let mut read = |name: &str| -> Result<String> {
            let file = zip.by_name(name)?;
            let mut text = String::new();
            file.take(1024 * 1024 + 1).read_to_string(&mut text)?;
            if text.len() > 1024 * 1024 {
                return Err("账号配置过大".into());
            }
            Ok(text)
        };
        let invalid = "备份密码错误或账号数据损坏";
        let mut accounts = Vec::new();
        if names.contains("servers.json") {
            let text = read("servers.json")?;
            let plain = if text.trim_start().starts_with('[') {
                text
            } else {
                decrypt(&text, password).ok_or(invalid)?
            };
            let rows: Vec<Value> = serde_json::from_str(&plain).map_err(|_| invalid)?;
            for row in rows {
                if !row["type"].is_null() && row["type"] != "WEBDAV" {
                    continue;
                }
                let Some(raw) = row["config"].as_str() else {
                    continue;
                };
                let config: Value = serde_json::from_str(raw).map_err(|_| invalid)?;
                let mut entry = vec![
                    row["name"].clone(),
                    config["url"].clone(),
                    config["username"].clone(),
                    config["password"].clone(),
                ];
                if let Some(id) = row["id"].as_i64().filter(|id| *id > 0) {
                    entry.push(Value::from(id));
                }
                accounts.push(Value::Array(entry));
            }
        }
        if names.contains("config.xml") {
            let text = read("config.xml")?;
            let xml = roxmltree::Document::parse(&text).map_err(|_| invalid)?;
            let field = |key: &str| {
                xml.root_element()
                    .children()
                    .find(|node| node.has_tag_name("string") && node.attribute("name") == Some(key))
                    .map(|node| node.text().unwrap_or_default())
            };
            if let (Some(user), Some(cipher)) =
                (field("web_dav_account"), field("web_dav_password"))
                && !user.is_empty()
                && !cipher.is_empty()
            {
                let root = field("web_dav_url")
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .unwrap_or("https://dav.jianguoyun.com/dav/");
                let dir = field("webDavDir")
                    .unwrap_or("funread")
                    .trim()
                    .trim_matches('/');
                let address = format!("{}/{}", root.trim_end_matches('/'), dir);
                let secret = decrypt(cipher, password).ok_or(invalid)?;
                // Retain the directory for clients that display and edit the two fields separately.
                accounts.push(serde_json::json!(["原版 WebDAV", address, user, secret,
                    {"url":root,"folder":dir}]));
            }
        }
        Ok(serde_json::to_string(&(accounts, Vec::<String>::new()))?)
    }
}

#[test]
fn migrated_servers_preserve_android_long_ids_and_drop_unknown_protocols() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let folder = temp.path().join("upload");
    std::fs::create_dir(&folder)?;
    let file = folder.join("backup.zip");
    let mut zip = zip::ZipWriter::new(std::fs::File::create(&file)?);
    zip.start_file("servers.json", zip::write::SimpleFileOptions::default())?;
    let config =
        serde_json::json!({"url":"https://a.test", "username":"reader", "password":"demo"})
            .to_string();
    let id = 4611686018427387906_i64;
    serde_json::to_writer(
        &mut zip,
        &serde_json::json!([
            {"id":id, "name":"书库", "type":"WEBDAV", "config": config},
            {"id":10, "name":"错误类型", "type":"OTHER", "config": config}
        ]),
    )?;
    zip.finish()?;
    let rows: Value = serde_json::from_str(&Store::backup_accounts(
        temp.path().into(),
        file.to_str().unwrap(),
        "",
    )?)?;
    assert_eq!(
        rows[0],
        serde_json::json!([["书库", "https://a.test", "reader", "demo", id]])
    );
    Ok(())
}

#[test]
fn android_v2_account_restore_checks_password_and_tag() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let stage = temp.path().join("import");
    std::fs::create_dir(&stage)?;
    let file = stage.join("backup.zip");
    let mut payload = vec![1; 28];
    let mut key = [0; 32];
    pbkdf2::pbkdf2_hmac::<Sha256>(b"example", &payload[..16], 100_000, &mut key);
    let data = Aes256Gcm::new(&key.into())
        .encrypt(&[1; 12].into(), b"demo".as_slice())
        .unwrap();
    payload.extend(data);
    let encoded = format!("v2:{}", STANDARD.encode(&payload));
    let mut zip = zip::ZipWriter::new(std::fs::File::create(&file)?);
    zip.start_file("config.xml", zip::write::SimpleFileOptions::default())?;
    write!(
        zip,
        r#"<map><string name="web_dav_account">user</string><string name="web_dav_password">{encoded}</string></map>"#
    )?;
    zip.finish()?;
    let load =
        |password| Store::backup_accounts(temp.path().into(), file.to_str().unwrap(), password);
    assert!(load("incorrect").is_err());
    let rows: Value = serde_json::from_str(&load("example")?)?;
    assert_eq!(
        rows[0][0],
        serde_json::json!([
            "原版 WebDAV",
            "https://dav.jianguoyun.com/dav/funread",
            "user",
            "demo",
            {"url":"https://dav.jianguoyun.com/dav/","folder":"funread"}
        ])
    );
    payload[30] ^= 1;
    assert!(decrypt(&format!("v2:{}", STANDARD.encode(payload)), "example").is_none());
    assert!(decrypt("v2:AA==", "example").is_none());
    Ok(())
}

#[test]
fn legacy_account_field_uses_android_hex_key_and_padding() {
    use aes_gcm::aes::cipher::BlockEncryptMut;
    let hash = format!("{:x}", Md5::digest("示例".as_bytes()));
    let mut buffer = [0; 32];
    buffer[..4].copy_from_slice(b"demo");
    let encrypted = ecb::Encryptor::<Aes128>::new_from_slice(&hash.as_bytes()[..16])
        .unwrap()
        .encrypt_padded_mut::<Pkcs7>(&mut buffer, 4)
        .unwrap();
    assert_eq!(
        decrypt(&STANDARD.encode(encrypted), "示例").as_deref(),
        Some("demo")
    );
}

#[test]
fn protected_android_export_requires_consent_and_round_trips_saved_accounts() -> Result<()> {
    use serde_json::json;
    let dir = tempfile::tempdir()?;
    let db = Store::open(
        dir.path().join("library.db").to_str().unwrap(),
        true,
        "zh_CN",
        str::cmp,
    )?;
    let xml = r#"<map><string name="web_dav_account">同步&amp;甲</string><string name="web_dav_url">https://a.test/</string><string name="webDavDir">目录</string></map>"#;
    let local = "中文样例😀";
    let rows = json!([{"name":"自选书库","id":9223372036854775807i64,"type":"WEBDAV","sortNumber":0,
        "config":json!({"url":"https://b.test/","username":"读者","password":"only-for-other"}).to_string()
    }]);
    let protected = json!({"xml":xml,"androidAccounts":{
        "password":local,"servers":rows,"syncPassword":"only-for-sync"
    }});
    assert!(db.snapshot(protected.clone(), false).is_err());
    let empty = json!({"xml":xml,"androidAccounts":{"password":" ","servers":rows}});
    assert!(db.snapshot(empty, true)?().is_err());
    assert!(!db.backup_root()?.exists());
    let mut previous = None;
    for settings in [json!({"xml":"<map/>"}), protected.clone(), protected] {
        let output: Value = serde_json::from_str(&db.snapshot(settings.clone(), true)?()?)?;
        let path = output[0].as_str().unwrap();
        let (mut zip, names) = Store::open_snapshot(&db.backup_root()?, path)?;
        let mut config = String::new();
        zip.by_name("config.xml")?.read_to_string(&mut config)?;
        if settings.get("androidAccounts").is_none() {
            assert!(!names.contains("servers.json"));
            assert_eq!(config, "<map/>");
            continue;
        }
        let mut servers = String::new();
        zip.by_name("servers.json")?.read_to_string(&mut servers)?;
        assert!(servers.starts_with("v2:"));
        assert!(config.contains(r#"name="web_dav_password">v2:"#));
        for text in ["only-for-sync", "only-for-other", "自选书库", local] {
            assert!(!servers.contains(text) && !config.contains(text));
        }
        if let Some((other_xml, other_servers)) = previous {
            assert_ne!(config, other_xml);
            assert_ne!(servers, other_servers);
        }
        previous = Some((config, servers));
        let accounts: Value =
            serde_json::from_str(&Store::backup_accounts(db.backup_root()?, path, local)?)?;
        assert_eq!(
            accounts[0],
            json!([
                [
                    "自选书库",
                    "https://b.test/",
                    "读者",
                    "only-for-other",
                    9223372036854775807i64
                ],
                [
                    "原版 WebDAV",
                    "https://a.test/目录",
                    "同步&甲",
                    "only-for-sync",
                    {"url":"https://a.test/","folder":"目录"}
                ]
            ])
        );
        assert!(Store::backup_accounts(db.backup_root()?, path, "另一个密码").is_err());
    }
    Ok(())
}
