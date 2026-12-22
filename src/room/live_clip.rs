//! A video on the stream, in the room's place: the opening, the intermission
//! or the ending. It plays in a pipeline of its own, so a file that cannot be
//! read never ends the stream.

use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};

use anyhow::Context as _;
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;
use gstreamer_video as gst_video;
use gtk4::glib;
use serde::{Deserialize, Serialize};

use super::live_picture::{self, Picture, Scene};

/// The videos picked for the stream, by path.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Videos {
    pub opening: Option<String>,
    /// The opening starts over until the person shows the room, for a
    /// "starting soon" screen; or it plays once and the room follows.
    pub repeat_opening: bool,
    pub intermission: Option<String>,
    pub ending: Option<String>,
}

impl Default for Videos {
    fn default() -> Self {
        Self { opening: None, repeat_opening: true, intermission: None, ending: None }
    }
}

/// How a video on the stream is doing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Playing {
    Yes,
    Ended,
    Failed,
}

/// The picture of the video now on, once there is one.
pub type Newest = Arc<Mutex<Option<Picture>>>;

/// How long a file may take to show its first picture when it is picked.
const FIRST_PICTURE: gst::ClockTime = gst::ClockTime::from_seconds(10);

/// Frames of the stream before a video's first one, for it to load.
const LOADING_FRAMES: u64 = 10;

/// How long until the next multiple of `period` on `stream`'s time.
pub fn to_next(stream: &gst::Pipeline, period: gst::ClockTime) -> gst::ClockTime {
    let now = stream.current_running_time().unwrap_or_default();
    period - now % period
}

/// A player of `path` handing its pictures, no larger than `largest`, to the
/// first sink and its sound, as the stream mixes it, to the second.
fn player(path: &Path, (width, height): (i32, i32)) -> anyhow::Result<(gst::Pipeline, gst_app::AppSink, gst_app::AppSink)> {
    let player = crate::pipeline::parse("playbin3 flags=video+audio+deinterlace")?;
    player.set_property("uri", glib::filename_to_uri(path, None)?);
    let pictures = gst::Caps::builder("video/x-raw")
        .field("format", live_picture::FORMAT.to_str())
        .field("width", gst::IntRange::new(1, width))
        .field("height", gst::IntRange::new(1, height))
        .field("pixel-aspect-ratio", gst::Fraction::new(1, 1))
        .build();
    let sound = gst::Caps::builder("audio/x-raw")
        .field("format", "S16LE")
        .field("layout", "interleaved")
        .field("rate", 44_100)
        .field("channels", 2)
        .build();
    let pictures = gst_app::AppSink::builder().caps(&pictures).max_buffers(2).build();
    let sound = gst_app::AppSink::builder().caps(&sound).max_buffers(8).build();
    player.set_property("video-sink", &pictures);
    player.set_property("audio-sink", &sound);
    Ok((player, pictures, sound))
}

/// Whether `path` is a video that plays here, tried up to its first picture.
pub fn plays(path: &Path) -> bool {
    let first = || {
        let (player, pictures, _) = player(path, (live_picture::WIDTH, live_picture::HEIGHT))?;
        let player = std::mem::DropGuard::new(player, |player| {
            let _ = player.set_state(gst::State::Null);
        });
        player.set_state(gst::State::Paused)?;
        // Every sink has its first buffer, the sound's alone in a file with no video.
        let ready = [gst::MessageType::AsyncDone, gst::MessageType::Error];
        let message = player.bus().and_then(|bus| bus.timed_pop_filtered(FIRST_PICTURE, &ready)).context("no picture in time")?;
        if let gst::MessageView::Error(e) = message.view() {
            return Err(e.error().into());
        }
        pictures.try_pull_preroll(gst::ClockTime::ZERO).context("no video in it")?;
        Ok(())
    };
    first().map_err(|e: anyhow::Error| crate::tailscale::dbg(&format!("live: {} does not play: {e:#}", path.display()))).is_ok()
}

/// A video on the stream; dropping it takes its sound out.
pub struct Clip {
    player: gst::Pipeline,
    newest: Newest,
    sound: Sound,
}

impl Clip {
    /// Play `path` over and over with `repeat`, its sound going into `mix`,
    /// an audio mixer of `stream`, which is playing at `fps`.
    pub fn play(stream: &gst::Pipeline, mix: &gst::Element, path: &Path, repeat: bool, largest: (i32, i32), fps: u32) -> anyhow::Result<Self> {
        let (player, pictures, sounds) = player(path, largest)?;
        // One clock for both, or they would drift apart.
        player.use_clock(stream.clock().as_ref());
        // And one beat, or pictures would double and drop: its first one with
        // a frame of the stream, once it had time to load.
        let now = stream.current_clock_time().context("the stream is not playing")?;
        let period = gst::ClockTime::SECOND / u64::from(fps);
        player.set_start_time(gst::ClockTime::NONE);
        player.set_base_time(now + to_next(stream, period) + period * LOADING_FRAMES);
        if repeat {
            let uri = glib::filename_to_uri(path, None)?;
            player.connect("about-to-finish", false, move |args| {
                args[0].get::<gst::Element>().ok()?.set_property("uri", &uri);
                None
            });
        }
        let newest = Newest::default();
        let shown = newest.clone();
        pictures.set_callbacks(
            gst_app::AppSinkCallbacks::builder()
                .new_sample(move |sink| {
                    let sample = sink.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                    if let Some(picture) = picture(&sample) {
                        *shown.lock().unwrap_or_else(PoisonError::into_inner) = Some(picture);
                    }
                    Ok(gst::FlowSuccess::Ok)
                })
                .build(),
        );
        let sound = Sound::new(stream, mix)?;
        let (input, from, to) = (sound.input.clone(), player.downgrade(), stream.downgrade());
        sounds.set_callbacks(
            gst_app::AppSinkCallbacks::builder()
                .new_sample(move |sink| {
                    let sample = sink.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                    let (Some(from), Some(to)) = (from.upgrade(), to.upgrade()) else { return Err(gst::FlowError::Eos) };
                    if let Some(sample) = moved(&sample, &from, &to) {
                        input.push_sample(&sample).map_err(|_| gst::FlowError::Eos)?;
                    }
                    Ok(gst::FlowSuccess::Ok)
                })
                .build(),
        );
        let clip = Self { player, newest, sound };
        crate::pipeline::play(&clip.player)?;
        Ok(clip)
    }

    /// What the stream shows of it: the whole picture, black around it.
    pub fn scene(&self) -> Scene {
        Scene::of_video(self.newest.clone())
    }

    /// Takes what the player said since the last call.
    pub fn playing(&self) -> Playing {
        let ends = [gst::MessageType::Eos, gst::MessageType::Error];
        match self.player.bus().and_then(|bus| bus.pop_filtered(&ends)) {
            None => Playing::Yes,
            Some(end) => match end.view() {
                gst::MessageView::Error(e) => {
                    crate::tailscale::dbg(&format!("live: the video stopped: {}", e.error()));
                    *self.newest.lock().unwrap_or_else(PoisonError::into_inner) = None;
                    Playing::Failed
                }
                _ => Playing::Ended,
            },
        }
    }
}

impl Drop for Clip {
    fn drop(&mut self) {
        // Its sound first: a push waiting in the mixer returns, and the player can stop.
        self.sound.end();
        // Its decoder can take a third of a second to stop, too long for the window.
        let player = self.player.clone();
        let _ = std::thread::Builder::new().name("biglace-video-end".into()).spawn(move || player.set_state(gst::State::Null));
    }
}

fn picture(sample: &gst::Sample) -> Option<Picture> {
    let info = gst_video::VideoInfo::from_caps(sample.caps()?).ok()?;
    let buffer = sample.buffer_owned()?;
    let (stride, first) = buffer.meta::<gst_video::VideoMeta>().map_or((info.stride()[0], 0), |meta| (meta.stride()[0], meta.offset()[0]));
    let data = glib::Bytes::from_owned(buffer.into_mapped_buffer_readable().ok()?);
    let data = if first == 0 { data } else { glib::Bytes::from_bytes(&data, first..data.len()) };
    Some(Picture { width: info.width(), height: info.height(), stride: usize::try_from(stride).ok()?, data })
}

/// `sample`, timed on `from`, as heard at the same moment on `to`.
fn moved(sample: &gst::Sample, from: &gst::Pipeline, to: &gst::Pipeline) -> Option<gst::Sample> {
    let segment = sample.segment()?.downcast_ref::<gst::ClockTime>()?;
    let mut buffer = sample.buffer_owned()?;
    let heard = segment.to_running_time(buffer.pts()?)? + from.base_time()?;
    buffer.make_mut().set_pts(heard.checked_sub(to.base_time()?)?);
    Some(gst::Sample::builder().buffer(&buffer).caps(&sample.caps_owned()?).build())
}

/// The way of the video's sound into the stream's mixer.
struct Sound {
    stream: gst::Pipeline,
    mix: gst::Element,
    input: gst_app::AppSrc,
    pad: gst::Pad,
}

impl Sound {
    fn new(stream: &gst::Pipeline, mix: &gst::Element) -> anyhow::Result<Self> {
        // Setting a lowest latency leaves the highest unlimited; the default
        // highest, zero, has the mixer wait for a silent video.
        let input = gst_app::AppSrc::builder().format(gst::Format::Time).is_live(true).min_latency(0).build();
        let pad = mix.request_pad_simple("sink_%u").context("the mixer takes no more sound")?;
        let sound = Self { stream: stream.clone(), mix: mix.clone(), input, pad };
        sound.start().inspect_err(|_| sound.end())?;
        Ok(sound)
    }

    fn start(&self) -> anyhow::Result<()> {
        self.stream.add(&self.input)?;
        self.input.static_pad("src").context("no output on the video's sound")?.link(&self.pad)?;
        self.input.sync_state_with_parent()?;
        Ok(())
    }

    fn end(&self) {
        let _ = crate::pipeline::unplug(&self.stream, &self.mix, &self.pad, &[self.input.clone().upcast()]);
    }
}
