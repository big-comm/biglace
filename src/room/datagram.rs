//! A room's datagrams to and from each peer: its voice (see `voice`) and its
//! camera (see `camera` and `resend`). A datagram lost costs only itself,
//! which Opus conceals for the voice and a resend or a keyframe repairs for
//! the camera.
//!
//! - Each side tells each peer, in its room state over their authenticated
//!   connection (WireGuard on the tailnet, TLS on the local network), the
//!   port it receives on and a key it seals with, fresh for that connection,
//!   and whether it takes the camera in datagrams.
//! - A datagram is `[kind][sequence]` in the clear and its body sealed with
//!   ChaCha20-Poly1305 under the sender's key; the kind and sequence are the
//!   associated data and, together, the nonce. A counter stops at its last
//!   sequence rather than seal a nonce again, and each sequence is taken
//!   once, within a window behind the newest of its counter. Only the
//!   peer's address, as its connection gives it, and its advertised port
//!   are listened to, and nothing is ever sent in answer to a datagram that
//!   did not open.
//! - A voice packet to a peer that takes them carries the one before it as
//!   well, when that one is recent enough to still be played: a single
//!   datagram lost then costs nothing, where Opus concealment alone is heard.
//! - The computer's sound, when someone shares it with the room, goes in its
//!   own kind: stereo Opus at music quality, to the peers that play it.
//! - A keepalive every heartbeat keeps a firewall's way in open, also while
//!   a side sends nothing (muted, silent, no camera).

use std::net::{IpAddr, SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use base64::Engine as _;
use openssl::symm::{decrypt_aead, encrypt_aead, Cipher};

/// Datagram kinds.
const VOICE: u8 = 1;
const KEEPALIVE: u8 = 2;
/// One RTP packet of the camera.
const VIDEO: u8 = 3;
/// RTP sequences of the camera to send again (big-endian u16s).
const RESEND: u8 = 4;
const KEYFRAME: u8 = 5;
/// A voice packet and the one before it: `[timestamp][previous timestamp]
/// [previous length (u16)][previous opus][opus]`, the previous one being
/// sequence - 1.
const VOICE_REDUNDANT: u8 = 6;
/// One Opus packet of the computer's sound: `[timestamp][opus]`, as `VOICE`.
const SOUND: u8 = 7;
/// The previous packet goes along only within this many 48 kHz ticks (60
/// ms, the jitter buffer's least wait): an older one would arrive too late.
const REDUNDANT_SPAN: u32 = 3 * 960;
/// Kind and sequence, in the clear.
const HEADER: usize = 5;
const TAG: usize = 16;
/// Larger datagrams are refused unopened: a voice packet is under 400
/// bytes (two 64 kbit/s frames), a sound packet under 400, a camera packet
/// under `camera::RTP_MTU`.
pub const MAX_DATAGRAM: usize = 1400;
/// The most camera packets one resend request names.
pub const MAX_RESEND: usize = 64;

/// A fresh random key, for one direction of one connection.
pub fn new_key() -> [u8; 32] {
    let mut key = [0u8; 32];
    getrandom::getrandom(&mut key).expect("the OS random source failed");
    key
}

/// The next sequence of `counter`, or None once every one was used.
pub fn next_sequence(counter: &AtomicU64) -> Option<u32> {
    u32::try_from(counter.fetch_add(1, Ordering::Relaxed).saturating_add(1)).ok()
}

/// The sequences of one kind already taken from a peer: the newest, and
/// which of the `64 * WORDS` before it arrived (RFC 6479's sliding window).
struct Seen<const WORDS: usize> {
    newest: u32,
    /// Bit `i` of the window: sequence `newest - i` was taken.
    bits: [u64; WORDS],
}

impl<const WORDS: usize> Seen<WORDS> {
    const SPAN: u32 = 64 * WORDS as u32;

    fn new() -> Self {
        Self { newest: 0, bits: [0; WORDS] }
    }

    /// Take `sequence` if it was not taken and is within the window.
    fn take(&mut self, sequence: u32) -> bool {
        if sequence > self.newest {
            self.slide(sequence - self.newest);
            self.newest = sequence;
            self.bits[0] |= 1;
            return true;
        }
        let behind = self.newest - sequence;
        if behind >= Self::SPAN {
            return false;
        }
        let (word, bit) = ((behind / 64) as usize, behind % 64);
        if self.bits[word] & (1 << bit) != 0 {
            return false;
        }
        self.bits[word] |= 1 << bit;
        true
    }

    /// Move every bit `by` places further behind.
    fn slide(&mut self, by: u32) {
        if by >= Self::SPAN {
            self.bits = [0; WORDS];
            return;
        }
        let (words, bits) = ((by / 64) as usize, by % 64);
        for i in (0..WORDS).rev() {
            let from = i.checked_sub(words);
            let high = from.map_or(0, |f| self.bits[f] << bits);
            let carry = match from.and_then(|f| f.checked_sub(1)) {
                Some(f) if bits > 0 => self.bits[f] >> (64 - bits),
                _ => 0,
            };
            self.bits[i] = high | carry;
        }
    }
}

/// Take `sequence` from `seen`; false for a replay.
fn fresh<const WORDS: usize>(seen: &Mutex<Seen<WORDS>>, sequence: u32) -> bool {
    seen.lock().is_ok_and(|mut s| s.take(sequence))
}

fn nonce(kind: u8, sequence: u32) -> [u8; 12] {
    let mut n = [0u8; 12];
    n[0] = kind;
    n[8..].copy_from_slice(&sequence.to_be_bytes());
    n
}

/// `body` sealed as datagram `kind` number `sequence`.
fn seal(key: &[u8; 32], kind: u8, sequence: u32, body: &[u8]) -> Vec<u8> {
    let mut header = [0u8; HEADER];
    header[0] = kind;
    header[1..].copy_from_slice(&sequence.to_be_bytes());
    let mut tag = [0u8; TAG];
    let sealed = encrypt_aead(Cipher::chacha20_poly1305(), key, Some(&nonce(kind, sequence)), &header, body, &mut tag)
        .expect("ChaCha20-Poly1305 with a 32-byte key and a 12-byte nonce");
    let mut d = Vec::with_capacity(HEADER + sealed.len() + TAG);
    d.extend_from_slice(&header);
    d.extend_from_slice(&sealed);
    d.extend_from_slice(&tag);
    d
}

/// The kind, sequence and body of a datagram sealed under `key`; `None` for
/// anything else.
fn open(key: &[u8; 32], datagram: &[u8]) -> Option<(u8, u32, Vec<u8>)> {
    if datagram.len() < HEADER + TAG || datagram.len() > MAX_DATAGRAM {
        return None;
    }
    let (header, rest) = datagram.split_at(HEADER);
    let (sealed, tag) = rest.split_at(rest.len() - TAG);
    let kind = header[0];
    let sequence = u32::from_be_bytes([header[1], header[2], header[3], header[4]]);
    let body = decrypt_aead(Cipher::chacha20_poly1305(), key, Some(&nonce(kind, sequence)), header, sealed, tag).ok()?;
    Some((kind, sequence, body))
}

/// One Opus packet of a voice, as the room numbered and stamped it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VoiceFrame {
    pub sequence: u32,
    /// 48 kHz ticks on the sender's encoder clock.
    pub timestamp: u32,
    pub opus: Vec<u8>,
}

/// What a peer's datagram held.
#[derive(Debug, PartialEq, Eq)]
pub enum Datagram {
    /// Voice not taken before: the packet a datagram carries again (the
    /// one before its own) and its own.
    Voice { carried: Option<VoiceFrame>, own: Option<VoiceFrame> },
    /// A packet of the computer's sound it shares.
    Sound(VoiceFrame),
    /// One RTP packet of its camera.
    Video(Vec<u8>),
    /// It asks for these RTP sequences of our camera again.
    Resend(Vec<u16>),
    /// It asks our camera for a keyframe.
    Keyframe,
    Keepalive,
}

/// One peer's datagrams: its address, the socket and key we send with,
/// what it advertised, and which of its sequences were taken.
pub struct PeerLink {
    address: IpAddr,
    /// On the local address our connection to the peer uses (None when it
    /// could not be opened: then nothing goes either way in datagrams).
    socket: Option<Arc<UdpSocket>>,
    seal_key: [u8; 32],
    /// The peer's datagram port (0 until it advertised one) and key.
    port: AtomicU16,
    open_key: Mutex<Option<[u8; 32]>>,
    takes_video: AtomicBool,
    takes_redundant_voice: AtomicBool,
    takes_sound: AtomicBool,
    voice_seen: Mutex<Seen<1>>,
    sound_seen: Mutex<Seen<1>>,
    video_seen: Mutex<Seen<8>>,
    requests_seen: Mutex<Seen<1>>,
    keepalives_seen: Mutex<Seen<1>>,
    /// Our own sequences of the kinds counted per peer.
    keepalives: AtomicU64,
    requests: AtomicU64,
}

impl PeerLink {
    /// `address`: where the peer's connection comes from, so where its
    /// datagrams must come from too.
    pub fn new(address: IpAddr, socket: Option<Arc<UdpSocket>>) -> Self {
        Self {
            address,
            socket,
            seal_key: new_key(),
            port: AtomicU16::new(0),
            open_key: Mutex::new(None),
            takes_video: AtomicBool::new(false),
            takes_redundant_voice: AtomicBool::new(false),
            takes_sound: AtomicBool::new(false),
            voice_seen: Mutex::new(Seen::new()),
            sound_seen: Mutex::new(Seen::new()),
            video_seen: Mutex::new(Seen::new()),
            requests_seen: Mutex::new(Seen::new()),
            keepalives_seen: Mutex::new(Seen::new()),
            keepalives: AtomicU64::new(0),
            requests: AtomicU64::new(0),
        }
    }

    pub fn address(&self) -> IpAddr {
        self.address
    }

    /// What goes in our room state to this peer, as `datagrams`: our port, the
    /// key we seal with, and that we take the camera, redundant voice and the
    /// computer's sound in datagrams. Port 0 (no socket) is refused by the
    /// peer, which keeps to the connection.
    pub fn advert(&self) -> serde_json::Value {
        let port = self.socket.as_ref().and_then(|s| s.local_addr().ok()).map_or(0, |a| a.port());
        serde_json::json!({
            "port": port,
            "key": base64::engine::general_purpose::STANDARD.encode(self.seal_key),
            "video": true,
            "redundant_voice": true,
            "sound": true,
        })
    }

    /// Take the peer's `datagrams` advert. Returns whether it was well formed.
    pub fn learn(&self, advert: &serde_json::Value) -> bool {
        let port = advert.get("port").and_then(serde_json::Value::as_u64).and_then(|p| u16::try_from(p).ok());
        let key = advert
            .get("key")
            .and_then(serde_json::Value::as_str)
            .and_then(|k| base64::engine::general_purpose::STANDARD.decode(k).ok())
            .and_then(|k| <[u8; 32]>::try_from(k).ok());
        let (Some(port), Some(key)) = (port.filter(|&p| p != 0), key) else { return false };
        self.port.store(port, Ordering::Relaxed);
        self.takes_video.store(advert.get("video").and_then(serde_json::Value::as_bool) == Some(true), Ordering::Relaxed);
        self.takes_redundant_voice
            .store(advert.get("redundant_voice").and_then(serde_json::Value::as_bool) == Some(true), Ordering::Relaxed);
        self.takes_sound.store(advert.get("sound").and_then(serde_json::Value::as_bool) == Some(true), Ordering::Relaxed);
        if let Ok(mut k) = self.open_key.lock() {
            *k = Some(key);
        }
        true
    }

    /// Whether our camera goes to this peer in datagrams: both sides have a
    /// socket and it takes them. Otherwise it goes over the connection.
    pub fn takes_video(&self) -> bool {
        self.takes_video.load(Ordering::Relaxed) && self.socket.is_some() && self.destination().is_some()
    }

    /// Where its datagrams go, once it advertised a port.
    fn destination(&self) -> Option<SocketAddr> {
        let port = self.port.load(Ordering::Relaxed);
        (port != 0).then_some(SocketAddr::new(self.address, port))
    }

    fn send(&self, kind: u8, sequence: u32, body: &[u8]) {
        if let (Some(socket), Some(to)) = (&self.socket, self.destination()) {
            let _ = socket.send_to(&seal(&self.seal_key, kind, sequence, body), to);
        }
    }

    /// Send voice packet `frame`, with `previous` (the room's packet before
    /// it) when the peer takes it and it can still be played.
    pub fn send_voice(&self, frame: &VoiceFrame, previous: Option<&VoiceFrame>) {
        let previous = previous.filter(|p| {
            self.takes_redundant_voice.load(Ordering::Relaxed)
                && p.sequence.wrapping_add(1) == frame.sequence
                && frame.timestamp.wrapping_sub(p.timestamp) <= REDUNDANT_SPAN
        });
        let previous = previous.and_then(|p| Some((p, u16::try_from(p.opus.len()).ok()?)));
        let mut body = Vec::with_capacity(10 + frame.opus.len() + previous.map_or(0, |(p, _)| p.opus.len()));
        body.extend_from_slice(&frame.timestamp.to_be_bytes());
        let kind = match previous {
            Some((p, length)) => {
                body.extend_from_slice(&p.timestamp.to_be_bytes());
                body.extend_from_slice(&length.to_be_bytes());
                body.extend_from_slice(&p.opus);
                VOICE_REDUNDANT
            }
            None => VOICE,
        };
        body.extend_from_slice(&frame.opus);
        self.send(kind, frame.sequence, &body);
    }

    /// Send a packet of the computer's sound, when the peer plays it.
    pub fn send_sound(&self, frame: &VoiceFrame) {
        if !self.takes_sound.load(Ordering::Relaxed) {
            return;
        }
        let mut body = Vec::with_capacity(4 + frame.opus.len());
        body.extend_from_slice(&frame.timestamp.to_be_bytes());
        body.extend_from_slice(&frame.opus);
        self.send(SOUND, frame.sequence, &body);
    }

    /// Send camera RTP packet `rtp` as datagram `sequence` (the room's count;
    /// a packet sent again takes a new one).
    pub fn send_video(&self, sequence: u32, rtp: &[u8]) {
        self.send(VIDEO, sequence, rtp);
    }

    /// Ask for these RTP sequences of its camera again, at most `MAX_RESEND`.
    pub fn send_resend(&self, sequences: &[u16]) {
        let body: Vec<u8> = sequences.iter().take(MAX_RESEND).flat_map(|s| s.to_be_bytes()).collect();
        if let Some(sequence) = next_sequence(&self.requests) {
            self.send(RESEND, sequence, &body);
        }
    }

    /// Ask its camera for a keyframe.
    pub fn send_keyframe_request(&self) {
        if let Some(sequence) = next_sequence(&self.requests) {
            self.send(KEYFRAME, sequence, &[]);
        }
    }

    pub fn send_keepalive(&self) {
        if let Some(sequence) = next_sequence(&self.keepalives) {
            self.send(KEEPALIVE, sequence, &[]);
        }
    }

    /// A datagram that came from `from`: what it held, if it is this peer's,
    /// opens under its key and is not a replay.
    pub fn receive(&self, from: SocketAddr, datagram: &[u8]) -> Option<Datagram> {
        if self.destination() != Some(from) {
            return None;
        }
        let key = (*self.open_key.lock().ok()?)?;
        let (kind, sequence, body) = open(&key, datagram)?;
        match kind {
            VOICE if body.len() >= 4 && fresh(&self.voice_seen, sequence) => {
                let timestamp = u32::from_be_bytes(body[..4].try_into().ok()?);
                Some(Datagram::Voice { carried: None, own: Some(VoiceFrame { sequence, timestamp, opus: body[4..].to_vec() }) })
            }
            VOICE_REDUNDANT => self.redundant_voice(sequence, &body),
            SOUND if body.len() >= 4 && fresh(&self.sound_seen, sequence) => {
                let timestamp = u32::from_be_bytes(body[..4].try_into().ok()?);
                Some(Datagram::Sound(VoiceFrame { sequence, timestamp, opus: body[4..].to_vec() }))
            }
            VIDEO if body.len() >= 12 && fresh(&self.video_seen, sequence) => Some(Datagram::Video(body)),
            RESEND if body.len() % 2 == 0 && body.len() <= 2 * MAX_RESEND && fresh(&self.requests_seen, sequence) => {
                Some(Datagram::Resend(body.as_chunks::<2>().0.iter().map(|s| u16::from_be_bytes(*s)).collect()))
            }
            KEYFRAME if fresh(&self.requests_seen, sequence) => Some(Datagram::Keyframe),
            KEEPALIVE if fresh(&self.keepalives_seen, sequence) => Some(Datagram::Keepalive),
            _ => None,
        }
    }

    /// The packets of a `VOICE_REDUNDANT` body not taken before.
    fn redundant_voice(&self, sequence: u32, body: &[u8]) -> Option<Datagram> {
        let (timestamp, rest) = body.split_first_chunk::<4>()?;
        let (previous_timestamp, rest) = rest.split_first_chunk::<4>()?;
        let (length, rest) = rest.split_first_chunk::<2>()?;
        let (previous, opus) = rest.split_at_checked(usize::from(u16::from_be_bytes(*length)))?;
        let previous_sequence = sequence.checked_sub(1).filter(|&s| s > 0);
        let carried = previous_sequence.filter(|&s| fresh(&self.voice_seen, s)).map(|previous_sequence| VoiceFrame {
            sequence: previous_sequence,
            timestamp: u32::from_be_bytes(*previous_timestamp),
            opus: previous.to_vec(),
        });
        let own = fresh(&self.voice_seen, sequence)
            .then(|| VoiceFrame { sequence, timestamp: u32::from_be_bytes(*timestamp), opus: opus.to_vec() });
        (carried.is_some() || own.is_some()).then_some(Datagram::Voice { carried, own })
    }
}

/// Wake the thread blocked receiving on `socket`, so it sees the room left.
/// Linux wakes a receiver on a shutdown even of an unconnected socket (and
/// reports `ENOTCONN`); no datagram is needed, so an address already gone
/// does not leave the thread behind.
pub fn wake(socket: &UdpSocket) {
    let _ = socket2::SockRef::from(socket).shutdown(std::net::Shutdown::Read);
}

/// The next datagram on `socket`, and where it came from; an error once
/// [`wake`] was called. `UdpSocket::recv_from` panics there: the woken call
/// succeeds without an address, which it reads all the same.
pub fn receive(socket: &UdpSocket, buf: &mut [u8]) -> std::io::Result<(usize, SocketAddr)> {
    // SAFETY: a `[u8]` is a valid `[MaybeUninit<u8>]` of the same length, and
    // `recv_from` only writes received bytes to it, so `buf` stays initialized.
    let unfilled = unsafe { &mut *(std::ptr::from_mut(buf) as *mut [std::mem::MaybeUninit<u8>]) };
    let (n, from) = socket2::SockRef::from(socket).recv_from(unfilled)?;
    let from = from.as_socket().ok_or(std::io::ErrorKind::NotConnected)?;
    Ok((n, from))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `a` is our view of peer B, `b` B's view of us; the second socket is
    /// B's, to read what `a` sends.
    fn pair() -> (PeerLink, PeerLink, Arc<UdpSocket>) {
        let (a_sock, b_sock) = (Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap()), Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap()));
        let localhost = IpAddr::from([127, 0, 0, 1]);
        let (a, b) = (PeerLink::new(localhost, Some(a_sock)), PeerLink::new(localhost, Some(b_sock.clone())));
        assert!(a.learn(&b.advert()));
        assert!(b.learn(&a.advert()));
        (a, b, b_sock)
    }

    fn frame(sequence: u32, opus: &[u8]) -> VoiceFrame {
        VoiceFrame { sequence, timestamp: 960 * sequence, opus: opus.to_vec() }
    }

    fn recv(sock: &UdpSocket) -> (SocketAddr, Vec<u8>) {
        let mut buf = [0u8; MAX_DATAGRAM + 1];
        let (n, from) = sock.recv_from(&mut buf).unwrap();
        (from, buf[..n].to_vec())
    }

    /// Every kind arrives as it was sent.
    #[test]
    fn datagrams_round_trip() {
        let (a, b, b_sock) = pair();
        let rtp = [0x80u8, 97, 0, 7, 0, 0, 0, 9, 1, 2, 3, 4, 0xaa];
        a.send_voice(&frame(7, b"opus frame"), None);
        a.send_sound(&frame(3, b"music"));
        a.send_video(1, &rtp);
        a.send_resend(&[5, 6, 65535]);
        a.send_keyframe_request();
        a.send_keepalive();
        let got: Vec<Datagram> = (0..6).map(|_| recv(&b_sock)).map(|(from, d)| b.receive(from, &d).unwrap()).collect();
        assert_eq!(
            got,
            [
                Datagram::Voice { carried: None, own: Some(frame(7, b"opus frame")) },
                Datagram::Sound(frame(3, b"music")),
                Datagram::Video(rtp.to_vec()),
                Datagram::Resend(vec![5, 6, 65535]),
                Datagram::Keyframe,
                Datagram::Keepalive,
            ]
        );
        assert!(a.takes_video() && b.takes_video());
    }

    /// Guards: security refusal: a datagram opens only for its peer, from its
    /// address and port, under its key, unaltered, and not as a replay.
    #[test]
    fn foreign_and_altered_datagrams_are_refused() {
        let (a, b, b_sock) = pair();
        a.send_voice(&frame(100, b"x"), None);
        let (from, d) = recv(&b_sock);
        let mut flipped = d.clone();
        flipped[HEADER] ^= 1;
        let mut renumbered = d.clone();
        renumbered[4] ^= 1;
        let other = SocketAddr::new(from.ip(), from.port().wrapping_add(1));
        assert_eq!(b.receive(other, &d), None, "another port");
        assert_eq!(b.receive(from, &flipped), None, "altered body");
        assert_eq!(b.receive(from, &renumbered), None, "altered sequence");
        assert_eq!(b.receive(from, &d[..HEADER + TAG - 1]), None, "truncated");
        assert_eq!(b.receive(from, &vec![0u8; MAX_DATAGRAM + 1]), None, "oversized");
        // B sealing under its own key is not A.
        let impostor = seal(&b.seal_key, VOICE, 101, &[0u8; 5]);
        assert_eq!(b.receive(from, &impostor), None, "wrong key");
        assert!(b.receive(from, &d).is_some());
        assert_eq!(b.receive(from, &d), None, "the same datagram again");
        let voice = |sequence| {
            a.send_voice(&frame(sequence, b"x"), None);
            recv(&b_sock).1
        };
        let (late, behind, newest) = (voice(99), voice(36), voice(99 + 63));
        assert!(b.receive(from, &newest).is_some());
        assert!(b.receive(from, &late).is_some(), "reordered within the window");
        assert_eq!(b.receive(from, &behind), None, "behind the window");
        a.send_keyframe_request();
        let (_, request) = recv(&b_sock);
        assert_eq!(b.receive(from, &request), Some(Datagram::Keyframe));
        assert_eq!(b.receive(from, &request), None, "a request again");
        let oversized_request = seal(&a.seal_key, RESEND, 9, &[0u8; 2 * MAX_RESEND + 2]);
        assert_eq!(b.receive(from, &oversized_request), None, "a resend request past its cap");
    }

    /// A packet lost on the way is played from the next one, which carries
    /// it; its own datagram arriving late is then a replay. A packet before
    /// a pause, or to a peer that did not ask, is not carried again.
    #[test]
    fn redundant_voice_replaces_a_lost_packet() {
        let (a, b, b_sock) = pair();
        let (one, two, three) = (frame(1, b"one"), frame(2, b"two"), frame(3, b"three"));
        a.send_voice(&one, None);
        a.send_voice(&two, Some(&one));
        a.send_voice(&three, Some(&two));
        let (from, d1) = recv(&b_sock);
        let (_, lost) = recv(&b_sock);
        let (_, d3) = recv(&b_sock);
        assert_eq!(b.receive(from, &d1), Some(Datagram::Voice { carried: None, own: Some(one.clone()) }));
        assert_eq!(b.receive(from, &d3), Some(Datagram::Voice { carried: Some(two.clone()), own: Some(three.clone()) }));
        assert_eq!(b.receive(from, &lost), None, "the lost packet's own datagram, late");
        assert_eq!(b.receive(from, &d3), None, "the same datagram again");

        let after_pause = VoiceFrame { sequence: 4, timestamp: three.timestamp + REDUNDANT_SPAN + 960, opus: b"four".to_vec() };
        a.send_voice(&after_pause, Some(&three));
        let (_, d4) = recv(&b_sock);
        assert_eq!(d4[0], VOICE, "a packet from before the pause went along");

        // Reordered: the later datagram already gave this one's own packet,
        // so it holds only the one it carries again.
        let five = VoiceFrame { sequence: 5, timestamp: after_pause.timestamp + 960, opus: b"five".to_vec() };
        let six = VoiceFrame { sequence: 6, timestamp: five.timestamp + 960, opus: b"six".to_vec() };
        a.send_voice(&five, Some(&after_pause));
        a.send_voice(&six, Some(&five));
        let (_, d5) = recv(&b_sock);
        let (_, d6) = recv(&b_sock);
        assert_eq!(b.receive(from, &d6), Some(Datagram::Voice { carried: Some(five), own: Some(six) }));
        assert_eq!(b.receive(from, &d5), Some(Datagram::Voice { carried: Some(after_pause), own: None }));

        let older = PeerLink::new(from.ip(), Some(Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap())));
        let mut advert = b.advert();
        advert.as_object_mut().unwrap().remove("redundant_voice");
        assert!(older.learn(&advert));
        older.send_voice(&two, Some(&one));
        assert_eq!(recv(&b_sock).1[0], VOICE, "a peer that did not ask got redundant voice");
    }

    /// The computer's sound goes only to a peer that advertised it plays it,
    /// and each packet is taken once.
    #[test]
    fn sound_goes_only_to_peers_that_play_it() {
        let (a, b, b_sock) = pair();
        a.send_sound(&frame(1, b"music"));
        let (from, d) = recv(&b_sock);
        assert!(b.receive(from, &d).is_some());
        assert_eq!(b.receive(from, &d), None, "the same sound packet again");

        let older = PeerLink::new(from.ip(), Some(Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap())));
        let mut advert = b.advert();
        advert.as_object_mut().unwrap().remove("sound");
        assert!(older.learn(&advert));
        older.send_sound(&frame(2, b"music"));
        older.send_keepalive();
        assert_eq!(recv(&b_sock).1[0], KEEPALIVE, "a peer that did not ask got the sound");
    }

    /// Guards: persisted format: the redundant voice body the phone shares,
    /// written out by hand from the layout.
    #[test]
    fn redundant_voice_layout() {
        let (a, _, b_sock) = pair();
        let two = VoiceFrame { sequence: 2, timestamp: 1920, opus: b"two".to_vec() };
        a.send_voice(&two, Some(&VoiceFrame { sequence: 1, timestamp: 960, opus: b"one".to_vec() }));
        let (kind, sequence, body) = open(&a.seal_key, &recv(&b_sock).1).unwrap();
        assert_eq!((kind, sequence), (VOICE_REDUNDANT, 2));
        let expected = "00000780".to_owned() + "000003c0" + "0003" + "6f6e65" + "74776f";
        assert_eq!(body.iter().map(|b| format!("{b:02x}")).collect::<String>(), expected);
    }

    /// Guards: security refusal: a redundant voice body whose previous
    /// length runs past its end is refused whole.
    #[test]
    fn truncated_redundant_voice_is_refused() {
        let (a, b, b_sock) = pair();
        a.send_voice(&frame(1, b"x"), None);
        let (from, _) = recv(&b_sock);
        let mut body = 960u32.to_be_bytes().to_vec();
        body.extend_from_slice(&0u32.to_be_bytes());
        body.extend_from_slice(&10u16.to_be_bytes());
        body.extend_from_slice(b"short");
        assert_eq!(b.receive(from, &seal(&a.seal_key, VOICE_REDUNDANT, 2, &body)), None);
        assert_eq!(b.receive(from, &seal(&a.seal_key, VOICE_REDUNDANT, 2, &body[..9])), None);
    }

    /// Each sequence is taken once, in any order within the window, as
    /// the window slides across its words.
    #[test]
    fn each_sequence_is_taken_once() {
        let mut seen = Seen::<8>::new();
        // Sequences 1..=1000 arriving in pairs swapped, and each twice.
        for pair in (1..=1000u32).collect::<Vec<_>>().chunks(2) {
            for &s in pair.iter().rev() {
                assert!(seen.take(s), "{s} refused the first time");
                assert!(!seen.take(s), "{s} taken twice");
            }
        }
        assert!(!seen.take(1000 - 512), "one window behind");
        assert!(!seen.take(1000 - 511), "taken already, at the window's edge");
        assert!(seen.take(1000 + 700), "a jump past the window");
        assert!(seen.take(1000 + 700 - 511), "skipped by the jump, still in the window");
        assert!(!seen.take(1000), "from before the jump");
    }

    /// Guards: persisted format: the wire layout the phone shares. The vector
    /// comes from Python `cryptography`'s ChaCha20Poly1305 over the same
    /// header, nonce and body.
    #[test]
    fn seal_matches_known_answer() {
        let key: [u8; 32] = std::array::from_fn(|i| i as u8);
        let mut body = (960u32 * 7).to_be_bytes().to_vec();
        body.extend_from_slice(b"opus frame");
        let expected = "0100000007459728656d51f588175f984f72debe39298c804bea9fa76755dc32950dcf";
        let sealed = seal(&key, VOICE, 7, &body);
        assert_eq!(sealed.iter().map(|b| format!("{b:02x}")).collect::<String>(), expected);
        assert_eq!(open(&key, &sealed), Some((VOICE, 7, body)));
    }

    /// A peer without a socket advertises no port and gets nothing; one that
    /// did not say it takes the camera in datagrams gets it over the
    /// connection, as does every peer when we have no socket.
    #[test]
    fn adverts_decide_what_goes_in_datagrams() {
        let here = IpAddr::from([127, 0, 0, 1]);
        let socket = || Some(Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap()));
        let v = PeerLink::new(here, socket());
        assert!(!v.learn(&PeerLink::new(here, None).advert()));
        assert_eq!(v.destination(), None);
        let mut older = PeerLink::new(here, socket()).advert();
        older.as_object_mut().unwrap().remove("video");
        assert!(v.learn(&older));
        assert!(v.destination().is_some() && !v.takes_video());
        let unbound = PeerLink::new(here, None);
        assert!(unbound.learn(&PeerLink::new(here, socket()).advert()));
        assert!(!unbound.takes_video());
    }

    /// Leaving wakes the datagram thread without sending it anything, also
    /// after a datagram left its sender's address behind.
    #[test]
    fn wake_unblocks_the_receiver() {
        let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
        let receiver = socket.try_clone().unwrap();
        let (got, received) = std::sync::mpsc::channel();
        let thread = std::thread::spawn(move || {
            let mut buf = [0u8; 16];
            loop {
                let result = receive(&receiver, &mut buf).map(|(n, _)| n);
                let over = result.is_err();
                let _ = got.send(result);
                if over {
                    break;
                }
            }
        });
        let wait = std::time::Duration::from_secs(2);
        socket.send_to(b"voice", socket.local_addr().unwrap()).unwrap();
        assert_eq!(received.recv_timeout(wait).expect("no datagram").unwrap(), 5);
        std::thread::sleep(std::time::Duration::from_millis(50));
        wake(&socket);
        assert!(received.recv_timeout(wait).expect("the receiver is still blocked, or panicked").is_err());
        thread.join().unwrap();
    }
}
