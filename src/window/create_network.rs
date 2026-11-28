//! "Create my network": a four-page wizard that installs BigScale on the
//! person's own server ([`crate::server_setup`]) and then signs this computer in
//! as its administrator, the way "I'm the administrator" does.

use gtk4::{glib, prelude::*};
use libadwaita::prelude::*;
use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;

use crate::config;
use crate::panel::{self, PanelCredentials};
use crate::secrets;
use crate::server_setup::{self, Cancel, Created, SetupError, Target};
use crate::tr;
use crate::trf;

use super::dialogs::{
    apply_admin_sign_in, sanitize_hostname, sanitize_hostname_while_typing, validate_hostname,
    AdminSignIn,
};
use super::sidebar::Sidebar;

/// Stage IDs in the order they run: the installer's, then joining.
const STEPS: [&str; 9] = [
    "connect",
    "prepare",
    "docker",
    "firewall",
    "ports",
    "start",
    "certificate",
    "maintenance",
    "join",
];

fn step_title(id: &str) -> String {
    match id {
        "connect" => tr!("Connecting to the server"),
        "prepare" => tr!("Preparing the system"),
        "docker" => tr!("Installing Docker"),
        "firewall" => tr!("Opening the ports"),
        "ports" => tr!("Checking the ports from the internet"),
        "start" => tr!("Starting BigScale"),
        "certificate" => tr!("Getting the HTTPS certificate"),
        "maintenance" => tr!("Setting up updates and backups"),
        _ => tr!("Joining this computer to the network"),
    }
}

/// What went wrong and what to do about it, for a failure code.
fn explain(err: &SetupError) -> String {
    let detail = err.detail.as_str();
    match err.code.as_str() {
        "bad-ip" => trf!("“{address}” is not a public IPv4 address. Use the IP your provider shows for the server.", "address" => detail),
        "bad-user" => tr!("Type the user you log in to the server with, like root or ubuntu."),
        "no-ssh" => tr!("OpenSSH (the ssh command) is not installed on this computer."),
        "ssh-auth" => tr!("The server refused the login. Check the user and the password, or leave the password empty to use this computer's SSH key."),
        "unreachable" => tr!("Couldn't reach the server over SSH (port 22). Check the address and that the server is running."),
        "host-changed" => tr!("This server's identity changed since the last connection. If you reinstalled it, remove its line from BigLace's known_hosts file and try again."),
        "sudo-password" | "not-root" => tr!("This user needs a password to act as administrator. Log in as root, or with a user that has sudo without a password."),
        "unsupported-os" => trf!("BigScale needs Ubuntu 22.04 or newer, or Debian 12 or newer. The server said: {detail}", "detail" => detail),
        "dns" => tr!("The server's automatic address doesn't resolve yet. Wait a minute and try again."),
        "ports" => trf!("This computer can't reach the server on TCP {ports}. Open TCP 80 and 443 and UDP 3478 in your provider's firewall, for traffic from anywhere (on Oracle Cloud: the subnet's Security List, ingress from 0.0.0.0/0), then try again.", "ports" => detail),
        "certificate" => tr!("BigScale is running, but the internet can't reach it. Open TCP 80 and 443 and UDP 3478 in your provider's firewall (on Oracle Cloud: the subnet's Security List), then try again: the installation picks up where it stopped."),
        "cancelled" => tr!("Installation cancelled. Running it again picks up where it stopped."),
        "existing" => tr!("This server already has a BigScale network. Use “I'm the administrator” with its panel password."),
        "join" => trf!("The network is up, but this computer couldn't join it: {detail}. Try “I'm the administrator” on the start screen; the panel password is in your keyring.", "detail" => detail),
        _ => trf!("The installation stopped: {detail}", "detail" => if detail.is_empty() { err.code.as_str() } else { detail }),
    }
}

/// One row per stage on the progress page.
struct StepRows {
    rows: Vec<(libadwaita::ActionRow, gtk4::Stack)>,
}

impl StepRows {
    fn new(group: &libadwaita::PreferencesGroup) -> Self {
        let rows = STEPS
            .iter()
            .map(|id| {
                let row = libadwaita::ActionRow::builder()
                    .title(step_title(id))
                    .build();
                let mark = gtk4::Stack::new();
                mark.add_named(
                    &gtk4::Image::from_icon_name("content-loading-symbolic"),
                    Some("wait"),
                );
                mark.add_named(
                    &gtk4::Spinner::builder().spinning(true).build(),
                    Some("run"),
                );
                let ok = gtk4::Image::from_icon_name("object-select-symbolic");
                ok.add_css_class("success");
                mark.add_named(&ok, Some("done"));
                let bad = gtk4::Image::from_icon_name("dialog-error-symbolic");
                bad.add_css_class("error");
                mark.add_named(&bad, Some("failed"));
                row.add_prefix(&mark);
                row.add_css_class("dim-label");
                group.add(&row);
                (row, mark)
            })
            .collect();
        Self { rows }
    }

    fn reset(&self) {
        for (row, mark) in &self.rows {
            mark.set_visible_child_name("wait");
            row.add_css_class("dim-label");
        }
    }

    /// Mark `id` as running and every stage before it as done.
    fn start(&self, id: &str) {
        let Some(at) = STEPS.iter().position(|s| *s == id) else {
            return;
        };
        for (i, (row, mark)) in self.rows.iter().enumerate() {
            if i < at {
                mark.set_visible_child_name("done");
                row.remove_css_class("dim-label");
            } else if i == at {
                mark.set_visible_child_name("run");
                row.remove_css_class("dim-label");
            }
        }
    }

    /// Mark the running stage failed.
    fn fail(&self) {
        if let Some((_, mark)) = self
            .rows
            .iter()
            .find(|(_, m)| m.visible_child_name().as_deref() == Some("run"))
        {
            mark.set_visible_child_name("failed");
        }
    }

    fn finish(&self) {
        for (row, mark) in &self.rows {
            mark.set_visible_child_name("done");
            row.remove_css_class("dim-label");
        }
    }
}

fn page_box() -> gtk4::Box {
    gtk4::Box::builder()
        .orientation(gtk4::Orientation::Vertical)
        .spacing(18)
        .margin_top(24)
        .margin_bottom(24)
        .margin_start(24)
        .margin_end(24)
        .build()
}

fn heading(text: &str) -> gtk4::Label {
    let label = gtk4::Label::builder()
        .label(text)
        .xalign(0.0)
        .wrap(true)
        .build();
    label.add_css_class("title-2");
    label
}

fn sslip_host(address: &str) -> Option<String> {
    let ip: std::net::Ipv4Addr = address.trim().parse().ok()?;
    Some(format!("{}.sslip.io", ip.to_string().replace('.', "-")))
}

/// Page 1: what the person needs before starting.
fn intro_page() -> gtk4::Box {
    let intro = page_box();
    let icon = gtk4::Image::from_icon_name("network-server-symbolic");
    icon.set_pixel_size(64);
    icon.add_css_class("accent");
    intro.append(&icon);
    let big = gtk4::Label::new(Some(&tr!("Your own BigScale network")));
    big.add_css_class("title-1");
    big.set_wrap(true);
    intro.append(&big);
    let lead = gtk4::Label::builder()
        .label(tr!("BigLace installs everything on your server and joins this computer to the new network as its administrator. Then invite whoever you want."))
        .wrap(true)
        .justify(gtk4::Justification::Center)
        .build();
    lead.add_css_class("dim-label");
    intro.append(&lead);
    let needs = libadwaita::PreferencesGroup::builder()
        .title(tr!("What you need"))
        .build();
    for (icon_name, what, how) in [
        (
            "computer-symbolic",
            tr!("A server (VPS) with a public IP"),
            tr!("Ubuntu 22.04 or newer, or Debian 12"),
        ),
        (
            "dialog-password-symbolic",
            tr!("Administrator access over SSH"),
            tr!("The root user, or a user with sudo"),
        ),
        (
            "network-wired-symbolic",
            tr!("Ports open in the provider's panel"),
            tr!("TCP 80 and 443 · UDP 3478"),
        ),
    ] {
        let row = libadwaita::ActionRow::builder()
            .title(what)
            .subtitle(how)
            .build();
        row.add_prefix(&gtk4::Image::from_icon_name(icon_name));
        needs.add(&row);
    }
    intro.append(&needs);
    intro.append(&gtk4::LinkButton::with_label(
        "https://biglace.org/guide/",
        &tr!("No server yet? How to get a free one"),
    ));
    intro
}

/// Page 2: the fields that reach the server.
struct AccessPage {
    page: gtk4::Box,
    ip: libadwaita::EntryRow,
    user: libadwaita::EntryRow,
    pass: libadwaita::PasswordEntryRow,
    name: libadwaita::EntryRow,
}

fn access_page(cfg: &Rc<RefCell<config::Config>>) -> AccessPage {
    let access = page_box();
    access.append(&heading(&tr!("Server access")));
    let fields = libadwaita::PreferencesGroup::new();
    let e_ip = libadwaita::EntryRow::builder()
        .title(tr!("Public IP address"))
        .build();
    let e_user = libadwaita::EntryRow::builder()
        .title(tr!("User"))
        .text("root")
        .build();
    let e_pass = libadwaita::PasswordEntryRow::builder()
        .title(tr!("Password (empty: use your SSH key)"))
        .build();
    let e_name = libadwaita::EntryRow::builder()
        .title(tr!("This computer's name on the network"))
        .build();
    let saved_name = cfg.borrow().hostname.clone();
    e_name.set_text(&if saved_name.is_empty() {
        sanitize_hostname(&glib::host_name())
    } else {
        saved_name
    });
    e_name.connect_changed(|entry| {
        let clean = sanitize_hostname_while_typing(&entry.text());
        if clean != entry.text().as_str() {
            entry.set_text(&clean);
            entry.set_position(-1);
        }
    });
    for row in [
        e_ip.upcast_ref::<gtk4::Widget>(),
        e_user.upcast_ref(),
        e_pass.upcast_ref(),
        e_name.upcast_ref(),
    ] {
        fields.add(row);
    }
    access.append(&fields);
    let addr_group = libadwaita::PreferencesGroup::builder()
        .title(tr!("Your network's address"))
        .build();
    let addr_row = libadwaita::ActionRow::builder()
        .title(tr!("Type the server's IP above"))
        .subtitle(tr!("Made from the IP, with automatic HTTPS. It goes in the invites; nobody has to type it."))
        .build();
    addr_row.add_prefix(&gtk4::Image::from_icon_name("web-browser-symbolic"));
    addr_group.add(&addr_row);
    access.append(&addr_group);
    {
        let addr_row = addr_row.clone();
        e_ip.connect_changed(move |entry| match sslip_host(&entry.text()) {
            Some(host) => addr_row.set_title(&host),
            None => addr_row.set_title(&tr!("Type the server's IP above")),
        });
    }
    let note = gtk4::Label::builder()
        .label(tr!(
            "The password is only used to log in to the server now; it isn't kept."
        ))
        .wrap(true)
        .xalign(0.0)
        .build();
    note.add_css_class("caption");
    note.add_css_class("dim-label");
    access.append(&note);
    AccessPage {
        page: access,
        ip: e_ip,
        user: e_user,
        pass: e_pass,
        name: e_name,
    }
}

/// Page 3: the stages, and the error when one fails.
struct ProgressPage {
    page: gtk4::Box,
    steps: Rc<StepRows>,
    error: gtk4::Label,
}

fn progress_page() -> ProgressPage {
    let progress = page_box();
    progress.append(&heading(&tr!("Creating your network")));
    let wait_note = gtk4::Label::builder()
        .label(tr!("It takes a few minutes. Keep this window open."))
        .wrap(true)
        .xalign(0.0)
        .build();
    wait_note.add_css_class("dim-label");
    progress.append(&wait_note);
    let steps_group = libadwaita::PreferencesGroup::new();
    let steps = Rc::new(StepRows::new(&steps_group));
    progress.append(&steps_group);
    let error_label = gtk4::Label::builder()
        .wrap(true)
        .xalign(0.0)
        .selectable(true)
        .visible(false)
        .build();
    error_label.add_css_class("error");
    error_label.set_accessible_role(gtk4::AccessibleRole::Alert);
    progress.append(&error_label);
    ProgressPage {
        page: progress,
        steps,
        error: error_label,
    }
}

/// Page 4: the new network's address and what to do next.
struct DonePage {
    page: gtk4::Box,
    url_row: libadwaita::ActionRow,
    copy: gtk4::Button,
    phone: gtk4::Button,
    invite: gtk4::Button,
    panel: gtk4::Button,
}

fn done_page() -> DonePage {
    let done = page_box();
    let status = libadwaita::StatusPage::builder()
        .icon_name("emblem-ok-symbolic")
        .title(tr!("Your network is up!"))
        .description(tr!("This computer joined it as the administrator."))
        .build();
    status.add_css_class("compact");
    done.append(&status);
    let firewall = gtk4::Label::builder()
        .label(tr!(
            "The server's firewall is on: it lets in only SSH and BigScale's ports."
        ))
        .wrap(true)
        .justify(gtk4::Justification::Center)
        .build();
    firewall.add_css_class("dim-label");
    done.append(&firewall);
    let url_group = libadwaita::PreferencesGroup::new();
    let url_row = libadwaita::ActionRow::builder()
        .subtitle(tr!("The network's and the panel's address"))
        .build();
    url_row.set_title_selectable(true);
    let copy = gtk4::Button::builder()
        .icon_name("edit-copy-symbolic")
        .valign(gtk4::Align::Center)
        .tooltip_text(tr!("Copy"))
        .build();
    copy.add_css_class("flat");
    url_row.add_suffix(&copy);
    url_group.add(&url_row);
    done.append(&url_group);
    let after = gtk4::Box::new(gtk4::Orientation::Vertical, 8);
    let b_phone = gtk4::Button::with_label(&tr!("Connect a phone"));
    b_phone.add_css_class("suggested-action");
    b_phone.add_css_class("pill");
    let b_invite = gtk4::Button::with_label(&tr!("Invite someone"));
    b_invite.add_css_class("pill");
    let b_panel = gtk4::Button::with_label(&tr!("Open the panel in the browser"));
    b_panel.add_css_class("flat");
    after.append(&b_phone);
    after.append(&b_invite);
    after.append(&b_panel);
    done.append(&after);
    DonePage {
        page: done,
        url_row,
        copy,
        phone: b_phone,
        invite: b_invite,
        panel: b_panel,
    }
}

/// Sign this computer in as the new network's admin, the way "I'm the
/// administrator" does. The panel login is kept first, so a failed join still
/// leaves a way in.
async fn join_new_network(
    cfg: &Rc<RefCell<config::Config>>,
    sidebar: &Sidebar,
    created: &Created,
    hostname: &str,
) -> Result<(), String> {
    secrets::save(
        &created.panel_url,
        &created.admin_user,
        &created.admin_password,
    );
    let creds = PanelCredentials {
        url: created.panel_url.clone(),
        username: created.admin_user.clone(),
        password: created.admin_password.clone(),
        node: hostname.to_owned(),
        hostname: hostname.to_owned(),
    };
    let (reply_tx, reply_rx) = async_channel::bounded(1);
    std::thread::spawn(move || {
        let _ = reply_tx.send_blocking(panel::request_preauth(&creds).map_err(|e| e.to_string()));
    });
    let resp = reply_rx
        .recv()
        .await
        .unwrap_or_else(|e| Err(e.to_string()))?;
    let admin = AdminSignIn {
        panel_url: &created.panel_url,
        username: &created.admin_user,
        password: &created.admin_password,
    };
    apply_admin_sign_in(cfg, sidebar, &admin, hostname, &resp).map_err(|e| e.to_string())?;
    Ok(())
}

pub(super) fn show(
    parent: &libadwaita::ApplicationWindow,
    overlay: &libadwaita::ToastOverlay,
    cfg: &Rc<RefCell<config::Config>>,
    sidebar: &Sidebar,
) {
    let dlg = libadwaita::Window::builder()
        .transient_for(parent)
        .modal(true)
        .title(tr!("Create my network"))
        .default_width(560)
        .default_height(700)
        .build();
    super::dialogs::close_on_escape(&dlg);

    let title = libadwaita::WindowTitle::new(&tr!("Create my network"), "");
    let header = libadwaita::HeaderBar::new();
    header.set_title_widget(Some(&title));
    let back = gtk4::Button::from_icon_name("go-previous-symbolic");
    back.set_tooltip_text(Some(&tr!("Back")));
    header.pack_start(&back);

    let stack = gtk4::Stack::builder()
        .transition_type(gtk4::StackTransitionType::SlideLeftRight)
        .build();

    let intro = intro_page();
    let AccessPage {
        page: access,
        ip: e_ip,
        user: e_user,
        pass: e_pass,
        name: e_name,
    } = access_page(cfg);
    let ProgressPage {
        page: progress,
        steps,
        error: error_label,
    } = progress_page();
    let DonePage {
        page: done,
        url_row,
        copy,
        phone: b_phone,
        invite: b_invite,
        panel: b_panel,
    } = done_page();

    for (name, child) in [
        ("intro", &intro),
        ("access", &access),
        ("progress", &progress),
        ("done", &done),
    ] {
        let scroller = gtk4::ScrolledWindow::builder()
            .hscrollbar_policy(gtk4::PolicyType::Never)
            .propagate_natural_height(true)
            .child(
                &libadwaita::Clamp::builder()
                    .maximum_size(520)
                    .child(child)
                    .build(),
            )
            .build();
        stack.add_named(&scroller, Some(name));
    }

    let cancel = gtk4::Button::with_label(&tr!("Cancel"));
    let next = gtk4::Button::new();
    next.add_css_class("suggested-action");
    let actions = gtk4::Box::builder()
        .halign(gtk4::Align::End)
        .spacing(8)
        .margin_top(12)
        .margin_bottom(12)
        .margin_end(24)
        .build();
    actions.append(&cancel);
    actions.append(&next);

    let toolbar = libadwaita::ToolbarView::new();
    toolbar.add_top_bar(&header);
    toolbar.set_content(Some(&stack));
    toolbar.add_bottom_bar(&actions);
    dlg.set_content(Some(&toolbar));

    // Which page shows, and what the buttons say there.
    let show_page = {
        let (stack, title, back, next, actions) = (
            stack.clone(),
            title.clone(),
            back.clone(),
            next.clone(),
            actions.clone(),
        );
        move |name: &str| {
            stack.set_visible_child_name(name);
            let (n, primary) = match name {
                "intro" => (1, Some(tr!("Continue"))),
                "access" => (2, Some(tr!("Create network"))),
                "progress" => (3, None),
                _ => (4, None),
            };
            title.set_subtitle(&trf!("Step {n} of 4", "n" => n));
            back.set_visible(name == "access");
            // While installing, only Cancel stays: it stops the installation.
            actions.set_visible(name != "done");
            next.set_visible(primary.is_some());
            if let Some(label) = primary {
                next.set_label(&label);
            }
        }
    };
    let show_page = Rc::new(show_page);
    show_page("intro");

    let busy = Rc::new(std::cell::Cell::new(false));
    dlg.connect_close_request({
        let busy = busy.clone();
        move |_| {
            if busy.get() {
                glib::Propagation::Stop
            } else {
                glib::Propagation::Proceed
            }
        }
    });
    // The installation in progress, so Cancel can stop it.
    let running: Rc<RefCell<Option<Arc<Cancel>>>> = Rc::default();
    cancel.connect_clicked({
        let (dlg, running) = (dlg.downgrade(), running.clone());
        move |button| match running.borrow().as_ref() {
            Some(stop) => {
                button.set_sensitive(false);
                stop.cancel();
            }
            None => {
                if let Some(dlg) = dlg.upgrade() {
                    dlg.close();
                }
            }
        }
    });
    back.connect_clicked({
        let (show_page, stack) = (show_page.clone(), stack.clone());
        // From a failed installation, back means "fix the access details".
        move |_| match stack.visible_child_name().as_deref() {
            Some("progress") => show_page("access"),
            _ => show_page("intro"),
        }
    });

    let panel_url = Rc::new(RefCell::new(String::new()));
    {
        let (stack, show_page, steps, error_label) = (
            stack.clone(),
            show_page.clone(),
            steps.clone(),
            error_label.clone(),
        );
        let (e_ip, e_user, e_pass, e_name) =
            (e_ip.clone(), e_user.clone(), e_pass.clone(), e_name.clone());
        let (cfg, sidebar, parent, overlay, url_row) = (
            cfg.clone(),
            sidebar.clone(),
            parent.clone(),
            overlay.clone(),
            url_row.clone(),
        );
        let (busy, panel_url, back) = (busy.clone(), panel_url.clone(), back.clone());
        let (running, cancel) = (running.clone(), cancel.clone());
        next.connect_clicked(move |_| {
            if stack.visible_child_name().as_deref() == Some("intro") {
                show_page("access");
                e_ip.grab_focus();
                return;
            }
            let hostname = e_name.text().to_string();
            if let Err(message) = validate_hostname(&hostname) {
                super::show_toast(&overlay, &message, 4);
                return;
            }
            if sslip_host(&e_ip.text()).is_none() {
                super::show_toast(
                    &overlay,
                    &explain(&SetupError {
                        code: "bad-ip".into(),
                        detail: e_ip.text().to_string(),
                    }),
                    5,
                );
                return;
            }
            let target = Target {
                address: e_ip.text().to_string(),
                user: e_user.text().to_string(),
                password: e_pass.text().to_string(),
            };
            e_pass.set_text("");
            steps.reset();
            error_label.set_visible(false);
            show_page("progress");
            busy.set(true);

            let (tx, rx) =
                async_channel::unbounded::<Result<String, Result<Created, SetupError>>>();
            let stop = Arc::new(Cancel::default());
            *running.borrow_mut() = Some(stop.clone());
            std::thread::spawn(move || {
                let progress = |id: &str| {
                    let _ = tx.send_blocking(Ok(id.to_owned()));
                };
                let result = server_setup::install(&target, &progress, &stop);
                let _ = tx.send_blocking(Err(result));
            });

            let (steps, error_label, show_page, busy) = (
                steps.clone(),
                error_label.clone(),
                show_page.clone(),
                busy.clone(),
            );
            let (running, cancel) = (running.clone(), cancel.clone());
            let (cfg, sidebar, parent, url_row, panel_url, back) = (
                cfg.clone(),
                sidebar.clone(),
                parent.clone(),
                url_row.clone(),
                panel_url.clone(),
                back.clone(),
            );
            glib::spawn_future_local(async move {
                let ended = || {
                    running.borrow_mut().take();
                    cancel.set_sensitive(true);
                    busy.set(false);
                };
                let fail = |err: SetupError| {
                    ended();
                    steps.fail();
                    error_label.set_text(&explain(&err));
                    error_label.set_visible(true);
                    // Back leads to the access page: fix the address or the
                    // login, or try again once the ports are open.
                    back.set_visible(true);
                };
                while let Ok(message) = rx.recv().await {
                    match message {
                        Ok(id) => steps.start(&id),
                        Err(Err(err)) => return fail(err),
                        Err(Ok(created)) => {
                            if created.admin_password.is_empty() {
                                return fail(SetupError {
                                    code: "existing".into(),
                                    detail: created.panel_url,
                                });
                            }
                            steps.start("join");
                            if let Err(detail) =
                                join_new_network(&cfg, &sidebar, &created, &hostname).await
                            {
                                return fail(SetupError {
                                    code: "join".into(),
                                    detail,
                                });
                            }
                            super::join_dialog::start_connecting(&parent, &sidebar);
                            ended();
                            steps.finish();
                            url_row.set_title(&created.panel_url);
                            *panel_url.borrow_mut() = created.panel_url;
                            show_page("done");
                            return;
                        }
                    }
                }
            });
        });
    }

    copy.connect_clicked({
        let panel_url = panel_url.clone();
        let overlay = overlay.clone();
        move |button| {
            button.clipboard().set_text(&panel_url.borrow());
            super::show_toast(&overlay, &tr!("Address copied"), 2);
        }
    });
    for (button, action) in [
        (&b_phone, "win.pair-phone"),
        (&b_invite, "win.invite-person"),
    ] {
        let parent = parent.downgrade();
        let dlg = dlg.downgrade();
        button.connect_clicked(move |_| {
            if let Some(dlg) = dlg.upgrade() {
                dlg.close();
            }
            if let Some(parent) = parent.upgrade() {
                gtk4::prelude::WidgetExt::activate_action(&parent, action, None).ok();
            }
        });
    }
    b_panel.connect_clicked({
        let dlg = dlg.downgrade();
        move |_| {
            let Some(dlg) = dlg.upgrade() else { return };
            gtk4::UriLauncher::new(&panel_url.borrow()).launch(
                Some(&dlg),
                gtk4::gio::Cancellable::NONE,
                |_| {},
            );
        }
    });

    dlg.present();
}
