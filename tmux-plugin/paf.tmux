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

# Resolve the physical directory, so that the plugin still finds its scripts and the
# paf-client binary when this file is reached through a symlink, which is the normal
# case when the checkout is linked into a tmux plugins directory.
CURRENT_DIR="$(cd -P "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
SCRIPTS="$CURRENT_DIR/scripts"

export PAF_CLIENT="${PAF_CLIENT:-$(
	"$SCRIPTS/find-client.sh"
)}"

tmux set-environment -g PAF_CLIENT "$PAF_CLIENT"

# Focus reporting. run-shell -b keeps tmux responsive while the report is in flight.
# tmux expands #{pane_id} in the hook command, which matters for the pane hooks:
# the pane that gained or lost focus is not necessarily the active one by the time
# the script runs.
for hook in after-select-pane after-select-window client-session-changed; do
	tmux set-hook -g "$hook" "run-shell -b '$SCRIPTS/report-focus.sh'"
done
tmux set-hook -g pane-focus-in "run-shell -b '$SCRIPTS/report-focus.sh #{pane_id}'"

# Fires when another pane takes over and, crucially, when the terminal window itself
# loses focus. Without this the daemon would think you are still watching a pane
# while you are in another application, and would suppress the completion chime.
# Requires `set -g focus-events on`.
tmux set-hook -g pane-focus-out "run-shell -b '$SCRIPTS/report-blur.sh #{pane_id}'"
tmux set-option -g focus-events on

# Single background listener per tmux server.
tmux run-shell -b "$SCRIPTS/listen.sh"
