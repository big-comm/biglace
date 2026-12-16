//! Sending files to a device and receiving them (see `crate::transfer`): the
//! file picker behind a device's send button, the bar across the window that
//! offers Accept, Save to… and Decline, the sidebar list of transfers with
//! their progress and Cancel, and the notifications that say the same outside
//! the window.

use gtk4::{gio, glib, prelude::*};
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::path::PathBuf;
use std::rc::Rc;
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
    send: impl FnOnce(&[PathBuf]) -> Result<(), String> + Send + 'static,
) {
    let request =
        big_gtk_kit::file_dialog::FileRequest::open_files().titled(trf!("Send files to {name}", "name" => name));
    let toast = toast.clone();
    big_gtk_kit::file_dialog::present_multiple(Some(win.upcast_ref()), request, move |result| {
        let paths = big_gtk_kit::file_dialog::local_paths(result);
        if paths.is_empty() {
            return;
        }
        let toast = toast.clone();
        // The sidebar list follows it from here.
        super::run_in_background(
            move || send(&paths),
            move |r| {
                if let Err(e) = r {
                    super::show_toast(&toast, &e, 8);
                }
            },
        );
    });
}

/// One bar in `bars` per offer still waiting, named by its id: rebuilt only when that set
/// changes, so a button under the keyboard keeps its focus.
fn update_offer_bars(bars: &gtk4::Box, win: &libadwaita::ApplicationWindow, toast: &libadwaita::ToastOverlay) {
    let offers = transfer::waiting();
    if big_gtk_kit::widget_tree::children(bars).map(|bar| bar.widget_name()).eq(offers.iter().map(|o| o.id.as_str())) {
        return;
    }
    while let Some(bar) = bars.first_child() {
        bars.remove(&bar);
    }
    for offer in offers {
        bars.append(&offer_bar(&offer, win, toast));
    }
}

fn offer_bar(offer: &transfer::Waiting, win: &libadwaita::ApplicationWindow, toast: &libadwaita::ToastOverlay) -> gtk4::Box {
    let name = crate::chat::label(&offer.from);
    let avatar = libadwaita::Avatar::new(36, Some(&name.replace(['(', ')'], "")), true);
    match crate::chat::lan_key(&offer.from) {
        Some(key) => crate::avatars::bind_lan(&avatar, key),
        None => crate::avatars::bind(&avatar, &offer.from),
    }
    let title_text = offer_title(&offer.from, offer.items.len());
    let body_text = offer_body(&offer.items, &offer.device);
    let title = gtk4::Label::builder().label(&title_text).xalign(0.0).wrap(true).css_classes(["heading"]).build();
    let body = gtk4::Label::builder()
        .label(&body_text)
        .xalign(0.0)
        .ellipsize(gtk4::pango::EllipsizeMode::Middle)
        .css_classes(["dim-label", "numeric"])
        .build();
    let texts = gtk4::Box::new(gtk4::Orientation::Vertical, 2);
    texts.set_hexpand(true);
    texts.set_valign(gtk4::Align::Center);
    texts.append(&title);
    texts.append(&body);
    let button = |label: String, id: &str, act: fn(&libadwaita::ApplicationWindow, &libadwaita::ToastOverlay, &str)| {
        let b = gtk4::Button::builder().label(label).valign(gtk4::Align::Center).focus_on_click(false).build();
        let (id, win, toast) = (id.to_string(), win.downgrade(), toast.downgrade());
        b.connect_clicked(move |_| {
            if let (Some(win), Some(toast)) = (win.upgrade(), toast.upgrade()) {
                act(&win, &toast, &id);
            }
        });
        b
    };
    let decline = button(tr!("Decline"), &offer.id, |_, _, id| transfer::decline(id));
    let save = button(tr!("Save to…"), &offer.id, save_to);
    let accept = button(tr!("Accept"), &offer.id, |win, toast, id| accept_or_explain(win, toast, id, None));
    accept.add_css_class("suggested-action");
    let buttons = gtk4::Box::new(gtk4::Orientation::Horizontal, 6);
    buttons.set_valign(gtk4::Align::Center);
    buttons.append(&decline);
    buttons.append(&save);
    buttons.append(&accept);
    let bar = gtk4::Box::new(gtk4::Orientation::Horizontal, 12);
    bar.set_widget_name(&offer.id);
    bar.add_css_class("offer-bar");
    bar.set_accessible_role(gtk4::AccessibleRole::Group);
    bar.update_property(&[gtk4::accessible::Property::Label(&format!("{title_text}: {body_text}"))]);
    bar.append(&avatar);
    bar.append(&texts);
    bar.append(&buttons);
    bar
}

/// Register the notification actions and follow transfers (once, at startup): the offer `bars`
/// across the window, where nothing takes the focus, so a key typed elsewhere answers no offer;
/// the sidebar `list`; and the notifications.
pub fn wire(win: &libadwaita::ApplicationWindow, toast: &libadwaita::ToastOverlay, bars: &gtk4::Box, list: &gtk4::Box) {
    let Some(app) = win.application() else { return };
    add_actions(&app, win, toast);
    let transfers = Transfers { list: list.clone(), rows: Rc::default() };
    let (weak, weak_toast, bars) = (win.downgrade(), toast.downgrade(), bars.downgrade());
    glib::spawn_future_local(async move {
        let rx = transfer::events();
        let bus = gio::bus_get_future(gio::BusType::Session).await;
        let _cancel = bus.as_ref().ok().map(cancel_from_notifications);
        let mut shown: HashMap<String, Shown> = HashMap::new();
        while let Ok(event) = rx.recv().await {
            let (Some(win), Some(toast)) = (weak.upgrade(), weak_toast.upgrade()) else { break };
            let Some(app) = win.application() else { break };
            if let Some(bars) = bars.upgrade().filter(|_| matches!(event, TransferEvent::Offered { .. } | TransferEvent::Gone { .. })) {
                update_offer_bars(&bars, &win, &toast);
            }
            transfers.follow(&event);
            match &bus {
                Ok(bus) => notify(&app, bus, event, &mut shown).await,
                Err(e) => eprintln!("transfer notifications: no session bus: {e}"),
            }
        }
    });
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

/// A progress notification's Cancel button: its action key is this, then the transfer's id.
const CANCEL_KEY: &str = "transfer-cancel:";

/// Cancel the transfer whose progress notification's Cancel was clicked; it listens as long as
/// the subscription is kept. Closing the notification only hides it.
fn cancel_from_notifications(bus: &gio::DBusConnection) -> gio::SignalSubscription {
    bus.subscribe_to_signal(
        Some(NOTIFICATIONS),
        Some(NOTIFICATIONS),
        Some("ActionInvoked"),
        Some(NOTIFICATIONS_PATH),
        None,
        gio::DBusSignalFlags::NONE,
        |signal| {
            let Some((_, key)) = signal.parameters.get::<(u32, String)>() else { return };
            if let Some(id) = key.strip_prefix(CANCEL_KEY) {
                transfer::cancel(id);
            }
        },
    )
}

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

/// Show or update (`replaces`, 0 for a new one) the progress notification of transfer `id`,
/// with a Cancel button; the notification's id.
async fn show_progress(
    bus: &gio::DBusConnection,
    id: &str,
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
        vec![format!("{CANCEL_KEY}{id}"), tr!("Cancel")].to_variant(),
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

/// Accept, Decline, Save to…, the offer's bar and Open folder, for the notifications.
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
        // Its bar waits across the window.
        if transfer::waiting().iter().any(|o| o.id == id) {
            win.present();
        } else {
            explain_expired(&win, &toast);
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
        // The sidebar list shows these.
        TransferEvent::Receiving { .. } | TransferEvent::Preparing { .. } | TransferEvent::Asked { .. } | TransferEvent::Unanswered { .. } => {}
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
    match show_progress(bus, &id, replaces.unwrap_or(0), urgency, &title, &body, percent).await {
        Ok(id) => progress_id = id,
        Err(e) => eprintln!("transfer progress notification: {e}"),
    }
    if replaces.is_none() && progress_id != 0 && updates != URGENCY_NORMAL {
        if let Err(e) = show_progress(bus, &id, progress_id, updates, &title, &body, percent).await {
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
        Action::Cancel => trf!("{user} canceled the transfer", "user" => crate::chat::label(to)),
        Action::Failed | Action::Offer => trf!("{user} couldn't receive the files", "user" => crate::chat::label(to)),
    }
}

/// The transfers in the sidebar list, by id.
struct Transfers {
    list: gtk4::Box,
    rows: Rc<RefCell<HashMap<String, TransferRow>>>,
}

impl Transfers {
    fn follow(&self, event: &TransferEvent) {
        match event {
            TransferEvent::Preparing { id, to, name, count, total } => {
                self.add(id, true, to, name, *count);
                self.with(id, |row| {
                    row.status.set_text(&trf!("Preparing the files for {name}…", "name" => crate::chat::label(to)));
                    row.total.set(*total);
                    row.amount.set_text(&glib::format_size(*total));
                });
            }
            TransferEvent::Asked { id } => self.with(id, |row| {
                row.status.set_text(&trf!("Waiting for {name} to accept…", "name" => crate::chat::label(&row.who)));
            }),
            TransferEvent::Receiving { id, from, name, count, total } => {
                self.add(id, false, from, name, *count);
                self.with(id, |row| row.set_progress(0, *total));
            }
            TransferEvent::Progress { id, done, total, .. } | TransferEvent::Sending { id, done, total, .. } => {
                self.with(id, |row| row.set_progress(*done, *total));
            }
            TransferEvent::Answered { id, action: Action::Accept, .. } => self.with(id, |row| {
                if !row.bar.is_visible() {
                    row.set_progress(0, row.total.get());
                }
            }),
            TransferEvent::Answered { id, to, action, count } => self.with(id, |row| row.finish(&answer(to, *action, *count), None)),
            TransferEvent::Unanswered { id, to } => self.with(id, |row| {
                row.finish(&trf!("{user} didn't answer", "user" => crate::chat::label(to)), None);
            }),
            TransferEvent::Received { id, from, dir, count } => {
                let text = if *count == 1 {
                    trf!("File received from {user}", "user" => crate::chat::label(from))
                } else {
                    trf!("{count} files received from {user}", "user" => crate::chat::label(from), "count" => count.to_string())
                };
                self.with(id, |row| row.finish(&text, Some(dir.clone())));
            }
            TransferEvent::Failed { id, from, reason } => self.with(id, |row| {
                row.finish(&trf!("Couldn't receive the files from {user}", "user" => crate::chat::label(from)), None);
                row.amount.set_text(reason);
                row.amount.set_visible(true);
            }),
            TransferEvent::Gone { id } => self.remove(id),
            TransferEvent::Offered { .. } => {}
        }
    }

    fn with(&self, id: &str, f: impl FnOnce(&TransferRow)) {
        if let Some(row) = self.rows.borrow().get(id) {
            f(row);
        }
    }

    fn remove(&self, id: &str) {
        drop_row(&self.list, &self.rows, id);
    }

    /// A new row for transfer `id`, sending to or receiving from `who`, at the top.
    fn add(&self, id: &str, sending: bool, who: &str, name: &str, count: usize) {
        self.remove(id);
        let row = TransferRow::build(sending, who, name, count);
        let (weak_list, rows, key) = (self.list.downgrade(), Rc::downgrade(&self.rows), id.to_string());
        let drop_this = move || {
            if let (Some(list), Some(rows)) = (weak_list.upgrade(), rows.upgrade()) {
                drop_row(&list, &rows, &key);
            }
        };
        let (id_owned, drop_now) = (id.to_string(), drop_this.clone());
        row.cancel.connect_clicked(move |_| {
            drop_now();
            transfer::cancel(&id_owned);
        });
        row.close.connect_clicked(move |_| drop_this());
        self.list.prepend(&row.root);
        self.list.set_visible(true);
        self.rows.borrow_mut().insert(id.to_string(), row);
    }
}

/// Take row `id` out of `list`, hiding the list once empty.
fn drop_row(list: &gtk4::Box, rows: &RefCell<HashMap<String, TransferRow>>, id: &str) {
    let removed = rows.borrow_mut().remove(id);
    if let Some(row) = removed {
        list.remove(&row.root);
    }
    list.set_visible(list.first_child().is_some());
}

/// One transfer in the sidebar: what, with whom, how far, and Cancel; once over, the outcome
/// with Open folder for files received, and Close.
struct TransferRow {
    root: gtk4::Box,
    status: gtk4::Label,
    bar: gtk4::ProgressBar,
    amount: gtk4::Label,
    cancel: gtk4::Button,
    open: gtk4::Button,
    close: gtk4::Button,
    /// The other side.
    who: String,
    sending: bool,
    /// Bytes in all.
    total: Cell<u64>,
}

impl TransferRow {
    fn build(sending: bool, who: &str, name: &str, count: usize) -> Self {
        let icon = gtk4::Image::from_icon_name(if sending { "go-up-symbolic" } else { "go-down-symbolic" });
        icon.set_valign(gtk4::Align::Start);
        let what = if count == 1 { name.to_string() } else { trf!("{count} files", "count" => count.to_string()) };
        let title = gtk4::Label::builder()
            .label(&what)
            .xalign(0.0)
            .ellipsize(gtk4::pango::EllipsizeMode::Middle)
            .tooltip_text(&what)
            .css_classes(["heading"])
            .build();
        let status = gtk4::Label::builder()
            .xalign(0.0)
            .wrap(true)
            .wrap_mode(gtk4::pango::WrapMode::WordChar)
            .css_classes(["caption"])
            .build();
        let texts = gtk4::Box::new(gtk4::Orientation::Vertical, 2);
        texts.set_hexpand(true);
        texts.append(&title);
        texts.append(&status);
        let icon_button = |icon: &str, name: String| {
            let button = gtk4::Button::builder().icon_name(icon).tooltip_text(&name).valign(gtk4::Align::Start).css_classes(["flat", "circular"]).build();
            button.update_property(&[gtk4::accessible::Property::Label(&name)]);
            button
        };
        let open = icon_button("folder-open-symbolic", tr!("Open folder"));
        open.set_visible(false);
        let cancel = icon_button("window-close-symbolic", tr!("Cancel"));
        let close = icon_button("window-close-symbolic", tr!("Close"));
        close.set_visible(false);
        let top = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
        top.append(&icon);
        top.append(&texts);
        top.append(&open);
        top.append(&cancel);
        top.append(&close);
        let bar = gtk4::ProgressBar::builder().visible(false).build();
        let amount = gtk4::Label::builder()
            .xalign(0.0)
            .wrap(true)
            .wrap_mode(gtk4::pango::WrapMode::WordChar)
            .css_classes(["caption", "dim-label", "numeric"])
            .build();
        let root = gtk4::Box::new(gtk4::Orientation::Vertical, 6);
        root.add_css_class("transfer-row");
        root.set_accessible_role(gtk4::AccessibleRole::ListItem);
        root.update_property(&[gtk4::accessible::Property::Label(&what)]);
        root.append(&top);
        root.append(&bar);
        root.append(&amount);
        Self { root, status, bar, amount, cancel, open, close, who: who.to_string(), sending, total: Cell::new(0) }
    }

    fn set_progress(&self, done: u64, total: u64) {
        self.total.set(total);
        let percent = (done * 100).checked_div(total).unwrap_or(0);
        let user = crate::chat::label(&self.who);
        self.status.set_text(&if self.sending {
            trf!("Sending files to {user}", "user" => user)
        } else {
            trf!("Receiving files from {user}", "user" => user)
        });
        self.bar.set_visible(true);
        #[expect(clippy::cast_precision_loss, reason = "a fraction for a progress bar")]
        self.bar.set_fraction(if total == 0 { 0.0 } else { done as f64 / total as f64 });
        self.amount.set_text(&format!("{percent}% · {} / {}", glib::format_size(done), glib::format_size(total)));
    }

    /// Over: `outcome`, and the folder the files arrived in.
    fn finish(&self, outcome: &str, dir: Option<PathBuf>) {
        self.status.set_text(outcome);
        self.bar.set_visible(false);
        self.amount.set_visible(false);
        self.cancel.set_visible(false);
        self.close.set_visible(true);
        if let Some(dir) = dir {
            self.open.set_action_target_value(Some(&dir.to_string_lossy().to_variant()));
            self.open.set_action_name(Some(&format!("app.{OPEN_FOLDER}")));
            self.open.set_visible(true);
        }
    }
}
