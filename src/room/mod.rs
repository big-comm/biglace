//! Voice rooms: talk with the people of a group, like a Telegram or Jitsi
//! call, with no server in the middle of the sound.
//!
//! - Presence lives on the BigScale panel (who is in which group's room),
//!   refreshed every few seconds with signed requests.
//! - The sound goes straight between participants over the tailnet: everyone
//!   in a group reaches everyone else in it. Each pair keeps one TCP
//!   connection on the BigLace agent port (the lower address dials), signed
//!   with the device key and checked like a remote-screen request.
//! - The microphone is captured once and encoded as voice Opus (20 ms, DTX:
//!   tiny packets while you're silent, which also tells the others when
//!   you're talking), then sent to every peer in datagrams (see `voice`).
//!   Each peer's sound plays on its own stream through a jitter buffer;
//!   PipeWire mixes them. With bigsound installed, the default microphone
//!   already has noise reduction and echo cancellation.

use std::collections::{HashMap, HashSet};
use std::io::{BufReader, Write};
use std::net::{IpAddr, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use crate::invite::{self, Participant};
use crate::remote::{now_us, read_frame, write_frame, Kind};
use crate::tailscale::{self, Identity};

pub mod broadcast;
pub mod camera;
pub mod live_clip;
mod live_gpu;
pub mod live_picture;
#[cfg(target_os = "linux")]
pub mod microphone;
#[cfg(not(target_os = "linux"))]
#[path = "microphone/default_only.rs"]
pub mod microphone;
pub mod share_audio;
pub mod stage;
mod datagram;
mod layer_choice;
mod pacer;
mod resend;
mod voice;

/// Agent path to watch a screen shared with a room: `/v1/stage/<group>`.
pub const STAGE_PREFIX: &str = "/v1/stage/";

/// Agent path of a room connection: `/v1/room/<group>`.
pub const PATH_PREFIX: &str = "/v1/room/";
/// Presence refresh (the panel forgets a participant after 30 s).
const HEARTBEAT: Duration = Duration::from_secs(5);
/// "Talking" lasts this long after the last voice packet.
const TALKING_HOLD_US: u64 = 400_000;
/// Speaking this long after raising a hand lowers it: the floor was taken.
const HAND_LOWERS_AFTER_US: u64 = 2_000_000;
/// A peer that stops reading for this long is dropped.
const WRITE_TIMEOUT: Duration = Duration::from_secs(2);

/// The microphone (see [`microphone::follow`]).
fn mic_capture() -> String {
    format!("{} name=mic buffer-time=40000 latency-time=10000", microphone::SOURCE)
}

/// `capture` → voice Opus (mono 48 kHz, 20 ms frames, DTX).
fn mic_desc(capture: &str) -> String {
    format!("{capture} {MIC_CHAIN}")
}

const MIC_CHAIN: &str = "! audioconvert ! audioresample ! audio/x-raw,rate=48000,channels=1 \
     ! level name=level interval=50000000 post-messages=true \
     ! opusenc bitrate=64000 frame-size=20 audio-type=voice dtx=true \
     ! appsink name=asink sync=false max-buffers=50 drop=true";
/// A sound level older than this is silence (DTX: nothing arrives then).
pub const LEVEL_STALE_US: u64 = 250_000;
/// A level from here up shows the person as speaking.
const SPEAKING: f32 = 0.06;

/// Whether `level` (0–1, as [`level`] gives it) shows the person as speaking.
pub fn speaking(level: f32) -> bool {
    level >= SPEAKING
}

/// One participant, as the window shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemberView {
    pub user: String,
    pub device: String,
    /// Their tailnet address — what [`level`] takes.
    pub ip: String,
    pub me: bool,
    pub muted: bool,
    /// Sound path to them is up (always true for yourself).
    pub connected: bool,
    pub talking: bool,
    /// Showing their screen to the room.
    pub sharing: bool,
    /// Watching *our* screen (we're presenting), and the viewer's id.
    pub watching: Option<u64>,
    /// Controls our screen right now.
    pub controlling: bool,
    /// Their camera is on.
    pub camera: bool,
    /// Streaming the room live (on YouTube).
    pub live: bool,
    /// Their hand is up, since this time on our clock (µs): the room's
    /// queue to speak, in this order.
    pub hand: Option<u64>,
    /// Their BigLace shows a shared screen in its room tile without counting
    /// the tile as a watcher. Older ones would list every tile as one.
    pub tiles: bool,
    /// Their share gives us control as soon as we watch it.
    pub offers_control: bool,
    /// The share is between two people: it stays out of a live stream of the room.
    pub private_share: bool,
}

/// What the window learns about the room.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RoomEvent {
    /// In `group` with these people (or `None`: not in a room).
    State {
        group: Option<String>,
        /// A call with this person rather than a group's room.
        call_with: Option<String>,
        muted: bool,
        /// We're showing our screen.
        presenting: bool,
        members: Vec<MemberView>,
    },
    /// Someone watching our screen asks to control it.
    ControlRequest { viewer: u64, user: String },
    /// Something went wrong (shown once, the room may continue).
    Problem(String),
}

type Channel = (async_channel::Sender<RoomEvent>, async_channel::Receiver<RoomEvent>);

fn channel() -> &'static Channel {
    static CH: OnceLock<Channel> = OnceLock::new();
    CH.get_or_init(async_channel::unbounded)
}

/// Where the window listens for room changes.
pub fn events() -> async_channel::Receiver<RoomEvent> {
    channel().1.clone()
}

fn emit(e: RoomEvent) {
    let _ = channel().0.try_send(e);
}

fn room_view_listeners() -> &'static Mutex<Vec<async_channel::Sender<()>>> {
    static LISTENERS: OnceLock<Mutex<Vec<async_channel::Sender<()>>>> = OnceLock::new();
    LISTENERS.get_or_init(Mutex::default)
}

/// Wakes its listener when a camera picture arrives or a voice level is
/// worth showing, for the room's stage and member list; many changes before
/// it looks are one wakeup. Every listener hears each change.
pub fn room_view_wakeups() -> async_channel::Receiver<()> {
    let (tx, rx) = async_channel::bounded(1);
    room_view_listeners().lock().unwrap_or_else(std::sync::PoisonError::into_inner).push(tx);
    rx
}

pub fn room_view_changed() {
    room_view_listeners()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .retain(|tx| !matches!(tx.try_send(()), Err(async_channel::TrySendError::Closed(()))));
}

/// A connection to a peer, as dialed or accepted: the device's address
/// and ours on it, which its datagrams use too.
struct Connection {
    stream: TcpStream,
    reader: BufReader<TcpStream>,
    device: std::net::IpAddr,
    local: std::net::IpAddr,
}

/// A live connection to one peer.
struct Peer {
    writer: Arc<Mutex<TcpStream>>,
    stream: TcpStream,
    link: Arc<datagram::PeerLink>,
    /// Its camera arriving in datagrams, decoded while it's on.
    camera_in: Arc<Mutex<CameraIn>>,
    /// How many of our camera's packets it may still ask for again.
    resends: Arc<Mutex<resend::ResendBudget>>,
    /// The jitter buffer's input, once the peer advertised `datagrams`.
    voice_in: Arc<Mutex<Option<voice::Ingress>>>,
    /// The computer's sound it shares, playing while its state says so.
    sound_in: Arc<Mutex<Option<SoundPlayback>>>,
    muted: Arc<AtomicBool>,
    sharing: Arc<AtomicBool>,
    camera: Arc<AtomicBool>,
    live: Arc<AtomicBool>,
    tiles: Arc<AtomicBool>,
    offers_control: Arc<AtomicBool>,
    private_share: Arc<AtomicBool>,
    /// When we learned its hand went up (µs, our clock), or 0.
    hand_since_us: Arc<AtomicU64>,
    last_voice_us: Arc<AtomicU64>,
    layers: Arc<CameraLayers>,
}

/// A peer's camera arriving in datagrams.
#[derive(Default)]
struct CameraIn {
    decoder: Option<camera::Decoder>,
    /// The layer whose decoder a worker is opening: off the datagram thread,
    /// whose voice would wait for it.
    opening: Option<u8>,
    /// A decoder that failed to open is not tried again before this.
    retry_at: Option<std::time::Instant>,
}

/// How long a camera whose decoder failed to open waits to try again.
const CAMERA_RETRY: Duration = Duration::from_secs(2);

/// The layers of each camera between us and one peer.
struct CameraLayers {
    /// How many layers its camera sends (its `camera_layers`; 1 before layers).
    offered: AtomicU8,
    /// The layer of ours it asks for (its `camera_layer`).
    wants: AtomicU8,
    /// The layer of its camera we ask for, as last told.
    asking: AtomicU8,
    choice: layer_choice::LayerChoice,
}

impl CameraLayers {
    fn new() -> Self {
        Self { offered: AtomicU8::new(1), wants: AtomicU8::new(0), asking: AtomicU8::new(0), choice: layer_choice::LayerChoice::new() }
    }
}

impl Drop for Peer {
    fn drop(&mut self) {
        let _ = self.stream.shutdown(std::net::Shutdown::Both);
    }
}

struct Room {
    /// The group, or the call's key (`call-<id>`).
    group: String,
    /// A call: its other person. The roster is the two of us, fixed; the
    /// panel isn't involved.
    call_with: Option<String>,
    my_ip: String,
    muted: AtomicBool,
    /// We stream the room live.
    live: AtomicBool,
    /// When our hand went up (µs), or 0.
    hand_since_us: AtomicU64,
    /// When our current stretch of speech began (µs).
    speech_since_us: AtomicU64,
    stop: AtomicBool,
    roster: Mutex<Vec<Participant>>,
    peers: Mutex<HashMap<String, Peer>>,
    dialing: Mutex<HashSet<String>>,
    my_last_voice_us: AtomicU64,
    /// Loudness (0–1) and when it was measured, per address (ours too).
    levels: Mutex<HashMap<String, (f32, u64)>>,
    /// Our camera, while on.
    camera: Mutex<Option<camera::Capture>>,
    /// The capture of the computer's sound, while we share it.
    pc_sound: Mutex<Option<gstreamer::Pipeline>>,
    /// Held while the computer's sound is switched on or off, so a switch
    /// and leaving the room happen one after the other.
    pc_sound_switch: Mutex<()>,
    /// The same for our camera, which takes seconds to open.
    camera_switch: Mutex<()>,
    /// Wakes the room thread (`keep_current`): someone started talking, or
    /// the room was left.
    wake: std::sync::mpsc::SyncSender<()>,
    /// Voice and camera datagrams, one socket for each of our addresses a
    /// peer's connection reached (the tailnet's, or the local network's for
    /// a paired device).
    sockets: Mutex<HashMap<std::net::IpAddr, Arc<std::net::UdpSocket>>>,
    /// The sequence of our last microphone packet.
    voice_sequence: AtomicU64,
    /// Our last voice packet, which the next one carries again.
    previous_voice: Mutex<Option<datagram::VoiceFrame>>,
    /// The sequence of our last packet of the computer's sound.
    sound_sequence: AtomicU64,
    /// How many layers our camera sends.
    camera_layers: AtomicU8,
    /// Our camera's recent RTP packets per layer.
    camera_history: Mutex<CameraHistory>,
    /// Spreads our camera's datagrams so a picture never leaves as one burst.
    pacer: pacer::Pacer,
}

type CameraHistory = [resend::ResendHistory; camera::LAYER_COUNT as usize];

fn camera_history() -> CameraHistory {
    std::array::from_fn(|_| resend::ResendHistory::new())
}

fn current() -> &'static Mutex<Option<Arc<Room>>> {
    static CUR: OnceLock<Mutex<Option<Arc<Room>>>> = OnceLock::new();
    CUR.get_or_init(|| Mutex::new(None))
}

fn room() -> Option<Arc<Room>> {
    current().lock().ok()?.clone()
}

/// The group whose room we're in.
pub fn active_group() -> Option<String> {
    room().map(|r| r.group.clone())
}

/// The other devices in the room of `group`; none when we aren't in it.
pub fn others(group: &str) -> Vec<Participant> {
    let Some(room) = room().filter(|r| r.group == group && r.call_with.is_none()) else { return vec![] };
    let mut others = room.roster.lock().map(|l| l.clone()).unwrap_or_default();
    others.retain(|p| p.ip != room.my_ip);
    others
}

impl Room {
    fn view(&self) -> RoomEvent {
        let now = now_us();
        let talking = |last: u64| last != 0 && now.saturating_sub(last) < TALKING_HOLD_US;
        let peers = self.peers.lock().map(|p| {
            p.iter()
                .map(|(ip, peer)| {
                    (
                        ip.clone(),
                        (
                            peer.muted.load(Ordering::Relaxed),
                            peer.last_voice_us.load(Ordering::Relaxed),
                            peer.sharing.load(Ordering::Acquire),
                            peer.camera.load(Ordering::Relaxed),
                            peer.live.load(Ordering::Relaxed),
                            peer.tiles.load(Ordering::Relaxed),
                            peer.hand_since_us.load(Ordering::Relaxed),
                            peer.offers_control.load(Ordering::Relaxed),
                            peer.private_share.load(Ordering::Relaxed),
                        ),
                    )
                })
                .collect::<HashMap<_, _>>()
        });
        let peers = peers.unwrap_or_default();
        let me_muted = self.muted.load(Ordering::Relaxed);
        let presenting = stage::presenting();
        let only_for = stage::only_for();
        let audience = stage::audience();
        let members = self
            .roster
            .lock()
            .map(|r| r.clone())
            .unwrap_or_default()
            .into_iter()
            .map(|p| {
                let me = p.ip == self.my_ip;
                let peer = peers.get(&p.ip);
                let watching = audience.get(&p.ip);
                MemberView {
                    sharing: if me { presenting } else { peer.is_some_and(|l| l.2) },
                    watching: watching.map(|w| w.0),
                    controlling: watching.is_some_and(|w| w.1),
                    camera: if me { self.camera_on() } else { peer.is_some_and(|l| l.3) },
                    live: if me { self.live.load(Ordering::Relaxed) } else { peer.is_some_and(|l| l.4) },
                    tiles: me || peer.is_some_and(|l| l.5),
                    offers_control: !me && peer.is_some_and(|l| l.7),
                    private_share: if me { only_for.is_some() } else { peer.is_some_and(|l| l.8) },
                    hand: Some(if me { self.hand_since_us.load(Ordering::Relaxed) } else { peer.map_or(0, |l| l.6) })
                        .filter(|&since| since != 0),
                    me,
                    muted: if me { me_muted } else { peer.map_or(p.muted, |l| l.0) },
                    connected: me || peer.is_some(),
                    talking: if me {
                        !me_muted && talking(self.my_last_voice_us.load(Ordering::Relaxed))
                    } else {
                        peer.is_some_and(|l| talking(l.1))
                    },
                    user: p.user,
                    device: p.device,
                    ip: p.ip,
                }
            })
            .collect();
        RoomEvent::State {
            group: Some(self.group.clone()),
            call_with: self.call_with.clone(),
            muted: me_muted,
            presenting,
            members,
        }
    }

    /// Connect to the peers we're meant to dial; drop the ones who left.
    fn reconcile(self: &Arc<Self>) {
        let roster = self.roster.lock().map(|r| r.clone()).unwrap_or_default();
        let wanted: HashSet<String> = roster.iter().filter(|p| p.ip != self.my_ip).map(|p| p.ip.clone()).collect();
        if let Ok(mut peers) = self.peers.lock() {
            peers.retain(|ip, _| wanted.contains(ip));
        }
        for ip in wanted {
            // One connection per pair: the lower address dials.
            let connected = self.peers.lock().map(|p| p.contains_key(&ip)).unwrap_or(true);
            if connected || !dials(&self.my_ip, &ip) {
                continue;
            }
            if !self.dialing.lock().map(|mut d| d.insert(ip.clone())).unwrap_or(false) {
                continue;
            }
            let room = self.clone();
            let _ = std::thread::Builder::new().name("biglace-room-dial".into()).spawn(move || {
                match room.dial(&ip) {
                    Ok(connection) => room.add_peer(&ip, connection),
                    Err(e) => tailscale::dbg(&format!("room: can't reach {ip}: {e}")),
                }
                if let Ok(mut d) = room.dialing.lock() {
                    d.remove(&ip);
                }
            });
        }
    }

    /// Connect to the peer at `ip`: over the tailnet, or over the pairing for
    /// a paired device on the local network.
    fn dial(&self, ip: &str) -> Result<Connection, String> {
        #[cfg(target_os = "linux")]
        if let Some(key) = crate::chat::lan_key(ip) {
            let ask = crate::lan::pairing::RoomAsk { room: self.group.clone() };
            let handed = crate::lan::pairing::take_over(key, &ask).map_err(|_| "not reachable on the local network".to_string())?;
            let reader = handed.stream.try_clone().map_err(|e| e.to_string())?;
            return Ok(Connection { stream: handed.stream, reader: BufReader::new(reader), device: handed.device, local: handed.local });
        }
        let path = format!("{PATH_PREFIX}{}", self.group);
        let (stream, reader) = crate::remote::client::dial(ip, &path, &[], Duration::from_secs(8)).map_err(|e| format!("{e:?}"))?;
        let device = stream.peer_addr().map_err(|e| e.to_string())?.ip();
        let local = stream.local_addr().map_err(|e| e.to_string())?.ip();
        Ok(Connection { stream, reader, device, local })
    }

    /// The socket datagrams use on `local`, made with its receiving thread
    /// when the room has none there yet; None once the room was left.
    fn media_socket(self: &Arc<Self>, local: std::net::IpAddr) -> Option<Arc<std::net::UdpSocket>> {
        let mut sockets = self.sockets.lock().ok()?;
        // `leave` stops the room before it wakes the sockets under this lock.
        if self.stop.load(Ordering::Acquire) {
            return None;
        }
        if let Some(socket) = sockets.get(&local) {
            return Some(socket.clone());
        }
        let socket = std::net::UdpSocket::bind((local, 0))
            .map_err(|e| tailscale::dbg(&format!("room: no voice datagrams on {local}: {e}")))
            .ok()
            .map(Arc::new)?;
        let receiver = socket.clone();
        let weak = Arc::downgrade(self);
        std::thread::Builder::new()
            .name("biglace-room-media".into())
            .spawn(move || {
                let mut buf = [0u8; datagram::MAX_DATAGRAM + 1];
                loop {
                    let received = datagram::receive(&receiver, &mut buf);
                    let Some(room) = weak.upgrade().filter(|r| !r.stop.load(Ordering::Acquire)) else { break };
                    match received {
                        Ok((n, from)) => room.datagram(from, &buf[..n]),
                        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                        Err(e) => {
                            tailscale::dbg(&format!("room: datagrams on {local} stopped: {e}"));
                            break;
                        }
                    }
                }
            })
            .map_err(|e| tailscale::dbg(&format!("room: no voice datagrams on {local}: {e}")))
            .ok()?;
        sockets.insert(local, socket.clone());
        Some(socket)
    }

    /// A connection to `ip` is up (dialed or accepted): read its sound.
    fn add_peer(self: &Arc<Self>, ip: &str, connection: Connection) {
        let Connection { stream, mut reader, device, local } = connection;
        let _ = stream.set_write_timeout(Some(WRITE_TIMEOUT));
        let _ = stream.set_nodelay(true);
        let Ok(writer) = stream.try_clone() else { return };
        let writer = Arc::new(Mutex::new(writer));
        let muted = Arc::new(AtomicBool::new(false));
        let sharing = Arc::new(AtomicBool::new(false));
        let live = Arc::new(AtomicBool::new(false));
        let tiles = Arc::new(AtomicBool::new(false));
        let offers_control = Arc::new(AtomicBool::new(false));
        let private_share = Arc::new(AtomicBool::new(false));
        let hand = Arc::new(AtomicU64::new(0));
        let cam = Arc::new(AtomicBool::new(false));
        let last_voice = Arc::new(AtomicU64::new(0));
        let voice_in: Arc<Mutex<Option<voice::Ingress>>> = Arc::default();
        let sound_in: Arc<Mutex<Option<SoundPlayback>>> = Arc::default();
        let link = Arc::new(datagram::PeerLink::new(device, self.media_socket(local)));
        let camera_in: Arc<Mutex<CameraIn>> = Arc::default();
        let layers = Arc::new(CameraLayers::new());
        // Tell them our state right away.
        if let Ok(mut w) = writer.lock() {
            let _ = write_frame(&mut *w, Kind::RoomState, self.state_json(ip, &link, 0).as_bytes());
        }
        let Ok(stream_for_peer) = stream.try_clone() else { return };
        if let Ok(mut peers) = self.peers.lock() {
            // `leave` stops the room before it clears the peers under this lock.
            if self.stop.load(Ordering::Acquire) {
                return;
            }
            peers.insert(
                ip.to_string(),
                Peer {
                    writer,
                    stream: stream_for_peer,
                    link: link.clone(),
                    camera_in: camera_in.clone(),
                    resends: Arc::new(Mutex::new(resend::ResendBudget::new())),
                    voice_in: voice_in.clone(),
                    sound_in: sound_in.clone(),
                    muted: muted.clone(),
                    sharing: sharing.clone(),
                    camera: cam.clone(),
                    live: live.clone(),
                    tiles: tiles.clone(),
                    offers_control: offers_control.clone(),
                    private_share: private_share.clone(),
                    hand_since_us: hand.clone(),
                    last_voice_us: last_voice.clone(),
                    layers: layers.clone(),
                },
            );
        }
        self.emit_view();
        let room = self.clone();
        let ip = ip.to_string();
        let _ = std::thread::Builder::new().name("biglace-room-peer".into()).spawn(move || {
            // Their sound plays once they advertise where their datagrams
            // come from and how they are sealed.
            let mut out: Option<(gstreamer::Pipeline, gstreamer_app::AppSrc)> = None;
            // Their camera, decoded while it's on.
            let mut decoder: Option<camera::Decoder> = None;
            let mut told_old = false;
            loop {
                if room.stop.load(Ordering::Acquire) {
                    break;
                }
                match read_frame(&mut reader) {
                    Ok((Kind::CamVideo, payload)) => {
                        if decoder.is_none() {
                            tailscale::dbg(&format!("room: {ip}'s camera: first picture ({} bytes)", payload.len()));
                            decoder = camera::Decoder::new(&ip)
                                .map_err(|e| tailscale::dbg(&format!("room: can't show {ip}'s camera: {e}")))
                                .ok();
                        }
                        if let Some(d) = &decoder {
                            d.push(&payload);
                        }
                    }
                    Ok((Kind::Audio, _)) if out.is_none() && !told_old => {
                        told_old = true;
                        tailscale::dbg(&format!("room: {ip} sends its voice over the connection: it needs a newer BigLace"));
                    }
                    Ok((Kind::RoomState, payload)) => {
                        if let Ok(v) = serde_json::from_slice::<serde_json::Value>(&payload) {
                            muted.store(v.get("muted").and_then(|m| m.as_bool()).unwrap_or(false), Ordering::Relaxed);
                            let shares = v.get("sharing").and_then(|m| m.as_bool()).unwrap_or(false);
                            // Set before `sharing` and kept after it, so no view has the share without it.
                            if shares {
                                private_share.store(v.get("private_share").and_then(|m| m.as_bool()).unwrap_or(false), Ordering::Release);
                            }
                            sharing.store(shares, Ordering::Release);
                            live.store(v.get("live").and_then(|m| m.as_bool()).unwrap_or(false), Ordering::Relaxed);
                            tiles.store(v.get("tiles").and_then(|m| m.as_bool()).unwrap_or(false), Ordering::Relaxed);
                            offers_control
                                .store(v.get("offers_control").and_then(|m| m.as_bool()).unwrap_or(false), Ordering::Relaxed);
                            if v.get("hand").and_then(|m| m.as_bool()) == Some(true) {
                                // An age, not a time: every peer then agrees on who
                                // raised first, whatever their clocks say.
                                let age_ms = v.get("hand_ms").and_then(|m| m.as_u64()).unwrap_or(0);
                                let since = now_us().saturating_sub(age_ms.saturating_mul(1000)).max(1);
                                let _ = hand.compare_exchange(0, since, Ordering::Relaxed, Ordering::Relaxed);
                            } else {
                                hand.store(0, Ordering::Relaxed);
                            }
                            // Started and stopped here, outside the lock the
                            // datagram thread takes, so a pipeline starting
                            // never holds up the room's voice.
                            if v.get("pc_sound").and_then(|m| m.as_bool()) == Some(true) {
                                if sound_in.lock().is_ok_and(|s| s.is_none()) {
                                    match SoundPlayback::start() {
                                        Ok(playback) => {
                                            if let Ok(mut slot) = sound_in.lock() {
                                                *slot = Some(playback);
                                            }
                                        }
                                        Err(e) => tailscale::dbg(&format!("room: can't play {ip}'s computer sound: {e}")),
                                    }
                                }
                            } else {
                                let stopped = sound_in.lock().ok().and_then(|mut s| s.take());
                                drop(stopped);
                            }
                            let on = v.get("camera").and_then(|m| m.as_bool()).unwrap_or(false);
                            if !cam.swap(on, Ordering::Relaxed) == on && !on {
                                decoder = None;
                                // Stopped outside the lock the datagram thread takes.
                                let stopped = camera_in.lock().ok().and_then(|mut c| std::mem::take(&mut *c).decoder);
                                drop(stopped);
                                camera::forget(&ip);
                            }
                            cam.store(on, Ordering::Relaxed);
                            let number = |key: &str| v.get(key).and_then(serde_json::Value::as_u64).and_then(|n| u8::try_from(n).ok());
                            layers.offered.store(number("camera_layers").unwrap_or(1).clamp(1, camera::LAYER_COUNT), Ordering::Relaxed);
                            layers.wants.store(number("camera_layer").unwrap_or(0).min(camera::LAYER_COUNT - 1), Ordering::Relaxed);
                            if out.is_none() && v.get("datagrams").is_some_and(|a| link.learn(a)) {
                                out = start_playback(voice::PLAYBACK_DESC)
                                    .inspect_err(|e| tailscale::dbg(&format!("room: can't play {ip}'s sound: {e}")))
                                    .ok();
                                if let Some((p, src)) = &out {
                                    watch_levels(p, Arc::downgrade(&room), ip.clone());
                                    match voice::Ingress::adaptive(p, src.clone()) {
                                        Ok(ingress) => {
                                            if let Ok(mut slot) = voice_in.lock() {
                                                *slot = Some(ingress);
                                            }
                                        }
                                        Err(e) => tailscale::dbg(&format!("room: can't play {ip}'s sound: {e}")),
                                    }
                                }
                                // Open a firewall's way in for their voice.
                                link.send_keepalive();
                            }
                            room.encode_wanted_layers();
                            room.ask_layers();
                            room.emit_view();
                        }
                    }
                    Ok(_) => {}
                    Err(_) => break,
                }
            }
            if let Ok(mut slot) = voice_in.lock() {
                slot.take();
            }
            let stopped = sound_in.lock().ok().and_then(|mut s| s.take());
            drop(stopped);
            let stopped = camera_in.lock().ok().and_then(|mut c| std::mem::take(&mut *c).decoder);
            drop(stopped);
            camera::forget(&ip);
            if let Some((p, _)) = out {
                use gstreamer::prelude::*;
                let _ = p.set_state(gstreamer::State::Null);
            }
            // Gone: forget it (the next heartbeat redials if still listed).
            if let Ok(mut peers) = room.peers.lock() {
                if peers.get(&ip).is_some_and(|p| Arc::ptr_eq(&p.last_voice_us, &last_voice)) {
                    peers.remove(&ip);
                }
            }
            room.encode_wanted_layers();
            room.emit_view();
        });
    }

    /// Show the room as it is now, unless it was left: a left room's threads
    /// winding down must not show it again.
    fn emit_view(&self) {
        if !self.stop.load(Ordering::Acquire) {
            emit(self.view());
        }
    }

    /// A datagram from `from`, if it is one of our peers': its voice played,
    /// its camera shown, or what it asks of ours answered.
    fn datagram(self: &Arc<Self>, from: std::net::SocketAddr, datagram: &[u8]) {
        let peer = self.peers.lock().ok().and_then(|p| {
            p.iter().find(|(_, p)| p.link.address() == from.ip()).map(|(ip, p)| {
                let streams = (p.voice_in.clone(), p.sound_in.clone(), p.camera_in.clone(), p.camera.clone());
                (ip.clone(), p.link.clone(), streams, p.resends.clone(), p.layers.clone())
            })
        });
        let Some((ip, link, (voice_in, sound_in, camera_in, camera_on), resends, layers)) = peer else { return };
        match link.receive(from, datagram) {
            Some(datagram::Datagram::Voice { carried, own }) => {
                if let Some(voice) = voice_in.lock().ok().as_mut().and_then(|slot| slot.as_mut()) {
                    let now = std::time::Instant::now();
                    if let Some(frame) = carried {
                        voice.push_copy(frame.sequence, frame.timestamp, &frame.opus, now);
                    }
                    if let Some(frame) = own {
                        voice.push(frame.sequence, frame.timestamp, &frame.opus, now);
                    }
                }
            }
            Some(datagram::Datagram::Sound(frame)) => {
                if let Some(sound) = sound_in.lock().ok().as_mut().and_then(|slot| slot.as_mut()) {
                    sound.ingress.push(frame.sequence, frame.timestamp, &frame.opus, std::time::Instant::now());
                }
            }
            Some(datagram::Datagram::Video(packet)) => {
                let Some(layer) = camera::layer_of_rtp(&packet) else { return };
                let Ok(mut camera) = camera_in.lock() else { return };
                let current = camera.decoder.as_ref().map(|d| d.layer).or(camera.opening);
                if current == Some(layer) {
                    // Until its decoder is open the layer's packets go unseen:
                    // it starts by asking for a keyframe.
                    if let Some(d) = camera.decoder.as_ref() {
                        d.push_rtp(&packet);
                    }
                    drop(camera);
                } else {
                    // Packets of the layer we asked for before, still on their way.
                    if current.is_some() && layer != layers.asking.load(Ordering::Relaxed) {
                        return;
                    }
                    // A packet the network held back past their camera's stop
                    // must not open its window again.
                    if !camera_on.load(Ordering::Relaxed) {
                        return;
                    }
                    if camera.retry_at.is_some_and(|at| std::time::Instant::now() < at) {
                        return;
                    }
                    camera.opening = Some(layer);
                    let replaced = camera.decoder.take();
                    drop(camera);
                    open_camera(&camera_in, replaced, &ip, layer, link.clone(), layers.clone());
                }
                if layers.choice.received(now_us(), layers.offered.load(Ordering::Relaxed), layer) {
                    self.ask_layers();
                }
            }
            Some(datagram::Datagram::Resend(sequences)) => {
                let layer = self.layer_for_peer(&layers);
                let (Ok(history), Ok(mut budget)) = (self.camera_history.lock(), resends.lock()) else {
                    return;
                };
                let now = now_us();
                for packet in sequences.iter().filter_map(|&s| history[usize::from(layer)].get(s)) {
                    if !budget.take(now) {
                        break;
                    }
                    self.pacer.send_repair(link.clone(), packet, camera::layer_kbps(layer));
                }
            }
            Some(datagram::Datagram::Keyframe) => {
                let layer = self.layer_for_peer(&layers);
                if let Some(capture) = self.camera.lock().ok().as_ref().and_then(|c| c.as_ref()) {
                    capture.request_keyframe(layer);
                }
            }
            Some(datagram::Datagram::Keepalive) | None => {}
        }
    }

    /// Keep a firewall's way in open for each peer's datagrams while we send none.
    fn keep_datagram_ways_open(&self) {
        for link in self.links() {
            link.send_keepalive();
        }
    }

    fn links(&self) -> Vec<Arc<datagram::PeerLink>> {
        self.peers.lock().map(|p| p.values().map(|peer| peer.link.clone()).collect()).unwrap_or_default()
    }

    /// Records a voice packet in `last` (ours or a peer's), waking the room
    /// thread when it starts someone talking.
    fn heard_voice(&self, last: &AtomicU64) {
        let now = now_us();
        if now.saturating_sub(last.swap(now, Ordering::Relaxed)) >= TALKING_HOLD_US {
            let _ = self.wake.try_send(());
        }
    }

    /// `key` (us or a peer) sounds like speech now: the loudness the voice
    /// meters show, so background noise that still fills packets doesn't
    /// count as talking.
    fn heard_speech(&self, key: &str) {
        if key == self.my_ip {
            self.heard_own_speech();
            return;
        }
        let last = self.peers.lock().ok().and_then(|p| p.get(key).map(|peer| peer.last_voice_us.clone()));
        if let Some(last) = last {
            self.heard_voice(&last);
        }
    }

    /// We speak: a stretch of speech begun after our hand went up lowers it
    /// once it lasts [`HAND_LOWERS_AFTER_US`].
    fn heard_own_speech(&self) {
        let now = now_us();
        let heard = !self.muted.load(Ordering::Relaxed);
        // Speech into a muted microphone starts nothing: the count begins once it is heard.
        if !heard || now.saturating_sub(self.my_last_voice_us.load(Ordering::Relaxed)) >= TALKING_HOLD_US {
            self.speech_since_us.store(now, Ordering::Relaxed);
        }
        self.heard_voice(&self.my_last_voice_us);
        let raised = self.hand_since_us.load(Ordering::Relaxed);
        let since = self.speech_since_us.load(Ordering::Relaxed);
        let lowers = heard && raised != 0 && since >= raised && now.saturating_sub(since) >= HAND_LOWERS_AFTER_US;
        if lowers && self.hand_since_us.compare_exchange(raised, 0, Ordering::Relaxed, Ordering::Relaxed).is_ok() {
            if let Some(room) = room() {
                std::thread::spawn(move || {
                    room.send_state();
                    room.emit_view();
                });
            }
        }
    }

    /// How long until the first person talking now stops showing as talking.
    fn talking_ends_in(&self) -> Option<Duration> {
        let now = now_us();
        let mut lasts = vec![self.my_last_voice_us.load(Ordering::Relaxed)];
        if let Ok(peers) = self.peers.lock() {
            lasts.extend(peers.values().map(|p| p.last_voice_us.load(Ordering::Relaxed)));
        }
        lasts
            .into_iter()
            .filter_map(|last| (last + TALKING_HOLD_US).checked_sub(now).filter(|&left| left > 0))
            .min()
            .map(Duration::from_micros)
    }

    /// Whether `ip` may connect: on the roster, or (a group room only) on
    /// the panel's fresh one. A call's roster is fixed.
    fn admits(&self, ip: &str) -> bool {
        let listed = || self.roster.lock().map(|l| l.iter().any(|p| p.ip == ip)).unwrap_or(false);
        if listed() {
            return true;
        }
        if self.call_with.is_some() {
            return false;
        }
        if let Ok(r) = invite::room_join(&self.group, self.muted.load(Ordering::Relaxed)) {
            if let Ok(mut roster) = self.roster.lock() {
                *roster = r;
            }
        }
        listed()
    }

    fn camera_on(&self) -> bool {
        self.camera.lock().is_ok_and(|c| c.is_some())
    }

    /// Capture `id` stopped on its own (its camera unplugged, the phone
    /// gone): turn it off for everyone and say so.
    fn camera_failed(&self, id: u64, error: &str) {
        let failed = self.camera.lock().ok().and_then(|mut c| if c.as_ref().is_some_and(|c| c.id() == id) { c.take() } else { None });
        let Some(failed) = failed else { return };
        tailscale::dbg(&format!("room: our camera stopped: {error}"));
        drop(failed);
        self.camera_turned_off();
        emit(RoomEvent::Problem(crate::tr!("The camera stopped and was turned off")));
    }

    /// What follows our camera going off: nothing of it is sent again, and
    /// everyone hears.
    fn camera_turned_off(&self) {
        if let Ok(mut history) = self.camera_history.lock() {
            *history = camera_history();
        }
        camera::forget(&self.my_ip);
        self.send_state();
        self.emit_view();
    }

    /// Send what our camera encoded to everyone: RTP packets in datagrams
    /// to the peers that take them, kept for resending; whole pictures over
    /// the connection to the others.
    fn broadcast_camera(&self, encoded: camera::Encoded) {
        match encoded {
            camera::Encoded::Rtp { layer, packet } => {
                if let Ok(mut history) = self.camera_history.lock() {
                    history[usize::from(layer)].keep(packet);
                }
                let links: Vec<Arc<datagram::PeerLink>> = self
                    .peers
                    .lock()
                    .map(|p| {
                        p.values()
                            .filter(|peer| peer.link.takes_video() && self.layer_for_peer(&peer.layers) == layer)
                            .map(|peer| peer.link.clone())
                            .collect()
                    })
                    .unwrap_or_default();
                let packet: Arc<[u8]> = Arc::from(packet);
                for link in links {
                    self.pacer.send(link, packet.clone(), camera::layer_kbps(layer));
                }
            }
            camera::Encoded::Picture(payload) => {
                let writers: Vec<Arc<Mutex<TcpStream>>> = self
                    .peers
                    .lock()
                    .map(|p| p.values().filter(|peer| !peer.link.takes_video()).map(|peer| peer.writer.clone()).collect())
                    .unwrap_or_default();
                for w in writers {
                    // A slow connection skips pictures. A write that times out
                    // leaves part of a frame on the stream: closing it lets the
                    // reader drop the peer and the next heartbeat redial it.
                    if let Ok(mut w) = w.try_lock() {
                        if write_frame(&mut *w, Kind::CamVideo, payload).is_err() {
                            let _ = w.shutdown(std::net::Shutdown::Both);
                        }
                    }
                }
            }
        }
    }

    /// Send one encoded microphone packet, which starts at `pts_ns` on the
    /// encoder's clock, to everyone.
    fn broadcast(&self, packet: &[u8], pts_ns: u64) {
        // A muted stretch takes no sequence numbers: to the jitter buffer it
        // is a jump of the timestamp, not a loss.
        // A packet of its TOC byte alone is DTX in silence, sent every 20 ms
        // with no sound in it: it takes no sequence either.
        if self.muted.load(Ordering::Relaxed) || packet.len() <= 1 {
            return;
        }
        let peers = self.links();
        let Some(sequence) = datagram::next_sequence(&self.voice_sequence) else { return };
        let frame = datagram::VoiceFrame { sequence, timestamp: voice::rtp_timestamp(pts_ns), opus: packet.to_vec() };
        let Ok(mut previous) = self.previous_voice.lock() else { return };
        for link in peers {
            link.send_voice(&frame, previous.as_ref());
        }
        *previous = Some(frame);
    }

    /// Send one packet of the computer's sound, which starts at `pts_ns`,
    /// to everyone who plays it.
    fn broadcast_sound(&self, packet: &[u8], pts_ns: u64) {
        // A TOC byte alone is DTX: nothing is playing.
        if packet.len() <= 1 {
            return;
        }
        let Some(sequence) = datagram::next_sequence(&self.sound_sequence) else { return };
        let frame = datagram::VoiceFrame { sequence, timestamp: voice::rtp_timestamp(pts_ns), opus: packet.to_vec() };
        for link in self.links() {
            link.send_sound(&frame);
        }
    }

    /// The layer of our camera the peer with `layers` gets: the one it
    /// asks for, within those we send.
    fn layer_for_peer(&self, layers: &CameraLayers) -> u8 {
        layers.wants.load(Ordering::Relaxed).min(self.camera_layers.load(Ordering::Relaxed).saturating_sub(1))
    }

    /// Encode the layers of our camera someone gets: by datagram the one
    /// each asks for, over the connection the first.
    fn encode_wanted_layers(&self) {
        // Counted under the camera's lock (camera, then peers), so two
        // callers can't set the valves in the opposite order.
        let Ok(camera) = self.camera.lock() else { return };
        let Some(capture) = camera.as_ref() else { return };
        let wanted = self
            .peers
            .lock()
            .map(|p| {
                p.values().fold(0u8, |wanted, peer| {
                    let layer = if peer.link.takes_video() { self.layer_for_peer(&peer.layers) } else { 0 };
                    wanted | 1 << layer
                })
            })
            .unwrap_or(0);
        capture.encode(wanted);
    }

    /// Ask each peer for the layer of its camera we want now, telling them
    /// when it changed (on its own thread: a slow connection must not hold
    /// up the caller).
    fn ask_layers(self: &Arc<Self>) {
        let changed = self.peers.lock().is_ok_and(|p| {
            p.values().fold(false, |changed, peer| {
                let layers = &peer.layers;
                let layer = layers.choice.layer(layers.offered.load(Ordering::Relaxed));
                changed | (layers.asking.swap(layer, Ordering::Relaxed) != layer)
            })
        });
        if changed {
            let room = self.clone();
            std::thread::spawn(move || room.send_state());
        }
    }

    /// What `peer` (at `ip`) needs to know about us, asking it for `camera_layer`.
    fn state_json(&self, ip: &str, peer: &datagram::PeerLink, camera_layer: u8) -> String {
        let hand_since = self.hand_since_us.load(Ordering::Relaxed);
        serde_json::json!({
            "muted": self.muted.load(Ordering::Relaxed),
            "sharing": stage::shares_with(ip),
            "private_share": stage::only_for().is_some(),
            "camera": self.camera_on(),
            "camera_layers": self.camera_layers.load(Ordering::Relaxed),
            "camera_layer": camera_layer,
            "live": self.live.load(Ordering::Relaxed),
            "hand": hand_since != 0,
            "hand_ms": now_us().saturating_sub(hand_since) / 1000,
            "tiles": true,
            "offers_control": stage::offers_control_to(ip),
            "pc_sound": self.pc_sound.lock().is_ok_and(|p| p.is_some()),
            "datagrams": peer.advert(),
        })
        .to_string()
    }

    fn send_state(&self) {
        let peers = self
            .peers
            .lock()
            .map(|p| p.iter().map(|(ip, peer)| (ip.clone(), peer.link.clone(), peer.writer.clone(), peer.layers.clone())).collect::<Vec<_>>())
            .unwrap_or_default();
        for (ip, link, w, layers) in peers {
            // Read under the writer's lock, so the last frame sent carries the last value.
            if let Ok(mut w) = w.lock() {
                let state = self.state_json(&ip, &link, layers.asking.load(Ordering::Relaxed));
                let _ = write_frame(&mut *w, Kind::RoomState, state.as_bytes());
            }
        }
    }
}

/// "level" element message → loudness 0–1 (the loudest channel's RMS,
/// −50 dB and below is silence, −10 dB and above is full).
pub(crate) fn loudness(s: &gstreamer::StructureRef) -> Option<f32> {
    let rms = s.get::<gstreamer::glib::ValueArray>("rms").ok()?;
    let db = rms.iter().filter_map(|v| v.get::<f64>().ok()).fold(f64::NEG_INFINITY, f64::max);
    if !db.is_finite() {
        return Some(0.0);
    }
    Some((((db + 50.0) / 40.0).clamp(0.0, 1.0)) as f32)
}

/// Keep `room.levels[key]` current from `p`'s "level" element while the
/// room lasts. Runs on the streaming thread that posts each level, and drops
/// every message of `p`'s bus, which nothing else reads.
fn watch_levels(p: &gstreamer::Pipeline, room: std::sync::Weak<Room>, key: String) {
    use gstreamer::prelude::*;
    let Some(bus) = p.bus() else { return };
    bus.set_sync_handler(move |_, msg| {
        if let gstreamer::MessageView::Error(e) = msg.view() {
            tailscale::dbg(&format!("room: {key}'s sound stopped: {}", e.error()));
        }
        let level = msg.structure().filter(|s| s.name() == "level").and_then(loudness);
        if let (Some(level), Some(room)) = (level, room.upgrade().filter(|r| !r.stop.load(Ordering::Acquire))) {
            if speaking(level) {
                room.heard_speech(&key);
            }
            let before = room.levels.lock().ok().and_then(|mut l| l.insert(key.clone(), (level, now_us())));
            // Silence going on stays quiet; speaking, or its end, is shown.
            if speaking(level) || before.is_some_and(|(v, _)| speaking(v)) {
                room_view_changed();
            }
        }
        gstreamer::BusSyncReply::Drop
    });
}

/// How loud `ip` (a participant, us included) sounds right now, 0–1. Cheap:
/// the window asks every frame while it animates. 0 when muted or silent.
pub fn level(ip: &str) -> f32 {
    #[cfg(debug_assertions)]
    if preview() {
        return preview_level(ip);
    }
    let Some(room) = room() else { return 0.0 };
    if ip == room.my_ip && room.muted.load(Ordering::Relaxed) {
        return 0.0;
    }
    let now = now_us();
    room.levels
        .lock()
        .ok()
        .and_then(|l| l.get(ip).copied())
        .filter(|(_, at)| now.saturating_sub(*at) < LEVEL_STALE_US)
        .map_or(0.0, |(v, _)| v)
}

/// Development builds only: BIGLACE_PREVIEW=room shows a sample room whose
/// people "talk" in turns, to look at the animation without a real call.
#[cfg(debug_assertions)]
pub fn preview() -> bool {
    std::env::var("BIGLACE_PREVIEW").as_deref() == Ok("room")
}

#[cfg(debug_assertions)]
fn preview_level(ip: &str) -> f32 {
    let t = now_us() as f64 / 1_000_000.0;
    let (period, offset) = match ip {
        "100.64.0.101" => (4.0, 0.0),
        "100.64.0.102" => (4.0, 2.0),
        "100.64.0.103" => (6.0, 1.0),
        _ => return 0.0,
    };
    let on = ((t + offset) % period) < period / 2.2;
    if !on {
        return 0.0;
    }
    // Syllable-like bursts.
    let s = (t * 7.3 + offset).sin().abs() * 0.6 + (t * 13.1).sin().abs() * 0.4;
    (s * 0.9) as f32
}

/// The lower address dials (string order of the dotted IPv4 is fine: both
/// sides compute the same answer).
fn dials(me: &str, them: &str) -> bool {
    me < them
}

/// Open the decoder of `ip`'s camera at `layer` into `camera_in` on a
/// worker, closing the one it replaces there: either costs the datagram
/// thread milliseconds, the first in a process far more, while voice waits
/// behind them.
fn open_camera(camera_in: &Arc<Mutex<CameraIn>>, replaced: Option<camera::Decoder>, ip: &str, layer: u8, link: Arc<datagram::PeerLink>, layers: Arc<CameraLayers>) {
    let worker_camera_in = camera_in.clone();
    let ip = ip.to_string();
    let opened = std::thread::Builder::new().name("biglace-room-camera".into()).spawn(move || {
        // Closed, it shows no more frames: one it showed after the camera
        // stopped goes with forget.
        drop(replaced);
        if let Ok(camera) = worker_camera_in.lock() {
            if camera.opening != Some(layer) {
                if camera.decoder.is_none() && camera.opening.is_none() {
                    camera::forget(&ip);
                }
                return;
            }
        }
        tailscale::dbg(&format!("room: showing {ip}'s camera at {}", camera::layer_name(layer)));
        // Its requests go back to the peer the camera comes from.
        let decoder = camera::Decoder::new_rtp(&ip, layer, move |request| match request {
            camera::Request::Resend(sequence) => {
                layers.choice.missed();
                link.send_resend(&[sequence]);
            }
            camera::Request::Keyframe => link.send_keyframe_request(),
        })
        .map_err(|e| tailscale::dbg(&format!("room: can't show {ip}'s camera: {e}")))
        .ok();
        let Ok(mut camera) = worker_camera_in.lock() else { return };
        // Its camera stopped, or another layer came, while this one opened.
        if camera.opening != Some(layer) {
            drop(camera);
            drop(decoder);
            return;
        }
        camera.retry_at = decoder.is_none().then(|| std::time::Instant::now() + CAMERA_RETRY);
        (camera.decoder, camera.opening) = (decoder, None);
    });
    if let Err(e) = opened {
        tailscale::dbg(&format!("room: can't open a camera's decoder: {e}"));
        // Its next packet tries again.
        if let Ok(mut camera) = camera_in.lock() {
            if camera.opening == Some(layer) {
                camera.opening = None;
            }
        }
    }
}

/// A peer's playback pipeline from `desc` (`voice::PLAYBACK_DESC`, or a
/// test's), playing.
fn start_playback(desc: &str) -> anyhow::Result<(gstreamer::Pipeline, gstreamer_app::AppSrc)> {
    // While the computer's sound is shared, the room's voices go straight
    // to the speakers (not into what's shared).
    let desc = match share_audio::real_sink() {
        Some(sink) => desc.replace("autoaudiosink", &format!("pulsesink device={sink}")),
        None => desc.to_string(),
    };
    let p = crate::pipeline::parse(&desc)?;
    {
        use gstreamer::prelude::*;
        // autoaudiosink picks its sink when it starts.
        p.connect_deep_element_added(|_, _, element| voice::shrink_speaker_buffer(element));
        for element in p.iterate_elements().into_iter().flatten() {
            voice::shrink_speaker_buffer(&element);
        }
    }
    let src: gstreamer_app::AppSrc = crate::pipeline::element(&p, "asrc")?;
    crate::pipeline::play(&p)?;
    Ok((p, src))
}

/// A peer's computer sound playing; dropping it stops it.
struct SoundPlayback {
    pipeline: gstreamer::Pipeline,
    ingress: voice::Ingress,
}

impl SoundPlayback {
    fn start() -> anyhow::Result<Self> {
        let (pipeline, src) = start_playback(voice::SOUND_PLAYBACK_DESC)?;
        Ok(Self { pipeline, ingress: voice::Ingress::new(src) })
    }
}

impl Drop for SoundPlayback {
    fn drop(&mut self) {
        use gstreamer::prelude::*;
        let _ = self.pipeline.set_state(gstreamer::State::Null);
    }
}

/// Capture and encode with `desc`, handing each packet to `send` on `room`
/// until it stops.
fn start_capture(room: &Arc<Room>, desc: &str, send: fn(&Room, &[u8], u64)) -> anyhow::Result<gstreamer::Pipeline> {
    use gstreamer as gst;
    use gstreamer_app as gst_app;
    let p = crate::pipeline::parse(desc)?;
    if let Ok(mic) = crate::pipeline::element(&p, "mic") {
        microphone::follow(&mic);
    }
    let sink: gst_app::AppSink = crate::pipeline::element(&p, "asink")?;
    let weak = Arc::downgrade(room);
    sink.set_callbacks(
        gst_app::AppSinkCallbacks::builder()
            .new_sample(move |s| {
                let sample = s.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                let Some(room) = weak.upgrade() else { return Err(gst::FlowError::Eos) };
                if let Some(b) = sample.buffer() {
                    if let Ok(map) = b.map_readable() {
                        send(&room, map.as_slice(), b.pts().map_or(0, gst::ClockTime::nseconds));
                    }
                }
                Ok(gst::FlowSuccess::Ok)
            })
            .build(),
    );
    crate::pipeline::play(&p)?;
    Ok(p)
}

/// Enter `group`'s room (leaving any other). Blocking: call off the UI
/// thread.
pub fn join(group: &str) -> Result<(), invite::MemberError> {
    leave();
    let my_ip = tailscale::get_status().ip.ok_or_else(|| invite::MemberError::Other("not_connected".into()))?;
    let roster = invite::room_join(group, false)?;
    enter(group, None, my_ip, roster);
    Ok(())
}

/// Start the sound of call `key` with `peer` (who answered, or whom we
/// answered). Blocking: call off the UI thread.
pub fn join_call(key: &str, mut peer: Participant) -> Result<(), String> {
    leave();
    let status = tailscale::get_status();
    let device = status.hostname.unwrap_or_else(|| gtk4::glib::host_name().to_string());
    // A paired device on the local network: both sides go by their pairing address.
    let my_ip = match crate::chat::lan_key(&peer.ip) {
        Some(_) => crate::chat::lan_address(&crate::device_key::public_key().ok_or("no device key")?),
        None => status.ip.ok_or("not connected")?,
    };
    // The call goes by who it's with: a paired device's address, or the account.
    let with = if crate::chat::lan_key(&peer.ip).is_some() {
        peer.user = crate::chat::label(&peer.ip);
        peer.ip.clone()
    } else {
        peer.user.clone()
    };
    let me = Participant {
        user: crate::chat::my_user().unwrap_or_else(|| device.clone()),
        device,
        ip: my_ip.clone(),
        muted: false,
    };
    enter(key, Some(with), my_ip, vec![me, peer]);
    Ok(())
}

fn enter(group: &str, call_with: Option<String>, my_ip: String, roster: Vec<Participant>) {
    let (wake, woken) = std::sync::mpsc::sync_channel(1);
    let room = Arc::new(Room {
        group: group.to_string(),
        call_with,
        my_ip,
        muted: AtomicBool::new(false),
        stop: AtomicBool::new(false),
        roster: Mutex::new(roster),
        peers: Mutex::new(HashMap::new()),
        dialing: Mutex::new(HashSet::new()),
        my_last_voice_us: AtomicU64::new(0),
        live: AtomicBool::new(false),
        hand_since_us: AtomicU64::new(0),
        speech_since_us: AtomicU64::new(0),
        levels: Mutex::new(HashMap::new()),
        camera: Mutex::new(None),
        pc_sound: Mutex::new(None),
        pc_sound_switch: Mutex::new(()),
        camera_switch: Mutex::new(()),
        wake,
        sockets: Mutex::default(),
        voice_sequence: AtomicU64::new(0),
        previous_voice: Mutex::new(None),
        sound_sequence: AtomicU64::new(0),
        camera_layers: AtomicU8::new(1),
        camera_history: Mutex::new(camera_history()),
        pacer: pacer::Pacer::new(),
    });
    let mic = start_capture(&room, &mic_desc(&mic_capture()), Room::broadcast);
    match &mic {
        Ok(p) => watch_levels(p, Arc::downgrade(&room), room.my_ip.clone()),
        Err(e) => emit(RoomEvent::Problem(crate::trf!("The microphone can't be used: {error}", "error" => e))),
    }
    if let Ok(mut cur) = current().lock() {
        *cur = Some(room.clone());
    }
    room.reconcile();
    room.emit_view();

    let _ = std::thread::Builder::new().name("biglace-room".into()).spawn(move || {
        let mic = mic.ok();
        keep_current(&room, &woken);
        if let Some(p) = mic {
            use gstreamer::prelude::*;
            let _ = p.set_state(gstreamer::State::Null);
        }
    });
}

/// Until the room is left: presence and reconnects every heartbeat, and the
/// panel told when someone starts or stops talking. Sleeps in between.
fn keep_current(room: &Arc<Room>, woken: &std::sync::mpsc::Receiver<()>) {
    let mut next_beat = std::time::Instant::now() + HEARTBEAT;
    let mut last_view = room.view();
    while !room.stop.load(Ordering::Acquire) {
        let to_beat = next_beat.saturating_duration_since(std::time::Instant::now());
        let _ = woken.recv_timeout(room.talking_ends_in().map_or(to_beat, |ends| ends.min(to_beat)));
        if room.stop.load(Ordering::Acquire) {
            break;
        }
        if std::time::Instant::now() >= next_beat {
            next_beat = std::time::Instant::now() + HEARTBEAT;
            room.keep_datagram_ways_open();
            if room.call_with.is_some() {
                room.reconcile();
            } else {
                match invite::room_join(&room.group, room.muted.load(Ordering::Relaxed)) {
                    Ok(r) => {
                        if let Ok(mut roster) = room.roster.lock() {
                            *roster = r;
                        }
                        room.reconcile();
                    }
                    // Learning that we are out of the group is what leaves its room.
                    Err(invite::MemberError::NotInGroup) => {
                        crate::chat::my_groups_reload();
                    }
                    Err(e) => tailscale::dbg(&format!("room: presence refresh failed: {e:?}")),
                }
            }
        }
        let view = room.view();
        if view != last_view {
            emit(view.clone());
            last_view = view;
        }
    }
}

/// Leave the room we're in, if any. Blocking (tells the panel).
pub fn leave() {
    stage::stop();
    let Some(room) = current().lock().ok().and_then(|mut c| c.take()) else {
        return;
    };
    if let Ok(_switch) = room.pc_sound_switch.lock() {
        stop_pc_sound(&room);
    }
    if let Ok(_switch) = room.camera_switch.lock() {
        let stopped = room.camera.lock().ok().and_then(|mut c| c.take());
        drop(stopped);
    }
    camera::forget(&room.my_ip);
    room.stop.store(true, Ordering::Release);
    let _ = room.wake.try_send(());
    // Wake the datagram threads, which then see the room stopped;
    // `media_socket` makes no more once it sees the stop under this lock.
    if let Ok(sockets) = room.sockets.lock() {
        for socket in sockets.values() {
            datagram::wake(socket);
        }
    }
    if let Ok(mut peers) = room.peers.lock() {
        peers.clear();
    }
    if room.call_with.is_none() {
        let _ = invite::room_leave(&room.group);
    }
    emit(RoomEvent::State { group: None, call_with: None, muted: false, presenting: false, members: vec![] });
}

/// The window shows `ip`'s camera `height` device pixels tall: its layer
/// follows.
pub fn show_camera(ip: &str, height: u32) {
    let Some(room) = room() else { return };
    let changed = room.peers.lock().is_ok_and(|p| p.get(ip).is_some_and(|peer| peer.layers.choice.shown_at(height)));
    if changed {
        room.ask_layers();
    }
}

/// Whether our camera is on in the room we're in.
pub fn camera_on() -> bool {
    room().is_some_and(|room| room.camera_on())
}

/// Turn our camera on (`path`: which one; None: the one picked; at most 30
/// frames a second when `light`) or off.
pub fn set_camera(on: bool, path: Option<String>, light: bool) -> Result<(), String> {
    let room = room().ok_or_else(|| crate::tr!("you are not in a room"))?;
    let _switch = room.camera_switch.lock().map_err(|e| e.to_string())?;
    // Left while waiting for another switch: `leave` already stopped it.
    if !self::room().is_some_and(|current| Arc::ptr_eq(&current, &room)) {
        return Err(crate::tr!("you are not in a room"));
    }
    // A camera opens once: the capture we had closes before the next starts.
    let stopped = room.camera.lock().ok().and_then(|mut c| c.take());
    drop(stopped);
    if !on {
        room.camera_turned_off();
        return Ok(());
    }
    let weak = Arc::downgrade(&room);
    let started = camera::start(path.as_deref(), &room.my_ip, light, move |encoded| {
        if let Some(r) = weak.upgrade() {
            r.broadcast_camera(encoded);
        }
    });
    let capture = match started {
        Ok(capture) => capture,
        Err(e) => {
            room.camera_turned_off();
            return Err(e);
        }
    };
    room.camera_layers.store(capture.layers(), Ordering::Relaxed);
    if let Ok(mut c) = room.camera.lock() {
        let (weak, id) = (Arc::downgrade(&room), capture.id());
        // Under the camera's lock: an error already waiting reaches
        // `camera_failed`, which looks the capture up by id, once it is stored.
        capture.on_error(move |error| {
            // Its own streaming thread can't stop the pipeline it runs in.
            let weak = weak.clone();
            std::thread::spawn(move || {
                if let Some(r) = weak.upgrade() {
                    r.camera_failed(id, &error);
                }
            });
        });
        // Under the same lock `set_live` takes after setting the flag.
        if room.live.load(Ordering::Relaxed) {
            capture.show_live(true);
        }
        *c = Some(capture);
    }
    room.encode_wanted_layers();
    room.send_state();
    room.emit_view();
    Ok(())
}

/// Share the computer's sound with the room, or stop. Blocking: call off
/// the UI thread.
pub fn set_pc_sound(on: bool) -> Result<(), String> {
    let room = room().ok_or_else(|| crate::tr!("you are not in a room"))?;
    let switch = room.pc_sound_switch.lock().map_err(|e| e.to_string())?;
    // Left while waiting for another switch: `leave` already stopped it.
    if !self::room().is_some_and(|current| Arc::ptr_eq(&current, &room)) {
        return Err(crate::tr!("you are not in a room"));
    }
    if on {
        if room.pc_sound.lock().is_ok_and(|p| p.is_some()) {
            return Ok(());
        }
        let source = share_audio::start()?;
        match start_capture(&room, &share_audio::capture_desc(&source), Room::broadcast_sound) {
            Ok(capture) => {
                if let Ok(mut p) = room.pc_sound.lock() {
                    *p = Some(capture);
                }
            }
            Err(e) => {
                share_audio::stop();
                return Err(e.to_string());
            }
        }
    } else {
        stop_pc_sound(&room);
    }
    drop(switch);
    room.send_state();
    room.emit_view();
    Ok(())
}

fn stop_pc_sound(room: &Room) {
    let Some(capture) = room.pc_sound.lock().ok().and_then(|mut p| p.take()) else { return };
    use gstreamer::prelude::*;
    let _ = capture.set_state(gstreamer::State::Null);
    share_audio::stop();
}

/// Our tailnet address in the room (whose picture is our camera's).
pub fn my_ip() -> Option<String> {
    room().map(|r| r.my_ip.clone())
}

/// Mute if speaking, unmute if muted (tray, global shortcut).
pub fn toggle_mute() {
    if let Some(r) = room() {
        set_muted(!r.muted.load(Ordering::Relaxed));
    }
}

/// Tell the room we stream it live, or stopped.
pub fn set_live(live: bool) {
    if let Some(room) = room() {
        room.live.store(live, Ordering::Relaxed);
        if let Some(capture) = room.camera.lock().ok().as_ref().and_then(|c| c.as_ref()) {
            capture.show_live(live);
        }
        std::thread::spawn(move || {
            room.send_state();
            room.emit_view();
        });
    }
}

/// Raise our hand to speak, or lower it.
pub fn set_hand(raised: bool) {
    if let Some(room) = room() {
        room.hand_since_us.store(if raised { now_us().max(1) } else { 0 }, Ordering::Relaxed);
        std::thread::spawn(move || {
            room.send_state();
            room.emit_view();
        });
    }
}

/// Mute or unmute our microphone for everyone.
pub fn set_muted(muted: bool) {
    if let Some(room) = room() {
        room.muted.store(muted, Ordering::Relaxed);
        std::thread::spawn(move || {
            room.send_state();
            room.emit_view();
        });
    }
}

fn respond(mut stream: &TcpStream, status: u16, reason: &str) {
    let _ = write!(stream, "HTTP/1.1 {status} {reason}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
    let _ = stream.flush();
}

/// A peer dials us for `/v1/room/<group>` (agent thread).
pub fn accept(stream: TcpStream, peer: IpAddr, headers: &HashMap<String, String>, identity: &Identity, path: &str) {
    let Some(group) = path.strip_prefix(PATH_PREFIX) else {
        return respond(&stream, 404, "Not Found");
    };
    let Some(room) = room().filter(|r| r.group == group) else {
        return respond(&stream, 409, "Conflict");
    };
    let local = stream
        .local_addr()
        .map(|a| format!("{}:{}", a.ip(), a.port()))
        .unwrap_or_default();
    if let Err(why) = crate::remote::host::verify_caller(headers, peer, &local, path) {
        tailscale::dbg(&format!("room: refused {}@{}: {why}", identity.login, identity.device));
        return respond(&stream, 401, "Unauthorized");
    }
    let ip = peer.to_string();
    // Must be in the same room per the panel (refresh once if it's new).
    if !room.admits(&ip) {
        return respond(&stream, 403, "Forbidden");
    }
    let _ = write!(&stream, "HTTP/1.1 200 OK\r\nContent-Type: application/x-biglace-room\r\n\r\n");
    let _ = stream.set_read_timeout(None);
    let (Ok(reader), Ok(local)) = (stream.try_clone(), stream.local_addr()) else { return };
    let connection = Connection { reader: BufReader::new(reader), stream, device: peer, local: local.ip() };
    room.add_peer(&ip, connection);
}

/// A paired device on the local network in the call `group` with us connects
/// (see `crate::lan`): the call's roster names its pairing address.
#[cfg(target_os = "linux")]
pub fn accept_lan(tls: openssl::ssl::SslStream<TcpStream>, key: &str, group: &str) {
    use crate::lan::pairing::{answer, Handed};
    let ip = crate::chat::lan_address(key);
    let Some(room) = room().filter(|r| r.group == group && r.admits(&ip)) else {
        answer(tls, Some("unavailable"));
        return;
    };
    if let Some(Handed { stream, device, local }) = answer(tls, None) {
        let Ok(reader) = stream.try_clone() else { return };
        room.add_peer(&ip, Connection { stream, reader: BufReader::new(reader), device, local });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A call takes only the two devices that set it up, without asking the panel.
    #[test]
    fn call_admits_only_its_two_devices() {
        let (wake, _woken) = std::sync::mpsc::sync_channel(1);
        let person = |user: &str, ip: &str| Participant { user: user.into(), device: user.into(), ip: ip.into(), muted: false };
        let room = Room {
            call_with: Some("bruna".into()),
            group: "call-ab12".into(),
            my_ip: "100.64.0.1".into(),
            muted: AtomicBool::new(false),
            stop: AtomicBool::new(false),
            roster: Mutex::new(vec![person("tales", "100.64.0.1"), person("bruna", "100.64.0.2")]),
            peers: Mutex::new(HashMap::new()),
            dialing: Mutex::new(HashSet::new()),
            my_last_voice_us: AtomicU64::new(0),
            live: AtomicBool::new(false),
            hand_since_us: AtomicU64::new(0),
            speech_since_us: AtomicU64::new(0),
            levels: Mutex::new(HashMap::new()),
            camera: Mutex::new(None),
            pc_sound: Mutex::new(None),
            pc_sound_switch: Mutex::new(()),
            camera_switch: Mutex::new(()),
            wake,
            sockets: Mutex::default(),
            voice_sequence: AtomicU64::new(0),
            previous_voice: Mutex::new(None),
            sound_sequence: AtomicU64::new(0),
            camera_layers: AtomicU8::new(1),
            camera_history: Mutex::new(camera_history()),
            pacer: pacer::Pacer::new(),
        };
        assert!(room.admits("100.64.0.2"));
        assert!(!room.admits("100.64.0.3"), "another device of the network");
        assert!(!room.admits(""));
    }

    #[test]
    fn exactly_one_side_dials() {
        assert!(dials("100.64.0.3", "100.64.0.17") ^ dials("100.64.0.17", "100.64.0.3"));
        assert!(!dials("100.64.0.3", "100.64.0.3"));
    }

    /// The stage and the member list both redraw on the same changes.
    #[test]
    fn every_listener_hears_a_change() {
        let (stage, members) = (room_view_wakeups(), room_view_wakeups());
        room_view_changed();
        assert!(stage.try_recv().is_ok(), "the stage missed it");
        assert!(members.try_recv().is_ok(), "the member list missed it");
    }

    /// The microphone chain reports how loud it is: a tone reads loud,
    /// silence reads zero (what the talking animation follows).
    #[test]
    fn microphone_level_follows_the_sound() {
        use gstreamer as gst;
        use gstreamer::prelude::*;
        let _turn = crate::remote::heavy_test();
        if gst::init().is_err() || gst::ElementFactory::find("level").is_none() {
            eprintln!("no level element here; skipping");
            return;
        }
        let measure = |wave: &str| -> f32 {
            let desc = mic_desc(&format!("audiotestsrc num-buffers=25 samplesperbuffer=960 volume=0.3 wave={wave}"));
            let p = crate::pipeline::parse(&desc).unwrap();
            p.set_state(gst::State::Playing).unwrap();
            let bus = p.bus().unwrap();
            let mut loudest: f32 = 0.0;
            let mut seen = 0;
            while let Some(msg) = bus.timed_pop_filtered(
                gst::ClockTime::from_seconds(3),
                &[gst::MessageType::Element, gst::MessageType::Eos],
            ) {
                if msg.type_() == gst::MessageType::Eos {
                    break;
                }
                if let Some(v) = msg.structure().filter(|s| s.name() == "level").and_then(loudness) {
                    loudest = loudest.max(v);
                    seen += 1;
                }
            }
            p.set_state(gst::State::Null).unwrap();
            assert!(seen > 5, "only {seen} level messages");
            loudest
        };
        let tone = measure("sine");
        let quiet = measure("silence");
        assert!(tone > 0.6, "tone reads {tone}");
        assert!(quiet < 0.05, "silence reads {quiet}");
    }

    /// A voice's level reaches the room and wakes the stage straight from
    /// the pipeline: no thread waits on the bus for it.
    #[test]
    fn levels_arrive_without_a_polling_thread() {
        use gstreamer as gst;
        use gstreamer::prelude::*;
        let _turn = crate::remote::heavy_test();
        if gst::init().is_err() || gst::ElementFactory::find("level").is_none() {
            eprintln!("no level element here; skipping");
            return;
        }
        let room = test_room("familia", Vec::new(), std::sync::mpsc::sync_channel(1).0);
        let changes = room_view_wakeups();
        let p = crate::pipeline::parse(
            "audiotestsrc is-live=true samplesperbuffer=960 volume=0.3 \
             ! level name=level interval=50000000 post-messages=true ! fakesink sync=false",
        )
        .unwrap();
        watch_levels(&p, Arc::downgrade(&room), "100.64.0.9".into());
        p.set_state(gst::State::Playing).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        let level = loop {
            let level = room.levels.lock().unwrap().get("100.64.0.9").map(|(v, _)| *v);
            if level.is_some() || std::time::Instant::now() > deadline {
                break level;
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        let threads: Vec<String> = std::fs::read_dir("/proc/self/task")
            .unwrap()
            .filter_map(|t| std::fs::read_to_string(t.ok()?.path().join("comm")).ok())
            .collect();
        p.set_state(gst::State::Null).unwrap();
        assert!(level.is_some_and(speaking), "level {level:?}");
        assert!(changes.try_recv().is_ok(), "the stage was not told");
        assert!(!threads.iter().any(|t| t.starts_with("biglace-room-le")), "a thread waits on the bus");
    }

    /// The room thread sleeps while nothing changes, and tells the panel
    /// when we start talking and again when we stop.
    #[cfg(target_os = "linux")]
    #[test]
    fn room_thread_sleeps_until_someone_talks() {
        let switches = |tid: &str| -> u64 {
            std::fs::read_to_string(format!("/proc/self/task/{tid}/status"))
                .unwrap()
                .lines()
                .find_map(|l| l.strip_prefix("voluntary_ctxt_switches:"))
                .and_then(|n| n.trim().parse().ok())
                .unwrap()
        };
        let (wake, woken) = std::sync::mpsc::sync_channel(1);
        let room = test_room("talk-test", vec![Participant { user: "ana".into(), device: "pc".into(), ip: "100.64.0.1".into(), muted: false }], wake);
        let events = events();
        let (tid_tx, tid_rx) = std::sync::mpsc::channel();
        let worker = {
            let room = room.clone();
            std::thread::spawn(move || {
                let _ = tid_tx.send(std::fs::read_link("/proc/thread-self").unwrap().file_name().unwrap().to_owned());
                keep_current(&room, &woken);
            })
        };
        let tid = tid_rx.recv().unwrap().to_string_lossy().into_owned();
        std::thread::sleep(Duration::from_millis(100));
        let start = switches(&tid);
        std::thread::sleep(Duration::from_millis(500));
        let idle = switches(&tid) - start;

        room.heard_voice(&room.my_last_voice_us);
        std::thread::sleep(Duration::from_micros(TALKING_HOLD_US) + Duration::from_millis(200));
        room.stop.store(true, Ordering::Release);
        let _ = room.wake.try_send(());
        worker.join().unwrap();

        let talking: Vec<bool> = std::iter::from_fn(|| events.try_recv().ok())
            .filter_map(|e| match e {
                RoomEvent::State { group: Some(group), members, .. } if group == "talk-test" => Some(members[0].talking),
                _ => None,
            })
            .collect();
        assert!(idle <= 1, "wakeups in 500 ms idle: {idle}");
        assert_eq!(talking, [true, false]);
    }

    /// The microphone's packets, `seconds` of a tone, with their timestamps.
    fn encoded_tone(seconds: u32) -> Vec<(Vec<u8>, u64)> {
        use gstreamer as gst;
        use gstreamer::prelude::*;
        let desc = mic_desc(&format!("audiotestsrc num-buffers={} samplesperbuffer=960 wave=sine volume=0.3", seconds * 50));
        let p = crate::pipeline::parse(&desc).unwrap();
        let sink = crate::pipeline::element::<gstreamer_app::AppSink>(&p, "asink").unwrap();
        p.set_state(gst::State::Playing).unwrap();
        let mut out = Vec::new();
        while let Some(s) = sink.try_pull_sample(gst::ClockTime::from_seconds(3)) {
            let b = s.buffer().unwrap();
            out.push((b.map_readable().unwrap().as_slice().to_vec(), b.pts().map_or(0, gst::ClockTime::nseconds)));
        }
        p.set_state(gst::State::Null).unwrap();
        out
    }

    /// One buffer of sound out of a playback pipeline: when it reached the
    /// speaker (ms from the start), its timestamp (ms) and its samples.
    struct Heard {
        at_ms: u64,
        pts_ms: Option<u64>,
        samples: u64,
    }

    /// Plays `arrivals` (when each buffer reaches the pipeline, in ms from
    /// the start) through playback pipeline `desc`, in real time, into a
    /// speaker that keeps the pipeline's `sync`.
    fn play_in_real_time(desc: &str, arrivals: Vec<(u64, Vec<u8>)>) -> Vec<Heard> {
        use gstreamer as gst;
        use gstreamer::prelude::*;
        let desc = desc.replace("autoaudiosink", "audio/x-raw,format=S16LE,channels=1,rate=48000 ! appsink name=out");
        let p = crate::pipeline::parse(&desc).unwrap();
        let src = crate::pipeline::element::<gstreamer_app::AppSrc>(&p, "asrc").unwrap();
        let out = crate::pipeline::element::<gstreamer_app::AppSink>(&p, "out").unwrap();
        p.set_state(gst::State::Playing).unwrap();
        let start = std::time::Instant::now();
        let feeder = std::thread::spawn(move || {
            for (at, buffer) in arrivals {
                std::thread::sleep(Duration::from_millis(at).saturating_sub(start.elapsed()));
                src.push_buffer(gst::Buffer::from_slice(buffer)).unwrap();
            }
        });
        let mut heard = Vec::new();
        while let Some(s) = out.try_pull_sample(gst::ClockTime::from_mseconds(500)) {
            let buffer = s.buffer().unwrap();
            heard.push(Heard {
                at_ms: start.elapsed().as_millis() as u64,
                pts_ms: buffer.pts().map(gst::ClockTime::mseconds),
                samples: buffer.size() as u64 / 2,
            });
        }
        feeder.join().unwrap();
        p.set_state(gst::State::Null).unwrap();
        heard
    }

    /// A deterministic stand-in for network jitter.
    fn jitter() -> impl FnMut() -> u32 {
        let mut seed = 0x2545_f491u32;
        move || {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            seed >> 8
        }
    }

    /// Guards: regression: a call losing 10% of its packets (and a burst of
    /// three) with up to 40 ms of jitter keeps playing on time through the
    /// jitter buffer: losses are filled, not waited for, as a TCP stream
    /// waiting for each one sent again would.
    #[test]
    fn lost_packets_are_filled_on_time() {
        let _turn = crate::remote::heavy_test();
        if gstreamer::init().is_err() || gstreamer::ElementFactory::find("rtpjitterbuffer").is_none() {
            eprintln!("no rtpjitterbuffer here; skipping");
            return;
        }
        let packets = encoded_tone(4);
        let mut random = jitter();
        let lost: Vec<bool> = (0..packets.len()).map(|i| (60..63).contains(&i) || random().is_multiple_of(10)).collect();
        let datagrams: Vec<(u64, Vec<u8>)> = packets
            .iter()
            .enumerate()
            .filter(|&(i, _)| !lost[i])
            .map(|(i, (opus, pts))| {
                let sequence = i as u32 + 1;
                (i as u64 * 20 + u64::from(random() % 40), voice::rtp(sequence, voice::rtp_timestamp(*pts), opus))
            })
            .collect();
        let heard = play_in_real_time(voice::PLAYBACK_DESC, datagrams);
        // A listener from the first sound on plays 48 samples a ms; how far
        // the sound fell behind what it needed.
        let (mut samples, mut late) = (0, 0);
        for h in &heard {
            late = late.max(h.at_ms.saturating_sub(heard[0].at_ms + samples / 48));
            samples += h.samples;
        }
        let played = samples / 48;
        assert!(late <= 60, "datagrams: fell {late} ms behind");
        assert!(played >= 3_900, "datagrams: {played} ms of sound out of 4000");
    }

    /// Guards: regression: voice arriving up to 90 ms unevenly, as over a
    /// busy home connection, reaches the speaker whole: the jitter buffer
    /// waits as long as that, where at a fixed 60 ms every later packet was lost.
    #[test]
    fn uneven_internet_plays_whole() {
        use gstreamer as gst;
        use gstreamer::prelude::*;
        let _turn = crate::remote::heavy_test();
        if gstreamer::init().is_err() || gstreamer::ElementFactory::find("rtpjitterbuffer").is_none() {
            eprintln!("no rtpjitterbuffer here; skipping");
            return;
        }
        let mut random = jitter();
        let mut arrivals: Vec<(u64, usize)> = (0..200).map(|i| (i as u64 * 20 + u64::from(random() % 90), i)).collect();
        arrivals.sort_unstable();
        let packets = encoded_tone(4);
        let p = crate::pipeline::parse(&voice::PLAYBACK_DESC.replace("autoaudiosink", "fakesink")).unwrap();
        let src = crate::pipeline::element::<gstreamer_app::AppSrc>(&p, "asrc").unwrap();
        let jitter_buffer = crate::pipeline::element::<gstreamer::Element>(&p, "jbuf").unwrap();
        let mut ingress = voice::Ingress::adaptive(&p, src).unwrap();
        p.set_state(gst::State::Playing).unwrap();
        let start = std::time::Instant::now();
        for (at, i) in arrivals {
            std::thread::sleep(Duration::from_millis(at).saturating_sub(start.elapsed()));
            let (opus, pts) = &packets[i];
            ingress.push(i as u32 + 1, voice::rtp_timestamp(*pts), opus, std::time::Instant::now());
        }
        std::thread::sleep(Duration::from_millis(300));
        let stats = jitter_buffer.property::<gst::Structure>("stats");
        p.set_state(gst::State::Null).unwrap();
        let count = |key: &str| stats.get::<u64>(key).unwrap();
        let (lost, late) = (count("num-lost"), count("num-late"));
        assert!(lost + late <= 4, "{lost} packets lost and {late} late out of 200");
    }

    /// Guards: regression: speech after pauses (DTX or a muted stretch, which
    /// take no sequence numbers) arriving up to 30 ms unevenly reaches the
    /// speaker evenly, each sound at its timestamp: played on arrival, every
    /// late packet after a pause was a gap in the voice.
    #[test]
    fn speech_after_pauses_plays_evenly() {
        let _turn = crate::remote::heavy_test();
        if gstreamer::init().is_err() || gstreamer::ElementFactory::find("rtpjitterbuffer").is_none() {
            eprintln!("no rtpjitterbuffer here; skipping");
            return;
        }
        let mut random = jitter();
        let mut sequence = 0;
        // 400 ms of speech, then 400 ms of pause.
        let datagrams: Vec<(u64, Vec<u8>)> = encoded_tone(3)
            .iter()
            .enumerate()
            .filter(|&(i, _)| (i / 20) % 2 == 0)
            .map(|(i, (opus, pts))| {
                sequence += 1;
                (i as u64 * 20 + u64::from(random() % 30), voice::rtp(sequence, voice::rtp_timestamp(*pts), opus))
            })
            .collect();
        let heard = play_in_real_time(voice::PLAYBACK_DESC, datagrams);
        let offsets: Vec<i64> = heard.iter().filter_map(|h| Some(h.at_ms as i64 - h.pts_ms? as i64)).collect();
        let spread = offsets.iter().max().unwrap() - offsets.iter().min().unwrap();
        assert!(spread <= 10, "the voice reached the speaker {spread} ms unevenly");
        let played = heard.iter().map(|h| h.samples).sum::<u64>() / 48;
        assert!(played >= 1_500, "{played} ms of sound out of 1600");
    }

    /// Speech that began after the hand went up and lasts lowers it; speech
    /// already going when it went up, or into a muted microphone, does not.
    #[test]
    fn speaking_lowers_raised_hand() {
        let lowered = |raised_ago: u64, speaking_for: u64, muted: bool| {
            let room = test_room("familia", Vec::new(), std::sync::mpsc::sync_channel(1).0);
            let now = now_us();
            room.muted.store(muted, Ordering::Relaxed);
            room.hand_since_us.store(now - raised_ago, Ordering::Relaxed);
            room.speech_since_us.store(now - speaking_for, Ordering::Relaxed);
            room.my_last_voice_us.store(now, Ordering::Relaxed);
            room.heard_own_speech();
            room.hand_since_us.load(Ordering::Relaxed) == 0
        };
        assert!(lowered(5_000_000, 3_000_000, false));
        assert!(!lowered(5_000_000, 1_000_000, false), "too short a stretch");
        assert!(!lowered(1_000_000, 3_000_000, false), "already speaking when raised");
        assert!(!lowered(5_000_000, 3_000_000, true), "muted");
    }

    /// A room of us alone (100.64.0.1) for the tests.
    fn test_room(group: &str, roster: Vec<Participant>, wake: std::sync::mpsc::SyncSender<()>) -> Arc<Room> {
        Arc::new(Room {
            call_with: None,
            group: group.into(),
            my_ip: "100.64.0.1".into(),
            muted: AtomicBool::new(false),
            stop: AtomicBool::new(false),
            roster: Mutex::new(roster),
            peers: Mutex::default(),
            dialing: Mutex::default(),
            my_last_voice_us: AtomicU64::new(0),
            live: AtomicBool::new(false),
            hand_since_us: AtomicU64::new(0),
            speech_since_us: AtomicU64::new(0),
            levels: Mutex::default(),
            camera: Mutex::default(),
            pc_sound: Mutex::default(),
            pc_sound_switch: Mutex::default(),
            camera_switch: Mutex::default(),
            wake,
            sockets: Mutex::default(),
            voice_sequence: AtomicU64::new(0),
            previous_voice: Mutex::new(None),
            sound_sequence: AtomicU64::new(0),
            camera_layers: AtomicU8::new(1),
            camera_history: Mutex::new(camera_history()),
            pacer: pacer::Pacer::new(),
        })
    }

    /// Guards: regression: a peer reached through a second local address
    /// (the local network after the tailnet) gets datagrams from that
    /// address, and a left room opens no socket.
    #[test]
    fn media_sockets_follow_each_local_address() {
        let (wake, _woken) = std::sync::mpsc::sync_channel(1);
        let room = test_room("g", vec![], wake);
        let local = |last: u8| std::net::IpAddr::from([127, 0, 0, last]);
        let first = room.media_socket(local(1)).expect("socket on 127.0.0.1");
        let second = room.media_socket(local(2)).expect("socket on 127.0.0.2");
        assert_eq!(first.local_addr().unwrap().ip(), local(1));
        assert_eq!(second.local_addr().unwrap().ip(), local(2));
        assert!(Arc::ptr_eq(&first, &room.media_socket(local(1)).unwrap()), "one socket per address");
        room.stop.store(true, Ordering::Release);
        assert!(room.media_socket(local(3)).is_none());
        for socket in room.sockets.lock().unwrap().values() {
            datagram::wake(socket);
        }
    }

    /// Talking follows loudness, not packets: background noise that the
    /// encoder still sends in full packets leaves a person quiet.
    #[test]
    fn only_speech_loudness_counts_as_talking() {
        use gstreamer as gst;
        use gstreamer::prelude::*;
        let _turn = crate::remote::heavy_test();
        if gst::init().is_err() || gst::ElementFactory::find("level").is_none() {
            eprintln!("no level element here; skipping");
            return;
        }
        let talked = |source: &str| -> bool {
            let room = test_room("familia", Vec::new(), std::sync::mpsc::sync_channel(1).0);
            let p = crate::pipeline::parse(&format!(
                "{source} num-buffers=25 samplesperbuffer=960 ! level name=level interval=50000000 post-messages=true ! fakesink"
            ))
            .unwrap();
            watch_levels(&p, Arc::downgrade(&room), "100.64.0.1".into());
            p.set_state(gst::State::Playing).unwrap();
            // The level handler takes every bus message, EOS too: give the
            // 25 buffers (0.5 s of sound, unsynced) time to pass.
            std::thread::sleep(Duration::from_millis(500));
            p.set_state(gst::State::Null).unwrap();
            room.my_last_voice_us.load(Ordering::Relaxed) != 0
        };
        // -60 dBFS of hiss: a fan or a quiet room, above what Opus DTX drops.
        assert!(!talked("audiotestsrc wave=pink-noise volume=0.001"), "noise counted as talking");
        assert!(talked("audiotestsrc wave=sine volume=0.3"), "a voice-level tone was not talking");
    }

    /// The microphone pipeline (a test tone here) produces voice Opus, and
    /// mostly-silent input gets DTX'd down to tiny packets.
    #[test]
    fn voice_chain_encodes_with_dtx() {
        use gstreamer as gst;
        use gstreamer::prelude::*;
        let _turn = crate::remote::heavy_test();
        if gst::init().is_err() || gst::ElementFactory::find("opusenc").is_none() {
            return;
        }
        let encode = |wave: &str| -> Vec<Vec<u8>> {
            let desc = mic_desc(&format!("audiotestsrc num-buffers=50 samplesperbuffer=960 wave={wave}"));
            let p = crate::pipeline::parse(&desc).unwrap();
            let sink = crate::pipeline::element::<gstreamer_app::AppSink>(&p, "asink").unwrap();
            p.set_state(gst::State::Playing).unwrap();
            let mut out = Vec::new();
            while let Some(s) = sink.try_pull_sample(gst::ClockTime::from_seconds(3)) {
                out.push(s.buffer().unwrap().map_readable().unwrap().as_slice().to_vec());
            }
            p.set_state(gst::State::Null).unwrap();
            out
        };
        let voice = encode("sine");
        let silence = encode("silence");
        assert!(voice.len() >= 20, "{} packets", voice.len());
        // DTX packets during silence are a few bytes; voice is more.
        let speech = |p: &&Vec<u8>| p.len() > 12;
        assert!(voice.iter().filter(speech).count() > voice.len() / 2);
        assert!(
            silence.iter().filter(speech).count() < silence.len() / 4,
            "silence isn't DTX'd: {:?}",
            silence.iter().map(Vec::len).collect::<Vec<_>>()
        );
    }
}
