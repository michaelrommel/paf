use std::collections::HashMap;
use std::process::Command as ProcCommand;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand, ValueEnum};
use paf_proto::v1::{
	AgentState, AgentStateUpdate, ClientKind, FocusEvent, PaneRef, SessionList, SnapshotRequest,
	SubscribeRequest, TmuxSession, command, paf_client::PafClient,
};

const DEFAULT_ADDR: &str = "127.0.0.1:7878";

#[derive(Parser)]
#[command(name = "paf-client", about = "CLI bridge between tmux and the paf daemon")]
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
async fn main() -> Result<()> {
	let cli = Cli::parse();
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
				})
				.await?
				.into_inner();

			// Subscribing means the daemon is up, and it may be up because it just
			// restarted with no idea which sessions exist. Seed it immediately
			// rather than leaving the sidebar wrong until the next hook or timer.
			if let Ok(sessions) = list_sessions() {
				let _ = client
					.report_sessions(SessionList {
						sessions,
						timestamp_ms: now_ms(),
					})
					.await;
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
				.report_sessions(SessionList {
					sessions: list_sessions()?,
					timestamp_ms: now_ms(),
				})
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
	let format = "#{session_name}\t#{window_index}\t#{window_name}\t#{pane_id}";
	let mut cmd = ProcCommand::new("tmux");
	cmd.arg("display-message").arg("-p");
	if let Some(pane) = pane {
		cmd.arg("-t").arg(pane);
	}
	cmd.arg(format);

	let output = cmd.output().context("failed to run tmux")?;
	if !output.status.success() {
		anyhow::bail!("tmux display-message failed: {}", String::from_utf8_lossy(&output.stderr));
	}
	let line = String::from_utf8(output.stdout)?;
	let parts: Vec<&str> = line.trim_end().split('\t').collect();
	if parts.len() != 4 {
		anyhow::bail!("unexpected tmux output: {line:?}");
	}
	Ok(PaneRef {
		session: parts[0].to_string(),
		window: parts[1].parse().unwrap_or(0),
		window_name: parts[2].to_string(),
		pane: parts[3].to_string(),
	})
}

/// Enumerate every tmux session with its window and pane counts.
///
/// Two calls: tmux reports `session_windows` directly but has no per-session pane
/// count, so the panes are listed across all sessions and tallied.
fn list_sessions() -> Result<Vec<TmuxSession>> {
	let output = ProcCommand::new("tmux")
		.args([
			"list-sessions",
			"-F",
			"#{session_name}\t#{session_windows}\t#{session_attached}",
		])
		.output()
		.context("failed to run tmux list-sessions")?;
	if !output.status.success() {
		// No server running means no sessions, which is not an error.
		return Ok(Vec::new());
	}

	let panes = ProcCommand::new("tmux")
		.args(["list-panes", "-a", "-F", "#{session_name}"])
		.output()
		.context("failed to run tmux list-panes")?;
	let mut pane_counts: HashMap<String, u32> = HashMap::new();
	if panes.status.success() {
		for line in String::from_utf8_lossy(&panes.stdout).lines() {
			let name = line.trim();
			if !name.is_empty() {
				*pane_counts.entry(name.to_string()).or_default() += 1;
			}
		}
	}

	let mut sessions = Vec::new();
	for line in String::from_utf8_lossy(&output.stdout).lines() {
		let parts: Vec<&str> = line.split('\t').collect();
		if parts.len() != 3 {
			continue;
		}
		let name = parts[0].to_string();
		sessions.push(TmuxSession {
			windows: parts[1].parse().unwrap_or(0),
			panes: pane_counts.get(&name).copied().unwrap_or(0),
			attached: parts[2] != "0",
			name,
		});
	}
	Ok(sessions)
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
