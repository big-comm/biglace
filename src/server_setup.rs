//! "Create my network": installs BigScale on the person's own server over SSH.
//!
//! The installer (`server_setup/install-bigscale.sh`, kept in step with
//! BigScale's `scripts/install.sh`) is embedded and fed to the remote shell on
//! stdin, so nothing is downloaded from the internet to run it. It reports
//! "::step ID", "::error CODE text" and a final "::done JSON" line.
//!
//! SSH is the system's OpenSSH. A password, when given, reaches it through
//! `SSH_ASKPASS`: this same binary, started by ssh with [`ASKPASS_ENV`] set,
//! prints the password from a 0600 file that is removed as soon as ssh ends.

use std::io::{BufRead, BufReader, Read, Write};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, PoisonError};

const INSTALLER: &str = include_str!("server_setup/install-bigscale.sh");
/// Set by [`install`] for the ssh it starts; makes this binary answer as askpass.
pub const ASKPASS_ENV: &str = "BIGLACE_ASKPASS_FILE";

/// Where the person's server is and how to log in to it.
pub struct Target {
    pub address: String,
    pub user: String,
    /// Empty: log in with the SSH keys this computer already has.
    pub password: String,
    /// The account this computer joins the new network as: its first administrator.
    pub admin: String,
}

/// What the installer reported once BigScale answered over HTTPS.
#[derive(Debug, serde::Deserialize)]
pub struct Created {
    pub panel_url: String,
    pub admin_user: String,
    /// Empty when the server already had an admin from an earlier install.
    pub admin_password: String,
    /// The server's SSH key as stored on first contact ("ED25519 SHA256:…"),
    /// for comparing with the provider's console; empty if ssh-keygen can't say.
    #[serde(skip)]
    pub host_key: String,
}

/// A failure the wizard explains: `code` names the cause, `detail` is the
/// installer's or ssh's own words.
#[derive(Debug)]
pub struct SetupError {
    pub code: String,
    pub detail: String,
}

impl SetupError {
    fn new(code: &str, detail: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            detail: detail.into(),
        }
    }
}

/// If this process was started by ssh as its askpass helper, print the password
/// and return true; the caller then exits without opening any window.
pub fn answer_askpass() -> bool {
    let Some(path) = std::env::var_os(ASKPASS_ENV) else {
        return false;
    };
    // The SSH_ASKPASS protocol: the answer is this helper's standard output,
    // read by the ssh that started it, never shown or logged.
    if let Ok(password) = std::fs::read(path) {
        let mut out = std::io::stdout().lock();
        let _ = out.write_all(&password).and_then(|()| out.write_all(b"\n"));
    }
    true
}

/// Lets the wizard stop an installation while it runs.
#[derive(Default)]
pub struct Cancel {
    /// The running ssh; nobody holds the lock while reading its output.
    child: Mutex<Option<Child>>,
    asked: AtomicBool,
}

impl Cancel {
    /// End the ssh session; the remote installer stops with it and a later
    /// run picks up where it left off.
    pub fn cancel(&self) {
        self.asked.store(true, Ordering::Relaxed);
        self.kill();
    }

    fn kill(&self) {
        if let Some(child) = self
            .child
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_mut()
        {
            let _ = child.kill();
        }
    }
}

/// `address` as an IPv4 address the internet can reach: Let's Encrypt and
/// every device of the network connect to it, so private and local ranges
/// (including carrier-grade NAT, 100.64.0.0/10) are refused.
pub fn public_ipv4(address: &str) -> Option<std::net::Ipv4Addr> {
    let ip: std::net::Ipv4Addr = address.trim().parse().ok()?;
    let [a, b, ..] = ip.octets();
    let shared = a == 100 && (b & 0xc0) == 64;
    let local = ip.is_private()
        || ip.is_loopback()
        || ip.is_link_local()
        || ip.is_unspecified()
        || ip.is_broadcast()
        || ip.is_multicast();
    (!local && !shared).then_some(ip)
}

/// Run the installer on `target`, reporting each stage ID through `on_step`.
pub fn install(
    target: &Target,
    on_step: &dyn Fn(&str),
    cancel: &Cancel,
) -> Result<Created, SetupError> {
    let ip = public_ipv4(&target.address)
        .ok_or_else(|| SetupError::new("bad-ip", target.address.trim()))?;
    let (mut ssh, askpass) = ssh_command(target, ip)?;

    on_step("connect");
    let mut child = ssh
        .spawn()
        .map_err(|e| SetupError::new("no-ssh", e.to_string()))?;
    if let Some(mut stdin) = child.stdin.take() {
        // A closed pipe here means ssh already gave up; its stderr says why.
        let _ = stdin.write_all(INSTALLER.as_bytes());
    }
    let stderr = child.stderr.take().map(|mut pipe| {
        std::thread::spawn(move || {
            let mut text = String::new();
            let _ = pipe.by_ref().take(64 * 1024).read_to_string(&mut text);
            text
        })
    });
    let stdout = child.stdout.take();
    *cancel.child.lock().unwrap_or_else(PoisonError::into_inner) = Some(child);

    let (done, failure) = stdout.map_or((None, None), |out| follow(out, ip, on_step, cancel));
    // ServerAliveInterval ends the session when the server stops answering;
    // the installer bounds its own slow stages.
    let child = cancel
        .child
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .take();
    let status = child
        .map(|mut c| c.wait())
        .transpose()
        .map_err(|e| SetupError::new("local", e.to_string()))?;
    drop(askpass);
    let ssh_said = stderr.and_then(|t| t.join().ok()).unwrap_or_default();

    if cancel.asked.load(Ordering::Relaxed) {
        return Err(SetupError::new("cancelled", ""));
    }
    if let Some(err) = failure {
        return Err(err);
    }
    match done.filter(|_| status.is_some_and(|s| s.success())) {
        Some(json) => parse_done(&json, ip).map(|created| Created {
            host_key: host_fingerprint(ip).unwrap_or_default(),
            ..created
        }),
        None => Err(ssh_failure(&ssh_said)),
    }
}

/// The installer's "::done" report, refused unless it names the address it was
/// asked to make: that address is opened in the browser and trusted for the network.
fn parse_done(json: &str, ip: std::net::Ipv4Addr) -> Result<Created, SetupError> {
    let created: Created =
        serde_json::from_str(json).map_err(|e| SetupError::new("protocol", e.to_string()))?;
    let expected = format!("https://{}.sslip.io", ip.to_string().replace('.', "-"));
    if created.panel_url != expected {
        return Err(SetupError::new("protocol", created.panel_url));
    }
    Ok(created)
}

/// The ssh that feeds the installer to `target`, and the password file it
/// reads through askpass (kept until ssh ends).
#[expect(clippy::disallowed_types, reason = "legacy: migrate to big_os_kit::subprocess spawn (stdin payload, take_stdout, kill from Cancel)")]
fn ssh_command(
    target: &Target,
    ip: std::net::Ipv4Addr,
) -> Result<(Command, Option<AskpassFile>), SetupError> {
    let user = target.user.trim();
    if user.is_empty()
        || !user
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "._-".contains(c))
    {
        return Err(SetupError::new("bad-user", user));
    }
    let admin = target.admin.as_str();
    if admin.is_empty() || !admin.bytes().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-') {
        return Err(SetupError::new("bad-admin", admin));
    }
    let known_hosts = crate::config::private_file("known_hosts");
    if let Some(dir) = known_hosts.parent() {
        std::fs::create_dir_all(dir).map_err(|e| SetupError::new("local", e.to_string()))?;
    }
    let remote = if user == "root" {
        format!("bash -s -- --ip {ip} --admin {admin}")
    } else {
        format!("sudo -n bash -s -- --ip {ip} --admin {admin}")
    };
    let mut ssh = Command::new("ssh");
    ssh.args([
        "-o",
        "StrictHostKeyChecking=accept-new",
        "-o",
        "ConnectTimeout=20",
    ])
    .args([
        "-o",
        "ServerAliveInterval=15",
        "-o",
        "ServerAliveCountMax=4",
    ])
    .arg("-o")
    .arg(format!("UserKnownHostsFile={}", known_hosts.display()))
    .stdin(Stdio::piped())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped());
    let askpass = if target.password.is_empty() {
        ssh.args(["-o", "BatchMode=yes"]);
        None
    } else {
        Some(log_in_with_password(&mut ssh, &target.password)?)
    };
    ssh.arg(format!("{user}@{ip}")).arg(remote);
    Ok((ssh, askpass))
}

/// Make `ssh` ask this binary for `password` instead of a terminal.
#[expect(clippy::disallowed_types, reason = "legacy: migrate to big_os_kit::subprocess spawn (stdin payload, take_stdout, kill from Cancel)")]
fn log_in_with_password(ssh: &mut Command, password: &str) -> Result<AskpassFile, SetupError> {
    let file = AskpassFile::write(password).map_err(|e| SetupError::new("local", e.to_string()))?;
    let me = std::env::current_exe().map_err(|e| SetupError::new("local", e.to_string()))?;
    ssh.env("SSH_ASKPASS", me)
        .env("SSH_ASKPASS_REQUIRE", "force")
        .env(ASKPASS_ENV, &file.0)
        .args([
            "-o",
            "PubkeyAuthentication=no",
            "-o",
            "NumberOfPasswordPrompts=1",
        ]);
    Ok(file)
}

/// Read the installer's report lines until it ends: the "::done" JSON, or the
/// failure it named. Stops it when its ports turn out unreachable from here.
fn follow(
    stdout: std::process::ChildStdout,
    ip: std::net::Ipv4Addr,
    on_step: &dyn Fn(&str),
    cancel: &Cancel,
) -> (Option<String>, Option<SetupError>) {
    let mut done = None;
    let mut failure = None;
    for line in BufReader::new(stdout).lines().map_while(Result::ok) {
        if let Some(id) = line.strip_prefix("::step ") {
            on_step(id.trim());
        } else if let Some(rest) = line.strip_prefix("::error ") {
            let (code, text) = rest.split_once(' ').unwrap_or((rest, ""));
            failure = Some(SetupError::new(code, text));
        } else if let Some(json) = line.strip_prefix("::done ") {
            done = Some(json.to_owned());
        } else if line.starts_with("::listening") {
            // The server answers on its ports for a short while: try them
            // from here, which is from the internet, before going on.
            let closed = closed_ports(ip, &[80, 443]);
            if !closed.is_empty() {
                cancel.kill();
                failure = Some(SetupError::new("ports", closed.join(", ")));
                break;
            }
        }
    }
    (done, failure)
}

/// The type and SHA-256 fingerprint of the key `ip` showed when ssh first
/// reached it, from BigLace's own known_hosts.
fn host_fingerprint(ip: std::net::Ipv4Addr) -> Option<String> {
    let known_hosts = crate::config::private_file("known_hosts");
    let args = ["-l", "-E", "sha256", "-F"].map(std::ffi::OsString::from).into_iter();
    let args = args.chain([ip.to_string().into(), "-f".into(), known_hosts.into_os_string()]);
    let out = crate::subprocess::stdout("ssh-keygen", args, std::time::Duration::from_secs(5)).ok()?;
    // "# Host … found" comments, then "HOST TYPE SHA256:…" per key.
    out.lines()
        .filter(|line| !line.starts_with('#'))
        .find_map(|line| {
            let mut fields = line.split_whitespace().skip(1);
            Some(format!("{} {}", fields.next()?, fields.next()?))
        })
}

/// The TCP ports of `ip` this computer can't connect to.
fn closed_ports(ip: std::net::Ipv4Addr, ports: &[u16]) -> Vec<String> {
    let mut closed = Vec::new();
    for &port in ports {
        let address = std::net::SocketAddr::from((ip, port));
        if std::net::TcpStream::connect_timeout(&address, std::time::Duration::from_secs(8))
            .is_err()
        {
            closed.push(port.to_string());
        }
    }
    closed
}

/// Name the cause of an ssh exit that happened before the installer spoke.
fn ssh_failure(stderr: &str) -> SetupError {
    let last = stderr
        .lines()
        .rev()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("")
        .trim()
        .to_owned();
    let code = if stderr.contains("Permission denied") {
        "ssh-auth"
    } else if stderr.contains("sudo: a password is required")
        || stderr.contains("sudo: a terminal is required")
    {
        "sudo-password"
    } else if stderr.contains("REMOTE HOST IDENTIFICATION HAS CHANGED") {
        "host-changed"
    } else if stderr.contains("timed out")
        || stderr.contains("No route to host")
        || stderr.contains("Connection refused")
    {
        "unreachable"
    } else {
        "ssh"
    };
    SetupError::new(code, last)
}

/// The password file ssh's askpass reads; removed when dropped.
struct AskpassFile(PathBuf);

impl AskpassFile {
    fn write(password: &str) -> std::io::Result<Self> {
        let dir =
            std::env::var_os("XDG_RUNTIME_DIR").map_or_else(std::env::temp_dir, PathBuf::from);
        let path = dir.join(format!("biglace-askpass-{}", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        options.open(&path)?.write_all(password.as_bytes())?;
        Ok(Self(path))
    }
}

impl Drop for AskpassFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn public_addresses_only() {
        // Ranges from RFC 1918, 6598 (shared), 3927 (link-local) and 1122.
        let cases = [
            ("203.0.113.5", true),
            (" 92.6.108.137 ", true),
            ("100.63.255.255", true),
            ("100.128.0.1", true),
            ("172.32.0.1", true),
            ("10.0.0.1", false),
            ("172.16.5.4", false),
            ("192.168.0.10", false),
            ("100.64.0.3", false),
            ("100.127.255.255", false),
            ("127.0.0.1", false),
            ("169.254.1.1", false),
            ("0.0.0.0", false),
            ("255.255.255.255", false),
            ("224.0.0.1", false),
            ("example.com", false),
            ("256.1.1.1", false),
            ("", false),
        ];
        for (address, public) in cases {
            assert_eq!(public_ipv4(address).is_some(), public, "{address:?}");
        }
    }

    /// The account goes into the remote command line: anything but a device name is refused before ssh starts.
    #[test]
    fn admin_account_checked() {
        for admin in ["", "Tales", "x;reboot", "a b", "$(id)"] {
            let target = Target { address: "203.0.113.5".into(), user: "root".into(), password: String::new(), admin: admin.into() };
            let refused = install(&target, &|_| {}, &Cancel::default()).err().map(|e| e.code);
            assert_eq!(refused.as_deref(), Some("bad-admin"), "{admin:?}");
        }
    }

    #[test]
    fn ssh_failures_named() {
        let cases = [
            (
                "ubuntu@203.0.113.5: Permission denied (publickey).",
                "ssh-auth",
            ),
            (
                "ssh: connect to host 203.0.113.5 port 22: Connection timed out",
                "unreachable",
            ),
            ("sudo: a password is required", "sudo-password"),
            (
                "WARNING: REMOTE HOST IDENTIFICATION HAS CHANGED!",
                "host-changed",
            ),
            (
                "kex_exchange_identification: read: Connection reset by peer",
                "ssh",
            ),
        ];
        for (stderr, code) in cases {
            assert_eq!(ssh_failure(stderr).code, code, "{stderr}");
        }
    }
}
