//! A room's voices in datagrams, played through a jitter buffer. Over the
//! room's TCP connection a lost packet held every packet behind it until it
//! was sent again, and the speakers ran dry meanwhile; a datagram lost costs
//! one 20 ms frame, which Opus's in-band FEC or its concealment fills.
//!
//! - Every microphone packet gets a sequence number and an RTP timestamp from
//!   the encoder's clock; the receiver rebuilds RTP from them, so
//!   `rtpjitterbuffer` reorders packets and drops duplicates.
//! - Each side tells each peer, in its room state over their authenticated
//!   connection (WireGuard on the tailnet, TLS on the local network), the
//!   port it receives on and a key it seals with, fresh for that connection.
//!   A datagram is sealed with ChaCha20-Poly1305; its kind and sequence are
//!   the associated data and the nonce. Only the peer's address and port, as
//!   its connection and advert give them, are listened to.
//! - A keepalive every heartbeat keeps a firewall's way in open while a side
//!   sends no voice (muted, or no microphone).

use std::net::{IpAddr, SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicU16, AtomicU32, Ordering};
use std::sync::Mutex;

use base64::Engine as _;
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

/// Datagram kinds.
const VOICE: u8 = 1;
const KEEPALIVE: u8 = 2;
/// Kind and sequence, in the clear.
const HEADER: usize = 5;
const TAG: usize = 16;
/// Larger datagrams are refused unopened (a 20 ms voice packet is under 200 bytes).
pub const MAX_DATAGRAM: usize = 1400;
/// A voice packet this many or more behind the newest is refused as a replay.
const REPLAY_WINDOW: u32 = 64;
/// RTP payload type of the rebuilt packets, as `PLAYBACK_DESC` expects.
const PAYLOAD_TYPE: u8 = 96;
const SSRC: u32 = 0x6269_6c63;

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

/// One peer's side of the voice: its address, the key we seal with, and what
/// it advertised.
pub struct PeerVoice {
    address: IpAddr,
    seal_key: [u8; 32],
    /// The peer's datagram port (0 until it advertised one) and key.
    port: AtomicU16,
    open_key: Mutex<Option<[u8; 32]>>,
    /// The newest voice sequence received from the peer, 0 before any.
    newest: AtomicU32,
    keepalives: AtomicU32,
}

/// One voice packet from a peer.
#[derive(Debug, PartialEq, Eq)]
pub struct Voice {
    pub sequence: u32,
    pub timestamp: u32,
    pub opus: Vec<u8>,
}

impl PeerVoice {
    /// `address`: where the peer's connection comes from, so where its
    /// datagrams must come from too.
    pub fn new(address: IpAddr) -> Self {
        Self {
            address,
            seal_key: new_key(),
            port: AtomicU16::new(0),
            open_key: Mutex::new(None),
            newest: AtomicU32::new(0),
            keepalives: AtomicU32::new(0),
        }
    }

    pub fn address(&self) -> IpAddr {
        self.address
    }

    /// What goes in our room state to this peer: our port and the key we seal with.
    pub fn advert(&self, port: u16) -> serde_json::Value {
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
        let (Some(port), Some(key)) = (port.filter(|&p| p != 0), key) else { return false };
        self.port.store(port, Ordering::Relaxed);
        if let Ok(mut k) = self.open_key.lock() {
            *k = Some(key);
        }
        true
    }

    /// Where its datagrams go, once it advertised a port.
    fn destination(&self) -> Option<SocketAddr> {
        let port = self.port.load(Ordering::Relaxed);
        (port != 0).then_some(SocketAddr::new(self.address, port))
    }

    /// Send voice packet `sequence` to this peer, once it advertised its port.
    pub fn send_voice(&self, socket: &UdpSocket, sequence: u32, timestamp: u32, opus: &[u8]) {
        let Some(to) = self.destination() else { return };
        let mut body = Vec::with_capacity(4 + opus.len());
        body.extend_from_slice(&timestamp.to_be_bytes());
        body.extend_from_slice(opus);
        let _ = socket.send_to(&seal(&self.seal_key, VOICE, sequence, &body), to);
    }

    /// Send a keepalive, which holds nothing.
    pub fn send_keepalive(&self, socket: &UdpSocket) {
        let Some(to) = self.destination() else { return };
        let sequence = self.keepalives.fetch_add(1, Ordering::Relaxed).wrapping_add(1);
        let _ = socket.send_to(&seal(&self.seal_key, KEEPALIVE, sequence, &[]), to);
    }

    /// A datagram that came from `from`: the voice it held, if it is this
    /// peer's, opens under its key and is not a replay.
    pub fn receive(&self, from: SocketAddr, datagram: &[u8]) -> Option<Voice> {
        if self.destination() != Some(from) {
            return None;
        }
        let key = (*self.open_key.lock().ok()?)?;
        let (kind, sequence, body) = open(&key, datagram)?;
        if kind != VOICE || body.len() < 4 {
            return None;
        }
        if u64::from(sequence) + u64::from(REPLAY_WINDOW) <= u64::from(self.newest.load(Ordering::Relaxed)) {
            return None;
        }
        self.newest.fetch_max(sequence, Ordering::Relaxed);
        let timestamp = u32::from_be_bytes(body[..4].try_into().ok()?);
        Some(Voice { sequence, timestamp, opus: body[4..].to_vec() })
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

    fn pair() -> (PeerVoice, PeerVoice, UdpSocket, UdpSocket) {
        let (a_sock, b_sock) = (UdpSocket::bind("127.0.0.1:0").unwrap(), UdpSocket::bind("127.0.0.1:0").unwrap());
        let localhost = IpAddr::from([127, 0, 0, 1]);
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

    /// A voice datagram arrives as it was sent; a keepalive carries no voice.
    #[test]
    fn voice_datagram_round_trip() {
        let (a, b, a_sock, b_sock) = pair();
        a.send_voice(&a_sock, 7, 960 * 7, b"opus frame");
        let (from, d) = recv(&b_sock);
        assert_eq!(b.receive(from, &d), Some(Voice { sequence: 7, timestamp: 960 * 7, opus: b"opus frame".to_vec() }));
        a.send_keepalive(&a_sock);
        let (from, d) = recv(&b_sock);
        assert_eq!(b.receive(from, &d), None);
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
        a.send_voice(&a_sock, 100 + REPLAY_WINDOW - 1, 0, b"x");
        let (_, newer) = recv(&b_sock);
        assert!(b.receive(from, &newer).is_some());
        assert!(b.receive(from, &d).is_some(), "reordered within the window");
        a.send_voice(&a_sock, 100 + REPLAY_WINDOW, 0, b"x");
        let (_, newest) = recv(&b_sock);
        assert!(b.receive(from, &newest).is_some());
        assert_eq!(b.receive(from, &d), None, "a replay behind the window");
    }

    /// A peer that advertised no port gets nothing.
    #[test]
    fn port_zero_is_no_advert() {
        let v = PeerVoice::new(IpAddr::from([127, 0, 0, 1]));
        assert!(!v.learn(&PeerVoice::new(IpAddr::from([127, 0, 0, 1])).advert(0)));
        assert_eq!(v.destination(), None);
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
        assert_eq!(rtp_timestamp(20_000_000), 960);
    }
}
