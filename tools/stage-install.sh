#!/usr/bin/env bash
# Atomically install Stage.
#
# Usage:
#   tools/stage-install.sh [--no-build] [--uninstall]
#
# What it installs (default prefix: ~/.local):
#   $G3D_PREFIX/bin/glyph3d-stage   Stage
#   $G3D_PREFIX/bin/stagectl        Control a running Stage from a shell
#   $G3D_PREFIX/bin/g3d-stage       Start Stage detached (--fg, --installed)
#   $G3D_PREFIX/share/glyph3d/      Glyph atlas, fonts, user guide, and BUILD stamp
#   Linux: a desktop entry
#
# Every file is written beside its destination and atomically renamed into place so any
# currently running Stage instance keeps using the binary it started with untouched.

set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
DO_BUILD=1
BINS=(glyph3d-stage stagectl)
DESKTOP_APPS=(glyph3d-stage)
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
        DESKTOP_DIR="$PREFIX/share/applications"
        ;;
    *)
        echo "error: tools/stage-install.sh supports macOS and Linux, not $OS" >&2
        exit 1
        ;;
esac

if [[ "$UNINSTALL" -eq 1 ]]; then
    rm -f "$BIN_DIR/g3d-stage" "${BINS[@]/#/$BIN_DIR/}"
    rm -rf "$SHARE_DIR"
    if [[ "$OS" == Linux ]]; then
        for app in "${DESKTOP_APPS[@]}"; do rm -f "$DESKTOP_DIR/$app.desktop"; done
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
    echo "==> Building release binaries (${BINS[*]})..."
    (cd "$REPO_ROOT" && unset CARGO_TARGET_DIR && cargo build --release -p glyph-host -p glyph-port "${BINS[@]/#/--bin=}")
fi

for req in "${BINS[@]}"; do
    if [[ ! -x "$REPO_ROOT/target/release/$req" ]]; then
        echo "error: missing target/release/$req (run without --no-build first)" >&2
        exit 1
    fi
done

echo "==> Installing Stage into $PREFIX..."
mkdir -p "$BIN_DIR"
for bin in "${BINS[@]}"; do
    install_over 0755 "$REPO_ROOT/target/release/$bin" "$BIN_DIR/$bin"
done

for atlas_file in emoji-sheet.bin curves.bin glyphmap.bin glyphs.bin codepoints.bin; do
    if [[ -f "$REPO_ROOT/assets/atlas/$atlas_file" ]]; then
        install_over 0644 "$REPO_ROOT/assets/atlas/$atlas_file" "$SHARE_DIR/atlas/$atlas_file"
    fi
done

for f in "$REPO_ROOT"/assets/fonts/*.ttf "$REPO_ROOT"/assets/fonts/*-LICENSE.txt; do
    [[ -f "$f" ]] && install_over 0644 "$f" "$SHARE_DIR/fonts/$(basename "$f")"
done

if [[ -f "$REPO_ROOT/docs/stage-guide.md" ]]; then
    install_over 0644 "$REPO_ROOT/docs/stage-guide.md" "$SHARE_DIR/stage-guide.md"
fi

printf '%s\n' "$BUILD_TEXT" | write_over 0644 "$SHARE_DIR/BUILD"

if [[ "$OS" == Linux ]]; then
    for app in "${DESKTOP_APPS[@]}"; do
        sed -E "s#^((Try)?Exec)=$app\$#\\1=$BIN_DIR/$app#" "$REPO_ROOT/tools/linux/$app.desktop" \
            | write_over 0644 "$DESKTOP_DIR/$app.desktop"
    done
    command -v update-desktop-database >/dev/null 2>&1 \
        && update-desktop-database "$DESKTOP_DIR" >/dev/null 2>&1 || true
fi

write_over 0755 "$BIN_DIR/g3d-stage" <<EOF
#!/bin/sh
# g3d-stage: open Glyph3D Stage. Written by tools/stage-install.sh.
BIN="$BIN_DIR/glyph3d-stage"
case "\${1:-}" in
    --installed) echo "\$BIN"; cat "$SHARE_DIR/BUILD"; exit 0 ;;
    --fg) shift; exec "\$BIN" "\$@" ;;
    -h|--help) exec "\$BIN" --help ;;
esac
# Stage writes its own log (stagectl inspect names it).
if command -v setsid >/dev/null 2>&1; then
    setsid -f "\$BIN" "\$@" >/dev/null 2>&1 </dev/null
else
    nohup "\$BIN" "\$@" >/dev/null 2>&1 </dev/null &
fi
EOF

echo "==> Installed Stage: $STAMP"
if [[ -e "$BIN_DIR/glyph3d-native" ]]; then
    echo "note: $BIN_DIR/glyph3d-native is an older build (it ran the wall); Stage doesn't use it. Remove it once nothing starts it."
fi
echo "    programs: ${BINS[*]} g3d-stage (in $BIN_DIR)"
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
