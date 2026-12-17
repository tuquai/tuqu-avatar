use axum::{
    Json, Router,
    extract::{Path, State},
    response::Response,
    routing::{get, post},
};
use serde_json::{Value, json};
use std::sync::Arc;

use crate::data::avatars::{list_roles, load_role, read_role_archive};
use crate::response::{json_error, json_ok};
use crate::services::roles;
use crate::state::AppState;

pub fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/api/roles", get(roles_list))
        .route("/api/roles/job", get(roles_job))
        .route("/api/roles/{id}", get(role_detail))
        .route("/api/roles/make", post(role_make))
        .route("/api/roles/revise", post(role_revise))
}

async fn roles_list(State(state): State<Arc<AppState>>) -> Response {
    let roles: Vec<Value> = list_roles(&state.paths.avatars_dir)
        .into_iter()
        .map(|r| r.roles_list_summary())
        .collect();
    json_ok(json!({ "roles": roles }))
}

async fn roles_job(State(state): State<Arc<AppState>>) -> Response {
    let job = state.role_job.lock().unwrap().clone();
    json_ok(json!({ "job": job }))
}

async fn role_detail(State(state): State<Arc<AppState>>, Path(id): Path<String>) -> Response {
    let Some(role) = load_role(&state.paths.avatars_dir, &id) else {
        return json_error(format!("没有这个角色：{id}"));
    };
    let Some(archive) = read_role_archive(&state.paths.avatars_dir, &id) else {
        return json_error(format!("没有这个角色：{id}"));
    };
    json_ok(json!({
        "archive": archive,
        "system_prompt": role.system_prompt,
    }))
}

async fn role_make(State(state): State<Arc<AppState>>, Json(body): Json<Value>) -> Response {
    match roles::start_make(state, &body) {
        Ok(id) => json_ok(json!({ "id": id })),
        Err(e) => json_error(e),
    }
}

async fn role_revise(State(state): State<Arc<AppState>>, Json(body): Json<Value>) -> Response {
    match roles::start_revise(state, &body) {
        Ok(id) => json_ok(json!({ "id": id })),
        Err(e) => json_error(e),
    }
}
