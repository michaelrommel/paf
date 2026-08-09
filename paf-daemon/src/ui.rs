use std::io::Stdout;
use std::time::Duration;

use crossterm::event::{DisableFocusChange, EnableFocusChange, EventStream};
use crossterm::event::{
	DisableMouseCapture, EnableMouseCapture, Event, KeyCode, KeyEventKind, KeyModifiers,
	MouseButton, MouseEventKind,
};
use crossterm::execute;
use crossterm::terminal::{
	EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use futures::StreamExt;
use paf_proto::v1::{Agent, AgentState, Command, PaneRef, SwitchTo, command};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use ratatui::widgets::{Scrollbar, ScrollbarOrientation, ScrollbarState};

use crate::state::AppState;
use crate::theme;

const SPINNER: [&str; 8] = ["⣾", "⣽", "⣻", "⢿", "⡿", "⣟", "⣯", "⣷"];
const TICK: Duration = Duration::from_millis(100);
/// Title, agent count, horizontal rule.
const HEADER_HEIGHT: u16 = 3;
/// Version line pinned to the last row.
const FOOTER_HEIGHT: u16 = 1;
/// Separator between the parts of the title and the footer.
const DOT: &str = " · ";

/// A rendered line. Agents occupy two rows when they carry a branch, sessions
/// carry a counts line, and sessions are separated by a blank row.
///
/// `reachable` rides along on every row rather than being looked up: it decides
/// both the colour and whether activating the row does anything, and the group it
/// came from is long gone by the time a click arrives.
enum Row {
	/// Only emitted when more than one host reports, so a purely local setup looks
	/// exactly as it did before.
	Host {
		name: String,
		reachable: bool,
	},
	/// Boundary between reachable and unreachable hosts.
	Separator,
	Session {
		name: String,
		host: String,
		socket: String,
		reachable: bool,
	},
	SessionMeta {
		session: String,
		host: String,
		socket: String,
		text: String,
		reachable: bool,
	},
	Agent {
		agent: Agent,
		reachable: bool,
	},
	Branch {
		agent: Agent,
		reachable: bool,
	},
	Blank,
}

impl Row {
	/// Identifies a selectable row. Agents and sessions can both take the cursor;
	/// their secondary lines, the host heading and the separator cannot.
	fn key(&self) -> Option<String> {
		match self {
			Row::Agent { agent, .. } => agent
				.pane_ref
				.as_ref()
				.map(|p| format!("pane:{}/{}/{}", p.host, p.socket, p.pane)),
			Row::Session {
				name, host, socket, ..
			} => Some(format!("session:{host}/{socket}/{name}")),
			_ => None,
		}
	}

	/// The row a click refers to. Secondary lines belong to the row above them.
	fn click_key(&self) -> Option<String> {
		match self {
			Row::Agent { agent, .. } | Row::Branch { agent, .. } => agent
				.pane_ref
				.as_ref()
				.map(|p| format!("pane:{}/{}/{}", p.host, p.socket, p.pane)),
			Row::Session {
				name, host, socket, ..
			} => Some(format!("session:{host}/{socket}/{name}")),
			Row::SessionMeta {
				session,
				host,
				socket,
				..
			} => Some(format!("session:{host}/{socket}/{session}")),
			Row::Host { .. } | Row::Separator | Row::Blank => None,
		}
	}

	/// Host and pane this row belongs to, for the focused agent highlight. A pane id
	/// alone is ambiguous once a second tmux server reports.
	fn pane(&self) -> Option<(&str, &str, &str)> {
		match self {
			Row::Agent { agent, .. } | Row::Branch { agent, .. } => agent
				.pane_ref
				.as_ref()
				.map(|p| (p.host.as_str(), p.socket.as_str(), p.pane.as_str())),
			_ => None,
		}
	}

	/// Host and session this row belongs to, for the focused session block highlight.
	fn session(&self) -> Option<(&str, &str, &str)> {
		match self {
			Row::Session {
				name, host, socket, ..
			} => Some((host.as_str(), socket.as_str(), name.as_str())),
			Row::SessionMeta {
				session,
				host,
				socket,
				..
			} => Some((host.as_str(), socket.as_str(), session.as_str())),
			Row::Agent { agent, .. } | Row::Branch { agent, .. } => agent
				.pane_ref
				.as_ref()
				.map(|p| (p.host.as_str(), p.socket.as_str(), p.session.as_str())),
			Row::Host { .. } | Row::Separator | Row::Blank => None,
		}
	}

	/// Whether activating this row can actually put something in front of the user.
	fn reachable(&self) -> bool {
		match self {
			Row::Host { reachable, .. }
			| Row::Session { reachable, .. }
			| Row::SessionMeta { reachable, .. }
			| Row::Agent { reachable, .. }
			| Row::Branch { reachable, .. } => *reachable,
			Row::Separator | Row::Blank => false,
		}
	}
}

/// "2 windows, 3 panes", with singulars where they read better.
fn counts_text(windows: u32, panes: u32) -> String {
	let w = if windows == 1 { "window" } else { "windows" };
	let p = if panes == 1 { "pane" } else { "panes" };
	format!("{windows} {w}, {panes} {p}")
}

pub struct Ui {
	state: AppState,
	rows: Vec<Row>,
	selected: Option<String>,
	focused: Option<PaneRef>,
	has_focus: bool,
	tick: usize,
	scroll: usize,
	/// Rows visible in the last render, so clicks below the list are ignored.
	viewport: usize,
}

impl Ui {
	pub fn new(state: AppState) -> Self {
		Self {
			state,
			rows: Vec::new(),
			selected: None,
			focused: None,
			has_focus: false,
			tick: 0,
			scroll: 0,
			viewport: 0,
		}
	}

	fn rebuild_rows(&mut self) {
		let snapshot = self.state.snapshot();
		self.focused = snapshot.focused;
		// A host heading would be noise on a machine that only knows about itself.
		let multi_host = snapshot
			.sessions
			.iter()
			.map(|g| g.host.as_str())
			.collect::<std::collections::HashSet<_>>()
			.len() > 1;
		let mut rows = Vec::new();
		let mut current_host: Option<String> = None;
		let mut separated = false;
		for (index, group) in snapshot.sessions.into_iter().enumerate() {
			if index > 0 {
				rows.push(Row::Blank);
			}
			// Groups arrive reachable first, so the boundary is crossed exactly once.
			if !group.reachable && !separated {
				separated = true;
				if index > 0 {
					rows.push(Row::Separator);
				}
			}
			if multi_host && current_host.as_deref() != Some(group.host.as_str()) {
				current_host = Some(group.host.clone());
				rows.push(Row::Host {
					name: if group.host.is_empty() {
						paf_proto::host::local().to_string()
					} else {
						group.host.clone()
					},
					reachable: group.reachable,
				});
			}
			rows.push(Row::Session {
				name: group.session.clone(),
				host: group.host.clone(),
				socket: group.socket.clone(),
				reachable: group.reachable,
			});
			rows.push(Row::SessionMeta {
				session: group.session,
				host: group.host,
				socket: group.socket,
				text: counts_text(group.windows, group.panes),
				reachable: group.reachable,
			});
			for agent in group.agents {
				let has_branch = !agent.branch.is_empty();
				if has_branch {
					rows.push(Row::Agent {
						agent: agent.clone(),
						reachable: group.reachable,
					});
					rows.push(Row::Branch {
						agent,
						reachable: group.reachable,
					});
				} else {
					rows.push(Row::Agent {
						agent,
						reachable: group.reachable,
					});
				}
			}
		}
		self.rows = rows;

		// Drop a selection whose row disappeared, then fall back to the first one.
		let still_there = self
			.selected
			.as_deref()
			.is_some_and(|k| self.rows.iter().any(|r| r.key().as_deref() == Some(k)));
		if !still_there {
			self.selected = self.rows.iter().find_map(|r| r.key());
		}
	}

	fn selected_index(&self) -> Option<usize> {
		let key = self.selected.as_deref()?;
		self.rows
			.iter()
			.position(|r| r.key().as_deref() == Some(key))
	}

	fn move_selection(&mut self, delta: isize) {
		let selectable: Vec<usize> = (0..self.rows.len())
			.filter(|&i| self.rows[i].key().is_some())
			.collect();
		if selectable.is_empty() {
			return;
		}
		let current = self
			.selected_index()
			.and_then(|idx| selectable.iter().position(|&i| i == idx))
			.unwrap_or(0) as isize;
		let next = (current + delta).clamp(0, selectable.len() as isize - 1) as usize;
		self.selected = self.rows[selectable[next]].key();
	}

	fn activate(&self, pane_ref: PaneRef) {
		tracing::debug!(host = %pane_ref.host, session = %pane_ref.session, pane = %pane_ref.pane, "switch requested");
		// Only the plugin on that host can act on this. Broadcasting would make the
		// other tmux server switch to whatever it thinks the session name means.
		self.state.send_to_server(
			&pane_ref.host.clone(),
			&pane_ref.socket.clone(),
			Command {
				command: Some(command::Command::SwitchTo(SwitchTo {
					pane_ref: Some(pane_ref),
					focus_wezterm: true,
				})),
			},
		);
		crate::wezterm::focus_terminal();
	}

	fn activate_selected(&self) {
		let Some(idx) = self.selected_index() else {
			return;
		};
		self.activate_row(&self.rows[idx]);
	}

	/// Agents switch to their pane; a session switches to the session itself,
	/// leaving tmux to pick whichever window and pane were last active there.
	///
	/// A row on an unreachable host does nothing. Its tmux server has no attached
	/// client, so `switch-client` has nothing to switch, and the user would be left
	/// wondering why the sidebar ignored them. The dimmed rendering is the answer.
	fn activate_row(&self, row: &Row) {
		if !row.reachable() {
			// Silent by design, and indistinguishable from a bug without this line.
			tracing::debug!("row is on a host with no attached tmux client, ignoring");
			return;
		}
		match row {
			Row::Agent { agent, .. } | Row::Branch { agent, .. } => {
				if let Some(pane_ref) = agent.pane_ref.clone() {
					self.activate(pane_ref);
				}
			}
			Row::Session {
				name, host, socket, ..
			} => self.activate(PaneRef {
				session: name.clone(),
				host: host.clone(),
				socket: socket.clone(),
				..Default::default()
			}),
			Row::SessionMeta {
				session,
				host,
				socket,
				..
			} => self.activate(PaneRef {
				session: session.clone(),
				host: host.clone(),
				socket: socket.clone(),
				..Default::default()
			}),
			Row::Host { .. } | Row::Separator | Row::Blank => {}
		}
	}

	fn click(&mut self, y: u16) {
		if y < HEADER_HEIGHT {
			return;
		}
		let idx = (y - HEADER_HEIGHT) as usize + self.scroll;
		// Clicks on the padding or the version footer are not clicks on a row.
		if idx >= self.scroll + self.viewport {
			return;
		}
		let Some(row) = self.rows.get(idx) else {
			return;
		};
		let Some(key) = row.click_key() else {
			return;
		};
		self.selected = Some(key);
		self.activate_row(row);
	}

	/// Last row belonging to the selected one.
	///
	/// A selectable row owns the secondary lines under it: the counts line below a
	/// session, the branch line below an agent. Trailing blanks, separators and host
	/// headings introduce the *next* block, so they are not part of this one.
	fn selection_extent(&self, idx: usize) -> usize {
		let mut end = self
			.rows
			.iter()
			.enumerate()
			.skip(idx + 1)
			.find(|(_, row)| row.key().is_some())
			.map(|(i, _)| i)
			.unwrap_or(self.rows.len());
		while end > idx + 1
			&& matches!(
				self.rows[end - 1],
				Row::Blank | Row::Separator | Row::Host { .. }
			) {
			end -= 1;
		}
		end.saturating_sub(1)
	}

	fn clamp_scroll(&mut self, viewport: usize) {
		if viewport == 0 {
			return;
		}
		if let Some(idx) = self.selected_index() {
			// Scroll far enough to reveal the secondary lines too. Only selectable
			// rows move the cursor, so with the selection alone deciding this the
			// last session's counts line could never be scrolled into view: it sits
			// below the deepest reachable selection and stayed hidden behind the
			// version footer.
			let last = self.selection_extent(idx);
			if last >= self.scroll + viewport {
				self.scroll = last + 1 - viewport;
			}
			// A block taller than the viewport still has to show its own row, so this
			// comes second and wins.
			if idx < self.scroll {
				self.scroll = idx;
			}
		}
		let max_scroll = self.rows.len().saturating_sub(viewport);
		self.scroll = self.scroll.min(max_scroll);
	}

	fn render(&mut self, frame: &mut ratatui::Frame) {
		let area = frame.area();
		let viewport = area.height.saturating_sub(HEADER_HEIGHT + FOOTER_HEIGHT) as usize;
		self.viewport = viewport;
		self.clamp_scroll(viewport);

		let width = area.width as usize;
		// The scrollbar lives in the last column of the list area. Rows still pad to
		// the full width so that a block highlight reaches the edge underneath it, but
		// their text stops one column short, or a long branch name would be overdrawn.
		let overflowing = self.rows.len() > viewport && viewport > 0;
		let text_width = width.saturating_sub(if overflowing { 1 } else { 0 });
		let mut lines = Vec::with_capacity(area.height as usize);

		// Agent rows only: a branch line shares the pane and would double count.
		let agents = self
			.rows
			.iter()
			.filter(|r| matches!(r, Row::Agent { .. }))
			.count();
		const TITLE: &str = "PAF (Puny Agent Fleet)";
		let count = format!("{agents} agent{}", if agents == 1 { "" } else { "s" });
		lines.push(Line::from(vec![
			Span::raw(" ".repeat(centre(TITLE, width))),
			Span::styled(TITLE, Style::default().fg(theme::ORANGE).bold()),
		]));
		lines.push(Line::from(vec![
			Span::raw(" ".repeat(centre(&count, width))),
			Span::styled(count, Style::default().fg(theme::GRAY)),
		]));
		lines.push(Line::from(Span::styled(
			"━".repeat(width),
			Style::default().fg(theme::BG1),
		)));

		let selected = self.selected_index();
		for (idx, row) in self
			.rows
			.iter()
			.enumerate()
			.skip(self.scroll)
			.take(viewport)
		{
			lines.push(self.render_row(row, idx, selected, text_width, width));
		}

		// Push the version line onto the last row whatever the list height is.
		while lines.len() + (FOOTER_HEIGHT as usize) < area.height as usize {
			lines.push(Line::from(""));
		}
		let version = format!("v{}", env!("CARGO_PKG_VERSION"));
		let hash = env!("PAF_GIT_HASH");
		let footer_width = version.chars().count() + DOT.chars().count() + hash.chars().count();
		let pad = width.saturating_sub(footer_width) / 2;
		lines.push(Line::from(vec![
			Span::raw(" ".repeat(pad)),
			Span::styled(version, Style::default().fg(theme::FG4)),
			Span::styled(DOT, Style::default().fg(theme::BG3)),
			Span::styled(hash, Style::default().fg(theme::GRAY)),
		]));

		frame.render_widget(
			Paragraph::new(lines).style(Style::default().bg(theme::BG).fg(theme::FG)),
			area,
		);

		if overflowing {
			self.render_scrollbar(frame, area, viewport);
		}
	}

	/// Drawn over the list area only, so it never covers the heading or the version
	/// line, and only while the content actually overflows.
	///
	/// No arrow heads: two of the few rows a short sidebar has would go to decoration.
	/// The style carries a foreground colour and no background, and ratatui patches
	/// rather than replaces cell styles, so the focused session block keeps its
	/// highlight underneath the bar.
	///
	/// `content_length` is the number of scroll **positions**, not the number of rows.
	/// ratatui places the thumb with
	///
	/// ```text
	/// thumb_end = (position + viewport) * track / ((content_length - 1) + viewport)
	/// ```
	///
	/// so the thumb only touches the bottom when `position == content_length - 1`.
	/// Our deepest scroll is `rows - viewport`, so passing `rows` as the length left
	/// the thumb short of the end by the height of the viewport. One plus the deepest
	/// scroll makes the two agree, and the denominator then falls out as `rows`, which
	/// is what makes the thumb exactly `viewport / rows` of the track.
	fn render_scrollbar(&self, frame: &mut ratatui::Frame, area: Rect, viewport: usize) {
		let list = Rect {
			x: area.x,
			y: area.y + HEADER_HEIGHT,
			width: area.width,
			height: viewport as u16,
		};
		let positions = self.rows.len() - viewport + 1;
		let mut state = ScrollbarState::new(positions)
			.viewport_content_length(viewport)
			.position(self.scroll);
		frame.render_stateful_widget(
			Scrollbar::new(ScrollbarOrientation::VerticalRight)
				.begin_symbol(None)
				.end_symbol(None)
				.thumb_symbol("▐")
				.thumb_style(Style::default().fg(theme::FG4))
				.track_symbol(Some("│"))
				.track_style(Style::default().fg(theme::BG2)),
			list,
			&mut state,
		);
	}

	/// Background for a row: the focused session gets a block highlight, and the
	/// agent sitting in the focused pane gets the next lighter shade on top of it.
	fn row_background(&self, row: &Row) -> Option<ratatui::style::Color> {
		let focused = self.focused.as_ref()?;
		if row.pane()
			== Some((
				focused.host.as_str(),
				focused.socket.as_str(),
				focused.pane.as_str(),
			)) {
			return Some(theme::BG2);
		}
		if row.session()
			== Some((
				focused.host.as_str(),
				focused.socket.as_str(),
				focused.session.as_str(),
			)) {
			return Some(theme::BG1);
		}
		None
	}

	fn render_row(
		&self,
		row: &Row,
		idx: usize,
		selected: Option<usize>,
		width: usize,
		full_width: usize,
	) -> Line<'static> {
		let background = self.row_background(row);
		let base = match background {
			Some(bg) => Style::default().bg(bg),
			None => Style::default(),
		};

		let spans = match row {
			Row::Blank => Vec::new(),
			Row::Host { name, reachable } => {
				// Only drawn when a second host reports, and never selectable: it labels
				// the block below it rather than being a thing to switch to.
				let colour = if *reachable {
					theme::ORANGE
				} else {
					theme::BG3
				};
				vec![
					Span::styled(" ", base),
					Span::styled(
						truncate(name, width.saturating_sub(1)),
						base.fg(colour).bold(),
					),
				]
			}
			Row::Separator => {
				// Everything below this line runs on a tmux server with no attached
				// client: still alive, still chiming, just not somewhere the sidebar
				// can switch you to.
				const LABEL: &str = " detached ";
				let lead = 2;
				let rest = width.saturating_sub(lead + LABEL.chars().count());
				vec![
					Span::styled("─".repeat(lead), base.fg(theme::BG2)),
					Span::styled(LABEL, base.fg(theme::GRAY)),
					Span::styled("─".repeat(rest), base.fg(theme::BG2)),
				]
			}
			Row::Session {
				name, reachable, ..
			} => {
				let is_selected = selected == Some(idx);
				let cursor = if is_selected && self.has_focus {
					Span::styled("=>", base.fg(theme::BLUE).bold())
				} else {
					Span::styled("  ", base)
				};
				let colour = if *reachable { theme::AQUA } else { theme::FG4 };
				vec![
					cursor,
					Span::styled(" ", base),
					Span::styled(
						truncate(name, width.saturating_sub(3)),
						base.fg(colour).bold(),
					),
				]
			}
			Row::SessionMeta {
				text, reachable, ..
			} => {
				// Subdued, like the version footer, and aligned with the session name
				// above it: cursor(2) + space puts that name at column 3.
				let indent = 3;
				let colour = if *reachable { theme::GRAY } else { theme::BG3 };
				vec![
					Span::styled(" ".repeat(indent), base),
					Span::styled(
						truncate(text, width.saturating_sub(indent)),
						base.fg(colour),
					),
				]
			}
			Row::Agent { agent, reachable } => {
				let is_selected = selected == Some(idx);
				let cursor = if is_selected && self.has_focus {
					Span::styled("=>", base.fg(theme::BLUE).bold())
				} else {
					Span::styled("  ", base)
				};
				// The glyph keeps its colour on an unreachable host. The state is still
				// true and still the reason to look, only the switch is unavailable.
				let (glyph, glyph_style) = self.glyph(agent.state);
				let window = agent
					.pane_ref
					.as_ref()
					.map(|p| p.window.to_string())
					.unwrap_or_default();
				let label = if agent.label.is_empty() {
					agent
						.pane_ref
						.as_ref()
						.map(|p| p.window_name.clone())
						.unwrap_or_default()
				} else {
					agent.label.clone()
				};
				// cursor(2) + space + glyph(1) + space + window + space
				let used = 2 + 1 + 1 + 1 + window.len() + 1;
				let text = truncate(&label, width.saturating_sub(used));
				let colour = if *reachable { theme::FG } else { theme::FG4 };
				vec![
					cursor,
					Span::styled(" ", base),
					Span::styled(glyph, glyph_style.patch(base)),
					Span::styled(" ", base),
					Span::styled(window, base.fg(theme::GRAY)),
					Span::styled(" ", base),
					Span::styled(text, base.fg(colour)),
				]
			}
			Row::Branch { agent, reachable } => {
				// Nerd Font glyphs, both present in VictorMono NF at one cell wide:
				// f418 git-branch, ea63 repo-forked for a linked worktree. Verified
				// with `wezterm ls-fonts --text`; the codicon range above ec1e is not
				// covered by the font and renders as tofu.
				let (glyph, colour) = if agent.worktree {
					("\u{ea63}", theme::PURPLE)
				} else {
					("\u{f418}", theme::BLUE)
				};
				let colour = if *reachable { colour } else { theme::BG3 };
				// Aligns the glyph under the start of the label above.
				let indent = 7;
				let text = truncate(&agent.branch, width.saturating_sub(indent + 2));
				vec![
					Span::styled(" ".repeat(indent), base),
					Span::styled(glyph, base.fg(colour)),
					Span::styled(" ", base),
					Span::styled(text, base.fg(colour)),
				]
			}
		};

		Line::from(pad_to_width(spans, full_width, base))
	}

	fn glyph(&self, state: i32) -> (String, Style) {
		let state = AgentState::try_from(state).unwrap_or(AgentState::Unspecified);
		match state {
			AgentState::Busy => (
				SPINNER[self.tick % SPINNER.len()].to_string(),
				Style::default().fg(theme::YELLOW),
			),
			AgentState::Done => ("●".to_string(), Style::default().fg(theme::GREEN)),
			AgentState::NeedsAttention => {
				("?".to_string(), Style::default().fg(theme::PURPLE).bold())
			}
			AgentState::Gone => ("×".to_string(), Style::default().fg(theme::RED)),
			_ => ("○".to_string(), Style::default().fg(theme::GRAY)),
		}
	}
}

/// Leading padding that centres `text` in `width`.
fn centre(text: &str, width: usize) -> usize {
	width.saturating_sub(text.chars().count()) / 2
}

/// Fill the rest of the line so that a row background spans the full width.
fn pad_to_width(mut spans: Vec<Span<'static>>, width: usize, base: Style) -> Vec<Span<'static>> {
	let used: usize = spans.iter().map(|s| s.content.chars().count()).sum();
	if used < width {
		spans.push(Span::styled(" ".repeat(width - used), base));
	}
	spans
}

fn truncate(text: &str, max: usize) -> String {
	if max == 0 {
		return String::new();
	}
	let count = text.chars().count();
	if count <= max {
		return text.to_string();
	}
	let mut out: String = text.chars().take(max.saturating_sub(1)).collect();
	out.push('…');
	out
}

pub async fn run(state: AppState) -> anyhow::Result<()> {
	enable_raw_mode()?;
	let mut stdout = std::io::stdout();
	execute!(
		stdout,
		EnterAlternateScreen,
		EnableMouseCapture,
		EnableFocusChange
	)?;
	let result = run_loop(
		state,
		&mut Terminal::new(CrosstermBackend::new(std::io::stdout()))?,
	)
	.await;
	restore()?;
	result
}

fn restore() -> anyhow::Result<()> {
	let mut stdout = std::io::stdout();
	execute!(
		stdout,
		DisableFocusChange,
		DisableMouseCapture,
		LeaveAlternateScreen
	)?;
	disable_raw_mode()?;
	Ok(())
}

async fn run_loop(
	state: AppState,
	terminal: &mut Terminal<CrosstermBackend<Stdout>>,
) -> anyhow::Result<()> {
	let mut ui = Ui::new(state.clone());
	let mut ticker = tokio::time::interval(TICK);
	let dirty = state.dirty.clone();

	// Terminal events are pumped by a dedicated task. Polling `EventStream` directly
	// from `select!` would drop the half-polled future on every spinner tick, which
	// loses events. An mpsc receiver is cancel safe, so nothing is lost.
	let (event_tx, mut event_rx) = tokio::sync::mpsc::unbounded_channel();
	tokio::spawn(async move {
		let mut events = EventStream::new();
		while let Some(event) = events.next().await {
			let Ok(event) = event else { continue };
			if event_tx.send(event).is_err() {
				break;
			}
		}
	});

	loop {
		ui.rebuild_rows();
		terminal.draw(|frame| ui.render(frame))?;

		tokio::select! {
			_ = ticker.tick() => { ui.tick = ui.tick.wrapping_add(1); }
			_ = dirty.notified() => {}
			Some(event) = event_rx.recv() => {
				match event {
					Event::Key(key) if key.kind == KeyEventKind::Press => match key.code {
						KeyCode::Char('q') => break,
						KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => break,
						KeyCode::Down | KeyCode::Char('j') => ui.move_selection(1),
						KeyCode::Up | KeyCode::Char('k') => ui.move_selection(-1),
						KeyCode::Enter => ui.activate_selected(),
						_ => {}
					},
					Event::Mouse(mouse) => match mouse.kind {
						MouseEventKind::Down(MouseButton::Left) => ui.click(mouse.row),
						MouseEventKind::ScrollDown => ui.move_selection(1),
						MouseEventKind::ScrollUp => ui.move_selection(-1),
						_ => {}
					},
					Event::FocusGained => {
						tracing::debug!("focus gained");
						ui.has_focus = true;
					}
					Event::FocusLost => {
						tracing::debug!("focus lost");
						ui.has_focus = false;
					}
					Event::Resize(_, _) => {}
					_ => {}
				}
			}
		}
	}
	Ok(())
}

#[cfg(test)]
mod tests {
	use super::*;
	use paf_proto::v1::{AgentStateUpdate, SessionList, TmuxSession};
	use ratatui::backend::TestBackend;

	const WIDTH: u16 = 35;
	const SOCK: &str = "/tmp/tmux-1000/default";

	/// Four sessions and four agents, which is more rows than a short sidebar has.
	/// `rosella` deliberately has no agents, so the very last row of the list is a
	/// counts line, which is not selectable.
	fn fixture() -> AppState {
		let state = AppState::new();
		for (session, window, pane, label, branch) in [
			("paf", 1u32, "%1", "paf", "main"),
			(
				"paf",
				2,
				"%2",
				"logsanitizer",
				"feature/very-long-branch-name",
			),
			("fleetsuite", 1, "%3", "fleetsuite", "fix/login"),
			("dotfiles", 1, "%4", "dotfiles", "main"),
		] {
			state.apply_agent_update(AgentStateUpdate {
				pane_ref: Some(PaneRef {
					session: session.to_string(),
					window,
					window_name: "pi".to_string(),
					pane: pane.to_string(),
					host: String::new(),
					socket: SOCK.to_string(),
				}),
				state: AgentState::Busy as i32,
				label: label.to_string(),
				agent_kind: "pi".to_string(),
				branch: branch.to_string(),
				..Default::default()
			});
		}
		state.apply_sessions(SessionList {
			sessions: ["paf", "fleetsuite", "dotfiles", "rosella"]
				.iter()
				.map(|name| TmuxSession {
					name: (*name).to_string(),
					windows: 2,
					panes: 3,
					attached: true,
				})
				.collect(),
			timestamp_ms: 0,
			host: String::new(),
			socket: SOCK.to_string(),
			live_panes: ["%1", "%2", "%3", "%4"]
				.iter()
				.map(|p| p.to_string())
				.collect(),
		});
		state
	}

	fn draw(height: u16) -> Vec<String> {
		draw_scrolled(height, 0)
	}

	/// Renders after `steps` presses of `j`, which is the only thing that scrolls.
	fn draw_scrolled(height: u16, steps: usize) -> Vec<String> {
		draw_sized(WIDTH, height, steps)
	}

	fn draw_sized(width: u16, height: u16, steps: usize) -> Vec<String> {
		let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
		let mut ui = Ui::new(fixture());
		ui.rebuild_rows();
		for _ in 0..steps {
			ui.move_selection(1);
		}
		terminal.draw(|frame| ui.render(frame)).unwrap();
		terminal
			.backend()
			.buffer()
			.content()
			.chunks(width as usize)
			.map(|row| row.iter().map(|cell| cell.symbol()).collect())
			.collect()
	}

	/// Title and count each get their own centred line, then the rule.
	#[test]
	fn header_is_two_centred_lines() {
		let lines = draw(30);
		assert_eq!(lines[0].trim(), "PAF (Puny Agent Fleet)");
		assert_eq!(lines[1].trim(), "4 agents");
		assert!(lines[2].chars().all(|c| c == '\u{2501}'));
		// Centred means the padding either side differs by at most the odd column.
		let lead = lines[0].len() - lines[0].trim_start().len();
		let trail = lines[0].len() - lines[0].trim_end().len();
		assert!(trail.abs_diff(lead) <= 1, "lead {lead} trail {trail}");
	}

	/// A sidebar tall enough for everything shows no scrollbar at all.
	#[test]
	fn no_scrollbar_when_everything_fits() {
		let rendered = draw(30).join("\n");
		assert!(!rendered.contains('\u{2590}'));
		assert!(!rendered.contains('\u{2502}'));
	}

	/// Once the rows overflow, the last column of the list area carries a thumb and
	/// a track. The heading and the version line stay clear of it.
	#[test]
	fn scrollbar_appears_on_overflow() {
		let lines = draw(14);
		let last: Vec<char> = lines
			.iter()
			.map(|line| line.chars().last().unwrap_or(' '))
			.collect();
		let header = HEADER_HEIGHT as usize;
		// Title and count stay clear of it; the rule below them spans the full width.
		assert!(last[..header - 1].iter().all(|c| *c == ' '), "{last:?}");
		assert_eq!(last[last.len() - 1], ' ', "{last:?}");
		let list = &last[header..last.len() - 1];
		assert!(list.contains(&'\u{2590}'), "no thumb: {last:?}");
		assert!(list.contains(&'\u{2502}'), "no track: {last:?}");
	}

	/// The counts line under the last session is not selectable, so nothing ever
	/// scrolled it past the version footer and it was unreachable.
	#[test]
	fn last_secondary_line_can_be_scrolled_into_view() {
		let rendered = draw_scrolled(14, 20).join("\n");
		let lines: Vec<&str> = rendered.lines().collect();
		// The bottom of the list, immediately above the version footer. The last
		// column belongs to the scrollbar.
		let last_list_row = lines[lines.len() - 2];
		assert!(
			last_list_row.contains("2 windows, 3 panes"),
			"bottom row was {last_list_row:?}"
		);
		assert!(lines[lines.len() - 1].contains("v0."), "footer missing");
	}

	/// The thumb has to touch both ends of the track: the top before any scrolling,
	/// the bottom once the last row is on screen. ratatui reaches the end only when
	/// `position == content_length - 1`, so the length passed to it is the number of
	/// scroll positions rather than the number of rows.
	#[test]
	fn thumb_reaches_both_ends_of_the_track() {
		let track = |steps: usize| -> Vec<char> {
			let lines = draw_scrolled(14, steps);
			lines[HEADER_HEIGHT as usize..lines.len() - 1]
				.iter()
				.map(|line| line.chars().last().unwrap_or(' '))
				.collect()
		};

		let top = track(0);
		assert_eq!(top.first(), Some(&'\u{2590}'), "not at the top: {top:?}");
		assert_eq!(top.last(), Some(&'\u{2502}'), "already at the end: {top:?}");

		let bottom = track(20);
		assert_eq!(
			bottom.last(),
			Some(&'\u{2590}'),
			"short of the end: {bottom:?}"
		);
		assert_eq!(
			bottom.first(),
			Some(&'\u{2502}'),
			"still at the top: {bottom:?}"
		);
	}

	/// The width is not fixed: the sidebar is whatever the wezterm split gives it,
	/// and 28 columns is a perfectly ordinary choice. Nothing may overflow the
	/// buffer, the title still fits, and the footer still lands on the last row.
	#[test]
	fn renders_in_a_narrow_sidebar() {
		for width in [28u16, 30, 35, 44] {
			let lines = draw_sized(width, 14, 20);
			for (row, line) in lines.iter().enumerate() {
				// A double width cell would leave an empty symbol behind and make
				// the row short, so this also guards the branch glyphs.
				assert_eq!(
					line.chars().count(),
					width as usize,
					"width {width}, row {row}: {line:?}"
				);
			}
			assert!(lines[0].contains("PAF"), "width {width}: {:?}", lines[0]);
			assert!(
				lines[lines.len() - 1].contains("v0."),
				"width {width}: {:?}",
				lines[lines.len() - 1]
			);
		}
	}
}
