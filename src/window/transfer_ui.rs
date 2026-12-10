//! Sending files to a device and receiving them (see `crate::transfer`): the
//! file picker behind a device's send button, and the notifications that
//! offer Accept, Save to… and Decline, show progress and say how it went.

use gtk4::{gio, glib, prelude::*};
use std::collections::HashMap;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use crate::transfer::{self, Action, TransferEvent};
use crate::{tr, trf};

/// App actions, from the notifications: the offer's id (Open folder: the path).
const ACCEPT: &str = "transfer-accept";
const SAVE_TO: &str = "transfer-save-to";
const DECLINE: &str = "transfer-decline";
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
    let dialog = gtk4::FileDialog::builder()
        .title(trf!("Send files to {name}", "name" => name))
        .modal(true)
        .build();
    let (name, toast) = (name.to_string(), toast.clone());
    dialog.open_multiple(Some(win), gio::Cancellable::NONE, move |result| {
        let Ok(list) = result else { return };
        let paths: Vec<PathBuf> = (0..list.n_items())
            .filter_map(|i| list.item(i).and_downcast::<gio::File>())
            .filter_map(|f| f.path())
            .collect();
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

/// Register the notification actions and follow transfers (once, at startup).
pub fn wire(win: &libadwaita::ApplicationWindow) {
    let Some(app) = win.application() else { return };
    add_actions(&app, win);
    let weak = win.downgrade();
    glib::spawn_future_local(async move {
        let rx = transfer::events();
        let bus = gio::bus_get_future(gio::BusType::Session).await;
        let mut shown: HashMap<String, Shown> = HashMap::new();
        while let Ok(event) = rx.recv().await {
            let Some(app) = weak.upgrade().and_then(|w| w.application()) else {
                break;
            };
            match &bus {
                Ok(bus) => notify(&app, bus, event, &mut shown).await,
                Err(e) => eprintln!("transfer notifications: no session bus: {e}"),
            }
        }
    });
}

/// A receive's progress notification, sent straight to `org.freedesktop.Notifications`:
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

/// Accept, Decline, Save to… and Open folder, for the notifications' buttons.
fn add_actions(app: &gtk4::Application, win: &libadwaita::ApplicationWindow) {
    let accept = gio::SimpleAction::new(ACCEPT, Some(glib::VariantTy::STRING));
    accept.connect_activate(|_, p| {
        if let Some(id) = p.and_then(|p| p.get::<String>()) {
            transfer::accept(&id, None);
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
    let save_to = gio::SimpleAction::new(SAVE_TO, Some(glib::VariantTy::STRING));
    let weak = win.downgrade();
    save_to.connect_activate(move |_, p| {
        let (Some(id), Some(win)) = (p.and_then(|p| p.get::<String>()), weak.upgrade()) else {
            return;
        };
        let dialog = gtk4::FileDialog::builder().title(tr!("Save the files in")).modal(true).build();
        dialog.select_folder(Some(&win), gio::Cancellable::NONE, move |result| {
            if let Some(dir) = result.ok().and_then(|f| f.path()) {
                transfer::accept(&id, Some(dir));
            }
        });
    });
    app.add_action(&save_to);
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
        TransferEvent::Progress { id, from, done, total } => show_receive_progress(app, bus, shown, id, &from, done, total).await,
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
        TransferEvent::Answered { id, to, action, count } => {
            app.send_notification(Some(&notification_id(&id)), &gio::Notification::new(&answer(&to, action, count)));
        }
    }
}

/// A receive's progress, on one notification updated in place (its first update replaces the offer).
async fn show_receive_progress(
    app: &gtk4::Application,
    bus: &gio::DBusConnection,
    shown: &mut HashMap<String, Shown>,
    id: String,
    from: &str,
    done: u64,
    total: u64,
) {
    let percent = (done * 100).checked_div(total).unwrap_or(100);
    let (replaces, updates) = match shown.get(&id) {
        Some(s) if s.percent == percent || s.at.elapsed() < PROGRESS_INTERVAL => return,
        Some(s) => (Some(s.id), s.urgency),
        None => {
            // The offer's Accept and Decline are answered now.
            app.withdraw_notification(&notification_id(&id));
            (None, update_urgency(bus).await)
        }
    };
    let title = trf!("Receiving files from {user}", "user" => crate::chat::label(from));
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

/// `from` offers `items`: their names and size, with Accept, Save to… and Decline.
fn offer(id: &str, from: &str, device: &str, items: &[transfer::Item]) -> gio::Notification {
    let total: u64 = items.iter().map(|i| i.size).sum();
    let n = gio::Notification::new(&if items.len() == 1 {
        trf!("{user} wants to send you a file", "user" => crate::chat::label(from))
    } else {
        trf!("{user} wants to send you {count} files", "user" => crate::chat::label(from), "count" => items.len().to_string())
    });
    let names: Vec<&str> = items.iter().take(3).map(|i| i.name.as_str()).collect();
    let more = if items.len() > 3 { " …" } else { "" };
    n.set_body(Some(&format!("{}{more}\n{} · {device}", names.join(", "), glib::format_size(total))));
    n.set_priority(gio::NotificationPriority::High);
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
