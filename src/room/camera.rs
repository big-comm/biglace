//! Cameras in a voice room, Jitsi-style: ours is captured once, encoded as
//! H.264 at a modest size and sent to everyone in the room, as RTP in
//! datagrams to peers that take them (see `datagram` and `resend`) and as
//! whole pictures over the room's connection to the others; theirs are
//! decoded here. The window reads the
//! latest picture of each person (`frame`) as it draws.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;

/// Size and rate sent: enough for a face, light on a mesh of connections.
const WIDTH: i32 = 640;
const HEIGHT: i32 = 360;
const FPS: i32 = 24;
const KBPS: u32 = 700;
/// RTP packets at most this long, so a sealed datagram fits the tailnet's
/// MTU (1280) with its IP and UDP headers.
pub const RTP_MTU: usize = 1150;
/// The camera's RTP payload type, as both ends' pipelines name it.
const RTP_PAYLOAD_TYPE: u8 = 97;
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
    let Some(buffer) = sample.buffer() else { return };
    let Ok(map) = buffer.map_readable() else { return };
    let frame = Frame {
        width: info.width(),
        height: info.height(),
        stride: info.stride()[0] as usize,
        data: gtk4::glib::Bytes::from(map.as_slice()),
        serial: SERIAL.fetch_add(1, Ordering::Relaxed),
    };
    if let Ok(mut f) = frames().lock() {
        f.insert(ip.to_string(), frame);
    }
    super::room_view_changed();
}

/// A camera this computer has: (name for people, how to open it).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Device {
    pub name: String,
    /// What identifies it across restarts: its V4L2 device, or
    /// `pipewire:<node name>` for cameras that only exist in PipeWire
    /// (e.g. BigCam's processed camera).
    pub path: String,
    /// Its PipeWire node name, when PipeWire manages it (how it's opened).
    pub node: Option<String>,
}

/// Cameras plugged in (V4L2 capture devices).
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
        let props = d.properties();
        let get = |k: &str| props.as_ref().and_then(|p| p.get::<String>(k).ok()).filter(|v| !v.is_empty());
        // PipeWire lists each camera too: that's the way to open it, shared
        // with other programs instead of taking the device for ourselves.
        let node = get("node.name");
        let path = match get("api.v4l2.path").or_else(|| get("device.path")) {
            Some(p) => p,
            None => match &node {
                Some(n) => format!("pipewire:{n}"),
                None => continue,
            },
        };
        if let Some(known) = out.iter_mut().find(|x| x.path == path) {
            if known.node.is_none() {
                known.node = node;
            }
            continue;
        }
        // Only devices that really capture (not metadata nodes).
        let caps_ok = d.caps().is_some_and(|c| c.iter().any(|s| s.name().starts_with("video/x-raw") || s.name() == "image/jpeg"));
        if caps_ok {
            out.push(Device { name: d.display_name().to_string(), path, node });
        }
    }
    monitor.stop();
    out
}

/// The source part of the capture pipeline: the session's PipeWire, which
/// shares the camera with other programs (BigCam's framed camera too).
fn source_desc(device: Option<&Device>) -> String {
    // Development and tests on machines without a camera.
    if std::env::var_os("BIGLACE_FAKE_CAMERA").is_some() {
        return "videotestsrc is-live=true pattern=ball".into();
    }
    let target = device.and_then(|d| d.node.as_deref()).map(|n| format!(" target-object={n}")).unwrap_or_default();
    // Without the camera role WirePlumber takes the stream for an unknown
    // kind and links it to nothing ("target not found").
    format!(
        "pipewiresrc{target} always-copy=true \
         stream-properties=props,media.role=Camera,media.category=Capture,media.type=Video ! decodebin"
    )
}

/// Our camera, running.
pub struct Capture {
    pipeline: gst::Pipeline,
    alive: Arc<AtomicBool>,
    /// When a keyframe was last forced (µs).
    keyframe_at_us: AtomicU64,
}

impl Capture {
    /// Make the next picture a keyframe, as a peer that lost one asks; at
    /// most once per `KEYFRAME_EVERY_US`, whoever asks.
    pub fn request_keyframe(&self) {
        let now = crate::remote::now_us();
        let last = self.keyframe_at_us.load(Ordering::Relaxed);
        if now.saturating_sub(last) < KEYFRAME_EVERY_US
            || self.keyframe_at_us.compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed).is_err()
        {
            return;
        }
        if let Some(sink) = self.pipeline.by_name("rtp") {
            sink.send_event(gstreamer_video::UpstreamForceKeyUnitEvent::builder().all_headers(true).build());
        }
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        self.alive.store(false, Ordering::Release);
        let _ = self.pipeline.set_state(gst::State::Null);
    }
}

/// What the camera encoded, for its two ways out.
pub enum Encoded<'a> {
    /// A picture for the room's connection: capture time (µs) + H.264
    /// access unit.
    Picture(&'a [u8]),
    /// One RTP packet for datagrams.
    Rtp(&'a [u8]),
}

/// Where each encoded picture goes.
type Sender = Arc<dyn Fn(Encoded) + Send + Sync>;

/// Start our camera (`path`, or the first one): `send` gets each encoded
/// picture both ways; our own preview goes to `frame(my_ip)`.
pub fn start(path: Option<&str>, my_ip: &str, send: impl Fn(Encoded) + Send + Sync + 'static) -> Result<Capture, String> {
    gst::init().map_err(|e| e.to_string())?;
    let fake = std::env::var_os("BIGLACE_FAKE_CAMERA").is_some();
    // The chosen camera (by its device), with its PipeWire node.
    let device = if fake { None } else { path.and_then(|p| devices().into_iter().find(|d| d.path == p)) };
    let device = device.or_else(|| {
        path.map(|p| Device { name: String::new(), path: p.to_string(), node: p.strip_prefix("pipewire:").map(str::to_string) })
    });
    let send: Sender = Arc::new(send);
    let pipeline = run(&source_desc(device.as_ref()), my_ip, &send)?;
    Ok(Capture { pipeline, alive: Arc::new(AtomicBool::new(true)), keyframe_at_us: AtomicU64::new(0) })
}

/// Build and start the capture pipeline from `src`; an error when the
/// camera can't open (busy, unplugged, not linked).
fn run(src: &str, my_ip: &str, send: &Sender) -> Result<gst::Pipeline, String> {
    let enc = encoder();
    let desc = format!(
        "{src} ! videoconvert ! videoscale ! videorate \
         ! video/x-raw,width={WIDTH},height={HEIGHT},framerate={FPS}/1,pixel-aspect-ratio=1/1 \
         ! tee name=t \
         t. ! queue max-size-buffers=1 leaky=downstream ! videoflip method=horizontal-flip ! videoconvert \
            ! video/x-raw,format=RGBA ! appsink name=preview sync=false max-buffers=1 drop=true \
         t. ! queue max-size-buffers=2 leaky=downstream ! {enc} ! h264parse config-interval=-1 ! tee name=h \
         h. ! queue max-size-buffers=4 leaky=downstream ! video/x-h264,stream-format=byte-stream,alignment=au \
            ! appsink name=enc sync=false max-buffers=4 drop=true \
         h. ! queue max-size-buffers=4 leaky=downstream \
            ! rtph264pay mtu={RTP_MTU} pt={RTP_PAYLOAD_TYPE} config-interval=-1 aggregate-mode=zero-latency \
            ! appsink name=rtp sync=false max-buffers=64 drop=true"
    );
    let pipeline = gst::parse::launch(&desc)
        .map_err(|e| e.to_string())?
        .downcast::<gst::Pipeline>()
        .map_err(|_| "not a pipeline".to_string())?;
    let preview = pipeline.by_name("preview").and_then(|e| e.downcast::<gst_app::AppSink>().ok()).ok_or("no preview")?;
    let me = my_ip.to_string();
    preview.set_callbacks(
        gst_app::AppSinkCallbacks::builder()
            .new_sample(move |s| {
                if let Ok(sample) = s.pull_sample() {
                    store(&me, &sample);
                }
                Ok(gst::FlowSuccess::Ok)
            })
            .build(),
    );
    let encoded = pipeline.by_name("enc").and_then(|e| e.downcast::<gst_app::AppSink>().ok()).ok_or("no encoder")?;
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
    let rtp = pipeline.by_name("rtp").and_then(|e| e.downcast::<gst_app::AppSink>().ok()).ok_or("no RTP payloader")?;
    let send = send.clone();
    rtp.set_callbacks(
        gst_app::AppSinkCallbacks::builder()
            .new_sample(move |s| {
                let sample = s.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                if let Some(map) = sample.buffer().and_then(|b| b.map_readable().ok()) {
                    send(Encoded::Rtp(map.as_slice()));
                }
                Ok(gst::FlowSuccess::Ok)
            })
            .build(),
    );
    if let Err(e) = pipeline.set_state(gst::State::Playing) {
        let _ = pipeline.set_state(gst::State::Null);
        return Err(e.to_string());
    }
    if let Some(bus) = pipeline.bus() {
        if let Some(msg) = bus.timed_pop_filtered(gst::ClockTime::from_mseconds(1500), &[gst::MessageType::Error]) {
            let _ = pipeline.set_state(gst::State::Null);
            if let gst::MessageView::Error(e) = msg.view() {
                return Err(e.error().to_string());
            }
        }
    }
    Ok(pipeline)
}

/// A light, low-delay H.264 encoder at `KBPS`, 4:2:0 for every decoder: the
/// first that encoded a test frame here (see `encoder::usable`), so the GPU's
/// only when it works (never VA-API on NVIDIA's driver).
fn encoder() -> String {
    use crate::remote::host::encoder::{usable, Encoder};
    let kbps = KBPS;
    match usable().first() {
        Some(Encoder::VaH264) => {
            format!("videoconvert ! video/x-raw,format=NV12 ! vah264enc bitrate={kbps} key-int-max=48 b-frames=0 rate-control=cbr")
        }
        Some(Encoder::NvH264) => format!(
            "videoconvert ! video/x-raw,format=NV12 ! nvh264enc preset=p4 tune=low-latency rc-mode=cbr bitrate={kbps} \
             gop-size=48 bframes=0 zerolatency=true"
        ),
        Some(Encoder::OpenH264) => format!(
            "videoconvert ! video/x-raw,format=I420 ! openh264enc bitrate={} gop-size=48 complexity=low",
            kbps * 1000
        ),
        Some(Encoder::X264) | None => format!(
            "videoconvert ! video/x-raw,format=I420 ! x264enc tune=zerolatency speed-preset=ultrafast bitrate={kbps} \
             key-int-max=48 bframes=0 threads=2"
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
            "appsrc name=src is-live=true format=time do-timestamp=true \
               caps=video/x-h264,stream-format=byte-stream,alignment=au ! h264parse",
        )
    }

    /// Pictures from the person at `ip`, sent as RTP in datagrams, land in
    /// `frame(ip)`; `ask` carries what the jitter buffer and the depayloader
    /// ask for to the sender. The jitter buffer holds 150 ms: a lost packet
    /// asked again comes back within a round trip.
    pub fn new_rtp(ip: &str, ask: impl Fn(Request) + Send + Sync + 'static) -> Result<Self, String> {
        let decoder = Self::with_source(
            ip,
            &format!(
                "appsrc name=src is-live=true format=time do-timestamp=true leaky-type=downstream \
                   caps=application/x-rtp,media=video,clock-rate=90000,encoding-name=H264,payload={RTP_PAYLOAD_TYPE} \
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

    /// A decoder from `source` (ending in parsed H.264) to `frame(ip)`.
    fn with_source(ip: &str, source: &str) -> Result<Self, String> {
        gst::init().map_err(|e| e.to_string())?;
        let desc = format!(
            "{source} ! {} ! videoconvert ! video/x-raw,format=RGBA \
             ! appsink name=sink sync=false max-buffers=1 drop=true",
            crate::remote::client::decoder()
        );
        let pipeline = gst::parse::launch(&desc)
            .map_err(|e| e.to_string())?
            .downcast::<gst::Pipeline>()
            .map_err(|_| "not a pipeline".to_string())?;
        let src = pipeline.by_name("src").and_then(|e| e.downcast::<gst_app::AppSrc>().ok()).ok_or("no appsrc")?;
        let sink = pipeline.by_name("sink").and_then(|e| e.downcast::<gst_app::AppSink>().ok()).ok_or("no appsink")?;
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
        pipeline.set_state(gst::State::Playing).map_err(|e| e.to_string())?;
        Ok(Self { pipeline, src })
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
        let cap = start(path, "me", move |_| {
            g.fetch_add(1, Ordering::Relaxed);
        })
        .expect("camera starts");
        std::thread::sleep(std::time::Duration::from_secs(4));
        drop(cap);
        eprintln!("encoded pictures: {}", got.load(Ordering::Relaxed));
        assert!(got.load(Ordering::Relaxed) > 10);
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
        let cap = start(None, "me", move |encoded| {
            if let Encoded::Picture(p) = encoded {
                decoder.push(p);
            }
        })
        .unwrap();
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

    /// Pictures our camera decoded at `ip` over 4 s of its RTP losing 7% of
    /// the packets, with the losses asked for again (`repair`) or not.
    fn pictures_through_loss(ip: &str, repair: bool) -> (usize, usize) {
        let history = Arc::new(Mutex::new(crate::room::resend::ResendHistory::new()));
        let (asked_tx, asked) = std::sync::mpsc::channel::<u16>();
        let decoder = Arc::new(
            Decoder::new_rtp(ip, move |request| {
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
        let cap = start(None, "me-rtp", move |encoded| {
            let Encoded::Rtp(packet) = encoded else { return };
            history.lock().unwrap().keep(packet);
            sent.fetch_add(1, Ordering::Relaxed);
            let r = seed.update(Ordering::Relaxed, Ordering::Relaxed, |s| s.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1));
            if (r >> 33) % 100 >= 7 {
                to.push_rtp(packet);
            }
        })
        .unwrap();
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
