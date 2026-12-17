use bitflags::bitflags;
use serde::{Deserialize, Serialize};

use crate::{ProtoError, Result};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[repr(u8)]
pub enum VideoCodec {
    Hevc = 0,
    Av1 = 1,
    H264 = 2,
}

impl VideoCodec {
    pub fn from_u8(v: u8) -> Result<Self> {
        match v {
            0 => Ok(Self::Hevc),
            1 => Ok(Self::Av1),
            2 => Ok(Self::H264),
            other => Err(ProtoError::UnknownTag(other)),
        }
    }
}

/// Color / pixel format contract for the NV12/P010 pipeline (Moonlight and native transport).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[repr(u8)]
pub enum PixelFormat {
    /// NV12 8-bit Full-Range (`420f`), BT.601 (`bt470bg`, `color_range=pc`).
    Nv12FullBt601 = 0,
    /// NV12 8-bit Limited-Range, BT.709.
    Nv12LimitedBt709 = 1,
    /// Phase 2 10-bit HDR P010, BT.709.
    P010Bt709 = 2,
    /// Phase 2 10-bit HDR P010, BT.2020 PQ.
    P010Bt2020 = 3,
}

impl PixelFormat {
    pub fn from_u8(v: u8) -> Result<Self> {
        match v {
            0 => Ok(Self::Nv12FullBt601),
            1 => Ok(Self::Nv12LimitedBt709),
            2 => Ok(Self::P010Bt709),
            3 => Ok(Self::P010Bt2020),
            other => Err(ProtoError::UnknownTag(other)),
        }
    }

    pub fn is_10bit(self) -> bool {
        matches!(self, Self::P010Bt709 | Self::P010Bt2020)
    }

    pub fn is_hdr(self) -> bool {
        matches!(self, Self::P010Bt2020)
    }
}

/// Static HDR10 mastering display & content light-level metadata.
///
/// Units match SMPTE ST 2086 / CTA-861.3 / Moonlight `SS_HDR_METADATA`:
/// - `display_primaries`: `[(x, y); 3]` in **RGB** order, normalized to 50,000 (0.00002 units)
/// - `white_point`: `(x, y)`, normalized to 50,000
/// - `max_display_luminance`: peak mastering luminance in nits (cd/m²)
/// - `min_display_luminance`: minimum mastering luminance in 0.0001 nits (1/10,000th nit)
/// - `max_content_light_level`: MaxCLL in nits
/// - `max_frame_average_light_level`: MaxFALL in nits
/// - `max_full_frame_luminance`: max sustained full-frame luminance in nits
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct HdrMetadata {
    pub display_primaries: [(u16, u16); 3],
    pub white_point: (u16, u16),
    pub max_display_luminance: u16,
    pub min_display_luminance: u16,
    pub max_content_light_level: u16,
    pub max_frame_average_light_level: u16,
    pub max_full_frame_luminance: u16,
}

impl HdrMetadata {
    /// Standard BT.2020 / D65 / 1000-nit HDR10 mastering metadata.
    pub const fn default_bt2020_1000nit() -> Self {
        Self {
            // ITU-R BT.2020 primaries (R, G, B) scaled by 50,000
            display_primaries: [
                (35400, 14600), // R (0.708, 0.292)
                (8500, 39850),  // G (0.170, 0.797)
                (6550, 2300),   // B (0.131, 0.046)
            ],
            white_point: (15635, 16450), // D65 (0.3127, 0.3290)
            max_display_luminance: 1000,
            min_display_luminance: 50, // 0.005 nits
            max_content_light_level: 1000,
            max_frame_average_light_level: 400,
            max_full_frame_luminance: 400,
        }
    }
}

impl Default for HdrMetadata {
    fn default() -> Self {
        Self::default_bt2020_1000nit()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[repr(u8)]
pub enum AudioFrameDuration {
    Ms2_5 = 0,
    Ms5 = 1,
}

impl AudioFrameDuration {
    pub fn from_u8(v: u8) -> Result<Self> {
        match v {
            0 => Ok(Self::Ms2_5),
            1 => Ok(Self::Ms5),
            other => Err(ProtoError::UnknownTag(other)),
        }
    }

    /// Samples per channel at 48 kHz.
    pub fn samples_48khz(self) -> u16 {
        match self {
            Self::Ms2_5 => 120,
            Self::Ms5 => 240,
        }
    }
}

bitflags! {
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
    pub struct ClientCapabilities: u32 {
        const VSYNC_PHASE_FEEDBACK = 1 << 0;
        const INTRA_REFRESH        = 1 << 1;
        const FIVE_STAGE_TELEMETRY = 1 << 2;
        const DYNAMIC_BITRATE_HINT = 1 << 3;
        const RUMBLE_FEEDBACK      = 1 << 4;
        const ADAPTIVE_FEC         = 1 << 5;
        const AUDIO_OPUS           = 1 << 6;
    }
}

bitflags! {
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
    pub struct ServerCapabilities: u32 {
        const VSYNC_PLL            = 1 << 0;
        const INTRA_REFRESH        = 1 << 1;
        const FIVE_STAGE_TELEMETRY = 1 << 2;
        const DYNAMIC_BITRATE      = 1 << 3;
        const RUMBLE_FEEDBACK      = 1 << 4;
        const ADAPTIVE_FEC         = 1 << 5;
        const AUDIO_OPUS           = 1 << 6;
        const HEVC_VULKAN          = 1 << 7;
        const HEVC_VAAPI           = 1 << 8;
        const DIRECT_SCANOUT       = 1 << 9;
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum DisconnectReason {
    Normal = 0,
    Timeout = 1,
    ServerShutdown = 2,
    IncompatibleConfig = 3,
    ReplacedByNewSession = 4,
}

impl DisconnectReason {
    pub fn from_u8(v: u8) -> Result<Self> {
        match v {
            0 => Ok(Self::Normal),
            1 => Ok(Self::Timeout),
            2 => Ok(Self::ServerShutdown),
            3 => Ok(Self::IncompatibleConfig),
            4 => Ok(Self::ReplacedByNewSession),
            other => Err(ProtoError::UnknownTag(other)),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hello {
    pub width: u16,
    pub height: u16,
    pub fps_num: u16,
    pub fps_den: u16,
    pub codec: VideoCodec,
    pub pixel_format: PixelFormat,
    pub bitrate_kbps: u32,
    pub mtu: u16,
    pub audio_enabled: bool,
    pub audio_frame_duration: AudioFrameDuration,
    pub capabilities: ClientCapabilities,
    pub client_name: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HelloAck {
    pub accepted: bool,
    pub reject_code: u8,
    pub session_id: u16,
    pub width: u16,
    pub height: u16,
    pub fps_num: u16,
    pub fps_den: u16,
    pub codec: VideoCodec,
    pub pixel_format: PixelFormat,
    pub bitrate_kbps: u32,
    pub mtu: u16,
    pub audio_enabled: bool,
    pub audio_frame_duration: AudioFrameDuration,
    pub capabilities: ServerCapabilities,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ControlAck {
    pub ack_seq: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClockPing {
    pub ping_id: u32,
    pub t1_client_us: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClockPong {
    pub ping_id: u32,
    pub t1_client_us: u64,
    pub t2_server_us: u64,
    pub t3_server_us: u64,
}

/// Client `CAMetalDisplayLink` phase feedback sent over Channel 0 to drive Server Virtual VSync PLL.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VsyncFeedback {
    pub frame_id: u32,
    /// Target presentation timestamp converted into server monotonic domain (us).
    pub target_vsync_server_us: u64,
    /// Timestamp when frame finished reassembly + hardware decode (server domain, us).
    pub frame_ready_server_us: u64,
    /// `target_vsync_ts - frame_ready_ts` (positive = early safety margin, negative = missed VSync).
    pub margin_us: i32,
    pub decode_us: u32,
    pub net_oneway_us: u32,
    pub jitter_p95_us: u32,
    pub dropped_frames: u16,
    pub late_frames: u16,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VideoNack {
    pub frame_id: u32,
    /// Base slice index for `missing_bitmap` (bit `i` corresponds to slice `first_slice_idx + i`).
    pub first_slice_idx: u16,
    pub missing_bitmap: u64,
    pub request_idr: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BitrateHint {
    pub target_bitrate_kbps: u32,
    pub packet_loss_permille: u16,
    pub rtt_us: u32,
}

/// Periodic host-side telemetry snapshot (consumed by the experimental native transport and
/// the server-side OSD; Moonlight sessions only report host stats via the OSD/WebUI).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ServerTelemetry {
    pub render_us: u32,
    pub encode_us: u32,
    pub bitrate_kbps: u32,
    /// Current PLL phase offset adjustment (signed microseconds).
    pub pll_adjust_us: i32,
    /// Current active virtual VSync period (us).
    pub pll_period_us: u32,
    /// Active FEC parity packet count per frame.
    pub fec_m: u16,
    /// Measured server output FPS * 100.
    pub fps_x100: u16,
    pub idr_count: u32,
    pub pll_locked: bool,
}

/// Descriptor for a launchable application/launcher in the host's Wolf-style app catalog.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppInfo {
    pub id: String,
    pub title: String,
    pub category: String,
    pub available: bool,
    pub running: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppList {
    pub active_app_id: Option<String>,
    pub apps: Vec<AppInfo>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchApp {
    pub app_id: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum AppLifecycleState {
    Idle = 0,
    Starting = 1,
    Running = 2,
    Exited = 3,
    Failed = 4,
}

impl AppLifecycleState {
    pub fn from_u8(v: u8) -> Result<Self> {
        match v {
            0 => Ok(Self::Idle),
            1 => Ok(Self::Starting),
            2 => Ok(Self::Running),
            3 => Ok(Self::Exited),
            4 => Ok(Self::Failed),
            other => Err(ProtoError::UnknownTag(other)),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppStatus {
    pub app_id: String,
    pub state: AppLifecycleState,
    pub detail: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ControlMessage {
    Hello(Hello),
    HelloAck(HelloAck),
    ControlAck(ControlAck),
    ClockPing(ClockPing),
    ClockPong(ClockPong),
    VsyncFeedback(VsyncFeedback),
    VideoNack(VideoNack),
    BitrateHint(BitrateHint),
    ServerTelemetry(ServerTelemetry),
    KeepAlive,
    Disconnect(DisconnectReason),
    /// Request the host's launchable app catalog (works both pre-session and in-session).
    ListApps,
    /// Host response listing all configured apps/launchers (e.g. Lutris, Steam, etc.).
    AppList(AppList),
    /// Launch a specific app/launcher inside the isolated headless compositor session.
    LaunchApp(LaunchApp),
    /// Stop the currently running launcher/game and return to standby/selector.
    StopApp,
    /// Real-time app lifecycle status notification.
    AppStatus(AppStatus),
}

const TAG_HELLO: u8 = 1;
const TAG_HELLO_ACK: u8 = 2;
const TAG_CONTROL_ACK: u8 = 3;
const TAG_CLOCK_PING: u8 = 4;
const TAG_CLOCK_PONG: u8 = 5;
const TAG_VSYNC_FEEDBACK: u8 = 6;
const TAG_VIDEO_NACK: u8 = 7;
const TAG_BITRATE_HINT: u8 = 8;
const TAG_SERVER_TELEMETRY: u8 = 9;
const TAG_KEEP_ALIVE: u8 = 10;
const TAG_DISCONNECT: u8 = 11;
const TAG_LIST_APPS: u8 = 12;
const TAG_APP_LIST: u8 = 13;
const TAG_LAUNCH_APP: u8 = 14;
const TAG_STOP_APP: u8 = 15;
const TAG_APP_STATUS: u8 = 16;

struct Reader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        if self.pos + n > self.buf.len() {
            return Err(ProtoError::BufferTooShort {
                expected: self.pos + n,
                actual: self.buf.len(),
            });
        }
        let s = &self.buf[self.pos..self.pos + n];
        self.pos += n;
        Ok(s)
    }

    fn u8(&mut self) -> Result<u8> {
        Ok(self.take(1)?[0])
    }

    fn u16(&mut self) -> Result<u16> {
        Ok(u16::from_be_bytes(self.take(2)?.try_into().unwrap()))
    }

    fn u32(&mut self) -> Result<u32> {
        Ok(u32::from_be_bytes(self.take(4)?.try_into().unwrap()))
    }

    fn i32(&mut self) -> Result<i32> {
        Ok(i32::from_be_bytes(self.take(4)?.try_into().unwrap()))
    }

    fn u64(&mut self) -> Result<u64> {
        Ok(u64::from_be_bytes(self.take(8)?.try_into().unwrap()))
    }

    fn short_str(&mut self) -> Result<String> {
        let len = self.u8()? as usize;
        let bytes = self.take(len)?;
        std::str::from_utf8(bytes)
            .map(|s| s.to_owned())
            .map_err(|_| ProtoError::InvalidUtf8)
    }
}

fn push_short_str(out: &mut Vec<u8>, s: &str) {
    let bytes = s.as_bytes();
    let len = bytes.len().min(255);
    out.push(len as u8);
    out.extend_from_slice(&bytes[..len]);
}

impl ControlMessage {
    pub fn encode(&self, out: &mut Vec<u8>) {
        match self {
            Self::Hello(h) => {
                out.push(TAG_HELLO);
                out.extend_from_slice(&h.width.to_be_bytes());
                out.extend_from_slice(&h.height.to_be_bytes());
                out.extend_from_slice(&h.fps_num.to_be_bytes());
                out.extend_from_slice(&h.fps_den.to_be_bytes());
                out.push(h.codec as u8);
                out.push(h.pixel_format as u8);
                out.extend_from_slice(&h.bitrate_kbps.to_be_bytes());
                out.extend_from_slice(&h.mtu.to_be_bytes());
                out.push(u8::from(h.audio_enabled));
                out.push(h.audio_frame_duration as u8);
                out.extend_from_slice(&h.capabilities.bits().to_be_bytes());
                push_short_str(out, &h.client_name);
            }
            Self::HelloAck(a) => {
                out.push(TAG_HELLO_ACK);
                out.push(u8::from(a.accepted));
                out.push(a.reject_code);
                out.extend_from_slice(&a.session_id.to_be_bytes());
                out.extend_from_slice(&a.width.to_be_bytes());
                out.extend_from_slice(&a.height.to_be_bytes());
                out.extend_from_slice(&a.fps_num.to_be_bytes());
                out.extend_from_slice(&a.fps_den.to_be_bytes());
                out.push(a.codec as u8);
                out.push(a.pixel_format as u8);
                out.extend_from_slice(&a.bitrate_kbps.to_be_bytes());
                out.extend_from_slice(&a.mtu.to_be_bytes());
                out.push(u8::from(a.audio_enabled));
                out.push(a.audio_frame_duration as u8);
                out.extend_from_slice(&a.capabilities.bits().to_be_bytes());
            }
            Self::ControlAck(ack) => {
                out.push(TAG_CONTROL_ACK);
                out.extend_from_slice(&ack.ack_seq.to_be_bytes());
            }
            Self::ClockPing(p) => {
                out.push(TAG_CLOCK_PING);
                out.extend_from_slice(&p.ping_id.to_be_bytes());
                out.extend_from_slice(&p.t1_client_us.to_be_bytes());
            }
            Self::ClockPong(p) => {
                out.push(TAG_CLOCK_PONG);
                out.extend_from_slice(&p.ping_id.to_be_bytes());
                out.extend_from_slice(&p.t1_client_us.to_be_bytes());
                out.extend_from_slice(&p.t2_server_us.to_be_bytes());
                out.extend_from_slice(&p.t3_server_us.to_be_bytes());
            }
            Self::VsyncFeedback(v) => {
                out.push(TAG_VSYNC_FEEDBACK);
                out.extend_from_slice(&v.frame_id.to_be_bytes());
                out.extend_from_slice(&v.target_vsync_server_us.to_be_bytes());
                out.extend_from_slice(&v.frame_ready_server_us.to_be_bytes());
                out.extend_from_slice(&v.margin_us.to_be_bytes());
                out.extend_from_slice(&v.decode_us.to_be_bytes());
                out.extend_from_slice(&v.net_oneway_us.to_be_bytes());
                out.extend_from_slice(&v.jitter_p95_us.to_be_bytes());
                out.extend_from_slice(&v.dropped_frames.to_be_bytes());
                out.extend_from_slice(&v.late_frames.to_be_bytes());
            }
            Self::VideoNack(n) => {
                out.push(TAG_VIDEO_NACK);
                out.extend_from_slice(&n.frame_id.to_be_bytes());
                out.extend_from_slice(&n.first_slice_idx.to_be_bytes());
                out.extend_from_slice(&n.missing_bitmap.to_be_bytes());
                out.push(u8::from(n.request_idr));
            }
            Self::BitrateHint(b) => {
                out.push(TAG_BITRATE_HINT);
                out.extend_from_slice(&b.target_bitrate_kbps.to_be_bytes());
                out.extend_from_slice(&b.packet_loss_permille.to_be_bytes());
                out.extend_from_slice(&b.rtt_us.to_be_bytes());
            }
            Self::ServerTelemetry(t) => {
                out.push(TAG_SERVER_TELEMETRY);
                out.extend_from_slice(&t.render_us.to_be_bytes());
                out.extend_from_slice(&t.encode_us.to_be_bytes());
                out.extend_from_slice(&t.bitrate_kbps.to_be_bytes());
                out.extend_from_slice(&t.pll_adjust_us.to_be_bytes());
                out.extend_from_slice(&t.pll_period_us.to_be_bytes());
                out.extend_from_slice(&t.fec_m.to_be_bytes());
                out.extend_from_slice(&t.fps_x100.to_be_bytes());
                out.extend_from_slice(&t.idr_count.to_be_bytes());
                out.push(u8::from(t.pll_locked));
            }
            Self::KeepAlive => {
                out.push(TAG_KEEP_ALIVE);
            }
            Self::Disconnect(reason) => {
                out.push(TAG_DISCONNECT);
                out.push(*reason as u8);
            }
            Self::ListApps => {
                out.push(TAG_LIST_APPS);
            }
            Self::AppList(list) => {
                out.push(TAG_APP_LIST);
                match &list.active_app_id {
                    Some(id) => {
                        out.push(1);
                        push_short_str(out, id);
                    }
                    None => out.push(0),
                }
                let count = list.apps.len().min(64) as u8;
                out.push(count);
                for app in list.apps.iter().take(count as usize) {
                    push_short_str(out, &app.id);
                    push_short_str(out, &app.title);
                    push_short_str(out, &app.category);
                    let flags = u8::from(app.available) | (u8::from(app.running) << 1);
                    out.push(flags);
                }
            }
            Self::LaunchApp(req) => {
                out.push(TAG_LAUNCH_APP);
                push_short_str(out, &req.app_id);
            }
            Self::StopApp => {
                out.push(TAG_STOP_APP);
            }
            Self::AppStatus(st) => {
                out.push(TAG_APP_STATUS);
                push_short_str(out, &st.app_id);
                out.push(st.state as u8);
                push_short_str(out, &st.detail);
            }
        }
    }

    pub fn decode(buf: &[u8]) -> Result<Self> {
        let mut r = Reader::new(buf);
        let tag = r.u8()?;
        match tag {
            TAG_HELLO => Ok(Self::Hello(Hello {
                width: r.u16()?,
                height: r.u16()?,
                fps_num: r.u16()?,
                fps_den: r.u16()?,
                codec: VideoCodec::from_u8(r.u8()?)?,
                pixel_format: PixelFormat::from_u8(r.u8()?)?,
                bitrate_kbps: r.u32()?,
                mtu: r.u16()?,
                audio_enabled: r.u8()? != 0,
                audio_frame_duration: AudioFrameDuration::from_u8(r.u8()?)?,
                capabilities: ClientCapabilities::from_bits_retain(r.u32()?),
                client_name: r.short_str()?,
            })),
            TAG_HELLO_ACK => Ok(Self::HelloAck(HelloAck {
                accepted: r.u8()? != 0,
                reject_code: r.u8()?,
                session_id: r.u16()?,
                width: r.u16()?,
                height: r.u16()?,
                fps_num: r.u16()?,
                fps_den: r.u16()?,
                codec: VideoCodec::from_u8(r.u8()?)?,
                pixel_format: PixelFormat::from_u8(r.u8()?)?,
                bitrate_kbps: r.u32()?,
                mtu: r.u16()?,
                audio_enabled: r.u8()? != 0,
                audio_frame_duration: AudioFrameDuration::from_u8(r.u8()?)?,
                capabilities: ServerCapabilities::from_bits_retain(r.u32()?),
            })),
            TAG_CONTROL_ACK => Ok(Self::ControlAck(ControlAck { ack_seq: r.u32()? })),
            TAG_CLOCK_PING => Ok(Self::ClockPing(ClockPing {
                ping_id: r.u32()?,
                t1_client_us: r.u64()?,
            })),
            TAG_CLOCK_PONG => Ok(Self::ClockPong(ClockPong {
                ping_id: r.u32()?,
                t1_client_us: r.u64()?,
                t2_server_us: r.u64()?,
                t3_server_us: r.u64()?,
            })),
            TAG_VSYNC_FEEDBACK => Ok(Self::VsyncFeedback(VsyncFeedback {
                frame_id: r.u32()?,
                target_vsync_server_us: r.u64()?,
                frame_ready_server_us: r.u64()?,
                margin_us: r.i32()?,
                decode_us: r.u32()?,
                net_oneway_us: r.u32()?,
                jitter_p95_us: r.u32()?,
                dropped_frames: r.u16()?,
                late_frames: r.u16()?,
            })),
            TAG_VIDEO_NACK => Ok(Self::VideoNack(VideoNack {
                frame_id: r.u32()?,
                first_slice_idx: r.u16()?,
                missing_bitmap: r.u64()?,
                request_idr: r.u8()? != 0,
            })),
            TAG_BITRATE_HINT => Ok(Self::BitrateHint(BitrateHint {
                target_bitrate_kbps: r.u32()?,
                packet_loss_permille: r.u16()?,
                rtt_us: r.u32()?,
            })),
            TAG_SERVER_TELEMETRY => Ok(Self::ServerTelemetry(ServerTelemetry {
                render_us: r.u32()?,
                encode_us: r.u32()?,
                bitrate_kbps: r.u32()?,
                pll_adjust_us: r.i32()?,
                pll_period_us: r.u32()?,
                fec_m: r.u16()?,
                fps_x100: r.u16()?,
                idr_count: r.u32()?,
                pll_locked: r.u8()? != 0,
            })),
            TAG_KEEP_ALIVE => Ok(Self::KeepAlive),
            TAG_DISCONNECT => Ok(Self::Disconnect(DisconnectReason::from_u8(r.u8()?)?)),
            TAG_LIST_APPS => Ok(Self::ListApps),
            TAG_APP_LIST => {
                let has_active = r.u8()? != 0;
                let active_app_id = if has_active {
                    Some(r.short_str()?)
                } else {
                    None
                };
                let count = r.u8()? as usize;
                let mut apps = Vec::with_capacity(count);
                for _ in 0..count {
                    let id = r.short_str()?;
                    let title = r.short_str()?;
                    let category = r.short_str()?;
                    let flags = r.u8()?;
                    apps.push(AppInfo {
                        id,
                        title,
                        category,
                        available: (flags & 1) != 0,
                        running: (flags & 2) != 0,
                    });
                }
                Ok(Self::AppList(AppList {
                    active_app_id,
                    apps,
                }))
            }
            TAG_LAUNCH_APP => Ok(Self::LaunchApp(LaunchApp {
                app_id: r.short_str()?,
            })),
            TAG_STOP_APP => Ok(Self::StopApp),
            TAG_APP_STATUS => Ok(Self::AppStatus(AppStatus {
                app_id: r.short_str()?,
                state: AppLifecycleState::from_u8(r.u8()?)?,
                detail: r.short_str()?,
            })),
            other => Err(ProtoError::UnknownTag(other)),
        }
    }
}

/// Magic bytes for LAN / Tailscale UDP discovery packets.
pub const DISCOVERY_MAGIC: [u8; 4] = *b"PLNK";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveryRequest {
    pub nonce: u32,
}

impl DiscoveryRequest {
    pub fn encode(&self) -> [u8; 9] {
        let mut out = [0u8; 9];
        out[0..4].copy_from_slice(&DISCOVERY_MAGIC);
        out[4] = 1; // request
        out[5..9].copy_from_slice(&self.nonce.to_be_bytes());
        out
    }

    pub fn decode(buf: &[u8]) -> Result<Self> {
        if buf.len() < 9 {
            return Err(ProtoError::BufferTooShort {
                expected: 9,
                actual: buf.len(),
            });
        }
        if buf[0..4] != DISCOVERY_MAGIC || buf[4] != 1 {
            return Err(ProtoError::InvalidValue("discovery request magic"));
        }
        let nonce = u32::from_be_bytes([buf[5], buf[6], buf[7], buf[8]]);
        Ok(Self { nonce })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscoveryResponse {
    pub nonce: u32,
    pub stream_port: u16,
    pub hostname: String,
    pub gpu_name: String,
    pub encoder_name: String,
    pub mode: String,
    pub capabilities: ServerCapabilities,
    pub active_session: bool,
}

impl DiscoveryResponse {
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(128);
        out.extend_from_slice(&DISCOVERY_MAGIC);
        out.push(2); // response
        out.extend_from_slice(&self.nonce.to_be_bytes());
        out.extend_from_slice(&self.stream_port.to_be_bytes());
        out.extend_from_slice(&self.capabilities.bits().to_be_bytes());
        out.push(u8::from(self.active_session));
        push_short_str(&mut out, &self.hostname);
        push_short_str(&mut out, &self.gpu_name);
        push_short_str(&mut out, &self.encoder_name);
        push_short_str(&mut out, &self.mode);
        out
    }

    pub fn decode(buf: &[u8]) -> Result<Self> {
        let mut r = Reader::new(buf);
        let magic = r.take(4)?;
        let kind = r.u8()?;
        if magic != DISCOVERY_MAGIC || kind != 2 {
            return Err(ProtoError::InvalidValue("discovery response magic"));
        }
        Ok(Self {
            nonce: r.u32()?,
            stream_port: r.u16()?,
            capabilities: ServerCapabilities::from_bits_retain(r.u32()?),
            active_session: r.u8()? != 0,
            hostname: r.short_str()?,
            gpu_name: r.short_str()?,
            encoder_name: r.short_str()?,
            mode: r.short_str()?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn control_messages_roundtrip() {
        let cases = vec![
            ControlMessage::Hello(Hello {
                width: 2560,
                height: 1664,
                fps_num: 60,
                fps_den: 1,
                codec: VideoCodec::Hevc,
                pixel_format: PixelFormat::Nv12FullBt601,
                bitrate_kbps: 80_000,
                mtu: 1400,
                audio_enabled: true,
                audio_frame_duration: AudioFrameDuration::Ms5,
                capabilities: ClientCapabilities::VSYNC_PHASE_FEEDBACK
                    | ClientCapabilities::ADAPTIVE_FEC,
                client_name: "MacBookAir-M4".into(),
            }),
            ControlMessage::HelloAck(HelloAck {
                accepted: true,
                reject_code: 0,
                session_id: 42,
                width: 2560,
                height: 1664,
                fps_num: 60,
                fps_den: 1,
                codec: VideoCodec::Hevc,
                pixel_format: PixelFormat::Nv12FullBt601,
                bitrate_kbps: 80_000,
                mtu: 1400,
                audio_enabled: true,
                audio_frame_duration: AudioFrameDuration::Ms5,
                capabilities: ServerCapabilities::VSYNC_PLL | ServerCapabilities::HEVC_VULKAN,
            }),
            ControlMessage::ControlAck(ControlAck { ack_seq: 999 }),
            ControlMessage::ClockPing(ClockPing {
                ping_id: 7,
                t1_client_us: 123_456_789,
            }),
            ControlMessage::ClockPong(ClockPong {
                ping_id: 7,
                t1_client_us: 123_456_789,
                t2_server_us: 987_654_321,
                t3_server_us: 987_654_350,
            }),
            ControlMessage::VsyncFeedback(VsyncFeedback {
                frame_id: 1024,
                target_vsync_server_us: 5_000_000,
                frame_ready_server_us: 4_997_500,
                margin_us: 2500,
                decode_us: 1400,
                net_oneway_us: 850,
                jitter_p95_us: 600,
                dropped_frames: 0,
                late_frames: 1,
            }),
            ControlMessage::VideoNack(VideoNack {
                frame_id: 55,
                first_slice_idx: 0,
                missing_bitmap: 0b10101,
                request_idr: true,
            }),
            ControlMessage::BitrateHint(BitrateHint {
                target_bitrate_kbps: 45_000,
                packet_loss_permille: 12,
                rtt_us: 4200,
            }),
            ControlMessage::ServerTelemetry(ServerTelemetry {
                render_us: 1200,
                encode_us: 1980,
                bitrate_kbps: 80_000,
                pll_adjust_us: -42,
                pll_period_us: 16_708,
                fec_m: 1,
                fps_x100: 6000,
                idr_count: 1,
                pll_locked: true,
            }),
            ControlMessage::KeepAlive,
            ControlMessage::Disconnect(DisconnectReason::Normal),
            ControlMessage::ListApps,
            ControlMessage::AppList(AppList {
                active_app_id: Some("lutris".into()),
                apps: vec![
                    AppInfo {
                        id: "lutris".into(),
                        title: "Lutris".into(),
                        category: "Launcher".into(),
                        available: true,
                        running: true,
                    },
                    AppInfo {
                        id: "steam".into(),
                        title: "Steam Big Picture".into(),
                        category: "Launcher".into(),
                        available: true,
                        running: false,
                    },
                ],
            }),
            ControlMessage::LaunchApp(LaunchApp {
                app_id: "lutris".into(),
            }),
            ControlMessage::StopApp,
            ControlMessage::AppStatus(AppStatus {
                app_id: "lutris".into(),
                state: AppLifecycleState::Running,
                detail: "pid 12345".into(),
            }),
        ];

        for msg in cases {
            let mut buf = Vec::new();
            msg.encode(&mut buf);
            let decoded = ControlMessage::decode(&buf).unwrap();
            assert_eq!(decoded, msg);
        }
    }

    #[test]
    fn discovery_roundtrip() {
        let req = DiscoveryRequest { nonce: 0xABCD_1234 };
        assert_eq!(DiscoveryRequest::decode(&req.encode()).unwrap(), req);

        let resp = DiscoveryResponse {
            nonce: 0xABCD_1234,
            stream_port: 47990,
            hostname: "archlinux".into(),
            gpu_name: "AMD Radeon RX 9070 GRE (RADV GFX1201)".into(),
            encoder_name: "hevc_vulkan".into(),
            mode: "compositor".into(),
            capabilities: ServerCapabilities::VSYNC_PLL
                | ServerCapabilities::HEVC_VULKAN
                | ServerCapabilities::DIRECT_SCANOUT,
            active_session: false,
        };
        assert_eq!(DiscoveryResponse::decode(&resp.encode()).unwrap(), resp);
    }
}
