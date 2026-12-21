pub mod color_management;

use std::borrow::Cow;
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::OpenOptions;
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

/// Returns the `DRI_PRIME=...` selector for the GPU backing `renderD*` so XWayland spawns
/// with glamor on the same GPU as the compositor/encoder.
fn xwayland_dri_prime_for_drm(drm_device: &str) -> Option<String> {
    let node = std::path::Path::new(drm_device).file_name()?.to_str()?;
    let pci = std::fs::read_link(format!("/sys/class/drm/{node}/device")).ok()?;
    let pci = std::fs::canonicalize(&pci).unwrap_or(pci);
    let mut best: Option<String> = None;
    for comp in pci.components() {
        let name = comp.as_os_str().to_string_lossy().into_owned();
        if is_pci_address(&name) {
            best = Some(name);
        }
    }
    best.map(|addr| format!("pci-{addr}"))
}

fn is_pci_address(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 12
        && b[0..4].iter().all(|c| c.is_ascii_hexdigit())
        && b[4] == b':'
        && b[5..7].iter().all(|c| c.is_ascii_hexdigit())
        && b[7] == b':'
        && b[8..10].iter().all(|c| c.is_ascii_hexdigit())
        && b[10] == b'.'
        && b[11].is_ascii_hexdigit()
}

use anyhow::{anyhow, Context, Result};
use crossbeam_channel::Sender as CbSender;
use serde::Serialize;
use waydeck_proto::{HdrMetadata, InputEvent};
use waydeck_sync::now_us;

pub use color_management::{ColorManagementHandler, ColorManagementState, SurfaceColorSpace, SurfaceColorState};
use smithay::backend::allocator::dmabuf::Dmabuf;
use smithay::backend::allocator::{Buffer as AllocBuffer, Format as DrmFormat, Fourcc, Modifier};
use smithay::backend::drm::{DrmDeviceFd, DrmNode};
use smithay::backend::input::{Axis, AxisSource, ButtonState, KeyState};
use smithay::input::keyboard::{
    FilterResult, Keycode, KeyboardTarget, KeysymHandle, ModifiersState, XkbConfig,
};
use smithay::input::pointer::{
    AxisFrame, ButtonEvent, CursorImageStatus, GestureHoldBeginEvent, GestureHoldEndEvent,
    GesturePinchBeginEvent, GesturePinchEndEvent, GesturePinchUpdateEvent,
    GestureSwipeBeginEvent, GestureSwipeEndEvent, GestureSwipeUpdateEvent, MotionEvent,
    PointerTarget, RelativeMotionEvent,
};
use smithay::input::touch::{
    DownEvent as TouchDownEvent, MotionEvent as TouchMotionEvent, OrientationEvent, ShapeEvent,
    TouchTarget, UpEvent as TouchUpEvent,
};
use smithay::input::{Seat, SeatHandler, SeatState};
use smithay::output::{Mode as OutputMode, Output, PhysicalProperties, Subpixel};
use smithay::reexports::calloop::channel as calloop_channel;
use smithay::reexports::calloop::generic::Generic;
use smithay::reexports::calloop::{
    EventLoop, Interest, LoopHandle, Mode as CalloopMode, PostAction, RegistrationToken,
};
use smithay::reexports::wayland_protocols::wp::presentation_time::server::wp_presentation_feedback;
use smithay::reexports::wayland_protocols::xdg::decoration::zv1::server::zxdg_toplevel_decoration_v1;
use smithay::reexports::wayland_protocols::xdg::shell::server::xdg_toplevel;
use smithay::reexports::wayland_server::backend::{ClientData, ClientId, DisconnectReason};
use smithay::reexports::wayland_server::protocol::wl_buffer::WlBuffer;
use smithay::reexports::wayland_server::protocol::wl_output::WlOutput;
use smithay::reexports::wayland_server::protocol::wl_seat::WlSeat;
use smithay::reexports::wayland_server::protocol::wl_shm;
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::reexports::wayland_server::backend::ObjectId;
use smithay::reexports::wayland_server::{Client, Display, DisplayHandle, Resource};
use smithay::utils::{
    DeviceFd, IsAlive, Logical, Point, Rectangle, Serial, Size, Transform, SERIAL_COUNTER,
};
use smithay::wayland::buffer::BufferHandler;
use smithay::wayland::compositor::{
    get_parent, with_states, with_surface_tree_downward, BufferAssignment, CompositorClientState,
    CompositorHandler, CompositorState, SurfaceAttributes, TraversalAction,
};
use smithay::wayland::cursor_shape::CursorShapeManagerState;
use smithay::wayland::dmabuf::{
    get_dmabuf, DmabufFeedbackBuilder, DmabufGlobal, DmabufHandler, DmabufState, ImportNotifier,
};
use smithay::wayland::drm_syncobj::{
    supports_syncobj_eventfd, DrmSyncPoint, DrmSyncobjCachedState, DrmSyncobjHandler,
    DrmSyncobjState,
};
use smithay::wayland::keyboard_shortcuts_inhibit::{
    KeyboardShortcutsInhibitHandler, KeyboardShortcutsInhibitState, KeyboardShortcutsInhibitor,
};
use smithay::wayland::output::{OutputHandler, OutputManagerState};
use smithay::wayland::pointer_constraints::{
    with_pointer_constraint, PointerConstraintsHandler, PointerConstraintsState,
};
use smithay::wayland::relative_pointer::RelativePointerManagerState;
use smithay::wayland::seat::WaylandFocus;
use smithay::wayland::selection::data_device::{
    ClientDndGrabHandler, DataDeviceHandler, DataDeviceState, ServerDndGrabHandler,
};
use smithay::wayland::selection::SelectionHandler;
use smithay::wayland::shell::xdg::decoration::{XdgDecorationHandler, XdgDecorationState};
use smithay::wayland::shell::xdg::{
    PopupSurface, PositionerState, ToplevelSurface, XdgShellHandler, XdgShellState,
    XdgToplevelSurfaceData,
};
use smithay::wayland::shm::{with_buffer_contents, ShmHandler, ShmState};
use smithay::wayland::socket::ListeningSocketSource;
use smithay::wayland::presentation::{
    PresentationFeedbackCachedState, PresentationState, Refresh,
};
use smithay::wayland::single_pixel_buffer::SinglePixelBufferState;
use smithay::wayland::tablet_manager::TabletSeatHandler;
use smithay::wayland::viewporter::ViewporterState;
use smithay::wayland::xwayland_keyboard_grab::{
    XWaylandKeyboardGrabHandler, XWaylandKeyboardGrabState,
};
use smithay::wayland::xwayland_shell::{XWaylandShellHandler, XWaylandShellState};
use smithay::xwayland::xwm::{Reorder, ResizeEdge, XwmId};
use smithay::xwayland::{X11Surface, X11Wm, XWayland, XWaylandClientData, XWaylandEvent, XwmHandler};
use smithay::{
    delegate_compositor, delegate_cursor_shape, delegate_data_device, delegate_dmabuf,
    delegate_drm_syncobj, delegate_keyboard_shortcuts_inhibit, delegate_output,
    delegate_pointer_constraints, delegate_presentation, delegate_relative_pointer, delegate_seat,
    delegate_shm, delegate_single_pixel_buffer, delegate_viewporter, delegate_xdg_decoration,
    delegate_xdg_shell, delegate_xwayland_keyboard_grab, delegate_xwayland_shell,
};
use tracing::{debug, error, info, warn};

use crate::encode::{query_vulkan_drm_modifiers, DmabufDescriptor};
use crate::osd::{KeyInject, OsdHandle, OsdState};

#[derive(Debug, Clone)]
pub struct CompositorConfig {
    pub socket_name: Option<String>,
    /// Single resolved GPU for the whole pipeline (compositor + XWayland + encoder).
    pub pipeline: waydeck_gpu::PipelineGpu,
    pub width: u32,
    pub height: u32,
    pub fps_num: u32,
    pub fps_den: u32,
    pub enable_xwayland: bool,
    /// Enable the server-composited stream OSD (floating toolbar + virtual keyboard).
    pub enable_osd: bool,
    /// Disable advertising `wp_linux_drm_syncobj_v1` explicit sync (fall back to implicit sync).
    /// Kept per-compositor so isolated debug sessions can A/B explicit sync without touching
    /// the live streaming compositor's environment.
    pub disable_syncobj: bool,
}

/// A surface with no content commit for this long is considered idle; a mapped window stacked
/// above it that commits content may then take over Direct Scanout (static dialog over a static
/// app, or a game finishing its loading screen after the launcher went idle).
const ACTIVE_IDLE_US: u64 = 150_000;
/// A non-active window committing at least this many content frames within
/// `SUSTAINED_WINDOW_US` is actively rendering and may take over a still-live active window
/// when stacked above it (new game/launcher window over an old animating one).
const SUSTAINED_COMMITS: u32 = 3;
const SUSTAINED_WINDOW_US: u64 = 500_000;

/// Optional commit-path tracing for debugging scanout hand-off (`WAYDECK_TRACE_COMMITS=1`).
fn commit_trace_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| {
        matches!(
            std::env::var("WAYDECK_TRACE_COMMITS").as_deref(),
            Ok("1" | "true" | "yes")
        )
    })
}

static TRACE_COMMIT_LAST_MS: AtomicU64 = AtomicU64::new(0);
static TRACE_FOCUS_LAST_MS: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Copy, Default)]
struct SurfaceActivity {
    last_commit_us: u64,
    burst_start_us: u64,
    burst_commits: u32,
}

/// Decides whether a freshly committed surface should replace the active Direct Scanout target.
/// `active_pos`/`cand_pos` are positions in the MRU window stack (larger = more recently promoted).
fn should_switch_active(
    active_pos: Option<usize>,
    active_last_commit_us: u64,
    cand_pos: usize,
    cand_burst_commits: u32,
    cand_is_focused: bool,
    now_us: u64,
) -> bool {
    let Some(active_pos) = active_pos else {
        return true;
    };
    let active_idle = active_last_commit_us == 0
        || now_us.saturating_sub(active_last_commit_us) >= ACTIVE_IDLE_US;
    // If the current target has stopped producing content (loading pause, app hiccup, or a
    // one-shot window that grabbed scanout), any real window that is actually painting may
    // take over so the stream never freezes on a stale frame. Focus is NOT changed by this
    // hand-off, so a loading game keeps its input focus/activation.
    if active_idle {
        return true;
    }
    // An actively painting target may only be replaced by a real window stacked above it.
    if cand_pos <= active_pos {
        return false;
    }
    // A newly mapped real window (game/launcher/dialog) that already received provisional
    // focus takes over at its first content frame; otherwise require sustained rendering.
    // Transient helper windows are rejected by `consider_active_switch` before reaching here.
    cand_is_focused || cand_burst_commits >= SUSTAINED_COMMITS
}

/// Frame captured by the headless Wayland compositor at a `FramePacer` tick.
pub enum CapturedFrame {
    Dmabuf {
        width: u32,
        height: u32,
        drm_fourcc: u32,
        drm_modifier: u64,
        fds: Vec<OwnedFd>,
        offsets: [u32; 4],
        strides: [u32; 4],
        sync_fd: Option<OwnedFd>,
        color_space: SurfaceColorSpace,
        hdr_metadata: Option<HdrMetadata>,
        committed_us: u64,
        /// Monotonic timestamp (us) when the producer's GPU work finished (`sync_fd` signaled)
        /// and the frame entered the compositor's ready slot.
        ready_us: u64,
        release_token: u64,
        /// Number of additional unready DMA-BUF frames still rendering on the GPU when
        /// this ready frame was captured.
        pending_unready_depth: usize,
    },
    Shm {
        pixels: Vec<u8>,
        width: u32,
        height: u32,
        stride: u32,
        drm_fourcc: u32,
        color_space: SurfaceColorSpace,
        hdr_metadata: Option<HdrMetadata>,
        committed_us: u64,
    },
}

impl CapturedFrame {
    pub fn committed_us(&self) -> u64 {
        match self {
            Self::Dmabuf { committed_us, .. } | Self::Shm { committed_us, .. } => *committed_us,
        }
    }

    pub fn ready_us(&self) -> u64 {
        match self {
            Self::Dmabuf { ready_us, .. } => *ready_us,
            Self::Shm { committed_us, .. } => *committed_us,
        }
    }

    pub fn color_space(&self) -> SurfaceColorSpace {
        match self {
            Self::Dmabuf { color_space, .. } | Self::Shm { color_space, .. } => *color_space,
        }
    }

    pub fn hdr_metadata(&self) -> Option<HdrMetadata> {
        match self {
            Self::Dmabuf { hdr_metadata, .. } | Self::Shm { hdr_metadata, .. } => *hdr_metadata,
        }
    }

    pub fn as_dmabuf_descriptor(&self) -> Option<DmabufDescriptor> {
        match self {
            Self::Dmabuf {
                width,
                height,
                drm_fourcc,
                drm_modifier,
                fds,
                offsets,
                strides,
                sync_fd,
                color_space,
                ..
            } => {
                let mut raw_fds = [-1; 4];
                for (i, fd) in fds.iter().take(4).enumerate() {
                    raw_fds[i] = fd.as_raw_fd();
                }
                Some(DmabufDescriptor {
                    width: *width,
                    height: *height,
                    drm_fourcc: *drm_fourcc,
                    drm_modifier: *drm_modifier,
                    num_planes: fds.len().min(4) as u32,
                    fds: raw_fds,
                    offsets: *offsets,
                    strides: *strides,
                    sync_fd: sync_fd.as_ref().map(|f| f.as_raw_fd()),
                    color_space: *color_space,
                })
            }
            Self::Shm { .. } => None,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct WindowDiagnostics {
    pub protocol: String,
    pub title: Option<String>,
    pub app_id: Option<String>,
    pub width: i32,
    pub height: i32,
    pub fullscreen: bool,
    pub override_redirect: bool,
    pub is_active: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct CompositorDiagnostics {
    pub wayland_display: String,
    pub x11_display: Option<String>,
    pub output_width: u32,
    pub output_height: u32,
    pub has_syncobj: bool,
    pub connected_clients_total: u64,
    pub active_clients: u64,
    pub windows: Vec<WindowDiagnostics>,
    pub active_surface_desc: Option<String>,
    pub active_surface_idle_ms: u64,
    pub active_frame_size: Option<(u32, u32)>,
    pub total_commits: u64,
    pub total_dmabuf_commits: u64,
    pub total_shm_commits: u64,
    pub last_buffer_type: Option<String>,
    pub last_drm_fourcc: Option<String>,
    pub last_color_space: Option<String>,
    pub pointer_locked: bool,
}

fn fourcc_to_string(fourcc: u32) -> String {
    let bytes = fourcc.to_le_bytes();
    if bytes.iter().all(|b| b.is_ascii_graphic() || *b == b' ') {
        String::from_utf8_lossy(&bytes).trim().to_owned()
    } else {
        format!("0x{fourcc:08x}")
    }
}

enum CompositorCmd {
    TickAndCapture {
        presentation_time_ms: u32,
        reply: CbSender<Option<CapturedFrame>>,
    },
    InspectState {
        reply: CbSender<CompositorDiagnostics>,
    },
    ReleaseDmabuf {
        token: u64,
        presentation_time_ms: Option<u32>,
    },
    InjectInput(InputEvent),
    ResizeOutput {
        width: u32,
        height: u32,
        fps_num: u32,
        fps_den: u32,
    },
    SetHdrMode(bool),
    ClearFrames,
    WakeForResume,
    Shutdown,
}

const CURSOR_HIDDEN_SENTINEL: u64 = u64::MAX;

/// Handle to the isolated headless Smithay Wayland (+ optional XWayland) compositor thread.
pub struct HeadlessCompositorHandle {
    wayland_display: String,
    x11_display: Arc<Mutex<Option<String>>>,
    cursor_pos_packed: Arc<AtomicU64>,
    has_syncobj: bool,
    osd: Option<OsdHandle>,
    cmd_tx: calloop_channel::Sender<CompositorCmd>,
    frame_notify_rx: crossbeam_channel::Receiver<()>,
    thread: Option<JoinHandle<()>>,
}

impl HeadlessCompositorHandle {
    pub fn start(cfg: CompositorConfig) -> Result<Self> {
        let (ready_tx, ready_rx) = crossbeam_channel::bounded::<Result<(String, bool)>>(1);
        let (cmd_tx, cmd_rx) = calloop_channel::channel::<CompositorCmd>();
        let (frame_notify_tx, frame_notify_rx) = crossbeam_channel::bounded::<()>(1);
        let x11_display = Arc::new(Mutex::new(None));
        let x11_display_bg = Arc::clone(&x11_display);
        // Start hidden until pointer activity arrives (avoids a stray arrow in gamepad-only games).
        let cursor_pos_packed = Arc::new(AtomicU64::new(CURSOR_HIDDEN_SENTINEL));
        let cursor_pos_bg = Arc::clone(&cursor_pos_packed);
        let osd = cfg
            .enable_osd
            .then(|| Arc::new(Mutex::new(OsdState::new(cfg.width, cfg.height))));
        let osd_bg = osd.clone();

        let is_debug_compositor = cfg
            .socket_name
            .as_deref()
            .is_some_and(|n| n.starts_with("waydeck-debug-"));
        let thread = thread::Builder::new()
            .name("waydeck-wayland".into())
            .spawn(move || {
                // wayland-backend 0.3.x can panic mid-dispatch (e.g. common_poll.rs
                // `client.map.with(child_id).unwrap()` during client teardown). Because the
                // calloop handle is kept alive in a cycle, the dead compositor's command
                // channel stays open and every tick times out forever instead of failing.
                // For the live compositor, force a clean process exit so waydeckd (or
                // systemd as a last resort) restarts the service instead of leaving
                // a zombie compositor.
                let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    run_compositor_loop(
                        cfg,
                        cmd_rx,
                        ready_tx.clone(),
                        x11_display_bg,
                        cursor_pos_bg,
                        osd_bg,
                        frame_notify_tx,
                    )
                }));
                match outcome {
                    Ok(Ok(())) => {}
                    Ok(Err(e)) => {
                        let _ = ready_tx.try_send(Err(e));
                    }
                    Err(_) => {
                        error!(
                            is_debug_compositor,
                            "Wayland compositor thread panicked; exiting for supervisor restart"
                        );
                        if !is_debug_compositor {
                            std::process::exit(1);
                        }
                    }
                }
            })
            .context("failed to spawn headless Smithay compositor thread")?;

        let (wayland_display, has_syncobj) = ready_rx
            .recv_timeout(Duration::from_secs(5))
            .context("timed out waiting for Smithay compositor startup")??;

        info!(
            wayland_display = %wayland_display,
            has_syncobj,
            "Smithay headless Wayland compositor ready"
        );

        Ok(Self {
            wayland_display,
            x11_display,
            cursor_pos_packed,
            has_syncobj,
            osd,
            cmd_tx,
            frame_notify_rx,
            thread: Some(thread),
        })
    }

    pub fn cursor_pos(&self) -> Option<(i32, i32)> {
        let v = self.cursor_pos_packed.load(Ordering::Relaxed);
        if v == CURSOR_HIDDEN_SENTINEL {
            return None;
        }
        let x = (v >> 32) as i32;
        let y = (v & 0xffff_ffff) as i32;
        (x >= 0 && y >= 0).then_some((x, y))
    }

    pub fn wayland_display(&self) -> &str {
        &self.wayland_display
    }

    pub fn x11_display(&self) -> Option<String> {
        self.x11_display.lock().unwrap().clone()
    }

    pub fn has_syncobj(&self) -> bool {
        self.has_syncobj
    }

    /// Shared stream OSD state (floating toolbar), when enabled for this compositor.
    pub fn osd(&self) -> Option<OsdHandle> {
        self.osd.clone()
    }

    /// Driven by `FramePacer` (Virtual VSync PLL or Fixed Period):
    /// captures the latest Direct Scanout DMA-BUF (or SHM) frame and releases `wl_surface.frame` callbacks!
    pub fn tick_and_capture(&self, presentation_time_ms: u32) -> Result<Option<CapturedFrame>> {
        let (reply_tx, reply_rx) = crossbeam_channel::bounded(1);
        self.cmd_tx
            .send(CompositorCmd::TickAndCapture {
                presentation_time_ms,
                reply: reply_tx,
            })
            .map_err(|_| anyhow!("compositor command channel closed"))?;
        reply_rx
            .recv_timeout(Duration::from_millis(250))
            .map_err(|_| anyhow!("timed out waiting for compositor frame capture"))
    }

    /// Blocks until the active client commits a new frame (or `timeout` elapses).
    /// Used for zero-stall catch-up when a client (e.g. nested KWin) misses a tick by ~1ms
    /// or wakes up from a static desktop.
    pub fn wait_frame_ready(&self, timeout: Duration) -> bool {
        self.frame_notify_rx.recv_timeout(timeout).is_ok()
    }

    /// Drains any pending frame-ready notification token before entering catch-up wait.
    pub fn drain_frame_notify(&self) {
        while self.frame_notify_rx.try_recv().is_ok() {}
    }

    /// Releases a Direct Scanout `wl_buffer` and signals its explicit sync `release_point`
    /// once GPU compute/encode has finished reading it, optionally delivering deferred
    /// `wl_surface.frame` / `wp_presentation_feedback` callbacks in the same flush.
    pub fn release_dmabuf(&self, token: u64) {
        let _ = self.cmd_tx.send(CompositorCmd::ReleaseDmabuf {
            token,
            presentation_time_ms: None,
        });
    }

    /// Toggles HDR10 capability on the virtual Wayland output (`wp_color_manager_v1`),
    /// notifying clients via `image_description_changed` and `preferred_changed`.
    pub fn set_hdr_mode(&self, enabled: bool) {
        let _ = self.cmd_tx.send(CompositorCmd::SetHdrMode(enabled));
    }

    /// Releases the DMA-BUF lease and immediately fires `wl_surface.frame` + presentation
    /// callbacks in the same Wayland socket flush so double-buffered compositors (KWin 6)
    /// always have a free swapchain buffer ready when they wake up.
    pub fn release_dmabuf_and_signal(&self, token: u64, presentation_time_ms: u32) {
        let _ = self.cmd_tx.send(CompositorCmd::ReleaseDmabuf {
            token,
            presentation_time_ms: Some(presentation_time_ms),
        });
    }

    /// Directly injects client keyboard/mouse events into the isolated Smithay `wl_seat`.
    pub fn inject_input(&self, ev: InputEvent) {
        let _ = self.cmd_tx.send(CompositorCmd::InjectInput(ev));
    }

    /// Reconfigures the virtual `wl_output` resolution and refresh rate dynamically.
    pub fn resize_output(&self, width: u32, height: u32, fps_num: u32, fps_den: u32) {
        let _ = self.cmd_tx.send(CompositorCmd::ResizeOutput {
            width,
            height,
            fps_num,
            fps_den,
        });
    }

    /// Inspects current Wayland/X11 windows, connected clients, and frame commit metrics.
    pub fn inspect_state(&self) -> Result<CompositorDiagnostics> {
        let (reply_tx, reply_rx) = crossbeam_channel::bounded(1);
        self.cmd_tx
            .send(CompositorCmd::InspectState { reply: reply_tx })
            .map_err(|_| anyhow!("compositor command channel closed"))?;
        reply_rx
            .recv_timeout(Duration::from_millis(500))
            .map_err(|_| anyhow!("timed out waiting for compositor diagnostics"))
    }

    /// Drops any cached unconsumed or SHM frames (e.g. when switching/stopping apps)
    /// so a previous launcher like Lutris can never flash over a newly launched session.
    pub fn clear_frames(&self) {
        let _ = self.cmd_tx.send(CompositorCmd::ClearFrames);
    }

    /// Wakes an already-running app on Moonlight resume (`is_resume=true`) so it immediately
    /// produces a fresh frame (or re-emits cached SHM) for the new session's initial IDR.
    pub fn wake_for_resume(&self) {
        let _ = self.cmd_tx.send(CompositorCmd::WakeForResume);
    }

    /// Requests a fresh frame from the active client / re-emits cached SHM so OSD-only updates
    /// become visible even when the underlying app is otherwise static.
    pub fn request_repaint(&self) {
        let _ = self.cmd_tx.send(CompositorCmd::WakeForResume);
    }

    pub fn shutdown(&self) {
        let _ = self.cmd_tx.send(CompositorCmd::Shutdown);
    }
}

impl Drop for HeadlessCompositorHandle {
    fn drop(&mut self) {
        self.shutdown();
        if let Some(h) = self.thread.take() {
            let _ = h.join();
        }
    }
}

#[derive(Default)]
struct ClientCounters {
    connected_total: AtomicU64,
    active: AtomicU64,
}

struct ClientState {
    compositor_state: CompositorClientState,
    counters: Arc<ClientCounters>,
}

impl ClientData for ClientState {
    fn initialized(&self, _client_id: ClientId) {
        self.counters.connected_total.fetch_add(1, Ordering::Relaxed);
        self.counters.active.fetch_add(1, Ordering::Relaxed);
    }
    fn disconnected(&self, _client_id: ClientId, _reason: DisconnectReason) {
        let mut cur = self.counters.active.load(Ordering::Relaxed);
        while cur > 0 {
            match self.counters.active.compare_exchange_weak(
                cur,
                cur - 1,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => break,
                Err(next) => cur = next,
            }
        }
    }
}

struct StoredDmabuf {
    seq: u64,
    dmabuf: Dmabuf,
    buffer: WlBuffer,
    acquire_point: Option<DrmSyncPoint>,
    /// Cached sync_file exported from `acquire_point` so we can watch GPU readiness on
    /// `calloop` without repeating ioctls, then hand the fd directly to the Vulkan encoder.
    acquire_sync_fd: Option<OwnedFd>,
    /// Active `calloop` one-shot watcher registered on a dup of `acquire_sync_fd`.
    watch_token: Option<RegistrationToken>,
    release_point: Option<DrmSyncPoint>,
    color_space: SurfaceColorSpace,
    hdr_metadata: Option<HdrMetadata>,
    committed_us: u64,
    /// Monotonic timestamp (us) when this DMA-BUF became GPU-ready.
    ready_us: u64,
}

fn sync_fd_is_signaled(fd: RawFd) -> bool {
    let mut pfd = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    let rc = unsafe { libc::poll(&mut pfd, 1, 0) };
    rc > 0 && (pfd.revents & (libc::POLLIN | libc::POLLERR | libc::POLLNVAL)) != 0
}

impl StoredDmabuf {
    fn ensure_sync_fd(&mut self) -> Option<RawFd> {
        if self.acquire_sync_fd.is_none()
            && let Some(ref ap) = self.acquire_point
            && let Ok(fd) = ap.export_sync_file()
        {
            self.acquire_sync_fd = Some(fd);
        }
        self.acquire_sync_fd.as_ref().map(|f| f.as_raw_fd())
    }

    /// Returns true when the producer's GPU work for this DMA-BUF has already completed
    /// (or no explicit sync acquire point was attached), so reading it will not stall.
    fn is_ready(&mut self) -> bool {
        if self.acquire_point.is_none() {
            return true;
        }
        match self.ensure_sync_fd() {
            Some(fd) => sync_fd_is_signaled(fd),
            None => false,
        }
    }

    fn take_sync_fd(&mut self) -> Option<OwnedFd> {
        let _ = self.ensure_sync_fd();
        self.acquire_sync_fd.take()
    }
}

/// Maximum number of unready (still rendering on GPU) DMA-BUF commits tracked by the
/// compositor's async `sync_fd` watcher pool. Sizing to 3 matches standard triple-buffered
/// Vulkan/DXVK/VKD3D swapchains so an actively rendering frame is never evicted prematurely,
/// while ready frames are collapsed into a single latest-ready slot (zero queue bloat).
const MAX_PENDING_UNREADY_DMABUFS: usize = 3;

/// Promotes a newly GPU-ready frame into the single `latest_ready` slot, releasing any
/// superseded unconsumed ready frame via `on_drop`.
fn store_latest_ready<T>(
    latest_ready: &mut Option<T>,
    frame: T,
    mut on_drop: impl FnMut(T),
) {
    if let Some(prev) = latest_ready.replace(frame) {
        on_drop(prev);
    }
}

/// Inserts an unready frame into the bounded `unready` pool, evicting the oldest unready
/// frame only if the pool exceeds `max_unready`.
fn push_unready_dmabuf<T>(
    unready: &mut VecDeque<T>,
    frame: T,
    max_unready: usize,
    mut on_drop: impl FnMut(T),
) {
    unready.push_back(frame);
    while unready.len() > max_unready.max(1) {
        if let Some(evicted) = unready.pop_front() {
            on_drop(evicted);
        }
    }
}

/// Drains any items in `unready` that have already finished GPU rendering (`is_ready`),
/// promoting only the newest ready frame into `latest_ready` and dropping older ready ones.
/// Returns `true` if at least one frame was promoted.
fn drain_ready_from_unready<T>(
    unready: &mut VecDeque<T>,
    latest_ready: &mut Option<T>,
    mut is_ready: impl FnMut(&mut T) -> bool,
    mut on_promote: impl FnMut(&mut T),
    mut on_drop: impl FnMut(T),
) -> bool {
    let mut last_ready_idx = None;
    for (idx, item) in unready.iter_mut().enumerate() {
        if is_ready(item) {
            last_ready_idx = Some(idx);
        }
    }
    let Some(ready_idx) = last_ready_idx else {
        return false;
    };
    let mut promoted = None;
    for idx in 0..=ready_idx {
        if let Some(item) = unready.pop_front() {
            if idx == ready_idx {
                promoted = Some(item);
            } else {
                on_drop(item);
            }
        }
    }
    if let Some(mut frame) = promoted {
        on_promote(&mut frame);
        store_latest_ready(latest_ready, frame, on_drop);
        true
    } else {
        false
    }
}

struct StoredShm {
    surface: WlSurface,
    pixels: Vec<u8>,
    width: u32,
    height: u32,
    stride: u32,
    drm_fourcc: u32,
    color_space: SurfaceColorSpace,
    hdr_metadata: Option<HdrMetadata>,
    committed_us: u64,
}

enum LatestSurfaceFrame {
    Dmabuf(StoredDmabuf),
    Shm(StoredShm),
}

struct InflightDmabufLease {
    buffer: WlBuffer,
    release_point: Option<DrmSyncPoint>,
}

impl InflightDmabufLease {
    fn release(self) {
        if let Some(rp) = self.release_point
            && let Err(e) = rp.signal()
        {
            debug!(error = %e, "explicit sync release_point signal failed");
        }
        self.buffer.release();
    }
}

/// Unified seat focus target covering both native Wayland surfaces (`xdg_toplevel`)
/// and XWayland windows (`X11Surface`). Using `X11Surface` directly as a `KeyboardTarget`
/// ensures Smithay sends `XSetInputFocus`, `WM_TAKE_FOCUS`, and `_NET_ACTIVE_WINDOW`
/// so standalone Wine/Proton/Steam/X11 game windows receive full keyboard & mouse input.
#[derive(Debug, Clone, PartialEq)]
enum FocusTarget {
    Wayland(WlSurface),
    X11(X11Surface),
}

impl FocusTarget {
    fn wl_surface_owned(&self) -> Option<WlSurface> {
        match self {
            Self::Wayland(s) => Some(s.clone()),
            Self::X11(x) => x.wl_surface(),
        }
    }
}

impl IsAlive for FocusTarget {
    fn alive(&self) -> bool {
        match self {
            Self::Wayland(s) => s.alive(),
            Self::X11(x) => x.alive(),
        }
    }
}

impl WaylandFocus for FocusTarget {
    fn wl_surface(&self) -> Option<Cow<'_, WlSurface>> {
        match self {
            Self::Wayland(s) => Some(Cow::Borrowed(s)),
            Self::X11(x) => x.wl_surface().map(Cow::Owned),
        }
    }
}

impl KeyboardTarget<CompositorStateInner> for FocusTarget {
    fn enter(
        &self,
        seat: &Seat<CompositorStateInner>,
        data: &mut CompositorStateInner,
        keys: Vec<KeysymHandle<'_>>,
        serial: Serial,
    ) {
        match self {
            Self::Wayland(s) => KeyboardTarget::enter(s, seat, data, keys, serial),
            Self::X11(x) => KeyboardTarget::enter(x, seat, data, keys, serial),
        }
    }

    fn leave(
        &self,
        seat: &Seat<CompositorStateInner>,
        data: &mut CompositorStateInner,
        serial: Serial,
    ) {
        match self {
            Self::Wayland(s) => KeyboardTarget::leave(s, seat, data, serial),
            Self::X11(x) => KeyboardTarget::leave(x, seat, data, serial),
        }
    }

    fn key(
        &self,
        seat: &Seat<CompositorStateInner>,
        data: &mut CompositorStateInner,
        key: KeysymHandle<'_>,
        state: KeyState,
        serial: Serial,
        time: u32,
    ) {
        match self {
            Self::Wayland(s) => KeyboardTarget::key(s, seat, data, key, state, serial, time),
            Self::X11(x) => KeyboardTarget::key(x, seat, data, key, state, serial, time),
        }
    }

    fn modifiers(
        &self,
        seat: &Seat<CompositorStateInner>,
        data: &mut CompositorStateInner,
        modifiers: ModifiersState,
        serial: Serial,
    ) {
        match self {
            Self::Wayland(s) => KeyboardTarget::modifiers(s, seat, data, modifiers, serial),
            Self::X11(x) => KeyboardTarget::modifiers(x, seat, data, modifiers, serial),
        }
    }
}

impl PointerTarget<CompositorStateInner> for FocusTarget {
    fn enter(
        &self,
        seat: &Seat<CompositorStateInner>,
        data: &mut CompositorStateInner,
        event: &MotionEvent,
    ) {
        match self {
            Self::Wayland(s) => PointerTarget::enter(s, seat, data, event),
            Self::X11(x) => PointerTarget::enter(x, seat, data, event),
        }
    }

    fn motion(
        &self,
        seat: &Seat<CompositorStateInner>,
        data: &mut CompositorStateInner,
        event: &MotionEvent,
    ) {
        match self {
            Self::Wayland(s) => PointerTarget::motion(s, seat, data, event),
            Self::X11(x) => PointerTarget::motion(x, seat, data, event),
        }
    }

    fn relative_motion(
        &self,
        seat: &Seat<CompositorStateInner>,
        data: &mut CompositorStateInner,
        event: &RelativeMotionEvent,
    ) {
        match self {
            Self::Wayland(s) => PointerTarget::relative_motion(s, seat, data, event),
            Self::X11(x) => PointerTarget::relative_motion(x, seat, data, event),
        }
    }

    fn button(
        &self,
        seat: &Seat<CompositorStateInner>,
        data: &mut CompositorStateInner,
        event: &ButtonEvent,
    ) {
        match self {
            Self::Wayland(s) => PointerTarget::button(s, seat, data, event),
            Self::X11(x) => PointerTarget::button(x, seat, data, event),
        }
    }

    fn axis(
        &self,
        seat: &Seat<CompositorStateInner>,
        data: &mut CompositorStateInner,
        frame: AxisFrame,
    ) {
        match self {
            Self::Wayland(s) => PointerTarget::axis(s, seat, data, frame),
            Self::X11(x) => PointerTarget::axis(x, seat, data, frame),
        }
    }

    fn frame(&self, seat: &Seat<CompositorStateInner>, data: &mut CompositorStateInner) {
        match self {
            Self::Wayland(s) => PointerTarget::frame(s, seat, data),
            Self::X11(x) => PointerTarget::frame(x, seat, data),
        }
    }

    fn leave(
        &self,
        seat: &Seat<CompositorStateInner>,
        data: &mut CompositorStateInner,
        serial: Serial,
        time: u32,
    ) {
        match self {
            Self::Wayland(s) => PointerTarget::leave(s, seat, data, serial, time),
            Self::X11(x) => PointerTarget::leave(x, seat, data, serial, time),
        }
    }

    fn gesture_swipe_begin(
        &self,
        seat: &Seat<CompositorStateInner>,
        data: &mut CompositorStateInner,
        event: &GestureSwipeBeginEvent,
    ) {
        match self {
            Self::Wayland(s) => PointerTarget::gesture_swipe_begin(s, seat, data, event),
            Self::X11(x) => PointerTarget::gesture_swipe_begin(x, seat, data, event),
        }
    }

    fn gesture_swipe_update(
        &self,
        seat: &Seat<CompositorStateInner>,
        data: &mut CompositorStateInner,
        event: &GestureSwipeUpdateEvent,
    ) {
        match self {
            Self::Wayland(s) => PointerTarget::gesture_swipe_update(s, seat, data, event),
            Self::X11(x) => PointerTarget::gesture_swipe_update(x, seat, data, event),
        }
    }

    fn gesture_swipe_end(
        &self,
        seat: &Seat<CompositorStateInner>,
        data: &mut CompositorStateInner,
        event: &GestureSwipeEndEvent,
    ) {
        match self {
            Self::Wayland(s) => PointerTarget::gesture_swipe_end(s, seat, data, event),
            Self::X11(x) => PointerTarget::gesture_swipe_end(x, seat, data, event),
        }
    }

    fn gesture_pinch_begin(
        &self,
        seat: &Seat<CompositorStateInner>,
        data: &mut CompositorStateInner,
        event: &GesturePinchBeginEvent,
    ) {
        match self {
            Self::Wayland(s) => PointerTarget::gesture_pinch_begin(s, seat, data, event),
            Self::X11(x) => PointerTarget::gesture_pinch_begin(x, seat, data, event),
        }
    }

    fn gesture_pinch_update(
        &self,
        seat: &Seat<CompositorStateInner>,
        data: &mut CompositorStateInner,
        event: &GesturePinchUpdateEvent,
    ) {
        match self {
            Self::Wayland(s) => PointerTarget::gesture_pinch_update(s, seat, data, event),
            Self::X11(x) => PointerTarget::gesture_pinch_update(x, seat, data, event),
        }
    }

    fn gesture_pinch_end(
        &self,
        seat: &Seat<CompositorStateInner>,
        data: &mut CompositorStateInner,
        event: &GesturePinchEndEvent,
    ) {
        match self {
            Self::Wayland(s) => PointerTarget::gesture_pinch_end(s, seat, data, event),
            Self::X11(x) => PointerTarget::gesture_pinch_end(x, seat, data, event),
        }
    }

    fn gesture_hold_begin(
        &self,
        seat: &Seat<CompositorStateInner>,
        data: &mut CompositorStateInner,
        event: &GestureHoldBeginEvent,
    ) {
        match self {
            Self::Wayland(s) => PointerTarget::gesture_hold_begin(s, seat, data, event),
            Self::X11(x) => PointerTarget::gesture_hold_begin(x, seat, data, event),
        }
    }

    fn gesture_hold_end(
        &self,
        seat: &Seat<CompositorStateInner>,
        data: &mut CompositorStateInner,
        event: &GestureHoldEndEvent,
    ) {
        match self {
            Self::Wayland(s) => PointerTarget::gesture_hold_end(s, seat, data, event),
            Self::X11(x) => PointerTarget::gesture_hold_end(x, seat, data, event),
        }
    }
}

impl TouchTarget<CompositorStateInner> for FocusTarget {
    fn down(
        &self,
        seat: &Seat<CompositorStateInner>,
        data: &mut CompositorStateInner,
        event: &TouchDownEvent,
        seq: Serial,
    ) {
        match self {
            Self::Wayland(s) => TouchTarget::down(s, seat, data, event, seq),
            Self::X11(x) => TouchTarget::down(x, seat, data, event, seq),
        }
    }

    fn up(
        &self,
        seat: &Seat<CompositorStateInner>,
        data: &mut CompositorStateInner,
        event: &TouchUpEvent,
        seq: Serial,
    ) {
        match self {
            Self::Wayland(s) => TouchTarget::up(s, seat, data, event, seq),
            Self::X11(x) => TouchTarget::up(x, seat, data, event, seq),
        }
    }

    fn motion(
        &self,
        seat: &Seat<CompositorStateInner>,
        data: &mut CompositorStateInner,
        event: &TouchMotionEvent,
        seq: Serial,
    ) {
        match self {
            Self::Wayland(s) => TouchTarget::motion(s, seat, data, event, seq),
            Self::X11(x) => TouchTarget::motion(x, seat, data, event, seq),
        }
    }

    fn frame(
        &self,
        seat: &Seat<CompositorStateInner>,
        data: &mut CompositorStateInner,
        seq: Serial,
    ) {
        match self {
            Self::Wayland(s) => TouchTarget::frame(s, seat, data, seq),
            Self::X11(x) => TouchTarget::frame(x, seat, data, seq),
        }
    }

    fn cancel(
        &self,
        seat: &Seat<CompositorStateInner>,
        data: &mut CompositorStateInner,
        seq: Serial,
    ) {
        match self {
            Self::Wayland(s) => TouchTarget::cancel(s, seat, data, seq),
            Self::X11(x) => TouchTarget::cancel(x, seat, data, seq),
        }
    }

    fn shape(
        &self,
        seat: &Seat<CompositorStateInner>,
        data: &mut CompositorStateInner,
        event: &ShapeEvent,
        seq: Serial,
    ) {
        match self {
            Self::Wayland(s) => TouchTarget::shape(s, seat, data, event, seq),
            Self::X11(x) => TouchTarget::shape(x, seat, data, event, seq),
        }
    }

    fn orientation(
        &self,
        seat: &Seat<CompositorStateInner>,
        data: &mut CompositorStateInner,
        event: &OrientationEvent,
        seq: Serial,
    ) {
        match self {
            Self::Wayland(s) => TouchTarget::orientation(s, seat, data, event, seq),
            Self::X11(x) => TouchTarget::orientation(x, seat, data, event, seq),
        }
    }
}

enum ManagedWindow {
    Wayland(ToplevelSurface),
    X11(X11Surface),
}

impl ManagedWindow {
    fn alive(&self) -> bool {
        match self {
            Self::Wayland(t) => t.alive(),
            Self::X11(x) => x.alive() && x.is_mapped(),
        }
    }

    fn wl_surface(&self) -> Option<WlSurface> {
        match self {
            Self::Wayland(t) => Some(t.wl_surface().clone()),
            Self::X11(x) => x.wl_surface(),
        }
    }

    fn focus_target(&self) -> Option<(FocusTarget, WlSurface)> {
        match self {
            Self::Wayland(t) => {
                let s = t.wl_surface().clone();
                Some((FocusTarget::Wayland(s.clone()), s))
            }
            Self::X11(x) => {
                let s = x.wl_surface()?;
                Some((FocusTarget::X11(x.clone()), s))
            }
        }
    }

    fn matches_wayland(&self, target: &ToplevelSurface) -> bool {
        matches!(self, Self::Wayland(t) if t == target)
    }

    fn matches_x11(&self, target: &X11Surface) -> bool {
        matches!(self, Self::X11(x) if x == target)
    }

    fn is_helper(&self) -> bool {
        matches!(self, Self::X11(x) if is_transient_x11_helper(x))
    }
}

/// Returns `true` for an XWayland window that is a transient helper rather than real content.
///
/// Steam/Proton/CEF/IME create many override-redirect and `steam_proton` helper windows during
/// game startup (empty title/class, `Default IME`, `rundll32`, clipboard/overlay helpers) that
/// map, maybe commit one blank frame, and then stay silent. They must never take keyboard focus
/// or the Direct Scanout target, otherwise a live game is displaced and the stream freezes on a
/// black/blank frame while audio keeps playing. Real games/launchers/dialogs carry a non-empty
/// title and a real WM_CLASS (e.g. `Cyberpunk 2077` / `steam_app_1091500`).
fn is_transient_x11_helper_parts(title: &str, class: &str) -> bool {
    title.trim().is_empty()
        || class.trim().is_empty()
        || title == "Default IME"
        || class == "steam_proton"
}

fn is_transient_x11_helper(window: &X11Surface) -> bool {
    is_transient_x11_helper_parts(&window.title(), &window.class())
}

struct CompositorStateInner {
    display_handle: DisplayHandle,
    compositor_state: CompositorState,
    shm_state: ShmState,
    xdg_shell_state: XdgShellState,
    _xdg_decoration_state: XdgDecorationState,
    _viewporter_state: ViewporterState,
    _single_pixel_buffer_state: SinglePixelBufferState,
    _presentation_state: PresentationState,
    color_management_state: ColorManagementState,
    _output_manager_state: OutputManagerState,
    seat_state: SeatState<Self>,
    data_device_state: DataDeviceState,
    dmabuf_state: DmabufState,
    _dmabuf_global: Option<DmabufGlobal>,
    drm_syncobj_state: Option<DrmSyncobjState>,
    _relative_pointer_state: RelativePointerManagerState,
    _pointer_constraints_state: PointerConstraintsState,
    _cursor_shape_state: CursorShapeManagerState,
    keyboard_shortcuts_inhibit_state: KeyboardShortcutsInhibitState,
    _xwayland_keyboard_grab_state: XWaylandKeyboardGrabState,
    xwayland_shell_state: XWaylandShellState,
    xwm: Option<X11Wm>,
    x11_display_shared: Arc<Mutex<Option<String>>>,

    output: Output,
    output_size: Size<i32, Logical>,
    output_refresh_mhz: i32,
    presentation_seq: u64,
    last_pres_time: Duration,
    frame_notify_tx: crossbeam_channel::Sender<()>,
    seat: Seat<Self>,
    pointer_pos: Point<f64, Logical>,
    /// Independent virtual pointer for the OSD so it stays usable while a game holds a
    /// relative pointer lock (which freezes `pointer_pos` to keep the client pointer still).
    osd_pointer: Point<f64, Logical>,
    osd: Option<OsdHandle>,
    cursor_pos_shared: Arc<AtomicU64>,
    cursor_dirty: bool,
    cursor_has_pointer_activity: bool,
    cursor_client_visible: bool,
    cursor_surface: Option<WlSurface>,
    cursor_surface_transparent: bool,
    mouse_button_mask: u8,
    pressed_keys: HashSet<u16>,

    /// Unified MRU stack of Wayland & XWayland windows (top = active fullscreen game or launcher).
    /// Enables seamless `Lutris (Wayland) -> Wine/Proton game (XWayland) -> exit -> back to Lutris`!
    window_stack: Vec<ManagedWindow>,
    /// Active focused window target (Wayland `WlSurface` or XWayland `X11Surface`).
    active_focus: Option<FocusTarget>,
    /// Active focused backing `WlSurface` (Direct Scanout target).
    active_surface: Option<WlSurface>,
    /// Per-root-surface content commit activity used to choose the active Direct Scanout
    /// target. Transient X11 helper windows (Steam overlay/IME/CEF popups) map and get a
    /// wl_surface (sometimes committing a single blank frame) and then stay silent; they must
    /// not displace a live, continuously painting surface (that freezes the stream: black
    /// screen with audio). Tracked by root `wl_surface` id -> activity counters.
    surface_activity: HashMap<ObjectId, SurfaceActivity>,
    /// True once the current `active_surface` has committed at least one frame buffer.
    active_surface_committed: bool,
    /// Dimensions of the last committed frame from `active_surface`, used to invert
    /// aspect-fit letterboxing when mapping pointer coordinates into standalone game windows.
    active_frame_size: Option<(u32, u32)>,

    /// Calloop handle used to register one-shot `sync_fd` readiness watchers so GPU render
    /// completion promotes DMA-BUFs asynchronously without ever blocking the session encoder.
    loop_handle: LoopHandle<'static, CompositorStateInner>,
    next_dmabuf_seq: u64,
    /// Unready DMA-BUF commits whose GPU `acquire_point` (`sync_fd`) has not signaled yet.
    /// Never handed to the session thread until GPU rendering completes.
    pending_unready_dmabufs: VecDeque<StoredDmabuf>,
    /// Single latest-ready DMA-BUF slot (100% GPU-completed). Overwriting drops any older
    /// unconsumed ready frame immediately so capture latency stays strictly bounded.
    latest_ready_dmabuf: Option<StoredDmabuf>,
    /// Most recently committed unconsumed SHM frame from the active surface (mutually
    /// exclusive with `latest_ready_dmabuf` / `pending_unready_dmabufs`).
    latest_shm: Option<StoredShm>,
    /// Cached last SHM frame (bound to its owning `WlSurface`) so cursor motion over a static
    /// Wayland SHM window (e.g. Lutris) re-emits immediately with the updated GPU cursor,
    /// without ever bleeding into a different window (KDE Desktop / Steam DMA-BUF)!
    last_shm: Option<StoredShm>,
    next_lease_token: u64,
    inflight_leases: HashMap<u64, InflightDmabufLease>,
    wayland_display: String,
    has_syncobj: bool,
    client_counters: Arc<ClientCounters>,
    total_commits: u64,
    total_dmabuf_commits: u64,
    total_shm_commits: u64,
    last_buffer_type: Option<String>,
    last_drm_fourcc: Option<String>,
    last_color_space: Option<String>,
    running: bool,
}

impl CompositorStateInner {
    fn promote_wayland(&mut self, surface: ToplevelSurface) {
        self.window_stack.retain(|w| !w.matches_wayland(&surface));
        self.configure_toplevel_fullscreen(&surface);
        let wl_surface = surface.wl_surface().clone();
        self.window_stack.push(ManagedWindow::Wayland(surface));
        self.ensure_focus();
        // Give the freshly mapped toplevel input focus/activation immediately (clients expect
        // a new window to be active), while keeping the displayed Direct Scanout surface on the
        // previous window until the new one actually commits content.
        self.apply_focus(
            Some(FocusTarget::Wayland(wl_surface)),
            self.active_surface.clone(),
        );
    }

    fn promote_x11(&mut self, window: X11Surface) {
        // Ignore tiny 1x1 Wine/Steam dummy helper windows so they never steal fullscreen scanout.
        let geo = window.geometry();
        if window.is_override_redirect() && (geo.size.w < 64 || geo.size.h < 64) {
            return;
        }
        self.window_stack.retain(|w| !w.matches_x11(&window));
        let has_surface = window.wl_surface().is_some();
        // Transient helper windows (Steam/CEF/IME/overlay/Proton helper processes) must neither
        // take input focus nor the Direct Scanout target. They are created as BOTH normal and
        // override-redirect X11 windows, and repeatedly stealing focus from a loading game
        // stalls its render/init loop. Real games/launchers/dialogs carry a non-empty title and
        // a real WM_CLASS.
        let focus_candidate = !is_transient_x11_helper(&window);
        let win_for_focus = window.clone();
        self.window_stack.push(ManagedWindow::X11(window));
        self.ensure_focus();
        // A newly mapped WM-managed X11 window (game/launcher/dialog) must be told it is
        // activated right away; Wine/Proton/DXGI titles may not render their first frame (or
        // even finish loading) while the WM considers a previous window active. Display stays
        // on the previous surface until the new one commits real content.
        if focus_candidate && has_surface {
            self.apply_focus(
                Some(FocusTarget::X11(win_for_focus)),
                self.active_surface.clone(),
            );
        }
    }

    fn cancel_sync_watch(&mut self, frame: &mut StoredDmabuf) {
        if let Some(token) = frame.watch_token.take() {
            // If the sync_fd is already signaled, its OneShot event may already be queued
            // in the current calloop epoll batch; removing it mid-batch causes calloop to
            // log a spurious "event for non-existent source" warning. Letting the OneShot
            // callback fire and return `PostAction::Remove` (no-op since `seq` is removed)
            // cleans it up silently with zero warnings.
            let already_signaled = frame
                .acquire_sync_fd
                .as_ref()
                .is_some_and(|fd| sync_fd_is_signaled(fd.as_raw_fd()));
            if !already_signaled {
                self.loop_handle.remove(token);
            }
        }
    }

    fn release_stored_dmabuf(&mut self, mut frame: StoredDmabuf) {
        self.cancel_sync_watch(&mut frame);
        InflightDmabufLease {
            buffer: frame.buffer,
            release_point: frame.release_point,
        }
        .release();
    }

    fn promote_ready_dmabuf(&mut self, mut frame: StoredDmabuf) {
        self.cancel_sync_watch(&mut frame);
        frame.ready_us = now_us();
        let prev = self.latest_ready_dmabuf.replace(frame);
        if let Some(old) = prev {
            self.release_stored_dmabuf(old);
        }
        let _ = self.frame_notify_tx.try_send(());
    }

    fn register_sync_fd_watch(&mut self, seq: u64, sync_fd: RawFd) -> Option<RegistrationToken> {
        let dup_fd = unsafe { libc::dup(sync_fd) };
        if dup_fd < 0 {
            return None;
        }
        let watch_fd = unsafe { OwnedFd::from_raw_fd(dup_fd) };
        match self.loop_handle.insert_source(
            Generic::new(watch_fd, Interest::READ, CalloopMode::OneShot),
            move |_, _, state| {
                state.on_dmabuf_sync_ready(seq);
                Ok(PostAction::Remove)
            },
        ) {
            Ok(token) => Some(token),
            Err(e) => {
                warn!(error = %e, seq, "failed registering sync_fd calloop watcher");
                None
            }
        }
    }

    fn on_dmabuf_sync_ready(&mut self, seq: u64) {
        let Some(pos) = self
            .pending_unready_dmabufs
            .iter()
            .position(|f| f.seq == seq)
        else {
            return;
        };
        // Drop any older unready frames superseded by this already-ready frame so stale
        // frames never overwrite a newer completed frame.
        let mut to_release = Vec::new();
        let mut ready_frame = None;
        for idx in 0..=pos {
            if let Some(mut item) = self.pending_unready_dmabufs.pop_front() {
                if idx == pos {
                    // OneShot source is already being removed by `PostAction::Remove`.
                    item.watch_token = None;
                    ready_frame = Some(item);
                } else {
                    to_release.push(item);
                }
            }
        }
        for stale in to_release {
            self.release_stored_dmabuf(stale);
        }
        if let Some(frame) = ready_frame {
            self.promote_ready_dmabuf(frame);
        }
    }

    fn poll_unready_dmabufs(&mut self) {
        let mut to_release = Vec::new();
        let promoted = drain_ready_from_unready(
            &mut self.pending_unready_dmabufs,
            &mut self.latest_ready_dmabuf,
            |d| d.is_ready(),
            |f| {
                f.ready_us = now_us();
            },
            |stale| to_release.push(stale),
        );
        // Cancel any active calloop watchers for promoted or dropped frames.
        if let Some(mut ready) = self.latest_ready_dmabuf.take() {
            self.cancel_sync_watch(&mut ready);
            self.latest_ready_dmabuf = Some(ready);
        }
        for stale in to_release {
            self.release_stored_dmabuf(stale);
        }
        if promoted {
            let _ = self.frame_notify_tx.try_send(());
        }
        // Retry exporting/watching sync_fd for any unmaterialized future timeline points.
        let mut to_watch = Vec::new();
        for item in self.pending_unready_dmabufs.iter_mut() {
            if item.watch_token.is_none()
                && let Some(fd) = item.ensure_sync_fd()
            {
                to_watch.push((item.seq, fd));
            }
        }
        for (seq, fd) in to_watch {
            if let Some(token) = self.register_sync_fd_watch(seq, fd)
                && let Some(item) = self
                    .pending_unready_dmabufs
                    .iter_mut()
                    .find(|f| f.seq == seq)
            {
                item.watch_token = Some(token);
            }
        }
    }

    fn enqueue_committed_dmabuf(&mut self, mut dmabuf: StoredDmabuf) {
        let seq = self.next_dmabuf_seq;
        self.next_dmabuf_seq = self.next_dmabuf_seq.wrapping_add(1).max(1);
        dmabuf.seq = seq;

        if dmabuf.is_ready() {
            // Drop any older unready frames superseded by an already-completed newer frame.
            while let Some(stale) = self.pending_unready_dmabufs.pop_front() {
                self.release_stored_dmabuf(stale);
            }
            self.promote_ready_dmabuf(dmabuf);
            return;
        }

        if let Some(fd) = dmabuf.ensure_sync_fd() {
            dmabuf.watch_token = self.register_sync_fd_watch(seq, fd);
        }
        let mut evicted = Vec::new();
        push_unready_dmabuf(
            &mut self.pending_unready_dmabufs,
            dmabuf,
            MAX_PENDING_UNREADY_DMABUFS,
            |old| evicted.push(old),
        );
        for old in evicted {
            self.release_stored_dmabuf(old);
        }
        // Allow 1-frame CPU/GPU pipeline overlap: when only 1 unready frame is currently
        // rendering on the GPU, immediately grant `frame.done` so the game's CPU can prepare
        // frame N+1 in parallel with GPU rendering frame N (eliminating GPU idle bubbles).
        // Once >= 2 unready frames are in flight, hold `frame.done` to prevent 3-frame bloat.
        if self.pending_unready_dmabufs.len() == 1 && self.inflight_leases.is_empty() {
            self.send_frame_callbacks((now_us() / 1000) as u32);
        }
    }

    fn drop_pending_frames(&mut self) {
        if let Some(ready) = self.latest_ready_dmabuf.take() {
            self.release_stored_dmabuf(ready);
        }
        while let Some(old) = self.pending_unready_dmabufs.pop_front() {
            self.release_stored_dmabuf(old);
        }
        self.latest_shm = None;
        self.last_shm = None;
        self.cursor_dirty = false;
    }

    fn clear_frames_on_app_switch(&mut self) {
        self.drop_pending_frames();
        self.active_frame_size = None;
        self.active_surface_committed = false;
        self.ensure_focus();
    }

    fn ensure_focus(&mut self) {
        self.window_stack.retain(|w| w.alive());
        self.surface_activity.retain(|id, _| {
            self.active_surface.as_ref().is_some_and(|s| s.id() == *id)
                || self
                    .window_stack
                    .iter()
                    .any(|w| w.wl_surface().is_some_and(|s| s.id() == *id))
        });

        // Keep the current active surface while its window is still alive/mapped. Changing the
        // active Direct Scanout target is driven by real content commits
        // (`consider_active_switch`), NOT by merely mapping/associating a new wl_surface:
        // XWayland helper windows (Steam overlay/IME/CEF popups) are mapped and get a
        // wl_surface, could commit a single initial blank frame, and then stay silent forever.
        // Letting them replace a running game freezes the stream (black screen, audio only).
        let active_pair = self.window_stack.iter().rev().find_map(|w| {
            let (f, s) = w.focus_target()?;
            (self.active_surface.as_ref() == Some(&s)).then_some((f, s))
        });
        let (surface_focus, target_surface) = if let Some((f, s)) = active_pair {
            (Some(f), Some(s))
        } else {
            // No live active surface: prefer real windows over transient helpers, and within
            // each group prefer a window that has actually committed content, falling back to
            // the topmost surface-bearing window when nothing has painted yet (fresh startup).
            let mut real_with_content: Option<(FocusTarget, WlSurface)> = None;
            let mut real_topmost: Option<(FocusTarget, WlSurface)> = None;
            let mut helper_with_content: Option<(FocusTarget, WlSurface)> = None;
            let mut helper_topmost: Option<(FocusTarget, WlSurface)> = None;
            for w in self.window_stack.iter().rev() {
                let Some((f, s)) = w.focus_target() else {
                    continue;
                };
                let has_content = self
                    .surface_activity
                    .get(&s.id())
                    .is_some_and(|a| a.last_commit_us > 0);
                if w.is_helper() {
                    if has_content && helper_with_content.is_none() {
                        helper_with_content = Some((f.clone(), s.clone()));
                    }
                    if helper_topmost.is_none() {
                        helper_topmost = Some((f, s));
                    }
                } else {
                    if has_content && real_with_content.is_none() {
                        real_with_content = Some((f.clone(), s.clone()));
                    }
                    if real_topmost.is_none() {
                        real_topmost = Some((f, s));
                    }
                }
            }
            match real_with_content
                .or(real_topmost)
                .or(helper_with_content)
                .or(helper_topmost)
            {
                Some((f, s)) => (Some(f), Some(s)),
                None => (None, None),
            }
        };
        // Keep provisional input focus (a newly mapped game/launcher window that has been
        // activated before its first frame arrives) as long as that window is still alive.
        let focus_still_live = self.active_focus.as_ref().is_some_and(|f| {
            f.alive()
                && self
                    .window_stack
                    .iter()
                    .any(|w| w.focus_target().is_some_and(|(wf, _)| &wf == f))
        });
        let target_focus = if focus_still_live {
            self.active_focus.clone()
        } else {
            surface_focus
        };
        self.apply_focus(target_focus, target_surface);
    }

    /// Records a real content-buffer commit from the root surface `root` and updates its
    /// activity/burst counters used to decide Direct Scanout hand-off.
    fn record_content_commit(&mut self, root: &WlSurface) {
        let id = root.id();
        let now = now_us();
        let entry = self.surface_activity.entry(id).or_default();
        if entry.burst_start_us == 0
            || now.saturating_sub(entry.burst_start_us) > SUSTAINED_WINDOW_US
        {
            entry.burst_start_us = now;
            entry.burst_commits = 0;
        }
        entry.last_commit_us = now;
        entry.burst_commits = entry.burst_commits.saturating_add(1);
    }

    /// Called after a mapped window commits real content. Switches the active surface when:
    /// - no live active surface remains (startup / app closed), or
    /// - or the candidate is a real window that either has focus (newly mapped
    ///   game/launcher/dialog painting its first content frame), is actively rendering
    ///   (>= `SUSTAINED_COMMITS` in a burst window) while stacked above the active one, or the
    ///   active target is idle (no content commit for `ACTIVE_IDLE_US`), in which case any
    ///   painting real window may take over and the stream never freezes on a stale frame.
    /// Only the Direct Scanout target changes here; input focus/activation is left untouched
    /// so a loading game is never deactivated. Transient helper windows
    /// (`is_transient_x11_helper`) are never candidates.
    fn consider_active_switch(&mut self, root: &WlSurface) {
        if self
            .active_surface
            .as_ref()
            .is_some_and(|a| a.id() == root.id())
        {
            return;
        }
        let root_id = root.id();
        let Some(cand_pos) = self
            .window_stack
            .iter()
            .position(|w| w.wl_surface().is_some_and(|s| s.id() == root_id))
        else {
            return;
        };
        if self.window_stack[cand_pos].is_helper() {
            return;
        }
        let Some((cand_focus, cand_surface)) = self.window_stack[cand_pos].focus_target() else {
            return;
        };
        let cand_is_focused = self.active_focus.as_ref() == Some(&cand_focus);
        let Some(cand_activity) = self.surface_activity.get(&root_id).copied() else {
            return;
        };
        let now = now_us();
        let active_id = self.active_surface.as_ref().map(|s| s.id());
        let active_pos = active_id.as_ref().and_then(|id| {
            self.window_stack
                .iter()
                .position(|w| w.wl_surface().is_some_and(|s| s.id() == *id))
        });
        let active_last = active_id
            .as_ref()
            .and_then(|id| self.surface_activity.get(id))
            .map(|a| a.last_commit_us)
            .unwrap_or(0);
        if !should_switch_active(
            active_pos,
            active_last,
            cand_pos,
            cand_activity.burst_commits,
            cand_is_focused,
            now,
        ) {
            if commit_trace_enabled() {
                let now_ms = now / 1000;
                let last = TRACE_COMMIT_LAST_MS.load(Ordering::Relaxed);
                if now_ms.saturating_sub(last) >= 200 {
                    TRACE_COMMIT_LAST_MS.store(now_ms, Ordering::Relaxed);
                    let desc = self.describe_surface(root);
                    let active_desc = self
                        .active_surface
                        .as_ref()
                        .map(|s| self.describe_surface(s))
                        .unwrap_or_else(|| "none".into());
                    info!(
                        %desc,
                        active=%active_desc,
                        cand_pos,
                        active_pos = ?active_pos,
                        active_idle_ms = (now.saturating_sub(active_last)) / 1000,
                        cand_burst = cand_activity.burst_commits,
                        cand_is_focused,
                        "TRACE_COMMIT switch rejected"
                    );
                }
            }
            return;
        }
        let target_focus = self.active_focus.clone().or(Some(cand_focus));
        self.apply_focus(target_focus, Some(cand_surface));
    }

    fn describe_surface(&self, s: &WlSurface) -> String {
        for w in &self.window_stack {
            if w.wl_surface().as_ref().is_some_and(|ws| ws.id() == s.id()) {
                return match w {
                    ManagedWindow::X11(x) => format!(
                        "x11:{:x}:'{}':{}:or={}:helper={}",
                        x.window_id(),
                        x.title(),
                        x.class(),
                        x.is_override_redirect(),
                        w.is_helper()
                    ),
                    ManagedWindow::Wayland(_) => "wayland-toplevel".to_string(),
                };
            }
        }
        "orphan-surface".to_string()
    }

    fn apply_focus(&mut self, target_focus: Option<FocusTarget>, target_surface: Option<WlSurface>) {
        let surface_changed = self.active_surface.as_ref() != target_surface.as_ref();
        let focus_changed = self.active_focus.as_ref() != target_focus.as_ref();
        if !surface_changed && !focus_changed {
            return;
        }
        if surface_changed {
            let old = self
                .active_surface
                .as_ref()
                .map(|s| self.describe_surface(s))
                .unwrap_or_else(|| "none".into());
            let new = target_surface
                .as_ref()
                .map(|s| self.describe_surface(s))
                .unwrap_or_else(|| "none".into());
            info!(%old, %new, "SCANOUT_SWITCH");
            // Drop any stale unconsumed DMA-BUF AND stale SHM cache (e.g. Lutris) so the
            // newly focused window (KDE Desktop / Steam / game) takes over with zero flicker!
            self.drop_pending_frames();
            self.active_surface = target_surface;
            self.active_surface_committed = false;
            self.active_frame_size = None;
            self.cursor_client_visible = true;
            self.cursor_surface = None;
            self.cursor_surface_transparent = false;
            self.sync_cursor_shared();
        }
        if focus_changed {
            if commit_trace_enabled() {
                let now_ms = now_us() / 1000;
                let last = TRACE_FOCUS_LAST_MS.load(Ordering::Relaxed);
                if now_ms.saturating_sub(last) >= 200 {
                    TRACE_FOCUS_LAST_MS.store(now_ms, Ordering::Relaxed);
                    info!(old_focus = ?self.active_focus, new_focus = ?target_focus, surface_changed, "TRACE_FOCUS");
                }
            }
            self.active_focus = target_focus.clone();

            // Deactivate non-top X11 windows and activate/raise the newly focused top window.
            let active_x11_id = match self.active_focus {
                Some(FocusTarget::X11(ref x)) => Some(x.window_id()),
                _ => None,
            };
            for w in &self.window_stack {
                if let ManagedWindow::X11(x) = w
                    && !x.is_override_redirect()
                    && Some(x.window_id()) != active_x11_id
                {
                    let _ = x.set_activated(false);
                }
            }

            // Prompt the newly active top window to repaint, activate, and sit atop X11 stacking!
            match self.active_focus.clone() {
                Some(FocusTarget::Wayland(ref surf)) => {
                    if let Some(ManagedWindow::Wayland(t)) = self
                        .window_stack
                        .iter()
                        .rev()
                        .find(|w| w.wl_surface().as_ref() == Some(surf))
                    {
                        self.configure_toplevel_fullscreen(t);
                    }
                }
                Some(FocusTarget::X11(ref x)) => {
                    if !x.is_override_redirect() {
                        let geo = Rectangle::new((0, 0).into(), self.output_size);
                        let _ = x.configure(geo);
                        let _ = x.set_fullscreen(true);
                        let _ = x.set_activated(true);
                    }
                    if let Some(ref mut xwm) = self.xwm {
                        let _ = xwm.raise_window(x);
                    }
                }
                None => {}
            }

            let serial = SERIAL_COUNTER.next_serial();
            if let Some(kb) = self.seat.get_keyboard() {
                kb.set_focus(self, target_focus.clone(), serial);
            }
            // Do NOT send `wl_pointer.enter` synchronously inside `new_toplevel` before the
            // client has mapped/committed its output (nested `kwin_wayland` has not registered
            // its `WaylandOutput` yet, so premature `enter` leaves `m_enteredOutput == nullptr`
            // and crashes KWin in `BackendOutput::modeSize()` on the first `wl_pointer.motion`).
            // Instead, clear old pointer focus here so the first pointer event (motion/click/wheel)
            // delivers a clean `wl_pointer.enter` + `wl_pointer.motion`.
            if let Some(ptr) = self.seat.get_pointer() {
                let loc = self.output_to_surface_point(self.pointer_pos);
                ptr.motion(
                    self,
                    None,
                    &MotionEvent {
                        location: loc,
                        serial,
                        time: (now_us() / 1000) as u32,
                    },
                );
                ptr.frame(self);
            }
        }
    }

    fn output_to_surface_point(&self, pos: Point<f64, Logical>) -> Point<f64, Logical> {
        let Some((src_w, src_h)) = self.active_frame_size else {
            return pos;
        };
        map_output_to_surface(
            pos,
            (self.output_size.w.max(1) as u32, self.output_size.h.max(1) as u32),
            (src_w, src_h),
        )
    }

    fn surface_to_output_point(&self, pos: Point<f64, Logical>) -> Point<f64, Logical> {
        let Some((src_w, src_h)) = self.active_frame_size else {
            return pos;
        };
        map_surface_to_output(
            pos,
            (self.output_size.w.max(1) as u32, self.output_size.h.max(1) as u32),
            (src_w, src_h),
        )
    }

    /// Ensures the seat pointer has entered `active_focus` before delivering button clicks,
    /// scroll events, or activating `zwp_pointer_constraints_v1`.
    fn ensure_pointer_entered(&mut self, serial: Serial, time_ms: u32) {
        let Some(target) = self.active_focus.clone() else {
            return;
        };
        let Some(ptr) = self.seat.get_pointer() else {
            return;
        };
        if ptr.current_focus().as_ref() == Some(&target) {
            return;
        }
        let loc = self.output_to_surface_point(self.pointer_pos);
        ptr.motion(
            self,
            Some((target, Point::<f64, Logical>::from((0.0, 0.0)))),
            &MotionEvent {
                location: loc,
                serial,
                time: time_ms,
            },
        );
    }

    /// Activates any pending pointer constraint (`locked_pointer` / `confined_pointer`) on
    /// the active surface once pointer focus is established, and returns whether pointer is locked.
    fn activate_and_check_pointer_locked(&self) -> bool {
        let Some(ref surf) = self.active_surface else {
            return false;
        };
        let Some(ptr) = self.seat.get_pointer() else {
            return false;
        };
        let mut is_locked = false;
        with_pointer_constraint(surf, &ptr, |c| {
            if let Some(c) = c {
                if !c.is_active() {
                    c.activate();
                }
                is_locked = matches!(
                    &*c,
                    smithay::wayland::pointer_constraints::PointerConstraint::Locked(_)
                );
            }
        });
        is_locked
    }

    fn is_active_pointer_locked(&self) -> bool {
        let Some(ref surf) = self.active_surface else {
            return false;
        };
        let Some(ptr) = self.seat.get_pointer() else {
            return false;
        };
        let mut locked = false;
        with_pointer_constraint(surf, &ptr, |c| {
            if let Some(c) = c {
                locked = matches!(
                    &*c,
                    smithay::wayland::pointer_constraints::PointerConstraint::Locked(_)
                );
            }
        });
        locked
    }

    fn osd_pointer_tuple(&self) -> (f32, f32) {
        (self.osd_pointer.x as f32, self.osd_pointer.y as f32)
    }

    /// Locks the OSD briefly to query whether it needs the software cursor visible while
    /// the game holds a relative pointer lock (hovering the button / open panel / dragging).
    fn osd_wants_cursor(&self) -> bool {
        let Some(ref osd) = self.osd else {
            return false;
        };
        let (px, py) = self.osd_pointer_tuple();
        osd.lock().unwrap().wants_cursor(px, py)
    }

    fn sync_cursor_shared(&mut self) {
        let locked = self.is_active_pointer_locked();
        let osd_cursor = locked && self.osd_wants_cursor();
        let visible = (self.cursor_has_pointer_activity
            && self.cursor_client_visible
            && !self.cursor_surface_transparent
            && !locked)
            || osd_cursor;
        let cursor_pos = if osd_cursor {
            self.osd_pointer
        } else {
            self.pointer_pos
        };
        let next = if visible {
            let x = cursor_pos.x.round().max(0.0) as u32 as u64;
            let y = cursor_pos.y.round().max(0.0) as u32 as u64;
            (x << 32) | y
        } else {
            CURSOR_HIDDEN_SENTINEL
        };
        let prev = self.cursor_pos_shared.swap(next, Ordering::Relaxed);
        if prev != next {
            self.cursor_dirty = true;
            if let Some(ref shm) = self.last_shm
                && self.active_surface.as_ref() == Some(&shm.surface)
            {
                let _ = self.frame_notify_tx.try_send(());
            }
        }
    }

    fn configure_toplevel_fullscreen(&self, toplevel: &ToplevelSurface) {
        toplevel.with_pending_state(|st| {
            st.size = Some(self.output_size);
            st.states.set(xdg_toplevel::State::Fullscreen);
            st.states.set(xdg_toplevel::State::Activated);
        });
        toplevel.send_configure();
    }

    fn send_frame_callbacks(&mut self, presentation_time_ms: u32) {
        let mut notified = Vec::new();
        for w in &self.window_stack {
            if let Some(s) = w.wl_surface()
                && !notified.contains(&s)
            {
                notified.push(s);
            }
        }
        if let Some(active) = &self.active_surface
            && !notified.contains(active)
        {
            notified.push(active.clone());
        }
        self.presentation_seq = self.presentation_seq.wrapping_add(1);
        let seq = self.presentation_seq;
        // `PresentationState` advertises `CLOCK_MONOTONIC`; we MUST pass a real
        // `CLOCK_MONOTONIC` timestamp (NOT process-relative `now_us()`), otherwise
        // nested KWin's `RenderLoop` sees a timestamp hours in the past and falls back
        // to an 8 FPS (125 ms) safety timer.
        // Apply a small 4 ms phase lead so KWin 6's deadline-predictive RenderLoop finishes
        // OpenGL compositing comfortably BEFORE Waydeck's next 60 Hz scanout tick instead of
        // missing by ~1 ms and dropping to 30 FPS half-rate lock!
        let mono_now = {
            let mut ts = libc::timespec {
                tv_sec: 0,
                tv_nsec: 0,
            };
            unsafe {
                libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts);
            }
            Duration::new(ts.tv_sec.max(0) as u64, ts.tv_nsec.max(0) as u32)
        };
        let pres_time = mono_now
            .saturating_sub(Duration::from_millis(4))
            .max(self.last_pres_time);
        self.last_pres_time = pres_time;
        let refresh_mhz = self.output_refresh_mhz.max(1000) as u64;
        let refresh_dur = Duration::from_nanos(1_000_000_000_000 / refresh_mhz);
        let output = &self.output;
        for root in notified {
            with_surface_tree_downward(
                &root,
                (),
                |_, _, _| TraversalAction::DoChildren(()),
                |_surf, states, _| {
                    {
                        let mut attrs = states.cached_state.get::<SurfaceAttributes>();
                        for cb in attrs.current().frame_callbacks.drain(..) {
                            cb.done(presentation_time_ms);
                        }
                    }
                    {
                        let mut pres =
                            states.cached_state.get::<PresentationFeedbackCachedState>();
                        for cb in pres.current().callbacks.drain(..) {
                            cb.presented(
                                output,
                                pres_time,
                                Refresh::Fixed(refresh_dur),
                                seq,
                                wp_presentation_feedback::Kind::Vsync,
                            );
                        }
                    }
                },
                |_, _, _| true,
            );
        }
    }

    fn capture_latest_frame(&mut self) -> Option<CapturedFrame> {
        // Re-evaluate pointer constraint state every frame so unlocking a pointer restores cursor visibility immediately.
        self.sync_cursor_shared();
        // Promote any unready DMA-BUFs whose GPU fence finished right before this tick.
        self.poll_unready_dmabufs();
        let frame = if let Some(dmabuf) = self.latest_ready_dmabuf.take() {
            Some(LatestSurfaceFrame::Dmabuf(dmabuf))
        } else {
            self.latest_shm.take().map(LatestSurfaceFrame::Shm)
        };

        let frame = match frame {
            Some(f) => f,
            None => {
                if self.cursor_dirty
                    && let Some(ref shm) = self.last_shm
                    && self.active_surface.as_ref() == Some(&shm.surface)
                    && shm.surface.alive()
                {
                    self.cursor_dirty = false;
                    return Some(CapturedFrame::Shm {
                        pixels: shm.pixels.clone(),
                        width: shm.width,
                        height: shm.height,
                        stride: shm.stride,
                        drm_fourcc: shm.drm_fourcc,
                        color_space: shm.color_space,
                        hdr_metadata: shm.hdr_metadata,
                        committed_us: now_us(),
                    });
                }
                // Clear stale SHM cache if its owning surface is no longer active.
                if let Some(ref shm) = self.last_shm
                    && (self.active_surface.as_ref() != Some(&shm.surface) || !shm.surface.alive())
                {
                    self.last_shm = None;
                }
                return None;
            }
        };
        self.cursor_dirty = false;
        match frame {
            LatestSurfaceFrame::Dmabuf(mut stored) => {
                // Active surface is delivering GPU DMA-BUF frames; discard any previous SHM cache
                // so a stale SHM window (e.g. Lutris) can never flash on cursor movement.
                self.last_shm = None;
                let width = stored.dmabuf.width();
                let height = stored.dmabuf.height();
                let drm_fourcc = stored.dmabuf.format().code as u32;
                let drm_modifier: u64 = stored.dmabuf.format().modifier.into();

                let mut fds = Vec::new();
                let mut offsets = [0u32; 4];
                let mut strides = [0u32; 4];

                for (i, handle) in stored.dmabuf.handles().take(4).enumerate() {
                    match handle.try_clone_to_owned() {
                        Ok(owned) => fds.push(owned),
                        Err(e) => {
                            warn!(error = %e, "failed to dup DMA-BUF handle");
                            InflightDmabufLease {
                                buffer: stored.buffer,
                                release_point: stored.release_point,
                            }
                            .release();
                            return None;
                        }
                    }
                    offsets[i] = stored.dmabuf.offsets().nth(i).unwrap_or(0);
                    strides[i] = stored.dmabuf.strides().nth(i).unwrap_or(0);
                }

                let sync_fd = stored.take_sync_fd();

                let token = self.next_lease_token;
                self.next_lease_token = self.next_lease_token.wrapping_add(1).max(1);
                self.inflight_leases.insert(
                    token,
                    InflightDmabufLease {
                        buffer: stored.buffer,
                        release_point: stored.release_point,
                    },
                );

                let pending_unready_depth = self.pending_unready_dmabufs.len();
                let ready_us = if stored.ready_us > 0 {
                    stored.ready_us
                } else {
                    stored.committed_us
                };
                Some(CapturedFrame::Dmabuf {
                    width,
                    height,
                    drm_fourcc,
                    drm_modifier,
                    fds,
                    offsets,
                    strides,
                    sync_fd,
                    color_space: stored.color_space,
                    hdr_metadata: stored.hdr_metadata,
                    committed_us: stored.committed_us,
                    ready_us,
                    release_token: token,
                    pending_unready_depth,
                })
            }
            LatestSurfaceFrame::Shm(shm) => {
                self.last_shm = Some(StoredShm {
                    surface: shm.surface,
                    pixels: shm.pixels.clone(),
                    width: shm.width,
                    height: shm.height,
                    stride: shm.stride,
                    drm_fourcc: shm.drm_fourcc,
                    color_space: shm.color_space,
                    hdr_metadata: shm.hdr_metadata,
                    committed_us: shm.committed_us,
                });
                Some(CapturedFrame::Shm {
                    pixels: shm.pixels,
                    width: shm.width,
                    height: shm.height,
                    stride: shm.stride,
                    drm_fourcc: shm.drm_fourcc,
                    color_space: shm.color_space,
                    hdr_metadata: shm.hdr_metadata,
                    committed_us: shm.committed_us,
                })
            }
        }
    }

    /// Raw key injection into the isolated `wl_seat` (shared by Moonlight input and the
    /// OSD virtual keyboard). Suppresses duplicate Pressed (client OS auto-repeat) and
    /// unmatched Released so Wayland/XKB modifier state & game controls never desync.
    fn send_key_raw(&mut self, evdev_code: u16, pressed: bool, time_ms: u32) {
        if pressed {
            if !self.pressed_keys.insert(evdev_code) {
                return;
            }
        } else if !self.pressed_keys.remove(&evdev_code) {
            return;
        }
        let focus_target = self.active_focus.clone();
        let serial = SERIAL_COUNTER.next_serial();
        if let Some(kb) = self.seat.get_keyboard() {
            if kb.current_focus().is_none() && focus_target.is_some() {
                kb.set_focus(self, focus_target, SERIAL_COUNTER.next_serial());
            }
            let state = if pressed {
                KeyState::Pressed
            } else {
                KeyState::Released
            };
            // Wayland/XKB keycodes are Linux evdev scancode + 8.
            let keycode = Keycode::new(evdev_code as u32 + 8);
            kb.input::<(), _>(self, keycode, state, serial, time_ms, |_, _, _| {
                FilterResult::Forward
            });
        }
    }

    fn inject_osd_keys(&mut self, keys: &[KeyInject], time_ms: u32) {
        for k in keys {
            self.send_key_raw(k.evdev, k.pressed, time_ms);
        }
    }

    fn handle_input(&mut self, ev: InputEvent) {
        self.ensure_focus();
        let time_ms = (now_us() / 1000) as u32;
        let serial = SERIAL_COUNTER.next_serial();
        let focus_target = self.active_focus.clone();

        match ev {
            InputEvent::Key {
                evdev_code,
                pressed,
                ..
            } => {
                self.send_key_raw(evdev_code, pressed, time_ms);
            }
            InputEvent::MouseMoveRelative { dx, dy } => {
                self.cursor_has_pointer_activity = true;
                let delta = Point::<f64, Logical>::from((dx as f64, dy as f64));
                // Keep the OSD virtual pointer movable even while a game locks the pointer.
                self.osd_pointer.x = (self.osd_pointer.x + delta.x)
                    .clamp(0.0, (self.output_size.w - 1).max(0) as f64);
                self.osd_pointer.y = (self.osd_pointer.y + delta.y)
                    .clamp(0.0, (self.output_size.h - 1).max(0) as f64);
                if let Some(ref osd) = self.osd {
                    let (px, py) = self.osd_pointer_tuple();
                    let consumed = osd.lock().unwrap().pointer_move(px, py);
                    if consumed {
                        self.sync_cursor_shared();
                        return;
                    }
                }
                // Ensure wl_pointer.enter is delivered BEFORE activating pointer constraints.
                self.ensure_pointer_entered(serial, time_ms);
                let locked = self.activate_and_check_pointer_locked();
                if !locked {
                    self.pointer_pos.x = (self.pointer_pos.x + delta.x)
                        .clamp(0.0, (self.output_size.w - 1).max(0) as f64);
                    self.pointer_pos.y = (self.pointer_pos.y + delta.y)
                        .clamp(0.0, (self.output_size.h - 1).max(0) as f64);
                    self.osd_pointer = self.pointer_pos;
                }
                self.sync_cursor_shared();
                let surface_loc = self.output_to_surface_point(self.pointer_pos);
                let focus = focus_target.map(|t| (t, Point::<f64, Logical>::from((0.0, 0.0))));
                if let Some(ptr) = self.seat.get_pointer() {
                    ptr.motion(
                        self,
                        focus.clone(),
                        &MotionEvent {
                            location: surface_loc,
                            serial,
                            time: time_ms,
                        },
                    );
                    ptr.relative_motion(
                        self,
                        focus,
                        &RelativeMotionEvent {
                            delta,
                            delta_unaccel: delta,
                            utime: now_us(),
                        },
                    );
                    ptr.frame(self);
                }
            }
            InputEvent::MouseMoveAbsolute { x_norm, y_norm } => {
                self.cursor_has_pointer_activity = true;
                let x = (x_norm as f64 / 65535.0) * (self.output_size.w - 1).max(0) as f64;
                let y = (y_norm as f64 / 65535.0) * (self.output_size.h - 1).max(0) as f64;
                self.osd_pointer = Point::from((x, y));
                if let Some(ref osd) = self.osd {
                    let (px, py) = self.osd_pointer_tuple();
                    let consumed = osd.lock().unwrap().pointer_move(px, py);
                    if consumed {
                        self.sync_cursor_shared();
                        return;
                    }
                }
                self.ensure_pointer_entered(serial, time_ms);
                let locked = self.activate_and_check_pointer_locked();

                let prev = self.pointer_pos;
                let delta = Point::<f64, Logical>::from((x - prev.x, y - prev.y));
                if !locked {
                    self.pointer_pos = Point::from((x, y));
                    self.osd_pointer = self.pointer_pos;
                }
                self.sync_cursor_shared();
                let surface_loc = self.output_to_surface_point(self.pointer_pos);
                let focus = focus_target.map(|t| (t, Point::<f64, Logical>::from((0.0, 0.0))));
                if let Some(ptr) = self.seat.get_pointer() {
                    ptr.motion(
                        self,
                        focus.clone(),
                        &MotionEvent {
                            location: surface_loc,
                            serial,
                            time: time_ms,
                        },
                    );
                    if delta.x.abs() > 0.0 || delta.y.abs() > 0.0 {
                        ptr.relative_motion(
                            self,
                            focus,
                            &RelativeMotionEvent {
                                delta,
                                delta_unaccel: delta,
                                utime: now_us(),
                            },
                        );
                    }
                    ptr.frame(self);
                }
            }
            InputEvent::MouseButton { button_mask, .. } => {
                // Route button transitions through the OSD first; consumed clicks never reach
                // the game. This also captures the press/release pair for a toolbar click.
                let diff = button_mask ^ self.mouse_button_mask;
                if let Some(ref osd) = self.osd
                    && diff != 0
                {
                    let (px, py) = self.osd_pointer_tuple();
                    let mut consumed = false;
                    let mut key_batch: Vec<KeyInject> = Vec::new();
                    {
                        let mut guard = osd.lock().unwrap();
                        for bit in 0..5u8 {
                            if diff & (1 << bit) != 0 {
                                let down = (button_mask & (1 << bit)) != 0;
                                let outcome = guard.pointer_button(bit, down, px, py);
                                consumed |= outcome.consumed;
                                key_batch.extend(outcome.keys);
                            }
                        }
                    }
                    if consumed {
                        self.mouse_button_mask = button_mask;
                        if !key_batch.is_empty() {
                            self.inject_osd_keys(&key_batch, time_ms);
                        }
                        self.sync_cursor_shared();
                        return;
                    }
                }
                // Ensure pointer focus is entered on the active game window even if the user
                // clicked immediately after launch without moving the mouse first.
                self.ensure_pointer_entered(serial, time_ms);
                if let Some(ptr) = self.seat.get_pointer() {
                    let codes = [0x110u32, 0x111, 0x112, 0x113, 0x114]; // BTN_LEFT..BTN_EXTRA
                    for (bit, &code) in codes.iter().enumerate() {
                        if (diff & (1 << bit)) != 0 {
                            let down = (button_mask & (1 << bit)) != 0;
                            ptr.button(
                                self,
                                &ButtonEvent {
                                    serial: SERIAL_COUNTER.next_serial(),
                                    time: time_ms,
                                    button: code,
                                    state: if down {
                                        ButtonState::Pressed
                                    } else {
                                        ButtonState::Released
                                    },
                                },
                            );
                        }
                    }
                    self.mouse_button_mask = button_mask;
                    ptr.frame(self);
                }
            }
            InputEvent::MouseWheel { delta_x, delta_y } => {
                if let Some(ref osd) = self.osd {
                    let (px, py) = self.osd_pointer_tuple();
                    if osd.lock().unwrap().pointer_wheel(px, py) {
                        return;
                    }
                }
                self.ensure_pointer_entered(serial, time_ms);
                if let Some(ptr) = self.seat.get_pointer() {
                    let mut frame = AxisFrame::new(time_ms).source(AxisSource::Wheel);
                    if delta_y != 0 {
                        // Moonlight/Windows WHEEL_DELTA uses positive = scroll UP;
                        // Wayland `wl_pointer.axis` uses positive = scroll DOWN.
                        let wy = -(delta_y as i32);
                        frame = frame
                            .v120(Axis::Vertical, wy)
                            .value(Axis::Vertical, (wy as f64 / 120.0) * 15.0);
                    }
                    if delta_x != 0 {
                        let wx = delta_x as i32;
                        frame = frame
                            .v120(Axis::Horizontal, wx)
                            .value(Axis::Horizontal, (wx as f64 / 120.0) * 15.0);
                    }
                    ptr.axis(self, frame);
                    ptr.frame(self);
                }
            }
            InputEvent::ResetAll => {
                if let Some(ref osd) = self.osd {
                    osd.lock().unwrap().reset_inputs();
                }
                let held_keys: Vec<u16> = self.pressed_keys.drain().collect();
                if !held_keys.is_empty()
                    && let Some(kb) = self.seat.get_keyboard()
                {
                    for code in held_keys {
                        let keycode = Keycode::new(code as u32 + 8);
                        kb.input::<(), _>(
                            self,
                            keycode,
                            KeyState::Released,
                            SERIAL_COUNTER.next_serial(),
                            time_ms,
                            |_, _, _| FilterResult::Forward,
                        );
                    }
                }
                if self.mouse_button_mask != 0 {
                    let mask = self.mouse_button_mask;
                    self.mouse_button_mask = 0;
                    if let Some(ptr) = self.seat.get_pointer() {
                        let codes = [0x110u32, 0x111, 0x112, 0x113, 0x114];
                        for (bit, &code) in codes.iter().enumerate() {
                            if (mask & (1 << bit)) != 0 {
                                ptr.button(
                                    self,
                                    &ButtonEvent {
                                        serial: SERIAL_COUNTER.next_serial(),
                                        time: time_ms,
                                        button: code,
                                        state: ButtonState::Released,
                                    },
                                );
                            }
                        }
                        ptr.frame(self);
                    }
                }
                self.sync_cursor_shared();
            }
            InputEvent::Gamepad(_) => {}
        }
    }

    fn snapshot_diagnostics(&mut self) -> CompositorDiagnostics {
        self.ensure_focus();
        let mut windows = Vec::with_capacity(self.window_stack.len());
        for w in &self.window_stack {
            match w {
                ManagedWindow::Wayland(t) if t.alive() => {
                    let surf = t.wl_surface();
                    let (title, app_id) = with_states(surf, |states| {
                        states
                            .data_map
                            .get::<XdgToplevelSurfaceData>()
                            .and_then(|m| m.lock().ok())
                            .map(|d| (d.title.clone(), d.app_id.clone()))
                            .unwrap_or((None, None))
                    });
                    let cur = t.current_state();
                    let fullscreen = cur.states.contains(xdg_toplevel::State::Fullscreen);
                    let size = cur.size.unwrap_or(self.output_size);
                    let is_active = self.active_surface.as_ref() == Some(surf);
                    let (width, height) = if is_active {
                        self.active_frame_size
                            .map(|(w, h)| (w as i32, h as i32))
                            .unwrap_or((size.w, size.h))
                    } else {
                        (size.w, size.h)
                    };
                    windows.push(WindowDiagnostics {
                        protocol: "wayland".into(),
                        title: title.filter(|s| !s.is_empty()),
                        app_id: app_id.filter(|s| !s.is_empty()),
                        width,
                        height,
                        fullscreen,
                        override_redirect: false,
                        is_active,
                    });
                }
                ManagedWindow::X11(x) if x.alive() && x.is_mapped() => {
                    let geo = x.geometry();
                    let title = x.title();
                    let class = x.class();
                    let is_active = self
                        .active_surface
                        .as_ref()
                        .zip(x.wl_surface().as_ref())
                        .is_some_and(|(a, b)| a == b);
                    windows.push(WindowDiagnostics {
                        protocol: "x11".into(),
                        title: (!title.is_empty()).then_some(title),
                        app_id: (!class.is_empty()).then_some(class),
                        width: geo.size.w,
                        height: geo.size.h,
                        fullscreen: x.is_fullscreen(),
                        override_redirect: x.is_override_redirect(),
                        is_active,
                    });
                }
                _ => {}
            }
        }
        CompositorDiagnostics {
            wayland_display: self.wayland_display.clone(),
            x11_display: self.x11_display_shared.lock().unwrap().clone(),
            output_width: self.output_size.w.max(0) as u32,
            output_height: self.output_size.h.max(0) as u32,
            has_syncobj: self.has_syncobj,
            connected_clients_total: self.client_counters.connected_total.load(Ordering::Relaxed),
            active_clients: self.client_counters.active.load(Ordering::Relaxed),
            windows,
            active_surface_desc: self
                .active_surface
                .as_ref()
                .map(|s| self.describe_surface(s)),
            active_surface_idle_ms: self
                .active_surface
                .as_ref()
                .and_then(|s| self.surface_activity.get(&s.id()))
                .map(|a| now_us().saturating_sub(a.last_commit_us) / 1000)
                .unwrap_or(u64::MAX),
            active_frame_size: self.active_frame_size,
            total_commits: self.total_commits,
            total_dmabuf_commits: self.total_dmabuf_commits,
            total_shm_commits: self.total_shm_commits,
            last_buffer_type: self.last_buffer_type.clone(),
            last_drm_fourcc: self.last_drm_fourcc.clone(),
            last_color_space: self.last_color_space.clone(),
            pointer_locked: self.is_active_pointer_locked(),
        }
    }

    fn resize_output(&mut self, width: u32, height: u32, fps_num: u32, fps_den: u32) {
        let refresh = ((fps_num as u64 * 1000) / fps_den.max(1) as u64) as i32;
        let new_mode = OutputMode {
            size: (width as i32, height as i32).into(),
            refresh,
        };
        self.output.change_current_state(
            Some(new_mode),
            Some(Transform::Normal),
            None,
            Some((0, 0).into()),
        );
        self.output.set_preferred(new_mode);
        self.output_size = (width as i32, height as i32).into();
        self.output_refresh_mhz = refresh;
        if let Some(ref osd) = self.osd {
            osd.lock().unwrap().on_screen_resize(width, height);
        }
        if let Some(ref mut xwm) = self.xwm {
            set_randr_primary_output_advancing_seq(xwm, &self.output);
        }

        let geo = Rectangle::new((0, 0).into(), self.output_size);
        for w in &self.window_stack {
            match w {
                ManagedWindow::Wayland(t) if t.alive() => self.configure_toplevel_fullscreen(t),
                ManagedWindow::X11(x) if x.alive() && !x.is_override_redirect() => {
                    let _ = x.configure(geo);
                }
                _ => {}
            }
        }
        info!(width, height, refresh_mhz = refresh, "updated virtual wl_output mode");
    }
}

/* ---- Smithay Wayland Protocol Handler Implementations ---- */

impl BufferHandler for CompositorStateInner {
    fn buffer_destroyed(&mut self, _buffer: &WlBuffer) {}
}

impl CompositorHandler for CompositorStateInner {
    fn compositor_state(&mut self) -> &mut CompositorState {
        &mut self.compositor_state
    }

    fn client_compositor_state<'a>(&self, client: &'a Client) -> &'a CompositorClientState {
        if let Some(state) = client.get_data::<ClientState>() {
            &state.compositor_state
        } else {
            &client
                .get_data::<XWaylandClientData>()
                .expect("Wayland client must have ClientState or XWaylandClientData")
                .compositor_state
        }
    }

    fn commit(&mut self, surface: &WlSurface) {
        self.color_management_state.on_surface_commit(surface);

        // Track cursor surface commits so XWayland/Wine/SDL blank (all-alpha-0) cursor pixmaps
        // hide our GPU software cursor cleanly during fullscreen gameplay.
        if self.cursor_surface.as_ref() == Some(surface) {
            let mut updated_transparent = None;
            with_states(surface, |states| {
                let mut attrs = states.cached_state.get::<SurfaceAttributes>();
                match attrs.current().buffer.take() {
                    Some(BufferAssignment::Removed) => {
                        updated_transparent = Some(true);
                    }
                    Some(BufferAssignment::NewBuffer(buf)) => {
                        updated_transparent = Some(is_cursor_buffer_transparent(&buf));
                        buf.release();
                    }
                    None => {}
                }
            });
            if let Some(transparent) = updated_transparent {
                self.cursor_surface_transparent = transparent;
                self.sync_cursor_shared();
            }
            return;
        }

        // Walk up any wl_subsurface parent chain so nested compositors like KWin 6
        // (which attach a 1x1 single_pixel_buffer on the root xdg_toplevel and commit
        // their full-screen OpenGL DMA-BUF onto a child wl_subsurface) are captured cleanly.
        let mut root = surface.clone();
        while let Some(parent) = get_parent(&root) {
            root = parent;
        }

        // Register active surface if this commit belongs to a live window and focus isn't set yet.
        if self.active_surface.is_none() {
            self.ensure_focus();
            if self.active_surface.is_none() && self.window_stack.is_empty() && root.alive() {
                self.active_focus = Some(FocusTarget::Wayland(root.clone()));
                self.active_surface = Some(root.clone());
            }
        }

        // Only capture buffers from the active surface tree.
        let mut is_target = self
            .active_surface
            .as_ref()
            .is_some_and(|a| *a == root);
        let mut recorded_activity = false;
        if !is_target {
            let root_id = root.id();
            let belongs_to_window = self
                .window_stack
                .iter()
                .any(|w| w.wl_surface().is_some_and(|s| s.id() == root_id));
            // Peek (without consuming) whether this commit carries real content, so a window
            // that actually starts painting can become the active surface and get its first
            // frame captured instead of being dropped.
            let has_content = belongs_to_window
                && with_states(surface, |states| {
                    let mut attrs = states.cached_state.get::<SurfaceAttributes>();
                    match attrs.current().buffer.as_ref() {
                        Some(BufferAssignment::NewBuffer(buf)) => buffer_has_content(buf),
                        _ => false,
                    }
                });
            if commit_trace_enabled() && belongs_to_window {
                let now_ms = now_us() / 1000;
                let last = TRACE_COMMIT_LAST_MS.load(Ordering::Relaxed);
                if now_ms.saturating_sub(last) >= 200 {
                    TRACE_COMMIT_LAST_MS.store(now_ms, Ordering::Relaxed);
                    let desc = self.describe_surface(&root);
                    let active_desc = self
                        .active_surface
                        .as_ref()
                        .map(|s| self.describe_surface(s))
                        .unwrap_or_else(|| "none".into());
                    info!(%desc, has_content, active=%active_desc, "TRACE_COMMIT non-target");
                }
            }
            if has_content {
                self.record_content_commit(&root);
                recorded_activity = true;
                self.consider_active_switch(&root);
                is_target = self.active_surface.as_ref().is_some_and(|a| *a == root);
            }
            if !is_target {
                // Background surface: release its buffer immediately so XWayland/Vulkan never
                // blocks on buffer reuse (including explicit-sync release_point), then return.
                with_states(surface, |states| {
                    let mut attrs = states.cached_state.get::<SurfaceAttributes>();
                    if let Some(BufferAssignment::NewBuffer(buf)) = attrs.current().buffer.take() {
                        let release_point = states
                            .cached_state
                            .get::<DrmSyncobjCachedState>()
                            .current()
                            .release_point
                            .take();
                        InflightDmabufLease {
                            buffer: buf,
                            release_point,
                        }
                        .release();
                    }
                });
                return;
            }
        }

        let committed_us = now_us();
        let active_root = root.clone();
        let root_color_state = self.color_management_state.surface_color_state(&active_root);
        let cm_state_ref = &self.color_management_state;
        let min_subsurface_w = (self.output_size.w.max(256) as u32) / 2;
        let min_subsurface_h = (self.output_size.h.max(256) as u32) / 2;
        let mut best_frame: Option<(u64, LatestSurfaceFrame)> = None;

        let mut inspect_surface = |surf: &WlSurface, is_root_surf: bool| {
            let mut extracted: Option<(u64, LatestSurfaceFrame)> = None;
            let surf_color = cm_state_ref.surface_color_state(surf);
            let color_state = if surf_color.color_space != SurfaceColorSpace::Sdr
                || surf_color.hdr_metadata.is_some()
            {
                surf_color
            } else {
                root_color_state
            };
            with_states(surf, |states| {
                let mut attrs = states.cached_state.get::<SurfaceAttributes>();
                let Some(BufferAssignment::NewBuffer(buf)) = attrs.current().buffer.take() else {
                    return;
                };

                if let Ok(dmabuf) = get_dmabuf(&buf) {
                    let dmabuf_cloned = dmabuf.clone();
                    let w = dmabuf_cloned.width();
                    let h = dmabuf_cloned.height();
                    let (acquire_point, release_point) = {
                        let mut sync_state = states.cached_state.get::<DrmSyncobjCachedState>();
                        let cur = sync_state.current();
                        (cur.acquire_point.take(), cur.release_point.take())
                    };
                    // Never let a small cursor/overlay subsurface (e.g. 64x64) hijack fullscreen scanout.
                    if !is_root_surf && (w < min_subsurface_w || h < min_subsurface_h) {
                        InflightDmabufLease {
                            buffer: buf,
                            release_point,
                        }
                        .release();
                        return;
                    }
                    let area = (w as u64) * (h as u64);
                    extracted = Some((
                        area,
                        LatestSurfaceFrame::Dmabuf(StoredDmabuf {
                            seq: 0,
                            dmabuf: dmabuf_cloned,
                            buffer: buf,
                            acquire_point,
                            acquire_sync_fd: None,
                            watch_token: None,
                            release_point,
                            color_space: color_state.color_space,
                            hdr_metadata: color_state.hdr_metadata,
                            committed_us,
                            ready_us: 0,
                        }),
                    ));
                } else {
                    let shm_res = with_buffer_contents(&buf, |ptr, len, spec| {
                        if !is_root_surf
                            && ((spec.width as u32) < min_subsurface_w
                                || (spec.height as u32) < min_subsurface_h)
                        {
                            return None;
                        }
                        let drm_fourcc = match spec.format {
                            wl_shm::Format::Argb8888 => Fourcc::Argb8888 as u32,
                            wl_shm::Format::Xrgb8888 => Fourcc::Xrgb8888 as u32,
                            wl_shm::Format::Abgr8888 => Fourcc::Abgr8888 as u32,
                            wl_shm::Format::Xbgr8888 => Fourcc::Xbgr8888 as u32,
                            _ => Fourcc::Xrgb8888 as u32,
                        };
                        let offset = spec.offset.max(0) as usize;
                        let stride = spec.stride.max(0) as usize;
                        let height = spec.height.max(0) as usize;
                        let need = offset.saturating_add(stride.saturating_mul(height));
                        if need <= len && height > 0 && spec.width > 0 {
                            let slice = unsafe {
                                std::slice::from_raw_parts(ptr.add(offset), stride * height)
                            };
                            Some(StoredShm {
                                surface: active_root.clone(),
                                pixels: slice.to_vec(),
                                width: spec.width as u32,
                                height: spec.height as u32,
                                stride: spec.stride as u32,
                                drm_fourcc,
                                color_space: color_state.color_space,
                                hdr_metadata: color_state.hdr_metadata,
                                committed_us,
                            })
                        } else {
                            None
                        }
                    });
                    buf.release();
                    if let Ok(Some(shm)) = shm_res {
                        let area = (shm.width as u64) * (shm.height as u64);
                        extracted = Some((area, LatestSurfaceFrame::Shm(shm)));
                    }
                }
            });

            if let Some((area, frame)) = extracted {
                let replace = best_frame
                    .as_ref()
                    .map(|(best_area, _)| area >= *best_area)
                    .unwrap_or(true);
                if replace {
                    if let Some((_, LatestSurfaceFrame::Dmabuf(old))) =
                        best_frame.replace((area, frame))
                    {
                        InflightDmabufLease {
                            buffer: old.buffer,
                            release_point: old.release_point,
                        }
                        .release();
                    }
                } else if let LatestSurfaceFrame::Dmabuf(unused) = frame {
                    InflightDmabufLease {
                        buffer: unused.buffer,
                        release_point: unused.release_point,
                    }
                    .release();
                }
            }
        };

        if *surface == root {
            // Parent commit also applies synchronized child subsurface state; scan the tree
            // and pick the largest primary plane (skipping 1x1 single_pixel_buffers / tiny cursors).
            let mut tree_surfaces = Vec::new();
            with_surface_tree_downward(
                &root,
                (),
                |_, _, _| TraversalAction::DoChildren(()),
                |surf, _, _| tree_surfaces.push(surf.clone()),
                |_, _, _| true,
            );
            for surf in &tree_surfaces {
                inspect_surface(surf, *surf == root);
            }
        } else {
            inspect_surface(surface, false);
        }

        if let Some((_, new_frame)) = best_frame {
            self.active_surface_committed = true;
            let is_content = match &new_frame {
                LatestSurfaceFrame::Dmabuf(d) => {
                    d.dmabuf.width() >= MIN_CONTENT_DIM && d.dmabuf.height() >= MIN_CONTENT_DIM
                }
                LatestSurfaceFrame::Shm(s) => {
                    s.width >= MIN_CONTENT_DIM && s.height >= MIN_CONTENT_DIM
                }
            };
            if is_content && !recorded_activity {
                self.record_content_commit(&root);
            }
            self.total_commits = self.total_commits.saturating_add(1);
            match &new_frame {
                LatestSurfaceFrame::Dmabuf(d) => {
                    self.active_frame_size = Some((d.dmabuf.width(), d.dmabuf.height()));
                    self.total_dmabuf_commits = self.total_dmabuf_commits.saturating_add(1);
                    self.last_buffer_type = Some("dmabuf".into());
                    self.last_drm_fourcc = Some(fourcc_to_string(d.dmabuf.format().code as u32));
                    self.last_color_space = Some(format!("{:?}", d.color_space));
                    // Active surface renders DMA-BUF; drop any stale SHM snapshot immediately.
                    self.last_shm = None;
                }
                LatestSurfaceFrame::Shm(s) => {
                    self.active_frame_size = Some((s.width, s.height));
                    self.total_shm_commits = self.total_shm_commits.saturating_add(1);
                    self.last_buffer_type = Some("shm".into());
                    self.last_drm_fourcc = Some(fourcc_to_string(s.drm_fourcc));
                    self.last_color_space = Some(format!("{:?}", s.color_space));
                }
            }
            match new_frame {
                LatestSurfaceFrame::Dmabuf(dmabuf) => {
                    self.latest_shm = None;
                    self.enqueue_committed_dmabuf(dmabuf);
                }
                LatestSurfaceFrame::Shm(shm) => {
                    if let Some(ready) = self.latest_ready_dmabuf.take() {
                        self.release_stored_dmabuf(ready);
                    }
                    while let Some(old) = self.pending_unready_dmabufs.pop_front() {
                        self.release_stored_dmabuf(old);
                    }
                    self.latest_shm = Some(shm);
                    let _ = self.frame_notify_tx.try_send(());
                }
            }
        }
    }
}

impl ShmHandler for CompositorStateInner {
    fn shm_state(&self) -> &ShmState {
        &self.shm_state
    }
}

impl OutputHandler for CompositorStateInner {}

impl DmabufHandler for CompositorStateInner {
    fn dmabuf_state(&mut self) -> &mut DmabufState {
        &mut self.dmabuf_state
    }

    fn dmabuf_imported(
        &mut self,
        _global: &DmabufGlobal,
        dmabuf: Dmabuf,
        notifier: ImportNotifier,
    ) {
        // Validate plane count & positive geometry; actual GPU import happens zero-copy in Vulkan Compute!
        if dmabuf.width() > 0 && dmabuf.height() > 0 && dmabuf.num_planes() >= 1 {
            let _ = notifier.successful::<Self>();
        } else {
            notifier.failed();
        }
    }
}

impl DrmSyncobjHandler for CompositorStateInner {
    fn drm_syncobj_state(&mut self) -> Option<&mut DrmSyncobjState> {
        self.drm_syncobj_state.as_mut()
    }
}

impl XdgShellHandler for CompositorStateInner {
    fn xdg_shell_state(&mut self) -> &mut XdgShellState {
        &mut self.xdg_shell_state
    }

    fn new_toplevel(&mut self, surface: ToplevelSurface) {
        info!(
            w = self.output_size.w,
            h = self.output_size.h,
            stack_depth = self.window_stack.len() + 1,
            "new Wayland xdg_toplevel promoted to fullscreen top"
        );
        self.promote_wayland(surface);
    }

    fn new_popup(&mut self, surface: PopupSurface, _positioner: PositionerState) {
        let _ = surface.send_configure();
    }

    fn grab(&mut self, _surface: PopupSurface, _seat: WlSeat, _serial: Serial) {}

    fn reposition_request(
        &mut self,
        surface: PopupSurface,
        _positioner: PositionerState,
        token: u32,
    ) {
        surface.send_repositioned(token);
    }

    fn maximize_request(&mut self, surface: ToplevelSurface) {
        self.promote_wayland(surface);
    }

    fn fullscreen_request(&mut self, surface: ToplevelSurface, _output: Option<WlOutput>) {
        self.promote_wayland(surface);
    }

    fn toplevel_destroyed(&mut self, surface: ToplevelSurface) {
        self.window_stack.retain(|w| !w.matches_wayland(&surface));
        info!(
            remaining_windows = self.window_stack.len(),
            "Wayland xdg_toplevel closed; restoring focus to underlying window"
        );
        self.ensure_focus();
    }
}

impl XdgDecorationHandler for CompositorStateInner {
    fn new_decoration(&mut self, toplevel: ToplevelSurface) {
        toplevel.with_pending_state(|st| {
            st.decoration_mode = Some(zxdg_toplevel_decoration_v1::Mode::ServerSide);
        });
        toplevel.send_configure();
    }

    fn request_mode(
        &mut self,
        toplevel: ToplevelSurface,
        _mode: zxdg_toplevel_decoration_v1::Mode,
    ) {
        toplevel.with_pending_state(|st| {
            st.decoration_mode = Some(zxdg_toplevel_decoration_v1::Mode::ServerSide);
        });
        toplevel.send_configure();
    }

    fn unset_mode(&mut self, toplevel: ToplevelSurface) {
        toplevel.with_pending_state(|st| {
            st.decoration_mode = Some(zxdg_toplevel_decoration_v1::Mode::ServerSide);
        });
        toplevel.send_configure();
    }
}

impl SeatHandler for CompositorStateInner {
    type KeyboardFocus = FocusTarget;
    type PointerFocus = FocusTarget;
    type TouchFocus = FocusTarget;

    fn seat_state(&mut self) -> &mut SeatState<Self> {
        &mut self.seat_state
    }

    fn cursor_image(&mut self, _seat: &Seat<Self>, image: CursorImageStatus) {
        match image {
            CursorImageStatus::Hidden => {
                debug!("client hid pointer cursor");
                self.cursor_client_visible = false;
                self.cursor_surface = None;
                self.cursor_surface_transparent = false;
            }
            CursorImageStatus::Named(_) => {
                self.cursor_client_visible = true;
                self.cursor_surface = None;
                self.cursor_surface_transparent = false;
            }
            CursorImageStatus::Surface(surf) => {
                self.cursor_client_visible = true;
                let mut transparent = false;
                with_states(&surf, |states| {
                    let mut attrs = states.cached_state.get::<SurfaceAttributes>();
                    match attrs.current().buffer.take() {
                        Some(BufferAssignment::Removed) => transparent = true,
                        Some(BufferAssignment::NewBuffer(buf)) => {
                            transparent = is_cursor_buffer_transparent(&buf);
                            buf.release();
                        }
                        None => {}
                    }
                });
                self.cursor_surface = Some(surf);
                self.cursor_surface_transparent = transparent;
            }
        }
        self.sync_cursor_shared();
    }
}

impl SelectionHandler for CompositorStateInner {
    type SelectionUserData = ();
}

impl ClientDndGrabHandler for CompositorStateInner {}

impl ServerDndGrabHandler for CompositorStateInner {}

impl DataDeviceHandler for CompositorStateInner {
    fn data_device_state(&self) -> &DataDeviceState {
        &self.data_device_state
    }
}

impl TabletSeatHandler for CompositorStateInner {}

impl KeyboardShortcutsInhibitHandler for CompositorStateInner {
    fn keyboard_shortcuts_inhibit_state(&mut self) -> &mut KeyboardShortcutsInhibitState {
        &mut self.keyboard_shortcuts_inhibit_state
    }

    fn new_inhibitor(&mut self, inhibitor: KeyboardShortcutsInhibitor) {
        // Standalone fullscreen games should receive all keyboard combos (Alt/Meta/Tab/Esc).
        inhibitor.activate();
    }
}

impl XWaylandKeyboardGrabHandler for CompositorStateInner {
    fn keyboard_focus_for_xsurface(&self, surface: &WlSurface) -> Option<Self::KeyboardFocus> {
        if let Some(ManagedWindow::X11(x)) = self
            .window_stack
            .iter()
            .rev()
            .find(|w| matches!(w, ManagedWindow::X11(x) if x.wl_surface().as_ref() == Some(surface)))
        {
            return Some(FocusTarget::X11(x.clone()));
        }
        Some(FocusTarget::Wayland(surface.clone()))
    }
}

impl PointerConstraintsHandler for CompositorStateInner {
    fn new_constraint(
        &mut self,
        surface: &WlSurface,
        pointer: &smithay::input::pointer::PointerHandle<Self>,
    ) {
        // Only activate immediately if pointer focus is already on this surface (or if it is
        // the active committed surface, enter it first so `wl_pointer.enter` precedes `locked`).
        let already_focused = pointer
            .current_focus()
            .and_then(|f| f.wl_surface_owned())
            .as_ref()
            == Some(surface);
        if !already_focused
            && self.active_surface_committed
            && self.active_surface.as_ref() == Some(surface)
        {
            let serial = SERIAL_COUNTER.next_serial();
            let time_ms = (now_us() / 1000) as u32;
            self.ensure_pointer_entered(serial, time_ms);
            pointer.frame(self);
        }
        if pointer
            .current_focus()
            .and_then(|f| f.wl_surface_owned())
            .as_ref()
            == Some(surface)
        {
            with_pointer_constraint(surface, pointer, |c| {
                if let Some(c) = c {
                    c.activate();
                }
            });
        }
        self.sync_cursor_shared();
    }

    fn cursor_position_hint(
        &mut self,
        _surface: &WlSurface,
        _pointer: &smithay::input::pointer::PointerHandle<Self>,
        location: Point<f64, Logical>,
    ) {
        self.pointer_pos = self.surface_to_output_point(location);
        if !self.is_active_pointer_locked() {
            self.osd_pointer = self.pointer_pos;
        }
        self.sync_cursor_shared();
    }
}

impl XWaylandShellHandler for CompositorStateInner {
    fn xwayland_shell_state(&mut self) -> &mut XWaylandShellState {
        &mut self.xwayland_shell_state
    }

    fn surface_associated(&mut self, _xwm: XwmId, _wl_surface: WlSurface, surface: X11Surface) {
        info!(x11_win = surface.window_id(), "XWayland surface associated; promoting to top");
        self.promote_x11(surface);
    }
}

impl XwmHandler for CompositorStateInner {
    fn xwm_state(&mut self, _xwm: XwmId) -> &mut X11Wm {
        self.xwm.as_mut().expect("X11Wm initialized")
    }

    fn new_window(&mut self, _xwm: XwmId, window: X11Surface) {
        info!(
            win_id = window.window_id(),
            title = %window.title(),
            class = %window.class(),
            override_redirect = window.is_override_redirect(),
            "XwmHandler::new_window"
        );
    }
    fn new_override_redirect_window(&mut self, _xwm: XwmId, window: X11Surface) {
        info!(
            win_id = window.window_id(),
            title = %window.title(),
            class = %window.class(),
            "XwmHandler::new_override_redirect_window"
        );
    }

    fn map_window_request(&mut self, _xwm: XwmId, window: X11Surface) {
        info!(
            win_id = window.window_id(),
            title = %window.title(),
            class = %window.class(),
            "XwmHandler::map_window_request"
        );
        let geo = Rectangle::new((0, 0).into(), self.output_size);
        let _ = window.configure(geo);
        let _ = window.set_mapped(true);
        self.promote_x11(window);
    }

    fn map_window_notify(&mut self, _xwm: XwmId, window: X11Surface) {
        if window.is_mapped() {
            self.promote_x11(window);
        }
    }

    fn mapped_override_redirect_window(&mut self, _xwm: XwmId, window: X11Surface) {
        self.promote_x11(window);
    }

    fn unmapped_window(&mut self, _xwm: XwmId, window: X11Surface) {
        self.window_stack.retain(|w| !w.matches_x11(&window));
        self.ensure_focus();
    }

    fn destroyed_window(&mut self, _xwm: XwmId, window: X11Surface) {
        self.window_stack.retain(|w| !w.matches_x11(&window));
        self.ensure_focus();
    }

    fn maximize_request(&mut self, _xwm: XwmId, window: X11Surface) {
        let geo = Rectangle::new((0, 0).into(), self.output_size);
        let _ = window.configure(geo);
        let _ = window.set_maximized(true);
        self.promote_x11(window);
    }

    fn fullscreen_request(&mut self, _xwm: XwmId, window: X11Surface) {
        let geo = Rectangle::new((0, 0).into(), self.output_size);
        let _ = window.configure(geo);
        let _ = window.set_fullscreen(true);
        self.promote_x11(window);
    }

    fn configure_request(
        &mut self,
        _xwm: XwmId,
        window: X11Surface,
        _x: Option<i32>,
        _y: Option<i32>,
        _w: Option<u32>,
        _h: Option<u32>,
        _reorder: Option<Reorder>,
    ) {
        if !window.is_override_redirect() {
            let geo = Rectangle::new((0, 0).into(), self.output_size);
            let _ = window.configure(geo);
        }
    }

    fn configure_notify(
        &mut self,
        _xwm: XwmId,
        _window: X11Surface,
        _geometry: Rectangle<i32, Logical>,
        _above: Option<smithay::reexports::x11rb::protocol::xproto::Window>,
    ) {
    }

    fn resize_request(
        &mut self,
        _xwm: XwmId,
        _window: X11Surface,
        _button: u32,
        _resize_edge: ResizeEdge,
    ) {
    }

    fn move_request(&mut self, _xwm: XwmId, _window: X11Surface, _button: u32) {}
}

impl ColorManagementHandler for CompositorStateInner {
    fn color_management_state(&mut self) -> &mut ColorManagementState {
        &mut self.color_management_state
    }
}

delegate_compositor!(CompositorStateInner);
delegate_shm!(CompositorStateInner);
delegate_output!(CompositorStateInner);
delegate_dmabuf!(CompositorStateInner);
delegate_drm_syncobj!(CompositorStateInner);
delegate_xdg_shell!(CompositorStateInner);
delegate_xdg_decoration!(CompositorStateInner);
delegate_viewporter!(CompositorStateInner);
delegate_single_pixel_buffer!(CompositorStateInner);
delegate_presentation!(CompositorStateInner);
crate::delegate_color_management!(CompositorStateInner);
delegate_seat!(CompositorStateInner);
delegate_data_device!(CompositorStateInner);
delegate_relative_pointer!(CompositorStateInner);
delegate_pointer_constraints!(CompositorStateInner);
delegate_cursor_shape!(CompositorStateInner);
delegate_keyboard_shortcuts_inhibit!(CompositorStateInner);
delegate_xwayland_keyboard_grab!(CompositorStateInner);
delegate_xwayland_shell!(CompositorStateInner);

/// Minimum buffer dimension for a commit to count as real window content.
const MIN_CONTENT_DIM: u32 = 64;

/// Returns `true` when a committed buffer is large enough to be real window content.
/// Filters out 1x1 / tiny placeholder buffers that toolkits and Wine helper windows use.
fn buffer_has_content(buf: &WlBuffer) -> bool {
    if let Ok(dmabuf) = get_dmabuf(buf) {
        return dmabuf.width() >= MIN_CONTENT_DIM && dmabuf.height() >= MIN_CONTENT_DIM;
    }
    with_buffer_contents(buf, |_, _, spec| {
        spec.width >= MIN_CONTENT_DIM as i32 && spec.height >= MIN_CONTENT_DIM as i32
    })
    .unwrap_or(false)
}

/// Returns `true` when an SHM cursor buffer has an alpha channel and every pixel is fully transparent
/// (the standard XWayland / Wine / SDL blank-cursor trick for hiding the pointer in fullscreen games).
fn is_cursor_buffer_transparent(buf: &WlBuffer) -> bool {
    let res = with_buffer_contents(buf, |ptr, len, spec| {
        if spec.width <= 0 || spec.height <= 0 {
            return true;
        }
        let has_alpha = matches!(
            spec.format,
            wl_shm::Format::Argb8888 | wl_shm::Format::Abgr8888
        );
        if !has_alpha {
            return false;
        }
        let offset = spec.offset.max(0) as usize;
        let stride = spec.stride.max(0) as usize;
        let width = spec.width as usize;
        let height = spec.height as usize;
        let need = offset.saturating_add(stride.saturating_mul(height));
        if need > len || stride < width.saturating_mul(4) {
            return false;
        }
        let bytes = unsafe { std::slice::from_raw_parts(ptr.add(offset), stride * height) };
        for row in 0..height {
            let row_slice = &bytes[row * stride..row * stride + width * 4];
            for px in row_slice.chunks_exact(4) {
                if px[3] != 0 {
                    return false;
                }
            }
        }
        true
    });
    res.unwrap_or(false)
}

fn build_dmabuf_formats(vk_device_index: i32) -> Vec<DrmFormat> {
    let fourccs = [
        Fourcc::Xrgb8888,
        Fourcc::Argb8888,
        Fourcc::Xbgr8888,
        Fourcc::Abgr8888,
        Fourcc::Abgr2101010,
        Fourcc::Xbgr2101010,
        Fourcc::Abgr16161616f,
        Fourcc::Xbgr16161616f,
    ];
    let mut formats = Vec::new();
    for code in fourccs {
        let vk_mods = query_vulkan_drm_modifiers(vk_device_index, code as u32);
        if vk_mods.is_empty() {
            formats.push(DrmFormat {
                code,
                modifier: Modifier::Linear,
            });
            formats.push(DrmFormat {
                code,
                modifier: Modifier::Invalid,
            });
        } else {
            for m in vk_mods {
                formats.push(DrmFormat {
                    code,
                    modifier: Modifier::from(m),
                });
            }
            formats.push(DrmFormat {
                code,
                modifier: Modifier::Invalid,
            });
        }
    }
    formats
}

/// Sets the XWayland RandR primary output and then advances the WM connection's
/// X11 request sequence.
///
/// Workaround for smithay 0.7.0: `X11Wm::set_randr_primary_output` pushes the
/// `RRSetOutputPrimary` request sequence into `X11Wm::sequences_to_ignore` so the
/// resulting RandR event is dropped. X11 events carry the sequence number of the
/// Wm connection's *last processed request*; if the WM sends nothing afterwards,
/// every following event (CreateNotify / MapRequest / ...) reuses the same sequence
/// and is ignored forever, leaving all X11 windows unmapped (black screen for
/// XWayland/Proton games).
///
/// Sending one harmless round-trip right after makes the connection sequence
/// advance past the ignored value, so subsequent events are processed normally.
fn set_randr_primary_output_advancing_seq(xwm: &mut X11Wm, output: &Output) {
    let _ = xwm.set_randr_primary_output(Some(output));
    let _ = xwm.get_randr_primary_output();
}

fn run_compositor_loop(
    cfg: CompositorConfig,
    cmd_rx: calloop_channel::Channel<CompositorCmd>,
    ready_tx: CbSender<Result<(String, bool)>>,
    x11_display_shared: Arc<Mutex<Option<String>>>,
    cursor_pos_shared: Arc<AtomicU64>,
    osd: Option<OsdHandle>,
    frame_notify_tx: crossbeam_channel::Sender<()>,
) -> Result<()> {
    let mut event_loop: EventLoop<'static, CompositorStateInner> =
        EventLoop::try_new().context("failed to create calloop EventLoop")?;
    let loop_handle = event_loop.handle();

    let display: Display<CompositorStateInner> =
        Display::new().context("failed to create Wayland Display")?;
    let dh = display.handle();

    // Create private Wayland listening socket (completely isolated from host desktop!)
    let listener = if let Some(ref name) = cfg.socket_name {
        ListeningSocketSource::with_name(name)
            .with_context(|| format!("failed to bind Wayland socket `{name}`"))?
    } else {
        ListeningSocketSource::new_auto().context("failed to bind auto Wayland socket")?
    };
    let socket_name = listener.socket_name().to_string_lossy().into_owned();

    let refresh_mhz = ((cfg.fps_num as u64 * 1000) / cfg.fps_den.max(1) as u64) as i32;
    let output = Output::new(
        "WAYDECK-1".into(),
        PhysicalProperties {
            size: (340, 220).into(),
            subpixel: Subpixel::Unknown,
            make: "Waydeck".into(),
            model: "Virtual Display".into(),
        },
    );
    let mode = OutputMode {
        size: (cfg.width as i32, cfg.height as i32).into(),
        refresh: refresh_mhz,
    };
    output.change_current_state(
        Some(mode),
        Some(Transform::Normal),
        Some(smithay::output::Scale::Integer(1)),
        Some((0, 0).into()),
    );
    output.set_preferred(mode);
    let _output_global = output.create_global::<CompositorStateInner>(&dh);

    let mut seat_state = SeatState::new();
    let mut seat = seat_state.new_wl_seat(&dh, "waydeck-seat0");
    seat.add_keyboard(XkbConfig::default(), 200, 25)
        .context("failed to add Wayland keyboard to seat")?;
    seat.add_pointer();

    let compositor_state = CompositorState::new::<CompositorStateInner>(&dh);
    let shm_state = ShmState::new::<CompositorStateInner>(
        &dh,
        vec![wl_shm::Format::Xbgr8888, wl_shm::Format::Abgr8888],
    );
    let xdg_shell_state = XdgShellState::new::<CompositorStateInner>(&dh);
    let xdg_decoration_state = XdgDecorationState::new::<CompositorStateInner>(&dh);
    let viewporter_state = ViewporterState::new::<CompositorStateInner>(&dh);
    let single_pixel_buffer_state = SinglePixelBufferState::new::<CompositorStateInner>(&dh);
    let presentation_state =
        PresentationState::new::<CompositorStateInner>(&dh, libc::CLOCK_MONOTONIC as u32);
    let color_management_state = ColorManagementState::new::<CompositorStateInner>(&dh);
    let output_manager_state = OutputManagerState::new_with_xdg_output::<CompositorStateInner>(&dh);
    let data_device_state = DataDeviceState::new::<CompositorStateInner>(&dh);
    let relative_pointer_state = RelativePointerManagerState::new::<CompositorStateInner>(&dh);
    let pointer_constraints_state = PointerConstraintsState::new::<CompositorStateInner>(&dh);
    let cursor_shape_state = CursorShapeManagerState::new::<CompositorStateInner>(&dh);
    let keyboard_shortcuts_inhibit_state =
        KeyboardShortcutsInhibitState::new::<CompositorStateInner>(&dh);
    let xwayland_keyboard_grab_state = XWaylandKeyboardGrabState::new::<CompositorStateInner>(&dh);
    let xwayland_shell_state = XWaylandShellState::new::<CompositorStateInner>(&dh);

    // Initialize linux-dmabuf-v1 + linux-drm-syncobj-v1 bound to the selected GPU render node.
    let mut dmabuf_state = DmabufState::new();
    let formats = build_dmabuf_formats(cfg.pipeline.vulkan_device_index);
    let (dmabuf_global, drm_syncobj_state) = match DrmNode::from_path(&cfg.pipeline.drm_node) {
        Ok(node) => {
            let global = match DmabufFeedbackBuilder::new(node.dev_id(), formats.clone()).build() {
                Ok(feedback) => {
                    info!(
                        drm_device = %cfg.pipeline.drm_node,
                        format_count = formats.len(),
                        "advertising zwp_linux_dmabuf_v1 v4 feedback on GPU render node"
                    );
                    dmabuf_state
                        .create_global_with_default_feedback::<CompositorStateInner>(&dh, &feedback)
                }
                Err(e) => {
                    warn!(error = %e, "DmabufFeedbackBuilder failed; falling back to v3 global");
                    dmabuf_state.create_global::<CompositorStateInner>(&dh, formats)
                }
            };

            let disable_syncobj = cfg.disable_syncobj
                || matches!(
                    std::env::var("WAYDECK_DISABLE_SYNCOBJ").as_deref(),
                    Ok("1" | "true" | "yes")
                );
            let syncobj = if disable_syncobj {
                warn!("WAYDECK_DISABLE_SYNCOBJ set; explicit sync disabled, using implicit sync only");
                None
            } else {
                match OpenOptions::new().read(true).write(true).open(&cfg.pipeline.drm_node) {
                    Ok(file) => {
                        let drm_fd = DrmDeviceFd::new(DeviceFd::from(OwnedFd::from(file)));
                        if supports_syncobj_eventfd(&drm_fd) {
                            info!("advertising wp_linux_drm_syncobj_v1 explicit sync");
                            Some(DrmSyncobjState::new::<CompositorStateInner>(&dh, drm_fd))
                        } else {
                            warn!("DRM render node does not support syncobj eventfd; explicit sync disabled");
                            None
                        }
                    }
                    Err(e) => {
                        warn!(error = %e, drm_device = %cfg.pipeline.drm_node, "failed opening DRM device for syncobj");
                        None
                    }
                }
            };
            (Some(global), syncobj)
        }
        Err(e) => {
            warn!(error = %e, drm_device = %cfg.pipeline.drm_node, "DrmNode::from_path failed; using v3 dmabuf fallback");
            let global = dmabuf_state.create_global::<CompositorStateInner>(&dh, formats);
            (Some(global), None)
        }
    };

    let has_syncobj = drm_syncobj_state.is_some();
    let client_counters = Arc::new(ClientCounters::default());

    let mut state = CompositorStateInner {
        display_handle: dh.clone(),
        compositor_state,
        shm_state,
        xdg_shell_state,
        _xdg_decoration_state: xdg_decoration_state,
        _viewporter_state: viewporter_state,
        _single_pixel_buffer_state: single_pixel_buffer_state,
        _presentation_state: presentation_state,
        color_management_state,
        _output_manager_state: output_manager_state,
        seat_state,
        data_device_state,
        dmabuf_state,
        _dmabuf_global: dmabuf_global,
        drm_syncobj_state,
        _relative_pointer_state: relative_pointer_state,
        _pointer_constraints_state: pointer_constraints_state,
        _cursor_shape_state: cursor_shape_state,
        keyboard_shortcuts_inhibit_state,
        _xwayland_keyboard_grab_state: xwayland_keyboard_grab_state,
        xwayland_shell_state,
        xwm: None,
        x11_display_shared,
        output,
        output_size: (cfg.width as i32, cfg.height as i32).into(),
        output_refresh_mhz: ((cfg.fps_num as u64 * 1000) / cfg.fps_den.max(1) as u64) as i32,
        presentation_seq: 0,
        last_pres_time: Duration::ZERO,
        frame_notify_tx,
        seat,
        pointer_pos: (cfg.width as f64 / 2.0, cfg.height as f64 / 2.0).into(),
        osd_pointer: (cfg.width as f64 / 2.0, cfg.height as f64 / 2.0).into(),
        osd,
        cursor_pos_shared,
        cursor_dirty: false,
        cursor_has_pointer_activity: false,
        cursor_client_visible: true,
        cursor_surface: None,
        cursor_surface_transparent: false,
        mouse_button_mask: 0,
        pressed_keys: HashSet::new(),
        window_stack: Vec::new(),
        active_focus: None,
        active_surface: None,
        surface_activity: HashMap::new(),
        active_surface_committed: false,
        active_frame_size: None,
        loop_handle: loop_handle.clone(),
        next_dmabuf_seq: 1,
        pending_unready_dmabufs: VecDeque::new(),
        latest_ready_dmabuf: None,
        latest_shm: None,
        last_shm: None,
        next_lease_token: 1,
        inflight_leases: HashMap::new(),
        wayland_display: socket_name.clone(),
        has_syncobj,
        client_counters: Arc::clone(&client_counters),
        total_commits: 0,
        total_dmabuf_commits: 0,
        total_shm_commits: 0,
        last_buffer_type: None,
        last_drm_fourcc: None,
        last_color_space: None,
        running: true,
    };

    // Register listening socket with calloop.
    let counters_for_accept = Arc::clone(&client_counters);
    loop_handle
        .insert_source(listener, move |client_stream, _, state| {
            if let Err(e) = state.display_handle.insert_client(
                client_stream,
                Arc::new(ClientState {
                    compositor_state: CompositorClientState::default(),
                    counters: Arc::clone(&counters_for_accept),
                }),
            ) {
                warn!(error = %e, "failed to accept Wayland client");
            }
        })
        .map_err(|e| anyhow!("failed inserting Wayland listening socket: {e}"))?;

    // Register Wayland display poll fd with calloop.
    let display = Arc::new(Mutex::new(display));
    let display_for_src = Arc::clone(&display);
    let display_fd = display
        .lock()
        .unwrap()
        .as_fd()
        .try_clone_to_owned()
        .context("failed cloning Wayland display fd")?;
    loop_handle
        .insert_source(
            Generic::new(display_fd, Interest::READ, CalloopMode::Level),
            move |_, _, state| {
                let mut disp = display_for_src.lock().unwrap();
                let _ = disp.dispatch_clients(state);
                let _ = disp.flush_clients();
                Ok(PostAction::Continue)
            },
        )
        .map_err(|e| anyhow!("failed inserting Wayland display source: {e}"))?;

    // Register command channel from SessionRunner / FramePacer.
    let display_for_cmd = Arc::clone(&display);
    loop_handle
        .insert_source(cmd_rx, move |event, _, state| match event {
            calloop_channel::Event::Msg(cmd) => match cmd {
                CompositorCmd::TickAndCapture {
                    presentation_time_ms,
                    reply,
                } => {
                    // Dispatch any pending client commits right before scanout capture!
                    {
                        let mut disp = display_for_cmd.lock().unwrap();
                        let _ = disp.dispatch_clients(state);
                    }
                    // Prune any disconnected/killed windows before capturing so stale apps never linger.
                    state.ensure_focus();
                    let captured = state.capture_latest_frame();
                    // For DMA-BUF frames, defer `send_frame_callbacks` until `ReleaseDmabuf` (~1ms later)
                    // so double-buffered clients (e.g. KWin 6) see `wl_buffer.release` before `frame.done`.
                    // Allow up to 1 unready GPU frame in flight so CPU(N+1) overlaps GPU(N); hold
                    // `frame.done` once >= 2 unready frames are queued.
                    if !matches!(captured, Some(CapturedFrame::Dmabuf { .. }))
                        && state.pending_unready_dmabufs.len() <= 1
                        && state.inflight_leases.is_empty()
                    {
                        state.send_frame_callbacks(presentation_time_ms);
                    }
                    {
                        let mut disp = display_for_cmd.lock().unwrap();
                        let _ = disp.flush_clients();
                    }
                    let _ = reply.send(captured);
                }
                CompositorCmd::InspectState { reply } => {
                    {
                        let mut disp = display_for_cmd.lock().unwrap();
                        let _ = disp.dispatch_clients(state);
                    }
                    let diag = state.snapshot_diagnostics();
                    {
                        let mut disp = display_for_cmd.lock().unwrap();
                        let _ = disp.flush_clients();
                    }
                    let _ = reply.send(diag);
                }
                CompositorCmd::ReleaseDmabuf {
                    token,
                    presentation_time_ms,
                } => {
                    if let Some(lease) = state.inflight_leases.remove(&token) {
                        lease.release();
                    }
                    if let Some(pres_ms) = presentation_time_ms
                        && state.pending_unready_dmabufs.len() <= 1
                    {
                        state.send_frame_callbacks(pres_ms);
                    }
                    let mut disp = display_for_cmd.lock().unwrap();
                    let _ = disp.flush_clients();
                }
                CompositorCmd::InjectInput(ev) => {
                    state.handle_input(ev);
                    let mut disp = display_for_cmd.lock().unwrap();
                    let _ = disp.flush_clients();
                }
                CompositorCmd::ResizeOutput {
                    width,
                    height,
                    fps_num,
                    fps_den,
                } => {
                    state.resize_output(width, height, fps_num, fps_den);
                    let mut disp = display_for_cmd.lock().unwrap();
                    let _ = disp.flush_clients();
                }
                CompositorCmd::SetHdrMode(enabled) => {
                    state.color_management_state.set_hdr_mode(enabled);
                    let mut disp = display_for_cmd.lock().unwrap();
                    let _ = disp.flush_clients();
                }
                CompositorCmd::ClearFrames => {
                    state.clear_frames_on_app_switch();
                    let mut disp = display_for_cmd.lock().unwrap();
                    let _ = disp.flush_clients();
                }
                CompositorCmd::WakeForResume => {
                    state.ensure_focus();
                    if state.last_shm.is_some() {
                        state.cursor_dirty = true;
                    }
                    state.send_frame_callbacks(0);
                    let mut disp = display_for_cmd.lock().unwrap();
                    let _ = disp.flush_clients();
                }
                CompositorCmd::Shutdown => {
                    state.running = false;
                }
            },
            calloop_channel::Event::Closed => {
                state.running = false;
            }
        })
        .map_err(|e| anyhow!("failed inserting compositor command channel: {e}"))?;

    // Optional XWayland spawn for Steam / Proton / X11 games.
    if cfg.enable_xwayland && std::path::Path::new("/usr/bin/Xwayland").exists() {
        let mut xwayland_env: Vec<(String, String)> = Vec::new();
        if let Some(dri_prime) = xwayland_dri_prime_for_drm(&cfg.pipeline.drm_node) {
            xwayland_env.push(("DRI_PRIME".to_owned(), dri_prime));
        }
        match XWayland::spawn(
            &dh,
            None,
            xwayland_env.into_iter(),
            true,
            Stdio::null(),
            Stdio::null(),
            |_| {},
        ) {
            Ok((xwayland, client)) => {
                let lh = loop_handle.clone();
                let _ = loop_handle.insert_source(xwayland, move |event, _, state| match event {
                    XWaylandEvent::Ready {
                        x11_socket,
                        display_number,
                    } => {
                        let disp_str = format!(":{display_number}");
                        match X11Wm::start_wm(lh.clone(), x11_socket, client.clone()) {
                            Ok(mut wm) => {
                                info!(display = %disp_str, "XWayland ready and X11Wm attached");
                                set_randr_primary_output_advancing_seq(&mut wm, &state.output);
                                state.xwm = Some(wm);
                                *state.x11_display_shared.lock().unwrap() = Some(disp_str);
                            }
                            Err(e) => warn!(error = %e, "failed starting X11Wm"),
                        }
                    }
                    XWaylandEvent::Error => {
                        warn!("XWayland reported error event");
                    }
                });
            }
            Err(e) => warn!(error = %e, "failed to spawn XWayland; continuing pure Wayland"),
        }
    }

    let _ = ready_tx.send(Ok((socket_name.clone(), has_syncobj)));

    while state.running {
        event_loop
            .dispatch(Some(Duration::from_millis(8)), &mut state)
            .context("calloop dispatch failed")?;
        let mut disp = display.lock().unwrap();
        let _ = disp.dispatch_clients(&mut state);
        let _ = disp.flush_clients();
    }

    // Release any remaining held leases on clean shutdown.
    for (_, lease) in state.inflight_leases.drain() {
        lease.release();
    }
    state.drop_pending_frames();

    drop(event_loop);
    if let Ok(runtime_dir) = std::env::var("XDG_RUNTIME_DIR") {
        let sock_path = std::path::Path::new(&runtime_dir).join(&socket_name);
        let lock_path = std::path::Path::new(&runtime_dir).join(format!("{socket_name}.lock"));
        let _ = std::fs::remove_file(sock_path);
        let _ = std::fs::remove_file(lock_path);
    }

    Ok(())
}

/// Maps a pointer coordinate in output/stream pixel space (`dst_w x dst_h`) into the active
/// game surface's logical coordinate space (`src_w x src_h`), inverting the aspect-fit
/// letterbox/pillarbox transform applied in `shaders/bgra_to_nv12.comp`.
fn map_output_to_surface(
    pos: Point<f64, Logical>,
    output: (u32, u32),
    surface: (u32, u32),
) -> Point<f64, Logical> {
    let (dst_w, dst_h) = output;
    let (src_w, src_h) = surface;
    if dst_w == 0 || dst_h == 0 || src_w == 0 || src_h == 0 || (dst_w == src_w && dst_h == src_h) {
        return pos;
    }
    let dst_wf = dst_w as f64;
    let dst_hf = dst_h as f64;
    let src_wf = src_w as f64;
    let src_hf = src_h as f64;
    let scale = (dst_wf / src_wf).min(dst_hf / src_hf);
    let fit_w = src_wf * scale;
    let fit_h = src_hf * scale;
    let off_x = 0.5 * (dst_wf - fit_w);
    let off_y = 0.5 * (dst_hf - fit_h);
    let sx = ((pos.x - off_x) / scale).clamp(0.0, (src_wf - 1.0).max(0.0));
    let sy = ((pos.y - off_y) / scale).clamp(0.0, (src_hf - 1.0).max(0.0));
    Point::from((sx, sy))
}

/// Inverse of `map_output_to_surface`: maps surface-local coordinates (e.g. `cursor_position_hint`)
/// back into output/stream pixel space for the GPU software cursor.
fn map_surface_to_output(
    pos: Point<f64, Logical>,
    output: (u32, u32),
    surface: (u32, u32),
) -> Point<f64, Logical> {
    let (dst_w, dst_h) = output;
    let (src_w, src_h) = surface;
    if dst_w == 0 || dst_h == 0 || src_w == 0 || src_h == 0 || (dst_w == src_w && dst_h == src_h) {
        return pos;
    }
    let dst_wf = dst_w as f64;
    let dst_hf = dst_h as f64;
    let src_wf = src_w as f64;
    let src_hf = src_h as f64;
    let scale = (dst_wf / src_wf).min(dst_hf / src_hf);
    let fit_w = src_wf * scale;
    let fit_h = src_hf * scale;
    let off_x = 0.5 * (dst_wf - fit_w);
    let off_y = 0.5 * (dst_hf - fit_h);
    let ox = (off_x + pos.x * scale).clamp(0.0, (dst_wf - 1.0).max(0.0));
    let oy = (off_y + pos.y * scale).clamp(0.0, (dst_hf - 1.0).max(0.0));
    Point::from((ox, oy))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_shot_unfocused_window_above_live_game_does_not_steal() {
        let now = 10_000_000;
        // Live game (pos 0) committed 16ms ago; an unfocused window above it (e.g. a helper
        // that was not given focus) committing a single frame must not take over scanout.
        assert!(!should_switch_active(
            Some(0),
            now - 16_000,
            1,
            1,
            false,
            now
        ));
    }

    #[test]
    fn focused_new_window_takes_over_on_first_content_frame() {
        let now = 10_000_000;
        // A newly mapped real game/launcher/dialog receives provisional focus; once it paints
        // its first content frame it becomes the Direct Scanout target even over a live game.
        assert!(should_switch_active(
            Some(0),
            now - 16_000,
            1,
            1,
            true,
            now
        ));
    }

    #[test]
    fn sustained_new_window_above_live_game_takes_over() {
        let now = 10_000_000;
        // A new game/launcher window (higher in stack) rendering >= 3 frames in its burst wins.
        assert!(should_switch_active(
            Some(0),
            now - 16_000,
            1,
            SUSTAINED_COMMITS,
            false,
            now
        ));
    }

    #[test]
    fn background_window_below_live_game_never_steals() {
        let now = 10_000_000;
        assert!(!should_switch_active(
            Some(1),
            now - 16_000,
            0,
            SUSTAINED_COMMITS + 5,
            false,
            now
        ));
    }

    #[test]
    fn idle_active_hands_off_to_painting_window() {
        let now = 10_000_000;
        // Static dialog over a static game: active idle for > ACTIVE_IDLE_US, single frame wins.
        assert!(should_switch_active(
            Some(0),
            now - ACTIVE_IDLE_US - 1,
            1,
            1,
            false,
            now
        ));
        // Recovery: a one-shot/transient window became active and went idle; a real window
        // below it that keeps painting (the running game) must take the stream back.
        assert!(should_switch_active(
            Some(1),
            now - ACTIVE_IDLE_US - 1,
            0,
            1,
            false,
            now
        ));
        // Fresh startup with no active surface.
        assert!(should_switch_active(None, 0, 0, 1, false, now));
    }

    #[test]
    fn transient_x11_helper_classification() {
        // Samples taken from the 2026-12-18 Cyberpunk 2077 launch journal.
        assert!(is_transient_x11_helper_parts("", ""));
        assert!(is_transient_x11_helper_parts("", "steam_proton"));
        assert!(is_transient_x11_helper_parts("Default IME", "steam_proton"));
        assert!(is_transient_x11_helper_parts("rundll32", "steam_proton"));
        assert!(is_transient_x11_helper_parts("", "steam_app_1091500"));
        assert!(is_transient_x11_helper_parts("Chromium clipboard", ""));
        // Real game/launcher windows must stay eligible for focus and scanout.
        assert!(!is_transient_x11_helper_parts(
            "Cyberpunk 2077 (C) 2020 by CD Projekt RED",
            "steam_app_1091500"
        ));
        assert!(!is_transient_x11_helper_parts(
            "REDlauncher",
            "steam_app_1091500"
        ));
        assert!(!is_transient_x11_helper_parts(
            "steamwebhelper",
            "Steamwebhelper"
        ));
    }

    #[test]
    fn aspect_fit_pointer_mapping_matches_shader_letterbox() {
        // 1920x1080 (16:9) game rendered inside 2560x1664 (16:10) stream:
        // scale = 2560 / 1920 = 4/3, fit_h = 1440, off_y = (1664 - 1440) / 2 = 112.
        let out = (2560, 1664);
        let surf = (1920, 1080);

        let center = map_output_to_surface(Point::from((1280.0, 832.0)), out, surf);
        assert!((center.x - 960.0).abs() < 0.01);
        assert!((center.y - 540.0).abs() < 0.01);

        let top_left = map_output_to_surface(Point::from((0.0, 112.0)), out, surf);
        assert!((top_left.x - 0.0).abs() < 0.01);
        assert!((top_left.y - 0.0).abs() < 0.01);

        // Round-trip from surface hint back to output space
        let back = map_surface_to_output(Point::from((960.0, 540.0)), out, surf);
        assert!((back.x - 1280.0).abs() < 0.01);
        assert!((back.y - 832.0).abs() < 0.01);
    }

    #[test]
    fn aspect_fit_pointer_mapping_is_identity_when_sizes_match() {
        let p = Point::from((420.5, 910.25));
        assert_eq!(map_output_to_surface(p, (2560, 1664), (2560, 1664)), p);
        assert_eq!(map_surface_to_output(p, (2560, 1664), (2560, 1664)), p);
    }

    #[test]
    fn sync_fd_poll_distinguishes_pending_and_signaled_fds() {
        let mut fds = [0 as libc::c_int; 2];
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        let (rfd, wfd) = (fds[0], fds[1]);
        assert!(!sync_fd_is_signaled(rfd));
        let byte: u8 = 1;
        assert_eq!(
            unsafe { libc::write(wfd, (&byte as *const u8).cast(), 1) },
            1
        );
        assert!(sync_fd_is_signaled(rfd));
        unsafe {
            libc::close(rfd);
            libc::close(wfd);
        }
    }

    #[test]
    fn async_ready_slot_drops_stale_ready_frames_and_keeps_newest() {
        let mut unready: VecDeque<(u32, bool)> = VecDeque::new();
        let mut latest_ready: Option<(u32, bool)> = None;
        let mut dropped = Vec::new();
        // F1 and F2 finish GPU rendering while F3 is still in flight.
        push_unready_dmabuf(&mut unready, (1, true), 3, |f| dropped.push(f.0));
        push_unready_dmabuf(&mut unready, (2, true), 3, |f| dropped.push(f.0));
        push_unready_dmabuf(&mut unready, (3, false), 3, |f| dropped.push(f.0));
        assert!(dropped.is_empty());

        let promoted = drain_ready_from_unready(
            &mut unready,
            &mut latest_ready,
            |f| f.1,
            |_| {},
            |f| dropped.push(f.0),
        );
        assert!(promoted);
        assert_eq!(dropped, vec![1]);
        assert_eq!(latest_ready, Some((2, true)));
        assert_eq!(unready.len(), 1);
        assert_eq!(unready[0], (3, false));
    }

    #[test]
    fn async_ready_slot_never_returns_unready_frames() {
        let mut unready: VecDeque<(u32, bool)> = VecDeque::new();
        let mut latest_ready: Option<(u32, bool)> = None;
        let mut dropped = Vec::new();
        push_unready_dmabuf(&mut unready, (1, false), 3, |f| dropped.push(f.0));
        push_unready_dmabuf(&mut unready, (2, false), 3, |f| dropped.push(f.0));
        let promoted = drain_ready_from_unready(
            &mut unready,
            &mut latest_ready,
            |f| f.1,
            |_| {},
            |f| dropped.push(f.0),
        );
        assert!(!promoted);
        assert_eq!(latest_ready, None);
        assert_eq!(unready.len(), 2);
        assert!(dropped.is_empty());
    }

    #[test]
    fn async_unready_pool_bounds_depth_and_evicts_oldest_on_overflow() {
        let mut unready: VecDeque<(u32, bool)> = VecDeque::new();
        let mut dropped = Vec::new();
        push_unready_dmabuf(&mut unready, (1, false), 3, |f| dropped.push(f.0));
        push_unready_dmabuf(&mut unready, (2, false), 3, |f| dropped.push(f.0));
        push_unready_dmabuf(&mut unready, (3, false), 3, |f| dropped.push(f.0));
        assert!(dropped.is_empty());
        push_unready_dmabuf(&mut unready, (4, false), 3, |f| dropped.push(f.0));
        assert_eq!(dropped, vec![1]);
        assert_eq!(unready.len(), 3);
        assert_eq!(unready[0].0, 2);
        assert_eq!(unready[2].0, 4);
    }

    #[test]
    fn latest_ready_slot_overwrites_unconsumed_ready_frame() {
        let mut latest_ready: Option<u32> = None;
        let mut dropped = Vec::new();
        store_latest_ready(&mut latest_ready, 10, |f| dropped.push(f));
        store_latest_ready(&mut latest_ready, 11, |f| dropped.push(f));
        assert_eq!(dropped, vec![10]);
        assert_eq!(latest_ready, Some(11));
    }
}
