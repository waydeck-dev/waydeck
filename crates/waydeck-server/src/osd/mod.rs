//! Client-agnostic stream OSD (floating toolbar + virtual keyboard).
//!
//! The OSD lives in server-side state shared between the Smithay compositor thread
//! (pointer/keyboard interception, hit-testing) and the session encode loop (config
//! commands, live stats, overlay frame pull). Its pixels are composited into the encoded
//! video by the Vulkan compute shader, so any Moonlight client sees and interacts with the
//! very same toolbar without any client-side changes.

pub mod keyboard;
pub mod layout;
mod render;

use std::sync::{Arc, Mutex};

pub use layout::{Dock, HitAction, NetQuality, OsdStats, Panel};
use layout::{
    LayoutParams, RectF, UiLayout, button_radius, clamp_free_center, compute_layout,
    hidden_dock_center, near_edge, revealed_center_for_dock, unit_scale,
};

/// Shared handle between compositor and session loop.
pub type OsdHandle = Arc<Mutex<OsdState>>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OsdAction {
    SetStrategy(&'static str),
    SetResolutionPreset(&'static str),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeyInject {
    pub evdev: u16,
    pub pressed: bool,
}

#[derive(Debug, Clone, Default)]
pub struct ButtonOutcome {
    /// Whether the event was consumed by the OSD and must NOT be forwarded to the game.
    pub consumed: bool,
    /// Key press/release events to inject into the wl_seat keyboard (virtual keyboard).
    pub keys: Vec<KeyInject>,
}

/// A dirty rectangle of the overlay canvas to upload into the encoder texture.
#[derive(Debug, Clone)]
pub struct OverlayFrame {
    pub rev: u64,
    /// Full overlay canvas size (compositor output resolution).
    pub width: u32,
    pub height: u32,
    /// Dirty sub-rectangle `[x, y, width, height]` in canvas pixels.
    pub dirty: [u32; 4],
    /// Premultiplied RGBA8 pixels of the dirty rectangle (`dirty[2] * dirty[3] * 4` bytes).
    pub pixels: Vec<u8>,
}

struct DragState {
    grab_dx: f32,
    grab_dy: f32,
    start_center: (f32, f32),
    moved: bool,
}

/// Pointer travel (in base units `u`) required before a press on the button becomes a drag.
/// Larger than a finger/mouse tap jitter so a tap never turns into a drag that drops the
/// docked state or fails to open the menu.
const DRAG_SLOP_FACTOR: f32 = 8.0;

pub struct OsdState {
    pub screen_w: f32,
    pub screen_h: f32,
    pub dock: Option<Dock>,
    /// Button center when revealed / floating (inside the screen).
    pub center: (f32, f32),
    pub revealed: bool,
    pub panel: Panel,
    pub shift_on: bool,
    /// Compact top-center live statistics HUD toggle (persists across sessions/panel closes).
    pub hud_enabled: bool,
    pub pressed_key: Option<usize>,
    pub hover: Option<HitAction>,
    pub stats: OsdStats,
    dragging: Option<DragState>,
    button_down: bool,
    commands: Vec<OsdAction>,
    rev: u64,
    rendered_rev: u64,
    last_content_bbox: Option<RectF>,
    canvas: Vec<u8>,
}

impl OsdState {
    pub fn new(screen_w: u32, screen_h: u32) -> Self {
        let w = screen_w.max(64) as f32;
        let h = screen_h.max(64) as f32;
        let u = unit_scale(h);
        let r = button_radius(u);
        let dock = Some(Dock::Right);
        let center = revealed_center_for_dock(dock.unwrap(), (w, h * 0.5), r, w, h, u);
        Self {
            screen_w: w,
            screen_h: h,
            dock,
            center,
            revealed: false,
            panel: Panel::Closed,
            shift_on: false,
            hud_enabled: false,
            pressed_key: None,
            hover: None,
            stats: OsdStats::default(),
            dragging: None,
            button_down: false,
            commands: Vec::new(),
            rev: 1,
            rendered_rev: 0,
            last_content_bbox: None,
            canvas: Vec::new(),
        }
    }

    fn bump(&mut self) {
        self.rev = self.rev.wrapping_add(1);
    }

    pub fn layout(&self) -> UiLayout {
        let params = LayoutParams {
            screen_w: self.screen_w,
            screen_h: self.screen_h,
            panel: self.panel,
            dock: self.dock,
            revealed: self.revealed,
            dragging: self.dragging.is_some(),
            center: self.center,
            strategy: self.stats.strategy,
            resolution_preset: self.stats.resolution_preset,
            shift_on: self.shift_on,
            hud_enabled: self.hud_enabled,
        };
        compute_layout(&params)
    }

    /// Rendered button center (takes hidden-dock offset into account).
    pub fn button_center(&self) -> (f32, f32) {
        self.layout().button_center
    }

    pub fn on_screen_resize(&mut self, width: u32, height: u32) {
        let nw = width.max(64) as f32;
        let nh = height.max(64) as f32;
        if (nw - self.screen_w).abs() < 0.5 && (nh - self.screen_h).abs() < 0.5 {
            return;
        }
        let sx = nw / self.screen_w.max(1.0);
        let sy = nh / self.screen_h.max(1.0);
        self.center = (self.center.0 * sx, self.center.1 * sy);
        self.screen_w = nw;
        self.screen_h = nh;
        let u = unit_scale(nh);
        let r = button_radius(u);
        self.center = clamp_free_center(self.center, r, nw, nh);
        self.settle_edge_dock();
        if self.dragging.is_some() {
            // Cancel an in-flight drag cleanly on output resize.
            self.dragging = None;
            self.button_down = false;
        }
        self.last_content_bbox = None;
        self.bump();
    }

    /// Normalizes dock state after an interaction collapses the UI. A button whose center is
    /// in an edge snap zone becomes docked (so it renders at the 50%-hidden translucent edge
    /// position) instead of staying fully visible just because a drag slightly missed the old
    /// snap radius; a docked button's center is clamped back to its edge anchor.
    fn settle_edge_dock(&mut self) {
        let u = unit_scale(self.screen_h);
        let r = button_radius(u);
        if let Some(dock) = self.dock {
            self.center =
                revealed_center_for_dock(dock, self.center, r, self.screen_w, self.screen_h, u);
            return;
        }
        if let Some(dock) = near_edge(self.center, r, self.screen_w, self.screen_h, u) {
            self.dock = Some(dock);
            self.center =
                revealed_center_for_dock(dock, self.center, r, self.screen_w, self.screen_h, u);
        } else {
            self.center = clamp_free_center(self.center, r, self.screen_w, self.screen_h);
        }
    }

    pub fn update_stats(&mut self, stats: OsdStats) {
        if self.stats == stats {
            return;
        }
        let changed_visible =
            self.panel != Panel::Closed || (self.hud_enabled && self.panel != Panel::Main);
        self.stats = stats;
        if changed_visible {
            self.bump();
        }
    }

    pub fn take_commands(&mut self) -> Vec<OsdAction> {
        std::mem::take(&mut self.commands)
    }

    pub fn close_panel(&mut self) {
        if self.panel == Panel::Closed && self.pressed_key.is_none() {
            return;
        }
        self.panel = Panel::Closed;
        self.pressed_key = None;
        self.dragging = None;
        self.button_down = false;
        // Closing always settles the button back into its docked (50% hidden + translucent)
        // form when it is at / near an edge, even if it was left as an edge-adjacent free
        // button by an earlier drag.
        self.settle_edge_dock();
        self.revealed = false;
        self.hover = None;
        self.bump();
    }

    /// True while the main menu or virtual keyboard is expanded. Used by the session loop
    /// to temporarily raise encoder quality for the OSD overlay.
    pub fn panel_open(&self) -> bool {
        self.panel != Panel::Closed
    }

    /// True when the OSD currently needs the software cursor to be visible even if the
    /// game holds a pointer lock (relative pointer mode).
    pub fn wants_cursor(&self, px: f32, py: f32) -> bool {
        if self.panel != Panel::Closed || self.dragging.is_some() || self.button_down {
            return true;
        }
        self.layout().button_contains(px, py)
    }

    /// True when pointer motion should be withheld from the game.
    pub fn consumes_motion(&self) -> bool {
        self.panel != Panel::Closed || self.dragging.is_some() || self.button_down
    }

    fn update_hover(&mut self, px: f32, py: f32) {
        let hit = self.layout().hit_test(px, py);
        if hit != self.hover {
            self.hover = hit;
            self.bump();
        }
    }

    /// Handles pointer motion (after `pointer_pos` has been updated). Returns `true` when the
    /// motion was consumed by the OSD and must not be forwarded to the game.
    pub fn pointer_move(&mut self, px: f32, py: f32) -> bool {
        if let Some((grab_dx, grab_dy, start_center, moved)) = self
            .dragging
            .as_ref()
            .map(|d| (d.grab_dx, d.grab_dy, d.start_center, d.moved))
        {
            let u = unit_scale(self.screen_h);
            let r = button_radius(u);
            let nc = (px - grab_dx, py - grab_dy);
            let now_moved = moved
                || ((nc.0 - start_center.0).powi(2) + (nc.1 - start_center.1).powi(2)).sqrt()
                    > DRAG_SLOP_FACTOR * u;
            if now_moved {
                if let Some(d) = self.dragging.as_mut() {
                    d.moved = true;
                }
                if self.panel != Panel::Closed {
                    self.panel = Panel::Closed;
                }
                self.center = clamp_free_center(nc, r, self.screen_w, self.screen_h);
                self.revealed = true;
                self.hover = Some(HitAction::Button);
                self.bump();
            }
            return true;
        }
        self.update_hover(px, py);
        self.consumes_motion()
    }

    pub fn pointer_wheel(&mut self, px: f32, py: f32) -> bool {
        if self.panel != Panel::Closed {
            return true;
        }
        self.layout().hit_test(px, py).is_some()
    }

    /// Handles a mouse button transition. `button`: 0 = left, 1 = right, 2 = middle.
    pub fn pointer_button(&mut self, button: u8, pressed: bool, px: f32, py: f32) -> ButtonOutcome {
        let mut out = ButtonOutcome::default();

        if !pressed {
            if button == 0 && self.button_down {
                self.button_down = false;
                out.consumed = true;
                self.handle_left_release(&mut out.keys);
            } else if self.button_down {
                out.consumed = true;
            }
            return out;
        }

        let layout = self.layout();
        let hit = layout.hit_test(px, py);

        if button != 0 {
            // Secondary buttons: only consumed while interacting with the OSD.
            if self.panel != Panel::Closed || self.dragging.is_some() {
                if self.panel != Panel::Closed {
                    self.close_panel();
                }
                out.consumed = true;
            } else if hit == Some(HitAction::Button) {
                out.consumed = true;
            }
            return out;
        }

        match hit {
            None => {
                if self.panel != Panel::Closed {
                    // Click outside menu/submenu: collapse and swallow the click.
                    self.close_panel();
                    self.button_down = true;
                    out.consumed = true;
                }
            }
            Some(HitAction::Button) => {
                out.consumed = true;
                self.button_down = true;
                let u = layout.u;
                let r = layout.button_r;
                if self.dock.is_some() && !self.revealed {
                    // Clicking / dragging a docked hidden button first slides it fully into view.
                    let rc = revealed_center_for_dock(
                        self.dock.unwrap(),
                        self.center,
                        r,
                        self.screen_w,
                        self.screen_h,
                        u,
                    );
                    self.center = rc;
                    self.revealed = true;
                }
                self.dragging = Some(DragState {
                    grab_dx: px - self.center.0,
                    grab_dy: py - self.center.1,
                    start_center: self.center,
                    moved: false,
                });
                self.bump();
            }
            Some(action) => {
                out.consumed = true;
                self.button_down = true;
                match action {
                    HitAction::Strategy(value) => {
                        self.stats.strategy = Some(value);
                        self.commands.push(OsdAction::SetStrategy(value));
                        self.hover = Some(action);
                        self.bump();
                    }
                    HitAction::Resolution(value) => {
                        self.stats.resolution_preset = Some(value);
                        self.commands.push(OsdAction::SetResolutionPreset(value));
                        self.hover = Some(action);
                        self.bump();
                    }
                    HitAction::OpenKeyboard => {
                        self.panel = Panel::Keyboard;
                        self.pressed_key = None;
                        self.hover = None;
                        self.bump();
                    }
                    HitAction::ToggleHud => {
                        self.hud_enabled = !self.hud_enabled;
                        self.hover = Some(action);
                        self.bump();
                    }
                    HitAction::Key(idx) => {
                        self.pressed_key = Some(idx);
                        out.keys = self.trigger_key(idx);
                        self.bump();
                    }
                    HitAction::None => {
                        // Click inside the panel body: consume, keep open.
                    }
                    HitAction::Button => {}
                }
            }
        }
        out
    }

    fn handle_left_release(&mut self, keys: &mut Vec<KeyInject>) {
        let _ = keys;
        if let Some(drag) = self.dragging.take() {
            let u = unit_scale(self.screen_h);
            let r = button_radius(u);
            if drag.moved {
                self.revealed = false;
                if let Some(dock) = near_edge(self.center, r, self.screen_w, self.screen_h, u) {
                    self.dock = Some(dock);
                    self.center = revealed_center_for_dock(
                        dock,
                        self.center,
                        r,
                        self.screen_w,
                        self.screen_h,
                        u,
                    );
                } else {
                    self.dock = None;
                }
                self.hover = None;
                self.bump();
            } else if self.panel != Panel::Closed {
                self.close_panel();
            } else {
                self.panel = Panel::Main;
                self.revealed = true;
                self.hover = Some(HitAction::Button);
                self.bump();
            }
            return;
        }
        if self.pressed_key.take().is_some() {
            self.bump();
        }
    }

    pub fn trigger_key(&mut self, idx: usize) -> Vec<KeyInject> {
        let keys = keyboard::flat_keys();
        let Some(key) = keys.get(idx).copied() else {
            return Vec::new();
        };
        match key.kind {
            keyboard::KeyKind::Shift => {
                self.shift_on = !self.shift_on;
                Vec::new()
            }
            _ => {
                let mut seq = Vec::with_capacity(4);
                let shift =
                    self.shift_on && key.kind == keyboard::KeyKind::Char && key.shifted.is_some();
                if shift {
                    seq.push(KeyInject {
                        evdev: keyboard::KEY_LEFTSHIFT_EVDEV,
                        pressed: true,
                    });
                }
                seq.push(KeyInject {
                    evdev: key.evdev,
                    pressed: true,
                });
                seq.push(KeyInject {
                    evdev: key.evdev,
                    pressed: false,
                });
                if shift {
                    seq.push(KeyInject {
                        evdev: keyboard::KEY_LEFTSHIFT_EVDEV,
                        pressed: false,
                    });
                }
                seq
            }
        }
    }

    /// Returns the next dirty overlay frame for the encoder, or `None` if nothing changed.
    pub fn next_overlay_frame(&mut self) -> Option<OverlayFrame> {
        if self.rendered_rev == self.rev && self.last_content_bbox.is_some() {
            return None;
        }
        let layout = self.layout();
        let w = self.screen_w.round() as u32;
        let h = self.screen_h.round() as u32;
        if w == 0 || h == 0 {
            return None;
        }
        let mut canvas = std::mem::take(&mut self.canvas);
        let old_bbox = self.last_content_bbox;
        render::render_frame(self, &layout, w, h, &mut canvas);
        let dirty_rect = match old_bbox {
            Some(prev) => prev.union(&layout.content_rect),
            None => RectF::new(0.0, 0.0, w as f32, h as f32),
        };
        let dirty = dirty_rect.intersect_clamped(w as f32, h as f32);
        let frame = dirty.map(|dirty| {
            let [dx, dy, dw, dh] = dirty;
            let mut pixels = Vec::with_capacity((dw * dh * 4) as usize);
            let stride = (w * 4) as usize;
            for row in dy..dy + dh {
                let start = row as usize * stride + (dx * 4) as usize;
                pixels.extend_from_slice(&canvas[start..start + (dw * 4) as usize]);
            }
            OverlayFrame {
                rev: self.rev,
                width: w,
                height: h,
                dirty,
                pixels,
            }
        });
        self.canvas = canvas;
        self.last_content_bbox = Some(layout.content_rect);
        self.rendered_rev = self.rev;
        frame
    }

    /// Clears transient interaction state (e.g. when the client releases all inputs).
    pub fn reset_inputs(&mut self) {
        self.dragging = None;
        self.button_down = false;
        self.pressed_key = None;
        self.panel = Panel::Closed;
        self.settle_edge_dock();
        self.revealed = false;
        self.hover = None;
        self.bump();
    }

    /// Force a full re-render on next frame (used after compositor/UI reset).
    pub fn invalidate(&mut self) {
        self.last_content_bbox = None;
        self.bump();
    }

    /// True when the OSD has visual changes that have not been rendered into an encoder
    /// frame yet (used to nudge static clients to repaint while the toolbar is being used).
    pub fn has_pending_frame(&self) -> bool {
        self.rendered_rev != self.rev || self.last_content_bbox.is_none()
    }

    /// Re-emit a full-canvas overlay frame with the same revision on the next pull. Required
    /// after an encoder is rebuilt (e.g. live resolution preset switch) so the new overlay
    /// texture starts with the current UI instead of waiting for the next UI change.
    pub fn request_full_frame(&mut self) {
        self.last_content_bbox = None;
        self.rendered_rev = 0;
    }

    #[allow(dead_code)]
    pub fn rendered_center_if_docked_hidden(&self) -> Option<(f32, f32)> {
        if self.dock.is_some() && !self.revealed && self.dragging.is_none() {
            let u = unit_scale(self.screen_h);
            let r = button_radius(u);
            Some(hidden_dock_center(
                self.dock.unwrap(),
                self.center,
                r,
                self.screen_w,
                self.screen_h,
            ))
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn new_osd() -> OsdState {
        OsdState::new(2560, 1664)
    }

    fn click_button(osd: &mut OsdState) -> ButtonOutcome {
        let (bx, by) = osd.button_center();
        let _ = osd.pointer_move(bx, by);
        let down = osd.pointer_button(0, true, bx, by);
        assert!(down.consumed);
        let up = osd.pointer_button(0, false, bx, by);
        assert!(up.consumed);
        let mut all = down;
        all.keys.extend(up.keys);
        all
    }

    #[test]
    fn default_state_is_docked_hidden_at_right_edge() {
        let osd = new_osd();
        let layout = osd.layout();
        assert_eq!(layout.button_center, (2560.0, 832.0));
        assert!((layout.button_alpha - 0.45).abs() < 1e-4);
        assert_eq!(layout.main_panel.is_none(), true);
        assert!(osd.rendered_center_if_docked_hidden().is_some());
    }

    #[test]
    fn click_docked_button_reveals_and_opens_main_menu() {
        let mut osd = new_osd();
        // Click inside the visible half of the docked button.
        let (dx, dy) = (2560.0 - 8.0, 832.0);
        let down = osd.pointer_button(0, true, dx, dy);
        assert!(down.consumed);
        let _ = osd.pointer_button(0, false, dx, dy);
        assert_eq!(osd.panel, Panel::Main);
        assert!(osd.revealed);
        let layout = osd.layout();
        assert!(layout.main_panel.is_some());
        // Revealed button is fully inside the screen.
        assert!(layout.button_center.0 + layout.button_r <= 2560.0);
        assert!(layout.button_alpha > 0.99);
    }

    #[test]
    fn clicking_outside_menu_collapses_and_retracts() {
        let mut osd = new_osd();
        click_button(&mut osd);
        assert_eq!(osd.panel, Panel::Main);
        // Click somewhere far from the panel and button.
        let (px, py) = (200.0, 200.0);
        let down = osd.pointer_button(0, true, px, py);
        assert!(
            down.consumed,
            "outside click must be swallowed while menu open"
        );
        let up = osd.pointer_button(0, false, px, py);
        assert!(up.consumed);
        assert_eq!(osd.panel, Panel::Closed);
        assert!(!osd.revealed);
        let layout = osd.layout();
        assert!(
            (layout.button_alpha - 0.45).abs() < 1e-4,
            "docked button retracts to semi-transparent"
        );
        assert_eq!(layout.button_center, (2560.0, 832.0));
    }

    #[test]
    fn drag_moves_button_and_docks_near_edges() {
        let mut osd = new_osd();
        // Grab the docked button, drag to the middle, release -> free floating.
        let down = osd.pointer_button(0, true, 2550.0, 832.0);
        assert!(down.consumed);
        assert!(osd.pointer_move(1500.0, 700.0));
        assert!(osd.pointer_button(0, false, 1500.0, 700.0).consumed);
        assert_eq!(osd.panel, Panel::Closed);
        assert!(osd.dock.is_none());
        let layout = osd.layout();
        assert!((layout.button_alpha - 1.0).abs() < 1e-4);
        let c = layout.button_center;
        assert!(c.0 > 200.0 && c.0 < 2400.0);

        // Drag again and release near the left edge -> docked hidden at left edge.
        let _ = osd.pointer_button(0, true, c.0, c.1);
        let _ = osd.pointer_move(6.0, 800.0);
        let _ = osd.pointer_button(0, false, 6.0, 800.0);
        assert_eq!(osd.dock, Some(Dock::Left));
        assert!(!osd.revealed);
        let layout = osd.layout();
        assert_eq!(layout.button_center.0, 0.0);
        assert!((layout.button_alpha - 0.45).abs() < 1e-4);
    }

    #[test]
    fn click_on_button_while_open_closes_menu() {
        let mut osd = new_osd();
        click_button(&mut osd);
        assert_eq!(osd.panel, Panel::Main);
        // Click the button again (it is revealed next to the panel).
        let (bx, by) = osd.button_center();
        let _ = osd.pointer_button(0, true, bx, by);
        let _ = osd.pointer_button(0, false, bx, by);
        assert_eq!(osd.panel, Panel::Closed);
        assert!(!osd.revealed);
    }

    #[test]
    fn strategy_and_resolution_actions_and_optimistic_state() {
        let mut osd = new_osd();
        click_button(&mut osd);
        let layout = osd.layout();
        let panel = layout.main_panel.as_ref().unwrap();
        let chip = panel
            .strategy_chips
            .iter()
            .find(|c| c.value == "quality")
            .unwrap()
            .rect;
        let _ = osd.pointer_button(0, true, chip.x + 5.0, chip.y + 5.0);
        let _ = osd.pointer_button(0, false, chip.x + 5.0, chip.y + 5.0);
        assert_eq!(osd.stats.strategy, Some("quality"));
        let res_chip = panel
            .resolution_chips
            .iter()
            .find(|c| c.value == "1080p")
            .unwrap()
            .rect;
        let _ = osd.pointer_button(0, true, res_chip.x + 5.0, res_chip.y + 5.0);
        let _ = osd.pointer_button(0, false, res_chip.x + 5.0, res_chip.y + 5.0);
        assert_eq!(osd.stats.resolution_preset, Some("1080p"));
        let cmds = osd.take_commands();
        assert!(cmds.contains(&OsdAction::SetStrategy("quality")));
        assert!(cmds.contains(&OsdAction::SetResolutionPreset("1080p")));
    }

    #[test]
    fn virtual_keyboard_open_key_injection_and_dismiss() {
        let mut osd = new_osd();
        click_button(&mut osd);
        // Click the virtual keyboard entry row.
        let layout = osd.layout();
        let kb_btn = layout.main_panel.as_ref().unwrap().keyboard_btn;
        let _ = osd.pointer_button(0, true, kb_btn.x + 10.0, kb_btn.y + 10.0);
        let _ = osd.pointer_button(0, false, kb_btn.x + 10.0, kb_btn.y + 10.0);
        assert_eq!(osd.panel, Panel::Keyboard);

        let keys = keyboard::flat_keys();
        let shift_idx = keys
            .iter()
            .position(|k| k.kind == keyboard::KeyKind::Shift)
            .unwrap();
        let a_idx = keys.iter().position(|k| k.label == "a").unwrap();
        let bk_idx = keys
            .iter()
            .position(|k| k.kind == keyboard::KeyKind::Backspace)
            .unwrap();

        let kb_layout = osd.layout().keyboard.unwrap();
        let rect_of = |idx: usize| {
            kb_layout
                .keys
                .iter()
                .find(|k| k.key_index == idx)
                .unwrap()
                .rect
        };

        // Toggle shift on, then press 'a' -> Shift_L down, KEY_A down/up, Shift_L up.
        let sr = rect_of(shift_idx);
        let outcome = osd.pointer_button(0, true, sr.x + 4.0, sr.y + 4.0);
        assert!(outcome.consumed && outcome.keys.is_empty());
        let _ = osd.pointer_button(0, false, sr.x + 4.0, sr.y + 4.0);
        assert!(osd.shift_on);

        let ar = rect_of(a_idx);
        let outcome = osd.pointer_button(0, true, ar.x + 4.0, ar.y + 4.0);
        assert_eq!(
            outcome.keys,
            vec![
                KeyInject {
                    evdev: 42,
                    pressed: true
                },
                KeyInject {
                    evdev: 30,
                    pressed: true
                },
                KeyInject {
                    evdev: 30,
                    pressed: false
                },
                KeyInject {
                    evdev: 42,
                    pressed: false
                },
            ]
        );
        let _ = osd.pointer_button(0, false, ar.x + 4.0, ar.y + 4.0);

        // Shift still active: backspace unaffected by shift -> plain press/release.
        let br = rect_of(bk_idx);
        let outcome = osd.pointer_button(0, true, br.x + 4.0, br.y + 4.0);
        assert_eq!(
            outcome.keys,
            vec![
                KeyInject {
                    evdev: 14,
                    pressed: true
                },
                KeyInject {
                    evdev: 14,
                    pressed: false
                },
            ]
        );
        let _ = osd.pointer_button(0, false, br.x + 4.0, br.y + 4.0);

        // Click outside the keyboard closes it and retracts the button.
        let (px, py) = (40.0, 40.0);
        let down = osd.pointer_button(0, true, px, py);
        assert!(down.consumed);
        let _ = osd.pointer_button(0, false, px, py);
        assert_eq!(osd.panel, Panel::Closed);
        assert!(!osd.revealed);
    }

    #[test]
    fn clicks_pass_through_when_menu_closed_and_not_on_button() {
        let mut osd = new_osd();
        let down = osd.pointer_button(0, true, 300.0, 300.0);
        assert!(!down.consumed);
        assert!(!osd.pointer_move(320.0, 310.0));
    }

    #[test]
    fn hover_reveals_cursor_over_button_for_pointer_lock() {
        let osd = {
            let mut o = new_osd();
            let (dx, dy) = (2550.0, 832.0);
            o.pointer_move(dx, dy);
            o
        };
        assert!(osd.wants_cursor(2550.0, 832.0));
        assert!(!osd.wants_cursor(100.0, 100.0));
    }

    #[test]
    fn render_produces_non_empty_overlay_frames() {
        let mut osd = new_osd();
        // Collapsed state: only a small button bounding box is dirty.
        let frame = osd.next_overlay_frame().expect("first frame");
        assert_eq!((frame.width, frame.height), (2560, 1664));
        let non_zero = frame.pixels.chunks(4).any(|p| p[3] != 0);
        assert!(non_zero, "button must draw visible pixels");
        assert!(
            osd.next_overlay_frame().is_none(),
            "no change -> no new frame"
        );

        // Open the main panel and keyboard; frames must be produced with content.
        click_button(&mut osd);
        let f2 = osd.next_overlay_frame().expect("menu frame");
        assert!(f2.pixels.chunks(4).any(|p| p[3] != 0));
        assert!(f2.dirty[2] > 200 && f2.dirty[3] > 200);

        let kb_btn = osd.layout().main_panel.as_ref().unwrap().keyboard_btn;
        let _ = osd.pointer_button(0, true, kb_btn.x + 5.0, kb_btn.y + 5.0);
        let _ = osd.pointer_button(0, false, kb_btn.x + 5.0, kb_btn.y + 5.0);
        let f3 = osd.next_overlay_frame().expect("keyboard frame");
        assert!(f3.pixels.chunks(4).any(|p| p[3] != 0));
    }

    #[test]
    fn panel_open_tracks_expanded_state() {
        let mut osd = new_osd();
        assert!(!osd.panel_open());
        click_button(&mut osd);
        assert!(osd.panel_open());
        osd.close_panel();
        assert!(!osd.panel_open());
    }

    #[test]
    fn hud_toggle_shows_top_center_stats_and_persists_across_session_reset() {
        let mut osd = OsdState::new(1280, 720);
        click_button(&mut osd);
        let btn = osd.layout().main_panel.as_ref().unwrap().hud_btn;
        let down = osd.pointer_button(0, true, btn.x + 5.0, btn.y + 5.0);
        assert!(down.consumed);
        let up = osd.pointer_button(0, false, btn.x + 5.0, btn.y + 5.0);
        assert!(up.consumed);
        assert!(osd.hud_enabled);
        // The compact HUD is hidden while the full-height main drawer is open.
        assert!(osd.layout().hud.is_none());

        // Close the drawer -> the HUD appears at the top center.
        let _ = osd.pointer_button(0, true, 40.0, 40.0);
        let _ = osd.pointer_button(0, false, 40.0, 40.0);
        assert_eq!(osd.panel, Panel::Closed);
        let layout = osd.layout();
        let hud = layout.hud.expect("compact HUD must be visible");
        assert!((hud.rect.x + hud.rect.w * 0.5 - osd.screen_w * 0.5).abs() < 1.0);
        assert!(hud.rect.y < osd.screen_h * 0.05);
        assert!(hud.rect.right() <= osd.screen_w + 0.5);

        // New session input reset collapses the drawer but keeps the HUD preference.
        osd.reset_inputs();
        assert!(osd.hud_enabled);
        assert!(osd.layout().hud.is_some());

        // Toggle it off again from the toolbar.
        click_button(&mut osd);
        let btn = osd.layout().main_panel.as_ref().unwrap().hud_btn;
        let _ = osd.pointer_button(0, true, btn.x + 5.0, btn.y + 5.0);
        let _ = osd.pointer_button(0, false, btn.x + 5.0, btn.y + 5.0);
        assert!(!osd.hud_enabled);
    }

    #[test]
    fn hud_renders_in_top_center_band_and_refreshes_with_stats() {
        let mut osd = OsdState::new(1280, 720);
        osd.hud_enabled = true;
        osd.update_stats(OsdStats {
            stream_w: 1280,
            stream_h: 720,
            target_fps: 60,
            actual_fps_pm: 5_990,
            bitrate_kbps: 3_400,
            cap_bitrate_kbps: 4_000,
            host_latency_us: 12_300,
            quality: NetQuality::Good,
            ..Default::default()
        });
        let frame = osd.next_overlay_frame().expect("HUD frame");
        let [dx, dy, dw, dh] = frame.dirty;
        assert_eq!((dx, dy, dw, dh), (0, 0, 1280, 720));
        let mut top_center_alpha = 0u64;
        let mut gray_rect_pixels = 0u64;
        for y in 0..48usize {
            for x in 160..1120usize {
                let idx = ((y * 1280 + x) * 4) as usize;
                let (r, g, b, a) = (
                    frame.pixels[idx],
                    frame.pixels[idx + 1],
                    frame.pixels[idx + 2],
                    frame.pixels[idx + 3],
                );
                if frame.pixels[idx + 3] != 0 {
                    top_center_alpha += 1;
                }
                if (60..=140).contains(&a) && r == g && g == b {
                    gray_rect_pixels += 1;
                }
            }
        }
        assert!(
            top_center_alpha > 500,
            "HUD text/background must draw in the top-center band: {top_center_alpha} pixels"
        );
        assert!(
            gray_rect_pixels > 3_000,
            "HUD background must be a semi-transparent neutral-gray rectangle: {gray_rect_pixels} pixels"
        );

        // Stats changes force a new incremental frame while the HUD is visible.
        osd.update_stats(OsdStats {
            bitrate_kbps: 3_500,
            ..osd.stats
        });
        assert!(osd.next_overlay_frame().is_some());
        // Once disabled, stats-only changes no longer dirty the overlay.
        osd.hud_enabled = false;
        osd.update_stats(OsdStats {
            bitrate_kbps: 3_600,
            ..osd.stats
        });
        assert!(osd.next_overlay_frame().is_none());
    }

    #[test]
    fn rendered_panel_has_opaque_white_green_palette_and_valid_premul() {
        let mut osd = new_osd();
        click_button(&mut osd);
        let frame = osd.next_overlay_frame().expect("menu frame");
        let pixels = frame.pixels.chunks_exact(4);
        let total = pixels.len();
        let opaque = pixels.clone().filter(|p| p[3] == 255).count();
        let light_surface = pixels
            .clone()
            .filter(|p| p[3] == 255 && p[0] > 225 && p[1] > 230 && p[2] > 220)
            .count();
        let dark_green_ink = pixels
            .clone()
            .filter(|p| p[3] == 255 && p[0] < 80 && p[1] < 110 && p[2] < 90)
            .count();
        let green_accent = pixels
            .clone()
            .filter(|p| {
                p[3] == 255 && p[1] as i32 > p[0] as i32 + 40 && p[1] as i32 > p[2] as i32 + 20
            })
            .count();
        // Premultiplied RGBA invariant: alpha must never be smaller than the brightest
        // RGB channel. Text alpha=1/255 is hidden in SDR (unpremultiply and
        // re-premultiply cancel out) but collapses glyph contrast in the HDR10 PQ path.
        let invalid_premul = pixels
            .filter(|p| (p[3] as i32) + 2 < p[0].max(p[1]).max(p[2]) as i32)
            .count();
        // Main panel covers 2/5 of the full-height canvas; allow for rounded corners/shadow.
        assert!(
            opaque * 3 > total,
            "panel background must be fully opaque: {opaque}/{total}"
        );
        assert!(
            light_surface * 3 > total,
            "panel surface must be soft light white-green: {light_surface}/{total}"
        );
        assert!(
            dark_green_ink > 200,
            "bold dark-green text must survive quantization: {dark_green_ink} ink pixels"
        );
        assert!(
            green_accent > 200,
            "green accents must be present: {green_accent} accent pixels"
        );
        assert_eq!(
            invalid_premul, 0,
            "overlay pixels must be validly premultiplied"
        );
    }

    #[test]
    fn main_panel_is_full_height_two_fifths_width_and_scales_with_native_resolution() {
        for (w, h) in [(2560u32, 1664u32), (1920, 1080), (1280, 720)] {
            let mut osd = OsdState::new(w, h);
            click_button(&mut osd);
            let layout = osd.layout();
            let panel = layout.main_panel.expect("main panel");
            assert!(
                (panel.rect.w - w as f32 * 0.4).abs() < 0.5,
                "panel width must be 2/5 of native width: {} vs {}",
                panel.rect.w,
                w as f32 * 0.4
            );
            assert!(
                (panel.rect.h - h as f32).abs() < 0.5,
                "panel height must cover full screen"
            );
            assert!(panel.rect.y.abs() < 0.5);
            assert!(panel.rect.x >= -0.5 && panel.rect.right() <= w as f32 + 0.5);
            // Stats must stay inside the panel vertically.
            assert!(panel.stats_rect.bottom() <= h as f32);
            // Scale must grow with the negotiated resolution (text & controls scale together).
            let expected = (w as f32 * 0.4 / layout::MAIN_PANEL_REF_W)
                .min(h as f32 * 0.96 / layout::MAIN_PANEL_REF_H);
            assert!((panel.scale - expected).abs() < 1e-3);
        }
        let s1 = {
            let mut o = OsdState::new(1280, 720);
            click_button(&mut o);
            o.layout().main_panel.unwrap().scale
        };
        let s2 = {
            let mut o = OsdState::new(2560, 1664);
            click_button(&mut o);
            o.layout().main_panel.unwrap().scale
        };
        assert!(s2 > s1 * 1.9, "scale should scale ~2x with native width");
    }

    #[test]
    fn virtual_keyboard_is_enlarged_and_proportional() {
        let mut osd = OsdState::new(2560, 1664);
        click_button(&mut osd);
        let kb_btn = osd.layout().main_panel.as_ref().unwrap().keyboard_btn;
        let _ = osd.pointer_button(0, true, kb_btn.x + 10.0, kb_btn.y + 10.0);
        let _ = osd.pointer_button(0, false, kb_btn.x + 10.0, kb_btn.y + 10.0);
        let kb = osd.layout().keyboard.expect("keyboard");
        assert!((kb.rect.w - 2560.0 * 0.90).abs() < 0.5);
        assert!(kb.rect.bottom() <= 1664.0);
        assert!(
            kb.scale > 2.0,
            "keyboard must be enlarged at native 2560x1664"
        );
        let last_key_bottom = kb.keys.iter().map(|k| k.rect.bottom()).fold(0.0, f32::max);
        assert!(last_key_bottom <= kb.rect.bottom());
    }

    #[test]
    fn docked_button_tolerates_tap_slop_and_jitter_then_retracts_on_close() {
        // Matches the 2556x1178 native stream resolution reported in the field.
        let mut osd = OsdState::new(2556, 1178);
        let u = unit_scale(1178.0);
        let r = button_radius(u);
        let (hx, hy) = (2556.0, 589.0);
        // Tap slightly outside the exact half-circle (inside the new pointer slop),
        // like a finger touching the edge of the faint docked pill.
        let (tx, ty) = (hx - r - 6.0 * u, hy - 4.0 * u);
        let dx = tx - hx;
        let dy = ty - hy;
        assert!(
            dx * dx + dy * dy > r * r,
            "tap must be outside the raw circle"
        );
        let down = osd.pointer_button(0, true, tx, ty);
        assert!(down.consumed, "enlarged hit slop must capture the press");
        // Small finger jitter below the drag threshold must remain a click.
        let (jx, jy) = (tx - 1.0 * u, ty + 1.0 * u);
        assert!(osd.pointer_move(jx, jy));
        let up = osd.pointer_button(0, false, jx, jy);
        assert!(up.consumed);
        assert_eq!(osd.panel, Panel::Main);
        assert_eq!(osd.dock, Some(Dock::Right));
        assert!(osd.revealed);

        // Clicking outside closes the menu and retracts to the docked translucent pill.
        let _ = osd.pointer_button(0, true, 200.0, 200.0);
        let _ = osd.pointer_button(0, false, 200.0, 200.0);
        assert_eq!(osd.panel, Panel::Closed);
        assert!(!osd.revealed);
        assert_eq!(osd.dock, Some(Dock::Right));
        let layout = osd.layout();
        assert!((layout.button_alpha - 0.45).abs() < 1e-4);
        assert!((layout.button_center.0 - 2556.0).abs() < 0.01);
    }

    #[test]
    fn dragging_docked_button_inward_still_redocks_when_near_edge() {
        let mut osd = new_osd();
        let press = (2550.0, 832.0);
        assert!(osd.pointer_button(0, true, press.0, press.1).consumed);
        assert!(osd.revealed);
        // Move the pointer 30px left (> drag slop, < new edge snap zone). With the old
        // snap radius this released as a free-floating opaque button that never retracted.
        let px = press.0 - 30.0;
        assert!(osd.pointer_move(px, press.1));
        assert!(osd.pointer_button(0, false, px, press.1).consumed);
        assert_eq!(osd.dock, Some(Dock::Right));
        assert!(!osd.revealed);
        let layout = osd.layout();
        assert!((layout.button_alpha - 0.45).abs() < 1e-4);
        assert!((layout.button_center.0 - 2560.0).abs() < 0.01);
    }

    #[test]
    fn free_button_drag_redocks_at_edge_and_menu_close_retracts_edge_adjacent_button() {
        let mut osd = new_osd();
        // Drag from the docked pill to the middle -> free floating, opaque.
        let _ = osd.pointer_button(0, true, 2550.0, 832.0);
        let _ = osd.pointer_move(1500.0, 700.0);
        let _ = osd.pointer_button(0, false, 1500.0, 700.0);
        assert_eq!(osd.dock, None);
        assert!((osd.layout().button_alpha - 1.0).abs() < 1e-4);

        // Drag back to the right edge -> docks and retracts.
        let (bx, by) = osd.layout().button_center;
        let _ = osd.pointer_button(0, true, bx, by);
        let _ = osd.pointer_move(2550.0, 832.0);
        let _ = osd.pointer_button(0, false, 2550.0, 832.0);
        assert_eq!(osd.dock, Some(Dock::Right));
        assert!(!osd.revealed);
        assert!((osd.layout().button_alpha - 0.45).abs() < 1e-4);

        // Legacy edge-adjacent free state: closing the menu must settle it back into
        // the docked 50%-hidden translucent form instead of leaving it opaque at the edge.
        let u = unit_scale(1664.0);
        let r = button_radius(u);
        osd.dock = None;
        osd.center = (2560.0 - r - 6.0 * u, 832.0);
        osd.panel = Panel::Main;
        osd.revealed = true;
        osd.close_panel();
        assert_eq!(osd.dock, Some(Dock::Right));
        assert!(!osd.revealed);
        let layout = osd.layout();
        assert!((layout.button_alpha - 0.45).abs() < 1e-4);
        assert!((layout.button_center.0 - 2560.0).abs() < 0.01);
    }

    #[test]
    fn screen_resize_keeps_button_geometry_valid() {
        let mut osd = new_osd();
        osd.on_screen_resize(1280, 832);
        let layout = osd.layout();
        assert_eq!(layout.button_center.0, 1280.0);
        assert!((layout.button_center.1 - 416.0).abs() < 1.0);
        let _ = osd.next_overlay_frame();
        assert!(osd.next_overlay_frame().is_none());
        assert_eq!(1, 1);
        let _ = layout.u;
    }
}
