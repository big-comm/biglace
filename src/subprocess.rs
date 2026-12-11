//! Helper programs whose output BigLace reads as text.

use std::ffi::OsString;
use std::time::Duration;

use big_os_kit::subprocess::BigSubprocessSpec;

/// What `program` printed, or why it failed: its name with what it printed
/// on stderr, else its exit status. Killed once `timeout` has passed.
pub fn stdout<S: Into<OsString>>(program: &str, args: impl IntoIterator<Item = S>, timeout: Duration) -> Result<String, String> {
    let out = BigSubprocessSpec::builder()
        .program(program)
        .args(args)
        .timeout(timeout)
        .build()
        .run()
        .map_err(|e| format!("{program}: {e}"))?;
    if out.status.success() {
        return Ok(out.stdout_lossy());
    }
    let stderr = out.stderr_lossy();
    match (stderr.trim(), out.status.code()) {
        ("", Some(code)) => Err(format!("{program}: exit {code}")),
        ("", None) => Err(format!("{program}: ended by a signal")),
        (said, _) => Err(format!("{program}: {said}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failing_program_says_why() {
        let time = Duration::from_secs(5);
        assert_eq!(stdout("sh", ["-c", "echo 1920x1080"], time).as_deref(), Ok("1920x1080\n"));
        assert_eq!(stdout("sh", ["-c", "echo no such mode >&2; exit 3"], time), Err("sh: no such mode".into()));
        assert_eq!(stdout("sh", ["-c", "exit 3"], time), Err("sh: exit 3".into()));
        assert!(stdout("biglace-no-such-tool", [""; 0], time).is_err());
    }
}
