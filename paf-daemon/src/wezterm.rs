use std::process::Command;
use std::sync::Mutex;

/// Cached wezterm pane id of the tmux side, so that discovery runs at most once
/// per successful activation.
static TARGET_PANE: Mutex<Option<String>> = Mutex::new(None);

/// The wezterm binary to drive.
///
/// Under WSL the Linux `wezterm` on PATH talks to a local mux server, not to the
/// Windows GUI, so `wezterm.exe` is tried first. Override with `PAF_WEZTERM_BIN`.
fn binary() -> String {
	if let Ok(bin) = std::env::var("PAF_WEZTERM_BIN")
		&& !bin.is_empty()
	{
		return bin;
	}
	if which("wezterm.exe") {
		return "wezterm.exe".to_string();
	}
	"wezterm".to_string()
}

fn which(name: &str) -> bool {
	Command::new("sh")
		.arg("-c")
		.arg(format!("command -v {name}"))
		.output()
		.map(|o| o.status.success())
		.unwrap_or(false)
}

/// Raise the WezTerm pane that hosts tmux.
pub fn focus_terminal() {
	let Some(pane_id) = target_pane() else {
		tracing::warn!("no wezterm target pane");
		return;
	};
	let status = Command::new(binary())
		.args(["cli", "activate-pane", "--pane-id", &pane_id])
		.status();
	match status {
		Ok(status) if status.success() => {}
		_ => {
			// Layout may have changed, drop the cache so the next call rediscovers.
			*TARGET_PANE.lock().unwrap() = None;
			tracing::warn!(%pane_id, "wezterm activate-pane failed");
		}
	}
}

fn target_pane() -> Option<String> {
	if let Ok(pane) = std::env::var("PAF_WEZTERM_PANE")
		&& !pane.is_empty()
	{
		return Some(pane);
	}
	let mut cached = TARGET_PANE.lock().unwrap();
	if cached.is_none() {
		*cached = discover_pane();
	}
	cached.clone()
}

/// Locate the tmux pane.
///
/// WezTerm does not export `WEZTERM_PANE` into WSL and `wezterm cli list` exposes
/// neither user vars nor a tty name we could match ourselves against, so the sidebar
/// cannot identify its own pane directly. Instead we look for the tab that contains
/// the narrowest pane, which is the sidebar, and take the other pane in that tab,
/// regardless of the split direction. With more than two panes the widest one wins.
/// Set `PAF_WEZTERM_PANE` to bypass this entirely.
fn discover_pane() -> Option<String> {
	let output = Command::new(binary())
		.args(["cli", "list", "--format", "json"])
		.output()
		.ok()?;
	if !output.status.success() {
		return None;
	}
	let panes: Vec<PaneInfo> = serde_json::from_slice(&output.stdout).ok()?;
	let sidebar = panes.iter().min_by_key(|p| p.size.cols)?;
	panes
		.iter()
		.filter(|p| p.tab_id == sidebar.tab_id && p.pane_id != sidebar.pane_id)
		.max_by_key(|p| p.size.cols)
		.map(|p| p.pane_id.to_string())
}

#[derive(serde::Deserialize)]
struct PaneInfo {
	tab_id: u64,
	pane_id: u64,
	size: PaneSize,
}

#[derive(serde::Deserialize)]
struct PaneSize {
	cols: u32,
}
