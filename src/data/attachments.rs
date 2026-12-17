use quick_xml::Reader;
use quick_xml::events::Event;
use rand::RngCore;
use regex::Regex;
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::fs;
use std::io::{Cursor, Read};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};
use zip::ZipArchive;

pub const MAX_BYTES: usize = 20 * 1024 * 1024;
pub const MAX_CHARS: usize = 60_000;
pub const MAX_UNZIPPED: u64 = 80 * 1024 * 1024;
pub const KEEP_SECS: f64 = 7.0 * 24.0 * 3600.0;

const TEXT_TYPES: &[&str] = &[
    ".txt", ".md", ".markdown", ".csv", ".tsv", ".json", ".jsonl", ".log", ".xml", ".yaml", ".yml",
    ".ini", ".toml", ".srt", ".vtt", ".py", ".js", ".mjs", ".ts", ".tsx", ".jsx", ".java", ".go",
    ".rs", ".c", ".h", ".cpp", ".hpp", ".cs", ".php", ".rb", ".swift", ".kt", ".sql", ".sh",
    ".css", ".vue",
];
const HTML_TYPES: &[&str] = &[".html", ".htm"];
const DOC_TYPES: &[&str] = &[".pdf", ".docx", ".xlsx", ".pptx"];

fn image_mime(ext: &str) -> Option<&'static str> {
    match ext {
        ".png" => Some("image/png"),
        ".jpg" | ".jpeg" => Some("image/jpeg"),
        ".webp" => Some("image/webp"),
        _ => None,
    }
}

fn old_office_replacement(ext: &str) -> Option<&'static str> {
    match ext {
        ".doc" => Some(".docx"),
        ".xls" => Some(".xlsx"),
        ".ppt" => Some(".pptx"),
        _ => None,
    }
}

fn valid_attachment_id(id: &str) -> bool {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(r"^[0-9a-f]{24}$").unwrap());
    re.is_match(id)
}

fn now_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

pub struct StoredAttachment {
    pub meta: Value,
    pub path: PathBuf,
    pub ext: String,
    pub kind: String,
    pub name: String,
}

pub struct AttachmentStore {
    root: PathBuf,
}

impl AttachmentStore {
    pub fn new(root: PathBuf) -> Self {
        Self { root }
    }

    pub fn save(&self, data: &[u8], raw_name: &str) -> Result<Value, String> {
        let base_name = Path::new(raw_name)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("");
        let name: String = if base_name.is_empty() {
            "未命名".to_string()
        } else {
            base_name.chars().take(120).collect()
        };
        let ext = Path::new(&name)
            .extension()
            .and_then(|s| s.to_str())
            .map(|s| format!(".{}", s.to_lowercase()))
            .unwrap_or_default();

        if data.is_empty() {
            return Err("文件是空的".to_string());
        }
        if data.len() > MAX_BYTES {
            return Err(format!("文件太大了：最多 {} MB", MAX_BYTES / 1024 / 1024));
        }
        if let Some(new_ext) = old_office_replacement(&ext) {
            return Err(format!("读不了旧格式的 {ext}：请另存为 {new_ext} 再发"));
        }

        let now = now_secs();
        let mut meta = Map::new();
        meta.insert("name".into(), Value::String(name));
        meta.insert("ext".into(), Value::String(ext.clone()));
        meta.insert("size".into(), json!(data.len()));
        meta.insert("created".into(), json!(now));

        let extracted_text: Option<String>;
        if image_mime(&ext).is_some() {
            let (w, h) = image_size(data)?;
            meta.insert("kind".into(), Value::String("image".into()));
            meta.insert("width".into(), json!(w));
            meta.insert("height".into(), json!(h));
            extracted_text = None;
        } else if TEXT_TYPES.contains(&ext.as_str())
            || HTML_TYPES.contains(&ext.as_str())
            || DOC_TYPES.contains(&ext.as_str())
        {
            let (text, pages) = read_text(data, &ext)?;
            let trimmed = text.trim();
            if trimmed.is_empty() {
                if ext == ".pdf" {
                    return Err(
                        "这个 PDF 里没有可以读的文字，可能是扫描件：把页面截图发过来，我看图"
                            .to_string(),
                    );
                }
                return Err("这个文件里没有可以读的文字".to_string());
            }
            let char_len = trimmed.chars().count();
            meta.insert("kind".into(), Value::String("file".into()));
            meta.insert("chars".into(), json!(char_len));
            meta.insert("truncated".into(), json!(char_len > MAX_CHARS));
            if let Some(p) = pages {
                meta.insert("pages".into(), json!(p));
            } else {
                meta.insert("pages".into(), Value::Null);
            }
            extracted_text = Some(trimmed.chars().take(MAX_CHARS).collect());
        } else {
            let shown = if ext.is_empty() { "没有扩展名的" } else { &ext };
            return Err(format!(
                "还不支持 {shown} 文件：可以发图片、PDF、Word、Excel、PowerPoint 或文本文件"
            ));
        }

        self.cleanup(now);

        let mut id_bytes = [0u8; 12];
        rand::rng().fill_bytes(&mut id_bytes);
        let id = hex::encode(id_bytes);
        meta.insert("id".into(), Value::String(id.clone()));

        let folder = self.root.join(&id);
        fs::create_dir_all(&folder).map_err(|e| format!("无法保存附件：{e}"))?;
        fs::write(folder.join(format!("file{ext}")), data)
            .map_err(|e| format!("无法写入附件：{e}"))?;
        if let Some(t) = extracted_text {
            fs::write(folder.join("text.txt"), t.as_bytes())
                .map_err(|e| format!("无法写入提取文本：{e}"))?;
        }
        let meta_val = Value::Object(meta);
        fs::write(
            folder.join("meta.json"),
            serde_json::to_string(&meta_val).map_err(|e| e.to_string())?,
        )
        .map_err(|e| format!("无法写入元数据：{e}"))?;

        Ok(public_meta(&meta_val))
    }

    pub fn get(&self, id: &str) -> Result<StoredAttachment, String> {
        if !valid_attachment_id(id) {
            return Err("附件编号不对".to_string());
        }
        let folder = self.root.join(id);
        let raw = fs::read_to_string(folder.join("meta.json"))
            .map_err(|_| "附件已经过期或不存在，请重新上传".to_string())?;
        let meta: Value = serde_json::from_str(&raw)
            .map_err(|_| "附件已经过期或不存在，请重新上传".to_string())?;
        let ext = meta
            .get("ext")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let kind = meta
            .get("kind")
            .and_then(|v| v.as_str())
            .unwrap_or("file")
            .to_string();
        let name = meta
            .get("name")
            .and_then(|v| v.as_str())
            .unwrap_or("file")
            .to_string();
        let path = folder.join(format!("file{ext}"));
        if !path.is_file() {
            return Err("附件已经过期或不存在，请重新上传".to_string());
        }
        Ok(StoredAttachment {
            meta,
            path,
            ext,
            kind,
            name,
        })
    }

    pub fn content_type(ext: &str) -> &'static str {
        image_mime(ext).unwrap_or("application/octet-stream")
    }

    pub fn cleanup(&self, now: f64) {
        let Ok(entries) = fs::read_dir(&self.root) else {
            return;
        };
        for entry in entries.flatten() {
            let Some(name) = entry.file_name().to_str().map(|s| s.to_string()) else {
                continue;
            };
            if !valid_attachment_id(&name) {
                continue;
            }
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            let mtime = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_secs_f64())
                .unwrap_or(now);
            if now - mtime > KEEP_SECS {
                let _ = fs::remove_dir_all(entry.path());
            }
        }
    }
}

pub fn public_meta(meta: &Value) -> Value {
    let mut out = Map::new();
    for key in [
        "id", "kind", "name", "size", "chars", "truncated", "pages", "width", "height",
    ] {
        if let Some(v) = meta.get(key) {
            if !v.is_null() {
                out.insert(key.to_string(), v.clone());
            }
        }
    }
    let id = meta.get("id").and_then(|v| v.as_str()).unwrap_or("");
    out.insert(
        "url".to_string(),
        Value::String(format!("/api/live/attachment/{id}")),
    );
    Value::Object(out)
}

fn image_size(data: &[u8]) -> Result<(u32, u32), String> {
    let img = image::load_from_memory(data)
        .map_err(|_| "这张图打不开：请发 PNG、JPG 或 WebP".to_string())?;
    Ok((img.width(), img.height()))
}

fn read_text(data: &[u8], ext: &str) -> Result<(String, Option<usize>), String> {
    match ext {
        ".pdf" => read_pdf(data),
        ".docx" => read_docx(data).map(|t| (t, None)),
        ".xlsx" => read_xlsx(data).map(|t| (t, None)),
        ".pptx" => read_pptx(data).map(|(t, p)| (t, Some(p))),
        _ => {
            let decoded = decode_text(data)?;
            if HTML_TYPES.contains(&ext) {
                Ok((strip_html(&decoded), None))
            } else {
                Ok((decoded, None))
            }
        }
    }
}

fn decode_text(data: &[u8]) -> Result<String, String> {
    let slice = data.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(data);
    if let Ok(s) = std::str::from_utf8(slice) {
        return Ok(s.to_string());
    }
    // Reject obvious binary files containing NUL bytes
    if slice.contains(&0) {
        return Err("这个文件不是文本，读不了".to_string());
    }
    let (decoded, _, had_errors) = encoding_rs::GB18030.decode(slice);
    if !had_errors {
        return Ok(decoded.into_owned());
    }
    let (decoded_latin, _, _) = encoding_rs::WINDOWS_1252.decode(slice);
    Ok(decoded_latin.into_owned())
}

fn strip_html(input: &str) -> String {
    static SKIP_RE: OnceLock<Regex> = OnceLock::new();
    static BLOCK_RE: OnceLock<Regex> = OnceLock::new();
    static TAG_RE: OnceLock<Regex> = OnceLock::new();
    static BLANK_RE: OnceLock<Regex> = OnceLock::new();

    let skip_re = SKIP_RE.get_or_init(|| {
        Regex::new(r"(?is)<(script|style|noscript|head)\b[^>]*>.*?</(script|style|noscript|head)>")
            .unwrap()
    });
    let block_re = BLOCK_RE.get_or_init(|| {
        Regex::new(r"(?i)</?(p|div|br|li|tr|h[1-6]|section|article|table)\b[^>]*>").unwrap()
    });
    let tag_re = TAG_RE.get_or_init(|| Regex::new(r"(?s)<[^>]+>").unwrap());
    let blank_re = BLANK_RE.get_or_init(|| Regex::new(r"\n\s*\n+").unwrap());

    let step1 = skip_re.replace_all(input, "");
    let step2 = block_re.replace_all(&step1, "\n");
    let step3 = tag_re.replace_all(&step2, "");
    blank_re.replace_all(&step3, "\n\n").into_owned()
}

fn read_pdf(data: &[u8]) -> Result<(String, Option<usize>), String> {
    let doc = lopdf::Document::load_mem(data)
        .map_err(|_| "文件读不了，可能已损坏（PdfReadError）".to_string())?;
    if doc.is_encrypted() {
        return Err("这个 PDF 有密码，读不了：去掉密码再发".to_string());
    }
    let pages = doc.get_pages();
    let total = pages.len();
    let mut parts = Vec::new();
    for (idx, (&page_num, _)) in pages.iter().enumerate() {
        if let Ok(text) = doc.extract_text(&[page_num]) {
            let trimmed = text.trim();
            if !trimmed.is_empty() {
                parts.push(format!("【第 {} 页】\n{}", idx + 1, trimmed));
            }
        }
    }
    Ok((parts.join("\n\n"), Some(total)))
}

fn read_zip_entry(zip: &mut ZipArchive<Cursor<&[u8]>>, name: &str) -> Result<String, String> {
    let mut file = zip
        .by_name(name)
        .map_err(|_| "文件读不了，可能已损坏（ZipEntryMissing）".to_string())?;
    if file.size() > MAX_UNZIPPED {
        return Err("文件解压后太大了".to_string());
    }
    let mut buf = String::new();
    file.read_to_string(&mut buf)
        .map_err(|_| "文件读不了，可能已损坏（ZipReadError）".to_string())?;
    Ok(buf)
}

fn local_name(raw: &[u8]) -> String {
    let s = String::from_utf8_lossy(raw);
    s.rsplit(':').next().unwrap_or(&s).to_string()
}

fn extract_xml_t_texts(xml: &str, split_on_p: bool) -> Vec<String> {
    let mut reader = Reader::from_str(xml);
    let mut in_t = false;
    let mut current_p = String::new();
    let mut out = Vec::new();
    let mut buf = Vec::new();
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                let name = local_name(e.name().as_ref());
                if name == "t" {
                    in_t = true;
                }
            }
            Ok(Event::End(e)) => {
                let name = local_name(e.name().as_ref());
                if name == "t" {
                    in_t = false;
                } else if split_on_p && name == "p" {
                    out.push(std::mem::take(&mut current_p));
                }
            }
            Ok(Event::Text(e)) if in_t => {
                if let Ok(t) = e.unescape() {
                    current_p.push_str(&t);
                }
            }
            Ok(Event::Eof) => break,
            Err(_) => break,
            _ => {}
        }
        buf.clear();
    }
    if !current_p.is_empty() {
        out.push(current_p);
    }
    out
}

fn read_docx(data: &[u8]) -> Result<String, String> {
    let mut zip = ZipArchive::new(Cursor::new(data))
        .map_err(|_| "文件读不了，可能已损坏（BadZipFile）".to_string())?;
    let xml = read_zip_entry(&mut zip, "word/document.xml")?;
    let lines = extract_xml_t_texts(&xml, true);
    Ok(lines.join("\n"))
}

fn read_pptx(data: &[u8]) -> Result<(String, usize), String> {
    let mut zip = ZipArchive::new(Cursor::new(data))
        .map_err(|_| "文件读不了，可能已损坏（BadZipFile）".to_string())?;
    let re = Regex::new(r"^ppt/slides/slide(\d+)\.xml$").unwrap();
    let mut slides: Vec<(usize, String)> = Vec::new();
    for i in 0..zip.len() {
        if let Ok(f) = zip.by_index(i) {
            let name = f.name().to_string();
            if let Some(caps) = re.captures(&name) {
                if let Ok(num) = caps[1].parse::<usize>() {
                    slides.push((num, name));
                }
            }
        }
    }
    slides.sort_by_key(|(n, _)| *n);
    let total = slides.len();
    let mut out = Vec::new();
    for (idx, (_, name)) in slides.into_iter().enumerate() {
        let xml = read_zip_entry(&mut zip, &name)?;
        let paragraphs: Vec<String> = extract_xml_t_texts(&xml, true)
            .into_iter()
            .filter(|p| !p.trim().is_empty())
            .collect();
        out.push(format!("【第 {} 页】\n{}", idx + 1, paragraphs.join("\n")));
    }
    Ok((out.join("\n\n"), total))
}

fn read_xlsx(data: &[u8]) -> Result<String, String> {
    let mut zip = ZipArchive::new(Cursor::new(data))
        .map_err(|_| "文件读不了，可能已损坏（BadZipFile）".to_string())?;

    let mut shared: Vec<String> = Vec::new();
    if let Ok(ss_xml) = read_zip_entry(&mut zip, "xl/sharedStrings.xml") {
        let mut reader = Reader::from_str(&ss_xml);
        let mut in_si = false;
        let mut in_t = false;
        let mut cur = String::new();
        let mut buf = Vec::new();
        loop {
            match reader.read_event_into(&mut buf) {
                Ok(Event::Start(e)) => {
                    let n = local_name(e.name().as_ref());
                    if n == "si" {
                        in_si = true;
                        cur.clear();
                    } else if in_si && n == "t" {
                        in_t = true;
                    }
                }
                Ok(Event::End(e)) => {
                    let n = local_name(e.name().as_ref());
                    if n == "t" {
                        in_t = false;
                    } else if n == "si" {
                        in_si = false;
                        shared.push(std::mem::take(&mut cur));
                    }
                }
                Ok(Event::Text(e)) if in_t => {
                    if let Ok(t) = e.unescape() {
                        cur.push_str(&t);
                    }
                }
                Ok(Event::Eof) => break,
                Err(_) => break,
                _ => {}
            }
            buf.clear();
        }
    }

    let mut rels: HashMap<String, String> = HashMap::new();
    if let Ok(rels_xml) = read_zip_entry(&mut zip, "xl/_rels/workbook.xml.rels") {
        let mut reader = Reader::from_str(&rels_xml);
        let mut buf = Vec::new();
        loop {
            match reader.read_event_into(&mut buf) {
                Ok(Event::Empty(e)) | Ok(Event::Start(e)) => {
                    if local_name(e.name().as_ref()) == "Relationship" {
                        let mut id = None;
                        let mut target = None;
                        for attr in e.attributes().flatten() {
                            let k = local_name(attr.key.as_ref());
                            let v = String::from_utf8_lossy(&attr.value).to_string();
                            if k == "Id" {
                                id = Some(v);
                            } else if k == "Target" {
                                target = Some(v);
                            }
                        }
                        if let (Some(i), Some(t)) = (id, target) {
                            rels.insert(i, t);
                        }
                    }
                }
                Ok(Event::Eof) => break,
                Err(_) => break,
                _ => {}
            }
            buf.clear();
        }
    }

    let wb_xml = read_zip_entry(&mut zip, "xl/workbook.xml")?;
    let mut sheets: Vec<(String, String)> = Vec::new();
    {
        let mut reader = Reader::from_str(&wb_xml);
        let mut buf = Vec::new();
        loop {
            match reader.read_event_into(&mut buf) {
                Ok(Event::Empty(e)) | Ok(Event::Start(e)) => {
                    if local_name(e.name().as_ref()) == "sheet" {
                        let mut name = String::new();
                        let mut rid = String::new();
                        for attr in e.attributes().flatten() {
                            let k = local_name(attr.key.as_ref());
                            let v = String::from_utf8_lossy(&attr.value).to_string();
                            if k == "name" {
                                name = v;
                            } else if k == "id" {
                                rid = v;
                            }
                        }
                        if let Some(target) = rels.get(&rid) {
                            let clean = target.trim_start_matches('/');
                            let path = if clean.starts_with("xl/") {
                                clean.to_string()
                            } else {
                                format!("xl/{clean}")
                            };
                            sheets.push((name, path));
                        }
                    }
                }
                Ok(Event::Eof) => break,
                Err(_) => break,
                _ => {}
            }
            buf.clear();
        }
    }

    let mut out = Vec::new();
    for (sheet_name, path) in sheets {
        let sheet_xml = read_zip_entry(&mut zip, &path)?;
        let mut reader = Reader::from_str(&sheet_xml);
        let mut buf = Vec::new();
        let mut rows_out = Vec::new();
        let mut cur_cells: HashMap<usize, String> = HashMap::new();
        let mut cell_col: usize = 0;
        let mut cell_type = String::new();
        let mut in_v = false;
        let mut in_t = false;
        let mut cell_buf = String::new();

        loop {
            match reader.read_event_into(&mut buf) {
                Ok(Event::Start(e)) => {
                    let n = local_name(e.name().as_ref());
                    if n == "row" {
                        cur_cells.clear();
                    } else if n == "c" {
                        cell_type.clear();
                        cell_buf.clear();
                        cell_col = 0;
                        for attr in e.attributes().flatten() {
                            let k = local_name(attr.key.as_ref());
                            let v = String::from_utf8_lossy(&attr.value).to_string();
                            if k == "t" {
                                cell_type = v;
                            } else if k == "r" {
                                cell_col = col_index(&v);
                            }
                        }
                    } else if n == "v" {
                        in_v = true;
                        cell_buf.clear();
                    } else if n == "t" && cell_type == "inlineStr" {
                        in_t = true;
                    }
                }
                Ok(Event::End(e)) => {
                    let n = local_name(e.name().as_ref());
                    if n == "v" {
                        in_v = false;
                    } else if n == "t" {
                        in_t = false;
                    } else if n == "c" {
                        let val = if cell_type == "s" {
                            cell_buf
                                .trim()
                                .parse::<usize>()
                                .ok()
                                .and_then(|idx| shared.get(idx).cloned())
                                .unwrap_or_default()
                        } else {
                            cell_buf.clone()
                        };
                        if !val.is_empty() {
                            cur_cells.insert(cell_col, val);
                        }
                    } else if n == "row" && !cur_cells.is_empty() {
                        let max_col = *cur_cells.keys().max().unwrap_or(&0);
                        let line: Vec<String> = (0..=max_col)
                            .map(|i| cur_cells.get(&i).cloned().unwrap_or_default())
                            .collect();
                        rows_out.push(format!("| {} |", line.join(" | ")));
                    }
                }
                Ok(Event::Text(e)) if in_v || in_t => {
                    if let Ok(t) = e.unescape() {
                        cell_buf.push_str(&t);
                    }
                }
                Ok(Event::Eof) => break,
                Err(_) => break,
                _ => {}
            }
            buf.clear();
        }
        out.push(format!("【工作表 {sheet_name}】\n{}", rows_out.join("\n")));
    }

    Ok(out.join("\n\n"))
}

fn col_index(cell_ref: &str) -> usize {
    let mut n: usize = 0;
    for b in cell_ref.bytes() {
        if b.is_ascii_uppercase() {
            n = n * 26 + (b - b'A' + 1) as usize;
        } else {
            break;
        }
    }
    n.saturating_sub(1)
}
