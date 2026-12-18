#!/usr/bin/env bash
# Package OpenRustBot macOS .app bundle + standalone CLI tarball for Apple Silicon.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
VERSION="${VERSION:-0.1.0-alpha}"
ARCH="$(uname -m)"
DIST="$ROOT/dist"
APP_DIR="$DIST/OpenRustBot.app"
SERVER_BIN="${OPENRUSTBOT_SERVER_BIN:-$ROOT/target/release/openrustbot}"
DESKTOP_BIN="${OPENRUSTBOT_DESKTOP_BIN:-$ROOT/target/release/openmausbot-desktop}"

if [[ ! -x "$SERVER_BIN" || ! -x "$DESKTOP_BIN" ]]; then
  echo "[package] Building release binaries..."
  (cd "$ROOT" && cargo build --release --locked --bin openrustbot --bin openmausbot-desktop)
fi

rm -rf "$DIST"
mkdir -p "$APP_DIR/Contents/MacOS" "$APP_DIR/Contents/Resources"

cp "$SERVER_BIN" "$APP_DIR/Contents/MacOS/openrustbot-server"
cp "$DESKTOP_BIN" "$APP_DIR/Contents/MacOS/openmausbot-desktop"
chmod +x "$APP_DIR/Contents/MacOS/openrustbot-server" "$APP_DIR/Contents/MacOS/openmausbot-desktop"
if [[ -f "$ROOT/docs/assets/AppIcon.icns" ]]; then
  cp "$ROOT/docs/assets/AppIcon.icns" "$APP_DIR/Contents/Resources/AppIcon.icns"
fi

cat > "$APP_DIR/Contents/MacOS/OpenRustBot" <<'SH'
#!/usr/bin/env bash
set -euo pipefail
MACOS_DIR="$(cd "$(dirname "$0")" && pwd)"
DATA_DIR="${OMB_DATA_DIR:-$HOME/Library/Application Support/OpenRustBot}"
PORT="${PORT:-18420}"
mkdir -p "$DATA_DIR"

if [[ ! -f "$DATA_DIR/config.json" ]]; then
  CLAUDE_CLI="$(command -v claude || echo "$HOME/.local/bin/claude")"
  cat > "$DATA_DIR/config.json" <<JSON
{
  "language": "en",
  "instances": {
    "claude": {
      "driver": "claudeAgent",
      "config": { "cli": "$CLAUDE_CLI" }
    }
  }
}
JSON
fi

export OMB_DATA_DIR="$DATA_DIR"
export OMB_ALLOW_REAL_ENGINE="${OMB_ALLOW_REAL_ENGINE:-1}"
export LANG="en_US.UTF-8"
export PORT

"$MACOS_DIR/openrustbot-server" > "$DATA_DIR/server.log" 2>&1 &
SERVER_PID=$!
trap 'kill "$SERVER_PID" 2>/dev/null || true' EXIT INT TERM

for _ in $(seq 1 60); do
  if /usr/bin/curl -fsS "http://127.0.0.1:$PORT/api/health" >/dev/null 2>&1; then
    break
  fi
  sleep 0.2
done

OPENMAUSBOT_URL="http://127.0.0.1:$PORT" "$MACOS_DIR/openmausbot-desktop"
SH
chmod +x "$APP_DIR/Contents/MacOS/OpenRustBot"

cat > "$APP_DIR/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleName</key>
  <string>OpenRustBot</string>
  <key>CFBundleDisplayName</key>
  <string>OpenRustBot</string>
  <key>CFBundleIdentifier</key>
  <string>dev.drjun.openrustbot</string>
  <key>CFBundleVersion</key>
  <string>${VERSION}</string>
  <key>CFBundleShortVersionString</key>
  <string>${VERSION}</string>
  <key>CFBundleExecutable</key>
  <string>OpenRustBot</string>
  <key>CFBundleIconFile</key>
  <string>AppIcon</string>
  <key>CFBundlePackageType</key>
  <string>APPL</string>
  <key>LSMinimumSystemVersion</key>
  <string>13.0</string>
  <key>NSHighResolutionCapable</key>
  <true/>
</dict>
</plist>
PLIST

# Create distributable zip & standalone binary tarball
(cd "$DIST" && ditto -c -k --sequesterRsrc --keepParent OpenRustBot.app "OpenRustBot-${VERSION}-macos-${ARCH}.app.zip")
STAGE="$DIST/openrustbot-${VERSION}-macos-${ARCH}"
mkdir -p "$STAGE"
cp "$SERVER_BIN" "$STAGE/openrustbot"
cp "$DESKTOP_BIN" "$STAGE/openmausbot-desktop"
cp "$ROOT/LICENSE" "$STAGE/LICENSE"
(cd "$DIST" && tar -czf "openrustbot-${VERSION}-macos-${ARCH}.tar.gz" "openrustbot-${VERSION}-macos-${ARCH}")
rm -rf "$STAGE"

ls -lh "$DIST"
