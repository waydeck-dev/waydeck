use std::net::SocketAddr;
use std::sync::Arc;

use anyhow::Result;
use crossbeam_channel::Receiver;
use waydeck_compat_moonlight::{
    MoonlightConfig, MoonlightEvent, MoonlightServer,
};
use waydeck_proto::{
    AppLifecycleState, AppList, AppStatus, HapticFeedback, HdrMetadata, InputEvent,
    ServerCapabilities, ServerTelemetry,
};

use crate::encode::EncodedVideoFrame;
use crate::transport::{
    EncodedAudioPacket, SendVideoStats, SessionConfig, SessionTransport, TransportCapabilities,
    TransportEvent,
};

/// `SessionTransport` adapter wrapping `waydeck-compat-moonlight` so Moonlight
/// connects directly to Waydeck's zero-copy Vulkan + Smithay + PipeWire + uinput core.
pub struct MoonlightTransport {
    server: Arc<MoonlightServer>,
    server_caps: ServerCapabilities,
}

impl MoonlightTransport {
    pub fn start(cfg: MoonlightConfig, server_caps: ServerCapabilities) -> Result<Self> {
        let server = Arc::new(MoonlightServer::start(cfg)?);
        Ok(Self {
            server,
            server_caps,
        })
    }

    pub fn server_arc(&self) -> Arc<MoonlightServer> {
        Arc::clone(&self.server)
    }
}

impl SessionTransport for MoonlightTransport {
    fn server_capabilities(&self) -> ServerCapabilities {
        self.server_caps
    }

    fn active_session(&self) -> Option<SessionConfig> {
        self.server.active_session().map(|s| SessionConfig {
            session_id: s.session_id,
            peer: s.peer,
            client_name: s.client_name,
            width: s.width,
            height: s.height,
            fps_num: s.fps_num,
            fps_den: s.fps_den,
            codec: s.codec,
            pixel_format: s.pixel_format,
            bitrate_kbps: s.bitrate_kbps,
            mtu: s.mtu,
            audio_enabled: true,
            audio_frame_duration: s.audio_frame_duration,
            capabilities: TransportCapabilities {
                vsync_phase_feedback: false,
                intra_refresh: false,
                five_stage_telemetry: false,
                dynamic_bitrate_hint: false,
                rumble_feedback: true,
                adaptive_fec: true,
            },
        })
    }

    fn send_video_frame(&self, frame: &EncodedVideoFrame, _fec_m: u16) -> Result<SendVideoStats> {
        let res = self.server.send_video_frame(
            &frame.data,
            frame.is_keyframe,
            frame.render_done_us,
            frame.compute_us.saturating_add(frame.encode_us),
        )?;
        Ok(SendVideoStats {
            packets_sent: res.packets_sent,
            bytes_sent: res.bytes_sent,
            fec_k: res.fec_k,
            fec_m: res.fec_m,
        })
    }

    fn send_audio_packet(&self, packet: &EncodedAudioPacket) -> Result<()> {
        self.server
            .send_audio_opus(&packet.opus_payload, packet.frame_samples)
    }

    fn send_haptic_feedback(&self, feedback: HapticFeedback) -> Result<()> {
        self.server.send_haptic_feedback(feedback);
        Ok(())
    }

    fn send_hdr_mode(&self, enabled: bool, metadata: HdrMetadata) -> Result<()> {
        self.server.send_hdr_mode(enabled, metadata);
        Ok(())
    }

    fn send_telemetry(&self, _telemetry: ServerTelemetry) -> Result<()> {
        // Moonlight does not consume Waydeck's 5-stage telemetry packets;
        // per-frame host processing latency is already embedded in the 8-byte video frame header.
        Ok(())
    }

    fn send_app_list(&self, _peer: SocketAddr, _session_id: u16, _list: AppList) -> Result<()> {
        // Moonlight fetches app lists via HTTPS `GET /applist`.
        Ok(())
    }

    fn send_app_status(&self, status: AppStatus) -> Result<()> {
        if status.state == AppLifecycleState::Exited || status.state == AppLifecycleState::Failed {
            self.server.clear_current_game();
        }
        Ok(())
    }

    fn poll_events(&self) -> Vec<TransportEvent> {
        self.server
            .poll_events()
            .into_iter()
            .map(|ev| match ev {
                MoonlightEvent::LaunchApp { app_id } => TransportEvent::LaunchApp { app_id },
                MoonlightEvent::StopApp => TransportEvent::StopApp,
                MoonlightEvent::SessionStarted(s) => {
                    TransportEvent::SessionStarted(SessionConfig {
                        session_id: s.session_id,
                        peer: s.peer,
                        client_name: s.client_name,
                        width: s.width,
                        height: s.height,
                        fps_num: s.fps_num,
                        fps_den: s.fps_den,
                        codec: s.codec,
                        pixel_format: s.pixel_format,
                        bitrate_kbps: s.bitrate_kbps,
                        mtu: s.mtu,
                        audio_enabled: true,
                        audio_frame_duration: s.audio_frame_duration,
                        capabilities: TransportCapabilities {
                            vsync_phase_feedback: false,
                            intra_refresh: false,
                            five_stage_telemetry: false,
                            dynamic_bitrate_hint: false,
                            rumble_feedback: true,
                            adaptive_fec: true,
                        },
                    })
                }
                MoonlightEvent::SessionEnded { session_id, reason } => {
                    TransportEvent::SessionEnded { session_id, reason }
                }
                MoonlightEvent::IdrRequested => TransportEvent::VideoNack {
                    frame_id: 0,
                    missing_slices: 0,
                    request_idr: true,
                },
                MoonlightEvent::FrameFecLoss {
                    frame_index,
                    missing_packets,
                } => TransportEvent::VideoNack {
                    frame_id: frame_index,
                    missing_slices: missing_packets,
                    request_idr: false,
                },
            })
            .collect()
    }

    fn try_recv_input(&self) -> Option<Vec<InputEvent>> {
        self.server.input_receiver().try_recv().ok()
    }

    fn input_receiver(&self) -> Receiver<Vec<InputEvent>> {
        self.server.input_receiver()
    }

    fn shutdown(&self) {
        self.server.shutdown();
    }

    fn local_endpoint_label(&self) -> String {
        let p = self.server.ports();
        format!(
            "moonlight(http={}, https={}, rtsp={}, video={}, ctrl={}, audio={}, pin=127.0.0.1:{})",
            p.http, p.https, p.rtsp, p.video, p.control, p.audio, p.pin_admin
        )
    }
}
