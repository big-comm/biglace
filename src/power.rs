//! Power actions on a computer someone is helping remotely: "Restart and
//! reconnect" and "Shut down", asked for from inside a remote session (the
//! person there already let that viewer control the computer).
//!
//! Restart and reconnect:
//! 1. the host remembers the viewer (a one-time pass, 20 minutes, so nobody
//!    has to click "Allow" at a computer that just restarted);
//! 2. arms a one-time automatic sign-in (`biglace-autologin`, through
//!    pkexec — no password for the person signed in) and restarts;
//! 3. after the restart BigLace starts, **locks the screen at once** and the
//!    viewer's window connects again by itself. The boot service locks the
//!    session and undoes the automatic sign-in even if BigLace doesn't start.

use std::path::{Path, PathBuf};
use std::time::Duration;

use big_os_kit::subprocess::BigSubprocessSpec;

use serde::{Deserialize, Serialize};

/// Announced in `/v1/hello` when this computer can do it.
pub const CAPABILITY: &str = "power";
const HELPER: &str = "/usr/lib/biglace/biglace-autologin";
/// How long the viewer may come back without being asked.
const RESUME_SECS: u64 = 20 * 60;

/// The viewer allowed back after a restart.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct Resume {
    login: String,
    device: String,
    /// Unix seconds.
    until: u64,
    /// When the restart was asked for (unix seconds).
    #[serde(default)]
    asked: u64,
    /// The boot (its start time) whose session was already locked.
    #[serde(default)]
    locked_boot: u64,
    /// "Restart the session" (sign out and back in) instead of the computer.
    #[serde(default)]
    relogin: bool,
    /// The session the request came from, and the one already locked
    /// (relogin: same boot, a new session).
    #[serde(default)]
    asked_session: String,
    #[serde(default)]
    locked_session: String,
}

/// The id of this user's graphical login session (logind). Asked to
/// logind: programs a desktop starts from systemd (GNOME's autostart) don't
/// carry XDG_SESSION_ID.
fn session_id() -> String {
    use std::os::unix::fs::MetadataExt;
    let uid = std::fs::metadata("/proc/self").map(|m| m.uid()).unwrap_or(0);
    output("loginctl", ["show-user", &uid.to_string(), "-p", "Display", "--value"])
        .filter(|s| !s.is_empty())
        .or_else(|| std::env::var("XDG_SESSION_ID").ok())
        .unwrap_or_default()
}


/// When this boot started (unix seconds), from the kernel.
fn boot_time() -> u64 {
    std::fs::read_to_string("/proc/stat")
        .ok()
        .and_then(|s| s.lines().find_map(|l| l.strip_prefix("btime ").and_then(|v| v.trim().parse().ok())))
        .unwrap_or(0)
}

/// Lock now? Only on the first start after the restart that was asked for
/// (a new boot — or, for a session restart, a new session).
fn should_lock(r: &Resume, boot: u64, session: &str) -> bool {
    if r.relogin {
        return !session.is_empty() && r.asked_session != session && r.locked_session != session;
    }
    boot != 0 && r.asked != 0 && r.asked < boot && r.locked_boot != boot
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn resume_path() -> PathBuf {
    crate::config::settings_dir().join("resume.json")
}

/// One-shot autostart, when BigLace doesn't start with the session anyway.
fn autostart_once_path() -> PathBuf {
    big_os_kit::settings::config_home().join("autostart").join("biglace-resume.desktop")
}

/// This computer can restart and come back (Linux, helper installed).
pub fn available() -> bool {
    cfg!(target_os = "linux") && Path::new(HELPER).is_file()
}

fn read_resume() -> Option<Resume> {
    let r: Resume = serde_json::from_slice(&std::fs::read(resume_path()).ok()?).ok()?;
    if r.until < now() {
        let _ = std::fs::remove_file(resume_path());
        return None;
    }
    Some(r)
}

/// Is `login`@`device` the viewer that restarted this computer (and still
/// within its time)? Then it's let back in without asking.
pub fn resume_allows(login: &str, device: &str) -> bool {
    read_resume().is_some_and(|r| r.login == login && r.device == device)
}

/// A desktop tool that answers at once.
const TOOL_TIME: Duration = Duration::from_secs(10);
/// pkexec, and polkit behind `systemctl reboot` while another session is
/// open, wait for the person to type their password.
const PASSWORD_TIME: Duration = Duration::from_secs(120);

fn run<S: Into<std::ffi::OsString>>(program: &str, args: impl IntoIterator<Item = S>) -> Result<(), String> {
    crate::subprocess::stdout(program, args, TOOL_TIME).map(drop)
}

/// `systemctl reboot` or `poweroff`.
fn systemctl_power(verb: &str) -> Result<(), String> {
    crate::subprocess::stdout("systemctl", [verb], PASSWORD_TIME).map(drop)
}

/// The privileged helper, through pkexec.
fn helper(args: &[&str]) -> Result<(), String> {
    crate::subprocess::stdout("pkexec", std::iter::once(HELPER).chain(args.iter().copied()), PASSWORD_TIME).map(drop)
}

/// The desktop session's file name (`plasma`, `gnome`, `xfce`): the login
/// screen needs it to sign in automatically.
fn session_hint() -> String {
    let from = |var: &str| {
        std::env::var(var).ok().map(|v| {
            let base = v.rsplit('/').next().unwrap_or_default().trim_end_matches(".desktop").to_string();
            base
        })
    };
    from("DESKTOP_SESSION")
        .filter(|s| !s.is_empty())
        .or_else(|| from("XDG_SESSION_DESKTOP").map(|s| s.to_lowercase()))
        .unwrap_or_default()
}

/// The pass and the one-time start, for a restart (or a session restart).
fn write_resume(login: &str, device: &str, relogin: bool) -> Result<(), String> {
    let resume = Resume {
        login: login.into(),
        device: device.into(),
        until: now() + RESUME_SECS,
        asked: now(),
        locked_boot: 0,
        relogin,
        asked_session: session_id(),
        locked_session: String::new(),
    };
    big_os_kit::storage::atomic_write_private(&resume_path(), &serde_json::to_vec(&resume).unwrap_or_default()).map_err(|e| e.to_string())?;
    if !crate::autostart::is_enabled() {
        let exe = std::env::current_exe().map(|p| p.to_string_lossy().into_owned()).unwrap_or_else(|_| "biglace".into());
        let entry = format!(
            "[Desktop Entry]\nType=Application\nName=BigLace\nExec={exe} --hidden\nIcon={}\nX-GNOME-Autostart-enabled=true\nNoDisplay=true\n",
            crate::APP_ID
        );
        let _ = big_os_kit::storage::atomic_write_private(&autostart_once_path(), entry.as_bytes());
    }
    Ok(())
}

/// Get ready to restart and come back for `login`@`device`: the pass, the
/// one-time start and the automatic sign-in. Nothing restarts yet.
pub fn prepare_restart(login: &str, device: &str) -> Result<(), String> {
    if !available() {
        return Err(crate::tr!("this computer can't restart remotely (BigLace's helper isn't installed)"));
    }
    write_resume(login, device, false)?;
    let hint = session_hint();
    if let Err(e) = helper(&["arm", &hint]) {
        undo_restart();
        return Err(crate::trf!("could not prepare the automatic sign-in: {error}", "error" => e));
    }
    Ok(())
}

fn undo_restart() {
    let _ = std::fs::remove_file(resume_path());
    let _ = std::fs::remove_file(autostart_once_path());
}

/// Restart now (after [`prepare_restart`]). If the system refuses — an
/// update is being installed, for one — everything is undone.
pub fn reboot_now() -> Result<(), String> {
    if let Err(e) = systemctl_power("reboot") {
        let _ = helper(&["disarm"]);
        undo_restart();
        return Err(crate::trf!("could not restart: {error}", "error" => e));
    }
    Ok(())
}

/// Restart the session for `login`@`device`: sign out and back in by itself
/// (the login screen restarts), without restarting the computer.
pub fn restart_session(login: &str, device: &str) -> Result<(), String> {
    if !available() {
        return Err(crate::tr!("this computer can't restart remotely (BigLace's helper isn't installed)"));
    }
    write_resume(login, device, true)?;
    if let Err(e) = helper(&["relogin", &session_hint()]) {
        undo_restart();
        return Err(crate::trf!("could not restart the session: {error}", "error" => e));
    }
    Ok(())
}

pub fn shutdown() -> Result<(), String> {
    systemctl_power("poweroff").map_err(|e| crate::trf!("could not shut down: {error}", "error" => e))
}

/// At startup: back from "Restart and reconnect"? Lock the screen first
/// thing, and undo the one-time setup.
pub fn after_start() {
    // A sound share that didn't end cleanly (BigLace was killed).
    let _ = std::thread::Builder::new().name("biglace-sound-cleanup".into()).spawn(crate::room::share_audio::clean_leftovers);
    let _ = std::fs::remove_file(autostart_once_path());
    let Some(mut resume) = read_resume() else { return };
    let (boot, session) = (boot_time(), session_id());
    if !should_lock(&resume, boot, &session) {
        return;
    }
    resume.locked_boot = boot;
    resume.locked_session = session;
    let _ = big_os_kit::storage::atomic_write_private(&resume_path(), &serde_json::to_vec(&resume).unwrap_or_default());
    // GNOME refuses remote access while locked: there the screen stays as
    // it was before the restart (open to the person helping) and locks
    // when their session ends — or if they don't come back soon.
    let defer = locked_screen_blocks_remote();
    let _ = std::thread::Builder::new().name("biglace-power".into()).spawn(move || {
        if defer {
            defer_lock();
        } else {
            lock_screen();
        }
        if Path::new("/var/lib/biglace/autologin.state").exists() {
            let _ = helper(&["disarm"]);
        }
    });
}

/// GNOME (Wayland): its lock screen stops remote desktop sessions.
fn locked_screen_blocks_remote() -> bool {
    let desktop = std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default().to_lowercase();
    desktop.split(':').any(|d| d == "gnome") && std::env::var("XDG_SESSION_TYPE").as_deref() == Ok("wayland")
}

/// GNOME with its screen locked right now: remote access is refused.
pub fn screen_locked_blocks_remote() -> bool {
    locked_screen_blocks_remote()
        && output("gdbus", [
            "call",
            "--session",
            "--dest",
            "org.gnome.ScreenSaver",
            "--object-path",
            "/org/gnome/ScreenSaver",
            "--method",
            "org.gnome.ScreenSaver.GetActive",
        ])
        .is_some_and(|s| s.contains("true"))
}

/// How long the person who restarted the computer has to come back
/// before it locks anyway (GNOME).
const DEFERRED_LOCK: std::time::Duration = std::time::Duration::from_secs(180);

/// A lock waiting for the returning session to end (GNOME).
struct Deferred {
    since: std::time::Instant,
    /// The returning viewer is connected now.
    active: bool,
}

fn deferred() -> &'static std::sync::Mutex<Option<Deferred>> {
    static D: std::sync::OnceLock<std::sync::Mutex<Option<Deferred>>> = std::sync::OnceLock::new();
    D.get_or_init(Default::default)
}

fn defer_lock() {
    if let Ok(mut d) = deferred().lock() {
        *d = Some(Deferred { since: std::time::Instant::now(), active: false });
    }
    loop {
        std::thread::sleep(std::time::Duration::from_secs(2));
        let due = match deferred().lock().ok().and_then(|d| d.as_ref().map(|d| (d.active, d.since.elapsed()))) {
            None => return,
            Some((active, waited)) => !active && waited >= DEFERRED_LOCK,
        };
        if due {
            if let Ok(mut d) = deferred().lock() {
                *d = None;
            }
            lock_screen();
            return;
        }
    }
}

/// A remote session started here (the host side tells us).
pub fn session_started(login: &str, device: &str) {
    if !resume_allows(login, device) {
        return;
    }
    if let Ok(mut d) = deferred().lock() {
        if let Some(d) = d.as_mut() {
            d.active = true;
        }
    }
}

/// A remote session ended: if it was the returning one, lock now.
pub fn session_ended(login: &str, device: &str) {
    let lock = deferred().lock().ok().is_some_and(|mut d| {
        let returning = d.as_ref().is_some_and(|d| d.active) && resume_allows(login, device);
        if returning {
            *d = None;
        }
        returning
    });
    if lock {
        lock_screen();
    }
}

fn has(cmd: &str) -> bool {
    std::env::var_os("PATH")
        .is_some_and(|paths| std::env::split_paths(&paths).any(|d| d.join(cmd).is_file()))
}

/// Lock this session's screen, whatever the desktop.
pub fn lock_screen() {
    let desktop = std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default().to_lowercase();
    if desktop.contains("xfce") {
        if has("xfce4-screensaver-command") && lock_xfce() {
            return;
        }
        if has("light-locker-command") && run("light-locker-command", ["-l"]).is_ok() {
            return;
        }
    }
    if run("loginctl", ["lock-session"]).is_ok() {
        return;
    }
    let _ = run("xdg-screensaver", ["lock"]);
}

fn output<S: Into<std::ffi::OsString>>(program: &str, args: impl IntoIterator<Item = S>) -> Option<String> {
    crate::subprocess::stdout(program, args, TOOL_TIME).ok().map(|out| out.trim().to_string())
}

fn xfce_locked() -> bool {
    output("xfce4-screensaver-command", ["-q"]).is_some_and(|s| s.contains("is active"))
}

/// XFCE's screensaver locks only while it runs and with locking turned on
/// (BigLinux ships it off). Turn it on for this one lock, and back off once
/// the person unlocks.
fn lock_xfce() -> bool {
    let wait = |ms| std::thread::sleep(std::time::Duration::from_millis(ms));
    // Right after sign-in the session may still be starting.
    for _ in 0..20 {
        if output("xfce4-screensaver-command", ["-q"]).is_some() {
            break;
        }
        if run("pgrep", ["-u", &whoami(), "-f", "^xfce4-screensaver$"]).is_err() {
            let _ = BigSubprocessSpec::builder().program("xfce4-screensaver").build().spawn_detached();
        }
        wait(500);
    }
    let prop = ["-c", "xfce4-screensaver", "-p", "/lock/enabled"];
    let was_on = output("xfconf-query", prop).as_deref() == Some("true");
    if !was_on {
        let _ = run("xfconf-query", prop.into_iter().chain(["-n", "-t", "bool", "-s", "true"]))
            .or_else(|_| run("xfconf-query", prop.into_iter().chain(["-s", "true"])));
    }
    let mut locked = false;
    for _ in 0..5 {
        let _ = run("xfce4-screensaver-command", ["--lock"]);
        wait(800);
        if xfce_locked() {
            locked = true;
            break;
        }
    }
    if !was_on {
        // Back to how it was once unlocked (or now, if it didn't lock).
        let _ = std::thread::Builder::new().name("biglace-unlock-watch".into()).spawn(move || {
            while locked && xfce_locked() {
                std::thread::sleep(std::time::Duration::from_secs(3));
            }
            let _ = run("xfconf-query", prop.into_iter().chain(["-s", "false"]));
        });
    }
    locked
}

fn whoami() -> String {
    std::env::var("USER").unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_pass_is_for_that_viewer_only_and_expires() {
        let _env = crate::test_env_lock();
        let dir = std::env::temp_dir().join(format!("biglace-power-{}", std::process::id()));
        std::env::set_var("XDG_CONFIG_HOME", &dir);
        let r = Resume {
            login: "tales".into(),
            device: "notebook".into(),
            until: now() + 60,
            asked: 100,
            locked_boot: 0,
            relogin: false,
            asked_session: String::new(),
            locked_session: String::new(),
        };
        big_os_kit::storage::atomic_write_private(&resume_path(), &serde_json::to_vec(&r).unwrap()).unwrap();
        assert!(resume_allows("tales", "notebook"));
        assert!(!resume_allows("tales", "outro"));
        assert!(!resume_allows("bruna", "notebook"));
        let old = Resume { until: now() - 1, ..r };
        big_os_kit::storage::atomic_write_private(&resume_path(), &serde_json::to_vec(&old).unwrap()).unwrap();
        assert!(!resume_allows("tales", "notebook"), "expired");
        assert!(!resume_path().exists(), "and forgotten");
        std::env::remove_var("XDG_CONFIG_HOME");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Locked once, on the first start after the restart — not when BigLace
    /// is merely reopened (or reinstalled) before or after.
    #[test]
    fn locks_only_once_after_the_restart() {
        let r = Resume {
            login: "t".into(),
            device: "d".into(),
            until: 0,
            asked: 1_000,
            locked_boot: 0,
            relogin: false,
            asked_session: "3".into(),
            locked_session: String::new(),
        };
        assert!(should_lock(&r, 1_100, "5"), "restarted after asking");
        assert!(!should_lock(&r, 900, "3"), "same boot as the request");
        assert!(!should_lock(&Resume { locked_boot: 1_100, ..r.clone() }, 1_100, "5"), "already locked this boot");
        assert!(!should_lock(&r, 0, "5"));
        // Session restart: same boot, a new session.
        let s = Resume { relogin: true, ..r };
        assert!(should_lock(&s, 900, "7"), "new session after signing back in");
        assert!(!should_lock(&s, 900, "3"), "still the session that asked");
        assert!(!should_lock(&Resume { locked_session: "7".into(), ..s }, 900, "7"), "already locked");
    }
}
