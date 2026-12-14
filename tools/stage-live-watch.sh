#!/usr/bin/env bash
# Tier-2 hot-reload loop: build `glyph-ui-live` and load it into a running Stage host.
# See --help. Event-driven (inotify on Linux, kqueue on macOS): no timers, no polling.
set -euo pipefail

usage() {
    cat <<'USAGE'
usage: tools/stage-live-watch.sh [--socket PATH] [--profile hotreload|dev|release] [--once] [--no-lld]

Build glyph-ui-live and `stagectl plugin reload` it into a running Stage host, then do the
same again after every change to a .rs file under crates/glyph-ui/src or
crates/glyph-ui-live/src. The host must run with --stage-dev-plugins and allow the plugin
directory <repo>/target/<profile dir>.

  --socket PATH    Stage control socket (default: $GLYPH_STAGE_SOCKET)
  --profile NAME   cargo profile: hotreload (default), dev or release
  --once           build and reload once, then exit
  --no-lld         on Linux, do not link with lld
  -h, --help       print this help

Exit codes: 0 ok, 1 build or reload failed (--once) or the watcher failed, 2 usage error.
USAGE
}

die_usage() {
    echo "stage-live-watch: $1" >&2
    usage >&2
    exit 2
}

SOCK="${GLYPH_STAGE_SOCKET:-}"
PROFILE=hotreload
ONCE=0
USE_LLD=1
while [ $# -gt 0 ]; do
    case "$1" in
        --socket) [ $# -ge 2 ] || die_usage "--socket requires a path"; SOCK="$2"; shift 2 ;;
        --socket=*) SOCK="${1#*=}"; shift ;;
        --profile) [ $# -ge 2 ] || die_usage "--profile requires a name"; PROFILE="$2"; shift 2 ;;
        --profile=*) PROFILE="${1#*=}"; shift ;;
        --once) ONCE=1; shift ;;
        --no-lld) USE_LLD=0; shift ;;
        -h|--help) usage; exit 0 ;;
        *) die_usage "unknown argument '$1'" ;;
    esac
done

case "$PROFILE" in
    hotreload|release) PROFILE_DIR="$PROFILE" ;;
    dev) PROFILE_DIR=debug ;;
    *) die_usage "unknown profile '$PROFILE' (expected hotreload, dev or release)" ;;
esac
[ -n "$SOCK" ] || die_usage "no control socket: pass --socket or set GLYPH_STAGE_SOCKET"
command -v python3 >/dev/null 2>&1 || { echo "stage-live-watch: python3 is required" >&2; exit 1; }

# A relative socket path is meant against the caller's directory, not the repo's.
case "$SOCK" in /*) ;; *) SOCK="$PWD/$SOCK" ;; esac
REPO="$(cd -P "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$REPO"
# Artifacts must land in <repo>/target, where they are looked up below.
unset CARGO_TARGET_DIR CARGO_BUILD_TARGET

PLUGIN_RUSTFLAGS="${RUSTFLAGS:-}"
case "$(uname -s)" in
    Darwin) DYLIB=libglyph_ui_live.dylib ;;
    *)
        DYLIB=libglyph_ui_live.so
        if [ "$USE_LLD" -eq 1 ] && command -v ld.lld >/dev/null 2>&1; then
            PLUGIN_RUSTFLAGS="${PLUGIN_RUSTFLAGS:+$PLUGIN_RUSTFLAGS }-C link-arg=-fuse-ld=lld"
        fi
        ;;
esac
SO_PATH="$REPO/target/$PROFILE_DIR/$DYLIB"

# Long-running children are started in the background and waited on, so a signal is handled
# at once and each one is stopped by its exact PID.
CHILD_PID=""
WATCH_PID=""
SCRATCH=""
cleanup() {
    local pid
    for pid in "$CHILD_PID" "$WATCH_PID"; do
        if [ -n "$pid" ]; then
            kill -TERM "$pid" 2>/dev/null || true
            wait "$pid" 2>/dev/null || true
        fi
    done
    CHILD_PID=""
    WATCH_PID=""
    [ -z "$SCRATCH" ] || rm -rf "$SCRATCH"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

run_child() {
    local status=0
    "$@" &
    CHILD_PID=$!
    wait "$CHILD_PID" || status=$?
    CHILD_PID=""
    return "$status"
}

now_ms() {
    python3 -I -c 'import time; print(int(time.monotonic() * 1000))'
}

# A stagectl that knows `plugin reload`; a binary from before that command is skipped.
find_stagectl() {
    local dir bin
    for dir in "$PROFILE_DIR" debug release hotreload; do
        bin="$REPO/target/$dir/stagectl"
        if [ -x "$bin" ] && "$bin" --help 2>/dev/null | grep -q 'plugin reload'; then
            STAGECTL="$bin"
            return 0
        fi
    done
    return 1
}

STAGECTL=""
if ! find_stagectl; then
    echo "stage-live-watch: building stagectl" >&2
    run_child cargo build -p glyph-port --bin stagectl
    find_stagectl || { echo "stage-live-watch: stagectl not found after build" >&2; exit 1; }
fi

build_and_reload() {
    local start built done_at reply status gen
    start="$(now_ms)"
    # Scope PLUGIN_RUSTFLAGS strictly to glyph-ui-live so stagectl's default target/debug cache
    # is never invalidated.
    if [ -n "$PLUGIN_RUSTFLAGS" ]; then
        if ! run_child env RUSTFLAGS="$PLUGIN_RUSTFLAGS" cargo build --profile "$PROFILE" -p glyph-ui-live; then
            echo "stage-live-watch: build failed" >&2
            return 1
        fi
    else
        if ! run_child cargo build --profile "$PROFILE" -p glyph-ui-live; then
            echo "stage-live-watch: build failed" >&2
            return 1
        fi
    fi
    built="$(now_ms)"
    status=0
    run_child "$STAGECTL" --socket "$SOCK" --json plugin reload "$SO_PATH" \
        >"$SCRATCH/reply" || status=$?
    done_at="$(now_ms)"
    reply="$(cat "$SCRATCH/reply")"
    if [ "$status" -ne 0 ]; then
        # A refusal by the host arrives as JSON; connection errors are already on stderr.
        echo "build=$((built - start))ms reload failed${reply:+: $reply}" >&2
        return 1
    fi
    gen="$(python3 -I -c 'import json, sys
print((json.load(sys.stdin).get("result") or {}).get("gen", "?"))' <<<"$reply" 2>/dev/null)" || gen="?"
    echo "build=$((built - start))ms reload=$((done_at - built))ms gen=$gen"
}

SCRATCH="$(mktemp -d "${TMPDIR:-/tmp}/stage-live-watch.XXXXXX")"

if [ "$ONCE" -eq 1 ]; then
    build_and_reload || exit 1
    exit 0
fi

# The watcher answers each "next" line with one "changed" line as soon as the sources differ
# from what it last reported. Edits made during a build stay queued and become one rebuild.
IFS= read -r -d '' WATCHER <<'PY' || true
import os
import select
import struct
import sys

ROOTS = sys.argv[1:]


def is_source(name):
    return name.endswith(".rs") and not name.startswith(".")


def walk():
    for root in ROOTS:
        for directory, _, names in os.walk(root):
            yield directory, [os.path.join(directory, n) for n in names if is_source(n)]


class Inotify:
    CLOSE_WRITE, MOVED_FROM, MOVED_TO, CREATE, DELETE = 0x8, 0x40, 0x80, 0x100, 0x200
    Q_OVERFLOW, IGNORED, ISDIR = 0x4000, 0x8000, 0x40000000

    def __init__(self):
        import ctypes

        self.ctypes = ctypes
        self.libc = ctypes.CDLL(None, use_errno=True)
        self.libc.inotify_init1.argtypes = [ctypes.c_int]
        self.libc.inotify_init1.restype = ctypes.c_int
        self.libc.inotify_add_watch.argtypes = [ctypes.c_int, ctypes.c_char_p, ctypes.c_uint32]
        self.libc.inotify_add_watch.restype = ctypes.c_int
        self.fd = self.libc.inotify_init1(os.O_CLOEXEC)
        if self.fd < 0:
            raise OSError(ctypes.get_errno(), "inotify_init1")
        self.dirs = {}
        for directory, _ in walk():
            self.add(directory)

    def add(self, directory):
        mask = (
            self.CLOSE_WRITE
            | self.MOVED_FROM
            | self.MOVED_TO
            | self.CREATE
            | self.DELETE
        )
        wd = self.libc.inotify_add_watch(self.fd, os.fsencode(directory), mask)
        if wd < 0:
            raise OSError(self.ctypes.get_errno(), "inotify_add_watch " + directory)
        self.dirs[wd] = directory

    def relevant(self, wd, mask, name):
        if mask & self.Q_OVERFLOW:
            return True
        if mask & self.IGNORED:
            self.dirs.pop(wd, None)
            return False
        directory = self.dirs.get(wd)
        if directory is None:
            return False
        path = os.path.join(directory, name)
        if mask & self.ISDIR:
            if mask & (self.DELETE | self.MOVED_FROM):
                return True
            # A new or moved-in directory: watch it, and rebuild if it brought sources.
            found = False
            try:
                for sub, _, names in os.walk(path):
                    try:
                        self.add(sub)
                    except OSError:
                        continue
                    found = found or any(map(is_source, names))
            except OSError:
                return False
            return found
        if not is_source(name):
            return False
        if mask & self.CREATE and not mask & (
            self.CLOSE_WRITE | self.MOVED_TO | self.DELETE | self.MOVED_FROM
        ):
            # A file still being written reports CLOSE_WRITE next; a link never does.
            try:
                return os.path.islink(path) or (os.path.isfile(path) and os.stat(path).st_nlink > 1)
            except OSError:
                return False
        return True

    def wait(self):
        changed = False
        while True:
            # Block for the first batch only; then drain whatever is already queued.
            if changed and not select.select([self.fd], [], [], 0)[0]:
                return
            data = os.read(self.fd, 65536)
            offset = 0
            while offset < len(data):
                wd, mask, _, length = struct.unpack_from("iIII", data, offset)
                name = os.fsdecode(data[offset + 16 : offset + 16 + length].rstrip(b"\0"))
                offset += 16 + length
                changed = self.relevant(wd, mask, name) or changed


class Kqueue:
    def __init__(self):
        self.kq = select.kqueue()
        self.fds = []
        self.last = self.arm()

    def arm(self):
        """Watch every directory and source file BEFORE reading post-arm metadata."""
        for fd in self.fds:
            os.close(fd)
        self.fds = []
        opened = []
        events = []
        flags = getattr(os, "O_EVTONLY", os.O_RDONLY)
        notes = (
            select.KQ_NOTE_WRITE
            | select.KQ_NOTE_EXTEND
            | select.KQ_NOTE_DELETE
            | select.KQ_NOTE_RENAME
        )
        for directory, files in walk():
            for path in [directory] + files:
                try:
                    fd = os.open(path, flags)
                except OSError:
                    continue
                self.fds.append(fd)
                opened.append((path, fd, path != directory))
                events.append(
                    select.kevent(
                        fd,
                        filter=select.KQ_FILTER_VNODE,
                        flags=select.KQ_EV_ADD | select.KQ_EV_CLEAR,
                        fflags=notes,
                    )
                )
        # Register kevents FIRST so any edit after this point is guaranteed to wake wait().
        if events:
            self.kq.control(events, 0, 0)
        state = {}
        for path, fd, is_file in opened:
            if not is_file:
                continue
            try:
                info = os.fstat(fd)
                state[path] = (info.st_mtime_ns, info.st_size, info.st_ino)
            except OSError:
                continue
        return state

    def wait(self):
        while True:
            # Arm before comparing, so a change between the two still wakes the next block.
            state = self.arm()
            if state != self.last:
                self.last = state
                return
            self.kq.control(None, 64, None)


watcher = Kqueue() if sys.platform == "darwin" else Inotify()
print("ready", flush=True)
for _ in sys.stdin:
    watcher.wait()
    print("changed", flush=True)
PY

mkfifo "$SCRATCH/request" "$SCRATCH/events"
python3 -I -u -c "$WATCHER" "$REPO/crates/glyph-ui/src" "$REPO/crates/glyph-ui-live/src" \
    <"$SCRATCH/request" >"$SCRATCH/events" &
WATCH_PID=$!
exec 3>"$SCRATCH/request" 4<"$SCRATCH/events"

watcher_line() {
    local line=""
    IFS= read -r line <&4 && [ "$line" = "$1" ] && return 0
    echo "stage-live-watch: file watcher stopped" >&2
    exit 1
}

# Watches are in place before the first build, so an edit made during it is not lost.
watcher_line ready
build_and_reload || true
echo "stage-live-watch: watching crates/glyph-ui/src and crates/glyph-ui-live/src" >&2
while true; do
    echo next >&3
    watcher_line changed
    build_and_reload || true
done
