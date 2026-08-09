//! Periodic liveness poll.
//!
//! Every other source of "this agent is gone" depends on something inside tmux
//! still being alive to say so, and that assumption breaks exactly when it matters
//! most. Closing the last pane of the last session makes tmux tear down the server,
//! and it kills the backgrounded `run-shell` jobs before they run: no `pane-exited`,
//! no `session-closed`, and `listen.sh` with its 30 s backstop dies along with them.
//! Killing a pane outright is the smaller version of the same problem, since the pi
//! extension never gets to report `GONE` either.
//!
//! So the daemon asks, rather than waiting to be told. It spawns `paf-client
//! sessions`, which queries tmux and pushes the result back over gRPC like any other
//! reporter, keeping tmux knowledge in the client where it already lives.
//!
//! The spawn is deliberately kept off the UI thread, the same rule the wezterm calls
//! follow, and each run is killed if tmux hangs.

use std::path::PathBuf;
use std::time::Duration;

use tokio::process::Command;

/// How often tmux is asked what is still alive.
const INTERVAL: Duration = Duration::from_secs(5);

/// A single poll may not outlive one interval, or slow runs would pile up.
const TIMEOUT: Duration = Duration::from_secs(4);

/// Poll forever. Errors are logged and never fatal: the sidebar is still useful
/// with hook driven updates alone, it just heals more slowly.
pub async fn run() {
	let Some(client) = client_path() else {
		tracing::warn!("paf-client not found, dead panes will linger in the sidebar");
		return;
	};
	tracing::info!(client = %client.display(), "liveness poll");

	let mut ticker = tokio::time::interval(INTERVAL);
	ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
	loop {
		ticker.tick().await;
		let run = Command::new(&client)
			.arg("sessions")
			.stdin(std::process::Stdio::null())
			.stdout(std::process::Stdio::null())
			.stderr(std::process::Stdio::null())
			.kill_on_drop(true)
			.status();
		match tokio::time::timeout(TIMEOUT, run).await {
			Ok(Ok(status)) if !status.success() => {
				tracing::debug!(?status, "paf-client sessions failed");
			}
			Ok(Err(err)) => tracing::debug!(%err, "cannot run paf-client"),
			Err(_) => tracing::debug!("paf-client sessions timed out"),
			Ok(Ok(_)) => {}
		}
	}
}

/// Locate `paf-client`, mirroring `tmux-plugin/scripts/find-client.sh`: the explicit
/// override first, then next to this binary, which is where a workspace build puts
/// it, and finally the bare name for a `PATH` lookup.
fn client_path() -> Option<PathBuf> {
	if let Ok(path) = std::env::var("PAF_CLIENT")
		&& !path.is_empty()
	{
		return Some(PathBuf::from(path));
	}
	if let Ok(exe) = std::env::current_exe()
		&& let Some(dir) = exe.parent()
	{
		let sibling = dir.join("paf-client");
		if sibling.is_file() {
			return Some(sibling);
		}
	}
	if crate::util::command_exists("paf-client") {
		return Some(PathBuf::from("paf-client"));
	}
	None
}
