//! Audio passthrough for NanoKVM Go consoles on Linux.
//!
//! The Go's web UI plays the target machine's audio and sends the microphone over a WebRTC peer
//! connection. WebKitGTK as shipped by Linux distributions has no WebRTC, so in a console webview
//! the page can't do that. Instead the app makes the same connection itself, with the console's
//! login: it opens the page's signalling WebSocket (`/api/stream/h264/webrtc`), offers one
//! send/receive Opus audio track (`audio-offer`, then `audio-answer` / `audio-candidate`), plays
//! what arrives through PulseAudio (or PipeWire's PulseAudio service) and sends the default
//! microphone back. Only audio is negotiated; the console's video is unaffected.
//!
//! The Go only sends packets while the target machine plays something, and only routes audio to
//! and from the target if its virtual audio device (Settings > Device > Virtual Audio) is on.

use bytes::Bytes;
use futures_util::{SinkExt, StreamExt};
use opus::{Application, Channels, Decoder, Encoder};
use psimple::Simple;
use pulse::{
    def::BufferAttr,
    sample::{Format, Spec},
    stream::Direction,
};
use rtc::{
    media::Sample,
    media_stream::MediaStreamTrack,
    rtp_transceiver::{
        rtp_sender::{RTCRtpCodec, RTCRtpCodecParameters, RTCRtpCodingParameters, RTCRtpEncodingParameters, RtpCodecKind},
        RTCRtpTransceiverDirection, RTCRtpTransceiverInit,
    },
};
use serde::Serialize;
use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc as std_mpsc, Arc, Mutex,
    },
    time::{Duration, Instant},
};
use tokio::sync::{mpsc, watch};
use tokio_tungstenite::tungstenite::{client::IntoClientRequest, http::HeaderValue, Message};
use webrtc::{
    media_stream::{
        track_local::{static_sample::TrackLocalStaticSample, TrackLocal},
        track_remote::{TrackRemote, TrackRemoteEvent},
    },
    peer_connection::{
        register_default_interceptors, MediaEngine, PeerConnection, PeerConnectionBuilder,
        PeerConnectionEventHandler, RTCConfigurationBuilder, RTCIceCandidateInit, RTCIceGatheringState,
        RTCPeerConnectionState, RTCSessionDescription, Registry,
    },
};

use crate::tls::Tls;

const RATE: u32 = 48_000;
/// 20 ms of 48 kHz stereo: what the Go sends per packet, and what the microphone is cut into.
const FRAME: usize = 960;
const FRAME_BYTES: usize = FRAME * 2 * 2;
const OPUS_PT: u8 = 111;
const APP_NAME: &str = "NanoKVM Control";

/// What the user switched on for a console.
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub struct Want {
    pub speaker: bool,
    pub mic: bool,
}

impl Want {
    fn any(self) -> bool {
        self.speaker || self.mic
    }
}

/// A console's audio state, as shown in the UI.
#[derive(Clone, Serialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct Status {
    pub id: String,
    pub speaker: bool,
    pub mic: bool,
    /// "off", "connecting", "on" or "error".
    pub state: &'static str,
    /// Why audio stopped, or why one direction was refused.
    pub error: String,
}

impl Status {
    pub fn off(id: &str) -> Self {
        Status { id: id.to_string(), speaker: false, mic: false, state: "off", error: String::new() }
    }
}

/// Where and how to reach a Go, taken from its open console.
pub struct Conn {
    /// `https://host[:port]` (or http).
    pub origin: String,
    /// The console's `nano-kvm-token` session cookie.
    pub token: String,
    /// The device's pinned certificate, if any.
    pub fingerprint: Option<String>,
    /// Device name, for the sound server's stream names.
    pub name: String,
    /// Called once the device has taken the audio connection. The Go runs one video stream, in the
    /// mode of the viewer that connected last, so opening this connection's signalling socket (the
    /// WebRTC one) pauses the console's Direct-mode video ("Another video mode is playing"). Audio
    /// keeps flowing when a Direct viewer connects after it, so this reconnects the console.
    pub on_connected: Box<dyn FnOnce() + Send + Sync>,
}

pub type Report = Arc<dyn Fn(Status) + Send + Sync>;

struct Session {
    want: watch::Sender<Want>,
    task: tokio::task::JoinHandle<()>,
    status: Arc<Mutex<Status>>,
}

/// Audio sessions of open consoles, by device id.
#[derive(Default)]
pub struct Sessions(Mutex<HashMap<String, Session>>);

impl Sessions {
    /// The current state of a console's audio.
    pub fn status(&self, id: &str) -> Status {
        match self.0.lock().unwrap().get(id) {
            Some(s) => s.status.lock().unwrap().clone(),
            None => Status::off(id),
        }
    }

    /// Changes what a running session does. Returns false if there is none (start one with `start`).
    pub fn update(&self, id: &str, want: Want) -> bool {
        let mut map = self.0.lock().unwrap();
        match map.get(id) {
            Some(s) if !s.task.is_finished() => {
                if !want.any() {
                    map.remove(id);
                    // Dropping the sender ends the session (it cleans up after itself).
                } else {
                    let _ = s.want.send(want);
                }
                true
            }
            _ => !want.any(),
        }
    }

    /// Starts a console's audio.
    pub fn start(&self, id: &str, conn: Conn, want: Want, report: Report) {
        let (tx, rx) = watch::channel(want);
        let status = Arc::new(Mutex::new(Status {
            id: id.to_string(),
            speaker: want.speaker,
            mic: want.mic,
            state: "connecting",
            error: String::new(),
        }));
        let reporter: Report = {
            let status = status.clone();
            Arc::new(move |s: Status| {
                *status.lock().unwrap() = s.clone();
                report(s);
            })
        };
        let initial = status.lock().unwrap().clone();
        reporter(initial);
        let id_owned = id.to_string();
        let task = tokio::spawn(async move {
            let mut ctx = Ctx { id: id_owned.clone(), report: reporter.clone(), error: String::new() };
            let result = run(conn, rx, &mut ctx).await;
            let mut end = Status::off(&id_owned);
            if let Err(e) = result {
                eprintln!("[audio] {id_owned}: {e}");
                end.state = "error";
                end.error = e;
            }
            reporter(end);
        });
        if let Some(old) = self.0.lock().unwrap().insert(id.to_string(), Session { want: tx, task, status }) {
            old.task.abort();
        }
    }

    /// Ends a console's audio (its console closed).
    pub fn stop(&self, id: &str) {
        // Dropping the session's sender makes it clean up and end.
        self.0.lock().unwrap().remove(id);
    }
}

struct Ctx {
    id: String,
    report: Report,
    /// A direction the device refused (shown while the other one keeps running).
    error: String,
}

impl Ctx {
    fn report(&self, want: Want, state: &'static str) {
        (self.report)(Status {
            id: self.id.clone(),
            speaker: want.speaker,
            mic: want.mic,
            state,
            error: self.error.clone(),
        });
    }
}

/// What the Go's virtual audio device currently passes through.
#[derive(Clone, Copy)]
struct Caps {
    speaker: bool,
    mic: bool,
}

async fn caps(http: &reqwest::Client, conn: &Conn) -> Result<Caps, String> {
    let resp = http
        .get(format!("{}/api/vm/device/virtual", conn.origin))
        .header("cookie", cookie(conn))
        .send()
        .await
        .map_err(|e| format!("Could not reach the device ({e})"))?;
    let body: serde_json::Value = resp.json().await.map_err(|e| format!("Unexpected reply from the device ({e})"))?;
    if body["code"].as_i64() != Some(0) {
        return Err("The device refused the request. Log in to its console again.".into());
    }
    let data = &body["data"];
    Ok(Caps {
        speaker: data["isSpeakerEnabled"].as_bool().unwrap_or(false),
        mic: data["isMicEnabled"].as_bool().unwrap_or(false),
    })
}

fn cookie(conn: &Conn) -> String {
    format!("nano-kvm-token={}; nano-kvm-auth=1", conn.token)
}

/// The local address the device is reached from (so only that interface is offered to it).
fn local_ip(origin: &str) -> Result<std::net::IpAddr, String> {
    let url = tauri::Url::parse(origin).map_err(|e| e.to_string())?;
    let host = url.host_str().ok_or("The address has no host")?.trim_matches(['[', ']']);
    let target = std::net::ToSocketAddrs::to_socket_addrs(&(host, 9))
        .ok()
        .and_then(|mut addrs| addrs.next())
        .ok_or_else(|| format!("Could not resolve {host}"))?;
    let bind = if target.is_ipv6() { "[::]:0" } else { "0.0.0.0:0" };
    let socket = std::net::UdpSocket::bind(bind).map_err(|e| e.to_string())?;
    socket.connect(target).map_err(|e| format!("No route to the device ({e})"))?;
    Ok(socket.local_addr().map_err(|e| e.to_string())?.ip())
}

fn opus_codec() -> RTCRtpCodec {
    RTCRtpCodec {
        mime_type: "audio/opus".to_owned(),
        clock_rate: RATE,
        channels: 2,
        sdp_fmtp_line: "minptime=10;useinbandfec=1".to_owned(),
        rtcp_feedback: vec![],
    }
}

/// Peer connection events the session waits for.
struct Handler {
    gathered: mpsc::Sender<()>,
    state: mpsc::UnboundedSender<RTCPeerConnectionState>,
    tracks: mpsc::UnboundedSender<Arc<dyn TrackRemote>>,
}

#[async_trait::async_trait]
impl PeerConnectionEventHandler for Handler {
    async fn on_ice_gathering_state_change(&self, state: RTCIceGatheringState) {
        if state == RTCIceGatheringState::Complete {
            let _ = self.gathered.try_send(());
        }
    }

    async fn on_connection_state_change(&self, state: RTCPeerConnectionState) {
        let _ = self.state.send(state);
    }

    async fn on_track(&self, track: Arc<dyn TrackRemote>) {
        let _ = self.tracks.send(track);
    }
}

fn signal(event: &str, data: String) -> Message {
    Message::text(serde_json::json!({ "event": event, "data": data }).to_string())
}

async fn run(mut conn: Conn, mut want_rx: watch::Receiver<Want>, ctx: &mut Ctx) -> Result<(), String> {
    let tls = Tls::new(conn.fingerprint.clone())?;
    let http = tls.http()?;
    let caps = caps(&http, &conn).await.map_err(|e| tls.explain(e))?;
    let mut want = *want_rx.borrow_and_update();
    let want = &mut want;
    check_caps(want, caps, ctx)?;

    let ip = local_ip(&conn.origin)?;
    let mut media = MediaEngine::default();
    media
        .register_codec(
            RTCRtpCodecParameters { rtp_codec: opus_codec(), payload_type: OPUS_PT },
            RtpCodecKind::Audio,
        )
        .map_err(|e| e.to_string())?;
    let registry = register_default_interceptors(Registry::new(), &mut media).map_err(|e| e.to_string())?;
    let (gathered_tx, mut gathered_rx) = mpsc::channel(1);
    let (state_tx, mut state_rx) = mpsc::unbounded_channel();
    let (track_tx, mut track_rx) = mpsc::unbounded_channel();
    let pc = PeerConnectionBuilder::new()
        .with_configuration(RTCConfigurationBuilder::new().build())
        .with_media_engine(media)
        .with_interceptor_registry(registry)
        .with_handler(Arc::new(Handler { gathered: gathered_tx, state: state_tx, tracks: track_tx }))
        .with_udp_addrs(vec![format!("{}:0", if ip.is_ipv6() { format!("[{ip}]") } else { ip.to_string() })])
        .build()
        .await
        .map_err(|e| format!("Could not set up audio ({e})"))?;
    let result = session(&mut conn, &tls, &pc, &mut want_rx, want, caps, ctx, &mut gathered_rx, &mut state_rx, &mut track_rx).await;
    let _ = pc.close().await;
    result
}

/// Drops a direction the device doesn't pass through, with a message; fails if none is left.
fn check_caps(want: &mut Want, caps: Caps, ctx: &mut Ctx) -> Result<(), String> {
    let mut refused = Vec::new();
    if want.speaker && !caps.speaker {
        want.speaker = false;
        refused.push("speaker");
    }
    if want.mic && !caps.mic {
        want.mic = false;
        refused.push("microphone");
    }
    if refused.is_empty() {
        return Ok(());
    }
    ctx.error = format!(
        "The device's virtual {} is off. Turn it on in the NanoKVM's settings (Device > Virtual Audio), then try again.",
        refused.join(" and ")
    );
    if want.any() {
        Ok(())
    } else {
        Err(ctx.error.clone())
    }
}

#[allow(clippy::too_many_arguments)]
async fn session(
    conn: &mut Conn,
    tls: &Tls,
    pc: &impl PeerConnection,
    want_rx: &mut watch::Receiver<Want>,
    want: &mut Want,
    caps: Caps,
    ctx: &mut Ctx,
    gathered_rx: &mut mpsc::Receiver<()>,
    state_rx: &mut mpsc::UnboundedReceiver<RTCPeerConnectionState>,
    track_rx: &mut mpsc::UnboundedReceiver<Arc<dyn TrackRemote>>,
) -> Result<(), String> {
    // Our microphone track (sends nothing until the microphone is on).
    let ssrc: u32 = rand::random();
    let track = Arc::new(
        TrackLocalStaticSample::new(
            Instant::now(),
            MediaStreamTrack::new(
                "nanokvm-control".to_owned(),
                "microphone".to_owned(),
                "microphone".to_owned(),
                RtpCodecKind::Audio,
                vec![RTCRtpEncodingParameters {
                    rtp_coding_parameters: RTCRtpCodingParameters { ssrc: Some(ssrc), ..Default::default() },
                    codec: opus_codec(),
                    ..Default::default()
                }],
            ),
        )
        .map_err(|e| e.to_string())?,
    );
    let transceiver = pc
        .add_transceiver_from_track(
            Arc::clone(&track) as Arc<dyn TrackLocal>,
            Some(RTCRtpTransceiverInit { direction: RTCRtpTransceiverDirection::Sendrecv, ..Default::default() }),
        )
        .await
        .map_err(|e| e.to_string())?;

    // The page's signalling socket, with the console's login.
    let ws_url = format!("{}/api/stream/h264/webrtc", conn.origin.replacen("http", "ws", 1));
    let mut request = ws_url.into_client_request().map_err(|e| e.to_string())?;
    let headers = request.headers_mut();
    headers.insert("cookie", HeaderValue::from_str(&cookie(conn)).map_err(|e| e.to_string())?);
    headers.insert("origin", HeaderValue::from_str(&conn.origin).map_err(|e| e.to_string())?);
    let connector = if conn.origin.starts_with("https://") {
        Some(tokio_tungstenite::Connector::Rustls(tls.config.clone()))
    } else {
        Some(tokio_tungstenite::Connector::Plain)
    };
    let (ws, _) = tokio::time::timeout(
        Duration::from_secs(15),
        tokio_tungstenite::connect_async_tls_with_config(request, None, false, connector),
    )
    .await
    .map_err(|_| "Timed out connecting to the device".to_string())?
    .map_err(|e| tls.explain(format!("Could not connect to the device ({e})")))?;
    let (mut ws_tx, mut ws_rx) = ws.split();

    // Offer with all our candidates in it (they're local addresses, gathered at once).
    let offer = pc.create_offer(None).await.map_err(|e| e.to_string())?;
    pc.set_local_description(offer).await.map_err(|e| e.to_string())?;
    let _ = tokio::time::timeout(Duration::from_secs(3), gathered_rx.recv()).await;
    let local = pc.local_description().await.ok_or("No local description")?;
    let offer_json = serde_json::to_string(&local).map_err(|e| e.to_string())?;
    ws_tx.send(signal("audio-offer", offer_json)).await.map_err(|e| e.to_string())?;

    let speaker_on = Arc::new(AtomicBool::new(want.speaker));
    let (play_tx, play_rx) = std_mpsc::sync_channel::<Bytes>(8);
    {
        let name = format!("{} (speaker)", conn.name);
        std::thread::spawn(move || playback(&name, play_rx));
    }
    let (mic_tx, mut mic_rx) = mpsc::channel::<Result<Bytes, String>>(16);
    let mut mic: Option<Arc<AtomicBool>> = None;
    let start_mic = |name: &str| {
        let stop = Arc::new(AtomicBool::new(false));
        let (stop2, tx, name) = (stop.clone(), mic_tx.clone(), format!("{name} (microphone)"));
        std::thread::spawn(move || capture(&name, &stop2, &tx));
        stop
    };
    if want.mic {
        mic = Some(start_mic(&conn.name));
    }

    let mut answered = false;
    let mut pending: Vec<RTCIceCandidateInit> = Vec::new();
    let mut payload_type = OPUS_PT;
    let mut heartbeat = tokio::time::interval(Duration::from_secs(60));
    heartbeat.tick().await;
    let connect_deadline = tokio::time::sleep(Duration::from_secs(20));
    tokio::pin!(connect_deadline);
    let mut connected = false;
    // Whether the last microphone frame went out (logged when that changes).
    let mut mic_logged: Option<bool> = None;

    let result = loop {
        tokio::select! {
            msg = ws_rx.next() => {
                let text = match msg {
                    Some(Ok(Message::Text(t))) => t.to_string(),
                    Some(Ok(Message::Close(_))) | None => break Err("The device closed the audio connection".into()),
                    Some(Err(e)) => break Err(format!("Audio connection lost ({e})")),
                    Some(Ok(_)) => continue,
                };
                let Ok(msg) = serde_json::from_str::<serde_json::Value>(&text) else { continue };
                let data = msg["data"].as_str().unwrap_or("");
                match msg["event"].as_str().unwrap_or("") {
                    "audio-answer" => {
                        let answer: RTCSessionDescription = match serde_json::from_str(data) {
                            Ok(a) => a,
                            Err(e) => break Err(format!("Unexpected answer from the device ({e})")),
                        };
                        if let Err(e) = pc.set_remote_description(answer).await {
                            break Err(format!("The device's audio answer was not accepted ({e})"));
                        }
                        answered = true;
                        let reconnect = std::mem::replace(&mut conn.on_connected, Box::new(|| {}));
                        reconnect();
                        for c in pending.drain(..) {
                            let _ = pc.add_ice_candidate(c).await;
                        }
                        if let Ok(Some(sender)) = transceiver.sender().await {
                            if let Ok(params) = sender.get_parameters().await {
                                if let Some(c) = params.rtp_parameters.codecs.first() {
                                    payload_type = c.payload_type;
                                }
                            }
                        }
                    }
                    "audio-candidate" => {
                        let Ok(c) = serde_json::from_str::<RTCIceCandidateInit>(data) else { continue };
                        if c.candidate.is_empty() {
                            continue;
                        }
                        if answered {
                            let _ = pc.add_ice_candidate(c).await;
                        } else {
                            pending.push(c);
                        }
                    }
                    _ => {}
                }
            }
            Some(state) = state_rx.recv() => match state {
                RTCPeerConnectionState::Connected => {
                    eprintln!("[audio] {}: connected", ctx.id);
                    connected = true;
                    ctx.report(*want, "on");
                }
                RTCPeerConnectionState::Failed => break Err("The audio connection to the device failed".into()),
                RTCPeerConnectionState::Closed => break Err("The audio connection closed".into()),
                _ => {}
            },
            Some(remote) = track_rx.recv() => {
                let (tx, on) = (play_tx.clone(), speaker_on.clone());
                tokio::spawn(async move {
                    while let Some(event) = remote.poll().await {
                        if let TrackRemoteEvent::OnRtpPacket(packet) = event {
                            if on.load(Ordering::Relaxed) && !packet.payload.is_empty() {
                                // Full queue: drop rather than fall behind.
                                let _ = tx.try_send(packet.payload.clone());
                            }
                        }
                    }
                });
            }
            Some(frame) = mic_rx.recv() => match frame {
                Ok(data) => {
                    if connected && mic.is_some() {
                        let sample = Sample { data, duration: Duration::from_millis(20), ..Sample::new(Instant::now()) };
                        let sent = track.sample_writer(ssrc, payload_type).write_sample(&sample).await;
                        if mic_logged != Some(sent.is_ok()) {
                            match &sent {
                                Ok(()) => eprintln!("[audio] {}: sending the microphone", ctx.id),
                                Err(e) => eprintln!("[audio] {}: could not send the microphone ({e})", ctx.id),
                            }
                            mic_logged = Some(sent.is_ok());
                        }
                    }
                }
                Err(e) => {
                    if let Some(stop) = mic.take() {
                        stop.store(true, Ordering::Relaxed);
                    }
                    want.mic = false;
                    ctx.error = e;
                    if !want.any() {
                        break Err(ctx.error.clone());
                    }
                    ctx.report(*want, if connected { "on" } else { "connecting" });
                }
            },
            changed = want_rx.changed() => {
                if changed.is_err() {
                    break Ok(()); // switched off or console closed
                }
                let mut next = *want_rx.borrow_and_update();
                ctx.error.clear();
                if let Err(e) = check_caps(&mut next, caps, ctx) {
                    break Err(e);
                }
                speaker_on.store(next.speaker, Ordering::Relaxed);
                match (next.mic, mic.is_some()) {
                    (true, false) => mic = Some(start_mic(&conn.name)),
                    (false, true) => {
                        if let Some(stop) = mic.take() {
                            stop.store(true, Ordering::Relaxed);
                        }
                    }
                    _ => {}
                }
                *want = next;
                ctx.report(*want, if connected { "on" } else { "connecting" });
            }
            _ = heartbeat.tick() => {
                let _ = ws_tx.send(signal("heartbeat", String::new())).await;
            }
            _ = &mut connect_deadline, if !connected => {
                break Err("The device did not complete the audio connection".into());
            }
        }
    };
    if let Some(stop) = mic.take() {
        stop.store(true, Ordering::Relaxed);
    }
    let _ = ws_tx.send(Message::Close(None)).await;
    result
}

fn spec() -> Spec {
    Spec { format: Format::S16le, channels: 2, rate: RATE }
}

/// Plays received Opus packets until the session ends (the sender is dropped).
fn playback(name: &str, rx: std_mpsc::Receiver<Bytes>) {
    let Ok(mut decoder) = Decoder::new(RATE, Channels::Stereo) else { return };
    let mut out: Option<Simple> = None;
    let mut pcm = vec![0i16; 5760 * 2];
    let mut bytes = Vec::with_capacity(pcm.len() * 2);
    // About 60 ms of buffering in the sound server: low delay, few dropouts on a LAN.
    let attr = BufferAttr {
        maxlength: u32::MAX,
        tlength: (FRAME_BYTES * 3) as u32,
        prebuf: u32::MAX,
        minreq: u32::MAX,
        fragsize: u32::MAX,
    };
    loop {
        let packet = match rx.recv_timeout(Duration::from_secs(5)) {
            Ok(p) => p,
            Err(std_mpsc::RecvTimeoutError::Timeout) => {
                // Silence (the device sends nothing then): close the stream until sound returns.
                out = None;
                continue;
            }
            Err(std_mpsc::RecvTimeoutError::Disconnected) => break,
        };
        let Ok(samples) = decoder.decode(&packet, &mut pcm, false) else { continue };
        bytes.clear();
        for s in &pcm[..samples * 2] {
            bytes.extend_from_slice(&s.to_le_bytes());
        }
        if out.is_none() {
            out = Simple::new(None, APP_NAME, Direction::Playback, None, name, &spec(), None, Some(&attr)).ok();
        }
        if let Some(stream) = &out {
            if stream.write(&bytes).is_err() {
                out = None;
            }
        }
    }
}

/// Records the default microphone and sends it Opus-encoded, until `stop` is set.
fn capture(name: &str, stop: &AtomicBool, tx: &mpsc::Sender<Result<Bytes, String>>) {
    let attr = BufferAttr {
        maxlength: u32::MAX,
        tlength: u32::MAX,
        prebuf: u32::MAX,
        minreq: u32::MAX,
        fragsize: FRAME_BYTES as u32,
    };
    let rec = match Simple::new(None, APP_NAME, Direction::Record, None, name, &spec(), None, Some(&attr)) {
        Ok(r) => r,
        Err(e) => {
            let _ = tx.blocking_send(Err(format!("Could not open the microphone ({e})")));
            return;
        }
    };
    let mut encoder = match Encoder::new(RATE, Channels::Stereo, Application::Voip) {
        Ok(e) => e,
        Err(e) => {
            let _ = tx.blocking_send(Err(format!("Could not set up the microphone ({e})")));
            return;
        }
    };
    let mut buf = vec![0u8; FRAME_BYTES];
    let mut pcm = vec![0i16; FRAME * 2];
    let mut out = vec![0u8; 4000];
    while !stop.load(Ordering::Relaxed) {
        if let Err(e) = rec.read(&mut buf) {
            let _ = tx.blocking_send(Err(format!("The microphone stopped ({e})")));
            return;
        }
        for (s, b) in pcm.iter_mut().zip(buf.chunks_exact(2)) {
            *s = i16::from_le_bytes([b[0], b[1]]);
        }
        let Ok(n) = encoder.encode(&pcm, &mut out) else { continue };
        if tx.blocking_send(Ok(Bytes::copy_from_slice(&out[..n]))).is_err() {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx() -> Ctx {
        Ctx { id: "d".into(), report: Arc::new(|_| {}), error: String::new() }
    }

    #[test]
    fn drops_directions_the_device_does_not_pass_through() {
        let mut c = ctx();
        let mut want = Want { speaker: true, mic: true };
        check_caps(&mut want, Caps { speaker: true, mic: false }, &mut c).unwrap();
        assert_eq!(want, Want { speaker: true, mic: false });
        assert!(c.error.contains("microphone"));

        let mut c = ctx();
        let mut want = Want { speaker: true, mic: false };
        assert!(check_caps(&mut want, Caps { speaker: false, mic: true }, &mut c).is_err());
    }

    #[test]
    fn finds_the_local_address_towards_a_device() {
        assert!(local_ip("https://127.0.0.1").unwrap().is_loopback());
    }
}
