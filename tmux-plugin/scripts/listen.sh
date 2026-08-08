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

while true; do
	"$CLIENT" listen --client-id "tmux-$(id -u)" >/dev/null 2>&1 || true
	sleep 2
done
