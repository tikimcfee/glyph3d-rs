#!/usr/bin/env bash
# Historical wrapper; implementation lives in `glyph` (`cargo glyph private-names`).
set -euo pipefail
unset CARGO_TARGET_DIR
root=$(cd "$(dirname "$0")/.." && pwd)
has_root=0
want_help=0
for arg in "$@"; do
    case "$arg" in
        --root|--root=*) has_root=1 ;;
        -h|--help) want_help=1 ;;
    esac
done
extra=()
if [[ "$has_root" -eq 0 && "$want_help" -eq 0 ]]; then
    extra=(--root "$root")
fi
exec cargo run --quiet --release --manifest-path "$root/Cargo.toml" -p glyph -- private-names "${extra[@]}" "$@"
