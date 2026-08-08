#!/usr/bin/env bash
#
# paf tmux plugin.
#
# Wires tmux focus changes to the paf daemon and runs a background listener that
# applies switch requests coming back from the sidebar.
#
# Install with tpm:
#   set -g @plugin 'rommel/paf'
# or manually:
#   run-shell /path/to/paf/tmux-plugin/paf.tmux

set -euo pipefail

CURRENT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
SCRIPTS="$CURRENT_DIR/scripts"

export PAF_CLIENT="${PAF_CLIENT:-$(
	"$SCRIPTS/find-client.sh"
)}"

tmux set-environment -g PAF_CLIENT "$PAF_CLIENT"

# Focus reporting. run-shell -b keeps tmux responsive while the report is in flight.
for hook in after-select-pane after-select-window client-session-changed pane-focus-in; do
	tmux set-hook -g "$hook" "run-shell -b '$SCRIPTS/report-focus.sh'"
done

# Single background listener per tmux server.
tmux run-shell -b "$SCRIPTS/listen.sh"
