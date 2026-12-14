//! A password for the system's OpenSSH, given through `SSH_ASKPASS`: this same
//! binary, started by ssh with [`ASKPASS_ENV`] set, prints the password from a
//! 0600 file that is removed when its [`AskpassFile`] is dropped.

use std::ffi::OsString;
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

/// Set for the ssh that logs in with a password; makes this binary answer as askpass.
const ASKPASS_ENV: &str = "BIGLACE_ASKPASS_FILE";

/// The ssh options of a password login: no key, a single try.
pub const PASSWORD_OPTIONS: [&str; 4] = [
    "-o",
    "PubkeyAuthentication=no",
    "-o",
    "NumberOfPasswordPrompts=1",
];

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

/// The password file ssh's askpass reads; removed when dropped.
pub struct AskpassFile(PathBuf);

impl AskpassFile {
    pub fn write(password: &str) -> std::io::Result<Self> {
        // Logins can overlap (a server being set up, a terminal opening).
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let dir = std::env::var_os("XDG_RUNTIME_DIR")
            .map(PathBuf::from)
            .filter(|dir| dir.is_absolute())
            .unwrap_or_else(std::env::temp_dir);
        let name = format!(
            "biglace-askpass-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        );
        let path = dir.join(name);
        let _ = std::fs::remove_file(&path);
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let mut file = options.open(&path)?;
        // Removed on drop from here on, a failed write included.
        let written = Self(path);
        file.write_all(password.as_bytes())?;
        Ok(written)
    }

    /// The environment that makes ssh ask this binary for the password.
    pub fn env(&self) -> std::io::Result<[(&'static str, OsString); 3]> {
        Ok([
            ("SSH_ASKPASS", std::env::current_exe()?.into_os_string()),
            ("SSH_ASKPASS_REQUIRE", "force".into()),
            (ASKPASS_ENV, self.0.clone().into_os_string()),
        ])
    }
}

impl Drop for AskpassFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}
