//! Repairing the camera's losses in datagrams (see `datagram` and
//! `camera`). Video, unlike voice, cannot be concealed: the receiver's
//! `rtpjitterbuffer` asks for the RTP packets it misses, and the sender
//! answers from the packets it keeps, within a budget per peer. GStreamer
//! decides when to ask; this keeps the packets and rations the answers.

/// Camera packets kept for resending: about 4 s at 700 kbit/s.
const HISTORY: usize = 512;
/// Resent packets a peer may ask for per second, and at once.
const RESEND_RATE: f64 = 200.0;
const RESEND_BURST: f64 = 200.0;

/// The RTP sequence of `packet`.
pub fn sequence(packet: &[u8]) -> Option<u16> {
    Some(u16::from_be_bytes([*packet.get(2)?, *packet.get(3)?]))
}

/// The camera's recent RTP packets, by sequence.
pub struct ResendHistory {
    slots: Vec<Option<(u16, Vec<u8>)>>,
}

impl ResendHistory {
    pub fn new() -> Self {
        Self { slots: vec![None; HISTORY] }
    }

    pub fn keep(&mut self, packet: &[u8]) {
        if let Some(sequence) = sequence(packet) {
            self.slots[usize::from(sequence) % HISTORY] = Some((sequence, packet.to_vec()));
        }
    }

    /// Packet `sequence`, if it is still kept.
    pub fn get(&self, sequence: u16) -> Option<&[u8]> {
        match &self.slots[usize::from(sequence) % HISTORY] {
            Some((kept, packet)) if *kept == sequence => Some(packet),
            _ => None,
        }
    }
}

/// How many resent packets a peer may still have: a token bucket refilled
/// at `RESEND_RATE`, so a peer asking too much cannot make us flood it.
pub struct ResendBudget {
    tokens: f64,
    at_us: u64,
}

impl ResendBudget {
    pub fn new() -> Self {
        Self { tokens: RESEND_BURST, at_us: 0 }
    }

    /// Whether one more packet may be resent at `now_us`.
    pub fn take(&mut self, now_us: u64) -> bool {
        let elapsed = now_us.saturating_sub(self.at_us) as f64 / 1e6;
        self.tokens = (self.tokens + elapsed * RESEND_RATE).min(RESEND_BURST);
        self.at_us = now_us;
        if self.tokens < 1.0 {
            return false;
        }
        self.tokens -= 1.0;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn packet(sequence: u16) -> Vec<u8> {
        let mut p = vec![0x80, 97, 0, 0, 0, 0, 0, 1, 0, 0, 0, 2, 0xee];
        p[2..4].copy_from_slice(&sequence.to_be_bytes());
        p
    }

    /// Packets are kept until `HISTORY` newer ones take their place, and a
    /// slot never answers for another sequence.
    #[test]
    fn history_keeps_recent_packets() {
        let mut h = ResendHistory::new();
        for s in 65_000u16..=65_535 {
            h.keep(&packet(s));
        }
        for s in 0..100u16 {
            h.keep(&packet(s));
        }
        assert_eq!(h.get(99), Some(packet(99).as_slice()));
        assert_eq!(h.get(65_535), Some(packet(65_535).as_slice()), "across the wrap");
        assert_eq!(h.get(65_100), None, "overwritten");
        assert_eq!(h.get(200), None, "never sent");
    }

    /// Guards: security refusal: a peer gets at most the burst at once and
    /// the rate after it, whatever it asks.
    #[test]
    fn resends_are_rationed() {
        let mut budget = ResendBudget::new();
        let start = 10_000_000;
        let granted = (0..1000).filter(|_| budget.take(start)).count();
        assert_eq!(granted, RESEND_BURST as usize);
        let half_second = (0..1000).filter(|_| budget.take(start + 500_000)).count();
        assert_eq!(half_second, (RESEND_RATE / 2.0) as usize);
    }
}
