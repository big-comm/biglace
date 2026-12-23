//! The picture the room streams live, put together on a canvas of its own:
//! each person's newest camera and shared-screen frame scaled into place at
//! the stream's rate, between two layers the window draws once per change
//! of the room (backgrounds and photos under, names and hands over). A
//! window the compositor stops painting (covered, minimized) would freeze a
//! copy of itself; this goes on.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use gstreamer as gst;
use gstreamer_video as gst_video;
use gtk4::glib::Bytes;

use super::live_clip::Newest;

/// The canvas every place is measured on; a sharper stream scales it up.
pub const WIDTH: i32 = 1920;
pub const HEIGHT: i32 = 1080;
/// Around the tiles and between them.
const GAP: i32 = 12;
/// The small tiles under the large one in speaker view.
const STRIP_HEIGHT: i32 = HEIGHT / 5;
/// Space between the camera over a shared screen and the tile's edges.
pub const PIP_MARGIN: i32 = 10;
/// The live picture's layers are drawn this many lines tall, as the stage
/// itself looks, and scaled up to the canvas.
pub const LAYER_LINES: i32 = 720;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

impl Rect {
    /// The part of it on the canvas.
    fn on_canvas(self) -> Option<Self> {
        let (x0, y0) = (self.x.max(0), self.y.max(0));
        let (x1, y1) = ((self.x + self.width).min(WIDTH), (self.y + self.height).min(HEIGHT));
        (x1 > x0 && y1 > y0).then_some(Self { x: x0, y: y0, width: x1 - x0, height: y1 - y0 })
    }
}

/// The whole canvas: a shared screen shown alone.
pub const CANVAS: Rect = Rect { x: 0, y: 0, width: WIDTH, height: HEIGHT };

/// Grid tiles per line for `count` people.
pub fn per_line(count: usize) -> usize {
    match count {
        0..=1 => 1,
        2..=4 => 2,
        5..=9 => 3,
        _ => 4,
    }
}

/// Where the camera floats over a shared screen in a tile of `width` by
/// `height`: under a third of the tile across, at `(x, y)` of the free room.
/// It grows with the tile, so a larger tile asks for a sharper camera. An
/// `upright` picture (a phone's) keeps the height and takes less width.
pub fn pip_place(width: i32, height: i32, (x, y): (f64, f64), upright: bool) -> (i32, i32, i32, i32) {
    let fits = (height - 2 * PIP_MARGIN).max(0) * 16 / 9;
    let w = (width * 30 / 100).min(fits).max(96.min(width));
    let h = w * 9 / 16;
    let w = if upright { h * 9 / 16 } else { w };
    let free = |all: i32, own: i32| f64::from((all - own - 2 * PIP_MARGIN).max(0));
    (PIP_MARGIN + (x * free(width, w)) as i32, PIP_MARGIN + (y * free(height, h)) as i32, w, h)
}

/// `pip_place` in a live tile, sized as on a stage `LAYER_LINES` tall, so
/// it keeps its place beside the layers' borders and names.
pub fn live_pip_place(width: i32, height: i32, pip: (f64, f64), upright: bool) -> (i32, i32, i32, i32) {
    let up = |v: i32| v * HEIGHT / LAYER_LINES;
    let down = |v: i32| v * LAYER_LINES / HEIGHT;
    let (x, y, w, h) = pip_place(down(width), down(height), pip, upright);
    (up(x), up(y), up(w), up(h))
}

/// The largest 16:9 rectangle inside `area`, centered in it.
fn fit_16_9(area: Rect) -> Rect {
    let width = area.width.min(area.height * 16 / 9).max(0);
    let height = width * 9 / 16;
    Rect { x: area.x + (area.width - width) / 2, y: area.y + (area.height - height) / 2, width, height }
}

/// The tiles' places on the canvas for `count` people, in their order: a
/// grid, or with `large` that one over a strip of the others (speaker view).
pub fn arrange(count: usize, large: Option<usize>) -> Vec<Rect> {
    let inner = Rect { x: GAP, y: GAP, width: WIDTH - 2 * GAP, height: HEIGHT - 2 * GAP };
    let count_i = i32::try_from(count).unwrap_or(i32::MAX);
    let Some(large) = large.filter(|&l| l < count && count > 1) else {
        let across = i32::try_from(per_line(count)).unwrap_or(1);
        let rows = ((count_i + across - 1) / across).max(1);
        let cell = fit_16_9(Rect {
            x: 0,
            y: 0,
            width: (inner.width - GAP * (across - 1)) / across,
            height: (inner.height - GAP * (rows - 1)) / rows,
        });
        let used_width = cell.width * across + GAP * (across - 1);
        let used_height = cell.height * rows + GAP * (rows - 1);
        let left = inner.x + (inner.width - used_width) / 2;
        let top = inner.y + (inner.height - used_height) / 2;
        return (0..count_i)
            .map(|i| {
                let (column, row) = (i % across, i / across);
                // A last row that isn't full is centered.
                let in_row = (count_i - row * across).min(across);
                let shift = (across - in_row) * (cell.width + GAP) / 2;
                Rect { x: left + shift + column * (cell.width + GAP), y: top + row * (cell.height + GAP), ..cell }
            })
            .collect();
    };
    let big = fit_16_9(Rect { height: inner.height - STRIP_HEIGHT - GAP, ..inner });
    // Everyone else in one row: narrower tiles when they don't fit.
    let others = count_i - 1;
    let small = fit_16_9(Rect { x: 0, y: 0, width: (inner.width - GAP * (others - 1)) / others, height: STRIP_HEIGHT });
    let left = inner.x + (inner.width - (others * (small.width + GAP) - GAP)) / 2;
    let strip_y = inner.y + inner.height - STRIP_HEIGHT + (STRIP_HEIGHT - small.height) / 2;
    let mut placed = 0;
    (0..count)
        .map(|i| {
            if i == large {
                return big;
            }
            let x = left + placed * (small.width + GAP);
            placed += 1;
            Rect { x, y: strip_y, ..small }
        })
        .collect()
}

/// One person on the canvas: their shared screen fills the tile,
/// letterboxed, under their camera; or their camera fills it, an upright
/// one whole.
pub struct Tile {
    pub ip: String,
    pub rect: Rect,
    pub camera: bool,
    /// Our own screen shows this window, our camera in it: not twice.
    pub me: bool,
    /// Where their camera floats over the screen (`pip_place`'s fractions).
    pub pip: (f64, f64),
    /// Their camera's picture is taller than wide.
    pub upright: bool,
}

/// The room as the stream shows it, until it changes.
pub struct Scene {
    tiles: Vec<Tile>,
    /// Under the pictures: RGBA, opaque, the whole canvas.
    under: Bytes,
    /// Over the pictures: RGBA, not premultiplied, the whole canvas.
    over: Bytes,
    /// Where `over` covers anything, so the rest is never blended.
    over_rects: Vec<Rect>,
    /// A video in the room's place.
    video: Option<Newest>,
}

/// Side of the squares `over` is looked through in, for what it covers.
const BLOCK: i32 = 16;

impl Scene {
    /// `under` and `over` are the canvas's size in RGBA, not premultiplied.
    pub fn new(tiles: Vec<Tile>, under: Bytes, over: Bytes) -> Self {
        let row = WIDTH as usize * 4;
        let mut over_rects = Vec::new();
        if over.len() == row * HEIGHT as usize {
            for top in (0..HEIGHT).step_by(BLOCK as usize) {
                let height = BLOCK.min(HEIGHT - top);
                let covers = |left: i32| {
                    (top..top + height).any(|y| {
                        let start = y as usize * row + left as usize * 4;
                        over[start..start + BLOCK.min(WIDTH - left) as usize * 4].as_chunks::<4>().0.iter().any(|px| px[3] != 0)
                    })
                };
                let mut run: Option<Rect> = None;
                for left in (0..WIDTH).step_by(BLOCK as usize) {
                    let width = BLOCK.min(WIDTH - left);
                    match (covers(left), run.as_mut()) {
                        (true, Some(r)) => r.width += width,
                        (true, None) => run = Some(Rect { x: left, y: top, width, height }),
                        (false, _) => over_rects.extend(run.take()),
                    }
                }
                over_rects.extend(run);
            }
        }
        Self { tiles, under, over, over_rects, video: None }
    }

    /// Nothing yet: a black canvas.
    pub fn empty() -> Self {
        Self { tiles: Vec::new(), under: Bytes::from_static(&[]), over: Bytes::from_static(&[]), over_rects: Vec::new(), video: None }
    }

    /// The newest picture of a video alone, whole, on black.
    pub fn of_video(newest: Newest) -> Self {
        Self { video: Some(newest), ..Self::empty() }
    }

    /// `under` and `over` as pictures, each when it covers the canvas.
    pub fn layers(&self) -> (Option<Picture>, Option<Picture>) {
        let stride = WIDTH as usize * 4;
        let layer = |data: &Bytes| {
            (data.len() == stride * HEIGHT as usize).then(|| Picture { width: WIDTH as u32, height: HEIGHT as u32, stride, data: data.clone() })
        };
        (layer(&self.under), layer(&self.over).filter(|_| !self.over_rects.is_empty()))
    }

    /// Everyone's newest pictures in their places, the lowest first.
    pub fn placed(&self, screens: &HashMap<String, Picture>) -> Vec<Placed> {
        let mut placed = Vec::new();
        if let Some(video) = &self.video {
            let picture = video.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone();
            placed.extend(picture.and_then(|picture| Placed::new(Shown::Video, picture, CANVAS, Fit::Contain)));
        }
        for tile in &self.tiles {
            let camera = if tile.camera { super::camera::frame(&tile.ip) } else { None };
            let camera = camera.map(|f| Picture { width: f.width, height: f.height, stride: f.stride, data: f.data });
            let screen = screens.get(&tile.ip);
            if let Some(screen) = screen {
                placed.extend(Placed::new(Shown::Screen(tile.ip.clone()), screen.clone(), tile.rect, Fit::Contain));
            }
            let camera_place = match screen {
                Some(_) if tile.me => None,
                Some(_) => {
                    let (x, y, width, height) = live_pip_place(tile.rect.width, tile.rect.height, tile.pip, tile.upright);
                    Some(Rect { x: tile.rect.x + x, y: tile.rect.y + y, width, height })
                }
                None => Some(tile.rect),
            };
            if let (Some(camera), Some(place)) = (camera, camera_place) {
                let how = if camera.height > camera.width { Fit::Contain } else { Fit::Cover };
                placed.extend(Placed::new(Shown::Camera(tile.ip.clone()), camera, place, how));
            }
        }
        placed
    }
}

/// A picture to scale in: RGBA rows of `stride` bytes.
#[derive(Clone)]
pub struct Picture {
    pub width: u32,
    pub height: u32,
    pub stride: usize,
    pub data: Bytes,
}

/// The newest shared-screen frame per person, as their tile got it.
pub type Screens = Arc<Mutex<HashMap<String, Picture>>>;

/// Whose picture it is, and which of theirs.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Shown {
    Screen(String),
    Camera(String),
    Video,
}

/// A picture on the canvas: its part `from` scaled into `to`.
pub struct Placed {
    pub what: Shown,
    pub picture: Picture,
    pub from: Rect,
    pub to: Rect,
}

impl Placed {
    /// None for a picture without its pixels, or off the canvas.
    fn new(what: Shown, picture: Picture, place: Rect, how: Fit) -> Option<Self> {
        let (width, height) = (i32::try_from(picture.width).ok()?, i32::try_from(picture.height).ok()?);
        if width == 0 || height == 0 || picture.data.len() < picture.stride * picture.height as usize {
            return None;
        }
        let (from, to) = fit(width, height, place, how);
        // A place is only ever partly off by rounding.
        Some(Self { what, picture, from, to: to.on_canvas()? })
    }
}

/// How a picture takes its place.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Fit {
    /// Fills the place, its overflow cut off (a wide camera).
    Cover,
    /// Whole inside the place, centered (a screen, an upright camera).
    Contain,
}

/// The part of a `width` by `height` picture shown, and where, for `place`.
fn fit(width: i32, height: i32, place: Rect, how: Fit) -> (Rect, Rect) {
    let whole = Rect { x: 0, y: 0, width, height };
    // Wider than the place, compared without rounding.
    let wider = i64::from(width) * i64::from(place.height) > i64::from(height) * i64::from(place.width);
    let scaled = |a: i32, b: i32, c: i32| i32::try_from(i64::from(a) * i64::from(b) / i64::from(c.max(1))).unwrap_or(a);
    match (how, wider) {
        (Fit::Cover, true) => {
            let shown = scaled(height, place.width, place.height);
            (Rect { x: (width - shown) / 2, width: shown, ..whole }, place)
        }
        (Fit::Cover, false) => {
            let shown = scaled(width, place.height, place.width);
            (Rect { y: (height - shown) / 2, height: shown, ..whole }, place)
        }
        (Fit::Contain, true) => {
            let tall = scaled(height, place.width, width);
            (whole, Rect { y: place.y + (place.height - tall) / 2, height: tall, ..place })
        }
        (Fit::Contain, false) => {
            let wide = scaled(width, place.height, height);
            (whole, Rect { x: place.x + (place.width - wide) / 2, width: wide, ..place })
        }
    }
}

fn rgba_info(width: u32, height: u32, stride: i32) -> Option<gst_video::VideoInfo> {
    gst_video::VideoInfo::builder(gst_video::VideoFormat::Rgba, width, height).stride(&[stride]).build().ok()
}

/// The cameras' and screens' format: the scaler only scales them in, and
/// one converting formats would write whole rows, over its neighbors.
pub const FORMAT: gst_video::VideoFormat = gst_video::VideoFormat::Rgba;

fn canvas_info() -> Option<gst_video::VideoInfo> {
    gst_video::VideoInfo::builder(FORMAT, WIDTH as u32, HEIGHT as u32).build().ok()
}

/// What a scaler was made for: the picture's size and stride, its part shown and its place.
type ScalerKey = (u32, u32, usize, Rect, Rect);

/// Paints scenes on the CPU, keeping a scaler per picture size and place.
#[derive(Default)]
pub struct Painter {
    scalers: HashMap<ScalerKey, gst_video::VideoConverter>,
}

impl Painter {
    /// One frame of `scene` with each person's newest pictures.
    pub fn paint(&mut self, scene: &Scene, screens: &HashMap<String, Picture>) -> Option<gst::Buffer> {
        let canvas = canvas_info()?;
        let mut buffer = gst::Buffer::with_size(canvas.size()).ok()?;
        let mut used = Vec::new();
        {
            let out = buffer.get_mut()?;
            let mut frame = gst_video::VideoFrameRef::from_buffer_ref_writable(out, &canvas).ok()?;
            let plane = frame.plane_data_mut(0).ok()?;
            if scene.under.len() == plane.len() {
                plane.copy_from_slice(&scene.under);
            } else {
                plane.fill(0);
            }
            for placed in scene.placed(screens) {
                used.push(self.scale(&placed, &mut frame));
            }
            let plane = frame.plane_data_mut(0).ok()?;
            for rect in scene.over_rects.iter().filter_map(|r| r.on_canvas()) {
                blend_over(plane, &scene.over, rect);
            }
        }
        // A scaler not used this frame belongs to a picture or place gone.
        self.scalers.retain(|key, _| used.contains(&Some(*key)));
        Some(buffer)
    }

    /// Scale `placed` into `frame`; the scaler's key, once it drew.
    fn scale(&mut self, placed: &Placed, frame: &mut gst_video::VideoFrameRef<&mut gst::BufferRef>) -> Option<ScalerKey> {
        let Placed { picture, from, to, .. } = placed;
        let input = rgba_info(picture.width, picture.height, i32::try_from(picture.stride).ok()?)?;
        let key = (picture.width, picture.height, picture.stride, *from, *to);
        if let std::collections::hash_map::Entry::Vacant(slot) = self.scalers.entry(key) {
            let mut config = gst_video::VideoConverterConfig::new();
            config.set_src_x(from.x);
            config.set_src_y(from.y);
            config.set_src_width(Some(from.width));
            config.set_src_height(Some(from.height));
            config.set_dest_x(to.x);
            config.set_dest_y(to.y);
            config.set_dest_width(Some(to.width));
            config.set_dest_height(Some(to.height));
            config.set_fill_border(false);
            config.set_threads(1);
            let scaler = gst_video::VideoConverter::new(&input, &canvas_info()?, Some(config)).ok()?;
            slot.insert(scaler);
        }
        let source = gst::Buffer::from_slice(picture.data.clone());
        let source = gst_video::VideoFrameRef::from_buffer_ref_readable(source.as_ref(), &input).ok()?;
        self.scalers.get(&key)?.frame_ref(&source, frame);
        Some(key)
    }
}

/// Lay `over` on `canvas` (both the whole canvas) within `rect`.
fn blend_over(canvas: &mut [u8], over: &[u8], rect: Rect) {
    let row = WIDTH as usize * 4;
    if over.len() < row * HEIGHT as usize || canvas.len() < over.len() {
        return;
    }
    for y in rect.y..rect.y + rect.height {
        let start = y as usize * row + rect.x as usize * 4;
        let end = start + rect.width as usize * 4;
        for (to, from) in canvas[start..end].as_chunks_mut::<4>().0.iter_mut().zip(over[start..end].as_chunks::<4>().0) {
            let alpha = u16::from(from[3]);
            if alpha == 0 {
                continue;
            }
            for (to, from) in to[..3].iter_mut().zip(from) {
                *to = ((u16::from(*from) * alpha + u16::from(*to) * (255 - alpha) + 127) / 255) as u8;
            }
        }
    }
}

/// Hands the newest `scene` with `screens` to `draw` `rate` times a second,
/// counted from `first`, from a thread of its own, until `stop`.
pub fn paint_live(
    scene: Arc<Mutex<Arc<Scene>>>,
    screens: Screens,
    rate: u32,
    first: Instant,
    stop: Arc<AtomicBool>,
    mut draw: impl FnMut(&Scene, &HashMap<String, Picture>) + Send + 'static,
) -> std::io::Result<std::thread::JoinHandle<()>> {
    std::thread::Builder::new().name("live picture".into()).spawn(move || {
        let every = Duration::from_secs(1) / rate.max(1);
        let mut next = first;
        while !stop.load(Ordering::Relaxed) {
            let current = scene.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone();
            let newest = screens.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone();
            draw(&current, &newest);
            next += every;
            let now = Instant::now();
            // Behind (a busy machine): the frames missed are gone, not a burst.
            while next + every < now {
                next += every;
            }
            std::thread::sleep(next.saturating_duration_since(now));
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tiles_fill_the_canvas() {
        // One person: 1896 by 1056 inside the gap holds 16:9 by its height
        // (1056 * 16 / 9 = 1877, 1877 * 9 / 16 = 1055), centered across.
        let alone = arrange(1, None)[0];
        assert_eq!((alone.width, alone.height), (1877, 1055));
        assert_eq!(alone.x, GAP + (1896 - 1877) / 2, "centered: {alone:?}");
        for count in 1..=12 {
            for large in [None, Some(0), Some(count - 1)] {
                let tiles = arrange(count, large);
                assert_eq!(tiles.len(), count, "{count} people, large {large:?}");
                for (i, t) in tiles.iter().enumerate() {
                    assert!(t.width > 0 && t.height > 0, "{count}, {large:?}: tile {i} empty");
                    assert!((t.width * 9 / 16 - t.height).abs() <= 1, "{count}, {large:?}: tile {i} not 16:9: {t:?}");
                    assert!(t.on_canvas() == Some(*t), "{count}, {large:?}: tile {i} off the canvas: {t:?}");
                }
                for (i, a) in tiles.iter().enumerate() {
                    for b in &tiles[i + 1..] {
                        let apart = a.x + a.width <= b.x || b.x + b.width <= a.x || a.y + a.height <= b.y || b.y + b.height <= a.y;
                        assert!(apart, "{count}, {large:?}: {a:?} over {b:?}");
                    }
                }
            }
        }
        let speaker = arrange(3, Some(1));
        assert!(speaker[1].height > speaker[0].height * 2, "the large one is large: {speaker:?}");
        // Three in a 2x2 grid: the last row's one is centered.
        let three = arrange(3, None);
        assert_eq!(three[2].x * 2 + three[2].width, WIDTH, "{three:?}");
    }

    /// Expected values worked by hand from each picture's and place's sides.
    #[test]
    fn pictures_fit_their_place() {
        let place = Rect { x: 10, y: 20, width: 160, height: 90 };
        // A 4:3 camera fills a 16:9 place, its top and bottom cut.
        assert_eq!(fit(640, 480, place, Fit::Cover), (Rect { x: 0, y: 60, width: 640, height: 360 }, place));
        // A tall one covers by its middle rows; a wide screen sits whole between bars.
        assert_eq!(fit(1080, 1920, place, Fit::Cover).0, Rect { x: 0, y: 656, width: 1080, height: 607 });
        assert_eq!(fit(2560, 1080, place, Fit::Contain), (Rect { x: 0, y: 0, width: 2560, height: 1080 }, Rect { x: 10, y: 31, width: 160, height: 67 }));
        assert_eq!(fit(1080, 1080, place, Fit::Contain).1, Rect { x: 45, y: 20, width: 90, height: 90 });
    }

    /// A screen lands in its tile, a name lies over it, and a tile without
    /// a picture keeps what lies under it.
    #[test]
    fn frame_paints_pictures_between_layers() {
        gst::init().expect("GStreamer");
        let canvas = (WIDTH * HEIGHT * 4) as usize;
        let under = [10u8, 20, 30, 255].repeat(canvas / 4);
        let mut over = vec![0u8; canvas];
        let name = Rect { x: 20, y: 300, width: 40, height: 10 };
        for y in name.y..name.y + name.height {
            for x in name.x..name.x + name.width {
                let o = ((y * WIDTH + x) * 4) as usize;
                over[o..o + 4].copy_from_slice(&[0, 0, 0, 128]);
            }
        }
        let tiles = arrange(2, None);
        let green = Picture { width: 64, height: 36, stride: 64 * 4, data: Bytes::from_owned([0u8, 200, 0, 255].repeat(64 * 36)) };
        let screens = HashMap::from([("a".to_string(), green)]);
        let scene = Scene::new(
            vec![
                Tile { ip: "a".into(), rect: tiles[0], camera: false, me: false, pip: (0.0, 0.0), upright: false },
                Tile { ip: "b".into(), rect: tiles[1], camera: false, me: false, pip: (0.0, 0.0), upright: false },
            ],
            Bytes::from_owned(under),
            Bytes::from_owned(over),
        );
        // The name's 16-pixel squares: x 16..64, y 288..320.
        assert_eq!(scene.over_rects, vec![Rect { x: 16, y: 288, width: 48, height: 16 }, Rect { x: 16, y: 304, width: 48, height: 16 }]);
        let buffer = Painter::default().paint(&scene, &screens).expect("a frame");
        let map = buffer.map_readable().expect("readable");
        let at = |x: i32, y: i32| {
            let o = ((y * WIDTH + x) * 4) as usize;
            [map[o], map[o + 1], map[o + 2], map[o + 3]]
        };
        let middle = |r: Rect| (r.x + r.width / 2, r.y + r.height / 2);
        let (ax, ay) = middle(tiles[0]);
        assert_eq!(at(ax, ay), [0, 200, 0, 255], "the screen fills its tile");
        let (bx, by) = middle(tiles[1]);
        assert_eq!(at(bx, by), [10, 20, 30, 255], "no picture: what lies under shows");
        assert_eq!(at(GAP / 2, GAP / 2), [10, 20, 30, 255], "the background between tiles");
        // Half-transparent black over green: half the green stays.
        assert_eq!(at(name.x + 1, name.y + 1), [0, 100, 0, 255], "the name lies over the picture");
    }

    #[test]
    fn upright_camera_shows_whole() {
        for (ip, width, height) in [("upright-phone", 540u32, 960u32), ("wide-webcam", 960, 540)] {
            super::super::camera::preview_picture(ip, width, height, Bytes::from_owned(vec![0u8; (width * height * 4) as usize]));
        }
        let place = Rect { x: 0, y: 0, width: 1000, height: 900 };
        let tile = |ip: &str, upright: bool| Tile { ip: ip.into(), rect: place, camera: true, me: false, pip: (0.0, 0.0), upright };
        let scene = Scene::new(vec![tile("upright-phone", true), tile("wide-webcam", false)], Bytes::from_static(&[]), Bytes::from_static(&[]));
        let shown: Vec<_> = scene.placed(&HashMap::new()).iter().map(|p| (p.from.width, p.from.height, p.to.width, p.to.height)).collect();
        assert_eq!(shown[0], (540, 960, 506, 900), "whole, as tall as the tile");
        assert_eq!(shown[1], (600, 540, 1000, 900), "fills the tile, its sides cut");
        let (_, _, width, height) = pip_place(1600, 900, (0.0, 0.0), true);
        assert_eq!((width, height), (151, 270), "9:16 over a screen too");
    }
}
