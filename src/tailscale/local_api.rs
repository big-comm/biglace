//! tailscaled's local API over its Unix socket: what `tailscale status` and
//! `tailscale ping` ask, without starting the CLI for each question.

use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::time::Duration;

/// Where tailscaled listens unless started with another `--socket`.
const SOCKET: &str = "/var/run/tailscale/tailscaled.sock";
/// The largest answer read: a status carries about 1.3 KB per peer.
const MAX_ANSWER_BYTES: u64 = 16 * 1024 * 1024;

/// Whether tailscaled accepts connections: it runs, logged in or not.
pub(super) fn reachable() -> bool {
    UnixStream::connect(SOCKET).is_ok()
}

/// The body of tailscaled's 200 answer to `method` `path`; `timeout` bounds
/// each read and write.
pub(super) fn call(method: &str, path: &str, timeout: Duration) -> io::Result<Vec<u8>> {
    let mut stream = UnixStream::connect(SOCKET)?;
    stream.set_read_timeout(Some(timeout))?;
    stream.set_write_timeout(Some(timeout))?;
    // HTTP/1.0: the answer ends with the connection and is never chunked.
    write!(stream, "{method} {path} HTTP/1.0\r\nHost: local-tailscaled.sock\r\n\r\n")?;
    let mut answer = Vec::new();
    stream.take(MAX_ANSWER_BYTES + 1).read_to_end(&mut answer)?;
    if answer.len() as u64 > MAX_ANSWER_BYTES {
        return Err(io::Error::other("tailscaled's answer is too large"));
    }
    body_of(answer)
}

/// The body of an HTTP answer whose status is 200.
fn body_of(mut answer: Vec<u8>) -> io::Result<Vec<u8>> {
    let end = answer
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| io::Error::other("tailscaled's answer has no end of headers"))?;
    let status_line = answer[..end].split(|&b| b == b'\r').next().unwrap_or_default();
    if status_line.split(|&b| b == b' ').nth(1) != Some(b"200".as_slice()) {
        return Err(io::Error::other(format!("tailscaled answered {}", String::from_utf8_lossy(status_line))));
    }
    answer.drain(..end + 4);
    Ok(answer)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn body_needs_a_200_answer() {
        let ok = b"HTTP/1.0 200 OK\r\nContent-Type: application/json\r\n\r\n{\"a\":1}\r\n\r\nx".to_vec();
        assert_eq!(body_of(ok).unwrap(), b"{\"a\":1}\r\n\r\nx");
        assert_eq!(body_of(b"HTTP/1.0 200 OK\r\n\r\n".to_vec()).unwrap(), b"");
        assert!(body_of(b"HTTP/1.0 403 Forbidden\r\n\r\nno".to_vec()).is_err());
        assert!(body_of(b"HTTP/1.0 200 OK\r\nContent-Type: a".to_vec()).is_err());
        assert!(body_of(Vec::new()).is_err());
    }
}
