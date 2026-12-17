//! JSON-lines bridge to the production Rust owner entry point for the A/B runner.

use axum::http::{HeaderMap, HeaderValue};
use digital_avatar_rust::{claw::client::PiHarness, data::settings::SettingsStore, services::llm};
use serde_json::json;
use std::{
    env,
    io::{self, BufRead, Write},
    path::PathBuf,
    time::Duration,
};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let root = PathBuf::from(
        env::args_os()
            .nth(1)
            .ok_or("missing benchmark state directory")?,
    );
    let timeout = Duration::from_secs(env::args().nth(2).ok_or("missing timeout")?.parse()?);
    let harness = PiHarness::from_env(&root);
    let mut headers = HeaderMap::new();
    headers.insert(
        "x-pi-owner-token",
        HeaderValue::from_str(&env::var("PI_OWNER_TOKEN")?)?,
    );
    let model = harness
        .authorized_model(&headers)
        .ok_or("Pi owner route did not authorize the benchmark")?;
    let settings = SettingsStore::new(root.join("unused-settings.json"));
    let stdout = io::stdout();
    for line in io::stdin().lock().lines() {
        let prompt: String = serde_json::from_str(&line?)?;
        let result = tokio::time::timeout(
            timeout,
            llm::owner_chat(
                &settings,
                &harness,
                model,
                &prompt,
                &[],
                None,
                timeout,
                None,
            ),
        )
        .await;
        let outcome = match result {
            Ok(Ok(reply)) => json!({"answer": reply.text, "error": null}),
            Ok(Err(error)) if error.to_lowercase().contains("timeout") => {
                json!({"answer": "", "error": "timeout"})
            }
            Ok(Err(_)) => json!({"answer": "", "error": "pi_owner_error"}),
            Err(_) => json!({"answer": "", "error": "timeout"}),
        };
        let mut output = stdout.lock();
        writeln!(output, "{outcome}")?;
        output.flush()?;
    }
    Ok(())
}
