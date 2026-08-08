#!/usr/bin/env bash
# Long running subscriber. Applies switch requests pushed by the paf daemon.
#
# Guarded by a lock file so that repeated `run-shell` invocations (config reload,
# plugin reload) do not stack up listeners. Reconnects when the daemon restarts.
set -uo pipefail

LOCK="${TMPDIR:-/tmp}/paf-listen-$(id -u).lock"
exec 9>"$LOCK"
if ! flock -n 9; then
	exit 0
fi

CLIENT="$("$(dirname "${BASH_SOURCE[0]}")/find-client.sh")"
SCRIPTS="$(cd -P "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

# Refresh the session list on a slow timer. The hooks cover the common cases
# immediately; this is the backstop for anything they miss, and it also re-seeds
# the daemon after it restarts.
(
	while true; do
		sleep 30
		"$SCRIPTS/report-sessions.sh"
	done
) &

while true; do
	"$CLIENT" listen --client-id "tmux-$(id -u)" >/dev/null 2>&1 || true
	sleep 2
done
