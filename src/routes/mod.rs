pub mod admin;
pub mod console;
pub mod integrations;
pub mod live;
pub mod roles;
pub mod session;
pub mod settings;
pub mod import;
mod live_chat;
mod local_guard;
mod gift_show;
mod host_lines;
mod host_voice;
mod rehearsal;
mod public_live;
pub mod vision;

use axum::{
    Router,
    extract::DefaultBodyLimit,
    http::{HeaderValue, Method, Request, header},
    middleware::{self, Next},
    response::Response,
    routing::{options, post},
};
use std::sync::Arc;
use tower_http::cors::{Any, CorsLayer};
use tower_http::services::ServeDir;

use crate::state::AppState;

const MAX_BODY_SIZE: usize = 100 * 1024 * 1024; // 100 MB

/// HTTP/2 (the HTTPS port) carries the host in the request URI, not a Host header. The checks in
/// local_guard read the Host header, so without this an HTTPS page of this server looked like
/// another site to them (refusing, among others, the owner passphrase of a link).
async fn host_from_authority(mut req: Request<axum::body::Body>, next: Next) -> Response {
    if !req.headers().contains_key(header::HOST)
        && let Some(value) = req.uri().authority().and_then(|a| header::HeaderValue::from_str(a.as_str()).ok())
    {
        req.headers_mut().insert(header::HOST, value);
    }
    next.run(req).await
}

async fn revalidate_static_files(req: Request<axum::body::Body>, next: Next) -> Response {
    let mut res = next.run(req).await;
    if !res.headers().contains_key(header::CACHE_CONTROL) {
        if let Some(ct) = res.headers().get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()) {
            let is_api_json = ct.starts_with("application/json");
            if !is_api_json && res.status().is_success() {
                res.headers_mut()
                    .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
            }
        }
    }
    res
}

async fn studio() -> axum::response::Redirect {
    axum::response::Redirect::temporary("https://tuqu.ai/avatar/studio")
}

pub fn build_router(state: Arc<AppState>) -> Router {
    let web_service = ServeDir::new(&state.paths.web_dir);

    let cors = CorsLayer::new()
        .allow_origin(Any)
        .allow_methods([
            Method::GET,
            Method::POST,
            Method::PATCH,
            Method::DELETE,
            Method::PUT,
            Method::OPTIONS,
            Method::HEAD,
        ])
        .allow_headers(Any)
        .expose_headers(Any);

    // Main routes with CORS (matching aiohttp_cors on all routes except /whep)
    let main_routes = Router::new()
        .route("/studio", axum::routing::get(studio))
        .route("/studio/", axum::routing::get(studio))
        .merge(import::routes())
        .merge(admin::routes())
        .merge(session::routes())
        .merge(settings::routes())
        .merge(console::routes())
        .merge(host_voice::routes())
        .merge(host_lines::routes())
        .merge(roles::routes())
        .merge(live::routes())
        .merge(vision::routes())
        .merge(integrations::routes())
        .fallback_service(web_service)
        .layer(middleware::from_fn(revalidate_static_files))
        .layer(cors);

    // /whep handles OPTIONS itself without global CORS layer conflict
    let whep_routes = Router::new()
        .route("/whep", post(session::whep_post))
        .route("/whep", options(session::whep_options));

    Router::new()
        .merge(whep_routes)
        .merge(main_routes)
        .layer(DefaultBodyLimit::max(MAX_BODY_SIZE))
        .layer(middleware::from_fn(host_from_authority))
        .with_state(state)
}
