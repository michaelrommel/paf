use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};

use paf_proto::v1::{
	Agent, AgentState, AgentStateUpdate, Command, FocusEvent, PaneRef, SessionGroup, SessionList,
	Snapshot, TmuxSession,
};
use tokio::sync::{Notify, mpsc};

/// Everything the daemon knows, guarded by a single mutex.
///
/// The map is keyed by tmux pane id, which is unique per tmux server and therefore
/// the natural primary key for an agent.
#[derive(Default)]
pub struct Inner {
	agents: BTreeMap<String, Agent>,
	/// Every tmux session, agent or not, as last reported by the plugin.
	sessions: BTreeMap<String, TmuxSession>,
	focused: Option<PaneRef>,
	subscribers: HashMap<String, mpsc::Sender<Command>>,
}

#[derive(Clone, Default)]
pub struct AppState {
	inner: Arc<Mutex<Inner>>,
	/// Notified whenever something changed that the UI should redraw for.
	pub dirty: Arc<Notify>,
}

impl AppState {
	pub fn new() -> Self {
		Self::default()
	}

	fn touch(&self) {
		self.dirty.notify_waiters();
	}

	/// Apply an update coming from the pi extension.
	pub fn apply_agent_update(&self, update: AgentStateUpdate) {
		let Some(pane_ref) = update.pane_ref else {
			return;
		};
		let key = pane_ref.pane.clone();
		if key.is_empty() {
			return;
		}

		let mut chime = None;
		{
			let mut inner = self.inner.lock().unwrap();
			if update.state == AgentState::Gone as i32 {
				inner.agents.remove(&key);
			} else {
				// An update for the pane that is currently focused is seen immediately.
				let focused_here = inner
					.focused
					.as_ref()
					.is_some_and(|f| f.pane == pane_ref.pane);
				let known = inner.agents.contains_key(&key);
				let entry = inner.agents.entry(key).or_insert_with(|| Agent {
					pane_ref: Some(pane_ref.clone()),
					state: AgentState::Idle as i32,
					label: String::new(),
					agent_kind: String::new(),
					detail: String::new(),
					last_update_ms: 0,
					branch: String::new(),
					worktree: false,
				});
				entry.pane_ref = Some(pane_ref.clone());
				let previous = entry.state;
				// A resync re-announces the agent's own last reported state, which is
				// stale by construction: the agent has no idea the daemon downgraded a
				// DONE to IDLE when the user looked at its pane. So for an agent we
				// already know, a resync refreshes the metadata only. For one we do not
				// know it establishes the state, which is the whole point of it after
				// the daemon has restarted.
				if !(update.resync && known) {
					entry.state = update.state;
				}
				if !update.label.is_empty() {
					entry.label = update.label;
				}
				if !update.agent_kind.is_empty() {
					entry.agent_kind = update.agent_kind;
				}
				entry.detail = update.detail;
				entry.branch = update.branch;
				entry.worktree = update.worktree;
				entry.last_update_ms = update.timestamp_ms;
				// Focusing a pane means its result has been seen. A pending question
				// is different: it stays pending until it is actually answered.
				if focused_here && entry.state == AgentState::Done as i32 {
					entry.state = AgentState::Idle as i32;
				}

				// Notify only on a real transition, and only when the user is not
				// already looking at that pane. A resync is an agent re-announcing
				// itself after the daemon restarted, so it must stay silent.
				if !update.resync && !focused_here {
					let state = entry.state;
					let attention = AgentState::NeedsAttention as i32;
					let done = AgentState::Done as i32;
					if state == attention && previous != attention {
						chime = Some(crate::sound::Chime::Attention);
					} else if state == done && previous != done {
						chime = Some(crate::sound::Chime::Done);
					}
				}
			}
		}
		if let Some(chime) = chime {
			crate::sound::play(chime);
		}
		self.touch();
	}

	/// Apply a focus change coming from the tmux plugin.
	///
	/// This is where `DONE -> IDLE` happens: bringing a pane to the front means the
	/// user has seen whatever the agent produced.
	///
	/// It is also where stale locations heal. tmux is authoritative for where a pane
	/// lives, while an agent only re-reports its own coordinates every so often, so a
	/// focus event is the freshest information available after a session or window
	/// rename.
	///
	/// A blur clears the focus, but only when it refers to the pane we still believe
	/// is focused. tmux emits focus-out for the old pane and focus-in for the new one
	/// without ordering guarantees, so an out-of-order blur must not wipe a focus that
	/// has already moved on.
	pub fn apply_focus(&self, event: FocusEvent) {
		let Some(pane_ref) = event.pane_ref else {
			return;
		};
		{
			let mut inner = self.inner.lock().unwrap();
			if let Some(agent) = inner.agents.get_mut(&pane_ref.pane) {
				agent.pane_ref = Some(pane_ref.clone());
				if !event.blurred && agent.state == AgentState::Done as i32 {
					agent.state = AgentState::Idle as i32;
				}
			}
			if event.blurred {
				if inner
					.focused
					.as_ref()
					.is_some_and(|f| f.pane == pane_ref.pane)
				{
					inner.focused = None;
				}
			} else {
				inner.focused = Some(pane_ref);
			}
		}
		self.touch();
	}

	/// Replace the known tmux sessions.
	///
	/// Sent as a complete list rather than deltas, so a missed hook cannot leave a
	/// session behind that no longer exists.
	pub fn apply_sessions(&self, list: SessionList) {
		{
			let mut inner = self.inner.lock().unwrap();
			inner.sessions = list
				.sessions
				.into_iter()
				.map(|session| (session.name.clone(), session))
				.collect();
		}
		self.touch();
	}

	pub fn snapshot(&self) -> Snapshot {
		let inner = self.inner.lock().unwrap();
		let mut groups: BTreeMap<String, Vec<Agent>> = BTreeMap::new();
		// Every tmux session gets a group, so sessions without agents are visible.
		for name in inner.sessions.keys() {
			groups.entry(name.clone()).or_default();
		}
		// An agent whose session the plugin has not reported still gets one, which
		// keeps agents visible if the session list is stale or missing.
		for agent in inner.agents.values() {
			let session = agent
				.pane_ref
				.as_ref()
				.map(|p| p.session.clone())
				.unwrap_or_default();
			groups.entry(session).or_default().push(agent.clone());
		}
		let sessions = groups
			.into_iter()
			.map(|(session, mut agents)| {
				agents.sort_by_key(|a| {
					let p = a.pane_ref.as_ref();
					(
						p.map(|p| p.window).unwrap_or(0),
						p.map(|p| p.pane.clone()).unwrap_or_default(),
					)
				});
				let meta = inner.sessions.get(&session);
				SessionGroup {
					session,
					agents,
					windows: meta.map(|m| m.windows).unwrap_or(0),
					panes: meta.map(|m| m.panes).unwrap_or(0),
					attached: meta.is_some_and(|m| m.attached),
				}
			})
			.collect();
		Snapshot {
			sessions,
			focused: inner.focused.clone(),
		}
	}

	pub fn add_subscriber(&self, client_id: String, tx: mpsc::Sender<Command>) {
		let mut inner = self.inner.lock().unwrap();
		inner.subscribers.insert(client_id, tx);
	}

	pub fn remove_subscriber(&self, client_id: &str) {
		let mut inner = self.inner.lock().unwrap();
		inner.subscribers.remove(client_id);
	}

	/// Push a command to every subscribed tmux plugin instance.
	pub fn broadcast(&self, command: Command) {
		let senders: Vec<_> = {
			let inner = self.inner.lock().unwrap();
			inner.subscribers.values().cloned().collect()
		};
		tracing::debug!(subscribers = senders.len(), "broadcast");
		for tx in senders {
			let command = command.clone();
			tokio::spawn(async move {
				let _ = tx.send(command).await;
			});
		}
	}
}

pub fn now_ms() -> i64 {
	std::time::SystemTime::now()
		.duration_since(std::time::UNIX_EPOCH)
		.map(|d| d.as_millis() as i64)
		.unwrap_or(0)
}
