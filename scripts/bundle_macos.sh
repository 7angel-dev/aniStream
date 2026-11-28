#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
APP_NAME="AniStream"
BUNDLE_DIR="${ROOT_DIR}/target/release/bundle/${APP_NAME}.app"
MACOS_DIR="${BUNDLE_DIR}/Contents/MacOS"
RESOURCES_DIR="${BUNDLE_DIR}/Contents/Resources"
BIN_PATH="${ROOT_DIR}/target/release/anistream-gui"

SKIP_BUILD=0
if [[ "${1:-}" == "--skip-build" ]]; then
  SKIP_BUILD=1
fi

cd "${ROOT_DIR}"

if [[ "${SKIP_BUILD}" -eq 0 ]]; then
  echo "Building anistream-gui in release mode..."
  cargo build --release -p anistream-gui
fi

if [[ ! -f "${BIN_PATH}" ]]; then
  echo "Release binary not found: ${BIN_PATH}" >&2
  exit 1
fi

rm -rf "${BUNDLE_DIR}"
mkdir -p "${MACOS_DIR}" "${RESOURCES_DIR}"

cp "${BIN_PATH}" "${MACOS_DIR}/anistream-gui"
chmod +x "${MACOS_DIR}/anistream-gui"

TMP_ICON_DIR="$(mktemp -d)"
trap 'rm -rf "${TMP_ICON_DIR}"' EXIT
ICONSET_DIR="${TMP_ICON_DIR}/AniStream.iconset"
python3 "${ROOT_DIR}/scripts/generate_icons.py" --iconset "${ICONSET_DIR}"
iconutil -c icns "${ICONSET_DIR}" -o "${RESOURCES_DIR}/AniStream.icns"

cat > "${BUNDLE_DIR}/Contents/Info.plist" <<'PLIST'
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleDevelopmentRegion</key>
    <string>en</string>
    <key>CFBundleDisplayName</key>
    <string>AniStream</string>
    <key>CFBundleExecutable</key>
    <string>anistream-gui</string>
    <key>CFBundleIconFile</key>
    <string>AniStream</string>
    <key>CFBundleIdentifier</key>
    <string>io.anistream.gui</string>
    <key>CFBundleInfoDictionaryVersion</key>
    <string>6.0</string>
    <key>CFBundleName</key>
    <string>AniStream</string>
    <key>CFBundlePackageType</key>
    <string>APPL</string>
    <key>CFBundleShortVersionString</key>
    <string>1.0.0</string>
    <key>CFBundleVersion</key>
    <string>1.0.0</string>
    <key>LSMinimumSystemVersion</key>
    <string>12.0</string>
    <key>NSHighResolutionCapable</key>
    <true/>
    <key>NSHumanReadableCopyright</key>
    <string>© 2026 7angel</string>
</dict>
</plist>
PLIST

echo "Created macOS application bundle at: ${BUNDLE_DIR}"
