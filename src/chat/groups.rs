//! Who reads a group's conversation, over time.
//!
//! - Leaving: once the panel's answer no longer lists a group, its conversation
//!   (and its room's chat) is set aside on this device: out of the list, the
//!   counts and the search, but kept.
//! - Coming back: what was set aside returns, and what the group wrote
//!   meanwhile is asked from its members' devices ([`HISTORY_PREFIX`]). A
//!   device that was off all along learns of it from the members ([`Op::Returned`]).
//! - Who answers decides how far back: everyone notes since when each person
//!   is in the group, so someone new reads from their arrival on.

use std::collections::{BTreeMap, HashMap};
use std::io::Write;
use std::net::{IpAddr, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use super::{emit, me, name_ok, now_ms, store, ChatEvent, ConvId, FileState, Me, Message, Op, Pending, Store, GROUPS_CHECK, GROUPS_FRESH, MAX_TEXT};
use crate::remote::{read_frame, write_frame, Kind};
use crate::tailscale::{self, Identity};

/// Agent path of a group's history: this, then `<group>/<since, in ms>`.
pub const HISTORY_PREFIX: &str = "/v1/chat-history/";
/// Announced by versions that hand out a group's history and take [`Op::Returned`].
pub const HISTORY_CAPABILITY: &str = "group-history";

const DAY_MS: u64 = 24 * 60 * 60 * 1000;
const HOUR_MS: u64 = 60 * 60 * 1000;
/// How many members who told the whole time asked for (see [`Store::holds_since`]) are enough.
const ANSWERS: usize = 3;
/// How long a return goes on asking.
const ASK_FOR_MS: u64 = 30 * DAY_MS;
/// Messages read from the history at a time, and at most taken from one member.
const PAGE: usize = 200;
const MAX_PAST: usize = 50_000;

/// What is known of our groups' members and what is still to be asked, kept beside the history.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct GroupLog {
    /// Group → account → since when it may read (ms). Someone who left stays.
    members: BTreeMap<String, BTreeMap<String, u64>>,
    /// Group → account that left it → since when it lacks messages (ms).
    away: BTreeMap<String, BTreeMap<String, u64>>,
    pub(super) catch_up: Vec<CatchUp>,
}

/// We are back in `group`: its messages since `since` are asked from its members.
/// Kept once done: other members may still tell us of the same return.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct CatchUp {
    group: String,
    since: u64,
    /// When we learned of the return.
    at: u64,
    /// When to stop asking.
    until: u64,
    /// Devices that answered, by node id.
    asked: Vec<String>,
    /// Members a device of whom told the whole time asked for.
    whole: Vec<String>,
    done: bool,
}

/// What [`Store::groups_learned`] found out.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct Learned {
    /// Conversations and room chats of the groups we left.
    left: Vec<ConvId>,
    /// Groups we are back in, and since when to ask for their messages.
    returned: Vec<(String, u64)>,
    /// (group, person, since when they lack its messages) of who is back in a group of ours.
    back: Vec<(String, String, u64)>,
}

impl GroupLog {
    pub(super) fn rename_group(&mut self, old: &str, new: &str) -> bool {
        let mut changed = false;
        for map in [&mut self.members, &mut self.away] {
            let Some(moved) = map.remove(old) else { continue };
            let kept = map.entry(new.to_string()).or_default();
            for (user, since) in moved {
                let at = kept.entry(user).or_insert(since);
                *at = since.min(*at);
            }
            changed = true;
        }
        for c in self.catch_up.iter_mut().filter(|c| c.group == old) {
            c.group = new.to_string();
            changed = true;
        }
        changed
    }

    pub(super) fn rename_person(&mut self, from: &str, to: &str) -> bool {
        let mut changed = false;
        for members in self.members.values_mut().chain(self.away.values_mut()) {
            if let Some(since) = members.remove(from) {
                let at = members.entry(to.to_string()).or_insert(since);
                *at = since.min(*at);
                changed = true;
            }
        }
        changed
    }

    /// Since when `user` may read `group`; `None` for someone never seen there.
    fn since(&self, group: &str, user: &str) -> Option<u64> {
        self.members.get(group)?.get(user).copied()
    }

    fn ask(&mut self, group: &str, since: u64, now: u64) {
        let pending = self.catch_up.iter().find(|c| c.group == group && !c.done).map(|c| c.since);
        self.catch_up.retain(|c| c.group != group);
        self.catch_up.push(CatchUp {
            group: group.to_string(),
            since: pending.map_or(since, |p| p.min(since)),
            at: now,
            until: now + ASK_FOR_MS,
            asked: vec![],
            whole: vec![],
            done: false,
        });
    }

    /// Another device says, at `said`, that we lack `group`'s messages since
    /// `since`. True when that is news, and they are asked for.
    pub(super) fn told(&mut self, group: &str, since: u64, said: u64, now: u64) -> bool {
        // Each member dates the same absence a little differently.
        let known = self.catch_up.iter().any(|c| c.group == group && c.since <= since.saturating_add(DAY_MS / 2) && said < c.at + HOUR_MS);
        if !known {
            self.ask(group, since, now);
        }
        !known
    }

    fn lacks_since(&mut self, group: &str, user: &str, since: u64) {
        let at = self.away.entry(group.to_string()).or_default().entry(user.to_string()).or_insert(since);
        *at = since.min(*at);
    }

    /// Whether what we missed in `group` is still being asked for.
    fn lacks(&self, group: &str) -> bool {
        self.catch_up.iter().any(|c| c.group == group && !c.done)
    }
}

impl CatchUp {
    /// Nothing is left to ask: enough members told it all, or each of `others`
    /// did so or has no device in `peers` still to answer.
    fn finished(&self, others: &[&String], peers: &[tailscale::Peer], now: u64) -> bool {
        let all_answered = |user: &String| {
            let mut devices = peers.iter().filter(|p| p.user == *user).peekable();
            devices.peek().is_some() && devices.all(|p| self.asked.contains(&p.id))
        };
        self.whole.len() >= ANSWERS || now > self.until || others.iter().all(|u| self.whole.contains(u) || all_answered(u))
    }
}

/// Whether `wire` tells of a return too old for anyone to still ask about.
pub(super) fn too_late(wire: &super::Wire, now: u64) -> bool {
    matches!(wire.op, Some(Op::Returned { .. })) && now > wire.at.saturating_add(ASK_FOR_MS)
}

/// The kind a conversation's kind takes while we are out of its group.
fn aside(kind: &str) -> String {
    format!("{kind}-left")
}

impl Store {
    /// Move `group`'s conversation and its room's chat aside (`leaving`) or back; the ones that moved.
    fn move_group(&mut self, group: &str, leaving: bool) -> Vec<ConvId> {
        [ConvId::group(group), ConvId::room(group)]
            .into_iter()
            .filter(|conv| {
                let kept = ConvId { kind: aside(&conv.kind), name: conv.name.clone() };
                let (from, to) = if leaving { (conv, &kept) } else { (&kept, conv) };
                self.history.rename(from, to)
            })
            .collect()
    }

    /// Group `old` is called `new` now, whether we are in it or out of it.
    pub(super) fn rename_group(&mut self, old: &str, new: &str) -> bool {
        let moved = self.rename_conv(&ConvId::group(old), &ConvId::group(new));
        self.rename_conv(&ConvId::room(old), &ConvId::room(new));
        for kind in ["group", "room"] {
            let named = |name: &str| ConvId { kind: aside(kind), name: name.to_string() };
            self.history.rename(&named(old), &named(new));
        }
        if self.groups.rename_group(old, new) {
            self.save_groups();
        }
        moved
    }

    /// The panel says we (`me`) are in `groups`, with these members: set aside
    /// the ones we left, bring back the ones we returned to, and note who came and went.
    pub(super) fn groups_learned(&mut self, groups: &HashMap<String, Vec<String>>, me: &str, now: u64) -> Learned {
        let before = self.groups.clone();
        let mut set_aside = self.history.names(&aside("group"));
        set_aside.extend(self.history.names(&aside("room")));
        set_aside.sort();
        set_aside.dedup();
        let mut held = self.history.names("group");
        held.extend(self.history.names("room"));
        // A group nobody wrote in was still ours: leaving it is remembered too.
        held.extend(self.groups.members.keys().filter(|g| !set_aside.contains(g)).cloned());
        held.sort();
        held.dedup();
        let mut left = Vec::new();
        for group in held.iter().filter(|g| !groups.contains_key(*g)) {
            self.history.ensure(&ConvId::group(group));
            left.extend(self.move_group(group, true));
        }
        let mut returned = Vec::new();
        for group in set_aside.into_iter().filter(|g| groups.contains_key(g)) {
            let kept = ConvId { kind: aside("group"), name: group.clone() };
            // A day of margin: someone's message may have been on its way when we left.
            let last = self.history.last(&kept).map(|m| m.at).or_else(|| self.groups.since(&group, me)).unwrap_or(now);
            let since = last.saturating_sub(DAY_MS);
            self.groups.ask(&group, since, now);
            returned.push((group, since));
        }
        if !returned.is_empty() {
            // Before anything moves: cut short, the return is found again.
            self.save_groups();
        }
        for (group, _) in &returned {
            self.move_group(group, false);
        }
        let mut back = Vec::new();
        for (group, members) in groups {
            let new: Vec<&String> = members.iter().filter(|u| self.groups.since(group, u).is_none()).collect();
            if !new.is_empty() {
                let seen = self.first_seen(group);
                let known = self.groups.members.entry(group.clone()).or_default();
                known.extend(new.into_iter().map(|u| (u.clone(), seen.get(u).copied().unwrap_or(now))));
            }
            let known: Vec<String> = self.groups.members.get(group).into_iter().flat_map(BTreeMap::keys).cloned().collect();
            for user in known.into_iter().filter(|u| u != me && !members.contains(u)) {
                self.groups.lacks_since(group, &user, now);
            }
            if let Some(away) = self.groups.away.get_mut(group) {
                back.extend(away.extract_if(.., |user, _| members.contains(user)).map(|(user, since)| (group.clone(), user, since.saturating_sub(DAY_MS))));
            }
        }
        if self.groups != before {
            self.save_groups();
        }
        Learned { left, returned, back }
    }

    /// When `group`'s history first shows each person in it: something they wrote, or that reached them.
    fn first_seen(&self, group: &str) -> HashMap<String, u64> {
        let mut first = HashMap::new();
        self.history.each(&ConvId::group(group), |m| {
            for user in std::iter::once(&m.from).chain(&m.delivered) {
                if !first.contains_key(user) {
                    first.insert(user.clone(), m.at);
                }
            }
        });
        first
    }

    /// `gone` waited for people no longer in its group: it leaves the outbox,
    /// and they are told what they lack once they are back.
    pub(super) fn withdraw(&mut self, gone: &[Pending], now: u64) {
        self.outbox.retain(|x| !gone.iter().any(|p| p.node == x.node && p.wire.id == x.wire.id));
        self.save_outbox();
        for p in gone.iter().filter(|p| p.wire.conv.is_group()) {
            self.groups.lacks_since(&p.wire.conv.name, &p.to_user, p.wire.at.min(now));
        }
        self.save_groups();
    }

    /// Whether we have all `group` wrote since `since`: nothing still asked for,
    /// and messages from before it.
    fn holds_since(&self, group: &str, since: i64) -> bool {
        let oldest = self.history.onward(&ConvId::group(group), (i64::MIN, i64::MIN), 1);
        !self.groups.lacks(group) && oldest.first().is_some_and(|((at, _), _)| *at <= since)
    }

    /// Keep `m`, of `group`'s past, from the member `teller`: a new message, or
    /// their own change to one of theirs. True when something changed.
    fn take_past(&mut self, group: &str, mut m: Message, teller: &str, me: &str, now: u64) -> bool {
        // What we wrote is ours to know: nobody else tells it.
        if m.from == me || !past_ok(&m, now) {
            return false;
        }
        let conv = ConvId::group(group);
        if m.from == teller {
            if let Some(known) = self.history.message(&conv, &m.id) {
                if known.from != teller || known.deleted || (!m.deleted && known.edited_at >= m.edited_at) {
                    return false;
                }
                if m.deleted && self.history.pinned(&conv).as_ref() == Some(&m.id) {
                    self.history.set_pinned(&conv, None);
                }
                return self.update_message(&conv, &m.id, |kept| {
                    kept.text = std::mem::take(&mut m.text);
                    kept.edited_at = m.edited_at;
                    if m.deleted {
                        kept.deleted = true;
                        kept.file = None;
                        kept.reply_to = None;
                        kept.reactions.clear();
                    }
                    true
                });
            }
        }
        m.mine = false;
        m.delivered.clear();
        m.call = None;
        if let Some(file) = m.file.as_mut() {
            file.path = None;
            file.state = FileState::Offered;
        }
        let unread = !m.deleted;
        self.add(&conv, m, unread)
    }
}

/// The limits of a message that arrives by itself, for one told by a member.
fn past_ok(m: &Message, now: u64) -> bool {
    super::id_ok(&m.id)
        && name_ok(&m.from)
        && m.device.len() <= 64
        && m.text.len() <= MAX_TEXT
        && m.at <= now.saturating_add(DAY_MS)
        && m.file.as_ref().is_none_or(|f| f.offer.valid())
        && m.reply_to.as_ref().is_none_or(super::ReplyRef::valid)
        && m.forwarded_from.as_deref().is_none_or(name_ok)
        && m.reactions.iter().all(|(emoji, who)| super::emoji_ok(emoji) && who.iter().all(|u| name_ok(u)))
}

/// What the panel said about our groups takes effect here. Asks nothing itself.
pub(super) fn apply(Learned { left, returned, back }: Learned, me: &Me) {
    for conv in left {
        emit(ChatEvent::Removed(conv));
    }
    for (group, user, since) in back {
        super::post_op(&ConvId::group(&group), Op::Returned { since }, &[user], me, false);
    }
    if !returned.is_empty() {
        super::kick();
    }
    for (group, since) in returned {
        let conv = ConvId::group(&group);
        // A device of ours that was off all along never saw us leave.
        super::post_op(&conv, Op::Returned { since }, &[], me, true);
        emit(ChatEvent::Refilled(conv));
    }
}

/// Whether `who` may fetch the file of message `id`, sent to `to`: in a group,
/// only its members, and nothing from before they came. `sent`: the group's
/// conversation, or room's chat, it was sent in and when; looked up when unknown.
pub(super) fn may_fetch(id: &str, who: &str, to: &[String], sent: Option<(ConvId, u64)>) -> bool {
    let sent_to = to.iter().any(|t| t == who);
    let look_up = |s: &Store| {
        [ConvId::group(""), ConvId::room("")].into_iter().find_map(|shared| {
            [shared.kind.clone(), aside(&shared.kind)].into_iter().find_map(|kind| {
                s.history.names(&kind).into_iter().find_map(|name| {
                    let at = s.history.message(&ConvId { kind: kind.clone(), name: name.clone() }, id)?.at;
                    Some((ConvId { name, ..shared.clone() }, at))
                })
            })
        })
    };
    let Ok(s) = store().lock() else { return false };
    let Some((conv, at)) = sent.or_else(|| look_up(&s)) else { return sent_to };
    let since = s.groups.since(&conv.name, who);
    drop(s);
    let member = me(GROUPS_FRESH).is_some_and(|me| me.groups.get(&conv.name).is_some_and(|m| m.iter().any(|u| u == who)));
    member && (sent_to || (conv.is_group() && since.is_some_and(|since| since <= at)))
}

// ─── Handing out a group's history ──────────────────────────────────────────

/// `/v1/chat-history/<group>/<since>` → (group, since).
fn parse_path(path: &str) -> Option<(&str, u64)> {
    let (group, since) = path.strip_prefix(HISTORY_PREFIX)?.split_once('/')?;
    name_ok(group).then_some((group, since.parse().ok()?))
}

/// A member asks for a group's messages (agent thread): one [`Kind::Chat`]
/// frame each, oldest first, then a [`Kind::ChatAck`] to say that was all, with
/// `true` when we hold the whole time asked for.
pub fn serve_history(stream: TcpStream, peer: IpAddr, headers: &HashMap<String, String>, identity: &Identity, path: &str) {
    let local = stream.local_addr().map(|a| format!("{}:{}", a.ip(), a.port())).unwrap_or_default();
    if let Err(why) = crate::remote::host::verify_caller(headers, peer, &local, path) {
        tailscale::dbg(&format!("chat history: refused {}@{}: {why}", identity.login, identity.device));
        return super::respond(&stream, 401, "Unauthorized");
    }
    let Some((group, asked)) = parse_path(path) else { return super::respond(&stream, 400, "Bad Request") };
    let in_group = |me: Me| me.groups.get(group).is_some_and(|m| m.contains(&identity.login));
    let Some(known) = me(GROUPS_FRESH) else { return super::respond(&stream, 503, "Unavailable") };
    // Whoever is just back asks at once, maybe before we learned of it.
    let member = in_group(known) || me(Duration::ZERO).is_some_and(in_group);
    let since = store().lock().ok().and_then(|s| s.groups.since(group, &identity.login));
    let Some(since) = since.filter(|_| member) else { return super::respond(&stream, 403, "Forbidden") };
    let mut out = &stream;
    let _ = stream.set_write_timeout(Some(Duration::from_secs(30)));
    if out.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/x-biglace-chat\r\n\r\n").is_err() {
        return;
    }
    let conv = ConvId::group(group);
    let start = i64::try_from(asked.max(since)).unwrap_or(i64::MAX);
    let mut from = (start, i64::MIN);
    loop {
        let page = store().lock().map(|s| s.history.onward(&conv, from, PAGE)).unwrap_or_default();
        let Some((last, _)) = page.last() else { break };
        from = *last;
        for (_, mut m) in page {
            // Where a file is on this computer is nobody else's to know.
            if let Some(file) = m.file.as_mut() {
                file.path = None;
                file.state = FileState::Offered;
            }
            m.delivered.clear();
            m.mine = false;
            let Ok(json) = serde_json::to_vec(&m) else { continue };
            if write_frame(&mut out, Kind::Chat, &json).is_err() {
                return;
            }
        }
    }
    let whole = store().lock().is_ok_and(|s| s.holds_since(group, start));
    let _ = write_frame(&mut out, Kind::ChatAck, if whole { b"true" } else { b"false" });
}

// ─── Asking for it ──────────────────────────────────────────────────────────

/// Ask the members in sight for what we missed, in the background, one round at a time.
pub(super) fn catch_up() {
    static ASKING: AtomicBool = AtomicBool::new(false);
    // Out of a group, what it lacks waits for the return.
    let ours = super::me_slot().lock().map(|m| m.groups.clone()).unwrap_or_default();
    let nothing = |s: &Store| s.groups.catch_up.iter().all(|c| c.done || !ours.contains_key(&c.group));
    if store().lock().map_or(true, |s| nothing(&s)) || ASKING.swap(true, Ordering::AcqRel) {
        return;
    }
    let spawned = std::thread::Builder::new().name("biglace-history".into()).spawn(|| {
        ask_members();
        ASKING.store(false, Ordering::Release);
    });
    if spawned.is_err() {
        ASKING.store(false, Ordering::Release);
    }
}

fn ask_members() {
    let Some(me) = me(GROUPS_CHECK) else { return };
    let (wanted, epoch) = store().lock().map(|s| (s.groups.catch_up.clone(), s.epoch)).unwrap_or_default();
    let peers = tailscale::get_peers();
    for asked in wanted.into_iter().filter(|c| !c.done) {
        let mut c = asked.clone();
        let Some(members) = me.groups.get(&c.group) else { continue };
        let others: Vec<&String> = members.iter().filter(|m| **m != me.user).collect();
        for p in peers.iter().filter(|p| p.online && !p.ipv4.is_empty() && others.contains(&&p.user)) {
            if c.whole.len() >= ANSWERS {
                break;
            }
            if c.whole.contains(&p.user) || c.asked.contains(&p.id) || !crate::agent::client::supports(&p.ipv4, HISTORY_CAPABILITY) {
                continue;
            }
            match ask(&p.ipv4, &p.user, &c, &me.user, epoch) {
                Ok(whole) => {
                    c.asked.push(p.id.clone());
                    if whole {
                        c.whole.push(p.user.clone());
                    }
                }
                Err(e) => tailscale::dbg(&format!("chat history: {} didn't answer: {e}", p.hostname)),
            }
        }
        c.done = c.finished(&others, &peers, now_ms());
        if c == asked {
            continue;
        }
        let Ok(mut s) = store().lock() else { return };
        if s.epoch != epoch {
            return;
        }
        // Asked anew meanwhile: that round is still to come.
        if let Some(kept) = s.groups.catch_up.iter_mut().find(|x| **x == asked) {
            *kept = c;
            s.save_groups();
        }
    }
}

/// Take `c`'s messages from `user`'s device at `ip`. Once it told all it had:
/// whether that is the whole time asked for.
fn ask(ip: &str, user: &str, c: &CatchUp, me: &str, epoch: u64) -> Result<bool, String> {
    let path = format!("{HISTORY_PREFIX}{}/{}", c.group, c.since);
    let (stream, mut reader) = crate::remote::client::dial(ip, &path, &[], Duration::from_secs(8)).map_err(|e| format!("{e:?}"))?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(30)));
    let mut taken = 0;
    let mut whole = Err("cut short".to_string());
    for _ in 0..=MAX_PAST {
        match read_frame(&mut reader) {
            Ok((Kind::Chat, payload)) => {
                let Ok(m) = serde_json::from_slice::<Message>(&payload) else { continue };
                let Ok(mut s) = store().lock() else { break };
                // Another network, or out of the group again: not ours to keep.
                if s.epoch != epoch || s.history.names(&aside("group")).contains(&c.group) {
                    whole = Err("no longer wanted".into());
                    break;
                }
                taken += usize::from(s.take_past(&c.group, m, user, me, now_ms()));
            }
            Ok((Kind::ChatAck, payload)) => {
                whole = Ok(payload == b"true");
                break;
            }
            Ok(_) => {}
            Err(e) => {
                whole = Err(e.to_string());
                break;
            }
        }
    }
    let _ = stream.shutdown(std::net::Shutdown::Both);
    if taken > 0 {
        emit(ChatEvent::Refilled(ConvId::group(&c.group)));
    }
    whole
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wrote(id: &str, from: &str, at: u64) -> Message {
        serde_json::from_value(serde_json::json!({"id": id, "from": from, "text": id, "at": at, "mine": from == "tales"})).unwrap()
    }

    fn in_groups(groups: &[(&str, &[&str])]) -> HashMap<String, Vec<String>> {
        groups.iter().map(|(g, m)| (g.to_string(), m.iter().map(|u| u.to_string()).collect())).collect()
    }

    fn scratch(name: &str) -> (std::path::PathBuf, Store) {
        let dir = std::env::temp_dir().join(format!("biglace-chat-{name}-{}", super::super::new_id().unwrap()));
        let store = Store::open(&dir);
        (dir, store)
    }

    fn ids(s: &Store, conv: &ConvId) -> Vec<String> {
        s.history.recent(conv, 50).into_iter().map(|m| m.id).collect()
    }

    /// Out of the group, its messages are nowhere to be read; back in it, they are all there, and the rest is asked for.
    #[test]
    fn left_group_hides_then_returns() {
        let (dir, mut s) = scratch("left");
        let (group, room) = (ConvId::group("familia"), ConvId::room("familia"));
        s.groups_learned(&in_groups(&[("familia", &["tales", "bruna"])]), "tales", 10);
        s.add(&group, wrote("a", "bruna", 5 * DAY_MS), true);
        s.add(&room, wrote("r", "bruna", 5 * DAY_MS), false);
        assert_eq!(s.history.conversations(), [(group.clone(), 1)], "the room's chat is no conversation of the list");

        let learned = s.groups_learned(&in_groups(&[]), "tales", 20);
        assert_eq!(learned, Learned { left: vec![group.clone(), room.clone()], ..Default::default() });
        assert!(s.history.conversations().is_empty());
        assert!(ids(&s, &group).is_empty() && ids(&s, &room).is_empty());
        assert_eq!(s.groups_learned(&in_groups(&[]), "tales", 30), Learned::default(), "said once");

        let mut s = Store::open(&dir);
        let learned = s.groups_learned(&in_groups(&[("familia", &["tales", "bruna"])]), "tales", 40);
        assert_eq!(learned, Learned { returned: vec![("familia".to_string(), 4 * DAY_MS)], ..Default::default() });
        assert_eq!((ids(&s, &group), ids(&s, &room)), (vec!["a".to_string()], vec!["r".to_string()]));
        assert_eq!(s.history.unread(&group), 1);
        assert_eq!(Store::open(&dir).groups.catch_up.len(), 1, "asked for after a restart too");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Renamed while we were out of it, a group still comes back with what it had.
    #[test]
    fn group_renamed_while_away_returns() {
        let (dir, mut s) = scratch("away");
        s.groups_learned(&in_groups(&[("familia", &["tales"])]), "tales", 1);
        s.add(&ConvId::group("familia"), wrote("a", "bruna", 5), false);
        s.groups_learned(&in_groups(&[]), "tales", 2);
        s.rename_group("familia", "silva");
        s.groups_learned(&in_groups(&[("silva", &["tales"])]), "tales", 3);
        assert_eq!(ids(&s, &ConvId::group("silva")), ["a"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Someone new reads from their arrival on; someone who was there before, from when they were first seen.
    #[test]
    fn newcomer_reads_from_arrival() {
        let (dir, mut s) = scratch("since");
        s.add(&ConvId::group("familia"), wrote("0", "bruna", 30), false);
        s.groups_learned(&in_groups(&[("familia", &["tales", "bruna", "joana"])]), "tales", 100);
        s.add(&ConvId::group("familia"), wrote("a", "thiago", 40), false);
        s.groups_learned(&in_groups(&[("familia", &["tales", "bruna", "thiago", "maria"])]), "tales", 200);
        let since = |s: &Store, who: &str| s.groups.since("familia", who);
        assert_eq!((since(&s, "bruna"), since(&s, "thiago"), since(&s, "maria")), (Some(30), Some(40), Some(200)));
        assert_eq!(since(&s, "joana"), Some(100), "nothing shows she was there before");
        // Maria leaves and returns: still from her first arrival.
        s.groups_learned(&in_groups(&[("familia", &["tales", "bruna"])]), "tales", 300);
        s.groups_learned(&in_groups(&[("familia", &["tales", "bruna", "maria"])]), "tales", 400);
        assert_eq!(since(&s, "maria"), Some(200));
        assert_eq!(since(&s, "mallory"), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Someone back in the group is told since when they lack its messages, what was withdrawn from them included.
    #[test]
    fn returning_member_is_told() {
        let (dir, mut s) = scratch("told");
        let (with, without) = (in_groups(&[("familia", &["tales", "bruna"])]), in_groups(&[("familia", &["tales"])]));
        s.groups_learned(&with, "tales", 3 * DAY_MS);
        assert_eq!(s.groups_learned(&without, "tales", 9 * DAY_MS), Learned::default());
        let wire = super::super::Wire { at: 5 * DAY_MS, ..super::super::Wire::op(ConvId::group("familia"), Op::Pin { target: None }).unwrap() };
        s.outbox = vec![Pending { wire, to_user: "bruna".into(), node: "n".into() }];
        let gone = s.outbox.clone();
        s.withdraw(&gone, 10 * DAY_MS);
        assert!(s.outbox.is_empty());
        let mut s = Store::open(&dir);
        let back = vec![("familia".to_string(), "bruna".to_string(), 4 * DAY_MS)];
        assert_eq!(s.groups_learned(&with, "tales", 11 * DAY_MS), Learned { back, ..Default::default() });
        assert_eq!(s.groups_learned(&with, "tales", 12 * DAY_MS), Learned::default(), "told once");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// One return is asked for once, however many members tell of it; a later one is asked for again.
    #[test]
    fn one_return_is_asked_once() {
        let mut log = GroupLog::default();
        let (since, now) = (10 * DAY_MS, 20 * DAY_MS);
        assert!(log.told("familia", since, now, now));
        assert!(!log.told("familia", since + 5, now + 1, now + 2), "another member's date for it");
        log.catch_up[0].done = true;
        assert!(!log.told("familia", since, now - 1, now + DAY_MS), "said back then, heard late");
        assert!(log.told("familia", since - DAY_MS, now, now), "lacks more than was asked for");
        assert!(log.told("familia", now + DAY_MS, now + 3 * DAY_MS, now + 3 * DAY_MS), "out again since");
        assert_eq!(log.catch_up.len(), 1);
    }

    /// A member's new phone knows little: their computer is asked too.
    #[test]
    fn every_device_is_asked() {
        let device = |user: &str, id: &str| tailscale::Peer { user: user.into(), id: id.into(), ..Default::default() };
        let (bruna, maria) = ("bruna".to_string(), "maria".to_string());
        let peers = [device("bruna", "phone"), device("bruna", "computer")];
        let mut log = GroupLog::default();
        log.ask("familia", 0, 0);
        let c = &mut log.catch_up[0];
        c.asked = vec!["phone".into()];
        assert!(!c.finished(&[&bruna], &peers, 1));
        c.asked.push("computer".into());
        assert!(c.finished(&[&bruna], &peers, 1));
        assert!(!c.finished(&[&bruna, &maria], &peers, 1), "maria has no device in sight yet");
        assert!(c.finished(&[&bruna, &maria], &peers, ASK_FOR_MS + 1));
        c.asked = vec!["computer".into()];
        c.whole = vec![bruna.clone()];
        assert!(c.finished(&[&bruna], &peers, 1), "one device told it all");
    }

    /// Out again before the first absence was told: both are asked for.
    #[test]
    fn pending_absence_survives_leaving_again() {
        let (dir, mut s) = scratch("again");
        let with = in_groups(&[("familia", &["tales", "bruna"])]);
        s.groups_learned(&with, "tales", 5 * DAY_MS);
        s.add(&ConvId::group("familia"), wrote("a", "bruna", 5 * DAY_MS), false);
        s.groups_learned(&in_groups(&[]), "tales", 6 * DAY_MS);
        s.groups_learned(&with, "tales", 50 * DAY_MS);
        assert!(!s.holds_since("familia", 50), "still lacks the first absence");
        s.add(&ConvId::group("familia"), wrote("b", "bruna", 50 * DAY_MS), false);
        s.groups_learned(&in_groups(&[]), "tales", 51 * DAY_MS);
        s.groups_learned(&with, "tales", 60 * DAY_MS);
        assert_eq!(s.groups.catch_up[0].since, 4 * DAY_MS);
        s.groups.catch_up[0].done = true;
        let held = |at: u64| s.holds_since("familia", i64::try_from(at).unwrap());
        assert!(held(5 * DAY_MS) && !held(4 * DAY_MS), "whole from the first message on");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A person's new name follows to what waits for them and to when they came.
    #[test]
    fn renamed_member_keeps_what_waits() {
        let (dir, mut s) = scratch("person");
        s.groups_learned(&in_groups(&[("familia", &["tales", "bruna"])]), "tales", 7);
        let wire = super::super::Wire::op(ConvId::group("familia"), Op::Pin { target: None }).unwrap();
        s.outbox = vec![Pending { wire, to_user: "bruna".into(), node: "n".into() }];
        s.rename_person("bruna", "bru");
        assert_eq!((s.outbox[0].to_user.as_str(), s.groups.since("familia", "bru")), ("bru", Some(7)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A member tells the past: never our own words, and changes only to theirs.
    #[test]
    fn past_is_taken_by_the_rules() {
        let (dir, mut s) = scratch("past");
        let group = ConvId::group("familia");
        s.add(&group, wrote("b1", "bruna", 5), false);
        let mut take = |m: Message, teller: &str| s.take_past("familia", m, teller, "tales", 100);
        assert!(take(wrote("t1", "thiago", 6), "bruna"));
        assert!(!take(wrote("t1", "thiago", 6), "maria"), "known already");
        assert!(!take(wrote("x", "tales", 7), "bruna"), "said to be ours");
        assert!(!take(wrote("y", "../x", 7), "bruna"));
        assert!(!take(wrote("z", "bruna", 3 * DAY_MS), "bruna"), "from the future");
        let edited = Message { text: "new".into(), edited_at: 9, ..wrote("b1", "bruna", 5) };
        assert!(!take(edited.clone(), "maria"), "not theirs to change");
        assert!(take(edited, "bruna"));
        assert_eq!(s.history.message(&group, "b1").unwrap().text, "new");
        assert_eq!(ids(&s, &group), ["b1", "t1"]);
        assert_eq!(s.history.unread(&group), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn history_path_reads_back() {
        assert_eq!(parse_path("/v1/chat-history/big-linux/12"), Some(("big-linux", 12)));
        for bad in ["/v1/chat-history/a", "/v1/chat-history/../1", "/v1/chat-history/a/-1", "/v1/chat-history/a/1/2"] {
            assert_eq!(parse_path(bad), None, "{bad}");
        }
    }
}
