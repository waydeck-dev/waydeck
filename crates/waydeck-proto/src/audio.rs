use crate::{Channel, HeaderFlags, PacketHeader, ProtoError, Result, COMMON_HEADER_LEN};

pub const AUDIO_HEADER_LEN: usize = 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioPacketHeader {
    pub sample_idx: u64,
    pub pts_us: u64,
    pub channels: u8,
    pub flags: u8,
    pub frame_samples: u16,
}

impl AudioPacketHeader {
    pub fn encode(&self, out: &mut [u8]) -> Result<()> {
        if out.len() < AUDIO_HEADER_LEN {
            return Err(ProtoError::BufferTooShort {
                expected: AUDIO_HEADER_LEN,
                actual: out.len(),
            });
        }
        out[0..8].copy_from_slice(&self.sample_idx.to_be_bytes());
        out[8..16].copy_from_slice(&self.pts_us.to_be_bytes());
        out[16] = self.channels;
        out[17] = self.flags;
        out[18..20].copy_from_slice(&self.frame_samples.to_be_bytes());
        Ok(())
    }

    pub fn decode(buf: &[u8]) -> Result<Self> {
        if buf.len() < AUDIO_HEADER_LEN {
            return Err(ProtoError::BufferTooShort {
                expected: AUDIO_HEADER_LEN,
                actual: buf.len(),
            });
        }
        Ok(Self {
            sample_idx: u64::from_be_bytes(buf[0..8].try_into().unwrap()),
            pts_us: u64::from_be_bytes(buf[8..16].try_into().unwrap()),
            channels: buf[16],
            flags: buf[17],
            frame_samples: u16::from_be_bytes(buf[18..20].try_into().unwrap()),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioPacket {
    pub common: PacketHeader,
    pub audio: AudioPacketHeader,
    pub opus_payload: Vec<u8>,
}

impl AudioPacket {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        session_id: u16,
        seq: u32,
        sender_ts_us: u64,
        sample_idx: u64,
        pts_us: u64,
        channels: u8,
        frame_samples: u16,
        opus_payload: Vec<u8>,
    ) -> Self {
        Self {
            common: PacketHeader::new(
                Channel::Audio,
                HeaderFlags::empty(),
                session_id,
                seq,
                sender_ts_us,
            ),
            audio: AudioPacketHeader {
                sample_idx,
                pts_us,
                channels,
                flags: 0,
                frame_samples,
            },
            opus_payload,
        }
    }

    pub fn encode_to_vec(&self) -> Vec<u8> {
        let mut out = vec![0u8; COMMON_HEADER_LEN + AUDIO_HEADER_LEN + self.opus_payload.len()];
        self.common.encode(&mut out[..COMMON_HEADER_LEN]).unwrap();
        self.audio
            .encode(&mut out[COMMON_HEADER_LEN..COMMON_HEADER_LEN + AUDIO_HEADER_LEN])
            .unwrap();
        out[COMMON_HEADER_LEN + AUDIO_HEADER_LEN..].copy_from_slice(&self.opus_payload);
        out
    }

    pub fn decode(buf: &[u8]) -> Result<Self> {
        let common = PacketHeader::decode(buf)?;
        if common.channel != Channel::Audio {
            return Err(ProtoError::InvalidValue("expected audio channel"));
        }
        let audio = AudioPacketHeader::decode(&buf[COMMON_HEADER_LEN..])?;
        Ok(Self {
            common,
            audio,
            opus_payload: buf[COMMON_HEADER_LEN + AUDIO_HEADER_LEN..].to_vec(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audio_packet_roundtrip() {
        let pkt = AudioPacket::new(9, 123, 555_000, 48_000, 554_900, 2, 240, vec![1, 2, 3, 4, 5]);
        let bytes = pkt.encode_to_vec();
        let decoded = AudioPacket::decode(&bytes).unwrap();
        assert_eq!(decoded, pkt);
    }
}
