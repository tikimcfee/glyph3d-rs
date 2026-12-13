#!/usr/bin/env bash
# tools/wall-smoke-focus.sh — end-to-end smoke of publishing the wall's focus to the agent
# bus for a voice bot (`wall.focus.publish`; voicebot's docs/research/wall-focus-voice-contract.md).
#
# Starts an isolated scratch g3d-termd + glyph3d-native --wall in namespace `focus` under
# /tmp/g3d-focus-$$, with a fake control.sock (`fake-bus`) that records every
# `focus_set`, `focus_clear`, and client disconnect as NDJSON, holds replies while
# `$D/data/hold-focus` exists, and answers `focus_set` with an error while `$D/data/reject`
# exists. It checks that publishing is off by default; publishes a raw terminal and an agent's
# terminal with `for_bot`; coalesces an in-flight burst of focus changes (newest wins); clears
# when turned off; on a rejected `focus_set`, posts one notice and stays quiet while unchanged;
# retries when turned on again; and on quit closes the connection without sending a clobbering
# `focus_clear` (the bus clears on EOF). It kills only the PIDs it started.

set -uo pipefail

REPO_ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$REPO_ROOT"
# shellcheck source=lib/fresh-exec.sh
source "$REPO_ROOT/tools/lib/fresh-exec.sh"
# shellcheck source=lib/window-note.sh
source "$REPO_ROOT/tools/lib/window-note.sh"
export PATH="${HOME}/.local/bin:${PATH}"

BIN="${GLYPH_RENDERER:-$REPO_ROOT/target/release/glyph3d-native}"
WALLCTL="${WALLCTL:-$REPO_ROOT/target/release/wallctl}"
FAKE_BUS="${FAKE_BUS:-$REPO_ROOT/target/release/fake-bus}"
G3D="${HOME}/.local/bin/g3d"
NS="focus"

if [[ ! -x "$BIN" || ! -x "$WALLCTL" ]]; then
    echo "ERR: missing $BIN or $WALLCTL (build --release -p glyph3d-native -p wall-control first)" >&2
    exit 1
fi
if [[ ! -x "$FAKE_BUS" ]]; then
    (unset CARGO_TARGET_DIR; cargo build --quiet --release -p fleet-client --features test-support --bin fake-bus) >&2 || exit 1
fi

D="/tmp/g3d-focus-$$"
mkdir -m 700 -p "$D/bin" "$D/data"
export G3D_TERMD_DIR="$D"
# Covered or minimised, the window keeps its agents feed: anything on a person's desktop
# may cover it mid-run, and the checks read the feed (`window_note` says when it was).
export GLYPH_WALL_VISIBILITY="always"
FOCUS_LOG="$D/data/focus.jsonl"
: >"$FOCUS_LOG"

python3 - "$D" <<'PY'
import json, sys
d = sys.argv[1]
agent = {"name": "helper", "backend": "claude", "session": "helper", "cwd": d,
         "created_at": "2026-11-28T17:00:00Z", "live": True, "attached": True, "status": "idle"}
with open(d + "/data/view.json", "w") as fh:
    json.dump({"at": "2026-11-28T17:00:00Z", "host": "laptop-2",
               "hosts": [{"host": "laptop-2", "reachable": True, "agents": [agent], "sessions": []}]}, fh)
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
    attach) printf 'STUB_ATTACHED %s\n' "\${2:-}"; exec sleep 600 ;;
    *) exit 0 ;;
esac
EOF
chmod +x "$D/bin/agent"
warm_up_exec "$D/bin/agent"
export PATH="$D/bin:${PATH}"

SHOT_DIR="$REPO_ROOT/target/glyph-scratch/wall-smoke-focus"
mkdir -p "$SHOT_DIR"
rm -f "$SHOT_DIR"/*.png "$SHOT_DIR"/wall.log "$SHOT_DIR"/fake-bus.log

WALL_PID=""
FAKE_BUS_PID=""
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
    if [[ -n "$FAKE_BUS_PID" ]]; then
        kill "$FAKE_BUS_PID" 2>/dev/null || true
        wait "$FAKE_BUS_PID" 2>/dev/null || true
    fi
    if [[ -x "$G3D" ]]; then
        "$G3D" --ns "$NS" stop >/dev/null 2>&1 || true
    fi
    rm -rf "$D"
}
trap cleanup EXIT INT TERM

BUS_DIR="$D/bin/.rmuxai/bus"
"$FAKE_BUS" \
    --bus-dir "$BUS_DIR" \
    --view "$D/data/view.json" \
    --focus-log "$FOCUS_LOG" \
    --hold-focus-flag "$D/data/hold-focus" \
    --reject-focus-flag "$D/data/reject" >"$SHOT_DIR/fake-bus.log" 2>&1 &
FAKE_BUS_PID=$!
BUS_READY=0
for _ in $(seq 1 100); do
    if [[ -f "$BUS_DIR/ready" && -S "$BUS_DIR/control.sock" && -S "$BUS_DIR/stream.sock" ]]; then
        BUS_READY=1
        break
    fi
    kill -0 "$FAKE_BUS_PID" 2>/dev/null || break
    sleep 0.05
done
if [[ "$BUS_READY" -ne 1 ]]; then
    echo "FAIL  startup: fake-bus sockets never appeared (see $SHOT_DIR/fake-bus.log)" >&2
    exit 1
fi

PASS_COUNT=0
FAIL_COUNT=0
ctl() { "$WALLCTL" --ns "$NS" "$@"; }
record_pass() { PASS_COUNT=$((PASS_COUNT + 1)); printf 'PASS  %-36s %s\n' "$1" "$2"; }
record_fail() {
    FAIL_COUNT=$((FAIL_COUNT + 1))
    local shot="$SHOT_DIR/fail-${1//[^a-zA-Z0-9_-]/_}.png"
    ctl app.shot "$shot" >/dev/null 2>&1 || true
    printf 'FAIL  %-36s %s  [shot: %s]\n' "$1" "$2" "$shot"
}
lines() { wc -l <"$FOCUS_LOG" | tr -d ' '; }
# Wait until the focus log has at least $1 lines (or give up after ~5 s).
wait_lines() {
    for _ in $(seq 1 100); do
        [[ "$(lines)" -ge "$1" ]] && return 0
        sleep 0.05
    done
    return 1
}
where_focus() { ctl app.where | grep '^focus_publish '; }
focus_matches() {
    local line="$1" expr="$2"
    python3 -c "import json, sys; d = json.loads(sys.argv[1]); sys.exit(0 if ($expr) else 1)" "$line" 2>/dev/null
}

(cd "$D" && "$BIN" --wall --wall-ns "$NS") >"$SHOT_DIR/wall.log" 2>&1 &
WALL_PID=$!
for _ in $(seq 1 240); do
    ctl app.where 2>/dev/null | grep -q "^terminal t1 " && break
    sleep 0.05
done
ctl wall.spawn >/dev/null
for _ in $(seq 1 100); do
    ctl app.where | grep -q "^terminal t2 " && break
    sleep 0.05
done

# ── 1. Off by default ────────────────────────────────────────────────────────
ctl wall.focus t1 >/dev/null
sleep 0.6
W="$(where_focus)"
if [[ "$(lines)" -eq 0 && "$W" == 'focus_publish on=false for_bot=- state=idle last=""' ]]; then
    record_pass "off by default" "$W"
else
    record_fail "off by default" "$(lines) runs; $W"
fi

# ── 2. A raw terminal, for a bot ─────────────────────────────────────────────
SAID="$(ctl wall.focus.publish voicebot)"
wait_lines 1
LAST="$(tail -1 "$FOCUS_LOG")"
if focus_matches "$LAST" "d.get('op')=='focus_set' and d.get('client')=='wall' and d.get('terminal')=='t1' and d.get('ns')=='focus' and d.get('for_bot')=='voicebot' and not d.get('agent')" \
    && grep -q "focus publishing on · for voicebot" <<<"$SAID"; then
    record_pass "raw terminal, for_bot" "$LAST"
else
    record_fail "raw terminal, for_bot" "log: $LAST / said: $SAID"
fi

# ── 3. An in-flight burst of focus changes coalesces (newest wins) ───────────
BEFORE="$(lines)"
touch "$D/data/hold-focus"
ctl wall.focus t2 >/dev/null
wait_lines $((BEFORE + 1))
ctl wall.focus t1 >/dev/null
ctl wall.focus t2 >/dev/null
rm -f "$D/data/hold-focus"
for _ in $(seq 1 100); do
    where_focus | grep -q 'state=ok last="focus_set terminal t2 in focus for voicebot · ok"' && break
    sleep 0.05
done
sleep 0.3
LAST="$(tail -1 "$FOCUS_LOG")"
if [[ "$(lines)" -eq $((BEFORE + 1)) ]] \
    && focus_matches "$LAST" "d.get('op')=='focus_set' and d.get('client')=='wall' and d.get('terminal')=='t2' and d.get('ns')=='focus' and d.get('for_bot')=='voicebot'"; then
    record_pass "a burst is coalesced" "3 changes -> 1 request: $LAST"
else
    record_fail "a burst is coalesced" "$(( $(lines) - BEFORE )) requests: $(tail -3 "$FOCUS_LOG" | tr '\n' '|')"
fi

# ── 4. An agent's terminal publishes the agent; `any` drops for_bot ──────────
for _ in $(seq 1 100); do ctl wall.bus 2>/dev/null | grep -q "helper@laptop-2" && break; sleep 0.05; done
ctl wall.focus.publish any >/dev/null
ctl wall.attach helper >/dev/null
for _ in $(seq 1 100); do
    tail -1 "$FOCUS_LOG" | grep -q '"agent":"helper"' \
        && where_focus | grep -q 'state=ok last="focus_set helper@laptop-2 · ok"' && break
    sleep 0.05
done
LAST="$(tail -1 "$FOCUS_LOG")"
W="$(where_focus)"
if focus_matches "$LAST" "d.get('op')=='focus_set' and d.get('client')=='wall' and d.get('agent')=='helper' and d.get('target_host')=='laptop-2' and not d.get('for_bot')" \
    && grep -q 'state=ok last="focus_set helper@laptop-2 · ok"' <<<"$W"; then
    record_pass "agent terminal, any bot" "$LAST; $W"
else
    record_fail "agent terminal, any bot" "log: $LAST / $W"
fi

# ── 5. Turned off: the focus is taken back ───────────────────────────────────
ctl wall.focus.publish off >/dev/null
for _ in $(seq 1 100); do tail -1 "$FOCUS_LOG" | grep -q '"op":"focus_clear"' && break; sleep 0.05; done
BEFORE="$(lines)"
ctl wall.focus t1 >/dev/null
sleep 0.5
LAST="$(tail -1 "$FOCUS_LOG")"
if focus_matches "$LAST" "d.get('op')=='focus_clear' and d.get('client')=='wall'" && [[ "$(lines)" -eq "$BEFORE" ]]; then
    record_pass "off clears, then stays quiet" "$LAST"
else
    record_fail "off clears, then stays quiet" "$(tail -2 "$FOCUS_LOG" | tr '\n' '|')"
fi

# ── 6. Bus rejects focus_set: one notice, then quiet while unchanged ─────────
touch "$D/data/reject"
ctl wall.focus.publish on >/dev/null
wait_lines $((BEFORE + 1))
for _ in $(seq 1 60); do where_focus | grep -q "state=failed" && break; sleep 0.05; done
NOTICE="$(ctl app.where | grep '^notice ')"
REJECTS="$(grep -c '"rejected":true' "$FOCUS_LOG")"
sleep 0.5
REJECTS_AFTER="$(grep -c '"rejected":true' "$FOCUS_LOG")"
REPORT="$(ctl wall.focus.publish | tail -1)"
if [[ "$REJECTS" -eq 1 && "$REJECTS_AFTER" -eq 1 ]] \
    && grep -q "focus publishing failed: focus rejected (smoke) (said once" <<<"$NOTICE" \
    && grep -q "failed: focus rejected (smoke)" <<<"$REPORT"; then
    record_pass "bus error: one notice, no retry" "1 rejected request; ${NOTICE:0:90}…"
else
    record_fail "bus error: one notice, no retry" "rejects $REJECTS then $REJECTS_AFTER; $NOTICE; $REPORT"
fi

# ── 7. Retried once bus accepts again; quitting closes cleanly (EOF clears) ──
rm -f "$D/data/reject"
ctl wall.focus.publish on >/dev/null
for _ in $(seq 1 100); do
    where_focus | grep -q 'state=ok last="focus_set terminal t1 in focus · ok"' && break
    sleep 0.05
done
PUBLISHED="$(tail -1 "$FOCUS_LOG")"
PERSISTED="$(grep -o '"focusPublish": *true' "$D"/wall-*.json 2>/dev/null | head -1)"
BEFORE_QUIT="$(lines)"
ctl app.quit >/dev/null 2>&1 || true
for _ in $(seq 1 60); do kill -0 "$WALL_PID" 2>/dev/null || break; sleep 0.05; done
wait_lines $((BEFORE_QUIT + 1)) || true
AFTER_QUIT="$(tail -n +"$((BEFORE_QUIT + 1))" "$FOCUS_LOG")"
QUIT_ONLY_EOF="$(python3 -c '
import json, sys
rows = [json.loads(l) for l in sys.stdin if l.strip()]
print(int(len(rows) >= 1 and all(r.get("op") == "disconnect" and r.get("client") == "wall" for r in rows)))
' <<<"$AFTER_QUIT")"
LAST="$(tail -1 "$FOCUS_LOG")"
if focus_matches "$PUBLISHED" "d.get('op')=='focus_set' and d.get('terminal')=='t1' and d.get('ns')=='focus' and not d.get('rejected')" \
    && [[ "$QUIT_ONLY_EOF" == "1" ]]; then
    record_pass "retried, and quit closes on EOF" "$PUBLISHED, then $LAST (no focus_clear)"
else
    record_fail "retried, and quit closes on EOF" "published: $PUBLISHED / after_quit: $(tr '\n' '|' <<<"$AFTER_QUIT")"
fi
if [[ -n "$PERSISTED" ]]; then
    record_pass "the setting is kept" "wall-$NS.json: $PERSISTED"
else
    record_fail "the setting is kept" "no focusPublish: true in $(ls "$D"/wall-*.json 2>/dev/null)"
fi

echo ""
fresh_exec_report
window_note "$WALLCTL" "$NS"
echo "=== FOCUS SMOKE SUMMARY: ${PASS_COUNT} passed, ${FAIL_COUNT} failed ==="
[[ "$FAIL_COUNT" -eq 0 ]]
