#!/usr/bin/env bash
# tools/wall-fps.sh — Realistic interactive pan/zoom/stream/UI-churn FPS & phase benchmark.
#
# Reproduces a live-like Retina terminal wall workload in an isolated scratch daemon:
#   - 5 dense ANSI-colored terminals (1x 240x78 + 4x 120x77)
#   - Stub rmuxai fleet with 50 live agents across 3 hosts, spawn edges, and 150 messages
#   - Sidebar open on the left, grid on, relationship graph on
#
# Measures BOTH `app.perf` (FPS, CPU pump/draw/wait/worst) and `app.latency`
# (presented/s, ui_reused/ui_ran, and all 8 frame phases: frame/prep/acquire/chrome/render/ui/submit/present)
# across 7 scenarios:
#   1. pan-clean        — continuous wheel pan + pinch with cursor on empty canvas
#   2. pan-hover-term   — continuous wheel pan + pinch with cursor resting on a terminal
#   3. drag-pan         — middle-button canvas drag panning
#   4. pan-plus-stream  — continuous wheel pan + pinch while t1 streams ANSI output
#   5. ui-sidebar-churn — moving pointer across 50-agent two-line sidebar rows (forces ui_ran)
#   6. idle             — untouched for 2.0s after settle (asserts ~0 frames)
#   7. key-latency      — 20 single-key echoes into `cat` on focused terminal
#
# Usage:
#   tools/wall-fps.sh [--release | --relax] [--no-build] [--duration SECS]
#
# Safety: never touches live namespaces; uses /tmp/g3d-fps-$$ and kills only explicit PIDs.

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
cd "$REPO_ROOT"
# shellcheck source=lib/fresh-exec.sh
source "$REPO_ROOT/tools/lib/fresh-exec.sh"
export PATH="${HOME}/.local/bin:${PATH}"

MODE="release"
NO_BUILD=0
DURATION="2.0"

while [[ $# -gt 0 ]]; do
    case "$1" in
        --release)  MODE="release"; shift ;;
        --relax)    MODE="relax"; shift ;;
        --no-build) NO_BUILD=1; shift ;;
        --duration) DURATION="$2"; shift 2 ;;
        -h|--help)
            sed -n '2,25p' "$0" | sed 's/^# \{0,1\}//'
            exit 0
            ;;
        *)
            echo "wall-fps.sh: unknown arg '$1'" >&2
            exit 2
            ;;
    esac
done

TARGET_DIR="${CARGO_TARGET_DIR:-$REPO_ROOT/target}"
BIN="${GLYPH_RENDERER:-$TARGET_DIR/release/glyph3d-native}"
WALLCTL="${GLYPH_WALLCTL:-$TARGET_DIR/release/wallctl}"
G3D="${HOME}/.local/bin/g3d"
NS="fps-$$"

# shellcheck source=lib/relax.sh
source "$REPO_ROOT/tools/lib/relax.sh"
RELAX=""
if [[ "$MODE" == "relax" ]]; then
    RELAX="$(find_relax "$REPO_ROOT")" || exit 1
fi

if [[ "$NO_BUILD" != "1" ]]; then
    if [[ "$MODE" == "release" ]]; then
        echo "[wall-fps] building release glyph3d-native and wallctl..." >&2
        cargo build --release -p glyph3d-native -p wall-control >&2
    elif [[ ! -x "$WALLCTL" ]]; then
        echo "[wall-fps] building release wallctl..." >&2
        cargo build --release -p wall-control >&2
    fi
fi

if [[ "$MODE" == "release" && ! -x "$BIN" ]]; then
    echo "ERR: missing $BIN" >&2
    exit 1
fi
if [[ ! -x "$WALLCTL" ]]; then
    echo "ERR: missing $WALLCTL" >&2
    exit 1
fi

D="/tmp/g3d-fps-$$"
mkdir -m 700 -p "$D/bin" "$D/data"
export G3D_TERMD_DIR="$D"
LOG="$D/wall.log"

# Generate dense ANSI-colored screen content and 50-agent / 150-message stub fleet.
python3 - "$D" "$REPO_ROOT/native/src/wall/renderer/mod.rs" <<'PY'
import json, sys

d, src_path = sys.argv[1], sys.argv[2]

with open(src_path, "r", encoding="utf-8", errors="replace") as f:
    src_lines = [line.rstrip("\n") for line in f.readlines()[:160]]

# Dense 240x78-ready colored text payload
ansi_colors = [31, 32, 33, 34, 35, 36, 37]
out_lines = []
for i in range(120):
    base = src_lines[i % len(src_lines)]
    fg = ansi_colors[i % len(ansi_colors)]
    bg = "\x1b[48;5;235m" if (i % 7 == 0) else ""
    chunk = f"[{i:03d}] {base:<110.110} | {base:<110.110}"
    out_lines.append(f"{bg}\x1b[{fg}m{chunk}\x1b[0m")
with open(d + "/data/dense.txt", "w", encoding="utf-8") as f:
    f.write("\r\n".join(out_lines) + "\r\n")

# 50-agent fleet across 3 hosts + 150 messages
hosts = ["smoke-a", "smoke-b", "smoke-c"]
models = ["claude-opus-4-6", "claude-sonnet-4-6", "gemini-3-pro-preview", "gpt-5.4"]
backends = ["claude", "claude", "agy", "codex"]
statuses = ["idle", "processing", "idle", "waiting"]

agents = []
sessions = []
# 5 primary attached agents on smoke-a with parent chain
primary = [
    ("lead", ""),
    ("ui", "lead"),
    ("renderer", "lead"),
    ("bench", "ui"),
    ("review", "renderer"),
]
for idx, (name, parent) in enumerate(primary):
    agents.append({
        "name": name,
        "host": "smoke-a",
        "parent": parent,
        "backend": backends[idx % len(backends)],
        "session": f"sess-{name}",
        "cwd": d,
        "created_at": "2026-11-28T17:00:00Z",
        "live": True,
        "attached": True,
        "status": statuses[idx % len(statuses)],
        "model": models[idx % len(models)],
    })
    sessions.append({
        "id": f"sess-{name}",
        "backend": backends[idx % len(backends)],
        "model": models[idx % len(models)],
        "cwd": d,
    })

for i in range(45):
    host = hosts[i % len(hosts)]
    name = f"worker-{i:02d}"
    parent = primary[i % len(primary)][0] if host == "smoke-a" else ""
    agents.append({
        "name": name,
        "host": host,
        "parent": parent,
        "backend": backends[i % len(backends)],
        "session": f"sess-{name}",
        "cwd": d,
        "created_at": "2026-11-28T17:00:00Z",
        "live": True,
        "attached": False,
        "status": statuses[i % len(statuses)],
        "model": models[i % len(models)],
    })
    sessions.append({
        "id": f"sess-{name}",
        "backend": backends[i % len(backends)],
        "model": models[i % len(models)],
        "cwd": d,
    })

messages = []
for i in range(1, 151):
    a = agents[i % 10]
    b = agents[(i * 3 + 1) % 10]
    if a["name"] == b["name"]:
        b = agents[(i + 1) % 10]
    messages.append({
        "type": "message",
        "id": i,
        "msg": f"smoke:{i}",
        "origin": a["host"],
        "from": f"{a['name']}@{a['host']}",
        "to": f"{b['name']}@{b['host']}",
        "at": f"2026-11-28T17:{(i // 60):02d}:{(i % 60):02d}Z",
        "state": "delivered",
        "via": "local",
        "preview": f"status update #{i}: checking frame timing and GPU pass throughput",
    })

by_host = {}
for h in hosts:
    by_host[h] = {"host": h, "reachable": True, "agents": [], "messages": [], "sessions": []}
for a in agents:
    by_host[a["host"]]["agents"].append({k: v for k, v in a.items() if k != "host"})
for m in messages:
    by_host[m["origin"]]["messages"].append({k: v for k, v in m.items() if k != "type"})
by_host["smoke-a"]["sessions"] = [
    {"session_id": s["id"], "harness": s["backend"], "model": s["model"], "cwd": s["cwd"]}
    for s in sessions
]

with open(d + "/data/view.json", "w", encoding="utf-8") as fh:
    json.dump({
        "at": "2026-11-28T17:05:00Z",
        "host": "smoke-a",
        "hosts": [by_host[h] for h in hosts],
    }, fh)
PY

cat >"$D/bin/agent" <<EOF
#!/bin/sh
while [ \$# -gt 0 ]; do
    case "\$1" in
        --backend-config) shift; shift ;;
        -q|--quiet) shift ;;
        --*) shift ;;
        *) break ;;
    esac
done
case "\${1:-}" in
    manage) cat "$D/data/view.json"; printf '\n' ;;
    events) printf '{"kind":"connected"}\n'; exec sleep 600 ;;
    attach)
        cat "$D/data/dense.txt"
        if [ "\${2:-}" = "lead" ]; then
            exec /bin/sh
        else
            exec sleep 600
        fi
        ;;
    *) exit 0 ;;
esac
EOF
chmod +x "$D/bin/agent"
warm_up_exec "$D/bin/agent"
export PATH="$D/bin:${PATH}"

WALL_PID=""
cleanup() {
    local status=$?
    trap - EXIT INT TERM HUP
    if [[ "$status" -ne 0 && -f "$LOG" ]]; then
        echo "=== wall.log ===" >&2
        tail -n 60 "$LOG" >&2
    fi
    "$WALLCTL" --ns "$NS" app.quit >/dev/null 2>&1 || true
    if [[ -n "$WALL_PID" ]]; then
        for _ in $(seq 1 40); do
            kill -0 "$WALL_PID" 2>/dev/null || break
            sleep 0.05
        done
        kill -TERM "$WALL_PID" >/dev/null 2>&1 || true
        sleep 0.1
        kill -KILL "$WALL_PID" >/dev/null 2>&1 || true
        wait "$WALL_PID" >/dev/null 2>&1 || true
    fi
    if [[ -x "$G3D" ]]; then
        "$G3D" --ns "$NS" stop >/dev/null 2>&1 || true
    fi
    rm -rf "$D"
    exit "$status"
}
trap cleanup EXIT INT TERM HUP

export GLYPH_WALL_PERF=1
export GLYPH_WALL_CLIPBOARD=memory

if [[ "$MODE" == "release" ]]; then
    echo "[wall-fps] starting release wall (ns=$NS dir=$D)..." >&2
    (cd "$D" && "$BIN" --wall --wall-ns "$NS") >"$LOG" 2>&1 &
    WALL_PID=$!
else
    echo "[wall-fps] starting relax JIT wall (ns=$NS dir=$D)..." >&2
    export GLYPH_WALL_SHADER_DIR="$REPO_ROOT/crates/wall-render/shaders"
    export GLYPH_WALL_MODE=live
    export GLYPH_WALL_TREE="$REPO_ROOT"
    export RELAX_BG_TYPECK=0
    (cd "$REPO_ROOT" && "$RELAX" run --allow-c glyph3d-native -- --wall --wall-ns "$NS") >"$LOG" 2>&1 &
    WALL_PID=$!
fi

python3 - "$D/wall-$NS.sock" "$DURATION" "$D/data/dense.txt" "$MODE" <<'PY'
import math, os, re, socket, sys, time

sock_path, dur_s, dense_path, mode = sys.argv[1], float(sys.argv[2]), sys.argv[3], sys.argv[4]

deadline = time.monotonic() + (90.0 if mode == "relax" else 20.0)
while time.monotonic() < deadline and not os.path.exists(sock_path):
    time.sleep(0.05)

if not os.path.exists(sock_path):
    print("ERR: wall control socket never appeared", file=sys.stderr)
    sys.exit(1)

s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
s.settimeout(10.0)
s.connect(sock_path)
buf = b""

def rpc(cmd: str) -> str:
    global buf
    s.sendall((cmd + "\n").encode("utf-8"))
    while b"\n" not in buf:
        chunk = s.recv(4096)
        if not chunk:
            return ""
        buf += chunk
    hdr, buf = buf.split(b"\n", 1)
    need = int(hdr.decode("ascii")) + 1
    while len(buf) < need:
        chunk = s.recv(4096)
        if not chunk:
            break
        buf += chunk
    body = buf[: need - 1].decode("utf-8", errors="replace")
    buf = buf[need:]
    return body

def wait_for(cmd: str, pat: str, timeout: float = 15.0) -> str:
    end = time.monotonic() + timeout
    last = ""
    while time.monotonic() < end:
        last = rpc(cmd)
        if re.search(pat, last, re.M):
            return last
        time.sleep(0.05)
    return last

def parse_where(txt: str):
    vw, vh, scale = 1600.0, 1000.0, 2.0
    occluded = False
    m = re.search(r"viewport w=([0-9.]+) h=([0-9.]+) scale=([0-9.]+)", txt)
    if m:
        vw, vh, scale = float(m.group(1)), float(m.group(2)), float(m.group(3))
    m_occ = re.search(r"occluded=(true|false)", txt)
    if m_occ:
        occluded = (m_occ.group(1) == "true")
    terms = {}
    for line in txt.splitlines():
        mt = re.match(r"terminal (\S+) .*?body=\[([-0-9.]+),([-0-9.]+),([-0-9.]+),([-0-9.]+)\]", line)
        if mt:
            x0, y0, x1, y1 = float(mt.group(2)), float(mt.group(3)), float(mt.group(4)), float(mt.group(5))
            terms[mt.group(1)] = (x0, y0, x1 - x0, y1 - y0)
    return vw, vh, scale, occluded, terms

def wait_settled(max_s: float = 2.0):
    end = time.monotonic() + max_s
    time.sleep(0.08)
    while time.monotonic() < end:
        txt = rpc("app.where")
        if "animating=false" in txt:
            time.sleep(0.06)
            return
        time.sleep(0.04)

# Wait for initial terminal + stub fleet
wait_for("app.where", r"^terminal t1 ")
wait_for("wall.bus", r"lead@smoke-a")

# Close default empty t1 and attach our 5 dense fleet terminals (lead=240x78, others=120x77)
rpc("wall.attach lead")
rpc("wall.attach ui")
rpc("wall.attach renderer")
rpc("wall.attach bench")
rpc("wall.attach review")
rpc("wall.close t1")
wait_for("app.where", r"^terminal t6 ")

# Resize to realistic live sizes: t2 (lead) = 240x78, t3..t6 = 120x77
rpc("terminal.resize t2 240 78")
for tid in ("t3", "t4", "t5", "t6"):
    rpc(f"terminal.resize {tid} 120 77")

# Ensure sidebar is open on left
rpc("wall.sidebar open")
rpc("wall.fit")
wait_settled(2.5)

where_txt = rpc("app.where")
vw, vh, scale, occluded, terms = parse_where(where_txt)
print(f"=== wall-fps ({mode}) viewport={vw:.0f}x{vh:.0f}@{scale:.1f} occluded={occluded} terminals={len(terms)} ===")

# Pick an empty-canvas spot (top-right corner below topbar) and a terminal center spot
empty_x, empty_y = vw - 24.0, 60.0
term_cx, term_cy = vw * 0.55, vh * 0.50
if "t2" in terms:
    rx, ry, rw, rh = terms["t2"]
    term_cx = max(280.0, min(vw - 20.0, rx + rw * 0.5))
    term_cy = max(60.0, min(vh - 20.0, ry + rh * 0.5))

def report(label: str):
    perf = rpc("app.perf")
    lat = rpc("app.latency")
    print(f"\n[{label}]")
    print(f"  {perf}")
    for line in lat.splitlines():
        print(f"  {line}")

def reset_counters():
    rpc("app.perf reset")
    rpc("app.latency reset")

def run_wheel_loop(px: float, py: float, seconds: float):
    # Park cursor at (px, py) first (live path, matching real OS pointer events)
    rpc(f"app.live_move {px:.1f} {py:.1f}")
    time.sleep(0.08)
    reset_counters()
    t0 = time.monotonic()
    next_tick = t0
    step = 0
    while True:
        now = time.monotonic()
        if now - t0 >= seconds:
            break
        ang = step * 0.14
        dx = round(38.0 * math.cos(ang), 1)
        dy = round(24.0 * math.sin(ang), 1)
        rpc(f"app.live_wheel {px:.1f} {py:.1f} {dx} {dy}")
        if step % 4 == 0:
            fac = 1.006 if ((step // 24) % 2 == 0) else (1.0 / 1.006)
            rpc(f"app.live_pinch {px:.1f} {py:.1f} {fac:.6f}")
        step += 1
        next_tick += 1.0 / 120.0
        rem = next_tick - time.monotonic()
        if rem > 0.001:
            time.sleep(rem)
        elif rem < -0.05:
            next_tick = time.monotonic()
    time.sleep(0.04)

# 1. pan-clean: cursor on empty canvas
run_wheel_loop(empty_x, empty_y, dur_s)
report("1. pan-clean (cursor on empty canvas, sidebar open, 50-agent fleet)")

# Refit between scenarios
rpc("wall.fit")
wait_settled(1.5)
_, _, _, _, terms = parse_where(rpc("app.where"))
if "t2" in terms:
    rx, ry, rw, rh = terms["t2"]
    term_cx = max(280.0, min(vw - 20.0, rx + rw * 0.5))
    term_cy = max(60.0, min(vh - 20.0, ry + rh * 0.5))

# 2. pan-hover-term: cursor resting directly over a terminal (t2)
run_wheel_loop(term_cx, term_cy, dur_s)
report("2. pan-hover-term (cursor resting over terminal t2)")

# 3. drag-pan: middle-button canvas drag on empty space
rpc("wall.fit")
wait_settled(1.5)
rpc(f"app.move {empty_x:.1f} {empty_y:.1f}")
time.sleep(0.08)
reset_counters()
rpc("app.down middle")
t0 = time.monotonic()
next_tick = t0
step = 0
while True:
    now = time.monotonic()
    if now - t0 >= dur_s:
        break
    ang = step * 0.14
    mx = empty_x - 160.0 + 120.0 * math.cos(ang)
    my = empty_y + 180.0 + 100.0 * math.sin(ang)
    rpc(f"app.live_move {mx:.1f} {my:.1f}")
    step += 1
    next_tick += 1.0 / 120.0
    rem = next_tick - time.monotonic()
    if rem > 0.001:
        time.sleep(rem)
    elif rem < -0.05:
        next_tick = time.monotonic()
rpc("app.up middle")
time.sleep(0.04)
report("3. drag-pan (middle-button canvas drag)")

# 4. pan-plus-stream: wall-clock bounded ANSI stream in t2 while panning (auto-stops cleanly!)
rpc("wall.fit")
wait_settled(1.5)
rpc("wall.focus t2")
time.sleep(0.1)
stream_py = os.path.join(os.path.dirname(dense_path), "stream.py")
with open(stream_py, "w", encoding="utf-8") as sf:
    sf.write(
        "import sys, time\n"
        f"d = open({dense_path!r}, 'rb').read()\n"
        f"end = time.monotonic() + {dur_s + 0.15:.2f}\n"
        "w, fl = sys.stdout.buffer.write, sys.stdout.buffer.flush\n"
        "while time.monotonic() < end:\n"
        "    w(d); fl(); time.sleep(0.016)\n"
    )
rpc(f"app.type python3 '{stream_py}'")
rpc("app.key Enter")
time.sleep(0.12)
run_wheel_loop(empty_x, empty_y, dur_s)
report("4. pan-plus-stream (t2 240x78 streaming 60Hz while panning)")
time.sleep(0.45)

# 5. ui-sidebar-churn: move cursor vertically across 50-agent sidebar rows
reset_counters()
t0 = time.monotonic()
next_tick = t0
step = 0
while time.monotonic() - t0 < min(1.5, dur_s):
    y = 140.0 + ((step * 23) % max(200, int(vh - 200)))
    rpc(f"app.live_move 120.0 {y:.1f}")
    step += 1
    next_tick += 1.0 / 60.0
    rem = next_tick - time.monotonic()
    if rem > 0.001:
        time.sleep(rem)
    elif rem < -0.05:
        next_tick = time.monotonic()
time.sleep(0.05)
report("5. ui-sidebar-churn (hovering across 50-agent two-line sidebar)")

# 6. idle: park pointer, settle, measure 2.0s untouched
rpc(f"app.live_move {empty_x:.1f} {empty_y:.1f}")
wait_settled(1.2)
reset_counters()
time.sleep(2.0)
report("6. idle (2.0s untouched)")

# 7. key-latency: run cat in t2 and type 20 keys
rpc("wall.focus t2")
time.sleep(0.1)
rpc("app.type cat")
rpc("app.key Enter")
time.sleep(0.25)
reset_counters()
letters = list("asdfjklghe")
for i in range(20):
    rpc(f"app.type {letters[i % len(letters)]}")
    time.sleep(0.08)
time.sleep(0.2)
report("7. key-latency (20 keys into cat on 240x78 t2 with 50-agent fleet + sidebar)")

rpc("app.quit")
s.close()
PY
