#!/usr/bin/env bash
# Build a self-contained macOS `Glyph3D Stage.app` bundle (and optional signed/notarized `.dmg`).
#
# Usage:
#   tools/stage-macos-bundle.sh [OPTIONS]
#
# Options:
#   --profile NAME              Cargo profile to build and bundle (default: dist; `release` is the
#                               edit loop's, quicker to build and slower to run)
#   --no-build                  Use the binaries that profile last built (target/NAME/{glyph3d-stage,stagectl})
#   --termd-bin PATH            Explicit path to g3d-termd binary to bundle (and sibling g3d if present)
#   --without-termd             Allow building a bundle without g3d-termd (dev/testing only)
#   --icon PATH                 Custom icon image (converted to 1024x1024 PNG for AppIcon.icns)
#   --out DIR                   Output directory (default: target/bundle)
#   --sign <IDENTITY|auto|->    Codesign identity (default: auto; prefers "Developer ID Application:",
#                               falls back to "-" ad-hoc; never auto-picks "Apple Distribution")
#   --dmg [OUT_PATH]            Also pack a compressed UDZO .dmg (default: <out>/Glyph3D-Stage-<ver>-<arch>.dmg)
#   --notarize <PROFILE>        Notarize + staple .app (and .dmg if --dmg) via notarytool keychain profile
#   --portable                  A bundle that leaves this machine: no `tree <path>` line in
#                               Contents/Resources/BUILD, refuse binaries that name this
#                               machine's home directory or this checkout (g3d-termd and g3d
#                               too: `make` in their repository builds them without), and carry
#                               the third-party notices, theirs from `make notices` there
#   --version <VER>             Override CFBundleShortVersionString / CFBundleVersion
#   -h, --help                  Show this help text
#
# Examples:
#   tools/stage-macos-bundle.sh
#   tools/stage-macos-bundle.sh --portable --dmg
#   tools/stage-macos-bundle.sh --portable --dmg --notarize stage-notary
#
# Produces inside <out>:
#   Glyph3D Stage.app/
#     Contents/Info.plist
#     Contents/PkgInfo
#     Contents/MacOS/{glyph3d-stage,stagectl[,g3d-termd[,g3d]]}
#     Contents/Resources/AppIcon.icns
#     Contents/Resources/stage-guide.md
#     Contents/Resources/BUILD
#     Contents/Resources/atlas/{curves,glyphmap,glyphs,codepoints,emoji-sheet}.bin
#     Contents/Resources/atlas/NotoColorEmoji-LICENSE.txt
#     Contents/Resources/THIRD-PARTY-NOTICES.txt         (--portable: licences of the linked crates)
#     Contents/Resources/g3d-termd-THIRD-PARTY-NOTICES.txt  (g3d-termd's and g3d's, when found beside them)
#     Contents/Resources/fonts/*.{ttf,txt}
#   glyph3d-stage.png           (512x512 icon preview PNG)

set -euo pipefail
# What a bundle holds is readable by whoever receives it, whatever umask this shell came with.
umask 022

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
DO_BUILD=1
TERMD_BIN_ARG=""
WITHOUT_TERMD=0
ICON_PNG=""
OUT_DIR="$REPO_ROOT/target/bundle"
SIGN_ARG="${G3D_CODESIGN_IDENTITY:-auto}"
BUILD_DMG=0
DMG_OUT=""
NOTARIZE_PROFILE=""
PORTABLE=0
VERSION_OVERRIDE=""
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
        --no-build)
            DO_BUILD=0
            shift
            ;;
        --profile)
            require_value "$@"
            PROFILE="$2"
            shift 2
            ;;
        --profile=*)
            PROFILE="${1#*=}"
            require_value "--profile" "$PROFILE"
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
        --without-termd)
            WITHOUT_TERMD=1
            shift
            ;;
        --icon)
            require_value "$@"
            ICON_PNG="$2"
            shift 2
            ;;
        --icon=*)
            ICON_PNG="${1#*=}"
            require_value "--icon" "$ICON_PNG"
            shift
            ;;
        --out)
            require_value "$@"
            OUT_DIR="$2"
            shift 2
            ;;
        --out=*)
            OUT_DIR="${1#*=}"
            require_value "--out" "$OUT_DIR"
            shift
            ;;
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
        --dmg)
            BUILD_DMG=1
            if [[ $# -ge 2 && "$2" != -* ]]; then
                DMG_OUT="$2"
                shift 2
            else
                shift
            fi
            ;;
        --dmg=*)
            BUILD_DMG=1
            DMG_OUT="${1#*=}"
            require_value "--dmg" "$DMG_OUT"
            shift
            ;;
        --notarize)
            require_value "$@"
            NOTARIZE_PROFILE="$2"
            shift 2
            ;;
        --notarize=*)
            NOTARIZE_PROFILE="${1#*=}"
            require_value "--notarize" "$NOTARIZE_PROFILE"
            shift
            ;;
        --portable)
            PORTABLE=1
            shift
            ;;
        --version)
            require_value "$@"
            VERSION_OVERRIDE="$2"
            shift 2
            ;;
        --version=*)
            VERSION_OVERRIDE="${1#*=}"
            require_value "--version" "$VERSION_OVERRIDE"
            shift
            ;;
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

if [[ -n "$TERMD_BIN_ARG" && "$WITHOUT_TERMD" -eq 1 ]]; then
    echo "error: --termd-bin and --without-termd cannot be combined" >&2
    exit 1
fi

if [[ "$(uname -s)" != "Darwin" ]]; then
    echo "error: tools/stage-macos-bundle.sh builds a macOS .app bundle and requires Darwin (sips, iconutil, codesign)" >&2
    exit 1
fi

# Non-interactive SSH shells on macOS may lack DEVELOPER_DIR when only CLT is installed.
if [[ -z "${DEVELOPER_DIR:-}" ]] && ! xcode-select -p >/dev/null 2>&1 && [[ -d /Library/Developer/CommandLineTools ]]; then
    export DEVELOPER_DIR=/Library/Developer/CommandLineTools
    export PATH="/Library/Developer/CommandLineTools/usr/bin:$PATH"
fi

HOST_ARCH="$(uname -m)"

# Resolve signing identity up front so `--notarize` fails fast if no Developer ID cert exists.
SIGN_ID=""
SIGN_LABEL=""
if [[ "$SIGN_ARG" == "auto" ]]; then
    detected="$(
        python3 -c '
import re, subprocess
p = subprocess.run(
    ["/usr/bin/security", "find-identity", "-v", "-p", "codesigning"],
    capture_output=True, text=True, check=False,
)
for line in p.stdout.splitlines():
    m = re.search(r"\b([0-9A-Fa-f]{40})\s+\"(Developer ID Application:[^\"]+)\"", line)
    if m:
        print(f"{m.group(1)}\t{m.group(2)}")
        break
'
    )"
    if [[ -n "$detected" ]]; then
        IFS=$'\t' read -r SIGN_ID SIGN_LABEL <<< "$detected"
    else
        SIGN_ID="-"
        SIGN_LABEL="ad-hoc (-)"
    fi
elif [[ "$SIGN_ARG" == "-" ]]; then
    SIGN_ID="-"
    SIGN_LABEL="ad-hoc (-)"
else
    SIGN_ID="$SIGN_ARG"
    SIGN_LABEL="$SIGN_ARG"
fi

if [[ -n "$NOTARIZE_PROFILE" && "$SIGN_ID" == "-" ]]; then
    echo "error: --notarize '$NOTARIZE_PROFILE' requires a Developer ID Application signing identity (resolved to ad-hoc '-')" >&2
    echo "       Pass --sign \"Developer ID Application: ...\" or install a valid Developer ID Application certificate." >&2
    exit 1
fi

# Discover g3d-termd (and optional sibling g3d) before spending time compiling.
TERMD_BIN=""
G3D_BIN=""
TERMD_NOTICES=""
TERMD_NOTICES_NAME="g3d-termd-THIRD-PARTY-NOTICES.txt"
if [[ "$WITHOUT_TERMD" -eq 0 ]]; then
    if [[ -n "$TERMD_BIN_ARG" ]]; then
        if [[ ! -x "$TERMD_BIN_ARG" || -d "$TERMD_BIN_ARG" ]]; then
            echo "error: --termd-bin '$TERMD_BIN_ARG' is not an executable file" >&2
            exit 1
        fi
        TERMD_BIN="$TERMD_BIN_ARG"
    elif [[ -n "${G3D_TERMD_BIN:-}" ]]; then
        if [[ ! -x "$G3D_TERMD_BIN" || -d "$G3D_TERMD_BIN" ]]; then
            echo "error: G3D_TERMD_BIN='$G3D_TERMD_BIN' is not an executable file" >&2
            exit 1
        fi
        TERMD_BIN="$G3D_TERMD_BIN"
    else
        for cand in \
            "$HOME/.local/bin/g3d-termd" \
            "$(command -v g3d-termd 2>/dev/null || true)" \
            "/opt/homebrew/bin/g3d-termd" \
            "$HOME/.cargo/bin/g3d-termd" \
            "/usr/local/bin/g3d-termd"
        do
            if [[ -n "$cand" && -x "$cand" && ! -d "$cand" ]]; then
                TERMD_BIN="$cand"
                break
            fi
        done
    fi

    if [[ -z "$TERMD_BIN" ]]; then
        echo "error: could not find g3d-termd to bundle inside Glyph3D Stage.app" >&2
        echo "       Searched: --termd-bin, \$G3D_TERMD_BIN, ~/.local/bin/g3d-termd, PATH, /opt/homebrew/bin/g3d-termd" >&2
        echo "       Pass --termd-bin PATH to specify one, or --without-termd for dev/testing only." >&2
        exit 1
    fi

    # Absolute from here on: the checks below run from the repository's root, not the caller's
    # directory.
    TERMD_BIN="$(cd "$(dirname "$TERMD_BIN")" && pwd)/$(basename "$TERMD_BIN")"
    TERMD_REAL="$(python3 -c 'import os, sys; print(os.path.realpath(sys.argv[1]))' "$TERMD_BIN")"
    for g3d_cand in "$(dirname "$TERMD_BIN")/g3d" "$(dirname "$TERMD_REAL")/g3d"; do
        if [[ -x "$g3d_cand" && ! -d "$g3d_cand" ]]; then
            G3D_BIN="$g3d_cand"
            break
        fi
    done
    # The notices `make notices` writes beside the binaries in g3d-termd's repository.
    for notices_cand in "$(dirname "$TERMD_BIN")/$TERMD_NOTICES_NAME" "$(dirname "$TERMD_REAL")/$TERMD_NOTICES_NAME"; do
        if [[ -f "$notices_cand" ]]; then
            TERMD_NOTICES="$notices_cand"
            break
        fi
    done

    if [[ "$PORTABLE" -eq 1 ]]; then
        # g3d-termd and g3d are built in their own repository: nothing here can rebuild them,
        # so say what does, and say it before the build.
        termd_bundled=("$TERMD_BIN")
        if [[ -n "$G3D_BIN" ]]; then
            termd_bundled+=("$G3D_BIN")
        fi
        echo "==> Checking that the g3d-termd binaries to bundle name no path into this machine..."
        if ! (cd "$REPO_ROOT" && unset CARGO_TARGET_DIR && cargo glyph dist --check "${termd_bundled[@]}"); then
            echo "error: the g3d-termd binaries to bundle did not pass (above). \`make\` in g3d-termd's repository" >&2
            echo "       builds them without machine paths; then bundle that build (--termd-bin PATH if it is not" >&2
            echo "       the installed one)." >&2
            exit 1
        fi
        if [[ -z "$TERMD_NOTICES" ]]; then
            echo "error: no $TERMD_NOTICES_NAME beside $TERMD_BIN:" >&2
            echo "       \`make notices\` in g3d-termd's repository writes it, for the build it has just made." >&2
            exit 1
        fi
    fi
fi

if [[ "$DO_BUILD" -eq 1 ]]; then
    echo "==> Building the $PROFILE profile (glyph3d-stage, stagectl)..."
    (
        cd "$REPO_ROOT"
        unset CARGO_TARGET_DIR
        if [[ "$PROFILE" == dist ]]; then
            # The one way a dist build is made: no path into this machine is left in it.
            cargo glyph dist
        else
            cargo build --profile "$PROFILE" -p glyph-host -p glyph-port --bin glyph3d-stage --bin stagectl
        fi
    )
fi

STAGE_BIN="$REPO_ROOT/target/$PROFILE/glyph3d-stage"
STAGECTL_BIN="$REPO_ROOT/target/$PROFILE/stagectl"
for req in "$STAGE_BIN" "$STAGECTL_BIN"; do
    if [[ ! -x "$req" ]]; then
        echo "error: missing executable $req (run without --no-build first)" >&2
        exit 1
    fi
done

if [[ -n "$VERSION_OVERRIDE" ]]; then
    VERSION="$VERSION_OVERRIDE"
else
    VERSION="$(
        python3 -c '
import pathlib, re, sys
text = pathlib.Path(sys.argv[1]).read_text()
m = re.search(r"^version\s*=\s*\"([^\"]+)\"", text, re.M)
if not m:
    raise SystemExit("could not read version from crates/glyph-host/Cargo.toml")
print(m.group(1))
' "$REPO_ROOT/crates/glyph-host/Cargo.toml"
    )"
fi

OTOOL_BIN="/Library/Developer/CommandLineTools/usr/bin/otool"
if [[ ! -x "$OTOOL_BIN" ]]; then
    OTOOL_BIN="$(command -v otool 2>/dev/null || echo /usr/bin/otool)"
fi
MIN_MACOS="$(
    "$OTOOL_BIN" -l "$STAGE_BIN" 2>/dev/null \
        | awk '/LC_BUILD_VERSION/{found=1} found && $1=="minos"{print $2; exit}' \
        || true
)"
if [[ -z "$MIN_MACOS" ]]; then
    MIN_MACOS="11.0"
fi

# Verify binary architecture compatibility when lipo is available.
check_binary_arch() {
    local bin="$1" label="$2"
    if command -v lipo >/dev/null 2>&1; then
        local archs
        archs="$(lipo -archs "$bin" 2>/dev/null || true)"
        if [[ -n "$archs" && " $archs " != *" $HOST_ARCH "* ]]; then
            echo "error: $label ($bin) has architectures [$archs], expected $HOST_ARCH" >&2
            exit 1
        fi
    fi
    if [[ -x "$OTOOL_BIN" ]] || command -v "$OTOOL_BIN" >/dev/null 2>&1; then
        local non_sys
        non_sys="$("$OTOOL_BIN" -L "$bin" 2>/dev/null | awk '/^[[:space:]]/{print $1}' | grep -Ev '^(/usr/lib/|/System/Library/|@rpath/|@executable_path/|@loader_path/)' || true)"
        if [[ -n "$non_sys" ]]; then
            echo "warning: $label links non-system dynamic libraries:" >&2
            printf '         %s\n' "$non_sys" >&2
        fi
    fi
}

check_binary_arch "$STAGE_BIN" "glyph3d-stage"
check_binary_arch "$STAGECTL_BIN" "stagectl"
if [[ -n "$TERMD_BIN" ]]; then
    check_binary_arch "$TERMD_BIN" "g3d-termd"
fi
if [[ -n "$G3D_BIN" ]]; then
    check_binary_arch "$G3D_BIN" "g3d"
fi

APP_NAME="Glyph3D Stage"
mkdir -p "$OUT_DIR"
APP_DIR="$OUT_DIR/$APP_NAME.app"
CONTENTS="$APP_DIR/Contents"
MACOS_DIR="$CONTENTS/MacOS"
RESOURCES_DIR="$CONTENTS/Resources"

WORK_TMP="$(mktemp -d "${TMPDIR:-/tmp}/glyph3d-stage-bundle.XXXXXX")"
trap 'rm -rf "$WORK_TMP"' EXIT

if [[ "$PORTABLE" -eq 1 ]]; then
    # Whatever built them (--no-build takes what is there), a bundle that leaves this machine
    # does not name it. Checked before the last bundle is removed, so a failure leaves that one.
    echo "==> Checking that glyph3d-stage and stagectl name no path into this machine..."
    (cd "$REPO_ROOT" && unset CARGO_TARGET_DIR && cargo glyph dist --check "$STAGE_BIN" "$STAGECTL_BIN")
fi

rm -rf "$APP_DIR"
mkdir -p "$MACOS_DIR" "$RESOURCES_DIR/atlas" "$RESOURCES_DIR/fonts"

echo "==> Staging executables into $MACOS_DIR..."
install -m 0755 "$STAGE_BIN" "$MACOS_DIR/glyph3d-stage"
install -m 0755 "$STAGECTL_BIN" "$MACOS_DIR/stagectl"

if [[ -n "$TERMD_BIN" ]]; then
    echo "    bundling g3d-termd from $TERMD_BIN"
    install -m 0755 "$TERMD_BIN" "$MACOS_DIR/g3d-termd"
fi
if [[ -n "$G3D_BIN" ]]; then
    echo "    bundling sibling g3d from $G3D_BIN"
    install -m 0755 "$G3D_BIN" "$MACOS_DIR/g3d"
fi

echo "==> Staging runtime resources (atlas, fonts, guide, BUILD) into $RESOURCES_DIR..."
for atlas_file in curves.bin glyphmap.bin glyphs.bin codepoints.bin emoji-sheet.bin; do
    src="$REPO_ROOT/assets/atlas/$atlas_file"
    if [[ ! -f "$src" ]]; then
        echo "error: missing required atlas file $src" >&2
        exit 1
    fi
    install -m 0644 "$src" "$RESOURCES_DIR/atlas/$atlas_file"
done
if [[ "$PORTABLE" -eq 1 ]]; then
    # A bundle that leaves this machine carries the licences of the crates linked into it
    # (cargo-about, which `pixi run setup` builds; glyph/src/thirdparty.rs).
    echo "==> Writing the third-party notices..."
    notices_dir="$(cd "$RESOURCES_DIR" && pwd)"
    (cd "$REPO_ROOT" && unset CARGO_TARGET_DIR && cargo glyph notices --out "$notices_dir/THIRD-PARTY-NOTICES.txt")
fi
if [[ -n "$TERMD_NOTICES" ]]; then
    # g3d-termd's and g3d's own, written by their repository for the build bundled here.
    install -m 0644 "$TERMD_NOTICES" "$RESOURCES_DIR/$TERMD_NOTICES_NAME"
fi

# The emoji sheet is baked from this font: its licence travels with the sheet.
install -m 0644 "$REPO_ROOT/tools/vendor/third-party/noto-emoji/LICENSE.txt" \
    "$RESOURCES_DIR/atlas/NotoColorEmoji-LICENSE.txt"

font_count=0
shopt -s nullglob
for f in "$REPO_ROOT"/assets/fonts/*.ttf "$REPO_ROOT"/assets/fonts/*.txt; do
    install -m 0644 "$f" "$RESOURCES_DIR/fonts/$(basename "$f")"
    font_count=$((font_count + 1))
done
shopt -u nullglob
if [[ "$font_count" -eq 0 ]]; then
    echo "error: no font assets found in $REPO_ROOT/assets/fonts" >&2
    exit 1
fi

if [[ ! -f "$REPO_ROOT/docs/stage-guide.md" ]]; then
    echo "error: missing $REPO_ROOT/docs/stage-guide.md" >&2
    exit 1
fi
install -m 0644 "$REPO_ROOT/docs/stage-guide.md" "$RESOURCES_DIR/stage-guide.md"

STAMP="$(git -C "$REPO_ROOT" describe --always --dirty 2>/dev/null || echo unknown)"
STAMP="$STAMP $(git -C "$REPO_ROOT" rev-parse --abbrev-ref HEAD 2>/dev/null || echo '?') $(date '+%Y-%m-%d %H:%M')"
if [[ "$PORTABLE" -eq 1 ]]; then
    printf '%s\nprofile %s\n' "$STAMP" "$PROFILE" > "$RESOURCES_DIR/BUILD"
else
    # `tree` is how a dist build finds the checkout it was made in (glyph_text::checkout_root).
    printf '%s\ntree %s\nprofile %s\n' "$STAMP" "$REPO_ROOT" "$PROFILE" > "$RESOURCES_DIR/BUILD"
fi
if [[ -n "$TERMD_BIN" ]]; then
    # Which g3d-termd is inside: it is copied from this machine, not built from this tree.
    termd_version="$("$TERMD_BIN" --version 2>/dev/null | head -n 1 || true)"
    if [[ -n "$termd_version" ]]; then
        printf 'termd %s\n' "$termd_version" >> "$RESOURCES_DIR/BUILD"
    fi
fi
chmod 0644 "$RESOURCES_DIR/BUILD"

MASTER_PNG="$WORK_TMP/icon-1024.png"
DEFAULT_CUSTOM_ICON="$REPO_ROOT/assets/icon/glyph3d-stage.png"
if [[ -n "$ICON_PNG" ]]; then
    if [[ ! -f "$ICON_PNG" ]]; then
        echo "error: --icon '$ICON_PNG' does not exist" >&2
        exit 1
    fi
    echo "==> Using explicit icon artwork: $ICON_PNG"
    /usr/bin/sips -s format png -z 1024 1024 "$ICON_PNG" --out "$MASTER_PNG" >/dev/null
elif [[ -f "$DEFAULT_CUSTOM_ICON" ]]; then
    echo "==> Using repository icon artwork: $DEFAULT_CUSTOM_ICON"
    /usr/bin/sips -s format png -z 1024 1024 "$DEFAULT_CUSTOM_ICON" --out "$MASTER_PNG" >/dev/null
else
    echo "==> Generating procedural Stage icon (1024x1024)..."
    python3 "$REPO_ROOT/tools/gen_stage_icon.py" --size 1024 --out "$MASTER_PNG"
fi

ICONSET="$WORK_TMP/AppIcon.iconset"
mkdir -p "$ICONSET"
RETINA_SUFFIX="@2x"
for sz in 16 32 128 256 512; do
    px2=$((sz * 2))
    /usr/bin/sips -s format png -z "$sz" "$sz" "$MASTER_PNG" --out "$ICONSET/icon_${sz}x${sz}.png" >/dev/null
    /usr/bin/sips -s format png -z "$px2" "$px2" "$MASTER_PNG" --out "$ICONSET/icon_${sz}x${sz}${RETINA_SUFFIX}.png" >/dev/null
done
/usr/bin/iconutil -c icns "$ICONSET" -o "$RESOURCES_DIR/AppIcon.icns"
chmod 0644 "$RESOURCES_DIR/AppIcon.icns"
install -m 0644 "$ICONSET/icon_512x512.png" "$OUT_DIR/glyph3d-stage.png"

printf 'APPL????' > "$CONTENTS/PkgInfo"
chmod 0644 "$CONTENTS/PkgInfo"

python3 -c '
import pathlib, sys
from xml.sax.saxutils import escape

out_path, version, min_macos = sys.argv[1:4]
v = escape(version)
m = escape(min_macos)
plist = f"""<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleDevelopmentRegion</key>
    <string>en</string>
    <key>CFBundleDisplayName</key>
    <string>Glyph3D Stage</string>
    <key>CFBundleExecutable</key>
    <string>glyph3d-stage</string>
    <key>CFBundleIconFile</key>
    <string>AppIcon</string>
    <key>CFBundleIdentifier</key>
    <string>dev.glyph3d.stage</string>
    <key>CFBundleInfoDictionaryVersion</key>
    <string>6.0</string>
    <key>CFBundleName</key>
    <string>Glyph3D Stage</string>
    <key>CFBundlePackageType</key>
    <string>APPL</string>
    <key>CFBundleShortVersionString</key>
    <string>{v}</string>
    <key>CFBundleSignature</key>
    <string>????</string>
    <key>CFBundleVersion</key>
    <string>{v}</string>
    <key>LSApplicationCategoryType</key>
    <string>public.app-category.developer-tools</string>
    <key>LSMinimumSystemVersion</key>
    <string>{m}</string>
    <key>NSHighResolutionCapable</key>
    <true/>
    <key>NSSupportsAutomaticGraphicsSwitching</key>
    <true/>
</dict>
</plist>
"""
pathlib.Path(out_path).write_text(plist, encoding="utf-8")
' "$CONTENTS/Info.plist" "$VERSION" "$MIN_MACOS"
chmod 0644 "$CONTENTS/Info.plist"
/usr/bin/plutil -lint "$CONTENTS/Info.plist" >/dev/null

# Strip extended attributes (FinderInfo/quarantine/resource forks) before signing.
/usr/bin/xattr -cr "$APP_DIR" 2>/dev/null || true

sign_target() {
    local target="$1"
    if [[ "$SIGN_ID" == "-" ]]; then
        /usr/bin/codesign --force --sign - "$target"
    else
        /usr/bin/codesign --force --options runtime --timestamp --sign "$SIGN_ID" "$target"
    fi
}

echo "==> Codesigning bundle inside-out with: $SIGN_LABEL"
if [[ -x "$MACOS_DIR/g3d" ]]; then
    sign_target "$MACOS_DIR/g3d"
fi
if [[ -x "$MACOS_DIR/g3d-termd" ]]; then
    sign_target "$MACOS_DIR/g3d-termd"
fi
sign_target "$MACOS_DIR/stagectl"
sign_target "$MACOS_DIR/glyph3d-stage"
sign_target "$APP_DIR"

echo "==> Verifying bundle signature..."
/usr/bin/codesign --verify --deep --strict --verbose=2 "$APP_DIR"

if [[ -n "$NOTARIZE_PROFILE" ]]; then
    echo "==> Notarizing $APP_NAME.app (profile: $NOTARIZE_PROFILE)..."
    APP_ZIP="$WORK_TMP/Glyph3D-Stage.zip"
    /usr/bin/ditto -c -k --keepParent "$APP_DIR" "$APP_ZIP"
    /usr/bin/xcrun notarytool submit "$APP_ZIP" --keychain-profile "$NOTARIZE_PROFILE" --wait
    echo "==> Stapling notarization ticket onto $APP_NAME.app..."
    /usr/bin/xcrun stapler staple "$APP_DIR"
    /usr/bin/xcrun stapler validate "$APP_DIR"
    /usr/sbin/spctl -a -t exec -vv "$APP_DIR"
fi

if [[ "$BUILD_DMG" -eq 1 ]]; then
    if [[ -z "$DMG_OUT" ]]; then
        DMG_OUT="$OUT_DIR/Glyph3D-Stage-${VERSION}-${HOST_ARCH}.dmg"
    elif [[ -d "$DMG_OUT" ]]; then
        DMG_OUT="${DMG_OUT%/}/Glyph3D-Stage-${VERSION}-${HOST_ARCH}.dmg"
    fi
    mkdir -p "$(dirname "$DMG_OUT")"

    DMG_STAGE="$WORK_TMP/dmg-stage"
    mkdir -p "$DMG_STAGE"
    # Use ditto so code signatures and any stapled notarization ticket stay intact.
    /usr/bin/ditto "$APP_DIR" "$DMG_STAGE/$APP_NAME.app"
    ln -s /Applications "$DMG_STAGE/Applications"

    cat > "$DMG_STAGE/README.txt" <<'EOF'
Glyph3D Stage for macOS
=======================

Install
-------
1. Drag "Glyph3D Stage.app" onto the "Applications" shortcut in this disk image
   (or copy it into ~/Applications).
2. Open "Glyph3D Stage" from Applications, Spotlight, or a terminal:
     open -a "Glyph3D Stage"

Optional CLI Symlinks
---------------------
Stage bundles `stagectl` (and `g3d-termd` / `g3d` when packaged with them) inside
the application bundle. To put `stagectl` (and `g3d`) on your shell PATH:

  mkdir -p ~/.local/bin && \
  ln -sfn "/Applications/Glyph3D Stage.app/Contents/MacOS/stagectl" ~/.local/bin/stagectl && \
  ([ ! -x "/Applications/Glyph3D Stage.app/Contents/MacOS/g3d" ] || \
   ln -sfn "/Applications/Glyph3D Stage.app/Contents/MacOS/g3d" ~/.local/bin/g3d)

User Guide
----------
Press Cmd+K inside Stage and choose "Open User Guide", or read
`Glyph3D Stage.app/Contents/Resources/stage-guide.md`.
EOF
    chmod 0644 "$DMG_STAGE/README.txt"

    DMG_TMP="$WORK_TMP/stage-tmp.dmg"
    echo "==> Creating compressed UDZO disk image: $DMG_OUT"
    /usr/bin/hdiutil create \
        -volname "$APP_NAME" \
        -srcfolder "$DMG_STAGE" \
        -ov \
        -format UDZO \
        -imagekey zlib-level=9 \
        "$DMG_TMP"
    mv -f "$DMG_TMP" "$DMG_OUT"

    if [[ "$SIGN_ID" != "-" ]]; then
        echo "==> Signing disk image with: $SIGN_LABEL"
        /usr/bin/codesign --force --timestamp --sign "$SIGN_ID" "$DMG_OUT"
        /usr/bin/codesign --verify --verbose=2 "$DMG_OUT"
    fi

    if [[ -n "$NOTARIZE_PROFILE" ]]; then
        echo "==> Notarizing disk image (profile: $NOTARIZE_PROFILE)..."
        /usr/bin/xcrun notarytool submit "$DMG_OUT" --keychain-profile "$NOTARIZE_PROFILE" --wait
        echo "==> Stapling notarization ticket onto disk image..."
        /usr/bin/xcrun stapler staple "$DMG_OUT"
        /usr/bin/xcrun stapler validate "$DMG_OUT"
        /usr/sbin/spctl -a -t open --context context:primary-signature -vv "$DMG_OUT"
    fi
fi

echo "==> Built: $APP_DIR (version $VERSION, arch $HOST_ARCH, macOS >= $MIN_MACOS)"
echo "    Signing:  $SIGN_LABEL"
echo "    Icon PNG: $OUT_DIR/glyph3d-stage.png"
if [[ -n "$TERMD_BIN" ]]; then
    echo "    Bundled:  glyph3d-stage stagectl g3d-termd${G3D_BIN:+ g3d}"
else
    echo "    Bundled:  glyph3d-stage stagectl (without g3d-termd)"
fi
if [[ "$BUILD_DMG" -eq 1 ]]; then
    echo "    DMG:      $DMG_OUT"
fi
