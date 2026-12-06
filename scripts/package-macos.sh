#!/usr/bin/env bash
# macOS packaging: build the release binary for the host arch and produce
#   target/package/harness-<version>-macos-<arch>.dmg          (user download)
#   target/package/harness-<version>-macos-<arch>-app.tar.gz   (auto-updater)
# containing Harness.app (unsigned unless CODESIGN_IDENTITY is set).
#
# Usage: scripts/package-macos.sh
# Env:   CODESIGN_IDENTITY="Developer ID Application: …" to sign the bundle.
#        CODESIGN_KEYCHAIN=/absolute/path/to/keychain-db to restrict signing
#        identity lookup to an ephemeral CI keychain.
#        GRAFF_BINARY=/absolute/path/to/graff to bundle an exact CLI build.
#        HARNESS_BINARY=/absolute/path/to/harness to package a tested build
#        without invoking a second Cargo profile (for local preview DMGs).
#        NOTARY_KEY_PATH + NOTARY_KEY_ID + NOTARY_ISSUER_ID — App Store Connect
#        API key (.p8) for notarization; all three set → notarize + staple the
#        app and the dmg, which removes the Gatekeeper warning entirely.
#        NOTARYTOOL_PROFILE — alternatively, a keychain profile saved with
#        `xcrun notarytool store-credentials` (local builds).

set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
command -v cargo >/dev/null 2>&1 || PATH="$HOME/.cargo/bin:$PATH"
VERSION="$(grep -m1 '^version' "$ROOT/Cargo.toml" | sed 's/.*"\(.*\)".*/\1/')"
ARCH="$(uname -m)" # arm64 on Apple silicon runners
ZIG_ARCH="$ARCH"
[[ "$ZIG_ARCH" == "arm64" ]] && ZIG_ARCH=aarch64
# Pin Zig's deployment target to LSMinimumSystemVersion (12.0) so binaries built
# on newer macOS hosts (e.g. macOS 27) run on macOS 12.0 and every version above
# it. Keep this unexported: Rust's aarch64-apple-darwin already defaults to
# minos 11.0, and exporting MACOSX_DEPLOYMENT_TARGET into dist proc-macro builds
# breaks rustc dylib loading on macOS 27.
MIN_MACOS="${MIN_MACOS:-12.0}"
OUT_DIR="$ROOT/target/package"
APP="$OUT_DIR/Harness.app"
DMG="$OUT_DIR/harness-$VERSION-macos-$ARCH.dmg"
APP_TARBALL="$OUT_DIR/harness-$VERSION-macos-$ARCH-app.tar.gz"
if [[ -n "${GRAFF_BINARY:-}" ]]; then
  [[ -x "$GRAFF_BINARY" ]] || { echo "GRAFF_BINARY is not executable" >&2; exit 1; }
fi

cd "$ROOT"
if [[ -n "${HARNESS_BINARY:-}" ]]; then
  [[ -x "$HARNESS_BINARY" ]] || { echo "HARNESS_BINARY is not executable" >&2; exit 1; }
  BUILD_BINARY="$HARNESS_BINARY"
else
  # PROFILE=release for a quicker local package; `dist` is what ships.
  PROFILE="${PROFILE:-dist}"
  cargo build --profile "$PROFILE" -p harness
  TARGET_DIR="$(cargo metadata --format-version 1 --no-deps | sed -n 's/.*"target_directory":"\([^"]*\)".*/\1/p')"
  BUILD_BINARY="$TARGET_DIR/$PROFILE/harness"
fi

rm -rf "$APP" "$OUT_DIR"/harness-*-macos-*.dmg "$OUT_DIR"/harness-*-macos-*-app.tar.gz
mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources/bin"
install -m 755 "$BUILD_BINARY" "$APP/Contents/MacOS/harness"
(cd "$ROOT/apps/nano" && "$ROOT/scripts/heavy-build.sh" zig build -Doptimize=ReleaseSafe -Dtarget="${ZIG_ARCH}-macos.${MIN_MACOS}")
install -m 755 "$ROOT/apps/nano/zig-out/bin/harness-nano" "$APP/Contents/MacOS/harness-nano"
install -m 755 "$ROOT/apps/nano/zig-out/bin/harness-github-runners" "$APP/Contents/Resources/bin/harness-github-runners"
sed "s/__VERSION__/$VERSION/" "$ROOT/dist/macos/Info.plist" >"$APP/Contents/Info.plist"
# ADR 0008: Verify both binaries inside the bundle carry the exact Cargo.toml
# release version so a stale build cache can never trigger an update loop.
CLI_VER="$("$APP/Contents/MacOS/harness" --version | awk '{print $2}')"
if [[ "$CLI_VER" != "$VERSION" ]]; then
  echo "error: harness CLI version ($CLI_VER) != Cargo.toml version ($VERSION)" >&2
  exit 1
fi
if [[ "$(strings "$APP/Contents/MacOS/harness-nano" | grep -Fc "version = \"$VERSION\"" || true)" -lt 1 ]]; then
  echo "error: harness-nano binary does not embed version $VERSION (stale .zig-cache)" >&2
  exit 1
fi
# graff ships inside the bundle (Contents/Resources/bin/graff): the app seeds
# ~/.harness/bin/graff from it and links `graff` onto the PATH. GRAFF_BINARY
# overrides; otherwise the latest codegraff release, checked against its
# SHA256SUMS. Release builds are already Developer ID signed and notarized.
GRAFF_ARCH="$ARCH"
[[ "$GRAFF_ARCH" == "arm64" ]] && GRAFF_ARCH=aarch64
mkdir -p "$APP/Contents/Resources/bin"
if [[ -n "${GRAFF_BINARY:-}" ]]; then
  install -m 755 "$GRAFF_BINARY" "$APP/Contents/Resources/bin/graff"
else
  GRAFF_ASSET="graff-$GRAFF_ARCH-macos.tar.gz"
  GRAFF_URL="${GRAFF_RELEASES_URL:-https://github.com/justrach/codegraff/releases/latest/download}"
  GRAFF_TMP="$(mktemp -d)"
  curl -fsSL "$GRAFF_URL/$GRAFF_ASSET" -o "$GRAFF_TMP/$GRAFF_ASSET"
  curl -fsSL "$GRAFF_URL/SHA256SUMS" -o "$GRAFF_TMP/SHA256SUMS"
  (cd "$GRAFF_TMP" && grep " $GRAFF_ASSET\$" SHA256SUMS | shasum -a 256 -c -)
  tar -xzf "$GRAFF_TMP/$GRAFF_ASSET" -C "$GRAFF_TMP"
  GRAFF_SRC="$GRAFF_TMP/graff-$GRAFF_ARCH-macos/graff"
  [[ -f "$GRAFF_SRC" ]] || GRAFF_SRC="$GRAFF_TMP/graff"
  install -m 755 "$GRAFF_SRC" "$APP/Contents/Resources/bin/graff"
  rm -rf "$GRAFF_TMP"
fi
echo "bundled $("$APP/Contents/Resources/bin/graff" --version | head -1)"
# codedb ships beside it (Contents/Resources/bin/codedb): the app seeds
# ~/.harness/tools/bin/codedb from it for the agents, then keeps that copy
# current from codedb's releases. CODEDB_BINARY overrides; otherwise the
# latest codedb release, checked against its checksums.sha256.
if [[ -n "${CODEDB_BINARY:-}" ]]; then
  install -m 755 "$CODEDB_BINARY" "$APP/Contents/Resources/bin/codedb"
else
  CODEDB_ASSET="codedb-darwin-$ARCH"
  CODEDB_URL="${CODEDB_RELEASES_URL:-https://github.com/justrach/codedb/releases/latest/download}"
  CODEDB_TMP="$(mktemp -d)"
  curl -fsSL "$CODEDB_URL/$CODEDB_ASSET" -o "$CODEDB_TMP/$CODEDB_ASSET"
  curl -fsSL "$CODEDB_URL/checksums.sha256" -o "$CODEDB_TMP/checksums.sha256"
  (cd "$CODEDB_TMP" && grep " $CODEDB_ASSET\$" checksums.sha256 | shasum -a 256 -c -)
  install -m 755 "$CODEDB_TMP/$CODEDB_ASSET" "$APP/Contents/Resources/bin/codedb"
  rm -rf "$CODEDB_TMP"
fi
echo "bundled $("$APP/Contents/Resources/bin/codedb" --version | head -1)"

# Guard against host-stamped macOS deployment targets (e.g. building on a
# newer macOS host without pinning minos, which breaks launch on older macOS).
check_macho_minos() {
  local bin="$1"
  local max_minos="$2"
  local minos
  minos="$(otool -l "$bin" | awk '
    /cmd LC_BUILD_VERSION/ { in_bv = 1; next }
    in_bv && /minos / { print $2; exit }
    in_bv && /cmd / { in_bv = 0 }
  ')"
  if [[ -z "$minos" ]]; then
    echo "error: $bin has no LC_BUILD_VERSION minos" >&2
    exit 1
  fi
  if ! python3 -c '
import sys
def parse(v): return tuple(int(p) for p in v.split("."))
sys.exit(0 if parse(sys.argv[1]) <= parse(sys.argv[2]) else 1)
' "$minos" "$max_minos"; then
    echo "error: $bin requires macOS $minos (expected <= $max_minos)" >&2
    exit 1
  fi
}
check_macho_minos "$APP/Contents/MacOS/harness" "$MIN_MACOS"
check_macho_minos "$APP/Contents/MacOS/harness-nano" "$MIN_MACOS"
check_macho_minos "$APP/Contents/Resources/bin/harness-github-runners" "$MIN_MACOS"
check_macho_minos "$APP/Contents/Resources/bin/graff" "15.0"
check_macho_minos "$APP/Contents/Resources/bin/codedb" "15.0"

mkdir -p "$APP/Contents/Resources/licenses/fonts"
cp "$ROOT/apps/nano/assets/fonts/licenses/"* "$APP/Contents/Resources/licenses/fonts/"
cp "$ROOT/LICENSE" "$ROOT/THIRD_PARTY_NOTICES.md" "$APP/Contents/Resources/"
cp "$ROOT/third_party/licenses/Zeron-MIT.txt" "$APP/Contents/Resources/licenses/"
cp "$ROOT/third_party/licenses/CodeGraff-LICENSE.txt" "$APP/Contents/Resources/licenses/"
# Session chimes, by name, for the notification center to play: background
# chimes ride on their banner so Focus applies (apps/nano/src/sound.zig).
for chime in done request attention; do
  cp "$ROOT/apps/nano/assets/sounds/$chime.wav" "$APP/Contents/Resources/harness-$chime.wav"
done

# Icon: iconset from the pre-masked macOS icon (squircle + margins + shadow
# baked into dist/macos/icon-1024.png — sips can't alpha-mask, so the mask is
# applied ahead of time; dist/harness.png stays the full-bleed shared artwork).
ICONSET="$OUT_DIR/harness.iconset"
rm -rf "$ICONSET" && mkdir -p "$ICONSET"
for size in 16 32 128 256 512; do
  sips -z "$size" "$size" "$ROOT/dist/macos/icon-1024.png" --out "$ICONSET/icon_${size}x${size}.png" >/dev/null
  retina=$((size * 2))
  sips -z "$retina" "$retina" "$ROOT/dist/macos/icon-1024.png" --out "$ICONSET/icon_${size}x${size}@2x.png" >/dev/null
done
iconutil -c icns "$ICONSET" -o "$APP/Contents/Resources/harness.icns"
rm -rf "$ICONSET"

KEYCHAIN_ARGS=()
if [[ -n "${CODESIGN_KEYCHAIN:-}" ]]; then
  KEYCHAIN_ARGS=(--keychain "$CODESIGN_KEYCHAIN")
fi

if [[ -n "${CODESIGN_IDENTITY:-}" ]]; then
  # Hardened runtime + secure timestamp are both notarization requirements.
  # (No --deep: Apple deprecated it; the bundle is a single Mach-O anyway.)
  # graff keeps codegraff's notarized signature unless it isn't Developer ID
  # signed yet (a local GRAFF_BINARY build).
  codesign --verify --strict "$APP/Contents/Resources/bin/graff" 2>/dev/null &&
    codesign -dv "$APP/Contents/Resources/bin/graff" 2>&1 | grep -q "Authority=Developer ID Application" ||
    codesign --force --options runtime --timestamp ${KEYCHAIN_ARGS[@]+"${KEYCHAIN_ARGS[@]}"} --sign "$CODESIGN_IDENTITY" "$APP/Contents/Resources/bin/graff"
  # codedb likewise: keep a Developer ID signature, else sign it ourselves so
  # the bundle notarizes.
  codesign --verify --strict "$APP/Contents/Resources/bin/codedb" 2>/dev/null &&
    codesign -dv "$APP/Contents/Resources/bin/codedb" 2>&1 | grep -q "Authority=Developer ID Application" ||
    codesign --force --options runtime --timestamp ${KEYCHAIN_ARGS[@]+"${KEYCHAIN_ARGS[@]}"} --sign "$CODESIGN_IDENTITY" "$APP/Contents/Resources/bin/codedb"
  # The entitlements let dictation reach the microphone, and dropped or
  # picked files from any folder stay readable, under the hardened runtime
  # (dist/macos/Harness.entitlements).
  codesign --force --options runtime --timestamp \
    --entitlements "$ROOT/dist/macos/Harness.entitlements" ${KEYCHAIN_ARGS[@]+"${KEYCHAIN_ARGS[@]}"} --sign "$CODESIGN_IDENTITY" "$APP/Contents/Resources/bin/harness-github-runners"
  codesign --force --options runtime --timestamp \
    --entitlements "$ROOT/dist/macos/Harness.entitlements" ${KEYCHAIN_ARGS[@]+"${KEYCHAIN_ARGS[@]}"} --sign "$CODESIGN_IDENTITY" "$APP/Contents/MacOS/harness-nano"
  codesign --force --options runtime --timestamp \
    --entitlements "$ROOT/dist/macos/Harness.entitlements" ${KEYCHAIN_ARGS[@]+"${KEYCHAIN_ARGS[@]}"} --sign "$CODESIGN_IDENTITY" "$APP/Contents/MacOS/harness"
  codesign --force --options runtime --timestamp \
    --entitlements "$ROOT/dist/macos/Harness.entitlements" ${KEYCHAIN_ARGS[@]+"${KEYCHAIN_ARGS[@]}"} --sign "$CODESIGN_IDENTITY" "$APP"
else
  # Ad-hoc signature so the app launches on Apple silicon (Gatekeeper still
  # requires right-click → Open on first launch without notarization).
  codesign --deep --force --entitlements "$ROOT/dist/macos/Harness.entitlements" --sign - "$APP"
fi

# ADR 0008: Local live-bundle smoke gate before notarization/upload. Launch the
# signed app binary against an isolated temporary HOME for 3 seconds and assert
# that it stays alive (catching both startup crashes and self-update exit loops).
if [[ "${CI:-}" != "true" && "${SKIP_SMOKE_LAUNCH:-0}" != "1" ]]; then
  SMOKE_HOME="$(mktemp -d)"
  echo "running 3s live smoke check on $APP/Contents/MacOS/harness-nano..."
  HOME="$SMOKE_HOME" HARNESS_IPC_PORT=49877 "$APP/Contents/MacOS/harness-nano" >/dev/null 2>&1 &
  SMOKE_PID=$!
  sleep 3
  if ! kill -0 "$SMOKE_PID" 2>/dev/null; then
    rm -rf "$SMOKE_HOME"
    echo "error: $APP/Contents/MacOS/harness-nano exited or crashed within 3s of launch" >&2
    exit 1
  fi
  kill "$SMOKE_PID" 2>/dev/null || true
  wait "$SMOKE_PID" 2>/dev/null || true
  pkill -f "$SMOKE_HOME" 2>/dev/null || true
  rm -rf "$SMOKE_HOME"
  echo "live smoke check passed: $APP/Contents/MacOS/harness-nano stayed up cleanly."
fi

# notarize <path>: submit to Apple and wait for the verdict. A rejection may
# still exit 0 depending on the notarytool version — the `stapler staple` that
# follows each call has no ticket to attach then, and fails the build for us.
NOTARY_AUTH=()
if [[ -n "${NOTARY_KEY_PATH:-}" && -n "${NOTARY_KEY_ID:-}" && -n "${NOTARY_ISSUER_ID:-}" ]]; then
  NOTARY_AUTH=(--key "$NOTARY_KEY_PATH" --key-id "$NOTARY_KEY_ID" --issuer "$NOTARY_ISSUER_ID")
elif [[ -n "${NOTARYTOOL_PROFILE:-}" ]]; then
  NOTARY_AUTH=(--keychain-profile "$NOTARYTOOL_PROFILE")
fi
notarize() {
  xcrun notarytool submit "$1" "${NOTARY_AUTH[@]}" --wait
}
NOTARIZE=false
[[ ${#NOTARY_AUTH[@]} -gt 0 ]] && NOTARIZE=true
if $NOTARIZE && [[ -z "${CODESIGN_IDENTITY:-}" ]]; then
  echo "notarization requires CODESIGN_IDENTITY (Developer ID Application)" >&2
  exit 1
fi

if $NOTARIZE; then
  # Staple the bundle BEFORE tarring it: the auto-updater swaps the .app with
  # no dmg involved, so the tarball copy must carry its own ticket to pass
  # Gatekeeper offline.
  ZIP="$OUT_DIR/harness-notarize.zip"
  ditto -c -k --keepParent "$APP" "$ZIP"
  notarize "$ZIP"
  rm -f "$ZIP"
  xcrun stapler staple "$APP"
fi

# The auto-updater artifact. COPYFILE_DISABLE keeps macOS tar from adding
# AppleDouble `._Harness.app` entries (extended attributes) beside the bundle.
COPYFILE_DISABLE=1 tar -czf "$APP_TARBALL" -C "$OUT_DIR" Harness.app
echo "packaged: $APP_TARBALL"

# The dmg presents the classic drag-into-Applications layout over the
# Codegraff workshop artwork (committed renders from scripts/dmg-background.swift).
# dmgbuild writes the .DS_Store (background, icon view, icon positions)
# directly — no Finder scripting, so it also works on headless CI runners.
PY_BIN=python3
if ! python3 -c 'import dmgbuild' 2>/dev/null &&
  ! python3 -m pip install --quiet --user dmgbuild 2>/dev/null &&
  ! python3 -m pip install --quiet --user --break-system-packages dmgbuild 2>/dev/null; then
  # An active virtualenv refuses --user installs; use a throwaway venv.
  python3 -m venv "$OUT_DIR/dmgbuild-venv"
  "$OUT_DIR/dmgbuild-venv/bin/pip" install --quiet dmgbuild
  PY_BIN="$OUT_DIR/dmgbuild-venv/bin/python"
fi

# Pair the 1x/2x background renders into a hidpi tiff so the artwork stays
# crisp on retina displays.
BG_TIFF="$OUT_DIR/dmg-background.tiff"
tiffutil -cathidpicheck "$ROOT/dist/macos/dmg-background.png" \
  "$ROOT/dist/macos/dmg-background@2x.png" -out "$BG_TIFF" >/dev/null 2>&1

APP="$APP" DMG="$DMG" BG_TIFF="$BG_TIFF" "$PY_BIN" - <<'PY'
import os
import dmgbuild

app = os.environ["APP"]
dmgbuild.build_dmg(
    filename=os.environ["DMG"],
    volume_name="CodeGraff",
    settings={
        "format": "UDZO",
        "files": [app],
        "symlinks": {"Applications": "/Applications"},
        "icon": os.path.join(app, "Contents/Resources/harness.icns"),
        "background": os.environ["BG_TIFF"],
        "show_status_bar": False,
        "show_tab_view": False,
        "show_toolbar": False,
        "show_pathbar": False,
        "show_sidebar": False,
        "default_view": "icon-view",
        # Window and icon geometry must match scripts/dmg-background.swift.
        "window_rect": ((200, 120), (660, 400)),
        "icon_size": 104,
        "text_size": 12,
        "icon_locations": {"Harness.app": (165, 195), "Applications": (495, 195)},
    },
)
PY
rm -f "$BG_TIFF"
if [[ -n "${CODESIGN_IDENTITY:-}" ]]; then
  # Gatekeeper assesses the dmg's own signature too, not just the app inside.
  codesign --force --timestamp ${KEYCHAIN_ARGS[@]+"${KEYCHAIN_ARGS[@]}"} --sign "$CODESIGN_IDENTITY" "$DMG"
fi
if $NOTARIZE; then
  notarize "$DMG"
  xcrun stapler staple "$DMG"
fi
echo "packaged: $DMG"
