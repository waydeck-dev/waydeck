use std::collections::BTreeMap;

use bitflags::bitflags;

use crate::fec::{encode_fec_shards, reconstruct_data_shards};
use crate::{
    Channel, HeaderFlags, PacketHeader, ProtoError, Result, COMMON_HEADER_LEN,
    MAX_FEC_TOTAL_SHARDS,
};

/// Channel 1 video sub-header size in bytes:
/// frame_id(4) + slice_idx(2) + slice_count(2) + fec_k(2) + fec_m(2) +
/// frame_flags(2) + payload_len(2) + render_done_us(8) + encode_done_us(8) = 32 bytes.
pub const VIDEO_HEADER_LEN: usize = 32;

/// Extra 2 bytes prepended to each FEC-protected symbol carrying original data slice length
/// so that FEC recovery restores the exact byte length of the trailing shorter slice.
const FEC_LEN_PREFIX: usize = 2;

bitflags! {
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
    pub struct VideoFrameFlags: u16 {
        const KEYFRAME_IDR  = 1 << 0;
        const INTRA_REFRESH = 1 << 1;
        const LAST_SLICE    = 1 << 2;
        const BT601_FULL    = 1 << 3;
        const P010_10BIT    = 1 << 4;
        const CODEC_AV1     = 1 << 5;
        const CODEC_H264    = 1 << 6;
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VideoPacketHeader {
    pub frame_id: u32,
    /// `0..fec_k` for Annex-B data slices; `fec_k..fec_k+fec_m` for FEC parity packets.
    pub slice_idx: u16,
    pub slice_count: u16,
    pub fec_k: u16,
    pub fec_m: u16,
    pub frame_flags: VideoFrameFlags,
    /// Exact payload length in bytes (for data slices) or parity shard length (for FEC slices).
    pub payload_len: u16,
    /// Server monotonic clock when GPU render/Direct Scanout finished (us).
    pub render_done_us: u64,
    /// Server monotonic clock when hardware encode finished (us).
    pub encode_done_us: u64,
}

impl VideoPacketHeader {
    pub fn is_fec(&self) -> bool {
        self.slice_idx >= self.fec_k
    }

    pub fn encode(&self, out: &mut [u8]) -> Result<()> {
        if out.len() < VIDEO_HEADER_LEN {
            return Err(ProtoError::BufferTooShort {
                expected: VIDEO_HEADER_LEN,
                actual: out.len(),
            });
        }
        out[0..4].copy_from_slice(&self.frame_id.to_be_bytes());
        out[4..6].copy_from_slice(&self.slice_idx.to_be_bytes());
        out[6..8].copy_from_slice(&self.slice_count.to_be_bytes());
        out[8..10].copy_from_slice(&self.fec_k.to_be_bytes());
        out[10..12].copy_from_slice(&self.fec_m.to_be_bytes());
        out[12..14].copy_from_slice(&self.frame_flags.bits().to_be_bytes());
        out[14..16].copy_from_slice(&self.payload_len.to_be_bytes());
        out[16..24].copy_from_slice(&self.render_done_us.to_be_bytes());
        out[24..32].copy_from_slice(&self.encode_done_us.to_be_bytes());
        Ok(())
    }

    pub fn decode(buf: &[u8]) -> Result<Self> {
        if buf.len() < VIDEO_HEADER_LEN {
            return Err(ProtoError::BufferTooShort {
                expected: VIDEO_HEADER_LEN,
                actual: buf.len(),
            });
        }
        Ok(Self {
            frame_id: u32::from_be_bytes(buf[0..4].try_into().unwrap()),
            slice_idx: u16::from_be_bytes(buf[4..6].try_into().unwrap()),
            slice_count: u16::from_be_bytes(buf[6..8].try_into().unwrap()),
            fec_k: u16::from_be_bytes(buf[8..10].try_into().unwrap()),
            fec_m: u16::from_be_bytes(buf[10..12].try_into().unwrap()),
            frame_flags: VideoFrameFlags::from_bits_retain(u16::from_be_bytes(
                buf[12..14].try_into().unwrap(),
            )),
            payload_len: u16::from_be_bytes(buf[14..16].try_into().unwrap()),
            render_done_us: u64::from_be_bytes(buf[16..24].try_into().unwrap()),
            encode_done_us: u64::from_be_bytes(buf[24..32].try_into().unwrap()),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VideoPacket {
    pub common: PacketHeader,
    pub video: VideoPacketHeader,
    pub payload: Vec<u8>,
}

impl VideoPacket {
    pub fn encode_to_vec(&self) -> Vec<u8> {
        let mut out = vec![0u8; COMMON_HEADER_LEN + VIDEO_HEADER_LEN + self.payload.len()];
        self.common.encode(&mut out[..COMMON_HEADER_LEN]).unwrap();
        self.video
            .encode(&mut out[COMMON_HEADER_LEN..COMMON_HEADER_LEN + VIDEO_HEADER_LEN])
            .unwrap();
        out[COMMON_HEADER_LEN + VIDEO_HEADER_LEN..].copy_from_slice(&self.payload);
        out
    }

    pub fn decode(buf: &[u8]) -> Result<Self> {
        let common = PacketHeader::decode(buf)?;
        if common.channel != Channel::Video {
            return Err(ProtoError::InvalidValue("expected video channel"));
        }
        let video = VideoPacketHeader::decode(&buf[COMMON_HEADER_LEN..])?;
        let payload_start = COMMON_HEADER_LEN + VIDEO_HEADER_LEN;
        let payload_len = video.payload_len as usize;
        if buf.len() < payload_start + payload_len {
            return Err(ProtoError::BufferTooShort {
                expected: payload_start + payload_len,
                actual: buf.len(),
            });
        }
        Ok(Self {
            common,
            video,
            payload: buf[payload_start..payload_start + payload_len].to_vec(),
        })
    }
}

/// Fragment an Annex-B encoded frame into MTU-sized Channel 1 packets plus `fec_m` parity packets.
///
/// Automatically caps `fec_m` if `k + fec_m` would exceed `MAX_FEC_TOTAL_SHARDS` (255).
/// For very large IDR frames exceeding `255 - fec_m` slices at `mtu`, splits cleanly with `fec_m = 0`
/// only when `k >= 255` (which at 1350B payload is > 344 KB per single frame).
#[allow(clippy::too_many_arguments)]
pub fn fragment_video_frame(
    session_id: u16,
    seq_counter: &mut u32,
    frame_id: u32,
    annex_b: &[u8],
    frame_flags: VideoFrameFlags,
    render_done_us: u64,
    encode_done_us: u64,
    sender_ts_us: u64,
    mtu: u16,
    requested_fec_m: u16,
) -> Result<Vec<Vec<u8>>> {
    if annex_b.is_empty() {
        return Err(ProtoError::InvalidValue("empty video frame"));
    }
    let overhead = COMMON_HEADER_LEN + VIDEO_HEADER_LEN + FEC_LEN_PREFIX;
    if (mtu as usize) <= overhead + 16 {
        return Err(ProtoError::InvalidValue("MTU too small for video framing"));
    }
    let max_slice_payload = (mtu as usize) - overhead;
    let slice_count = annex_b.len().div_ceil(max_slice_payload);
    if slice_count > u16::MAX as usize {
        return Err(ProtoError::InvalidValue("video frame exceeds max slice count"));
    }

    // GF(2^8) FEC covers up to 255 total shards; clamp fec_m cleanly if a huge IDR exceeds that.
    let fec_m = if slice_count < MAX_FEC_TOTAL_SHARDS {
        (requested_fec_m as usize).min(MAX_FEC_TOTAL_SHARDS - slice_count)
    } else {
        0
    };

    let fec_k = slice_count;
    let max_actual_slice_len = annex_b.len().min(max_slice_payload);
    let fec_shard_len = FEC_LEN_PREFIX + max_actual_slice_len;

    // Build padded FEC input shards only if FEC is active.
    let mut padded_data_shards: Vec<Vec<u8>> = if fec_m > 0 {
        Vec::with_capacity(fec_k)
    } else {
        Vec::new()
    };

    let mut packets = Vec::with_capacity(fec_k + fec_m);

    for (idx, chunk) in annex_b.chunks(max_slice_payload).enumerate() {
        let is_last = idx + 1 == fec_k;
        let mut hflags = HeaderFlags::empty();
        if frame_flags.contains(VideoFrameFlags::KEYFRAME_IDR) {
            hflags |= HeaderFlags::IS_KEYFRAME;
        }
        if frame_flags.contains(VideoFrameFlags::INTRA_REFRESH) {
            hflags |= HeaderFlags::IS_INTRA_REFRESH;
        }
        if is_last {
            hflags |= HeaderFlags::END_OF_FRAME;
        }
        let mut vflags = frame_flags;
        if is_last {
            vflags |= VideoFrameFlags::LAST_SLICE;
        } else {
            vflags.remove(VideoFrameFlags::LAST_SLICE);
        }

        let seq = *seq_counter;
        *seq_counter = seq_counter.wrapping_add(1);

        let common = PacketHeader::new(Channel::Video, hflags, session_id, seq, sender_ts_us);
        let video = VideoPacketHeader {
            frame_id,
            slice_idx: idx as u16,
            slice_count: fec_k as u16,
            fec_k: fec_k as u16,
            fec_m: fec_m as u16,
            frame_flags: vflags,
            payload_len: chunk.len() as u16,
            render_done_us,
            encode_done_us,
        };

        let mut buf = vec![0u8; COMMON_HEADER_LEN + VIDEO_HEADER_LEN + chunk.len()];
        common.encode(&mut buf[..COMMON_HEADER_LEN])?;
        video.encode(&mut buf[COMMON_HEADER_LEN..COMMON_HEADER_LEN + VIDEO_HEADER_LEN])?;
        buf[COMMON_HEADER_LEN + VIDEO_HEADER_LEN..].copy_from_slice(chunk);
        packets.push(buf);

        if fec_m > 0 {
            let mut shard = vec![0u8; fec_shard_len];
            shard[0..2].copy_from_slice(&(chunk.len() as u16).to_be_bytes());
            shard[2..2 + chunk.len()].copy_from_slice(chunk);
            padded_data_shards.push(shard);
        }
    }

    if fec_m > 0 {
        let shard_refs: Vec<&[u8]> = padded_data_shards.iter().map(|v| v.as_slice()).collect();
        let parity_shards = encode_fec_shards(&shard_refs, fec_m)?;

        let mut hflags = HeaderFlags::IS_FEC;
        if frame_flags.contains(VideoFrameFlags::KEYFRAME_IDR) {
            hflags |= HeaderFlags::IS_KEYFRAME;
        }
        if frame_flags.contains(VideoFrameFlags::INTRA_REFRESH) {
            hflags |= HeaderFlags::IS_INTRA_REFRESH;
        }

        for (p_idx, parity) in parity_shards.into_iter().enumerate() {
            let seq = *seq_counter;
            *seq_counter = seq_counter.wrapping_add(1);
            let common = PacketHeader::new(Channel::Video, hflags, session_id, seq, sender_ts_us);
            let video = VideoPacketHeader {
                frame_id,
                slice_idx: (fec_k + p_idx) as u16,
                slice_count: fec_k as u16,
                fec_k: fec_k as u16,
                fec_m: fec_m as u16,
                frame_flags: frame_flags.difference(VideoFrameFlags::LAST_SLICE),
                payload_len: parity.len() as u16,
                render_done_us,
                encode_done_us,
            };
            let mut buf = vec![0u8; COMMON_HEADER_LEN + VIDEO_HEADER_LEN + parity.len()];
            common.encode(&mut buf[..COMMON_HEADER_LEN])?;
            video.encode(&mut buf[COMMON_HEADER_LEN..COMMON_HEADER_LEN + VIDEO_HEADER_LEN])?;
            buf[COMMON_HEADER_LEN + VIDEO_HEADER_LEN..].copy_from_slice(&parity);
            packets.push(buf);
        }
    }

    Ok(packets)
}

#[derive(Debug, Clone)]
pub struct CompletedVideoFrame {
    pub frame_id: u32,
    pub frame_flags: VideoFrameFlags,
    pub render_done_us: u64,
    pub encode_done_us: u64,
    pub data: Vec<u8>,
    pub fec_recovered_slices: usize,
    pub total_slices: u16,
    pub fec_m: u16,
}

struct InflightFrame {
    fec_k: usize,
    fec_m: usize,
    frame_flags: VideoFrameFlags,
    render_done_us: u64,
    encode_done_us: u64,
    /// Raw data slices (exact unpadded bytes)
    data_slices: Vec<Option<Vec<u8>>>,
    /// Raw FEC parity shards (including 2-byte length prefix)
    parity_shards: Vec<Option<Vec<u8>>>,
    received_data: usize,
    received_parity: usize,
    fec_shard_len: Option<usize>,
}

impl InflightFrame {
    fn new(hdr: &VideoPacketHeader) -> Self {
        let fec_k = hdr.fec_k as usize;
        let fec_m = hdr.fec_m as usize;
        Self {
            fec_k,
            fec_m,
            frame_flags: hdr.frame_flags.difference(VideoFrameFlags::LAST_SLICE),
            render_done_us: hdr.render_done_us,
            encode_done_us: hdr.encode_done_us,
            data_slices: vec![None; fec_k],
            parity_shards: vec![None; fec_m],
            received_data: 0,
            received_parity: 0,
            fec_shard_len: None,
        }
    }

    fn try_complete(&self, frame_id: u32) -> Result<Option<CompletedVideoFrame>> {
        if self.received_data == self.fec_k {
            let total_bytes: usize = self
                .data_slices
                .iter()
                .map(|s| s.as_ref().unwrap().len())
                .sum();
            let mut out = Vec::with_capacity(total_bytes);
            for s in &self.data_slices {
                out.extend_from_slice(s.as_ref().unwrap());
            }
            return Ok(Some(CompletedVideoFrame {
                frame_id,
                frame_flags: self.frame_flags,
                render_done_us: self.render_done_us,
                encode_done_us: self.encode_done_us,
                data: out,
                fec_recovered_slices: 0,
                total_slices: self.fec_k as u16,
                fec_m: self.fec_m as u16,
            }));
        }

        if self.fec_m > 0
            && self.received_data + self.received_parity >= self.fec_k
            && let Some(shard_len) = self.fec_shard_len
        {
            let missing = self.fec_k - self.received_data;
            let mut shards: Vec<Option<Vec<u8>>> = Vec::with_capacity(self.fec_k + self.fec_m);
            for d_opt in &self.data_slices {
                if let Some(d) = d_opt {
                    if FEC_LEN_PREFIX + d.len() > shard_len {
                        return Err(ProtoError::InvalidValue("slice exceeds FEC shard length"));
                    }
                    let mut padded = vec![0u8; shard_len];
                    padded[0..2].copy_from_slice(&(d.len() as u16).to_be_bytes());
                    padded[2..2 + d.len()].copy_from_slice(d);
                    shards.push(Some(padded));
                } else {
                    shards.push(None);
                }
            }
            for p_opt in &self.parity_shards {
                shards.push(p_opt.clone());
            }

            reconstruct_data_shards(&mut shards, self.fec_k, self.fec_m)?;

            let mut out = Vec::with_capacity(self.fec_k * shard_len);
            for shard_opt in shards.iter().take(self.fec_k) {
                let shard = shard_opt.as_ref().unwrap();
                let orig_len = u16::from_be_bytes([shard[0], shard[1]]) as usize;
                if FEC_LEN_PREFIX + orig_len > shard.len() {
                    return Err(ProtoError::InvalidValue("corrupt recovered slice length"));
                }
                out.extend_from_slice(&shard[FEC_LEN_PREFIX..FEC_LEN_PREFIX + orig_len]);
            }

            return Ok(Some(CompletedVideoFrame {
                frame_id,
                frame_flags: self.frame_flags,
                render_done_us: self.render_done_us,
                encode_done_us: self.encode_done_us,
                data: out,
                fec_recovered_slices: missing,
                total_slices: self.fec_k as u16,
                fec_m: self.fec_m as u16,
            }));
        }

        Ok(None)
    }
}

/// Sliding-window frame reassembler with automatic GF(2^8) FEC recovery.
///
/// Drops frames older than `max_inflight` behind the newest observed frame to ensure
/// zero queue buildup (strictly adhering to Waydeck's zero-redundant-buffer policy).
pub struct VideoReassembler {
    inflight: BTreeMap<u32, InflightFrame>,
    last_completed_frame: Option<u32>,
    max_inflight: usize,
    pub total_dropped_incomplete: u64,
    pub total_fec_recovered_frames: u64,
    pub total_fec_recovered_slices: u64,
}

impl VideoReassembler {
    pub fn new(max_inflight: usize) -> Self {
        Self {
            inflight: BTreeMap::new(),
            last_completed_frame: None,
            max_inflight: max_inflight.max(2),
            total_dropped_incomplete: 0,
            total_fec_recovered_frames: 0,
            total_fec_recovered_slices: 0,
        }
    }

    pub fn push_packet(&mut self, pkt: VideoPacket) -> Result<Option<CompletedVideoFrame>> {
        let fid = pkt.video.frame_id;
        if let Some(last) = self.last_completed_frame
            && fid <= last
        {
            // Stale duplicate or late slice for an already completed frame.
            return Ok(None);
        }

        let k = pkt.video.fec_k as usize;
        let m = pkt.video.fec_m as usize;
        let sidx = pkt.video.slice_idx as usize;
        if k == 0 || sidx >= k + m {
            return Err(ProtoError::InvalidValue("out-of-range slice index"));
        }

        let entry = self
            .inflight
            .entry(fid)
            .or_insert_with(|| InflightFrame::new(&pkt.video));

        if entry.fec_k != k || entry.fec_m != m {
            return Err(ProtoError::InvalidValue("inconsistent FEC geometry in frame"));
        }

        if sidx < k {
            if entry.data_slices[sidx].is_none() {
                entry.data_slices[sidx] = Some(pkt.payload);
                entry.received_data += 1;
            }
        } else {
            let p_idx = sidx - k;
            if entry.parity_shards[p_idx].is_none() {
                if let Some(expected) = entry.fec_shard_len {
                    if pkt.payload.len() != expected {
                        return Err(ProtoError::InvalidValue("inconsistent parity length"));
                    }
                } else {
                    entry.fec_shard_len = Some(pkt.payload.len());
                }
                entry.parity_shards[p_idx] = Some(pkt.payload);
                entry.received_parity += 1;
            }
        }

        let completed = entry.try_complete(fid)?;
        if let Some(frame) = completed {
            if frame.fec_recovered_slices > 0 {
                self.total_fec_recovered_frames += 1;
                self.total_fec_recovered_slices += frame.fec_recovered_slices as u64;
            }
            self.last_completed_frame = Some(fid);
            // Evict this frame and any older incomplete frames so latency never piles up.
            let stale_ids: Vec<u32> = self
                .inflight
                .keys()
                .copied()
                .filter(|&id| id <= fid)
                .collect();
            for id in stale_ids {
                self.inflight.remove(&id);
                if id < fid {
                    self.total_dropped_incomplete += 1;
                }
            }
            return Ok(Some(frame));
        }

        // Bound memory if frames are missing packets indefinitely.
        while self.inflight.len() > self.max_inflight {
            if let Some(&oldest) = self.inflight.keys().next() {
                self.inflight.remove(&oldest);
                self.total_dropped_incomplete += 1;
            }
        }

        Ok(None)
    }

    /// Return missing slice bitmask for the oldest incomplete frame (if any) to drive NACK.
    pub fn missing_slices_for(&self, frame_id: u32) -> Option<(u16, u64)> {
        let f = self.inflight.get(&frame_id)?;
        for (idx, slot) in f.data_slices.iter().enumerate() {
            if slot.is_none() {
                let first = idx as u16;
                let mut mask = 0u64;
                for offset in 0..64 {
                    if idx + offset >= f.fec_k {
                        break;
                    }
                    if f.data_slices[idx + offset].is_none() {
                        mask |= 1u64 << offset;
                    }
                }
                return Some((first, mask));
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fragment_and_reassemble_with_variable_last_slice_and_fec_loss() {
        // Non-multiple of slice payload size so the last slice is shorter!
        let payload: Vec<u8> = (0..18_731).map(|i| ((i * 29 + 7) & 0xFF) as u8).collect();
        let mut seq = 100u32;
        let packets = fragment_video_frame(
            7,
            &mut seq,
            42,
            &payload,
            VideoFrameFlags::KEYFRAME_IDR | VideoFrameFlags::BT601_FULL,
            1_000_000,
            1_002_050,
            1_002_100,
            1400,
            3,
        )
        .unwrap();

        let decoded_pkts: Vec<VideoPacket> = packets
            .iter()
            .map(|b| VideoPacket::decode(b).unwrap())
            .collect();
        let k = decoded_pkts[0].video.fec_k as usize;
        assert_eq!(decoded_pkts[0].video.fec_m, 3);
        assert_eq!(decoded_pkts.len(), k + 3);

        // Drop 3 packets including the shorter trailing data slice!
        let mut reasm = VideoReassembler::new(4);
        let mut completed = None;
        for (i, pkt) in decoded_pkts.into_iter().enumerate() {
            if i == 0 || i == 4 || i == k - 1 {
                continue;
            }
            if let Some(frame) = reasm.push_packet(pkt).unwrap() {
                completed = Some(frame);
                break;
            }
        }

        let frame = completed.expect("frame should be recovered via FEC");
        assert_eq!(frame.frame_id, 42);
        assert_eq!(frame.fec_recovered_slices, 3);
        assert_eq!(frame.data, payload);
        assert_eq!(frame.render_done_us, 1_000_000);
        assert_eq!(frame.encode_done_us, 1_002_050);
        assert!(frame.frame_flags.contains(VideoFrameFlags::KEYFRAME_IDR));
    }
}
