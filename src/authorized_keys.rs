//! The keys that open this account over SSH without its password
//! (`~/.ssh/authorized_keys`): the terminal and the file manager of whoever
//! holds one. BigLace adds its own with a `biglace:` comment naming the
//! person, so they can be told apart and taken away.

use std::path::PathBuf;

use base64::Engine;
use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD};
use sha2::{Digest, Sha256};

/// How a key BigLace added names its person: `biglace:<account>@<device>`.
/// Keys made by BigLace before that carry the bare word.
const TAG: &str = "biglace";

/// Who BigLace added a key for; empty fields when the key predates the names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Owner {
    pub who: String,
    pub device: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthorizedKey {
    /// The line as the file holds it, which revoking removes.
    pub line: String,
    /// `ED25519`, `RSA`, as `ssh-keygen -l` names the type.
    pub kind: String,
    /// `SHA256:…`, as `ssh-keygen -l` prints it.
    pub fingerprint: String,
    pub comment: String,
    pub owner: Option<Owner>,
}

fn path() -> PathBuf {
    gtk4::glib::home_dir().join(".ssh").join("authorized_keys")
}

/// The keys of this account, BigLace's first; none when it has no file.
pub fn list() -> std::io::Result<Vec<AuthorizedKey>> {
    match std::fs::read_to_string(path()) {
        Ok(text) => Ok(parse(&text)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(e),
    }
}

/// Take `keys` out of the file in one rewrite, every line equal to one of
/// them, leaving the rest as they were. False when none was there any more.
pub fn revoke(keys: &[AuthorizedKey]) -> std::io::Result<bool> {
    // Through a link, the file it points to: replacing the link would leave
    // the key in place.
    // Two rewrites at once would each start from the old file, and the
    // second would bring back what the first took out.
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _guard = LOCK.lock();
    let file = std::fs::canonicalize(path())?;
    let text = std::fs::read_to_string(&file)?;
    let Some(kept) = without(&text, keys) else {
        return Ok(false);
    };
    // sshd refuses a file others can write; a power cut must not bring the key back.
    big_os_kit::storage::atomic_write_private_durable(&file, kept.as_bytes())?;
    Ok(true)
}

/// `text` without the lines equal to one of `keys`, or `None` when it has none.
fn without(text: &str, keys: &[AuthorizedKey]) -> Option<String> {
    let mut found = false;
    let mut kept = String::with_capacity(text.len());
    for piece in text.split_inclusive('\n') {
        let line = piece.trim();
        if keys.iter().any(|key| key.line == line) {
            found = true;
        } else {
            kept.push_str(piece);
        }
    }
    found.then_some(kept)
}

fn parse(text: &str) -> Vec<AuthorizedKey> {
    let mut keys: Vec<AuthorizedKey> = text.lines().filter_map(parse_line).collect();
    // People first, then BigLace keys that name nobody, then the rest.
    keys.sort_by_cached_key(|key| match &key.owner {
        Some(owner) if !owner.who.is_empty() => (0, format!("{}\u{0}{}", owner.who, owner.device).to_lowercase()),
        Some(_) => (1, String::new()),
        None => (2, key.comment.to_lowercase()),
    });
    keys
}

/// One key, after any options (`from="…"`, `command="…"`) sshd reads before it.
fn parse_line(line: &str) -> Option<AuthorizedKey> {
    let line = line.trim();
    if line.is_empty() || line.starts_with('#') {
        return None;
    }
    let fields = fields(line);
    let at = fields.iter().position(|field| is_key_type(field))?;
    let blob = STANDARD.decode(fields.get(at + 1)?).ok()?;
    let comment = fields.get(at + 2..).unwrap_or_default().join(" ");
    Some(AuthorizedKey {
        line: line.to_owned(),
        kind: kind_name(fields.get(at)?).to_owned(),
        fingerprint: format!("SHA256:{}", STANDARD_NO_PAD.encode(Sha256::digest(&blob))),
        owner: owner(&comment),
        comment,
    })
}

/// Split at blanks outside double quotes, as sshd reads the options.
fn fields(line: &str) -> Vec<&str> {
    let mut fields = Vec::new();
    let mut start = None;
    let mut quoted = false;
    let mut escaped = false;
    for (i, c) in line.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match c {
            '\\' if quoted => escaped = true,
            '"' => quoted = !quoted,
            ' ' | '\t' if !quoted => {
                if let Some(s) = start.take() {
                    fields.push(&line[s..i]);
                }
                continue;
            }
            _ => {}
        }
        start.get_or_insert(i);
    }
    if let Some(s) = start {
        fields.push(&line[s..]);
    }
    fields
}

fn is_key_type(field: &str) -> bool {
    field.starts_with("ssh-") || field.starts_with("ecdsa-sha2-") || field.starts_with("sk-")
}

fn kind_name(kind: &str) -> &str {
    match kind {
        "ssh-ed25519" => "ED25519",
        "ssh-rsa" => "RSA",
        "ssh-dss" => "DSA",
        "sk-ssh-ed25519@openssh.com" => "ED25519-SK",
        k if k.starts_with("sk-ecdsa-") => "ECDSA-SK",
        k if k.starts_with("ecdsa-sha2-") => "ECDSA",
        other => other,
    }
}

fn owner(comment: &str) -> Option<Owner> {
    if comment == TAG {
        return Some(Owner { who: String::new(), device: String::new() });
    }
    let named = comment.strip_prefix(TAG)?.strip_prefix(':')?;
    let (who, device) = named.rsplit_once('@').unwrap_or((named, ""));
    Some(Owner { who: who.to_owned(), device: device.to_owned() })
}

/// The comment BigLace writes after its key on another computer, from
/// `who` and `device` without blanks, control characters or `@`, which
/// would split it.
pub fn tag(who: &str, device: &str) -> String {
    let plain = |text: &str| -> String {
        text.chars()
            .filter(|c| !c.is_whitespace() && !c.is_control() && *c != '@')
            .collect()
    };
    let who = plain(who);
    if who.is_empty() {
        return TAG.to_owned();
    }
    format!("{TAG}:{who}@{}", plain(device))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A throwaway key; `ssh-keygen -lf` printed this fingerprint for it.
    const KEY: &str = "AAAAC3NzaC1lZDI1NTE5AAAAILTDsVy+ZYau5ZwaVTWUT+EO2MN6dOhM0OMI6saTu5+a";
    const FINGERPRINT: &str = "SHA256:Og91e9dzNBrg/dpS5DpajP+YNLmyH/hkf9mSS+gEJB0";

    #[test]
    fn lines_read_as_sshd() {
        let text = format!(
            "# mine\n\nssh-ed25519 {KEY} me@laptop\n\
             from=\"10.0.0.1\",command=\"echo a b\" ssh-ed25519 {KEY}\n\
             ssh-ed25519 {KEY} biglace:tales@big-rato\n\
             ssh-ed25519 {KEY} biglace\n\
             ssh-ed25519 notbase64!\n"
        );
        let keys = parse(&text);
        let summary: Vec<String> = keys
            .iter()
            .map(|k| {
                let owner = k.owner.as_ref().map(|o| format!("{}/{}", o.who, o.device));
                format!("{} {:?} {owner:?}", k.kind, k.comment)
            })
            .collect();
        assert_eq!(
            summary,
            [
                r#"ED25519 "biglace:tales@big-rato" Some("tales/big-rato")"#,
                r#"ED25519 "biglace" Some("/")"#,
                r#"ED25519 "" None"#,
                r#"ED25519 "me@laptop" None"#,
            ]
        );
        assert!(keys.iter().all(|k| k.fingerprint == FINGERPRINT));
    }

    #[test]
    fn revoking_keeps_other_lines() {
        let text = "a\r\nssh-ed25519 AAAA biglace\nb\nssh-ed25519 AAAA biglace\nssh-rsa CCCC me\n";
        let x = parse_line("ssh-ed25519 AAAA biglace").unwrap();
        let y = parse_line("ssh-ed25519 BBBB").unwrap();
        let z = parse_line("ssh-rsa CCCC me").unwrap();
        assert_eq!(without(text, &[x, z]).as_deref(), Some("a\r\nb\n"));
        assert_eq!(without(text, &[y]), None);
    }

    #[test]
    fn tag_names_the_person() {
        assert_eq!(tag("tales", "big-rato"), "biglace:tales@big-rato");
        assert_eq!(tag("a b\tc@d\n", "pc 1@x"), "biglace:abcd@pc1x");
        assert_eq!(tag(" ", "pc"), "biglace");
        assert_eq!(
            owner(&tag("joão", "big-rato")),
            Some(Owner { who: "joão".into(), device: "big-rato".into() })
        );
    }
}
