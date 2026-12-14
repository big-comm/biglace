//! Someone coming into this computer over SSH: the terminal, or the file
//! manager browsing `sftp://`. Neither goes through BigLace, so nothing on
//! screen would show it; logind announces each SSH login as a session, and we
//! follow those.

use std::time::Duration;

use futures_util::StreamExt;
use zbus::message::Type;
use zbus::zvariant::{OwnedObjectPath, OwnedValue};
use zbus::{Connection, MatchRule, MessageStream};

const LOGIND: &str = "org.freedesktop.login1";
const MANAGER_PATH: &str = "/org/freedesktop/login1";
const MANAGER: &str = "org.freedesktop.login1.Manager";
const SESSION: &str = "org.freedesktop.login1.Session";
const NO_SUCH_SESSION: &str = "org.freedesktop.login1.NoSuchSession";

/// What the visitor is doing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Terminal,
    Files,
}

impl Kind {
    /// The access history's name for it.
    pub fn what(self) -> &'static str {
        match self {
            Kind::Terminal => "terminal",
            Kind::Files => "files",
        }
    }
}

/// One SSH session on this computer.
#[derive(Debug, Clone)]
pub struct Visit {
    /// logind's session id.
    pub id: String,
    /// The account behind the address it came from, or the address itself.
    pub who: String,
    /// That account's device, when known.
    pub device: String,
    pub kind: Kind,
}

pub enum Event {
    Started(Visit),
    /// The logind session id.
    Ended(String),
}

/// Follow SSH sessions until the system bus goes away; `event` runs on the
/// watching thread. Sessions already open count as started.
pub fn watch(event: impl Fn(Event) + Send + 'static) {
    let spawned = std::thread::Builder::new().name("biglace-ssh-watch".into()).spawn(move || {
        if let Err(e) = async_io::block_on(follow(&event)) {
            crate::tailscale::dbg(&format!("ssh watch stopped: {e}"));
        }
    });
    if let Err(e) = spawned {
        crate::tailscale::dbg(&format!("ssh watch not started: {e}"));
    }
}

async fn follow(event: &impl Fn(Event)) -> zbus::Result<()> {
    let conn = Connection::system().await?;
    // Listen before listing, so a session opening in between isn't missed.
    let rule = MatchRule::builder().msg_type(Type::Signal).sender(LOGIND)?.interface(MANAGER)?.path(MANAGER_PATH)?.build();
    let mut stream = MessageStream::for_match_rule(rule, &conn, None).await?;
    type Listed = Vec<(String, u32, String, String, OwnedObjectPath)>;
    let open: Listed = conn.call_method(Some(LOGIND), MANAGER_PATH, Some(MANAGER), "ListSessions", &()).await?.body().deserialize()?;
    for (id, .., path) in open {
        if let Some(visit) = visit(&conn, &id, &path, false).await {
            event(Event::Started(visit));
        }
    }
    while let Some(msg) = stream.next().await {
        let msg = msg?;
        let Some(member) = msg.header().member().map(|m| m.to_string()) else { continue };
        let Ok((id, path)) = msg.body().deserialize::<(String, OwnedObjectPath)>() else { continue };
        match member.as_str() {
            "SessionNew" => {
                if let Some(visit) = visit(&conn, &id, &path, true).await {
                    event(Event::Started(visit));
                }
            }
            "SessionRemoved" => event(Event::Ended(id)),
            _ => {}
        }
    }
    Ok(())
}

/// The session as a visit, if someone logged in over SSH from elsewhere.
/// `fresh`: just opened, so its programs may still be starting.
async fn visit(conn: &Connection, id: &str, path: &OwnedObjectPath, fresh: bool) -> Option<Visit> {
    let props: std::collections::HashMap<String, OwnedValue> = conn
        .call_method(Some(LOGIND), path.as_str(), Some("org.freedesktop.DBus.Properties"), "GetAll", &(SESSION,))
        .await
        .ok()?
        .body()
        .deserialize()
        .ok()?;
    let text = |name: &str| props.get(name).and_then(|v| String::try_from(v.clone()).ok()).unwrap_or_default();
    let remote = props.get("Remote").and_then(|v| bool::try_from(v.clone()).ok()).unwrap_or(false);
    if text("Service") != "sshd" || !remote {
        return None;
    }
    let leader = props.get("Leader").and_then(|v| u32::try_from(v.clone()).ok())?;
    let host = text("RemoteHost");
    let (who, device) = match crate::tailscale::get_peers().into_iter().find(|p| p.ipv4 == host || p.ipv6 == host) {
        Some(p) if !p.user.is_empty() => (p.user, p.hostname),
        Some(p) => (p.hostname, String::new()),
        None => (host, String::new()),
    };
    // Someone shut out is ended at once, not after the wait for an SFTP server.
    let fresh = fresh && crate::access::rule(&who) != crate::access::Rule::Never;
    let kind = kind_of(leader, fresh).await;
    Some(Visit { id: id.to_string(), who, device, kind })
}

/// Files when the session runs the SFTP server, else a terminal. A new
/// session gets a few seconds for it to start.
async fn kind_of(leader: u32, fresh: bool) -> Kind {
    let tries = if fresh { 6 } else { 1 };
    for _ in 0..tries {
        if fresh {
            async_io::Timer::after(Duration::from_millis(500)).await;
        }
        // A new session's leader moves into its scope once that unit starts.
        let Some(scope) = scope_dir(leader) else { continue };
        if processes_in(&scope).iter().any(|(_, name)| name == "sftp-server") {
            return Kind::Files;
        }
    }
    Kind::Terminal
}

/// The cgroup directory of the session scope `pid` runs in.
fn scope_dir(pid: impl std::fmt::Display) -> Option<String> {
    let cgroup = std::fs::read_to_string(format!("/proc/{pid}/cgroup")).ok()?;
    let scope = cgroup.lines().find_map(|l| l.strip_prefix("0::"))?;
    scope.ends_with(".scope").then(|| format!("/sys/fs/cgroup{scope}"))
}

/// The processes in cgroup `dir`, with their names; none once it is gone.
fn processes_in(dir: &str) -> Vec<(i32, String)> {
    let Ok(procs) = std::fs::read_to_string(format!("{dir}/cgroup.procs")) else { return Vec::new() };
    procs
        .lines()
        .filter_map(|pid| {
            let name = std::fs::read_to_string(format!("/proc/{pid}/comm")).ok()?;
            Some((pid.parse().ok()?, name.trim_end().to_string()))
        })
        .collect()
}

/// End session `id`. What runs in it hangs up first, so ssh closes the channel
/// with an exit status: a client that reconnects after a dropped connection
/// (the phone's terminal) takes that as the end. What stays is ended with the
/// session by logind, which lets its own user do it and asks anyone else to
/// authenticate. Blocking.
pub fn end(id: &str) -> Result<(), String> {
    async_io::block_on(async {
        let conn = Connection::system().await.map_err(|e| e.to_string())?;
        if let Some(scope) = session_scope(&conn, id).await {
            let mut hung_up = false;
            for (pid, name) in processes_in(&scope) {
                if !name.starts_with("sshd") && hang_up(pid, &scope) {
                    hung_up = true;
                }
            }
            for _ in 0..20 {
                if !hung_up || processes_in(&scope).is_empty() {
                    break;
                }
                async_io::Timer::after(Duration::from_millis(100)).await;
            }
        }
        match conn.call_method(Some(LOGIND), MANAGER_PATH, Some(MANAGER), "TerminateSession", &(id,)).await {
            Ok(_) => Ok(()),
            // It ended by itself once its programs hung up.
            Err(zbus::Error::MethodError(name, ..)) if name.as_str() == NO_SUCH_SESSION => Ok(()),
            Err(e) => Err(e.to_string()),
        }
    })
}

/// The cgroup directory of session `id`, taken from its leader and checked
/// against the scope logind names, so a reused leader pid points nowhere.
async fn session_scope(conn: &Connection, id: &str) -> Option<String> {
    let path: OwnedObjectPath =
        conn.call_method(Some(LOGIND), MANAGER_PATH, Some(MANAGER), "GetSession", &(id,)).await.ok()?.body().deserialize().ok()?;
    let props: std::collections::HashMap<String, OwnedValue> = conn
        .call_method(Some(LOGIND), path.as_str(), Some("org.freedesktop.DBus.Properties"), "GetAll", &(SESSION,))
        .await
        .ok()?
        .body()
        .deserialize()
        .ok()?;
    let leader = props.get("Leader").and_then(|v| u32::try_from(v.clone()).ok())?;
    let name = props.get("Scope").and_then(|v| String::try_from(v.clone()).ok()).filter(|n| !n.is_empty())?;
    let dir = scope_dir(leader)?;
    dir.ends_with(&format!("/{name}")).then_some(dir)
}

/// SIGHUP to `pid` if it is still in cgroup `scope`. The pidfd holds that
/// process, so a pid reused after the check is never signaled.
fn hang_up(pid: i32, scope: &str) -> bool {
    use rustix::process::{pidfd_open, pidfd_send_signal, Pid, PidfdFlags, Signal};
    let Some(raw) = Pid::from_raw(pid) else { return false };
    let Ok(fd) = pidfd_open(raw, PidfdFlags::empty()) else { return false };
    scope_dir(pid).as_deref() == Some(scope) && pidfd_send_signal(&fd, Signal::HUP).is_ok()
}
