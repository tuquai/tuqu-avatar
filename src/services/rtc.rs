use bytes::Bytes;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, atomic::{AtomicBool, Ordering}};
use std::process::Stdio;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use webrtc::media::Sample;
use webrtc::api::APIBuilder;
use webrtc::api::interceptor_registry::register_default_interceptors;
use webrtc::api::media_engine::{MIME_TYPE_H264, MIME_TYPE_OPUS, MIME_TYPE_VP8, MediaEngine};
use webrtc::api::setting_engine::SettingEngine;
use webrtc::data_channel::RTCDataChannel;
use webrtc::data_channel::data_channel_state::RTCDataChannelState;
use webrtc::dtls::extension::extension_use_srtp::SrtpProtectionProfile;
use webrtc::ice_transport::ice_server::RTCIceServer;
use webrtc::interceptor::registry::Registry;
use webrtc::peer_connection::RTCPeerConnection;
use webrtc::peer_connection::configuration::RTCConfiguration;
use webrtc::peer_connection::peer_connection_state::RTCPeerConnectionState;
use webrtc::peer_connection::sdp::session_description::RTCSessionDescription;
use webrtc::rtp_transceiver::rtp_codec::RTCRtpCodecCapability;
use webrtc::track::track_local::TrackLocal;
use webrtc::track::track_local::track_local_static_sample::TrackLocalStaticSample;

use crate::data::settings::LipSync;
use crate::session::{AvatarSession, SessionManager};
use crate::services::playback::{FRAME_TIME, MediaFrame, SAMPLES};

pub const MAX_OBSERVATION_BUFFER: usize = 16 * 1024;

/// Encodes one binary frame for the `camera-observation` DataChannel:
/// 14-byte little-endian header `<dIH` (`f64 observation_epoch`, `u32 pts`, `u16 caption_len`)
/// + `caption_len` bytes UTF-8 JSON (only on first non-filler frame)
/// + little-endian `i16` PCM bytes.
pub fn encode_observation_packet(
    observation_epoch: f64,
    pts: u32,
    caption_json: Option<&str>,
    pcm_s16le: &[u8],
) -> Vec<u8> {
    let caption_bytes = caption_json.map(|s| s.as_bytes()).unwrap_or(&[]);
    let cap_len = caption_bytes.len().min(u16::MAX as usize);
    let mut pkt = Vec::with_capacity(14 + cap_len + pcm_s16le.len());
    pkt.extend_from_slice(&observation_epoch.to_le_bytes());
    pkt.extend_from_slice(&pts.to_le_bytes());
    pkt.extend_from_slice(&(cap_len as u16).to_le_bytes());
    pkt.extend_from_slice(&caption_bytes[..cap_len]);
    pkt.extend_from_slice(pcm_s16le);
    pkt
}

pub async fn send_observation_packet(
    dc: &Arc<RTCDataChannel>,
    observation_epoch: f64,
    pts: u32,
    caption_json: Option<&str>,
    pcm_s16le: &[u8],
) -> bool {
    if dc.ready_state() != RTCDataChannelState::Open {
        return false;
    }
    if dc.buffered_amount().await >= MAX_OBSERVATION_BUFFER {
        return false;
    }
    let pkt = encode_observation_packet(observation_epoch, pts, caption_json, pcm_s16le);
    dc.send(&Bytes::from(pkt)).await.is_ok()
}

pub struct RtcManager {
    pcs: Mutex<HashMap<String, Arc<RTCPeerConnection>>>,
}

impl RtcManager {
    pub fn new() -> Self {
        Self {
            pcs: Mutex::new(HashMap::new()),
        }
    }

    pub async fn create_answer(
        self: &Arc<Self>,
        sessions: Arc<SessionManager>,
        session: Arc<AvatarSession>,
        offer_sdp: &str,
        ice: &[crate::services::turn::IceServer],
        separate_observation: bool,
    ) -> Result<(String, String), String> {
        if session.opt.lip_sync() != LipSync::Off {
            session.media.warm_ditto(); // ready by the time the viewer says something
        }
        let mut m = MediaEngine::default();
        m.register_default_codecs()
            .map_err(|e| format!("media engine codec registration failed: {e}"))?;
        let mut registry = Registry::new();
        registry = register_default_interceptors(registry, &mut m)
            .map_err(|e| format!("interceptor registration failed: {e}"))?;
        let mut settings = SettingEngine::default();
        // webrtc-srtp 0.14.0 derives keys with AES-128 and panics on the AES-256 profile.
        settings.set_srtp_protection_profiles(vec![
            SrtpProtectionProfile::Srtp_Aead_Aes_128_Gcm,
            SrtpProtectionProfile::Srtp_Aes128_Cm_Hmac_Sha1_80,
            SrtpProtectionProfile::Srtp_Aes128_Cm_Hmac_Sha1_32,
        ]);
        let api = APIBuilder::new()
            .with_media_engine(m)
            .with_interceptor_registry(registry)
            .with_setting_engine(settings)
            .build();

        let ice_servers = ice
            .iter()
            .map(|server| RTCIceServer {
                urls: server.urls.clone(),
                username: server.username.clone().unwrap_or_default(),
                credential: server.credential.clone().unwrap_or_default(),
            })
            .collect();
        let config = RTCConfiguration {
            ice_servers,
            ..Default::default()
        };

        let pc = Arc::new(
            api.new_peer_connection(config)
                .await
                .map_err(|e| format!("create peer connection failed: {e}"))?,
        );

        let sid = session.opt.sessionid.clone();

        // Choose a video codec advertised by the receiver.
        let audio_track = Arc::new(TrackLocalStaticSample::new(
            RTCRtpCodecCapability {
                mime_type: MIME_TYPE_OPUS.to_owned(),
                clock_rate: 48000, channels: 2,
                ..Default::default()
            },
            "audio".to_owned(),
            "livetalking".to_owned(),
        ));
        let audio_sender = pc
            .add_track(Arc::clone(&audio_track) as Arc<dyn TrackLocal + Send + Sync>)
            .await
            .map_err(|e| format!("add audio track failed: {e}"))?;

        let h264 = !offer_sdp.to_ascii_lowercase().contains("vp8/90000")
            && offer_sdp.to_ascii_lowercase().contains("h264/90000");
        let video_mime = if h264 {
            MIME_TYPE_H264
        } else {
            MIME_TYPE_VP8
        };
        let video_track = Arc::new(TrackLocalStaticSample::new(
            RTCRtpCodecCapability {
                mime_type: video_mime.to_owned(),
                clock_rate: 90000,
                sdp_fmtp_line: if h264 { "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42001f".into() } else { String::new() },
                ..Default::default()
            },
            "video".to_owned(),
            "livetalking".to_owned(),
        ));
        let video_sender = pc
            .add_track(Arc::clone(&video_track) as Arc<dyn TrackLocal + Send + Sync>)
            .await
            .map_err(|e| format!("add video track failed: {e}"))?;

        if separate_observation {
            session.set_separate_observation(true);
            let sess_dc = session.clone();
            pc.on_data_channel(Box::new(move |dc: Arc<RTCDataChannel>| {
                let sess_dc = sess_dc.clone();
                Box::pin(async move {
                    if dc.label() == "camera-observation" {
                        sess_dc.set_observation_channel(Some(dc));
                    }
                })
            }));
        }

        // Cleanup session when peer disconnects
        let mgr_weak = Arc::downgrade(self);
        let sid_close = sid.clone();
        let pc_close = Arc::downgrade(&pc);
        let media_session = Arc::downgrade(&session);
        let media_started = Arc::new(AtomicBool::new(false));
        let (stop_media, stop_receiver) = tokio::sync::watch::channel(false);
        pc.on_peer_connection_state_change(Box::new(move |s: RTCPeerConnectionState| {
            let mgr_weak = mgr_weak.clone();
            let sessions = sessions.clone();
            let sid_close = sid_close.clone();
            let pc_close = pc_close.clone();
            let media_session = media_session.clone();
            let media_started = media_started.clone();
            let audio = audio_track.clone();
            let video = video_track.clone();
            let stop_media = stop_media.clone();
            let stop_receiver = stop_receiver.clone();
            Box::pin(async move {
                if s == RTCPeerConnectionState::Connected && !media_started.swap(true, Ordering::AcqRel) {
                    if let Some(session) = media_session.upgrade() {
                        start_media(&session, audio, video, h264, stop_receiver);
                    }
                }
                if matches!(
                    s,
                    RTCPeerConnectionState::Failed | RTCPeerConnectionState::Closed
                ) {
                    let _ = stop_media.send(true);
                    if let Some(mgr) = mgr_weak.upgrade() {
                        mgr.pcs.lock().unwrap().remove(&sid_close);
                    }
                    sessions.remove_session(&sid_close);
                    if s == RTCPeerConnectionState::Failed {
                        if let Some(pc) = pc_close.upgrade() {
                            tokio::spawn(async move { let _ = pc.close().await; });
                        }
                    }
                }
            })
        }));

        let offer = RTCSessionDescription::offer(offer_sdp.to_string())
            .map_err(|e| format!("invalid offer sdp: {e}"))?;
        pc.set_remote_description(offer)
            .await
            .map_err(|e| format!("set_remote_description failed: {e}"))?;

        let answer = pc
            .create_answer(None)
            .await
            .map_err(|e| format!("create_answer failed: {e}"))?;
        let mut gather_complete = pc.gathering_complete_promise().await;
        pc.set_local_description(answer)
            .await
            .map_err(|e| format!("set_local_description failed: {e}"))?;

        // Wait briefly for ICE gathering (at most 1.5s so local tests stay snappy)
        let _ = tokio::time::timeout(std::time::Duration::from_millis(1500), gather_complete.recv()).await;

        let local_desc = pc
            .local_description()
            .await
            .ok_or_else(|| "missing local description".to_string())?;

        for sender in [audio_sender, video_sender] {
            tokio::spawn(async move {
                let mut rtcp = [0; 1500];
                while sender.read(&mut rtcp).await.is_ok() {}
            });
        }
        self.pcs.lock().unwrap().insert(sid, pc);
        Ok((local_desc.sdp, "answer".to_string()))
    }

    /// Whether this session's viewer has gone: its connection dropped (an OBS source deleted or
    /// a page killed without saying goodbye) and is only waiting for ICE to give up (~25 s).
    pub fn peer_gone(&self, sessionid: &str) -> bool {
        let pc = self.pcs.lock().unwrap().get(sessionid).cloned();
        pc.is_some_and(|pc| connection_gone(pc.connection_state()))
    }

    pub async fn end_session(&self, sessionid: &str) {
        let pc = self.pcs.lock().unwrap().remove(sessionid);
        if let Some(pc) = pc {
            let _ = pc.close().await;
        }
    }

    pub async fn shutdown(&self) {
        let all: Vec<Arc<RTCPeerConnection>> = self.pcs.lock().unwrap().drain().map(|(_, v)| v).collect();
        for pc in all {
            let _ = pc.close().await;
        }
    }
}

/// Disconnected counts: it is reported after seconds without a packet, and nothing comes back
/// from a closed browser source; a peer that only blinked reconnects with a new offer.
pub fn connection_gone(state: RTCPeerConnectionState) -> bool {
    matches!(
        state,
        RTCPeerConnectionState::Disconnected | RTCPeerConnectionState::Failed | RTCPeerConnectionState::Closed
    )
}

fn start_media(
    session: &Arc<AvatarSession>,
    audio: Arc<TrackLocalStaticSample>,
    video: Arc<TrackLocalStaticSample>,
    h264: bool,
    mut stop: tokio::sync::watch::Receiver<bool>,
) {
    let mut audio_frames = session.media.subscribe();
    let video_frames = session.media.subscribe();
    let dimensions = session.media.size();
    let frame = session.opt.frame;
    let encoding = session.opt.video.clone();
    crate::services::playback::SessionMedia::start_idle(session);
    let mut audio_stop = stop.clone();
    tokio::spawn(async move {
        tokio::select! {
            result = send_audio(&audio, &mut audio_frames) => {
                if let Err(err) = result { tracing::warn!("RTC audio ended: {err}"); }
            }
            _ = audio_stop.changed() => {}
        }
    });
    tokio::spawn(async move {
        tokio::select! {
            result = send_video(&video, video_frames, dimensions, frame, h264, &encoding) => {
                if let Err(err) = result { tracing::warn!("RTC video ended: {err}"); }
            }
            _ = stop.changed() => {}
        }
    });
}

#[link(name = "opus")]
unsafe extern "C" {
    fn opus_encoder_create(fs: i32, channels: i32, application: i32, error: *mut i32) -> *mut std::ffi::c_void;
    fn opus_encode_float(encoder: *mut std::ffi::c_void, pcm: *const f32, samples: i32, out: *mut u8, max: i32) -> i32;
    fn opus_encoder_destroy(encoder: *mut std::ffi::c_void);
}

struct OpusEncoder(std::ptr::NonNull<std::ffi::c_void>);

// Ownership is exclusive, and libopus does not tie an encoder to the creating thread.
unsafe impl Send for OpusEncoder {}

impl OpusEncoder {
    fn new() -> Result<Self, String> {
        let mut error = 0;
        // OPUS_APPLICATION_VOIP. RTP Opus timestamps use 48 kHz even with 16 kHz input.
        let pointer = unsafe { opus_encoder_create(16000, 1, 2048, &mut error) };
        std::ptr::NonNull::new(pointer).map(Self).ok_or_else(|| format!("Opus initialization: {error}"))
    }

    fn encode(&mut self, pcm: &[f32]) -> Result<Bytes, String> {
        let mut output = [0; 2000];
        let size = unsafe {
            opus_encode_float(self.0.as_ptr(), pcm.as_ptr(), pcm.len() as i32,
                output.as_mut_ptr(), output.len() as i32)
        };
        if size < 0 { return Err(format!("Opus encode: {size}")); }
        Ok(Bytes::copy_from_slice(&output[..size as usize]))
    }
}

impl Drop for OpusEncoder {
    fn drop(&mut self) {
        unsafe { opus_encoder_destroy(self.0.as_ptr()) };
    }
}

async fn send_audio(
    track: &TrackLocalStaticSample,
    frames: &mut tokio::sync::broadcast::Receiver<Arc<MediaFrame>>,
) -> Result<(), String> {
    let mut encoder = OpusEncoder::new()?;
    let mut dropped = 0u16;
    loop {
        match frames.recv().await {
            Ok(frame) => {
                let pcm = if frame.rtc_audio { &frame.pcm } else { &[0.0; SAMPLES] };
                for chunk in pcm.chunks_exact(SAMPLES / 2) {
                    track.write_sample(&Sample {
                        data: encoder.encode(chunk)?,
                        duration: FRAME_TIME / 2,
                        prev_dropped_packets: std::mem::take(&mut dropped),
                        ..Default::default()
                    }).await.map_err(|e| e.to_string())?;
                }
            }
            Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                dropped = dropped.saturating_add(skipped.saturating_mul(2).min(u16::MAX as u64) as u16);
            }
            Err(tokio::sync::broadcast::error::RecvError::Closed) => return Ok(()),
        }
    }
}

/// Bitrate and x264 effort of a viewer's video stream (config `video_kbps`, `video_kbps_max`,
/// `video_preset`).
#[derive(Debug, Clone)]
pub struct VideoEncoding {
    pub kbps: i64,
    pub max_kbps: i64,
    pub preset: String,
}

impl VideoEncoding {
    /// At most `cap` kbps, when there is one (settings 画质).
    pub fn capped(mut self, cap: Option<i64>) -> Self {
        if let Some(cap) = cap {
            self.kbps = self.kbps.min(cap);
            self.max_kbps = self.max_kbps.min(cap);
        }
        self
    }
}

/// FFmpeg encoder arguments for one RTC video stream. Without an explicit rate libvpx falls back
/// to its ~256 kbps default, which blurs the avatar's face.
pub fn video_encoder_args(h264: bool, enc: &VideoEncoding) -> Vec<String> {
    let mut args: Vec<String> = if h264 {
        ["-c:v", "libx264", "-profile:v", "baseline", "-tune", "zerolatency",
            "-preset", enc.preset.as_str(), "-x264-params", "aud=1:repeat-headers=1"]
            .map(String::from).to_vec()
    } else {
        ["-c:v", "libvpx", "-deadline", "realtime", "-cpu-used", "8", "-lag-in-frames", "0"]
            .map(String::from).to_vec()
    };
    args.extend([
        "-b:v".into(), format!("{}k", enc.kbps),
        "-maxrate".into(), format!("{}k", enc.max_kbps),
        "-bufsize".into(), format!("{}k", enc.max_kbps),
        "-f".into(), if h264 { "h264" } else { "ivf" }.into(),
    ]);
    args
}

async fn send_video(
    track: &TrackLocalStaticSample,
    mut frames: tokio::sync::broadcast::Receiver<Arc<MediaFrame>>,
    (width,height): (u32,u32),
    frame: crate::services::media::OutputFrame,
    h264: bool,
    encoding: &VideoEncoding,
) -> Result<(), String> {
    let mut ffmpeg = tokio::process::Command::new("ffmpeg");
    ffmpeg.args(["-loglevel", "error", "-f", "rawvideo", "-pix_fmt", "bgr24", "-s",
        &format!("{width}x{height}"), "-r", "25", "-i", "-", "-an", "-pix_fmt", "yuv420p",
        "-threads", "2", "-g", "25"]);
    ffmpeg.args(["-vf", &frame.filter()]);
    ffmpeg.args(video_encoder_args(h264, encoding));
    let mut child = ffmpeg.arg("pipe:1").stdin(Stdio::piped()).stdout(Stdio::piped())
        .kill_on_drop(true).spawn().map_err(|e| format!("start RTC video encoder: {e}"))?;
    let mut stdin = child.stdin.take().ok_or("missing encoder input")?;
    let mut stdout = child.stdout.take().ok_or("missing encoder output")?;
    let write = async {
        loop {
            match frames.recv().await {
                Ok(frame) => stdin.write_all(&frame.bgr).await.map_err(|e| e.to_string())?,
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(tokio::sync::broadcast::error::RecvError::Closed) => return Ok::<(), String>(()),
            }
        }
    };
    let read = async {
        if h264 {
            write_h264_samples(track, &mut stdout).await
        } else {
            let mut header = [0; 32];
            stdout.read_exact(&mut header).await.map_err(|e| e.to_string())?;
            if &header[..4] != b"DKIF" { return Err("invalid IVF video header".into()); }
            loop {
                let mut header = [0; 12];
                stdout.read_exact(&mut header).await.map_err(|e| e.to_string())?;
                let size = u32::from_le_bytes(header[..4].try_into().unwrap()) as usize;
                if size > 16 * 1024 * 1024 { return Err("invalid IVF frame length".into()); }
                let mut frame = vec![0; size];
                stdout.read_exact(&mut frame).await.map_err(|e| e.to_string())?;
                write_video_sample(track, frame.into()).await?;
            }
        }
    };
    tokio::select! { result = write => result, result = read => result }
}

async fn write_video_sample(track: &TrackLocalStaticSample, data: Bytes) -> Result<(), String> {
    track.write_sample(&Sample { data, duration: FRAME_TIME, ..Default::default() })
        .await.map_err(|e| e.to_string())
}

async fn write_h264_samples(
    track: &TrackLocalStaticSample, output: &mut tokio::process::ChildStdout,
) -> Result<(), String> {
    use bytes::{Buf, BytesMut};

    // x264 inserts an access unit delimiter before each picture. Keep it with its picture.
    let mut data = BytesMut::new();
    let mut scan = 0;
    let mut started = false;
    let mut chunk = [0; 16384];
    loop {
        let len = output.read(&mut chunk).await.map_err(|e| e.to_string())?;
        if len == 0 {
            if started && !data.is_empty() { write_video_sample(track, data.freeze()).await?; }
            return Ok(());
        }
        data.extend_from_slice(&chunk[..len]);
        while scan + 4 < data.len() {
            let found = data[scan..].starts_with(&[0,0,0,1]) && data[scan + 4] & 0x1f == 9;
            if found {
                if started {
                    write_video_sample(track, data.split_to(scan).freeze()).await?;
                } else {
                    data.advance(scan);
                    started = true;
                }
                scan = 4;
            } else {
                scan += 1;
            }
        }
        if data.len() > 16 * 1024 * 1024 {
            return Err("H.264 encoder exceeded access unit limit".into());
        }
    }
}

pub fn busy_offer_response() -> Value {
    json!({
        "code": -1,
        "busy": true,
        "msg": "主播正在和别人聊天，同时只能连一路，请先断开另一个"
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_dropped_connection_no_longer_holds_the_place() {
        for s in [
            RTCPeerConnectionState::Disconnected,
            RTCPeerConnectionState::Failed,
            RTCPeerConnectionState::Closed,
        ] {
            assert!(connection_gone(s), "{s:?}");
        }
        for s in [
            RTCPeerConnectionState::New,
            RTCPeerConnectionState::Connecting,
            RTCPeerConnectionState::Connected,
        ] {
            assert!(!connection_gone(s), "{s:?}: still joining or watching");
        }
    }
}
