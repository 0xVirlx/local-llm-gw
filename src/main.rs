mod admin;
mod config;
mod discovery;
mod loki;
mod metrics;
mod proxy;
mod ui;

use clap::Parser;
use config::Config;
use discovery::{CatalogSnapshot, refresh_catalog};
use loki::LokiShipper;
use metrics::Metrics;
use proxy::{AppState, build_router, reload_config_safe};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::RwLock;
use tracing::{error, info};

#[derive(Parser, Debug)]
#[command(
    name = "local-llm-gw",
    version,
    about = "Minimal local LLM gateway with live llama-swap autodiscovery"
)]
struct Cli {
    /// Path to TOML configuration file
    #[arg(short, long, default_value = "config.toml")]
    config: PathBuf,

    /// Validate configuration and exit
    #[arg(long)]
    check: bool,
}

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "local_llm_gw=info".into()),
        )
        .init();

    let cli = Cli::parse();

    let cfg = match Config::load_from_path(&cli.config) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("config error: {e}");
            std::process::exit(1);
        }
    };

    if cli.check {
        println!(
            "config OK: {} backend(s) ({}), listen={}",
            cfg.backends.len(),
            cfg.backends
                .iter()
                .map(|b| b.name.as_str())
                .collect::<Vec<_>>()
                .join(", "),
            cfg.listen
        );
        return;
    }

    let listen_addr = cfg.listen.clone();
    let client = reqwest::Client::builder()
        .pool_idle_timeout(Duration::from_secs(90))
        .tcp_keepalive(Duration::from_secs(30))
        .build()
        .expect("failed to build HTTP client");

    let initial_catalog = refresh_catalog(&client, &cfg, &CatalogSnapshot::default()).await;
    let loki_shipper = LokiShipper::new(client.clone(), cfg.loki.clone());

    let state = Arc::new(AppState {
        config_path: cli.config.clone(),
        config: RwLock::new(cfg),
        config_write_lock: tokio::sync::Mutex::new(()),
        catalog: RwLock::new(initial_catalog),
        client,
        metrics: Metrics::default(),
        loki: RwLock::new(loki_shipper),
        started_at: Instant::now(),
    });

    // Periodic background discovery loop
    let bg_state = state.clone();
    tokio::spawn(async move {
        loop {
            let interval_secs = bg_state.config.read().await.discovery_interval_secs.max(5);
            tokio::time::sleep(Duration::from_secs(interval_secs)).await;
            let cfg = bg_state.config.read().await.clone();
            let prev = bg_state.catalog.read().await.clone();
            let next = refresh_catalog(&bg_state.client, &cfg, &prev).await;
            *bg_state.catalog.write().await = next;
        }
    });

    // Safe SIGHUP hot-reload (never crashes if config has syntax error)
    #[cfg(unix)]
    {
        let hup_state = state.clone();
        tokio::spawn(async move {
            use tokio::signal::unix::{SignalKind, signal};
            if let Ok(mut sig) = signal(SignalKind::hangup()) {
                while sig.recv().await.is_some() {
                    info!("received SIGHUP, reloading config");
                    if let Err(e) = reload_config_safe(&hup_state).await {
                        error!(error = %e, "config reload rejected; keeping active config");
                    }
                }
            }
        });
    }

    let app = build_router(state);
    let listener = tokio::net::TcpListener::bind(&listen_addr)
        .await
        .unwrap_or_else(|e| {
            eprintln!("failed to bind {listen_addr}: {e}");
            std::process::exit(1);
        });

    info!(addr = %listen_addr, "local-llm-gw listening");
    if let Err(e) = axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await
    {
        error!(error = %e, "server error");
    }
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        use tokio::signal::unix::{SignalKind, signal};
        if let Ok(mut sig) = signal(SignalKind::terminate()) {
            sig.recv().await;
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }
    info!("shutting down gracefully");
}
