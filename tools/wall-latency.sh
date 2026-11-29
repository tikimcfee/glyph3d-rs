#!/usr/bin/env bash
# tools/wall-latency.sh — keypress-to-glyph latency of the wall (`app.latency`), measured.
#
# Starts an isolated scratch g3d-termd + glyph3d-native --wall in namespace `lat` under
# /tmp/g3d-lat-$$, runs `cat` in its first terminal (so the echo is the kernel's tty echo,
# not a shell's line editor), types N single keys with a pause between them, and prints the
# window's `app.latency` line: key sent → echo taken in → frame drawn → frame presented, in
# ms (p50/p95/max), and the frames presented before the echo's. It kills only the PIDs it
# started. Usage: tools/wall-latency.sh [keys=40] [gap_ms=120]; LAT_SHELL=1 types into the
# login shell instead of `cat` (its line editor's echo, closer to what a person types into).
#
# The window must be on screen and not covered: a covered window presents nothing, and its
# frames are drawn offscreen instead.

set -uo pipefail

REPO_ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$REPO_ROOT"
export PATH="${HOME}/.local/bin:${PATH}"

BIN="${GLYPH_RENDERER:-$REPO_ROOT/target/release/glyph3d-native}"
WALLCTL="$REPO_ROOT/target/release/wallctl"
G3D="${HOME}/.local/bin/g3d"
NS="lat"
KEYS="${1:-40}"
GAP_MS="${2:-120}"

if [[ ! -x "$BIN" || ! -x "$WALLCTL" ]]; then
    echo "ERR: missing $BIN or $WALLCTL (build --release -p glyph3d-native -p wall-control first)" >&2
    exit 1
fi

D="/tmp/g3d-lat-$$"
mkdir -m 700 -p "$D"
export G3D_TERMD_DIR="$D"
LOG="$REPO_ROOT/target/glyph-scratch/wall-latency.log"
mkdir -p "$(dirname "$LOG")"

WALL_PID=""
cleanup() {
    "$WALLCTL" --ns "$NS" app.quit >/dev/null 2>&1 || true
    if [[ -n "$WALL_PID" ]]; then
        for _ in $(seq 1 40); do
            kill -0 "$WALL_PID" 2>/dev/null || break
            sleep 0.05
        done
        kill "$WALL_PID" 2>/dev/null || true
        wait "$WALL_PID" 2>/dev/null || true
    fi
    if [[ -x "$G3D" ]]; then
        "$G3D" --ns "$NS" stop >/dev/null 2>&1 || true
    fi
    rm -rf "$D"
}
trap cleanup EXIT INT TERM
ctl() { "$WALLCTL" --ns "$NS" "$@"; }

(cd "$D" && "$BIN" --wall --wall-ns "$NS") >"$LOG" 2>&1 &
WALL_PID=$!
for _ in $(seq 1 240); do
    ctl app.where 2>/dev/null | grep -q "^terminal t1 " && break
    sleep 0.05
done
ctl wall.focus t1 >/dev/null
sleep 0.8
if [[ "${LAT_SHELL:-0}" != 1 ]]; then
    ctl app.type "exec cat" >/dev/null
    ctl app.key Enter >/dev/null
    sleep 0.8
fi
ctl app.latency reset >/dev/null
# LAT_IDLE=<s>: first report how many frames an untouched wall presents in that long.
if [[ -n "${LAT_IDLE:-}" ]]; then
    sleep "$LAT_IDLE"
    echo "idle: $(ctl app.latency reset)"
fi

GAP="$(awk "BEGIN{print $GAP_MS/1000}")"
letters=(a s d f j k l g h e)
for i in $(seq 1 "$KEYS"); do
    ctl app.type "${letters[$((i % ${#letters[@]}))]}" >/dev/null
    sleep "$GAP"
done
sleep 0.3
ctl app.latency
