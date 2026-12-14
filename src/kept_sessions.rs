//! Terminal sessions AshyTerm keeps open on another computer
//! (`ashyterm-attach --list --json`), read over the system's OpenSSH before
//! that computer's terminal opens, so the person can join one.

use std::path::{Path, PathBuf};
use std::time::Duration;

use big_os_kit::subprocess::BigSubprocessSpec;

use crate::askpass::AskpassFile;

/// The exit status of the listing when the computer has no `ashyterm-attach`.
const NO_ATTACH: i32 = 97;
/// The exit status when the key could not be added to `authorized_keys`.
const KEY_REFUSED: i32 = 98;
/// ssh's own exit status for a connection or authentication failure.
const SSH_FAILED: i32 = 255;
const LIST: &str =
    "command -v ashyterm-attach >/dev/null || exit 97; ashyterm-attach --list --json";
/// What ssh-copy-id does: append the key line read from stdin to the account's
/// `authorized_keys` unless a line not commented out holds its key as a whole
/// field, under any comment, with the modes sshd accepts. The shell never
/// parses the key.
const INSTALL_KEY: &str = "umask 077; mkdir -p ~/.ssh && touch ~/.ssh/authorized_keys && k=$(cat) && \
     b=${k#* } && b=${b%% *} && { grep -v \"^[[:space:]]*#\" ~/.ssh/authorized_keys | \
     tr \"\\t\" \" \" | sed \"s/\\$/ /\" | grep -qF -- \" $b \" || \
     { [ -z \"$(tail -c1 ~/.ssh/authorized_keys)\" ] || echo >> ~/.ssh/authorized_keys; \
     printf \"%s\\n\" \"$k\" >> ~/.ssh/authorized_keys; }; } && \
     chmod 700 ~/.ssh && chmod 600 ~/.ssh/authorized_keys";

/// One session AshyTerm keeps open, as `ashyterm-attach --list --json` reports it.
#[derive(Debug, PartialEq, serde::Deserialize)]
pub struct KeptSession {
    pub id: String,
    #[serde(default)]
    pub cwd: String,
    /// The program in the foreground; empty while only the shell runs.
    #[serde(default)]
    pub running: String,
    /// Unix time, in seconds, the session started.
    #[serde(default)]
    pub created: f64,
    /// Terminals showing it now, anywhere.
    #[serde(default)]
    pub clients: u32,
}

/// What asking the computer for its kept sessions gave.
#[derive(Debug, PartialEq)]
pub enum Listing {
    /// The sessions its AshyTerm keeps, none included.
    Kept(Vec<KeptSession>),
    /// No `ashyterm-attach` there: its terminal is an ordinary shell.
    NoAshyTerm,
    /// The account took neither this computer's keys nor the password given.
    Refused,
    /// Anything else, in ssh's or the computer's own words.
    Failed(String),
}

/// Ask `target` (`user@host`) for its kept sessions, logging in with this
/// computer's keys, or with `password`, in which case this computer's public
/// key is added to that account first so the next login needs none.
pub fn list(target: &str, password: Option<&str>) -> Listing {
    // Only a host whose key the person already accepted: an unknown one fails
    // here, and the plain terminal opened next shows its fingerprint to check
    // before any password goes there.
    let mut options = vec!["-o", "StrictHostKeyChecking=yes", "-o", "ConnectTimeout=10"];
    let mut askpass = None;
    let mut stdin = None;
    let remote = match password {
        None => {
            options.extend(["-o", "BatchMode=yes"]);
            LIST.to_owned()
        }
        Some(password) => {
            let key = match public_key() {
                Ok(key) => key,
                Err(e) => return Listing::Failed(format!("ssh-keygen: {e}")),
            };
            match AskpassFile::write(password) {
                Ok(file) => askpass = Some(file),
                Err(e) => return Listing::Failed(e.to_string()),
            }
            options.extend(crate::askpass::PASSWORD_OPTIONS);
            stdin = Some(format!("{key}\n").into_bytes());
            format!("{INSTALL_KEY} || exit {KEY_REFUSED}; {LIST}")
        }
    };
    let mut ssh = BigSubprocessSpec::builder()
        .program("ssh")
        .args(options)
        .arg("--")
        .arg(target)
        // sh, whatever the account's login shell (fish, csh). The scripts hold
        // no single quote and no doubled backslash, which fish reads as
        // escapes inside quotes.
        .arg(format!("exec sh -c '{remote}'"));
    if let Some(file) = &askpass {
        match file.env() {
            Ok(env) => {
                for (name, value) in env {
                    ssh = ssh.env(name, value);
                }
            }
            Err(e) => return Listing::Failed(e.to_string()),
        }
    }
    let out = match ssh
        .maybe_stdin(stdin)
        .timeout(Duration::from_secs(30))
        .build()
        .run()
    {
        Ok(out) => out,
        Err(e) => return Listing::Failed(format!("ssh: {e}")),
    };
    let stderr = out.stderr_lossy();
    match out.status.code() {
        Some(0) => match serde_json::from_str::<Vec<KeptSession>>(&out.stdout_lossy()) {
            // The ids go to the terminal's command line: only those AshyTerm makes.
            Ok(mut kept) => {
                kept.retain(|session| is_session_id(&session.id));
                Listing::Kept(kept)
            }
            Err(e) => Listing::Failed(format!("ashyterm-attach: {e}")),
        },
        Some(NO_ATTACH) => Listing::NoAshyTerm,
        Some(KEY_REFUSED) => Listing::Failed(format!("authorized_keys: {}", last_line(&stderr))),
        // ssh's own refusal, when the account takes a password: anything else
        // a password can't fix.
        Some(SSH_FAILED) if refuses_but_takes_password(&stderr) => Listing::Refused,
        // The terminal opened next shows ssh's own words.
        _ => Listing::Failed(String::new()),
    }
}

/// `Permission denied (publickey,password).`, the methods the server offers.
fn refuses_but_takes_password(stderr: &str) -> bool {
    stderr.lines().any(|line| {
        line.split_once("Permission denied (")
            .is_some_and(|(_, methods)| {
                methods
                    .trim_end_matches(").")
                    .split(',')
                    .any(|method| matches!(method, "password" | "keyboard-interactive"))
            })
    })
}

fn last_line(text: &str) -> String {
    text.lines()
        .rev()
        .find(|line| !line.trim().is_empty())
        .unwrap_or("")
        .trim()
        .to_owned()
}

/// This computer's public SSH key, the one line `authorized_keys` takes, named
/// for this account and device so the other computer can tell whose it is; an
/// Ed25519 key is made when the account has none, as ssh-copy-id needs one.
fn public_key() -> std::io::Result<String> {
    let ssh_dir = gtk4::glib::home_dir().join(".ssh");
    let existing = ["id_ed25519", "id_ecdsa", "id_rsa"]
        .iter()
        .map(|name| ssh_dir.join(name))
        .find(|private| private.exists() && private.with_added_extension("pub").exists());
    let private = match existing {
        Some(private) => private,
        None => make_key(&ssh_dir)?,
    };
    let text = std::fs::read_to_string(private.with_added_extension("pub"))?;
    // Off the tailnet (the local network) the account here names the person.
    let who = crate::tailscale::self_login()
        .unwrap_or_else(|| gtk4::glib::user_name().to_string_lossy().into_owned());
    let comment = crate::authorized_keys::tag(Some(&who), &gtk4::glib::host_name());
    authorized_line(&text, &comment).ok_or_else(|| std::io::Error::other("not a public key"))
}

fn make_key(ssh_dir: &Path) -> std::io::Result<PathBuf> {
    let mut dir = std::fs::DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut dir, 0o700);
    dir.recursive(true).create(ssh_dir)?;
    let private = ssh_dir.join("id_ed25519");
    let args =
        ["-q", "-t", "ed25519", "-N", "", "-C", "biglace", "-f"].map(std::ffi::OsString::from);
    crate::subprocess::stdout(
        "ssh-keygen",
        args.into_iter().chain([private.clone().into_os_string()]),
        Duration::from_secs(10),
    )
    .map_err(std::io::Error::other)?;
    Ok(private)
}

/// The key type and its base64 from a `.pub` file, followed by `comment`:
/// one line for `authorized_keys`, nothing an option could hide in.
fn authorized_line(text: &str, comment: &str) -> Option<String> {
    let mut fields = text.lines().next()?.split_whitespace();
    let kind = fields.next()?;
    let key = fields.next()?;
    let known =
        kind.starts_with("ssh-") || kind.starts_with("ecdsa-sha2-") || kind.starts_with("sk-");
    if !known
        || !kind
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"-.@".contains(&c))
    {
        return None;
    }
    if key.is_empty()
        || !key
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"+/=".contains(&c))
    {
        return None;
    }
    Some(format!("{kind} {key} {comment}"))
}

/// Whether `id` names a session `ashyterm-attach` can join: one it listed, or "new".
pub fn is_session_id(id: &str) -> bool {
    id == "new" || (!id.is_empty() && id.len() <= 32 && id.bytes().all(|c| c.is_ascii_hexdigit()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_scripts_fit_single_quotes() {
        assert!(!LIST.contains('\''));
        assert!(!INSTALL_KEY.contains('\''));
        assert!(!INSTALL_KEY.contains("\\\\"));
    }

    /// Guards: persisted format: the key is added once, and only where sshd would not read it already.
    #[test]
    #[expect(clippy::disallowed_types, reason = "kept: the test runs the remote script in a local sh, as ssh would")]
    fn key_installed_once() {
        let home = std::env::temp_dir().join(format!("biglace-install-key-{}", std::process::id()));
        let file = home.join(".ssh/authorized_keys");
        let install = |existing: &str| -> String {
            std::fs::create_dir_all(home.join(".ssh")).unwrap();
            std::fs::write(&file, existing).unwrap();
            let mut child = std::process::Command::new("sh")
                .args(["-c", INSTALL_KEY])
                .env("HOME", &home)
                .stdin(std::process::Stdio::piped())
                .spawn()
                .unwrap();
            std::io::Write::write_all(child.stdin.as_mut().unwrap(), b"ssh-ed25519 AAAAkey biglace:a@pc\n").unwrap();
            drop(child.stdin.take());
            assert!(child.wait().unwrap().success());
            std::fs::read_to_string(&file).unwrap()
        };
        let added = "ssh-ed25519 AAAAkey biglace:a@pc\n";
        assert_eq!(install(""), added);
        assert_eq!(install("ssh-rsa B me"), format!("ssh-rsa B me\n{added}"));
        for present in ["ssh-ed25519 AAAAkey\n", "ssh-ed25519\tAAAAkey old\n", "from=\"10.0.0.1\" ssh-ed25519 AAAAkey x\n"] {
            assert_eq!(install(present), present);
        }
        // A key turned off by hand, or another key that only starts the same.
        assert_eq!(install("# ssh-ed25519 AAAAkey old\n"), format!("# ssh-ed25519 AAAAkey old\n{added}"));
        assert_eq!(install("ssh-ed25519 AAAAkeyX\n"), format!("ssh-ed25519 AAAAkeyX\n{added}"));
        std::fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn password_asked_only_when_server_takes_one() {
        assert!(refuses_but_takes_password(
            "u@h: Permission denied (publickey,password).\n"
        ));
        assert!(refuses_but_takes_password(
            "Permission denied (publickey,keyboard-interactive).\n"
        ));
        assert!(!refuses_but_takes_password(
            "u@h: Permission denied (publickey).\n"
        ));
        // ashyterm-attach's own traceback, not ssh's refusal.
        assert!(!refuses_but_takes_password(
            "PermissionError: [Errno 13] Permission denied: '/run/user/1000/ashyterm/ptyd.sock'\n"
        ));
    }

    #[test]
    fn listing_parses_ashyterm_json() {
        // Shape from ashyterm's ptyd `Session.describe`.
        let json = r#"[{"id": "1fa07ad9", "title": "", "pid": 14733, "cwd": "/home/a", "running": "claude", "created": 1796952584.23, "clients": 1, "owners": 1}]"#;
        let kept: Vec<KeptSession> = serde_json::from_str(json).unwrap();
        assert_eq!(
            kept,
            [KeptSession {
                id: "1fa07ad9".into(),
                cwd: "/home/a".into(),
                running: "claude".into(),
                created: 1796952584.23,
                clients: 1
            }]
        );
    }

    #[test]
    fn authorized_line_keeps_only_a_key() {
        let cases = [
            (
                "ssh-ed25519 AAAAC3Nza+/= me@pc\n",
                Some("ssh-ed25519 AAAAC3Nza+/= biglace:a@pc"),
            ),
            ("ssh-rsa AAAAB3 two words", Some("ssh-rsa AAAAB3 biglace:a@pc")),
            (
                "ecdsa-sha2-nistp256 AAAAE2 x$(id)",
                Some("ecdsa-sha2-nistp256 AAAAE2 biglace:a@pc"),
            ),
            ("command=\"sh\" ssh-ed25519 AAAA", None),
            ("ssh-ed25519 AA;AA", None),
            ("ssh-ed25519", None),
            ("", None),
        ];
        for (text, expected) in cases {
            assert_eq!(authorized_line(text, "biglace:a@pc").as_deref(), expected, "{text:?}");
        }
    }

    #[test]
    fn session_ids() {
        for id in ["new", "1fa07ad9"] {
            assert!(is_session_id(id), "{id}");
        }
        for id in ["", "-h", "1fa0 7ad9", "x; rm", "NEW", &"a".repeat(33)] {
            assert!(!is_session_id(id), "{id}");
        }
    }
}
