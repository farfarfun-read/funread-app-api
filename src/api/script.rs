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
    page: usize,
}

const HELPERS: &str = r#"
if (globalThis.source && typeof source === 'object') {
    source.getVariable = () => source.variable ?? '';
}
if (globalThis.book && typeof book === 'object') {
    let values;
    try { values = JSON.parse(book.variable); } catch (_) {}
    book.getVariable = key => values && Object.hasOwn(values, key) && typeof values[key] === 'string'
        ? values[key] : '';
}
let ruleRoot;
function ruleList(rule, root) {
    if (root == null) root=ruleRoot ?? result;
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
const savedValues = Object.assign(Object.create(null), globalThis.ruleValues);
const ruleChanges = Object.create(null);
globalThis.java = Object.freeze({
    get(key) {
        if (key === 'bookName' && book) return book.name ?? '';
        if (key === 'title' && chapter) return chapter.title ?? '';
        return ruleChanges[key] ?? savedValues[key] ?? '';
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
    setContent(content) { ruleRoot=content; },
    getStringList(rule, root) { return ruleList(rule, root); },
    getString(rule, root) { return ruleList(rule, root).join('\n'); }
});
"#;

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

fn run(input: &[u8], pending: Arc<Mutex<Option<String>>>) -> Option<String> {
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
            let replies = std::mem::take(&mut request.replies);
            let cached = Function::new(ctx.clone(), move |address: String| -> Option<String> {
                if let Some(value) = replies.get(&address) {
                    return Some(value.clone());
                }
                if !address.is_empty() && address.len() <= 4096 {
                    pending.lock().ok()?.get_or_insert(address);
                }
                None
            })
            .ok()?;
            ctx.globals().set("cachedGet", cached).ok()?;
            install(&ctx, &request).ok()?;
            if request.url {
                return resolve(&ctx, &request);
            }
            let result: Value = ctx.eval(request.script.as_str()).ok()?;
            let output = match ctx.json_stringify(result).ok()? {
                None => "null".to_owned(),
                Some(json) => json.to_string().ok()?,
            };
            let changes: Value = ctx.eval("ruleChanges").ok()?;
            let json = ctx.json_stringify(changes).ok()??.to_string().ok()?;
            if json == "{}" {
                return Some(output);
            }
            if json.len() > 65536 {
                return None;
            }
            let values: HashMap<String, String> = serde_json::from_str(&json).ok()?;
            (values.len() <= 128).then(|| format!(r#""variables",{output},{json}"#))
        })
        .filter(|s| s.len() <= 8 << 20)
}

pub(super) fn execute(input: &[u8]) -> String {
    let pending = Arc::new(Mutex::new(None));
    let result = run(input, pending.clone());
    if let Ok(request) = pending.lock()
        && let Some(url) = request.as_deref()
    {
        return serde_json::json!(["ajax", url]).to_string();
    }
    match result {
        Some(data) => format!("[{data}]"),
        None => "[]".into(),
    }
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
    assert_eq!(evaluate("throw new Error('bad source')", false), "[]");
}
