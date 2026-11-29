#!/usr/bin/env bash
# Switch the wall between live editing (relax) and compiled, from this tree.
#
# Usage:
#   tools/wall-mode.sh live|compiled|finish [--ns NAME] [--here]
#
#   From any shell this is the whole launch: unless it already runs in a
#   terminal of the `wall-host` termd namespace, it opens one there
#   (`wall-<ns>-<mode>`, numbered if taken), runs itself in it, prints how to
#   read its output, and returns. `--here` runs it in this shell instead.
#
#   live      boot this tree under relax (tools/wall-relax.sh): edits saved in
#             it patch into the running wall
#   compiled  start the installed build as it is
#   finish    build this tree, install it (tools/wall-install.sh), start that
#             build: the end of a round of live edits
#
# The wall's mode button (`wall.mode`, the topbar's `edit live` / `live ·
# finish`) runs this in a terminal of the `wall-host` termd namespace, and that
# terminal then hosts the new wall: `wallctl wall.mode` names it, and
# `g3d --ns wall-host capture <id>` prints its output. It can be run by hand
# the same way, or from any shell.
#
# The new wall starts beside the one it replaces (GLYPH_WALL_TAKEOVER=1): once
# it has booted it asks the old one to quit and takes the namespace over, with
# its terminals and layout. Until then the old wall stays, and it stays for
# good if the build fails or the new wall never comes up; this script tells it
# so (`wall.mode failed`) and keeps its terminal open for an hour so what went
# wrong can be read.
#
# Environment: what tools/wall-relax.sh and tools/wall-install.sh read
# (GLYPH_RELAX, G3D_APP_DIR, G3D_BIN_DIR, G3D_PREFIX, G3D_TERMD_DIR).

set -uo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
MODE="${1:-}"
shift || true
NS="rs-wall"
HERE=0
while [[ $# -gt 0 ]]; do
    case "$1" in
        --ns) NS="${2:?--ns takes a namespace}"; shift 2 ;;
        --ns=*) NS="${1#--ns=}"; shift ;;
        --here) HERE=1; shift ;;
        -h|--help) sed -n '2,33p' "${BASH_SOURCE[0]}" | sed 's/^# \{0,1\}//'; exit 0 ;;
        *) echo "error: unknown argument '$1' (see --help)" >&2; exit 2 ;;
    esac
done
case "$MODE" in
    live|compiled|finish) ;;
    -h|--help) sed -n '2,33p' "${BASH_SOURCE[0]}" | sed 's/^# \{0,1\}//'; exit 0 ;;
    *) echo "error: the mode is live, compiled or finish, not '${MODE}'" >&2; exit 2 ;;
esac

# Started by a window from the Dock, the PATH can be the bare system one:
# cargo, relax's toolchain and g3d-termd live in these.
for d in "$HOME/.local/bin" "$HOME/.cargo/bin" /opt/homebrew/bin /usr/local/bin; do
    [[ -d "$d" && ":$PATH:" != *":$d:"* ]] && PATH="$d:$PATH"
done
export PATH

if [[ -x "$REPO_ROOT/target/release/wallctl" ]]; then
    WALLCTL="$REPO_ROOT/target/release/wallctl"
else
    WALLCTL="$(command -v wallctl || echo wallctl)"
fi
# Not in a wall-host terminal (and not told --here): open one and run there.
if [[ "$HERE" -eq 0 && "${G3D_TERMD_SOCKET:-}" != *termd-wall-host.sock ]]; then
    G3D="$(command -v g3d || echo "$HOME/.local/bin/g3d")"
    taken="$("$G3D" --ns wall-host ls 2>/dev/null | awk '{print $1}')"
    id="wall-${NS}-${MODE}"
    n=2
    while grep -qx -- "$id" <<<"$taken"; do
        id="wall-${NS}-${MODE}-${n}"
        n=$((n + 1))
    done
    "$G3D" --ns wall-host new "$id" --cwd "$REPO_ROOT" -- /bin/bash "$REPO_ROOT/tools/wall-mode.sh" "$MODE" --ns "$NS" --here >/dev/null \
        || { echo "error: could not open a wall-host terminal for it" >&2; exit 1; }
    echo "[wall-mode] $MODE for $NS is starting in wall-host terminal $id"
    echo "[wall-mode] its output: g3d --ns wall-host capture $id"
    exit 0
fi

LOG_HINT="g3d --ns wall-host capture ${G3D_TERMD_ID:-<this terminal>}"

say() {
    echo "[wall-mode] $*"
    "$WALLCTL" --ns "$NS" wall.mode report "$*" >/dev/null 2>&1 || true
}

fail() {
    echo "[wall-mode] FAILED: $*"
    "$WALLCTL" --ns "$NS" wall.mode failed "$* (log: $LOG_HINT)" >/dev/null 2>&1 || true
    echo "[wall-mode] this terminal stays open for an hour so the above can be read; Enter closes it"
    read -r -t 3600 _ || true
    exit 1
}

installed_binary() {
    if [[ "$(uname -s)" == Darwin ]]; then
        echo "${G3D_APP_DIR:-$HOME/Applications}/Glyph3D Wall.app/Contents/MacOS/glyph3d-native"
    else
        echo "${G3D_PREFIX:-$HOME/.local}/bin/glyph3d-native"
    fi
}

echo "[wall-mode] $MODE for namespace $NS from $REPO_ROOT, $(date '+%Y-%m-%d %H:%M:%S')"

if [[ "$MODE" == finish ]]; then
    say "building and installing $REPO_ROOT"
    "$REPO_ROOT/tools/wall-install.sh" || fail "the build or the install failed"
fi

export GLYPH_WALL_TAKEOVER=1
if [[ -n "${G3D_TERMD_ID:-}" ]]; then
    export GLYPH_WALL_LOG="$LOG_HINT"
else
    unset GLYPH_WALL_LOG
fi
STATUS=0
if [[ "$MODE" == live ]]; then
    export GLYPH_WALL_MODE=live GLYPH_WALL_TREE="$REPO_ROOT"
    say "booting $REPO_ROOT under relax; this wall stays until it is up"
    "$REPO_ROOT/tools/wall-relax.sh" --ns "$NS" || STATUS=$?
else
    unset GLYPH_WALL_MODE GLYPH_WALL_TREE
    BIN="$(installed_binary)"
    [[ -x "$BIN" ]] || fail "no installed build at $BIN (finish installs one)"
    say "starting the installed build"
    "$BIN" --wall --wall-ns "$NS" || STATUS=$?
fi

# A wall that took over and was later quit exits 0. Any other end is worth
# reading: a boot that failed (the old wall is still up and is told), or a
# crash after the takeover (nothing is listening).
[[ "$STATUS" -eq 0 ]] || fail "the new wall exited with status $STATUS"
echo "[wall-mode] the wall exited normally"
