//! The room, live on YouTube: pictures of the stage as this window shows
//! it, with what plays on this computer (the room's voices among it) and
//! our microphone, encoded once and sent over RTMPS.

use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;

/// YouTube's TLS ingest; the stream key completes it.
const YOUTUBE_INGEST: &str = "rtmps://a.rtmps.youtube.com:443/live2";
/// Pictures pushed per second; YouTube wants a steady rate.
pub const FRAME_RATE: u32 = 15;
const WIDTH: u32 = 1280;
const HEIGHT: u32 = 720;
/// YouTube's recommendation for 720p at this rate is 1.5 to 4 Mbit/s.
const VIDEO_KBPS: u32 = 2500;

/// `sink` after the stage's pictures (BGRA from `appsrc name=video`) and the
/// computer's sound mixed with the microphone, muxed as FLV.
fn pipeline_desc(sink: &str) -> String {
    let audio = "audioconvert ! audioresample ! audio/x-raw,rate=48000,channels=2";
    // The speakers, which play the room's voices and, looped back, the
    // shared sound: while it is shared the default output is the share.
    let speakers = super::share_audio::real_sink().map_or_else(|| "@DEFAULT_MONITOR@".to_owned(), |s| format!("{s}.monitor"));
    format!(
        "appsrc name=video is-live=true format=time do-timestamp=true \
           caps=video/x-raw,format=BGRA,framerate={FRAME_RATE}/1 \
         ! videoconvert ! videoscale add-borders=true \
         ! video/x-raw,width={WIDTH},height={HEIGHT},pixel-aspect-ratio=1/1 \
         ! queue max-size-buffers=2 leaky=downstream \
         ! x264enc tune=zerolatency speed-preset=veryfast bitrate={VIDEO_KBPS} key-int-max={} \
         ! video/x-h264,profile=main ! h264parse ! queue ! mux. \
         pulsesrc device=\"{speakers}\" ! {audio} ! mix. \
         pulsesrc ! {audio} ! volume name=mic ! mix. \
         audiomixer name=mix ! audioconvert ! avenc_aac bitrate=128000 ! aacparse ! queue ! mux. \
         flvmux name=mux streamable=true ! {sink}",
        FRAME_RATE * 2
    )
}

/// A live broadcast; dropping it ends the stream.
pub struct Broadcast {
    pipeline: gst::Pipeline,
    video: gst_app::AppSrc,
    mic: gst::Element,
    sink: gst::Element,
    /// Cut out of every error this reports, since GStreamer's errors name the location.
    secret: String,
}

impl Drop for Broadcast {
    fn drop(&mut self) {
        let _ = self.pipeline.set_state(gst::State::Null);
    }
}

impl Broadcast {
    /// Go live on YouTube with `stream_key`. The key is set as a property,
    /// never parsed as part of the pipeline.
    pub fn youtube(stream_key: &str) -> Result<Self, String> {
        let secret = stream_key.trim();
        Self::start("rtmp2sink name=sink", secret, |sink| {
            sink.set_property("location", format!("{YOUTUBE_INGEST}/{secret}"));
        })
        .map_err(|e| redact(&e, secret))
    }

    fn start(sink: &str, secret: &str, set_up: impl FnOnce(&gst::Element)) -> Result<Self, String> {
        gst::init().map_err(|e| e.to_string())?;
        let pipeline = crate::pipeline::parse(&pipeline_desc(sink)).map_err(|e| e.to_string())?;
        let video: gst_app::AppSrc = crate::pipeline::element(&pipeline, "video").map_err(|e| e.to_string())?;
        let mic = crate::pipeline::element(&pipeline, "mic").map_err(|e| e.to_string())?;
        let sink = crate::pipeline::element(&pipeline, "sink").map_err(|e| e.to_string())?;
        set_up(&sink);
        crate::pipeline::play(&pipeline).map_err(|e| e.to_string())?;
        Ok(Self { pipeline, video, mic, sink, secret: secret.to_string() })
    }

    /// One picture of the stage: BGRA rows of `stride` bytes.
    pub fn push(&self, width: u32, height: u32, stride: usize, data: gst::glib::Bytes) {
        let format = gstreamer_video::VideoFormat::Bgra;
        let info = gstreamer_video::VideoInfo::builder(format, width, height)
            .fps(gst::Fraction::new(FRAME_RATE as i32, 1))
            .build();
        if let Ok(caps) = info.and_then(|i| i.to_caps()) {
            if self.video.caps().as_ref() != Some(&caps) {
                self.video.set_caps(Some(&caps));
            }
        }
        // Caps carry no stride: padded rows are described on the buffer.
        let mut buffer = gst::Buffer::from_slice(data);
        let Some(meta_target) = buffer.get_mut() else { return };
        let described = gstreamer_video::VideoMeta::add_full(
            meta_target,
            gstreamer_video::VideoFrameFlags::empty(),
            format,
            width,
            height,
            &[0],
            &[stride as i32],
        );
        if described.is_ok() {
            let _ = self.video.push_buffer(buffer);
        }
    }

    /// Our microphone goes silent on the stream while muted in the room.
    pub fn set_mic_muted(&self, muted: bool) {
        self.mic.set_property("mute", muted);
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

    /// A few seconds of stage pictures and sound come out as an FLV file
    /// with both an H.264 and an AAC stream (what YouTube's ingest takes).
    #[test]
    fn stage_and_sound_make_an_flv() {
        let _turn = crate::remote::heavy_test();
        if gst::init().is_err()
            || ["x264enc", "avenc_aac", "flvmux", "pulsesrc"].iter().any(|e| gst::ElementFactory::find(e).is_none())
        {
            return;
        }
        let dir = std::env::temp_dir().join(format!("biglace-broadcast-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let out = dir.join("live.flv");
        let started = Broadcast::start("filesink name=sink", "", |sink| sink.set_property("location", &out));
        // No sound server here (a build machine): nothing to prove.
        let Ok(live) = started else { return };
        for i in 0..(FRAME_RATE * 2) {
            let shade = (i * 8) as u8;
            live.push(320, 180, 320 * 4, gst::glib::Bytes::from_owned(vec![shade; 320 * 180 * 4]));
            std::thread::sleep(std::time::Duration::from_millis(u64::from(1000 / FRAME_RATE)));
        }
        assert_eq!(live.failure(), None);
        drop(live);
        let flv = std::fs::read(&out).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        // FLV header: "FLV", version 1, flags 0x05 (audio and video).
        assert_eq!(&flv[..5], b"FLV\x01\x05");
        assert!(flv.len() > 10_000, "only {} bytes", flv.len());
    }
}
