//! xdg-desktop-portal ScreenCast + PipeWire desktop capture source.
//!
//! Flow:
//! 1. D-Bus `org.freedesktop.portal.ScreenCast`: `CreateSession` -> `SelectSources`
//!    (`types=Monitor`, `cursor_mode=Embedded`, `persist_mode=2` + saved `restore_token`) -> `Start`.
//! 2. `OpenPipeWireRemote` returns a PipeWire remote fd; the C bridge (`pipewire_video_bridge.c`)
//!    connects a capture stream to the portal-provided node id and exposes DMA-BUF / MemFd frames.
//! 3. The session loop pulls frames with `tick_and_capture()` and returns them with
//!    `release_frame()` after encoding.

use std::collections::HashMap;
use std::ffi::{CStr, c_char, c_int, c_void};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use tracing::{info, warn};
use zbus::blocking::{Connection, Proxy};
use zbus::zvariant::{ObjectPath, OwnedObjectPath, OwnedValue, Value};

use crate::compositor::{CapturedFrame, SurfaceColorSpace};
use waydeck_sync::now_us;

const PORTAL_DEST: &str = "org.freedesktop.portal.Desktop";
const PORTAL_PATH: &str = "/org/freedesktop/portal/desktop";
const SCREENCAST_IFACE: &str = "org.freedesktop.portal.ScreenCast";
const REQUEST_IFACE: &str = "org.freedesktop.portal.Request";

const SOURCE_TYPE_MONITOR: u32 = 1;
const CURSOR_MODE_EMBEDDED: u32 = 2;
const PERSIST_MODE_PERSISTENT: u32 = 2;

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
struct PlPwVideoFrame {
    width: u32,
    height: u32,
    drm_fourcc: u32,
    drm_modifier: u64,
    fd: i32,
    offset: u32,
    stride: u32,
    seq: u64,
    is_dmabuf: u8,
    data: *const u8,
    data_size: usize,
}

unsafe extern "C" {
    fn pl_pw_video_start(
        remote_fd: c_int,
        node_id: u32,
        modifiers: *const u64,
        n_modifiers: usize,
        err_buf: *mut c_char,
        err_buf_len: usize,
    ) -> *mut c_void;
    fn pl_pw_video_wait_streaming(cap: *mut c_void, timeout_us: u64) -> c_int;
    fn pl_pw_video_wait_ready(cap: *mut c_void, timeout_us: u64) -> c_int;
    fn pl_pw_video_acquire(cap: *mut c_void, out: *mut PlPwVideoFrame, timeout_us: u64) -> c_int;
    fn pl_pw_video_release(cap: *mut c_void);
    fn pl_pw_video_stop(cap: *mut c_void);
    fn pl_pw_video_error(cap: *const c_void) -> *const c_char;
}

/// Default directory for the desktop app's portal restore token and state.
pub fn default_desktop_config_dir() -> PathBuf {
    std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
        .unwrap_or_else(|| PathBuf::from("."))
        .join("waydeck-desktop")
}

#[derive(Debug, Clone)]
pub struct DesktopCaptureConfig {
    /// Directory where the portal `restore_token` is persisted (`portal.json`).
    pub config_dir: PathBuf,
    /// Single resolved GPU for the pipeline. The capture stream offers exactly the
    /// DMA-BUF modifiers the Vulkan encoder on this GPU can import zero-copy, and
    /// the desktop frames are encoded on the same GPU (no cross-GPU copies).
    pub pipeline: waydeck_gpu::PipelineGpu,
}

struct ActiveCapture {
    _portal: PortalSession,
    capture: *mut c_void,
    held_frame: bool,
}

// SAFETY: the raw PipeWire capture handle is only accessed while holding the state mutex.
unsafe impl Send for ActiveCapture {}

impl Drop for ActiveCapture {
    fn drop(&mut self) {
        if !self.capture.is_null() {
            unsafe { pl_pw_video_stop(self.capture) };
            self.capture = std::ptr::null_mut();
        }
    }
}

enum State {
    Idle,
    Starting,
    Active(ActiveCapture),
    Failed(String),
}

struct DesktopCaptureInner {
    config: DesktopCaptureConfig,
    state: Mutex<State>,
}

/// Handle to the desktop capture pipeline. Cloneable via `Arc`; the portal handshake and
/// PipeWire stream setup run on a background thread so the streaming loop never blocks.
pub struct DesktopCaptureHandle {
    inner: Arc<DesktopCaptureInner>,
}

impl DesktopCaptureHandle {
    pub fn new(config: DesktopCaptureConfig) -> Self {
        Self {
            inner: Arc::new(DesktopCaptureInner {
                config,
                state: Mutex::new(State::Idle),
            }),
        }
    }

    /// Starts the portal + PipeWire capture pipeline on a background thread if not already
    /// running. Safe to call repeatedly (e.g. on each session start to retry after failure).
    pub fn spawn_start(self: &Arc<Self>) {
        {
            let mut state = self.inner.state.lock().unwrap();
            match &*state {
                State::Starting | State::Active(_) => return,
                State::Idle | State::Failed(_) => *state = State::Starting,
            }
        }
        let inner = Arc::clone(&self.inner);
        let spawn = thread::Builder::new()
            .name("waydeck-desktop-capture".into())
            .spawn(move || match start_capture(&inner.config) {
                Ok(active) => {
                    let mut state = inner.state.lock().unwrap();
                    *state = State::Active(active);
                    info!("desktop portal capture is active");
                }
                Err(e) => {
                    warn!(error = %format!("{e:#}"), "desktop portal capture start failed");
                    let mut state = inner.state.lock().unwrap();
                    *state = State::Failed(format!("{e:#}"));
                }
            });
        if let Err(e) = spawn {
            warn!(error = %e, "failed to spawn desktop capture start thread");
            let mut state = self.inner.state.lock().unwrap();
            *state = State::Failed(format!("spawn failed: {e}"));
        }
    }

    /// Retries starting capture when idle or previously failed.
    pub fn retry_if_needed(self: &Arc<Self>) {
        let needs_retry = {
            let state = self.inner.state.lock().unwrap();
            matches!(&*state, State::Idle | State::Failed(_))
        };
        if needs_retry {
            self.spawn_start();
        }
    }

    pub fn is_active(&self) -> bool {
        matches!(&*self.inner.state.lock().unwrap(), State::Active(_))
    }

    pub fn last_error(&self) -> Option<String> {
        match &*self.inner.state.lock().unwrap() {
            State::Failed(e) => Some(e.clone()),
            _ => None,
        }
    }

    /// Blocks up to `timeout` until a captured frame is pending (does not consume it).
    pub fn wait_frame_ready(&self, timeout: Duration) -> bool {
        let state = self.inner.state.lock().unwrap();
        if let State::Active(active) = &*state {
            let rc = unsafe { pl_pw_video_wait_ready(active.capture, timeout.as_micros() as u64) };
            rc == 1
        } else {
            false
        }
    }

    /// Non-blocking poll for the latest captured desktop frame.
    pub fn tick_and_capture(&self) -> Result<Option<CapturedFrame>> {
        let mut state = self.inner.state.lock().unwrap();
        let State::Active(active) = &mut *state else {
            return Ok(None);
        };
        let mut frame = PlPwVideoFrame::default();
        let rc = unsafe { pl_pw_video_acquire(active.capture, &mut frame, 0) };
        if rc < 0 {
            let msg = unsafe {
                let p = pl_pw_video_error(active.capture);
                if p.is_null() {
                    "unknown PipeWire capture error".to_owned()
                } else {
                    CStr::from_ptr(p).to_string_lossy().into_owned()
                }
            };
            bail!("PipeWire desktop capture error: {msg}");
        }
        if rc == 0 {
            return Ok(None);
        }
        let committed_us = now_us();
        if frame.is_dmabuf != 0 {
            let dup_fd = unsafe { libc::dup(frame.fd) };
            if dup_fd < 0 {
                unsafe { pl_pw_video_release(active.capture) };
                bail!(
                    "dup(desktop DMA-BUF fd) failed: {}",
                    std::io::Error::last_os_error()
                );
            }
            let owned = unsafe { OwnedFd::from_raw_fd(dup_fd) };
            active.held_frame = true;
            Ok(Some(CapturedFrame::Dmabuf {
                width: frame.width,
                height: frame.height,
                drm_fourcc: frame.drm_fourcc,
                drm_modifier: frame.drm_modifier,
                fds: vec![owned],
                offsets: [frame.offset, 0, 0, 0],
                strides: [frame.stride, 0, 0, 0],
                sync_fd: None,
                color_space: SurfaceColorSpace::Sdr,
                hdr_metadata: None,
                committed_us,
                ready_us: committed_us,
                release_token: frame.seq,
                pending_unready_depth: 0,
            }))
        } else {
            let pixels = if frame.data.is_null() || frame.data_size == 0 {
                Vec::new()
            } else {
                unsafe { std::slice::from_raw_parts(frame.data, frame.data_size) }.to_vec()
            };
            unsafe { pl_pw_video_release(active.capture) };
            Ok(Some(CapturedFrame::Shm {
                pixels,
                width: frame.width,
                height: frame.height,
                stride: frame.stride,
                drm_fourcc: frame.drm_fourcc,
                color_space: SurfaceColorSpace::Sdr,
                hdr_metadata: None,
                committed_us,
            }))
        }
    }

    /// Returns the buffer acquired by the previous `tick_and_capture()` back to PipeWire.
    pub fn release_frame(&self) {
        let mut state = self.inner.state.lock().unwrap();
        if let State::Active(active) = &mut *state
            && active.held_frame
        {
            unsafe { pl_pw_video_release(active.capture) };
            active.held_frame = false;
        }
    }

    /// Tears down the capture stream and portal session.
    pub fn shutdown(&self) {
        let old = {
            let mut state = self.inner.state.lock().unwrap();
            std::mem::replace(&mut *state, State::Idle)
        };
        drop(old);
    }
}

struct PortalSession {
    _conn: Connection,
    session_handle: OwnedObjectPath,
    node_id: u32,
    _pw_remote_fd: zbus::zvariant::OwnedFd,
}

fn next_token(prefix: &str) -> String {
    static COUNTER: AtomicU32 = AtomicU32::new(1);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("waydeck_{prefix}_{}_{n}", std::process::id())
}

fn predicted_request_path(conn: &Connection, token: &str) -> String {
    let sender = conn
        .unique_name()
        .map(|n| n.as_str().trim_start_matches(':').replace('.', "_"))
        .unwrap_or_else(|| "unknown".into());
    format!("/org/freedesktop/portal/desktop/request/{sender}/{token}")
}

fn portal_call(
    conn: &Connection,
    method: &str,
    token: &str,
    call: impl FnOnce() -> zbus::Result<zbus::Message>,
) -> Result<HashMap<String, OwnedValue>> {
    let request_path = predicted_request_path(conn, token);
    let proxy = Proxy::new(conn, PORTAL_DEST, request_path.as_str(), REQUEST_IFACE)
        .with_context(|| format!("create portal Request proxy for {method}"))?;
    let mut signals = proxy
        .receive_signal("Response")
        .with_context(|| format!("subscribe portal {method} Response signal"))?;
    let reply = call().with_context(|| format!("portal {method} call failed"))?;
    if let Ok(actual) = reply.body().deserialize::<OwnedObjectPath>()
        && actual.as_str() != request_path
    {
        warn!(
            method,
            predicted = %request_path,
            actual = %actual.as_str(),
            "portal returned an unexpected Request path"
        );
    }
    let msg = signals
        .next()
        .ok_or_else(|| anyhow!("portal {method} response signal stream closed"))?;
    let (code, results): (u32, HashMap<String, OwnedValue>) = msg
        .body()
        .deserialize()
        .with_context(|| format!("decode portal {method} Response"))?;
    match code {
        0 => Ok(results),
        1 => bail!("portal {method} was cancelled by the user"),
        other => bail!("portal {method} failed with response code {other}"),
    }
}

fn restore_token_path(config_dir: &Path) -> PathBuf {
    config_dir.join("portal.json")
}

fn load_restore_token(config_dir: &Path) -> Option<String> {
    let raw = std::fs::read_to_string(restore_token_path(config_dir)).ok()?;
    let value: serde_json::Value = serde_json::from_str(&raw).ok()?;
    value
        .get("restore_token")
        .and_then(|v| v.as_str())
        .map(str::to_owned)
        .filter(|s| !s.is_empty())
}

fn save_restore_token(config_dir: &Path, token: &str) {
    if let Err(e) = std::fs::create_dir_all(config_dir) {
        warn!(error = %e, dir = %config_dir.display(), "failed to create desktop config dir");
        return;
    }
    let payload = serde_json::json!({ "restore_token": token });
    match serde_json::to_string_pretty(&payload) {
        Ok(text) => {
            let path = restore_token_path(config_dir);
            if let Err(e) = std::fs::write(&path, text) {
                warn!(error = %e, path = %path.display(), "failed to persist portal restore token");
            } else {
                info!(path = %path.display(), "saved portal restore token");
            }
        }
        Err(e) => warn!(error = %e, "failed to serialize portal restore token"),
    }
}

fn clear_restore_token(config_dir: &Path) {
    let _ = std::fs::remove_file(restore_token_path(config_dir));
}

fn portal_handshake(
    conn: &Connection,
    restore_token: Option<&str>,
) -> Result<(OwnedObjectPath, u32, Option<String>)> {
    // 1. CreateSession
    let token = next_token("create");
    let session_token = next_token("session");
    let mut opts: HashMap<&str, Value<'_>> = HashMap::new();
    opts.insert("handle_token", Value::from(token.as_str()));
    opts.insert("session_handle_token", Value::from(session_token.as_str()));
    let results = portal_call(conn, "CreateSession", &token, || {
        conn.call_method(
            Some(PORTAL_DEST),
            PORTAL_PATH,
            Some(SCREENCAST_IFACE),
            "CreateSession",
            &(opts,),
        )
    })?;
    let session_handle: OwnedObjectPath = {
        let val = results
            .get("session_handle")
            .ok_or_else(|| anyhow!("portal CreateSession response missing session_handle"))?;
        if let Ok(s) = val.downcast_ref::<&str>() {
            ObjectPath::try_from(s.to_owned())
                .with_context(|| format!("invalid session_handle `{s}`"))?
                .into()
        } else if let Ok(p) = val.downcast_ref::<ObjectPath<'_>>() {
            p.to_owned().into()
        } else {
            bail!("portal CreateSession returned unexpected session_handle type");
        }
    };
    info!(session = %session_handle.as_str(), "portal ScreenCast session created");

    // 2. SelectSources: a single monitor, cursor embedded, persistent (restorable) grant.
    let token = next_token("select");
    let mut opts: HashMap<&str, Value<'_>> = HashMap::new();
    opts.insert("handle_token", Value::from(token.as_str()));
    opts.insert("types", Value::from(SOURCE_TYPE_MONITOR));
    opts.insert("multiple", Value::from(false));
    opts.insert("cursor_mode", Value::from(CURSOR_MODE_EMBEDDED));
    opts.insert("persist_mode", Value::from(PERSIST_MODE_PERSISTENT));
    if let Some(rt) = restore_token {
        opts.insert("restore_token", Value::from(rt));
    }
    portal_call(conn, "SelectSources", &token, || {
        conn.call_method(
            Some(PORTAL_DEST),
            PORTAL_PATH,
            Some(SCREENCAST_IFACE),
            "SelectSources",
            &(&session_handle, &opts),
        )
    })?;

    // 3. Start (may show the compositor's screen picker on first use).
    let token = next_token("start");
    let mut opts: HashMap<&str, Value<'_>> = HashMap::new();
    opts.insert("handle_token", Value::from(token.as_str()));
    let results = portal_call(conn, "Start", &token, || {
        conn.call_method(
            Some(PORTAL_DEST),
            PORTAL_PATH,
            Some(SCREENCAST_IFACE),
            "Start",
            &(&session_handle, "", &opts),
        )
    })?;
    let node_id: u32 = {
        let streams_val = results
            .get("streams")
            .ok_or_else(|| anyhow!("portal Start response missing streams"))?
            .try_clone()?;
        let streams: Vec<(u32, OwnedValue)> = streams_val
            .try_into()
            .context("decode portal Start streams array")?;
        streams
            .first()
            .map(|(node_id, _)| *node_id)
            .ok_or_else(|| anyhow!("portal Start returned no screencast streams"))?
    };
    let new_token = results
        .get("restore_token")
        .and_then(|v| v.try_clone().ok())
        .and_then(|v| String::try_from(v).ok())
        .filter(|s| !s.is_empty());
    info!(
        node_id,
        restore_token = new_token.is_some(),
        "portal ScreenCast started"
    );
    Ok((session_handle, node_id, new_token))
}

fn connect_portal(config: &DesktopCaptureConfig) -> Result<PortalSession> {
    let conn = Connection::session().context("connect to session D-Bus")?;
    let saved = load_restore_token(&config.config_dir);
    let (session_handle, node_id, new_token) = match portal_handshake(&conn, saved.as_deref()) {
        Ok(v) => v,
        Err(e) if saved.is_some() => {
            warn!(
                error = %format!("{e:#}"),
                "portal ScreenCast handshake with saved restore token failed; retrying with fresh authorization"
            );
            clear_restore_token(&config.config_dir);
            portal_handshake(&conn, None)?
        }
        Err(e) => return Err(e),
    };
    if let Some(tok) = &new_token {
        if saved.as_deref() != Some(tok.as_str()) {
            save_restore_token(&config.config_dir, tok);
        }
    }

    // 4. Open the portal's PipeWire remote and hand a dup'd fd to the C capture bridge.
    let opts: HashMap<&str, Value<'_>> = HashMap::new();
    let reply = conn
        .call_method(
            Some(PORTAL_DEST),
            PORTAL_PATH,
            Some(SCREENCAST_IFACE),
            "OpenPipeWireRemote",
            &(&session_handle, &opts),
        )
        .context("portal OpenPipeWireRemote call failed")?;
    let pw_remote_fd: zbus::zvariant::OwnedFd = reply
        .body()
        .deserialize()
        .context("decode portal OpenPipeWireRemote fd")?;

    Ok(PortalSession {
        _conn: conn,
        session_handle,
        node_id,
        _pw_remote_fd: pw_remote_fd,
    })
}

fn discover_niri_socket() -> Option<PathBuf> {
    if let Some(sock) = std::env::var_os("NIRI_SOCKET")
        && !sock.is_empty()
    {
        let path = PathBuf::from(sock);
        if path.exists() {
            return Some(path);
        }
    }
    let runtime_dir = std::env::var_os("XDG_RUNTIME_DIR")?;
    let entries = std::fs::read_dir(runtime_dir).ok()?;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with("niri.") && name.ends_with(".sock") {
            return Some(entry.path());
        }
    }
    None
}

/// Best-effort wakeup of DPMS-off host monitors before starting ScreenCast capture.
/// Some Wayland compositors (e.g. niri with hypridle DPMS off) stop producing frames
/// until monitors are powered back on.
fn wake_host_display() {
    let desktop = std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default();
    let desktop_lower = desktop.to_ascii_lowercase();

    if desktop_lower.contains("niri") || discover_niri_socket().is_some() {
        let mut cmd = std::process::Command::new("niri");
        cmd.args(["msg", "action", "power-on-monitors"]);
        if let Some(sock) = discover_niri_socket() {
            cmd.env("NIRI_SOCKET", sock);
        }
        match cmd.output() {
            Ok(out) if out.status.success() => {
                info!("requested host monitor wake via `niri msg action power-on-monitors`");
            }
            Ok(out) => {
                warn!(
                    status = ?out.status.code(),
                    stderr = %String::from_utf8_lossy(&out.stderr).trim(),
                    "failed to wake host monitors via niri"
                );
            }
            Err(e) => warn!(error = %e, "failed to execute `niri msg action power-on-monitors`"),
        }
    } else if std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE").is_some() {
        match std::process::Command::new("hyprctl")
            .args(["dispatch", "dpms", "on"])
            .output()
        {
            Ok(out) if out.status.success() => {
                info!("requested host monitor wake via `hyprctl dispatch dpms on`");
            }
            Ok(out) => {
                warn!(
                    status = ?out.status.code(),
                    stderr = %String::from_utf8_lossy(&out.stderr).trim(),
                    "failed to wake host monitors via hyprctl"
                );
            }
            Err(e) => warn!(error = %e, "failed to execute `hyprctl dispatch dpms on`"),
        }
    }

    // Best-effort D-Bus screensaver activity ping (covers compositors/daemons listening on it).
    if let Ok(conn) = Connection::session() {
        let _ = conn.call_method(
            Some("org.freedesktop.ScreenSaver"),
            "/org/freedesktop/ScreenSaver",
            Some("org.freedesktop.ScreenSaver"),
            "SimulateUserActivity",
            &(),
        );
    }
}

fn start_capture(config: &DesktopCaptureConfig) -> Result<ActiveCapture> {
    wake_host_display();
    let portal = connect_portal(config)?;
    let remote_fd = portal._pw_remote_fd.as_raw_fd();
    let dup_fd = unsafe { libc::dup(remote_fd) };
    if dup_fd < 0 {
        bail!(
            "dup(OpenPipeWireRemote fd) failed: {}",
            std::io::Error::last_os_error()
        );
    }
    // Offer the exact DMA-BUF modifiers our Vulkan encoder can import zero-copy.
    // DRM_FORMAT_XRGB8888 = 'XR24' (little-endian B,G,R,X), which PipeWire calls BGRx.
    const DRM_FORMAT_XRGB8888: u32 = u32::from_le_bytes(*b"XR24");
    info!(
        vulkan_device_index = config.pipeline.vulkan_device_index,
        node_id = portal.node_id,
        "querying Vulkan DMA-BUF modifiers for portal screencast stream"
    );
    let mut modifiers = crate::encode::query_vulkan_drm_modifiers(
        config.pipeline.vulkan_device_index,
        DRM_FORMAT_XRGB8888,
    );
    if modifiers.is_empty() {
        // DRM_FORMAT_MOD_LINEAR
        modifiers.push(0);
    }
    info!(
        modifiers = ?modifiers.iter().map(|m| format!("0x{m:x}")).collect::<Vec<_>>(),
        "offering DMA-BUF modifiers to portal screencast stream"
    );
    let mut err_buf = [0 as c_char; 512];
    let capture = unsafe {
        pl_pw_video_start(
            dup_fd,
            portal.node_id,
            modifiers.as_ptr(),
            modifiers.len(),
            err_buf.as_mut_ptr(),
            err_buf.len(),
        )
    };
    if capture.is_null() {
        let msg = unsafe { CStr::from_ptr(err_buf.as_ptr()) }
            .to_string_lossy()
            .into_owned();
        bail!("PipeWire desktop capture start failed: {msg}");
    }

    // Give the stream a moment to reach STREAMING so configuration errors surface here
    // instead of on the first frame tick.
    let rc = unsafe { pl_pw_video_wait_streaming(capture, 3_000_000) };
    if rc < 0 {
        let msg = unsafe {
            let p = pl_pw_video_error(capture);
            if p.is_null() {
                "unknown PipeWire stream error".to_owned()
            } else {
                CStr::from_ptr(p).to_string_lossy().into_owned()
            }
        };
        unsafe { pl_pw_video_stop(capture) };
        bail!("PipeWire desktop capture stream error: {msg}");
    }
    if rc == 0 {
        warn!(
            node_id = portal.node_id,
            "PipeWire desktop capture stream not yet streaming after 3s; continuing"
        );
    } else {
        info!(
            node_id = portal.node_id,
            "PipeWire desktop capture stream is streaming"
        );
    }
    info!(
        session = %portal.session_handle.as_str(),
        node_id = portal.node_id,
        "desktop capture ready"
    );
    Ok(ActiveCapture {
        _portal: portal,
        capture,
        held_frame: false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restore_token_roundtrip() {
        let dir = std::env::temp_dir().join(format!(
            "waydeck-desktop-test-{}-{}",
            std::process::id(),
            next_token("tok")
        ));
        assert_eq!(load_restore_token(&dir), None);
        save_restore_token(&dir, "abc123");
        assert_eq!(load_restore_token(&dir).as_deref(), Some("abc123"));
        clear_restore_token(&dir);
        assert_eq!(load_restore_token(&dir), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn request_tokens_are_unique_and_path_safe() {
        let a = next_token("create");
        let b = next_token("create");
        assert_ne!(a, b);
        for tok in [&a, &b] {
            assert!(tok.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_'));
        }
    }
}
