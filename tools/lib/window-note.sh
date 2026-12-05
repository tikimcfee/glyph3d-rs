# shellcheck shell=bash
# window_note WALLCTL NS: prints the wall's `window` line from `app.where` (whether the window is
# visible now, how many times the OS covered it since it opened, and whether the agents feed
# follows it), then a NOTE when it was covered, so a run whose window something on the desktop
# covered reads apart from a real failure. The smokes set GLYPH_WALL_VISIBILITY=always, so a
# covered window no longer stops their agents feed; the note says when that was put to use.
window_note() {
    local wallctl="$1" ns="$2" line covered
    line="$("$wallctl" --ns "$ns" app.where 2>/dev/null | grep -m1 '^window ')"
    if [[ -z "$line" ]]; then
        echo "window: unknown (app.where gave no window line)"
        return 0
    fi
    echo "$line"
    covered="$(sed -n 's/.* covered=\([0-9]*\).*/\1/p' <<<"$line")"
    if [[ "${covered:-0}" -gt 0 ]]; then
        echo "NOTE  the window was covered ${covered} time(s) during this run; a failure that needs it visible may be that, not the wall"
    fi
}
