# PAF - Puny Agent Fleet

A continuously running daemon that renders a vertical sidebar of running coding agents
inside a WezTerm window, next to a tmux pane where the agents actually live.

```
┌──────────────────────────────────────────────────────────────────────┐
│  WezTerm Window                                                      │
│  ┌──────────────┐  ┌────────────────────────────────────────────┐    │
│  │  PAF sidebar │  │  tmux (sessions / windows / panes)         │    │
│  │  ~35 cols    │  │                                            │    │
│  │  paf-daemon  │  │   pi coding agent instances run here       │    │
│  └──────────────┘  └────────────────────────────────────────────┘    │
└──────────────────────────────────────────────────────────────────────┘
```

## Modules

| Module              | Language   | Role                                                        |
|---------------------|------------|-------------------------------------------------------------|
| `paf-proto`         | Rust       | Protobuf schema + generated tonic client/server. Source of truth. |
| `paf-daemon`        | Rust       | gRPC server, state store, ratatui sidebar UI, WezTerm control. |
| `paf-client`        | Rust       | Thin CLI wrapper over the gRPC client, used by the tmux plugin. |
| `pi-paf-extension`  | TypeScript | pi extension. Reports agent lifecycle state to the daemon.  |
| `tmux-plugin`       | Shell      | tmux hooks -> `paf-client`; receives switch requests.       |

## Transport

**gRPC over TCP**, default `127.0.0.1:7878` (override with `PAF_ADDR`).

Rationale for gRPC over the originally considered Unix socket + JSON lines:

- The `.proto` file is a single, typed source of truth shared by Rust and TypeScript.
- Server streaming gives the daemon a natural push channel to the tmux plugin
  (`SwitchTo` commands) without polling or a second socket.
- Both `tonic` (Rust) and `@grpc/grpc-js` (TypeScript) are mature.

Pure shell cannot speak gRPC, so the tmux plugin never talks gRPC directly. It shells
out to `paf-client`, which is compiled from the same workspace and shares `paf-proto`.
This also gives us a debugging/scripting CLI for free.

The pi extension speaks gRPC natively via `@grpc/grpc-js` + `@grpc/proto-loader`, loading
`pi-paf-extension/paf.proto` at runtime. That file is a copy of `proto/paf.proto`; keep it
in sync with `npm run sync-proto`.

## WezTerm control

The daemon raises the tmux pane with `wezterm cli activate-pane --pane-id <id>`.

Two WSL specific wrinkles, both handled in `paf-daemon/src/wezterm.rs`:

- The Linux `wezterm` on PATH talks to a local mux server, not to the Windows GUI. The
  daemon therefore prefers `wezterm.exe` when it is on PATH. `PAF_WEZTERM_BIN` overrides
  this and is set from `~/.config/wezterm/wezterm.lua`, which already branches on
  `wezterm.target_triple`:

  ```lua
  local paf_env = {}
  -- windows branch
  paf_env.PAF_WEZTERM_BIN = "wezterm.exe"
  -- WSLENV already carries TERM etc; assigning replaces it, so list them again
  paf_env.WSLENV = "TERM:COLORTERM:TERM_PROGRAM:TERM_PROGRAM_VERSION:PAF_WEZTERM_BIN"
  -- linux branch
  paf_env.PAF_WEZTERM_BIN = "wezterm"

  config.set_environment_variables = paf_env
  ```

  `WSLENV` is required on Windows: only names listed in it cross the WSL boundary.
  WezTerm contributes `TERM:COLORTERM:TERM_PROGRAM:TERM_PROGRAM_VERSION` of its own and
  merges rather than replaces, so listing them again is harmless but redundant; the
  observed value ends up containing both sets.
- WezTerm does not export `WEZTERM_PANE` into WSL, and `wezterm cli list` exposes neither
  user vars nor a tty name, so the sidebar cannot identify its own pane. Discovery instead
  picks the tab containing the narrowest pane (that is the sidebar) and activates the other
  pane in that tab, regardless of split direction. With more than two panes the widest one
  wins. Set `PAF_WEZTERM_PANE` to bypass discovery.

The discovered id is cached and invalidated whenever activation fails, so layout changes
heal on the next click.

Driving wezterm **never runs on the UI thread**. `wezterm cli` blocks indefinitely when it
cannot reach the GUI, and a synchronous call from the click handler froze the whole
sidebar: no redraw, no keys, no mouse, while gRPC kept answering from other threads. Every
invocation now runs on its own thread and is killed after 3 seconds.

The GUI socket is discovered rather than inherited. wezterm names it `gui-sock-<pid>` and
leaves dead ones behind, and the `WEZTERM_UNIX_SOCKET` that WSL passes through is captured
once per distro session, so restarting wezterm without restarting WSL leaves every WSL
process pointing at a socket whose GUI is gone. The daemon picks the newest `gui-sock-*`
under `/mnt/c/Users/*/.local/share/wezterm` and passes it to the child, adding the name to
`WSLENV` so it crosses the boundary. `PAF_WEZTERM_SOCKET` overrides the search.

## Sound

The daemon plays `assets/done.wav` on a real transition into `DONE`. Repeated `DONE`
reports for an already-done agent stay silent, and simultaneous completions collapse into
a single chime via a 1.5 s debounce. An agent that settles while its own pane is focused
goes straight to `IDLE` and does not chime, since the user is already looking at it. See
the focus model above for how "focused" is kept honest when the terminal is not in front.

The player is autodetected in order: `paplay`, `pw-play`, `aplay`, `play`, `ffplay`. Under
WSL, `paplay` reaches the Windows audio device through WSLg's PulseAudio server. The sound
file is looked up next to the binary, then in the source checkout.

`assets/request.wav` plays on a transition into `NEEDS_ATTENTION`, under the same rules.
The debounce is tracked per sound, so a question arriving just after a completion is still
audible.

## Blocked on a human

`NEEDS_ATTENTION` is driven by the public event contract of
`@juicesharp/rpiv-ask-user-question` rather than by sniffing tool names:

| Channel | Payload | Use |
|---------|---------|-----|
| `rpiv:ask-user:prompt`  | `{ questions: [{ header, ... }] }` | `header` becomes the detail line |
| `rpiv:ask-user:blocked` | `{ active: bool }`                 | drives the state |

That package documents the channels as immutable and append-only, and emits
`{ active: false }` from a `finally`, so answering, cancelling with Esc and an outright
error all release the state. If the package is not installed nothing emits these channels
and the subscription is inert, so an agent simply never reaches `NEEDS_ATTENTION`.

Releasing the block returns the agent to `BUSY`, since the turn continues. If it was in
fact the last thing the agent did, `agent_settled` follows immediately and wins.

Unlike `DONE`, focusing the pane does **not** clear `NEEDS_ATTENTION`: the question stays
pending until it is actually answered. Focus only suppresses the sound.

## Sessions without agents

The sidebar lists **every** tmux session, not only those running an agent, so a session
you started and forgot is still visible. The tmux plugin reports the whole list rather
than deltas, on a spread of session and window hooks plus a 30 s timer in `listen.sh`.
Sending the list whole means a hook that never fires can only delay an update, never
corrupt one, which matters because hook names differ between tmux versions. Unknown hook
names are tolerated rather than fatal.

The daemon merges that list with the agents it knows: a session with no agents still gets
a group, and an agent whose session has not been reported still gets one, so neither
source failing can hide the other.

`paf-client listen` re-sends the list immediately after subscribing. Subscribing means the
daemon is reachable, and it may be reachable because it just restarted with no idea which
sessions exist, so this is the session equivalent of the agents' `resync`. Without it a
restarted daemon showed zero counts and dropped agent-less sessions until the 30 s timer.

A session row is selectable and activating it sends a `SwitchTo` with an empty pane,
which `paf-client` treats as "switch to the session and leave the window and pane alone".

## Identity model

tmux pane ids (`%42`) are unique per tmux server and are the **primary key** for an agent.
Session name, window index and window name travel along for display and for the
`switch-client -t` / `select-window` / `select-pane` round trip.

```
PaneRef { session, window, window_name, pane }
```

## Agent states

| State             | Sidebar rendering                    | Emitted by                         |
|-------------------|--------------------------------------|------------------------------------|
| `BUSY`            | yellow braille spinner               | pi `agent_start`, `tool_execution_start` |
| `DONE`            | green filled dot (unread)            | pi `agent_settled`                 |
| `IDLE`            | hollow dot (seen)                    | pi `session_start`, daemon on focus |
| `NEEDS_ATTENTION` | purple `?`                           | rpiv-ask-user-question extension   |
| `GONE`            | entry removed                        | pi `session_shutdown`              |

`agent_end` is deliberately not used: pi may still auto retry, auto compact or process
queued follow ups afterwards. `agent_settled` is the point where pi will not continue
on its own.

## Reconnection

The daemon keeps no state across restarts, so agents have to re-announce themselves.
The extension follows its gRPC channel with `watchConnectivityState` and replays the last
reported state whenever the channel returns to `READY`. A 60 s heartbeat re-announces as
a backstop in case a transition is ever missed. Both paths set `resync` on the update.

`resync` exists to keep the sidebar quiet and honest. Without it, restarting the daemon
would replay every agent's `DONE` as a fresh transition and chime once per agent.

A resync also carries a state that is **stale by construction**: the agent reported `DONE`
and has no idea the daemon later downgraded it to `IDLE` when the user looked at its pane.
So for an agent the daemon already knows, a resync refreshes metadata only and leaves the
state alone; the daemon is authoritative because only it knows about focus. For an agent
it does not know, the resync establishes the state, which is the point of it after a
restart. Without that rule the heartbeat resurrected the green unread dot within a minute
of acknowledging it.

The channel state is polled with `getConnectivityState(true)` so that it keeps trying to
reconnect instead of parking in `IDLE` while no RPCs are in flight.

The pane coordinates and the git branch are both re-read on a short TTL rather than
cached for the life of the session, so renames and branch switches show up without
restarting the agent.

## Sidebar window management

The split itself lives in `~/.config/wezterm/wezterm.lua`, outside this repo, hooked
into the existing `window-config-reloaded` handler:

- a new window gets a 35 column pane split off the left running `paf-daemon`, with the
  shell on the right left focused
- the daemon runs under a login shell that stays behind when it exits, so quitting the
  sidebar with `q` does not collapse the layout
- `wezterm.GLOBAL` remembers the sidebar pane so a second window does not try to start a
  second daemon, re-checked against the mux because `mux.get_pane` raises on a dead id
- `window-resized` pins the sidebar back to 35 columns, because wezterm otherwise
  rescales panes proportionally and the sidebar grows with the window

`pane:split` takes a plain number for `size`: values `>= 1` are a cell count. The
`{ Cells = n }` table form belongs to the `SplitPane` key assignment, not to this API.

`DONE -> IDLE` is a **daemon-side** transition driven by `ReportFocus`: when the focused
pane matches an agent that is `DONE`, the daemon marks it seen. The pi extension never
needs to know about focus.

## Focus model

The daemon tracks at most one focused pane, fed entirely by the tmux plugin.

| tmux hook              | reports                        |
|------------------------|--------------------------------|
| `pane-focus-in`        | `focus --pane #{hook_pane}`    |
| `after-select-pane`    | `focus` (active pane)          |
| `after-select-window`  | `focus` (active pane)          |
| `client-session-changed` | `focus` (active pane)        |
| `pane-focus-out`       | `blur --pane #{hook_pane}`     |
| `pane-exited`          | `gone --pane #{hook_pane}`     |
| session/window changes | `sessions` (the full list)     |

`pane-focus-out` is the important one. tmux fires it not only when another pane takes
over but also when the **terminal window itself** loses focus, which is the only way the
daemon can distinguish "watching that pane" from "away in another application". Without
it, leaving WezTerm for a browser would still look like the agent's pane is focused and
the completion chime would be wrongly suppressed. This requires `focus-events on`, which
`paf.tmux` sets.

tmux gives no ordering guarantee between the focus-out of the old pane and the focus-in
of the new one, so a blur only clears the focus when it names the pane the daemon still
believes is focused. A late blur for a pane that has already been superseded is ignored.

Pane hooks pass `#{hook_pane}`, not `#{pane_id}`. `#{pane_id}` resolves to whatever pane
is *active* when the backgrounded script runs, which for `pane-exited` is a completely
different pane: closing any pane would have evicted the focused agent instead of the one
that died. `#{hook_pane}` is the pane the hook actually fired for.

An agent normally reports `GONE` itself from pi's `session_shutdown`. That report is now
awaited rather than fired and forgotten, because closing the gRPC channel underneath an
in-flight call cancels it, which used to leave dead agents in the sidebar forever. The
`pane-exited` hook is the backstop for panes that are killed outright and never get to
report anything.

Focus reports also **heal stale locations**. An agent reports where it lives, but a
tmux session or window can be renamed at any time, and the agent only re-reads its
coordinates every few seconds. tmux is authoritative, so any focus or blur event
overwrites the stored `PaneRef` for that pane. Without this, renaming a session
leaves the agent stranded in a group under its old name, and the block highlight
never matches because the focused session no longer equals the agent's session.

## Architecture decision: daemon == sidebar process

`paf-daemon` is a single process that both serves gRPC (background tokio task) and renders
the ratatui sidebar (foreground). It is launched into the left WezTerm pane. If that pane
dies, state is lost and rebuilt as agents re-report. A future increment may split
headless-daemon from UI-client; the gRPC surface already allows it (`GetSnapshot` +
a UI subscription).

## Theme

Gruvbox dark, hard contrast.

| Role            | Hex       |
|-----------------|-----------|
| bg              | `#1d2021` |
| fg              | `#ebdbb2` |
| gray            | `#928374` |
| red             | `#fb4934` |
| green           | `#b8bb26` |
| yellow          | `#fabd2f` |
| blue            | `#83a598` |
| purple          | `#d3869b` |
| aqua            | `#8ec07c` |
| orange          | `#fe8019` |

## Sidebar sketch

```
 PAF (Puny Agent Fleet) · 3 agents
━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━
 fleetsuite
   ○ 1 fleetsuite
        fix/login
                                  <- blank line between sessions
 paf                              <- bg1: session of the focused pane
   ⣽ 1 paf                        <- bg2: the focused pane itself
        main
   ● 2 logsanitiz                 <- bg1
        feature/very-long-branch-…

 v0.2.0 · 8db63e1                 <- pinned to the last row
```

- Bold section heading per tmux session.
- A blank line separates sessions.
- The session containing the focused pane is highlighted as a block with `bg1`,
  covering its heading, its agents and their branch lines. The agent in the focused
  pane gets `bg2` on top of that.
- `=>` marks the keyboard cursor when the sidebar has focus. The cursor has no
  background of its own, so it stays readable inside a highlighted block.
- Each agent gets a second line with its git branch: Nerd Font `f418` git-branch in
  blue, or `ea63` repo-forked in purple for a linked worktree. Agents outside a repo,
  or on a detached HEAD, get no second line. Check a codepoint really exists with
  `wezterm ls-fonts --text` before using it; the codicon range above `ec1e` is not
  covered by VictorMono NF and renders as tofu.
- Mouse click on an agent or its branch line -> `SwitchTo` pushed to the tmux plugin.
- Width adapts; labels and branches are truncated with an ellipsis.
- The last row is reserved for `v<version> · <git hash>`, the hash baked in by
  `paf-daemon/build.rs`. Clicks on that row and on the padding above it are ignored.

## Repo layout

```
paf/
├── Cargo.toml              workspace
├── README.md
├── AGENTS.md
├── proto/paf.proto         schema, source of truth
├── paf-proto/              build.rs + generated tonic bindings
├── paf-daemon/
├── paf-client/
├── pi-paf-extension/       TypeScript pi extension (index.ts + synced paf.proto)
├── tmux-plugin/            paf.tmux + scripts
├── assets/                 paf.svg logo, done.wav and request.wav
└── LICENSE
```

## Build

```bash
cargo build --workspace --release    # needs protoc on PATH
cd pi-paf-extension && npm install && npm run typecheck
```

## Install

pi extension, symlinked so `/reload` picks up edits:

```bash
ln -s /home/rommel/software/paf/pi-paf-extension ~/.pi/agent/extensions/paf
```

tmux plugin. It is a plain directory plugin and needs no plugin manager: symlink it
next to your other plugins and run its entry script from `tmux.conf`.

```bash
ln -s /home/rommel/software/paf/tmux-plugin ~/.local/share/tmux/plugins/paf
```

```tmux
run-shell "${HOME}/.local/share/tmux/plugins/paf/paf.tmux"
```

The scripts resolve their own directory with `cd -P`, so the symlink still leads back to
the checkout that holds `target/`, which is how `paf-client` is found. Sourcing the config
repeatedly is safe: the hooks are simply overwritten and a `flock` guard keeps a single
listener per tmux server.

Sidebar, in the left WezTerm pane:

```bash
paf-daemon
```

## Environment

| Variable            | Default            | Meaning                                    |
|---------------------|--------------------|--------------------------------------------|
| `PAF_ADDR`          | `127.0.0.1:7878`   | daemon listen / connect address            |
| `PAF_LOG`           | `info`             | tracing filter                             |
| `PAF_LOG_FILE`      | unset              | log file; without it logs are dropped      |
| `PAF_CLIENT`        | autodetected       | path to the `paf-client` binary            |
| `PAF_WEZTERM_BIN`   | `wezterm.exe`      | wezterm binary the daemon drives           |
| `PAF_WEZTERM_PANE`  | discovered         | explicit wezterm pane id of the tmux side  |
| `PAF_WEZTERM_SOCKET`| newest gui-sock-*  | explicit wezterm GUI socket path            |
| `PAF_SOUND`         | on                 | `off` or `0` disables the chime            |
| `PAF_SOUND_DONE`    | `assets/done.wav`  | explicit path to the completion sound      |
| `PAF_SOUND_ATTENTION` | `assets/request.wav` | explicit path to the question sound    |
| `PAF_SOUNDS_DIR`    | autodetected       | directory holding `done.wav`               |
| `PAF_SOUND_CMD`     | autodetected       | player command, file appended as last arg  |

## Keys

| Key             | Action                          |
|-----------------|---------------------------------|
| `j` / `Down`    | next agent                      |
| `k` / `Up`      | previous agent                  |
| `Enter`         | switch tmux to that pane, raise WezTerm |
| left click      | same as `Enter`                 |
| `q` / `Ctrl+C`  | quit                            |

The `=>` cursor is only drawn while the sidebar pane has keyboard focus, which the daemon
learns from terminal focus reporting.

## Conventions

- Rust edition 2024, `tokio` + `tonic`.
- No em dashes in code or comments.
- Tabs for indentation in TypeScript and shell; Rust is formatted by `rustfmt` (tabs via
  `rustfmt.toml` is not supported, so Rust keeps spaces as emitted by rustfmt).
