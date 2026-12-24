//! What the main window gives back while it is hidden in the tray.
//!
//! Hiding a GTK window keeps its renderer: compiled shaders, glyph atlases and
//! textures, more memory than everything else BigLace needs in the background.

use std::time::Duration;

use big_gtk_kit::timer::OnceTimer;
use gtk4::prelude::*;

/// A window reopened within this time comes back without rebuilding its renderer.
const GRACE: Duration = Duration::from_secs(3);

/// Frees the renderer of `win` once it has stayed hidden for [`GRACE`]; showing
/// the window builds it again.
pub fn release_while_hidden(win: &libadwaita::ApplicationWindow) {
    let release = OnceTimer::new();
    win.connect_visible_notify(move |win| {
        if win.is_visible() {
            release.cancel();
            return;
        }
        let win = win.downgrade();
        release.arm(GRACE, move || {
            let Some(win) = win.upgrade() else { return };
            WidgetExt::unrealize(&win);
            return_free_memory();
        });
    });
}

/// Hands freed pages back to the system, which glibc does only when asked.
///
/// Worth repeating while hidden: GTK drops the renderer's shaders up to a minute
/// after its last frame, and a call's audio threads keep freeing.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
pub fn return_free_memory() {
    unsafe extern "C" {
        fn malloc_trim(pad: usize) -> std::ffi::c_int;
    }
    // SAFETY: malloc_trim takes no pointer and may be called from any thread.
    unsafe {
        malloc_trim(0);
    }
}

#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
pub fn return_free_memory() {}
