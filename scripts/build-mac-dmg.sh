#!/usr/bin/env bash
set -euo pipefail

PROJECT_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
DIST_DIR="$PROJECT_ROOT/dist"
BUNDLE_DIR="$PROJECT_ROOT/target/release/bundle/osx"

APP_NAME="${APP_NAME:-GuardianCopy.app}"
DMG_NAME="${DMG_NAME:-GuardianCopy-mac.dmg}"
VOL_NAME="${VOL_NAME:-GuardianCopy Installer}"

echo "==> Project root: $PROJECT_ROOT"

if [[ "$OSTYPE" != "darwin"* ]]; then
  echo "Error: this script only runs on macOS."
  exit 1
fi

if ! command -v cargo >/dev/null 2>&1; then
  echo "Error: cargo not found. Install Rust toolchain first."
  exit 1
fi

if ! cargo bundle --version >/dev/null 2>&1; then
  echo "Error: cargo-bundle not found. Install with: cargo install cargo-bundle"
  exit 1
fi

echo "==> Building release app bundle (.app)"
cd "$PROJECT_ROOT"
# Exactly the dependencies in Cargo.lock.
cargo build --release --locked
cargo bundle --release

APP_PATH="$BUNDLE_DIR/$APP_NAME"
if [[ ! -d "$APP_PATH" ]]; then
  echo "Error: app bundle not found at $APP_PATH"
  exit 1
fi

# Without a developer certificate this only seals the bundle, so later changes to it are noticed.
codesign --force --sign - "$APP_PATH"
codesign --verify --strict "$APP_PATH"

mkdir -p "$DIST_DIR"
DMG_PATH="$DIST_DIR/$DMG_NAME"
rm -f "$DMG_PATH"

if command -v create-dmg >/dev/null 2>&1; then
  echo "==> Creating styled DMG with create-dmg: $DMG_PATH"
  create-dmg \
    --volname "$VOL_NAME" \
    --window-size 980 600 \
    --icon-size 120 \
    --icon "$APP_NAME" 240 260 \
    --hide-extension "$APP_NAME" \
    --app-drop-link 740 260 \
    "$DMG_PATH" \
    "$BUNDLE_DIR"
else
  echo "==> create-dmg not found, falling back to hdiutil"
  TMP_DMG="$DIST_DIR/.tmp_${DMG_NAME}"
  rm -f "$TMP_DMG"
  hdiutil create \
    -volname "$VOL_NAME" \
    -srcfolder "$BUNDLE_DIR" \
    -ov \
    -format UDZO \
    "$TMP_DMG"
  mv "$TMP_DMG" "$DMG_PATH"
fi

echo "==> Done"
echo "App: $APP_PATH"
echo "DMG: $DMG_PATH"
shasum -a 256 "$DMG_PATH"
