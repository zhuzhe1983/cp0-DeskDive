#!/bin/bash
set -euo pipefail

# Build a CardputerZero App Store compliant non-root arm64 .deb package for DeskDive.
# Includes:
#   - /usr/bin/deskdive (native Rust AArch64 binary with Wayland + X11 support)
#   - /usr/share/APPLaunch/applications/deskdive.desktop
#   - /usr/share/APPLaunch/bin/deskdive-gui
#   - /usr/share/APPLaunch/apps/deskdive/*.py (320x170 framebuffer GUI + guided LLM key setup)
#   - /usr/share/APPLaunch/share/images/deskdive.png (256x256 icon)
#   - /usr/share/doc/deskdive/** (MIT/Apache-2.0 licenses, NOTICE, third-party licenses, example config)

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
PKG="deskdive"
VER="$(python3 -c "import json; print(json.load(open('$ROOT/app-builder.json'))['version'])")"
ARCH="arm64"
STAGE="$ROOT/build/deb-stage"
OUT_DIR="$ROOT/dist"
DEB="$OUT_DIR/${PKG}_${VER}_${ARCH}.deb"
RUST_BIN="$ROOT/target/aarch64-unknown-linux-gnu/release/deskdive"

if [ "${SKIP_CARGO_BUILD:-0}" != "1" ] || [ ! -x "$RUST_BIN" ]; then
    echo "[1/3] Building AArch64 release binary (deskdive --features wayland)..."
    (
        cd "$ROOT"
        CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER=aarch64-unknown-linux-gnu-gcc \
        CC_aarch64_unknown_linux_gnu=aarch64-unknown-linux-gnu-gcc \
        cargo build --release --target aarch64-unknown-linux-gnu --features wayland
    )
fi

echo "[2/3] Staging Debian package tree..."
rm -rf "$STAGE"
mkdir -p \
    "$STAGE/DEBIAN" \
    "$STAGE/usr/bin" \
    "$STAGE/usr/share/APPLaunch/applications" \
    "$STAGE/usr/share/APPLaunch/bin" \
    "$STAGE/usr/share/APPLaunch/apps/$PKG" \
    "$STAGE/usr/share/APPLaunch/share/images" \
    "$STAGE/usr/share/doc/$PKG/THIRD_PARTY_LICENSES" \
    "$OUT_DIR"

install -m 0755 "$RUST_BIN" "$STAGE/usr/bin/deskdive"
if command -v aarch64-unknown-linux-gnu-strip >/dev/null 2>&1; then
    aarch64-unknown-linux-gnu-strip "$STAGE/usr/bin/deskdive"
elif command -v aarch64-linux-gnu-strip >/dev/null 2>&1; then
    aarch64-linux-gnu-strip "$STAGE/usr/bin/deskdive"
fi

install -m 0644 "$ROOT/applications/${PKG}.desktop" "$STAGE/usr/share/APPLaunch/applications/${PKG}.desktop"
install -m 0755 "$ROOT/bin/${PKG}-gui" "$STAGE/usr/share/APPLaunch/bin/${PKG}-gui"
for f in i18n.py config_store.py qrcode_gen.py keymap.py web_setup.py ui_theme.py app.py; do
    install -m 0755 "$ROOT/cp0-gui/$f" "$STAGE/usr/share/APPLaunch/apps/$PKG/$f"
done
install -m 0644 "$ROOT/share/images/${PKG}.png" "$STAGE/usr/share/APPLaunch/share/images/${PKG}.png"

# Licenses, attribution, and example routing config
cat > "$STAGE/usr/share/doc/$PKG/copyright" <<'EOF'
Format: https://www.debian.org/doc/packaging-manuals/copyright-format/1.0/
Upstream-Name: DeskDive
Upstream-Contact: https://github.com/lymvista/DeskDive
Source: https://github.com/zhuzhe1983/cp0-DeskDive

Files: *
Copyright: DeskDive Contributors (https://github.com/lymvista/DeskDive)
           CardputerZero GUI & Packaging: Zhu Zhe <1917345+zhuzhe1983@users.noreply.github.com>
License: MIT OR Apache-2.0

See /usr/share/doc/deskdive/LICENSE-MIT, /usr/share/doc/deskdive/LICENSE-APACHE,
/usr/share/doc/deskdive/NOTICE, and /usr/share/doc/deskdive/THIRD_PARTY_LICENSES/.
EOF
install -m 0644 "$ROOT/LICENSE-MIT" "$STAGE/usr/share/doc/$PKG/LICENSE-MIT"
install -m 0644 "$ROOT/LICENSE-APACHE" "$STAGE/usr/share/doc/$PKG/LICENSE-APACHE"
install -m 0644 "$ROOT/NOTICE" "$STAGE/usr/share/doc/$PKG/NOTICE"
install -m 0644 "$ROOT/README.md" "$STAGE/usr/share/doc/$PKG/README.md"
install -m 0644 "$ROOT/deskdive.example.toml" "$STAGE/usr/share/doc/$PKG/deskdive.example.toml"
for lf in "$ROOT"/THIRD_PARTY_LICENSES/*; do
    [ -f "$lf" ] && install -m 0644 "$lf" "$STAGE/usr/share/doc/$PKG/THIRD_PARTY_LICENSES/$(basename "$lf")"
done

INSTALLED_KB="$(du -sk "$STAGE/usr" | awk '{print $1}')"

cat > "$STAGE/DEBIAN/control" <<EOF
Package: ${PKG}
Version: ${VER}
Architecture: ${ARCH}
Maintainer: Zhu Zhe <1917345+zhuzhe1983@users.noreply.github.com>
Installed-Size: ${INSTALLED_KB}
Section: APPLaunch
Priority: optional
Depends: python3, python3-pil, python3-numpy, python3-evdev, fonts-dejavu-core, fonts-noto-cjk
Recommends: alsa-utils, grim
Homepage: https://github.com/zhuzhe1983/cp0-DeskDive
Description: Native Rust AI desktop control agent with guided LLM setup for CardputerZero
 DeskDive is a lightweight native Rust voice and vision desktop control agent
 with MCP stdio server support, adapted for CardputerZero with a 320x170
 framebuffer GUI that guides users through configuring LLM API keys (DeepSeek,
 Gemini Live, OpenAI, Anthropic, Ollama, or custom OpenAI-compatible gateways)
 via QR code LAN web paste or the built-in CardputerZero keyboard.
EOF

echo "[3/3] Packing $DEB ..."
dpkg-deb --root-owner-group -Zxz -b "$STAGE" "$DEB"
ls -lh "$DEB"
shasum -a 256 "$DEB" "$STAGE/usr/bin/deskdive"
