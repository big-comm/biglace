//! What is about to be sent in a conversation, Telegram-style: the files, each
//! one removable, and a caption that goes with them.

use gtk4::prelude::*;
use libadwaita::prelude::*;
use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;

use super::{chat_media, composer::Composer};
use crate::chat::{self, files, FileKind};
use crate::tr;

const WIDTH: i32 = 440;
/// Tallest the picture shown large gets, and the side of a small one.
const PREVIEW_HEIGHT: i32 = 260;
const ICON: i32 = 40;
/// Tallest the list of files gets before it scrolls.
const LIST_HEIGHT: i32 = 280;

/// What the person decided; the caption is Markdown.
pub enum Answer {
    Send { paths: Vec<PathBuf>, caption: String },
    Cancel { caption: String },
}

struct Opening {
    dialog: big_gtk_kit::dialog::WeakDialog,
    answer: Box<dyn FnOnce(Answer)>,
}

/// One per conversation page, shown again for each send.
pub struct CaptionDialog {
    content: gtk4::Box,
    preview: gtk4::Picture,
    list: gtk4::ListBox,
    pub composer: Composer,
    too_long: gtk4::Label,
    paths: RefCell<Vec<PathBuf>>,
    opening: RefCell<Option<Opening>>,
}

impl CaptionDialog {
    pub fn new(win: &libadwaita::ApplicationWindow) -> Rc<Self> {
        let preview = gtk4::Picture::builder()
            .content_fit(gtk4::ContentFit::Contain)
            .height_request(PREVIEW_HEIGHT)
            .css_classes(["caption-preview"])
            .overflow(gtk4::Overflow::Hidden)
            .build();
        // Room for the shadow of the card, which the scrolling would cut.
        let list = gtk4::ListBox::builder().margin_top(2).margin_bottom(2).margin_start(2).margin_end(2).selection_mode(gtk4::SelectionMode::None).css_classes(["boxed-list"]).build();
        list.update_property(&[gtk4::accessible::Property::Label(&tr!("Send files"))]);
        let scroll = gtk4::ScrolledWindow::builder()
            .hscrollbar_policy(gtk4::PolicyType::Never)
            .propagate_natural_height(true)
            .max_content_height(LIST_HEIGHT)
            .child(&list)
            .build();

        let composer = Composer::new(win);
        composer.set_prompt(&tr!("Add a caption…"));
        let field = gtk4::Box::new(gtk4::Orientation::Horizontal, 2);
        field.add_css_class("caption-field");
        field.append(&composer.widget);
        field.append(&composer.emoji_button());
        let too_long =
            gtk4::Label::builder().label(tr!("That message is too long.")).xalign(0.0).wrap(true).visible(false).css_classes(["error"]).build();

        let cancel = gtk4::Button::with_label(&tr!("Cancel"));
        let send = gtk4::Button::builder().label(tr!("Send")).css_classes(["suggested-action"]).build();
        let buttons = gtk4::Box::builder().spacing(8).homogeneous(true).halign(gtk4::Align::End).build();
        buttons.append(&cancel);
        buttons.append(&send);

        let body = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Vertical)
            .spacing(12)
            .margin_top(4)
            .margin_bottom(16)
            .margin_start(16)
            .margin_end(16)
            .build();
        // A picture asks for its own height at the width it gets.
        let framed = libadwaita::Clamp::builder()
            .orientation(gtk4::Orientation::Vertical)
            .maximum_size(PREVIEW_HEIGHT)
            .tightening_threshold(PREVIEW_HEIGHT)
            .child(&preview)
            .build();
        preview.bind_property("visible", &framed, "visible").sync_create().build();
        body.append(&framed);
        body.append(&scroll);
        body.append(&field);
        body.append(&too_long);
        body.append(&buttons);
        let content = gtk4::Box::new(gtk4::Orientation::Vertical, 0);
        content.append(&big_gtk_kit::window_handle::header_bar(libadwaita::HeaderBar::builder()));
        content.append(&body);

        let this = Rc::new(Self {
            content,
            preview,
            list,
            composer,
            too_long,
            paths: RefCell::default(),
            opening: RefCell::default(),
        });
        let weak = Rc::downgrade(&this);
        this.composer.on_enter(move || {
            if let Some(this) = weak.upgrade() {
                this.send();
            }
        });
        let weak = Rc::downgrade(&this);
        send.connect_clicked(move |_| {
            if let Some(this) = weak.upgrade() {
                this.send();
            }
        });
        let weak = Rc::downgrade(&this);
        cancel.connect_clicked(move |_| {
            if let Some(this) = weak.upgrade() {
                this.close();
            }
        });
        let weak = Rc::downgrade(&this);
        this.composer.on_paste_files(move |more| {
            if let Some(this) = weak.upgrade() {
                this.add(more);
            }
        });
        let too_long = this.too_long.downgrade();
        this.composer.view.buffer().connect_changed(move |_| {
            if let Some(too_long) = too_long.upgrade() {
                too_long.set_visible(false);
            }
        });
        this
    }

    pub fn is_open(&self) -> bool {
        self.opening.borrow().is_some()
    }

    /// More files for the caption being written.
    pub fn add(self: &Rc<Self>, more: Vec<PathBuf>) {
        self.paths.borrow_mut().extend(more);
        self.show_files();
    }

    /// Give up what is being asked, if anything.
    pub fn close(&self) {
        let dialog = self.opening.borrow().as_ref().and_then(|o| o.dialog.upgrade());
        self.cancel();
        if let Some(dialog) = dialog {
            dialog.close();
        }
    }

    /// Ask what goes with `paths`, starting from `caption`; `answer` runs once.
    /// Not while it [is open](Self::is_open).
    pub fn ask(
        self: &Rc<Self>,
        win: &libadwaita::ApplicationWindow,
        paths: Vec<PathBuf>,
        caption: &str,
        answer: impl FnOnce(Answer) + 'static,
    ) {
        // The dialog before this one may still be sliding out with it.
        if let Some(before) = self.content.parent().and_downcast::<libadwaita::Clamp>() {
            before.set_child(gtk4::Widget::NONE);
        }
        *self.paths.borrow_mut() = paths;
        self.show_files();
        self.composer.set_markdown(caption);
        let holder = libadwaita::Clamp::builder().maximum_size(WIDTH).tightening_threshold(WIDTH).child(&self.content).build();
        holder.set_size_request(WIDTH, -1);
        let dialog = big_gtk_kit::dialog::Dialog::builder(Some(win)).title(tr!("Send files")).child(&holder).build();
        // The files, the picture and the caption come, go and grow while it is open.
        dialog.dialog().set_follows_content_size(true);
        dialog.dialog().set_focus(Some(&self.composer.view));
        *self.opening.borrow_mut() = Some(Opening { dialog: dialog.downgrade(), answer: Box::new(answer) });
        let (weak, holder) = (Rc::downgrade(self), holder.downgrade());
        dialog.connect_closed(move |_| {
            // Emptied by the next one, which may open before this one is gone.
            let current = holder.upgrade().is_some_and(|h| h.child().is_some());
            if let Some(this) = weak.upgrade().filter(|_| current) {
                this.cancel();
                // The pictures are not kept in memory until the next time.
                this.paths.take();
                this.show_files();
            }
        });
        dialog.present();
    }

    fn send(&self) {
        let caption = chat::markdown::emoticons_to_emoji(&self.composer.markdown());
        if caption.len() > chat::MAX_TEXT {
            self.too_long.set_visible(true);
            return;
        }
        let Some(opening) = self.opening.take() else { return };
        self.composer.clear();
        (opening.answer)(Answer::Send { paths: self.paths.take(), caption: caption.trim().to_string() });
        if let Some(dialog) = opening.dialog.upgrade() {
            dialog.close();
        }
    }

    /// Unless it was answered already.
    fn cancel(&self) {
        let Some(opening) = self.opening.take() else { return };
        let caption = self.composer.markdown();
        self.composer.clear();
        (opening.answer)(Answer::Cancel { caption });
    }

    fn show_files(self: &Rc<Self>) {
        self.list.remove_all();
        self.preview.set_paintable(gtk4::gdk::Paintable::NONE);
        let paths = self.paths.borrow().clone();
        let single = paths.len() == 1;
        let picture = single && files::kind_of(&paths[0]) == FileKind::Image;
        self.preview.set_visible(picture);
        if picture {
            let (this, path) = (Rc::downgrade(self), paths[0].clone());
            chat_media::decoded(&paths[0], (880, 2 * PREVIEW_HEIGHT), move |texture| {
                let Some(this) = this.upgrade().filter(|t| *t.paths.borrow() == [path]) else { return };
                this.preview.set_visible(texture.is_some());
                this.preview.set_paintable(texture.as_ref());
            });
        }
        for (i, path) in paths.iter().enumerate() {
            let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            let size = std::fs::metadata(path).map(|m| gtk4::glib::format_size(m.len()).to_string()).unwrap_or_default();
            let kind = files::kind_of(path);
            let icon = gtk4::Image::builder()
                .icon_name(match kind {
                    FileKind::Image => "image-x-generic-symbolic",
                    FileKind::Video => "video-x-generic-symbolic",
                    FileKind::Audio | FileKind::Voice => "audio-x-generic-symbolic",
                    FileKind::File => "text-x-generic-symbolic",
                })
                .build();
            if kind == FileKind::Image && !single {
                let icon = icon.downgrade();
                chat_media::decoded(path, (2 * ICON, 2 * ICON), move |texture| {
                    if let (Some(icon), Some(texture)) = (icon.upgrade(), texture) {
                        icon.set_paintable(Some(&texture));
                        icon.set_pixel_size(ICON);
                    }
                });
            }
            icon.set_size_request(ICON, ICON);
            let row = libadwaita::ActionRow::builder().use_markup(false).title(&name).subtitle(size).title_lines(1).build();
            row.add_prefix(&icon);
            if !single {
                let remove = gtk4::Button::builder()
                    .icon_name("window-close-symbolic")
                    .css_classes(["flat", "circular"])
                    .valign(gtk4::Align::Center)
                    .tooltip_text(tr!("Remove"))
                    .build();
                remove.update_property(&[
                    gtk4::accessible::Property::Label(&tr!("Remove")),
                    gtk4::accessible::Property::Description(&name),
                ]);
                let this = Rc::downgrade(self);
                remove.connect_clicked(move |_| {
                    if let Some(this) = this.upgrade() {
                        this.paths.borrow_mut().remove(i);
                        this.show_files();
                        this.composer.view.grab_focus();
                    }
                });
                row.add_suffix(&remove);
            }
            self.list.append(&row);
        }
    }
}
