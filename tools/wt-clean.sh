#!/usr/bin/env bash
# tools/wt-clean.sh NAME — remove the worktree <repo>-NAME and its target/ (the branch wt/NAME stays).
set -euo pipefail
name=${1:?usage: tools/wt-clean.sh NAME}
[[ $name =~ ^[a-z0-9]{4}$ ]] && [ "$name" != seed ] || { echo "wt-clean: bad NAME '$name'"; exit 2; }
# Find tools/ from the checkout this runs in (a runner may execute a copy of the script elsewhere,
# e.g. `agent run`), falling back to the script's own directory.
TOOLS="$(git rev-parse --show-toplevel 2>/dev/null)/tools"
[ -f "$TOOLS/worktree/common.sh" ] || TOOLS=$(cd "$(dirname "$0")" && pwd)
source "$TOOLS/worktree/common.sh"
wt="$BASE/$REPO-$name"
rm -rf "$wt/target"
git -C "$MAIN" worktree remove "$wt"
echo "wt-clean: removed $wt"
