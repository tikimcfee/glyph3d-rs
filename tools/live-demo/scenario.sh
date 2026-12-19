#!/usr/bin/env bash
# Inner virtual-KWin scenario invoked by `tools/stage-relax.sh --hidden`.
# Uses STAGE_SOCKET, STAGE_PID, STAGE_NS, STAGE_SRC, STAGE_DIR, STAGE_LOG, STAGECTL,
# RELAX_LIVE_LOG, and SR_RELAX provided by `tools/stage-relax.sh`.
set -euo pipefail

MODE="${DEMO_MODE:-full}"
SHA="${DEMO_SHA:-unknown}"
OUT_DIR="${DEMO_OUT:?DEMO_OUT must be set}"
REPO="${DEMO_REPO:?DEMO_REPO must be set}"
mkdir -p "$OUT_DIR"

VERDICTS="$OUT_DIR/verdicts.jsonl"
: > "$VERDICTS"

CUR_PID="$STAGE_PID"
MODS="$STAGE_SRC/tools/live-demo/modules"
OS_MODS="$STAGE_SRC/tools/live-demo/os"
WORLDS="$STAGE_SRC/tools/live-demo/worlds"

now_ms() {
    python3 -I -c 'import time; print(int(time.monotonic() * 1000))'
}

ctl() {
    "$STAGECTL" --socket "$STAGE_SOCKET" "$@"
}

sha_of() {
    sha256sum "$1" | awk '{print $1}'
}

record_verdict() {
    local step="$1" rc="$2" elapsed_ms="$3" payload="$4"
    python3 -I - "$step" "$rc" "$elapsed_ms" "$payload" >> "$VERDICTS" <<'PY'
import json, sys
step, rc, ms, raw = sys.argv[1], int(sys.argv[2]), int(sys.argv[3]), sys.argv[4]
try:
    parsed = json.loads(raw)
except Exception:
    lines = [ln.strip() for ln in raw.splitlines() if ln.strip()]
    try:
        parsed = [json.loads(ln) for ln in lines] if len(lines) > 1 else {"raw": raw}
    except Exception:
        parsed = {"raw": raw}
print(json.dumps({"step": step, "rc": rc, "elapsed_ms": ms, "reply": parsed}))
PY
}

LAST_RC=0
LAST_OUT=""
run_verdict() {
    local step="$1"; shift
    local t0 t1 out rc=0
    t0="$(now_ms)"
    out="$("$@" 2>&1)" || rc=$?
    t1="$(now_ms)"
    record_verdict "$step" "$rc" "$((t1 - t0))" "$out"
    echo "[$step] rc=$rc ($((t1 - t0))ms) $(printf '%s' "$out" | tr '\n' ' ' | cut -c1-220)"
    LAST_RC="$rc"
    LAST_OUT="$out"
}

send_control_json() {
    local json_line="$1"
    python3 -I - "$STAGE_SOCKET" "$json_line" <<'PY'
import socket, sys
sock_path, line = sys.argv[1], sys.argv[2]
s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
s.connect(sock_path)
s.sendall((line + "\n").encode("utf-8"))
buf = b""
while not buf.endswith(b"\n"):
    chunk = s.recv(65536)
    if not chunk:
        break
    buf += chunk
s.close()
print(buf.decode("utf-8").strip())
PY
}

stop_cur_stage() {
    if [ -n "$CUR_PID" ] && kill -0 "$CUR_PID" 2>/dev/null; then
        kill -TERM "$CUR_PID" 2>/dev/null || true
        for _ in $(seq 1 200); do
            kill -0 "$CUR_PID" 2>/dev/null || break
            sleep 0.1
        done
        if kill -0 "$CUR_PID" 2>/dev/null; then
            kill -KILL "$CUR_PID" 2>/dev/null || true
        fi
        wait "$CUR_PID" 2>/dev/null || true
    fi
    CUR_PID=""
}

reboot_stage() {
    local label="$1"
    local log="$OUT_DIR/stage-$label.log"
    stop_cur_stage
    rm -f "$STAGE_SOCKET"
    local t0 t1 ok=0
    t0="$(now_ms)"
    (cd "$STAGE_SRC" && exec "$SR_RELAX" run --allow-c glyph-host -- \
        --stage-ns "$STAGE_NS" --stage-socket "$STAGE_SOCKET" --stage-wayland none) >"$log" 2>&1 &
    CUR_PID=$!
    for _ in $(seq 1 1200); do
        if [ -S "$STAGE_SOCKET" ] && ctl ping >/dev/null 2>&1; then
            ok=1
            break
        fi
        kill -0 "$CUR_PID" 2>/dev/null || break
        sleep 0.1
    done
    t1="$(now_ms)"
    if [ "$ok" -ne 1 ]; then
        echo "scenario: reboot ($label) failed after $((t1 - t0))ms" >&2
        tail -n 40 "$log" >&2
        exit 1
    fi
    echo "[reboot_$label] pid=$CUR_PID in $((t1 - t0))ms"
    record_verdict "reboot_$label" 0 "$((t1 - t0))" "{\"pid\": $CUR_PID, \"sha\": \"$SHA\"}"
}

cleanup() {
    if [ -n "$CUR_PID" ] && [ "$CUR_PID" != "$STAGE_PID" ]; then
        stop_cur_stage
    fi
    cp -f "$STAGE_LOG" "$OUT_DIR/stage-initial.log" 2>/dev/null || true
    cp -f "$RELAX_LIVE_LOG" "$OUT_DIR/relax-live.jsonl" 2>/dev/null || true
}
trap cleanup EXIT

wait_windows() {
    local want="$1"
    for _ in $(seq 1 80); do
        local cnt
        cnt="$(ctl --json tree 2>/dev/null | python3 -I -c '
import json, sys
d = json.load(sys.stdin)
res = d.get("result") if isinstance(d, dict) and "result" in d else d
n = 0
for out in (res or {}).get("outputs", []):
    for ws in out.get("workspaces", []):
        n += len(ws.get("windows", []))
print(n)
' 2>/dev/null || echo 0)"
        [ "$cnt" -ge "$want" ] && return 0
        sleep 0.1
    done
    echo "scenario: timed out waiting for $want windows" >&2
    return 1
}

if ! "$STAGECTL" --help 2>/dev/null | grep -q 'live'; then
    echo "scenario: STAGECTL ($STAGECTL) lacks 'live' subcommand" >&2
    exit 1
fi

record_verdict "boot_initial" 0 0 "{\"pid\": $STAGE_PID, \"sha\": \"$SHA\", \"mode\": \"$MODE\"}"

if [ "$MODE" = "os" ]; then
    # --- Portable Resident-Program OS Runtime E2E Visual & Functional Proof ---
    # Stage boots with 1 initial terminal; label it and spawn 2 more for a 3-slab baseline.
    rename_retry() {
        local lbl="$1"
        for _ in $(seq 1 40); do
            if ctl rename "$lbl" >/dev/null 2>&1; then
                return 0
            fi
            sleep 0.1
        done
        ctl rename "$lbl" >/dev/null
    }
    wait_windows 1
    rename_retry "dev-shell"
    ctl spawn term >/dev/null
    wait_windows 2
    rename_retry "build-logs"
    ctl spawn term >/dev/null
    wait_windows 3
    rename_retry "metrics"
    ctl wm projection perspective >/dev/null
    sleep 0.5
    ctl shot "$OUT_DIR/shot-01-baseline.png" >/dev/null
    SHA_BASE="$(sha_of "$OUT_DIR/shot-01-baseline.png")"
    echo "[shot-01] baseline sha=$SHA_BASE"

    # 1. Verify every migrated legacy module & world compiles and loads cleanly under Host<LiveCtx>.
    for spec in \
        "m1_hud:$MODS/m1_hud.rs" \
        "hud_card:$MODS/hud_card.rs" \
        "stream_v1:$MODS/hud_stream_v1.rs" \
        "stream_v2:$MODS/hud_stream_v2.rs" \
        "explainer_world:$WORLDS/explainer_world.rs" \
        "repo_cosmos:$WORLDS/repo_cosmos.rs"
    do
        mname="${spec%%:*}"
        mpath="${spec#*:}"
        run_verdict "compat_load_${mname}" ctl --json live load "$mname" "$mpath"
        [ "$LAST_RC" -eq 0 ] || { echo "migrated module $mname failed to load!" >&2; exit 1; }
        ctl --json live unload "$mname" >/dev/null
    done

    # 2. 7/7 Adversarial Containment Proof on migrated Host<LiveCtx> modules.
    run_verdict "adv_baseline_load" ctl --json live load m1_hud "$MODS/m1_hud.rs"
    [ "$LAST_RC" -eq 0 ] || { echo "m1_hud load failed!" >&2; exit 1; }
    for spec in \
        "bad_type:E0308" \
        "bad_fs:std::fs" \
        "bad_unsafe:unsafe" \
        "bad_loop:fuel" \
        "bad_oom:alloc" \
        "bad_panic:panic"
    do
        adv="${spec%%:*}"
        want="${spec#*:}"
        run_verdict "adv_${adv}" ctl --json live load "adv_${adv}" "$MODS/adversarial/${adv}.rs"
        [ "$LAST_RC" -ne 0 ] || { echo "adversarial $adv unexpectedly succeeded!" >&2; exit 1; }
        python3 -I - "$adv" "$want" "$LAST_OUT" <<'PY'
import json, sys
adv, want, raw = sys.argv[1], sys.argv[2], sys.argv[3]
d = json.loads(raw)
err = ((d.get("result") or {}).get("error") or "").lower()
assert want.lower() in err, f"adversarial {adv} refused for wrong reason (expected '{want}' in {err!r})"
PY
    done
    run_verdict "adv_replace_loop" ctl --json live load m1_hud "$MODS/adversarial/bad_loop.rs"
    [ "$LAST_RC" -ne 0 ] || { echo "adv_replace_loop unexpectedly succeeded!" >&2; exit 1; }
    run_verdict "adv_list_check" ctl --json live list
    python3 -I - "$LAST_OUT" <<'PY'
import json, sys
d = json.loads(sys.argv[1])
mods = (d.get("result") or {}).get("modules") or []
names = [m["name"] for m in mods]
assert names == ["m1_hud"], f"expected only m1_hud intact after 7 adversarial probes, got {names}"
assert mods[0]["gen"] == 1 and mods[0]["enabled"] is True, f"m1_hud perturbed: {mods[0]}"
PY
    ctl --json live unload m1_hud >/dev/null

    # 3. De-chromed Emacs-y Resident OS Workspace + Native Sidebar `Apps` Tab:
    #    - `arc_stage`: zero-chrome 3D amphitheater layout (`arrange`, `on_event`; no floating HUD!)
    #    - `ipc_ledger`: zero-chrome headless IPC service (`on_event` only; no floating HUD!)
    #    - `os_launcher`: calm borderless on-demand Terminal & Agent Studio (paused initially -> 0-chrome canvas!)
    run_verdict "os_load_arc" ctl --json live load arc_stage "$MODS/arc_stage.rs"
    [ "$LAST_RC" -eq 0 ] || { echo "arc_stage load failed!" >&2; exit 1; }
    run_verdict "os_load_ledger" ctl --json live load ipc_ledger "$OS_MODS/ipc_ledger.rs"
    [ "$LAST_RC" -eq 0 ] || { echo "ipc_ledger load failed!" >&2; exit 1; }
    run_verdict "os_load_launcher" ctl --json live load os_launcher "$OS_MODS/os_launcher.rs"
    [ "$LAST_RC" -eq 0 ] || { echo "os_launcher load failed!" >&2; exit 1; }
    # Pause `os_launcher` initially so the workspace starts completely uncluttered (on-demand tool).
    run_verdict "os_pause_launcher_initial" ctl --json live disable os_launcher
    [ "$LAST_RC" -eq 0 ] || { echo "initial pause os_launcher failed!" >&2; exit 1; }

    # Widen arc_stage from 24 deg -> 32 deg so Inst state is visibly mutated before suspend/resume.
    run_verdict "os_arc_widen" ctl --json live call arc_stage widen
    [ "$LAST_RC" -eq 0 ] || { echo "arc_stage widen failed!" >&2; exit 1; }
    python3 -I - "$LAST_OUT" <<'PY'
import json, sys
d = json.loads(sys.argv[1])
rep = (d.get("result") or {}).get("reply") or ""
assert "arc_deg=32" in rep and "edits=1" in rep, f"unexpected arc widen reply: {d}"
PY
    run_verdict "os_list_workspace_ready" ctl --json live list
    python3 -I - "$LAST_OUT" <<'PY'
import json, sys
d = json.loads(sys.argv[1])
res = d.get("result") or {}
assert (res.get("owners") or {}).get("arrange") == "arc_stage", f"expected arrange owner arc_stage: {res}"
mods = {m["name"]: m for m in (res.get("modules") or [])}
assert mods["arc_stage"]["enabled"] is True and "hud" not in mods["arc_stage"]["hooks"], f"arc_stage should be zero-chrome: {mods}"
assert mods["ipc_ledger"]["enabled"] is True and mods["ipc_ledger"]["hooks"] == ["on_event"], f"ipc_ledger should be headless: {mods}"
assert mods["os_launcher"]["enabled"] is False, f"os_launcher should start paused on-demand: {mods}"
PY
    # Shot 01 (clean Workspace tab + 32 deg 3D arc + ZERO floating HUD chrome!)
    run_verdict "os_dock_tab_workspace" ctl --json dock-tab workspace
    [ "$LAST_RC" -eq 0 ] || { echo "dock-tab workspace failed!" >&2; exit 1; }
    sleep 0.25
    ctl shot "$OUT_DIR/shot-01-clean-workspace-3d.png" >/dev/null
    SHA_CLEAN="$(sha_of "$OUT_DIR/shot-01-clean-workspace-3d.png")"
    echo "[shot-01-clean] clean-workspace-3d sha=$SHA_CLEAN"
    [ "$SHA_CLEAN" != "$SHA_BASE" ] || { echo "32-deg 3D arc did not change pixels vs baseline!" >&2; exit 1; }

    # 4. Switch Stage's native sidebar to the `Apps` tab and verify hit_boxes + active_tab.
    run_verdict "os_dock_tab_apps" ctl --json dock-tab apps
    [ "$LAST_RC" -eq 0 ] || { echo "dock-tab apps failed!" >&2; exit 1; }
    sleep 0.2
    ctl shot "$OUT_DIR/shot-02-sidebar-apps-tab.png" >/dev/null
    SHA_APPS_TAB="$(sha_of "$OUT_DIR/shot-02-sidebar-apps-tab.png")"
    echo "[shot-02] sidebar-apps-tab sha=$SHA_APPS_TAB"
    [ "$SHA_APPS_TAB" != "$SHA_CLEAN" ] || { echo "switching sidebar to Apps tab did not update pixels!" >&2; exit 1; }

    run_verdict "os_tree_check_dock_apps" ctl --json tree
    python3 -I - "$LAST_OUT" <<'PY'
import json, sys
d = json.loads(sys.argv[1])
res = d.get("result") or {}
dock = None
for out in res.get("outputs", []):
    for layer in out.get("hud_layers", []):
        if layer.get("kind") == "dock":
            dock = layer
            break
assert dock is not None, f"dock HUD layer missing from tree: {res}"
assert dock.get("active_tab") == "apps", f"expected active_tab == 'apps', got: {dock}"
ids = {hb.get("id") for hb in dock.get("hit_boxes", [])}
for want in (
    "dock:tab:workspace",
    "dock:tab:apps",
    "dock:app_list",
    "dock:app:toggle:arc_stage",
    "dock:app:toggle:ipc_ledger",
    "dock:app:toggle:os_launcher",
    "dock:app:keep:arc_stage",
    "dock:app:unload:arc_stage",
):
    assert want in ids, f"missing dock hit_box {want!r} in {sorted(ids)}"
PY

    # 5. 0-frame teardown (`live disable arc_stage`) -> flattened immediately & PAUSED in Sidebar `Apps` tab!
    run_verdict "os_disable_arc" ctl --json live disable arc_stage
    [ "$LAST_RC" -eq 0 ] || { echo "live disable arc_stage failed!" >&2; exit 1; }
    python3 -I - "$LAST_OUT" <<'PY'
import json, sys
d = json.loads(sys.argv[1])
res = d.get("result") or {}
assert res.get("ok") is True and res.get("enabled") is False, f"unexpected disable verdict: {d}"
assert res.get("has_state") is True, f"Inst state should remain present: {d}"
assert (res.get("owners") or {}).get("arrange") is None, f"arrange owner not cleared on disable: {d}"
PY
    sleep 0.2
    ctl shot "$OUT_DIR/shot-03-sidebar-arc-paused.png" >/dev/null
    SHA_PAUSED="$(sha_of "$OUT_DIR/shot-03-sidebar-arc-paused.png")"
    echo "[shot-03] sidebar-arc-paused sha=$SHA_PAUSED"
    [ "$SHA_PAUSED" != "$SHA_APPS_TAB" ] || { echo "disable arc_stage did not visually flatten/pause!" >&2; exit 1; }

    # 6. State-preserving resume (`live enable arc_stage`) -> 32 deg Inst state back with 0 recompile!
    run_verdict "os_enable_arc" ctl --json live enable arc_stage
    [ "$LAST_RC" -eq 0 ] || { echo "live enable arc_stage failed!" >&2; exit 1; }
    python3 -I - "$LAST_OUT" <<'PY'
import json, sys
d = json.loads(sys.argv[1])
res = d.get("result") or {}
assert res.get("ok") is True and res.get("enabled") is True, f"unexpected enable verdict: {d}"
assert res.get("gen") == 1, f"enable unexpectedly recompiled (gen != 1): {d}"
assert (res.get("owners") or {}).get("arrange") == "arc_stage", f"arrange owner not restored: {d}"
PY
    run_verdict "os_arc_status_restored" ctl --json live call arc_stage status
    [ "$LAST_RC" -eq 0 ] || { echo "arc_stage status failed!" >&2; exit 1; }
    python3 -I - "$LAST_OUT" <<'PY'
import json, sys
d = json.loads(sys.argv[1])
rep = (d.get("result") or {}).get("reply") or ""
assert "arc_deg=32" in rep and "edits=1" in rep, f"arc_stage lost Inst state across disable/enable: {d}"
PY
    sleep 0.2
    ctl shot "$OUT_DIR/shot-04-sidebar-arc-restored.png" >/dev/null
    SHA_RESTORED="$(sha_of "$OUT_DIR/shot-04-sidebar-arc-restored.png")"
    echo "[shot-04] sidebar-arc-restored sha=$SHA_RESTORED"
    [ "$SHA_RESTORED" != "$SHA_PAUSED" ] || { echo "enable arc_stage did not visually restore 3D arc!" >&2; exit 1; }

    # Per-hook mute/unmute check (arrange only).
    run_verdict "os_mute_arc_arrange" ctl --json live disable arc_stage --hook arrange
    [ "$LAST_RC" -eq 0 ] || { echo "mute arc_stage arrange failed!" >&2; exit 1; }
    python3 -I - "$LAST_OUT" <<'PY'
import json, sys
d = json.loads(sys.argv[1])
res = d.get("result") or {}
assert "arrange" in (res.get("muted_hooks") or []) and (res.get("owners") or {}).get("arrange") is None, f"unexpected mute verdict: {d}"
PY
    run_verdict "os_unmute_arc_arrange" ctl --json live enable arc_stage --hook arrange
    [ "$LAST_RC" -eq 0 ] || { echo "unmute arc_stage arrange failed!" >&2; exit 1; }
    python3 -I - "$LAST_OUT" <<'PY'
import json, sys
d = json.loads(sys.argv[1])
res = d.get("result") or {}
assert res.get("muted_hooks") == [] and (res.get("owners") or {}).get("arrange") == "arc_stage", f"unexpected unmute verdict: {d}"
PY

    # 7. Toggle `os_launcher` ON on-demand -> spawn & label real `g3d-termd` terminal + 0-frame IPC to headless `ipc_ledger`.
    run_verdict "os_enable_launcher_ondemand" ctl --json live enable os_launcher
    [ "$LAST_RC" -eq 0 ] || { echo "enable os_launcher failed!" >&2; exit 1; }
    run_verdict "os_launcher_spawn_labeled" ctl --json live call os_launcher "spawn_labeled:os-studio-term"
    [ "$LAST_RC" -eq 0 ] || { echo "os_launcher spawn_labeled failed!" >&2; exit 1; }
    python3 -I - "$LAST_OUT" <<'PY'
import json, sys
d = json.loads(sys.argv[1])
res = d.get("result") or {}
assert res.get("ok") is True, f"spawn_labeled not ok: {d}"
assert int(res.get("applied_effects", 0)) >= 3, f"expected >=3 applied effects: {d}"
assert int(res.get("ipc_delivered", 0)) >= 1, f"expected 0-frame IPC delivered in same turn: {d}"
PY
    wait_windows 4
    sleep 0.5
    run_verdict "os_ledger_ipc_check" ctl --json live call ipc_ledger status
    [ "$LAST_RC" -eq 0 ] || { echo "ipc_ledger status failed!" >&2; exit 1; }
    python3 -I - "$LAST_OUT" <<'PY'
import json, sys
d = json.loads(sys.argv[1])
rep = (d.get("result") or {}).get("reply") or ""
assert "ipc_rx=1" in rep and "last_sender=os_launcher" in rep and "last_topic=termd.spawn" in rep and "os-studio-term" in rep, f"ipc_ledger missed 0-frame IPC: {d}"
PY
    run_verdict "os_tree_check_labeled_term" ctl --json tree
    python3 -I - "$LAST_OUT" <<'PY'
import json, sys
d = json.loads(sys.argv[1])
res = d.get("result") or {}
titles = []
for out in res.get("outputs", []):
    for ws in out.get("workspaces", []):
        for w in ws.get("windows", []):
            titles.append(w.get("title") or "")
assert len(titles) >= 4, f"expected >=4 windows after SpawnTerminal, got {titles}"
assert any("os-studio-term" in t for t in titles), f"expected labeled terminal 'os-studio-term' in {titles}"
PY
    ctl shot "$OUT_DIR/shot-05-launcher-ondemand-ipc.png" >/dev/null
    SHA_SPAWN="$(sha_of "$OUT_DIR/shot-05-launcher-ondemand-ipc.png")"
    echo "[shot-05] launcher-ondemand-ipc sha=$SHA_SPAWN"

    # Also exercise FocusTerminal + SpawnAgent graceful degradation + `stagectl live send`.
    run_verdict "os_launcher_focus_term" ctl --json live call os_launcher "focus_term:1"
    [ "$LAST_RC" -eq 0 ] || { echo "os_launcher focus_term:1 failed!" >&2; exit 1; }
    run_verdict "os_launcher_spawn_agent_degraded" ctl --json live call os_launcher "spawn_agent:studio-bot"
    [ "$LAST_RC" -eq 0 ] || { echo "os_launcher spawn_agent degraded check failed!" >&2; exit 1; }
    run_verdict "os_cli_send_ipc" ctl --json live send ipc_ledger cli.audit "zero-frame cli ipc ok"
    [ "$LAST_RC" -eq 0 ] || { echo "live send ipc_ledger failed!" >&2; exit 1; }
    python3 -I - "$LAST_OUT" <<'PY'
import json, sys
d = json.loads(sys.argv[1])
res = d.get("result") or {}
assert res.get("ok") is True and "cli.audit" in (res.get("reply") or ""), f"unexpected live send verdict: {d}"
PY

    # 8. One-shot sandboxed Rust REPL eval (`stagectl live eval`) + adversarial eval refusal.
    EVAL_SNIP='let p = live::program_count(h); let t = live::terminal_count(h); live::send_message(h, "ipc_ledger", "repl.eval", &format!("eval saw {p} resident programs & {t} termd terminals")); live::notice(h, "stagectl live eval executed!", [0.22, 0.85, 0.98, 1.0]); live::reply(h, &format!("eval_ok programs={p} terminals={t}"));'
    run_verdict "os_live_eval" ctl --json live eval "$EVAL_SNIP"
    [ "$LAST_RC" -eq 0 ] || { echo "stagectl live eval failed!" >&2; exit 1; }
    python3 -I - "$LAST_OUT" <<'PY'
import json, sys
d = json.loads(sys.argv[1])
res = d.get("result") or {}
assert res.get("ok") is True, f"live eval not ok: {d}"
rep = res.get("reply") or ""
assert "eval_ok programs=3" in rep and "terminals=4" in rep, f"unexpected eval reply: {d}"
assert int(res.get("applied_effects", 0)) >= 2, f"expected >=2 applied effects from eval: {d}"
assert int(res.get("ipc_delivered", 0)) >= 1, f"expected 0-frame IPC from eval: {d}"
PY
    run_verdict "os_ledger_after_eval" ctl --json live call ipc_ledger status
    python3 -I - "$LAST_OUT" <<'PY'
import json, sys
d = json.loads(sys.argv[1])
rep = (d.get("result") or {}).get("reply") or ""
assert "last_sender=<eval>" in rep and "last_topic=repl.eval" in rep, f"ipc_ledger missed eval IPC: {d}"
PY
    run_verdict "os_live_eval_adv_fs" ctl --json live eval 'let _ = std::fs::read_to_string("/etc/passwd");'
    [ "$LAST_RC" -ne 0 ] || { echo "adversarial live eval unexpectedly succeeded!" >&2; exit 1; }

    # Toggle on-demand os_launcher back OFF (0-frame dismissal -> uncluttered workspace).
    run_verdict "os_pause_launcher_done" ctl --json live disable os_launcher
    [ "$LAST_RC" -eq 0 ] || { echo "disable os_launcher failed!" >&2; exit 1; }

    # 9. Persist disabled state across fresh Stage PID (`live/state.json`), then clean up.
    run_verdict "os_keep_arc" ctl --json live keep arc_stage
    [ "$LAST_RC" -eq 0 ] || { echo "keep arc_stage failed!" >&2; exit 1; }
    run_verdict "os_keep_ledger" ctl --json live keep ipc_ledger
    [ "$LAST_RC" -eq 0 ] || { echo "keep ipc_ledger failed!" >&2; exit 1; }
    run_verdict "os_disable_arc_persisted" ctl --json live disable arc_stage
    [ "$LAST_RC" -eq 0 ] || { echo "disable kept arc_stage failed!" >&2; exit 1; }
    python3 -I - "$LAST_OUT" <<'PY'
import json, sys
d = json.loads(sys.argv[1])
assert (d.get("result") or {}).get("persisted") is True, f"expected persisted=true in state.json: {d}"
PY
    reboot_stage "os_state_reboot"
    run_verdict "os_list_after_reboot" ctl --json live list
    python3 -I - "$LAST_OUT" <<'PY'
import json, sys
d = json.loads(sys.argv[1])
mods = {m["name"]: m for m in ((d.get("result") or {}).get("modules") or [])}
assert "arc_stage" in mods and mods["arc_stage"]["enabled"] is False, f"expected arc_stage restored PAUSED after reboot: {mods}"
assert "ipc_ledger" in mods and mods["ipc_ledger"]["enabled"] is True, f"expected ipc_ledger restored RUNNING after reboot: {mods}"
PY
    ctl --json live drop arc_stage >/dev/null
    ctl --json live drop ipc_ledger >/dev/null

    python3 -I "$REPO/tools/live-demo/make-strip.py" \
        "$OUT_DIR/strip-os.png" "$OUT_DIR/diff-os.json" \
        "1: Clean 3D Workspace (0 Chrome)=$OUT_DIR/shot-01-clean-workspace-3d.png" \
        "2: Native Sidebar Apps Tab=$OUT_DIR/shot-02-sidebar-apps-tab.png" \
        "3: Arc Paused (0-Frame Flat)=$OUT_DIR/shot-03-sidebar-arc-paused.png" \
        "4: Arc Resumed (32 deg Inst)=$OUT_DIR/shot-04-sidebar-arc-restored.png" \
        "5: On-Demand Studio + 0-Frame IPC=$OUT_DIR/shot-05-launcher-ondemand-ipc.png"

    echo "scenario: OS DEMO COMPLETE (outputs in $OUT_DIR)"
    exit 0
fi

# --- Step 1: Baseline with real terminals ---
ctl spawn term --title "agent-shell" >/dev/null
ctl spawn term --title "build-logs" >/dev/null
if [ "$MODE" = "full" ]; then
    ctl spawn term --title "metrics" >/dev/null
    wait_windows 3
else
    wait_windows 2
fi
# Brief settle so initial shell prompts paint before baseline capture.
sleep 0.4
ctl shot "$OUT_DIR/shot-A-baseline.png" >/dev/null
SHA_A="$(sha_of "$OUT_DIR/shot-A-baseline.png")"
echo "[shot-A] baseline sha=$SHA_A"

# --- M1 thin slice: load HUD card -> shot -> 7 adversarial checks -> shot ---
run_verdict "m1_load_hud" ctl --json live load m1_hud "$MODS/m1_hud.rs"
[ "$LAST_RC" -eq 0 ] || { echo "M1 hud load failed!" >&2; exit 1; }
ctl shot "$OUT_DIR/shot-M1-hud.png" >/dev/null
SHA_M1="$(sha_of "$OUT_DIR/shot-M1-hud.png")"
echo "[shot-M1] hud sha=$SHA_M1 (changed=$([ "$SHA_M1" != "$SHA_A" ] && echo yes || echo no))"
[ "$SHA_M1" != "$SHA_A" ] || { echo "M1 HUD did not change pixels!" >&2; exit 1; }

# 6 adversarial modules (type error, std::fs, unsafe, fuel loop, alloc OOM, panic)
for adv in bad_type bad_fs bad_unsafe bad_loop bad_oom bad_panic; do
    run_verdict "adv_${adv}" ctl --json live load "adv_${adv}" "$MODS/adversarial/${adv}.rs"
    [ "$LAST_RC" -ne 0 ] || { echo "adversarial $adv unexpectedly succeeded!" >&2; exit 1; }
done
# Also replace active m1_hud with an infinite loop -> must refuse and keep last-good HUD live!
run_verdict "adv_replace_loop" ctl --json live load m1_hud "$MODS/adversarial/bad_loop.rs"
[ "$LAST_RC" -ne 0 ] || { echo "adv_replace_loop unexpectedly succeeded!" >&2; exit 1; }
ctl ping >/dev/null
ctl shot "$OUT_DIR/shot-M1-after-adversarial.png" >/dev/null
SHA_M1_AFTER="$(sha_of "$OUT_DIR/shot-M1-after-adversarial.png")"
[ "$SHA_M1_AFTER" != "$SHA_A" ] || { echo "M1 HUD disappeared after adversarial attacks!" >&2; exit 1; }
run_verdict "m1_list" ctl --json live list

if [ "$MODE" = "m1" ]; then
    python3 -I "$REPO/tools/live-demo/make-strip.py" \
        "$OUT_DIR/strip-m1.png" "$OUT_DIR/diff-m1.json" \
        "A: Baseline=$OUT_DIR/shot-A-baseline.png" \
        "M1: Live HUD=$OUT_DIR/shot-M1-hud.png" \
        "M1: After 7 Adversarial=$OUT_DIR/shot-M1-after-adversarial.png"
    echo "scenario: M1 COMPLETE"
    exit 0
fi

# --- M2: keep -> stop by PID -> fresh Stage PID -> persisted pixels ---
run_verdict "m2_keep" ctl --json live keep m1_hud
[ "$LAST_RC" -eq 0 ] || { echo "M2 keep failed!" >&2; exit 1; }
reboot_stage "after_keep"
run_verdict "m2_list_after_reboot" ctl --json live list
ctl shot "$OUT_DIR/shot-M2-persisted.png" >/dev/null

if [ "$MODE" = "m2" ]; then
    run_verdict "m2_drop" ctl --json live drop m1_hud
    reboot_stage "after_drop"
    run_verdict "m2_list_after_drop" ctl --json live list
    ctl shot "$OUT_DIR/shot-M2-dropped.png" >/dev/null
    python3 -I "$REPO/tools/live-demo/make-strip.py" \
        "$OUT_DIR/strip-m2.png" "$OUT_DIR/diff-m2.json" \
        "A: Baseline=$OUT_DIR/shot-A-baseline.png" \
        "M1: Live HUD=$OUT_DIR/shot-M1-hud.png" \
        "M2: Persisted Reboot=$OUT_DIR/shot-M2-persisted.png" \
        "M2: Dropped Reboot=$OUT_DIR/shot-M2-dropped.png"
    echo "scenario: M2 COMPLETE"
    exit 0
fi

# Clean M1 module before full showcase
ctl --json live unload m1_hud >/dev/null
ctl --json live drop m1_hud >/dev/null

# --- Step 2 (M4): Streaming module (v1 -> mid-stream partial apply -> complete v2) ---
run_verdict "stream_load_v1" ctl --json live load stream_hud "$MODS/hud_stream_v1.rs"
[ "$LAST_RC" -eq 0 ] || { echo "stream_hud v1 load failed!" >&2; exit 1; }
ctl shot "$OUT_DIR/shot-B0-stream-v1.png" >/dev/null

# Send a mid-function prefix directly via ControlPort so we can snapshot the exact
# partial state (banner_title + banner_color patched to green v2 while detail_line stays v1!).
MID_REQ="$(python3 -I - "$MODS/hud_stream_v2.rs" <<'PY'
import json, sys
text = open(sys.argv[1], "r").read()
cut1 = text.index("pub fn detail_line") + 28
print(json.dumps({
    "id": 9001,
    "command": {
        "type": "live",
        "command": {"verb": "stream", "name": "stream_hud", "text": text[:cut1], "done": False},
    },
}))
PY
)"
t0="$(now_ms)"
MID_RC=0
MID_OUT="$(send_control_json "$MID_REQ")" || MID_RC=$?
t1="$(now_ms)"
record_verdict "stream_v2_mid" "$MID_RC" "$((t1 - t0))" "$MID_OUT"
echo "[stream_v2_mid] rc=$MID_RC ($((t1 - t0))ms) $(printf '%s' "$MID_OUT" | cut -c1-220)"
[ "$MID_RC" -eq 0 ] || { echo "stream_v2_mid failed!" >&2; exit 1; }
python3 -I - "$MID_OUT" <<'PY'
import json, sys
d = json.loads(sys.argv[1])
res = d.get("result") or {}
assert res.get("ok") is True and res.get("status") == "applied", f"unexpected mid-stream reply: {d}"
assert int(res.get("kept_items", 0)) > 0, f"expected partial kept_items > 0, got: {d}"
PY
ctl shot "$OUT_DIR/shot-B1-stream-mid.png" >/dev/null

# Now finish via `stagectl live stream stream_hud` (proving the CLI streaming verb too).
t0="$(now_ms)"
STREAM_RC=0
STREAM_FIN="$(cat "$MODS/hud_stream_v2.rs" | ctl --json live stream stream_hud 2>&1)" || STREAM_RC=$?
t1="$(now_ms)"
record_verdict "stream_v2_done" "$STREAM_RC" "$((t1 - t0))" "$STREAM_FIN"
echo "[stream_v2_done] rc=$STREAM_RC ($((t1 - t0))ms) $(printf '%s' "$STREAM_FIN" | tr '\n' ' ' | cut -c1-220)"
[ "$STREAM_RC" -eq 0 ] || { echo "stream_v2_done failed!" >&2; exit 1; }
ctl shot "$OUT_DIR/shot-B2-stream-v2.png" >/dev/null
ctl --json live unload stream_hud >/dev/null

# --- Step 4 (M4): 3D Curved Amphitheater + Stateful HUD + Perspective ---
run_verdict "arc_load" ctl --json live load arc_stage "$MODS/arc_stage.rs"
[ "$LAST_RC" -eq 0 ] || { echo "arc_stage load failed!" >&2; exit 1; }
ctl wm projection perspective >/dev/null
sleep 0.35
ctl shot "$OUT_DIR/shot-C-arc-3d.png" >/dev/null

# Also load hud_card beside arc_stage to show two live modules composing simultaneously!
run_verdict "hud_card_load" ctl --json live load hud_card "$MODS/hud_card.rs"
[ "$LAST_RC" -eq 0 ] || { echo "hud_card load failed!" >&2; exit 1; }
ctl shot "$OUT_DIR/shot-C2-dual-live.png" >/dev/null

# Exercise `stagectl live call` -> guest `on_event` -> Inst state mutation + LiveEffect + pixels!
run_verdict "call_arc_widen" ctl --json live call arc_stage widen
[ "$LAST_RC" -eq 0 ] || { echo "live call arc_stage widen failed!" >&2; exit 1; }
run_verdict "call_hud_cycle" ctl --json live call hud_card cycle_mode
[ "$LAST_RC" -eq 0 ] || { echo "live call hud_card cycle_mode failed!" >&2; exit 1; }
ctl shot "$OUT_DIR/shot-C3-live-call.png" >/dev/null

# --- Step 5 (M3): Loop A core self-patch via `stagectl live patch|revert` ---
DOCK_REL="crates/glyph-ui/src/dock/sections.rs"
DOCK_FILE="$STAGE_SRC/$DOCK_REL"
REAL_STAGE_SRC="$(cd -P "$STAGE_SRC" && pwd)"
REAL_REPO="$(cd -P "$REPO" && pwd)"
if [ "$REAL_STAGE_SRC" = "$REAL_REPO" ]; then
    echo "scenario: refusing to patch working tree directly; pass --export REV via run-demo.sh" >&2
    exit 1
fi
if [ -f "$DOCK_FILE" ]; then
    DISK0="$(sha_of "$DOCK_FILE")"

    # 5a. Ephemeral in-memory core patch (file on disk stays untouched!)
    sed 's/"WORKSPACES"/"LIVE WORKSPACES"/' "$DOCK_FILE" > "$STAGE_DIR/sections_mem.rs"
    run_verdict "tree_patch_ephemeral" ctl --json live patch "$DOCK_REL" "$STAGE_DIR/sections_mem.rs"
    [ "$LAST_RC" -eq 0 ] || { echo "live patch ephemeral failed!" >&2; exit 1; }
    [ "$(sha_of "$DOCK_FILE")" = "$DISK0" ] || { echo "ephemeral live patch unexpectedly modified disk!" >&2; exit 1; }
    ctl shot "$OUT_DIR/shot-D1-tree-patch.png" >/dev/null

    # 5b. Revert in-memory patch back to the file on disk
    run_verdict "tree_patch_revert" ctl --json live revert "$DOCK_REL"
    [ "$LAST_RC" -eq 0 ] || { echo "live revert failed!" >&2; exit 1; }

    # 5c. Refused bad core patch -> exit 1 with diagnostics, live Stage stays healthy!
    sed 's/"WORKSPACES"/42u8 + "WORKSPACES"/' "$DOCK_FILE" > "$STAGE_DIR/sections_bad.rs"
    run_verdict "tree_patch_bad" ctl --json live patch "$DOCK_REL" "$STAGE_DIR/sections_bad.rs"
    [ "$LAST_RC" -ne 0 ] || { echo "bad tree patch unexpectedly succeeded!" >&2; exit 1; }

    # 5d. Refused out-of-tree paths (both relative traversal and absolute path) -> exit 1!
    run_verdict "tree_patch_escape_rel" ctl --json live patch "../../../etc/hostname" "$STAGE_DIR/sections_mem.rs"
    [ "$LAST_RC" -ne 0 ] || { echo "relative out-of-tree live patch unexpectedly succeeded!" >&2; exit 1; }
    run_verdict "tree_patch_escape_abs" ctl --json live patch "/etc/hostname" "$STAGE_DIR/sections_mem.rs"
    [ "$LAST_RC" -ne 0 ] || { echo "absolute out-of-tree live patch unexpectedly succeeded!" >&2; exit 1; }

    # 5e. Persist a distinct core patch to the exported source tree (--keep)!
    sed 's/"WORKSPACES"/"KEPT WORKSPACES"/' "$DOCK_FILE" > "$STAGE_DIR/sections_kept.rs"
    run_verdict "tree_patch_keep" ctl --json live patch "$DOCK_REL" "$STAGE_DIR/sections_kept.rs" --keep
    [ "$LAST_RC" -eq 0 ] || { echo "live patch --keep failed!" >&2; exit 1; }
    [ "$(sha_of "$DOCK_FILE")" = "$(sha_of "$STAGE_DIR/sections_kept.rs")" ] || {
        echo "live patch --keep did not persist file to disk!" >&2
        exit 1
    }
    ctl shot "$OUT_DIR/shot-D2-tree-kept.png" >/dev/null
    run_verdict "tree_patch_list" ctl --json live list
fi

# --- Step 6: Keep guests -> Stop by PID -> Fresh Boot -> Persisted System Back ---
run_verdict "final_keep_arc" ctl --json live keep arc_stage
[ "$LAST_RC" -eq 0 ] || { echo "keep arc_stage failed!" >&2; exit 1; }
run_verdict "final_keep_hud" ctl --json live keep hud_card
[ "$LAST_RC" -eq 0 ] || { echo "keep hud_card failed!" >&2; exit 1; }
reboot_stage "persisted_reboot"
ctl wm projection perspective >/dev/null
sleep 0.35
run_verdict "persisted_list" ctl --json live list
ctl shot "$OUT_DIR/shot-E-persisted.png" >/dev/null

# --- Step 7: Drop guests + restore core tree -> Restart -> Clean System ---
run_verdict "final_drop_arc" ctl --json live drop arc_stage
run_verdict "final_drop_hud" ctl --json live drop hud_card
if [ -f "$DOCK_FILE" ]; then
    git -C "$REPO" show "$SHA:$DOCK_REL" > "$STAGE_DIR/sections_orig.rs"
    mv "$STAGE_DIR/sections_orig.rs" "$DOCK_FILE"
fi
reboot_stage "dropped_reboot"
run_verdict "dropped_list" ctl --json live list
python3 -I - "$LAST_OUT" <<'PY'
import json, sys
d = json.loads(sys.argv[1])
res = d.get("result") or {}
assert res.get("modules") == [], f"expected 0 modules after drop+reboot, got: {d}"
PY
ctl shot "$OUT_DIR/shot-F-dropped.png" >/dev/null

python3 -I "$REPO/tools/live-demo/make-strip.py" \
    "$OUT_DIR/strip-full.png" "$OUT_DIR/diff-full.json" \
    "A: Baseline=$OUT_DIR/shot-A-baseline.png" \
    "M1: Live HUD=$OUT_DIR/shot-M1-hud.png" \
    "B1: Mid-Stream Partial=$OUT_DIR/shot-B1-stream-mid.png" \
    "B2: Stream Complete=$OUT_DIR/shot-B2-stream-v2.png" \
    "C1: 3D Arc + Dual HUD=$OUT_DIR/shot-C2-dual-live.png" \
    "C2: Live Call (32 deg + Emerald)=$OUT_DIR/shot-C3-live-call.png" \
    "D: Core Tree Patch (Kept)=$OUT_DIR/shot-D2-tree-kept.png" \
    "E: Persisted Reboot=$OUT_DIR/shot-E-persisted.png" \
    "F: Dropped Reboot=$OUT_DIR/shot-F-dropped.png"

echo "scenario: FULL DEMO COMPLETE (outputs in $OUT_DIR)"
