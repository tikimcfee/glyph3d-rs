#!/usr/bin/env bash
# tools/wt-start.sh NAME [BASE] — a worktree <repo>-NAME beside the main checkout, on a new branch
# wt/NAME off BASE (default origin/main), with a warm target/ cloned copy-on-write from the seed's.
# The seed is refreshed first whenever its recorded revision isn't origin/main.
#
# NAME is exactly 4 of [a-z0-9], the length of "seed": cargo's fingerprints hold absolute paths to files
# outside a package (the workspace Cargo.toml, config/defaults.toml, test corpora), so the clone's seed
# paths are rewritten to this worktree's, which only an equal-length path keeps valid. Then:
#   - files whose content equals the seed's revision take the seed checkout's mtime (cargo finds them fresh);
#   - files that differ are touched last (they rebuild);
#   - sources that bake a build path at compile time (env!("CARGO_MANIFEST_DIR"), CARGO_TARGET_TMPDIR,
#     CARGO_BIN_EXE_*) are touched, so their units rebuild instead of keeping the seed's paths
#     (glyph's own root() is one: a fresh `cargo glyph` would otherwise build and test the seed).
# Leave CARGO_TARGET_DIR unset in the worktree.
set -euo pipefail
name=${1:?usage: tools/wt-start.sh NAME [BASE]}; base=${2:-origin/main}
[[ $name =~ ^[a-z0-9]{4}$ ]] && [ "$name" != seed ] || { echo "wt-start: NAME must be exactly 4 of [a-z0-9], not 'seed'"; exit 2; }
# Find tools/ from the checkout this runs in (a runner may execute a copy of the script elsewhere,
# e.g. `agent run`), falling back to the script's own directory.
TOOLS="$(git rev-parse --show-toplevel 2>/dev/null)/tools"
[ -f "$TOOLS/worktree/common.sh" ] || TOOLS=$(cd "$(dirname "$0")" && pwd)
source "$TOOLS/worktree/common.sh"
wt="$BASE/$REPO-$name"; tgt="$wt/target"
[ ! -e "$wt" ] || { echo "wt-start: $wt exists"; exit 2; }
git -C "$MAIN" fetch -q origin
if [ ! -f "$SEED_REV_FILE" ] || [ "$(cat "$SEED_REV_FILE")" != "$(git -C "$MAIN" rev-parse origin/main)" ]; then
  echo "wt-start: the seed lags origin/main; refreshing it first"
  "$TOOLS/seed-refresh.sh"
fi
seedrev=$(cat "$SEED_REV_FILE")
git -C "$MAIN" worktree add -q -b "wt/$name" "$wt" "$base"
clone_tree "$SEEDWT/target" "$tgt"
from="$SEEDWT/" to="$wt/"
# Rewrite in place, keeping each file's mtime: cargo compares sources against these files' times.
{ find "$tgt"/*/.fingerprint -type f -print0; find "$tgt"/*/build -type f -name output -print0; find "$tgt"/*/deps -maxdepth 1 -name '*.d' -print0; } 2>/dev/null \
  | { LC_ALL=C xargs -0 grep -lF -- "$from" || true; } \
  | while IFS= read -r f; do touch -r "$f" "$f.mtime"; LC_ALL=C perl -pi -e "s#\Q$from\E#$to#g" "$f"; touch -r "$f.mtime" "$f"; rm "$f.mtime"; done
cd "$wt"
if git -C "$SEEDWT" diff --quiet "$seedrev"; then
  git diff --name-only "$seedrev" HEAD | sort > "$tgt/.changed-since-seed"
  git ls-files | sort | comm -23 - "$tgt/.changed-since-seed" | while IFS= read -r f; do
    if [ -e "$SEEDWT/$f" ]; then touch -h -r "$SEEDWT/$f" "$f"; fi
  done
  while IFS= read -r f; do if [ -e "$f" ]; then touch -h "$f"; fi; done < "$tgt/.changed-since-seed"
else
  echo "wt-start: the seed checkout differs from $seedrev; left mtimes as checked out (everything rebuilds once)"
fi
git grep -lE 'CARGO_MANIFEST_DIR|CARGO_TARGET_TMPDIR|CARGO_BIN_EXE' -- '*.rs' ':!experiments' | xargs -r touch
AGENT_BIN=$(command -v agent 2>/dev/null || true)
[ -x "$AGENT_BIN" ] || AGENT_BIN="$HOME/.local/bin/agent"
if [ -x "$AGENT_BIN" ]; then
  practice_help=$("$AGENT_BIN" practice apply --help 2>&1 || true)
  if [[ "$practice_help" == *"--global"* ]]; then
    if ! practice_out=$("$AGENT_BIN" practice apply --repo "$wt" --apply 2>&1); then
      printf 'wt-start: warning: practice apply --repo failed: %s\n' "${practice_out%%$'\n'*}" >&2
    fi
  else
    echo "wt-start: warning: installed agent lacks repo-only practice apply; skipping repo overlay" >&2
  fi
fi
echo "wt-start: $wt on wt/$name off $(git log --oneline -1 HEAD); target/ cloned from the seed at ${seedrev:0:8}"
