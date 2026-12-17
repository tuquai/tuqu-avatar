//! Pi doing a job other than the host's talk: an AI design, a timeline, a script's directions
//! (docs/plan-llm-routing.md, stage 2), against the fake Pi.

use std::{path::Path, time::Duration};

use digital_avatar_rust::claw::{
    client::{PiHarness, prepare_task_role, task_agent},
    pi_client::{PiImage, PiRoleConfig, PiRolePool, PiRolePoolConfig},
};
use serde_json::{Value, json};

fn harness(dir: &Path) -> PiHarness {
    let root = dir.to_owned();
    let pool = PiRolePool::new(PiRolePoolConfig::default(), move |agent| {
        let mut config = PiRoleConfig::new(agent, root.join(agent));
        config.pi_bin = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake_pi.py");
        prepare_task_role(&mut config)?;
        Ok(config)
    });
    PiHarness::new(false, false, "openclaw/owner-console".into(), None, pool)
}

async fn task(harness: &PiHarness, prompt: &str, images: &[PiImage]) -> Result<String, String> {
    harness
        .complete_task("persona", prompt, images, Duration::from_secs(10))
        .await
}

async fn report(harness: &PiHarness, images: &[PiImage]) -> Value {
    let text = task(harness, "report_task", images).await.unwrap();
    serde_json::from_str(&text).unwrap()
}

#[test]
fn a_task_agent_is_named_apart_from_the_hosts() {
    assert_eq!(task_agent("persona"), "task-persona");
}

#[tokio::test]
async fn a_task_runs_without_tools_extensions_or_a_saved_session() {
    let dir = tempfile::tempdir().unwrap();
    let report = report(&harness(dir.path()), &[]).await;
    assert_eq!(report["no_tools"], true, "{report}");
    assert_eq!(report["no_session"], true, "{report}");
    assert_eq!(report["extensions"], json!([]), "{report}");
    assert!(
        report["system"].as_str().unwrap().contains("只输出"),
        "{report}"
    );
}

#[tokio::test]
async fn a_task_carries_its_pictures() {
    let dir = tempfile::tempdir().unwrap();
    let images = [PiImage {
        mime: "image/jpeg".into(),
        data: "AAAA".into(),
    }];
    let report = report(&harness(dir.path()), &images).await;
    assert_eq!(report["images"], json!([["image/jpeg", "AAAA"]]));
}

#[tokio::test]
async fn each_task_starts_without_the_one_before() {
    let dir = tempfile::tempdir().unwrap();
    let harness = harness(dir.path());
    assert_eq!(report(&harness, &[]).await["since_new_session"], 1);
    assert_eq!(report(&harness, &[]).await["since_new_session"], 1);
}

#[tokio::test]
async fn a_provider_error_comes_back_as_the_error() {
    let dir = tempfile::tempdir().unwrap();
    let error = task(&harness(dir.path()), "provider_error", &[])
        .await
        .unwrap_err();
    assert!(error.contains("ECONNREFUSED"), "{error}");
}

#[tokio::test]
async fn no_answer_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let error = task(&harness(dir.path()), "handled", &[])
        .await
        .unwrap_err();
    assert!(error.contains("empty answer"), "{error}");
}
