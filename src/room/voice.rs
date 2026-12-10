//! The room's sound on this computer: every peer's voice mixed onto one
//! output, and the microphone cleaned against that output by WebRTC's voice
//! processing (echo cancellation, noise suppression, level).
//!
//! The canceller pairs what the microphone hears with what was played by
//! running time: the output and the microphone run on the system clock from
//! the same base time, and the output plays each voice at a fixed delay
//! after it arrives instead of as soon as it arrives.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use gstreamer as gst;
use gstreamer::prelude::*;

use crate::tailscale;

/// The mixer waits this long for each voice's decoded sound.
const MIX_LATENCY: gst::ClockTime = gst::ClockTime::from_mseconds(20);
/// Each burst of speech starts this far ahead of its first packet, so the
/// packets after it can arrive this late and still play in order.
const JITTER: gst::ClockTime = gst::ClockTime::from_mseconds(40);
/// Voice queued ahead of playback beyond this (a burst after the network
/// stalled) is dropped, so the delay doesn't grow with every stall.
const MAX_QUEUED: gst::ClockTime = gst::ClockTime::from_mseconds(120);
/// What the room plays and the microphone sends; the canceller needs the
/// output and the microphone at one rate.
const RAW: &str = "audio/x-raw,format=S16LE,rate=48000,channels=1";

/// The default microphone, with a short capture buffer.
pub const MIC_CAPTURE: &str = "pulsesrc name=mic buffer-time=20000 latency-time=10000";
/// The real output, with a short buffer (pulsesink's default holds 200 ms).
pub const SPEAKERS_SINK: &str = "pulsesink buffer-time=40000 latency-time=10000";

/// `capture` → voice Opus (mono 48 kHz, 20 ms frames, DTX, in-band FEC),
/// cleaned against the output that holds echo probe `probe`.
pub fn mic_desc(capture: &str, probe: Option<&str>) -> String {
    let clean = probe.map(|p| format!("! webrtcdsp probe={p} ")).unwrap_or_default();
    format!(
        "{capture} ! audioconvert ! audioresample ! {RAW} {clean}\
         ! level name=level interval=50000000 post-messages=true \
         ! opusenc bitrate=32000 frame-size=20 audio-type=voice dtx=true inband-fec=true packet-loss-percentage=5 \
         ! appsink name=asink sync=false max-buffers=50 drop=true"
    )
}

/// Every voice of the room, mixed and played.
pub struct Speakers {
    pipeline: gst::Pipeline,
    mixer: gst::Element,
    /// Held while the output changes state or a voice joins or leaves it:
    /// the output's state change otherwise reaches a voice already stopped
    /// and set loose, which is then freed running. Taken alone.
    layout: Arc<Mutex<()>>,
    /// The echo probe the microphone's canceller reads (None without
    /// gst-plugins-bad's webrtcdsp).
    probe: Option<String>,
}

impl Speakers {
    /// Start the output into `sink` (a GStreamer sink description).
    pub fn start(sink: &str) -> anyhow::Result<Self> {
        static NEXT_PROBE: AtomicU64 = AtomicU64::new(0);
        gst::init()?;
        let cancels = gst::ElementFactory::find("webrtcdsp").is_some() && gst::ElementFactory::find("webrtcechoprobe").is_some();
        if !cancels {
            tailscale::dbg("room: no webrtcdsp (gst-plugins-bad): the microphone goes out without echo cancellation");
        }
        // A probe stays registered until it's freed: a new name per room
        // keeps the microphone off the last room's probe.
        let probe = cancels.then(|| format!("biglace-echo-{}", NEXT_PROBE.fetch_add(1, Ordering::Relaxed)));
        let tap = probe.as_deref().map(|p| format!("! webrtcechoprobe name={p} ")).unwrap_or_default();
        // The silent source keeps the mix (and what the canceller compares
        // with) running while nobody talks.
        let desc = format!(
            "audiotestsrc is-live=true wave=silence samplesperbuffer=480 ! {RAW} ! mix. \
             audiomixer name=mix latency={} ! {RAW} {tap}! {sink}",
            MIX_LATENCY.nseconds()
        );
        let pipeline = gst::parse::launch(&desc)?
            .downcast::<gst::Pipeline>()
            .map_err(|_| anyhow::anyhow!("not a pipeline"))?;
        let clock = gst::SystemClock::obtain();
        pipeline.use_clock(Some(&clock));
        pipeline.set_start_time(gst::ClockTime::NONE);
        pipeline.set_base_time(clock.time());
        let mixer = pipeline.by_name("mix").ok_or_else(|| anyhow::anyhow!("no mixer"))?;
        pipeline.set_state(gst::State::Playing)?;
        // Until PLAYING is reached, the output's own change to it can still
        // start a voice that left; voices join a running output only.
        let (reached, _, _) = pipeline.state(gst::ClockTime::from_seconds(2));
        if reached? == gst::StateChangeSuccess::Async {
            let _ = pipeline.set_state(gst::State::Null);
            anyhow::bail!("the output didn't start");
        }
        Ok(Self { pipeline, mixer, layout: Arc::default(), probe })
    }

    pub fn pipeline(&self) -> &gst::Pipeline {
        &self.pipeline
    }

    pub fn probe(&self) -> Option<&str> {
        self.probe.as_deref()
    }

    /// Run `other` (the microphone) on our clock from our base time, so the
    /// canceller can pair what it hears with what we played.
    pub fn share_timeline(&self, other: &gst::Pipeline) {
        other.use_clock(Some(&gst::SystemClock::obtain()));
        other.set_start_time(gst::ClockTime::NONE);
        if let Some(base) = self.pipeline.base_time() {
            other.set_base_time(base);
        }
    }

    /// Stop the output.
    pub fn stop(&self) {
        let _layout = self.layout.lock().unwrap_or_else(PoisonError::into_inner);
        let _ = self.pipeline.set_state(gst::State::Null);
    }

    /// A new voice in the mix; its level messages name `key` (see [`voice_key`]).
    pub fn add_voice(&self, key: &str) -> anyhow::Result<Voice> {
        static NEXT_VOICE: AtomicU64 = AtomicU64::new(0);
        let bin = gst::parse::bin_from_description(
            &format!(
                "appsrc name=asrc is-live=true format=time \
                   caps=audio/x-opus,channel-mapping-family=0,channels=1,rate=48000 \
                 ! opusdec plc=false ! level name=level interval=50000000 post-messages=true \
                 ! audioconvert ! audioresample ! capsfilter caps={RAW}"
            ),
            true,
        )?;
        // Unique while a reconnect's old voice of the same peer still goes.
        bin.set_property("name", format!("{key}/{}", NEXT_VOICE.fetch_add(1, Ordering::Relaxed)));
        let src = bin
            .by_name("asrc")
            .and_then(|e| e.downcast::<gstreamer_app::AppSrc>().ok())
            .ok_or_else(|| anyhow::anyhow!("no appsrc"))?;
        let _layout = self.layout.lock().unwrap_or_else(PoisonError::into_inner);
        self.pipeline.add(&bin)?;
        let Some(pad) = self.mixer.request_pad_simple("sink_%u") else {
            let _ = self.pipeline.remove(&bin);
            anyhow::bail!("no mixer input");
        };
        let linked = bin
            .static_pad("src")
            .ok_or_else(|| anyhow::anyhow!("no voice output"))
            .and_then(|out| out.link(&pad).map_err(anyhow::Error::from))
            .and_then(|_| bin.sync_state_with_parent().map_err(anyhow::Error::from));
        if let Err(e) = linked {
            self.mixer.release_request_pad(&pad);
            let _ = self.pipeline.remove(&bin);
            return Err(e);
        }
        Ok(Voice {
            bin,
            pad,
            src,
            pipeline: self.pipeline.clone(),
            mixer: self.mixer.clone(),
            layout: self.layout.clone(),
            next: gst::ClockTime::ZERO,
        })
    }
}

impl Drop for Speakers {
    fn drop(&mut self) {
        self.stop();
    }
}

/// The peer address a level message of the output is about.
pub fn voice_key(msg: &gst::Message) -> Option<String> {
    let bin = msg.src()?.parent()?;
    bin.name().split('/').next().map(str::to_string)
}

/// One peer's voice in the mix, fed as its packets arrive.
pub struct Voice {
    bin: gst::Bin,
    pad: gst::Pad,
    src: gstreamer_app::AppSrc,
    pipeline: gst::Pipeline,
    mixer: gst::Element,
    layout: Arc<Mutex<()>>,
    /// Where the next packet starts, in the output's running time.
    next: gst::ClockTime,
}

impl Voice {
    /// Play one Opus packet right after the one before it, or, when that
    /// time has passed (a pause: DTX sends nothing in silence, or a packet
    /// later than [`JITTER`]), as the start of a new burst.
    pub fn push(&mut self, packet: &[u8]) {
        let (Some(duration), Some(now)) = (opus_duration(packet), self.pipeline.current_running_time()) else {
            return;
        };
        let resumed = self.next < now;
        let start = if resumed { now + JITTER } else { self.next };
        if start > now + MAX_QUEUED {
            return;
        }
        // A new burst: the decoder takes this time instead of counting on
        // from the last packet.
        self.next = start + duration;
        let mut buffer = gst::Buffer::from_slice(packet.to_vec());
        if let Some(b) = buffer.get_mut() {
            b.set_pts(start);
            b.set_duration(duration);
            if resumed {
                b.set_flags(gst::BufferFlags::DISCONT);
            }
        }
        let _ = self.src.push_buffer(buffer);
    }
}

impl Drop for Voice {
    fn drop(&mut self) {
        let _layout = self.layout.lock().unwrap_or_else(PoisonError::into_inner);
        self.mixer.release_request_pad(&self.pad);
        let _ = self.bin.set_state(gst::State::Null);
        let _ = self.pipeline.remove(&self.bin);
    }
}

/// How much sound an Opus packet holds, from its TOC byte (RFC 6716, 3.1).
fn opus_duration(packet: &[u8]) -> Option<gst::ClockTime> {
    let toc = *packet.first()?;
    let config = toc >> 3;
    // Frame length in tenths of a millisecond.
    let frame: u64 = match config {
        0..=11 => [100, 200, 400, 600][usize::from(config % 4)],
        12..=15 => [100, 200][usize::from(config % 2)],
        _ => [25, 50, 100, 200][usize::from(config % 4)],
    };
    let frames: u64 = match toc & 0b11 {
        0 => 1,
        1 | 2 => 2,
        _ => u64::from(*packet.get(1)? & 0b11_1111),
    };
    Some(gst::ClockTime::from_useconds(frame * frames * 100))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Expected durations from RFC 6716, table 2 and section 3.2.
    #[test]
    fn opus_packet_durations() {
        let us = |p: &[u8]| opus_duration(p).map(gst::ClockTime::useconds);
        // config 1: SILK narrowband 20 ms, one frame.
        assert_eq!(us(&[1 << 3]), Some(20_000));
        // config 15: hybrid fullband 20 ms, code 1: two frames.
        assert_eq!(us(&[(15 << 3) | 1]), Some(40_000));
        // config 16: CELT narrowband 2.5 ms, code 3 with 4 frames.
        assert_eq!(us(&[(16 << 3) | 3, 4]), Some(10_000));
        // config 3: SILK narrowband 60 ms.
        assert_eq!(us(&[3 << 3]), Some(60_000));
        assert_eq!(us(&[]), None);
        assert_eq!(us(&[(16 << 3) | 3]), None, "code 3 without its frame count");
    }

    /// Guards: regression: leaving a room stopped the output while peer
    /// threads removed their voices; the output's state change put a removed
    /// voice back to PAUSED, and freeing it there crashed the app.
    #[test]
    fn voices_leave_with_the_output() {
        gst::init().unwrap();
        if gst::ElementFactory::find("opusdec").is_none() {
            return;
        }
        for _ in 0..50 {
            let speakers = Speakers::start("fakesink sync=true").unwrap();
            let voices: Vec<Voice> = (0..4).map(|i| speakers.add_voice(&format!("100.64.0.{i}")).unwrap()).collect();
            let bins: Vec<gst::Bin> = voices.iter().map(|v| v.bin.clone()).collect();
            let go = std::sync::Barrier::new(voices.len() + 1);
            std::thread::scope(|s| {
                for voice in voices {
                    let go = &go;
                    s.spawn(move || {
                        go.wait();
                        drop(voice);
                    });
                }
                go.wait();
                speakers.stop();
            });
            for bin in bins {
                assert_eq!(bin.current_state(), gst::State::Null, "{} left running", bin.name());
            }
        }
    }
}
