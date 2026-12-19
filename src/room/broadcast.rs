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
/// YouTube's recommendation for 720p at 30 per second is 1.5 to 4 Mbit/s.
const VIDEO_KBPS: u32 = 3000;

/// `sink` after the live picture (`appsrc name=video`) and the computer's
/// sound mixed with the microphone, muxed as FLV.
fn pipeline_desc(sink: &str) -> String {
    let audio = "audioconvert ! audioresample ! audio/x-raw,rate=48000,channels=2";
    // The speakers, which play the room's voices and, looped back, the
    // shared sound: while it is shared the default output is the share.
    let speakers = super::share_audio::real_sink().map_or_else(|| "@DEFAULT_MONITOR@".to_owned(), |s| format!("{s}.monitor"));
    format!(
        "appsrc name=video is-live=true format=time do-timestamp=true \
           caps=video/x-raw,format={format},width={width},height={height},framerate={FRAME_RATE}/1,pixel-aspect-ratio=1/1 \
         ! queue max-size-buffers=2 leaky=downstream ! videoconvert \
         ! x264enc tune=zerolatency speed-preset=veryfast bitrate={VIDEO_KBPS} key-int-max={} \
         ! video/x-h264,profile=main ! h264parse ! queue ! mux. \
         pulsesrc device=\"{speakers}\" ! {audio} ! mix. \
         pulsesrc ! {audio} ! volume name=mic mute=true ! mix. \
         audiomixer name=mix ! audioconvert ! avenc_aac bitrate=128000 ! aacparse ! queue ! mux. \
         flvmux name=mux streamable=true ! {sink}",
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
        Self::start("rtmp2sink name=sink", secret, screens, |sink| {
            sink.set_property("location", format!("{YOUTUBE_INGEST}/{secret}"));
        })
        .map_err(|e| redact(&e, secret))
    }

    fn start(sink: &str, secret: &str, screens: Screens, set_up: impl FnOnce(&gst::Element)) -> Result<Self, String> {
        gst::init().map_err(|e| e.to_string())?;
        let pipeline = crate::pipeline::parse(&pipeline_desc(sink)).map_err(|e| e.to_string())?;
        let video: gst_app::AppSrc = crate::pipeline::element(&pipeline, "video").map_err(|e| e.to_string())?;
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

    /// A few seconds of stage pictures and sound come out as an FLV file
    /// with both an H.264 and an AAC stream (what YouTube's ingest takes),
    /// at the stream's rate and with every change of the picture in it.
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
        let out = dir.join("live.flv");
        let screens = Screens::default();
        let started = Broadcast::start("filesink name=sink", "", screens.clone(), |sink| sink.set_property("location", &out));
        // No sound server here (a build machine): nothing to prove.
        let Ok(live) = started else { return };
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
        drop(live);
        let flv = std::fs::read(&out).unwrap();
        let shades = frame_shades(&out);
        std::fs::remove_dir_all(&dir).unwrap();
        // FLV header: "FLV", version 1, flags 0x05 (audio and video).
        assert_eq!(&flv[..5], b"FLV\x01\x05");
        // Two seconds at 30 a second, the picture changing every frame; a
        // frozen picture repeats one shade.
        let mut distinct = shades.clone();
        distinct.dedup();
        assert!(shades.len() >= 50, "{} frames in two seconds", shades.len());
        assert!(distinct.len() >= 30, "{} changes in {} frames", distinct.len(), shades.len());
    }
}
