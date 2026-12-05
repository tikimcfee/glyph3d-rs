#!/usr/bin/env bash
# tools/wt-clean.sh NAME — remove the worktree <repo>-NAME and its target/ (the branch wt/NAME stays).
set -euo pipefail
name=${1:?usage: tools/wt-clean.sh NAME}
[[ $name =~ ^[a-z0-9]{4}$ ]] && [ "$name" != seed ] || { echo "wt-clean: bad NAME '$name'"; exit 2; }
source "$(cd "$(dirname "$0")" && pwd)/worktree/common.sh"
wt="$BASE/$REPO-$name"
rm -rf "$wt/target"
git -C "$MAIN" worktree remove "$wt"
echo "wt-clean: removed $wt"
