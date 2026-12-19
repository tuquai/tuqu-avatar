use futures_util::StreamExt;
use serde_json::{Value, json};
use std::env;
use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use crate::state::AppState;

pub const ANCHOR_TEXT: &str = "大家好，欢迎来到直播间，喜欢主播的朋友点点关注哦。";
pub const TARGET_SAMPLE_RATE: u32 = 16000;

const BUILTIN_VOXCPM_URL: &str = "http://127.0.0.1:18808";

/// The settings page's address, else VOXCPM_URL, else the built-in local port. The address in
/// use comes from `SettingsStore::voxcpm_url`; the calls below take it as `base`.
pub fn pick_voxcpm_url(from_settings: Option<&str>, from_env: Option<String>) -> String {
    from_settings
        .map(str::to_string)
        .or(from_env)
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| BUILTIN_VOXCPM_URL.to_string())
        .trim()
        .trim_end_matches('/')
        .to_string()
}

/// What is used while the settings page leaves the address empty.
pub fn default_voxcpm_url() -> String {
    pick_voxcpm_url(None, env::var("VOXCPM_URL").ok())
}

pub async fn add_voice(
    base: &str,
    audio_bytes: Vec<u8>,
    filename: String,
    content_type: String,
    name: String,
) -> Result<Value, String> {
    add_voice_reference(base, audio_bytes, filename, content_type, name, None).await
}

pub async fn add_voice_reference(
    base: &str,
    audio_bytes: Vec<u8>,
    filename: String,
    content_type: String,
    name: String,
    reference_text: Option<&str>,
) -> Result<Value, String> {
    let url = format!("{base}/api/voices");
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(180))
        .build()
        .map_err(|e| format!("http client error: {e}"))?;

    let part = reqwest::multipart::Part::bytes(audio_bytes)
        .file_name(if filename.is_empty() {
            "audio.wav".to_string()
        } else {
            filename
        })
        .mime_str(if content_type.is_empty() {
            "application/octet-stream"
        } else {
            &content_type
        })
        .map_err(|e| format!("invalid content-type: {e}"))?;

    let form = reqwest::multipart::Form::new().text("name", name).part("reference_audio", part);
    let form = match reference_text {
        Some(text) => form.text("reference_text", text.to_owned()),
        None => form.text("auto_transcribe", "true"),
    };

    let resp = client
        .post(&url)
        .multipart(form)
        .send()
        .await
        .map_err(|e| format!("voxcpm-tts unreachable: {e}"))?;
    let status = resp.status();
    let body = resp.json::<Value>().await.unwrap_or_else(|_| json!({}));
    if status.as_u16() != 200 {
        let detail = body.get("detail").cloned().unwrap_or(body);
        return Err(format!("voxcpm: {detail}"));
    }
    Ok(body)
}

pub async fn design_voice_wav(base: &str, text: &str, description: &str, seed: u32) -> Result<Vec<u8>, String> {
    let response = reqwest::Client::builder().timeout(Duration::from_secs(180)).build()
        .map_err(|e| e.to_string())?.post(format!("{base}/api/voice-design"))
        .form(&[("text", text), ("description", description), ("seed", &seed.to_string())])
        .send().await.map_err(|e| format!("voxcpm-tts unreachable: {e}"))?;
    let status = response.status();
    let body = response.bytes().await.map_err(|e| e.to_string())?;
    if !status.is_success() {
        let detail = String::from_utf8_lossy(&body);
        return Err(format!("voxcpm 没有设计出声音（{status}）：{}", detail.chars().take(200).collect::<String>()));
    }
    if !body.starts_with(b"RIFF") || body.get(8..12) != Some(b"WAVE") {
        return Err("voxcpm 返回的候选声音不是 WAV".into());
    }
    Ok(body.to_vec())
}

/// A designed voice speaking `text` with `seed`, whole, as a playable WAV. It goes through the
/// stream endpoint because /api/voices/from-design keeps a voice the same way: the voice heard here
/// is the voice kept. The stream's header leaves the sizes open; they are filled in.
pub async fn design_sample_wav(base: &str, text: &str, description: &str, seed: u32) -> Result<Vec<u8>, String> {
    let response = reqwest::Client::builder().timeout(Duration::from_secs(180)).build()
        .map_err(|e| e.to_string())?.post(format!("{base}/api/voice-design/stream"))
        .form(&[("text", text), ("description", description), ("seed", &seed.to_string())])
        .send().await.map_err(|e| format!("voxcpm-tts unreachable: {e}"))?;
    let status = response.status();
    let body = response.bytes().await.map_err(|e| e.to_string())?;
    if !status.is_success() {
        let detail = String::from_utf8_lossy(&body);
        return Err(format!("voxcpm 没有设计出声音（{status}）：{}", detail.chars().take(200).collect::<String>()));
    }
    close_wav(body.to_vec())
}

/// A 44-byte-header PCM WAV with its RIFF and data sizes set from its length.
pub fn close_wav(mut wav: Vec<u8>) -> Result<Vec<u8>, String> {
    if wav.len() < 44 || &wav[..4] != b"RIFF" || &wav[8..12] != b"WAVE" || &wav[36..40] != b"data" {
        return Err("voxcpm 返回的试听声音不是 WAV".into());
    }
    let riff = u32::try_from(wav.len() - 8).map_err(|_| "试听声音太长")?;
    wav[4..8].copy_from_slice(&riff.to_le_bytes());
    wav[40..44].copy_from_slice(&(riff - 36).to_le_bytes());
    Ok(wav)
}

/// Removes a saved voice from the library; one already gone counts as removed.
pub async fn delete_voice(base: &str, voice_id: &str) -> Result<(), String> {
    let id: String = utf8_percent_encode_path(voice_id);
    let response = reqwest::Client::builder().timeout(Duration::from_secs(30)).build()
        .map_err(|e| e.to_string())?.delete(format!("{base}/api/voices/{id}"))
        .send().await.map_err(|e| format!("voxcpm-tts unreachable: {e}"))?;
    match response.status().as_u16() {
        200..=299 | 404 => Ok(()),
        code => Err(format!("voxcpm 没有删掉音色（{code}）")),
    }
}

fn utf8_percent_encode_path(s: &str) -> String {
    percent_encoding::utf8_percent_encode(s, percent_encoding::NON_ALPHANUMERIC).to_string()
}

pub async fn lock_designed_voice(
    base: &str,
    seed: i64,
    description: &str,
    text: &str,
    name: Option<&str>,
) -> Result<Value, String> {
    if seed < 0 {
        return Err("seed 不能是负数".to_string());
    }
    let url = format!("{base}/api/voices/from-design");
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(180))
        .build()
        .map_err(|e| format!("http client error: {e}"))?;

    let use_text = if text.trim().is_empty() {
        ANCHOR_TEXT
    } else {
        text.trim()
    };
    let mut form = vec![
        ("text", use_text.to_string()),
        ("description", description.trim().to_string()),
        ("seed", seed.to_string()),
    ];
    if let Some(n) = name.map(str::trim).filter(|s| !s.is_empty()) {
        form.push(("name", n.to_string()));
    }

    let resp = client
        .post(&url)
        .form(&form)
        .send()
        .await
        .map_err(|e| format!("voxcpm-tts unreachable: {e}"))?;
    let status = resp.status();
    let body = resp.json::<Value>().await.unwrap_or_else(|_| json!({}));
    if status.as_u16() != 200 {
        let detail = body.get("detail").cloned().unwrap_or(body);
        return Err(format!("voxcpm: {detail}"));
    }
    Ok(body)
}

#[derive(Debug, Clone)]
pub struct SynthResult {
    pub pcm_16k: Vec<f32>,
    pub seed: Option<i64>,
}

pub fn resample_linear(input: &[f32], src_sr: u32, dst_sr: u32) -> Vec<f32> {
    if input.is_empty() || src_sr == 0 || dst_sr == 0 {
        return Vec::new();
    }
    if src_sr == dst_sr {
        return input.to_vec();
    }
    let out_len = ((input.len() as u64 * dst_sr as u64) / src_sr as u64) as usize;
    if out_len == 0 {
        return Vec::new();
    }
    let ratio = src_sr as f64 / dst_sr as f64;
    let mut out = Vec::with_capacity(out_len);
    for i in 0..out_len {
        let pos = i as f64 * ratio;
        let idx = pos.floor() as usize;
        let frac = (pos - idx as f64) as f32;
        let a = input.get(idx).copied().unwrap_or(0.0);
        let b = input.get(idx + 1).copied().unwrap_or(a);
        out.push(a + (b - a) * frac);
    }
    out
}

pub fn s16le_to_f32(bytes: &[u8]) -> Vec<f32> {
    let n = bytes.len() / 2;
    let mut out = Vec::with_capacity(n);
    for i in 0..n {
        let s = i16::from_le_bytes([bytes[2 * i], bytes[2 * i + 1]]);
        out.push(s as f32 / 32768.0);
    }
    out
}

pub fn f32_to_s16le(samples: &[f32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(samples.len() * 2);
    for &s in samples {
        let clamped = (s * 32767.0).clamp(-32768.0, 32767.0) as i16;
        out.extend_from_slice(&clamped.to_le_bytes());
    }
    out
}

/// Write 1D float32 little-endian NumPy .npy v1.0 file (100% compatible with numpy.load).
pub fn write_npy_f32(path: &Path, samples: &[f32]) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let header_dict = format!(
        "{{'descr': '<f4', 'fortran_order': False, 'shape': ({},), }}",
        samples.len()
    );
    let preamble_len = 10; // magic(6) + version(2) + header_len(2)
    let raw_len = header_dict.len() + 1; // + '\n'
    let pad = (64 - ((preamble_len + raw_len) % 64)) % 64;
    let total_header_len = raw_len + pad;

    let mut buf = Vec::with_capacity(preamble_len + total_header_len + samples.len() * 4);
    buf.extend_from_slice(b"\x93NUMPY");
    buf.push(1);
    buf.push(0);
    buf.extend_from_slice(&(total_header_len as u16).to_le_bytes());
    buf.extend_from_slice(header_dict.as_bytes());
    for _ in 0..pad {
        buf.push(b' ');
    }
    buf.push(b'\n');
    for &s in samples {
        buf.extend_from_slice(&s.to_le_bytes());
    }
    let tmp = path.with_extension("npy.tmp");
    fs::write(&tmp, &buf).map_err(|e| e.to_string())?;
    fs::rename(&tmp, path).map_err(|e| e.to_string())?;
    Ok(())
}

pub fn read_npy_f32(path: &Path) -> Option<Vec<f32>> {
    let bytes = fs::read(path).ok()?;
    if bytes.len() < 10 || &bytes[0..6] != b"\x93NUMPY" {
        return None;
    }
    let major = bytes[6];
    let (hdr_len, data_start) = if major == 1 {
        let len = u16::from_le_bytes([bytes[8], bytes[9]]) as usize;
        (len, 10 + len)
    } else if major == 2 && bytes.len() >= 12 {
        let len = u32::from_le_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]) as usize;
        (len, 12 + len)
    } else {
        return None;
    };
    let _ = hdr_len;
    if data_start > bytes.len() {
        return None;
    }
    let data = &bytes[data_start..];
    let n = data.len() / 4;
    let mut out = Vec::with_capacity(n);
    for i in 0..n {
        out.push(f32::from_le_bytes([
            data[4 * i],
            data[4 * i + 1],
            data[4 * i + 2],
            data[4 * i + 3],
        ]));
    }
    Some(out)
}

/// Opens a VoxCPM2 stream: a saved voice when `voice_id` is set, else a voice designed from
/// `description`. `style` (how to say it, e.g. "开心地") goes with a saved voice only: a designed
/// voice is all description already. Returns the response with its sample rate and seed.
async fn open_voxcpm2(
    base: &str,
    text: &str,
    voice_id: Option<&str>,
    description: Option<&str>,
    seed: Option<i64>,
    style: Option<&str>,
) -> Result<(reqwest::Response, u32, Option<i64>), String> {
    let (url, mut form) = if let Some(vid) = voice_id.filter(|s| !s.trim().is_empty()) {
        (
            format!("{base}/api/voice-clone/stream"),
            vec![("target_text", text.to_string()), ("voice_id", vid.to_string())]
                .into_iter()
                .chain(style.filter(|s| !s.trim().is_empty()).map(|s| ("style_prompt", s.trim().to_string())))
                .collect(),
        )
    } else {
        (
            format!("{base}/api/voice-design/stream"),
            vec![
                ("text", text.to_string()),
                ("description", description.unwrap_or("").to_string()),
            ],
        )
    };
    if let Some(s) = seed {
        form.push(("seed", s.to_string()));
    }

    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(120))
        .build()
        .map_err(|e| format!("http client error: {e}"))?;
    let resp = client
        .post(&url)
        .form(&form)
        .send()
        .await
        .map_err(|e| format!("voxcpm stream error: {e}"))?;
    if !resp.status().is_success() {
        let code = resp.status().as_u16();
        let body = resp.text().await.unwrap_or_default();
        return Err(format!("voxcpm HTTP {code}: {body}"));
    }
    let sr = resp
        .headers()
        .get("x-sample-rate")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse::<u32>().ok())
        .unwrap_or(48000);
    let out_seed = resp
        .headers()
        .get("x-seed")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse::<i64>().ok());
    Ok((resp, sr, out_seed))
}

/// Turns VoxCPM's streamed WAV (a 44-byte header, then s16le samples) into samples as the bytes
/// come, wherever the pieces are cut.
#[derive(Default)]
pub struct WavPcmDecoder {
    header_seen: usize,
    odd: Option<u8>,
}

impl WavPcmDecoder {
    pub fn push(&mut self, mut bytes: &[u8]) -> Vec<f32> {
        let skip = (44 - self.header_seen).min(bytes.len());
        self.header_seen += skip;
        bytes = &bytes[skip..];
        let mut out = Vec::with_capacity(bytes.len() / 2 + 1);
        if let (Some(low), Some((&high, rest))) = (self.odd, bytes.split_first()) {
            out.push(i16::from_le_bytes([low, high]) as f32 / 32768.0);
            self.odd = None;
            bytes = rest;
        }
        out.extend(s16le_to_f32(bytes));
        if bytes.len() % 2 == 1 {
            self.odd = bytes.last().copied();
        }
        out
    }
}

/// `resample_linear` over input that arrives in pieces: the same samples come out, each as soon
/// as the input it needs is there.
pub struct StreamResampler {
    src_sr: u32,
    dst_sr: u32,
    input: Vec<f32>,
    dropped: usize, // input samples no longer kept, before `input[0]`
    next: usize,    // the next output sample
}

impl StreamResampler {
    pub fn new(src_sr: u32, dst_sr: u32) -> Self {
        Self { src_sr, dst_sr, input: Vec::new(), dropped: 0, next: 0 }
    }

    pub fn push(&mut self, piece: &[f32]) -> Vec<f32> {
        self.input.extend_from_slice(piece);
        self.emit(false)
    }

    pub fn finish(&mut self) -> Vec<f32> {
        self.emit(true)
    }

    fn emit(&mut self, end: bool) -> Vec<f32> {
        if self.src_sr == 0 || self.dst_sr == 0 {
            return Vec::new();
        }
        if self.src_sr == self.dst_sr {
            self.dropped += self.input.len();
            return std::mem::take(&mut self.input);
        }
        let total = self.dropped + self.input.len();
        let limit = ((total as u64 * self.dst_sr as u64) / self.src_sr as u64) as usize;
        let ratio = self.src_sr as f64 / self.dst_sr as f64;
        let mut out = Vec::new();
        while self.next < limit {
            let pos = self.next as f64 * ratio;
            let idx = pos.floor() as usize;
            if !end && idx + 1 >= total {
                break; // the sample after it is still to come
            }
            let frac = (pos - idx as f64) as f32;
            let a = self.input.get(idx - self.dropped).copied().unwrap_or(0.0);
            let b = self.input.get(idx + 1 - self.dropped).copied().unwrap_or(a);
            out.push(a + (b - a) * frac);
            self.next += 1;
        }
        let keep_from = ((self.next as f64 * ratio).floor() as usize).min(total);
        if keep_from > self.dropped {
            self.input.drain(..keep_from - self.dropped);
            self.dropped = keep_from;
        }
        out
    }
}

/// Streams a VoxCPM2 sentence as 16 kHz pieces: the speech can start playing at the first piece.
/// `done` resolves when the whole sentence has come (or the stream broke off), so the next
/// sentence's synthesis can wait for it instead of competing for the GPU.
pub struct StreamedSynth {
    pub source: crate::services::playback::SpeechSource,
    pub seed: Option<i64>,
    pub done: tokio::sync::oneshot::Receiver<()>,
}

pub async fn stream_voxcpm2(
    base: &str,
    text: &str,
    voice_id: Option<&str>,
    description: Option<&str>,
    seed: Option<i64>,
    style: Option<&str>,
) -> Result<StreamedSynth, String> {
    let (resp, sr, out_seed) = open_voxcpm2(base, text, voice_id, description, seed, style).await?;
    let (tx, source) = crate::services::playback::SpeechSource::channel();
    let (finished, done) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        let mut decoder = WavPcmDecoder::default();
        let mut resampler = StreamResampler::new(sr, TARGET_SAMPLE_RATE);
        let mut stream = resp.bytes_stream();
        while let Some(chunk) = stream.next().await {
            match chunk {
                Ok(bytes) => {
                    let pcm = resampler.push(&decoder.push(&bytes));
                    // the listener left (the reply was interrupted): stop reading the stream
                    if !pcm.is_empty() && tx.send(pcm).is_err() {
                        return;
                    }
                }
                Err(err) => {
                    tracing::warn!("VoxCPM stream broke off: {}", err.without_url());
                    break;
                }
            }
        }
        let _ = tx.send(resampler.finish());
        let _ = finished.send(());
    });
    Ok(StreamedSynth { source, seed: out_seed, done })
}

pub async fn synthesize_voxcpm2(
    base: &str,
    text: &str,
    voice_id: Option<&str>,
    description: Option<&str>,
    seed: Option<i64>,
) -> Result<SynthResult, String> {
    let (resp, sr, out_seed) = open_voxcpm2(base, text, voice_id, description, seed, None).await?;
    let mut decoder = WavPcmDecoder::default();
    let mut resampler = StreamResampler::new(sr, TARGET_SAMPLE_RATE);
    let mut pcm_16k = Vec::new();
    let mut stream = resp.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let bytes = chunk.map_err(|e| format!("voxcpm stream read error: {}", e.without_url()))?;
        pcm_16k.extend(resampler.push(&decoder.push(&bytes)));
    }
    pcm_16k.extend(resampler.finish());
    Ok(SynthResult {
        pcm_16k,
        seed: out_seed,
    })
}

pub fn start_fill_phrases(
    state: Arc<AppState>,
    avatar: &str,
    engine: &str,
    voice_id: &str,
) -> Result<bool, String> {
    if engine != "voxcpm2" || voice_id.trim().is_empty() {
        return Err("the pool needs a saved VoxCPM voice".to_string());
    }
    let lines = state.phrases.spoken_lines(avatar)?;
    let total = lines.len();
    if !state.phrases.try_start_fill(engine, voice_id, total) {
        return Ok(false);
    }

    let eng = engine.to_string();
    let vid = voice_id.to_string();
    let base = state.settings.voxcpm_url();
    tokio::spawn(async move {
        let mut done = 0;
        let mut failed = 0;
        for line in lines {
            let status = if state.phrases.phrase_audio_ready(&eng, &vid, &line) {
                Ok(())
            } else {
                while state.sessions.any_speaking() {
                    tokio::time::sleep(Duration::from_millis(250)).await;
                }
                async {
                    let result = synthesize_voxcpm2(&base, &line, Some(&vid), None, None).await?;
                    if result.pcm_16k.is_empty() {
                        return Err("没有合成出音频".into());
                    }
                    let path = state.phrases.phrase_audio_path(&eng, &vid, &line);
                    write_npy_f32(&path, &result.pcm_16k)
                }.await
            };
            match status {
                Ok(()) => done += 1,
                Err(error) => {
                    failed += 1;
                    tracing::warn!(%error, voice_id = %vid, "phrase synthesis failed");
                }
            }
            state.phrases.set_progress(&eng, &vid, json!({
                "done": done, "total": total, "failed": failed, "running": true
            }));
        }
        state.phrases.set_progress(&eng, &vid, json!({
            "done": done, "total": total, "failed": failed, "running": false
        }));
    });
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_streamed_wav_gets_its_sizes() {
        let mut wav = b"RIFF\xff\xff\xff\xffWAVEfmt ".to_vec();
        wav.extend_from_slice(&[16, 0, 0, 0, 1, 0, 1, 0, 0x80, 0x3e, 0, 0, 0, 0x7d, 0, 0, 2, 0, 16, 0]);
        wav.extend_from_slice(b"data\xff\xff\xff\xff");
        wav.extend_from_slice(&[0u8; 100]);
        let closed = close_wav(wav).unwrap();
        assert_eq!(u32::from_le_bytes(closed[4..8].try_into().unwrap()), 136);
        assert_eq!(u32::from_le_bytes(closed[40..44].try_into().unwrap()), 100);
        assert!(close_wav(b"not a wav".to_vec()).is_err());
    }
}
