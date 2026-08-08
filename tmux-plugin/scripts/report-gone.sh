#!/usr/bin/env bash
# Report that a pane has gone away, so its agent leaves the sidebar.
#
# This is the backstop for agents that never get to report GONE themselves, for
# example when the pane is killed outright. The pane no longer exists by the time
# this runs, so the id has to come from the hook rather than from tmux.
#
# Invoked from tmux hooks, so it must never fail loudly or block.
set -uo pipefail

[ $# -gt 0 ] && [ -n "$1" ] || exit 0

CLIENT="$("$(dirname "${BASH_SOURCE[0]}")/find-client.sh")"
exec "$CLIENT" gone --pane "$1" >/dev/null 2>&1
