//! "Rooms" section: a voice room per group — see who's there, join, talk,
//! mute, leave. The sound itself is handled by `crate::room`.

use gtk4::{glib, prelude::*};
use libadwaita::prelude::*;
use std::cell::RefCell;
use std::rc::Rc;

use crate::invite::{self, RoomInfo};
use super::live_dialog;
use crate::room::stage::Audience;
use crate::room::live_clip::{Playing, Videos};
use crate::room::broadcast::{self, Broadcast, Quality};
use crate::room::{self, MemberView, RoomEvent};
use super::device_picker::{DevicePicker, DeviceWatch};
use crate::tr;
use crate::trf;

/// A hand up longer than this was raised before we saw it (we joined, or they
/// came back): it shows on the tile without a sound or a notice.
const HAND_NEWS_US: u64 = 10_000_000;
/// A YouTube stream counts as live once it has run this long and sent
/// this much, so a key YouTube refuses reaches neither the room nor the keyring.
const LIVE_CONFIRMED_AFTER: std::time::Duration = std::time::Duration::from_secs(5);
const LIVE_CONFIRMED_BYTES: u64 = 256 * 1024;

#[derive(Clone)]
pub struct RoomsPage {
    /// The group's conversation beside the room.
    chat: super::chat::ChatPage,
    btn_chat: gtk4::ToggleButton,
    /// Messages in the group's conversation while it was closed.
    chat_news: Rc<std::cell::Cell<u32>>,
    chat_badge: gtk4::Label,
    /// The short sound of a message in the room's conversation, while it plays.
    chime: Rc<RefCell<Option<gtk4::MediaFile>>>,
    chat_split: libadwaita::OverlaySplitView,
    /// Who wrote in the room's conversation while it was closed, for a moment.
    chat_toast: Rc<ChatToast>,
    pub toolbar: libadwaita::ToolbarView,
    pub menu_btn: gtk4::MenuButton,
    stack: gtk4::Stack,
    /// Rooms of my groups (not in a room).
    list: gtk4::ListBox,
    /// Inside a room.
    in_title: gtk4::Label,
    in_subtitle: gtk4::Label,
    btn_mute: gtk4::ToggleButton,
    /// Raise our hand to speak, or lower it.
    btn_hand: gtk4::ToggleButton,
    /// "Leave", or "Hang up" in a call.
    btn_leave: gtk4::Button,
    /// Show my screen to the room (or stop).
    btn_share: gtk4::Button,
    /// While we show our screen: how many watch, and stop.
    share_card: gtk4::Box,
    share_text: gtk4::Label,
    /// Share the computer's sound with the room.
    share_sound: gtk4::ToggleButton,
    /// Give control of our screen to one of the people watching it.
    btn_control: gtk4::MenuButton,
    control_list: gtk4::Box,
    /// Who the control list shows (id, user, controlling): rebuilt only when
    /// that changes, so an open list keeps its focus.
    control_shown: Rc<RefCell<Vec<(u64, String, bool)>>>,
    /// Everyone's camera (or photo), grid or speaker view.
    stage: super::room_stage::Stage,
    /// Our camera on/off, which one, and which microphone.
    btn_camera: gtk4::ToggleButton,
    camera_pick: Rc<DevicePicker>,
    /// While the camera turns on, off or into another one.
    camera_busy: Rc<std::cell::Cell<bool>>,
    /// Another switch was asked meanwhile.
    camera_again: Rc<std::cell::Cell<bool>>,
    /// As last asked, or as the room has it: the button lags behind.
    camera_on: Rc<std::cell::Cell<bool>>,
    mic_pick: Rc<DevicePicker>,
    /// The window's settings: our camera at 30 fps is kept there.
    cfg: Rc<RefCell<crate::config::Config>>,
    /// While in a room.
    devices: Rc<RefCell<Option<DeviceWatch>>>,
    error_page: libadwaita::StatusPage,
    toast: libadwaita::ToastOverlay,
    /// Reflects the room state while updating the mute toggle ourselves.
    syncing: Rc<std::cell::Cell<bool>>,
    rooms: Rc<RefCell<Vec<RoomInfo>>>,
    /// The group whose room we're in, and who was sharing (to announce a
    /// new share once).
    group: Rc<RefCell<Option<String>>>,
    /// In a call with this person (the group then is the call's key).
    call_with: Rc<RefCell<Option<String>>>,
    sharing: Rc<RefCell<std::collections::HashSet<String>>>,
    /// Whose share gives us control, to open it once.
    offering: Rc<RefCell<std::collections::HashSet<String>>>,
    /// The others in the room (address, name, device), who can be given control.
    others: Rc<RefCell<Vec<(String, String, String)>>>,
    /// Who had a hand up, to announce a new one once.
    hands: Rc<RefCell<std::collections::HashSet<String>>>,
    /// The window watching each person's shared screen: one per screen.
    watched: Rc<RefCell<std::collections::HashMap<String, glib::WeakRef<libadwaita::Window>>>>,
    presenting: Rc<std::cell::Cell<bool>>,
    /// Told whenever the room (or our mute) changes.
    room_hook: RoomHook,
    /// "Live on YouTube", while anyone in the room streams it.
    live_pill: gtk4::Box,
    /// Our stream loses pictures on this computer.
    slow_banner: libadwaita::Banner,
    /// Stream the room on YouTube (or stop).
    btn_live: gtk4::Button,
    /// Put the intermission on our stream.
    btn_break: gtk4::Button,
    /// A video has the room's place on our stream.
    video_card: super::live_card::LiveCard,
    live: Rc<RefCell<Option<Live>>>,
    /// Who streams the room, to announce a new stream once.
    streaming: Rc<RefCell<std::collections::HashSet<String>>>,
}

/// A message in the room's conversation, shown over the room while the
/// conversation is closed; a click opens it.
struct ChatToast {
    revealer: gtk4::Revealer,
    button: gtk4::Button,
    avatar: libadwaita::Avatar,
    name: gtk4::Label,
    text: gtk4::Label,
    timer: big_gtk_kit::timer::OnceTimer,
}

/// How long a message shows over the room.
const CHAT_TOAST_STAY: std::time::Duration = std::time::Duration::from_secs(3);
/// The room's conversation, resized, is never narrower than this (px) nor
/// wider than this share of the room's width.
const CHAT_LEAST_WIDTH: i32 = 280;
/// The room never narrower than this (px) for its tiles' sake.
const ROOM_LEAST_WIDTH: i32 = 720;
/// The room's margins and gap around its heading and stage, down and across.
const ROOM_CHROME_HEIGHT: i32 = 18 + 18 + 18;
const ROOM_SIDE_MARGINS: i32 = 12 + 12;
const CHAT_MOST_SHARE: f64 = 0.6;
/// One arrow key press moves the conversation's edge this far (px).
const CHAT_WIDTH_STEP: i32 = 24;

impl ChatToast {
    fn build() -> Self {
        let avatar = libadwaita::Avatar::new(32, None, true);
        let name = gtk4::Label::builder().xalign(0.0).css_classes(["heading"]).build();
        let text = gtk4::Label::builder()
            .xalign(0.0)
            .ellipsize(gtk4::pango::EllipsizeMode::End)
            .max_width_chars(40)
            .css_classes(["dimmed"])
            .build();
        let lines = gtk4::Box::new(gtk4::Orientation::Vertical, 2);
        lines.append(&name);
        lines.append(&text);
        let content = gtk4::Box::new(gtk4::Orientation::Horizontal, 10);
        content.append(&avatar);
        content.append(&lines);
        let button = gtk4::Button::builder().child(&content).css_classes(["room-chat-toast"]).build();
        // Hidden, it still takes its place: it must not catch clicks there.
        let revealer = gtk4::Revealer::builder()
            .can_target(false)
            .transition_type(gtk4::RevealerTransitionType::Crossfade)
            .child(&button)
            .halign(gtk4::Align::End)
            .valign(gtk4::Align::Start)
            .margin_top(12)
            .margin_end(12)
            .build();
        Self { revealer, button, avatar, name, text, timer: big_gtk_kit::timer::OnceTimer::new() }
    }

    fn show(self: &Rc<Self>, m: &crate::chat::Message) {
        let name = crate::chat::label(&m.from);
        let text = super::chat::message_line(m, 120);
        crate::avatars::bind(&self.avatar, &m.from);
        self.avatar.set_text(Some(&name));
        self.name.set_label(&name);
        self.text.set_label(&text);
        self.revealer.set_reveal_child(true);
        self.revealer.set_can_target(true);
        // Screen readers speak what the widget with the focus announces.
        let focused = self.button.root().and_then(|r| r.focus()).unwrap_or_else(|| self.button.clone().upcast());
        focused.announce(&format!("{name}: {text}"), gtk4::AccessibleAnnouncementPriority::Medium);
        let toast = Rc::downgrade(self);
        self.timer.arm(CHAT_TOAST_STAY, move || {
            if let Some(toast) = toast.upgrade() {
                toast.hide();
            }
        });
    }

    fn hide(&self) {
        self.timer.cancel();
        self.revealer.set_reveal_child(false);
        self.revealer.set_can_target(false);
    }
}

/// Let the room's conversation grow to `width` px: it takes that much while
/// the room is wide enough, and shrinks with it (the window's least width
/// stays the same).
fn grow_chat(split: &libadwaita::OverlaySplitView, width: i32) {
    split.set_sidebar_width_unit(libadwaita::LengthUnit::Px);
    split.set_min_sidebar_width(f64::from(CHAT_LEAST_WIDTH));
    split.set_max_sidebar_width(f64::from(width.max(CHAT_LEAST_WIDTH)));
    split.set_sidebar_width_fraction(CHAT_MOST_SHARE);
}

/// The widest the room's conversation may be now: beside the room, the split
/// view also leaves the room its least width.
fn chat_most(split: &libadwaita::OverlaySplitView) -> i32 {
    let total = split.width();
    let mut most = (f64::from(total) * CHAT_MOST_SHARE) as i32;
    if let Some(room) = split.content().filter(|_| !split.is_collapsed()) {
        most = most.min(total - room.measure(gtk4::Orientation::Horizontal, -1).0);
    }
    most.max(CHAT_LEAST_WIDTH)
}

/// Tell `edge`'s screen reader the conversation is `width` px of `most`.
fn tell_chat_width(edge: &gtk4::Widget, width: i32, most: i32) {
    edge.update_property(&[
        gtk4::accessible::Property::ValueMin(f64::from(CHAT_LEAST_WIDTH)),
        gtk4::accessible::Property::ValueMax(f64::from(most)),
        gtk4::accessible::Property::ValueNow(f64::from(width)),
    ]);
}

/// `grow_chat` to `width` as far as the room allows now, telling `edge`;
/// returns the width set.
fn set_chat_width(split: &libadwaita::OverlaySplitView, edge: &gtk4::Widget, width: i32) -> i32 {
    let most = chat_most(split);
    let width = width.clamp(CHAT_LEAST_WIDTH, most);
    grow_chat(split, width);
    tell_chat_width(edge, width, most);
    width
}

type RoomHook = Rc<RefCell<Option<Box<dyn Fn(Option<(String, bool)>)>>>>;

impl RoomsPage {
    pub fn build(win: &libadwaita::ApplicationWindow, toast: &libadwaita::ToastOverlay, cfg: &Rc<RefCell<crate::config::Config>>) -> Self {
        let toolbar = libadwaita::ToolbarView::new();
        let header = big_gtk_kit::window_handle::header_bar(libadwaita::HeaderBar::builder());
        header.set_title_widget(Some(&libadwaita::WindowTitle::new(&tr!("Rooms"), "")));
        let btn_refresh = gtk4::Button::builder()
            .icon_name("view-refresh-symbolic")
            .tooltip_text(tr!("Refresh"))
            .build();
        let menu_btn = gtk4::MenuButton::builder()
            .icon_name("open-menu-symbolic")
            .tooltip_text(tr!("Main menu"))
            .build();
        header.pack_end(&menu_btn);
        // Talk in writing too, without leaving the room: the group's
        // conversation slides in beside it (shown while in a room).
        let chat_badge = gtk4::Label::builder().halign(gtk4::Align::End).valign(gtk4::Align::Start).visible(false).build();
        chat_badge.add_css_class("unread-badge");
        chat_badge.add_css_class("room-chat-badge");
        let chat_content = gtk4::Overlay::new();
        chat_content
            .set_child(Some(&libadwaita::ButtonContent::builder().icon_name("chat-message-new-symbolic").label(tr!("Chat")).build()));
        chat_content.add_overlay(&chat_badge);
        let btn_chat = gtk4::ToggleButton::builder()
            .child(&chat_content)
            .tooltip_text(tr!("The room's chat, only for who is in it"))
            .visible(false)
            .build();
        header.pack_end(&btn_chat);
        header.pack_end(&btn_refresh);
        toolbar.add_top_bar(&header);

        // ── Not in a room: one row per group ──
        let body = gtk4::Box::new(gtk4::Orientation::Vertical, 18);
        body.set_margin_top(24);
        body.set_margin_bottom(24);
        body.set_margin_start(12);
        body.set_margin_end(12);
        let intro = gtk4::Label::new(Some(&tr!(
            "Each of your groups has a voice room. Join it and talk with whoever is there — the sound goes straight between you, through the network."
        )));
        intro.set_wrap(true);
        intro.set_xalign(0.0);
        intro.add_css_class("dim-label");
        body.append(&intro);
        let list = gtk4::ListBox::new();
        list.add_css_class("boxed-list");
        list.set_selection_mode(gtk4::SelectionMode::None);
        list.update_property(&[gtk4::accessible::Property::Label(&tr!("Rooms"))]);
        let empty = libadwaita::ActionRow::builder()
            .title(tr!("You're not in any group yet. Create one in Groups."))
            .build();
        list.set_placeholder(Some(&empty));
        body.append(&list);
        let lobby = libadwaita::Clamp::builder().maximum_size(720).child(&body).build();
        let lobby = gtk4::ScrolledWindow::builder()
            .hscrollbar_policy(gtk4::PolicyType::Never)
            .vexpand(true)
            .child(&lobby)
            .build();

        // ── In a room ──
        // Plain labels: AdwWindowTitle is sized for a header bar and clips
        // a larger font.
        let in_title = gtk4::Label::builder().xalign(0.0).wrap(true).build();
        in_title.add_css_class("title-2");
        let in_subtitle = gtk4::Label::builder().xalign(0.0).build();
        in_subtitle.add_css_class("dim-label");
        let names = gtk4::Box::new(gtk4::Orientation::Vertical, 2);
        names.set_valign(gtk4::Align::Center);
        names.set_hexpand(true);
        names.append(&in_title);
        names.append(&in_subtitle);
        let room_icon = gtk4::Image::from_icon_name("system-users-symbolic");
        room_icon.add_css_class("room-icon");
        room_icon.set_valign(gtk4::Align::Center);
        let share_text = gtk4::Label::new(None);
        let btn_stop = gtk4::Button::builder()
            .child(&libadwaita::ButtonContent::builder().icon_name("media-playback-stop-symbolic").label(tr!("Stop sharing")).build())
            .css_classes(["destructive-action"])
            .build();
        let share_card = gtk4::Box::new(gtk4::Orientation::Horizontal, 10);
        share_card.add_css_class("share-card");
        share_card.set_valign(gtk4::Align::Center);
        share_card.set_visible(false);
        share_card.append(&gtk4::Image::from_icon_name("video-display-symbolic"));
        share_card.append(&share_text);
        share_card.append(&btn_stop);
        let live_pill = gtk4::Box::new(gtk4::Orientation::Horizontal, 6);
        live_pill.add_css_class("live-pill");
        live_pill.set_valign(gtk4::Align::Center);
        live_pill.set_visible(false);
        let dot = gtk4::Box::new(gtk4::Orientation::Horizontal, 0);
        dot.add_css_class("live-dot");
        dot.set_valign(gtk4::Align::Center);
        live_pill.append(&dot);
        live_pill.append(&gtk4::Label::new(Some(&tr!("Live on YouTube"))));
        let heading = gtk4::Box::new(gtk4::Orientation::Horizontal, 12);
        heading.append(&room_icon);
        heading.append(&names);
        heading.append(&live_pill);
        heading.append(&share_card);
        let in_box = gtk4::Box::new(gtk4::Orientation::Vertical, 18);
        in_box.set_margin_top(18);
        in_box.set_margin_bottom(18);
        in_box.set_margin_start(12);
        in_box.set_margin_end(12);
        in_box.append(&heading);
        let stage = super::room_stage::Stage::build();
        in_box.append(&stage.widget);

        // The room's controls, in one bar under the stage.
        let btn_mute = gtk4::ToggleButton::builder().tooltip_text(tr!("Mute your microphone for everyone")).build();
        set_mute_look(&btn_mute);
        let share_sound = gtk4::ToggleButton::builder()
            .child(&tool_content("audio-speakers-symbolic", &tr!("PC sound")))
            .tooltip_text(tr!("Videos and music playing here go to the room too; the room's voices don't (no echo)"))
            .build();
        let btn_camera = gtk4::ToggleButton::new();
        set_camera_look(&btn_camera);
        let btn_share = gtk4::Button::new();
        set_share_look(&btn_share, false);
        let btn_hand = gtk4::ToggleButton::new();
        set_hand_look(&btn_hand);
        let control_list = gtk4::Box::new(gtk4::Orientation::Vertical, 6);
        control_list.set_margin_top(6);
        control_list.set_margin_bottom(6);
        control_list.set_margin_start(6);
        control_list.set_margin_end(6);
        let btn_control = gtk4::MenuButton::builder()
            .child(&tool_content("input-mouse-symbolic", &tr!("Give control")))
            .popover(&gtk4::Popover::builder().child(&control_list).build())
            .sensitive(false)
            .tooltip_text(tr!("Nobody is watching your screen yet"))
            .build();
        let mic_pick = DevicePicker::build(&btn_mute, &tr!("Which microphone"));
        let camera_pick = DevicePicker::build(&btn_camera, &tr!("Which camera"));
        let more = gtk4::Box::new(gtk4::Orientation::Vertical, 12);
        more.set_margin_top(6);
        more.set_margin_bottom(6);
        more.set_margin_start(6);
        more.set_margin_end(6);
        more.append(&stage.view_switch);
        let camera_light = gtk4::CheckButton::builder()
            .label(tr!("Camera at 30 fps"))
            .tooltip_text(tr!("Fewer frames a second, for a lighter computer and connection"))
            .active(cfg.borrow().camera_30_fps)
            .build();
        more.append(&camera_light);
        let btn_live = gtk4::Button::new();
        set_live_look(&btn_live, false);
        for control in [share_sound.upcast_ref::<gtk4::Widget>(), btn_share.upcast_ref(), btn_control.upcast_ref(), btn_live.upcast_ref()] {
            control.set_visible(crate::remote::SHARES_COMPUTER);
        }
        let btn_break = gtk4::Button::new();
        super::room_stage::set_content(&btn_break, "media-playback-pause-symbolic", &tr!("Start the intermission"));
        btn_break.set_visible(false);
        more.append(&btn_break);
        more.append(&btn_live);
        let btn_more = gtk4::MenuButton::builder()
            .child(&tool_content("view-more-symbolic", &tr!("More")))
            .popover(&gtk4::Popover::builder().child(&more).build())
            .build();
        let btn_leave = gtk4::Button::builder().css_classes(["destructive-action"]).build();
        btn_leave.set_child(Some(&tool_content("call-stop-symbolic", &tr!("Leave"))));
        let controls = gtk4::Box::new(gtk4::Orientation::Horizontal, 4);
        controls.set_halign(gtk4::Align::Center);
        controls.set_margin_bottom(16);
        controls.append(&mic_pick.widget);
        controls.append(&share_sound);
        controls.append(&camera_pick.widget);
        controls.append(&btn_share);
        controls.append(&btn_control);
        controls.append(&btn_hand);
        controls.append(&btn_more);
        controls.append(&btn_leave);
        let clamp = libadwaita::Clamp::builder().maximum_size(ROOM_LEAST_WIDTH).unit(libadwaita::LengthUnit::Px).child(&in_box).build();
        let in_room = gtk4::ScrolledWindow::builder()
            .hscrollbar_policy(gtk4::PolicyType::Never)
            .vexpand(true)
            .child(&clamp)
            .build();
        // The tiles grow until they fill the window's height, as wide as
        // that lets them: a larger tile also asks for a sharper camera.
        let shape = Rc::new(std::cell::Cell::new(stage.shape()));
        let fit = {
            let (clamp, heading, page, shape) = (clamp.downgrade(), heading.downgrade(), in_room.vadjustment().downgrade(), shape.clone());
            move || {
                let (Some(clamp), Some(heading), Some(page)) = (clamp.upgrade(), heading.upgrade(), page.upgrade()) else { return };
                let free = page.page_size() as i32 - heading.measure(gtk4::Orientation::Vertical, -1).1 - ROOM_CHROME_HEIGHT;
                let most = shape.get().width_for_height(free).max(ROOM_LEAST_WIDTH) + ROOM_SIDE_MARGINS;
                // Tightening would hand the tiles less than they were sized for.
                clamp.set_tightening_threshold(most);
                clamp.set_maximum_size(most);
            }
        };
        let fit = Rc::new(fit);
        {
            let fit = fit.clone();
            in_room.vadjustment().connect_page_size_notify(move |_| fit());
        }
        for shown in [live_pill.upcast_ref::<gtk4::Widget>(), share_card.upcast_ref()] {
            let fit = fit.clone();
            shown.connect_visible_notify(move |_| fit());
        }
        stage.on_arranged(move |stage| {
            shape.set(stage.shape());
            fit();
        });
        let chat_toast = Rc::new(ChatToast::build());
        let slow_banner = libadwaita::Banner::default();
        let video_card = super::live_card::LiveCard::build();
        let in_room = {
            let under_banner = gtk4::Box::new(gtk4::Orientation::Vertical, 0);
            // As wide as the room under it.
            let as_room = libadwaita::Clamp::builder().unit(libadwaita::LengthUnit::Px).child(&video_card.widget).build();
            for size in ["maximum-size", "tightening-threshold"] {
                clamp.bind_property(size, &as_room, size).sync_create().build();
            }
            under_banner.append(&as_room);
            under_banner.append(&slow_banner);
            under_banner.append(&in_room);
            let area = gtk4::Overlay::builder().child(&under_banner).build();
            area.add_overlay(&chat_toast.revealer);
            let menus: Vec<gtk4::Popover> = [btn_more.popover(), btn_control.popover(), Some(mic_pick.popover.clone()), Some(camera_pick.popover.clone())].into_iter().flatten().collect();
            super::room_dock::follow_pointer(&area, &controls, &menus);
            area
        };

        let loading = libadwaita::Spinner::new();
        let error_page = libadwaita::StatusPage::builder()
            .icon_name("audio-input-microphone-symbolic")
            .title(tr!("Rooms unavailable"))
            .build();
        // The room's chat, embedded: beside the room on wide windows, over it
        // on narrower ones.
        let chat = super::chat::ChatPage::build(win, toast, &gtk4::Label::new(None));
        chat.embed();
        // Solid: over the room (narrow windows) nothing shows through it.
        chat.toolbar.add_css_class("room-chat");
        // Its edge toward the room drags (or takes the arrow keys) to resize it.
        let chat_edge = gtk4::Box::builder()
            .width_request(8)
            .halign(gtk4::Align::Start)
            .focusable(true)
            .accessible_role(gtk4::AccessibleRole::Separator)
            .css_classes(["room-chat-edge"])
            .build();
        chat_edge.set_cursor_from_name(Some("col-resize"));
        chat_edge.update_property(&[
            gtk4::accessible::Property::Label(&tr!("Conversation width")),
            gtk4::accessible::Property::Orientation(gtk4::Orientation::Vertical),
        ]);
        let chat_side = gtk4::Overlay::builder().child(&chat.toolbar).build();
        chat_side.add_overlay(&chat_edge);
        let chat_split = libadwaita::OverlaySplitView::builder()
            .sidebar_position(gtk4::PackType::End)
            .content(&in_room)
            .sidebar(&chat_side)
            .show_sidebar(false)
            // Its swipe takes the wheel over the chat, which then can't scroll;
            // the Conversation button opens and closes it.
            .enable_hide_gesture(false)
            .enable_show_gesture(false)
            .min_sidebar_width(320.0)
            .max_sidebar_width(420.0)
            .sidebar_width_fraction(0.33)
            .build();
        let saved = cfg.borrow().room_chat_width;
        if saved > 0 {
            grow_chat(&chat_split, i32::try_from(saved).unwrap_or(i32::MAX));
        }
        let room_with_chat = room_bin::RoomBin::new(&chat_split);
        let narrow = libadwaita::Breakpoint::new(
            // Room controls + the chat side by side need about this much;
            // below it the chat goes over the room instead of squeezing it.
            libadwaita::BreakpointCondition::parse("max-width: 1220sp").expect("valid breakpoint"),
        );
        narrow.add_setter(&chat_split, "collapsed", Some(&true.to_value()));
        big_gtk_kit::breakpoint::add(&room_with_chat, narrow);

        let stack = gtk4::Stack::new();
        stack.add_named(&loading, Some("loading"));
        stack.add_named(&lobby, Some("lobby"));
        stack.add_named(&room_with_chat, Some("room"));
        stack.add_named(&error_page, Some("error"));
        toolbar.set_content(Some(&stack));

        let page = Self {
            chat,
            btn_chat: btn_chat.clone(),
            chat_news: Rc::default(),
            chat_badge,
            chime: Rc::default(),
            chat_split: chat_split.clone(),
            chat_toast: chat_toast.clone(),
            toolbar,
            menu_btn,
            stack,
            list,
            in_title,
            in_subtitle,
            btn_mute,
            btn_hand,
            btn_leave: btn_leave.clone(),
            btn_share,
            share_card,
            share_text,
            share_sound,
            btn_control,
            control_list,
            control_shown: Rc::default(),
            stage: stage.clone(),
            btn_camera: btn_camera.clone(),
            camera_pick: camera_pick.clone(),
            camera_busy: Rc::default(),
            camera_again: Rc::default(),
            camera_on: Rc::default(),
            mic_pick: mic_pick.clone(),
            cfg: cfg.clone(),
            devices: Rc::default(),
            error_page,
            toast: toast.clone(),
            syncing: Rc::new(std::cell::Cell::new(false)),
            rooms: Rc::default(),
            group: Rc::default(),
            call_with: Rc::default(),
            sharing: Rc::default(),
            offering: Rc::default(),
            others: Rc::default(),
            hands: Rc::default(),
            watched: Rc::default(),
            presenting: Rc::default(),
            room_hook: Rc::default(),
            live_pill,
            slow_banner,
            btn_live,
            btn_break,
            video_card,
            live: Rc::default(),
            streaming: Rc::default(),
        };
        {
            let page = page.clone();
            stage.on_action(move |action, m| match action {
                super::room_stage::TileAction::Watch => page.watch_screen(&m.ip, &m.user),
                super::room_stage::TileAction::Control => match (m.controlling, m.watching) {
                    (true, _) => {
                        std::thread::spawn(room::stage::revoke);
                    }
                    (false, Some(id)) => {
                        std::thread::spawn(move || room::stage::grant(id));
                    }
                    (false, None) => {}
                },
            });
        }
        {
            let btn_chat = btn_chat.downgrade();
            chat_toast.button.connect_clicked(move |_| {
                if let Some(btn_chat) = btn_chat.upgrade() {
                    btn_chat.set_active(true);
                }
            });
        }
        {
            let save = {
                let cfg = cfg.clone();
                move |width: i32| {
                    let mut cfg = cfg.borrow_mut();
                    cfg.room_chat_width = width.unsigned_abs();
                    crate::config::save_or_warn(&cfg);
                }
            };
            // Toward the room widens it: leftward, or rightward right to left.
            let widening = |split: &libadwaita::OverlaySplitView| if split.direction() == gtk4::TextDirection::Rtl { -1 } else { 1 };
            // On the split view, which stays put while the edge moves under the pointer.
            let drag = gtk4::GestureDrag::new();
            let start = Rc::new(std::cell::Cell::new(0));
            let dragged = Rc::new(std::cell::Cell::new(None::<i32>));
            {
                let (start, dragged, side, edge) = (start.clone(), dragged.clone(), chat_side.downgrade(), chat_edge.downgrade());
                drag.connect_drag_begin(move |gesture, x, y| {
                    let hit = gesture.widget().and_then(|w| w.pick(x, y, gtk4::PickFlags::DEFAULT));
                    let on_edge = edge.upgrade().is_some_and(|edge| hit.as_ref() == Some(edge.upcast_ref()));
                    match side.upgrade().filter(|_| on_edge) {
                        Some(side) => {
                            gesture.set_state(gtk4::EventSequenceState::Claimed);
                            start.set(side.width());
                            dragged.set(None);
                        }
                        None => {
                            gesture.set_state(gtk4::EventSequenceState::Denied);
                        }
                    }
                });
            }
            {
                let (dragged, split, edge) = (dragged.clone(), chat_split.downgrade(), chat_edge.downgrade());
                drag.connect_drag_update(move |_, dx, _| {
                    let (Some(split), Some(edge)) = (split.upgrade(), edge.upgrade()) else { return };
                    if dx != 0.0 {
                        dragged.set(Some(set_chat_width(&split, edge.upcast_ref(), start.get() - widening(&split) * dx as i32)));
                    }
                });
            }
            {
                let save = save.clone();
                drag.connect_drag_end(move |_, _, _| {
                    if let Some(width) = dragged.take() {
                        save(width);
                    }
                });
            }
            chat_split.add_controller(drag);
            let keys = gtk4::EventControllerKey::new();
            // Saved once the key is let go, not on every repeat while held.
            let keyed = Rc::new(std::cell::Cell::new(None::<i32>));
            {
                let (keyed, split, side, edge) = (keyed.clone(), chat_split.downgrade(), chat_side.downgrade(), chat_edge.downgrade());
                keys.connect_key_pressed(move |_, key, _, _| {
                    let toward_room = match key {
                        gtk4::gdk::Key::Left => 1,
                        gtk4::gdk::Key::Right => -1,
                        _ => return glib::Propagation::Proceed,
                    };
                    if let (Some(split), Some(side), Some(edge)) = (split.upgrade(), side.upgrade(), edge.upgrade()) {
                        let width = side.width() + toward_room * widening(&split) * CHAT_WIDTH_STEP;
                        keyed.set(Some(set_chat_width(&split, edge.upcast_ref(), width)));
                    }
                    glib::Propagation::Stop
                });
            }
            keys.connect_key_released(move |_, _, _, _| {
                if let Some(width) = keyed.take() {
                    save(width);
                }
            });
            chat_edge.add_controller(keys);
            // Reached by the keyboard: its width as it is now.
            let focus = gtk4::EventControllerFocus::new();
            {
                let (split, side) = (chat_split.downgrade(), chat_side.downgrade());
                focus.connect_enter(move |c| {
                    let (Some(split), Some(side), Some(edge)) = (split.upgrade(), side.upgrade(), c.widget()) else { return };
                    // Unsized yet, or wider than the room allows while the
                    // default minimum (in sp) holds it there.
                    let width = side.width();
                    if width > 0 {
                        tell_chat_width(&edge, width.max(CHAT_LEAST_WIDTH), chat_most(&split).max(width));
                    }
                });
            }
            chat_edge.add_controller(focus);
        }
        {
            let page = page.clone();
            btn_chat.connect_toggled(move |b| {
                page.show_chat(b.is_active());
                if b.is_active() {
                    page.set_chat_news(0);
                    // Once the conversation has slid in.
                    let chat = page.chat.clone();
                    glib::idle_add_local_once(move || chat.focus_composer());
                }
            });
        }
        {
            // Over the room (narrow window), a click outside closes it.
            page.chat_split.connect_show_sidebar_notify(move |s| {
                if btn_chat.is_active() != s.shows_sidebar() {
                    btn_chat.set_active(s.shows_sidebar());
                }
            });
        }
        {
            let page = page.clone();
            btn_camera.connect_toggled(move |b| {
                set_camera_look(b);
                if page.syncing.get() {
                    return;
                }
                page.switch_camera(b.is_active());
            });
        }
        {
            let (page, share_sound) = (page.clone(), page.share_sound.clone());
            share_sound.connect_toggled(move |b| {
                set_on_look(b, b.is_active());
                if page.syncing.get() {
                    return;
                }
                let on = b.is_active();
                // One switch at a time, so the last click is what holds.
                b.set_sensitive(false);
                let (page2, b) = (page.clone(), b.clone());
                super::run_in_background(move || room::set_pc_sound(on), move |r| {
                    b.set_sensitive(true);
                    if let Err(e) = r {
                        page2.syncing.set(true);
                        b.set_active(false);
                        page2.syncing.set(false);
                        super::show_toast(&page2.toast, &trf!("The computer's sound can't be shared: {error}", "error" => e), 6);
                    }
                });
            });
        }
        {
            // Another camera chosen while it's on: switch to it.
            let page = page.clone();
            camera_pick.on_pick(move || {
                room::camera::choose(page.camera_pick.picked());
                if page.camera_on.get() {
                    page.switch_camera(true);
                }
            });
        }
        {
            // A headset in a jack that did not become the default says nothing.
            let page = page.clone();
            mic_pick.popover.connect_show(move |_| page.load_microphones());
        }
        {
            let picker = Rc::downgrade(&mic_pick);
            mic_pick.on_pick(move || {
                if let Some(picker) = picker.upgrade() {
                    room::microphone::choose(picker.picked());
                }
            });
        }
        {
            let banner = page.slow_banner.clone();
            let page = page.clone();
            banner.connect_button_clicked(move |_| page.ask_live(true));
        }
        {
            let button = page.video_card.button.clone();
            let page = page.clone();
            button.connect_clicked(move |_| match page.part_on() {
                Some(Part::Ending) => page.end_live(),
                _ => page.put_on(Part::Room),
            });
        }
        {
            let page = page.clone();
            page.btn_break.clone().connect_clicked(move |b| {
                if let Some(p) = b.ancestor(gtk4::Popover::static_type()).and_downcast::<gtk4::Popover>() {
                    p.popdown();
                }
                page.start_intermission();
            });
        }
        {
            let page = page.clone();
            camera_light.connect_toggled(move |b| {
                {
                    let mut cfg = page.cfg.borrow_mut();
                    cfg.camera_30_fps = b.is_active();
                    crate::config::save_or_warn(&cfg);
                }
                if page.camera_on.get() {
                    page.switch_camera(true);
                }
            });
        }
        {
            let page = page.clone();
            page.btn_share.clone().connect_clicked(move |_| page.toggle_share());
        }
        {
            let page = page.clone();
            page.btn_live.clone().connect_clicked(move |b| {
                if let Some(p) = b.ancestor(gtk4::Popover::static_type()).and_downcast::<gtk4::Popover>() {
                    p.popdown();
                }
                page.toggle_live();
            });
        }
        btn_stop.connect_clicked(|_| {
            std::thread::spawn(room::stage::stop);
        });
        {
            let page = page.clone();
            btn_refresh.connect_clicked(move |_| page.refresh());
        }
        {
            let syncing = page.syncing.clone();
            page.btn_mute.connect_toggled(move |b| {
                set_mute_look(b);
                if !syncing.get() {
                    room::set_muted(b.is_active());
                }
            });
        }
        {
            let syncing = page.syncing.clone();
            page.btn_hand.connect_toggled(move |b| {
                set_hand_look(b);
                if !syncing.get() {
                    room::set_hand(b.is_active());
                }
            });
        }
        {
            let page = page.clone();
            btn_leave.connect_clicked(move |_| {
                let page = page.clone();
                super::run_in_background(crate::call::leave_room, move |()| page.refresh());
            });
        }
        // Someone wrote in the room's conversation: a chime, and while the
        // conversation is closed a count on the Chat button that pulses.
        {
            let page = page.clone();
            let rx = crate::chat::events();
            glib::spawn_future_local(async move {
                while let Ok(ev) = rx.recv().await {
                    match ev {
                        crate::chat::ChatEvent::Incoming { conv, message } => page.chat_message_arrived(&conv, &message),
                        crate::chat::ChatEvent::Read { conv, unread } if page.conversation().as_ref() == Some(&conv) => {
                            page.set_chat_news(page.chat_news.get().min(unread));
                            if unread == 0 {
                                page.chat_toast.hide();
                            }
                        }
                        _ => {}
                    }
                }
            });
        }
        // Room state from the sound engine.
        {
            let page = page.clone();
            let rx = room::events();
            glib::spawn_future_local(async move {
                while let Ok(ev) = rx.recv().await {
                    page.on_event(ev);
                }
            });
        }
        page
    }

    /// Reload the rooms of my groups (when not in one).
    pub fn refresh(&self) {
        if room::active_group().is_some() {
            return;
        }
        // The sample room stays on screen.
        #[cfg(debug_assertions)]
        if room::preview() {
            return;
        }
        // Rooms live on the panel, which the local network goes without.
        if crate::chat::local_only() {
            self.error_page.set_description(Some(&tr!(
                "Rooms are for BigScale groups. On the local network, call a paired device from its conversation."
            )));
            self.stack.set_visible_child_name("error");
            return;
        }
        if self.rooms.borrow().is_empty() {
            self.stack.set_visible_child_name("loading");
        }
        let page = self.clone();
        super::run_in_background(invite::rooms, move |r| match r {
            Ok(rooms) => {
                page.fill(&rooms);
                *page.rooms.borrow_mut() = rooms;
                if room::active_group().is_none() {
                    page.stack.set_visible_child_name("lobby");
                }
            }
            Err(e) => {
                page.error_page.set_description(Some(glib::markup_escape_text(&super::groups::explain(&e)).as_str()));
                page.stack.set_visible_child_name("error");
            }
        });
    }

    fn fill(&self, rooms: &[RoomInfo]) {
        while let Some(child) = self.list.first_child() {
            self.list.remove(&child);
        }
        for r in rooms {
            let who: Vec<&str> = r.participants.iter().map(|p| p.user.as_str()).collect();
            let subtitle = if who.is_empty() {
                tr!("Nobody here right now")
            } else {
                trf!("In the room: {people}", "people" => who.join(", "))
            };
            let row = libadwaita::ActionRow::builder()
                .title(glib::markup_escape_text(&r.group).as_str())
                .subtitle(glib::markup_escape_text(&subtitle).as_str())
                .build();
            let icon = if who.is_empty() { "audio-input-microphone-symbolic" } else { "call-start-symbolic" };
            row.add_prefix(&gtk4::Image::from_icon_name(icon));
            let btn = gtk4::Button::builder()
                .label(tr!("Join"))
                .valign(gtk4::Align::Center)
                .css_classes(["suggested-action"])
                .build();
            btn.update_property(&[gtk4::accessible::Property::Label(&trf!("Join the room {group}", "group" => r.group))]);
            let (page, group) = (self.clone(), r.group.clone());
            btn.connect_clicked(move |b| {
                b.set_sensitive(false);
                let (page, group, b) = (page.clone(), group.clone(), b.clone());
                let g = group.clone();
                super::run_in_background(move || room::join(&g), move |r| {
                    b.set_sensitive(true);
                    if let Err(e) = r {
                        super::show_toast(&page.toast, &trf!("Could not join {group}: {error}", "group" => group, "error" => super::groups::explain(&e)), 6);
                    }
                });
            });
            row.add_suffix(&btn);
            self.list.append(&row);
        }
    }

    /// Development builds only (BIGLACE_PREVIEW=room): a sample room.
    #[cfg(debug_assertions)]
    pub fn show_preview(&self) {
        let m = |user: &str, device: &str, ip: &str, me: bool, muted: bool| MemberView {
            user: user.into(),
            device: device.into(),
            ip: ip.into(),
            me,
            muted,
            connected: true,
            talking: false,
            sharing: user == "bruna",
            watching: None,
            controlling: false,
            camera: false,
            live: false,
            tiles: true,
            offers_control: false,
            private_share: false,
            hand: (user == "maria").then_some(1),
        };
        self.on_event(RoomEvent::State {
            group: Some("familia".into()),
            call_with: None,
            muted: false,
            presenting: false,
            members: vec![
                m("tales", "notebook", "100.64.0.100", true, false),
                m("bruna", "notebook-bruna", "100.64.0.101", false, false),
                m("bruno", "desktop", "100.64.0.102", false, false),
                m("maria", "celular", "100.64.0.103", false, false),
                m("joao", "pc-sala", "100.64.0.104", false, true),
            ],
        });
        // A few seconds later: we show our screen; Bruno watches, Maria
        // has control.
        let page = self.clone();
        glib::timeout_add_seconds_local_once(6, move || {
            let mut members = vec![
                m("tales", "notebook", "100.64.0.100", true, false),
                m("bruna", "notebook-bruna", "100.64.0.101", false, false),
                m("bruno", "desktop", "100.64.0.102", false, false),
                m("maria", "celular", "100.64.0.103", false, false),
            ];
            members[0].sharing = true;
            members[0].camera = true;
            members[1].sharing = false;
            crate::room::camera::preview_picture("100.64.0.100", 640, 360, super::room_stage::preview_picture(640, 360, [180, 120, 90]));
            members[2].watching = Some(1);
            members[3].watching = Some(2);
            members[3].controlling = true;
            page.on_event(RoomEvent::State {
                group: Some("familia".into()),
                call_with: None,
                muted: false,
                presenting: true,
                members,
            });
        });
    }

    /// `hook` hears about the room we're in (group, muted) as it changes.
    pub fn on_room_change(&self, hook: impl Fn(Option<(String, bool)>) + 'static) {
        *self.room_hook.borrow_mut() = Some(Box::new(hook));
    }

    /// The chat beside the room: its own, or the conversation with the person in a call.
    fn conversation(&self) -> Option<crate::chat::ConvId> {
        if let Some(user) = self.call_with.borrow().as_deref() {
            return Some(crate::chat::conversation_with(user));
        }
        self.group.borrow().as_deref().map(crate::chat::ConvId::room)
    }

    fn chat_message_arrived(&self, conv: &crate::chat::ConvId, message: &crate::chat::Message) {
        if self.conversation().as_ref() != Some(conv) {
            return;
        }
        // People in a room look at the stage, and the desktop shows no banner
        // for the window in front: the room hears every message.
        let chime = gtk4::MediaFile::for_filename(super::sounds::MESSAGE);
        chime.play();
        self.chime.replace(Some(chime));
        if self.chat_split.shows_sidebar() {
            return;
        }
        self.chat_toast.show(message);
        self.set_chat_news(self.chat_news.get().saturating_add(1));
    }

    /// `count` messages came while the conversation was closed: the button
    /// takes the accent and shows how many.
    fn set_chat_news(&self, count: u32) {
        self.chat_news.set(count);
        self.chat_badge.set_label(&count.to_string());
        self.chat_badge.set_visible(count > 0);
        if count > 0 {
            self.btn_chat.add_css_class("suggested-action");
        } else {
            self.btn_chat.remove_css_class("suggested-action");
        }
    }

    /// Open the conversation beside the room when it is `conv`'s; whether it is.
    pub fn open_chat(&self, conv: &crate::chat::ConvId) -> bool {
        let ours = self.conversation().as_ref() == Some(conv);
        if ours {
            self.btn_chat.set_active(true);
        }
        ours
    }

    /// Show (or hide) the chat beside the room.
    fn show_chat(&self, on: bool) {
        let conv = self.conversation().filter(|_| on);
        self.chat_split.set_show_sidebar(conv.is_some());
        if conv.is_some() {
            self.chat_toast.hide();
        }
        self.chat.show_only(conv.as_ref());
    }

    fn on_event(&self, ev: RoomEvent) {
        if let RoomEvent::State { group, call_with, muted, .. } = &ev {
            if let Some(hook) = self.room_hook.borrow().as_ref() {
                hook(group.as_ref().map(|g| (room_title(g, call_with.as_deref()), *muted)));
            }
        }
        match ev {
            RoomEvent::State { group: Some(group), call_with, muted, presenting, members } => {
                let entered = self.group.replace(Some(group.clone())).is_none();
                self.call_with.borrow_mut().clone_from(&call_with);
                self.presenting.set(presenting);
                set_share_look(&self.btn_share, presenting);
                let watchers = members.iter().filter(|m| m.watching.is_some()).count();
                self.share_card.set_visible(presenting);
                if let Some(ip) = room::stage::only_for() {
                    // Gone from the room, they are still the only one it is for.
                    if let Some(only) = members.iter().find(|m| m.ip == ip) {
                        self.share_text.set_text(&trf!("You're sharing your screen only with {user}", "user" => only.user));
                    }
                } else {
                    self.share_text.set_text(&match watchers {
                        0 => tr!("You're sharing your screen"),
                        1 => tr!("You're sharing your screen · 1 watching"),
                        _ => trf!("You're sharing your screen · {count} watching", "count" => watchers.to_string()),
                    });
                }
                self.fill_control(&members);
                *self.others.borrow_mut() =
                    members.iter().filter(|m| !m.me && m.connected).map(|m| (m.ip.clone(), m.user.clone(), m.device.clone())).collect();
                // Before a share opens its window, which stays out of the stream
                // when the tile says it is only between two.
                self.stage.update(&group, &members);
                self.announce_shares(&members);
                self.announce_streams(&members);
                self.in_title.set_label(&room_title(&group, call_with.as_deref()));
                let leave = if call_with.is_some() { tr!("Hang up") } else { tr!("Leave") };
                set_tool_content(&self.btn_leave, "call-stop-symbolic", &leave);
                self.in_subtitle.set_label(&if members.len() == 1 {
                    tr!("1 person")
                } else {
                    trf!("{count} people", "count" => members.len().to_string())
                });
                self.syncing.set(true);
                self.btn_mute.set_active(muted);
                self.syncing.set(false);
                set_mute_look(&self.btn_mute);
                let hand = members.iter().find(|m| m.me).is_some_and(|m| m.hand.is_some());
                if self.btn_hand.is_active() != hand {
                    self.syncing.set(true);
                    self.btn_hand.set_active(hand);
                    self.syncing.set(false);
                }
                self.announce_hands(&members);
                // Half way through a switch the room says off.
                if !self.camera_busy.get() {
                    self.show_camera(members.iter().find(|m| m.me).is_some_and(|m| m.camera));
                }
                if entered {
                    self.watch_devices();
                }
                self.btn_chat.set_visible(true);
                if self.btn_chat.is_active() {
                    self.show_chat(true);
                }
                self.stack.set_visible_child_name("room");
            }
            RoomEvent::ControlRequest { viewer, user } => self.ask_control(viewer, &user),
            RoomEvent::State { group: None, .. } => {
                *self.group.borrow_mut() = None;
                *self.call_with.borrow_mut() = None;
                self.devices.take();
                self.camera_again.set(false);
                self.set_chat_news(0);
                self.chat_toast.hide();
                self.btn_chat.set_active(false);
                self.btn_chat.set_visible(false);
                self.show_chat(false);
                self.chat.close_conv();
                self.sharing.borrow_mut().clear();
                self.offering.borrow_mut().clear();
                self.others.borrow_mut().clear();
                self.streaming.borrow_mut().clear();
                self.hands.borrow_mut().clear();
                self.live_pill.set_visible(false);
                if self.stop_live().is_some() {
                    set_live_look(&self.btn_live, false);
                    self.stage.end_live();
                }
                self.presenting.set(false);
                self.syncing.set(true);
                self.share_sound.set_active(false);
                self.syncing.set(false);
                self.stage.update("", &[]);
                self.stack.set_visible_child_name("lobby");
                self.refresh();
            }
            RoomEvent::Problem(p) => super::show_toast(&self.toast, &p, 6),
        }
    }

    /// "Give control": one row per person watching our screen.
    fn fill_control(&self, members: &[MemberView]) {
        let shown: Vec<(u64, String, bool)> =
            members.iter().filter_map(|m| Some((m.watching?, m.user.clone(), m.controlling))).collect();
        if *self.control_shown.borrow() == shown {
            return;
        }
        *self.control_shown.borrow_mut() = shown;
        for row in big_gtk_kit::widget_tree::children(&self.control_list).collect::<Vec<_>>() {
            self.control_list.remove(&row);
        }
        let mut any = false;
        for m in members {
            let Some(id) = m.watching else { continue };
            any = true;
            let label = if m.controlling { tr!("Take back control") } else { tr!("Give control") };
            let b = gtk4::Button::builder()
                .child(&libadwaita::ButtonContent::builder().icon_name("avatar-default-symbolic").label(format!("{} · {label}", m.user)).build())
                .css_classes(["flat"])
                .build();
            let controlling = m.controlling;
            b.connect_clicked(move |b| {
                if let Some(p) = b.ancestor(gtk4::Popover::static_type()).and_downcast::<gtk4::Popover>() {
                    p.popdown();
                }
                if controlling {
                    std::thread::spawn(room::stage::revoke);
                } else {
                    std::thread::spawn(move || room::stage::grant(id));
                }
            });
            self.control_list.append(&b);
        }
        self.btn_control.set_sensitive(any);
        self.btn_control.set_tooltip_text(if any { None } else { Some(tr!("Nobody is watching your screen yet")) }.as_deref());
    }

    /// Start showing our screen, or stop. With others in the room, first ask
    /// who sees it and who may use it.
    fn toggle_share(&self) {
        if self.presenting.get() {
            std::thread::spawn(room::stage::stop);
            return;
        }
        let others = self.others.borrow().clone();
        if others.is_empty() {
            self.start_share(Audience::Everyone);
            return;
        }
        let page = self.clone();
        let in_call = self.call_with.borrow().is_some();
        ask_how_to_share(&self.toast, others, in_call, move |audience| page.start_share(audience));
    }

    fn start_share(&self, audience: Audience) {
        self.btn_share.set_sensitive(false);
        let page = self.clone();
        super::run_in_background(move || room::stage::start(audience), move |r| {
            page.btn_share.set_sensitive(true);
            if let Err(e) = r {
                super::show_toast(&page.toast, &trf!("Could not share the screen: {error}", "error" => e), 6);
            }
        });
    }

    /// Ask how to stream on YouTube, or stop the stream, after its ending.
    fn toggle_live(&self) {
        match self.part_on() {
            None => self.ask_live(true),
            Some(Part::Ending) => self.end_live(),
            Some(_) => self.put_on(Part::Ending),
        }
    }

    /// Ends our stream, if there is one: the part of it that was on.
    fn stop_live(&self) -> Option<Part> {
        self.slow_banner.set_revealed(false);
        self.video_card.widget.set_reveal_child(false);
        self.btn_break.set_visible(false);
        let live = self.live.take()?;
        big_gtk_kit::source::remove(live.timer);
        Some(live.part)
    }

    fn end_live(&self) {
        if self.stop_live().is_some() {
            self.went_live(false);
        }
    }

    fn part_on(&self) -> Option<Part> {
        self.live.borrow().as_ref().map(|live| live.part)
    }

    /// Put `part` on our stream. Without a video for it, the room follows an
    /// opening, and the stream stops in place of an ending.
    fn put_on(&self, part: Part) {
        let (on, path) = {
            let mut live = self.live.borrow_mut();
            let Some(live) = live.as_mut() else { return };
            match part.video(&live.videos) {
                Some((path, repeat)) => {
                    live.stream.show_video(path, repeat);
                    live.part = part;
                }
                None if part == Part::Ending => {}
                None => {
                    live.stream.show_room();
                    live.part = Part::Room;
                }
            }
            self.btn_break.set_visible(live.part == Part::Room);
            (live.part, live.part.video(&live.videos).map(|(path, _)| path.clone()).unwrap_or_default())
        };
        if part == Part::Ending && on != Part::Ending {
            return self.end_live();
        }
        let unseen = tr!("People watching don't see or hear the room");
        let (title, about) = match on {
            Part::Room => return self.video_card.widget.set_reveal_child(false),
            Part::Opening => (tr!("The opening is on the stream"), unseen),
            Part::Intermission => (tr!("The intermission is on the stream"), unseen),
            Part::Ending => (tr!("The ending is on the stream"), tr!("The stream stops after it")),
        };
        self.video_card.offer(on == Part::Ending);
        self.video_card.say(&path, &title, &about);
    }

    /// Put the intermission on, asking for its video when none was picked or
    /// its file is gone.
    fn start_intermission(&self) {
        let ready = self.live.borrow().as_ref().and_then(|live| live.videos.intermission.as_ref()).is_some_and(|video| std::path::Path::new(video).exists());
        if ready {
            return self.put_on(Part::Intermission);
        }
        let page = self.clone();
        live_dialog::ask_intermission(&self.toast, move |video| {
            {
                let mut live = page.live.borrow_mut();
                // The stream may have stopped or moved on meanwhile.
                let Some(live) = live.as_mut().filter(|live| live.part == Part::Room) else { return };
                live.videos.intermission = Some(video.clone());
                let mut cfg = page.cfg.borrow_mut();
                cfg.live_videos.intermission = Some(video);
                crate::config::save_or_warn(&cfg);
            }
            page.put_on(Part::Intermission);
        });
    }

    /// The video on our stream ended or cannot play. The room never shows by
    /// itself in place of one that cannot: the person counts on being hidden.
    fn video_stopped(&self, how: &Playing) {
        let repeats = self.live.borrow().as_ref().and_then(|live| live.part.video(&live.videos)).is_some_and(|(_, repeat)| repeat);
        match (self.part_on(), how) {
            (Some(Part::Ending), _) => self.end_live(),
            // One that repeats has no end of its own: it starts over.
            (Some(part), Playing::Ended) if repeats => self.put_on(part),
            (_, Playing::Ended) => self.put_on(Part::Room),
            _ => self.video_card.say("", &tr!("This video can't play"), &tr!("People watching see a black picture and don't hear the room")),
        }
    }

    /// The quality and the stream key, then the stream itself; `use_saved`
    /// takes the key from the keyring, when it is there.
    fn ask_live(&self, use_saved: bool) {
        // Already asked for, or a stream connects.
        if !self.btn_live.is_sensitive() {
            return;
        }
        self.btn_live.set_sensitive(false);
        let page = self.clone();
        let group = self.group.borrow().clone();
        super::run_in_background(
            // Without a keyring the key is asked for, and saving it says why it can't be kept.
            move || {
                let saved = if use_saved { crate::secrets::load_youtube_key().unwrap_or_default() } else { None };
                (saved, broadcast::offers_more())
            },
            move |(saved, offers_more)| {
                page.btn_live.set_sensitive(true);
                // Not another room than the one it was asked in.
                if group.is_none() || *page.group.borrow() != group {
                    return;
                }
                let (quality, videos) = {
                    let cfg = page.cfg.borrow();
                    (cfg.live_quality, cfg.live_videos.clone())
                };
                let asked = page.clone();
                live_dialog::ask(&page.toast, saved, quality, videos, offers_more, move |start| {
                    {
                        let mut cfg = asked.cfg.borrow_mut();
                        if offers_more {
                            cfg.live_quality = start.quality;
                        }
                        cfg.live_videos = start.videos.clone();
                        crate::config::save_or_warn(&cfg);
                    }
                    if *asked.group.borrow() == group {
                        asked.go_live(start);
                    }
                });
            },
        );
    }

    fn go_live(&self, start: live_dialog::Start) {
        // YouTube takes one stream per key: the one running makes room, and
        // the next goes on from the same part.
        let part = self.stop_live();
        if part.is_some() {
            self.went_live(false);
        }
        self.btn_live.set_sensitive(false);
        let page = self.clone();
        let (screens, group) = (self.stage.live_screens(), self.group.borrow().clone());
        let live_dialog::Start { key, new_key, quality, videos } = start;
        // Its video may have been taken off in the dialog.
        let part = part.filter(|part| *part == Part::Room || part.video(&videos).is_some()).unwrap_or(Part::Opening);
        super::run_in_background(
            move || Broadcast::youtube(&key, quality, screens).map(|live| (live, new_key.then_some(key))),
            move |r| {
                page.btn_live.set_sensitive(true);
                match r {
                    Ok((live, new_key)) => page.stream(live, new_key, quality, group, videos, part),
                    Err(e) => super::show_toast(&page.toast, &trf!("Could not go live: {error}", "error" => e), 6),
                }
            },
        );
    }

    /// Show the stage on the stream, as it changes, until the stream is
    /// stopped or fails. The room hears of it, and a `new_key` is kept, only
    /// once YouTube has taken a few seconds of it: a wrong key is refused
    /// right after connecting.
    fn stream(&self, live: Broadcast, mut new_key: Option<String>, quality: Quality, group: Option<String>, videos: Videos, part: Part) {
        // Left the room of `group` while it connected: the stream ends here.
        if group.is_none() || *self.group.borrow() != group {
            return;
        }
        // Two asked for at once: the last one stays.
        self.end_live();
        let live = Rc::new(live);
        let stream = live.clone();
        // The microphone, muted on the stream from its start, follows the room's at once.
        let mute = live.mic_mute();
        mute(self.btn_mute.is_active());
        let follow = self.btn_mute.connect_toggled(move |b| mute(b.is_active()));
        let mute_follow = std::mem::DropGuard::new((self.btn_mute.clone(), follow), |(button, id)| button.disconnect(id));
        self.stage.start_live();
        let page = self.clone();
        let mut look = None;
        let mut announced = false;
        let started = std::time::Instant::now();
        let mut pace = Pace::new(started);
        let mut sending = false;
        // The pictures move on the stream's own thread; this follows the room.
        let timer = glib::timeout_add_local(
            std::time::Duration::from_millis(250),
            move || {
                let _ = &mute_follow;
                if let Some(error) = live.failure() {
                    page.end_live();
                    page.stream_failed(&error);
                    return glib::ControlFlow::Break;
                }
                if let Some(how) = live.video().filter(|how| *how != Playing::Yes) {
                    page.video_stopped(&how);
                    if page.part_on().is_none() {
                        return glib::ControlFlow::Break;
                    }
                }
                if !announced && started.elapsed() >= LIVE_CONFIRMED_AFTER && live.sent() >= LIVE_CONFIRMED_BYTES {
                    announced = true;
                    room::set_live(true);
                    if let Some(key) = new_key.take() {
                        let toast = page.toast.clone();
                        super::run_in_background(
                            move || crate::secrets::save_youtube_key(&key).map_err(|e| e.to_string()),
                            move |saved| {
                                if let Err(e) = saved {
                                    super::show_toast(&toast, &trf!("Could not keep the stream key: {error}", "error" => e), 6);
                                }
                            },
                        );
                    }
                }
                let (tick, pictures) = (std::time::Instant::now(), live.pictures());
                if !sending {
                    // Pictures wait while it connects.
                    sending = live.sent() > 0;
                    pace = Pace { since: tick, pictures };
                }
                if let Some(slow) = pace.slow(tick, pictures, quality.fps()) {
                    if slow {
                        // The default is the lightest there is.
                        let change = (quality != Quality::default()).then(|| tr!("Change quality"));
                        page.slow_banner.set_button_label(change.as_deref());
                        let quality = live_dialog::quality_name(quality);
                        page.slow_banner.set_title(&if live.upload_behind() {
                            trf!("Your connection can't keep up with {quality}: people watching see the picture skip", "quality" => quality)
                        } else {
                            trf!("This computer can't keep up with {quality}: people watching see the picture skip", "quality" => quality)
                        });
                    }
                    page.slow_banner.set_revealed(slow);
                }
                let now = page.stage.live_look();
                if look.as_ref() != Some(&now) {
                    // Not drawn (no display yet): tried again on the next tick.
                    if let Some(scene) = page.stage.live_scene(&now) {
                        live.show(scene);
                        look = Some(now);
                    }
                }
                glib::ControlFlow::Continue
            },
        );
        *self.live.borrow_mut() = Some(Live { timer, stream, videos, part });
        set_live_look(&self.btn_live, true);
        self.put_on(part);
    }

    fn went_live(&self, on: bool) {
        set_live_look(&self.btn_live, on);
        room::set_live(on);
        if !on {
            self.stage.end_live();
        }
    }

    /// The stream ended on its own (a refused key, a dropped link): say why,
    /// with a way to paste another key.
    fn stream_failed(&self, error: &str) {
        let t = libadwaita::Toast::builder()
            .title(glib::markup_escape_text(&trf!("The YouTube stream stopped: {error}", "error" => error)).as_str())
            .button_label(tr!("Change key"))
            .timeout(0)
            .build();
        let page = self.clone();
        t.connect_button_clicked(move |_| page.ask_live(false));
        self.toast.add_toast(t);
    }

    /// Someone starts streaming the room: everyone learns they are on air.
    fn announce_streams(&self, members: &[MemberView]) {
        self.live_pill.set_visible(members.iter().any(|m| m.live));
        let now: std::collections::HashSet<String> =
            members.iter().filter(|m| m.live && !m.me).map(|m| m.ip.clone()).collect();
        let before = self.streaming.replace(now.clone());
        for m in members.iter().filter(|m| now.contains(&m.ip) && !before.contains(&m.ip)) {
            super::show_toast(&self.toast, &trf!("{user} is streaming the room live on YouTube", "user" => m.user), 8);
        }
    }

    /// Someone starts showing their screen: say so, with "Watch". A share
    /// that gives us control opens by itself.
    fn announce_shares(&self, members: &[MemberView]) {
        let offering: std::collections::HashSet<String> =
            members.iter().filter(|m| m.sharing && m.offers_control && !m.me).map(|m| m.ip.clone()).collect();
        let offered_before = self.offering.replace(offering.clone());
        for m in members.iter().filter(|m| offering.contains(&m.ip) && !offered_before.contains(&m.ip)) {
            self.watch_screen(&m.ip, &m.user);
        }
        let now: std::collections::HashSet<String> =
            members.iter().filter(|m| m.sharing && !m.me).map(|m| m.ip.clone()).collect();
        let before = self.sharing.replace(now.clone());
        for m in members.iter().filter(|m| now.contains(&m.ip) && !before.contains(&m.ip) && !offering.contains(&m.ip)) {
            let t = libadwaita::Toast::builder()
                .title(glib::markup_escape_text(&trf!("{user} is showing their screen", "user" => m.user)).as_str())
                .button_label(tr!("Watch"))
                .timeout(8)
                .build();
            let (page, ip, user) = (self.clone(), m.ip.clone(), m.user.clone());
            t.connect_button_clicked(move |_| page.watch_screen(&ip, &user));
            self.toast.add_toast(t);
        }
    }

    /// Someone else raised a hand: a short sound and a notice, once per raise.
    fn announce_hands(&self, members: &[MemberView]) {
        let now: std::collections::HashSet<String> =
            members.iter().filter(|m| m.hand.is_some() && !m.me).map(|m| m.ip.clone()).collect();
        let before = self.hands.replace(now.clone());
        let fresh_after = crate::remote::now_us().saturating_sub(HAND_NEWS_US);
        let mut raised = members
            .iter()
            .filter(|m| now.contains(&m.ip) && !before.contains(&m.ip) && m.hand.is_some_and(|since| since > fresh_after))
            .peekable();
        if raised.peek().is_none() {
            return;
        }
        let chime = gtk4::MediaFile::for_filename(super::sounds::HAND);
        chime.play();
        self.chime.replace(Some(chime));
        for m in raised {
            let t = libadwaita::Toast::builder()
                .title(glib::markup_escape_text(&trf!("{user} raised their hand", "user" => m.user)).as_str())
                .timeout(5)
                .build();
            self.toast.add_toast(t);
        }
    }

    /// `user`'s shared screen in its own window; its tile lets go meanwhile,
    /// so the sound doesn't come twice.
    fn watch_screen(&self, ip: &str, user: &str) {
        if let Some(open) = self.watched.borrow().get(ip).and_then(|w| w.upgrade()) {
            open.present();
            return;
        }
        let Some(group) = self.group.borrow().clone() else { return };
        let win = super::remote_ui::open_stage_viewer(ip, user, &group, &self.toast, self.stage.live_screens_of(ip));
        self.watched.borrow_mut().insert(ip.to_string(), win.downgrade());
        self.stage.pause_screen(ip);
        let (stage, watched, ip) = (self.stage.clone(), self.watched.clone(), ip.to_string());
        // The viewer closes itself with `close()`; it is never disposed while
        // its own handlers hold it, so `destroy` would not come.
        win.connect_close_request(move |_| {
            watched.borrow_mut().remove(&ip);
            // Its last frame leaves the stream; the tile brings the screen back.
            stage.forget_live_screen(&ip);
            stage.resume_screen(&ip);
            glib::Propagation::Proceed
        });
    }

    /// A viewer asks to control our screen.
    fn ask_control(&self, viewer: u64, user: &str) {
        let Some(win) = self.toolbar.root().and_downcast::<gtk4::Window>() else { return };
        let dlg = big_gtk_kit::alert::Alert::new(Some(&super::raise_for_unprompted(&win)), None, None);
        control_request(dlg.dialog(), user, crate::shortcut::end_access_keys().as_deref());
        dlg.add_response("deny", &tr!("Deny"));
        dlg.add_response("allow", &tr!("Allow"));
        dlg.set_response_appearance("allow", libadwaita::ResponseAppearance::Suggested);
        dlg.set_default_response(Some("deny"));
        dlg.set_close_response("deny");
        dlg.connect_response(None, move |_, r| {
            if r == "allow" {
                std::thread::spawn(move || room::stage::grant(viewer));
            } else {
                std::thread::spawn(move || room::stage::deny(viewer));
            }
        });
        // Unanswered for a while: no. An answered alert has already left its window.
        let d = dlg.downgrade();
        glib::timeout_add_seconds_local_once(60, move || {
            if let Some(d) = d.upgrade().filter(|d| d.parent().is_some()) {
                d.close();
            }
        });
        dlg.present();
    }
}

/// "Room familia", or "Call with bruna".
fn room_title(group: &str, call_with: Option<&str>) -> String {
    match call_with {
        Some(user) => trf!("Call with {user}", "user" => crate::chat::label(user)),
        None => trf!("Room {group}", "group" => group),
    }
}

/// The pages of [`ask_how_to_share`].
const SHOW: &str = "show";
const CONTROL: &str = "control";

/// Ask, over `parent`, whom to share the screen with: a page to show it, to
/// everyone in the room or one of `others` (ip, user, device), and a page to
/// let one of them use it. `on_share` gets the answer; nothing when the
/// question is dismissed. In a call (`in_call`) the screen has one viewer.
fn ask_how_to_share(
    parent: &impl IsA<gtk4::Widget>,
    others: Vec<(String, String, String)>,
    in_call: bool,
    on_share: impl FnOnce(Audience) + 'static,
) {
    let alert = big_gtk_kit::alert::Alert::new(Some(parent), None, None);
    let hero = super::alert_face::symbol("video-display-symbolic", super::alert_face::Tone::Plain);
    let content = super::alert_face::face(alert.dialog(), &hero, &tr!("Share your screen"), "");
    // No transition: after one, the stack cuts off its pages' shadows.
    let pages = gtk4::Stack::builder().vhomogeneous(false).build();

    let people: Vec<PersonRow> = others.iter().map(PersonRow::of).collect();
    let viewers = (!in_call).then(|| {
        let everyone = PersonRow::new("system-users-symbolic", &tr!("Everyone in the room"), &tr!("Also whoever joins later"));
        let only = others.iter().map(PersonRow::of);
        OneOf::new(std::iter::once(everyone).chain(only).collect(), Some(0))
    });
    let show = gtk4::Box::new(gtk4::Orientation::Vertical, 12);
    match &viewers {
        Some(viewers) => viewers.put_in(&show, &tr!("Who will see your screen")),
        None => show.append(&page_text(&tr!("The other person sees your screen and can't touch it."))),
    }
    // One person is the only choice; among several none is chosen for them.
    let controller = OneOf::new(people, (others.len() == 1).then_some(0));
    let control = gtk4::Box::new(gtk4::Orientation::Vertical, 12);
    control.append(&page_text(&tr!("The person you choose sees your screen and uses your mouse and keyboard. Nobody else sees it.")));
    controller.put_in(&control, &tr!("Who can use your mouse and keyboard"));
    pages.add_titled(&show, Some(SHOW), &tr!("Show screen"));
    pages.add_titled(&control, Some(CONTROL), &tr!("Remote access"));
    let tabs = big_gtk_kit::view_switcher::toggles_for(&pages, false);
    tabs.set_homogeneous(true);
    tabs.add_css_class("round");
    content.append(&tabs);
    content.append(&pages);

    alert.add_responses(&[("cancel", &tr!("Cancel")), ("share", &tr!("Share"))]);
    alert.dialog().set_response_appearance("share", libadwaita::ResponseAppearance::Suggested);
    alert.set_default_response(Some("share"));
    alert.dialog().set_close_response("cancel");
    // The button says what the page in front does, once its question has an answer.
    let refresh: Rc<dyn Fn()> = {
        let (dialog, pages, chosen) = (alert.dialog().downgrade(), pages.downgrade(), controller.chosen.clone());
        Rc::new(move || {
            let (Some(dialog), Some(pages)) = (dialog.upgrade(), pages.upgrade()) else { return };
            let controls = pages.visible_child_name().as_deref() == Some(CONTROL);
            dialog.set_response_label("share", &if controls { tr!("Give access") } else { tr!("Share") });
            dialog.set_response_enabled("share", !controls || chosen.get().is_some());
        })
    };
    {
        let refresh = refresh.clone();
        pages.connect_visible_child_notify(move |_| refresh());
    }
    controller.list.connect_row_activated(move |_, _| refresh());

    let pages = pages.downgrade();
    alert.choose(move |response| {
        if response != "share" {
            return;
        }
        let ip = |index: usize| others.get(index).map(|(ip, _, _)| ip.clone());
        let controls = pages.upgrade().is_some_and(|p| p.visible_child_name().as_deref() == Some(CONTROL));
        let audience = if controls {
            controller.chosen.get().and_then(ip).map(Audience::Controls)
        } else {
            match viewers.and_then(|v| v.chosen.get()) {
                None | Some(0) => Some(Audience::Everyone),
                Some(row) => ip(row - 1).map(Audience::Only),
            }
        };
        if let Some(audience) = audience {
            on_share(audience);
        }
    });
}

fn page_text(text: &str) -> gtk4::Label {
    gtk4::Label::builder().label(text).wrap(true).justify(gtk4::Justification::Center).css_classes(["dimmed"]).build()
}

/// Someone to pick in a [`OneOf`], with the check that shows they are picked.
struct PersonRow {
    row: libadwaita::ActionRow,
    mark: gtk4::Image,
}

impl PersonRow {
    fn new(icon: &str, title: &str, subtitle: &str) -> Self {
        let avatar = libadwaita::Avatar::new(32, None, false);
        avatar.set_icon_name(Some(icon));
        avatar.add_css_class("neutral");
        Self::with(&avatar, title, subtitle)
    }

    fn of((_, user, device): &(String, String, String)) -> Self {
        let avatar = libadwaita::Avatar::new(32, Some(user), true);
        crate::avatars::bind(&avatar, user);
        Self::with(&avatar, user, if device == user { "" } else { device })
    }

    fn with(avatar: &libadwaita::Avatar, title: &str, subtitle: &str) -> Self {
        let row = libadwaita::ActionRow::builder().use_markup(false).activatable(true).accessible_role(gtk4::AccessibleRole::Radio).build();
        row.set_title(title);
        row.set_subtitle(subtitle);
        row.add_prefix(avatar);
        let mark = gtk4::Image::builder().icon_name("object-select-symbolic").css_classes(["accent"]).build();
        row.add_suffix(&mark);
        Self { row, mark }
    }

    fn choose(&self, on: bool) {
        self.mark.set_opacity(if on { 1.0 } else { 0.0 });
        if on {
            self.row.add_css_class("chosen");
        } else {
            self.row.remove_css_class("chosen");
        }
        let checked = if on { gtk4::AccessibleTristate::True } else { gtk4::AccessibleTristate::False };
        self.row.update_state(&[gtk4::accessible::State::Checked(checked)]);
    }
}

/// A card of people of whom one is chosen, by the row's index.
struct OneOf {
    list: gtk4::ListBox,
    chosen: Rc<std::cell::Cell<Option<usize>>>,
}

impl OneOf {
    fn new(rows: Vec<PersonRow>, first: Option<usize>) -> Self {
        let list = super::alert_face::rows();
        for (index, person) in rows.iter().enumerate() {
            person.choose(first == Some(index));
            list.append(&person.row);
        }
        let chosen = Rc::new(std::cell::Cell::new(first));
        let current = chosen.clone();
        list.connect_row_activated(move |_, row| {
            let index = usize::try_from(row.index()).ok();
            current.set(index);
            for (i, person) in rows.iter().enumerate() {
                person.choose(index == Some(i));
            }
        });
        Self { list, chosen }
    }

    fn put_in(&self, page: &gtk4::Box, question: &str) {
        let label = gtk4::Label::builder().label(question).xalign(0.0).wrap(true).css_classes(["heading"]).build();
        big_gtk_kit::accessible::relate(&self.list, gtk4::AccessibleRelation::LabelledBy, &[label.upcast_ref()]);
        page.append(&label);
        page.append(&self.list);
    }
}

/// `user`'s request to control the screen, drawn into `dlg`, with `keys`
/// that take control back when they are bound.
fn control_request(dlg: &libadwaita::AlertDialog, user: &str, keys: Option<&str>) {
    let hero = super::alert_face::person(user, "input-mouse-symbolic", super::alert_face::Tone::Plain);
    let content = super::alert_face::face(
        dlg,
        &hero,
        &trf!("{user} wants to control your screen", "user" => user),
        &tr!("They'll be able to use your mouse and keyboard."),
    );
    if let Some(keys) = keys {
        let row = libadwaita::ActionRow::builder().use_markup(false).build();
        row.set_title(&tr!("To take control back"));
        row.set_subtitle(&tr!("At any time"));
        row.add_prefix(&gtk4::Image::from_icon_name("input-keyboard-symbolic"));
        let keys = keys_widget(keys);
        keys.set_valign(gtk4::Align::Center);
        row.add_suffix(&keys);
        let list = super::alert_face::rows();
        list.append(&row);
        content.append(&list);
    }
    let timeout = gtk4::Label::builder()
        .label(tr!("Unanswered, it's denied in 1 minute."))
        .wrap(true)
        .justify(gtk4::Justification::Center)
        .css_classes(["caption", "dimmed"])
        .build();
    content.append(&timeout);
}


/// `keys` as the desktop names them, drawn as key caps joined by "+"; as
/// text when they name no key GTK knows.
fn keys_widget(keys: &str) -> gtk4::Widget {
    // Key names are case-sensitive to GTK ("F12", but "space"), and desktops
    // write them either way.
    let parsed = |text: &str| {
        [Some(text.to_string()), accelerator_of(text), accelerator_of(&text.to_lowercase())]
            .into_iter()
            .flatten()
            .find_map(gtk4::accelerator_parse)
    };
    let shortcuts: Vec<_> = match parsed(keys) {
        Some(shortcut) => vec![shortcut],
        // One word that names no key shows the sentence, never fewer shortcuts.
        None => shortcut_words(keys).into_iter().map(parsed).collect::<Option<_>>().unwrap_or_default(),
    };
    if shortcuts.is_empty() {
        return gtk4::Label::new(Some(keys)).upcast();
    }
    // Alternatives that don't fit beside the row's title go to lines of their own.
    let caps = libadwaita::WrapBox::builder()
        .child_spacing(4)
        .line_spacing(4)
        .align(1.0)
        .accessible_role(gtk4::AccessibleRole::Label)
        .build();
    // The caps read as one label: the words between them are only drawn.
    let drawn = |label: &str, classes: &[&str]| {
        gtk4::Label::builder().label(label).css_classes(classes).accessible_role(gtk4::AccessibleRole::Presentation).build()
    };
    let mut spoken = Vec::new();
    for (index, (key, modifiers)) in shortcuts.into_iter().enumerate() {
        let shortcut = gtk4::Box::builder().spacing(4).accessible_role(gtk4::AccessibleRole::Presentation).build();
        if index > 0 {
            let or = drawn(&tr!("or"), &["dimmed"]);
            or.set_margin_end(4);
            shortcut.append(&or);
        }
        let label = gtk4::accelerator_get_label(key, modifiers);
        // GTK names the modifiers in the desktop's language; the key's own
        // name ends the label, and may itself be "+".
        let key_name = gtk4::accelerator_get_label(key, gtk4::gdk::ModifierType::empty());
        let modifier_names = label.strip_suffix(key_name.as_str()).unwrap_or_default();
        // A shortcut of modifiers alone has no key name.
        let names = modifier_names.split('+').chain([key_name.as_str()]).filter(|name| !name.is_empty());
        for (part, name) in names.enumerate() {
            if part > 0 {
                shortcut.append(&drawn("+", &["dimmed"]));
            }
            shortcut.append(&drawn(name, &["keycap", "heading"]));
        }
        caps.append(&shortcut);
        spoken.push(label.to_string());
    }
    caps.update_property(&[gtk4::accessible::Property::Label(&spoken.join(&format!(" {} ", tr!("or"))))]);
    caps.upcast()
}

/// The words of `keys` that name a shortcut: GNOME's portal puts them in a
/// translated sentence ("Pressione <Control><Alt>x", "Press A or B"). A key
/// without modifiers is only told apart from the sentence by coming last.
fn shortcut_words(keys: &str) -> Vec<&str> {
    // Sentence punctuation sticks to a word ("<Control><Alt>x,"); GTK names
    // the comma and period keys in words.
    let mut words = keys.split_whitespace().map(|word| word.trim_matches(|c: char| matches!(c, ',' | '.' | ';' | ':' | '"' | '(' | ')')));
    let shortcuts: Vec<&str> = words.clone().filter(|word| word.contains('<') || word.contains('+')).collect();
    if shortcuts.is_empty() {
        return words.next_back().into_iter().collect();
    }
    shortcuts
}

/// "Ctrl+Alt+X" in GTK's notation ("<Control><Alt>x"), when its modifiers are
/// known ones; GTK still has to know the key.
fn accelerator_of(label: &str) -> Option<String> {
    let (modifiers, key) = label.rsplit_once('+')?;
    let mut accelerator = String::new();
    for modifier in modifiers.split('+') {
        accelerator.push_str(match modifier.trim().to_ascii_lowercase().as_str() {
            "ctrl" | "control" => "<Control>",
            "alt" => "<Alt>",
            "shift" => "<Shift>",
            "super" | "meta" | "logo" => "<Super>",
            _ => return None,
        });
    }
    let key = key.trim();
    if key.is_empty() {
        return None;
    }
    accelerator.push_str(key);
    Some(accelerator)
}

/// A control under the stage: its icon over its name.
fn tool_content(icon: &str, label: &str) -> gtk4::Box {
    let content = gtk4::Box::new(gtk4::Orientation::Vertical, 4);
    content.append(&gtk4::Image::from_icon_name(icon));
    content.append(&gtk4::Label::new(Some(label)));
    content
}

/// [`tool_content`] updated in place, as [`super::room_stage::set_content`] does.
fn set_tool_content(b: &impl IsA<gtk4::Button>, icon: &str, label: &str) {
    let content = b.child().and_downcast::<gtk4::Box>();
    let image = content.as_ref().and_then(|c| c.first_child()).and_downcast::<gtk4::Image>();
    let text = content.as_ref().and_then(|c| c.last_child()).and_downcast::<gtk4::Label>();
    if let (Some(image), Some(text)) = (image, text) {
        image.set_icon_name(Some(icon));
        text.set_label(label);
    } else {
        b.set_child(Some(&tool_content(icon, label)));
    }
}

fn set_camera_look(b: &gtk4::ToggleButton) {
    let icon = if b.is_active() { "camera-web-symbolic" } else { "camera-disabled-symbolic" };
    set_tool_content(b, icon, &tr!("Camera"));
    set_on_look(b, b.is_active());
    b.set_tooltip_text(Some(&if b.is_active() { tr!("Turn off camera") } else { tr!("Turn on camera") }));
}

impl RoomsPage {
    /// Our camera off, or on with the camera and rate now picked. One switch
    /// at a time, so the last one asked is what holds.
    fn switch_camera(&self, on: bool) {
        self.camera_on.set(on);
        if self.camera_busy.get() {
            self.camera_again.set(true);
            return;
        }
        self.camera_busy.set(true);
        let path = self.camera_pick.picked();
        let light = self.cfg.borrow().camera_30_fps;
        let page = self.clone();
        self.btn_camera.set_sensitive(false);
        super::run_in_background(move || room::set_camera(on, path, light), move |r| {
            page.camera_busy.set(false);
            if page.camera_again.take() {
                page.switch_camera(page.camera_on.get());
                return;
            }
            page.btn_camera.set_sensitive(true);
            page.show_camera(room::camera_on());
            if let Err(e) = r {
                super::show_toast(&page.toast, &trf!("Could not turn on the camera: {error}", "error" => e), 6);
                page.load_cameras();
            }
        });
    }

    /// Our camera button as the room has it.
    fn show_camera(&self, on: bool) {
        self.camera_on.set(on);
        if self.btn_camera.is_active() != on {
            self.syncing.set(true);
            self.btn_camera.set_active(on);
            self.syncing.set(false);
            set_camera_look(&self.btn_camera);
        }
    }

    /// The microphones and cameras this computer has, now and as they come
    /// and go while we're in the room.
    fn watch_devices(&self) {
        let page = self.clone();
        super::run_in_background(DeviceWatch::open, move |monitor| {
            // Left the room meanwhile: nobody to tell.
            if page.group.borrow().is_some() {
                let changed = {
                    let page = page.clone();
                    move || page.load_devices()
                };
                *page.devices.borrow_mut() = monitor.and_then(|m| DeviceWatch::new(m, changed));
                page.load_devices();
            } else if let Some(monitor) = monitor {
                super::device_picker::stop(monitor);
            }
        });
    }

    fn load_devices(&self) {
        self.load_microphones();
        self.load_cameras();
    }

    fn load_microphones(&self) {
        let picker = self.mic_pick.clone();
        super::run_in_background(room::microphone::list, move |list| {
            let Ok(list) = list else { return };
            let several = list.len() > 1;
            let default = (None, tr!("System default"));
            let picked = picker.picked();
            picker.fill(std::iter::once(default).chain(list.into_iter().map(|m| (Some(m.source), m.name))).collect(), several);
            // Unplugged, the default takes its place. Still there, it is asked
            // for again: the sound server forgets a pick that was the default.
            if picked.is_some() {
                room::microphone::choose(picker.picked());
            }
        });
    }

    fn load_cameras(&self) {
        let page = self.clone();
        super::run_in_background(room::camera::devices, move |list| {
            let none = list.is_empty() && std::env::var_os("BIGLACE_FAKE_CAMERA").is_none();
            page.btn_camera.set_sensitive(!none && !page.camera_busy.get());
            if none {
                page.btn_camera.set_tooltip_text(Some(&tr!("No camera found on this computer")));
            } else {
                set_camera_look(&page.btn_camera);
            }
            let several = list.len() > 1;
            page.camera_pick.fill(list.into_iter().map(|d| (Some(d.path), d.name)).collect(), several);
            room::camera::choose(page.camera_pick.picked());
        });
    }
}

/// Our stream; with its timer removed, it ends.
struct Live {
    /// Follows the room, and holds the stream too.
    timer: glib::SourceId,
    stream: Rc<Broadcast>,
    videos: Videos,
    part: Part,
}

/// What our stream shows: the room, or one of the person's videos.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Part {
    Opening,
    Room,
    Intermission,
    Ending,
}

impl Part {
    /// The path of its video, and whether it repeats.
    fn video(self, videos: &Videos) -> Option<(&String, bool)> {
        match self {
            Self::Room => None,
            Self::Opening => videos.opening.as_ref().map(|path| (path, videos.repeat_opening)),
            Self::Intermission => videos.intermission.as_ref().map(|path| (path, true)),
            Self::Ending => videos.ending.as_ref().map(|path| (path, false)),
        }
    }
}

/// Whether the stream gets the pictures it should, looked at over [`PACE_WINDOW`].
struct Pace {
    since: std::time::Instant,
    pictures: u64,
}

/// Long enough that a moment's stall is no verdict.
const PACE_WINDOW: std::time::Duration = std::time::Duration::from_secs(10);

impl Pace {
    fn new(since: std::time::Instant) -> Self {
        Self { since, pictures: 0 }
    }

    /// At the end of each window: whether over a tenth of the `fps` a second
    /// are missing from `pictures`, the total so far.
    fn slow(&mut self, now: std::time::Instant, pictures: u64, fps: u32) -> Option<bool> {
        let passed = now.duration_since(self.since);
        if passed < PACE_WINDOW {
            return None;
        }
        let expected = passed.as_secs_f64() * f64::from(fps);
        let made = pictures.saturating_sub(self.pictures) as f64;
        *self = Self { since: now, pictures };
        Some(made < expected * 0.9)
    }
}

/// "Stream on YouTube", or "Stop streaming" while live.
fn set_live_look(b: &gtk4::Button, on: bool) {
    let (icon, label) = if on {
        ("media-playback-stop-symbolic", tr!("Stop streaming"))
    } else {
        ("media-record-symbolic", tr!("Stream on YouTube"))
    };
    super::room_stage::set_content(b, icon, &label);
}

/// The share button under the stage: blue while we show our screen.
fn set_share_look(b: &gtk4::Button, presenting: bool) {
    let label = if presenting { tr!("Sharing") } else { tr!("Share") };
    set_tool_content(b, "video-display-symbolic", &label);
    b.set_tooltip_text(Some(&if presenting {
        tr!("Stop showing your screen to the room")
    } else {
        tr!("Show your screen to everyone in the room")
    }));
    set_on_look(b, presenting);
}

/// Something switched on (camera, PC sound, sharing) wears the theme's accent.
fn set_on_look(b: &impl IsA<gtk4::Widget>, on: bool) {
    if on {
        b.add_css_class("suggested-action");
    } else {
        b.remove_css_class("suggested-action");
    }
}

fn set_hand_look(b: &gtk4::ToggleButton) {
    let label = if b.is_active() { tr!("Lower hand") } else { tr!("Raise hand") };
    set_tool_content(b, "org.communitybig.biglace-hand-symbolic", &label);
    set_on_look(b, b.is_active());
    b.set_tooltip_text(Some(&if b.is_active() { tr!("Lower your hand") } else { tr!("Ask to speak; it lowers once you talk") }));
}

fn set_mute_look(b: &gtk4::ToggleButton) {
    let (icon, label) = if b.is_active() {
        ("microphone-disabled-symbolic", tr!("Unmute"))
    } else {
        ("microphone-sensitivity-high-symbolic", tr!("Mute"))
    };
    set_tool_content(b, icon, &label);
    if b.is_active() {
        b.add_css_class("destructive-action");
    } else {
        b.remove_css_class("destructive-action");
    }
}

/// Holds the room's breakpoint without dropping the room's minimum size, as
/// libadwaita's bin does: a window allowed below it cuts the room off. The
/// minimum stays below the width that puts the chat beside the room, so the
/// breakpoint is still reached.
mod room_bin {
    use gtk4::{glib, prelude::*, subclass::prelude::*};
    use libadwaita::prelude::*;
    use libadwaita::subclass::prelude::*;

    mod imp {
        use super::*;

        #[derive(Default)]
        pub struct RoomBin;

        #[glib::object_subclass]
        impl ObjectSubclass for RoomBin {
            const NAME: &'static str = "BigLaceRoomBin";
            type Type = super::RoomBin;
            type ParentType = libadwaita::BreakpointBin;
        }

        impl ObjectImpl for RoomBin {}

        impl WidgetImpl for RoomBin {
            fn measure(&self, orientation: gtk4::Orientation, for_size: i32) -> (i32, i32, i32, i32) {
                let Some(child) = self.obj().child() else {
                    return (0, 0, -1, -1);
                };
                let (minimum, natural, _, _) = child.measure(orientation, for_size);
                (minimum, natural, -1, -1)
            }
        }

        impl BreakpointBinImpl for RoomBin {}
    }

    glib::wrapper! {
        pub struct RoomBin(ObjectSubclass<imp::RoomBin>)
            @extends libadwaita::BreakpointBin, gtk4::Widget,
            @implements gtk4::Accessible, gtk4::Buildable, gtk4::ConstraintTarget;
    }

    impl RoomBin {
        pub fn new(child: &impl IsA<gtk4::Widget>) -> Self {
            let bin: Self = glib::Object::new();
            // libadwaita warns about a breakpoint bin without a size request;
            // the child's minimum, always larger, is the one that holds.
            bin.set_size_request(1, 1);
            bin.set_child(Some(child));
            bin
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{accelerator_of, shortcut_words};

    /// Guards: regression: the portal names keys as text ("Ctrl+Alt+X"), which GTK's widgets don't read.
    /// The key keeps its case: GTK takes "F12" and "Print", not "f12" or "print".
    #[test]
    fn desktop_keys_to_accelerator() {
        let cases = [
            ("Ctrl+Alt+X", Some("<Control><Alt>X")),
            ("Control+Shift+F12", Some("<Control><Shift>F12")),
            ("Super+Print", Some("<Super>Print")),
            ("Meta + Alt + x", Some("<Super><Alt>x")),
            ("Ctrl+", None),
            ("Hyper+X", None),
            ("X", None),
            ("", None),
        ];
        for (label, expected) in cases {
            assert_eq!(accelerator_of(label).as_deref(), expected, "{label:?}");
        }
    }

    /// Guards: regression: GNOME's portal describes the keys in a sentence, which showed as raw text.
    #[test]
    fn shortcut_words_in_sentence() {
        let cases: [(&str, &[&str]); 6] = [
            ("Pressione <Control><Alt>x", &["<Control><Alt>x"]),
            ("Press <Super>a or <Alt>F4", &["<Super>a", "<Alt>F4"]),
            ("Ctrl+Alt+X", &["Ctrl+Alt+X"]),
            ("Pressione F12", &["F12"]),
            ("Press <Control><Alt>x, <Super>a.", &["<Control><Alt>x", "<Super>a"]),
            ("", &[]),
        ];
        for (keys, expected) in cases {
            assert_eq!(shortcut_words(keys), expected, "{keys:?}");
        }
    }

    /// A tenth missing over ten seconds is slow; the next window starts afresh.
    #[test]
    fn missing_pictures_read_slow() {
        let start = std::time::Instant::now();
        let after = |s: u64| start + std::time::Duration::from_secs(s);
        let mut pace = super::Pace::new(start);
        assert_eq!(pace.slow(after(9), 0, 60), None, "no verdict before the window ends");
        assert_eq!(pace.slow(after(10), 400, 60), Some(true));
        assert_eq!(pace.slow(after(20), 1000, 60), Some(false));
    }
}
