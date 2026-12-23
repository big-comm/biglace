//! The room, live on YouTube: the stage as the room's live picture paints
//! it, with what plays on this computer (the room's voices among it) and
//! our microphone, encoded once and sent over RTMPS.

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;
use serde::{Deserialize, Serialize};

use super::live_clip::{self, Clip, Playing};
use super::live_gpu;
use super::live_picture::{self, Painter, Picture, Scene, Screens};
use crate::remote::host::encoder::{self, Encoder};

/// YouTube's TLS ingest; the stream key completes it.
const YOUTUBE_INGEST: &str = "rtmps://a.rtmps.youtube.com:443/live2";

/// How large the stream's picture is.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Size {
    Quad,
    Ultra,
    /// Also for a size a newer version saved.
    #[default]
    #[serde(other)]
    Full,
}

/// How the stream is sent, as the person picked it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Quality {
    pub size: Size,
    /// 60 pictures a second instead of 30.
    pub smooth: bool,
}

impl Quality {
    fn pixels(self) -> (i32, i32) {
        match self.size {
            Size::Full => (1920, 1080),
            Size::Quad => (2560, 1440),
            Size::Ultra => (3840, 2160),
        }
    }

    pub fn fps(self) -> u32 {
        if self.smooth { 60 } else { 30 }
    }

    /// The most video sent (kbit/s): what YouTube recommends for H.264.
    /// The upload must keep up with it.
    pub fn video_kbps(self) -> u32 {
        match (self.size, self.smooth) {
            (Size::Full, false) => 15_000,
            (Size::Full, true) => 17_000,
            (Size::Quad, false) => 21_000,
            (Size::Quad, true) => 34_000,
            (Size::Ultra, false) => 42_000,
            (Size::Ultra, true) => 50_000,
        }
    }
}

/// Whether this computer offers more than [`Quality::default`]: only a
/// graphics card puts a larger or smoother picture together in time. The
/// first call tries it out, which takes a moment.
pub fn offers_more() -> bool {
    encoder::usable().first() == Some(&Encoder::VaH264) && live_gpu::works(&video_encoder(Encoder::VaH264, Quality::default()))
}

/// How long the muxer waits (ns) for the sound, which the mixer and the AAC
/// encoder hold back: without the wait it writes pictures first and stamps
/// the late sound with their time, and YouTube plays it torn.
const MUX_WAIT_NS: u64 = 200_000_000;
/// How late (ns) a capture may reach the mixer before silence takes its place:
/// the mixer's 40 ms of tolerance for a drifting sound card, plus the sound
/// server's longest cycle (43 ms).
const MIX_WAIT_NS: u64 = 100_000_000;

/// `encoder` for the stream, with a keyframe every two seconds as YouTube
/// asks, and the raw format it takes.
fn video_encoder(encoder: Encoder, quality: Quality) -> String {
    let (kbps, keyframe) = (quality.video_kbps(), quality.fps() * 2);
    match encoder {
        // Variable: this driver fills a constant rate up with padding, the
        // whole upload spent on a still picture.
        Encoder::VaH264 => format!(
            "video/x-raw(ANY),format=NV12 ! vah264enc rate-control=vbr bitrate={kbps} key-int-max={keyframe} b-frames=0 ! video/x-h264,profile=high"
        ),
        Encoder::NvH264 => format!(
            "video/x-raw,format=BGRx ! nvh264enc preset=p4 tune=low-latency rc-mode=cbr bitrate={kbps} gop-size={keyframe} bframes=0 zerolatency=true \
             ! video/x-h264,profile=high"
        ),
        Encoder::X264 | Encoder::OpenH264 => {
            format!("x264enc tune=zerolatency speed-preset=veryfast bitrate={kbps} key-int-max={keyframe} ! video/x-h264,profile=main")
        }
    }
}

/// Who puts the live picture together.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mixing {
    Gpu,
    Cpu,
}

/// The live picture (an element named `video` makes or takes it), encoded.
fn video_desc(mixing: Mixing, encoder: Encoder, quality: Quality) -> String {
    let (width, height) = quality.pixels();
    let picture = match mixing {
        Mixing::Gpu => format!("{} ! queue max-size-buffers=2 leaky=downstream", live_gpu::mixer_desc(width, height, quality.fps())),
        Mixing::Cpu => format!(
            "appsrc name=video is-live=true format=time do-timestamp=true \
               caps=video/x-raw,format={},width={width},height={height},framerate={}/1,pixel-aspect-ratio=1/1 \
             ! queue max-size-buffers=2 leaky=downstream ! videoconvert",
            live_picture::FORMAT.to_str(),
            quality.fps(),
        ),
    };
    format!("{picture} ! {} ! h264parse name=coded", video_encoder(encoder, quality))
}

/// `sink` after `video` and the sound of `speakers` (a monitor source)
/// mixed with the microphone, muxed as FLV.
fn pipeline_desc(video: &str, sink: &str, speakers: &str) -> String {
    // YouTube asks for stereo at 44.1 kHz.
    let audio = "audioconvert ! audioresample ! audio/x-raw,rate=44100,channels=2";
    // Both captures on the pipeline's clock: a pulsesrc's own clock runs
    // behind the buffers it stamps, and the mixer drops every one as late.
    // Stamped by that clock at each read, or a sound card running slower
    // falls up to 200 ms behind it, all of it silence in the mix.
    let capture = "provide-clock=false slave-method=re-timestamp";
    format!(
        "{video} ! queue name=waiting ! mux. \
         pulsesrc device=\"{speakers}\" {capture} ! {audio} ! mix. \
         pulsesrc name=microphone {capture} ! {audio} ! volume name=mic mute=true ! mix. \
         audiomixer name=mix latency={MIX_WAIT_NS} ! audioconvert ! avenc_aac bitrate=128000 ! aacparse ! queue ! mux. \
         flvmux name=mux streamable=true latency={MUX_WAIT_NS} ! {sink}",
    )
}

/// Puts one picture of the room into the stream.
type Draw = Box<dyn FnMut(&Scene, &HashMap<String, Picture>) + Send>;

/// A live broadcast; dropping it ends the stream.
pub struct Broadcast {
    pipeline: gst::Pipeline,
    mic: gst::Element,
    sink: gst::Element,
    /// What the live picture paints, until replaced.
    scene: Arc<Mutex<Arc<Scene>>>,
    /// The room as it last looked, also while a video has its place.
    room: RefCell<Arc<Scene>>,
    /// The video in the room's place; none that plays: black.
    video: RefCell<Option<Option<Clip>>>,
    mix: gst::Element,
    /// The speakers' and the microphone's way into `mix`.
    room_sound: Vec<gst::Pad>,
    quality: Quality,
    /// Ends the live picture's thread.
    stop: Arc<AtomicBool>,
    painting: Option<std::thread::JoinHandle<()>>,
    /// Pictures encoded so far.
    pictures: Arc<AtomicU64>,
    /// The encoded pictures on their way to YouTube.
    waiting: gst::Element,
    /// Cut out of every error this reports, since GStreamer's errors name the location.
    secret: String,
}

impl Drop for Broadcast {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        // At most one picture away; it adds and removes elements of the pipeline.
        if let Some(painting) = self.painting.take() {
            let _ = painting.join();
        }
        self.video.take();
        let _ = self.pipeline.set_state(gst::State::Null);
    }
}

impl Broadcast {
    /// Go live on YouTube with `stream_key`. The key is set as a property,
    /// never parsed as part of the pipeline.
    /// `screens` are the room's shared screens, as their tiles get them.
    /// `quality` is the default where this computer offers no other. It starts
    /// black and silent, until [`Self::show_room`] or [`Self::show_video`].
    pub fn youtube(stream_key: &str, quality: Quality, screens: Screens) -> Result<Self, String> {
        let secret = stream_key.trim();
        // The speakers, which play the room's voices and, looped back, the
        // shared sound: while it is shared the default output is the share.
        let speakers = super::share_audio::real_sink().map_or_else(|| "@DEFAULT_MONITOR@".to_owned(), |s| format!("{s}.monitor"));
        let (mixing, quality) = if offers_more() { (Mixing::Gpu, quality) } else { (Mixing::Cpu, Quality::default()) };
        Self::start(mixing, quality, "rtmp2sink name=sink", &speakers, secret, screens, |sink| {
            sink.set_property("location", format!("{YOUTUBE_INGEST}/{secret}"));
        })
        .map_err(|e| redact(&e, secret))
    }

    fn start(
        mixing: Mixing,
        quality: Quality,
        sink: &str,
        speakers: &str,
        secret: &str,
        screens: Screens,
        set_up: impl FnOnce(&gst::Element),
    ) -> Result<Self, String> {
        gst::init().map_err(|e| e.to_string())?;
        let encoder = match mixing {
            Mixing::Gpu => Encoder::VaH264,
            // The VA encoder may be what failed the check.
            Mixing::Cpu => encoder::usable().iter().copied().find(|e| *e != Encoder::VaH264).unwrap_or(Encoder::X264),
        };
        let pipeline = crate::pipeline::parse(&pipeline_desc(&video_desc(mixing, encoder, quality), sink, speakers)).map_err(|e| e.to_string())?;
        let draw: Draw = match mixing {
            Mixing::Gpu => {
                let (width, height) = quality.pixels();
                let mut mixer = live_gpu::Mixer::new(&pipeline, width, height).map_err(|e| e.to_string())?;
                let on = pipeline.downgrade();
                Box::new(move |scene, screens| {
                    if let (Err(e), Some(pipeline)) = (mixer.draw(scene, screens), on.upgrade()) {
                        gst::element_error!(pipeline, gst::CoreError::Failed, ("{e:#}"));
                    }
                })
            }
            Mixing::Cpu => {
                let video: gst_app::AppSrc = crate::pipeline::element(&pipeline, "video").map_err(|e| e.to_string())?;
                let mut painter = Painter::default();
                Box::new(move |scene, screens| {
                    if let Some(picture) = painter.paint(scene, screens) {
                        let _ = video.push_buffer(picture);
                    }
                })
            }
        };
        let pictures = Arc::new(AtomicU64::new(0));
        let coded: gst::Element = crate::pipeline::element(&pipeline, "coded").map_err(|e| e.to_string())?;
        let count = pictures.clone();
        coded.static_pad("src").ok_or("no encoded picture")?.add_probe(gst::PadProbeType::BUFFER, move |_, _| {
            count.fetch_add(1, Ordering::Relaxed);
            gst::PadProbeReturn::Ok
        });
        let mix: gst::Element = crate::pipeline::element(&pipeline, "mix").map_err(|e| e.to_string())?;
        // Not heard before it is shown.
        let room_sound = mix.sink_pads();
        for pad in &room_sound {
            pad.set_property("mute", true);
        }
        super::microphone::follow(&crate::pipeline::element(&pipeline, "microphone").map_err(|e| e.to_string())?);
        let mic = crate::pipeline::element(&pipeline, "mic").map_err(|e| e.to_string())?;
        let sink = crate::pipeline::element(&pipeline, "sink").map_err(|e| e.to_string())?;
        let waiting = crate::pipeline::element(&pipeline, "waiting").map_err(|e| e.to_string())?;
        set_up(&sink);
        crate::pipeline::play(&pipeline).map_err(|e| e.to_string())?;
        let scene = Arc::new(Mutex::new(Arc::new(Scene::empty())));
        let stop = Arc::new(AtomicBool::new(false));
        let mut live = Self {
            pipeline,
            mic,
            sink,
            scene,
            room: RefCell::new(Arc::new(Scene::empty())),
            video: RefCell::default(),
            mix,
            room_sound,
            quality,
            stop,
            painting: None,
            pictures,
            waiting,
            secret: secret.to_string(),
        };
        // Halfway between the mixer's frames, so each takes one new picture.
        let period = gst::ClockTime::SECOND / u64::from(quality.fps());
        let first = std::time::Instant::now() + live_clip::to_next(&live.pipeline, period).into() + (period / 2).into();
        let painting = live_picture::paint_live(live.scene.clone(), screens, quality.fps(), first, live.stop.clone(), draw);
        live.painting = Some(painting.map_err(|e| e.to_string())?);
        Ok(live)
    }

    /// Pictures encoded since the start.
    pub fn pictures(&self) -> u64 {
        self.pictures.load(Ordering::Relaxed)
    }

    /// Whether encoded pictures pile up faster than YouTube takes them: the
    /// queue holds a second, and a fifth of one while the upload keeps up.
    pub fn upload_behind(&self) -> bool {
        self.waiting.property::<u64>("current-level-time") > 800_000_000
    }

    /// The room as it now looks, from the next picture on.
    pub fn show(&self, scene: Scene) {
        self.room.replace(Arc::new(scene));
        if self.video.borrow().is_none() {
            self.put_on(self.room.borrow().clone());
        }
    }

    fn put_on(&self, scene: Arc<Scene>) {
        *self.scene.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = scene;
    }

    /// The video at `path` in the room's place, over and over with `repeat`,
    /// until [`Self::show_room`]: the stream neither shows nor hears the room.
    pub fn show_video(&self, path: &str, repeat: bool) {
        self.hush_room(true);
        // One still on leaves first.
        self.video.replace(Some(None));
        self.put_on(Arc::new(Scene::empty()));
        match Clip::play(&self.pipeline, &self.mix, path.as_ref(), repeat, self.quality.pixels(), self.quality.fps()) {
            Ok(clip) => {
                self.put_on(Arc::new(clip.scene()));
                self.video.replace(Some(Some(clip)));
            }
            Err(e) => crate::tailscale::dbg(&format!("live: {path} does not play: {e:#}")),
        }
    }

    /// The room on the stream, its sound too, in place of any video.
    pub fn show_room(&self) {
        self.put_on(self.room.borrow().clone());
        self.video.take();
        self.hush_room(false);
    }

    fn hush_room(&self, on: bool) {
        for pad in &self.room_sound {
            pad.set_property("mute", on);
        }
    }

    /// How the video in the room's place is doing, if one is. The end or the
    /// failure of one that played is told once.
    pub fn video(&self) -> Option<Playing> {
        self.video.borrow().as_ref().map(|clip| clip.as_ref().map_or(Playing::Failed, Clip::playing))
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

    /// Guards: persisted format: what the config keeps, and a size a newer
    /// version saved.
    #[test]
    fn quality_survives_the_config() {
        let picked = Quality { size: Size::Ultra, smooth: true };
        let saved = serde_json::to_string(&picked).unwrap();
        assert_eq!(saved, r#"{"size":"ultra","smooth":true}"#);
        assert_eq!(serde_json::from_str::<Quality>(&saved).unwrap(), picked);
        assert_eq!(serde_json::from_str::<Quality>(r#"{"size":"eight-k"}"#).unwrap(), Quality::default());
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
    /// within `span` (ms), how many seconds of it decoded, and the
    /// steps (ms) between its frames' times. The AAC frames are read from
    /// the FLV tags here: flvdemux loses the codec data when flvmux repeats
    /// its metadata.
    fn sound_level(path: &std::path::Path, span: std::ops::Range<u32>) -> (f64, f64, Vec<i64>) {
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
                    _ if span.contains(&time) => {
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
        let gpu = offers_more().then_some(Mixing::Gpu);
        for mixing in [Mixing::Cpu].into_iter().chain(gpu) {
            stream_to_a_file(mixing);
        }
    }

    /// A connection taking a tenth of the stream is told from a slow computer.
    #[test]
    fn slow_upload_is_seen() {
        let _turn = crate::remote::heavy_test();
        let slow = "identity sleep-time=100000 ! fakesink name=sink";
        // No sound server or encoder here: nothing to prove.
        let Ok(live) = Broadcast::start(Mixing::Cpu, Quality::default(), slow, "@DEFAULT_MONITOR@", "", Screens::default(), |_| ()) else { return };
        let started = std::time::Instant::now();
        while !live.upload_behind() && live.failure().is_none() && started.elapsed().as_secs() < 10 {
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        assert!(live.upload_behind());
    }

    /// A one-second video at `path`, white, with a tone at `volume` or no sound.
    fn white_video(path: &std::path::Path, volume: Option<f64>) {
        let sound = volume.map_or_else(String::new, |volume| {
            format!("audiotestsrc num-buffers=43 samplesperbuffer=1024 freq=880 volume={volume} ! audio/x-raw,rate=44100 ! avenc_aac ! mux.")
        });
        let desc = format!(
            "videotestsrc num-buffers=30 pattern=white ! video/x-raw,width=640,height=360,framerate=30/1 ! x264enc ! mp4mux name=mux ! filesink name=file {sound}"
        );
        let pipeline = crate::pipeline::parse(&desc).unwrap();
        crate::pipeline::element::<gst::Element>(&pipeline, "file").unwrap().set_property("location", path);
        crate::pipeline::play(&pipeline).unwrap();
        let end = pipeline.bus().unwrap().timed_pop_filtered(gst::ClockTime::from_seconds(20), &[gst::MessageType::Eos, gst::MessageType::Error]);
        assert_eq!(end.map(|m| m.type_()), Some(gst::MessageType::Eos));
        let _ = pipeline.set_state(gst::State::Null);
    }

    /// Guards: security refusal: people watching neither see nor hear the
    /// room while a video has its place, from the stream's first moment.
    /// The video repeats with no gap; one that plays once ends, its sound on
    /// the stream; then the room is seen and heard.
    #[test]
    fn video_hides_the_room() {
        let _turn = crate::remote::heavy_test();
        if gst::init().is_err() || ["x264enc", "avenc_aac", "mp4mux", "playbin3"].iter().any(|e| gst::ElementFactory::find(e).is_none()) {
            return;
        }
        let dir = std::env::temp_dir().join(format!("biglace-video-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let _remove = std::mem::DropGuard::new(dir.clone(), |dir| drop(std::fs::remove_dir_all(dir)));
        let (silent, loud, text) = (dir.join("silent.mp4"), dir.join("loud.mp4"), dir.join("no video.mp4"));
        white_video(&silent, None);
        white_video(&loud, Some(0.1));
        std::fs::write(&text, "not a video").unwrap();
        assert!(super::super::live_clip::plays(&silent) && super::super::live_clip::plays(&loud));
        assert!(!super::super::live_clip::plays(&text));

        let Some(speakers) = Speakers::playing_a_tone() else { return };
        for mixing in [Mixing::Cpu].into_iter().chain(offers_more().then_some(Mixing::Gpu)) {
            let out = dir.join("live.flv");
            let live = Broadcast::start(mixing, Quality::default(), "filesink name=sink", &speakers.monitor(), "", Screens::default(), |sink| {
                sink.set_property("location", &out);
            })
            .unwrap();
            live.show_video(silent.to_str().unwrap(), true);
            // The room is there, a mid gray, all along.
            let pixels = (live_picture::WIDTH * live_picture::HEIGHT) as usize;
            let gray = gst::glib::Bytes::from_owned([90u8, 90, 90, 255].repeat(pixels));
            live.show(Scene::new(Vec::new(), gray, gst::glib::Bytes::from_static(&[])));
            std::thread::sleep(std::time::Duration::from_millis(3000));
            assert_eq!(live.video(), Some(Playing::Yes));
            live.show_video(loud.to_str().unwrap(), false);
            let waited = std::time::Instant::now();
            while live.video() == Some(Playing::Yes) && waited.elapsed().as_secs() < 5 {
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            let once = waited.elapsed().as_millis();
            assert!((900..2000).contains(&once), "{mixing:?}: a one-second video took {once} ms");
            live.show_video(text.to_str().unwrap(), false);
            std::thread::sleep(std::time::Duration::from_millis(300));
            assert_eq!(live.video(), Some(Playing::Failed));
            live.show_room();
            std::thread::sleep(std::time::Duration::from_millis(1500));
            assert_eq!((live.video(), live.failure()), (None, None));
            drop(live);

            let shades = frame_shades(&out);
            let first = shades.iter().position(|&s| s > 200).expect("the video on the stream");
            assert!(shades[..first].iter().all(|&s| s < 30), "{mixing:?}: before the video {:?}", &shades[..first]);
            assert!(shades[first..first + 40].iter().all(|&s| s > 200), "{mixing:?}: repeating {:?}", &shades[first..first + 40]);
            let video_ends = shades.iter().rposition(|&s| s > 200);
            let room = shades.iter().position(|&s| (60..150).contains(&s));
            assert!(room > video_ends, "{mixing:?}: the room at frame {room:?}, the video up to {video_ends:?}");
            let level = |span| sound_level(&out, span).0;
            assert!(level(0..2900) < -60.0, "{mixing:?}: the room heard at {:.1} dBFS under a silent video", level(0..2900));
            // The tone at 0.1 of full scale is -23 dBFS, with its start and end in the span.
            let video = level(3300..3900);
            assert!((video + 23.0).abs() < 2.0, "{mixing:?}: the video's sound at {video:.1} dBFS");
            let after = level(4800..5400);
            assert!((after + 13.5).abs() < 2.0, "{mixing:?}: the room's sound at {after:.1} dBFS");
        }
    }

    /// An output of the test's own playing a 440 Hz sine at 0.3 of full
    /// scale, -13.5 dBFS RMS.
    struct Speakers {
        name: String,
        module: String,
        tone: gst::Pipeline,
    }

    fn pactl(args: &[&str]) -> Option<String> {
        crate::subprocess::stdout("pactl", args, std::time::Duration::from_secs(5)).ok()
    }

    impl Speakers {
        /// None without a sound server (a build machine).
        fn playing_a_tone() -> Option<Self> {
            let name = format!("biglace_test_{}", std::process::id());
            let module = pactl(&["load-module", "module-null-sink", &format!("sink_name={name}")])?.trim().to_owned();
            let tone = crate::pipeline::parse(&format!("audiotestsrc is-live=true freq=440 volume=0.3 ! pulsesink device={name}")).unwrap();
            let speakers = Self { name, module, tone };
            crate::pipeline::play(&speakers.tone).unwrap();
            Some(speakers)
        }

        fn monitor(&self) -> String {
            format!("{}.monitor", self.name)
        }
    }

    impl Drop for Speakers {
        fn drop(&mut self) {
            let _ = self.tone.set_state(gst::State::Null);
            let _ = pactl(&["unload-module", &self.module]);
        }
    }

    fn stream_to_a_file(mixing: Mixing) {
        let dir = std::env::temp_dir().join(format!("biglace-broadcast-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let _remove = std::mem::DropGuard::new(dir.clone(), |dir| drop(std::fs::remove_dir_all(dir)));
        let out = dir.join("live.flv");
        let Some(speakers) = Speakers::playing_a_tone() else { return };
        let screens = Screens::default();
        let started = Broadcast::start(mixing, Quality::default(), "filesink name=sink", &speakers.monitor(), "", screens.clone(), |sink| {
            sink.set_property("location", &out);
            run_clock_at(sink, 1040);
        });
        let live = started.unwrap();
        live.show_room();
        let tiles = live_picture::arrange(1, None);
        live.show(Scene::new(
            vec![live_picture::Tile { ip: "a".into(), rect: tiles[0], camera: false, me: false, pip: (0.0, 0.0), upright: false }],
            gst::glib::Bytes::from_static(&[]),
            gst::glib::Bytes::from_static(&[]),
        ));
        for i in 0..60u32 {
            let shade = (i * 4) as u8;
            let picture = live_picture::Picture { width: 320, height: 180, stride: 320 * 4, data: gst::glib::Bytes::from_owned(vec![shade; 320 * 180 * 4]) };
            screens.lock().unwrap().insert("a".into(), picture);
            std::thread::sleep(std::time::Duration::from_millis(33));
        }
        assert_eq!(live.failure(), None, "{mixing:?}");
        assert!(!live.upload_behind(), "{mixing:?}: a file takes everything");
        // The capture-clock fault shows on some machines only, so the clock
        // is asserted as well.
        let clock = live.pipeline.clock().map(|clock| clock.type_().name().to_owned());
        assert_eq!(clock.as_deref(), Some("GstSystemClock"), "the stream's clock");
        drop(live);
        let flv = std::fs::read(&out).unwrap();
        let shades = frame_shades(&out);
        let (level, seconds, steps) = sound_level(&out, 1000..u32::MAX);
        // FLV header: "FLV", version 1, flags 0x05 (audio and video).
        assert_eq!(&flv[..5], b"FLV\x01\x05");
        // Two seconds at 30 a second, the picture changing every frame; a
        // frozen picture repeats one shade.
        let mut distinct = shades.clone();
        distinct.dedup();
        assert!(shades.len() >= 50, "{mixing:?}: {} frames in two seconds", shades.len());
        assert!(distinct.len() >= 30, "{mixing:?}: {} changes in {} frames", distinct.len(), shades.len());
        // The tone, whole: the stream's second second, at the tone's level.
        assert!(seconds >= 0.5, "{seconds:.2} s of sound after the first second");
        assert!((level + 13.5).abs() < 3.0, "speakers' tone at {level:.1} dBFS on the stream");
        // An AAC frame is 1024 samples, 23.2 ms at 44.1 kHz: FLV's whole
        // milliseconds step by 23 or 24, never back or in a jump.
        assert!(steps.iter().all(|step| (23..=24).contains(step)), "sound frames stepping {steps:?} ms");
    }
}
