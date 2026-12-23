//! Which microphone the room and the stream listen to: the system's default,
//! or one the person picked while BigLace runs.

use std::sync::Mutex;

use gstreamer as gst;
use gstreamer::prelude::*;
use serde::Deserialize;

/// The element that listens to a microphone.
pub const SOURCE: &str = "pulsesrc";
/// What Pulse calls whichever source is the default.
const DEFAULT: &str = "@DEFAULT_SOURCE@";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Microphone {
    pub name: String,
    /// Its source in the sound server.
    pub source: String,
}

struct Pick {
    source: Option<String>,
    /// The captures listening now, which move along with the pick.
    open: Vec<gst::glib::WeakRef<gst::Element>>,
}

/// Never held while the sound server is asked something.
static PICK: Mutex<Pick> = Mutex::new(Pick { source: None, open: Vec::new() });

/// Held while captures move, taken before [`PICK`]: the latest pick lands last.
static MOVING: Mutex<()> = Mutex::new(());

#[derive(Deserialize)]
struct Source {
    name: String,
    description: String,
    active_port: Option<String>,
    ports: Vec<Port>,
    properties: std::collections::HashMap<String, serde_json::Value>,
}

#[derive(Deserialize)]
struct Port {
    name: String,
    availability: String,
}

impl Source {
    /// Something to speak into: no speaker's monitor, no filter the sound
    /// server puts before the microphones by itself, nothing unplugged.
    fn is_microphone(&self) -> bool {
        let is = |key: &str, value: &str| self.properties.get(key).and_then(|v| v.as_str()) == Some(value);
        let unplugged = self.ports.iter().any(|p| Some(&p.name) == self.active_port.as_ref() && p.availability == "not available");
        !is("device.class", "monitor") && !is("filter.smart", "true") && !unplugged
    }
}

fn microphones(sources: &str) -> Result<Vec<Microphone>, serde_json::Error> {
    let sources: Vec<Source> = serde_json::from_str(sources)?;
    Ok(sources.into_iter().filter(Source::is_microphone).map(|s| Microphone { name: s.description, source: s.name }).collect())
}

/// The microphones plugged in. Blocking.
pub fn list() -> Result<Vec<Microphone>, String> {
    crate::subprocess::stdout("pactl", ["-f", "json", "list", "sources"], std::time::Duration::from_secs(5))
        .and_then(|json| microphones(&json).map_err(|e| e.to_string()))
        .inspect_err(|e| crate::tailscale::dbg(&format!("room: microphones not listed: {e}")))
}

/// `capture` (a `pulsesrc` not started yet) listens to the microphone picked,
/// and to the next one picked while it runs. Blocking.
pub fn follow(capture: &gst::Element) {
    let Ok(_moving) = MOVING.lock() else { return };
    // The sound server would open the last one picked again, days later, with
    // the list showing the system's default.
    capture.set_property("stream-properties", gst::Structure::builder("props").field("state.restore-target", "false").build());
    let Ok(mut pick) = PICK.lock() else { return };
    pick.open.retain(|open| open.upgrade().is_some());
    pick.open.push(capture.downgrade());
    let source = pick.source.clone();
    drop(pick);
    // One unplugged since would not open: the default does.
    if let Some(source) = source.filter(|s| list().map_or(true, |plugged| plugged.iter().any(|m| m.source == *s))) {
        capture.set_property("device", source);
    }
}

/// Listen to `source` from now on (`None`: the system's default).
pub fn choose(source: Option<String>) {
    if let Ok(mut pick) = PICK.lock() {
        pick.source = source;
    }
    std::thread::spawn(move_captures);
}

/// Moves what listens now to the latest pick. Blocking.
fn move_captures() {
    let Ok(_moving) = MOVING.lock() else { return };
    let Ok(pick) = PICK.lock() else { return };
    let source = pick.source.clone();
    let open: Vec<gst::Element> = pick.open.iter().filter_map(gst::glib::WeakRef::upgrade).collect();
    drop(pick);
    for capture in open {
        capture.set_property("device", source.as_deref().unwrap_or(DEFAULT));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// As `pactl` lists a notebook with an echo-cancelling filter and no headset.
    #[test]
    fn only_plugged_microphones_listed() {
        let source = |name: &str, port: &str, properties: &str| {
            format!(r#"{{"name":"{name}","description":"{name}","active_port":"p","ports":[{{"name":"p","availability":"{port}"}}],"properties":{{{properties}}}}}"#)
        };
        let sources = [
            source("speaker.monitor", "availability unknown", r#""device.class":"monitor""#),
            source("headset", "not available", r#""device.class":"sound""#),
            source("built-in", "availability unknown", r#""device.class":"sound""#),
            source("usb", "available", r#""device.class":"sound""#),
            r#"{"name":"echo-cancel","description":"echo-cancel","active_port":null,"ports":[],"properties":{"filter.smart":"true"}}"#.to_owned(),
            r#"{"name":"phone","description":"phone","active_port":null,"ports":[],"properties":{}}"#.to_owned(),
        ];
        let found: Vec<String> = microphones(&format!("[{}]", sources.join(","))).unwrap().into_iter().map(|m| m.source).collect();
        assert_eq!(found, ["built-in", "usb", "phone"]);
    }
}
