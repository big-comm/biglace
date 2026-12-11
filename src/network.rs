//! Which BigScale network the data on this computer belongs to. A person can
//! move between networks (their own, a friend's), and account names are per
//! network: what was kept in one (conversations, favorites, remembered
//! permissions, how to wake a device, photos) must not show in another.
//! The data at the usual places is the current network's; joining another
//! parks it under the network it belongs to and brings back what that one
//! had. Nothing is deleted.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use serde::Deserialize;

use crate::config::Config;

/// Plenty for the control server's key document (about 160 bytes).
const MAX_KEY_RESPONSE: u64 = 4096;
/// How long a server that did not say its key waits before it is asked again.
const RETRY: Duration = Duration::from_secs(60);

/// The network the control server at `server_url` runs: the start of its
/// key, the same at every address it answers on. Blocking.
pub fn resolve(server_url: &str) -> Result<String> {
    // Headscale refuses capability versions older than the clients it
    // supports; a newer one gets the same answer.
    let url = format!("{}/key?v=999", server_url.trim_end_matches('/'));
    let response = crate::panel::shared_agent()?
        .get(&url)
        .call()
        .context("ask the server for its key")?;
    let mut body = String::new();
    response
        .into_reader()
        .take(MAX_KEY_RESPONSE)
        .read_to_string(&mut body)
        .context("read the server key")?;
    id_of(&body)
}

/// The network id in the control server's `/key` answer.
fn id_of(body: &str) -> Result<String> {
    #[derive(Deserialize)]
    struct Key {
        #[serde(rename = "publicKey")]
        public_key: String,
    }
    let key: Key = serde_json::from_str(body).context("not a server key")?;
    match key.public_key.strip_prefix("mkey:") {
        Some(hex)
            if hex.len() == 64 && hex.bytes().all(|c| matches!(c, b'0'..=b'9' | b'a'..=b'f')) =>
        {
            Ok(hex[..16].to_string())
        }
        _ => bail!("not a server key"),
    }
}

/// [`resolve`] once per server, again [`RETRY`] after a failure. Blocking:
/// from the refresh worker.
pub fn network_of(server_url: &str) -> Option<String> {
    struct Asked {
        server: String,
        network: Option<String>,
        failed: Option<Instant>,
    }
    static ASKED: Mutex<Option<Asked>> = Mutex::new(None);
    let mut asked = ASKED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(a) = asked.as_ref().filter(|a| a.server == server_url) {
        if a.network.is_some() || a.failed.is_some_and(|t| t.elapsed() < RETRY) {
            return a.network.clone();
        }
    }
    let network = resolve(server_url)
        .inspect_err(|e| {
            crate::tailscale::dbg(&format!("network: {server_url} did not say its key: {e:#}"))
        })
        .ok();
    let failed = network.is_none().then(Instant::now);
    *asked = Some(Asked {
        server: server_url.to_string(),
        network: network.clone(),
        failed,
    });
    network
}

/// Where `live` (a file or folder) waits while `network` isn't the current one.
pub fn parked(live: &Path, network: &str) -> PathBuf {
    let name = live.file_name().unwrap_or_default();
    live.with_file_name("parked").join(network).join(name)
}

/// Park `live` under network `old` and bring back what `new` kept there.
pub fn swap(live: &Path, old: &str, new: &str) {
    move_to(live, &parked(live, old));
    move_to(&parked(live, new), live);
}

/// Move `from` to `to`, unless there's nothing to move or `to` is taken:
/// nothing is ever written over.
pub fn move_to(from: &Path, to: &Path) {
    if from.symlink_metadata().is_err() || to.symlink_metadata().is_ok() {
        return;
    }
    if let Some(dir) = to.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if let Err(e) = big_os_kit::file_io::rename_no_replace(from, to) {
        crate::tailscale::dbg(&format!(
            "network: could not move {} to {}: {e}",
            from.display(),
            to.display()
        ));
    }
}

/// Make `new` the current network: what `cfg` and the stores keep for the
/// current one is parked, and `new`'s comes back. Data from before networks
/// were told apart belongs to the first network known. Main thread (photos
/// live there); `cfg` is saved first, so a crash midway leaves both
/// networks' data showing, never lost.
pub fn enter(cfg: &mut Config, new: &str) -> Result<()> {
    let old = cfg.network.clone();
    let mut next = cfg.clone();
    next.network = new.to_string();
    if !old.is_empty() {
        next.park_network(&old, new);
    }
    crate::config::save(&next)?;
    *cfg = next;
    if old.is_empty() {
        return Ok(());
    }
    crate::chat::switch_network(&old, new);
    crate::access::switch_network(&old, new);
    crate::wake::switch_network(&old, new);
    crate::avatars::switch_network(&old, new);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn server_key_names_network() {
        // Shaped as Headscale answers: a zero legacy key, then the Noise key.
        let key = format!("5e2060ba150b5913{}", "a4".repeat(24));
        let answer = |public: &str| format!(r#"{{"legacyPublicKey":"mkey:{}","publicKey":"{public}"}}"#, "0".repeat(64));
        assert_eq!(id_of(&answer(&format!("mkey:{key}"))).ok().as_deref(), Some("5e2060ba150b5913"));
        let refused = [
            String::new(),
            "{}".to_string(),
            "unsupported client version".to_string(),
            answer(&key),
            answer("mkey:5e2060ba"),
            answer(&format!("mkey:{}", key.to_uppercase())),
            answer(&format!("mkey:{}x", "../".repeat(21))),
        ];
        for bad in &refused {
            assert!(id_of(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn swap_parks_and_returns() {
        let dir = std::env::temp_dir().join(format!("biglace-network-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("scratch dir");
        let live = dir.join("rules.json");
        std::fs::write(&live, "a").expect("write");
        swap(&live, "aaaa", "bbbb");
        assert!(!live.exists(), "b had nothing: starts empty");
        std::fs::write(&live, "b").expect("write");
        swap(&live, "bbbb", "aaaa");
        assert_eq!(std::fs::read_to_string(&live).ok().as_deref(), Some("a"));
        assert_eq!(
            std::fs::read_to_string(parked(&live, "bbbb"))
                .ok()
                .as_deref(),
            Some("b")
        );
        // A parked copy already there is never written over.
        std::fs::write(parked(&live, "aaaa"), "older").expect("write");
        swap(&live, "aaaa", "bbbb");
        assert_eq!(
            std::fs::read_to_string(parked(&live, "aaaa"))
                .ok()
                .as_deref(),
            Some("older")
        );
        assert_eq!(std::fs::read_to_string(&live).ok().as_deref(), Some("a"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
