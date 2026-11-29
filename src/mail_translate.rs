//! 邮件一键翻译：默认使用免密钥翻译（Google 免费接口优先，失败自动回退 MyMemory，遵循系统代理），
//! 也支持在「设置 → 邮箱」配置自定义 OpenAI 兼容大模型接口（如 DeepSeek / OpenAI）。
//! 翻译结果仅缓存在内存中，不落盘；API Key 仅保存在 Windows 凭据管理器中。

use crate::mail_format::{Kind, Line};
use std::collections::{HashMap, HashSet};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::time::Duration;

const SERVICE: &str = "daozai.mail-translate";
const KEY_ACCOUNT: &str = "api-key";
const USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/128.0.0.0 Safari/537.36";
const MAX_TRANSLATE_CHARS: usize = 12_000;
const GOOGLE_CHUNK_CHARS: usize = 2_400;
const MYMEMORY_CHUNK_CHARS: usize = 420;
const LLM_CHUNK_CHARS: usize = 6_000;

pub type MailKey = (String, u32);

pub fn key(account: &str, uid: u32) -> MailKey {
    (account.to_ascii_lowercase(), uid)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Translated {
    pub subject: String,
    pub body: Vec<Line>,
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

/// 拆出需要翻译的段落：索引 0 为标题，其余对应正文中的非空文字行。
fn collect_segments(req: &Request) -> (Vec<String>, Vec<Option<usize>>) {
    let mut segments = Vec::new();
    let mut total_chars = 0usize;

    let subject_clean = req.subject.replace(['\r', '\n'], " ");
    segments.push(subject_clean);
    total_chars += segments[0].chars().count();

    let mut mapping = Vec::with_capacity(req.lines.len());
    for line in &req.lines {
        if matches!(line.kind, Kind::Gap | Kind::Divider) || line.text.trim().is_empty() {
            mapping.push(None);
            continue;
        }
        let cleaned = line.text.replace(['\r', '\n'], " ");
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
    (segments, mapping)
}

fn rebuild_translated(req: &Request, mapping: &[Option<usize>], translated: &[String]) -> Translated {
    let subject = translated
        .first()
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
    Translated { subject, body }
}

/// 将若干段文本按字符数上限分批，每批用换行拼接翻译，尽量保持行数一一对应。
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
            // 行数出现合并或拆分时，按首行给第一项、其余合并给后续，避免丢失任何文字。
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
    let (segments, mapping) = collect_segments(req);
    if segments.iter().all(|s| s.trim().is_empty()) {
        return Ok(Translated {
            subject: req.subject.clone(),
            body: req.lines.clone(),
        });
    }

    let agent = http_agent();
    let lang = normalize_lang(&req.target_lang);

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
        return Ok(rebuild_translated(req, &mapping, &translated));
    }

    // 默认免密钥模式：优先 Google 免费翻译，失败自动回退 MyMemory。
    match translate_google(&agent, lang, &segments) {
        Ok(translated) => Ok(rebuild_translated(req, &mapping, &translated)),
        Err(google_err) => match translate_mymemory(&agent, lang, &segments) {
            Ok(translated) => Ok(rebuild_translated(req, &mapping, &translated)),
            Err(mm_err) => {
                let _ = mm_err;
                Err(crate::tr!(
                    "翻译失败（{google_err}），可检查网络/代理或在邮箱设置中配置自定义翻译 API",
                    "Translation failed ({google_err}). Check network/proxy or configure a custom API in Mail settings.";
                ))
            }
        },
    }
}

fn parse_google_response(body: &str) -> Result<String, String> {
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

fn translate_google(agent: &ureq::Agent, target_lang: &str, segments: &[String]) -> Result<Vec<String>, String> {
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
        parse_google_response(&text)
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
    let mut cjk = 0usize;
    let mut kana = 0usize;
    let mut hangul = 0usize;
    let mut latin = 0usize;
    for ch in text.chars() {
        match ch as u32 {
            0x3040..=0x30FF => kana += 1,
            0xAC00..=0xD7AF => hangul += 1,
            0x4E00..=0x9FFF => cjk += 1,
            0x0041..=0x007A => latin += 1,
            _ => {}
        }
    }
    if kana > 0 {
        return "ja";
    }
    if hangul > 0 {
        return "ko";
    }
    if target_lang == "zh-CN" {
        if latin >= cjk { "en" } else { "Autodetect" }
    } else if cjk > latin {
        "zh-CN"
    } else {
        "Autodetect"
    }
}

fn translate_mymemory(agent: &ureq::Agent, target_lang: &str, segments: &[String]) -> Result<Vec<String>, String> {
    translate_batched(segments, MYMEMORY_CHUNK_CHARS, |chunk| {
        let src = guess_mymemory_source(chunk, target_lang);
        let pair = format!("{src}|{target_lang}");
        let url = url::Url::parse_with_params(
            "https://api.mymemory.translated.net/get",
            &[("q", chunk), ("langpair", pair.as_str())],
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
        parse_mymemory_response(&text, chunk)
    })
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
    fn google_response_joins_all_segments() {
        let sample = r#"[[["你好，","Hello, ",null,null,10],["世界","world",null,null,10]],null,"en"]"#;
        assert_eq!(parse_google_response(sample).unwrap(), "你好，世界");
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
    fn rebuild_preserves_layout_kinds_and_gaps() {
        let req = Request {
            key: key("test@example.com", 7),
            subject: "Hello".into(),
            lines: vec![
                Line { kind: Kind::Heading, text: "Welcome".into(), rich: false },
                Line { kind: Kind::Gap, text: String::new(), rich: false },
                Line { kind: Kind::Bullet, text: "First item".into(), rich: false },
                Line { kind: Kind::Divider, text: String::new(), rich: false },
            ],
            target_lang: "zh-CN".into(),
            api_url: String::new(),
            api_model: String::new(),
        };
        let (segments, mapping) = collect_segments(&req);
        assert_eq!(segments, vec!["Hello", "Welcome", "First item"]);
        let out = rebuild_translated(&req, &mapping, &["你好".into(), "欢迎".into(), "第一项".into()]);
        assert_eq!(out.subject, "你好");
        assert_eq!(out.body.len(), 4);
        assert_eq!(out.body[0].kind, Kind::Heading);
        assert_eq!(out.body[0].text, "欢迎");
        assert_eq!(out.body[1].kind, Kind::Gap);
        assert_eq!(out.body[2].kind, Kind::Bullet);
        assert_eq!(out.body[2].text, "第一项");
        assert_eq!(out.body[3].kind, Kind::Divider);
    }
}
