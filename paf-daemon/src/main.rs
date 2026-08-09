mod poll;
mod server;
mod sound;
mod state;
mod theme;
mod ui;
mod util;
mod wezterm;

use std::net::SocketAddr;

use anyhow::Context;
use state::AppState;

const DEFAULT_ADDR: &str = "127.0.0.1:7878";

#[tokio::main]
async fn main() -> anyhow::Result<()> {
	init_tracing();

	let addr: SocketAddr = std::env::var("PAF_ADDR")
		.unwrap_or_else(|_| DEFAULT_ADDR.to_string())
		.parse()?;

	let state = AppState::new();

	// Bind before the UI takes over the terminal, so that a second daemon prints a
	// readable error instead of rendering a sidebar that serves nothing.
	let listener = tokio::net::TcpListener::bind(addr)
		.await
		.with_context(|| format!("cannot bind {addr}, is another paf-daemon already running?"))?;

	let server_state = state.clone();
	tokio::spawn(async move {
		if let Err(err) = server::serve(listener, server_state).await {
			tracing::error!(%err, "grpc server stopped");
		}
	});

	// tmux cannot always report its own death, so the daemon asks periodically.
	tokio::spawn(poll::run());

	ui::run(state).await
}

/// The sidebar owns the terminal, so logs go to a file when `PAF_LOG_FILE` is set
/// and are dropped otherwise.
fn init_tracing() {
	use tracing_subscriber::EnvFilter;
	let filter = EnvFilter::try_from_env("PAF_LOG").unwrap_or_else(|_| EnvFilter::new("info"));
	match std::env::var("PAF_LOG_FILE") {
		Ok(path) if !path.is_empty() => {
			if let Ok(file) = std::fs::OpenOptions::new()
				.create(true)
				.append(true)
				.open(path)
			{
				let _ = tracing_subscriber::fmt()
					.with_env_filter(filter)
					.with_writer(file)
					.with_ansi(false)
					.try_init();
			}
		}
		_ => {}
	}
}
