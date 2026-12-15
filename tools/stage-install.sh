#!/usr/bin/env bash
# Atomically install Glyph3D Stage (`glyph3d-native`, `stagectl`, `g3d-stage`, and runtime assets).
#
# Usage:
#   tools/stage-install.sh [--no-build] [--uninstall]
#
# What it installs (default prefix: ~/.local):
#   $G3D_PREFIX/bin/glyph3d-native   Stage & renderer binary
#   $G3D_PREFIX/bin/stagectl         Zero-GUI control CLI for a running Stage
#   $G3D_PREFIX/bin/g3d-stage        Convenience wrapper (--installed, --fg, or detached launch)
#   $G3D_PREFIX/share/glyph3d/       Runtime atlas bins, bundled fonts, and BUILD stamp
#   Linux: $G3D_PREFIX/share/applications/glyph3d-stage.desktop
#
# Every file is written beside its destination and atomically renamed into place so any
# currently running Stage instance keeps using the binary it started with untouched.

set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
DO_BUILD=1
UNINSTALL=0

while [[ $# -gt 0 ]]; do
    case "$1" in
        --no-build) DO_BUILD=0; shift ;;
        --uninstall) UNINSTALL=1; shift ;;
        -h|--help)
            sed -n '2,15p' "${BASH_SOURCE[0]}" | sed 's/^# \{0,1\}//'
            exit 0
            ;;
        *)
            echo "error: unknown argument '$1' (see --help)" >&2
            exit 1
            ;;
    esac
done

OS="$(uname -s)"
case "$OS" in
    Darwin|Linux)
        PREFIX="${G3D_PREFIX:-$HOME/.local}"
        BIN_DIR="${G3D_BIN_DIR:-$PREFIX/bin}"
        SHARE_DIR="$PREFIX/share/glyph3d"
        DESKTOP_FILE="$PREFIX/share/applications/glyph3d-stage.desktop"
        ;;
    *)
        echo "error: tools/stage-install.sh supports macOS and Linux, not $OS" >&2
        exit 1
        ;;
esac

if [[ "$UNINSTALL" -eq 1 ]]; then
    rm -f "$BIN_DIR/g3d-stage" "$BIN_DIR/stagectl" "$BIN_DIR/glyph3d-native"
    rm -rf "$SHARE_DIR"
    if [[ "$OS" == Linux ]]; then
        rm -f "$DESKTOP_FILE"
    fi
    echo "==> Uninstalled Stage binaries and $SHARE_DIR. Saved state and running daemons left untouched."
    exit 0
fi

STAMP="$(git -C "$REPO_ROOT" describe --always --dirty 2>/dev/null || echo unknown)"
STAMP="$STAMP $(git -C "$REPO_ROOT" rev-parse --abbrev-ref HEAD 2>/dev/null || echo '?') $(date '+%Y-%m-%d %H:%M')"
BUILD_TEXT="$(printf '%s\ntree %s' "$STAMP" "$REPO_ROOT")"

# Write beside destination and rename over so running binaries are never modified in place.
install_over() {
    local mode="$1" src="$2" dst="$3"
    mkdir -p "$(dirname "$dst")"
    install -m "$mode" "$src" "$dst.new"
    mv -f "$dst.new" "$dst"
}

write_over() {
    local mode="$1" dst="$2"
    mkdir -p "$(dirname "$dst")"
    cat > "$dst.new"
    chmod "$mode" "$dst.new"
    mv -f "$dst.new" "$dst"
}

if [[ "$DO_BUILD" -eq 1 ]]; then
    echo "==> Building release binaries (glyph3d-native, stagectl)..."
    (cd "$REPO_ROOT" && unset CARGO_TARGET_DIR && cargo build --release -p glyph3d-native --bin glyph3d-native -p glyph-port --bin stagectl)
fi

for req in glyph3d-native stagectl; do
    if [[ ! -x "$REPO_ROOT/target/release/$req" ]]; then
        echo "error: missing target/release/$req (run without --no-build first)" >&2
        exit 1
    fi
done

echo "==> Installing Stage into $PREFIX..."
mkdir -p "$BIN_DIR"
install_over 0755 "$REPO_ROOT/target/release/glyph3d-native" "$BIN_DIR/glyph3d-native"
install_over 0755 "$REPO_ROOT/target/release/stagectl" "$BIN_DIR/stagectl"

for atlas_file in emoji-sheet.bin curves.bin glyphmap.bin glyphs.bin codepoints.bin; do
    if [[ -f "$REPO_ROOT/assets/atlas/$atlas_file" ]]; then
        install_over 0644 "$REPO_ROOT/assets/atlas/$atlas_file" "$SHARE_DIR/atlas/$atlas_file"
    fi
done

for f in "$REPO_ROOT"/assets/fonts/*.ttf "$REPO_ROOT"/assets/fonts/*-LICENSE.txt; do
    [[ -f "$f" ]] && install_over 0644 "$f" "$SHARE_DIR/fonts/$(basename "$f")"
done

printf '%s\n' "$BUILD_TEXT" | write_over 0644 "$SHARE_DIR/BUILD"

if [[ "$OS" == Linux && -f "$REPO_ROOT/tools/linux/glyph3d-stage.desktop" ]]; then
    sed "s|^Exec=glyph3d-native |Exec=$BIN_DIR/glyph3d-native |" \
        "$REPO_ROOT/tools/linux/glyph3d-stage.desktop" \
        | sed "s|^TryExec=glyph3d-native$|TryExec=$BIN_DIR/glyph3d-native|" \
        | write_over 0644 "$DESKTOP_FILE"
    command -v update-desktop-database >/dev/null 2>&1 \
        && update-desktop-database "$PREFIX/share/applications" >/dev/null 2>&1 || true
fi

write_over 0755 "$BIN_DIR/g3d-stage" <<EOF
#!/bin/sh
# g3d-stage: open Glyph3D Stage. Written by tools/stage-install.sh.
BIN="$BIN_DIR/glyph3d-native"
case "\${1:-}" in
    --installed) echo "\$BIN"; cat "$SHARE_DIR/BUILD"; exit 0 ;;
    --fg) shift; exec "\$BIN" --stage "\$@" ;;
    -h|--help) exec "\$BIN" --help ;;
esac
LOG="\${XDG_STATE_HOME:-\$HOME/.local/state}/glyph-stage/launcher.log"
mkdir -p "\$(dirname "\$LOG")"
if command -v setsid >/dev/null 2>&1; then
    setsid -f "\$BIN" --stage "\$@" >>"\$LOG" 2>&1 </dev/null
else
    nohup "\$BIN" --stage "\$@" >>"\$LOG" 2>&1 </dev/null &
fi
EOF

echo "==> Installed Stage: $STAMP"
echo "    binaries: $BIN_DIR/glyph3d-native, $BIN_DIR/stagectl, $BIN_DIR/g3d-stage"
echo "    assets:   $SHARE_DIR"

case ":$PATH:" in
    *":$BIN_DIR:"*) ;;
    *) echo "    note: $BIN_DIR is not on this shell's PATH" ;;
esac

found_termd=""
for cand in "${G3D_TERMD_BIN:-}" "$BIN_DIR/g3d-termd" "$(command -v g3d-termd 2>/dev/null || true)" \
    "$HOME/.local/bin/g3d-termd" "$HOME/.cargo/bin/g3d-termd" \
    /opt/homebrew/bin/g3d-termd /usr/local/bin/g3d-termd /usr/bin/g3d-termd; do
    if [[ -n "$cand" && -x "$cand" ]]; then found_termd="$cand"; break; fi
done
if [[ -n "$found_termd" ]]; then
    echo "    g3d-termd: $found_termd"
else
    echo "    WARNING: no g3d-termd found; Stage terminals require g3d-termd in $BIN_DIR or PATH"
fi
