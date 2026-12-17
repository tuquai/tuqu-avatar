//! Smoke verification for `claw::pi_client::PiRole` against real `pi` 1.7.0 (`--mode rpc`).
//!
//! Run with:
//!   PI_BIN=tools/pi/node_modules/.bin/pi \
//!     cargo run --example pi_rpc_smoke

use std::env;
use std::path::PathBuf;
use std::process::Command;
use std::time::{Duration, Instant};

use digital_avatar_rust::claw::pi_client::{PiRole, PiRoleConfig, SystemPromptMode};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let pi_bin = env::var("PI_BIN")
        .ok()
        .filter(|s| !s.is_empty())
        .or_else(|| env::args().nth(1))
        .unwrap_or_else(|| "pi".to_string());

    let node_ver_out = Command::new("node").arg("--version").output()?;
    let node_version = String::from_utf8_lossy(&node_ver_out.stdout)
        .trim()
        .to_string();

    let pi_ver_out = Command::new(&pi_bin).arg("--version").output()?;
    if !pi_ver_out.status.success() {
        return Err(format!(
            "failed to run `{pi_bin} --version`: {}",
            String::from_utf8_lossy(&pi_ver_out.stderr)
        )
        .into());
    }
    let pi_version = String::from_utf8_lossy(&pi_ver_out.stdout)
        .trim()
        .to_string();

    let role_dir = env::temp_dir().join(format!("pi-rpc-smoke-{}", std::process::id()));
    std::fs::create_dir_all(&role_dir)?;

    let mut cfg = PiRoleConfig::new("smoke-role", &role_dir);
    cfg.pi_bin = PathBuf::from(&pi_bin);
    cfg.no_session = true;
    cfg.system_prompt_mode = SystemPromptMode::None;
    cfg.no_context_files = true;
    cfg.no_extensions_discovery = true;
    cfg.no_skills = true;
    cfg.no_prompt_templates = true;
    cfg.no_themes = true;
    cfg.no_approve = true;
    cfg.offline = true;

    let spawn_args = cfg.build_args();
    let role = PiRole::new(cfg);

    let t_start = Instant::now();
    role.start().await?;
    let start_elapsed_ms = t_start.elapsed().as_secs_f64() * 1000.0;
    let pid = role.pid().unwrap_or(0);

    let t_rpc = Instant::now();
    let resp = role.get_state(Some(Duration::from_secs(20))).await?;
    let rpc_elapsed_ms = t_rpc.elapsed().as_secs_f64() * 1000.0;

    role.stop().await;
    let exited_cleanly = !role.alive() && role.poll().is_some();
    let _ = std::fs::remove_dir_all(&role_dir);

    println!("PI_BIN={pi_bin}");
    println!("node --version: {node_version}");
    println!("pi --version: {pi_version}");
    println!("spawn_cmd: {pi_bin} {}", spawn_args.join(" "));
    println!("rpc_request: {{\"id\":{:?},\"type\":\"get_state\"}}", resp.id.as_deref().unwrap_or("get_state"));
    println!("pid={pid}");
    println!("command={}", resp.command);
    println!("success={}", resp.success);
    println!("start_elapsed_ms={start_elapsed_ms:.2}");
    println!("get_state_elapsed_ms={rpc_elapsed_ms:.2}");
    println!("stopped_and_reaped={exited_cleanly}");
    println!("raw_response={}", serde_json::to_string(&resp.raw)?);

    if !resp.success || resp.command != "get_state" {
        return Err("get_state did not return success=true".into());
    }
    Ok(())
}
