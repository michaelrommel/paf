#!/usr/bin/env bash
# Report the pane to the paf daemon.
#
# tmux expands #{pane_id} in the hook command, so focus-in style hooks can name the
# pane explicitly. Without an argument the currently active pane is resolved instead,
# which is what the session and window hooks want.
#
# Invoked from tmux hooks, so it must never fail loudly or block.
set -uo pipefail

CLIENT="$("$(dirname "${BASH_SOURCE[0]}")/find-client.sh")"

if [ $# -gt 0 ] && [ -n "$1" ]; then
	exec "$CLIENT" focus --pane "$1" >/dev/null 2>&1
fi
exec "$CLIENT" focus >/dev/null 2>&1
