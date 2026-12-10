//! A room's voices over the tailnet in datagrams, played through a jitter
//! buffer. Over the room's TCP connection a lost packet stalls every packet
//! behind it until it is sent again, and the speakers run dry meanwhile; a
//! datagram lost costs one 20 ms frame, which Opus's in-band FEC or its
//! concealment fills.
//!
//! - Every microphone packet gets a sequence number and an RTP timestamp from
//!   the encoder's clock. Peers that advertise `voice` in their room state
//!   get them in the 8-byte prefix of the TCP `Audio` frame (older peers skip
//!   that prefix) and, when the peer gave a port, in a datagram too. The
//!   receiver rebuilds RTP from either, so `rtpjitterbuffer` drops what both
//!   paths delivered and reorders the rest.
//! - A datagram is sealed with ChaCha20-Poly1305 under a key the sender gave
//!   only that peer, over the room's authenticated connection, fresh for each
//!   connection; its kind and sequence are the associated data and the nonce.
//! - Each datagram carries the highest voice sequence its sender received
//!   from the recipient by datagram. A side stops sending voice over TCP to a
//!   peer only while that number advances, so a path blocked one way keeps
//!   TCP in that direction.
//! - Only tailnet peers use datagrams: a paired device on the local network
//!   reaches the room through a loopback bridge, so its address can't be
//!   checked; its voice goes over TCP, through the same jitter buffer.

use std::net::{IpAddr, SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicU16, AtomicU32, AtomicU64, Ordering};
use std::sync::Mutex;

use base64::Engine as _;

use crate::remote::now_us;
use openssl::symm::{decrypt_aead, encrypt_aead, Cipher};

/// A peer's voice → the speakers, as RTP rebuilt from the sequence and
/// timestamp each packet carries. The jitter buffer passes packets in order
/// at once and waits up to 60 ms for a missing one; the decoder recovers it
/// from the next packet's FEC, or conceals it.
pub const PLAYBACK_DESC: &str = "appsrc name=asrc is-live=true format=time do-timestamp=true \
       caps=application/x-rtp,media=audio,clock-rate=48000,encoding-name=OPUS,payload=96 \
     ! rtpjitterbuffer latency=60 do-lost=true drop-on-latency=true \
     ! rtpopusdepay ! opusdec plc=true use-inband-fec=true \
     ! level name=level interval=50000000 post-messages=true \
     ! audioconvert ! audioresample ! autoaudiosink sync=false";

/// Datagram kinds. A keepalive answers a peer's datagram when ours have
/// stopped (muted, or no microphone), so it still learns its datagrams arrive.
const VOICE: u8 = 1;
const KEEPALIVE: u8 = 2;
/// Kind and sequence, in the clear.
const HEADER: usize = 5;
const TAG: usize = 16;
/// Larger datagrams are refused unopened (a 20 ms voice packet is under 200 bytes).
pub const MAX_DATAGRAM: usize = 1400;
/// A voice packet this many or more behind the newest, by either path, is
/// refused: a replay, or a connection's backlog delivered after an outage.
const REPLAY_WINDOW: u32 = 64;
/// A peer's datagram is answered with a keepalive when ours to it are this old.
const KEEPALIVE_AFTER_US: u64 = 200_000;
/// Datagrams to a peer carry the voice while its reports of what it received
/// are this recent; past it, TCP carries the voice again.
const DATAGRAMS_FRESH_US: u64 = 600_000;
/// RTP payload type of the rebuilt packets, as `PLAYBACK_DESC` expects.
const PAYLOAD_TYPE: u8 = 96;
const SSRC: u32 = 0x6269_6c63;

/// The 8-byte prefix of a TCP `Audio` frame: sequence, then RTP timestamp.
pub fn prefix(sequence: u32, timestamp: u32) -> [u8; 8] {
    let mut p = [0u8; 8];
    p[..4].copy_from_slice(&sequence.to_be_bytes());
    p[4..].copy_from_slice(&timestamp.to_be_bytes());
    p
}

/// Sequence and timestamp from a TCP `Audio` frame's prefix.
pub fn parse_prefix(prefix: &[u8; 8]) -> (u32, u32) {
    let sequence = u32::from_be_bytes([prefix[0], prefix[1], prefix[2], prefix[3]]);
    let timestamp = u32::from_be_bytes([prefix[4], prefix[5], prefix[6], prefix[7]]);
    (sequence, timestamp)
}

/// The RTP timestamp (48 kHz) of an encoder buffer that starts at `pts_ns`.
pub fn rtp_timestamp(pts_ns: u64) -> u32 {
    (u128::from(pts_ns) * 48_000 / 1_000_000_000) as u32
}

/// An RTP packet holding one Opus packet.
pub fn rtp(sequence: u32, timestamp: u32, opus: &[u8]) -> Vec<u8> {
    let mut p = Vec::with_capacity(12 + opus.len());
    p.extend_from_slice(&[0x80, PAYLOAD_TYPE]);
    p.extend_from_slice(&(sequence as u16).to_be_bytes());
    p.extend_from_slice(&timestamp.to_be_bytes());
    p.extend_from_slice(&SSRC.to_be_bytes());
    p.extend_from_slice(opus);
    p
}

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

/// `body` sealed as datagram `kind` number `sequence`. Kinds count their own
/// sequences, so the nonce, which holds both, never repeats under a key.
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

/// One peer's side of the voice: the key we seal with, what it told us, and
/// what its datagrams report.
pub struct PeerVoice {
    /// The peer's tailnet address; `None` for a paired device on the LAN.
    address: Option<IpAddr>,
    seal_key: [u8; 32],
    /// What the peer advertised: its datagram port (0: none) and key.
    port: AtomicU16,
    open_key: Mutex<Option<[u8; 32]>>,
    /// The newest voice sequence received from the peer by datagram, 0 before
    /// any, and by either path.
    received: AtomicU32,
    newest: AtomicU32,
    /// When we last sent the peer a datagram (µs).
    sent_at_us: AtomicU64,
    /// The newest of our sequences the peer reports, and when it last grew (µs).
    reported: AtomicU32,
    reported_at_us: AtomicU64,
    keepalives: AtomicU32,
}

/// What a datagram from a peer held.
#[derive(Debug, PartialEq, Eq)]
pub enum Received {
    Voice { sequence: u32, timestamp: u32, opus: Vec<u8> },
    Keepalive,
}

impl PeerVoice {
    pub fn new(address: Option<IpAddr>) -> Self {
        Self {
            address,
            seal_key: new_key(),
            port: AtomicU16::new(0),
            open_key: Mutex::new(None),
            received: AtomicU32::new(0),
            newest: AtomicU32::new(0),
            sent_at_us: AtomicU64::new(0),
            reported: AtomicU32::new(0),
            reported_at_us: AtomicU64::new(0),
            keepalives: AtomicU32::new(0),
        }
    }

    /// What goes in our room state to this peer: our port (0 when this peer
    /// gets no datagrams) and the key we seal with.
    pub fn advert(&self, port: u16) -> serde_json::Value {
        let port = if self.address.is_some() { port } else { 0 };
        serde_json::json!({
            "port": port,
            "key": base64::engine::general_purpose::STANDARD.encode(self.seal_key),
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
        let (Some(port), Some(key)) = (port, key) else { return false };
        self.port.store(port, Ordering::Relaxed);
        if let Ok(mut k) = self.open_key.lock() {
            *k = Some(key);
        }
        true
    }

    /// Where its datagrams go, once it advertised a port.
    fn destination(&self) -> Option<SocketAddr> {
        let port = self.port.load(Ordering::Relaxed);
        let address = self.address?;
        (port != 0).then_some(SocketAddr::new(address, port))
    }

    /// Whether the voice to this peer can leave TCP at `now_us`: its reports
    /// of our datagrams are fresh.
    pub fn datagrams_arrive(&self, now_us: u64) -> bool {
        let at = self.reported_at_us.load(Ordering::Relaxed);
        at != 0 && now_us.saturating_sub(at) < DATAGRAMS_FRESH_US
    }

    /// Whether voice packet `sequence` is still worth playing, whichever path
    /// brought it; records it as the newest.
    pub fn fresh(&self, sequence: u32) -> bool {
        if u64::from(sequence) + u64::from(REPLAY_WINDOW) <= u64::from(self.newest.load(Ordering::Relaxed)) {
            return false;
        }
        self.newest.fetch_max(sequence, Ordering::Relaxed);
        true
    }

    /// Whether a datagram from the peer at `now_us` should be answered with a
    /// keepalive: ours to it have stopped.
    pub fn owes_keepalive(&self, now_us: u64) -> bool {
        now_us.saturating_sub(self.sent_at_us.load(Ordering::Relaxed)) >= KEEPALIVE_AFTER_US
    }

    fn report(&self, ours: u32, now_us: u64) {
        if self.reported.fetch_max(ours, Ordering::Relaxed) < ours {
            self.reported_at_us.store(now_us, Ordering::Relaxed);
        }
    }

    /// Send voice packet `sequence` to this peer by datagram, if it takes them.
    pub fn send_voice(&self, socket: &UdpSocket, sequence: u32, timestamp: u32, opus: &[u8]) {
        let Some(to) = self.destination() else { return };
        let mut body = Vec::with_capacity(8 + opus.len());
        body.extend_from_slice(&self.received.load(Ordering::Relaxed).to_be_bytes());
        body.extend_from_slice(&timestamp.to_be_bytes());
        body.extend_from_slice(opus);
        let _ = socket.send_to(&seal(&self.seal_key, VOICE, sequence, &body), to);
        self.sent_at_us.store(now_us(), Ordering::Relaxed);
    }

    /// Send a keepalive: it carries our report to the peer.
    pub fn send_keepalive(&self, socket: &UdpSocket) {
        let Some(to) = self.destination() else { return };
        let sequence = self.keepalives.fetch_add(1, Ordering::Relaxed).wrapping_add(1);
        let report = self.received.load(Ordering::Relaxed).to_be_bytes();
        let _ = socket.send_to(&seal(&self.seal_key, KEEPALIVE, sequence, &report), to);
        self.sent_at_us.store(now_us(), Ordering::Relaxed);
    }

    /// A datagram that came from `from` at `now_us`: what it held, if it is
    /// this peer's, opens under its key and is not a replay.
    pub fn receive(&self, from: SocketAddr, datagram: &[u8], now_us: u64) -> Option<Received> {
        if self.destination() != Some(from) {
            return None;
        }
        let key = (*self.open_key.lock().ok()?)?;
        let (kind, sequence, body) = open(&key, datagram)?;
        let report = u32::from_be_bytes(body.get(..4)?.try_into().ok()?);
        match kind {
            VOICE if body.len() >= 8 => {
                if !self.fresh(sequence) {
                    return None;
                }
                self.received.fetch_max(sequence, Ordering::Relaxed);
                self.report(report, now_us);
                let timestamp = u32::from_be_bytes(body[4..8].try_into().ok()?);
                Some(Received::Voice { sequence, timestamp, opus: body[8..].to_vec() })
            }
            KEEPALIVE => {
                self.report(report, now_us);
                Some(Received::Keepalive)
            }
            _ => None,
        }
    }
}

/// Wake the thread blocked receiving on `socket`, so it sees the room left.
/// Linux wakes a receiver on a shutdown even of an unconnected socket (and
/// reports `ENOTCONN`); no datagram is needed, so a tailnet address already
/// gone does not leave the thread behind.
pub fn wake(socket: &UdpSocket) {
    let _ = socket2::SockRef::from(socket).shutdown(std::net::Shutdown::Read);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pair() -> (PeerVoice, PeerVoice, UdpSocket, UdpSocket) {
        let (a_sock, b_sock) = (UdpSocket::bind("127.0.0.1:0").unwrap(), UdpSocket::bind("127.0.0.1:0").unwrap());
        let localhost = Some(IpAddr::from([127, 0, 0, 1]));
        // `a` is our view of peer B; `b` is B's view of us.
        let (a, b) = (PeerVoice::new(localhost), PeerVoice::new(localhost));
        assert!(a.learn(&b.advert(b_sock.local_addr().unwrap().port())));
        assert!(b.learn(&a.advert(a_sock.local_addr().unwrap().port())));
        (a, b, a_sock, b_sock)
    }

    fn recv(sock: &UdpSocket) -> (SocketAddr, Vec<u8>) {
        let mut buf = [0u8; MAX_DATAGRAM + 1];
        let (n, from) = sock.recv_from(&mut buf).unwrap();
        (from, buf[..n].to_vec())
    }

    /// A voice datagram arrives as it was sent, and its report reaches the
    /// sender's view of the peer.
    #[test]
    fn voice_datagram_round_trip() {
        let (a, b, a_sock, b_sock) = pair();
        a.send_voice(&a_sock, 7, 960 * 7, b"opus frame");
        let (from, d) = recv(&b_sock);
        assert_eq!(
            b.receive(from, &d, 1_000),
            Some(Received::Voice { sequence: 7, timestamp: 960 * 7, opus: b"opus frame".to_vec() })
        );
        // B's next datagram reports 7 back to A.
        b.send_keepalive(&b_sock);
        let (from, d) = recv(&a_sock);
        assert_eq!(a.receive(from, &d, 2_000), Some(Received::Keepalive));
        assert!(a.datagrams_arrive(2_000 + DATAGRAMS_FRESH_US - 1));
        assert!(!a.datagrams_arrive(2_000 + DATAGRAMS_FRESH_US));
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
        assert_eq!(b.receive(other, &d, 0), None, "another port");
        assert_eq!(b.receive(from, &flipped, 0), None, "altered body");
        assert_eq!(b.receive(from, &renumbered, 0), None, "altered sequence");
        assert_eq!(b.receive(from, &d[..HEADER + TAG - 1], 0), None, "truncated");
        assert_eq!(b.receive(from, &vec![0u8; MAX_DATAGRAM + 1], 0), None, "oversized");
        // B sealing under its own key is not A.
        let impostor = seal(&b.seal_key, VOICE, 101, &[0u8; 9]);
        assert_eq!(b.receive(from, &impostor, 0), None, "wrong key");
        assert!(b.receive(from, &d, 0).is_some());
        a.send_voice(&a_sock, 100 + REPLAY_WINDOW, 0, b"x");
        let (_, newer) = recv(&b_sock);
        assert!(b.receive(from, &newer, 0).is_some());
        assert_eq!(b.receive(from, &d, 0), None, "a replay behind the window");
    }

    /// A peer that never reports our datagrams keeps the voice on TCP, and one
    /// whose reports stop sends it back there.
    #[test]
    fn voice_stays_on_tcp_until_datagrams_are_reported() {
        let (a, _b, _, _) = pair();
        assert!(!a.datagrams_arrive(5_000_000));
        a.report(3, 5_000_000);
        assert!(a.datagrams_arrive(5_100_000));
        a.report(3, 5_200_000);
        assert!(!a.datagrams_arrive(5_000_000 + DATAGRAMS_FRESH_US + 1), "a report that does not grow");
    }

    /// A LAN peer gets no port: its address can't be checked.
    #[test]
    fn lan_peer_gets_no_datagrams() {
        let lan = PeerVoice::new(None);
        assert_eq!(lan.advert(4242)["port"], 0);
        assert!(lan.learn(&PeerVoice::new(None).advert(5000)));
        assert_eq!(lan.destination(), None);
    }

    /// A backlog the connection delivers after the datagrams moved on is
    /// stale, and a replayed datagram too.
    #[test]
    fn packets_far_behind_are_stale() {
        let v = PeerVoice::new(None);
        assert!(v.fresh(500));
        assert!(v.fresh(500 - REPLAY_WINDOW + 1), "reordered within the window");
        assert!(!v.fresh(500 - REPLAY_WINDOW), "a backlog behind the window");
        assert!(v.fresh(501));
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

    /// The rebuilt RTP header is what `rtpopusdepay` expects (RFC 3550).
    #[test]
    fn rtp_header_layout() {
        let p = rtp(0x1_0002, 0xdead_beef, b"op");
        assert_eq!(&p[..12], &[0x80, 96, 0x00, 0x02, 0xde, 0xad, 0xbe, 0xef, 0x62, 0x69, 0x6c, 0x63]);
        assert_eq!(&p[12..], b"op");
        assert_eq!(parse_prefix(&prefix(9, 42)), (9, 42));
        assert_eq!(rtp_timestamp(20_000_000), 960);
    }
}
