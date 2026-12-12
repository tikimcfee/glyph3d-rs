#!/usr/bin/env bash
# Stage M5 live introspection & hot-reload measurement harness.
#
# Launches an isolated `glyph3d-native --stage` instance in `/tmp` (never touching
# any live `rs-wall` or `rs-stage` session) and exercises `stagectl` to measure:
#   1. `Inspect` RPC latency & baseline 7-phase frame timings / RSS / VRAM
#   2. Cold + warm `PipelineCache` WGSL live reload latency (`stage_shapes.wgsl`) + rollback
#   3. Live `PatchConfig` + `GetConfig` + `SurfaceTree` + `DumpScene`
#   4. Offscreen `CaptureOutput` PNG readback (with and without `PerfHud` / `overdraw`)
#   5. Idle `wake_hz` verification
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
NATIVE_BIN="${STAGE_BIN:-$ROOT/target/debug/glyph3d-native}"
STAGectl_BIN="${STAGECTL_BIN:-$ROOT/target/debug/stagectl}"

if [ "${STAGE_SKIP_BUILD:-0}" != "1" ]; then
    echo "stage-perf: building fresh glyph3d-native and stagectl..." >&2
    (cd "$ROOT" && cargo build -p glyph3d-native -p glyph-port --bin stagectl)
fi

run_ctl() {
    timeout 20 "$STAGectl_BIN" --socket "$CTL_SOCK" "$@"
}

TMP_DIR="$(mktemp -d "/tmp/stage-perf-$$-XXXXXX")"
STAGE_NS="rs-sperf-$$"
CTL_SOCK="$TMP_DIR/ctl.sock"
SURF_SOCK="$TMP_DIR/surf.sock"
STATE_FILE="$TMP_DIR/state.json"
CFG_FILE="$TMP_DIR/stage.json"
SHADER_DIR="$TMP_DIR/shaders"
TERMD_DIR="$TMP_DIR/td"
WL_DISPLAY="glyph-sperf-$$"
STAGE_LOG="$TMP_DIR/stage.log"
STAGE_PID=""

mkdir -p -m 0700 "$SHADER_DIR" "$TERMD_DIR" "$TMP_DIR/cache" "$TMP_DIR/state" "$TMP_DIR/config"

cleanup() {
    if [ -n "$STAGE_PID" ] && kill -0 "$STAGE_PID" 2>/dev/null; then
        kill -TERM "$STAGE_PID" 2>/dev/null || true
        for _ in $(seq 1 40); do
            kill -0 "$STAGE_PID" 2>/dev/null || break
            sleep 0.1
        done
        kill -KILL "$STAGE_PID" 2>/dev/null || true
    fi
    if command -v g3d >/dev/null 2>&1; then
        G3D_TERMD_DIR="$TERMD_DIR" g3d --ns "$STAGE_NS" stop >/dev/null 2>&1 || true
    fi
    rm -rf "$TMP_DIR"
}
trap cleanup EXIT

cp "$ROOT/crates/glyph-compose/shaders/stage_shapes.wgsl" "$SHADER_DIR/stage_shapes.wgsl"
printf '{"theme_preset":"dark","wm":{"gap":8.0}}\n' > "$CFG_FILE"

G3D_TERMD_DIR="$TERMD_DIR" \
GLYPH_NO_FLEET=1 \
XDG_CACHE_HOME="$TMP_DIR/cache" \
XDG_CONFIG_HOME="$TMP_DIR/config" \
XDG_STATE_HOME="$TMP_DIR/state" \
RUST_LOG="${RUST_LOG:-info,wgpu=warn,naga=warn}" \
    "$NATIVE_BIN" \
        --stage \
        --stage-ns "$STAGE_NS" \
        --stage-socket "$CTL_SOCK" \
        --stage-surface-socket "$SURF_SOCK" \
        --stage-wayland "$WL_DISPLAY" \
        --stage-state "$STATE_FILE" \
        --stage-shader-dir "$SHADER_DIR" \
        --stage-config "$CFG_FILE" \
        >"$STAGE_LOG" 2>&1 &
STAGE_PID=$!

# Wait for ControlPort socket readiness
READY=0
for _ in $(seq 1 150); do
    if ! kill -0 "$STAGE_PID" 2>/dev/null; then
        echo "stage-perf: glyph3d-native exited early" >&2
        tail -n 30 "$STAGE_LOG" >&2
        exit 1
    fi
    if [ -S "$CTL_SOCK" ] && run_ctl ping >/dev/null 2>&1; then
        READY=1
        break
    fi
    sleep 0.1
done
if [ "$READY" -ne 1 ]; then
    echo "stage-perf: timed out waiting for $CTL_SOCK" >&2
    tail -n 30 "$STAGE_LOG" >&2
    exit 1
fi

echo "== Stage M5 live measurements (pid=$STAGE_PID) =="

# Enable hardware GPU timestamps + PerfHud and wait a beat for rendered frames
run_ctl debug --gpu-timestamps on --perf-hud on >/dev/null
sleep 0.3

# Measure 20 Inspect RPC round-trips
python3 - "$STAGectl_BIN" "$CTL_SOCK" <<'PY'
import json, subprocess, sys, time
ctl, sock = sys.argv[1], sys.argv[2]
times = []
last = None
for _ in range(20):
    t0 = time.perf_counter()
    out = subprocess.check_output([ctl, "--socket", sock, "--json", "inspect"], text=True, timeout=20)
    times.append((time.perf_counter() - t0) * 1000.0)
    last = json.loads(out)["result"]
times.sort()
print(f"inspect_rpc_ms: p50={times[len(times)//2]:.2f} max={times[-1]:.2f} (includes process spawn)")
print("inspect_summary:", json.dumps({
    "total_frames": last.get("total_frames"),
    "fps": round(last.get("fps", 0.0), 1),
    "render_ms_p50": round(last.get("render_ms_p50", 0.0), 3),
    "rss_mib": round((last.get("rss_kib") or 0) / 1024.0, 1),
    "vram_usage_mib": round((last.get("vram_usage_bytes") or 0) / (1024 * 1024), 1),
    "gpu_tracked_mib": round((last.get("gpu_memory", {}).get("total_tracked_bytes") or 0) / (1024 * 1024), 2),
    "gpu_passes_ms": last.get("gpu_passes_ms"),
    "config_gen": last.get("config_gen"),
    "shader_gen": last.get("shader_gen"),
}))
PY

# Shader reload latency: reload 1 (populates/warms PipelineCache), reload 2 (warm), invalid rollback, reset
R1=$(run_ctl --json shader reload shapes "$SHADER_DIR/stage_shapes.wgsl")
R2=$(run_ctl --json shader reload shapes "$SHADER_DIR/stage_shapes.wgsl")
echo "shader_reload_1: $R1"
echo "shader_reload_2_warm: $R2"

# Bad shader must fail cleanly without crashing Stage
BAD_WGSL="$TMP_DIR/bad.wgsl"
printf 'fn broken( -> {}\n' > "$BAD_WGSL"
if run_ctl shader reload shapes "$BAD_WGSL" >/dev/null 2>&1; then
    echo "ERROR: broken WGSL unexpectedly succeeded" >&2
    exit 1
fi
echo "shader_bad_rollback: rejected cleanly"
run_ctl shader reset shapes >/dev/null

# Live config patch + surface tree + scene dump + offscreen PNG capture
run_ctl config patch '{"theme_preset":"warm","wm":{"gap":12.0}}' >/dev/null
TREE_OUT=$(run_ctl --json tree)
SCENE_OUT=$(run_ctl --json scene)
SHOT_PATH="$TMP_DIR/capture.png"
SHOT_OUT=$(run_ctl --json shot "$SHOT_PATH")
echo "surface_tree_bytes: ${#TREE_OUT}"
echo "scene_dump_bytes: ${#SCENE_OUT}"
echo "capture_png: $SHOT_OUT"
python3 - "$SHOT_PATH" <<'PY'
import sys
with open(sys.argv[1], "rb") as f:
    hdr = f.read(8)
assert hdr == b"\x89PNG\r\n\x1a\n", f"invalid PNG header: {hdr!r}"
PY

# Let Stage settle completely idle for 1.5s, then verify idle wake_hz == 0.0 and gpu_passes cleared
run_ctl debug --off >/dev/null
sleep 1.6
IDLE_OUT=$(run_ctl --json inspect)
python3 - "$IDLE_OUT" "${GLYPH_PROFILE:-}" <<'PY'
import json, sys
res = json.loads(sys.argv[1])["result"]
env_profile = sys.argv[2]
wake = res.get("wake_hz", -1.0)
passes = res.get("gpu_passes_ms", {})
print(f"idle_wake_hz: {wake:.1f} (jank20={res.get('jank20_count')}, total_frames={res.get('total_frames')}, gpu_passes={passes})")
assert wake == 0.0, f"expected idle wake_hz == 0.0, got {wake}"
if not env_profile:
    assert passes == {}, f"expected gpu_passes_ms cleared after debug --off, got {passes}"
PY
echo "STAGE_PERF_OK"
