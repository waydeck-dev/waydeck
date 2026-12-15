use bitflags::bitflags;

use crate::{ProtoError, Result};

pub const PROTOCOL_VERSION: u8 = 1;
pub const COMMON_HEADER_LEN: usize = 12;

/// The 4 multiplexed UDP channels defined in `docs/protocol-and-pll.md`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum Channel {
    /// Channel 0: Session handshake, ACKed control, 4-timestamp clock sync, VSync phase feedback.
    Control = 0,
    /// Channel 1: Fragmented Annex-B video slices + adaptive FEC parity packets.
    Video = 1,
    /// Channel 2: Low-latency 2.5ms / 5ms Opus CBR audio frames.
    Audio = 2,
    /// Channel 3: High-frequency idempotent keyboard/mouse/Xbox input + reverse haptic rumble.
    Input = 3,
}

impl Channel {
    pub fn from_u8(v: u8) -> Result<Self> {
        match v {
            0 => Ok(Self::Control),
            1 => Ok(Self::Video),
            2 => Ok(Self::Audio),
            3 => Ok(Self::Input),
            other => Err(ProtoError::UnknownChannel(other)),
        }
    }
}

bitflags! {
    /// 8-bit common packet flags.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
    pub struct HeaderFlags: u8 {
        /// Receiver should reply with ControlAck for this sequence number (Channel 0).
        const ACK_REQUIRED     = 1 << 0;
        /// Packet is itself an acknowledgement.
        const IS_ACK           = 1 << 1;
        /// Packet carries FEC parity payload (Channel 1).
        const IS_FEC           = 1 << 2;
        /// Frame is an IDR keyframe (Channel 1).
        const IS_KEYFRAME      = 1 << 3;
        /// Frame uses progressive Intra-Refresh (Channel 1).
        const IS_INTRA_REFRESH = 1 << 4;
        /// Last data slice of the video frame (Channel 1).
        const END_OF_FRAME     = 1 << 5;
        /// Reverse direction feedback (e.g. Server -> Client haptic rumble on Channel 3).
        const REVERSE_FEEDBACK = 1 << 6;
        /// Payload is encrypted (reserved for future AEAD mode).
        const ENCRYPTED        = 1 << 7;
    }
}

/// 12-byte unified Waydeck UDP packet header (network / big-endian byte order).
///
/// ```text
///  0                   1                   2                   3
///  0 1 2 3 4 5 6 7 8 9 0 1 2 3 4 5 6 7 8 9 0 1 2 3 4 5 6 7 8 9 0 1
/// +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
/// | Ver(4)|Ch(4)  |  Flags (8)    |          Session ID           |
/// +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
/// |                        Sequence Number                        |
/// +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
/// |                     Sender Timestamp (us, low32)              |
/// +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PacketHeader {
    pub version: u8,
    pub channel: Channel,
    pub flags: HeaderFlags,
    pub session_id: u16,
    pub seq: u32,
    pub sender_ts_us_low32: u32,
}

impl PacketHeader {
    pub fn new(
        channel: Channel,
        flags: HeaderFlags,
        session_id: u16,
        seq: u32,
        sender_ts_us: u64,
    ) -> Self {
        Self {
            version: PROTOCOL_VERSION,
            channel,
            flags,
            session_id,
            seq,
            sender_ts_us_low32: sender_ts_us as u32,
        }
    }

    pub fn encode(&self, out: &mut [u8]) -> Result<()> {
        if out.len() < COMMON_HEADER_LEN {
            return Err(ProtoError::BufferTooShort {
                expected: COMMON_HEADER_LEN,
                actual: out.len(),
            });
        }
        out[0] = ((self.version & 0x0F) << 4) | ((self.channel as u8) & 0x0F);
        out[1] = self.flags.bits();
        out[2..4].copy_from_slice(&self.session_id.to_be_bytes());
        out[4..8].copy_from_slice(&self.seq.to_be_bytes());
        out[8..12].copy_from_slice(&self.sender_ts_us_low32.to_be_bytes());
        Ok(())
    }

    pub fn encode_vec(&self, out: &mut Vec<u8>) {
        let start = out.len();
        out.resize(start + COMMON_HEADER_LEN, 0);
        self.encode(&mut out[start..])
            .expect("resized buffer has COMMON_HEADER_LEN bytes");
    }

    pub fn decode(buf: &[u8]) -> Result<Self> {
        if buf.len() < COMMON_HEADER_LEN {
            return Err(ProtoError::BufferTooShort {
                expected: COMMON_HEADER_LEN,
                actual: buf.len(),
            });
        }
        let ver = (buf[0] >> 4) & 0x0F;
        if ver != PROTOCOL_VERSION {
            return Err(ProtoError::UnsupportedVersion(ver));
        }
        let ch = Channel::from_u8(buf[0] & 0x0F)?;
        let flags = HeaderFlags::from_bits_retain(buf[1]);
        let session_id = u16::from_be_bytes([buf[2], buf[3]]);
        let seq = u32::from_be_bytes([buf[4], buf[5], buf[6], buf[7]]);
        let sender_ts_us_low32 = u32::from_be_bytes([buf[8], buf[9], buf[10], buf[11]]);
        Ok(Self {
            version: ver,
            channel: ch,
            flags,
            session_id,
            seq,
            sender_ts_us_low32,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_roundtrip_bit_layout() {
        let hdr = PacketHeader::new(
            Channel::Video,
            HeaderFlags::IS_KEYFRAME | HeaderFlags::END_OF_FRAME,
            0x1234,
            0xDEAD_BEEF,
            0x0000_0001_CAFE_BABE,
        );
        let mut buf = [0u8; COMMON_HEADER_LEN];
        hdr.encode(&mut buf).unwrap();
        assert_eq!(buf[0], 0x11); // ver=1, ch=1
        assert_eq!(buf[1], (HeaderFlags::IS_KEYFRAME | HeaderFlags::END_OF_FRAME).bits());
        assert_eq!(&buf[2..4], &[0x12, 0x34]);
        assert_eq!(&buf[4..8], &[0xDE, 0xAD, 0xBE, 0xEF]);
        assert_eq!(&buf[8..12], &[0xCA, 0xFE, 0xBA, 0xBE]);

        let decoded = PacketHeader::decode(&buf).unwrap();
        assert_eq!(decoded, hdr);
    }

    #[test]
    fn header_rejects_bad_version_and_channel() {
        let mut buf = [0u8; COMMON_HEADER_LEN];
        buf[0] = 0x20; // version 2
        assert!(matches!(
            PacketHeader::decode(&buf),
            Err(ProtoError::UnsupportedVersion(2))
        ));
        buf[0] = 0x17; // version 1, channel 7
        assert!(matches!(
            PacketHeader::decode(&buf),
            Err(ProtoError::UnknownChannel(7))
        ));
    }
}
