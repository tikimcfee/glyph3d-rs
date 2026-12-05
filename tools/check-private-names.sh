#!/usr/bin/env bash
# tools/check-private-names.sh — guard tracked text files against private host names,
# accounts, and non-generic home paths without committing any real names in the repo.
#
# Usage:
#   tools/check-private-names.sh [--root <dir>] [--patterns <file>]
#
# Pattern source (first found):
#   1. --patterns <file>
#   2. $PUSH_SCAN_PATTERNS
#   3. ~/.config/push-scan/patterns.txt
#
# If no patterns file exists (and --patterns was not passed), prints a notice and exits 0.
# Exit 0 if clean or skipped, 1 on any hit, 2 on usage/setup error.

set -euo pipefail

root=""
patterns_arg=""
while [[ $# -gt 0 ]]; do
    case "$1" in
        --root)
            [[ $# -ge 2 ]] || { echo "check-private-names: --root requires a path" >&2; exit 2; }
            root="$2"
            shift 2
            ;;
        --patterns)
            [[ $# -ge 2 ]] || { echo "check-private-names: --patterns requires a path" >&2; exit 2; }
            patterns_arg="$2"
            shift 2
            ;;
        -h|--help)
            sed -n '2,15p' "$0"
            exit 0
            ;;
        *)
            echo "check-private-names: unknown argument: $1" >&2
            exit 2
            ;;
    esac
done

if [[ -z "$root" ]]; then
    root="$(cd "$(dirname "$0")/.." && pwd)"
fi

if [[ -n "$patterns_arg" ]]; then
    patterns_path="$patterns_arg"
    if [[ ! -f "$patterns_path" ]]; then
        echo "check-private-names: error: patterns file not found: $patterns_path" >&2
        exit 2
    fi
elif [[ -n "${PUSH_SCAN_PATTERNS:-}" ]]; then
    patterns_path="$PUSH_SCAN_PATTERNS"
    if [[ ! -f "$patterns_path" ]]; then
        echo "check-private-names: skipped (PUSH_SCAN_PATTERNS not found: $patterns_path)"
        exit 0
    fi
else
    patterns_path="${HOME}/.config/push-scan/patterns.txt"
    if [[ ! -f "$patterns_path" ]]; then
        echo "check-private-names: skipped (no patterns file at $patterns_path; set PUSH_SCAN_PATTERNS to enable)"
        exit 0
    fi
fi

tmp_dir="$(mktemp -d /tmp/check-private-names.XXXXXX)"
cleanup() {
    rm -rf -- "$tmp_dir"
}
trap cleanup EXIT

priv_file="${tmp_dir}/private.pat"
hits_file="${tmp_dir}/hits.txt"
files_file="${tmp_dir}/files.z"
: > "$hits_file"
: > "$files_file"

tr -d '\r' < "$patterns_path" | sed -e 's/[[:space:]]*$//' -e '/^[[:space:]]*$/d' -e '/^[[:space:]]*#/d' > "$priv_file"
if [[ ! -s "$priv_file" ]]; then
    echo "check-private-names: skipped (no active patterns in $patterns_path)"
    exit 0
fi

scanned=0
while IFS= read -r -d '' rel; do
    case "$rel" in
        # Historical records and reports: not rewritten.
        out/*|research/*) continue ;;
        # Part 2 of the scrub covers crates/wall-ui after parallel UI work lands.
        crates/wall-ui/*) continue ;;
        # Package manifest author metadata (mirrors git commit author headers).
        pixi.toml) continue ;;
    esac
    [[ -f "$root/$rel" ]] || continue
    printf '%s\0' "$rel" >> "$files_file"
    scanned=$((scanned + 1))
done < <(git -C "$root" ls-files -z)

if [[ "$scanned" -eq 0 ]]; then
    echo "check-private-names: error: scanned 0 tracked files under $root" >&2
    exit 2
fi

run_scan() {
    local mode="$1"
    shift
    local out_file="${tmp_dir}/grep.out"
    local rc=0
    (cd "$root" && xargs -0 grep -I -H -i -E -n -o "$@" < "$files_file") > "$out_file" || rc=$?
    # xargs returns 123 when any grep invocation exits 1 (no matches in that chunk).
    if [[ $rc -ne 0 && $rc -ne 1 && $rc -ne 123 ]]; then
        echo "check-private-names: error: grep/xargs failed (exit $rc)" >&2
        exit 2
    fi
    if [[ -s "$out_file" ]]; then
        if [[ "$mode" == "home" ]]; then
            LC_ALL=C awk -F: '
                {
                    m = $0
                    sub(/^[^:]*:[^:]*:/, "", m)
                    if (tolower(m) == "/home/user") next
                    print $0
                }
            ' "$out_file" >> "$hits_file"
        else
            cat "$out_file" >> "$hits_file"
        fi
    fi
}

# Built-in non-generic home path guard (allows `/home/user`).
run_scan home -e '/(home|u[s]ers)/[A-Za-z0-9._-]+'
# Private patterns from the local untracked patterns file.
run_scan priv -f "$priv_file"

if [[ ! -s "$hits_file" ]]; then
    echo "check-private-names: clean ($scanned tracked files scanned)"
    exit 0
fi

LC_ALL=C sort -u "$hits_file" >&2
echo "check-private-names: FAIL ($(wc -l < "$hits_file" | tr -d ' ') hit(s) in $scanned tracked files)" >&2
exit 1
