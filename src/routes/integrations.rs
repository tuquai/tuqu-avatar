use axum::{
    Json, Router,
    body::Bytes,
    extract::{Path, State},
    response::Response,
    routing::{get, patch, post},
};
use serde_json::{Value, json};
use std::sync::Arc;

use crate::data::integrations::normalize_kind;
use crate::response::{json_error, json_ok};
use crate::services::integrations_exec::{invoke_mcp, invoke_skill, probe_mcp, skill_test_view};
use crate::state::AppState;

pub fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/api/integrations", get(get_integrations))
        .route("/api/integrations/{kind}", post(add_integration))
        .route(
            "/api/integrations/{kind}/{name}",
            patch(update_integration).delete(delete_integration),
        )
        .route("/api/integrations/{kind}/{name}/test", post(test_integration))
        .route(
            "/api/integrations/{kind}/{name}/invoke",
            post(invoke_integration),
        )
}

async fn get_integrations(State(state): State<Arc<AppState>>) -> Response {
    json_ok(state.integrations.view())
}

async fn add_integration(
    State(state): State<Arc<AppState>>,
    Path(kind_raw): Path<String>,
    Json(body): Json<Value>,
) -> Response {
    let kind = match normalize_kind(&kind_raw) {
        Ok(k) => k,
        Err(e) => return json_error(e),
    };
    if !body.is_object() {
        return json_error("要提交一个 JSON 对象");
    }
    match state.integrations.add(kind, &body) {
        Ok(_) => json_ok(state.integrations.view()),
        Err(e) => json_error(e),
    }
}

async fn update_integration(
    State(state): State<Arc<AppState>>,
    Path((kind_raw, name)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> Response {
    let kind = match normalize_kind(&kind_raw) {
        Ok(k) => k,
        Err(e) => return json_error(e),
    };
    if !body.is_object() {
        return json_error("要提交一个 JSON 对象");
    }
    match state.integrations.update(kind, &name, &body) {
        Ok(_) => json_ok(state.integrations.view()),
        Err(e) => json_error(e),
    }
}

async fn delete_integration(
    State(state): State<Arc<AppState>>,
    Path((kind_raw, name)): Path<(String, String)>,
) -> Response {
    let kind = match normalize_kind(&kind_raw) {
        Ok(k) => k,
        Err(e) => return json_error(e),
    };
    match state.integrations.remove(kind, &name) {
        Ok(()) => json_ok(state.integrations.view()),
        Err(e) => json_error(e),
    }
}

async fn test_integration(
    State(state): State<Arc<AppState>>,
    Path((kind_raw, name)): Path<(String, String)>,
    body: Bytes,
) -> Response {
    let kind = match normalize_kind(&kind_raw) {
        Ok(k) => k,
        Err(e) => return json_error(e),
    };
    let entry = match state.integrations.enabled(kind, &name) {
        Ok(e) => e,
        Err(e) => return json_error(e),
    };
    if kind == "skill" {
        return json_ok(skill_test_view(&entry));
    }
    let parsed: Value = serde_json::from_slice(&body).unwrap_or_else(|_| json!({}));
    let timeout = parsed.get("timeout").and_then(|v| v.as_f64());
    match probe_mcp(&entry, &state.paths.code_root, timeout).await {
        Ok(mut res) => {
            if let Some(obj) = res.as_object_mut() {
                obj.insert("kind".into(), json!("mcp"));
                obj.insert("name".into(), json!(name));
            }
            json_ok(res)
        }
        Err(e) => json_error(e),
    }
}

async fn invoke_integration(
    State(state): State<Arc<AppState>>,
    Path((kind_raw, name)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> Response {
    let kind = match normalize_kind(&kind_raw) {
        Ok(k) => k,
        Err(e) => return json_error(e),
    };
    if !body.is_object() {
        return json_error("要提交一个 JSON 对象");
    }
    let arguments = body.get("arguments").cloned().unwrap_or_else(|| json!({}));
    if !arguments.is_object() {
        return json_error("arguments 要是 JSON 对象");
    }
    let timeout = body.get("timeout").and_then(|v| v.as_f64());
    let entry = match state.integrations.enabled(kind, &name) {
        Ok(e) => e,
        Err(e) => return json_error(e),
    };

    let res = if kind == "mcp" {
        let tool = body.get("tool").and_then(|v| v.as_str()).unwrap_or("");
        invoke_mcp(&entry, &state.paths.code_root, tool, &arguments, timeout).await
    } else {
        invoke_skill(&entry, &state.paths.code_root, &arguments, timeout).await
    };

    match res {
        Ok(result) => json_ok(json!({
            "kind": kind,
            "name": name,
            "result": result,
        })),
        Err(e) => json_error(e),
    }
}
