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

## How the oracle was generated
```sh
git worktree add --detach /tmp/g3d-old-fold de85497e
# Run a small example binary calling agent_feed::FleetState::apply_line over
# export_all_hosts.jsonl and export_filtered_workstation.jsonl, serializing
# `state.snapshot()` and `state.take_messages()` as JSON.
git worktree remove --force /tmp/g3d-old-fold
```
