#!/usr/bin/env bash
# Atomically install Stage.
#
# Usage:
#   tools/stage-install.sh [--fast] [--no-build] [--uninstall] [--sign <ID|auto|->] [--termd-bin PATH | --without-termd]
#
# Builds the `dist` profile (Cargo.toml: one codegen unit a crate, thin LTO): the Stage people
# run all day. That build takes about a minute after an edit. --fast builds the edit loop's
# `release` profile instead, in seconds, for a Stage that is only being tried; it uses more CPU
# (measured: a third more in a session worker under a flood). --no-build installs what the chosen
# profile last built. `g3d-stage --installed` says which profile is installed.
#
# What it installs:
#   Linux (default prefix: ~/.local):
#     $G3D_PREFIX/bin/glyph3d-stage   Stage
#     $G3D_PREFIX/bin/stagectl        Control a running Stage from a shell
#     $G3D_PREFIX/bin/g3d-stage       Start Stage detached (--fg, --installed)
#     $G3D_PREFIX/share/glyph3d/      Glyph atlas, fonts, user guide, and BUILD stamp
#     $G3D_PREFIX/share/applications/ Desktop entry
#   macOS (default app dir: ~/Applications, CLI shims in ~/.local/bin):
#     ${G3D_APP_DIR:-~/Applications}/Glyph3D Stage.app   Self-contained signed app bundle
#     $G3D_BIN_DIR/g3d-stage                             Launch via `open -a` (--fg, --installed)
#     $G3D_BIN_DIR/stagectl                              Symlink to bundled stagectl
#
# Every target is staged beside its destination and atomically swapped into place so any
# currently running Stage instance keeps using the binary it started with untouched.

set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
DO_BUILD=1
BINS=(glyph3d-stage stagectl)
DESKTOP_APPS=(glyph3d-stage)
UNINSTALL=0
SIGN_ARG=""
TERMD_BIN_ARG=""
WITHOUT_TERMD=0
PROFILE=dist

print_help() {
    awk 'NR==1{next} /^#/{sub(/^# ?/,""); print; next} {exit}' "${BASH_SOURCE[0]}"
}

require_value() {
    if [[ $# -lt 2 || -z "$2" ]]; then
        echo "error: $1 requires a value (see --help)" >&2
        exit 1
    fi
}

while [[ $# -gt 0 ]]; do
    case "$1" in
        --no-build) DO_BUILD=0; shift ;;
        --fast) PROFILE=release; shift ;;
        --uninstall) UNINSTALL=1; shift ;;
        --sign)
            require_value "$@"
            SIGN_ARG="$2"
            shift 2
            ;;
        --sign=*)
            SIGN_ARG="${1#*=}"
            require_value "--sign" "$SIGN_ARG"
            shift
            ;;
        --termd-bin)
            require_value "$@"
            TERMD_BIN_ARG="$2"
            shift 2
            ;;
        --termd-bin=*)
            TERMD_BIN_ARG="${1#*=}"
            require_value "--termd-bin" "$TERMD_BIN_ARG"
            shift
            ;;
        --without-termd) WITHOUT_TERMD=1; shift ;;
        -h|--help)
            print_help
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
        APP_DIR="${G3D_APP_DIR:-$HOME/Applications}"
        APP_NAME="Glyph3D Stage"
        APP="$APP_DIR/$APP_NAME.app"
        LSREG="/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister"
        ;;
    *)
        echo "error: tools/stage-install.sh supports macOS and Linux, not $OS" >&2
        exit 1
        ;;
esac

if [[ "$UNINSTALL" -eq 1 ]]; then
    rm -f "$BIN_DIR/g3d-stage" "${BINS[@]/#/$BIN_DIR/}"
    rm -rf "$SHARE_DIR"
    if [[ "$OS" == Darwin ]]; then
        if [[ -d "$APP" && -x "$LSREG" ]]; then
            "$LSREG" -u "$APP" >/dev/null 2>&1 || true
        fi
        rm -rf "$APP"
        echo "==> Uninstalled $APP and Stage CLI shims from $BIN_DIR. Saved state and running daemons left untouched."
    else
        for app in "${DESKTOP_APPS[@]}"; do rm -f "$DESKTOP_DIR/$app.desktop"; done
        echo "==> Uninstalled Stage binaries and $SHARE_DIR. Saved state and running daemons left untouched."
    fi
    exit 0
fi

STAMP="$(git -C "$REPO_ROOT" describe --always --dirty 2>/dev/null || echo unknown)"
STAMP="$STAMP $(git -C "$REPO_ROOT" rev-parse --abbrev-ref HEAD 2>/dev/null || echo '?') $(date '+%Y-%m-%d %H:%M')"
BUILD_TEXT="$(printf '%s\ntree %s\nprofile %s' "$STAMP" "$REPO_ROOT" "$PROFILE")"
# Cargo names a profile's directory after it.
BUILT_DIR="$REPO_ROOT/target/$PROFILE"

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

if [[ "$OS" == Darwin ]]; then
    bundle_args=(--profile "$PROFILE")
    if [[ "$DO_BUILD" -eq 0 ]]; then
        bundle_args+=(--no-build)
    fi
    if [[ -n "$SIGN_ARG" ]]; then
        bundle_args+=(--sign "$SIGN_ARG")
    elif [[ -n "${G3D_CODESIGN_IDENTITY:-}" ]]; then
        bundle_args+=(--sign "$G3D_CODESIGN_IDENTITY")
    fi
    if [[ -n "$TERMD_BIN_ARG" ]]; then
        bundle_args+=(--termd-bin "$TERMD_BIN_ARG")
    fi
    if [[ "$WITHOUT_TERMD" -eq 1 ]]; then
        bundle_args+=(--without-termd)
    fi

    "$REPO_ROOT/tools/stage-macos-bundle.sh" ${bundle_args[@]+"${bundle_args[@]}"}

    BUILT="$REPO_ROOT/target/bundle/$APP_NAME.app"
    if [[ ! -d "$BUILT" ]]; then
        echo "error: expected built bundle at $BUILT" >&2
        exit 1
    fi

    echo "==> Installing $APP..."
    mkdir -p "$APP_DIR" "$BIN_DIR"
    STAGE_NEW="$APP_DIR/.$APP_NAME.app.new"
    STAGE_OLD="$APP_DIR/.$APP_NAME.app.old"
    rm -rf "$STAGE_NEW" "$STAGE_OLD"
    /usr/bin/ditto "$BUILT" "$STAGE_NEW"
    if [[ -e "$APP" ]]; then
        mv "$APP" "$STAGE_OLD"
    fi
    if mv "$STAGE_NEW" "$APP"; then
        rm -rf "$STAGE_OLD"
    else
        if [[ -e "$STAGE_OLD" ]]; then
            mv "$STAGE_OLD" "$APP" || true
        fi
        exit 1
    fi

    # Tell LaunchServices immediately so Spotlight and `open -a` see this copy.
    if [[ -x "$LSREG" ]]; then
        "$LSREG" -f "$APP" >/dev/null 2>&1 || true
    fi

    write_over 0755 "$BIN_DIR/g3d-stage" <<EOF
#!/bin/sh
# g3d-stage: open Glyph3D Stage. Written by tools/stage-install.sh.
APP="$APP"
case "\${1:-}" in
    --installed) echo "\$APP"; cat "\$APP/Contents/Resources/BUILD"; exit 0 ;;
    --fg) shift; exec "\$APP/Contents/MacOS/glyph3d-stage" "\$@" ;;
    -h|--help) exec "\$APP/Contents/MacOS/glyph3d-stage" --help ;;
    "") exec /usr/bin/open -a "\$APP" ;;
    *) exec /usr/bin/open -n -a "\$APP" --args "\$@" ;;
esac
EOF
    ln -sfn "$APP/Contents/MacOS/stagectl" "$BIN_DIR/stagectl"

    echo "==> Installed Stage: $STAMP"
    echo "    app:      $APP"
    echo "    commands: $BIN_DIR/g3d-stage, $BIN_DIR/stagectl"
    if [[ -e "$BIN_DIR/glyph3d-native" ]]; then
        echo "note: $BIN_DIR/glyph3d-native is an older build (it ran the wall); Stage doesn't use it. Remove it once nothing starts it."
    fi
    if [[ -e "$BIN_DIR/glyph3d-stage" ]]; then
        echo "note: $BIN_DIR/glyph3d-stage is an older loose binary from before the .app bundle install; use g3d-stage or remove it."
    fi

    case ":$PATH:" in
        *":$BIN_DIR:"*) ;;
        *) echo "    note: $BIN_DIR is not on this shell's PATH" ;;
    esac

    if [[ -x "$APP/Contents/MacOS/g3d-termd" ]]; then
        echo "    g3d-termd: $APP/Contents/MacOS/g3d-termd (bundled)"
    else
        echo "    WARNING: g3d-termd was not bundled (--without-termd); Stage terminals require g3d-termd on PATH or G3D_TERMD_BIN"
    fi
    exit 0
fi

# A Stage on Linux finds its assets and its BUILD stamp at <its directory>/../share/glyph3d
# (glyph_text::installed_resource_dirs_for), and a dist build has no other place to look.
if [[ "${BIN_DIR%/}" != "${PREFIX%/}/bin" ]]; then
    echo "error: on Linux the programs install into \$G3D_PREFIX/bin (${PREFIX%/}/bin), where they find" >&2
    echo "       ../share/glyph3d; G3D_BIN_DIR ($BIN_DIR) places the macOS shims. Set G3D_PREFIX instead." >&2
    exit 1
fi

if [[ "$DO_BUILD" -eq 1 ]]; then
    echo "==> Building the $PROFILE profile (${BINS[*]})..."
    if [[ "$PROFILE" == dist ]]; then
        # The one way a dist build is made (glyph/src/dist.rs); the same flags every time, so an
        # install and a release share what target/dist holds.
        (cd "$REPO_ROOT" && unset CARGO_TARGET_DIR && cargo glyph dist "${BINS[@]/#/--bin=}")
    else
        (cd "$REPO_ROOT" && unset CARGO_TARGET_DIR && cargo build --profile "$PROFILE" -p glyph-host -p glyph-port "${BINS[@]/#/--bin=}")
    fi
fi

for req in "${BINS[@]}"; do
    if [[ ! -x "$BUILT_DIR/$req" ]]; then
        echo "error: missing target/$PROFILE/$req (run without --no-build first)" >&2
        exit 1
    fi
done

echo "==> Installing Stage into $PREFIX..."
mkdir -p "$BIN_DIR"
for bin in "${BINS[@]}"; do
    install_over 0755 "$BUILT_DIR/$bin" "$BIN_DIR/$bin"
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

for app in "${DESKTOP_APPS[@]}"; do
    sed -E "s#^((Try)?Exec)=$app\$#\\1=$BIN_DIR/$app#" "$REPO_ROOT/tools/linux/$app.desktop" \
        | write_over 0644 "$DESKTOP_DIR/$app.desktop"
done
command -v update-desktop-database >/dev/null 2>&1 \
    && update-desktop-database "$DESKTOP_DIR" >/dev/null 2>&1 || true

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
