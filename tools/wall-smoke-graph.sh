#!/usr/bin/env bash
# tools/wall-smoke-graph.sh — end-to-end smoke of the wall's relationship graph (`wall.graph`).
#
# Starts an isolated scratch g3d-termd + glyph3d-native --wall in namespace `graph` under
# /tmp/g3d-graph-$$, with a stub `agent` that serves a two-agent fleet (`lead` spawned
# `ui`) and a command log (`agent history --json`) holding sends between them: two before
# the wall looks (a backlog) and one written after it has started (live). It checks that
# the wall draws the spawn edge between the two agents' terminals, counts the messages
# from the log, pulses the live one, and takes edges of its own from the CLI
# (`wall.graph.link`, `wall.graph.message`, `wall.graph hide|show`), and saves a PNG of
# the edges under target/glyph-scratch/wall-smoke-graph/. It kills only the PIDs it
# started.

set -uo pipefail

REPO_ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$REPO_ROOT"
export PATH="${HOME}/.local/bin:${PATH}"

BIN="${GLYPH_RENDERER:-$REPO_ROOT/target/release/glyph3d-native}"
WALLCTL="$REPO_ROOT/target/release/wallctl"
G3D="${HOME}/.local/bin/g3d"
NS="graph"

if [[ ! -x "$BIN" || ! -x "$WALLCTL" ]]; then
    echo "ERR: missing $BIN or $WALLCTL (build --release -p glyph3d-native -p wall-control first)" >&2
    exit 1
fi

D="/tmp/g3d-graph-$$"
mkdir -m 700 -p "$D/bin" "$D/data"
export G3D_TERMD_DIR="$D"
HISTORY="$D/data/history.json"

python3 - "$D" "$HISTORY" <<'PY'
import json, sys
d, history = sys.argv[1], sys.argv[2]
agent = lambda name, parent: {
    "name": name, "host": "smoke", "parent": parent, "backend": "claude", "session": name,
    "cwd": d, "created_at": "2026-11-28T17:00:00Z", "live": True, "attached": True,
    "status": "idle",
}
with open(d + "/data/export.jsonl", "w") as fh:
    fh.write(json.dumps({"type": "snapshot", "host": "smoke", "stores": [],
                         "agents": [agent("lead", ""), agent("ui", "lead")]}) + "\n")
send = lambda i, frm, to, text: {
    "id": i, "started_at": f"2026-11-28T17:10:{i:02d}.000Z", "duration_ms": 400, "host": "smoke",
    "agent": frm, "cwd": d, "args": ["send", to, text], "exit_code": 0, "build": "smoke",
}
with open(history, "w") as fh:
    json.dump([send(1, "lead", "ui", "lead: start on the menus"),
               {"id": 2, "started_at": "2026-11-28T17:10:02.000Z", "host": "smoke",
                "args": ["list"], "exit_code": 0},
               send(3, "ui", "lead", "ui: menus done")], fh)
PY

# Isolate the window from the host's live gomuxai fleet and command log.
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
    export) exec tail -n +1 -f "$D/data/export.jsonl" ;;
    sessions) printf '[]\n' ;;
    history) cat "$HISTORY" ;;
    attach) printf 'STUB_ATTACHED %s\n' "\${2:-}"; exec sleep 600 ;;
    *) exit 0 ;;
esac
EOF
chmod +x "$D/bin/agent"
export PATH="$D/bin:${PATH}"

SHOT_DIR="$REPO_ROOT/target/glyph-scratch/wall-smoke-graph"
mkdir -p "$SHOT_DIR"
rm -f "$SHOT_DIR"/*.png "$SHOT_DIR"/wall.log

WALL_PID=""
cleanup() {
    "$WALLCTL" --ns "$NS" app.quit >/dev/null 2>&1 || true
    if [[ -n "$WALL_PID" ]]; then
        for _ in $(seq 1 20); do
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
record_pass() { PASS_COUNT=$((PASS_COUNT + 1)); printf 'PASS  %-34s %s\n' "$1" "$2"; }
record_fail() {
    FAIL_COUNT=$((FAIL_COUNT + 1))
    local shot="$SHOT_DIR/fail-${1//[^a-zA-Z0-9_-]/_}.png"
    ctl app.shot "$shot" >/dev/null 2>&1 || true
    printf 'FAIL  %-34s %s  [shot: %s]\n' "$1" "$2" "$shot"
}
# Wait until `ctl $1` prints a line matching the regex $2; print the last output.
wait_for() {
    local verb="$1" pat="$2" out=""
    for _ in $(seq 1 100); do
        out="$(ctl $verb 2>/dev/null)" || { sleep 0.05; continue; }
        if grep -Eq "$pat" <<<"$out"; then
            printf '%s\n' "$out"
            return 0
        fi
        sleep 0.05
    done
    printf '%s\n' "$out"
    return 1
}

(cd "$D" && "$BIN" --wall --wall-ns "$NS") >"$SHOT_DIR/wall.log" 2>&1 &
WALL_PID=$!
if ! wait_for app.where "^terminal t1 " >/dev/null; then
    echo "FAIL  startup: control socket or t1 never appeared (see $SHOT_DIR/wall.log)" >&2
    exit 1
fi

# The two agents in terminals of their own; the fleet must be read first.
wait_for wall.bus "lead@smoke" >/dev/null
ctl wall.attach lead >/dev/null
ctl wall.attach ui >/dev/null
ctl wall.fit >/dev/null

# ── 1. Spawn edge from the fleet's `parent` ──────────────────────────────────
W="$(wait_for app.where "^graph_edge spawn lead@smoke->ui@smoke ")"
if grep -q "^graph_edge spawn lead@smoke->ui@smoke terminals=" <<<"$W"; then
    record_pass "spawn edge drawn" "$(grep '^graph_edge spawn' <<<"$W" | cut -c1-90)"
else
    record_fail "spawn edge drawn" "no spawn graph_edge in app.where"
fi

# ── 2. Backlog messages from `agent history` ─────────────────────────────────
W="$(wait_for app.where "^graph_edge message ui@smoke->lead@smoke ")"
if grep -q '^graph_edge message lead@smoke->ui@smoke .*count=1 pulse=0.00 label="lead: start on the menus"' <<<"$W" \
    && grep -q '^graph_edge message ui@smoke->lead@smoke .*count=1 pulse=0.00' <<<"$W"; then
    record_pass "backlog messages, no pulse" "both directions, count=1 each"
else
    record_fail "backlog messages, no pulse" "$(grep '^graph_edge message' <<<"$W" | tr '\n' ' ')"
fi

# ── 3. A send written after start arrives live and pulses ────────────────────
python3 - "$HISTORY" <<'PY'
import json, sys
p = sys.argv[1]
h = json.load(open(p))
h.append({"id": 4, "started_at": "2026-11-28T17:12:00.000Z", "host": "smoke", "agent": "lead",
          "args": ["send", "--now", "ui", "lead: and the sidebar"], "exit_code": 0})
json.dump(h, open(p, "w"))
PY
W="$(wait_for app.where '^graph_edge message lead@smoke->ui@smoke .*count=2 ')"
PULSE="$(sed -n 's/^graph_edge message lead@smoke->ui@smoke .*pulse=\([0-9.]*\).*/\1/p' <<<"$W")"
if grep -q '^graph_edge message lead@smoke->ui@smoke .*count=2 .*label="lead: and the sidebar"' <<<"$W" \
    && python3 -c "import sys; sys.exit(0 if float('${PULSE:-0}') > 0 else 1)"; then
    ctl app.shot "$SHOT_DIR/graph-pulse.png" >/dev/null 2>&1 || true
    record_pass "live message pulses" "count=2 pulse=$PULSE"
else
    record_fail "live message pulses" "pulse=${PULSE:-none}: $(grep '^graph_edge message lead' <<<"$W")"
fi

# ── 4. The CLI: a link of one's own, a message, hide and show ────────────────
T_LEAD="$(ctl wall.graph | sed -n 's/^node lead@smoke agent on \([^ ]*\).*/\1/p')"
LINKED="$(ctl wall.graph.link ui "$T_LEAD" waits on 2>&1)"
W="$(wait_for app.where '^graph_edge link ')"
# `$T_LEAD` is lead's terminal, so the link is drawn between the two agents.
if grep -q '^graph_edge link ui@smoke->lead@smoke .*label="waits on"' <<<"$W"; then
    record_pass "wall.graph.link" "$LINKED"
else
    record_fail "wall.graph.link" "$LINKED / $(grep '^graph_edge' <<<"$W" | tr '\n' ' ')"
fi
ctl app.shot "$SHOT_DIR/graph-edges.png" >/dev/null 2>&1 || true

SENT="$(ctl wall.graph.message ui lead review please 2>&1)"
if [[ "$SENT" == "OK: ui@smoke -> lead@smoke: 2 messages" ]]; then
    record_pass "wall.graph.message" "$SENT"
else
    record_fail "wall.graph.message" "$SENT"
fi

ctl wall.graph hide >/dev/null
HIDDEN="$(ctl app.where | grep -c '^graph_edge ')"
ctl wall.graph show >/dev/null
SHOWN="$(wait_for app.where '^graph_edge ' | grep -c '^graph_edge ')"
if [[ "$HIDDEN" -eq 0 && "$SHOWN" -eq 4 ]]; then
    record_pass "wall.graph hide / show" "edges hidden=$HIDDEN shown=$SHOWN"
else
    record_fail "wall.graph hide / show" "edges hidden=$HIDDEN shown=$SHOWN (want 0 and 4)"
fi

LISTED="$(ctl wall.graph)"
# lead, ui, and the plain terminal t1 the wall starts with.
if grep -q "^OK: graph shown: 3 nodes, 4 edges" <<<"$LISTED" && grep -q "^node t1 terminal" <<<"$LISTED"; then
    record_pass "wall.graph lists it" "$(head -1 <<<"$LISTED")"
else
    record_fail "wall.graph lists it" "$(head -1 <<<"$LISTED")"
fi

echo ""
echo "=== GRAPH SMOKE SUMMARY: ${PASS_COUNT} passed, ${FAIL_COUNT} failed ==="
echo "PNGs saved under: $SHOT_DIR"
[[ "$FAIL_COUNT" -eq 0 ]]
