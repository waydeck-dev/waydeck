use std::collections::BTreeMap;
use std::env;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::OnceLock;
use std::thread;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use waydeck_proto::{AppInfo, AppLifecycleState, AppList, AppStatus};
use serde::{Deserialize, Serialize};
use tracing::{info, warn};

use crate::plugins::PluginCatalog;

#[derive(Debug, Clone, Default)]
pub struct SessionLaunchContext {
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub fps: Option<u32>,
    pub web_port: Option<u16>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppEntry {
    pub id: String,
    pub title: String,
    #[serde(default = "default_category")]
    pub category: String,
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub working_dir: Option<String>,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub cover: Option<String>,
    /// Wrap the launcher in `dbus-run-session` (default: `true`) so single-instance GTK/Qt
    /// launchers like Lutris run cleanly isolated from any host desktop (and work with no desktop).
    #[serde(default = "default_true")]
    pub isolated_dbus: bool,
}

fn default_category() -> String {
    "Launcher".into()
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct AppsTomlFile {
    #[serde(default)]
    apps: Vec<AppEntry>,
}

#[derive(Debug, Clone)]
pub struct AppCatalog {
    entries: Vec<AppEntry>,
    config_path: PathBuf,
}

impl AppCatalog {
    /// Load app catalog from explicit path, `$XDG_CONFIG_HOME/waydeck/apps.toml`,
    /// `~/.config/waydeck/apps.toml`, or built-in defaults (`lutris` and `steam`).
    pub fn load(explicit_path: Option<&Path>) -> Result<Self> {
        if let Some(p) = explicit_path {
            return Self::load_file(p);
        }
        let target = default_config_path()
            .unwrap_or_else(|| default_state_dir().join("apps.toml"));
        if target.exists() {
            info!(path = %target.display(), "loading Waydeck app catalog");
            return Self::load_file(&target);
        }
        Ok(Self {
            entries: builtin_default_apps(),
            config_path: target,
        })
    }

    fn load_file(path: &Path) -> Result<Self> {
        let raw = std::fs::read_to_string(path)
            .with_context(|| format!("failed reading apps config {}", path.display()))?;
        let parsed: AppsTomlFile = toml::from_str(&raw)
            .with_context(|| format!("failed parsing TOML apps config {}", path.display()))?;
        if parsed.apps.is_empty() {
            warn!(path = %path.display(), "apps config has no [[apps]] entries; falling back to defaults");
            return Ok(Self {
                entries: builtin_default_apps(),
                config_path: path.to_path_buf(),
            });
        }
        Ok(Self {
            entries: parsed.apps,
            config_path: path.to_path_buf(),
        })
    }

    pub fn config_path(&self) -> &Path {
        &self.config_path
    }

    pub fn entries(&self) -> &[AppEntry] {
        &self.entries
    }

    pub fn find(&self, id: &str) -> Option<&AppEntry> {
        self.entries.iter().find(|e| e.id == id)
    }

    /// Insert a new app entry or replace an existing entry with the same `id`.
    pub fn upsert(&mut self, entry: AppEntry) {
        if let Some(existing) = self.entries.iter_mut().find(|e| e.id == entry.id) {
            *existing = entry;
        } else {
            self.entries.push(entry);
        }
    }

    /// Remove an app entry by `id`. Returns `true` if removed.
    pub fn remove(&mut self, id: &str) -> bool {
        let before = self.entries.len();
        self.entries.retain(|e| e.id != id);
        self.entries.len() != before
    }

    /// Persist the catalog back to `self.config_path` as TOML.
    pub fn save(&self) -> Result<()> {
        if let Some(parent) = self.config_path.parent() {
            std::fs::create_dir_all(parent).with_context(|| {
                format!("failed creating config dir {}", parent.display())
            })?;
        }
        let payload = AppsTomlFile {
            apps: self.entries.clone(),
        };
        let toml_text = toml::to_string_pretty(&payload)
            .context("failed serializing Waydeck apps catalog to TOML")?;
        std::fs::write(&self.config_path, toml_text).with_context(|| {
            format!("failed writing apps config {}", self.config_path.display())
        })?;
        info!(path = %self.config_path.display(), count = self.entries.len(), "saved Waydeck app catalog");
        Ok(())
    }

    pub fn to_proto_list(&self, active_app_id: Option<&str>) -> AppList {
        let apps = self
            .entries
            .iter()
            .map(|e| AppInfo {
                id: e.id.clone(),
                title: e.title.clone(),
                category: e.category.clone(),
                available: is_executable_available(&e.command),
                running: active_app_id == Some(e.id.as_str()),
            })
            .collect();
        AppList {
            active_app_id: active_app_id.map(str::to_owned),
            apps,
        }
    }
}

fn default_config_path() -> Option<PathBuf> {
    if let Ok(xdg) = env::var("XDG_CONFIG_HOME")
        && !xdg.is_empty()
    {
        return Some(PathBuf::from(xdg).join("waydeck/apps.toml"));
    }
    env::var("HOME")
        .ok()
        .map(|h| PathBuf::from(h).join(".config/waydeck/apps.toml"))
}

pub fn default_state_dir() -> PathBuf {
    if let Ok(xdg) = env::var("XDG_STATE_HOME")
        && !xdg.is_empty()
    {
        return PathBuf::from(xdg).join("waydeck");
    }
    if let Ok(home) = env::var("HOME")
        && !home.is_empty()
    {
        return PathBuf::from(home).join(".local/state/waydeck");
    }
    PathBuf::from("/tmp/waydeck")
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn wrap_text_chars(text: &str, max_chars: usize, max_lines: usize) -> Vec<String> {
    let trimmed = text.trim();
    if trimmed.is_empty() || max_lines == 0 {
        return Vec::new();
    }
    let mut lines: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut count = 0usize;

    for word in trimmed.split_whitespace() {
        let wlen = word.chars().count();
        if current.is_empty() {
            if wlen > max_chars {
                let chars: Vec<char> = word.chars().collect();
                let mut i = 0;
                while i < chars.len() {
                    if lines.len() + 1 == max_lines && i + max_chars < chars.len() {
                        let slice: String = chars[i..i + max_chars.saturating_sub(1)].iter().collect();
                        lines.push(format!("{slice}…"));
                        return lines;
                    }
                    let end = (i + max_chars).min(chars.len());
                    lines.push(chars[i..end].iter().collect());
                    if lines.len() >= max_lines {
                        return lines;
                    }
                    i = end;
                }
            } else {
                current.push_str(word);
                count = wlen;
            }
        } else if count + 1 + wlen <= max_chars {
            current.push(' ');
            current.push_str(word);
            count += 1 + wlen;
        } else {
            lines.push(std::mem::take(&mut current));
            if lines.len() >= max_lines {
                if let Some(last) = lines.last_mut()
                    && !last.ends_with('…')
                {
                    let mut chars: Vec<char> = last.chars().collect();
                    if chars.len() >= max_chars {
                        chars.truncate(max_chars.saturating_sub(1));
                    }
                    *last = format!("{}…", chars.into_iter().collect::<String>());
                }
                return lines;
            }
            current.push_str(word);
            count = wlen;
        }
    }
    if !current.is_empty() && lines.len() < max_lines {
        lines.push(current);
    }
    lines
}

fn box_art_cache_key(title: &str, category: &str, description: &str, cover_path: Option<&Path>) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for part in [
        title,
        category,
        description,
        cover_path.and_then(|p| p.to_str()).unwrap_or(""),
    ] {
        for b in part.bytes() {
            h ^= b as u64;
            h = h.wrapping_mul(0x100000001b3);
        }
        h ^= 0xff;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

fn find_system_app_icon(id: &str) -> Option<PathBuf> {
    let specific: &[&str] = match id {
        "steam" => &[
            "/usr/share/icons/hicolor/256x256/apps/steam.png",
            "/usr/share/icons/hicolor/128x128/apps/steam.png",
            "/usr/share/icons/Papirus/48x48/apps/steam.svg",
            "/usr/share/pixmaps/steam.png",
        ],
        "lutris" => &[
            "/usr/share/icons/hicolor/scalable/apps/net.lutris.Lutris.svg",
            "/usr/share/icons/hicolor/128x128/apps/net.lutris.Lutris.png",
            "/usr/share/icons/Papirus/48x48/apps/lutris.svg",
            "/usr/share/pixmaps/lutris.png",
        ],
        "kde-desktop" => &[
            "/usr/share/icons/breeze/places/64/start-here-kde-plasma.svg",
            "/usr/share/icons/breeze/places/64/start-here-kde.svg",
        ],
        "heroic" => &[
            "/usr/share/icons/hicolor/scalable/apps/com.heroicgameslauncher.hgl.svg",
            "/usr/share/icons/hicolor/256x256/apps/heroic.png",
            "/usr/share/icons/hicolor/128x128/apps/heroic.png",
        ],
        "retroarch" => &[
            "/usr/share/icons/hicolor/scalable/apps/com.libretro.RetroArch.svg",
            "/usr/share/icons/hicolor/256x256/apps/retroarch.png",
        ],
        _ => &[],
    };
    for p in specific {
        let pb = PathBuf::from(p);
        if pb.is_file() {
            return Some(pb);
        }
    }
    let generic = [
        format!("/usr/share/icons/hicolor/scalable/apps/{id}.svg"),
        format!("/usr/share/icons/hicolor/256x256/apps/{id}.png"),
        format!("/usr/share/icons/hicolor/128x128/apps/{id}.png"),
        format!("/usr/share/icons/Papirus/48x48/apps/{id}.svg"),
        format!("/usr/share/pixmaps/{id}.png"),
    ];
    for p in generic {
        let pb = PathBuf::from(p);
        if pb.is_file() {
            return Some(pb);
        }
    }
    None
}

pub(crate) fn base64_encode(input: &[u8]) -> String {
    const LUT: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(LUT[((triple >> 18) & 0x3f) as usize] as char);
        out.push(LUT[((triple >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            out.push(LUT[((triple >> 6) & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(LUT[(triple & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

fn icon_to_data_uri(path: &Path) -> Option<String> {
    let bytes = std::fs::read(path).ok()?;
    if bytes.is_empty() {
        return None;
    }
    let mime = match path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .as_deref()
    {
        Some("svg") => "image/svg+xml",
        Some("png") => "image/png",
        Some("jpg") | Some("jpeg") => "image/jpeg",
        Some("webp") => "image/webp",
        _ => return None,
    };
    Some(format!("data:{mime};base64,{}", base64_encode(&bytes)))
}

/// Generate (and cache on disk) a crisp 600x800 PNG box-art cover for Moonlight `/appasset`.
/// If `cover_path` is provided and points to a valid PNG or SVG file, it is used directly
/// (SVG rendered via `rsvg-convert`). Otherwise a clean card with the real system app logo
/// (when available), `title`, `category`, and `description` is rendered.
pub fn render_app_box_art(
    id: &str,
    title: &str,
    category: &str,
    description: &str,
    cover_path: Option<&Path>,
) -> Option<Vec<u8>> {
    // 1. Prefer explicit custom cover image if present.
    if let Some(cp) = cover_path
        && cp.is_file()
    {
        if cp
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("svg"))
        {
            let assets_dir = default_state_dir().join("assets");
            let _ = std::fs::create_dir_all(&assets_dir);
            let svg_bytes = std::fs::read_to_string(cp).unwrap_or_default();
            let hash = box_art_cache_key(title, category, &svg_bytes, Some(cp));
            let png_path = assets_dir.join(format!("{id}-cover-{hash:016x}.png"));
            if let Ok(bytes) = std::fs::read(&png_path)
                && bytes.len() > 256
            {
                return Some(bytes);
            }
            let status = Command::new("rsvg-convert")
                .args(["-w", "600", "-h", "800", "-o", png_path.to_str()?, cp.to_str()?])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .ok()?;
            if status.success()
                && let Ok(bytes) = std::fs::read(&png_path)
            {
                return Some(bytes);
            }
        } else if let Ok(bytes) = std::fs::read(cp)
            && !bytes.is_empty()
        {
            return Some(bytes);
        }
    }

    // 2. Fallback: generate a card using the real system app icon (if installed), plus title,
    // category, and description.
    let icon_path = find_system_app_icon(id);
    let assets_dir = default_state_dir().join("assets");
    let _ = std::fs::create_dir_all(&assets_dir);
    let hash = box_art_cache_key(title, category, description, icon_path.as_deref());
    let png_path = assets_dir.join(format!("{id}-v4-{hash:016x}.png"));
    if let Ok(bytes) = std::fs::read(&png_path)
        && bytes.len() > 256
    {
        return Some(bytes);
    }

    let fallback_glyph = title
        .chars()
        .find(|c| c.is_alphanumeric())
        .or_else(|| id.chars().find(|c| c.is_alphanumeric()))
        .unwrap_or('W')
        .to_ascii_uppercase()
        .to_string();

    let (accent, accent_dark, glyph) = match id {
        "steam" => ("#38bdf8", "#0c4a6e", "S"),
        "lutris" => ("#f59e0b", "#78350f", "L"),
        "vkcube" => ("#34d399", "#064e3b", "V"),
        "test-pattern" => ("#a78bfa", "#3b0764", "T"),
        "kde-desktop" => ("#2dd4bf", "#134e4a", "K"),
        "heroic" => ("#f472b6", "#831843", "H"),
        "retroarch" => ("#fb7185", "#881337", "R"),
        _ => ("#38bdf8", "#1e3a5f", fallback_glyph.as_str()),
    };

    let emblem_svg = if let Some(ref ip) = icon_path
        && let Some(data_uri) = icon_to_data_uri(ip)
    {
        format!(
            r##"<circle cx="300" cy="275" r="185" fill="url(#glow)"/>
  <image href="{data_uri}" x="165" y="140" width="270" height="270" preserveAspectRatio="xMidYMid meet"/>"##
        )
    } else if id == "test-pattern" {
        r##"<circle cx="300" cy="275" r="175" fill="url(#glow)"/>
  <rect x="172" y="172" width="256" height="206" rx="28" fill="#1e1b4b" fill-opacity="0.72" stroke="#a78bfa" stroke-width="5"/>
  <path d="M 262 222 L 368 275 L 262 328 Z" fill="#e9d5ff"/>"##
            .to_owned()
    } else {
        format!(
            r##"<circle cx="300" cy="285" r="142" fill="url(#glow)" stroke="{accent}" stroke-opacity="0.45" stroke-width="3"/>
  <text x="300" y="331" text-anchor="middle" font-family="Inter, sans-serif" font-size="132" font-weight="800" fill="#f8fafc">{glyph}</text>"##
        )
    };

    let safe_title_lines = wrap_text_chars(title, 15, 2);
    let safe_cat = xml_escape(category);
    let desc_source = if description.trim().is_empty() {
        match category.to_ascii_lowercase().as_str() {
            "desktop" => "Nested headless Wayland desktop",
            "diagnostic" => "Streaming latency & smoothness check",
            _ => "Game launcher & streaming app",
        }
    } else {
        description.trim()
    };
    let desc_lines = wrap_text_chars(desc_source, 30, 2);

    let title_svg = match safe_title_lines.len() {
        0 => String::new(),
        1 => format!(
            r##"<text x="52" y="622" font-family="Inter, Noto Sans CJK SC, sans-serif" font-size="46" font-weight="700" fill="#f1f5f9">{}</text>"##,
            xml_escape(&safe_title_lines[0])
        ),
        _ => format!(
            r##"<text x="52" y="592" font-family="Inter, Noto Sans CJK SC, sans-serif" font-size="42" font-weight="700" fill="#f1f5f9">{}</text>
               <text x="52" y="644" font-family="Inter, Noto Sans CJK SC, sans-serif" font-size="42" font-weight="700" fill="#e2e8f0">{}</text>"##,
            xml_escape(&safe_title_lines[0]),
            xml_escape(&safe_title_lines[1])
        ),
    };

    let desc_start_y = if safe_title_lines.len() > 1 { 696 } else { 678 };
    let mut desc_svg = String::new();
    for (i, line) in desc_lines.iter().enumerate() {
        let y = desc_start_y + (i as i32) * 30;
        desc_svg.push_str(&format!(
            r##"<text x="52" y="{y}" font-family="Inter, Noto Sans CJK SC, sans-serif" font-size="21" fill="#cbd5e1">{}</text>"##,
            xml_escape(line)
        ));
    }

    let svg = format!(
        r##"<svg xmlns="http://www.w3.org/2000/svg" width="600" height="800" viewBox="0 0 600 800">
  <defs>
    <linearGradient id="bg" x1="0" y1="0" x2="1" y2="1">
      <stop offset="0%" stop-color="#141c28"/>
      <stop offset="55%" stop-color="{accent_dark}"/>
      <stop offset="100%" stop-color="#0b1017"/>
    </linearGradient>
    <radialGradient id="glow" cx="50%" cy="50%" r="50%">
      <stop offset="0%" stop-color="{accent}" stop-opacity="0.28"/>
      <stop offset="100%" stop-color="{accent}" stop-opacity="0"/>
    </radialGradient>
  </defs>
  <rect width="600" height="800" fill="url(#bg)"/>
  <rect x="0" y="0" width="600" height="10" fill="{accent}"/>
  {emblem_svg}
  <rect x="52" y="492" width="156" height="38" rx="19" fill="{accent}" fill-opacity="0.22" stroke="{accent}" stroke-opacity="0.55" stroke-width="1.5"/>
  <text x="130" y="517" text-anchor="middle" font-family="Inter, sans-serif" font-size="19" font-weight="600" fill="{accent}">{safe_cat}</text>
  {title_svg}
  {desc_svg}
</svg>"##
    );

    let svg_path = assets_dir.join(format!("{id}-v4-{hash:016x}.svg"));
    if std::fs::write(&svg_path, svg).is_err() {
        return None;
    }

    let status = Command::new("rsvg-convert")
        .args([
            "-w",
            "600",
            "-h",
            "800",
            "-o",
            png_path.to_str()?,
            svg_path.to_str()?,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .ok()?;
    let _ = std::fs::remove_file(&svg_path);
    if !status.success() {
        return None;
    }
    std::fs::read(&png_path).ok()
}

pub fn is_executable_available(cmd: &str) -> bool {
    let p = Path::new(cmd);
    if p.components().count() > 1 {
        return is_exec_file(p);
    }
    if let Ok(path_var) = env::var("PATH") {
        for dir in env::split_paths(&path_var) {
            if is_exec_file(&dir.join(cmd)) {
                return true;
            }
        }
    }
    false
}

fn is_exec_file(p: &Path) -> bool {
    std::fs::metadata(p)
        .map(|m| m.is_file() && (m.permissions().mode() & 0o111) != 0)
        .unwrap_or(false)
}

fn resolve_helper_script(name: &str, repo_fallback: &str) -> String {
    for prefix in ["/usr/share/waydeck", "/usr/local/share/waydeck"] {
        let candidate = Path::new(prefix).join(name);
        if is_exec_file(&candidate) {
            return candidate.to_string_lossy().into_owned();
        }
    }
    repo_fallback.to_owned()
}

fn builtin_default_apps() -> Vec<AppEntry> {
    let steam_script = resolve_helper_script(
        "start-steam-bigpicture.sh",
        concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../deploy/start-steam-bigpicture.sh"
        ),
    );
    vec![
        AppEntry {
            id: "lutris".into(),
            title: "Lutris".into(),
            category: "Launcher".into(),
            command: "lutris".into(),
            args: vec![],
            env: BTreeMap::new(),
            working_dir: None,
            description: "Unified Linux game library & Wine/Proton runner".into(),
            cover: None,
            isolated_dbus: true,
        },
        AppEntry {
            id: "steam".into(),
            title: "Steam Big Picture".into(),
            category: "Launcher".into(),
            command: steam_script,
            args: vec![],
            env: BTreeMap::new(),
            working_dir: None,
            description: "Steam gamepad UI for couch & handheld streaming".into(),
            cover: None,
            isolated_dbus: true,
        },
    ]
}

struct RunningApp {
    id: String,
    is_plugin: bool,
    child: Child,
    _audio_isolation: Option<GamepadAudioIsolationGuard>,
}

/// Saved PipeWire/PulseAudio card profile so we can restore host gamepad audio devices
/// (e.g. DualSense 4ch USB audio haptics) when the isolated session stops.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedAudioCardProfile {
    pub card_name: String,
    pub previous_profile: String,
}

/// RAII guard that restores host gamepad PipeWire/PulseAudio card profiles on drop.
#[derive(Debug)]
pub struct GamepadAudioIsolationGuard {
    saved_cards: Vec<SavedAudioCardProfile>,
}

impl Drop for GamepadAudioIsolationGuard {
    fn drop(&mut self) {
        let failed = restore_gamepad_audio_cards(&self.saved_cards);
        persist_pending_audio_cards(&failed);
    }
}

fn isolated_audio_cards_state_path() -> PathBuf {
    default_state_dir().join("isolated-audio-cards.json")
}

fn read_pending_audio_cards() -> Vec<SavedAudioCardProfile> {
    let path = isolated_audio_cards_state_path();
    let Ok(raw) = std::fs::read_to_string(&path) else {
        return Vec::new();
    };
    serde_json::from_str::<Vec<SavedAudioCardProfile>>(&raw).unwrap_or_default()
}

fn persist_pending_audio_cards(cards: &[SavedAudioCardProfile]) {
    let path = isolated_audio_cards_state_path();
    if cards.is_empty() {
        let _ = std::fs::remove_file(&path);
        return;
    }
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(serialized) = serde_json::to_string(cards) {
        let _ = std::fs::write(&path, serialized);
    }
}

fn set_pactl_card_profile(card_name: &str, profile: &str) -> bool {
    Command::new("pactl")
        .args(["set-card-profile", card_name, profile])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// Restore saved card profiles and return any entries that failed to restore
/// (e.g. controller temporarily unplugged) so callers can keep retrying them.
fn restore_gamepad_audio_cards(cards: &[SavedAudioCardProfile]) -> Vec<SavedAudioCardProfile> {
    let mut failed = Vec::new();
    for card in cards {
        if set_pactl_card_profile(&card.card_name, &card.previous_profile) {
            info!(
                card = %card.card_name,
                profile = %card.previous_profile,
                "restored host gamepad PipeWire/PulseAudio card profile"
            );
        } else {
            warn!(
                card = %card.card_name,
                profile = %card.previous_profile,
                "failed restoring host gamepad PipeWire/PulseAudio card profile; will retry later"
            );
            failed.push(card.clone());
        }
    }
    failed
}

/// Restore any host gamepad PipeWire/PulseAudio card profiles left disabled by a prior crash.
/// Entries that still cannot be restored (e.g. device not currently plugged in) are retained.
pub fn restore_leftover_gamepad_audio_cards() {
    let cards = read_pending_audio_cards();
    if cards.is_empty() || !is_executable_available("pactl") {
        return;
    }
    let failed = restore_gamepad_audio_cards(&cards);
    persist_pending_audio_cards(&failed);
}

fn parse_hex_u16(s: &str) -> Option<u16> {
    let trimmed = s.trim();
    let hex = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
        .unwrap_or(trimmed);
    u16::from_str_radix(hex, 16).ok()
}

fn parse_gamepad_audio_cards_from_pactl_json(
    json_text: &str,
    vid_pids: &[(u16, u16)],
) -> Vec<SavedAudioCardProfile> {
    let Ok(serde_json::Value::Array(cards)) = serde_json::from_str(json_text) else {
        return Vec::new();
    };
    let mut matched = Vec::new();
    for card in cards {
        let Some(card_name) = card.get("name").and_then(|v| v.as_str()) else {
            continue;
        };
        let Some(active_profile) = card.get("active_profile").and_then(|v| v.as_str()) else {
            continue;
        };
        if active_profile.is_empty() || active_profile == "off" {
            continue;
        }
        let has_off_profile = card
            .get("profiles")
            .and_then(|v| v.as_object())
            .is_some_and(|m| m.contains_key("off"));
        if !has_off_profile {
            continue;
        }

        let props = card.get("properties");
        let form_factor = props
            .and_then(|p| p.get("device.form_factor"))
            .and_then(|v| v.as_str());
        let desc = props
            .and_then(|p| p.get("device.description"))
            .and_then(|v| v.as_str())
            .or_else(|| {
                props
                    .and_then(|p| p.get("alsa.card_name"))
                    .and_then(|v| v.as_str())
            })
            .unwrap_or("");
        let vid = props
            .and_then(|p| p.get("device.vendor.id"))
            .and_then(|v| v.as_str())
            .and_then(parse_hex_u16);
        let pid = props
            .and_then(|p| p.get("device.product.id"))
            .and_then(|v| v.as_str())
            .and_then(parse_hex_u16);

        let matches_vid_pid = matches!((vid, pid), (Some(v), Some(p)) if vid_pids.contains(&(v, p)));
        let is_gamepad_card = form_factor == Some("controller")
            || matches_vid_pid
            || looks_like_gamepad_name(desc)
            || looks_like_gamepad_name(card_name);

        if is_gamepad_card {
            matched.push(SavedAudioCardProfile {
                card_name: card_name.to_owned(),
                previous_profile: active_profile.to_owned(),
            });
        }
    }
    matched
}

/// Temporarily set physical host gamepad PipeWire/PulseAudio cards (e.g. DualSense 4ch audio haptics)
/// to `off` for the lifetime of the returned guard, so Proton (`winepulse.drv`) and PipeWire/PulseAudio
/// apps inside `bwrap` cannot enumerate or send haptic audio to host controllers.
pub fn isolate_host_gamepad_audio_cards(
    vid_pids: &[(u16, u16)],
) -> Option<GamepadAudioIsolationGuard> {
    if !is_executable_available("pactl") {
        return None;
    }
    let out = Command::new("pactl")
        .args(["-f", "json", "list", "cards"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let json_text = String::from_utf8_lossy(&out.stdout);
    let candidates = parse_gamepad_audio_cards_from_pactl_json(&json_text, vid_pids);
    if candidates.is_empty() {
        return None;
    }

    // Preserve any prior pending entries so an interrupted session never loses the original profile.
    let mut pending = read_pending_audio_cards();
    for card in &candidates {
        if !pending.iter().any(|p| p.card_name == card.card_name) {
            pending.push(card.clone());
        }
    }
    // Persist BEFORE flipping profiles to `off` so a crash mid-switch can still restore them.
    persist_pending_audio_cards(&pending);

    let mut disabled = Vec::new();
    let mut kept_pending = read_pending_audio_cards();
    for card in candidates {
        if set_pactl_card_profile(&card.card_name, "off") {
            info!(
                card = %card.card_name,
                previous_profile = %card.previous_profile,
                "disabled host gamepad PipeWire/PulseAudio card during isolated session"
            );
            disabled.push(card);
        } else {
            warn!(
                card = %card.card_name,
                "failed disabling host gamepad PipeWire/PulseAudio card"
            );
            kept_pending.retain(|p| p.card_name != card.card_name);
        }
    }
    if disabled.is_empty() {
        persist_pending_audio_cards(&kept_pending);
        return None;
    }
    persist_pending_audio_cards(&kept_pending);
    Some(GamepadAudioIsolationGuard {
        saved_cards: disabled,
    })
}

/// Host physical gamepads discovered from `/proc/bus/input/devices`, `/sys/class/hidraw`,
/// `/sys/bus/usb/devices`, and `/proc/asound/cards`.
#[derive(Debug, Default, Clone)]
pub struct HostGamepadIsolation {
    /// Device nodes to mask via `bwrap --ro-bind /dev/null <node>`
    /// (e.g. `/dev/input/event13`, `/dev/input/js0`, `/dev/hidraw9`, `/dev/bus/usb/003/018`, `/dev/snd/pcmC3D0p`).
    pub masked_nodes: Vec<String>,
    /// `(vendor_id, product_id)` pairs of discovered physical host gamepads.
    pub vid_pids: Vec<(u16, u16)>,
    /// `0xVVVV/0xPPPP` pairs for `SDL_GAMECONTROLLER_IGNORE_DEVICES` / `SDL_JOYSTICK_IGNORE_DEVICES`.
    pub ignore_vid_pids: Vec<String>,
    /// True if a physical Sony DualSense/DualShock (`0x054c`) was detected on the host.
    pub has_sony_gamepad: bool,
}

fn is_waydeck_virtual_device(name: &str) -> bool {
    name.contains("Waydeck Virtual")
}

fn looks_like_gamepad_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    [
        "dualsense",
        "dualshock",
        "wireless controller",
        "xbox",
        "x-box",
        "gamepad",
        "joystick",
        "switch pro",
        "8bitdo",
        "gamesir",
        "flydigi",
        "gulikit",
        "stadia controller",
        "steam deck",
    ]
    .iter()
    .any(|kw| lower.contains(kw))
}

fn parse_host_gamepad_devices(proc_bus_input: &str) -> (Vec<String>, Vec<(u16, u16)>) {
    let mut nodes = Vec::new();
    let mut vid_pids: Vec<(u16, u16)> = Vec::new();

    for block in proc_bus_input.split("\n\n") {
        let mut name = "";
        let mut vendor: Option<u16> = None;
        let mut product: Option<u16> = None;
        let mut handlers: Vec<&str> = Vec::new();

        for line in block.lines() {
            if let Some(rest) = line.strip_prefix("N: Name=") {
                name = rest.trim_matches('"');
            } else if line.starts_with("I:") {
                for tok in line.split_whitespace() {
                    if let Some(v) = tok.strip_prefix("Vendor=") {
                        vendor = u16::from_str_radix(v, 16).ok();
                    } else if let Some(p) = tok.strip_prefix("Product=") {
                        product = u16::from_str_radix(p, 16).ok();
                    }
                }
            } else if let Some(rest) = line.strip_prefix("H: Handlers=") {
                handlers.extend(rest.split_whitespace());
            }
        }

        if name.is_empty() || is_waydeck_virtual_device(name) {
            continue;
        }
        let has_js = handlers.iter().any(|h| h.starts_with("js"));
        // Exclude pure headset audio jacks on controllers while masking joystick/motion/touchpad nodes.
        let is_audio_jack = name.to_ascii_lowercase().contains("headset jack");
        if is_audio_jack {
            continue;
        }
        if !has_js && !looks_like_gamepad_name(name) {
            continue;
        }

        for h in handlers {
            if (h.starts_with("event") || h.starts_with("js") || h.starts_with("mouse"))
                && h.bytes().all(|b| b.is_ascii_alphanumeric())
            {
                let p = format!("/dev/input/{h}");
                if !nodes.contains(&p) {
                    nodes.push(p);
                }
            }
        }
        if let (Some(v), Some(p)) = (vendor, product)
            && !vid_pids.contains(&(v, p))
        {
            vid_pids.push((v, p));
        }
    }

    (nodes, vid_pids)
}

/// Discover all physical host gamepads (`event*`, `js*`, `mouse*`, and matching `hidraw*`)
/// so launched Waydeck apps ONLY see Waydeck's virtual Xbox 360 controller (`045e:028e`).
pub fn discover_host_gamepad_isolation() -> HostGamepadIsolation {
    let Ok(proc_text) = std::fs::read_to_string("/proc/bus/input/devices") else {
        return HostGamepadIsolation::default();
    };
    let (mut masked_nodes, vid_pids) = parse_host_gamepad_devices(&proc_text);

    // Match corresponding /dev/hidraw* nodes via /sys/class/hidraw/*/device/uevent (blocks DualSense hidapi!).
    if !vid_pids.is_empty()
        && let Ok(entries) = std::fs::read_dir("/sys/class/hidraw")
    {
        for entry in entries.flatten() {
            let fname = entry.file_name();
            let hname = fname.to_string_lossy();
            let uevent_path = entry.path().join("device/uevent");
            let Ok(uevent) = std::fs::read_to_string(&uevent_path) else {
                continue;
            };
            for line in uevent.lines() {
                if let Some(hid_id) = line.strip_prefix("HID_ID=") {
                    let parts: Vec<&str> = hid_id.split(':').collect();
                    if parts.len() == 3
                        && let (Ok(v), Ok(p)) = (
                            u32::from_str_radix(parts[1], 16),
                            u32::from_str_radix(parts[2], 16),
                        )
                        && vid_pids.contains(&(v as u16, p as u16))
                    {
                        let dev_path = format!("/dev/{hname}");
                        if !masked_nodes.contains(&dev_path) {
                            masked_nodes.push(dev_path);
                        }
                    }
                }
            }
        }
    }

    // Match corresponding /dev/bus/usb/BBB/DDD nodes so libusb / hidapi-libusb / Wine winebus.sys
    // cannot open physical host gamepads directly over raw USB (e.g. DualSense 054c:0ce6 with uaccess ACL).
    if !vid_pids.is_empty()
        && let Ok(entries) = std::fs::read_dir("/sys/bus/usb/devices")
    {
        for entry in entries.flatten() {
            let dir = entry.path();
            let (Ok(vid_s), Ok(pid_s)) = (
                std::fs::read_to_string(dir.join("idVendor")),
                std::fs::read_to_string(dir.join("idProduct")),
            ) else {
                continue;
            };
            let (Ok(v), Ok(p)) = (
                u16::from_str_radix(vid_s.trim(), 16),
                u16::from_str_radix(pid_s.trim(), 16),
            ) else {
                continue;
            };
            if !vid_pids.contains(&(v, p)) {
                continue;
            }
            if let (Ok(bus_s), Ok(dev_s)) = (
                std::fs::read_to_string(dir.join("busnum")),
                std::fs::read_to_string(dir.join("devnum")),
            ) && let (Ok(bus), Ok(dev)) = (bus_s.trim().parse::<u32>(), dev_s.trim().parse::<u32>())
            {
                let usb_node = format!("/dev/bus/usb/{bus:03}/{dev:03}");
                if !masked_nodes.contains(&usb_node) {
                    masked_nodes.push(usb_node);
                }
            }
        }
    }

    // Match ALSA sound cards belonging to physical host gamepads (e.g. DualSense 4ch USB audio haptics
    // on /dev/snd/pcmC3D0p + /dev/snd/controlC3) so games/Proton cannot send haptic audio to the host controller.
    if let Ok(asound_cards) = std::fs::read_to_string("/proc/asound/cards") {
        let mut gamepad_cards: Vec<u32> = Vec::new();
        for line in asound_cards.lines() {
            // Card header lines look like: " 3 [Controller     ]: USB-Audio - DualSense Wireless Controller"
            let trimmed = line.trim_start();
            if let Some((num_str, rest)) = trimmed.split_once(' ')
                && let Ok(card_num) = num_str.parse::<u32>()
                && looks_like_gamepad_name(rest)
                && !gamepad_cards.contains(&card_num)
            {
                gamepad_cards.push(card_num);
            }
        }
        if !gamepad_cards.is_empty()
            && let Ok(snd_entries) = std::fs::read_dir("/dev/snd")
        {
            for entry in snd_entries.flatten() {
                let fname = entry.file_name();
                let name = fname.to_string_lossy();
                let matches_card = gamepad_cards.iter().any(|card| {
                    name == format!("controlC{card}")
                        || name.starts_with(&format!("pcmC{card}D"))
                        || name.starts_with(&format!("hwC{card}D"))
                });
                if matches_card {
                    let dev_path = format!("/dev/snd/{name}");
                    if !masked_nodes.contains(&dev_path) {
                        masked_nodes.push(dev_path);
                    }
                }
            }
        }
    }

    let has_sony_gamepad = vid_pids.iter().any(|(v, _)| *v == 0x054c);
    masked_nodes.retain(|p| Path::new(p).exists());
    masked_nodes.sort();
    let ignore_vid_pids = vid_pids
        .iter()
        .map(|(v, p)| format!("0x{v:04x}/0x{p:04x}"))
        .collect();

    HostGamepadIsolation {
        masked_nodes,
        vid_pids,
        ignore_vid_pids,
        has_sony_gamepad,
    }
}

pub fn validate_app_id(id: &str) -> Result<()> {
    let trimmed = id.trim();
    if trimmed.is_empty()
        || !trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        bail!("invalid app id `{id}` (allowed: ASCII alphanumeric, `-`, `_`, non-empty)");
    }
    Ok(())
}

pub fn app_log_path(app_id: &str) -> PathBuf {
    default_state_dir().join("logs").join(format!("app-{app_id}.log"))
}

pub fn read_log_tail(path: &Path, max_lines: usize, max_bytes: usize) -> Result<String> {
    let bytes = std::fs::read(path)
        .with_context(|| format!("failed reading log file {}", path.display()))?;
    let slice = if bytes.len() > max_bytes {
        &bytes[bytes.len() - max_bytes..]
    } else {
        &bytes[..]
    };
    let text = String::from_utf8_lossy(slice);
    let lines: Vec<&str> = text.lines().collect();
    let start = lines.len().saturating_sub(max_lines);
    Ok(lines[start..].join("\n"))
}

pub struct AppSpawnSpec<'a> {
    pub entry: &'a AppEntry,
    pub wayland_display: &'a str,
    pub x11_display: Option<&'a str>,
    pub pipewire_sink: Option<&'a str>,
    pub session_ctx: &'a SessionLaunchContext,
    pub xdg_runtime_dir: Option<&'a Path>,
    pub log_path: PathBuf,
    pub extra_env: &'a BTreeMap<String, String>,
    pub isolate_host_gamepads: bool,
}

pub struct SpawnedApp {
    pub child: Child,
    pub log_path: PathBuf,
    pub used_bwrap: bool,
    pub used_dbus_session: bool,
    pub masked_gamepad_nodes: Vec<String>,
    pub audio_isolation_guard: Option<GamepadAudioIsolationGuard>,
}

fn is_bwrap_usable() -> bool {
    static BWRAP_USABLE: OnceLock<bool> = OnceLock::new();
    *BWRAP_USABLE.get_or_init(|| {
        if !is_executable_available("bwrap") {
            return false;
        }
        let ok = Command::new("bwrap")
            .args(["--dev-bind", "/", "/", "--", "/bin/true"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if !ok {
            warn!("`bwrap` is installed but user namespaces are unavailable in this environment; continuing without bwrap mount isolation");
        }
        ok
    })
}

/// Spawn an app/plugin inside an isolated Wayland (+ optional XWayland + PipeWire + D-Bus + bwrap)
/// session with its own process group. Shared between production `AppManager::launch` and
/// MCP isolated Wayland debug sessions so debug behavior matches live streaming 1:1.
pub fn spawn_isolated_app(spec: &AppSpawnSpec<'_>) -> Result<SpawnedApp> {
    let entry = spec.entry;
    if !is_executable_available(&entry.command) {
        bail!("executable `{}` is not installed or not executable on this host", entry.command);
    }

    let gp_iso = if spec.isolate_host_gamepads {
        discover_host_gamepad_isolation()
    } else {
        HostGamepadIsolation::default()
    };
    let audio_isolation_guard = if spec.isolate_host_gamepads {
        isolate_host_gamepad_audio_cards(&gp_iso.vid_pids)
    } else {
        None
    };
    let use_dbus_wrap = entry.isolated_dbus && is_executable_available("dbus-run-session");

    // Break the 120s `plasma_waitforname` D-Bus hang and silence noisy/broken headless
    // D-Bus services (FUSE Documents portal, KDE Connect, KSplash) inside `dbus-run-session`.
    let mut dbus_service_overrides: Vec<(PathBuf, &'static str)> = Vec::new();
    if use_dbus_wrap {
        let state_dir = default_state_dir();
        let _ = std::fs::create_dir_all(&state_dir);
        for (svc_name, host_path) in [
            (
                "org.freedesktop.Notifications",
                "/usr/share/dbus-1/services/org.kde.plasma.Notifications.service",
            ),
            (
                "org.freedesktop.portal.Documents",
                "/usr/share/dbus-1/services/org.freedesktop.portal.Documents.service",
            ),
            (
                "org.kde.kdeconnect",
                "/usr/share/dbus-1/services/org.kde.kdeconnect.service",
            ),
            (
                "org.kde.KSplash",
                "/usr/share/dbus-1/services/org.kde.KSplash.service",
            ),
        ] {
            if Path::new(host_path).exists()
                && !dbus_service_overrides.iter().any(|(_, hp)| *hp == host_path)
            {
                let stub_path = state_dir.join(format!("{svc_name}.stub.service"));
                let _ = std::fs::write(
                    &stub_path,
                    format!("[D-BUS Service]\nName={svc_name}\nExec=/bin/false\n"),
                );
                dbus_service_overrides.push((stub_path, host_path));
            }
        }
    }

    let use_bwrap = (!gp_iso.masked_nodes.is_empty() || !dbus_service_overrides.is_empty())
        && is_bwrap_usable();

    let mut cmd = if use_bwrap {
        let mut c = Command::new("bwrap");
        c.args(["--die-with-parent", "--dev-bind", "/", "/"]);
        for node in &gp_iso.masked_nodes {
            c.args(["--ro-bind", "/dev/null", node]);
        }
        for (stub_path, host_path) in &dbus_service_overrides {
            c.arg("--ro-bind").arg(stub_path).arg(host_path);
        }
        c.arg("--");
        if use_dbus_wrap {
            c.arg("dbus-run-session").arg("--");
        }
        c.arg(&entry.command).args(&entry.args);
        c
    } else if use_dbus_wrap {
        let mut c = Command::new("dbus-run-session");
        c.arg("--").arg(&entry.command).args(&entry.args);
        c
    } else {
        let mut c = Command::new(&entry.command);
        c.args(&entry.args);
        c
    };

    if !gp_iso.ignore_vid_pids.is_empty() {
        let ignore_list = gp_iso.ignore_vid_pids.join(",");
        cmd.env("SDL_GAMECONTROLLER_IGNORE_DEVICES", &ignore_list);
        cmd.env("SDL_JOYSTICK_IGNORE_DEVICES", &ignore_list);
        cmd.env("PROTON_ENABLE_HIDRAW", "0");
        cmd.env("PROTON_DISABLE_HIDRAW", "1");
        if gp_iso.has_sony_gamepad {
            cmd.env("SDL_JOYSTICK_HIDAPI_PS5", "0");
            cmd.env("SDL_JOYSTICK_HIDAPI_PS4", "0");
        }
    }
    if !gp_iso.masked_nodes.is_empty() {
        info!(
            app_id = %entry.id,
            use_bwrap,
            masked = ?gp_iso.masked_nodes,
            ignore_vid_pids = ?gp_iso.ignore_vid_pids,
            "isolated physical host gamepads from session app (only Waydeck Xbox 360 visible)"
        );
    }

    if let Some(parent) = spec.log_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let (stdout_cfg, stderr_cfg) = match std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(&spec.log_path)
    {
        Ok(f) => match f.try_clone() {
            Ok(f2) => (Stdio::from(f), Stdio::from(f2)),
            Err(_) => (Stdio::from(f), Stdio::null()),
        },
        Err(_) => (Stdio::null(), Stdio::null()),
    };
    cmd.stdin(Stdio::null())
        .stdout(stdout_cfg)
        .stderr(stderr_cfg);

    if let Some(ref wd) = entry.working_dir
        && !wd.trim().is_empty()
    {
        cmd.current_dir(wd);
    }

    for var in [
        "QML_IMPORT_PATH",
        "QML2_IMPORT_PATH",
        "DMS_SHELL_DIR",
        "NIRI_SOCKET",
        "HYPRLAND_INSTANCE_SIGNATURE",
        "SWAYSOCK",
        "I3SOCK",
    ] {
        cmd.env_remove(var);
    }

    if let Some(rt_dir) = spec.xdg_runtime_dir {
        cmd.env("XDG_RUNTIME_DIR", rt_dir);
    }
    cmd.env("WAYLAND_DISPLAY", spec.wayland_display);
    if let Some(xd) = spec.x11_display {
        cmd.env("DISPLAY", xd);
    } else {
        cmd.env_remove("DISPLAY");
    }
    if let Some(sink) = spec.pipewire_sink {
        apply_isolated_audio_env(&mut cmd, sink);
    }
    cmd.env("XDG_SESSION_TYPE", "wayland");
    cmd.env("XDG_CURRENT_DESKTOP", "Waydeck");
    cmd.env("GDK_BACKEND", "wayland,x11");
    cmd.env("QT_QPA_PLATFORM", "wayland;xcb");
    cmd.env("SDL_VIDEODRIVER", "wayland,x11");
    cmd.env("GTK_USE_PORTAL", "0");

    if let Some(w) = spec.session_ctx.width {
        cmd.env("WAYDECK_SESSION_WIDTH", w.to_string());
    }
    if let Some(h) = spec.session_ctx.height {
        cmd.env("WAYDECK_SESSION_HEIGHT", h.to_string());
    }
    if let Some(fps) = spec.session_ctx.fps {
        cmd.env("WAYDECK_SESSION_FPS", fps.to_string());
    }
    if let Some(port) = spec.session_ctx.web_port {
        cmd.env("WAYDECK_WEB_PORT", port.to_string());
    }

    for (k, v) in &entry.env {
        cmd.env(k, v);
    }
    for (k, v) in spec.extra_env {
        cmd.env(k, v);
    }

    unsafe {
        cmd.pre_exec(|| {
            libc::setpgid(0, 0);
            Ok(())
        });
    }

    let child = cmd
        .spawn()
        .with_context(|| format!("failed spawning `{}` ({})", entry.title, entry.command))?;

    Ok(SpawnedApp {
        child,
        log_path: spec.log_path.clone(),
        used_bwrap: use_bwrap,
        used_dbus_session: use_dbus_wrap,
        masked_gamepad_nodes: gp_iso.masked_nodes,
        audio_isolation_guard,
    })
}

/// Route a streamed app's audio to `sink` without polluting the host's
/// WirePlumber / `module-stream-restore` state for the same game executable.
pub(crate) fn apply_isolated_audio_env(cmd: &mut Command, sink: &str) {
    let escaped_sink = sink.replace('\\', "\\\\").replace('"', "\\\"");
    cmd.env("PULSE_SINK", sink);
    cmd.env("PIPEWIRE_NODE", sink);
    cmd.env("SDL_AUDIODRIVER", "pulseaudio");
    cmd.env("PULSE_PROP_node.dont_reconnect", "true");
    // Prevent WirePlumber / pipewire-pulse stream-restore from persisting
    // `target = waydeck-sink` under the game's host `application.name` key.
    cmd.env("PULSE_PROP_state.restore-props", "false");
    cmd.env("PULSE_PROP_module-stream-restore.id", "waydeck-session");
    cmd.env(
        "PIPEWIRE_PROPS",
        format!(
            r#"{{ "target.object": "{escaped_sink}", "node.dont-reconnect": true, "state.restore-props": false }}"#
        ),
    );
}

fn process_group_alive(pgid: libc::pid_t) -> bool {
    let rc = unsafe { libc::kill(-pgid, 0) };
    if rc == 0 {
        return true;
    }
    std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

/// Terminate an entire process group (`SIGTERM` -> wait -> `SIGKILL`), ensuring
/// no grandchild processes (e.g. `dbus-run-session`, launchers, Wine/Proton) survive
/// even after the group leader has already exited or hung.
pub fn terminate_process_group(child: &mut Child) {
    let pid = child.id() as libc::pid_t;
    let pgid = -pid;
    unsafe {
        libc::kill(pgid, libc::SIGTERM);
    }

    let mut leader_reaped = false;
    // Wait up to 1.5s for graceful exit of BOTH the leader and every member of its group.
    for _ in 0..30 {
        if !leader_reaped && matches!(child.try_wait(), Ok(Some(_))) {
            leader_reaped = true;
        }
        if leader_reaped && !process_group_alive(pid) {
            return;
        }
        thread::sleep(Duration::from_millis(50));
    }

    // Force-kill the entire process group if the leader OR any descendant is still alive.
    if !leader_reaped || process_group_alive(pid) {
        warn!(pid, "process group still alive after SIGTERM timeout; sending SIGKILL");
        unsafe {
            libc::kill(pgid, libc::SIGKILL);
        }
    }
    if !leader_reaped {
        let _ = child.wait();
    }
}

/// Sweep any orphaned descendants still alive in a process group whose leader already exited.
fn cleanup_orphan_process_group(pid: libc::pid_t) {
    if !process_group_alive(pid) {
        return;
    }
    warn!(pid, "cleaning up surviving orphan processes in exited app process group");
    unsafe {
        libc::kill(-pid, libc::SIGTERM);
    }
    for _ in 0..15 {
        if !process_group_alive(pid) {
            return;
        }
        thread::sleep(Duration::from_millis(50));
    }
    if process_group_alive(pid) {
        warn!(pid, "orphan processes survived SIGTERM; sending SIGKILL");
        unsafe {
            libc::kill(-pid, libc::SIGKILL);
        }
    }
}

/// Manages headless launching & process-group teardown of Wolf-style launchers/games
/// and Waydeck plugins inside Waydeck's isolated Smithay Wayland + XWayland + PipeWire session.
pub struct AppManager {
    catalog: AppCatalog,
    plugins: PluginCatalog,
    running: Option<RunningApp>,
}

impl AppManager {
    pub fn new(catalog: AppCatalog, plugins: PluginCatalog) -> Self {
        restore_leftover_gamepad_audio_cards();
        Self {
            catalog,
            plugins,
            running: None,
        }
    }

    pub fn catalog(&self) -> &AppCatalog {
        &self.catalog
    }

    pub fn plugins(&self) -> &PluginCatalog {
        &self.plugins
    }

    pub fn replace_catalog(&mut self, catalog: AppCatalog) {
        self.catalog = catalog;
    }

    pub fn replace_plugins(&mut self, plugins: PluginCatalog) {
        self.plugins = plugins;
    }

    pub fn active_app_id(&self) -> Option<&str> {
        self.running.as_ref().map(|r| r.id.as_str())
    }

    pub fn active_is_plugin(&self) -> bool {
        self.running.as_ref().is_some_and(|r| r.is_plugin)
    }

    pub fn active_pid(&self) -> Option<u32> {
        self.running.as_ref().map(|r| r.child.id())
    }

    pub fn app_list(&self) -> AppList {
        let active = self.active_app_id();
        let mut list = self.catalog.to_proto_list(active);
        for p in self.plugins.plugins() {
            if list.apps.iter().any(|a| a.id == p.manifest.id) {
                continue;
            }
            list.apps.push(AppInfo {
                id: p.manifest.id.clone(),
                title: p.manifest.name.clone(),
                category: p.manifest.category.clone(),
                available: p.available,
                running: active == Some(p.manifest.id.as_str()),
            });
        }
        list
    }

    /// Launch an app or plugin by ID inside the isolated headless Wayland + XWayland + PipeWire session.
    pub fn launch(
        &mut self,
        app_id: &str,
        wayland_display: &str,
        x11_display: Option<&str>,
        pipewire_sink: Option<&str>,
        session_ctx: &SessionLaunchContext,
    ) -> Result<AppStatus> {
        let (entry, is_plugin) = if let Some(e) = self.catalog.find(app_id) {
            (e.clone(), false)
        } else if let Some(p) = self.plugins.find(app_id) {
            if !p.entrypoint_executable {
                bail!(
                    "plugin `{}` entrypoint `{}` is missing or not executable",
                    p.manifest.id,
                    p.entrypoint_path.display()
                );
            }
            if !p.missing_requires.is_empty() {
                bail!(
                    "plugin `{}` is missing required executables: {}",
                    p.manifest.id,
                    p.missing_requires.join(", ")
                );
            }
            (p.to_app_entry(), true)
        } else {
            bail!("unknown app or plugin id `{app_id}`");
        };

        if !is_executable_available(&entry.command) {
            bail!("executable `{}` is not installed on this host", entry.command);
        }

        // Stop any previously running launcher/game cleanly first.
        let _ = self.stop();

        let empty_extra = BTreeMap::new();
        let spawned = spawn_isolated_app(&AppSpawnSpec {
            entry: &entry,
            wayland_display,
            x11_display,
            pipewire_sink,
            session_ctx,
            xdg_runtime_dir: None,
            log_path: app_log_path(&entry.id),
            extra_env: &empty_extra,
            isolate_host_gamepads: true,
        })?;
        let pid = spawned.child.id();

        info!(
            app_id = %entry.id,
            title = %entry.title,
            is_plugin,
            pid,
            wayland_display,
            x11_display = x11_display.unwrap_or(""),
            pipewire_sink = pipewire_sink.unwrap_or(""),
            "launched headless target in isolated Waydeck session"
        );

        self.running = Some(RunningApp {
            id: entry.id.clone(),
            is_plugin,
            child: spawned.child,
            _audio_isolation: spawned.audio_isolation_guard,
        });

        Ok(AppStatus {
            app_id: entry.id,
            state: AppLifecycleState::Running,
            detail: format!("pid {pid}"),
        })
    }

    /// Non-blocking check for whether the currently running launcher/game exited on its own.
    pub fn poll_exit(&mut self) -> Option<AppStatus> {
        let running = self.running.as_mut()?;
        match running.child.try_wait() {
            Ok(Some(status)) => {
                let finished = self.running.take().unwrap();
                let pid = finished.child.id() as libc::pid_t;
                cleanup_orphan_process_group(pid);
                let detail = match status.code() {
                    Some(c) => format!("exit code {c}"),
                    None => "terminated by signal".into(),
                };
                info!(app_id = %finished.id, %detail, "headless app exited");
                Some(AppStatus {
                    app_id: finished.id,
                    state: AppLifecycleState::Exited,
                    detail,
                })
            }
            Ok(None) => None,
            Err(e) => {
                warn!(error = %e, "try_wait on running app failed");
                None
            }
        }
    }

    /// Terminate the currently running app and its entire process group cleanly.
    pub fn stop(&mut self) -> Option<AppStatus> {
        let mut running = self.running.take()?;
        info!(app_id = %running.id, pid = running.child.id(), "stopping headless app process group");
        terminate_process_group(&mut running.child);
        Some(AppStatus {
            app_id: running.id,
            state: AppLifecycleState::Exited,
            detail: "stopped by user".into(),
        })
    }
}

impl Drop for AppManager {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_catalog_contains_lutris_and_steam() {
        let cat = AppCatalog {
            entries: builtin_default_apps(),
            config_path: PathBuf::from("/tmp/waydeck-test-apps.toml"),
        };
        assert!(cat.find("lutris").is_some());
        assert!(cat.find("steam").is_some());
        assert!(cat.find("kde-desktop").is_none());
        let list = cat.to_proto_list(Some("lutris"));
        assert_eq!(list.active_app_id.as_deref(), Some("lutris"));
        assert!(list.apps.iter().any(|a| a.id == "lutris" && a.running));
    }

    #[test]
    fn parser_masks_dualsense_and_keeps_waydeck_xbox_visible() {
        let sample = r#"I: Bus=0003 Vendor=054c Product=0ce6 Version=8111
N: Name="Sony Interactive Entertainment DualSense Wireless Controller"
P: Phys=
H: Handlers=event13 js0

I: Bus=0003 Vendor=054c Product=0ce6 Version=8111
N: Name="Sony Interactive Entertainment DualSense Wireless Controller Motion Sensors"
P: Phys=
H: Handlers=event14 js1

I: Bus=0003 Vendor=054c Product=0ce6 Version=8111
N: Name="Sony Interactive Entertainment DualSense Wireless Controller Touchpad"
P: Phys=
H: Handlers=event15 mouse2

I: Bus=0003 Vendor=054c Product=0ce6 Version=8111
N: Name="Sony Interactive Entertainment DualSense Wireless Controller Headset Jack"
P: Phys=
H: Handlers=event16 Headphone Jack

I: Bus=0003 Vendor=045e Product=028e Version=0110
N: Name="Waydeck Virtual Xbox 360 Controller"
P: Phys=
H: Handlers=event30 js2
"#;
        let (nodes, vid_pids) = parse_host_gamepad_devices(sample);
        assert!(nodes.contains(&"/dev/input/event13".to_owned()));
        assert!(nodes.contains(&"/dev/input/js0".to_owned()));
        assert!(nodes.contains(&"/dev/input/event14".to_owned()));
        assert!(nodes.contains(&"/dev/input/event15".to_owned()));
        assert!(!nodes.contains(&"/dev/input/event16".to_owned()));
        assert!(!nodes.contains(&"/dev/input/event30".to_owned()));
        assert!(!nodes.contains(&"/dev/input/js2".to_owned()));
        assert_eq!(vid_pids, vec![(0x054c, 0x0ce6)]);
    }

    #[test]
    fn pactl_json_parser_matches_dualsense_and_skips_dac() {
        let sample = r#"[
          {
            "name": "alsa_card.usb-Sony_Interactive_Entertainment_DualSense_Wireless_Controller-00",
            "active_profile": "Direct",
            "profiles": {
              "off": {},
              "Direct": {}
            },
            "properties": {
              "device.form_factor": "controller",
              "device.vendor.id": "0x054c",
              "device.product.id": "0x0ce6",
              "device.description": "DualSense wireless controller (PS5)"
            }
          },
          {
            "name": "alsa_card.usb-TTGK_Technology_NICEHCK_NK1_Ultra-00",
            "active_profile": "output:analog-stereo",
            "profiles": {
              "off": {},
              "output:analog-stereo": {}
            },
            "properties": {
              "device.vendor.id": "0x3302",
              "device.product.id": "0x332d",
              "device.description": "NICEHCK NK1 Ultra"
            }
          },
          {
            "name": "alsa_card.pci-0000_04_00.1",
            "active_profile": "off",
            "profiles": {
              "off": {}
            },
            "properties": {
              "device.form_factor": "controller"
            }
          }
        ]"#;
        let matched = parse_gamepad_audio_cards_from_pactl_json(sample, &[(0x054c, 0x0ce6)]);
        assert_eq!(
            matched,
            vec![SavedAudioCardProfile {
                card_name: "alsa_card.usb-Sony_Interactive_Entertainment_DualSense_Wireless_Controller-00".into(),
                previous_profile: "Direct".into(),
            }]
        );
    }
}
