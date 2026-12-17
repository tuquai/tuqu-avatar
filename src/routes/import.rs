//! Only the local operator may submit a cloud ticket. Public viewers never supply URLs,
//! filenames or input paths. The same serialized importer watches data/packages.
use std::convert::Infallible;
use std::net::SocketAddr;
use std::process::Stdio;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use axum::body::Body;
use axum::extract::{ConnectInfo, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::Response;
use axum::{Json, Router, routing::get, routing::post};
use bytes::Bytes;
use serde_json::{Value, json};
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

use crate::data::avatars::ready_avatars;
use crate::response::{json_error, json_error_status, json_ok};
use crate::state::AppState;

static LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
static STATUS: StdMutex<ImportStatus> = StdMutex::new(ImportStatus::new());

#[derive(Clone)]
struct ImportStatus {
    running: bool,
    stage: String,
    last_error: Option<String>,
    last_imported: Vec<String>,
}

impl ImportStatus {
    const fn new() -> Self {
        Self {
            running: false,
            stage: String::new(),
            last_error: None,
            last_imported: Vec::new(),
        }
    }
}

struct ActiveImportGuard;

impl ActiveImportGuard {
    fn start(stage: impl Into<String>) -> Self {
        let mut s = STATUS.lock().unwrap();
        s.running = true;
        s.stage = stage.into();
        s.last_error = None;
        Self
    }

    fn set_stage(&self, stage: impl Into<String>) {
        let mut s = STATUS.lock().unwrap();
        s.running = true;
        s.stage = stage.into();
    }

    fn finish(self, outcome: &Result<Value, String>) {
        let mut s = STATUS.lock().unwrap();
        s.running = false;
        s.stage.clear();
        match outcome {
            Ok(val) => {
                if let Some(arr) = val.as_array() {
                    let ids: Vec<String> = arr
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect();
                    if !ids.is_empty() {
                        s.last_imported = ids;
                        s.last_error = None;
                    }
                }
            }
            Err(err) => {
                s.last_error = Some(err.clone());
            }
        }
        std::mem::forget(self);
    }
}

impl Drop for ActiveImportGuard {
    fn drop(&mut self) {
        if let Ok(mut s) = STATUS.lock() {
            s.running = false;
            s.stage.clear();
        }
    }
}

pub fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/api/avatar/import", post(import))
        .route("/api/avatar/import/status", get(import_status))
}

fn local_host(peer: SocketAddr, headers: &HeaderMap) -> bool {
    let Some(host) = headers
        .get(header::HOST)
        .and_then(|value| value.to_str().ok())
    else {
        return false;
    };
    peer.ip().is_loopback() && matches!(host.split(':').next(), Some("localhost" | "127.0.0.1"))
}

fn local_origin(peer: SocketAddr, headers: &HeaderMap) -> bool {
    let Some(host) = headers
        .get(header::HOST)
        .and_then(|value| value.to_str().ok())
    else {
        return false;
    };
    let Some(origin) = headers
        .get(header::ORIGIN)
        .and_then(|value| value.to_str().ok())
    else {
        return false;
    };
    local_host(peer, headers)
        && (origin == format!("http://{host}") || origin == format!("https://{host}"))
}

async fn import_status(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> Response {
    if !local_host(peer, &headers) {
        return json_error_status(
            StatusCode::FORBIDDEN,
            "请在主播电脑上通过 127.0.0.1 打开导入页",
        );
    }
    let snapshot = STATUS.lock().unwrap().clone();
    let ready = ready_avatars(&state.paths.avatars_dir);
    json_ok(json!({
        "running": snapshot.running,
        "stage": snapshot.stage,
        "last_error": snapshot.last_error,
        "last_imported": snapshot.last_imported,
        "ready": ready,
    }))
}

async fn import(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !local_origin(peer, &headers) {
        return json_error_status(
            StatusCode::FORBIDDEN,
            "请在主播电脑上通过 127.0.0.1 打开导入页",
        );
    }
    let ticket = match body.get("ticket") {
        None => None,
        Some(Value::String(code))
            if code.len() == 64 && code.bytes().all(|b| b.is_ascii_hexdigit()) =>
        {
            Some(code.clone())
        }
        _ => return json_error("无效凭证，请重新获取图趣导入链接"),
    };
    // Do not interrupt a registration/installation if the operator navigates away.
    let mut task = tokio::spawn(async move {
        let _guard = LOCK.lock().await;
        let active = ActiveImportGuard::start(if ticket.is_some() {
            "正在从图趣下载并校验主播素材…"
        } else {
            "正在扫描本地素材包…"
        });
        let outcome = if let Some(code) = ticket {
            tracing::info!("开始从图趣下载主播素材...");
            match run(&state, &["--fetch"], Some(&code)).await {
                Ok(val) => match val.as_str() {
                    Some(id) => {
                        active.set_stage(format!("正在解码视频并注册主播口型与音色（{id}）…"));
                        build(&state, id).await.map(|()| json!([id]))
                    }
                    None => Err("图趣未返回形象编号".to_string()),
                },
                Err(e) => Err(e),
            }
        } else {
            scan(&state, true, Some(&active)).await
        };
        if let Err(ref msg) = outcome {
            tracing::warn!(error = %msg, "主播导入失败");
        }
        active.finish(&outcome);
        outcome
    });

    // Stream periodic leading JSON whitespace every 5 s so Windows/WSL2 localhost relays and
    // browsers never close the HTTP connection during multi-minute video decoding & registration.
    let stream = async_stream::stream! {
        let result = loop {
            tokio::select! {
                res = &mut task => break res,
                _ = tokio::time::sleep(Duration::from_secs(5)) => {
                    yield Ok::<Bytes, Infallible>(Bytes::from_static(b" "));
                }
            }
        };
        let payload = match result {
            Ok(Ok(ids)) => json!({ "code": 0, "msg": "ok", "data": ids }),
            Ok(Err(msg)) => json!({ "code": -1, "msg": msg }),
            Err(err) => json!({ "code": -1, "msg": err.to_string() }),
        };
        let bytes = serde_json::to_vec(&payload)
            .unwrap_or_else(|_| br#"{"code":-1,"msg":"serialize error"}"#.to_vec());
        yield Ok::<Bytes, Infallible>(Bytes::from(bytes));
    };

    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/json; charset=utf-8")
        .header(header::CACHE_CONTROL, "no-store")
        .body(Body::from_stream(stream))
        .unwrap()
}

async fn run(state: &AppState, args: &[&str], ticket: Option<&str>) -> Result<Value, String> {
    let mut child = Command::new("python3")
        .arg(state.paths.tools_dir.join("import_avatar.py"))
        .arg("--root")
        .arg(&state.paths.repo_root)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| e.to_string())?;
    if let Some(code) = ticket {
        child
            .stdin
            .take()
            .ok_or("无法传递凭证")?
            .write_all(code.as_bytes())
            .await
            .map_err(|e| e.to_string())?;
    }
    let out = child.wait_with_output().await.map_err(|e| e.to_string())?;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
    }
    serde_json::from_slice(&out.stdout).map_err(|e| e.to_string())
}

async fn build(state: &AppState, id: &str) -> Result<(), String> {
    if !crate::data::avatars::valid_id(id) {
        return Err("无效目录名".into());
    }
    tracing::info!(id, "开始构建并注册主播口型素材...");
    let sessions = state.sessions.clone();
    let name = id.to_owned();
    tokio::task::spawn_blocking(move || sessions.pin_active_avatar(&name))
        .await
        .map_err(|e| e.to_string())??;
    run(state, &["--build", id], None).await?;
    state.sessions.reload_avatar(id);
    tracing::info!(id, "主播素材已更新，重新连接后生效");
    Ok(())
}

async fn scan(
    state: &AppState,
    retry: bool,
    active: Option<&ActiveImportGuard>,
) -> Result<Value, String> {
    let option = if retry { "--changed" } else { "--watch" };
    let ids = run(state, &[option], None).await?;
    let mut failed = vec![];
    for id in ids
        .as_array()
        .ok_or("索引格式错误")?
        .iter()
        .filter_map(Value::as_str)
    {
        if let Some(g) = active {
            g.set_stage(format!("正在解码视频并注册主播口型与音色（{id}）…"));
        }
        if let Err(message) = build(state, id).await {
            failed.push(format!("{id}：{message}"));
        }
    }
    if failed.is_empty() {
        Ok(ids)
    } else {
        Err(failed.join("\n"))
    }
}

pub fn start_watcher(state: Arc<AppState>) {
    tokio::spawn(async move {
        // Retry once on startup so a package whose earlier registration was interrupted or timed
        // out finishes automatically when the runtime restarts.
        let mut first_boot = true;
        loop {
            if state.paths.repo_root.join("data/packages").is_dir()
                && let Ok(_guard) = LOCK.try_lock()
            {
                let retry = std::mem::take(&mut first_boot);
                let check_opt = if retry { "--changed" } else { "--watch" };
                if let Ok(ids) = run(&state, &[check_opt], None).await
                    && ids.as_array().is_some_and(|a| !a.is_empty())
                {
                    let active = ActiveImportGuard::start("正在自动构建本地待完成的主播素材包…");
                    let mut failed = vec![];
                    for id in ids.as_array().into_iter().flatten().filter_map(Value::as_str) {
                        active.set_stage(format!("正在解码视频并注册主播口型与音色（{id}）…"));
                        if let Err(message) = build(&state, id).await {
                            failed.push(format!("{id}：{message}"));
                        }
                    }
                    let outcome = if failed.is_empty() {
                        Ok(ids)
                    } else {
                        let msg = failed.join("\n");
                        tracing::warn!(message = %msg, "素材导入失败");
                        Err(msg)
                    };
                    active.finish(&outcome);
                }
            }
            tokio::time::sleep(Duration::from_secs(15)).await;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn import_only_accepts_the_same_origin_on_loopback() {
        let local = "127.0.0.1:3000".parse().unwrap();
        let mut headers = HeaderMap::new();
        headers.insert(header::HOST, "127.0.0.1:18230".parse().unwrap());
        headers.insert(header::ORIGIN, "http://127.0.0.1:18230".parse().unwrap());
        assert!(local_origin(local, &headers));
        assert!(!local_origin("192.0.2.1:3000".parse().unwrap(), &headers));
        headers.insert(header::ORIGIN, "https://other.example".parse().unwrap());
        assert!(!local_origin(local, &headers));
        headers.insert(header::HOST, "other.example".parse().unwrap());
        assert!(!local_origin(local, &headers));
    }
}
