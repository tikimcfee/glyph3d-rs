# tools/lib/fresh-exec.sh — sourced by the wall smokes: warm up a freshly created executable.
#
# On macOS the kernel sometimes refuses the FIRST exec of a freshly created copy, link or
# stub when a SIGKILL lands during its policy assessment (kernel log: "ASP: Sleep
# interrupted ... signal 0x100", then "Security policy would not allow process"): the
# process dies of SIGKILL having printed nothing. It hit tools/wall-smoke.sh's stub `agent`
# on 2026-11-28, and gomuxai (rmuxai) met the same on its macOS work. The fix there, and
# here: right after creating one, exec it once with a no-op, and retry only that no-op,
# only when it died of SIGKILL having printed nothing, a bounded number of times. The
# assessment then lands on the warm-up and no real step is ever retried.
#
#   warm_up_exec <path> [no-op args...]   (default no-op: `__warm_up`, which every stub
#                                          answers by exiting, quietly)
#   fresh_exec_report                     one line for the end of a run
#
# Elsewhere than macOS it does nothing.

FRESH_EXEC_WARMED=0
FRESH_EXEC_RETRIES=0
FRESH_EXEC_MAX_TRIES=4

warm_up_exec() {
    local path="$1"
    shift
    [[ "$(uname -s)" == Darwin ]] || return 0
    [[ $# -gt 0 ]] || set -- __warm_up
    local tries=0 out status
    FRESH_EXEC_WARMED=$((FRESH_EXEC_WARMED + 1))
    while :; do
        tries=$((tries + 1))
        out="$("$path" "$@" 2>&1 </dev/null)"
        status=$?
        # 137 = 128 + SIGKILL: refused during the assessment, before it could print.
        if [[ "$status" -eq 137 && -z "$out" && "$tries" -lt "$FRESH_EXEC_MAX_TRIES" ]]; then
            FRESH_EXEC_RETRIES=$((FRESH_EXEC_RETRIES + 1))
            echo "[fresh-exec] $path: first exec killed during the policy assessment; warming up again" >&2
            continue
        fi
        return 0
    done
}

fresh_exec_report() {
    echo "fresh-exec warm-ups: ${FRESH_EXEC_WARMED} executable(s), ${FRESH_EXEC_RETRIES} retried after a SIGKILL"
}
