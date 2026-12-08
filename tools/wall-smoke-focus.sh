#!/usr/bin/env bash
# tools/wall-smoke-focus.sh — end-to-end smoke of publishing the wall's focus to the agent
# bus for a voice bot (`wall.focus.publish`; voicebot's docs/research/wall-focus-voice-contract.md).
#
# Starts an isolated scratch g3d-termd + glyph3d-native --wall in namespace `focus` under
# /tmp/g3d-focus-$$, with a stub `agent` that records the argv of every `agent focus` it is
# asked to run (the flags exist only on rmuxai's zenoh-bus build, not in the installed CLI),
# and that rejects them as an older agent does while $D/data/reject exists. It checks that
# publishing is off by default; publishes a raw terminal and an agent's terminal with
# --for-bot; coalesces a burst of focus changes into one run; clears when turned off and when
# the wall quits; and, against an agent that rejects the flags, says so once and then runs
# nothing more until publishing is turned on again. It kills only the PIDs it started.

set -uo pipefail

REPO_ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$REPO_ROOT"
# shellcheck source=lib/fresh-exec.sh
source "$REPO_ROOT/tools/lib/fresh-exec.sh"
# shellcheck source=lib/window-note.sh
source "$REPO_ROOT/tools/lib/window-note.sh"
export PATH="${HOME}/.local/bin:${PATH}"

BIN="${GLYPH_RENDERER:-$REPO_ROOT/target/release/glyph3d-native}"
WALLCTL="$REPO_ROOT/target/release/wallctl"
G3D="${HOME}/.local/bin/g3d"
NS="focus"

if [[ ! -x "$BIN" || ! -x "$WALLCTL" ]]; then
    echo "ERR: missing $BIN or $WALLCTL (build --release -p glyph3d-native -p wall-control first)" >&2
    exit 1
fi

D="/tmp/g3d-focus-$$"
mkdir -m 700 -p "$D/bin" "$D/data"
export G3D_TERMD_DIR="$D"
# Covered or minimised, the window keeps its agents feed: anything on a person's desktop
# may cover it mid-run, and the checks read the feed (`window_note` says when it was).
export GLYPH_WALL_VISIBILITY="always"
FOCUS_LOG="$D/data/focus.log"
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
    manage) cat "$D/data/view.json"; printf '\n' ;;
    events) printf '{"kind":"connected"}\n'; exec sleep 600 ;;
    history) printf '[]\n' ;;
    attach) printf 'STUB_ATTACHED %s\n' "\${2:-}"; exec sleep 600 ;;
    focus)
        shift
        if [ -f "$D/data/reject" ]; then
            echo "REJECTED \$*" >>"$FOCUS_LOG"
            echo "error: unexpected argument '--client' found" >&2
            exit 2
        fi
        echo "\$*" >>"$FOCUS_LOG"
        ;;
    *) exit 0 ;;
esac
EOF
chmod +x "$D/bin/agent"
warm_up_exec "$D/bin/agent"
export PATH="$D/bin:${PATH}"

SHOT_DIR="$REPO_ROOT/target/glyph-scratch/wall-smoke-focus"
mkdir -p "$SHOT_DIR"
rm -f "$SHOT_DIR"/*.png "$SHOT_DIR"/wall.log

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
if [[ "$LAST" == "--client wall --terminal t1 --ns focus --for-bot voicebot" ]] && grep -q "focus publishing on · for voicebot" <<<"$SAID"; then
    record_pass "raw terminal, --for-bot" "$LAST"
else
    record_fail "raw terminal, --for-bot" "log: $LAST / said: $SAID"
fi

# ── 3. A burst of focus changes publishes once, the last ─────────────────────
BEFORE="$(lines)"
ctl wall.focus t2 >/dev/null
ctl wall.focus t1 >/dev/null
ctl wall.focus t2 >/dev/null
wait_lines $((BEFORE + 1))
sleep 0.6
if [[ "$(lines)" -eq $((BEFORE + 1)) && "$(tail -1 "$FOCUS_LOG")" == "--client wall --terminal t2 --ns focus --for-bot voicebot" ]]; then
    record_pass "a burst is coalesced" "3 changes -> 1 run: $(tail -1 "$FOCUS_LOG")"
else
    record_fail "a burst is coalesced" "$(( $(lines) - BEFORE )) runs: $(tail -3 "$FOCUS_LOG" | tr '\n' '|')"
fi

# ── 4. An agent's terminal publishes the agent; `any` drops --for-bot ────────
for _ in $(seq 1 100); do ctl wall.bus 2>/dev/null | grep -q "helper@laptop-2" && break; sleep 0.05; done
ctl wall.focus.publish any >/dev/null
ctl wall.attach helper >/dev/null
for _ in $(seq 1 100); do
    tail -1 "$FOCUS_LOG" | grep -q "helper" && break
    sleep 0.05
done
LAST="$(tail -1 "$FOCUS_LOG")"
W="$(where_focus)"
if [[ "$LAST" == "--client wall helper@laptop-2" ]] && grep -q 'state=ok last="focus --client wall helper@laptop-2"' <<<"$W"; then
    record_pass "agent terminal, any bot" "$LAST; $W"
else
    record_fail "agent terminal, any bot" "log: $LAST / $W"
fi

# ── 5. Turned off: the focus is taken back ───────────────────────────────────
ctl wall.focus.publish off >/dev/null
for _ in $(seq 1 100); do tail -1 "$FOCUS_LOG" | grep -q -- "--clear" && break; sleep 0.05; done
BEFORE="$(lines)"
ctl wall.focus t1 >/dev/null
sleep 0.6
if [[ "$(tail -1 "$FOCUS_LOG")" == "--client wall --clear" && "$(lines)" -eq "$BEFORE" ]]; then
    record_pass "off clears, then stays quiet" "$(tail -1 "$FOCUS_LOG")"
else
    record_fail "off clears, then stays quiet" "$(tail -2 "$FOCUS_LOG" | tr '\n' '|')"
fi

# ── 6. An agent that rejects the flags: one notice, then nothing ─────────────
touch "$D/data/reject"
ctl wall.focus.publish on >/dev/null
wait_lines $((BEFORE + 1))
for _ in $(seq 1 60); do where_focus | grep -q "state=unsupported" && break; sleep 0.05; done
NOTICE="$(ctl app.where | grep '^notice ')"
REJECTS="$(grep -c '^REJECTED' "$FOCUS_LOG")"
ctl wall.focus t2 >/dev/null
sleep 0.5
ctl wall.focus t1 >/dev/null
sleep 0.6
REJECTS_AFTER="$(grep -c '^REJECTED' "$FOCUS_LOG")"
REPORT="$(ctl wall.focus.publish | tail -1)"
if [[ "$REJECTS" -eq 1 && "$REJECTS_AFTER" -eq 1 ]] && grep -q "does not know \`agent focus --client\`" <<<"$NOTICE" \
    && grep -q "not supported by this agent" <<<"$REPORT"; then
    record_pass "rejected flags: once, then quiet" "1 run; ${NOTICE:0:90}…"
else
    record_fail "rejected flags: once, then quiet" "runs $REJECTS then $REJECTS_AFTER; $NOTICE; $REPORT"
fi

# ── 7. Turned on again with a newer agent, then the wall quits: it clears ────
rm -f "$D/data/reject"
ctl wall.focus.publish off >/dev/null
ctl wall.focus.publish on >/dev/null
for _ in $(seq 1 100); do
    tail -1 "$FOCUS_LOG" | grep -qx -- "--client wall --terminal t1 --ns focus" \
        && where_focus | grep -q 'state=ok ' && break
    sleep 0.05
done
PUBLISHED="$(tail -1 "$FOCUS_LOG")"
PERSISTED="$(grep -o '"focusPublish": *true' "$D"/wall-*.json 2>/dev/null | head -1)"
ctl app.quit >/dev/null 2>&1 || true
for _ in $(seq 1 60); do kill -0 "$WALL_PID" 2>/dev/null || break; sleep 0.05; done
LAST="$(tail -1 "$FOCUS_LOG")"
if [[ "$PUBLISHED" == "--client wall --terminal t1 --ns focus" && "$LAST" == "--client wall --clear" ]]; then
    record_pass "retried, and quitting clears" "$PUBLISHED, then $LAST"
else
    record_fail "retried, and quitting clears" "published: $PUBLISHED / last: $LAST"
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
