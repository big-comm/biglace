use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, HashMap},
    fs,
    path::PathBuf,
};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Config {
    pub server_url: String,
    /// A key entered in this session, or a legacy plaintext key being migrated;
    /// stored in the OS keyring and never serialized. [`load`] does not read the
    /// keyring: [`crate::tailscale::connect`] does, only when the device has to
    /// register.
    #[serde(default, skip_serializing)]
    pub authkey: String,
    pub auto_connect: bool,

    /// Local tailscaled state contains a registered node key. This remains a
    /// durable reconnect marker even when no enrollment key is available.
    #[serde(default)]
    pub enrolled: bool,

    /// A key was saved and has not registered this device yet: the next
    /// connect registers with it instead of resuming the registration
    /// tailscaled may still hold for another account or server.
    #[serde(default)]
    pub pending_key: bool,

    /// The network is the one tailscaled was already signed in to (Tailscale,
    /// or another client): BigLace brings it up without changing a setting and
    /// never registers it again or logs it out.
    #[serde(default)]
    pub external_login: bool,

    /// Tailscale hostname for this device — the BigScale account identifier
    /// (e.g. `tales`), which becomes the device's DNS name (`tales.bigscale.net`).
    /// Distinct from the local OS user (`os_user()`) — that one is propagated
    /// separately via a `tag:user-…` ACL tag so peers can compose the SSH
    /// login `<os_user>@<hostname>.bigscale.net` from the two.
    #[serde(default)]
    pub hostname: String,

    #[serde(default)]
    pub panel_url: String,
    // Last-used panel username, pre-filled in the login dialog so the user
    // doesn't retype it each time. Password is intentionally NOT persisted.
    #[serde(default)]
    pub panel_username: String,

    /// Account an invite created for this installation on `panel_url`. Its
    /// reclaim secret (OS keyring) lets the person sign in again under the
    /// same name after signing out. Empty when signed in any other way.
    #[serde(default)]
    pub account_user: String,

    /// The network the favorites, logins and the rest kept here belong to
    /// (see crate::network); empty before the first one was known.
    #[serde(default)]
    pub network: String,

    /// Pinned peers, identified by hostname. Pinned peers sort to the top
    /// of the list regardless of online/offline state — handy when you have
    /// a frota of clients and only care about a handful day-to-day.
    #[serde(default)]
    pub favorites: Vec<String>,

    /// When true, biglace will keep retrying connect() with exponential
    /// backoff after the daemon reports a drop. Independent of `auto_connect`,
    /// which only fires once at startup.
    #[serde(default)]
    pub auto_reconnect: bool,

    /// Enable libnotify (`notify-send`) toasts when a peer transitions
    /// between online and offline. Off by default to keep the desktop quiet.
    #[serde(default)]
    pub notify_peer_changes: bool,

    /// The clipboard stays on this computer instead of going to and from our
    /// phones (shared unless the person turned it off).
    #[serde(default)]
    pub no_clipboard_sharing: bool,
    /// We turned the GNOME extension on once, when we first found it; since
    /// then it is on or off as the person leaves it.
    #[serde(default)]
    pub gnome_extension_turned_on: bool,
    /// Announce us and talk to paired devices on the local network, with
    /// no server (off until the person turns it on: it shows us to the network).
    #[serde(default)]
    pub lan_enabled: bool,
    /// We left BigScale when the local network was turned on: turning it
    /// off connects again. The two never run together.
    #[serde(default)]
    pub left_for_lan: bool,

    /// Per-peer SSH login overrides, keyed by hostname. Takes precedence over
    /// the `os_user` propagated by the panel (Option D), which itself falls
    /// back to the peer's hostname. Lets the user override the login on a
    /// multi-user server where neither the panel nor the hostname matches
    /// their actual account on that box.
    #[serde(default)]
    pub peer_overrides: HashMap<String, String>,

    /// Favorites and logins of the networks we're not in, by network.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub parked: BTreeMap<String, Parked>,

    /// Prevents a later UI save from overwriting a config that could not be
    /// read or backed up safely during startup.
    #[serde(skip)]
    pub recovery_blocked: bool,
}

/// What a network kept in the config while we're in another one.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Parked {
    #[serde(default)]
    pub favorites: Vec<String>,
    #[serde(default)]
    pub peer_overrides: HashMap<String, String>,
}

impl Config {
    /// Keep this network's favorites and logins under `old`, and take up the ones `new` kept.
    pub fn park_network(&mut self, old: &str, new: &str) {
        let back = self.parked.remove(new).unwrap_or_default();
        let leaving = Parked {
            favorites: std::mem::replace(&mut self.favorites, back.favorites),
            peer_overrides: std::mem::replace(&mut self.peer_overrides, back.peer_overrides),
        };
        if leaving != Parked::default() {
            self.parked.insert(old.to_string(), leaving);
        }
    }

    pub fn is_favorite(&self, hostname: &str) -> bool {
        self.favorites.iter().any(|h| h == hostname)
    }

    /// Toggle the pin state for `hostname`. Returns the new state (true = pinned).
    pub fn toggle_favorite(&mut self, hostname: &str) -> bool {
        if let Some(pos) = self.favorites.iter().position(|h| h == hostname) {
            self.favorites.remove(pos);
            false
        } else {
            self.favorites.push(hostname.to_string());
            true
        }
    }
}

/// The local OS user, used as the device's tailscale hostname so other peers
/// can SSH/SFTP into it (`ssh <os-user>@<peer-dns>`). We always derive this
/// at runtime — never persist it — so a config copied between machines auto-
/// adapts to whoever runs biglace.
///
/// Windows doesn't set `USER` / `LOGNAME` — those are Unix conventions. The
/// native equivalent is `USERNAME`, set by `cmd.exe`/`powershell.exe` and
/// every Windows session manager.
pub fn os_user() -> String {
    std::env::var("USER")
        .or_else(|_| std::env::var("LOGNAME"))
        .or_else(|_| std::env::var("USERNAME"))
        .unwrap_or_else(|_| "biglace".into())
}

/// Per-OS location for the TOML config. We intentionally don't pull `dirs` or
/// `directories` for this — env vars are stable, deterministic, and what every
/// OS guideline actually documents (XDG on Linux, %APPDATA% on Windows,
/// ~/Library on macOS).
#[cfg(target_os = "linux")]
fn path() -> PathBuf {
    settings_dir().join("config.toml")
}

/// BigLace's folder in the person's settings (`~/.config/biglace`).
#[cfg(target_os = "linux")]
pub fn settings_dir() -> PathBuf {
    big_os_kit::settings::config_home().join("biglace")
}

/// BigLace's folder for what the person keeps (`~/.local/share/biglace`).
#[cfg(target_os = "linux")]
pub fn data_dir() -> PathBuf {
    big_os_kit::settings::data_home().join("biglace")
}

/// BigLace's folder for what it can fetch again (`~/.cache/biglace`).
#[cfg(target_os = "linux")]
pub fn cache_dir() -> PathBuf {
    big_os_kit::settings::cache_home().join("biglace")
}

#[cfg(target_os = "windows")]
fn path() -> PathBuf {
    // %APPDATA% is the per-user roaming dir (e.g. C:\Users\foo\AppData\Roaming).
    // Fall back to USERPROFILE then current dir so we never panic on a stripped
    // service account profile.
    let base = std::env::var("APPDATA")
        .or_else(|_| std::env::var("USERPROFILE").map(|p| format!("{p}\\AppData\\Roaming")))
        .unwrap_or_else(|_| ".".into());
    PathBuf::from(base).join("biglace").join("config.toml")
}

#[cfg(target_os = "macos")]
fn path() -> PathBuf {
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".into());
    PathBuf::from(home).join("Library/Application Support/biglace/config.toml")
}

/// A private (0600) file next to the config, for small secrets when the OS
/// keyring is unavailable (e.g. a desktop without a Secret Service).
pub fn private_file(name: &str) -> PathBuf {
    path().with_file_name(name)
}

pub fn write_private_file(name: &str, data: &[u8]) -> std::io::Result<()> {
    let p = private_file(name);
    if let Some(dir) = p.parent() {
        fs::create_dir_all(dir)?;
    }
    write_private(&p, data)
}

pub fn load() -> Config {
    let p = path();
    let s = match fs::read_to_string(&p) {
        Ok(s) => s,
        // Missing file is the normal first-run case — start with defaults.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Config::default(),
        Err(e) => {
            eprintln!("[biglace] config: could not read {}: {e}", p.display());
            return Config {
                recovery_blocked: true,
                ..Config::default()
            };
        }
    };
    match toml::from_str::<Config>(&s) {
        Ok(mut cfg) => {
            let legacy_key = cfg.authkey.clone();
            if !legacy_key.is_empty() {
                cfg.enrolled = true;
                if cfg.server_url.trim().is_empty() {
                    eprintln!(
                        "[biglace] secrets: deferring authkey migration until a server URL is set"
                    );
                } else {
                    match crate::secrets::save_authkey(&cfg.server_url, &legacy_key) {
                        Ok(()) => {
                            if let Err(e) = write_config_file(&cfg) {
                                eprintln!("[biglace] config: could not remove migrated plaintext key: {e}");
                            }
                        }
                        Err(e) => eprintln!("[biglace] secrets: authkey migration failed: {e}"),
                    }
                }
            }
            cfg
        }
        Err(e) => {
            // The file exists but doesn't parse (interrupted write, full disk,
            // hand-edit typo). Previously we silently returned defaults, and
            // the first save_or_warn() then OVERWROTE the file — destroying the
            // user's server/key/favorites without a trace. Preserve the original
            // as `.bak` so nothing is lost, and log loudly.
            let bak = p.with_extension("toml.bak");
            eprintln!(
                "[biglace] config: {} is invalid ({e}); preserving it as {} and starting fresh",
                p.display(),
                bak.display(),
            );
            if let Err(re) = fs::copy(&p, &bak) {
                eprintln!("[biglace] config: could not back up the invalid config: {re}");
                return Config {
                    recovery_blocked: true,
                    ..Config::default()
                };
            }
            Config::default()
        }
    }
}

/// Write the TOML config. Never touches the OS keyring: settings toggles call
/// this on every click, and a keyring round trip there meant a D-Bus call on
/// the GTK thread (or an unlock prompt per click on a locked keyring) — and,
/// on sessions with no Secret Service at all, that no setting was ever saved.
/// The enrollment key is stored by [`save_with_authkey`], only when it changes.
pub fn save(cfg: &Config) -> Result<()> {
    if cfg.recovery_blocked {
        bail!("refusing to overwrite an unreadable configuration file");
    }
    write_config_file(cfg)
}

/// Save the config, then store a newly entered pre-auth key in the keyring.
///
/// The config is written first and independently: a keyring that's missing or
/// refuses the write must not cost the user their server, device name and
/// favorites. Returns `Ok(Some(reason))` when the config was saved but the key
/// could not be kept — the device can still reconnect after enrolling (the
/// node key lives in tailscaled), it just won't be able to re-register with
/// this key after a restart.
pub fn save_with_authkey(cfg: &Config) -> Result<Option<String>> {
    save(cfg)?;
    let key = cfg.authkey.trim();
    if key.is_empty() {
        return Ok(None);
    }
    if cfg.server_url.trim().is_empty() {
        return Ok(Some("no server URL to file the key under".into()));
    }
    Ok(crate::secrets::save_authkey(&cfg.server_url, key)
        .err()
        .map(|e| e.to_string()))
}

fn write_config_file(cfg: &Config) -> Result<()> {
    let p = path();
    if let Some(parent) = p.parent() {
        fs::create_dir_all(parent)?;
    }
    let data = toml::to_string(cfg)?;
    // Write to a sibling temp file then rename over the target: an interrupted
    // write (crash, power loss, ENOSPC) can't truncate the live config to
    // garbage — the old file stays intact until the atomic rename swaps it.
    let tmp = p.with_extension("toml.tmp");
    write_private(&tmp, data.as_bytes())?;
    fs::rename(&tmp, &p)?;
    sync_parent(&p)?;
    Ok(())
}

#[cfg(unix)]
fn sync_parent(path: &std::path::Path) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::File::open(parent)?.sync_all()?;
    }
    Ok(())
}

#[cfg(not(unix))]
fn sync_parent(_path: &std::path::Path) -> std::io::Result<()> {
    Ok(())
}

/// Write `data` to `path`, creating the file 0600 (owner-only) on Unix. Config
/// still contains private network metadata even though enrollment keys live in
/// the OS keyring.
#[cfg(unix)]
fn write_private(path: &std::path::Path, data: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    let mut f = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)?;
    // `mode(0o600)` only applies when *creating* the file. Force it on the
    // handle too so a leftover temp from a previous crash (possibly created
    // with a laxer mode) can't carry world-readable perms into the renamed
    // config that holds the pre-auth key.
    f.set_permissions(fs::Permissions::from_mode(0o600))?;
    f.write_all(data)?;
    f.sync_all()
}

#[cfg(not(unix))]
fn write_private(path: &std::path::Path, data: &[u8]) -> std::io::Result<()> {
    fs::write(path, data)
}

/// Best-effort wrapper used by signal handlers that have no good way to
/// surface a write failure (disk full, perms, RO fs). The previous code
/// silenced these with `.ok()` and we'd find out about broken configs the
/// hard way — by the user reporting "my switch keeps flipping back". At
/// least log to stderr so it shows up in `journalctl --user` or the launch
/// terminal.
pub fn save_or_warn(cfg: &Config) {
    if let Err(e) = save(cfg) {
        eprintln!("[biglace] config save failed: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Point the config dir at a temp dir and make the Secret Service
    /// unreachable, so these tests neither touch the user's real config nor
    /// their keyring.
    fn isolated_env(tag: &str) -> (std::sync::MutexGuard<'static, ()>, PathBuf) {
        let guard = crate::test_env_lock();
        let dir = std::env::temp_dir().join(format!("biglace-cfg-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        std::env::set_var("XDG_CONFIG_HOME", &dir);
        std::env::set_var(
            "DBUS_SESSION_BUS_ADDRESS",
            "unix:path=/nonexistent/biglace-test-bus",
        );
        (guard, dir)
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn settings_are_saved_even_when_the_keyring_is_unavailable() {
        let (_guard, dir) = isolated_env("nokeyring");
        let cfg = Config {
            server_url: "https://vpn.example.org".into(),
            authkey: "hskey-auth-secret".into(),
            favorites: vec!["box".into()],
            ..Config::default()
        };

        // Plain saves (every switch toggle) never involve the keyring.
        save(&cfg).expect("config saved without a keyring");
        let written = fs::read_to_string(dir.join("biglace/config.toml")).unwrap();
        assert!(written.contains("box"));
        assert!(!written.contains("hskey-auth-secret"));

        // Saving a new key still writes the config and reports the key problem.
        fs::remove_file(dir.join("biglace/config.toml")).unwrap();
        let warning = save_with_authkey(&cfg).expect("config saved");
        assert!(warning.is_some(), "the unstored key must be reported");
        assert!(dir.join("biglace/config.toml").exists());

        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn network_settings_come_back() {
        let (_guard, dir) = isolated_env("parked");
        let mut cfg = Config {
            network: "aaaa".into(),
            favorites: vec!["box".into()],
            peer_overrides: HashMap::from([("box".into(), "root".into())]),
            ..Config::default()
        };
        cfg.park_network("aaaa", "bbbb");
        assert!(cfg.favorites.is_empty() && cfg.peer_overrides.is_empty(), "bbbb kept nothing");
        cfg.favorites.push("other".into());
        save(&cfg).expect("config saved");
        let mut back = load();
        assert_eq!(back.parked, cfg.parked, "parked settings survive the file");
        back.park_network("bbbb", "aaaa");
        assert_eq!(back.favorites, ["box"]);
        assert_eq!(back.peer_overrides.get("box").map(String::as_str), Some("root"));
        assert_eq!(back.parked.get("bbbb").map(|p| p.favorites.clone()), Some(vec!["other".to_string()]));
        assert!(!back.parked.contains_key("aaaa"));
        let _ = fs::remove_dir_all(&dir);
    }

    /// The load runs at login, while the keyring may still be locked, so it
    /// must not touch it; a child process keeps other tests off the fake bus.
    #[cfg(target_os = "linux")]
    #[test]
    fn loading_leaves_the_keyring_alone() {
        use std::io::Read;
        use std::os::unix::net::UnixListener;
        use std::process::{Command, Stdio};

        const CHILD: &str = "BIGLACE_TEST_LOAD_CHILD";
        if let Some(expected) = std::env::var_os(CHILD) {
            let loaded = load();
            assert_eq!(loaded.enrolled, expected == "enrolled");
            assert!(loaded.authkey.is_empty());
            return;
        }

        let (_guard, dir) = isolated_env("lazykey");
        for enrolled in [true, false] {
            let cfg = Config {
                server_url: "https://vpn.example.org".into(),
                enrolled,
                ..Config::default()
            };
            save(&cfg).expect("config saved");
            // A bus that never answers: a keyring lookup would connect to it and
            // wait, so the test watches the socket while the child loads.
            let bus = dir.join("session-bus");
            let _ = fs::remove_file(&bus);
            let listener = UnixListener::bind(&bus).expect("fake session bus");
            listener.set_nonblocking(true).unwrap();
            let mut child = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "config::tests::loading_leaves_the_keyring_alone", "--test-threads=1"])
                .env(CHILD, if enrolled { "enrolled" } else { "not enrolled" })
                .env("DBUS_SESSION_BUS_ADDRESS", format!("unix:path={}", bus.display()))
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
                .expect("test child started");

            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            let mut connected = false;
            let status = loop {
                if listener.accept().is_ok() {
                    connected = true;
                }
                if let Some(status) = child.try_wait().unwrap() {
                    break status;
                }
                if std::time::Instant::now() > deadline {
                    let _ = child.kill();
                    break child.wait().unwrap();
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            };
            connected |= listener.accept().is_ok();
            let mut report = String::new();
            child.stdout.take().unwrap().read_to_string(&mut report).unwrap();
            assert!(!connected, "loading the config (enrolled: {enrolled}) connected to the session bus");
            assert!(status.success(), "the load failed in the child (enrolled: {enrolled}): {status}");
            // An `--exact` name that matches nothing also exits 0.
            assert!(report.contains("test result: ok. 1 passed"), "the child ran no test: {report}");
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn enrollment_key_is_never_serialized() {
        let cfg = Config {
            server_url: "https://vpn.example.org".into(),
            authkey: "tskey-secret".into(),
            enrolled: true,
            ..Config::default()
        };
        let serialized = toml::to_string(&cfg).unwrap();
        assert!(!serialized.contains("tskey-secret"));
        assert!(!serialized.contains("authkey"));
        assert!(serialized.contains("enrolled = true"));
    }
}
