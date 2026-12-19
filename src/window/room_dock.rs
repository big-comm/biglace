//! The room's controls float over the stage like a dock: shown while the
//! pointer is near the bottom, a menu of theirs is open or the keyboard is
//! in them, and faded out a while after, so the stage gets the whole height.

use gtk4::{glib, prelude::*};
use big_gtk_kit::timer::OnceTimer;
use std::cell::Cell;
use std::rc::Rc;

/// The pointer this close to the bottom of the room (px) brings them back.
const ZONE: f64 = 140.0;
/// They stay this long (s) once nothing holds them.
const STAY_SECONDS: u32 = 5;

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
            controls.set_can_target(true);
        }
    }

    /// The keyboard holds them only while it moves the focus: a click
    /// leaves the focus on its button too.
    fn held(&self) -> bool {
        let keyboard = self.focused.get()
            && self.controls.upgrade().and_then(|c| c.root()).and_downcast::<gtk4::Window>().is_some_and(|w| w.gets_focus_visible());
        self.near.get() || keyboard || self.menus.iter().filter_map(glib::WeakRef::upgrade).any(|m| m.is_visible())
    }

    /// Fade out after `STAY_SECONDS`, unless something holds them then.
    fn hide_later(self: &Rc<Self>) {
        let dock = Rc::downgrade(self);
        self.fade.arm_seconds(STAY_SECONDS, move || {
            let Some(dock) = dock.upgrade() else { return };
            let Some(controls) = dock.controls.upgrade().filter(|_| !dock.held()) else { return };
            controls.add_css_class("room-dock-hidden");
            // Faded buttons must not catch the clicks meant for the tiles.
            controls.set_can_target(false);
        });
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
            dock.set_near(y >= f64::from(area.height()) - ZONE);
        });
    }
    {
        let (dock, area) = (dock.clone(), area.downgrade());
        motion.connect_motion(move |_, _, y| {
            let Some(area) = area.upgrade() else { return };
            dock.set_near(y >= f64::from(area.height()) - ZONE);
        });
    }
    {
        let dock = dock.clone();
        motion.connect_leave(move |_| dock.set_near(false));
    }
    area.add_controller(motion);

    // No pointer to hover with: a touch anywhere shows them for a while.
    let touch = gtk4::GestureClick::builder().touch_only(true).propagation_phase(gtk4::PropagationPhase::Capture).build();
    {
        let dock = dock.clone();
        touch.connect_pressed(move |_, _, _, _| {
            dock.show();
            dock.hide_later();
        });
    }
    area.add_controller(touch);

    let focus = gtk4::EventControllerFocus::new();
    {
        let dock = dock.clone();
        focus.connect_enter(move |_| {
            dock.focused.set(true);
            dock.show();
        });
    }
    {
        let dock = dock.clone();
        focus.connect_leave(move |_| {
            dock.focused.set(false);
            dock.hide_later();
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
    area.connect_unmap(move |_| dock.fade.cancel());
}
