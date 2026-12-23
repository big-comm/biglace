//! What BigLace calls of `big-os-kit`, which is built on Linux system calls,
//! with the same names and answers on Windows and macOS.

pub mod storage {
    use std::fs::{File, OpenOptions};
    use std::io::{self, Write};
    use std::path::Path;
    use std::sync::atomic::{AtomicU64, Ordering};

    /// Replace `path` with `bytes` at once, making its folder when missing.
    pub fn atomic_write(path: &Path, bytes: &[u8]) -> io::Result<()> {
        write(path, bytes, false, false)
    }

    /// [`atomic_write`], readable by this account alone (on Windows the
    /// person's own folders already are).
    pub fn atomic_write_private(path: &Path, bytes: &[u8]) -> io::Result<()> {
        write(path, bytes, true, false)
    }

    /// [`atomic_write_private`], on the disk before it returns.
    pub fn atomic_write_private_durable(path: &Path, bytes: &[u8]) -> io::Result<()> {
        write(path, bytes, true, true)
    }

    fn write(path: &Path, bytes: &[u8], private: bool, durable: bool) -> io::Result<()> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let folder = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
        std::fs::create_dir_all(folder)?;
        let name = path.file_name().ok_or(io::ErrorKind::InvalidInput)?.to_string_lossy();
        let temporary = folder.join(format!(".{name}.tmp.{}.{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
        let written = create(&temporary, private).and_then(|mut file| {
            file.write_all(bytes)?;
            if durable {
                file.sync_all()?;
            }
            drop(file);
            replace(&temporary, path)
        });
        if written.is_err() {
            let _ = std::fs::remove_file(&temporary);
        }
        written?;
        // Windows gives no handle to flush a folder with.
        if durable && cfg!(unix) {
            File::open(folder)?.sync_all()?;
        }
        Ok(())
    }

    fn create(path: &Path, private: bool) -> io::Result<File> {
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        if private {
            std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        }
        #[cfg(not(unix))]
        let _ = private;
        options.open(path)
    }

    #[expect(clippy::disallowed_methods, reason = "the owner of replacing a file outside Linux")]
    fn replace(from: &Path, to: &Path) -> io::Result<()> {
        std::fs::rename(from, to)
    }
}

pub mod file_io {
    use std::io;
    use std::path::Path;

    /// Move `from` to `to`; `AlreadyExists` when there is something there.
    #[cfg(windows)]
    pub fn rename_no_replace(from: &Path, to: &Path) -> io::Result<()> {
        use std::os::windows::ffi::OsStrExt;
        let wide = |path: &Path| path.as_os_str().encode_wide().chain([0]).collect::<Vec<u16>>();
        let (from, to) = (wide(from), wide(to));
        // SAFETY: both are NUL-terminated UTF-16 strings that outlive the call.
        let moved = unsafe { windows_sys::Win32::Storage::FileSystem::MoveFileExW(from.as_ptr(), to.as_ptr(), 0) };
        if moved == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// Move `from` to `to`; `AlreadyExists` when there is something there.
    #[cfg(target_os = "macos")]
    pub fn rename_no_replace(from: &Path, to: &Path) -> io::Result<()> {
        use rustix::fs::{renameat_with, RenameFlags, CWD};
        Ok(renameat_with(CWD, from, CWD, to, RenameFlags::NOREPLACE)?)
    }
}

pub mod random {
    /// 128 random bits in hexadecimal.
    pub fn random_hex_id() -> std::io::Result<String> {
        let mut bytes = [0u8; 16];
        getrandom::getrandom(&mut bytes).map_err(|e| std::io::Error::other(e.to_string()))?;
        Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
    }
}

#[expect(clippy::disallowed_types, reason = "kept: this module owns running programs outside Linux")]
pub mod subprocess {
    use std::ffi::OsString;
    use std::io::{self, Read};
    use std::process::{Child, Command, ExitStatus, Stdio};
    use std::time::{Duration, Instant};

    /// A program to run, given as arguments and never through a shell.
    pub struct BigSubprocessSpec {
        program: OsString,
        args: Vec<OsString>,
        timeout: Duration,
    }

    impl BigSubprocessSpec {
        pub fn builder() -> Self {
            Self { program: OsString::new(), args: Vec::new(), timeout: Duration::from_secs(30) }
        }

        pub fn program(mut self, program: impl Into<OsString>) -> Self {
            self.program = program.into();
            self
        }

        pub fn args<T: Into<OsString>>(mut self, args: impl IntoIterator<Item = T>) -> Self {
            self.args.extend(args.into_iter().map(Into::into));
            self
        }

        pub fn timeout(mut self, timeout: Duration) -> Self {
            self.timeout = timeout;
            self
        }

        pub fn build(self) -> Self {
            self
        }

        /// Run it to its end, killed once its time has passed.
        pub fn run(&self) -> Result<BigSubprocessOutput, BigSubprocessError> {
            let mut command = Command::new(&self.program);
            command.args(&self.args).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
            #[cfg(windows)]
            std::os::windows::process::CommandExt::creation_flags(&mut command, windows_sys::Win32::System::Threading::CREATE_NO_WINDOW);
            let mut child = command.spawn().map_err(BigSubprocessError::Spawn)?;
            let stdout = child.stdout.take().map(collect);
            let stderr = child.stderr.take().map(collect);
            let status = wait(&mut child, Instant::now() + self.timeout)?;
            let text = |reader: Option<std::thread::JoinHandle<io::Result<Vec<u8>>>>| match reader.map(std::thread::JoinHandle::join) {
                Some(Ok(read)) => read.map_err(BigSubprocessError::Io),
                _ => Err(BigSubprocessError::Io(io::ErrorKind::BrokenPipe.into())),
            };
            Ok(BigSubprocessOutput { status, stdout: text(stdout)?, stderr: text(stderr)? })
        }

        /// Start it for the person and leave it running, in a console of its
        /// own when it is a console program on Windows.
        #[cfg(windows)]
        pub fn spawn_detached(&self) -> Result<(), BigSubprocessError> {
            let mut command = Command::new(&self.program);
            command.args(&self.args);
            std::os::windows::process::CommandExt::creation_flags(&mut command, windows_sys::Win32::System::Threading::CREATE_NEW_CONSOLE);
            command.spawn().map(drop).map_err(BigSubprocessError::Spawn)
        }
    }

    fn collect(mut pipe: impl Read + Send + 'static) -> std::thread::JoinHandle<io::Result<Vec<u8>>> {
        std::thread::spawn(move || {
            let mut out = Vec::new();
            pipe.read_to_end(&mut out)?;
            Ok(out)
        })
    }

    fn wait(child: &mut Child, deadline: Instant) -> Result<ExitStatus, BigSubprocessError> {
        loop {
            if let Some(status) = child.try_wait().map_err(BigSubprocessError::Io)? {
                return Ok(status);
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                return Err(BigSubprocessError::Timeout);
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    pub struct BigSubprocessOutput {
        pub status: ExitStatus,
        pub stdout: Vec<u8>,
        pub stderr: Vec<u8>,
    }

    impl BigSubprocessOutput {
        pub fn stdout_lossy(&self) -> String {
            String::from_utf8_lossy(&self.stdout).into_owned()
        }

        pub fn stderr_lossy(&self) -> String {
            String::from_utf8_lossy(&self.stderr).into_owned()
        }
    }

    #[derive(Debug)]
    pub enum BigSubprocessError {
        Spawn(io::Error),
        Io(io::Error),
        Timeout,
    }

    impl std::fmt::Display for BigSubprocessError {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            match self {
                Self::Spawn(e) => write!(f, "failed to spawn: {e}"),
                Self::Io(e) => write!(f, "subprocess i/o error: {e}"),
                Self::Timeout => f.write_str("subprocess timed out"),
            }
        }
    }

    impl std::error::Error for BigSubprocessError {}
}
