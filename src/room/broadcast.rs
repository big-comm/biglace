//! The room, live on YouTube: pictures of the stage as this window shows
//! it, with what plays on this computer (the room's voices among it) and
//! our microphone, encoded once and sent over RTMP.

use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;

/// YouTube's ingest; the stream key completes it.
pub const YOUTUBE_INGEST: &str = "rtmp://a.rtmp.youtube.com/live2";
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
    format!(
        "appsrc name=video is-live=true format=time do-timestamp=true \
           caps=video/x-raw,format=BGRA,framerate={FRAME_RATE}/1 \
         ! videoconvert ! videoscale add-borders=true \
         ! video/x-raw,width={WIDTH},height={HEIGHT},pixel-aspect-ratio=1/1 \
         ! queue max-size-buffers=2 leaky=downstream \
         ! x264enc tune=zerolatency speed-preset=veryfast bitrate={VIDEO_KBPS} key-int-max={} \
         ! video/x-h264,profile=main ! h264parse ! queue ! mux. \
         pulsesrc device=@DEFAULT_MONITOR@ ! {audio} ! mix. \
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
}

impl Drop for Broadcast {
    fn drop(&mut self) {
        let _ = self.video.end_of_stream();
        let _ = self.pipeline.set_state(gst::State::Null);
    }
}

impl Broadcast {
    /// Go live on YouTube with `stream_key`.
    pub fn youtube(stream_key: &str) -> Result<Self, String> {
        Self::start(&format!("rtmp2sink location={YOUTUBE_INGEST}/{stream_key}"))
    }

    fn start(sink: &str) -> Result<Self, String> {
        gst::init().map_err(|e| e.to_string())?;
        let pipeline = crate::pipeline::parse(&pipeline_desc(sink)).map_err(|e| e.to_string())?;
        let video: gst_app::AppSrc = crate::pipeline::element(&pipeline, "video").map_err(|e| e.to_string())?;
        let mic = crate::pipeline::element(&pipeline, "mic").map_err(|e| e.to_string())?;
        crate::pipeline::play(&pipeline).map_err(|e| e.to_string())?;
        Ok(Self { pipeline, video, mic })
    }

    /// One picture of the stage: BGRA rows of `stride` bytes.
    pub fn push(&self, width: u32, height: u32, stride: usize, data: gst::glib::Bytes) {
        let info = gstreamer_video::VideoInfo::builder(gstreamer_video::VideoFormat::Bgra, width, height)
            .fps(gst::Fraction::new(FRAME_RATE as i32, 1))
            .stride(&[stride as i32])
            .build();
        if let Ok(caps) = info.and_then(|i| i.to_caps()) {
            if self.video.caps().as_ref() != Some(&caps) {
                self.video.set_caps(Some(&caps));
            }
        }
        let _ = self.video.push_buffer(gst::Buffer::from_slice(data));
    }

    /// Our microphone goes silent on the stream while muted in the room.
    pub fn set_mic_muted(&self, muted: bool) {
        self.mic.set_property("mute", muted);
    }

    /// Why the stream failed, once it has (a refused key, a dropped link).
    pub fn failure(&self) -> Option<String> {
        let bus = self.pipeline.bus()?;
        while let Some(msg) = bus.pop() {
            if let gst::MessageView::Error(e) = msg.view() {
                return Some(e.error().to_string());
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
        let started = Broadcast::start(&format!("filesink location={}", out.display()));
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
