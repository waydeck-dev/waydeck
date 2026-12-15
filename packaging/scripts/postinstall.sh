#!/bin/sh
cat <<'EOF'
Waydeck installed.
  Enable and start the user service:
    systemctl --user enable --now waydeck.service

  On upgrade, restart when idle:
    systemctl --user try-restart waydeck.service

  Web UI (Moonlight PIN pairing & app catalog):
    http://127.0.0.1:47990/

  Optional config files:
    ~/.config/waydeck/apps.toml  (template: /usr/share/waydeck/apps.example.toml)
    ~/.config/waydeck/env        (override RUST_LOG / WAYDECK options)
EOF
