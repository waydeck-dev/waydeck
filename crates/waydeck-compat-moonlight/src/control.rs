use std::net::{SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use anyhow::{Context, Result};
use crossbeam_channel::{Receiver, Sender};
use waydeck_proto::{
    GamepadButtons, GamepadState, HapticFeedback, HdrMetadata, InputEvent, KeyModifiers,
};
use rusty_enet::{Event, Host, HostSettings, Packet, PacketKind, PeerID};
use tracing::{debug, info, warn};

use crate::crypto::{aes_gcm_decrypt, aes_gcm_encrypt};
use crate::keymap::{ascii_char_to_evdev, vk_to_evdev};

// Moonlight ENet control packet types (ControlStream.c)
const PTYPE_ENCRYPTED_V2: u16 = 0x0001;
const PTYPE_RUMBLE_DATA: u16 = 0x010b;
const PTYPE_TERMINATION: u16 = 0x0109;
const PTYPE_HDR_INFO: u16 = 0x010e;
const PTYPE_PERIODIC_PING: u16 = 0x0200;
const PTYPE_INPUT_DATA: u16 = 0x0206;
const PTYPE_RFI_REQUEST: u16 = 0x0301;
const PTYPE_REQUEST_IDR_FRAME: u16 = 0x0302;
const PTYPE_START_B: u16 = 0x0307;
const PTYPE_FRAME_FEC_STATUS: u16 = 0x5502;

// Moonlight input packet magic numbers (Input.h)
const KEY_DOWN_EVENT_MAGIC: u32 = 0x0000_0003;
const KEY_UP_EVENT_MAGIC: u32 = 0x0000_0004;
const MOUSE_MOVE_ABS_MAGIC: u32 = 0x0000_0005;
const MOUSE_MOVE_REL_MAGIC: u32 = 0x0000_0007;
const MOUSE_BUTTON_DOWN_MAGIC: u32 = 0x0000_0008;
const MOUSE_BUTTON_UP_MAGIC: u32 = 0x0000_0009;
const SCROLL_MAGIC: u32 = 0x0000_000A;
const MULTI_CONTROLLER_MAGIC: u32 = 0x0000_000C;
const ENABLE_HAPTICS_MAGIC: u32 = 0x0000_000D;
const UTF8_TEXT_EVENT_MAGIC: u32 = 0x0000_0017;
const SS_HSCROLL_MAGIC: u32 = 0x5500_0001;
const SS_TOUCH_MAGIC: u32 = 0x5500_0002;
const SS_CONTROLLER_ARRIVAL_MAGIC: u32 = 0x5500_0004;
const SS_CONTROLLER_BATTERY_MAGIC: u32 = 0x5500_0007;

#[derive(Debug, Clone)]
pub enum ControlSignal {
    ClientConnected(SocketAddr),
    ClientDisconnected,
    IdrRequested,
    FrameFecLoss {
        frame_index: u32,
        missing_packets: u32,
    },
}

#[derive(Debug, Clone, Copy)]
pub struct ControlCryptoConfig {
    pub rikey: [u8; 16],
    /// True when `SS_ENC_CONTROL_V2` (12-byte IV with `'C'/'C'` & `'H'/'C'`) was negotiated.
    pub enc_v2: bool,
}

enum OutgoingControlMsg {
    Rumble(HapticFeedback),
    HdrInfo {
        enabled: bool,
        metadata: HdrMetadata,
    },
    Terminate,
}

/// Encodes the 27-byte Sunshine/Moonlight `PTYPE_HDR_INFO` (`0x010e`) payload:
/// `[enabled: u8, displayPrimaries[3]: 6*u16 LE, whitePoint: 2*u16 LE, maxDisplayLum: u16 LE,
///   minDisplayLum: u16 LE, maxCLL: u16 LE, maxFALL: u16 LE, maxFullFrameLum: u16 LE]`.
pub fn encode_hdr_info_payload(enabled: bool, meta: HdrMetadata) -> [u8; 27] {
    let mut payload = [0u8; 27];
    payload[0] = u8::from(enabled);
    if enabled {
        payload[1..3].copy_from_slice(&meta.display_primaries[0].0.to_le_bytes());
        payload[3..5].copy_from_slice(&meta.display_primaries[0].1.to_le_bytes());
        payload[5..7].copy_from_slice(&meta.display_primaries[1].0.to_le_bytes());
        payload[7..9].copy_from_slice(&meta.display_primaries[1].1.to_le_bytes());
        payload[9..11].copy_from_slice(&meta.display_primaries[2].0.to_le_bytes());
        payload[11..13].copy_from_slice(&meta.display_primaries[2].1.to_le_bytes());
        payload[13..15].copy_from_slice(&meta.white_point.0.to_le_bytes());
        payload[15..17].copy_from_slice(&meta.white_point.1.to_le_bytes());
        payload[17..19].copy_from_slice(&meta.max_display_luminance.to_le_bytes());
        payload[19..21].copy_from_slice(&meta.min_display_luminance.to_le_bytes());
        payload[21..23].copy_from_slice(&meta.max_content_light_level.to_le_bytes());
        payload[23..25].copy_from_slice(&meta.max_frame_average_light_level.to_le_bytes());
        payload[25..27].copy_from_slice(&meta.max_full_frame_luminance.to_le_bytes());
    }
    payload
}

/// ENet UDP Control & Input server (default port 47999).
pub struct MoonlightControlServer {
    local_addr: SocketAddr,
    crypto: Arc<Mutex<Option<ControlCryptoConfig>>>,
    pending_hdr: Arc<Mutex<Option<(bool, HdrMetadata)>>>,
    out_tx: Sender<OutgoingControlMsg>,
    running: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl MoonlightControlServer {
    pub fn start(
        bind_addr: SocketAddr,
        input_tx: Sender<Vec<InputEvent>>,
        signal_tx: Sender<ControlSignal>,
    ) -> Result<Self> {
        let socket = UdpSocket::bind(bind_addr)
            .with_context(|| format!("failed to bind Moonlight control ENet UDP on {bind_addr}"))?;
        let local_addr = socket.local_addr()?;
        socket.set_nonblocking(true)?;

        let crypto = Arc::new(Mutex::new(None));
        let pending_hdr = Arc::new(Mutex::new(None));
        let (out_tx, out_rx) = crossbeam_channel::unbounded::<OutgoingControlMsg>();
        let running = Arc::new(AtomicBool::new(true));

        let loop_crypto = Arc::clone(&crypto);
        let loop_hdr = Arc::clone(&pending_hdr);
        let loop_running = Arc::clone(&running);

        let thread = thread::Builder::new()
            .name("moonlight-control-enet".into())
            .spawn(move || {
                control_enet_loop(
                    socket,
                    loop_crypto,
                    loop_hdr,
                    out_rx,
                    input_tx,
                    signal_tx,
                    loop_running,
                );
            })?;

        Ok(Self {
            local_addr,
            crypto,
            pending_hdr,
            out_tx,
            running,
            thread: Some(thread),
        })
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    pub fn prepare_session(&self, cfg: ControlCryptoConfig) {
        *self.crypto.lock().unwrap() = Some(cfg);
    }

    pub fn clear_session(&self) {
        let _ = self.out_tx.send(OutgoingControlMsg::Terminate);
        *self.crypto.lock().unwrap() = None;
        *self.pending_hdr.lock().unwrap() = None;
    }

    pub fn send_rumble(&self, feedback: HapticFeedback) {
        let _ = self.out_tx.send(OutgoingControlMsg::Rumble(feedback));
    }

    pub fn send_hdr_mode(&self, enabled: bool, metadata: HdrMetadata) {
        *self.pending_hdr.lock().unwrap() = Some((enabled, metadata));
        let _ = self
            .out_tx
            .send(OutgoingControlMsg::HdrInfo { enabled, metadata });
    }

    pub fn shutdown(&self) {
        self.running.store(false, Ordering::SeqCst);
    }
}

impl Drop for MoonlightControlServer {
    fn drop(&mut self) {
        self.shutdown();
        if let Some(h) = self.thread.take() {
            let _ = h.join();
        }
    }
}

fn control_enet_loop(
    socket: UdpSocket,
    crypto: Arc<Mutex<Option<ControlCryptoConfig>>>,
    pending_hdr: Arc<Mutex<Option<(bool, HdrMetadata)>>>,
    out_rx: Receiver<OutgoingControlMsg>,
    input_tx: Sender<Vec<InputEvent>>,
    signal_tx: Sender<ControlSignal>,
    running: Arc<AtomicBool>,
) {
    let settings = HostSettings {
        peer_limit: 4,
        channel_limit: 8,
        ..Default::default()
    };
    let mut host = match Host::new(socket, settings) {
        Ok(h) => h,
        Err(e) => {
            warn!(error = ?e, "failed initializing rusty_enet Host");
            return;
        }
    };

    let mut active_peer: Option<PeerID> = None;
    let mut tx_seq: u32 = 0;
    let mut mouse_btn_mask: u8 = 0;
    let mut logged_inputs: u32 = 0;

    while running.load(Ordering::Relaxed) {
        // 1. Drain outgoing host->client control messages (rumble, termination).
        while let Ok(msg) = out_rx.try_recv() {
            let Some(peer_id) = active_peer else {
                continue;
            };
            let crypto_opt = *crypto.lock().unwrap();
            match msg {
                OutgoingControlMsg::Rumble(fb) => {
                    // PTYPE_RUMBLE_DATA payload: [unused: u32 LE=0, controller: u16 LE, low: u16 LE, high: u16 LE]
                    // Per ControlStream.c queueAsyncCallback: offset 4..10 (10 bytes total)
                    let mut payload = [0u8; 10];
                    payload[4..6].copy_from_slice(&(fb.gamepad_id as u16).to_le_bytes());
                    payload[6..8].copy_from_slice(&fb.low_freq_motor.to_le_bytes());
                    payload[8..10].copy_from_slice(&fb.high_freq_motor.to_le_bytes());
                    if let Some(wire) = encode_control_packet(
                        PTYPE_RUMBLE_DATA,
                        &payload,
                        crypto_opt,
                        &mut tx_seq,
                    ) {
                        let peer = host.peer_mut(peer_id);
                        let _ = peer.send(0, &Packet::new(wire, PacketKind::Reliable));
                    }
                }
                OutgoingControlMsg::HdrInfo { enabled, metadata } => {
                    let payload = encode_hdr_info_payload(enabled, metadata);
                    if let Some(wire) =
                        encode_control_packet(PTYPE_HDR_INFO, &payload, crypto_opt, &mut tx_seq)
                    {
                        let peer = host.peer_mut(peer_id);
                        let _ = peer.send(0, &Packet::new(wire, PacketKind::Reliable));
                        debug!(
                            enabled,
                            max_nits = metadata.max_display_luminance,
                            max_cll = metadata.max_content_light_level,
                            "sent Moonlight PTYPE_HDR_INFO"
                        );
                    }
                }
                OutgoingControlMsg::Terminate => {
                    // Graceful termination HRESULT 0x80030023 (big-endian)
                    let payload = 0x8003_0023u32.to_be_bytes();
                    if let Some(wire) = encode_control_packet(
                        PTYPE_TERMINATION,
                        &payload,
                        crypto_opt,
                        &mut tx_seq,
                    ) {
                        let peer = host.peer_mut(peer_id);
                        let _ = peer.send(0, &Packet::new(wire, PacketKind::Reliable));
                    }
                    active_peer = None;
                    tx_seq = 0;
                    mouse_btn_mask = 0;
                }
            }
        }

        // 2. Service ENet incoming/outgoing packets.
        let mut had_event = false;
        loop {
            match host.service() {
                Ok(Some(event)) => {
                    had_event = true;
                    match event {
                        Event::Connect { peer, .. } => {
                            let peer_id = peer.id();
                            let addr = peer.address();
                            info!(?addr, ?peer_id, "Moonlight ENet control peer connected");
                            active_peer = Some(peer_id);
                            tx_seq = 0;
                            mouse_btn_mask = 0;
                            logged_inputs = 0;
                            if let Some(a) = addr {
                                let _ = signal_tx.send(ControlSignal::ClientConnected(a));
                            }
                            // Immediately push cached HDR state if the session negotiated HDR before ENet connected.
                            if let Some((enabled, metadata)) = *pending_hdr.lock().unwrap() {
                                let crypto_opt = *crypto.lock().unwrap();
                                let payload = encode_hdr_info_payload(enabled, metadata);
                                if let Some(wire) = encode_control_packet(
                                    PTYPE_HDR_INFO,
                                    &payload,
                                    crypto_opt,
                                    &mut tx_seq,
                                ) {
                                    let _ = peer.send(0, &Packet::new(wire, PacketKind::Reliable));
                                    info!(
                                        enabled,
                                        max_nits = metadata.max_display_luminance,
                                        "sent initial Moonlight PTYPE_HDR_INFO on control connect"
                                    );
                                }
                            }
                        }
                        Event::Disconnect { peer, .. } => {
                            let peer_id = peer.id();
                            info!(?peer_id, "Moonlight ENet control peer disconnected");
                            if active_peer == Some(peer_id) {
                                active_peer = None;
                                mouse_btn_mask = 0;
                                let _ = input_tx.send(vec![InputEvent::ResetAll]);
                                let _ = signal_tx.send(ControlSignal::ClientDisconnected);
                            }
                        }
                        Event::Receive {
                            peer,
                            packet,
                            channel_id,
                        } => {
                            if active_peer.is_none() {
                                active_peer = Some(peer.id());
                            }
                            let crypto_opt = *crypto.lock().unwrap();
                            handle_incoming_control_packet(
                                channel_id,
                                packet.data(),
                                crypto_opt,
                                &mut mouse_btn_mask,
                                &mut logged_inputs,
                                &input_tx,
                                &signal_tx,
                            );
                        }
                    }
                }
                Ok(None) => break,
                Err(e) => {
                    debug!(error = ?e, "ENet host.service() transient error");
                    break;
                }
            }
        }

        if !had_event {
            thread::sleep(Duration::from_millis(1));
        }
    }
}

fn encode_control_packet(
    ptype: u16,
    payload: &[u8],
    crypto: Option<ControlCryptoConfig>,
    tx_seq: &mut u32,
) -> Option<Vec<u8>> {
    let mut plaintext = Vec::with_capacity(4 + payload.len());
    plaintext.extend_from_slice(&ptype.to_le_bytes());
    plaintext.extend_from_slice(&(payload.len() as u16).to_le_bytes());
    plaintext.extend_from_slice(payload);

    let Some(cfg) = crypto else {
        return Some(plaintext);
    };

    let seq = *tx_seq;
    *tx_seq = tx_seq.wrapping_add(1);

    let (tag, ct) = if cfg.enc_v2 {
        let mut iv = [0u8; 12];
        iv[0..4].copy_from_slice(&seq.to_le_bytes());
        iv[10] = b'H'; // Host originated
        iv[11] = b'C'; // Control stream
        aes_gcm_encrypt(&cfg.rikey, &iv, &plaintext).ok()?
    } else {
        let mut iv = [0u8; 16];
        iv[0] = seq as u8;
        aes_gcm_encrypt(&cfg.rikey, &iv, &plaintext).ok()?
    };

    let enc_len = (4 + 16 + ct.len()) as u16;
    let mut out = Vec::with_capacity(8 + 16 + ct.len());
    out.extend_from_slice(&PTYPE_ENCRYPTED_V2.to_le_bytes());
    out.extend_from_slice(&enc_len.to_le_bytes());
    out.extend_from_slice(&seq.to_le_bytes());
    out.extend_from_slice(&tag);
    out.extend_from_slice(&ct);
    Some(out)
}

fn handle_incoming_control_packet(
    channel_id: u8,
    data: &[u8],
    crypto: Option<ControlCryptoConfig>,
    mouse_btn_mask: &mut u8,
    logged_inputs: &mut u32,
    input_tx: &Sender<Vec<InputEvent>>,
    signal_tx: &Sender<ControlSignal>,
) {
    if data.len() < 4 {
        return;
    }
    let header_type = u16::from_le_bytes([data[0], data[1]]);

    let owned_plain: Vec<u8>;
    let inner: &[u8] = if header_type == PTYPE_ENCRYPTED_V2 {
        let Some(cfg) = crypto else {
            return;
        };
        if data.len() < 8 + 16 + 4 {
            return;
        }
        let seq = u32::from_le_bytes(data[4..8].try_into().unwrap());
        let tag: [u8; 16] = data[8..24].try_into().unwrap();
        let ct = &data[24..];

        let dec_res = if cfg.enc_v2 {
            let mut iv = [0u8; 12];
            iv[0..4].copy_from_slice(&seq.to_le_bytes());
            iv[10] = b'C'; // Client originated
            iv[11] = b'C'; // Control stream
            aes_gcm_decrypt(&cfg.rikey, &iv, &tag, ct)
        } else {
            let mut iv = [0u8; 16];
            iv[0] = seq as u8;
            aes_gcm_decrypt(&cfg.rikey, &iv, &tag, ct)
        };
        match dec_res {
            Ok(pt) => {
                owned_plain = pt;
                &owned_plain
            }
            Err(e) => {
                warn!(error = %e, seq, "failed decrypting Moonlight control packet");
                return;
            }
        }
    } else {
        data
    };

    if inner.len() < 4 {
        return;
    }
    let ptype = u16::from_le_bytes([inner[0], inner[1]]);
    let payload_len = u16::from_le_bytes([inner[2], inner[3]]) as usize;
    let payload = if inner.len() >= 4 + payload_len {
        &inner[4..4 + payload_len]
    } else {
        &inner[4..]
    };

    match ptype {
        PTYPE_INPUT_DATA => {
            let events = parse_moonlight_input(payload, mouse_btn_mask);
            if !events.is_empty() {
                if *logged_inputs < 8 {
                    *logged_inputs += 1;
                    info!(channel_id, ?events, "received Moonlight input event");
                }
                let _ = input_tx.send(events);
            }
        }
        PTYPE_REQUEST_IDR_FRAME | PTYPE_RFI_REQUEST => {
            debug!(ptype = format!("0x{ptype:04x}"), "Moonlight requested IDR/RFI");
            let _ = signal_tx.send(ControlSignal::IdrRequested);
        }
        PTYPE_FRAME_FEC_STATUS => {
            if payload.len() >= 10 {
                let frame_index = u32::from_be_bytes(payload[0..4].try_into().unwrap());
                let missing = u16::from_be_bytes(payload[8..10].try_into().unwrap()) as u32;
                if missing > 0 {
                    let _ = signal_tx.send(ControlSignal::FrameFecLoss {
                        frame_index,
                        missing_packets: missing,
                    });
                }
            }
        }
        PTYPE_START_B => {
            debug!("received Moonlight START_B");
        }
        PTYPE_PERIODIC_PING => {}
        _ => {
            debug!(ptype = format!("0x{ptype:04x}"), len = payload.len(), "ignoring unhandled Moonlight control packet");
        }
    }
}

fn parse_moonlight_input(payload: &[u8], mouse_btn_mask: &mut u8) -> Vec<InputEvent> {
    // NV_INPUT_HEADER: [size: u32 BE, magic: u32 LE]
    if payload.len() < 8 {
        return Vec::new();
    }
    let magic = u32::from_le_bytes(payload[4..8].try_into().unwrap());
    let body = &payload[8..];

    match magic {
        MOUSE_MOVE_REL_MAGIC => {
            if body.len() < 4 {
                return Vec::new();
            }
            let dx = i16::from_be_bytes([body[0], body[1]]) as i32;
            let dy = i16::from_be_bytes([body[2], body[3]]) as i32;
            vec![InputEvent::MouseMoveRelative { dx, dy }]
        }
        MOUSE_MOVE_ABS_MAGIC => {
            if body.len() < 10 {
                return Vec::new();
            }
            let x = i16::from_be_bytes([body[0], body[1]]).max(0) as u32;
            let y = i16::from_be_bytes([body[2], body[3]]).max(0) as u32;
            let width = i16::from_be_bytes([body[6], body[7]]).max(1) as u32;
            let height = i16::from_be_bytes([body[8], body[9]]).max(1) as u32;
            let x_norm = ((x * 65535) / width).min(65535) as u16;
            let y_norm = ((y * 65535) / height).min(65535) as u16;
            vec![InputEvent::MouseMoveAbsolute { x_norm, y_norm }]
        }
        SS_TOUCH_MAGIC => {
            // SS_TOUCH_PACKET after NV_INPUT_HEADER (Input.h):
            // [0] eventType (1=DOWN, 2=UP, 3=MOVE, 4=CANCEL), [1] zero, [2..4] rotation,
            // [4..8] pointerId, [8..12] x (f32 LE 0..1), [12..16] y (f32 LE 0..1)
            if body.len() < 16 {
                return Vec::new();
            }
            let event_type = body[0];
            let x_f = f32::from_le_bytes(body[8..12].try_into().unwrap()).clamp(0.0, 1.0);
            let y_f = f32::from_le_bytes(body[12..16].try_into().unwrap()).clamp(0.0, 1.0);
            let x_norm = (x_f * 65535.0).round() as u16;
            let y_norm = (y_f * 65535.0).round() as u16;
            let mut out = vec![InputEvent::MouseMoveAbsolute { x_norm, y_norm }];
            match event_type {
                1 => {
                    // DOWN -> left button pressed
                    *mouse_btn_mask |= 1;
                    out.push(InputEvent::MouseButton {
                        button_mask: *mouse_btn_mask,
                        changed_button: 0,
                        pressed: true,
                    });
                }
                2 | 4 => {
                    // UP / CANCEL -> left button released
                    *mouse_btn_mask &= !1;
                    out.push(InputEvent::MouseButton {
                        button_mask: *mouse_btn_mask,
                        changed_button: 0,
                        pressed: false,
                    });
                }
                _ => {}
            }
            out
        }
        MOUSE_BUTTON_DOWN_MAGIC | MOUSE_BUTTON_UP_MAGIC => {
            if body.is_empty() {
                return Vec::new();
            }
            let pressed = magic == MOUSE_BUTTON_DOWN_MAGIC;
            // Moonlight buttons: 1=left, 2=middle, 3=right, 4=x1(side), 5=x2(extra)
            let changed_button: u8 = match body[0] {
                1 => 0, // left
                3 => 1, // right
                2 => 2, // middle
                4 => 3, // side
                5 => 4, // extra
                _ => return Vec::new(),
            };
            if pressed {
                *mouse_btn_mask |= 1 << changed_button;
            } else {
                *mouse_btn_mask &= !(1 << changed_button);
            }
            vec![InputEvent::MouseButton {
                button_mask: *mouse_btn_mask,
                changed_button,
                pressed,
            }]
        }
        SCROLL_MAGIC => {
            if body.len() < 2 {
                return Vec::new();
            }
            let delta_y = i16::from_be_bytes([body[0], body[1]]);
            vec![InputEvent::MouseWheel {
                delta_x: 0,
                delta_y,
            }]
        }
        SS_HSCROLL_MAGIC => {
            if body.len() < 2 {
                return Vec::new();
            }
            let delta_x = i16::from_be_bytes([body[0], body[1]]);
            vec![InputEvent::MouseWheel {
                delta_x,
                delta_y: 0,
            }]
        }
        KEY_DOWN_EVENT_MAGIC | KEY_UP_EVENT_MAGIC => {
            // NV_KEYBOARD_PACKET: flags(1), keyCode(2 LE), modifiers(1), zero2(2)
            if body.len() < 4 {
                return Vec::new();
            }
            let vk = u16::from_le_bytes([body[1], body[2]]);
            let mods_raw = body[3];
            let mut modifiers = KeyModifiers::empty();
            if (mods_raw & 0x01) != 0 {
                modifiers |= KeyModifiers::LEFT_SHIFT;
            }
            if (mods_raw & 0x02) != 0 {
                modifiers |= KeyModifiers::LEFT_CTRL;
            }
            if (mods_raw & 0x04) != 0 {
                modifiers |= KeyModifiers::LEFT_ALT;
            }
            if (mods_raw & 0x08) != 0 {
                modifiers |= KeyModifiers::LEFT_META;
            }
            let Some(evdev_code) = vk_to_evdev(vk) else {
                return Vec::new();
            };
            vec![InputEvent::Key {
                evdev_code,
                pressed: magic == KEY_DOWN_EVENT_MAGIC,
                modifiers,
            }]
        }
        MULTI_CONTROLLER_MAGIC => {
            // NV_MULTI_CONTROLLER_PACKET after NV_INPUT_HEADER:
            // [0..2] headerB, [2..4] controllerNumber(LE), [4..6] activeGamepadMask(LE),
            // [6..8] midB, [8..10] buttonFlags(LE), [10] leftTrigger, [11] rightTrigger,
            // [12..14] leftStickX(LE), [14..16] leftStickY(LE),
            // [16..18] rightStickX(LE), [18..20] rightStickY(LE)
            if body.len() < 20 {
                return Vec::new();
            }
            let controller_num = u16::from_le_bytes([body[2], body[3]]) as u8;
            let raw_btns = u16::from_le_bytes([body[8], body[9]]);
            let left_trigger = body[10];
            let right_trigger = body[11];
            let left_stick_x = i16::from_le_bytes([body[12], body[13]]);
            // Moonlight sends Y+ = Up (XInput convention), Linux evdev xpad uses Y+ = Down!
            let left_stick_y = i16::from_le_bytes([body[14], body[15]]).saturating_neg();
            let right_stick_x = i16::from_le_bytes([body[16], body[17]]);
            let right_stick_y = i16::from_le_bytes([body[18], body[19]]).saturating_neg();

            // Moonlight button flags match XInput bit layout directly (identical to GamepadButtons!)
            let buttons = GamepadButtons::from_bits_truncate(raw_btns);
            vec![InputEvent::Gamepad(GamepadState {
                gamepad_id: controller_num,
                buttons,
                left_trigger,
                right_trigger,
                left_stick_x,
                left_stick_y,
                right_stick_x,
                right_stick_y,
            })]
        }
        UTF8_TEXT_EVENT_MAGIC => {
            // SS_TEXT_PACKET: raw UTF-8 bytes (possibly NUL-terminated) from mobile/soft keyboards.
            let text = String::from_utf8_lossy(body);
            let mut out = Vec::new();
            for ch in text.trim_end_matches('\0').chars() {
                if let Some((evdev_code, shift)) = ascii_char_to_evdev(ch) {
                    if shift {
                        out.push(InputEvent::Key {
                            evdev_code: 42, // KEY_LEFTSHIFT
                            pressed: true,
                            modifiers: KeyModifiers::LEFT_SHIFT,
                        });
                    }
                    let mods = if shift {
                        KeyModifiers::LEFT_SHIFT
                    } else {
                        KeyModifiers::empty()
                    };
                    out.push(InputEvent::Key {
                        evdev_code,
                        pressed: true,
                        modifiers: mods,
                    });
                    out.push(InputEvent::Key {
                        evdev_code,
                        pressed: false,
                        modifiers: mods,
                    });
                    if shift {
                        out.push(InputEvent::Key {
                            evdev_code: 42,
                            pressed: false,
                            modifiers: KeyModifiers::empty(),
                        });
                    }
                }
            }
            out
        }
        ENABLE_HAPTICS_MAGIC | SS_CONTROLLER_ARRIVAL_MAGIC | SS_CONTROLLER_BATTERY_MAGIC => {
            // Harmless capability/metadata notifications sent on stream start.
            Vec::new()
        }
        other => {
            warn!(magic = format!("0x{other:08x}"), len = body.len(), "unrecognized Moonlight input packet magic");
            Vec::new()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_pkt(magic: u32, body: &[u8]) -> Vec<u8> {
        let mut v = Vec::with_capacity(8 + body.len());
        v.extend_from_slice(&((4 + body.len()) as u32).to_be_bytes());
        v.extend_from_slice(&magic.to_le_bytes());
        v.extend_from_slice(body);
        v
    }

    #[test]
    fn parses_keyboard_mouse_scroll_and_utf8_text() {
        let mut mask = 0u8;

        // Key down 'W' (0x8057)
        let kd = make_pkt(KEY_DOWN_EVENT_MAGIC, &[0, 0x57, 0x80, 0x01, 0, 0]);
        let evs = parse_moonlight_input(&kd, &mut mask);
        assert_eq!(
            evs,
            vec![InputEvent::Key {
                evdev_code: 17,
                pressed: true,
                modifiers: KeyModifiers::LEFT_SHIFT,
            }]
        );

        // Mouse button left down + right down
        let mb_l = make_pkt(MOUSE_BUTTON_DOWN_MAGIC, &[1]);
        let evs = parse_moonlight_input(&mb_l, &mut mask);
        assert_eq!(mask, 0b0000_0001);
        assert_eq!(
            evs,
            vec![InputEvent::MouseButton {
                button_mask: 0b0000_0001,
                changed_button: 0,
                pressed: true,
            }]
        );

        // Vertical scroll up (+120)
        let sc = make_pkt(SCROLL_MAGIC, &120i16.to_be_bytes());
        assert_eq!(
            parse_moonlight_input(&sc, &mut mask),
            vec![InputEvent::MouseWheel {
                delta_x: 0,
                delta_y: 120,
            }]
        );

        // UTF-8 text "Hi" -> Shift+H, i
        let txt = make_pkt(UTF8_TEXT_EVENT_MAGIC, b"Hi\0");
        let evs = parse_moonlight_input(&txt, &mut mask);
        assert_eq!(evs.len(), 6);
        assert!(matches!(evs[0], InputEvent::Key { evdev_code: 42, pressed: true, .. }));
        assert!(matches!(evs[1], InputEvent::Key { evdev_code: 35, pressed: true, .. }));
        assert!(matches!(evs[4], InputEvent::Key { evdev_code: 23, pressed: true, .. }));
    }

    #[test]
    fn parses_multi_controller_packet_with_digital_triggers() {
        let mut mouse_mask = 0u8;
        let mut body = [0u8; 20];
        body[2..4].copy_from_slice(&0u16.to_le_bytes()); // controllerNumber
        body[4..6].copy_from_slice(&1u16.to_le_bytes()); // activeGamepadMask
        body[8..10].copy_from_slice(&((1u16 << 13) | (1 << 11)).to_le_bytes()); // B + unknown extension bit
        body[10] = 0;
        body[11] = 255;
        body[12..14].copy_from_slice(&1234i16.to_le_bytes());
        body[14..16].copy_from_slice(&(-2345i16).to_le_bytes());
        body[16..18].copy_from_slice(&(-32768i16).to_le_bytes());
        body[18..20].copy_from_slice(&32767i16.to_le_bytes());

        assert_eq!(
            parse_moonlight_input(&make_pkt(MULTI_CONTROLLER_MAGIC, &body), &mut mouse_mask),
            vec![InputEvent::Gamepad(GamepadState {
                gamepad_id: 0,
                buttons: GamepadButtons::B,
                left_trigger: 0,
                right_trigger: 255,
                left_stick_x: 1234,
                left_stick_y: 2345,
                right_stick_x: -32768,
                right_stick_y: -32767,
            })]
        );
    }
}
