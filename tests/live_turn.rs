//! A viewer's chat turn against mock upstreams: what the chat model is told and shown.

use axum::{Form, Json, Router, extract::State, http::HeaderMap, response::IntoResponse, routing::post};
use std::collections::HashMap;
use serde_json::{Value, json};
use std::fs;
use std::path::Path;
use std::sync::{Arc, Mutex};
use tempfile::TempDir;
use tokio::net::TcpListener;

use digital_avatar_rust::config::{AppConfig, Paths};
use digital_avatar_rust::services::chat::{TurnOptions, run_echo_turn, run_llm_turn};
use digital_avatar_rust::services::playback::SessionMedia;
use digital_avatar_rust::services::tuqu::WorkMaterial;
use digital_avatar_rust::session::SessionOpt;
use digital_avatar_rust::state::AppState;

static ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

const PICTURE_SEEN: &str = "一只橘猫趴在沙发上";

#[derive(Default)]
struct Upstream {
    chat_requests: Mutex<Vec<Value>>,
    vision_fails: std::sync::atomic::AtomicBool,
    /// The chat model's reply; "好的。" when unset.
    reply: Mutex<Option<String>>,
    /// What happened, in order: "synth:<text>" when a sentence's speech is asked for,
    /// "llm:end" when a streamed reply has been written.
    timeline: Mutex<Vec<String>>,
    /// Asked to stream, the chat model writes its reply 4 characters at a time, 60 ms apart.
    streams: std::sync::atomic::AtomicBool,
    /// Each sentence VoxCPM was asked to speak, with the style_prompt it came with.
    styles: Mutex<Vec<(String, Option<String>)>>,
}

impl Upstream {
    /// Requests the chat role's model got (the vision role's are left out).
    fn chat_bodies(&self) -> Vec<Value> {
        self.chat_requests.lock().unwrap().iter()
            .filter(|b| b["model"] == "chat-model").cloned().collect()
    }
}

fn wav_16k(ms: usize) -> Vec<u8> {
    let samples = 16 * ms;
    let mut wav = Vec::new();
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&((36 + samples * 2) as u32).to_le_bytes());
    wav.extend_from_slice(b"WAVEfmt ");
    wav.extend_from_slice(&16u32.to_le_bytes());
    wav.extend_from_slice(&1u16.to_le_bytes());
    wav.extend_from_slice(&1u16.to_le_bytes());
    wav.extend_from_slice(&16000u32.to_le_bytes());
    wav.extend_from_slice(&32000u32.to_le_bytes());
    wav.extend_from_slice(&2u16.to_le_bytes());
    wav.extend_from_slice(&16u16.to_le_bytes());
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&((samples * 2) as u32).to_le_bytes());
    for i in 0..samples {
        let v = ((i as f32 * 0.05).sin() * 8000.0) as i16;
        wav.extend_from_slice(&v.to_le_bytes());
    }
    wav
}

fn body_streams(u: &Upstream) -> bool {
    u.streams.load(std::sync::atomic::Ordering::SeqCst)
}

/// The reply as a Chat Completions event stream; "llm:end" goes on the timeline after its last piece.
fn streamed(u: Arc<Upstream>, reply: String) -> axum::response::Response {
    let chars: Vec<char> = reply.chars().collect();
    let pieces: Vec<String> = chars.chunks(4).map(|c| c.iter().collect()).collect();
    let events = futures_util::stream::unfold((pieces.into_iter(), u), |(mut pieces, u)| async move {
        tokio::time::sleep(std::time::Duration::from_millis(60)).await;
        let line = match pieces.next() {
            Some(piece) => json!({"choices": [{"delta": {"content": piece}}]}).to_string(),
            None if u.timeline.lock().unwrap().last().is_some_and(|e| e == "llm:end") => return None,
            None => {
                u.timeline.lock().unwrap().push("llm:end".into());
                "[DONE]".into()
            }
        };
        Some((Ok::<_, std::io::Error>(format!("data: {line}\n\n")), (pieces, u)))
    });
    axum::response::Response::builder()
        .header("content-type", "text/event-stream")
        .body(axum::body::Body::from_stream(events))
        .unwrap()
}

async fn spawn_upstream() -> (String, Arc<Upstream>) {
    let upstream = Arc::new(Upstream::default());
    let router = Router::new()
        .route("/v1/chat/completions", post(
            |State(u): State<Arc<Upstream>>, Json(body): Json<Value>| async move {
                let vision = body["model"] == "vision-model";
                u.chat_requests.lock().unwrap().push(body);
                if vision && u.vision_fails.load(std::sync::atomic::Ordering::SeqCst) {
                    return (axum::http::StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error": "down"}))).into_response();
                }
                let reply = u.reply.lock().unwrap().clone().unwrap_or_else(|| "好的。".into());
                if !vision && body_streams(&u) {
                    return streamed(u.clone(), reply);
                }
                let content = if vision { PICTURE_SEEN.to_string() } else { reply };
                (axum::http::StatusCode::OK, Json(json!({
                    "choices": [{"finish_reason": "stop", "message": {"role": "assistant", "content": content}}]
                }))).into_response()
            }))
        .route("/api/voice-clone/stream", post(
            |State(u): State<Arc<Upstream>>, Form(form): Form<HashMap<String, String>>| async move {
                let text = form.get("target_text").cloned().unwrap_or_default();
                u.timeline.lock().unwrap().push(format!("synth:{text}"));
                u.styles.lock().unwrap().push((text, form.get("style_prompt").cloned()));
                let mut headers = HeaderMap::new();
                headers.insert("x-sample-rate", "16000".parse().unwrap());
                (headers, wav_16k(400))
            }))
        .with_state(upstream.clone());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    (url, upstream)
}

fn repo(root: &Path) {
    let lt = root.join("LiveTalking");
    let avatar = lt.join("data/avatars/test_host");
    fs::create_dir_all(avatar.join("full_imgs")).unwrap();
    fs::create_dir_all(lt.join("web")).unwrap();
    fs::create_dir_all(root.join("data")).unwrap();
    fs::create_dir_all(root.join("tools")).unwrap();
    use sha2::{Digest, Sha256};
    let host = root.join("motion/test_host");
    fs::create_dir_all(&host).unwrap();
    fs::write(host.join("reference.png"), b"verified").unwrap();
    fs::write(host.join("tuqu-origin.sha256"), hex::encode(Sha256::digest(b"verified"))).unwrap();
    for idx in 0..3u8 {
        image::RgbImage::from_pixel(16, 16, image::Rgb([40 * idx, 80, 120]))
            .save(avatar.join("full_imgs").join(format!("{idx:08}.png"))).unwrap();
    }
    fs::write(avatar.join("persona.json"), json!({"name": "测试主播"}).to_string()).unwrap();
    fs::create_dir_all(lt.join("avatars")).unwrap();
    fs::write(lt.join("avatars/moods.json"), json!({"moods": {
        "neutral": {"label": "自然", "kind": "idle", "color": "#888", "describe": "自然", "prompts": ["自然"]},
        "heart": {"label": "比心", "kind": "action", "color": "#e57", "describe": "双手比心", "prompts": ["比心"]},
        "happy": {"label": "开心", "kind": "speech", "color": "#fc3", "describe": "开心", "prompts": ["开心"],
                  "voice": "开心地，语调上扬"},
        "shy": {"label": "害羞", "kind": "speech", "color": "#f783ac", "describe": "害羞：被夸奖、不好意思",
                "prompts": ["害羞"], "voice": "害羞地，声音轻柔，略带迟疑"},
        "daze": {"label": "发呆", "kind": "idle", "color": "#999", "describe": "发呆", "prompts": ["发呆"]}
    }}).to_string()).unwrap();
    mood_host(root);
    packaged_host(root);
}

/// Bright blue, as BGR: the frames of mood_host's neutral clip.
const NEUTRAL_BGR: [u8; 3] = [200, 0, 0];
/// Bright red, as BGR: the frames of mood_host's happy clip.
const HAPPY_BGR: [u8; 3] = [0, 0, 200];

/// An avatar with a neutral clip (frames 0..4, blue), a happy clip (4..8, red) and a daze clip
/// that is only played in silence (8..10).
fn mood_host(root: &Path) {
    let avatar = root.join("LiveTalking/data/avatars/mood_host");
    fs::create_dir_all(avatar.join("full_imgs")).unwrap();
    for idx in 0..10u32 {
        let rgb = match idx { 0..4 => [0, 0, 200], 4..8 => [200, 0, 0], _ => [90, 90, 90] };
        image::RgbImage::from_pixel(16, 16, image::Rgb(rgb))
            .save(avatar.join("full_imgs").join(format!("{idx:08}.png"))).unwrap();
    }
    fs::write(avatar.join("clips.json"), json!([
        {"name": "neutral_1", "emotion": "neutral", "start": 0, "end": 4, "idle": true, "speech": true},
        {"name": "happy_1", "emotion": "happy", "start": 4, "end": 8, "idle": false, "speech": true},
        {"name": "daze_1", "emotion": "daze", "start": 8, "end": 10, "idle": true, "speech": false}
    ]).to_string()).unwrap();
    fs::write(avatar.join("persona.json"), json!({"name": "情绪主播"}).to_string()).unwrap();
}

async fn setup(chat_and_vision_same: bool) -> (TempDir, Arc<AppState>, Arc<Upstream>) {
    let (url, upstream) = spawn_upstream().await;
    unsafe {
        std::env::set_var("VOXCPM_URL", &url);
        std::env::set_var("LLM_WEB_SEARCH", "0");
        std::env::set_var("CHAT_PHOTO", "1");
        std::env::set_var("CHAT_WORK", "0");
        std::env::set_var("FILLER", "1"); // lead-in words are off unless FILLER=1
    }
    let dir = TempDir::new().unwrap();
    repo(dir.path());
    let paths = Paths::from_repo_root_isolated(dir.path().to_path_buf());
    let mut cfg = AppConfig::default_for_tests(&paths);
    cfg.avatar_id = Some("test_host".into());
    cfg.stun = String::new();
    let state = AppState::new(cfg, paths).unwrap();
    let vision_model = if chat_and_vision_same { "chat-model" } else { "vision-model" };
    state.settings.save(&json!({
        "keys": {"openai": "sk-test", "tuqu": "tuqu-test"},
        "base_urls": {"openai": format!("{url}/v1")},
        "roles": {
            "chat": {"provider": "openai", "model": "chat-model", "thinking": "off"},
            "vision": {"provider": "openai", "model": vision_model, "thinking": "off"}
        }
    })).unwrap();
    (dir, state, upstream)
}

async fn viewer_turn(state: &Arc<AppState>, text: &str, attachments: Vec<WorkMaterial>) {
    turn_events(state, text, attachments, json!({"engine": "voxcpm2", "voice_id": "v1"})).await;
}

/// Runs one viewer turn and returns the SSE events it sent.
async fn turn_events(state: &Arc<AppState>, text: &str, attachments: Vec<WorkMaterial>, tts: Value) -> Vec<Value> {
    let opt = SessionOpt::from_config(&state.config_snapshot(), "", Some("test_host".into()));
    let sid = state.sessions.create_session(opt).unwrap();
    let session = state.sessions.get_session(&sid).unwrap();
    let (_sub, mut rx) = session.subscribe_sse();
    let opts = TurnOptions {
        system_prompt: Some("你是测试主播。".into()),
        tts: Some(tts),
        allow_photos: true,
        attachments,
        ..Default::default()
    };
    run_llm_turn(state.clone(), session, text.into(), opts).await;
    state.sessions.remove_session(&sid);
    let mut events = Vec::new();
    while let Ok(msg) = rx.try_recv() {
        events.push(serde_json::from_str(&msg).unwrap());
    }
    events
}

const FILLER: &str = "嗯，我想想。";

fn filler_audio() -> Vec<f32> {
    (0..8000).map(|i| (i as f32 * 0.1).sin() * 0.5).collect()
}

fn picture(dir: &Path) -> WorkMaterial {
    let path = dir.join("cat.png");
    image::RgbImage::from_pixel(32, 32, image::Rgb([200, 120, 40])).save(&path).unwrap();
    WorkMaterial { id: "a1".into(), kind: "image".into(), name: "cat.png".into(), text: None, path }
}

fn system_prompt(body: &Value) -> String {
    body["messages"][0]["content"].as_str().unwrap_or_default().to_string()
}

fn user_turn(body: &Value) -> Value {
    body["messages"].as_array().unwrap().last().unwrap()["content"].clone()
}

fn text_of(content: &Value) -> String {
    match content {
        Value::String(s) => s.clone(),
        Value::Array(parts) => parts.iter().filter_map(|p| p["text"].as_str()).collect(),
        _ => String::new(),
    }
}

#[tokio::test]
async fn host_is_told_it_can_make_a_joint_photo() {
    let _env = ENV_LOCK.lock().await;
    let (_dir, state, upstream) = setup(false).await;
    viewer_turn(&state, "我们合个影吧", Vec::new()).await;
    let body = upstream.chat_bodies().pop().expect("the chat model was asked");
    assert!(system_prompt(&body).contains("[合影:"), "{}", system_prompt(&body));
}

#[tokio::test]
async fn unverified_host_cannot_offer_or_start_photos() {
    let _env = ENV_LOCK.lock().await;
    let (_dir, state, upstream) = setup(false).await;
    fs::write(state.paths.motion_dir.join("test_host/reference.png"), b"changed").unwrap();
    viewer_turn(&state, "拍张照给我看看", Vec::new()).await;
    let body = upstream.chat_bodies().pop().unwrap();
    assert!(!system_prompt(&body).contains("[拍照:"));
    let opt = SessionOpt::from_config(&state.config_snapshot(), "", Some("test_host".into()));
    let sid = state.sessions.create_session(opt).unwrap();
    let session = state.sessions.get_session(&sid).unwrap();
    assert_eq!(state.photo_desk.request(session, &state.llm(), "test_host", "自拍", "photo"), "off");
}

#[tokio::test]
async fn host_is_told_it_can_take_a_selfie() {
    let _env = ENV_LOCK.lock().await;
    let (_dir, state, upstream) = setup(false).await;
    viewer_turn(&state, "拍张照给我看看", Vec::new()).await;
    let body = upstream.chat_bodies().pop().expect("the chat model was asked");
    assert!(system_prompt(&body).contains("[拍照:"));
}

#[tokio::test]
async fn viewer_picture_is_described_to_a_chat_model_that_is_not_the_vision_model() {
    let _env = ENV_LOCK.lock().await;
    let (dir, state, upstream) = setup(false).await;
    viewer_turn(&state, "看看我发的图", vec![picture(dir.path())]).await;
    let body = upstream.chat_bodies().pop().expect("the chat model was asked");
    assert!(text_of(&user_turn(&body)).contains(PICTURE_SEEN), "{}", user_turn(&body));
}

#[tokio::test]
async fn viewer_picture_goes_inline_when_the_chat_model_is_the_vision_model() {
    let _env = ENV_LOCK.lock().await;
    let (dir, state, upstream) = setup(true).await;
    viewer_turn(&state, "看看我发的图", vec![picture(dir.path())]).await;
    let body = upstream.chat_bodies().pop().expect("the chat model was asked");
    let parts = user_turn(&body);
    let inline = parts.as_array().is_some_and(|p| p.iter().any(|part| part["type"] == "image_url"));
    assert!(inline, "{parts}");
}

#[tokio::test]
async fn unseen_viewer_picture_is_admitted_to_the_chat_model() {
    let _env = ENV_LOCK.lock().await;
    let (dir, state, upstream) = setup(false).await;
    upstream.vision_fails.store(true, std::sync::atomic::Ordering::SeqCst);
    viewer_turn(&state, "看看我发的图", vec![picture(dir.path())]).await;
    let body = upstream.chat_bodies().pop().expect("the chat model was asked");
    assert!(text_of(&user_turn(&body)).contains("这张图没能看到"), "{}", user_turn(&body));
}

#[tokio::test]
async fn cached_filler_is_spoken_before_the_reply() {
    let _env = ENV_LOCK.lock().await;
    let (_dir, state, _upstream) = setup(false).await;
    state.fillers.store("v1", FILLER, &filler_audio()).unwrap();
    let tts = json!({"engine": "voxcpm2", "voice_id": "v1", "fillers": [FILLER]});
    let events = turn_events(&state, "你好", Vec::new(), tts).await;
    let first = events.iter().find(|e| e["status"] == "start").expect("something was spoken");
    assert_eq!(first["filler"], true, "{events:?}");
}

#[tokio::test]
async fn no_filler_is_spoken_unless_it_is_switched_on() {
    let _env = ENV_LOCK.lock().await;
    let (_dir, state, upstream) = setup(false).await;
    unsafe { std::env::remove_var("FILLER") };
    state.fillers.store("v1", FILLER, &filler_audio()).unwrap();
    let tts = json!({"engine": "voxcpm2", "voice_id": "v1", "fillers": [FILLER]});
    let events = turn_events(&state, "你好", Vec::new(), tts).await;
    assert!(!events.iter().any(|e| e["filler"] == true), "{events:?}");
    let body = upstream.chat_bodies().pop().expect("the chat model was asked");
    assert!(!text_of(&user_turn(&body)).contains("开场的语气词已经说过了"));
}

#[tokio::test]
async fn chat_model_is_told_the_filler_was_already_said() {
    let _env = ENV_LOCK.lock().await;
    let (_dir, state, upstream) = setup(false).await;
    state.fillers.store("v1", FILLER, &filler_audio()).unwrap();
    let tts = json!({"engine": "voxcpm2", "voice_id": "v1", "fillers": [FILLER]});
    turn_events(&state, "你好", Vec::new(), tts).await;
    let body = upstream.chat_bodies().pop().expect("the chat model was asked");
    assert!(text_of(&user_turn(&body)).contains("开场的语气词已经说过了"));
}

#[tokio::test]
async fn host_whose_fillers_were_all_deleted_says_none() {
    let _env = ENV_LOCK.lock().await;
    let (_dir, state, _upstream) = setup(false).await;
    state.fillers.store("v1", "嗯……让我看看啊。", &filler_audio()).unwrap();
    let tts = json!({"engine": "voxcpm2", "voice_id": "v1", "fillers": []});
    let events = turn_events(&state, "你好", Vec::new(), tts).await;
    assert!(!events.iter().any(|e| e["filler"] == true), "{events:?}");
}

#[tokio::test]
async fn next_sentence_is_synthesized_while_the_current_one_plays() {
    let _env = ENV_LOCK.lock().await;
    let (_dir, state, upstream) = setup(false).await;
    unsafe { std::env::set_var("FILLER", "0") };
    *upstream.reply.lock().unwrap() = Some("今天天气真不错呀。我们一起去公园散步吧。".into());
    let opt = SessionOpt::from_config(&state.config_snapshot(), "", Some("test_host".into()));
    let sid = state.sessions.create_session(opt).unwrap();
    let session = state.sessions.get_session(&sid).unwrap();
    let (_sub, mut rx) = session.subscribe_sse();
    let watched = upstream.clone();
    let ends = tokio::spawn(async move {
        while let Some(msg) = rx.recv().await {
            let event: Value = serde_json::from_str(&msg).unwrap();
            if event["status"] == "end" {
                watched.timeline.lock().unwrap().push(format!("end:{}", event["text"].as_str().unwrap()));
            }
        }
    });
    let opts = TurnOptions {
        system_prompt: Some("你是测试主播。".into()),
        tts: Some(json!({"engine": "voxcpm2", "voice_id": "v1"})),
        ..Default::default()
    };
    run_llm_turn(state.clone(), session, "你好".into(), opts).await;
    state.sessions.remove_session(&sid);
    unsafe { std::env::remove_var("FILLER") };
    ends.abort();
    let timeline = upstream.timeline.lock().unwrap().clone();
    let at = |what: &str| timeline.iter().position(|e| e == what).unwrap_or_else(|| panic!("no {what} in {timeline:?}"));
    assert!(at("synth:我们一起去公园散步吧。") < at("end:今天天气真不错呀。"), "{timeline:?}");
}

#[tokio::test]
async fn a_streamed_reply_starts_speaking_before_the_model_has_finished() {
    let _env = ENV_LOCK.lock().await;
    let (_dir, state, upstream) = setup(false).await;
    unsafe { std::env::set_var("FILLER", "0") };
    upstream.streams.store(true, std::sync::atomic::Ordering::SeqCst);
    // the tag is cut across pieces of the stream; photos are off for this turn
    *upstream.reply.lock().unwrap() =
        Some("今天天气真不错呀。[拍照:公园里的我]我们一起去公园散步吧，那边的花都开了。".into());
    let opts = TurnOptions {
        system_prompt: Some("你是测试主播。".into()),
        tts: Some(json!({"engine": "voxcpm2", "voice_id": "v1"})),
        ..Default::default()
    };
    let opt = SessionOpt::from_config(&state.config_snapshot(), "", Some("test_host".into()));
    let sid = state.sessions.create_session(opt).unwrap();
    let session = state.sessions.get_session(&sid).unwrap();
    let said = run_llm_turn(state.clone(), session, "你好".into(), opts).await;
    state.sessions.remove_session(&sid);
    unsafe { std::env::remove_var("FILLER") };
    let timeline = upstream.timeline.lock().unwrap().clone();
    let at = |what: &str| timeline.iter().position(|e| e == what).unwrap_or_else(|| panic!("no {what} in {timeline:?}"));
    assert!(at("synth:今天天气真不错呀。") < at("llm:end"), "{timeline:?}");
    assert!(timeline.contains(&"synth:我们一起去公园散步吧，那边的花都开了。".to_string()), "{timeline:?}");
    assert!(!timeline.iter().any(|e| e.contains("拍照")), "a tag was spoken: {timeline:?}");
    assert_eq!(said.as_deref(), Some("今天天气真不错呀。我们一起去公园散步吧，那边的花都开了。"));
}

#[tokio::test]
async fn stage_directions_in_the_reply_are_not_spoken() {
    let _env = ENV_LOCK.lock().await;
    let (_dir, state, upstream) = setup(false).await;
    upstream.streams.store(true, std::sync::atomic::Ordering::SeqCst);
    *upstream.reply.lock().unwrap() =
        Some("（抬头，烛火映在脸上）你终于来啦，我等你好久了。（笑）快坐下吧。".into());
    let said = run_turn_text(&state, "你好").await;
    let timeline = upstream.timeline.lock().unwrap().clone();
    assert!(!timeline.iter().any(|e| e.contains("抬头") || e.contains("笑")), "{timeline:?}");
    assert_eq!(said.as_deref(), Some("你终于来啦，我等你好久了。快坐下吧。"));
    let body = upstream.chat_bodies().pop().expect("the chat model was asked");
    assert!(body["messages"][0]["content"].as_str().unwrap().contains("不要用括号写动作"));
}

/// Runs one viewer turn and returns what the host said.
async fn run_turn_text(state: &Arc<AppState>, text: &str) -> Option<String> {
    let opts = TurnOptions {
        system_prompt: Some("你是测试主播。".into()),
        tts: Some(json!({"engine": "voxcpm2", "voice_id": "v1"})),
        ..Default::default()
    };
    let opt = SessionOpt::from_config(&state.config_snapshot(), "", Some("test_host".into()));
    let sid = state.sessions.create_session(opt).unwrap();
    let session = state.sessions.get_session(&sid).unwrap();
    let said = run_llm_turn(state.clone(), session, text.into(), opts).await;
    state.sessions.remove_session(&sid);
    said
}

#[tokio::test]
async fn a_viewer_message_with_a_blocked_word_gets_no_reaction() {
    let _env = ENV_LOCK.lock().await;
    let (_dir, state, upstream) = setup(false).await;
    state.settings.save(&json!({"block_words": ["傻瓜"]})).unwrap();
    state.fillers.store("v1", FILLER, &filler_audio()).unwrap();
    let tts = json!({"engine": "voxcpm2", "voice_id": "v1", "fillers": [FILLER]});
    let events = turn_events(&state, "主播你是个傻瓜", Vec::new(), tts).await;
    assert!(upstream.chat_bodies().is_empty(), "the chat model was asked");
    assert!(!events.iter().any(|e| e["status"] == "start"), "the host said something: {events:?}");
}

#[tokio::test]
async fn the_host_does_not_say_a_blocked_word() {
    let _env = ENV_LOCK.lock().await;
    let (_dir, state, upstream) = setup(false).await;
    state.settings.save(&json!({"block_words": ["竞品"]})).unwrap();
    unsafe { std::env::set_var("FILLER", "0") };
    *upstream.reply.lock().unwrap() = Some("这个竞品我不太了解呢。我们聊点别的吧。".into());
    let said = run_turn_text(&state, "你觉得那个产品怎么样").await;
    unsafe { std::env::remove_var("FILLER") };
    let timeline = upstream.timeline.lock().unwrap().clone();
    assert!(!timeline.iter().any(|e| e.contains("竞品")), "{timeline:?}");
    assert_eq!(said.as_deref(), Some("这个那个我不太了解呢。我们聊点别的吧。"));
}

/// Runs viewer turns on one session, each with the chat model's reply given, and returns the
/// history the chat model got on the last turn (its messages between the system prompt and the
/// viewer's message).
async fn history_after(state: &Arc<AppState>, upstream: &Upstream, turns: &[(&str, &str)]) -> Vec<Value> {
    let opt = SessionOpt::from_config(&state.config_snapshot(), "", Some("test_host".into()));
    let sid = state.sessions.create_session(opt).unwrap();
    let session = state.sessions.get_session(&sid).unwrap();
    for (viewer, reply) in turns {
        *upstream.reply.lock().unwrap() = Some(reply.to_string());
        let opts = TurnOptions {
            system_prompt: Some("你是测试主播。".into()),
            tts: Some(json!({"engine": "voxcpm2", "voice_id": "v1"})),
            allow_photos: true,
            ..Default::default()
        };
        run_llm_turn(state.clone(), session.clone(), viewer.to_string(), opts).await;
    }
    state.sessions.remove_session(&sid);
    let body = upstream.chat_bodies().pop().expect("the chat model was asked");
    let messages = body["messages"].as_array().unwrap().clone();
    messages[1..messages.len() - 1].to_vec()
}

#[tokio::test]
async fn the_host_remembers_the_picture_it_started() {
    let _env = ENV_LOCK.lock().await;
    let (_dir, state, upstream) = setup(false).await;
    unsafe { std::env::set_var("TUQU_BASE_URL", upstream_url_placeholder()) };
    let history = history_after(&state, &upstream, &[
        ("画只猫给我", "好呀，我画给你看。[画图:一只橘猫趴在窗台上]"),
        ("画得真好", "谢谢夸奖。"),
    ]).await;
    unsafe { std::env::remove_var("TUQU_BASE_URL") };
    let said = history[1]["content"].as_str().unwrap();
    // Python llm.py: "remembered, so the host knows it sent one"; without it the host thinks it forgot
    assert_eq!(said, "好呀，我画给你看。[画图:一只橘猫趴在窗台上]");
}

#[tokio::test]
async fn a_picture_turned_down_is_not_remembered_as_sent() {
    let _env = ENV_LOCK.lock().await;
    let (_dir, state, upstream) = setup(false).await;
    unsafe { std::env::set_var("TUQU_BASE_URL", upstream_url_placeholder()) };
    let history = history_after(&state, &upstream, &[
        ("画只猫给我", "我画给你看。[画图:一只橘猫]"),
        ("再画只狗", "这就画。[画图:一只小狗]"), // within a minute: the desk turns it down
        ("好吧", "嗯嗯。"),
    ]).await;
    unsafe { std::env::remove_var("TUQU_BASE_URL") };
    assert_eq!(history[3]["content"].as_str().unwrap(), "这就画。");
}

/// Tuqu is never reached in these tests: a closed port refuses at once.
fn upstream_url_placeholder() -> &'static str {
    "http://127.0.0.1:9"
}

#[tokio::test]
async fn a_picture_sent_without_words_is_remembered_too() {
    let _env = ENV_LOCK.lock().await;
    let (_dir, state, upstream) = setup(false).await;
    unsafe { std::env::set_var("TUQU_BASE_URL", upstream_url_placeholder()) };
    let history = history_after(&state, &upstream, &[
        ("画只猫给我", "[画图:一只橘猫]"),
        ("好看", "嗯嗯。"),
    ]).await;
    unsafe { std::env::remove_var("TUQU_BASE_URL") };
    assert_eq!(history[1]["content"].as_str().unwrap(), "[画图:一只橘猫]");
}

/// Runs one viewer turn for a host whose avatar has the `heart` (比心) action clip; returns what
/// the host said and the action its session played last.
async fn turn_with_heart_action(state: &Arc<AppState>, text: &str) -> (Option<String>, Option<String>) {
    let opts = TurnOptions {
        system_prompt: Some("你是测试主播。".into()),
        tts: Some(json!({"engine": "voxcpm2", "voice_id": "v1"})),
        ..Default::default()
    };
    let opt = SessionOpt::from_config(&state.config_snapshot(), "", Some("test_host".into()));
    let sid = state.sessions.create_session(opt).unwrap();
    let session = state.sessions.get_session(&sid).unwrap();
    session.set_actions(vec!["heart".into()]);
    let said = run_llm_turn(state.clone(), session.clone(), text.into(), opts).await;
    let played = session.action_queue.lock().unwrap().as_ref().and_then(|q| q.last_action().map(str::to_owned));
    state.sessions.remove_session(&sid);
    (said, played)
}

#[tokio::test]
async fn the_chat_model_is_offered_the_avatars_action_tags() {
    let _env = ENV_LOCK.lock().await;
    let (_dir, state, upstream) = setup(false).await;
    turn_with_heart_action(&state, "你好").await;
    let body = upstream.chat_bodies().pop().expect("the chat model was asked");
    assert!(body["messages"][0]["content"].as_str().unwrap().contains("[比心]"), "{body}");
}

#[tokio::test]
async fn an_avatar_without_action_clips_is_not_offered_action_tags() {
    let _env = ENV_LOCK.lock().await;
    let (_dir, state, upstream) = setup(false).await;
    run_turn_text(&state, "你好").await;
    let body = upstream.chat_bodies().pop().expect("the chat model was asked");
    assert!(!body["messages"][0]["content"].as_str().unwrap().contains("动作标签"), "{body}");
}

#[tokio::test]
async fn an_action_tag_in_the_reply_plays_the_gesture_and_is_not_spoken() {
    let _env = ENV_LOCK.lock().await;
    let (_dir, state, upstream) = setup(false).await;
    upstream.streams.store(true, std::sync::atomic::Ordering::SeqCst);
    *upstream.reply.lock().unwrap() = Some("[比心]谢谢你呀，给你比个心！".into());
    let (said, played) = turn_with_heart_action(&state, "主播比个心").await;
    let timeline = upstream.timeline.lock().unwrap().clone();
    assert_eq!(said.as_deref(), Some("谢谢你呀，给你比个心！"));
    assert!(!timeline.iter().any(|e| e.contains("[比心]")), "a tag was spoken: {timeline:?}");
    assert_eq!(played.as_deref(), Some("heart"));
}

/// Reads `script` word for word (console 照稿朗读, no AI directing) for a host whose avatar has the
/// `heart` action clip; returns the action played last and, per sentence, when its `end` event came.
async fn read_with_heart_action(state: &Arc<AppState>, script: &str) -> (Option<String>, Vec<(String, std::time::Instant)>) {
    read_script_with_heart_action(state, script, false).await
}

/// `read_with_heart_action`, with the read role's model directing the script first when `direct`.
async fn read_script_with_heart_action(state: &Arc<AppState>, script: &str, direct: bool) -> (Option<String>, Vec<(String, std::time::Instant)>) {
    let opt = SessionOpt::from_config(&state.config_snapshot(), "", Some("test_host".into()));
    let sid = state.sessions.create_session(opt).unwrap();
    let session = state.sessions.get_session(&sid).unwrap();
    session.set_actions(vec!["heart".into()]);
    let (_sub, mut rx) = session.subscribe_sse();
    let ends = tokio::spawn(async move {
        let mut ends = Vec::new();
        while let Some(msg) = rx.recv().await {
            let event: Value = serde_json::from_str(&msg).unwrap();
            if event["status"] == "end" {
                ends.push((event["text"].as_str().unwrap_or_default().to_string(), std::time::Instant::now()));
            }
        }
        ends
    });
    let tts = Some(json!({"engine": "voxcpm2", "voice_id": "v1"}));
    let seq = session.read_director_seq_val();
    run_echo_turn(state.clone(), session.clone(), script.into(), "0123456789abcdef01234567".into(), direct, seq, tts, true).await;
    let played = session.action_queue.lock().unwrap().as_ref().and_then(|q| q.last_action().map(str::to_owned));
    state.sessions.remove_session(&sid);
    drop(session);
    let ends = tokio::time::timeout(std::time::Duration::from_secs(5), ends).await.unwrap_or_else(|_| Ok(Vec::new())).unwrap();
    (played, ends)
}

#[tokio::test]
async fn an_action_tag_in_a_read_script_plays_the_gesture_and_is_not_read() {
    let _env = ENV_LOCK.lock().await;
    let (_dir, state, upstream) = setup(false).await;
    let (played, _) = read_with_heart_action(&state, "大家晚上好，欢迎来到直播间！[比心]谢谢大家的支持！").await;
    let timeline = upstream.timeline.lock().unwrap().clone();
    assert_eq!(timeline, vec!["synth:大家晚上好，欢迎来到直播间！", "synth:谢谢大家的支持！"]);
    assert_eq!(played.as_deref(), Some("heart"));
}

#[tokio::test]
async fn a_pause_tag_in_a_read_script_is_silence_before_its_sentence() {
    let _env = ENV_LOCK.lock().await;
    let (_dir, state, upstream) = setup(false).await;
    let gap = |ends: &[(String, std::time::Instant)]| ends[1].1 - ends[0].1;
    let (_, plain) = read_with_heart_action(&state, "今天有一个好消息，我们的新品终于上线了。").await;
    let (_, paused) = read_with_heart_action(&state, "今天有一个好消息，[停顿1]我们的新品终于上线了。").await;
    // each sentence's speech is 0.4 s; the pause adds a second before the second one
    assert_eq!(paused.len(), 2, "{paused:?}");
    assert!(plain.len() == 1, "without the pause the script is one sentence: {plain:?}");
    assert!(gap(&paused) >= std::time::Duration::from_millis(1200), "gap {:?}", gap(&paused));
    assert!(!upstream.timeline.lock().unwrap().iter().any(|e| e.contains("停顿")));
}

#[tokio::test]
async fn the_read_director_is_told_the_avatars_actions_and_its_unplayable_tags_are_dropped() {
    let _env = ENV_LOCK.lock().await;
    let (_dir, state, upstream) = setup(false).await;
    let base = state.settings.load().base_urls.get("openai").cloned().expect("setup's base URL");
    state.settings.save(&json!({
        "keys": {"openai": "sk-test"},
        "base_urls": {"openai": base},
        "roles": {"read": {"provider": "openai", "model": "chat-model", "thinking": "off"}}
    })).unwrap();
    *upstream.reply.lock().unwrap() = Some("[飞吻][比心]谢谢大家的支持！".into());
    let (played, _) = read_script_with_heart_action(&state, "谢谢大家的支持！", true).await;
    let body = upstream.chat_bodies().pop().expect("the read model was asked");
    let prompt = system_prompt(&body);
    assert!(prompt.contains("动作标签") && prompt.contains("[比心]") && prompt.contains("[停顿0.5]"), "{prompt}");
    assert_eq!(played.as_deref(), Some("heart"));
    let timeline = upstream.timeline.lock().unwrap().clone();
    assert_eq!(timeline, vec!["synth:谢谢大家的支持！"]);
}

/// Reads `script` for mood_host (the read role's model directing it when `direct`); returns the
/// first pixel (BGR) of every frame played while reading, and of the frame the idle loop shows
/// a moment after the read.
async fn read_for_mood_host(state: &Arc<AppState>, script: &str, direct: bool) -> (Vec<[u8; 3]>, [u8; 3]) {
    mood_host_turn(state, MoodTurn::Read { script, direct }).await
}

enum MoodTurn<'a> {
    Read { script: &'a str, direct: bool },
    /// a viewer's message answered by the chat model
    Chat(&'a str),
}

/// `read_for_mood_host` for either kind of turn.
async fn mood_host_turn(state: &Arc<AppState>, turn: MoodTurn<'_>) -> (Vec<[u8; 3]>, [u8; 3]) {
    let opt = SessionOpt::from_config(&state.config_snapshot(), "", Some("mood_host".into()));
    let sid = state.sessions.create_session(opt).unwrap();
    let session = state.sessions.get_session(&sid).unwrap();
    let mut bus = session.media.subscribe();
    let pixels = Arc::new(Mutex::new(Vec::new()));
    let seen = pixels.clone();
    tokio::spawn(async move {
        while let Ok(frame) = bus.recv().await {
            seen.lock().unwrap().push([frame.bgr[0], frame.bgr[1], frame.bgr[2]]);
        }
    });
    let tts = Some(json!({"engine": "voxcpm2", "voice_id": "v1"}));
    match turn {
        MoodTurn::Read { script, direct } => {
            let seq = session.read_director_seq_val();
            run_echo_turn(state.clone(), session.clone(), script.into(), "0123456789abcdef01234567".into(), direct, seq, tts, true).await;
        }
        MoodTurn::Chat(text) => {
            let opts = TurnOptions { system_prompt: Some("你是测试主播。".into()), tts, ..Default::default() };
            run_llm_turn(state.clone(), session.clone(), text.into(), opts).await;
        }
    }
    let played = pixels.lock().unwrap().clone();
    SessionMedia::start_idle(&session);
    tokio::time::sleep(std::time::Duration::from_millis(800)).await;
    let bgr = session.media.latest();
    state.sessions.remove_session(&sid);
    (played, [bgr[0], bgr[1], bgr[2]])
}

#[tokio::test]
async fn a_mood_tag_in_a_read_script_speaks_in_that_moods_clip_then_back_to_neutral() {
    let _env = ENV_LOCK.lock().await;
    let (_dir, state, _upstream) = setup(false).await;
    let (played, after) = read_for_mood_host(&state, "[开心]今天有个好消息要告诉大家。", false).await;
    assert!(played.contains(&HAPPY_BGR), "no frame of the happy clip was played: {played:?}");
    assert_eq!(after, NEUTRAL_BGR, "after the read the host loops the neutral clip again");
}

#[tokio::test]
async fn a_sentence_in_a_mood_is_spoken_in_that_moods_voice() {
    let _env = ENV_LOCK.lock().await;
    let (_dir, state, upstream) = setup(false).await;
    read_for_mood_host(&state, "[开心]今天有个好消息要告诉大家。", false).await;
    let styles = upstream.styles.lock().unwrap().clone();
    assert_eq!(styles, vec![("今天有个好消息要告诉大家。".to_string(), Some("开心地，语调上扬".to_string()))]);
}

#[tokio::test]
async fn an_untagged_sentence_is_spoken_without_a_style() {
    let _env = ENV_LOCK.lock().await;
    let (_dir, state, upstream) = setup(false).await;
    read_for_mood_host(&state, "今天有个好消息要告诉大家。", false).await;
    let styles = upstream.styles.lock().unwrap().clone();
    assert_eq!(styles, vec![("今天有个好消息要告诉大家。".to_string(), None)]);
}

#[tokio::test]
async fn an_untagged_read_script_stays_in_the_neutral_clip() {
    let _env = ENV_LOCK.lock().await;
    let (_dir, state, _upstream) = setup(false).await;
    let (played, _) = read_for_mood_host(&state, "今天有个好消息要告诉大家。", false).await;
    assert!(!played.is_empty() && !played.contains(&HAPPY_BGR), "{played:?}");
}

#[tokio::test]
async fn the_read_director_is_offered_the_moods_the_host_speaks_in() {
    let _env = ENV_LOCK.lock().await;
    let (_dir, state, upstream) = setup(false).await;
    let base = state.settings.load().base_urls.get("openai").cloned().expect("setup's base URL");
    state.settings.save(&json!({
        "keys": {"openai": "sk-test"},
        "base_urls": {"openai": base},
        "roles": {"read": {"provider": "openai", "model": "chat-model", "thinking": "off"}}
    })).unwrap();
    *upstream.reply.lock().unwrap() = Some("[开心]今天有个好消息要告诉大家。".into());
    let (played, _) = read_for_mood_host(&state, "今天有个好消息要告诉大家。", true).await;
    let prompt = system_prompt(&upstream.chat_bodies().pop().expect("the read model was asked"));
    assert!(prompt.contains("情绪标签：[自然][开心]。"), "the speech moods, not daze (silence only): {prompt}");
    assert!(played.contains(&HAPPY_BGR), "the directed mood was played: {played:?}");
}

#[tokio::test]
async fn the_chat_model_is_asked_to_tag_each_sentence_with_one_of_the_hosts_moods() {
    let _env = ENV_LOCK.lock().await;
    let (_dir, state, upstream) = setup(false).await;
    mood_host_turn(&state, MoodTurn::Chat("你好")).await;
    let prompt = system_prompt(&upstream.chat_bodies().pop().expect("the chat model was asked"));
    assert!(prompt.contains("每句话前加一个情绪标签，从[自然][开心]中选最贴切的"), "{prompt}");
}

#[tokio::test]
async fn a_host_without_mood_clips_is_not_asked_for_mood_tags() {
    let _env = ENV_LOCK.lock().await;
    let (_dir, state, upstream) = setup(false).await;
    run_turn_text(&state, "你好").await;
    let prompt = system_prompt(&upstream.chat_bodies().pop().expect("the chat model was asked"));
    assert!(!prompt.contains("情绪标签"), "{prompt}");
}

#[tokio::test]
async fn a_mood_tag_in_the_reply_speaks_in_that_moods_clip_and_is_not_spoken() {
    let _env = ENV_LOCK.lock().await;
    let (_dir, state, upstream) = setup(false).await;
    upstream.streams.store(true, std::sync::atomic::Ordering::SeqCst);
    *upstream.reply.lock().unwrap() = Some("[开心]今天真开心呀，谢谢大家来看我！".into());
    let (played, after) = mood_host_turn(&state, MoodTurn::Chat("主播今天心情怎么样")).await;
    let timeline = upstream.timeline.lock().unwrap().clone();
    assert!(timeline.contains(&"synth:今天真开心呀，谢谢大家来看我！".to_string()), "{timeline:?}");
    assert!(!timeline.iter().any(|e| e.contains("[开心]")), "a tag was spoken: {timeline:?}");
    assert!(played.contains(&HAPPY_BGR), "no frame of the happy clip was played: {played:?}");
    assert_eq!(after, NEUTRAL_BGR, "after the reply the host loops the neutral clip again");
}

const SHY_BGR: [u8; 3] = [180, 120, 250];
const XMAS_BGR: [u8; 3] = [40, 220, 60];

/// A v1 packaged avatar with neutral (blue), 害羞 (pink), 比心 (action) and 圣诞氛围 (green effect).
fn packaged_host(root: &Path) {
    let avatar = root.join("LiveTalking/data/avatars/pkg_host");
    fs::create_dir_all(avatar.join("full_imgs")).unwrap();
    for idx in 0..20u32 {
        let rgb = match idx {
            0..4 => [0, 0, 200],
            4..8 => [250, 120, 180],
            8..12 => [240, 200, 40],
            _ => [60, 220, 40],
        };
        image::RgbImage::from_pixel(16, 16, image::Rgb(rgb))
            .save(avatar.join("full_imgs").join(format!("{idx:08}.png")))
            .unwrap();
    }
    fs::write(avatar.join("ditto_source.pkl"), b"ready").unwrap();
    fs::write(avatar.join("package.json"), "{}").unwrap();
    fs::write(avatar.join("persona.json"), json!({"name": "知夏", "system_prompt": "你是温柔主播知夏。"}).to_string()).unwrap();
    fs::write(avatar.join("clips.json"), json!([
        {"name": "neutral_1", "emotion": "neutral", "label": "自然", "start": 0, "end": 4, "idle": true, "speech": true, "lip_sync": true},
        {"name": "pkg_x_M001_1", "emotion": "pkg_x_M001", "label": "害羞", "start": 4, "end": 8, "idle": false, "speech": true, "lip_sync": true},
        {"name": "pkg_x_A001_1", "emotion": "pkg_x_A001", "label": "比心", "start": 8, "end": 12, "idle": false, "speech": false, "lip_sync": true},
        {"name": "pkg_x_E001_1", "emotion": "pkg_x_E001", "label": "圣诞氛围", "start": 12, "end": 20, "idle": false, "speech": false, "lip_sync": false}
    ]).to_string()).unwrap();
    let motion = root.join("motion/pkg_host");
    fs::create_dir_all(&motion).unwrap();
    fs::write(motion.join("pack.json"), json!({"effects": {"pkg_x_E001": {"name": "圣诞氛围"}}}).to_string()).unwrap();
}

#[tokio::test]
async fn assistant_mode_triggers_shy_mood_and_christmas_effect_from_user_utterances() {
    use axum::{body::Body, http::Request};
    use tower::ServiceExt;

    let _env = ENV_LOCK.lock().await;
    let (_dir, state, upstream) = setup(false).await;
    unsafe { std::env::set_var("FILLER", "0") };
    let host = state.live_hosts.publish(&json!({
        "avatar": "pkg_host",
        "name": "知夏",
        "system_prompt": "你是温柔的个人助理知夏。",
        "tts": {"engine": "voxcpm2", "voice_id": "v1"}
    })).unwrap();
    let host_id = host.id;
    let app = digital_avatar_rust::build_app(state.clone());

    let opt = SessionOpt::from_config(&state.config_snapshot(), "", Some("pkg_host".into()));
    let sid = state.sessions.create_session(opt).unwrap();
    let session = state.sessions.get_session(&sid).unwrap();
    let mut bus = session.media.subscribe();
    let pixels = Arc::new(Mutex::new(Vec::new()));
    let seen = pixels.clone();
    tokio::spawn(async move {
        while let Ok(frame) = bus.recv().await {
            seen.lock().unwrap().push([frame.bgr[0], frame.bgr[1], frame.bgr[2]]);
        }
    });
    SessionMedia::start_idle(&session);
    let (_sub, mut rx) = session.subscribe_sse();

    // 1) User says "你真可爱" -> triggers 害羞 mood clip & inherited rich voice style even if LLM wrote [开心]
    *upstream.reply.lock().unwrap() = Some("[开心]哪有啦，你真会夸人！".into());
    let resp = app.clone().oneshot(
        Request::post("/api/live/chat")
            .header("content-type", "application/json")
            .body(Body::from(json!({
                "sessionid": sid, "host": host_id, "text": "你真可爱", "reply_id": "r1"
            }).to_string()))
            .unwrap()
    ).await.unwrap();
    assert_eq!(resp.status(), 200);
    while let Ok(Some(msg)) = tokio::time::timeout(std::time::Duration::from_secs(3), rx.recv()).await {
        let ev: Value = serde_json::from_str(&msg).unwrap();
        if ev["status"] == "reply_done" && ev["reply_id"] == "r1" {
            break;
        }
    }
    assert!(pixels.lock().unwrap().contains(&SHY_BGR), "shy clip did not play in assistant mode");
    let styles = upstream.styles.lock().unwrap().clone();
    assert_eq!(
        styles.last(),
        Some(&("哪有啦，你真会夸人！".to_string(), Some("害羞地，声音轻柔，略带迟疑".to_string()))),
        "{styles:?}"
    );

    // 2) User says "圣诞快乐" -> triggers 圣诞氛围 silent effect after reply finishes
    pixels.lock().unwrap().clear();
    *upstream.reply.lock().unwrap() = Some("[开心]圣诞快乐呀，祝你今晚开心！".into());
    let resp = app.clone().oneshot(
        Request::post("/api/live/chat")
            .header("content-type", "application/json")
            .body(Body::from(json!({
                "sessionid": sid, "host": host_id, "text": "圣诞快乐", "reply_id": "r2"
            }).to_string()))
            .unwrap()
    ).await.unwrap();
    assert_eq!(resp.status(), 200);
    while let Ok(Some(msg)) = tokio::time::timeout(std::time::Duration::from_secs(3), rx.recv()).await {
        let ev: Value = serde_json::from_str(&msg).unwrap();
        if ev["status"] == "reply_done" && ev["reply_id"] == "r2" {
            break;
        }
    }
    tokio::time::sleep(std::time::Duration::from_millis(350)).await;
    assert!(pixels.lock().unwrap().contains(&XMAS_BGR), "christmas effect did not play in assistant mode");

    state.sessions.remove_session(&sid);
    unsafe { std::env::remove_var("FILLER") };
}

#[tokio::test]
async fn live_stream_comment_triggers_shy_mood_gesture_and_christmas_effect() {
    use axum::{body::Body, http::Request};
    use tower::ServiceExt;

    let _env = ENV_LOCK.lock().await;
    let (_dir, state, upstream) = setup(false).await;
    let app = digital_avatar_rust::build_app(state.clone());

    let mut opt = SessionOpt::from_config(&state.config_snapshot(), "", Some("pkg_host".into()));
    opt.obs_pair = Some("fe23a110c0ffee88fe23a110c0ffee88".into());
    let sid = state.sessions.create_session(opt).unwrap();
    let session = state.sessions.get_session(&sid).unwrap();
    let mut bus = session.media.subscribe();
    let pixels = Arc::new(Mutex::new(Vec::new()));
    let seen = pixels.clone();
    tokio::spawn(async move {
        while let Ok(frame) = bus.recv().await {
            seen.lock().unwrap().push([frame.bgr[0], frame.bgr[1], frame.bgr[2]]);
        }
    });
    SessionMedia::start_idle(&session);

    // 1) Live comment "你真可爱" + "[比心]" -> plays shy clip, shy voice style, and heart gesture
    *upstream.reply.lock().unwrap() = Some("[害羞][比心]谢谢夸奖呀，我都不好意思了！".into());
    let resp = app.clone().oneshot(
        Request::post("/api/console/live-event")
            .header("content-type", "application/json")
            .body(Body::from(json!({
                "sessionid": sid,
                "pair": "fe23a110c0ffee88fe23a110c0ffee88",
                "persona": "你是主播知夏。",
                "tts": {"engine": "voxcpm2", "voice_id": "v1"},
                "event": {"kind": "chat", "name": "小鱼", "text": "你真可爱"}
            }).to_string()))
            .unwrap()
    ).await.unwrap();
    let body: Value = serde_json::from_slice(&axum::body::to_bytes(resp.into_body(), 65536).await.unwrap()).unwrap();
    assert_eq!(body["data"]["result"], "spoken", "{body}");
    assert_eq!(body["data"]["text"], "谢谢夸奖呀，我都不好意思了！");
    let sys = system_prompt(&upstream.chat_bodies().pop().unwrap());
    assert!(sys.contains("[害羞]") && sys.contains("[比心]") && sys.contains("[动效:圣诞氛围]"), "{sys}");
    let styles = upstream.styles.lock().unwrap().clone();
    assert_eq!(
        styles.last(),
        Some(&("谢谢夸奖呀，我都不好意思了！".to_string(), Some("害羞地，声音轻柔，略带迟疑".to_string()))),
        "{styles:?}"
    );
    let played_action = session.action_queue.lock().unwrap().as_ref().and_then(|q| q.last_action().map(str::to_owned));
    assert_eq!(played_action.as_deref(), Some("pkg_x_A001"));

    // 2) Live comment "圣诞快乐" with [动效:圣诞特效] -> triggers 圣诞氛围 effect clip
    pixels.lock().unwrap().clear();
    *upstream.reply.lock().unwrap() = Some("圣诞快乐呀！[动效:圣诞特效]".into());
    let resp = app.clone().oneshot(
        Request::post("/api/console/live-event")
            .header("content-type", "application/json")
            .body(Body::from(json!({
                "sessionid": sid,
                "pair": "fe23a110c0ffee88fe23a110c0ffee88",
                "persona": "你是主播知夏。",
                "tts": {"engine": "voxcpm2", "voice_id": "v1"},
                "event": {"kind": "chat", "name": "阿蓝", "text": "圣诞快乐"}
            }).to_string()))
            .unwrap()
    ).await.unwrap();
    let body: Value = serde_json::from_slice(&axum::body::to_bytes(resp.into_body(), 65536).await.unwrap()).unwrap();
    assert_eq!(body["data"]["result"], "spoken", "{body}");
    assert_eq!(body["data"]["text"], "圣诞快乐呀！");
    tokio::time::sleep(std::time::Duration::from_millis(350)).await;
    assert!(pixels.lock().unwrap().contains(&XMAS_BGR), "christmas effect did not play in live stream mode");

    state.sessions.remove_session(&sid);
}
