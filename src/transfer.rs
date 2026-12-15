//! Sending files to one device, AirDrop style.
//!
//! - The sender picks files for a device: each is shared like a chat file
//!   (served from where it is, at `/v1/file/<id>/<offset>`, only to that
//!   device's account), and an offer goes to the device over the chat
//!   connection (`Op::Send`).
//! - The receiver accepts (into `~/Downloads/BigLace`, or a folder it picks)
//!   or declines. Accepted files come straight from the sender, resume after
//!   a dropped connection, and are checked against their SHA-256.
//! - Each step tells the sender how it went.
//! - A device paired on the local network takes the same steps over the
//!   pairing's connection, named by its device key instead of an account.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::chat::{self, files, Op};
use crate::tailscale;

/// Announced by versions that take files this way.
pub const CAPABILITY: &str = "send1";
/// An offer nobody answers is dropped after this long.
const OFFER_FOR: Duration = Duration::from_secs(10 * 60);
/// Files in one offer.
const MAX_ITEMS: usize = 200;
/// An accepted offer whose receiver goes this long without fetching is taken as failed: its
/// downloads give up well before.
const SILENT_FOR: Duration = Duration::from_secs(2 * 60);
/// A file is hashed in silence, by the receiver once it arrived and on the local network by
/// us before it goes: a slow disk reads about this many bytes a second.
const SLOWEST_HASH_RATE: u64 = 64 << 20;
/// The shortest time between two progress events of a send.
const PROGRESS_EVERY: Duration = Duration::from_millis(150);

/// A step of a transfer, as it travels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Action {
    Offer,
    Accept,
    Decline,
    /// Everything arrived and checked.
    Done,
    /// The receiver couldn't get them (gone, damaged, interrupted).
    Failed,
    /// The sender withdrew the offer.
    Cancel,
}

/// One file of an offer: its share id, name, size and SHA-256.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Item {
    pub id: String,
    pub name: String,
    pub size: u64,
    pub sha256: String,
}

impl Item {
    fn valid(&self) -> bool {
        !self.id.is_empty()
            && self.id.len() <= 64
            && self.id.bytes().all(|b| b.is_ascii_alphanumeric())
            && files::safe_name(&self.name)
            && self.size <= files::MAX_SIZE
            && self.sha256.len() == 64
            && self.sha256.bytes().all(|b| b.is_ascii_hexdigit())
    }
}

/// What the window learns.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TransferEvent {
    /// `from`'s `device` wants to send these files.
    Offered { id: String, from: String, device: String, items: Vec<Item> },
    /// Receiving: `done` of `total` bytes.
    Progress { id: String, from: String, done: u64, total: u64 },
    /// Received and checked, `count` files in `dir`.
    Received { id: String, from: String, dir: PathBuf, count: usize },
    /// Receiving stopped short.
    Failed { id: String, from: String, reason: String },
    /// The offer waits no more (accepted, declined, withdrawn, expired): drop its notification.
    Gone { id: String },
    /// Sending: `to` answered (accepted, declined, received, or couldn't get them).
    Answered { id: String, to: String, action: Action, count: usize },
    /// Sending: `to` has fetched `done` of `total` bytes.
    Sending { id: String, to: String, done: u64, total: u64 },
}

static LISTENERS: crate::listeners::Listeners<TransferEvent> = crate::listeners::Listeners::new();

/// Where the window hears about transfers.
pub fn events() -> async_channel::Receiver<TransferEvent> {
    LISTENERS.subscribe()
}

fn emit(e: TransferEvent) {
    LISTENERS.send(e);
}

/// How the other device is reached: on the tailnet at its address, or paired on
/// the local network (the account then is its device key).
#[derive(Debug, Clone, PartialEq, Eq)]
enum Route {
    Tailnet(String),
    Lan,
}

/// An offer to us, waiting for an answer.
struct Incoming {
    from: String,
    device: String,
    route: Route,
    items: Vec<Item>,
    at: Instant,
}

/// An offer we made: to whom, and how far each of its files has been fetched.
struct Outgoing {
    to: String,
    files: Vec<Fetched>,
    accepted: bool,
    /// The offer, its acceptance or the last bytes fetched.
    heard: Instant,
    reported: Option<Instant>,
}

impl Outgoing {
    /// When the receiver is given up on: the offer expired, or an accepted one went silent.
    fn deadline(&self) -> Instant {
        if !self.accepted {
            return self.heard + OFFER_FOR;
        }
        let largest = self.files.iter().map(|f| f.size).max().unwrap_or(0);
        self.heard + SILENT_FOR + Duration::from_secs(largest / SLOWEST_HASH_RATE)
    }

    fn progress(&self) -> (u64, u64) {
        self.files.iter().fold((0, 0), |(done, total), f| (done + f.sent, total + f.size))
    }
}

/// A file we offered: its share id, size, and the end of what was sent of it.
struct Fetched {
    id: String,
    size: u64,
    sent: u64,
}

/// An offer to us still waiting for an answer, as the window shows it.
pub struct Waiting {
    pub id: String,
    pub from: String,
    pub device: String,
    pub items: Vec<Item>,
}

fn incoming() -> &'static Mutex<HashMap<String, Incoming>> {
    static I: OnceLock<Mutex<HashMap<String, Incoming>>> = OnceLock::new();
    I.get_or_init(Mutex::default)
}

fn outgoing() -> &'static Mutex<HashMap<String, Outgoing>> {
    static O: OnceLock<Mutex<HashMap<String, Outgoing>>> = OnceLock::new();
    O.get_or_init(Mutex::default)
}

/// Hand `op` to `user`'s device along `route`, now.
fn send_op(route: &Route, user: &str, op: Op) -> Result<(), String> {
    match route {
        Route::Tailnet(ip) => chat::send_op_now(ip, user, op),
        #[cfg(target_os = "linux")]
        Route::Lan => chat::send_op_lan(user, op),
        #[cfg(not(target_os = "linux"))]
        Route::Lan => Err("no local network here".into()),
    }
}

fn tell(route: &Route, user: &str, id: &str, action: Action) {
    let (route, user, id) = (route.clone(), user.to_string(), id.to_string());
    let _ = std::thread::Builder::new().name("biglace-send-tell".into()).spawn(move || {
        let op = Op::Send { send: id, action, items: vec![] };
        if let Err(e) = send_op(&route, &user, op) {
            tailscale::dbg(&format!("send: {action:?} to {route:?}: {e}"));
        }
    });
}

/// Offer `paths` to `user`'s device at `ip`. Blocking (reads every file to
/// hash it): off the UI thread. The number of files offered.
pub fn send(ip: &str, user: &str, paths: &[PathBuf]) -> Result<usize, String> {
    offer(&Route::Tailnet(ip.to_string()), user, paths)
}

/// [`send`] to the device `key` paired on the local network.
pub fn send_lan(key: &str, paths: &[PathBuf]) -> Result<usize, String> {
    offer(&Route::Lan, key, paths)
}

fn offer(route: &Route, user: &str, paths: &[PathBuf]) -> Result<usize, String> {
    if paths.is_empty() || paths.len() > MAX_ITEMS {
        return Err(crate::trf!("Pick between 1 and {count} files.", "count" => MAX_ITEMS.to_string()));
    }
    let mut items = Vec::with_capacity(paths.len());
    for path in paths {
        items.push(share(path, user)?);
    }
    let id = chat::new_id()?;
    let count = items.len();
    let fetched = items.iter().map(|i| Fetched { id: i.id.clone(), size: i.size, sent: 0 }).collect();
    send_op(route, user, Op::Send { send: id.clone(), action: Action::Offer, items })?;
    let offer = Outgoing { to: user.to_string(), files: fetched, accepted: false, heard: Instant::now(), reported: None };
    outgoing().lock().unwrap_or_else(std::sync::PoisonError::into_inner).insert(id.clone(), offer);
    watch_outgoing(id);
    Ok(count)
}

/// Drop offer `id` once its receiver is given up on (an accepted one as failed), sleeping
/// until each deadline.
fn watch_outgoing(id: String) {
    let _ = std::thread::Builder::new().name("biglace-send-watch".into()).spawn(move || {
        loop {
            let mut sent = outgoing().lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            let Some(offer) = sent.get(&id) else { return };
            let wait = offer.deadline().saturating_duration_since(Instant::now());
            if wait.is_zero() {
                if let Some(offer) = sent.remove(&id).filter(|o| o.accepted) {
                    let (to, count) = (offer.to, offer.files.len());
                    emit(TransferEvent::Answered { id, to, action: Action::Failed, count });
                }
                return;
            }
            drop(sent);
            std::thread::sleep(wait);
        }
    });
}

/// Shared file `item` has been sent up to byte `end`: the progress of the offer holding it.
/// Emitted under the `outgoing` lock, as the answers are, so no progress follows the last answer.
pub(crate) fn served(item: &str, end: u64) {
    let mut sent = outgoing().lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some((id, offer)) = sent.iter_mut().find(|(_, o)| o.files.iter().any(|f| f.id == item)) else { return };
    let mut finished = false;
    for file in offer.files.iter_mut().filter(|f| f.id == item) {
        file.sent = file.sent.max(end.min(file.size));
        finished = file.sent == file.size;
    }
    offer.heard = Instant::now();
    if !finished && offer.reported.is_some_and(|at| at.elapsed() < PROGRESS_EVERY) {
        return;
    }
    offer.reported = Some(Instant::now());
    let (done, total) = offer.progress();
    emit(TransferEvent::Sending { id: id.clone(), to: offer.to.clone(), done, total });
}

/// Serve `path` to `user`, and describe it for the offer.
fn share(path: &Path, user: &str) -> Result<Item, String> {
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let meta = std::fs::metadata(path).map_err(|e| format!("{name}: {e}"))?;
    if !meta.is_file() {
        return Err(crate::trf!("{name} isn't a file.", "name" => name));
    }
    if meta.len() > files::MAX_SIZE {
        return Err(crate::trf!("{name} is too big (1 TB at most).", "name" => name));
    }
    if !files::safe_name(&name) {
        return Err(crate::trf!("{name} has a name that can't be sent.", "name" => name));
    }
    let item = Item { id: chat::new_id()?, name, size: meta.len(), sha256: files::sha256_of(path)? };
    files::share(&item.id, path, item.size, &[user.to_string()]);
    Ok(item)
}

/// A transfer step from `sender`'s device `device` at `ip` (agent thread).
pub fn received(sender: &str, device: &str, ip: &str, id: &str, action: Action, items: &[Item]) {
    step(sender, device, Route::Tailnet(ip.to_string()), id, action, items);
}

/// A transfer step from the device `key` paired on the local network.
pub fn received_lan(key: &str, id: &str, action: Action, items: &[Item]) {
    step(key, "", Route::Lan, id, action, items);
}

fn step(sender: &str, device: &str, route: Route, id: &str, action: Action, items: &[Item]) {
    if id.is_empty() || id.len() > 64 || !id.bytes().all(|b| b.is_ascii_alphanumeric()) {
        return;
    }
    match action {
        Action::Offer => {
            if items.is_empty() || items.len() > MAX_ITEMS || !items.iter().all(Item::valid) {
                return;
            }
            let mut offers = incoming().lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            offers.retain(|_, o| o.at.elapsed() < OFFER_FOR);
            if offers.contains_key(id) {
                return;
            }
            offers.insert(
                id.to_string(),
                Incoming {
                    from: sender.to_string(),
                    device: device.to_string(),
                    route,
                    items: items.to_vec(),
                    at: Instant::now(),
                },
            );
            drop(offers);
            emit(TransferEvent::Offered { id: id.into(), from: sender.into(), device: device.into(), items: items.to_vec() });
            expire_later(id);
        }
        Action::Cancel => {
            let mut offers = incoming().lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            if offers.get(id).is_some_and(|o| o.from == sender) {
                offers.remove(id);
                drop(offers);
                emit(TransferEvent::Gone { id: id.into() });
            }
        }
        Action::Accept | Action::Decline | Action::Done | Action::Failed => {
            let mut sent = outgoing().lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            let Some(offer) = sent.get_mut(id).filter(|o| o.to == sender) else { return };
            let count = offer.files.len();
            if action == Action::Accept {
                offer.accepted = true;
                offer.heard = Instant::now();
            } else {
                sent.remove(id);
            }
            emit(TransferEvent::Answered { id: id.into(), to: sender.into(), action, count });
        }
    }
}

/// After [`OFFER_FOR`], an offer still unanswered is dropped.
fn expire_later(id: &str) {
    let id = id.to_string();
    let _ = std::thread::Builder::new().name("biglace-send-expire".into()).spawn(move || {
        std::thread::sleep(OFFER_FOR);
        let gone = incoming().lock().unwrap_or_else(std::sync::PoisonError::into_inner).remove(&id).is_some();
        if gone {
            emit(TransferEvent::Gone { id });
        }
    });
}

/// Refuse offer `id`.
pub fn decline(id: &str) {
    let Some(offer) = incoming().lock().unwrap_or_else(std::sync::PoisonError::into_inner).remove(id) else { return };
    tell(&offer.route, &offer.from, id, Action::Decline);
    emit(TransferEvent::Gone { id: id.into() });
}

/// The offers to us still waiting for an answer, oldest first.
pub fn waiting() -> Vec<Waiting> {
    let offers = incoming().lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut open: Vec<(&String, &Incoming)> = offers.iter().filter(|(_, o)| o.at.elapsed() < OFFER_FOR).collect();
    open.sort_by_key(|(_, o)| o.at);
    open.into_iter()
        .map(|(id, o)| Waiting { id: id.clone(), from: o.from.clone(), device: o.device.clone(), items: o.items.clone() })
        .collect()
}

/// Take offer `id` into `dir` (None: `~/Downloads/BigLace`), in the
/// background; progress and the outcome arrive as events. False when the
/// offer no longer waits.
pub fn accept(id: &str, dir: Option<PathBuf>) -> bool {
    let Some(offer) = incoming().lock().unwrap_or_else(std::sync::PoisonError::into_inner).remove(id) else { return false };
    let id = id.to_string();
    let dir = dir.unwrap_or_else(files::downloads_dir);
    tell(&offer.route, &offer.from, &id, Action::Accept);
    emit(TransferEvent::Gone { id: id.clone() });
    let _ = std::thread::Builder::new().name("biglace-receive".into()).spawn(move || {
        match fetch_all(&id, &offer, &dir) {
            Ok(count) => {
                tell(&offer.route, &offer.from, &id, Action::Done);
                emit(TransferEvent::Received { id, from: offer.from, dir, count });
            }
            Err(reason) => {
                tailscale::dbg(&format!("receive {id}: {reason}"));
                tell(&offer.route, &offer.from, &id, Action::Failed);
                emit(TransferEvent::Failed { id, from: offer.from, reason });
            }
        }
    });
    true
}

/// Fetch and check every file of `offer` into `dir`; how many arrived.
fn fetch_all(id: &str, offer: &Incoming, dir: &Path) -> Result<usize, String> {
    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    let total: u64 = offer.items.iter().map(|i| i.size).sum();
    let part_of = |item: &Item| dir.join(format!(".biglace-{}.part", item.id));
    let need: u64 = offer.items.iter().map(|i| files::part_need(&part_of(i), i.size)).sum();
    if let Some(missing) = files::missing_room(dir, need) {
        return Err(crate::trf!(
            "Not enough free space here ({size} more needed).",
            "size" => gtk4::glib::format_size(missing)
        ));
    }
    let mut before = 0u64;
    for item in &offer.items {
        let part = part_of(item);
        let mut progress = |done: u64| {
            emit(TransferEvent::Progress { id: id.into(), from: offer.from.clone(), done: before + done, total });
        };
        match &offer.route {
            Route::Tailnet(ip) => files::fetch_part(ip, &item.id, &part, item.size, &mut progress)?,
            Route::Lan => {
                files::lan_fetch_part(&offer.from, &item.id, &part, item.size, &mut progress)?;
            }
        }
        if !files::sha256_of(&part)?.eq_ignore_ascii_case(&item.sha256) {
            let _ = std::fs::remove_file(&part);
            return Err(crate::trf!("{name} arrived different from the original (damaged on the way).", "name" => item.name));
        }
        big_os_kit::file_io::rename_no_replace(&part, &files::unique_path(dir, &item.name)).map_err(|e| e.to_string())?;
        before += item.size;
    }
    Ok(offer.items.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The wire form the phone app reads and writes.
    #[test]
    fn offer_matches_phone_wire() {
        let item = Item { id: "f1".into(), name: "foto.jpg".into(), size: 3, sha256: "a".repeat(64) };
        let op = Op::Send { send: "ab12".into(), action: Action::Offer, items: vec![item] };
        let json = serde_json::to_value(&op).unwrap();
        assert_eq!(
            json,
            serde_json::json!({"type": "send", "send": "ab12", "action": "offer",
                "items": [{"id": "f1", "name": "foto.jpg", "size": 3, "sha256": "a".repeat(64)}]})
        );
        let answer: Op = serde_json::from_str(r#"{"type":"send","send":"ab12","action":"decline"}"#).unwrap();
        assert_eq!(answer, Op::Send { send: "ab12".into(), action: Action::Decline, items: vec![] });
    }

    /// What the sender shows: every file's furthest byte sent, summed, a resumed fetch
    /// counted once and nothing past a file's size; within [`PROGRESS_EVERY`], only a file's end.
    #[test]
    fn sending_progress_sums_files() {
        let rx = events();
        let files = vec![
            Fetched { id: "progressa".into(), size: 100, sent: 0 },
            Fetched { id: "progressb".into(), size: 50, sent: 0 },
        ];
        let offer = Outgoing { to: "ana".into(), files, accepted: true, heard: Instant::now(), reported: None };
        outgoing().lock().unwrap().insert("progress1".into(), offer);
        let mut seen = Vec::new();
        for (item, end) in [("progressa", 60), ("progressa", 40), ("progressb", 80), ("progressa", 100), ("unknown", 10)] {
            served(item, end);
        }
        while let Ok(TransferEvent::Sending { id, to, done, total }) = rx.try_recv() {
            assert_eq!((id.as_str(), to.as_str(), total), ("progress1", "ana", 150));
            seen.push(done);
        }
        assert_eq!(seen, [60, 110, 150]);
        outgoing().lock().unwrap().remove("progress1");
    }

    /// An unanswered offer lasts as long as the receiver keeps it; an accepted one is given up
    /// after a silence, longer by the time a slow disk takes to hash its largest file.
    #[test]
    fn sender_gives_up_after_silence() {
        let heard = Instant::now();
        let files = vec![Fetched { id: "a".into(), size: 640 << 20, sent: 0 }, Fetched { id: "b".into(), size: 1, sent: 1 }];
        let mut offer = Outgoing { to: "ana".into(), files, accepted: false, heard, reported: None };
        assert_eq!(offer.deadline(), heard + OFFER_FOR);
        offer.accepted = true;
        assert_eq!(offer.deadline(), heard + Duration::from_secs(120 + 10));
    }

    /// Offered names and sizes are checked before anything is fetched.
    #[test]
    fn hostile_items_are_refused() {
        let good = Item { id: "f1".into(), name: "relatório.pdf".into(), size: 10, sha256: "0".repeat(64) };
        assert!(good.valid());
        let bad = [
            Item { name: "../.bashrc".into(), ..good.clone() },
            Item { name: "a/b".into(), ..good.clone() },
            Item { id: "../x".into(), ..good.clone() },
            Item { size: files::MAX_SIZE + 1, ..good.clone() },
            Item { sha256: "z".repeat(64), ..good.clone() },
            Item { sha256: "0".repeat(10), ..good },
        ];
        for item in bad {
            assert!(!item.valid(), "{item:?}");
        }
    }
}
