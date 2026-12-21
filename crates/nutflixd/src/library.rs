//! A node's library (ADR 0113; `docs/nfx/control.md` §4.3 and §4.6 to §4.8): the videos its
//! user adds by address, fetched whole and seeded, paused, resumed and removed, recorded in
//! `kept.json` with why each is kept ([`crate::keep`], NFX-18), and a creator's videos looked up
//! on the node's relays. The control socket's handler calls it; nothing here reads a socket.
//!
//! - **Add** ([`Library::add`]): a video never watched here, kept for the reason `downloaded`
//!   (NFX-18 §2.2). Its hash list comes first, so that what it takes is known before any segment
//!   is fetched: more than the cap leaves is refused ([`LibraryError::OverCap`]), and nothing
//!   is fetched or evicted for it. It is seeded once whole, and again after a restart
//!   ([`Library::configure`]).
//! - **Pause and resume**: a paused video is neither fetched, announced nor seeded from the
//!   moment the pause answers, and the node's origin and browser swarms serve it no more. Its
//!   iroh-blobs tags are dropped then, but its blobs leave the blob store only at the next
//!   garbage collection, and until then a peer that already knows their hashes may still fetch
//!   them over iroh. Its files stay, and it stays paused across a restart. Resuming a video
//!   whole here seeds it with no fetch. A pause is by address, but the origin and the blob
//!   store serve by revision (the hash list's root): while another video the node holds has
//!   the same root, the origin goes on serving that root and its tags stay, so its media stays
//!   fetchable, past any garbage collection, until that video is let go of too. Only the
//!   paused address's own fetch, beacons and browser swarms stop. A pause lets go of the
//!   revision the library keeps, and so of a watch of that revision. A watch already under way
//!   of another revision of the same address (a player that resumed an older one) is a hold
//!   of its own: it plays on, and the node goes on serving that revision to it, until it ends.
//!   So does a watch begun after the pause. A pause that succeeded means the library's
//!   revision is let go of, not that nothing of the address is served.
//! - **Remove**: off the list. Its files are deleted only when asked, never those of a video
//!   this node published ([`LibraryError::Denied`]), and never one another kept video, or a
//!   video the node holds, still needs. It lets go of the revision the library keeps as a
//!   pause does: a watch of another revision of the address plays on, and keeps its files.
//! - **List** ([`Library::list`]): a snapshot of every video, with what each holds in the store,
//!   counted from a cache: a list never walks the store.
//! - **Lookup** ([`Library::lookup`]): one creator's current videos on a network, newest first,
//!   a page at a time.
//!
//! A video the node's command line names (`seed`, `fetch` or `pull`) is the command line's
//! ([`Library::configure`]): an add, a pause, a resume, a removal and keeping it published
//! ([`Library::keep_published`]) are refused ([`LibraryError::Pinned`]) and change nothing,
//! so the library never stops a job the command line runs, nor deletes the files it serves.
//!
//! Nothing the node runs for the library is ever left unrecorded in `kept.json`, and a video
//! whose start failed is never found recorded running at the next start: it is found paused,
//! or not at all. An add records the video paused before the node takes it on, and resumed once
//! the node has; a resume, and keeping what this node published, are recorded once the node
//! has taken the video on. When that last record cannot be written the node lets go of what
//! it took on, and the video stays as it was recorded (an add's, paused), so that a pause or a
//! removal finishes what the node could not let go of, and the next start does not start it.
//! What stops one (a pause, a removal, a published video's move off the revision before) is
//! recorded first, then done: one cut short leaves the video recorded paused, and a pause again
//! finishes it ([`Library::pause`]), that release and no more: a watch of the video begun
//! since goes on.
//!
//! What a node publishes is recorded apart from this list (control.md §4.8), in
//! [`PUBLISHED_FILE`] beside `kept.json`: each address, and the files its hash lists name. The
//! publish code records it ([`Library::record_published`]); nothing takes anything out of it.
//! A removal refuses to delete the files of a recorded address, or of a video whose reasons
//! include `published`, and never deletes a file the record names, whatever video it is of.
//! A video kept for `published` is recorded there before it leaves `kept.json`. Removing an
//! entry and adding it again does not lift that. A viewer that shares the directory records
//! such an entry the same way ([`record_published_entry`]) before one leaves its list. A video
//! this node published is kept here with the reason `published` ([`Library::keep_published`]),
//! and only once its hash list and every file it names are in the store: an entry kept so
//! never begins without a hash list that can be read. One kept so at another revision is
//! recorded there before it moves to the new one, as before it leaves `kept.json`.
//!
//! Which files such a video has is known only from its hash list. When that list cannot be
//! read as the video leaves `kept.json` (it is gone, or damaged), the record names its root
//! and marks the root's files unknown. While a root so marked, or a video still kept for
//! `published`, has no hash list that can be read here, no file is deleted at all, by a
//! removal here or by a viewer ([`published_files`]). Once its hash list is back in the store
//! (publishing the package again puts it there), its files are spared like any other. A
//! viewer does not let such an entry go: it refuses ([`record_published_entry`]).
//!
//! The record is read from disk for each change that uses it, since a viewer may have added
//! to it since the library was opened. Nothing locks it across processes: an entry another
//! process writes between that read and the write here is lost.
//!
//! One change runs at a time (add, pause, resume, remove, a record of what was published,
//! keeping it, and taking a failed publish's files back out), held across the daemon's work
//! for it, so a slow add holds up a pause by as long as its timeout at most, and a removal
//! never deletes a file recorded published while it ran. A list or a lookup waits for none.

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use nfx_node::nostr::ManifestQuery;
use nfx_node::store::{ContentStore as _, is_sha256_name};
use nfx_node::unix_now;
use nfx_proto::Verified;
use nfx_proto::beacon::parse_a_tag;
use nfx_proto::manifest::Manifest;
use nfx_proto::namespace::Namespace;
use nostr_sdk::prelude::{FromBech32 as _, PublicKey};
use serde::{Deserialize, Serialize};

use crate::control::proto::{ErrorCode, LOOKUP_PAGE};
use crate::daemon::{Config, Daemon, StartError, VideoState};
use crate::keep::{self, FsStore, Kept, KeptVideo, MAX_KEPT, MAX_TITLE, Reason, Reasons};

/// How long an add waits for a video's manifest and hash list.
pub const ADD_WAIT: Duration = Duration::from_secs(60);
/// How long a lookup waits for the relays.
pub const LOOKUP_WAIT: Duration = Duration::from_secs(10);
/// Most of one creator's videos a lookup reads from the relays: ten pages.
pub const MAX_LOOKUP: usize = 10 * LOOKUP_PAGE;
/// How old the count of what a video holds may be before a list counts again, while it is
/// neither whole nor paused.
pub const HELD_REFRESH: Duration = Duration::from_secs(5);
/// The record of what this node published, beside the library's `kept.json`.
pub const PUBLISHED_FILE: &str = "published.json";

/// Why a library request did nothing. A text never repeats an address, a key or a path a
/// caller gave; the handler sends [`LibraryError::code`], never this text.
#[derive(Debug, thiserror::Error)]
pub enum LibraryError {
    /// A value was refused: the request parameter it came in (control.md §4).
    #[error("{0}: a value was refused")]
    Invalid(&'static str),
    /// Not in the library, or (an add) no relay has a current revision of it.
    #[error("not found")]
    NotFound,
    /// Already so: added already, paused already, not paused, or kept by the node already
    /// in another way.
    #[error("{0}")]
    Conflict(&'static str),
    /// It takes `size` bytes once whole, and the cap leaves `room`. Nothing is evicted for it.
    #[error("it takes {size} bytes and the cap leaves {room}")]
    OverCap { size: u64, room: u64 },
    /// The library holds [`MAX_KEPT`] videos: each is a beacon a minute on every relay.
    #[error("the library holds as many videos as it may")]
    Full,
    /// Its files are not deleted: this node published it.
    #[error("the files of a video this node published are not deleted")]
    Denied,
    /// The node's command line names it (`seed`, `fetch` or `pull`): the node runs it as the
    /// command line says, and the library changes nothing of it ([`Library::configure`]).
    #[error("the node's command line names it")]
    Pinned,
    /// Not now: no relay, no seeder in time, no key, or the node is shutting down.
    #[error("{0}")]
    Unavailable(String),
    /// `kept.json` could not be written, or the store's files could not all be deleted.
    #[error(transparent)]
    Io(#[from] io::Error),
    /// The node failed.
    #[error(transparent)]
    Node(#[from] crate::Error),
}

impl LibraryError {
    /// The control socket's code for it (control.md §3).
    #[must_use]
    pub fn code(&self) -> ErrorCode {
        match self {
            Self::Invalid(_) => ErrorCode::Invalid,
            Self::NotFound => ErrorCode::NotFound,
            Self::Conflict(_) => ErrorCode::Conflict,
            Self::OverCap { .. } | Self::Full => ErrorCode::OverCap,
            Self::Denied => ErrorCode::Denied,
            Self::Pinned => ErrorCode::Pinned,
            Self::Unavailable(_) => ErrorCode::Unavailable,
            Self::Io(_) | Self::Node(_) => ErrorCode::Internal,
        }
    }

    /// The request parameter it is about, where there is one.
    #[must_use]
    pub fn field(&self) -> Option<&'static str> {
        match self {
            Self::Invalid(field) => Some(field),
            _ => None,
        }
    }
}

impl From<StartError> for LibraryError {
    fn from(e: StartError) -> Self {
        match e {
            StartError::Address => Self::Invalid("a"),
            StartError::NoKey => Self::Unavailable("this node has no key".into()),
            StartError::ShuttingDown => Self::Unavailable("nutflixd is shutting down".into()),
            StartError::Kept => Self::Conflict("the node keeps it already"),
            StartError::NotFound => Self::NotFound,
            StartError::Unavailable(why) => Self::Unavailable(why),
            StartError::Refused => Self::Conflict("refused"),
            StartError::Released => {
                Self::Unavailable("it was let go of while it was being started".into())
            }
        }
    }
}

/// One video of the library, as [`Library::list`] reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Listed {
    pub a: String,
    /// At most [`MAX_TITLE`] characters. Text from the network.
    pub title: String,
    /// What the node does with it. A paused video has the state it had when it was paused (in
    /// a node started since, [`VideoState::Seeding`] once whole, else
    /// [`VideoState::Fetching`]). `None` when the node runs nothing for it: it was not started
    /// (a node with sharing off, or an entry kept in part).
    pub state: Option<VideoState>,
    pub paused: bool,
    pub reasons: Vec<Reason>,
    /// Bytes it takes once whole, in the renditions kept.
    pub size: u64,
    /// How many of those bytes are in the store, at most [`HELD_REFRESH`] old while it is
    /// fetched.
    pub held: u64,
    /// Bytes this node fetched of it from peers since it started.
    pub received: u64,
    /// Seeders the node knows for it, itself not counted.
    pub seeders: usize,
    /// When it was added (or first kept), in Unix seconds.
    pub added_at: u64,
}

impl Listed {
    /// Its place in a list: newest first, by this key, highest first. Two videos never share
    /// it (an address is in the library once), and it does not change while the video stays.
    #[must_use]
    pub fn key(&self) -> (u64, &str) {
        (self.added_at, &self.a)
    }
}

/// A snapshot of the library ([`Library::list`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Listing {
    /// Every video, newest first ([`Listed::key`]). Pages are the caller's.
    pub videos: Vec<Listed>,
    /// What they hold in the store ([`Listed::held`], summed).
    pub held_bytes: u64,
    /// What they take once whole: what the cap is checked against.
    pub kept_bytes: u64,
    pub cap: u64,
}

/// One video a lookup found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Found {
    pub a: String,
    /// At most [`MAX_TITLE`] characters. Text from the network.
    pub title: String,
    pub published_at: u64,
    /// Whether the library holds it.
    pub held: bool,
}

/// A page of a lookup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LookupPage {
    /// At most [`LOOKUP_PAGE`], newest first.
    pub videos: Vec<Found>,
    /// What to send for the next page; `None` on the last.
    pub next: Option<String>,
    /// The relays had more of the creator's manifests than a lookup reads ([`MAX_LOOKUP`]):
    /// the pages show the first read, which may leave out some of the creator's videos and
    /// the current revision of others. Every page of such a lookup says so.
    pub incomplete: bool,
}

/// The library: `kept.json`, the record of what this node published (read from disk when a
/// change uses it), and what is known of each video while the node runs.
pub struct Library {
    path: PathBuf,
    /// [`PUBLISHED_FILE`], beside `path`.
    published_path: PathBuf,
    inner: Mutex<Inner>,
    /// Held by each change for as long as it runs ([`Library`]'s module docs).
    ops: tokio::sync::Mutex<()>,
}

struct Inner {
    kept: Kept,
    cap: u64,
    /// What each video holds in the store, counted when [`Library::list`] says.
    held: BTreeMap<String, Held>,
    /// The state each paused video had when it was paused, while the node runs.
    paused_in: BTreeMap<String, VideoState>,
    /// The lifecycle each video is in, which an add, a pause, a resume, a removal, a deletion
    /// of its files and keeping it published renew ([`Inner::renew`]): a count a list took in
    /// an earlier one is not recorded. None for a video none of them changed since the library
    /// was opened.
    epochs: BTreeMap<String, u64>,
    /// The last lifecycle given.
    epoch: u64,
    /// Videos recorded stopped (paused, or paused on their way out or off a revision) whose
    /// release failed, by address: the revision that release was to let go of. A pause
    /// finishes that release and no more ([`Daemon::release_leftovers`]), so it never ends a
    /// watch of the video begun since; a removal releases the video again.
    unreleased: BTreeMap<String, String>,
    /// The videos the node's command line names (`seed`, `fetch` or `pull`), as the last
    /// [`Library::configure`] found them: the command line's, which no change here touches.
    commanded: BTreeSet<String>,
    /// How many more commits succeed before one fails (`Some(0)`: the next one): a test's way
    /// to fail one write of `kept.json` among several.
    #[cfg(test)]
    fail_commit_after: Option<usize>,
}

impl Inner {
    /// A new lifecycle for `a`: a count taken before it is not recorded, and the count held
    /// goes, so that the next list counts again.
    fn renew(&mut self, a: &str) {
        self.epoch += 1;
        self.epochs.insert(a.to_owned(), self.epoch);
        self.held.remove(a);
    }

    /// `bytes` as what `a` holds now, in a lifecycle of its own ([`Inner::renew`]): a count a
    /// list began before this and records after it is dropped, not taken over it.
    fn counted(&mut self, a: &str, bytes: u64) {
        self.renew(a);
        self.held.insert(
            a.to_owned(),
            Held {
                bytes,
                at: Instant::now(),
            },
        );
    }

    /// An add, a pause, a resume or a removal of `a`, refused when the command line names it.
    fn changeable(&self, a: &str) -> Result<(), LibraryError> {
        if self.commanded.contains(a) {
            return Err(LibraryError::Pinned);
        }
        Ok(())
    }

    /// Forget all that is known of `a` while the node runs: it left the library.
    fn forget(&mut self, a: &str) {
        self.held.remove(a);
        self.paused_in.remove(a);
        self.epochs.remove(a);
        self.unreleased.remove(a);
    }
}

#[derive(Debug, Clone, Copy)]
struct Held {
    bytes: u64,
    at: Instant,
}

/// A video whose count of held bytes a list takes, as it was when it was found due.
struct Due {
    a: String,
    root: String,
    renditions: Option<Vec<String>>,
    epoch: Option<u64>,
}

/// What this node published (control.md §4.8): by address, the files its hash lists name, the
/// hash lists included. Apart from `kept.json`: no removal takes anything out of it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Published {
    videos: BTreeMap<String, BTreeSet<String>>,
    /// The roots of videos recorded while their hash list could not be read, whose other files
    /// are not known. Each root is named in `videos` too, and its files are read from its hash
    /// list whenever the record is used ([`Published::files`]). Written only when not empty.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    files_unknown: BTreeSet<String>,
}

impl Published {
    /// Read `path`; absent, nothing is published. A file that is not a record is an error:
    /// taken for an empty one, it would let a published video's files be deleted. A record is
    /// a JSON object: serde would take one from an array too (`[{}]`, an empty one).
    fn load(path: &std::path::Path) -> io::Result<Self> {
        let not_one = |why: &dyn std::fmt::Display| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("{PUBLISHED_FILE} is not a record of published videos: {why}"),
            )
        };
        match std::fs::read(path) {
            Ok(bytes) => match serde_json::from_slice(&bytes) {
                Ok(value @ serde_json::Value::Object(_)) => {
                    serde_json::from_value(value).map_err(|e| not_one(&e))
                }
                Ok(_) => Err(not_one(&"not a JSON object")),
                Err(e) => Err(not_one(&e)),
            },
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e),
        }
    }

    /// Every file this node published, as far as the record and the kept videos `list` say:
    /// those the record names, and those named by the hash list in `store` of each root whose
    /// files the record marks unknown and of each video in `list` kept for `published`. An
    /// error while one of those hash lists cannot be read in `store` (it is gone, or damaged):
    /// which files were published is not known then, and nothing may be deleted on the
    /// strength of this. A video kept for `published` counts here because being kept spares
    /// only the files its hash list names ([`keep::delete_video`]): with that list gone, the
    /// rest of its files would not be spared.
    fn files(&self, list: &Kept, store: &FsStore) -> io::Result<BTreeSet<String>> {
        let kept_published = list
            .videos()
            .iter()
            .filter(|v| !v.files_deletable())
            .map(|v| &v.root);
        let mut all: BTreeSet<String> = self.videos.values().flatten().cloned().collect();
        for root in self.files_unknown.iter().chain(kept_published) {
            let (files, _) = keep::video_files(store, root).ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "a video this node published has a hash list that cannot be read here, so \
                     which files are its is not known",
                )
            })?;
            all.extend(files);
        }
        Ok(all)
    }

    /// The record with `files` added to what it names of `a`; `None` when it names them all
    /// already.
    fn adding(&self, a: &str, files: BTreeSet<String>) -> Option<Self> {
        if self
            .videos
            .get(a)
            .is_some_and(|named| named.is_superset(&files))
        {
            return None;
        }
        let mut next = self.clone();
        next.videos.entry(a.to_owned()).or_default().extend(files);
        Some(next)
    }

    /// The record with `root` added to what it names of `a`, and `root`'s files marked
    /// unknown; `None` when it holds both already.
    fn adding_unknown(&self, a: &str, root: &str) -> Option<Self> {
        if self.files_unknown.contains(root)
            && self.videos.get(a).is_some_and(|named| named.contains(root))
        {
            return None;
        }
        let mut next = self.clone();
        next.videos
            .entry(a.to_owned())
            .or_default()
            .insert(root.to_owned());
        next.files_unknown.insert(root.to_owned());
        Some(next)
    }

    /// Write it to `path`, whole and atomically ([`keep::write_atomic`]).
    fn write(&self, path: &std::path::Path) -> io::Result<()> {
        let bytes = serde_json::to_vec_pretty(self).map_err(io::Error::from)?;
        keep::write_atomic(path, &bytes)
    }
}

/// The files the record of what was published names for the kept video `v`: those its hash
/// list in `store` names, the list included. `None` when that list cannot be read there (it
/// is gone, or damaged): which files are its is not known.
fn entry_files(store: &FsStore, v: &KeptVideo) -> Option<BTreeSet<String>> {
    keep::video_files(store, &v.root).map(|(files, _)| files)
}

/// Every file a node published: those the record of what it published names
/// ([`PUBLISHED_FILE`], beside the library's `kept.json` at `kept`, read as [`Library::open`]
/// reads it; absent, none), and those named by the hash list in `store` of each video whose
/// files the record marks unknown, and of each video in `list` (the kept videos) kept for
/// `published`. An error when the record is there and is not one, or while one of those hash
/// lists cannot be read in `store`. For a viewer that shares the library's directory
/// (control.md §4.7): it never deletes a file this names, and nothing at all while this is an
/// error, which is never taken for an empty record.
pub fn published_files(
    kept: &std::path::Path,
    list: &Kept,
    store: &FsStore,
) -> io::Result<BTreeSet<String>> {
    Published::load(&kept.with_file_name(PUBLISHED_FILE))?.files(list, store)
}

/// Add the kept video `v` to the record of what a node published ([`PUBLISHED_FILE`], beside
/// the library's `kept.json` at `kept`), as [`Library::remove`] adds one kept for `published`:
/// its address, and the files its hash list in `store` names. Nothing is taken out of the
/// record. For a viewer that shares the library's directory (control.md §4.7), before an entry
/// kept for `published` leaves `kept.json` or makes way for another revision: once written,
/// the record keeps its files from being deleted. Written before this returns, unless the
/// record names them all already. An error, with nothing written, when that hash list cannot
/// be read in `store` (it is gone, or damaged): which files are its is not known, and the
/// viewer keeps the entry. (A removal in the library records its root instead, and no file is
/// deleted while its hash list stays unreadable: [`published_files`].) An error too when the
/// record there is not one ([`published_files`]) or cannot be written: nothing changed then,
/// unless [`keep::renamed`] says the new record is in place.
pub fn record_published_entry(
    kept: &std::path::Path,
    store: &FsStore,
    v: &KeptVideo,
) -> io::Result<()> {
    let files = entry_files(store, v).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "its hash list cannot be read here, so which files are its is not known",
        )
    })?;
    let path = kept.with_file_name(PUBLISHED_FILE);
    match Published::load(&path)?.adding(&v.a, files) {
        Some(next) => next.write(&path),
        None => Ok(()),
    }
}

/// Add to the record of what a node published at `path` ([`PUBLISHED_FILE`]): it is read now
/// (a viewer sharing the directory may have added to it since the library was opened),
/// `change` adds to it, and it is written back before this returns, unless `change` has
/// nothing to add (`None`). When it cannot be read or written, nothing changed. Nothing locks
/// the file across processes: an entry another process writes between this read and this
/// write is lost.
fn publish_at(
    path: &std::path::Path,
    change: impl FnOnce(&Published) -> Option<Published>,
) -> io::Result<()> {
    let Some(next) = change(&Published::load(path)?) else {
        return Ok(());
    };
    match next.write(path) {
        Ok(()) => Ok(()),
        Err(e) if keep::renamed(&e) => {
            crate::status!("nutflixd: {PUBLISHED_FILE}: {e}");
            Ok(())
        }
        Err(e) => Err(e),
    }
}

impl Library {
    /// The library in `path` (`kept.json`, absent: empty), whose videos may take `cap` bytes.
    /// An error when the file is there and is not a list of kept videos: no list is taken for
    /// an empty one, which would let go of what it names ([`Kept::load`]).
    ///
    /// The record of what this node published is read from [`PUBLISHED_FILE`] beside `path`
    /// (absent: nothing published), and an error too when it is there and is not one. Each
    /// change that uses it reads it again.
    pub fn open(path: impl Into<PathBuf>, cap: u64) -> io::Result<Self> {
        let path = path.into();
        let published_path = path.with_file_name(PUBLISHED_FILE);
        let kept = Kept::load(&path)?;
        Published::load(&published_path)?;
        Ok(Self {
            path,
            published_path,
            inner: Mutex::new(Inner {
                kept,
                cap,
                held: BTreeMap::new(),
                paused_in: BTreeMap::new(),
                epochs: BTreeMap::new(),
                epoch: 0,
                unreleased: BTreeMap::new(),
                commanded: BTreeSet::new(),
                #[cfg(test)]
                fail_commit_after: None,
            }),
            ops: tokio::sync::Mutex::new(()),
        })
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    #[must_use]
    pub fn cap(&self) -> u64 {
        self.lock().cap
    }

    /// The bytes the library's videos may take from now on. Only an add is checked against it:
    /// a lower cap removes nothing (a video its user asked for is never removed to make room,
    /// NFX-18 §2.4), and the next add that does not fit is refused.
    pub fn set_cap(&self, cap: u64) {
        self.lock().cap = cap;
    }

    /// What a node started with `cfg` keeps of the library: every video neither paused nor kept
    /// in part, as a `fetch` item bound to its revision and renditions, which a video whole in
    /// the store seeds with no fetch. A video the command line names already (`seed`, `fetch`
    /// or `pull`) is left to it, and a node without a key, which cannot seed, gets none. Call it
    /// before [`Daemon::start`], with `cfg` as the command line set it: the videos it names are
    /// the command line's from then on, until the next call, and an add, a pause, a resume or
    /// a removal of one is [`LibraryError::Pinned`]. A library never configured knows of none.
    pub fn configure(&self, cfg: &mut Config) {
        let named: BTreeSet<String> = cfg
            .seed
            .iter()
            .chain(&cfg.fetch)
            .chain(&cfg.pull)
            .cloned()
            .collect();
        let mut inner = self.lock();
        inner.commanded.clone_from(&named);
        if cfg.keys.is_none() {
            return;
        }
        for v in inner.kept.videos() {
            if v.paused || v.partial || named.contains(&v.a) || parse_a_tag(&v.a).is_err() {
                continue;
            }
            cfg.fetch.push(v.a.clone());
            cfg.revisions.insert(v.a.clone(), v.root.clone());
            if let Some(ids) = &v.renditions {
                cfg.renditions.insert(v.a.clone(), ids.clone());
            }
        }
    }

    /// The revision (hash-list root) the library keeps of `a`, if it holds it.
    #[must_use]
    pub fn root(&self, a: &str) -> Option<String> {
        self.lock().kept.get(a).map(|v| v.root.clone())
    }

    /// Whether [`Library::keep_published`] may keep `a`: it is held already, or the library
    /// holds fewer than [`MAX_KEPT`] videos.
    #[must_use]
    pub fn has_room_for(&self, a: &str) -> bool {
        let inner = self.lock();
        inner.kept.contains(a) || inner.kept.videos().len() < MAX_KEPT
    }

    /// Whether the node's command line names `a` (`seed`, `fetch` or `pull`), as the last
    /// [`Library::configure`] found it: the library changes nothing of it
    /// ([`LibraryError::Pinned`]).
    #[must_use]
    pub fn pinned(&self, a: &str) -> bool {
        self.lock().commanded.contains(a)
    }

    /// Keep the video this node has just published, at the revision `manifest` names, whose
    /// files are in the store already, for the reason `published` (NFX-18 §1), and seed it
    /// ([`Daemon::seed`]). Held already at that revision, it gains the reason; at another, it
    /// moves to this one with its reasons. Either way it is no longer paused, and it keeps the
    /// place it had in the list. A creator's own video is not checked against the cap. It is
    /// kept only once the hash list `manifest` names and every file that names are in the
    /// store, read off the runtime under the change lock: a video kept for `published` never
    /// begins without a hash list that can be read ([`published_files`]).
    ///
    /// In the order of every change (module docs): held at another revision for the reason
    /// `published`, that revision is recorded published first ([`PUBLISHED_FILE`]: its
    /// address and the files its hash list names, or its root with its files marked unknown
    /// when that list cannot be read), as a removal records it, since it leaves `kept.json`;
    /// when that cannot be written, nothing changed. Held at another revision and not paused,
    /// the entry is recorded paused and the node lets go of that revision; paused at it
    /// already, only what an earlier release left there is let go of
    /// ([`Daemon::release_leftovers`]), so that a watch of the video begun since plays on, as
    /// after a pause tried again. The node then takes this one on, and only then is it
    /// recorded. When the node could not let go of the revision before, the error says so,
    /// and the entry stays paused at it: a pause, a removal or keeping it again finishes that.
    /// When the node cannot take this one on, or it cannot be recorded (the node then lets go
    /// of it again), the error says why, and the entry stays as it was, or paused at the
    /// revision before when it was held at another; what the node could not let go of then a
    /// pause or a removal of the entry lets go of.
    ///
    /// Not held, in a library of [`MAX_KEPT`] videos: [`LibraryError::Full`]
    /// ([`Library::has_room_for`] tells first). Named by the command line:
    /// [`LibraryError::Pinned`] ([`Library::pinned`] tells first). Whose files are not all in
    /// the store: [`LibraryError::Invalid`] naming `package`. None of these changes anything.
    pub async fn keep_published(
        &self,
        daemon: &Daemon,
        manifest: &Verified<Manifest>,
    ) -> Result<(), LibraryError> {
        let (a, root) = (manifest.a_tag(), manifest.root_hex());
        let _ops = self.ops.lock().await;
        self.lock().changeable(&a)?;
        // The store is read off the runtime.
        let store = daemon.store().clone();
        let at = root.clone();
        let size = tokio::task::spawn_blocking(move || {
            let (files, size) = keep::kept_files(&store, &at, None)?;
            files.iter().all(|f| store.has(f)).then_some(size)
        })
        .await
        .map_err(|e| LibraryError::Io(io::Error::other(e)))?
        .ok_or(LibraryError::Invalid("package"))?;
        let before = {
            let inner = self.lock();
            let before = inner.kept.get(&a).cloned();
            if before.is_none() && inner.kept.videos().len() >= MAX_KEPT {
                return Err(LibraryError::Full);
            }
            before
        };
        let moved = before.as_ref().filter(|old| old.root != root);
        // Kept for `published` at another revision: that one is recorded published before it
        // leaves `kept.json`, as a removal records it; off the runtime.
        if let Some(old) = moved.filter(|old| !old.files_deletable()) {
            let (path, store, old) = (
                self.published_path.clone(),
                daemon.store().clone(),
                old.clone(),
            );
            tokio::task::spawn_blocking(move || {
                publish_at(&path, |p| match entry_files(&store, &old) {
                    Some(files) => p.adding(&old.a, files),
                    None => p.adding_unknown(&old.a, &old.root),
                })
            })
            .await
            .map_err(io::Error::other)??;
        }
        // Held at another revision: that one stops, recorded first.
        if moved.is_some_and(|old| !old.paused) {
            let was = daemon.state().get(&a).cloned();
            self.commit_off(|k| {
                if let Some(v) = k.get_mut(&a) {
                    v.paused = true;
                }
            })
            .await?;
            let mut inner = self.lock();
            if let Some(s) = was {
                inner.paused_in.insert(a.clone(), s);
            }
            inner.renew(&a);
        }
        if let Some(old) = moved {
            // Paused at it already: only what an earlier release left there, as a pause tried
            // again; a watch of the video begun since is a life of its own, and plays on.
            let left = if old.paused {
                self.lock().unreleased.get(&a).cloned()
            } else {
                Some(old.root.clone())
            };
            if let Some(left) = left {
                let released = if old.paused {
                    daemon.release_leftovers(&a, &left).await
                } else {
                    daemon.release(&a, &left).await
                };
                if let Err(e) = released {
                    self.lock().unreleased.insert(a.clone(), left);
                    return Err(e.into());
                }
            }
            self.lock().unreleased.remove(&a);
        }
        let started = daemon.seed(&a, &root, None).await?;
        let now = unix_now();
        let entry = KeptVideo {
            a: a.clone(),
            root: root.clone(),
            title: manifest.title.clone(),
            size,
            kept_at: before.as_ref().map_or(now, |b| b.kept_at),
            last_watched: now,
            renditions: None,
            partial: false,
            // `insert` keeps the reasons it had beside this one.
            reasons: Reasons::of(Reason::Published),
            paused: false,
        };
        let recorded = self.commit_off(|k| k.insert(entry)).await;
        if recorded.is_ok() {
            let mut inner = self.lock();
            inner.paused_in.remove(&a);
            inner.unreleased.remove(&a);
            inner.renew(&a);
        }
        if let Err(e) = recorded {
            if started && daemon.release(&a, &root).await.is_err() {
                if before.is_some() {
                    // Recorded at this revision still, or paused at the one before: a pause
                    // or a removal of the entry finishes letting go of this one.
                    self.lock().unreleased.insert(a.clone(), root.clone());
                } else {
                    crate::status!(
                        "nutflixd: publish: the node has not let go of all of a video it could not record yet"
                    );
                }
            }
            return Err(e.into());
        }
        Ok(())
    }

    /// Change the list and save it. When it cannot be saved nothing changed: an error. Saved
    /// but perhaps not for good (its directory could not be synced, [`keep::renamed`]), the
    /// change stands: the file holds it.
    fn commit(&self, inner: &mut Inner, change: impl FnOnce(&mut Kept)) -> io::Result<()> {
        #[cfg(test)]
        match inner.fail_commit_after {
            Some(0) => {
                inner.fail_commit_after = None;
                return Err(io::Error::other("a write made to fail"));
            }
            Some(n) => inner.fail_commit_after = Some(n - 1),
            None => {}
        }
        let before = inner.kept.clone();
        change(&mut inner.kept);
        match inner.kept.save(&self.path) {
            Ok(()) => Ok(()),
            Err(e) if keep::renamed(&e) => {
                crate::status!("nutflixd: kept.json: {e}");
                Ok(())
            }
            Err(e) => {
                inner.kept = before;
                Err(e)
            }
        }
    }

    /// [`Library::commit`], for a change that holds the change lock (`ops`), which every change
    /// of the list holds: the list is changed in a copy, written off the runtime with no lock a
    /// list or a lookup takes held, and then it is the list. Until then a list shows it as it
    /// was. When it cannot be saved nothing changed: an error.
    async fn commit_off(&self, change: impl FnOnce(&mut Kept)) -> io::Result<()> {
        let mut next = self.lock().kept.clone();
        change(&mut next);
        let path = self.path.clone();
        let (next, saved) = tokio::task::spawn_blocking(move || {
            let saved = next.save(&path);
            (next, saved)
        })
        .await
        .map_err(io::Error::other)?;
        match saved {
            Ok(()) => {}
            Err(e) if keep::renamed(&e) => crate::status!("nutflixd: kept.json: {e}"),
            Err(e) => return Err(e),
        }
        self.lock().kept = next;
        Ok(())
    }

    /// Take back out of `store` the files a publish copied in that the store did not hold
    /// before (`added`), when it went no further: each but those a video the library keeps
    /// names, or a revision in `held` (the roots the node holds now, [`Daemon::held_roots`]),
    /// whatever their state. The import found each of them missing, but another fetch may
    /// have stored one since, and a video that counts on it then keeps it. Its hash list,
    /// and every file that names, counts for such a video. When the hash list of one of them
    /// is not in the store yet, nothing is taken out: what it will name is not known. Nothing
    /// is taken out either while what this node published is not all known
    /// ([`published_files`]: the record cannot be read, or a video it published has a hash
    /// list that cannot be read here), as no removal deletes anything then. Under the change
    /// lock, and off the runtime; the record is read from disk.
    pub async fn forget_added(&self, store: FsStore, held: BTreeSet<String>, added: Vec<String>) {
        if added.is_empty() {
            return;
        }
        let _ops = self.ops.lock().await;
        let list = self.lock().kept.clone();
        let mut roots: BTreeSet<String> = list.videos().iter().map(|v| v.root.clone()).collect();
        roots.extend(held);
        let path = self.published_path.clone();
        let done = tokio::task::spawn_blocking(move || {
            if Published::load(&path)
                .and_then(|p| p.files(&list, &store))
                .is_err()
            {
                return false;
            }
            let mut named = BTreeSet::new();
            for root in &roots {
                let Some(files) = named_by(&store, root) else {
                    return false;
                };
                named.extend(files);
            }
            for sha in added.iter().filter(|sha| !named.contains(*sha)) {
                let _ = store.remove(sha);
            }
            true
        })
        .await;
        if !matches!(done, Ok(true)) {
            crate::status!(
                "nutflixd: publish: the files it copied stay: what a video the node keeps or published names is not all known"
            );
        }
    }

    /// Add the video `a` for the reason `downloaded` (NFX-18 §2.2): fetch it whole, in every
    /// rendition, and seed it ([`Daemon::add`]). Before any segment is fetched, what it takes
    /// once whole is checked against what the cap leaves (the cap less what every kept video
    /// takes once whole, paused ones included): more is [`LibraryError::OverCap`], and nothing
    /// is evicted for it. It is recorded paused once it fits, before the node takes it on (not
    /// recorded, it is not taken on, and the error says why), and recorded resumed once the
    /// node has. When it cannot be recorded resumed, the node lets go of it again, the error
    /// says why, and it stays in the library paused: a resume starts it, a removal takes it
    /// out, and what the node could not let go of yet a pause or a removal lets go of. When the
    /// node takes nothing on after all (a release or shutdown came first), the record goes
    /// again, or stays paused when it cannot. A video in the library already gains the reason
    /// (at the revision it is kept at, paused or not), and one that has it already is
    /// [`LibraryError::Conflict`]. A library of [`MAX_KEPT`] videos is [`LibraryError::Full`],
    /// and a video the command line names [`LibraryError::Pinned`]. `timeout` bounds the node's
    /// work for it ([`ADD_WAIT`]), and the wait for the node to let go of one it could not
    /// record resumed too: what is left of that then goes on in the node's own
    /// task. What the video is now, as [`Library::list`] would show it, its held bytes counted.
    pub async fn add(
        &self,
        daemon: &Daemon,
        a: &str,
        timeout: Duration,
    ) -> Result<Listed, LibraryError> {
        parse_a_tag(a).map_err(|_| LibraryError::Invalid("a"))?;
        let _ops = self.ops.lock().await;
        {
            let mut inner = self.lock();
            inner.changeable(a)?;
            if let Some(v) = inner.kept.get(a) {
                if v.reasons.contains(&Reason::Downloaded) {
                    return Err(LibraryError::Conflict("added already"));
                }
                self.commit(&mut inner, |k| {
                    if let Some(v) = k.get_mut(a) {
                        v.reasons.insert(Reason::Downloaded);
                    }
                })?;
                drop(inner);
                return Ok(self.listed_counted(daemon, a));
            }
            if inner.kept.videos().len() >= MAX_KEPT {
                return Err(LibraryError::Full);
            }
        }
        let mut refusal = None;
        // Whether the admission recorded it paused.
        let mut recorded = false;
        let deadline = tokio::time::Instant::now() + timeout;
        let added = daemon
            .add(a, timeout, |manifest, size| {
                let mut inner = self.lock();
                let room = room(&inner.kept, inner.cap);
                if u128::from(size) > room {
                    refusal = Some(LibraryError::OverCap {
                        size,
                        room: u64::try_from(room).unwrap_or(u64::MAX),
                    });
                    return false;
                }
                // Recorded paused before the node takes it on: whatever comes of what follows,
                // the library holds a record of it that a pause, a resume and a removal act on,
                // and that the next start does not start. Not recorded, it is not taken on.
                let now = unix_now();
                let entry = KeptVideo {
                    a: a.to_owned(),
                    root: manifest.root_hex(),
                    title: manifest.title.clone(),
                    size,
                    kept_at: now,
                    last_watched: now,
                    renditions: None,
                    partial: false,
                    reasons: Reasons::of(Reason::Downloaded),
                    paused: true,
                };
                if let Err(e) = self.commit(&mut inner, |k| k.insert(entry)) {
                    refusal = Some(LibraryError::Io(e));
                    return false;
                }
                inner.renew(a);
                recorded = true;
                true
            })
            .await;
        let added = match added {
            Ok(added) => added,
            Err(StartError::Refused) => {
                return Err(refusal.unwrap_or(LibraryError::Conflict("refused")));
            }
            Err(e) => {
                // Recorded paused, and then the node took nothing on (a release or shutdown came
                // first): the record goes. When it cannot, it stays paused, and nothing runs.
                if recorded {
                    let mut inner = self.lock();
                    let removed = self.commit(&mut inner, |k| {
                        k.remove(a);
                    });
                    match removed {
                        Ok(()) => inner.forget(a),
                        Err(w) => crate::status!("nutflixd: add: kept.json: {w}"),
                    }
                }
                return Err(e.into());
            }
        };
        let root = added.manifest.root_hex();
        // Its hash list and playlists are here: what it holds is counted at once.
        let held = count(daemon.store(), &root, None);
        let resumed = {
            let mut inner = self.lock();
            let resumed = self.commit(&mut inner, |k| {
                if let Some(v) = k.get_mut(a) {
                    v.paused = false;
                }
            });
            if resumed.is_ok() {
                inner.counted(a, held);
            }
            resumed
        };
        if let Err(e) = resumed {
            // Recorded paused, not resumed: nothing of it runs, and it stays in the library,
            // paused. Waited for until the add's deadline at most (a change waits for this one
            // meanwhile); the node's own task finishes the release after that, and what it could
            // not let go of a pause or a removal lets go of. The release error names the address,
            // which is not logged (its video id may hold a key).
            let released = tokio::time::timeout_at(deadline, daemon.release(a, &root)).await;
            if !matches!(released, Ok(Ok(()))) {
                self.lock().unreleased.insert(a.to_owned(), root.clone());
                crate::status!(
                    "nutflixd: add: the node has not let go of all of a video it could not record resumed yet"
                );
            }
            // What a list counted while the node fetched it goes: the next list counts again.
            self.lock().renew(a);
            return Err(e.into());
        }
        let inner = self.lock();
        Ok(self.listed_now(daemon, &inner, a))
    }

    /// Pause the video `a`: recorded first, then the node lets go of it ([`Daemon::release`]):
    /// from then on it is neither fetched, announced nor seeded, and the node's origin and
    /// browser swarms serve it no more. Its iroh-blobs tags are dropped, and what they held
    /// leaves the blob store at its next garbage collection: until then a peer that already
    /// knows a blob's hash may still fetch it over iroh. Its files stay in the store. It stays
    /// paused across a restart. When the node could not let go of all of it (its iroh-blobs
    /// tags), the error says so, and it stays recorded paused: pausing it again finishes that
    /// release, and only that ([`Daemon::release_leftovers`]): a watch of it begun since plays
    /// on, at the revision it plays. Paused already, with nothing left to let go of:
    /// [`LibraryError::Conflict`], and the node is not asked (a watch of it since plays on).
    /// Not in the library: [`LibraryError::NotFound`]; named by the command line:
    /// [`LibraryError::Pinned`].
    ///
    /// A pause is by address, but the origin and the blob store serve by revision (the hash
    /// list's root). While another video the node holds has the same root (another address,
    /// or one the command line names), the origin goes on serving that root and its tags stay,
    /// so its media stays fetchable after a pause that succeeded, past any garbage collection,
    /// until that video is let go of too ([`Daemon::release`]). Only `a`'s own fetch, beacons
    /// and browser swarms stop.
    ///
    /// A pause lets go of the revision the library keeps, and so of a watch of that revision.
    /// A watch already under way of another revision of the same address (a player that
    /// resumed an older one) is a hold of its own: it plays on, and the node goes on serving
    /// that revision to it, until it ends. So does a watch begun after the pause. `Ok(())`
    /// means the library's revision is let go of, not that nothing of `a` is served.
    ///
    /// What is left to let go of is known while the library is open, over a node started again
    /// too. A release cut short before the library was opened left tags at most: after a start
    /// the node neither announces a paused video nor serves it through its origin, but the
    /// blobs those tags hold stay in the blob store, where a peer that knows their hashes may
    /// fetch them, until a removal lets go of it again.
    pub async fn pause(&self, daemon: &Daemon, a: &str) -> Result<(), LibraryError> {
        parse_a_tag(a).map_err(|_| LibraryError::Invalid("a"))?;
        let _ops = self.ops.lock().await;
        let (root, renditions, left) = {
            let mut inner = self.lock();
            let v = inner.kept.get(a).ok_or(LibraryError::NotFound)?;
            let (root, renditions, paused) = (v.root.clone(), v.renditions.clone(), v.paused);
            inner.changeable(a)?;
            // Paused already: what an earlier release left is all there is to do.
            let left = if paused {
                let left = inner.unreleased.get(a).cloned();
                Some(left.ok_or(LibraryError::Conflict("paused already"))?)
            } else {
                self.commit(&mut inner, |k| {
                    if let Some(v) = k.get_mut(a) {
                        v.paused = true;
                    }
                })?;
                if let Some(s) = daemon.state().get(a) {
                    inner.paused_in.insert(a.to_owned(), s.clone());
                }
                inner.renew(a);
                None
            };
            (root, renditions, left)
        };
        // A retry never releases the video as it runs now: a watch of it admitted since the
        // release that failed is a life of its own, which only its own release ends.
        let released = match &left {
            Some(left) => daemon.release_leftovers(a, left).await,
            None => daemon.release(a, &root).await,
        };
        if let Err(e) = released {
            let root = left.unwrap_or(root);
            self.lock().unreleased.insert(a.to_owned(), root);
            return Err(e.into());
        }
        self.lock().unreleased.remove(a);
        // Counted once: nothing of it changes while it is paused. A list that began to count
        // it while the node let go of it may have seen less: its count is dropped.
        let held = count(daemon.store(), &root, renditions.as_deref());
        self.lock().counted(a, held);
        Ok(())
    }

    /// Resume the video `a`: the node keeps it again at the revision kept ([`Daemon::seed`]),
    /// seeded at once when it is whole, fetched first when not; then it is recorded resumed.
    /// When the node cannot start it, or it cannot be recorded (the node then lets go of it
    /// again), it stays paused, and the error says why. Not in the library:
    /// [`LibraryError::NotFound`]; not paused: [`LibraryError::Conflict`]; named by the command
    /// line: [`LibraryError::Pinned`].
    pub async fn resume(&self, daemon: &Daemon, a: &str) -> Result<(), LibraryError> {
        parse_a_tag(a).map_err(|_| LibraryError::Invalid("a"))?;
        let _ops = self.ops.lock().await;
        let (root, renditions, partial) = {
            let inner = self.lock();
            let v = inner.kept.get(a).ok_or(LibraryError::NotFound)?;
            inner.changeable(a)?;
            if !v.paused {
                return Err(LibraryError::Conflict("not paused"));
            }
            (v.root.clone(), v.renditions.clone(), v.partial)
        };
        // An entry kept in part is never started (NFX-18 §2.4), paused or not.
        let started = if partial {
            false
        } else {
            daemon.seed(a, &root, renditions.as_deref()).await?
        };
        let recorded = {
            let mut inner = self.lock();
            let recorded = self.commit(&mut inner, |k| {
                if let Some(v) = k.get_mut(a) {
                    v.paused = false;
                }
            });
            if recorded.is_ok() {
                inner.paused_in.remove(a);
                inner.unreleased.remove(a);
                inner.renew(a);
            }
            recorded
        };
        if let Err(e) = recorded {
            if started && daemon.release(a, &root).await.is_err() {
                self.lock().unreleased.insert(a.to_owned(), root.clone());
            }
            // The node may have fetched more of it meanwhile: the count its pause took goes,
            // and the next list counts again.
            self.lock().renew(a);
            return Err(e.into());
        }
        Ok(())
    }

    /// Remove the video `a` from the library: it is recorded paused, the node lets go of it
    /// ([`Daemon::release`]), then, with `delete_files`, its files are deleted but those another
    /// kept video or a video the node holds uses, and those the record of what this node
    /// published names ([`Daemon::delete_files`]), and last it leaves `kept.json`. The bytes
    /// deleted, as the deletion measured them; 0 when the files stay. With `delete_files`, a
    /// video this node published (recorded, or with the reason `published`) is
    /// [`LibraryError::Denied`], and nothing changes. Not in the library:
    /// [`LibraryError::NotFound`]; named by the command line: [`LibraryError::Pinned`], and
    /// nothing changes either.
    ///
    /// A video kept for the reason `published` is recorded published first
    /// ([`Library::record_published`]: its address, and the files its hash list names), before
    /// anything else changes: its files stay protected once it has left `kept.json`, and when
    /// that record cannot be written the error says so and the entry stays as it was. When its
    /// hash list cannot be read (it is gone, or damaged), which files are its is not known: its
    /// root is recorded with its files marked unknown, and from then on no file is deleted, by
    /// a removal here or by a viewer, until that hash list can be read again
    /// ([`published_files`]).
    ///
    /// With `delete_files`, the record is read from disk before anything changes, since a
    /// viewer may have added to it. When it cannot be read, or the files of a video this node
    /// published are not known (it marks them so, or a video kept for `published` has a hash
    /// list that cannot be read), the error says so ([`LibraryError::Io`]) and nothing
    /// changes ([`published_files`]).
    ///
    /// Until it has left `kept.json` it can be removed again to finish what failed, and it
    /// stays paused meanwhile, so that a removal cut short never starts it again at the next
    /// start (a pause finishes a release that failed, too).
    pub async fn remove(
        &self,
        daemon: &Daemon,
        a: &str,
        delete_files: bool,
    ) -> Result<u64, LibraryError> {
        parse_a_tag(a).map_err(|_| LibraryError::Invalid("a"))?;
        let _ops = self.ops.lock().await;
        let v = {
            let inner = self.lock();
            let v = inner.kept.get(a).cloned().ok_or(LibraryError::NotFound)?;
            inner.changeable(a)?;
            v
        };
        let spare = if delete_files {
            if !v.files_deletable() {
                return Err(LibraryError::Denied);
            }
            // Read now, before anything changes: a viewer may have added to it.
            let published = Published::load(&self.published_path)?;
            if published.videos.contains_key(a) {
                return Err(LibraryError::Denied);
            }
            let list = self.lock().kept.clone();
            published.files(&list, daemon.store())?
        } else {
            if !v.files_deletable() {
                // The reason leaves with the entry; the record of what was published stays.
                // With its hash list unreadable, its root alone, its files marked unknown.
                let store = daemon.store();
                self.publish(|p| match entry_files(store, &v) {
                    Some(files) => p.adding(a, files),
                    None => p.adding_unknown(a, &v.root),
                })?;
            }
            BTreeSet::new()
        };
        {
            let mut inner = self.lock();
            if !v.paused {
                self.commit(&mut inner, |k| {
                    if let Some(v) = k.get_mut(a) {
                        v.paused = true;
                    }
                })?;
                if let Some(s) = daemon.state().get(a) {
                    inner.paused_in.insert(a.to_owned(), s.clone());
                }
            }
            inner.renew(a);
        }
        if let Err(e) = daemon.release(a, &v.root).await {
            self.lock().unreleased.insert(a.to_owned(), v.root.clone());
            return Err(e.into());
        }
        self.lock().unreleased.remove(a);
        let mut deleted = 0;
        if delete_files {
            let others: Vec<String> = self
                .lock()
                .kept
                .videos()
                .iter()
                .filter(|o| o.a != a)
                .map(|o| o.root.clone())
                .collect();
            let others: Vec<&str> = others.iter().map(String::as_str).collect();
            let gone = daemon.delete_files(&v.root, &others, &spare).await;
            // Its files changed, whatever came of it: what a list counted meanwhile is stale.
            self.lock().renew(a);
            deleted = gone?.bytes;
        }
        let mut inner = self.lock();
        self.commit(&mut inner, |k| {
            k.remove(a);
        })?;
        inner.forget(a);
        Ok(deleted)
    }

    /// Record that this node published the video `a`, whose hash list and the files it names
    /// are `files` (from the package, so that it can be recorded before they are copied into
    /// the store): from then on a removal never deletes them, nor `a`'s files whatever its
    /// revision ([`Library::remove`]). Added to the record as it is on disk now, so what a
    /// viewer added since the library was opened stays; nothing takes anything out of it.
    /// Written to [`PUBLISHED_FILE`] before this returns; when the record cannot be read or
    /// written, nothing changed ([`LibraryError::Io`]). An address or a file name (64
    /// lowercase hex) refused: [`LibraryError::Invalid`] naming `a` or `files`.
    pub async fn record_published(
        &self,
        a: &str,
        files: impl IntoIterator<Item = String>,
    ) -> Result<(), LibraryError> {
        parse_a_tag(a).map_err(|_| LibraryError::Invalid("a"))?;
        let files: BTreeSet<String> = files.into_iter().collect();
        if files.is_empty() || !files.iter().all(|f| is_sha256_name(f)) {
            return Err(LibraryError::Invalid("files"));
        }
        // Every change of the record here holds the change lock: none comes between its read
        // and its write.
        let _ops = self.ops.lock().await;
        // Read and written off the runtime, with no lock a list or a lookup takes held.
        let (path, a) = (self.published_path.clone(), a.to_owned());
        tokio::task::spawn_blocking(move || publish_at(&path, |p| p.adding(&a, files)))
            .await
            .map_err(io::Error::other)?
            .map_err(LibraryError::Io)
    }

    /// Add to the record of what was published, under the change lock its caller holds
    /// ([`publish_at`] on [`PUBLISHED_FILE`]).
    fn publish(&self, change: impl FnOnce(&Published) -> Option<Published>) -> io::Result<()> {
        publish_at(&self.published_path, change)
    }

    /// A snapshot of the library, newest first ([`Listed::key`]), with what the videos hold and
    /// take, and the cap.
    ///
    /// What a video holds is counted from the store (its hash list read, each other file looked
    /// for by name) only: the first time it is listed (once per video after a start); again at
    /// most every [`HELD_REFRESH`] while it is neither whole nor paused (its fetch moves on);
    /// never again once it is whole (nothing more arrives); once when it is paused (nothing
    /// changes then); and afresh after an add, a resume or a deletion of its files. A removal
    /// forgets it. So a list costs no walk of the store, and a fetch shows progress within
    /// seconds. A count is taken outside the library's lock, and recorded only if no change
    /// (an add, a pause, a resume, a removal) came in between: what that change left stands. A
    /// whole video whose files the node repairs (one found corrupt is fetched again) still
    /// shows whole meanwhile.
    pub fn list(&self, daemon: &Daemon) -> Listing {
        let now = Instant::now();
        // Counted outside the lock: a count reads the store.
        let counted: Vec<(Due, u64)> = self
            .due(now)
            .into_iter()
            .map(|d| {
                let bytes = count(daemon.store(), &d.root, d.renditions.as_deref());
                (d, bytes)
            })
            .collect();
        self.record(counted, now);
        let states = daemon.state();
        let inner = self.lock();
        let mut videos: Vec<Listed> = inner
            .kept
            .videos()
            .iter()
            .map(|v| self.listed(daemon, &inner, &states, v))
            .collect();
        videos.sort_by(|x, y| y.key().cmp(&x.key()));
        Listing {
            held_bytes: videos.iter().map(|v| v.held).fold(0, u64::saturating_add),
            kept_bytes: u64::try_from(inner.kept.total()).unwrap_or(u64::MAX),
            cap: inner.cap,
            videos,
        }
    }

    /// The videos whose count of held bytes is due at `now` ([`Library::list`]), each with the
    /// lifecycle it is in.
    fn due(&self, now: Instant) -> Vec<Due> {
        let inner = self.lock();
        inner
            .kept
            .videos()
            .iter()
            .filter(|v| match inner.held.get(&v.a) {
                None => true,
                Some(h) => {
                    !v.paused
                        && !(v.size > 0 && h.bytes >= v.size)
                        && now.duration_since(h.at) >= HELD_REFRESH
                }
            })
            .map(|v| Due {
                a: v.a.clone(),
                root: v.root.clone(),
                renditions: v.renditions.clone(),
                epoch: inner.epochs.get(&v.a).copied(),
            })
            .collect()
    }

    /// Record what was counted at `at` of each video still in the library and in the lifecycle
    /// it was in when it was found due: a count from an earlier one (taken before a pause, a
    /// resume, a removal or an add) is dropped.
    fn record(&self, counted: Vec<(Due, u64)>, at: Instant) {
        let mut inner = self.lock();
        for (d, bytes) in counted {
            if inner.kept.contains(&d.a) && inner.epochs.get(&d.a).copied() == d.epoch {
                inner.held.insert(d.a, Held { bytes, at });
            }
        }
    }

    /// `a` as [`Library::list`] would show it now, its held bytes counted first when no count
    /// of them is held.
    fn listed_counted(&self, daemon: &Daemon, a: &str) -> Listed {
        let now = Instant::now();
        let due: Vec<Due> = {
            let inner = self.lock();
            inner
                .kept
                .get(a)
                .filter(|_| !inner.held.contains_key(a))
                .map(|v| Due {
                    a: v.a.clone(),
                    root: v.root.clone(),
                    renditions: v.renditions.clone(),
                    epoch: inner.epochs.get(a).copied(),
                })
                .into_iter()
                .collect()
        };
        let counted = due
            .into_iter()
            .map(|d| {
                let bytes = count(daemon.store(), &d.root, d.renditions.as_deref());
                (d, bytes)
            })
            .collect();
        self.record(counted, now);
        let inner = self.lock();
        self.listed_now(daemon, &inner, a)
    }

    /// `a` as [`Library::list`] would show it now; its count of held bytes as it stands.
    fn listed_now(&self, daemon: &Daemon, inner: &Inner, a: &str) -> Listed {
        let states = daemon.state();
        let v = inner.kept.get(a);
        v.map_or_else(
            || Listed {
                a: a.to_owned(),
                title: String::new(),
                state: states.get(a).cloned(),
                paused: false,
                reasons: Vec::new(),
                size: 0,
                held: 0,
                received: 0,
                seeders: 0,
                added_at: 0,
            },
            |v| self.listed(daemon, inner, &states, v),
        )
    }

    fn listed(
        &self,
        daemon: &Daemon,
        inner: &Inner,
        states: &BTreeMap<String, VideoState>,
        v: &KeptVideo,
    ) -> Listed {
        let held = inner.held.get(&v.a).map_or(0, |h| h.bytes);
        let whole = v.size > 0 && held >= v.size;
        let state = if v.paused {
            Some(inner.paused_in.get(&v.a).cloned().unwrap_or(if whole {
                VideoState::Seeding
            } else {
                VideoState::Fetching
            }))
        } else {
            states.get(&v.a).cloned()
        };
        Listed {
            a: v.a.clone(),
            title: bounded(&v.title),
            state,
            paused: v.paused,
            reasons: v.reasons.iter().cloned().collect(),
            size: v.size,
            held: held.min(v.size),
            received: daemon
                .node()
                .transfers()
                .peers(&v.root)
                .iter()
                .map(|p| p.bytes)
                .fold(0, u64::saturating_add),
            seeders: daemon.sources(&v.a).len(),
            added_at: v.kept_at,
        }
    }

    /// The current videos of the creator `npub` on the network `namespace` (`nfx:testnet:1`),
    /// verified and not withdrawn by a deletion, newest first (by `published_at`, then address),
    /// [`LOOKUP_PAGE`] a page: after the video `cursor` names (a page's [`LookupPage::next`]), or
    /// from the newest. At most [`MAX_LOOKUP`] are read, through the bounded reader
    /// ([`nfx_node::nostr::Relays::manifests_at_most`]); when the relays have more, every page
    /// says so ([`LookupPage::incomplete`]). Asking tells the node's relays which
    /// creator its user asked about. A refused value is [`LibraryError::Invalid`] naming its
    /// parameter; relays that cannot be asked, [`LibraryError::Unavailable`].
    ///
    /// Only an npub is taken (control.md §4.6): hex is refused, as a pasted secret key would
    /// pass for a public key and go out to relays as a filter, and an nsec is refused as one.
    pub async fn lookup(
        &self,
        daemon: &Daemon,
        npub: &str,
        namespace: &str,
        cursor: Option<&str>,
        timeout: Duration,
    ) -> Result<LookupPage, LibraryError> {
        let author = creator_of(npub).ok_or(LibraryError::Invalid("npub"))?;
        let namespace =
            Namespace::parse(namespace).map_err(|_| LibraryError::Invalid("namespace"))?;
        let after = cursor
            .map(|c| parse_cursor(c).ok_or(LibraryError::Invalid("cursor")))
            .transpose()?;
        let query = ManifestQuery {
            namespace,
            authors: vec![author],
            videos: vec![],
        };
        let read = daemon
            .relays()
            .manifests_at_most(&query, timeout, MAX_LOOKUP)
            .await
            .map_err(|e| LibraryError::Unavailable(e.to_string()))?;
        let mut found: Vec<(u64, String, String)> = read
            .manifests
            .iter()
            .map(|m| (m.published_at, m.a_tag(), bounded(&m.title)))
            .collect();
        found.sort_by(|x, y| (y.0, &y.1).cmp(&(x.0, &x.1)));
        let start = after.map_or(0, |(at, a)| {
            found
                .iter()
                .position(|(p, fa, _)| (*p, fa.as_str()) < (at, a.as_str()))
                .unwrap_or(found.len())
        });
        let end = found.len().min(start + LOOKUP_PAGE);
        let page = &found[start..end];
        let next = (end < found.len())
            .then(|| page.last().map(|(p, a, _)| cursor_of(*p, a)))
            .flatten();
        let inner = self.lock();
        Ok(LookupPage {
            videos: page
                .iter()
                .map(|(published_at, a, title)| Found {
                    a: a.clone(),
                    title: title.clone(),
                    published_at: *published_at,
                    held: inner.kept.contains(a),
                })
                .collect(),
            next,
            incomplete: read.incomplete,
        })
    }
}

/// The files the hash list `root` names, the hash list included, when it is in `store`: all
/// of them, in every rendition, whatever the store holds of them yet.
fn named_by(store: &FsStore, root: &str) -> Option<BTreeSet<String>> {
    let bytes = store.get(root).ok()?;
    let list: nfx_proto::hashlist::HashList = serde_json::from_slice(&bytes).ok()?;
    Some(
        list.files
            .into_iter()
            .map(|f| f.sha256)
            .chain([root.to_owned()])
            .collect(),
    )
}

/// What the cap leaves once every kept video is whole, exactly.
fn room(kept: &Kept, cap: u64) -> u128 {
    u128::from(cap).saturating_sub(kept.total())
}

/// What the video `root` holds in `store` in `renditions`: 0 while its hash list is not here.
/// When which files those renditions have cannot be read (a playlist gone: a deletion cut
/// short), every file the hash list names that is here counts ([`keep::stored_bytes`]), so the
/// files left are never shown as none. (A video kept in some renditions may then count a file
/// of another; [`Library::list`] shows no more than its size.)
fn count(store: &FsStore, root: &str, renditions: Option<&[String]>) -> u64 {
    keep::held_bytes(store, root, renditions)
        .map(|(held, _)| held)
        .or_else(|| keep::stored_bytes(store, root))
        .unwrap_or(0)
}

/// A title as the library shows it: at most [`MAX_TITLE`] characters.
fn bounded(title: &str) -> String {
    title.chars().take(MAX_TITLE).collect()
}

/// The key (64 lowercase hex) of the creator `npub` names: `npub1` and 58 characters of the
/// bech32 alphabet, lowercase, with a valid checksum. Anything else, an nsec or hex included,
/// is `None`.
fn creator_of(npub: &str) -> Option<String> {
    const BECH32: &[u8] = b"qpzry9x8gf2tvdw0s3jn54khce6mua7l";
    let body = npub.strip_prefix("npub1")?;
    if body.len() != 58 || !body.bytes().all(|b| BECH32.contains(&b)) {
        return None;
    }
    PublicKey::from_bech32(npub).ok().map(|key| key.to_hex())
}

/// A lookup cursor: the `published_at` and address of the last video of a page.
fn cursor_of(published_at: u64, a: &str) -> String {
    format!("{published_at}:{a}")
}

/// What [`cursor_of`] made, or `None` for anything else.
fn parse_cursor(cursor: &str) -> Option<(u64, String)> {
    let (at, a) = cursor.split_once(':')?;
    if at.is_empty() || !at.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    parse_a_tag(a).ok()?;
    Some((at.parse().ok()?, a.to_owned()))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use std::fs;

    use nfx_proto::hashlist::{FileEntry, HashList, Rendition, Role};
    use nostr_sdk::prelude::{Keys, ToBech32 as _};

    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let d =
            std::env::temp_dir().join(format!("nutflixd-library-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn address(creator: &str, id: &str) -> String {
        format!("38504:{creator}:nfx:testnet:1:{id}")
    }

    /// A node with no key, no relay and no video, its store in `dir`: what a change is asked of.
    async fn node(dir: &std::path::Path) -> Daemon {
        Daemon::start(Config {
            store: dir.join("store"),
            no_portmapper: true,
            ..Config::default()
        })
        .await
        .unwrap()
    }

    fn entry(a: &str, root: &str, size: u64, at: u64) -> KeptVideo {
        KeptVideo {
            a: a.into(),
            root: root.into(),
            title: String::new(),
            size,
            kept_at: at,
            last_watched: at,
            renditions: None,
            partial: false,
            reasons: Reasons::of(Reason::Downloaded),
            paused: false,
        }
    }

    #[test]
    fn a_cursor_is_read_back_and_anything_else_is_refused() {
        let creator = Keys::generate().public_key().to_hex();
        let a = address(&creator, "a-video-1");
        let c = cursor_of(1_795_700_000, &a);
        assert_eq!(parse_cursor(&c), Some((1_795_700_000, a.clone())));
        for bad in [
            String::new(),
            "1795700000".to_owned(),
            format!(":{a}"),
            format!("x1:{a}"),
            format!("1:{}", a.replace("38504", "1")),
            format!("{}0:{a}", u64::MAX),
        ] {
            assert_eq!(parse_cursor(&bad), None, "{bad}");
        }
    }

    /// Only an npub names a creator: its hex, its secret key in either form, a wrong checksum
    /// or capitals are refused.
    #[test]
    fn a_creator_is_named_by_an_npub_and_nothing_else() {
        let keys = Keys::generate();
        let hex = keys.public_key().to_hex();
        let npub = keys.public_key().to_bech32().unwrap();
        assert_eq!(creator_of(&npub), Some(hex.clone()));
        let mut flipped = npub.clone().into_bytes();
        let last = flipped.len() - 1;
        flipped[last] = if flipped[last] == b'q' { b'p' } else { b'q' };
        let flipped = String::from_utf8(flipped).unwrap();
        let nsec = keys.secret_key().to_bech32().unwrap();
        for bad in [
            hex,
            npub.to_uppercase(),
            flipped,
            nsec.clone(),
            nsec.replacen("nsec1", "npub1", 1),
            keys.secret_key().to_secret_hex(),
            format!("{npub}q"),
            String::new(),
        ] {
            assert_eq!(creator_of(&bad), None);
        }
    }

    /// Every error has the control socket's code, and only a refused value names a field.
    #[test]
    fn errors_map_to_the_control_socket_codes() {
        let cases = [
            (LibraryError::Invalid("a"), ErrorCode::Invalid),
            (LibraryError::NotFound, ErrorCode::NotFound),
            (LibraryError::Conflict("added already"), ErrorCode::Conflict),
            (
                LibraryError::OverCap { size: 2, room: 1 },
                ErrorCode::OverCap,
            ),
            (LibraryError::Full, ErrorCode::OverCap),
            (LibraryError::Denied, ErrorCode::Denied),
            (LibraryError::Pinned, ErrorCode::Pinned),
            (
                LibraryError::Unavailable("no relay".into()),
                ErrorCode::Unavailable,
            ),
            (
                LibraryError::Io(io::Error::other("disk")),
                ErrorCode::Internal,
            ),
            (
                LibraryError::Node(crate::Error::Config("x".into())),
                ErrorCode::Internal,
            ),
        ];
        for (e, code) in cases {
            assert_eq!(e.code(), code, "{e}");
            assert_eq!(e.field().is_some(), code == ErrorCode::Invalid);
        }
        let from = |e: StartError| LibraryError::from(e).code();
        assert_eq!(from(StartError::Address), ErrorCode::Invalid);
        assert_eq!(from(StartError::NoKey), ErrorCode::Unavailable);
        assert_eq!(from(StartError::ShuttingDown), ErrorCode::Unavailable);
        assert_eq!(from(StartError::Kept), ErrorCode::Conflict);
        assert_eq!(from(StartError::NotFound), ErrorCode::NotFound);
        assert_eq!(
            from(StartError::Unavailable("late".into())),
            ErrorCode::Unavailable
        );
        assert_eq!(from(StartError::Refused), ErrorCode::Conflict);
        assert_eq!(from(StartError::Released), ErrorCode::Unavailable);
    }

    /// A node with a key starts every video neither paused nor kept in part, bound to its
    /// revision and renditions; one the command line names stays the command line's, and a node
    /// without a key gets none.
    #[test]
    fn a_node_starts_what_the_library_keeps_but_what_is_paused() {
        let dir = tmp("configure");
        let path = dir.join("kept.json");
        let creator = Keys::generate().public_key().to_hex();
        let root = |n: u8| format!("{n:064x}");
        let (on, paused, part, named) = (
            address(&creator, "kept-on-1"),
            address(&creator, "kept-paused-1"),
            address(&creator, "kept-part-1"),
            address(&creator, "kept-named-1"),
        );
        let mut kept = Kept::default();
        kept.insert(KeptVideo {
            renditions: Some(vec!["720p".into()]),
            ..entry(&on, &root(1), 1, 1)
        });
        kept.insert(KeptVideo {
            paused: true,
            ..entry(&paused, &root(2), 1, 2)
        });
        kept.insert(KeptVideo {
            partial: true,
            ..entry(&part, &root(3), 1, 3)
        });
        kept.insert(entry(&named, &root(4), 1, 4));
        kept.insert(entry("not an address", &root(5), 1, 5));
        kept.save(&path).unwrap();

        let library = Library::open(&path, 10).unwrap();
        assert_eq!(library.cap(), 10);
        library.set_cap(20);
        assert_eq!(library.cap(), 20);
        let mut cfg = Config {
            keys: Some(Keys::generate()),
            seed: vec![named.clone()],
            ..Config::default()
        };
        library.configure(&mut cfg);
        assert_eq!(cfg.fetch, std::slice::from_ref(&on));
        assert_eq!(cfg.revisions.get(&on), Some(&root(1)));
        assert_eq!(cfg.renditions.get(&on), Some(&vec!["720p".to_owned()]));
        assert_eq!(cfg.seed, [named]);

        let mut keyless = Config::default();
        library.configure(&mut keyless);
        assert!(keyless.fetch.is_empty());

        // A file that is not a list is never taken for an empty library.
        fs::write(&path, b"{ not a list").unwrap();
        assert!(Library::open(&path, 10).is_err());
        assert!(Library::open(dir.join("absent.json"), 10).is_ok());
        let _ = fs::remove_dir_all(&dir);
    }

    /// A count a list took is recorded only for a video still in the lifecycle it was in when
    /// the list found it due: not over what a pause recorded meanwhile, and not for an entry
    /// removed and added again meanwhile. One no change touched is.
    #[test]
    fn a_count_from_an_earlier_lifecycle_is_dropped() {
        let dir = tmp("epochs");
        let path = dir.join("kept.json");
        let creator = Keys::generate().public_key().to_hex();
        let (x, y) = (
            address(&creator, "x-video-1"),
            address(&creator, "y-video-1"),
        );
        let mut kept = Kept::default();
        kept.insert(entry(&x, &"1".repeat(64), 10, 1));
        kept.insert(entry(&y, &"2".repeat(64), 10, 2));
        kept.save(&path).unwrap();
        let library = Library::open(&path, 100).unwrap();
        let now = Instant::now();
        let due = library.due(now);
        assert_eq!(due.len(), 2, "none counted yet");
        // x is paused meanwhile, and its pause records the count it took last.
        {
            let mut inner = library.lock();
            inner.renew(&x);
            inner.held.insert(x.clone(), Held { bytes: 7, at: now });
        }
        library.record(due.into_iter().map(|d| (d, 3)).collect(), now);
        {
            let inner = library.lock();
            assert_eq!(inner.held[&x].bytes, 7, "the pause's count stands");
            assert_eq!(inner.held[&y].bytes, 3, "no change touched y");
        }
        // y is removed and added again while a list counts it.
        let due: Vec<Due> = library
            .due(now + HELD_REFRESH)
            .into_iter()
            .filter(|d| d.a == y)
            .collect();
        assert_eq!(due.len(), 1, "fetching, and its count old");
        {
            let mut inner = library.lock();
            inner.forget(&y);
            inner.renew(&y);
        }
        library.record(due.into_iter().map(|d| (d, 5)).collect(), now);
        assert!(
            !library.lock().held.contains_key(&y),
            "the new entry's to count"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// What a node published is recorded beside its library and read back by the next one
    /// opened there; a record only grows, and a file that is not one keeps the library shut.
    #[tokio::test]
    async fn the_published_record_is_kept_apart_and_only_grows() {
        let dir = tmp("published");
        let path = dir.join("kept.json");
        let creator = Keys::generate().public_key().to_hex();
        let a = address(&creator, "own-video-1");
        let file = |n: u8| format!("{n:064x}");
        let library = Library::open(&path, 10).unwrap();
        for (at, files, field) in [
            ("not an address", vec![file(1)], "a"),
            (a.as_str(), vec![], "files"),
            (a.as_str(), vec!["not a sha256".to_owned()], "files"),
        ] {
            let e = library.record_published(at, files).await.unwrap_err();
            assert!(matches!(e, LibraryError::Invalid(f) if f == field), "{e}");
        }
        assert!(!dir.join(PUBLISHED_FILE).exists(), "nothing written");
        library
            .record_published(&a, [file(1), file(2)])
            .await
            .unwrap();
        library
            .record_published(&a, [file(2), file(3)])
            .await
            .unwrap();
        assert!(!path.exists(), "the library's own file is not written");

        Library::open(&path, 10).unwrap();
        let read = Published::load(&dir.join(PUBLISHED_FILE)).unwrap();
        assert_eq!(
            read.videos.get(&a),
            Some(&BTreeSet::from([file(1), file(2), file(3)]))
        );
        assert!(read.files_unknown.is_empty());
        let bad: [&[u8]; 8] = [
            b"[]",
            b"[{}]",
            b"null",
            b"{}x",
            br#"{"videos":{},"more":1}"#,
            br#"{"videos":[]}"#,
            br#"{"videos":{},"files_unknown":{}}"#,
            b"{ not json",
        ];
        for bad in bad {
            fs::write(dir.join(PUBLISHED_FILE), bad).unwrap();
            let Err(e) = Library::open(&path, 10) else {
                panic!("taken for a record");
            };
            assert!(e.to_string().contains("not a record"), "{e}");
        }
        let _ = fs::remove_dir_all(&dir);
    }

    /// A failed publish's files go back out of the store, but one a kept video names: a fetch
    /// may have stored it since the import found it missing. While the hash list of a revision
    /// the node holds is not here, nothing goes.
    #[tokio::test]
    async fn a_failed_publish_takes_out_only_what_no_kept_video_names() {
        use base64::Engine as _;
        let dir = tmp("forget");
        let store = FsStore::open(dir.join("store")).unwrap();
        let vectors: serde_json::Value =
            serde_json::from_str(include_str!("../../../spec/test-vectors/hashlist.json")).unwrap();
        let list: nfx_proto::hashlist::HashList =
            serde_json::from_value(vectors["hashlist"].clone()).unwrap();
        let root = store.put(&list.render()).unwrap();
        let mut named = Vec::new();
        for b64 in vectors["fabricated"].as_object().unwrap().values() {
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(b64.as_str().unwrap())
                .unwrap();
            named.push(store.put(&bytes).unwrap());
        }
        assert!(
            named
                .iter()
                .all(|sha| list.files.iter().any(|f| &f.sha256 == sha))
        );
        let path = dir.join("kept.json");
        let creator = Keys::generate().public_key().to_hex();
        let mut kept = Kept::default();
        kept.insert(entry(&address(&creator, "kept-1"), &root, 1, 1));
        kept.save(&path).unwrap();
        let library = Library::open(&path, 1 << 40).unwrap();

        let stray = store.put(b"a file no hash list names").unwrap();
        let added = vec![named[0].clone(), stray.clone()];
        library
            .forget_added(store.clone(), BTreeSet::new(), added)
            .await;
        assert!(store.has(&named[0]), "a kept video names it");
        assert!(!store.has(&stray));
        assert!(store.has(&root));

        // A revision the node holds whose hash list is not here yet: nothing goes.
        let stray = store.put(b"another file no hash list names").unwrap();
        let held = BTreeSet::from(["cd".repeat(32)]);
        library
            .forget_added(store.clone(), held, vec![stray.clone()])
            .await;
        assert!(store.has(&stray));
        let _ = fs::remove_dir_all(&dir);
    }

    /// A failed publish takes nothing back out while what the node published is not all known:
    /// the record marks a root's files unknown and that root's hash list is not here, or the
    /// record cannot be read. Once both are back, a file no one names goes.
    #[tokio::test]
    async fn a_failed_publish_takes_nothing_out_while_published_files_are_unknown() {
        let dir = tmp("forget-unknown");
        let store = FsStore::open(dir.join("store")).unwrap();
        let library = Library::open(dir.join("kept.json"), 1 << 40).unwrap();
        let record = dir.join(PUBLISHED_FILE);
        let own = address(&Keys::generate().public_key().to_hex(), "own-video-1");
        let segment = store.put(b"a published segment").unwrap();
        let list = list_naming("own-video-1", &[&segment]);
        let root = hex::encode(nfx_proto::sha256(&list));
        let unknown = Published {
            videos: BTreeMap::from([(own, BTreeSet::from([root.clone()]))]),
            files_unknown: BTreeSet::from([root.clone()]),
        };
        unknown.write(&record).unwrap();
        let stray = store.put(b"a file a failed publish copied").unwrap();
        let forget = || library.forget_added(store.clone(), BTreeSet::new(), vec![stray.clone()]);

        forget().await;
        assert!(
            store.has(&stray),
            "the files of a published root are not known"
        );
        assert_eq!(store.put(&list).unwrap(), root);
        fs::write(&record, b"[]").unwrap();
        forget().await;
        assert!(store.has(&stray), "the record cannot be read");

        unknown.write(&record).unwrap();
        forget().await;
        assert!(!store.has(&stray));
        let _ = fs::remove_dir_all(&dir);
    }

    /// A viewer that shares the library's directory records an entry kept for `published` as a
    /// removal here does: the files its hash list names, added to what the record holds, and
    /// read back by a library opened there. One whose hash list cannot be read here (gone, or
    /// damaged) is an error, and nothing is written: which files are its is not known. A record
    /// that is not one, or that cannot be written, is an error too, and nothing is written.
    #[test]
    fn a_viewer_records_a_published_entry_as_a_removal_does() {
        let dir = tmp("published-entry");
        let path = dir.join("kept.json");
        let store = FsStore::open(dir.join("store")).unwrap();
        let creator = Keys::generate().public_key().to_hex();
        let (a, b) = (
            address(&creator, "own-video-1"),
            address(&creator, "own-video-2"),
        );
        let segment = store.put(b"a segment").unwrap();
        let list = HashList {
            v: 1,
            video: "nfx:testnet:1:own-video-1".into(),
            files: vec![FileEntry {
                name: "s1.m4s".into(),
                role: Role::Segment,
                sha256: segment.clone(),
                size: 9,
                dur_ms: None,
            }],
            renditions: vec![],
        };
        let root = store.put(&list.render()).unwrap();
        let absent = "e".repeat(64);
        let own = |a: &str, root: &str| KeptVideo {
            reasons: Reasons::of(Reason::Published),
            ..entry(a, root, 1, 1)
        };
        record_published_entry(&path, &store, &own(&a, &root)).unwrap();
        let written = fs::read(dir.join(PUBLISHED_FILE)).unwrap();
        // Its hash list gone, or damaged: an error, and nothing is written.
        let damaged = "d".repeat(64);
        fs::write(store.dir().join(&damaged), b"not the list it names").unwrap();
        for root in [&absent, &damaged] {
            let e = record_published_entry(&path, &store, &own(&b, root)).unwrap_err();
            assert_eq!(e.kind(), io::ErrorKind::InvalidData, "{e}");
            assert_eq!(fs::read(dir.join(PUBLISHED_FILE)).unwrap(), written);
        }
        let all = BTreeSet::from([root.clone(), segment.clone()]);
        assert_eq!(
            published_files(&path, &Kept::default(), &store).unwrap(),
            all
        );
        record_published_entry(&path, &store, &own(&a, &root)).unwrap();
        assert_eq!(fs::read(dir.join(PUBLISHED_FILE)).unwrap(), written);
        assert!(!path.exists(), "the list is not written");
        Library::open(&path, 10).unwrap();
        assert_eq!(
            Published::load(&dir.join(PUBLISHED_FILE))
                .unwrap()
                .videos
                .get(&a),
            Some(&all)
        );

        // Not a record: an error, and the file stays as it was.
        fs::write(dir.join(PUBLISHED_FILE), b"[]").unwrap();
        assert!(record_published_entry(&path, &store, &own(&a, &root)).is_err());
        assert_eq!(fs::read(dir.join(PUBLISHED_FILE)).unwrap(), b"[]");
        // Its directory gone: it cannot be written, and nothing is.
        let gone = dir.join("gone").join("kept.json");
        let e = record_published_entry(&gone, &store, &own(&a, &root)).unwrap_err();
        assert!(!keep::renamed(&e), "{e}");
        assert!(!dir.join("gone").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    /// A video the command line names is the command line's: an add, a pause, a resume and a
    /// removal of it are refused and change nothing; one the library does not hold is not
    /// found, as any other. The next configure (a node with no key, here) names only what its
    /// own command line names.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_video_the_command_line_names_is_left_to_it() {
        let dir = tmp("commanded");
        let path = dir.join("kept.json");
        let daemon = node(&dir).await;
        let creator = Keys::generate().public_key().to_hex();
        let (kept_too, only_named) = (
            address(&creator, "kept-named-1"),
            address(&creator, "only-named-1"),
        );
        let mut kept = Kept::default();
        kept.insert(KeptVideo {
            paused: true,
            ..entry(&kept_too, &"1".repeat(64), 1, 1)
        });
        kept.save(&path).unwrap();
        let before = fs::read(&path).unwrap();
        let library = Library::open(&path, 10).unwrap();
        let mut cfg = Config {
            keys: Some(Keys::generate()),
            seed: vec![kept_too.clone()],
            pull: vec![only_named.clone()],
            ..Config::default()
        };
        library.configure(&mut cfg);
        assert!(cfg.fetch.is_empty());

        for a in [&kept_too, &only_named] {
            let e = library
                .add(&daemon, a, Duration::from_secs(1))
                .await
                .unwrap_err();
            assert!(matches!(e, LibraryError::Pinned), "{e}");
        }
        let refused = [
            library.pause(&daemon, &kept_too).await,
            library.resume(&daemon, &kept_too).await,
            library.remove(&daemon, &kept_too, false).await.map(|_| ()),
            library.remove(&daemon, &kept_too, true).await.map(|_| ()),
        ];
        for e in refused.into_iter().map(Result::unwrap_err) {
            assert!(matches!(e, LibraryError::Pinned), "{e}");
            assert_eq!(e.code(), ErrorCode::Pinned);
        }
        let e = library.pause(&daemon, &only_named).await.unwrap_err();
        assert!(matches!(e, LibraryError::NotFound), "{e}");
        assert_eq!(fs::read(&path).unwrap(), before, "nothing changed");

        library.configure(&mut Config::default());
        assert_eq!(library.remove(&daemon, &kept_too, false).await.unwrap(), 0);
        assert!(Kept::load(&path).unwrap().videos().is_empty());
        daemon.shutdown().await;
        let _ = fs::remove_dir_all(&dir);
    }

    /// A video kept for `published` is recorded published before it leaves the list. When that
    /// record cannot be written, a removal changes nothing. When the node stops between the
    /// record and the list (here the list cannot be written), the next library finds both, and
    /// once the entry is gone and the video added again, its files still stay.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_published_video_is_recorded_before_it_leaves_the_list() {
        let dir = tmp("published-first");
        let path = dir.join("kept.json");
        let (aside, published) = (dir.join("kept.json.aside"), dir.join(PUBLISHED_FILE));
        let daemon = node(&dir).await;
        let creator = Keys::generate().public_key().to_hex();
        let a = address(&creator, "own-video-1");
        // Its hash list in the store, naming one segment.
        let segment = daemon.store().put(b"a segment").unwrap();
        let list = HashList {
            v: 1,
            video: "nfx:testnet:1:own-video-1".into(),
            files: vec![FileEntry {
                name: "s1.m4s".into(),
                role: Role::Segment,
                sha256: segment.clone(),
                size: 9,
                dur_ms: None,
            }],
            renditions: vec![],
        };
        let root = daemon.store().put(&list.render()).unwrap();
        let mut kept = Kept::default();
        kept.insert(KeptVideo {
            reasons: Reasons::of(Reason::Published),
            ..entry(&a, &root, 1, 1)
        });
        kept.save(&path).unwrap();
        let library = Library::open(&path, 10).unwrap();

        // The record cannot be written (a directory stands where it goes).
        fs::create_dir(&published).unwrap();
        let e = library.remove(&daemon, &a, false).await.unwrap_err();
        assert!(matches!(e, LibraryError::Io(_)), "{e}");
        let v = Kept::load(&path).unwrap().get(&a).cloned().unwrap();
        assert!(!v.paused && !v.files_deletable(), "unchanged: {v:?}");
        fs::remove_dir(&published).unwrap();

        // Recorded; then the list cannot be written, as if the node stopped there.
        fs::rename(&path, &aside).unwrap();
        fs::create_dir(&path).unwrap();
        let e = library.remove(&daemon, &a, false).await.unwrap_err();
        assert!(matches!(e, LibraryError::Io(_)), "{e}");
        fs::remove_dir(&path).unwrap();
        fs::rename(&aside, &path).unwrap();
        let again = Library::open(&path, 10).unwrap();
        assert!(again.lock().kept.contains(&a), "still listed");
        assert_eq!(
            Published::load(&published).unwrap().videos.get(&a),
            Some(&BTreeSet::from([root.clone(), segment.clone()]))
        );

        // Removed, then added again, for another reason: its files stay.
        assert_eq!(again.remove(&daemon, &a, false).await.unwrap(), 0);
        let mut kept = Kept::load(&path).unwrap();
        assert!(!kept.contains(&a));
        kept.insert(entry(&a, &root, 1, 2));
        kept.save(&path).unwrap();
        let added = Library::open(&path, 10).unwrap();
        let e = added.remove(&daemon, &a, true).await.unwrap_err();
        assert!(matches!(e, LibraryError::Denied), "{e}");
        assert!(daemon.store().has(&segment) && daemon.store().has(&root));
        daemon.shutdown().await;
        let _ = fs::remove_dir_all(&dir);
    }

    /// The rendered hash list of the video `id`, naming `segments`.
    fn list_naming(id: &str, segments: &[&String]) -> Vec<u8> {
        HashList {
            v: 1,
            video: format!("nfx:testnet:1:{id}"),
            files: segments
                .iter()
                .enumerate()
                .map(|(n, sha)| FileEntry {
                    name: format!("s{n}.m4s"),
                    role: Role::Segment,
                    sha256: (*sha).clone(),
                    size: 1,
                    dur_ms: None,
                })
                .collect(),
            renditions: vec![],
        }
        .render()
    }

    /// A video kept for `published` whose hash list is gone (a segment of it still here): which
    /// files are its is not known. While it is kept, and once it is removed without its files
    /// (the record then names its root and marks its files unknown), a removal with files
    /// changes nothing and says why, and a viewer deletes nothing either ([`published_files`]).
    /// Once the hash list is back, its files are spared as any published file is, and the
    /// removal goes ahead.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_published_video_whose_files_are_not_known_stops_every_deletion() {
        let dir = tmp("published-unknown");
        let path = dir.join("kept.json");
        let daemon = node(&dir).await;
        let store = daemon.store();
        let creator = Keys::generate().public_key().to_hex();
        let (own, other) = (
            address(&creator, "own-video-1"),
            address(&creator, "other-1"),
        );
        let shared = store.put(b"a shared segment").unwrap();
        let mine = store.put(b"its own segment").unwrap();
        let own_list = list_naming("own-video-1", &[&shared]);
        let own_root = store.put(&own_list).unwrap();
        let other_root = store
            .put(&list_naming("other-1", &[&shared, &mine]))
            .unwrap();
        let mut kept = Kept::default();
        kept.insert(KeptVideo {
            reasons: Reasons::of(Reason::Published),
            ..entry(&own, &own_root, 1, 1)
        });
        kept.insert(entry(&other, &other_root, 1, 2));
        kept.save(&path).unwrap();
        let library = Library::open(&path, 10).unwrap();
        fs::remove_file(store.dir().join(&own_root)).unwrap();
        // A removal with files changes nothing, and says why.
        let refused = async || {
            let before = fs::read(&path).unwrap();
            let e = library.remove(&daemon, &other, true).await.unwrap_err();
            assert!(matches!(e, LibraryError::Io(_)), "{e}");
            assert_eq!(e.code(), ErrorCode::Internal);
            assert_eq!(fs::read(&path).unwrap(), before, "nothing changed");
            assert!([&shared, &mine, &other_root].iter().all(|f| store.has(f)));
            let e = published_files(&path, &Kept::load(&path).unwrap(), store).unwrap_err();
            assert_eq!(e.kind(), io::ErrorKind::InvalidData, "{e}");
        };

        // Still kept, its hash list gone.
        refused().await;

        // Removed without its files: its root alone, files unknown.
        assert_eq!(library.remove(&daemon, &own, false).await.unwrap(), 0);
        let record = Published::load(&dir.join(PUBLISHED_FILE)).unwrap();
        let root_alone = BTreeSet::from([own_root.clone()]);
        assert_eq!(record.videos.get(&own), Some(&root_alone));
        assert_eq!(record.files_unknown, root_alone);
        assert!(!Kept::load(&path).unwrap().contains(&own));
        refused().await;

        // Its hash list back: its files are spared, and the removal goes ahead.
        assert_eq!(store.put(&own_list).unwrap(), own_root);
        assert_eq!(
            published_files(&path, &Kept::load(&path).unwrap(), store).unwrap(),
            BTreeSet::from([own_root.clone(), shared.clone()])
        );
        assert!(library.remove(&daemon, &other, true).await.unwrap() > 0);
        assert!(store.has(&shared) && store.has(&own_root), "spared");
        assert!(!store.has(&mine) && !store.has(&other_root));
        daemon.shutdown().await;
        let _ = fs::remove_dir_all(&dir);
    }

    /// The record is read from disk for each change that uses it. What a viewer recorded after
    /// the library was opened stays when the publish code records more here; a removal with
    /// files of a video the viewer recorded is refused; and a removal of another video spares
    /// the files the viewer recorded.
    #[tokio::test(flavor = "multi_thread")]
    async fn what_a_viewer_recorded_after_the_library_opened_stays() {
        let dir = tmp("published-fresh");
        let path = dir.join("kept.json");
        let daemon = node(&dir).await;
        let store = daemon.store();
        let creator = Keys::generate().public_key().to_hex();
        let a = |id: &str| address(&creator, id);
        let (own, theirs, added, watched) = (
            a("own-video-9"),
            a("theirs-video-1"),
            a("added-video-1"),
            a("watched-video-1"),
        );
        let shared = store.put(b"a shared segment").unwrap();
        let mine = store.put(b"its own segment").unwrap();
        let theirs_root = store
            .put(&list_naming("theirs-video-1", &[&shared]))
            .unwrap();
        let added_root = store.put(&list_naming("added-video-1", &[])).unwrap();
        let watched_root = store
            .put(&list_naming("watched-video-1", &[&shared, &mine]))
            .unwrap();
        let mut kept = Kept::default();
        kept.insert(entry(&added, &added_root, 1, 1));
        kept.insert(entry(&watched, &watched_root, 1, 2));
        kept.save(&path).unwrap();
        let library = Library::open(&path, 10).unwrap();

        // A viewer records two videos; then the publish code records one here.
        let published = |a: &str, root: &str| KeptVideo {
            reasons: Reasons::of(Reason::Published),
            ..entry(a, root, 1, 1)
        };
        record_published_entry(&path, store, &published(&theirs, &theirs_root)).unwrap();
        record_published_entry(&path, store, &published(&added, &added_root)).unwrap();
        let file = format!("{:064x}", 7);
        library
            .record_published(&own, [file.clone()])
            .await
            .unwrap();
        let record = Published::load(&dir.join(PUBLISHED_FILE)).unwrap();
        assert_eq!(
            record.videos.get(&theirs),
            Some(&BTreeSet::from([theirs_root.clone(), shared.clone()]))
        );
        assert_eq!(
            record.videos.get(&added),
            Some(&BTreeSet::from([added_root.clone()]))
        );
        assert_eq!(record.videos.get(&own), Some(&BTreeSet::from([file])));

        // Refused for a video the viewer recorded; another's removal spares what it recorded.
        let e = library.remove(&daemon, &added, true).await.unwrap_err();
        assert!(matches!(e, LibraryError::Denied), "{e}");
        assert!(library.remove(&daemon, &watched, true).await.unwrap() > 0);
        assert!(store.has(&shared) && store.has(&theirs_root), "spared");
        assert!(!store.has(&mine) && !store.has(&watched_root));
        assert!(store.has(&added_root));
        daemon.shutdown().await;
        let _ = fs::remove_dir_all(&dir);
    }

    /// The count a pause takes once the node has let go of a video is what a list shows: a
    /// count a list began while the node let go of it, and records after the pause's, is
    /// dropped.
    #[test]
    fn a_count_a_list_began_before_a_pause_counted_is_dropped() {
        let dir = tmp("pause-count");
        let path = dir.join("kept.json");
        let x = address(&Keys::generate().public_key().to_hex(), "x-video-1");
        let mut kept = Kept::default();
        kept.insert(entry(&x, &"1".repeat(64), 10, 1));
        kept.save(&path).unwrap();
        let library = Library::open(&path, 100).unwrap();
        let now = Instant::now();
        let due = library.due(now);
        assert_eq!(due.len(), 1);
        library.lock().counted(&x, 10);
        library.record(due.into_iter().map(|d| (d, 4)).collect(), now);
        assert_eq!(
            library.lock().held[&x].bytes,
            10,
            "the pause's count stands"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// With its playlist gone (a deletion cut short), what a video holds is the files its hash
    /// list names that are here, not none. With no hash list, it is none.
    #[test]
    fn what_is_left_of_a_video_whose_playlist_went_is_counted() {
        let dir = tmp("playlist-gone");
        let store = FsStore::open(dir.join("store")).unwrap();
        let segment = store.put(b"a segment").unwrap();
        let file = |name: &str, role, sha256: String, size| FileEntry {
            name: name.into(),
            role,
            sha256,
            size,
            dur_ms: None,
        };
        let list = HashList {
            v: 1,
            video: "nfx:testnet:1:cut-short".into(),
            files: vec![
                file("720p.m3u8", Role::Playlist, "c".repeat(64), 5),
                file("s1.m4s", Role::Segment, segment, 9),
            ],
            renditions: vec![Rendition {
                id: "720p".into(),
                playlist: "720p.m3u8".into(),
                bandwidth: 1,
                codecs: None,
                resolution: None,
            }],
        };
        let bytes = list.render();
        let root = store.put(&bytes).unwrap();
        assert!(keep::held_bytes(&store, &root, None).is_none());
        let left = bytes.len() as u64 + 9;
        assert_eq!(count(&store, &root, None), left);
        let ids = ["720p".to_owned()];
        assert_eq!(count(&store, &root, Some(&ids[..])), left);
        assert_eq!(count(&store, &"d".repeat(64), None), 0);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_room_left_is_the_cap_less_what_every_video_takes_once_whole() {
        let mut kept = Kept::default();
        assert_eq!(room(&kept, 10), 10);
        kept.insert(entry("x", &"1".repeat(64), 4, 1));
        kept.insert(KeptVideo {
            paused: true,
            ..entry("y", &"2".repeat(64), 5, 2)
        });
        assert_eq!(room(&kept, 10), 1, "a paused video's files stay");
        assert_eq!(room(&kept, 5), 0, "over the cap: none, not less");
        assert_eq!(
            bounded(&"t".repeat(MAX_TITLE + 9)).chars().count(),
            MAX_TITLE
        );
    }

    /// An add is recorded paused before the node takes it on, and resumed once it has. Not
    /// recorded at all, it is never taken on. Recorded paused but not resumed, the node lets go
    /// of it and the library keeps it paused: the next start does not start it, a resume starts
    /// it, and a removal takes it out, so nothing the node took on is left without a record. A
    /// resume that cannot be recorded leaves it so, and the next list counts it again.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_add_the_library_cannot_record_resumed_stays_in_it_paused() {
        use nfx_node::nostr::{Relays, sign_manifest};

        let dir = tmp("add-unrecorded");
        let store = FsStore::open(dir.join("store")).unwrap();
        let creator = Keys::generate();
        let at = unix_now() - 40;
        let (base, _) = crate::web_swarms::tests::revision(
            &store,
            &creator.public_key().to_hex(),
            at,
            &["720p", "360p"],
            "a",
        );
        // Its hash list and playlists here, each playlist naming an init: an add sizes it from
        // the store, with no seeder. Its inits and segments are not here.
        let sha = |b: &str| hex::encode(nfx_proto::sha256(b.as_bytes()));
        let file = |name: String, role: Role, b: &str| FileEntry {
            name,
            role,
            sha256: sha(b),
            size: b.len() as u64,
            dur_ms: None,
        };
        let (mut files, mut renditions) = (Vec::new(), Vec::new());
        for id in ["720p", "360p"] {
            let (init, seg) = (format!("{id} init"), format!("{id} segment"));
            let text = format!(
                "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MAP:URI=\"{}.mp4\"\n#EXTINF:2.000,\n{}.m4s\n#EXT-X-ENDLIST\n",
                sha(&init),
                sha(&seg)
            );
            store.put(text.as_bytes()).unwrap();
            files.push(file(format!("{id}.m3u8"), Role::Playlist, &text));
            files.push(file(format!("init-{id}.mp4"), Role::Init, &init));
            files.push(file(format!("{id}-seg0.m4s"), Role::Segment, &seg));
            renditions.push(Rendition {
                id: id.into(),
                playlist: format!("{id}.m3u8"),
                bandwidth: 1_000_000,
                codecs: None,
                resolution: None,
            });
        }
        let list = HashList {
            v: 1,
            video: base.addr.to_string(),
            files,
            renditions,
        };
        let bytes = list.render();
        store.put(&bytes).unwrap();
        let m = nfx_proto::manifest::Manifest {
            root: nfx_proto::sha256(&bytes),
            segs: list.files.len() as u64,
            ..base
        };
        let daemon = Daemon::start(Config {
            keys: Some(Keys::generate()),
            store: dir.join("store"),
            namespaces: vec![m.addr.namespace().clone()],
            internal_origin: true,
            embed_relay: Some("127.0.0.1:0".parse().unwrap()),
            no_portmapper: true,
            ..Config::default()
        })
        .await
        .unwrap();
        let relays = Relays::connect(
            std::slice::from_ref(daemon.relay_url.as_ref().unwrap()),
            Duration::from_secs(10),
        )
        .await
        .unwrap();
        let (event, m) = sign_manifest(&creator, &m, at).await.unwrap();
        relays.publish(&event).await.unwrap();
        let (a, root) = (m.a_tag(), m.root_hex());
        let path = dir.join("kept.json");
        let library = Library::open(&path, u64::MAX).unwrap();
        let wait = Duration::from_secs(10);

        library.lock().fail_commit_after = Some(0);
        let refused = library.add(&daemon, &a, wait).await.unwrap_err();
        assert!(matches!(refused, LibraryError::Io(_)), "{refused}");
        assert!(!daemon.state().contains_key(&a), "never taken on");
        assert!(daemon.held_roots().is_empty());
        assert!(!path.exists(), "nothing recorded");

        library.lock().fail_commit_after = Some(1);
        let unrecorded = library.add(&daemon, &a, wait).await.unwrap_err();
        assert!(matches!(unrecorded, LibraryError::Io(_)), "{unrecorded}");
        assert!(!daemon.state().contains_key(&a), "let go of");
        assert!(daemon.held_roots().is_empty());
        let v = Kept::load(&path).unwrap().get(&a).cloned().unwrap();
        assert!(v.paused && v.root == root, "{v:?}");
        assert_eq!(v.reasons, Reasons::of(Reason::Downloaded));
        assert!(
            !library.lock().held.contains_key(&a),
            "counted once let go of"
        );
        assert!(library.list(&daemon).videos[0].paused);
        let mut cfg = Config {
            keys: Some(Keys::generate()),
            ..Config::default()
        };
        library.configure(&mut cfg);
        assert!(cfg.fetch.is_empty(), "the next start does not start it");
        let again = library.add(&daemon, &a, wait).await.unwrap_err();
        assert!(matches!(again, LibraryError::Conflict(_)), "{again}");
        let paused = library.pause(&daemon, &a).await.unwrap_err();
        assert!(
            matches!(paused, LibraryError::Conflict(_)),
            "nothing left to let go of: {paused}"
        );

        // A resume that cannot be recorded lets go of it again, and the count a list took of
        // it paused goes: the node may have fetched more meanwhile, so the next list counts.
        assert!(library.lock().held.contains_key(&a), "counted paused");
        library.lock().fail_commit_after = Some(0);
        let unrecorded = library.resume(&daemon, &a).await.unwrap_err();
        assert!(matches!(unrecorded, LibraryError::Io(_)), "{unrecorded}");
        assert!(!daemon.state().contains_key(&a), "let go of again");
        assert!(Kept::load(&path).unwrap().get(&a).unwrap().paused);
        assert!(!library.lock().held.contains_key(&a), "to count again");
        assert!(library.list(&daemon).videos[0].paused);
        assert!(library.lock().held.contains_key(&a), "counted again");

        library.resume(&daemon, &a).await.unwrap();
        assert!(daemon.state().contains_key(&a), "started");
        assert!(!Kept::load(&path).unwrap().get(&a).unwrap().paused);
        assert_eq!(library.remove(&daemon, &a, false).await.unwrap(), 0);
        assert!(!daemon.state().contains_key(&a));
        assert!(Kept::load(&path).unwrap().videos().is_empty());
        relays.shutdown().await;
        daemon.shutdown().await;
        let _ = fs::remove_dir_all(&dir);
    }
}
