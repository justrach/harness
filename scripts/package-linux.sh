#!/usr/bin/env bash
# Linux packaging: build the release binary and produce
#   target/package/harness-<version>-linux-<arch>.tar.gz
# containing the binary, the .desktop entry, and the icon, plus an install.sh
# that drops them into ~/.local (XDG) paths.
#
# Usage: scripts/package-linux.sh
# Env:   PROFILE=debug for a fast unoptimized package (CI smoke), release for an
#        optimized one without fat LTO; default dist (what ships).

set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
command -v cargo >/dev/null 2>&1 || PATH="$HOME/.cargo/bin:$PATH"
PROFILE="${PROFILE:-dist}"
ARCH="$(uname -m)"
VERSION="$(grep -m1 '^version' "$ROOT/Cargo.toml" | sed 's/.*"\(.*\)".*/\1/')"
OUT_DIR="$ROOT/target/package"
STAGE="$OUT_DIR/harness-$VERSION-linux-$ARCH"
TARBALL="$STAGE.tar.gz"

cd "$ROOT"
if [[ "$PROFILE" == "debug" ]]; then
  cargo build -p harness
  BIN="$ROOT/target/debug/harness"
else
  cargo build --profile "$PROFILE" -p harness
  BIN="$ROOT/target/$PROFILE/harness"
fi

rm -rf "$STAGE" "$TARBALL"
mkdir -p "$STAGE"
install -m 755 "$BIN" "$STAGE/harness"
(cd "$ROOT/apps/nano" && "$ROOT/scripts/heavy-build.sh" zig build -Doptimize=ReleaseSafe)
install -m 755 "$ROOT/apps/nano/zig-out/bin/harness-nano" "$STAGE/harness-nano"
install -m 644 "$ROOT/dist/harness.desktop" "$STAGE/harness.desktop"
install -m 644 "$ROOT/dist/harness.png" "$STAGE/harness.png"
mkdir -p "$STAGE/licenses/fonts"
cp "$ROOT/apps/nano/assets/fonts/licenses/"* "$STAGE/licenses/fonts/"
cp "$ROOT/LICENSE" "$ROOT/THIRD_PARTY_NOTICES.md" "$STAGE/"
cp "$ROOT/third_party/licenses/Zeron-MIT.txt" "$STAGE/licenses/"
cp "$ROOT/third_party/licenses/CodeGraff-LICENSE.txt" "$STAGE/licenses/"

cat >"$STAGE/install.sh" <<'INSTALL'
#!/usr/bin/env bash
# Install CodeGraff into ~/.local (no root needed).
set -euo pipefail
HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
install -Dm755 "$HERE/harness" "$HOME/.local/bin/harness"
install -Dm755 "$HERE/harness-nano" "$HOME/.local/bin/harness-nano"
install -Dm644 "$HERE/harness.desktop" "$HOME/.local/share/applications/harness.desktop"
install -Dm644 "$HERE/harness.png" "$HOME/.local/share/icons/hicolor/1024x1024/apps/harness.png"
command -v update-desktop-database >/dev/null 2>&1 \
  && update-desktop-database "$HOME/.local/share/applications" || true
echo "Installed. Make sure ~/.local/bin is on your PATH."
INSTALL
chmod 755 "$STAGE/install.sh"

tar -czf "$TARBALL" -C "$OUT_DIR" "$(basename "$STAGE")"
rm -rf "$STAGE"
echo "packaged: $TARBALL"
tar -tzf "$TARBALL"
