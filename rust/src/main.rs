//! Process entry point for the Mock ONVIF Camera Service.

use std::future::IntoFuture;
use std::io::{IsTerminal, Read, Write};
use std::net::TcpStream;
use std::process::ExitCode;
use std::time::Duration;

use mock_onvif::app::App;
use mock_onvif::config::Config;
use mock_onvif::{api, cleaner, lifecycle, watchdog};
use tokio::signal::unix::{signal, SignalKind};

/// How long in-flight HTTP requests get to finish after a stop signal.
const HTTP_DRAIN: Duration = Duration::from_secs(3);

const USAGE: &str = "\
mock-onvif - turn video files into ONVIF mock cameras

Usage:
  mock-onvif               run the service (configured by environment / .env)
  mock-onvif healthcheck   exit 0 when the local service answers /health
  mock-onvif --version
";

fn main() -> ExitCode {
    let _ = dotenvy::dotenv();
    match std::env::args().nth(1).as_deref() {
        None => {}
        Some("healthcheck") => return healthcheck(),
        Some("--version" | "-V") => {
            println!("mock-onvif {}", env!("CARGO_PKG_VERSION"));
            return ExitCode::SUCCESS;
        }
        Some("--help" | "-h") => {
            print!("{USAGE}");
            return ExitCode::SUCCESS;
        }
        Some(other) => {
            eprintln!("unknown argument: {other}\n\n{USAGE}");
            return ExitCode::from(2);
        }
    }

    let filter = tracing_subscriber::EnvFilter::try_from_env("LOG_LEVEL")
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    // Colours only when a person is watching, so journald / docker logs stay clean.
    tracing_subscriber::fmt().with_env_filter(filter).with_ansi(std::io::stdout().is_terminal()).init();

    let cfg = match Config::from_env() {
        Ok(cfg) => cfg,
        Err(e) => {
            tracing::error!("Invalid configuration: {e}");
            return ExitCode::from(2);
        }
    };
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().expect("tokio runtime");
    match runtime.block_on(run(cfg)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            tracing::error!("{e}");
            ExitCode::FAILURE
        }
    }
}

async fn run(cfg: Config) -> Result<(), String> {
    cfg.ensure_dirs().map_err(|e| format!("Cannot create data/log directories: {e}"))?;
    let addr = format!("{}:{}", cfg.server_host, cfg.server_port);
    let app = App::new(cfg).await.map_err(|e| format!("Startup failed: {e}"))?;

    // Bind before restoring cameras so a port conflict fails fast.
    let listener = tokio::net::TcpListener::bind(&addr)
        .await
        .map_err(|e| format!("Cannot listen on {addr}: {e}"))?;

    let mut sigterm = signal(SignalKind::terminate()).map_err(|e| e.to_string())?;
    let mut sigint = signal(SignalKind::interrupt()).map_err(|e| e.to_string())?;

    let mut background = cleaner::spawn(app.clone());
    lifecycle::restore_cameras(&app).await;
    if app.cfg.watchdog_enabled {
        background.push(watchdog::spawn(app.clone()));
    }

    tracing::info!("HTTP server listening on {addr} (advertised IP {})", app.server_ip);
    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
    let server = tokio::spawn(
        axum::serve(listener, api::router(app.clone()))
            .with_graceful_shutdown(async {
                let _ = stop_rx.await;
            })
            .into_future(),
    );

    tokio::select! {
        _ = sigterm.recv() => tracing::info!("Received SIGTERM, shutting down"),
        _ = sigint.recv() => tracing::info!("Received SIGINT, shutting down"),
    }
    let _ = stop_tx.send(());
    if tokio::time::timeout(HTTP_DRAIN, server).await.is_err() {
        tracing::warn!("HTTP connections still open after {}s; closing anyway", HTTP_DRAIN.as_secs());
    }
    for task in background {
        task.abort();
    }
    lifecycle::cleanup_all(&app).await;
    tracing::info!("Shutdown complete");
    Ok(())
}

/// `GET /health` against the local service. Used as the container health
/// check, so the image needs no curl.
fn healthcheck() -> ExitCode {
    let port = std::env::var("SERVER_PORT").ok().and_then(|p| p.parse::<u16>().ok()).unwrap_or(9999);
    let check = || -> std::io::Result<bool> {
        let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
        let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(5))?;
        stream.set_read_timeout(Some(Duration::from_secs(5)))?;
        stream.write_all(b"GET /health HTTP/1.0\r\nHost: localhost\r\n\r\n")?;
        let mut response = String::new();
        stream.read_to_string(&mut response)?;
        Ok(response.starts_with("HTTP/1.0 200") || response.starts_with("HTTP/1.1 200"))
    };
    match check() {
        Ok(true) => ExitCode::SUCCESS,
        _ => ExitCode::FAILURE,
    }
}
