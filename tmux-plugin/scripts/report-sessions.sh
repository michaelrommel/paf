#!/usr/bin/env bash
# Report every tmux session to the paf daemon, so the sidebar can show sessions
# that have no agent running in them.
#
# Sent as a complete list, so a hook that never fires can only delay the update,
# never corrupt it. listen.sh repeats this on a slow timer as a backstop.
#
# Invoked from tmux hooks, so it must never fail loudly or block.
set -uo pipefail

CLIENT="$("$(dirname "${BASH_SOURCE[0]}")/find-client.sh")"
exec "$CLIENT" sessions >/dev/null 2>&1
