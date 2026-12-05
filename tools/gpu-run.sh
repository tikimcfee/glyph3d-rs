#!/usr/bin/env bash
# tools/gpu-run.sh CMD... — run CMD holding this repository's GPU lock, so worktrees building in parallel run
# their GPU-using suites (cargo glyph test, nextest over the workspace, the landing check) one at a time: on a GPU
# shared with other work, several at once fail with out-of-memory that says nothing about the change.
# Uses flock(1) where it exists (Linux); without it, runs CMD unlocked and says so.
# Find tools/ from the checkout this runs in (a runner may execute a copy of the script elsewhere,
# e.g. `agent run`), falling back to the script's own directory.
TOOLS="$(git rev-parse --show-toplevel 2>/dev/null)/tools"
[ -f "$TOOLS/worktree/common.sh" ] || TOOLS=$(cd "$(dirname "$0")" && pwd)
source "$TOOLS/worktree/common.sh"
lock="${XDG_RUNTIME_DIR:-${TMPDIR:-/tmp}}/$REPO-gpu.lock"
if command -v flock >/dev/null; then
  echo "gpu-run: waiting for $lock ($*)" >&2
  exec flock "$lock" "$@"
fi
echo "gpu-run: no flock here; running unlocked ($*)" >&2
exec "$@"
