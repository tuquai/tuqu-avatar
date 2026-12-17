//! PI_HARNESS regression tests using fake Pi RPC and the configured provider path.

use std::{
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use axum::{Json, Router, extract::State, http::HeaderMap, routing::post};
use digital_avatar_rust::{
    claw::{
        client::PiHarness,
        pi_client::{PiRoleConfig, PiRolePool, PiRolePoolConfig},
    },
    data::settings::SettingsStore,
    services::llm,
};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::sync::mpsc;

const OWNER: &str = "openclaw/owner-console";

struct Fixture {
    _dir: TempDir,
    harness: PiHarness,
    settings: SettingsStore,
    calls: Arc<AtomicUsize>,
}

impl Fixture {
    async fn new(enabled: bool, strict: bool) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_owned();
        let pool = PiRolePool::new(PiRolePoolConfig::default(), move |agent| {
            let mut config = PiRoleConfig::new(agent, root.join(agent));
            config.pi_bin = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake_pi.py");
            Ok(config)
        });
        let harness = PiHarness::new(
            enabled,
            strict,
            OWNER.into(),
            "local-test-token".parse().ok(),
            pool,
        );

        let calls = Arc::new(AtomicUsize::new(0));
        let app = Router::new()
            .route(
                "/v1/chat/completions",
                post(
                    |State(calls): State<Arc<AtomicUsize>>, Json(body): Json<Value>| async move {
                        assert_eq!(body["model"], "configured-chat");
                        calls.fetch_add(1, Ordering::SeqCst);
                        Json(json!({"choices":[{"message":{"content":"provider reply"}}]}))
                    },
                ),
            )
            .with_state(Arc::clone(&calls));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/v1", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let settings = SettingsStore::new(dir.path().join("settings.json"));
        settings
            .save(&json!({
                "keys": {"openai":"sk-test"}, "base_urls":{"openai":base},
                "roles":{"chat":{"provider":"openai","model":"configured-chat","thinking":"off"},
                         "search":{"provider":"openai","model":"configured-chat","thinking":"off"}}
            }))
            .unwrap();
        Self {
            _dir: dir,
            harness,
            settings,
            calls,
        }
    }

    async fn reply(
        &self,
        model: &str,
        prompt: &str,
        tools: Option<&[Value]>,
        text: Option<&mpsc::UnboundedSender<String>>,
        timeout: Duration,
    ) -> Result<llm::LlmReply, String> {
        llm::owner_chat(
            &self.settings,
            &self.harness,
            model,
            prompt,
            &[json!({"role":"user","content":prompt})],
            tools,
            timeout,
            text,
        )
        .await
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

const TIMEOUT: Duration = Duration::from_secs(3);

#[tokio::test]
async fn owner_without_tools_uses_pi() {
    let fx = Fixture::new(true, false).await;
    for tools in [None, Some([].as_slice())] {
        assert_eq!(
            fx.reply(OWNER, "multi_delta", tools, None, TIMEOUT)
                .await
                .unwrap()
                .text,
            "你好，世界！"
        );
    }
    assert_eq!(fx.calls(), 0);
}

#[tokio::test]
async fn owner_with_host_tools_uses_existing_provider() {
    let fx = Fixture::new(true, false).await;
    let tools = [json!({"type":"function","function":{"name":"host_tool"}})];
    assert_eq!(
        fx.reply(OWNER, "multi_delta", Some(&tools), None, TIMEOUT)
            .await
            .unwrap()
            .text,
        "provider reply"
    );
    assert_eq!(fx.calls(), 1);
}

#[tokio::test]
async fn disabled_switch_uses_existing_provider() {
    let fx = Fixture::new(false, true).await;
    assert_eq!(
        fx.reply(OWNER, "multi_delta", None, None, TIMEOUT)
            .await
            .unwrap()
            .text,
        "provider reply"
    );
    assert_eq!(fx.calls(), 1);
}

#[tokio::test]
async fn host_role_and_invalid_owner_models_use_existing_provider() {
    let fx = Fixture::new(true, true).await;
    for model in [
        "openclaw/host-console",
        "openclaw/role-console",
        "openclaw/owner-",
        "openclaw/owner-../host-console",
    ] {
        assert_eq!(
            fx.reply(model, "multi_delta", None, None, TIMEOUT)
                .await
                .unwrap()
                .text,
            "provider reply"
        );
    }
    assert_eq!(fx.calls(), 4);
}

#[tokio::test]
async fn pi_rpc_error_falls_back_once() {
    let fx = Fixture::new(true, false).await;
    assert_eq!(
        fx.reply(OWNER, "rpc_error", None, None, TIMEOUT)
            .await
            .unwrap()
            .text,
        "provider reply"
    );
    assert_eq!(fx.calls(), 1);
}

#[tokio::test]
async fn pi_timeout_falls_back_once() {
    let fx = Fixture::new(true, false).await;
    assert_eq!(
        fx.reply(OWNER, "hang", None, None, Duration::from_millis(100))
            .await
            .unwrap()
            .text,
        "provider reply"
    );
    assert_eq!(fx.calls(), 1);
}

#[tokio::test]
async fn pi_empty_answer_falls_back_once() {
    let fx = Fixture::new(true, false).await;
    assert_eq!(
        fx.reply(OWNER, "handled", None, None, TIMEOUT)
            .await
            .unwrap()
            .text,
        "provider reply"
    );
    assert_eq!(fx.calls(), 1);
}

#[tokio::test]
async fn strict_pi_failure_skips_existing_provider() {
    let fx = Fixture::new(true, true).await;
    for prompt in ["rpc_error", "handled", "provider_error"] {
        let error = fx
            .reply(OWNER, prompt, None, None, TIMEOUT)
            .await
            .unwrap_err();
        assert!(error.starts_with("NotRunning:"), "{error}");
    }
    assert_eq!(fx.calls(), 0);
}

#[tokio::test]
async fn successful_stream_delivers_pi_chunks_in_order() {
    let fx = Fixture::new(true, false).await;
    let (tx, mut rx) = mpsc::unbounded_channel();
    let started = std::time::Instant::now();
    let request = fx.reply(OWNER, "multi_delta_delayed", None, Some(&tx), TIMEOUT);
    tokio::pin!(request);
    let first = tokio::select! {
        biased;
        result = &mut request => panic!("Pi finished before the first chunk was read: {result:?}"),
        piece = rx.recv() => piece.unwrap(),
    };
    let first_elapsed = started.elapsed();
    let reply = request.await.unwrap();
    eprintln!(
        "first chunk: {first_elapsed:?}, turn complete: {:?}",
        started.elapsed()
    );
    let mut chunks = vec![first];
    while let Ok(chunk) = rx.try_recv() {
        chunks.push(chunk);
    }
    assert_eq!(chunks, ["你", "好，", "世界", "！"]);
    assert_eq!(reply.text, chunks.concat());
    assert_eq!(fx.calls(), 0);
}

#[tokio::test]
async fn stream_delivers_final_message_without_deltas() {
    let fx = Fixture::new(true, false).await;
    let (tx, mut rx) = mpsc::unbounded_channel();
    let reply = fx
        .reply(OWNER, "slow_50ms", None, Some(&tx), TIMEOUT)
        .await
        .unwrap();
    drop(tx);
    assert!(reply.text.starts_with("slow_ok|pid="));
    assert_eq!(rx.recv().await.as_deref(), Some(reply.text.as_str()));
    assert_eq!(rx.recv().await, None);
    assert_eq!(fx.calls(), 0);
}

#[tokio::test]
async fn stream_reconciles_final_text_with_deltas_from_its_own_message() {
    let fx = Fixture::new(true, false).await;
    for (prompt, expected) in [
        ("tool_answer_snapshot", &["正在查询甲。", "甲。"][..]),
        (
            "tool_answer_partial_delta",
            &["正在查询甲。", "甲", "。"][..],
        ),
    ] {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let reply = fx
            .reply(OWNER, prompt, None, Some(&tx), TIMEOUT)
            .await
            .unwrap();
        drop(tx);
        let mut chunks = Vec::new();
        while let Some(chunk) = rx.recv().await {
            chunks.push(chunk);
        }
        assert_eq!(chunks, expected, "{prompt}");
        assert_eq!(reply.text, "甲。", "{prompt}");
    }
    assert_eq!(fx.calls(), 0);
}

#[tokio::test]
async fn stream_failures_fall_back_once() {
    let fx = Fixture::new(true, false).await;
    for (index, (prompt, timeout, partial)) in [
        ("rpc_error", TIMEOUT, None),
        ("provider_error", TIMEOUT, None),
        ("handled", TIMEOUT, None),
        (
            "hang",
            Duration::from_millis(300),
            Some("partial-before-hang"),
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let reply = fx
            .reply(OWNER, prompt, None, Some(&tx), timeout)
            .await
            .unwrap();
        drop(tx);
        if let Some(partial) = partial {
            assert_eq!(rx.recv().await.as_deref(), Some(partial));
        }
        assert_eq!(rx.recv().await.as_deref(), Some("provider reply"));
        assert_eq!(rx.recv().await, None);
        assert_eq!(reply.text, "provider reply");
        assert_eq!(fx.calls(), index + 1);
    }
}

#[tokio::test]
async fn strict_stream_failures_skip_existing_provider() {
    let fx = Fixture::new(true, true).await;
    for (prompt, timeout, partial) in [
        ("rpc_error", TIMEOUT, None),
        ("provider_error", TIMEOUT, None),
        ("handled", TIMEOUT, None),
        (
            "hang",
            Duration::from_millis(300),
            Some("partial-before-hang"),
        ),
    ] {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let error = fx
            .reply(OWNER, prompt, None, Some(&tx), timeout)
            .await
            .unwrap_err();
        drop(tx);
        assert_eq!(rx.recv().await.as_deref(), partial);
        assert_eq!(rx.recv().await, None);
        assert!(error.starts_with("NotRunning:"), "{error}");
    }
    assert_eq!(fx.calls(), 0);
}

#[tokio::test]
async fn owner_model_requires_a_deployment_credential() {
    let fx = Fixture::new(true, false).await;
    let mut headers = HeaderMap::new();
    assert_eq!(fx.harness.authorized_model(&headers), None);
    headers.insert("x-pi-owner-token", "wrong".parse().unwrap());
    assert_eq!(fx.harness.authorized_model(&headers), None);
    headers.insert("x-pi-owner-token", "local-test-token".parse().unwrap());
    assert_eq!(fx.harness.authorized_model(&headers), Some(OWNER));
}

#[tokio::test]
async fn human_route_selects_pi_only_for_authenticated_private_console() {
    use axum::{body::Body, http::Request};
    use digital_avatar_rust::{
        build_app,
        config::{AppConfig, Paths},
        services::voxcpm::write_npy_f32,
        session::SessionOpt,
        state::AppState,
    };
    use std::fs;
    use tower::ServiceExt;

    let fx = Fixture::new(true, false).await;
    let paths = Paths::from_repo_root_isolated(fx._dir.path().to_owned());
    fs::create_dir_all(paths.moods_json.parent().unwrap()).unwrap();
    fs::write(
        &paths.moods_json,
        r#"{"moods":{"neutral":{"label":"自然","kind":"idle"}}}"#,
    )
    .unwrap();
    fs::create_dir_all(paths.settings_file.parent().unwrap()).unwrap();
    fs::copy(fx._dir.path().join("settings.json"), &paths.settings_file).unwrap();

    let mut state = AppState::new(AppConfig::default_for_tests(&paths), paths).unwrap();
    Arc::get_mut(&mut state).unwrap().pi_harness = Arc::new(fx.harness);
    for line in ["你好，世界！", "provider reply"] {
        let audio = state.phrases.phrase_audio_path("voxcpm2", "pi-test", line);
        fs::create_dir_all(audio.parent().unwrap()).unwrap();
        write_npy_f32(&audio, &[0.0; 320]).unwrap();
    }
    let app = build_app(state.clone());
    for (credential, viewer_session, expected) in [
        (Some("local-test-token"), false, "你好，世界！"),
        (None, false, "provider reply"),
        (Some("local-test-token"), true, "provider reply"),
    ] {
        let sid = state
            .sessions
            .create_session(SessionOpt::from_config(&state.config_snapshot(), "", None))
            .unwrap();
        let session = state.sessions.get_session(&sid).unwrap();
        if viewer_session {
            *session.host_id.lock().unwrap() = Some("published-host".into());
        }
        let (_sub, mut rx) = session.subscribe_sse();
        let mut request = Request::post("/human").header("content-type", "application/json");
        if let Some(credential) = credential {
            request = request.header("x-pi-owner-token", credential);
        }
        let response = app
            .clone()
            .oneshot(
                request
                    .body(Body::from(
                        json!({
                            "sessionid":sid, "type":"chat", "text":"multi_delta",
                            "llm":{"model":OWNER}, "tts":{"voice_id":"pi-test"}
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        let body = axum::body::to_bytes(response.into_body(), 1024)
            .await
            .unwrap();
        assert_eq!(serde_json::from_slice::<Value>(&body).unwrap()["code"], 0);

        let text = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let event: Value = serde_json::from_str(&rx.recv().await.unwrap()).unwrap();
                if event["status"] == "start" {
                    break event["text"].as_str().unwrap().to_owned();
                }
                assert_ne!(event["status"], "error", "{event}");
            }
        })
        .await
        .expect("console audio did not start");
        assert_eq!(text, expected);
        state.sessions.remove_session(&sid);
    }
    assert_eq!(fx.calls.load(Ordering::SeqCst), 2);
}
