#!/usr/bin/env bash
# Report the currently active pane to the paf daemon.
# Invoked from tmux hooks, so it must never fail loudly or block.
set -uo pipefail

CLIENT="$("$(dirname "${BASH_SOURCE[0]}")/find-client.sh")"
exec "$CLIENT" focus >/dev/null 2>&1
