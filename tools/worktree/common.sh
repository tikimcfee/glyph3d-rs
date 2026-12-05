# tools/worktree/common.sh — paths shared by the seeded-worktree scripts (sourced, not run).
#
# Layout, all derived from the repository itself (no host paths):
#   MAIN    the main checkout (the parent of the common .git directory)
#   SEEDWT  <dirname MAIN>/<basename MAIN>-seed, a detached worktree whose target/ is kept warm
#   a worktree NAME lives at <dirname MAIN>/<basename MAIN>-NAME, NAME exactly 4 of [a-z0-9]
#   SEED_REV_FILE  <SEEDWT>/target/.seed-rev: the revision the seed's target/ was built from
MAIN=$(cd "$(git rev-parse --path-format=absolute --git-common-dir)/.." && pwd)
BASE=$(dirname "$MAIN")
REPO=$(basename "$MAIN")
SEEDWT="$BASE/$REPO-seed"
SEED_REV_FILE="$SEEDWT/target/.seed-rev"

# Copy-on-write clone of a directory tree, keeping mtimes: btrfs/XFS reflinks on Linux, clonefile on macOS.
clone_tree() {
  case "$(uname -s)" in
    Darwin) cp -cpR "$1" "$2" ;;
    *) cp -a --reflink=always "$1" "$2" ;;
  esac
}
