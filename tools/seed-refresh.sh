#!/usr/bin/env bash
# Historical wrapper; implementation lives in `glyph` (`cargo glyph wt seed-refresh`).
set -euo pipefail
unset CARGO_TARGET_DIR
root=$(git rev-parse --show-toplevel 2>/dev/null || (cd "$(dirname "$0")/.." && pwd))
cd "$root"
exec cargo glyph wt seed-refresh "$@"
