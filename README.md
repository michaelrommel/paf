<div align="center">
  <img src="assets/paf.svg" alt="PAF" width="260">

  <h1>PAF (Puny Agent Fleet)</h1>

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
│  │  PAF sidebar │  │  tmux (sessions / windows / panes)         │    │
│  │  ~28 cols    │  │                                            │    │
│  │  paf-daemon  │  │   pi coding agent instances run here       │    │
│  └──────────────┘  └────────────────────────────────────────────┘    │
└──────────────────────────────────────────────────────────────────────┘
```

## The sidebar

```
      PAF (Puny Agent Fleet)
             4 agents
━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━
 workstation                       <- host heading, only when >1 host reports
 fleetshell                      ▐ <- a session with no agent in it
   1 window, 1 pane              ▐
                                 ▐ <- scrollbar, only while the rows overflow
 paf                             │ <- session of the focused pane
   4 windows, 6 panes            │
   ⣽ 3 paf                       │ <- the focused pane itself
        main                     │
   ● 4 logsanitiz                │
        feature/very-long-branch-…

──  detached  ─────────────────── <- alive, but you are not there
 thinkpad
 dotfiles
   1 window, 1 pane
   ○ 1 dotfiles
        main

              v0.4.0 · 8db63e1
```

| Marker | Meaning |
|--------|---------|
| yellow braille spinner | agent is working |
| green filled dot | finished, and you have not looked yet |
| hollow dot | idle, nothing pending |
| purple `?` | blocked on a question |
| blue branch glyph | git branch of the agent's working directory |
| purple fork glyph | the agent sits in a linked git worktree |

The session containing the focused pane is drawn as a highlighted block, and the focused
agent one shade brighter on top of it. An agent that finishes while its own pane is
focused goes straight to idle without a chime, because you were already watching.

Rows below the `detached` separator run on a tmux server with no attached client. They
still report and still chime, they just cannot be switched to, so they render dimmed and
ignore a click. Their state glyph keeps its colour: a green dot is still true.

## Features

- **Live status per agent**, pushed by a pi extension rather than polled
- **Every tmux session listed**, agent or not, with its window and pane counts, so a
  session you forgot about is still in front of you
- **Remote machines in the same sidebar**, over an ssh reverse tunnel. The daemon stays
  where your speakers and your window manager are; only the reporters move
- **Grouped by tmux session**, with the git branch under each agent
- **Click or `Enter` to jump**: an agent switches to its pane, a session switches to the
  session; either way the terminal is raised, across machines and through a nested tmux
- **Completion chime**, debounced, and suppressed when you are already watching
- **Survives restarts**: agents re-announce themselves when the daemon comes back
- **Heals renames**: renaming a tmux session or window is picked up automatically

## Requirements

- **tmux** 3.2+, for the agent panes. The plugin sets `focus-events on` itself
- **Rust** 1.88+ and `protoc`, to build
- **Node** 18+, for the pi extension
- **WezTerm**, for raising the terminal when you click an agent. Everything except
  that one action works in any terminal
- A **Nerd Font**, for the branch glyphs
- Optionally one of `paplay`, `pw-play`, `aplay`, `play`, `ffplay` for the chimes

## Build

```bash
git clone https://github.com/michaelrommel/paf
cd paf
cargo build --workspace --release      # needs protoc on PATH
npm install                            # at the root, workspaces pull in the extension
```

## Install

Everything below lives in this one repository, so pick whichever route suits you. Each
tool clones the whole repo and finds one conventional file at the root.

**1. pi extension.** For development, point pi at the checkout in
`settings.json` (`~/.pi/agent/settings.json`, or `~/.config/pi/agent/settings.json`,
whichever `echo $PI_CODING_AGENT_DIR` reports):

```json
{
  "extensions": ["/path/to/paf"]
}
```

pi reads the root `package.json` manifest to find `pi-paf-extension/index.ts`, exactly
as a git install does, and `/reload` picks up edits.

> Do **not** symlink the extension into `~/.pi/agent/extensions/`. pi resolves that
> path with `path.resolve`, not `realpath`, so Node looks for `node_modules` next to
> the *symlink* and never reaches the repository. The dependencies live in the
> workspace root, so the extension fails with `Cannot find module '@grpc/grpc-js'`.

Otherwise install it as a pi package, pinned to a tag:

```bash
pi install git:github.com/michaelrommel/paf@v0.4.0   # or: pi install /path/to/paf
```

**2. tmux plugin.** A plain directory plugin, no plugin manager needed:

```bash
ln -s "$PWD/tmux-plugin" ~/.local/share/tmux/plugins/paf
```

```tmux
run-shell "${HOME}/.local/share/tmux/plugins/paf/paf.tmux"
```

With tpm instead:

```tmux
set -g @plugin 'michaelrommel/paf'
```

tpm has no build step, so install the binaries yourself afterwards:

```bash
cargo install --git https://github.com/michaelrommel/paf paf-daemon paf-client
```

Order does not matter. The plugin re-resolves `paf-client` on every tmux hook, so it
starts working the moment the binary appears, with nothing to reload. If it is missing,
or if its version disagrees with the plugin, the plugin says so with a tmux message.

The scripts resolve their own directory, so the symlink still finds `paf-client` in
`target/release`. Put the binaries on your `PATH` or set `PAF_CLIENT` if you move them.
`PATH` is checked first, so a `cargo install` shadows a local build; set `PAF_CLIENT` if
you develop on the same machine. The daemon looks `paf-client` up the same way: it polls
it every few seconds to notice panes and sessions that died without anyone getting to say
so, which is what tmux does when it closes its last session.

**3. The sidebar.** Run it in a narrow pane beside tmux:

```bash
./target/release/paf-daemon
```

How that pane gets created is up to you and your terminal. Any of these work:

- split it by hand once, and leave it running
- `wezterm cli split-pane --left --cells 28 -- paf-daemon`
- have your terminal create it on every new window

paf deliberately installs **no** terminal configuration, but it does ship a reference
one. [`examples/wezterm_paf.lua`](examples/wezterm_paf.lua) is a stripped down module
containing only the paf relevant parts: the environment the daemon needs to drive the
GUI (including the WSL wrinkle), a fixed width sidebar split off every new window, the
resize handler that pins it there, and a key to jump to it and back.

```lua
local wezterm = require("wezterm")
local config = wezterm.config_builder()
-- ... your own settings ...
require("wezterm_paf").apply(config, {
	daemon = "/home/you/software/paf/target/release/paf-daemon",
	cols = 28,
	shell = "/usr/bin/zsh",
})
return config
```

It merges into an existing config rather than replacing it, and every handler is wrapped
in `pcall`, so a sidebar problem cannot stop the rest of your config from loading. Copy
the pieces you want instead if you prefer.

The width is a preference. The sidebar adapts to whatever it is given and truncates
labels and branches with an ellipsis, so pick what suits your branch names; 28 to 35
columns is comfortable.

## Remote machines

paf does not run a daemon per machine. The daemon is the part bolted to your speakers
and your window manager, so it stays put; the reporters move. An **ssh reverse tunnel**
makes the local daemon reachable from the remote:

```
Host workstation
    RemoteForward 7878 127.0.0.1:7878
```

Install `paf-client`, the tmux plugin and the pi extension on the remote as well, and
its agents appear in the same sidebar, under a host heading. Chimes still play locally,
clicking still raises your terminal, and nothing listens on the remote.

There are two ways to reach the remote tmux, and both work.

**Swap.** Detach the local tmux and attach the remote one in its place. Local agents
keep running and keep chiming, they are simply below the `detached` separator until you
come back.

**Nest.** Keep the local tmux attached, run the ssh in one of its windows, and attach
the remote tmux inside that pane. Both fleets stay reachable at once. Tell paf which
window is the doorway, so that clicking a remote agent raises it before switching
inside:

```bash
tmux set-option -w @paf-host workstation
```

The gateway session then **disappears from the sidebar**, because it is plumbing: what
is behind it is already listed as the remote's own group. It comes back by itself if you
add an ordinary window to it, if an agent runs in it, or if the remote stops reporting,
which is exactly when you need the way back. `PAF_SHOW_GATEWAYS=1` keeps it visible, and
`prefix + s` reaches it either way.

Easiest as a wrapper, so the route retires with the tunnel:

```bash
sshpaf() {
	tmux set-option -w @paf-host "$1"
	ssh -R 7878:127.0.0.1:7878 "$1"
	tmux set-option -uw @paf-host
}
```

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
| `PAF_HOST` | hostname | name this machine reports itself under |
| `PAF_LOG` | `info` | tracing filter |
| `PAF_LOG_FILE` | unset | log file; without it logs are dropped |
| `PAF_SHOW_GATEWAYS` | off | `1` keeps ssh gateway sessions in the list |
| `PAF_SOUND` | on | `off` or `0` disables the chime |
| `PAF_SOUND_DONE` | `assets/done.wav` | explicit path to the completion sound |
| `PAF_WEZTERM_BIN` | autodetected | wezterm binary the daemon drives |
| `PAF_WEZTERM_PANE` | discovered | explicit wezterm pane id of the tmux side |
| `PAF_WEZTERM_SOCKET` | discovered | explicit wezterm GUI socket path |
| `PAF_CLIENT` | autodetected | path to `paf-client`, for the plugin and the poll |

The full list, including the WSL specific knobs, is in [AGENTS.md](AGENTS.md#environment).

## Status

v0.4.0, early but in daily use.

Developed on WSL2 with the WezTerm GUI on the Windows side, so the WSL specific paths
are the best tested ones. Plain Linux should work and is less exercised; macOS is
untested. `NEEDS_ATTENTION` needs
[@juicesharp/rpiv-ask-user-question](https://www.npmjs.com/package/@juicesharp/rpiv-ask-user-question)
installed, and is inert without it.

## Design notes

[AGENTS.md](AGENTS.md) documents the architecture and, more usefully, the reasoning behind
the awkward parts: the focus model and why `pane-focus-out` matters, why a session report
speaks for one tmux server rather than one machine, how the sidebar identifies its own
wezterm pane when the terminal will not tell it, how stale pane locations heal, why the
daemon never calls wezterm from the UI thread, and the WSL specific handling of `WSLENV`
and the WezTerm GUI socket.

## How this was built

Effectively all of the code in this repository was written by an AI coding agent,
Claude running inside [pi](https://github.com/badlogic/pi-mono), across a single long
session. I set the direction, made the design calls, ran everything against a live
setup and found the failures that mattered. The logo is mine. The typing was not.

That is worth stating openly rather than leaving for someone to infer. If you are
reading this code with an eye to trusting it, you should know how it came to exist.
It has been exercised daily on one machine, not hardened by many.

There is a pleasing circularity to it: paf was built inside the thing it watches. The
agent writing the code showed up in the sidebar while doing so, which is how several
bugs were caught: a stale session name, an entry that would not leave after its pane
died, a UI that froze the moment it was asked to raise a window. Watching your own
tooling misbehave in its own display is an effective, if slightly absurd, test loop.

## License

MIT, see [LICENSE](LICENSE).
