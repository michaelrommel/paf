use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// The GUI socket and the wezterm pane to raise, resolved together.
///
/// Together, because identifying ourselves answers both at once: the GUI that can see
/// our marker is our GUI, and the pane wearing it is our pane.
#[derive(Clone)]
struct Target {
	/// None means "whatever the environment already points at", which is the right
	/// answer outside WSL where `WEZTERM_UNIX_SOCKET` is set natively.
	socket: Option<String>,
	pane: String,
}

static TARGET: Mutex<Option<Target>> = Mutex::new(None);

/// Driving wezterm must never take longer than this. A stale GUI socket makes
/// `wezterm cli` hang indefinitely while it tries to reach a dead mux, and the
/// sidebar has to stay responsive regardless.
const CALL_TIMEOUT: Duration = Duration::from_secs(3);

/// Never let `wezterm cli` start a mux server of its own.
///
/// Reaching a socket with no GUI behind it makes it spawn `wezterm-mux-server` and
/// wait for it, which takes several seconds, blows `CALL_TIMEOUT`, and leaves a stray
/// server process behind. With this the same call fails in about a tenth of a second,
/// which is what makes probing several candidates cheap.
///
/// It is a flag of `cli` itself, not of the subcommand, so it goes first.
const NO_AUTO_START: &str = "--no-auto-start";

/// How long to let the GUI catch up with a title change before looking for it.
const SETTLE: Duration = Duration::from_millis(200);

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
	let Some(target) = target() else {
		anyhow::bail!("no wezterm target pane");
	};
	let output = run_on(
		target.socket.as_deref(),
		&[
			"cli",
			NO_AUTO_START,
			"activate-pane",
			"--pane-id",
			&target.pane,
		],
	);
	match output {
		Ok(output) if output.status.success() => Ok(()),
		other => {
			// Layout or GUI may have changed, so drop the cache and let the next call
			// rediscover from scratch.
			*TARGET.lock().unwrap() = None;
			match other {
				Ok(output) => anyhow::bail!(
					"activate-pane failed: {}",
					String::from_utf8_lossy(&output.stderr).trim()
				),
				Err(err) => Err(err),
			}
		}
	}
}

/// Run a wezterm command against one specific GUI socket, or against whatever the
/// environment already points at when `socket` is None. Killed if it outlives
/// `CALL_TIMEOUT`.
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
			anyhow::bail!("wezterm {args:?} timed out");
		}
		std::thread::sleep(Duration::from_millis(25));
	}
	Ok(child.wait_with_output()?)
}

fn panes_of(socket: Option<&str>) -> Option<Vec<PaneInfo>> {
	let output = run_on(socket, &["cli", NO_AUTO_START, "list", "--format", "json"]).ok()?;
	if !output.status.success() {
		return None;
	}
	serde_json::from_slice(&output.stdout).ok()
}

fn target() -> Option<Target> {
	let mut cached = TARGET.lock().unwrap();
	if cached.is_none() {
		*cached = discover();
	}
	cached.clone()
}

/// Candidate GUI sockets, best guess first.
///
/// Nothing here can be taken on trust, which is why every one of them is probed:
///
/// - `PAF_WEZTERM_SOCKET` is the explicit override and short circuits the rest.
/// - the inherited `WEZTERM_UNIX_SOCKET` is the GUI that spawned us, which is the
///   right answer when it is present and alive. It only reaches WSL if the wezterm
///   config names it in `WSLENV`, and it goes stale when wezterm is restarted without
///   restarting WSL.
/// - then the sockets on disk, newest first. wezterm names them `gui-sock-<pid>` and
///   leaves dead ones behind, and **age is not evidence of life**: starting a second
///   wezterm to test a config change and closing it again leaves a socket that is both
///   newer than the live one and dead.
fn candidates() -> Vec<Option<String>> {
	if let Ok(socket) = std::env::var("PAF_WEZTERM_SOCKET")
		&& !socket.is_empty()
	{
		return vec![Some(socket)];
	}

	let mut out: Vec<Option<String>> = Vec::new();
	if let Ok(inherited) = std::env::var("WEZTERM_UNIX_SOCKET")
		&& !inherited.is_empty()
	{
		out.push(Some(inherited));
	}

	let mut on_disk: Vec<(std::time::SystemTime, String)> = Vec::new();
	if let Ok(users) = std::fs::read_dir("/mnt/c/Users") {
		for user in users.flatten() {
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
				on_disk.push((
					modified,
					format!("C:\\Users\\{name}\\.local\\share\\wezterm\\{file}"),
				));
			}
		}
	}
	on_disk.sort_by(|a, b| b.0.cmp(&a.0));
	out.extend(on_disk.into_iter().map(|(_, socket)| Some(socket)));
	out.dedup();
	// Outside WSL there is nothing to discover: the environment is already right.
	if out.is_empty() {
		out.push(None);
	}
	out
}

/// A string this process writes into its own pane title so that it can find itself.
/// The pid keeps it unique when several wezterm windows each run a sidebar.
fn marker() -> String {
	format!("paf-sidebar-{}", std::process::id())
}

/// Set this pane's title.
///
/// Written to the controlling terminal rather than to stdout, so it cannot interleave
/// with a half rendered ratatui frame. An OSC sequence is not drawn, so doing this
/// while the alternate screen is up is invisible.
fn set_title(title: &str) {
	let sequence = format!("\x1b]2;{title}\x07");
	let written = std::fs::OpenOptions::new()
		.write(true)
		.open("/dev/tty")
		.and_then(|mut tty| tty.write_all(sequence.as_bytes()).and_then(|_| tty.flush()));
	if written.is_err() {
		let mut out = std::io::stdout();
		let _ = out.write_all(sequence.as_bytes());
		let _ = out.flush();
	}
}

/// Work out which wezterm pane to raise.
///
/// WezTerm exports neither `WEZTERM_PANE` nor `WEZTERM_UNIX_SOCKET` into WSL, and
/// `cli list` reports `tty_name` as null for WSL panes, so the sidebar cannot be told
/// where it is. It can however make itself **findable**: it writes a unique marker
/// into its own pane title and then asks each candidate GUI whether it can see it.
/// Only the GUI that owns the pane can, which settles the socket and the pane id in
/// one step. The title is restored afterwards.
///
/// This matters as soon as a second wezterm is running. Every GUI has its own pane
/// ids starting at 0 and its own narrow sidebar pane, so "the newest live socket" and
/// "the narrowest pane" are both ambiguous, and the sidebar would raise a pane in a
/// window the user is not even looking at.
///
/// The heuristic remains as a fallback for when the marker cannot be seen, for
/// example if something else owns the title.
fn discover() -> Option<Target> {
	let sockets = candidates();

	if let Ok(pane) = std::env::var("PAF_WEZTERM_PANE")
		&& !pane.is_empty()
	{
		let socket = sockets
			.iter()
			.find(|socket| panes_of(socket.as_deref()).is_some())
			.cloned()
			.unwrap_or(None);
		return Some(Target { socket, pane });
	}

	let marker = marker();
	set_title(&marker);
	// The title travels as an escape sequence and the GUI parses it asynchronously, so
	// a listing issued immediately can still show the old title. Give it a moment, and
	// look twice before concluding the marker is not there.
	let mut found = None;
	for settle in [SETTLE, SETTLE * 2] {
		std::thread::sleep(settle);
		found = sockets.iter().find_map(|socket| {
			let panes = panes_of(socket.as_deref())?;
			let me = panes
				.iter()
				.find(|pane| pane.title.as_deref().is_some_and(|t| t.contains(&marker)))?;
			// Seeing ourselves settles the socket even when the tab holds nothing
			// else, so report that separately rather than falling through to a
			// heuristic that cannot do better.
			Some((socket.clone(), me.pane_id, neighbour(&panes, me)))
		});
		if found.is_some() {
			break;
		}
	}
	set_title("paf");

	if let Some((socket, own_pane, neighbour)) = found {
		match neighbour {
			Some(pane) => {
				tracing::debug!(
					socket = socket.as_deref().unwrap_or("<inherited>"),
					%own_pane,
					%pane,
					"identified our own wezterm pane"
				);
				return Some(Target { socket, pane });
			}
			None => {
				tracing::warn!(
					%own_pane,
					"the sidebar is alone in its wezterm tab, nothing to raise"
				);
				return None;
			}
		}
	}

	tracing::debug!("marker not seen, falling back to the narrowest pane heuristic");
	sockets.iter().find_map(|socket| {
		let panes = panes_of(socket.as_deref())?;
		let sidebar = panes.iter().min_by_key(|pane| pane.size.cols)?;
		let target = neighbour(&panes, sidebar)?;
		Some(Target {
			socket: socket.clone(),
			pane: target,
		})
	})
}

/// The pane to raise, given the sidebar's own pane: the widest other pane in the same
/// tab, whatever the split direction.
fn neighbour(panes: &[PaneInfo], sidebar: &PaneInfo) -> Option<String> {
	panes
		.iter()
		.filter(|pane| pane.tab_id == sidebar.tab_id && pane.pane_id != sidebar.pane_id)
		.max_by_key(|pane| pane.size.cols)
		.map(|pane| pane.pane_id.to_string())
}

#[derive(serde::Deserialize)]
struct PaneInfo {
	tab_id: u64,
	pane_id: u64,
	size: PaneSize,
	title: Option<String>,
}

#[derive(serde::Deserialize)]
struct PaneSize {
	cols: u32,
}
