//! The videos on the stream, picked in the "Stream on YouTube" dialog: the
//! opening, the intermission and the ending, each one that comes with BigLace
//! or the person's own.

use std::cell::{Cell, RefCell};
use std::path::Path;
use std::rc::Rc;

use gtk4::prelude::*;
use libadwaita::prelude::*;

use crate::room::live_clip::{self, Videos};
use crate::{tr, trf};

/// Where the videos that come with BigLace are: `<style>-<part>.mp4`, and the
/// same name in `.jpg` for a small picture of each.
pub const READY: &str = "/usr/share/biglace/live";
const STYLES: [&str; 3] = ["network", "aurora", "landscape"];

fn style_name(style: &str) -> String {
    match style {
        "network" => tr!("Network"),
        "aurora" => tr!("Aurora"),
        _ => tr!("Landscape"),
    }
}

fn ready_video(style: &str, part: &str) -> String {
    format!("{READY}/{style}-{part}.mp4")
}

type Picked = Rc<RefCell<Videos>>;

/// The rows to pick them in, folded, and what they hold.
pub fn rows(parent: Option<gtk4::Window>, videos: Videos) -> (libadwaita::ExpanderRow, Picked) {
    let picked = Rc::new(RefCell::new(videos));
    let fold = libadwaita::ExpanderRow::builder()
        .title(tr!("Opening, intermission and ending"))
        .subtitle(tr!("Videos in place of the room"))
        .build();
    let repeat = libadwaita::SwitchRow::builder()
        .title(tr!("Repeat the opening"))
        .subtitle(tr!("Until you show the room. Otherwise it plays once, and the room follows."))
        .active(picked.borrow().repeat_opening)
        .visible(picked.borrow().opening.is_some())
        .build();
    {
        let picked = picked.clone();
        repeat.connect_active_notify(move |row| picked.borrow_mut().repeat_opening = row.is_active());
    }
    let shown = repeat.downgrade();
    fold.add_row(&row(&parent, &picked, "opening", &tr!("Opening"), &tr!("Before the room shows"), |v| &mut v.opening, move |set| {
        if let Some(repeat) = shown.upgrade() {
            repeat.set_visible(set);
        }
    }));
    fold.add_row(&repeat);
    fold.add_row(&row(&parent, &picked, "intermission", &tr!("Intermission"), &tr!("While you take a break"), |v| &mut v.intermission, |_| ()));
    fold.add_row(&row(&parent, &picked, "ending", &tr!("Ending"), &tr!("Before the stream stops"), |v| &mut v.ending, |_| ()));
    (fold, picked)
}

fn file_name(path: &str) -> String {
    gtk4::glib::filename_display_name(Path::new(path).file_name().unwrap_or(path.as_ref())).to_string()
}

/// The row to pick the intermission in, alone, from the first style on, and
/// what it holds.
pub fn intermission_row(parent: Option<gtk4::Window>, changed: impl Fn(bool) + 'static) -> (libadwaita::ComboRow, Picked) {
    let first = ready_video(STYLES[0], "intermission");
    let picked = Rc::new(RefCell::new(Videos { intermission: Some(first), ..Videos::default() }));
    let row = row(&parent, &picked, "intermission", &tr!("Video"), &tr!("It repeats"), |v| &mut v.intermission, changed);
    (row, picked)
}

/// One video, `part` of the stream, in the `slot` of `picked`; `changed` hears
/// whether there is one.
fn row(
    parent: &Option<gtk4::Window>,
    picked: &Picked,
    part: &'static str,
    title: &str,
    when: &str,
    slot: fn(&mut Videos) -> &mut Option<String>,
    changed: impl Fn(bool) + 'static,
) -> libadwaita::ComboRow {
    let names = gtk4::StringList::new(&[]);
    let row = big_gtk_kit::dropdown::build(libadwaita::ComboRow::builder().title(title).model(&names));
    let preview = gtk4::Picture::builder()
        .content_fit(gtk4::ContentFit::Cover)
        .width_request(64)
        .height_request(36)
        .overflow(gtk4::Overflow::Hidden)
        .css_classes(["live-video"])
        .accessible_role(gtk4::AccessibleRole::Presentation)
        .build();
    // A picture takes its file's size, past the one asked for.
    let clamp = libadwaita::Clamp::builder().maximum_size(64).tightening_threshold(64).valign(gtk4::Align::Center).child(&preview).build();
    row.add_prefix(&clamp);

    // The choices: no video, the styles, the person's own once there is one,
    // and picking another.
    let saved = slot(&mut picked.borrow_mut()).clone();
    let own = Rc::new(RefCell::new(saved.filter(|path| STYLES.iter().all(|style| ready_video(style, part) != *path))));
    let filling = Rc::new(Cell::new(false));
    let show = {
        let (row, preview, picked, own, filling, when) = (row.downgrade(), preview.downgrade(), picked.clone(), own.clone(), filling.clone(), when.to_owned());
        Rc::new(move || {
            let (Some(row), Some(preview)) = (row.upgrade(), preview.upgrade()) else { return };
            let video = slot(&mut picked.borrow_mut()).clone();
            let style = STYLES.iter().position(|style| video.as_ref() == Some(&ready_video(style, part)));
            let mut choices = vec![tr!("No video")];
            choices.extend(STYLES.map(style_name));
            choices.extend(own.borrow().as_deref().map(file_name));
            choices.push(tr!("Choose a video…"));
            filling.set(true);
            names.splice(0, names.n_items(), &choices.iter().map(String::as_str).collect::<Vec<_>>());
            row.set_selected(match (&video, style) {
                (None, _) => 0,
                (_, Some(style)) => style as u32 + 1,
                _ => STYLES.len() as u32 + 1,
            });
            filling.set(false);
            row.set_subtitle(&match &video {
                Some(path) if !Path::new(path).exists() => gtk4::glib::markup_escape_text(&trf!("{file} is not there anymore", "file" => file_name(path))).to_string(),
                _ => when.clone(),
            });
            preview.set_filename(style.and(video.as_ref()).map(|path| Path::new(path).with_extension("jpg")));
            changed(video.is_some());
        })
    };
    show();
    let (parent, picked) = (parent.as_ref().map(ObjectExt::downgrade), picked.clone());
    row.connect_selected_notify(move |row| {
        if filling.get() {
            return;
        }
        let choice = row.selected() as usize;
        let style = choice.checked_sub(1).and_then(|n| STYLES.get(n));
        let video = match style {
            Some(style) => Some(ready_video(style, part)),
            None if choice == 0 => None,
            None if choice == STYLES.len() + 1 && own.borrow().is_some() => own.borrow().clone(),
            None => {
                choose(parent.as_ref().and_then(gtk4::glib::WeakRef::upgrade).as_ref(), row, {
                    let (picked, own, show) = (picked.clone(), own.clone(), show.clone());
                    move |path| {
                        own.replace(Some(path.clone()));
                        *slot(&mut picked.borrow_mut()) = Some(path);
                        show();
                    }
                });
                // The one before stays until there is another.
                gtk4::glib::idle_add_local_once({
                    let show = show.clone();
                    move || show()
                });
                return;
            }
        };
        *slot(&mut picked.borrow_mut()) = video;
        gtk4::glib::idle_add_local_once({
            let show = show.clone();
            move || show()
        });
    });
    row
}

/// Asks for a video file; `chosen` gets its path if it plays, and `row` says
/// so if it does not.
fn choose(parent: Option<&gtk4::Window>, row: &libadwaita::ComboRow, chosen: impl FnOnce(String) + 'static) {
    let request = big_gtk_kit::file_dialog::FileRequest::open_file()
        .titled(tr!("Choose a video"))
        .offering_content(tr!("Videos"), &["video/*"]);
    let row = row.downgrade();
    big_gtk_kit::file_dialog::present(parent, request, move |answer| {
        let (Some(path), Some(asked)) = (big_gtk_kit::file_dialog::local_path(answer), row.upgrade()) else { return };
        asked.set_subtitle(&tr!("Checking…"));
        asked.set_sensitive(false);
        let tried = path.clone();
        super::run_in_background(
            move || live_clip::plays(&tried),
            move |plays| {
                let Some(row) = row.upgrade() else { return };
                row.set_sensitive(true);
                // The config keeps text.
                if let Some(path) = path.to_str().filter(|_| plays) {
                    chosen(path.to_owned());
                } else {
                    let file = file_name(&path.to_string_lossy());
                    row.set_subtitle(&gtk4::glib::markup_escape_text(&trf!("BigLace can't play {file}", "file" => file)));
                }
            },
        );
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every choice has its files where the package puts them.
    #[test]
    fn ready_videos_ship() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        for style in STYLES {
            for part in ["opening", "intermission", "ending"] {
                let video = root.join(ready_video(style, part).trim_start_matches('/'));
                assert!(video.is_file() && video.with_extension("jpg").is_file(), "{}", video.display());
            }
        }
    }
}
