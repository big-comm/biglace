//! Global shortcuts, working while another program has the focus: mute the
//! microphone in a voice room (Ctrl+Alt+M) and end everyone's remote access
//! to this computer (Ctrl+Alt+X). Through the desktop's GlobalShortcuts
//! portal on Wayland (the desktop may ask once, and lets the person change
//! the keys), grabbed on the root window on X11. Set up the first time a room
//! is joined or someone comes in; each does nothing when there is nothing to
//! mute or end.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;

const TOGGLE_MUTE: &str = "toggle-mute";
const END_REMOTE_ACCESS: &str = "end-remote-access";

/// Where a press of End remote access goes: the main loop's receiver.
static END_ACCESS: OnceLock<async_channel::Sender<()>> = OnceLock::new();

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
        let gs = GlobalShortcuts::with_connection(conn).await.map_err(|e| e.to_string())?;
        let session = gs.create_session(Default::default()).await.map_err(|e| e.to_string())?;
        let shortcuts = [
            NewShortcut::new(TOGGLE_MUTE, crate::tr!("Mute or unmute the microphone in a BigLace room"))
                .preferred_trigger("CTRL+ALT+m"),
            NewShortcut::new(END_REMOTE_ACCESS, crate::tr!("End everyone's remote access to this computer"))
                .preferred_trigger("CTRL+ALT+x"),
        ];
        gs.bind_shortcuts(&session, &shortcuts, None, Default::default())
            .await
            .map_err(|e| e.to_string())?
            .response()
            .map_err(|e| e.to_string())?;
        let activated = gs.receive_activated().await.map_err(|e| e.to_string())?;
        let mut activated = std::pin::pin!(activated);
        while let Some(a) = std::future::poll_fn(|cx| activated.as_mut().poll_next(cx)).await {
            pressed(a.shortcut_id());
        }
        Ok(())
    })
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
