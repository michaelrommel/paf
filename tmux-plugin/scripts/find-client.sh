#!/usr/bin/env bash
# Locate the paf-client binary. Prefers $PAF_CLIENT, then PATH, then a local build.
set -euo pipefail

if [ -n "${PAF_CLIENT:-}" ] && [ -x "${PAF_CLIENT}" ]; then
	echo "$PAF_CLIENT"
	exit 0
fi

if command -v paf-client >/dev/null 2>&1; then
	command -v paf-client
	exit 0
fi

# Resolve the physical path so that a symlinked plugin directory still leads back to
# the checkout that holds target/.
ROOT="$(cd -P "$(dirname "${BASH_SOURCE[0]}")/.." && cd .. && pwd)"
for candidate in "$ROOT/target/release/paf-client" "$ROOT/target/debug/paf-client"; do
	if [ -x "$candidate" ]; then
		echo "$candidate"
		exit 0
	fi
done

echo "paf-client" # last resort, will fail loudly when invoked
