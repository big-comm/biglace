//! The room, live on YouTube: the stage as the room's live picture paints
//! it, with what plays on this computer (the room's voices among it) and
//! our microphone, encoded once and sent over RTMPS.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;

use super::live_picture::{self, Scene, Screens};

/// YouTube's TLS ingest; the stream key completes it.
const YOUTUBE_INGEST: &str = "rtmps://a.rtmps.youtube.com:443/live2";
/// Pictures per second, as the room's cameras send them; YouTube wants a steady rate.
const FRAME_RATE: u32 = 30;
/// Near the top of YouTube's range for 1080p at 30 per second: the upload
/// must keep up with it.
const VIDEO_KBPS: u32 = 15_000;
/// How long the muxer waits (ns) for the sound, which the mixer and the AAC
/// encoder hold back: without the wait it writes pictures first and stamps
/// the late sound with their time, and YouTube plays it torn.
const MUX_WAIT_NS: u64 = 200_000_000;
/// How late (ns) a capture may reach the mixer before silence takes its place:
/// the mixer's 40 ms of tolerance for a drifting sound card, plus the sound
/// server's longest cycle (43 ms).
const MIX_WAIT_NS: u64 = 100_000_000;

/// `sink` after the live picture (`appsrc name=video`) and the sound of
/// `speakers` (a monitor source) mixed with the microphone, muxed as FLV.
fn pipeline_desc(sink: &str, speakers: &str) -> String {
    // YouTube asks for stereo at 44.1 kHz.
    let audio = "audioconvert ! audioresample ! audio/x-raw,rate=44100,channels=2";
    // Both captures on the pipeline's clock: a pulsesrc's own clock runs
    // behind the buffers it stamps, and the mixer drops every one as late.
    // Stamped by that clock at each read, or a sound card running slower
    // falls up to 200 ms behind it, all of it silence in the mix.
    let capture = "provide-clock=false slave-method=re-timestamp";
    format!(
        "appsrc name=video is-live=true format=time do-timestamp=true \
           caps=video/x-raw,format={format},width={width},height={height},framerate={FRAME_RATE}/1,pixel-aspect-ratio=1/1 \
         ! queue max-size-buffers=2 leaky=downstream ! videoconvert \
         ! x264enc tune=zerolatency speed-preset=veryfast bitrate={VIDEO_KBPS} key-int-max={} \
         ! video/x-h264,profile=main ! h264parse ! queue ! mux. \
         pulsesrc device=\"{speakers}\" {capture} ! {audio} ! mix. \
         pulsesrc name=microphone {capture} ! {audio} ! volume name=mic mute=true ! mix. \
         audiomixer name=mix latency={MIX_WAIT_NS} ! audioconvert ! avenc_aac bitrate=128000 ! aacparse ! queue ! mux. \
         flvmux name=mux streamable=true latency={MUX_WAIT_NS} ! {sink}",
        FRAME_RATE * 2,
        format = live_picture::FORMAT.to_str(),
        width = live_picture::WIDTH,
        height = live_picture::HEIGHT,
    )
}

/// A live broadcast; dropping it ends the stream.
pub struct Broadcast {
    pipeline: gst::Pipeline,
    mic: gst::Element,
    sink: gst::Element,
    /// What the live picture paints, until replaced.
    scene: Arc<Mutex<Arc<Scene>>>,
    /// Ends the live picture's thread.
    stop: Arc<AtomicBool>,
    /// Cut out of every error this reports, since GStreamer's errors name the location.
    secret: String,
}

impl Drop for Broadcast {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = self.pipeline.set_state(gst::State::Null);
    }
}

impl Broadcast {
    /// Go live on YouTube with `stream_key`. The key is set as a property,
    /// never parsed as part of the pipeline.
    /// `screens` are the room's shared screens, as their tiles get them.
    pub fn youtube(stream_key: &str, screens: Screens) -> Result<Self, String> {
        let secret = stream_key.trim();
        // The speakers, which play the room's voices and, looped back, the
        // shared sound: while it is shared the default output is the share.
        let speakers = super::share_audio::real_sink().map_or_else(|| "@DEFAULT_MONITOR@".to_owned(), |s| format!("{s}.monitor"));
        Self::start("rtmp2sink name=sink", &speakers, secret, screens, |sink| {
            sink.set_property("location", format!("{YOUTUBE_INGEST}/{secret}"));
        })
        .map_err(|e| redact(&e, secret))
    }

    fn start(sink: &str, speakers: &str, secret: &str, screens: Screens, set_up: impl FnOnce(&gst::Element)) -> Result<Self, String> {
        gst::init().map_err(|e| e.to_string())?;
        let pipeline = crate::pipeline::parse(&pipeline_desc(sink, speakers)).map_err(|e| e.to_string())?;
        let video: gst_app::AppSrc = crate::pipeline::element(&pipeline, "video").map_err(|e| e.to_string())?;
        super::microphone::follow(&crate::pipeline::element(&pipeline, "microphone").map_err(|e| e.to_string())?);
        let mic = crate::pipeline::element(&pipeline, "mic").map_err(|e| e.to_string())?;
        let sink = crate::pipeline::element(&pipeline, "sink").map_err(|e| e.to_string())?;
        set_up(&sink);
        crate::pipeline::play(&pipeline).map_err(|e| e.to_string())?;
        let scene = Arc::new(Mutex::new(Arc::new(Scene::empty())));
        let stop = Arc::new(AtomicBool::new(false));
        let push = move |buffer| {
            let _ = video.push_buffer(buffer);
        };
        let painting = live_picture::paint_live(scene.clone(), screens, FRAME_RATE, stop.clone(), push);
        let live = Self { pipeline, mic, sink, scene, stop, secret: secret.to_string() };
        painting.map_err(|e| e.to_string())?;
        Ok(live)
    }

    /// The room as it now looks, from the next picture on.
    pub fn show(&self, scene: Scene) {
        let scene = Arc::new(scene);
        *self.scene.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = scene;
    }

    /// Mutes our microphone on the stream, where it starts muted, or not.
    pub fn mic_mute(&self) -> impl Fn(bool) + 'static {
        let mic = self.mic.clone();
        move |muted| mic.set_property("mute", muted)
    }

    /// Bytes the ingest has taken so far (0 for a sink that doesn't count).
    pub fn sent(&self) -> u64 {
        if self.sink.find_property("stats").is_none() {
            return 0;
        }
        let stats = self.sink.property::<gst::Structure>("stats");
        stats.get::<u64>("out-bytes-total").unwrap_or(0)
    }

    /// Why the stream failed, once it has (a refused key, a dropped link).
    pub fn failure(&self) -> Option<String> {
        let bus = self.pipeline.bus()?;
        while let Some(msg) = bus.pop() {
            if let gst::MessageView::Error(e) = msg.view() {
                return Some(redact(&e.error().to_string(), &self.secret));
            }
        }
        None
    }
}

/// `text` with `secret` cut out.
fn redact(text: &str, secret: &str) -> String {
    if secret.is_empty() {
        return text.to_string();
    }
    text.replace(secret, "…")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Guards: security refusal: the stream key never reaches a message.
    #[test]
    fn errors_hide_the_key() {
        let cases = [
            ("Could not connect to rtmps://a.rtmps.youtube.com:443/live2/ab-cd-ef", "ab-cd-ef", "Could not connect to rtmps://a.rtmps.youtube.com:443/live2/…"),
            ("ab-cd-ef refused, ab-cd-ef", "ab-cd-ef", "… refused, …"),
            ("no key here", "ab-cd-ef", "no key here"),
            ("ab-cd-ef", "", "ab-cd-ef"),
        ];
        for (text, secret, expected) in cases {
            assert_eq!(redact(text, secret), expected, "redact({text:?}, {secret:?})");
        }
    }

    /// The average brightness of each video frame in the FLV file at `path`.
    fn frame_shades(path: &std::path::Path) -> Vec<u8> {
        let desc = "filesrc name=file ! flvdemux ! h264parse ! avdec_h264 ! videoconvert \
                    ! video/x-raw,format=GRAY8 ! appsink name=frames sync=false";
        let pipeline = crate::pipeline::parse(desc).unwrap();
        crate::pipeline::element::<gst::Element>(&pipeline, "file").unwrap().set_property("location", path);
        let frames: gstreamer_app::AppSink = crate::pipeline::element(&pipeline, "frames").unwrap();
        crate::pipeline::play(&pipeline).unwrap();
        let mut shades = Vec::new();
        while let Ok(sample) = frames.pull_sample() {
            let map = sample.buffer().unwrap().map_readable().unwrap();
            let sum: u64 = map.iter().map(|&b| u64::from(b)).sum();
            shades.push((sum / map.len().max(1) as u64) as u8);
        }
        let _ = pipeline.set_state(gst::State::Null);
        shades
    }

    /// The loudness (RMS, dBFS) of the sound in the FLV file at `path`
    /// after its first `skip_ms`, how many seconds of it decoded, and the
    /// steps (ms) between its frames' times. The AAC frames are read from
    /// the FLV tags here: flvdemux loses the codec data when flvmux repeats
    /// its metadata.
    fn sound_level(path: &std::path::Path, skip_ms: u32) -> (f64, f64, Vec<i64>) {
        let flv = std::fs::read(path).unwrap();
        let (mut config, mut frames, mut times) = (None, Vec::new(), Vec::new());
        // After the 9-byte header and the first previous-tag size: tags of
        // type, 24-bit size, 24+8-bit time, stream id, body, then its size.
        let mut at = 13;
        while let Some(head) = flv.get(at..at + 11) {
            let size = usize::from(head[1]) << 16 | usize::from(head[2]) << 8 | usize::from(head[3]);
            let time = u32::from(head[7]) << 24 | u32::from(head[4]) << 16 | u32::from(head[5]) << 8 | u32::from(head[6]);
            let Some(body) = flv.get(at + 11..at + 11 + size) else { break };
            // Audio, AAC (format 10): a sequence header (0) or a raw frame (1).
            if head[0] == 8 && body.len() >= 2 && body[0] >> 4 == 10 {
                match body[1] {
                    0 => config = Some(body[2..].to_vec()),
                    _ if time >= skip_ms => {
                        frames.push(body[2..].to_vec());
                        times.push(i64::from(time));
                    }
                    _ => {}
                }
            }
            at += 11 + size + 4;
        }
        let config = gst::Buffer::from_slice(config.expect("an AAC sequence header"));
        let desc = "appsrc name=aac format=time ! aacparse ! avdec_aac ! audioconvert ! audio/x-raw,format=F32LE,channels=1 \
                    ! appsink name=sound sync=false";
        let pipeline = crate::pipeline::parse(desc).unwrap();
        let aac: gst_app::AppSrc = crate::pipeline::element(&pipeline, "aac").unwrap();
        aac.set_caps(Some(&gst::Caps::builder("audio/mpeg").field("mpegversion", 4).field("stream-format", "raw").field("codec_data", config).build()));
        let sound: gst_app::AppSink = crate::pipeline::element(&pipeline, "sound").unwrap();
        crate::pipeline::play(&pipeline).unwrap();
        for frame in frames {
            aac.push_buffer(gst::Buffer::from_slice(frame)).unwrap();
        }
        aac.end_of_stream().unwrap();
        let (mut sum, mut count, mut rate) = (0.0, 0usize, 1);
        while let Some(sample) = sound.try_pull_sample(gst::ClockTime::from_seconds(5)) {
            if let Some(caps_rate) = sample.caps().and_then(|caps| caps.structure(0)?.get::<i32>("rate").ok()) {
                rate = caps_rate;
            }
            let map = sample.buffer().unwrap().map_readable().unwrap();
            let (samples, _) = map.as_chunks::<4>();
            for bytes in samples {
                let value = f64::from(f32::from_le_bytes(*bytes));
                sum += value * value;
            }
            count += samples.len();
        }
        let _ = pipeline.set_state(gst::State::Null);
        let steps = times.windows(2).map(|pair| pair[1] - pair[0]).collect();
        (10.0 * (sum / count.max(1) as f64).log10(), count as f64 / f64::from(rate.max(1)), steps)
    }

    /// Runs the clock of `sink`'s pipeline at `per_mille` of real time: above
    /// 1000, the sound card runs slow to it, as real ones do by far less.
    fn run_clock_at(sink: &gst::Element, per_mille: u64) {
        let clock = gst::glib::Object::new::<gst::SystemClock>();
        let now = clock.internal_time();
        clock.set_calibration(now, now, per_mille, 1000);
        let pipeline = sink.parent().and_downcast::<gst::Pipeline>().expect("the stream's pipeline");
        pipeline.use_clock(Some(&clock));
    }

    /// A few seconds of stage pictures and sound come out as an FLV file
    /// with both an H.264 and an AAC stream (what YouTube's ingest takes),
    /// at the stream's rate, with every change of the picture and the
    /// speakers' sound in it beside the (muted) microphone, from a sound card
    /// that runs slower than the stream's clock.
    #[test]
    fn stage_and_sound_make_an_flv() {
        let _turn = crate::remote::heavy_test();
        if gst::init().is_err()
            || ["x264enc", "avenc_aac", "flvmux", "pulsesrc", "avdec_h264"].iter().any(|e| gst::ElementFactory::find(e).is_none())
        {
            return;
        }
        let dir = std::env::temp_dir().join(format!("biglace-broadcast-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let _remove = std::mem::DropGuard::new(dir.clone(), |dir| drop(std::fs::remove_dir_all(dir)));
        let out = dir.join("live.flv");
        // The speakers: an output of the test's own playing a 440 Hz sine at
        // 0.3 of full scale, -13.5 dBFS RMS.
        let speakers = format!("biglace_test_{}", std::process::id());
        let pactl = |args: &[&str]| crate::subprocess::stdout("pactl", args, std::time::Duration::from_secs(5));
        // No sound server here (a build machine): nothing to prove.
        let Ok(module) = pactl(&["load-module", "module-null-sink", &format!("sink_name={speakers}")]) else { return };
        let _unload = std::mem::DropGuard::new(module.trim().to_owned(), |module| drop(pactl(&["unload-module", &module])));
        let tone = crate::pipeline::parse(&format!("audiotestsrc is-live=true freq=440 volume=0.3 ! pulsesink device={speakers}")).unwrap();
        let tone = std::mem::DropGuard::new(tone, |tone| {
            let _ = tone.set_state(gst::State::Null);
        });
        crate::pipeline::play(&tone).unwrap();
        let screens = Screens::default();
        let started = Broadcast::start("filesink name=sink", &format!("{speakers}.monitor"), "", screens.clone(), |sink| {
            sink.set_property("location", &out);
            run_clock_at(sink, 1040);
        });
        let live = started.unwrap();
        let tiles = live_picture::arrange(1, None);
        live.show(Scene::new(
            vec![live_picture::Tile { ip: "a".into(), rect: tiles[0], camera: false, me: false, pip: (0.0, 0.0) }],
            gst::glib::Bytes::from_static(&[]),
            gst::glib::Bytes::from_static(&[]),
        ));
        for i in 0..60u32 {
            let shade = (i * 4) as u8;
            let picture = live_picture::Picture { width: 320, height: 180, stride: 320 * 4, data: gst::glib::Bytes::from_owned(vec![shade; 320 * 180 * 4]) };
            screens.lock().unwrap().insert("a".into(), picture);
            std::thread::sleep(std::time::Duration::from_millis(33));
        }
        assert_eq!(live.failure(), None);
        // The capture-clock fault shows on some machines only, so the clock
        // is asserted as well.
        let clock = live.pipeline.clock().map(|clock| clock.type_().name().to_owned());
        assert_eq!(clock.as_deref(), Some("GstSystemClock"), "the stream's clock");
        drop(live);
        let flv = std::fs::read(&out).unwrap();
        let shades = frame_shades(&out);
        let (level, seconds, steps) = sound_level(&out, 1000);
        // FLV header: "FLV", version 1, flags 0x05 (audio and video).
        assert_eq!(&flv[..5], b"FLV\x01\x05");
        // Two seconds at 30 a second, the picture changing every frame; a
        // frozen picture repeats one shade.
        let mut distinct = shades.clone();
        distinct.dedup();
        assert!(shades.len() >= 50, "{} frames in two seconds", shades.len());
        assert!(distinct.len() >= 30, "{} changes in {} frames", distinct.len(), shades.len());
        // The tone, whole: the stream's second second, at the tone's level.
        assert!(seconds >= 0.5, "{seconds:.2} s of sound after the first second");
        assert!((level + 13.5).abs() < 3.0, "speakers' tone at {level:.1} dBFS on the stream");
        // An AAC frame is 1024 samples, 23.2 ms at 44.1 kHz: FLV's whole
        // milliseconds step by 23 or 24, never back or in a jump.
        assert!(steps.iter().all(|step| (23..=24).contains(step)), "sound frames stepping {steps:?} ms");
    }
}
