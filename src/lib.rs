pub mod claw;
pub mod config;
pub mod data;
pub mod response;
pub mod routes;
pub mod services;
pub mod session;
pub mod state;

use axum::Router;
use std::sync::Arc;

use crate::state::AppState;

pub fn build_app(state: Arc<AppState>) -> Router {
    routes::build_router(state)
}
