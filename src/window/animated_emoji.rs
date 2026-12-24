//! Noto's animated emoji (reactions/, CC BY 4.0, see reactions/NOTICE.txt):
//! over and over in the reactions offered on a message; once, when it comes on
//! screen or under the pointer, for an emoji sent alone and in the picker.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::{Duration, Instant, SystemTime};

use gtk4::gdk_pixbuf::prelude::*;
use gtk4::gdk_pixbuf::PixbufAnimation;
use gtk4::{gio, glib, prelude::*};

use big_gtk_kit::timer::OnceTimer;

/// The reactions offered on a message, in order; each is in [`ANIMATED`].
pub const REACTIONS: [&str; 10] = ["❤️", "👍", "👀", "🙏", "🤓", "😢", "😂", "🔥", "🎉", "👏"];

/// Each emoji and its WebP animation (gdk-pixbuf decodes it through glycin).
static ANIMATED: [(&str, &[u8]); 50] = [
    ("❤️", include_bytes!("reactions/2764_fe0f.webp")),
    ("👍", include_bytes!("reactions/1f44d.webp")),
    ("👀", include_bytes!("reactions/1f440.webp")),
    ("🙏", include_bytes!("reactions/1f64f.webp")),
    ("🤓", include_bytes!("reactions/1f913.webp")),
    ("😢", include_bytes!("reactions/1f622.webp")),
    ("😂", include_bytes!("reactions/1f602.webp")),
    ("🔥", include_bytes!("reactions/1f525.webp")),
    ("🎉", include_bytes!("reactions/1f389.webp")),
    ("👏", include_bytes!("reactions/1f44f.webp")),
    ("😊", include_bytes!("reactions/1f60a.webp")),
    ("😁", include_bytes!("reactions/1f601.webp")),
    ("😄", include_bytes!("reactions/1f604.webp")),
    ("😅", include_bytes!("reactions/1f605.webp")),
    ("🤣", include_bytes!("reactions/1f923.webp")),
    ("😉", include_bytes!("reactions/1f609.webp")),
    ("😍", include_bytes!("reactions/1f60d.webp")),
    ("🥰", include_bytes!("reactions/1f970.webp")),
    ("😘", include_bytes!("reactions/1f618.webp")),
    ("😎", include_bytes!("reactions/1f60e.webp")),
    ("🤔", include_bytes!("reactions/1f914.webp")),
    ("🤗", include_bytes!("reactions/1f917.webp")),
    ("😏", include_bytes!("reactions/1f60f.webp")),
    ("😴", include_bytes!("reactions/1f634.webp")),
    ("🙄", include_bytes!("reactions/1f644.webp")),
    ("😭", include_bytes!("reactions/1f62d.webp")),
    ("😱", include_bytes!("reactions/1f631.webp")),
    ("😡", include_bytes!("reactions/1f621.webp")),
    ("🥺", include_bytes!("reactions/1f97a.webp")),
    ("🤯", include_bytes!("reactions/1f92f.webp")),
    ("🥳", include_bytes!("reactions/1f973.webp")),
    ("😇", include_bytes!("reactions/1f607.webp")),
    ("🤪", include_bytes!("reactions/1f92a.webp")),
    ("😋", include_bytes!("reactions/1f60b.webp")),
    ("😳", include_bytes!("reactions/1f633.webp")),
    ("😬", include_bytes!("reactions/1f62c.webp")),
    ("😐", include_bytes!("reactions/1f610.webp")),
    ("🤮", include_bytes!("reactions/1f92e.webp")),
    ("🤩", include_bytes!("reactions/1f929.webp")),
    ("💩", include_bytes!("reactions/1f4a9.webp")),
    ("👎", include_bytes!("reactions/1f44e.webp")),
    ("👋", include_bytes!("reactions/1f44b.webp")),
    ("💪", include_bytes!("reactions/1f4aa.webp")),
    ("👌", include_bytes!("reactions/1f44c.webp")),
    ("🤞", include_bytes!("reactions/1f91e.webp")),
    ("🚀", include_bytes!("reactions/1f680.webp")),
    ("💔", include_bytes!("reactions/1f494.webp")),
    ("💯", include_bytes!("reactions/1f4af.webp")),
    ("✨", include_bytes!("reactions/2728.webp")),
    ("✅", include_bytes!("reactions/2705.webp")),
];

/// Every emoji with an animation.
pub fn all() -> impl Iterator<Item = &'static str> {
    ANIMATED.iter().map(|(emoji, _)| *emoji)
}

/// The entry of `emoji`, written with or without the mark that asks for its color form.
fn find(emoji: &str) -> Option<(&'static str, &'static [u8])> {
    fn plain(emoji: &str) -> impl Iterator<Item = char> + '_ {
        emoji.chars().filter(|c| *c != '\u{fe0f}')
    }
    ANIMATED.iter().find(|(e, _)| plain(e).eq(plain(emoji))).copied()
}

/// How long a WebP animation takes to play once: the sum of its frames' (ANMF) durations.
fn length(webp: &[u8]) -> Duration {
    let mut ms = 0;
    let mut chunks = webp.get(12..).unwrap_or_default();
    while let Some((head, rest)) = chunks.split_first_chunk::<8>() {
        let size = u32::from_le_bytes([head[4], head[5], head[6], head[7]]) as usize;
        if let (b"ANMF", Some(&[a, b, c])) = (&head[..4], rest.get(12..15)) {
            ms += u64::from(u32::from_le_bytes([a, b, c, 0]));
        }
        // Chunks are padded to an even size.
        chunks = rest.get(size.next_multiple_of(2)..).unwrap_or_default();
    }
    Duration::from_millis(ms)
}

/// Opened again for each time it plays: gdk-pixbuf keeps every frame shown for
/// as long as the animation lives, 4 MB for one emoji.
fn open(emoji: &str, webp: &'static [u8]) -> Option<PixbufAnimation> {
    let stream = gio::MemoryInputStream::from_bytes(&glib::Bytes::from_static(webp));
    // allow-noisy-log: an emoji left static says why, as the rest of the app reports failures.
    PixbufAnimation::from_stream(&stream, gio::Cancellable::NONE)
        .inspect_err(|e| eprintln!("[biglace] animated emoji {emoji}: {e}"))
        .ok()
}

fn picture(emoji: &str, size: i32) -> gtk4::Image {
    let picture = gtk4::Image::builder().pixel_size(size).build();
    picture.update_property(&[gtk4::accessible::Property::Label(emoji)]);
    picture
}

/// `emoji` at `size` pixels: animated while mapped, as text where it has no
/// animation or it can't be decoded.
pub fn build(emoji: &'static str, size: i32) -> gtk4::Widget {
    let Some(animation) = find(emoji).and_then(|(emoji, webp)| open(emoji, webp)) else {
        return gtk4::Label::new(Some(emoji)).upcast();
    };
    let picture = picture(emoji, size);
    picture.connect_map(move |picture| play(picture, &animation, None, || {}));
    picture.upcast()
}

/// `emoji` at `size` pixels, played once when it first comes into view (`seen`
/// says it did) and again under the pointer; none where it has no animation to play.
pub fn once(emoji: &str, size: i32, seen: Rc<Cell<bool>>) -> Option<gtk4::Widget> {
    let (emoji, webp) = playable(emoji)?;
    let picture = picture(emoji, size);
    // The first frame, for whenever it isn't playing.
    let still = super::texture_from_pixbuf(&open(emoji, webp)?.iter(None).pixbuf());
    picture.set_paintable(Some(&still));
    let playing = Rc::new(Cell::new(false));
    let start = Rc::new(move |picture: &gtk4::Image| {
        if playing.get() {
            return;
        }
        if let Some(animation) = open(emoji, webp) {
            playing.set(true);
            let (playing, still, shown) = (playing.clone(), still.clone(), picture.downgrade());
            play(picture, &animation, Some(length(webp)), move || {
                playing.set(false);
                if let Some(picture) = shown.upgrade() {
                    picture.set_paintable(Some(&still));
                }
            });
        }
    });
    let pointer = gtk4::EventControllerMotion::new();
    {
        let start = start.clone();
        pointer.connect_enter(move |pointer, _, _| {
            if let Some(picture) = pointer.widget().and_downcast::<gtk4::Image>() {
                start(&picture);
            }
        });
    }
    picture.add_controller(pointer);
    let watch = Rc::new(RefCell::new(None));
    {
        let watch = watch.clone();
        picture.connect_map(move |picture| {
            if seen.get() {
                return;
            }
            let (start, seen, watching) = (start.clone(), seen.clone(), Rc::downgrade(&watch));
            *watch.borrow_mut() = Watch::new(picture, move |picture| {
                seen.set(true);
                if let Some(watch) = watching.upgrade() {
                    watch.take();
                }
                start(picture);
            });
        });
    }
    picture.connect_unmap(move |_| {
        watch.take();
    });
    Some(picture.upcast())
}

/// Play `emoji` once over `cell`, in place of its text.
pub fn play_over(cell: &gtk4::Overlay, emoji: &str, size: i32) {
    let Some(text) = cell.child().filter(|text| text.opacity() > 0.0) else { return };
    let Some((emoji, webp)) = playable(emoji) else { return };
    let Some(animation) = open(emoji, webp) else { return };
    // The text under it is what a screen reader reads.
    let picture = gtk4::Image::builder().pixel_size(size).can_target(false).accessible_role(gtk4::AccessibleRole::Presentation).build();
    cell.add_overlay(&picture);
    text.set_opacity(0.0);
    let shown = picture.downgrade();
    play(&picture, &animation, Some(length(webp)), move || {
        let cell = shown.upgrade().and_then(|picture| picture.parent()).and_downcast::<gtk4::Overlay>();
        if let Some(cell) = cell {
            stop_over(&cell);
        }
    });
}

/// Show the text of `cell` again, whatever was playing over it.
pub fn stop_over(cell: &gtk4::Overlay) {
    let Some(text) = cell.child() else { return };
    while let Some(picture) = cell.last_child().filter(|last| *last != text) {
        cell.remove_overlay(&picture);
    }
    text.set_opacity(1.0);
}

/// The entry of `emoji`, unless the desktop asks for no animations.
fn playable(emoji: &str) -> Option<(&'static str, &'static [u8])> {
    let moves = gtk4::Settings::default().is_none_or(|settings| settings.is_gtk_enable_animations());
    find(emoji).filter(|_| moves)
}

/// Whether the middle of `picture` is inside the visible part of `scroll`.
fn in_view(picture: &gtk4::Image, scroll: &gtk4::ScrolledWindow) -> bool {
    let middle = picture.compute_point(scroll, &gtk4::graphene::Point::new(0.0, picture.height() as f32 / 2.0));
    picture.is_mapped() && picture.height() > 0 && middle.is_some_and(|at| (0.0..=scroll.height() as f32).contains(&at.y()))
}

/// Longer than a conversation takes to open and scroll to its end.
const SETTLED: Duration = Duration::from_millis(300);

/// Waits for a picture to be in the visible part of what scrolls it, until dropped.
struct Watch {
    adjustment: gtk4::Adjustment,
    handlers: [Option<glib::SignalHandlerId>; 2],
    settled: OnceTimer,
}

impl Watch {
    /// Run `f` each time the scrolling settles with `picture` in view; at once where nothing scrolls it.
    fn new(picture: &gtk4::Image, f: impl Fn(&gtk4::Image) + 'static) -> Option<Self> {
        let Some(scroll) = picture.ancestor(gtk4::ScrolledWindow::static_type()).and_downcast::<gtk4::ScrolledWindow>() else {
            f(picture);
            return None;
        };
        let adjustment = scroll.vadjustment();
        let settled = OnceTimer::new();
        let look = {
            let (picture, scroll, settled, f) = (picture.downgrade(), scroll.downgrade(), settled.clone(), Rc::new(f));
            Rc::new(move || {
                let (picture, scroll, f) = (picture.clone(), scroll.clone(), f.clone());
                settled.arm(SETTLED, move || {
                    if let (Some(picture), Some(scroll)) = (picture.upgrade(), scroll.upgrade()) {
                        if in_view(&picture, &scroll) {
                            f(&picture);
                        }
                    }
                });
            })
        };
        look();
        let resized = look.clone();
        let handlers = [
            Some(adjustment.connect_value_changed(move |_| look())),
            Some(adjustment.connect_changed(move |_| resized())),
        ];
        Some(Self { adjustment, handlers, settled })
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        self.settled.cancel();
        for handler in self.handlers.iter_mut().filter_map(Option::take) {
            self.adjustment.disconnect(handler);
        }
    }
}

/// Show each frame for its delay until `picture` is unmapped or `length` has
/// passed, then call `done`: nothing runs while it is hidden.
fn play(picture: &gtk4::Image, animation: &PixbufAnimation, length: Option<Duration>, done: impl Fn() + 'static) {
    let frames = animation.iter(None);
    let started = Instant::now();
    let weak = picture.downgrade();
    let step = move || -> Option<Duration> {
        let picture = weak.upgrade().filter(WidgetExt::is_mapped)?;
        if length.is_some_and(|length| started.elapsed() >= length) {
            return None;
        }
        frames.advance(SystemTime::now());
        picture.set_paintable(Some(&super::texture_from_pixbuf(&frames.pixbuf())));
        frames.delay_time()
    };
    fn schedule(step: Rc<dyn Fn() -> Option<Duration>>, done: Rc<dyn Fn()>) {
        match step() {
            Some(delay) => {
                glib::timeout_add_local_once(delay, move || schedule(step, done));
            }
            None => done(),
        }
    }
    schedule(Rc::new(step), Rc::new(done));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_animation_has_a_length() {
        // From the encoder's own frame list.
        assert_eq!(find("🚀").map(|(_, webp)| length(webp)), Some(Duration::from_millis(600)));
        for (emoji, webp) in ANIMATED {
            assert!((500..5000).contains(&length(webp).as_millis()), "{emoji}");
        }
        assert!(REACTIONS.iter().all(|r| find(r).is_some()));
    }

    #[test]
    fn color_mark_is_optional() {
        assert_eq!(find("❤").map(|(e, _)| e), Some("❤️"));
        assert!(find("🐧").is_none());
    }
}
