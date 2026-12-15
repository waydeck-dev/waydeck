#!/usr/bin/env bash
set -euo pipefail

# Isolated Steam Big Picture launcher for Waydeck (Moonlight).
# - If a host desktop Steam instance is already running on a different display,
#   launching `steam -gamepadui` normally forwards the command to the host Steam
#   and exits immediately with code 0 (leaving Moonlight on the standby screen).
# - This wrapper detects any Steam instance running on another display, cleanly
#   shuts it down (`steam -shutdown`), and launches Steam Big Picture directly
#   inside Waydeck's headless Wayland/XWayland session.

unset QML_IMPORT_PATH QML2_IMPORT_PATH DMS_SHELL_DIR NIRI_SOCKET HYPRLAND_INSTANCE_SIGNATURE SWAYSOCK I3SOCK

STEAM_PID_FILE="$HOME/.steam/steam.pid"
if [[ -f "$STEAM_PID_FILE" ]]; then
  OLD_PID="$(tr -cd '0-9' < "$STEAM_PID_FILE" 2>/dev/null || true)"
  if [[ -n "$OLD_PID" && -d "/proc/$OLD_PID" ]]; then
    OLD_WL="$(tr '\0' '\n' < "/proc/$OLD_PID/environ" 2>/dev/null | sed -n 's/^WAYLAND_DISPLAY=//p' | head -n 1 || true)"
    OLD_X11="$(tr '\0' '\n' < "/proc/$OLD_PID/environ" 2>/dev/null | sed -n 's/^DISPLAY=//p' | head -n 1 || true)"
    CUR_WL="${WAYLAND_DISPLAY:-}"
    CUR_X11="${DISPLAY:-}"
    if [[ "$OLD_WL" != "$CUR_WL" || ( -n "$CUR_X11" && "$OLD_X11" != "$CUR_X11" ) ]]; then
      echo "Existing Steam (pid=$OLD_PID, WAYLAND_DISPLAY=$OLD_WL, DISPLAY=$OLD_X11) is on host display; shutting it down to transfer to Waydeck ($CUR_WL / $CUR_X11)..."
      steam -shutdown >/dev/null 2>&1 || true
      for _ in $(seq 1 40); do
        if [[ ! -d "/proc/$OLD_PID" ]]; then
          break
        fi
        sleep 0.2
      done
      if [[ -d "/proc/$OLD_PID" ]]; then
        echo "Steam pid=$OLD_PID still alive after -shutdown; sending SIGTERM..."
        kill -TERM "$OLD_PID" 2>/dev/null || true
        for _ in $(seq 1 15); do
          if [[ ! -d "/proc/$OLD_PID" ]]; then
            break
          fi
          sleep 0.2
        done
      fi
    fi
  fi
fi

# Steam's Linux client / CEF UI runs via XWayland ($DISPLAY); ensure SDL games can still use wayland/x11.
export STEAM_FORCE_DESKTOPUI_SCALING="${STEAM_FORCE_DESKTOPUI_SCALING:-1}"
echo "Starting Steam Big Picture inside Waydeck (WAYLAND_DISPLAY=${WAYLAND_DISPLAY:-}, DISPLAY=${DISPLAY:-}, PULSE_SINK=${PULSE_SINK:-})"
exec steam -gamepadui
