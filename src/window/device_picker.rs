//! A control of the room with an arrow beside it, to pick which of several
//! microphones or cameras it uses. With one device the arrow is not there.

use std::cell::RefCell;
use std::rc::Rc;

use big_gtk_kit::timer::OnceTimer;
use gstreamer as gst;
use gstreamer::prelude::{DeviceMonitorExt, DeviceMonitorExtManual};
use gtk4::{glib, prelude::*};

/// A device as the list shows it: how it's opened (`None`: the system's
/// default) and its name.
pub type Choice = (Option<String>, String);

pub struct DevicePicker {
    /// The control and its arrow.
    pub widget: gtk4::Box,
    pub popover: gtk4::Popover,
    arrow: gtk4::MenuButton,
    list: gtk4::Box,
    choices: RefCell<Vec<Choice>>,
    picked: RefCell<Option<String>>,
    on_pick: RefCell<Option<Rc<dyn Fn()>>>,
}

impl DevicePicker {
    /// `title` names what is picked.
    pub fn build(control: &impl IsA<gtk4::Widget>, title: &str) -> Rc<Self> {
        let heading = gtk4::Label::builder().label(title).xalign(0.0).css_classes(["heading"]).build();
        let list = gtk4::Box::new(gtk4::Orientation::Vertical, 4);
        let content = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Vertical)
            .spacing(8)
            .margin_top(8)
            .margin_bottom(8)
            .margin_start(8)
            .margin_end(8)
            .build();
        content.append(&heading);
        content.append(&list);
        let popover = gtk4::Popover::builder().child(&content).build();
        let arrow = gtk4::MenuButton::builder()
            .icon_name("pan-up-symbolic")
            .direction(gtk4::ArrowType::Up)
            .popover(&popover)
            .tooltip_text(title)
            .visible(false)
            .css_classes(["device-arrow"])
            .build();
        arrow.update_property(&[gtk4::accessible::Property::Label(title)]);
        let widget = gtk4::Box::builder().css_classes(["linked"]).build();
        widget.append(control);
        widget.append(&arrow);
        Rc::new(Self { widget, popover, arrow, list, choices: RefCell::default(), picked: RefCell::default(), on_pick: RefCell::default() })
    }

    /// `hook` runs when the person picks another device.
    pub fn on_pick(&self, hook: impl Fn() + 'static) {
        *self.on_pick.borrow_mut() = Some(Rc::new(hook));
    }

    pub fn picked(&self) -> Option<String> {
        self.picked.borrow().clone()
    }

    /// List `choices`, keeping the one picked while it's there, else the first.
    pub fn fill(self: &Rc<Self>, choices: Vec<Choice>, more_than_one: bool) {
        self.arrow.set_visible(more_than_one);
        if *self.choices.borrow() == choices {
            return;
        }
        if !choices.iter().any(|(id, _)| *id == *self.picked.borrow()) {
            *self.picked.borrow_mut() = choices.first().and_then(|(id, _)| id.clone());
        }
        let had_focus = self.list.focus_child().is_some();
        while let Some(old) = self.list.first_child() {
            self.list.remove(&old);
        }
        let mut group: Option<gtk4::CheckButton> = None;
        for (id, name) in &choices {
            let row = gtk4::CheckButton::builder().label(name).active(*id == *self.picked.borrow()).build();
            row.set_group(group.as_ref());
            let (picker, id) = (Rc::downgrade(self), id.clone());
            row.connect_toggled(move |row| {
                let Some(picker) = picker.upgrade().filter(|_| row.is_active()) else { return };
                *picker.picked.borrow_mut() = id.clone();
                let hook = picker.on_pick.borrow().clone();
                if let Some(hook) = hook {
                    hook();
                }
            });
            self.list.append(&row);
            if had_focus && row.is_active() {
                row.grab_focus();
            }
            group.get_or_insert(row);
        }
        *self.choices.borrow_mut() = choices;
    }
}

/// Tells when a camera or a microphone comes or goes, or another becomes the
/// default, until dropped.
pub struct DeviceWatch {
    monitor: gst::DeviceMonitor,
    _watch: gst::bus::BusWatchGuard,
}

impl DeviceWatch {
    /// The devices' own service, listening. Blocking.
    pub fn open() -> Option<gst::DeviceMonitor> {
        gst::init().ok()?;
        let monitor = gst::DeviceMonitor::new();
        monitor.add_filter(Some("Video/Source"), None);
        monitor.add_filter(Some("Audio/Source"), None);
        monitor.start().ok()?;
        Some(monitor)
    }

    /// `changed` runs once after each burst of such changes.
    pub fn new(monitor: gst::DeviceMonitor, changed: impl Fn() + 'static) -> Option<Self> {
        let (settled, changed) = (OnceTimer::new(), Rc::new(changed));
        let watch = monitor.bus().add_watch_local(move |_, message| {
            if matches!(message.type_(), gst::MessageType::DeviceAdded | gst::MessageType::DeviceRemoved | gst::MessageType::DeviceChanged) {
                let changed = changed.clone();
                settled.arm_seconds(1, move || changed());
            }
            glib::ControlFlow::Continue
        });
        match watch {
            Ok(watch) => Some(Self { monitor, _watch: watch }),
            Err(_) => {
                stop(monitor);
                None
            }
        }
    }
}

impl Drop for DeviceWatch {
    fn drop(&mut self) {
        stop(self.monitor.clone());
    }
}

/// Off the main loop: it waits for the devices' services.
pub fn stop(monitor: gst::DeviceMonitor) {
    std::thread::spawn(move || monitor.stop());
}
