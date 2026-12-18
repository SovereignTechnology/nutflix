//! The server side of the file channel (NFX-10 §6.10) on a mesh connection: what one channel
//! may serve, and its requests, answered one file at a time in the order they came.
//!
//! A node only serves here: its `hello` sets the files bit and not the beacons bit, and it
//! never asks. It serves the hash lists of the channel's video it has verified and their
//! files of every role but `segment`, from the content store (which re-verifies on read);
//! every other `sha` is answered `missing`, whatever else the store holds. Flow control: at
//! most [`fc::MAX_QUEUED`] bytes of `data` ahead of the transport per channel, so a large
//! file never holds back the connection's segments; and at most [`FILES_IN_FLIGHT`] bytes of
//! files whose answers have begun, across every channel of the endpoint ([`InFlight`]), so
//! stalled transfers never hold more than that.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::ops::Deref;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use bytes::Bytes;
use nfx_proto::file_channel::{self as fc, Admit, Asked, Message, Read};
use nfx_proto::hashlist::{self, HashList, Role};

use crate::store::ContentStore;

/// A channel whose peer sends no `hello` this long after it opens is closed.
pub(crate) const HELLO_TIMEOUT: Duration = Duration::from_millis(fc::HELLO_TIMEOUT_MS);
/// A video-room connection is closed this long after its last answer had gone (or after it
/// opened, when it was asked nothing).
pub(crate) const VIDEO_ROOM_IDLE: Duration = Duration::from_secs(20);
/// Every this many counts (5 min at the mesh's 10 s refresh), a [`Holdings`] count looks again
/// for every file it had found, so one gone behind the store's back is seen.
pub(crate) const RECHECK_EVERY: u32 = 30;
/// The most bytes of files the file channels of one endpoint hold for answers under way, at
/// once ([`InFlight`]): a file is held whole from when its answer begins until its last `data`
/// is queued, or the answer ends. One file several answers hold counts once. A file that would
/// pass it, at the size its hash lists give it, is answered `busy` before it is read (NFX-10
/// §6.10: over a limit now, ask elsewhere).
pub(crate) const FILES_IN_FLIGHT: usize = 64 << 20;

/// The files the file channels of one endpoint hold for their answers under way, by sha256,
/// each with how many answers hold it: within a byte budget ([`FILES_IN_FLIGHT`]), so channels
/// whose transport stalls never hold more than that between them, however many there are. One
/// file is read once for all the answers that hold it at the same time.
pub(crate) struct InFlight {
    budget: usize,
    ledger: Mutex<Ledger>,
}

#[derive(Default)]
struct Ledger {
    files: HashMap<String, (Bytes, usize)>,
    bytes: usize,
}

/// What [`InFlight::take`] gives an answer whose turn came.
enum Take {
    File(Charged),
    /// Over the budget: `busy`.
    Busy,
    /// Not to be had: `missing`.
    Missing,
}

/// A file's bytes, held for one answer: charged to its [`InFlight`] until the last answer that
/// holds it lets it go (when dropped).
pub(crate) struct Charged {
    bytes: Bytes,
    charge: Option<(Arc<InFlight>, String)>,
}

impl Deref for Charged {
    type Target = Bytes;

    fn deref(&self) -> &Bytes {
        &self.bytes
    }
}

impl Drop for Charged {
    fn drop(&mut self) {
        if let Some((in_flight, sha)) = self.charge.take() {
            in_flight.release(&sha);
        }
    }
}

impl InFlight {
    pub(crate) fn new(budget: usize) -> Arc<Self> {
        Arc::new(Self {
            budget,
            ledger: Mutex::new(Ledger::default()),
        })
    }

    fn ledger(&self) -> std::sync::MutexGuard<'_, Ledger> {
        self.ledger.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Bytes held now.
    #[cfg(test)]
    pub(crate) fn held(&self) -> usize {
        self.ledger().bytes
    }

    /// The bytes of `sha` for one more answer: those held already for another answer, or read
    /// by `fetch` and held. `size` is the most it can hold, as the hash lists that name it say
    /// ([`VideoFiles::size_bound`]): that is charged before anything is read, so a file that
    /// would pass the budget is `busy` unread, and one larger than the whole budget always is.
    /// The read is then charged at its own length, and one longer than `size` is `missing` (no
    /// list names those bytes); either way, or when nothing is read, the reservation goes.
    fn take(
        self: &Arc<Self>,
        sha: &str,
        size: usize,
        fetch: &mut dyn FnMut(&str) -> Option<Bytes>,
    ) -> Take {
        let held = |bytes: Bytes| Charged {
            bytes,
            charge: Some((self.clone(), sha.to_owned())),
        };
        {
            let mut ledger = self.ledger();
            if let Some((bytes, holders)) = ledger.files.get_mut(sha) {
                *holders += 1;
                return Take::File(held(bytes.clone()));
            }
            if ledger.bytes.saturating_add(size) > self.budget {
                return Take::Busy;
            }
            ledger.bytes += size;
        }
        let fetched = fetch(sha);
        let mut ledger = self.ledger();
        ledger.bytes -= size;
        let Some(bytes) = fetched.filter(|b| b.len() <= size) else {
            return Take::Missing;
        };
        if let Some((bytes, holders)) = ledger.files.get_mut(sha) {
            *holders += 1;
            return Take::File(held(bytes.clone()));
        }
        ledger.bytes += bytes.len();
        ledger.files.insert(sha.to_owned(), (bytes.clone(), 1));
        Take::File(held(bytes))
    }

    /// One answer lets `sha` go: the last one frees its bytes from the budget.
    fn release(&self, sha: &str) {
        let mut ledger = self.ledger();
        let Some((bytes, holders)) = ledger.files.get_mut(sha) else {
            return;
        };
        *holders -= 1;
        if *holders == 0 {
            let len = bytes.len();
            ledger.files.remove(sha);
            ledger.bytes -= len;
        }
    }
}

/// The verified hash lists of one video, by root: what its channels may serve, and the answer
/// to `list` for each, as last counted ([`Holdings`]).
#[derive(Clone, Default)]
pub(crate) struct VideoFiles {
    lists: BTreeMap<String, Arc<HashList>>,
    /// By root: what the store held of its renditions at the last count. Counted away from the
    /// channels, so answering `list` costs no look in the store per segment.
    haves: BTreeMap<String, fc::Have>,
    /// Nothing is answered: a stream room whose `<namespace>:<video-id>` the node serves for
    /// more than one creator (NFX-10 §6.10: the room's ID names no creator).
    silent: bool,
}

impl VideoFiles {
    /// A room's channels answer nothing: `hello` sets no bit, and any request is `missing`.
    pub(crate) fn silent() -> Self {
        Self {
            lists: BTreeMap::new(),
            haves: BTreeMap::new(),
            silent: true,
        }
    }

    /// Whether its channels answer `get` and `list` (the `hello` files bit).
    pub(crate) fn answers(&self) -> bool {
        !self.silent
    }

    pub(crate) fn insert(&mut self, root: String, list: Arc<HashList>) {
        self.lists.insert(root, list);
    }

    /// No longer serve the hash list `root`.
    pub(crate) fn remove(&mut self, root: &str) {
        self.lists.remove(root);
        self.haves.remove(root);
    }

    /// The roots of its hash lists.
    pub(crate) fn roots(&self) -> impl Iterator<Item = &String> {
        self.lists.keys()
    }

    /// Whether `root` is one of its hash lists.
    pub(crate) fn has_list(&self, root: &str) -> bool {
        self.lists.contains_key(root)
    }

    /// The answer to `list` for `root` is `have` now, if `root` is one of its hash lists.
    /// Whether that changed anything.
    pub(crate) fn set_have(&mut self, root: &str, have: &fc::Have) -> bool {
        if !self.lists.contains_key(root) || self.haves.get(root) == Some(have) {
            return false;
        }
        self.haves.insert(root.to_owned(), have.clone());
        true
    }

    /// Every list of `other` too.
    pub(crate) fn extend(&mut self, other: &Self) {
        for (root, list) in &other.lists {
            self.lists.insert(root.clone(), list.clone());
        }
        for (root, have) in &other.haves {
            self.haves.insert(root.clone(), have.clone());
        }
    }

    /// The roots of its hash lists that name `sha`: the list itself, or one that names it as a
    /// file with a role other than `segment`.
    fn naming<'a>(&'a self, sha: &'a str) -> impl Iterator<Item = &'a String> + 'a {
        self.lists
            .iter()
            .filter(move |(root, l)| {
                root.as_str() == sha
                    || l.files
                        .iter()
                        .any(|f| f.role != Role::Segment && f.sha256 == sha)
            })
            .map(|(root, _)| root)
    }

    /// The most bytes `sha` holds, as its hash lists say before it is read: the largest `size`
    /// one gives it as a file with a role other than `segment`, or, for one of the lists itself
    /// (no list gives its own size), [`hashlist::MAX_BYTES`], as no valid list is longer. `None`
    /// when no list names it.
    pub(crate) fn size_bound(&self, sha: &str) -> Option<usize> {
        self.lists
            .iter()
            .flat_map(|(root, l)| {
                let own = (root == sha).then_some(hashlist::MAX_BYTES);
                let named = l
                    .files
                    .iter()
                    .filter(|f| f.role != Role::Segment && f.sha256 == sha)
                    .map(|f| usize::try_from(f.size).unwrap_or(usize::MAX));
                own.into_iter().chain(named)
            })
            .max()
    }

    /// Whether `sha` may be served on a channel of this video: one of its hash lists, or a
    /// file one of them names with a role other than `segment`, whether the store holds them or
    /// not.
    #[cfg(test)]
    pub(crate) fn servable(&self, sha: &str) -> bool {
        self.naming(sha).next().is_some()
    }

    /// Whether a `get` of `sha` is answered with the file now: the store holds it, and a hash
    /// list that names it is still held, verified when it was served (NFX-10 §6.10). One such
    /// list is enough: a file two lists name stays served while the store holds either.
    pub(crate) fn serves(&self, sha: &str, store: &dyn ContentStore) -> bool {
        self.named_by_held(sha, store) && store.has(sha)
    }

    /// Whether a hash list that names `sha` is still held: what keeps an answer under way going
    /// ([`FileChan::withdraw`]), whose bytes are read already.
    pub(crate) fn named_by_held(&self, sha: &str, store: &dyn ContentStore) -> bool {
        self.naming(sha).any(|root| store.has(root))
    }

    /// The answer to `list` for `root`: `None` when the video has no such hash list or the
    /// store no longer holds it (answered `missing`). One look in the store, whatever the
    /// list's length: the renditions were counted beforehand ([`Holdings`]).
    pub(crate) fn have(&self, root: &str, store: &dyn ContentStore) -> Option<fc::Have> {
        if !self.lists.contains_key(root) || !store.has(root) {
            return None;
        }
        Some(self.haves.get(root).cloned().unwrap_or_default())
    }
}

/// What the store holds of one hash list's renditions, for `have` (NFX-10 §6.10): counted when
/// the list is served ([`Holdings::new`], then [`Holdings::count`]) and again at the mesh's
/// periodic refresh, never while a channel is pumped. A media playlist is read once (a file
/// never changes under its sha256), and a segment once found is not looked for again, so a
/// count looks only for the init and the segments still missing: a rendition held whole costs
/// one look, and a `list` none.
///
/// A file that arrives is named at the next count. One that goes is seen too: when the store
/// has removed a file since the last count ([`ContentStore::removals`]: the origin drops one
/// that no longer verifies), the count looks again for every file it had found, playlists
/// included; and so does every [`RECHECK_EVERY`]th count, for a file gone behind the store's
/// back.
pub(crate) struct Holdings {
    renditions: Vec<Held>,
    /// The store's [`ContentStore::removals`] at the last count.
    removals: u64,
    /// Counts made, from a phase ([`Holdings::staggered`]): every [`RECHECK_EVERY`]th looks
    /// again for every file found.
    counts: u32,
}

/// One rendition, as last counted.
enum Held {
    /// Never named: the hash list has no such playlist, or it is no media playlist.
    Never,
    /// Its media playlist (this sha256) has not been read: not held, or not intact, yet.
    Unread(String),
    /// Its media playlist (this sha256) read: its init, how many segments it names, and those
    /// not found yet.
    Read {
        playlist: String,
        init: Option<String>,
        segments: usize,
        missing: Vec<String>,
    },
}

impl Holdings {
    /// Nothing counted yet: the renditions a `have` can name (the first 32), each by its media
    /// playlist.
    pub(crate) fn new(list: &HashList) -> Self {
        let renditions = list
            .renditions
            .iter()
            .take(fc::MAX_HAVE_IDS)
            .map(|r| {
                list.files
                    .iter()
                    .find(|f| f.role == Role::Playlist && f.name == r.playlist)
                    .map_or(Held::Never, |f| Held::Unread(f.sha256.clone()))
            })
            .collect();
        Self {
            renditions,
            removals: 0,
            counts: 0,
        }
    }

    /// The same, its every [`RECHECK_EVERY`]th count shifted by `n`: the lists a node serves
    /// do not all look again for every file at one refresh.
    pub(crate) fn staggered(mut self, n: usize) -> Self {
        self.counts = u32::try_from(n % RECHECK_EVERY as usize).unwrap_or(0);
        self
    }

    /// Count again what the store holds, and return the `have` for it: `whole` the renditions
    /// whose media playlist, init and every segment it holds, `part` those with the playlist,
    /// the init and some segments but not all.
    pub(crate) fn count(&mut self, store: &dyn ContentStore) -> fc::Have {
        self.counts = self.counts.wrapping_add(1);
        let removals = store.removals();
        if removals != self.removals || self.counts.is_multiple_of(RECHECK_EVERY) {
            // A file may have gone: every one found is looked for again, from its playlist.
            self.removals = removals;
            for held in &mut self.renditions {
                if let Held::Read { playlist, .. } = held {
                    let playlist = std::mem::take(playlist);
                    *held = Held::Unread(playlist);
                }
            }
        }
        let mut have = fc::Have::default();
        for (i, held) in self.renditions.iter_mut().enumerate() {
            if let Held::Unread(sha) = held {
                if !store.has(sha) {
                    continue;
                }
                // Read and verified: what it names never changes. One that does not verify is
                // read again at the next count.
                let Ok(bytes) = store.get(sha) else {
                    continue;
                };
                let playlist = std::mem::take(sha);
                *held = match String::from_utf8(bytes) {
                    Ok(text) => {
                        let (init, segments) = media_files(&text);
                        Held::Read {
                            playlist,
                            init,
                            segments: segments.len(),
                            missing: segments,
                        }
                    }
                    Err(_) => Held::Never,
                };
            }
            let Held::Read {
                init,
                segments,
                missing,
                ..
            } = held
            else {
                continue;
            };
            if *segments == 0 || init.as_deref().is_some_and(|sha| !store.has(sha)) {
                continue;
            }
            missing.retain(|s| !store.has(s));
            let Ok(i) = u8::try_from(i) else { break };
            if missing.is_empty() {
                have.whole.push(i);
            } else if missing.len() < *segments {
                have.part.push(i);
            }
        }
        have
    }
}

/// A media playlist's init (the `#EXT-X-MAP` URI) and segments (the URI after each
/// `#EXTINF`), as content-name hashes: the name before its first `.`.
pub(crate) fn media_files(text: &str) -> (Option<String>, Vec<String>) {
    let name = |uri: &str| uri.split('.').next().unwrap_or(uri).to_owned();
    let mut init = None;
    let mut segments = Vec::new();
    let mut after_inf = false;
    for line in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
        if let Some(attrs) = line.strip_prefix("#EXT-X-MAP:") {
            init = attrs
                .split(',')
                .find_map(|a| a.trim().strip_prefix("URI="))
                .map(|v| name(v.trim_matches('"')));
        } else if line.starts_with("#EXTINF") {
            after_inf = true;
        } else if !line.starts_with('#') && after_inf {
            segments.push(name(line));
            after_inf = false;
        }
    }
    (init, segments)
}

/// The answer to `list` request `req` for hash list `root` now: its `have` while `files` serves
/// the list and `store` holds it, `missing` otherwise ([`VideoFiles::have`]).
fn list_answer(
    req: u32,
    root: &str,
    files: &VideoFiles,
    store: &dyn ContentStore,
) -> Message<'static> {
    match files.have(root, store) {
        Some(have) => Message::Have { req, have },
        None => Message::Missing { req },
    }
}

/// What the connection must do after a message on its file channel.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Verdict {
    Fine,
    /// A protocol error, or a `hello` that never came: close the channel (and a video-room
    /// connection with it).
    Close,
    /// Over the connection's request budget: drop the connection.
    Drop,
}

/// One file channel, server side.
pub(crate) struct FileChan {
    pub id: str0m::channel::ChannelId,
    book: fc::Channel,
    opened: Instant,
    /// Files accepted and not yet sent, by sha256, in the order asked (read when their turn
    /// comes, so waiting requests hold no bytes).
    todo: VecDeque<(u32, String)>,
    /// The file answer under way: its request and, while `data` of it is left to queue, the
    /// file's bytes (held in `in_flight`) and how far. Once its last `data` is queued the file is
    /// let go, and only its `end` waits for room in `out`; the request stays open on both sides
    /// until that is written, or cancelled.
    sending: Option<(u32, Option<(Charged, usize)>)>,
    /// What holds the bytes of the files being sent, within the endpoint's budget; `None`: no
    /// budget.
    in_flight: Option<Arc<InFlight>>,
    /// The file answers begun and not yet ended on the wire, by request, each with its file's
    /// sha256 and the roots of the hash lists the channel serves that name it: from when the
    /// file's turn comes until its `end` is written. What [`FileChan::withdraw`] ends when the
    /// file is served no more, and [`FileChan::next_out`] ends once the store holds none of those
    /// lists.
    answering: BTreeMap<u32, (String, Vec<String>)>,
    /// The `list` answers queued and not yet written, by request, each with its hash list's root,
    /// until written or cancelled: [`FileChan::withdraw`] answers them again from what the channel
    /// serves now, a `missing` for a list not served when asked, or withdrawn since, included; and
    /// [`FileChan::next_out`] answers the one about to be written again.
    listing: BTreeMap<u32, String>,
    /// Messages ready to write, each with the request it answers (`None`: our `hello`). Taken
    /// off with [`FileChan::pop_sent`] once written.
    pub out: VecDeque<(Option<u32>, Bytes)>,
    /// Requests whose file has `data` in `out` and none written yet, with that file: a file counts
    /// toward its two sends only once its first `data` has gone, so a `cancel` that drops it from
    /// `out` first costs nothing, and both sides count the same sends (NFX-10 §6.10).
    unsent: BTreeMap<u32, [u8; 32]>,
    /// When the channel was last seen with work: a request read, open or being answered, an
    /// answer's bytes not yet through the transport (see [`FileChan::idle_for`]), or the
    /// opening. What a video-room connection idles from.
    pub last_answer: Instant,
    /// Whether it had work when [`FileChan::idle_for`] last looked.
    working: bool,
    /// A request has been read. Until then our own `hello`, queued or in the transport, is no
    /// work: a channel asked nothing idles from its opening (NFX-10 §6.9).
    asked: bool,
    /// Requests answered with a file.
    pub served: u64,
    /// The most file bytes in one `data` message: [`fc::MAX_DATA`], less for a peer whose
    /// `max-message-size` is lower (RFC 8841 §6.1).
    pub max_data: usize,
    /// Our `hello` set the files bit: the channel answers `get` and `list`.
    answers: bool,
}

impl FileChan {
    /// A channel just opened: our `hello` goes first, with the files bit when it `answers`.
    /// A file channel to a peer that takes messages of at most `max_message` bytes (its SDP's
    /// `max-message-size`): `data` messages carry at most that less their 5-byte header.
    pub(crate) fn new(
        id: str0m::channel::ChannelId,
        now: Instant,
        max_message: usize,
        answers: bool,
    ) -> Self {
        let hello = Message::Hello {
            version: fc::VERSION,
            flags: if answers { fc::FLAG_FILES } else { 0 },
        };
        let mut out = VecDeque::new();
        if let Ok(b) = hello.encode() {
            out.push_back((None, Bytes::from(b)));
        }
        Self {
            id,
            book: fc::Channel::default(),
            opened: now,
            todo: VecDeque::new(),
            sending: None,
            in_flight: None,
            answering: BTreeMap::new(),
            listing: BTreeMap::new(),
            out,
            unsent: BTreeMap::new(),
            last_answer: now,
            working: false,
            asked: false,
            served: 0,
            max_data: max_message.saturating_sub(5).clamp(1, fc::MAX_DATA),
            answers,
        }
    }

    /// The same, the bytes of the files it sends held in `in_flight`, the endpoint's: a file
    /// that would take it past its budget is answered `busy`.
    pub(crate) fn within(mut self, in_flight: Arc<InFlight>) -> Self {
        self.in_flight = Some(in_flight);
        self
    }

    /// Whether our `hello` set the files bit (the room answered when the channel opened).
    pub(crate) fn answers(&self) -> bool {
        self.answers
    }

    /// When the peer's `hello` is late, if it has not come.
    pub(crate) fn hello_due(&self) -> Option<Instant> {
        self.book
            .peer_flags()
            .is_none()
            .then(|| self.opened + HELLO_TIMEOUT)
    }

    /// Queue the last answer to `req`. The request stays open until it is written
    /// ([`FileChan::pop_sent`]).
    fn answer(&mut self, req: u32, m: &Message<'_>) {
        if let Ok(b) = m.encode() {
            self.out.push_back((Some(req), Bytes::from(b)));
        }
    }

    /// A message from the peer. `take` charges one request to the connection's budget (false:
    /// over it); `global` to the endpoint's (false: answer `busy`); `fetch` reads a file the
    /// channel may serve.
    pub(crate) fn read(
        &mut self,
        msg: &[u8],
        files: &VideoFiles,
        store: &dyn ContentStore,
        now: Instant,
        take: &mut dyn FnMut() -> bool,
        global: &mut dyn FnMut() -> bool,
    ) -> Verdict {
        // No `hello` within 3 s of the opening (§6.10): the channel closes, even when the late
        // one is read before the deadline is checked.
        if self.hello_due().is_some_and(|due| now >= due) {
            return Verdict::Close;
        }
        let Ok(read) = self.book.read(msg) else {
            return Verdict::Close;
        };
        let (req, asked, admit) = match read {
            Read::Hello { .. } => return Verdict::Fine,
            // A node asks nothing, so no answer is for a request of its own.
            Read::Answer(_) => return Verdict::Fine,
            Read::Cancelled { req, .. } => {
                self.cancel(req);
                return Verdict::Fine;
            }
            Read::Request { req, asked, admit } => (req, asked, admit),
        };
        if !take() {
            return Verdict::Drop;
        }
        self.last_answer = now;
        self.asked = true;
        if admit == Admit::Missing {
            // Sent twice already: `missing`. The book holds the request open, one of the 8,
            // until that is written ([`FileChan::pop_sent`]) or the peer cancels it.
            self.answer(req, &Message::Missing { req });
            return Verdict::Fine;
        }
        if !global() {
            self.answer(req, &Message::Busy { req });
            return Verdict::Fine;
        }
        match asked {
            Asked::File(sha) => {
                let sha = hex::encode(sha);
                if files.serves(&sha, store) {
                    self.todo.push_back((req, sha));
                } else {
                    self.answer(req, &Message::Missing { req });
                }
            }
            Asked::List(root) => {
                let root = hex::encode(root);
                self.answer(req, &list_answer(req, &root, files, store));
                // Either answer, until written: a list served by then is answered `have`.
                self.listing.insert(req, root);
            }
            // The beacons bit is not set: a peer that asks anyway gets `missing`.
            Asked::Beacons => self.answer(req, &Message::Missing { req }),
        }
        Verdict::Fine
    }

    fn cancel(&mut self, req: u32) {
        self.todo.retain(|(r, _)| *r != req);
        self.drop_answer(req);
    }

    /// Drop the file answer to `req`: the bytes still to read and the messages not yet written.
    fn drop_answer(&mut self, req: u32) {
        if self.sending.as_ref().is_some_and(|(r, _)| *r == req) {
            self.sending = None;
        }
        self.out.retain(|(r, _)| *r != Some(req));
        self.unsent.remove(&req);
        self.answering.remove(&req);
        self.listing.remove(&req);
    }

    /// What the channel serves now is `files`: each file answer under way, its `data` queued
    /// or partly written, for a file no hash list of `files` that `store` still holds names (its
    /// revision was withdrawn, NFX-02 §6, or the store lost the last list that named it) ends at
    /// once. Its `data` not yet written is dropped and the request is answered `missing` ("it
    /// will not serve it", NFX-10 §6.10), which ends the request for both sides; the requester
    /// discards the bytes it had, and a send already counted stays counted on both. The channel
    /// stays open, and the answers for files a held list still names go on as they were. Bytes
    /// already in the transport cannot be called back.
    ///
    /// A `list` answer queued and not yet written is answered again from `files` and `store`, as
    /// a `list` asked now would be: `missing` for a hash list no longer served, so no `have` goes
    /// out for a policy that no longer holds, and the `have` counted now for one served, one
    /// served again before the answer is written included. The queued answer is replaced in
    /// place: one answer per request.
    pub(crate) fn withdraw(&mut self, files: &VideoFiles, store: &dyn ContentStore) {
        let gone: Vec<u32> = self
            .answering
            .iter()
            .filter(|(_, (sha, _))| !files.named_by_held(sha, store))
            .map(|(req, _)| *req)
            .collect();
        for req in gone {
            self.drop_answer(req);
            self.answer(req, &Message::Missing { req });
        }
        // The lists that name the files of the answers left, in what is served now: what
        // `next_out` looks for in the store before each of their messages is written.
        for (sha, roots) in self.answering.values_mut() {
            *roots = files.naming(sha).cloned().collect();
        }
        let listed: Vec<(u32, String)> = self
            .listing
            .iter()
            .map(|(req, root)| (*req, root.clone()))
            .collect();
        for (req, root) in listed {
            if let Ok(b) = list_answer(req, &root, files, store).encode()
                && let Some(queued) = self.out.iter_mut().find(|(r, _)| *r == Some(req))
            {
                queued.1 = Bytes::from(b);
            }
        }
    }

    /// The next message to write to the transport: the front of `out`, as what holds when it is
    /// written. A hash list the store lost, or holds again, between two of the mesh's counts
    /// changes no count, so nothing else looks at what is queued again ([`FileChan::withdraw`]):
    /// - A `list` answer is answered again first from `files`, what the channel serves now, and
    ///   `store`, as a `list` asked now would be, the `have` counted last included.
    /// - A file answer's `data` or `end` goes only while the store holds a hash list that names
    ///   the file, of those the channel serves (as at [`FileChan::withdraw`]). Once it holds none,
    ///   the answer ends: its messages not yet written are dropped, and `missing` is queued in
    ///   their place ("it will not serve it", NFX-10 §6.10), as a `get` asked now would be
    ///   answered. Bytes already in the transport cannot be called back.
    ///
    /// One look in the store per list that names the file (one, as a rule), or one for a `list`
    /// answer.
    pub(crate) fn next_out(
        &mut self,
        files: &VideoFiles,
        store: &dyn ContentStore,
    ) -> Option<&Bytes> {
        while let Some((Some(req), _)) = self.out.front() {
            let req = *req;
            if let Some((_, roots)) = self.answering.get(&req) {
                if roots.iter().any(|root| store.has(root)) {
                    break;
                }
                self.drop_answer(req);
                self.answer(req, &Message::Missing { req });
                continue;
            }
            if let Some(root) = self.listing.get(&req)
                && let Ok(b) = list_answer(req, root, files, store).encode()
                && let Some((_, queued)) = self.out.front_mut()
            {
                *queued = Bytes::from(b);
            }
            break;
        }
        self.out.front().map(|(_, b)| b)
    }

    /// The front of `out` was written to the transport: take it off. A file counts toward its two
    /// sends when that was its first `data`, and the request closes when that was its last answer
    /// (`end`, `missing`, `busy` or `have`): a request is open for the server until it has sent
    /// that (NFX-10 §6.10), so no second `get` of a file is admitted while an answer to the first
    /// still waits here, its `data` not yet counted. Whether that was a file answer's `end`: the
    /// file was served whole.
    pub(crate) fn pop_sent(&mut self) -> bool {
        let Some((Some(req), msg)) = self.out.pop_front() else {
            return false;
        };
        if let Some(sha) = self.unsent.remove(&req) {
            self.book.begin(sha);
        }
        let ended = is_end(&msg) && self.answering.contains_key(&req);
        if is_last_answer(&msg) {
            self.answering.remove(&req);
            self.listing.remove(&req);
            self.book.answered(req);
        }
        ended
    }

    /// Move the next `data` messages into `out` while each fits: `out` and the transport
    /// (`buffered`) hold at most [`fc::MAX_QUEUED`], and `out` at most `room` (what the
    /// connection's 16 MiB across both channels leaves it, NFX-10 §6.10). One that does not fit
    /// waits for the transport to drain. A file is read by `fetch` when its turn comes, and ends
    /// with `end` (an empty file is only that); it is `missing` if `store` no longer holds it or a
    /// hash list naming it by then, even when `fetch` (a cache) still has its bytes, or if
    /// `files`, what the channel serves now, no longer names it (its room turned silent, or the
    /// video was forgotten), so no byte of it goes out under a policy that no longer holds. A file
    /// whose answer had begun when that changed is ended by [`FileChan::withdraw`], or by
    /// [`FileChan::next_out`] before its next message is written. With a budget
    /// ([`FileChan::within`]), a file is held there from when its answer begins until its last
    /// `data` is queued, though its `end` may wait for room after that, and one that would pass
    /// the budget at the size its hash lists give it is `busy`, unread.
    pub(crate) fn refill(
        &mut self,
        buffered: usize,
        room: usize,
        files: &VideoFiles,
        store: &dyn ContentStore,
        fetch: &mut dyn FnMut(&str) -> Option<Bytes>,
    ) {
        while buffered + self.queued() < fc::MAX_QUEUED {
            if self.sending.is_none() {
                let Some((req, sha)) = self.todo.pop_front() else {
                    return;
                };
                let taken = if !files.serves(&sha, store) {
                    Take::Missing
                } else if let Some(in_flight) = &self.in_flight {
                    files
                        .size_bound(&sha)
                        .map_or(Take::Missing, |size| in_flight.take(&sha, size, fetch))
                } else {
                    fetch(&sha).map_or(Take::Missing, |bytes| {
                        Take::File(Charged {
                            bytes,
                            charge: None,
                        })
                    })
                };
                let bytes = match taken {
                    Take::File(bytes) => bytes,
                    Take::Busy => {
                        self.answer(req, &Message::Busy { req });
                        continue;
                    }
                    Take::Missing => {
                        self.answer(req, &Message::Missing { req });
                        continue;
                    }
                };
                // It counts toward the file's two sends once its first `data` is written (an
                // empty file has none).
                let mut raw = [0u8; 32];
                if !bytes.is_empty() && hex::decode_to_slice(&sha, &mut raw).is_ok() {
                    self.unsent.insert(req, raw);
                }
                let roots = files.naming(&sha).cloned().collect();
                self.answering.insert(req, (sha, roots));
                self.sending = Some((req, Some((bytes, 0))));
            }
            let queued = self.queued();
            let max_data = self.max_data;
            let Some((req, file)) = &mut self.sending else {
                return;
            };
            let req = *req;
            let next = match file {
                Some((bytes, at)) if *at < bytes.len() => {
                    let end = (*at + max_data).min(bytes.len());
                    // The next `data` message, its 5-byte header with this much of the file.
                    let size = 5 + (end - *at);
                    if buffered + queued + size > fc::MAX_QUEUED || queued + size > room {
                        return;
                    }
                    let chunk = bytes.slice(*at..end);
                    *at = end;
                    Some((chunk, end == bytes.len()))
                }
                // An empty file, or its last `data` queued already: its `end`.
                _ => None,
            };
            let Some((chunk, last)) = next else {
                self.sending = None;
                self.served += 1;
                self.answer(req, &Message::End { req });
                continue;
            };
            let m = Message::Data { req, bytes: &chunk };
            match m.encode() {
                Ok(b) => self.out.push_back((Some(req), Bytes::from(b))),
                Err(_) => {
                    self.sending = None;
                    return;
                }
            }
            if last {
                // Its every byte is in `out` now: the file is let go (its charge too, when it was
                // the last answer holding it), though its `end` may wait for room.
                *file = None;
            }
        }
    }

    /// Bytes waiting in `out`.
    pub(crate) fn queued(&self) -> usize {
        self.out.iter().map(|(_, b)| b.len()).sum()
    }

    /// Whether a file is being sent or waits its turn.
    pub(crate) fn busy(&self) -> bool {
        self.sending.is_some() || !self.todo.is_empty()
    }

    /// How long the channel has had no work, `buffered` the bytes the transport still holds of
    /// it. A video-room connection closes after [`VIDEO_ROOM_IDLE`] of it (NFX-10 §6.9): counted
    /// from when its last answer had left both `out` and the transport, never while a request is
    /// open, an answer's messages wait, or the transport still holds bytes of one. It looks at
    /// every pump, not only at the idle check, so that moment is seen as it comes: the first look
    /// without work restarts the count, which therefore never starts before the last byte left.
    /// Before a request is read, only our `hello` can wait there, and it is no work: a channel
    /// asked nothing idles from its opening.
    pub(crate) fn idle_for(&mut self, now: Instant, buffered: usize) -> Duration {
        let working = self.book.requests().open_count() > 0
            || self.busy()
            || (self.asked && (!self.out.is_empty() || buffered > 0));
        if working || self.working {
            self.last_answer = now;
        }
        self.working = working;
        now.saturating_duration_since(self.last_answer)
    }
}

/// Whether `msg` is the last answer to its request: `end`, `missing`, `busy` or `have`.
fn is_last_answer(msg: &[u8]) -> bool {
    let name = msg.first().and_then(|&t| fc::TYPES.get(usize::from(t)));
    matches!(name, Some(&("end" | "missing" | "busy" | "have")))
}

/// Whether `msg` is an `end`: a file answer's last message, after its every byte.
fn is_end(msg: &[u8]) -> bool {
    let name = msg.first().and_then(|&t| fc::TYPES.get(usize::from(t)));
    name == Some(&"end")
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use std::collections::HashMap;
    use std::path::PathBuf;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicU64, Ordering};

    use nfx_proto::file_channel::{Message, data_messages};

    use super::*;

    /// A store in memory, which counts the files it removes.
    #[derive(Default)]
    struct Mem(Mutex<HashMap<String, Vec<u8>>>, AtomicU64);

    impl ContentStore for Mem {
        fn has(&self, sha256: &str) -> bool {
            self.0.lock().unwrap().contains_key(sha256)
        }
        fn raw_read(&self, sha256: &str) -> crate::Result<Vec<u8>> {
            self.0
                .lock()
                .unwrap()
                .get(sha256)
                .cloned()
                .ok_or_else(|| crate::NodeError::Collection("absent".into()))
        }
        fn raw_write(&self, sha256: &str, bytes: &[u8]) -> crate::Result<()> {
            self.0.lock().unwrap().insert(sha256.into(), bytes.into());
            Ok(())
        }
        fn remove(&self, sha256: &str) -> crate::Result<()> {
            if self.0.lock().unwrap().remove(sha256).is_some() {
                self.1.fetch_add(1, Ordering::Relaxed);
            }
            Ok(())
        }
        fn path_of(&self, _: &str) -> Option<PathBuf> {
            None
        }
        fn removals(&self) -> u64 {
            self.1.load(Ordering::Relaxed)
        }
    }

    /// A video of two renditions: `a` held whole, `b` with one segment of two; its hash list
    /// stored under its root. Also a file of another video, held.
    struct Fixture {
        store: Mem,
        files: VideoFiles,
        root: String,
        init_a: String,
        seg_b1: String,
        other: String,
        big: Vec<u8>,
        big_sha: String,
    }

    fn fixture() -> Fixture {
        let store = Mem::default();
        let put = |b: &[u8]| store.put(b).unwrap();
        let init_a = put(b"init a");
        let init_b = put(b"init b");
        let seg_a = [put(b"seg a0"), put(b"seg a1")];
        let seg_b0 = put(b"seg b0");
        let seg_b1 = hex::encode(nfx_proto::sha256(b"seg b1 (not held)"));
        let playlist = |init: &str, segs: &[&str]| {
            let mut t = format!("#EXTM3U\n#EXT-X-MAP:URI=\"{init}.mp4\"\n");
            for s in segs {
                t.push_str(&format!("#EXTINF:2.0,\n{s}.m4s\n"));
            }
            t.push_str("#EXT-X-ENDLIST\n");
            t
        };
        let pa = put(playlist(&init_a, &[&seg_a[0], &seg_a[1]]).as_bytes());
        let pb = put(playlist(&init_b, &[&seg_b0, &seg_b1]).as_bytes());
        // A thumbnail too big for one message: it spans three `data` messages.
        let big: Vec<u8> = (0..fc::MAX_DATA * 2 + 7).map(|i| (i % 251) as u8).collect();
        let big_sha = put(&big);
        // Each file's size, as a packager writes it (1 for the segment not held).
        let size = |sha: &str| store.get(sha).map_or(1, |b| b.len());
        let file = |name: &str, role: &str, sha: &str| serde_json::json!({"name": name, "role": role, "sha256": sha, "size": size(sha)});
        let list: HashList = serde_json::from_value(serde_json::json!({
            "v": 1,
            "video": "nfx:mainnet:1:salt-flats-dusk",
            "files": [
                file("a.m3u8", "playlist", &pa), file("b.m3u8", "playlist", &pb),
                file("ia.mp4", "init", &init_a), file("ib.mp4", "init", &init_b),
                file("a0", "segment", &seg_a[0]), file("a1", "segment", &seg_a[1]),
                file("b0", "segment", &seg_b0), file("b1", "segment", &seg_b1),
                file("t.jpg", "thumb", &big_sha),
            ],
            "renditions": [
                {"id": "a", "playlist": "a.m3u8", "bandwidth": 1, "codecs": "x", "resolution": "1x1"},
                {"id": "b", "playlist": "b.m3u8", "bandwidth": 1, "codecs": "x", "resolution": "1x1"},
            ],
        }))
        .unwrap();
        let root = put(&serde_json::to_vec(&list).unwrap());
        let other = put(b"a file of another video");
        let have = Holdings::new(&list).count(&store);
        let mut files = VideoFiles::default();
        files.insert(root.clone(), Arc::new(list));
        files.set_have(&root, &have);
        let _ = seg_a;
        Fixture {
            store,
            files,
            root,
            init_a,
            seg_b1,
            other,
            big,
            big_sha,
        }
    }

    fn sha(hex_: &str) -> [u8; 32] {
        let mut out = [0; 32];
        hex::decode_to_slice(hex_, &mut out).unwrap();
        out
    }

    /// Every message the channel has ready, after refilling it with an empty transport.
    fn drain(f: &mut FileChan, files: &VideoFiles, store: &dyn ContentStore) -> Vec<Vec<u8>> {
        let mut got = Vec::new();
        loop {
            f.refill(0, usize::MAX, files, store, &mut |s| {
                store.get(s).ok().map(Bytes::from)
            });
            if f.out.is_empty() {
                return got;
            }
            while let Some((_, b)) = f.out.front() {
                got.push(b.to_vec());
                f.pop_sent();
            }
        }
    }

    /// A channel id: str0m makes them only itself.
    fn id() -> str0m::channel::ChannelId {
        str0m::Rtc::builder()
            .build(Instant::now())
            .sdp_api()
            .add_channel("t".into())
    }

    /// A full `data` message: its header and [`fc::MAX_DATA`] bytes of a file.
    const FRAME: usize = 5 + fc::MAX_DATA;

    fn chan(now: Instant) -> FileChan {
        let mut f = FileChan::new(id(), now, 65_536, true);
        f.out.clear(); // our hello
        f
    }

    #[test]
    fn servable_is_the_hash_list_and_its_files_but_segments() {
        let x = fixture();
        assert!(x.files.servable(&x.root));
        assert!(x.files.servable(&x.init_a));
        assert!(x.files.servable(&x.big_sha));
        assert!(!x.files.servable(&x.seg_b1), "a segment");
        assert!(!x.files.servable(&x.other), "held, but of another video");
    }

    #[test]
    fn have_names_whole_and_part_renditions() {
        let x = fixture();
        let have = x.files.have(&x.root, &x.store).unwrap();
        assert_eq!(have.whole, vec![0], "rendition a, the first");
        assert_eq!(have.part, vec![1], "rendition b");
        assert!(
            x.files.have(&x.other, &x.store).is_none(),
            "not a hash list of the video"
        );
        let list = x.files.lists[&x.root].clone();
        let mut held = Holdings::new(&list);
        assert_eq!(held.count(&x.store), have);
        x.store.remove(&x.init_a).unwrap();
        assert!(
            held.count(&x.store).whole.is_empty(),
            "no init, no rendition"
        );
        // What arrives is named at the next count: b's last segment makes b whole.
        x.store.put(b"seg b1 (not held)").unwrap();
        let have = held.count(&x.store);
        assert_eq!((have.whole, have.part), (vec![1], vec![]));
        x.store.put(b"init a").unwrap();
        assert_eq!(held.count(&x.store).whole, [0, 1]);
        // A list whose hash list the store no longer holds is `missing`.
        x.store.remove(&x.root).unwrap();
        assert!(x.files.have(&x.root, &x.store).is_none());
    }

    #[test]
    fn a_count_sees_a_file_that_went() {
        // `whole` names a rendition held with every file its playlist names (NFX-10 §6.10). A
        // file gone after it was counted is seen: at the next count when the store removed it
        // (the origin drops a file that no longer verifies), and at the next recheck when it went
        // behind the store's back.
        let x = fixture();
        let list = x.files.lists[&x.root].clone();
        let mut held = Holdings::new(&list);
        assert_eq!(held.count(&x.store).whole, [0]);
        let seg_a0 = hex::encode(nfx_proto::sha256(b"seg a0"));
        x.store.remove(&seg_a0).unwrap();
        let have = held.count(&x.store);
        assert_eq!((have.whole, have.part), (vec![], vec![0, 1]), "a in part");
        x.store.put(b"seg a0").unwrap();
        assert_eq!(held.count(&x.store).whole, [0], "whole again");
        // Its media playlist removed: a is named no more, and again once it is back.
        let pa = list
            .files
            .iter()
            .find(|f| f.name == "a.m3u8")
            .unwrap()
            .sha256
            .clone();
        let playlist = x.store.get(&pa).unwrap();
        x.store.remove(&pa).unwrap();
        let have = held.count(&x.store);
        assert!(!have.whole.contains(&0) && !have.part.contains(&0));
        x.store.put(&playlist).unwrap();
        assert_eq!(held.count(&x.store).whole, [0]);
        // Gone behind the store's back, no removal counted: seen at the next recheck.
        x.store.0.lock().unwrap().remove(&seg_a0);
        let mut counts = 0;
        while held.count(&x.store).whole == [0] {
            counts += 1;
            assert!(counts < RECHECK_EVERY, "seen within {RECHECK_EVERY} counts");
        }
        assert_eq!(held.counts % RECHECK_EVERY, 0, "at the recheck");
        // A list counted for another phase rechecks at another count.
        let mut other = Holdings::new(&list).staggered(RECHECK_EVERY as usize - 1);
        other.count(&x.store);
        assert_eq!(
            other.counts % RECHECK_EVERY,
            0,
            "its first recheck is its first count"
        );
        assert_eq!(other.count(&x.store).part, [0, 1]);
    }

    #[test]
    fn a_get_answered_missing_holds_its_request_until_that_is_written() {
        // NFX-10 §6.10: a request is open for its server until it sends its last answer. A `get`
        // of a file sent twice is answered `missing`, and holds one of the 8 open requests until
        // that `missing` is written: with seven others open, one more closes the channel.
        let x = fixture();
        let mut f = chan(Instant::now());
        let ask = |f: &mut FileChan, m: Message<'static>| {
            f.read(
                &m.encode().unwrap(),
                &x.files,
                &x.store,
                Instant::now(),
                &mut || true,
                &mut || true,
            )
        };
        let hello = Message::Hello {
            version: fc::VERSION,
            flags: 0,
        };
        assert_eq!(ask(&mut f, hello), Verdict::Fine);
        let init_a = sha(&x.init_a);
        for req in [1, 2] {
            assert_eq!(
                ask(&mut f, Message::Get { req, sha: init_a }),
                Verdict::Fine
            );
            drain(&mut f, &x.files, &x.store);
        }
        // Seven open: two files waiting their turn, five answers queued and not written.
        for m in [
            Message::Get {
                req: 3,
                sha: sha(&x.root),
            },
            Message::Get {
                req: 4,
                sha: sha(&x.big_sha),
            },
            Message::Get {
                req: 5,
                sha: sha(&x.other),
            },
            Message::Get {
                req: 6,
                sha: sha(&x.seg_b1),
            },
            Message::List {
                req: 7,
                root: sha(&x.root),
            },
            Message::List {
                req: 8,
                root: sha(&x.other),
            },
            Message::Beacons { req: 9 },
        ] {
            assert_eq!(ask(&mut f, m), Verdict::Fine);
        }
        assert_eq!(f.book.requests().open_count(), 7);
        assert_eq!(
            ask(
                &mut f,
                Message::Get {
                    req: 10,
                    sha: init_a
                }
            ),
            Verdict::Fine
        );
        assert!(matches!(
            Message::decode(&f.out.back().unwrap().1).unwrap(),
            Message::Missing { req: 10 }
        ));
        assert!(f.book.requests().is_open(10), "open until written");
        assert_eq!(
            ask(&mut f, Message::Beacons { req: 11 }),
            Verdict::Close,
            "a ninth"
        );
        // Written, it closes; so do the queued answers before it.
        while !f.out.is_empty() {
            f.pop_sent();
        }
        assert!(!f.book.requests().is_open(10));
        assert_eq!(f.book.requests().open_count(), 2, "the two files waiting");
        assert_eq!(ask(&mut f, Message::Beacons { req: 12 }), Verdict::Fine);
    }

    /// A store that counts its looks.
    struct Counting<'a>(&'a Mem, std::sync::atomic::AtomicUsize);

    impl ContentStore for Counting<'_> {
        fn has(&self, sha256: &str) -> bool {
            self.1.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            self.0.has(sha256)
        }
        fn raw_read(&self, sha256: &str) -> crate::Result<Vec<u8>> {
            self.1.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            self.0.raw_read(sha256)
        }
        fn raw_write(&self, sha256: &str, bytes: &[u8]) -> crate::Result<()> {
            self.0.raw_write(sha256, bytes)
        }
        fn remove(&self, sha256: &str) -> crate::Result<()> {
            self.0.remove(sha256)
        }
        fn path_of(&self, _: &str) -> Option<PathBuf> {
            None
        }
        fn removals(&self) -> u64 {
            self.0.removals()
        }
    }

    #[test]
    fn a_list_costs_one_look_and_a_count_only_what_is_missing() {
        // A rendition of 3,600 segments: answering `list` looks in the store once (for the hash
        // list), whatever its length; a count reads the playlist once, and then looks only for
        // the init and the segments not found yet.
        let store = Mem::default();
        let init = store.put(b"init").unwrap();
        let segs: Vec<String> = (0..3_600u32)
            .map(|i| store.put(&i.to_le_bytes()).unwrap())
            .collect();
        let mut text = format!("#EXTM3U\n#EXT-X-MAP:URI=\"{init}.mp4\"\n");
        for s in &segs {
            text.push_str(&format!("#EXTINF:2.0,\n{s}.m4s\n"));
        }
        text.push_str("#EXT-X-ENDLIST\n");
        let playlist = store.put(text.as_bytes()).unwrap();
        store.remove(&segs[7]).unwrap();
        let list: HashList = serde_json::from_value(serde_json::json!({
            "v": 1,
            "video": "nfx:mainnet:1:salt-flats-dusk",
            "files": [
                {"name": "a.m3u8", "role": "playlist", "sha256": playlist, "size": text.len()},
                {"name": "ia.mp4", "role": "init", "sha256": init, "size": 4},
            ],
            "renditions": [
                {"id": "a", "playlist": "a.m3u8", "bandwidth": 1, "codecs": "x", "resolution": "1x1"},
            ],
        }))
        .unwrap();
        let root = store.put(&serde_json::to_vec(&list).unwrap()).unwrap();
        let looks = Counting(&store, std::sync::atomic::AtomicUsize::new(0));
        let looked = || looks.1.swap(0, std::sync::atomic::Ordering::Relaxed);
        let mut held = Holdings::new(&list);
        let have = held.count(&looks);
        assert!(have.whole.is_empty() && have.part == [0]);
        assert!(looked() > 3_600, "the first count looks for every segment");
        let mut files = VideoFiles::default();
        files.insert(root.clone(), Arc::new(list));
        files.set_have(&root, &have);
        let now = Instant::now();
        let mut f = chan(now);
        f.read(&[4, 1, 0], &files, &looks, now, &mut || true, &mut || true);
        looked();
        let ask = Message::List {
            req: 1,
            root: sha(&root),
        };
        let v = f.read(
            &ask.encode().unwrap(),
            &files,
            &looks,
            now,
            &mut || true,
            &mut || true,
        );
        assert_eq!(v, Verdict::Fine);
        assert_eq!(looked(), 1, "a `list`: the hash list only");
        assert!(matches!(
            Message::decode(&f.out[0].1).unwrap(),
            Message::Have { req: 1, have } if have.part == [0]
        ));
        // The next count looks for the init and the one segment missing, no more.
        store.put(&7u32.to_le_bytes()).unwrap();
        assert_eq!(held.count(&looks).whole, [0]);
        assert_eq!(looked(), 2);
        assert_eq!(held.count(&looks).whole, [0], "whole: the init alone");
        assert_eq!(looked(), 1);
    }

    #[test]
    fn data_messages_fit_the_peers_max_message_size() {
        let x = fixture();
        let now = Instant::now();
        let mut f = FileChan::new(id(), now, 4_096, true);
        f.out.clear(); // our hello
        let (mut yes, mut yes2) = (|| true, || true);
        for m in [
            Message::Hello {
                version: fc::VERSION,
                flags: 0,
            },
            Message::Get {
                req: 1,
                sha: sha(&x.big_sha),
            },
        ] {
            let v = f.read(
                &m.encode().unwrap(),
                &x.files,
                &x.store,
                now,
                &mut yes,
                &mut yes2,
            );
            assert_eq!(v, Verdict::Fine);
        }
        let got = drain(&mut f, &x.files, &x.store);
        assert!(got.len() > 2, "the file spans several messages");
        assert!(
            got.iter().all(|m| m.len() <= 4_096),
            "none past the peer's limit"
        );
        let bytes: Vec<u8> = got
            .iter()
            .filter_map(|m| match Message::decode(m).unwrap() {
                Message::Data { bytes, .. } => Some(bytes.to_vec()),
                _ => None,
            })
            .flatten()
            .collect();
        assert_eq!(
            bytes,
            x.store.get(&x.big_sha).unwrap(),
            "every byte, in order"
        );
    }

    #[test]
    fn a_long_transfer_is_never_idle() {
        let x = fixture();
        let t0 = Instant::now();
        let mut f = chan(t0);
        let (mut yes, mut yes2) = (|| true, || true);
        for m in [
            Message::Hello {
                version: fc::VERSION,
                flags: 0,
            },
            Message::Get {
                req: 1,
                sha: sha(&x.big_sha),
            },
        ] {
            let v = f.read(
                &m.encode().unwrap(),
                &x.files,
                &x.store,
                t0,
                &mut yes,
                &mut yes2,
            );
            assert_eq!(v, Verdict::Fine);
        }
        // The transport is full: the file is still being sent 25 s after it was asked for.
        f.refill(fc::MAX_QUEUED, usize::MAX, &x.files, &x.store, &mut |s| {
            x.store.get(s).ok().map(Bytes::from)
        });
        let later = t0 + Duration::from_secs(25);
        assert_eq!(f.idle_for(later, 0), Duration::ZERO, "mid-transfer");
        drain(&mut f, &x.files, &x.store);
        // Every message is written, but the transport still holds bytes of them.
        let s = Duration::from_secs;
        assert_eq!(
            f.idle_for(later + s(1), 4_096),
            Duration::ZERO,
            "in the transport"
        );
        assert_eq!(f.idle_for(later + s(30), 1), Duration::ZERO, "however long");
        // It has drained: idle from when that is first seen (the next pump), never earlier.
        assert_eq!(f.idle_for(later + s(31), 0), Duration::ZERO, "just drained");
        assert_eq!(f.idle_for(later + s(36), 0), s(5));
        assert_eq!(f.idle_for(later + s(52), 0), s(21), "idle past 20 s");
    }

    #[test]
    fn idle_counts_from_the_last_answer_not_from_the_last_check() {
        // An idle check sees a queued answer; a pump writes it later. Idle counts from that
        // pump's look, so the connection is not closed 20 s after the earlier check.
        let x = fixture();
        let t0 = Instant::now();
        let s = Duration::from_secs;
        let mut f = chan(t0);
        let (mut yes, mut yes2) = (|| true, || true);
        for m in [
            Message::Hello {
                version: fc::VERSION,
                flags: 0,
            },
            Message::List {
                req: 1,
                root: sha(&x.root),
            },
        ] {
            f.read(
                &m.encode().unwrap(),
                &x.files,
                &x.store,
                t0,
                &mut yes,
                &mut yes2,
            );
        }
        assert_eq!(f.idle_for(t0 + s(1), 0), Duration::ZERO, "`have` queued");
        // Written at 15 s, through the transport at 16 s.
        drain(&mut f, &x.files, &x.store);
        assert_eq!(f.idle_for(t0 + s(15), 200), Duration::ZERO);
        assert_eq!(f.idle_for(t0 + s(16), 0), Duration::ZERO);
        assert_eq!(
            f.idle_for(t0 + s(22), 0),
            s(6),
            "not 21 s, from the check at 1 s"
        );
        assert_eq!(f.idle_for(t0 + s(37), 0), s(21));
    }

    #[test]
    fn a_send_counts_once_its_first_data_is_written() {
        // NFX-10 §6.10: a file counts toward its two sends once its first `data` has gone to the
        // transport, so a `cancel` that drops it from the queue first costs nothing, and the
        // requester, which counts the first `data` it receives, counts the same.
        let x = fixture();
        let now = Instant::now();
        let mut f = chan(now);
        let (mut yes, mut yes2) = (|| true, || true);
        let mut read = |f: &mut FileChan, m: Message<'_>| {
            f.read(
                &m.encode().unwrap(),
                &x.files,
                &x.store,
                now,
                &mut yes,
                &mut yes2,
            )
        };
        read(
            &mut f,
            Message::Hello {
                version: 1,
                flags: 0,
            },
        );
        f.out.clear(); // our hello
        let fetch = |s: &str| x.store.get(s).ok().map(Bytes::from);
        // Three times: its first `data` is queued, then cancelled before it is written.
        for req in [1, 2, 3] {
            read(
                &mut f,
                Message::Get {
                    req,
                    sha: sha(&x.init_a),
                },
            );
            f.refill(0, usize::MAX, &x.files, &x.store, &mut |s| fetch(s));
            assert!(!f.out.is_empty(), "queued");
            read(&mut f, Message::Cancel { req });
            assert!(f.out.is_empty(), "dropped before it was written");
        }
        // Then sent twice, and a third `get` is `missing`.
        let mut ends = Vec::new();
        for req in [4, 5, 6] {
            read(
                &mut f,
                Message::Get {
                    req,
                    sha: sha(&x.init_a),
                },
            );
            for b in drain(&mut f, &x.files, &x.store) {
                match Message::decode(&b).unwrap() {
                    Message::End { req } => ends.push(format!("end {req}")),
                    Message::Missing { req } => ends.push(format!("missing {req}")),
                    _ => {}
                }
            }
        }
        assert_eq!(ends, ["end 4", "end 5", "missing 6"]);
    }

    #[test]
    fn a_channel_serves_in_order_and_refuses_the_rest() {
        let x = fixture();
        let now = Instant::now();
        let mut f = chan(now);
        let (mut yes, mut yes2) = (|| true, || true);
        let mut read = |f: &mut FileChan, m: Message<'_>| {
            f.read(
                &m.encode().unwrap(),
                &x.files,
                &x.store,
                now,
                &mut yes,
                &mut yes2,
            )
        };
        assert_eq!(
            read(
                &mut f,
                Message::Get {
                    req: 1,
                    sha: [0; 32]
                }
            ),
            Verdict::Close,
            "before hello"
        );
        let mut f = chan(now);
        assert_eq!(
            read(
                &mut f,
                Message::Hello {
                    version: 1,
                    flags: 0
                }
            ),
            Verdict::Fine
        );
        assert!(f.hello_due().is_none());
        for (req, s) in [
            (1, &x.big_sha),
            (2, &x.init_a),
            (3, &x.seg_b1),
            (4, &x.other),
        ] {
            assert_eq!(
                read(&mut f, Message::Get { req, sha: sha(s) }),
                Verdict::Fine
            );
        }
        assert_eq!(
            read(
                &mut f,
                Message::List {
                    req: 5,
                    root: sha(&x.root)
                }
            ),
            Verdict::Fine
        );
        assert_eq!(read(&mut f, Message::Beacons { req: 6 }), Verdict::Fine);
        let got = drain(&mut f, &x.files, &x.store);
        let decoded: Vec<Message<'_>> = got.iter().map(|m| Message::decode(m).unwrap()).collect();
        // `missing` and `have` go at once; the files follow, one at a time, in order.
        assert_eq!(decoded[0], Message::Missing { req: 3 }, "a segment");
        assert_eq!(decoded[1], Message::Missing { req: 4 }, "another video's");
        assert!(matches!(&decoded[2], Message::Have { req: 5, have } if have.whole == [0]));
        assert_eq!(decoded[3], Message::Missing { req: 6 }, "no beacons bit");
        let want_big = data_messages(1, &x.big).unwrap();
        assert_eq!(&got[4..8], &want_big[..], "three data messages, then end");
        let want_init = data_messages(2, b"init a").unwrap();
        assert_eq!(&got[8..], &want_init[..]);
        assert_eq!(f.served, 2);
        assert!(!f.busy());
    }

    #[test]
    fn a_file_withdrawn_mid_answer_ends_missing_and_the_rest_go_on() {
        // A revision withdrawn (NFX-02 §6) takes its files off what the channel serves. An answer
        // already under way for one of them ends with `missing` (NFX-10 §6.10: it "will not serve
        // it"): its `data` not yet written is dropped, the channel stays open, and the answers
        // for files still served go on.
        let x = fixture();
        let now = Instant::now();
        let mut f = chan(now);
        let (mut yes, mut yes2) = (|| true, || true);
        let mut read = |f: &mut FileChan, m: Message<'_>| {
            f.read(
                &m.encode().unwrap(),
                &x.files,
                &x.store,
                now,
                &mut yes,
                &mut yes2,
            )
        };
        let hello = Message::Hello {
            version: 1,
            flags: 0,
        };
        assert_eq!(read(&mut f, hello), Verdict::Fine);
        for (req, s) in [(1, &x.big_sha), (2, &x.init_a)] {
            assert_eq!(
                read(&mut f, Message::Get { req, sha: sha(s) }),
                Verdict::Fine
            );
        }
        let fetch = |s: &str| x.store.get(s).ok().map(Bytes::from);
        // The transport takes one more message: the big file's first `data` goes, the rest of it
        // waits to be read.
        f.refill(
            fc::MAX_QUEUED - FRAME,
            usize::MAX,
            &x.files,
            &x.store,
            &mut |s| fetch(s),
        );
        assert_eq!(f.out.len(), 1);
        f.pop_sent();
        assert!(f.sending.is_some(), "under way");
        // Served now: the same list without the big file.
        let mut list = (*x.files.lists[&x.root]).clone();
        list.files.retain(|e| e.sha256 != x.big_sha);
        let mut served = VideoFiles::default();
        served.insert(x.root.clone(), Arc::new(list));
        assert!(!served.servable(&x.big_sha) && served.servable(&x.init_a));
        f.withdraw(&served, &x.store);
        assert!(f.sending.is_none());
        let got = drain(&mut f, &served, &x.store);
        let mut want = vec![Message::Missing { req: 1 }.encode().unwrap()];
        want.extend(data_messages(2, b"init a").unwrap());
        assert_eq!(got, want, "missing, then the init whole");
        assert_eq!(f.book.requests().open_count(), 0, "both ended");
        assert_eq!(f.served, 1);

        // An answer queued whole, none of it written: dropped, and `missing` instead. A file
        // still named, or an answer whose `end` has been written, is left as it is.
        assert_eq!(
            read(
                &mut f,
                Message::Get {
                    req: 3,
                    sha: sha(&x.init_a)
                }
            ),
            Verdict::Fine
        );
        f.refill(0, usize::MAX, &served, &x.store, &mut |s| fetch(s));
        assert_eq!(f.out.len(), 2, "its data and its end");
        f.withdraw(&served, &x.store);
        assert_eq!(f.out.len(), 2, "still served: it goes on");
        f.withdraw(&VideoFiles::default(), &x.store);
        let got: Vec<Vec<u8>> = f.out.iter().map(|(_, b)| b.to_vec()).collect();
        assert_eq!(got, [Message::Missing { req: 3 }.encode().unwrap()]);
        assert!(f.unsent.is_empty(), "no data written: no send counted");
        f.withdraw(&VideoFiles::default(), &x.store);
        assert_eq!(f.out.len(), 1, "ended once");
        f.pop_sent();
        assert_eq!(f.book.requests().open_count(), 0);
        assert!(f.answering.is_empty() && !f.busy());
    }

    #[test]
    fn a_have_not_yet_written_answers_from_what_is_served_now() {
        // A `have` queued for a hash list withdrawn before it is written (NFX-02 §6) goes out as
        // `missing`, as a `list` asked now would be answered; one for a list still served answers
        // from its count now, and so does one served again before that `missing` is written. One
        // written already is left as it is.
        let x = fixture();
        let now = Instant::now();
        let mut f = chan(now);
        let (mut yes, mut yes2) = (|| true, || true);
        let mut read = |f: &mut FileChan, m: Message<'_>| {
            f.read(
                &m.encode().unwrap(),
                &x.files,
                &x.store,
                now,
                &mut yes,
                &mut yes2,
            )
        };
        let list = |req| Message::List {
            req,
            root: sha(&x.root),
        };
        let hello = Message::Hello {
            version: 1,
            flags: 0,
        };
        assert_eq!(read(&mut f, hello), Verdict::Fine);
        assert_eq!(read(&mut f, list(1)), Verdict::Fine);
        let queued =
            |f: &FileChan| -> Vec<Vec<u8>> { f.out.iter().map(|(_, b)| b.to_vec()).collect() };
        let have = |whole: &[u8], part: &[u8]| {
            let have = fc::Have {
                whole: whole.to_vec(),
                part: part.to_vec(),
            };
            Message::Have { req: 1, have }.encode().unwrap()
        };
        let missing = Message::Missing { req: 1 }.encode().unwrap();
        assert_eq!(queued(&f), [have(&[0], &[1])], "a held whole, b in part");

        // Still served, and counted again since: the count now.
        let mut served = x.files.clone();
        served.set_have(
            &x.root,
            &fc::Have {
                whole: vec![0, 1],
                part: vec![],
            },
        );
        f.withdraw(&served, &x.store);
        assert_eq!(queued(&f), [have(&[0, 1], &[])]);
        assert_eq!(f.book.requests().open_count(), 1, "still open");

        // Withdrawn before it is written: `missing`. Served again before that is written: the
        // `have` again, in its place. One answer either way.
        f.withdraw(&VideoFiles::default(), &x.store);
        assert_eq!(queued(&f), std::slice::from_ref(&missing));
        f.withdraw(&served, &x.store);
        assert_eq!(queued(&f), [have(&[0, 1], &[])], "served again: `have`");
        f.withdraw(&VideoFiles::default(), &x.store);
        assert_eq!(queued(&f), std::slice::from_ref(&missing));
        f.pop_sent();
        assert_eq!(f.book.requests().open_count(), 0);
        assert!(f.listing.is_empty());
        f.withdraw(&served, &x.store);
        assert!(f.out.is_empty(), "written: nothing to answer again");

        // Written already: nothing to answer again.
        assert_eq!(read(&mut f, list(2)), Verdict::Fine);
        f.pop_sent();
        assert!(f.listing.is_empty());
        f.withdraw(&VideoFiles::default(), &x.store);
        assert!(f.out.is_empty());
        assert_eq!(f.book.requests().open_count(), 0);

        // Cancelled while its `missing` waits: nothing goes, and nothing is kept of it.
        assert_eq!(read(&mut f, list(3)), Verdict::Fine);
        f.withdraw(&VideoFiles::default(), &x.store);
        assert_eq!(read(&mut f, Message::Cancel { req: 3 }), Verdict::Fine);
        assert!(f.out.is_empty() && f.listing.is_empty());
        assert_eq!(f.book.requests().open_count(), 0);
    }

    #[test]
    fn limits_cancel_and_flow_control() {
        let x = fixture();
        let now = Instant::now();
        let mut f = chan(now);
        let get = |req, s: &str| Message::Get { req, sha: sha(s) }.encode().unwrap();
        let (mut yes, mut no) = (|| true, || false);
        f.read(&[4, 1, 0], &x.files, &x.store, now, &mut yes, &mut || true);
        // Over the endpoint's budget: `busy`. Over the connection's: drop it.
        assert_eq!(
            f.read(
                &get(1, &x.big_sha),
                &x.files,
                &x.store,
                now,
                &mut yes,
                &mut no
            ),
            Verdict::Fine
        );
        assert_eq!(
            f.read(
                &get(2, &x.root),
                &x.files,
                &x.store,
                now,
                &mut no,
                &mut || true
            ),
            Verdict::Drop
        );
        assert_eq!(
            drain(&mut f, &x.files, &x.store),
            vec![Message::Busy { req: 1 }.encode().unwrap()]
        );
        // A file is sent at most twice on a channel, counted from its first `data`: a `get`
        // cancelled before its turn (behind a file still being sent) costs nothing.
        f.read(
            &get(20, &x.big_sha),
            &x.files,
            &x.store,
            now,
            &mut yes,
            &mut || true,
        );
        // One message of it goes, and the rest waits for the transport.
        f.refill(
            fc::MAX_QUEUED - FRAME,
            usize::MAX,
            &x.files,
            &x.store,
            &mut |s| x.store.get(s).ok().map(Bytes::from),
        );
        assert!(f.busy());
        for req in [21, 22, 23] {
            f.read(
                &get(req, &x.init_a),
                &x.files,
                &x.store,
                now,
                &mut yes,
                &mut || true,
            );
            f.read(
                &Message::Cancel { req }.encode().unwrap(),
                &x.files,
                &x.store,
                now,
                &mut yes,
                &mut || true,
            );
        }
        f.read(
            &Message::Cancel { req: 20 }.encode().unwrap(),
            &x.files,
            &x.store,
            now,
            &mut yes,
            &mut || true,
        );
        drain(&mut f, &x.files, &x.store);
        for req in [3, 4] {
            f.read(
                &get(req, &x.init_a),
                &x.files,
                &x.store,
                now,
                &mut yes,
                &mut || true,
            );
            drain(&mut f, &x.files, &x.store);
        }
        f.read(
            &get(5, &x.init_a),
            &x.files,
            &x.store,
            now,
            &mut yes,
            &mut || true,
        );
        assert_eq!(
            drain(&mut f, &x.files, &x.store),
            vec![Message::Missing { req: 5 }.encode().unwrap()]
        );
        // A full transport takes nothing more; a cancel drops what is left of the file.
        f.read(
            &get(6, &x.big_sha),
            &x.files,
            &x.store,
            now,
            &mut yes,
            &mut || true,
        );
        f.refill(fc::MAX_QUEUED, usize::MAX, &x.files, &x.store, &mut |s| {
            x.store.get(s).ok().map(Bytes::from)
        });
        assert!(f.out.is_empty() && f.busy());
        f.refill(
            fc::MAX_QUEUED - FRAME + 1,
            usize::MAX,
            &x.files,
            &x.store,
            &mut |s| x.store.get(s).ok().map(Bytes::from),
        );
        assert!(f.out.is_empty(), "no message that would pass 256 KiB");
        f.refill(
            fc::MAX_QUEUED - FRAME,
            usize::MAX,
            &x.files,
            &x.store,
            &mut |s| x.store.get(s).ok().map(Bytes::from),
        );
        assert_eq!(f.out.len(), 1, "one message, up to 256 KiB");
        f.read(
            &Message::Cancel { req: 6 }.encode().unwrap(),
            &x.files,
            &x.store,
            now,
            &mut yes,
            &mut || true,
        );
        assert!(f.out.is_empty() && !f.busy());
        // Nine open requests: a protocol error. Nine thumbnails of one list, all held.
        let thumbs: Vec<String> = (0..9u8).map(|i| x.store.put(&[i; 3]).unwrap()).collect();
        let list: HashList = serde_json::from_value(serde_json::json!({
            "v": 1,
            "video": "nfx:mainnet:1:salt-flats-dusk",
            "files": thumbs.iter().enumerate().map(|(i, s)| serde_json::json!(
                {"name": format!("t{i}"), "role": "thumb", "sha256": s, "size": 3})).collect::<Vec<_>>(),
            "renditions": [],
        }))
        .unwrap();
        let mut many = VideoFiles::default();
        many.insert(x.root.clone(), Arc::new(list));
        let mut f = chan(now);
        f.read(&[4, 1, 0], &many, &x.store, now, &mut yes, &mut || true);
        for (req, s) in (0u32..).zip(&thumbs[..8]) {
            assert_eq!(
                f.read(&get(req, s), &many, &x.store, now, &mut yes, &mut || true),
                Verdict::Fine
            );
        }
        assert_eq!(f.book.requests().open_count(), 8);
        assert_eq!(
            f.read(
                &get(8, &thumbs[8]),
                &many,
                &x.store,
                now,
                &mut yes,
                &mut || true
            ),
            Verdict::Close
        );
    }

    /// A video whose hash list names one file, a thumbnail, both held in `store`; and that file's
    /// sha256.
    fn one_file(store: &Mem, file: &[u8]) -> (VideoFiles, String) {
        let sha = store.put(file).unwrap();
        let list: HashList = serde_json::from_value(serde_json::json!({
            "v": 1,
            "video": "nfx:mainnet:1:salt-flats-dusk",
            "files": [{"name": "t.jpg", "role": "thumb", "sha256": sha, "size": file.len()}],
            "renditions": [],
        }))
        .unwrap();
        let root = store.put(&serde_json::to_vec(&list).unwrap()).unwrap();
        let mut files = VideoFiles::default();
        files.insert(root, Arc::new(list));
        (files, sha)
    }

    /// A channel whose peer has sent its `hello` and the requests `asks`.
    fn asked(
        files: &VideoFiles,
        store: &dyn ContentStore,
        now: Instant,
        asks: &[Message<'_>],
    ) -> FileChan {
        let mut f = chan(now);
        let hello = Message::Hello {
            version: fc::VERSION,
            flags: 0,
        };
        for m in std::iter::once(&hello).chain(asks) {
            let v = f.read(
                &m.encode().unwrap(),
                files,
                store,
                now,
                &mut || true,
                &mut || true,
            );
            assert_eq!(v, Verdict::Fine, "{m:?}");
        }
        f
    }

    #[test]
    fn the_queue_never_passes_256_kib() {
        // NFX-10 §6.10: at most 256 KiB of `data` ahead of the transport, what the transport
        // holds included; a message that does not fit waits. And never more than the room the
        // connection's 16 MiB across both channels leaves.
        let store = Mem::default();
        let big: Vec<u8> = (0..300 * 1024).map(|i| (i % 253) as u8).collect();
        let (files, big_sha) = one_file(&store, &big);
        let now = Instant::now();
        let get = [Message::Get {
            req: 1,
            sha: sha(&big_sha),
        }];
        let fetch = |s: &str| store.get(s).ok().map(Bytes::from);
        for buffered in [
            0,
            1,
            8 * 1024,
            FRAME - 1,
            FRAME,
            fc::MAX_QUEUED - FRAME,
            fc::MAX_QUEUED - 1,
        ] {
            let mut f = asked(&files, &store, now, &get);
            f.refill(buffered, usize::MAX, &files, &store, &mut |s| fetch(s));
            assert!(buffered + f.queued() <= fc::MAX_QUEUED, "{buffered}");
            assert!(
                buffered + f.queued() + FRAME > fc::MAX_QUEUED,
                "{buffered}: as much as fits"
            );
            assert!(f.out.iter().all(|(_, m)| m.len() == FRAME));
        }
        let mut f = asked(&files, &store, now, &get);
        f.refill(0, 3 * FRAME + 10, &files, &store, &mut |s| fetch(s));
        assert_eq!(f.out.len(), 3, "the connection's room");
        f.refill(0, 0, &files, &store, &mut |s| fetch(s));
        assert_eq!(f.out.len(), 3, "none");
    }

    #[test]
    fn a_request_is_open_until_its_last_answer_is_written() {
        // NFX-10 §6.10: open for the server until it has sent its last answer, not merely queued
        // it. So a second `get` of a file whose first answer still waits here (its `data` not yet
        // written, so not yet counted toward the file's two sends) is two open requests for one
        // file, never a way to a third send.
        let x = fixture();
        let now = Instant::now();
        let get = |req| Message::Get {
            req,
            sha: sha(&x.init_a),
        };
        let mut f = asked(&x.files, &x.store, now, &[get(1)]);
        drain(&mut f, &x.files, &x.store);
        assert_eq!(f.book.requests().open_count(), 0, "written: closed");
        let read = |f: &mut FileChan, m: Message<'_>| {
            f.read(
                &m.encode().unwrap(),
                &x.files,
                &x.store,
                now,
                &mut || true,
                &mut || true,
            )
        };
        assert_eq!(read(&mut f, get(2)), Verdict::Fine);
        f.refill(0, usize::MAX, &x.files, &x.store, &mut |s| {
            x.store.get(s).ok().map(Bytes::from)
        });
        assert_eq!(f.out.len(), 2, "its `data` and `end`, queued");
        assert_eq!(f.book.requests().open_count(), 1, "queued is not sent");
        assert_eq!(read(&mut f, get(3)), Verdict::Close);
        // `have`, `missing` and `busy` close their requests once written too.
        let mut f = asked(
            &x.files,
            &x.store,
            now,
            &[
                Message::List {
                    req: 1,
                    root: sha(&x.root),
                },
                Message::Get {
                    req: 2,
                    sha: sha(&x.seg_b1),
                },
            ],
        );
        assert_eq!(f.book.requests().open_count(), 2);
        f.pop_sent();
        assert_eq!(f.book.requests().open_count(), 1);
        f.pop_sent();
        assert_eq!(f.book.requests().open_count(), 0);
    }

    #[test]
    fn an_empty_file_is_its_end_alone() {
        // A hash list may list a file of 0 bytes: it is `end` with no `data`, and with no `data`
        // it never counts toward the file's two sends.
        let store = Mem::default();
        let (files, empty) = one_file(&store, b"");
        let now = Instant::now();
        let mut f = asked(&files, &store, now, &[]);
        for req in [1, 2, 3] {
            let m = Message::Get {
                req,
                sha: sha(&empty),
            };
            let v = f.read(
                &m.encode().unwrap(),
                &files,
                &store,
                now,
                &mut || true,
                &mut || true,
            );
            assert_eq!(v, Verdict::Fine);
            assert_eq!(
                drain(&mut f, &files, &store),
                [Message::End { req }.encode().unwrap()]
            );
        }
        assert_eq!(f.served, 3);
    }

    #[test]
    fn a_file_no_longer_served_when_its_turn_comes_is_missing() {
        // What the channel serves is looked at again when a waiting request's turn comes: a file
        // its room no longer serves by then (here the room turned silent, NFX-10 §6.10) is
        // `missing`, and none of it is read. One still served then is sent whole.
        let x = fixture();
        let now = Instant::now();
        let get = |req| Message::Get {
            req,
            sha: sha(&x.init_a),
        };
        let mut f = asked(&x.files, &x.store, now, &[get(1)]);
        assert!(f.busy(), "it waits its turn");
        let read = std::cell::Cell::new(0);
        f.refill(0, usize::MAX, &VideoFiles::silent(), &x.store, &mut |_| {
            read.set(read.get() + 1);
            None
        });
        let got: Vec<Vec<u8>> = f.out.iter().map(|(_, b)| b.to_vec()).collect();
        assert_eq!(got, [Message::Missing { req: 1 }.encode().unwrap()]);
        assert_eq!(read.get(), 0, "none of it read");
        let mut f = asked(&x.files, &x.store, now, &[get(2)]);
        assert_eq!(
            drain(&mut f, &x.files, &x.store),
            data_messages(2, b"init a").unwrap()
        );
    }

    #[test]
    fn a_file_is_served_while_a_held_hash_list_names_it() {
        // NFX-10 §6.10: a server serves only files of a hash list it holds and has verified. A
        // file is served while the store still holds a hash list that names it, whichever one;
        // once it holds none, a `get` is `missing`, as a `list` is, though the file is still
        // held. A `get` asked while one was held, whose turn comes once none is, is `missing` too.
        let x = fixture();
        let now = Instant::now();
        // Another hash list of the video that names a's init, held too.
        let list: HashList = serde_json::from_value(serde_json::json!({
            "v": 1,
            "video": "nfx:mainnet:1:salt-flats-dusk",
            "files": [{"name": "ia.mp4", "role": "init", "sha256": x.init_a, "size": 6}],
            "renditions": [],
        }))
        .unwrap();
        let other = serde_json::to_vec(&list).unwrap();
        let other_root = x.store.put(&other).unwrap();
        let mut files = x.files.clone();
        files.insert(other_root.clone(), Arc::new(list));
        let get = |req| Message::Get {
            req,
            sha: sha(&x.init_a),
        };
        let ask = |req| {
            let mut f = asked(&files, &x.store, now, &[get(req)]);
            drain(&mut f, &files, &x.store)
        };
        let missing = |req| [Message::Missing { req }.encode().unwrap()];
        assert_eq!(ask(1), data_messages(1, b"init a").unwrap(), "both held");
        x.store.remove(&x.root).unwrap();
        assert_eq!(
            ask(2),
            data_messages(2, b"init a").unwrap(),
            "the other still names it"
        );
        x.store.remove(&other_root).unwrap();
        assert_eq!(ask(3), missing(3), "none held");
        assert!(x.store.has(&x.init_a), "the file itself still is");
        assert!(files.have(&x.root, &x.store).is_none(), "`list`: `missing`");
        x.store.put(&other).unwrap();
        let mut f = asked(&files, &x.store, now, &[get(4)]);
        x.store.remove(&other_root).unwrap();
        assert_eq!(
            drain(&mut f, &files, &x.store),
            missing(4),
            "gone by its turn"
        );
    }

    #[test]
    fn an_answer_under_way_ends_once_no_held_hash_list_names_its_file() {
        // An answer under way goes on while the store holds a hash list that names its file,
        // whichever, and ends `missing` once it holds none (NFX-10 §6.10), though what the
        // channel serves still names the file and the store still holds the file itself.
        let x = fixture();
        let now = Instant::now();
        // Another hash list of the video that names the big file, held too.
        let list: HashList = serde_json::from_value(serde_json::json!({
            "v": 1,
            "video": "nfx:mainnet:1:salt-flats-dusk",
            "files": [{"name": "t.jpg", "role": "thumb", "sha256": x.big_sha, "size": x.big.len()}],
            "renditions": [],
        }))
        .unwrap();
        let other_root = x.store.put(&serde_json::to_vec(&list).unwrap()).unwrap();
        let mut files = x.files.clone();
        files.insert(other_root.clone(), Arc::new(list));
        let get = Message::Get {
            req: 1,
            sha: sha(&x.big_sha),
        };
        let mut f = asked(&files, &x.store, now, &[get]);
        // The transport takes one message: the first `data` goes, the rest waits.
        f.refill(
            fc::MAX_QUEUED - FRAME,
            usize::MAX,
            &files,
            &x.store,
            &mut |s| x.store.get(s).ok().map(Bytes::from),
        );
        assert_eq!(f.out.len(), 1);
        f.pop_sent();
        assert!(f.sending.is_some(), "under way");
        x.store.remove(&x.root).unwrap();
        f.withdraw(&files, &x.store);
        assert!(f.sending.is_some(), "the other list still names it");
        x.store.remove(&other_root).unwrap();
        assert!(files.servable(&x.big_sha) && x.store.has(&x.big_sha));
        f.withdraw(&files, &x.store);
        assert!(f.sending.is_none());
        let queued: Vec<Vec<u8>> = f.out.iter().map(|(_, b)| b.to_vec()).collect();
        assert_eq!(queued, [Message::Missing { req: 1 }.encode().unwrap()]);
        f.pop_sent();
        assert_eq!(f.book.requests().open_count(), 0);
    }

    #[test]
    fn a_list_answered_missing_is_answered_have_if_served_before_it_is_written() {
        // A `list` asked before its hash list is served is answered `missing`. Served before
        // that is written, it goes out as the `have` a `list` asked now gets, in its place:
        // one answer, as for one first answered `have`.
        let x = fixture();
        let now = Instant::now();
        let ask = Message::List {
            req: 1,
            root: sha(&x.root),
        };
        let mut f = asked(&VideoFiles::default(), &x.store, now, &[ask]);
        let queued =
            |f: &FileChan| -> Vec<Vec<u8>> { f.out.iter().map(|(_, b)| b.to_vec()).collect() };
        assert_eq!(queued(&f), [Message::Missing { req: 1 }.encode().unwrap()]);
        f.withdraw(&x.files, &x.store);
        let have = x.files.have(&x.root, &x.store).unwrap();
        assert_eq!(
            queued(&f),
            [Message::Have { req: 1, have }.encode().unwrap()]
        );
        f.pop_sent();
        assert_eq!(f.book.requests().open_count(), 0);
        assert!(f.listing.is_empty());
    }

    #[test]
    fn a_list_answer_is_what_holds_when_it_is_written() {
        // The store lost the hash list, so a `list` is answered `missing`; it holds the list
        // again before that is written, with nothing withdrawn in between (lost and back between
        // two of the mesh's counts: no count changed). The `have` a `list` asked now gets goes
        // out in its place. The other way round, a `have` whose list the store lost by then goes
        // out `missing`. One answer per request either way.
        let x = fixture();
        let now = Instant::now();
        let list = |req| Message::List {
            req,
            root: sha(&x.root),
        };
        let front = |f: &mut FileChan| f.next_out(&x.files, &x.store).map(|b| b.to_vec());
        let bytes = x.store.get(&x.root).unwrap();
        x.store.remove(&x.root).unwrap();
        let mut f = asked(&x.files, &x.store, now, &[list(1)]);
        let missing = |req| Message::Missing { req }.encode().unwrap();
        assert_eq!(f.out.front().map(|(_, b)| b.to_vec()), Some(missing(1)));
        x.store.put(&bytes).unwrap();
        let have = x.files.have(&x.root, &x.store).unwrap();
        let have = |req| {
            Message::Have {
                req,
                have: have.clone(),
            }
            .encode()
            .unwrap()
        };
        assert_eq!(front(&mut f), Some(have(1)), "held again: `have`");
        assert_eq!(f.out.len(), 1);
        f.pop_sent();
        assert!(f.out.is_empty() && f.listing.is_empty());
        assert_eq!(f.book.requests().open_count(), 0);

        let mut f = asked(&x.files, &x.store, now, &[list(2)]);
        assert_eq!(f.out.front().map(|(_, b)| b.to_vec()), Some(have(2)));
        x.store.remove(&x.root).unwrap();
        assert_eq!(front(&mut f), Some(missing(2)), "lost: `missing`");
        assert_eq!(f.out.len(), 1);
        f.pop_sent();
        assert!(f.out.is_empty() && f.listing.is_empty());
        assert_eq!(f.book.requests().open_count(), 0);
    }

    #[test]
    fn a_file_gone_from_the_store_by_its_turn_is_missing_whatever_is_cached() {
        // A `get` admitted while the store held the file, whose turn comes once it is gone, is
        // `missing`, as it is with nothing cached: the verified-bytes cache (`fetch`) may still
        // have its bytes, and is not asked. A file still held takes its bytes from the cache.
        let x = fixture();
        let now = Instant::now();
        let get = |req| Message::Get {
            req,
            sha: sha(&x.init_a),
        };
        let fetched = std::cell::Cell::new(0);
        let mut cached = |_: &str| {
            fetched.set(fetched.get() + 1);
            Some(Bytes::from_static(b"init a"))
        };
        let queued =
            |f: &FileChan| -> Vec<Vec<u8>> { f.out.iter().map(|(_, b)| b.to_vec()).collect() };
        let mut f = asked(&x.files, &x.store, now, &[get(1)]);
        x.store.remove(&x.init_a).unwrap();
        f.refill(0, usize::MAX, &x.files, &x.store, &mut cached);
        assert_eq!(queued(&f), [Message::Missing { req: 1 }.encode().unwrap()]);
        assert_eq!(fetched.get(), 0, "the cache is not asked");
        x.store.put(b"init a").unwrap();
        let mut f = asked(&x.files, &x.store, now, &[get(2)]);
        f.refill(0, usize::MAX, &x.files, &x.store, &mut cached);
        assert_eq!(queued(&f), data_messages(2, b"init a").unwrap());
        assert_eq!(fetched.get(), 1, "held: from the cache");
    }

    #[test]
    fn a_channel_asked_nothing_idles_from_its_opening() {
        // NFX-10 §6.9: the side that serves closes a video-room connection 20 s after the file
        // channel opened when it was asked nothing. Our own `hello`, queued or still in the
        // transport, is no work, so writing it restarts nothing. After a request, what waits is.
        let x = fixture();
        let t0 = Instant::now();
        let s = Duration::from_secs;
        let hello = Message::Hello {
            version: fc::VERSION,
            flags: 0,
        }
        .encode()
        .unwrap();
        let read = |f: &mut FileChan, m: &[u8], t: Instant| {
            f.read(m, &x.files, &x.store, t, &mut || true, &mut || true)
        };
        let mut f = FileChan::new(id(), t0, 65_536, true);
        assert_eq!(f.out.len(), 1, "our `hello`, queued");
        assert_eq!(read(&mut f, &hello, t0 + s(1)), Verdict::Fine);
        assert_eq!(f.idle_for(t0 + s(1), 0), s(1), "our `hello` queued");
        f.pop_sent();
        assert_eq!(f.idle_for(t0 + s(10), 300), s(10), "in the transport");
        assert_eq!(
            f.idle_for(t0 + s(11), 0),
            s(11),
            "drained: from the opening"
        );
        assert!(f.idle_for(t0 + s(21), 0) > VIDEO_ROOM_IDLE);

        // Asked: its answer, queued and then in the transport, is work.
        let mut f = FileChan::new(id(), t0, 65_536, true);
        assert_eq!(read(&mut f, &hello, t0), Verdict::Fine);
        let list = Message::List {
            req: 1,
            root: sha(&x.root),
        }
        .encode()
        .unwrap();
        assert_eq!(read(&mut f, &list, t0 + s(2)), Verdict::Fine);
        assert_eq!(f.idle_for(t0 + s(15), 0), Duration::ZERO, "`have` queued");
        while !f.out.is_empty() {
            f.pop_sent();
        }
        assert_eq!(
            f.idle_for(t0 + s(16), 200),
            Duration::ZERO,
            "in the transport"
        );
        assert_eq!(f.idle_for(t0 + s(17), 0), Duration::ZERO, "just drained");
        assert_eq!(f.idle_for(t0 + s(38), 0), s(21));
    }

    #[test]
    fn a_hello_read_3_s_after_the_opening_is_late() {
        // Read in the same pump as the deadline, before it is checked: the channel still closes.
        let x = fixture();
        let t0 = Instant::now();
        let hello = Message::Hello {
            version: 1,
            flags: 0,
        }
        .encode()
        .unwrap();
        let mut f = FileChan::new(id(), t0, 65_536, true);
        let at = |f: &mut FileChan, m: &[u8], t: Instant| {
            f.read(m, &x.files, &x.store, t, &mut || true, &mut || true)
        };
        assert_eq!(at(&mut f, &hello, t0 + HELLO_TIMEOUT), Verdict::Close);
        let mut f = FileChan::new(id(), t0, 65_536, true);
        let just = t0 + HELLO_TIMEOUT - Duration::from_millis(1);
        assert_eq!(at(&mut f, &hello, just), Verdict::Fine);
        let list = Message::List {
            req: 1,
            root: sha(&x.root),
        }
        .encode()
        .unwrap();
        assert_eq!(
            at(&mut f, &list, t0 + Duration::from_secs(60)),
            Verdict::Fine,
            "once it came, no deadline"
        );
    }

    #[test]
    fn a_peer_with_no_hello_is_late_after_3_s() {
        let now = Instant::now();
        let f = FileChan::new(id(), now, 65_536, true);
        assert_eq!(f.hello_due(), Some(now + HELLO_TIMEOUT));
        assert_eq!(
            Message::decode(&f.out[0].1).unwrap(),
            Message::Hello {
                version: 1,
                flags: fc::FLAG_FILES
            }
        );
    }

    #[test]
    fn a_silent_room_sets_no_bit_and_serves_nothing() {
        let now = Instant::now();
        let f = FileChan::new(id(), now, 65_536, VideoFiles::silent().answers());
        assert_eq!(
            Message::decode(&f.out[0].1).unwrap(),
            Message::Hello {
                version: 1,
                flags: 0
            }
        );
        let x = fixture();
        let silent = VideoFiles::silent();
        assert!(!silent.answers());
        assert!(!silent.servable(&x.root), "not even a hash list it holds");
        assert!(silent.have(&x.root, &x.store).is_none());
        assert!(x.files.answers());
    }

    #[test]
    fn a_queued_answer_ends_missing_once_the_store_loses_every_list_naming_it() {
        // The store loses a hash list between two of the mesh's counts: nothing withdraws, but
        // each message of an answer under way, queued already, goes only while the store holds a
        // list that names its file (NFX-10 §6.10). Another list naming it keeps it going; with
        // none, its next message is `missing`, in place of the rest.
        let x = fixture();
        let now = Instant::now();
        let list: HashList = serde_json::from_value(serde_json::json!({
            "v": 1,
            "video": "nfx:mainnet:1:salt-flats-dusk",
            "files": [{"name": "t.jpg", "role": "thumb", "sha256": x.big_sha, "size": x.big.len()}],
            "renditions": [],
        }))
        .unwrap();
        let other_root = x.store.put(&serde_json::to_vec(&list).unwrap()).unwrap();
        let mut files = x.files.clone();
        files.insert(other_root.clone(), Arc::new(list));
        let get = Message::Get {
            req: 1,
            sha: sha(&x.big_sha),
        };
        let mut f = asked(&files, &x.store, now, &[get]);
        f.refill(0, usize::MAX, &files, &x.store, &mut |s| {
            x.store.get(s).ok().map(Bytes::from)
        });
        let whole = data_messages(1, &x.big).unwrap();
        assert_eq!(f.out.len(), whole.len(), "all of it queued");
        let next = |f: &mut FileChan| {
            let m = f.next_out(&files, &x.store).map(|b| b.to_vec());
            assert!(!f.pop_sent(), "no `end`");
            m
        };
        assert_eq!(next(&mut f).as_ref(), Some(&whole[0]));
        x.store.remove(&x.root).unwrap();
        assert_eq!(
            next(&mut f).as_ref(),
            Some(&whole[1]),
            "the other still names it"
        );
        x.store.remove(&other_root).unwrap();
        assert!(files.servable(&x.big_sha) && x.store.has(&x.big_sha));
        assert_eq!(
            next(&mut f),
            Some(Message::Missing { req: 1 }.encode().unwrap())
        );
        assert!(f.out.is_empty(), "the rest dropped");
        assert_eq!(f.book.requests().open_count(), 0);
        assert!(f.answering.is_empty());
    }

    #[test]
    fn an_end_written_is_a_file_served() {
        // What the transport took of a file channel: a file answer's `end` says the file was
        // served whole (what makes a link worth offering to again); its `data`, our `hello`,
        // and the last answer of a request that got no file (`missing`, `have`) do not.
        let x = fixture();
        let now = Instant::now();
        let mut f = FileChan::new(id(), now, 65_536, true);
        assert!(!f.pop_sent(), "our `hello`");
        let hello = Message::Hello {
            version: fc::VERSION,
            flags: 0,
        };
        for m in [
            hello,
            Message::Get {
                req: 1,
                sha: sha(&x.init_a),
            },
            Message::Get {
                req: 2,
                sha: sha(&x.seg_b1),
            },
            Message::List {
                req: 3,
                root: sha(&x.root),
            },
        ] {
            let v = f.read(
                &m.encode().unwrap(),
                &x.files,
                &x.store,
                now,
                &mut || true,
                &mut || true,
            );
            assert_eq!(v, Verdict::Fine);
        }
        f.refill(0, usize::MAX, &x.files, &x.store, &mut |s| {
            x.store.get(s).ok().map(Bytes::from)
        });
        let mut ends = Vec::new();
        while let Some(m) = f.next_out(&x.files, &x.store).map(|b| b.to_vec()) {
            ends.push((m[0], f.pop_sent()));
        }
        let ty = |name: &str| fc::TYPES.iter().position(|t| *t == name).unwrap() as u8;
        assert_eq!(
            ends,
            [
                (ty("missing"), false),
                (ty("have"), false),
                (ty("data"), false),
                (ty("end"), true),
            ]
        );
    }

    #[test]
    fn files_in_flight_stay_within_the_endpoints_budget() {
        // The full files that answers under way hold, on every channel of an endpoint, stay
        // within its budget: a file held for one answer is shared by another at no cost, one that
        // would pass the budget at the size its hash list gives it is `busy` (over a limit now:
        // ask elsewhere, NFX-10 §6.10) and never read, and a file is let go once its last answer
        // has queued its last `data`, or ends, or its channel goes.
        let x = fixture();
        let now = Instant::now();
        let in_flight = InFlight::new(x.big.len() + 3);
        let reads = std::cell::Cell::new(0);
        let mut fetch = |s: &str| {
            reads.set(reads.get() + 1);
            x.store.get(s).ok().map(Bytes::from)
        };
        let get = |req, file: &str| Message::Get {
            req,
            sha: sha(file),
        };
        let budgeted = |asks: &[Message<'_>]| {
            let mut f = asked(&x.files, &x.store, now, asks);
            f.in_flight = Some(in_flight.clone());
            f
        };
        let queued =
            |f: &FileChan| -> Vec<Vec<u8>> { f.out.iter().map(|(_, b)| b.to_vec()).collect() };
        // A transport that takes one message more: the big file's answer stays under way.
        let stalled = fc::MAX_QUEUED - FRAME;
        let mut one = budgeted(&[get(1, &x.big_sha)]);
        one.refill(stalled, usize::MAX, &x.files, &x.store, &mut fetch);
        assert!(one.sending.is_some());
        assert_eq!(in_flight.held(), x.big.len());
        let mut two = budgeted(&[get(1, &x.big_sha)]);
        two.refill(stalled, usize::MAX, &x.files, &x.store, &mut fetch);
        assert!(two.sending.is_some(), "shared");
        assert_eq!((in_flight.held(), reads.get()), (x.big.len(), 1));
        // Six bytes more, as its hash list says, would pass it: `busy`, and nothing read.
        let mut three = budgeted(&[get(1, &x.init_a)]);
        three.refill(0, usize::MAX, &x.files, &x.store, &mut fetch);
        assert_eq!(queued(&three), [Message::Busy { req: 1 }.encode().unwrap()]);
        assert_eq!((in_flight.held(), reads.get()), (x.big.len(), 1));
        drop(one);
        assert_eq!(in_flight.held(), x.big.len(), "the other answer holds it");
        // The rest of it queued: let go.
        two.refill(0, usize::MAX, &x.files, &x.store, &mut fetch);
        assert!(two.sending.is_none());
        assert_eq!(in_flight.held(), 0);
        let mut four = budgeted(&[get(1, &x.init_a)]);
        four.refill(0, usize::MAX, &x.files, &x.store, &mut fetch);
        assert_eq!(queued(&four), data_messages(1, b"init a").unwrap());
        assert_eq!(in_flight.held(), 0, "queued whole");

        // Spent: a `get` is `busy` with nothing read.
        let full = InFlight::new(x.big.len());
        let mut f = asked(&x.files, &x.store, now, &[get(1, &x.big_sha)]);
        f.in_flight = Some(full.clone());
        f.refill(stalled, usize::MAX, &x.files, &x.store, &mut fetch);
        assert_eq!(full.held(), x.big.len());
        let before = reads.get();
        let mut g = asked(&x.files, &x.store, now, &[get(1, &x.init_a)]);
        g.in_flight = Some(full.clone());
        g.refill(0, usize::MAX, &x.files, &x.store, &mut fetch);
        assert_eq!(queued(&g), [Message::Busy { req: 1 }.encode().unwrap()]);
        assert_eq!(reads.get(), before, "nothing read");
        // Cancelled mid-answer: let go.
        let cancel = Message::Cancel { req: 1 };
        let v = f.read(
            &cancel.encode().unwrap(),
            &x.files,
            &x.store,
            now,
            &mut || true,
            &mut || true,
        );
        assert_eq!((v, full.held()), (Verdict::Fine, 0));

        // A file larger than the whole budget: `busy` with nothing held, and nothing read.
        let small = InFlight::new(x.big.len() - 1);
        let before = reads.get();
        let mut f = asked(&x.files, &x.store, now, &[get(1, &x.big_sha)]);
        f.in_flight = Some(small.clone());
        f.refill(0, usize::MAX, &x.files, &x.store, &mut fetch);
        assert_eq!(queued(&f), [Message::Busy { req: 1 }.encode().unwrap()]);
        assert_eq!((small.held(), reads.get()), (0, before));

        // A hash list itself, whose size no list gives: `busy` unread below the most a list
        // holds; otherwise read and held at its own length.
        let list_len = x.store.get(&x.root).unwrap().len();
        for (budget, held) in [
            (hashlist::MAX_BYTES - 1, 0),
            (hashlist::MAX_BYTES, list_len),
        ] {
            let lists = InFlight::new(budget);
            let before = reads.get();
            let mut f = asked(&x.files, &x.store, now, &[get(1, &x.root)]);
            f.in_flight = Some(lists.clone());
            // A transport with no room for its `data`: the answer stays under way.
            f.refill(
                fc::MAX_QUEUED - 1,
                usize::MAX,
                &x.files,
                &x.store,
                &mut fetch,
            );
            assert_eq!(lists.held(), held, "budget {budget}");
            assert_eq!(reads.get() - before, usize::from(held > 0));
        }

        // Bytes longer than every list that names the file gives it: `missing` (no list names
        // those), and so is a read that fails. Neither holds anything after.
        let wrong: HashList = serde_json::from_value(serde_json::json!({
            "v": 1,
            "video": "nfx:mainnet:1:salt-flats-dusk",
            "files": [{"name": "ia.mp4", "role": "init", "sha256": x.init_a, "size": 1}],
            "renditions": [],
        }))
        .unwrap();
        let wrong_root = x.store.put(&serde_json::to_vec(&wrong).unwrap()).unwrap();
        let mut short = VideoFiles::default();
        short.insert(wrong_root, Arc::new(wrong));
        let roomy = InFlight::new(1 << 20);
        let mut f = asked(&short, &x.store, now, &[get(1, &x.init_a)]);
        f.in_flight = Some(roomy.clone());
        f.refill(0, usize::MAX, &short, &x.store, &mut fetch);
        assert_eq!(queued(&f), [Message::Missing { req: 1 }.encode().unwrap()]);
        assert_eq!(roomy.held(), 0, "longer than its list says");
        let mut f = asked(&x.files, &x.store, now, &[get(1, &x.init_a)]);
        f.in_flight = Some(roomy.clone());
        f.refill(0, usize::MAX, &x.files, &x.store, &mut |_| None);
        assert_eq!(queued(&f), [Message::Missing { req: 1 }.encode().unwrap()]);
        assert_eq!(roomy.held(), 0, "not read");
    }

    #[test]
    fn a_file_is_let_go_once_its_last_data_is_queued() {
        // The big file's last `data` fills the queue: the file is let go at once, its charge with
        // it, though its `end` waits for room; the request stays open until that is written.
        let x = fixture();
        let now = Instant::now();
        let in_flight = InFlight::new(x.big.len());
        let get = Message::Get {
            req: 1,
            sha: sha(&x.big_sha),
        };
        let mut f = asked(&x.files, &x.store, now, &[get]);
        f.in_flight = Some(in_flight.clone());
        let mut fetch = |s: &str| x.store.get(s).ok().map(Bytes::from);
        // Room for its three `data` exactly: two full ones, and one of the 7 bytes left.
        let last = 5 + (x.big.len() - 2 * fc::MAX_DATA);
        let buffered = fc::MAX_QUEUED - 2 * FRAME - last;
        f.refill(buffered, usize::MAX, &x.files, &x.store, &mut fetch);
        assert_eq!(f.out.len(), 3, "three `data`, no `end` yet");
        assert_eq!(in_flight.held(), 0, "let go with its last `data` queued");
        assert!(f.busy(), "its `end` waits");
        assert_eq!(f.book.requests().open_count(), 1);
        // Room again: the `end`, and the request closes once it is written.
        f.refill(0, usize::MAX, &x.files, &x.store, &mut fetch);
        assert_eq!(f.out.len(), 4);
        assert!(!f.busy() && f.served == 1);
        let ends: Vec<bool> = (0..4).map(|_| f.pop_sent()).collect();
        assert_eq!(ends, [false, false, false, true]);
        assert_eq!(f.book.requests().open_count(), 0);
    }

    #[test]
    fn media_files_reads_init_and_segments() {
        let (init, segs) = media_files(
            "#EXTM3U\n#EXT-X-MAP:URI=\"abc.mp4\",BYTERANGE=\"1@0\"\n#EXTINF:2,\nd.m4s\n",
        );
        assert_eq!(init.as_deref(), Some("abc"));
        assert_eq!(segs, vec!["d".to_owned()]);
    }
}
