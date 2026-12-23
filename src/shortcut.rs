//! Global shortcuts, working while another program has the focus: mute the
//! microphone in a voice room (Ctrl+Alt+M) and end everyone's remote access
//! to this computer (Ctrl+Alt+X). Through the desktop's GlobalShortcuts
//! portal on Wayland (the person can change the keys in the desktop's
//! settings), grabbed on the root window on X11. Set up the first time a room
//! is joined or someone comes in; each does nothing when there is nothing to
//! mute or end.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{OnceLock, PoisonError, RwLock};

const TOGGLE_MUTE: &str = "toggle-mute";
const END_REMOTE_ACCESS: &str = "end-remote-access";

/// Where a press of End remote access goes: the main loop's receiver.
static END_ACCESS: OnceLock<async_channel::Sender<()>> = OnceLock::new();

/// The keys End remote access is bound to, as the desktop names them; they
/// change when the person rebinds them in the desktop's settings.
static END_ACCESS_KEYS: RwLock<Option<String>> = RwLock::new(None);

/// The keys that end remote access ("Ctrl+Alt+X", or as the desktop names
/// them); `None` until they are bound, and when they could not be.
pub fn end_access_keys() -> Option<String> {
    END_ACCESS_KEYS.read().unwrap_or_else(PoisonError::into_inner).clone()
}

#[cfg(target_os = "linux")]
fn set_end_access_keys(keys: Option<String>) {
    *END_ACCESS_KEYS.write().unwrap_or_else(PoisonError::into_inner) = keys;
}

/// Each press of End remote access, received on the main loop. Call once.
pub fn end_access_presses() -> async_channel::Receiver<()> {
    let (tx, rx) = async_channel::unbounded();
    let _ = END_ACCESS.set(tx);
    rx
}

fn pressed(id: &str) {
    match id {
        TOGGLE_MUTE => crate::room::toggle_mute(),
        END_REMOTE_ACCESS => {
            if let Some(tx) = END_ACCESS.get() {
                let _ = tx.send_blocking(());
            }
        }
        _ => {}
    }
}

/// Start listening (once).
pub fn ensure() {
    static STARTED: AtomicBool = AtomicBool::new(false);
    if STARTED.swap(true, Ordering::AcqRel) {
        return;
    }
    let _ = std::thread::Builder::new().name("biglace-shortcut".into()).spawn(|| {
        let result = if crate::remote::wayland_session() { portal() } else { x11() };
        if let Err(e) = result {
            crate::tailscale::dbg(&format!("no global shortcuts: {e}"));
        }
    });
}

#[cfg(target_os = "linux")]
fn portal() -> Result<(), String> {
    use ashpd::desktop::global_shortcuts::{GlobalShortcuts, NewShortcut};
    use ashpd::zbus::export::futures_core::Stream;
    use std::task::Poll;
    ashpd::zbus::block_on(async {
        // A connection of its own, registered as the app first: host
        // (non-Flatpak) apps have no app id otherwise, and the portal
        // refuses ("An app id is required").
        let conn = ashpd::zbus::Connection::session().await.map_err(|e| e.to_string())?;
        if let Ok(app_id) = ashpd::AppID::try_from(crate::APP_ID) {
            if let Err(e) = ashpd::register_host_app_with_connection(conn.clone(), app_id).await {
                crate::tailscale::dbg(&format!("can't register with the portal: {e}"));
            }
        }
        let mute = crate::tr!("Mute or unmute the microphone in a BigLace room");
        let end = crate::tr!("End everyone's remote access to this computer");
        approve_on_gnome(&[(TOGGLE_MUTE, &mute, "<Control><Alt>m"), (END_REMOTE_ACCESS, &end, "<Control><Alt>x")]);
        let gs = GlobalShortcuts::with_connection(conn).await.map_err(|e| e.to_string())?;
        let session = gs.create_session(Default::default()).await.map_err(|e| e.to_string())?;
        let shortcuts = [
            NewShortcut::new(TOGGLE_MUTE, mute).preferred_trigger("CTRL+ALT+m"),
            NewShortcut::new(END_REMOTE_ACCESS, end).preferred_trigger("CTRL+ALT+x"),
        ];
        let bound = gs
            .bind_shortcuts(&session, &shortcuts, None, Default::default())
            .await
            .map_err(|e| e.to_string())?
            .response()
            .map_err(|e| e.to_string())?;
        remember_end_keys(bound.shortcuts());
        let activated = gs.receive_activated().await.map_err(|e| e.to_string())?;
        let changed = gs.receive_shortcuts_changed().await.map_err(|e| e.to_string())?;
        let mut activated = std::pin::pin!(activated);
        let mut changed = Some(Box::pin(changed));
        enum Event {
            Activated(ashpd::desktop::global_shortcuts::Activated),
            Changed(ashpd::desktop::global_shortcuts::ShortcutsChanged),
        }
        loop {
            let event = std::future::poll_fn(|cx| {
                if let Poll::Ready(activated) = activated.as_mut().poll_next(cx) {
                    return Poll::Ready(activated.map(Event::Activated));
                }
                if let Some(stream) = changed.as_mut() {
                    match stream.as_mut().poll_next(cx) {
                        Poll::Ready(Some(change)) => return Poll::Ready(Some(Event::Changed(change))),
                        Poll::Ready(None) => changed = None,
                        Poll::Pending => {}
                    }
                }
                Poll::Pending
            })
            .await;
            match event {
                Some(Event::Activated(a)) => pressed(a.shortcut_id()),
                Some(Event::Changed(c)) => remember_end_keys(c.shortcuts()),
                None => return Ok(()),
            }
        }
    })
}

/// GNOME asks the person before binding an app's shortcuts it doesn't know
/// yet. Each of `shortcuts` (id, description, accelerator) it doesn't know is
/// written into its settings the way its dialog's Add does, so the portal
/// binds them without asking.
#[cfg(target_os = "linux")]
fn approve_on_gnome(shortcuts: &[(&str, &str, &str)]) {
    use gtk4::gio;
    // Another desktop can have GNOME's schemas installed without reading them.
    if crate::launchers::desktop_env() != crate::launchers::Desktop::Gnome {
        return;
    }
    let Some(source) = gio::SettingsSchemaSource::default() else { return };
    if source.lookup(GNOME_APPS_SCHEMA, true).is_none() || source.lookup(GNOME_APP_SCHEMA, true).is_none() {
        return;
    }
    let app = gio::Settings::with_path(GNOME_APP_SCHEMA, &gnome_app_path());
    let apps = gio::Settings::new(GNOME_APPS_SCHEMA);
    match add_to_gnome(&app, &apps, shortcuts) {
        // The portal's dialog reads them from another process.
        Ok(true) => gio::Settings::sync(),
        Ok(false) => {}
        Err(e) => crate::tailscale::dbg(&format!("can't add the shortcuts to GNOME's settings: {e}")),
    }
}

#[cfg(target_os = "linux")]
const GNOME_APPS_SCHEMA: &str = "org.gnome.settings-daemon.global-shortcuts";
#[cfg(target_os = "linux")]
const GNOME_APP_SCHEMA: &str = "org.gnome.settings-daemon.global-shortcuts.application";

#[cfg(target_os = "linux")]
fn gnome_app_path() -> String {
    format!("/org/gnome/settings-daemon/global-shortcuts/{}/", crate::APP_ID)
}

/// Adds to `app`'s saved shortcuts the ones it lacks, and BigLace to `apps`'
/// list; keys the person changed stay as they are. Whether anything was written.
#[cfg(target_os = "linux")]
fn add_to_gnome(
    app: &gtk4::gio::Settings,
    apps: &gtk4::gio::Settings,
    shortcuts: &[(&str, &str, &str)],
) -> Result<bool, gtk4::glib::BoolError> {
    use gtk4::gio::prelude::*;
    use gtk4::glib::{self, variant::ToVariant};
    let saved = app.value("shortcuts");
    let mut entries: Vec<glib::Variant> = saved.iter().collect();
    let mut added = false;
    for (id, description, accelerator) in shortcuts {
        if entries.iter().any(|entry| entry.child_value(0).str() == Some(*id)) {
            continue;
        }
        let properties = std::collections::HashMap::from([
            ("shortcuts".to_string(), vec![accelerator.to_string()].to_variant()),
            ("description".to_string(), description.to_variant()),
        ]);
        entries.push((id.to_string(), properties).to_variant());
        added = true;
    }
    if added {
        let entry_type = glib::VariantTy::new("(sa{sv})")?;
        app.set_value("shortcuts", &glib::Variant::array_from_iter_with_type(entry_type, entries))?;
    }
    let listed = apps.strv("applications");
    if listed.contains(crate::APP_ID) {
        return Ok(added);
    }
    let mut listed: Vec<&str> = listed.iter().map(|a| a.as_str()).collect();
    listed.push(crate::APP_ID);
    apps.set_strv("applications", listed.as_slice())?;
    Ok(true)
}

/// Keep the keys of End remote access as the portal names them now; none
/// when the person removed them.
#[cfg(target_os = "linux")]
fn remember_end_keys(shortcuts: &[ashpd::desktop::global_shortcuts::Shortcut]) {
    if let Some(shortcut) = shortcuts.iter().find(|s| s.id() == END_REMOTE_ACCESS) {
        let keys = shortcut.trigger_description();
        set_end_access_keys((!keys.is_empty()).then(|| keys.to_string()));
    }
}

#[cfg(target_os = "linux")]
fn x11() -> Result<(), String> {
    use x11rb::connection::Connection;
    use x11rb::protocol::xproto::{ConnectionExt as _, GrabMode, ModMask};
    use x11rb::protocol::Event;
    let (conn, screen) = x11rb::connect(None).map_err(|e| e.to_string())?;
    let root = conn.setup().roots[screen].root;
    let (min, max) = (conn.setup().min_keycode, conn.setup().max_keycode);
    let map = conn
        .get_keyboard_mapping(min, max - min + 1)
        .map_err(|e| e.to_string())?
        .reply()
        .map_err(|e| e.to_string())?;
    let per = usize::from(map.keysyms_per_keycode.max(1));
    // The key that types each letter, with Ctrl+Alt.
    let keycode_of = |keysym: u32| map.keysyms.chunks(per).position(|syms| syms.contains(&keysym)).map(|i| min + i as u8);
    let mut bound = Vec::new();
    for (id, keysym, keys) in [(TOGGLE_MUTE, 0x6d, "Ctrl+Alt+M"), (END_REMOTE_ACCESS, 0x78, "Ctrl+Alt+X")] {
        let Some(keycode) = keycode_of(keysym) else {
            crate::tailscale::dbg(&format!("no key for {keys}"));
            continue;
        };
        let base = ModMask::CONTROL | ModMask::M1;
        // Also with Num Lock / Caps Lock on: all four, or none held.
        let mut grabbed = Vec::new();
        for extra in [ModMask::from(0u16), ModMask::M2, ModMask::LOCK, ModMask::M2 | ModMask::LOCK] {
            let grab = conn.grab_key(true, root, base | extra, keycode, GrabMode::ASYNC, GrabMode::ASYNC);
            if grab.map_err(|e| e.to_string())?.check().is_err() {
                break;
            }
            grabbed.push(base | extra);
        }
        if grabbed.len() == 4 {
            if id == END_REMOTE_ACCESS {
                set_end_access_keys(Some(keys.to_string()));
            }
            bound.push((keycode, id));
        } else {
            crate::tailscale::dbg(&format!("{keys} is taken by another program"));
            for modifiers in grabbed {
                conn.ungrab_key(keycode, root, modifiers).map_err(|e| e.to_string())?;
            }
        }
    }
    if bound.is_empty() {
        return Err("every key is taken".into());
    }
    conn.flush().map_err(|e| e.to_string())?;
    loop {
        if let Event::KeyPress(k) = conn.wait_for_event().map_err(|e| e.to_string())? {
            if let Some((_, id)) = bound.iter().find(|(keycode, _)| *keycode == k.detail) {
                pressed(id);
            }
        }
    }
}

#[cfg(not(target_os = "linux"))]
fn portal() -> Result<(), String> {
    Err("not available here".into())
}

#[cfg(not(target_os = "linux"))]
fn x11() -> Result<(), String> {
    Err("not available here".into())
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use gtk4::gio::{self, prelude::*};
    use gtk4::glib;

    /// Guards: persisted format: the entries GNOME's own Add writes, kept and added to.
    #[test]
    fn gnome_gets_missing_shortcuts_once() {
        let Some(source) = gio::SettingsSchemaSource::default() else { return };
        if source.lookup(GNOME_APP_SCHEMA, true).is_none() {
            eprintln!("skipped: GNOME's global-shortcuts schemas aren't installed");
            return;
        }
        let backend = gio::memory_settings_backend_new();
        let app = gio::Settings::with_backend_and_path(GNOME_APP_SCHEMA, &backend, &gnome_app_path());
        let apps = gio::Settings::with_backend(GNOME_APPS_SCHEMA, &backend);
        // The person moved mute to Super+M earlier.
        let changed = glib::Variant::parse(
            Some(glib::VariantTy::new("a(sa{sv})").unwrap()),
            "[('toggle-mute', {'shortcuts': <['<Super>m']>, 'description': <'Mute'>})]",
        )
        .unwrap();
        app.set_value("shortcuts", &changed).unwrap();
        let ours = [(TOGGLE_MUTE, "Mute", "<Control><Alt>m"), (END_REMOTE_ACCESS, "End", "<Control><Alt>x")];

        assert!(add_to_gnome(&app, &apps, &ours).unwrap());
        let saved = app.value("shortcuts");
        let keys = |i: usize| -> (String, Vec<String>) {
            let entry = saved.child_value(i);
            let properties = entry.child_value(1).get::<std::collections::HashMap<String, glib::Variant>>().unwrap();
            let keys = properties.get("shortcuts").and_then(|k| k.get::<Vec<String>>());
            (entry.child_value(0).get::<String>().unwrap(), keys.unwrap())
        };
        assert_eq!(saved.n_children(), 2);
        assert_eq!(keys(0), (TOGGLE_MUTE.to_string(), vec!["<Super>m".to_string()]), "the person's keys stay");
        assert_eq!(keys(1), (END_REMOTE_ACCESS.to_string(), vec!["<Control><Alt>x".to_string()]));
        assert!(apps.strv("applications").iter().any(|a| a == crate::APP_ID));
        assert!(!add_to_gnome(&app, &apps, &ours).unwrap(), "nothing new the second time");
    }
}
