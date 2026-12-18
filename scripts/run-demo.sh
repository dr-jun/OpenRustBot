#!/usr/bin/env bash
# Launch OpenRustBot standalone pure-Rust backend + native GPU desktop GUI in one command.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
PORT="${PORT:-8080}"
DATA_DIR="${OMB_DATA_DIR:-$HOME/.openrustbot}"
SERVER_BIN="${OPENRUSTBOT_SERVER_BIN:-$ROOT/target/release/openrustbot}"
DESKTOP_BIN="${OPENRUSTBOT_DESKTOP_BIN:-$ROOT/target/release/openmausbot-desktop}"

if [[ ! -x "$SERVER_BIN" || ! -x "$DESKTOP_BIN" ]]; then
  echo "[openrustbot] Release binaries not found; building workspace..."
  (cd "$ROOT" && cargo build --release --locked --bin openrustbot --bin openmausbot-desktop)
fi

mkdir -p "$DATA_DIR"
if [[ ! -f "$DATA_DIR/config.json" ]]; then
  CLAUDE_CLI="$(command -v claude || echo "claude")"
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

echo "[openrustbot] Starting pure-Rust server on http://127.0.0.1:$PORT (data: $DATA_DIR)"
"$SERVER_BIN" > "$DATA_DIR/server.log" 2>&1 &
SERVER_PID=$!

cleanup() {
  if kill -0 "$SERVER_PID" 2>/dev/null; then
    kill "$SERVER_PID" 2>/dev/null || true
    wait "$SERVER_PID" 2>/dev/null || true
  fi
}
trap cleanup EXIT INT TERM

for _ in $(seq 1 60); do
  if curl -fsS "http://127.0.0.1:$PORT/api/health" >/dev/null 2>&1; then
    break
  fi
  sleep 0.25
done

echo "[openrustbot] Launching native iced GPU desktop client..."
OPENMAUSBOT_URL="http://127.0.0.1:$PORT" "$DESKTOP_BIN"
