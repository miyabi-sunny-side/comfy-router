mod logging;
mod port;

use comfy_router::{config, router::RouterState};
use std::{
    error::Error,
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::Arc,
};
use tokio::net::TcpListener;
use tracing::info;

const DEFAULT_CONFIG: &str = "/etc/comfy-router/router.yaml";

fn load_config(path: &Path) -> Result<config::Config, String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    config::parse(&text).map_err(|e| format!("{}: {e}", path.display()))
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("--version" | "-V") => {
            println!("{} {}", env!("CARGO_PKG_NAME"), env!("CARGO_PKG_VERSION"));
            return Ok(());
        }
        Some("--check") => {
            let path = args
                .get(1)
                .map(PathBuf::from)
                .or_else(|| std::env::var("ROUTER_CONFIG").ok().map(PathBuf::from))
                .unwrap_or_else(|| PathBuf::from(DEFAULT_CONFIG));
            match load_config(&path) {
                Ok(cfg) => {
                    println!(
                        "{}: {} backend(s), {} route(s), ok",
                        path.display(),
                        cfg.backends.len(),
                        cfg.routes.len()
                    );
                    return Ok(());
                }
                Err(e) => {
                    eprintln!("{e}");
                    std::process::exit(1);
                }
            }
        }
        _ => {}
    }

    let config_path = args
        .first()
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var("ROUTER_CONFIG")
                .ok()
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
        })
        .unwrap_or_else(|| PathBuf::from(DEFAULT_CONFIG));
    let cfg = load_config(&config_path).map_err(|e| {
        eprintln!("{e}");
        e
    })?;

    logging::init();
    let bind_addr = SocketAddr::from(([0, 0, 0, 0], port::from_env()?));
    let state = Arc::new(RouterState::new(cfg));
    let listener = TcpListener::bind(bind_addr).await?;
    info!(%bind_addr, config = %config_path.display(), "comfy-router listening");

    axum::serve(listener, comfy_router::app(state))
        .with_graceful_shutdown(shutdown_signal())
        .await?;

    info!("comfy-router stopped");
    Ok(())
}

async fn shutdown_signal() {
    let ctrl_c = async {
        tokio::signal::ctrl_c()
            .await
            .expect("failed to install Ctrl-C handler");
    };

    #[cfg(unix)]
    let terminate = async {
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("failed to install SIGTERM handler")
            .recv()
            .await;
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        () = ctrl_c => {},
        () = terminate => {},
    }

    info!("shutdown signal received");
}
