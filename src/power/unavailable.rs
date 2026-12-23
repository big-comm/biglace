//! Power actions need BigLace's helper, which is Linux's own (see `power.rs`):
//! this computer announces none and refuses one asked for anyway.

/// Announced in `/v1/hello` by the computers that can do it.
pub const CAPABILITY: &str = "power";

pub fn available() -> bool {
    false
}

fn refused() -> Result<(), String> {
    Err(crate::tr!("this computer can't restart remotely (BigLace's helper isn't installed)"))
}

pub fn prepare_restart(_login: &str, _device: &str) -> Result<(), String> {
    refused()
}

pub fn reboot_now() -> Result<(), String> {
    refused()
}

pub fn restart_session(_login: &str, _device: &str) -> Result<(), String> {
    refused()
}

pub fn shutdown() -> Result<(), String> {
    refused()
}

/// Nobody comes back from a restart that can't be asked for.
pub fn resume_allows(_login: &str, _device: &str) -> bool {
    false
}

pub fn after_start() {}

pub fn session_started(_login: &str, _device: &str) {}

pub fn session_ended(_login: &str, _device: &str) {}

pub fn screen_locked_blocks_remote() -> bool {
    false
}
