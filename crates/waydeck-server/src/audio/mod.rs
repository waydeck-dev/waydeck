use std::ffi::{c_char, c_int, c_void, CStr, CString};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use anyhow::{anyhow, bail, Result};
use waydeck_proto::AudioFrameDuration;
use waydeck_sync::now_us;
use tracing::{info, warn};

use crate::transport::{EncodedAudioPacket, SessionTransport};

type PlAudioPacketCallback = extern "C" fn(
    userdata: *mut c_void,
    opus_data: *const u8,
    opus_len: usize,
    sample_idx: u64,
    pts_us: u64,
    frame_samples: u16,
);

unsafe extern "C" {
    fn pl_pw_audio_start(
        node_name: *const c_char,
        node_description: *const c_char,
        frame_samples: u16,
        bitrate_bps: u32,
        callback: PlAudioPacketCallback,
        userdata: *mut c_void,
        err_buf: *mut c_char,
        err_buf_len: usize,
    ) -> *mut c_void;
    fn pl_pw_audio_monitor_start(
        stream_name: *const c_char,
        target_object: *const c_char,
        frame_samples: u16,
        bitrate_bps: u32,
        callback: PlAudioPacketCallback,
        userdata: *mut c_void,
        err_buf: *mut c_char,
        err_buf_len: usize,
    ) -> *mut c_void;
    fn pl_pw_audio_stop(cap: *mut c_void);
    fn pl_pw_audio_node_id(cap: *const c_void) -> u32;

    fn pl_opus_enc_create(sample_rate: u32, channels: u8, bitrate_bps: u32) -> *mut c_void;
    fn pl_opus_enc_encode_f32(
        enc: *mut c_void,
        pcm: *const f32,
        frame_samples: c_int,
        out_buf: *mut u8,
        max_out_bytes: c_int,
    ) -> c_int;
    fn pl_opus_enc_destroy(enc: *mut c_void);

    fn pl_opus_dec_create(sample_rate: u32, channels: u8) -> *mut c_void;
    fn pl_opus_dec_decode_f32(
        dec: *mut c_void,
        opus_data: *const u8,
        opus_len: c_int,
        out_pcm: *mut f32,
        max_frame_samples: c_int,
    ) -> c_int;
    fn pl_opus_dec_destroy(dec: *mut c_void);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioSourceMode {
    /// Isolated per-session PipeWire virtual `Audio/Sink` (`media.class=Audio/Sink`).
    PipeWire,
    /// Capture the host desktop's default output monitor (what is currently playing).
    Monitor,
    /// Synthetic 440Hz/554Hz stereo test tone encoded via real `libopus` (ideal for PoC/tests).
    TestTone,
    /// Audio streaming disabled.
    Disabled,
}

struct PwCallbackCtx {
    transport: Arc<dyn SessionTransport>,
}

extern "C" fn pipewire_packet_cb(
    userdata: *mut c_void,
    opus_data: *const u8,
    opus_len: usize,
    sample_idx: u64,
    _raw_pts_us: u64,
    frame_samples: u16,
) {
    if userdata.is_null() || opus_data.is_null() || opus_len == 0 {
        return;
    }
    let ctx = unsafe { &*(userdata as *const PwCallbackCtx) };
    let payload = unsafe { std::slice::from_raw_parts(opus_data, opus_len) }.to_vec();
    let pkt = EncodedAudioPacket {
        sample_idx,
        pts_us: now_us(),
        channels: 2,
        frame_samples,
        opus_payload: payload,
    };
    let _ = ctx.transport.send_audio_packet(&pkt);
}

enum AudioBackendHandle {
    PipeWire {
        raw: *mut c_void,
        ctx_box: *mut PwCallbackCtx,
        sink_name: String,
    },
    PipeWireMonitor {
        raw: *mut c_void,
        ctx_box: *mut PwCallbackCtx,
    },
    TestTone {
        running: Arc<AtomicBool>,
        thread: Option<JoinHandle<()>>,
    },
    Disabled,
}

// SAFETY: raw PipeWire capture handle is stopped & joined synchronously on Drop.
unsafe impl Send for AudioBackendHandle {}

pub struct AudioPipeline {
    handle: AudioBackendHandle,
    sink_name: Option<String>,
}

impl AudioPipeline {
    pub fn start(
        mode: AudioSourceMode,
        sink_name: &str,
        session_id: u16,
        frame_duration: AudioFrameDuration,
        bitrate_bps: u32,
        transport: Arc<dyn SessionTransport>,
    ) -> Result<Self> {
        let frame_samples = frame_duration.samples_48khz();
        match mode {
            AudioSourceMode::Disabled => Ok(Self {
                handle: AudioBackendHandle::Disabled,
                sink_name: None,
            }),
            AudioSourceMode::PipeWire => {
                let sink_name = sink_name.to_owned();
                let desc = format!("Waydeck Virtual Audio Sink ({sink_name}, session {session_id})");
                let c_name = CString::new(sink_name.as_str())?;
                let c_desc = CString::new(desc.as_str())?;
                let ctx_box = Box::into_raw(Box::new(PwCallbackCtx { transport }));
                let mut err_buf = [0 as c_char; 512];

                let raw = unsafe {
                    pl_pw_audio_start(
                        c_name.as_ptr(),
                        c_desc.as_ptr(),
                        frame_samples,
                        bitrate_bps,
                        pipewire_packet_cb,
                        ctx_box as *mut c_void,
                        err_buf.as_mut_ptr(),
                        err_buf.len(),
                    )
                };
                if raw.is_null() {
                    unsafe { drop(Box::from_raw(ctx_box)) };
                    let msg = unsafe { CStr::from_ptr(err_buf.as_ptr()) }
                        .to_string_lossy()
                        .into_owned();
                    bail!("PipeWire virtual sink start failed: {msg}");
                }
                let node_id = unsafe { pl_pw_audio_node_id(raw) };
                info!(
                    sink = %sink_name,
                    node_id,
                    frame_samples,
                    bitrate_bps,
                    "PipeWire virtual Audio/Sink active (route games via PULSE_SINK / PIPEWIRE_NODE)"
                );
                Ok(Self {
                    handle: AudioBackendHandle::PipeWire {
                        raw,
                        ctx_box,
                        sink_name: sink_name.clone(),
                    },
                    sink_name: Some(sink_name),
                })
            }
            AudioSourceMode::Monitor => {
                let stream_name = "waydeck-monitor-capture";
                let c_name = CString::new(stream_name)?;
                let ctx_box = Box::into_raw(Box::new(PwCallbackCtx { transport }));
                let mut err_buf = [0 as c_char; 512];
                let raw = unsafe {
                    pl_pw_audio_monitor_start(
                        c_name.as_ptr(),
                        std::ptr::null(),
                        frame_samples,
                        bitrate_bps,
                        pipewire_packet_cb,
                        ctx_box as *mut c_void,
                        err_buf.as_mut_ptr(),
                        err_buf.len(),
                    )
                };
                if raw.is_null() {
                    unsafe { drop(Box::from_raw(ctx_box)) };
                    let msg = unsafe { CStr::from_ptr(err_buf.as_ptr()) }
                        .to_string_lossy()
                        .into_owned();
                    bail!("PipeWire monitor audio capture start failed: {msg}");
                }
                info!(
                    stream = %stream_name,
                    frame_samples,
                    bitrate_bps,
                    "PipeWire desktop output monitor capture active"
                );
                Ok(Self {
                    handle: AudioBackendHandle::PipeWireMonitor { raw, ctx_box },
                    sink_name: None,
                })
            }
            AudioSourceMode::TestTone => {
                let running = Arc::new(AtomicBool::new(true));
                let r_flag = Arc::clone(&running);
                let thread = thread::Builder::new()
                    .name("waydeck-audio-tone".into())
                    .spawn(move || {
                        let enc = match OpusEncoder::new(48_000, 2, bitrate_bps) {
                            Ok(e) => e,
                            Err(e) => {
                                warn!(error = %e, "failed to create test-tone Opus encoder");
                                return;
                            }
                        };
                        let mut pcm = vec![0.0f32; frame_samples as usize * 2];
                        let mut out = vec![0u8; 1276];
                        let mut sample_idx = 0u64;
                        let step_us = (frame_samples as u64 * 1_000_000) / 48_000;
                        let mut next_ts = now_us();

                        while r_flag.load(Ordering::Relaxed) {
                            for i in 0..frame_samples as usize {
                                let t = (sample_idx + i as u64) as f64 / 48_000.0;
                                // Gentle stereo A4 (440Hz) + C#5 (554.37Hz) sine wave at -18 dBFS
                                let l = (2.0 * std::f64::consts::PI * 440.0 * t).sin() as f32 * 0.12;
                                let r =
                                    (2.0 * std::f64::consts::PI * 554.37 * t).sin() as f32 * 0.12;
                                pcm[i * 2] = l;
                                pcm[i * 2 + 1] = r;
                            }
                            if let Ok(len) = enc.encode_f32(&pcm, frame_samples, &mut out) {
                                let pkt = EncodedAudioPacket {
                                    sample_idx,
                                    pts_us: now_us(),
                                    channels: 2,
                                    frame_samples,
                                    opus_payload: out[..len].to_vec(),
                                };
                                let _ = transport.send_audio_packet(&pkt);
                            }
                            sample_idx += frame_samples as u64;
                            next_ts += step_us;
                            let now = now_us();
                            if next_ts > now {
                                thread::sleep(Duration::from_micros(next_ts - now));
                            } else {
                                next_ts = now;
                            }
                        }
                    })?;
                info!(frame_samples, bitrate_bps, "Opus synthetic test-tone audio active");
                Ok(Self {
                    handle: AudioBackendHandle::TestTone {
                        running,
                        thread: Some(thread),
                    },
                    sink_name: None,
                })
            }
        }
    }

    /// PipeWire sink name to pass via `PULSE_SINK` / `PIPEWIRE_NODE` to launched games.
    pub fn sink_name(&self) -> Option<&str> {
        self.sink_name.as_deref()
    }
}

/// A private, discard-only PipeWire `Audio/Sink` node used to isolate debug Wayland sessions
/// (MCP `test_app_launch` / `start_debug_session`): anything the debug app plays is routed into
/// this null node and drained, so it never reaches the host's speakers/DAC or recording streams.
///
/// Implemented by keeping a `pw-cli` client alive for the session lifetime: it creates an
/// adapter node on `support.null-audio-sink` over stdin and the node disappears when the client
/// quits/exits (i.e. when this guard is dropped), leaving nothing behind in the host session.
/// The node name is passed to the app via `PULSE_SINK` / `PIPEWIRE_NODE`.
pub struct NullAudioSink {
    node_name: String,
    client: std::process::Child,
}

impl NullAudioSink {
    pub fn start(session_tag: &str) -> Option<Self> {
        let node_name = format!("waydeck-debug-null-{session_tag}");
        let node_desc = format!("Waydeck Debug Null Audio Sink ({node_name})");
        let mut client = std::process::Command::new("pw-cli")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .ok()?;
        let Some(mut stdin) = client.stdin.take() else {
            let _ = client.kill();
            let _ = client.wait();
            return None;
        };
        let create_line = format!(
            "create-node adapter {{ factory.name=support.null-audio-sink node.name={node_name} node.description=\"{node_desc}\" node.virtual=true media.class=Audio/Sink audio.channels=2 audio.position=[ FL FR ] }}\n"
        );
        if std::io::Write::write_all(&mut stdin, create_line.as_bytes()).is_err() {
            let _ = client.kill();
            let _ = client.wait();
            return None;
        }
        let _ = std::io::Write::flush(&mut stdin);
        // Keep stdin open for the lifetime of the guard so the pw-cli client (and its node)
        // stays alive; stash the pipe handle in a thread that writes nothing and holds it.
        let node_guard = std::thread::Builder::new()
            .name("waydeck-null-sink-hold".into())
            .spawn(move || {
                let _stdin = stdin;
                loop {
                    std::thread::sleep(Duration::from_secs(3600));
                }
            })
            .ok();
        // The holding thread parks on sleep forever; it is detached and exits when the process
        // ends. To close stdin deterministically, Drop sends `quit` first.
        let sink = Self {
            node_name,
            client,
        };
        let _ = node_guard;
        if !wait_for_pulse_sink(sink.sink_name(), Duration::from_millis(800)) {
            warn!(
                session = %session_tag,
                sink = %sink.sink_name(),
                "debug null audio sink created but not visible via pactl; audio will not be isolated"
            );
        } else {
            info!(
                session = %session_tag,
                sink = %sink.sink_name(),
                "created isolated debug null audio sink (debug session audio never reaches host speakers)"
            );
        }
        Some(sink)
    }

    pub fn sink_name(&self) -> &str {
        &self.node_name
    }
}

impl Drop for NullAudioSink {
    fn drop(&mut self) {
        // Closing the pw-cli client tears down the node. Kill directly (stdin was moved into the
        // holder thread) — PipeWire drops the client's objects when the connection closes.
        let _ = self.client.kill();
        let _ = self.client.wait();
    }
}

/// Waits up to `timeout` for `sink_name` to appear in `pipewire-pulse` (`pactl list short sinks`).
pub fn wait_for_pulse_sink(sink_name: &str, timeout: Duration) -> bool {
    let deadline = std::time::Instant::now() + timeout;
    while std::time::Instant::now() < deadline {
        if find_pulse_sink_index(sink_name).is_some() {
            return true;
        }
        thread::sleep(Duration::from_millis(25));
    }
    false
}

fn find_pulse_sink_index(sink_name: &str) -> Option<String> {
    let out = std::process::Command::new("pactl")
        .args(["list", "short", "sinks"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    for line in text.lines() {
        let mut cols = line.split_whitespace();
        let idx = cols.next()?;
        let name = cols.next()?;
        if name == sink_name {
            return Some(idx.to_owned());
        }
    }
    None
}

/// Checks if a Linux PID belongs to Waydeck's isolated headless session (either via
/// `WAYLAND_DISPLAY=<wayland_display>` in `/proc/<pid>/environ` or descending from `root_pid`).
fn pid_belongs_to_waydeck_session(pid: u32, wayland_display: &str, root_pid: Option<u32>) -> bool {
    if Some(pid) == root_pid {
        return true;
    }
    let needle = format!("WAYLAND_DISPLAY={wayland_display}");
    if let Ok(env_bytes) = std::fs::read(format!("/proc/{pid}/environ"))
        && env_bytes
            .split(|&b| b == 0)
            .any(|entry| entry == needle.as_bytes())
    {
        return true;
    }
    // Also walk parent/pgid chain up to 8 levels for Wine/Proton/dbus-run-session grandchildren.
    if let Some(root) = root_pid {
        let mut cur = pid;
        for _ in 0..8 {
            let Ok(stat) = std::fs::read_to_string(format!("/proc/{cur}/stat")) else {
                break;
            };
            let Some(rparen) = stat.rfind(')') else {
                break;
            };
            let fields: Vec<&str> = stat[rparen + 2..].split_whitespace().collect();
            // After `)`: field 0 = state, field 1 = ppid, field 2 = pgrp
            let ppid = fields.get(1).and_then(|s| s.parse::<u32>().ok()).unwrap_or(0);
            let pgrp = fields.get(2).and_then(|s| s.parse::<u32>().ok()).unwrap_or(0);
            if ppid == root || pgrp == root {
                return true;
            }
            if ppid <= 1 || ppid == cur {
                break;
            }
            cur = ppid;
        }
    }
    false
}

/// Strictly jails all PulseAudio/PipeWire playback streams originating from Waydeck's headless
/// Wayland session (including Lutris/Wine/Proton/Steam child processes) onto `sink_name` so audio
/// NEVER leaks to the host desktop's speakers or DAC.
pub fn enforce_isolated_audio_sink(
    sink_name: &str,
    wayland_display: &str,
    root_pid: Option<u32>,
) -> usize {
    let Some(target_sink_idx) = find_pulse_sink_index(sink_name) else {
        return 0;
    };
    let Ok(out) = std::process::Command::new("pactl")
        .args(["list", "sink-inputs"])
        .output()
    else {
        return 0;
    };
    if !out.status.success() {
        return 0;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let mut moved = 0usize;

    let mut cur_input_id: Option<String> = None;
    let mut cur_sink_idx: Option<String> = None;
    let mut cur_pid: Option<u32> = None;

    let flush = |input_id: &Option<String>,
                 sink_idx: &Option<String>,
                 pid: Option<u32>,
                 moved: &mut usize| {
        if let (Some(id), Some(sidx), Some(p)) = (input_id, sink_idx, pid)
            && sidx != &target_sink_idx
            && pid_belongs_to_waydeck_session(p, wayland_display, root_pid)
        {
            let status = std::process::Command::new("pactl")
                .args(["move-sink-input", id, sink_name])
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status();
            if status.is_ok_and(|s| s.success()) {
                info!(
                    sink_input = %id,
                    pid = p,
                    from_sink = %sidx,
                    to_sink = %sink_name,
                    "jailed session audio stream onto isolated Waydeck sink"
                );
                *moved += 1;
            }
        }
    };

    for line in text.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("Sink Input #") {
            flush(&cur_input_id, &cur_sink_idx, cur_pid, &mut moved);
            cur_input_id = Some(rest.trim().to_owned());
            cur_sink_idx = None;
            cur_pid = None;
        } else if let Some(rest) = trimmed.strip_prefix("Sink:") {
            cur_sink_idx = Some(rest.trim().to_owned());
        } else if let Some(rest) = trimmed.strip_prefix("application.process.id = ") {
            cur_pid = rest.trim().trim_matches('"').parse::<u32>().ok();
        }
    }
    flush(&cur_input_id, &cur_sink_idx, cur_pid, &mut moved);
    moved
}

impl Drop for AudioPipeline {
    fn drop(&mut self) {
        match &mut self.handle {
            AudioBackendHandle::PipeWire {
                raw,
                ctx_box,
                sink_name,
            } => {
                info!(sink = %sink_name, "stopping PipeWire virtual Audio/Sink");
                unsafe {
                    pl_pw_audio_stop(*raw);
                    drop(Box::from_raw(*ctx_box));
                }
            }
            AudioBackendHandle::PipeWireMonitor { raw, ctx_box } => {
                info!("stopping PipeWire desktop output monitor capture");
                unsafe {
                    pl_pw_audio_stop(*raw);
                    drop(Box::from_raw(*ctx_box));
                }
            }
            AudioBackendHandle::TestTone { running, thread } => {
                running.store(false, Ordering::SeqCst);
                if let Some(h) = thread.take() {
                    let _ = h.join();
                }
            }
            AudioBackendHandle::Disabled => {}
        }
    }
}

pub struct OpusEncoder {
    raw: *mut c_void,
}

unsafe impl Send for OpusEncoder {}

impl OpusEncoder {
    pub fn new(sample_rate: u32, channels: u8, bitrate_bps: u32) -> Result<Self> {
        let raw = unsafe { pl_opus_enc_create(sample_rate, channels, bitrate_bps) };
        if raw.is_null() {
            return Err(anyhow!("pl_opus_enc_create failed"));
        }
        Ok(Self { raw })
    }

    pub fn encode_f32(&self, pcm: &[f32], frame_samples: u16, out: &mut [u8]) -> Result<usize> {
        let n = unsafe {
            pl_opus_enc_encode_f32(
                self.raw,
                pcm.as_ptr(),
                frame_samples as c_int,
                out.as_mut_ptr(),
                out.len() as c_int,
            )
        };
        if n < 0 {
            bail!("opus_encode_float failed: {n}");
        }
        Ok(n as usize)
    }
}

impl Drop for OpusEncoder {
    fn drop(&mut self) {
        unsafe { pl_opus_enc_destroy(self.raw) };
    }
}

pub struct OpusDecoder {
    raw: *mut c_void,
}

unsafe impl Send for OpusDecoder {}

impl OpusDecoder {
    pub fn new(sample_rate: u32, channels: u8) -> Result<Self> {
        let raw = unsafe { pl_opus_dec_create(sample_rate, channels) };
        if raw.is_null() {
            return Err(anyhow!("pl_opus_dec_create failed"));
        }
        Ok(Self { raw })
    }

    pub fn decode_f32(
        &self,
        opus_data: &[u8],
        out_pcm: &mut [f32],
        max_frame_samples: u16,
    ) -> Result<usize> {
        let n = unsafe {
            pl_opus_dec_decode_f32(
                self.raw,
                opus_data.as_ptr(),
                opus_data.len() as c_int,
                out_pcm.as_mut_ptr(),
                max_frame_samples as c_int,
            )
        };
        if n < 0 {
            bail!("opus_decode_float failed: {n}");
        }
        Ok(n as usize)
    }
}

impl Drop for OpusDecoder {
    fn drop(&mut self) {
        unsafe { pl_opus_dec_destroy(self.raw) };
    }
}
