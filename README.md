<div align="center">
  <img src="assets/paf.svg" alt="PAF" width="260">

  <h1>PAF — Puny Agent Fleet</h1>

  <p>A sidebar for the coding agents running in your tmux panes.</p>

  <p>
    <img alt="license" src="https://img.shields.io/badge/license-MIT-blue.svg">
    <img alt="rust" src="https://img.shields.io/badge/rust-edition%202024-orange.svg">
  </p>
</div>

---

Run several [pi](https://github.com/badlogic/pi-mono) coding agents at once and you
quickly lose track of which one is still thinking, which one finished ten minutes ago,
and which tmux pane any of them lives in.

PAF puts a narrow always-on sidebar next to your terminal that answers all three at a
glance, chimes when an agent finishes while you are looking elsewhere, and jumps you to
the right pane on a click.

```
┌──────────────────────────────────────────────────────────────────────┐
│  WezTerm Window                                                      │
│  ┌──────────────┐  ┌────────────────────────────────────────────┐    │
│  │  PAF sidebar │  │  tmux (sessions / windows / panes)          │    │
│  │  ~38 cols    │  │                                             │    │
│  │  paf-daemon  │  │   pi coding agent instances run here        │    │
│  └──────────────┘  └────────────────────────────────────────────┘    │
└──────────────────────────────────────────────────────────────────────┘
```

## The sidebar

```
 PAF (Puny Agent Fleet) · 3 agents
━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━
 fleetsuite
   ○ 1 fleetsuite
        main
                                      <- blank line between sessions
 paf                                  <- session of the focused pane
   ⣽ 1 paf                            <- the focused pane itself
        main
   ● 2 logsanitiz
        feature/very-long-branch-…

              v0.1.0 · 752b8c4
```

| Marker | Meaning |
|--------|---------|
| yellow braille spinner | agent is working |
| green filled dot | finished, and you have not looked yet |
| hollow dot | idle, nothing pending |
| blue branch glyph | git branch of the agent's working directory |
| purple fork glyph | the agent sits in a linked git worktree |

The session containing the focused pane is drawn as a highlighted block, and the focused
agent one shade brighter on top of it. An agent that finishes while its own pane is
focused goes straight to idle without a chime, because you were already watching.

## Features

- **Live status per agent**, pushed by a pi extension rather than polled
- **Grouped by tmux session**, with the git branch under each agent
- **Click or `Enter` to jump** to that pane: tmux switches and the terminal is raised
- **Completion chime**, debounced, and suppressed when you are already watching
- **Survives restarts**: agents re-announce themselves when the daemon comes back
- **Heals renames**: renaming a tmux session or window is picked up automatically

## Requirements

- tmux with `focus-events on` (the plugin sets this)
- WezTerm, for the sidebar split and for raising the window
- Rust toolchain and `protoc` to build
- Node, for the pi extension
- A Nerd Font, for the branch glyphs
- Optionally `paplay`, `pw-play`, `aplay`, `play` or `ffplay` for the chime

## Build

```bash
cargo build --workspace --release      # needs protoc on PATH
cd pi-paf-extension && npm install
```

## Install

**pi extension**, symlinked so `/reload` picks up edits:

```bash
ln -s "$PWD/pi-paf-extension" ~/.config/pi/agent/extensions/paf
```

**tmux plugin**. It is a plain directory plugin and needs no plugin manager:

```bash
ln -s "$PWD/tmux-plugin" ~/.local/share/tmux/plugins/paf
```

```tmux
run-shell "${HOME}/.local/share/tmux/plugins/paf/paf.tmux"
```

**Sidebar**, in a narrow pane to the left of tmux:

```bash
paf-daemon
```

To have WezTerm create that pane for you on every new window, see
[AGENTS.md](AGENTS.md#sidebar-window-management) for the `wezterm.lua` snippet.

## Keys

| Key | Action |
|-----|--------|
| `j` / `Down` | next agent |
| `k` / `Up` | previous agent |
| `Enter` | switch tmux to that pane and raise the terminal |
| left click | same as `Enter` |
| `q` / `Ctrl+C` | quit |

The `=>` cursor is only drawn while the sidebar pane has keyboard focus.

## How it fits together

| Module | Language | Role |
|--------|----------|------|
| `paf-proto` | Rust | protobuf schema and generated tonic bindings |
| `paf-daemon` | Rust | gRPC server, state store, ratatui sidebar, WezTerm control |
| `paf-client` | Rust | thin CLI over the gRPC client, used by the tmux plugin |
| `pi-paf-extension` | TypeScript | reports pi agent lifecycle state |
| `tmux-plugin` | Shell | tmux hooks and the switch listener |

Everything speaks **gRPC over TCP** on `127.0.0.1:7878`, with `proto/paf.proto` as the
single source of truth. Shell cannot speak gRPC, so the tmux plugin shells out to
`paf-client`, which also doubles as a debugging CLI:

```bash
paf-client snapshot
```

## Configuration

| Variable | Default | Meaning |
|----------|---------|---------|
| `PAF_ADDR` | `127.0.0.1:7878` | daemon listen / connect address |
| `PAF_LOG` | `info` | tracing filter |
| `PAF_LOG_FILE` | unset | log file; without it logs are dropped |
| `PAF_SOUND` | on | `off` or `0` disables the chime |
| `PAF_SOUND_DONE` | `assets/done.wav` | explicit path to the completion sound |
| `PAF_WEZTERM_BIN` | autodetected | wezterm binary the daemon drives |
| `PAF_WEZTERM_PANE` | discovered | explicit wezterm pane id of the tmux side |

The full list, including the WSL specific knobs, is in [AGENTS.md](AGENTS.md#environment).

## Status

Early but in daily use. `NEEDS_ATTENTION` is defined in the schema and reserved for an
ask-user-question integration, but nothing emits it yet, and `assets/request.wav` is
waiting for it. There are no automated tests.

## Design notes

[AGENTS.md](AGENTS.md) documents the architecture and, more usefully, the reasoning behind
the awkward parts: the focus model and why `pane-focus-out` matters, how stale pane
locations heal, why the daemon never calls wezterm from the UI thread, and the WSL
specific handling of `WSLENV` and the WezTerm GUI socket.

## License

MIT, see [LICENSE](LICENSE).
