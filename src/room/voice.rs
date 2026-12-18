//! A room's voices, played through a jitter buffer: each microphone packet
//! travels in a datagram (see `datagram`) with a sequence number and an RTP
//! timestamp from the encoder's clock; the receiver rebuilds RTP from them,
//! so `rtpjitterbuffer` reorders packets and drops duplicates. A lost one
//! usually comes again in the next datagram; otherwise it costs a 20 ms
//! frame that Opus concealment fills.

/// A peer's voice → the speakers, as RTP rebuilt from the sequence and
/// timestamp each packet carries. The jitter buffer waits up to 60 ms for a
/// missing packet, which the decoder conceals, and the speaker plays each
/// one that long after it arrived: speech after a pause starts with that
/// margin, where played on arrival every late packet was a gap. Packets wait
/// in the jitter buffer for the speaker, so it must not drop on latency.
pub const PLAYBACK_DESC: &str = "appsrc name=asrc is-live=true format=time do-timestamp=true max-buffers=25 leaky-type=downstream \
       caps=application/x-rtp,media=audio,clock-rate=48000,encoding-name=OPUS,payload=96 \
     ! rtpjitterbuffer latency=60 do-lost=true \
     ! rtpopusdepay ! opusdec plc=true \
     ! level name=level interval=50000000 post-messages=true \
     ! audioconvert ! audioresample ! autoaudiosink sync=true";

/// The computer's sound someone shares, like [`PLAYBACK_DESC`] without the
/// meter: music tolerates more delay than speech, so it waits longer for a
/// late packet.
pub const SOUND_PLAYBACK_DESC: &str = "appsrc name=asrc is-live=true format=time do-timestamp=true max-buffers=25 leaky-type=downstream \
       caps=application/x-rtp,media=audio,clock-rate=48000,encoding-name=OPUS,payload=96 \
     ! rtpjitterbuffer latency=100 do-lost=true \
     ! rtpopusdepay ! opusdec plc=true \
     ! audioconvert ! audioresample ! autoaudiosink sync=true";

/// Sound a speaker holds ahead (µs): the audio sinks' 200 ms default would
/// add as much to every voice.
const SPEAKER_BUFFER_US: i64 = 60_000;
const SPEAKER_PERIOD_US: i64 = 10_000;

/// Gives `element`, when it is an audio sink, [`SPEAKER_BUFFER_US`].
pub fn shrink_speaker_buffer(element: &gstreamer::Element) {
    use gstreamer::prelude::*;
    if element.find_property("buffer-time").is_some() {
        element.set_property("buffer-time", SPEAKER_BUFFER_US);
        element.set_property("latency-time", SPEAKER_PERIOD_US);
    }
}

use std::time::{Duration, Instant};

/// Voice this far behind its own timeline (a burst the network held back) is
/// dropped before the jitter buffer, which would otherwise chop the speech
/// after it for seconds while it catches up.
const MAX_LAG: Duration = Duration::from_millis(120);
/// Voice late for this long without a break is the path's new delay, not a
/// burst: from then on it plays.
const REBASE_AFTER: Duration = Duration::from_millis(500);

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
    timeline: Option<Timeline>,
}

impl Ingress {
    pub fn new(src: gstreamer_app::AppSrc) -> Self {
        Self { src, timeline: None }
    }

    /// Pass one packet, arrived `now`, on as RTP, unless it is stale.
    pub fn push(&mut self, sequence: u32, timestamp: u32, opus: &[u8], now: Instant) {
        if on_time(&mut self.timeline, timestamp, now) {
            let _ = self.src.push_buffer(gstreamer::Buffer::from_slice(rtp(sequence, timestamp, opus)));
        }
    }
}

/// How late a peer's voice arrives against the sender's clock, in
/// microseconds since its first packet.
struct Timeline {
    start: Instant,
    /// The newest RTP timestamp, and its count of 48 kHz ticks since the
    /// first one (past the 32-bit wrap).
    newest: u32,
    newest_ticks: i64,
    /// The usual delay: the least seen, drawn slowly up to what passes so it
    /// follows the drift between the two clocks.
    base: i64,
    /// Since when voice has come more than [`MAX_LAG`] late.
    late_since: Option<Instant>,
}

/// Whether a packet stamped `timestamp` that arrived `now` is within
/// [`MAX_LAG`] of the usual delay, or late long enough to become it.
fn on_time(timeline: &mut Option<Timeline>, timestamp: u32, now: Instant) -> bool {
    let Some(t) = timeline else {
        *timeline = Some(Timeline { start: now, newest: timestamp, newest_ticks: 0, base: 0, late_since: None });
        return true;
    };
    // A reordered packet stays behind the newest; its delay counts the same.
    let ticks = t.newest_ticks + i64::from(timestamp.wrapping_sub(t.newest) as i32);
    if ticks > t.newest_ticks {
        (t.newest, t.newest_ticks) = (timestamp, ticks);
    }
    let arrived = i64::try_from(now.saturating_duration_since(t.start).as_micros()).unwrap_or(i64::MAX);
    let delay = arrived.saturating_sub(ticks * 1_000 / 48);
    t.base = t.base.min(delay);
    let lag = delay - t.base;
    if lag <= MAX_LAG.as_micros() as i64 {
        t.base += lag / 64;
        t.late_since = None;
        return true;
    }
    let since = *t.late_since.get_or_insert(now);
    if now.saturating_duration_since(since) < REBASE_AFTER {
        return false;
    }
    (t.base, t.late_since) = (delay, None);
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    const FRAME: u32 = 960;

    /// Feeds packet `i` (sent at `20 * i` ms) arriving at `arrival(i)` ms.
    fn feed(timeline: &mut Option<Timeline>, start: Instant, packets: impl Iterator<Item = (u32, u64)>) -> Vec<bool> {
        packets.map(|(i, ms)| on_time(timeline, i.wrapping_mul(FRAME), start + Duration::from_millis(ms))).collect()
    }

    /// Real time passes; a 3 s hold delivered at once is dropped up to the
    /// packets sent in the last 120 ms of it; then fresh, reordered and
    /// after-a-mute voice passes.
    #[test]
    fn stale_bursts_are_dropped() {
        let start = Instant::now();
        let mut t = None;
        assert!(feed(&mut t, start, (0..50).map(|i| (i, u64::from(i) * 20))).iter().all(|p| *p));
        let burst = feed(&mut t, start, (50..200).map(|i| (i, 4_000)));
        assert!(burst[..140].iter().all(|passed| !passed), "the stale part of the burst played");
        assert!(burst[145..].iter().all(|passed| *passed), "the burst's recent end was dropped");
        assert_eq!(feed(&mut t, start, [(200, 4_010), (199, 4_015), (400, 8_010)].into_iter()), [true; 3]);
    }

    /// A path that stays 200 ms slower loses half a second, then plays.
    #[test]
    fn a_slower_path_plays_after_a_moment() {
        let start = Instant::now();
        let mut t = None;
        let passed = feed(&mut t, start, (0..200).map(|i| (i, u64::from(i) * 20 + if i < 50 { 0 } else { 200 })));
        let dropped = passed.iter().filter(|p| !**p).count();
        assert!((20..=30).contains(&dropped), "{dropped} packets dropped");
        assert!(passed[100..].iter().all(|p| *p), "still dropping after the path settled");
    }

    /// Clocks 100 ppm apart for an hour, with 40 ms of jitter, lose nothing;
    /// nor does the timestamp's wrap.
    #[test]
    fn drift_and_jitter_pass() {
        let start = Instant::now();
        let mut t = None;
        let first = u32::MAX / FRAME - 10;
        let packets = (0..180_000u32).map(|i| (first.wrapping_add(i), u64::from(i) * 20 + u64::from(i) / 500 + u64::from(i * 7 % 41)));
        assert!(feed(&mut t, start, packets).iter().all(|p| *p));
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
