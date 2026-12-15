#!/usr/bin/env bash
set -euo pipefail

# Isolated nested KDE Plasma Desktop for Waydeck (Moonlight).
# - Runs KWin Wayland nested inside Waydeck's headless compositor ($WAYLAND_DISPLAY).
# - Uses its own Wayland socket (wayland-waydeck-kde) and isolated D-Bus bus.
# - Isolates KDE desktop config files (kwinrc / plasmashellrc / appletsrc / globals) from host.
# - Breaks the isolated D-Bus `plasma_waitforname` deadlock so `plasmashell` comes up immediately.
# - Keeps $HOME, Steam, Lutris, Wine/Proton prefixes, and game saves 100% shared!
# - Inherits Waydeck's bwrap physical-gamepad masking and PipeWire sink isolation.

# Strip host desktop shell overrides (e.g. Niri + dms-plasma-shell PlasmaShim)
# so real Plasma QML (`ContainmentItem`, Desktop.qml) loads cleanly from /usr/lib/qt6/qml.
unset QML_IMPORT_PATH QML2_IMPORT_PATH DMS_SHELL_DIR NIRI_SOCKET HYPRLAND_INSTANCE_SIGNATURE SWAYSOCK I3SOCK

PARENT_WL="${WAYLAND_DISPLAY:-}"
if [[ -z "$PARENT_WL" ]]; then
  echo "ERROR: WAYLAND_DISPLAY is not set; launch from Waydeck compositor mode." >&2
  exit 1
fi

STATE_DIR="${XDG_STATE_HOME:-$HOME/.local/state}/waydeck"
KDE_CFG_DIR="$STATE_DIR/kde-config"
mkdir -p "$KDE_CFG_DIR"

# Build a writable directory overlay for ~/.config so Qt's atomic QSaveFile renames
# (`rename(kwinrc.XXXXXX, kwinrc)`, `plasma-org.kde.plasma.desktop-appletsrc`, etc.)
# succeed without `EBUSY / Disk full?` errors, while keeping all non-KDE app configs
# (Steam, Lutris, fontconfig, etc.) symlinked and shared with host ~/.config.
KDE_XDG_DIR="$STATE_DIR/kde-xdg-config"
mkdir -p "$KDE_XDG_DIR"

KDE_ISOLATED_FILES=(
  kwinrc
  plasmashellrc
  plasma-org.kde.plasma.desktop-appletsrc
  kdeglobals
  kglobalshortcutsrc
  kwinoutputconfig.json
  ksplashrc
)

# Symlink all non-KDE entries from host ~/.config into the writable overlay.
for entry in "$HOME/.config"/* "$HOME/.config"/.[!.]*; do
  [[ -e "$entry" || -L "$entry" ]] || continue
  base="$(basename "$entry")"
  is_kde=false
  for kf in "${KDE_ISOLATED_FILES[@]}"; do
    if [[ "$base" == "$kf" ]]; then
      is_kde=true
      break
    fi
  done
  if [[ "$is_kde" == false && ! -e "$KDE_XDG_DIR/$base" && ! -L "$KDE_XDG_DIR/$base" ]]; then
    ln -s "$entry" "$KDE_XDG_DIR/$base"
  fi
done

# Seed minimal writable KDE config files once (never touches host ~/.config/*).
if [[ ! -s "$KDE_XDG_DIR/kdeglobals" ]]; then
  cat > "$KDE_XDG_DIR/kdeglobals" <<'EOF'
[General]
ColorScheme=BreezeDark

[KDE]
SingleClick=false
EOF
fi

if [[ ! -s "$KDE_XDG_DIR/kwinrc" ]]; then
  cat > "$KDE_XDG_DIR/kwinrc" <<'EOF'
[Compositing]
Backend=OpenGL
Enabled=true

[Plugins]
blurEnabled=false
kscreenEnabled=false
EOF
fi

if [[ ! -s "$KDE_XDG_DIR/ksplashrc" ]]; then
  cat > "$KDE_XDG_DIR/ksplashrc" <<'EOF'
[KSplash]
Engine=none
Theme=None
EOF
fi

# Remove any leftover 0-byte appletsrc from previous single-file bind runs so plasmashell
# runs its default layout script and creates the taskbar panel & application launcher.
if [[ -f "$KDE_XDG_DIR/plasma-org.kde.plasma.desktop-appletsrc" && ! -s "$KDE_XDG_DIR/plasma-org.kde.plasma.desktop-appletsrc" ]]; then
  rm -f "$KDE_XDG_DIR/plasma-org.kde.plasma.desktop-appletsrc"
fi

# Break the classic isolated-DBus KDE deadlock where `plasmashell` asks for
# `org.freedesktop.Notifications` and dbus-daemon spawns `plasma_waitforname`,
# which blocks forever waiting for `plasmashell` itself to register the name.
# Use `/bin/false` so dbus-daemon fails activation immediately (1ms) instead of
# waiting `service_start_timeout=120000ms` as happens with `/bin/true`.
NOTIF_SVC="$STATE_DIR/org.kde.plasma.Notifications.service"
cat > "$NOTIF_SVC" <<'EOF'
[D-BUS Service]
Name=org.freedesktop.Notifications
Exec=/bin/false
EOF

# Match active Moonlight session resolution if Web UI status is reachable.
WIDTH="${WAYDECK_KDE_WIDTH:-2560}"
HEIGHT="${WAYDECK_KDE_HEIGHT:-1664}"
if command -v python3 >/dev/null 2>&1 && command -v curl >/dev/null 2>&1; then
  RES="$(curl -fsS --max-time 1 "http://127.0.0.1:${WAYDECK_WEB_PORT:-47990}/api/status" 2>/dev/null | python3 -c '
import json, sys
try:
    d = json.load(sys.stdin)
    s = d.get("active_session")
    if s and s.get("width") and s.get("height"):
        print(s["width"], s["height"])
    else:
        c = d.get("config", {})
        print(c.get("default_width", 2560), c.get("default_height", 1664))
except Exception:
    pass
' 2>/dev/null || true)"
  if [[ -n "$RES" ]]; then
    read -r WIDTH HEIGHT <<< "$RES"
  fi
fi

# Inner session script executed inside nested KWin once its Wayland + XWayland sockets are ready.
INNER_SCRIPT="$STATE_DIR/kde-inner-session.sh"
cat > "$INNER_SCRIPT" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail

unset QML_IMPORT_PATH QML2_IMPORT_PATH DMS_SHELL_DIR NIRI_SOCKET HYPRLAND_INSTANCE_SIGNATURE SWAYSOCK I3SOCK

export XDG_CURRENT_DESKTOP=KDE
export XDG_SESSION_TYPE=wayland
export XDG_SESSION_DESKTOP=KDE
export DESKTOP_SESSION=plasma
export KDE_FULL_SESSION=true
export KDE_SESSION_VERSION=6
export QT_QPA_PLATFORM=wayland
export GDK_BACKEND=wayland,x11
export SDL_VIDEODRIVER=wayland,x11
export SDL_AUDIODRIVER=pulseaudio

# Do not launch host desktop autostart items; start only the Plasma shell (panel, menu, wallpaper).
if command -v kbuildsycoca6 >/dev/null 2>&1; then
  kbuildsycoca6 --noincremental >/dev/null 2>&1 || true
fi

exec plasmashell --no-respawn
EOF
chmod +x "$INNER_SCRIPT"

NESTED_SOCKET="wayland-waydeck-kde"
RUNTIME_DIR="${XDG_RUNTIME_DIR:-/run/user/$(id -u)}"
rm -f "$RUNTIME_DIR/$NESTED_SOCKET" "$RUNTIME_DIR/$NESTED_SOCKET.lock"

# Use a dedicated XDG_CONFIG_HOME directory where KDE desktop config files are real
# writable files (so Qt's atomic QSaveFile renames succeed without `EBUSY / Disk full?`
# errors and host ~/.config/* is never touched), while all non-KDE entries are symlinked
# to the real $HOME/.config/* (no bind-mount over $HOME/.config, so zero symlink loops!).
export XDG_CONFIG_HOME="$KDE_XDG_DIR"
# Force KWin 6's nested Wayland backend to composite wallpaper + panel + windows + cursor
# into a SINGLE primary framebuffer instead of splitting them across multiple wl_subsurface
# overlay/cursor planes (which would otherwise flicker between wallpaper, panel, and cursor
# on a single-plane direct-scanout compositor).
export KWIN_USE_OVERLAYS=0
export KWIN_FORCE_SW_CURSOR=1
export KWIN_DRM_NO_DIRECT_SCANOUT=1
BWRAP_ARGS=(--dev-bind / / --tmpfs /tmp/.X11-unix)
if [[ -f /usr/share/dbus-1/services/org.kde.plasma.Notifications.service ]]; then
  BWRAP_ARGS+=(--ro-bind "$NOTIF_SVC" /usr/share/dbus-1/services/org.kde.plasma.Notifications.service)
fi

echo "Starting isolated nested KDE Plasma (${WIDTH}x${HEIGHT}) inside ${PARENT_WL} -> ${NESTED_SOCKET}"
echo "  KDE config dir : $KDE_XDG_DIR"
echo "  Game saves     : shared from $HOME"
echo "  Audio sink     : ${PULSE_SINK:-waydeck-sink}"

if bwrap --dev-bind / / true >/dev/null 2>&1; then
  exec bwrap "${BWRAP_ARGS[@]}" -- \
    dbus-run-session -- \
    kwin_wayland \
      --wayland-display "$PARENT_WL" \
      --socket "$NESTED_SOCKET" \
      --xwayland \
      --width "$WIDTH" \
      --height "$HEIGHT" \
      --no-lockscreen \
      --exit-with-session "$INNER_SCRIPT"
else
  echo "  NOTE: outer bwrap active; running kwin_wayland directly"
  exec kwin_wayland \
    --wayland-display "$PARENT_WL" \
    --socket "$NESTED_SOCKET" \
    --xwayland \
    --width "$WIDTH" \
    --height "$HEIGHT" \
    --no-lockscreen \
    --exit-with-session "$INNER_SCRIPT"
fi
