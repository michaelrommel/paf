use std::collections::HashMap;
use std::process::Command as ProcCommand;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand, ValueEnum};
use paf_proto::v1::{
	AgentState, AgentStateUpdate, ClientKind, FocusEvent, HostRoute, PaneRef, SessionList,
	SnapshotRequest, SubscribeRequest, TmuxSession, command, paf_client::PafClient,
};

const DEFAULT_ADDR: &str = "127.0.0.1:7878";

/// What one tmux server currently looks like.
#[derive(Default)]
struct TmuxReport {
	sessions: Vec<TmuxSession>,
	live_panes: Vec<String>,
	socket: String,
	routes: Vec<HostRoute>,
}

impl TmuxReport {
	fn into_message(self) -> SessionList {
		SessionList {
			sessions: self.sessions,
			timestamp_ms: now_ms(),
			host: paf_proto::host::local().to_string(),
			socket: self.socket,
			live_panes: self.live_panes,
			routes: self.routes,
		}
	}
}

#[derive(Parser)]
#[command(
	name = "paf-client",
	version,
	about = "CLI bridge between tmux and the paf daemon"
)]
struct Cli {
	/// Daemon address, defaults to $PAF_ADDR or 127.0.0.1:7878.
	#[arg(long, global = true)]
	addr: Option<String>,

	#[command(subcommand)]
	command: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
	/// Report a focus change. Without --pane the currently active tmux pane is used.
	Focus {
		#[arg(long)]
		pane: Option<String>,
	},
	/// Report that a pane lost focus, including the terminal window losing focus.
	Blur {
		#[arg(long)]
		pane: Option<String>,
	},
	/// Remove an agent whose pane has gone away.
	///
	/// The pane no longer exists, so unlike the other commands this one cannot ask
	/// tmux for its coordinates and sends the pane id alone. That is the primary
	/// key, which is all the daemon needs to drop the entry.
	Gone {
		#[arg(long)]
		pane: String,
	},
	/// Report an agent state transition.
	State {
		#[arg(long, value_enum)]
		state: StateArg,
		#[arg(long)]
		pane: Option<String>,
		#[arg(long, default_value = "")]
		label: String,
		#[arg(long, default_value = "pi")]
		kind: String,
		#[arg(long, default_value = "")]
		detail: String,
		/// Git branch of the agent's working directory.
		#[arg(long, default_value = "")]
		branch: String,
		/// Mark the working directory as a linked git worktree.
		#[arg(long)]
		worktree: bool,
	},
	/// Subscribe to the daemon and act on switch requests. Runs until killed.
	Listen {
		#[arg(long, default_value = "tmux-plugin")]
		client_id: String,
	},
	/// Report every tmux session, so the sidebar can show ones without agents.
	Sessions,
	/// Print the daemon state as debug output.
	Snapshot,
}

impl Cmd {
	/// Whether a failure of this command must not fail the process.
	///
	/// Everything tmux invokes from a hook is reporting *to* paf, and paf being
	/// unreachable is not tmux's problem. A non zero exit there propagates out of
	/// `run-shell` and makes the hook itself look failed, which in turn makes tmux
	/// unusable whenever the daemon is not running. The interactive/debugging
	/// commands keep honest exit codes.
	fn tolerates_failure(&self) -> bool {
		matches!(
			self,
			Cmd::Focus { .. }
				| Cmd::Blur { .. }
				| Cmd::Gone { .. }
				| Cmd::State { .. }
				| Cmd::Listen { .. }
				| Cmd::Sessions
		)
	}
}

#[derive(Clone, Copy, ValueEnum)]
enum StateArg {
	Idle,
	Busy,
	Done,
	NeedsAttention,
	Gone,
}

impl From<StateArg> for AgentState {
	fn from(value: StateArg) -> Self {
		match value {
			StateArg::Idle => AgentState::Idle,
			StateArg::Busy => AgentState::Busy,
			StateArg::Done => AgentState::Done,
			StateArg::NeedsAttention => AgentState::NeedsAttention,
			StateArg::Gone => AgentState::Gone,
		}
	}
}

#[tokio::main]
async fn main() -> std::process::ExitCode {
	let cli = Cli::parse();
	let tolerant = cli.command.tolerates_failure();
	match run(cli).await {
		Ok(()) => std::process::ExitCode::SUCCESS,
		Err(err) => {
			eprintln!("paf-client: {err:#}");
			if tolerant {
				std::process::ExitCode::SUCCESS
			} else {
				std::process::ExitCode::FAILURE
			}
		}
	}
}

async fn run(cli: Cli) -> Result<()> {
	let addr = cli
		.addr
		.or_else(|| std::env::var("PAF_ADDR").ok())
		.unwrap_or_else(|| DEFAULT_ADDR.to_string());
	let endpoint = format!("http://{addr}");

	let mut client = PafClient::connect(endpoint.clone())
		.await
		.with_context(|| format!("cannot reach paf daemon at {endpoint}"))?;

	match cli.command {
		Cmd::Focus { pane } => {
			let pane_ref = resolve_pane(pane.as_deref())?;
			client
				.report_focus(FocusEvent {
					pane_ref: Some(pane_ref),
					timestamp_ms: now_ms(),
					blurred: false,
				})
				.await?;
		}
		Cmd::Blur { pane } => {
			let pane_ref = resolve_pane(pane.as_deref())?;
			client
				.report_focus(FocusEvent {
					pane_ref: Some(pane_ref),
					timestamp_ms: now_ms(),
					blurred: true,
				})
				.await?;
		}
		Cmd::State {
			state,
			pane,
			label,
			kind,
			detail,
			branch,
			worktree,
		} => {
			let pane_ref = resolve_pane(pane.as_deref())?;
			client
				.report_agent_state(AgentStateUpdate {
					pane_ref: Some(pane_ref),
					state: AgentState::from(state) as i32,
					label,
					agent_kind: kind,
					timestamp_ms: now_ms(),
					detail,
					resync: false,
					branch,
					worktree,
				})
				.await?;
		}
		Cmd::Listen { client_id } => {
			let mut stream = client
				.subscribe(SubscribeRequest {
					client_id,
					kind: ClientKind::Tmux as i32,
					host: paf_proto::host::local().to_string(),
					socket: current_socket(),
				})
				.await?
				.into_inner();

			// Subscribing means the daemon is up, and it may be up because it just
			// restarted with no idea which sessions exist. Seed it immediately
			// rather than leaving the sidebar wrong until the next hook or timer.
			if let Ok(report) = list_sessions() {
				let _ = client.report_sessions(report.into_message()).await;
			}

			while let Some(message) = stream.message().await? {
				if let Some(command::Command::SwitchTo(switch)) = message.command
					&& let Some(pane_ref) = switch.pane_ref
				{
					switch_to(&pane_ref);
				}
			}
		}
		Cmd::Gone { pane } => {
			client
				.report_agent_state(AgentStateUpdate {
					pane_ref: Some(PaneRef {
						pane,
						host: paf_proto::host::local().to_string(),
						socket: current_socket(),
						..Default::default()
					}),
					state: AgentState::Gone as i32,
					timestamp_ms: now_ms(),
					..Default::default()
				})
				.await?;
		}
		Cmd::Sessions => {
			client
				.report_sessions(list_sessions()?.into_message())
				.await?;
		}
		Cmd::Snapshot => {
			let snapshot = client.get_snapshot(SnapshotRequest {}).await?.into_inner();
			println!("{snapshot:#?}");
		}
	}
	Ok(())
}

/// Ask tmux for the full coordinates of a pane. Without an explicit pane id this
/// resolves the currently active pane of the attached client.
fn resolve_pane(pane: Option<&str>) -> Result<PaneRef> {
	let format = "#{session_name}\t#{window_index}\t#{window_name}\t#{pane_id}\t#{socket_path}";
	let mut cmd = ProcCommand::new("tmux");
	cmd.arg("display-message").arg("-p");
	if let Some(pane) = pane {
		cmd.arg("-t").arg(pane);
	}
	cmd.arg(format);

	let output = cmd.output().context("failed to run tmux")?;
	if !output.status.success() {
		anyhow::bail!(
			"tmux display-message failed: {}",
			String::from_utf8_lossy(&output.stderr)
		);
	}
	let line = String::from_utf8(output.stdout)?;
	let parts: Vec<&str> = line.trim_end().split('\t').collect();
	if parts.len() != 5 {
		anyhow::bail!("unexpected tmux output: {line:?}");
	}
	Ok(PaneRef {
		session: parts[0].to_string(),
		window: parts[1].parse().unwrap_or(0),
		window_name: parts[2].to_string(),
		pane: parts[3].to_string(),
		// Which machine this tmux server runs on. The daemon may be reached through
		// an ssh reverse tunnel, in which case it is a different one.
		host: paf_proto::host::local().to_string(),
		// And which tmux server on it, since pane ids restart at %0 per server.
		socket: parts[4].to_string(),
	})
}

/// The socket path of the tmux server this process talks to.
///
/// Used where there is no pane to ask about, for example when reporting a pane that
/// has already gone away.
fn current_socket() -> String {
	ProcCommand::new("tmux")
		.args(["display-message", "-p", "#{socket_path}"])
		.output()
		.ok()
		.filter(|out| out.status.success())
		.and_then(|out| String::from_utf8(out.stdout).ok())
		.map(|s| s.trim_end().to_string())
		.unwrap_or_default()
}

/// Enumerate every tmux session with its window and pane counts, plus every live
/// pane id and the socket path of the server they belong to.
///
/// Two calls: tmux reports `session_windows` directly but has no per-session pane
/// count, so the panes are listed across all sessions and tallied. The same listing
/// yields the pane ids the daemon reaps dead agents with.
///
/// The pane listing is required rather than best effort. A session list carrying no
/// panes tells the daemon that every agent has died, so failing to produce one must
/// abort the report instead of sending a half truth.
///
/// An empty answer is the most destructive thing this can say, so it is only allowed
/// when it is trustworthy. `tmux list-sessions` failing means "no server on the
/// socket I am talking to", and which socket that is depends on `$TMUX`. A process
/// left over from a tmux server that has since exited still carries that server's
/// `$TMUX`, and reporting emptiness on its behalf used to erase every session on a
/// perfectly healthy machine. Such a process has no authority and stays quiet.
/// Without `$TMUX` we are asking about the default socket, and emptiness there is
/// the honest report that finally clears the sidebar.
fn list_sessions() -> Result<TmuxReport> {
	let output = ProcCommand::new("tmux")
		.args([
			"list-sessions",
			"-F",
			"#{session_name}\t#{session_windows}\t#{session_attached}\t#{socket_path}",
		])
		.output()
		.context("failed to run tmux list-sessions")?;
	if !output.status.success() {
		if std::env::var_os("TMUX").is_some() {
			anyhow::bail!(
				"the tmux server named by $TMUX is gone, refusing to report emptiness \
				 on behalf of a machine that may still be running one"
			);
		}
		return Ok(TmuxReport::default());
	}

	// `#{@paf-host}` is the window option that declares a doorway to another machine.
	// tmux resolves a user option through the pane's scope chain, so an unset window
	// simply yields an empty field rather than inheriting anything.
	let panes = ProcCommand::new("tmux")
		.args([
			"list-panes",
			"-a",
			"-F",
			"#{session_name}\t#{pane_id}\t#{window_index}\t#{window_name}\t#{@paf-host}",
		])
		.output()
		.context("failed to run tmux list-panes")?;
	if !panes.status.success() {
		anyhow::bail!(
			"tmux list-panes failed: {}",
			String::from_utf8_lossy(&panes.stderr)
		);
	}
	let mut pane_counts: HashMap<String, u32> = HashMap::new();
	let mut live_panes = Vec::new();
	let mut routes = Vec::new();
	for line in String::from_utf8_lossy(&panes.stdout).lines() {
		let parts: Vec<&str> = line.splitn(5, '\t').collect();
		if parts.len() < 2 {
			continue;
		}
		let (name, pane) = (parts[0], parts[1]);
		if !name.is_empty() {
			*pane_counts.entry(name.to_string()).or_default() += 1;
		}
		if !pane.is_empty() {
			live_panes.push(pane.to_string());
		}
		let via = parts.get(4).copied().unwrap_or("").trim();
		if !via.is_empty() && !pane.is_empty() {
			routes.push(HostRoute {
				host: via.to_string(),
				pane_ref: Some(PaneRef {
					session: name.to_string(),
					window: parts.get(2).and_then(|w| w.parse().ok()).unwrap_or(0),
					window_name: parts.get(3).copied().unwrap_or("").to_string(),
					pane: pane.to_string(),
					host: paf_proto::host::local().to_string(),
					socket: String::new(), // filled in below, once known
				}),
			});
		}
	}

	let mut sessions = Vec::new();
	let mut socket = String::new();
	for line in String::from_utf8_lossy(&output.stdout).lines() {
		let parts: Vec<&str> = line.split('\t').collect();
		if parts.len() != 4 {
			continue;
		}
		let name = parts[0].to_string();
		socket = parts[3].to_string();
		sessions.push(TmuxSession {
			windows: parts[1].parse().unwrap_or(0),
			panes: pane_counts.get(&name).copied().unwrap_or(0),
			attached: parts[2] != "0",
			name,
		});
	}
	for route in &mut routes {
		if let Some(pane_ref) = route.pane_ref.as_mut() {
			pane_ref.socket = socket.clone();
		}
	}
	Ok(TmuxReport {
		sessions,
		live_panes,
		socket,
		routes,
	})
}

fn switch_to(pane_ref: &PaneRef) {
	let run = |args: &[&str]| {
		if let Err(err) = ProcCommand::new("tmux").args(args).status() {
			eprintln!("tmux {args:?} failed: {err}");
		}
	};
	run(&["switch-client", "-t", &pane_ref.session]);
	// A session row carries no pane, and switching to the session is the whole
	// request. Only drill down when an actual pane was named.
	if pane_ref.pane.is_empty() {
		return;
	}
	let window = format!("{}:{}", pane_ref.session, pane_ref.window);
	run(&["select-window", "-t", &window]);
	run(&["select-pane", "-t", &pane_ref.pane]);
}

fn now_ms() -> i64 {
	std::time::SystemTime::now()
		.duration_since(std::time::UNIX_EPOCH)
		.map(|d| d.as_millis() as i64)
		.unwrap_or(0)
}
