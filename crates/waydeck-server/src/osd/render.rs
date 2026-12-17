//! Pure-CPU 2D renderer for the Waydeck OSD canvas (premultiplied RGBA8).
//!
//! Uses `tiny-skia` for vector shapes and `ab_glyph` for text glyph rasterization so no
//! GPU/UI toolkit is required inside the headless server. The canvas resolution matches the
//! compositor output resolution; the Vulkan compute shader blends it over the game frame.

use std::sync::OnceLock;

use ab_glyph::{Font, FontVec, Glyph, PxScale, ScaleFont, point};
use tiny_skia::{
    Color, FillRule, LineCap, LineJoin, Paint, Path, PathBuilder, PixmapMut, Stroke, Transform,
};

use super::OsdState;
use super::keyboard::{self, KeyKind};
use super::layout::{
    ChipLayout, HitAction, KeyboardLayout, MainPanelLayout, NetQuality, OsdStats, Panel, RectF,
    StatsHudLayout, UiLayout,
};

/// Bold-first font list: heavier glyph strokes survive aggressive HEVC quantization far
/// better than thin regular strokes when ABR throttles the game stream.
const FONT_CANDIDATES: &[(&str, &[u32])] = &[
    ("/usr/share/fonts/noto-cjk/NotoSansCJK-Bold.ttc", &[2, 0, 1]),
    (
        "/usr/share/fonts/opentype/noto/NotoSansCJK-Bold.ttc",
        &[2, 0],
    ),
    (
        "/usr/share/fonts/truetype/noto/NotoSansCJK-Bold.ttc",
        &[2, 0],
    ),
    ("/usr/share/fonts/noto-cjk/NotoSansSC-Bold.otf", &[0]),
    ("/usr/share/fonts/TTF/DejaVuSans-Bold.ttf", &[0]),
    ("/usr/share/fonts/truetype/dejavu/DejaVuSans-Bold.ttf", &[0]),
    (
        "/usr/share/fonts/noto-cjk/NotoSansCJK-Medium.ttc",
        &[2, 0, 1],
    ),
    (
        "/usr/share/fonts/noto-cjk/NotoSansCJK-Regular.ttc",
        &[2, 0, 1],
    ),
    (
        "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc",
        &[2, 0],
    ),
    (
        "/usr/share/fonts/truetype/noto/NotoSansCJK-Regular.ttc",
        &[2, 0],
    ),
    ("/usr/share/fonts/noto-cjk/NotoSansSC-Regular.otf", &[0]),
    (
        "/usr/share/fonts/adobe-source-han-sans/SourceHanSansSC-Regular.otf",
        &[0],
    ),
    ("/usr/share/fonts/TTF/DejaVuSans.ttf", &[0]),
    ("/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf", &[0]),
];

fn font() -> &'static Option<FontVec> {
    static FONT: OnceLock<Option<FontVec>> = OnceLock::new();
    FONT.get_or_init(|| {
        for (path, indices) in FONT_CANDIDATES {
            let Ok(data) = std::fs::read(path) else {
                continue;
            };
            for &index in *indices {
                if let Ok(f) = FontVec::try_from_vec_and_index(data.clone(), index) {
                    return Some(f);
                }
            }
        }
        None
    })
}

// ---------------------------------------------------------------------------
// Color helpers
// ---------------------------------------------------------------------------

fn rgb(r: u8, g: u8, b: u8, a: f32) -> Color {
    Color::from_rgba8(r, g, b, (a * 255.0).round().clamp(0.0, 255.0) as u8)
}

/// Soft white + green palette. Authored in display sRGB code values: light opaque
/// surfaces with deep forest-green ink and mid-luminance green accents. In HDR10 PQ
/// output the shader scales these display values to a comfortable ~200-nit ceiling,
/// so neither full-code white nor saturated blue glare next to HDR game highlights.
const C_TEXT: (u8, u8, u8) = (24, 58, 40);
const C_SECONDARY: (u8, u8, u8) = (58, 92, 72);
const C_MUTED: (u8, u8, u8) = (96, 126, 106);
const C_ACCENT: (u8, u8, u8) = (52, 152, 92);
const C_GOOD: (u8, u8, u8) = (34, 132, 76);
const C_WARN: (u8, u8, u8) = (166, 112, 22);
const C_BAD: (u8, u8, u8) = (188, 62, 62);
const C_SURFACE: (u8, u8, u8) = (238, 244, 236);
const C_SURFACE_ALT: (u8, u8, u8) = (230, 239, 228);
const C_ON_ACCENT: (u8, u8, u8) = (255, 255, 255);

fn solid(color: Color) -> Paint<'static> {
    let mut p = Paint::default();
    p.set_color(color);
    p.anti_alias = true;
    p
}

fn round_rect_path(x: f32, y: f32, w: f32, h: f32, radius: f32) -> Option<Path> {
    if w <= 0.0 || h <= 0.0 {
        return None;
    }
    let r = radius.max(0.0).min(w * 0.5).min(h * 0.5);
    let mut pb = PathBuilder::new();
    pb.move_to(x + r, y);
    pb.line_to(x + w - r, y);
    pb.quad_to(x + w, y, x + w, y + r);
    pb.line_to(x + w, y + h - r);
    pb.quad_to(x + w, y + h, x + w - r, y + h);
    pb.line_to(x + r, y + h);
    pb.quad_to(x, y + h, x, y + h - r);
    pb.line_to(x, y + r);
    pb.quad_to(x, y, x + r, y);
    pb.close();
    pb.finish()
}

fn fill_round_rect(pm: &mut PixmapMut, r: RectF, radius: f32, color: Color) {
    if let Some(path) = round_rect_path(r.x, r.y, r.w, r.h, radius) {
        pm.fill_path(
            &path,
            &solid(color),
            FillRule::Winding,
            Transform::identity(),
            None,
        );
    }
}

fn stroke_round_rect(pm: &mut PixmapMut, r: RectF, radius: f32, color: Color, width: f32) {
    if let Some(path) = round_rect_path(r.x, r.y, r.w, r.h, radius) {
        let mut paint = solid(color);
        paint.anti_alias = true;
        let stroke = Stroke {
            width,
            line_cap: LineCap::Round,
            line_join: LineJoin::Round,
            ..Default::default()
        };
        pm.stroke_path(&path, &paint, &stroke, Transform::identity(), None);
    }
}

fn fill_circle(pm: &mut PixmapMut, cx: f32, cy: f32, radius: f32, color: Color) {
    if let Some(path) = PathBuilder::from_circle(cx, cy, radius) {
        pm.fill_path(
            &path,
            &solid(color),
            FillRule::Winding,
            Transform::identity(),
            None,
        );
    }
}

fn stroke_line(pm: &mut PixmapMut, x0: f32, y0: f32, x1: f32, y1: f32, width: f32, color: Color) {
    let mut pb = PathBuilder::new();
    pb.move_to(x0, y0);
    pb.line_to(x1, y1);
    if let Some(path) = pb.finish() {
        let stroke = Stroke {
            width,
            line_cap: LineCap::Round,
            line_join: LineJoin::Round,
            ..Default::default()
        };
        pm.stroke_path(&path, &solid(color), &stroke, Transform::identity(), None);
    }
}

// ---------------------------------------------------------------------------
// Text drawing
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
enum Align {
    Left,
    Center,
    Right,
}

fn text_width(text: &str, size: f32) -> f32 {
    let Some(f) = font().as_ref() else {
        return 0.0;
    };
    let scaled = f.as_scaled(PxScale::from(size));
    text.chars()
        .map(|c| scaled.h_advance(scaled.glyph_id(c)))
        .sum()
}

/// Draws text into the premultiplied RGBA canvas using source-over alpha blending.
/// `y` is the text baseline. Returns the drawn width.
fn draw_text(
    buf: &mut [u8],
    w: u32,
    h: u32,
    text: &str,
    x: f32,
    baseline: f32,
    size: f32,
    color: (u8, u8, u8, f32),
    align: Align,
) -> f32 {
    let Some(f) = font().as_ref() else {
        return 0.0;
    };
    if text.is_empty() || size <= 0.0 || color.3 <= 0.0 {
        return 0.0;
    }
    let px_scale = PxScale::from(size);
    let scaled = f.as_scaled(px_scale);
    let total: f32 = text
        .chars()
        .map(|c| scaled.h_advance(scaled.glyph_id(c)))
        .sum();
    let start_x = match align {
        Align::Left => x,
        Align::Center => x - total * 0.5,
        Align::Right => x - total,
    };
    let (cr, cg, cb, ca) = color;
    let alpha = color.3;
    let mut pen_x = start_x;
    for ch in text.chars() {
        let id = f.glyph_id(ch);
        let advance = scaled.h_advance(id);
        if ch != ' ' {
            let glyph = Glyph {
                id,
                scale: px_scale,
                position: point(pen_x, baseline),
            };
            if let Some(outlined) = f.outline_glyph(glyph) {
                let bounds = outlined.px_bounds();
                let ox = bounds.min.x.floor() as i32;
                let oy = bounds.min.y.floor() as i32;
                outlined.draw(|gx, gy, coverage| {
                    let px = ox + gx as i32;
                    let py = oy + gy as i32;
                    if px < 0 || py < 0 || px >= w as i32 || py >= h as i32 {
                        return;
                    }
                    let a = (coverage * alpha).clamp(0.0, 1.0);
                    if a <= 0.0 {
                        return;
                    }
                    let idx = (((py as u32) * w + px as u32) * 4) as usize;
                    let inv = 1.0 - a;
                    let sr = cr as f32 * a;
                    let sg = cg as f32 * a;
                    let sb = cb as f32 * a;
                    buf[idx] = (sr + buf[idx] as f32 * inv).round().clamp(0.0, 255.0) as u8;
                    buf[idx + 1] = (sg + buf[idx + 1] as f32 * inv).round().clamp(0.0, 255.0) as u8;
                    buf[idx + 2] = (sb + buf[idx + 2] as f32 * inv).round().clamp(0.0, 255.0) as u8;
                    // Alpha is stored in 0..255 like the RGB channels; `ca` is 0..1.
                    buf[idx + 3] = (ca * 255.0 * a + buf[idx + 3] as f32 * inv)
                        .round()
                        .clamp(0.0, 255.0) as u8;
                });
            }
        }
        pen_x += advance;
    }
    total
}

/// Fits `text` into `max_width` by shortening it with an ellipsis if needed.
fn fit_text(text: &str, size: f32, max_width: f32) -> String {
    if text_width(text, size) <= max_width {
        return text.to_owned();
    }
    let mut chars: Vec<char> = text.chars().collect();
    while chars.len() > 1 {
        chars.pop();
        let candidate = format!("{}…", chars.iter().collect::<String>());
        if text_width(&candidate, size) <= max_width {
            return candidate;
        }
    }
    "…".to_owned()
}

// ---------------------------------------------------------------------------
// Public entry point
// ---------------------------------------------------------------------------

pub(super) fn render_frame(state: &OsdState, layout: &UiLayout, w: u32, h: u32, out: &mut Vec<u8>) {
    let needed = (w as usize) * (h as usize) * 4;
    out.clear();
    out.resize(needed, 0);
    let Some(mut pm) = PixmapMut::from_bytes(out.as_mut_slice(), w, h) else {
        return;
    };
    // 1. Panels underneath, floating button on top. Each surface scales uniformly with the
    // negotiated native output resolution (buttons keep the base unit scale).
    if let Some(main) = &layout.main_panel {
        draw_main_panel(&mut pm, w, h, main.scale, state, main);
    }
    if let Some(kb) = &layout.keyboard {
        draw_keyboard(&mut pm, w, h, kb.scale, state, kb);
    }
    draw_button(&mut pm, w, h, layout, state);
    if let Some(hud) = &layout.hud {
        draw_stats_hud(&mut pm, w, h, state, hud);
    }
}

fn draw_shadow_rect(pm: &mut PixmapMut, r: RectF, radius: f32, u: f32) {
    fill_round_rect(
        pm,
        RectF::new(r.x - 6.0 * u, r.y + 8.0 * u, r.w + 12.0 * u, r.h + 8.0 * u),
        radius + 6.0 * u,
        rgb(16, 40, 26, 0.12),
    );
    fill_round_rect(
        pm,
        RectF::new(r.x - 3.0 * u, r.y + 4.0 * u, r.w + 6.0 * u, r.h + 4.0 * u),
        radius + 3.0 * u,
        rgb(16, 40, 26, 0.16),
    );
}

fn draw_button(pm: &mut PixmapMut, w: u32, h: u32, layout: &UiLayout, state: &OsdState) {
    let (cx, cy) = layout.button_center;
    let r = layout.button_r;
    let a = layout.button_alpha;
    let hovered = matches!(state.hover, Some(HitAction::Button));
    let active = hovered || state.panel != Panel::Closed || state.dragging.is_some();

    // Soft shadow rings (fade with the docked alpha).
    fill_circle(
        pm,
        cx,
        cy + 2.0 * layout.u,
        r + 12.0 * layout.u,
        rgb(16, 40, 26, 0.08 * a),
    );
    fill_circle(
        pm,
        cx,
        cy + 1.5 * layout.u,
        r + 6.0 * layout.u,
        rgb(16, 40, 26, 0.14 * a),
    );

    let bg = if active {
        rgb(C_ACCENT.0, C_ACCENT.1, C_ACCENT.2, 0.96 * a)
    } else {
        rgb(C_SURFACE.0, C_SURFACE.1, C_SURFACE.2, 0.94 * a)
    };
    fill_circle(pm, cx, cy, r, bg);
    let border = if active {
        rgb(C_ON_ACCENT.0, C_ON_ACCENT.1, C_ON_ACCENT.2, 0.90 * a)
    } else {
        rgb(C_ACCENT.0, C_ACCENT.1, C_ACCENT.2, 0.85 * a)
    };
    if let Some(circle) = PathBuilder::from_circle(cx, cy, r - 1.4 * layout.u) {
        let stroke = Stroke {
            width: 2.6 * layout.u,
            ..Default::default()
        };
        pm.stroke_path(
            &circle,
            &solid(border),
            &stroke,
            Transform::identity(),
            None,
        );
    }

    // "Tune / sliders" glyph: three horizontal tracks with accent knobs.
    let half = r * 0.52;
    let lw = (r * 0.13).max(2.2);
    let track = if active {
        rgb(C_ON_ACCENT.0, C_ON_ACCENT.1, C_ON_ACCENT.2, 0.96 * a)
    } else {
        rgb(C_TEXT.0, C_TEXT.1, C_TEXT.2, 0.88 * a)
    };
    let knob = if active {
        rgb(C_TEXT.0, C_TEXT.1, C_TEXT.2, 1.0 * a)
    } else {
        rgb(C_ACCENT.0, C_ACCENT.1, C_ACCENT.2, 1.0 * a)
    };
    let ys = [cy - r * 0.36, cy, cy + r * 0.36];
    let knob_x = [cx + half * 0.42, cx - half * 0.45, cx + half * 0.08];
    for i in 0..3 {
        stroke_line(pm, cx - half, ys[i], cx + half, ys[i], lw, track);
    }
    for i in 0..3 {
        fill_circle(pm, knob_x[i], ys[i], r * 0.16, bg);
        fill_circle(pm, knob_x[i], ys[i], r * 0.13, knob);
    }
    let _ = (w, h);
}

fn draw_main_panel(
    pm: &mut PixmapMut,
    w: u32,
    h: u32,
    u: f32,
    state: &OsdState,
    panel: &MainPanelLayout,
) {
    let radius = 18.0 * u;
    draw_shadow_rect(pm, panel.rect, radius, u);
    fill_round_rect(
        pm,
        panel.rect,
        radius,
        rgb(C_SURFACE.0, C_SURFACE.1, C_SURFACE.2, 1.0),
    );
    stroke_round_rect(
        pm,
        panel.rect,
        radius,
        rgb(C_ACCENT.0, C_ACCENT.1, C_ACCENT.2, 0.55),
        2.2 * u,
    );

    // Title row.
    let title_size = 23.0 * u;
    let title_base = panel.title_rect.y + panel.title_rect.h * 0.74;
    draw_text(
        pm.data_mut(),
        w,
        h,
        "Waydeck 串流控制",
        panel.inner.x,
        title_base,
        title_size,
        (C_TEXT.0, C_TEXT.1, C_TEXT.2, 1.0),
        Align::Left,
    );
    let hint_size = 14.0 * u;
    draw_text(
        pm.data_mut(),
        w,
        h,
        "点击空白处收起",
        panel.inner.right(),
        title_base,
        hint_size,
        (C_MUTED.0, C_MUTED.1, C_MUTED.2, 0.95),
        Align::Right,
    );

    // Section captions.
    let caption_size = 15.5 * u;
    for (rect, label) in [
        (&panel.strategy_caption, "串流策略"),
        (&panel.resolution_caption, "分辨率"),
        (&panel.stats_caption, "实时状态"),
    ] {
        draw_text(
            pm.data_mut(),
            w,
            h,
            label,
            rect.x,
            rect.y + rect.h * 0.82,
            caption_size,
            (C_SECONDARY.0, C_SECONDARY.1, C_SECONDARY.2, 1.0),
            Align::Left,
        );
    }

    // Chips.
    for chip in panel
        .strategy_chips
        .iter()
        .chain(panel.resolution_chips.iter())
    {
        draw_chip(pm, w, h, u, state, chip);
    }

    // Virtual keyboard entry row.
    let kb = panel.keyboard_btn;
    let kb_radius = 12.0 * u;
    let kb_hover = matches!(state.hover, Some(HitAction::OpenKeyboard));
    if kb_hover {
        fill_round_rect(
            pm,
            kb,
            kb_radius,
            rgb(C_ACCENT.0, C_ACCENT.1, C_ACCENT.2, 0.20),
        );
    } else {
        fill_round_rect(pm, kb, kb_radius, rgb(255, 255, 255, 0.78));
    }
    stroke_round_rect(
        pm,
        kb,
        kb_radius,
        rgb(C_ACCENT.0, C_ACCENT.1, C_ACCENT.2, 0.72),
        2.0 * u,
    );
    // Keyboard glyph.
    let icon_w = 26.0 * u;
    let icon_h = 17.0 * u;
    let icon_x = kb.x + 16.0 * u;
    let icon_y = kb.y + (kb.h - icon_h) * 0.5;
    let icon_rect = RectF::new(icon_x, icon_y, icon_w, icon_h);
    stroke_round_rect(
        pm,
        icon_rect,
        4.0 * u,
        rgb(C_ACCENT.0, C_ACCENT.1, C_ACCENT.2, 0.98),
        2.2 * u,
    );
    for row in 0..2 {
        for col in 0..4 {
            let dx = icon_x + (5.0 + col as f32 * 5.0) * u;
            let dy = icon_y + (5.5 + row as f32 * 4.5) * u;
            fill_circle(
                pm,
                dx,
                dy,
                1.5 * u,
                rgb(C_ACCENT.0, C_ACCENT.1, C_ACCENT.2, 0.95),
            );
        }
    }
    let kb_label_size = 18.0 * u;
    draw_text(
        pm.data_mut(),
        w,
        h,
        "打开虚拟键盘",
        icon_x + icon_w + 12.0 * u,
        kb.y + kb.h * 0.5 + kb_label_size * 0.36,
        kb_label_size,
        (C_TEXT.0, C_TEXT.1, C_TEXT.2, 1.0),
        Align::Left,
    );
    draw_text(
        pm.data_mut(),
        w,
        h,
        "›",
        kb.right() - 18.0 * u,
        kb.y + kb.h * 0.5 + 21.0 * u * 0.36,
        21.0 * u,
        (C_SECONDARY.0, C_SECONDARY.1, C_SECONDARY.2, 1.0),
        Align::Right,
    );

    // Compact top-center HUD toggle row.
    let hud_btn = panel.hud_btn;
    let hud_radius = 12.0 * u;
    let hud_hover = matches!(state.hover, Some(HitAction::ToggleHud));
    if state.hud_enabled {
        fill_round_rect(
            pm,
            hud_btn,
            hud_radius,
            rgb(C_ACCENT.0, C_ACCENT.1, C_ACCENT.2, 0.16),
        );
    } else if hud_hover {
        fill_round_rect(
            pm,
            hud_btn,
            hud_radius,
            rgb(C_ACCENT.0, C_ACCENT.1, C_ACCENT.2, 0.10),
        );
    } else {
        fill_round_rect(pm, hud_btn, hud_radius, rgb(255, 255, 255, 0.78));
    }
    stroke_round_rect(
        pm,
        hud_btn,
        hud_radius,
        rgb(
            C_ACCENT.0,
            C_ACCENT.1,
            C_ACCENT.2,
            if state.hud_enabled { 0.95 } else { 0.72 },
        ),
        2.0 * u,
    );
    let hud_label_size = 18.0 * u;
    draw_text(
        pm.data_mut(),
        w,
        h,
        "顶部精简信息",
        hud_btn.x + 16.0 * u,
        hud_btn.y + hud_btn.h * 0.5 + hud_label_size * 0.36,
        hud_label_size,
        (C_TEXT.0, C_TEXT.1, C_TEXT.2, 1.0),
        Align::Left,
    );
    let sw_w = 38.0 * u;
    let sw_h = 20.0 * u;
    let sw_x = hud_btn.right() - 18.0 * u - sw_w;
    let sw_y = hud_btn.y + (hud_btn.h - sw_h) * 0.5;
    let sw_rect = RectF::new(sw_x, sw_y, sw_w, sw_h);
    fill_round_rect(
        pm,
        sw_rect,
        sw_h * 0.5,
        if state.hud_enabled {
            rgb(C_ACCENT.0, C_ACCENT.1, C_ACCENT.2, 0.96)
        } else {
            rgb(C_MUTED.0, C_MUTED.1, C_MUTED.2, 0.28)
        },
    );
    let knob_x = if state.hud_enabled {
        sw_rect.right() - sw_h * 0.5
    } else {
        sw_rect.x + sw_h * 0.5
    };
    fill_circle(
        pm,
        knob_x,
        sw_rect.y + sw_h * 0.5,
        sw_h * 0.36,
        rgb(255, 255, 255, 0.98),
    );
    let status_text = if state.hud_enabled {
        "已开启"
    } else {
        "已关闭"
    };
    let status_size = 14.5 * u;
    draw_text(
        pm.data_mut(),
        w,
        h,
        status_text,
        sw_rect.x - 10.0 * u,
        hud_btn.y + hud_btn.h * 0.5 + status_size * 0.36,
        status_size,
        if state.hud_enabled {
            (C_ACCENT.0, C_ACCENT.1, C_ACCENT.2, 1.0)
        } else {
            (C_MUTED.0, C_MUTED.1, C_MUTED.2, 1.0)
        },
        Align::Right,
    );

    // Live stats rows.
    let s = &state.stats;
    let rows = build_stat_rows(s);
    let row_h = panel.stats_rect.h / rows.len().max(1) as f32;
    let label_size = 16.5 * u;
    let value_size = 16.5 * u;
    for (i, (label, value, color)) in rows.iter().enumerate() {
        let row_y = panel.stats_rect.y + i as f32 * row_h;
        let baseline = row_y + row_h * 0.5 + label_size * 0.36;
        draw_text(
            pm.data_mut(),
            w,
            h,
            label,
            panel.stats_rect.x,
            baseline,
            label_size,
            (C_SECONDARY.0, C_SECONDARY.1, C_SECONDARY.2, 1.0),
            Align::Left,
        );
        let fitted = fit_text(value, value_size, panel.stats_rect.w * 0.72);
        draw_text(
            pm.data_mut(),
            w,
            h,
            &fitted,
            panel.stats_rect.right(),
            baseline,
            value_size,
            (color.0, color.1, color.2, 1.0),
            Align::Right,
        );
        if i + 1 < rows.len() {
            let sep_y = row_y + row_h;
            stroke_line(
                pm,
                panel.stats_rect.x,
                sep_y,
                panel.stats_rect.right(),
                sep_y,
                1.5 * u,
                rgb(C_ACCENT.0, C_ACCENT.1, C_ACCENT.2, 0.26),
            );
        }
    }
}

fn draw_chip(pm: &mut PixmapMut, w: u32, h: u32, u: f32, state: &OsdState, chip: &ChipLayout) {
    let hovered = match state.hover {
        Some(HitAction::Strategy(v)) => chip.value == v,
        Some(HitAction::Resolution(v)) => chip.value == v,
        _ => false,
    };
    let radius = 10.0 * u;
    if chip.active {
        fill_round_rect(
            pm,
            chip.rect,
            radius,
            rgb(C_ACCENT.0, C_ACCENT.1, C_ACCENT.2, 0.98),
        );
    } else if hovered {
        fill_round_rect(
            pm,
            chip.rect,
            radius,
            rgb(C_ACCENT.0, C_ACCENT.1, C_ACCENT.2, 0.18),
        );
    } else {
        fill_round_rect(pm, chip.rect, radius, rgb(255, 255, 255, 0.82));
    }
    if !chip.active {
        stroke_round_rect(
            pm,
            chip.rect,
            radius,
            rgb(C_ACCENT.0, C_ACCENT.1, C_ACCENT.2, 0.34),
            1.6 * u,
        );
    }
    let size = 17.5 * u;
    let baseline = chip.rect.y + chip.rect.h * 0.5 + size * 0.36;
    let color = if chip.active { C_ON_ACCENT } else { C_TEXT };
    let text = fit_text(chip.label, size, chip.rect.w - 10.0 * u);
    draw_text(
        pm.data_mut(),
        w,
        h,
        &text,
        chip.rect.x + chip.rect.w * 0.5,
        baseline,
        size,
        (color.0, color.1, color.2, 1.0),
        Align::Center,
    );
}

fn build_stat_rows(s: &OsdStats) -> Vec<(&'static str, String, (u8, u8, u8))> {
    let bitrate = if s.bitrate_kbps == 0 && s.cap_bitrate_kbps == 0 {
        "--".to_owned()
    } else if s.cap_bitrate_kbps > 0 {
        format!(
            "{:.1} / {:.0} Mbps",
            s.bitrate_kbps as f32 / 1000.0,
            s.cap_bitrate_kbps as f32 / 1000.0
        )
    } else {
        format!("{:.1} Mbps", s.bitrate_kbps as f32 / 1000.0)
    };
    let resolution = if s.stream_w == 0 || s.stream_h == 0 {
        "--".to_owned()
    } else {
        format!("{} × {}", s.stream_w, s.stream_h)
    };
    let refresh = if s.target_fps == 0 {
        "--".to_owned()
    } else {
        format!(
            "{} Hz · 实测 {:.1} fps",
            s.target_fps,
            s.actual_fps_pm as f32 / 100.0
        )
    };
    let latency = if s.host_latency_us == 0 {
        "--".to_owned()
    } else {
        format!("{:.1} ms", s.host_latency_us as f32 / 1000.0)
    };
    let (q_color, quality) = match s.quality {
        NetQuality::Unknown => (C_SECONDARY, "--".to_owned()),
        NetQuality::Excellent => (C_GOOD, format!("优秀 · 丢包 {} 次/3s", s.quality_detail)),
        NetQuality::Good => (C_GOOD, format!("良好 · 丢包 {} 次/3s", s.quality_detail)),
        NetQuality::Fair => (C_WARN, format!("一般 · 丢包 {} 次/3s", s.quality_detail)),
        NetQuality::Poor => (C_BAD, format!("较差 · 丢包 {} 次/3s", s.quality_detail)),
    };
    vec![
        ("实时码率", bitrate, C_TEXT),
        ("分辨率", resolution, C_TEXT),
        ("刷新率", refresh, C_TEXT),
        ("延迟", latency, C_TEXT),
        ("网络质量", quality, q_color),
    ]
}

fn draw_stats_hud(pm: &mut PixmapMut, w: u32, h: u32, state: &OsdState, hud: &StatsHudLayout) {
    let s = &state.stats;
    let bitrate = if s.bitrate_kbps == 0 && s.cap_bitrate_kbps == 0 {
        "--".to_owned()
    } else if s.cap_bitrate_kbps > 0 {
        format!(
            "{:.1}/{:.1} Mbps",
            s.bitrate_kbps as f32 / 1000.0,
            s.cap_bitrate_kbps as f32 / 1000.0
        )
    } else {
        format!("{:.1} Mbps", s.bitrate_kbps as f32 / 1000.0)
    };
    let latency = if s.host_latency_us == 0 {
        "--".to_owned()
    } else {
        format!("{:.1} ms", s.host_latency_us as f32 / 1000.0)
    };
    let fps = if s.actual_fps_pm > 0 {
        format!("{:.1} FPS", s.actual_fps_pm as f32 / 100.0)
    } else if s.target_fps > 0 {
        format!("{} FPS", s.target_fps)
    } else {
        "--".to_owned()
    };
    let (q_color, quality) = match s.quality {
        NetQuality::Unknown => (C_SECONDARY, "--"),
        NetQuality::Excellent => (C_GOOD, "优秀"),
        NetQuality::Good => (C_GOOD, "良好"),
        NetQuality::Fair => (C_WARN, "一般"),
        NetQuality::Poor => (C_BAD, "较差"),
    };
    let items: [(&str, String, (u8, u8, u8)); 4] = [
        ("码率 ", bitrate, C_TEXT),
        ("延迟 ", latency, C_TEXT),
        ("帧率 ", fps, C_TEXT),
        ("网络 ", quality.to_owned(), q_color),
    ];
    let sep = "  ·  ";
    let min_font = 9.0 * hud.scale;
    let mut font = 15.0 * hud.scale;
    let pad = 10.0 * hud.scale;
    let line_width = |font: f32| -> f32 {
        let sep_w = text_width(sep, font);
        items
            .iter()
            .map(|(label, value, _)| text_width(label, font) + text_width(value, font))
            .sum::<f32>()
            + sep_w * (items.len() as f32 - 1.0)
    };
    while font > min_font && line_width(font) > hud.rect.w - 2.0 * pad {
        font = (font - 0.5 * hud.scale).max(min_font);
    }
    let content_w = line_width(font);
    let bg_w = (content_w + 2.0 * pad).min(hud.rect.w);
    let bg_h = (font * 1.75).min(hud.rect.h);
    let bg = RectF::new(
        (w as f32 - bg_w) * 0.5,
        hud.rect.y + (hud.rect.h - bg_h) * 0.5,
        bg_w,
        bg_h,
    );
    // Keep the HUD unobtrusive: a flat, semi-transparent light-gray rectangle with no
    // capsule shape or accent border.
    fill_round_rect(pm, bg, 0.0, rgb(190, 190, 190, 0.40));
    let baseline = bg.y + bg.h * 0.5 + font * 0.36;
    let mut x = bg.x + pad;
    let sep_w = text_width(sep, font);
    for (i, (label, value, color)) in items.iter().enumerate() {
        if i > 0 {
            draw_text(
                pm.data_mut(),
                w,
                h,
                sep,
                x,
                baseline,
                font,
                (C_MUTED.0, C_MUTED.1, C_MUTED.2, 0.95),
                Align::Left,
            );
            x += sep_w;
        }
        let label_w = draw_text(
            pm.data_mut(),
            w,
            h,
            label,
            x,
            baseline,
            font,
            (C_SECONDARY.0, C_SECONDARY.1, C_SECONDARY.2, 1.0),
            Align::Left,
        );
        x += label_w;
        let value_w = draw_text(
            pm.data_mut(),
            w,
            h,
            value,
            x,
            baseline,
            font,
            (color.0, color.1, color.2, 1.0),
            Align::Left,
        );
        x += value_w;
    }
}

fn draw_keyboard(
    pm: &mut PixmapMut,
    w: u32,
    h: u32,
    u: f32,
    state: &OsdState,
    kb: &KeyboardLayout,
) {
    let radius = 18.0 * u;
    draw_shadow_rect(pm, kb.rect, radius, u);
    fill_round_rect(
        pm,
        kb.rect,
        radius,
        rgb(C_SURFACE_ALT.0, C_SURFACE_ALT.1, C_SURFACE_ALT.2, 1.0),
    );
    stroke_round_rect(
        pm,
        kb.rect,
        radius,
        rgb(C_ACCENT.0, C_ACCENT.1, C_ACCENT.2, 0.55),
        2.2 * u,
    );

    let header_size = 18.0 * u;
    let header_base = kb.header_rect.y + kb.header_rect.h * 0.74;
    draw_text(
        pm.data_mut(),
        w,
        h,
        "虚拟键盘",
        kb.header_rect.x,
        header_base,
        header_size,
        (C_TEXT.0, C_TEXT.1, C_TEXT.2, 1.0),
        Align::Left,
    );
    let hint_size = 14.0 * u;
    draw_text(
        pm.data_mut(),
        w,
        h,
        "点击键盘外区域收起",
        kb.header_rect.right(),
        header_base,
        hint_size,
        (C_MUTED.0, C_MUTED.1, C_MUTED.2, 0.95),
        Align::Right,
    );

    let keys = keyboard::flat_keys();
    for kl in &kb.keys {
        let Some(def) = keys.get(kl.key_index).copied() else {
            continue;
        };
        let pressed = state.pressed_key == Some(kl.key_index);
        let sticky_shift = def.kind == KeyKind::Shift && state.shift_on;
        let hovered = state.hover == Some(HitAction::Key(kl.key_index));
        let r = kl.rect;

        let (bg, fg) = if pressed {
            (rgb(C_ACCENT.0, C_ACCENT.1, C_ACCENT.2, 0.98), C_ON_ACCENT)
        } else if sticky_shift {
            (rgb(C_ACCENT.0, C_ACCENT.1, C_ACCENT.2, 0.88), C_ON_ACCENT)
        } else if hovered {
            (rgb(C_ACCENT.0, C_ACCENT.1, C_ACCENT.2, 0.24), C_TEXT)
        } else {
            match def.kind {
                KeyKind::Char => (rgb(255, 255, 255, 0.92), C_TEXT),
                _ => (rgb(C_ACCENT.0, C_ACCENT.1, C_ACCENT.2, 0.12), C_SECONDARY),
            }
        };
        let key_radius = 8.0 * u;
        fill_round_rect(pm, r, key_radius, bg);
        if !pressed && !sticky_shift {
            stroke_round_rect(
                pm,
                r,
                key_radius,
                rgb(C_ACCENT.0, C_ACCENT.1, C_ACCENT.2, 0.32),
                1.6 * u,
            );
        }
        if def.kind == KeyKind::Shift && state.shift_on {
            fill_circle(
                pm,
                r.right() - 7.0 * u,
                r.y + 7.0 * u,
                2.6 * u,
                rgb(C_ON_ACCENT.0, C_ON_ACCENT.1, C_ON_ACCENT.2, 0.98),
            );
        }

        let label: &str = match def.shifted {
            Some(shifted) if state.shift_on => shifted,
            _ => def.label,
        };
        let is_special = def.kind != KeyKind::Char;
        let size = if is_special { 15.5 * u } else { 20.0 * u };
        let fitted = fit_text(label, size, r.w - 8.0 * u);
        let baseline = r.y + r.h * 0.5 + size * 0.355;
        draw_text(
            pm.data_mut(),
            w,
            h,
            &fitted,
            r.x + r.w * 0.5,
            baseline,
            size,
            (fg.0, fg.1, fg.2, 1.0),
            Align::Center,
        );
    }
}
