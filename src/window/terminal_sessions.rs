//! The terminal of another computer: the sessions its AshyTerm keeps open come
//! first, to join one or start one it keeps too. A password, when the account
//! takes none of this computer's keys, is asked once and replaced by the key.

#[cfg(target_os = "linux")]
use gtk4::prelude::*;
#[cfg(target_os = "linux")]
use libadwaita::prelude::*;

#[cfg(target_os = "linux")]
use crate::kept_sessions::{KeptSession, Listing};
#[cfg(target_os = "linux")]
use crate::{tr, trf};

#[cfg(target_os = "linux")]
const TERMINAL_ICON: &str = "utilities-terminal-symbolic";
/// Sessions in view at once; the list scrolls past them.
#[cfg(target_os = "linux")]
const VISIBLE_SESSIONS: usize = 7;

/// The computer whose terminal opens: `name` for people, `host` and `login` for ssh.
#[cfg(target_os = "linux")]
#[derive(Clone)]
struct Remote {
    name: String,
    host: String,
    login: String,
}

/// Open the terminal of `name` as `login` from `button`, which waits while the
/// computer is asked; `address` resolves its host on a worker.
pub(super) fn open(
    button: &gtk4::Button,
    toast: &libadwaita::ToastOverlay,
    name: String,
    login: String,
    address: impl FnOnce() -> String + Send + 'static,
) {
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (button, name);
        super::peer_row::spawn_launcher(toast.clone(), move || {
            crate::launchers::open_terminal(&address(), &login)
        });
    }
    #[cfg(target_os = "linux")]
    {
        set_busy(button, true);
        let (button, toast) = (button.clone(), toast.clone());
        super::run_in_background(
            move || {
                let remote = Remote {
                    name,
                    host: address(),
                    login,
                };
                let listing = ask(&remote, None);
                (remote, listing)
            },
            move |(remote, listing)| {
                set_busy(&button, false);
                answer(&button, &toast, remote, listing, false);
            },
        );
    }
}

#[cfg(target_os = "linux")]
fn set_busy(button: &gtk4::Button, busy: bool) {
    button.set_sensitive(!busy);
    if busy {
        button.set_child(Some(&libadwaita::Spinner::new()));
    } else {
        button.set_icon_name(TERMINAL_ICON);
    }
}

#[cfg(target_os = "linux")]
fn ask(remote: &Remote, password: Option<&str>) -> Listing {
    match crate::launchers::ssh_target(&remote.host, &remote.login) {
        Some(target) => crate::kept_sessions::list(&target, password),
        // The plain terminal says why the address can't be used.
        None => Listing::Failed(String::new()),
    }
}

#[cfg(target_os = "linux")]
fn answer(
    button: &gtk4::Button,
    toast: &libadwaita::ToastOverlay,
    remote: Remote,
    listing: Listing,
    retried: bool,
) {
    match listing {
        Listing::Kept(kept) if kept.is_empty() => join(toast, &remote, "new"),
        Listing::Kept(kept) => pick(toast, remote, &kept),
        Listing::Refused => ask_password(button, toast, remote, retried),
        // An empty reason is ssh's, which the terminal shows in its own words.
        Listing::Failed(reason) => {
            if !reason.is_empty() {
                super::show_toast(toast, &trf!("Error: {error}", "error" => reason), 6);
            }
            open_plain(toast, remote);
        }
        Listing::NoAshyTerm => open_plain(toast, remote),
    }
}

/// An ordinary ssh terminal there.
#[cfg(target_os = "linux")]
fn open_plain(toast: &libadwaita::ToastOverlay, remote: Remote) {
    super::peer_row::spawn_launcher(toast.clone(), move || {
        crate::launchers::open_terminal(&remote.host, &remote.login)
    });
}

#[cfg(target_os = "linux")]
fn join(toast: &libadwaita::ToastOverlay, remote: &Remote, session: &str) {
    let (remote, session) = (remote.clone(), session.to_owned());
    super::peer_row::spawn_launcher(toast.clone(), move || {
        crate::launchers::open_kept_session(&remote.host, &remote.login, &session)
    });
}

/// "New session", or one of the sessions AshyTerm keeps open there.
#[cfg(target_os = "linux")]
fn pick(toast: &libadwaita::ToastOverlay, remote: Remote, kept: &[KeptSession]) {
    let dialog = big_gtk_kit::dialog::Dialog::builder(Some(toast))
        .title(trf!("Terminal sessions on {name}", "name" => remote.name))
        .content_width(480)
        .build();
    let page = libadwaita::PreferencesPage::new();

    let start = libadwaita::PreferencesGroup::new();
    let new_row = libadwaita::ButtonRow::builder()
        .title(tr!("New session"))
        .start_icon_name("list-add-symbolic")
        .build();
    start.add(&new_row);
    page.add(&start);

    let open = libadwaita::PreferencesGroup::builder()
        .description(tr!(
            "AshyTerm keeps these open. Continue one where it was, or start a new one."
        ))
        .build();
    let list = gtk4::ListBox::builder()
        .selection_mode(gtk4::SelectionMode::None)
        .css_classes(["boxed-list"])
        .build();
    for session in kept {
        let started = started(session.created);
        let when = match (session.clients > 0, started.is_empty()) {
            (true, false) => trf!("{time} · open on the computer too", "time" => started),
            (true, true) => tr!("Open on the computer too"),
            (false, _) => started,
        };
        let program = if session.running.is_empty() {
            tr!("Shell")
        } else {
            session.running.clone()
        };
        let row = libadwaita::ActionRow::builder()
            .use_markup(false)
            .title_lines(1)
            .subtitle_lines(1)
            .tooltip_text(session.cwd.as_str())
            .activatable(true)
            .build();
        row.set_title(program.as_str());
        row.set_subtitle(&short_path(&session.cwd));
        let time = gtk4::Label::builder()
            .label(when)
            .css_classes(["dim-label", "caption"])
            .build();
        row.add_suffix(&time);
        row.add_suffix(&gtk4::Image::from_icon_name("go-next-symbolic"));
        let (weak, toast, remote, id) = (
            dialog.downgrade(),
            toast.clone(),
            remote.clone(),
            session.id.clone(),
        );
        row.connect_activated(move |_| {
            if let Some(dialog) = weak.upgrade() {
                dialog.close();
            }
            join(&toast, &remote, &id);
        });
        list.append(&row);
    }
    let scrolled = gtk4::ScrolledWindow::builder()
        .hscrollbar_policy(gtk4::PolicyType::Never)
        .propagate_natural_height(true)
        .css_classes(["card", "scrolling-list"])
        .overflow(gtk4::Overflow::Hidden)
        .child(&list)
        .build();
    // Measured before the dialog opens, which takes its size then; a shorter
    // list keeps its natural height.
    if kept.len() > VISIBLE_SESSIONS {
        let mut height = 0;
        for index in 0..VISIBLE_SESSIONS as i32 {
            if let Some(row) = list.row_at_index(index) {
                height += row.measure(gtk4::Orientation::Vertical, -1).1;
            }
        }
        scrolled.set_max_content_height(height);
    }
    open.add(&scrolled);
    page.add(&open);

    let (weak, toast) = (dialog.downgrade(), toast.clone());
    new_row.connect_activated(move |_| {
        if let Some(dialog) = weak.upgrade() {
            dialog.close();
        }
        join(&toast, &remote, "new");
    });

    let view = libadwaita::ToolbarView::new();
    view.add_top_bar(&big_gtk_kit::window_handle::header_bar(
        libadwaita::HeaderBar::builder(),
    ));
    view.set_content(Some(&page));
    dialog.dialog().set_child(Some(&view));
    dialog.present();
}

/// A long path keeps its last two folders, which tell sessions apart.
#[cfg(target_os = "linux")]
fn short_path(path: &str) -> String {
    let parts: Vec<&str> = path.trim_end_matches('/').split('/').collect();
    match parts.as_slice() {
        [_, _, _, _, .., parent, last] => format!("…/{parent}/{last}"),
        _ => path.to_owned(),
    }
}

/// When a session started: the clock today, the date before.
#[cfg(target_os = "linux")]
fn started(created: f64) -> String {
    if !created.is_finite() || created <= 0.0 {
        return String::new();
    }
    let Ok(at) = gtk4::glib::DateTime::from_unix_local(created as i64) else {
        return String::new();
    };
    let today = gtk4::glib::DateTime::now_local()
        .is_ok_and(|now| (now.year(), now.day_of_year()) == (at.year(), at.day_of_year()));
    let pattern = if today { "%H:%M" } else { "%x" };
    at.format(pattern)
        .map(|text| text.to_string())
        .unwrap_or_default()
}

/// The account's password, used once to add this computer's key there.
#[cfg(target_os = "linux")]
fn ask_password(
    button: &gtk4::Button,
    toast: &libadwaita::ToastOverlay,
    remote: Remote,
    retried: bool,
) {
    let body = if retried {
        trf!("{name} didn't accept the password.", "name" => remote.name)
    } else {
        trf!(
            "BigLace adds this computer's key to {user} on {name}, as ssh-copy-id does. Next time it signs in with the key, no password.",
            "user" => remote.login,
            "name" => remote.name
        )
    };
    let alert = big_gtk_kit::alert::Alert::new(Some(toast), None, None);
    let face = super::alert_face::face(
        alert.dialog(),
        &super::alert_face::symbol("utilities-terminal-symbolic", super::alert_face::Tone::Plain),
        &trf!("Sign in to {name}", "name" => remote.name),
        &body,
    );
    let entry = big_gtk_kit::password::password_row(
        libadwaita::PasswordEntryRow::builder()
            .title(tr!("Password"))
            .activates_default(true),
    );
    let list = gtk4::ListBox::builder()
        .selection_mode(gtk4::SelectionMode::None)
        .css_classes(["boxed-list"])
        .build();
    list.append(&entry);
    face.append(&list);
    alert.add_responses(&[("cancel", &tr!("Cancel")), ("sign-in", &tr!("Sign in"))]);
    alert
        .dialog()
        .set_response_appearance("sign-in", libadwaita::ResponseAppearance::Suggested);
    alert.set_default_response(Some("sign-in"));
    alert.dialog().set_close_response("cancel");
    let (button, toast, typed) = (button.clone(), toast.clone(), entry.clone());
    alert.choose(move |response| {
        if response != "sign-in" {
            return;
        }
        let password = typed.text().to_string();
        set_busy(&button, true);
        super::run_in_background(
            move || {
                let listing = ask(&remote, Some(&password));
                (remote, listing)
            },
            move |(remote, listing)| {
                set_busy(&button, false);
                answer(&button, &toast, remote, listing, true);
            },
        );
    });
    entry.grab_focus();
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::short_path;

    #[test]
    fn short_path_keeps_last_two_folders() {
        assert_eq!(
            short_path("/home/user/projects/app/ashyterm"),
            "…/app/ashyterm"
        );
        assert_eq!(short_path("/home/user/a/b/"), "/home/user/a/b/");
        assert_eq!(short_path("/home/user"), "/home/user");
        assert_eq!(short_path("/tmp/a"), "/tmp/a");
        assert_eq!(short_path(""), "");
    }
}
