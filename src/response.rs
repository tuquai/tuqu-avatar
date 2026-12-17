use axum::{
    Json,
    body::Body,
    http::{HeaderMap, HeaderName, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use serde::Serialize;
use serde_json::{Value, json};
use std::path::Path;

pub fn json_ok<T: Serialize>(data: T) -> Response {
    let body = json!({
        "code": 0,
        "msg": "ok",
        "data": data,
    });
    (StatusCode::OK, Json(body)).into_response()
}

pub fn json_ok_empty() -> Response {
    let body = json!({
        "code": 0,
        "msg": "ok",
    });
    (StatusCode::OK, Json(body)).into_response()
}

pub fn json_error(msg: impl Into<String>) -> Response {
    json_error_code(msg, -1)
}

pub fn json_error_code(msg: impl Into<String>, code: i32) -> Response {
    let body = json!({
        "code": code,
        "msg": msg.into(),
    });
    (StatusCode::OK, Json(body)).into_response()
}

pub fn json_error_status(status: StatusCode, msg: impl Into<String>) -> Response {
    let body = json!({
        "code": -1,
        "msg": msg.into(),
    });
    (status, Json(body)).into_response()
}

pub async fn serve_file(path: &Path, extra_headers: Vec<(HeaderName, HeaderValue)>) -> Response {
    let data = match tokio::fs::read(path).await {
        Ok(d) => d,
        Err(_) => return StatusCode::NOT_FOUND.into_response(),
    };
    let mime = mime_guess::from_path(path).first_or_octet_stream();
    let mut headers = HeaderMap::new();
    if let Ok(v) = HeaderValue::from_str(mime.as_ref()) {
        headers.insert(header::CONTENT_TYPE, v);
    }
    for (k, v) in extra_headers {
        headers.insert(k, v);
    }
    if !headers.contains_key(header::CACHE_CONTROL) {
        headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    }
    (StatusCode::OK, headers, Body::from(data)).into_response()
}

pub fn value_is_truthy(v: Option<&Value>) -> bool {
    match v {
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_i64().unwrap_or(0) != 0,
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
        _ => false,
    }
}
