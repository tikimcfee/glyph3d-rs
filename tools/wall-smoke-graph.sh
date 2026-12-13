#!/usr/bin/env bash
# tools/wall-smoke-graph.sh — end-to-end smoke of the wall's relationship graph (`wall.graph`).
#
# Starts an isolated scratch g3d-termd + glyph3d-native --wall in namespace `graph` under
# /tmp/g3d-graph-$$, with a stub `agent` whose `export` serves a two-agent fleet (`lead`
# spawned `ui`) and the messages between them as rmuxai records them (e438f1c): two in
# the snapshot's `messages` (a backlog; one of them a held then delivered pair sharing
# one msg id) and one appended as `message` lines after the wall has started (live, held
# then delivered over the bus). It checks that the wall draws the spawn edge between the
# two agents' terminals, counts each message once (backlog stays off-canvas until
# `wall.config messageHistory true`, where it draws as faint lines), flies the live one
# (`message_flight`), and takes edges of its own from the CLI
# (`wall.graph.link`, `wall.graph.message`, `wall.graph hide|show`), and saves PNGs of
# the edges under target/glyph-scratch/wall-smoke-graph/. It kills only the PIDs it
# started.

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
NS="graph"

if [[ ! -x "$BIN" || ! -x "$WALLCTL" ]]; then
    echo "ERR: missing $BIN or $WALLCTL (build --release -p glyph3d-native -p wall-control first)" >&2
    exit 1
fi
if [[ ! -x "$FAKE_BUS" ]]; then
    (unset CARGO_TARGET_DIR; cargo build --quiet --release -p fleet-client --features test-support --bin fake-bus) >&2 || exit 1
fi

D="/tmp/g3d-graph-$$"
mkdir -m 700 -p "$D/bin" "$D/data"
export G3D_TERMD_DIR="$D"
# Covered or minimised, the window keeps its agents feed: anything on a person's desktop
# may cover it mid-run, and the checks read the feed (`window_note` says when it was).
export GLYPH_WALL_VISIBILITY="always"
VIEW="$D/data/view.json"
EVENTS="$D/data/events.jsonl"

python3 - "$D" <<'PY'
import json, sys
d = sys.argv[1]
agent = lambda name, parent: {
    "name": name, "parent": parent, "backend": "claude", "session": name,
    "cwd": d, "created_at": "2026-11-28T17:00:00Z", "live": True, "attached": True,
    "status": "idle",
}
msg = lambda i, n, frm, to, state, text: {
    "id": i, "msg": f"smoke:{n}", "origin": "smoke", "from": frm + "@smoke",
    "to": to + "@smoke", "at": f"2026-11-28T17:10:{i:02d}Z", "state": state, "via": "local",
    "preview": text,
}
with open(d + "/data/view.json", "w") as fh:
    json.dump({
        "at": "2026-11-28T17:10:03Z",
        "host": "smoke",
        "hosts": [{
            "host": "smoke",
            "reachable": True,
            "agents": [agent("lead", ""), agent("ui", "lead")],
            "messages": [
                msg(1, 1, "lead", "ui", "held", "lead: start on the menus"),
                msg(2, 1, "lead", "ui", "delivered", "lead: start on the menus"),
                msg(3, 2, "ui", "lead", "typed", "ui: menus done"),
            ],
        }],
    }, fh)
with open(d + "/data/events.jsonl", "w") as fh:
    fh.write('{"kind":"connected"}\n')
PY

# Isolate the window from the host's live rmuxai fleet: keep a stub `agent` on PATH
# for attach terminals (`agent_cli`) and serve its fake control.sock/stream.sock.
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

SHOT_DIR="$REPO_ROOT/target/glyph-scratch/wall-smoke-graph"
mkdir -p "$SHOT_DIR"
rm -f "$SHOT_DIR"/*.png "$SHOT_DIR"/wall.log "$SHOT_DIR"/fake-bus.log

WALL_PID=""
FAKE_BUS_PID=""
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
    --view "$VIEW" \
    --events "$EVENTS" >"$SHOT_DIR/fake-bus.log" 2>&1 &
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

# ── 2. Backlog messages from the snapshot (two steps of one count once) ──────
# Messages are events: backlog never flies and leaves no standing line until
# `wall.config messageHistory true`, which draws them as faint lines.
G="$(wait_for wall.graph 'edge message ui@smoke -> lead@smoke x1 ')"
W_OFF="$(ctl app.where)"
ctl wall.config messageHistory true >/dev/null
W_HIST="$(wait_for app.where '^graph_edge message ui@smoke->lead@smoke .* faint ')"
ctl wall.config messageHistory false >/dev/null
if grep -q 'edge message lead@smoke -> ui@smoke x1 .*"lead: start on the menus"' <<<"$G" \
    && grep -q 'edge message ui@smoke -> lead@smoke x1 .*"ui: menus done"' <<<"$G" \
    && ! grep -q '^message_flight ' <<<"$W_OFF" \
    && ! grep -q '^graph_edge message ' <<<"$W_OFF" \
    && grep -q '^graph_edge message lead@smoke->ui@smoke .*count=1 points=[0-9]* faint label="lead: start on the menus"' <<<"$W_HIST" \
    && grep -q '^graph_edge message ui@smoke->lead@smoke .*count=1 points=[0-9]* faint label="ui: menus done"' <<<"$W_HIST"; then
    record_pass "backlog messages, faint history" "both directions, count=1, no flight; faint on history"
else
    record_fail "backlog messages, faint history" "graph=$(grep '^edge message' <<<"$G" | tr '\n' ' ') off=$(grep -E '^(graph_edge message|message_flight)' <<<"$W_OFF" | tr '\n' ' ') hist=$(grep '^graph_edge message' <<<"$W_HIST" | tr '\n' ' ')"
fi

# ── 3. A message recorded after start arrives live, once, and flies ──────────
python3 - "$EVENTS" <<'PY'
import json, sys
with open(sys.argv[1], "a") as fh:
    for i, state in ((4, "held"), (5, "delivered")):
        fh.write(json.dumps({"kind": "message", "id": i, "msg": "smoke:3", "origin": "smoke",
                             "from": "lead@smoke", "to": "ui@smoke", "at": f"2026-11-28T17:12:0{i}Z",
                             "state": state, "via": "bus", "preview": "lead: and the sidebar"}) + "\n")
PY
W="$(wait_for app.where '^message_flight lead@smoke->ui@smoke .*preview="lead: and the sidebar"')"
ALPHA="$(sed -n 's/^message_flight lead@smoke->ui@smoke .*alpha=\([0-9.]*\).*/\1/p' <<<"$W" | head -1)"
G="$(wait_for wall.graph 'edge message lead@smoke -> ui@smoke x2 ')"
if grep -q '^message_flight lead@smoke->ui@smoke .*preview="lead: and the sidebar"' <<<"$W" \
    && ! grep -q '^graph_edge message ' <<<"$W" \
    && grep -q 'edge message lead@smoke -> ui@smoke x2 .*"lead: and the sidebar"' <<<"$G" \
    && python3 -c "import sys; sys.exit(0 if float('${ALPHA:-0}') > 0 else 1)"; then
    ctl app.shot "$SHOT_DIR/graph-flight.png" >/dev/null 2>&1 || true
    record_pass "live message flies" "count=2 alpha=$ALPHA"
else
    record_fail "live message flies" "alpha=${ALPHA:-none}: where=$(grep -E '^(message_flight|graph_edge message)' <<<"$W" | tr '\n' ' ') graph=$(grep '^edge message lead' <<<"$G" | tr '\n' ' ')"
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

# Default (messageHistory=false): spawn + link = 2 drawn edges; with messageHistory=true: 4.
ctl wall.graph hide >/dev/null
HIDDEN="$(ctl app.where | grep -c '^graph_edge ')"
ctl wall.graph show >/dev/null
SHOWN="$(wait_for app.where '^graph_edge ' | grep -c '^graph_edge ')"
ctl wall.config messageHistory true >/dev/null
SHOWN_HIST="$(wait_for app.where '^graph_edge message ' | grep -c '^graph_edge ')"
ctl wall.graph hide >/dev/null
HIDDEN_HIST="$(ctl app.where | grep -c '^graph_edge ')"
ctl wall.graph show >/dev/null
ctl wall.config messageHistory false >/dev/null
if [[ "$HIDDEN" -eq 0 && "$SHOWN" -eq 2 && "$HIDDEN_HIST" -eq 0 && "$SHOWN_HIST" -eq 4 ]]; then
    record_pass "wall.graph hide / show" "edges hidden=$HIDDEN/$HIDDEN_HIST shown=$SHOWN (history=$SHOWN_HIST)"
else
    record_fail "wall.graph hide / show" "edges hidden=$HIDDEN/$HIDDEN_HIST shown=$SHOWN history=$SHOWN_HIST (want 0/0, 2, 4)"
fi

LISTED="$(ctl wall.graph)"
# lead, ui, and the plain terminal t1 the wall starts with.
if grep -q "^OK: graph shown: 3 nodes, 4 edges" <<<"$LISTED" && grep -q "^node t1 terminal" <<<"$LISTED"; then
    record_pass "wall.graph lists it" "$(head -1 <<<"$LISTED")"
else
    record_fail "wall.graph lists it" "$(head -1 <<<"$LISTED")"
fi

echo ""
fresh_exec_report
window_note "$WALLCTL" "$NS"
echo "=== GRAPH SMOKE SUMMARY: ${PASS_COUNT} passed, ${FAIL_COUNT} failed ==="
echo "PNGs saved under: $SHOT_DIR"
[[ "$FAIL_COUNT" -eq 0 ]]
