use super::rules;
use funread_app_core::encoding::{self, Encoding};
use rquickjs::{Context, Ctx, Function, Runtime, Value};
use serde::Deserialize;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Deserialize)]
struct Request<'a> {
    script: String,
    library: String,
    #[serde(borrow)]
    variables: &'a serde_json::value::RawValue,
    url: bool,
    #[serde(default)]
    replies: HashMap<String, String>,
    #[serde(default)]
    queries: HashMap<String, String>,
    #[serde(default)]
    debug: bool,
    page: usize,
}

const HELPERS: &str = r#"
if (globalThis.source && typeof source === 'object') {
    source.getVariable = () => source.variable ?? '';
    source.getKey = () => source.bookSourceUrl ?? source.sourceUrl ?? '';
    source.getTag = () => source.bookSourceName ?? source.sourceName ?? '';
}
const savedValues = Object.assign(Object.create(null), globalThis.ruleValues);
const ruleChanges = Object.create(null);
const bookChanges = Object.create(null);
let orderChanged;
function bindVariables(owner, changes, useRules) {
    let values;
    try { values = JSON.parse(owner.variable); } catch (_) {}
    owner.getVariable = key => {
        if (Object.hasOwn(changes,key)) return changes[key] ?? '';
        if (useRules && Object.hasOwn(savedValues,key)) return savedValues[key] ?? '';
        return values && Object.hasOwn(values,key) && typeof values[key] === 'string' ? values[key] : '';
    };
    owner.putVariable = (key, value) => {
        changes[String(key)] = value == null ? null : String(value);
        return true;
    };
}
if (globalThis.chapter && typeof chapter === 'object') bindVariables(chapter, ruleChanges, true);
if (globalThis.rssArticle && typeof rssArticle === 'object') bindVariables(rssArticle, ruleChanges, true);
if (globalThis.book && typeof book === 'object') {
    bindVariables(book, chapter ? bookChanges : ruleChanges, !chapter);
    book.getCustomVariable = () => book.getVariable('custom');
    book.putCustomVariable = value => book.putVariable('custom',value);
    let config = book.readConfig;
    if (typeof config === 'string') {
        try { config = JSON.parse(config); } catch (_) { config = null; }
    }
    book.getReverseToc = () => orderChanged ?? book.reverseToc ?? (config?.reverseToc === true);
    book.setReverseToc = value => { orderChanged = Boolean(value); };
}
let ruleRoot;
function localQuery(...args) {
    const reply = cachedQuery(JSON.stringify(args));
    if (reply == null) throw new Error('Waiting for local query');
    return JSON.parse(reply);
}
function elements(rule, root = ruleRoot ?? src ?? result) {
    const list = localQuery('elements', String(rule), root).map(row => {
        if (row == null || !Object.hasOwn(row,'outer')) return row;
        return Object.freeze({
            text:()=>row.text, ownText:()=>row.own, tagName:()=>row.tag,
            html:()=>row.html, outerHtml:()=>row.outer, toString:()=>row.outer, toJSON:()=>row.outer,
            attr:key=>Object.hasOwn(row.attrs,key) ? row.attrs[key] : '',
            hasAttr:key=>Object.hasOwn(row.attrs,key),
            select:path=>elements(path,row.outer)
        });
    });
    list.get=i=>list[i]; list.size=()=>list.length;
    list.first=()=>list[0] ?? null; list.last=()=>list.at(-1) ?? null;
    list.toArray=()=>Array.from(list);
    return list;
}
function ruleList(rule, root, isUrl) {
    if (root == null) root=ruleRoot ?? src ?? result;
    if (typeof root?.outerHtml === 'function') root=root.outerHtml();
    if (isUrl || (typeof root==='string' && !/^\s*[\[{]/.test(root))) {
        return localQuery('strings', String(rule), root, isUrl ? baseUrl : null);
    }
    if (typeof root === 'string') root=JSON.parse(root);
    let values=[root];
    const path=String(rule).replace(/^\$\.?/, '').replace(/\[(\d+|\*)\]/g, '.$1');
    for (const key of path.split('.').filter(Boolean)) {
        values=values.flatMap(obj => {
            if (obj == null) return [];
            if (key === '*' && typeof obj === 'object') return Object.values(obj);
            return Object.hasOwn(obj,key) ? [obj[key]] : [];
        });
    }
    return values.flat().filter(item => item != null).map(item =>
        typeof item === 'object' ? JSON.stringify(item) : String(item));
}
function digest(value, algorithm, key, base64) {
    const text = scriptDigest(String(value), String(algorithm), key, base64);
    if (text == null) throw new Error('Invalid digest algorithm, key or length');
    return text;
}
function convertChinese(text, traditional) {
    const value = scriptChinese(String(text), traditional);
    if (value == null) throw new Error('Chinese dictionary unavailable or input too long');
    return value;
}
function debugLine(value) {
    if (typeof scriptLog === 'function') scriptLog(String(value).slice(0, 1024));
}
globalThis.java = Object.freeze({
    getSource() { return source ?? null; },
    log(value) { debugLine(value); return value; },
    logType(value) {
        debugLine(value == null ? 'null' :
            ({string:'java.lang.String',boolean:'java.lang.Boolean',number:'java.lang.Double'})[typeof value]
            ?? Object.prototype.toString.call(value));
    },
    toast:debugLine, longToast:debugLine,
    s2t(text) { return convertChinese(text, true); },
    t2s(text) { return convertChinese(text, false); },
    md5Encode(value) { return digest(value, 'MD5', null, false); },
    md5Encode16(value) { return java.md5Encode(value).slice(8,24); },
    digestHex(value, algorithm) { return digest(value, algorithm, null, false); },
    digestBase64Str(value, algorithm) { return digest(value, algorithm, null, true); },
    HMacHex(value, algorithm, key) { return digest(value, algorithm, String(key), false); },
    HMacBase64(value, algorithm, key) { return digest(value, algorithm, String(key), true); },
    randomUUID() { return scriptUuid(); },
    get(key) {
        if (key === 'bookName' && book) return book.name ?? '';
        if (key === 'title' && chapter) return chapter.title ?? '';
        if (chapter || book || rssArticle) {
            return chapter?.getVariable(key) || book?.getVariable(key) || rssArticle?.getVariable(key) || '';
        }
        return Object.hasOwn(ruleChanges,key) ? ruleChanges[key] ?? '' : savedValues[key] ?? '';
    },
    put(key, value) {
        return ruleChanges[String(key)] = String(value);
    },
    ajax(address) {
        const reply=cachedGet(String(address));
        if(reply==null) throw new Error('Waiting for response');
        return reply;
    },
    connect(address, headers) {
        if (headers != null && headers !== '') throw new Error('Custom script headers unavailable');
        const key=String(address);
        const text=java.ajax(key);
        if (!replyMeta || !Object.hasOwn(replyMeta,key)) throw new Error('Missing reply metadata');
        const [url,code,message,type]=replyMeta[key];
        return Object.freeze({
            body:()=>text, url:()=>url, code:()=>code, message:()=>message,
            isSuccessful:()=>code>=200 && code<300,
            headers:()=>({get:name=>String(name).toLowerCase()==='content-type' ? type : null}),
            toString:()=>text
        });
    },
    ajaxAll(addresses) { return Array.from(addresses, address => java.connect(address)); },
    base64Encode(value, flags=2) { return encode64(String(value), flags|0); },
    base64Decode(value, flags=49) {
        if (typeof flags === 'string') return java.bytesToStr(java.base64DecodeToByteArray(value, 49), flags);
        const result=decode64(String(value), flags|0);
        if (result == null) throw new Error('Invalid Base64');
        return result;
    },
    encodeURI(value, charset='UTF-8') { return encodeForm(String(value),String(charset)); },
    htmlFormat(value) { return scriptHtml(String(value)); },
    toNumChapter(value) {
        if (value == null) return null;
        const match=/第(.+?)章/.exec(value);
        if (!match) return value;
        const n=match[1].replace(/\s/g,'').replace(/[０-９＋－]/g,c=>String.fromCharCode(c.charCodeAt(0)-65248));
        return '第'+chapterNumber(n)+'章';
    },
    timeFormat(time) {
        return java.timeFormatUTC(time, 'yyyy/MM/dd HH:mm', -new Date(Number(time)).getTimezoneOffset()*60000);
    },
    timeFormatUTC(time, format, offset) {
        const date=new Date(Number(time)+Number(offset));
        if (!Number.isFinite(date.getTime()) || String(format).length>256) return null;
        const values={y:date.getUTCFullYear(),M:date.getUTCMonth()+1,d:date.getUTCDate(),H:date.getUTCHours(),
                      m:date.getUTCMinutes(),s:date.getUTCSeconds(),S:date.getUTCMilliseconds()};
        return String(format).replace(/'([^']*)'|([yMdHmsS])\2*/g,(token,quoted,key)=>{
            if (quoted !== undefined) return quoted || "'";
            const n=token==='yy' ? values.y%100 : values[key];
            return String(n).padStart(token.length,'0');
        });
    },
    hexEncodeToString(value) { return encodeHex(String(value)); },
    strToBytes(value, charset='UTF-8') { return scriptBytes(String(value), String(charset), -1); },
    bytesToStr(bytes, charset='UTF-8') {
        if (bytes == null) return null;
        if (!Number.isSafeInteger(bytes.length) || bytes.length > 1048576) throw new Error('Invalid bytes');
        return scriptText(Array.from(bytes), String(charset));
    },
    base64DecodeToByteArray(value, flags=0) {
        if (value == null || !String(value).trim()) return null;
        return scriptBytes(String(value), '', flags & 63);
    },
    hexDecodeToByteArray(value) { return scriptBytes(String(value), '', -2); },
    hexDecodeToString(value) { return java.bytesToStr(java.hexDecodeToByteArray(value)); },
    setContent(content, base) {
        ruleRoot=content;
        if (base != null) globalThis.baseUrl=String(base);
        return java;
    },
    getElements(rule) { return elements(rule); },
    getElement(rule) { return elements(rule).first(); },
    getStringList(rule, root, isUrl=false) { return ruleList(rule, root, isUrl); },
    getString(rule, root, isUrl=false) { return ruleList(rule, root, isUrl).join('\n'); },
    toURL(url, base=null) {
        const parsed=localQuery('url', String(url), base);
        if (parsed.searchParams != null) {
            const params=parsed.searchParams;
            Object.defineProperty(params,'get',{value:key=>Object.hasOwn(params,key) ? params[key] : null});
        }
        return parsed;
    }
});
"#;

fn script_digest(
    value: String,
    algorithm: String,
    key: Option<String>,
    base64: bool,
) -> Option<String> {
    use base64::{Engine, engine::general_purpose::STANDARD};
    use pbkdf2::hmac::{Hmac, Mac};
    use sha2::Digest;
    if value.len() > 4 << 20
        || algorithm.len() > 32
        || key.as_ref().is_some_and(|k| k.len() > 65536)
    {
        return None;
    }
    let algorithm = algorithm.to_ascii_uppercase().replace('-', "");
    let name = if key.is_some() {
        algorithm.strip_prefix("HMAC")?
    } else {
        &algorithm
    };
    macro_rules! digest {
        ($hash:ty) => {
            if let Some(key) = key {
                let mut mac = Hmac::<$hash>::new_from_slice(key.as_bytes()).ok()?;
                mac.update(value.as_bytes());
                mac.finalize().into_bytes().to_vec()
            } else {
                <$hash>::digest(value.as_bytes()).to_vec()
            }
        };
    }
    let bytes = match name {
        "MD5" => digest!(md5::Md5),
        "SHA" | "SHA1" => digest!(sha1::Sha1),
        "SHA224" => digest!(sha2::Sha224),
        "SHA256" => digest!(sha2::Sha256),
        "SHA384" => digest!(sha2::Sha384),
        "SHA512" => digest!(sha2::Sha512),
        _ => return None,
    };
    if base64 {
        Some(STANDARD.encode(bytes))
    } else {
        String::from_utf8(encoding::encode(&bytes, Encoding::Hex)).ok()
    }
}

fn script_uuid() -> Option<String> {
    use aes_gcm::aead::{OsRng, rand_core::RngCore};
    let mut bytes = [0_u8; 16];
    OsRng.try_fill_bytes(&mut bytes).ok()?;
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let mut id = String::from_utf8(encoding::encode(&bytes, Encoding::Hex)).ok()?;
    for pos in [20, 16, 12, 8] {
        id.insert(pos, '-');
    }
    Some(id)
}

fn script_bytes(value: String, charset: String, mode: i32) -> Option<Vec<i32>> {
    if value.len() > 4 << 20 {
        return None;
    }
    let bytes = match mode {
        -1 => {
            let encoding = encoding_rs::Encoding::for_label(charset.as_bytes())?;
            let (bytes, _, errors) = encoding.encode(&value);
            if errors {
                return None;
            }
            bytes.into_owned()
        }
        -2 => encoding::decode(&value.encode_utf16().collect::<Vec<_>>(), |unit| {
            (0xff10..=0xff19)
                .contains(&unit)
                .then(|| i32::from(unit - 0xff10))
        })
        .ok()?,
        _ => encoding::base64_decode(value.into_bytes(), mode)?,
    };
    (bytes.len() <= 1 << 20).then(|| bytes.into_iter().map(|b| i32::from(b as i8)).collect())
}

fn script_text(bytes: rquickjs::Array<'_>, charset: String) -> Option<String> {
    if bytes.len() > 1 << 20 {
        return None;
    }
    let data = bytes
        .iter::<i32>()
        .map(|byte| {
            let b = byte.ok()?;
            (-128..=255).contains(&b).then_some(b as u8)
        })
        .collect::<Option<Vec<_>>>()?;
    let encoding = encoding_rs::Encoding::for_label(charset.as_bytes())?;
    Some(encoding.decode_without_bom_handling(&data).0.into_owned())
}

fn install(ctx: &Ctx<'_>, request: &Request<'_>) -> rquickjs::Result<()> {
    let globals = ctx.globals();
    let variables = ctx
        .json_parse(request.variables.get())?
        .into_object()
        .ok_or(rquickjs::Error::Exception)?;
    for name in [
        "ruleValues",
        "replyMeta",
        "result",
        "baseUrl",
        "key",
        "page",
        "book",
        "source",
        "chapter",
        "title",
        "src",
        "nextChapterUrl",
        "speakText",
        "speakSpeed",
        "rssArticle",
    ] {
        globals.set(name, variables.get::<_, Value>(name)?)?;
    }
    globals.set(
        "encode64",
        Function::new(ctx.clone(), |text: String, flags: i32| {
            String::from_utf8_lossy(&encoding::base64_encode(text.as_bytes(), flags)).into_owned()
        })?,
    )?;
    globals.set(
        "decode64",
        Function::new(ctx.clone(), |text: String, flags: i32| {
            encoding::base64_decode(text.into_bytes(), flags)
                .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
        })?,
    )?;
    globals.set(
        "encodeForm",
        Function::new(ctx.clone(), |s: String, charset: String| {
            let Some(enc) = encoding_rs::Encoding::for_label(charset.as_bytes()) else {
                return String::new();
            };
            let (data, _, errors) = enc.encode(&s);
            if errors {
                return String::new();
            }
            String::from_utf8_lossy(&encoding::encode(&data, Encoding::Form)).into_owned()
        })?,
    )?;
    globals.set(
        "encodeHex",
        Function::new(ctx.clone(), |s: String| {
            String::from_utf8_lossy(&encoding::encode(s.as_bytes(), Encoding::Hex)).into_owned()
        })?,
    )?;
    globals.set(
        "chapterNumber",
        Function::new(ctx.clone(), |value: String| {
            value
                .parse::<i32>()
                .ok()
                .or_else(|| {
                    super::chapters::chinese_number(&value.encode_utf16().collect::<Vec<_>>())
                })
                .unwrap_or(-1)
        })?,
    )?;
    globals.set(
        "scriptHtml",
        Function::new(ctx.clone(), |value: String| {
            if value.len() > 4 << 20 {
                return None;
            }
            static DECIMAL: std::sync::LazyLock<regex::Regex> =
                std::sync::LazyLock::new(|| regex::Regex::new(r"\p{Nd}").unwrap());
            funread_app_core::html::format_html(
                &value.encode_utf16().collect::<Vec<_>>(),
                true,
                true,
                |c| Some(DECIMAL.is_match(c.encode_utf8(&mut [0; 4]))),
            )
            .map(|text| String::from_utf16_lossy(&text))
        })?,
    )?;
    globals.set("scriptBytes", Function::new(ctx.clone(), script_bytes)?)?;
    globals.set("scriptText", Function::new(ctx.clone(), script_text)?)?;
    globals.set("scriptDigest", Function::new(ctx.clone(), script_digest)?)?;
    globals.set("scriptUuid", Function::new(ctx.clone(), script_uuid)?)?;
    ctx.eval::<(), _>(HELPERS)?;
    if !request.library.trim().is_empty() {
        ctx.eval::<(), _>(request.library.as_str())?;
    }
    Ok(())
}

fn resolve(ctx: &Ctx<'_>, request: &Request<'_>) -> Option<String> {
    // AnalyzeUrl uses the rule's charset for query parameters and form fields.
    static OPTIONS: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r",\s*\{").unwrap());
    let charset = OPTIONS
        .find(&request.script)
        .and_then(|m| {
            let options = &request.script[m.end() - 1..];
            serde_json::from_str::<serde_json::Value>(options).ok()
        })
        .and_then(|options| {
            let name = options["charset"].as_str()?;
            encoding_rs::Encoding::for_label(name.as_bytes())
        })
        .unwrap_or(encoding_rs::UTF_8);
    let evaluate = |code: &[u16], result: Option<&[u16]>| {
        let script = String::from_utf16(code).ok()?;
        ctx.globals()
            .set("result", result.map(String::from_utf16).transpose().ok()?)
            .ok()?;
        if script.trim() == "key" {
            let key: String = ctx.globals().get("key").ok()?;
            let (bytes, _, errors) = charset.encode(&key);
            if errors {
                return None;
            }
            let encoded = encoding::encode(&bytes, Encoding::Form);
            return Some(encoded.into_iter().map(u16::from).collect());
        }
        let raw: Value = ctx.eval(script).ok()?;
        if raw.is_undefined() || raw.is_null() {
            return Some(Vec::new());
        }
        let text = raw.get::<rquickjs::Coerced<String>>().ok()?.0;
        (text.len() <= 65536).then(|| text.encode_utf16().collect())
    };
    if request.script.len() > 65536 || request.script.matches("@result").count() > 4 {
        return None;
    }
    let units: Vec<_> = request.script.encode_utf16().collect();
    let url = rules::evaluate_url(&units, true, |script, previous| {
        evaluate(script, Some(previous))
    })?;
    if url.len() > 65536 {
        return None;
    }
    let mut replacements = 0;
    let expanded = rules::inner_rules(&url, false, |script| {
        let value = evaluate(script, None)?;
        replacements += value.len();
        (replacements <= 65536).then_some(value)
    })?;
    if expanded.len() > 65536 {
        return None;
    }
    let value = rules::page_url(&expanded, request.page.max(1), true)?;
    serde_json::to_string(&String::from_utf16(&value).ok()?).ok()
}

type Pending = Arc<Mutex<Option<(&'static str, String)>>>;

fn run(input: &[u8], pending: Pending, logs: &Arc<Mutex<Vec<String>>>) -> Option<String> {
    if input.len() > 24 << 20 {
        return None;
    }
    let mut request: Request = serde_json::from_slice(input).ok()?;
    if request.script.len() > 1 << 20 || request.library.len() > 2 << 20 {
        return None;
    }
    let runtime = Runtime::new().ok()?;
    runtime.set_memory_limit(32 << 20);
    runtime.set_max_stack_size(256 << 10);
    let start = Instant::now();
    runtime.set_interrupt_handler(Some(Box::new(move || {
        start.elapsed() >= Duration::from_millis(500)
    })));
    // No module loader, filesystem, sockets, JNI references or store handles enter the VM.
    let context = Context::full(&runtime).ok()?;
    context
        .with(|ctx| {
            if request.debug {
                let logs = logs.clone();
                let log = Function::new(ctx.clone(), move |line: String| {
                    if let Ok(mut lines) = logs.lock()
                        && lines.len() < 64
                    {
                        lines.push(line.chars().take(512).collect());
                    }
                })
                .ok()?;
                ctx.globals().set("scriptLog", log).ok()?;
            }
            let waiting = pending.clone();
            let chinese = Function::new(ctx.clone(), move |text: String, traditional: bool| {
                if text.len() > 1 << 20 {
                    return None;
                }
                let Some(dict) = super::chinese::dictionary(traditional) else {
                    let name = if traditional { "s2t" } else { "t2s" };
                    waiting
                        .lock()
                        .ok()?
                        .get_or_insert(("dictionary", name.into()));
                    return None;
                };
                let units = dict.convert(&text.encode_utf16().collect::<Vec<_>>(), &mut Vec::new());
                String::from_utf16(&units).ok()
            })
            .ok()?;
            ctx.globals().set("scriptChinese", chinese).ok()?;
            for (name, kind, limit, replies) in [
                (
                    "cachedGet",
                    "ajax",
                    4096,
                    std::mem::take(&mut request.replies),
                ),
                (
                    "cachedQuery",
                    "query",
                    4 << 20,
                    std::mem::take(&mut request.queries),
                ),
            ] {
                let pending = pending.clone();
                let cached = Function::new(ctx.clone(), move |key: String| -> Option<String> {
                    if let Some(value) = replies.get(&key) {
                        return Some(value.clone());
                    }
                    if !key.is_empty() && key.len() <= limit {
                        pending.lock().ok()?.get_or_insert((kind, key));
                    }
                    None
                })
                .ok()?;
                ctx.globals().set(name, cached).ok()?;
            }
            install(&ctx, &request).ok()?;
            if request.url {
                return resolve(&ctx, &request);
            }
            let result: Value = ctx.eval(request.script.as_str()).ok()?;
            let output = match ctx.json_stringify(result).ok()? {
                None => "null".to_owned(),
                Some(json) => json.to_string().ok()?,
            };
            let changes = |name: &str| {
                let values: Value = ctx.eval(name).ok()?;
                let json = ctx.json_stringify(values).ok()??.to_string().ok()?;
                if json.len() > 65536 {
                    return None;
                }
                let entries: HashMap<String, Option<String>> = serde_json::from_str(&json).ok()?;
                (entries.len() <= 128).then_some(json)
            };
            let rule = changes("ruleChanges")?;
            let book = changes("bookChanges")?;
            if let Some(reversed) = ctx.eval::<Option<bool>, _>("orderChanged").ok()? {
                return Some(format!(r#""variables",{output},{rule},{book},{reversed}"#));
            }
            if book != "{}" {
                Some(format!(r#""variables",{output},{rule},{book}"#))
            } else if rule != "{}" {
                Some(format!(r#""variables",{output},{rule}"#))
            } else {
                Some(output)
            }
        })
        .filter(|s| s.len() <= 8 << 20)
}

pub(super) fn execute(input: &[u8]) -> String {
    let pending = Arc::new(Mutex::new(None));
    let logs = Arc::new(Mutex::new(Vec::new()));
    let result = run(input, pending.clone(), &logs);
    if let Ok(request) = pending.lock()
        && let Some(query) = request.as_ref()
    {
        return serde_json::to_string(query).unwrap();
    }
    let output = match result {
        Some(data) => format!("[{data}]"),
        None => "[]".into(),
    };
    if let Ok(lines) = logs.lock()
        && !lines.is_empty()
    {
        return format!(
            r#"["log",{},{output}]"#,
            serde_json::to_string(&*lines).unwrap()
        );
    }
    output
}

pub(super) fn parts(bytes: &[u8]) -> Option<String> {
    let text: String = serde_json::from_slice(bytes).ok()?;
    let units: Vec<_> = text.encode_utf16().collect();
    serde_json::to_string(&rules::script_parts(&units, true, false, false)).ok()
}

#[test]
fn book_and_source_variables_are_independent() {
    let input = serde_json::json!({
        "variables":{"source":{"variable":"源"},"book":{"variable":r#"{"custom":"本书"}"#}},
        "script":"[source.getVariable(),book.getVariable('custom'),book.getVariable('missing'),book.getVariable('toString')]",
        "library":"","url":false,"page":1
    });
    assert_eq!(
        execute(&serde_json::to_vec(&input).unwrap()),
        r#"[["源","本书","",""]]"#
    );
}

#[test]
fn chapter_changes_do_not_override_book_variables_or_erase_fallbacks() {
    let input = serde_json::json!({
        "variables":{
            "book":{"name":"书","variable":r#"{"x":"书籍","custom":"自定义"}"#},
            "chapter":{"title":"题","variable":r#"{"x":"初始","z":"分章"}"#},
            "ruleValues":{"x":"章节","custom":""}
        },
        "script":r#"const first = [chapter.getVariable('x'),java.get('x'),java.get('custom'),java.get('z')];
            chapter.putVariable('x',null);
            book.putVariable('y','书内');
            java.put('y','章内');
            [first, java.get('x'), chapter.getVariable('x'), book.getVariable('y'), java.get('y'),
              java.get('bookName'), java.get('title'), java.get('constructor')]"#,
        "library":"","url":false,"page":1
    });
    let result = execute(&serde_json::to_vec(&input).unwrap());
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&result).unwrap(),
        serde_json::json!(["variables", [["章节","章节","自定义","分章"],"书籍","","书内","章内","书","题",""],
            {"x": null,"y":"章内"}, {"y":"书内"}])
    );
}

#[test]
fn source_vm_is_isolated_and_only_receives_explicit_values() {
    let evaluate = |code: &str, url: bool| {
        let input = serde_json::json!({
            "variables":{"key":"雪 A","page":2,"result":"正文","source":{"bookSourceName":"源"}},
            "script":code,"library":"function decorate(s){return s+'!'}","url":url,"page":2
        });
        execute(&serde_json::to_vec(&input).unwrap())
    };
    assert_eq!(
        evaluate(
            "decorate(java.base64Decode(java.base64Encode(result)))",
            false
        ),
        r#"["正文!"]"#
    );
    assert_eq!(
        evaluate(
            "globalThis.extra=7; [typeof std,typeof process,typeof require]",
            false
        ),
        r#"[["undefined","undefined","undefined"]]"#
    );
    assert_eq!(
        evaluate("java.ajax('/chapter')", false),
        r#"["ajax","/chapter"]"#
    );
    assert_eq!(
        evaluate(
            "java.setContent({a:[{x:'雪'},{x:2}]}); [java.getStringList('$.a[*].x'),java.getString('a[1].x')]",
            false
        ),
        r#"[[["雪","2"],"2"]]"#
    );
    assert_eq!(
        evaluate(
            "[java.strToBytes('雪'),java.bytesToStr(java.strToBytes('雪','GBK'),'GBK'), java.hexDecodeToString('e9 9b aa'),java.base64DecodeToByteArray('/w==')]",
            false
        ),
        r#"[[[-23,-101,-86],"雪","雪",[-1]]]"#
    );
    assert_eq!(
        evaluate(
            "[java.hexDecodeToByteArray('fg'),java.bytesToStr([300]),scriptText(new Array(2000000),'utf8')]",
            false
        ),
        "[[null,null,null]]"
    );
    assert_eq!(
        evaluate(
            "[java.toNumChapter('前 第十二章 标题'),java.toNumChapter('第 ３ 章'),java.encodeURI('中 文','GBK'),java.htmlFormat('a<hr>b'),java.timeFormatUTC(0,'yyyy-MM-dd HH:mm:ss.SSS',28800000)]",
            false
        ),
        r#"[["第12章","第3章","%D6%D0+%CE%C4","a\n　　b","1970-01-01 08:00:00.000"]]"#
    );
    let connected = serde_json::json!({
        "variables":{"replyMeta":{"/chapter":["https://example.invalid/chapter",200,"OK","text/plain"]}},
        "page":1,"library":"","url":false,
        "script":"const r=java.ajaxAll(['/chapter'])[0]; [r.body(),r.code(),r.isSuccessful(),r.headers().get('Cookie')]",
        "replies":{"/chapter":"一"}
    });
    assert_eq!(
        execute(&serde_json::to_vec(&connected).unwrap()),
        r#"[["一",200,true,null]]"#
    );
    let request = serde_json::json!({"variables":{},"page":1,"library":"","url":false,
        "script":"java.ajax('/chapter')","replies":{"/chapter":"一"}});
    assert_eq!(execute(&serde_json::to_vec(&request).unwrap()), r#"["一"]"#);
    assert_eq!(
        evaluate("java.put('x','雪'); java.get('x')", false),
        r#"["variables","雪",{"x":"雪"}]"#
    );
    assert_eq!(evaluate("java.get('x')", false), r#"[""]"#);
    assert_eq!(evaluate("java.get('constructor')", false), r#"[""]"#);
    assert_eq!(evaluate("typeof extra", false), r#"["undefined"]"#);
    assert_eq!(
        evaluate(
            "https://example.org/{{key}}/<first,next>?p={{page+1}}",
            true
        ),
        r#"["https://example.org/%E9%9B%AA+A/next?p=3"]"#
    );
    for charset in ["gbk", "gb2312", "GB18030"] {
        let template =
            r#"/s?q={{key}}, {"charset":"CHARSET","body":"q={{key}}"}"#.replace("CHARSET", charset);
        let expected = template.replace("{{key}}", "%D1%A9+A");
        let output = evaluate(&template, true);
        let urls: Vec<String> = serde_json::from_str(&output).unwrap();
        assert_eq!(urls, [expected]);
    }
    assert_eq!(
        evaluate(
            "[java.getSource().getTag(),java.md5Encode('雪'),java.md5Encode16('雪'),java.digestBase64Str('雪','SHA-1'),java.HMacBase64('雪','HmacSHA256','key')]",
            false
        ),
        r#"[["源","c4fccd8dd11f976ecc6c1e574569794a","d11f976ecc6c1e57","fXQqf582AAR94bQv0CgEylkxRVI=","ubwPYCvSOObLU311LyJMdQiiA8tUry8u3hm5gLxmgQM="]]"#
    );
    assert_eq!(evaluate("java.digestHex('x','invalid')", false), "[]");
    assert_eq!(evaluate("java.HMacHex('x','SHA256','key')", false), "[]");
    assert_eq!(
        evaluate(
            "const id=java.randomUUID(); /^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/.test(id) && id!==java.randomUUID()",
            false
        ),
        "[true]"
    );
    assert_eq!(evaluate("throw new Error('bad source')", false), "[]");
}
