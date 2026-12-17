//! Model calls going to Pi or the API by the routing agreed on 2026-12-09
//! (docs/plan-llm-routing.md, stage 3), against the fake Pi and a mock API.

use std::{
    fs,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use axum::{Json, Router, extract::State, routing::post};
use digital_avatar_rust::{
    build_app,
    claw::{
        client::{PiHarness, prepare_task_role},
        pi_client::{PiRoleConfig, PiRolePool, PiRolePoolConfig},
    },
    config::{AppConfig, Paths},
    services::{
        llm_route::{Job, Via},
        llm_run::Ask,
    },
    state::AppState,
};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::net::TcpListener;
use tower::ServiceExt;

struct Env {
    _dir: TempDir,
    state: Arc<AppState>,
    api_calls: Arc<AtomicUsize>,
}

async fn mock_api() -> (String, Arc<AtomicUsize>) {
    let calls = Arc::new(AtomicUsize::new(0));
    let app = Router::new()
        .route(
            "/v1/chat/completions",
            post(
                |State(calls): State<Arc<AtomicUsize>>, Json(_body): Json<Value>| async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    Json(json!({"choices": [{"message": {"content": "api reply"}}]}))
                },
            ),
        )
        .with_state(Arc::clone(&calls));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (base, calls)
}

/// `pi`: Pi takes over (OpenAI subscription, logged in); `api`: the OpenAI key is filled in.
async fn env(pi: bool, api: bool) -> Env {
    let dir = TempDir::new().unwrap();
    let paths = Paths::from_repo_root_isolated(dir.path().to_path_buf());
    fs::create_dir_all(&paths.web_dir).unwrap();
    fs::create_dir_all(paths.moods_json.parent().unwrap()).unwrap();
    fs::write(
        &paths.moods_json,
        r#"{"moods":{"neutral":{"label":"自然","kind":"idle"}}}"#,
    )
    .unwrap();

    let (base, api_calls) = mock_api().await;
    let role = json!({"provider": "openai", "model": "gpt-test", "thinking": "off"});
    let roles: serde_json::Map<String, Value> =
        ["chat", "read", "vision", "work", "persona"]
            .iter()
            .map(|name| (name.to_string(), role.clone()))
            .collect();
    let settings = json!({
        "keys": if api { json!({"openai": "sk-test-1234567890"}) } else { json!({}) },
        "base_urls": {"openai": base},
        "roles": roles,
        "host_mode": if pi { "pi" } else { "api" },
        "pi": {"provider": "openai-codex", "model": "gpt-6.1-terra"},
    });
    fs::create_dir_all(paths.settings_file.parent().unwrap()).unwrap();
    fs::write(&paths.settings_file, settings.to_string()).unwrap();
    fs::create_dir_all(&paths.pi_agent_dir).unwrap();
    fs::write(
        paths.pi_agent_dir.join("auth.json"),
        json!({"openai-codex": {"type": "oauth", "access": "a", "refresh": "r", "expires": 4102444800000u64}})
            .to_string(),
    )
    .unwrap();

    let mut state = AppState::new(AppConfig::default_for_tests(&paths), paths.clone()).unwrap();
    let root = dir.path().join("pi-roles");
    let pool = PiRolePool::new(PiRolePoolConfig::default(), move |agent| {
        let mut config = PiRoleConfig::new(agent, root.join(agent));
        config.pi_bin = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake_pi.py");
        prepare_task_role(&mut config)?;
        Ok(config)
    });
    Arc::get_mut(&mut state).unwrap().pi_harness = Arc::new(PiHarness::new(
        false,
        false,
        "openclaw/owner-console".into(),
        None,
        pool,
    ));
    Env {
        _dir: dir,
        state,
        api_calls,
    }
}

fn say(text: &str) -> Vec<Value> {
    vec![json!({"role": "user", "content": text})]
}

fn ask(job: Job, messages: &[Value], timeout_secs: u64) -> Ask<'_> {
    Ask {
        job,
        messages,
        images: &[],
        thinking: None,
        max_tokens: None,
        timeout_secs,
    }
}

#[tokio::test]
async fn a_read_script_goes_to_pi_when_pi_takes_over() {
    let env = env(true, true).await;
    let reply = env
        .state
        .llm()
        .complete(ask(Job::ReadScript, &say("report_task"), 10))
        .await
        .unwrap();
    assert_eq!(reply.via, Via::Pi);
    assert_eq!(env.api_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn a_read_script_asks_the_owner_before_using_the_api_after_pi_fails() {
    let env = env(true, true).await;
    let llm = env.state.llm();
    let messages = say("provider_error");
    let running = tokio::spawn(async move { llm.complete(ask(Job::ReadScript, &messages, 10)).await });

    let asked = wait_for_ask(&env.state).await;
    assert_eq!(asked["job"], "照稿编排");
    assert!(
        asked["reason"].as_str().unwrap().contains("ECONNREFUSED"),
        "{asked}"
    );
    assert!(
        env.state
            .llm_asks
            .answer(asked["id"].as_u64().unwrap(), true)
    );

    let reply = running.await.unwrap().unwrap();
    assert_eq!((reply.via, reply.text.as_str()), (Via::Api, "api reply"));
    assert_eq!(env.api_calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn a_read_script_the_owner_keeps_off_the_api_fails_and_says_so() {
    let env = env(true, true).await;
    let llm = env.state.llm();
    let messages = say("provider_error");
    let running = tokio::spawn(async move { llm.complete(ask(Job::ReadScript, &messages, 10)).await });

    let asked = wait_for_ask(&env.state).await;
    env.state
        .llm_asks
        .answer(asked["id"].as_u64().unwrap(), false);

    let error = running.await.unwrap().unwrap_err();
    assert!(error.contains("没有改用 API"), "{error}");
    assert_eq!(env.api_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn with_pi_logged_out_a_read_script_asks_before_it_goes_to_the_api() {
    let env = env(true, true).await;
    fs::remove_file(env.state.paths.pi_agent_dir.join("auth.json")).unwrap();
    let route = env.state.llm().route(Job::ReadScript);
    assert_eq!(
        (route["via"].as_str(), route["asks"].as_bool()),
        (Some("api"), Some(true)),
        "{route}"
    );

    let llm = env.state.llm();
    let messages = say("hello");
    let running = tokio::spawn(async move { llm.complete(ask(Job::ReadScript, &messages, 10)).await });
    let asked = wait_for_ask(&env.state).await;
    let reason = asked["reason"].as_str().unwrap();
    assert!(
        reason.starts_with("照稿编排用 Pi 做不了") && reason.contains("没有登录"),
        "{reason}"
    );
    assert_eq!(
        env.api_calls.load(Ordering::SeqCst),
        0,
        "nothing is paid for before the owner says yes"
    );
    env.state
        .llm_asks
        .answer(asked["id"].as_u64().unwrap(), true);
    assert_eq!(running.await.unwrap().unwrap().via, Via::Api);
}

#[tokio::test]
async fn with_pi_logged_out_a_live_job_goes_to_the_api_without_asking() {
    let env = env(true, true).await;
    fs::remove_file(env.state.paths.pi_agent_dir.join("auth.json")).unwrap();
    let reply = env
        .state
        .llm()
        .complete(ask(Job::Work, &say("hello"), 10))
        .await
        .unwrap();
    assert_eq!(reply.via, Via::Api);
}

#[tokio::test]
async fn a_live_job_falls_back_to_the_api_without_asking() {
    let env = env(true, true).await;
    let reply = env
        .state
        .llm()
        .complete(ask(Job::Work, &say("provider_error"), 10))
        .await
        .unwrap();
    assert_eq!(reply.via, Via::Api);
    assert!(env.state.llm_asks.list().as_array().unwrap().is_empty());
}

#[tokio::test]
async fn pi_out_of_quota_is_left_alone_and_the_next_call_goes_straight_to_the_api() {
    let env = env(true, true).await;
    let llm = env.state.llm();
    assert_eq!(
        llm.complete(ask(Job::Work, &say("usage_limit"), 10))
            .await
            .unwrap()
            .via,
        Via::Api
    );

    // on Pi this one would hang until its timeout
    let started = Instant::now();
    let reply = llm.complete(ask(Job::Work, &say("hang"), 3)).await.unwrap();
    assert_eq!(reply.via, Via::Api);
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "{:?}",
        started.elapsed()
    );
}

#[tokio::test]
async fn saving_the_settings_tries_pi_again() {
    let env = env(true, true).await;
    let llm = env.state.llm();
    llm.complete(ask(Job::Work, &say("usage_limit"), 10))
        .await
        .unwrap();
    env.state.llm_health.lock().unwrap().clear();
    let reply = llm
        .complete(ask(Job::Work, &say("report_task"), 10))
        .await
        .unwrap();
    assert_eq!(reply.via, Via::Pi);
}

fn look(text: &str) -> Vec<Value> {
    vec![json!({"role": "user", "content": [
        {"type": "text", "text": text},
        {"type": "image_url", "image_url": {"url": "data:image/jpeg;base64,AAAA"}},
    ]})]
}

#[tokio::test]
async fn looking_at_a_picture_goes_to_pi_first_when_it_takes_over() {
    let env = env(true, true).await;
    let reply = env
        .state
        .llm()
        .complete(ask(Job::Vision, &look("report_task"), 10))
        .await
        .unwrap();
    assert_eq!(reply.via, Via::Pi);
    assert_eq!(env.api_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn with_only_pi_looking_at_a_picture_goes_to_pi_with_the_picture() {
    let env = env(true, false).await;
    let reply = env
        .state
        .llm()
        .complete(ask(Job::Vision, &look("report_task"), 10))
        .await
        .unwrap();
    assert_eq!(reply.via, Via::Pi);
    let report: Value = serde_json::from_str(&reply.text).unwrap();
    assert_eq!(report["images"], json!([["image/jpeg", "AAAA"]]));
}

#[tokio::test]
async fn with_neither_way_the_owner_is_told_where_to_set_one_up() {
    let env = env(false, false).await;
    let error = env
        .state
        .llm()
        .complete(ask(Job::ReadScript, &say("hello"), 10))
        .await
        .unwrap_err();
    assert!(
        error.starts_with("照稿编排用不了：还没有设置大模型"),
        "{error}"
    );
    assert!(error.contains("/settings.html#h-keys"), "{error}");
}

#[tokio::test]
async fn the_routes_say_which_way_each_job_goes() {
    let env = env(true, true).await;
    let routes = env.state.llm().routes();
    for removed in ["design", "actions", "voice"] {
        assert!(routes.get(removed).is_none(), "no local creation route for {removed}");
    }
    let read_script = &routes["read_script"];
    assert_eq!(read_script["ready"], true, "{routes}");
    assert_eq!(read_script["via"], "pi");
    assert_eq!(read_script["way"], "Pi（OpenAI 订阅 · gpt-6.1-terra）");
    assert_eq!(read_script["backup"], "API（OpenAI · gpt-test）");
    assert_eq!(read_script["asks"], true);
    assert_eq!(
        read_script["vision"], true,
        "the subscription sees the character photo"
    );
    assert_eq!(routes["vision"]["via"], "pi");
    assert_eq!(routes["host_chat"]["asks"], false);
}

#[tokio::test]
async fn with_neither_way_every_route_says_what_to_set_up() {
    let env = env(false, false).await;
    let routes = env.state.llm().routes();
    assert_eq!(routes["host_chat"]["ready"], false);
    assert!(routes["host_chat"]["via"].is_null());
    let problem = routes["read_script"]["problem"].as_str().unwrap();
    assert!(
        problem.starts_with("照稿编排用不了：还没有设置大模型"),
        "{problem}"
    );
}

#[tokio::test]
async fn the_pages_read_the_routes() {
    let env = env(true, false).await;
    let app = build_app(env.state.clone());
    let routes = call(&app, "GET", "/api/llm/routes", None).await;
    assert_eq!(routes["data"]["routes"]["read_script"]["via"], "pi", "{routes}");
    assert!(
        routes["data"]["routes"]["read_script"]["backup"].is_null(),
        "{routes}"
    );
}

#[tokio::test]
async fn with_only_pi_the_console_is_ready_to_talk() {
    let env = env(true, false).await;
    let app = build_app(env.state.clone());
    let status = call(&app, "GET", "/api/console/status", None).await;
    assert_eq!(
        status["data"]["llm"]["ready"], true,
        "{}",
        status["data"]["llm"]
    );
    assert_eq!(status["data"]["llm_routes"]["host_chat"]["via"], "pi");
}

#[tokio::test]
async fn the_owner_answers_through_the_http_api() {
    let env = env(true, true).await;
    let llm = env.state.llm();
    let messages = say("provider_error");
    let running = tokio::spawn(async move { llm.complete(ask(Job::RoleArchive, &messages, 10)).await });
    let app = build_app(env.state.clone());

    let asks = call(&app, "GET", "/api/llm/asks", None).await;
    let asked = &asks["data"]["asks"][0];
    assert_eq!(asked["job"], "角色档案", "{asks}");
    let id = asked["id"].as_u64().unwrap();
    let answered = call(
        &app,
        "POST",
        &format!("/api/llm/asks/{id}"),
        Some(json!({"use_api": true})),
    )
    .await;
    assert_eq!(answered["code"], 0, "{answered}");

    assert_eq!(running.await.unwrap().unwrap().via, Via::Api);
    let again = call(
        &app,
        "POST",
        &format!("/api/llm/asks/{id}"),
        Some(json!({"use_api": true})),
    )
    .await;
    assert_ne!(again["code"], 0, "an answered question is gone: {again}");
}

#[tokio::test]
async fn the_hosts_talk_skips_pi_while_it_is_left_alone_and_the_api_works() {
    let env = env(true, true).await;
    let llm = env.state.llm();
    assert_eq!(llm.host_pi_paused(), None);
    llm.pi_failed("You have hit your ChatGPT usage limit (plus).");
    let reason = llm.host_pi_paused().unwrap();
    assert!(
        reason.contains("额度用完了") && reason.contains("API（OpenAI · gpt-test）"),
        "{reason}"
    );
}

#[tokio::test]
async fn with_no_api_the_hosts_talk_keeps_trying_pi() {
    let env = env(true, false).await;
    let llm = env.state.llm();
    llm.pi_failed("You have hit your ChatGPT usage limit (plus).");
    assert_eq!(llm.host_pi_paused(), None);
}

async fn call(app: &Router, method: &str, uri: &str, body: Option<Value>) -> Value {
    // the page waits for the job to start asking
    for _ in 0..100 {
        let request = axum::http::Request::builder()
            .method(method)
            .uri(uri)
            .header("content-type", "application/json")
            .body(axum::body::Body::from(
                body.as_ref().map_or(String::new(), Value::to_string),
            ))
            .unwrap();
        let response = app.clone().oneshot(request).await.unwrap();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let value: Value = serde_json::from_slice(&bytes).unwrap();
        if method != "GET" || !value["data"]["asks"].as_array().is_some_and(Vec::is_empty) {
            return value;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("nothing to answer at {uri}");
}

async fn wait_for_ask(state: &AppState) -> Value {
    for _ in 0..100 {
        if let Some(asked) = state.llm_asks.list().as_array().unwrap().first() {
            return asked.clone();
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("the owner was never asked");
}

/// Live comments answered with Pi taking over and no API key (it used to need the API).
#[tokio::test]
async fn a_live_comment_is_answered_by_a_tool_less_pi_task_without_an_api_key() {
    let env = env(true, false).await;
    let mut opt = digital_avatar_rust::session::SessionOpt::from_config(
        &env.state.config_snapshot(),
        "live-comment",
        None,
    );
    opt.obs_pair = Some("pair".into());
    let sid = env.state.sessions.create_session(opt).unwrap();
    let app = build_app(env.state.clone());
    let reply = call(
        &app,
        "POST",
        "/api/console/live-event",
        Some(json!({"sessionid": sid, "pair": "pair", "persona": "主播",
            "event": {"kind": "chat", "name": "小鱼", "text": "report_task"}})),
    )
    .await;
    assert_eq!(reply["code"], 0, "{reply}");
    let text = reply["data"]["text"].as_str().unwrap_or_default();
    assert!(text.contains("\"no_tools\": true"), "{reply}");
    assert!(text.contains("\"no_session\": true"), "{reply}");
    assert_eq!(env.api_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn a_search_on_pi_is_a_task_whose_only_tool_is_web_search() {
    let env = env(true, false).await;
    let reply = env
        .state
        .llm()
        .complete(ask(Job::Search, &say("report_task"), 10))
        .await
        .unwrap();
    assert_eq!(reply.via, Via::Pi);
    let report: Value = serde_json::from_str(&reply.text).unwrap();
    assert_eq!(report["no_tools"], false, "{report}");
    assert_eq!(report["no_session"], true, "{report}");
    let extensions = report["extensions"].as_array().unwrap();
    assert_eq!(extensions.len(), 1, "{report}");
    assert!(
        extensions[0].as_str().unwrap().ends_with("web-search.ts"),
        "{report}"
    );

    // the other task roles stay without tools
    let reply = env
        .state
        .llm()
        .complete(ask(Job::ReadScript, &say("report_task"), 10))
        .await
        .unwrap();
    let report: Value = serde_json::from_str(&reply.text).unwrap();
    assert_eq!(
        (report["no_tools"].clone(), report["extensions"].clone()),
        (json!(true), json!([]))
    );
}

#[tokio::test]
async fn with_pi_web_search_turned_off_a_search_does_not_go_to_pi() {
    let env = env(true, false).await;
    let mut settings: Value =
        serde_json::from_str(&fs::read_to_string(&env.state.paths.settings_file).unwrap()).unwrap();
    settings["pi"]["tools"] = json!({"web_search": false});
    env.state.settings.save(&settings).unwrap();
    let error = env
        .state
        .llm()
        .complete(ask(Job::Search, &say("report_task"), 10))
        .await
        .unwrap_err();
    assert!(error.starts_with("联网搜索用不了"), "{error}");
    assert!(
        error.contains("「网络搜索」权限没有打开"),
        "{error}"
    );
}
