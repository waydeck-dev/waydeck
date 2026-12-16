use std::collections::HashMap;
use std::fs::OpenOptions;
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use anyhow::{anyhow, Context, Result};
use crossbeam_channel::Sender as CbSender;
use waydeck_proto::InputEvent;
use waydeck_sync::now_us;
use smithay::backend::allocator::dmabuf::Dmabuf;
use smithay::backend::allocator::{Buffer as AllocBuffer, Format as DrmFormat, Fourcc, Modifier};
use smithay::backend::drm::{DrmDeviceFd, DrmNode};
use smithay::backend::input::{Axis, AxisSource, ButtonState, KeyState};
use smithay::input::keyboard::{FilterResult, Keycode, XkbConfig};
use smithay::input::pointer::{
    AxisFrame, ButtonEvent, CursorImageStatus, MotionEvent, RelativeMotionEvent,
};
use smithay::input::{Seat, SeatHandler, SeatState};
use smithay::output::{Mode as OutputMode, Output, PhysicalProperties, Subpixel};
use smithay::reexports::calloop::channel as calloop_channel;
use smithay::reexports::calloop::generic::Generic;
use smithay::reexports::calloop::{EventLoop, Interest, Mode as CalloopMode, PostAction};
use smithay::reexports::wayland_protocols::wp::presentation_time::server::wp_presentation_feedback;
use smithay::reexports::wayland_protocols::xdg::decoration::zv1::server::zxdg_toplevel_decoration_v1;
use smithay::reexports::wayland_protocols::xdg::shell::server::xdg_toplevel;
use smithay::reexports::wayland_server::backend::{ClientData, ClientId, DisconnectReason};
use smithay::reexports::wayland_server::protocol::wl_buffer::WlBuffer;
use smithay::reexports::wayland_server::protocol::wl_output::WlOutput;
use smithay::reexports::wayland_server::protocol::wl_seat::WlSeat;
use smithay::reexports::wayland_server::protocol::wl_shm;
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::reexports::wayland_server::{Client, Display, DisplayHandle};
use smithay::utils::{DeviceFd, Logical, Point, Rectangle, Serial, Size, Transform, SERIAL_COUNTER};
use smithay::wayland::buffer::BufferHandler;
use smithay::wayland::compositor::{
    get_parent, with_states, with_surface_tree_downward, BufferAssignment, CompositorClientState,
    CompositorHandler, CompositorState, SurfaceAttributes, TraversalAction,
};
use smithay::wayland::dmabuf::{
    get_dmabuf, DmabufFeedbackBuilder, DmabufGlobal, DmabufHandler, DmabufState, ImportNotifier,
};
use smithay::wayland::drm_syncobj::{
    supports_syncobj_eventfd, DrmSyncPoint, DrmSyncobjCachedState, DrmSyncobjHandler,
    DrmSyncobjState,
};
use smithay::wayland::output::{OutputHandler, OutputManagerState};
use smithay::wayland::pointer_constraints::{
    with_pointer_constraint, PointerConstraintsHandler, PointerConstraintsState,
};
use smithay::wayland::relative_pointer::RelativePointerManagerState;
use smithay::wayland::selection::data_device::{
    ClientDndGrabHandler, DataDeviceHandler, DataDeviceState, ServerDndGrabHandler,
};
use smithay::wayland::selection::SelectionHandler;
use smithay::wayland::shell::xdg::decoration::{XdgDecorationHandler, XdgDecorationState};
use smithay::wayland::shell::xdg::{
    PopupSurface, PositionerState, ToplevelSurface, XdgShellHandler, XdgShellState,
};
use smithay::wayland::shm::{with_buffer_contents, ShmHandler, ShmState};
use smithay::wayland::socket::ListeningSocketSource;
use smithay::wayland::presentation::{
    PresentationFeedbackCachedState, PresentationState, Refresh,
};
use smithay::wayland::single_pixel_buffer::SinglePixelBufferState;
use smithay::wayland::viewporter::ViewporterState;
use smithay::wayland::xwayland_shell::{XWaylandShellHandler, XWaylandShellState};
use smithay::xwayland::xwm::{Reorder, ResizeEdge, XwmId};
use smithay::xwayland::{X11Surface, X11Wm, XWayland, XWaylandClientData, XWaylandEvent, XwmHandler};
use smithay::{
    delegate_compositor, delegate_data_device, delegate_dmabuf, delegate_drm_syncobj,
    delegate_output, delegate_pointer_constraints, delegate_relative_pointer, delegate_seat,
    delegate_presentation, delegate_shm, delegate_single_pixel_buffer, delegate_viewporter,
    delegate_xdg_decoration, delegate_xdg_shell,
    delegate_xwayland_shell,
};
use tracing::{debug, info, warn};

use crate::encode::{query_vulkan_drm_modifiers, DmabufDescriptor};

#[derive(Debug, Clone)]
pub struct CompositorConfig {
    pub socket_name: Option<String>,
    pub drm_device: String,
    pub vulkan_device_index: Option<i32>,
    pub width: u32,
    pub height: u32,
    pub fps_num: u32,
    pub fps_den: u32,
    pub enable_xwayland: bool,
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
        committed_us: u64,
        release_token: u64,
    },
    Shm {
        pixels: Vec<u8>,
        width: u32,
        height: u32,
        stride: u32,
        drm_fourcc: u32,
        committed_us: u64,
    },
}

impl CapturedFrame {
    pub fn committed_us(&self) -> u64 {
        match self {
            Self::Dmabuf { committed_us, .. } | Self::Shm { committed_us, .. } => *committed_us,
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
                })
            }
            Self::Shm { .. } => None,
        }
    }
}

enum CompositorCmd {
    TickAndCapture {
        presentation_time_ms: u32,
        reply: CbSender<Option<CapturedFrame>>,
    },
    ReleaseDmabuf {
        token: u64,
    },
    InjectInput(InputEvent),
    ResizeOutput {
        width: u32,
        height: u32,
        fps_num: u32,
        fps_den: u32,
    },
    Shutdown,
}

const CURSOR_HIDDEN_SENTINEL: u64 = u64::MAX;

/// Handle to the isolated headless Smithay Wayland (+ optional XWayland) compositor thread.
pub struct HeadlessCompositorHandle {
    wayland_display: String,
    x11_display: Arc<Mutex<Option<String>>>,
    cursor_pos_packed: Arc<AtomicU64>,
    has_syncobj: bool,
    cmd_tx: calloop_channel::Sender<CompositorCmd>,
    thread: Option<JoinHandle<()>>,
}

impl HeadlessCompositorHandle {
    pub fn start(cfg: CompositorConfig) -> Result<Self> {
        let (ready_tx, ready_rx) = crossbeam_channel::bounded::<Result<(String, bool)>>(1);
        let (cmd_tx, cmd_rx) = calloop_channel::channel::<CompositorCmd>();
        let x11_display = Arc::new(Mutex::new(None));
        let x11_display_bg = Arc::clone(&x11_display);
        // Start hidden until pointer activity arrives (avoids a stray arrow in gamepad-only games).
        let cursor_pos_packed = Arc::new(AtomicU64::new(CURSOR_HIDDEN_SENTINEL));
        let cursor_pos_bg = Arc::clone(&cursor_pos_packed);

        let thread = thread::Builder::new()
            .name("waydeck-wayland".into())
            .spawn(move || {
                if let Err(e) = run_compositor_loop(
                    cfg,
                    cmd_rx,
                    ready_tx.clone(),
                    x11_display_bg,
                    cursor_pos_bg,
                ) {
                    let _ = ready_tx.try_send(Err(e));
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
            cmd_tx,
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

    /// Releases a Direct Scanout `wl_buffer` and signals its explicit sync `release_point`
    /// once GPU compute/encode has finished reading it.
    pub fn release_dmabuf(&self, token: u64) {
        let _ = self.cmd_tx.send(CompositorCmd::ReleaseDmabuf { token });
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
struct ClientState {
    compositor_state: CompositorClientState,
}

impl ClientData for ClientState {
    fn initialized(&self, _client_id: ClientId) {}
    fn disconnected(&self, _client_id: ClientId, _reason: DisconnectReason) {}
}

struct StoredDmabuf {
    dmabuf: Dmabuf,
    buffer: WlBuffer,
    acquire_point: Option<DrmSyncPoint>,
    release_point: Option<DrmSyncPoint>,
    committed_us: u64,
}

struct StoredShm {
    pixels: Vec<u8>,
    width: u32,
    height: u32,
    stride: u32,
    drm_fourcc: u32,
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

    fn matches_wayland(&self, target: &ToplevelSurface) -> bool {
        matches!(self, Self::Wayland(t) if t == target)
    }

    fn matches_x11(&self, target: &X11Surface) -> bool {
        matches!(self, Self::X11(x) if x == target)
    }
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
    _output_manager_state: OutputManagerState,
    seat_state: SeatState<Self>,
    data_device_state: DataDeviceState,
    dmabuf_state: DmabufState,
    _dmabuf_global: Option<DmabufGlobal>,
    drm_syncobj_state: Option<DrmSyncobjState>,
    _relative_pointer_state: RelativePointerManagerState,
    _pointer_constraints_state: PointerConstraintsState,
    xwayland_shell_state: XWaylandShellState,
    xwm: Option<X11Wm>,
    x11_display_shared: Arc<Mutex<Option<String>>>,

    output: Output,
    output_size: Size<i32, Logical>,
    output_refresh_mhz: i32,
    presentation_seq: u64,
    seat: Seat<Self>,
    pointer_pos: Point<f64, Logical>,
    cursor_pos_shared: Arc<AtomicU64>,
    cursor_dirty: bool,
    cursor_has_pointer_activity: bool,
    cursor_client_visible: bool,
    cursor_surface: Option<WlSurface>,
    cursor_surface_transparent: bool,
    mouse_button_mask: u8,

    /// Unified MRU stack of Wayland & XWayland windows (top = active fullscreen game or launcher).
    /// Enables seamless `Lutris (Wayland) -> Wine/Proton game (XWayland) -> exit -> back to Lutris`!
    window_stack: Vec<ManagedWindow>,
    /// Active focused surface (Direct Scanout + keyboard/pointer target).
    active_surface: Option<WlSurface>,

    /// Most recently committed frame from the active surface.
    latest_frame: Option<LatestSurfaceFrame>,
    /// Cached last SHM frame so cursor motion over a static Wayland window (e.g. Lutris)
    /// re-emits immediately with the updated GPU-composited cursor!
    last_shm: Option<StoredShm>,
    next_lease_token: u64,
    inflight_leases: HashMap<u64, InflightDmabufLease>,
    running: bool,
}

impl CompositorStateInner {
    fn promote_wayland(&mut self, surface: ToplevelSurface) {
        self.window_stack.retain(|w| !w.matches_wayland(&surface));
        self.configure_toplevel_fullscreen(&surface);
        self.window_stack.push(ManagedWindow::Wayland(surface));
        self.ensure_focus();
    }

    fn promote_x11(&mut self, window: X11Surface) {
        // Ignore tiny 1x1 Wine/Steam dummy helper windows so they never steal fullscreen scanout.
        let geo = window.geometry();
        if window.is_override_redirect() && (geo.size.w < 64 || geo.size.h < 64) {
            return;
        }
        self.window_stack.retain(|w| !w.matches_x11(&window));
        self.window_stack.push(ManagedWindow::X11(window));
        self.ensure_focus();
    }

    fn ensure_focus(&mut self) {
        self.window_stack.retain(|w| w.alive());

        // Pick the topmost mapped window that already has a backing WlSurface.
        let target = self
            .window_stack
            .iter()
            .rev()
            .find_map(|w| w.wl_surface());

        let changed = self.active_surface.as_ref() != target.as_ref();
        if changed {
            // Drop any stale unconsumed frame from the previous window so the new window takes over cleanly.
            if let Some(LatestSurfaceFrame::Dmabuf(old)) = self.latest_frame.take() {
                InflightDmabufLease {
                    buffer: old.buffer,
                    release_point: old.release_point,
                }
                .release();
            }

            self.active_surface = target.clone();
            self.cursor_client_visible = true;
            self.cursor_surface = None;
            self.cursor_surface_transparent = false;
            self.sync_cursor_shared();
            // Prompt the newly active top window (e.g. Lutris after a game exits) to repaint immediately!
            if let Some(top) = self.window_stack.last() {
                match top {
                    ManagedWindow::Wayland(t) => self.configure_toplevel_fullscreen(t),
                    ManagedWindow::X11(x) => {
                        let geo = Rectangle::new((0, 0).into(), self.output_size);
                        let _ = x.configure(geo);
                    }
                }
            }

            let serial = SERIAL_COUNTER.next_serial();
            if let Some(kb) = self.seat.get_keyboard() {
                kb.set_focus(self, target.clone(), serial);
            }
            // Do NOT send `wl_pointer.enter` synchronously inside `new_toplevel` before the
            // client has mapped/committed its output (nested `kwin_wayland` has not registered
            // its `WaylandOutput` yet, so premature `enter` leaves `m_enteredOutput == nullptr`
            // and crashes KWin in `BackendOutput::modeSize()` on the first `wl_pointer.motion`).
            // Instead, clear old pointer focus here so the first pointer event (after mapping)
            // delivers a clean `wl_pointer.enter` + `wl_pointer.motion`.
            if let Some(ptr) = self.seat.get_pointer() {
                let loc = self.pointer_pos;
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

    fn sync_cursor_shared(&mut self) {
        let visible = self.cursor_has_pointer_activity
            && self.cursor_client_visible
            && !self.cursor_surface_transparent
            && !self.is_active_pointer_locked();
        let next = if visible {
            let x = self.pointer_pos.x.round().max(0.0) as u32 as u64;
            let y = self.pointer_pos.y.round().max(0.0) as u32 as u64;
            (x << 32) | y
        } else {
            CURSOR_HIDDEN_SENTINEL
        };
        let prev = self.cursor_pos_shared.swap(next, Ordering::Relaxed);
        if prev != next {
            self.cursor_dirty = true;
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
        // `PresentationState` advertises `CLOCK_MONOTONIC`; we MUST pass the real
        // `CLOCK_MONOTONIC` timestamp (NOT process-relative `now_us()`), otherwise
        // nested KWin's `RenderLoop` sees a timestamp hours in the past and falls back
        // to an 8 FPS (125 ms) safety timer.
        let pres_time = {
            let mut ts = libc::timespec {
                tv_sec: 0,
                tv_nsec: 0,
            };
            unsafe {
                libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts);
            }
            Duration::new(ts.tv_sec.max(0) as u64, ts.tv_nsec.max(0) as u32)
        };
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
        let frame = match self.latest_frame.take() {
            Some(f) => f,
            None => {
                if self.cursor_dirty
                    && let Some(ref shm) = self.last_shm
                {
                    self.cursor_dirty = false;
                    return Some(CapturedFrame::Shm {
                        pixels: shm.pixels.clone(),
                        width: shm.width,
                        height: shm.height,
                        stride: shm.stride,
                        drm_fourcc: shm.drm_fourcc,
                        committed_us: now_us(),
                    });
                }
                return None;
            }
        };
        self.cursor_dirty = false;
        match frame {
            LatestSurfaceFrame::Dmabuf(stored) => {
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

                let sync_fd = stored
                    .acquire_point
                    .as_ref()
                    .and_then(|ap| ap.export_sync_file().ok());

                let token = self.next_lease_token;
                self.next_lease_token = self.next_lease_token.wrapping_add(1).max(1);
                self.inflight_leases.insert(
                    token,
                    InflightDmabufLease {
                        buffer: stored.buffer,
                        release_point: stored.release_point,
                    },
                );

                Some(CapturedFrame::Dmabuf {
                    width,
                    height,
                    drm_fourcc,
                    drm_modifier,
                    fds,
                    offsets,
                    strides,
                    sync_fd,
                    committed_us: stored.committed_us,
                    release_token: token,
                })
            }
            LatestSurfaceFrame::Shm(shm) => {
                self.last_shm = Some(StoredShm {
                    pixels: shm.pixels.clone(),
                    width: shm.width,
                    height: shm.height,
                    stride: shm.stride,
                    drm_fourcc: shm.drm_fourcc,
                    committed_us: shm.committed_us,
                });
                Some(CapturedFrame::Shm {
                    pixels: shm.pixels,
                    width: shm.width,
                    height: shm.height,
                    stride: shm.stride,
                    drm_fourcc: shm.drm_fourcc,
                    committed_us: shm.committed_us,
                })
            }
        }
    }

    fn handle_input(&mut self, ev: InputEvent) {
        self.ensure_focus();
        let time_ms = (now_us() / 1000) as u32;
        let serial = SERIAL_COUNTER.next_serial();
        let focus_surf = self.active_surface.clone();

        match ev {
            InputEvent::Key {
                evdev_code,
                pressed,
                ..
            } => {
                if let Some(kb) = self.seat.get_keyboard() {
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
            InputEvent::MouseMoveRelative { dx, dy } => {
                if let Some(ptr) = self.seat.get_pointer() {
                    let locked = focus_surf.as_ref().is_some_and(|surf| {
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
                    });

                    self.cursor_has_pointer_activity = true;
                    let delta = Point::<f64, Logical>::from((dx as f64, dy as f64));
                    if !locked {
                        self.pointer_pos.x = (self.pointer_pos.x + delta.x)
                            .clamp(0.0, (self.output_size.w - 1).max(0) as f64);
                        self.pointer_pos.y = (self.pointer_pos.y + delta.y)
                            .clamp(0.0, (self.output_size.h - 1).max(0) as f64);
                    }
                    self.sync_cursor_shared();
                    let focus = focus_surf.map(|s| (s, Point::<f64, Logical>::from((0.0, 0.0))));
                    ptr.motion(
                        self,
                        focus.clone(),
                        &MotionEvent {
                            location: self.pointer_pos,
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
                if let Some(ptr) = self.seat.get_pointer() {
                    self.cursor_has_pointer_activity = true;
                    let prev = self.pointer_pos;
                    let x = (x_norm as f64 / 65535.0) * self.output_size.w as f64;
                    let y = (y_norm as f64 / 65535.0) * self.output_size.h as f64;
                    self.pointer_pos = Point::from((x, y));
                    self.sync_cursor_shared();
                    let delta = Point::<f64, Logical>::from((x - prev.x, y - prev.y));
                    let focus = focus_surf.map(|s| (s, Point::<f64, Logical>::from((0.0, 0.0))));
                    ptr.motion(
                        self,
                        focus.clone(),
                        &MotionEvent {
                            location: self.pointer_pos,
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
                if let Some(ptr) = self.seat.get_pointer() {
                    let diff = button_mask ^ self.mouse_button_mask;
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
                if let Some(ptr) = self.seat.get_pointer() {
                    let mut frame = AxisFrame::new(time_ms).source(AxisSource::Wheel);
                    if delta_y != 0 {
                        frame = frame
                            .v120(Axis::Vertical, delta_y as i32)
                            .value(Axis::Vertical, (delta_y as f64 / 120.0) * 15.0);
                    }
                    if delta_x != 0 {
                        frame = frame
                            .v120(Axis::Horizontal, delta_x as i32)
                            .value(Axis::Horizontal, (delta_x as f64 / 120.0) * 15.0);
                    }
                    ptr.axis(self, frame);
                    ptr.frame(self);
                }
            }
            InputEvent::ResetAll => {
                if self.mouse_button_mask != 0 {
                    self.handle_input(InputEvent::MouseButton {
                        button_mask: 0,
                        changed_button: 0,
                        pressed: false,
                    });
                }
            }
            InputEvent::Gamepad(_) => {}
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

        let geo = Rectangle::new((0, 0).into(), self.output_size);
        for w in &self.window_stack {
            match w {
                ManagedWindow::Wayland(t) if t.alive() => self.configure_toplevel_fullscreen(t),
                ManagedWindow::X11(x) if x.alive() => {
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

        // Register active surface if this commit belongs to a mapped toplevel / X11 surface.
        if self.active_surface.is_none() {
            self.active_surface = Some(root.clone());
        }

        // Only capture buffers from the active surface tree (or any surface if active hasn't committed yet).
        let is_target = self
            .active_surface
            .as_ref()
            .map(|a| *a == root)
            .unwrap_or(true);
        if !is_target {
            // Release unused background surface buffers immediately so clients don't stall.
            with_states(surface, |states| {
                let mut attrs = states.cached_state.get::<SurfaceAttributes>();
                if let Some(BufferAssignment::NewBuffer(buf)) = attrs.current().buffer.take() {
                    buf.release();
                }
            });
            return;
        }

        let committed_us = now_us();
        let min_subsurface_w = (self.output_size.w.max(256) as u32) / 2;
        let min_subsurface_h = (self.output_size.h.max(256) as u32) / 2;
        let mut best_frame: Option<(u64, LatestSurfaceFrame)> = None;

        let mut inspect_surface = |surf: &WlSurface, is_root_surf: bool| {
            let mut extracted: Option<(u64, LatestSurfaceFrame)> = None;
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
                            dmabuf: dmabuf_cloned,
                            buffer: buf,
                            acquire_point,
                            release_point,
                            committed_us,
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
                                pixels: slice.to_vec(),
                                width: spec.width as u32,
                                height: spec.height as u32,
                                stride: spec.stride as u32,
                                drm_fourcc,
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
            // If a previous unconsumed Direct Scanout DMA-BUF is overwritten before tick, release it cleanly!
            if let Some(LatestSurfaceFrame::Dmabuf(old)) = self.latest_frame.replace(new_frame) {
                InflightDmabufLease {
                    buffer: old.buffer,
                    release_point: old.release_point,
                }
                .release();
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
    type KeyboardFocus = WlSurface;
    type PointerFocus = WlSurface;
    type TouchFocus = WlSurface;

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

impl PointerConstraintsHandler for CompositorStateInner {
    fn new_constraint(
        &mut self,
        surface: &WlSurface,
        pointer: &smithay::input::pointer::PointerHandle<Self>,
    ) {
        with_pointer_constraint(surface, pointer, |c| {
            if let Some(c) = c {
                c.activate();
            }
        });
        self.sync_cursor_shared();
    }

    fn cursor_position_hint(
        &mut self,
        _surface: &WlSurface,
        _pointer: &smithay::input::pointer::PointerHandle<Self>,
        location: Point<f64, Logical>,
    ) {
        self.pointer_pos = location;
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

    fn new_window(&mut self, _xwm: XwmId, _window: X11Surface) {}
    fn new_override_redirect_window(&mut self, _xwm: XwmId, _window: X11Surface) {}

    fn map_window_request(&mut self, _xwm: XwmId, window: X11Surface) {
        let geo = Rectangle::new((0, 0).into(), self.output_size);
        let _ = window.configure(geo);
        let _ = window.set_mapped(true);
        self.promote_x11(window);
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
        let geo = Rectangle::new((0, 0).into(), self.output_size);
        let _ = window.configure(geo);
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
delegate_seat!(CompositorStateInner);
delegate_data_device!(CompositorStateInner);
delegate_relative_pointer!(CompositorStateInner);
delegate_pointer_constraints!(CompositorStateInner);
delegate_xwayland_shell!(CompositorStateInner);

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

fn build_dmabuf_formats(vk_device_index: Option<i32>) -> Vec<DrmFormat> {
    let fourccs = [
        Fourcc::Xrgb8888,
        Fourcc::Argb8888,
        Fourcc::Xbgr8888,
        Fourcc::Abgr8888,
        Fourcc::Abgr2101010,
        Fourcc::Xbgr2101010,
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

fn run_compositor_loop(
    cfg: CompositorConfig,
    cmd_rx: calloop_channel::Channel<CompositorCmd>,
    ready_tx: CbSender<Result<(String, bool)>>,
    x11_display_shared: Arc<Mutex<Option<String>>>,
    cursor_pos_shared: Arc<AtomicU64>,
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
    let output_manager_state = OutputManagerState::new_with_xdg_output::<CompositorStateInner>(&dh);
    let data_device_state = DataDeviceState::new::<CompositorStateInner>(&dh);
    let relative_pointer_state = RelativePointerManagerState::new::<CompositorStateInner>(&dh);
    let pointer_constraints_state = PointerConstraintsState::new::<CompositorStateInner>(&dh);
    let xwayland_shell_state = XWaylandShellState::new::<CompositorStateInner>(&dh);

    // Initialize linux-dmabuf-v1 + linux-drm-syncobj-v1 bound to RX 9070 GRE render node!
    let mut dmabuf_state = DmabufState::new();
    let formats = build_dmabuf_formats(cfg.vulkan_device_index);
    let (dmabuf_global, drm_syncobj_state) = match DrmNode::from_path(&cfg.drm_device) {
        Ok(node) => {
            let global = match DmabufFeedbackBuilder::new(node.dev_id(), formats.clone()).build() {
                Ok(feedback) => {
                    info!(
                        drm_device = %cfg.drm_device,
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

            let syncobj = match OpenOptions::new().read(true).write(true).open(&cfg.drm_device) {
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
                    warn!(error = %e, drm_device = %cfg.drm_device, "failed opening DRM device for syncobj");
                    None
                }
            };
            (Some(global), syncobj)
        }
        Err(e) => {
            warn!(error = %e, drm_device = %cfg.drm_device, "DrmNode::from_path failed; using v3 dmabuf fallback");
            let global = dmabuf_state.create_global::<CompositorStateInner>(&dh, formats);
            (Some(global), None)
        }
    };

    let has_syncobj = drm_syncobj_state.is_some();

    let mut state = CompositorStateInner {
        display_handle: dh.clone(),
        compositor_state,
        shm_state,
        xdg_shell_state,
        _xdg_decoration_state: xdg_decoration_state,
        _viewporter_state: viewporter_state,
        _single_pixel_buffer_state: single_pixel_buffer_state,
        _presentation_state: presentation_state,
        _output_manager_state: output_manager_state,
        seat_state,
        data_device_state,
        dmabuf_state,
        _dmabuf_global: dmabuf_global,
        drm_syncobj_state,
        _relative_pointer_state: relative_pointer_state,
        _pointer_constraints_state: pointer_constraints_state,
        xwayland_shell_state,
        xwm: None,
        x11_display_shared,
        output,
        output_size: (cfg.width as i32, cfg.height as i32).into(),
        output_refresh_mhz: ((cfg.fps_num as u64 * 1000) / cfg.fps_den.max(1) as u64) as i32,
        presentation_seq: 0,
        seat,
        pointer_pos: (cfg.width as f64 / 2.0, cfg.height as f64 / 2.0).into(),
        cursor_pos_shared,
        cursor_dirty: false,
        cursor_has_pointer_activity: false,
        cursor_client_visible: true,
        cursor_surface: None,
        cursor_surface_transparent: false,
        mouse_button_mask: 0,
        window_stack: Vec::new(),
        active_surface: None,
        latest_frame: None,
        last_shm: None,
        next_lease_token: 1,
        inflight_leases: HashMap::new(),
        running: true,
    };

    // Register listening socket with calloop.
    loop_handle
        .insert_source(listener, move |client_stream, _, state| {
            if let Err(e) = state
                .display_handle
                .insert_client(client_stream, Arc::new(ClientState::default()))
            {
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
                    let captured = state.capture_latest_frame();
                    state.send_frame_callbacks(presentation_time_ms);
                    {
                        let mut disp = display_for_cmd.lock().unwrap();
                        let _ = disp.flush_clients();
                    }
                    let _ = reply.send(captured);
                }
                CompositorCmd::ReleaseDmabuf { token } => {
                    if let Some(lease) = state.inflight_leases.remove(&token) {
                        lease.release();
                        let mut disp = display_for_cmd.lock().unwrap();
                        let _ = disp.flush_clients();
                    }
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
        match XWayland::spawn(
            &dh,
            None,
            std::iter::empty::<(String, String)>(),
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
                            Ok(wm) => {
                                info!(display = %disp_str, "XWayland ready and X11Wm attached");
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
    if let Some(LatestSurfaceFrame::Dmabuf(d)) = state.latest_frame.take() {
        InflightDmabufLease {
            buffer: d.buffer,
            release_point: d.release_point,
        }
        .release();
    }

    drop(event_loop);
    if let Ok(runtime_dir) = std::env::var("XDG_RUNTIME_DIR") {
        let sock_path = std::path::Path::new(&runtime_dir).join(&socket_name);
        let lock_path = std::path::Path::new(&runtime_dir).join(format!("{socket_name}.lock"));
        let _ = std::fs::remove_file(sock_path);
        let _ = std::fs::remove_file(lock_path);
    }

    Ok(())
}
