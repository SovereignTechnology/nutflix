//! What the window knows about the node, and how each message from the worker changes it
//! ([`State::reduce`]). Everything the node sends is cleaned here, on arrival
//! ([`crate::text`]), so nothing drawn later has to remember to.

use std::collections::{BTreeSet, HashSet, VecDeque};

use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::proto::{
    self, AddOk, Call, Class, ErrorCode, HelloOk, KeyCreateOk, KeysOk, ListOk, LookupOk, Publish,
    PublishOk, Reason, RemoveOk, SettingsGetOk, SettingsSetOk, StatusOk,
};
use crate::worker::{Msg, Refusal};
use crate::{npub, text};

/// The notices kept; the newest is shown.
pub const NOTICES: usize = 5;
/// The videos of one creator the window shows at most: as many as a node reads of one
/// (`docs/nfx/control.md` §4.6), whatever it sends.
pub const MAX_OFFERS: usize = 1000;
/// The network a creator is looked up on when the node holds no video to tell by.
pub const NETWORK: &str = "nfx:testnet:1";

/// Where the connection stands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Conn {
    Connecting,
    Up,
    /// Not connected, and why (clean).
    Down(String),
}

/// One video as the window shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    /// Its address as the node sent it: what requests about it carry. Never drawn raw.
    pub a: String,
    /// Clean.
    pub title: String,
    pub state: proto::State,
    /// Clean.
    pub detail: Option<String>,
    pub paused: bool,
    /// Published by this node's creator keys: its files are never deleted from here.
    pub published: bool,
    pub size: u64,
    pub held: u64,
    pub received: u64,
    /// `None` from a node that does not count it.
    pub sent: Option<u64>,
    pub seeders: u32,
}

impl Row {
    fn of(v: proto::Video) -> Self {
        Self {
            title: text::title(&v.title),
            detail: v
                .detail
                .as_deref()
                .map(|d| text::line(d, text::DETAIL))
                .filter(|d| !d.is_empty()),
            state: v.state,
            paused: v.paused,
            published: v.reasons.contains(&Reason::Published),
            size: v.size,
            // Never more than the whole, once the whole is known.
            held: if v.size > 0 {
                v.held.min(v.size)
            } else {
                v.held
            },
            received: v.received,
            sent: v.sent,
            seeders: v.seeders,
            a: v.a,
        }
    }

    /// Downloading: on its way and not paused.
    pub fn downloading(&self) -> bool {
        !self.paused && matches!(self.state, proto::State::Resolving | proto::State::Fetching)
    }

    /// Seeding, in any of the states that serve.
    pub fn seeding(&self) -> bool {
        !self.paused
            && matches!(
                self.state,
                proto::State::Seeding
                    | proto::State::Unannounced
                    | proto::State::AwaitingRelay
                    | proto::State::Serving
            )
    }

    /// How much of it is held, 0.0 to 1.0; `None` while its size is not known.
    pub fn progress(&self) -> Option<f32> {
        (self.size > 0).then(|| (self.held as f64 / self.size as f64).clamp(0.0, 1.0) as f32)
    }

    /// The video's own id, clean: what a row without a title can be told apart by.
    pub fn id(&self) -> String {
        id(&self.a)
    }
}

/// The last part of an address, a video's own id, clean.
pub fn id(a: &str) -> String {
    text::line(a.rsplit(':').next().unwrap_or(""), 64)
}

/// `a` whole, as the node sent it, if it is one plain line that reads as a video's address:
/// never a cut or cleaned copy, which would name another video or none.
pub fn plain(a: &str) -> bool {
    // Cleaning keeps single spaces; an address has none.
    a.starts_with("38504:")
        && !a.contains(char::is_whitespace)
        && text::line(a, proto::limit::ADDRESS) == a
}

/// What a lookup found of one creator, page by page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Creator {
    /// As they were asked for.
    pub npub: String,
    pub namespace: String,
    /// Newest first, each once.
    pub videos: Vec<Offer>,
    /// The cursor of the page after these, while there is one.
    pub next: Option<String>,
    /// The creator may have videos the node did not read.
    pub incomplete: bool,
}

/// A video a lookup found, which the window offers to add.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Offer {
    /// Its address as the node sent it: what an `add` carries. Never drawn raw.
    pub a: String,
    /// Clean.
    pub title: String,
    /// The day it was published, when that is known.
    pub day: Option<String>,
    /// The library holds it.
    pub held: bool,
    /// Why it was not added when it was asked for (clean).
    pub refused: Option<String>,
}

impl Offer {
    pub fn id(&self) -> String {
        id(&self.a)
    }
}

/// How the last publish ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Published {
    /// It is out: its address as the node sent it (never drawn raw), and how many relays
    /// took it.
    Out { a: String, relays: u32 },
    /// The node refused it or failed at it, and why (clean).
    Refused(String),
    /// The node no longer holds how it went.
    Unknown,
    /// Another node answers now than the one that was sent it, which may still be at it: how it
    /// went is asked once that one answers again.
    Elsewhere(Publish),
}

/// A line at the foot of the window about something that happened.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Notice {
    pub text: String,
    /// Something failed.
    pub bad: bool,
    /// The request that failed, as [`key`] has it: the notice goes once it is sent again.
    of: Option<String>,
}

#[derive(Debug, Default)]
pub struct State {
    pub conn: Option<Conn>,
    pub hello: Option<HelloOk>,
    pub status: Option<StatusOk>,
    pub rows: Vec<Row>,
    /// The node listed only its first [`proto::MAX_LISTED`].
    pub truncated: bool,
    pub held_bytes: Option<u64>,
    pub cap_bytes: Option<u64>,
    pub settings: Option<SettingsGetOk>,
    /// Why the node refused the last `settings.get` (clean), until one is answered.
    pub settings_refused: Option<String>,
    /// What the last lookup found.
    pub creator: Option<Creator>,
    /// The creator keys the node holds, as npubs, once it has said.
    pub keys: Option<Vec<String>>,
    /// Why the node refused the last `keys` (clean), until one is answered.
    pub keys_refused: Option<String>,
    /// The key the node has just made for this window, for the form to take up.
    pub made_key: Option<String>,
    /// The publish the node is at. It goes on when the connection is lost: this stays until
    /// how it went is known, or known not to be.
    pub publishing: Option<Publish>,
    /// The node has said, on this connection, that it is at that publish. Before it has, the
    /// request may still wait in this window, behind one the node has not answered yet.
    pub at_publish: bool,
    /// How the last publish went, until the next is sent.
    pub published: Option<Published>,
    /// The last publish sent, by its attempt, and the node it was sent to.
    last_publish: Option<(String, Option<String>)>,
    pub notices: VecDeque<Notice>,
    /// Requests sent and not yet answered, as `"<method> <address>"`.
    pending: BTreeSet<String>,
    /// A `settings.set` was answered (or lost), and no `settings.get` since has said what
    /// the node has now.
    resync: bool,
    /// The node answered `shutdown`.
    pub stopped: bool,
    /// Another node answers at the socket than before, or one that may be another: what was
    /// asked of the one before, and still waits in the window, is not to be asked of this one.
    /// The window takes it.
    pub moved: bool,
    /// A video whose `add` never went out, by address: the window takes it, to ask again.
    pub unsent: Option<String>,
}

impl State {
    pub fn new() -> Self {
        Self {
            conn: Some(Conn::Connecting),
            ..Self::default()
        }
    }

    pub fn conn(&self) -> &Conn {
        self.conn.as_ref().unwrap_or(&Conn::Connecting)
    }

    pub fn up(&self) -> bool {
        self.conn() == &Conn::Up
    }

    /// The node offers capability `cap`.
    pub fn offers(&self, cap: &str) -> bool {
        self.up() && self.hello.as_ref().is_some_and(|h| h.has(cap))
    }

    /// Setting `name` was fixed on the node's command line.
    pub fn pinned(&self, name: &str) -> bool {
        let named = |list: &[String]| list.iter().any(|p| p == name);
        self.hello.as_ref().is_some_and(|h| named(&h.pinned))
            || self.settings.as_ref().is_some_and(|s| named(&s.pinned))
    }

    /// Note that `call` was sent, so its button waits for the answer, and what the one before
    /// it came to is no longer shown.
    pub fn begin(&mut self, call: &Call) {
        let key = key(call);
        self.notices.retain(|n| n.of.as_ref() != Some(&key));
        self.pending.insert(key);
        match call {
            Call::Publish(p) => {
                self.publishing = Some(p.clone());
                self.at_publish = false;
                self.published = None;
                let node = self.hello.as_ref().and_then(|h| h.node.clone());
                self.last_publish = Some((p.attempt.clone(), node));
            }
            Call::Lookup(l) if l.cursor.is_none() => self.creator = None,
            Call::Keys => self.keys_refused = None,
            Call::Add(v) => {
                if let Some(o) = self.offer(&v.a) {
                    o.refused = None;
                }
            }
            _ => {}
        }
    }

    /// A request `method` about video `a` (`""` for one about no video) is waiting for its
    /// answer.
    pub fn waiting(&self, method: &str, a: &str) -> bool {
        self.pending.contains(&format!("{method} {a}"))
    }

    /// The video an `add` is waiting for its answer about, by address.
    pub fn adding(&self) -> Option<&str> {
        self.pending.iter().find_map(|k| k.strip_prefix("add "))
    }

    /// The node said last that seeding is off: it takes no `add`, `resume` or `publish` then.
    pub fn seeding_off(&self) -> bool {
        self.status.is_some_and(|s| !s.seeding_on)
    }

    /// What the videos still to be added wait for, when that is more than their turn: asked for
    /// now, the node would refuse them all at once, one after the other.
    pub fn adds_wait(&self) -> Option<&'static str> {
        if self.stopped || self.waiting("shutdown", "") {
            return Some("The node is stopping: this goes on once a node answers here again.");
        }
        if self.seeding_off() {
            return Some("Seeding is off: this goes on once it is on.");
        }
        self.status
            .is_some_and(|s| s.relays_connected == 0)
            .then_some("None of the node's relays is connected: this goes on once one is.")
    }

    /// The network a creator is looked up on unless another is typed: that of most of the
    /// node's videos when the window connected.
    pub fn network(&self) -> &str {
        self.hello
            .as_ref()
            .and_then(|h| h.namespaces.first())
            .map_or(NETWORK, String::as_str)
    }

    fn offer(&mut self, a: &str) -> Option<&mut Offer> {
        self.creator.as_mut()?.videos.iter_mut().find(|o| o.a == a)
    }

    /// A save of the options is on its way, or done and not yet read back: the form waits.
    pub fn saving(&self) -> bool {
        self.resync
            || self
                .pending
                .contains(&key(&Call::SettingsSet(Default::default())))
    }

    /// Any request about video `a` is waiting.
    pub fn busy(&self, a: &str) -> bool {
        self.pending
            .iter()
            .any(|k| k.split_once(' ').is_some_and(|(_, x)| x == a))
    }

    pub fn notice(&mut self, text: impl Into<String>, bad: bool) {
        self.note(text.into(), bad, None);
    }

    /// Say that `call` failed, until it is sent again.
    fn failed(&mut self, call: &Call, text: String) {
        self.note(text, true, Some(key(call)));
    }

    fn note(&mut self, text: String, bad: bool, of: Option<String>) {
        self.notices.push_back(Notice { text, bad, of });
        while self.notices.len() > NOTICES {
            self.notices.pop_front();
        }
    }

    /// What a message from the worker changes.
    pub fn reduce(&mut self, msg: Msg) {
        match msg {
            Msg::Up(hello) => {
                let hello = clean_hello(hello);
                // The same node only if both give the same key: one that gives none may be
                // any, at each new connection.
                if let Some(before) = &self.hello
                    && (before.node.is_none() || before.node != hello.node)
                {
                    self.moved = true;
                    self.creator = None;
                }
                // What another node is at is not under way here.
                let sent_to = self.last_publish.as_ref().map(|(_, node)| node);
                if sent_to.is_some_and(|node| *node != hello.node)
                    && let Some(p) = self.publishing.take()
                {
                    self.published = Some(Published::Elsewhere(p));
                }
                self.conn = Some(Conn::Up);
                self.hello = Some(hello);
                self.stopped = false;
                self.at_publish = false;
                // The options are this connection's node's to give: it may have restarted
                // with others. Until it gives them there is no form; a save whose outcome is
                // in doubt still waits for them.
                self.settings = None;
                self.settings_refused = None;
                // So are its creator keys.
                self.keys = None;
                self.keys_refused = None;
            }
            Msg::Down(why) => {
                // Whatever was in flight is lost with the connection, but a publish: the node
                // goes on with that, and the worker reads how it went.
                self.pending.clear();
                self.status = None;
                self.at_publish = false;
                self.conn = Some(Conn::Down(text::line(&why, text::DETAIL)));
            }
            Msg::Unsent(call) => {
                self.ended(&call);
                if let Call::Add(v) = call {
                    self.unsent = Some(v.a);
                }
            }
            Msg::Running(attempt) => {
                // The node that was sent it is back, and still at it.
                if let Some(Published::Elsewhere(p)) = &self.published
                    && p.attempt == attempt
                {
                    self.publishing = Some(p.clone());
                    self.published = None;
                }
                self.at_publish = self
                    .publishing
                    .as_ref()
                    .is_some_and(|p| p.attempt == attempt);
            }
            Msg::Answer {
                call,
                result,
                polled,
            } => {
                self.ended(&call);
                match result {
                    Ok(value) => self.answered(&call, value),
                    // Shown in Options until a read is answered; the worker asks again.
                    Err(r) if matches!(call, Call::SettingsGet) => {
                        self.settings_refused = Some(text::line(&r.text, text::DETAIL));
                    }
                    // Shown in Publish, with a button to ask again.
                    Err(r) if matches!(call, Call::Keys) => {
                        self.keys_refused = Some(text::line(&r.text, text::DETAIL));
                    }
                    // A poll that fails says so once on the connection, not every tick.
                    Err(_) if polled => {}
                    Err(r) => self.refused(&call, &r),
                }
            }
            Msg::Unknown(call) => {
                self.ended(&call);
                match &call {
                    Call::Publish(p) => self.went(p, Published::Unknown),
                    Call::Add(v) => {
                        if let Some(o) = self.offer(&v.a) {
                            o.refused =
                                Some("the connection was lost before the node answered".into());
                        }
                    }
                    _ => {}
                }
                let text = match call.class() {
                    // Said once the node no longer holds how it went (`docs/nfx/control.md`
                    // §4.9).
                    _ if matches!(call, Call::Publish(_)) => format!(
                        "{}: whether it was done is not known; the node's log has the cause, if there was one",
                        what(&call)
                    ),
                    Class::Read => format!("{} failed: the connection was lost", what(&call)),
                    Class::Change | Class::Destructive => format!(
                        "{}: the connection was lost before the node answered, so whether it was done is not known",
                        what(&call)
                    ),
                };
                self.failed(&call, text);
            }
        }
    }

    /// `call` is over, whatever came of it.
    fn ended(&mut self, call: &Call) {
        self.pending.remove(&key(call));
        // Whatever came of a save, the worker reads the options back next.
        self.resync |= matches!(call, Call::SettingsSet(_));
        if let Call::Publish(p) = call
            && self
                .publishing
                .as_ref()
                .is_some_and(|q| q.attempt == p.attempt)
        {
            self.publishing = None;
            self.at_publish = false;
        }
    }

    /// How `p` went. It may be known only after another was sent, once the node that was sent
    /// it answers again: the form shows the last one's, and a notice names any other.
    fn went(&mut self, p: &Publish, how: Published) {
        if matches!(&self.last_publish, Some((last, _)) if *last == p.attempt) {
            self.published = Some(how);
        }
    }

    fn answered(&mut self, call: &Call, value: Value) {
        let unreadable = |s: &mut Self| {
            s.notice(
                format!("{}: the node's answer could not be read", action(call)),
                true,
            );
        };
        match call {
            Call::List(_) => {
                let Some(list) = read::<ListOk>(value) else {
                    return unreadable(self);
                };
                if !list.unchanged {
                    let mut videos = list.videos.unwrap_or_default();
                    videos.truncate(proto::MAX_LISTED);
                    self.rows = videos.into_iter().map(Row::of).collect();
                    self.truncated = list.truncated;
                    // What is offered of a creator is held when the library says so now.
                    if let Some(c) = &mut self.creator {
                        let library: HashSet<&str> =
                            self.rows.iter().map(|r| r.a.as_str()).collect();
                        for o in &mut c.videos {
                            o.held = library.contains(o.a.as_str());
                            if o.held {
                                // It got there after all.
                                o.refused = None;
                            }
                        }
                    }
                }
                self.held_bytes = list.held_bytes.or(self.held_bytes);
                self.cap_bytes = list.cap_bytes.or(self.cap_bytes);
            }
            Call::Status => match read::<StatusOk>(value) {
                Some(status) => self.status = Some(status),
                None => unreadable(self),
            },
            Call::SettingsGet => match read::<SettingsGetOk>(value) {
                Some(mut s) => {
                    for list in [&mut s.settings.relays, &mut s.settings.iroh_relays] {
                        list.truncate(proto::limit::RELAYS);
                        for url in list.iter_mut() {
                            *url = text::line(url, proto::limit::URL);
                        }
                    }
                    s.pinned.truncate(8);
                    self.settings = Some(s);
                    self.settings_refused = None;
                    self.resync = false;
                }
                // As a refusal: Options says why it has none yet, and a save waits on.
                None => {
                    self.settings_refused = Some("the node's answer could not be read".into());
                }
            },
            Call::Add(v) => match read::<AddOk>(value) {
                Some(_) => {
                    if let Some(o) = self.offer(&v.a) {
                        o.held = true;
                    }
                    self.notice(
                        format!("Added {}: downloading, then seeding", short_a(&v.a)),
                        false,
                    );
                }
                None => unreadable(self),
            },
            Call::Lookup(asked) => match read::<LookupOk>(value) {
                Some(page) => self.found(asked, page),
                None => unreadable(self),
            },
            Call::Keys => match read::<KeysOk>(value) {
                Some(k) => {
                    let mut keys: Vec<String> = Vec::new();
                    for npub in k.keys {
                        if keys.len() < proto::MAX_KEYS
                            && npub::key(&npub).is_some()
                            && !keys.contains(&npub)
                        {
                            keys.push(npub);
                        }
                    }
                    self.keys = Some(keys);
                }
                None => self.keys_refused = Some("the node's answer could not be read".into()),
            },
            Call::KeyCreate => {
                match read::<KeyCreateOk>(value).filter(|k| npub::key(&k.npub).is_some()) {
                    Some(k) => {
                        match &mut self.keys {
                            Some(keys) if !keys.contains(&k.npub) => keys.push(k.npub.clone()),
                            Some(_) => {}
                            // It may hold others: Publish asks for them all.
                            None => self.keys_refused = None,
                        }
                        self.notice(
                            format!("Made the creator key {}", short_npub(&k.npub)),
                            false,
                        );
                        self.made_key = Some(k.npub);
                    }
                    None => unreadable(self),
                }
            }
            Call::Publish(p) => match read::<PublishOk>(value) {
                Some(ok) => {
                    self.notice(
                        format!(
                            "Published {}: {} took it",
                            short_a(&ok.a),
                            text::count(ok.relays as usize, "relay")
                        ),
                        false,
                    );
                    let (a, relays) = (ok.a, ok.relays);
                    self.went(p, Published::Out { a, relays });
                }
                None => {
                    self.went(p, Published::Unknown);
                    unreadable(self);
                }
            },
            Call::Pause(v) => self.notice(format!("Paused {}", short_a(&v.a)), false),
            Call::Resume(v) => self.notice(format!("Resumed {}", short_a(&v.a)), false),
            Call::Remove(r) => match read::<RemoveOk>(value) {
                Some(ok) if ok.deleted_bytes > 0 => self.notice(
                    format!(
                        "Removed {} and deleted {}",
                        short_a(&r.a),
                        text::bytes(ok.deleted_bytes)
                    ),
                    false,
                ),
                Some(_) => self.notice(format!("Removed {}; its files stay", short_a(&r.a)), false),
                None => unreadable(self),
            },
            Call::SettingsSet(_) => match read::<SettingsSetOk>(value) {
                Some(ok) if ok.restarted => self.notice("Options saved; the node restarted", false),
                Some(_) => self.notice("Options saved", false),
                None => unreadable(self),
            },
            Call::Shutdown => {
                self.stopped = true;
                self.notice("The node is stopping", false);
            }
            Call::Hello(_) | Call::Sources(_) | Call::Routes(_) | Call::PublishStatus(_) => {}
        }
    }

    /// A page of what a creator has: the first of a new lookup, or the one after what is
    /// shown. A page of a lookup that is shown no longer is dropped.
    fn found(&mut self, asked: &proto::Lookup, page: LookupOk) {
        let mut c = match (&asked.cursor, self.creator.take()) {
            (None, _) => Creator {
                npub: asked.npub.clone(),
                namespace: asked.namespace.clone(),
                videos: Vec::new(),
                next: None,
                incomplete: false,
            },
            (Some(after), Some(shown))
                if shown.next.as_ref() == Some(after)
                    && (&shown.npub, &shown.namespace) == (&asked.npub, &asked.namespace) =>
            {
                shown
            }
            (Some(_), shown) => {
                self.creator = shown;
                return;
            }
        };
        let library: HashSet<&str> = self.rows.iter().map(|r| r.a.as_str()).collect();
        let mut seen: HashSet<String> = c.videos.iter().map(|o| o.a.clone()).collect();
        // What an address of this creator on this network begins with.
        let theirs = npub::key(&asked.npub).map(|key| format!("38504:{key}:{}:", asked.namespace));
        for v in page.videos.into_iter().take(proto::LOOKUP_PAGE) {
            let of_theirs = theirs
                .as_ref()
                .and_then(|theirs| v.a.strip_prefix(theirs))
                .is_some_and(|id| !id.is_empty());
            // Another's, shown as this creator's; one no `add` could name; one shown already.
            if !of_theirs || !plain(&v.a) || !seen.insert(v.a.clone()) {
                continue;
            }
            c.videos.push(Offer {
                title: text::title(&v.title),
                day: text::day(v.published_at),
                held: v.held || library.contains(v.a.as_str()),
                refused: None,
                a: v.a,
            });
        }
        c.next = page.next;
        c.incomplete |= page.incomplete;
        if c.videos.len() >= MAX_OFFERS {
            c.videos.truncate(MAX_OFFERS);
            c.incomplete |= c.next.take().is_some();
        }
        self.creator = Some(c);
    }

    fn refused(&mut self, call: &Call, r: &Refusal) {
        let why = self.why(call, r);
        match call {
            Call::Publish(p) => self.went(p, Published::Refused(why.clone())),
            Call::Add(v) => {
                if let Some(o) = self.offer(&v.a) {
                    o.refused = Some(why.clone());
                }
            }
            _ => {}
        }
        self.failed(call, format!("{} failed: {why}", what(call)));
    }

    /// Why the node refused `call`, for people: what its code means for that request, where
    /// the code's own words do not say it (`docs/nfx/control.md` §4).
    fn why(&self, call: &Call, r: &Refusal) -> String {
        use ErrorCode as E;
        let about = |field: &str| r.field.as_deref() == Some(field);
        let own = match (call, r.code) {
            (Call::Add(_) | Call::Resume(_) | Call::Publish(_), Some(E::Unavailable))
                if self.seeding_off() =>
            {
                "seeding is off: turn it on in Options first"
            }
            (Call::Add(_), Some(E::Conflict)) => "the node holds it already",
            (Call::Add(_), Some(E::NotFound)) => {
                "no relay that answered has it, or its creator withdrew it"
            }
            (Call::Add(_), Some(E::Unavailable)) => "no relay or seeder answered in time",
            (Call::Add(_), Some(E::OverCap)) => {
                "it would not fit under the storage cap, or the library is full (nothing was removed to make room)"
            }
            // It breaks NFX-05, and every seeder has the same bytes.
            (Call::Add(_), Some(E::Denied)) => {
                "the video itself is broken, and every copy of it is the same"
            }
            (Call::Remove(_), Some(E::Denied)) => {
                "a video published from this node keeps its files"
            }
            (Call::Lookup(_), Some(E::Unavailable)) => "none of the node's relays could be asked",
            (Call::Lookup(_), Some(E::Invalid)) if about("npub") => {
                "that is no creator's npub: check that it was copied whole"
            }
            (Call::Lookup(_), Some(E::Invalid)) if about("namespace") => {
                "that is no network's name, such as nfx:testnet:1"
            }
            (Call::KeyCreate, Some(E::OverCap)) => "the node holds as many creator keys as it may",
            (Call::Publish(_), Some(E::NotFound)) => "the node does not hold that creator key",
            (Call::Publish(_), Some(E::Invalid)) if about("package") => {
                "the node cannot take the package. It must be a folder nutflix-package made, on the node's machine, that belongs to the node's user, that nobody else can write to and that holds no links. The node's log says what was wrong"
            }
            (Call::Publish(_), Some(E::OverCap)) => "the library is full: remove a video first",
            (Call::Publish(_), Some(E::Conflict)) => "the node is at another publish",
            (Call::Publish(_), Some(E::Unavailable)) => {
                "no relay said that it took it (one may have it all the same), or the node was stopping"
            }
            (Call::Publish(_), Some(E::Internal)) => {
                "the node failed at it, and the video may be out already. The node's log says which"
            }
            // The names of settings follow; an address is not repeated.
            (Call::SettingsSet(_), Some(E::Pinned)) => return r.text.clone(),
            (Call::SettingsSet(_), Some(E::Unavailable)) => {
                "the node is at another change, such as adding or publishing a video: save again once that is done"
            }
            (_, Some(E::Pinned)) => "the node's command line names it, and only that changes it",
            (_, Some(E::Internal)) => "the node failed at it: its log says why",
            _ => return r.text.clone(),
        };
        own.to_owned()
    }
}

/// `hello` with every string cleaned and every list capped.
fn clean_hello(mut h: HelloOk) -> HelloOk {
    h.version = text::line(&h.version, 40);
    h.node = h.node.map(|n| text::short(&n, 64));
    for list in [&mut h.caps, &mut h.pinned, &mut h.namespaces] {
        list.truncate(16);
        for s in list.iter_mut() {
            *s = text::line(s, proto::limit::NAMESPACE);
        }
    }
    h
}

fn read<T: DeserializeOwned>(value: Value) -> Option<T> {
    serde_json::from_value(value).ok()
}

fn key(call: &Call) -> String {
    let a = match call {
        Call::Add(v) | Call::Pause(v) | Call::Resume(v) | Call::Sources(v) | Call::Routes(v) => {
            v.a.as_str()
        }
        Call::Remove(r) => r.a.as_str(),
        _ => "",
    };
    format!("{} {a}", call.method())
}

/// An npub as a line shows it.
pub fn short_npub(npub: &str) -> String {
    text::ends(npub, 12, 8)
}

/// What a request does, for people.
pub fn action(call: &Call) -> &'static str {
    match call {
        Call::Hello(_) => "Connecting",
        Call::Status | Call::List(_) => "Reading the library",
        Call::Sources(_) | Call::Routes(_) => "Reading the details",
        Call::SettingsGet => "Reading the options",
        Call::SettingsSet(_) => "Saving the options",
        Call::Lookup(_) => "Looking up the creator",
        Call::Add(_) => "Adding",
        Call::Pause(_) => "Pausing",
        Call::Resume(_) => "Resuming",
        Call::Remove(_) => "Removing",
        Call::Keys => "Reading the creator keys",
        Call::KeyCreate => "Making a creator key",
        Call::Publish(_) => "Publishing",
        Call::PublishStatus(_) => "Reading how a publish went",
        Call::Shutdown => "Stopping the node",
    }
}

/// What a request does, and to which video: of `add`s and publishes there may be several.
fn what(call: &Call) -> String {
    match call {
        Call::Publish(p) => format!("{} “{}”", action(call), text::title(&p.title)),
        Call::Add(v) => format!("{} {}", action(call), short_a(&v.a)),
        _ => action(call).to_owned(),
    }
}

/// An address as a notice names it: the video's id, clean.
pub fn short_a(a: &str) -> String {
    let id = text::line(a.rsplit(':').next().unwrap_or(""), 48);
    if id.is_empty() {
        "the video".into()
    } else {
        format!("“{id}”")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fake::Fake;
    use crate::proto::{List, Remove, VideoRef};

    fn answer(fake: &mut Fake, call: Call) -> Msg {
        let result = fake
            .answer(&call)
            .map_err(|e| Refusal::from(&crate::socket::Error::Node(e)));
        Msg::Answer {
            call,
            result,
            polled: false,
        }
    }

    fn listed(fake: &mut Fake) -> State {
        let mut s = State::new();
        let hello = fake
            .answer(&Call::Hello(proto::Hello {
                proto: 1,
                client: "t".into(),
            }))
            .unwrap();
        s.reduce(Msg::Up(serde_json::from_value(hello).unwrap()));
        s.reduce(answer(fake, Call::List(List::default())));
        s
    }

    #[test]
    fn titles_and_details_are_clean_on_arrival() {
        let mut fake = Fake::new();
        let s = listed(&mut fake);
        assert_eq!(s.rows.len(), 4);
        let disguised = s.rows.iter().find(|r| r.a.ends_with(":disguised")).unwrap();
        assert_eq!(disguised.title, "Holidaygpj.exe");
        let gone = s.rows.iter().find(|r| r.a.ends_with(":gone")).unwrap();
        assert_eq!(
            gone.detail.as_deref(),
            Some("no seeder answered within 60 s")
        );
        assert!(s.rows[0].published && !s.rows[1].published);
        assert_eq!(s.rows[1].progress(), Some(1.0 / 3.0));
        assert!(s.rows[1].downloading() && s.rows[0].seeding());
    }

    #[test]
    fn an_unchanged_list_keeps_the_rows_and_a_change_replaces_them() {
        let mut fake = Fake::new();
        let mut s = listed(&mut fake);
        s.reduce(answer(
            &mut fake,
            Call::List(List {
                rev: Some(1),
                cursor: None,
            }),
        ));
        assert_eq!(s.rows.len(), 4);
        let a = s.rows[1].a.clone();
        let pause = Call::Pause(VideoRef { a: a.clone() });
        s.begin(&pause);
        assert!(s.waiting("pause", &a) && s.busy(&a));
        s.reduce(answer(&mut fake, pause));
        assert!(!s.busy(&a));
        assert_eq!(s.notices.back().unwrap().text, "Paused “salt-flats”");
        s.reduce(answer(
            &mut fake,
            Call::List(List {
                rev: Some(1),
                cursor: None,
            }),
        ));
        assert!(s.rows[1].paused && !s.rows[1].downloading());
    }

    #[test]
    fn a_refusal_says_what_failed_in_the_window_s_own_words() {
        let mut fake = Fake::new();
        let mut s = listed(&mut fake);
        let published = s.rows[0].a.clone();
        s.reduce(answer(
            &mut fake,
            Call::Remove(Remove {
                a: published,
                delete_files: true,
            }),
        ));
        let n = s.notices.back().unwrap();
        assert!(n.bad);
        assert_eq!(
            n.text,
            "Removing failed: a video published from this node keeps its files"
        );
        let held = s.rows[1].a.clone();
        s.reduce(answer(&mut fake, Call::Add(VideoRef { a: held })));
        assert_eq!(
            s.notices.back().unwrap().text,
            "Adding “salt-flats” failed: the node holds it already"
        );
        s.reduce(answer(
            &mut fake,
            Call::Add(VideoRef {
                a: "not an address".into(),
            }),
        ));
        assert_eq!(
            s.notices.back().unwrap().text,
            "Adding “not an address” failed: a value was refused (a)"
        );
        for _ in 0..10 {
            s.notice("x", false);
        }
        assert_eq!(s.notices.len(), NOTICES);
    }

    #[test]
    fn a_lost_connection_forgets_what_was_in_flight_and_a_poll_fails_quietly() {
        let mut fake = Fake::new();
        let mut s = listed(&mut fake);
        let a = s.rows[0].a.clone();
        s.begin(&Call::Resume(VideoRef { a: a.clone() }));
        s.reduce(Msg::Down("connection reset\u{202e}".into()));
        assert_eq!(s.conn(), &Conn::Down("connection reset".into()));
        assert!(!s.busy(&a) && !s.up() && !s.offers(proto::cap::LIBRARY));
        let before = s.notices.len();
        s.reduce(Msg::Answer {
            call: Call::Status,
            result: Err(Refusal {
                code: None,
                field: None,
                text: "x".into(),
            }),
            polled: true,
        });
        assert_eq!(s.notices.len(), before);
    }

    #[test]
    fn a_new_cap_reaches_the_library_on_its_next_read() {
        let mut fake = Fake::new();
        let mut s = listed(&mut fake);
        assert_eq!(s.cap_bytes, Some(50 << 30));
        s.reduce(answer(
            &mut fake,
            Call::SettingsSet(proto::SettingsSet {
                settings: proto::SettingsPatch {
                    cap_bytes: Some(60 << 30),
                    ..Default::default()
                },
            }),
        ));
        s.reduce(answer(
            &mut fake,
            Call::List(List {
                rev: Some(1),
                cursor: None,
            }),
        ));
        assert_eq!(s.cap_bytes, Some(60 << 30));
    }

    #[test]
    fn a_lost_change_says_its_outcome_is_not_known() {
        let mut fake = Fake::new();
        let mut s = listed(&mut fake);
        let remove = Call::Remove(Remove {
            a: s.rows[1].a.clone(),
            delete_files: true,
        });
        s.begin(&remove);
        s.reduce(Msg::Unknown(remove));
        assert!(!s.busy(&s.rows[1].a.clone()));
        let n = s.notices.back().unwrap();
        assert!(n.bad);
        assert_eq!(
            n.text,
            "Removing: the connection was lost before the node answered, so whether it was done is not known"
        );
        assert!(!n.text.contains("failed"));
        // A read lost is only a read that failed.
        s.reduce(Msg::Unknown(Call::Keys));
        assert_eq!(
            s.notices.back().unwrap().text,
            "Reading the creator keys failed: the connection was lost"
        );
    }

    #[test]
    fn options_wait_from_a_save_until_they_are_read_back() {
        let mut fake = Fake::new();
        let mut s = listed(&mut fake);
        s.reduce(answer(&mut fake, Call::SettingsGet));
        assert!(!s.saving());
        let save = Call::SettingsSet(proto::SettingsSet {
            settings: proto::SettingsPatch {
                seeding: Some(false),
                ..Default::default()
            },
        });
        s.begin(&save);
        assert!(s.saving());
        s.reduce(answer(&mut fake, save.clone()));
        assert!(s.saving(), "answered, not yet read back");
        // A refused read back keeps it waiting, and says why.
        s.reduce(Msg::Answer {
            call: Call::SettingsGet,
            result: Err(Refusal {
                code: Some(ErrorCode::Unavailable),
                field: None,
                text: "the node cannot do it now\u{202e}".into(),
            }),
            polled: true,
        });
        assert!(s.saving());
        assert_eq!(
            s.settings_refused.as_deref(),
            Some("the node cannot do it now")
        );
        s.reduce(answer(&mut fake, Call::SettingsGet));
        assert!(!s.saving() && s.settings_refused.is_none());
        assert!(!s.settings.as_ref().unwrap().settings.seeding);
        // A save whose answer was lost waits for the read on the next connection.
        s.begin(&save);
        s.reduce(Msg::Unknown(save));
        s.reduce(Msg::Down("gone".into()));
        assert!(s.saving());
        s.reduce(answer(&mut fake, Call::SettingsGet));
        assert!(!s.saving());
    }

    #[test]
    fn a_refused_first_read_of_the_options_is_kept_until_one_is_answered() {
        let mut fake = Fake::new();
        let mut s = listed(&mut fake);
        s.reduce(Msg::Answer {
            call: Call::SettingsGet,
            result: Err(Refusal {
                code: Some(ErrorCode::Internal),
                field: None,
                text: "the node failed".into(),
            }),
            polled: true,
        });
        assert!(s.settings.is_none());
        assert_eq!(s.settings_refused.as_deref(), Some("the node failed"));
        // No notice: it is shown in Options.
        assert!(s.notices.is_empty());
        s.reduce(answer(&mut fake, Call::SettingsGet));
        assert!(s.settings.is_some() && s.settings_refused.is_none());
        // An answer that cannot be read is shown the same way, and a save waits on.
        s.begin(&Call::SettingsSet(Default::default()));
        s.reduce(Msg::Answer {
            call: Call::SettingsSet(Default::default()),
            result: Ok(serde_json::json!({"restarted": true})),
            polled: false,
        });
        s.reduce(Msg::Answer {
            call: Call::SettingsGet,
            result: Ok(serde_json::json!({})),
            polled: true,
        });
        assert!(s.saving());
        assert_eq!(
            s.settings_refused.as_deref(),
            Some("the node's answer could not be read")
        );
    }

    #[test]
    fn a_new_connection_forgets_the_options_and_a_save_in_doubt_still_waits() {
        let mut fake = Fake::new();
        let mut s = listed(&mut fake);
        s.reduce(answer(&mut fake, Call::SettingsGet));
        let save = Call::SettingsSet(proto::SettingsSet::default());
        s.begin(&save);
        s.reduce(Msg::Unknown(save));
        s.reduce(Msg::Down("gone".into()));
        assert!(s.settings.is_some() && s.saving());
        let hello = s.hello.clone().unwrap();
        s.reduce(Msg::Up(hello));
        assert!(s.settings.is_none() && s.settings_refused.is_none());
        assert!(s.saving());
        s.reduce(Msg::Answer {
            call: Call::SettingsGet,
            result: Err(Refusal {
                code: Some(ErrorCode::Unavailable),
                field: None,
                text: "the node cannot do it now".into(),
            }),
            polled: true,
        });
        assert!(s.settings.is_none() && s.saving());
        s.reduce(answer(&mut fake, Call::SettingsGet));
        assert!(s.settings.is_some() && !s.saving());
    }

    fn lookup(npub: &str, cursor: Option<&str>) -> Call {
        Call::Lookup(proto::Lookup {
            npub: npub.to_owned(),
            namespace: NETWORK.to_owned(),
            cursor: cursor.map(str::to_owned),
        })
    }

    /// A creator, by the public key that is 32 times `byte`.
    fn creator(byte: u8) -> String {
        npub::encode(&[byte; 32])
    }

    /// The address of a video of the creator 0xab.
    fn theirs(id: &str) -> String {
        format!("38504:{}:{NETWORK}:{id}", "ab".repeat(32))
    }

    /// What a node that sends what it likes answers to a lookup of the creator 0xab.
    fn found(cursor: Option<&str>, page: LookupOk) -> Msg {
        Msg::Answer {
            call: lookup(&creator(0xab), cursor),
            result: Ok(serde_json::to_value(page).unwrap()),
            polled: false,
        }
    }

    fn video(a: String, title: &str) -> proto::Found {
        proto::Found {
            a,
            title: title.into(),
            published_at: 1_795_700_000,
            held: false,
        }
    }

    fn ids(s: &State) -> Vec<String> {
        let c = s.creator.as_ref().expect("a creator");
        c.videos.iter().map(Offer::id).collect()
    }

    #[test]
    fn a_creator_is_read_page_by_page_and_told_what_the_library_holds() {
        let mut fake = Fake::new().paging(3);
        let npub = fake.creator().to_owned();
        let mut s = listed(&mut fake);
        // The library's own first page, as the fake pages both.
        assert_eq!(s.rows.len(), 3);
        let first = lookup(&npub, None);
        s.begin(&first);
        assert!(s.waiting("lookup", ""));
        s.reduce(answer(&mut fake, first));
        assert!(!s.waiting("lookup", ""));
        assert_eq!(ids(&s), ["harbour-cranes", "night-market", "salt-flats"]);
        let c = s.creator.as_ref().unwrap();
        assert_eq!((c.npub.as_str(), c.incomplete), (npub.as_str(), false));
        assert_eq!(c.videos[0].day.as_deref(), Some("2026-12-20"));
        // Held by the library, or not.
        assert_eq!(
            c.videos.iter().map(|o| o.held).collect::<Vec<_>>(),
            [false, false, true]
        );
        let next = lookup(&npub, c.next.as_deref());
        assert!(c.next.is_some());
        s.begin(&next);
        assert!(
            s.creator.is_some(),
            "the first page stays while the next is read"
        );
        s.reduce(answer(&mut fake, next.clone()));
        assert_eq!(ids(&s).len(), 4);
        assert_eq!(s.creator.as_ref().unwrap().next, None);
        // The same page once more, and one of a lookup that was closed: neither is shown.
        s.reduce(answer(&mut fake, next.clone()));
        assert_eq!(ids(&s).len(), 4);
        s.creator = None;
        s.reduce(answer(&mut fake, next));
        assert_eq!(s.creator, None);
        // A new lookup begins with nothing of the last.
        s.reduce(answer(&mut fake, lookup(&npub, None)));
        s.begin(&lookup(&npub, None));
        assert_eq!(s.creator, None);
    }

    #[test]
    fn what_a_lookup_found_is_clean_named_whole_and_never_twice() {
        let mut s = State::new();
        let a = theirs;
        let page = LookupOk {
            videos: vec![
                video(a("one"), "One\u{202e}gpj.exe\u{7}"),
                video(a("one"), "One again"),
                // No `add` could name these: not an address, two lines, over the limit.
                video("https://example.com/x".into(), "A link"),
                video(a("two\nlines"), "Two lines"),
                video(a("over\u{202e}ride"), "An override"),
                video(a(&"x".repeat(proto::limit::ADDRESS)), "Too long"),
                proto::Found {
                    published_at: 0,
                    ..video(a("undated"), "")
                },
            ],
            next: Some("2".into()),
            incomplete: true,
        };
        s.reduce(found(None, page));
        let c = s.creator.as_ref().unwrap();
        let shown: Vec<_> = c
            .videos
            .iter()
            .map(|o| (o.title.as_str(), o.day.as_deref()))
            .collect();
        assert_eq!(
            shown,
            [("Onegpj.exe", Some("2026-11-26")), ("(no title)", None)]
        );
        // Said on any page, it holds for the creator; and one shown is not shown again.
        let page = LookupOk {
            videos: vec![video(a("one"), "One"), video(a("three"), "Three")],
            next: None,
            incomplete: false,
        };
        s.reduce(found(Some("2"), page));
        assert_eq!(ids(&s), ["one", "undated", "three"]);
        assert!(s.creator.as_ref().unwrap().incomplete);
    }

    #[test]
    fn a_lookup_shows_the_videos_of_the_creator_asked_for_and_no_others() {
        let mut s = State::new();
        let stranger = "cd".repeat(32);
        let page = LookupOk {
            videos: vec![
                video(theirs("one"), "One"),
                // Under another key, on another network, and with no id of its own.
                video(format!("38504:{stranger}:{NETWORK}:one"), "One"),
                video(theirs("two").replace("testnet", "mainnet"), "Two"),
                video(theirs(""), "None"),
                video(theirs("three"), "Three"),
            ],
            next: None,
            incomplete: false,
        };
        s.reduce(found(None, page.clone()));
        assert_eq!(ids(&s), ["one", "three"]);
        // Asked about the other creator, the same answer holds one video of theirs.
        s.reduce(Msg::Answer {
            call: lookup(&creator(0xcd), None),
            result: Ok(serde_json::to_value(page).unwrap()),
            polled: false,
        });
        let c = s.creator.as_ref().unwrap();
        assert_eq!(c.videos.len(), 1);
        assert!(c.videos[0].a.contains(&stranger));
    }

    #[test]
    fn no_more_of_a_creator_is_kept_than_a_node_reads() {
        let mut s = State::new();
        let a = |n: usize| theirs(&format!("v{n}"));
        let mut at = 0;
        let mut cursor: Option<String> = None;
        // A node with no end of pages, each far over what one may hold.
        for page in 0..2 * MAX_OFFERS / proto::LOOKUP_PAGE {
            let videos = (at..at + 3 * proto::LOOKUP_PAGE)
                .map(|n| video(a(n), "t"))
                .collect();
            at += 3 * proto::LOOKUP_PAGE;
            let next = Some(page.to_string());
            let ok = LookupOk {
                videos,
                next: next.clone(),
                incomplete: false,
            };
            s.reduce(found(cursor.as_deref(), ok));
            let c = s.creator.as_ref().unwrap();
            assert!(c.videos.len() <= ((page + 1) * proto::LOOKUP_PAGE).min(MAX_OFFERS));
            cursor = next;
        }
        let c = s.creator.as_ref().unwrap();
        assert_eq!(c.videos.len(), MAX_OFFERS);
        assert!(c.incomplete && c.next.is_none());
    }

    #[test]
    fn a_video_found_is_held_once_added_and_says_why_when_it_was_not() {
        let mut fake = Fake::new();
        let npub = fake.creator().to_owned();
        let mut s = listed(&mut fake);
        s.reduce(answer(&mut fake, lookup(&npub, None)));
        let a = s.creator.as_ref().unwrap().videos[0].a.clone();
        let add = Call::Add(VideoRef { a: a.clone() });
        let of = |s: &State| s.creator.as_ref().unwrap().videos[0].clone();
        // Nobody seeds it: the reason stays with the video until it is asked for again.
        s.begin(&add);
        assert_eq!(s.adding(), Some(a.as_str()));
        s.reduce(Msg::Answer {
            call: add.clone(),
            result: Err(Refusal {
                code: Some(ErrorCode::Unavailable),
                ..Refusal::default()
            }),
            polled: false,
        });
        assert_eq!(s.adding(), None);
        let why = "no relay or seeder answered in time";
        assert_eq!(of(&s).refused.as_deref(), Some(why));
        assert_eq!(
            s.notices.back().unwrap().text,
            format!("Adding “harbour-cranes” failed: {why}")
        );
        s.begin(&add);
        assert_eq!(of(&s).refused, None);
        s.reduce(answer(&mut fake, add.clone()));
        assert!(of(&s).held);
        // What the library says next is what holds.
        s.reduce(answer(&mut fake, Call::List(List::default())));
        assert!(of(&s).held);
        let remove = Remove {
            a: a.clone(),
            delete_files: false,
        };
        s.reduce(answer(&mut fake, Call::Remove(remove)));
        s.reduce(answer(&mut fake, Call::List(List::default())));
        assert!(!of(&s).held);
        // Lost with the connection: what came of it is not known.
        s.begin(&add);
        s.reduce(Msg::Unknown(add.clone()));
        assert_eq!(s.adding(), None);
        let why = of(&s).refused.unwrap();
        assert!(why.contains("connection was lost"), "{why}");
        // The node had it, and finished it: the library says so, and nothing says otherwise.
        fake.answer(&add).unwrap();
        s.reduce(answer(&mut fake, Call::List(List::default())));
        assert_eq!((of(&s).held, of(&s).refused), (true, None));
    }

    #[test]
    fn what_failed_is_said_until_it_is_tried_again() {
        let mut fake = Fake::new();
        let mut s = listed(&mut fake);
        let add = |id: &str| Call::Add(VideoRef { a: theirs(id) });
        let refuse = |s: &mut State, call: Call| {
            s.reduce(Msg::Answer {
                call,
                result: Err(Refusal::default()),
                polled: false,
            });
        };
        refuse(&mut s, add("one"));
        refuse(&mut s, add("two"));
        s.reduce(Msg::Unknown(Call::Shutdown));
        s.notice("Something else", false);
        let said = |s: &State| s.notices.iter().map(|n| n.text.clone()).collect::<Vec<_>>();
        assert_eq!(said(&s).len(), 4);
        s.begin(&add("one"));
        let left = said(&s);
        assert_eq!(left.len(), 3);
        assert!(left[0].starts_with("Adding “two” failed"), "{left:?}");
        s.begin(&Call::Shutdown);
        assert_eq!(said(&s).len(), 2);
        // Nor is a publish said to have failed while the next one runs.
        s.begin(&Call::Publish(publish(1)));
        refuse(&mut s, Call::Publish(publish(1)));
        assert!(said(&s)[2].starts_with("Publishing “t” failed"));
        s.begin(&Call::Publish(publish(2)));
        assert_eq!(said(&s), ["Adding “two” failed: ", "Something else"]);
    }

    #[test]
    fn another_node_at_the_socket_is_told_from_the_same_one_come_back() {
        let mut fake = Fake::new();
        let npub = fake.creator().to_owned();
        let mut s = listed(&mut fake);
        // The first to answer is not another one.
        assert!(!s.moved);
        s.reduce(answer(&mut fake, lookup(&npub, None)));
        let same = s.hello.clone().unwrap();
        s.reduce(Msg::Down("gone".into()));
        s.reduce(Msg::Up(same.clone()));
        assert!(!s.moved && s.creator.is_some());
        let named = |node: Option<String>| HelloOk {
            node,
            ..same.clone()
        };
        let other = named(Some("ab".repeat(32)));
        s.reduce(Msg::Up(other));
        assert!(std::mem::take(&mut s.moved) && s.creator.is_none());
        // One that does not say which it is may be any, each time; and so may the one before
        // it have been, whatever answers next.
        for next in [named(None), named(None), same.clone()] {
            s.reduce(Msg::Down("gone".into()));
            s.reduce(Msg::Up(next));
            assert!(std::mem::take(&mut s.moved));
        }
        s.reduce(Msg::Up(same));
        assert!(!s.moved);
    }

    #[test]
    fn the_node_s_keys_are_npubs_each_once_and_one_just_made_is_named() {
        let mut fake = Fake::new();
        let mut s = listed(&mut fake);
        assert_eq!(s.keys, None);
        s.reduce(answer(&mut fake, Call::Keys));
        assert_eq!(s.keys.as_deref(), Some(&[][..]));
        s.reduce(answer(&mut fake, Call::KeyCreate));
        let made = s.made_key.clone().expect("the key just made");
        assert!(npub::key(&made).is_some());
        assert_eq!(s.keys.as_deref(), Some(&[made.clone()][..]));
        let said = &s.notices.back().unwrap().text;
        assert!(said.starts_with("Made the creator key npub1") && said.contains('…'));
        s.reduce(answer(&mut fake, Call::Keys));
        assert_eq!(s.keys.as_deref(), Some(&[made.clone()][..]));
        // Made while the window does not know which it holds, one key is not all of them.
        (s.keys, s.made_key) = (None, None);
        s.keys_refused = Some("the node failed".into());
        s.reduce(answer(&mut fake, Call::KeyCreate));
        assert!(s.made_key.is_some());
        assert_eq!((&s.keys, &s.keys_refused), (&None, &None));
        // From a node that sends what it likes: no nsec, nothing that is no npub, none twice,
        // and no more than a node may hold.
        let others = (0..2 * proto::MAX_KEYS as u8).map(creator);
        let mut keys = vec![
            format!("nsec1{}", "q".repeat(58)),
            format!("npub1{}", "q".repeat(58)),
            "npub1\u{202e}".into(),
            made.clone(),
            made.clone(),
        ];
        keys.extend(others);
        let ok = |keys: Vec<String>| Msg::Answer {
            call: Call::Keys,
            result: Ok(serde_json::to_value(KeysOk { keys }).unwrap()),
            polled: false,
        };
        s.reduce(ok(keys));
        let held = s.keys.as_ref().unwrap();
        assert_eq!(held.len(), proto::MAX_KEYS);
        assert_eq!(held.iter().filter(|k| **k == made).count(), 1);
        assert!(held.iter().all(|k| npub::key(k).is_some()));
        // Refused: said in Publish until it is asked again. A new connection asks afresh.
        s.reduce(Msg::Answer {
            call: Call::Keys,
            result: Err(Refusal {
                code: Some(ErrorCode::Internal),
                text: "the node failed\u{202e}".into(),
                ..Refusal::default()
            }),
            polled: false,
        });
        assert_eq!(s.keys_refused.as_deref(), Some("the node failed"));
        s.begin(&Call::Keys);
        assert_eq!(s.keys_refused, None);
        let hello = s.hello.clone().unwrap();
        s.reduce(Msg::Up(hello));
        assert_eq!((&s.keys, &s.keys_refused), (&None, &None));
    }

    fn publish(attempt: u8) -> proto::Publish {
        proto::Publish {
            attempt: format!("{attempt:032x}"),
            package: "/srv/package".into(),
            key: "npub1".into(),
            title: "t".into(),
            description: None,
            alt: None,
            tags: Vec::new(),
        }
    }

    #[test]
    fn a_publish_goes_on_through_a_lost_connection_until_it_is_known_how_it_went() {
        let mut fake = Fake::new();
        let mut s = listed(&mut fake);
        s.reduce(answer(&mut fake, Call::KeyCreate));
        let sent = proto::Publish {
            key: s.made_key.clone().unwrap(),
            ..publish(1)
        };
        s.begin(&Call::Publish(sent.clone()));
        // Sent is not begun: that the node is at it, it says itself, and of this publish.
        assert!(!s.at_publish);
        s.reduce(Msg::Running(publish(2).attempt));
        assert!(!s.at_publish);
        s.reduce(Msg::Running(sent.attempt.clone()));
        assert!(s.at_publish);
        // Said on the connection that was lost, it is asked again on the next.
        s.reduce(Msg::Down("gone".into()));
        assert_eq!(s.publishing.as_ref(), Some(&sent));
        assert!(!s.at_publish);
        // The answer to another is not the answer to this one.
        s.reduce(Msg::Unknown(Call::Publish(publish(2))));
        assert_eq!((s.publishing.as_ref(), &s.published), (Some(&sent), &None));
        s.reduce(Msg::Running(sent.attempt.clone()));
        s.reduce(answer(&mut fake, Call::Publish(sent)));
        assert_eq!(s.publishing, None);
        assert!(!s.at_publish);
        let Some(Published::Out { a, relays: 1 }) = &s.published else {
            panic!("{:?}", s.published);
        };
        assert!(a.ends_with(":published"));
        let said = "Published “published”: 1 relay took it";
        assert_eq!(s.notices.back().unwrap().text, said);
        // The next one, refused for its package: what the last came to is gone, and the words
        // are for people.
        let next = proto::Publish {
            package: "package".into(),
            key: s.made_key.clone().unwrap(),
            ..publish(3)
        };
        s.begin(&Call::Publish(next.clone()));
        assert_eq!(s.published, None);
        s.reduce(answer(&mut fake, Call::Publish(next)));
        let Some(Published::Refused(why)) = &s.published else {
            panic!("{:?}", s.published);
        };
        assert!(why.contains("a folder nutflix-package made"), "{why}");
        assert_eq!(s.publishing, None);
    }

    #[test]
    fn a_publish_left_at_another_node_is_told_apart_and_taken_up_again() {
        let mut fake = Fake::new();
        let mut s = listed(&mut fake);
        let one = s.hello.clone().unwrap();
        let other = HelloOk {
            node: Some("ab".repeat(32)),
            ..one.clone()
        };
        let (first, second) = (publish(1), publish(2));
        s.begin(&Call::Publish(first.clone()));
        s.reduce(Msg::Running(first.attempt.clone()));
        // The same node on a new connection: still under way there.
        s.reduce(Msg::Up(one.clone()));
        assert_eq!((s.publishing.as_ref(), &s.published), (Some(&first), &None));
        // Another: nothing is under way at that one, and nothing is said to be lost.
        s.reduce(Msg::Up(other.clone()));
        let elsewhere = |p: &Publish| Some(Published::Elsewhere(p.clone()));
        assert_eq!((&s.publishing, &s.published), (&None, &elsewhere(&first)));
        // The first again, and still at it.
        s.reduce(Msg::Up(one.clone()));
        assert_eq!(s.published, elsewhere(&first));
        s.reduce(Msg::Running(first.attempt.clone()));
        assert_eq!((s.publishing.as_ref(), &s.published), (Some(&first), &None));
        assert!(s.at_publish);
        // Another publish at the other: how the first went is told once it is known, and is not
        // taken for the outcome of that one.
        s.reduce(Msg::Up(other));
        s.begin(&Call::Publish(second.clone()));
        s.reduce(Msg::Up(one));
        assert_eq!((&s.publishing, &s.published), (&None, &elsewhere(&second)));
        s.reduce(Msg::Running(first.attempt.clone()));
        assert_eq!((&s.publishing, &s.published), (&None, &elsewhere(&second)));
        let ended = |p: &Publish, result| Msg::Answer {
            call: Call::Publish(p.clone()),
            result,
            polled: false,
        };
        s.reduce(ended(&first, Err(Refusal::default())));
        assert_eq!(s.published, elsewhere(&second));
        let said = &s.notices.back().unwrap().text;
        assert!(said.starts_with("Publishing “t” failed"), "{said}");
        // Its own outcome is.
        s.reduce(ended(
            &second,
            Ok(serde_json::json!({"a": theirs("late"), "relays": 2})),
        ));
        assert!(matches!(
            s.published,
            Some(Published::Out { relays: 2, .. })
        ));
    }

    #[test]
    fn a_refusal_is_told_for_what_it_means_to_that_request() {
        use ErrorCode as E;
        let mut s = State::new();
        let v = || VideoRef { a: "x".into() };
        let about = |code: E, field: &str| Refusal {
            code: Some(code),
            field: (!field.is_empty()).then(|| field.to_owned()),
            text: "the node's own words".into(),
        };
        let says = |s: &State, call: Call, r: Refusal, what: &str| {
            let why = s.why(&call, &r);
            assert!(why.contains(what), "{}: {why}", call.method());
        };
        let publish = || Call::Publish(publish(1));
        for (call, code, field, what) in [
            (Call::Add(v()), E::NotFound, "a", "withdrew it"),
            (Call::Add(v()), E::OverCap, "", "storage cap"),
            (Call::Add(v()), E::Denied, "", "itself is broken"),
            (Call::Add(v()), E::Unavailable, "", "in time"),
            (Call::Add(v()), E::Pinned, "", "command line"),
            (Call::Add(v()), E::Internal, "", "log"),
            (lookup(&creator(1), None), E::Unavailable, "", "be asked"),
            (
                lookup(&creator(1), None),
                E::Invalid,
                "npub",
                "copied whole",
            ),
            (
                lookup(&creator(1), None),
                E::Invalid,
                "namespace",
                "nfx:testnet:1",
            ),
            (lookup(&creator(1), None), E::Invalid, "cursor", "own words"),
            (Call::KeyCreate, E::OverCap, "", "as many creator keys"),
            (publish(), E::NotFound, "key", "creator key"),
            (publish(), E::Invalid, "package", "nutflix-package"),
            (publish(), E::Invalid, "title", "own words"),
            (publish(), E::OverCap, "", "library is full"),
            (publish(), E::Conflict, "", "another publish"),
            (
                publish(),
                E::Unavailable,
                "",
                "one may have it all the same",
            ),
            (publish(), E::Internal, "", "out already"),
            (publish(), E::Pinned, "", "command line"),
            (
                Call::SettingsSet(Default::default()),
                E::Unavailable,
                "",
                "save again",
            ),
            (
                Call::SettingsSet(Default::default()),
                E::Pinned,
                "relays",
                "own words",
            ),
        ] {
            says(&s, call, about(code, field), what);
        }
        // With seeding off that is why, whatever else it could be.
        s.status = Some(StatusOk::default());
        for call in [Call::Add(v()), Call::Resume(v()), publish()] {
            says(&s, call, about(E::Unavailable, ""), "seeding is off");
        }
        says(
            &s,
            lookup(&creator(1), None),
            about(E::Unavailable, ""),
            "be asked",
        );
    }

    #[test]
    fn a_publish_whose_outcome_the_node_no_longer_holds_says_where_to_look() {
        let mut s = State::new();
        s.begin(&Call::Publish(publish(0)));
        s.reduce(Msg::Unknown(Call::Publish(publish(0))));
        assert_eq!(
            (&s.publishing, &s.published),
            (&None, &Some(Published::Unknown))
        );
        let n = s.notices.back().unwrap();
        assert!(n.bad);
        assert_eq!(
            n.text,
            "Publishing “t”: whether it was done is not known; the node's log has the cause, if there was one"
        );
    }

    #[test]
    fn hello_from_a_hostile_node_is_cleaned_and_capped() {
        let mut s = State::new();
        s.reduce(Msg::Up(HelloOk {
            proto: 1,
            version: format!("9.9\u{202e}{}", "v".repeat(500)),
            node: Some("<script>".into()),
            caps: vec!["library".into(); 100],
            pinned: vec!["relays".into()],
            namespaces: vec!["nfx:testnet:1\u{200b}".into()],
        }));
        let h = s.hello.as_ref().unwrap();
        assert_eq!(h.version.chars().count(), 40);
        assert_eq!(h.node.as_deref(), Some("?"));
        assert_eq!(h.caps.len(), 16);
        assert_eq!(h.namespaces, ["nfx:testnet:1"]);
        assert!(s.pinned("relays") && !s.pinned("seeding"));
    }
}
