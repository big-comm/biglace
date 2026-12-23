//! Cameras in a voice room: ours is captured once and encoded in layers
//! (sizes, see `LAYERS`), each only while someone takes it; every peer gets
//! the layer its tile and its connection allow, as RTP in datagrams (see
//! `datagram` and `resend`), or the first layer as whole pictures over the
//! room's connection; theirs are decoded here. The window reads the latest
//! picture of each person (`frame`) as it draws.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;

/// A layer's size and rate, for the log.
pub fn layer_name(layer: u8) -> String {
    let l = &LAYERS[usize::from(layer.min(LAYER_COUNT - 1))];
    format!("{}x{} up to {} fps", l.width, l.height, l.max_fps)
}

/// The bit rate (kbit/s) a layer is encoded at.
pub fn layer_kbps(layer: u8) -> u32 {
    LAYERS[usize::from(layer.min(LAYER_COUNT - 1))].kbps
}

/// One size our camera is encoded in, with its own RTP payload type.
struct Layer {
    width: u32,
    height: u32,
    kbps: u32,
    payload_type: u8,
    max_fps: u32,
}

/// The layers, smallest first; a layer is its index. The first is what
/// BigLace sent before layers, so older versions and the phone app keep it.
const LAYERS: [Layer; 3] = [
    Layer { width: 640, height: 360, kbps: 700, payload_type: 97, max_fps: 30 },
    Layer { width: 1280, height: 720, kbps: 2000, payload_type: 98, max_fps: 60 },
    Layer { width: 1920, height: 1080, kbps: 4000, payload_type: 99, max_fps: 60 },
];
pub const LAYER_COUNT: u8 = 3;
/// The most frames a second taken from the camera.
const MAX_FPS: u32 = 60;
/// The most when the person keeps the camera at 30 (a lighter computer and
/// connection).
const LIGHT_FPS: u32 = 30;
/// Tells one capture from the next, for an error that arrives late.
static NEXT_CAPTURE: AtomicU64 = AtomicU64::new(1);
/// Our own picture, as large as a big tile shows it.
const PREVIEW_WIDTH: i32 = 1280;
const PREVIEW_HEIGHT: i32 = 720;
const PREVIEW_FPS: u32 = 30;
/// RTP packets at most this long, so a sealed datagram fits the tailnet's
/// MTU (1280) with its IP and UDP headers.
pub const RTP_MTU: usize = 1150;
/// How long to wait for the camera to tell its size.
const SIZE_WAIT: std::time::Duration = std::time::Duration::from_secs(3);

/// The smallest layer that shows sharp in a picture `height` device pixels
/// tall (a tenth of upscaling passes), else the largest.
pub fn layer_for(height: u32) -> u8 {
    let mut layer = 0;
    while layer + 1 < LAYER_COUNT && LAYERS[usize::from(layer)].height * 11 / 10 < height {
        layer += 1;
    }
    layer
}

/// The layer an RTP packet belongs to, by its payload type.
pub fn layer_of_rtp(packet: &[u8]) -> Option<u8> {
    let payload_type = packet.get(1)? & 0x7f;
    let index = LAYERS.iter().position(|l| l.payload_type == payload_type)?;
    u8::try_from(index).ok()
}

/// Layers a camera `height` pixels tall fills without upscaling (at least
/// one). A processor encoding 1080p60 takes a whole core, so only a hardware
/// encoder offers the largest.
fn layers_for_source(height: u32, hardware: bool) -> u8 {
    let fitting = LAYERS.iter().filter(|l| l.height <= height).count();
    let most = if hardware { LAYER_COUNT } else { LAYER_COUNT - 1 };
    u8::try_from(fitting.max(1)).unwrap_or(LAYER_COUNT).min(most)
}

/// Whether scaling and encoding run on the GPU (VA-API), as the screen's
/// encoder test found it works here.
fn gpu() -> bool {
    use crate::remote::host::encoder::{usable, Encoder};
    usable().first() == Some(&Encoder::VaH264) && gst::ElementFactory::find("vapostproc").is_some()
}

/// Seconds between keyframes no one asked for: the phone app never asks,
/// it waits for the next one after a lost picture.
const KEYFRAME_BACKSTOP_SECONDS: u32 = 4;
/// The least time between keyframe requests, asked or honored (µs).
const KEYFRAME_EVERY_US: u64 = 1_000_000;

/// One decoded picture, RGBA rows of `stride` bytes.
#[derive(Clone)]
pub struct Frame {
    pub width: u32,
    pub height: u32,
    pub stride: usize,
    pub data: gtk4::glib::Bytes,
    /// Bumped on every new picture (the window redraws only then).
    pub serial: u64,
}

/// Latest picture per person (by tailnet address; ours under our own).
fn frames() -> &'static Mutex<HashMap<String, Frame>> {
    static F: OnceLock<Mutex<HashMap<String, Frame>>> = OnceLock::new();
    F.get_or_init(Default::default)
}

static SERIAL: AtomicU64 = AtomicU64::new(1);

/// The latest picture of the person at `ip`.
pub fn frame(ip: &str) -> Option<Frame> {
    frames().lock().ok()?.get(ip).cloned()
}

pub fn forget(ip: &str) {
    if let Ok(mut f) = frames().lock() {
        f.remove(ip);
    }
}

fn store(ip: &str, sample: &gst::Sample) {
    let Some(caps) = sample.caps() else { return };
    let Ok(info) = gstreamer_video::VideoInfo::from_caps(caps) else { return };
    let Some(buffer) = sample.buffer_owned() else { return };
    let Ok(mapped) = buffer.into_mapped_buffer_readable() else { return };
    let frame = Frame {
        width: info.width(),
        height: info.height(),
        stride: info.stride()[0] as usize,
        data: gtk4::glib::Bytes::from_owned(mapped),
        serial: SERIAL.fetch_add(1, Ordering::Relaxed),
    };
    if let Ok(mut f) = frames().lock() {
        f.insert(ip.to_string(), frame);
    }
    super::room_view_changed();
}

/// Development builds only (BIGLACE_PREVIEW=room): `ip`'s camera shows
/// the RGBA picture `data`.
#[cfg(any(debug_assertions, test))]
pub fn preview_picture(ip: &str, width: u32, height: u32, data: gtk4::glib::Bytes) {
    let frame = Frame { width, height, stride: width as usize * 4, data, serial: SERIAL.fetch_add(1, Ordering::Relaxed) };
    if let Ok(mut f) = frames().lock() {
        f.insert(ip.to_string(), frame);
    }
    super::room_view_changed();
}

/// Fewer pictures a second than this look slow: webcams give raw 1080p at 5
/// over USB 2.
const SMOOTH_FPS: f64 = 20.0;

/// A camera this computer has: (name for people, how to open it).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Device {
    pub name: String,
    /// What identifies it across restarts: its V4L2 device, or
    /// `pipewire:<node name>` for cameras that only exist in PipeWire
    /// (e.g. BigCam's processed camera).
    pub path: String,
    /// How it's opened: its PipeWire node name, when PipeWire manages it;
    /// outside Linux, the element that captures it.
    pub node: Option<String>,
    /// The size asked of it (see [`best_size`]).
    size: Option<String>,
}

/// The camera the person picked, by its path, while BigLace runs.
static PICK: Mutex<Option<String>> = Mutex::new(None);

/// A camera turned on without saying which is `path` from now on, while it is
/// connected (`None`: the first).
pub fn choose(path: Option<String>) {
    if let Ok(mut pick) = PICK.lock() {
        *pick = path;
    }
}

/// Whether a device offering `caps` is a camera for people: it captures (no
/// metadata node), and in color (no infrared camera for signing in by face).
fn shows_people(caps: &gst::CapsRef) -> bool {
    let gray = |format: &str| format.starts_with("GRAY");
    // The same formats again in the GPU's memory don't say their colors.
    let plain = caps.iter_with_features().filter(|(_, features)| features.contains(gst::CAPS_FEATURE_MEMORY_SYSTEM_MEMORY));
    plain.map(|(s, _)| s).any(|s| match s.name().as_str() {
        "image/jpeg" => true,
        "video/x-raw" => match (s.get::<&str>("format"), s.get::<gst::List>("format")) {
            (Ok(format), _) => !gray(format),
            (_, Ok(formats)) => formats.iter().any(|f| f.get::<&str>().is_ok_and(|f| !gray(f))),
            _ => true,
        },
        _ => false,
    })
}

/// The size to ask of a camera that offers `caps`, as caps: the widest up to
/// 1080p that isn't slow, JPEG before raw. `None` when no size is listed.
/// PipeWire takes a size the camera lacks, or a range's least (1x1), and the
/// camera then refuses to start.
fn best_size(caps: &gst::CapsRef) -> Option<String> {
    let fps = |s: &gst::StructureRef| {
        let rate = |f: gst::Fraction| f64::from(f.numer()) / f64::from(f.denom());
        if let Ok(one) = s.get::<gst::Fraction>("framerate") {
            rate(one)
        } else if let Ok(list) = s.get::<gst::List>("framerate") {
            list.iter().filter_map(|v| v.get::<gst::Fraction>().ok()).map(rate).fold(0.0, f64::max)
        } else {
            s.get::<gst::FractionRange>("framerate").map_or(0.0, |range| rate(range.max()))
        }
    };
    caps.iter_with_features()
        .filter(|(_, features)| features.contains(gst::CAPS_FEATURE_MEMORY_SYSTEM_MEMORY))
        .filter(|(s, _)| matches!(s.name().as_str(), "image/jpeg" | "video/x-raw"))
        .filter_map(|(s, _)| Some((s, s.get::<i32>("width").ok()?, s.get::<i32>("height").ok()?)))
        .filter(|(_, width, height)| (1..=1920).contains(width) && (1..=1080).contains(height))
        // Of one width, the least tall: closest to the tiles' 16:9.
        .max_by_key(|(s, width, height)| (fps(s) >= SMOOTH_FPS, *width, -height, s.name() == "image/jpeg"))
        .map(|(s, width, height)| format!("{},width={width},height={height}", s.name()))
}

/// What identifies `device` across restarts and how it's opened, for `Device`.
/// `None` for a listing of the same camera that BigLace doesn't open.
#[cfg(target_os = "linux")]
fn identify(device: &gst::Device) -> Option<(String, Option<String>)> {
    // PipeWire lists each camera too: that's the way to open it, shared
    // with other programs instead of taking the device for ourselves.
    let node = property(device, "node.name");
    let path = property(device, "api.v4l2.path").or_else(|| property(device, "device.path"));
    let path = path.or_else(|| node.as_ref().map(|n| format!("pipewire:{n}")))?;
    Some((path, node))
}

#[cfg(target_os = "windows")]
fn identify(device: &gst::Device) -> Option<(String, Option<String>)> {
    property(device, "device.api").filter(|api| api == "mediafoundation")?;
    let path = property(device, "device.path")?;
    let element = format!("mfvideosrc device-path={}", quoted(&path));
    Some((path, Some(element)))
}

#[cfg(target_os = "macos")]
fn identify(device: &gst::Device) -> Option<(String, Option<String>)> {
    let id = property(device, "avf.unique_id")?;
    let source = device.create_element(None).ok().filter(|e| e.find_property("device-index").is_some())?;
    let element = format!("avfvideosrc device-index={}", source.property::<i32>("device-index"));
    Some((id, Some(element)))
}

/// `value` as a quoted value of a pipeline description.
#[cfg(any(target_os = "windows", test))]
fn quoted(value: &str) -> String {
    format!("\"{}\"", value.replace('\\', r"\\").replace('"', "\\\""))
}

fn property(device: &gst::Device, name: &str) -> Option<String> {
    device.properties()?.get::<String>(name).ok().filter(|v| !v.is_empty())
}

/// Cameras plugged in.
pub fn devices() -> Vec<Device> {
    if gst::init().is_err() {
        return vec![];
    }
    let monitor = gst::DeviceMonitor::new();
    monitor.add_filter(Some("Video/Source"), None);
    if monitor.start().is_err() {
        return vec![];
    }
    let mut out: Vec<Device> = Vec::new();
    for d in monitor.devices() {
        let Some((path, node)) = identify(&d) else { continue };
        let caps = d.caps();
        let size = caps.as_ref().and_then(|c| best_size(c));
        if let Some(known) = out.iter_mut().find(|x| x.path == path) {
            if known.node.is_none() && node.is_some() {
                known.node = node;
                known.size = size;
            }
            continue;
        }
        if caps.is_some_and(|c| shows_people(&c)) {
            out.push(Device { name: d.display_name().to_string(), path, node, size });
        }
    }
    monitor.stop();
    out
}

/// The source part of the capture pipeline.
fn source_desc(device: Option<&Device>) -> String {
    // Development and tests on machines without a camera.
    if std::env::var_os("BIGLACE_FAKE_CAMERA").is_some() {
        return "videotestsrc name=camera is-live=true pattern=ball ! video/x-raw,width=1920,height=1080,framerate=30/1".into();
    }
    // A camera another program has open keeps that program's format, whatever it is.
    let size = device.and_then(|d| d.size.as_ref()).map(|s| format!("{s};")).unwrap_or_default();
    format!("{} ! {size}image/jpeg;video/x-raw ! decodebin", capture_element(device.and_then(|d| d.node.as_deref())))
}

#[cfg(not(target_os = "linux"))]
fn capture_element(element: Option<&str>) -> String {
    format!("{} name=camera", element.unwrap_or("autovideosrc"))
}

/// The session's PipeWire, which shares the camera with other programs
/// (BigCam's framed camera too).
#[cfg(target_os = "linux")]
fn capture_element(node: Option<&str>) -> String {
    // A chosen camera that goes away (a phone leaving) stays gone instead of
    // WirePlumber switching the room to another one.
    let (target, keep) = match node {
        Some(n) => (format!(" target-object={n}"), ",node.dont-fallback=(string)true,node.dont-reconnect=(string)true"),
        None => (String::new(), ""),
    };
    // Without the camera role WirePlumber takes the stream for an unknown
    // kind and links it to nothing ("target not found").
    format!(
        "pipewiresrc name=camera{target} always-copy=true \
         stream-properties=props,media.role=Camera,media.category=Capture,media.type=Video{keep}"
    )
}

/// Our own picture: as large as a big tile shows it, or as the stream's
/// canvas while we stream the room.
fn preview_caps(live: bool) -> gst::Caps {
    let (width, height) = if live {
        (super::live_picture::WIDTH, super::live_picture::HEIGHT)
    } else {
        (PREVIEW_WIDTH, PREVIEW_HEIGHT)
    };
    gst::Caps::builder("video/x-raw")
        .field("width", width)
        .field("height", height)
        .field("pixel-aspect-ratio", gst::Fraction::new(1, 1))
        .build()
}

fn show_preview_live(pipeline: &gst::Pipeline, live: bool) {
    if let Some(size) = pipeline.by_name("preview_size") {
        size.set_property("caps", preview_caps(live));
    }
}

/// Our camera, running.
pub struct Capture {
    id: u64,
    pipeline: gst::Pipeline,
    alive: Arc<AtomicBool>,
    /// When a keyframe was last forced, per layer (µs).
    keyframe_at_us: [AtomicU64; LAYERS.len()],
    /// The layers being encoded, a bit each.
    encoding: AtomicU8,
    /// How many layers the camera's size fills.
    layers: u8,
}

impl Capture {
    /// Which capture this is (see `on_error`).
    pub fn id(&self) -> u64 {
        self.id
    }

    /// `failed` gets the first error after the camera started (unplugged,
    /// a phone gone), once, on a streaming thread or this one for an error
    /// already waiting. Every other message of the bus is dropped: nothing
    /// else reads it.
    pub fn on_error(&self, failed: impl Fn(String) + Send + Sync + 'static) {
        let Some(bus) = self.pipeline.bus() else { return };
        let told = AtomicBool::new(false);
        let tell = Arc::new(move |error: String| {
            if !told.swap(true, Ordering::AcqRel) {
                failed(error);
            }
        });
        let handler = Arc::clone(&tell);
        bus.set_sync_handler(move |_, msg| {
            if let gst::MessageView::Error(e) = msg.view() {
                handler(e.error().to_string());
            }
            gst::BusSyncReply::Drop
        });
        // The handler sees only what is posted from now on.
        if let Some(msg) = bus.pop_filtered(&[gst::MessageType::Error]) {
            if let gst::MessageView::Error(e) = msg.view() {
                tell(e.error().to_string());
            }
        }
    }

    /// Our own picture as large as the stream shows it while `live`.
    pub fn show_live(&self, live: bool) {
        show_preview_live(&self.pipeline, live);
    }

    /// How many layers we send (the camera's size decides).
    pub fn layers(&self) -> u8 {
        self.layers
    }

    /// Make `layer`'s next picture a keyframe, as a peer that lost one asks;
    /// at most once per `KEYFRAME_EVERY_US` per layer, whoever asks.
    pub fn request_keyframe(&self, layer: u8) {
        let Some(at) = self.keyframe_at_us.get(usize::from(layer)) else { return };
        let now = crate::remote::now_us();
        let last = at.load(Ordering::Relaxed);
        if now.saturating_sub(last) < KEYFRAME_EVERY_US || at.compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed).is_err() {
            return;
        }
        self.force_keyframe(layer);
    }

    fn force_keyframe(&self, layer: u8) {
        if let Some(sink) = self.pipeline.by_name(&format!("rtp{layer}")) {
            sink.send_event(gstreamer_video::UpstreamForceKeyUnitEvent::builder().all_headers(true).build());
        }
    }

    /// Encode the layers in `wanted` (a bit each) and no others; a layer
    /// that starts begins with a keyframe.
    pub fn encode(&self, wanted: u8) {
        let before = self.encoding.swap(wanted, Ordering::Relaxed);
        for layer in 0..LAYER_COUNT {
            let bit = 1 << layer;
            if wanted & bit == before & bit {
                continue;
            }
            if let Some(valve) = self.pipeline.by_name(&format!("valve{layer}")) {
                valve.set_property("drop", wanted & bit == 0);
            }
            if wanted & bit != 0 {
                self.force_keyframe(layer);
            }
        }
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        self.alive.store(false, Ordering::Release);
        let _ = self.pipeline.set_state(gst::State::Null);
    }
}

/// Every picture `sink` gets becomes the latest of the person at `ip`.
fn store_frames(sink: &gst_app::AppSink, ip: &str) {
    let ip = ip.to_string();
    sink.set_callbacks(
        gst_app::AppSinkCallbacks::builder()
            .new_sample(move |s| {
                if let Ok(sample) = s.pull_sample() {
                    store(&ip, &sample);
                }
                Ok(gst::FlowSuccess::Ok)
            })
            .build(),
    );
}

/// What the camera encoded, for its two ways out.
pub enum Encoded<'a> {
    /// A picture for the room's connection: capture time (µs) + H.264
    /// access unit.
    Picture(&'a [u8]),
    /// One RTP packet of `layer`, for datagrams.
    Rtp { layer: u8, packet: &'a [u8] },
}

/// Where each encoded picture goes.
type Sender = Arc<dyn Fn(Encoded) + Send + Sync>;

/// Start our camera (`path`, or the first one), at most 30 frames a second
/// when `light`: `send` gets each encoded picture both ways; our own
/// preview goes to `frame(my_ip)`.
pub fn start(path: Option<&str>, my_ip: &str, light: bool, send: impl Fn(Encoded) + Send + Sync + 'static) -> Result<Capture, String> {
    gst::init().map_err(|e| e.to_string())?;
    let fake = std::env::var_os("BIGLACE_FAKE_CAMERA").is_some();
    // The chosen camera (by its device), with its PipeWire node.
    // A camera gone since the list was read is refused: opened without its
    // node, PipeWire would hand us the default camera instead.
    let device = match path {
        _ if fake => None,
        Some(p) => Some(devices().into_iter().find(|d| d.path == p).ok_or_else(|| crate::tr!("the chosen camera is not connected"))?),
        // By name too, so it is watched like a chosen one.
        None => {
            let cameras = devices();
            let picked = PICK.lock().ok().and_then(|pick| pick.clone());
            cameras.iter().find(|d| Some(&d.path) == picked.as_ref()).or(cameras.first()).cloned()
        }
    };
    let send: Sender = Arc::new(send);
    let most_fps = if light { LIGHT_FPS } else { MAX_FPS };
    let (pipeline, layers) = run(&source_desc(device.as_ref()), my_ip, most_fps, &send)?;
    Ok(Capture {
        id: NEXT_CAPTURE.fetch_add(1, Ordering::Relaxed),
        pipeline,
        alive: Arc::new(AtomicBool::new(true)),
        keyframe_at_us: Default::default(),
        encoding: AtomicU8::new(0),
        layers,
    })
}

/// The capture pipeline from `src`: our preview, and each layer behind a
/// closed valve (see `Capture::encode`). On the GPU the picture goes up
/// once and every layer is scaled and encoded there. Its sinks don't wait
/// for a first picture: behind a closed valve none comes, and the pipeline
/// would stay paused.
fn capture_desc(src: &str, gpu: bool, most_fps: u32) -> String {
    let (prepare, preview) = if gpu {
        ("vapostproc ! video/x-raw(memory:VAMemory),format=NV12", "vapostproc add-borders=true")
    } else {
        ("videoconvert", "videoscale add-borders=true")
    };
    let mut desc = format!(
        "{src} ! videorate drop-only=true max-rate={most_fps} ! {prepare} ! tee name=t \
         t. ! queue max-size-buffers=1 leaky=downstream ! videorate drop-only=true max-rate={PREVIEW_FPS} \
            ! {preview} ! capsfilter name=preview_size caps=\"{caps}\" \
            ! videoflip method=horizontal-flip ! videoconvert ! video/x-raw,format=RGBA \
            ! appsink name=preview sync=false async=false max-buffers=1 drop=true",
        caps = preview_caps(false),
    );
    for (index, layer) in LAYERS.iter().enumerate() {
        let Layer { width, height, kbps, payload_type, max_fps } = *layer;
        let fps = max_fps.min(most_fps);
        let rate = if fps < most_fps { format!("videorate drop-only=true max-rate={fps} ! ") } else { String::new() };
        // A desktop receiver that misses a picture asks for a keyframe, so a
        // timed one is a backstop: each costs many times a frame.
        let keyframe_every = fps * KEYFRAME_BACKSTOP_SECONDS;
        let encode = if gpu {
            format!(
                "vapostproc add-borders=true ! video/x-raw(memory:VAMemory),width={width},height={height},pixel-aspect-ratio=1/1 \
                 ! vah264enc bitrate={kbps} key-int-max={keyframe_every} b-frames=0 rate-control=cbr"
            )
        } else {
            format!(
                "videoscale add-borders=true ! video/x-raw,width={width},height={height},pixel-aspect-ratio=1/1 ! {}",
                encoder(kbps, keyframe_every)
            )
        };
        // The first layer also goes whole over the connection.
        let whole = if index == 0 {
            "tee name=whole whole. ! queue max-size-buffers=4 leaky=downstream \
               ! video/x-h264,stream-format=byte-stream,alignment=au ! appsink name=enc sync=false async=false max-buffers=4 drop=true \
             whole. ! "
        } else {
            ""
        };
        desc.push_str(&format!(
            " t. ! queue max-size-buffers=2 leaky=downstream \
               ! valve name=valve{index} drop=true drop-mode=forward-sticky-events ! {rate}{encode} \
               ! h264parse config-interval=-1 ! {whole}queue max-size-buffers=8 leaky=downstream \
               ! rtph264pay mtu={RTP_MTU} pt={payload_type} config-interval=-1 aggregate-mode=zero-latency \
               ! appsink name=rtp{index} sync=false async=false max-buffers=64 drop=true"
        ));
    }
    desc
}

/// Build and start the capture pipeline from `src`, with how many layers
/// the camera's size fills; an error when the camera can't open (busy,
/// unplugged, not linked).
fn run(src: &str, my_ip: &str, most_fps: u32, send: &Sender) -> Result<(gst::Pipeline, u8), String> {
    let gpu = gpu();
    if gpu {
        // GStreamer ships the GPU's JPEG decoder unranked, so `decodebin`
        // would decode a webcam's 1080p on the processor (5 times the cost).
        if let Some(jpeg) = gst::ElementFactory::find("vajpegdec") {
            jpeg.set_rank(gst::Rank::PRIMARY + 1);
        }
    }
    let pipeline = crate::pipeline::parse(&capture_desc(src, gpu, most_fps)).map_err(|e| e.to_string())?;
    stamp_untimed(&pipeline);
    let size = source_height(&pipeline);
    let preview: gst_app::AppSink = crate::pipeline::element(&pipeline, "preview").map_err(|e| e.to_string())?;
    store_frames(&preview, my_ip);
    let encoded: gst_app::AppSink = crate::pipeline::element(&pipeline, "enc").map_err(|e| e.to_string())?;
    let pictures = send.clone();
    encoded.set_callbacks(
        gst_app::AppSinkCallbacks::builder()
            .new_sample(move |s| {
                if let Ok(sample) = s.pull_sample() {
                    if let Some(buffer) = sample.buffer() {
                        if let Ok(map) = buffer.map_readable() {
                            let mut payload = crate::remote::now_us().to_be_bytes().to_vec();
                            payload.extend_from_slice(map.as_slice());
                            pictures(Encoded::Picture(&payload));
                        }
                    }
                }
                Ok(gst::FlowSuccess::Ok)
            })
            .build(),
    );
    for layer in 0..LAYER_COUNT {
        let rtp: gst_app::AppSink = crate::pipeline::element(&pipeline, &format!("rtp{layer}")).map_err(|e| e.to_string())?;
        let send = send.clone();
        rtp.set_callbacks(
            gst_app::AppSinkCallbacks::builder()
                .new_sample(move |s| {
                    let sample = s.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                    if let Some(map) = sample.buffer().and_then(|b| b.map_readable().ok()) {
                        send(Encoded::Rtp { layer, packet: map.as_slice() });
                    }
                    Ok(gst::FlowSuccess::Ok)
                })
                .build(),
        );
    }
    crate::pipeline::play(&pipeline).map_err(|e| e.to_string())?;
    if let Some(e) = crate::pipeline::error(&pipeline, gst::ClockTime::from_mseconds(1500)) {
        let _ = pipeline.set_state(gst::State::Null);
        return Err(e.to_string());
    }
    // A camera that never tells its size still sends the first layer.
    let height = size.recv_timeout(SIZE_WAIT).unwrap_or(0);
    crate::tailscale::dbg(&format!("room: our camera is {height} pixels tall"));
    use crate::remote::host::encoder::{usable, Encoder};
    let hardware = matches!(usable().first(), Some(Encoder::VaH264 | Encoder::NvH264));
    Ok((pipeline, layers_for_source(height, hardware)))
}

/// The height the camera agreed on, once it does.
fn source_height(pipeline: &gst::Pipeline) -> std::sync::mpsc::Receiver<u32> {
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    let pad = pipeline.by_name("camera").and_then(|c| c.static_pad("src"));
    if let Some(pad) = pad {
        pad.add_probe(gst::PadProbeType::EVENT_DOWNSTREAM, move |_, info| {
            if let Some(gst::EventView::Caps(caps)) = info.event().map(|e| e.view()) {
                let height = caps.caps().structure(0).and_then(|s| s.get::<i32>("height").ok());
                if let Some(height) = height.and_then(|h| u32::try_from(h).ok()) {
                    let _ = tx.try_send(height);
                }
            }
            gst::PadProbeReturn::Ok
        });
    }
    rx
}

/// Gives a frame that came without a time the moment it arrived. Cameras
/// another program publishes in PipeWire (a phone as webcam) send frames
/// without one, and `videorate` drops every such frame after the first.
fn stamp_untimed(pipeline: &gst::Pipeline) {
    let Some(camera) = pipeline.by_name("camera") else { return };
    let Some(pad) = camera.static_pad("src") else { return };
    let element = camera.downgrade();
    pad.add_probe(gst::PadProbeType::BUFFER, move |_, info| {
        let Some(gst::PadProbeData::Buffer(buffer)) = info.data.as_mut() else {
            return gst::PadProbeReturn::Ok;
        };
        if buffer.pts().is_none() {
            if let Some(now) = element.upgrade().and_then(|e| e.current_running_time()) {
                buffer.make_mut().set_pts(now);
            }
        }
        gst::PadProbeReturn::Ok
    });
}

/// A light, low-delay H.264 encoder at `kbps` with a keyframe at least
/// every `keyframe_every` frames, 4:2:0 for every decoder: the first that
/// encoded a test frame here (see `encoder::usable`), so the GPU's only when
/// it works (never VA-API on NVIDIA's driver).
fn encoder(kbps: u32, keyframe_every: u32) -> String {
    use crate::remote::host::encoder::{usable, Encoder};
    match usable().first() {
        Some(Encoder::VaH264) => format!(
            "videoconvert ! video/x-raw,format=NV12 ! vah264enc bitrate={kbps} key-int-max={keyframe_every} b-frames=0 \
             rate-control=cbr"
        ),
        Some(Encoder::NvH264) => format!(
            "videoconvert ! video/x-raw,format=NV12 ! nvh264enc preset=p4 tune=low-latency rc-mode=cbr bitrate={kbps} \
             gop-size={keyframe_every} bframes=0 zerolatency=true"
        ),
        Some(Encoder::OpenH264) => format!(
            "videoconvert ! video/x-raw,format=I420 ! openh264enc bitrate={} gop-size={keyframe_every} complexity=low",
            kbps * 1000
        ),
        Some(Encoder::X264) | None => format!(
            "videoconvert ! video/x-raw,format=I420 ! x264enc tune=zerolatency speed-preset=ultrafast bitrate={kbps} \
             key-int-max={keyframe_every} bframes=0 threads=2"
        ),
    }
}

/// What a camera's RTP decoder asks of the sender.
pub enum Request {
    /// The packet with this RTP sequence again.
    Resend(u16),
    Keyframe,
}

/// One person's camera, decoded here.
pub struct Decoder {
    pipeline: gst::Pipeline,
    src: gst_app::AppSrc,
    /// The layer it decodes.
    pub layer: u8,
}

impl Drop for Decoder {
    fn drop(&mut self) {
        let _ = self.pipeline.set_state(gst::State::Null);
    }
}

impl Decoder {
    /// Pictures from the person at `ip`, sent whole over the room's
    /// connection, land in `frame(ip)`.
    pub fn new(ip: &str) -> Result<Self, String> {
        Self::with_source(
            ip,
            0,
            "appsrc name=src is-live=true format=time do-timestamp=true \
               caps=video/x-h264,stream-format=byte-stream,alignment=au ! h264parse",
        )
    }

    /// Pictures of `layer` from the person at `ip`, sent as RTP in
    /// datagrams, land in `frame(ip)`; `ask` carries what the jitter buffer
    /// and the depayloader ask for to the sender. The jitter buffer holds
    /// 150 ms: a lost packet asked again comes back within a round trip.
    pub fn new_rtp(ip: &str, layer: u8, ask: impl Fn(Request) + Send + Sync + 'static) -> Result<Self, String> {
        let payload_type = LAYERS.get(usize::from(layer)).ok_or("no such camera layer")?.payload_type;
        let decoder = Self::with_source(
            ip,
            layer,
            &format!(
                "appsrc name=src is-live=true format=time do-timestamp=true leaky-type=downstream \
                   caps=application/x-rtp,media=video,clock-rate=90000,encoding-name=H264,payload={payload_type} \
                 ! rtpjitterbuffer latency=150 do-retransmission=true do-lost=true \
                 ! rtph264depay request-keyframe=true wait-for-keyframe=true ! h264parse"
            ),
        )?;
        // Both ask with events sent upstream, which end at our source.
        let keyframe_at_us = AtomicU64::new(0);
        let pad = decoder.src.static_pad("src").ok_or("no source pad")?;
        pad.add_probe(gst::PadProbeType::EVENT_UPSTREAM, move |_, info| {
            let Some(event) = info.event() else { return gst::PadProbeReturn::Ok };
            let Some(structure) = event.structure() else { return gst::PadProbeReturn::Ok };
            if structure.name() == "GstRTPRetransmissionRequest" {
                if let Ok(sequence) = structure.get::<u32>("seqnum") {
                    ask(Request::Resend(sequence as u16));
                }
            } else if gstreamer_video::ForceKeyUnitEvent::is(event) {
                let now = crate::remote::now_us();
                if now.saturating_sub(keyframe_at_us.swap(now, Ordering::Relaxed)) >= KEYFRAME_EVERY_US {
                    ask(Request::Keyframe);
                }
            }
            gst::PadProbeReturn::Ok
        });
        Ok(decoder)
    }

    /// A decoder from `source` (ending in parsed H.264) to `frame(ip)`, on
    /// the GPU when it works (a 1080p picture costs the processor a few
    /// milliseconds there, many more in software).
    fn with_source(ip: &str, layer: u8, source: &str) -> Result<Self, String> {
        let decode = if gpu() && gst::ElementFactory::find("vah264dec").is_some() {
            "vah264dec ! vapostproc".to_string()
        } else {
            format!("{} ! videoconvert", crate::remote::client::decoder())
        };
        let desc = format!(
            "{source} ! {decode} ! video/x-raw,format=RGBA ! appsink name=sink sync=false max-buffers=1 drop=true"
        );
        let pipeline = crate::pipeline::parse(&desc).map_err(|e| e.to_string())?;
        let src: gst_app::AppSrc = crate::pipeline::element(&pipeline, "src").map_err(|e| e.to_string())?;
        let sink: gst_app::AppSink = crate::pipeline::element(&pipeline, "sink").map_err(|e| e.to_string())?;
        store_frames(&sink, ip);
        crate::pipeline::play(&pipeline).map_err(|e| e.to_string())?;
        Ok(Self { pipeline, src, layer })
    }

    /// One RTP packet received in a datagram.
    pub fn push_rtp(&self, packet: &[u8]) {
        let _ = self.src.push_buffer(gst::Buffer::from_slice(packet.to_vec()));
    }

    /// One received picture (capture time + access unit).
    pub fn push(&self, payload: &[u8]) {
        if payload.len() > 8 {
            let _ = self.src.push_buffer(gst::Buffer::from_slice(payload[8..].to_vec()));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_camera_path_is_quoted() {
        gst::init().unwrap();
        let path = r#"\\?\usb#vid_046d&pid_0825#6&2f"#;
        let pipeline = crate::pipeline::parse(&format!("filesrc name=camera location={} ! fakesink", quoted(path))).unwrap();
        let source: gst::Element = crate::pipeline::element(&pipeline, "camera").unwrap();
        assert_eq!(source.property::<String>("location"), path);
    }

    /// The real camera, through PipeWire (run by hand
    /// on a machine with a camera: `cargo test real_camera -- --ignored`).
    #[test]
    #[ignore = "needs a real camera"]
    fn real_camera_through_pipewire() {
        let _turn = crate::remote::heavy_test();
        let list = devices();
        eprintln!("cameras: {list:?}");
        let got = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let g = got.clone();
        // BIGLACE_TEST_CAMERA picks one (a path from the list, or "default").
        let pick = std::env::var("BIGLACE_TEST_CAMERA").ok();
        let path = match pick.as_deref() {
            Some("default") => None,
            Some(p) => Some(p),
            None => list.first().map(|d| d.path.as_str()),
        };
        let cap = start(path, "me", false, move |_| {
            g.fetch_add(1, Ordering::Relaxed);
        })
        .expect("camera starts");
        eprintln!("layers: {}", cap.layers());
        cap.encode(u8::MAX);
        std::thread::sleep(std::time::Duration::from_secs(4));
        drop(cap);
        eprintln!("encoded pictures: {}", got.load(Ordering::Relaxed));
        assert!(got.load(Ordering::Relaxed) > 10);
    }

    /// What each kind of camera offers, and the size asked of it.
    #[test]
    fn size_the_camera_offers() {
        gst::init().unwrap();
        let cases = [
            // A USB webcam: full size at full rate only as JPEG.
            (
                "video/x-raw,format=YUY2,width=1920,height=1080,framerate=5/1;image/jpeg,width=640,height=480,framerate=30/1;\
                 image/jpeg,width=1920,height=1080,framerate={(fraction)30/1,(fraction)15/1}",
                Some("image/jpeg,width=1920,height=1080"),
            ),
            // Neither 1080p nor 720p, raw only.
            ("video/x-raw,format=YUY2,width=640,height=360,framerate=30/1", Some("video/x-raw,width=640,height=360")),
            ("image/jpeg,width=800,height=600,framerate=30/1;image/jpeg,width=320,height=240,framerate=30/1", Some("image/jpeg,width=800,height=600")),
            ("image/jpeg,width=1280,height=960,framerate=30/1;image/jpeg,width=1280,height=720,framerate=30/1", Some("image/jpeg,width=1280,height=720")),
            // Larger than any layer: only when there is nothing else.
            ("image/jpeg,width=3840,height=2160,framerate=30/1;image/jpeg,width=1280,height=720,framerate=30/1", Some("image/jpeg,width=1280,height=720")),
            ("image/jpeg,width=3840,height=2160,framerate=30/1", None),
            ("video/x-raw,width=[1,8192],height=[1,8192],framerate=[0/1,1000/1]", None),
        ];
        for (offered, expected) in cases {
            let caps: gst::Caps = offered.parse().unwrap();
            assert_eq!(best_size(&caps).as_deref(), expected, "{offered}");
        }
    }

    #[test]
    fn infrared_cameras_left_out() {
        gst::init().unwrap();
        let cases = [
            ("video/x-raw,format=GRAY8,width=640,height=360", false),
            ("video/x-raw(memory:DMABuf),format=DMA_DRM,drm-format=R8,width=640,height=360;video/x-raw,format=GRAY8,width=640,height=360", false),
            ("video/x-raw,format={GRAY8,GRAY16_LE},width=640,height=360", false),
            ("video/x-raw,format={GRAY8,YUY2},width=640,height=360", true),
            ("video/x-raw,format=YUY2,width=640,height=360", true),
            ("image/jpeg,width=640,height=360", true),
            ("application/x-metadata", false),
        ];
        for (offered, expected) in cases {
            let caps: gst::Caps = offered.parse().unwrap();
            assert_eq!(shows_people(&caps), expected, "{offered}");
        }
    }

    /// A new picture wakes the stage.
    #[test]
    fn a_new_picture_wakes_the_stage() {
        gst::init().unwrap();
        let changes = crate::room::room_view_wakeups();
        while changes.try_recv().is_ok() {}
        let caps = gstreamer_video::VideoInfo::builder(gstreamer_video::VideoFormat::Rgba, 2, 2).build().unwrap().to_caps().unwrap();
        let sample = gst::Sample::builder().caps(&caps).buffer(&gst::Buffer::from_slice(vec![0u8; 16])).build();
        store("100.64.0.250", &sample);
        forget("100.64.0.250");
        assert!(changes.try_recv().is_ok(), "the stage was not woken");
    }

    /// A test picture goes through our capture chain and comes out of a
    /// decoder as a 640×360 frame.
    #[test]
    fn camera_pictures_round_trip() {
        let _turn = crate::remote::heavy_test();
        if gst::init().is_err() || gst::ElementFactory::find("avdec_h264").is_none() {
            return;
        }
        std::env::set_var("BIGLACE_FAKE_CAMERA", "1");
        let decoder = Arc::new(Decoder::new("peer").unwrap());
        let cap = start(None, "me", false, move |encoded| {
            if let Encoded::Picture(p) = encoded {
                decoder.push(p);
            }
        })
        .unwrap();
        cap.encode(1);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while frame("peer").is_none() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        drop(cap);
        std::env::remove_var("BIGLACE_FAKE_CAMERA");
        let f = frame("peer").expect("no decoded picture");
        assert_eq!((f.width, f.height), (640, 360));
        assert!(frame("me").is_some(), "our own preview");
    }

    /// A 1080p camera sends three layers; a peer that asks for the largest
    /// gets 1080p pictures, and nothing of a layer nobody asked for is sent.
    #[test]
    fn largest_layer_round_trip() {
        let _turn = crate::remote::heavy_test();
        if gst::init().is_err() || gst::ElementFactory::find("rtph264pay").is_none() {
            return;
        }
        // The 1080p layer is offered only over a hardware encoder.
        use crate::remote::host::encoder::{usable, Encoder};
        if !matches!(usable().first(), Some(Encoder::VaH264 | Encoder::NvH264)) {
            return;
        }
        std::env::set_var("BIGLACE_FAKE_CAMERA", "1");
        let decoder = Arc::new(Decoder::new_rtp("peer-1080", 2, |_| {}).unwrap());
        let other_layers = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (to, others) = (decoder.clone(), other_layers.clone());
        let cap = start(None, "me-1080", false, move |encoded| {
            if let Encoded::Rtp { layer, packet } = encoded {
                assert_eq!(layer_of_rtp(packet), Some(layer));
                if layer == 2 {
                    to.push_rtp(packet);
                } else {
                    others.fetch_add(1, Ordering::Relaxed);
                }
            }
        })
        .unwrap();
        assert_eq!(cap.layers(), 3);
        cap.encode(1 << 2);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while frame("peer-1080").is_none() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        drop(cap);
        drop(decoder);
        std::env::remove_var("BIGLACE_FAKE_CAMERA");
        let f = frame("peer-1080").expect("no decoded picture");
        forget("peer-1080");
        forget("me-1080");
        assert_eq!((f.width, f.height), (1920, 1080));
        assert_eq!(other_layers.load(Ordering::Relaxed), 0, "a layer nobody asked for was encoded");
    }

    #[test]
    fn layer_by_shown_height() {
        assert_eq!(layer_for(0), 0);
        assert_eq!(layer_for(396), 0);
        assert_eq!(layer_for(397), 1, "a 400 pixel tile takes 720p, not 360p stretched");
        assert_eq!(layer_for(792), 1);
        assert_eq!(layer_for(793), 2);
        assert_eq!(layer_for(2160), 2);
        assert_eq!(layers_for_source(720, true), 2);
        assert_eq!(layers_for_source(240, true), 1);
        assert_eq!(layers_for_source(1080, true), 3);
        assert_eq!(layers_for_source(1080, false), 2, "the processor stops at 720p");
    }

    /// Guards: regression: a phone published as a PipeWire webcam sends
    /// frames without a time, and only the first one used to be encoded.
    #[test]
    fn untimed_frames_still_encoded() {
        let _turn = crate::remote::heavy_test();
        if gst::init().is_err() {
            return;
        }
        let got = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let g = got.clone();
        let send: Sender = Arc::new(move |encoded| {
            if let Encoded::Picture(_) = encoded {
                g.fetch_add(1, Ordering::Relaxed);
            }
        });
        let src = "appsrc name=camera is-live=true format=time \
                   caps=video/x-raw,format=I420,width=320,height=240,framerate=0/1";
        let (pipeline, _) = run(src, "untimed", MAX_FPS, &send).unwrap();
        pipeline.by_name("valve0").unwrap().set_property("drop", false);
        let camera: gst_app::AppSrc = crate::pipeline::element(&pipeline, "camera").unwrap();
        for _ in 0..30 {
            camera.push_buffer(gst::Buffer::from_slice(vec![128u8; 320 * 240 * 3 / 2])).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(40));
        }
        std::thread::sleep(std::time::Duration::from_millis(300));
        let _ = pipeline.set_state(gst::State::Null);
        forget("untimed");
        let encoded = got.load(Ordering::Relaxed);
        assert!(encoded >= 15, "{encoded} of 30 untimed frames encoded");
    }

    /// A camera that goes away while on is told once, and the capture
    /// doesn't move to another camera.
    #[test]
    #[ignore = "needs the session's PipeWire"]
    fn camera_gone_is_told() {
        let _turn = crate::remote::heavy_test();
        gst::init().unwrap();
        let provider = crate::pipeline::parse(
            "videotestsrc is-live=true ! video/x-raw,format=YUY2,width=640,height=360,framerate=30/1 \
             ! pipewiresink mode=provide stream-properties=\"props,media.class=Video/Source,node.name=biglace-test-gone,node.description=gone\"",
        )
        .unwrap();
        crate::pipeline::play(&provider).unwrap();
        std::thread::sleep(std::time::Duration::from_secs(1));
        let cap = start(Some("pipewire:biglace-test-gone"), "gone", false, |_| {}).expect("camera starts");
        let (told, errors) = std::sync::mpsc::channel();
        cap.on_error(move |e| {
            let _ = told.send(e);
        });
        std::thread::sleep(std::time::Duration::from_secs(1));
        let _ = provider.set_state(gst::State::Null);
        let error = errors.recv_timeout(std::time::Duration::from_secs(5)).expect("the capture tells it stopped");
        eprintln!("told: {error}");
        assert!(errors.recv_timeout(std::time::Duration::from_secs(1)).is_err(), "told once");
        drop(cap);
        forget("gone");
    }

    /// Pictures the 720p layer sends in 2 s of a 60 fps camera, at most
    /// `most_fps` a second (RTP packets of one picture share a timestamp).
    fn pictures_in_two_seconds(most_fps: u32) -> usize {
        let stamps = Arc::new(Mutex::new(std::collections::HashSet::new()));
        let s = stamps.clone();
        let send: Sender = Arc::new(move |encoded| {
            if let Encoded::Rtp { layer: 1, packet } = encoded {
                if let (Some(stamp), Ok(mut seen)) = (packet.get(4..8), s.lock()) {
                    seen.insert(stamp.to_vec());
                }
            }
        });
        let src = "videotestsrc name=camera is-live=true pattern=ball ! video/x-raw,width=1280,height=720,framerate=60/1";
        let ip = format!("fps-{most_fps}");
        let (pipeline, _) = run(src, &ip, most_fps, &send).unwrap();
        pipeline.by_name("valve1").unwrap().set_property("drop", false);
        std::thread::sleep(std::time::Duration::from_secs(2));
        let _ = pipeline.set_state(gst::State::Null);
        forget(&ip);
        let pictures = stamps.lock().map(|s| s.len()).unwrap_or(0);
        pictures
    }

    /// Our picture grows to the stream's canvas while we stream the room,
    /// and back after.
    #[test]
    fn preview_grows_while_live() {
        let _turn = crate::remote::heavy_test();
        if gst::init().is_err() {
            return;
        }
        let send: Sender = Arc::new(|_| {});
        let src = "videotestsrc name=camera is-live=true ! video/x-raw,width=1920,height=1080,framerate=30/1";
        let ip = "preview-live";
        let (pipeline, _) = run(src, ip, MAX_FPS, &send).unwrap();
        let size = || {
            std::thread::sleep(std::time::Duration::from_millis(500));
            frame(ip).map(|f| (f.width, f.height))
        };
        let before = size();
        show_preview_live(&pipeline, true);
        let live = size();
        show_preview_live(&pipeline, false);
        let after = size();
        let _ = pipeline.set_state(gst::State::Null);
        forget(ip);
        assert_eq!((before, live, after), (Some((1280, 720)), Some((1920, 1080)), Some((1280, 720))));
    }

    /// Kept at 30, a 60 fps camera sends half its pictures.
    #[test]
    fn light_camera_sends_30_fps() {
        let _turn = crate::remote::heavy_test();
        if gst::init().is_err() {
            return;
        }
        let full = pictures_in_two_seconds(MAX_FPS);
        let light = pictures_in_two_seconds(LIGHT_FPS);
        assert!(full > 90, "{full} pictures in 2 s at up to 60 fps");
        assert!((40..=65).contains(&light), "{light} pictures in 2 s at up to 30 fps");
    }

    /// Pictures our camera decoded at `ip` over 4 s of its RTP losing 7% of
    /// the packets, with the losses asked for again (`repair`) or not.
    fn pictures_through_loss(ip: &str, repair: bool) -> (usize, usize) {
        let history = Arc::new(Mutex::new(crate::room::resend::ResendHistory::new()));
        let (asked_tx, asked) = std::sync::mpsc::channel::<u16>();
        let decoder = Arc::new(
            Decoder::new_rtp(ip, 0, move |request| {
                if let Request::Resend(sequence) = request {
                    let _ = asked_tx.send(sequence);
                }
            })
            .unwrap(),
        );
        // Answers come back a round trip later, from what was kept.
        let resender = {
            let (decoder, history) = (decoder.clone(), history.clone());
            std::thread::spawn(move || {
                let mut answered = 0;
                // It holds the decoder, so the requests never end by themselves:
                // it answers until the run's 4 s are well over.
                let end = std::time::Instant::now() + std::time::Duration::from_secs(5);
                while let Ok(sequence) = asked.recv_timeout(end.saturating_duration_since(std::time::Instant::now())) {
                    std::thread::sleep(std::time::Duration::from_millis(40));
                    let packet = history.lock().unwrap().get(sequence).map(<[u8]>::to_vec);
                    if let (true, Some(packet)) = (repair, packet) {
                        decoder.push_rtp(&packet);
                        answered += 1;
                    }
                }
                answered
            })
        };
        let (sent, seed) = (Arc::new(AtomicU64::new(0)), Arc::new(AtomicU64::new(0x2545_f491)));
        let to = decoder.clone();
        let cap = start(None, "me-rtp", false, move |encoded| {
            let Encoded::Rtp { packet, .. } = encoded else { return };
            history.lock().unwrap().keep(packet);
            sent.fetch_add(1, Ordering::Relaxed);
            let r = seed.update(Ordering::Relaxed, Ordering::Relaxed, |s| s.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1));
            if (r >> 33) % 100 >= 7 {
                to.push_rtp(packet);
            }
        })
        .unwrap();
        cap.encode(1);
        let (mut pictures, mut last) = (0, 0);
        let end = std::time::Instant::now() + std::time::Duration::from_secs(4);
        while std::time::Instant::now() < end {
            if let Some(f) = frame(ip).filter(|f| f.serial != last) {
                last = f.serial;
                pictures += 1;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        drop(cap);
        drop(decoder);
        forget(ip);
        (pictures, resender.join().unwrap())
    }

    /// Guards: regression: the camera's RTP losing 7% of its packets keeps
    /// showing most pictures when the jitter buffer's requests are answered,
    /// where without them the depayloader waits for keyframes.
    #[test]
    fn lost_camera_packets_are_asked_again() {
        let _turn = crate::remote::heavy_test();
        if gst::init().is_err() || gst::ElementFactory::find("avdec_h264").is_none() || gst::ElementFactory::find("rtph264pay").is_none() {
            return;
        }
        std::env::set_var("BIGLACE_FAKE_CAMERA", "1");
        let (repaired, answered) = pictures_through_loss("peer-repaired", true);
        let (unrepaired, _) = pictures_through_loss("peer-unrepaired", false);
        std::env::remove_var("BIGLACE_FAKE_CAMERA");
        assert!(answered > 0, "the jitter buffer asked for nothing");
        // Of 96 in 4 s; the first ones wait for the pipelines to start.
        assert!(repaired >= 60, "{repaired} pictures of 96 with the losses repaired");
        assert!(repaired > unrepaired + 20, "repaired {repaired}, unrepaired {unrepaired}");
    }
}
