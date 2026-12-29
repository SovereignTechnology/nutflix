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
//! - **The published record** is the library's ([`library::PUBLISHED_FILE`], beside its
//!   `kept.json`): a `publish` records the address and the files of its hash list before it
//!   copies them into the store, and the library's `remove` keeps to it.
//! - **The settings file holds settings a node started on.** A `settings.set` that restarts
//!   writes the new file beside the old one first, and puts it in its place only once the
//!   node started on it: a stop or a crash in between leaves the old file, which the next
//!   start reads (§4.5). The file is `node-settings.json`, the node's alone: the desktop
//!   viewer's `settings.json` may sit beside it, and neither reads the other's.
//! - **A stop is final.** From [`Manager::stop`] on, no restart starts a daemon or puts new
//!   settings in place: one under way ends at its next step, answered `unavailable`, and the
//!   old file stays. [`Manager::shutdown`] waits for it to end, so when it returns the
//!   settings file and the daemon are as they stay (§4.10).
//! - **A restart finds the old node's addresses free.** The old daemon is stopped, which
//!   closes what it listens on, and the new one is started only once nothing holds the old
//!   one any more and every fixed address it bound can be bound again, waiting at most
//!   [`RELEASE_WAIT`].
//! - **The state directory and its files are the user's alone**: the directory is made
//!   0700, and `node-settings.json`, `kept.json` and `published.json` are written 0600.
//!
//! Every call to the library and the daemon is made here, in the methods below, and through
//! nothing else: a change to either one's interface touches this file only.

use std::collections::{BTreeMap, VecDeque};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::{Duration, Instant};

use nfx_proto::beacon::parse_a_tag;
use nostr_sdk::prelude::Keys;
use tokio::sync::watch;

use super::proto::{
    self, AddOk, Call, Done, ErrorBody, ErrorCode, Found, HelloOk, KeyCreateOk, KeysOk, ListOk,
    LookupOk, PathKind, Peer, PublishOk, PublishStatusOk, RemoveOk, Route, RoutesOk, Settings,
    SettingsGetOk, SettingsPatch, SettingsSetOk, SourcesOk, State, StatusOk, Video, cap, setting,
};
use super::server::{self, Answer, Handler, answer};
use super::settings::{self, Stored};
use crate::Result;
use crate::daemon::{Config, Daemon, VideoState};
use crate::keep::{self, Reason as Kept};
use crate::key::KeyDir;
use crate::library::{self, Library, LibraryError, Listed};
use crate::package::{self, ImportError};
use crate::publish::{About, sign_package};

/// The library's list, in the node's state directory.
pub use crate::library::KEPT_FILE;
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
/// How long a restart waits for the daemon it stopped to be let go of (a read under way holds
/// it, a `lookup` up to [`library::LOOKUP_WAIT`]) and for the fixed addresses it bound to be
/// free, before it starts the next one anyway.
pub const RELEASE_WAIT: Duration = Duration::from_secs(15);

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
    /// Held by a `settings.set` from its checks to its end, and by [`Manager::shutdown`] from
    /// when one has ended; when the last one that wrote the settings did.
    setting: tokio::sync::Mutex<Option<Instant>>,
    /// Turns true when the node stops ([`Manager::stop`]): no restart starts a daemon or
    /// puts new settings in place after that.
    stopping: watch::Sender<bool>,
    /// Each connection's `list` revision.
    revs: Mutex<Revs>,
    /// The most videos on a `list` page: [`proto::LIST_PAGE`].
    page: usize,
    /// Signs `list` cursors: one the node did not make is refused.
    cursor_key: [u8; 32],
    attempts: Mutex<Attempts>,
    /// Held by a `key.create`, from its count to its key.
    creating: tokio::sync::Mutex<()>,
    /// Turns true when the daemon could not be started again at all.
    broken: watch::Sender<bool>,
    /// Set when the node stops: a `publish` still copying a package stops at its next file
    /// or chunk ([`package::import`]).
    cut: Arc<AtomicBool>,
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

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

fn refused(code: ErrorCode) -> ErrorBody {
    ErrorBody::new(code)
}

/// A library refusal as the client is told it: its code and the parameter it names. Its text
/// goes to stderr when the node failed or the video is at fault, and never to the client.
fn from_library(method: &str, e: &LibraryError) -> ErrorBody {
    if e.code() == ErrorCode::Internal || matches!(e, LibraryError::Broken(_)) {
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
    /// Read the settings and the library, with its record of what was published, from the
    /// node's state directory (`base.state`, or the store's default), open its key directory,
    /// and start the daemon on `base` and those settings. `base` is what the command line
    /// set; `pinned`, which of the settings it fixed.
    pub async fn start(base: Config, pinned: Pinned) -> Result<Arc<Self>> {
        let state = state_dir(&base);
        make_state(&state)?;
        let keys = KeyDir::open(&state.join(KEYS_DIR))?;
        let settings = Stored::load(&state.join(settings::FILE))?;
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
            stopping: watch::channel(false).0,
            revs: Mutex::new(Revs::default()),
            page: proto::LIST_PAGE,
            cursor_key: Keys::generate().secret_key().to_secret_bytes(),
            attempts: Mutex::new(Attempts::default()),
            creating: tokio::sync::Mutex::new(()),
            broken: watch::channel(false).0,
            cut: Arc::new(AtomicBool::new(false)),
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

    /// The node stops: from here on no `settings.set` starts a daemon or puts new settings in
    /// place, and one under way ends at its next step, answered `unavailable`, with the old
    /// settings file left (§4.10). Requests that restart nothing run on. `run` calls this
    /// before it waits for the requests running; [`Manager::shutdown`] calls it first too.
    pub fn stop(&self) {
        self.stopping.send_replace(true);
    }

    fn is_stopping(&self) -> bool {
        *self.stopping.borrow()
    }

    /// Returns once the node stops ([`Manager::stop`]).
    async fn stopped(&self) {
        let mut stopping = self.stopping.subscribe();
        let _ = stopping.wait_for(|s| *s).await;
    }

    /// Stop the node for good ([`Manager::stop`]), wait for a `settings.set` under way to end
    /// (at its next step: it starts no daemon and puts no file in place any more, and one
    /// that is putting its file in place finishes), then stop the daemon. When this returns,
    /// the settings file and the daemon are as they stay, whatever still runs of a request
    /// the stop cut off.
    pub async fn shutdown(&self) {
        self.stop();
        // Held to the end: no `settings.set` runs from here on.
        let _settings = self.setting.lock().await;
        let daemon = lock(&self.node).daemon.take();
        if let Some(daemon) = daemon {
            daemon.shutdown().await;
        }
    }

    /// The node stops: a `publish` copying a package gives up at its next file, or at the
    /// next mebibyte of one, and what it copied so far stays (§4.9). Nothing else changes.
    pub fn cut_off(&self) {
        self.cut.store(true, Ordering::Relaxed);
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

    /// The settings in force: the command line's where it fixed them, else the file's. A
    /// relay of the command line's is reported without its user info, query and fragment
    /// ([`settings::shown`]).
    fn settings_now(&self) -> Settings {
        let stored = lock(&self.node).settings.clone();
        Settings {
            relays: if self.pinned.relays {
                self.base
                    .relays
                    .iter()
                    .filter_map(|u| settings::shown(u.as_str()))
                    .collect()
            } else {
                stored.relays
            },
            iroh_relays: if self.pinned.iroh_relays {
                self.base
                    .iroh_relays
                    .iter()
                    .filter_map(|u| settings::shown(&u.to_string()))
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
        // Sharing off, the library's videos are not started: neither fetched nor seeded. Either
        // way the library learns which videos the command line names, and leaves them to it.
        if stored.seeding {
            self.library.configure(&mut cfg);
        } else {
            self.library.configure(&mut Config {
                seed: cfg.seed.clone(),
                fetch: cfg.fetch.clone(),
                pull: cfg.pull.clone(),
                ..Config::default()
            });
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
        // The node stops: nothing changes any more, whenever the last change was.
        if self.is_stopping() {
            return Err(refused(ErrorCode::Unavailable));
        }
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
                if url.parse::<iroh::RelayUrl>().is_err() {
                    return invalid(setting::IROH_RELAYS);
                }
                // A stop does not wait for a name to resolve.
                let public = tokio::select! {
                    public = settings::resolves_public(&parsed) => public,
                    () = self.stopped() => return Err(refused(ErrorCode::Unavailable)),
                };
                if !public {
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
            save_off(new.clone(), path)
                .await
                .map_err(|e| failed("settings.set", &e))?;
            self.library.set_cap(new.cap_bytes);
            lock(&self.node).settings = new;
            *last = Some(Instant::now());
            return answer(&SettingsSetOk { restarted: false });
        }
        // Taken from every other call, unless a change still runs on it or the node stops.
        let old_daemon = {
            let mut node = lock(&self.node);
            if node.busy > 0 || self.is_stopping() {
                return Err(refused(ErrorCode::Unavailable));
            }
            node.daemon.take()
        };
        let Some(old_daemon) = old_daemon else {
            return Err(refused(ErrorCode::Unavailable));
        };
        // Written beside the old file now, and put in its place only once a node started on
        // it: the file a start reads always holds settings a node started on. A stop or a
        // crash before then leaves the old one.
        let staged = match stage_off(new.clone(), path).await {
            Ok(staged) => staged,
            Err(e) => {
                lock(&self.node).daemon = Some(old_daemon);
                return Err(failed("settings.set", &e));
            }
        };
        *last = Some(Instant::now());
        self.stop_daemon(old_daemon).await;
        // The node stops (§4.10): from here on nothing is started, and the new file, dropped
        // with `staged`, never takes the old one's place.
        let cut_short = || {
            crate::status!("control: settings: the node stops, so it keeps the old ones");
            Err(refused(ErrorCode::Unavailable))
        };
        if self.is_stopping() {
            return cut_short();
        }
        crate::status!("control: settings: starting the node again");
        // A start a stop cuts off is dropped: what it made goes as a failed start's does.
        let started = tokio::select! {
            started = self.start_daemon(&new) => started,
            () = self.stopped() => return cut_short(),
        };
        let started = match started {
            // Started as the node stopped: stopped again, before the file is put in place.
            Ok(daemon) if self.is_stopping() => {
                daemon.shutdown().await;
                return cut_short();
            }
            // A stop that comes past this check finds the file put in place: `shutdown`
            // waits for this call to end, then stops the node it installs.
            Ok(daemon) => match commit_off(staged).await {
                Ok(()) => Some(daemon),
                Err(e) => {
                    crate::status!(
                        "control: settings: the node started on them, but they could not be \
                         written, so it goes back to the old ones: {e}"
                    );
                    self.stop_daemon(daemon).await;
                    None
                }
            },
            Err(e) => {
                crate::status!("control: settings: the node did not start on them: {e}");
                drop(staged);
                // What the failed start bound is let go of in its own time.
                self.settle(None).await;
                None
            }
        };
        if let Some(daemon) = started {
            self.library.finish_left(&daemon).await;
            self.library.set_cap(new.cap_bytes);
            let mut node = lock(&self.node);
            node.settings = new;
            node.daemon = Some(daemon);
            return answer(&SettingsSetOk { restarted: true });
        }
        // Nothing changed: the old file, never replaced, and a node on it, unless the node
        // stops. Then none is started, and the answer is the stop's (§4.10), not the failure's.
        if self.is_stopping() {
            return cut_short();
        }
        let back = tokio::select! {
            back = self.start_daemon(&old) => back,
            () = self.stopped() => return cut_short(),
        };
        match back {
            Ok(daemon) if self.is_stopping() => daemon.shutdown().await,
            // A stop that comes past this check waits for this call to end, then stops it.
            Ok(daemon) => {
                self.library.finish_left(&daemon).await;
                lock(&self.node).daemon = Some(daemon);
                return Err(ErrorBody::about(ErrorCode::Internal, "settings"));
            }
            Err(e) => {
                crate::status!("control: settings: nor on the old ones, so it stops: {e}");
                self.broken.send_replace(true);
            }
        }
        if self.is_stopping() {
            return cut_short();
        }
        Err(ErrorBody::about(ErrorCode::Internal, "settings"))
    }

    /// Stop `daemon`, let go of it, and wait until it is let go of everywhere and its fixed
    /// addresses are free ([`Manager::settle`]).
    async fn stop_daemon(&self, daemon: Arc<Daemon>) {
        daemon.shutdown().await;
        let gone = Arc::downgrade(&daemon);
        drop(daemon);
        self.settle(Some(gone)).await;
    }

    /// Wait, at most [`RELEASE_WAIT`], until nothing holds the daemon `gone` any more (iroh
    /// closes its sockets only then) and every fixed address a daemon on the command line
    /// binds can be bound again: one stopped, or a start that failed part way, has let go of
    /// them all. Past the wait the next start goes ahead, and fails if one is still taken.
    async fn settle(&self, gone: Option<Weak<Daemon>>) {
        let fixed = fixed_addrs(&self.base);
        let by = tokio::time::Instant::now() + RELEASE_WAIT;
        loop {
            // The node stops: no start follows, so nothing is waited for.
            if self.is_stopping() {
                return;
            }
            let held = gone.as_ref().is_some_and(|g| g.strong_count() > 0);
            if !held && fixed.iter().all(bindable) {
                return;
            }
            if tokio::time::Instant::now() >= by {
                crate::status!(
                    "control: settings: {} after {} s; starting the node anyway",
                    if held {
                        "the node stopped is still held"
                    } else {
                        "an address it bound is still taken"
                    },
                    RELEASE_WAIT.as_secs()
                );
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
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

    /// `remove` (§4.8). The library refuses `delete_files` for a video this node published,
    /// and never deletes a file its record of what was published names.
    async fn remove(&self, asked: proto::Remove) -> Answer {
        let (daemon, _busy) = self.changing()?;
        let deleted = self
            .library
            .remove(&daemon, &asked.a, asked.delete_files)
            .await
            .map_err(|e| from_library("remove", &e))?;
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
        let dir = PathBuf::from(&asked.package);
        let inspected = match tokio::task::spawn_blocking(move || package::inspect(&dir)).await {
            Ok(Ok(inspected)) => inspected,
            Ok(Err(ImportError::Refused(why))) => {
                crate::status!("control: publish: {why}");
                return Err(invalid("package"));
            }
            Ok(Err(ImportError::Store(e))) => return Err(failed("publish", &e)),
            Ok(Err(ImportError::Cut)) => return Err(refused(ErrorCode::Unavailable)),
            Err(e) => return Err(failed("publish", &e)),
        };
        let a = format!(
            "{}:{}:{}",
            nfx_proto::KIND_MANIFEST,
            creator.public_key().to_hex(),
            inspected.video()
        );
        if self.library.pinned(&a) {
            return Err(refused(ErrorCode::Pinned));
        }
        if !self.library.has_room_for(&a) {
            return Err(refused(ErrorCode::OverCap));
        }
        // Recorded before its files are copied in: a `remove` never deletes one of them from
        // here on, and one running now ends first. Recorded for good, though this goes no
        // further (the record only grows).
        self.library
            .record_published(&a, inspected.files())
            .await
            .map_err(|e| failed("publish", &e))?;
        let store = daemon.store().clone();
        let cut = Arc::clone(&self.cut);
        let copied =
            tokio::task::spawn_blocking(move || package::import(inspected, &store, &cut)).await;
        let imported = match copied {
            Ok(Ok(imported)) => imported,
            Ok(Err(package::ImportFailed { error, added })) => {
                let told = match error {
                    // The node stops: what was copied stays, recorded above (§4.9).
                    ImportError::Cut => {
                        crate::status!("control: publish: cut off, the node stops");
                        return Err(refused(ErrorCode::Unavailable));
                    }
                    ImportError::Refused(why) => {
                        crate::status!("control: publish: {why}");
                        invalid("package")
                    }
                    ImportError::Store(e) => failed("publish", &e),
                };
                self.forget_added(&daemon, added).await;
                return Err(told);
            }
            Err(e) => return Err(failed("publish", &e)),
        };
        let about = About {
            title: &asked.title,
            description: asked.description.as_deref().unwrap_or_default(),
            alt: asked.alt.as_deref(),
            tags: &asked.tags,
        };
        let told = match sign_package(&creator, &imported.package, about).await {
            Ok((event, manifest)) if manifest.a_tag() == a => {
                match daemon.relays().publish(&event).await {
                    Ok(n) => Ok((n, manifest)),
                    Err(e) => {
                        crate::status!("control: publish: no relay took it: {e}");
                        Err(refused(ErrorCode::Unavailable))
                    }
                }
            }
            Ok(_) => Err(failed("publish", &"signed for another address")),
            Err(e) => {
                crate::status!("control: publish: no manifest could be made of it: {e}");
                Err(invalid("package"))
            }
        };
        let (accepted, manifest) = match told {
            Ok(sent) => sent,
            Err(told) => {
                self.forget_added(&daemon, imported.added).await;
                return Err(told);
            }
        };
        // Out already: a refusal now (an `add` took the last place since the check above)
        // would say nothing was sent. The client hears `internal`; stderr says what is out.
        // Its files stay, and stay recorded.
        if let Err(e) = self.library.keep_published(&daemon, &manifest).await {
            crate::status!(
                "control: publish:{} went out to {accepted} relays but is not kept",
                server::address(&a)
            );
            return Err(failed("publish", &e));
        }
        Ok(PublishOk {
            a,
            relays: count(accepted),
        })
    }

    /// Take a failed publish's files back out of the store: those it copied in, but any a
    /// video kept here or a revision the node holds names, and none at all while what the
    /// node published is not all known ([`Library::forget_added`]).
    async fn forget_added(&self, daemon: &Daemon, added: Vec<String>) {
        self.library
            .forget_added(daemon.store().clone(), || daemon.held_roots(), added)
            .await;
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

/// Make the state directory `dir` if it is missing: its parents as any directory, and itself
/// 0700 on Unix, the user's alone. One that is there is left as it is: `run --control` checks
/// it ([`super::run`]).
fn make_state(dir: &Path) -> std::io::Result<()> {
    if dir.is_dir() {
        return Ok(());
    }
    if let Some(parent) = dir.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt as _;
        builder.mode(0o700);
    }
    match builder.create(dir) {
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && dir.is_dir() => Ok(()),
        made => made,
    }
}

/// [`Stored::save`], off the runtime.
async fn save_off(stored: Stored, path: PathBuf) -> std::io::Result<()> {
    tokio::task::spawn_blocking(move || stored.save(&path))
        .await
        .map_err(std::io::Error::other)?
}

/// [`Stored::stage`], off the runtime.
async fn stage_off(stored: Stored, path: PathBuf) -> std::io::Result<keep::Staged> {
    tokio::task::spawn_blocking(move || stored.stage(&path))
        .await
        .map_err(std::io::Error::other)?
}

/// [`keep::Staged::commit`], off the runtime. In place but perhaps not for good (the directory
/// could not be synced) is in place: what every reader finds now, so not an error.
async fn commit_off(staged: keep::Staged) -> std::io::Result<()> {
    match tokio::task::spawn_blocking(move || staged.commit())
        .await
        .map_err(std::io::Error::other)?
    {
        Err(e) if keep::renamed(&e) => {
            crate::status!("control: settings: {e}");
            Ok(())
        }
        committed => committed,
    }
}

/// The addresses of fixed port a daemon on `cfg` binds, `true` for TCP: what a restart waits
/// to be free ([`Manager::settle`]). A port of 0 is any port, and never waited for.
fn fixed_addrs(cfg: &Config) -> Vec<(bool, SocketAddr)> {
    let udp = [cfg.iroh_bind, cfg.bridge, cfg.mesh_bind, cfg.stun];
    let tcp = [cfg.embed_tracker, cfg.embed_relay, cfg.origin];
    udp.into_iter()
        .map(|a| (false, a))
        .chain(tcp.into_iter().map(|a| (true, a)))
        .filter_map(|(tcp, a)| a.filter(|a| a.port() != 0).map(|a| (tcp, a)))
        .collect()
}

/// Whether `addr` can be bound now: bound and let go of at once. A TCP listener is bound as the
/// daemon binds one, past a closed connection's wait.
fn bindable(&(tcp, addr): &(bool, SocketAddr)) -> bool {
    if tcp {
        std::net::TcpListener::bind(addr).is_ok()
    } else {
        std::net::UdpSocket::bind(addr).is_ok()
    }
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
/// A video's state as `list` reports it, and its `detail`: one of [`proto::detail`]'s texts,
/// never the cause in full (it may name a path, a relay or a peer; stderr has it).
fn state(s: &VideoState) -> (State, Option<&'static str>) {
    match s {
        VideoState::Resolving => (State::Resolving, None),
        VideoState::Fetching => (State::Fetching, None),
        VideoState::Seeding => (State::Seeding, None),
        VideoState::Serving => (State::Serving, None),
        VideoState::Deleted => (State::Deleted, None),
        VideoState::Unannounced(_) => (State::Unannounced, Some(proto::detail::NO_BEACON)),
        VideoState::AwaitingRelay(_) => (State::AwaitingRelay, Some(proto::detail::AWAITING_RELAY)),
        VideoState::Failed(_) => (State::Failed, Some(proto::detail::FAILED)),
    }
}

/// A library video as `list` reports it. One the node runs nothing for (sharing is off, or
/// it is kept in part) is `unannounced`, and says why.
fn video(v: &Listed, seeding: bool) -> Video {
    let (state, detail) = match &v.state {
        Some(s) => state(s),
        None if !seeding => (State::Unannounced, Some(proto::detail::SHARING_OFF)),
        None => (State::Unannounced, Some(proto::detail::NOT_STARTED)),
    };
    Video {
        a: v.a.clone(),
        title: v.title.clone(),
        state,
        detail: detail.map(str::to_owned),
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
        sent: Some(v.sent),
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
        node_seeding(name, n, seeding, &[]).await
    }

    /// [`node`], whose command line also seeds the videos `named` (by their place).
    async fn node_seeding(
        name: &str,
        n: usize,
        seeding: bool,
        named: &[usize],
    ) -> (Manager, Vec<String>) {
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
            seed: named.iter().map(|i| addresses[*i].clone()).collect(),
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
            sent: Some(u64::MAX),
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

    /// A video the node's command line names is the command line's, with sharing off too: the
    /// library learns which at the start, and a pause or a removal of it is `pinned` and
    /// changes nothing. Another video of the library is not.
    #[tokio::test]
    async fn a_video_the_command_line_names_is_pinned_with_sharing_off_too() {
        let (m, a) = node_seeding("pinned-off", 2, false, &[0]).await;
        let kept = m.state.join(KEPT_FILE);
        let before = std::fs::read(&kept).unwrap();
        let remove = |delete_files| {
            Call::Remove(proto::Remove {
                a: a[0].clone(),
                delete_files,
            })
        };
        for call in [
            Call::Pause(proto::VideoRef { a: a[0].clone() }),
            remove(false),
            remove(true),
        ] {
            let e = m.call(1, call).await.unwrap_err();
            assert_eq!(e, ErrorBody::new(ErrorCode::Pinned));
        }
        assert_eq!(std::fs::read(&kept).unwrap(), before, "nothing changed");
        m.call(1, Call::Pause(proto::VideoRef { a: a[1].clone() }))
            .await
            .unwrap();
        m.shutdown().await;
    }

    /// While the files of a video this node published are not known (the record marks them so
    /// and the hash list is not here), and while the record cannot be read, `remove` with its
    /// files answers `internal` and changes nothing: not `denied`, which says the video is a
    /// published one, nor `not_found`. A removal that needs no record goes ahead.
    #[tokio::test]
    async fn a_removal_with_files_changes_nothing_while_published_files_are_unknown() {
        let (m, a) = node("files-unknown", 2, false).await;
        let kept = m.state.join(KEPT_FILE);
        let record = m.state.join(library::PUBLISHED_FILE);
        let root = "ab".repeat(32);
        let unknown = serde_json::json!({
            "videos": { a[1].clone(): [root.clone()] },
            "files_unknown": [root],
        });
        std::fs::write(&record, unknown.to_string()).unwrap();
        let before = std::fs::read(&kept).unwrap();
        let remove = |delete_files| {
            Call::Remove(proto::Remove {
                a: a[0].clone(),
                delete_files,
            })
        };
        let e = m.call(1, remove(true)).await.unwrap_err();
        assert_eq!(e, ErrorBody::new(ErrorCode::Internal));
        std::fs::write(&record, b"[]").unwrap();
        let e = m.call(1, remove(true)).await.unwrap_err();
        assert_eq!(e, ErrorBody::new(ErrorCode::Internal));
        assert_eq!(std::fs::read(&kept).unwrap(), before, "nothing changed");
        let shown = listed(&m, 1, list(None, None)).await;
        assert!(
            shown.videos.iter().flatten().all(|v| !v.paused),
            "{shown:?}"
        );
        m.call(1, remove(false)).await.unwrap();
        assert_eq!(
            addresses(&listed(&m, 1, list(None, None)).await),
            [a[1].clone()]
        );
        m.shutdown().await;
    }

    /// A video's `detail` is one of the fixed texts, never the cause in full, which may name
    /// a path, a relay or a peer.
    #[test]
    fn a_detail_is_one_of_the_fixed_texts_and_never_the_cause() {
        let (pass, _) = settings::tests::made_up();
        let cause = format!("wss://user:{pass}@relay.example.org refused /home/someone/store");
        for s in [
            VideoState::Unannounced(cause.clone()),
            VideoState::AwaitingRelay(cause.clone()),
            VideoState::Failed(cause),
        ] {
            let detail = state(&s).1.unwrap();
            assert!(proto::detail::ALL.contains(&detail), "{detail}");
        }
        for text in proto::detail::ALL {
            assert!(text.chars().count() <= proto::limit::DETAIL);
        }
    }

    /// The state directory a node makes is its user's alone, and so is each file it writes
    /// there; a relay the command line fixed is echoed without what may carry a token.
    #[tokio::test]
    async fn the_state_is_the_user_s_alone_and_a_pinned_relay_echoes_no_token() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = scratch("modes");
        let state = dir.join("deep").join("state");
        let cfg = Config {
            keys: Some(Keys::generate()),
            store: dir.join("store"),
            state: Some(state.clone()),
            no_portmapper: true,
            ..Config::default()
        };
        let mut m = Arc::into_inner(Manager::start(cfg, Pinned::default()).await.unwrap()).unwrap();
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&state), 0o700);
        let cap = SettingsPatch {
            cap_bytes: Some(1 << 30),
            ..SettingsPatch::default()
        };
        let set = Call::SettingsSet(proto::SettingsSet { settings: cap });
        m.call(1, set).await.unwrap();
        assert_eq!(mode(&state.join(settings::FILE)), 0o600);
        let a = address(&Keys::generate().public_key().to_hex(), 1);
        m.library
            .record_published(&a, [format!("{:064x}", 7)])
            .await
            .unwrap();
        assert_eq!(mode(&state.join(library::PUBLISHED_FILE)), 0o600);

        m.pinned = Pinned {
            relays: true,
            iroh_relays: true,
        };
        let (pass, token) = settings::tests::made_up();
        m.base.relays = vec![
            format!("wss://user:{pass}@relay.example.org/nfx?token={token}"),
            "ws://127.0.0.1:7777".into(),
        ];
        m.base.iroh_relays = vec![
            format!("https://user:{pass}@iroh.example.org/?t={token}")
                .parse()
                .unwrap(),
        ];
        let got: proto::SettingsGetOk =
            serde_json::from_value(m.call(1, Call::SettingsGet).await.unwrap()).unwrap();
        assert_eq!(
            got.settings.relays,
            ["wss://relay.example.org/nfx", "ws://127.0.0.1:7777"]
        );
        assert_eq!(got.settings.iroh_relays, ["https://iroh.example.org/"]);
        m.shutdown().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The settings file holds settings a node started on: a restart cut off before its new
    /// node started (here the call is dropped while it waits for the old node, still held, to
    /// be let go of; a crash would be the same) leaves the old file, and the next start reads
    /// it.
    #[tokio::test]
    async fn a_restart_cut_off_before_its_node_started_leaves_the_old_settings() {
        let (m, _) = node("staged", 0, true).await;
        let path = m.state.join(settings::FILE);
        let held = m.daemon().unwrap();
        let off = SettingsPatch {
            seeding: Some(false),
            ..SettingsPatch::default()
        };
        let set = Call::SettingsSet(proto::SettingsSet { settings: off });
        assert!(
            tokio::time::timeout(Duration::from_secs(2), m.call(1, set))
                .await
                .is_err(),
            "the restart waits for the old node"
        );
        assert!(Stored::load(&path).unwrap().seeding, "the old file stays");
        let left = std::fs::read_dir(&m.state)
            .unwrap()
            .filter(|e| {
                e.as_ref()
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .contains(".tmp-")
            })
            .count();
        assert_eq!(left, 0, "a staged file dropped is removed");
        drop(held);
        let cfg = m.base.clone();
        drop(m);
        let again = Manager::start(cfg, Pinned::default()).await.unwrap();
        assert!(again.settings_now().seeding, "started on the old settings");
        again.shutdown().await;
    }

    /// A stop is final (§4.10): a restart under way when the node stops (here it waits for
    /// the old node, still held, to be let go of) starts no node, puts no file in place and
    /// answers `unavailable`, and `shutdown` returns only once it has ended. Nothing changes
    /// after, when the old node is let go of; a `settings.set` after the stop is refused.
    #[tokio::test]
    async fn a_stop_during_a_restart_starts_nothing_and_leaves_the_old_settings() {
        let (m, _) = node("stop-restart", 0, true).await;
        let m = Arc::new(m);
        let path = m.state.join(settings::FILE);
        let before = std::fs::read(&path).unwrap();
        let held = m.daemon().unwrap();
        let off = SettingsPatch {
            seeding: Some(false),
            ..SettingsPatch::default()
        };
        let set = Call::SettingsSet(proto::SettingsSet { settings: off });
        let restart = tokio::spawn({
            let m = Arc::clone(&m);
            async move { m.call(1, set).await }
        });
        // Until the restart has taken the node, and a while into its wait for the old one.
        let by = tokio::time::Instant::now() + Duration::from_secs(10);
        while m.daemon().is_some() {
            assert!(tokio::time::Instant::now() < by, "the restart never began");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(!restart.is_finished(), "the restart waits for the old node");

        tokio::time::timeout(Duration::from_secs(10), m.shutdown())
            .await
            .expect("the stop ends the restart at its next step");
        assert!(restart.is_finished(), "ended before the stop returned");
        let answered = restart.await.unwrap();
        assert_eq!(
            answered.unwrap_err(),
            ErrorBody::new(ErrorCode::Unavailable)
        );
        let unchanged = |what: &str| {
            assert_eq!(std::fs::read(&path).unwrap(), before, "{what}");
            assert!(m.daemon().is_none(), "{what}: no node replaces the old one");
            let staged = std::fs::read_dir(&m.state)
                .unwrap()
                .filter(|e| {
                    e.as_ref()
                        .unwrap()
                        .file_name()
                        .to_string_lossy()
                        .contains(".tmp-")
                })
                .count();
            assert_eq!(staged, 0, "{what}: the staged file is removed");
        };
        unchanged("at the stop");
        assert!(!*m.broken().borrow(), "a stop is not a node that broke");
        // The old node let go of: nothing was left waiting for it.
        drop(held);
        tokio::time::sleep(Duration::from_millis(300)).await;
        unchanged("after");
        let cap = SettingsPatch {
            cap_bytes: Some(2 << 30),
            ..SettingsPatch::default()
        };
        let set = Call::SettingsSet(proto::SettingsSet { settings: cap });
        let e = m.call(1, set).await.unwrap_err();
        assert_eq!(e, ErrorBody::new(ErrorCode::Unavailable));
        unchanged("a change after the stop");
        let cfg = m.base.clone();
        let dir = m.state.parent().unwrap().to_path_buf();
        let again = Manager::start(cfg, Pinned::default()).await.unwrap();
        assert!(again.settings_now().seeding, "started on the old settings");
        again.shutdown().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A stop is the answer of a restart it cuts off wherever that is, the way back to the old
    /// settings included: `unavailable`, not the failure of the new ones. Here the new
    /// settings start no node (an embedded relay with nothing to serve), and the start on the
    /// old ones waits for an iroh relay that is not there when the stop comes.
    #[tokio::test]
    async fn a_stop_on_the_way_back_to_the_old_settings_answers_unavailable() {
        let (m, a) = node("stop-back", 1, false).await;
        let dir = m.state.parent().unwrap().to_path_buf();
        let mut cfg = m.base.clone();
        m.shutdown().await;
        // Sharing on: the embedded relay below then has the library's video to serve.
        Stored {
            seeding: true,
            ..Stored::default()
        }
        .save(&m.state.join(settings::FILE))
        .unwrap();
        drop(m);
        cfg.embed_relay = Some("127.0.0.1:0".parse().unwrap());
        cfg.iroh_relays = vec!["https://127.0.0.1:1/".parse().unwrap()];
        let pinned = Pinned {
            relays: false,
            iroh_relays: true,
        };
        let m = Manager::start(cfg, pinned).await.unwrap();
        assert!(m.library.root(&a[0]).is_some());
        let path = m.state.join(settings::FILE);
        let before = std::fs::read(&path).unwrap();
        let off = SettingsPatch {
            seeding: Some(false),
            ..SettingsPatch::default()
        };
        let set = Call::SettingsSet(proto::SettingsSet { settings: off });
        let restart = tokio::spawn({
            let m = Arc::clone(&m);
            async move { m.call(1, set).await }
        });
        // The new settings fail at once; the old ones take ten seconds to go on without the
        // relay.
        let by = tokio::time::Instant::now() + Duration::from_secs(10);
        while m.daemon().is_some() {
            assert!(tokio::time::Instant::now() < by, "the restart never began");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        tokio::time::sleep(Duration::from_secs(3)).await;
        assert!(!restart.is_finished(), "on its way back");

        tokio::time::timeout(Duration::from_secs(5), m.shutdown())
            .await
            .expect("the stop ends the way back at once");
        assert_eq!(
            restart.await.unwrap().unwrap_err(),
            ErrorBody::new(ErrorCode::Unavailable)
        );
        assert!(m.daemon().is_none(), "no node was started");
        assert!(!*m.broken().borrow(), "a stop is not a node that broke");
        assert_eq!(std::fs::read(&path).unwrap(), before);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The desktop viewer keeps its own `settings.json`, and may run on the same directory:
    /// the node neither reads it (here it holds fields and a relay the node would refuse)
    /// nor writes it. Its own settings are `node-settings.json`.
    #[tokio::test]
    async fn a_viewer_s_settings_file_beside_the_node_s_is_left_alone() {
        let dir = scratch("viewer-settings");
        let state = dir.join("state");
        std::fs::create_dir_all(&state).unwrap();
        let viewer = state.join("settings.json");
        let theirs = br#"{"version": 1, "relays": ["ws://127.0.0.1:7777"], "share": true,
            "keep_notice_seen": true, "cap_gib": 5}"#;
        std::fs::write(&viewer, theirs).unwrap();
        let cfg = Config {
            keys: Some(Keys::generate()),
            store: dir.join("store"),
            state: Some(state.clone()),
            no_portmapper: true,
            ..Config::default()
        };
        let m = Manager::start(cfg, Pinned::default()).await.unwrap();
        assert_eq!(settings::FILE, "node-settings.json");
        let now = m.settings_now();
        assert!(
            now.relays.is_empty() && now.seeding,
            "the defaults: {now:?}"
        );
        assert_eq!(now.cap_bytes, keep::DEFAULT_CAP);
        let cap = SettingsPatch {
            cap_bytes: Some(3 << 30),
            ..SettingsPatch::default()
        };
        m.call(1, Call::SettingsSet(proto::SettingsSet { settings: cap }))
            .await
            .unwrap();
        assert_eq!(
            std::fs::read(&viewer).unwrap(),
            theirs,
            "the viewer's file stays"
        );
        let ours = Stored::load(&state.join(settings::FILE)).unwrap();
        assert_eq!(ours.cap_bytes, 3 << 30);
        m.shutdown().await;
        let _ = std::fs::remove_dir_all(&dir);
    }
}
