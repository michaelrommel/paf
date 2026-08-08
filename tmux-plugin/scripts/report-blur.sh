#!/usr/bin/env bash
# Report that a pane lost focus.
#
# tmux fires pane-focus-out both when another pane takes over and when the terminal
# window itself loses focus, which is the case the daemon cannot otherwise see. The
# pane id is passed explicitly because by the time this runs the active pane may
# already be a different one.
#
# Invoked from tmux hooks, so it must never fail loudly or block.
set -uo pipefail

[ $# -gt 0 ] && [ -n "$1" ] || exit 0

CLIENT="$("$(dirname "${BASH_SOURCE[0]}")/find-client.sh")"
exec "$CLIENT" blur --pane "$1" >/dev/null 2>&1
