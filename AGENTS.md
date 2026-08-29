# PAF - Puny Agent Fleet

A continuously running daemon that renders a vertical sidebar of running coding agents
inside a WezTerm window, next to a tmux pane where the agents actually live.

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

## Modules

| Module              | Language   | Role                                                        |
|---------------------|------------|-------------------------------------------------------------|
| `paf-proto`         | Rust       | Protobuf schema + generated tonic client/server. Source of truth. |
| `paf-daemon`        | Rust       | gRPC server, state store, ratatui sidebar UI, WezTerm control. |
| `paf-client`        | Rust       | Thin CLI wrapper over the gRPC client, used by the tmux plugin. |
| `pi-paf-extension`  | TypeScript | pi extension. Reports agent lifecycle state to the daemon.  |
| `tmux-plugin`       | Shell      | tmux hooks -> `paf-client`; receives switch requests.       |

## Transport

**gRPC over TCP**, default `127.0.0.1:7878` (override with `PAF_ADDR`). Remote machines
reach the same address through an ssh reverse tunnel, see "Remote hosts" below.

Rationale for gRPC over the originally considered Unix socket + JSON lines:

- The `.proto` file is a single, typed source of truth shared by Rust and TypeScript.
- Server streaming gives the daemon a natural push channel to the tmux plugin
  (`SwitchTo` commands) without polling or a second socket.
- Both `tonic` (Rust) and `@grpc/grpc-js` (TypeScript) are mature.

Pure shell cannot speak gRPC, so the tmux plugin never talks gRPC directly. It shells
out to `paf-client`, which is compiled from the same workspace and shares `paf-proto`.
This also gives us a debugging/scripting CLI for free.

Every command a tmux hook invokes (`focus`, `blur`, `gone`, `state`, `sessions`,
`listen`) exits **0 even when it fails**, printing the reason on stderr. Reporting to
paf is not tmux's business, and a non zero exit propagates out of `run-shell` and makes
the hook itself look failed, so a daemon that is simply not running used to make tmux
unusable. `snapshot`, which is interactive and for debugging, keeps an honest exit code.

The pi extension speaks gRPC natively via `@grpc/grpc-js` + `@grpc/proto-loader`, reading
`proto/paf.proto` directly at runtime. It resolves it one directory up from its own
location, which holds for a clone, a `pi install git:` clone and a local path install
alike, and Node resolves module paths through symlinks so the dev symlink into
`~/.pi/agent/extensions/` finds it too. There is deliberately no second copy to keep in
sync.

## WezTerm control

The daemon raises the tmux pane with `wezterm cli activate-pane --pane-id <id>`.

Two WSL specific wrinkles, both handled in `paf-daemon/src/wezterm.rs`:

- The Linux `wezterm` on PATH talks to a local mux server, not to the Windows GUI. The
  daemon therefore prefers `wezterm.exe` when it is on PATH. `PAF_WEZTERM_BIN` overrides
  this and is set from the wezterm config, which branches on `wezterm.target_triple`;
  see `examples/wezterm_paf.lua`:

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
- WezTerm exports neither `WEZTERM_PANE` nor `WEZTERM_UNIX_SOCKET` into WSL, and
  `wezterm cli list` reports `tty_name` as null for WSL panes, so the sidebar cannot be
  *told* where it is. It can however make itself **findable**: it writes a unique marker
  into its own pane title and asks each candidate GUI whether it can see it. Only the
  GUI that owns the pane can, which settles the socket and the pane id in one step, and
  the title is restored to `paf` afterwards. The pane to raise is then the widest other
  pane in the same tab, whatever the split direction.

  This matters as soon as a second wezterm runs. Every GUI numbers its panes from zero
  and has its own narrow sidebar pane, so "the newest live socket" and "the narrowest
  pane" are both ambiguous, and the sidebar would raise a pane in a window you are not
  looking at. Verified against three live GUIs at once.

  The marker carries the pid. A second daemon normally cannot exist, since the first
  holds the TCP port and the bind happens before the UI starts, but `PAF_ADDR` makes it
  possible. Set `PAF_WEZTERM_PANE` to bypass all of it; the narrowest-pane heuristic
  remains as a fallback for when the marker cannot be seen.

The discovered id is cached and invalidated whenever activation fails, so layout changes
heal on the next click.

Driving wezterm **never runs on the UI thread**. `wezterm cli` blocks indefinitely when it
cannot reach the GUI, and a synchronous call from the click handler froze the whole
sidebar: no redraw, no keys, no mouse, while gRPC kept answering from other threads. Every
invocation now runs on its own thread and is killed after 3 seconds.

The GUI socket is discovered rather than inherited. wezterm names it `gui-sock-<pid>` and
leaves dead ones behind, and the `WEZTERM_UNIX_SOCKET` that WSL passes through is captured
once per distro session, so restarting wezterm without restarting WSL leaves every WSL
process pointing at a socket whose GUI is gone. The daemon searches
`/mnt/c/Users/*/.local/share/wezterm` and passes the winner to the child, adding the name
to `WSLENV` so it crosses the boundary. `PAF_WEZTERM_SOCKET` overrides the search.

**Age is not evidence of life.** Picking the newest `gui-sock-*` looks right and is not:
starting a second wezterm to test a config change and closing it again leaves a socket
that is both newer than the live one and dead. Each candidate is therefore probed,
newest first, and the first that answers wins.

That probe is only cheap because every `wezterm cli` call passes `--no-auto-start`.
Without it, reaching a socket with no GUI behind it makes wezterm spawn a
`wezterm-mux-server` and wait for it: over three seconds, which blows `CALL_TIMEOUT`,
and a stray server process left behind for each attempt. The failure was silent and
permanent, since the timeout dropped the cache only to rediscover the same corpse. It is
a flag of `cli` itself, not of the subcommand, so it goes before `list` or
`activate-pane`.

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

## A report speaks for one server

`ReportSessions` is the most destructive message in the protocol: an empty list means
"everything here died". It therefore has to be clear about what "here" is.

The unit is a **tmux server**, not a machine. `SessionList` carries the reporter's
`#{socket_path}` alongside its host, and `apply_sessions` replaces sessions and reaps
agents only within that `(host, socket)`. One machine can run several tmux servers and
they know nothing about each other.

Two rules make an empty report trustworthy:

- **`paf-client` will not report emptiness on behalf of a server it cannot see.**
  `tmux list-sessions` failing means "no server on the socket I am talking to", and
  which socket that is comes from `$TMUX`. A process left over from a tmux server that
  has since exited still carries that server's `$TMUX`, so it stays quiet rather than
  speaking for the machine. Without `$TMUX` it is asking about the default socket, and
  emptiness there is honest.
- **An empty socket next to an empty session list clears the whole host.** That is the
  shape `paf-client` sends only when it found no tmux server at all, and it is what
  finally empties the sidebar after the last session closes.

This is not hypothetical. A scratch server started for an unrelated experiment sourced
`tmux.conf`, which started a real `listen.sh`; killing the server left that script
running with a `$TMUX` pointing at a socket with nothing behind it. Its 30 s timer then
wiped every local session from the sidebar once a minute, and the 5 s liveness poll put
them back, so the sidebar blinked on a 30 second cycle with nothing in the logs to
explain it.

## Liveness

Every report of death comes from inside tmux, and tmux cannot report its own. Measured
against a scratch server (`tmux -L paftest`):

| what happened                             | `pane-exited` | `session-closed` |
|-------------------------------------------|---------------|------------------|
| pane process exits, other sessions alive  | fires         | fires            |
| `kill-session`, other sessions alive      | does not fire | fires            |
| the last session closes, server exits     | nothing runs  | nothing runs     |

The last row is the killer: tmux kills its backgrounded `run-shell` jobs while tearing
the server down, so not even a bare `echo` executes, and `listen.sh` with its 30 s
backstop dies along with them. Closing the last agent pane therefore left the agent and
its session in the sidebar forever. `kill-pane` on a running agent is the smaller version
of the same hole, since pi never gets to run `session_shutdown` either.

So the daemon asks rather than waiting to be told. `paf-daemon/src/poll.rs` spawns
`paf-client sessions` every 5 s, off the UI thread and killed after 4 s, exactly like the
wezterm calls. tmux knowledge stays in `paf-client`, which pushes the result back through
the normal `ReportSessions` RPC.

That report now carries `live_panes`, every pane id the tmux server has. tmux is
authoritative for which panes exist, so `apply_sessions` drops any agent that is not in
the list, and clears the focus if the focused pane is gone. Two rules keep it honest:

- the pane listing is required in `paf-client`, not best effort. A session list with no
  panes would read as "every agent died", so a failing `list-panes` aborts the report.
- an empty `live_panes` next to a non empty `sessions` means the sender does not know and
  reaps nothing. Both empty is the honest answer of a machine with no tmux server, and is
  what finally empties the sidebar.

Without the reap, an empty session list alone would not have helped: `snapshot` recreates
a group for every surviving agent, so a stale agent kept resurrecting its session heading.

## Identity model

tmux pane ids (`%42`) are unique per tmux **server** and are the **primary key** for an
agent, together with the machine and the socket that server listens on.
Session name, window index and window name travel along for display and for the
`switch-client -t` / `select-window` / `select-pane` round trip.

```
PaneRef { host, socket, session, window, window_name, pane }
```

`socket` is tmux's `#{socket_path}`. One machine can run several tmux servers
(`tmux -L other`), each numbering its panes from `%0`, so the host alone does not
identify a pane. It is also the scope of every session report: see "A report speaks for
one server" below.

`host` is the reporter's hostname, or `PAF_HOST` when set, shortened to the first
label. The daemon stores its own machine as the empty string, so a purely local setup
and a client predating remote support are indistinguishable on the wire.

Reporters resolve that name on their own: `/proc/sys/kernel/hostname` on Linux,
`hostname(1)` everywhere else, `HOSTNAME` last. `HOSTNAME` is a shell variable, so a
daemon started by WezTerm or tmux does not inherit it, and on macOS the `/proc` read
fails; without the `hostname(1)` step the daemon called itself `localhost` while the
pi extension called itself by its real name, and one machine split into a local group
holding the tmux sessions and a phantom `detached` group holding the agents. Matching
is therefore lenient too: case, domain and `localhost` never separate two reporters.

## Remote hosts

The daemon is the part bolted to the speakers and the window manager; the tmux plugin
and the pi extension are the parts that must sit next to the agents. So remote support
moves the reporters, not the daemon: an **ssh reverse tunnel** makes the local daemon
reachable from the remote machine.

```
Host workstation
    RemoteForward 7878 127.0.0.1:7878
```

The remote `paf-client` and pi extension then connect to `127.0.0.1:7878` on the remote
and land on the local daemon. Nothing listens on the remote, nothing is exposed, and
`Subscribe` streams `SwitchTo` back down the same connection. Chimes and WezTerm control
keep working because the daemon never left. `paf-client`, the tmux plugin and the pi
extension still have to be installed on the remote; that is not the daemon's job.

A second warning about the port already being forwarded, from a second ssh into the same
host, is harmless: the first tunnel still serves.

Three things follow from there being more than one tmux server:

- **Keying.** `%42` restarts at `%0` on every tmux server, so agents and sessions are
  keyed by `(host, socket, pane)` and `(host, socket, session)`. A `ReportSessions`
  replaces and reaps only its own server's entries, or one machine's report would read
  as "every agent everywhere died".
- **Routing.** `SubscribeRequest` carries the plugin's host and socket, and a `SwitchTo`
  goes only to matching subscribers. Broadcasting would make the remote tmux
  `switch-client` to a session name that only exists locally and land somewhere
  arbitrary; `switch-client` cannot cross sockets either, hence both.
- **Silence.** A dropped tunnel announces nothing, so a remote host that has said nothing
  for 90 s is dropped along with its agents. The local machine is never pruned this way:
  the liveness poll speaks for it, and a missing `paf-client` would otherwise empty the
  whole sidebar.

Remote reaping runs at the 30 s cadence of `listen.sh`, not the daemon's 5 s poll, since
`poll.rs` only knows the local tmux.

### Layout

One WezTerm window, one tab, one sidebar, one big pane. A second tab would scroll the
sidebar out of view and a second split would start a second daemon, so the big pane is
the only place work happens. The remote is reached by detaching the local tmux and
attaching the remote one in its place. Local agents keep running, keep reporting and keep
chiming; they are simply below the separator until you come back.

Because the target is always the same WezTerm pane, `wezterm.rs` needs no notion of hosts.

### Nesting

There are two ways to reach a remote tmux, and paf supports both.

**Swap.** Detach the local tmux and attach the remote one in its place. Local agents
keep running and keep chiming, they are simply below the separator until you come back.

**Nest.** Keep the local tmux attached and run the ssh in one of its windows, with the
remote tmux attached inside that pane. Both fleets stay reachable at once, and focus
reporting passes through the nesting for free: the outer tmux forwards focus to the ssh
pane's application, which is the inner tmux, so it fires its own `pane-focus-in`.

Nesting needs a **two-hop switch**. Telling the remote server to switch is not enough,
because it does so out of sight, behind whichever local window you are looking at. The
local doorway pane has to be raised too.

The daemon does not guess which pane that is. The local plugin declares it with a tmux
**window** option:

```bash
tmux set-option -w @paf-host rosella
```

`paf-client sessions` reads `#{@paf-host}` as a fifth field of the `list-panes -a` call
it already makes, and reports a `HostRoute` per doorway. tmux resolves a user option
through the pane's scope chain, so a window without it yields an empty field rather
than inheriting one.

A window option rather than a name or an index, because renaming or moving the window
must not break it, and because unsetting it is how the route retires:

```bash
sshpaf() {
	tmux set-option -w @paf-host "$1"
	ssh -R 7878:127.0.0.1:7878 "$1"
	tmux set-option -uw @paf-host      # no longer a doorway once ssh exits
}
```

Routes are declared by the tmux server whose panes they are, so that server's report
replaces them wholesale and the 5 s liveness poll retires a stale one within seconds.
A route from a host to itself is a loop and is ignored. With no route the switch falls
back to the single hop, which is exactly what the swap layout wants.

### Gateway sessions

The nested layout needs somewhere to run the ssh, and that session is plumbing: nothing
happens in it, and what is behind it is already on show as the remote host's own group.
It is hidden from the sidebar.

Derived rather than declared, so it cannot strand anything. A session is a gateway when
**every** window is a doorway, it holds **no agents**, and the hosts behind those
doorways are **currently reporting**. Each clause earns its place:

- every window, so adding an ordinary window brings the session back with nothing
  reconfigured. Several doorways to several machines still count, which is the
  one-gateway-many-remotes layout
- no agents, because an agent is never hidden whatever else is true
- currently reporting, so that when a tunnel dies and the remote is pruned its group
  disappears and the way back to it reappears in the same breath. That also covers
  `@paf-host` left set by hand after the ssh exited, which no wrapper can clean up

A session the plugin has not reported has no window count to compare against, and is
never hidden on a guess. `PAF_SHOW_GATEWAYS=1` keeps them all on show, and
`prefix + s` reaches them regardless.

### Reachability

A host is **reachable** when any of its sessions has an attached tmux client, which is
exactly when `switch-client` has something to switch. Groups are ordered reachable first
and a `detached` separator marks the boundary. Ordering on attachment rather than on "is
it remote" means the order follows the user: detaching the remote and coming home flips it
back with nothing configured, and it is meaningful on a machine that has never seen a
remote.

Rows below the separator render dimmed and activating one does nothing. Their state glyph
keeps its colour, because a green dot is still true and still the reason to look.

A detached tmux server also emits no focus events, so the pane that was focused when the
last client left would stay focused forever and silently suppress every chime on that
host. `apply_sessions` therefore clears the focus for a host with no attached session.
Detaching is the normal way into the remote workflow, so this is not an edge case.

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

The split itself lives in your wezterm config, outside this repo. `examples/wezterm_paf.lua`
is a stripped down, runnable reference containing only the paf relevant parts, hooked
into a `window-config-reloaded` handler:

- a new window gets a fixed width pane split off the left running `paf-daemon`, with the
  shell on the right left focused
- the daemon runs under a login shell that stays behind when it exits, so quitting the
  sidebar with `q` does not collapse the layout
- `wezterm.GLOBAL` remembers the sidebar pane so a second window does not try to start a
  second daemon, re-checked against the mux because `mux.get_pane` raises on a dead id.
  It also falls back to the narrowest pane of the active tab, because wezterm gives a
  pane no way to identify itself. The daemon no longer needs that guess, since it can
  mark its own pane title and ask which GUI can see it, but lua has no terminal to write
  an escape sequence to, so on this side the heuristic stays
- `window-resized` pins the sidebar back to its width, because wezterm otherwise
  rescales panes proportionally and the sidebar grows with the window

The width is a preference, not a constant. The sidebar adapts to whatever the split gives
it and truncates labels and branches with an ellipsis; 28 columns is comfortable unless
your branch names are long. A test renders the whole sidebar at 28, 30, 35 and 44 columns
to keep it that way.

`pane:split` takes a plain number for `size`: values `>= 1` are a cell count. The
`{ Cells = n }` table form belongs to the `SplitPane` key assignment, not to this API.

`DONE -> IDLE` is a **daemon-side** transition driven by `ReportFocus`: when the focused
pane matches an agent that is `DONE`, the daemon marks it seen. The pi extension never
needs to know about focus.

## Focus model

The daemon tracks **one focused pane per tmux server**, fed entirely by the tmux
plugin. Not one for the whole fleet: in the nested layout two panes are genuinely
focused at once, and which of them you are looking at is derived rather than raced
over. See "Frontmost" below.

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
report anything, and the liveness poll above is the backstop for that.

Focus reports also **heal stale locations**. An agent reports where it lives, but a
tmux session or window can be renamed at any time, and the agent only re-reads its
coordinates every few seconds. tmux is authoritative, so any focus or blur event
overwrites the stored `PaneRef` for that pane. Without this, renaming a session
leaves the agent stranded in a group under its old name, and the block highlight
never matches because the focused session no longer equals the agent's session.

### Frontmost

Several tmux servers can report a focused pane at the same time, and in the nested
layout that is the truth rather than a race: the outer tmux focuses the pane holding
the ssh, and forwards focus reporting *into* it, so the tmux running inside focuses one
of its own panes too. Both statements are correct. The innermost one is where you are.

`Inner::frontmost` follows the chain outward from this machine: take the pane focused
on a local tmux server, and while that pane is a declared doorway, step into whatever
the host behind it has focused. A cyclic `@paf-host` cannot spin it, since the walk is
capped.

With no local tmux focused there is nothing to start from. That is the swap layout,
where the local server is detached and only the remote reports, so a single claimant is
taken at face value and anything else is a guess not worth making.

Three things read the result, and all three were wrong before:

- the block highlight, which used to flicker between the doorway session and the pane
  inside it depending on which event arrived last
- `DONE -> IDLE`, which is now recomputed after every focus event rather than keyed off
  the event itself, because stepping into a doorway makes the pane nested inside it
  frontmost without that inner server reporting anything new
- chime suppression, so an agent that finishes behind a doorway you are not looking
  through stays unread and still chimes

A blur clears only its own server's entry, and only when it names the pane that server
still believes is focused. Two servers firing focus-out and focus-in in an unspecified
order can no longer clobber each other.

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
      PAF (Puny Agent Fleet)
             4 agents
━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━
 workstation                      <- host heading, only when >1 host reports
 fleetsuite                      ▐
   ○ 1 fleetsuite                ▐ <- scrollbar, only while the rows overflow
        fix/login                ▐
                                 │ <- blank line between sessions
 paf                             │ <- bg1: session of the focused pane
   ⣽ 1 paf                       │ <- bg2: the focused pane itself
        main                     │
   ● 2 logsanitiz                │ <- bg1
        feature/very-long-branch-…

──  detached  ─────────────────── <- everything below runs unattended
 thinkpad
 dotfiles
   ○ 1 dotfiles
        main

 v0.5.0 · 8db63e1                 <- pinned to the last row
```

- The heading is three rows: the title centred, the agent count centred below it,
  then a rule.
- Bold section heading per tmux session, and a host heading above the first session of
  each host. The host heading is suppressed while only one host reports, so a purely
  local sidebar looks exactly as it did before.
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
- Scrolling follows the keyboard cursor, and only selectable rows take it. A selection
  therefore drags its secondary lines along: the scroll goes far enough to reveal the
  counts line under a session and the branch line under an agent. Without that the
  bottom-most secondary line sat below the deepest reachable selection and could never
  be scrolled out from behind the version footer. Trailing blanks, separators and host
  headings belong to the *next* block and are excluded, so scrolling does not overshoot.
- Width adapts; labels and branches are truncated with an ellipsis.
- A `Scrollbar` covers the last column of the list area, and only while the rows
  overflow it: `▐` thumb over a `│` track, no arrow heads, since two of the few rows
  a short sidebar has would otherwise go to decoration. Rows still pad to the full
  width so a highlighted block reaches the edge underneath it, and the bar carries a
  foreground colour only, so ratatui patches the cell and the highlight shows through.
  Row text stops one column short while it is visible. The length handed to
  `ScrollbarState` is the number of scroll **positions** (`rows - viewport + 1`), not
  the number of rows: ratatui only puts the thumb against the far end when
  `position == content_length - 1`, so passing the row count left the thumb short of
  the bottom by a viewport height.
- The last row is reserved for `v<version> · <git hash>`, the hash baked in by
  `paf-daemon/build.rs`. Clicks on that row and on the padding above it are ignored.

## Repo layout

```
paf/
├── Cargo.toml              workspace, and `cargo install --git` entry point
├── package.json            pi package manifest, and `pi install git:` entry point
├── paf.tmux                tpm shim, hands over to tmux-plugin/paf.tmux
├── rustfmt.toml            hard_tabs
├── README.md
├── AGENTS.md
├── proto/paf.proto         schema, source of truth, read directly by every consumer
├── paf-proto/              build.rs + generated tonic bindings
├── paf-daemon/
├── paf-client/
├── pi-paf-extension/       TypeScript pi extension (index.ts)
├── tmux-plugin/            paf.tmux + scripts
├── examples/              wezterm_paf.lua, the sidebar split as a reference
├── assets/                 paf.svg logo, done.wav and request.wav
└── LICENSE
```

## Distribution

One repository, three installers, each satisfied by one conventional file at the root.
Nothing is published to npm and there is no submodule: every one of these tools clones
the whole repository anyway and only needs to be told where to look.

| Tool | Root file | Command |
|------|-----------|---------|
| cargo | `Cargo.toml` | `cargo install --git https://github.com/michaelrommel/paf paf-daemon paf-client` |
| pi | `package.json` | `pi install git:github.com/michaelrommel/paf@v0.5.0` |
| tpm | `paf.tmux` | `set -g @plugin 'michaelrommel/paf'` |

The `pi` manifest points at `pi-paf-extension/index.ts`, and `workspaces` is what makes
that work: pi runs `npm install` at the **clone root** after a git install, so the grpc
dependencies have to hoist into the root `node_modules` for Node to find them by walking
up from the extension file. Without it the clone succeeds and the extension dies on its
first `import * as grpc`.

`@earendil-works/pi-coding-agent` is an **optional** peer dependency: pi provides it at
runtime and the docs say not to bundle it, so it is not installed and `npm run typecheck`
reports it missing. Install it locally with `npm install --no-save
@earendil-works/pi-coding-agent` when a full typecheck is wanted.

| Audience | Route |
|----------|-------|
| developing | `"extensions": ["/path/to/paf"]` in `settings.json`, see Install below |
| a clone | `pi install /path/to/paf` |
| a stranger | `pi install git:github.com/michaelrommel/paf@v0.5.0` |

All three end up loading the same real path, which is what makes the hoisted
`node_modules` at the repository root resolvable.

The root `paf.tmux` exists only because tpm executes `*.tmux` at the top level of a
plugin directory and nothing deeper. It checks two things before handing over, because
tpm has no build step and updates the scripts (`prefix + U`) while cargo updates the
binary, so the two halves of one released protocol drift apart under two different
commands:

- `paf-client` missing, which is the normal state right after a tpm install
- `paf-client --version` disagreeing with the workspace version in `Cargo.toml`, on
  **major and minor only**. A patch release cannot change the protocol by definition,
  so comparing the full version cries wolf on every documentation fix: v0.3.1 was
  exactly that, and would have told every tpm user to reinstall a binary that had not
  changed a byte. Pre-release suffixes are stripped first, so `0.4.0-rc1` reduces to
  `0.4`

Both report through `tmux display-message`, which is best effort: during server startup
there may be no attached client and the message is dropped, while an interactive tpm
install shows it. Installing the binary afterwards needs nothing re-run, since
`find-client.sh` re-resolves on every hook.

Note that `find-client.sh` checks `PATH` **before** `target/release`, so a
`cargo install` on a machine where you also develop shadows your local build. Set
`PAF_CLIENT` in that case.

## Build

```bash
cargo build --workspace --release    # needs protoc on PATH
npm install                          # at the repo root, workspaces pull in the extension
npm run typecheck
```

## Install

pi extension, for development, pointed at the checkout from `settings.json`:

```json
{
  "extensions": ["/home/rommel/software/paf"]
}
```

pi reads the root `package.json` manifest from there and finds
`pi-paf-extension/index.ts`, the same route a git install takes, so development and
distribution agree.

A **symlink into `~/.pi/agent/extensions/` does not work**, and the failure is worth
remembering because it looks like a dependency problem rather than a path one. pi
resolves an extension path with `path.resolve`, never `realpath`, then hands it to
`jiti`. Module resolution therefore walks up from the *symlink*:

```
~/.pi/agent/extensions/paf/node_modules   <- traverses the symlink, so this one works
~/.pi/agent/extensions/node_modules       <- from here on, nowhere near the repo
~/.pi/agent/node_modules
...
```

Only the first candidate crosses back into the repository. That is why symlinking used
to work: `npm install` inside `pi-paf-extension/` put `node_modules` exactly there.
Moving to npm workspaces hoisted it to the repository root, one level above the symlink
target, out of reach of every candidate, and the extension started failing with
`Cannot find module '@grpc/grpc-js'`.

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
repeatedly is safe: the hooks are simply overwritten and a pid recorded in the global
tmux option `@paf-listen-pid` keeps a single listener per tmux server.

tmux is the registry for that guard because its scope is exactly one tmux server, and
because `flock`, which used to hold it, does not exist on macOS or the BSDs. There the
missing command failed the test, the guard read that as "already locked" and every
listener exited at once: sessions, focus and chimes all kept working, since those are
plain hooks, and only `SwitchTo` silently did nothing. A recorded pid can be reused, so
it is only believed when `ps` still shows `listen.sh` behind it.

Sidebar, in the left WezTerm pane:

```bash
paf-daemon
```

## Environment

| Variable            | Default            | Meaning                                    |
|---------------------|--------------------|--------------------------------------------|
| `PAF_ADDR`          | `127.0.0.1:7878`   | daemon listen / connect address            |
| `PAF_HOST`          | hostname           | name this machine reports itself under     |
| `PAF_LOG`           | `info`             | tracing filter                             |
| `PAF_LOG_FILE`      | unset              | log file; without it logs are dropped      |
| `PAF_CLIENT`        | autodetected       | path to `paf-client`, for the plugin and the poll |
| `PAF_WEZTERM_BIN`   | `wezterm.exe`      | wezterm binary the daemon drives           |
| `PAF_WEZTERM_PANE`  | discovered         | explicit wezterm pane id of the tmux side  |
| `PAF_WEZTERM_SOCKET`| newest gui-sock-*  | explicit wezterm GUI socket path            |
| `PAF_SHOW_GATEWAYS` | off                | `1` keeps ssh gateway sessions in the list |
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
- Tabs for indentation everywhere: TypeScript, shell, and Rust through
  `rustfmt.toml` (`hard_tabs = true`). Running `cargo fmt` without it silently
  reindents the whole workspace with spaces.
