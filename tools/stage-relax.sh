#!/usr/bin/env bash
# Stage as a Relax live session: Stage's own source runs under makepad's `relax` JIT, so a saved
# edit to a Stage source file patches the running Stage (crates/glyph-host/src/live/tree.rs), and
# `stagectl live ...` can load guest modules. See --help.
set -euo pipefail
# (a `$(...)` keeps -e: without this a failed step inside export_tree would run on)
shopt -s inherit_errexit

usage() {
    cat <<'USAGE'
usage: tools/stage-relax.sh [options] [-- STAGE_ARGS...]     run Stage live in this session
       tools/stage-relax.sh [options] --hidden SCRIPT         run SCRIPT against a hidden live Stage
       tools/stage-relax.sh [options] --check                 type- and borrow-check only

Runs `relax run --allow-c glyph-host` from a source tree. Relax compiles Stage from source,
watches the tree, and applies each saved edit to the running process or refuses it.

  --export REV     run an export of commit REV (`git archive` into WORK/src) instead of the
                   working tree: the run is tied to that commit and sees nobody's unsaved work.
                   The export is made holding the repository's GPU lock, so it never lands
                   under a Stage that is running from WORK/src
  --work DIR       where the export and Relax's cache live
                   (default: $STAGE_RELAX_WORK, else ${XDG_CACHE_HOME:-~/.cache}/glyph-stage-relax)
  --ns NAME        the terminal group Stage starts in (default: live-<pid>)
  --shared-config  foreground: share the default `stage.json` and `live/` dir instead of auto-enabling `--stage-isolated` for non-`default` namespaces
  --inspect        turn on Relax's inspect endpoint (`relax inspect <pid> ...`)
  --hidden SCRIPT  start a virtual KWin session (nothing shows on screen) holding the
                   repository's GPU lock, with every path private; boot Stage, wait for its
                   control socket, run SCRIPT, then stop Stage by PID and its terminal daemon.
                   SCRIPT gets: STAGE_SOCKET, STAGE_PID, STAGE_NS, STAGE_SRC (the tree that
                   runs), STAGE_DIR (private scratch, removed afterwards), STAGE_LOG, STAGECTL,
                   and RELAX_LIVE_LOG (Relax's verdict log, one JSON line per edit)
  --timeout SECS   --hidden: end the session after SECS (default 600)
  --check          `relax check --allow-c glyph-host`: the only compiler that sees `cfg(relax)` code
  -h, --help       print this help

relax is $GLYPH_RELAX, else makepad/target/release/relax beside this repository's main
checkout. stagectl is $STAGECTL, else target/debug/stagectl, else target/release/stagectl of
this checkout (`cargo build -p glyph-port --bin stagectl`).

Exit codes: 0 ok, 1 a run failed (Stage did not come up, SCRIPT failed), 2 usage error.
USAGE
}

die_usage() {
    echo "stage-relax: $1" >&2
    usage >&2
    exit 2
}

fail() {
    echo "stage-relax: $1" >&2
    exit 1
}

ROOT="$(cd -P "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
ORIG_ARGS=("$@")

# export_tree REV WORK: `git archive` of REV into WORK/src; prints that path. Always called
# holding the repository's GPU lock: a Stage running from WORK/src would take the new files as
# live edits, and the lock is what says no Stage is running.
export_tree() {
    local rev src="$2/src" new="$2/src.new"
    rev="$(git -C "$ROOT" rev-parse --verify --short "$1^{commit}")" || fail "'$1' is not a commit"
    rm -rf "$new" || return 1
    mkdir -p "$new" "$src" || return 1
    # (pipefail: a failed archive fails the step, and the half-written tree is never synced)
    git -C "$ROOT" archive "$rev" | tar -x -C "$new" || return 1
    # One path for every export, with unchanged files left untouched: Relax's cache stays warm.
    rsync -a --delete --checksum "$new/" "$src/" || return 1
    rm -rf "$new"
    echo "stage-relax: source is an export of $rev at $src" >&2
    echo "$src"
}

# ---- inside the hidden session: boot, wait, run the scenario, stop --------------------------
inner() {
    # (globals: the EXIT trap below reads them)
    rc=0
    pid=""
    d="$(mktemp -d "/tmp/stage-relax.XXXXXX")"
    chmod 700 "$d"
    mkdir -p -m 0700 "$d/home" "$d/state" "$d/config" "$d/cache" "$d/termd"
    cleanup() {
        if [ -n "$pid" ] && kill -0 "$pid" 2>/dev/null; then
            kill -TERM "$pid" 2>/dev/null || true
            for i in $(seq 1 300); do
                kill -0 "$pid" 2>/dev/null || break
                sleep 0.1
            done
            kill -KILL "$pid" 2>/dev/null || true
        fi
        G3D_TERMD_DIR="$d/termd" g3d --ns "$SR_NS" stop >/dev/null 2>&1 || true
        rm -rf "$d"
    }
    trap cleanup EXIT
    if [ -n "$SR_EXPORT" ]; then
        SR_SRC="$(export_tree "$SR_EXPORT" "$SR_WORK")" || exit 1
        [ -f "$SR_SRC/Cargo.toml" ] || { echo "stage-relax: the export at '$SR_SRC' is not a source tree" >&2; exit 1; }
    fi

    # The toolchain and Relax's git store stay the person's; everything Stage writes is private.
    export CARGO_HOME="${CARGO_HOME:-$HOME/.cargo}" RUSTUP_HOME="${RUSTUP_HOME:-$HOME/.rustup}"
    export RELAX_HOME="${RELAX_HOME:-$HOME/.relax}"
    export HOME="$d/home" XDG_STATE_HOME="$d/state" XDG_CONFIG_HOME="$d/config" XDG_CACHE_HOME="$d/cache"
    export G3D_TERMD_DIR="$d/termd" GLYPH_NO_FLEET=1
    export RELAX_CACHE_DIR="$SR_CACHE" RELAX_LIVE_LOG="$d/relax-live.jsonl"
    [ "$SR_INSPECT" = 1 ] && export MAKEPAD_REMOTE=1

    export STAGE_SOCKET="$d/c.sock" STAGE_NS="$SR_NS" STAGE_SRC="$SR_SRC" STAGE_DIR="$d"
    export STAGE_LOG="$d/stage.log" STAGECTL="$SR_STAGECTL"
    t0=$(date +%s.%N)
    (cd "$SR_SRC" && exec "$SR_RELAX" run --allow-c glyph-host -- \
        --stage-ns "$SR_NS" --stage-socket "$STAGE_SOCKET" --stage-wayland none) >"$STAGE_LOG" 2>&1 &
    pid=$!
    export STAGE_PID="$pid"
    up=0
    for i in $(seq 1 3000); do
        if [ -S "$STAGE_SOCKET" ] && "$STAGECTL" --socket "$STAGE_SOCKET" ping >/dev/null 2>&1; then
            up=1
            break
        fi
        kill -0 "$pid" 2>/dev/null || break
        sleep 0.1
    done
    if [ "$up" != 1 ]; then
        echo "stage-relax: Stage did not answer on its control socket; the end of its log:" >&2
        tail -30 "$STAGE_LOG" >&2
        exit 1
    fi
    echo "stage-relax: live Stage up in $(echo "$(date +%s.%N) - $t0" | bc) s (pid $pid, source $SR_SRC)" >&2
    "$SR_SCRIPT" || rc=$?
    exit "$rc"
}

if [ -n "${STAGE_RELAX_INNER:-}" ]; then
    inner
fi

# ---- arguments -------------------------------------------------------------------------------
EXPORT_REV=""
WORK="${STAGE_RELAX_WORK:-${XDG_CACHE_HOME:-$HOME/.cache}/glyph-stage-relax}"
NS="live-$$"
SHARED_CONFIG=0
INSPECT=0
HIDDEN=""
TIMEOUT=600
CHECK=0
STAGE_ARGS=()
while [ $# -gt 0 ]; do
    case "$1" in
        --export) [ $# -ge 2 ] || die_usage "--export requires a revision"; EXPORT_REV="$2"; shift 2 ;;
        --work) [ $# -ge 2 ] || die_usage "--work requires a directory"; WORK="$2"; shift 2 ;;
        --ns) [ $# -ge 2 ] || die_usage "--ns requires a name"; NS="$2"; shift 2 ;;
        --shared-config) SHARED_CONFIG=1; shift ;;
        --inspect) INSPECT=1; shift ;;
        --hidden) [ $# -ge 2 ] || die_usage "--hidden requires a script"; HIDDEN="$2"; shift 2 ;;
        --timeout) [ $# -ge 2 ] || die_usage "--timeout requires seconds"; TIMEOUT="$2"; shift 2 ;;
        --check) CHECK=1; shift ;;
        -h|--help) usage; exit 0 ;;
        --) shift; STAGE_ARGS=("$@"); break ;;
        *) die_usage "unknown argument '$1'" ;;
    esac
done

# ---- relax, the source tree, the cache ---------------------------------------------------------
if [ -n "${GLYPH_RELAX:-}" ]; then
    RELAX="$GLYPH_RELAX"
else
    COMMON="$(git -C "$ROOT" rev-parse --path-format=absolute --git-common-dir)"
    RELAX="$(dirname "$(dirname "$COMMON")")/makepad/target/release/relax"
fi
[ -x "$RELAX" ] || fail "no executable relax at $RELAX (set GLYPH_RELAX)"

mkdir -p "$WORK"
WORK="$(cd "$WORK" && pwd)"
CACHE="$WORK/rcache"
mkdir -p "$CACHE"

SRC="$ROOT"
if [ -n "$EXPORT_REV" ] && [ -z "$HIDDEN" ]; then
    if [ -z "${STAGE_RELAX_LOCKED:-}" ]; then
        # (the export and what runs from it both happen holding the lock)
        cd "$ROOT"
        STAGE_RELAX_LOCKED=1 exec cargo glyph gpu-run "$ROOT/tools/stage-relax.sh" "${ORIG_ARGS[@]}"
    fi
    SRC="$(export_tree "$EXPORT_REV" "$WORK")" || fail "the export of '$EXPORT_REV' failed"
    [ -f "$SRC/Cargo.toml" ] || fail "the export at '$SRC' is not a source tree"
fi

if [ "$CHECK" = 1 ]; then
    cd "$SRC"
    RELAX_CACHE_DIR="$CACHE" exec "$RELAX" check --allow-c glyph-host
fi

if [ -n "$HIDDEN" ]; then
    [ -x "$HIDDEN" ] || fail "'$HIDDEN' is not an executable script"
    HIDDEN="$(cd "$(dirname "$HIDDEN")" && pwd)/$(basename "$HIDDEN")"
    CTL="${STAGECTL:-}"
    if [ -z "$CTL" ]; then
        for c in "$ROOT/target/debug/stagectl" "$ROOT/target/release/stagectl"; do
            [ -x "$c" ] && { CTL="$c"; break; }
        done
    fi
    [ -n "$CTL" ] && [ -x "$CTL" ] || fail "no stagectl (cargo build -p glyph-port --bin stagectl, or set STAGECTL)"
    command -v g3d >/dev/null 2>&1 || fail "g3d is not on PATH"
    git -C "$ROOT" rev-parse --verify --quiet "${EXPORT_REV:-HEAD}^{commit}" >/dev/null \
        || fail "'$EXPORT_REV' is not a commit"
    export STAGE_RELAX_INNER=1 SR_RELAX="$RELAX" SR_SRC="$SRC" SR_CACHE="$CACHE" SR_NS="$NS"
    export SR_EXPORT="$EXPORT_REV" SR_WORK="$WORK"
    export SR_INSPECT="$INSPECT" SR_SCRIPT="$HIDDEN" SR_STAGECTL="$CTL"
    cd "$ROOT"
    exec cargo glyph gpu-run timeout "$TIMEOUT" dbus-run-session kwin_wayland --virtual \
        --width 1600 --height 1000 --no-lockscreen --socket "stage-relax-$$" --exit-with-session \
        "$ROOT/tools/stage-relax.sh"
fi

# ---- in this session, in the foreground ------------------------------------------------------
export RELAX_CACHE_DIR="$CACHE"
[ "$INSPECT" = 1 ] && export MAKEPAD_REMOTE=1
# Avoid inheriting a parent Stage's control socket into a separate live Stage instance.
unset GLYPH_STAGE_SOCKET
# Ensure foreground live Stages have a private per-ns/per-PID Relax verdict log so `live patch`
# and `live list` tree tracking work out of the box without colliding across concurrent Stages.
if [ -z "${RELAX_LIVE_LOG:-}" ]; then
    if [ -n "${XDG_RUNTIME_DIR:-}" ]; then
        LIVE_LOG_DIR="$XDG_RUNTIME_DIR/glyph-stage"
    else
        LIVE_LOG_DIR="/tmp/glyph-stage-uid-$(id -u)"
    fi
    mkdir -p -m 0700 "$LIVE_LOG_DIR"
    chmod 0700 "$LIVE_LOG_DIR" 2>/dev/null || true
    SAFE_NS="$(printf '%s' "$NS" | tr -c 'A-Za-z0-9._-' '_')"
    export RELAX_LIVE_LOG="$LIVE_LOG_DIR/relax-live-${SAFE_NS}-$$.jsonl"
fi
EXTRA_STAGE_ARGS=()
if [ "$NS" != "default" ] && [ "$SHARED_CONFIG" != 1 ]; then
    HAS_ISO=0
    for arg in "${STAGE_ARGS[@]}"; do
        if [ "$arg" = "--stage-isolated" ]; then
            HAS_ISO=1
            break
        fi
    done
    [ "$HAS_ISO" = 0 ] && EXTRA_STAGE_ARGS+=(--stage-isolated)
fi
cd "$SRC"
exec "$RELAX" run --allow-c glyph-host -- --stage-ns "$NS" "${EXTRA_STAGE_ARGS[@]}" "${STAGE_ARGS[@]}"
