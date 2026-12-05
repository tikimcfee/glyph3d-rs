#!/usr/bin/env bash
# Regenerates expected_all_hosts.json and expected_filtered_workstation.json by
# running the retired `de85497e` `agent_feed::FleetState::apply_line` fold over
# export_all_hosts.jsonl and export_filtered_workstation.jsonl in a temporary
# detached worktree.
set -euo pipefail

DIR="$(cd "$(dirname "$0")" && pwd)"
REPO="$(git -C "$DIR" rev-parse --show-toplevel)"
WT="$(mktemp -d /tmp/g3d-old-fold.XXXXXX)"
cleanup() {
    git -C "$REPO" worktree remove --force "$WT" >/dev/null 2>&1 || rm -rf "$WT"
}
trap cleanup EXIT

git -C "$REPO" worktree add --detach "$WT" de85497e >/dev/null

cat > "$WT/crates/agent-feed/examples/gen_parity_oracle.rs" <<'RS'
use std::env;
use std::fs;

use agent_feed::fleet::FleetState;
use serde_json::json;

fn main() {
    let args: Vec<String> = env::args().collect();
    if args.len() != 3 {
        eprintln!("usage: gen_parity_oracle <input.jsonl> <output.json>");
        std::process::exit(2);
    }
    let raw = fs::read_to_string(&args[1]).expect("read input jsonl");
    let mut state = FleetState::new();
    for line in raw.lines() {
        if !line.trim().is_empty() {
            let _ = state.apply_line(line).expect("apply_line");
        }
    }
    let messages: Vec<serde_json::Value> = state
        .take_messages()
        .into_iter()
        .map(|(m, live)| {
            json!({
                "msg": m.msg,
                "origin": m.origin,
                "from": m.from,
                "to": m.to,
                "at": m.at,
                "state": m.state,
                "via": m.via,
                "preview": m.preview,
                "live": live,
            })
        })
        .collect();
    let doc = json!({
        "generated_by": "de85497e crates/agent-feed::FleetState::apply_line",
        "snapshot": state.snapshot(),
        "messages": messages,
    });
    let pretty = serde_json::to_string_pretty(&doc).expect("serialize oracle");
    fs::write(&args[2], format!("{pretty}\n")).expect("write output json");
}
RS

cargo run --manifest-path "$WT/Cargo.toml" -p agent-feed --example gen_parity_oracle -- \
    "$DIR/export_all_hosts.jsonl" "$DIR/expected_all_hosts.json"
cargo run --manifest-path "$WT/Cargo.toml" -p agent-feed --example gen_parity_oracle -- \
    "$DIR/export_filtered_workstation.jsonl" "$DIR/expected_filtered_workstation.json"
echo "Regenerated parity oracle fixtures in $DIR"
