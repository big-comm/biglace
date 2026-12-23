//! "Stream on YouTube": the picture's size and frames per second, and the
//! stream key, asked before each stream, and the person's videos on it.

use std::rc::Rc;

use gtk4::prelude::*;
use libadwaita::prelude::*;

use super::alert_face::{self, Tone};
use super::live_videos;
use crate::room::broadcast::{Quality, Size};
use crate::room::live_clip::Videos;
use crate::{tr, trf};

const SIZES: [Size; 3] = [Size::Full, Size::Quad, Size::Ultra];

fn size_name(size: Size) -> String {
    match size {
        Size::Full => tr!("Full HD (1080p)"),
        Size::Quad => tr!("2K (1440p)"),
        Size::Ultra => tr!("4K (2160p)"),
    }
}

/// `quality` in the stream's title for people: "4K (2160p), 60 fps".
pub fn quality_name(quality: Quality) -> String {
    trf!("{size}, {rate} fps", "size" => size_name(quality.size), "rate" => quality.fps())
}

/// What the stream starts with.
pub struct Start {
    pub key: String,
    /// The key was typed here, not taken from the keyring.
    pub new_key: bool,
    pub quality: Quality,
    pub videos: Videos,
}

/// Ask over `parent`'s window. `saved` is the key in the keyring; `offers_more`
/// says whether this computer streams at anything but the default quality.
pub fn ask(
    parent: &impl IsA<gtk4::Widget>,
    saved: Option<String>,
    quality: Quality,
    videos: Videos,
    offers_more: bool,
    start: impl Fn(Start) + 'static,
) {
    let alert = big_gtk_kit::alert::Alert::new(Some(parent), None, None);
    let how = if saved.is_none() {
        tr!("Paste the stream key from YouTube Studio (Create, Go live, Stream). It stays in your keyring for the next time.")
    } else {
        String::new()
    };
    let hero = alert_face::symbol("media-record-symbolic", Tone::Plain);
    let face = alert_face::face(alert.dialog(), &hero, &tr!("Stream on YouTube"), &how);
    let list = alert_face::rows();
    // The key is long; the dialog grows with it, and the hint reads on fewer lines.
    list.set_width_request(460);

    let note = gtk4::Label::builder().wrap(true).xalign(0.0).margin_start(12).margin_end(12).css_classes(["caption", "dimmed"]).build();
    let picked: Rc<dyn Fn() -> Quality> = if offers_more {
        let names = SIZES.map(size_name);
        let size = big_gtk_kit::dropdown::build(
            libadwaita::ComboRow::builder()
                .title(tr!("Picture"))
                .model(&gtk4::StringList::new(&names.each_ref().map(String::as_str)))
                .selected(SIZES.iter().position(|s| *s == quality.size).map_or(0, |i| i as u32)),
        );
        let rate = big_gtk_kit::dropdown::build(
            libadwaita::ComboRow::builder()
                .title(tr!("Frames per second"))
                .model(&gtk4::StringList::new(&["30", "60"]))
                .selected(u32::from(quality.smooth)),
        );
        list.append(&size);
        list.append(&rate);
        let picked: Rc<dyn Fn() -> Quality> = {
            let (size, rate) = (size.downgrade(), rate.downgrade());
            Rc::new(move || Quality {
                size: size.upgrade().and_then(|row| SIZES.get(row.selected() as usize).copied()).unwrap_or_default(),
                smooth: rate.upgrade().is_some_and(|row| row.selected() == 1),
            })
        };
        let tell = {
            let (note, picked) = (note.downgrade(), picked.clone());
            Rc::new(move || {
                if let Some(note) = note.upgrade() {
                    note.set_label(&trf!(
                        "Your connection has to upload up to {rate} Mbit/s.",
                        "rate" => picked().video_kbps() / 1000
                    ));
                }
            })
        };
        tell();
        for row in [&size, &rate] {
            let tell = tell.clone();
            row.connect_selected_notify(move |_| tell());
        }
        picked
    } else {
        note.set_label(&tr!("This computer streams in Full HD at 30 frames per second. A sharper or smoother picture needs a graphics card BigLace can use for it."));
        Rc::new(Quality::default)
    };

    let entry = big_gtk_kit::password::password_row(
        libadwaita::PasswordEntryRow::builder().title(tr!("Stream key")).activates_default(true),
    );
    entry.set_visible(saved.is_none());
    if saved.is_some() {
        let kept = libadwaita::ActionRow::builder().title(tr!("Stream key")).subtitle(tr!("Kept in your keyring")).build();
        let change = gtk4::Button::builder().label(tr!("Change")).valign(gtk4::Align::Center).build();
        kept.add_suffix(&change);
        list.append(&kept);
        let (kept, entry, dialog) = (kept.downgrade(), entry.downgrade(), alert.dialog().downgrade());
        change.connect_clicked(move |_| {
            if let (Some(kept), Some(entry), Some(dialog)) = (kept.upgrade(), entry.upgrade(), dialog.upgrade()) {
                entry.set_visible(true);
                entry.grab_focus();
                kept.set_visible(false);
                dialog.set_response_enabled("go-live", false);
            }
        });
    }
    list.append(&entry);
    let (fold, videos) = live_videos::rows(parent.root().and_downcast(), videos);
    list.append(&fold);
    face.append(&list);
    face.append(&note);

    alert.add_responses(&[("cancel", &tr!("Cancel")), ("go-live", &tr!("Go live"))]);
    let dialog = alert.dialog();
    dialog.set_response_appearance("go-live", libadwaita::ResponseAppearance::Suggested);
    dialog.set_response_enabled("go-live", saved.is_some());
    alert.set_default_response(Some("go-live"));
    dialog.set_close_response("cancel");
    {
        let dialog = dialog.downgrade();
        entry.connect_changed(move |entry| {
            if let Some(dialog) = dialog.upgrade() {
                dialog.set_response_enabled("go-live", !entry.text().trim().is_empty());
            }
        });
    }
    alert.choose(move |response| {
        if response != "go-live" {
            return;
        }
        let typed = Some(entry.text().trim().to_string()).filter(|key| !key.is_empty());
        let new_key = typed.is_some();
        if let Some(key) = typed.or_else(|| saved.clone()) {
            start(Start { key, new_key, quality: picked(), videos: videos.borrow().clone() });
        }
    });
}

/// Ask over `parent`'s window for the video of an intermission that has none
/// yet, to start it at once.
pub fn ask_intermission(parent: &impl IsA<gtk4::Widget>, start: impl Fn(String) + 'static) {
    let alert = big_gtk_kit::alert::Alert::new(Some(parent), None, None);
    let hero = alert_face::symbol("media-playback-pause-symbolic", Tone::Plain);
    let how = tr!("People watching see this video, and don't see or hear the room, until you show it again.");
    let face = alert_face::face(alert.dialog(), &hero, &tr!("Intermission"), &how);
    let list = alert_face::rows();
    alert.add_responses(&[("cancel", &tr!("Cancel")), ("start", &tr!("Start the intermission"))]);
    let dialog = alert.dialog();
    dialog.set_response_appearance("start", libadwaita::ResponseAppearance::Suggested);
    alert.set_default_response(Some("start"));
    dialog.set_close_response("cancel");
    let asking = dialog.downgrade();
    let (row, videos) = live_videos::intermission_row(parent.root().and_downcast(), move |set| {
        if let Some(dialog) = asking.upgrade() {
            dialog.set_response_enabled("start", set);
        }
    });
    {
        // The row takes no input while the person's own video is checked, and
        // still holds the one before.
        let (asking, videos) = (dialog.downgrade(), videos.clone());
        row.connect_sensitive_notify(move |row| {
            if let Some(dialog) = asking.upgrade() {
                dialog.set_response_enabled("start", row.get_sensitive() && videos.borrow().intermission.is_some());
            }
        });
    }
    list.append(&row);
    face.append(&list);
    alert.choose(move |response| {
        let video = videos.borrow().intermission.clone().filter(|_| response == "start");
        if let Some(video) = video {
            start(video);
        }
    });
}
