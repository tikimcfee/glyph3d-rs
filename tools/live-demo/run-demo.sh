#!/usr/bin/env bash
# Outer hidden-KWin launcher for the Live-Stage Lab end-to-end demo.
# Delegates to `tools/stage-relax.sh --export REV --work DIR --hidden ...` so every run
# shares the warm Relax cache at a stable export path (`rsync --checksum`) and holds
# the GPU lock (`cargo glyph gpu-run`).
set -euo pipefail

REPO="$(cd -P "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
MODE="full"
REV="HEAD"
WORKING_TREE=0
WORK="${STAGE_RELAX_WORK:-}"
OUT_DIR=""
TIMEOUT=600

usage() {
    cat <<'USAGE'
usage: tools/live-demo/run-demo.sh [--mode m1|m2|full|os] [--rev GIT_REV | --working-tree] [--work DIR] [--out DIR] [--timeout SECS]
USAGE
}

while [ $# -gt 0 ]; do
    case "$1" in
        --mode) MODE="$2"; shift 2 ;;
        --rev) REV="$2"; WORKING_TREE=0; shift 2 ;;
        --working-tree) WORKING_TREE=1; shift ;;
        --work) WORK="$2"; shift 2 ;;
        --out) OUT_DIR="$2"; shift 2 ;;
        --timeout) TIMEOUT="$2"; shift 2 ;;
        -h|--help) usage; exit 0 ;;
        *) echo "unknown option: $1" >&2; usage >&2; exit 2 ;;
    esac
done

case "$MODE" in
    m1|m2|full|os) ;;
    *) echo "unknown mode: $MODE (expected m1|m2|full|os)" >&2; exit 2 ;;
esac

if [ "$WORKING_TREE" -eq 1 ]; then
    SHA="worktree"
else
    SHA="$(git -C "$REPO" rev-parse --verify --short "$REV^{commit}")"
fi
OUT_BASE="${WORK:-${XDG_CACHE_HOME:-$HOME/.cache}/glyph-stage-relax}"
OUT_DIR="${OUT_DIR:-$OUT_BASE/demo-$MODE-$SHA}"
mkdir -p "$OUT_DIR"

echo "live-demo: mode=$MODE rev=$([ "$WORKING_TREE" -eq 1 ] && echo working-tree || echo "$REV") sha=$SHA work=${WORK:-<default>} out=$OUT_DIR"
if command -v nvidia-smi >/dev/null 2>&1; then
    nvidia-smi --query-gpu=memory.used,memory.free --format=csv,noheader || true
fi

export DEMO_MODE="$MODE"
export DEMO_SHA="$SHA"
export DEMO_OUT="$OUT_DIR"
export DEMO_REPO="$REPO"

ARGS=()
if [ -n "$WORK" ]; then
    ARGS+=(--work "$WORK")
fi
if [ "$WORKING_TREE" -eq 0 ]; then
    ARGS+=(--export "$REV")
fi

exec "$REPO/tools/stage-relax.sh" \
    "${ARGS[@]}" \
    --inspect \
    --timeout "$TIMEOUT" \
    --hidden "$REPO/tools/live-demo/scenario.sh"
