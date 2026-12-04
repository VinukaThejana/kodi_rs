//! A web remote for Kodi: an Axum server rendering an htmx UI that drives Kodi over JSON-RPC,
//! plus an MCP endpoint at `/mcp` that gives an agent the same controls (see `mcp`).
//!
//! Configuration (environment):
//! - `KODI_PASSWORD` (required) — Kodi's web server password
//! - `KODI_USER` — defaults to `kodi`
//! - `KODI_URL` — defaults to `http://127.0.0.1:8080`
//! - `BIND` — defaults to `0.0.0.0:8090`
//! - `GO2RTC_URL` — go2rtc's API for "Listen on this device"; defaults to `http://127.0.0.1:1984`

mod appletv;
mod bluetooth;
mod browser;
mod control;
mod f1;
mod kodi;
mod link;
mod listen;
mod mcp;
mod mpris;
mod routes;
mod sound;
mod target;
mod views;

use std::{env, io::IsTerminal, net::SocketAddr, path::PathBuf};

use bluetooth::Bluetooth;
use kodi::Kodi;
use listen::Listen;
use routes::AppState;

#[tokio::main]
async fn main() -> std::io::Result<()> {
    // Plain output under systemd, so the journal doesn't fill with colour escape codes.
    tracing_subscriber::fmt().with_ansi(std::io::stdout().is_terminal()).init();

    let var = |key: &str, default: &str| env::var(key).unwrap_or_else(|_| default.to_owned());
    let Ok(password) = env::var("KODI_PASSWORD") else {
        eprintln!("KODI_PASSWORD must be set");
        std::process::exit(2);
    };
    let kodi = Kodi::new(var("KODI_URL", "http://127.0.0.1:8080"), var("KODI_USER", "kodi"), password);
    let state_dir = env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .or_else(|| env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/state")))
        .unwrap_or_else(|| PathBuf::from("."))
        .join("kodi-remote");
    let listen = Listen::new(var("GO2RTC_URL", "http://127.0.0.1:1984"), state_dir.join("sync-ms"));
    let bind = var("BIND", "0.0.0.0:8090");

    let bluetooth = Bluetooth::new().await;

    tokio::spawn(listen.clone().watchdog(kodi.clone()));
    tokio::spawn(listen.clone().keep_in_sync(kodi.clone()));
    tokio::spawn(bluetooth.clone().switch_back(kodi.clone()));

    let listener = tokio::net::TcpListener::bind(&bind).await?;
    tracing::info!("kodi-remote listening on http://{bind}");
    let input = browser::Input::new();
    let mpris = mpris::Mpris::new().await;
    let f1 = f1::F1::new();
    let apple_tv = appletv::AppleTv::new();
    let state = AppState { kodi, listen, bluetooth, input, mpris, f1, apple_tv };
    let app = routes::router(state.clone()).merge(mcp::router(state));
    // Connection info lets `/mcp` refuse callers other than this machine.
    axum::serve(listener, app.into_make_service_with_connect_info::<SocketAddr>()).await
}
