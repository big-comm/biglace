//! The room's controls float over the stage like a dock: shown while the
//! pointer is in their band at the bottom, a menu of theirs is open or the
//! keyboard is in them, and faded out a while after, so the stage gets the
//! whole height.

use gtk4::{glib, prelude::*};
use big_gtk_kit::timer::OnceTimer;
use std::cell::Cell;
use std::rc::Rc;

/// They stay this long (s) once nothing holds them.
const STAY_SECONDS: u32 = 3;

struct Dock {
    controls: glib::WeakRef<gtk4::Widget>,
    menus: Vec<glib::WeakRef<gtk4::Popover>>,
    near: Cell<bool>,
    focused: Cell<bool>,
    fade: OnceTimer,
}

impl Dock {
    fn show(&self) {
        self.fade.cancel();
        if let Some(controls) = self.controls.upgrade() {
            controls.remove_css_class("room-dock-hidden");
        }
    }

    /// The keyboard holds them only while it moves the focus: a click
    /// leaves the focus on its button too.
    fn held(&self) -> bool {
        let window = self.controls.upgrade().and_then(|c| c.root()).and_downcast::<gtk4::Window>();
        let keyboard = self.focused.get() && window.is_some_and(|w| w.gets_focus_visible());
        let menu_open = self.menus.iter().filter_map(glib::WeakRef::upgrade).any(|m| m.is_visible());
        self.near.get() || keyboard || menu_open
    }

    /// Fade out after `STAY_SECONDS`, unless something holds them then.
    fn hide_later(self: &Rc<Self>) {
        let dock = Rc::downgrade(self);
        self.fade.arm_seconds(STAY_SECONDS, move || {
            let Some(dock) = dock.upgrade() else { return };
            let Some(controls) = dock.controls.upgrade().filter(|_| !dock.held()) else { return };
            controls.add_css_class("room-dock-hidden");
        });
    }

    fn hidden(&self) -> bool {
        self.controls.upgrade().is_none_or(|c| c.has_css_class("room-dock-hidden"))
    }

    /// Whether `y` in `area` lies in the band their own height takes at the
    /// bottom of the room, the only place the pointer brings them back.
    fn in_band(&self, area: &gtk4::Overlay, y: f64) -> bool {
        let top = self.controls.upgrade().and_then(|c| c.compute_bounds(area)).map(|b| f64::from(b.y()));
        top.is_some_and(|top| y >= top)
    }

    fn set_near(self: &Rc<Self>, near: bool) {
        if self.near.replace(near) == near {
            return;
        }
        if near {
            self.show();
        } else {
            self.hide_later();
        }
    }
}

/// Lay `controls` over the bottom of `area` and show them as described above.
/// `menus`: the popovers of their menu buttons.
pub fn follow_pointer(area: &gtk4::Overlay, controls: &impl IsA<gtk4::Widget>, menus: &[gtk4::Popover]) {
    let controls = controls.clone().upcast::<gtk4::Widget>();
    controls.add_css_class("room-dock");
    controls.set_valign(gtk4::Align::End);
    area.add_overlay(&controls);
    // The room is never narrower than its controls.
    area.set_measure_overlay(&controls, true);
    let dock = Rc::new(Dock {
        controls: controls.downgrade(),
        menus: menus.iter().map(ObjectExt::downgrade).collect(),
        near: Cell::new(false),
        focused: Cell::new(false),
        fade: OnceTimer::new(),
    });

    let motion = gtk4::EventControllerMotion::new();
    // A pointer back from a closed menu enters without moving.
    {
        let (dock, area) = (dock.clone(), area.downgrade());
        motion.connect_enter(move |_, _, y| {
            let Some(area) = area.upgrade() else { return };
            dock.set_near(dock.in_band(&area, y));
        });
    }
    {
        let (dock, area) = (dock.clone(), area.downgrade());
        motion.connect_motion(move |_, _, y| {
            let Some(area) = area.upgrade() else { return };
            dock.set_near(dock.in_band(&area, y));
        });
    }
    {
        let dock = dock.clone();
        motion.connect_leave(move |_| dock.set_near(false));
    }
    area.add_controller(motion);

    // A press on them while faded only brings them back. They stay
    // targetable: a press goes where the last motion picked, so one turned
    // targetable by that motion would lose the click. No pointer to hover
    // with: a touch anywhere shows them for a while.
    let press = gtk4::GestureClick::builder().button(0).propagation_phase(gtk4::PropagationPhase::Capture).build();
    {
        let (dock, weak) = (dock.clone(), controls.downgrade());
        press.connect_pressed(move |gesture, _, x, y| {
            let on_faded = dock.hidden()
                && weak.upgrade().is_some_and(|controls| {
                    gesture
                        .widget()
                        .and_then(|area| area.compute_point(&controls, &gtk4::graphene::Point::new(x as f32, y as f32)))
                        .is_some_and(|p| controls.contains(f64::from(p.x()), f64::from(p.y())))
                });
            let touch = gesture.current_event_device().is_some_and(|d| d.source() == gtk4::gdk::InputSource::Touchscreen);
            if on_faded {
                gesture.set_state(gtk4::EventSequenceState::Claimed);
            }
            if on_faded || touch {
                dock.show();
                dock.hide_later();
            }
        });
    }
    area.add_controller(press);

    // Likewise the keys that would act on the button a click left focused.
    let keys = gtk4::EventControllerKey::builder().propagation_phase(gtk4::PropagationPhase::Capture).build();
    {
        let dock = dock.clone();
        keys.connect_key_pressed(move |_, key, _, modifiers| {
            use gtk4::gdk::Key;
            let acting = matches!(
                key,
                Key::space | Key::KP_Space | Key::Return | Key::ISO_Enter | Key::KP_Enter | Key::Tab | Key::ISO_Left_Tab | Key::Left | Key::Right | Key::Up | Key::Down | Key::Home | Key::End
            );
            let chord = modifiers.intersects(gtk4::gdk::ModifierType::CONTROL_MASK | gtk4::gdk::ModifierType::ALT_MASK | gtk4::gdk::ModifierType::SUPER_MASK);
            if !acting || chord || !dock.hidden() {
                return glib::Propagation::Proceed;
            }
            dock.show();
            dock.hide_later();
            glib::Propagation::Stop
        });
    }
    controls.add_controller(keys);

    let focus = gtk4::EventControllerFocus::new();
    {
        let dock = dock.clone();
        focus.connect_enter(move |_| {
            dock.focused.set(true);
            dock.show();
            // A tap or click focuses its button too: that alone keeps nothing shown.
            if !dock.held() {
                dock.hide_later();
            }
        });
    }
    {
        let dock = dock.clone();
        focus.connect_leave(move |_| {
            dock.focused.set(false);
            if !dock.hidden() {
                dock.hide_later();
            }
        });
    }
    controls.add_controller(focus);

    for menu in menus {
        let weak = Rc::downgrade(&dock);
        menu.connect_closed(move |_| {
            if let Some(dock) = weak.upgrade() {
                dock.hide_later();
            }
        });
    }

    // Entering the room shows them once, so they are found. The keyboard
    // also moves between them after a click left the focus there, with no
    // focus entering: the window's focus-visible tells.
    {
        let dock = dock.clone();
        let watching = Cell::new(false);
        area.connect_map(move |area| {
            dock.show();
            dock.hide_later();
            let Some(window) = area.root().and_downcast::<gtk4::Window>() else { return };
            if watching.replace(true) {
                return;
            }
            let dock = Rc::downgrade(&dock);
            window.connect_focus_visible_notify(move |_| {
                let Some(dock) = dock.upgrade().filter(|d| d.focused.get()) else { return };
                if dock.held() {
                    dock.show();
                } else {
                    dock.hide_later();
                }
            });
        });
    }
    // The pointer may leave with the page, no crossing told.
    area.connect_unmap(move |_| {
        dock.near.set(false);
        dock.fade.cancel();
    });
}
