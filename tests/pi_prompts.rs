use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode},
};
use digital_avatar_rust::{
    build_app,
    claw::workspace,
    config::{AppConfig, Paths},
    state::AppState,
};
use serde_json::{Value, json};
use std::{fs, path::Path};
use tempfile::TempDir;
use tower::ServiceExt;

fn app(root: &Path) -> Router {
    build_app(state(root))
}

fn state(root: &Path) -> std::sync::Arc<AppState> {
    let paths = Paths::from_repo_root_isolated(root.into());
    fs::create_dir_all(paths.moods_json.parent().unwrap()).unwrap();
    fs::write(
        &paths.moods_json,
        r#"{"moods":{"neutral":{"label":"自然","kind":"idle"}}}"#,
    )
    .unwrap();
    let avatar = paths.avatars_dir.join("moon");
    fs::create_dir_all(&avatar).unwrap();
    fs::write(avatar.join("ditto_source.pkl"), "").unwrap();
    fs::write(
        avatar.join("persona.json"),
        r#"{"name":"月","system_prompt":"初始人设"}"#,
    )
    .unwrap();
    AppState::new(AppConfig::default_for_tests(&paths), paths).unwrap()
}

async fn call(app: &Router, body: Value, origin: &str) -> Value {
    let req = Request::builder()
        .uri("/api/settings/pi/prompts")
        .method(if body.is_null() { "GET" } else { "POST" })
        .header("Host", "localhost")
        .header("Origin", origin)
        .header("Content-Type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let res = app.clone().oneshot(req).await.unwrap();
    if origin != "http://localhost" {
        assert_eq!(res.status(), StatusCode::FORBIDDEN);
        return Value::Null;
    }
    assert_eq!(res.status(), StatusCode::OK);
    serde_json::from_slice(&to_bytes(res.into_body(), 1 << 22).await.unwrap()).unwrap()
}

async fn local(app: &Router, body: Value) -> Value {
    call(app, body, "http://localhost").await
}

#[tokio::test]
async fn edits_survive_restart_and_reset_restores_original_workspace() {
    let tmp = TempDir::new().unwrap();
    let ws = tmp.path().join("data/pi/workspaces");
    workspace::ensure_host(&ws, "host-moon", "月", "", "已有人设").unwrap();
    let router = app(tmp.path());
    let before = local(&router, Value::Null).await;
    let groups = &before["data"]["groups"];
    assert!(
        groups["host-moon"]["values"]["SOUL.md"]
            .as_str()
            .unwrap()
            .contains("已有人设")
    );
    assert!(
        groups["owner-console"]["values"]["AGENTS.md"]
            .as_str()
            .unwrap()
            .contains("主人")
    );
    assert!(
        groups["live"]["values"]["reply"]
            .as_str()
            .unwrap()
            .contains("观众评论")
    );
    assert!(groups["tasks"]["values"]["search"].is_string());
    let save = local(
        &router,
        json!({"group":"host-moon","changes":{"SOUL.md":"新设定","AGENTS.md":""}}),
    )
    .await;
    assert_eq!(save["code"], 0, "{save}");
    let router = app(tmp.path());
    let after = local(&router, Value::Null).await;
    assert_eq!(
        after["data"]["groups"]["host-moon"]["values"]["SOUL.md"],
        "新设定"
    );
    let reset = local(
        &router,
        json!({"group":"host-moon","changes":{"SOUL.md":null}}),
    )
    .await;
    let values = &reset["data"]["groups"]["host-moon"]["values"];
    assert_eq!(values["SOUL.md"], groups["host-moon"]["values"]["SOUL.md"]);
    assert_eq!(values["AGENTS.md"], "");
}

#[tokio::test]
async fn invalid_or_external_edits_cannot_change_prompts() {
    let tmp = TempDir::new().unwrap();
    let router = app(tmp.path());
    for body in [
        Value::Null,
        json!({"group":"tasks","changes":{"search":"bad"}}),
    ] {
        call(&router, body, "https://evil.example").await;
    }
    for body in [
        json!({"group":"../agent","changes":{"SOUL.md":"bad"}}),
        json!({"group":"host-moon","changes":{"../auth.json":"bad"}}),
        json!({"group":"tasks","changes":{"search":false}}),
        json!({"group":"host-moon","changes":{"SOUL.md":"长".repeat(20000),"IDENTITY.md":"姓名"}}),
    ] {
        assert_ne!(local(&router, body).await["code"], 0);
    }
    assert!(!tmp.path().join("data/pi/prompts.json").exists());
}

#[tokio::test]
async fn next_pi_turn_uses_saved_prompts_and_preserves_task_isolation() {
    use digital_avatar_rust::claw::client::{HostPiOutcome, HostProfile};
    use std::time::Duration;
    let tmp = TempDir::new().unwrap();
    let state = state(tmp.path());
    state.settings.save(&json!({"host_mode":"pi","keys":{"deepseek":"test-key"},"pi":{"provider":"deepseek","model":"test"}})).unwrap();
    state
        .pi_auth
        .set_pi_bin(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake_pi.py"));
    let router = build_app(state.clone());
    let timeout = Duration::from_secs(10);
    let task = || {
        state
            .pi_harness
            .complete_task("read", "report_task", &[], timeout)
    };
    let original = task().await.unwrap();
    assert!(original.contains("只输出"));
    let save = local(
        &router,
        json!({"group":"tasks","changes":{"read":"编排测试"}}),
    )
    .await;
    assert_eq!(save["code"], 0, "{save}");
    let report: Value = serde_json::from_str(&task().await.unwrap()).unwrap();
    assert_eq!(report["system"], "编排测试");
    assert_eq!(report["no_tools"], true);
    let profile = HostProfile {
        name: "月",
        intro: "",
        system_prompt: "初始人设",
    };
    let turn = || {
        state
            .pi_harness
            .complete_host("host-moon", &profile, "report_task", timeout)
    };
    assert!(matches!(turn().await.unwrap(), HostPiOutcome::Reply(_)));
    for (group, changes) in [
        ("hosts", json!({"AGENTS.md":"通用守则"})),
        (
            "host-moon",
            json!({"SOUL.md":"星辰","IDENTITY.md":"月亮","USER.md":"访客"}),
        ),
    ] {
        let save = local(&router, json!({"group":group,"changes":changes})).await;
        assert_eq!(save["code"], 0, "{save}");
    }
    let HostPiOutcome::Reply(reply) = turn().await.unwrap() else {
        panic!("Pi did not answer")
    };
    assert_eq!(
        serde_json::from_str::<Value>(&reply.text).unwrap()["system"],
        "星辰\n\n月亮"
    );
    let rules = tmp.path().join("data/pi/host-moon/AGENTS.md");
    assert_eq!(fs::read_to_string(&rules).unwrap(), "通用守则\n\n访客");
    local(
        &router,
        json!({"group":"host-moon","changes":{"AGENTS.md":"","USER.md":""}}),
    )
    .await;
    turn().await.unwrap();
    assert_eq!(fs::read_to_string(&rules).unwrap(), "");
    state.pi_harness.stop_all().await;
}

#[tokio::test]
async fn empty_replacement_cannot_accidentally_enable_pis_coding_prompt() {
    let tmp = TempDir::new().unwrap();
    let router = app(tmp.path());
    for body in [
        json!({"group":"owner","changes":{"mode":"replace"}}),
        json!({"group":"host-moon","changes":{"SOUL.md":"","IDENTITY.md":""}}),
    ] {
        assert_ne!(local(&router, body).await["code"], 0);
    }
    for body in [
        json!({"group":"owner-console","changes":{"SOUL.md":"我的助理"}}),
        json!({"group":"owner","changes":{"mode":"replace"}}),
    ] {
        assert_eq!(local(&router, body).await["code"], 0);
    }
    assert_ne!(
        local(
            &router,
            json!({"group":"owner-console","changes":{"SOUL.md":null}})
        )
        .await["code"],
        0
    );
}
