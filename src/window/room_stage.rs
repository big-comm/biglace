//! The room's video stage, Jitsi-style: everyone in a grid, or one person
//! large with the others in a strip below. A person's camera when it's on,
//! their photo otherwise, and the screen they share under a camera that can
//! be dragged anywhere; a meter on the right edge that follows their voice,
//! and their screen and pin actions on a bar that the bottom middle of the
//! tile reveals.

use gtk4::{gdk, glib, prelude::*};
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::time::{Duration, Instant};

use crate::remote::client;
use crate::room::{self, camera, MemberView};
use crate::tr;

/// What a tile's bar asks of the room.
#[derive(Clone, Copy)]
pub enum TileAction {
    /// Open their shared screen.
    Watch,
    /// Give them control of our screen, or take it back.
    Control,
}

type ActionHook = Rc<RefCell<Option<Box<dyn Fn(TileAction, &MemberView)>>>>;
type ArrangedHook = Rc<RefCell<Option<Box<dyn Fn(&Stage)>>>>;

/// Segments of the voice meter, all lit at the loudest voice.
const METER_SEGMENTS: u8 = 8;
/// A shared screen in a tile changes at most this often (about 15 times a
/// second); the window that watches it shows every frame.
const SCREEN_EVERY: Duration = Duration::from_millis(66);
/// Space between the camera over a shared screen and the tile's edges.
const PIP_MARGIN: i32 = 10;

/// One person on the stage.
struct Tile {
    ip: String,
    root: gtk4::Overlay,
    /// Their shared screen, filling the tile; the camera floats over it.
    screen: gtk4::Picture,
    /// The newest screen frame not yet shown, and when one last was.
    screen_next: RefCell<Option<client::Frame>>,
    screen_at: Cell<Option<Instant>>,
    picture: gtk4::Picture,
    photo: libadwaita::Avatar,
    muted: gtk4::Image,
    /// Their raised hand, top left.
    hand: gtk4::Label,
    badge: gtk4::Box,
    badge_icon: gtk4::Image,
    badge_label: gtk4::Label,
    /// The meter's capsule.
    capsule: gtk4::Box,
    meter: gtk4::DrawingArea,
    /// The voice level the meter shows: rises with the voice at once, falls gently.
    shown: Rc<Cell<f32>>,
    /// A tick callback runs on the meter until the voice settles.
    animating: Rc<Cell<bool>>,
    /// The bottom middle, where the actions show: there only when one applies.
    actions_area: gtk4::Box,
    btn_watch: gtk4::Button,
    btn_control: gtk4::Button,
    btn_pin: gtk4::ToggleButton,
    /// Shows the actions and the pin as the pointer, the keyboard and the state allow.
    show_chrome: Rc<dyn Fn()>,
    btn_full: gtk4::Button,
    /// Their camera on the whole screen, while it is there.
    full: Rc<glib::WeakRef<gtk4::Picture>>,
    view: Rc<RefCell<MemberView>>,
    /// Last picture shown (redraw only on a new one).
    serial: Cell<u64>,
}

impl Tile {
    fn new(m: &MemberView, actions: &ActionHook, pin: impl Fn(&str) + 'static) -> Rc<Self> {
        let picture = gtk4::Picture::builder()
            .content_fit(gtk4::ContentFit::Cover)
            .can_shrink(true)
            .hexpand(true)
            .vexpand(true)
            .visible(false)
            .build();
        let photo = libadwaita::Avatar::new(72, Some(&m.user), true);
        photo.set_halign(gtk4::Align::Center);
        photo.set_valign(gtk4::Align::Center);
        crate::avatars::bind(&photo, &m.user);
        // Sizes the tile: a picture keeps its aspect as the width changes.
        let frame = gtk4::Picture::builder()
            .paintable(&gdk::Paintable::new_empty(16, 9))
            .content_fit(gtk4::ContentFit::Fill)
            .can_shrink(true)
            .hexpand(true)
            .build();
        frame.add_css_class("stage-tile-back");
        let screen = gtk4::Picture::builder()
            .content_fit(gtk4::ContentFit::Contain)
            .can_shrink(true)
            .hexpand(true)
            .vexpand(true)
            .visible(false)
            .build();
        screen.add_css_class("stage-screen");
        let root = gtk4::Overlay::builder().accessible_role(gtk4::AccessibleRole::Group).focusable(true).build();
        root.add_css_class("stage-tile");
        root.set_overflow(gtk4::Overflow::Hidden);
        root.set_child(Some(&frame));
        root.add_overlay(&screen);
        root.add_overlay(&picture);
        root.add_overlay(&photo);
        picture.set_overflow(gtk4::Overflow::Hidden);
        // The camera over a shared screen, as fractions of the free room
        // across and down.
        let pip = Rc::new(Cell::new((0.0, 0.0)));
        {
            let (screen, picture, pip) = (screen.downgrade(), picture.downgrade(), pip.clone());
            root.connect_get_child_position(move |root, child| {
                let (screen, picture) = (screen.upgrade()?, picture.upgrade()?);
                if child != picture.upcast_ref::<gtk4::Widget>() || !screen.is_visible() {
                    return None;
                }
                let (x, y, width, height) = pip_place(root.width(), root.height(), pip.get());
                Some(gdk::Rectangle::new(x, y, width, height))
            });
        }
        // Over a shared screen the camera goes wherever it's dragged. The
        // tile follows the drag: the camera moves under the pointer.
        let drag = gtk4::GestureDrag::new();
        {
            let (tile, screen, camera, pip_start, from) =
                (root.downgrade(), screen.downgrade(), picture.downgrade(), pip.clone(), Rc::new(Cell::new((0.0, 0.0))));
            let start = from.clone();
            drag.connect_drag_begin(move |g, x, y| {
                let (Some(tile), Some(screen), Some(camera)) = (tile.upgrade(), screen.upgrade(), camera.upgrade()) else {
                    return;
                };
                let (px, py, w, h) = pip_place(tile.width(), tile.height(), pip_start.get());
                let on_camera = x >= f64::from(px) && x < f64::from(px + w) && y >= f64::from(py) && y < f64::from(py + h);
                if !screen.is_visible() || !camera.is_visible() || !on_camera {
                    g.set_state(gtk4::EventSequenceState::Denied);
                    return;
                }
                start.set(pip_start.get());
            });
            let (tile, pip) = (root.downgrade(), pip);
            drag.connect_drag_update(move |g, dx, dy| {
                let Some(tile) = tile.upgrade() else { return };
                g.set_state(gtk4::EventSequenceState::Claimed);
                let (_, _, width, height) = pip_place(tile.width(), tile.height(), (0.0, 0.0));
                let free = |all: i32, own: i32| f64::from((all - own - 2 * PIP_MARGIN).max(1));
                let (fx, fy) = from.get();
                pip.set((
                    (fx + dx / free(tile.width(), width)).clamp(0.0, 1.0),
                    (fy + dy / free(tile.height(), height)).clamp(0.0, 1.0),
                ));
                tile.queue_allocate();
            });
        }
        root.add_controller(drag);

        // Bottom left: their name with a small photo, and what they do with a screen.
        let corner = gtk4::Box::new(gtk4::Orientation::Horizontal, 6);
        corner.add_css_class("stage-corner");
        corner.set_halign(gtk4::Align::Start);
        corner.set_valign(gtk4::Align::End);
        corner.set_can_target(false);
        let name_pill = gtk4::Box::new(gtk4::Orientation::Horizontal, 6);
        name_pill.add_css_class("stage-name");
        let small = libadwaita::Avatar::new(20, Some(&m.user), true);
        crate::avatars::bind(&small, &m.user);
        let muted = gtk4::Image::from_icon_name("microphone-disabled-symbolic");
        muted.set_visible(false);
        let name = gtk4::Label::new(Some(&if m.me { format!("{} ({})", m.user, tr!("you")) } else { m.user.clone() }));
        name_pill.append(&small);
        name_pill.append(&name);
        name_pill.append(&muted);
        corner.append(&name_pill);
        let badge = gtk4::Box::new(gtk4::Orientation::Horizontal, 4);
        badge.add_css_class("screen-tag");
        badge.set_visible(false);
        let badge_icon = gtk4::Image::new();
        let badge_label = gtk4::Label::new(None);
        badge.append(&badge_icon);
        badge.append(&badge_label);
        corner.append(&badge);
        root.add_overlay(&corner);

        // Top right: this person alone, on the whole screen.
        let btn_full = gtk4::Button::builder()
            .icon_name("view-fullscreen-symbolic")
            .tooltip_text(tr!("Full screen"))
            .halign(gtk4::Align::End)
            .valign(gtk4::Align::Start)
            .css_classes(["stage-full"])
            .build();
        root.add_overlay(&btn_full);

        // Top left: their raised hand, and the pin, shown on hover or while pinned.
        let top_left = gtk4::Box::new(gtk4::Orientation::Horizontal, 6);
        top_left.add_css_class("stage-top-left");
        top_left.set_halign(gtk4::Align::Start);
        top_left.set_valign(gtk4::Align::Start);
        let hand = gtk4::Label::builder().label("✋").visible(false).css_classes(["stage-hand"]).build();
        hand.update_property(&[gtk4::accessible::Property::Label(&tr!("Hand raised"))]);
        let btn_pin = gtk4::ToggleButton::builder()
            .icon_name("view-pin-symbolic")
            .tooltip_text(tr!("Keep this person large, whoever speaks"))
            .visible(false)
            .css_classes(["stage-full"])
            .build();
        btn_pin.update_property(&[gtk4::accessible::Property::Label(&tr!("Pin"))]);
        top_left.append(&hand);
        top_left.append(&btn_pin);
        root.add_overlay(&top_left);

        // Right edge: the voice meter, in a capsule that reads over any picture.
        let meter = gtk4::DrawingArea::builder().content_width(8).content_height(72).can_target(false).build();
        meter.add_css_class("stage-meter");
        let shown = Rc::new(Cell::new(0.0_f32));
        {
            let shown = shown.clone();
            meter.set_draw_func(move |w, cr, width, height| draw_meter(w, cr, width, height, shown.get()));
        }
        let capsule = gtk4::Box::builder().halign(gtk4::Align::End).valign(gtk4::Align::Center).can_target(false).build();
        capsule.add_css_class("stage-meter-capsule");
        capsule.append(&meter);
        root.add_overlay(&capsule);

        // Bottom middle: the actions, while the pointer is there or the
        // keyboard is inside the tile.
        let bar = gtk4::Box::new(gtk4::Orientation::Horizontal, 6);
        bar.add_css_class("stage-actions");
        let button = |icon: &str, label: String| {
            gtk4::Button::builder()
                .child(&libadwaita::ButtonContent::builder().icon_name(icon).label(label).build())
                .visible(false)
                .build()
        };
        let btn_watch = button("video-display-symbolic", tr!("Watch"));
        let btn_control = button("input-mouse-symbolic", tr!("Give control"));
        for b in [&btn_watch, &btn_control] {
            bar.append(b);
        }
        let reveal = gtk4::Revealer::builder()
            .transition_type(gtk4::RevealerTransitionType::Crossfade)
            .child(&bar)
            .halign(gtk4::Align::Center)
            .valign(gtk4::Align::End)
            .vexpand(true)
            .build();
        let hot = gtk4::Box::new(gtk4::Orientation::Vertical, 0);
        hot.set_halign(gtk4::Align::Center);
        hot.set_valign(gtk4::Align::End);
        hot.set_size_request(240, 64);
        hot.append(&reveal);
        root.add_overlay(&hot);
        let (hovered, focused, pointer_in) = (Rc::new(Cell::new(false)), Rc::new(Cell::new(false)), Rc::new(Cell::new(false)));
        // The one place that shows the actions and the pin.
        let show: Rc<dyn Fn()> = {
            let (hovered, focused, pointer_in, root) = (hovered.clone(), focused.clone(), pointer_in.clone(), root.downgrade());
            let (hot, pin) = (hot.downgrade(), btn_pin.downgrade());
            Rc::new(move || {
                let Some(root) = root.upgrade() else { return };
                // Focus shows it only to the keyboard: a window opens with focus in a tile.
                let keyboard = root.root().and_downcast::<gtk4::Window>().is_some_and(|w| w.gets_focus_visible());
                let keyed = focused.get() && keyboard;
                if let Some(pin) = pin.upgrade() {
                    pin.set_visible(pin.is_active() || pointer_in.get() || keyed);
                }
                let acts = hot.upgrade().is_some_and(|h| h.get_visible());
                let on = acts && (hovered.get() || keyed);
                reveal.set_reveal_child(on);
                // The bar covers the name on a low tile.
                if on {
                    root.add_css_class("acting");
                } else {
                    root.remove_css_class("acting");
                }
            })
        };
        {
            let tile_motion = gtk4::EventControllerMotion::new();
            let (on, show_enter) = (pointer_in.clone(), show.clone());
            tile_motion.connect_enter(move |_, _, _| {
                on.set(true);
                show_enter();
            });
            let (on, show_leave) = (pointer_in, show.clone());
            tile_motion.connect_leave(move |_| {
                on.set(false);
                show_leave();
            });
            root.add_controller(tile_motion);
        }
        let motion = gtk4::EventControllerMotion::new();
        {
            let (hovered, show) = (hovered.clone(), show.clone());
            motion.connect_enter(move |_, _, _| {
                hovered.set(true);
                show();
            });
        }
        {
            let show = show.clone();
            motion.connect_leave(move |_| {
                hovered.set(false);
                show();
            });
        }
        hot.add_controller(motion);
        let focus = gtk4::EventControllerFocus::new();
        {
            let (focused, show) = (focused.clone(), show.clone());
            focus.connect_enter(move |_| {
                focused.set(true);
                show();
            });
        }
        {
            let show = show.clone();
            focus.connect_leave(move |_| {
                focused.set(false);
                show();
            });
        }
        root.add_controller(focus);

        let view = Rc::new(RefCell::new(m.clone()));
        let pin = Rc::new(pin);
        // Someone else's screen: a click makes it the large tile, or gives
        // the room back; only the full screen button leaves the window.
        if !m.me {
            screen.set_cursor_from_name(Some("pointer"));
            let click = gtk4::GestureClick::new();
            let (ip, pin) = (m.ip.clone(), pin.clone());
            // A double click counts once: it would pin and unpin at once.
            click.connect_released(move |_, n_press, _, _| {
                if n_press == 1 {
                    pin(&ip);
                }
            });
            screen.add_controller(click);
        }
        for (b, action) in [(&btn_watch, TileAction::Watch), (&btn_control, TileAction::Control)] {
            let (actions, view) = (actions.clone(), view.clone());
            b.connect_clicked(move |_| {
                let v = view.borrow().clone();
                if let Some(hook) = actions.borrow().as_ref() {
                    hook(action, &v);
                }
            });
        }
        {
            let ip = m.ip.clone();
            btn_pin.connect_clicked(move |_| pin(&ip));
        }
        let full = Rc::new(glib::WeakRef::new());
        {
            let (screen, picture, user, full) = (screen.downgrade(), picture.downgrade(), m.user.clone(), full.clone());
            btn_full.connect_clicked(move |b| {
                let (Some(screen), Some(picture)) = (screen.upgrade(), picture.upgrade()) else { return };
                if screen.is_visible() {
                    show_full(b, &screen, &user);
                } else {
                    full.set(Some(&show_full(b, &picture, &user)));
                }
            });
        }
        let tile = Rc::new(Self {
            ip: m.ip.clone(),
            root,
            screen,
            screen_next: RefCell::default(),
            screen_at: Cell::new(None),
            picture,
            photo,
            muted,
            hand,
            badge,
            badge_icon,
            badge_label,
            capsule,
            meter,
            shown,
            animating: Rc::default(),
            actions_area: hot,
            btn_watch,
            btn_control,
            btn_pin,
            show_chrome: show,
            btn_full,
            full,
            view,
            serial: Cell::new(0),
        });
        // The newest frame kept while the page was hidden.
        let weak = Rc::downgrade(&tile);
        tile.root.connect_map(move |_| {
            if let Some(tile) = weak.upgrade() {
                if tile.screen_next.borrow().is_some() {
                    tile.schedule_screen();
                }
            }
        });
        tile
    }

    fn update(&self, m: &MemberView) {
        *self.view.borrow_mut() = m.clone();
        self.muted.set_visible(m.muted);
        // The hand waves in once, as it goes up.
        let up = m.hand.is_some();
        if up != self.hand.get_visible() {
            self.hand.set_visible(up);
            if up {
                self.hand.add_css_class("raised");
            } else {
                self.hand.remove_css_class("raised");
            }
        }
        self.capsule.set_visible(!m.muted);
        if !m.camera {
            self.picture.set_visible(false);
            self.serial.set(0);
            self.place_camera();
        }
        let (icon, badge) = if !m.connected {
            ("content-loading-symbolic", tr!("connecting…"))
        } else if m.controlling {
            ("input-mouse-symbolic", tr!("In control"))
        } else if m.watching.is_some() {
            ("network-cellular-signal-excellent-symbolic", tr!("Watching"))
        } else if m.sharing {
            ("video-display-symbolic", tr!("Sharing screen"))
        } else {
            ("", String::new())
        };
        self.badge.set_visible(!badge.is_empty());
        self.badge_icon.set_icon_name(Some(icon));
        self.badge_label.set_text(&badge);
        self.btn_watch.set_visible(m.sharing && !m.me);
        self.btn_control.set_visible(m.watching.is_some());
        self.actions_area.set_visible(self.btn_watch.get_visible() || self.btn_control.get_visible());
        (self.show_chrome)();
        set_control_look(&self.btn_control, m.controlling);
        let voice = if m.muted {
            tr!("muted")
        } else if m.talking {
            tr!("talking")
        } else {
            tr!("quiet")
        };
        let hand = if m.hand.is_some() { tr!("hand raised") } else { String::new() };
        self.root.update_property(&[
            gtk4::accessible::Property::Label(&m.user),
            gtk4::accessible::Property::Description(&[voice, hand, badge].into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join(" · ")),
        ]);
    }

    fn set_pinned(&self, pinned: bool) {
        self.btn_pin.set_active(pinned);
        (self.show_chrome)();
    }

    /// Show a new camera picture, the speaking glow and the meter; returns
    /// whether they speak.
    fn refresh(self: &Rc<Self>) -> bool {
        let speaking = room::speaking(self.level());
        if speaking {
            self.root.add_css_class("speaking");
        } else {
            self.root.remove_css_class("speaking");
        }
        self.animate();
        if !self.view.borrow().camera {
            return speaking;
        }
        if !self.view.borrow().me {
            // Their camera's layer follows the largest size it is shown at.
            let tile = if self.picture.is_visible() { self.picture.height() } else { self.root.height() };
            let full = self.full.upgrade().map_or(0, |p| p.height() * p.scale_factor());
            let shown = (tile * self.root.scale_factor()).max(full);
            room::show_camera(&self.ip, u32::try_from(shown).unwrap_or(0));
        }
        if self.own_screen_shown() {
            return speaking;
        }
        let Some(f) = camera::frame(&self.ip) else { return speaking };
        if f.serial == self.serial.get() {
            return speaking;
        }
        self.serial.set(f.serial);
        let tex = gdk::MemoryTexture::new(f.width as i32, f.height as i32, gdk::MemoryFormat::R8g8b8a8, &f.data, f.stride);
        self.picture.set_paintable(Some(&tex));
        if !self.picture.get_visible() {
            self.picture.set_visible(true);
            self.place_camera();
        }
        speaking
    }

    /// The camera fills the tile, or floats over a shared screen; the photo
    /// shows when neither is there.
    fn place_camera(&self) {
        let on_screen = self.screen.get_visible();
        if self.own_screen_shown() {
            self.picture.set_visible(false);
            // Shown again with the next picture once the share ends.
            self.serial.set(0);
            // Our camera on the whole screen would be captured too.
            if let Some(win) = self.full.upgrade().and_then(|p| p.root()).and_downcast::<gtk4::Window>() {
                win.close();
            }
        }
        self.photo.set_visible(!on_screen && !self.picture.get_visible());
        // Our own screen on the whole screen would show itself, over and over.
        self.btn_full.set_visible(!(on_screen && self.view.borrow().me));
        if on_screen {
            self.picture.add_css_class("stage-pip");
        } else {
            self.picture.remove_css_class("stage-pip");
        }
        self.root.queue_allocate();
    }

    /// Our own share captures this window, so our camera over it would
    /// reach the others twice: once in the screen, once on its own.
    fn own_screen_shown(&self) -> bool {
        self.view.borrow().me && self.screen.get_visible()
    }

    /// A frame of their shared screen; frames closer than [`SCREEN_EVERY`]
    /// wait, only the newest is shown, and none while the tile is hidden.
    fn show_screen(self: &Rc<Self>, frame: client::Frame) {
        if self.screen_next.replace(Some(frame)).is_some() || !self.root.is_mapped() {
            return;
        }
        self.schedule_screen();
    }

    fn schedule_screen(self: &Rc<Self>) {
        let due = self.screen_at.get().map_or(Duration::ZERO, |at| (at + SCREEN_EVERY).saturating_duration_since(Instant::now()));
        let tile = Rc::downgrade(self);
        glib::timeout_add_local_once(due, move || {
            let Some(tile) = tile.upgrade() else { return };
            let Some(f) = tile.screen_next.take() else { return };
            tile.screen_at.set(Some(Instant::now()));
            let tex = gdk::MemoryTexture::new(f.width as i32, f.height as i32, gdk::MemoryFormat::R8g8b8a8, &f.data, f.stride);
            tile.screen.set_paintable(Some(&tex));
            if !tile.screen.get_visible() {
                tile.screen.set_visible(true);
                tile.place_camera();
            }
        });
    }

    fn clear_screen(&self) {
        self.screen_next.take();
        self.screen.set_paintable(None::<&gdk::Paintable>);
        self.screen.set_visible(false);
        self.place_camera();
    }

    fn level(&self) -> f32 {
        if self.view.borrow().muted { 0.0 } else { room::level(&self.ip) }
    }

    /// Move the meter with the voice until it falls quiet; a quiet meter is
    /// drawn once and costs no frame after that.
    fn animate(self: &Rc<Self>) {
        let quiet = self.level() <= 0.0 && self.shown.get() <= 0.0;
        if quiet || !self.meter.is_mapped() || self.animating.replace(true) {
            return;
        }
        let tile = Rc::downgrade(self);
        self.meter.add_tick_callback(move |w, _| {
            let Some(tile) = tile.upgrade() else { return glib::ControlFlow::Break };
            // Hidden: settle at once, so nothing ticks unseen.
            let target = if w.is_mapped() { tile.level() } else { 0.0 };
            let prev = tile.shown.get();
            let next = if target > prev { target } else { prev + (target - prev) * 0.15 };
            // Under half a segment nothing lights: settle there.
            let next = if target <= 0.0 && next < 0.5 / f32::from(METER_SEGMENTS) { 0.0 } else { next };
            tile.shown.set(next);
            w.queue_draw();
            if next > 0.0 {
                return glib::ControlFlow::Continue;
            }
            tile.animating.set(false);
            glib::ControlFlow::Break
        });
    }
}

/// Development builds only (BIGLACE_PREVIEW=room): a made-up screen,
/// changing now and then, until the feed goes; gives `tx` back otherwise.
#[cfg(debug_assertions)]
fn preview_feed(tx: async_channel::Sender<client::Event>) -> Option<async_channel::Sender<client::Event>> {
    if !room::preview() {
        return Some(tx);
    }
    let mut shade = 0u8;
    glib::timeout_add_local(Duration::from_secs(2), move || {
        shade = shade.wrapping_add(40);
        let frame = client::Frame {
            width: 1280,
            height: 720,
            stride: 1280 * 4,
            data: preview_picture(1280, 720, [40, 60 + shade / 2, 120]),
            decoded_at: Instant::now(),
        };
        match tx.try_send(client::Event::Frame(frame)) {
            Err(async_channel::TrySendError::Closed(_)) => glib::ControlFlow::Break,
            _ => glib::ControlFlow::Continue,
        }
    });
    None
}

/// Development builds only: an RGBA picture with a title bar and two
/// windows on a `back` colored desktop.
#[cfg(debug_assertions)]
pub fn preview_picture(width: u32, height: u32, back: [u8; 3]) -> glib::Bytes {
    let (w, h) = (width as usize, height as usize);
    let mut data = vec![0u8; w * h * 4];
    for (i, px) in data.as_chunks_mut::<4>().0.iter_mut().enumerate() {
        let (x, y) = (i % w, i / w);
        let window = |x0: usize, y0: usize, x1: usize, y1: usize| x * 10 >= x0 * w && x * 10 < x1 * w && y * 10 >= y0 * h && y * 10 < y1 * h;
        let rgb = if y < h / 24 {
            [30, 30, 34]
        } else if window(1, 2, 6, 8) {
            if y * 10 < 3 * h { [60, 60, 66] } else { [245, 245, 245] }
        } else if window(6, 3, 9, 7) {
            [53, 132, 228]
        } else {
            back
        };
        px.copy_from_slice(&[rgb[0], rgb[1], rgb[2], 255]);
    }
    glib::Bytes::from_owned(data)
}

/// Where the camera floats over a shared screen in a tile of `width` by
/// `height`: under a third of the tile across, at `(x, y)` of the free room.
/// It grows with the tile, so a larger tile asks for a sharper camera.
fn pip_place(width: i32, height: i32, (x, y): (f64, f64)) -> (i32, i32, i32, i32) {
    let fits = (height - 2 * PIP_MARGIN).max(0) * 16 / 9;
    let w = (width * 30 / 100).min(fits).max(96.min(width));
    let h = w * 9 / 16;
    let free = |all: i32, own: i32| f64::from((all - own - 2 * PIP_MARGIN).max(0));
    (PIP_MARGIN + (x * free(width, w)) as i32, PIP_MARGIN + (y * free(height, h)) as i32, w, h)
}

/// One person on the whole screen: the tile's picture, kept live by binding
/// to it, or their photo; Esc or the button leaves.
fn show_full(from: &gtk4::Button, tile_picture: &gtk4::Picture, user: &str) -> gtk4::Picture {
    let picture = gtk4::Picture::builder().content_fit(gtk4::ContentFit::Contain).can_shrink(true).build();
    tile_picture.bind_property("paintable", &picture, "paintable").sync_create().build();
    tile_picture.bind_property("visible", &picture, "visible").sync_create().build();
    let photo = libadwaita::Avatar::new(160, Some(user), true);
    photo.set_halign(gtk4::Align::Center);
    photo.set_valign(gtk4::Align::Center);
    crate::avatars::bind(&photo, user);
    tile_picture.bind_property("visible", &photo, "visible").sync_create().invert_boolean().build();
    let name = gtk4::Label::builder().label(user).halign(gtk4::Align::Start).valign(gtk4::Align::End).build();
    name.add_css_class("stage-name");
    name.add_css_class("stage-corner");
    let exit = gtk4::Button::builder()
        .icon_name("view-restore-symbolic")
        .tooltip_text(tr!("Exit full screen"))
        .halign(gtk4::Align::End)
        .valign(gtk4::Align::Start)
        .css_classes(["stage-full"])
        .build();
    let overlay = gtk4::Overlay::builder().child(&picture).build();
    overlay.add_css_class("stage-fullscreen");
    overlay.add_overlay(&photo);
    overlay.add_overlay(&name);
    overlay.add_overlay(&exit);
    let win = libadwaita::Window::builder().title(user).content(&overlay).build();
    win.set_transient_for(from.root().and_downcast_ref::<gtk4::Window>());
    let esc = gtk4::ShortcutController::new();
    esc.add_shortcut(gtk4::Shortcut::new(
        gtk4::ShortcutTrigger::parse_string("Escape"),
        Some(gtk4::CallbackAction::new(|w, _| {
            if let Some(w) = w.downcast_ref::<gtk4::Window>() {
                w.close();
            }
            glib::Propagation::Stop
        })),
    ));
    win.add_controller(esc);
    {
        let win = win.downgrade();
        exit.connect_clicked(move |_| {
            if let Some(win) = win.upgrade() {
                win.close();
            }
        });
    }
    win.fullscreen();
    win.present();
    picture
}

/// A vertical meter of `METER_SEGMENTS` segments, lit from the bottom as
/// far as `level` (0 to 1) reaches, in the widget's CSS color.
fn draw_meter(w: &gtk4::DrawingArea, cr: &gtk4::cairo::Context, width: i32, height: i32, level: f32) {
    let gap = 3.0;
    let n = f64::from(METER_SEGMENTS);
    let (width, height) = (f64::from(width), f64::from(height));
    let segment = (height - gap * (n - 1.0)) / n;
    // Speech sits low on a linear scale: the square root spreads it over the meter.
    let lit = (f64::from(level).sqrt() * n).round();
    let color = w.color();
    let r = (width / 2.0).min(segment / 2.0);
    for i in 0..METER_SEGMENTS {
        let i = f64::from(i);
        let y = height - (i + 1.0) * segment - i * gap;
        cr.new_sub_path();
        cr.arc(r, y + r, r, std::f64::consts::PI, 1.5 * std::f64::consts::PI);
        cr.arc(width - r, y + r, r, 1.5 * std::f64::consts::PI, 0.0);
        cr.arc(width - r, y + segment - r, r, 0.0, 0.5 * std::f64::consts::PI);
        cr.arc(r, y + segment - r, r, 0.5 * std::f64::consts::PI, std::f64::consts::PI);
        cr.close_path();
        let alpha = if i < lit { 0.95 } else { 0.22 };
        cr.set_source_rgba(f64::from(color.red()), f64::from(color.green()), f64::from(color.blue()), alpha);
        let _ = cr.fill();
    }
}

/// Updates the button's icon and label in place: room state arrives on every
/// change of who is talking, and most of those leave the buttons as they were.
pub(super) fn set_content(b: &impl IsA<gtk4::Button>, icon: &str, label: &str) {
    if let Some(content) = b.child().and_downcast::<libadwaita::ButtonContent>() {
        content.set_icon_name(icon);
        content.set_label(label);
    } else {
        b.set_child(Some(&libadwaita::ButtonContent::builder().icon_name(icon).label(label).build()));
    }
}

fn set_control_look(b: &gtk4::Button, controlling: bool) {
    let label = if controlling { tr!("Take back control") } else { tr!("Give control") };
    set_content(b, "input-mouse-symbolic", &label);
    b.set_tooltip_text(Some(&if controlling {
        tr!("Stop them from using your mouse and keyboard")
    } else {
        tr!("Let them use your mouse and keyboard")
    }));
}

/// A shared screen coming into its tile.
struct Feed {
    id: u64,
    /// Set once the connection opens; dropping it closes the connection.
    _session: Rc<RefCell<Option<client::Session>>>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Layout {
    Grid,
    Speaker,
}

#[derive(Clone)]
pub struct Stage {
    pub widget: gtk4::Box,
    /// Everyone or who's speaking, for the room's menu.
    pub view_switch: gtk4::Box,
    btn_grid: gtk4::ToggleButton,
    btn_speaker: gtk4::ToggleButton,
    grid: gtk4::FlowBox,
    big: gtk4::Box,
    strip: gtk4::Box,
    views: gtk4::Stack,
    tiles: Rc<RefCell<Vec<Rc<Tile>>>>,
    layout: Rc<Cell<Layout>>,
    /// Who's large in speaker view, and since when.
    speaker: Rc<RefCell<(String, std::time::Instant)>>,
    /// Large whoever speaks, until unpinned.
    pinned: Rc<RefCell<Option<String>>>,
    /// Pinning left the grid for speaker view: unpinning goes back.
    grid_before_pin: Rc<Cell<bool>>,
    actions: ActionHook,
    /// A look is due once a voice may have gone silent without a word.
    recheck: Rc<Cell<bool>>,
    /// The layout, the people in order and who is large, as last placed:
    /// placing them again rebuilds every tile and drops its hover.
    placed: Rc<RefCell<(Layout, Vec<String>, String)>>,
    /// The room's group, for the connections to shared screens.
    group: Rc<RefCell<String>>,
    /// Shared screens shown in their tiles, by address.
    feeds: Rc<RefCell<HashMap<String, Feed>>>,
    /// Viewer windows open per screen: they bring the picture and the
    /// sound, so its tile lets go while any is open.
    paused: Rc<RefCell<HashMap<String, usize>>>,
    next_feed: Rc<Cell<u64>>,
    /// Runs once the tiles were placed anew.
    arranged: ArrangedHook,
}

/// Grid tiles per line for `count` people.
fn per_line(count: usize) -> usize {
    match count {
        0..=1 => 1,
        2..=4 => 2,
        5..=9 => 3,
        _ => 4,
    }
}

/// The tiles' count and layout, all that decides the room's width.
#[derive(Clone, Copy)]
pub struct TileShape {
    count: usize,
    layout: Layout,
}

impl TileShape {
    /// How wide the stage is when its tiles, 16:9, fill `height` pixels.
    pub fn width_for_height(self, height: i32) -> i32 {
        match self.layout {
            Layout::Grid => {
                let across = i32::try_from(per_line(self.count)).unwrap_or(1);
                let rows = i32::try_from(self.count.div_ceil(per_line(self.count))).unwrap_or(1);
                let tile_height = (height - TILE_GAP * (rows - 1)) / rows;
                // Never so narrow that the grid wraps into more rows.
                (across * tile_height * 16 / 9).max(across * GRID_TILE_LEAST.0) + TILE_GAP * (across - 1)
            }
            Layout::Speaker if self.count > 1 => (height - STRIP_TILE.1 - TILE_GAP) * 16 / 9,
            Layout::Speaker => height * 16 / 9,
        }
    }
}

/// Gap between tiles (px), across and down.
const TILE_GAP: i32 = 8;
/// A grid tile at its smallest.
const GRID_TILE_LEAST: (i32, i32) = (240, 135);
/// A small tile in speaker view.
const STRIP_TILE: (i32, i32) = (160, 90);

impl Stage {
    pub fn build() -> Self {
        let view_switch = gtk4::Box::new(gtk4::Orientation::Horizontal, 0);
        view_switch.add_css_class("linked");
        view_switch.set_halign(gtk4::Align::Center);
        let btn_grid = gtk4::ToggleButton::builder()
            .child(&libadwaita::ButtonContent::builder().icon_name("view-grid-symbolic").label(tr!("Everyone")).build())
            .active(true)
            .build();
        let btn_speaker = gtk4::ToggleButton::builder()
            .child(&libadwaita::ButtonContent::builder().icon_name("view-paged-symbolic").label(tr!("Who's speaking")).build())
            .group(&btn_grid)
            .build();
        view_switch.append(&btn_grid);
        view_switch.append(&btn_speaker);
        let grid = gtk4::FlowBox::builder()
            .selection_mode(gtk4::SelectionMode::None)
            .homogeneous(true)
            .min_children_per_line(1)
            .max_children_per_line(4)
            .column_spacing(TILE_GAP.unsigned_abs())
            .row_spacing(TILE_GAP.unsigned_abs())
            .valign(gtk4::Align::Start)
            .build();
        let big = gtk4::Box::new(gtk4::Orientation::Vertical, 0);
        big.set_vexpand(true);
        big.add_css_class("stage-big");
        let strip = gtk4::Box::new(gtk4::Orientation::Horizontal, TILE_GAP);
        strip.set_halign(gtk4::Align::Center);
        // Scrolls sideways when the room holds more than fits across.
        let strip_scroll = gtk4::ScrolledWindow::builder()
            .hscrollbar_policy(gtk4::PolicyType::Automatic)
            .vscrollbar_policy(gtk4::PolicyType::Never)
            .propagate_natural_width(true)
            .child(&strip)
            .build();
        let speaker_view = gtk4::Box::new(gtk4::Orientation::Vertical, TILE_GAP);
        speaker_view.append(&big);
        speaker_view.append(&strip_scroll);
        let views = gtk4::Stack::builder().transition_type(gtk4::StackTransitionType::Crossfade).vhomogeneous(false).build();
        views.add_named(&grid, Some("grid"));
        views.add_named(&speaker_view, Some("speaker"));
        let widget = gtk4::Box::new(gtk4::Orientation::Vertical, 0);
        widget.add_css_class("room-stage");
        widget.append(&views);
        let stage = Self {
            widget,
            view_switch,
            btn_grid: btn_grid.clone(),
            btn_speaker: btn_speaker.clone(),
            grid,
            big,
            strip,
            views,
            tiles: Rc::default(),
            layout: Rc::new(Cell::new(Layout::Grid)),
            speaker: Rc::new(RefCell::new((String::new(), std::time::Instant::now()))),
            pinned: Rc::default(),
            grid_before_pin: Rc::default(),
            actions: Rc::default(),
            recheck: Rc::default(),
            placed: Rc::new(RefCell::new((Layout::Grid, Vec::new(), String::new()))),
            group: Rc::default(),
            feeds: Rc::default(),
            paused: Rc::default(),
            next_feed: Rc::default(),
            arranged: Rc::default(),
        };
        for (b, layout) in [(&btn_grid, Layout::Grid), (&btn_speaker, Layout::Speaker)] {
            let stage = stage.clone();
            b.connect_toggled(move |b| {
                if b.is_active() {
                    // Grid chosen by hand: an unpin later keeps the layout as it is.
                    if layout == Layout::Grid {
                        stage.grid_before_pin.set(false);
                    }
                    stage.layout.set(layout);
                    stage.arrange();
                }
            });
        }
        // Redrawn only when a picture or a voice changes.
        {
            let s = stage.clone();
            let changes = room::room_view_wakeups();
            glib::spawn_future_local(async move {
                while changes.recv().await.is_ok() {
                    s.refresh();
                }
            });
        }
        stage.widget.connect_map(|_| room::room_view_changed());
        // Out of sight, their cameras need no more than the first layer.
        {
            let tiles = stage.tiles.clone();
            stage.widget.connect_unmap(move |_| {
                for t in tiles.borrow().iter().filter(|t| !t.view.borrow().me) {
                    room::show_camera(&t.ip, 0);
                }
            });
        }
        #[cfg(debug_assertions)]
        if room::preview() {
            glib::timeout_add_local(std::time::Duration::from_millis(50), || {
                room::room_view_changed();
                glib::ControlFlow::Continue
            });
        }
        stage
    }

    /// `hook` runs each time the tiles are placed anew.
    pub fn on_arranged(&self, hook: impl Fn(&Stage) + 'static) {
        *self.arranged.borrow_mut() = Some(Box::new(hook));
    }

    /// How the tiles are laid out now, to size the room by.
    pub fn shape(&self) -> TileShape {
        TileShape { count: self.tiles.borrow().len().max(1), layout: self.layout.get() }
    }

    /// `hook` runs what a tile's bar asks for.
    pub fn on_action(&self, hook: impl Fn(TileAction, &MemberView) + 'static) {
        *self.actions.borrow_mut() = Some(Box::new(hook));
    }

    fn refresh(&self) {
        if !self.widget.is_mapped() {
            return;
        }
        let mut speaking = false;
        for t in self.tiles.borrow().iter() {
            speaking |= t.refresh();
        }
        if self.layout.get() == Layout::Speaker {
            self.follow_speaker();
        }
        // A voice that stops arriving sends no last level: look again once
        // it would count as silence.
        if speaking && !self.recheck.replace(true) {
            let s = self.clone();
            glib::timeout_add_local_once(std::time::Duration::from_micros(room::LEVEL_STALE_US), move || {
                s.recheck.set(false);
                s.refresh();
            });
        }
    }

    /// The people in the room of `group` changed.
    pub fn update(&self, group: &str, members: &[MemberView]) {
        group.clone_into(&mut self.group.borrow_mut());
        {
            let mut tiles = self.tiles.borrow_mut();
            tiles.retain(|t| {
                let stays = members.iter().any(|m| m.ip == t.ip);
                // Grid cells all go when the tiles are placed again; a box keeps its own.
                if let Some(parent) = t.root.parent().and_downcast::<gtk4::Box>().filter(|_| !stays) {
                    parent.remove(&t.root);
                }
                stays
            });
            for m in members {
                match tiles.iter().find(|t| t.ip == m.ip) {
                    Some(t) => t.update(m),
                    None => {
                        let stage = self.clone();
                        let t = Tile::new(m, &self.actions, move |ip| stage.toggle_pin(ip));
                        t.update(m);
                        tiles.push(t);
                    }
                }
            }
            // Raised hands first, in the order they went up; the rest as the room lists them.
            let place = |t: &Rc<Tile>| {
                let listed = members.iter().position(|m| m.ip == t.ip).unwrap_or(usize::MAX);
                (t.view.borrow().hand.unwrap_or(u64::MAX), listed)
            };
            tiles.sort_by_cached_key(place);
        }
        let gone = self.pinned.borrow().as_ref().is_some_and(|ip| !members.iter().any(|m| &m.ip == ip));
        if gone {
            self.set_pinned(None);
            if self.grid_before_pin.replace(false) {
                self.btn_grid.set_active(true);
            }
        }
        self.arrange();
        self.follow_screens();
    }

    /// `ip`'s screen opened in its own window: the tile lets go until it closes.
    pub fn pause_screen(&self, ip: &str) {
        *self.paused.borrow_mut().entry(ip.to_string()).or_default() += 1;
        self.follow_screens();
    }

    pub fn resume_screen(&self, ip: &str) {
        {
            let mut paused = self.paused.borrow_mut();
            if let Some(open) = paused.get_mut(ip) {
                *open -= 1;
                if *open == 0 {
                    paused.remove(ip);
                }
            }
        }
        self.follow_screens();
    }

    /// Connect to every screen shared in the room, ours included, and let
    /// go of those no longer shared.
    fn follow_screens(&self) {
        let wanted: Vec<(String, bool)> = {
            let paused = self.paused.borrow();
            self.tiles
                .borrow()
                .iter()
                .map(|t| t.view.borrow())
                .filter(|m| m.sharing && m.connected && m.tiles && !paused.contains_key(&m.ip))
                .map(|m| (m.ip.clone(), m.me))
                .collect()
        };
        let dropped: Vec<String> = {
            let mut feeds = self.feeds.borrow_mut();
            let dropped = feeds.keys().filter(|ip| !wanted.iter().any(|(w, _)| w == *ip)).cloned().collect();
            feeds.retain(|ip, _| wanted.iter().any(|(w, _)| w == ip));
            dropped
        };
        for ip in dropped {
            if let Some(t) = self.tile(&ip) {
                t.clear_screen();
            }
        }
        for (ip, me) in wanted {
            if !self.feeds.borrow().contains_key(&ip) {
                self.open_feed(&ip, me);
            }
        }
    }

    fn tile(&self, ip: &str) -> Option<Rc<Tile>> {
        self.tiles.borrow().iter().find(|t| t.ip == ip).cloned()
    }

    /// Bring `ip`'s shared screen (ours when `me`) into its tile, until the
    /// feed is dropped or the share ends.
    fn open_feed(&self, ip: &str, me: bool) {
        let id = self.next_feed.get() + 1;
        self.next_feed.set(id);
        let session: Rc<RefCell<Option<client::Session>>> = Rc::default();
        self.feeds.borrow_mut().insert(ip.to_string(), Feed { id, _session: session.clone() });
        let (tx, rx) = async_channel::bounded::<client::Event>(2);
        // Development builds: a made-up screen in the sample room.
        #[cfg(debug_assertions)]
        let tx = preview_feed(tx);
        #[cfg(not(debug_assertions))]
        let tx = Some(tx);
        if let Some(tx) = tx {
            if me {
                match room::stage::watch_own(tx) {
                    Ok(s) => *session.borrow_mut() = Some(s),
                    Err(e) => crate::tailscale::dbg(&format!("stage: own screen not shown: {e}")),
                }
            } else {
                let (open_tx, open_rx) = async_channel::bounded(1);
                let (address, group) = (ip.to_string(), self.group.borrow().clone());
                std::thread::spawn(move || {
                    let _ = open_tx.send_blocking(client::open_stage(&address, &group, true, tx));
                });
                glib::spawn_future_local(async move {
                    match open_rx.recv().await {
                        // Kept by the feed; one dropped meanwhile closes it here.
                        Ok(Ok(s)) => *session.borrow_mut() = Some(s),
                        Ok(Err(e)) => crate::tailscale::dbg(&format!("stage: shared screen not shown: {e:?}")),
                        Err(_) => {}
                    }
                });
            }
        }
        let (stage, ip) = (self.clone(), ip.to_string());
        glib::spawn_future_local(async move {
            let mut shown = false;
            let ours = |stage: &Stage| stage.feeds.borrow().get(&ip).is_some_and(|f| f.id == id);
            while let Ok(event) = rx.recv().await {
                // Dropped: frames still on their way must not bring it back.
                if !ours(&stage) {
                    return;
                }
                match event {
                    client::Event::Frame(f) => {
                        shown = true;
                        if let Some(t) = stage.tile(&ip) {
                            t.show_screen(f);
                        }
                    }
                    client::Event::Ended(_) => break,
                    _ => {}
                }
            }
            if !ours(&stage) {
                return;
            }
            stage.feeds.borrow_mut().remove(&ip);
            if let Some(t) = stage.tile(&ip) {
                t.clear_screen();
            }
            // A share that was showing and dropped: try again shortly. One
            // that never opened waits for the room to change.
            if shown {
                glib::timeout_add_local_once(Duration::from_secs(3), move || stage.follow_screens());
            }
        });
    }

    /// Pin `ip` large in speaker view, or unpin them.
    fn toggle_pin(&self, ip: &str) {
        let pin = (self.pinned.borrow().as_deref() != Some(ip)).then(|| ip.to_string());
        let pinning = pin.is_some();
        self.set_pinned(pin);
        // The toggle handlers arrange the tiles.
        if pinning && !self.btn_speaker.is_active() {
            self.grid_before_pin.set(true);
            self.btn_speaker.set_active(true);
        } else if !pinning && self.grid_before_pin.replace(false) {
            self.btn_grid.set_active(true);
        } else {
            self.arrange();
        }
    }

    fn set_pinned(&self, ip: Option<String>) {
        for t in self.tiles.borrow().iter() {
            t.set_pinned(ip.as_deref() == Some(t.ip.as_str()));
        }
        *self.pinned.borrow_mut() = ip;
    }

    /// Who's large in speaker view: the pinned person, else whoever spoke last.
    fn large(&self) -> String {
        self.pinned.borrow().clone().unwrap_or_else(|| self.speaker.borrow().0.clone())
    }

    /// Put the tiles where the layout wants them.
    fn arrange(&self) {
        let placement = (self.layout.get(), self.tiles.borrow().iter().map(|t| t.ip.clone()).collect::<Vec<_>>(), self.large());
        if *self.placed.borrow() == placement {
            return;
        }
        *self.placed.borrow_mut() = placement;
        // Moving the tiles drops the keyboard focus inside them; it comes back after.
        let focused = self.grid.root().and_then(|r| r.focus()).filter(|w| {
            self.tiles.borrow().iter().any(|t| w == &t.root || w.is_ancestor(&t.root))
        });
        // A grid cell outlives its removal while focus is inside it, so the
        // tile leaves the cell first.
        while let Some(cell) = self.grid.child_at_index(0) {
            cell.set_child(None::<&gtk4::Widget>);
            self.grid.remove(&cell);
        }
        for t in self.tiles.borrow().iter() {
            if let Some(parent) = t.root.parent().and_downcast::<gtk4::Box>() {
                parent.remove(&t.root);
            }
        }
        let tiles = self.tiles.borrow();
        match self.layout.get() {
            Layout::Grid => {
                self.views.set_visible_child_name("grid");
                self.grid.set_max_children_per_line(u32::try_from(per_line(tiles.len())).unwrap_or(1));
                for t in tiles.iter() {
                    t.root.set_size_request(GRID_TILE_LEAST.0, GRID_TILE_LEAST.1);
                    t.root.set_vexpand(false);
                    self.grid.insert(&t.root, -1);
                }
            }
            Layout::Speaker => {
                self.views.set_visible_child_name("speaker");
                let large = self.large();
                // Before anyone speaks: someone else, not us, unless we're alone.
                let main = tiles
                    .iter()
                    .find(|t| t.ip == large)
                    .or_else(|| tiles.iter().find(|t| !t.view.borrow().me))
                    .or_else(|| tiles.first());
                for t in tiles.iter() {
                    if main.is_some_and(|m| Rc::ptr_eq(m, t)) {
                        t.root.set_size_request(480, 270);
                        t.root.set_vexpand(true);
                        self.big.append(&t.root);
                    } else {
                        t.root.set_size_request(STRIP_TILE.0, STRIP_TILE.1);
                        t.root.set_vexpand(false);
                        self.strip.append(&t.root);
                    }
                }
            }
        }
        drop(tiles);
        if let Some(widget) = focused {
            widget.grab_focus();
        }
        if let Some(hook) = self.arranged.borrow().as_ref() {
            hook(self);
        }
    }

    /// Speaker view: whoever talks (not us, unless alone) goes large, held
    /// for a moment so it doesn't flicker between people.
    fn follow_speaker(&self) {
        let me = room::my_ip().unwrap_or_default();
        let loudest = self
            .tiles
            .borrow()
            .iter()
            .filter(|t| t.ip != me)
            .map(|t| (t.ip.clone(), room::level(&t.ip)))
            .filter(|(_, l)| *l > 0.12)
            .max_by(|a, b| a.1.total_cmp(&b.1))
            .map(|(ip, _)| ip);
        let Some(ip) = loudest else { return };
        let change = {
            let cur = self.speaker.borrow();
            cur.0 != ip && cur.1.elapsed() > std::time::Duration::from_millis(1500)
        };
        if change {
            *self.speaker.borrow_mut() = (ip, std::time::Instant::now());
            self.arrange();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The camera over a share on a full window must reach the 720p layer;
    /// on a small tile it stays at the smallest.
    #[test]
    fn camera_over_share_follows_tile() {
        let height = |width| u32::try_from(pip_place(width, width * 9 / 16, (0.0, 0.0)).3).unwrap_or(0);
        assert_eq!(camera::layer_for(height(2560)), 1);
        assert_eq!(camera::layer_for(height(1280)), 0);
        let (_, y, _, h) = pip_place(2560, 360, (0.0, 1.0));
        assert!(y + h <= 360 - PIP_MARGIN, "a wide, short tile holds the whole camera");
    }
}
