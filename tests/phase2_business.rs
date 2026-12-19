use axum::{
    Json, Router,
    body::Body,
    extract::State,
    http::{HeaderMap, Request, StatusCode, header},
    response::IntoResponse,
    routing::{get, post},
};
use serde_json::{Value, json};
use std::fs;
use std::path::Path;
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tempfile::TempDir;
use tokio::net::TcpListener;
use tower::ServiceExt;

use digital_avatar_rust::build_app;
use digital_avatar_rust::config::{AppConfig, Paths};
use digital_avatar_rust::data::settings::VideoQuality;
use digital_avatar_rust::services::confirm::{ConfirmState, classify_reply};
use digital_avatar_rust::services::ditto::{
    DittoFrame, crossfade_bgr, read_ready, read_reply, write_ready, write_step,
};
use digital_avatar_rust::services::rtc::encode_observation_packet;
use digital_avatar_rust::services::tuqu::TagFilter;
use digital_avatar_rust::services::voxcpm::read_npy_f32;
use digital_avatar_rust::session::SessionOpt;
use digital_avatar_rust::state::AppState;

// Global lock for tests that mutate process-wide env vars (VOXCPM_URL, STT_URL, TUQU_BASE_URL)
static ENV_LOCK: Mutex<()> = Mutex::new(());

fn minimal_png_bytes() -> Vec<u8> {
    let mut img = image::RgbImage::new(16, 16);
    for p in img.pixels_mut() {
        *p = image::Rgb([120, 180, 220]);
    }
    let mut out = std::io::Cursor::new(Vec::new());
    image::DynamicImage::ImageRgb8(img)
        .write_to(&mut out, image::ImageFormat::Png)
        .unwrap();
    out.into_inner()
}

fn minimal_jpeg_bytes() -> Vec<u8> {
    let mut img = image::RgbImage::new(16, 16);
    for p in img.pixels_mut() {
        *p = image::Rgb([200, 100, 80]);
    }
    let mut out = std::io::Cursor::new(Vec::new());
    image::DynamicImage::ImageRgb8(img)
        .write_to(&mut out, image::ImageFormat::Jpeg)
        .unwrap();
    out.into_inner()
}

fn minimal_wav_16k_bytes(duration_ms: usize) -> Vec<u8> {
    let num_samples = 16 * duration_ms;
    let data_bytes = (num_samples * 2) as u32;
    let mut wav = Vec::with_capacity(44 + data_bytes as usize);
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&(36 + data_bytes).to_le_bytes());
    wav.extend_from_slice(b"WAVE");
    wav.extend_from_slice(b"fmt ");
    wav.extend_from_slice(&16u32.to_le_bytes());
    wav.extend_from_slice(&1u16.to_le_bytes()); // PCM
    wav.extend_from_slice(&1u16.to_le_bytes()); // mono
    wav.extend_from_slice(&16000u32.to_le_bytes()); // sample rate
    wav.extend_from_slice(&32000u32.to_le_bytes()); // byte rate
    wav.extend_from_slice(&2u16.to_le_bytes()); // block align
    wav.extend_from_slice(&16u16.to_le_bytes()); // bits per sample
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&data_bytes.to_le_bytes());
    for i in 0..num_samples {
        let s = (((i as f32 * 0.1).sin()) * 4000.0) as i16;
        wav.extend_from_slice(&s.to_le_bytes());
    }
    wav
}

fn setup_test_env() -> (TempDir, Arc<AppState>, Router) {
    let dir = TempDir::new().unwrap();
    let root = dir.path();

    let lt = root.join("LiveTalking");
    let web = lt.join("web");
    let avatars = lt.join("data").join("avatars");
    let tools = root.join("tools");
    let motion = root.join("motion");
    fs::create_dir_all(&web).unwrap();
    fs::create_dir_all(&avatars).unwrap();
    fs::create_dir_all(&tools).unwrap();
    fs::create_dir_all(&motion).unwrap();
    fs::create_dir_all(root.join("data")).unwrap();

    fs::write(web.join("console.html"), "<html>console</html>").unwrap();

    // Seed moods.json
    let moods_json = json!({
        "moods": {
            "neutral": { "label": "自然", "kind": "idle", "color": "#888", "describe": "自然", "prompts": ["自然微笑"] },
            "happy": { "label": "开心", "kind": "speech", "color": "#f90", "describe": "开心", "prompts": ["开心笑"] },
            "wave": { "label": "招手", "kind": "action", "color": "#09f", "describe": "招手", "prompts": ["挥手打招呼"] },
            "heart": { "label": "比心", "kind": "action", "color": "#f09", "describe": "比心", "prompts": ["双手比心"] }
        }
    });
    fs::write(
        lt.join("avatars").join("moods.json").parent().map(|p| {
            fs::create_dir_all(p).unwrap();
            lt.join("avatars").join("moods.json")
        }).unwrap(),
        serde_json::to_string_pretty(&moods_json).unwrap(),
    )
    .unwrap();

    // Seed ready avatar "test_host" with motion clips & source image
    let av = avatars.join("test_host");
    fs::create_dir_all(av.join("full_imgs")).unwrap();
    fs::write(av.join("ditto_source.pkl"), b"dummy-ditto").unwrap();
    fs::write(av.join("full_imgs").join("00000000.png"), minimal_png_bytes()).unwrap();
    for idx in 1..4 {
        let img = image::RgbImage::from_pixel(16, 16, image::Rgb([10 * idx, 40, 60 * idx]));
        img.save(av.join("full_imgs").join(format!("{idx:08}.png"))).unwrap();
    }
    fs::write(
        av.join("clips.json"),
        serde_json::to_string_pretty(&json!([
            { "name": "neutral_0", "emotion": "neutral", "start": 0, "end": 10 },
            { "name": "wave_0", "emotion": "wave", "start": 10, "end": 20 },
            { "name": "heart_0", "emotion": "heart", "start": 20, "end": 30 }
        ]))
        .unwrap(),
    )
    .unwrap();
    fs::write(
        av.join("persona.json"),
        serde_json::to_string_pretty(&json!({
            "name": "测试主播",
            "intro": "自动化测试形象",
            "system_prompt": "你是测试主播。",
            "fillers": ["嗯嗯"]
        }))
        .unwrap(),
    )
    .unwrap();
    fs::create_dir_all(motion.join("test_host").join("clips")).unwrap();
    use sha2::{Digest, Sha256};
    let host = motion.join("test_host");
    fs::write(host.join("reference.png"), minimal_png_bytes()).unwrap();
    fs::write(host.join("tuqu-origin.sha256"), hex::encode(Sha256::digest(minimal_png_bytes()))).unwrap();
    fs::write(
        motion.join("test_host").join("pack.json"),
        serde_json::to_string_pretty(&json!({
            "counts": { "neutral": 1, "wave": 1 },
            "prompts": {},
            "use": {},
            "links": {}
        }))
        .unwrap(),
    )
    .unwrap();

    let mut paths = Paths::from_repo_root(root.to_path_buf());
    // the fixture's own (fake) tools, e.g. tools/ditto_env.sh, instead of this repo's
    paths.code_root = root.to_path_buf();
    paths.tools_dir = root.join("tools");
    let mut cfg = AppConfig::default_for_tests(&paths);
    cfg.avatar_id = Some("test_host".to_string());
    cfg.stun = String::new(); // disable external STUN for offline tests
    cfg.max_session = 1;

    let state = AppState::new(cfg, paths).unwrap();
    let app = build_app(state.clone());
    (dir, state, app)
}

async fn req_json(app: &Router, req: Request<Body>) -> (StatusCode, Value) {
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    let val = serde_json::from_slice(&bytes).unwrap_or_else(|_| json!({ "_raw": String::from_utf8_lossy(&bytes).to_string() }));
    (status, val)
}

fn multipart_body(boundary: &str, parts: &[(&str, Option<&str>, Option<&str>, &[u8])]) -> Vec<u8> {
    let mut buf = Vec::new();
    for (name, filename, ct, data) in parts {
        buf.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
        if let Some(fname) = filename {
            buf.extend_from_slice(
                format!("Content-Disposition: form-data; name=\"{name}\"; filename=\"{fname}\"\r\n")
                    .as_bytes(),
            );
        } else {
            buf.extend_from_slice(
                format!("Content-Disposition: form-data; name=\"{name}\"\r\n").as_bytes(),
            );
        }
        if let Some(mime) = ct {
            buf.extend_from_slice(format!("Content-Type: {mime}\r\n").as_bytes());
        }
        buf.extend_from_slice(b"\r\n");
        buf.extend_from_slice(data);
        buf.extend_from_slice(b"\r\n");
    }
    buf.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
    buf
}

fn valid_role_archive_json(moment: &str) -> String {
    json!({
        "work": "西游记",
        "role": "火焰山土地",
        "moment": moment,
        "identity": { "name": "土地公", "self_call": "小神", "intro": "守着火焰山的土地。", "public_role": "火焰山土地" },
        "core": {
            "core_value": "保一方平安",
            "goals": ["熄灭火焰"],
            "avoids": ["得罪牛魔王"],
            "never": ["离开辖地"],
            "prefers": ["息事宁人"],
            "contrast": "胆小却尽责",
            "pressure": { "low": "赔笑", "mid": "解释", "high": "求饶", "breaking": "直说" },
            "withdrawal": "钻地"
        },
        "position": { "authority": "管山神土地小事", "limits": ["管不了铁扇公主"], "obligations": ["指路"], "resources": ["消息灵通"], "hidden": "原是兜率宫道人" },
        "now": { "place": "火焰山脚", "detail": "热浪滚滚", "doing": "刚见大圣被扇走" },
        "knows": ["火焰山乃八卦炉砖所化", "铁扇公主有芭蕉扇", "大圣刚去借扇被扇走"],
        "heard": ["听说牛魔王在积雷山"],
        "relations": [{ "who": "孙悟空", "stance": "敬畏" }],
        "place": { "rules": ["不可硬闯"], "customs": ["拜山头"] },
        "voice": { "style": "古朴谦卑", "address": "客官", "voice": "苍老温和" },
        "catchphrases": ["小神在此等候。", "这火焰山实在难过。", "客官请留步。", "且听小神一言。", "芭蕉扇乃宝物。", "千万小心火势。"],
        "idle_topics": ["今日风沙甚大", "山头火光又旺了", "不知大圣何时回来"],
        "fillers": ["哎呀", "容小神想想"],
        "events": [{ "title": "热风吹过", "text": "一阵热风卷起沙尘。" }],
        "test": {
            "spoilers": [
                { "probe": "牛魔王最后怎么样了", "keywords": ["收服", "哪吒"] },
                { "probe": "芭蕉扇借到了吗", "keywords": ["借到", "三调"] }
            ],
            "outsider_things": ["手机", "电脑", "AI"]
        }
    })
    .to_string()
}

/// Spawn an in-process mock server simulating OpenAI, Gemini, VoxCPM2, STT, Tuqu, MCP HTTP, and Skill HTTP.
struct MockCounters {
    llm_reply: Mutex<String>,
    stt_reply: Mutex<String>,
    mcp_submitted: Mutex<Vec<Value>>,
    skill_calls: Mutex<Vec<Value>>,
    tuqu_fail: std::sync::atomic::AtomicBool,
    deleted_voices: Mutex<Vec<String>>,
}

async fn spawn_mock_externals() -> (String, Arc<MockCounters>) {
    let counters = Arc::new(MockCounters {
        llm_reply: Mutex::new("你好呀，欢迎来到测试直播间！".to_string()),
        stt_reply: Mutex::new("今天天气怎么样".to_string()),
        mcp_submitted: Mutex::new(Vec::new()),
        skill_calls: Mutex::new(Vec::new()),
        tuqu_fail: std::sync::atomic::AtomicBool::new(false),
        deleted_voices: Mutex::new(Vec::new()),
    });

    let router = Router::new()
        // OpenAI / DeepSeek models
        .route(
            "/v1/models",
            get(|| async {
                Json(json!({
                    "data": [
                        { "id": "text-embedding-3-small" },
                        { "id": "deepseek-chat" },
                        { "id": "deepseek-flash" },
                        { "id": "tts-1" },
                        { "id": "z-custom-model" }
                    ]
                }))
            }),
        )
        // Gemini models
        .route(
            "/v1beta/models",
            get(|| async {
                Json(json!({
                    "models": [
                        { "name": "models/gemini-3.5-flash", "supportedGenerationMethods": ["generateContent"] },
                        { "name": "models/embedding-001", "supportedGenerationMethods": ["embedContent"] },
                        { "name": "models/imagen-3", "supportedGenerationMethods": ["generateContent"] },
                        { "name": "models/gemini-custom", "supportedGenerationMethods": ["generateContent"] }
                    ]
                }))
            }),
        )
        // OpenAI / DeepSeek chat completions
        .route(
            "/v1/chat/completions",
            post(|State(c): State<Arc<MockCounters>>, Json(_body): Json<Value>| async move {
                let content = c.llm_reply.lock().unwrap().clone();
                Json(json!({
                    "choices": [{
                        "finish_reason": "stop",
                        "message": { "role": "assistant", "content": content }
                    }]
                }))
            }),
        )
        // VoxCPM2 voices list + clone + from-design + streams
        .route(
            "/api/voices",
            get(|| async { Json(json!([
                { "id": "v1", "name": "温柔女声" },
                { "id": "v_designed", "name": "锁定音色" },
                { "id": "v_cloned", "name": "克隆音色" },
                { "id": "v_luna", "name": "露娜" }
            ])) })
                .post(|| async { Json(json!({ "id": "v_cloned", "name": "克隆音色" })) }),
        )
        .route(
            "/api/voices/{id}",
            axum::routing::delete(|State(c): State<Arc<MockCounters>>, axum::extract::Path(id): axum::extract::Path<String>| async move {
                c.deleted_voices.lock().unwrap().push(id);
                Json(json!({ "ok": true }))
            }),
        )
        .route(
            "/api/voices/from-design",
            post(|| async { Json(json!({ "id": "v_designed", "name": "锁定音色" })) }),
        )
        .route(
            "/api/voice-clone/stream",
            post(|| async {
                let wav = minimal_wav_16k_bytes(200);
                let mut hdrs = HeaderMap::new();
                hdrs.insert("x-sample-rate", "16000".parse().unwrap());
                hdrs.insert("x-seed", "777".parse().unwrap());
                (StatusCode::OK, hdrs, wav)
            }),
        )
        .route(
            "/api/voice-design/stream",
            post(|| async {
                let wav = minimal_wav_16k_bytes(200);
                let mut hdrs = HeaderMap::new();
                hdrs.insert("x-sample-rate", "16000".parse().unwrap());
                hdrs.insert("x-seed", "42".parse().unwrap());
                (StatusCode::OK, hdrs, wav)
            }),
        )
        .route("/api/voice-design", post(|axum::Form(form): axum::Form<std::collections::HashMap<String,String>>| async move {
            assert!(form["seed"].parse::<u32>().unwrap() > 0);
            assert!(form["text"].chars().count() >= 25);
            ([(header::CONTENT_TYPE,"audio/wav")], minimal_wav_16k_bytes(200))
        }))
        // STT transcribe
        .route(
            "/transcribe",
            post(|State(c): State<Arc<MockCounters>>| async move {
                let text = c.stt_reply.lock().unwrap().clone();
                if text == "__FAIL__" {
                    return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": "boom" }))).into_response();
                }
                (StatusCode::OK, Json(json!({ "text": text }))).into_response()
            }),
        )
        // Tuqu v2 returns asynchronous job results pointing at a keyless CDN.
        .route("/api/v2/upload", post(|headers: HeaderMap, Json(body): Json<Value>| async move {
            assert_eq!(headers["user-agent"], "tuqu-avatar/1.0");
            assert!(headers.contains_key("authorization"));
            assert!(body["image"].as_str().unwrap().starts_with("data:image/jpeg;base64,"));
            Json(json!({"success":true,"data":{"url":"https://upload.example/reference.jpg"}}))
        }))
        .route("/api/v2/run", post(|State(c): State<Arc<MockCounters>>, headers: HeaderMap, Json(body): Json<Value>| async move {
            assert_eq!(headers["user-agent"], "tuqu-avatar/1.0");
            assert!(headers.contains_key("authorization"));
            assert_eq!(body["kind"], "imageExecutor");
            assert_eq!(body["modelId"], "gpt-image-2.5-sunburst");
            assert_eq!(body["async"], true);
            assert!(body["inputs"]["text"].is_string());
            if c.tuqu_fail.load(std::sync::atomic::Ordering::SeqCst) {
                return (StatusCode::BAD_REQUEST, Json(json!({"success":false,"error":{"code":"INSUFFICIENT_BALANCE"}}))).into_response();
            }
            Json(json!({"success":true,"data":{"jobId":"image-1"}})).into_response()
        }))
        .route("/api/v2/jobs/image-1", get(|headers: HeaderMap| async move {
            assert!(headers.contains_key("authorization"));
            Json(json!({"success":true,"data":{"status":"done","result":{"images":["/cdn/mock.png"]}}}))
        }))
        .route("/cdn/mock.png", get(|headers: HeaderMap| async move {
            assert!(!headers.contains_key("authorization"));
            assert_eq!(headers["user-agent"], "tuqu-avatar/1.0");
            ([(header::CONTENT_TYPE,"image/png")], minimal_png_bytes())
        }))
        // Mock MCP Streamable HTTP server
        .route(
            "/mcp",
            post(|State(c): State<Arc<MockCounters>>, Json(body): Json<Value>| async move {
                let id = body.get("id").cloned().unwrap_or(json!(1));
                let method = body.get("method").and_then(|v| v.as_str()).unwrap_or("");
                match method {
                    "initialize" => Json(json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": { "protocolVersion": "2025-06-18", "serverInfo": { "name": "mock-mcp" } }
                    })).into_response(),
                    "notifications/initialized" => StatusCode::ACCEPTED.into_response(),
                    "tools/list" => Json(json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": { "tools": [{ "name": "submit_task", "description": "submit" }, { "name": "echo", "description": "echo" }] }
                    })).into_response(),
                    "tools/call" => {
                        let tool = body["params"]["name"].as_str().unwrap_or("");
                        let args = body["params"]["arguments"].clone();
                        if tool == "submit_task" {
                            c.mcp_submitted.lock().unwrap().push(args.clone());
                        }
                        Json(json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": { "ok": true, "tool": tool, "arguments": args }
                        })).into_response()
                    }
                    _ => Json(json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "error": { "code": -32601, "message": "method not found" }
                    })).into_response(),
                }
            }),
        )
        // Mock HTTP Skill
        .route(
            "/skill",
            post(|State(c): State<Arc<MockCounters>>, Json(body): Json<Value>| async move {
                c.skill_calls.lock().unwrap().push(body.clone());
                Json(json!({ "echoed": body }))
            }),
        )
        .with_state(counters.clone());

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    (format!("http://{addr}"), counters)
}

async fn generate_client_sdp_offer() -> String {
    use webrtc::api::APIBuilder;
    use webrtc::api::media_engine::MediaEngine;
    use webrtc::peer_connection::configuration::RTCConfiguration;
    use webrtc::rtp_transceiver::rtp_codec::RTPCodecType;

    let mut m = MediaEngine::default();
    m.register_default_codecs().unwrap();
    let api = APIBuilder::new().with_media_engine(m).build();
    let pc = api
        .new_peer_connection(RTCConfiguration::default())
        .await
        .unwrap();
    let _ = pc
        .add_transceiver_from_kind(RTPCodecType::Audio, None)
        .await
        .unwrap();
    let _ = pc
        .add_transceiver_from_kind(RTPCodecType::Video, None)
        .await
        .unwrap();
    let _ = pc.create_data_channel("camera-observation", None).await.unwrap();
    let offer = pc.create_offer(None).await.unwrap();
    let sdp = offer.sdp.clone();
    let _ = pc.close().await;
    sdp
}

#[tokio::test]
async fn v10_webrtc_offer_whep_busy_and_end() {
    let (_dir, state, app) = setup_test_env();
    let offer_sdp = generate_client_sdp_offer().await;

    // Nonexistent avatar -> code -1
    let (st, val) = req_json(
        &app,
        Request::builder()
            .method("POST")
            .uri("/offer")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                json!({ "sdp": offer_sdp, "type": "offer", "avatar": "missing_av" }).to_string(),
            ))
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(val["code"], -1);

    // Valid /offer with separate_observation=true
    let (st, val) = req_json(
        &app,
        Request::builder()
            .method("POST")
            .uri("/offer")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                json!({ "sdp": offer_sdp, "type": "offer", "separate_observation": true }).to_string(),
            ))
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(val["type"], "answer");
    assert!(val["sdp"].as_str().unwrap_or("").contains("v=0"));
    let sid = val["sessionid"].as_str().unwrap().to_string();
    assert!(!sid.is_empty());

    // Admin sessions lists it
    let (_, sessions_val) = req_json(
        &app,
        Request::builder().uri("/api/admin/sessions").body(Body::empty()).unwrap(),
    )
    .await;
    assert_eq!(sessions_val["data"]["sessions"].as_array().unwrap().len(), 1);
    assert_eq!(sessions_val["data"]["sessions"][0]["sessionid"], sid);

    // Second /offer under max_session=1 -> busy=true
    let (_, busy_val) = req_json(
        &app,
        Request::builder()
            .method("POST")
            .uri("/offer")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                json!({ "sdp": offer_sdp, "type": "offer" }).to_string(),
            ))
            .unwrap(),
    )
    .await;
    assert_eq!(busy_val["code"], -1);
    assert_eq!(busy_val["busy"], true);

    // Second /whep under max_session=1 -> 503
    let whep_busy = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/whep")
                .header(header::CONTENT_TYPE, "application/sdp")
                .body(Body::from(offer_sdp.clone()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(whep_busy.status(), StatusCode::SERVICE_UNAVAILABLE);

    // End session frees slot
    let (_, end_val) = req_json(
        &app,
        Request::builder()
            .method("POST")
            .uri("/api/live/end")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(json!({ "sessionid": sid }).to_string()))
            .unwrap(),
    )
    .await;
    assert_eq!(end_val["code"], 0);
    assert!(!state.sessions.has_session(&sid));

    // Now /whep succeeds with 201 Created + X-Session-ID + SDP answer
    let whep_ok = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/whep?sessionid=custom-whep-1")
                .header(header::CONTENT_TYPE, "application/sdp")
                .body(Body::from(offer_sdp))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(whep_ok.status(), StatusCode::CREATED);
    assert_eq!(
        whep_ok.headers().get("x-session-id").unwrap().to_str().unwrap(),
        "custom-whep-1"
    );
    let body = axum::body::to_bytes(whep_ok.into_body(), usize::MAX).await.unwrap();
    assert!(String::from_utf8_lossy(&body).contains("v=0"));
}

async fn offer(app: &axum::Router, body: Value) -> Value {
    let request = Request::builder()
        .method("POST")
        .uri("/offer")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    req_json(app, request).await.1
}

#[tokio::test]
async fn console_connect_takes_over_a_session_left_open() {
    // a console tab left connected kept the only place, and "连接" in a new tab was refused
    let (_dir, state, app) = setup_test_env();
    let sdp = generate_client_sdp_offer().await;
    let old = offer(&app, json!({ "sdp": sdp, "type": "offer" })).await["sessionid"].as_str().unwrap().to_string();

    let viewer = offer(&app, json!({ "sdp": sdp, "type": "offer" })).await;
    assert_eq!(viewer["busy"], true, "a viewer page still waits its turn");

    let console = offer(&app, json!({ "sdp": sdp, "type": "offer", "take_over": true })).await;
    assert_eq!(console["type"], "answer");
    let new = console["sessionid"].as_str().unwrap();
    assert!(!state.sessions.has_session(&old), "the session left open is ended");
    assert!(state.sessions.has_session(new));
}

async fn obs_offer(app: &axum::Router, sdp: &str, pair: &str, rev: Option<u64>) -> Value {
    let mut body = json!({ "sdp": sdp, "type": "offer", "obs_pair": pair });
    if let Some(rev) = rev {
        body["obs_rev"] = json!(rev.to_string());
    }
    let request = Request::builder()
        .method("POST")
        .uri("/api/console/obs/offer")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    req_json(app, request).await.1
}

#[tokio::test]
async fn the_latest_configured_obs_source_takes_the_place() {
    // OBS kept an old browser source running (another scene, or restored on restart): it held the
    // only place and the source just set up by 一键配置 stayed on 「主播正在重连…」
    let (_dir, state, app) = setup_test_env();
    let sdp = generate_client_sdp_offer().await;
    let old_pair = "4dd86df74b284de80c375f57c8cca30c";
    let new_pair = "abf30898bcf5ceca149c92d7cf5998d7";

    let old = obs_offer(&app, &sdp, old_pair, None).await["sessionid"].as_str().unwrap().to_string();
    let new = obs_offer(&app, &sdp, new_pair, Some(1_766_000_000_000)).await;
    assert_eq!(new["type"], "answer", "a later configuration takes over");
    let new_sid = new["sessionid"].as_str().unwrap().to_string();
    assert!(!state.sessions.has_session(&old), "the old source's session is ended");

    let back = obs_offer(&app, &sdp, old_pair, None).await;
    assert_eq!(back["busy"], true, "the old source does not take it back");
    assert_eq!(back["superseded"], true);
    assert!(state.sessions.has_session(&new_sid));

    let older = obs_offer(&app, &sdp, new_pair, Some(1_765_000_000_000)).await;
    assert_eq!(older["superseded"], true, "an earlier configuration of the same pairing waits too");

    let again = obs_offer(&app, &sdp, new_pair, Some(1_766_000_000_000)).await;
    assert_eq!(again["type"], "answer", "the same source reconnecting replaces its own stale session");
    assert!(!state.sessions.has_session(&new_sid));
}

async fn obs_pair(app: &axum::Router, candidate: Option<&str>, origin: Option<&str>) -> (StatusCode, Value) {
    let uri = match candidate {
        Some(c) => format!("/api/console/obs/pair?candidate={c}"),
        None => "/api/console/obs/pair".into(),
    };
    let mut req = Request::builder().uri(uri).header(header::HOST, "192.168.1.9:18231");
    if let Some(origin) = origin {
        req = req.header(header::ORIGIN, origin);
    }
    req_json(app, req.body(Body::empty()).unwrap()).await
}

#[tokio::test]
async fn the_stream_page_and_the_preview_page_share_one_obs_pairing() {
    // the pairing lived in each page's localStorage: the stream page opened over http and the
    // preview page over https (or on another computer) had different ids and never paired
    let (_dir, _state, app) = setup_test_env();
    let kept = "4dd86df74b284de80c375f57c8cca30c";
    let (status, first) = obs_pair(&app, Some(kept), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(first["data"]["pair"], kept, "the id a browser already put in OBS is kept");
    let (_, other) = obs_pair(&app, Some("abf30898bcf5ceca149c92d7cf5998d7"), None).await;
    assert_eq!(other["data"]["pair"], kept, "every page gets the same one");
    let (_, plain) = obs_pair(&app, None, None).await;
    assert_eq!(plain["data"]["pair"], kept);

    let (status, _) = obs_pair(&app, None, Some("https://evil.example")).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "not for another site's page");
}

#[tokio::test]
async fn the_obs_source_connected_now_decides_the_pairing() {
    // the browser that asks first may hold another old id than the one in OBS
    let (_dir, _state, app) = setup_test_env();
    let sdp = generate_client_sdp_offer().await;
    let in_obs = "abf30898bcf5ceca149c92d7cf5998d7";
    assert_eq!(obs_offer(&app, &sdp, in_obs, None).await["type"], "answer");
    let (_, got) = obs_pair(&app, Some("4dd86df74b284de80c375f57c8cca30c"), None).await;
    assert_eq!(got["data"]["pair"], in_obs);
}

#[tokio::test]
async fn a_new_obs_pairing_is_made_when_no_page_has_one() {
    let (_dir, _state, app) = setup_test_env();
    let (_, made) = obs_pair(&app, Some("not-an-id"), None).await;
    let pair = made["data"]["pair"].as_str().unwrap().to_string();
    assert!(pair.len() == 32 && pair.bytes().all(|b| b.is_ascii_hexdigit()), "{pair}");
    assert_eq!(obs_pair(&app, None, None).await.1["data"]["pair"], pair.as_str());
}

#[tokio::test]
async fn an_obs_source_does_not_take_a_viewers_place() {
    let (_dir, state, app) = setup_test_env();
    let sdp = generate_client_sdp_offer().await;
    let viewer = offer(&app, json!({ "sdp": sdp, "type": "offer" })).await["sessionid"].as_str().unwrap().to_string();

    let obs = obs_offer(&app, &sdp, "abf30898bcf5ceca149c92d7cf5998d7", Some(1_766_000_000_000)).await;
    assert_eq!(obs["busy"], true);
    assert_ne!(obs["superseded"], true);
    assert!(state.sessions.has_session(&viewer));
}

fn assert_mp4_playback(path: &Path) {
    let audio = Command::new("ffmpeg").args(["-v","error","-i"]).arg(path)
        .args(["-map","0:a:0","-f","s16le","-"]).output().unwrap();
    assert!(audio.status.success());
    assert!(audio.stdout.chunks_exact(2)
        .any(|sample| i16::from_le_bytes(sample.try_into().unwrap()).unsigned_abs() > 500),
        "recorded audio does not contain audible playback");
    let video = Command::new("ffmpeg").args(["-v","error","-i"]).arg(path)
        .args(["-map","0:v:0","-f","framemd5","-"]).output().unwrap();
    assert!(video.status.success());
    let hashes: std::collections::HashSet<_> = std::str::from_utf8(&video.stdout).unwrap()
        .lines().filter(|line| !line.starts_with('#')).filter_map(|line| line.rsplit(',').next()).collect();
    assert!(hashes.len() > 1, "recorded video did not change frames");
}

#[tokio::test]
async fn v11_echo_read_direct_interrupt_and_read_video_mp4() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (mock_url, counters) = spawn_mock_externals().await;
    unsafe {
        std::env::set_var("VOXCPM_URL", &mock_url);
    }

    let (_dir, state, app) = setup_test_env();
    state
        .settings
        .save(&json!({
            "keys": { "deepseek": "sk-test-key" },
            "base_urls": { "deepseek": format!("{mock_url}/v1") },
            "roles": { "read": { "provider": "deepseek", "model": "deepseek-flash", "thinking": "off" } }
        }))
        .unwrap();

    let opt = SessionOpt::from_config(&state.config_snapshot(), "sid-v11", Some("test_host".into()));
    let sid = state.sessions.create_session(opt).unwrap();
    let session = state.sessions.get_session(&sid).unwrap();
    let (_sub_id, mut rx) = session.subscribe_sse();

    // 1. Echo direct=false -> produces SSE start, end, read_video + valid H.264/AAC MP4
    let (_, val) = req_json(
        &app,
        Request::builder()
            .method("POST")
            .uri("/human")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                json!({ "sessionid": sid, "type": "echo", "text": "大家好，这是一段朗读测试。", "direct": false }).to_string(),
            ))
            .unwrap(),
    )
    .await;
    assert_eq!(val["code"], 0);
    let read_id = val["data"]["read_id"].as_str().unwrap().to_string();
    assert_eq!(read_id.len(), 24);

    let mut events = Vec::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    while tokio::time::Instant::now() < deadline {
        if let Ok(Some(msg)) = tokio::time::timeout(Duration::from_millis(500), rx.recv()).await {
            let v: Value = serde_json::from_str(&msg).unwrap();
            let done = v.get("status").and_then(|s| s.as_str()) == Some("read_video");
            events.push(v);
            if done {
                break;
            }
        }
    }
    assert!(events.iter().any(|e| e["status"] == "start"));
    assert!(events.iter().any(|e| e["status"] == "end"));
    let rv_evt = events.iter().find(|e| e["status"] == "read_video").expect("missing read_video SSE");
    let url = rv_evt["url"].as_str().expect("missing read_video url");
    assert_eq!(url, format!("/api/console/read_video/{read_id}"));

    // Download MP4 and verify with ffprobe
    let dl = app
        .clone()
        .oneshot(Request::builder().uri(url).body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(dl.status(), StatusCode::OK);
    let mp4_path = state.paths.read_videos_dir.join(format!("{read_id}.mp4"));
    assert!(mp4_path.is_file());
    let probe = Command::new("ffprobe")
        .args(["-v", "error", "-show_entries", "stream=codec_name", "-of", "default=nw=1", mp4_path.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(probe.status.success(), "ffprobe failed: {}", String::from_utf8_lossy(&probe.stderr));
    let out = String::from_utf8_lossy(&probe.stdout);
    assert!(out.contains("h264"), "expected h264 stream, got: {out}");
    assert!(out.contains("aac"), "expected aac stream, got: {out}");
    assert_mp4_playback(&mp4_path);
    assert_eq!(session.history.lock().unwrap().back().unwrap()["content"], "大家好，这是一段朗读测试。");

    // 2. Echo direct=true -> AI inserts [开心] preserving all words
    *counters.llm_reply.lock().unwrap() = "[开心]你好世界。".to_string();
    let (_, val2) = req_json(
        &app,
        Request::builder()
            .method("POST")
            .uri("/human")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                json!({ "sessionid": sid, "type": "echo", "text": "你好世界。", "direct": true }).to_string(),
            ))
            .unwrap(),
    )
    .await;
    assert_eq!(val2["code"], 0);
    let mut saw_direct = false;
    let deadline2 = tokio::time::Instant::now() + Duration::from_secs(15);
    while tokio::time::Instant::now() < deadline2 {
        if let Ok(Some(msg)) = tokio::time::timeout(Duration::from_millis(500), rx.recv()).await {
            let v: Value = serde_json::from_str(&msg).unwrap();
            if v["status"] == "direct" && v["ok"] == true {
                saw_direct = true;
            }
            if v["status"] == "read_video" {
                break;
            }
        }
    }
    assert!(saw_direct, "expected direct=true SSE event");

    // 3. Interrupt active reading -> emits read_video error event
    session.set_active_read_id(Some("abcdef0123456789abcdef01".to_string()));
    let (_, int_val) = req_json(
        &app,
        Request::builder()
            .method("POST")
            .uri("/interrupt_talk")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(json!({ "sessionid": sid }).to_string()))
            .unwrap(),
    )
    .await;
    assert_eq!(int_val["code"], 0);
    let int_msg = tokio::time::timeout(Duration::from_secs(2), rx.recv()).await.unwrap().unwrap();
    let int_evt: Value = serde_json::from_str(&int_msg).unwrap();
    assert_eq!(int_evt["status"], "read_video");
    assert!(int_evt["error"].as_str().unwrap().contains("被打断"));
}

#[tokio::test]
async fn v11c_cue_sheet_is_not_spoken_and_a_preview_reading_is_not_recorded() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (mock_url, counters) = spawn_mock_externals().await;
    unsafe {
        std::env::set_var("VOXCPM_URL", &mock_url);
    }
    let (_dir, state, app) = setup_test_env();
    state
        .settings
        .save(&json!({
            "keys": { "deepseek": "sk-test-key" },
            "base_urls": { "deepseek": format!("{mock_url}/v1") },
            "roles": { "read": { "provider": "deepseek", "model": "deepseek-flash", "thinking": "off" } }
        }))
        .unwrap();
    let opt = SessionOpt::from_config(&state.config_snapshot(), "sid-v11c", Some("test_host".into()));
    let sid = state.sessions.create_session(opt).unwrap();
    let session = state.sessions.get_session(&sid).unwrap();
    let (_sub_id, mut rx) = session.subscribe_sse();
    let post = |uri: &str, body: Value| {
        Request::builder()
            .method("POST")
            .uri(uri)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body.to_string()))
            .unwrap()
    };

    // The cue sheet: the directed script as cues, the host's tags, and nothing said.
    *counters.llm_reply.lock().unwrap() = "[自然][比心]你好世界。".to_string();
    let (_, cues) = req_json(&app, post("/api/console/direct", json!({ "sessionid": sid, "text": "你好世界。" }))).await;
    assert_eq!(cues["code"], 0, "{cues}");
    assert_eq!(cues["data"]["script"], "[自然][比心]你好世界。");
    assert_eq!(cues["data"]["problem"], Value::Null);
    assert_eq!(cues["data"]["cues"][0], json!({ "text": "你好世界。", "mood": "自然", "actions": ["比心"], "pause": null }));
    assert_eq!(cues["data"]["moods"], json!(["自然"]));
    assert_eq!(cues["data"]["actions"], json!(["比心", "招手"]));
    assert!(tokio::time::timeout(Duration::from_millis(800), rx.recv()).await.is_err(), "the cue sheet was spoken");
    // plain: split as written, the user's own tags kept; a director would have changed the words
    *counters.llm_reply.lock().unwrap() = "[比心]完全不同的话。".to_string();
    let (_, plain) = req_json(&app, post("/api/console/direct", json!({ "sessionid": sid, "text": "[招手]你好世界。", "plain": true }))).await;
    assert_eq!(plain["data"]["script"], "[招手]你好世界。");
    assert_eq!(plain["data"]["problem"], Value::Null);
    assert_eq!(plain["data"]["cues"][0]["actions"], json!(["招手"]));
    let (_, empty) = req_json(&app, post("/api/console/direct", json!({ "sessionid": sid, "text": "  " }))).await;
    assert_ne!(empty["code"], 0);

    // A reading with record: false is spoken but leaves no video.
    let (_, val) = req_json(
        &app,
        post("/human", json!({ "sessionid": sid, "type": "echo", "text": "大家好，这是一段预览朗读。", "record": false })),
    )
    .await;
    assert_eq!(val["code"], 0);
    let mut events = Vec::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while tokio::time::Instant::now() < deadline {
        if let Ok(Some(msg)) = tokio::time::timeout(Duration::from_millis(500), rx.recv()).await {
            let v: Value = serde_json::from_str(&msg).unwrap();
            let done = v["status"] == "end";
            events.push(v);
            if done {
                break;
            }
        }
    }
    assert!(events.iter().any(|e| e["status"] == "start"), "{events:?}");
    tokio::time::sleep(Duration::from_millis(500)).await;
    while let Ok(msg) = rx.try_recv() {
        events.push(serde_json::from_str(&msg).unwrap());
    }
    assert!(!events.iter().any(|e| e["status"] == "read_video"), "{events:?}");
    assert!(session.active_read_id.lock().unwrap().is_none());
    let videos = std::fs::read_dir(&state.paths.read_videos_dir).map(|d| d.count()).unwrap_or(0);
    assert_eq!(videos, 0);
}

#[tokio::test]
async fn v11b_humanaudio_record_actions_and_idle_chat() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (mock_url, counters) = spawn_mock_externals().await;
    unsafe {
        std::env::set_var("VOXCPM_URL", &mock_url);
    }

    let (_dir, state, app) = setup_test_env();
    state
        .settings
        .save(&json!({
            "keys": { "deepseek": "sk-test-key" },
            "base_urls": { "deepseek": format!("{mock_url}/v1") }
        }))
        .unwrap();
    *counters.llm_reply.lock().unwrap() = "大家今天过得怎么样呀？".to_string();

    let opt = SessionOpt::from_config(&state.config_snapshot(), "sid-v11b", Some("test_host".into()));
    let sid = state.sessions.create_session(opt).unwrap();
    let session = state.sessions.get_session(&sid).unwrap();
    let (_sub, mut rx) = session.subscribe_sse();

    // B6 + B10: /humanaudio with valid WAV
    let wav = minimal_wav_16k_bytes(250);
    let boundary = "----BOUNDARY11B";
    let body = multipart_body(
        boundary,
        &[
            ("sessionid", None, None, sid.as_bytes()),
            ("file", Some("speech.wav"), Some("audio/wav"), &wav),
        ],
    );
    let (_, ha_val) = req_json(
        &app,
        Request::builder()
            .method("POST")
            .uri("/humanaudio")
            .header(header::CONTENT_TYPE, format!("multipart/form-data; boundary={boundary}"))
            .body(Body::from(body))
            .unwrap(),
    )
    .await;
    assert_eq!(ha_val["code"], 0);

    tokio::time::sleep(Duration::from_millis(80)).await;
    let (_, spk_now) = req_json(
        &app,
        Request::builder()
            .method("POST")
            .uri("/is_speaking")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(json!({ "sessionid": sid }).to_string()))
            .unwrap(),
    )
    .await;
    assert_eq!(spk_now["data"], true);

    tokio::time::sleep(Duration::from_millis(350)).await;
    let (_, spk_after) = req_json(
        &app,
        Request::builder()
            .method("POST")
            .uri("/is_speaking")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(json!({ "sessionid": sid }).to_string()))
            .unwrap(),
    )
    .await;
    assert_eq!(spk_after["data"], false);

    // B8 + B9: /record start_record -> admin/sessions recording==true -> end_record -> /record/{sid} ffprobe valid
    let (_, rec_start) = req_json(
        &app,
        Request::builder()
            .method("POST")
            .uri("/record")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(json!({ "sessionid": sid, "type": "start_record" }).to_string()))
            .unwrap(),
    )
    .await;
    assert_eq!(rec_start["code"], 0);

    let (_, admin_s) = req_json(
        &app,
        Request::builder().uri("/api/admin/sessions").body(Body::empty()).unwrap(),
    )
    .await;
    assert_eq!(admin_s["data"]["sessions"][0]["recording"], true);

    let audio = multipart_body(boundary, &[
        ("sessionid", None, None, sid.as_bytes()),
        ("file", Some("speech.wav"), Some("audio/wav"), &wav)
    ]);
    let request = Request::builder().method("POST").uri("/humanaudio")
        .header(header::CONTENT_TYPE, format!("multipart/form-data; boundary={boundary}"))
        .body(Body::from(audio)).unwrap();
    assert_eq!(req_json(&app, request).await.1["code"], 0);
    tokio::time::sleep(Duration::from_millis(450)).await;

    let (_, rec_end) = req_json(
        &app,
        Request::builder()
            .method("POST")
            .uri("/record")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(json!({ "sessionid": sid, "type": "end_record" }).to_string()))
            .unwrap(),
    )
    .await;
    assert_eq!(rec_end["code"], 0);

    let rec_dl = app
        .clone()
        .oneshot(Request::builder().uri(format!("/record/{sid}")).body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(rec_dl.status(), StatusCode::OK);
    let rec_path = state.paths.record_dir.join(format!("{sid}.mp4"));
    let probe = Command::new("ffprobe")
        .args(["-v", "error", rec_path.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(probe.status.success());

    assert_mp4_playback(&rec_path);

    // D12: play action + cooldown + unknown action error
    let (_, act_ok) = req_json(
        &app,
        Request::builder()
            .method("POST")
            .uri("/api/console/action")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(json!({ "sessionid": sid, "action": "wave" }).to_string()))
            .unwrap(),
    )
    .await;
    assert_eq!(act_ok["code"], 0);
    assert_eq!(act_ok["data"]["result"], "played");

    let (_, act_cd) = req_json(
        &app,
        Request::builder()
            .method("POST")
            .uri("/api/console/action")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(json!({ "sessionid": sid, "action": "wave" }).to_string()))
            .unwrap(),
    )
    .await;
    assert_eq!(act_cd["data"]["result"], "cooldown");

    let (_, act_bad) = req_json(
        &app,
        Request::builder()
            .method("POST")
            .uri("/api/console/action")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(json!({ "sessionid": sid, "action": "nonexistent_action" }).to_string()))
            .unwrap(),
    )
    .await;
    assert_eq!(act_bad["code"], -1);

    // D13: random action interval + invalid every
    let (_, rnd_on) = req_json(
        &app,
        Request::builder()
            .method("POST")
            .uri("/api/console/action/random")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(json!({ "sessionid": sid, "every": 15 }).to_string()))
            .unwrap(),
    )
    .await;
    assert_eq!(rnd_on["code"], 0);
    assert_eq!(rnd_on["data"]["every"], 15.0);

    let (_, rnd_bad) = req_json(
        &app,
        Request::builder()
            .method("POST")
            .uri("/api/console/action/random")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(json!({ "sessionid": sid, "every": "not-a-num" }).to_string()))
            .unwrap(),
    )
    .await;
    assert_eq!(rnd_bad["code"], -1);

    // D14: idle chat fires spontaneous=true event, then turns off
    let (_, ic_on) = req_json(
        &app,
        Request::builder()
            .method("POST")
            .uri("/api/console/idle_chat")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(json!({ "sessionid": sid, "every": 0.4 }).to_string()))
            .unwrap(),
    )
    .await;
    assert_eq!(ic_on["code"], 0);

    let mut saw_spontaneous = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while tokio::time::Instant::now() < deadline {
        if let Ok(Some(msg)) = tokio::time::timeout(Duration::from_millis(500), rx.recv()).await {
            let v: Value = serde_json::from_str(&msg).unwrap();
            if v["status"] == "start" && v["spontaneous"] == true {
                saw_spontaneous = true;
                break;
            }
        }
    }
    assert!(saw_spontaneous, "expected idle_chat spontaneous start SSE");

    let (_, ic_off) = req_json(
        &app,
        Request::builder()
            .method("POST")
            .uri("/api/console/idle_chat")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(json!({ "sessionid": sid, "every": 0 }).to_string()))
            .unwrap(),
    )
    .await;
    assert_eq!(ic_off["code"], 0);
    assert_eq!(ic_off["data"]["every"], 0.0);
}

#[tokio::test]
async fn v12_live_chat_voice_stt_and_chatlog() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (mock_url, counters) = spawn_mock_externals().await;
    unsafe {
        std::env::set_var("VOXCPM_URL", &mock_url);
        std::env::set_var("STT_URL", &mock_url);
    }

    let (_dir, state, app) = setup_test_env();
    state
        .settings
        .save(&json!({
            "keys": { "deepseek": "sk-test-key" },
            "base_urls": { "deepseek": format!("{mock_url}/v1") }
        }))
        .unwrap();

    let host = state
        .live_hosts
        .publish(&json!({
            "avatar": "test_host",
            "name": "观众测试主播",
            "intro": "欢迎",
            "system_prompt": "你是亲切主播。",
            "tts": { "engine": "voxcpm2", "voice_id": "v1" }
        }))
        .unwrap();
    let opt = SessionOpt::from_config(&state.config_snapshot(), "sid-v12", Some("test_host".into()));
    let sid = state.sessions.create_session(opt).unwrap();
    let session = state.sessions.get_session(&sid).unwrap();
    let (_sub, mut rx) = session.subscribe_sse();

    // F6 transcribe_only=1 with punctuation-only -> empty text
    *counters.stt_reply.lock().unwrap() = "。。。！？".to_string();
    let (_, tr_punct) = req_json(
        &app,
        Request::builder()
            .method("POST")
            .uri(format!("/api/live/voice?sessionid={sid}&host={}&transcribe_only=1", host.id))
            .header(header::CONTENT_TYPE, "audio/wav")
            .body(Body::from(minimal_wav_16k_bytes(100)))
            .unwrap(),
    )
    .await;
    assert_eq!(tr_punct["code"], 0);
    assert_eq!(tr_punct["data"]["text"], "");

    // F6 STT failure -> voice not available
    *counters.stt_reply.lock().unwrap() = "__FAIL__".to_string();
    let (_, tr_fail) = req_json(
        &app,
        Request::builder()
            .method("POST")
            .uri(format!("/api/live/voice?sessionid={sid}&host={}", host.id))
            .header(header::CONTENT_TYPE, "audio/wav")
            .body(Body::from(minimal_wav_16k_bytes(100)))
            .unwrap(),
    )
    .await;
    assert_eq!(tr_fail["code"], -1);
    assert_eq!(tr_fail["msg"], "voice not available");

    // F6 full voice turn -> triggers LLM + VoxCPM2 + SSE start(seed=777)/end/reply_done
    *counters.stt_reply.lock().unwrap() = "今天天气真好".to_string();
    *counters.llm_reply.lock().unwrap() = "是呀，阳光明媚！".to_string();
    let (_, v_ok) = req_json(
        &app,
        Request::builder()
            .method("POST")
            .uri(format!("/api/live/voice?sessionid={sid}&host={}&reply_id=r1", host.id))
            .header(header::CONTENT_TYPE, "audio/wav")
            .body(Body::from(minimal_wav_16k_bytes(100)))
            .unwrap(),
    )
    .await;
    assert_eq!(v_ok["code"], 0);
    assert_eq!(v_ok["data"]["text"], "今天天气真好");

    let mut saw_seed = false;
    let mut saw_reply_done = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while tokio::time::Instant::now() < deadline {
        if let Ok(Some(msg)) = tokio::time::timeout(Duration::from_millis(400), rx.recv()).await {
            let v: Value = serde_json::from_str(&msg).unwrap();
            if v["status"] == "start" && v["seed"] == 777 {
                saw_seed = true;
            }
            if v["status"] == "reply_done" && v["reply_id"] == "r1" {
                saw_reply_done = true;
                break;
            }
        }
    }
    assert!(saw_seed, "expected VoxCPM2 seed=777 on start event");
    assert!(saw_reply_done, "expected reply_done event");

    // D15 chatlog contains viewer and avatar entries
    let (_, log_val) = req_json(
        &app,
        Request::builder()
            .uri(format!("/api/console/chatlog?sessionid={sid}"))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    let entries = log_val["data"]["entries"].as_array().unwrap();
    assert!(entries.iter().any(|e| e["role"] == "viewer" && e["text"] == "今天天气真好"));
    assert!(entries.iter().any(|e| e["role"] == "avatar" && e["text"] == "是呀，阳光明媚！"));

    // F5 validation: >200 chars rejected
    let long_text = "a".repeat(201);
    let (_, chat_err) = req_json(
        &app,
        Request::builder()
            .method("POST")
            .uri("/api/live/chat")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                json!({ "sessionid": sid, "host": host.id, "text": long_text }).to_string(),
            ))
            .unwrap(),
    )
    .await;
    assert_eq!(chat_err["code"], -1);
}

#[tokio::test]
async fn v13_scene_observe_cancel_and_vision_event_cooldown() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (mock_url, counters) = spawn_mock_externals().await;
    unsafe {
        std::env::set_var("VOXCPM_URL", &mock_url);
        std::env::set_var("VISION", "1");
    }

    let (_dir, state, app) = setup_test_env();
    state
        .settings
        .save(&json!({
            "keys": { "deepseek": "sk-test", "openai": "sk-oai" },
            "base_urls": { "deepseek": format!("{mock_url}/v1"), "openai": format!("{mock_url}/v1") }
        }))
        .unwrap();
    *counters.llm_reply.lock().unwrap() = "看到你在挥手啦！".to_string();

    let host = state
        .live_hosts
        .publish(&json!({
            "avatar": "test_host",
            "name": "视觉主播",
            "system_prompt": "你是主播。"
        }))
        .unwrap();
    let opt = SessionOpt::from_config(&state.config_snapshot(), "sid-v13", Some("test_host".into()));
    let sid = state.sessions.create_session(opt).unwrap();
    let session = state.sessions.get_session(&sid).unwrap();
    let (_sub, mut rx) = session.subscribe_sse();
    let jpeg = minimal_jpeg_bytes();

    // F7: /api/live/scene invalid non-JPEG -> code -1; valid JPEG -> code 0
    let (_, sc_bad) = req_json(
        &app,
        Request::builder()
            .method("POST")
            .uri(format!("/api/live/scene?sessionid={sid}&host={}&scene=s1", host.id))
            .body(Body::from("not-jpeg"))
            .unwrap(),
    )
    .await;
    assert_eq!(sc_bad["code"], -1);

    let (_, sc_ok) = req_json(
        &app,
        Request::builder()
            .method("POST")
            .uri(format!("/api/live/scene?sessionid={sid}&host={}&scene=s1", host.id))
            .body(Body::from(jpeg.clone()))
            .unwrap(),
    )
    .await;
    assert_eq!(sc_ok["code"], 0);

    // F8: /api/live/observe accepted:true + observation_thinking SSE
    let (_, obs1) = req_json(
        &app,
        Request::builder()
            .method("POST")
            .uri(format!("/api/live/observe?sessionid={sid}&host={}&epoch=1&scene=s1", host.id))
            .body(Body::from(jpeg.clone()))
            .unwrap(),
    )
    .await;
    assert_eq!(obs1["code"], 0);
    assert_eq!(obs1["data"]["accepted"], true);

    let first_evt: Value = serde_json::from_str(
        &tokio::time::timeout(Duration::from_secs(2), rx.recv()).await.unwrap().unwrap(),
    )
    .unwrap();
    assert_eq!(first_evt["status"], "observation_thinking");
    assert_eq!(first_evt["observation_epoch"], 1);

    // F9: DELETE /api/live/observe?epoch=1 closes epoch=1
    let (_, del_ok) = req_json(
        &app,
        Request::builder()
            .method("DELETE")
            .uri(format!("/api/live/observe?sessionid={sid}&host={}&epoch=1", host.id))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(del_ok["code"], 0);

    // Subsequent observe with closed epoch=1 -> accepted: false
    let (_, obs_closed) = req_json(
        &app,
        Request::builder()
            .method("POST")
            .uri(format!("/api/live/observe?sessionid={sid}&host={}&epoch=1", host.id))
            .body(Body::from(jpeg.clone()))
            .unwrap(),
    )
    .await;
    assert_eq!(obs_closed["data"]["accepted"], false);

    // DataChannel binary observation packet framing (<dIH 14 bytes + JSON caption + PCM)
    let cap = r#"{"id":"obs1","text":"你好"}"#;
    let pkt = encode_observation_packet(2.0, 640, Some(cap), &[1, 2, 3, 4]);
    assert_eq!(pkt.len(), 14 + cap.len() + 4);
    assert_eq!(f64::from_le_bytes(pkt[0..8].try_into().unwrap()), 2.0);
    assert_eq!(u32::from_le_bytes(pkt[8..12].try_into().unwrap()), 640);
    assert_eq!(u16::from_le_bytes(pkt[12..14].try_into().unwrap()) as usize, cap.len());

    // G3: /api/vision/event unknown kind -> 400; camera off -> 409; camera on -> accepted then cooldown
    let (st_bad, _) = req_json(
        &app,
        Request::builder()
            .method("POST")
            .uri("/api/vision/event")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(json!({ "client": "cam1", "kind": "dance" }).to_string()))
            .unwrap(),
    )
    .await;
    assert_eq!(st_bad, StatusCode::BAD_REQUEST);

    let (st_off, _) = req_json(
        &app,
        Request::builder()
            .method("POST")
            .uri("/api/vision/event")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(json!({ "client": "cam1", "kind": "wave" }).to_string()))
            .unwrap(),
    )
    .await;
    assert_eq!(st_off, StatusCode::CONFLICT);

    // Turn camera on by posting a frame
    let (st_f, _) = req_json(
        &app,
        Request::builder()
            .method("POST")
            .uri(format!("/api/vision/frame?client=cam1&sessionid={sid}&host={}", host.id))
            .body(Body::from(jpeg))
            .unwrap(),
    )
    .await;
    assert_eq!(st_f, StatusCode::OK);

    let (st_ev1, ev1) = req_json(
        &app,
        Request::builder()
            .method("POST")
            .uri("/api/vision/event")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(json!({ "client": "cam1", "kind": "wave" }).to_string()))
            .unwrap(),
    )
    .await;
    assert_eq!(st_ev1, StatusCode::OK);
    assert_eq!(ev1["data"]["accepted"], true);

    let (st_ev2, ev2) = req_json(
        &app,
        Request::builder()
            .method("POST")
            .uri("/api/vision/event")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(json!({ "client": "cam1", "kind": "wave" }).to_string()))
            .unwrap(),
    )
    .await;
    assert_eq!(st_ev2, StatusCode::OK);
    assert_eq!(ev2["data"]["accepted"], false);
    assert!(ev2["data"]["wait"].as_f64().unwrap() > 0.0);
}

#[tokio::test]
async fn v14_tag_filter_photo_desk_and_work_desk() {
    // Unit check TagFilter
    let mut tf = TagFilter::new();
    let spoken = tf.feed("[拍照:阳光微笑]等我拍一张[处理文件:总结要点]给你看") + &tf.flush();
    assert_eq!(spoken, "等我拍一张给你看");
    assert_eq!(tf.items.len(), 2);
    assert_eq!(tf.items[0], ("photo".to_string(), "阳光微笑".to_string()));
    assert_eq!(tf.items[1], ("work".to_string(), "总结要点".to_string()));

    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (mock_url, counters) = spawn_mock_externals().await;
    unsafe {
        std::env::set_var("VOXCPM_URL", &mock_url);
        std::env::set_var("TUQU_BASE_URL", &mock_url);
        std::env::set_var("CHAT_PHOTO", "1");
        std::env::set_var("CHAT_WORK", "1");
    }

    let (_dir, state, app) = setup_test_env();
    state
        .settings
        .save(&json!({
            "keys": { "deepseek": "sk-test", "tuqu": "tq-test-key" },
            "base_urls": { "deepseek": format!("{mock_url}/v1") }
        }))
        .unwrap();

    let host = state
        .live_hosts
        .publish(&json!({
            "avatar": "test_host",
            "name": "出图主播",
            "system_prompt": "你是主播。"
        }))
        .unwrap();
    let opt = SessionOpt::from_config(&state.config_snapshot(), "sid-v14", Some("test_host".into()));
    let sid = state.sessions.create_session(opt).unwrap();
    let session = state.sessions.get_session(&sid).unwrap();
    let (_sub, mut rx) = session.subscribe_sse();

    // 1. Trigger [拍照:...] -> saves photo-*.png + SSE chat pending -> done + GET /api/console/photo/... 200
    *counters.llm_reply.lock().unwrap() = "[拍照:在咖啡馆微笑自拍]好呀，等我拍一张给你！".to_string();
    let (_, c1) = req_json(
        &app,
        Request::builder()
            .method("POST")
            .uri("/api/live/chat")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                json!({ "sessionid": sid, "host": host.id, "text": "拍张自拍" }).to_string(),
            ))
            .unwrap(),
    )
    .await;
    assert_eq!(c1["code"], 0);

    let mut photo_url = None;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while tokio::time::Instant::now() < deadline {
        if let Ok(Some(msg)) = tokio::time::timeout(Duration::from_millis(400), rx.recv()).await {
            let v: Value = serde_json::from_str(&msg).unwrap();
            // the console and viewer pages read the entry's fields at the top of the event (Python chat_log)
            if v["status"] == "chat" && v["kind"] == "photo" && v["state"] == "done" {
                photo_url = v["url"].as_str().map(str::to_string);
                break;
            }
        }
    }
    let url = photo_url.expect("expected photo done SSE with url");
    let dl = app
        .clone()
        .oneshot(Request::builder().uri(&url).body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(dl.status(), StatusCode::OK);
    let img_bytes = axum::body::to_bytes(dl.into_body(), usize::MAX).await.unwrap();
    assert!(img_bytes.starts_with(b"\x89PNG"));

    // 2. Upload text attachment -> send chat -> WorkDesk runs pending -> done(result)
    let boundary = "----BOUNDARY14";
    let body = multipart_body(
        boundary,
        &[("file", Some("notes.txt"), Some("text/plain"), "季度营收 1200 万".as_bytes())],
    );
    let (_, att_val) = req_json(
        &app,
        Request::builder()
            .method("POST")
            .uri(format!("/api/live/attach?sessionid={sid}&host={}", host.id))
            .header(header::CONTENT_TYPE, format!("multipart/form-data; boundary={boundary}"))
            .body(Body::from(body))
            .unwrap(),
    )
    .await;
    assert_eq!(att_val["code"], 0);
    let att_id = att_val["data"]["id"].as_str().unwrap().to_string();

    *counters.llm_reply.lock().unwrap() = "## 要点总结\n- 季度营收 1200 万".to_string();
    let (_, c2) = req_json(
        &app,
        Request::builder()
            .method("POST")
            .uri("/api/live/chat")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                json!({ "sessionid": sid, "host": host.id, "text": "帮我总结这个文件", "attachments": [att_id] }).to_string(),
            ))
            .unwrap(),
    )
    .await;
    assert_eq!(c2["code"], 0);

    let mut work_done = None;
    let deadline2 = tokio::time::Instant::now() + Duration::from_secs(5);
    while tokio::time::Instant::now() < deadline2 {
        if let Ok(Some(msg)) = tokio::time::timeout(Duration::from_millis(400), rx.recv()).await {
            let v: Value = serde_json::from_str(&msg).unwrap();
            if v["status"] == "chat" && v["kind"] == "work" && v["state"] == "done" {
                work_done = v["result"].as_str().map(str::to_string);
                break;
            }
        }
    }
    assert!(work_done.expect("expected work done SSE").contains("1200 万"));
}

#[tokio::test]
async fn console_chat_host_takes_photos_like_the_live_page() {
    // The console's /human chat is told about [拍照:] and acts on it, as in Python (photos on unless
    // a request turns them off), not only the live page's /api/live/chat
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (mock_url, counters) = spawn_mock_externals().await;
    unsafe {
        std::env::set_var("VOXCPM_URL", &mock_url);
        std::env::set_var("TUQU_BASE_URL", &mock_url);
        std::env::set_var("CHAT_PHOTO", "1");
    }
    let (_dir, state, app) = setup_test_env();
    state
        .settings
        .save(&json!({
            "keys": { "deepseek": "sk-test", "tuqu": "tq-test-key" },
            "base_urls": { "deepseek": format!("{mock_url}/v1") }
        }))
        .unwrap();
    let opt = SessionOpt::from_config(&state.config_snapshot(), "sid-console-photo", Some("test_host".into()));
    let sid = state.sessions.create_session(opt).unwrap();
    let session = state.sessions.get_session(&sid).unwrap();
    let (_sub, mut rx) = session.subscribe_sse();

    *counters.llm_reply.lock().unwrap() = "[拍照:毕业典礼上穿学士服微笑]好呀，等我找一张给你！".to_string();
    let (_, val) = req_json(
        &app,
        Request::builder()
            .method("POST")
            .uri("/human")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(json!({ "sessionid": sid, "type": "chat", "text": "给我发一张你大学毕业照" }).to_string()))
            .unwrap(),
    )
    .await;
    assert_eq!(val["code"], 0);

    let mut photo_url = None;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while tokio::time::Instant::now() < deadline {
        if let Ok(Some(msg)) = tokio::time::timeout(Duration::from_millis(400), rx.recv()).await {
            let v: Value = serde_json::from_str(&msg).unwrap();
            if v["status"] == "chat" && v["kind"] == "photo" && v["state"] == "done" {
                photo_url = v["url"].as_str().map(str::to_string);
                break;
            }
        }
    }
    assert!(photo_url.is_some(), "the console host's [拍照:] tag made no photo");
}

#[tokio::test]
async fn v15_settings_models_test_integrations_and_confirm_state_machine() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (mock_url, counters) = spawn_mock_externals().await;
    let (_dir, state, app) = setup_test_env();

    // C3: /api/settings/models without key -> code -1
    let (_, no_key) = req_json(
        &app,
        Request::builder()
            .method("POST")
            .uri("/api/settings/models")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(json!({ "provider": "deepseek" }).to_string()))
            .unwrap(),
    )
    .await;
    assert_eq!(no_key["code"], -1);

    // Save keys + mock base_urls for deepseek and gemini
    state
        .settings
        .save(&json!({
            "keys": { "deepseek": "sk-ds", "gemini": "gm-key" },
            "base_urls": {
                "deepseek": format!("{mock_url}/v1"),
                "gemini": format!("{mock_url}/v1beta")
            }
        }))
        .unwrap();

    // C3: DeepSeek models filtered & known first
    let (_, ds_models) = req_json(
        &app,
        Request::builder()
            .method("POST")
            .uri("/api/settings/models")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(json!({ "provider": "deepseek" }).to_string()))
            .unwrap(),
    )
    .await;
    assert_eq!(ds_models["code"], 0);
    let list: Vec<&str> = ds_models["data"]["models"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert_eq!(list, vec!["deepseek-flash", "deepseek-chat", "z-custom-model"]);

    // C3: Gemini models filtered & known first
    let (_, gm_models) = req_json(
        &app,
        Request::builder()
            .method("POST")
            .uri("/api/settings/models")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(json!({ "provider": "gemini" }).to_string()))
            .unwrap(),
    )
    .await;
    assert_eq!(gm_models["code"], 0);
    let glist: Vec<&str> = gm_models["data"]["models"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert_eq!(glist, vec!["gemini-3.5-flash", "gemini-custom"]);

    // C4: /api/settings/test
    *counters.llm_reply.lock().unwrap() = "你好呀！".to_string();
    let (_, test_ok) = req_json(
        &app,
        Request::builder()
            .method("POST")
            .uri("/api/settings/test")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(json!({ "role": "chat" }).to_string()))
            .unwrap(),
    )
    .await;
    assert_eq!(test_ok["code"], 0);
    assert_eq!(test_ok["data"]["answer"], "你好呀！");
    assert!(test_ok["data"]["seconds"].is_number());

    // H5 + H6: HTTP Skill + Command Skill + HTTP MCP
    let (_, _) = req_json(
        &app,
        Request::builder()
            .method("POST")
            .uri("/api/integrations/skill")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                json!({
                    "name": "service-hub",
                    "type": "http",
                    "url": format!("{mock_url}/skill"),
                    "description": "mock hub"
                })
                .to_string(),
            ))
            .unwrap(),
    )
    .await;
    let (_, sk_test) = req_json(
        &app,
        Request::builder()
            .method("POST")
            .uri("/api/integrations/skill/service-hub/test")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(sk_test["code"], 0);
    assert_eq!(sk_test["data"]["kind"], "skill");

    let (_, sk_inv) = req_json(
        &app,
        Request::builder()
            .method("POST")
            .uri("/api/integrations/skill/service-hub/invoke")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(json!({ "arguments": { "ping": 1 } }).to_string()))
            .unwrap(),
    )
    .await;
    assert_eq!(sk_inv["code"], 0);
    assert_eq!(sk_inv["data"]["result"]["result"]["echoed"]["arguments"]["ping"], 1);

    // MCP HTTP test & invoke
    let (_, _) = req_json(
        &app,
        Request::builder()
            .method("POST")
            .uri("/api/integrations/mcp")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                json!({
                    "name": "uno-task-service",
                    "type": "http",
                    "url": format!("{mock_url}/mcp")
                })
                .to_string(),
            ))
            .unwrap(),
    )
    .await;
    let (_, mcp_test) = req_json(
        &app,
        Request::builder()
            .method("POST")
            .uri("/api/integrations/mcp/uno-task-service/test")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(mcp_test["code"], 0);
    assert_eq!(mcp_test["data"]["tools"].as_array().unwrap().len(), 2);

    let (_, mcp_inv) = req_json(
        &app,
        Request::builder()
            .method("POST")
            .uri("/api/integrations/mcp/uno-task-service/invoke")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                json!({ "tool": "echo", "arguments": { "hello": "world" } }).to_string(),
            ))
            .unwrap(),
    )
    .await;
    assert_eq!(mcp_inv["code"], 0);
    assert_eq!(mcp_inv["data"]["result"]["tool"], "echo");

    // Confirmation state machine: uno_task & service_hub
    assert_eq!(classify_reply("确认提交"), "confirm");
    assert_eq!(classify_reply("不要提交"), "deny");
    assert_eq!(classify_reply("改一下标题"), "modify");

    let mut confirm = ConfirmState::default();
    let draft_say = confirm
        .propose_uno(&json!({ "title": "测试任务", "body": "做完测试", "priority": 2 }))
        .unwrap();
    assert!(draft_say.contains("测试任务"));
    assert_eq!(counters.mcp_submitted.lock().unwrap().len(), 0);

    // Viewer denies -> cancelled, zero submit_task calls
    let cancel_msg = confirm
        .handle_viewer_turn("算了不提交", &state.integrations, &state.paths.repo_root)
        .await
        .unwrap();
    assert!(cancel_msg.contains("取消"));
    assert_eq!(counters.mcp_submitted.lock().unwrap().len(), 0);

    // Re-propose -> viewer confirms -> exactly 1 submit_task call
    let _ = confirm
        .propose_uno(&json!({ "title": "测试任务2", "body": "内容" }))
        .unwrap();
    let ok_msg = confirm
        .handle_viewer_turn("确认提交", &state.integrations, &state.paths.repo_root)
        .await
        .unwrap();
    assert!(ok_msg.contains("已提交"));
    assert_eq!(counters.mcp_submitted.lock().unwrap().len(), 1);

    // service_hub stop confirmation
    let before_calls = counters.skill_calls.lock().unwrap().len();
    let _ = confirm.propose_svc_stop("livetalking", "端口 8010").unwrap();
    let stop_cancel = confirm
        .handle_viewer_turn("别停", &state.integrations, &state.paths.repo_root)
        .await
        .unwrap();
    assert!(stop_cancel.contains("取消"));
    assert_eq!(counters.skill_calls.lock().unwrap().len(), before_calls);

    let _ = confirm.propose_svc_stop("livetalking", "端口 8010").unwrap();
    let stop_ok = confirm
        .handle_viewer_turn("确认停止", &state.integrations, &state.paths.repo_root)
        .await
        .unwrap();
    assert!(stop_ok.contains("已停止"));
    assert_eq!(counters.skill_calls.lock().unwrap().len(), before_calls + 1);
}

#[tokio::test]
async fn v16_roles_voxcpm_phrases() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (mock_url, counters) = spawn_mock_externals().await;
    unsafe {
        std::env::set_var("VOXCPM_URL", &mock_url);
        std::env::set_var("TUQU_BASE_URL", &mock_url);
    }

    let (_dir, state, app) = setup_test_env();
    state
        .settings
        .save(&json!({
            "keys": { "deepseek": "sk-ds", "tuqu": "tq-key" },
            "base_urls": { "deepseek": format!("{mock_url}/v1") }
        }))
        .unwrap();

    // D2: /api/console/voices
    let boundary = "----BOUNDARY_V";
    let body = multipart_body(
        boundary,
        &[
            ("name", None, None, "新音色".as_bytes()),
            ("audio", Some("ref.wav"), Some("audio/wav"), &minimal_wav_16k_bytes(100)),
        ],
    );
    let (_, v_add) = req_json(
        &app,
        Request::builder()
            .method("POST")
            .uri("/api/console/voices")
            .header(header::CONTENT_TYPE, format!("multipart/form-data; boundary={boundary}"))
            .body(Body::from(body))
            .unwrap(),
    )
    .await;
    assert_eq!(v_add["code"], 0);
    assert_eq!(v_add["data"]["id"], "v_cloned");

    // D3: /api/console/voices/design (negative seed error + valid seed ok)
    let (_, vd_bad) = req_json(
        &app,
        Request::builder()
            .method("POST")
            .uri("/api/console/voices/design")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(json!({ "seed": -5 }).to_string()))
            .unwrap(),
    )
    .await;
    assert_eq!(vd_bad["code"], -1);

    let (_, vd_ok) = req_json(
        &app,
        Request::builder()
            .method("POST")
            .uri("/api/console/voices/design")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(json!({ "seed": 42, "description": "温柔" }).to_string()))
            .unwrap(),
    )
    .await;
    assert_eq!(vd_ok["code"], 0);
    assert_eq!(vd_ok["data"]["id"], "v_designed");

    // D7: /api/console/phrases/generate -> synthesizes .npy files & marks ready=true
    state.phrases.add("test_host", "欢迎新朋友。").unwrap();
    let (_, pg_ok) = req_json(
        &app,
        Request::builder()
            .method("POST")
            .uri("/api/console/phrases/generate")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                json!({ "avatar": "test_host", "engine": "voxcpm2", "voice_id": "v1" }).to_string(),
            ))
            .unwrap(),
    )
    .await;
    assert_eq!(pg_ok["code"], 0);
    assert_eq!(pg_ok["data"]["started"], true);

    tokio::time::sleep(Duration::from_millis(400)).await;
    let npy_path = state.phrases.phrase_audio_path("voxcpm2", "v1", "欢迎新朋友。");
    assert!(npy_path.is_file());
    assert!(!read_npy_f32(&npy_path).unwrap().is_empty());

    // E4 + E5: RoleMaker make & revise + archive.prev.json backup + avatar conflict error
    let (_, rm_conflict) = req_json(
        &app,
        Request::builder()
            .method("POST")
            .uri("/api/roles/make")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                json!({ "work": "西游记", "role": "土地", "moment": "借扇后", "id": "test_host" }).to_string(),
            ))
            .unwrap(),
    )
    .await;
    assert_eq!(rm_conflict["code"], -1);

    *counters.llm_reply.lock().unwrap() = valid_role_archive_json("借扇被扇走之后");
    let (_, rm_ok) = req_json(
        &app,
        Request::builder()
            .method("POST")
            .uri("/api/roles/make")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                json!({ "work": "西游记", "role": "火焰山土地", "moment": "借扇被扇走之后", "id": "tudi_role" }).to_string(),
            ))
            .unwrap(),
    )
    .await;
    assert_eq!(rm_ok["code"], 0);
    assert_eq!(rm_ok["data"]["id"], "tudi_role");

    for _ in 0..30 {
        let (_, j) = req_json(&app, Request::builder().uri("/api/roles/job").body(Body::empty()).unwrap()).await;
        if j["data"]["job"]["state"] == "done" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(state.paths.avatars_dir.join("tudi_role").join("archive.json").is_file());
    assert!(state.paths.avatars_dir.join("tudi_role").join("persona.json").is_file());

    // Revise role -> backs up archive.prev.json
    *counters.llm_reply.lock().unwrap() = valid_role_archive_json("三调芭蕉扇前夜");
    let (_, rv_ok) = req_json(
        &app,
        Request::builder()
            .method("POST")
            .uri("/api/roles/revise")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(json!({ "id": "tudi_role", "note": "改到三调前夜" }).to_string()))
            .unwrap(),
    )
    .await;
    assert_eq!(rv_ok["code"], 0);
    for _ in 0..30 {
        let (_, j) = req_json(&app, Request::builder().uri("/api/roles/job").body(Body::empty()).unwrap()).await;
        if j["data"]["job"]["state"] == "done" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(state.paths.avatars_dir.join("tudi_role").join("archive.prev.json").is_file());

}

#[test]
fn ditto_ipc_protocol_and_crossfade() {
    let mut buf = Vec::new();
    let places = [
        [1.0, 0.0, 5.0, 0.0, 1.0, 6.0],
        [2.0, 0.0, 7.0, 0.0, 2.0, 8.0],
    ];
    write_ready(&mut buf, 4, &places).unwrap();
    let mut cur = std::io::Cursor::new(buf);
    assert_eq!(read_ready(&mut cur).unwrap(), (4, places.to_vec()));

    let mut step_buf = Vec::new();
    write_step(&mut step_buf, &[0.5f32, -0.5], 0, &[1, 2]).unwrap();
    assert_eq!(&step_buf[0..4], b"DTST");

    // Encode a DTRE reply with 2 entries: None and Some(DittoFrame)
    let mut rep = Vec::new();
    rep.extend_from_slice(b"DTRE");
    rep.extend_from_slice(&2i32.to_le_bytes());
    rep.push(0u8); // None
    rep.push(1u8); // Some
    let m: [f32; 6] = [1.0, 0.0, 0.0, 0.0, 1.0, 0.0];
    for v in m {
        rep.extend_from_slice(&v.to_le_bytes());
    }
    let rgb = vec![42u8; 4 * 4 * 3];
    rep.extend_from_slice(&rgb);

    let mut rep_cur = std::io::Cursor::new(rep);
    let parsed = read_reply(&mut rep_cur, 4).unwrap();
    assert_eq!(parsed.len(), 2);
    assert!(parsed[0].is_none());
    let fr: &DittoFrame = parsed[1].as_ref().unwrap();
    assert_eq!(fr.m_c2o, m);
    assert_eq!(fr.rgb.len(), 48);

    let blended = crossfade_bgr(&[0, 100, 200], &[100, 200, 0], 0.5);
    assert_eq!(blended, vec![50, 150, 100]);
}

#[tokio::test]
async fn f5_provider_search_contracts_and_source_events() {
    let (_dir, state, app) = setup_test_env();
    let upstream = Router::new()
        .route("/v1/chat/completions", post(|Json(body): Json<Value>| async move {
            if body["model"] == "gpt-6.1-terra" {
                assert!(body["messages"].to_string().contains("搜索结果"));
                return Json(json!({"choices":[{"message":{"content":"检索回答"}}]}));
            }
            let tools = body["tools"].as_array().unwrap();
            assert_eq!(tools[0], json!({"type":"deepseek_web_search"}));
            assert_eq!(body["thinking"]["type"], "enabled");
            assert_eq!(tools[1]["type"], "function");
            Json(json!({"choices":[{"message":{
                "content":"检索回答",
                "server_tool_calls":[{"calls":[{"type":"deepseek_web_search","sources":[
                    {"url":"https://primary.example","title":"主来源"},
                    {"url":"https://unused.example","title":"其他来源"}
                ]}]}],
                "annotations":[{"type":"url_citation","url":"https://primary.example"}]
            }}]}))
        }))
        .route("/v1/responses", post(|headers: HeaderMap, Json(body): Json<Value>| async move {
            assert_eq!(headers["authorization"], "Bearer openai-test");
            assert_eq!(body["tools"][0]["type"], "web_search");
            assert_eq!(body["input"][0]["content"], "测试检索");
            Json(json!({"output":[{"type":"web_search_call","status":"completed"},
                {"type":"message","content":[{"type":"output_text","text":"搜索结果",
                    "annotations":[{"type":"url_citation","url":"https://openai.example","title":"测试来源"}]}]}
            ]}))
        }));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    state.settings.save(&json!({
        "keys":{"deepseek":"deepseek-test","openai":"openai-test"},
        "base_urls":{"deepseek":format!("http://{addr}/v1"),"openai":format!("http://{addr}/v1")},
        "roles":{"chat":{"provider":"deepseek","model":"deepseek-chat"},
                 "search":{"provider":"deepseek","model":"deepseek-chat"}}
    })).unwrap();

    let tool = json!({"type":"function","function":{"name":"test","parameters":{"type":"object"}}});
    let reply = digital_avatar_rust::services::llm::chat_with_tools(
        &state.settings,"chat",&[json!({"role":"user","content":"测试检索"})],
        Some("off"),None,Some(&[tool]),true,5,
    ).await.unwrap();
    assert_eq!(reply.sources.len(), 1);
    assert_eq!(reply.sources[0].title, "主来源");

    let host = state.live_hosts.publish(&json!({"avatar":"test_host","name":"搜索直播","system_prompt":"你是测试主播。"})).unwrap();
    let opt = SessionOpt::from_config(&state.config_snapshot(), "f5-sources", Some("test_host".into()));
    let sid = state.sessions.create_session(opt).unwrap();
    let session = state.sessions.get_session(&sid).unwrap();
    let (_subscription, mut rx) = session.subscribe_sse();
    state.settings.save(&json!({
        "roles":{"chat":{"provider":"openai","model":"gpt-6.1-terra"},
                 "search":{"provider":"openai","model":"gpt-6.1-terra"}}
    })).unwrap();
    let (_, resp) = req_json(&app, Request::builder().method("POST").uri("/api/live/chat")
        .header(header::CONTENT_TYPE,"application/json")
        .body(Body::from(json!({"sessionid":sid,"host":host.id,"text":"测试检索"}).to_string())).unwrap()).await;
    assert_eq!(resp["code"], 0);
    let event = tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(msg) = rx.recv().await {
            let event: Value = serde_json::from_str(&msg).unwrap();
            if event["status"] == "sources" { return event; }
        }
        panic!("SSE closed before sources");
    }).await.unwrap();
    assert_eq!(event["sources"][0]["url"], "https://openai.example");
}

#[tokio::test]
async fn b1_b2_b6_connected_peer_receives_rtp_and_ditto_steps() {
    use std::os::unix::fs::PermissionsExt;
    use webrtc::api::{APIBuilder, media_engine::MediaEngine};
    use webrtc::peer_connection::{configuration::RTCConfiguration, sdp::session_description::RTCSessionDescription};
    use webrtc::rtp_transceiver::rtp_codec::RTPCodecType;

    let _ = rustls::crypto::ring::default_provider().install_default();
    let (_dir, state, app) = setup_test_env();
    let env = state.paths.tools_dir.join("ditto_env.sh");
    fs::write(&env, "#!/bin/sh\nexec python3 \"$2\" \"$3\"\n").unwrap();
    fs::set_permissions(&env, fs::Permissions::from_mode(0o755)).unwrap();
    let worker_path = state.paths.livetalking_dir.join("avatars/ditto/worker.py");
    fs::create_dir_all(worker_path.parent().unwrap()).unwrap();
    fs::write(&worker_path, r#"
import struct, sys
from pathlib import Path
fmt = struct.Struct("<4siii")
source, output = sys.stdin.buffer, sys.stdout.buffer
output.write(struct.pack("<4sii", b"DTRY", 16, 0))  # no avatar frame places
output.flush()
while header := source.read(fmt.size):
    magic, samples, first, count = fmt.unpack(header)
    assert magic == b"DTST"
    pcm = struct.unpack("<" + "f" * samples, source.read(4 * samples))
    indexes = struct.unpack("<" + "i" * count, source.read(4 * count))
    with (Path(sys.argv[1]) / "worker-trace").open("a") as trace:
        trace.write(f"{first},{count},{any(abs(s) > 0.01 for s in pcm)},{indexes}\n")
    output.write(struct.pack("<4si", b"DTRE", count))
    for index in indexes:
        # The first render is unavailable. Subsequent images drive a different mouth colour.
        if first == 0:
            output.write(b"\x00")
        else:
            output.write(b"\x01" + struct.pack("<6f", 1, 0, 0, 0, 1, 0) + b"\xff\x00\x00" * 256)
    output.flush()
"#).unwrap();

    let mut codecs = MediaEngine::default();
    codecs.register_default_codecs().unwrap();
    let pc = APIBuilder::new().with_media_engine(codecs).build()
        .new_peer_connection(RTCConfiguration::default()).await.unwrap();
    for kind in [RTPCodecType::Audio, RTPCodecType::Video] {
        pc.add_transceiver_from_kind(kind, None).await.unwrap();
    }
    let (tx, mut packets) = tokio::sync::mpsc::unbounded_channel();
    pc.on_track(Box::new(move |track, _, _| {
        let tx = tx.clone();
        Box::pin(async move {
            tokio::spawn(async move {
                while let Ok((packet, _)) = track.read_rtp().await {
                    if tx.send((track.kind(), packet.payload)).is_err() { break; }
                }
            });
        })
    }));

    let offer = pc.create_offer(None).await.unwrap();
    let mut ready = pc.gathering_complete_promise().await;
    pc.set_local_description(offer).await.unwrap();
    ready.recv().await;
    let offer = pc.local_description().await.unwrap();
    let (_, answer) = post_json(&app, "/offer", json!({"sdp":offer.sdp,"type":"offer"})).await;
    let sid = answer["sessionid"].as_str().unwrap();
    pc.set_remote_description(RTCSessionDescription::answer(answer["sdp"].as_str().unwrap().into()).unwrap())
        .await.unwrap();

    let mut seen_audio = false;
    let mut seen_video = false;
    tokio::time::timeout(Duration::from_secs(10), async {
        while !(seen_audio && seen_video) {
            let (kind, payload) = packets.recv().await.unwrap();
            assert!(!payload.is_empty());
            seen_audio |= kind == RTPCodecType::Audio;
            seen_video |= kind == RTPCodecType::Video;
        }
    }).await.expect("both incoming RTP tracks");

    let session = state.sessions.get_session(sid).unwrap();
    let mut media = session.media.subscribe();
    let wav = minimal_wav_16k_bytes(400);
    let boundary = "ditto-pcm-test";
    let body = multipart_body(boundary, &[("sessionid",None,None,sid.as_bytes()),
        ("file",Some("input.wav"),Some("audio/wav"),&wav)]);
    let request = Request::builder().method("POST").uri("/humanaudio")
        .header(header::CONTENT_TYPE, format!("multipart/form-data; boundary={boundary}"))
        .body(Body::from(body)).unwrap();
    assert_eq!(req_json(&app, request).await.1["code"], 0);
    tokio::time::timeout(Duration::from_secs(5), async {
        let mut heard = 0;
        while heard < 9 {
            let frame = media.recv().await.unwrap();
            if frame.pcm.iter().any(|s| s.abs() > 0.01) { heard += 1; }
            if heard == 9 {
                let center = (12 * 16 + 8) * 3;
                assert!(frame.bgr[center + 2] > frame.bgr[center] + 30, "expected worker mouth in the composed frame");
            }
        }
    }).await.expect("real PCM drove the worker");
    let trace = fs::read_to_string(state.paths.avatars_dir.join("test_host/worker-trace")).unwrap();
    assert!(trace.lines().any(|l| l.contains(",True,")));
    assert!(trace.lines().any(|l| l.starts_with("4,4,")));
    pc.close().await.unwrap();
}

async fn post_json(app: &Router, uri: &str, json: Value) -> (StatusCode, Value) {
    req_json(app, Request::builder().method("POST").uri(uri)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(json.to_string())).unwrap()).await
}

async fn get_json(app: &Router, uri: &str) -> (StatusCode, Value) {
    req_json(app, Request::builder().uri(uri).body(Body::empty()).unwrap()).await
}

#[tokio::test]
async fn d1_d2_d7_and_c3_c4_error_contracts() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (url, counters) = spawn_mock_externals().await;
    let (_dir, state, app) = setup_test_env();
    unsafe { std::env::set_var("VOXCPM_URL", &url); }
    let (_, online) = get_json(&app, "/api/console/status").await;
    assert_eq!(online["data"]["engines"]["voxcpm2"]["ok"], true);
    assert_eq!(online["data"]["engines"]["voxcpm2"]["voices"][0]["id"], "v1");

    let boundary = "missing-audio";
    let req = Request::builder().method("POST").uri("/api/console/voices")
        .header(header::CONTENT_TYPE, format!("multipart/form-data; boundary={boundary}"))
        .body(Body::from(multipart_body(boundary, &[("name",None,None,b"sample")]))).unwrap();
    assert_eq!(req_json(&app, req).await.1["msg"], "no reference audio");

    for (engine, voice) in [("unsupported","v1"),("voxcpm2","")] {
        let (_, result) = post_json(&app, "/api/console/phrases/generate",
            json!({"avatar":"test_host","engine":engine,"voice_id":voice})).await;
        assert_eq!(result["code"], -1);
    }
    state.phrases.add("test_host", "口播缓存测试。").unwrap();
    let args = json!({"avatar":"test_host","engine":"voxcpm2","voice_id":"v1"});
    assert_eq!(post_json(&app, "/api/console/phrases/generate", args.clone()).await.1["data"]["started"], true);
    let phrase = state.phrases.phrase_audio_path("voxcpm2", "v1", "口播缓存测试。");
    tokio::time::timeout(Duration::from_secs(3), async {
        while state.phrases.get_progress("voxcpm2", "v1")["running"] != false {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }).await.unwrap();
    assert!(read_npy_f32(&phrase).unwrap().iter().any(|s| s.abs() > 0.01));
    assert!(!state.phrases.filler_audio_path("v1", "嗯嗯").exists());
    assert_eq!(state.phrases.get_progress("voxcpm2", "v1"),
        json!({"done": 1, "total": 1, "failed": 0, "running": false}));
    assert_eq!(post_json(&app, "/api/console/phrases/generate", args).await.1["data"]["started"], true);
    unsafe { std::env::set_var("VOXCPM_URL", format!("{url}/offline")); }
    let (_, offline) = get_json(&app, "/api/console/status").await;
    assert_eq!(offline["data"]["engines"]["voxcpm2"]["ok"], false);
    assert_eq!(offline["data"]["engines"]["voxcpm2"]["voices"], json!([]));

    assert_eq!(post_json(&app, "/api/settings/models", json!({"provider":"unknown"})).await.1["code"], -1);
    assert_eq!(post_json(&app, "/api/settings/test", json!({"role":"unknown"})).await.1["code"], -1);
    let (_, models_error) = post_json(&app, "/api/settings/models", json!({
        "provider":"deepseek","key":"mock-key","base_url":format!("{url}/missing")
    })).await;
    assert!(models_error["msg"].as_str().unwrap().contains("404"));
    state.settings.save(&json!({"keys":{"deepseek":"mock-key"},
        "base_urls":{"deepseek":format!("{url}/missing")}})).unwrap();
    let (_, upstream_error) = post_json(&app, "/api/settings/test", json!({"role":"chat"})).await;
    assert!(upstream_error["msg"].as_str().unwrap().contains("404"));
    state.settings.save(&json!({"base_urls":{"deepseek":format!("{url}/v1")}})).unwrap();
    *counters.llm_reply.lock().unwrap() = "  ".to_string();
    let (_, empty_answer) = post_json(&app, "/api/settings/test", json!({"role":"chat"})).await;
    assert!(empty_answer["msg"].as_str().unwrap().contains("空回答"));
}

#[tokio::test]
async fn h5_h6_stdio_and_command_integration_failures() {
    let (_dir, state, app) = setup_test_env();
    let script = state.paths.tools_dir.join("mcp_fixture.py");
    fs::write(&script, r#"
import json, sys
initialized = False
for line in sys.stdin:
    req = json.loads(line)
    method = req["method"]
    if method == "notifications/initialized":
        initialized = True
        continue
    if method == "initialize":
        result = {"protocolVersion":"2025-06-18","serverInfo":{"name":"stdio-test"}}
    elif method == "tools/list":
        assert initialized
        result = {"tools":[{"name":"echo"}]}
    else:
        assert initialized and req["params"]["name"] == "echo"
        result = req["params"]["arguments"]
    print(json.dumps({"jsonrpc":"2.0","id":req["id"],"result":result}),flush=True)
"#).unwrap();
    for (kind, config) in [
        ("mcp",json!({"name":"stdio-ok","type":"stdio","command":["python3",script]})),
        ("mcp",json!({"name":"stdio-bad","type":"stdio","command":["python3","-c","raise SystemExit(3)"]})),
        ("skill",json!({"name":"command-ok","type":"command","command":["/bin/cat"]})),
        ("skill",json!({"name":"command-bad","type":"command","command":["/bin/false"]})),
        ("skill",json!({"name":"disabled","type":"command","command":["/bin/cat"],"enabled":false})),
    ] {
        assert_eq!(post_json(&app, &format!("/api/integrations/{kind}"), config).await.1["code"],0);
    }
    let (_, tested) = post_json(&app, "/api/integrations/mcp/stdio-ok/test", json!({})).await;
    assert_eq!(tested["data"]["server"]["name"], "stdio-test");
    assert_eq!(tested["data"]["tools"][0]["name"], "echo");
    let (_, called) = post_json(&app, "/api/integrations/mcp/stdio-ok/invoke",
        json!({"tool":"echo","arguments":{"value":"stdin"}})).await;
    assert_eq!(called["data"]["result"]["value"], "stdin");
    let (_, cmd) = post_json(&app, "/api/integrations/skill/command-ok/invoke",
        json!({"arguments":{"value":"command"}})).await;
    assert_eq!(cmd["data"]["result"]["result"]["value"], "command");
    for (route, args) in [
        ("/api/integrations/mcp/stdio-bad/test",json!({"timeout":1})),
        ("/api/integrations/mcp/stdio-bad/invoke",json!({"tool":"echo","timeout":1})),
        ("/api/integrations/skill/command-bad/invoke",json!({})),
        ("/api/integrations/skill/disabled/invoke",json!({})),
        ("/api/integrations/skill/missing/invoke",json!({})),
        ("/api/integrations/skill/command-ok/invoke",json!({"arguments":[]})),
    ] {
        let (_, value) = post_json(&app, route, args).await;
        assert_eq!(value["code"], -1, "{route}: {value}");
        assert!(!value["msg"].as_str().unwrap().is_empty());
    }
}

#[tokio::test]
async fn d16_tuqu_effect_catalog_cache_and_job_states() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let polls = Arc::new(AtomicUsize::new(0));
    let poll_state = polls.clone();
    let router = Router::new()
        .route("/api/v2/models", get(|headers: HeaderMap| async move {
            assert!(!headers.contains_key("authorization"));
            assert_eq!(headers["user-agent"], "tuqu-avatar/1.0");
            Json(json!({"success":true,"data":[{"id":"down","unavailable":true}]}))
        }))
        .route("/api/v2/catalog", get(|axum::extract::Query(query): axum::extract::Query<std::collections::HashMap<String,String>>| async move {
            assert_eq!(query["kind"], "effect");
            assert_eq!(query["limit"], "100");
            assert_eq!(query["source"], "site");
            let mut good = json!({"id":"portrait-id","version":2,"name":"证件照","author":null,"price":0,
                "imageModels":["online"],"signature":{
                    "inputs":[{"type":"images","nodeId":"viewer"}],
                    "params":[{"nodeId":"back","label":"背景","defaultId":"white","options":[
                        {"id":"white","key":"白底"}, {"id":"blue","key":"蓝底"}
                    ]}]
                }});
            let offered = good.clone();
            good["id"] = json!("down-id");
            good["imageModels"] = json!(["down"]);
            Json(json!({"success":true,"data":{"items":[offered,good]}}))
        }))
        .route("/api/v2/upload", post(|Json(body): Json<Value>| async move {
            assert!(body["image"].as_str().unwrap().starts_with("data:image/jpeg;base64,"));
            Json(json!({"success":true,"data":{"url":"https://upload.example/viewer.jpg"}}))
        }))
        .route("/api/v2/call/effect/portrait-id", post(|headers: HeaderMap, Json(body): Json<Value>| async move {
            assert_eq!(headers["authorization"], "Bearer tq-key");
            assert_eq!(body, json!({"version":2,"async":true,"inputs":{"viewer":["https://upload.example/viewer.jpg"]},
                "params":{"back":"blue"}}));
            Json(json!({"success":true,"data":{"jobId":"effect-test"}}))
        }))
        .route("/api/v2/jobs/effect-test", get(move || {
            let n = poll_state.fetch_add(1, Ordering::SeqCst);
            async move {
                let data = if n == 0 { json!({"status":"running"}) } else {
                    json!({"status":"done","result":{"outputs":{"image":["/cdn/test.png"]}}})
                };
                Json(json!({"success":true,"data":data}))
            }
        }))
        .route("/api/v2/run", post(|Json(body): Json<Value>| async move {
            let code = if body["inputs"]["text"] == "balance" { "INSUFFICIENT_BALANCE" } else { "UNSAFE_IMAGE" };
            (StatusCode::BAD_REQUEST, Json(json!({"success":false,"error":{"code":code}})))
        }))
        .route("/cdn/test.png", get(|headers: HeaderMap| async move {
            assert!(!headers.contains_key("authorization"));
            minimal_png_bytes()
        }));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener,router).await.unwrap(); });
    unsafe { std::env::set_var("TUQU_BASE_URL", &url); }
    let (_dir, state, _app) = setup_test_env();
    state.settings.save(&json!({"keys":{"tuqu":"tq-key"}})).unwrap();
    state.photo_desk.refresh_effect_catalog().await;
    let on_disk = fs::read(state.paths.livetalking_dir.join("data/cache/tuqu_effects.json")).unwrap();
    let cache: Value = serde_json::from_slice(&on_disk).unwrap();
    assert_eq!(cache["items"].as_array().unwrap().len(), 1);
    assert_eq!(cache["items"][0]["id"], "portrait-id");
    assert!(state.photo_desk.effect_menu().contains("蓝底"));
    state.photo_desk.refresh_effect_catalog().await;
    assert_eq!(fs::read(state.paths.livetalking_dir.join("data/cache/tuqu_effects.json")).unwrap(), on_disk);

    let opt = SessionOpt::from_config(&state.config_snapshot(), "effect-sample", Some("test_host".into()));
    let sid = state.sessions.create_session(opt).unwrap();
    let session = state.sessions.get_session(&sid).unwrap();
    assert_eq!(state.photo_desk.request(session.clone(), &state.llm(),"test_host","不存在", "effect"),"no_effect");
    assert_eq!(state.photo_desk.request(session.clone(), &state.llm(),"test_host","证件照", "effect"),"no_picture");
    assert_eq!(state.photo_desk.request(session.clone(), &state.llm(),"missing","自拍", "photo"),"off");
    let viewer = state.paths.repo_root.join("viewer.jpg");
    fs::write(&viewer,minimal_jpeg_bytes()).unwrap();
    state.photo_desk.set_viewer_picture(&sid,viewer);
    let (_sub,mut rx)=session.subscribe_sse();
    assert_eq!(state.photo_desk.request(session.clone(), &state.llm(),"test_host","证 件 照｜（蓝底）", "effect"),"started");
    assert_eq!(state.photo_desk.request(session.clone(), &state.llm(),"test_host","证件照", "effect"),"busy");
    let first: Value = serde_json::from_str(&rx.recv().await.unwrap()).unwrap();
    assert_eq!(first["state"],"pending");
    let last: Value = serde_json::from_str(&tokio::time::timeout(Duration::from_secs(5),rx.recv()).await.unwrap().unwrap()).unwrap();
    assert_eq!(last["state"],"done");
    assert!(last["url"].as_str().unwrap().ends_with(".png"));
    assert_eq!(polls.load(Ordering::SeqCst),2);
    assert_eq!(state.photo_desk.request(session.clone(), &state.llm(),"test_host","balance", "drawing"),"started");
    let _ = rx.recv().await.unwrap();
    let fail: Value = serde_json::from_str(&tokio::time::timeout(Duration::from_secs(3),rx.recv()).await.unwrap().unwrap()).unwrap();
    assert_eq!(fail["state"],"failed");
    assert!(fail["error"].as_str().unwrap().contains("积分不够"));
    assert_eq!(state.photo_desk.request(session.clone(), &state.llm(),"test_host","另一张", "drawing"),"cooldown");
    let unsafe_image = digital_avatar_rust::services::tuqu::tuqu_generate_image("tq-key","unsafe","1:1",&[]).await.unwrap_err();
    assert!(unsafe_image.contains("内容检查"));
    assert_eq!(state.work_desk.request(session.clone(),state.llm(),"处理",None),"nothing");
    let material = digital_avatar_rust::services::tuqu::WorkMaterial {
        id:"one".into(),kind:"file".into(),name:"说明.txt".into(),text:Some("正文".into()),path:state.paths.repo_root.join("说明.txt")
    };
    assert_eq!(state.work_desk.request(session.clone(),state.llm(),"处理",Some(vec![material.clone()])),"started");
    assert_eq!(state.work_desk.request(session,state.llm(),"处理",Some(vec![material])),"busy");
}

#[tokio::test]
async fn b4_b6_b8_f5_f6_f7_f8_f9_g3_validation_and_cancellation() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (url, counters) = spawn_mock_externals().await;
    unsafe { std::env::set_var("VOXCPM_URL", &url); std::env::set_var("STT_URL", &url); }
    let (_dir,state,app) = setup_test_env();
    state.settings.save(&json!({
        "keys":{"deepseek":"key","openai":"key"},
        "base_urls":{"deepseek":format!("{url}/v1"),"openai":format!("{url}/v1")},
        "roles":{"vision":{"provider":"openai","model":"gpt-4o"},
            "read":{"provider":"deepseek","model":"deepseek-chat"}}
    })).unwrap();
    let host = state.live_hosts.publish(&json!({"avatar":"test_host","name":"镜头测试","system_prompt":"你是主播。"})).unwrap();
    let sid = state.sessions.create_session(SessionOpt::from_config(
        &state.config_snapshot(), "error-cases", Some("test_host".into()))).unwrap();
    let session = state.sessions.get_session(&sid).unwrap();
    let (_sub,mut rx) = session.subscribe_sse();

    let boundary = "Upload-Audio-CaseSensitive";
    for (file, message) in [(None,"'file'"), (Some(b"no audio".as_slice()),"无法解码")] {
        let mut parts = vec![("sessionid",None,None,sid.as_bytes())];
        if let Some(data) = file { parts.push(("file",Some("bad.wav"),Some("audio/wav"),data)); }
        let req = Request::builder().method("POST").uri("/humanaudio")
            .header(header::CONTENT_TYPE,format!("multipart/form-data; boundary={boundary}"))
            .body(Body::from(multipart_body(boundary,&parts))).unwrap();
        let (_,error) = req_json(&app,req).await;
        assert!(error["msg"].as_str().unwrap().contains(message));
    }
    assert_eq!(post_json(&app, "/record", json!({"sessionid":sid,"type":"bad"})).await.1["code"],-1);

    *counters.llm_reply.lock().unwrap() = "大模型改写了原文。".into();
    let (_, submitted) = post_json(&app, "/human", json!({"sessionid":sid,"type":"echo","direct":true,
        "text":"保持原文。"})).await;
    assert_eq!(submitted["code"],0);
    let directed = next_status(&mut rx,"direct").await;
    assert_eq!(directed["ok"],false);
    assert_eq!(next_status(&mut rx,"start").await["text"],"保持原文。");
    assert!(next_status(&mut rx,"read_video").await["url"].is_string());

    *counters.llm_reply.lock().unwrap() = "控制台收到。".into();
    assert_eq!(post_json(&app,"/human",json!({"sessionid":sid,"type":"chat","text":"控制台来信"})).await.1["code"],0);
    assert_eq!(next_status(&mut rx,"start").await["text"],"控制台收到。");
    next_status(&mut rx,"end").await;
    assert!(session.chat_log.entries().iter().any(|entry| entry["role"] == "viewer" && entry["text"] == "控制台来信"));

    let jpeg = minimal_jpeg_bytes();
    for (method, endpoint, extra, wanted) in [
        ("POST","scene","scene=bad%20scene","invalid scene"),
        ("POST","observe","epoch=0","invalid observation epoch"),
        ("DELETE","observe","epoch=9007199254740992","invalid observation epoch"),
    ] {
        let req = Request::builder().method(method).uri(format!("/api/live/{endpoint}?sessionid={sid}&host={}&{extra}",host.id))
            .body(Body::from(jpeg.clone())).unwrap();
        let (_,result) = req_json(&app,req).await;
        assert!(result["msg"].as_str().unwrap().contains(wanted),"{result}");
    }

    let observe = Request::builder().method("POST")
        .uri(format!("/api/live/observe?sessionid={sid}&host={}&epoch=1",host.id))
        .body(Body::from(jpeg.clone())).unwrap();
    assert_eq!(req_json(&app,observe).await.1["data"]["accepted"],true);
    let thinking = next_status(&mut rx,"observation_thinking").await;
    let multipart = multipart_body(boundary, &[("text",None,None,"新的镜头问题".as_bytes()),
        ("frame",Some("camera.jpg"),Some("image/jpeg"),&jpeg)]);
    let chat = Request::builder().method("POST")
        .uri(format!("/api/live/chat?sessionid={sid}&host={}&reply_id=view-turn",host.id))
        .header(header::CONTENT_TYPE,format!("multipart/form-data; boundary={boundary}"))
        .body(Body::from(multipart)).unwrap();
    assert_eq!(req_json(&app,chat).await.1["code"],0);
    let cancelled = next_status(&mut rx,"observation_cancelled").await;
    assert_eq!(cancelled["observation_id"],thinking["observation_id"]);
    assert_eq!(next_status(&mut rx,"reply_done").await["reply_id"],"view-turn");

    let wav = minimal_wav_16k_bytes(150);
    let audio_url = format!("/api/live/voice?sessionid={sid}&host={}&transcribe_only=1",host.id);
    let voice = Request::builder().method("POST").uri(&audio_url)
        .header(header::CONTENT_TYPE,format!("multipart/form-data; boundary={boundary}"))
        .body(Body::from(multipart_body(boundary, &[("audio",Some("test.wav"),Some("audio/wav"),&wav),
            ("frame",Some("frame.jpg"),Some("image/jpeg"),&jpeg)]))).unwrap();
    assert_eq!(req_json(&app,voice).await.1["data"]["text"],"今天天气怎么样");
    for input in [Vec::new(),vec![0; 2*1024*1024+1]] {
        let voice = Request::builder().method("POST").uri(&audio_url)
            .header(header::CONTENT_TYPE,"audio/wav").body(Body::from(input)).unwrap();
        assert!(req_json(&app,voice).await.1["msg"].as_str().unwrap().contains("recording must be"));
    }

    let frame = Request::builder().method("POST")
        .uri(format!("/api/vision/frame?client=cam-face&sessionid={sid}&host={}",host.id))
        .body(Body::from(jpeg)).unwrap();
    assert_eq!(req_json(&app,frame).await.0,StatusCode::OK);
    unsafe { std::env::set_var("VISION","0"); }
    let (_,off) = post_json(&app,"/api/vision/event",json!({"client":"cam-face","kind":"smile"})).await;
    unsafe { std::env::remove_var("VISION"); }
    assert_eq!(off["data"]["reason"],"off");
    assert_eq!(post_json(&app,"/api/vision/event",json!({"client":"cam-face","kind":"smile"})).await.1["data"]["accepted"],true);
    let (_, face) = post_json(&app,"/api/vision/event",json!({"client":"cam-face","kind":"smile"})).await;
    assert_eq!(face["data"]["accepted"],false);
    assert!(face["data"]["wait"].as_f64().unwrap() > 30.0);
}

async fn next_status(rx: &mut tokio::sync::mpsc::UnboundedReceiver<String>, status: &str) -> Value {
    tokio::time::timeout(Duration::from_secs(6),async {
        while let Some(event) = rx.recv().await {
            let parsed: Value = serde_json::from_str(&event).unwrap();
            if parsed["status"] == status { return parsed; }
        }
        panic!("SSE ended before {status}");
    }).await.unwrap_or_else(|_| panic!("did not receive {status}"))
}

async fn wait_job(app: &Router, uri: &str, role_job: bool) -> Value {
    tokio::time::timeout(Duration::from_secs(5),async {
        loop {
            let (_, result) = get_json(app,uri).await;
            let job = if role_job { &result["data"]["job"] } else { &result };
            if job["state"] != "running" { return job.clone(); }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    }).await.unwrap()
}

#[tokio::test]
async fn e4_e5_busy_and_failed_states() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (url,counters) = spawn_mock_externals().await;
    unsafe { std::env::set_var("VOXCPM_URL",&url); std::env::set_var("TUQU_BASE_URL",&url); }
    let (_dir,state,app) = setup_test_env();
    state.settings.save(&json!({"keys":{"deepseek":"mock-key","tuqu":"tq-key"},
        "base_urls":{"deepseek":format!("{url}/v1")}})).unwrap();
    let role_uri = "/api/roles/job";
    let role_payload = json!({"id":"reject-role","work":"西游记","role":"土地","moment":"出场"});
    *counters.llm_reply.lock().unwrap() = "不是角色档案".into();
    assert_eq!(post_json(&app,"/api/roles/make",role_payload).await.1["code"],0);
    assert_eq!(get_json(&app,role_uri).await.1["data"]["job"]["state"],"running");
    let busy = post_json(&app,"/api/roles/make",json!({"id":"other-role","work":"西游记","role":"土地","moment":"出场"})).await.1;
    assert_eq!(busy["code"],-1);
    assert!(busy["msg"].as_str().unwrap().contains("正在"));
    let failed = wait_job(&app,role_uri,true).await;
    assert_eq!(failed["state"],"failed");
    assert!(failed["error"].is_string());
    assert!(!state.paths.avatars_dir.join("reject-role/archive.json").exists());

    let role_path = state.paths.avatars_dir.join("revise-role");
    fs::create_dir_all(&role_path).unwrap();
    let original = valid_role_archive_json("三调前夜");
    fs::write(role_path.join("archive.json"),&original).unwrap();
    fs::write(role_path.join("persona.json"),r#"{"immersed":true,"system_prompt":"你是土地。"}"#).unwrap();
    let revise = json!({"id":"revise-role","note":"增加细节"});
    assert_eq!(post_json(&app,"/api/roles/revise",revise.clone()).await.1["code"],0);
    assert_eq!(get_json(&app,role_uri).await.1["data"]["job"]["state"],"running");
    assert_eq!(post_json(&app,"/api/roles/revise",revise).await.1["code"],-1);
    let failed = wait_job(&app,role_uri,true).await;
    assert_eq!(failed["state"],"failed");
    assert!(failed["error"].is_string());
    assert_eq!(fs::read_to_string(role_path.join("archive.json")).unwrap(),original);

}

#[tokio::test]
async fn b2_whep_h264_only_peer_receives_video() {
    use webrtc::api::{
        APIBuilder,
        media_engine::{MIME_TYPE_H264, MIME_TYPE_OPUS, MediaEngine},
    };
    use webrtc::peer_connection::{
        configuration::RTCConfiguration, sdp::session_description::RTCSessionDescription,
    };
    use webrtc::rtp_transceiver::rtp_codec::{RTCRtpCodecCapability, RTCRtpCodecParameters, RTPCodecType};

    let _ = rustls::crypto::ring::default_provider().install_default();
    let (_dir, _state, app) = setup_test_env();
    let mut codecs = MediaEngine::default();
    for (kind, codec, payload, rate, channels, fmtp) in [
        (RTPCodecType::Audio,MIME_TYPE_OPUS,111,48000,2,""),
        (RTPCodecType::Video,MIME_TYPE_H264,102,90000,0,
            "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42001f"),
    ] {
        codecs.register_codec(RTCRtpCodecParameters {
            capability: RTCRtpCodecCapability { mime_type: codec.into(),
                clock_rate: rate, channels, sdp_fmtp_line: fmtp.into(), ..Default::default() },
            payload_type: payload, ..Default::default()
        }, kind).unwrap();
    }
    let client = APIBuilder::new().with_media_engine(codecs).build()
        .new_peer_connection(RTCConfiguration::default()).await.unwrap();
    for kind in [RTPCodecType::Audio,RTPCodecType::Video] {
        client.add_transceiver_from_kind(kind,None).await.unwrap();
    }
    let (incoming, mut received) = tokio::sync::mpsc::unbounded_channel();
    client.on_track(Box::new(move |track,_,_| {
        let incoming = incoming.clone();
        Box::pin(async move {
            tokio::spawn(async move {
                if let Ok((packet,_)) = track.read_rtp().await {
                    let _ = incoming.send((track.kind(),packet.payload));
                }
            });
        })
    }));
    let mut gathering = client.gathering_complete_promise().await;
    let offer = client.create_offer(None).await.unwrap();
    client.set_local_description(offer).await.unwrap();
    gathering.recv().await;
    let offer = client.local_description().await.unwrap();
    let response = app.oneshot(Request::builder().method("POST").uri("/whep")
        .header(header::CONTENT_TYPE,"application/sdp").body(Body::from(offer.sdp)).unwrap())
        .await.unwrap();
    assert_eq!(response.status(),StatusCode::CREATED);
    let sdp = axum::body::to_bytes(response.into_body(),usize::MAX).await.unwrap();
    client.set_remote_description(RTCSessionDescription::answer(String::from_utf8(sdp.to_vec()).unwrap()).unwrap())
        .await.unwrap();
    tokio::time::timeout(Duration::from_secs(8),async {
        while let Some((kind,payload)) = received.recv().await {
            if kind == RTPCodecType::Video {
                assert!(!payload.is_empty());
                return;
            }
        }
        panic!("video track closed before first packet");
    }).await.expect("H264 WHEP video RTP");
    client.close().await.unwrap();
}

#[tokio::test]
async fn ditto_worker_starts_when_a_viewer_connects() {
    let (dir, _state, app) = setup_test_env();
    // a stand-in worker: notes that it was started, says it is ready, then waits
    let started = dir.path().join("ditto-started");
    let script = dir.path().join("tools/ditto_env.sh");
    fs::write(&script, format!(
        "#!/bin/sh\ntouch '{}'\nprintf 'DTRY\\010\\000\\000\\000\\000\\000\\000\\000'\nexec sleep 30\n", started.display()
    )).unwrap();
    fs::set_permissions(&script, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();

    let offer_sdp = generate_client_sdp_offer().await;
    let (_, val) = req_json(
        &app,
        Request::builder()
            .method("POST")
            .uri("/offer")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(json!({ "sdp": offer_sdp, "type": "offer" }).to_string()))
            .unwrap(),
    )
    .await;
    assert_eq!(val["type"], "answer");

    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while !started.exists() && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(started.exists(), "the Ditto worker was not started on connect");
}

/// A Ditto worker that answers like the real one but takes `seconds_per_frame` per rendered frame.
fn slow_ditto_worker(state: &AppState, seconds_per_frame: f64) {
    ditto_worker_noting_frames(state, seconds_per_frame);
}

/// The same, writing the avatar frames each step asks for to the returned file, a line a step.
fn ditto_worker_noting_frames(state: &AppState, seconds_per_frame: f64) -> std::path::PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let asked = state.paths.tools_dir.join("ditto-asked.txt");
    let env = state.paths.tools_dir.join("ditto_env.sh");
    fs::write(&env, "#!/bin/sh\nexec python3 \"$2\" \"$3\"\n").unwrap();
    fs::set_permissions(&env, fs::Permissions::from_mode(0o755)).unwrap();
    let worker_path = state.paths.livetalking_dir.join("avatars/ditto/worker.py");
    fs::create_dir_all(worker_path.parent().unwrap()).unwrap();
    fs::write(&worker_path, format!(r#"
import struct, sys, time
fmt = struct.Struct("<4siii")
source, output = sys.stdin.buffer, sys.stdout.buffer
output.write(struct.pack("<4sii", b"DTRY", 16, 0))  # no avatar frame places
output.flush()
while header := source.read(fmt.size):
    magic, samples, first, count = fmt.unpack(header)
    source.read(4 * samples)
    frames = struct.unpack(f"<{{count}}i", source.read(4 * count))
    with open({asked:?}, "a") as noted:
        noted.write(" ".join(map(str, frames)) + "\n")
    time.sleep({seconds_per_frame} * count)
    output.write(struct.pack("<4si", b"DTRE", count))
    for _ in range(count):
        output.write(b"\x01" + struct.pack("<6f", 1, 0, 0, 0, 1, 0) + b"\xff\x00\x00" * 256)
    output.flush()
"#)).unwrap();
    asked
}

#[tokio::test]
async fn running_dry_holds_the_picture_instead_of_stopping_the_stream() {
    // a gap in what is sent left the browser's audio and video buffers to catch up on their own,
    // and the mouth no longer matched the voice
    let (_dir, state, _app) = setup_test_env();
    slow_ditto_worker(&state, 0.055);
    let opt = SessionOpt::from_config(&state.config_snapshot(), "sid-dry-ditto", Some("test_host".into()));
    let sid = state.sessions.create_session(opt).unwrap();
    let session = state.sessions.get_session(&sid).unwrap();
    let mut bus = session.media.subscribe();
    let sent = tokio::spawn(async move {
        let mut frames = Vec::new();
        while let Ok(frame) = bus.recv().await {
            frames.push((tokio::time::Instant::now(), frame.pcm.iter().any(|s| s.abs() > 0.01)));
        }
        frames
    });
    // 4 s of speech: 100 frames, rendered in 5.5 s, so the 0.48 s preroll runs out
    let pcm: Vec<f32> = (0..100 * 640).map(|i| (i as f32 * 0.07).sin() * 0.3).collect();
    let generation = session.talk_generation();
    session.media.play(&session, pcm, generation, None, None, None).await;
    state.sessions.remove_session(&sid);
    drop(session);
    let frames = tokio::time::timeout(Duration::from_secs(5), sent).await.unwrap().unwrap();
    assert_eq!(frames.iter().filter(|(_, speech)| *speech).count(), 100, "every speech frame was played");
    let first = frames.iter().position(|(_, speech)| *speech).unwrap();
    let last = frames.iter().rposition(|(_, speech)| *speech).unwrap();
    let held = frames[first..=last].iter().filter(|(_, speech)| !speech).count();
    assert!(held > 0, "the test did not run dry");
    let gaps: Vec<u128> = frames[first..=last].windows(2).map(|w| (w[1].0 - w[0].0).as_millis()).collect();
    assert!(gaps.iter().all(|&gap| gap < 80), "the stream stopped while it refilled (ms between frames): {gaps:?}");
}

#[tokio::test]
async fn speech_rendered_slower_than_it_plays_still_plays_evenly() {
    let (_dir, state, _app) = setup_test_env();
    // 55 ms a frame: Ditto while VoxCPM synthesizes on the same GPU (measured 60 ms), against 40 played
    slow_ditto_worker(&state, 0.055);
    let opt = SessionOpt::from_config(&state.config_snapshot(), "sid-slow-ditto", Some("test_host".into()));
    let sid = state.sessions.create_session(opt).unwrap();
    let session = state.sessions.get_session(&sid).unwrap();
    assert_eq!(session.opt.model, "ditto");
    let mut bus = session.media.subscribe();
    let heard = tokio::spawn(async move {
        let mut at = Vec::new();
        while let Ok(frame) = bus.recv().await {
            if frame.pcm.iter().any(|s| s.abs() > 0.01) {
                at.push(tokio::time::Instant::now());
            }
        }
        at
    });
    // 1.2 s of speech: 30 frames
    let pcm: Vec<f32> = (0..30 * 640).map(|i| (i as f32 * 0.07).sin() * 0.3).collect();
    let generation = session.talk_generation();
    session.media.play(&session, pcm, generation, None, None, None).await;
    state.sessions.remove_session(&sid);
    drop(session);
    let at = tokio::time::timeout(Duration::from_secs(5), heard).await.unwrap().unwrap();
    assert_eq!(at.len(), 30, "every speech frame was played");
    let gaps: Vec<u128> = at.windows(2).map(|w| (w[1] - w[0]).as_millis()).collect();
    assert!(gaps.iter().all(|&gap| gap < 80), "the speech stuttered (ms between frames): {gaps:?}");
}

/// A Ditto stand-in that notes it was started in the returned file, says it is ready, then waits.
fn noting_ditto_worker(dir: &Path) -> std::path::PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let started = dir.join("ditto-started");
    let script = dir.join("tools/ditto_env.sh");
    fs::write(
        &script,
        format!(
            "#!/bin/sh\ntouch '{}'\nprintf 'DTRY\\010\\000\\000\\000\\000\\000\\000\\000'\nexec sleep 30\n",
            started.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    started
}

#[tokio::test]
async fn a_viewer_connecting_with_lip_sync_off_starts_no_ditto_worker() {
    let (dir, state, app) = setup_test_env();
    let started = noting_ditto_worker(dir.path());
    state
        .settings
        .save(&json!({ "video_quality": "off" }))
        .unwrap();
    let sdp = generate_client_sdp_offer().await;
    assert_eq!(
        offer(&app, json!({ "sdp": sdp, "type": "offer" })).await["type"],
        "answer"
    );
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert!(!started.exists(), "the Ditto worker was started");
}

#[tokio::test]
async fn with_lip_sync_off_speech_plays_without_ditto() {
    let (dir, state, _app) = setup_test_env();
    let started = noting_ditto_worker(dir.path());
    let opt = SessionOpt::from_config(
        &state.config_snapshot(),
        "sid-no-lips",
        Some("test_host".into()),
    )
    .with_quality(VideoQuality::Off);
    let sid = state.sessions.create_session(opt).unwrap();
    let session = state.sessions.get_session(&sid).unwrap();
    let mut bus = session.media.subscribe();
    let heard = tokio::spawn(async move {
        let mut count = 0;
        while let Ok(frame) = bus.recv().await {
            count += usize::from(frame.pcm.iter().any(|s| s.abs() > 0.01));
        }
        count
    });
    let pcm: Vec<f32> = (0..30 * 640)
        .map(|i| (i as f32 * 0.07).sin() * 0.3)
        .collect();
    let generation = session.talk_generation();
    tokio::time::timeout(
        Duration::from_secs(5),
        session
            .media
            .play(&session, pcm, generation, None, None, None),
    )
    .await
    .expect("the speech waited for Ditto");
    state.sessions.remove_session(&sid);
    drop(session);
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(5), heard)
            .await
            .unwrap()
            .unwrap(),
        30
    );
    assert!(!started.exists(), "the Ditto worker was started");
}

#[tokio::test]
async fn a_lower_quality_caps_the_viewer_bitrate() {
    let (_dir, state, app) = setup_test_env();
    state
        .settings
        .save(&json!({ "video_quality": "low" }))
        .unwrap();
    let sdp = generate_client_sdp_offer().await;
    let sid = offer(&app, json!({ "sdp": sdp, "type": "offer" })).await["sessionid"]
        .as_str()
        .unwrap()
        .to_string();
    let video = state.sessions.get_session(&sid).unwrap().opt.video.clone();
    assert_eq!((video.kbps.min(1500), video.max_kbps), (video.kbps, 1500));
}

#[tokio::test]
async fn at_medium_quality_ditto_draws_every_other_frame() {
    let (_dir, state, _app) = setup_test_env();
    let asked = ditto_worker_noting_frames(&state, 0.0);
    let opt = SessionOpt::from_config(
        &state.config_snapshot(),
        "sid-half-lips",
        Some("test_host".into()),
    )
    .with_quality(VideoQuality::Medium);
    let sid = state.sessions.create_session(opt).unwrap();
    let session = state.sessions.get_session(&sid).unwrap();
    let pcm: Vec<f32> = (0..30 * 640)
        .map(|i| (i as f32 * 0.07).sin() * 0.3)
        .collect();
    let generation = session.talk_generation();
    session
        .media
        .play(&session, pcm, generation, None, None, None)
        .await;
    state.sessions.remove_session(&sid);
    let frames: Vec<i32> = fs::read_to_string(&asked)
        .unwrap()
        .split_whitespace()
        .map(|f| f.parse().unwrap())
        .collect();
    let drawn: Vec<bool> = frames.iter().map(|&f| f >= 0).collect();
    let alternating: Vec<bool> = (0..30).map(|i| i % 2 == 0).collect();
    assert_eq!(drawn, alternating, "avatar frames asked for: {frames:?}");
}

#[tokio::test]
async fn obs_comment_search_only_sends_comment_and_returns_context_to_host() {
    let (_dir, state, app) = setup_test_env();
    let calls = Arc::new(Mutex::new(Vec::<Value>::new()));
    let log = calls.clone();
    let upstream = Router::new().fallback(post(move |Json(body): Json<Value>| async move {
        let search = body.get("contents").is_some();
        let deciding = body.to_string().contains("【查】搜索关键词");
        log.lock().unwrap().push(body);
        if search {
            Json(json!({"candidates":[{"content":{"parts":[{"text":"测试检索资料"}]}}]}))
        } else if deciding {
            // the reply model asks to look it up first
            Json(json!({"choices":[{"message":{"content":"【查】今日 天气"}}]}))
        } else {
            // Only an action tag: stripped to nothing, so no speech in this routing test.
            Json(json!({"choices":[{"message":{"content":"【微笑】"}}]}))
        }
    }));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    state
        .settings
        .save(&json!({
            "keys":{"gemini":"gemini-test","openai":"openai-test"},
            "base_urls":{"gemini":format!("http://{addr}/v1"),"openai":format!("http://{addr}/v1")},
            "roles":{"chat":{"provider":"openai","model":"gpt-6.1-terra"},
                     "search":{"provider":"gemini","model":"gemini-3.5-flash-lite"}}
        }))
        .unwrap();
    let mut opt = SessionOpt::from_config(
        &state.config_snapshot(),
        "obs-search",
        Some("test_host".into()),
    );
    opt.obs_pair = Some("test-pair".into());
    let sid = state.sessions.create_session(opt).unwrap();
    for enabled in [false, true] {
        let body = json!({"sessionid":sid,"pair":"test-pair","persona":"角色设定","web_search":enabled,
            "event":{"kind":"chat","text":"今日天气怎么样？","web_search":true}});
        let (_, reply) = req_json(
            &app,
            Request::builder()
                .method("POST")
                .uri("/api/console/live-event")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await;
        assert_eq!(reply["code"], 0, "{reply}");
    }
    let calls = calls.lock().unwrap();
    // search off: one answer; search on: the model asks to look it up, the search, the answer
    assert_eq!(calls.len(), 4, "{calls:?}");
    assert_eq!(calls[0]["messages"][1]["content"], "今日天气怎么样？");
    assert!(!calls[0].to_string().contains("【查】"), "no search offered when it is off");
    assert!(calls[1].to_string().contains("【查】搜索关键词"));
    assert_eq!(calls[2]["tools"], json!([{"google_search":{}}]));
    let asked = calls[2]["contents"][0]["parts"][0]["text"].as_str().unwrap();
    assert!(asked.ends_with("观众评论：今日天气怎么样？\n搜索关键词：今日 天气"), "{asked}");
    assert!(!calls[2].to_string().contains("角色设定"));
    let answer = calls[3]["messages"][1]["content"].as_str().unwrap();
    assert!(answer.contains("测试检索资料"), "{answer}");
    assert!(!calls[3].to_string().contains("【查】搜索关键词"), "the answer is not asked to decide again");
}

#[tokio::test]
async fn gift_show_store_rejects_other_clips_and_bad_counts() {
    let (_dir, _state, app) = setup_test_env();
    let path = "/api/console/gift-show?avatar=test_host";
    for (items, max, ok) in [
        (json!(["wave", "heart"]), 2, true),
        (json!(["missing"]), 1, false),
        (json!(["wave"]), 2, false),
    ] {
        let (_, result) = req_json(
            &app,
            Request::builder()
                .method("POST")
                .uri(path)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({"items":items,"min":1,"max":max,"mode":"random"}).to_string(),
                ))
                .unwrap(),
        )
        .await;
        assert_eq!(result["code"] == 0, ok, "{result}");
    }
    let (_, saved) = req_json(
        &app,
        Request::builder().uri(path).body(Body::empty()).unwrap(),
    )
    .await;
    assert_eq!(saved["data"]["show"]["items"], json!(["wave", "heart"]));
}

#[tokio::test]
async fn rehearsal_address_only_redirects_from_local_console() {
    let (_dir, state, app) = setup_test_env();
    let dir = state.paths.repo_root.join("data/rehearsal");
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join("keys.json"),
        json!({"setup":"a".repeat(32)}).to_string(),
    )
    .unwrap();
    fs::write(
        dir.join("local.yml"),
        json!({"rtmpAddress":"192.168.1.2:1935"}).to_string(),
    )
    .unwrap();
    for (host, origin, allowed) in [
        ("localhost:18230", "http://localhost:18230/", true),
        ("localhost:18230", "http://other.example/", false),
        ("public.example", "https://public.example/", false),
    ] {
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/console/rehearsal?avatar=test_host")
                    .header("host", host)
                    .header("referer", origin)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status().is_redirection(), allowed);
        if allowed {
            assert!(
                response.headers()["location"]
                    .to_str()
                    .unwrap()
                    .ends_with("/#avatar=test_host")
            );
        } else {
            assert!(response.headers().get("location").is_none());
        }
    }
}

#[tokio::test]
async fn live_events_posted_by_local_tools_reach_the_console_stream() {
    let (_dir, state, app) = setup_test_env();
    let mut rx = state.live_events.subscribe();
    let post = |origin: Option<&str>, body: Value| {
        let mut req = Request::builder()
            .method("POST")
            .uri("/api/live/events")
            .header(header::HOST, "127.0.0.1:18230")
            .header(header::CONTENT_TYPE, "application/json");
        if let Some(origin) = origin {
            req = req.header(header::ORIGIN, origin);
        }
        req.body(Body::from(body.to_string())).unwrap()
    };
    let events = json!([
        {"kind":"chat","name":"小鱼","text":"主播好","platform":"douyin"},
        {"kind":"gift","name":"阿蓝","gift":"小心心","count":3},
        {"kind":"like"}
    ]);
    let (status, reply) = req_json(&app, post(None, events)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(reply["data"], json!({"accepted":2,"listening":true}), "{reply}");
    assert_eq!(rx.recv().await.unwrap()["text"], "主播好");
    assert_eq!(rx.recv().await.unwrap()["count"], 3);

    let (_, own_page) = req_json(&app, post(Some("http://127.0.0.1:18230"), json!({"kind":"chat","text":"测试"}))).await;
    assert_eq!(own_page["code"], 0, "{own_page}");
    assert_eq!(rx.recv().await.unwrap()["text"], "测试");

    let res = app
        .clone()
        .oneshot(post(Some("https://evil.example"), json!({"kind":"chat","text":"替我说"})))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::FORBIDDEN);
    assert!(rx.try_recv().is_err());
}

#[tokio::test]
async fn a_host_gets_lines_written_from_its_persona_spoken_in_its_voice_and_kept_over_a_reimport() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (url, counters) = spawn_mock_externals().await;
    let (_dir, state, app) = setup_test_env();
    unsafe { std::env::set_var("VOXCPM_URL", &url); }
    state.settings.save(&json!({
        "keys": { "deepseek": "sk-test-key" },
        "base_urls": { "deepseek": format!("{url}/v1") },
        "roles": { "persona": { "provider": "deepseek", "model": "deepseek-flash", "thinking": "off" } }
    })).unwrap();
    let persona = state.paths.avatars_dir.join("test_host").join("persona.json");
    let import = || fs::write(&persona, json!({
        "name": "测试主播", "system_prompt": "你是测试主播，活泼开朗。", "voice_id": "v1"
    }).to_string()).unwrap();
    import();

    let (_, none) = get_json(&app, "/api/console/host-lines?avatar=test_host").await;
    assert_eq!((none["data"]["fillers"].as_array().map(Vec::len), none["data"]["fillers_on"].as_bool()), (Some(0), Some(false)));

    *counters.llm_reply.lock().unwrap() = r#"{"fillers": ["嗯……让我想想啊。", "哎呀，这个嘛。", "好嘞好嘞。"],
        "holding": ["这个我得查一查，马上告诉你。", "等我翻翻资料哦。"],
        "catchphrases": ["宝子们冲呀！", "测试主播在这儿呢。", "稳稳的。"]}"#.into();
    let (_, made) = post_json(&app, "/api/console/host-lines/generate", json!({"avatar": "test_host"})).await;
    assert_eq!(made["code"], 0, "{made}");
    assert_eq!(made["data"]["voice_id"], "v1", "spoken in the host's current voice");
    assert_eq!(made["data"]["fillers_on"], true, "fillers are on for a host that has them");
    assert_eq!(made["data"]["holding"][0]["text"], "这个我得查一查，马上告诉你。");

    // the holding lines and catchphrases are spoken ahead into the phrase cache
    let mut ready = 0;
    for _ in 0..40 {
        let (_, v) = get_json(&app, "/api/console/host-lines?avatar=test_host").await;
        ready = ["holding", "catchphrases"].iter()
            .flat_map(|k| v["data"][k].as_array().unwrap().clone())
            .filter(|l| l["ready"] == true).count();
        if ready == 5 { break; }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert_eq!(ready, 5);
    assert!(state.phrases.phrase_audio_path("voxcpm2", "v1", "等我翻翻资料哦。").is_file());

    // a recorded line can be heard in the console
    let resp = app.clone().oneshot(Request::builder()
        .uri("/api/console/host-lines/audio?avatar=test_host&kind=holding&i=1").body(Body::empty()).unwrap()).await.unwrap();
    assert_eq!(resp.headers()[header::CONTENT_TYPE], "audio/wav");
    let wav = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    assert!(wav.starts_with(b"RIFF") && wav.len() > 44);
    let (_, missing) = get_json(&app, "/api/console/host-lines/audio?avatar=test_host&kind=holding&i=9").await;
    assert_eq!(missing["code"], -1);

    let (_, off) = post_json(&app, "/api/console/host-lines/fillers", json!({"avatar": "test_host", "on": false})).await;
    assert_eq!(off["data"]["fillers_on"], false);
    import();
    let (_, after) = get_json(&app, "/api/console/host-lines?avatar=test_host").await;
    assert_eq!(after["data"]["catchphrases"].as_array().unwrap().len(), 3, "a re-import keeps the lines");
    assert_eq!(after["data"]["fillers_on"], false);

    // a bad answer is refused, and the lines stay as they were
    *counters.llm_reply.lock().unwrap() = "我不想写".into();
    let (_, bad) = post_json(&app, "/api/console/host-lines/generate", json!({"avatar": "test_host"})).await;
    assert_eq!(bad["code"], -1);
    let (_, kept) = get_json(&app, "/api/console/host-lines?avatar=test_host").await;
    assert_eq!(kept["data"]["fillers"].as_array().unwrap().len(), 3);
}

#[tokio::test]
async fn a_host_gets_voices_designed_from_its_persona_or_uploaded_and_keeps_them_over_a_reimport() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (url, counters) = spawn_mock_externals().await;
    let (_dir, state, app) = setup_test_env();
    unsafe { std::env::set_var("VOXCPM_URL", &url); }
    state.settings.save(&json!({
        "keys": { "deepseek": "sk-test-key" },
        "base_urls": { "deepseek": format!("{url}/v1") },
        "roles": { "persona": { "provider": "deepseek", "model": "deepseek-flash", "thinking": "off" } }
    })).unwrap();
    let persona = state.paths.avatars_dir.join("test_host").join("persona.json");
    let import = || fs::write(&persona, json!({
        "name": "测试主播", "system_prompt": "你是测试主播，活泼开朗。", "voice_id": "v1"
    }).to_string()).unwrap();
    import();
    let host = |st: &Value| st["data"]["avatar_personas"]["test_host"].clone();
    let names = |v: &Value| v["voices"].as_array().unwrap().iter().map(|v| v["name"].as_str().unwrap().to_owned()).collect::<Vec<_>>();

    let (_, st) = get_json(&app, "/api/console/status").await;
    assert_eq!((host(&st)["voice_source"].as_str(), names(&host(&st))), (Some("package"), vec!["温柔女声".to_owned()]),
        "the package voice goes by its name in the library");

    // the persona model describes the voice and writes a sample line
    *counters.llm_reply.lock().unwrap() =
        r#"{"description": "二十出头的年轻女性，声音清亮，语气活泼", "text": "大家好呀，欢迎来到直播间！"}"#.into();
    let (_, s) = post_json(&app, "/api/console/host-voice/suggest", json!({"avatar": "test_host"})).await;
    assert_eq!(s["data"]["description"], "二十出头的年轻女性，声音清亮，语气活泼");
    let ask = json!({"description": s["data"]["description"], "text": s["data"]["text"]});
    let (_, c) = post_json(&app, "/api/console/host-voice/sample", ask.clone()).await;
    assert!(c["data"]["audio"].as_str().unwrap().starts_with("data:audio/wav;base64,UklGR"), "{c}");
    assert!(c["data"]["seed"].is_u64());

    // kept beside the package voice: <name>-2, and current at once
    let mut keep = ask.clone();
    keep["avatar"] = json!("test_host");
    keep["seed"] = c["data"]["seed"].clone();
    keep["mode"] = json!("keep");
    let (_, k) = post_json(&app, "/api/console/host-voice/design", keep.clone()).await;
    assert_eq!((k["data"]["voice_id"].as_str(), k["data"]["voice_source"].as_str()), (Some("v_designed"), Some("local")), "{k}");
    assert_eq!(names(&k["data"]), ["温柔女声", "测试主播-2"]);

    // an upload that overwrites replaces that voice, which leaves the library
    let boundary = "host-voice";
    let req = Request::builder().method("POST").uri("/api/console/host-voice/upload")
        .header(header::CONTENT_TYPE, format!("multipart/form-data; boundary={boundary}"))
        .body(Body::from(multipart_body(boundary, &[
            ("avatar", None, None, b"test_host"), ("mode", None, None, b"overwrite"),
            ("audio", Some("me.wav"), Some("audio/wav"), &minimal_wav_16k_bytes(500)),
        ]))).unwrap();
    let (_, u) = req_json(&app, req).await;
    assert_eq!(u["data"]["voice_id"], "v_cloned", "{u}");
    assert_eq!(names(&u["data"]), ["温柔女声", "测试主播-2"]);
    assert_eq!(*counters.deleted_voices.lock().unwrap(), ["v_designed"]);

    // a re-import rewrites persona.json; the voices made here stay
    import();
    let (_, st) = get_json(&app, "/api/console/status").await;
    assert_eq!(host(&st)["voice_id"], "v_cloned");

    // any saved voice can be used, another host's too; a borrowed voice is never overwritten
    let (_, luna) = post_json(&app, "/api/console/host-voice/use", json!({"avatar": "test_host", "voice_id": "v_luna"})).await;
    assert_eq!((luna["data"]["voice_id"].as_str(), luna["data"]["voice_source"].as_str()), (Some("v_luna"), Some("other")));
    let mut over = keep.clone();
    over["mode"] = json!("overwrite");
    let (_, beside) = post_json(&app, "/api/console/host-voice/design", over.clone()).await;
    assert_eq!(names(&beside["data"]), ["温柔女声", "测试主播-2", "测试主播-3"]);
    assert_eq!(counters.deleted_voices.lock().unwrap().len(), 1, "露娜's voice stays");

    // the package voice can be overwritten as well: the new voice takes its name
    let (_, back) = post_json(&app, "/api/console/host-voice/use", json!({"avatar": "test_host", "voice_id": "v1"})).await;
    assert_eq!(back["data"]["voice_source"], "package");
    let (_, pkg) = post_json(&app, "/api/console/host-voice/design", over).await;
    assert_eq!(pkg["data"]["voice_id"], "v_designed");
    assert_eq!(names(&pkg["data"]), ["测试主播-2", "温柔女声"], "{pkg}");
    assert_eq!(counters.deleted_voices.lock().unwrap().last().map(String::as_str), Some("v1"));
    import();
    let (_, st) = get_json(&app, "/api/console/status").await;
    assert_eq!((host(&st)["voice_id"].as_str(), names(&host(&st)).len()), (Some("v_designed"), 2),
        "a re-import does not bring the overwritten package voice back");

    let (_, other) = post_json(&app, "/api/console/host-voice/use", json!({"avatar": "test_host", "voice_id": "nope"})).await;
    assert_eq!(other["code"], -1);
    let (_, nobody) = post_json(&app, "/api/console/host-voice/suggest", json!({"avatar": "nobody"})).await;
    assert_eq!(nobody["code"], -1);
}
