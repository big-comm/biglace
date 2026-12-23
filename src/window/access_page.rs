//! Preferences → "This computer": who may use it remotely (ask / always /
//! never, per person), the keys that open its terminal without a password,
//! and the history of accesses.

use gtk4::{glib, prelude::*};
use libadwaita::prelude::*;

use crate::access::{self, Rule};
#[cfg(unix)]
use crate::authorized_keys::{self, AuthorizedKey};
use crate::tr;
use crate::trf;

pub struct AccessPage {
    pub page: libadwaita::PreferencesPage,
    people: libadwaita::PreferencesGroup,
    #[cfg(unix)]
    keys: libadwaita::PreferencesGroup,
    history: libadwaita::PreferencesGroup,
    /// Rows added by the last refresh (removed by the next).
    rows: std::cell::RefCell<Vec<(libadwaita::PreferencesGroup, gtk4::Widget)>>,
}

impl AccessPage {
    pub fn build() -> std::rc::Rc<Self> {
        let page = libadwaita::PreferencesPage::builder()
            .title(tr!("This computer"))
            .icon_name("preferences-desktop-remote-desktop-symbolic")
            .build();
        let people = libadwaita::PreferencesGroup::builder()
            .title(tr!("Who may use this computer remotely"))
            .description(tr!(
                "Anyone you're connected to can ask to see and control this screen. Choose who is let in without asking, and who is never let in."
            ))
            .build();
        #[cfg(unix)]
        let keys = libadwaita::PreferencesGroup::builder()
            .title(tr!("Terminal without a password"))
            .description(tr!(
                "These keys open the terminal and the files of this account from another computer without asking for its password. Revoking one asks for the password again. Never allow above also ends, while BigLace runs, what that person opens with the password."
            ))
            .build();
        let history = libadwaita::PreferencesGroup::builder()
            .title(tr!("History of accesses"))
            .description(tr!("Kept on this computer only."))
            .build();
        let clear = gtk4::Button::builder()
            .label(tr!("Clear"))
            .css_classes(["flat"])
            .valign(gtk4::Align::Center)
            .build();
        history.set_header_suffix(Some(&clear));
        people.set_visible(crate::remote::SHARES_COMPUTER);
        history.set_visible(crate::remote::SHARES_COMPUTER);
        page.add(&people);
        #[cfg(unix)]
        page.add(&keys);
        page.add(&history);
        let this = std::rc::Rc::new(Self {
            page,
            people,
            #[cfg(unix)]
            keys,
            history,
            rows: Default::default(),
        });
        {
            let weak = std::rc::Rc::downgrade(&this);
            clear.connect_clicked(move |_| {
                access::clear_history();
                if let Some(p) = weak.upgrade() {
                    p.refresh();
                }
            });
        }
        this.refresh();
        this
    }

    fn add(&self, group: &libadwaita::PreferencesGroup, row: &impl IsA<gtk4::Widget>) {
        group.add(row);
        self.rows.borrow_mut().push((group.clone(), row.clone().upcast()));
    }

    /// Read the rules, the keys and the history again.
    pub fn refresh(self: &std::rc::Rc<Self>) {
        for (g, w) in self.rows.borrow_mut().drain(..) {
            g.remove(&w);
        }
        let history = access::history();
        // Everyone with a rule, and everyone who ever asked.
        let mut people: Vec<String> = access::rules().into_keys().collect();
        for e in &history {
            if !people.contains(&e.who) {
                people.push(e.who.clone());
            }
        }
        people.sort();
        if people.is_empty() {
            let row = libadwaita::ActionRow::builder()
                .title(tr!("Nobody has asked yet."))
                .subtitle(tr!("When someone asks, you can choose to always let them in."))
                .build();
            self.add(&self.people, &row);
        }
        let choices = gtk4::StringList::new(&[&tr!("Ask every time"), &tr!("Always allow"), &tr!("Never allow")]);
        for who in people {
            let row = big_gtk_kit::dropdown::build(libadwaita::ComboRow::builder().title(glib::markup_escape_text(&who).as_str()).model(&choices));
            let avatar = libadwaita::Avatar::new(32, Some(&who), true);
            crate::avatars::bind(&avatar, &who);
            row.add_prefix(&avatar);
            row.set_selected(match access::rule(&who) {
                Rule::Ask => 0,
                Rule::Always => 1,
                Rule::Never => 2,
            });
            #[cfg(unix)]
            let weak = std::rc::Rc::downgrade(self);
            row.connect_selected_notify(move |r| {
                let rule = match r.selected() {
                    1 => Rule::Always,
                    2 => Rule::Never,
                    _ => Rule::Ask,
                };
                access::set_rule(&who, rule);
                #[cfg(unix)]
                if rule == Rule::Never {
                    if let Some(page) = weak.upgrade() {
                        page.shut_out(r, &who);
                    }
                }
            });
            self.add(&self.people, &row);
        }
        #[cfg(unix)]
        self.refresh_keys();

        if history.is_empty() {
            let row = libadwaita::ActionRow::builder().title(tr!("No accesses yet.")).build();
            self.add(&self.history, &row);
        }
        for e in history.iter().take(100) {
            let what = match e.what.as_str() {
                "screen" => tr!("Remote access"),
                "watch" => tr!("Watched the screen shared with the room"),
                "control" => tr!("Got control of the shared screen"),
                "terminal" => tr!("Opened a terminal"),
                "files" => tr!("Browsed the files"),
                "ssh" => tr!("Terminal or files"),
                "restart" => tr!("Restarted the computer"),
                "relogin" => tr!("Restarted the session"),
                "shutdown" => tr!("Shut down the computer"),
                other => other.to_string(),
            };
            let (outcome, icon, class) = match e.outcome.as_str() {
                "allowed" => (tr!("allowed"), "emblem-ok-symbolic", "success"),
                "remembered" => (tr!("allowed (always)"), "emblem-ok-symbolic", "success"),
                "returning" => (tr!("came back after a restart"), "view-refresh-symbolic", "accent"),
                "denied" => (tr!("denied"), "action-unavailable-symbolic", "warning"),
                "blocked" => (tr!("blocked (never allowed)"), "action-unavailable-symbolic", "error"),
                "ended" => (tr!("ended"), "media-playback-stop-symbolic", "dim-label"),
                other => (other.to_string(), "dialog-information-symbolic", "dim-label"),
            };
            let when = glib::DateTime::from_unix_local(e.at as i64)
                .ok()
                .and_then(|d| d.format("%d/%m/%Y %H:%M").ok())
                .map(|s| s.to_string())
                .unwrap_or_default();
            let who = if e.device.is_empty() || e.device == e.who {
                e.who.clone()
            } else {
                trf!("{user} ({device})", "user" => e.who, "device" => e.device)
            };
            let row = libadwaita::ActionRow::builder()
                .title(glib::markup_escape_text(&format!("{who} · {what}")).as_str())
                .subtitle(glib::markup_escape_text(&format!("{when} · {outcome}")).as_str())
                .build();
            let img = gtk4::Image::from_icon_name(icon);
            img.add_css_class(class);
            row.add_prefix(&img);
            self.add(&self.history, &row);
        }
    }

    /// `who` was just set to never: what they have open ends, and their keys
    /// may go too.
    #[cfg(unix)]
    fn shut_out(self: &std::rc::Rc<Self>, row: &libadwaita::ComboRow, who: &str) {
        #[cfg(target_os = "linux")]
        if let Some(app) = gtk4::gio::Application::default().and_downcast::<gtk4::Application>() {
            super::visits_ui::end_from(&app, who);
        }
        let keys = match authorized_keys::list() {
            Ok(keys) => keys,
            Err(e) => {
                self.toast(&trf!("Couldn't read the keys: {error}", "error" => e));
                return;
            }
        };
        let theirs: Vec<AuthorizedKey> = keys
            .into_iter()
            .filter(|key| key.owner.as_ref().is_some_and(|owner| owner.who == who))
            .collect();
        if theirs.is_empty() {
            return;
        }
        use super::alert_face::{face, person, Tone};
        let alert = big_gtk_kit::alert::Alert::new(Some(row), None, None);
        face(
            alert.dialog(),
            &person(who, "dialog-password-symbolic", Tone::Danger),
            &trf!("Also revoke {user}'s key?", "user" => who),
            &tr!("While BigLace runs, it ends what they open. Their key still opens this account without the password, even with BigLace closed."),
        );
        alert.add_response("keep", &tr!("Keep the key"));
        alert.add_response("revoke", &tr!("Revoke"));
        alert.set_response_appearance("revoke", libadwaita::ResponseAppearance::Destructive);
        alert.set_close_response("keep");
        let weak = std::rc::Rc::downgrade(self);
        alert.connect_response(None, move |_, response| {
            if response != "revoke" {
                return;
            }
            if let Some(page) = weak.upgrade() {
                page.revoke(theirs.clone());
            }
        });
        alert.present();
    }

    #[cfg(unix)]
    fn refresh_keys(self: &std::rc::Rc<Self>) {
        let keys = match authorized_keys::list() {
            Ok(keys) => keys,
            Err(e) => {
                let row = libadwaita::ActionRow::builder().use_markup(false).build();
                row.set_title(&tr!("Couldn't read the keys"));
                row.set_subtitle(&e.to_string());
                self.add(&self.keys, &row);
                return;
            }
        };
        if keys.is_empty() {
            let row = libadwaita::ActionRow::builder()
                .title(tr!("No key opens this account without a password."))
                .build();
            self.add(&self.keys, &row);
        }
        for key in keys {
            // The fingerprint on a line of its own, never split by a hyphen
            // Pango would add: it is read character by character.
            let fingerprint = format!(
                "\n<span insert_hyphens=\"false\">{}</span>",
                glib::markup_escape_text(&key.fingerprint)
            );
            let row = libadwaita::ActionRow::new();
            match &key.owner {
                Some(owner) => {
                    row.set_title(&glib::markup_escape_text(&key_owner_name(owner)));
                    let added = trf!("Added by BigLace · {details}", "details" => key.kind);
                    row.set_subtitle(&format!("{}{fingerprint}", glib::markup_escape_text(&added)));
                    if owner.who.is_empty() {
                        row.add_prefix(&icon_avatar("computer-symbolic"));
                    } else {
                        let avatar = libadwaita::Avatar::new(32, Some(&owner.who), true);
                        crate::avatars::bind(&avatar, &owner.who);
                        row.add_prefix(&avatar);
                    }
                }
                None => {
                    let title = if key.comment.is_empty() { tr!("Key without a name") } else { key.comment.clone() };
                    row.set_title(&glib::markup_escape_text(&title));
                    row.set_subtitle(&format!("{}{fingerprint}", glib::markup_escape_text(&key.kind)));
                    row.add_prefix(&icon_avatar("dialog-password-symbolic"));
                }
            }
            let revoke = gtk4::Button::builder().label(tr!("Revoke")).valign(gtk4::Align::Center).build();
            let weak = std::rc::Rc::downgrade(self);
            revoke.connect_clicked(move |button| {
                if let Some(page) = weak.upgrade() {
                    page.confirm_revoke(button, key.clone());
                }
            });
            row.add_suffix(&revoke);
            self.add(&self.keys, &row);
        }
    }

    #[cfg(unix)]
    fn confirm_revoke(self: &std::rc::Rc<Self>, button: &gtk4::Button, key: AuthorizedKey) {
        let body = match &key.owner {
            Some(owner) if !owner.who.is_empty() => glib::markup_escape_text(&trf!(
                "{user} will need this account's password to open the terminal or the files of this computer again. What they have open now ends.",
                "user" => key_owner_name(owner)
            ))
            .to_string(),
            Some(_) => glib::markup_escape_text(&tr!(
                "That computer will need this account's password to open the terminal or the files of this computer again."
            ))
            .to_string(),
            None => {
                // A fingerprint is read character by character: no hyphen Pango would add.
                const NAME: &str = "\u{E000}";
                let name = if key.comment.is_empty() { &key.fingerprint } else { &key.comment };
                let text = trf!(
                    "Whoever holds “{name}” will need this account's password to log in over SSH again. If the key is yours, from another computer or a service, you lose that access too.",
                    "name" => NAME
                );
                glib::markup_escape_text(&text).replace(
                    NAME,
                    &format!("<span insert_hyphens=\"false\">{}</span>", glib::markup_escape_text(name)),
                )
            }
        };
        use super::alert_face::{face_markup, person, symbol, Tone};
        let hero = match key.owner.as_ref().filter(|owner| !owner.who.is_empty()) {
            Some(owner) => person(&owner.who, "dialog-password-symbolic", Tone::Danger),
            None => symbol("dialog-password-symbolic", Tone::Danger),
        };
        let alert = big_gtk_kit::alert::Alert::new(Some(button), None, None);
        face_markup(alert.dialog(), &hero, &tr!("Revoke this key?"), &body);
        alert.add_response("cancel", &tr!("Cancel"));
        alert.add_response("revoke", &tr!("Revoke"));
        alert.set_response_appearance("revoke", libadwaita::ResponseAppearance::Destructive);
        alert.set_close_response("cancel");
        let weak = std::rc::Rc::downgrade(self);
        alert.connect_response(None, move |_, response| {
            if response != "revoke" {
                return;
            }
            if let Some(page) = weak.upgrade() {
                page.revoke(vec![key.clone()]);
            }
        });
        alert.present();
    }

    /// Take `keys` out of the file, end what their people have open, and show the list again.
    #[cfg(unix)]
    fn revoke(self: &std::rc::Rc<Self>, keys: Vec<AuthorizedKey>) {
        #[cfg(target_os = "linux")]
        if let Some(app) = gtk4::gio::Application::default().and_downcast::<gtk4::Application>() {
            for owner in keys.iter().filter_map(|key| key.owner.as_ref()).filter(|owner| !owner.who.is_empty()) {
                super::visits_ui::end_from(&app, &owner.who);
            }
        }
        let weak = std::rc::Rc::downgrade(self);
        super::run_in_background(
            move || authorized_keys::revoke(&keys),
            move |result| {
                let Some(page) = weak.upgrade() else { return };
                if let Err(e) = result {
                    page.toast(&trf!("Couldn't revoke the key: {error}", "error" => e));
                }
                page.refresh();
            },
        );
    }

    /// `text` at the foot of the preferences, as plain text.
    #[cfg(unix)]
    fn toast(&self, text: &str) {
        let dialog = self
            .page
            .ancestor(libadwaita::PreferencesDialog::static_type())
            .and_downcast::<libadwaita::PreferencesDialog>();
        if let Some(dialog) = dialog {
            dialog.add_toast(libadwaita::Toast::new(&glib::markup_escape_text(text)));
        }
    }
}

/// An icon in the avatars' circle, so every key's name starts at one column;
/// its color comes from the icon's name, the same at every refresh.
#[cfg(unix)]
fn icon_avatar(icon: &str) -> libadwaita::Avatar {
    let avatar = libadwaita::Avatar::new(32, Some(icon), false);
    avatar.set_icon_name(Some(icon));
    avatar
}

/// "tales (bigrato)", or what is known of it.
#[cfg(unix)]
fn key_owner_name(owner: &authorized_keys::Owner) -> String {
    match (owner.who.is_empty(), owner.device.is_empty()) {
        (true, _) => tr!("A computer with BigLace"),
        (false, true) => owner.who.clone(),
        (false, false) => trf!("{user} ({device})", "user" => owner.who, "device" => owner.device),
    }
}
