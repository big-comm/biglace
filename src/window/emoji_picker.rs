//! Emoji picker, Telegram-style: big colour emoji in a grid, search in the
//! user's language, recently used first, category tabs at the bottom. The
//! emoji list and its translations are the ones GTK ships.

use gtk4::{gio, glib, prelude::*};
use std::cell::RefCell;
use std::rc::Rc;
use std::sync::OnceLock;

use crate::tr;

const RECENT_FILE: &str = "emoji-recent";
const RECENT_MAX: usize = 32;
const PER_LINE: u32 = 9;

#[derive(Debug, Clone)]
struct Emoji {
    text: String,
    /// English name, then the translated one and keywords (lowercase), for
    /// search.
    search: String,
    section: usize,
}

/// Sections in order: (first emoji's English name in GTK's list, icon, title).
fn sections() -> [(&'static str, &'static str, String); 8] {
    [
        ("grinning face", "emoji-people-symbolic", tr!("Smileys & people")),
        ("monkey face", "emoji-nature-symbolic", tr!("Animals & nature")),
        ("grapes", "emoji-food-symbolic", tr!("Food & drink")),
        ("globe showing Europe-Africa", "emoji-travel-symbolic", tr!("Travel & places")),
        ("jack-o-lantern", "emoji-activities-symbolic", tr!("Activities")),
        ("muted speaker", "emoji-objects-symbolic", tr!("Objects")),
        ("ATM sign", "emoji-symbols-symbolic", tr!("Symbols")),
        ("chequered flag", "emoji-flags-symbolic", tr!("Flags")),
    ]
}

type Raw = Vec<(Vec<u32>, String, String, Vec<String>)>;

fn parse(bytes: &glib::Bytes) -> Raw {
    let Some(ty) = glib::VariantTy::new("a(aussasu)").ok() else { return vec![] };
    let v = glib::Variant::from_bytes_with_type(bytes, ty);
    (0..v.n_children())
        .filter_map(|i| {
            let e = v.child_value(i);
            Some((
                e.child_value(0).get::<Vec<u32>>()?,
                e.child_value(1).get::<String>()?,
                e.child_value(2).get::<String>()?,
                e.child_value(3).get::<Vec<String>>()?,
            ))
        })
        .collect()
}

/// GTK's emoji list, with names and keywords in our language when GTK has
/// them.
fn all() -> &'static Vec<Emoji> {
    static ALL: OnceLock<Vec<Emoji>> = OnceLock::new();
    ALL.get_or_init(|| {
        let Ok(en) = gio::resources_lookup_data("/org/gtk/libgtk/emoji/en.data", gio::ResourceLookupFlags::NONE)
        else {
            return vec![];
        };
        let en = parse(&en);
        // Translations: /usr/share/gtk-4.0/emoji/<lang>.gresource.
        let lang: String = glib::language_names()
            .first()
            .map(|l| l.split(['_', '.', '@']).next().unwrap_or("").to_string())
            .unwrap_or_default();
        let mut local = std::collections::HashMap::<Vec<u32>, (String, Vec<String>)>::new();
        if !lang.is_empty() && lang != "en" && lang != "C" {
            for dir in glib::system_data_dirs() {
                let file = dir.join("gtk-4.0").join("emoji").join(format!("{lang}.gresource"));
                if let Ok(res) = gio::Resource::load(&file) {
                    if let Ok(b) = res.lookup_data(&format!("/org/gtk/libgtk/emoji/{lang}.data"), gio::ResourceLookupFlags::NONE) {
                        for (codes, _, name, keys) in parse(&b) {
                            local.insert(codes, (name, keys));
                        }
                        break;
                    }
                }
            }
        }
        let starts: Vec<&str> = sections().iter().map(|s| s.0).collect();
        let mut section = 0;
        en.into_iter()
            .filter_map(|(codes, name, _, keys)| {
                if let Some(i) = starts.iter().position(|s| *s == name) {
                    section = i;
                }
                // 0x1F3FB marks "has skin tones": show the base emoji.
                // (0 pads some entries.)
                let text: String = codes
                    .iter()
                    .filter(|c| **c != 0x1F3FB && **c != 0)
                    .filter_map(|c| char::from_u32(*c))
                    .collect();
                if text.is_empty() {
                    return None;
                }
                let mut search = format!("{name} {}", keys.join(" "));
                if let Some((lname, lkeys)) = local.get(&codes) {
                    search.push(' ');
                    search.push_str(lname);
                    search.push(' ');
                    search.push_str(&lkeys.join(" "));
                }
                Some(Emoji { text, search: fold(&search), section })
            })
            .collect()
    })
}

/// Lowercase without accents: "Coração" and "coracao" match.
pub(super) fn fold(s: &str) -> String {
    use unicode_normalization::UnicodeNormalization;
    s.nfd().filter(|c| !unicode_normalization::char::is_combining_mark(*c)).collect::<String>().to_lowercase()
}

fn load_recent() -> Vec<String> {
    std::fs::read_to_string(crate::config::private_file(RECENT_FILE))
        .map(|s| s.lines().filter(|l| !l.is_empty()).take(RECENT_MAX).map(str::to_string).collect())
        .unwrap_or_default()
}

fn save_recent(list: &[String]) {
    let _ = crate::config::write_private_file(RECENT_FILE, list.join("\n").as_bytes());
}

/// A popover to attach to a button; `on_pick` gets each chosen emoji.
pub fn build(on_pick: impl Fn(&str) + 'static) -> gtk4::Popover {
    let popover = gtk4::Popover::new();
    popover.add_css_class("emoji-picker");
    popover.set_has_arrow(false);
    let built = Rc::new(std::cell::Cell::new(false));
    let on_pick: Rc<dyn Fn(&str)> = Rc::new(on_pick);
    {
        let (built, on_pick) = (built, on_pick.clone());
        // Built on first open: ~2000 emoji don't slow the app's start.
        popover.connect_show(move |p| {
            if !built.replace(true) {
                p.set_child(Some(&content(p, on_pick.clone())));
            }
        });
    }
    popover
}

/// The emoji on screen are the only ones drawn: the whole list, laid out at
/// once, takes a second to open and is laid out again at each pick.
fn grid(model: &gtk4::StringList) -> gtk4::GridView {
    let factory = gtk4::SignalListItemFactory::new();
    factory.connect_setup(|_, item| {
        let Some(item) = item.downcast_ref::<gtk4::ListItem>() else { return };
        let cell = gtk4::Label::new(None);
        cell.add_css_class("emoji-cell");
        item.set_child(Some(&cell));
    });
    factory.connect_bind(|_, item| {
        let Some(item) = item.downcast_ref::<gtk4::ListItem>() else { return };
        let (Some(cell), Some(emoji)) = (item.child().and_downcast::<gtk4::Label>(), item.item().and_downcast::<gtk4::StringObject>()) else { return };
        let emoji = emoji.string();
        cell.set_text(&emoji);
        // The empty cells that end a section's last line.
        let filled = !emoji.is_empty();
        item.set_activatable(filled);
        item.set_focusable(filled);
    });
    let grid = gtk4::GridView::builder()
        .model(&gtk4::NoSelection::new(Some(model.clone())))
        .factory(&factory)
        .min_columns(PER_LINE)
        .max_columns(PER_LINE)
        .single_click_activate(true)
        .build();
    grid.add_css_class("emoji-grid");
    grid
}

/// What the grid shows: each section's title and its first position.
type Starts = Vec<(String, u32)>;

/// Fill `model` with the recent emoji and every section, each starting on a line of its own.
fn show_sections(model: &gtk4::StringList, recent: &[String]) -> Starts {
    let mut groups: Vec<(String, Vec<&str>)> = vec![(tr!("Recently used"), recent.iter().map(String::as_str).collect())];
    for (i, (_, _, title)) in sections().into_iter().enumerate() {
        groups.push((title, all().iter().filter(|e| e.section == i).map(|e| e.text.as_str()).collect()));
    }
    let mut cells: Vec<&str> = Vec::new();
    let mut starts = Starts::new();
    for (title, emoji) in groups {
        cells.resize(cells.len().next_multiple_of(PER_LINE as usize), "");
        starts.push((title, cells.len() as u32));
        cells.extend(emoji);
    }
    model.splice(0, model.n_items(), &cells);
    starts
}

/// The last section starting at or before the first line on screen.
fn title_at(starts: &Starts, adj: &gtk4::Adjustment, cells: u32) -> Option<String> {
    let lines = f64::from(cells.div_ceil(PER_LINE));
    let line = if adj.upper() > 0.0 { (adj.value() / adj.upper() * lines + 0.5) as u32 } else { 0 };
    starts.iter().rev().find(|(_, start)| start / PER_LINE <= line).map(|(title, _)| title.clone())
}

fn content(popover: &gtk4::Popover, on_pick: Rc<dyn Fn(&str)>) -> gtk4::Box {
    let outer = gtk4::Box::new(gtk4::Orientation::Vertical, 6);
    outer.set_size_request(380, 420);
    let search = super::search_entry(&tr!("Search emoji"));
    search.set_margin_start(8);
    search.set_margin_end(8);
    search.set_margin_top(8);
    outer.append(&search);
    let title = section_title("");
    outer.append(&title);

    let model = gtk4::StringList::new(&[]);
    let grid = grid(&model);
    let scroll = gtk4::ScrolledWindow::builder().hscrollbar_policy(gtk4::PolicyType::Never).vexpand(true).child(&grid).build();
    scroll.set_margin_start(6);
    scroll.set_margin_end(6);
    outer.append(&scroll);

    let recent = Rc::new(RefCell::new(load_recent()));
    // Empty while the search results are what's shown.
    let starts = Rc::new(RefCell::new(show_sections(&model, &recent.borrow())));

    let name_section = {
        let (title, starts, model) = (title.downgrade(), starts.clone(), model.clone());
        move |adj: &gtk4::Adjustment| {
            let Some(title) = title.upgrade() else { return };
            if let Some(text) = title_at(&starts.borrow(), adj, model.n_items()) {
                title.set_text(&text);
            }
        }
    };
    name_section(&scroll.vadjustment());
    scroll.vadjustment().connect_changed(name_section.clone());
    scroll.vadjustment().connect_value_changed(name_section);

    let pick = {
        let recent = recent.clone();
        Rc::new(move |emoji: &str| {
            on_pick(emoji);
            let mut recent = recent.borrow_mut();
            recent.retain(|x| x != emoji);
            recent.insert(0, emoji.to_string());
            recent.truncate(RECENT_MAX);
            save_recent(&recent);
        })
    };
    {
        let pick = pick.clone();
        grid.connect_activate(move |grid, position| {
            let emoji = grid.model().and_then(|m| m.item(position)).and_downcast::<gtk4::StringObject>();
            if let Some(emoji) = emoji.filter(|e| !e.string().is_empty()) {
                pick(&emoji.string());
            }
        });
    }

    // Search: the results instead of the sections.
    {
        let (model, starts, recent, title) = (model.clone(), starts.clone(), recent.clone(), title);
        search.connect_search_changed(move |s| {
            let q = fold(s.text().trim());
            if q.is_empty() {
                *starts.borrow_mut() = show_sections(&model, &recent.borrow());
                return;
            }
            starts.borrow_mut().clear();
            let words: Vec<&str> = q.split_whitespace().collect();
            let found: Vec<&str> =
                all().iter().filter(|e| words.iter().all(|w| e.search.contains(w))).map(|e| e.text.as_str()).collect();
            model.splice(0, model.n_items(), &found);
            title.set_text(&tr!("Search results"));
        });
    }
    {
        let model = model.clone();
        search.connect_activate(move |_| {
            if let Some(first) = model.string(0).filter(|e| !e.is_empty()) {
                pick(&first);
            }
        });
    }

    // Category tabs.
    let tabs = gtk4::Box::new(gtk4::Orientation::Horizontal, 0);
    tabs.add_css_class("emoji-tabs");
    tabs.set_homogeneous(true);
    let recent_tab = ("emoji-recent-symbolic", tr!("Recently used"));
    let section_tabs = sections().into_iter().map(|(_, icon, title)| (icon, title));
    for (i, (icon, name)) in std::iter::once(recent_tab).chain(section_tabs).enumerate() {
        let tab = gtk4::Button::builder().icon_name(icon).css_classes(["flat"]).tooltip_text(name.as_str()).build();
        let (scroll, search, model, starts, recent) =
            (scroll.downgrade(), search.downgrade(), model.clone(), starts.clone(), recent.clone());
        tab.connect_clicked(move |_| {
            let (Some(scroll), Some(search)) = (scroll.upgrade(), search.upgrade()) else { return };
            search.set_text("");
            if starts.borrow().is_empty() {
                *starts.borrow_mut() = show_sections(&model, &recent.borrow());
            }
            let Some(start) = starts.borrow().get(i).map(|(_, start)| *start) else { return };
            let adj = scroll.vadjustment();
            let lines = model.n_items().div_ceil(PER_LINE).max(1);
            // Every line is as tall as the others.
            adj.set_value(adj.upper() * f64::from(start / PER_LINE) / f64::from(lines));
        });
        tabs.append(&tab);
    }
    outer.append(&tabs);
    {
        let (search, scroll) = (search.downgrade(), scroll.downgrade());
        popover.connect_show(move |_| {
            let (Some(search), Some(scroll)) = (search.upgrade(), scroll.upgrade()) else { return };
            search.set_text("");
            // What was picked last time leads now: moving it under the pointer while picking would be a surprise.
            *starts.borrow_mut() = show_sections(&model, &recent.borrow());
            scroll.vadjustment().set_value(0.0);
            search.grab_focus();
        });
    }
    search.grab_focus();
    outer
}

fn section_title(text: &str) -> gtk4::Label {
    let l = gtk4::Label::new(Some(text));
    l.add_css_class("emoji-section");
    l.set_xalign(0.0);
    l.set_margin_top(8);
    l.set_margin_start(4);
    l
}
