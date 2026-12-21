use std::collections::{HashMap, HashSet};
use std::os::fd::AsRawFd;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};

use anyhow::{Context, Result};
use evdev::uinput::VirtualDevice;
use evdev::{
    AbsInfo, AbsoluteAxisCode, AttributeSet, BusType, EventSummary, EventType, FFEffectCode,
    InputEvent as EvInputEvent, InputId, KeyCode, PropType, RelativeAxisCode, UinputAbsSetup,
};
use waydeck_proto::{GamepadButtons, GamepadState, HapticFeedback, InputEvent};
use tracing::{debug, info, warn};

use crate::transport::SessionTransport;

#[derive(Debug, Clone, Copy)]
pub struct InputManagerConfig {
    /// Create a `/dev/uinput` Microsoft Xbox 360 virtual gamepad with FF_RUMBLE force-feedback.
    pub enable_uinput_gamepad: bool,
    /// Opt-in `/dev/uinput` virtual keyboard & mouse.
    /// Defaults to `false` so Wayland compositor mode routes KBM directly into its isolated `wl_seat`
    /// without interfering with the host KDE/Niri desktop! Only enable if `99-waydeck-uinput.rules` is installed.
    pub enable_uinput_kbm: bool,
    /// Create a `/dev/uinput` virtual absolute pointer (tablet-like device) for desktop-mode
    /// streaming, where Moonlight sends normalized absolute coordinates (`MouseMoveAbsolute`).
    pub enable_uinput_abs_pointer: bool,
}

impl Default for InputManagerConfig {
    fn default() -> Self {
        Self {
            enable_uinput_gamepad: true,
            enable_uinput_kbm: false,
            enable_uinput_abs_pointer: false,
        }
    }
}

#[derive(Clone, Copy)]
struct RumbleEffect {
    strong: u16,
    weak: u16,
    duration_ms: u16,
}

pub struct VirtualXboxGamepad {
    dev: VirtualDevice,
    last_state: GamepadState,
    ff_running: Arc<AtomicBool>,
    ff_thread: Option<JoinHandle<()>>,
}

impl VirtualXboxGamepad {
    /// Creates a standard Microsoft Xbox 360 virtual controller (`045e:028e`, `BUS_USB`)
    /// recognized natively by Linux `xpad`/SDL2/Steam/Proton, including `FF_RUMBLE` feedback!
    pub fn create(
        gamepad_id: u8,
        transport: Option<Arc<dyn SessionTransport>>,
    ) -> Result<Self> {
        let mut keys = AttributeSet::<KeyCode>::new();
        for k in [
            KeyCode::BTN_SOUTH,  // A
            KeyCode::BTN_EAST,   // B
            KeyCode::BTN_NORTH,  // X
            KeyCode::BTN_WEST,   // Y
            KeyCode::BTN_TL,     // LB
            KeyCode::BTN_TR,     // RB
            KeyCode::BTN_SELECT, // Back
            KeyCode::BTN_START,  // Start
            KeyCode::BTN_MODE,   // Guide
            KeyCode::BTN_THUMBL, // LS
            KeyCode::BTN_THUMBR, // RS
        ] {
            keys.insert(k);
        }

        let stick_info = AbsInfo::new(0, -32768, 32767, 16, 128, 0);
        let trigger_info = AbsInfo::new(0, 0, 255, 0, 0, 0);
        let hat_info = AbsInfo::new(0, -1, 1, 0, 0, 0);

        // Advertise only FF_RUMBLE (matching real Linux xpad Xbox 360 driver) so Wine/Proton/SDL
        // always upload standard dual-motor FF_RUMBLE effects instead of unsupported periodic effects.
        let mut ff = AttributeSet::<FFEffectCode>::new();
        ff.insert(FFEffectCode::FF_RUMBLE);

        let dev = VirtualDevice::builder()
            .context("failed to open /dev/uinput")?
            .name("Waydeck Virtual Xbox 360 Controller")
            .input_id(InputId::new(BusType::BUS_USB, 0x045e, 0x028e, 0x0110))
            .with_keys(&keys)?
            .with_absolute_axis(&UinputAbsSetup::new(AbsoluteAxisCode::ABS_X, stick_info))?
            .with_absolute_axis(&UinputAbsSetup::new(AbsoluteAxisCode::ABS_Y, stick_info))?
            .with_absolute_axis(&UinputAbsSetup::new(AbsoluteAxisCode::ABS_RX, stick_info))?
            .with_absolute_axis(&UinputAbsSetup::new(AbsoluteAxisCode::ABS_RY, stick_info))?
            .with_absolute_axis(&UinputAbsSetup::new(AbsoluteAxisCode::ABS_Z, trigger_info))?
            .with_absolute_axis(&UinputAbsSetup::new(AbsoluteAxisCode::ABS_RZ, trigger_info))?
            .with_absolute_axis(&UinputAbsSetup::new(AbsoluteAxisCode::ABS_HAT0X, hat_info))?
            .with_absolute_axis(&UinputAbsSetup::new(AbsoluteAxisCode::ABS_HAT0Y, hat_info))?
            .with_ff(&ff)?
            .with_ff_effects_max(16)
            .build()
            .context("failed to build virtual Xbox 360 uinput device")?;

        info!(
            gamepad_id,
            "created /dev/uinput Xbox 360 virtual gamepad (045e:028e) with FF_RUMBLE"
        );

        let ff_running = Arc::new(AtomicBool::new(true));
        let ff_thread = if let Some(tx) = transport {
            // Duplicate the uinput fd for dedicated non-blocking FF feedback polling!
            let dup_fd = unsafe { libc::dup(dev.as_raw_fd()) };
            if dup_fd >= 0 {
                let running_flag = Arc::clone(&ff_running);
                Some(
                    thread::Builder::new()
                        .name(format!("waydeck-ff-{gamepad_id}"))
                        .spawn(move || ff_rumble_loop(dup_fd, gamepad_id, running_flag, tx))?,
                )
            } else {
                None
            }
        } else {
            None
        };

        Ok(Self {
            dev,
            last_state: GamepadState::default(),
            ff_running,
            ff_thread,
        })
    }

    pub fn apply_state(&mut self, st: GamepadState) -> Result<()> {
        let mut events = Vec::with_capacity(20);
        let prev = self.last_state;

        let push_btn = |events: &mut Vec<EvInputEvent>, flag: GamepadButtons, code: KeyCode| {
            let now_on = st.buttons.contains(flag);
            if now_on != prev.buttons.contains(flag) {
                events.push(EvInputEvent::new_now(
                    EventType::KEY.0,
                    code.0,
                    i32::from(now_on),
                ));
            }
        };

        push_btn(&mut events, GamepadButtons::A, KeyCode::BTN_SOUTH);
        push_btn(&mut events, GamepadButtons::B, KeyCode::BTN_EAST);
        push_btn(&mut events, GamepadButtons::X, KeyCode::BTN_NORTH);
        push_btn(&mut events, GamepadButtons::Y, KeyCode::BTN_WEST);
        push_btn(&mut events, GamepadButtons::LEFT_BUMPER, KeyCode::BTN_TL);
        push_btn(&mut events, GamepadButtons::RIGHT_BUMPER, KeyCode::BTN_TR);
        push_btn(&mut events, GamepadButtons::BACK, KeyCode::BTN_SELECT);
        push_btn(&mut events, GamepadButtons::START, KeyCode::BTN_START);
        push_btn(&mut events, GamepadButtons::GUIDE, KeyCode::BTN_MODE);
        push_btn(&mut events, GamepadButtons::LEFT_THUMB, KeyCode::BTN_THUMBL);
        push_btn(&mut events, GamepadButtons::RIGHT_THUMB, KeyCode::BTN_THUMBR);

        let hat_x = i32::from(st.buttons.contains(GamepadButtons::DPAD_RIGHT))
            - i32::from(st.buttons.contains(GamepadButtons::DPAD_LEFT));
        let hat_y = i32::from(st.buttons.contains(GamepadButtons::DPAD_DOWN))
            - i32::from(st.buttons.contains(GamepadButtons::DPAD_UP));
        let prev_hat_x = i32::from(prev.buttons.contains(GamepadButtons::DPAD_RIGHT))
            - i32::from(prev.buttons.contains(GamepadButtons::DPAD_LEFT));
        let prev_hat_y = i32::from(prev.buttons.contains(GamepadButtons::DPAD_DOWN))
            - i32::from(prev.buttons.contains(GamepadButtons::DPAD_UP));

        if hat_x != prev_hat_x {
            events.push(EvInputEvent::new_now(
                EventType::ABSOLUTE.0,
                AbsoluteAxisCode::ABS_HAT0X.0,
                hat_x,
            ));
        }
        if hat_y != prev_hat_y {
            events.push(EvInputEvent::new_now(
                EventType::ABSOLUTE.0,
                AbsoluteAxisCode::ABS_HAT0Y.0,
                hat_y,
            ));
        }

        let push_abs = |events: &mut Vec<EvInputEvent>, code: AbsoluteAxisCode, cur: i32, old: i32| {
            if cur != old {
                events.push(EvInputEvent::new_now(EventType::ABSOLUTE.0, code.0, cur));
            }
        };
        push_abs(&mut events, AbsoluteAxisCode::ABS_X, st.left_stick_x as i32, prev.left_stick_x as i32);
        push_abs(&mut events, AbsoluteAxisCode::ABS_Y, st.left_stick_y as i32, prev.left_stick_y as i32);
        push_abs(&mut events, AbsoluteAxisCode::ABS_RX, st.right_stick_x as i32, prev.right_stick_x as i32);
        push_abs(&mut events, AbsoluteAxisCode::ABS_RY, st.right_stick_y as i32, prev.right_stick_y as i32);
        push_abs(&mut events, AbsoluteAxisCode::ABS_Z, st.left_trigger as i32, prev.left_trigger as i32);
        push_abs(&mut events, AbsoluteAxisCode::ABS_RZ, st.right_trigger as i32, prev.right_trigger as i32);

        if !events.is_empty() {
            self.dev.emit(&events)?;
            self.last_state = st;
        }
        Ok(())
    }

    pub fn reset(&mut self) -> Result<()> {
        self.apply_state(GamepadState {
            gamepad_id: self.last_state.gamepad_id,
            ..Default::default()
        })
    }
}

impl Drop for VirtualXboxGamepad {
    fn drop(&mut self) {
        self.ff_running.store(false, Ordering::SeqCst);
        if let Some(h) = self.ff_thread.take() {
            let _ = h.join();
        }
    }
}

/// Polls `/dev/uinput` for kernel Force-Feedback upload/erase/play events and streams
/// `HapticFeedback` rumble frames back to the client over Channel 3.
fn ff_rumble_loop(
    fd: libc::c_int,
    gamepad_id: u8,
    running: Arc<AtomicBool>,
    transport: Arc<dyn SessionTransport>,
) {
    // SAFETY: `fd` is a duplicated uinput file descriptor owned exclusively by this thread.
    let mut effects: HashMap<i16, RumbleEffect> = HashMap::new();
    let mut playing: HashSet<i16> = HashSet::new();
    let mut logged_rumbles: u32 = 0;
    let mut pollfd = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };

    const UI_FF_UPLOAD: u16 = 1;
    const UI_FF_ERASE: u16 = 2;

    let mut emit_feedback = |fb: HapticFeedback| {
        if logged_rumbles < 8 {
            logged_rumbles += 1;
            info!(?fb, "forwarding uinput FF_RUMBLE feedback to client");
        } else {
            debug!(?fb, "forwarding uinput FF_RUMBLE feedback to client");
        }
        let _ = transport.send_haptic_feedback(fb);
    };

    while running.load(Ordering::Relaxed) {
        let ready = unsafe { libc::poll(&mut pollfd, 1, 50) };
        if ready <= 0 {
            continue;
        }
        let mut raw_ev: libc::input_event = unsafe { std::mem::zeroed() };
        let n = unsafe {
            libc::read(
                fd,
                &mut raw_ev as *mut _ as *mut libc::c_void,
                std::mem::size_of::<libc::input_event>(),
            )
        };
        if n != std::mem::size_of::<libc::input_event>() as isize {
            continue;
        }

        let ev = EvInputEvent::from(raw_ev);
        match ev.destructure() {
            EventSummary::UInput(_, code, val) if code.0 == UI_FF_UPLOAD => {
                // Handle kernel UI_BEGIN_FF_UPLOAD / UI_END_FF_UPLOAD ioctl handshake.
                let mut upload: libc::uinput_ff_upload = unsafe { std::mem::zeroed() };
                upload.request_id = val as u32;
                const UI_BEGIN_FF_UPLOAD: libc::c_ulong = 0xc068_55c8;
                const UI_END_FF_UPLOAD: libc::c_ulong = 0x4068_55c9;
                if unsafe { libc::ioctl(fd, UI_BEGIN_FF_UPLOAD as _, &mut upload) } == 0 {
                    let eff = upload.effect;
                    let mut live_update: Option<HapticFeedback> = None;
                    if eff.type_ == FFEffectCode::FF_RUMBLE.0 {
                        // SAFETY: kernel populates `u.rumble` when type_ == FF_RUMBLE
                        let (strong, weak) = unsafe {
                            let ptr = eff.u.as_ptr() as *const u16;
                            (*ptr, *ptr.add(1))
                        };
                        let r = RumbleEffect {
                            strong,
                            weak,
                            duration_ms: eff.replay.length,
                        };
                        effects.insert(eff.id, r);
                        // If the client updated an already-playing effect in place (common in Wine/SDL),
                        // immediately push the updated motor intensities without waiting for another EV_FF.
                        if playing.contains(&eff.id) {
                            live_update = Some(HapticFeedback {
                                gamepad_id,
                                low_freq_motor: r.strong,
                                high_freq_motor: r.weak,
                                duration_ms: r.duration_ms,
                            });
                        }
                    }
                    upload.retval = 0;
                    unsafe { libc::ioctl(fd, UI_END_FF_UPLOAD as _, &upload) };
                    if let Some(fb) = live_update {
                        emit_feedback(fb);
                    }
                }
            }
            EventSummary::UInput(_, code, val) if code.0 == UI_FF_ERASE => {
                let mut erase: libc::uinput_ff_erase = unsafe { std::mem::zeroed() };
                erase.request_id = val as u32;
                const UI_BEGIN_FF_ERASE: libc::c_ulong = 0xc00c_55ca;
                const UI_END_FF_ERASE: libc::c_ulong = 0x400c_55cb;
                if unsafe { libc::ioctl(fd, UI_BEGIN_FF_ERASE as _, &mut erase) } == 0 {
                    let eid = erase.effect_id as i16;
                    effects.remove(&eid);
                    let was_playing = playing.remove(&eid);
                    erase.retval = 0;
                    unsafe { libc::ioctl(fd, UI_END_FF_ERASE as _, &erase) };
                    if was_playing && playing.is_empty() {
                        emit_feedback(HapticFeedback {
                            gamepad_id,
                            low_freq_motor: 0,
                            high_freq_motor: 0,
                            duration_ms: 0,
                        });
                    }
                }
            }
            EventSummary::ForceFeedback(_, effect_id, play_count) => {
                let eid = effect_id.0 as i16;
                let fb = if play_count > 0 {
                    if let Some(r) = effects.get(&eid) {
                        playing.insert(eid);
                        HapticFeedback {
                            gamepad_id,
                            low_freq_motor: r.strong,
                            high_freq_motor: r.weak,
                            duration_ms: r.duration_ms,
                        }
                    } else {
                        continue;
                    }
                } else {
                    playing.remove(&eid);
                    HapticFeedback {
                        gamepad_id,
                        low_freq_motor: 0,
                        high_freq_motor: 0,
                        duration_ms: 0,
                    }
                };
                emit_feedback(fb);
            }
            _ => {}
        }
    }

    unsafe { libc::close(fd) };
}

/// Optional `/dev/uinput` virtual keyboard + relative mouse (only created when explicitly enabled!).
pub struct VirtualUinputKbm {
    dev: VirtualDevice,
    pressed_keys: Vec<u16>,
    button_mask: u8,
}

impl VirtualUinputKbm {
    pub fn create() -> Result<Self> {
        Self::create_named("Waydeck Virtual Keyboard & Mouse")
    }

    /// Creates a virtual keyboard + relative mouse with an explicit uinput device name.
    /// Desktop streaming uses a distinct name so the optional `99-waydeck-uinput.rules`
    /// isolation rule (which ignores the headless "Waydeck Virtual Keyboard & Mouse" device on
    /// the host) does not hide the desktop-mode keyboard/mouse from the real compositor.
    pub fn create_named(name: &str) -> Result<Self> {
        let mut keys = AttributeSet::<KeyCode>::new();
        for code in 1..=248u16 {
            keys.insert(KeyCode::new(code));
        }
        for btn in [
            KeyCode::BTN_LEFT,
            KeyCode::BTN_RIGHT,
            KeyCode::BTN_MIDDLE,
            KeyCode::BTN_SIDE,
            KeyCode::BTN_EXTRA,
        ] {
            keys.insert(btn);
        }
        let mut rel = AttributeSet::<RelativeAxisCode>::new();
        rel.insert(RelativeAxisCode::REL_X);
        rel.insert(RelativeAxisCode::REL_Y);
        rel.insert(RelativeAxisCode::REL_WHEEL);
        rel.insert(RelativeAxisCode::REL_HWHEEL);
        rel.insert(RelativeAxisCode::REL_WHEEL_HI_RES);
        rel.insert(RelativeAxisCode::REL_HWHEEL_HI_RES);

        let dev = VirtualDevice::builder()
            .context("failed to open /dev/uinput for KBM")?
            .name(name)
            .input_id(InputId::new(BusType::BUS_VIRTUAL, 0x1209, 0x504c, 0x0001))
            .with_keys(&keys)?
            .with_relative_axes(&rel)?
            .build()
            .context("failed to build virtual KBM uinput device")?;

        warn!(device = name, "created /dev/uinput virtual keyboard/mouse");
        Ok(Self {
            dev,
            pressed_keys: Vec::new(),
            button_mask: 0,
        })
    }

    pub fn inject(&mut self, ev: InputEvent) -> Result<()> {
        match ev {
            InputEvent::MouseMoveRelative { dx, dy } => {
                let mut batch = Vec::with_capacity(2);
                if dx != 0 {
                    batch.push(EvInputEvent::new_now(
                        EventType::RELATIVE.0,
                        RelativeAxisCode::REL_X.0,
                        dx,
                    ));
                }
                if dy != 0 {
                    batch.push(EvInputEvent::new_now(
                        EventType::RELATIVE.0,
                        RelativeAxisCode::REL_Y.0,
                        dy,
                    ));
                }
                if !batch.is_empty() {
                    self.dev.emit(&batch)?;
                }
            }
            InputEvent::MouseButton { button_mask, .. } => {
                let diff = button_mask ^ self.button_mask;
                let codes = [
                    KeyCode::BTN_LEFT,
                    KeyCode::BTN_RIGHT,
                    KeyCode::BTN_MIDDLE,
                    KeyCode::BTN_SIDE,
                    KeyCode::BTN_EXTRA,
                ];
                let mut batch = Vec::new();
                for (bit, code) in codes.iter().enumerate() {
                    if (diff & (1 << bit)) != 0 {
                        let down = (button_mask & (1 << bit)) != 0;
                        batch.push(EvInputEvent::new_now(
                            EventType::KEY.0,
                            code.0,
                            i32::from(down),
                        ));
                    }
                }
                if !batch.is_empty() {
                    self.dev.emit(&batch)?;
                    self.button_mask = button_mask;
                }
            }
            InputEvent::MouseWheel { delta_x, delta_y } => {
                let mut batch = Vec::new();
                if delta_y != 0 {
                    batch.push(EvInputEvent::new_now(
                        EventType::RELATIVE.0,
                        RelativeAxisCode::REL_WHEEL_HI_RES.0,
                        delta_y as i32,
                    ));
                }
                if delta_x != 0 {
                    batch.push(EvInputEvent::new_now(
                        EventType::RELATIVE.0,
                        RelativeAxisCode::REL_HWHEEL_HI_RES.0,
                        delta_x as i32,
                    ));
                }
                if !batch.is_empty() {
                    self.dev.emit(&batch)?;
                }
            }
            InputEvent::Key {
                evdev_code,
                pressed,
                ..
            } => {
                self.dev.emit(&[EvInputEvent::new_now(
                    EventType::KEY.0,
                    evdev_code,
                    i32::from(pressed),
                )])?;
                if pressed {
                    if !self.pressed_keys.contains(&evdev_code) {
                        self.pressed_keys.push(evdev_code);
                    }
                } else {
                    self.pressed_keys.retain(|&c| c != evdev_code);
                }
            }
            InputEvent::ResetAll => {
                let mut batch = Vec::new();
                for code in self.pressed_keys.drain(..) {
                    batch.push(EvInputEvent::new_now(EventType::KEY.0, code, 0));
                }
                if self.button_mask != 0 {
                    for bit in 0..5 {
                        if (self.button_mask & (1 << bit)) != 0 {
                            let code = match bit {
                                0 => KeyCode::BTN_LEFT,
                                1 => KeyCode::BTN_RIGHT,
                                2 => KeyCode::BTN_MIDDLE,
                                3 => KeyCode::BTN_SIDE,
                                _ => KeyCode::BTN_EXTRA,
                            };
                            batch.push(EvInputEvent::new_now(EventType::KEY.0, code.0, 0));
                        }
                    }
                    self.button_mask = 0;
                }
                if !batch.is_empty() {
                    self.dev.emit(&batch)?;
                }
            }
            InputEvent::MouseMoveAbsolute { .. } | InputEvent::Gamepad(_) => {}
        }
        Ok(())
    }
}

/// `/dev/uinput` virtual absolute pointer (INPUT_PROP_POINTER + ABS_X/ABS_Y 0..=65535).
///
/// Desktop-mode streaming cannot inject into a Smithay `wl_seat`; Moonlight's desktop mouse
/// mode sends normalized absolute coordinates, which this device forwards into the real
/// compositor session via libinput.
pub struct VirtualUinputAbsPointer {
    dev: VirtualDevice,
}

impl VirtualUinputAbsPointer {
    pub fn create() -> Result<Self> {
        let mut keys = AttributeSet::<KeyCode>::new();
        for btn in [
            KeyCode::BTN_LEFT,
            KeyCode::BTN_RIGHT,
            KeyCode::BTN_MIDDLE,
            KeyCode::BTN_SIDE,
            KeyCode::BTN_EXTRA,
        ] {
            keys.insert(btn);
        }
        let abs = AbsInfo::new(0, 0, 65535, 0, 0, 0);
        let abs_x = UinputAbsSetup::new(AbsoluteAxisCode::ABS_X, abs);
        let abs_y = UinputAbsSetup::new(AbsoluteAxisCode::ABS_Y, abs);
        let mut props = AttributeSet::<PropType>::new();
        props.insert(PropType::POINTER);

        let dev = VirtualDevice::builder()
            .context("failed to open /dev/uinput for absolute pointer")?
            .name("Waydeck Virtual Absolute Pointer")
            .input_id(InputId::new(BusType::BUS_VIRTUAL, 0x1209, 0x504d, 0x0002))
            .with_keys(&keys)?
            .with_absolute_axis(&abs_x)?
            .with_absolute_axis(&abs_y)?
            .with_properties(&props)?
            .build()
            .context("failed to build virtual absolute pointer uinput device")?;
        warn!("created /dev/uinput virtual absolute pointer (desktop streaming mouse)");
        Ok(Self { dev })
    }

    pub fn inject_abs(&mut self, x_norm: u16, y_norm: u16) -> Result<()> {
        let batch = [
            EvInputEvent::new_now(
                EventType::ABSOLUTE.0,
                AbsoluteAxisCode::ABS_X.0,
                x_norm as i32,
            ),
            EvInputEvent::new_now(
                EventType::ABSOLUTE.0,
                AbsoluteAxisCode::ABS_Y.0,
                y_norm as i32,
            ),
        ];
        self.dev.emit(&batch)?;
        Ok(())
    }
}

/// Remaps macOS-style modifier keys (`Command` / `Control`) for Linux remote desktops.
/// Swaps `KEY_LEFTMETA` (125) <-> `KEY_LEFTCTRL` (29), `KEY_RIGHTMETA` (126) <-> `KEY_RIGHTCTRL` (97),
/// and the corresponding `KeyModifiers` bits so `Cmd+C`/`Cmd+V`/`Cmd+W`/`Cmd+T` work as `Ctrl+*`.
pub fn remap_macos_key_event(ev: InputEvent) -> InputEvent {
    let InputEvent::Key {
        evdev_code,
        pressed,
        modifiers,
    } = ev
    else {
        return ev;
    };
    let evdev_code = match evdev_code {
        125 => 29,  // KEY_LEFTMETA -> KEY_LEFTCTRL
        29 => 125,  // KEY_LEFTCTRL -> KEY_LEFTMETA
        126 => 97,  // KEY_RIGHTMETA -> KEY_RIGHTCTRL
        97 => 126,  // KEY_RIGHTCTRL -> KEY_RIGHTMETA
        other => other,
    };
    let mut mapped = modifiers;
    mapped.remove(
        waydeck_proto::KeyModifiers::LEFT_META
            | waydeck_proto::KeyModifiers::RIGHT_META
            | waydeck_proto::KeyModifiers::LEFT_CTRL
            | waydeck_proto::KeyModifiers::RIGHT_CTRL,
    );
    if modifiers.contains(waydeck_proto::KeyModifiers::LEFT_META) {
        mapped |= waydeck_proto::KeyModifiers::LEFT_CTRL;
    }
    if modifiers.contains(waydeck_proto::KeyModifiers::RIGHT_META) {
        mapped |= waydeck_proto::KeyModifiers::RIGHT_CTRL;
    }
    if modifiers.contains(waydeck_proto::KeyModifiers::LEFT_CTRL) {
        mapped |= waydeck_proto::KeyModifiers::LEFT_META;
    }
    if modifiers.contains(waydeck_proto::KeyModifiers::RIGHT_CTRL) {
        mapped |= waydeck_proto::KeyModifiers::RIGHT_META;
    }
    InputEvent::Key {
        evdev_code,
        pressed,
        modifiers: mapped,
    }
}

/// Manages session virtual devices (Xbox 360 gamepad + optional uinput KBM)
/// while letting compositor mode route keyboard/mouse directly into the isolated Smithay `wl_seat`.
pub struct InputManager {
    gamepad: Option<VirtualXboxGamepad>,
    uinput_kbm: Option<VirtualUinputKbm>,
    abs_pointer: Option<VirtualUinputAbsPointer>,
    total_events: u64,
}

impl InputManager {
    pub fn new(
        cfg: InputManagerConfig,
        transport: Option<Arc<dyn SessionTransport>>,
    ) -> Self {
        let gamepad = if cfg.enable_uinput_gamepad {
            match VirtualXboxGamepad::create(0, transport) {
                Ok(g) => Some(g),
                Err(e) => {
                    warn!(error = %e, "could not create virtual Xbox 360 gamepad; continuing without uinput gamepad");
                    None
                }
            }
        } else {
            None
        };

        let uinput_kbm = if cfg.enable_uinput_kbm {
            let kbm_name = if cfg.enable_uinput_abs_pointer {
                "Waydeck Desktop Keyboard & Mouse"
            } else {
                "Waydeck Virtual Keyboard & Mouse"
            };
            match VirtualUinputKbm::create_named(kbm_name) {
                Ok(k) => Some(k),
                Err(e) => {
                    warn!(error = %e, "could not create uinput KBM device");
                    None
                }
            }
        } else {
            None
        };

        let abs_pointer = if cfg.enable_uinput_abs_pointer {
            match VirtualUinputAbsPointer::create() {
                Ok(p) => Some(p),
                Err(e) => {
                    warn!(error = %e, "could not create uinput absolute pointer; continuing without absolute mouse");
                    None
                }
            }
        } else {
            None
        };

        Self {
            gamepad,
            uinput_kbm,
            abs_pointer,
            total_events: 0,
        }
    }

    pub fn has_gamepad(&self) -> bool {
        self.gamepad.is_some()
    }

    pub fn total_events_processed(&self) -> u64 {
        self.total_events
    }

    /// Process a Channel 3 `InputEvent`.
    /// Returns `true` if the event should also be forwarded to the Smithay Wayland `wl_seat`
    /// (keyboard & pointer events in compositor mode).
    pub fn handle_event(&mut self, ev: InputEvent) -> bool {
        self.total_events += 1;
        match ev {
            InputEvent::Gamepad(state) => {
                if let Some(gp) = self.gamepad.as_mut()
                    && let Err(e) = gp.apply_state(state)
                {
                    debug!(error = %e, "failed to emit gamepad state");
                }
                false
            }
            InputEvent::ResetAll => {
                if let Some(gp) = self.gamepad.as_mut() {
                    let _ = gp.reset();
                }
                if let Some(kbm) = self.uinput_kbm.as_mut() {
                    let _ = kbm.inject(InputEvent::ResetAll);
                }
                true
            }
            InputEvent::MouseMoveAbsolute { x_norm, y_norm } => {
                if let Some(abs) = self.abs_pointer.as_mut() {
                    if let Err(e) = abs.inject_abs(x_norm, y_norm) {
                        debug!(error = %e, "failed to emit uinput absolute pointer event");
                    }
                    false
                } else {
                    // Compositor mode: forward to the Smithay `wl_seat`.
                    true
                }
            }
            other => {
                if let Some(kbm) = self.uinput_kbm.as_mut()
                    && let Err(e) = kbm.inject(other)
                {
                    debug!(error = %e, "failed to emit uinput KBM event");
                }
                true
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use waydeck_proto::KeyModifiers;

    #[test]
    fn macos_keymap_swaps_meta_and_ctrl() {
        let ev = InputEvent::Key {
            evdev_code: 125, // KEY_LEFTMETA
            pressed: true,
            modifiers: KeyModifiers::LEFT_META | KeyModifiers::LEFT_SHIFT,
        };
        assert_eq!(
            remap_macos_key_event(ev),
            InputEvent::Key {
                evdev_code: 29, // KEY_LEFTCTRL
                pressed: true,
                modifiers: KeyModifiers::LEFT_CTRL | KeyModifiers::LEFT_SHIFT,
            }
        );

        let ev_ctrl = InputEvent::Key {
            evdev_code: 97, // KEY_RIGHTCTRL
            pressed: false,
            modifiers: KeyModifiers::RIGHT_CTRL,
        };
        assert_eq!(
            remap_macos_key_event(ev_ctrl),
            InputEvent::Key {
                evdev_code: 126, // KEY_RIGHTMETA
                pressed: false,
                modifiers: KeyModifiers::RIGHT_META,
            }
        );

        let ev_c = InputEvent::Key {
            evdev_code: 46, // KEY_C
            pressed: true,
            modifiers: KeyModifiers::LEFT_META,
        };
        assert_eq!(
            remap_macos_key_event(ev_c),
            InputEvent::Key {
                evdev_code: 46,
                pressed: true,
                modifiers: KeyModifiers::LEFT_CTRL,
            }
        );
    }
}
