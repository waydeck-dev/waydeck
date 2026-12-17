#!/usr/bin/env bash
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
STATE_DIR="${XDG_STATE_HOME:-$HOME/.local/state}/waydeck"
LOG_DIR="$STATE_DIR/logs"
LOG_FILE="$LOG_DIR/server.log"
PID_FILE="$STATE_DIR/server.pid"
BIN="$REPO_ROOT/target/release/waydeck-server"
WEB_PORT="${WAYDECK_WEB_PORT:-47990}"
ML_PORT="${WAYDECK_MOONLIGHT_PORT:-47989}"
MODE="${WAYDECK_MODE:-compositor}"
MAX_BACKUPS=5

mkdir -p "$LOG_DIR"

rotate_logs() {
  if [[ -f "$LOG_FILE" && -s "$LOG_FILE" ]]; then
    for ((i=MAX_BACKUPS; i>=2; i--)); do
      prev=$((i - 1))
      if [[ -f "$LOG_FILE.$prev" ]]; then
        mv -f "$LOG_FILE.$prev" "$LOG_FILE.$i"
      fi
    done
    mv -f "$LOG_FILE" "$LOG_FILE.1"
  fi
}

stop_server() {
  if [[ -f "$PID_FILE" ]]; then
    local pid
    pid="$(cat "$PID_FILE" 2>/dev/null || true)"
    if [[ -n "$pid" ]] && kill -0 "$pid" 2>/dev/null; then
      echo "Stopping waydeck-server (pid $pid)..."
      kill -TERM "$pid" 2>/dev/null || true
      for _ in $(seq 1 20); do
        if ! kill -0 "$pid" 2>/dev/null; then
          break
        fi
        sleep 0.1
      done
      if kill -0 "$pid" 2>/dev/null; then
        kill -KILL "$pid" 2>/dev/null || true
      fi
    fi
    rm -f "$PID_FILE"
  fi
  # Clean up any stray manually started instance holding our binary path
  pkill -TERM -x waydeck-server 2>/dev/null || true
  sleep 0.2
}

start_server() {
  if [[ ! -x "$BIN" ]]; then
    echo "Binary not found at $BIN. Build with: cargo build --release --bin waydeck-server" >&2
    exit 1
  fi
  stop_server
  rotate_logs

  export RUST_LOG="${RUST_LOG:-info}"
  setsid nohup "$BIN" run \
    --mode "$MODE" \
    --transport moonlight \
    --moonlight-port "$ML_PORT" \
    --web-bind "0.0.0.0:$WEB_PORT" \
    </dev/null >>"$LOG_FILE" 2>&1 &
  local pid=$!
  echo "$pid" > "$PID_FILE"

  for _ in $(seq 1 30); do
    if ! kill -0 "$pid" 2>/dev/null; then
      echo "waydeck-server exited early! Last log lines:" >&2
      tail -n 30 "$LOG_FILE" >&2 || true
      exit 1
    fi
    if curl -fsS "http://127.0.0.1:$WEB_PORT/api/status" >/dev/null 2>&1; then
      echo "waydeck-server running (pid=$pid)"
      echo "  Web UI : http://127.0.0.1:$WEB_PORT/"
      echo "  MCP    : http://127.0.0.1:$WEB_PORT/mcp"
      echo "  Log    : $LOG_FILE"
      return 0
    fi
    sleep 0.15
  done

  echo "waydeck-server started (pid=$pid), check logs at $LOG_FILE"
}

show_status() {
  if [[ -f "$PID_FILE" ]]; then
    local pid
    pid="$(cat "$PID_FILE" 2>/dev/null || true)"
    if [[ -n "$pid" ]] && kill -0 "$pid" 2>/dev/null; then
      echo "waydeck-server is running (pid=$pid)"
      curl -fsS "http://127.0.0.1:$WEB_PORT/api/status" || true
      echo ""
      return 0
    fi
  fi
  echo "waydeck-server is not running"
  return 1
}

cmd="${1:-restart}"
case "$cmd" in
  start|restart) start_server ;;
  stop) stop_server ;;
  status) show_status ;;
  logs) tail -n "${2:-80}" -f "$LOG_FILE" ;;
  *)
    echo "Usage: $0 {start|restart|stop|status|logs [lines]}" >&2
    exit 1
    ;;
esac
