use std::io::Stdout;
use std::time::Duration;

use crossterm::event::{
	DisableMouseCapture, EnableMouseCapture, Event, KeyCode, KeyEventKind, KeyModifiers,
	MouseButton, MouseEventKind,
};
use crossterm::event::{DisableFocusChange, EnableFocusChange, EventStream};
use crossterm::execute;
use crossterm::terminal::{EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode};
use futures::StreamExt;
use paf_proto::v1::{Agent, AgentState, Command, PaneRef, SwitchTo, command};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use ratatui::style::{Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;

use crate::state::AppState;
use crate::theme;

const SPINNER: [&str; 8] = ["⣾", "⣽", "⣻", "⢿", "⡿", "⣟", "⣯", "⣷"];
const TICK: Duration = Duration::from_millis(100);
/// Title plus horizontal rule.
const HEADER_HEIGHT: u16 = 2;
/// Version line pinned to the last row.
const FOOTER_HEIGHT: u16 = 1;
/// Separator between the parts of the title and the footer.
const DOT: &str = " · ";

/// A rendered line. Agents occupy two rows when they carry a branch, and sessions
/// are separated by a blank row.
enum Row {
	Session(String),
	Agent(Agent),
	Branch(Agent),
	Blank,
}

impl Row {
	/// Pane of a selectable row. Only the agent line itself takes the cursor.
	fn pane_id(&self) -> Option<&str> {
		match self {
			Row::Agent(a) => a.pane_ref.as_ref().map(|p| p.pane.as_str()),
			_ => None,
		}
	}

	/// Pane a click on this row refers to. The branch line belongs to its agent.
	fn click_pane_id(&self) -> Option<&str> {
		match self {
			Row::Agent(a) | Row::Branch(a) => a.pane_ref.as_ref().map(|p| p.pane.as_str()),
			_ => None,
		}
	}

	/// Session this row belongs to, used for the focused session block highlight.
	fn session(&self) -> Option<&str> {
		match self {
			Row::Session(name) => Some(name.as_str()),
			Row::Agent(a) | Row::Branch(a) => a.pane_ref.as_ref().map(|p| p.session.as_str()),
			Row::Blank => None,
		}
	}
}

pub struct Ui {
	state: AppState,
	rows: Vec<Row>,
	selected_pane: Option<String>,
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
			selected_pane: None,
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
		let mut rows = Vec::new();
		for (index, group) in snapshot.sessions.into_iter().enumerate() {
			if index > 0 {
				rows.push(Row::Blank);
			}
			rows.push(Row::Session(group.session));
			for agent in group.agents {
				let has_branch = !agent.branch.is_empty();
				if has_branch {
					rows.push(Row::Agent(agent.clone()));
					rows.push(Row::Branch(agent));
				} else {
					rows.push(Row::Agent(agent));
				}
			}
		}
		self.rows = rows;

		// Drop a selection whose pane disappeared, then fall back to the first agent.
		let still_there = self
			.selected_pane
			.as_deref()
			.is_some_and(|p| self.rows.iter().any(|r| r.pane_id() == Some(p)));
		if !still_there {
			self.selected_pane = self
				.rows
				.iter()
				.find_map(|r| r.pane_id().map(str::to_owned));
		}
	}

	fn selected_index(&self) -> Option<usize> {
		let pane = self.selected_pane.as_deref()?;
		self.rows.iter().position(|r| r.pane_id() == Some(pane))
	}

	fn move_selection(&mut self, delta: isize) {
		let agent_rows: Vec<usize> = (0..self.rows.len())
			.filter(|&i| self.rows[i].pane_id().is_some())
			.collect();
		if agent_rows.is_empty() {
			return;
		}
		let current = self
			.selected_index()
			.and_then(|idx| agent_rows.iter().position(|&i| i == idx))
			.unwrap_or(0) as isize;
		let next = (current + delta).clamp(0, agent_rows.len() as isize - 1) as usize;
		self.selected_pane = self.rows[agent_rows[next]].pane_id().map(str::to_owned);
	}

	fn activate(&self, pane_ref: PaneRef) {
		self.state.broadcast(Command {
			command: Some(command::Command::SwitchTo(SwitchTo {
				pane_ref: Some(pane_ref),
				focus_wezterm: true,
			})),
		});
		crate::wezterm::focus_terminal();
	}

	fn activate_selected(&self) {
		let Some(idx) = self.selected_index() else {
			return;
		};
		if let Row::Agent(agent) = &self.rows[idx]
			&& let Some(pane_ref) = agent.pane_ref.clone()
		{
			self.activate(pane_ref);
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
		let agent = match row {
			Row::Agent(agent) | Row::Branch(agent) => agent,
			_ => return,
		};
		let Some(pane_ref) = agent.pane_ref.clone() else {
			return;
		};
		self.selected_pane = Some(pane_ref.pane.clone());
		self.activate(pane_ref);
	}

	fn clamp_scroll(&mut self, viewport: usize) {
		if viewport == 0 {
			return;
		}
		if let Some(idx) = self.selected_index() {
			if idx < self.scroll {
				self.scroll = idx;
			} else if idx >= self.scroll + viewport {
				self.scroll = idx + 1 - viewport;
			}
		}
		let max_scroll = self.rows.len().saturating_sub(viewport);
		self.scroll = self.scroll.min(max_scroll);
	}

	fn render(&mut self, frame: &mut ratatui::Frame) {
		let area = frame.area();
		let viewport = area
			.height
			.saturating_sub(HEADER_HEIGHT + FOOTER_HEIGHT) as usize;
		self.viewport = viewport;
		self.clamp_scroll(viewport);

		let width = area.width as usize;
		let mut lines = Vec::with_capacity(area.height as usize);

		let agents = self.rows.iter().filter(|r| r.pane_id().is_some()).count();
		lines.push(Line::from(vec![
			Span::raw(" "),
			Span::styled(
				"PAF (Puny Agent Fleet)",
				Style::default().fg(theme::ORANGE).bold(),
			),
			Span::styled(DOT, Style::default().fg(theme::BG2)),
			Span::styled(
				format!("{agents} agent{}", if agents == 1 { "" } else { "s" }),
				Style::default().fg(theme::GRAY),
			),
		]));
		lines.push(Line::from(Span::styled(
			"━".repeat(width),
			Style::default().fg(theme::BG1),
		)));

		let selected = self.selected_index();
		for (idx, row) in self.rows.iter().enumerate().skip(self.scroll).take(viewport) {
			lines.push(self.render_row(row, idx, selected, width));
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
	}

	/// Background for a row: the focused session gets a block highlight, and the
	/// agent sitting in the focused pane gets the next lighter shade on top of it.
	fn row_background(&self, row: &Row) -> Option<ratatui::style::Color> {
		let focused = self.focused.as_ref()?;
		if row.click_pane_id() == Some(focused.pane.as_str()) {
			return Some(theme::BG2);
		}
		if row.session() == Some(focused.session.as_str()) {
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
	) -> Line<'static> {
		let background = self.row_background(row);
		let base = match background {
			Some(bg) => Style::default().bg(bg),
			None => Style::default(),
		};

		let spans = match row {
			Row::Blank => Vec::new(),
			Row::Session(name) => vec![
				Span::styled(" ", base),
				Span::styled(
					truncate(name, width.saturating_sub(1)),
					base.fg(theme::AQUA).bold(),
				),
			],
			Row::Agent(agent) => {
				let is_selected = selected == Some(idx);
				let cursor = if is_selected && self.has_focus {
					Span::styled("=>", base.fg(theme::BLUE).bold())
				} else {
					Span::styled("  ", base)
				};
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
				vec![
					cursor,
					Span::styled(" ", base),
					Span::styled(glyph, glyph_style.patch(base)),
					Span::styled(" ", base),
					Span::styled(window, base.fg(theme::GRAY)),
					Span::styled(" ", base),
					Span::styled(text, base.fg(theme::FG)),
				]
			}
			Row::Branch(agent) => {
				// Nerd Font glyphs, both present in VictorMono NF at one cell wide:
				// f418 git-branch, ea63 repo-forked for a linked worktree. Verified
				// with `wezterm ls-fonts --text`; the codicon range above ec1e is not
				// covered by the font and renders as tofu.
				let (glyph, colour) = if agent.worktree {
					("\u{ea63}", theme::PURPLE)
				} else {
					("\u{f418}", theme::BLUE)
				};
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

		Line::from(pad_to_width(spans, width, base))
	}

	fn glyph(&self, state: i32) -> (String, Style) {
		let state = AgentState::try_from(state).unwrap_or(AgentState::Unspecified);
		match state {
			AgentState::Busy => (
				SPINNER[self.tick % SPINNER.len()].to_string(),
				Style::default().fg(theme::YELLOW),
			),
			AgentState::Done => ("●".to_string(), Style::default().fg(theme::GREEN)),
			AgentState::NeedsAttention => ("?".to_string(), Style::default().fg(theme::PURPLE).bold()),
			AgentState::Gone => ("×".to_string(), Style::default().fg(theme::RED)),
			_ => ("○".to_string(), Style::default().fg(theme::GRAY)),
		}
	}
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
	execute!(stdout, EnterAlternateScreen, EnableMouseCapture, EnableFocusChange)?;
	let result = run_loop(state, &mut Terminal::new(CrosstermBackend::new(std::io::stdout()))?).await;
	restore()?;
	result
}

fn restore() -> anyhow::Result<()> {
	let mut stdout = std::io::stdout();
	execute!(stdout, DisableFocusChange, DisableMouseCapture, LeaveAlternateScreen)?;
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
