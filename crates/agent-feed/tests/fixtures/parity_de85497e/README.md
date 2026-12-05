# Replay Parity Oracle (`de85497e`)

These fixtures capture the output of the retired `agent export --json --follow`
fold (`crates/agent-feed/src/fleet.rs::FleetState` at commit `de85497e`) so the
new `agent-manager-core` feed (`Model` + `Follower` + `view_to_fleet_snapshot`)
can be diffed directly against the real old fold rather than a hand-written
expectation.

## Contents
- `export_all_hosts.jsonl`: recorded multi-host stream (`laptop-2`,
  `workstation`, `ignored-host`) with:
  - live agents + spawn parent edges (`lead` -> `worker`, `lead` -> `remote-ui`)
  - agents cleaned up **before start** (`old-departed@laptop-2`,
    `remote-old@workstation`, `live: false`)
  - an ended-but-recorded local agent (`rebooted@laptop-2`, `live: true`,
    `attached: false` -> `ended (gone)`)
  - a live `PreToolUse` update followed by a `PermissionRequest` (`waiting`)
    with `tool_input` (redacted on `agent events`, restored by the fresh
    `Slice::Agents` host read)
  - a mid-stream `removed` event (`ephemeral@laptop-2`, `end_reason: "cleanup"`)
  - backlog + live messages with duplicate `msg` IDs across `held`/`delivered`
- `export_filtered_workstation.jsonl`: the same stream with `--hosts workstation`
  (excluding `ignored-host`).
- `expected_all_hosts.json` / `expected_filtered_workstation.json`: exact
  `FleetSnapshot` and `(FleetMessage, live)` outputs produced by running
  `de85497e`'s `agent_feed::FleetState::apply_line` over each JSONL file.

## How the oracle is generated
Run the committed generator script from anywhere inside the repo:
```sh
crates/agent-feed/tests/fixtures/parity_de85497e/generate.sh
```
It creates a temporary detached worktree at `de85497e`, runs `agent_feed::FleetState::apply_line`
over `export_all_hosts.jsonl` and `export_filtered_workstation.jsonl`, writes `expected_all_hosts.json`
and `expected_filtered_workstation.json`, and removes the temporary worktree.

`crates/wall-agents/src/tests/projection.rs` (`replay_parity_against_de85497e_export_fold_oracle`) derives the
new `manage view --departed` + `agent events` inputs directly from `export_all_hosts.jsonl` and diffs
both the projected `AgentsSnapshot` and the drained structured message list against the oracle.
