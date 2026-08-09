use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, Mutex};

use paf_proto::v1::{
	Agent, AgentState, AgentStateUpdate, Command, FocusEvent, PaneRef, SessionGroup, SessionList,
	Snapshot, TmuxSession,
};
use tokio::sync::{Notify, mpsc};

/// How long a remote host may stay silent before it is dropped.
///
/// A remote reports through an ssh reverse tunnel, and when that tunnel goes away
/// nothing announces it: no `GONE`, no empty session list, just silence. Its agents
/// would otherwise sit in the sidebar forever. The local machine is never pruned
/// this way, because the liveness poll already speaks for it and a missing
/// `paf-client` would empty the whole sidebar.
const HOST_TTL_MS: i64 = 90_000;

/// Identity of an agent.
///
/// A tmux pane id is unique per tmux **server**, and there can be several: one per
/// machine reporting through an ssh tunnel, and more than one on any of them. So the
/// key is (host, socket, pane).
type AgentKey = (String, String, String);

/// Identity of a tmux session, for the same reason.
type SessionKey = (String, String, String);

/// Identity of a tmux server: the machine and the socket on it.
type ServerKey = (String, String);

/// The daemon's own machine is stored as the empty host, so that a purely local
/// setup and a client predating remote support look identical.
///
/// Reporters resolve their own name independently (the plugin through `hostname`,
/// the pi extension through node's `os.hostname()`), so the spellings have to be
/// compared leniently: case and domain must not split one machine into two hosts,
/// one of which owns the tmux sessions and the other the agents. `localhost` is the
/// name a reporter that could not resolve itself sends, and a remote saying that is
/// indistinguishable from the local machine anyway, so it reads as local.
fn norm_host(host: &str) -> String {
	let name = host
		.split('.')
		.next()
		.unwrap_or(host)
		.trim()
		.to_ascii_lowercase();
	let local = paf_proto::host::local();
	let local = local
		.split('.')
		.next()
		.unwrap_or(local)
		.to_ascii_lowercase();
	if name.is_empty() || name == local || name == "localhost" {
		String::new()
	} else {
		name
	}
}

/// Identity of a subscribed tmux plugin.
///
/// Assigned by the daemon rather than taken from the client. `listen.sh` names
/// itself `tmux-$(id -u)`, which is the same string on every machine the same user
/// is logged into, so keying the map on it made a second host silently evict the
/// first and take its place. A client supplied name is a label, never a key.
type SubscriberId = u64;

struct Subscriber {
	/// For the log only, so a human can tell which plugin this is.
	client_id: String,
	host: String,
	socket: String,
	tx: mpsc::Sender<Command>,
}

/// Everything the daemon knows, guarded by a single mutex.
#[derive(Default)]
pub struct Inner {
	agents: BTreeMap<AgentKey, Agent>,
	/// Every tmux session, agent or not, as last reported by the plugin on its host.
	sessions: BTreeMap<SessionKey, TmuxSession>,
	/// Last time each remote host said anything, for the TTL above.
	hosts_seen: HashMap<String, i64>,
	/// How to reach a host that lives inside a pane of another tmux server.
	///
	/// Keyed by the host reached, valued by the doorway pane. See `HostRoute`.
	routes: HashMap<String, PaneRef>,
	/// The focused pane of each tmux server, not one focus for the whole fleet.
	///
	/// Every server reports focus for its own panes, and in the nested layout two of
	/// them are focused at once: the local doorway pane, and the pane inside it. One
	/// slot made those two race, so the highlight flickered between them. See
	/// `Inner::frontmost` for which of them the user is actually looking at.
	focused: HashMap<ServerKey, PaneRef>,
	subscribers: HashMap<SubscriberId, Subscriber>,
	next_subscriber: SubscriberId,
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
		let Some(mut pane_ref) = update.pane_ref else {
			return;
		};
		pane_ref.host = norm_host(&pane_ref.host);
		if pane_ref.pane.is_empty() {
			return;
		}
		let key = (
			pane_ref.host.clone(),
			pane_ref.socket.clone(),
			pane_ref.pane.clone(),
		);

		let mut chime = None;
		{
			let mut inner = self.inner.lock().unwrap();
			inner.mark_seen(&pane_ref.host);
			if update.state == AgentState::Gone as i32 {
				inner.agents.remove(&key);
			} else {
				// An update for the pane the user is actually looking at is seen
				// immediately. Only the frontmost pane counts: a remote agent whose
				// pane is focused inside an ssh session you are not currently looking
				// at is not being watched, and must still chime.
				let focused_here = inner.frontmost().is_some_and(|f| same_pane(&f, &pane_ref));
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
	/// A blur clears the focus of its own server, and only when it refers to the pane
	/// that server still believes is focused. tmux emits focus-out for the old pane
	/// and focus-in for the new one without ordering guarantees, so an out-of-order
	/// blur must not wipe a focus that has already moved on.
	pub fn apply_focus(&self, event: FocusEvent) {
		let Some(mut pane_ref) = event.pane_ref else {
			return;
		};
		pane_ref.host = norm_host(&pane_ref.host);
		{
			let mut inner = self.inner.lock().unwrap();
			inner.mark_seen(&pane_ref.host);
			let server = (pane_ref.host.clone(), pane_ref.socket.clone());
			let key = (
				pane_ref.host.clone(),
				pane_ref.socket.clone(),
				pane_ref.pane.clone(),
			);
			if let Some(agent) = inner.agents.get_mut(&key) {
				agent.pane_ref = Some(pane_ref.clone());
			}
			if event.blurred {
				if inner
					.focused
					.get(&server)
					.is_some_and(|f| same_pane(f, &pane_ref))
				{
					inner.focused.remove(&server);
				}
			} else {
				inner.focused.insert(server, pane_ref);
			}
			// Whatever ended up in front has been seen. Recomputed rather than keyed
			// off this event, because entering a doorway pane makes the pane nested
			// inside it frontmost without that inner server reporting anything new.
			if let Some(front) = inner.frontmost() {
				let key = (front.host.clone(), front.socket.clone(), front.pane.clone());
				if let Some(agent) = inner.agents.get_mut(&key)
					&& agent.state == AgentState::Done as i32
				{
					agent.state = AgentState::Idle as i32;
				}
			}
		}
		self.touch();
	}

	/// Replace the known tmux sessions of one host and reap its dead agents.
	///
	/// Sent as a complete list rather than deltas, so a missed hook cannot leave a
	/// session behind that no longer exists.
	///
	/// The pane ids are what makes this authoritative for agents too. An agent
	/// normally reports `GONE` itself and the `pane-exited` hook is the backstop, but
	/// neither survives tmux closing its last session: tmux kills the backgrounded
	/// hook jobs as it tears the server down, so nothing is ever reported and the
	/// dead agent used to sit in the sidebar forever. tmux is authoritative for which
	/// panes exist, so anything not in the list is gone.
	///
	/// An empty pane list next to a non empty session list means the sender does not
	/// know rather than "nothing is alive", and reaps nothing. Both empty is the
	/// honest answer of a machine with no tmux server, and empties the sidebar.
	///
	/// Everything here is scoped to `list.host`. Each tmux server only knows its own
	/// panes, so a report from one host must never reap or replace another's.
	/// Everything here is scoped to `list.host` **and** `list.socket`. Each tmux
	/// server only knows its own panes, so a report from one must never reap or
	/// replace another's, whether that other is on a different machine or merely on a
	/// different socket of the same one.
	///
	/// The exception is the whole-machine wipe: an empty socket next to an empty
	/// session list means the sender found no tmux server at all, and clears the host.
	/// `paf-client` only sends that when it is speaking for the default socket, so a
	/// process orphaned by a dead server cannot trigger it.
	pub fn apply_sessions(&self, list: SessionList) {
		let host = norm_host(&list.host);
		let socket = list.socket.clone();
		// No socket and no sessions is the honest answer of a machine with no tmux
		// server, and is what finally empties the sidebar.
		let whole_host = socket.is_empty() && list.sessions.is_empty();
		let scope_matches = |h: &String, s: &String| *h == host && (whole_host || *s == socket);
		{
			let mut inner = self.inner.lock().unwrap();
			inner.mark_seen(&host);
			let reap = !list.live_panes.is_empty() || list.sessions.is_empty();
			if reap {
				let live: HashSet<&str> = list.live_panes.iter().map(String::as_str).collect();
				inner
					.agents
					.retain(|(h, s, pane), _| !scope_matches(h, s) || live.contains(pane.as_str()));
				// A focus on a pane that no longer exists would keep highlighting a
				// row that is not there and keep suppressing chimes for its session.
				inner.focused.retain(|_, f| {
					!scope_matches(&f.host, &f.socket) || live.contains(f.pane.as_str())
				});
			}
			inner.sessions.retain(|(h, s, _), _| !scope_matches(h, s));
			// Routes are declared by the server whose panes they are, so that server's
			// report replaces them wholesale. Unsetting `@paf-host` when the ssh exits
			// therefore removes the route on the next report, within 5 seconds.
			inner.routes.retain(|_, via| {
				!(norm_host(&via.host) == host && (whole_host || via.socket == socket))
			});
			for route in list.routes {
				let Some(mut via) = route.pane_ref else {
					continue;
				};
				via.host = norm_host(&via.host);
				let target = norm_host(&route.host);
				// A doorway to the machine it already lives on is a loop, not a route.
				if target != via.host {
					tracing::debug!(
						%target,
						via_session = %via.session,
						via_window = via.window,
						via_pane = %via.pane,
						"doorway declared"
					);
					inner.routes.insert(target, via);
				}
			}
			let attached_anywhere = list.sessions.iter().any(|s| s.attached);
			for session in list.sessions {
				inner.sessions.insert(
					(host.clone(), socket.clone(), session.name.clone()),
					session,
				);
			}
			// A detached tmux server emits no focus events at all, so whatever pane was
			// focused when the last client left would stay focused forever, silently
			// suppressing the chime for every agent on that host. Detaching is the
			// normal way into the remote workflow, where the local tmux keeps running
			// with agents in it, so this is not an edge case.
			if !attached_anywhere {
				inner
					.focused
					.retain(|_, f| !scope_matches(&f.host, &f.socket));
			}
		}
		self.touch();
	}

	pub fn snapshot(&self) -> Snapshot {
		let mut inner = self.inner.lock().unwrap();
		inner.prune_stale_hosts();
		// A tmux server is reachable when it has an attached client: switching to one
		// of its sessions can actually put it in front of the user. A server whose
		// sessions are all detached still runs agents and still chimes, it just cannot
		// be switched to until it is attached again. This is per server rather than per
		// machine, because `switch-client` cannot cross from one socket to another.
		let reachable: HashSet<ServerKey> = inner
			.sessions
			.iter()
			.filter(|(_, meta)| meta.attached)
			.map(|((host, socket, _), _)| (host.clone(), socket.clone()))
			.collect();

		let mut groups: BTreeMap<SessionKey, Vec<Agent>> = BTreeMap::new();
		let gateways = if show_gateways() {
			HashSet::new()
		} else {
			inner.gateway_sessions()
		};
		// Every tmux session gets a group, so sessions without agents are visible.
		for key in inner.sessions.keys() {
			groups.entry(key.clone()).or_default();
		}
		// An agent whose session the plugin has not reported still gets one, which
		// keeps agents visible if the session list is stale or missing.
		for (key, agent) in &inner.agents {
			let session = agent
				.pane_ref
				.as_ref()
				.map(|p| p.session.clone())
				.unwrap_or_default();
			groups
				.entry((key.0.clone(), key.1.clone(), session))
				.or_default()
				.push(agent.clone());
		}
		let mut sessions: Vec<SessionGroup> = groups
			.into_iter()
			// A session that exists only to hold ssh doorways is plumbing, not a place
			// work happens, and its contents are already on show as the remote host's
			// own group.
			.filter(|(key, agents)| !(agents.is_empty() && gateways.contains(key)))
			.map(|((host, socket, session), mut agents)| {
				agents.sort_by_key(|a| {
					let p = a.pane_ref.as_ref();
					(
						p.map(|p| p.window).unwrap_or(0),
						p.map(|p| p.pane.clone()).unwrap_or_default(),
					)
				});
				let meta = inner
					.sessions
					.get(&(host.clone(), socket.clone(), session.clone()));
				SessionGroup {
					session,
					reachable: reachable.contains(&(host.clone(), socket.clone())),
					host,
					socket,
					agents,
					windows: meta.map(|m| m.windows).unwrap_or(0),
					panes: meta.map(|m| m.panes).unwrap_or(0),
					attached: meta.is_some_and(|m| m.attached),
				}
			})
			.collect();
		// Reachable servers first, so the machine the user is actually sitting in front
		// of is at the top. Sorting on attachment rather than on "is it remote" means
		// the order follows the user: detaching the remote and coming home flips it
		// back without anything being configured. The map iteration already ordered
		// by (host, socket, session), and the sort is stable, so hosts stay contiguous.
		sessions.sort_by_key(|group| !group.reachable);

		Snapshot {
			sessions,
			focused: inner.frontmost(),
		}
	}

	/// Register a tmux plugin and return the handle used to drop it again.
	/// Bring an agent or a session to the front, following a route if one is needed.
	///
	/// In the nested layout the remote tmux lives *inside* a pane of the local one, so
	/// telling the remote server to switch is not enough: it does so out of sight,
	/// behind whichever local window the user is actually looking at. When a route to
	/// the target host is known, the doorway pane is raised first.
	///
	/// The two hops go to different tmux servers and are independent, so nothing is
	/// serialised; the local hop is merely sent first because that is the order the
	/// user perceives.
	///
	/// Without a route this degrades to exactly the previous behaviour, which is right
	/// for the layout where the remote replaces the local tmux rather than nesting
	/// inside it.
	pub fn switch_to(&self, target: PaneRef) {
		let via = {
			let inner = self.inner.lock().unwrap();
			inner.routes.get(&norm_host(&target.host)).cloned()
		};
		if let Some(via) = via {
			tracing::debug!(
				host = %target.host,
				via_session = %via.session,
				via_pane = %via.pane,
				"switching through a doorway pane"
			);
			let (host, socket) = (via.host.clone(), via.socket.clone());
			self.send_to_server(&host, &socket, switch_command(via));
		}
		let (host, socket) = (target.host.clone(), target.socket.clone());
		self.send_to_server(&host, &socket, switch_command(target));
	}

	/// The doorway pane for a host, if one has been declared.
	#[cfg(test)]
	pub fn route_to(&self, host: &str) -> Option<PaneRef> {
		let inner = self.inner.lock().unwrap();
		inner.routes.get(&norm_host(host)).cloned()
	}

	pub fn add_subscriber(
		&self,
		client_id: String,
		host: String,
		socket: String,
		tx: mpsc::Sender<Command>,
	) -> SubscriberId {
		let mut inner = self.inner.lock().unwrap();
		let id = inner.next_subscriber;
		inner.next_subscriber += 1;
		let host = norm_host(&host);
		tracing::info!(%client_id, %host, %socket, "subscriber joined");
		inner.subscribers.insert(
			id,
			Subscriber {
				client_id,
				host,
				socket,
				tx,
			},
		);
		id
	}

	pub fn remove_subscriber(&self, id: SubscriberId) {
		let mut inner = self.inner.lock().unwrap();
		if let Some(gone) = inner.subscribers.remove(&id) {
			tracing::info!(client_id = %gone.client_id, host = %gone.host, "subscriber gone");
		}
	}

	/// Push a command to the tmux plugin instances driving one tmux server.
	///
	/// Every subscriber used to get every command, which was harmless with a single
	/// tmux server and wrong with two: the remote plugin would try to `switch-client`
	/// to a session that only exists locally, and land on whatever tmux picked
	/// instead. The socket narrows it the rest of the way, since `switch-client`
	/// cannot cross sockets either.
	///
	/// An empty target socket matches every server on the host, which is what a
	/// pre-socket client sends.
	pub fn send_to_server(&self, host: &str, socket: &str, command: Command) {
		let host = norm_host(host);
		let senders: Vec<_> = {
			let inner = self.inner.lock().unwrap();
			inner
				.subscribers
				.values()
				.filter(|s| s.host == host && (socket.is_empty() || s.socket == socket))
				.map(|s| s.tx.clone())
				.collect()
		};
		tracing::debug!(%host, %socket, subscribers = senders.len(), "send");
		for tx in senders {
			let command = command.clone();
			tokio::spawn(async move {
				let _ = tx.send(command).await;
			});
		}
	}
}

/// Two pane refs name the same pane only when they agree on the host too. tmux
/// pane ids restart at `%0` on every server, so `%1` locally and `%1` on the remote
/// are different panes that happen to share a name.
fn same_pane(a: &PaneRef, b: &PaneRef) -> bool {
	a.pane == b.pane && a.host == b.host && a.socket == b.socket
}

fn switch_command(pane_ref: PaneRef) -> Command {
	Command {
		command: Some(paf_proto::v1::command::Command::SwitchTo(
			paf_proto::v1::SwitchTo {
				pane_ref: Some(pane_ref),
				focus_wezterm: true,
			},
		)),
	}
}

/// How deep the doorway chain is followed before giving up, so that a cyclic
/// `@paf-host` declaration cannot spin.
const MAX_NESTING: usize = 4;

/// Whether to keep gateway sessions on show. Off by default; see
/// `Inner::gateway_sessions`.
fn show_gateways() -> bool {
	std::env::var("PAF_SHOW_GATEWAYS")
		.map(|value| !matches!(value.trim(), "" | "0" | "off" | "false"))
		.unwrap_or(false)
}

impl Inner {
	/// Sessions that exist only to hold doorways to other machines.
	///
	/// The nested layout needs somewhere to run the ssh, and that session is
	/// plumbing: nothing happens in it, and what is behind it is already on show as
	/// the remote host's own group. Listing it is clutter.
	///
	/// Derived rather than declared, so it cannot strand anything:
	///
	/// - **every** window must be a doorway. Add an ordinary window and the session
	///   comes back with nothing reconfigured. Several doorways to several machines
	///   still count as plumbing, which is the one-gateway-many-remotes layout.
	/// - it must hold no agents. An agent is never hidden, whatever else is true.
	/// - the hosts behind those doorways must currently be reporting. So when a
	///   tunnel dies and the remote is pruned, its group disappears and the way back
	///   to it reappears in the same breath. That also covers `@paf-host` left set by
	///   hand after the ssh exited, which no wrapper can clean up.
	fn gateway_sessions(&self) -> HashSet<SessionKey> {
		let mut doorways: HashMap<SessionKey, (HashSet<u32>, bool)> = HashMap::new();
		for (target, via) in &self.routes {
			let key = (via.host.clone(), via.socket.clone(), via.session.clone());
			let live = self.hosts_seen.contains_key(target);
			let entry = doorways.entry(key).or_insert((HashSet::new(), true));
			entry.0.insert(via.window);
			entry.1 &= live;
		}
		doorways
			.into_iter()
			.filter(|(_, (_, live))| *live)
			.filter(|(key, (windows, _))| {
				// Unreported sessions have no window count to compare against, and
				// guessing would hide something we know nothing about.
				self.sessions
					.get(key)
					.is_some_and(|meta| meta.windows as usize == windows.len())
			})
			.map(|(key, _)| key)
			.collect()
	}

	/// The pane the user is actually looking at.
	///
	/// Several tmux servers can report a focused pane at once, and in the nested
	/// layout that is the normal case rather than a race: the outer tmux focuses the
	/// pane holding the ssh, and forwards focus reporting into it, so the tmux running
	/// inside focuses one of its own panes too. Both are true. The innermost is the
	/// one in front.
	///
	/// So the chain is followed from this machine outward: take the pane focused on a
	/// local tmux server, and while that pane is a declared doorway to another host,
	/// step into whatever that host has focused.
	///
	/// With no local tmux focused at all, there is nothing to start from. That is the
	/// swap layout, where the local server is detached and only the remote reports, so
	/// a single claimant is unambiguous and anything else is a guess not worth making.
	fn frontmost(&self) -> Option<PaneRef> {
		let local = self
			.focused
			.iter()
			.find(|((host, _), _)| host.is_empty())
			.map(|(_, pane)| pane.clone());
		let Some(mut current) = local else {
			return match self.focused.len() {
				1 => self.focused.values().next().cloned(),
				_ => None,
			};
		};
		for _ in 0..MAX_NESTING {
			let Some(target) = self
				.routes
				.iter()
				.find(|(_, via)| same_pane(via, &current))
				.map(|(host, _)| host.clone())
			else {
				break;
			};
			let Some(inside) = self
				.focused
				.iter()
				.find(|((host, _), _)| *host == target)
				.map(|(_, pane)| pane.clone())
			else {
				break;
			};
			current = inside;
		}
		Some(current)
	}

	fn mark_seen(&mut self, host: &str) {
		if !host.is_empty() {
			self.hosts_seen.insert(host.to_string(), now_ms());
		}
	}

	/// Forget a remote host that has stopped reporting, for example because its ssh
	/// tunnel died. Only remote hosts: see `HOST_TTL_MS`.
	fn prune_stale_hosts(&mut self) {
		let now = now_ms();
		let stale: Vec<String> = self
			.hosts_seen
			.iter()
			.filter(|(_, seen)| now - **seen > HOST_TTL_MS)
			.map(|(host, _)| host.clone())
			.collect();
		for host in stale {
			tracing::info!(%host, "host went silent, dropping its agents");
			self.hosts_seen.remove(&host);
			self.agents.retain(|(h, _, _), _| *h != host);
			self.sessions.retain(|(h, _, _), _| *h != host);
			self.focused.retain(|(h, _), _| *h != host);
		}
	}
}

pub fn now_ms() -> i64 {
	std::time::SystemTime::now()
		.duration_since(std::time::UNIX_EPOCH)
		.map(|d| d.as_millis() as i64)
		.unwrap_or(0)
}

#[cfg(test)]
mod tests {
	use super::*;
	use paf_proto::v1::HostRoute;

	/// The socket every helper uses unless a test cares about a second server.
	const SOCK: &str = "/tmp/tmux-1000/default";

	fn pane_ref(session: &str, pane: &str) -> PaneRef {
		host_pane_ref("", session, pane)
	}

	fn host_pane_ref(host: &str, session: &str, pane: &str) -> PaneRef {
		server_pane_ref(host, SOCK, session, pane)
	}

	fn server_pane_ref(host: &str, socket: &str, session: &str, pane: &str) -> PaneRef {
		PaneRef {
			session: session.to_string(),
			window: 0,
			window_name: "zsh".to_string(),
			pane: pane.to_string(),
			host: host.to_string(),
			socket: socket.to_string(),
		}
	}

	fn agent(state: &AppState, session: &str, pane: &str) {
		host_agent(state, "", session, pane);
	}

	fn host_agent(state: &AppState, host: &str, session: &str, pane: &str) {
		server_agent(state, host, SOCK, session, pane);
	}

	fn server_agent(state: &AppState, host: &str, socket: &str, session: &str, pane: &str) {
		state.apply_agent_update(AgentStateUpdate {
			pane_ref: Some(server_pane_ref(host, socket, session, pane)),
			state: AgentState::Idle as i32,
			label: pane.to_string(),
			agent_kind: "pi".to_string(),
			..Default::default()
		});
	}

	fn sessions(names: &[&str], live: &[&str]) -> SessionList {
		// An empty list carries no socket: that is the shape paf-client sends when it
		// finds no tmux server at all, and the only shape that clears a whole host.
		let socket = if names.is_empty() { "" } else { SOCK };
		server_sessions("", socket, names, live, true)
	}

	fn host_sessions(host: &str, names: &[&str], live: &[&str], attached: bool) -> SessionList {
		server_sessions(host, SOCK, names, live, attached)
	}

	fn server_sessions(
		host: &str,
		socket: &str,
		names: &[&str],
		live: &[&str],
		attached: bool,
	) -> SessionList {
		SessionList {
			sessions: names
				.iter()
				.map(|name| TmuxSession {
					name: (*name).to_string(),
					windows: 1,
					panes: 1,
					attached,
				})
				.collect(),
			timestamp_ms: 0,
			host: host.to_string(),
			socket: socket.to_string(),
			live_panes: live.iter().map(|p| (*p).to_string()).collect(),
			routes: Vec::new(),
		}
	}

	/// A session report that also declares a doorway pane to `via_host`.
	fn sessions_with_route(via_host: &str, gateway: PaneRef) -> SessionList {
		let mut list = host_sessions("", &["remote"], &["%7"], true);
		list.routes = vec![HostRoute {
			host: via_host.to_string(),
			pane_ref: Some(gateway),
		}];
		list
	}

	fn agent_panes(state: &AppState) -> Vec<String> {
		state
			.snapshot()
			.sessions
			.into_iter()
			.flat_map(|group| group.agents)
			.filter_map(|a| a.pane_ref.map(|p| p.pane))
			.collect()
	}

	/// A pane that tmux no longer lists is gone, whether or not anyone reported it.
	#[test]
	fn reaps_agents_whose_pane_is_gone() {
		let state = AppState::new();
		agent(&state, "alpha", "%1");
		agent(&state, "beta", "%2");

		state.apply_sessions(sessions(&["alpha", "beta"], &["%1"]));

		assert_eq!(agent_panes(&state), vec!["%1".to_string()]);
	}

	/// The case that started this: tmux kills its hook jobs while closing the last
	/// session, so nothing reports GONE and the empty list is the only signal.
	#[test]
	fn empty_list_clears_everything() {
		let state = AppState::new();
		agent(&state, "alpha", "%1");
		state.apply_focus(FocusEvent {
			pane_ref: Some(pane_ref("alpha", "%1")),
			timestamp_ms: 0,
			blurred: false,
		});

		state.apply_sessions(sessions(&[], &[]));

		let snapshot = state.snapshot();
		assert!(snapshot.sessions.is_empty());
		assert!(snapshot.focused.is_none());
	}

	/// A sender that reports sessions but no panes does not know which panes are
	/// alive, and must not be read as "all of them died".
	#[test]
	fn sessions_without_panes_reap_nothing() {
		let state = AppState::new();
		agent(&state, "alpha", "%1");

		state.apply_sessions(sessions(&["alpha"], &[]));

		assert_eq!(agent_panes(&state), vec!["%1".to_string()]);
	}

	/// Pane ids restart at %0 on every tmux server, so the same id on two hosts is
	/// two different agents and neither report may reap the other.
	#[test]
	fn hosts_do_not_reap_each_other() {
		let state = AppState::new();
		agent(&state, "alpha", "%1");
		host_agent(&state, "remote", "beta", "%1");

		state.apply_sessions(host_sessions("remote", &["beta"], &["%1"], true));
		state.apply_sessions(sessions(&["alpha"], &["%1"]));

		assert_eq!(
			agent_panes(&state),
			vec!["%1".to_string(), "%1".to_string()]
		);

		// The remote tmux server goes away entirely. The local agent survives.
		state.apply_sessions(host_sessions("remote", &[], &[], false));
		let hosts: Vec<String> = state
			.snapshot()
			.sessions
			.into_iter()
			.map(|g| g.host)
			.collect();
		assert_eq!(hosts, vec![String::new()]);
	}

	/// Attached hosts sort above detached ones, whether they are remote or not.
	#[test]
	fn reachable_hosts_come_first() {
		let state = AppState::new();
		state.apply_sessions(host_sessions("", &["alpha"], &["%1"], false));
		state.apply_sessions(host_sessions("remote", &["beta"], &["%1"], true));

		let groups = state.snapshot().sessions;
		assert_eq!(groups[0].host, "remote");
		assert!(groups[0].reachable);
		assert_eq!(groups[1].host, "");
		assert!(!groups[1].reachable);
	}

	/// A detached tmux server emits no focus events, so a focus left over from before
	/// the detach would suppress every chime on that host.
	#[test]
	fn detaching_clears_the_focus() {
		let state = AppState::new();
		agent(&state, "alpha", "%1");
		state.apply_focus(FocusEvent {
			pane_ref: Some(pane_ref("alpha", "%1")),
			timestamp_ms: 0,
			blurred: false,
		});
		assert!(state.snapshot().focused.is_some());

		state.apply_sessions(host_sessions("", &["alpha"], &["%1"], false));

		assert!(state.snapshot().focused.is_none());
	}

	/// The plugin and the pi extension resolve the machine's name separately, and a
	/// disagreement over case, domain or a failed lookup used to split one machine
	/// into a "localhost" group holding the tmux sessions and a phantom detached
	/// group holding the agents.
	#[test]
	fn one_machine_never_splits_into_two_hosts() {
		let state = AppState::new();
		state.apply_sessions(host_sessions("localhost", &["paf"], &["%1"], true));
		host_agent(
			&state,
			&paf_proto::host::local().to_uppercase(),
			"paf",
			"%1",
		);

		let groups = state.snapshot().sessions;
		assert_eq!(groups.len(), 1);
		assert_eq!(groups[0].host, "");
		assert_eq!(groups[0].agents.len(), 1);
		assert!(groups[0].reachable);
	}

	fn ping() -> Command {
		Command {
			command: Some(paf_proto::v1::command::Command::Ping(paf_proto::v1::Ping {
				timestamp_ms: 0,
			})),
		}
	}

	/// Both tmux plugins name themselves `tmux-$(id -u)`, and the same user has the
	/// same uid on both machines. Keying the subscriber map on that made the second
	/// host evict the first, so a SwitchTo for the remote reached nobody and clicking
	/// a remote agent did nothing at all.
	#[tokio::test]
	async fn a_second_host_does_not_evict_the_first() {
		let state = AppState::new();
		let (local_tx, mut local_rx) = mpsc::channel(4);
		let (remote_tx, mut remote_rx) = mpsc::channel(4);
		state.add_subscriber(
			"tmux-1000".to_string(),
			String::new(),
			SOCK.to_string(),
			local_tx,
		);
		state.add_subscriber(
			"tmux-1000".to_string(),
			"rosella".to_string(),
			SOCK.to_string(),
			remote_tx,
		);

		state.send_to_server("rosella", SOCK, ping());
		assert!(remote_rx.recv().await.is_some(), "remote got nothing");
		assert!(
			local_rx.try_recv().is_err(),
			"local should not have been told"
		);

		state.send_to_server("", SOCK, ping());
		assert!(local_rx.recv().await.is_some(), "local got nothing");
		assert!(
			remote_rx.try_recv().is_err(),
			"remote should not have been told"
		);
	}

	/// Dropping one subscriber must not drop the other one sharing its client id.
	#[tokio::test]
	async fn removing_one_subscriber_leaves_the_other() {
		let state = AppState::new();
		let (local_tx, local_rx) = mpsc::channel(4);
		let (remote_tx, mut remote_rx) = mpsc::channel(4);
		let local = state.add_subscriber(
			"tmux-1000".to_string(),
			String::new(),
			SOCK.to_string(),
			local_tx,
		);
		state.add_subscriber(
			"tmux-1000".to_string(),
			"rosella".to_string(),
			SOCK.to_string(),
			remote_tx,
		);

		drop(local_rx);
		state.remove_subscriber(local);

		state.send_to_server("rosella", SOCK, ping());
		assert!(
			remote_rx.recv().await.is_some(),
			"remote was collateral damage"
		);
	}

	/// The bug that ate the local sidebar every 30 seconds: a process orphaned by a
	/// dead tmux server reported an empty list for its host, and the daemon believed
	/// it on behalf of a machine that was running a perfectly healthy other server.
	#[test]
	fn a_dead_server_cannot_wipe_a_live_one() {
		const LIVE: &str = "/tmp/tmux-1000/default";
		const DEAD: &str = "/tmp/tmux-1000/scratch";
		let state = AppState::new();
		server_agent(&state, "", LIVE, "paf", "%1");
		state.apply_sessions(server_sessions("", LIVE, &["paf"], &["%1"], true));

		// The orphan speaks, naming its own socket. It must be ignored entirely.
		state.apply_sessions(server_sessions("", DEAD, &[], &[], false));

		let snapshot = state.snapshot();
		assert_eq!(snapshot.sessions.len(), 1, "{:?}", snapshot.sessions);
		assert_eq!(snapshot.sessions[0].session, "paf");
		assert_eq!(agent_panes(&state), vec!["%1".to_string()]);
	}

	/// Two tmux servers on one machine each have a %1, and they are different panes.
	#[test]
	fn pane_ids_do_not_collide_across_sockets() {
		let state = AppState::new();
		server_agent(&state, "", "/tmp/a", "alpha", "%1");
		server_agent(&state, "", "/tmp/b", "beta", "%1");
		assert_eq!(agent_panes(&state).len(), 2);

		// Server a reaps its own %1 only.
		state.apply_sessions(server_sessions("", "/tmp/a", &["alpha"], &["%9"], true));
		let left: Vec<String> = state
			.snapshot()
			.sessions
			.into_iter()
			.flat_map(|g| g.agents)
			.filter_map(|a| a.pane_ref.map(|p| p.socket))
			.collect();
		assert_eq!(left, vec!["/tmp/b".to_string()]);
	}

	fn switched_pane(cmd: &Command) -> PaneRef {
		match cmd.command.as_ref().unwrap() {
			paf_proto::v1::command::Command::SwitchTo(s) => s.pane_ref.clone().unwrap(),
			other => panic!("expected SwitchTo, got {other:?}"),
		}
	}

	/// The nested layout: the remote tmux runs inside a local pane. Switching to a
	/// remote agent has to raise that pane too, or the remote switches out of sight
	/// behind whichever local window the user is looking at.
	#[tokio::test]
	async fn a_remote_switch_raises_the_doorway_pane_first() {
		let state = AppState::new();
		let (local_tx, mut local_rx) = mpsc::channel(4);
		let (remote_tx, mut remote_rx) = mpsc::channel(4);
		state.add_subscriber("l".into(), String::new(), SOCK.into(), local_tx);
		state.add_subscriber("r".into(), "rosella".into(), "/tmp/r".into(), remote_tx);

		let gateway = server_pane_ref("", SOCK, "remote", "%7");
		state.apply_sessions(sessions_with_route("rosella", gateway));
		assert_eq!(state.route_to("rosella").map(|p| p.pane), Some("%7".into()));

		state.switch_to(server_pane_ref("rosella", "/tmp/r", "pesh", "%1"));

		let local = switched_pane(&local_rx.recv().await.expect("local got nothing"));
		assert_eq!(local.pane, "%7", "local hop must name the doorway");
		assert_eq!(local.session, "remote");
		let remote = switched_pane(&remote_rx.recv().await.expect("remote got nothing"));
		assert_eq!(remote.pane, "%1");
		assert_eq!(remote.session, "pesh");
	}

	/// Without a declared doorway nothing changes: the remote is switched and the
	/// local tmux is left alone, which is right when the remote replaced it.
	#[tokio::test]
	async fn no_route_means_no_local_hop() {
		let state = AppState::new();
		let (local_tx, mut local_rx) = mpsc::channel(4);
		let (remote_tx, mut remote_rx) = mpsc::channel(4);
		state.add_subscriber("l".into(), String::new(), SOCK.into(), local_tx);
		state.add_subscriber("r".into(), "rosella".into(), "/tmp/r".into(), remote_tx);

		state.switch_to(server_pane_ref("rosella", "/tmp/r", "pesh", "%1"));

		assert!(remote_rx.recv().await.is_some());
		assert!(local_rx.try_recv().is_err(), "local should not have moved");
	}

	/// Unsetting @paf-host when the ssh exits must retire the route, so the sidebar
	/// stops sending people to a doorway that no longer leads anywhere.
	#[test]
	fn a_report_without_routes_retires_them() {
		let state = AppState::new();
		let gateway = server_pane_ref("", SOCK, "remote", "%7");
		state.apply_sessions(sessions_with_route("rosella", gateway));
		assert!(state.route_to("rosella").is_some());

		state.apply_sessions(host_sessions("", &["remote"], &["%7"], true));

		assert!(state.route_to("rosella").is_none());
	}

	fn focus(state: &AppState, pane_ref: PaneRef) {
		state.apply_focus(FocusEvent {
			pane_ref: Some(pane_ref),
			timestamp_ms: 0,
			blurred: false,
		});
	}

	fn blur(state: &AppState, pane_ref: PaneRef) {
		state.apply_focus(FocusEvent {
			pane_ref: Some(pane_ref),
			timestamp_ms: 0,
			blurred: true,
		});
	}

	/// A local tmux with an ssh in %7 and a remote tmux attached inside it. Both
	/// servers report a focused pane, which is the truth, not a race.
	fn nested() -> (AppState, PaneRef, PaneRef, PaneRef) {
		let state = AppState::new();
		let doorway = server_pane_ref("", SOCK, "remote", "%7");
		let plain = server_pane_ref("", SOCK, "paf", "%2");
		let inside = server_pane_ref("rosella", "/tmp/r", "pesh", "%1");
		state.apply_sessions(sessions_with_route("rosella", doorway.clone()));
		(state, doorway, plain, inside)
	}

	/// Looking at the ssh pane means looking at whatever is inside it.
	#[test]
	fn focus_follows_the_nesting_inward() {
		let (state, doorway, _plain, inside) = nested();
		focus(&state, inside.clone());
		focus(&state, doorway);

		let front = state.snapshot().focused.expect("nothing in front");
		assert!(
			same_pane(&front, &inside),
			"expected the nested pane, got {front:?}"
		);
	}

	/// And looking at an ordinary local window means you are not looking at the
	/// remote, even though its tmux still reports a focused pane of its own. One slot
	/// made these two race, which is what the highlight flickering was.
	#[test]
	fn a_plain_local_window_is_not_the_remote() {
		// tmux gives no ordering guarantee between the two servers' events, and with
		// one slot the last to arrive won. That is what the flickering was, so the
		// answer has to be the same whichever order they turn up in.
		for remote_last in [false, true] {
			let (state, _doorway, plain, inside) = nested();
			if remote_last {
				focus(&state, plain.clone());
				focus(&state, inside.clone());
			} else {
				focus(&state, inside.clone());
				focus(&state, plain.clone());
			}

			let front = state.snapshot().focused.expect("nothing in front");
			assert!(
				same_pane(&front, &plain),
				"remote_last={remote_last}: expected the local pane, got {front:?}"
			);
		}
	}

	/// A blur from one server must not clear another's focus. Both fire when moving
	/// between local windows, in no guaranteed order.
	#[test]
	fn a_blur_only_clears_its_own_server() {
		let (state, doorway, _plain, inside) = nested();
		focus(&state, inside.clone());
		focus(&state, doorway.clone());
		blur(&state, doorway);

		// The remote is still focused inside its own tmux, and is now the only
		// claimant, so it is what the user was last seen looking at.
		let front = state
			.snapshot()
			.focused
			.expect("the remote focus was collateral damage");
		assert!(same_pane(&front, &inside), "got {front:?}");
	}

	/// An agent finishing behind a doorway you are not looking through has not been
	/// seen, so it must stay DONE and be allowed to chime.
	#[test]
	fn a_remote_agent_is_not_seen_from_a_local_window() {
		for remote_last in [false, true] {
			let (state, _doorway, plain, inside) = nested();
			server_agent(&state, "rosella", "/tmp/r", "pesh", "%1");
			if remote_last {
				focus(&state, plain.clone());
				focus(&state, inside.clone());
			} else {
				focus(&state, inside.clone());
				focus(&state, plain.clone());
			}

			state.apply_agent_update(AgentStateUpdate {
				pane_ref: Some(server_pane_ref("rosella", "/tmp/r", "pesh", "%1")),
				state: AgentState::Done as i32,
				..Default::default()
			});

			let done = state
				.snapshot()
				.sessions
				.into_iter()
				.flat_map(|g| g.agents)
				.any(|a| a.state == AgentState::Done as i32);
			assert!(
				done,
				"remote_last={remote_last}: an agent behind a closed doorway must stay unread"
			);
		}
	}

	/// Stepping into the doorway marks it seen, even though the inner tmux reported
	/// nothing new: its pane was focused all along.
	#[test]
	fn stepping_through_the_doorway_marks_it_seen() {
		let (state, doorway, plain, inside) = nested();
		server_agent(&state, "rosella", "/tmp/r", "pesh", "%1");
		focus(&state, inside);
		focus(&state, plain);
		state.apply_agent_update(AgentStateUpdate {
			pane_ref: Some(server_pane_ref("rosella", "/tmp/r", "pesh", "%1")),
			state: AgentState::Done as i32,
			..Default::default()
		});

		focus(&state, doorway);

		let states: Vec<i32> = state
			.snapshot()
			.sessions
			.into_iter()
			.flat_map(|g| g.agents)
			.map(|a| a.state)
			.collect();
		assert_eq!(states, vec![AgentState::Idle as i32], "{states:?}");
	}

	/// A session list for `host`/`SOCK` declaring `windows` windows, one of which is a
	/// doorway to `via_host`.
	fn gateway_report(session: &str, windows: u32, via_host: &str, window: u32) -> SessionList {
		let mut list = SessionList {
			sessions: vec![TmuxSession {
				name: session.to_string(),
				windows,
				panes: windows,
				attached: true,
			}],
			timestamp_ms: 0,
			host: String::new(),
			socket: SOCK.to_string(),
			live_panes: vec!["%7".to_string()],
			routes: vec![HostRoute {
				host: via_host.to_string(),
				pane_ref: Some(PaneRef {
					session: session.to_string(),
					window,
					window_name: "remote".to_string(),
					pane: "%7".to_string(),
					host: String::new(),
					socket: SOCK.to_string(),
				}),
			}],
		};
		list.sessions[0].attached = true;
		list
	}

	fn session_names(state: &AppState) -> Vec<String> {
		state
			.snapshot()
			.sessions
			.into_iter()
			.map(|g| format!("{}/{}", g.host, g.session))
			.collect()
	}

	/// The session holding the ssh is plumbing: nothing happens in it, and what is
	/// behind it is already on show as the remote's own group.
	#[test]
	fn a_pure_gateway_session_is_hidden() {
		let state = AppState::new();
		state.apply_sessions(host_sessions("rosella", &["pesh"], &["%1"], true));
		state.apply_sessions(gateway_report("remote", 1, "rosella", 0));

		assert_eq!(session_names(&state), vec!["rosella/pesh".to_string()]);
	}

	/// One gateway session for several machines is still plumbing.
	#[test]
	fn several_doorways_in_one_session_are_still_a_gateway() {
		let state = AppState::new();
		state.apply_sessions(host_sessions("rosella", &["pesh"], &["%1"], true));
		state.apply_sessions(host_sessions("thinkpad", &["dots"], &["%1"], true));
		let mut report = gateway_report("remote", 2, "rosella", 0);
		report.routes.push(HostRoute {
			host: "thinkpad".to_string(),
			pane_ref: Some(server_pane_ref("", SOCK, "remote", "%8")),
		});
		if let Some(via) = report.routes[1].pane_ref.as_mut() {
			via.window = 1;
		}
		report.live_panes.push("%8".to_string());
		state.apply_sessions(report);

		let names = session_names(&state);
		assert!(!names.iter().any(|n| n.ends_with("/remote")), "{names:?}");
	}

	/// Add an ordinary window and it is no longer pure plumbing, with nothing
	/// reconfigured.
	#[test]
	fn a_gateway_session_with_another_window_stays() {
		let state = AppState::new();
		state.apply_sessions(host_sessions("rosella", &["pesh"], &["%1"], true));
		state.apply_sessions(gateway_report("remote", 2, "rosella", 0));

		assert!(session_names(&state).contains(&"/remote".to_string()));
	}

	/// An agent is never hidden, whatever else is true of its session.
	#[test]
	fn a_gateway_session_holding_an_agent_stays() {
		let state = AppState::new();
		state.apply_sessions(host_sessions("rosella", &["pesh"], &["%1"], true));
		state.apply_sessions(gateway_report("remote", 1, "rosella", 0));
		server_agent(&state, "", SOCK, "remote", "%9");

		assert!(session_names(&state).contains(&"/remote".to_string()));
	}

	/// When the tunnel dies and the remote is pruned, its group goes and the way back
	/// to it reappears in the same breath.
	#[test]
	fn a_gateway_reappears_when_its_host_goes_quiet() {
		let state = AppState::new();
		// rosella has never reported: the doorway leads nowhere we know of.
		state.apply_sessions(gateway_report("remote", 1, "rosella", 0));

		assert!(session_names(&state).contains(&"/remote".to_string()));
	}
}
