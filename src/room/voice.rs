//! A room's voices, played through a jitter buffer: each microphone packet
//! travels in a datagram (see `datagram`) with a sequence number and an RTP
//! timestamp from the encoder's clock; the receiver rebuilds RTP from them,
//! so `rtpjitterbuffer` reorders packets and drops duplicates. A lost one
//! usually comes again in the next datagram; otherwise it costs a 20 ms
//! frame that Opus concealment fills.

/// A peer's voice → the speakers, as RTP rebuilt from the sequence and
/// timestamp each packet carries. The jitter buffer waits for a missing
/// packet as long as the network's jitter needs (see `JitterWait`), then
/// the decoder conceals it; the speaker plays each packet that long after
/// it arrived: speech after a pause starts with that margin, where played
/// on arrival every late packet was a gap. Packets wait in the jitter buffer for the
/// speaker, so it must not drop on latency.
pub const PLAYBACK_DESC: &str = "appsrc name=asrc is-live=true format=time do-timestamp=true max-buffers=25 leaky-type=downstream \
       caps=application/x-rtp,media=audio,clock-rate=48000,encoding-name=OPUS,payload=96 \
     ! rtpjitterbuffer name=jbuf latency=60 do-lost=true \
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
/// add as much to every voice. Its period is an Opus frame, so a frame never
/// straddles two and a Bluetooth or USB device's late wakeup is not a gap.
const SPEAKER_BUFFER_US: i64 = 80_000;
const SPEAKER_PERIOD_US: i64 = 20_000;

/// Gives `element`, when it is an audio sink, [`SPEAKER_BUFFER_US`].
pub fn shrink_speaker_buffer(element: &gstreamer::Element) {
    use gstreamer::prelude::*;
    if element.find_property("buffer-time").is_some() {
        element.set_property("buffer-time", SPEAKER_BUFFER_US);
        element.set_property("latency-time", SPEAKER_PERIOD_US);
    }
}

use std::time::{Duration, Instant};

/// The jitter buffer's wait (ms): the least, the most, and its steps.
const WAIT_LEAST_MS: u32 = 60;
const WAIT_MOST_MS: u32 = 200;
const WAIT_STEP_MS: u32 = 20;
/// The wait's room above the worst lateness of the last `PEAK_SPAN`s.
const WAIT_MARGIN_MS: u32 = 20;
const PEAK_SPAN: Duration = Duration::from_secs(2);
/// The wait comes down a step after the voice came this long without needing it.
const CALM_FOR: Duration = Duration::from_secs(10);
/// Voice further behind its own timeline than the longest wait (a burst the
/// network held back) is dropped before the jitter buffer, which would
/// otherwise chop the speech after it for seconds while it catches up.
const MAX_LAG_US: i64 = WAIT_MOST_MS as i64 * 1000;
/// Voice late for this long without a break is the path's new delay, not a
/// burst: from then on it plays.
const REBASE_AFTER: Duration = Duration::from_millis(500);
/// A sequence that follows on while the timestamp jumps more than a frame
/// and a half (48 kHz ticks) is speech resuming after a pause.
const PAUSE_TICKS: u32 = 1440;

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
    /// The newest sequence and timestamp passed on.
    newest: Option<(u32, u32)>,
    adaptive: Option<Adaptive>,
}

/// A jitter buffer whose wait follows the network.
struct Adaptive {
    pipeline: gstreamer::Pipeline,
    jitter_buffer: gstreamer::Element,
    wait: JitterWait,
}

impl Ingress {
    /// Into a jitter buffer that waits a fixed time.
    pub fn new(src: gstreamer_app::AppSrc) -> Self {
        Self { src, timeline: None, newest: None, adaptive: None }
    }

    /// Into `pipeline`'s jitter buffer `jbuf`, waiting as long as the
    /// network's jitter needs.
    pub fn adaptive(pipeline: &gstreamer::Pipeline, src: gstreamer_app::AppSrc) -> anyhow::Result<Self> {
        let jitter_buffer = crate::pipeline::element::<gstreamer::Element>(pipeline, "jbuf")?;
        let wait = JitterWait::new(Instant::now());
        let adaptive = Adaptive { pipeline: pipeline.clone(), jitter_buffer, wait };
        Ok(Self { adaptive: Some(adaptive), ..Self::new(src) })
    }

    /// Pass one packet, arrived `now`, on as RTP, unless it is stale.
    pub fn push(&mut self, sequence: u32, timestamp: u32, opus: &[u8], now: Instant) {
        use gstreamer::prelude::*;
        let Some(lag_us) = on_time(&mut self.timeline, timestamp, now) else { return };
        if let Some(a) = &mut self.adaptive {
            if let Some(ms) = a.wait.observe(lag_us, now) {
                a.jitter_buffer.set_property("latency", ms);
                // A pipeline takes an element's new latency only when asked.
                let _ = a.pipeline.recalculate_latency();
            }
        }
        let mut packet = rtp(sequence, timestamp, opus);
        if resumes_speech(self.newest, sequence, timestamp) {
            packet[1] |= MARKER;
        }
        if self.newest.is_none_or(|(newest, _)| (sequence.wrapping_sub(newest) as i32) > 0) {
            self.newest = Some((sequence, timestamp));
        }
        let _ = self.src.push_buffer(gstreamer::Buffer::from_slice(packet));
    }
}

/// RTP's marker bit in the header's second byte: for audio, the first
/// packet of a talkspurt (RFC 3551).
const MARKER: u8 = 0x80;

/// Whether a packet after `newest` starts speech: the first, or the next
/// sequence after a pause. A lost packet skips a sequence too, and is no pause.
fn resumes_speech(newest: Option<(u32, u32)>, sequence: u32, timestamp: u32) -> bool {
    let Some((newest_sequence, newest_timestamp)) = newest else { return true };
    sequence.wrapping_sub(newest_sequence) == 1 && timestamp.wrapping_sub(newest_timestamp) > PAUSE_TICKS
}

/// How long the jitter buffer waits: up at once to what the worst recent
/// lateness needs, down a step at a time while the network stays calm.
struct JitterWait {
    ms: u32,
    /// The worst lateness (µs) of this `PEAK_SPAN` and of the one before.
    peaks: [i64; 2],
    span_start: Instant,
    calm_since: Instant,
}

impl JitterWait {
    fn new(now: Instant) -> Self {
        Self { ms: WAIT_LEAST_MS, peaks: [0; 2], span_start: now, calm_since: now }
    }

    /// Count a packet `lag_us` behind the usual delay; the new wait, if it changes.
    fn observe(&mut self, lag_us: i64, now: Instant) -> Option<u32> {
        let elapsed = now.saturating_duration_since(self.span_start);
        if elapsed >= PEAK_SPAN {
            self.peaks = [0, if elapsed < 2 * PEAK_SPAN { self.peaks[0] } else { 0 }];
            self.span_start = now;
        }
        self.peaks[0] = self.peaks[0].max(lag_us);
        let worst_ms = u32::try_from(self.peaks[0].max(self.peaks[1]) / 1000).unwrap_or(u32::MAX);
        let needed = (worst_ms.saturating_add(WAIT_MARGIN_MS).div_ceil(WAIT_STEP_MS) * WAIT_STEP_MS).clamp(WAIT_LEAST_MS, WAIT_MOST_MS);
        if needed >= self.ms {
            self.calm_since = now;
            return (needed > self.ms).then(|| {
                self.ms = needed;
                needed
            });
        }
        if now.saturating_duration_since(self.calm_since) < CALM_FOR {
            return None;
        }
        self.calm_since = now;
        self.ms -= WAIT_STEP_MS;
        Some(self.ms)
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
    /// Since when voice has come more than [`MAX_LAG_US`] late, and when
    /// it last did.
    late: Option<(Instant, Instant)>,
}

/// How far (µs) behind the usual delay a packet stamped `timestamp` that
/// arrived `now` is, if within [`MAX_LAG_US`] of it or late long enough to
/// become it; None drops it.
fn on_time(timeline: &mut Option<Timeline>, timestamp: u32, now: Instant) -> Option<i64> {
    let Some(t) = timeline else {
        *timeline = Some(Timeline { start: now, newest: timestamp, newest_ticks: 0, base: 0, late: None });
        return Some(0);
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
    if lag <= MAX_LAG_US {
        t.base += lag / 64;
        // Over only once none came late for as long: a delay swinging across
        // the limit would otherwise drop every other packet for good.
        if t.late.is_some_and(|(_, last)| now.saturating_duration_since(last) >= REBASE_AFTER) {
            t.late = None;
        }
        return Some(lag);
    }
    let (since, last) = t.late.get_or_insert((now, now));
    *last = now;
    if now.saturating_duration_since(*since) < REBASE_AFTER {
        return None;
    }
    (t.base, t.late) = (delay, None);
    Some(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    const FRAME: u32 = 960;

    /// Feeds packet `i` (sent at `20 * i` ms) arriving at `arrival(i)` ms.
    fn feed(timeline: &mut Option<Timeline>, start: Instant, packets: impl Iterator<Item = (u32, u64)>) -> Vec<bool> {
        packets.map(|(i, ms)| on_time(timeline, i.wrapping_mul(FRAME), start + Duration::from_millis(ms)).is_some()).collect()
    }

    /// Real time passes; a 3 s hold delivered at once is dropped up to the
    /// packets sent in the last 200 ms of it; then fresh, reordered and
    /// after-a-mute voice passes.
    #[test]
    fn stale_bursts_are_dropped() {
        let start = Instant::now();
        let mut t = None;
        assert!(feed(&mut t, start, (0..50).map(|i| (i, u64::from(i) * 20))).iter().all(|p| *p));
        let burst = feed(&mut t, start, (50..200).map(|i| (i, 4_000)));
        assert!(burst[..140].iter().all(|passed| !passed), "the stale part of the burst played");
        assert!(burst[140..].iter().all(|passed| *passed), "the burst's recent end was dropped");
        assert_eq!(feed(&mut t, start, [(200, 4_010), (199, 4_015), (400, 8_010)].into_iter()), [true; 3]);
    }

    /// A path that turns 150 ms slower loses nothing; one 400 ms slower loses
    /// half a second, then plays.
    #[test]
    fn a_slower_path_plays_after_a_moment() {
        let slower = |by: u64| {
            let mut t = None;
            feed(&mut t, Instant::now(), (0..200).map(|i| (i, u64::from(i) * 20 + if i < 50 { 0 } else { by })))
        };
        assert!(slower(150).iter().all(|p| *p));
        let passed = slower(400);
        let dropped = passed.iter().filter(|p| !**p).count();
        assert!((20..=30).contains(&dropped), "{dropped} packets dropped");
        assert!(passed[100..].iter().all(|p| *p), "still dropping after the path settled");
    }

    /// Guards: regression: a delay swinging across the limit (120 and 280 ms
    /// late in turn) becomes the path's delay, where each packet back under
    /// it kept the late half dropped for good.
    #[test]
    fn swinging_delay_becomes_the_path() {
        let mut t = None;
        let passed = feed(&mut t, Instant::now(), (0..300).map(|i| (i, u64::from(i) * 20 + if i < 50 { 0 } else { 120 + u64::from(i % 2) * 160 })));
        assert!(passed[100..].iter().all(|p| *p), "still dropping half the voice");
    }

    /// The wait rises at once to cover a 140 ms spike, holds while spikes
    /// recur, and comes down a step at a time once they stop.
    #[test]
    fn jitter_wait_follows_the_network() {
        let start = Instant::now();
        let at = |ms: u64| start + Duration::from_millis(ms);
        let mut wait = JitterWait::new(start);
        assert_eq!(wait.observe(30_000, at(0)), None, "30 ms of jitter fits the least wait");
        // 140 ms late, plus the margin, rounds up to 160.
        assert_eq!(wait.observe(140_000, at(20)), Some(160));
        for s in 1..=20 {
            assert_eq!(wait.observe(if s % 3 == 0 { 140_000 } else { 10_000 }, at(s * 1000)), None, "spikes every 3 s keep it");
        }
        let mut changes = Vec::new();
        for ms in (21_000..80_000).step_by(20) {
            changes.extend(wait.observe(10_000, at(ms)));
        }
        assert_eq!(changes, [140, 120, 100, 80, 60], "down a step every 10 s of calm, to the least");
    }

    /// The first packet and the first after a pause start a talkspurt; one
    /// after a lost packet, a reordered one, or the next in speech does not.
    #[test]
    fn marker_starts_each_talkspurt() {
        assert!(resumes_speech(None, 7, 0));
        assert!(resumes_speech(Some((7, 0)), 8, 50 * FRAME), "after a second's pause");
        assert!(!resumes_speech(Some((7, 0)), 8, FRAME), "the next frame");
        assert!(!resumes_speech(Some((7, 0)), 9, 2 * FRAME), "after a lost packet");
        assert!(!resumes_speech(Some((7, 0)), 6, 0), "reordered");
        assert!(resumes_speech(Some((u32::MAX, u32::MAX - 100)), 0, 40 * FRAME), "across the wraps");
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
