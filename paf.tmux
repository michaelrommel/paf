#!/usr/bin/env bash
#
# tpm entry point.
#
# tpm executes every `*.tmux` at the top level of a plugin directory and nothing
# deeper, so a repository whose plugin lives in a subdirectory needs this hand over.
# Installing the plugin by symlinking `tmux-plugin/` and calling its own `paf.tmux`
# from `tmux.conf` skips this file entirely, which is the recommended route.
#
# tpm has no build step, so the binaries are a separate manual command. That is not
# an oversight: compiling Rust from a tmux startup hook would be a bad idea. The
# scripts re-resolve `paf-client` on every hook, so installing it afterwards heals by
# itself and nothing here needs to be re-run.

set -uo pipefail

ROOT="$(cd -P "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
SCRIPTS="$ROOT/tmux-plugin/scripts"

INSTALL_CMD="cargo install --git https://github.com/michaelrommel/paf paf-daemon paf-client"

# Best effort. During tmux server startup there may be no client attached yet and
# the message is dropped; when tpm installs interactively (prefix + I) it shows.
note() {
	tmux display-message "paf: $1" 2>/dev/null || true
}

# The major and minor of a version, with any pre-release suffix dropped first so
# that 0.4.0-rc1 and 0.4-rc1 both reduce to 0.4.
series() {
	printf '%s' "${1%%-*}" | cut -d. -f1,2
}

CLIENT="$("$SCRIPTS/find-client.sh")"

if ! command -v "$CLIENT" >/dev/null 2>&1 && [ ! -x "$CLIENT" ]; then
	note "paf-client not found. Run: $INSTALL_CMD"
else
	# The plugin and paf-client share proto/paf.proto and are released together, but
	# tpm updates the scripts (prefix + U) while cargo updates the binary, so the two
	# can drift apart. Today the scripts only pass flags and a skew is harmless; the
	# day a new subcommand appears it would fail silently instead.
	#
	# Only the major and minor are compared. A patch release cannot change the
	# protocol by definition, so testing the full version cries wolf on every docs
	# fix: v0.3.1 was exactly that, and would have told every tpm user to reinstall
	# a binary that had not changed a byte.
	want="$(sed -n 's/^version = "\(.*\)"/\1/p' "$ROOT/Cargo.toml" | head -1)"
	have="$("$CLIENT" --version 2>/dev/null | awk '{print $NF}')"
	if [ -n "$want" ] && [ -n "$have" ] && [ "$(series "$want")" != "$(series "$have")" ]; then
		note "paf-client $have but plugin needs $(series "$want").x. Run: $INSTALL_CMD"
	fi
fi

exec "$ROOT/tmux-plugin/paf.tmux"
