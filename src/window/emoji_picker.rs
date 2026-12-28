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

/// How long the pointer rests on the button before the picker opens, or stays
/// away from both before it closes.
const HOVER: std::time::Duration = std::time::Duration::from_millis(250);

/// A popover for one emoji: `on_pick` gets it, and it closes.
pub fn build(on_pick: impl Fn(&str) + 'static) -> gtk4::Popover {
    let popover = gtk4::Popover::new();
    fill_on_show(&popover, false, on_pick);
    popover
}

/// Open the picker over `button` while the pointer is on either of them, for any
/// number of emoji, the focus staying in `view`. Returns what opens it from the
/// keyboard: ready to search, closing once one is chosen.
pub fn attach(button: &gtk4::Button, view: &gtk4::TextView, on_pick: impl Fn(&str) + 'static) -> impl Fn() + 'static {
    let popover = gtk4::Popover::new();
    popover.set_position(gtk4::PositionType::Top);
    fill_on_show(&popover, true, on_pick);
    popover.set_parent(button);
    button.set_focus_on_click(false);
    button.update_property(&[gtk4::accessible::Property::HasPopup(true)]);

    for (signal, open) in [("show", true), ("closed", false)] {
        let button = button.downgrade();
        popover.connect_local(signal, false, move |_| {
            if let Some(button) = button.upgrade() {
                button.update_state(&[gtk4::accessible::State::Expanded(Some(open))]);
            }
            None
        });
    }
    button.update_state(&[gtk4::accessible::State::Expanded(Some(false))]);

    let over_button = gtk4::EventControllerMotion::new();
    let over_popover = gtk4::EventControllerMotion::new();
    // Over the button and over the popover, which counts as inside the button and
    // goes on having the pointer after closing under it, until it moves.
    let pointer: Rc<dyn Fn() -> (bool, bool)> = {
        let over = |motion: &gtk4::EventControllerMotion| {
            let motion = motion.downgrade();
            move || motion.upgrade().is_some_and(|m| m.contains_pointer())
        };
        let (button, popover) = (over(&over_button), over(&over_popover));
        Rc::new(move || (button() && !popover(), popover()))
    };
    let open = {
        let (popover, pointer) = (popover.downgrade(), pointer.clone());
        move || {
            if let Some(popover) = popover.upgrade().filter(|p| !p.is_visible()) {
                // Away from the pointer it takes the focus, and a click elsewhere closes it.
                popover.set_autohide(!pointer().0);
                popover.popup();
            }
        }
    };
    let settle = {
        let (button, popover, open) = (button.downgrade(), popover.downgrade(), open.clone());
        let timer = big_gtk_kit::timer::OnceTimer::new();
        move || {
            let (button, popover, open, pointer) = (button.clone(), popover.clone(), open.clone(), pointer.clone());
            timer.arm(HOVER, move || {
                let (Some(button), Some(popover)) = (button.upgrade(), popover.upgrade()) else { return };
                let (over_button, over_popover) = pointer();
                if popover.is_visible() {
                    if !over_button && !over_popover && !popover.is_autohide() {
                        popover.popdown();
                    }
                } else if over_button && button.is_mapped() && button.root().and_downcast::<gtk4::Window>().is_some_and(|w| w.is_active()) {
                    open();
                }
            });
        }
    };
    for motion in [&over_button, &over_popover] {
        let s = settle.clone();
        motion.connect_enter(move |_, _, _| s());
        let s = settle.clone();
        motion.connect_leave(move |_| s());
    }
    button.add_controller(over_button);
    popover.add_controller(over_popover);

    // The first click on a picker the pointer opened keeps it open.
    let clicked = Rc::new(std::cell::Cell::new(false));
    {
        let (popover, clicked, open) = (popover.downgrade(), clicked.clone(), open.clone());
        button.connect_clicked(move |_| {
            let Some(popover) = popover.upgrade() else { return };
            if popover.is_visible() && clicked.get() {
                popover.popdown();
            } else {
                open();
                clicked.set(true);
            }
        });
    }
    {
        let (button, view) = (button.downgrade(), view.downgrade());
        popover.connect_closed(move |_| {
            clicked.set(false);
            // Once GTK has moved the focus that was in the picker.
            let (button, view) = (button.clone(), view.clone());
            glib::idle_add_local_once(move || {
                let (Some(button), Some(view)) = (button.upgrade(), view.upgrade()) else { return };
                let focus = button.root().and_then(|root| root.focus());
                if focus.is_none_or(|f| f == button || f.is_ancestor(&button)) {
                    view.grab_focus();
                }
            });
        });
    }
    {
        let popover = popover.downgrade();
        let keys = gtk4::EventControllerKey::new();
        keys.set_propagation_phase(gtk4::PropagationPhase::Capture);
        keys.connect_key_pressed(move |_, key, _, _| match popover.upgrade() {
            Some(popover) if key == gtk4::gdk::Key::Escape && popover.is_visible() => {
                popover.popdown();
                glib::Propagation::Stop
            }
            _ => glib::Propagation::Proceed,
        });
        view.add_controller(keys);
    }
    {
        let popover = popover.downgrade();
        button.connect_unmap(move |_| {
            if let Some(popover) = popover.upgrade() {
                popover.popdown();
            }
        });
    }
    button.connect_destroy(move |_| popover.unparent());
    open
}

/// Built on first open: ~2000 emoji don't slow the app's start.
fn fill_on_show(popover: &gtk4::Popover, several: bool, on_pick: impl Fn(&str) + 'static) {
    popover.add_css_class("emoji-picker");
    popover.set_has_arrow(false);
    let built = std::cell::Cell::new(false);
    let on_pick: Rc<dyn Fn(&str)> = Rc::new(on_pick);
    popover.connect_show(move |p| {
        if built.replace(true) {
            return;
        }
        p.set_child(Some(&content(p, several, on_pick.clone())));
        if !p.is_autohide() {
            return;
        }
        // The search, ready to type in: only what was laid out takes the focus.
        let drawn = std::cell::Cell::new(false);
        p.add_tick_callback(move |p, _| {
            if !drawn.replace(true) {
                return glib::ControlFlow::Continue;
            }
            p.child_focus(gtk4::DirectionType::TabForward);
            glib::ControlFlow::Break
        });
    });
}

/// The emoji on screen are the only ones drawn: the whole list, laid out at
/// once, takes a second to open and is laid out again at each pick.
fn grid(model: &gtk4::StringList) -> gtk4::GridView {
    let factory = gtk4::SignalListItemFactory::new();
    factory.connect_setup(|_, item| {
        let Some(item) = item.downcast_ref::<gtk4::ListItem>() else { return };
        let cell = gtk4::Label::new(None);
        cell.add_css_class("emoji-cell");
        let cell = gtk4::Overlay::builder().child(&cell).build();
        // The one under the pointer moves, not a whole page of them.
        let pointer = gtk4::EventControllerMotion::new();
        pointer.connect_enter(|pointer, _, _| {
            let Some(cell) = pointer.widget().and_downcast::<gtk4::Overlay>() else { return };
            if let Some(emoji) = cell.child().and_downcast::<gtk4::Label>() {
                super::animated_emoji::play_over(&cell, &emoji.text(), 32);
            }
        });
        cell.add_controller(pointer);
        // GTK activates only the first of quick clicks on the same cell.
        let clicks = gtk4::GestureClick::new();
        let cell_item = item.downgrade();
        clicks.connect_released(move |clicks, n_press, _, _| {
            if let (Some(cell), Some(item)) = (clicks.widget().filter(|_| n_press > 1), cell_item.upgrade()) {
                let _ = cell.activate_action("list.activate-item", Some(&item.position().to_variant()));
            }
        });
        cell.add_controller(clicks);
        // Not before: until GTK has placed the cell's parent, holding it here frees it.
        cell.connect_map(|cell| {
            if let Some(parent) = cell.parent() {
                parent.set_focus_on_click(false);
            }
        });
        item.set_child(Some(&cell));
    });
    factory.connect_bind(|_, item| {
        let Some(item) = item.downcast_ref::<gtk4::ListItem>() else { return };
        let (Some(cell), Some(emoji)) = (item.child().and_downcast::<gtk4::Overlay>(), item.item().and_downcast::<gtk4::StringObject>()) else { return };
        let Some(text) = cell.child().and_downcast::<gtk4::Label>() else { return };
        let emoji = emoji.string();
        super::animated_emoji::stop_over(&cell);
        text.set_text(&emoji);
        // The empty cells that end a section's last line; they take the focus
        // so the arrow keys can cross them.
        item.set_activatable(!emoji.is_empty());
    });
    let grid = gtk4::GridView::builder()
        .model(&gtk4::NoSelection::new(Some(model.clone())))
        .factory(&factory)
        .min_columns(PER_LINE)
        .max_columns(PER_LINE)
        .single_click_activate(true)
        .focus_on_click(false)
        .build();
    grid.add_css_class("emoji-grid");
    grid
}

/// What the grid shows: each section's title and its first position.
type Starts = Vec<(String, u32)>;

/// Fill `model` with the recent emoji and every section, each starting on a line of its own.
fn show_sections(model: &gtk4::StringList, recent: &[String]) -> Starts {
    let mut groups: Vec<(String, Vec<&str>)> = vec![
        (tr!("Recently used"), recent.iter().map(String::as_str).collect()),
        (tr!("Animated emoji"), super::animated_emoji::all().collect()),
    ];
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

/// The emoji whose names have every word of `query`.
fn matching(query: &str) -> Vec<&'static str> {
    let query = fold(query);
    let words: Vec<&str> = query.split_whitespace().collect();
    all().iter().filter(|e| words.iter().all(|w| e.search.contains(w))).map(|e| e.text.as_str()).collect()
}

/// The last section starting at or before the first line on screen.
fn title_at(starts: &Starts, adj: &gtk4::Adjustment, cells: u32) -> Option<String> {
    let lines = f64::from(cells.div_ceil(PER_LINE));
    let line = if adj.upper() > 0.0 { (adj.value() / adj.upper() * lines + 0.1) as u32 } else { 0 };
    starts.iter().rev().find(|(_, start)| start / PER_LINE <= line).map(|(title, _)| title.clone())
}

/// `several`: a click on an emoji leaves the picker open for more.
fn content(popover: &gtk4::Popover, several: bool, on_pick: Rc<dyn Fn(&str)>) -> gtk4::Box {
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

    // What was picked leads the next time the sections are shown: moving it
    // under the pointer while picking would be a surprise.
    let picked = Rc::new(std::cell::Cell::new(false));
    let restore = {
        let (model, starts, recent, picked) = (model.clone(), starts.clone(), recent.clone(), picked.clone());
        move || {
            if picked.take() || starts.borrow().is_empty() {
                let sections = show_sections(&model, &recent.borrow());
                *starts.borrow_mut() = sections;
            }
        }
    };

    let pick = {
        let popover = popover.downgrade();
        Rc::new(move |emoji: &str, by_key: bool| {
            // Closed first, so the focus can go where the emoji went.
            if let Some(popover) = popover.upgrade().filter(|_| by_key || !several) {
                popover.popdown();
            }
            on_pick(emoji);
            let mut recent = recent.borrow_mut();
            recent.retain(|x| x != emoji);
            recent.insert(0, emoji.to_string());
            recent.truncate(RECENT_MAX);
            save_recent(&recent);
            picked.set(true);
        })
    };
    {
        let pick = pick.clone();
        grid.connect_activate(move |grid, position| {
            let emoji = grid.model().and_then(|m| m.item(position)).and_downcast::<gtk4::StringObject>();
            if let Some(emoji) = emoji.filter(|e| !e.string().is_empty()) {
                // A click leaves the focus where it was.
                pick(&emoji.string(), grid.state_flags().contains(gtk4::StateFlags::FOCUS_WITHIN));
            }
        });
    }

    // Search: the results instead of the sections.
    {
        let (model, starts, restore, grid) = (model.clone(), starts.clone(), restore.clone(), grid.downgrade());
        search.connect_search_changed(move |s| {
            let query = s.text();
            if query.trim().is_empty() {
                restore();
                return;
            }
            starts.borrow_mut().clear();
            model.splice(0, model.n_items(), &matching(&query));
            if let Some(grid) = grid.upgrade().filter(|_| model.n_items() > 0) {
                grid.scroll_to(0, gtk4::ListScrollFlags::NONE, None);
            }
            title.set_text(&tr!("Search results"));
        });
    }
    // Enter takes the first result of what is typed, listed already or not.
    search.connect_activate(move |s| {
        let query = s.text();
        if query.trim().is_empty() {
            return;
        }
        if let Some(first) = matching(&query).first() {
            pick(first, true);
        }
    });

    // Category tabs.
    let tabs = gtk4::Box::new(gtk4::Orientation::Horizontal, 0);
    tabs.add_css_class("emoji-tabs");
    tabs.set_homogeneous(true);
    let recent_tab = ("emoji-recent-symbolic", tr!("Recently used"));
    let section_tabs = sections().into_iter().map(|(_, icon, title)| (icon, title));
    let animated_tab = ("media-playback-start-symbolic", tr!("Animated emoji"));
    for (i, (icon, name)) in [recent_tab, animated_tab].into_iter().chain(section_tabs).enumerate() {
        let tab = gtk4::Button::builder().icon_name(icon).focus_on_click(false).css_classes(["flat"]).tooltip_text(name.as_str()).build();
        let (scroll, search, model, starts, restore) =
            (scroll.downgrade(), search.downgrade(), model.clone(), starts.clone(), restore.clone());
        tab.connect_clicked(move |_| {
            let (Some(scroll), Some(search)) = (scroll.upgrade(), search.upgrade()) else { return };
            let searching = starts.borrow().is_empty();
            search.set_text("");
            // The first tab is where what was just picked goes.
            if searching || i == 0 {
                restore();
            }
            let Some(start) = starts.borrow().get(i).map(|(_, start)| *start) else { return };
            let lines = model.n_items().div_ceil(PER_LINE).max(1);
            // Every line is as tall as the others.
            let jump = move |adj: &gtk4::Adjustment| adj.set_value(adj.upper() * f64::from(start / PER_LINE) / f64::from(lines));
            if searching {
                // Still as tall as the results were.
                super::chat::once_changed(&scroll, jump);
            } else {
                jump(&scroll.vadjustment());
            }
        });
        tabs.append(&tab);
    }
    outer.append(&tabs);
    {
        let (search, scroll) = (search.downgrade(), scroll.downgrade());
        popover.connect_show(move |popover| {
            let (Some(search), Some(scroll)) = (search.upgrade(), scroll.upgrade()) else { return };
            search.set_text("");
            restore();
            scroll.vadjustment().set_value(0.0);
            if popover.is_autohide() {
                search.grab_focus();
            }
        });
    }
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
