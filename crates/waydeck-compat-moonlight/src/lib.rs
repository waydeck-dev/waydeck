pub mod audio;
pub mod control;
pub mod crypto;
pub mod http;
pub mod identity;
pub mod keymap;
pub mod mdns;
pub mod pairing;
pub mod rtsp;
pub mod video;

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU16, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use anyhow::Result;
use crossbeam_channel::{Receiver, Sender};
use waydeck_proto::{
    AudioFrameDuration, DisconnectReason, HapticFeedback, HdrMetadata, InputEvent, PixelFormat,
    VideoCodec,
};
use tracing::info;

use crate::audio::{AudioSessionCrypto, MoonlightAudioSender};
use crate::control::{ControlCryptoConfig, ControlSignal, MoonlightControlServer};
use crate::http::{HttpSharedState, MoonlightHttpServers};
use crate::identity::ServerIdentity;
use crate::mdns::MdnsPublisher;
use crate::pairing::PairingManager;
use crate::rtsp::{MoonlightRtspServer, NegotiatedRtspSession, PendingLaunchParams, RtspServerConfig};
use crate::video::{MoonlightVideoSender, VideoSendResult, VideoStreamParams};

/// Sunshine-compatible port family derived from a single base HTTP port (default `47989`).
/// Allows running conflict-free alongside existing Sunshine/Wolf instances by changing `http_port`.
#[derive(Debug, Clone, Copy)]
pub struct MoonlightPorts {
    pub https: u16,     // base - 5  (default 47984)
    pub http: u16,      // base      (default 47989)
    pub pin_admin: u16, // base + 1  (default 47990, localhost-only)
    pub video: u16,     // base + 9  (default 47998)
    pub control: u16,   // base + 10 (default 47999)
    pub audio: u16,     // base + 11 (default 48000)
    pub rtsp: u16,      // base + 21 (default 48010)
}

impl MoonlightPorts {
    pub fn from_http_port(http: u16) -> Self {
        Self {
            https: http.saturating_sub(5),
            http,
            pin_admin: http.saturating_add(1),
            video: http.saturating_add(9),
            control: http.saturating_add(10),
            audio: http.saturating_add(11),
            rtsp: http.saturating_add(21),
        }
    }
}

impl Default for MoonlightPorts {
    fn default() -> Self {
        Self::from_http_port(47989)
    }
}

#[derive(Debug, Clone)]
pub struct MoonlightAppEntry {
    pub numeric_id: u32,
    pub id: String,
    pub title: String,
    /// Optional PNG box-art bytes served by `/appasset?appid=<numeric_id>`.
    /// When `None`, `/appasset` returns 404 so Moonlight renders its titled fallback card
    /// instead of a blank 1x1 pixel hiding the app title.
    pub box_art_png: Option<Vec<u8>>,
}

#[derive(Debug, Clone)]
pub struct MoonlightConfig {
    pub bind_ip: IpAddr,
    pub ports: MoonlightPorts,
    pub hostname: String,
    pub state_dir: Option<PathBuf>,
    pub default_width: u32,
    pub default_height: u32,
    pub default_fps: u32,
    pub default_bitrate_kbps: u32,
    pub apps: Vec<MoonlightAppEntry>,
    pub enable_mdns: bool,
    /// Start the built-in minimal localhost PIN page on `ports.pin_admin` (disable when full Web UI binds it).
    pub enable_builtin_pin_admin: bool,
    /// Optional fixed 4-digit PIN (useful for headless automation / E2E tests).
    pub auto_pin: Option<String>,
    /// Micro-burst packet pacing window as fraction of frame interval (default 0.25).
    pub pacing_fraction: f64,
    /// Hard cap on per-frame packet pacing window in microseconds (default 2500 us).
    pub max_pacing_us: u64,
}

impl Default for MoonlightConfig {
    fn default() -> Self {
        Self {
            bind_ip: IpAddr::V4(Ipv4Addr::UNSPECIFIED),
            ports: MoonlightPorts::default(),
            hostname: "Waydeck".into(),
            state_dir: None,
            default_width: 1920,
            default_height: 1080,
            default_fps: 60,
            default_bitrate_kbps: 40_000,
            apps: vec![MoonlightAppEntry {
                numeric_id: 1,
                id: "desktop".into(),
                title: "Waydeck Stream".into(),
                box_art_png: None,
            }],
            enable_mdns: true,
            enable_builtin_pin_admin: true,
            auto_pin: None,
            pacing_fraction: 0.25,
            max_pacing_us: 2500,
        }
    }
}

#[derive(Debug, Clone)]
pub struct MoonlightActiveSession {
    pub session_id: u16,
    pub peer: SocketAddr,
    pub client_name: String,
    pub width: u32,
    pub height: u32,
    pub fps_num: u32,
    pub fps_den: u32,
    pub codec: VideoCodec,
    pub pixel_format: PixelFormat,
    pub bitrate_kbps: u32,
    pub mtu: u16,
    pub audio_frame_duration: AudioFrameDuration,
}

#[derive(Debug, Clone)]
pub enum MoonlightEvent {
    LaunchApp { app_id: String },
    StopApp,
    SessionStarted(MoonlightActiveSession),
    SessionEnded {
        session_id: u16,
        reason: DisconnectReason,
    },
    IdrRequested,
    FrameFecLoss {
        frame_index: u32,
        missing_packets: u32,
    },
}

/// Complete Moonlight / GameStream host frontend bridging into `waydeck-server`.
pub struct MoonlightServer {
    ports: MoonlightPorts,
    identity: Arc<ServerIdentity>,
    pairing: Arc<PairingManager>,
    video: Arc<MoonlightVideoSender>,
    audio: Arc<MoonlightAudioSender>,
    control: Arc<MoonlightControlServer>,
    _rtsp: MoonlightRtspServer,
    _http: MoonlightHttpServers,
    _mdns: Option<MdnsPublisher>,
    active_session: Arc<Mutex<Option<MoonlightActiveSession>>>,
    event_rx: Receiver<MoonlightEvent>,
    input_rx: Receiver<Vec<InputEvent>>,
    control_signal_rx: Receiver<ControlSignal>,
    event_tx: Sender<MoonlightEvent>,
    current_game_id: Arc<HttpSharedState>,
}

impl MoonlightServer {
    pub fn start(cfg: MoonlightConfig) -> Result<Self> {
        let state_dir = cfg
            .state_dir
            .clone()
            .unwrap_or_else(ServerIdentity::default_state_dir);
        let identity = Arc::new(ServerIdentity::load_or_generate(&state_dir)?);
        let pairing = Arc::new(PairingManager::new(Arc::clone(&identity), cfg.auto_pin.clone()));

        let (event_tx, event_rx) = crossbeam_channel::unbounded::<MoonlightEvent>();
        let (input_tx, input_rx) = crossbeam_channel::bounded::<Vec<InputEvent>>(256);
        let (signal_tx, control_signal_rx) = crossbeam_channel::unbounded::<ControlSignal>();

        let video = Arc::new(MoonlightVideoSender::bind(SocketAddr::new(
            cfg.bind_ip,
            cfg.ports.video,
        ))?);
        let audio = Arc::new(MoonlightAudioSender::bind(SocketAddr::new(
            cfg.bind_ip,
            cfg.ports.audio,
        ))?);
        let control = Arc::new(MoonlightControlServer::start(
            SocketAddr::new(cfg.bind_ip, cfg.ports.control),
            input_tx,
            signal_tx,
        )?);

        let pending_launch: Arc<Mutex<Option<PendingLaunchParams>>> = Arc::new(Mutex::new(None));
        let active_session: Arc<Mutex<Option<MoonlightActiveSession>>> = Arc::new(Mutex::new(None));
        let next_session_id = Arc::new(AtomicU16::new(1));

        let on_play_video = Arc::clone(&video);
        let on_play_audio = Arc::clone(&audio);
        let on_play_control = Arc::clone(&control);
        let on_play_active = Arc::clone(&active_session);
        let on_play_tx = event_tx.clone();
        let on_play_sid = Arc::clone(&next_session_id);
        let pacing_fraction = cfg.pacing_fraction;
        let max_pacing_us = cfg.max_pacing_us;

        let rtsp = MoonlightRtspServer::start(
            RtspServerConfig {
                bind_addr: SocketAddr::new(cfg.bind_ip, cfg.ports.rtsp),
                video_port: cfg.ports.video,
                audio_port: cfg.ports.audio,
                control_port: cfg.ports.control,
                default_width: cfg.default_width,
                default_height: cfg.default_height,
                default_fps: cfg.default_fps,
                default_bitrate_kbps: cfg.default_bitrate_kbps,
            },
            Arc::clone(&pending_launch),
            Arc::new(move |neg: NegotiatedRtspSession| {
                let sid = on_play_sid.fetch_add(1, Ordering::Relaxed).max(1);
                on_play_video.prepare_session(
                    neg.video_ping_payload,
                    VideoStreamParams {
                        packet_size: neg.packet_size,
                        fec_percentage: neg.fec_percentage,
                        min_required_fec_packets: neg.min_required_fec_packets,
                        fps_num: neg.fps_num,
                        fps_den: neg.fps_den,
                        pacing_fraction,
                        max_pacing_us,
                    },
                );
                on_play_audio.prepare_session(
                    neg.audio_ping_payload,
                    AudioSessionCrypto {
                        rikey: neg.rikey,
                        rikeyid: neg.rikeyid,
                        encrypted: neg.audio_encrypted,
                    },
                );
                on_play_control.prepare_session(ControlCryptoConfig {
                    rikey: neg.rikey,
                    enc_v2: neg.control_enc_v2,
                });

                let sess = MoonlightActiveSession {
                    session_id: sid,
                    peer: neg.peer,
                    client_name: neg.client_name,
                    width: neg.width,
                    height: neg.height,
                    fps_num: neg.fps_num,
                    fps_den: neg.fps_den,
                    codec: neg.codec,
                    pixel_format: neg.pixel_format,
                    bitrate_kbps: neg.bitrate_kbps,
                    mtu: neg.packet_size as u16,
                    audio_frame_duration: neg.audio_frame_duration,
                };
                *on_play_active.lock().unwrap() = Some(sess.clone());
                let _ = on_play_tx.send(MoonlightEvent::SessionStarted(sess));
            }),
        )?;

        let launch_tx = event_tx.clone();
        let cancel_tx = event_tx.clone();
        let cancel_video = Arc::clone(&video);
        let cancel_audio = Arc::clone(&audio);
        let cancel_control = Arc::clone(&control);
        let cancel_active = Arc::clone(&active_session);

        let http_shared = Arc::new(HttpSharedState {
            hostname: cfg.hostname.clone(),
            http_port: cfg.ports.http,
            https_port: cfg.ports.https,
            rtsp_port: cfg.ports.rtsp,
            default_width: cfg.default_width,
            default_height: cfg.default_height,
            default_fps: cfg.default_fps,
            identity: Arc::clone(&identity),
            pairing: Arc::clone(&pairing),
            apps: RwLock::new(cfg.apps.clone()),
            current_game_id: AtomicU32::new(0),
            pending_launch,
            on_launch_app: Arc::new(move |app_id| {
                let _ = launch_tx.send(MoonlightEvent::LaunchApp { app_id });
            }),
            on_cancel_session: Arc::new(move || {
                cancel_video.clear_session();
                cancel_audio.clear_session();
                cancel_control.clear_session();
                if let Some(prev) = cancel_active.lock().unwrap().take() {
                    let _ = cancel_tx.send(MoonlightEvent::SessionEnded {
                        session_id: prev.session_id,
                        reason: DisconnectReason::Normal,
                    });
                }
                let _ = cancel_tx.send(MoonlightEvent::StopApp);
            }),
        });

        let http = MoonlightHttpServers::start(
            cfg.bind_ip,
            cfg.ports.http,
            cfg.ports.https,
            cfg.enable_builtin_pin_admin.then_some(cfg.ports.pin_admin),
            Arc::clone(&http_shared),
        )?;

        let mdns = if cfg.enable_mdns {
            Some(MdnsPublisher::spawn(&cfg.hostname, cfg.ports.http))
        } else {
            None
        };

        info!(
            http = cfg.ports.http,
            https = cfg.ports.https,
            rtsp = cfg.ports.rtsp,
            video = cfg.ports.video,
            control = cfg.ports.control,
            audio = cfg.ports.audio,
            pin_ui = format!("http://127.0.0.1:{}/", cfg.ports.pin_admin),
            "Moonlight host transport started (first receiver client mode)"
        );

        Ok(Self {
            ports: cfg.ports,
            identity,
            pairing,
            video,
            audio,
            control,
            _rtsp: rtsp,
            _http: http,
            _mdns: mdns,
            active_session,
            event_rx,
            input_rx,
            control_signal_rx,
            event_tx,
            current_game_id: http_shared,
        })
    }

    pub fn ports(&self) -> MoonlightPorts {
        self.ports
    }

    pub fn identity(&self) -> &Arc<ServerIdentity> {
        &self.identity
    }

    pub fn pairing(&self) -> &Arc<PairingManager> {
        &self.pairing
    }

    pub fn input_receiver(&self) -> Receiver<Vec<InputEvent>> {
        self.input_rx.clone()
    }

    pub fn active_session(&self) -> Option<MoonlightActiveSession> {
        self.active_session.lock().unwrap().clone()
    }

    pub fn clear_current_game(&self) {
        self.current_game_id
            .current_game_id
            .store(0, Ordering::Relaxed);
    }

    /// Hot-reload the published Moonlight `/applist` and `/appasset` entries without restarting.
    pub fn update_apps(&self, apps: Vec<MoonlightAppEntry>) {
        let count = apps.len();
        *self.current_game_id.apps.write().unwrap() = apps;
        info!(count, "hot-reloaded Moonlight published app list");
    }

    pub fn current_video_params(&self) -> VideoStreamParams {
        self.video.current_params()
    }

    pub fn update_video_tuning(
        &self,
        pacing_fraction: Option<f64>,
        max_pacing_us: Option<u64>,
        fec_percentage: Option<u8>,
        min_required_fec_packets: Option<usize>,
    ) -> VideoStreamParams {
        self.video.update_live_params(
            pacing_fraction,
            max_pacing_us,
            fec_percentage,
            min_required_fec_packets,
        )
    }

    pub fn set_video_send_buffer_bytes(&self, bytes: i32) {
        self.video.set_send_buffer_bytes(bytes);
    }

    pub fn paired_clients(&self) -> Vec<crate::identity::PairedClientRecord> {
        self.identity.list_paired_clients()
    }

    pub fn unpair_client(&self, unique_id: &str) -> Result<bool> {
        self.identity.remove_paired_client(unique_id)
    }

    pub fn disconnect_active_session(&self) {
        self.video.clear_session();
        self.audio.clear_session();
        self.control.clear_session();
        self.clear_current_game();
        if let Some(prev) = self.active_session.lock().unwrap().take() {
            let _ = self.event_tx.send(MoonlightEvent::SessionEnded {
                session_id: prev.session_id,
                reason: DisconnectReason::Normal,
            });
        }
    }

    pub fn send_video_frame(
        &self,
        payload: &[u8],
        is_keyframe: bool,
        render_done_us: u64,
        host_processing_us: u64,
    ) -> Result<VideoSendResult> {
        self.video
            .send_frame(payload, is_keyframe, render_done_us, host_processing_us)
    }

    pub fn send_audio_opus(&self, opus_payload: &[u8], frame_samples: u16) -> Result<()> {
        self.audio.send_opus(opus_payload, frame_samples)
    }

    pub fn send_haptic_feedback(&self, feedback: HapticFeedback) {
        self.control.send_rumble(feedback);
    }

    pub fn send_hdr_mode(&self, enabled: bool, metadata: HdrMetadata) {
        self.control.send_hdr_mode(enabled, metadata);
    }

    pub fn poll_events(&self) -> Vec<MoonlightEvent> {
        // Translate control signals into MoonlightEvents first.
        while let Ok(sig) = self.control_signal_rx.try_recv() {
            match sig {
                ControlSignal::ClientConnected(_) => {}
                ControlSignal::ClientDisconnected => {
                    self.video.clear_session();
                    self.audio.clear_session();
                    if let Some(prev) = self.active_session.lock().unwrap().take() {
                        let _ = self.event_tx.send(MoonlightEvent::SessionEnded {
                            session_id: prev.session_id,
                            reason: DisconnectReason::Normal,
                        });
                    }
                }
                ControlSignal::IdrRequested => {
                    let _ = self.event_tx.send(MoonlightEvent::IdrRequested);
                }
                ControlSignal::FrameFecLoss {
                    frame_index,
                    missing_packets,
                } => {
                    let _ = self.event_tx.send(MoonlightEvent::FrameFecLoss {
                        frame_index,
                        missing_packets,
                    });
                }
            }
        }

        let mut events = Vec::new();
        while let Ok(ev) = self.event_rx.try_recv() {
            events.push(ev);
        }
        events
    }

    pub fn shutdown(&self) {
        self.video.shutdown();
        self.audio.shutdown();
        self.control.shutdown();
        self._rtsp.shutdown();
        self._http.shutdown();
    }
}
