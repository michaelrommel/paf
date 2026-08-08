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
# Pane hooks use #{hook_pane}, the pane the hook fired for. #{pane_id} resolves to
# whatever pane is active by the time the backgrounded script runs, which for
# pane-exited is a different pane entirely.
for hook in after-select-pane after-select-window client-session-changed; do
	tmux set-hook -g "$hook" "run-shell -b '$SCRIPTS/report-focus.sh'"
done
tmux set-hook -g pane-focus-in "run-shell -b '$SCRIPTS/report-focus.sh #{hook_pane}'"

# Fires when another pane takes over and, crucially, when the terminal window itself
# loses focus. Without this the daemon would think you are still watching a pane
# while you are in another application, and would suppress the completion chime.
# Requires `set -g focus-events on`.
tmux set-hook -g pane-focus-out "run-shell -b '$SCRIPTS/report-blur.sh #{hook_pane}'"
tmux set-option -g focus-events on

# Agents normally announce their own departure, but a pane that is killed outright
# never gets the chance, and the entry would linger in the sidebar forever.
tmux set-hook -g pane-exited "run-shell -b '$SCRIPTS/report-gone.sh #{hook_pane}'"

# The full tmux session list, so sessions without any agent are still visible.
# The list is sent whole rather than as deltas, so a hook that does not fire can
# only delay the update. listen.sh refreshes on a slow timer as a backstop.
#
# Hook names vary between tmux versions, so an unknown one must not abort the
# rest of this script.
for hook in session-created session-closed session-renamed \
	after-new-session after-new-window after-kill-pane after-split-window \
	after-rename-session client-session-changed window-linked window-unlinked; do
	tmux set-hook -ga "$hook" "run-shell -b '$SCRIPTS/report-sessions.sh'" 2>/dev/null || true
done

# Seed the list immediately, rather than waiting for the first hook.
tmux run-shell -b "$SCRIPTS/report-sessions.sh"

# Single background listener per tmux server.
tmux run-shell -b "$SCRIPTS/listen.sh"
