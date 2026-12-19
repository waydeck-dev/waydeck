# smithay local patches

Base version: `smithay 0.7.0` (crates.io), MIT licensed.

## `src/xwayland/xwm/mod.rs`: report the focused client window in `_NET_ACTIVE_WINDOW`

Smithay's XWM updated the root `_NET_ACTIVE_WINDOW` property on `FocusIn`/`FocusOut`
with `n.event` (the window on which the event was selected, which is the root window
when focus change events are monitored from the root), instead of `n.window` (the
window that actually gained/lost focus).

As a result `_NET_ACTIVE_WINDOW` always pointed at the root window id (`0x40a`), and
Wine's `x11drv` — which validates the atom against its own window — logged repeated
`Ignoring old/mismatch _NET_ACTIVE_WINDOW ... expected 0x100c6/5600001` warnings and
eventually marked the window `WM_STATE 0x1 -> 0x3` (Iconic). Fullscreen D3D12 games
such as Cyberpunk 2077 treat themselves as unfocused/minimized and stop presenting
frames: the Moonlight stream freezes on the previous frame while audio keeps playing.
Windowed/borderless window management hid the symptom in some games (e.g. Phantom
Blade Zero kept running), so only exclusive-fullscreen 2077 reproduced it.

Fix:

- Add `active_window_from_input_focus()`: query `GetInputFocus` and map the focused
  window up through `QueryTree` to a managed client toplevel (0 when focus is
  `None`/`PointerRoot`).
- `FocusIn` / `FocusOut`: write that toplevel window id into the root
  `_NET_ACTIVE_WINDOW` property instead of `n.event` (which is only the root window
  id because focus events are monitored on the root).

`waydeck/Cargo.toml` redirects `smithay` to this directory with `[patch.crates-io]`.
Remove the patch after upgrading to an upstream release that fixes the same issue.
