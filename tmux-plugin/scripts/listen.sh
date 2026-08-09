#!/usr/bin/env bash
# Long running subscriber. Applies switch requests pushed by the paf daemon.
#
# Guarded so that repeated `run-shell` invocations (config reload, plugin reload)
# do not stack up listeners. Reconnects when the daemon restarts.
set -uo pipefail

SCRIPTS="$(cd -P "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
CLIENT="$("$SCRIPTS/find-client.sh")"

# Single listener per tmux server. tmux itself is the registry: the scope we want is
# exactly one tmux server, and a global option is readable by every later run-shell.
#
# This used to be `flock` on a lock file, which does not exist on macOS or the BSDs.
# There the missing command failed the test, the guard read that as "already locked"
# and every listener exited immediately, so switch requests from the sidebar were
# never applied while everything else kept working.
#
# A pid can be reused, so the recorded one is only believed when the process behind
# it still looks like this script.
LOCK_OPT="@paf-listen-pid"
running="$(tmux show-option -gqv "$LOCK_OPT" 2>/dev/null)"
if [ -n "${running:-}" ] && [ "$running" != "$$" ] && kill -0 "$running" 2>/dev/null; then
	case "$(ps -p "$running" -o args= 2>/dev/null)" in
	*listen.sh*) exit 0 ;;
	esac
fi
tmux set-option -g "$LOCK_OPT" "$$" 2>/dev/null || true
# Only the holder clears it, so an early exit above cannot unregister the listener
# that is actually running. The timer below is killed along with it, or a reload
# would leave one orphaned refresher per reload behind.
cleanup() {
	tmux set-option -gu "$LOCK_OPT" 2>/dev/null || true
	[ -n "${TIMER:-}" ] && kill "$TIMER" 2>/dev/null
	return 0
}
trap cleanup EXIT

# Refresh the session list on a slow timer. The hooks cover the common cases
# immediately; this is the backstop for anything they miss, and it also re-seeds
# the daemon after it restarts.
(
	while true; do
		sleep 30
		"$SCRIPTS/report-sessions.sh"
	done
) &
TIMER=$!

# The client id is a label for the daemon's log, not a key, but make it unique per
# machine anyway: with a remote host reporting through an ssh tunnel there are two
# tmux plugins talking to one daemon, and the same user has the same uid on both.
while true; do
	"$CLIENT" listen --client-id "tmux-$(id -u)@$(uname -n)" >/dev/null 2>&1 || true
	sleep 2
done
