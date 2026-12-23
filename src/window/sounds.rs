//! The system's own sounds for calls and rooms. One that is missing plays
//! nothing.

#[cfg(target_os = "linux")]
mod files {
    pub const INCOMING_CALL: &str = "/usr/share/sounds/freedesktop/stereo/phone-incoming-call.oga";
    pub const OUTGOING_CALL: &str = "/usr/share/sounds/freedesktop/stereo/phone-outgoing-calling.oga";
    pub const MESSAGE: &str = "/usr/share/sounds/freedesktop/stereo/message-new-instant.oga";
    pub const HAND: &str = "/usr/share/sounds/freedesktop/stereo/message.oga";
}

#[cfg(target_os = "windows")]
mod files {
    pub const INCOMING_CALL: &str = r"C:\Windows\Media\Ring01.wav";
    pub const OUTGOING_CALL: &str = r"C:\Windows\Media\Ring10.wav";
    pub const MESSAGE: &str = r"C:\Windows\Media\Windows Notify Messaging.wav";
    pub const HAND: &str = r"C:\Windows\Media\Windows Notify System Generic.wav";
}

#[cfg(target_os = "macos")]
mod files {
    pub const INCOMING_CALL: &str = "/System/Library/Sounds/Submarine.aiff";
    pub const OUTGOING_CALL: &str = "/System/Library/Sounds/Purr.aiff";
    pub const MESSAGE: &str = "/System/Library/Sounds/Tink.aiff";
    pub const HAND: &str = "/System/Library/Sounds/Glass.aiff";
}

pub use files::{HAND, INCOMING_CALL, MESSAGE, OUTGOING_CALL};
