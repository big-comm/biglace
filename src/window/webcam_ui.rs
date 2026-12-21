//! "Use as webcam" on one of our phones: pick the camera, the microphone or
//! both; the phone asks its person, then they show up as PipeWire devices
//! (see crate::webcam). The same button stops it.

use crate::{tr, trf};
use gtk4::prelude::*;
use libadwaita::prelude::*;
use std::cell::RefCell;

thread_local! {
    /// The webcam buttons on show, each with its phone: the one in use is marked (see [`mark`]).
    static BUTTONS: RefCell<Vec<(gtk4::glib::WeakRef<gtk4::Button>, String)>> = const { RefCell::new(Vec::new()) };
}

/// Mark `btn` as the phone's webcam in use, or not.
fn mark(btn: &gtk4::Button, on: bool) {
    if on {
        btn.add_css_class("warning");
        btn.set_tooltip_text(Some(&tr!("Stop the webcam")));
    } else {
        btn.remove_css_class("warning");
        btn.set_tooltip_text(Some(&tr!("Use as webcam")));
    }
}

/// The button for the phone at `target` (tailnet address or a paired device's LAN address).
pub fn button(target: &str, name: &str, toast: &libadwaita::ToastOverlay) -> gtk4::Button {
    let btn = gtk4::Button::builder()
        .icon_name("camera-web-symbolic")
        .css_classes(["flat"])
        .valign(gtk4::Align::Center)
        .build();
    mark(&btn, crate::webcam::flowing().is_some_and(|(t, _)| t == target));
    BUTTONS.with_borrow_mut(|b| {
        b.retain(|(w, _)| w.upgrade().is_some());
        b.push((btn.downgrade(), target.to_string()));
    });
    let (target, name, toast) = (target.to_string(), name.to_string(), toast.downgrade());
    btn.connect_clicked(move |b| {
        let Some(toast) = toast.upgrade() else { return };
        // In use: what to do with it. Still waiting for the phone: the click calls it off.
        if let Some((_, video)) = crate::webcam::flowing().filter(|(t, _)| *t == target) {
            controls(b, video, &toast);
            return;
        }
        if crate::webcam::active().as_deref() == Some(target.as_str()) {
            crate::webcam::stop();
            return;
        }
        if let Some(win) = b.root().and_downcast::<libadwaita::ApplicationWindow>() {
            ask(&win, &toast, &target, &name);
        }
    });
    btn
}

/// The webcam in use: switch the phone's camera, or stop.
fn controls(btn: &gtk4::Button, video: bool, toast: &libadwaita::ToastOverlay) {
    let list = gtk4::Box::new(gtk4::Orientation::Vertical, 2);
    let popover = gtk4::Popover::builder().child(&list).build();
    popover.set_parent(btn);
    big_gtk_kit::popover::auto_unparent_on_close(&popover);
    let item = |label: String| gtk4::Button::builder().label(label).css_classes(["flat"]).build();
    if video {
        let switch = item(tr!("Switch camera"));
        let (popover, toast) = (popover.downgrade(), toast.downgrade());
        switch.connect_clicked(move |_| {
            if let Some(p) = popover.upgrade() {
                p.popdown();
            }
            if let (Err(e), Some(toast)) = (crate::webcam::switch_camera(), toast.upgrade()) {
                super::show_toast(&toast, &trf!("The camera didn't switch: {error}", "error" => e), 6);
            }
        });
        list.append(&switch);
    }
    let stop = item(tr!("Stop the webcam"));
    let popover_weak = popover.downgrade();
    stop.connect_clicked(move |_| {
        if let Some(p) = popover_weak.upgrade() {
            p.popdown();
        }
        crate::webcam::stop();
    });
    list.append(&stop);
    popover.popup();
}

/// What to take from the phone, then ask it.
fn ask(win: &libadwaita::ApplicationWindow, toast: &libadwaita::ToastOverlay, target: &str, name: &str) {
    let dlg = big_gtk_kit::alert::Alert::new(Some(win), None, None);
    let face = super::alert_face::face(
        dlg.dialog(),
        &super::alert_face::symbol("camera-web-symbolic", super::alert_face::Tone::Plain),
        &trf!("Use {name} as a webcam?", "name" => name),
        &tr!("The phone asks before it starts, and either side can stop it."),
    );
    let video = libadwaita::SwitchRow::builder().title(tr!("Camera")).active(true).build();
    video.add_prefix(&gtk4::Image::from_icon_name("camera-photo-symbolic"));
    let cameras = gtk4::StringList::new(&[&tr!("Front camera"), &tr!("Back camera")]);
    let which = big_gtk_kit::dropdown::build(libadwaita::ComboRow::builder().title(tr!("Which camera")).model(&cameras));
    let audio = libadwaita::SwitchRow::builder().title(tr!("Microphone")).active(true).build();
    audio.add_prefix(&gtk4::Image::from_icon_name("audio-input-microphone-symbolic"));
    video.bind_property("active", &which, "sensitive").sync_create().build();
    let rows = gtk4::ListBox::builder().selection_mode(gtk4::SelectionMode::None).css_classes(["boxed-list"]).build();
    rows.append(&video);
    rows.append(&which);
    rows.append(&audio);
    face.append(&rows);
    dlg.add_response("cancel", &tr!("Cancel"));
    dlg.add_response("start", &tr!("Start"));
    dlg.set_response_appearance("start", libadwaita::ResponseAppearance::Suggested);
    dlg.set_default_response(Some("start"));
    dlg.set_close_response("cancel");
    // Nothing to start without one of them.
    for switch in [&video, &audio] {
        let (dlg, video, audio) = (dlg.downgrade(), video.downgrade(), audio.downgrade());
        switch.connect_active_notify(move |_| {
            if let (Some(d), Some(v), Some(a)) = (dlg.upgrade(), video.upgrade(), audio.upgrade()) {
                d.set_response_enabled("start", v.is_active() || a.is_active());
            }
        });
    }
    let (toast, target, name) = (toast.clone(), target.to_string(), name.to_string());
    dlg.connect_response(None, move |_, r| {
        if r != "start" {
            return;
        }
        let (v, a, b) = (video.is_active(), audio.is_active(), which.selected() == 1);
        let (target, name, toast) = (target.clone(), name.clone(), toast.clone());
        super::show_toast(&toast, &tr!("Confirm on the phone to start."), 6);
        super::run_in_background(
            move || crate::webcam::start(&target, &name, v, a, b),
            move |r| {
                if let Err(e) = r {
                    super::show_toast(&toast, &trf!("The webcam didn't start: {error}", "error" => e), 8);
                }
            },
        );
    });
    dlg.present();
}

/// Say when a phone's webcam starts and ends.
pub fn wire(toast: &libadwaita::ToastOverlay) {
    let events = crate::webcam::events();
    let toast = toast.downgrade();
    gtk4::glib::spawn_future_local(async move {
        while let Ok(ev) = events.recv().await {
            let Some(toast) = toast.upgrade() else { break };
            let flowing = crate::webcam::flowing().map(|(t, _)| t);
            BUTTONS.with_borrow_mut(|b| {
                b.retain(|(w, target)| {
                    let Some(btn) = w.upgrade() else { return false };
                    mark(&btn, flowing.as_deref() == Some(target.as_str()));
                    true
                });
            });
            let text = match (ev.on, ev.error) {
                (true, _) => tr!("Webcam connected. Pick it in the app that uses the camera or microphone."),
                (false, Some(e)) => trf!("The webcam ended: {error}", "error" => e),
                (false, None) => tr!("Webcam ended."),
            };
            super::show_toast(&toast, &text, 6);
        }
    });
}
