//! Sending files to a device and receiving them (see `crate::transfer`): the
//! file picker behind a device's send button, the notifications that offer
//! Accept, Save to… and Decline, show progress and say how it went, and the
//! banner that keeps a waiting offer within reach once its notification is gone.

use gtk4::{gio, glib, prelude::*};
use libadwaita::prelude::*;
use std::collections::HashMap;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use crate::transfer::{self, Action, TransferEvent};
use crate::{tr, trf};

/// App actions, from the notifications: the offer's id (Open folder: the path).
const ACCEPT: &str = "transfer-accept";
const SAVE_TO: &str = "transfer-save-to";
const DECLINE: &str = "transfer-decline";
const SHOW_OFFER: &str = "transfer-show-offer";
const OPEN_FOLDER: &str = "transfer-open-folder";

fn notification_id(id: &str) -> String {
    format!("biglace-transfer-{id}")
}

/// Pick files and offer them to `user`'s device `name` at `ip`.
pub fn send_files(
    win: &libadwaita::ApplicationWindow,
    toast: &libadwaita::ToastOverlay,
    name: &str,
    send: impl FnOnce(&[PathBuf]) -> Result<usize, String> + Send + 'static,
) {
    let request =
        big_gtk_kit::file_dialog::FileRequest::open_files().titled(trf!("Send files to {name}", "name" => name));
    let (name, toast) = (name.to_string(), toast.clone());
    big_gtk_kit::file_dialog::present_multiple(Some(win.upcast_ref()), request, move |result| {
        let paths = big_gtk_kit::file_dialog::local_paths(result);
        if paths.is_empty() {
            return;
        }
        super::show_toast(&toast, &trf!("Preparing the files for {name}…", "name" => name), 3);
        let toast = toast.clone();
        let who = name.clone();
        super::run_in_background(
            move || send(&paths),
            move |r| match r {
                Ok(_) => super::show_toast(&toast, &trf!("Waiting for {name} to accept…", "name" => who), 5),
                Err(e) => super::show_toast(&toast, &e, 8),
            },
        );
    });
}

/// The banner across the window while an offer waits: the oldest one, with Open.
pub fn offer_banner(win: &libadwaita::ApplicationWindow, toast: &libadwaita::ToastOverlay) -> libadwaita::Banner {
    let banner = libadwaita::Banner::builder().revealed(false).button_label(tr!("Open")).build();
    let (win, toast) = (win.downgrade(), toast.downgrade());
    banner.connect_button_clicked(move |_| {
        let (Some(win), Some(toast), Some(first)) = (win.upgrade(), toast.upgrade(), transfer::waiting().into_iter().next()) else {
            return;
        };
        ask(&win, &toast, &first);
    });
    banner
}

fn update_banner(banner: &libadwaita::Banner) {
    match transfer::waiting().first() {
        Some(first) => {
            // The title is markup.
            banner.set_title(&glib::markup_escape_text(&offer_title(&first.from, first.items.len())));
            banner.set_revealed(true);
        }
        None => banner.set_revealed(false),
    }
}

/// Register the notification actions and follow transfers (once, at startup).
pub fn wire(win: &libadwaita::ApplicationWindow, toast: &libadwaita::ToastOverlay, banner: &libadwaita::Banner) {
    let Some(app) = win.application() else { return };
    add_actions(&app, win, toast);
    let (weak, banner) = (win.downgrade(), banner.downgrade());
    glib::spawn_future_local(async move {
        let rx = transfer::events();
        let bus = gio::bus_get_future(gio::BusType::Session).await;
        let mut shown: HashMap<String, Shown> = HashMap::new();
        while let Ok(event) = rx.recv().await {
            let Some(app) = weak.upgrade().and_then(|w| w.application()) else {
                break;
            };
            let offers_changed = matches!(event, TransferEvent::Offered { .. } | TransferEvent::Gone { .. });
            if let TransferEvent::Gone { id } = &event {
                close_ask(id);
            }
            match &bus {
                Ok(bus) => notify(&app, bus, event, &mut shown).await,
                Err(e) => eprintln!("transfer notifications: no session bus: {e}"),
            }
            if let Some(banner) = banner.upgrade().filter(|_| offers_changed) {
                update_banner(&banner);
            }
        }
    });
}

thread_local! {
    /// The offer dialogs open, by offer id: one each, closed once the offer is answered elsewhere.
    static ASKING: std::cell::RefCell<HashMap<String, big_gtk_kit::alert::WeakAlert>> = std::cell::RefCell::default();
}

fn close_ask(id: &str) {
    if let Some(dlg) = ASKING.with_borrow_mut(|open| open.remove(id)).and_then(|weak| weak.upgrade()) {
        dlg.force_close();
    }
}

/// Offer `offer` in a dialog over the window: Accept, Save to… or Decline. Closing it
/// leaves the offer waiting.
fn ask(win: &libadwaita::ApplicationWindow, toast: &libadwaita::ToastOverlay, offer: &transfer::Waiting) {
    if let Some(open) = ASKING.with_borrow(|open| open.get(&offer.id).and_then(big_gtk_kit::alert::WeakAlert::upgrade)) {
        win.present();
        return open.present();
    }
    let dlg = big_gtk_kit::alert::Alert::new(
        Some(&super::raise_for_unprompted(win)),
        Some(&offer_title(&offer.from, offer.items.len())),
        Some(&offer_body(&offer.items, &offer.device)),
    );
    dlg.add_response("decline", &tr!("Decline"));
    dlg.add_response("save-to", &tr!("Save to…"));
    dlg.add_response("accept", &tr!("Accept"));
    dlg.set_response_appearance("accept", libadwaita::ResponseAppearance::Suggested);
    dlg.set_default_response(Some("accept"));
    dlg.set_close_response("later");
    let (id, win, toast) = (offer.id.clone(), win.downgrade(), toast.downgrade());
    dlg.connect_response(None, move |_, response| {
        ASKING.with_borrow_mut(|open| open.remove(&id));
        let (Some(win), Some(toast)) = (win.upgrade(), toast.upgrade()) else { return };
        match response {
            "accept" => accept_or_explain(&win, &toast, &id, None),
            "save-to" => save_to(&win, &toast, &id),
            "decline" => transfer::decline(&id),
            _ => {}
        }
    });
    ASKING.with_borrow_mut(|open| open.insert(offer.id.clone(), dlg.downgrade()));
    dlg.present();
}

fn accept_or_explain(win: &libadwaita::ApplicationWindow, toast: &libadwaita::ToastOverlay, id: &str, dir: Option<PathBuf>) {
    if !transfer::accept(id, dir) {
        explain_expired(win, toast);
    }
}

/// The window comes up from the tray to say it: the click may come from a notification.
fn explain_expired(win: &libadwaita::ApplicationWindow, toast: &libadwaita::ToastOverlay) {
    win.present();
    super::show_toast(toast, &tr!("This offer has expired. Ask them to send the files again."), 6);
}

/// Pick a folder for offer `id`, and accept it there.
fn save_to(win: &libadwaita::ApplicationWindow, toast: &libadwaita::ToastOverlay, id: &str) {
    if !transfer::waiting().iter().any(|o| o.id == id) {
        return explain_expired(win, toast);
    }
    let request = big_gtk_kit::file_dialog::FileRequest::select_folder().titled(tr!("Save the files in"));
    let (id, win_weak, toast) = (id.to_string(), win.downgrade(), toast.downgrade());
    big_gtk_kit::file_dialog::present(Some(win.upcast_ref()), request, move |result| {
        let (Some(dir), Some(win), Some(toast)) = (big_gtk_kit::file_dialog::local_path(result), win_weak.upgrade(), toast.upgrade()) else {
            return;
        };
        accept_or_explain(&win, &toast, &id, Some(dir));
    });
}

/// A transfer's progress notification, sent straight to `org.freedesktop.Notifications`:
/// GNOME Shell updates one of those in place, where it pops a `GApplication` notification
/// up anew on each update.
struct Shown {
    /// The notification server's id; 0 until it answered.
    id: u32,
    percent: u64,
    at: Instant,
    /// Of the updates after the first, from [`update_urgency`].
    urgency: u8,
}

/// The shortest time between two updates: BigDesktop's shell refuses a sender's notifications
/// past a few per second.
const PROGRESS_INTERVAL: Duration = Duration::from_millis(500);

const NOTIFICATIONS: &str = "org.freedesktop.Notifications";
const NOTIFICATIONS_PATH: &str = "/org/freedesktop/Notifications";

/// The specification's urgency levels.
const URGENCY_LOW: u8 = 0;
const URGENCY_NORMAL: u8 = 1;

/// The urgency of a progress notification's updates. GNOME Shell bounces its banner on every
/// update of a normal one, where a low one changes in place and then in the notification list;
/// Plasma updates a normal one in place, and keeps no low one.
async fn update_urgency(bus: &gio::DBusConnection) -> u8 {
    let server = bus
        .call_future(Some(NOTIFICATIONS), NOTIFICATIONS_PATH, NOTIFICATIONS, "GetServerInformation", None, None, gio::DBusCallFlags::NONE, -1)
        .await;
    match server {
        Ok(reply) if reply.get::<(String, String, String, String)>().is_some_and(|(name, ..)| name == "gnome-shell") => URGENCY_LOW,
        Ok(_) => URGENCY_NORMAL,
        Err(e) => {
            eprintln!("transfer progress notification: {e}");
            URGENCY_NORMAL
        }
    }
}

/// Show or update (`replaces`, 0 for a new one) a progress notification; its id.
async fn show_progress(
    bus: &gio::DBusConnection,
    replaces: u32,
    urgency: u8,
    title: &str,
    body: &str,
    percent: u64,
) -> Result<u32, glib::Error> {
    let hints = glib::VariantDict::new(None);
    hints.insert("desktop-entry", crate::APP_ID);
    hints.insert("urgency", urgency);
    // The progress bar of Plasma and other servers that draw one.
    hints.insert("value", i32::try_from(percent).unwrap_or(100));
    // Built item by item: a `Variant` inside a tuple's `to_variant` is boxed (`v`), where Notify takes `a{sv}`.
    let args = glib::Variant::tuple_from_iter([
        "BigLace".to_variant(),
        replaces.to_variant(),
        crate::APP_ID.to_variant(),
        title.to_variant(),
        body.to_variant(),
        Vec::<String>::new().to_variant(),
        hints.end(),
        (-1i32).to_variant(),
    ]);
    let reply = bus
        .call_future(
            Some(NOTIFICATIONS),
            NOTIFICATIONS_PATH,
            NOTIFICATIONS,
            "Notify",
            Some(&args),
            None,
            gio::DBusCallFlags::NONE,
            -1,
        )
        .await?;
    Ok(reply.get::<(u32,)>().map_or(0, |(id,)| id))
}

/// Take down a progress notification shown with [`show_progress`].
async fn close_progress(bus: &gio::DBusConnection, shown: Option<Shown>) {
    let Some(Shown { id, .. }) = shown.filter(|s| s.id != 0) else { return };
    let close = bus.call_future(
        Some(NOTIFICATIONS),
        NOTIFICATIONS_PATH,
        NOTIFICATIONS,
        "CloseNotification",
        Some(&(id,).to_variant()),
        None,
        gio::DBusCallFlags::NONE,
        -1,
    );
    if let Err(e) = close.await {
        eprintln!("transfer progress notification: {e}");
    }
}

/// Accept, Decline, Save to…, the offer itself and Open folder, for the notifications.
fn add_actions(app: &gtk4::Application, win: &libadwaita::ApplicationWindow, toast: &libadwaita::ToastOverlay) {
    let accept = gio::SimpleAction::new(ACCEPT, Some(glib::VariantTy::STRING));
    let (weak, weak_toast) = (win.downgrade(), toast.downgrade());
    accept.connect_activate(move |_, p| {
        if let (Some(id), Some(win), Some(toast)) = (p.and_then(|p| p.get::<String>()), weak.upgrade(), weak_toast.upgrade()) {
            accept_or_explain(&win, &toast, &id, None);
        }
    });
    app.add_action(&accept);
    let decline = gio::SimpleAction::new(DECLINE, Some(glib::VariantTy::STRING));
    decline.connect_activate(|_, p| {
        if let Some(id) = p.and_then(|p| p.get::<String>()) {
            transfer::decline(&id);
        }
    });
    app.add_action(&decline);
    let save_to_action = gio::SimpleAction::new(SAVE_TO, Some(glib::VariantTy::STRING));
    let (weak, weak_toast) = (win.downgrade(), toast.downgrade());
    save_to_action.connect_activate(move |_, p| {
        if let (Some(id), Some(win), Some(toast)) = (p.and_then(|p| p.get::<String>()), weak.upgrade(), weak_toast.upgrade()) {
            save_to(&win, &toast, &id);
        }
    });
    app.add_action(&save_to_action);
    let show = gio::SimpleAction::new(SHOW_OFFER, Some(glib::VariantTy::STRING));
    let (weak, weak_toast) = (win.downgrade(), toast.downgrade());
    show.connect_activate(move |_, p| {
        let (Some(id), Some(win), Some(toast)) = (p.and_then(|p| p.get::<String>()), weak.upgrade(), weak_toast.upgrade()) else {
            return;
        };
        match transfer::waiting().into_iter().find(|o| o.id == id) {
            Some(offer) => ask(&win, &toast, &offer),
            None => explain_expired(&win, &toast),
        }
    });
    app.add_action(&show);
    let open = gio::SimpleAction::new(OPEN_FOLDER, Some(glib::VariantTy::STRING));
    let weak = win.downgrade();
    open.connect_activate(move |_, p| {
        let (Some(path), Some(win)) = (p.and_then(|p| p.get::<String>()), weak.upgrade()) else {
            return;
        };
        gtk4::FileLauncher::new(Some(&gio::File::for_path(path))).launch(Some(&win), gio::Cancellable::NONE, |_| {});
    });
    app.add_action(&open);
}

/// One transfer event on the notifications (one notification per transfer, updated).
async fn notify(app: &gtk4::Application, bus: &gio::DBusConnection, event: TransferEvent, shown: &mut HashMap<String, Shown>) {
    match event {
        TransferEvent::Offered { id, from, device, items } => {
            app.send_notification(Some(&notification_id(&id)), &offer(&id, &from, &device, &items));
        }
        TransferEvent::Progress { id, from, done, total } => {
            let title = || trf!("Receiving files from {user}", "user" => crate::chat::label(&from));
            update_progress(app, bus, shown, id, title, done, total).await;
        }
        TransferEvent::Sending { id, to, done, total } => {
            let title = || trf!("Sending files to {user}", "user" => crate::chat::label(&to));
            update_progress(app, bus, shown, id, title, done, total).await;
        }
        TransferEvent::Received { id, from, dir, count } => {
            close_progress(bus, shown.remove(&id)).await;
            let n = gio::Notification::new(&if count == 1 {
                trf!("File received from {user}", "user" => crate::chat::label(&from))
            } else {
                trf!("{count} files received from {user}", "user" => crate::chat::label(&from), "count" => count.to_string())
            });
            n.set_body(Some(&dir.to_string_lossy()));
            let path = dir.to_string_lossy().into_owned();
            n.add_button_with_target_value(&tr!("Open folder"), &format!("app.{OPEN_FOLDER}"), Some(&path.to_variant()));
            app.send_notification(Some(&notification_id(&id)), &n);
        }
        TransferEvent::Failed { id, from, reason } => {
            close_progress(bus, shown.remove(&id)).await;
            let n = gio::Notification::new(&trf!("Couldn't receive the files from {user}", "user" => crate::chat::label(&from)));
            n.set_body(Some(&reason));
            app.send_notification(Some(&notification_id(&id)), &n);
        }
        TransferEvent::Gone { id } => {
            close_progress(bus, shown.remove(&id)).await;
            app.withdraw_notification(&notification_id(&id));
        }
        // Bytes can arrive before the word that they were accepted.
        TransferEvent::Answered { action: Action::Accept, ref id, .. } if shown.contains_key(id) => {}
        TransferEvent::Answered { id, to, action, count } => {
            close_progress(bus, shown.remove(&id)).await;
            app.send_notification(Some(&notification_id(&id)), &gio::Notification::new(&answer(&to, action, count)));
        }
    }
}

/// A transfer's progress, on one notification updated in place (its first update replaces the
/// offer, or the word that it was accepted).
async fn update_progress(
    app: &gtk4::Application,
    bus: &gio::DBusConnection,
    shown: &mut HashMap<String, Shown>,
    id: String,
    title: impl FnOnce() -> String,
    done: u64,
    total: u64,
) {
    let percent = (done * 100).checked_div(total).unwrap_or(100);
    let (replaces, updates) = match shown.get(&id) {
        Some(s) if s.percent == percent || s.at.elapsed() < PROGRESS_INTERVAL => return,
        Some(s) => (Some(s.id), s.urgency),
        None => {
            app.withdraw_notification(&notification_id(&id));
            (None, update_urgency(bus).await)
        }
    };
    let title = title();
    let body = format!("{percent}% · {} / {}", glib::format_size(done), glib::format_size(total));
    // The first one shows a banner. GNOME Shell judges an update by the urgency the
    // notification had before it, so a low urgency for the updates goes out with the first.
    let urgency = if replaces.is_some() { updates } else { URGENCY_NORMAL };
    // A refused update keeps the notification it would have changed.
    let mut progress_id = replaces.unwrap_or(0);
    match show_progress(bus, replaces.unwrap_or(0), urgency, &title, &body, percent).await {
        Ok(id) => progress_id = id,
        Err(e) => eprintln!("transfer progress notification: {e}"),
    }
    if replaces.is_none() && progress_id != 0 && updates != URGENCY_NORMAL {
        if let Err(e) = show_progress(bus, progress_id, updates, &title, &body, percent).await {
            eprintln!("transfer progress notification: {e}");
        }
    }
    shown.insert(id, Shown { id: progress_id, percent, at: Instant::now(), urgency: updates });
}

fn offer_title(from: &str, count: usize) -> String {
    if count == 1 {
        trf!("{user} wants to send you a file", "user" => crate::chat::label(from))
    } else {
        trf!("{user} wants to send you {count} files", "user" => crate::chat::label(from), "count" => count.to_string())
    }
}

/// The first names of `items`, their size and the device they come from (none on the local network).
fn offer_body(items: &[transfer::Item], device: &str) -> String {
    let total: u64 = items.iter().map(|i| i.size).sum();
    let names: Vec<&str> = items.iter().take(3).map(|i| i.name.as_str()).collect();
    let more = if items.len() > 3 { " …" } else { "" };
    let size = glib::format_size(total);
    if device.is_empty() {
        format!("{}{more}\n{size}", names.join(", "))
    } else {
        format!("{}{more}\n{size} · {device}", names.join(", "))
    }
}

/// `from` offers `items`, with Accept, Save to… and Decline; a click opens the offer in the window.
fn offer(id: &str, from: &str, device: &str, items: &[transfer::Item]) -> gio::Notification {
    let n = gio::Notification::new(&offer_title(from, items.len()));
    n.set_body(Some(&offer_body(items, device)));
    n.set_priority(gio::NotificationPriority::High);
    n.set_default_action_and_target_value(&format!("app.{SHOW_OFFER}"), Some(&id.to_variant()));
    n.add_button_with_target_value(&tr!("Accept"), &format!("app.{ACCEPT}"), Some(&id.to_variant()));
    n.add_button_with_target_value(&tr!("Save to…"), &format!("app.{SAVE_TO}"), Some(&id.to_variant()));
    n.add_button_with_target_value(&tr!("Decline"), &format!("app.{DECLINE}"), Some(&id.to_variant()));
    n
}

/// What `to` did with files we sent.
fn answer(to: &str, action: Action, count: usize) -> String {
    match action {
        Action::Accept => trf!("{user} accepted: sending…", "user" => crate::chat::label(to)),
        Action::Decline => trf!("{user} declined the files", "user" => crate::chat::label(to)),
        Action::Done if count == 1 => trf!("{user} received the file", "user" => crate::chat::label(to)),
        Action::Done => trf!("{user} received the {count} files", "user" => crate::chat::label(to), "count" => count.to_string()),
        _ => trf!("{user} couldn't receive the files", "user" => crate::chat::label(to)),
    }
}
