# tools/lib/relax.sh — sourced by the wall scripts that run under relax: find the relax binary.
#
# relax runs from its build directory, never from PATH, where a stale build could answer
# (2026-12-04). The order:
#   1. GLYPH_RELAX, a path (a bare name is refused, so PATH never answers);
#   2. makepad/target/release/relax in the makepad checkout beside this repository's MAIN
#      checkout: the parent of git's common dir, so a worktree under .claude/worktrees/
#      finds the same sibling.
# The result is absolute, so it means the same file after the caller cds. Anything else
# is an error that names the path it tried and how to build relax.
#
#   RELAX="$(find_relax "$REPO_ROOT")" || exit 1

find_relax() {
    local repo_root="$1" relax common
    if [[ -n "${GLYPH_RELAX:-}" ]]; then
        if [[ "$GLYPH_RELAX" != */* ]]; then
            echo "relax: GLYPH_RELAX=$GLYPH_RELAX is a bare name; give a path (relax never runs from PATH)" >&2
            return 1
        fi
        relax="$GLYPH_RELAX"
    else
        if ! common="$(git -C "$repo_root" rev-parse --path-format=absolute --git-common-dir 2>/dev/null)"; then
            echo "relax: $repo_root is not a git checkout, so the makepad checkout beside it can't be found; set GLYPH_RELAX=<path to relax>" >&2
            return 1
        fi
        relax="$(dirname "$(dirname "$common")")/makepad/target/release/relax"
    fi
    if [[ "$relax" != /* ]]; then
        relax="$PWD/$relax"
    fi
    if [[ ! -f "$relax" || ! -x "$relax" ]]; then
        echo "relax: no relax at $relax" >&2
        echo "  build it in the makepad checkout beside this repository's main checkout" >&2
        echo "  (cargo build --release -p relax-runner --bin relax), or set GLYPH_RELAX=<path>" >&2
        return 1
    fi
    printf '%s\n' "$relax"
}
