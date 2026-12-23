//! Launchers for the desktop's own apps: the SSH terminal, the SFTP file
//! manager and the BigLace log viewer. Everything here only *spawns* user
//! programs — talking to the tailscale daemon lives in `crate::tailscale`.

#[cfg(target_os = "linux")]
use std::time::{Duration, Instant};

#[cfg(target_os = "linux")]
use crate::tailscale::dbg;
#[cfg(target_os = "linux")]
use crate::os::subprocess::BigSubprocessOutputMode;
use crate::os::subprocess::BigSubprocessSpec;
use crate::tr;

// ─── Desktop integration (Linux) ─────────────────────────────────────────────

/// Desktop environment family, used to pick the file manager / terminal the
/// user actually runs instead of whatever happens to be installed first.
///
/// This matters more than it looks: distros ship GTK and Qt file managers side
/// by side (a Plasma install commonly pulls `nautilus` in as a dependency of
/// some GNOME app), so a fixed "nautilus, nemo, caja, dolphin…" probe order
/// hands a KDE user a Nautilus window for a button they pressed in a Qt-less
/// GTK app. Ordering by the running session fixes that.
#[cfg(target_os = "linux")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Desktop {
    Kde,
    Gnome,
    Xfce,
    Cinnamon,
    Mate,
    Lxqt,
    Other,
}

#[cfg(target_os = "linux")]
pub(crate) fn desktop_env() -> Desktop {
    // XDG_CURRENT_DESKTOP is the spec'd variable and can hold a colon-separated
    // list ("ubuntu:GNOME"); the other two are the practical fallbacks for
    // sessions that don't set it (some minimal WM setups, older SDDM).
    let raw = std::env::var("XDG_CURRENT_DESKTOP")
        .or_else(|_| std::env::var("XDG_SESSION_DESKTOP"))
        .or_else(|_| std::env::var("DESKTOP_SESSION"))
        .unwrap_or_default()
        .to_ascii_lowercase();
    for token in raw.split(':') {
        // DESKTOP_SESSION can be a path (`/usr/share/xsessions/plasma`).
        let token = token.rsplit('/').next().unwrap_or(token).trim();
        match token {
            "kde" | "plasma" | "plasma5" | "plasma6" => return Desktop::Kde,
            "gnome" | "gnome-classic" | "gnome-xorg" | "ubuntu" | "pantheon" | "budgie"
            | "budgie-desktop" => return Desktop::Gnome,
            "xfce" | "xubuntu" => return Desktop::Xfce,
            "x-cinnamon" | "cinnamon" => return Desktop::Cinnamon,
            "mate" => return Desktop::Mate,
            "lxqt" => return Desktop::Lxqt,
            _ => {}
        }
    }
    Desktop::Other
}

/// GUI file managers to try, session-native one first. Every entry here can
/// browse `sftp://` on its own (KIO on Qt, GVfs on GTK) — we never depend on
/// an external mount step.
#[cfg(target_os = "linux")]
fn file_manager_candidates() -> Vec<&'static str> {
    let native: &[&str] = match desktop_env() {
        Desktop::Kde | Desktop::Lxqt => &["dolphin"],
        Desktop::Gnome => &["nautilus"],
        Desktop::Xfce => &["thunar"],
        Desktop::Cinnamon => &["nemo"],
        Desktop::Mate => &["caja"],
        Desktop::Other => &[],
    };
    let generic = ["nautilus", "dolphin", "nemo", "caja", "thunar", "pcmanfm"];
    let mut out: Vec<&'static str> = native.to_vec();
    for candidate in generic {
        if !out.contains(&candidate) {
            out.push(candidate);
        }
    }
    out
}

/// Extra flags a given file manager needs to open the URL in a window the user
/// will actually see.
///
/// Dolphin is the one that matters: it reuses an already-running instance, so a
/// plain `dolphin sftp://…` adds the location as a *tab* to whatever window is
/// already open — leaving the visible view on the local folder it was showing.
/// `--new-window` forces its own window at the remote location.
#[cfg(target_os = "linux")]
fn file_manager_args(program: &str) -> &'static [&'static str] {
    match program {
        "dolphin" => &["--new-window"],
        "nemo" => &["--no-desktop"],
        _ => &[],
    }
}

/// Launch a known GUI file manager at `url`, with whatever flags that
/// particular one needs (see `file_manager_args`).
#[cfg(target_os = "linux")]
fn launch_file_manager(program: &str, url: &str) -> bool {
    spawn_and_settle(program, file_manager_args(program).iter().copied().chain([url]))
}

/// Spawn a launcher and give it a moment to reject the argument.
///
/// `spawn()` alone only proves the binary exists — a file manager that can't
/// handle the scheme still spawns fine and then exits non-zero, which the old
/// code counted as success and used to stop trying alternatives. Waiting
/// briefly distinguishes "opened a window" (still running, or handed off to an
/// existing instance and exited 0) from "refused the URL" (exited non-zero).
#[cfg(target_os = "linux")]
fn spawn_and_settle<S: Into<std::ffi::OsString>>(program: &str, args: impl IntoIterator<Item = S>) -> bool {
    let spec = BigSubprocessSpec::builder()
        .program(program)
        .args(args)
        .for_person(true)
        .stdout(BigSubprocessOutputMode::Inherit)
        .stderr(BigSubprocessOutputMode::Inherit)
        .build();
    let Ok(mut child) = spec.spawn() else {
        return false;
    };
    let deadline = Instant::now() + Duration::from_millis(1500);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status.success(),
            Ok(None) => {}
            Err(_) => return false,
        }
        if Instant::now() >= deadline {
            // Still alive: it took the URL and is drawing a window.
            crate::os::subprocess::reap_detached(child);
            return true;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Full path of a `.desktop` entry, searched across the XDG data dirs in
/// precedence order (user overrides first).
#[cfg(target_os = "linux")]
fn desktop_entry_path(desktop_id: &str) -> Option<std::path::PathBuf> {
    // Reject anything that could climb out of the applications directories —
    // `desktop_id` comes from `xdg-mime`, which reads user-writable config.
    if desktop_id.contains('/') || desktop_id.contains("..") {
        return None;
    }
    let mut roots: Vec<std::path::PathBuf> = Vec::new();
    roots.extend(crate::os::settings::data_home_checked());
    let dirs = std::env::var("XDG_DATA_DIRS")
        .unwrap_or_else(|_| "/usr/local/share:/usr/share".to_string());
    roots.extend(dirs.split(':').filter(|d| !d.is_empty()).map(Into::into));

    for root in roots {
        let candidate = root.join("applications").join(desktop_id);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

/// The `Exec=` line of a `.desktop` entry's `[Desktop Entry]` group.
#[cfg(target_os = "linux")]
fn desktop_entry_exec(desktop_id: &str) -> Option<String> {
    let text = std::fs::read_to_string(desktop_entry_path(desktop_id)?).ok()?;
    let mut in_main_group = false;
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            in_main_group = line == "[Desktop Entry]";
            continue;
        }
        if in_main_group {
            if let Some(exec) = line.strip_prefix("Exec=") {
                return Some(exec.to_string());
            }
        }
    }
    None
}

/// Hand a URL to a `.desktop` handler. Returns true when it was actually
/// launched with the URL.
///
/// The `%u`/`%U` check is the crux: `gtk-launch` goes through GIO, and GIO
/// **silently drops** non-local arguments for entries that declare the
/// local-file field codes `%f`/`%F` — it launches the app with no argument at
/// all and exits 0. The old code read that 0 as success, which is exactly how
/// a click on "Open files" ended up showing the user their own home directory
/// instead of the peer. When the entry can't take a URL we skip `gtk-launch`
/// and run its program directly, which at least gives the app a chance to
/// parse the URL itself (Dolphin, Nemo and Thunar all do).
#[cfg(target_os = "linux")]
fn launch_desktop_handler(desktop_id: &str, url: &str) -> bool {
    let exec = desktop_entry_exec(desktop_id);
    let program = exec
        .as_deref()
        .and_then(|e| e.split_whitespace().next())
        .and_then(|p| p.rsplit('/').next())
        .unwrap_or_default()
        .to_string();

    // When the user's handler is a file manager we know, invoke it ourselves so
    // it gets the flags it needs (`--new-window` for Dolphin, see
    // `file_manager_args`). `gtk-launch` can only run the entry's plain Exec
    // line, which for Dolphin means the URL may land as a background tab of an
    // already-open window.
    if !file_manager_args(&program).is_empty() && launch_file_manager(&program, url) {
        return true;
    }

    let accepts_uris = exec
        .as_deref()
        .is_some_and(|e| e.contains("%u") || e.contains("%U"));

    if accepts_uris && spawn_and_settle("gtk-launch", [desktop_id, url]) {
        return true;
    }

    // Fall back to the entry's own program, dropping the field codes.
    let Some(exec) = exec else { return false };
    let mut parts = exec.split_whitespace().filter(|a| !a.starts_with('%'));
    let Some(program) = parts.next() else {
        return false;
    };
    spawn_and_settle(program, parts.chain([url]))
}

/// Compose `sftp://<user>@<host>/`, bracketing a bare IPv6 literal.
///
/// `pick_target` falls back to the peer's IP when MagicDNS can't resolve its
/// name, and on an IPv6-only peer that IP is a bare `fd7a:115c::1`. Dropped
/// into a URL unbracketed, the colons read as a port separator and every file
/// manager rejects the location.
fn sftp_url(target: &str) -> String {
    url_to("sftp", target)
}

fn url_to(scheme: &str, target: &str) -> String {
    match target.rsplit_once('@') {
        Some((user, host)) => format!("{scheme}://{user}@{}/", bracket_ipv6(host)),
        None => format!("{scheme}://{}/", bracket_ipv6(target)),
    }
}

/// Wrap `host` in `[]` when it's a bare IPv6 literal (already-bracketed and
/// non-IPv6 values pass through untouched).
fn bracket_ipv6(host: &str) -> String {
    if host.starts_with('[') || !host.contains(':') {
        return host.to_string();
    }
    format!("[{host}]")
}

/// Open the user's file manager pointed at `sftp://<user>@<host>/`.
///
/// We can't rely on `xdg-open` alone: it forwards to `gio open`, which fails
/// on a bare sftp URL with "location is not mounted" because GVfs needs an
/// explicit mount step before it'll open. So we resolve the handler ourselves:
///   1. `xdg-mime query default x-scheme-handler/sftp` → the .desktop entry
///      the user (or distro) set as the SFTP handler.
///   2. Same for `inode/directory`. Most file managers register only there —
///      on Plasma the sftp scheme typically has no handler at all, so this is
///      the branch that actually fires on KDE.
///   3. Probe GUI managers, session-native first.
///   4. Last resort: `gio mount` then `xdg-open`.
///
/// Returns Err with a message to show the user when every path failed —
/// silently doing nothing was indistinguishable from the app being broken.
#[cfg(target_os = "linux")]
pub fn open_files(host: &str, user: &str) -> Result<(), String> {
    let Some(target) = ssh_target(host, user) else {
        return Err(tr!("Invalid device address."));
    };
    let url = sftp_url(&target);
    dbg(&format!("open_files: {url} (desktop={:?})", desktop_env()));

    for mime in &["x-scheme-handler/sftp", "inode/directory"] {
        if let Some(desktop) = default_handler_for(mime) {
            if launch_desktop_handler(&desktop, &url) {
                return Ok(());
            }
            dbg(&format!("open_files: handler {desktop} for {mime} failed"));
        }
    }

    for cmd in file_manager_candidates() {
        if launch_file_manager(cmd, &url) {
            return Ok(());
        }
    }

    let _ = BigSubprocessSpec::builder()
        .program("gio")
        .args(["mount", &url])
        .timeout(Duration::from_secs(20))
        .build()
        .run();
    if spawn_and_settle("xdg-open", [&url]) {
        return Ok(());
    }
    Err(tr!(
        "No file manager could open the SFTP location. Install one (Dolphin, Nautilus, Nemo, Thunar…) and try again."
    ))
}

/// Start a program for the person; false when it isn't installed.
#[cfg(windows)]
fn started<S: Into<std::ffi::OsString>>(program: &str, args: impl IntoIterator<Item = S>) -> bool {
    BigSubprocessSpec::builder().program(program).args(args).build().spawn_detached().is_ok()
}

/// Hand `url` to the app macOS opens its scheme with; false when none does.
#[cfg(target_os = "macos")]
fn opened(url: &str) -> bool {
    BigSubprocessSpec::builder().program("open").args([url]).build().run().is_ok_and(|out| out.status.success())
}

/// Finder has no SFTP: the app the person has for `sftp://` (Cyberduck,
/// ForkLift, Transmit) opens it.
#[cfg(target_os = "macos")]
pub fn open_files(host: &str, user: &str) -> Result<(), String> {
    let Some(target) = ssh_target(host, user) else {
        return Err(tr!("Invalid device address."));
    };
    if opened(&sftp_url(&target)) {
        return Ok(());
    }
    Err(tr!("No app on this Mac opens SFTP locations. Install one (Cyberduck, for example) and try again."))
}

/// An SSH session in Terminal, or in the app the person gave `ssh://` to.
#[cfg(target_os = "macos")]
pub fn open_terminal(host: &str, user: &str) -> Result<(), String> {
    let Some(target) = ssh_target(host, user) else {
        return Err(tr!("Invalid device address."));
    };
    if opened(&url_to("ssh", &target)) {
        return Ok(());
    }
    Err(tr!("The terminal couldn't be opened."))
}

/// Windows has no native SFTP support in Explorer — the closest UX is
/// WinSCP (a third-party tool with a two-pane file-manager UI). We try
/// known install locations of WinSCP first; if absent we fall back to
/// `sshfs-win` (mounts SFTP as a drive letter via WinFSP) and lastly to
/// `start sftp://...` so the user at least sees what URL would have opened.
/// The README explains the WinSCP install step.
#[cfg(windows)]
pub fn open_files(host: &str, user: &str) -> Result<(), String> {
    let Some(target) = ssh_target(host, user) else {
        return Err(tr!("Invalid device address."));
    };
    let url = sftp_url(&target);

    // 1. WinSCP. Standard MSI installs land in Program Files; the portable
    // `winscp.com` console launcher also accepts `sftp://` URLs identically.
    const WINSCP: &[&str] = &[
        r"C:\Program Files\WinSCP\WinSCP.exe",
        r"C:\Program Files (x86)\WinSCP\WinSCP.exe",
    ];
    for path in WINSCP {
        if std::path::Path::new(path).exists() && started(path, [&url]) {
            return Ok(());
        }
    }
    // PATH lookup, in case the user installed WinSCP via choco/scoop/portable.
    if started("winscp.exe", [&url]) {
        return Ok(());
    }

    // 2. sshfs-win — opens File Explorer at \\sshfs.r\<user>@<host>. Requires
    // both `sshfs-win` and WinFSP to be installed; we don't probe for them
    // explicitly since spawn() will just fail silently if absent.
    if !user.is_empty() && started("explorer.exe", [format!(r"\\sshfs.r\{user}@{host}")]) {
        return Ok(());
    }

    // 3. Last resort: ask the shell to handle the URL. This usually pops the
    // "How do you want to open this?" dialog, which at least surfaces to the
    // user that no SFTP client is installed.
    if started("cmd", ["/C", "start", "", &url]) {
        return Ok(());
    }
    Err(tr!(
        "No file manager could open the SFTP location. Install WinSCP and try again."
    ))
}

#[cfg(target_os = "linux")]
fn default_handler_for(mime: &str) -> Option<String> {
    let command = BigSubprocessSpec::builder()
        .program("xdg-mime")
        .args(["query", "default", mime])
        .timeout(Duration::from_secs(5))
        .build();
    let out = command.run().ok()?;
    if !out.status.success() {
        return None;
    }
    let s = std::str::from_utf8(&out.stdout).ok()?.trim();
    if s.is_empty() {
        None
    } else {
        Some(s.to_string())
    }
}

/// Resolve `program` the way `execvp` would: a path is checked as-is,
/// a bare name is looked up in `$PATH`. Done in-process — it used to fork a
/// `sh -c "command -v …"` per candidate, which also put configuration values
/// (`$TERMINAL`, GSettings, kdeglobals) through a shell.
#[cfg(target_os = "linux")]
fn find_in_path(program: &str) -> Option<std::path::PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    fn executable(path: &std::path::Path) -> bool {
        std::fs::metadata(path).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
    }
    if program.is_empty() {
        return None;
    }
    if program.contains('/') {
        let path = std::path::PathBuf::from(program);
        return executable(&path).then_some(path);
    }
    let paths = std::env::var_os("PATH")?;
    std::env::split_paths(&paths)
        .map(|dir| dir.join(program))
        .find(|candidate| executable(candidate))
}

/// Whether `program` is on PATH.
#[cfg(target_os = "linux")]
fn program_exists(program: &str) -> bool {
    find_in_path(program).is_some()
}

/// Split a configured command (`kitty --single-instance`) into the program
/// and its own arguments. Settings like `$TERMINAL` or GNOME's
/// `default-applications.terminal exec` legitimately carry flags; treating the
/// whole string as a program name made those setups fall through to probing.
#[cfg(target_os = "linux")]
fn split_command(value: &str) -> Option<(String, Vec<String>)> {
    let mut parts = value.split_whitespace().map(str::to_string);
    let program = parts.next()?;
    Some((program, parts.collect()))
}

/// File name of a program path, for comparing against emulator names.
#[cfg(target_os = "linux")]
fn program_name(program: &str) -> String {
    program.rsplit('/').next().unwrap_or(program).to_string()
}

/// Desktop-entry id of the terminal named in `xdg-terminals.list` (first
/// non-comment line), per the freedesktop terminal-execution draft.
#[cfg(target_os = "linux")]
fn xdg_terminals_list_entry() -> Option<String> {
    let mut roots: Vec<std::path::PathBuf> = Vec::new();
    roots.extend(crate::os::settings::config_home_checked());
    let dirs = std::env::var("XDG_CONFIG_DIRS").unwrap_or_else(|_| "/etc/xdg".to_string());
    roots.extend(dirs.split(':').filter(|d| !d.is_empty()).map(Into::into));

    for root in roots {
        let Ok(text) = std::fs::read_to_string(root.join("xdg-terminals.list")) else {
            continue;
        };
        if let Some(entry) = text
            .lines()
            .map(str::trim)
            .find(|l| !l.is_empty() && !l.starts_with('#'))
        {
            return Some(entry.to_string());
        }
    }
    None
}

/// How to start the user's terminal.
#[cfg(target_os = "linux")]
struct TerminalLauncher {
    /// Program we invoke, and the args that precede the command to run.
    program: String,
    args: Vec<String>,
    /// Program of the emulator that will actually appear on screen. Differs
    /// from `program` when we go through `xdg-terminal-exec`, and lets callers
    /// reach for that emulator's native flags.
    emulator: String,
}

/// The terminal the user has actually configured.
///
/// Probing a hardcoded list is a last resort, not the first move: every desktop
/// has a real "this is my terminal" setting and honouring it is the difference
/// between the button opening the terminal the user expects and it opening
/// whichever emulator happens to sort first in our array. Sources, in order of
/// how authoritative they are:
///
///   1. `$TERMINAL` — explicit user intent, respected by most CLI tooling.
///   2. `xdg-terminal-exec` — the freedesktop mechanism. It reads
///      `xdg-terminals.list` and launches the entry named there, so it covers
///      every desktop at once. This is what BigLinux uses to point at
///      Ashyterm, and it's why the button must not second-guess it.
///   3. GNOME's `default-applications.terminal` GSettings pair.
///   4. Plasma's `TerminalApplication` in `kdeglobals`.
#[cfg(target_os = "linux")]
fn configured_terminal() -> Option<TerminalLauncher> {
    fn have(program: &str) -> bool {
        program_exists(program)
    }
    fn read_setting(program: &str, args: &[&str]) -> Option<String> {
        let command = BigSubprocessSpec::builder()
            .program(program)
            .args(args)
            .timeout(Duration::from_secs(5))
            .build();
        let out = command.run().ok()?;
        if !out.status.success() {
            return None;
        }
        // GSettings quotes string values ('xdg-terminal-exec').
        let value = std::str::from_utf8(&out.stdout)
            .ok()?
            .trim()
            .trim_matches('\'')
            .trim_matches('"')
            .trim()
            .to_string();
        (!value.is_empty()).then_some(value)
    }

    if let Some((program, mut args)) = std::env::var("TERMINAL")
        .ok()
        .and_then(|t| split_command(&t))
    {
        if have(&program) {
            args.push("-e".into());
            return Some(TerminalLauncher {
                emulator: program_name(&program),
                program,
                args,
            });
        }
    }

    if have("xdg-terminal-exec") {
        // Resolve which emulator it will pick so callers can use that program's
        // native flags — going through the generic "run this command" path
        // costs real quality on some terminals (see `launch_ssh_in_terminal`).
        let emulator = xdg_terminals_list_entry()
            .and_then(|id| desktop_entry_exec(&id))
            .and_then(|exec| {
                exec.split_whitespace()
                    .next()
                    .and_then(|p| p.rsplit('/').next())
                    .map(str::to_string)
            })
            .unwrap_or_else(|| "xdg-terminal-exec".into());
        // `--` ends xdg-terminal-exec's own options, so a command starting with
        // a dash can't be mistaken for one.
        return Some(TerminalLauncher {
            program: "xdg-terminal-exec".into(),
            args: vec!["--".into()],
            emulator,
        });
    }

    if let Some((exec, mut args)) = read_setting(
        "gsettings",
        &[
            "get",
            "org.gnome.desktop.default-applications.terminal",
            "exec",
        ],
    )
    .and_then(|v| split_command(&v))
    {
        if have(&exec) {
            let flag = read_setting(
                "gsettings",
                &[
                    "get",
                    "org.gnome.desktop.default-applications.terminal",
                    "exec-arg",
                ],
            )
            .filter(|f| !f.is_empty())
            .unwrap_or_else(|| "-e".into());
            args.push(flag);
            return Some(TerminalLauncher {
                emulator: program_name(&exec),
                program: exec,
                args,
            });
        }
    }

    for kread in ["kreadconfig6", "kreadconfig5"] {
        if !have(kread) {
            continue;
        }
        if let Some((exec, mut args)) = read_setting(
            kread,
            &[
                "--file",
                "kdeglobals",
                "--group",
                "General",
                "--key",
                "TerminalApplication",
            ],
        )
        .and_then(|v| split_command(&v))
        {
            if have(&exec) {
                args.push("-e".into());
                return Some(TerminalLauncher {
                    emulator: program_name(&exec),
                    program: exec,
                    args,
                });
            }
        }
    }

    None
}

/// Terminal emulators to probe when nothing is configured, paired with the flag
/// each one uses to mean "run this command instead of a shell".
///
/// Ashyterm leads because it's BigCommunity's own terminal and ships as the
/// default on BigLinux — on a BigLinux box that never wrote an
/// `xdg-terminals.list`, this is what the user means by "the terminal". After
/// that comes the session's native emulator, and `xterm` sits last: probing it
/// early (as the original list did) handed a Plasma user a bare 1980s xterm for
/// a button they pressed in a themed app.
#[cfg(target_os = "linux")]
fn terminal_candidates() -> Vec<(&'static str, &'static str)> {
    let native: &[(&str, &str)] = match desktop_env() {
        Desktop::Kde => &[("konsole", "-e")],
        Desktop::Gnome => &[("kgx", "--"), ("gnome-terminal", "--")],
        Desktop::Xfce => &[("xfce4-terminal", "--command")],
        Desktop::Cinnamon => &[("gnome-terminal", "--")],
        Desktop::Mate => &[("mate-terminal", "--")],
        Desktop::Lxqt => &[("qterminal", "-e")],
        Desktop::Other => &[],
    };
    let generic = [
        ("konsole", "-e"),
        ("gnome-terminal", "--"),
        ("kgx", "--"),
        ("xfce4-terminal", "--command"),
        ("mate-terminal", "--"),
        ("qterminal", "-e"),
        ("alacritty", "-e"),
        ("kitty", "--"),
        ("foot", "-e"),
        ("tilix", "-e"),
        ("terminator", "-x"),
        ("xterm", "-e"),
    ];
    let mut out: Vec<(&'static str, &'static str)> = vec![("ashyterm", "-e")];
    out.extend_from_slice(native);
    for (name, flag) in generic {
        if !out.iter().any(|(existing, _)| *existing == name) {
            out.push((name, flag));
        }
    }
    out
}

/// Open an SSH session to `target` in the user's terminal.
///
/// Prefers the emulator's own SSH mode over the generic "run this command"
/// path, because the generic path is not equivalent. Ashyterm's `-e`
/// implementation *types* the command into an interactive shell rather than
/// exec'ing it, so the session opened with a stray
/// `^[[200~ssh user@host^[[201~` line — the shell echoing bracketed-paste
/// markers. `ashyterm --ssh` spawns the client directly and adds connection
/// multiplexing, keepalives and OSC7 remote-directory reporting on top:
///
///   -e      python3 __init__.py → /bin/bash → ssh user@host      (pasted)
///   --ssh   python3 __init__.py → ssh -t -o ControlMaster=auto …  (exec'd)
#[cfg(target_os = "linux")]
fn launch_ssh_in_terminal(target: &str) -> bool {
    let configured = configured_terminal();
    let emulator = configured
        .as_ref()
        .map(|t| t.emulator.as_str())
        .unwrap_or_default();
    // Either ashyterm is the configured terminal, or nothing is configured and
    // it heads the probe list below — same outcome, so use its native mode.
    if emulator == "ashyterm" || (emulator.is_empty() && program_exists("ashyterm")) {
        if spawn_and_settle("ashyterm", ["--ssh", target]) {
            return true;
        }
        dbg("terminal: ashyterm --ssh failed, falling back");
    }
    launch_in_terminal(&["ssh", target])
}

/// Run `argv` inside the user's terminal emulator.
#[cfg(target_os = "linux")]
fn launch_in_terminal(argv: &[&str]) -> bool {
    if let Some(TerminalLauncher { program, args, .. }) = configured_terminal() {
        dbg(&format!("terminal: using configured {program} {args:?}"));
        if spawn_and_settle(&program, args.iter().map(String::as_str).chain(argv.iter().copied())) {
            return true;
        }
        dbg(&format!("terminal: configured {program} failed, probing"));
    }
    for (term, flag) in terminal_candidates() {
        if spawn_and_settle(term, std::iter::once(flag).chain(argv.iter().copied())) {
            return true;
        }
    }
    false
}

/// Open a terminal running `ssh <user>@<host>`. `user` should be the peer's
/// OS user (its hostname on Linux). When empty we fall back to `ssh <host>`,
/// which makes ssh use the local username — usually wrong, but better than
/// failing to launch at all.
#[cfg(target_os = "linux")]
pub fn open_terminal(host: &str, user: &str) -> Result<(), String> {
    let Some(target) = ssh_target(host, user) else {
        return Err(tr!("Invalid device address."));
    };

    // Pass program and target as separate argv values. No shell is involved.
    if launch_ssh_in_terminal(target.as_str()) {
        return Ok(());
    }
    Err(tr!(
        "No terminal emulator found. Install one (Konsole, GNOME Terminal, xterm…) and try again."
    ))
}

/// Open a terminal joined to `session` (an id [`crate::kept_sessions::list`]
/// gave, or "new") of the AshyTerm on `host`. AshyTerm here runs it on the host
/// in place of the login shell; another terminal runs `ssh -t` with it.
#[cfg(target_os = "linux")]
pub fn open_kept_session(host: &str, user: &str, session: &str) -> Result<(), String> {
    let Some(target) = ssh_target(host, user) else {
        return Err(tr!("Invalid device address."));
    };
    // The id reaches the host's shell.
    if !crate::kept_sessions::is_session_id(session) {
        return Err(tr!("Invalid device address."));
    }
    let emulator = configured_terminal().map(|t| t.emulator).unwrap_or_default();
    if (emulator == "ashyterm" || (emulator.is_empty() && program_exists("ashyterm")))
        && ashyterm_runs_host_command()
        && spawn_and_settle("ashyterm", ["--ssh", &target, "-e", "ashyterm-attach", session])
    {
        return Ok(());
    }
    if launch_in_terminal(&["ssh", "-t", &target, "ashyterm-attach", session]) {
        return Ok(());
    }
    Err(tr!(
        "No terminal emulator found. Install one (Konsole, GNOME Terminal, xterm…) and try again."
    ))
}

/// AshyTerm runs `-e` on the host of `--ssh` from 1.20; older ones drop it and
/// open a plain shell there.
#[cfg(target_os = "linux")]
fn ashyterm_runs_host_command() -> bool {
    let spec = BigSubprocessSpec::builder()
        .program("ashyterm")
        .args(["--version"])
        .timeout(Duration::from_secs(5))
        .build();
    let Ok(out) = spec.run() else {
        return false;
    };
    let stdout = out.stdout_lossy();
    let Some(version) = stdout.trim().strip_prefix("ashyterm ") else {
        return false;
    };
    let mut parts = version.split('.').map(str::parse::<u32>);
    matches!(
        (parts.next(), parts.next()),
        (Some(Ok(major)), Some(Ok(minor))) if (major, minor) >= (1, 20)
    )
}

/// Windows variant. Preference order:
///   1. Windows Terminal (`wt.exe`) — modern, tabbed, ships with Win11 and
///      is a free Store install on Win10.
///   2. PowerShell — kept open via `-NoExit` so the SSH session output stays
///      visible after the connection closes.
///   3. cmd.exe `/K` — last resort, same "stay open" behavior.
///
/// `ssh.exe` itself ships with the OpenSSH client, an optional Windows
/// feature that's enabled by default on Win10 (1809+) and Win11.
#[cfg(windows)]
pub fn open_terminal(host: &str, user: &str) -> Result<(), String> {
    let Some(target) = ssh_target(host, user) else {
        return Err(tr!("Invalid device address."));
    };

    // wt.exe new-tab ssh user@host
    if started("wt.exe", ["new-tab", "ssh", &target]) {
        return Ok(());
    }
    // PowerShell with -NoExit so the window stays open after ssh exits.
    if started("powershell.exe", ["-NoExit", "-Command", &format!("ssh.exe --% {target}")]) {
        return Ok(());
    }
    // Fall back to cmd /K so the window doesn't vanish on disconnect.
    if started("cmd.exe", ["/K", &format!("ssh {target}")]) {
        return Ok(());
    }
    Err(tr!(
        "No terminal emulator found. Install one (Konsole, GNOME Terminal, xterm…) and try again."
    ))
}

/// Reject control/shell syntax before composing SFTP URLs or Windows fallback
/// commands. Tailscale DNS names, IP literals and normal OS users fit this set.
pub(crate) fn ssh_target(host: &str, user: &str) -> Option<String> {
    fn safe(value: &str, is_host: bool) -> bool {
        // A leading '-' would reach ssh as an option.
        !value.is_empty()
            && !value.starts_with('-')
            && value.len() <= 255
            && value.chars().all(|c| {
                c.is_ascii_alphanumeric()
                    || matches!(c, '.' | '-' | '_')
                    // Colons and brackets belong to IPv6 literals and are only
                    // valid on the host side. On the user side a colon would
                    // split the URL's userinfo into `user:password`, so a login
                    // propagated by the panel (network-controlled) could smuggle
                    // a password field into the SFTP URL.
                    || (is_host && matches!(c, ':' | '[' | ']'))
            })
    }
    if !safe(host, true) || (!user.is_empty() && !safe(user, false)) {
        return None;
    }
    Some(if user.is_empty() {
        host.to_string()
    } else {
        format!("{user}@{host}")
    })
}

/// Open a terminal that tails `tailscaled`'s journal. Useful for debugging
/// connect failures without leaving biglace.
#[cfg(target_os = "linux")]
pub fn open_logs() {
    // `pkexec journalctl -fu tailscaled` would be ideal but pkexec inside a
    // terminal child often deadlocks on polkit's auth dialog. Plain
    // `journalctl` works for the user's own session journal and surfaces
    // tailscaled-routed lines via the system journal under `-u tailscaled`
    // when the user is in `systemd-journal` (Manjaro default).
    let cmd = "journalctl -fu tailscaled --no-pager; echo; echo '[press enter to close]'; read";
    // Always go through `bash -c`: the script uses shell syntax (`;`, `read`),
    // and emulators differ on whether a single `-e` argument is re-parsed by a
    // shell or exec'd directly. Naming the shell explicitly makes it uniform.
    launch_in_terminal(&["bash", "-c", cmd]);
}

/// Windows variant — Tailscale's Windows daemon writes to its own log file
/// under `%ProgramData%\Tailscale\Logs\`, not to the Windows Event Log. We
/// open a PowerShell window that tails the most recent log file using
/// `Get-Content -Wait`, which is the closest equivalent to `journalctl -f`.
#[cfg(windows)]
pub fn open_logs() {
    // `-NoExit` keeps the window open after Get-Content is interrupted.
    let cmd = r#"$d = Join-Path $env:ProgramData 'Tailscale\Logs'; if (Test-Path $d) { $f = Get-ChildItem $d -Filter *.txt | Sort-Object LastWriteTime -Descending | Select-Object -First 1; if ($f) { Get-Content $f.FullName -Wait -Tail 200 } else { Write-Host 'no log files yet' } } else { Write-Host 'Tailscale log dir not found' }"#;
    // Not through Windows Terminal: `wt.exe` splits its command line at each `;`.
    started("powershell.exe", ["-NoExit", "-Command", cmd]);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[test]
    fn programs_are_resolved_without_a_shell() {
        assert!(find_in_path("sh").is_some());
        assert!(find_in_path("/bin/sh").is_some());
        assert!(find_in_path("biglace-no-such-program-xyz").is_none());
        // Present but not executable.
        let plain = std::env::temp_dir().join(format!("biglace-noexec-{}", std::process::id()));
        std::fs::write(&plain, "not a program").unwrap();
        assert!(find_in_path(plain.to_str().unwrap()).is_none());
        let _ = std::fs::remove_file(&plain);
        // Shell syntax is just an (absent) file name now, never executed.
        assert!(find_in_path("sh; touch /tmp/biglace-pwned").is_none());
        assert!(!std::path::Path::new("/tmp/biglace-pwned").exists());

        assert_eq!(
            split_command("kitty --single-instance"),
            Some(("kitty".to_string(), vec!["--single-instance".to_string()]))
        );
        assert_eq!(split_command("   "), None);
        assert_eq!(program_name("/usr/bin/ashyterm"), "ashyterm");
    }

    #[test]
    fn ssh_target_accepts_network_names_and_rejects_shell_syntax() {
        assert_eq!(
            ssh_target("host.example", "alice"),
            Some("alice@host.example".into())
        );
        assert_eq!(
            ssh_target("[fd7a:115c::1]", ""),
            Some("[fd7a:115c::1]".into())
        );
        assert_eq!(ssh_target("host;touch-pwned", "alice"), None);
        assert_eq!(ssh_target("host", "$(id)"), None);
        // A colon is legal in an IPv6 host but never in the login: on the user
        // side it would split the URL's userinfo into `user:password`.
        assert_eq!(ssh_target("host.example", "alice:secret"), None);
        assert_eq!(ssh_target("-Elog", ""), None);
        assert_eq!(ssh_target("host.example", "-oProxyCommand"), None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn sftp_url_brackets_bare_ipv6_literals() {
        assert_eq!(sftp_url("alice@host.example"), "sftp://alice@host.example/");
        assert_eq!(sftp_url("alice@100.64.0.6"), "sftp://alice@100.64.0.6/");
        // Unbracketed IPv6 would read as host `fd7a` + port — every file
        // manager rejects that location.
        assert_eq!(
            sftp_url("alice@fd7a:115c:a1e0::6"),
            "sftp://alice@[fd7a:115c:a1e0::6]/"
        );
        assert_eq!(sftp_url("fd7a:115c:a1e0::6"), "sftp://[fd7a:115c:a1e0::6]/");
        // Already bracketed (what `ssh_target` yields for an IPv6 peer) passes
        // through untouched instead of double-bracketing.
        assert_eq!(sftp_url("[fd7a:115c::1]"), "sftp://[fd7a:115c::1]/");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn launcher_candidates_are_deduplicated_and_lead_with_the_session_native_app() {
        let managers = file_manager_candidates();
        let mut seen = managers.clone();
        seen.sort_unstable();
        seen.dedup();
        assert_eq!(seen.len(), managers.len(), "duplicate file manager probed");

        let terminals = terminal_candidates();
        let mut names: Vec<&str> = terminals.iter().map(|(n, _)| *n).collect();
        let total = names.len();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), total, "duplicate terminal probed");

        // Ashyterm leads (BigCommunity's own terminal, the BigLinux default)
        // and xterm is the universal last resort — never ahead of a desktop's
        // own emulator, whichever session this runs under.
        assert_eq!(terminals.first().map(|(n, _)| *n), Some("ashyterm"));
        assert_eq!(terminals.last().map(|(n, _)| *n), Some("xterm"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn xdg_terminals_list_skips_comments_and_blank_lines() {
        let _env = crate::test_env_lock();
        let dir = std::env::temp_dir().join(format!("biglace-term-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("xdg-terminals.list"),
            "# the user's terminal\n\norg.communitybig.ashyterm.desktop\nkonsole.desktop\n",
        )
        .unwrap();
        std::env::set_var("XDG_CONFIG_HOME", &dir);

        assert_eq!(
            xdg_terminals_list_entry().as_deref(),
            Some("org.communitybig.ashyterm.desktop")
        );

        std::env::remove_var("XDG_CONFIG_HOME");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn desktop_entry_lookup_rejects_path_traversal() {
        let _env = crate::test_env_lock();
        assert!(desktop_entry_path("../../etc/passwd").is_none());
        assert!(desktop_entry_path("/etc/passwd").is_none());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn desktop_entry_exec_reads_the_main_group_only() {
        let _env = crate::test_env_lock();
        // A `[Desktop Action …]` group's Exec must not be mistaken for the
        // entry's own — actions like Dolphin's "open-home" would send the file
        // manager to the local home directory instead of the peer.
        let dir = std::env::temp_dir().join(format!("biglace-test-{}", std::process::id()));
        let apps = dir.join("applications");
        std::fs::create_dir_all(&apps).unwrap();
        std::fs::write(
            apps.join("probe.desktop"),
            "[Desktop Entry]\nName=Probe\nExec=probe-fm %U\n\n\
             [Desktop Action open-home]\nExec=probe-fm --home\n",
        )
        .unwrap();
        std::env::set_var("XDG_DATA_HOME", &dir);

        assert_eq!(
            desktop_entry_exec("probe.desktop").as_deref(),
            Some("probe-fm %U")
        );

        std::env::remove_var("XDG_DATA_HOME");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
