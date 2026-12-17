use axum::{
    Router,
    body::Body,
    extract::State,
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use serde_json::json;
use std::env;
use std::path::PathBuf;
use std::sync::Arc;

use crate::response::json_ok;
use crate::state::AppState;

pub fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/", get(index))
        .route("/api/admin/config", get(admin_config))
        .route("/api/admin/sessions", get(admin_sessions))
        .route("/tls/cert.crt", get(tls_cert))
}

async fn index() -> impl IntoResponse {
    (StatusCode::FOUND, [(header::LOCATION, "/console.html")])
}

async fn admin_config(State(state): State<Arc<AppState>>) -> Response {
    let cfg = state.config_snapshot();
    json_ok(json!({ "config": cfg }))
}

async fn admin_sessions(State(state): State<Arc<AppState>>) -> Response {
    let sessions = state.sessions.list_summaries();
    json_ok(json!({ "sessions": sessions }))
}

async fn tls_cert(State(state): State<Arc<AppState>>) -> Response {
    let cfg = state.config_snapshot();
    let path_str = if !cfg.tls_cert.is_empty() {
        cfg.tls_cert
    } else {
        env::var("TLS_CERT").unwrap_or_default()
    };
    if path_str.is_empty() {
        return (
            StatusCode::NOT_FOUND,
            "https is not on (HTTPS_PORT in config.env)",
        )
            .into_response();
    }
    let path = PathBuf::from(&path_str);
    if !path.is_file() {
        return (
            StatusCode::NOT_FOUND,
            "https is not on (HTTPS_PORT in config.env)",
        )
            .into_response();
    }
    match tokio::fs::read(&path).await {
        Ok(bytes) => {
            let mut headers = HeaderMap::new();
            headers.insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/x-x509-ca-cert"),
            );
            headers.insert(
                header::CONTENT_DISPOSITION,
                HeaderValue::from_static("attachment; filename=\"digital-talking.crt\""),
            );
            (StatusCode::OK, headers, Body::from(bytes)).into_response()
        }
        Err(_) => (
            StatusCode::NOT_FOUND,
            "https is not on (HTTPS_PORT in config.env)",
        )
            .into_response(),
    }
}
