use super::maintenance::scoped_path;
use serde_json::{Map, Value};
use std::fs::File;
use std::io::{self, ErrorKind, Seek};
use std::path::Path;

pub fn background_allowed(argb: u32, night: bool) -> bool {
    super::light_theme(argb) != night
}

pub fn palette(mut colors: [i32; 4], night: bool, ink: bool, fallback: i32) -> [i32; 5] {
    if ink {
        return [-1, -0x1000000, -1, -1, 0];
    }
    let reset = !background_allowed(colors[2] as u32, night);
    if reset {
        colors[2] = fallback;
    }
    let [primary, accent, background, bottom] = colors.map(|color| color | -0x1000000);
    [primary, accent, background, bottom, i32::from(reset)]
}

#[test]
fn theme_correction_never_overwrites_the_saved_palette_in_ink_mode() {
    let day = [1, 2, 0xeeeeee, 3];
    assert_eq!(palette(day, false, true, 0), [-1, -0x1000000, -1, -1, 0]);
    assert_eq!(
        palette(day, false, false, 0),
        [-0xffffff, -0xfffffe, -0x111112, -0xfffffd, 0]
    );
    assert_eq!(
        palette(day, true, false, 4),
        [-0xffffff, -0xfffffe, -0xfffffc, -0xfffffd, 1]
    );
}

#[test]
fn background_checks_the_day_night_luminance_boundary() {
    assert!(background_allowed(0xffbbbbbb, true));
    assert!(!background_allowed(0xffbbbbbb, false));
    assert!(!background_allowed(0xffbcbcbc, true));
    assert!(background_allowed(0xffbcbcbc, false));
}

// Imports replace the first matching row and retain the order of newly added names.
pub fn theme_order(
    saved: i32,
    count: i32,
    mut name: impl FnMut(i32) -> Option<Vec<u8>>,
) -> Option<Vec<i32>> {
    if !(0..=count).contains(&saved) {
        return None;
    }
    let mut positions = std::collections::HashMap::new();
    let mut order: Vec<i32> = (0..saved).collect();
    for i in 0..count {
        if i < saved {
            positions.entry(name(i)?).or_insert(i as usize);
        } else {
            let index = *positions.entry(name(i)?).or_insert_with(|| {
                order.push(i);
                order.len() - 1
            });
            order[index] = i;
        }
    }
    Some(order)
}

#[test]
fn a_bad_name_aborts_the_whole_theme_import() {
    assert_eq!(theme_order(-1, 2, |_| Some(vec![])), None);
    assert_eq!(theme_order(2, 1, |_| Some(vec![])), None);
    assert_eq!(theme_order(1, 3, |i| (i < 2).then_some(vec![])), None);
}

// v1.3.1 exports the selected style's indent, divider color, page mode and background.
pub fn export_style(selected: &str, shared: &str) -> Option<Vec<u8>> {
    let mut style: Map<String, Value> = serde_json::from_str(selected).ok()?;
    let mut layout: Map<String, Value> = serde_json::from_str(shared).ok()?;
    for key in [
        "textFont",
        "textBold",
        "textSize",
        "letterSpacing",
        "lineSpacingExtra",
        "paragraphSpacing",
        "titleMode",
        "titleSize",
        "titleTopSpacing",
        "titleBottomSpacing",
        "paddingBottom",
        "paddingLeft",
        "paddingRight",
        "paddingTop",
        "headerPaddingBottom",
        "headerPaddingLeft",
        "headerPaddingRight",
        "headerPaddingTop",
        "footerPaddingBottom",
        "footerPaddingLeft",
        "footerPaddingRight",
        "footerPaddingTop",
        "showHeaderLine",
        "showFooterLine",
        "tipHeaderLeft",
        "tipHeaderMiddle",
        "tipHeaderRight",
        "tipFooterLeft",
        "tipFooterMiddle",
        "tipFooterRight",
        "tipColor",
        "headerMode",
        "footerMode",
    ] {
        *style.get_mut(key)? = layout.remove(key)?;
    }
    serde_json::to_vec(&style).ok()
}

// The archive is unpacked in a new private folder. Existing device assets always win.
pub fn style_assets(json: &str, root: &Path, folder: &Path) -> io::Result<Vec<u8>> {
    let style: Value = serde_json::from_str(json)?;
    let field = |key: &str| {
        style
            .get(key)
            .and_then(Value::as_str)
            .ok_or(ErrorKind::InvalidData)
    };
    let font = field("textFont")?;
    let mut paths = Vec::with_capacity(4);
    let mut files = Vec::new();
    let mut asset = |name: &str, kind: &str| -> io::Result<String> {
        if name.contains('\0') || name.split('/').any(|part| part == "..") || name == "." {
            return Err(ErrorKind::PermissionDenied.into());
        }
        let source = scoped_path(folder, name, false).ok_or(ErrorKind::PermissionDenied)?;
        let target = scoped_path(root, &format!("{kind}/{name}"), true)
            .ok_or(ErrorKind::PermissionDenied)?;
        if source.is_file() {
            if !target.try_exists()? && !files.iter().any(|(_, path)| path == &target) {
                files.push((source, target.clone()));
            }
        } else if kind == "font" {
            return Ok(String::new());
        }
        target
            .into_os_string()
            .into_string()
            .map_err(|_| ErrorKind::InvalidData.into())
    };
    paths.push(asset(font, "font")?);
    for suffix in ["", "Night", "EInk"] {
        let kind = style
            .get(format!("bgType{suffix}"))
            .and_then(Value::as_i64)
            .ok_or(ErrorKind::InvalidData)?;
        let path = field(&format!("bgStr{suffix}"))?;
        paths.push(if kind == 2 {
            if path.contains('\0') {
                return Err(ErrorKind::PermissionDenied.into());
            }
            // Missing backgrounds keep a device path so WebDAV can supply them later.
            asset(path.rsplit('/').next().unwrap_or_default(), "bg")?
        } else {
            path.to_owned()
        });
    }
    let mut pending = Vec::with_capacity(files.len());
    for (source, target) in files {
        let staged = super::cache::stage_file(&target, &mut File::open(source)?, || Ok(()))?;
        pending.push((staged, target));
    }
    for (staged, target) in pending {
        if let Err(error) = staged.persist_noclobber(&target) {
            // Emulated Android storage can reject both RENAME_NOREPLACE and hard links.
            if error.error.kind() == ErrorKind::Unsupported
                || (cfg!(target_os = "android") && error.error.raw_os_error() == Some(1))
            {
                let mut input = error.file;
                input.as_file_mut().rewind()?;
                copy_new_asset(input.as_file_mut(), &target)?;
            } else if error.error.kind() != ErrorKind::AlreadyExists
                || !target.symlink_metadata()?.is_file()
            {
                return Err(error.error);
            }
        }
    }
    Ok(serde_json::to_vec(&paths)?)
}

fn copy_new_asset(input: &mut impl io::Read, target: &Path) -> io::Result<()> {
    let mut output = match File::create_new(target) {
        Ok(file) => file,
        Err(e) if e.kind() == ErrorKind::AlreadyExists && target.symlink_metadata()?.is_file() => {
            return Ok(());
        }
        Err(e) => return Err(e),
    };
    io::copy(input, &mut output)
        .and_then(|_| output.sync_all())
        .inspect_err(|_| {
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                let identity = |meta: std::fs::Metadata| (meta.dev(), meta.ino());
                if let Ok(created) = output.metadata()
                    && target
                        .symlink_metadata()
                        .is_ok_and(|current| identity(current) == identity(created))
                {
                    let _ = std::fs::remove_file(target);
                }
            }
            #[cfg(not(unix))]
            {
                drop(output);
                let _ = std::fs::remove_file(target);
            }
        })
}

#[test]
fn exclusive_asset_copy_keeps_conflicts_and_cleans_failed_writes() -> io::Result<()> {
    use std::io::Read;
    let root = tempfile::tempdir()?;
    let target = root.path().join("字体.ttf");
    copy_new_asset(&mut b"device".as_slice(), &target)?;
    copy_new_asset(&mut b"other".as_slice(), &target)?;
    assert_eq!(std::fs::read(&target)?, b"device");
    std::fs::remove_file(&target)?;
    struct Fault;
    impl Read for Fault {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            Err(ErrorKind::InvalidData.into())
        }
    }
    assert!(copy_new_asset(&mut b"start".as_slice().chain(Fault), &target).is_err());
    assert!(!target.try_exists()?);
    Ok(())
}

#[test]
fn validate_all_assets_before_copying() -> io::Result<()> {
    use std::fs;
    let root = tempfile::tempdir()?;
    let source = tempfile::tempdir()?;
    let mut style = serde_json::json!({
        "textFont": "雪.ttf", "bgType": 0, "bgStr": "#abcdef",
        "bgTypeNight": 1, "bgStrNight": "asset",
        "bgTypeEInk": 2, "bgStrEInk": "/old/纸.png"
    });
    let install = |value: &Value| style_assets(&value.to_string(), root.path(), source.path());
    let values: Vec<String> = serde_json::from_slice(&install(&style)?)?;
    assert_eq!(&values[..3], ["", "#abcdef", "asset"]);
    assert_eq!(Path::new(&values[3]), root.path().join("bg/纸.png"));
    fs::write(source.path().join("雪.ttf"), "font")?;
    fs::write(source.path().join("纸.png"), "image")?;
    for path in ["..", "old/.", "x\0y"] {
        style["bgStrEInk"] = Value::from(path);
        assert_eq!(
            install(&style).unwrap_err().kind(),
            ErrorKind::PermissionDenied
        );
        assert!(!root.path().join("font/雪.ttf").exists());
    }
    style["bgStrEInk"] = Value::from("纸.png");
    style["bgTypeNight"] = Value::from(2);
    style["bgStrNight"] = Value::from("/elsewhere/纸.png");
    let paths: Vec<String> = serde_json::from_slice(&install(&style)?)?;
    assert_eq!(paths[2], paths[3]);
    assert_eq!(fs::read(&paths[0])?, b"font");
    assert_eq!(fs::read(&paths[3])?, b"image");
    fs::write(&paths[0], "keep")?;
    install(&style)?;
    assert_eq!(fs::read(&paths[0])?, b"keep");
    Ok(())
}

#[cfg(all(test, unix))]
#[test]
fn a_linked_destination_cannot_redirect_a_style_import() -> io::Result<()> {
    let root = tempfile::tempdir()?;
    let source = tempfile::tempdir()?;
    std::os::unix::fs::symlink(source.path(), root.path().join("font"))?;
    let style = r#"{"textFont":"font.ttf"}"#;
    assert_eq!(
        style_assets(style, root.path(), source.path())
            .unwrap_err()
            .kind(),
        ErrorKind::PermissionDenied
    );
    Ok(())
}

pub(super) fn export_reader_package(bytes: &[u8]) -> Option<String> {
    use base64::{Engine, engine::general_purpose::STANDARD};
    use sha2::{Digest, Sha256};
    use std::io::{Cursor, Write};

    if bytes.len() > 48 << 20 {
        return None;
    }
    let [mut config, assets]: [Value; 2] = serde_json::from_slice(bytes).ok()?;
    let name = config["name"].as_str()?.trim();
    if name.is_empty() || name.len() > 256 {
        return None;
    }
    let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
    let options = zip::write::SimpleFileOptions::default();
    let mut remaining = 32usize << 20;
    for (field, kind) in [
        ("textFont", ""),
        ("bgStr", "bgType"),
        ("bgStrNight", "bgTypeNight"),
    ] {
        let Some(encoded) = assets[field].as_str() else {
            if field == "textFont" {
                config[field] = "".into();
            } else if config[kind] == 2 {
                return None;
            }
            continue;
        };
        let data = STANDARD.decode(encoded).ok()?;
        if data.is_empty() {
            return None;
        }
        remaining = remaining.checked_sub(data.len())?;
        let ext = if field == "textFont" {
            match data.get(..4)? {
                b"OTTO" => "otf",
                b"ttcf" => "ttc",
                _ => "ttf",
            }
        } else {
            config[kind] = 2.into();
            match data.get(..4)? {
                b"\x89PNG" => "png",
                b"RIFF" => "webp",
                _ => "jpg",
            }
        };
        // Android keeps an existing file of the same name when importing another preset.
        let file = format!("{field}-{:x}.{ext}", Sha256::digest(&data));
        zip.start_file(&file, options).ok()?;
        zip.write_all(&data).ok()?;
        config[field] = file.into();
    }
    let json = serde_json::to_vec(&config).ok()?;
    if json.len() > remaining || json.len() > 256 << 10 {
        return None;
    }
    zip.start_file("readConfig.json", options).ok()?;
    zip.write_all(&json).ok()?;
    Some(STANDARD.encode(zip.finish().ok()?.into_inner()))
}

#[test]
fn exported_layout_round_trips_without_local_paths() {
    use base64::{Engine, engine::general_purpose::STANDARD};
    let mut config = serde_json::json!({
        "name": "夜读", "bgType": 0, "bgStr": "#123456", "textFont": "/local/private.ttf",
        "bgTypeNight": 2, "bgStrNight": "/local/bg.png"
    });
    let assets = serde_json::json!({
        "bgStrNight": STANDARD.encode(b"\x89PNGabc"), "textFont": STANDARD.encode(b"OTTOabc")
    });
    let pack = |c: &Value, a: &Value| export_reader_package(&serde_json::to_vec(&[c, a]).unwrap());
    let read = reader_package(&pack(&config, &assets).unwrap()).unwrap();
    assert_eq!(read["assets"], assets);
    assert_eq!(read["config"]["bgStr"], "#123456");
    assert!(!read.to_string().contains("/local/"));
    assert!(pack(&config, &Value::Null).is_none());
    config["bgTypeNight"] = 0.into();
    config["bgStrNight"] = "#000000".into();
    let plain = reader_package(&pack(&config, &Value::Null).unwrap()).unwrap();
    assert_eq!(plain["config"]["textFont"], "");
}

// Never unpack a shared layout to disk. Only return explicitly referenced assets.
pub(super) fn reader_package(encoded: &str) -> Option<Value> {
    use base64::{Engine, engine::general_purpose::STANDARD};
    use std::io::{Cursor, Read};
    if encoded.len() > 48 << 20 {
        return None;
    }
    let mut archive = zip::ZipArchive::new(Cursor::new(STANDARD.decode(encoded).ok()?)).ok()?;
    if archive.len() > 64 {
        return None;
    }
    let mut remaining = 32 << 20;
    let mut read = |name: &str, limit: u64| {
        let file = archive.by_name(name).ok()?;
        let size = file.size();
        if !file.is_file() || size == 0 || size > limit || size > remaining {
            return None;
        }
        let mut data = Vec::new();
        file.take(size + 1).read_to_end(&mut data).ok()?;
        remaining -= size;
        (data.len() as u64 == size).then_some(data)
    };
    let config: Value = serde_json::from_slice(&read("readConfig.json", 256 << 10)?).ok()?;
    let name = config.get("name")?.as_str()?.trim();
    if name.is_empty() || name.len() > 256 {
        return None;
    }
    let mut assets = Map::new();
    for (field, kind) in [
        ("textFont", ""),
        ("bgStr", "bgType"),
        ("bgStrNight", "bgTypeNight"),
    ] {
        if !kind.is_empty() && config[kind] != 2 {
            continue;
        }
        let Some(path) = config[field].as_str().filter(|s| !s.is_empty()) else {
            continue;
        };
        let leaf = path.rsplit('/').next()?;
        if leaf.is_empty() || path.contains(['\\', '\0']) || path.split('/').any(|s| s == "..") {
            return None;
        }
        assets.insert(field.into(), STANDARD.encode(read(leaf, 32 << 20)?).into());
    }
    Some(serde_json::json!({"config":config,"assets":assets}))
}

#[test]
fn reader_package_only_reads_named_bounded_entries() {
    use base64::{Engine, engine::general_purpose::STANDARD};
    use std::io::{Cursor, Write};
    let archive = |path| {
        let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
        let options = zip::write::SimpleFileOptions::default();
        zip.start_file("readConfig.json", options).unwrap();
        let config = serde_json::json!({"name":"夜","bgType":2,"bgStr":path});
        zip.write_all(config.to_string().as_bytes()).unwrap();
        zip.start_file("paper.png", options).unwrap();
        zip.write_all(b"abc").unwrap();
        STANDARD.encode(zip.finish().unwrap().into_inner())
    };
    assert_eq!(
        reader_package(&archive("/old/paper.png")).unwrap()["assets"]["bgStr"],
        "YWJj"
    );
    assert!(reader_package(&archive("../paper.png")).is_none());
    assert!(reader_package(&archive("missing.png")).is_none());
}
