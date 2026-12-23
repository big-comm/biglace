//! The face every alert dialog shares: a symbol or a person over the heading
//! and its body, and choices that answer the dialog by themselves.

use std::cell::Cell;
use std::rc::Rc;

use gtk4::prelude::*;
use libadwaita::prelude::*;

/// What an alert is about, shown in the color of its symbol.
#[derive(Clone, Copy)]
pub enum Tone {
    Plain,
    /// It deletes, revokes or shuts something down.
    Danger,
    Warning,
    Success,
}

impl Tone {
    fn class(self) -> Option<&'static str> {
        match self {
            Tone::Plain => None,
            Tone::Danger => Some("danger"),
            Tone::Warning => Some("warning"),
            Tone::Success => Some("success"),
        }
    }

    fn paint(self, widget: &impl IsA<gtk4::Widget>) {
        if let Some(class) = self.class() {
            widget.add_css_class(class);
        }
    }
}

/// `icon` on a disc of `tone`, to put over a heading.
pub fn symbol(icon: &str, tone: Tone) -> gtk4::Widget {
    let image = gtk4::Image::builder().icon_name(icon).pixel_size(32).css_classes(["alert-hero"]).build();
    tone.paint(&image);
    image.upcast()
}

/// `user`'s photo, with `badge` on its corner saying what the alert is about.
pub fn person(user: &str, badge: &str, tone: Tone) -> gtk4::Widget {
    let avatar = libadwaita::Avatar::new(64, Some(user), true);
    crate::avatars::bind(&avatar, user);
    let mark = gtk4::Image::builder()
        .icon_name(badge)
        .halign(gtk4::Align::End)
        .valign(gtk4::Align::End)
        .css_classes(["alert-hero-badge"])
        .build();
    tone.paint(&mark);
    let hero = gtk4::Overlay::builder().child(&avatar).build();
    hero.add_overlay(&mark);
    hero.upcast()
}

/// Draws `hero` over `heading` and `body` (none when empty) as `dlg`'s extra
/// child, and returns the column for what goes under them. The dialog's own
/// heading and body stay empty, as they would sit under the hero.
pub fn face(dlg: &libadwaita::AlertDialog, hero: &impl IsA<gtk4::Widget>, heading: &str, body: &str) -> gtk4::Box {
    compose(dlg, hero, heading, body, false)
}

/// [`face`] with `body` in Pango markup.
pub fn face_markup(dlg: &libadwaita::AlertDialog, hero: &impl IsA<gtk4::Widget>, heading: &str, body: &str) -> gtk4::Box {
    compose(dlg, hero, heading, body, true)
}

fn compose(dlg: &libadwaita::AlertDialog, hero: &impl IsA<gtk4::Widget>, heading: &str, body: &str, markup: bool) -> gtk4::Box {
    dlg.set_heading(Some(""));
    dlg.set_body("");
    dlg.set_title(heading);
    let column = gtk4::Box::new(gtk4::Orientation::Vertical, 12);
    hero.set_halign(gtk4::Align::Center);
    column.append(hero);
    let title = gtk4::Label::builder().label(heading).wrap(true).justify(gtk4::Justification::Center).css_classes(["title-2"]).build();
    column.append(&title);
    if !body.is_empty() {
        let text = gtk4::Label::builder()
            .label(body)
            .use_markup(markup)
            .wrap(true)
            .justify(gtk4::Justification::Center)
            .css_classes(["dimmed"])
            .build();
        column.append(&text);
        describe(dlg, &text);
    }
    dlg.set_extra_child(Some(&column));
    dlg.set_prefer_wide_layout(true);
    column
}

/// Has screen readers read `text` as `dlg`'s body, until it closes: a pooled
/// dialog then asks plain questions again, described by its own body label,
/// which is in the dialog's tree only once it has been shown.
fn describe(dlg: &libadwaita::AlertDialog, text: &gtk4::Label) {
    big_gtk_kit::accessible::relate(dlg, gtk4::AccessibleRelation::DescribedBy, &[text.upcast_ref()]);
    let handler = Rc::new(Cell::new(None));
    let once = handler.clone();
    handler.set(Some(dlg.connect_closed(move |dlg| {
        match big_gtk_kit::widget_tree::descendants(dlg).find(|widget| widget.has_css_class("body")) {
            Some(own_body) => big_gtk_kit::accessible::relate(dlg, gtk4::AccessibleRelation::DescribedBy, &[own_body.upcast_ref()]),
            None => dlg.reset_relation(gtk4::AccessibleRelation::DescribedBy),
        }
        if let Some(id) = once.take() {
            dlg.disconnect(id);
        }
    })));
}

/// A card of rows under an alert's face.
pub fn rows() -> gtk4::ListBox {
    gtk4::ListBox::builder().selection_mode(gtk4::SelectionMode::None).css_classes(["boxed-list"]).build()
}

/// One way to answer an alert, drawn as a row of [`choices`].
pub struct Choice<'a> {
    pub response: &'a str,
    pub icon: &'a str,
    pub title: &'a str,
    pub subtitle: &'a str,
    pub tone: Tone,
}

/// A list whose rows answer `dlg` with their response, for answers that need
/// a line each to tell them apart.
pub fn choices(dlg: &libadwaita::AlertDialog, options: &[Choice]) -> gtk4::ListBox {
    let list = rows();
    for option in options {
        // Titles are set once markup is off: the builder sets them first.
        let row = libadwaita::ActionRow::builder().use_markup(false).activatable(true).name(option.response).build();
        row.set_title(option.title);
        row.set_subtitle(option.subtitle);
        let icon = gtk4::Image::builder().icon_name(option.icon).valign(gtk4::Align::Center).css_classes(["choice-icon"]).build();
        option.tone.paint(&icon);
        option.tone.paint(&row);
        row.add_prefix(&icon);
        row.add_suffix(&gtk4::Image::from_icon_name("go-next-symbolic"));
        list.append(&row);
    }
    let dlg = dlg.downgrade();
    list.connect_row_activated(move |list, row| {
        let Some(dlg) = dlg.upgrade() else { return };
        // Closing answers with the close response, once: the chosen row becomes it.
        list.set_sensitive(false);
        dlg.set_close_response(&row.widget_name());
        dlg.force_close();
    });
    list
}

/// What a program or server said when it failed, as it said it: selectable,
/// to copy into a report.
pub fn error_text(text: &str) -> gtk4::Label {
    gtk4::Label::builder()
        .label(text)
        .wrap(true)
        .wrap_mode(gtk4::pango::WrapMode::WordChar)
        .xalign(0.0)
        .selectable(true)
        .css_classes(["error-text", "caption"])
        .build()
}
