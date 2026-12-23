//! Spreads our camera's datagrams over time. The encoder hands over a whole
//! picture at once, a keyframe many times the average; sent back to back it
//! overflows a router's queue on the way and loses its tail. Each packet
//! waits for its share of `PACE_SHARE_TENTHS` / 10 times its layer's bit
//! rate, as WebRTC's pacer does. Voice is sent apart and never waits.

use std::collections::VecDeque;
use std::sync::atomic::AtomicU64;
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use super::datagram::{next_sequence, PeerLink};

/// Packets leave at this multiple of their layer's rate (in tenths): fast
/// enough that a keyframe is gone within a few frames, slow enough to pass
/// a router's queue.
const PACE_SHARE_TENTHS: u64 = 25;
/// What a datagram costs on the wire beyond its RTP packet (bytes): our
/// header and seal, UDP, IP and the tunnel's own.
const WIRE_OVERHEAD: u64 = 100;
/// A packet that waited this long goes at once: a late picture is still
/// better than an older one.
const MOST_BEHIND: Duration = Duration::from_millis(250);
/// Packets due this soon leave together, so the thread wakes about once per
/// this span rather than once per packet.
const BURST: Duration = Duration::from_millis(5);

struct Paced {
    link: Arc<PeerLink>,
    packet: Arc<[u8]>,
    kbps: u32,
    queued: Instant,
    /// A packet the peer asked for again: it has a deadline, so it goes
    /// before the pictures still waiting.
    repair: bool,
}

/// One peer's packets: each path has its own bottleneck, so one peer's
/// keyframe never delays another's picture.
struct Lane {
    link: Arc<PeerLink>,
    free_at: Instant,
    waiting: VecDeque<Paced>,
}

impl Lane {
    fn push(&mut self, paced: Paced) {
        let mut at = self.waiting.len();
        if paced.repair {
            at = self.waiting.iter().position(|p| !p.repair).unwrap_or(at);
        }
        self.waiting.insert(at, paced);
    }

    /// Send what is due by `now`, numbered from `sequence`; the time the next
    /// packet is due, if any. Numbers are taken as packets leave, so a repair
    /// sent ahead never pushes the ones behind it out of the receiver's
    /// replay window.
    fn send_due(&mut self, now: Instant, sequence: &AtomicU64) -> Option<Instant> {
        while let Some(paced) = self.waiting.front() {
            // Repairs go first, so the oldest packet may wait behind them.
            let oldest = self.waiting.iter().map(|p| p.queued).min().unwrap_or(paced.queued);
            let late = now.duration_since(oldest) >= MOST_BEHIND;
            if self.free_at > now + BURST && !late {
                return Some(self.free_at.min(oldest + MOST_BEHIND));
            }
            let Some(number) = next_sequence(sequence) else {
                self.waiting.clear();
                return None;
            };
            self.link.send_video(number, &paced.packet);
            self.free_at = self.free_at.max(now) + spacing(paced.packet.len(), paced.kbps);
            self.waiting.pop_front();
        }
        None
    }
}

enum Thread {
    NotStarted,
    Running(mpsc::Sender<Paced>),
    /// It could not start (logged once): packets go unpaced, as unpaced
    /// beats unsent.
    Failed,
}

/// The room's camera datagrams on their way out; its thread starts with the
/// first packet and ends with the room.
pub struct Pacer {
    thread: Mutex<Thread>,
    sequence: Arc<AtomicU64>,
}

impl Pacer {
    pub fn new() -> Self {
        Self { thread: Mutex::new(Thread::NotStarted), sequence: Arc::new(AtomicU64::new(0)) }
    }

    /// Send `packet` to `link`, paced for a layer of `kbps`.
    pub fn send(&self, link: Arc<PeerLink>, packet: Arc<[u8]>, kbps: u32) {
        self.queue(Paced { link, packet, kbps, queued: Instant::now(), repair: false });
    }

    /// Send `packet` to `link` again, ahead of the pictures still waiting.
    pub fn send_repair(&self, link: Arc<PeerLink>, packet: &[u8], kbps: u32) {
        self.queue(Paced { link, packet: Arc::from(packet), kbps, queued: Instant::now(), repair: true });
    }

    fn queue(&self, paced: Paced) {
        let Ok(mut thread) = self.thread.lock() else { return };
        if matches!(*thread, Thread::NotStarted) {
            *thread = start(self.sequence.clone());
        }
        let refused = match &*thread {
            Thread::Running(sender) => sender.send(paced).err().map(|e| e.0),
            Thread::NotStarted | Thread::Failed => Some(paced),
        };
        drop(thread);
        if let Some(paced) = refused {
            if let Some(number) = next_sequence(&self.sequence) {
                paced.link.send_video(number, &paced.packet);
            }
        }
    }
}

fn start(sequence: Arc<AtomicU64>) -> Thread {
    let (sender, receiver) = mpsc::channel::<Paced>();
    let started = std::thread::Builder::new().name("camera-pacer".into()).spawn(move || pace(&receiver, &sequence));
    match started {
        Ok(_) => Thread::Running(sender),
        Err(e) => {
            crate::tailscale::dbg(&format!("room: camera sent unpaced, no thread: {e}"));
            Thread::Failed
        }
    }
}

fn pace(receiver: &mpsc::Receiver<Paced>, sequence: &AtomicU64) {
    let mut lanes: Vec<Lane> = Vec::new();
    let mut next_due: Option<Instant> = None;
    loop {
        let arrived = match next_due {
            Some(due) => match receiver.recv_timeout(due.saturating_duration_since(Instant::now())) {
                Ok(paced) => Some(paced),
                Err(mpsc::RecvTimeoutError::Timeout) => None,
                Err(mpsc::RecvTimeoutError::Disconnected) => return,
            },
            None => match receiver.recv() {
                Ok(paced) => Some(paced),
                Err(mpsc::RecvError) => return,
            },
        };
        let now = Instant::now();
        for paced in arrived.into_iter().chain(receiver.try_iter()) {
            match lanes.iter_mut().find(|lane| Arc::ptr_eq(&lane.link, &paced.link)) {
                Some(lane) => lane.push(paced),
                None => lanes.push(Lane { link: paced.link.clone(), free_at: now, waiting: VecDeque::from([paced]) }),
            }
        }
        next_due = lanes.iter_mut().filter_map(|lane| lane.send_due(Instant::now(), sequence)).min();
        lanes.retain(|lane| !lane.waiting.is_empty() || lane.free_at > now);
    }
}

/// The time a packet of `length` bytes takes at the paced rate of a layer
/// of `kbps`.
fn spacing(length: usize, kbps: u32) -> Duration {
    let bits = u64::try_from(length).unwrap_or(u64::MAX).saturating_add(WIRE_OVERHEAD).saturating_mul(8);
    // kbit/s at the paced share; bits * 1000 / that is microseconds.
    let rate = u64::from(kbps.max(1)) * PACE_SHARE_TENTHS / 10;
    Duration::from_micros(bits.saturating_mul(1000) / rate)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 1200 bytes plus 100 of overhead is 10 400 bits; at 2.5 × 2000 kbit/s
    /// = 5 Mbit/s that is 2.08 ms.
    #[test]
    fn spacing_follows_layer_rate() {
        assert_eq!(spacing(1200, 2000), Duration::from_micros(2080));
        assert_eq!(spacing(1200, 4000), Duration::from_micros(1040));
    }

    #[test]
    fn lane_spreads_then_flushes_late() {
        let link = Arc::new(PeerLink::new(std::net::Ipv4Addr::LOCALHOST.into(), None));
        let sequence = AtomicU64::new(0);
        let start = Instant::now();
        let paced = |kbps, repair| Paced { link: link.clone(), packet: Arc::from([0; 1200]), kbps, queued: start, repair };
        let mut lane = Lane { link: link.clone(), free_at: start, waiting: VecDeque::new() };
        for _ in 0..3 {
            lane.push(paced(700, false));
        }

        // 10 400 bits at 2.5 × 700 kbit/s, longer than a burst.
        let step = Duration::from_micros(5942);
        assert_eq!(lane.send_due(start, &sequence), Some(start + step), "one packet, then wait its share");
        assert_eq!(lane.waiting.len(), 2);
        assert_eq!(lane.send_due(start + step, &sequence), Some(start + step * 2));
        assert_eq!(lane.waiting.len(), 1);

        assert_eq!(lane.send_due(start + step + MOST_BEHIND, &sequence), None, "a packet waiting too long goes at once");
        assert!(lane.waiting.is_empty());
        assert_eq!(sequence.into_inner(), 3, "one number per packet sent");
    }

    #[test]
    fn repairs_skip_waiting_pictures() {
        let link = Arc::new(PeerLink::new(std::net::Ipv4Addr::LOCALHOST.into(), None));
        let paced = |kbps, repair| Paced { link: link.clone(), packet: Arc::from([0; 1200]), kbps, queued: Instant::now(), repair };
        let mut lane = Lane { link: link.clone(), free_at: Instant::now(), waiting: VecDeque::new() };
        lane.push(paced(700, false));
        lane.push(paced(700, false));
        lane.push(paced(1, true));
        lane.push(paced(2, true));
        let order: Vec<u32> = lane.waiting.iter().map(|p| p.kbps).collect();
        assert_eq!(order, [1, 2, 700, 700], "repairs first, in the order asked");
    }
}
