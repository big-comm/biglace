//! A room's voices, played through a jitter buffer: each microphone packet
//! travels in a datagram (see `datagram`) with a sequence number and an RTP
//! timestamp from the encoder's clock; the receiver rebuilds RTP from them,
//! so `rtpjitterbuffer` reorders packets and drops duplicates, and a lost
//! one costs a 20 ms frame that Opus's in-band FEC or its concealment fills.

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

#[cfg(test)]
mod tests {
    use super::*;

    /// The rebuilt RTP header is what `rtpopusdepay` expects (RFC 3550).
    #[test]
    fn rtp_header_layout() {
        let p = rtp(0x1_0002, 0xdead_beef, b"op");
        assert_eq!(&p[..12], &[0x80, 96, 0x00, 0x02, 0xde, 0xad, 0xbe, 0xef, 0x62, 0x69, 0x6c, 0x63]);
        assert_eq!(&p[12..], b"op");
        assert_eq!(rtp_timestamp(20_000_000), 960);
    }
}
