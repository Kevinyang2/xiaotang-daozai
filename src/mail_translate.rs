//! 邮件一键翻译：
//! - 默认免密钥模式：优先 Google Chrome 扩展多段接口（逐段独立识别语种，天然支持中英混排，遵循系统代理），
//!   失败依次回退 Google gtx 与逐段 MyMemory。
//! - 可选自定义模式：在「设置 → 邮箱」配置 OpenAI 兼容大模型接口（如 DeepSeek / OpenAI）。
//! - 翻译结果仅缓存在内存中，不落盘；API Key 仅保存在 Windows 凭据管理器中。

use crate::mail_format::{Kind, Line};
use std::collections::{HashMap, HashSet};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::time::Duration;

const SERVICE: &str = "daozai.mail-translate";
const KEY_ACCOUNT: &str = "api-key";
const USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/128.0.0.0 Safari/537.36";
const MAX_TRANSLATE_CHARS: usize = 12_000;
const DICT_BATCH_MAX_ITEMS: usize = 20;
const DICT_BATCH_MAX_CHARS: usize = 2_200;
const GOOGLE_CHUNK_CHARS: usize = 2_200;
const MYMEMORY_SEGMENT_CHARS: usize = 420;
const LLM_CHUNK_CHARS: usize = 6_000;

pub type MailKey = (String, u32);

pub fn key(account: &str, uid: u32) -> MailKey {
    (account.to_ascii_lowercase(), uid)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Translated {
    pub subject: String,
    pub body: Vec<Line>,
    pub engine: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Status {
    Loading,
    Ready(Translated),
    Error(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Request {
    pub key: MailKey,
    pub subject: String,
    pub lines: Vec<Line>,
    pub target_lang: String,
    pub api_url: String,
    pub api_model: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Completed {
    pub key: MailKey,
    pub result: Result<Translated, String>,
}

#[derive(Default)]
pub(crate) struct State {
    pub entries: HashMap<MailKey, Status>,
    pub active: HashSet<MailKey>,
    pub api_key_draft: String,
    pub api_key_show: bool,
    pub api_key_saved: Option<bool>,
    pub api_note: String,
}

impl State {
    pub fn clear(&mut self) {
        self.entries.clear();
        self.active.clear();
    }

    pub fn remove(&mut self, k: &MailKey) {
        self.entries.remove(k);
        self.active.remove(k);
    }

    pub fn is_loading(&self, k: &MailKey) -> bool {
        matches!(self.entries.get(k), Some(Status::Loading))
    }

    pub fn active_translation(&self, k: &MailKey) -> Option<&Translated> {
        if !self.active.contains(k) {
            return None;
        }
        match self.entries.get(k) {
            Some(Status::Ready(tr)) => Some(tr),
            _ => None,
        }
    }

    pub fn error_of(&self, k: &MailKey) -> Option<&str> {
        match self.entries.get(k) {
            Some(Status::Error(err)) => Some(err.as_str()),
            _ => None,
        }
    }

    pub fn has_api_key(&mut self) -> bool {
        if let Some(saved) = self.api_key_saved {
            return saved;
        }
        let saved = secrets::load().ok().is_some_and(|s| !s.trim().is_empty());
        self.api_key_saved = Some(saved);
        saved
    }

    pub fn refresh_api_key_state(&mut self) {
        self.api_key_saved = None;
    }
}

#[cfg(windows)]
pub mod secrets {
    pub fn save(api_key: &str) -> Result<(), String> {
        let entry = keyring::Entry::new(super::SERVICE, super::KEY_ACCOUNT)
            .map_err(|e| crate::tr!("凭据管理器不可用：{e}", "Credential Manager unavailable: {e}";))?;
        entry
            .set_password(api_key)
            .map_err(|e| crate::tr!("保存翻译密钥失败：{e}", "Could not save translation API key: {e}";))
    }

    pub fn load() -> Result<String, String> {
        let entry = keyring::Entry::new(super::SERVICE, super::KEY_ACCOUNT)
            .map_err(|e| crate::tr!("凭据管理器不可用：{e}", "Credential Manager unavailable: {e}";))?;
        entry
            .get_password()
            .map_err(|_| crate::tr!("未保存翻译密钥", "No translation API key saved").to_string())
    }

    pub fn delete() {
        if let Ok(entry) = keyring::Entry::new(super::SERVICE, super::KEY_ACCOUNT) {
            let _ = entry.delete_credential();
        }
    }
}

#[cfg(not(windows))]
pub mod secrets {
    pub fn save(_api_key: &str) -> Result<(), String> {
        Err(crate::tr!("仅 Windows 支持凭据管理器", "Credential Manager is available on Windows only").into())
    }

    pub fn load() -> Result<String, String> {
        Err(crate::tr!("仅 Windows 支持凭据管理器", "Credential Manager is available on Windows only").into())
    }

    pub fn delete() {}
}

pub fn start() -> (Sender<Request>, Receiver<Completed>) {
    let (req_tx, req_rx) = channel::<Request>();
    let (done_tx, done_rx) = channel::<Completed>();
    let _ = std::thread::Builder::new()
        .name("daozai-mail-translate".into())
        .spawn(move || {
            while let Ok(request) = req_rx.recv() {
                let tx = done_tx.clone();
                let _ = std::thread::Builder::new()
                    .name("daozai-mail-translate-job".into())
                    .spawn(move || {
                        let key = request.key.clone();
                        let result = translate(&request);
                        let _ = tx.send(Completed { key, result });
                    });
            }
        });
    (req_tx, done_rx)
}

fn http_agent() -> ureq::Agent {
    let mut builder = ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(25))
        .timeout_connect(Duration::from_secs(10))
        .redirects(2);
    let proxy = ["HTTPS_PROXY", "https_proxy", "ALL_PROXY", "all_proxy", "HTTP_PROXY", "http_proxy"]
        .iter()
        .find_map(|key| std::env::var(key).ok().filter(|s| !s.is_empty()))
        .or_else(crate::quota::system_proxy);
    if let Some(proxy) = proxy.and_then(|s| ureq::Proxy::new(s).ok()) {
        builder = builder.proxy(proxy);
    }
    builder.build()
}

fn normalize_lang(raw: &str) -> &'static str {
    match raw.trim() {
        "en" | "EN" | "en-US" => "en",
        "ja" | "JA" | "ja-JP" => "ja",
        _ => "zh-CN",
    }
}

fn lang_prompt_name(code: &str) -> &'static str {
    match normalize_lang(code) {
        "en" => "English",
        "ja" => "Japanese",
        _ => "Simplified Chinese",
    }
}

fn is_loopback_url(raw: &str) -> bool {
    let Ok(parsed) = url::Url::parse(raw) else {
        return false;
    };
    matches!(
        parsed.host_str(),
        Some("localhost") | Some("127.0.0.1") | Some("[::1]") | Some("::1")
    )
}

fn normalize_openai_url(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim().trim_end_matches('/');
    let parsed = url::Url::parse(trimmed)
        .map_err(|_| crate::tr!("自定义翻译 API 地址格式无效", "Invalid custom translation API URL").to_string())?;
    if !matches!(parsed.scheme(), "https" | "http") || parsed.host_str().is_none() {
        return Err(crate::tr!("自定义翻译 API 地址必须以 https:// 或 http:// 开头", "Custom API URL must start with https:// or http://").into());
    }
    let path = parsed.path().trim_end_matches('/');
    if path.ends_with("/chat/completions") {
        Ok(trimmed.to_string())
    } else if path.ends_with("/v1") {
        Ok(format!("{trimmed}/chat/completions"))
    } else if path.is_empty() || path == "/" {
        Ok(format!("{trimmed}/v1/chat/completions"))
    } else {
        Ok(format!("{trimmed}/chat/completions"))
    }
}

/// 纯链接、纯分隔符、纯数字/符号行不需要送去翻译，既提速又不污染语种判断。
fn is_non_translatable(text: &str) -> bool {
    let t = text.trim();
    if t.is_empty() {
        return true;
    }
    if !t.contains(char::is_whitespace)
        && (t.starts_with("http://")
            || t.starts_with("https://")
            || t.starts_with("www.")
            || t.starts_with("mailto:"))
    {
        return true;
    }
    // 超过 24 字符、无空格且含大量查询参数/编码字符（如折行后的长 URL 续行）。
    if !t.contains(char::is_whitespace) && t.len() >= 24 && (t.contains('=') || t.contains('&') || t.contains('%')) {
        return true;
    }
    // 不包含任何字母或中日韩文字（如 `========`、`---`、`123456`）。
    !t.chars().any(|c| c.is_alphabetic())
}

fn count_scripts(text: &str) -> (usize, usize, usize, usize) {
    let (mut cjk, mut kana, mut hangul, mut latin) = (0, 0, 0, 0);
    for ch in text.chars() {
        match ch as u32 {
            0x3040..=0x30FF => kana += 1,
            0xAC00..=0xD7AF => hangul += 1,
            0x4E00..=0x9FFF => cjk += 1,
            0x0041..=0x005A | 0x0061..=0x007A => latin += 1,
            _ => {}
        }
    }
    (cjk, kana, hangul, latin)
}

/// 判断该行是否已基本是目标语言（无需再发给翻译接口）。
fn already_target_language(text: &str, target_lang: &str) -> bool {
    let (cjk, kana, hangul, latin) = count_scripts(text);
    match target_lang {
        "zh-CN" => {
            if kana > 0 || hangul > 0 {
                return false;
            }
            if cjk == 0 {
                return false;
            }
            // 允许中文句子里夹带少量品牌名或邮箱（如 Meta / Facebook / gmail），不算外文段。
            let stripped_latin = count_non_email_latin_words(text);
            stripped_latin < 3
        }
        "en" => cjk == 0 && kana == 0 && hangul == 0 && latin > 0,
        "ja" => kana > 0 && latin < 8,
        _ => false,
    }
}

fn count_non_email_latin_words(text: &str) -> usize {
    text.split(|c: char| !c.is_ascii_alphanumeric() && c != '@' && c != '.' && c != '-' && c != '_')
        .filter(|tok| {
            !tok.is_empty()
                && !tok.contains('@')
                && !tok.contains('.')
                && tok.chars().filter(|c| c.is_ascii_alphabetic()).count() >= 2
        })
        .count()
}

/// 拆出真正需要翻译的段落：索引 0 可选为标题，其余对应正文中的非空外文行。
fn collect_segments(req: &Request, target_lang: &str) -> (Option<usize>, Vec<String>, Vec<Option<usize>>) {
    let mut segments = Vec::new();
    let mut total_chars = 0usize;

    let subject_clean = req.subject.replace(['\r', '\n'], " ");
    let subject_slot = if !is_non_translatable(&subject_clean) && !already_target_language(&subject_clean, target_lang) {
        total_chars += subject_clean.chars().count();
        segments.push(subject_clean);
        Some(0)
    } else {
        None
    };

    let mut mapping = Vec::with_capacity(req.lines.len());
    for line in &req.lines {
        if matches!(line.kind, Kind::Gap | Kind::Divider) {
            mapping.push(None);
            continue;
        }
        let cleaned = line.text.replace(['\r', '\n'], " ");
        if is_non_translatable(&cleaned) || already_target_language(&cleaned, target_lang) {
            mapping.push(None);
            continue;
        }
        let len = cleaned.chars().count();
        if total_chars + len > MAX_TRANSLATE_CHARS {
            mapping.push(None);
            continue;
        }
        let idx = segments.len();
        segments.push(cleaned);
        total_chars += len;
        mapping.push(Some(idx));
    }
    (subject_slot, segments, mapping)
}

fn rebuild_translated(
    req: &Request,
    subject_slot: Option<usize>,
    mapping: &[Option<usize>],
    translated: &[String],
    engine: &str,
) -> Translated {
    let subject = subject_slot
        .and_then(|idx| translated.get(idx))
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| req.subject.clone());

    let mut body = Vec::with_capacity(req.lines.len());
    for (line, slot) in req.lines.iter().zip(mapping.iter()) {
        match slot {
            None => body.push(line.clone()),
            Some(idx) => {
                let text = translated
                    .get(*idx)
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| line.text.clone());
                let rich = line.rich && text.contains("**");
                body.push(Line {
                    kind: line.kind,
                    text,
                    rich,
                });
            }
        }
    }
    Translated {
        subject,
        body,
        engine: engine.to_string(),
    }
}

/// 将若干段文本按字符数上限分批，每批用换行拼接翻译（供 gtx 与 LLM 接口使用）。
fn translate_batched<F>(segments: &[String], max_chunk: usize, mut call: F) -> Result<Vec<String>, String>
where
    F: FnMut(&str) -> Result<String, String>,
{
    let mut out = vec![String::new(); segments.len()];
    let mut i = 0;
    while i < segments.len() {
        if segments[i].trim().is_empty() {
            out[i] = segments[i].clone();
            i += 1;
            continue;
        }
        let start = i;
        let mut batch = String::new();
        let mut batch_chars = 0usize;
        while i < segments.len() {
            let seg = segments[i].trim();
            let seg_chars = seg.chars().count();
            if i > start && batch_chars + seg_chars + 1 > max_chunk {
                break;
            }
            if !batch.is_empty() {
                batch.push('\n');
                batch_chars += 1;
            }
            batch.push_str(seg);
            batch_chars += seg_chars;
            i += 1;
            if batch_chars >= max_chunk {
                break;
            }
        }
        let count = i - start;
        let result = call(&batch)?;
        let lines: Vec<&str> = result.lines().collect();
        if lines.len() == count {
            for (offset, line) in lines.into_iter().enumerate() {
                out[start + offset] = line.trim().to_string();
            }
        } else if count == 1 {
            out[start] = result.trim().to_string();
        } else {
            let non_empty: Vec<&str> = lines.into_iter().map(str::trim).filter(|s| !s.is_empty()).collect();
            if non_empty.len() == count {
                for (offset, line) in non_empty.into_iter().enumerate() {
                    out[start + offset] = line.to_string();
                }
            } else {
                for offset in 0..count {
                    if let Some(piece) = non_empty.get(offset) {
                        out[start + offset] = (*piece).to_string();
                    }
                }
                if non_empty.len() > count {
                    let rest = non_empty[count - 1..].join("\n");
                    out[start + count - 1] = rest;
                }
            }
        }
    }
    Ok(out)
}

fn translate(req: &Request) -> Result<Translated, String> {
    let lang = normalize_lang(&req.target_lang);
    let (subject_slot, segments, mapping) = collect_segments(req, lang);
    if segments.is_empty() {
        return Ok(Translated {
            subject: req.subject.clone(),
            body: req.lines.clone(),
            engine: crate::tr!("无需翻译", "Already in target language").into(),
        });
    }

    let agent = http_agent();

    if !req.api_url.trim().is_empty() {
        let endpoint = normalize_openai_url(&req.api_url)?;
        let api_key = secrets::load()
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        if api_key.is_none() && !is_loopback_url(&endpoint) {
            return Err(crate::tr!(
                "请先在「设置 → 邮箱」保存自定义翻译 API Key",
                "Save a custom translation API key in Settings → Mail first"
            )
            .into());
        }
        let model = if req.api_model.trim().is_empty() {
            "deepseek-chat"
        } else {
            req.api_model.trim()
        };
        let translated = translate_openai(&agent, &endpoint, api_key.as_deref(), model, lang, &segments)?;
        return Ok(rebuild_translated(req, subject_slot, &mapping, &translated, model));
    }

    // 默认免密钥模式：优先 Google dict-chrome-ex（多段独立识别、稳定免风控），其次 gtx，最后逐段 MyMemory。
    if let Ok(translated) = translate_google_dict(&agent, lang, &segments) {
        return Ok(rebuild_translated(req, subject_slot, &mapping, &translated, "Google"));
    }
    if let Ok(translated) = translate_google_gtx(&agent, lang, &segments) {
        return Ok(rebuild_translated(req, subject_slot, &mapping, &translated, "Google"));
    }
    match translate_mymemory(&agent, lang, &segments) {
        Ok(translated) => Ok(rebuild_translated(req, subject_slot, &mapping, &translated, "MyMemory")),
        Err(err) => Err(crate::tr!(
            "翻译失败（{err}），可检查网络/代理或在邮箱设置中配置自定义翻译 API",
            "Translation failed ({err}). Check network/proxy or configure a custom API in Mail settings.";
        )),
    }
}

/// 解析 Google `translate_a/t?client=dict-chrome-ex` 响应：
/// - `sl=auto` 时为 `[["译文1","en"], ["译文2","zh-CN"]]`
/// - 指定 `sl=en` 时为 `["译文1", "译文2"]`
fn parse_google_dict_response(body: &str, expected: usize) -> Result<Vec<(String, Option<String>)>, String> {
    let value: serde_json::Value = serde_json::from_str(body)
        .map_err(|_| crate::tr!("翻译响应解析失败", "Could not parse translation response").to_string())?;
    let Some(items) = value.as_array() else {
        return Err(crate::tr!("翻译结果格式异常", "Unexpected translation response").into());
    };
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        if let Some(arr) = item.as_array() {
            let text = arr.first().and_then(|v| v.as_str()).unwrap_or("").to_string();
            let detected = arr.get(1).and_then(|v| v.as_str()).map(str::to_string);
            out.push((text, detected));
        } else if let Some(text) = item.as_str() {
            out.push((text.to_string(), None));
        }
    }
    if out.len() != expected || out.iter().all(|(t, _)| t.trim().is_empty()) {
        return Err(crate::tr!("翻译结果数量不匹配", "Translation segment count mismatch").into());
    }
    Ok(out)
}

fn call_google_dict(
    agent: &ureq::Agent,
    source_lang: &str,
    target_lang: &str,
    batch: &[&str],
) -> Result<Vec<(String, Option<String>)>, String> {
    let endpoint = format!(
        "https://translate.googleapis.com/translate_a/t?client=dict-chrome-ex&sl={source_lang}&tl={target_lang}"
    );
    let mut serializer = url::form_urlencoded::Serializer::new(String::new());
    for seg in batch {
        serializer.append_pair("q", seg);
    }
    let form_body = serializer.finish();
    let response = agent
        .post(&endpoint)
        .set("User-Agent", USER_AGENT)
        .set("Content-Type", "application/x-www-form-urlencoded; charset=UTF-8")
        .send_string(&form_body)
        .map_err(|e| match e {
            ureq::Error::Status(code, _) => format!("Google HTTP {code}"),
            ureq::Error::Transport(_) => crate::tr!("无法连接翻译服务", "Could not reach translation service").into(),
        })?;
    let text = response
        .into_string()
        .map_err(|_| crate::tr!("读取翻译响应失败", "Failed to read translation response").to_string())?;
    parse_google_dict_response(&text, batch.len())
}

fn translate_google_dict(agent: &ureq::Agent, target_lang: &str, segments: &[String]) -> Result<Vec<String>, String> {
    let mut out = vec![String::new(); segments.len()];
    let mut i = 0;
    while i < segments.len() {
        let start = i;
        let mut batch: Vec<&str> = Vec::new();
        let mut chars = 0usize;
        while i < segments.len() && batch.len() < DICT_BATCH_MAX_ITEMS {
            let seg = segments[i].trim();
            let seg_len = seg.chars().count();
            if !batch.is_empty() && chars + seg_len > DICT_BATCH_MAX_CHARS {
                break;
            }
            batch.push(seg);
            chars += seg_len;
            i += 1;
        }
        let parsed = call_google_dict(agent, "auto", target_lang, &batch)?;
        for (offset, (translated, detected)) in parsed.into_iter().enumerate() {
            let orig = batch[offset];
            // 如果单行本身中英混排，被 auto 判成了 zh-CN 而原样返回，尝试强制按 en 补译一次。
            let needs_en_retry = target_lang == "zh-CN"
                && detected.as_deref().is_some_and(|d| d.starts_with("zh"))
                && translated.trim() == orig
                && count_non_email_latin_words(orig) >= 3;
            if needs_en_retry {
                if let Ok(retried) = call_google_dict(agent, "en", target_lang, &[orig]) {
                    if let Some((text, _)) = retried.into_iter().next() {
                        if !text.trim().is_empty() {
                            out[start + offset] = text;
                            continue;
                        }
                    }
                }
            }
            out[start + offset] = translated;
        }
    }
    Ok(out)
}

fn parse_google_gtx_response(body: &str) -> Result<String, String> {
    let value: serde_json::Value = serde_json::from_str(body)
        .map_err(|_| crate::tr!("翻译响应解析失败", "Could not parse translation response").to_string())?;
    let Some(outer) = value.as_array().and_then(|a| a.first()).and_then(|v| v.as_array()) else {
        return Err(crate::tr!("翻译结果为空", "Empty translation result").into());
    };
    let mut out = String::new();
    for item in outer {
        if let Some(piece) = item.as_array().and_then(|a| a.first()).and_then(|v| v.as_str()) {
            out.push_str(piece);
        }
    }
    if out.trim().is_empty() {
        return Err(crate::tr!("翻译结果为空", "Empty translation result").into());
    }
    Ok(out)
}

fn translate_google_gtx(agent: &ureq::Agent, target_lang: &str, segments: &[String]) -> Result<Vec<String>, String> {
    let endpoint = format!(
        "https://translate.googleapis.com/translate_a/single?client=gtx&sl=auto&tl={target_lang}&dt=t"
    );
    translate_batched(segments, GOOGLE_CHUNK_CHARS, |chunk| {
        let form_body = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("q", chunk)
            .finish();
        let response = agent
            .post(&endpoint)
            .set("User-Agent", USER_AGENT)
            .set("Content-Type", "application/x-www-form-urlencoded; charset=UTF-8")
            .send_string(&form_body)
            .map_err(|e| match e {
                ureq::Error::Status(code, _) => format!("Google HTTP {code}"),
                ureq::Error::Transport(_) => crate::tr!("无法连接翻译服务", "Could not reach translation service").into(),
            })?;
        let text = response
            .into_string()
            .map_err(|_| crate::tr!("读取翻译响应失败", "Failed to read translation response").to_string())?;
        parse_google_gtx_response(&text)
    })
}

fn parse_mymemory_response(body: &str, original: &str) -> Result<String, String> {
    let value: serde_json::Value = serde_json::from_str(body)
        .map_err(|_| crate::tr!("备用翻译响应解析失败", "Could not parse fallback translation").to_string())?;
    let status = value.get("responseStatus").and_then(|v| v.as_u64()).unwrap_or(200);
    let translated = value
        .get("responseData")
        .and_then(|d| d.get("translatedText"))
        .and_then(|t| t.as_str())
        .unwrap_or("")
        .trim();
    if status != 200 {
        if translated.contains("TWO DISTINCT LANGUAGES") {
            return Ok(original.to_string());
        }
        return Err(format!("MyMemory HTTP {status}"));
    }
    if translated.is_empty() {
        return Err(crate::tr!("备用翻译结果为空", "Empty fallback translation").into());
    }
    Ok(translated.to_string())
}

fn guess_mymemory_source(text: &str, target_lang: &str) -> &'static str {
    let (cjk, kana, hangul, latin) = count_scripts(text);
    if kana > 0 {
        return "ja";
    }
    if hangul > 0 {
        return "ko";
    }
    if target_lang == "zh-CN" {
        if latin > 0 { "en" } else { "Autodetect" }
    } else if cjk > latin {
        "zh-CN"
    } else {
        "en"
    }
}

fn split_chars(text: &str, max_chars: usize) -> Vec<String> {
    let mut parts = Vec::new();
    let mut cur = String::new();
    let mut count = 0usize;
    for ch in text.chars() {
        cur.push(ch);
        count += 1;
        if count >= max_chars && (ch.is_whitespace() || matches!(ch, '.' | '!' | '?' | '。' | '！' | '？' | ',' | '，')) {
            parts.push(std::mem::take(&mut cur));
            count = 0;
        } else if count >= max_chars + 40 {
            parts.push(std::mem::take(&mut cur));
            count = 0;
        }
    }
    if !cur.is_empty() {
        parts.push(cur);
    }
    parts
}

/// MyMemory 回退改为逐段翻译，彻底避免中英混排批处理误判语种。
fn translate_mymemory(agent: &ureq::Agent, target_lang: &str, segments: &[String]) -> Result<Vec<String>, String> {
    let mut out = Vec::with_capacity(segments.len());
    for seg in segments {
        let mut translated_seg = String::new();
        for piece in split_chars(seg.trim(), MYMEMORY_SEGMENT_CHARS) {
            let src = guess_mymemory_source(&piece, target_lang);
            let pair = format!("{src}|{target_lang}");
            let url = url::Url::parse_with_params(
                "https://api.mymemory.translated.net/get",
                &[("q", piece.as_str()), ("langpair", pair.as_str())],
            )
            .map_err(|_| "URL 构建失败".to_string())?;
            let response = agent
                .get(url.as_str())
                .set("User-Agent", USER_AGENT)
                .call()
                .map_err(|e| match e {
                    ureq::Error::Status(code, _) => format!("MyMemory HTTP {code}"),
                    ureq::Error::Transport(_) => "无法连接备用翻译服务".into(),
                })?;
            let text = response.into_string().map_err(|_| "读取备用翻译响应失败".to_string())?;
            let part = parse_mymemory_response(&text, &piece)?;
            translated_seg.push_str(&part);
        }
        out.push(translated_seg);
    }
    Ok(out)
}

fn parse_openai_response(body: &str) -> Result<String, String> {
    let value: serde_json::Value = serde_json::from_str(body)
        .map_err(|_| crate::tr!("自定义 API 返回了无效 JSON", "Custom API returned invalid JSON").to_string())?;
    let content = value
        .get("choices")
        .and_then(|c| c.as_array())
        .and_then(|a| a.first())
        .and_then(|c| c.get("message"))
        .and_then(|m| m.get("content"))
        .and_then(|t| t.as_str())
        .unwrap_or("")
        .trim();
    if content.is_empty() {
        return Err(crate::tr!("自定义 API 未返回译文内容", "Custom API returned empty content").into());
    }
    Ok(content.to_string())
}

fn translate_openai(
    agent: &ureq::Agent,
    endpoint: &str,
    api_key: Option<&str>,
    model: &str,
    target_lang: &str,
    segments: &[String],
) -> Result<Vec<String>, String> {
    let target_name = lang_prompt_name(target_lang);
    let system_prompt = format!(
        "You are a concise email translator. Translate each line of the user's message into natural {target_name}. Keep the exact same number of lines and order. Output only the translated lines, with no explanations, numbering, or markdown code fences."
    );
    translate_batched(segments, LLM_CHUNK_CHARS, |chunk| {
        let payload = serde_json::json!({
            "model": model,
            "temperature": 0.1,
            "messages": [
                { "role": "system", "content": system_prompt },
                { "role": "user", "content": chunk }
            ]
        });
        let mut req = agent
            .post(endpoint)
            .set("Content-Type", "application/json")
            .set("Accept", "application/json");
        if let Some(key) = api_key {
            req = req.set("Authorization", &format!("Bearer {key}"));
        }
        let response = req.send_string(&payload.to_string()).map_err(|e| match e {
            ureq::Error::Status(401 | 403, _) => {
                crate::tr!("自定义翻译 API 鉴权失败（请检查 API Key）", "Custom API auth failed (check API key)").into()
            }
            ureq::Error::Status(code, _) => {
                crate::tr!("自定义翻译 API 返回错误（HTTP {code}）", "Custom API error (HTTP {code})";)
            }
            ureq::Error::Transport(_) => {
                crate::tr!("无法连接自定义翻译 API", "Could not reach custom translation API").into()
            }
        })?;
        let text = response
            .into_string()
            .map_err(|_| crate::tr!("读取自定义 API 响应失败", "Failed to read custom API response").to_string())?;
        parse_openai_response(&text)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn openai_url_normalization_handles_common_shapes() {
        assert_eq!(
            normalize_openai_url("https://api.deepseek.com").unwrap(),
            "https://api.deepseek.com/v1/chat/completions"
        );
        assert_eq!(
            normalize_openai_url("https://api.openai.com/v1/").unwrap(),
            "https://api.openai.com/v1/chat/completions"
        );
        assert_eq!(
            normalize_openai_url("https://api.example.com/v1/chat/completions").unwrap(),
            "https://api.example.com/v1/chat/completions"
        );
        assert!(normalize_openai_url("not-a-url").is_err());
    }

    #[test]
    fn google_dict_response_parses_both_auto_and_explicit_shapes() {
        let auto = r#"[["鲁汶学生宿舍","en"],["Yang Junfei，你好：","zh-CN"]]"#;
        let parsed = parse_google_dict_response(auto, 2).unwrap();
        assert_eq!(parsed[0], ("鲁汶学生宿舍".into(), Some("en".into())));
        assert_eq!(parsed[1], ("Yang Junfei，你好：".into(), Some("zh-CN".into())));

        let explicit = r#"["你好世界"]"#;
        let parsed2 = parse_google_dict_response(explicit, 1).unwrap();
        assert_eq!(parsed2[0], ("你好世界".into(), None));
    }

    #[test]
    fn google_gtx_response_joins_all_segments() {
        let sample = r#"[[["你好，","Hello, ",null,null,10],["世界","world",null,null,10]],null,"en"]"#;
        assert_eq!(parse_google_gtx_response(sample).unwrap(), "你好，世界");
    }

    #[test]
    fn mymemory_response_parses_and_handles_same_language() {
        let ok = r#"{"responseData":{"translatedText":"测试译文"},"responseStatus":200}"#;
        assert_eq!(parse_mymemory_response(ok, "test").unwrap(), "测试译文");
        let same = r#"{"responseData":{"translatedText":"PLEASE SELECT TWO DISTINCT LANGUAGES"},"responseStatus":403}"#;
        assert_eq!(parse_mymemory_response(same, "中文原文").unwrap(), "中文原文");
    }

    #[test]
    fn openai_response_extracts_message_content() {
        let sample = r#"{"choices":[{"message":{"role":"assistant","content":"第一行\n第二行"}}]}"#;
        assert_eq!(parse_openai_response(sample).unwrap(), "第一行\n第二行");
    }

    #[test]
    fn mixed_email_skips_urls_dividers_and_pure_chinese_lines() {
        let req = Request {
            key: key("test@example.com", 7),
            subject: "Leuven Student Housing: Hello, it's me again!".into(),
            lines: vec![
                Line { kind: Kind::Body, text: "Yang Junfei，你好：".into(), rich: false },
                Line { kind: Kind::Body, text: "Hello, it's me again! I'm still looking for a room.".into(), rich: false },
                Line { kind: Kind::Body, text: "谢谢！".into(), rich: false },
                Line { kind: Kind::Body, text: "===================================".into(), rich: false },
                Line { kind: Kind::Body, text: "https://www.facebook.com/o.php?k=abc&u=123".into(), rich: false },
                Line { kind: Kind::Gap, text: String::new(), rich: false },
                Line { kind: Kind::Bullet, text: "Meta Platforms, Inc., Menlo Park".into(), rich: false },
            ],
            target_lang: "zh-CN".into(),
            api_url: String::new(),
            api_model: String::new(),
        };
        let (subject_slot, segments, mapping) = collect_segments(&req, "zh-CN");
        assert_eq!(subject_slot, Some(0));
        assert_eq!(
            segments,
            vec![
                "Leuven Student Housing: Hello, it's me again!",
                "Hello, it's me again! I'm still looking for a room.",
                "Meta Platforms, Inc., Menlo Park",
            ]
        );
        let out = rebuild_translated(
            &req,
            subject_slot,
            &mapping,
            &["鲁汶学生宿舍：你好，又是我！".into(), "你好，又是我！我还在找房间。".into(), "Meta 平台公司，门洛帕克".into()],
            "Google",
        );
        assert_eq!(out.subject, "鲁汶学生宿舍：你好，又是我！");
        assert_eq!(out.engine, "Google");
        assert_eq!(out.body[0].text, "Yang Junfei，你好：");
        assert_eq!(out.body[1].text, "你好，又是我！我还在找房间。");
        assert_eq!(out.body[2].text, "谢谢！");
        assert_eq!(out.body[4].text, "https://www.facebook.com/o.php?k=abc&u=123");
        assert_eq!(out.body[6].kind, Kind::Bullet);
        assert_eq!(out.body[6].text, "Meta 平台公司，门洛帕克");
    }
}
