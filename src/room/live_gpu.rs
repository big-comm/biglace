//! The live picture put together on the GPU: each layer and each person's
//! picture goes up to the card once per change, VA-API scales and blends them
//! there, and the encoder takes the result without it coming back.

use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

use anyhow::Context as _;
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;
use gstreamer_video as gst_video;
use gtk4::glib::Bytes;

use super::live_picture::{self, Picture, Rect, Scene, Shown};

/// The mixer and the picture it makes, `width` by `height` at `fps`.
/// `force-live`: it keeps the stream's rate while no picture changes.
pub fn mixer_desc(width: i32, height: i32, fps: u32) -> String {
    format!(
        "vacompositor name=video force-live=true \
         ! video/x-raw(memory:VAMemory),format=NV12,width={width},height={height},framerate={fps}/1,pixel-aspect-ratio=1/1,colorimetry=bt709"
    )
}

#[derive(Clone, PartialEq, Eq, Hash)]
enum Layer {
    Black,
    Under,
    Person(Shown),
    Over,
}

/// A layer at one size: an upload keeps the size of its first picture.
type Key = (Layer, i32, i32);

/// Frames a source stays while its layer is up at another size, which takes a
/// moment to come up over it. A layer that is gone leaves at once.
const KEPT_FRAMES: u32 = 6;

/// One picture's way into the mixer.
struct Source {
    input: gst_app::AppSrc,
    elements: [gst::Element; 3],
    pad: gst::Pad,
    /// Up on the card; held, so another picture never has its address.
    up: Option<(Picture, Rect)>,
    place: Option<(Rect, u32)>,
    /// Frames since it last had a picture.
    idle: u32,
}

/// Under everything until the room is drawn.
const BLACK_SIDE: i32 = 16;
static BLACK: [u8; (BLACK_SIDE * BLACK_SIDE * 4) as usize] = [0; (BLACK_SIDE * BLACK_SIDE * 4) as usize];

pub struct Mixer {
    pipeline: gst::Pipeline,
    mixer: gst::Element,
    width: i32,
    height: i32,
    sources: HashMap<Key, Source>,
}

impl Mixer {
    /// Feeds the mixer of `pipeline`, which `mixer_desc` described with the
    /// same size and which has not started: a mixer needs an input to start.
    pub fn new(pipeline: &gst::Pipeline, width: i32, height: i32) -> anyhow::Result<Self> {
        let mixer = crate::pipeline::element(pipeline, "video")?;
        let mut new = Self { pipeline: pipeline.clone(), mixer, width, height, sources: HashMap::new() };
        let under = new.add_source()?;
        new.sources.insert((Layer::Black, BLACK_SIDE, BLACK_SIDE), under);
        Ok(new)
    }

    /// `scene` with each person's newest pictures, from the next frame on.
    pub fn draw(&mut self, scene: &Scene, screens: &HashMap<String, Picture>) -> anyhow::Result<()> {
        let whole = |picture: &Picture| Rect { width: picture.width as i32, height: picture.height as i32, ..Rect::default() };
        let (under, over) = scene.layers();
        // Black is a layer of its own, so the room leaves at once.
        let black = || Picture { width: BLACK_SIDE as u32, height: BLACK_SIDE as u32, stride: BLACK_SIDE as usize * 4, data: Bytes::from_static(&BLACK) };
        let (lowest, under) = under.map_or_else(|| (Layer::Black, black()), |under| (Layer::Under, under));
        let mut layers = vec![(lowest, whole(&under), live_picture::CANVAS, under)];
        layers.extend(scene.placed(screens).into_iter().map(|p| (Layer::Person(p.what), p.from, p.to, p.picture)));
        layers.extend(over.map(|over| (Layer::Over, whole(&over), live_picture::CANVAS, over)));

        for source in self.sources.values_mut() {
            source.idle += 1;
        }
        for (depth, (layer, from, to, picture)) in (0u32..).zip(layers) {
            // The mixer takes nothing smaller.
            if from.width < 16 || from.height < 16 {
                continue;
            }
            let to = self.scaled(to);
            let key = (layer, from.width, from.height);
            if !self.sources.contains_key(&key) {
                let source = self.add_source()?;
                self.sources.insert(key.clone(), source);
            }
            if let Some(source) = self.sources.get_mut(&key) {
                source.idle = 0;
                source.place(to, depth);
                source.show(picture, from)?;
            }
        }
        let up: HashSet<Layer> = self.sources.iter().filter(|(_, source)| source.idle == 0).map(|(key, _)| key.0.clone()).collect();
        let gone = |key: &Key, source: &Source| source.idle > KEPT_FRAMES || source.idle > 0 && !up.contains(&key.0);
        let gone: Vec<Key> = self.sources.iter().filter(|(key, source)| gone(key, source)).map(|(key, _)| key.clone()).collect();
        for key in gone {
            if let Some(source) = self.sources.remove(&key) {
                crate::pipeline::unplug(&self.pipeline, &self.mixer, &source.pad, &source.elements)?;
            }
        }
        Ok(())
    }

    /// `place` on the canvas, on a picture of our size.
    fn scaled(&self, place: Rect) -> Rect {
        let across = |x: i32| x * self.width / live_picture::WIDTH;
        let down = |y: i32| y * self.height / live_picture::HEIGHT;
        let (x, y) = (across(place.x), down(place.y));
        Rect { x, y, width: across(place.x + place.width) - x, height: down(place.y + place.height) - y }
    }

    /// Pictures stay RGBA until the mixer's output: Intel's driver reads a
    /// small NV12 one (a camera's) as standard definition, its colors off.
    fn add_source(&self) -> anyhow::Result<Source> {
        let input = gst_app::AppSrc::builder().format(gst::Format::Time).is_live(true).do_timestamp(true).build();
        input.set_property("max-buffers", 1u64);
        input.set_property_from_str("leaky-type", "downstream");
        let upload = gst::ElementFactory::make("vapostproc").build()?;
        let caps = gst::Caps::builder("video/x-raw").features(["memory:VAMemory"]).field("format", "RGBA").build();
        let on_card = gst::ElementFactory::make("capsfilter").property("caps", caps).build()?;
        let elements = [input.clone().upcast(), upload, on_card];
        self.pipeline.add_many(&elements)?;
        gst::Element::link_many(&elements)?;
        let pad = self.mixer.request_pad_simple("sink_%u").context("the mixer takes no more pictures")?;
        elements[2].static_pad("src").context("no output on the upload")?.link(&pad)?;
        for element in elements.iter().rev() {
            element.sync_state_with_parent()?;
        }
        Ok(Source { input, elements, pad, up: None, place: None, idle: 0 })
    }
}

impl Source {
    fn place(&mut self, to: Rect, depth: u32) {
        if self.place == Some((to, depth)) {
            return;
        }
        self.pad.set_property("xpos", to.x);
        self.pad.set_property("ypos", to.y);
        self.pad.set_property("width", to.width);
        self.pad.set_property("height", to.height);
        self.pad.set_property("zorder", depth);
        self.place = Some((to, depth));
    }

    /// Sends `from` of `picture` up, unless it already is.
    fn show(&mut self, picture: Picture, from: Rect) -> anyhow::Result<()> {
        if self.up.as_ref().is_some_and(|(up, part)| up.data.as_ptr() == picture.data.as_ptr() && *part == from) {
            return Ok(());
        }
        let (width, height) = (from.width as u32, from.height as u32);
        let first = from.y as usize * picture.stride + from.x as usize * 4;
        let mut buffer = gst::Buffer::from_slice(picture.data.clone());
        let writable = buffer.get_mut().context("a new buffer is ours")?;
        let flags = gst_video::VideoFrameFlags::empty();
        gst_video::VideoMeta::add_full(writable, flags, live_picture::FORMAT, width, height, &[first], &[i32::try_from(picture.stride)?])?;
        let caps = gst_video::VideoCapsBuilder::new()
            .format(live_picture::FORMAT)
            .width(from.width)
            .height(from.height)
            .framerate(gst::Fraction::new(0, 1))
            .build();
        self.input.push_sample(&gst::Sample::builder().buffer(&buffer).caps(&caps).build())?;
        self.up = Some((picture, from));
        Ok(())
    }
}

/// Whether this card puts the live picture together and `encoder` (a launch
/// description taking the mixer's output) encodes it. A driver can offer both
/// and still blend or color wrongly, so a known scene is looked at, once.
pub fn works(encoder: &str) -> bool {
    static WORKS: OnceLock<bool> = OnceLock::new();
    if let Some(works) = WORKS.get() {
        return *works;
    }
    match test_scene_right(encoder) {
        Ok(works) => *WORKS.get_or_init(|| works),
        // Perhaps only busy: looked at again the next time.
        Err(e) => {
            crate::tailscale::dbg(&format!("live: not mixing on the GPU: {e:#}"));
            false
        }
    }
}

/// Half-transparent black over the right half of a brown canvas.
fn test_scene_right(encoder: &str) -> anyhow::Result<bool> {
    // Full HD: Intel's driver colors a smaller picture as standard definition.
    let (width, height) = (live_picture::WIDTH, live_picture::HEIGHT);
    let pipeline = crate::pipeline::parse(&format!(
        "{} ! tee name=both ! queue ! vapostproc ! video/x-raw,format=NV12 ! appsink name=seen sync=false max-buffers=1 drop=true \
         both. ! queue ! {encoder} ! appsink name=coded sync=false max-buffers=1 drop=true",
        mixer_desc(width, height, 30)
    ))?;
    let seen: gst_app::AppSink = crate::pipeline::element(&pipeline, "seen")?;
    let coded: gst_app::AppSink = crate::pipeline::element(&pipeline, "coded")?;
    let mut mixer = Mixer::new(&pipeline, width, height)?;
    crate::pipeline::play(&pipeline)?;
    let pipeline = std::mem::DropGuard::new(pipeline, |pipeline| {
        let _ = pipeline.set_state(gst::State::Null);
    });
    let pixels = (live_picture::WIDTH * live_picture::HEIGHT) as usize;
    let half = live_picture::WIDTH as usize / 2;
    let over = [[0u8; 4].repeat(half), [0, 0, 0, 128].repeat(half)].concat().repeat(live_picture::HEIGHT as usize);
    let scene = Scene::new(Vec::new(), Bytes::from_owned([200u8, 100, 50, 255].repeat(pixels)), Bytes::from_owned(over));
    // The layers go up on their own threads: the first frames may lack one.
    for _ in 0..60 {
        mixer.draw(&scene, &HashMap::new())?;
        let Some(sample) = seen.try_pull_sample(gst::ClockTime::from_seconds(1)) else {
            let error = crate::pipeline::error(&pipeline, gst::ClockTime::ZERO);
            anyhow::bail!("{}", error.map_or_else(|| "no picture in time".to_owned(), |e| e.to_string()))
        };
        let info = gst_video::VideoInfo::from_caps(sample.caps().context("no caps")?)?;
        let frame = gst_video::VideoFrameRef::from_buffer_ref_readable(sample.buffer().context("no buffer")?, &info)?;
        let (light, color) = (frame.plane_data(0)?, frame.plane_data(1)?);
        let (row, color_row) = (info.stride()[0] as usize, info.stride()[1] as usize);
        let at = |x: usize| (light[540 * row + x], color[270 * color_row + x], color[270 * color_row + x + 1]);
        if test_colors_right(at(480), at(1440)) {
            return Ok(coded.try_pull_sample(gst::ClockTime::from_seconds(1)).is_some());
        }
    }
    crate::tailscale::dbg("live: the GPU mixes the wrong colors");
    Ok(false)
}

/// `(200, 100, 50)` in BT.709's video range is `(117, 96, 174)`; under black
/// at 128/255 its light goes down to 66 and its color halfway to gray.
fn test_colors_right(plain: (u8, u8, u8), darkened: (u8, u8, u8)) -> bool {
    let near = |a: (u8, u8, u8), b: (u8, u8, u8)| a.0.abs_diff(b.0) <= 4 && a.1.abs_diff(b.1) <= 4 && a.2.abs_diff(b.2) <= 4;
    near(plain, (117, 96, 174)) && near(darkened, (66, 112, 151))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::room::live_picture::{arrange, Painter, Tile, FORMAT};

    /// The brightness every 40 canvas pixels, in a picture `width` wide.
    fn brightness(width: i32, at: impl Fn(usize, usize) -> f64) -> Vec<f64> {
        let scale = f64::from(width) / f64::from(live_picture::WIDTH);
        let spots = |side: i32| (20..side).step_by(40).map(move |v| (f64::from(v) * scale) as usize);
        spots(live_picture::HEIGHT).flat_map(|y| spots(live_picture::WIDTH).map(move |x| (x, y))).map(|(x, y)| at(x, y)).collect()
    }

    /// The GPU's picture of a room is the CPU's, at the canvas's size and
    /// scaled up: two screens (one letterboxed), the background and a layer
    /// over them; then a camera with its top and bottom cut; then all of them.
    #[test]
    fn gpu_matches_the_cpu() {
        let _turn = crate::remote::heavy_test();
        if !crate::room::broadcast::offers_more() {
            eprintln!("skipped: no graphics card here that mixes the live picture");
            return;
        }
        let gradient = |width: u32, height: u32| {
            let data: Vec<u8> = (0..height).flat_map(|y| (0..width).flat_map(move |x| [(x * 255 / width) as u8, (y * 255 / height) as u8, 90, 255])).collect();
            Picture { width, height, stride: width as usize * 4, data: Bytes::from_owned(data) }
        };
        let screens = HashMap::from([("a".to_string(), gradient(1280, 720)), ("b".to_string(), gradient(700, 700))]);
        let camera = gradient(640, 480);
        crate::room::camera::preview_picture("cam", camera.width, camera.height, camera.data);
        let _forget = std::mem::DropGuard::new((), |()| crate::room::camera::forget("cam"));
        let pixels = (live_picture::WIDTH * live_picture::HEIGHT) as usize;
        let over: Vec<u8> = (0..pixels).flat_map(|i| if i / live_picture::WIDTH as usize % 400 < 80 { [255, 255, 255, 100] } else { [0; 4] }).collect();
        let over = Bytes::from_owned(over);
        // Stripes a smaller copy of the layer would blur away.
        let under: Vec<u8> = (0..pixels).flat_map(|i| if i % live_picture::WIDTH as usize % 80 < 40 { [40, 40, 60, 255] } else { [200, 200, 180, 255] }).collect();
        let under = Bytes::from_owned(under);
        let scene = |people: &[&str]| {
            let tiles = people.iter().zip(arrange(people.len(), None));
            let tiles = tiles.map(|(ip, rect)| Tile { ip: (*ip).into(), rect, camera: *ip == "cam", me: false, pip: (0.0, 0.0), upright: false }).collect();
            Scene::new(tiles, under.clone(), over.clone())
        };
        for (width, height) in [(1920, 1080), (3840, 2160)] {
            let desc = format!("{} ! vapostproc ! video/x-raw,format=NV12 ! appsink name=seen sync=false max-buffers=1 drop=true", mixer_desc(width, height, 30));
            let pipeline = crate::pipeline::parse(&desc).unwrap();
            let seen: gst_app::AppSink = crate::pipeline::element(&pipeline, "seen").unwrap();
            let mut mixer = Mixer::new(&pipeline, width, height).unwrap();
            crate::pipeline::play(&pipeline).unwrap();
            // As a stream starts: every layer then changes its size.
            mixer.draw(&Scene::empty(), &HashMap::new()).unwrap();
            assert!(seen.try_pull_sample(gst::ClockTime::from_seconds(2)).is_some(), "no picture of the empty room");
            for people in [&["a", "b"][..], &["cam"], &["b", "cam", "a", "x"]] {
                let scene = scene(people);
                let painted = Painter::default().paint(&scene, &screens).unwrap();
                let info = gst_video::VideoInfo::builder(FORMAT, 1920, 1080).build().unwrap();
                let frame = gst_video::VideoFrameRef::from_buffer_ref_readable(&painted, &info).unwrap();
                let rgba = frame.plane_data(0).unwrap();
                // BT.709's light, in video range.
                let cpu = brightness(1920, |x, y| {
                    let p = &rgba[(y * 1920 + x) * 4..][..3];
                    16.0 + (0.2126 * f64::from(p[0]) + 0.7152 * f64::from(p[1]) + 0.0722 * f64::from(p[2])) * 219.0 / 255.0
                });
                let mut off = f64::INFINITY;
                for _ in 0..90 {
                    mixer.draw(&scene, &screens).unwrap();
                    let Some(sample) = seen.try_pull_sample(gst::ClockTime::from_seconds(2)) else { break };
                    let info = gst_video::VideoInfo::from_caps(sample.caps().unwrap()).unwrap();
                    let frame = gst_video::VideoFrameRef::from_buffer_ref_readable(sample.buffer().unwrap(), &info).unwrap();
                    let (light, row) = (frame.plane_data(0).unwrap(), info.stride()[0] as usize);
                    let gpu = brightness(width, |x, y| f64::from(light[y * row + x]));
                    assert_eq!(gpu.len(), cpu.len());
                    off = gpu.iter().zip(&cpu).map(|(a, b)| (a - b).abs()).sum::<f64>() / cpu.len() as f64;
                    if off < 1.5 {
                        break;
                    }
                }
                assert!(off < 1.5, "{people:?} at {width}x{height}: {off:.1} of 219 away on average");
            }
            assert_eq!(crate::pipeline::error(&pipeline, gst::ClockTime::ZERO).map(|e| e.to_string()), None);
            let _ = pipeline.set_state(gst::State::Null);
        }
    }
}
