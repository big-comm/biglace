//! A room's voices, played through a jitter buffer: each microphone packet
//! travels in a datagram (see `datagram`) with a sequence number and an RTP
//! timestamp from the encoder's clock; the receiver rebuilds RTP from them,
//! so `rtpjitterbuffer` reorders packets and drops duplicates, and a lost
//! one costs a 20 ms frame that Opus concealment fills.

/// A peer's voice → the speakers, as RTP rebuilt from the sequence and
/// timestamp each packet carries. The jitter buffer passes packets in order
/// at once and waits up to 60 ms for a missing one, which the decoder conceals.
pub const PLAYBACK_DESC: &str = "appsrc name=asrc is-live=true format=time do-timestamp=true \
       caps=application/x-rtp,media=audio,clock-rate=48000,encoding-name=OPUS,payload=96 \
     ! rtpjitterbuffer latency=60 do-lost=true drop-on-latency=true \
     ! rtpopusdepay ! opusdec plc=true \
     ! level name=level interval=50000000 post-messages=true \
     ! audioconvert ! audioresample ! autoaudiosink sync=false";

use std::time::{Duration, Instant};

/// Voice this far behind its own timeline (a burst the network held back) is
/// dropped before the jitter buffer, which would otherwise chop the speech
/// after it for seconds while it catches up.
const MAX_LAG: Duration = Duration::from_millis(120);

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

/// A peer's voice on its way into the jitter buffer of `PLAYBACK_DESC`.
pub struct Ingress {
    src: gstreamer_app::AppSrc,
    /// When the last packet passed on arrived, and its RTP timestamp.
    last: Option<(Instant, u32)>,
}

impl Ingress {
    pub fn new(src: gstreamer_app::AppSrc) -> Self {
        Self { src, last: None }
    }

    /// Pass one packet, arrived `now`, on as RTP, unless it is stale.
    pub fn push(&mut self, sequence: u32, timestamp: u32, opus: &[u8], now: Instant) {
        if on_time(&mut self.last, timestamp, now) {
            let _ = self.src.push_buffer(gstreamer::Buffer::from_slice(rtp(sequence, timestamp, opus)));
        }
    }
}

/// Whether a packet stamped `timestamp` that arrived `now` is within
/// [`MAX_LAG`] of the sender's timeline, measured from the last one passed.
fn on_time(last: &mut Option<(Instant, u32)>, timestamp: u32, now: Instant) -> bool {
    if let Some((arrived, previous)) = *last {
        let advance = timestamp.wrapping_sub(previous);
        // Behind the last one passed: reordered, the jitter buffer places it.
        if advance > u32::MAX / 2 {
            return true;
        }
        let sent_later = Duration::from_micros(u64::from(advance) * 1_000 / 48);
        if now.saturating_duration_since(arrived).saturating_sub(sent_later) > MAX_LAG {
            return false;
        }
    }
    *last = Some((now, timestamp));
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 20 ms packets in real time pass; a 3 s hold delivered at once is
    /// dropped until packets sent after the hold arrive; a late reordered
    /// packet and a mute gap (timestamp jump with the time) pass.
    #[test]
    fn stale_bursts_are_dropped() {
        const FRAME: u32 = 960;
        let start = Instant::now();
        let at = |ms: u64| start + Duration::from_millis(ms);
        let mut last = None;
        for i in 0..50 {
            assert!(on_time(&mut last, i * FRAME, at(u64::from(i) * 20)), "steady packet {i}");
        }
        // Packets 50..200 (3 s) held, then all delivered at 4000 ms.
        let burst: Vec<bool> = (50..200).map(|i| on_time(&mut last, i * FRAME, at(4_000))).collect();
        assert!(burst[..100].iter().all(|passed| !passed), "the stale part of the burst played");
        assert!(burst[145..].iter().all(|passed| *passed), "the burst's recent end was dropped");
        assert!(on_time(&mut last, 200 * FRAME, at(4_010)), "fresh voice after the burst");
        assert!(on_time(&mut last, 199 * FRAME, at(4_015)), "a reordered packet");
        assert!(on_time(&mut last, 400 * FRAME, at(8_010)), "voice after a 4 s mute");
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
