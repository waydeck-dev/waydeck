use bitflags::bitflags;

use crate::{Channel, HeaderFlags, PacketHeader, ProtoError, Result, COMMON_HEADER_LEN};

bitflags! {
    /// Standard Xbox 360 digital button bitmap (XInput / xpad layout).
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
    pub struct GamepadButtons: u16 {
        const DPAD_UP     = 1 << 0;
        const DPAD_DOWN   = 1 << 1;
        const DPAD_LEFT   = 1 << 2;
        const DPAD_RIGHT  = 1 << 3;
        const START       = 1 << 4;
        const BACK        = 1 << 5;
        const LEFT_THUMB  = 1 << 6;
        const RIGHT_THUMB = 1 << 7;
        const LEFT_BUMPER = 1 << 8;
        const RIGHT_BUMPER= 1 << 9;
        const GUIDE       = 1 << 10;
        const A           = 1 << 12;
        const B           = 1 << 13;
        const X           = 1 << 14;
        const Y           = 1 << 15;
    }
}

bitflags! {
    /// Idempotent modifier key bitmap accompanying key events.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
    pub struct KeyModifiers: u16 {
        const LEFT_SHIFT  = 1 << 0;
        const RIGHT_SHIFT = 1 << 1;
        const LEFT_CTRL   = 1 << 2;
        const RIGHT_CTRL  = 1 << 3;
        const LEFT_ALT    = 1 << 4;
        const RIGHT_ALT   = 1 << 5;
        const LEFT_META   = 1 << 6;
        const RIGHT_META  = 1 << 7;
        const CAPS_LOCK   = 1 << 8;
        const NUM_LOCK    = 1 << 9;
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct GamepadState {
    pub gamepad_id: u8,
    pub buttons: GamepadButtons,
    pub left_trigger: u8,
    pub right_trigger: u8,
    pub left_stick_x: i16,
    pub left_stick_y: i16,
    pub right_stick_x: i16,
    pub right_stick_y: i16,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputEvent {
    MouseMoveRelative {
        dx: i32,
        dy: i32,
    },
    MouseMoveAbsolute {
        /// Normalized 0..=65535 across stream width/height.
        x_norm: u16,
        y_norm: u16,
    },
    MouseButton {
        /// Idempotent bitmap of currently pressed mouse buttons (bit 0=left, 1=right, 2=middle, 3=side, 4=extra).
        button_mask: u8,
        /// Button index that triggered this transition.
        changed_button: u8,
        pressed: bool,
    },
    MouseWheel {
        /// High-resolution scroll deltas (120 = 1 detent, standard Wayland/Windows/macOS convention).
        delta_x: i16,
        delta_y: i16,
    },
    Key {
        /// Linux evdev scancode (e.g. KEY_W = 17, KEY_ESC = 1).
        evdev_code: u16,
        pressed: bool,
        modifiers: KeyModifiers,
    },
    Gamepad(GamepadState),
    /// Release all latched keys, buttons, and axes (sent on focus loss or capture escape).
    ResetAll,
}

const EV_MOUSE_REL: u8 = 1;
const EV_MOUSE_ABS: u8 = 2;
const EV_MOUSE_BTN: u8 = 3;
const EV_MOUSE_WHEEL: u8 = 4;
const EV_KEY: u8 = 5;
const EV_GAMEPAD: u8 = 6;
const EV_RESET_ALL: u8 = 7;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InputPacket {
    pub common: PacketHeader,
    pub input_seq: u32,
    pub client_ts_us: u64,
    pub events: Vec<InputEvent>,
}

impl InputPacket {
    pub fn new(
        session_id: u16,
        seq: u32,
        input_seq: u32,
        client_ts_us: u64,
        events: Vec<InputEvent>,
    ) -> Self {
        Self {
            common: PacketHeader::new(
                Channel::Input,
                HeaderFlags::empty(),
                session_id,
                seq,
                client_ts_us,
            ),
            input_seq,
            client_ts_us,
            events,
        }
    }

    pub fn encode_to_vec(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(COMMON_HEADER_LEN + 13 + self.events.len() * 14);
        self.common.encode_vec(&mut out);
        out.extend_from_slice(&self.input_seq.to_be_bytes());
        out.extend_from_slice(&self.client_ts_us.to_be_bytes());
        let count = self.events.len().min(255) as u8;
        out.push(count);
        for ev in self.events.iter().take(count as usize) {
            match *ev {
                InputEvent::MouseMoveRelative { dx, dy } => {
                    out.push(EV_MOUSE_REL);
                    out.extend_from_slice(&dx.to_be_bytes());
                    out.extend_from_slice(&dy.to_be_bytes());
                }
                InputEvent::MouseMoveAbsolute { x_norm, y_norm } => {
                    out.push(EV_MOUSE_ABS);
                    out.extend_from_slice(&x_norm.to_be_bytes());
                    out.extend_from_slice(&y_norm.to_be_bytes());
                }
                InputEvent::MouseButton {
                    button_mask,
                    changed_button,
                    pressed,
                } => {
                    out.push(EV_MOUSE_BTN);
                    out.push(button_mask);
                    out.push(changed_button);
                    out.push(u8::from(pressed));
                }
                InputEvent::MouseWheel { delta_x, delta_y } => {
                    out.push(EV_MOUSE_WHEEL);
                    out.extend_from_slice(&delta_x.to_be_bytes());
                    out.extend_from_slice(&delta_y.to_be_bytes());
                }
                InputEvent::Key {
                    evdev_code,
                    pressed,
                    modifiers,
                } => {
                    out.push(EV_KEY);
                    out.extend_from_slice(&evdev_code.to_be_bytes());
                    out.push(u8::from(pressed));
                    out.extend_from_slice(&modifiers.bits().to_be_bytes());
                }
                InputEvent::Gamepad(g) => {
                    out.push(EV_GAMEPAD);
                    out.push(g.gamepad_id);
                    out.extend_from_slice(&g.buttons.bits().to_be_bytes());
                    out.push(g.left_trigger);
                    out.push(g.right_trigger);
                    out.extend_from_slice(&g.left_stick_x.to_be_bytes());
                    out.extend_from_slice(&g.left_stick_y.to_be_bytes());
                    out.extend_from_slice(&g.right_stick_x.to_be_bytes());
                    out.extend_from_slice(&g.right_stick_y.to_be_bytes());
                }
                InputEvent::ResetAll => {
                    out.push(EV_RESET_ALL);
                }
            }
        }
        out
    }

    pub fn decode(buf: &[u8]) -> Result<Self> {
        let common = PacketHeader::decode(buf)?;
        if common.channel != Channel::Input {
            return Err(ProtoError::InvalidValue("expected input channel"));
        }
        if common.flags.contains(HeaderFlags::REVERSE_FEEDBACK) {
            return Err(ProtoError::InvalidValue("packet is reverse haptic feedback"));
        }
        let body = &buf[COMMON_HEADER_LEN..];
        if body.len() < 13 {
            return Err(ProtoError::BufferTooShort {
                expected: COMMON_HEADER_LEN + 13,
                actual: buf.len(),
            });
        }
        let input_seq = u32::from_be_bytes(body[0..4].try_into().unwrap());
        let client_ts_us = u64::from_be_bytes(body[4..12].try_into().unwrap());
        let count = body[12] as usize;
        let mut pos = 13usize;
        let mut events = Vec::with_capacity(count);

        let need = |body: &[u8], pos: usize, n: usize| -> Result<()> {
            if pos + n > body.len() {
                Err(ProtoError::BufferTooShort {
                    expected: COMMON_HEADER_LEN + pos + n,
                    actual: COMMON_HEADER_LEN + body.len(),
                })
            } else {
                Ok(())
            }
        };

        for _ in 0..count {
            need(body, pos, 1)?;
            let tag = body[pos];
            pos += 1;
            match tag {
                EV_MOUSE_REL => {
                    need(body, pos, 8)?;
                    let dx = i32::from_be_bytes(body[pos..pos + 4].try_into().unwrap());
                    let dy = i32::from_be_bytes(body[pos + 4..pos + 8].try_into().unwrap());
                    pos += 8;
                    events.push(InputEvent::MouseMoveRelative { dx, dy });
                }
                EV_MOUSE_ABS => {
                    need(body, pos, 4)?;
                    let x_norm = u16::from_be_bytes(body[pos..pos + 2].try_into().unwrap());
                    let y_norm = u16::from_be_bytes(body[pos + 2..pos + 4].try_into().unwrap());
                    pos += 4;
                    events.push(InputEvent::MouseMoveAbsolute { x_norm, y_norm });
                }
                EV_MOUSE_BTN => {
                    need(body, pos, 3)?;
                    let button_mask = body[pos];
                    let changed_button = body[pos + 1];
                    let pressed = body[pos + 2] != 0;
                    pos += 3;
                    events.push(InputEvent::MouseButton {
                        button_mask,
                        changed_button,
                        pressed,
                    });
                }
                EV_MOUSE_WHEEL => {
                    need(body, pos, 4)?;
                    let delta_x = i16::from_be_bytes(body[pos..pos + 2].try_into().unwrap());
                    let delta_y = i16::from_be_bytes(body[pos + 2..pos + 4].try_into().unwrap());
                    pos += 4;
                    events.push(InputEvent::MouseWheel { delta_x, delta_y });
                }
                EV_KEY => {
                    need(body, pos, 5)?;
                    let evdev_code = u16::from_be_bytes(body[pos..pos + 2].try_into().unwrap());
                    let pressed = body[pos + 2] != 0;
                    let modifiers = KeyModifiers::from_bits_retain(u16::from_be_bytes(
                        body[pos + 3..pos + 5].try_into().unwrap(),
                    ));
                    pos += 5;
                    events.push(InputEvent::Key {
                        evdev_code,
                        pressed,
                        modifiers,
                    });
                }
                EV_GAMEPAD => {
                    need(body, pos, 13)?;
                    let g = GamepadState {
                        gamepad_id: body[pos],
                        buttons: GamepadButtons::from_bits_retain(u16::from_be_bytes(
                            body[pos + 1..pos + 3].try_into().unwrap(),
                        )),
                        left_trigger: body[pos + 3],
                        right_trigger: body[pos + 4],
                        left_stick_x: i16::from_be_bytes(body[pos + 5..pos + 7].try_into().unwrap()),
                        left_stick_y: i16::from_be_bytes(body[pos + 7..pos + 9].try_into().unwrap()),
                        right_stick_x: i16::from_be_bytes(
                            body[pos + 9..pos + 11].try_into().unwrap(),
                        ),
                        right_stick_y: i16::from_be_bytes(
                            body[pos + 11..pos + 13].try_into().unwrap(),
                        ),
                    };
                    pos += 13;
                    events.push(InputEvent::Gamepad(g));
                }
                EV_RESET_ALL => {
                    events.push(InputEvent::ResetAll);
                }
                other => return Err(ProtoError::UnknownTag(other)),
            }
        }

        Ok(Self {
            common,
            input_seq,
            client_ts_us,
            events,
        })
    }
}

/// Server -> Client Xbox controller rumble / haptic feedback on Channel 3 (`REVERSE_FEEDBACK`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HapticFeedback {
    pub gamepad_id: u8,
    pub low_freq_motor: u16,
    pub high_freq_motor: u16,
    pub duration_ms: u16,
}

impl HapticFeedback {
    pub fn encode_packet(&self, session_id: u16, seq: u32, sender_ts_us: u64) -> Vec<u8> {
        let mut out = Vec::with_capacity(COMMON_HEADER_LEN + 7);
        PacketHeader::new(
            Channel::Input,
            HeaderFlags::REVERSE_FEEDBACK,
            session_id,
            seq,
            sender_ts_us,
        )
        .encode_vec(&mut out);
        out.push(self.gamepad_id);
        out.extend_from_slice(&self.low_freq_motor.to_be_bytes());
        out.extend_from_slice(&self.high_freq_motor.to_be_bytes());
        out.extend_from_slice(&self.duration_ms.to_be_bytes());
        out
    }

    pub fn decode_packet(buf: &[u8]) -> Result<(PacketHeader, Self)> {
        let common = PacketHeader::decode(buf)?;
        if common.channel != Channel::Input || !common.flags.contains(HeaderFlags::REVERSE_FEEDBACK)
        {
            return Err(ProtoError::InvalidValue("expected reverse haptic packet"));
        }
        if buf.len() < COMMON_HEADER_LEN + 7 {
            return Err(ProtoError::BufferTooShort {
                expected: COMMON_HEADER_LEN + 7,
                actual: buf.len(),
            });
        }
        let b = &buf[COMMON_HEADER_LEN..];
        Ok((
            common,
            Self {
                gamepad_id: b[0],
                low_freq_motor: u16::from_be_bytes([b[1], b[2]]),
                high_freq_motor: u16::from_be_bytes([b[3], b[4]]),
                duration_ms: u16::from_be_bytes([b[5], b[6]]),
            },
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn input_packet_and_haptic_roundtrip() {
        let pkt = InputPacket::new(
            12,
            88,
            4096,
            9_999_123,
            vec![
                InputEvent::MouseMoveRelative { dx: -14, dy: 27 },
                InputEvent::MouseMoveAbsolute {
                    x_norm: 32768,
                    y_norm: 16384,
                },
                InputEvent::MouseButton {
                    button_mask: 0b0001,
                    changed_button: 0,
                    pressed: true,
                },
                InputEvent::MouseWheel {
                    delta_x: 0,
                    delta_y: -120,
                },
                InputEvent::Key {
                    evdev_code: 17,
                    pressed: true,
                    modifiers: KeyModifiers::LEFT_SHIFT,
                },
                InputEvent::Gamepad(GamepadState {
                    gamepad_id: 0,
                    buttons: GamepadButtons::A | GamepadButtons::RIGHT_BUMPER,
                    left_trigger: 120,
                    right_trigger: 255,
                    left_stick_x: -12345,
                    left_stick_y: 23456,
                    right_stick_x: 0,
                    right_stick_y: -32768,
                }),
                InputEvent::ResetAll,
            ],
        );

        let bytes = pkt.encode_to_vec();
        let decoded = InputPacket::decode(&bytes).unwrap();
        assert_eq!(decoded, pkt);

        let haptic = HapticFeedback {
            gamepad_id: 0,
            low_freq_motor: 45_000,
            high_freq_motor: 12_000,
            duration_ms: 250,
        };
        let h_bytes = haptic.encode_packet(12, 89, 10_000_000);
        let (_, h_dec) = HapticFeedback::decode_packet(&h_bytes).unwrap();
        assert_eq!(h_dec, haptic);
    }
}
