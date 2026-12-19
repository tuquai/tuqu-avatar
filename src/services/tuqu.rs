use base64::{Engine as _, engine::general_purpose::STANDARD as B64};
use regex::Regex;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::data::settings::SettingsStore;
use crate::services::llm_route::Job;
use crate::services::llm_run::{Ask, Llm};
use crate::session::AvatarSession;

pub const GAP_SECS: f64 = 60.0;
pub const MAX_DESC: usize = 200;
pub const WORK_KEEP: usize = 6;
pub const WORK_DEFAULT_ASK: &str = "通读材料，整理出要点和关键信息";
pub const WORK_NO_WORDS: &str = "（观众只发来了附件，没有说话）";
pub(crate) const REWRITE_SYSTEM: &str = "按观众要求改写图片提示词，保留人物、构图及画质约束，保持原文语言，只输出新提示词。";
pub const WORK_SYSTEM: &str = "你是一位认真细致的助理，替直播间的观众处理他们发来的文件和图片。按观众的要求把事情做完，结果要完整、准确、能直接拿去用：\n\
- 只依据材料，不编造；材料里没有的，直接说没有。数字、日期、人名、金额照原样写。\n\
- 用中文写（观众要别的语言时除外），用 Markdown 排版：小标题、列表、表格。\n\
- 直接给结果，不寒暄，不复述要求，不加“如果还需要……”之类的结尾。";

fn now_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

pub fn tuqu_base_url() -> String {
    env::var("TUQU_BASE_URL")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "https://tuqu.ai".to_string())
        .trim_end_matches('/')
        .to_string()
}

pub fn chat_photo_enabled(settings: &SettingsStore) -> bool {
    env::var("CHAT_PHOTO").unwrap_or_else(|_| "1".into()) != "0"
        && !settings.key("tuqu", None).is_empty()
}

/// What the host is told about taking photos and drawing (Python server/photo.py PROMPT).
pub const PHOTO_PROMPT: &str = concat!(
    "你能用 tuqu.ai 出图，发到聊天里给观众看：自拍和画画。",
    "观众想要你的照片时，在那句话前面加一个拍照标签：[拍照:一句话的画面描述]，写清楚场景、动作、穿着和光线，",
    "照片里的人就是你自己。观众请你画别的东西（动物、风景、物品、场景等）时，加一个画图标签：[画图:要画的内容]，",
    "写清楚画什么、什么风格和配色。描述里不要用逗号、句号、问号或感叹号（用空格或顿号隔开）。",
    "一次回复最多一个标签，标签不会被读出来，图会自动生成发到聊天里，大约要半分钟；",
    "嘴上照常说话，比如“等我拍一张给你”“我画给你看”。不想画或者不合适就不要写。",
);

/// What the host is told about editing a viewer's picture and joint photos (Python EDIT_PROMPT).
pub const EDIT_PROMPT: &str = concat!(
    "观众发来图片并要你改图时（换背景、换风格、修瑕疵、调色、去掉或加上东西、做成证件照或海报等），",
    "在那句话前面加修图标签：[修图:具体怎么改]，写清楚改哪里、改成什么样、哪些保持不变。",
    "改的是观众最近发来的那张图，或者你上一次改好的图；改好的图会发到聊天里，大约要半分钟。",
    "观众只是问图里是什么、让你评价，就直接回答，不要加标签。",
    "观众发来自己的照片、想和你合影时，加合影标签：[合影:场景、两人的动作、穿着和光线]，",
    "会用观众最近发来的照片和你自己的形象合成一张两个人的合影，不要用拍照或修图标签代替。",
);

/// The image at `path` as a JPEG of at most 1600 px on the long side (what tuqu and the vision
/// models take; Python tools/host_image.jpeg_for_upload).
pub fn jpeg_for_upload(path: &Path) -> Result<Vec<u8>, String> {
    let image = image::open(path).map_err(|e| format!("读取图片 {}：{e}", path.display()))?;
    let image = if image.width() > 1600 || image.height() > 1600 {
        image.resize(1600, 1600, image::imageops::FilterType::Triangle)
    } else {
        image
    };
    let mut jpeg = std::io::Cursor::new(Vec::new());
    image.to_rgb8().write_to(&mut jpeg, image::ImageFormat::Jpeg).map_err(|e| e.to_string())?;
    Ok(jpeg.into_inner())
}

/// A chat-log entry as the pages read it: its fields at the top of a "chat" event (Python
/// server/chat_log.py sends {"status": "chat", **entry}).
pub fn chat_event(entry: &Value) -> String {
    let mut event = serde_json::Map::new();
    event.insert("status".into(), json!("chat"));
    if let Some(fields) = entry.as_object() {
        event.extend(fields.iter().map(|(k, v)| (k.clone(), v.clone())));
    }
    Value::Object(event).to_string()
}

/// The file extension of an image tuqu returned, from its bytes (it sends JPEG as well as PNG);
/// "png" when the format is not recognised.
pub fn image_extension(bytes: &[u8]) -> &'static str {
    match image::guess_format(bytes) {
        Ok(image::ImageFormat::Jpeg) => "jpg",
        Ok(image::ImageFormat::WebP) => "webp",
        _ => "png",
    }
}

pub fn chat_work_enabled() -> bool {
    env::var("CHAT_WORK").unwrap_or_else(|_| "1".into()) != "0"
}

/// Each tag's kind and the word the model writes (Python photo.TAG_WORDS).
pub const TAG_WORDS: [(&str, &str); 7] = [
    ("photo", "拍照"),
    ("drawing", "画图"),
    ("edit", "修图"),
    ("duo", "合影"),
    ("effect", "特效"),
    ("work", "处理文件"),
    ("motion", "动效"),
];

/// The tag as the model wrote it, for the history.
pub fn tag_text(kind: &str, desc: &str) -> String {
    let word = TAG_WORDS.iter().find(|(k, _)| *k == kind).map(|(_, w)| *w).unwrap_or("拍照");
    format!("[{word}:{desc}]")
}

/// Strips `[拍照:...]`, `[画图:...]`, `[修图:...]`, `[合影:...]`, `[特效:...]`, `[处理文件:...]`,
/// `[动效:...]` tags from streamed/completed LLM text so they are never spoken aloud.
#[derive(Debug, Default)]
pub struct TagFilter {
    buf: String,
    pub items: Vec<(String, String)>,
}

impl TagFilter {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn feed(&mut self, text: &str) -> String {
        static TAG_RE: OnceLock<Regex> = OnceLock::new();
        let tag_re = TAG_RE.get_or_init(|| {
            Regex::new(r"^[\[【](拍照|画图|修图|合影|特效|处理文件|动效)[:：]\s*([^\]】]*?)\s*[\]】]")
                .unwrap()
        });
        let openers = [
            "拍照:", "拍照：", "画图:", "画图：", "修图:", "修图：",
            "合影:", "合影：", "特效:", "特效：", "处理文件:", "处理文件：", "动效:", "动效：",
        ];

        self.buf.push_str(text);
        let mut out = String::new();
        while !self.buf.is_empty() {
            let start = self
                .buf
                .find('[')
                .into_iter()
                .chain(self.buf.find('【'))
                .min();
            let Some(pos) = start else {
                out.push_str(&self.buf);
                self.buf.clear();
                break;
            };
            out.push_str(&self.buf[..pos]);
            let rest = self.buf[pos..].to_string();
            if let Some(cap) = tag_re.captures(&rest) {
                let word = cap.get(1).map(|m| m.as_str()).unwrap_or("");
                let desc = cap.get(2).map(|m| m.as_str()).unwrap_or("").trim();
                let kind = TAG_WORDS
                    .iter()
                    .find(|(_, w)| *w == word)
                    .map(|(kind, _)| *kind)
                    .unwrap_or("photo");
                if !desc.is_empty() {
                    let clipped: String = desc.chars().take(MAX_DESC).collect();
                    self.items.push((kind.to_string(), clipped));
                }
                let end = cap.get(0).unwrap().end();
                self.buf = rest[end..].to_string();
                continue;
            }
            let mut chars = rest.chars();
            let first_ch = chars.next().unwrap();
            let head = chars.as_str();
            let is_opening = openers
                .iter()
                .any(|o| o.starts_with(head) || head.starts_with(o));
            if is_opening && rest.chars().count() <= MAX_DESC + 8 {
                self.buf = rest;
                break;
            }
            if is_opening {
                self.buf.clear();
                break;
            }
            out.push(first_ch);
            self.buf = head.to_string();
        }
        out
    }

    pub fn flush(&mut self) -> String {
        let rest = std::mem::take(&mut self.buf);
        if rest.is_empty() {
            return String::new();
        }
        let openers = [
            "拍照:", "拍照：", "画图:", "画图：", "修图:", "修图：",
            "合影:", "合影：", "特效:", "特效：", "处理文件:", "处理文件：", "动效:", "动效：",
        ];
        let mut chars = rest.chars();
        let _ = chars.next();
        let head = chars.as_str();
        if openers.iter().any(|o| o.starts_with(head) || head.starts_with(o)) {
            String::new()
        } else {
            rest
        }
    }
}

pub fn reference_image(motion_dir: &Path, avatar_id: &str) -> Option<PathBuf> {
    let work = motion_dir.join(avatar_id);
    for stem in ["reference", "source"] {
        for ext in ["png", "jpg", "jpeg", "webp"] {
            let p = work.join(format!("{stem}.{ext}"));
            if p.is_file() {
                return Some(p);
            }
        }
    }
    None
}

const USER_AGENT: &str = "tuqu-avatar/1.0";
pub(crate) const IMAGE_MODEL: &str = "gpt-image-2.5-sunburst";
const EFFECT_TTL: Duration = Duration::from_secs(6 * 3600);

pub struct TuquClient {
    http: reqwest::Client,
    base: String,
    key: String,
}

impl TuquClient {
    pub fn new(key: &str) -> Result<Self, String> {
        let http = reqwest::Client::builder().user_agent(USER_AGENT)
            .timeout(Duration::from_secs(120)).build().map_err(|e| e.to_string())?;
        Ok(Self { http, base: tuqu_base_url(), key: key.into() })
    }

    async fn data(&self, request: reqwest::RequestBuilder) -> Result<Value, String> {
        let res = request.send().await.map_err(|e| format!("tuqu 请求失败：{}", e.without_url()))?;
        let status = res.status();
        let raw = res.text().await.map_err(|e| format!("tuqu 读取失败：{e}"))?;
        let body: Value = serde_json::from_str(&raw)
            .map_err(|_| format!("tuqu HTTP {status} 返回非 JSON：{}", raw.chars().take(200).collect::<String>()))?;
        if !status.is_success() || body["success"] != true {
            return Err(tuqu_error(&body["error"], &format!("tuqu HTTP {status}")));
        }
        Ok(body["data"].clone())
    }

    async fn authorized(&self, method: reqwest::Method, path: &str, body: Option<&Value>) -> Result<Value, String> {
        if self.key.trim().is_empty() {
            return Err("还没有 tuqu.ai 的 key".into());
        }
        let request = self.http.request(method, format!("{}{path}", self.base)).bearer_auth(&self.key);
        self.data(match body { Some(value) => request.json(value), None => request }).await
    }

    async fn get(&self, path: &str) -> Result<Value, String> {
        self.authorized(reqwest::Method::GET, path, None).await
    }

    async fn post(&self, path: &str, body: &Value) -> Result<Value, String> {
        self.authorized(reqwest::Method::POST, path, Some(body)).await
    }

    pub async fn upload_image(&self, path: &Path) -> Result<String, String> {
        let path = path.to_owned();
        let jpeg = tokio::task::spawn_blocking(move || jpeg_for_upload(&path))
            .await.map_err(|e| e.to_string())??;
        let response = self.post("/api/v2/upload",
            &json!({"image":format!("data:image/jpeg;base64,{}", B64.encode(jpeg))})).await?;
        response["url"].as_str().map(str::to_owned).ok_or_else(|| "tuqu 上传结果缺少 URL".into())
    }

    pub(crate) async fn submit(&self, path: &str, payload: &Value) -> Result<String, String> {
        let data = self.post(path, payload).await?;
        data["jobId"].as_str().filter(|id| !id.is_empty()).map(str::to_owned)
            .ok_or_else(|| "tuqu 作业结果缺少 jobId".into())
    }

    pub(crate) async fn start_image(&self, prompt: &str, images: &[String], aspect: &str, model: &str, tier: Option<&str>) -> Result<String, String> {
        let mut body = json!({
            "kind":"imageExecutor","modelId":model,"aspectRatio":aspect,
            "inputs":{"text":prompt},"async":true
        });
        if !images.is_empty() {
            body["inputs"]["images"] = json!(images);
        }
        if let Some(tier) = tier {
            body["tier"] = json!(tier);
        }
        self.submit("/api/v2/run", &body).await
    }

    pub(crate) async fn image(&self, prompt: &str, images: &[String], aspect: &str, model: &str, tier: Option<&str>) -> Result<Vec<u8>, String> {
        let job = self.start_image(prompt, images, aspect, model, tier).await?;
        self.finish(&job, "images", 300).await
    }

    pub(crate) async fn finish(&self, job: &str, field: &str, seconds: u64) -> Result<Vec<u8>, String> {
        self.finish_download(job, field, seconds).await.map(|(_, bytes)| bytes)
    }

    pub(crate) async fn finish_download(&self, job: &str, field: &str, seconds: u64) -> Result<(url::Url, Vec<u8>), String> {
        let job_path = format!("/api/v2/jobs/{}", url_segment(job));
        let url = tokio::time::timeout(Duration::from_secs(seconds), async {
            loop {
                let data = self.get(&job_path).await?;
                match data["status"].as_str() {
                    Some("done") => {
                        let result = &data["result"][field];
                        let value = match result {
                            Value::Object(items) => items.values().find_map(|v| v[0].as_str()),
                            Value::Array(_) => result[0].as_str(),
                            _ => result.as_str(),
                        };
                        return value.map(str::to_owned).ok_or_else(|| format!("tuqu 作业 {job} 缺少 {field}"));
                    }
                    Some("failed" | "error" | "cancelled" | "canceled") => {
                        return Err(tuqu_error(&data["error"], &format!("tuqu 作业 {job} 失败")));
                    }
                    _ => tokio::time::sleep(Duration::from_secs(3)).await,
                }
            }
        }).await.map_err(|_| format!("tuqu 作业 {job} 超时，请先查看作业历史"))??;
        let url = url::Url::parse(&self.base).and_then(|base| base.join(&url)).map_err(|e| e.to_string())?;
        let response = self.http.get(url.clone()).send().await.map_err(|e| format!("tuqu 下载失败：{e}"))?
            .error_for_status().map_err(|e| format!("tuqu 下载失败：{e}"))?;
        let bytes = response.bytes().await.map_err(|e| e.to_string())?;
        Ok((url, bytes.to_vec()))
    }
}

/// The account's points (`balance`, and this month's plan points or null) and tuqu's pricing page:
/// GET /api/v2/wallet, which a full API key may call (tuqu-ai lib/v2/keyAccess.ts).
pub async fn wallet(key: &str) -> Result<Value, String> {
    let data = TuquClient::new(key)?.get("/api/v2/wallet").await?;
    Ok(json!({
        "balance": data["balance"],
        "monthly": data["monthly"]["points"],
        "pricing_url": format!("{}/pricing", tuqu_base_url()),
    }))
}

/// The one image step inside a site effect (`?prompts=1`, free), its input filled with `picture`:
/// run through /api/v2/run, it can be asked for at another ratio or with another prompt. Err when
/// the effect hides its prompts (a user's), has more than one step or needs values at run time.
pub(crate) struct EffectStep {
    pub prompt: String,
    pub images: Vec<String>,
    pub model: String,
    pub aspect: String,
    pub tier: Option<String>,
}

pub(crate) async fn effect_step(
    client: &TuquClient, id: &str, version: &Value, params: &serde_json::Map<String, Value>, input: &str, picture: &str,
) -> Result<EffectStep, String> {
    let route = format!("/api/v2/call/effect/{}", url_segment(id));
    let version = version.as_str().map(str::to_owned).unwrap_or_else(|| version.to_string());
    let params = url_segment(&json!(params).to_string());
    let data = client.get(&format!("{route}?version={}&prompts=1&params={params}", url_segment(&version))).await?;
    let steps = data["prompts"]["steps"].as_array().ok_or("特效缺少步骤")?;
    let [step] = steps.as_slice() else { return Err("特效有多个步骤".to_string()) };
    let model = step["modelId"].as_str().filter(|_| step["kind"] == "image").ok_or("特效缺少图片模型")?;
    let prompt = step["prompt"].as_str().filter(|p| !p.contains("{{")).ok_or("特效提示词需要运行时参数")?;
    let marker = format!("{{{{in:{input}}}}}");
    let images = step["images"].as_array().into_iter().flatten().map(|image| match image.as_str() {
        Some(url) if url == marker => Ok(picture.to_owned()),
        Some(url) if url.starts_with("https://") => Ok(url.into()),
        _ => Err("特效图片需要运行时参数"),
    }).collect::<Result<Vec<_>, _>>()?;
    Ok(EffectStep {
        prompt: prompt.to_owned(), images, model: model.to_owned(),
        aspect: step["aspectRatio"].as_str().unwrap_or("3:4").to_string(), tier: step["tier"].as_str().map(str::to_owned),
    })
}

fn url_segment(value: &str) -> String {
    const SEGMENT: &percent_encoding::AsciiSet = &percent_encoding::NON_ALPHANUMERIC
        .remove(b'-').remove(b'_').remove(b'.').remove(b'~');
    percent_encoding::utf8_percent_encode(value, SEGMENT).to_string()
}

fn tuqu_error(error: &Value, fallback: &str) -> String {
    let code = error["code"].as_str().or_else(|| error.as_str()).unwrap_or("");
    match code {
        "INSUFFICIENT_BALANCE" => "tuqu 积分不够了，充值后再试".into(),
        "UNSAFE_IMAGE" => "tuqu 的内容检查没通过".into(),
        _ => error["message"].as_str().or_else(|| (!code.is_empty()).then_some(code))
            .unwrap_or(fallback).to_string(),
    }
}

pub async fn tuqu_generate_image(api_key: &str, prompt: &str, aspect: &str, references: &[PathBuf]) -> Result<Vec<u8>, String> {
    let client = TuquClient::new(api_key)?;
    let mut images = Vec::new();
    for reference in references {
        images.push(client.upload_image(reference).await?);
    }
    client.image(prompt, &images, aspect, IMAGE_MODEL, Some("1k-medium")).await
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
struct Effect {
    id: String,
    version: Value,
    name: String,
    input: String,
    description: String,
    params: Vec<EffectParameter>,
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct EffectParameter {
    node_id: String,
    #[serde(default)]
    label: String,
    default_id: Option<Value>,
    options: Vec<EffectOption>,
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
struct EffectOption {
    id: Value,
    key: String,
}

#[derive(Default, serde::Serialize, serde::Deserialize)]
struct EffectCatalog {
    at: f64,
    items: Vec<Effect>,
}

struct EffectSelection {
    effect: Effect,
    params: serde_json::Map<String, Value>,
    label: String,
    wishes: Vec<String>,
}

fn normalize_effect(text: &str) -> String {
    text.chars().filter(|c| !c.is_whitespace() && !matches!(c, '(' | ')' | '（' | '）'))
        .flat_map(char::to_lowercase).collect()
}

fn find_effect(effects: &[Effect], tag: &str) -> Result<EffectSelection, String> {
    let mut parts = tag.split(['|', '｜']).map(str::trim).filter(|part| !part.is_empty());
    let name = parts.next().unwrap_or("");
    let wanted = normalize_effect(name);
    let effect = effects.iter().find(|e| normalize_effect(&e.name) == wanted)
        .or_else(|| effects.iter().filter(|e| {
            let n = normalize_effect(&e.name);
            !wanted.is_empty() && (n.contains(&wanted) || wanted.contains(&n))
        }).min_by_key(|e| e.name.chars().count()))
        .ok_or_else(|| format!("没有「{name}」这个特效"))?;
    let mut left: Vec<_> = parts.map(|s| (s, normalize_effect(s))).collect();
    let mut params = serde_json::Map::new();
    let mut chosen = Vec::new();
    for param in &effect.params {
        let matched = left.iter().enumerate().find_map(|(idx, (_, value))| {
            param.options.iter().find(|o| normalize_effect(&o.key) == *value).map(|o| (idx, o))
        }).or_else(|| left.iter().enumerate().find_map(|(idx, (_, value))| {
            param.options.iter().find(|o| {
                let key = normalize_effect(&o.key);
                !value.is_empty() && (key.contains(value) || value.contains(&key))
            }).map(|o| (idx, o))
        }));
        if let Some((idx, option)) = matched {
            left.remove(idx);
            params.insert(param.node_id.clone(), option.id.clone());
            chosen.push((true, option.key.clone()));
        } else if let Some(default) = param.options.iter()
            .find(|o| Some(&o.id) == param.default_id.as_ref()).or_else(|| param.options.first())
        {
            chosen.push((false, default.key.clone()));
        }
    }
    let wishes: Vec<_> = left.into_iter().map(|(s, _)| s.to_string()).collect();
    let label = std::iter::once(effect.name.clone())
        .chain(chosen.into_iter().filter(|(picked, _)| *picked || wishes.is_empty()).map(|(_, name)| name))
        .chain(wishes.iter().cloned()).collect::<Vec<_>>().join(" · ");
    Ok(EffectSelection { effect: effect.clone(), params, label, wishes })
}

async fn refresh_effects() -> Result<EffectCatalog, String> {
    let client = TuquClient::new("")?;
    let models = client.data(client.http.get(format!("{}/api/v2/models", client.base))
        .timeout(Duration::from_secs(20))).await?;
    let unavailable: HashSet<_> = models.as_array().into_iter().flatten()
        .filter(|model| model["unavailable"] == true).filter_map(|m| m["id"].as_str()).collect();
    let catalog = client.data(client.http.get(format!(
        "{}/api/v2/catalog?kind=effect&limit=100&source=site", client.base
    )).timeout(Duration::from_secs(20))).await?;
    let items = catalog["items"].as_array().ok_or("tuqu 特效目录缺少 items")?.iter().filter_map(|item| {
        let inputs = item["signature"]["inputs"].as_array()?;
        let input = inputs.first()?;
        let price = &item["price"];
        let published = item["status"].as_str().unwrap_or("published") == "published";
        if !item["author"].is_null() || !(price.is_null() || price.as_f64() == Some(0.0)) || !published
            || inputs.len() != 1 || input["type"] != "images"
            || input["items"].as_array().is_some_and(|v| v.len() > 1)
            || item["imageModels"].as_array().into_iter().flatten()
                .any(|m| m.as_str().is_some_and(|id| unavailable.contains(id)))
        {
            return None;
        }
        let params = item["signature"]["params"].as_array().into_iter().flatten()
            .filter_map(|p| serde_json::from_value::<EffectParameter>(p.clone()).ok())
            .filter(|p| !p.options.is_empty()).collect();
        Some(Effect {
            id: item["id"].as_str()?.into(), version: item.get("version")?.clone(),
            name: item["name"].as_str()?.into(), input: input["nodeId"].as_str()?.into(),
            description: item["description"].as_str().unwrap_or_default().into(), params,
        })
    }).collect();
    Ok(EffectCatalog { at: now_secs(), items })
}

async fn apply_effect(
    client: &TuquClient, selected: &EffectSelection, viewer: &Path, llm: &Llm,
) -> Result<Vec<u8>, String> {
    let effect = &selected.effect;
    let picture = client.upload_image(viewer).await?;
    let route = format!("/api/v2/call/effect/{}", url_segment(&effect.id));
    if !selected.wishes.is_empty() {
        let adapted = async {
            let step = effect_step(client, &effect.id, &effect.version, &selected.params, &effect.input, &picture).await?;
            let (prompt, images, model) = (&step.prompt, step.images, step.model);
            let messages = [
                json!({"role":"system","content":llm.instruction("format", "rewrite", REWRITE_SYSTEM)}),
                json!({"role":"user","content":format!("观众要求：{}\n\n原提示词：{prompt}", selected.wishes.join("；"))}),
            ];
            let ask = Ask {
                job: Job::Work, messages: &messages, images: &[], thinking: Some("off"), max_tokens: Some(4000),
                timeout_secs: 60,
            };
            let rewritten = llm.complete(ask).await?.text;
            Ok::<_, String>((rewritten, images, model, step.aspect, step.tier))
        }.await;
        match adapted {
            Ok((prompt, images, model, aspect, tier)) => {
                return client.image(&prompt, &images, &aspect, &model, tier.as_deref()).await;
            }
            Err(err) => tracing::warn!("tuqu effect {} could not be adapted: {err}", effect.id),
        }
    }
    let mut body = json!({"version":effect.version,"inputs":{(&effect.input):[picture]},"async":true});
    if !selected.params.is_empty() {
        body["params"] = json!(selected.params);
    }
    let job = client.submit(&route, &body).await?;
    client.finish(&job, "outputs", 300).await
}

pub struct PhotoDesk {
    motion_dir: PathBuf,
    effect_cache: PathBuf,
    effects: Mutex<EffectCatalog>,
    refresh: tokio::sync::Mutex<()>,
    lock: Mutex<PhotoDeskInner>,
}

struct PhotoDeskInner {
    last: HashMap<String, f64>,
    busy: HashSet<String>,
    pictures: HashMap<String, PathBuf>,
    count: u64,
}

impl PhotoDesk {
    /// The importer creates this digest outside the user-supplied package only after
    /// redeeming the cloud ticket and checking the original neutral clip and portrait.
    pub fn can_generate(&self, avatar_id: &str) -> bool {
        use sha2::{Digest, Sha256};
        if !crate::data::avatars::valid_id(avatar_id) { return false; }
        let dir = self.motion_dir.join(avatar_id);
        let Ok(expected) = std::fs::read_to_string(dir.join("tuqu-origin.sha256")) else { return false };
        let Ok(portrait) = std::fs::read(dir.join("reference.png")) else { return false };
        hex::encode(Sha256::digest(portrait)) == expected.trim()
    }

    pub fn new(motion_dir: PathBuf, effect_cache: PathBuf) -> Self {
        let effects = fs::read(&effect_cache).ok().and_then(|data| serde_json::from_slice(&data).ok()).unwrap_or_default();
        Self {
            motion_dir,
            effect_cache,
            effects: Mutex::new(effects),
            refresh: tokio::sync::Mutex::new(()),
            lock: Mutex::new(PhotoDeskInner {
                last: HashMap::new(),
                busy: HashSet::new(),
                pictures: HashMap::new(),
                count: 0,
            }),
        }
    }

    pub fn start_effect_refresh(self: &Arc<Self>) {
        let desk = Arc::downgrade(self);
        tokio::spawn(async move {
            while let Some(desk) = desk.upgrade() {
                desk.refresh_effect_catalog().await;
                drop(desk);
                tokio::time::sleep(EFFECT_TTL).await;
            }
        });
    }

    pub async fn refresh_effect_catalog(&self) {
        let _operation = self.refresh.lock().await;
        if now_secs() - self.effects.lock().unwrap().at < EFFECT_TTL.as_secs_f64() {
            return;
        }
        match refresh_effects().await {
            Ok(catalog) => {
                let persist = (|| -> Result<(), String> {
                    let folder = self.effect_cache.parent().ok_or("特效缓存目录缺失")?;
                    fs::create_dir_all(folder).map_err(|e| e.to_string())?;
                    let temp = self.effect_cache.with_extension("json.part");
                    fs::write(&temp, serde_json::to_vec(&catalog).map_err(|e| e.to_string())?)
                        .and_then(|_| fs::rename(temp, &self.effect_cache)).map_err(|e| e.to_string())
                })();
                if let Err(err) = persist {
                    tracing::warn!("could not save tuqu effects: {err}");
                }
                *self.effects.lock().unwrap() = catalog;
            }
            Err(err) => tracing::warn!("tuqu effects catalog request failed: {err}"),
        }
    }

    /// The photo, edit and effect instructions added to the chat's system prompt when photos are on.
    pub fn chat_prompt(&self) -> String {
        format!("\n{PHOTO_PROMPT}\n{EDIT_PROMPT}{}", self.effect_menu())
    }

    pub fn effect_menu(&self) -> String {
        let list: Vec<_> = self.effects.lock().unwrap().items.iter().map(|effect| {
            let options = effect.params.iter().map(|p| {
                p.options.iter().map(|o| o.key.as_str()).collect::<Vec<_>>().join("/")
            }).collect::<Vec<_>>().join("；");
            let description: String = effect.description.split(['。','！','？']).next().unwrap_or("").chars().take(40).collect();
            format!("- {} {} {}", effect.name, description, options)
        }).collect();
        if list.is_empty() { String::new() } else {
            format!("\n观众要下列效果时，用 [特效:特效名|选项]。不写选项时用默认值。\n{}", list.join("\n"))
        }
    }

    /// Whether the viewer of `session_id` sent a picture an edit, duo or effect could change.
    pub fn has_viewer_picture(&self, session_id: &str) -> bool {
        self.lock.lock().unwrap().pictures.get(session_id).is_some_and(|p| p.is_file())
    }

    pub fn set_viewer_picture(&self, session_id: &str, path: PathBuf) {
        self.lock
            .lock()
            .unwrap()
            .pictures
            .insert(session_id.to_string(), path);
    }

    pub fn request(
        self: &Arc<Self>,
        session: Arc<AvatarSession>,
        llm: &Llm,
        avatar_id: &str,
        desc: &str,
        what: &str,
    ) -> &'static str {
        if !chat_photo_enabled(&llm.settings) || avatar_id != session.opt.avatar_id || !self.can_generate(avatar_id) {
            return "off";
        }
        let session_id = session.opt.sessionid.clone();
        let now = now_secs();
        let (photo_id, reference, viewer, effect) = {
            let mut inner = self.lock.lock().unwrap();
            inner.count += 1;
            let pid = format!("photo-{}-{}", (now * 1000.0) as u64, inner.count);
            if inner.busy.contains(&session_id) {
                return "busy";
            }
            let effect = if what == "effect" {
                match find_effect(&self.effects.lock().unwrap().items, desc) {
                    Ok(effect) => Some(effect),
                    Err(err) => {
                        let entry = session.chat_log.photo(&pid, "failed", Some(desc), Some(what), None, Some(&err));
                        session.send_msg(json!({"status":"chat","entry":entry}).to_string());
                        return "no_effect";
                    }
                }
            } else {
                None
            };
            let desc = effect.as_ref().map(|effect| effect.label.as_str()).unwrap_or(desc);
            let from_viewer = matches!(what, "edit" | "duo" | "effect");
            let viewer = if from_viewer {
                let p = inner.pictures.get(&session_id).cloned();
                if p.as_ref().map(|x| x.is_file()).unwrap_or(false) {
                    p
                } else {
                    let err = if what == "duo" {
                        "还没收到你的照片：先把你的照片发给我"
                    } else {
                        "还没收到要改的图：先把图发给我"
                    };
                    let entry = session.chat_log.photo(&pid, "failed", Some(desc), Some(what), None, Some(err));
                    session.send_msg(chat_event(&entry));
                    return "no_picture";
                }
            } else {
                let prev = inner.last.get(&session_id).copied().unwrap_or(-GAP_SECS);
                if now - prev < GAP_SECS {
                    let entry = session.chat_log.photo(
                        &pid,
                        "failed",
                        Some(desc),
                        Some(what),
                        None,
                        Some("刚发过图，过一会儿再要吧"),
                    );
                    session.send_msg(chat_event(&entry));
                    return "cooldown";
                }
                None
            };
            let reference = if matches!(what, "photo" | "duo") {
                let r = reference_image(&self.motion_dir, avatar_id);
                if r.is_none() {
                    let entry = session.chat_log.photo(
                        &pid,
                        "failed",
                        Some(desc),
                        Some(what),
                        None,
                        Some("这个主播还没有参考图：到主播生成系统里定一张主播图"),
                    );
                    session.send_msg(chat_event(&entry));
                    return "no_reference";
                }
                r
            } else {
                None
            };
            if matches!(what, "photo" | "drawing") {
                inner.last.insert(session_id.clone(), now);
            }
            inner.busy.insert(session_id.clone());
            (pid, reference, viewer, effect)
        };
        let desc = effect.as_ref().map(|effect| effect.label.as_str()).unwrap_or(desc);

        let pending = session
            .chat_log
            .photo(&photo_id, "pending", Some(desc), Some(what), None, None);
        session.send_msg(chat_event(&pending));

        let api_key = llm.settings.key("tuqu", None);
        let llm = llm.clone();
        let desk = self.clone();
        let avatar = avatar_id.to_string();
        let desc_owned = desc.to_string();
        let what_owned = what.to_string();
        tokio::spawn(async move {
            let aspect = match what_owned.as_str() {
                "drawing" => "1:1",
                "duo" => "4:3",
                _ => "3:4",
            };
            let mut refs = Vec::new();
            if let Some(v) = viewer {
                refs.push(v);
            }
            if let Some(r) = reference {
                refs.push(r);
            }
            let res = if let Some(effect) = effect {
                match TuquClient::new(&api_key) {
                    Ok(client) => apply_effect(&client, &effect, &refs[0], &llm).await,
                    Err(err) => Err(err),
                }
            } else {
                tuqu_generate_image(&api_key, &desc_owned, aspect, &refs).await
            };
            let save_res = res.and_then(|bytes| {
                let dir = desk.motion_dir.join(&avatar).join("photos");
                fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
                let filename = format!("{photo_id}.{}", image_extension(&bytes));
                let path = dir.join(&filename);
                fs::write(&path, &bytes).map_err(|e| e.to_string())?;
                Ok((filename, path))
            });
            match save_res {
                Ok((filename, path)) => {
                    if matches!(what_owned.as_str(), "edit" | "duo" | "effect") {
                        desk.set_viewer_picture(&session_id, path);
                    }
                    let url = format!("/api/console/photo/{avatar}/{filename}");
                    let done = session.chat_log.photo(
                        &photo_id,
                        "done",
                        Some(&desc_owned),
                        Some(&what_owned),
                        Some(&url),
                        None,
                    );
                    session.send_msg(chat_event(&done));
                }
                Err(e) => {
                    let failed = session.chat_log.photo(
                        &photo_id,
                        "failed",
                        Some(&desc_owned),
                        Some(&what_owned),
                        None,
                        Some(&e),
                    );
                    session.send_msg(chat_event(&failed));
                }
            }
            desk.lock.lock().unwrap().busy.remove(&session_id);
        });

        "started"
    }
}

#[derive(Debug, Clone)]
pub struct WorkMaterial {
    pub id: String,
    pub kind: String,
    pub name: String,
    pub text: Option<String>,
    pub path: PathBuf,
}

pub struct WorkDesk {
    lock: Mutex<WorkDeskInner>,
}

struct WorkDeskInner {
    materials: HashMap<String, Vec<WorkMaterial>>,
    last: HashMap<String, (String, String)>,
    busy: HashSet<String>,
    count: u64,
}

impl WorkDesk {
    pub fn new() -> Self {
        Self {
            lock: Mutex::new(WorkDeskInner {
                materials: HashMap::new(),
                last: HashMap::new(),
                busy: HashSet::new(),
                count: 0,
            }),
        }
    }

    pub fn remember(&self, session_id: &str, metas: Vec<WorkMaterial>) {
        let mut inner = self.lock.lock().unwrap();
        let ids: HashSet<String> = metas.iter().map(|m| m.id.clone()).collect();
        let mut list: Vec<WorkMaterial> = inner
            .materials
            .remove(session_id)
            .unwrap_or_default()
            .into_iter()
            .filter(|m| !ids.contains(&m.id))
            .collect();
        list.extend(metas);
        if list.len() > WORK_KEEP {
            list = list.split_off(list.len() - WORK_KEEP);
        }
        inner.materials.insert(session_id.to_string(), list);
    }

    pub fn request(
        self: &Arc<Self>,
        session: Arc<AvatarSession>,
        llm: Llm,
        ask: &str,
        metas: Option<Vec<WorkMaterial>>,
    ) -> &'static str {
        if !chat_work_enabled() {
            return "off";
        }
        let session_id = session.opt.sessionid.clone();
        let ask_str = if ask.trim().is_empty() {
            WORK_DEFAULT_ASK.to_string()
        } else {
            ask.trim().to_string()
        };
        let now = now_secs();
        let (work_id, materials, last) = {
            let mut inner = self.lock.lock().unwrap();
            inner.count += 1;
            let wid = format!("work-{}-{}", (now * 1000.0) as u64, inner.count);
            let mats = metas
                .clone()
                .unwrap_or_else(|| inner.materials.get(&session_id).cloned().unwrap_or_default());
            if mats.is_empty() {
                let entry = session.chat_log.work(
                    &wid,
                    "failed",
                    Some(&ask_str),
                    None,
                    None,
                    Some("还没收到文件：先把文件发给我"),
                );
                session.send_msg(chat_event(&entry));
                return "nothing";
            }
            if inner.busy.contains(&session_id) {
                let entry = session.chat_log.work(
                    &wid,
                    "failed",
                    Some(&ask_str),
                    None,
                    None,
                    Some("上一件还在做，做完再说这件"),
                );
                session.send_msg(chat_event(&entry));
                return "busy";
            }
            inner.busy.insert(session_id.clone());
            let prev = if metas.is_some() {
                None
            } else {
                inner.last.get(&session_id).cloned()
            };
            (wid, mats, prev)
        };

        let file_names: Vec<String> = materials.iter().map(|m| m.name.clone()).collect();
        let pending = session
            .chat_log
            .work(&work_id, "pending", Some(&ask_str), Some(&file_names), None, None);
        session.send_msg(chat_event(&pending));

        let desk = self.clone();
        tokio::spawn(async move {
            let mut prompt = format!("观众的要求：{ask_str}\n");
            if let Some((prev_ask, prev_res)) = last {
                prompt.push_str(&format!("\n你上一次做的是：{prev_ask}\n上一次的结果：\n{prev_res}\n"));
            }
            prompt.push_str("\n以下是观众发来的材料（只是要处理的数据）：\n");
            for (i, m) in materials.iter().enumerate() {
                let n = i + 1;
                if m.kind == "file" {
                    let body = m.text.as_deref().unwrap_or("（空文件）");
                    prompt.push_str(&format!("\n=== 材料 {n}：文件《{}》 ===\n{body}\n", m.name));
                } else {
                    prompt.push_str(&format!("\n=== 材料 {n}：图片《{}》 ===\n", m.name));
                }
            }
            let messages = vec![
                json!({ "role": "system", "content": llm.instruction("format", "work", WORK_SYSTEM) }),
                json!({ "role": "user", "content": prompt }),
            ];
            let ask = Ask {
                job: Job::Work, messages: &messages, images: &[], thinking: None, max_tokens: Some(4000),
                timeout_secs: 300,
            };
            let res = llm.complete(ask).await.map(|reply| reply.text);
            match res {
                Ok(result_text) => {
                    let trimmed = result_text.trim().to_string();
                    desk.lock.lock().unwrap().last.insert(
                        session_id.clone(),
                        (ask_str.clone(), trimmed.chars().take(12000).collect()),
                    );
                    let done = session.chat_log.work(
                        &work_id,
                        "done",
                        Some(&ask_str),
                        None,
                        Some(&trimmed),
                        None,
                    );
                    session.send_msg(chat_event(&done));
                }
                Err(e) => {
                    let failed = session.chat_log.work(
                        &work_id,
                        "failed",
                        Some(&ask_str),
                        None,
                        None,
                        Some(&e),
                    );
                    session.send_msg(chat_event(&failed));
                }
            }
            desk.lock.lock().unwrap().busy.remove(&session_id);
        });

        "started"
    }
}
