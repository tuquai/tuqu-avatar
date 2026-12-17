//! Model calls against the real Pi and API, on a copy of the data (docs/plan-llm-routing.md, stage 5).
//! Ignored: they cost money and need a login. Run by hand:
//!   LLM_LIVE_REPO=<a copy of the repo's data> LLM_LIVE_PICTURE=<a jpeg> \
//!     cargo test --release --test llm_live -- --ignored --nocapture --test-threads 1
//! Each prints the way it went, the time it took and the answer.

use std::{env, fs, path::PathBuf, sync::Arc, time::Instant};

use digital_avatar_rust::{
    config::{AppConfig, Paths},
    services::{
        action_tags::{ActionTags, MoodTags},
        llm,
        llm_route::Job,
        read_script,
    },
    state::AppState,
};

fn state() -> Arc<AppState> {
    let repo = PathBuf::from(env::var("LLM_LIVE_REPO").expect("LLM_LIVE_REPO: a copy of the data"));
    let paths = Paths::from_repo_root(repo);
    AppState::new(AppConfig::default_for_tests(&paths), paths).unwrap()
}

fn way(state: &AppState, job: Job) -> String {
    let route = state.llm().route(job);
    format!("{}（备用：{}）", route["way"], route["backup"])
}

#[tokio::test]
#[ignore]
async fn live_read_script() {
    let state = state();
    let moods = MoodTags::new(vec![
        ("neutral".into(), "平静".into()),
        ("happy".into(), "开心".into()),
    ]);
    let actions = ActionTags::new(&["wave".into(), "heart".into()], &state.moods.snapshot());
    let script = "大家好，欢迎来到直播间。今天想和你们聊聊最近读完的一本书，读到最后我真的很感动。喜欢的话记得点个关注。";
    let started = Instant::now();
    let directed = read_script::direct(&state.llm(), script, &moods, &actions).await;
    println!(
        "照稿编排 {} {:.1}s\n{directed:?}",
        way(&state, Job::ReadScript),
        started.elapsed().as_secs_f64()
    );
    assert!(directed.is_ok());
}

#[tokio::test]
#[ignore]
async fn live_vision() {
    let state = state();
    let jpeg = fs::read(env::var("LLM_LIVE_PICTURE").expect("LLM_LIVE_PICTURE: a jpeg")).unwrap();
    let started = Instant::now();
    let seen = llm::vision_look(&state.llm(), &jpeg, None, 120).await;
    println!(
        "看画面 {} {:.1}s\n{seen:?}",
        way(&state, Job::Vision),
        started.elapsed().as_secs_f64()
    );
    assert!(seen.is_ok());
}

/// Looking at a picture on Pi with its process already running, as it is in a live server.
#[tokio::test]
#[ignore]
async fn live_vision_on_pi_warm() {
    use base64::Engine;
    use digital_avatar_rust::claw::pi_client::PiImage;
    let state = state();
    let jpeg = fs::read(env::var("LLM_LIVE_PICTURE").expect("LLM_LIVE_PICTURE: a jpeg")).unwrap();
    let images = [PiImage {
        mime: "image/jpeg".into(),
        data: base64::engine::general_purpose::STANDARD.encode(&jpeg),
    }];
    for round in 1..=3 {
        let started = Instant::now();
        let seen = state
            .pi_harness
            .complete_task(
                "vision",
                llm::VISION_LOOK_PROMPT,
                &images,
                std::time::Duration::from_secs(120),
            )
            .await;
        println!(
            "Pi 看画面 第 {round} 次 {:.1}s {seen:?}",
            started.elapsed().as_secs_f64()
        );
        assert!(seen.is_ok());
    }
}
