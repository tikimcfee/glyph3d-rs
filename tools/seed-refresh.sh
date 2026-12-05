#!/usr/bin/env bash
# tools/seed-refresh.sh — bring the seed checkout (<repo>-seed, beside the main checkout) to origin/main and
# build what a builder's first run needs into its own target/: what the landing check builds (clippy, the
# test binaries, the doctests) and `cargo glyph build` (release products, glyph's stamps). Creates the seed
# the first time. tools/wt-start.sh runs it whenever the seed's recorded revision isn't origin/main, so it
# rarely needs running by hand. The target is the checkout's own target/: `cargo glyph` reads
# <checkout>/target and refuses another CARGO_TARGET_DIR, so neither the seed nor a worktree sets it.
set -euo pipefail
unset CARGO_TARGET_DIR
# Find tools/ from the checkout this runs in (a runner may execute a copy of the script elsewhere,
# e.g. `agent run`), falling back to the script's own directory.
TOOLS="$(git rev-parse --show-toplevel 2>/dev/null)/tools"
[ -f "$TOOLS/worktree/common.sh" ] || TOOLS=$(cd "$(dirname "$0")" && pwd)
source "$TOOLS/worktree/common.sh"
git -C "$MAIN" fetch -q origin
if [ ! -d "$SEEDWT" ]; then
  git -C "$MAIN" worktree add -q --detach "$SEEDWT" origin/main
fi
cd "$SEEDWT"
[ -z "$(git status --porcelain)" ] || { echo "seed-refresh: $SEEDWT has local changes; refusing"; exit 2; }
git checkout -q --detach origin/main
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace --no-run
cargo test --workspace --doc
cargo glyph build
# No executable cargo or glyph would run may bake another checkout's path (env!("CARGO_MANIFEST_DIR") and
# friends): a seed moved or copied from elsewhere does. Fail loudly rather than seed it.
bad=0
for b in $(cargo test --workspace --no-run --message-format=json 2>/dev/null | grep -o '"executable":"[^"]*"' | cut -d'"' -f4) \
         target/release/glyph target/release/glyph3d-native; do
  [ -e "$b" ] || continue
  if LC_ALL=C grep -aoE "$BASE/$REPO[A-Za-z0-9_-]*/" "$b" | grep -qvx "$SEEDWT/"; then echo "seed-refresh: another checkout's path in $b"; bad=1; fi
done
[ "$bad" -eq 0 ] || { echo "seed-refresh: touch the sources that use env!(\"CARGO_MANIFEST_DIR\") and rerun"; exit 3; }
git rev-parse HEAD > "$SEED_REV_FILE"
echo "seed-refresh: $SEEDWT at $(git log --oneline -1)"
