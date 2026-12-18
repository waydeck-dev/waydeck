//! Layout & hit-testing geometry for the Waydeck OSD (stream-overlaid floating toolbar).
//!
//! All coordinates are in compositor output pixels, i.e. the same space as
//! `CompositorStateInner::pointer_pos` and the overlay canvas (whose size equals the
//! virtual output size). UI dimensions scale with `u = output_height / 1080`.

use super::keyboard::{self, ROWS};

pub const STRATEGY_OPTIONS: [(&str, &str); 3] = [
    ("quality", "画质优先"),
    ("balanced", "均衡"),
    ("smooth", "流畅优先"),
];

pub const RESOLUTION_OPTIONS: [(&str, &str); 4] = [
    ("native", "原生"),
    ("1080p", "1080p"),
    ("860p", "860p"),
    ("720p", "720p"),
];

pub const DOCKED_ALPHA: f32 = 0.45;
/// Reference design size (at unit scale 1.0) for proportional scaling of the full-height
/// side drawer and the virtual keyboard against the negotiated native output resolution.
pub const MAIN_PANEL_REF_W: f32 = 440.0;
pub const MAIN_PANEL_REF_H: f32 = 542.0;
pub const KEYBOARD_REF_W: f32 = 1040.0;
/// How close (in button radii) the button must be released near an edge to snap-dock.
/// Must comfortably exceed the revealed-dock inset (`r + 12u` = 1.4r) so that a docked
/// button nudged by a few pixels inward still re-docks instead of losing its dock state.
const DOCK_SNAP_FACTOR: f32 = 2.2;
/// Extra pointer slop (in base units `u`) around the floating button so the half-hidden
/// docked pill at the screen edge is easy to hit with a mouse or touch finger.
pub const BUTTON_HIT_SLOP: f32 = 10.0;

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct RectF {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl RectF {
    pub fn new(x: f32, y: f32, w: f32, h: f32) -> Self {
        Self { x, y, w, h }
    }
    pub fn right(&self) -> f32 {
        self.x + self.w
    }
    pub fn bottom(&self) -> f32 {
        self.y + self.h
    }
    pub fn contains(&self, px: f32, py: f32) -> bool {
        px >= self.x && px < self.right() && py >= self.y && py < self.bottom()
    }
    pub fn union(&self, other: &RectF) -> RectF {
        let x0 = self.x.min(other.x);
        let y0 = self.y.min(other.y);
        let x1 = self.right().max(other.right());
        let y1 = self.bottom().max(other.bottom());
        RectF::new(x0, y0, x1 - x0, y1 - y0)
    }
    pub fn inflate(&self, d: f32) -> RectF {
        RectF::new(self.x - d, self.y - d, self.w + 2.0 * d, self.h + 2.0 * d)
    }
    pub fn intersect_clamped(&self, w: f32, h: f32) -> Option<[u32; 4]> {
        let x0 = self.x.floor().max(0.0).min(w);
        let y0 = self.y.floor().max(0.0).min(h);
        let x1 = self.right().ceil().max(0.0).min(w);
        let y1 = self.bottom().ceil().max(0.0).min(h);
        if x1 <= x0 || y1 <= y0 {
            None
        } else {
            Some([x0 as u32, y0 as u32, (x1 - x0) as u32, (y1 - y0) as u32])
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Dock {
    Left,
    Right,
    Top,
    Bottom,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Panel {
    Closed,
    Main,
    Keyboard,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HitAction {
    /// Inside an interactive surface but not on any control (e.g. panel background).
    None,
    Button,
    Strategy(&'static str),
    Resolution(&'static str),
    OpenKeyboard,
    /// Toggles the compact top-center live statistics HUD.
    ToggleHud,
    /// Flattened virtual-keyboard key index (see `keyboard::flat_keys`).
    Key(usize),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct OsdStats {
    pub strategy: Option<&'static str>,
    pub resolution_preset: Option<&'static str>,
    pub stream_w: u32,
    pub stream_h: u32,
    pub refreshed: bool,
    /// Target refresh rate (Hz).
    pub target_fps: u32,
    /// Measured frames sent per second.
    pub actual_fps_pm: u32, // frames per second * 100
    /// Measured total egress bitrate including video/FEC and estimated audio (kbps).
    pub bitrate_kbps: u32,
    /// Client-requested total session bitrate cap (kbps).
    pub cap_bitrate_kbps: u32,
    /// Host pipeline latency (commit -> encoded/sent), microseconds.
    pub host_latency_us: u32,
    pub quality: NetQuality,
    pub quality_detail: u8,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum NetQuality {
    #[default]
    Unknown,
    Excellent,
    Good,
    Fair,
    Poor,
}

impl NetQuality {
    pub fn label(self) -> &'static str {
        match self {
            Self::Unknown => "--",
            Self::Excellent => "优秀",
            Self::Good => "良好",
            Self::Fair => "一般",
            Self::Poor => "较差",
        }
    }
}

pub fn unit_scale(screen_h: f32) -> f32 {
    (screen_h / 1080.0).clamp(0.70, 2.40)
}

pub fn button_radius(u: f32) -> f32 {
    30.0 * u
}

fn snap_distance(u: f32) -> f32 {
    button_radius(u) * DOCK_SNAP_FACTOR
}

/// Computes the on-screen center of the button when resting inside the screen for a given
/// free/revealed center. When `dock` is active this is the fully-revealed inset position.
pub fn revealed_center_for_dock(
    dock: Dock,
    center: (f32, f32),
    r: f32,
    w: f32,
    h: f32,
    u: f32,
) -> (f32, f32) {
    let margin = 12.0 * u;
    let clamp_x = |x: f32| x.clamp(r + 2.0, (w - r - 2.0).max(r + 2.0));
    let clamp_y = |y: f32| y.clamp(r + 2.0, (h - r - 2.0).max(r + 2.0));
    match dock {
        Dock::Left => (r + margin, clamp_y(center.1)),
        Dock::Right => (w - r - margin, clamp_y(center.1)),
        Dock::Top => (clamp_x(center.0), r + margin),
        Dock::Bottom => (clamp_x(center.0), h - r - margin),
    }
}

/// Center of the button when it is docked and hidden by 50% at the screen edge.
pub fn hidden_dock_center(dock: Dock, center: (f32, f32), r: f32, w: f32, h: f32) -> (f32, f32) {
    let clamp_along_y = |y: f32| y.clamp(r, (h - r).max(r));
    let clamp_along_x = |x: f32| x.clamp(r, (w - r).max(r));
    match dock {
        Dock::Left => (0.0, clamp_along_y(center.1)),
        Dock::Right => (w, clamp_along_y(center.1)),
        Dock::Top => (clamp_along_x(center.0), 0.0),
        Dock::Bottom => (clamp_along_x(center.0), h),
    }
}

/// Returns the nearest edge if `center` is within the snap threshold of one.
pub fn near_edge(center: (f32, f32), r: f32, w: f32, h: f32, u: f32) -> Option<Dock> {
    let d = snap_distance(u).max(r + 2.0);
    let candidates = [
        (Dock::Left, center.0),
        (Dock::Right, w - center.0),
        (Dock::Top, center.1),
        (Dock::Bottom, h - center.1),
    ];
    candidates
        .into_iter()
        .min_by(|a, b| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal))
        .filter(|(_, dist)| *dist <= d)
        .map(|(dock, _)| dock)
}

pub fn clamp_free_center(center: (f32, f32), r: f32, w: f32, h: f32) -> (f32, f32) {
    (
        center.0.clamp(r + 2.0, (w - r - 2.0).max(r + 2.0)),
        center.1.clamp(r + 2.0, (h - r - 2.0).max(r + 2.0)),
    )
}

pub struct LayoutParams {
    pub screen_w: f32,
    pub screen_h: f32,
    pub panel: Panel,
    pub dock: Option<Dock>,
    pub revealed: bool,
    pub dragging: bool,
    pub center: (f32, f32),
    pub strategy: Option<&'static str>,
    pub resolution_preset: Option<&'static str>,
    pub shift_on: bool,
    pub hud_enabled: bool,
}

#[derive(Clone, Debug)]
pub struct ChipLayout {
    pub rect: RectF,
    pub value: &'static str,
    pub label: &'static str,
    pub active: bool,
}

#[derive(Clone, Debug)]
pub struct MainPanelLayout {
    /// Uniform scale for all controls & text (derived from the native output width).
    pub scale: f32,
    pub rect: RectF,
    pub inner: RectF,
    pub title_rect: RectF,
    pub strategy_caption: RectF,
    pub strategy_chips: Vec<ChipLayout>,
    pub resolution_caption: RectF,
    pub resolution_chips: Vec<ChipLayout>,
    pub keyboard_btn: RectF,
    /// Button that toggles the top-center compact statistics HUD.
    pub hud_btn: RectF,
    pub stats_caption: RectF,
    pub stats_rect: RectF,
    pub regions: Vec<(RectF, HitAction)>,
}

#[derive(Clone, Debug)]
pub struct KeyboardKeyLayout {
    pub key_index: usize,
    pub rect: RectF,
}

#[derive(Clone, Debug)]
pub struct KeyboardLayout {
    /// Uniform scale for all keys & text (derived from the native output width).
    pub scale: f32,
    pub rect: RectF,
    pub inner: RectF,
    pub header_rect: RectF,
    pub keys: Vec<KeyboardKeyLayout>,
    pub regions: Vec<(RectF, HitAction)>,
    pub key_gap: f32,
}

#[derive(Clone, Debug)]
pub struct UiLayout {
    pub screen_w: f32,
    pub screen_h: f32,
    pub u: f32,
    /// Rendered center of the floating button (hidden dock center when docked & collapsed).
    pub button_center: (f32, f32),
    pub button_r: f32,
    pub button_alpha: f32,
    pub main_panel: Option<MainPanelLayout>,
    pub keyboard: Option<KeyboardLayout>,
    /// Compact top-center live stats HUD (when enabled and not obscured by the main drawer).
    pub hud: Option<StatsHudLayout>,
    /// Bounding box of everything drawn (already inflated for shadows, clamped to screen).
    pub content_rect: RectF,
}

#[derive(Clone, Debug)]
pub struct StatsHudLayout {
    /// Maximum horizontal band reserved for the top-center HUD; the renderer shrinks the
    /// pill to the measured text width inside this rect.
    pub rect: RectF,
    pub scale: f32,
}

impl UiLayout {
    pub fn button_contains(&self, px: f32, py: f32) -> bool {
        let r = self.button_r + BUTTON_HIT_SLOP * self.u;
        let dx = px - self.button_center.0;
        let dy = py - self.button_center.1;
        dx * dx + dy * dy <= r * r
    }

    pub fn hit_test(&self, px: f32, py: f32) -> Option<HitAction> {
        if let Some(kb) = &self.keyboard {
            for (rect, action) in &kb.regions {
                if rect.contains(px, py) {
                    return Some(*action);
                }
            }
            if kb.rect.contains(px, py) {
                return Some(HitAction::None);
            }
        }
        if let Some(main) = &self.main_panel {
            for (rect, action) in &main.regions {
                if rect.contains(px, py) {
                    return Some(*action);
                }
            }
            if main.rect.contains(px, py) {
                return Some(HitAction::None);
            }
        }
        if self.button_contains(px, py) {
            return Some(HitAction::Button);
        }
        None
    }
}

pub fn compute_layout(p: &LayoutParams) -> UiLayout {
    let w = p.screen_w.max(64.0);
    let h = p.screen_h.max(64.0);
    let u = unit_scale(h);
    let r = button_radius(u);
    let hidden_docked = p.dock.is_some() && !p.revealed && !p.dragging && p.panel == Panel::Closed;
    let rendered_center = if hidden_docked {
        hidden_dock_center(p.dock.unwrap(), p.center, r, w, h)
    } else {
        p.center
    };
    let button_alpha = if hidden_docked { DOCKED_ALPHA } else { 1.0 };

    let mut ui = UiLayout {
        screen_w: w,
        screen_h: h,
        u,
        button_center: rendered_center,
        button_r: r,
        button_alpha,
        main_panel: None,
        keyboard: None,
        hud: None,
        content_rect: RectF::new(
            rendered_center.0 - r - 18.0 * u,
            rendered_center.1 - r - 18.0 * u,
            2.0 * (r + 18.0 * u),
            2.0 * (r + 18.0 * u),
        ),
    };

    match p.panel {
        Panel::Closed => {}
        Panel::Main => {
            let panel = build_main_panel(p, w, h, u, rendered_center, r);
            ui.content_rect = ui
                .content_rect
                .union(&panel.rect.inflate(26.0 * panel.scale));
            ui.main_panel = Some(panel);
        }
        Panel::Keyboard => {
            let kb = build_keyboard(p, w, h, u);
            ui.content_rect = ui.content_rect.union(&kb.rect.inflate(26.0 * kb.scale));
            ui.keyboard = Some(kb);
        }
    }
    if p.hud_enabled && p.panel != Panel::Main {
        let hud = build_stats_hud(w, h);
        ui.content_rect = ui.content_rect.union(&hud.rect.inflate(6.0 * hud.scale));
        ui.hud = Some(hud);
    }
    // Clamp content rect to screen bounds.
    let x0 = ui.content_rect.x.floor().max(0.0);
    let y0 = ui.content_rect.y.floor().max(0.0);
    let x1 = ui.content_rect.right().ceil().min(w);
    let y1 = ui.content_rect.bottom().ceil().min(h);
    ui.content_rect = RectF::new(x0, y0, (x1 - x0).max(0.0), (y1 - y0).max(0.0));
    ui
}

fn build_stats_hud(w: f32, h: f32) -> StatsHudLayout {
    // Keep the HUD readable on 720p outputs without making it large relative to 1664p+.
    let scale = (h / 1080.0).clamp(0.85, 2.0);
    let max_w = (w * 0.86).min(900.0 * scale);
    let height = 30.0 * scale;
    StatsHudLayout {
        rect: RectF::new(((w - max_w) * 0.5).max(0.0), 8.0 * scale, max_w, height),
        scale,
    }
}

fn build_main_panel(
    p: &LayoutParams,
    w: f32,
    h: f32,
    u: f32,
    button_center: (f32, f32),
    r: f32,
) -> MainPanelLayout {
    // Full-height side drawer: width = 2/5 of the negotiated native output resolution,
    // height = entire screen height. All controls, spacing and text share a single uniform
    // scale `pu` derived from the native output width so nothing stretches disproportionately.
    let panel_w = w * 0.4;
    let mut pu = panel_w / MAIN_PANEL_REF_W;
    if pu * MAIN_PANEL_REF_H > h * 0.96 {
        pu = (h * 0.96) / MAIN_PANEL_REF_H;
    }

    let gap = 14.0 * u;
    let margin = 10.0 * u;
    let mut x = if button_center.0 < w * 0.5 {
        button_center.0 + r + gap
    } else {
        button_center.0 - r - gap - panel_w
    };
    x = x.clamp(margin, (w - panel_w - margin).max(margin));
    let rect = RectF::new(x, 0.0, panel_w, h);

    let mut pad = 22.0 * pu;
    let title_h = 34.0 * pu;
    let title_gap = 8.0 * pu;
    let caption_h = 18.0 * pu;
    let caption_gap = 6.0 * pu;
    let chip_h = 42.0 * pu;
    let mut section_gap = 18.0 * pu;
    let kb_btn_h = 46.0 * pu;
    let hud_btn_h = 42.0 * pu;
    let stats_caption_h = 18.0 * pu;
    let stats_rows = 5.0;
    let mut stats_row_h = 28.0 * pu;

    // Absorb leftover vertical space into padding/section gaps/stat rows so the full-height
    // drawer feels balanced without stretching the (uniformly scaled) text.
    let natural = 2.0 * pad
        + title_h
        + title_gap
        + caption_h
        + caption_gap
        + chip_h
        + section_gap
        + caption_h
        + caption_gap
        + chip_h
        + section_gap
        + kb_btn_h
        + section_gap
        + hud_btn_h
        + section_gap
        + stats_caption_h
        + caption_gap
        + stats_rows * stats_row_h;
    let extra = (h - natural).max(0.0);
    pad += extra * 0.14; // top + bottom => 0.28 of extra
    section_gap += extra * 0.11; // 4 gaps => 0.44 of extra
    stats_row_h += extra * 0.056; // 5 rows => 0.28 of extra

    let inner_w = panel_w - 2.0 * pad;
    let inner = RectF::new(x + pad, pad, inner_w, h - 2.0 * pad);

    let mut cursor_y = inner.y;
    let title_rect = RectF::new(inner.x, cursor_y, inner_w, title_h);
    cursor_y += title_h + title_gap;

    let strategy_caption = RectF::new(inner.x, cursor_y, inner_w, caption_h);
    cursor_y += caption_h + caption_gap;
    let mut regions = Vec::new();
    let chip_gap = 10.0 * pu;
    let n = STRATEGY_OPTIONS.len() as f32;
    let chip_w = (inner_w - chip_gap * (n - 1.0)) / n;
    let mut strategy_chips = Vec::new();
    for (i, (value, label)) in STRATEGY_OPTIONS.iter().enumerate() {
        let cxp = inner.x + i as f32 * (chip_w + chip_gap);
        let crect = RectF::new(cxp, cursor_y, chip_w, chip_h);
        strategy_chips.push(ChipLayout {
            rect: crect,
            value,
            label,
            active: p.strategy == Some(*value),
        });
        regions.push((crect, HitAction::Strategy(value)));
    }
    cursor_y += chip_h + section_gap;

    let resolution_caption = RectF::new(inner.x, cursor_y, inner_w, caption_h);
    cursor_y += caption_h + caption_gap;
    let res_gap = 8.0 * pu;
    let rn = RESOLUTION_OPTIONS.len() as f32;
    let res_w = (inner_w - res_gap * (rn - 1.0)) / rn;
    let mut resolution_chips = Vec::new();
    for (i, (value, label)) in RESOLUTION_OPTIONS.iter().enumerate() {
        let cxp = inner.x + i as f32 * (res_w + res_gap);
        let crect = RectF::new(cxp, cursor_y, res_w, chip_h);
        resolution_chips.push(ChipLayout {
            rect: crect,
            value,
            label,
            active: p.resolution_preset == Some(*value),
        });
        regions.push((crect, HitAction::Resolution(value)));
    }
    cursor_y += chip_h + section_gap;

    let keyboard_btn = RectF::new(inner.x, cursor_y, inner_w, kb_btn_h);
    regions.push((keyboard_btn, HitAction::OpenKeyboard));
    cursor_y += kb_btn_h + section_gap;

    let hud_btn = RectF::new(inner.x, cursor_y, inner_w, hud_btn_h);
    regions.push((hud_btn, HitAction::ToggleHud));
    cursor_y += hud_btn_h + section_gap;

    let stats_caption = RectF::new(inner.x, cursor_y, inner_w, stats_caption_h);
    cursor_y += stats_caption_h + caption_gap;
    let stats_rect = RectF::new(inner.x, cursor_y, inner_w, stats_rows * stats_row_h);

    MainPanelLayout {
        scale: pu,
        rect,
        inner,
        title_rect,
        strategy_caption,
        strategy_chips,
        resolution_caption,
        resolution_chips,
        keyboard_btn,
        hud_btn,
        stats_caption,
        stats_rect,
        regions,
    }
}

fn build_keyboard(_p: &LayoutParams, w: f32, h: f32, u: f32) -> KeyboardLayout {
    // Enlarged virtual keyboard: 90% of the negotiated native output width, with all keys
    // and labels scaled uniformly by `ku`. Clamp down only if it would exceed screen height.
    let kb_w = (w * 0.90).max(320.0 * u).min(w - 8.0 * u);
    let rows = ROWS.len() as f32;
    let kb_h_for = |ku: f32| -> f32 {
        let pad = 16.0 * ku;
        let header_h = 32.0 * ku;
        let header_gap = 10.0 * ku;
        let key_gap = 7.0 * ku;
        let key_h = 48.0 * ku;
        2.0 * pad + header_h + header_gap + rows * key_h + (rows - 1.0) * key_gap
    };
    let mut ku = kb_w / KEYBOARD_REF_W;
    let max_kb_h = h * 0.92;
    if kb_h_for(ku) > max_kb_h {
        ku *= max_kb_h / kb_h_for(ku);
    }

    let pad = 16.0 * ku;
    let header_h = 32.0 * ku;
    let header_gap = 10.0 * ku;
    let key_gap = 7.0 * ku;
    let key_h = 48.0 * ku;
    let bottom_margin = 30.0 * ku;
    let inner_w = kb_w - 2.0 * pad;
    let kb_h = kb_h_for(ku);
    let x = (w - kb_w) * 0.5;
    let y = (h - kb_h - bottom_margin).max(6.0 * u);
    let rect = RectF::new(x, y, kb_w, kb_h);
    let inner = RectF::new(x + pad, y + pad, inner_w, kb_h - 2.0 * pad);
    let header_rect = RectF::new(inner.x, inner.y, inner_w, header_h);

    let key_total = keyboard::key_total();
    let mut keys = Vec::with_capacity(key_total);
    let mut regions = Vec::with_capacity(key_total);
    let mut ky = inner.y + header_h + header_gap;
    let mut flat_idx = 0usize;
    for row in ROWS {
        let gap_total = key_gap * (row.len() as f32 - 1.0).max(0.0);
        let sum_w: f32 = row.iter().map(|k| k.width).sum();
        let avail = inner_w - gap_total;
        let mut kx = inner.x;
        for key in row.iter() {
            let kw = avail * key.width / sum_w.max(0.001);
            let krect = RectF::new(kx, ky, kw, key_h);
            keys.push(KeyboardKeyLayout {
                key_index: flat_idx,
                rect: krect,
            });
            regions.push((krect, HitAction::Key(flat_idx)));
            flat_idx += 1;
            kx += kw + key_gap;
        }
        ky += key_h + key_gap;
    }

    KeyboardLayout {
        scale: ku,
        rect,
        inner,
        header_rect,
        keys,
        regions,
        key_gap,
    }
}
