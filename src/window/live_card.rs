//! The card over the room while a video has its place on the stream: which
//! one, what people watching miss, and the way back.

use std::path::Path;

use gtk4::prelude::*;
use libadwaita::prelude::*;

use crate::tr;

#[derive(Clone)]
pub struct LiveCard {
    pub widget: gtk4::Revealer,
    pub button: gtk4::Button,
    face: gtk4::Stack,
    picture: gtk4::Picture,
    title: gtk4::Label,
    about: gtk4::Label,
    action: libadwaita::ButtonContent,
    fade: libadwaita::TimedAnimation,
}

impl LiveCard {
    pub fn build() -> Self {
        let picture = gtk4::Picture::builder()
            .content_fit(gtk4::ContentFit::Cover)
            .height_request(54)
            .overflow(gtk4::Overflow::Hidden)
            .css_classes(["live-video"])
            .accessible_role(gtk4::AccessibleRole::Presentation)
            .build();
        // A picture takes its file's size, past the one asked for.
        let small = libadwaita::Clamp::builder().maximum_size(96).tightening_threshold(96).valign(gtk4::Align::Center).child(&picture).build();
        let icon = gtk4::Image::builder().icon_name("video-x-generic-symbolic").css_classes(["live-card-icon"]).valign(gtk4::Align::Center).build();
        let face = gtk4::Stack::builder().hhomogeneous(false).build();
        face.add_named(&small, Some("picture"));
        face.add_named(&icon, Some("icon"));

        let title = gtk4::Label::builder().xalign(0.0).wrap(true).css_classes(["heading"]).build();
        let about = gtk4::Label::builder().xalign(0.0).wrap(true).build();
        let text = gtk4::Box::builder().orientation(gtk4::Orientation::Vertical).spacing(4).valign(gtk4::Align::Center).hexpand(true).build();
        text.append(&title);
        text.append(&about);

        let action = libadwaita::ButtonContent::new();
        let button = gtk4::Button::builder().child(&action).valign(gtk4::Align::Center).css_classes(["pill"]).build();
        let card = gtk4::Box::builder().spacing(16).margin_top(12).margin_start(12).margin_end(12).css_classes(["live-card"]).build();
        card.append(&face);
        card.append(&text);
        card.append(&button);
        let fade = libadwaita::TimedAnimation::new(&card, 0.0, 1.0, 200, libadwaita::PropertyAnimationTarget::new(&card, "opacity"));
        let widget = gtk4::Revealer::builder().child(&card).build();
        Self { widget, button, face, picture, title, about, action, fade }
    }

    /// Say `title` and `about` of the video at `path`, and show the card.
    pub fn say(&self, path: &str, title: &str, about: &str) {
        // A video that cannot play is told at every tick.
        if self.widget.reveals_child() && self.title.label() == title {
            return;
        }
        // Only the videos that come with BigLace have a small picture.
        let still = Path::new(path).with_extension("jpg");
        let still = (Path::new(path).starts_with(super::live_videos::READY) && still.exists()).then_some(still);
        self.face.set_visible_child_name(if still.is_some() { "picture" } else { "icon" });
        self.picture.set_filename(still);
        self.title.set_label(title);
        self.about.set_label(about);
        if self.widget.reveals_child() {
            // GTK redraws only a changed label's letters, and leaves the tops
            // of the former ones; fading redraws the whole card.
            self.fade.play();
        }
        self.widget.set_reveal_child(true);
        // Screen readers speak what the widget with the focus announces.
        let focused = self.widget.root().and_then(|r| r.focus()).unwrap_or_else(|| self.button.clone().upcast());
        focused.announce(&format!("{title}. {about}"), gtk4::AccessibleAnnouncementPriority::Medium);
    }

    /// The button goes back to the room or, with `stops`, ends the stream.
    pub fn offer(&self, stops: bool) {
        self.action.set_label(&if stops { tr!("Stop now") } else { tr!("Show the room") });
        self.action.set_icon_name(if stops { "media-playback-stop-symbolic" } else { "view-reveal-symbolic" });
        let (on, off) = if stops { ("destructive-action", "suggested-action") } else { ("suggested-action", "destructive-action") };
        self.button.remove_css_class(off);
        self.button.add_css_class(on);
    }
}
