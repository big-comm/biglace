//! A room's datagrams to and from each peer: its voice (see `voice`) and its
//! camera (see `camera` and `resend`). Over the room's TCP connection a lost packet held
//! every packet behind it until it was sent again; a datagram lost costs
//! only itself, which Opus fills for the voice and a resend or a keyframe
//! repairs for the camera.
//!
//! - Each side tells each peer, in its room state over their authenticated
//!   connection (WireGuard on the tailnet, TLS on the local network), the
//!   port it receives on and a key it seals with, fresh for that connection,
//!   and whether it takes the camera in datagrams.
//! - A datagram is `[kind][sequence]` in the clear and its body sealed with
//!   ChaCha20-Poly1305 under the sender's key; the kind and sequence are the
//!   associated data and, together, the nonce, so each kind counts its own
//!   sequences. Only the peer's address, as its connection gives it, and its
//!   advertised port are listened to, and nothing is ever sent in answer to
//!   a datagram that did not open.
//! - A keepalive every heartbeat keeps a firewall's way in open while a side
//!   sends nothing (muted, no microphone, no camera).

use std::net::{IpAddr, SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU32, Ordering};
use std::sync::Mutex;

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
/// Kind and sequence, in the clear.
const HEADER: usize = 5;
const TAG: usize = 16;
/// Larger datagrams are refused unopened: a voice packet is under 200
/// bytes, a camera packet under `camera::RTP_MTU`.
pub const MAX_DATAGRAM: usize = 1400;
/// A voice or camera datagram this many or more behind the newest of its
/// kind is refused as a replay.
const VOICE_WINDOW: u32 = 64;
const VIDEO_WINDOW: u32 = 512;
/// The most camera packets one resend request names.
pub const MAX_RESEND: usize = 64;

/// A fresh random key, for one direction of one connection.
pub fn new_key() -> [u8; 32] {
    let mut key = [0u8; 32];
    getrandom::getrandom(&mut key).expect("the OS random source failed");
    key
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

/// What a peer's datagram held.
#[derive(Debug, PartialEq, Eq)]
pub enum Datagram {
    Voice { sequence: u32, timestamp: u32, opus: Vec<u8> },
    /// One RTP packet of its camera.
    Video(Vec<u8>),
    /// It asks for these RTP sequences of our camera again.
    Resend(Vec<u16>),
    /// It asks our camera for a keyframe.
    Keyframe,
    Keepalive,
}

/// One peer's datagrams: its address, the key we seal with, what it
/// advertised, and the newest sequence of each kind received from it.
pub struct PeerLink {
    address: IpAddr,
    seal_key: [u8; 32],
    /// The peer's datagram port (0 until it advertised one) and key.
    port: AtomicU16,
    open_key: Mutex<Option<[u8; 32]>>,
    takes_video: AtomicBool,
    newest_voice: AtomicU32,
    newest_video: AtomicU32,
    /// Our own sequences of the kinds counted per peer.
    keepalives: AtomicU32,
    requests: AtomicU32,
}

impl PeerLink {
    /// `address`: where the peer's connection comes from, so where its
    /// datagrams must come from too.
    pub fn new(address: IpAddr) -> Self {
        Self {
            address,
            seal_key: new_key(),
            port: AtomicU16::new(0),
            open_key: Mutex::new(None),
            takes_video: AtomicBool::new(false),
            newest_voice: AtomicU32::new(0),
            newest_video: AtomicU32::new(0),
            keepalives: AtomicU32::new(0),
            requests: AtomicU32::new(0),
        }
    }

    pub fn address(&self) -> IpAddr {
        self.address
    }

    /// What goes in our room state to this peer, as `voice`: our port, the
    /// key we seal with, and that we take the camera in datagrams.
    pub fn advert(&self, port: u16) -> serde_json::Value {
        serde_json::json!({
            "port": port,
            "key": base64::engine::general_purpose::STANDARD.encode(self.seal_key),
            "video": true,
        })
    }

    /// Take the peer's `voice` advert. Returns whether it was well formed.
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
        if let Ok(mut k) = self.open_key.lock() {
            *k = Some(key);
        }
        true
    }

    /// Whether our camera goes to this peer in datagrams.
    pub fn takes_video(&self) -> bool {
        self.takes_video.load(Ordering::Relaxed) && self.destination().is_some()
    }

    /// Where its datagrams go, once it advertised a port.
    fn destination(&self) -> Option<SocketAddr> {
        let port = self.port.load(Ordering::Relaxed);
        (port != 0).then_some(SocketAddr::new(self.address, port))
    }

    fn send(&self, socket: &UdpSocket, kind: u8, sequence: u32, body: &[u8]) {
        if let Some(to) = self.destination() {
            let _ = socket.send_to(&seal(&self.seal_key, kind, sequence, body), to);
        }
    }

    /// Send voice packet `sequence` (the room's count).
    pub fn send_voice(&self, socket: &UdpSocket, sequence: u32, timestamp: u32, opus: &[u8]) {
        let mut body = Vec::with_capacity(4 + opus.len());
        body.extend_from_slice(&timestamp.to_be_bytes());
        body.extend_from_slice(opus);
        self.send(socket, VOICE, sequence, &body);
    }

    /// Send camera RTP packet `rtp` as datagram `sequence` (the room's count;
    /// a packet sent again takes a new one).
    pub fn send_video(&self, socket: &UdpSocket, sequence: u32, rtp: &[u8]) {
        self.send(socket, VIDEO, sequence, rtp);
    }

    /// Ask for these RTP sequences of its camera again, at most `MAX_RESEND`.
    pub fn send_resend(&self, socket: &UdpSocket, sequences: &[u16]) {
        let body: Vec<u8> = sequences.iter().take(MAX_RESEND).flat_map(|s| s.to_be_bytes()).collect();
        let sequence = self.requests.fetch_add(1, Ordering::Relaxed).wrapping_add(1);
        self.send(socket, RESEND, sequence, &body);
    }

    /// Ask its camera for a keyframe.
    pub fn send_keyframe_request(&self, socket: &UdpSocket) {
        let sequence = self.requests.fetch_add(1, Ordering::Relaxed).wrapping_add(1);
        self.send(socket, KEYFRAME, sequence, &[]);
    }

    pub fn send_keepalive(&self, socket: &UdpSocket) {
        let sequence = self.keepalives.fetch_add(1, Ordering::Relaxed).wrapping_add(1);
        self.send(socket, KEEPALIVE, sequence, &[]);
    }

    /// A datagram that came from `from`: what it held, if it is this peer's,
    /// opens under its key and is not a replay.
    pub fn receive(&self, from: SocketAddr, datagram: &[u8]) -> Option<Datagram> {
        if self.destination() != Some(from) {
            return None;
        }
        let key = (*self.open_key.lock().ok()?)?;
        let (kind, sequence, body) = open(&key, datagram)?;
        let fresh = |newest: &AtomicU32, window: u32| {
            if u64::from(sequence) + u64::from(window) <= u64::from(newest.load(Ordering::Relaxed)) {
                return false;
            }
            newest.fetch_max(sequence, Ordering::Relaxed);
            true
        };
        match kind {
            VOICE if body.len() >= 4 && fresh(&self.newest_voice, VOICE_WINDOW) => {
                let timestamp = u32::from_be_bytes(body[..4].try_into().ok()?);
                Some(Datagram::Voice { sequence, timestamp, opus: body[4..].to_vec() })
            }
            VIDEO if body.len() >= 12 && fresh(&self.newest_video, VIDEO_WINDOW) => Some(Datagram::Video(body)),
            RESEND if body.len() % 2 == 0 && body.len() <= 2 * MAX_RESEND => {
                Some(Datagram::Resend(body.as_chunks::<2>().0.iter().map(|s| u16::from_be_bytes(*s)).collect()))
            }
            KEYFRAME => Some(Datagram::Keyframe),
            KEEPALIVE => Some(Datagram::Keepalive),
            _ => None,
        }
    }
}

/// Wake the thread blocked receiving on `socket`, so it sees the room left.
/// Linux wakes a receiver on a shutdown even of an unconnected socket (and
/// reports `ENOTCONN`); no datagram is needed, so an address already gone
/// does not leave the thread behind.
pub fn wake(socket: &UdpSocket) {
    let _ = socket2::SockRef::from(socket).shutdown(std::net::Shutdown::Read);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pair() -> (PeerLink, PeerLink, UdpSocket, UdpSocket) {
        let (a_sock, b_sock) = (UdpSocket::bind("127.0.0.1:0").unwrap(), UdpSocket::bind("127.0.0.1:0").unwrap());
        let localhost = IpAddr::from([127, 0, 0, 1]);
        // `a` is our view of peer B; `b` is B's view of us.
        let (a, b) = (PeerLink::new(localhost), PeerLink::new(localhost));
        assert!(a.learn(&b.advert(b_sock.local_addr().unwrap().port())));
        assert!(b.learn(&a.advert(a_sock.local_addr().unwrap().port())));
        (a, b, a_sock, b_sock)
    }

    fn recv(sock: &UdpSocket) -> (SocketAddr, Vec<u8>) {
        let mut buf = [0u8; MAX_DATAGRAM + 1];
        let (n, from) = sock.recv_from(&mut buf).unwrap();
        (from, buf[..n].to_vec())
    }

    /// Every kind arrives as it was sent.
    #[test]
    fn datagrams_round_trip() {
        let (a, b, a_sock, b_sock) = pair();
        let rtp = [0x80u8, 97, 0, 7, 0, 0, 0, 9, 1, 2, 3, 4, 0xaa];
        a.send_voice(&a_sock, 7, 960 * 7, b"opus frame");
        a.send_video(&a_sock, 1, &rtp);
        a.send_resend(&a_sock, &[5, 6, 65535]);
        a.send_keyframe_request(&a_sock);
        a.send_keepalive(&a_sock);
        let got: Vec<Datagram> = (0..5).map(|_| recv(&b_sock)).map(|(from, d)| b.receive(from, &d).unwrap()).collect();
        assert_eq!(
            got,
            [
                Datagram::Voice { sequence: 7, timestamp: 960 * 7, opus: b"opus frame".to_vec() },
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
        let (a, b, a_sock, b_sock) = pair();
        a.send_voice(&a_sock, 100, 0, b"x");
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
        a.send_voice(&a_sock, 100 + VOICE_WINDOW - 1, 0, b"x");
        let (_, newer) = recv(&b_sock);
        assert!(b.receive(from, &newer).is_some());
        assert!(b.receive(from, &d).is_some(), "reordered within the window");
        a.send_voice(&a_sock, 100 + VOICE_WINDOW, 0, b"x");
        let (_, newest) = recv(&b_sock);
        assert!(b.receive(from, &newest).is_some());
        assert_eq!(b.receive(from, &d), None, "a replay behind the window");
        let oversized_request = seal(&a.seal_key, RESEND, 9, &[0u8; 2 * MAX_RESEND + 2]);
        assert_eq!(b.receive(from, &oversized_request), None, "a resend request past its cap");
    }

    /// A peer that advertised no port gets nothing; one that did not say it
    /// takes the camera in datagrams gets it over the connection.
    #[test]
    fn adverts_decide_what_goes_in_datagrams() {
        let here = IpAddr::from([127, 0, 0, 1]);
        let v = PeerLink::new(here);
        assert!(!v.learn(&PeerLink::new(here).advert(0)));
        assert_eq!(v.destination(), None);
        let mut older = PeerLink::new(here).advert(5000);
        older.as_object_mut().unwrap().remove("video");
        assert!(v.learn(&older));
        assert!(!v.takes_video());
    }

    /// Leaving wakes the datagram thread without sending it anything.
    #[test]
    fn wake_unblocks_the_receiver() {
        let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
        let receiver = socket.try_clone().unwrap();
        let (done, finished) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut buf = [0u8; 16];
            let _ = receiver.recv_from(&mut buf);
            let _ = done.send(());
        });
        std::thread::sleep(std::time::Duration::from_millis(50));
        wake(&socket);
        assert!(finished.recv_timeout(std::time::Duration::from_secs(2)).is_ok(), "the receiver is still blocked");
    }
}
