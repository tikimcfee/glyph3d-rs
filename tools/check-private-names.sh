#!/usr/bin/env bash
# tools/check-private-names.sh — guard tracked text files against private host names,
# accounts, and non-generic home paths without committing any real names in the repo.
#
# Usage:
#   tools/check-private-names.sh [--root <dir>] [--patterns <file>]
#
# Pattern source (first found):
#   1. --patterns <file>               (must exist; missing is an error)
#   2. $PUSH_SCAN_PATTERNS             (must exist when set; missing is an error)
#   3. ~/.config/push-scan/patterns.txt (optional default; skips with a notice if absent)
#
# Never prints matched private text — only `file:line (kind)`.
# Exit 0 if clean or skipped, 1 on any hit, 2 on usage/setup/grep error.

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
        echo "check-private-names: error: PUSH_SCAN_PATTERNS file not found: $patterns_path" >&2
        exit 2
    fi
else
    patterns_path="${HOME}/.config/push-scan/patterns.txt"
    if [[ ! -f "$patterns_path" ]]; then
        echo "check-private-names: skipped (no patterns file at $patterns_path; set PUSH_SCAN_PATTERNS to enable)"
        exit 0
    fi
fi

tmp_base="${TMPDIR:-/tmp}"
tmp_base="${tmp_base%/}"
tmp_dir="$(mktemp -d "${tmp_base}/check-private-names.XXXXXX")"
cleanup() {
    rm -rf -- "$tmp_dir"
}
trap cleanup EXIT

priv_file="${tmp_dir}/private.pat"
hits_file="${tmp_dir}/hits.txt"
: > "$hits_file"

tr -d '\r' < "$patterns_path" | sed -e 's/[[:space:]]*$//' -e '/^[[:space:]]*$/d' -e '/^[[:space:]]*#/d' > "$priv_file"
if [[ ! -s "$priv_file" ]]; then
    echo "check-private-names: error: no active patterns in $patterns_path" >&2
    exit 2
fi

files=()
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
    files+=("$rel")
done < <(git -C "$root" ls-files -z)

scanned="${#files[@]}"
if [[ "$scanned" -eq 0 ]]; then
    echo "check-private-names: error: scanned 0 tracked files under $root" >&2
    exit 2
fi

run_batch_scan() {
    local mode="$1"
    shift
    local -a grep_args=("$@")
    local matched_file="${tmp_dir}/matched.${mode}.txt"
    local err_file="${tmp_dir}/grep.${mode}.err"
    : > "$matched_file"

    local idx=0
    local batch_size=100
    while [[ $idx -lt $scanned ]]; do
        local -a batch=("${files[@]:$idx:$batch_size}")
        local out_chunk="${tmp_dir}/chunk.out"
        local rc=0
        (cd "$root" && grep -I -l -i -E "${grep_args[@]}" -- "${batch[@]}") > "$out_chunk" 2> "$err_file" || rc=$?
        if [[ $rc -gt 1 ]]; then
            echo "check-private-names: error: grep failed (exit $rc):" >&2
            cat "$err_file" >&2
            exit 2
        fi
        if [[ $rc -eq 0 && -s "$out_chunk" ]]; then
            cat "$out_chunk" >> "$matched_file"
        fi
        idx=$((idx + batch_size))
    done

    [[ -s "$matched_file" ]] || return 0

    while IFS= read -r rel; do
        [[ -n "$rel" ]] || continue
        local detail_out="${tmp_dir}/detail.out"
        local rc=0
        if [[ "$mode" == "home" ]]; then
            (cd "$root" && grep -I -i -E -n -o "${grep_args[@]}" -- "$rel") > "$detail_out" 2> "$err_file" || rc=$?
            if [[ $rc -gt 1 ]]; then
                echo "check-private-names: error: grep failed on $rel (exit $rc):" >&2
                cat "$err_file" >&2
                exit 2
            fi
            if [[ $rc -eq 0 && -s "$detail_out" ]]; then
                LC_ALL=C awk -F: -v f="$rel" '
                    {
                        m = $0
                        sub(/^[0-9]+:/, "", m)
                        if (tolower(m) == "/home/user") next
                        print f ":" $1 " (non-generic home path)"
                    }
                ' "$detail_out" >> "$hits_file"
            fi
        else
            (cd "$root" && grep -I -i -E -n "${grep_args[@]}" -- "$rel") > "$detail_out" 2> "$err_file" || rc=$?
            if [[ $rc -gt 1 ]]; then
                echo "check-private-names: error: grep failed on $rel (exit $rc):" >&2
                cat "$err_file" >&2
                exit 2
            fi
            if [[ $rc -eq 0 && -s "$detail_out" ]]; then
                LC_ALL=C awk -F: -v f="$rel" '{ print f ":" $1 " (private pattern)" }' "$detail_out" >> "$hits_file"
            fi
        fi
    done < "$matched_file"
}

# Built-in non-generic home path guard (allows `/home/user`).
run_batch_scan home -e '/(home|u[s]ers)/[A-Za-z0-9._-]+'
# Private patterns from the local untracked patterns file.
run_batch_scan priv -f "$priv_file"

if [[ ! -s "$hits_file" ]]; then
    echo "check-private-names: clean ($scanned tracked files scanned)"
    exit 0
fi

LC_ALL=C sort -u "$hits_file" >&2
echo "check-private-names: FAIL ($(LC_ALL=C sort -u "$hits_file" | wc -l | tr -d ' ') hit(s) in $scanned tracked files)" >&2
exit 1
