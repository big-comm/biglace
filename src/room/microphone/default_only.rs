//! Outside Linux the room listens to the system's default microphone, which
//! the person changes in the system's own settings.

use gstreamer as gst;

/// The element that listens to a microphone.
#[cfg(target_os = "windows")]
pub const SOURCE: &str = "wasapi2src low-latency=true";
/// The element that listens to a microphone.
#[cfg(target_os = "macos")]
pub const SOURCE: &str = "osxaudiosrc";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Microphone {
    pub name: String,
    pub source: String,
}

/// None to pick from: the list then offers the system's default alone.
pub fn list() -> Result<Vec<Microphone>, String> {
    Ok(Vec::new())
}

pub fn follow(_capture: &gst::Element) {}

pub fn choose(_source: Option<String>) {}
