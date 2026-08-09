use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Cached wezterm pane id of the tmux side, so that discovery runs at most once
/// per successful activation.
static TARGET_PANE: Mutex<Option<String>> = Mutex::new(None);
/// Cached path of the live GUI socket.
static GUI_SOCKET: Mutex<Option<String>> = Mutex::new(None);

/// Driving wezterm must never take longer than this. A stale GUI socket makes
/// `wezterm cli` hang indefinitely while it tries to reach a dead mux, and the
/// sidebar has to stay responsive regardless.
const CALL_TIMEOUT: Duration = Duration::from_secs(3);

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
	if crate::util::command_exists("wezterm.exe") {
		return "wezterm.exe".to_string();
	}
	"wezterm".to_string()
}

/// Raise the WezTerm pane that hosts tmux.
///
/// Always runs on its own thread. The caller is the UI loop, and a blocking wait
/// here froze the whole sidebar whenever wezterm hung.
pub fn focus_terminal() {
	std::thread::spawn(|| {
		if let Err(err) = focus_blocking() {
			tracing::warn!(%err, "wezterm focus failed");
		}
	});
}

fn focus_blocking() -> anyhow::Result<()> {
	let Some(pane_id) = target_pane() else {
		anyhow::bail!("no wezterm target pane");
	};
	let output = run(&["cli", NO_AUTO_START, "activate-pane", "--pane-id", &pane_id]);
	match output {
		Ok(output) if output.status.success() => Ok(()),
		other => {
			// Layout or GUI may have changed, so drop both caches and let the next
			// call rediscover from scratch.
			*TARGET_PANE.lock().unwrap() = None;
			*GUI_SOCKET.lock().unwrap() = None;
			match other {
				Ok(output) => anyhow::bail!(
					"activate-pane failed: {}",
					String::from_utf8_lossy(&output.stderr).trim().to_string()
				),
				Err(err) => Err(err),
			}
		}
	}
}

/// Never let `wezterm cli` start a mux server of its own.
///
/// Reaching a socket with no GUI behind it makes it spawn `wezterm-mux-server` and
/// wait for it, which takes several seconds, blows `CALL_TIMEOUT`, and leaves a stray
/// server process behind. With this the same call fails in about a tenth of a second,
/// which is what makes probing candidate sockets cheap.
///
/// It is a flag of `cli` itself, not of the subcommand, so it goes first.
const NO_AUTO_START: &str = "--no-auto-start";

/// Run a wezterm command, killing it if it outlives `CALL_TIMEOUT`.
fn run(args: &[&str]) -> anyhow::Result<Output> {
	run_on(gui_socket().as_deref(), args)
}

/// Run a wezterm command against one specific GUI socket, or against whatever the
/// environment already points at when `socket` is None.
fn run_on(socket: Option<&str>, args: &[&str]) -> anyhow::Result<Output> {
	let mut cmd = Command::new(binary());
	cmd.args(args)
		.stdin(Stdio::null())
		.stdout(Stdio::piped())
		.stderr(Stdio::piped());

	// Point the child at a GUI that is actually alive. Names only cross into the
	// Windows side of WSL when they are listed in WSLENV.
	if let Some(socket) = socket {
		let mut wslenv = std::env::var("WSLENV").unwrap_or_default();
		if !wslenv.is_empty() {
			wslenv.push(':');
		}
		wslenv.push_str("WEZTERM_UNIX_SOCKET");
		cmd.env("WEZTERM_UNIX_SOCKET", socket).env("WSLENV", wslenv);
	}

	let mut child = cmd.spawn()?;
	let deadline = Instant::now() + CALL_TIMEOUT;
	loop {
		if child.try_wait()?.is_some() {
			break;
		}
		if Instant::now() >= deadline {
			let _ = child.kill();
			let _ = child.wait();
			*GUI_SOCKET.lock().unwrap() = None;
			anyhow::bail!("wezterm {args:?} timed out");
		}
		std::thread::sleep(Duration::from_millis(25));
	}
	Ok(child.wait_with_output()?)
}

/// Locate the socket of a live wezterm GUI.
///
/// Restarting wezterm without restarting WSL leaves `WEZTERM_UNIX_SOCKET` in the
/// inherited Windows environment pointing at a GUI that no longer exists, and
/// `wezterm cli` then hangs. wezterm names the socket after the GUI process id and
/// leaves the old files behind, so the directory accumulates corpses.
///
/// Age is not evidence of life. Starting a second wezterm to test a config change and
/// closing it again leaves a socket that is both **newer** than the live one and dead,
/// and picking that one broke focus permanently and silently: every attempt timed out,
/// dropped the cache, and rediscovered the same corpse. So each candidate is probed,
/// newest first, and the first one that answers wins. `PAF_WEZTERM_SOCKET` overrides
/// the search.
fn gui_socket() -> Option<String> {
	if let Ok(socket) = std::env::var("PAF_WEZTERM_SOCKET")
		&& !socket.is_empty()
	{
		return Some(socket);
	}
	let mut cached = GUI_SOCKET.lock().unwrap();
	if cached.is_none() {
		*cached = discover_gui_socket();
	}
	cached.clone()
}

/// Whether a GUI answers on this socket. Cheap only because of `NO_AUTO_START`.
fn socket_is_live(socket: &str) -> bool {
	run_on(Some(socket), &["cli", NO_AUTO_START, "list"])
		.map(|output| output.status.success())
		.unwrap_or(false)
}

fn discover_gui_socket() -> Option<String> {
	let mut candidates: Vec<(std::time::SystemTime, String)> = Vec::new();
	for user in std::fs::read_dir("/mnt/c/Users").ok()? {
		let Ok(user) = user else { continue };
		let name = user.file_name().to_string_lossy().into_owned();
		let dir: PathBuf = user.path().join(".local/share/wezterm");
		let Ok(entries) = std::fs::read_dir(&dir) else {
			continue;
		};
		for entry in entries.flatten() {
			let file = entry.file_name().to_string_lossy().into_owned();
			if !file.starts_with("gui-sock-") {
				continue;
			}
			let Ok(modified) = entry.metadata().and_then(|m| m.modified()) else {
				continue;
			};
			candidates.push((
				modified,
				format!("C:\\Users\\{name}\\.local\\share\\wezterm\\{file}"),
			));
		}
	}
	// Newest first: still the best guess, just no longer taken on trust.
	candidates.sort_by(|a, b| b.0.cmp(&a.0));
	for (_, socket) in candidates {
		if socket_is_live(&socket) {
			tracing::debug!(%socket, "live wezterm gui");
			return Some(socket);
		}
		tracing::debug!(%socket, "stale wezterm socket, no gui behind it");
	}
	None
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
	let output = run(&["cli", NO_AUTO_START, "list", "--format", "json"]).ok()?;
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
