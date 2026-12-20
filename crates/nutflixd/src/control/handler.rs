//! The node behind the control socket (`docs/nfx/control.md` §4): a [`Manager`] answers each
//! method over the running [`Daemon`], its [`Library`], its creator keys ([`KeyDir`]) and the
//! record of what it published, and starts the daemon again when its settings change.
//!
//! - **Nothing of an error's text leaves the node.** A library refusal goes out as its code
//!   and the parameter it names; a key directory's, a store's or a relay's error as a code
//!   alone, its words on stderr at most. (The server rebuilds every refusal again, §3.)
//! - **One change of the node at a time with a restart.** `settings.set` starts the daemon
//!   again; meanwhile, and while a change (`add`, `pause`, `resume`, `remove`, `publish`)
//!   runs, it is not begun: `unavailable`. During a restart every method that needs the
//!   daemon is `unavailable` too.
//! - **One `publish` at a time**, each named by its `attempt`; the outcomes of the last
//!   [`proto::KEPT_ATTEMPTS`] are kept for `publish.status` until the node stops.
//! - **The published record** (`published.json`): each address this node published, with the
//!   files its hash list names. `remove` never changes it, and never deletes a file it names.
//!
//! Every call to the library and the daemon is made here, in the methods below, and through
//! nothing else: a change to either one's interface touches this file only.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use nfx_proto::beacon::parse_a_tag;
use nostr_sdk::prelude::Keys;
use serde::{Deserialize, Serialize};
use tokio::sync::watch;

use super::proto::{
    self, AddOk, Call, Done, ErrorBody, ErrorCode, Found, HelloOk, KeyCreateOk, KeysOk, ListOk,
    LookupOk, PathKind, Peer, PublishOk, PublishStatusOk, RemoveOk, Route, RoutesOk, Settings,
    SettingsGetOk, SettingsPatch, SettingsSetOk, SourcesOk, State, StatusOk, Video, cap, setting,
};
use super::server::{Answer, Handler, answer};
use super::settings::{self, Stored};
use crate::daemon::{Config, Daemon, VideoState};
use crate::keep::{self, Reason as Kept};
use crate::key::KeyDir;
use crate::library::{self, Library, LibraryError, Listed};
use crate::package::{self, ImportError};
use crate::publish::{About, sign_package};
use crate::{Error, Result};

/// The library's list, in the node's state directory.
pub const KEPT_FILE: &str = "kept.json";
/// The record of what this node published (§4.8), in its state directory.
pub const PUBLISHED_FILE: &str = "published.json";
/// The creator keys' directory (§4.9), in the node's state directory.
pub const KEYS_DIR: &str = "creator-keys";

/// The connections whose `list` revision is kept: past this many, that of the one that
/// listed least recently goes, and its next `list` is answered in full.
const MAX_REVS: usize = 4 * proto::MAX_CONNECTIONS;
/// The most peers a `sources` or `routes` answer names.
const MAX_PEERS: usize = 100;
/// What a `list` page may take of a frame for its videos: the rest is ample for the reply
/// around them, its numbers and its cursor.
const PAGE_ROOM: usize = proto::MAX_FRAME - 2048;

/// Which settings the node's command line fixed (§4.5): `--relay`, `--iroh-relay`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Pinned {
    pub relays: bool,
    pub iroh_relays: bool,
}

/// The node, as the control socket sees it.
pub struct Manager {
    /// What the command line set, before the settings file.
    base: Config,
    pinned: Pinned,
    state: PathBuf,
    library: Library,
    keys: KeyDir,
    node: Mutex<Node>,
    /// Held by a `settings.set` from its checks to its end; when the last one that wrote
    /// the settings did.
    setting: tokio::sync::Mutex<Option<Instant>>,
    /// Each connection's `list` revision.
    revs: Mutex<Revs>,
    /// The most videos on a `list` page: [`proto::LIST_PAGE`].
    page: usize,
    /// Signs `list` cursors: one the node did not make is refused.
    cursor_key: [u8; 32],
    record: tokio::sync::Mutex<Record>,
    attempts: Mutex<Attempts>,
    /// Held by a `key.create`, from its count to its key.
    creating: tokio::sync::Mutex<()>,
    /// Turns true when the daemon could not be started again at all.
    broken: watch::Sender<bool>,
}

/// The daemon, while one runs, and what holds it.
struct Node {
    /// `None` while it starts again.
    daemon: Option<Arc<Daemon>>,
    /// Changes running on it.
    busy: usize,
    settings: Stored,
}

/// A connection's `list` revision: its number, the list it was counted at, and when the
/// connection last listed (a count of `list` requests).
#[derive(Clone, Copy)]
struct Rev {
    rev: u64,
    seen: [u8; 32],
    used: u64,
}

/// The revisions kept, by connection.
#[derive(Default)]
struct Revs {
    lists: u64,
    by_conn: BTreeMap<u64, Rev>,
}

/// The `publish` running, and the outcomes of those before it.
#[derive(Default)]
struct Attempts {
    running: Option<String>,
    done: VecDeque<(String, PublishStatusOk)>,
}

/// What this node published: each address, and the files its hash list names (§4.8).
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Record {
    videos: BTreeMap<String, BTreeSet<String>>,
}

impl Record {
    /// Read `path`; absent, nothing is published. A file that is not a record is an error:
    /// taken for an empty one, it would let a published video's files be deleted.
    fn load(path: &Path) -> Result<Self> {
        match std::fs::read(path) {
            Ok(bytes) => settings::object(&bytes).ok_or_else(|| {
                Error::Config(format!(
                    "{}: not a record of published videos",
                    path.display()
                ))
            }),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e.into()),
        }
    }

    fn save(&self, path: &Path) -> std::io::Result<()> {
        match keep::write_atomic(path, &serde_json::to_vec_pretty(self)?) {
            Err(e) if keep::renamed(&e) => {
                crate::status!("control: {PUBLISHED_FILE}: {e}");
                Ok(())
            }
            written => written,
        }
    }

    /// Whether `files` holds a file a published video's hash list names.
    fn names_any(&self, files: &BTreeSet<String>) -> bool {
        self.videos.values().any(|named| !named.is_disjoint(files))
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

fn refused(code: ErrorCode) -> ErrorBody {
    ErrorBody::new(code)
}

/// A library refusal as the client is told it: its code and the parameter it names. Its text
/// goes to stderr when the node failed, and never to the client.
fn from_library(method: &str, e: &LibraryError) -> ErrorBody {
    if e.code() == ErrorCode::Internal {
        crate::status!("control: {method}: {e}");
    }
    match e.field() {
        Some(field) => ErrorBody::about(e.code(), field),
        None => ErrorBody::new(e.code()),
    }
}

/// The node failed: why on stderr, the client told `internal` only.
fn failed(method: &str, why: &dyn std::fmt::Display) -> ErrorBody {
    crate::status!("control: {method}: {why}");
    refused(ErrorCode::Internal)
}

/// A change that holds the daemon: a restart waits for it to end.
struct Busy<'a>(&'a Manager);

impl Drop for Busy<'_> {
    fn drop(&mut self) {
        let mut node = lock(&self.0.node);
        node.busy = node.busy.saturating_sub(1);
    }
}

impl Manager {
    /// Read the settings, the library and the published record from the node's state
    /// directory (`base.state`, or the store's default), open its key directory, and start
    /// the daemon on `base` and those settings. `base` is what the command line set;
    /// `pinned`, which of the settings it fixed.
    pub async fn start(base: Config, pinned: Pinned) -> Result<Arc<Self>> {
        let state = state_dir(&base);
        std::fs::create_dir_all(&state)?;
        let keys = KeyDir::open(&state.join(KEYS_DIR))?;
        let settings = Stored::load(&state.join(settings::FILE))?;
        let record = Record::load(&state.join(PUBLISHED_FILE))?;
        let library = Library::open(state.join(KEPT_FILE), settings.cap_bytes)?;
        let manager = Self {
            base,
            pinned,
            state,
            library,
            keys,
            node: Mutex::new(Node {
                daemon: None,
                busy: 0,
                settings: settings.clone(),
            }),
            setting: tokio::sync::Mutex::new(None),
            revs: Mutex::new(Revs::default()),
            page: proto::LIST_PAGE,
            cursor_key: Keys::generate().secret_key().to_secret_bytes(),
            record: tokio::sync::Mutex::new(record),
            attempts: Mutex::new(Attempts::default()),
            creating: tokio::sync::Mutex::new(()),
            broken: watch::channel(false).0,
        };
        let daemon = manager.start_daemon(&settings).await?;
        lock(&manager.node).daemon = Some(daemon);
        Ok(Arc::new(manager))
    }

    /// The daemon running now; `None` while it starts again.
    #[must_use]
    pub fn daemon(&self) -> Option<Arc<Daemon>> {
        lock(&self.node).daemon.clone()
    }

    /// Turns true when the daemon stopped and could not be started again, on the new
    /// settings or the old: the node has nothing left to run, and stops.
    pub fn broken(&self) -> watch::Receiver<bool> {
        self.broken.subscribe()
    }

    /// Stop the daemon.
    pub async fn shutdown(&self) {
        let daemon = lock(&self.node).daemon.take();
        if let Some(daemon) = daemon {
            daemon.shutdown().await;
        }
    }

    fn has_key(&self) -> bool {
        self.base.keys.is_some()
    }

    fn caps(&self) -> Vec<&'static str> {
        if self.has_key() {
            vec![cap::LIBRARY, cap::LOOKUP, cap::PUBLISH, cap::SETTINGS]
        } else {
            vec![cap::SETTINGS]
        }
    }

    fn pinned_names(&self) -> Vec<String> {
        let mut names = Vec::new();
        if self.pinned.relays {
            names.push(setting::RELAYS.to_owned());
        }
        if self.pinned.iroh_relays {
            names.push(setting::IROH_RELAYS.to_owned());
        }
        names
    }

    /// The daemon, for a read: `unavailable` while it starts again.
    fn reading(&self) -> core::result::Result<Arc<Daemon>, ErrorBody> {
        self.daemon().ok_or_else(|| refused(ErrorCode::Unavailable))
    }

    /// The daemon, for a change: a restart is not begun until it ends.
    fn changing(&self) -> core::result::Result<(Arc<Daemon>, Busy<'_>), ErrorBody> {
        let mut node = lock(&self.node);
        let daemon = node
            .daemon
            .clone()
            .ok_or_else(|| refused(ErrorCode::Unavailable))?;
        node.busy += 1;
        Ok((daemon, Busy(self)))
    }

    fn seeding(&self) -> bool {
        lock(&self.node).settings.seeding
    }

    /// The settings in force: the command line's where it fixed them, else the file's.
    fn settings_now(&self) -> Settings {
        let stored = lock(&self.node).settings.clone();
        Settings {
            relays: if self.pinned.relays {
                self.base.relays.clone()
            } else {
                stored.relays
            },
            iroh_relays: if self.pinned.iroh_relays {
                self.base
                    .iroh_relays
                    .iter()
                    .map(ToString::to_string)
                    .collect()
            } else {
                stored.iroh_relays
            },
            cap_bytes: stored.cap_bytes,
            seeding: stored.seeding,
        }
    }

    /// Start a daemon on the command line's settings and `stored`.
    async fn start_daemon(&self, stored: &Stored) -> Result<Arc<Daemon>> {
        let mut cfg = self.base.clone();
        if !self.pinned.relays {
            cfg.relays.clone_from(&stored.relays);
            cfg.public_relays.clone_from(&stored.relays);
        }
        if !self.pinned.iroh_relays {
            cfg.iroh_relays = iroh_relays(&stored.iroh_relays).await;
        }
        // Sharing off, the library's videos are not started: neither fetched nor seeded.
        if stored.seeding {
            self.library.configure(&mut cfg);
        }
        Ok(Arc::new(Daemon::start(cfg).await?))
    }

    // -------------------------------------------------------------------------------------
    // Read
    // -------------------------------------------------------------------------------------

    async fn status(&self) -> Answer {
        let daemon = self.reading()?;
        let listing = self.library.list(&daemon);
        let mut status = StatusOk {
            held_bytes: listing.held_bytes,
            cap_bytes: listing.cap,
            relays: count(daemon.relays().urls().await.len()),
            relays_connected: count(daemon.relays().connected().await),
            seeding_on: self.seeding(),
            ..StatusOk::default()
        };
        for v in &listing.videos {
            let n = match (&v.state, v.paused) {
                (_, true) => &mut status.paused,
                (Some(VideoState::Resolving | VideoState::Fetching), _) => &mut status.downloading,
                (
                    Some(
                        VideoState::Seeding
                        | VideoState::Serving
                        | VideoState::Unannounced(_)
                        | VideoState::AwaitingRelay(_),
                    ),
                    _,
                ) => &mut status.seeding,
                (Some(VideoState::Failed(_)), _) => &mut status.failed,
                _ => continue,
            };
            *n = n.saturating_add(1);
        }
        answer(&status)
    }

    /// `list` (§4.3): pages of the library, newest first, with a revision kept per
    /// connection.
    fn list(&self, conn: u64, daemon: &Daemon, asked: &proto::List) -> Answer {
        let listing = self.library.list(daemon);
        let seeding = self.seeding();
        let all: Vec<Video> = listing
            .videos
            .iter()
            .filter(|v| parse_a_tag(&v.a).is_ok())
            .map(|v| video(v, seeding))
            .collect();
        let seen = fingerprint(
            listing.held_bytes,
            listing.cap,
            &all[..all.len().min(proto::MAX_LISTED)],
        );
        let rev = {
            let mut revs = lock(&self.revs);
            revs.lists += 1;
            let used = revs.lists;
            let before = revs.by_conn.get(&conn).copied();
            let rev = match before {
                Some(b) if b.seen == seen => b.rev,
                Some(b) => b.rev.wrapping_add(1),
                None => 1,
            };
            revs.by_conn.insert(conn, Rev { rev, seen, used });
            while revs.by_conn.len() > MAX_REVS {
                let least = revs
                    .by_conn
                    .iter()
                    .min_by_key(|(_, r)| r.used)
                    .map(|(c, _)| *c);
                if let Some(least) = least {
                    revs.by_conn.remove(&least);
                }
            }
            if asked.cursor.is_none()
                && let Some(before) = before
                && asked.rev == Some(before.rev)
                && before.seen == seen
            {
                return answer(&ListOk {
                    rev,
                    unchanged: true,
                    ..ListOk::default()
                });
            }
            rev
        };
        let start = match &asked.cursor {
            None => 0,
            Some(c) => {
                let (at, a) = self
                    .cursor_from(c)
                    .ok_or_else(|| ErrorBody::about(ErrorCode::Invalid, "cursor"))?;
                // The first video after the one the cursor names, whether it is still here
                // or not.
                all.iter()
                    .take(proto::MAX_LISTED)
                    .position(|v| (v.added_at, v.a.as_str()) < (at, a.as_str()))
                    .unwrap_or(all.len())
            }
        };
        let (page, more, truncated) = page_at(&all, start, self.page, PAGE_ROOM);
        let next = more
            .then(|| page.last().map(|v| self.cursor_of(v.added_at, &v.a)))
            .flatten();
        answer(&ListOk {
            rev,
            unchanged: false,
            held_bytes: Some(listing.held_bytes),
            cap_bytes: Some(listing.cap),
            videos: Some(page),
            truncated,
            next,
        })
    }

    /// A `list` cursor: the last video's `added_at` and address, and a tag only this node
    /// (in this run) makes.
    fn cursor_of(&self, added_at: u64, a: &str) -> String {
        let body = format!("{added_at}:{a}");
        format!("{body}~{}", self.tag(&body))
    }

    fn cursor_from(&self, cursor: &str) -> Option<(u64, String)> {
        let (body, tag) = cursor.rsplit_once('~')?;
        if tag != self.tag(body) {
            return None;
        }
        let (at, a) = body.split_once(':')?;
        Some((at.parse().ok()?, a.to_owned()))
    }

    fn tag(&self, body: &str) -> String {
        let mut keyed = self.cursor_key.to_vec();
        keyed.extend_from_slice(body.as_bytes());
        hex::encode(&nfx_proto::sha256(&keyed)[..8])
    }

    /// The revision the library keeps of `a`: `not_found` when it holds none.
    fn root_of(&self, a: &str) -> core::result::Result<String, ErrorBody> {
        parse_a_tag(a).map_err(|_| ErrorBody::about(ErrorCode::Invalid, "a"))?;
        self.library
            .root(a)
            .ok_or_else(|| refused(ErrorCode::NotFound))
    }

    fn sources(&self, a: &str) -> Answer {
        let daemon = self.reading()?;
        let root = self.root_of(a)?;
        let peers = daemon.node().transfers().peers(&root);
        answer(&SourcesOk {
            peers: peers
                .into_iter()
                .take(MAX_PEERS)
                .map(|p| Peer {
                    peer: short(&p.peer),
                    bytes: p.bytes,
                    blobs: p.blobs,
                    open: p.open,
                })
                .collect(),
        })
    }

    fn routes(&self, a: &str) -> Answer {
        use nfx_node::transfers::PeerPath;
        let daemon = self.reading()?;
        let root = self.root_of(a)?;
        let routes = daemon.node().transfers().routes(&root);
        answer(&RoutesOk {
            routes: routes
                .into_iter()
                .take(MAX_PEERS)
                .map(|r| Route {
                    peer: short(&r.peer),
                    path: match r.path {
                        PeerPath::Direct(_) => PathKind::Direct,
                        PeerPath::Relay(_) => PathKind::Relay,
                        PeerPath::Unknown => PathKind::Unknown,
                    },
                    // A relay's URL is the peer's to choose: one past the protocol's
                    // limit for a URL is left out, never cut.
                    addr: r
                        .path
                        .address()
                        .filter(|a| a.chars().count() <= proto::limit::URL),
                    rtt_ms: r.rtt_ms.map(|ms| u32::try_from(ms).unwrap_or(u32::MAX)),
                })
                .collect(),
        })
    }

    async fn lookup(&self, asked: proto::Lookup) -> Answer {
        let daemon = self.reading()?;
        let page = self
            .library
            .lookup(
                &daemon,
                &asked.npub,
                &asked.namespace,
                asked.cursor.as_deref(),
                library::LOOKUP_WAIT,
            )
            .await
            .map_err(|e| from_library("lookup", &e))?;
        answer(&LookupOk {
            videos: page
                .videos
                .into_iter()
                .map(|f| Found {
                    a: f.a,
                    title: f.title,
                    published_at: f.published_at,
                    held: f.held,
                })
                .collect(),
            next: page.next,
            incomplete: page.incomplete,
        })
    }

    /// The namespaces of the library's videos, most used first.
    fn namespaces(&self) -> Vec<String> {
        let Some(daemon) = self.daemon() else {
            return Vec::new();
        };
        let mut counts: BTreeMap<String, usize> = BTreeMap::new();
        for v in self.library.list(&daemon).videos {
            if let Ok((_, video)) = parse_a_tag(&v.a) {
                *counts.entry(video.namespace().to_string()).or_default() += 1;
            }
        }
        let mut namespaces: Vec<(String, usize)> = counts.into_iter().collect();
        namespaces.sort_by(|x, y| y.1.cmp(&x.1).then_with(|| x.0.cmp(&y.0)));
        namespaces.into_iter().map(|(ns, _)| ns).collect()
    }

    // -------------------------------------------------------------------------------------
    // Settings
    // -------------------------------------------------------------------------------------

    /// `settings.set` (§4.5).
    async fn settings_set(&self, patch: SettingsPatch) -> Answer {
        let invalid = |field| Err(ErrorBody::about(ErrorCode::Invalid, field));
        if patch.relays.is_some() && self.pinned.relays {
            return Err(ErrorBody::about(ErrorCode::Pinned, setting::RELAYS));
        }
        if patch.iroh_relays.is_some() && self.pinned.iroh_relays {
            return Err(ErrorBody::about(ErrorCode::Pinned, setting::IROH_RELAYS));
        }
        let mut last = self.setting.lock().await;
        // Within 10 s of the last one that changed anything, whatever this one asks.
        if last.is_some_and(|at| at.elapsed() < Duration::from_secs(proto::SETTINGS_EVERY_SECS)) {
            return Err(refused(ErrorCode::RateLimited));
        }
        let old = lock(&self.node).settings.clone();
        let mut new = old.clone();
        if let Some(relays) = patch.relays {
            if !relays.iter().all(|u| settings::checked(u, "wss").is_some()) {
                return invalid(setting::RELAYS);
            }
            new.relays = relays;
        }
        if let Some(relays) = patch.iroh_relays {
            for url in &relays {
                let Some(parsed) = settings::checked(url, "https") else {
                    return invalid(setting::IROH_RELAYS);
                };
                if url.parse::<iroh::RelayUrl>().is_err()
                    || !settings::resolves_public(&parsed).await
                {
                    return invalid(setting::IROH_RELAYS);
                }
            }
            new.iroh_relays = relays;
        }
        if let Some(cap) = patch.cap_bytes {
            new.cap_bytes = cap;
        }
        if let Some(seeding) = patch.seeding {
            new.seeding = seeding;
        }
        if new == old {
            return answer(&SettingsSetOk { restarted: false });
        }
        let restart = (&new.relays, &new.iroh_relays, new.seeding)
            != (&old.relays, &old.iroh_relays, old.seeding);
        let path = self.state.join(settings::FILE);
        if !restart {
            new.save(&path).map_err(|e| failed("settings.set", &e))?;
            self.library.set_cap(new.cap_bytes);
            lock(&self.node).settings = new;
            *last = Some(Instant::now());
            return answer(&SettingsSetOk { restarted: false });
        }
        // Taken from every other call, unless a change still runs on it.
        let old_daemon = {
            let mut node = lock(&self.node);
            if node.busy > 0 {
                return Err(refused(ErrorCode::Unavailable));
            }
            node.daemon.take()
        };
        let Some(old_daemon) = old_daemon else {
            return Err(refused(ErrorCode::Unavailable));
        };
        if let Err(e) = new.save(&path) {
            lock(&self.node).daemon = Some(old_daemon);
            return Err(failed("settings.set", &e));
        }
        *last = Some(Instant::now());
        old_daemon.shutdown().await;
        drop(old_daemon);
        crate::status!("control: settings: starting the node again");
        match self.start_daemon(&new).await {
            Ok(daemon) => {
                self.library.set_cap(new.cap_bytes);
                let mut node = lock(&self.node);
                node.settings = new;
                node.daemon = Some(daemon);
                answer(&SettingsSetOk { restarted: true })
            }
            Err(e) => {
                crate::status!("control: settings: the node did not start on them: {e}");
                // Nothing changed: the old file, and a node on it.
                if let Err(e) = old.save(&path) {
                    crate::status!(
                        "control: settings: the old ones could not be written back: {e}"
                    );
                }
                match self.start_daemon(&old).await {
                    Ok(daemon) => lock(&self.node).daemon = Some(daemon),
                    Err(e) => {
                        crate::status!("control: settings: nor on the old ones, so it stops: {e}");
                        self.broken.send_replace(true);
                    }
                }
                Err(ErrorBody::about(ErrorCode::Internal, "settings"))
            }
        }
    }

    // -------------------------------------------------------------------------------------
    // Library changes
    // -------------------------------------------------------------------------------------

    async fn add(&self, a: &str) -> Answer {
        let (daemon, _busy) = self.changing()?;
        if !self.seeding() {
            return Err(refused(ErrorCode::Unavailable));
        }
        let listed = self
            .library
            .add(&daemon, a, library::ADD_WAIT)
            .await
            .map_err(|e| from_library("add", &e))?;
        let state = listed
            .state
            .as_ref()
            .map_or(State::Resolving, |s| state(s).0);
        answer(&AddOk { state })
    }

    async fn pause(&self, a: &str) -> Answer {
        let (daemon, _busy) = self.changing()?;
        self.library
            .pause(&daemon, a)
            .await
            .map_err(|e| from_library("pause", &e))?;
        answer(&Done {})
    }

    async fn resume(&self, a: &str) -> Answer {
        let (daemon, _busy) = self.changing()?;
        if !self.seeding() {
            return Err(refused(ErrorCode::Unavailable));
        }
        self.library
            .resume(&daemon, a)
            .await
            .map_err(|e| from_library("resume", &e))?;
        answer(&Done {})
    }

    /// `remove` (§4.8). With `delete_files`, refused for a published address, and for a
    /// video that shares a file with one: a file the record names is never deleted here.
    async fn remove(&self, asked: proto::Remove) -> Answer {
        let (daemon, _busy) = self.changing()?;
        // Held to the end, so a publish cannot record a file between the check and the
        // deletion.
        let record = if asked.delete_files {
            let record = self.record.lock().await;
            let shares = self
                .library
                .root(&asked.a)
                .and_then(|root| keep::video_files(daemon.store(), &root))
                .is_some_and(|(files, _)| record.names_any(&files));
            if record.videos.contains_key(&asked.a) || shares {
                return Err(refused(ErrorCode::Denied));
            }
            Some(record)
        } else {
            None
        };
        let deleted = self
            .library
            .remove(&daemon, &asked.a, asked.delete_files)
            .await
            .map_err(|e| from_library("remove", &e))?;
        drop(record);
        answer(&RemoveOk {
            deleted_bytes: deleted,
        })
    }

    // -------------------------------------------------------------------------------------
    // Keys and publishing
    // -------------------------------------------------------------------------------------

    /// The key directory's npubs. Its errors name its path: the client hears `internal`.
    async fn key_list(&self) -> core::result::Result<Vec<String>, ErrorBody> {
        let keys = self.keys.clone();
        match tokio::task::spawn_blocking(move || keys.list()).await {
            Ok(Ok(npubs)) => Ok(npubs),
            Ok(Err(e)) => Err(failed("keys", &e)),
            Err(e) => Err(failed("keys", &e)),
        }
    }

    async fn key_create(&self) -> Answer {
        let _one = self.creating.lock().await;
        if self.key_list().await?.len() >= crate::key::MAX_KEYS {
            return Err(refused(ErrorCode::OverCap));
        }
        let keys = self.keys.clone();
        let npub = match tokio::task::spawn_blocking(move || keys.create()).await {
            Ok(Ok(npub)) => npub,
            Ok(Err(e)) => return Err(failed("key.create", &e)),
            Err(e) => return Err(failed("key.create", &e)),
        };
        answer(&KeyCreateOk { npub })
    }

    /// `publish` (§4.9): one at a time, its outcome kept by its `attempt`.
    async fn publish(&self, asked: proto::Publish) -> Answer {
        {
            let mut attempts = lock(&self.attempts);
            if attempts.running.is_some()
                || attempts
                    .done
                    .iter()
                    .any(|(attempt, _)| *attempt == asked.attempt)
            {
                return Err(refused(ErrorCode::Conflict));
            }
            attempts.running = Some(asked.attempt.clone());
        }
        // Its outcome is kept however it ends, a panic among them.
        let mut kept = Outcome {
            manager: self,
            attempt: asked.attempt.clone(),
            status: None,
        };
        let outcome = self.publish_now(&asked).await;
        kept.status = Some(match &outcome {
            Ok(ok) => PublishStatusOk {
                running: false,
                a: Some(ok.a.clone()),
                relays: Some(ok.relays),
                error: None,
                field: None,
            },
            Err(e) => PublishStatusOk {
                running: false,
                a: None,
                relays: None,
                error: Some(e.code),
                field: e.field.clone(),
            },
        });
        drop(kept);
        answer(&outcome?)
    }

    async fn publish_now(
        &self,
        asked: &proto::Publish,
    ) -> core::result::Result<PublishOk, ErrorBody> {
        let (daemon, _busy) = self.changing()?;
        if !self.seeding() {
            return Err(refused(ErrorCode::Unavailable));
        }
        let invalid = |field| ErrorBody::about(ErrorCode::Invalid, field);
        // The key, by npub only (`Call::parse` checked its form).
        if !self.key_list().await?.contains(&asked.key) {
            return Err(ErrorBody::about(ErrorCode::NotFound, "key"));
        }
        let keys = self.keys.clone();
        let npub = asked.key.clone();
        let creator = match tokio::task::spawn_blocking(move || keys.load(&npub)).await {
            Ok(Ok(keys)) => keys,
            Ok(Err(e)) => return Err(failed("publish", &e)),
            Err(e) => return Err(failed("publish", &e)),
        };
        // Held from the copy to the record: a `remove` never deletes a file between.
        let mut record = self.record.lock().await;
        let store = daemon.store().clone();
        let dir = PathBuf::from(&asked.package);
        let imported =
            match tokio::task::spawn_blocking(move || package::import(&dir, &store)).await {
                Ok(Ok(imported)) => imported,
                Ok(Err(ImportError::Refused(why))) => {
                    crate::status!("control: publish: {why}");
                    return Err(invalid("package"));
                }
                Ok(Err(ImportError::Store(e))) => return Err(failed("publish", &e)),
                Err(e) => return Err(failed("publish", &e)),
            };
        let forget = |why: ErrorBody| {
            package::forget(daemon.store(), &imported.added);
            why
        };
        let about = About {
            title: &asked.title,
            description: asked.description.as_deref().unwrap_or_default(),
            alt: asked.alt.as_deref(),
            tags: &asked.tags,
        };
        let (event, manifest) = match sign_package(&creator, &imported.package, about).await {
            Ok(signed) => signed,
            Err(e) => {
                crate::status!("control: publish: no manifest could be made of it: {e}");
                return Err(forget(invalid("package")));
            }
        };
        let a = manifest.a_tag();
        if !self.library.has_room_for(&a) {
            return Err(forget(refused(ErrorCode::OverCap)));
        }
        let accepted = match daemon.relays().publish(&event).await {
            Ok(n) => n,
            Err(e) => {
                crate::status!("control: publish: no relay took it: {e}");
                return Err(forget(refused(ErrorCode::Unavailable)));
            }
        };
        // Out: from here on its files are never deleted over the socket.
        let files = keep::video_files(daemon.store(), &manifest.root_hex())
            .map(|(files, _)| files)
            .unwrap_or_default();
        let mut updated = record.clone();
        updated.videos.entry(a.clone()).or_default().extend(files);
        updated
            .save(&self.state.join(PUBLISHED_FILE))
            .map_err(|e| failed("publish", &e))?;
        *record = updated;
        // Out already: a refusal now (an `add` took the last place since the check above)
        // would say nothing was sent. The client hears `internal`; stderr says what is out.
        if let Err(e) = self.library.keep_published(&daemon, &manifest).await {
            crate::status!("control: publish: {a} went out to {accepted} relays but is not kept");
            return Err(failed("publish", &e));
        }
        Ok(PublishOk {
            a,
            relays: count(accepted),
        })
    }

    fn publish_status(&self, attempt: &str) -> Answer {
        let attempts = lock(&self.attempts);
        if attempts.running.as_deref() == Some(attempt) {
            return answer(&PublishStatusOk {
                running: true,
                a: None,
                relays: None,
                error: None,
                field: None,
            });
        }
        match attempts.done.iter().find(|(a, _)| a == attempt) {
            Some((_, status)) => answer(status),
            None => Err(refused(ErrorCode::NotFound)),
        }
    }
}

/// Keeps a `publish`'s outcome by its attempt when it ends, however it ends: one that ended
/// without one (it panicked) is kept as `internal`.
struct Outcome<'a> {
    manager: &'a Manager,
    attempt: String,
    status: Option<PublishStatusOk>,
}

impl Drop for Outcome<'_> {
    fn drop(&mut self) {
        let status = self.status.take().unwrap_or(PublishStatusOk {
            running: false,
            a: None,
            relays: None,
            error: Some(ErrorCode::Internal),
            field: None,
        });
        let mut attempts = lock(&self.manager.attempts);
        attempts.running = None;
        attempts
            .done
            .push_back((std::mem::take(&mut self.attempt), status));
        while attempts.done.len() > proto::KEPT_ATTEMPTS {
            attempts.done.pop_front();
        }
    }
}

impl Handler for Manager {
    async fn hello(&self) -> HelloOk {
        HelloOk {
            node: self.base.keys.as_ref().map(|k| k.public_key().to_hex()),
            caps: self.caps().into_iter().map(str::to_owned).collect(),
            pinned: self.pinned_names(),
            namespaces: self.namespaces(),
            ..HelloOk::default()
        }
    }

    async fn call(&self, conn: u64, call: Call) -> Answer {
        // What this node does not offer (§4.1): a node without a key has no library.
        if call.cap().is_some_and(|c| !self.caps().contains(&c)) {
            return Err(refused(ErrorCode::Unavailable));
        }
        match call {
            Call::Status => self.status().await,
            Call::List(asked) => {
                let daemon = self.reading()?;
                self.list(conn, &daemon, &asked)
            }
            Call::Sources(v) => self.sources(&v.a),
            Call::Routes(v) => self.routes(&v.a),
            Call::SettingsGet => answer(&SettingsGetOk {
                settings: self.settings_now(),
                pinned: self.pinned_names(),
            }),
            Call::SettingsSet(set) => self.settings_set(set.settings).await,
            Call::Lookup(asked) => self.lookup(asked).await,
            Call::Add(v) => self.add(&v.a).await,
            Call::Pause(v) => self.pause(&v.a).await,
            Call::Resume(v) => self.resume(&v.a).await,
            Call::Remove(asked) => self.remove(asked).await,
            Call::Keys => answer(&KeysOk {
                keys: self.key_list().await?,
            }),
            Call::KeyCreate => self.key_create().await,
            Call::Publish(asked) => self.publish(asked).await,
            Call::PublishStatus(asked) => self.publish_status(&asked.attempt),
            // The server answers these itself.
            Call::Hello(_) | Call::Shutdown => Err(refused(ErrorCode::Internal)),
        }
    }
}

/// The node's state directory: `--state`, or the store's default.
#[must_use]
pub fn state_dir(cfg: &Config) -> PathBuf {
    cfg.state
        .clone()
        .unwrap_or_else(|| crate::daemon::default_state(&cfg.store))
}

/// The iroh relays of the settings file that resolve to public addresses only now; any
/// other is left out, and said so on stderr (§4.5: checked at each start).
async fn iroh_relays(urls: &[String]) -> Vec<iroh::RelayUrl> {
    let mut kept = Vec::new();
    for url in urls {
        let checked = settings::checked(url, "https");
        let relay = url.parse::<iroh::RelayUrl>().ok();
        match (checked, relay) {
            (Some(parsed), Some(relay)) if settings::resolves_public(&parsed).await => {
                kept.push(relay);
            }
            _ => crate::status!(
                "control: settings: an iroh relay does not resolve to public addresses only \
                 now, and is left out of this start"
            ),
        }
    }
    kept
}

/// A count for the protocol's 32-bit fields.
fn count(n: usize) -> u32 {
    u32::try_from(n).unwrap_or(u32::MAX)
}

/// The first 8 hex characters of a peer's id (§4.4).
fn short(peer: &str) -> String {
    peer.chars().take(8).collect()
}

/// A state as the protocol says it, and the reason it carries.
fn state(s: &VideoState) -> (State, Option<String>) {
    match s {
        VideoState::Resolving => (State::Resolving, None),
        VideoState::Fetching => (State::Fetching, None),
        VideoState::Seeding => (State::Seeding, None),
        VideoState::Serving => (State::Serving, None),
        VideoState::Deleted => (State::Deleted, None),
        VideoState::Unannounced(why) => (State::Unannounced, Some(why.clone())),
        VideoState::AwaitingRelay(why) => (State::AwaitingRelay, Some(why.clone())),
        VideoState::Failed(why) => (State::Failed, Some(why.clone())),
    }
}

/// A library video as `list` reports it. One the node runs nothing for (sharing is off, or
/// it is kept in part) is `unannounced`, and says why.
fn video(v: &Listed, seeding: bool) -> Video {
    let (state, detail) = match &v.state {
        Some(s) => state(s),
        None if !seeding => (State::Unannounced, Some("sharing is off".to_owned())),
        None => (State::Unannounced, Some("not started".to_owned())),
    };
    Video {
        a: v.a.clone(),
        title: v.title.clone(),
        state,
        detail: detail.map(|d| d.chars().take(proto::limit::DETAIL).collect()),
        paused: v.paused,
        // A reason a newer build wrote is not one this protocol names.
        reasons: v
            .reasons
            .iter()
            .filter_map(|r| match r {
                Kept::Watched => Some(proto::Reason::Watched),
                Kept::Downloaded => Some(proto::Reason::Downloaded),
                Kept::Published => Some(proto::Reason::Published),
                Kept::Other(_) => None,
            })
            .collect(),
        size: v.size,
        held: v.held,
        received: v.received,
        seeders: count(v.seeders),
        added_at: v.added_at,
    }
}

/// The page of `all` (newest first) from its video `start`: at most `len` videos, and no
/// more than take `room` bytes written, but one at least, so a client always moves on (the
/// limits keep one far under). Only the first [`proto::MAX_LISTED`] are listed. Whether more
/// follow it; and whether it is the last of a list cut at [`proto::MAX_LISTED`].
fn page_at(all: &[Video], start: usize, len: usize, room: usize) -> (Vec<Video>, bool, bool) {
    let listed = &all[..all.len().min(proto::MAX_LISTED)];
    let rest = listed.get(start..).unwrap_or_default();
    let mut used = 0;
    let mut page = Vec::new();
    for v in rest.iter().take(len) {
        let size = serde_json::to_vec(v).map_or(usize::MAX, |b| b.len() + 1);
        if !page.is_empty() && used + size > room {
            break;
        }
        used += size;
        page.push(v.clone());
    }
    let more = start + page.len() < listed.len();
    let truncated = !more && all.len() > listed.len();
    (page, more, truncated)
}

/// What a `list` reports, in a number that changes when any of it does.
fn fingerprint(held: u64, cap: u64, videos: &[Video]) -> [u8; 32] {
    let bytes = serde_json::to_vec(&(held, cap, videos)).unwrap_or_default();
    nfx_proto::sha256(&bytes)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;
    use crate::keep::{Kept as KeptList, KeptVideo, Reasons};

    fn scratch(name: &str) -> PathBuf {
        let d =
            std::env::temp_dir().join(format!("nutflixd-handler-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// The address of a video `n` of a creator whose key is made at run time.
    fn address(creator: &str, n: usize) -> String {
        format!("38504:{creator}:nfx:testnet:1:video-{n:04}")
    }

    /// A node whose library holds `n` videos, added a second apart, the newest last; with
    /// sharing as `seeding` says (off, none of them is started). No relay.
    async fn node(name: &str, n: usize, seeding: bool) -> (Manager, Vec<String>) {
        let dir = scratch(name);
        let state = dir.join("state");
        std::fs::create_dir_all(&state).unwrap();
        Stored {
            seeding,
            ..Stored::default()
        }
        .save(&state.join(settings::FILE))
        .unwrap();
        let creator = Keys::generate().public_key().to_hex();
        let mut kept = KeptList::default();
        let mut addresses = Vec::new();
        for i in 0..n {
            let a = address(&creator, i);
            kept.insert(KeptVideo {
                a: a.clone(),
                root: format!("{:064x}", i + 1),
                title: format!("video {i}"),
                size: 1000,
                kept_at: 1_000_000 + i as u64,
                last_watched: 1_000_000 + i as u64,
                renditions: None,
                partial: false,
                reasons: Reasons::of(Kept::Downloaded),
                paused: false,
            });
            addresses.push(a);
        }
        kept.save(&state.join(KEPT_FILE)).unwrap();
        let cfg = Config {
            keys: Some(Keys::generate()),
            store: dir.join("store"),
            state: Some(state),
            no_portmapper: true,
            ..Config::default()
        };
        let manager = Manager::start(cfg, Pinned::default()).await.unwrap();
        (Arc::into_inner(manager).unwrap(), addresses)
    }

    fn list(rev: Option<u64>, cursor: Option<&str>) -> Call {
        Call::List(proto::List {
            rev,
            cursor: cursor.map(str::to_owned),
        })
    }

    async fn listed(m: &Manager, conn: u64, call: Call) -> ListOk {
        serde_json::from_value(m.call(conn, call).await.unwrap()).unwrap()
    }

    /// The address of each video of a page.
    fn addresses(page: &ListOk) -> Vec<String> {
        page.videos.iter().flatten().map(|v| v.a.clone()).collect()
    }

    #[tokio::test]
    async fn a_list_pages_newest_first_and_a_cursor_moves_on_across_changes() {
        let (mut m, a) = node("pages", 10, false).await;
        m.page = 3;
        let first = listed(&m, 1, list(None, None)).await;
        assert_eq!(first.rev, 1);
        assert_eq!(addresses(&first), [&a[9], &a[8], &a[7]].map(String::clone));
        assert!(!first.truncated);
        let v = &first.videos.as_ref().unwrap()[0];
        // Sharing is off: nothing runs, and the list says why.
        assert_eq!(
            (v.state, v.detail.as_deref(), v.added_at),
            (State::Unannounced, Some("sharing is off"), 1_000_009)
        );
        assert_eq!(v.reasons, [proto::Reason::Downloaded]);
        // A video the next page would begin with goes: it is skipped, and the page carries
        // the revision it was read at.
        let gone = Call::Remove(proto::Remove {
            a: a[6].clone(),
            delete_files: false,
        });
        m.call(1, gone).await.unwrap();
        let second = listed(&m, 1, list(None, first.next.as_deref())).await;
        assert_eq!(second.rev, 2);
        assert_eq!(addresses(&second), [&a[5], &a[4], &a[3]].map(String::clone));
        // The first page's revision is not the list's any more: read in full.
        let again = listed(&m, 1, list(Some(1), None)).await;
        assert_eq!((again.rev, again.unchanged), (2, false));
        // The current one: unchanged, and nothing else.
        let same = listed(&m, 1, list(Some(2), None)).await;
        assert_eq!(
            same,
            ListOk {
                rev: 2,
                unchanged: true,
                ..ListOk::default()
            }
        );
        // A revision holds on its own connection only.
        let other = listed(&m, 2, list(Some(2), None)).await;
        assert_eq!((other.rev, other.unchanged), (1, false));
        // A whole pass: every video once, newest first, the last page with no cursor.
        let mut seen = Vec::new();
        let mut cursor = None;
        loop {
            let page = listed(&m, 3, list(None, cursor.as_deref())).await;
            seen.extend(addresses(&page));
            cursor = page.next;
            if cursor.is_none() {
                break;
            }
        }
        let want: Vec<String> = (0..10)
            .rev()
            .filter(|i| *i != 6)
            .map(|i| a[i].clone())
            .collect();
        assert_eq!(seen, want);
        // Only a cursor this node made, in this run, is taken.
        let made = first.next.unwrap();
        let (body, _) = made.rsplit_once('~').unwrap();
        let (other_node, _) = node("pages-other", 1, false).await;
        for foreign in [
            format!("{body}~{}", "0".repeat(16)),
            body.to_owned(),
            format!("{body}x~{}", made.rsplit_once('~').unwrap().1),
            other_node.cursor_of(1_000_005, &a[5]),
        ] {
            let e = m.call(1, list(None, Some(&foreign))).await.unwrap_err();
            assert_eq!(
                e,
                ErrorBody::about(ErrorCode::Invalid, "cursor"),
                "{foreign}"
            );
        }
        other_node.shutdown().await;
        m.shutdown().await;
    }

    #[tokio::test]
    async fn the_revisions_kept_are_those_of_the_connections_that_listed_last() {
        let (m, _) = node("revs", 2, false).await;
        let max = MAX_REVS as u64;
        for conn in 1..=max {
            assert_eq!(listed(&m, conn, list(None, None)).await.rev, 1);
        }
        // The first connection lists again, then a new one: the second's goes, the one that
        // listed least recently, though the first is older.
        assert!(listed(&m, 1, list(Some(1), None)).await.unchanged);
        assert_eq!(listed(&m, max + 1, list(None, None)).await.rev, 1);
        assert!(listed(&m, 1, list(Some(1), None)).await.unchanged);
        assert!(listed(&m, max + 1, list(Some(1), None)).await.unchanged);
        assert!(!listed(&m, 2, list(Some(1), None)).await.unchanged);
        assert!(lock(&m.revs).by_conn.len() <= MAX_REVS);
        m.shutdown().await;
    }

    /// An entry as large as the protocol's limits let it be.
    fn largest(n: usize) -> Video {
        let six = |n: usize| "\u{1}".repeat(n);
        Video {
            a: format!("{n:08}{}", six(proto::limit::ADDRESS - 8)),
            title: six(proto::limit::TITLE),
            state: State::AwaitingRelay,
            detail: Some(six(proto::limit::DETAIL)),
            paused: true,
            reasons: vec![proto::Reason::Watched, proto::Reason::Published],
            size: u64::MAX,
            held: u64::MAX,
            received: u64::MAX,
            seeders: u32::MAX,
            added_at: u64::MAX,
        }
    }

    #[test]
    fn a_page_always_fits_a_frame_and_a_list_past_its_limit_is_cut() {
        let all: Vec<Video> = (0..300).map(largest).collect();
        let (page, more, truncated) = page_at(&all, 0, proto::LIST_PAGE, PAGE_ROOM);
        assert!(
            (proto::LIST_PAGE_MIN..proto::LIST_PAGE).contains(&page.len()),
            "{}",
            page.len()
        );
        assert!(more && !truncated);
        let reply = proto::Reply::ok(
            u32::MAX,
            &ListOk {
                rev: u64::MAX,
                unchanged: false,
                held_bytes: Some(u64::MAX),
                cap_bytes: Some(u64::MAX),
                videos: Some(page),
                next: Some("\u{1}".repeat(proto::limit::CURSOR)),
                truncated: true,
            },
        );
        proto::encode(&reply).expect("a page fits a frame");
        // Past 1000, the 1000 newest, the last page saying so.
        let mut small = largest(0);
        small.title.clear();
        small.detail = None;
        small.a = "a".into();
        let all = vec![small; proto::MAX_LISTED + 200];
        let (mut start, mut pages, mut flags) = (0, 0, Vec::new());
        loop {
            let (page, more, truncated) = page_at(&all, start, proto::LIST_PAGE, PAGE_ROOM);
            start += page.len();
            pages += 1;
            flags.push(truncated);
            if !more {
                break;
            }
        }
        assert_eq!((start, pages), (proto::MAX_LISTED, 10));
        assert_eq!(flags.iter().filter(|t| **t).count(), 1);
        assert_eq!(flags.last(), Some(&true));
        // A list that fits is not cut, and past its end is an empty last page.
        let (page, more, truncated) = page_at(&all[..5], 7, 3, PAGE_ROOM);
        assert!(page.is_empty() && !more && !truncated);
    }

    #[tokio::test]
    async fn one_publish_runs_at_a_time_and_each_outcome_is_kept_by_its_attempt() {
        let (m, _) = node("attempts", 0, true).await;
        let npub: KeyCreateOk =
            serde_json::from_value(m.call(1, Call::KeyCreate).await.unwrap()).unwrap();
        let attempt = |n: usize| format!("{n:032x}");
        let publish = |n: usize, key: &str| {
            Call::Publish(proto::Publish {
                attempt: attempt(n),
                package: "not/absolute".to_owned(),
                key: key.to_owned(),
                title: "t".to_owned(),
                description: None,
                alt: None,
                tags: vec![],
            })
        };
        let status = |n: usize| {
            Call::PublishStatus(proto::PublishStatus {
                attempt: attempt(n),
            })
        };
        // One runs: another is refused, and the one running says so.
        lock(&m.attempts).running = Some(attempt(100));
        let e = m.call(1, publish(1, &npub.npub)).await.unwrap_err();
        assert_eq!(e.code, ErrorCode::Conflict);
        let running: PublishStatusOk =
            serde_json::from_value(m.call(1, status(100)).await.unwrap()).unwrap();
        assert!(running.running);
        lock(&m.attempts).running = None;
        // Refused with its parameter's name, and kept so.
        for n in 1..=(proto::KEPT_ATTEMPTS + 1) {
            let e = m.call(1, publish(n, &npub.npub)).await.unwrap_err();
            assert_eq!(e, ErrorBody::about(ErrorCode::Invalid, "package"), "{n}");
        }
        let last: PublishStatusOk =
            serde_json::from_value(m.call(1, status(proto::KEPT_ATTEMPTS + 1)).await.unwrap())
                .unwrap();
        assert_eq!(
            (last.running, last.error, last.field.as_deref()),
            (false, Some(ErrorCode::Invalid), Some("package"))
        );
        // The oldest of 17 went.
        let e = m.call(1, status(1)).await.unwrap_err();
        assert_eq!(e.code, ErrorCode::NotFound);
        // An attempt with an outcome is never run again, and one never run is not known.
        let e = m
            .call(1, publish(proto::KEPT_ATTEMPTS + 1, &npub.npub))
            .await
            .unwrap_err();
        assert_eq!(e.code, ErrorCode::Conflict);
        assert_eq!(
            m.call(1, status(999)).await.unwrap_err().code,
            ErrorCode::NotFound
        );
        // A key this node does not hold: named, and kept.
        let stranger = Keys::generate();
        let stranger = nostr_sdk::prelude::ToBech32::to_bech32(&stranger.public_key()).unwrap();
        let e = m.call(1, publish(50, &stranger)).await.unwrap_err();
        assert_eq!(e, ErrorBody::about(ErrorCode::NotFound, "key"));
        assert!(lock(&m.attempts).running.is_none());
        m.shutdown().await;
    }

    #[test]
    fn a_record_that_is_not_one_is_never_taken_for_an_empty_one() {
        let dir = scratch("record");
        let path = dir.join(PUBLISHED_FILE);
        assert_eq!(Record::load(&path).unwrap(), Record::default());
        let mut record = Record::default();
        let file = "cd".repeat(32);
        record
            .videos
            .insert("an address".into(), BTreeSet::from([file.clone()]));
        record.save(&path).unwrap();
        let read = Record::load(&path).unwrap();
        assert_eq!(read, record);
        assert!(read.names_any(&BTreeSet::from([file])));
        assert!(!read.names_any(&BTreeSet::from(["ef".repeat(32)])));
        for bad in [
            &b"[{}]"[..],
            b"[]",
            b"{}x",
            b"{\"videos\": [], \"x\": 1}",
            b"null",
        ] {
            std::fs::write(&path, bad).unwrap();
            let e = Record::load(&path).unwrap_err().to_string();
            assert!(e.contains("not a record"), "{e}");
        }
    }

    #[tokio::test]
    async fn a_node_without_a_key_offers_its_settings_only() {
        let dir = scratch("keyless");
        let cfg = Config {
            store: dir.join("store"),
            state: Some(dir.join("state")),
            no_portmapper: true,
            ..Config::default()
        };
        let m = Manager::start(cfg, Pinned::default()).await.unwrap();
        let hello = m.hello().await;
        assert_eq!(
            (hello.node, hello.caps),
            (None, vec![cap::SETTINGS.to_owned()])
        );
        for call in [
            Call::Status,
            Call::Keys,
            Call::KeyCreate,
            list(None, None),
            Call::Add(proto::VideoRef { a: "x".into() }),
        ] {
            let e = m.call(1, call).await.unwrap_err();
            assert_eq!(e.code, ErrorCode::Unavailable);
        }
        assert!(m.call(1, Call::SettingsGet).await.is_ok());
        m.shutdown().await;
    }
}
