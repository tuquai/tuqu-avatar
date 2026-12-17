use clap::Parser;
use std::net::SocketAddr;
use std::path::PathBuf;
use tracing::{info, warn};

use digital_avatar_rust::build_app;
use digital_avatar_rust::config::{AppConfig, CliArgs, Paths, detect_repo_root};
use digital_avatar_rust::state::AppState;

#[tokio::main]
async fn main() {
    let _ = dotenvy::dotenv();

    let log_level = std::env::var("LIVE_LOG_LEVEL").unwrap_or_else(|_| "info".to_string());
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new(log_level.to_lowercase()));
    tracing_subscriber::fmt().with_env_filter(filter).init();

    let _ = rustls::crypto::ring::default_provider().install_default();

    let cli = CliArgs::parse();
    let repo_root = detect_repo_root(cli.repo_dir.clone());
    let paths = Paths::from_repo_root(repo_root.clone());

    let config = match AppConfig::from_cli_and_paths(&cli, &paths) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("Failed to load configuration: {e}");
            std::process::exit(1);
        }
    };

    if config.avatar_id.is_none() {
        warn!(
            "no avatar is ready (data/avatars/<id>/ditto_source.pkl): starting without a default avatar"
        );
    }

    let host = config.host.clone();
    let http_port = config.listenport;
    let https_port = config.https_port;
    let tls_cert = config.tls_cert.clone();
    let tls_key = config.tls_key.clone();

    let state = match AppState::new(config, paths) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("Failed to initialize app state: {e}");
            std::process::exit(1);
        }
    };

    state.photo_desk.start_effect_refresh();
    digital_avatar_rust::routes::import::start_watcher(state.clone());
    let app = build_app(state);
    let http_addr: SocketAddr = format!("{host}:{http_port}")
        .parse()
        .expect("invalid host:listenport");

    if cfg!(debug_assertions) {
        // Unoptimized frame handling delivers about 6 of the 25 frames a second: avatars move in slow motion.
        tracing::warn!(
            "this is a debug build: live video runs at about a quarter speed. Use cargo build --release and target/release/tuqu-avatar"
        );
    }
    info!(
        "repo_root={} start http server; http://{}:{}/console.html",
        repo_root.display(),
        host,
        http_port
    );

    if https_port > 0 {
        let cert_path = PathBuf::from(&tls_cert);
        let key_path = PathBuf::from(&tls_key);
        let tls_cfg = axum_server::tls_rustls::RustlsConfig::from_pem_file(&cert_path, &key_path)
            .await
            .unwrap_or_else(|e| {
                eprintln!(
                    "Failed to load TLS cert/key ({}, {}): {e}",
                    cert_path.display(),
                    key_path.display()
                );
                std::process::exit(1);
            });
        let https_addr: SocketAddr = format!("{host}:{https_port}")
            .parse()
            .expect("invalid host:https_port");
        info!("start https server on https://{}:{}", host, https_port);

        let app_tls = app.clone();
        let tls_handle = tokio::spawn(async move {
            axum_server::bind_rustls(https_addr, tls_cfg)
                .serve(app_tls.into_make_service_with_connect_info::<SocketAddr>())
                .await
                .expect("https server failed");
        });

        let http_handle = tokio::spawn(async move {
            let listener = tokio::net::TcpListener::bind(http_addr)
                .await
                .expect("failed to bind http port");
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .expect("http server failed");
        });

        let _ = tokio::try_join!(http_handle, tls_handle);
    } else {
        let listener = tokio::net::TcpListener::bind(http_addr)
            .await
            .expect("failed to bind http port");
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .expect("http server failed");
    }
}
