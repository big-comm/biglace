//! The clipboard shared with our phones (see `crate::clipboard`) in the
//! window: following it from startup, its setting, and on GNOME the shell
//! extension it needs.

use std::cell::RefCell;
use std::rc::Rc;

use gtk4::{glib, prelude::*};

use crate::clipboard;
#[cfg(target_os = "linux")]
use crate::clipboard::gnome;
use crate::config;

/// Start following the clipboard and wire its setting (once, at startup).
pub fn wire(win: &libadwaita::ApplicationWindow, toast: &libadwaita::ToastOverlay, sidebar: &super::sidebar::Sidebar, cfg: &Rc<RefCell<config::Config>>) {
    let on = !cfg.borrow().no_clipboard_sharing;
    clipboard::set_enabled(on);
    #[cfg(target_os = "linux")]
    wire_gnome(win, toast, sidebar, cfg, on);
    #[cfg(not(target_os = "linux"))]
    {
        let _ = toast;
        sidebar.gnome_clipboard_row.set_visible(false);
    }
    clipboard::watch(&WidgetExt::display(win));
    big_gtk_kit::switch::set_active(&sidebar.switch_clipboard, on);
    #[cfg(target_os = "linux")]
    let row = sidebar.gnome_clipboard_row.clone();
    let cfg = cfg.clone();
    sidebar.switch_clipboard.connect_state_set(move |_, active| {
        let mut c = cfg.borrow_mut();
        c.no_clipboard_sharing = !active;
        config::save_or_warn(&c);
        clipboard::set_enabled(active);
        #[cfg(target_os = "linux")]
        offer_extension(&row, active);
        glib::Propagation::Proceed
    });
}

/// GNOME's shell extension: turned on once, its D-Bus interface and its row.
#[cfg(target_os = "linux")]
fn wire_gnome(win: &libadwaita::ApplicationWindow, toast: &libadwaita::ToastOverlay, sidebar: &super::sidebar::Sidebar, cfg: &Rc<RefCell<config::Config>>, on: bool) {
    // Nobody looks for an extension to turn on: we do it once, then leave it to the person.
    if on && !cfg.borrow().gnome_extension_turned_on && gnome::turn_on() {
        let mut c = cfg.borrow_mut();
        c.gnome_extension_turned_on = true;
        config::save_or_warn(&c);
    }
    if let Some(conn) = win.application().and_then(|a| a.dbus_connection()) {
        if let Err(e) = gnome::export(&conn) {
            crate::tailscale::dbg(&format!("clipboard: no D-Bus interface for the GNOME extension: {e}"));
        }
    }
    offer_extension(&sidebar.gnome_clipboard_row, on);
    let (row, toast) = (sidebar.gnome_clipboard_row.clone(), toast.clone());
    sidebar.btn_gnome_extension.connect_clicked(move |_| {
        let (row, toast) = (row.clone(), toast.clone());
        glib::spawn_future_local(async move {
            match gnome::enable_extension().await {
                Ok(()) => row.set_visible(false),
                Err(e) => super::show_toast(&toast, &e.to_string(), 8),
            }
        });
    });
}

/// Show the GNOME extension's row while sharing is on and GNOME has the extension off.
#[cfg(target_os = "linux")]
fn offer_extension(row: &libadwaita::ActionRow, sharing: bool) {
    if !sharing {
        row.set_visible(false);
        return;
    }
    let row = row.clone();
    glib::spawn_future_local(async move {
        row.set_visible(gnome::extension_on().await == Some(false));
    });
}
