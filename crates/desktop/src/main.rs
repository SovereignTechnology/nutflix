//! The NFX desktop viewer (ADR 0008): `nutflixd`'s [`Daemon`] behind a Tauri 2 window.
//!
//! - **Resolve and fetch**: a manifest address (`a` tag) is resolved over the configured
//!   scoped relays; seeders come from verified beacons; bytes arrive over iroh and are
//!   re-anchored to sha256 before they are stored (NFX-05 §4, NFX-06 §2).
//! - **Play**: the page's hls.js reads `nfx://localhost/<root>/…` (Windows and Android:
//!   `http://nfx.localhost/…`), served by the daemon's internal origin. The origin
//!   re-verifies every file on read and pulls misses from the swarm, so playback starts
//!   before the whole video is here.
//! - **Keep and seed what is watched** (NFX-18, decision record 0110): with "Seed videos I
//!   watch" on, the default, a video played for a minute ([`KEEP_AFTER`]) is fetched whole
//!   in the renditions that played, and seeded while the app runs, and again after a restart
//!   (`kept.json`), always the revision that played: a new one by its creator is never
//!   fetched or seeded in its place without a new minute of play. With the hour's budget
//!   spent (NFX-18 §2.4), what played stays as far as it played and is neither fetched further
//!   nor seeded. While `kept.json` cannot be read, nothing is kept, let go or deleted. Seeding
//!   announces each kept video publicly, signed with this node's key and with this
//!   computer's public address, so the page says so once, and nothing is kept before the
//!   user has answered it. The switch stops all announcing at once; kept files stay. No
//!   address that is not public is ever announced (`public_addrs_only`), and the router is
//!   never asked to open a port. Videos are fetched from an iroh endpoint with a fresh key
//!   that serves nothing, never the one beacons name (NFX-18 §4: nutflixd's `keep_on_request`
//!   does that). Kept videos share a disk cap (20 GiB unless set): the least recently
//!   watched make room, never the one playing. A play that ends before the minute keeps
//!   nothing: its files go when the next play starts, or at the next start.
//! - **History**: what was watched, when, and where playback was, in `history.json` (at most
//!   [`keep::MAX_HISTORY`] videos), shown with each one's kept and seeding state. Removing a
//!   video from it deletes this computer's copy too. It never leaves this computer.
//! - **Seeder ratings, if you choose to** (NFX-16, read-only): with the user's npub and at
//!   least one general relay set, the node reads the user's follow and mute lists and the
//!   ratings of those they follow, and tries well-rated seeders first. Ratings only order
//!   pulls; they never exclude a seeder, and the app publishes nothing. Reading one's own
//!   lists tells those relays that this computer's address goes with that key, so it is
//!   **off by default**. Keys are taken as npubs only: 64 hex digits would let a pasted
//!   secret key pass for a public one.
//!
//! State lives in the app data directory: `node.key` (the node's Nostr key, mode 0600,
//! never printed), `settings.json` (relays, sharing, the notice, the cap, ratings),
//! `kept.json`, `history.json`, and `store/` (content by sha256).
//!
//! Test mode (`NUTFLIX_VIEWER_TEST` = `{"a", "relays", "iroh_relays", "share", "keep_after_s",
//! "rating_root", "general_relays"}` JSON, optional `NUTFLIX_VIEWER_DATA` = data directory):
//! the page plays that address by itself, reports each step on stdout as JSON lines and
//! exits with `RESULT PASS|FAIL`.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use http_body_util::BodyExt as _;
use nutflixd::daemon::{Config, Daemon, VideoState};
use nutflixd::keep::{self, Budget, FsStore, History, Kept, KeptVideo};
use nutflixd::key;
use serde::{Deserialize, Serialize};
use tauri::http::{Method, Response, StatusCode};
use tauri::{Manager, State};
use tokio::sync::{Mutex, RwLock};

/// How long a watch waits for a seeder (beacons republish every 60 s, NFX-03 §3).
const WATCH_TIMEOUT: Duration = Duration::from_secs(150);
/// Seconds of a video played before it is kept (NFX-18 §2.1).
const KEEP_AFTER: f64 = 60.0;
/// The settings file's format. A file without it is from before keeping, when sharing was
/// opt-in.
const SETTINGS_VERSION: u32 = 1;
const DEFAULT_CAP_GIB: u64 = keep::DEFAULT_CAP / keep::GIB;
/// The largest disk cap the page takes, in GiB.
const MAX_CAP_GIB: u64 = 1 << 20;
/// The data directory's variable under the viewer's old name. A setup that still sets it keeps
/// its node key and settings.
const OLD_DATA_ENV: &str = "NFX_DESKTOP_DATA"; // nfx-desktop's name; nutflix-viewer reads it too
/// Test mode's variable under the viewer's old name. It is not read: a start with only this one
/// set is refused, so an old harness fails at once and never runs as a normal start on the
/// saved settings.
const OLD_TEST_ENV: &str = "NFX_DESKTOP_TEST"; // nfx-desktop's name; nutflix-viewer refuses it

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Settings {
    /// [`SETTINGS_VERSION`] once written by a build that keeps.
    #[serde(default)]
    version: u32,
    /// Nostr scoped relays (NFX-04), `ws://` or `wss://`.
    relays: Vec<String>,
    /// The network's iroh relays (NFX-06 §1).
    iroh_relays: Vec<String>,
    /// Keep and seed what is watched (see the module docs). On unless the user turns it off.
    #[serde(default = "yes")]
    share: bool,
    /// The user has answered the notice of what seeding makes public (NFX-18 §6). Nothing
    /// is kept before.
    #[serde(default)]
    keep_notice_seen: bool,
    /// Disk space kept videos may take, in GiB.
    #[serde(default = "default_cap_gib")]
    cap_gib: u64,
    /// Seeder ratings (NFX-16): the user's key, as 64 hex digits. Unset: ratings are off.
    #[serde(default)]
    rating_root: Option<String>,
    /// More authors whose ratings count, as 64 hex digits.
    #[serde(default)]
    rating_trusted: Vec<String>,
    /// General Nostr relays the user's lists and the ratings are read from.
    #[serde(default)]
    general_relays: Vec<String>,
}

fn yes() -> bool {
    true
}

fn default_cap_gib() -> u64 {
    DEFAULT_CAP_GIB
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            version: SETTINGS_VERSION,
            relays: Vec::new(),
            iroh_relays: Vec::new(),
            share: true,
            keep_notice_seen: false,
            cap_gib: DEFAULT_CAP_GIB,
            rating_root: None,
            rating_trusted: Vec::new(),
            general_relays: Vec::new(),
        }
    }
}

impl Settings {
    /// Settings as read from a file. One written before keeping turns sharing on, whatever
    /// it said (off was only that build's default, and a user who chose it then could not
    /// be told apart), and shows the notice; one written since keeps the user's choice.
    fn upgraded(mut self) -> Self {
        if self.version < SETTINGS_VERSION {
            self.version = SETTINGS_VERSION;
            self.share = true;
            self.keep_notice_seen = false;
        }
        self
    }

    fn cap(&self) -> u64 {
        self.cap_gib.saturating_mul(keep::GIB)
    }

    /// Whether kept videos are seeded: sharing is on and the user has been told.
    fn seeding(&self) -> bool {
        self.share && self.keep_notice_seen
    }
}

/// The settings as the page sends them.
#[derive(Debug, Clone, Deserialize)]
struct SettingsForm {
    relays: Vec<String>,
    iroh_relays: Vec<String>,
    share: bool,
    cap_gib: u64,
    /// An npub, or empty.
    rating_root: String,
    rating_trusted: Vec<String>,
    general_relays: Vec<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
struct TestConfig {
    a: String,
    relays: Vec<String>,
    #[serde(default)]
    iroh_relays: Vec<String>,
    #[serde(default)]
    share: bool,
    /// Seconds played before a video is kept, in place of [`KEEP_AFTER`]: the e2e's clip is
    /// shorter than a minute.
    #[serde(default)]
    keep_after_s: Option<f64>,
    /// An npub, or empty.
    #[serde(default)]
    rating_root: String,
    #[serde(default)]
    general_relays: Vec<String>,
}

/// The video playing, from its watch until the next one.
#[derive(Debug, Clone)]
struct Play {
    a: String,
    /// The revision playing: a watch that returns another root at the same address begins
    /// another play.
    root: String,
    title: String,
    /// Whether keeping it is settled: it was kept already, or its minute has played.
    decided: bool,
    /// Why it was not kept, once that is settled.
    not_kept: Option<String>,
}

/// Why nothing is kept, let go or deleted while `kept.json` cannot be read.
const UNREADABLE: &str = "the list of kept videos (kept.json) cannot be read, so nothing is \
                          kept, let go or deleted until it can be";

/// What is kept and what was watched.
struct Library {
    /// `kept.json`, or `None` while it cannot be read: it may name videos whose files are
    /// here, so nothing is then kept, let go for good or deleted, and the file is never
    /// written over, until a read succeeds ([`Library::reload_kept`]).
    kept: Option<Kept>,
    history: History,
    budget: Budget,
    play: Option<Play>,
    /// Videos the node could not let go of, by address, with the root: their files stay,
    /// and letting go is tried again at the next removal, end of a play or settings change
    /// ([`retry_pending`]), or by removing the video again.
    pending: BTreeMap<String, String>,
    /// How often each address was removed: a watch begun before a removal records nothing.
    removals: BTreeMap<String, u64>,
    /// The number of the last watch asked for, and the watches under way (number, address).
    last_watch: u64,
    watching: BTreeMap<u64, String>,
}

impl Library {
    fn new(kept: Option<Kept>, history: History) -> Self {
        Self {
            kept,
            history,
            budget: Budget::default(),
            play: None,
            pending: BTreeMap::new(),
            removals: BTreeMap::new(),
            last_watch: 0,
            watching: BTreeMap::new(),
        }
    }

    /// Read `kept.json` again when it could not be read before. Whether the list is known.
    fn reload_kept(&mut self, dir: &Path) -> bool {
        if self.kept.is_none()
            && let Ok(kept) = Kept::load(&dir.join("kept.json"))
        {
            nutflixd::status!("nutflix-viewer: kept.json can be read again");
            self.kept = Some(kept);
        }
        self.kept.is_some()
    }

    /// The kept entry of `a`, when it is kept at the revision `root`.
    fn kept_at(&self, a: &str, root: &str) -> Option<&KeptVideo> {
        self.kept.as_ref()?.get(a).filter(|v| v.root == root)
    }

    /// The roots whose files stay: every kept video's, and the one playing.
    fn protected_roots(&self) -> Vec<&str> {
        let mut roots = self.kept.as_ref().map(Kept::roots).unwrap_or_default();
        roots.extend(self.play.as_ref().map(|p| p.root.as_str()));
        roots
    }

    /// Change the kept list and save it. When it cannot be saved nothing changed: an error.
    fn commit_kept(&mut self, dir: &Path, change: impl FnOnce(&mut Kept)) -> Result<(), String> {
        let kept = self.kept.as_mut().ok_or(UNREADABLE)?;
        let before = kept.clone();
        change(kept);
        if let Err(e) = kept.save(&dir.join("kept.json")) {
            *kept = before;
            return Err(format!("the list of kept videos could not be saved: {e}"));
        }
        Ok(())
    }

    fn save_history(&self, dir: &Path) -> std::io::Result<()> {
        self.history.save(&dir.join("history.json"))
    }
}

struct AppState {
    dir: PathBuf,
    pubkey: String,
    /// Held as `Arc` so a call (a watch can take 150 s) never holds the lock while it waits.
    daemon: RwLock<Option<Arc<Daemon>>>,
    settings: RwLock<Settings>,
    /// Taken after `daemon` and `settings` when a call needs them too, never before.
    library: Mutex<Library>,
    /// Held by whatever changes which node runs or what is kept: a settings change, the
    /// notice's answer, a decision to keep, a removal. One at a time, so that no node is
    /// started on a kept list a removal is changing. Taken first, before `daemon`.
    ops: Mutex<()>,
    /// The files the player was given, by root: what played, and so which renditions are
    /// kept. Only the playing video's are kept.
    served: StdMutex<BTreeMap<String, BTreeSet<String>>>,
    /// Seconds played before a video is kept.
    keep_after: f64,
    test: Option<TestConfig>,
}

impl AppState {
    fn settings_path(&self) -> PathBuf {
        self.dir.join("settings.json")
    }

    fn store_dir(&self) -> PathBuf {
        self.dir.join("store")
    }

    fn store(&self) -> Result<FsStore, String> {
        FsStore::open(self.store_dir()).map_err(|e| e.to_string())
    }

    /// A node for `settings`. While kept videos are seeded, each that is not `partial` is
    /// bound to its revision and renditions, and fetched first where the store lacks some of
    /// it (the app closed while it was). The roots it seeds.
    async fn start(
        &self,
        settings: &Settings,
        kept: &[KeptVideo],
    ) -> Result<(Arc<Daemon>, BTreeSet<String>), String> {
        let keys = key::load(&self.dir.join("node.key")).map_err(|e| e.to_string())?;
        let iroh_relays = parse_iroh_relays(settings)?;
        let (mut fetch, mut revisions, mut renditions) =
            (Vec::new(), BTreeMap::new(), BTreeMap::new());
        if settings.seeding() {
            for v in kept
                .iter()
                .filter(|v| !v.partial && nfx_proto::beacon::parse_a_tag(&v.a).is_ok())
            {
                fetch.push(v.a.clone());
                revisions.insert(v.a.clone(), v.root.clone());
                if let Some(ids) = &v.renditions {
                    renditions.insert(v.a.clone(), ids.clone());
                }
            }
        }
        let seeded = revisions.values().cloned().collect();
        let daemon = Daemon::start(Config {
            keys: Some(keys),
            store: self.store_dir(),
            relays: settings.relays.clone(),
            iroh_relays,
            internal_origin: true,
            fetch,
            revisions,
            renditions,
            // A watch only keeps when this app says so (`keep_playing`).
            seed_watched: settings.share,
            keep_on_request: true,
            // Neither watching nor keeping needs an inbound port, and what is announced
            // must not map the user's home network (NFX-18 §4).
            no_portmapper: true,
            public_addrs_only: true,
            rating_root: settings.rating_root.clone(),
            rating_trusted: settings.rating_trusted.clone(),
            general_relays: settings.general_relays.clone(),
            ..Config::default()
        })
        .await
        .map_err(|e| e.to_string())?;
        Ok((Arc::new(daemon), seeded))
    }

    /// The kept list within `cap` (a cap lowered while the app ran, or one saved before the
    /// list was): the videos that stay, and those that make room, the least recently watched,
    /// never the one playing. Nothing is changed yet ([`AppState::make_room`] does that).
    /// Nothing at all while `kept.json` cannot be read: no node is told of a kept video then.
    async fn within_cap(&self, cap: u64) -> (Vec<KeptVideo>, Vec<KeptVideo>) {
        let mut lib = self.library.lock().await;
        if !lib.reload_kept(&self.dir) {
            return (Vec::new(), Vec::new());
        }
        let protect: Vec<String> = lib.play.iter().map(|p| p.a.clone()).collect();
        let protect: Vec<&str> = protect.iter().map(String::as_str).collect();
        let Some(kept) = lib.kept.as_ref() else {
            return (Vec::new(), Vec::new());
        };
        let (evict, _) = kept.to_evict(cap, None, &protect);
        let stay = kept
            .videos()
            .iter()
            .filter(|v| !evict.iter().any(|e| e.a == v.a))
            .cloned()
            .collect();
        (stay, evict)
    }

    /// Take `evict` off the kept list, saved: what it took off. When the list cannot be
    /// saved, nothing: they stay kept, and make room at the next start.
    async fn make_room(&self, evict: Vec<KeptVideo>) -> Vec<KeptVideo> {
        if evict.is_empty() {
            return evict;
        }
        let mut lib = self.library.lock().await;
        match lib.commit_kept(&self.dir, |k| {
            for v in &evict {
                k.remove(&v.a);
            }
        }) {
            Ok(()) => evict,
            Err(e) => {
                nutflixd::status!("nutflix-viewer: making room under the cap: {e}");
                Vec::new()
            }
        }
    }

    /// Once a node runs: the iroh-blobs tags of the videos it does not seed (`seeded`) are
    /// dropped (a release cut short, a video that made room while no node ran, or sharing
    /// turned off), and the files of the videos that made room (`evicted`) are deleted.
    /// Run only while nothing else starts keeping (at start, or holding `ops`).
    async fn settle(
        &self,
        daemon: Option<&Daemon>,
        seeded: &BTreeSet<String>,
        evicted: &[KeptVideo],
    ) {
        if let Some(d) = daemon {
            match d.node().seeded_roots().await {
                Ok(roots) => {
                    for root in roots.difference(seeded) {
                        if let Err(e) = d.node().unseed(root).await {
                            nutflixd::status!("nutflix-viewer: untagging {root}: {e}");
                        }
                    }
                }
                Err(e) => nutflixd::status!("nutflix-viewer: listing seeded videos: {e}"),
            }
        }
        if evicted.is_empty() {
            return;
        }
        let Ok(store) = self.store() else {
            return;
        };
        let lib = self.library.lock().await;
        for v in evicted {
            logged(
                "deleting a video that made room",
                delete_unowned(&lib, &store, &v.root),
            );
        }
    }

    /// Start the node, then clear the store of what earlier plays left behind. The node's
    /// blobs database is open by then, so no other instance of the app uses this store.
    async fn boot(&self, settings: &Settings) -> Result<(), String> {
        if settings.relays.is_empty() {
            return Ok(());
        }
        // The saved cap first: what makes room is never started.
        let (stay, evict) = self.within_cap(settings.cap()).await;
        let (daemon, seeded) = self.start(settings, &stay).await?;
        *self.daemon.write().await = Some(daemon.clone());
        let evicted = self.make_room(evict).await;
        self.settle(Some(&*daemon), &seeded, &evicted).await;
        let lib = self.library.lock().await;
        if let Some(kept) = &lib.kept {
            let store = self.store()?;
            match keep::sweep(&store, &kept.roots()) {
                Ok(0) => {}
                Ok(n) => nutflixd::status!("nutflix-viewer: deleted {n} files no kept video uses"),
                Err(e) => nutflixd::status!("nutflix-viewer: sweeping the store: {e}"),
            }
        }
        Ok(())
    }

    /// Save `new`, then restart the node with it. The caller holds `ops`. The file is
    /// written first, so that no node ever runs on settings the file does not say (one that
    /// shares while the file says it does not). A node that cannot start on them leaves the
    /// old settings, written back, and their node; when they cannot be written back, no
    /// node runs.
    async fn apply(&self, new: Settings) -> Result<(), String> {
        let old = self.settings.read().await.clone();
        write_settings(&self.settings_path(), &new)?;
        *self.settings.write().await = new.clone();
        // Both nodes would open one store; stop the old one first. `shutdown` releases the
        // store even while a pending watch still holds the old daemon.
        let mut daemon = self.daemon.write().await;
        if let Some(old) = daemon.take() {
            old.shutdown().await;
        }
        // What a lower cap makes room for is never started; it goes once the node runs on
        // the new settings, and stays if they cannot run.
        let (stay, evict) = self.within_cap(new.cap()).await;
        let (started, seeded, evicted) = match self.start(&new, &stay).await {
            Ok((d, seeded)) => {
                *daemon = Some(d);
                (Ok(()), seeded, self.make_room(evict).await)
            }
            Err(e) => match write_settings(&self.settings_path(), &old) {
                Ok(()) => {
                    *self.settings.write().await = old.clone();
                    let all: Vec<KeptVideo> = stay.into_iter().chain(evict).collect();
                    let back = self.start(&old, &all).await.ok();
                    let seeded = back.as_ref().map(|b| b.1.clone()).unwrap_or_default();
                    *daemon = back.map(|b| b.0);
                    (Err(e), seeded, Vec::new())
                }
                Err(w) => (
                    Err(format!(
                        "{e}; the old settings could not be written back ({w}), so no node runs"
                    )),
                    BTreeSet::new(),
                    Vec::new(),
                ),
            },
        };
        let current = (*daemon).clone();
        drop(daemon);
        self.settle(current.as_deref(), &seeded, &evicted).await;
        // The video playing goes on from whichever node runs now.
        if let Some(d) = current {
            let playing = self.library.lock().await.play.as_ref().map(|p| p.a.clone());
            if let Some(a) = playing {
                tauri::async_runtime::spawn(async move {
                    if let Err(e) = d.watch(&a, WATCH_TIMEOUT).await {
                        nutflixd::status!("nutflix-viewer: watching again after a restart: {e}");
                    }
                });
            }
        }
        started
    }

    /// The running daemon, without holding the lock.
    async fn daemon(&self) -> Option<Arc<Daemon>> {
        self.daemon.read().await.clone()
    }

    /// What the player was given of the video `root`.
    fn served(&self, root: &str) -> BTreeSet<String> {
        self.served
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(root)
            .cloned()
            .unwrap_or_default()
    }

    /// NFX-05 §6 through the daemon's origin: verified bytes, misses pulled from the swarm.
    /// A file served under a video's root counts as played ([`AppState::served`]).
    async fn serve(&self, method: &Method, path: &str) -> Response<Vec<u8>> {
        let origin = self.daemon().await.and_then(|d| d.origin());
        let Some(origin) = origin else {
            return plain(StatusCode::SERVICE_UNAVAILABLE, "no node running");
        };
        let (parts, body) = origin.respond(method, path).await.into_parts();
        let bytes = body
            .collect()
            .await
            .map(|c| c.to_bytes().to_vec())
            .unwrap_or_default();
        if *method == Method::GET
            && parts.status.is_success()
            && let Some((root, sha)) = served_file(path)
        {
            self.served
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .entry(root.to_owned())
                .or_default()
                .insert(sha.to_owned());
        }
        Response::from_parts(parts, bytes)
    }
}

/// `/<root>/<sha256>.<ext>`, the path the player asks a video's files by: the root and the
/// file's sha256. The extension is one the origin takes: 1 to 16 lowercase letters and digits.
fn served_file(path: &str) -> Option<(&str, &str)> {
    let (root, file) = path.strip_prefix('/')?.split_once('/')?;
    let (sha, ext) = file.split_once('.')?;
    let ext_ok = (1..=16).contains(&ext.len())
        && ext
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit());
    (root_ok(root).is_ok() && root_ok(sha).is_ok() && ext_ok).then_some((root, sha))
}

fn write_settings(path: &Path, settings: &Settings) -> Result<(), String> {
    let json = serde_json::to_vec_pretty(settings).map_err(|e| e.to_string())?;
    keep::write_atomic(path, &json).map_err(|e| format!("the settings could not be saved: {e}"))
}

fn logged<E: std::fmt::Display>(what: &str, r: Result<(), E>) {
    if let Err(e) = r {
        nutflixd::status!("nutflix-viewer: {what}: {e}");
    }
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// Delete the files of the video `root` but those a kept video or the one playing uses,
/// whatever its address (two addresses may share a hash list). Nothing while `kept.json`
/// cannot be read.
fn delete_unowned(lib: &Library, store: &FsStore, root: &str) -> Result<(), String> {
    if lib.kept.is_none() {
        return Ok(());
    }
    keep::delete_video(store, root, &lib.protected_roots())
        .map(drop)
        .map_err(|e| format!("its files could not all be deleted: {e}"))
}

/// Let go of the video `a` (at the revision `root`) in the node, then delete its files as
/// [`delete_unowned`] does. When the node cannot let go, the video waits in
/// [`Library::pending`] and its files stay: an error.
async fn drop_video(
    lib: &mut Library,
    daemon: Option<&Daemon>,
    store: &FsStore,
    a: &str,
    root: &str,
) -> Result<(), String> {
    if let Some(d) = daemon
        && let Err(e) = d.release(a, root).await
    {
        lib.pending.insert(a.to_owned(), root.to_owned());
        return Err(format!(
            "the node could not let go of it ({e}); its files stay until it does"
        ));
    }
    if lib.pending.get(a).is_some_and(|r| r == root) {
        lib.pending.remove(a);
    }
    delete_unowned(lib, store, root)
}

/// Try again to let go of what the node could not ([`Library::pending`]), but for a video
/// that plays, is being watched or is kept: the node holds that one again.
async fn retry_pending(lib: &mut Library, daemon: Option<&Daemon>, store: &FsStore) {
    let pending: Vec<(String, String)> = lib
        .pending
        .iter()
        .map(|(a, r)| (a.clone(), r.clone()))
        .collect();
    for (a, root) in pending {
        let held = lib.play.as_ref().is_some_and(|p| p.a == a)
            || lib.watching.values().any(|w| *w == a)
            || lib.kept.as_ref().is_some_and(|k| k.contains(&a));
        if held {
            lib.pending.remove(&a);
        } else {
            logged(
                "letting go of a video again",
                drop_video(lib, daemon, store, &a, &root).await,
            );
        }
    }
}

/// The play ended. Unless it is kept at the revision that played, the node lets it go and
/// its files are deleted: a play shorter than the minute keeps nothing (NFX-18 §2.1). While
/// `kept.json` cannot be read, nothing is let go or deleted.
async fn end_play(
    lib: &mut Library,
    daemon: Option<&Daemon>,
    store: &FsStore,
) -> Result<(), String> {
    let Some(play) = lib.play.take() else {
        return Ok(());
    };
    if lib.kept.is_none() || lib.kept_at(&play.a, &play.root).is_some() {
        return Ok(());
    }
    let ended = drop_video(lib, daemon, store, &play.a, &play.root).await;
    retry_pending(lib, daemon, store).await;
    ended
}

/// What a decision to keep the video playing came to.
#[derive(Debug, PartialEq, Eq)]
enum Decision {
    /// Kept: fetched whole in the renditions played, then seeded.
    Kept,
    /// Kept as far as it played (the hour's budget is spent): neither fetched further nor
    /// seeded.
    Partly,
    /// Not kept, and why.
    Not(String),
    /// Not yet: no segment of it is known to have played.
    Later,
}

/// Keep the video playing, now that its minute has played: in the renditions that played
/// (`served`), fetched whole and seeded, within the cap and the hour's budget (NFX-18 §2.1,
/// §2.4). With the budget spent, what played stays as far as it played: it counts against
/// the cap but not the budget, and nothing more of it is fetched or announced; a later play
/// of a minute may finish it. The kept list is saved before the node starts on it, so that
/// no keep runs that the list does not record. An older revision kept at the same address
/// makes way for this one; so do the least recently watched, when the cap needs room.
async fn keep_playing(
    lib: &mut Library,
    daemon: Option<&Daemon>,
    settings: &Settings,
    store: &FsStore,
    dir: &Path,
    served: &BTreeSet<String>,
) -> Decision {
    let Some(play) = lib.play.clone() else {
        return Decision::Later;
    };
    let before = lib.kept_at(&play.a, &play.root).cloned();
    if before.as_ref().is_some_and(|v| !v.partial) {
        return Decision::Kept;
    }
    if !settings.share {
        return Decision::Not("sharing is off".into());
    }
    if !settings.keep_notice_seen {
        return Decision::Not("the notice about sharing is not answered yet".into());
    }
    let Some(kept) = lib.kept.as_ref() else {
        return Decision::Not(UNREADABLE.into());
    };
    let mut played = keep::played_renditions(store, &play.root, served);
    if played.is_empty() {
        return Decision::Later;
    }
    let Some(all) = keep::renditions_of(store, &play.root) else {
        return Decision::Not("its hash list is not here".into());
    };
    // Finishing what an earlier play kept in part: what that one played too.
    if let Some(earlier) = before.as_ref() {
        let had = earlier.renditions.clone().unwrap_or_else(|| all.clone());
        played = all
            .iter()
            .filter(|id| played.contains(id) || had.contains(id))
            .cloned()
            .collect();
    }
    let ids = (played.len() < all.len()).then_some(played);
    let Some((_, size)) = keep::kept_files(store, &play.root, ids.as_deref()) else {
        return Decision::Not("its hash list is not here".into());
    };
    // Room is made as if this address's entry (an older revision, or this one in part) were
    // gone already: this one replaces it.
    let mut after = kept.clone();
    let replaced = after.remove(&play.a);
    let (evict, fits) = after.to_evict(settings.cap(), Some(size), &[]);
    if !fits {
        return Decision::Not(format!(
            "it takes {:.1} GiB, more than the space set for kept videos",
            size as f64 / keep::GIB as f64
        ));
    }
    let now = unix_now();
    let whole = lib.budget.allows(now, size);
    if whole && daemon.is_none() {
        return Decision::Not("no node running".into());
    }
    let entry = KeptVideo {
        a: play.a.clone(),
        root: play.root.clone(),
        title: play.title.clone(),
        size,
        kept_at: replaced
            .as_ref()
            .filter(|v| v.root == play.root)
            .map_or(now, |v| v.kept_at),
        last_watched: now,
        renditions: ids.clone(),
        partial: !whole,
    };
    let undo = kept.clone();
    if let Err(e) = lib.commit_kept(dir, |k| {
        for v in &evict {
            k.remove(&v.a);
        }
        k.insert(entry);
    }) {
        return Decision::Not(e);
    }
    if whole && let Some(d) = daemon {
        if let Err(e) = d.keep(&play.a, &play.root, ids.as_deref()).await {
            // The list says what runs: it is not kept after all.
            logged("kept.json", lib.commit_kept(dir, |k| *k = undo));
            return Decision::Not(e.to_string());
        }
        lib.budget.spend(now, size);
    }
    for v in evict {
        logged(
            "letting go of a video that made room",
            drop_video(lib, daemon, store, &v.a, &v.root).await,
        );
    }
    // An older revision kept here: the node let go of it when it took this one up.
    if let Some(old) = replaced.filter(|v| v.root != play.root) {
        logged(
            "deleting an older revision",
            delete_unowned(lib, store, &old.root),
        );
    }
    if whole {
        Decision::Kept
    } else {
        Decision::Partly
    }
}

/// Remove the video `a`: from the kept list (saved before anything else: a removal the
/// list does not record is no removal), then the node lets it go and its files are deleted
/// (but those another kept video or the one playing uses), and last it leaves the history.
/// When a step fails, those after it are not taken, and the history keeps the video, so that
/// removing it again finishes. A watch of it begun before this records nothing.
async fn remove_video(
    lib: &mut Library,
    daemon: Option<&Daemon>,
    store: &FsStore,
    dir: &Path,
    a: &str,
) -> Result<(), String> {
    if !lib.reload_kept(dir) {
        return Err(format!(
            "{UNREADABLE}; this computer's copy is left as it is"
        ));
    }
    let removed = lib.kept.as_ref().and_then(|k| k.get(a)).cloned();
    if removed.is_some() {
        lib.commit_kept(dir, |k| {
            k.remove(a);
        })?;
    }
    *lib.removals.entry(a.to_owned()).or_default() += 1;
    let playing = lib.play.take_if(|p| p.a == a).map(|p| p.root);
    let roots: BTreeSet<String> = removed
        .map(|v| v.root)
        .into_iter()
        .chain(playing)
        .chain(lib.pending.get(a).cloned())
        .collect();
    for root in &roots {
        drop_video(lib, daemon, store, a, root).await?;
    }
    let before = lib.history.clone();
    if lib.history.remove(a).is_some()
        && let Err(e) = lib.save_history(dir)
    {
        lib.history = before;
        return Err(format!(
            "this computer's copy is gone, but the history could not be saved: {e}"
        ));
    }
    retry_pending(lib, daemon, store).await;
    Ok(())
}

fn plain(status: StatusCode, text: &str) -> Response<Vec<u8>> {
    let mut r = Response::new(text.as_bytes().to_vec());
    *r.status_mut() = status;
    r
}

fn relay_ok(u: &str) -> bool {
    u.starts_with("wss://") || u.starts_with("ws://")
}

fn parse_iroh_relays(settings: &Settings) -> Result<Vec<iroh::RelayUrl>, String> {
    settings
        .iroh_relays
        .iter()
        .map(|u| u.parse().map_err(|_| format!("not an iroh relay URL: {u}")))
        .collect()
}

/// A key typed into the page, as 64 hex digits. Only an npub is taken (a `nostr:` prefix
/// is fine): bare hex would let a pasted secret key pass for a public one. The refusal
/// never repeats the input.
fn npub_hex(what: &str, v: &str) -> Result<String, String> {
    let hex = key::public_hex(v).map_err(|why| format!("{what}: {why}"))?;
    let v = v.trim();
    if !v.strip_prefix("nostr:").unwrap_or(v).starts_with("npub1") {
        return Err(format!("{what}: give an npub (npub1…)"));
    }
    Ok(hex)
}

/// The settings the page asked for, trimmed and checked, with the notice answered or not.
/// Nothing here touches the running node, so a bad setting leaves it alone.
fn checked(form: SettingsForm, keep_notice_seen: bool) -> Result<Settings, String> {
    let trim = |v: Vec<String>| -> Vec<String> {
        v.into_iter()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .collect()
    };
    if !(1..=MAX_CAP_GIB).contains(&form.cap_gib) {
        return Err(format!(
            "the space for kept videos must be 1 to {MAX_CAP_GIB} GiB"
        ));
    }
    let new = Settings {
        version: SETTINGS_VERSION,
        relays: trim(form.relays),
        iroh_relays: trim(form.iroh_relays),
        share: form.share,
        keep_notice_seen,
        cap_gib: form.cap_gib,
        rating_root: match form.rating_root.trim() {
            "" => None,
            v => Some(npub_hex("your npub", v)?),
        },
        rating_trusted: trim(form.rating_trusted)
            .iter()
            .enumerate()
            .map(|(i, v)| npub_hex(&format!("trusted key {}", i + 1), v))
            .collect::<Result<_, _>>()?,
        general_relays: trim(form.general_relays),
    };
    if let Some(bad) = new.relays.iter().find(|u| !relay_ok(u)) {
        return Err(format!("a relay must be ws:// or wss://: {bad}"));
    }
    if let Some(bad) = new.general_relays.iter().find(|u| !relay_ok(u)) {
        return Err(format!("a general relay must be ws:// or wss://: {bad}"));
    }
    // The daemon refuses the same combinations; said here in the page's words.
    let rating = new.rating_root.is_some();
    if !rating && !new.rating_trusted.is_empty() {
        return Err("trusted keys need your npub too".into());
    }
    if rating && new.general_relays.is_empty() {
        return Err("seeder ratings need at least one general relay".into());
    }
    if !rating && !new.general_relays.is_empty() {
        return Err(
            "general relays are only read for seeder ratings: add your npub or clear them".into(),
        );
    }
    parse_iroh_relays(&new)?;
    Ok(new)
}

/// Test mode's settings: what the e2e gives, the notice answered.
fn test_settings(t: &TestConfig) -> Result<Settings, String> {
    checked(
        SettingsForm {
            relays: t.relays.clone(),
            iroh_relays: t.iroh_relays.clone(),
            share: t.share,
            cap_gib: DEFAULT_CAP_GIB,
            rating_root: t.rating_root.clone(),
            rating_trusted: Vec::new(),
            general_relays: t.general_relays.clone(),
        },
        true,
    )
}

/// The app's own pages: `tauri://localhost` (Linux, macOS) or `http://tauri.localhost`
/// (Windows). `nfx://` serves media to them and is never a page to navigate to: a document
/// there would be a local origin with IPC.
fn app_page(url: &tauri::Url) -> bool {
    url.scheme() == "tauri"
        || (matches!(url.scheme(), "http" | "https") && url.host_str() == Some("tauri.localhost"))
}

#[derive(Serialize)]
struct SettingsView {
    relays: Vec<String>,
    iroh_relays: Vec<String>,
    share: bool,
    keep_notice_seen: bool,
    cap_gib: u64,
    /// The user's npub, or empty.
    rating_root: String,
    rating_trusted: Vec<String>,
    general_relays: Vec<String>,
    pubkey: String,
}

#[tauri::command]
async fn settings(state: State<'_, AppState>) -> Result<SettingsView, String> {
    let s = state.settings.read().await.clone();
    let npub = |hex: &String| key::npub(hex).unwrap_or_else(|| hex.clone());
    Ok(SettingsView {
        relays: s.relays,
        iroh_relays: s.iroh_relays,
        share: s.share,
        keep_notice_seen: s.keep_notice_seen,
        cap_gib: s.cap_gib,
        rating_root: s.rating_root.as_ref().map(npub).unwrap_or_default(),
        rating_trusted: s.rating_trusted.iter().map(npub).collect(),
        general_relays: s.general_relays,
        pubkey: state.pubkey.clone(),
    })
}

#[tauri::command]
async fn save_settings(state: State<'_, AppState>, form: SettingsForm) -> Result<(), String> {
    let _ops = state.ops.lock().await;
    let seen = state.settings.read().await.keep_notice_seen;
    // Checked before anything stops: a bad setting leaves the running node alone.
    let new = checked(form, seen)?;
    state.apply(new).await
}

/// The user answered the notice: keep sharing (`share`) or turn it off.
#[tauri::command]
async fn answer_keep_notice(state: State<'_, AppState>, share: bool) -> Result<(), String> {
    let _ops = state.ops.lock().await;
    let mut new = state.settings.read().await.clone();
    new.keep_notice_seen = true;
    if new.share != share {
        new.share = share;
        return state.apply(new).await;
    }
    // Nothing was kept before the answer, so the node runs on as it is.
    write_settings(&state.settings_path(), &new)?;
    *state.settings.write().await = new;
    Ok(())
}

#[derive(Serialize)]
struct Watched {
    a: String,
    root: String,
    title: String,
    video: String,
    /// Where the history says playback was, in seconds.
    resume: u64,
}

#[tauri::command]
async fn watch(state: State<'_, AppState>, a: String) -> Result<Watched, String> {
    let a = a.trim().to_owned();
    let daemon = state
        .daemon()
        .await
        .ok_or("no node running; set relays first")?;
    let store = state.store()?;
    // Numbered, so that a watch a later one overtook records nothing.
    let (n, removals) = {
        let mut lib = state.library.lock().await;
        lib.reload_kept(&state.dir);
        if lib.play.as_ref().is_some_and(|p| p.a != a) {
            logged(
                "ending the last play",
                end_play(&mut lib, Some(&*daemon), &store).await,
            );
        }
        lib.last_watch += 1;
        let n = lib.last_watch;
        lib.watching.insert(n, a.clone());
        (n, lib.removals.get(&a).copied().unwrap_or(0))
    };
    let watched = daemon.watch(&a, WATCH_TIMEOUT).await;
    let mut guard = state.library.lock().await;
    let lib = &mut *guard;
    lib.watching.remove(&n);
    let m = watched.map_err(|e| e.to_string())?;
    let (root, title) = (m.root_hex(), m.title.clone());
    let removed = lib.removals.get(&a).copied().unwrap_or(0) != removals;
    if removed || lib.last_watch != n {
        // Overtaken, by a removal of this video or by a later watch: what it began is let
        // go, unless this video is still wanted (it plays, another watch of it is under way,
        // or it is kept at this revision).
        let wanted = lib.play.as_ref().is_some_and(|p| p.a == a)
            || lib.watching.values().any(|w| *w == a)
            || lib.kept_at(&a, &root).is_some();
        if !wanted {
            logged(
                "letting go of an overtaken watch",
                drop_video(lib, Some(&*daemon), &store, &a, &root).await,
            );
        }
        return Err(if removed {
            "it was removed while it was starting".into()
        } else {
            "another video was asked for meanwhile".into()
        });
    }
    let now = unix_now();
    match lib.play.take() {
        // The same play goes on.
        Some(p) if p.a == a && p.root == root => lib.play = Some(p),
        earlier => {
            // A play's record is its own revision's: another root at this address is a new
            // play, and an older revision kept is no proof that this one is.
            lib.play = Some(Play {
                a: a.clone(),
                root: root.clone(),
                title: title.clone(),
                decided: lib.kept_at(&a, &root).is_some_and(|v| !v.partial),
                not_kept: None,
            });
            if let Some(old) = earlier
                && lib.kept.is_some()
                && lib.kept_at(&old.a, &old.root).is_none()
            {
                // The revision that played before: the node serves it no more, and its
                // files go but those another video uses. (The node's watch of this address
                // goes on: it is the new revision's now.)
                if !lib.protected_roots().contains(&old.root.as_str())
                    && let Some(origin) = daemon.origin()
                {
                    origin.release(&old.root).await;
                }
                logged(
                    "deleting the revision played before",
                    delete_unowned(lib, &store, &old.root),
                );
            }
        }
    }
    state
        .served
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .retain(|r, _| *r == root);
    lib.history.record(&a, &title, now);
    logged("history.json", lib.save_history(&state.dir));
    if lib.kept_at(&a, &root).is_some() {
        logged(
            "kept.json",
            lib.commit_kept(&state.dir, |k| {
                k.touch(&a, now);
            }),
        );
    }
    let resume = lib.history.get(&a).map_or(0, |w| w.position);
    Ok(Watched {
        a,
        root,
        title,
        video: m.addr.to_string(),
        resume,
    })
}

/// The page's report on the video playing (`a` at the revision `root`): where playback is
/// (`position`) and how many seconds of it have played (`played`, seeks not counted). Once
/// the minute has played the video is kept, if sharing is on.
#[tauri::command]
async fn progress(
    state: State<'_, AppState>,
    a: String,
    root: String,
    position: f64,
    played: f64,
) -> Result<(), String> {
    // A decision to keep is taken one at a time with settings changes and removals.
    let _ops = state.ops.lock().await;
    let daemon = state.daemon().await;
    let settings = state.settings.read().await.clone();
    let store = state.store()?;
    let mut guard = state.library.lock().await;
    let lib = &mut *guard;
    let Some(decided) = lib
        .play
        .as_ref()
        .filter(|p| p.a == a && p.root == root)
        .map(|p| p.decided)
    else {
        return Ok(()); // a report about a play that has ended
    };
    let position = if position.is_finite() && position > 0.0 {
        position as u64
    } else {
        0
    };
    lib.history.set_position(&a, position, unix_now());
    logged("history.json", lib.save_history(&state.dir));
    if !decided && played.is_finite() && played >= state.keep_after {
        lib.reload_kept(&state.dir);
        let served = state.served(&root);
        let decision = keep_playing(
            lib,
            daemon.as_deref(),
            &settings,
            &store,
            &state.dir,
            &served,
        )
        .await;
        if let Some(play) = lib.play.as_mut() {
            match decision {
                Decision::Later => {}
                Decision::Kept | Decision::Partly => {
                    play.decided = true;
                    play.not_kept = None;
                }
                Decision::Not(why) => {
                    play.decided = true;
                    play.not_kept = Some(why);
                }
            }
        }
    }
    Ok(())
}

/// A video in the history, as the page shows it.
#[derive(Serialize)]
struct HistoryItem {
    a: String,
    title: String,
    /// Seconds.
    position: u64,
    /// Unix seconds.
    watched_at: u64,
    kept: bool,
    state: String,
}

/// What became of a video in the history: kept or not, and what the node does with it.
/// `kept`: its kept entry, if any.
fn keep_state(
    kept: Option<&KeptVideo>,
    settings: &Settings,
    video: Option<&VideoState>,
    play: Option<&Play>,
) -> String {
    let Some(kept) = kept else {
        return match play {
            Some(Play {
                not_kept: Some(why),
                ..
            }) => format!("not kept: {why}"),
            Some(_) if settings.share => "playing; kept after a minute".into(),
            Some(_) => "playing; not kept (sharing is off)".into(),
            None => "not kept".into(),
        };
    };
    if kept.partial {
        return "kept as far as it played; the rest is not fetched and it is not seeded (a \
                later minute of play may finish it)"
            .into();
    }
    if !settings.share {
        return "kept; not seeding (sharing is off)".into();
    }
    match video {
        Some(VideoState::Seeding) => "kept, seeding".into(),
        Some(VideoState::Unannounced(why)) => {
            format!("kept, seeding; the last announcement failed: {why}")
        }
        Some(VideoState::Resolving | VideoState::Fetching) => {
            "kept; fetching the rest before seeding it".into()
        }
        Some(VideoState::AwaitingRelay(_)) => {
            "kept; waiting for an iroh relay before seeding it".into()
        }
        Some(VideoState::Deleted) => "kept; its creator withdrew it, so it is not seeded".into(),
        Some(VideoState::Failed(why)) => format!("kept; seeding failed: {why}"),
        Some(VideoState::Serving) | None => "kept".into(),
    }
}

#[tauri::command]
async fn history(state: State<'_, AppState>) -> Result<Vec<HistoryItem>, String> {
    let videos = state.daemon().await.map(|d| d.state()).unwrap_or_default();
    let settings = state.settings.read().await.clone();
    let mut lib = state.library.lock().await;
    let known = lib.reload_kept(&state.dir);
    Ok(lib
        .history
        .entries()
        .iter()
        .map(|w| {
            let kept = lib.kept.as_ref().and_then(|k| k.get(&w.a));
            let play = lib.play.as_ref().filter(|p| p.a == w.a);
            HistoryItem {
                a: w.a.clone(),
                title: w.title.clone(),
                position: w.position,
                watched_at: w.watched_at,
                kept: kept.is_some(),
                state: if known {
                    keep_state(kept, &settings, videos.get(&w.a), play)
                } else {
                    UNREADABLE.into()
                },
            }
        })
        .collect())
}

/// Remove a video from the history, and this computer's copy with it: it is no longer
/// kept or seeded, and its files are deleted ([`remove_video`]). The page stops it first if
/// it is playing. An error says what is left to do; removing it again does it.
#[tauri::command]
async fn remove(state: State<'_, AppState>, a: String) -> Result<(), String> {
    // One at a time with settings changes: no node is started on a kept list this changes.
    let _ops = state.ops.lock().await;
    let daemon = state.daemon().await;
    let store = state.store()?;
    let mut lib = state.library.lock().await;
    remove_video(&mut lib, daemon.as_deref(), &store, &state.dir, &a).await
}

/// A video's state as the page shows it.
fn describe(s: &VideoState) -> String {
    match s {
        VideoState::Unannounced(why) => format!("seeding (unannounced: {why})"),
        VideoState::Failed(why) => format!("failed: {why}"),
        other => format!("{other:?}").to_lowercase(),
    }
}

#[tauri::command]
async fn status(state: State<'_, AppState>) -> Result<Vec<(String, String)>, String> {
    Ok(state
        .daemon()
        .await
        .map(|d| {
            d.state()
                .into_iter()
                .map(|(a, s)| (a, describe(&s)))
                .collect()
        })
        .unwrap_or_default())
}

#[tauri::command]
fn test_config(state: State<'_, AppState>) -> Option<TestConfig> {
    state.test.clone()
}

/// One seeder of the video playing, for the page's "stats for nerds" (nfx #99).
#[derive(Serialize)]
struct NerdPeer {
    /// Its iroh endpoint id (hex).
    peer: String,
    bytes: u64,
    blobs: u64,
    last_ms: u64,
    open: bool,
}

/// What this node serves to browsers over WebRTC (sharing on), without addresses.
#[derive(Serialize)]
struct NerdMesh {
    rooms: usize,
    connecting: usize,
    open: usize,
    opened: u64,
    failed: u64,
    served: u64,
}

#[derive(Serialize)]
struct NerdStats {
    state: String,
    /// Seeders known from beacons and gossip.
    known: usize,
    peers: Vec<NerdPeer>,
    mesh: Option<NerdMesh>,
}

/// A seeder's path, only when the user asks to see addresses.
#[derive(Serialize)]
struct NerdRoute {
    peer: String,
    /// `direct`, `relay` or `unknown`.
    path: &'static str,
    /// The seeder's address (direct) or the relay's host (relay).
    address: Option<String>,
    rtt_ms: Option<u64>,
    open: bool,
}

fn root_ok(root: &str) -> Result<(), String> {
    if root.len() == 64
        && root
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        Ok(())
    } else {
        Err("not a root".into())
    }
}

/// Where the video `root` (address `a`) came from: per seeder bytes, what is known, and
/// what this node serves. No addresses (`nerd_addresses` has them, on request).
#[tauri::command]
async fn nerd_stats(
    state: State<'_, AppState>,
    a: String,
    root: String,
) -> Result<NerdStats, String> {
    root_ok(&root)?;
    let daemon = state.daemon().await.ok_or("no node running")?;
    let video_state = daemon
        .state()
        .get(&a)
        .map(describe)
        .unwrap_or_else(|| "not on this node".into());
    let peers = daemon
        .node()
        .transfers()
        .peers(&root)
        .into_iter()
        .map(|p| NerdPeer {
            peer: p.peer,
            bytes: p.bytes,
            blobs: p.blobs,
            last_ms: p.last_ms,
            open: p.open,
        })
        .collect();
    let mesh = daemon.mesh_status().map(|m| NerdMesh {
        rooms: m.rooms,
        connecting: m.connecting,
        open: m.open,
        opened: m.opened,
        failed: m.failed,
        served: m.served,
    });
    Ok(NerdStats {
        state: video_state,
        known: daemon.sources(&a).len(),
        peers,
        mesh,
    })
}

/// The path to each seeder of `root`: other hosts' addresses, so the page asks only while
/// its "Show addresses" switch is on.
#[tauri::command]
async fn nerd_addresses(
    state: State<'_, AppState>,
    root: String,
) -> Result<Vec<NerdRoute>, String> {
    root_ok(&root)?;
    let daemon = state.daemon().await.ok_or("no node running")?;
    Ok(daemon
        .node()
        .transfers()
        .routes(&root)
        .into_iter()
        .map(|r| NerdRoute {
            peer: r.peer,
            path: r.path.kind(),
            address: r.path.address(),
            rtt_ms: r.rtt_ms,
            open: r.open,
        })
        .collect())
}

/// Test mode only: a line of the e2e's report.
#[tauri::command]
fn report(state: State<'_, AppState>, line: String) -> Result<(), String> {
    if state.test.is_none() {
        return Err("not in test mode".into());
    }
    println!("{line}");
    Ok(())
}

/// Test mode only: the e2e's verdict, then exit.
#[tauri::command]
fn done(app: tauri::AppHandle, state: State<'_, AppState>, ok: bool) -> Result<(), String> {
    if state.test.is_none() {
        return Err("not in test mode".into());
    }
    println!("RESULT {}", if ok { "PASS" } else { "FAIL" });
    app.exit(if ok { 0 } else { 1 });
    Ok(())
}

/// The settings file, upgraded (see [`Settings::upgraded`]). No file, or one that is not
/// settings: the defaults.
fn load_settings(path: &Path) -> Settings {
    std::fs::read(path)
        .ok()
        .and_then(|b| serde_json::from_slice::<Settings>(&b).ok())
        .map(Settings::upgraded)
        .unwrap_or_default()
}

fn main() {
    let test: Option<TestConfig> = std::env::var("NUTFLIX_VIEWER_TEST")
        .ok()
        .map(|j| serde_json::from_str(&j).expect("NUTFLIX_VIEWER_TEST is JSON"));
    if test.is_some() {
        std::thread::spawn(|| {
            std::thread::sleep(Duration::from_secs(240));
            println!("RESULT TIMEOUT");
            std::process::exit(2);
        });
    }
    if test.is_none() && std::env::var_os(OLD_TEST_ENV).is_some() {
        eprintln!("{OLD_TEST_ENV} is set: test mode reads NUTFLIX_VIEWER_TEST now, set that one");
        std::process::exit(2);
    }
    tauri::Builder::default()
        .plugin(
            tauri::plugin::Builder::<tauri::Wry, ()>::new("nav-guard")
                .on_navigation(|_, url| app_page(url))
                .build(),
        )
        .setup(move |app| {
            let dir = match std::env::var_os("NUTFLIX_VIEWER_DATA") {
                Some(d) => PathBuf::from(d),
                None => match std::env::var_os(OLD_DATA_ENV) {
                    Some(d) => PathBuf::from(d),
                    None => app.path().app_data_dir()?,
                },
            };
            std::fs::create_dir_all(&dir)?;
            let key_path = dir.join("node.key");
            let pubkey = if key_path.exists() {
                key::load(&key_path)?.public_key().to_hex()
            } else {
                key::create(&key_path)?.public_key().to_hex()
            };
            let settings = match &test {
                Some(t) => test_settings(t)?,
                None => load_settings(&dir.join("settings.json")),
            };
            // Unreadable is not empty: nothing is kept, let go or deleted until it can be read.
            let kept = match Kept::load(&dir.join("kept.json")) {
                Ok(kept) => Some(kept),
                Err(e) => {
                    nutflixd::status!("nutflix-viewer: kept.json: {e}; {UNREADABLE}");
                    None
                }
            };
            let history = History::load(&dir.join("history.json")).unwrap_or_else(|e| {
                nutflixd::status!("nutflix-viewer: history.json: {e}; starting a new one");
                History::default()
            });
            let keep_after = test
                .as_ref()
                .and_then(|t| t.keep_after_s)
                .unwrap_or(KEEP_AFTER);
            let state = AppState {
                dir,
                pubkey,
                daemon: RwLock::new(None),
                settings: RwLock::new(settings.clone()),
                library: Mutex::new(Library::new(kept, history)),
                ops: Mutex::new(()),
                served: StdMutex::new(BTreeMap::new()),
                keep_after,
                test: test.clone(),
            };
            tauri::async_runtime::block_on(state.boot(&settings))?;
            app.manage(state);
            Ok(())
        })
        .register_asynchronous_uri_scheme_protocol("nfx", |ctx, request, responder| {
            let app = ctx.app_handle().clone();
            let method = request.method().clone();
            let path = request.uri().path().to_owned();
            tauri::async_runtime::spawn(async move {
                let state = app.state::<AppState>();
                responder.respond(state.serve(&method, &path).await);
            });
        })
        .invoke_handler(tauri::generate_handler![
            settings,
            save_settings,
            answer_keep_notice,
            watch,
            progress,
            history,
            remove,
            status,
            nerd_stats,
            nerd_addresses,
            test_config,
            report,
            done
        ])
        .run(tauri::generate_context!())
        .expect("tauri runtime");
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::path::{Path, PathBuf};

    use super::{
        DEFAULT_CAP_GIB, Decision, Library, Play, SETTINGS_VERSION, Settings, SettingsForm,
        UNREADABLE, checked, end_play, keep_playing, keep_state, load_settings, remove_video,
        served_file,
    };
    use nutflixd::daemon::VideoState;
    use nutflixd::keep::{self, FsStore, History, Kept, KeptVideo};

    /// NIP-19's example key.
    const NPUB: &str = "npub10elfcs4fr0l0r8af98jlmgdh9c8tcxjvz9qkw038js35mp4dma8qzvjptg";
    const HEX: &str = "7e7e9c42a91bfef19fa929e5fda1b72e0ebc1a4c1141673e2794234d86addf4e";

    fn form(root: &str, trusted: &[&str], general: &[&str]) -> SettingsForm {
        let v = |x: &[&str]| x.iter().map(|s| (*s).to_owned()).collect();
        SettingsForm {
            relays: vec!["wss://scoped.example".into()],
            iroh_relays: Vec::new(),
            share: false,
            cap_gib: DEFAULT_CAP_GIB,
            rating_root: root.into(),
            rating_trusted: v(trusted),
            general_relays: v(general),
        }
    }

    fn rating(root: &str, trusted: &[&str], general: &[&str]) -> Result<Settings, String> {
        checked(form(root, trusted, general), false)
    }

    #[test]
    fn ratings_are_off_by_default_and_keys_come_out_as_hex() {
        let s = rating("", &[], &[]).unwrap();
        assert_eq!(s.rating_root, None);
        assert!(s.rating_trusted.is_empty() && s.general_relays.is_empty());

        let nostr = format!("nostr:{NPUB}");
        let padded = format!(" {NPUB} ");
        let s = rating(&padded, &[&nostr, "  "], &[" wss://general.example ", ""]).unwrap();
        assert_eq!(s.rating_root.as_deref(), Some(HEX));
        assert_eq!(s.rating_trusted, [HEX]);
        assert_eq!(s.general_relays, ["wss://general.example"]);

        // An old settings.json, from before ratings, still loads with them off.
        let old: super::Settings =
            serde_json::from_str(r#"{"relays":["wss://a"],"iroh_relays":[],"share":true}"#)
                .unwrap();
        assert_eq!(old.rating_root, None);
    }

    #[test]
    fn settings_that_cannot_work_or_that_hold_a_secret_are_refused() {
        let g = ["wss://general.example"];
        // A pasted secret key, as an nsec or as bare hex, is never taken and never repeated.
        let nsec = format!("nsec1{}", "q".repeat(58));
        for (root, trusted, general, want) in [
            (nsec.as_str(), &[][..], &g[..], "secret key"),
            (HEX, &[][..], &g[..], "your npub: give an npub"),
            (NPUB, &[HEX][..], &g[..], "trusted key 1: give an npub"),
            ("npub1nope", &[][..], &g[..], "not an npub"),
            ("", &[NPUB][..], &[][..], "need your npub"),
            (NPUB, &[][..], &[][..], "at least one general relay"),
            ("", &[][..], &g[..], "only read for seeder ratings"),
            (
                NPUB,
                &[][..],
                &["https://general.example"][..],
                "ws:// or wss://",
            ),
        ] {
            let err = rating(root, trusted, general).unwrap_err();
            assert!(
                err.contains(want),
                "{root:?} {trusted:?} {general:?}: {err}"
            );
            assert!(!err.contains(&nsec[5..]) && !err.contains(HEX), "{err}");
        }
        for cap in [0, super::MAX_CAP_GIB + 1] {
            let err = checked(
                SettingsForm {
                    cap_gib: cap,
                    ..form("", &[], &[])
                },
                true,
            )
            .unwrap_err();
            assert!(err.contains("space for kept videos"), "{cap}: {err}");
        }
    }

    #[test]
    fn sharing_turns_on_once_at_the_upgrade_and_an_off_chosen_after_it_stays_off() {
        let dir =
            std::env::temp_dir().join(format!("nutflix-viewer-settings-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("settings.json");

        // No file: on, the notice not yet answered, the default cap.
        let fresh = load_settings(&path);
        assert!(fresh.share && !fresh.keep_notice_seen);
        assert_eq!(fresh.cap_gib, DEFAULT_CAP_GIB);
        assert!(!fresh.seeding(), "nothing is seeded before the notice");

        // A file from before keeping, sharing off (that build's default): on, with the notice.
        std::fs::write(
            &path,
            br#"{"relays":["wss://a"],"iroh_relays":[],"share":false,"rating_root":null}"#,
        )
        .unwrap();
        let upgraded = load_settings(&path);
        assert!(upgraded.share && !upgraded.keep_notice_seen);
        assert_eq!(upgraded.version, SETTINGS_VERSION);
        assert_eq!(upgraded.relays, ["wss://a"]);

        // The user answers the notice and turns sharing off: written as this build writes
        // it, it stays off.
        let off = checked(
            SettingsForm {
                relays: upgraded.relays.clone(),
                ..form("", &[], &[])
            },
            true,
        )
        .unwrap();
        assert!(!off.share && off.keep_notice_seen);
        std::fs::write(&path, serde_json::to_vec_pretty(&off).unwrap()).unwrap();
        let again = load_settings(&path);
        assert!(!again.share && again.keep_notice_seen);

        // A file that is not settings: the defaults.
        std::fs::write(&path, b"not json").unwrap();
        assert!(load_settings(&path).share);
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn kept_video(a: &str, root: &str) -> KeptVideo {
        KeptVideo {
            a: a.into(),
            root: root.into(),
            title: String::new(),
            size: 1,
            kept_at: 1,
            last_watched: 1,
            renditions: None,
            partial: false,
        }
    }

    #[test]
    fn the_history_says_what_became_of_each_video() {
        let on = Settings {
            share: true,
            keep_notice_seen: true,
            ..Settings::default()
        };
        let off = Settings {
            share: false,
            ..on.clone()
        };
        let play = |why: Option<&str>| Play {
            a: "a".into(),
            root: "r".into(),
            title: String::new(),
            decided: why.is_some(),
            not_kept: why.map(str::to_owned),
        };
        let kept = kept_video("a", "r");
        let kept = Some(&kept);
        let seeding = VideoState::Seeding;
        assert_eq!(keep_state(kept, &on, Some(&seeding), None), "kept, seeding");
        assert_eq!(
            keep_state(kept, &off, Some(&seeding), None),
            "kept; not seeding (sharing is off)"
        );
        assert_eq!(
            keep_state(kept, &on, Some(&VideoState::Fetching), None),
            "kept; fetching the rest before seeding it"
        );
        let partly = KeptVideo {
            partial: true,
            ..kept_video("a", "r")
        };
        assert!(
            keep_state(Some(&partly), &on, Some(&seeding), None).contains("as far as it played")
        );
        assert_eq!(keep_state(None, &on, None, None), "not kept");
        assert_eq!(
            keep_state(None, &on, None, Some(&play(None))),
            "playing; kept after a minute"
        );
        assert_eq!(
            keep_state(None, &on, None, Some(&play(Some("sharing is off")))),
            "not kept: sharing is off"
        );
    }

    #[test]
    fn only_a_file_served_under_a_root_counts_as_played() {
        let (root, sha) = ("a".repeat(64), "b".repeat(64));
        assert_eq!(
            served_file(&format!("/{root}/{sha}.m4s")),
            Some((root.as_str(), sha.as_str()))
        );
        for path in [
            format!("/{root}/master.m3u8"),
            format!("/{sha}.m4s"),
            format!("/{root}/{sha}"),
            format!("/{root}/{}.m4s", "B".repeat(64)),
            format!("{root}/{sha}.m4s"),
            format!("/{root}/{sha}.m4s/x"),
        ] {
            assert_eq!(served_file(&path), None, "{path}");
        }
    }

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("nutflix-viewer-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("store")).unwrap();
        d
    }

    /// `bytes` written into `store` by hand, under their sha256 (this crate reaches no store
    /// trait): that sha256.
    fn put(store: &FsStore, bytes: &[u8]) -> String {
        let sha: String = nfx_proto::sha256(bytes)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        std::fs::write(store.dir().join(&sha), bytes).unwrap();
        sha
    }

    /// A video of two renditions (720p, 360p: an init and two segments each) put whole in
    /// `store`: its root, and the first segment of 360p.
    fn two_renditions(store: &FsStore) -> (String, String) {
        let mut files = Vec::new();
        let mut renditions = Vec::new();
        let mut first_360 = String::new();
        let mut entry = |name: String, role: &str, bytes: &[u8]| {
            let sha = put(store, bytes);
            files.push(serde_json::json!({
                "name": name, "role": role, "sha256": sha, "size": bytes.len(),
            }));
            sha
        };
        for id in ["720p", "360p"] {
            let init = entry(
                format!("init-{id}.mp4"),
                "init",
                format!("init {id}").as_bytes(),
            );
            let mut text = format!("#EXTM3U\n#EXT-X-MAP:URI=\"{init}.mp4\"\n");
            for i in 0..2 {
                let seg = entry(
                    format!("{id}-{i}.m4s"),
                    "segment",
                    format!("{id} segment {i}").as_bytes(),
                );
                text.push_str(&format!("#EXTINF:2.0,\n{seg}.m4s\n"));
                if id == "360p" && i == 0 {
                    first_360 = seg;
                }
            }
            text.push_str("#EXT-X-ENDLIST\n");
            entry(format!("{id}.m3u8"), "playlist", text.as_bytes());
            renditions.push(serde_json::json!({
                "id": id, "playlist": format!("{id}.m3u8"), "bandwidth": 1,
            }));
        }
        let list = serde_json::json!({
            "v": 1, "video": "nfx:testnet:1:two", "files": files, "renditions": renditions,
        });
        (put(store, list.to_string().as_bytes()), first_360)
    }

    fn sharing() -> Settings {
        Settings {
            share: true,
            keep_notice_seen: true,
            ..Settings::default()
        }
    }

    fn playing(a: &str, root: &str) -> Option<Play> {
        Some(Play {
            a: a.into(),
            root: root.into(),
            title: "t".into(),
            decided: false,
            not_kept: None,
        })
    }

    fn library(dir: &Path) -> Library {
        Library::new(
            Some(Kept::load(&dir.join("kept.json")).unwrap()),
            History::default(),
        )
    }

    #[tokio::test]
    async fn with_the_budget_spent_what_played_is_kept_as_far_as_it_played() {
        let dir = tmp("partly");
        let store = FsStore::open(dir.join("store")).unwrap();
        let (root, seg) = two_renditions(&store);
        let mut lib = library(&dir);
        lib.play = playing("v", &root);
        for _ in 0..keep::BUDGET_VIDEOS {
            lib.budget.spend(super::unix_now(), 1);
        }
        let none = BTreeSet::new();
        assert_eq!(
            keep_playing(&mut lib, None, &sharing(), &store, &dir, &none).await,
            Decision::Later,
            "nothing known to have played yet"
        );
        let served = BTreeSet::from([seg]);
        assert_eq!(
            keep_playing(&mut lib, None, &sharing(), &store, &dir, &served).await,
            Decision::Partly
        );
        let saved = Kept::load(&dir.join("kept.json")).unwrap();
        let v = saved.get("v").unwrap();
        assert!(v.partial);
        assert_eq!(v.renditions.as_deref(), Some(&["360p".to_owned()][..]));
        // The play ends: what played stays.
        end_play(&mut lib, None, &store).await.unwrap();
        assert!(keep::is_whole(&store, &root));

        // With the budget, a keep needs a node; none runs here, so it is not kept, and the
        // partial entry stands.
        lib.budget = keep::Budget::default();
        lib.play = playing("v", &root);
        assert_eq!(
            keep_playing(&mut lib, None, &sharing(), &store, &dir, &served).await,
            Decision::Not("no node running".into())
        );
        assert!(
            Kept::load(&dir.join("kept.json"))
                .unwrap()
                .get("v")
                .unwrap()
                .partial
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn an_unreadable_kept_list_is_never_taken_for_an_empty_one() {
        let dir = tmp("unreadable");
        let store = FsStore::open(dir.join("store")).unwrap();
        let (root, seg) = two_renditions(&store);
        std::fs::write(dir.join("kept.json"), b"not a list").unwrap();
        let mut lib = Library::new(None, History::default());
        lib.history.record("v", "t", 1);
        lib.play = playing("v", &root);

        // Keeping, removing and the end of a play change nothing.
        let served = BTreeSet::from([seg]);
        assert_eq!(
            keep_playing(&mut lib, None, &sharing(), &store, &dir, &served).await,
            Decision::Not(UNREADABLE.into())
        );
        assert!(
            remove_video(&mut lib, None, &store, &dir, "v")
                .await
                .is_err()
        );
        assert!(lib.history.get("v").is_some());
        end_play(&mut lib, None, &store).await.unwrap();
        assert!(keep::is_whole(&store, &root), "no file deleted");
        assert_eq!(std::fs::read(dir.join("kept.json")).unwrap(), b"not a list");

        // Readable again, it is read again.
        std::fs::remove_file(dir.join("kept.json")).unwrap();
        remove_video(&mut lib, None, &store, &dir, "v")
            .await
            .unwrap();
        assert!(lib.kept.is_some() && lib.history.get("v").is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_removal_is_saved_before_anything_goes_and_spares_a_root_kept_elsewhere() {
        let dir = tmp("remove");
        let store = FsStore::open(dir.join("store")).unwrap();
        let (root, _) = two_renditions(&store);
        let mut lib = library(&dir);
        lib.commit_kept(&dir, |k| {
            k.insert(kept_video("one", &root));
            k.insert(kept_video("two", &root));
        })
        .unwrap();
        lib.history.record("one", "t", 1);

        // The list cannot be saved: nothing is removed or deleted, and saying so.
        let saved = std::fs::read(dir.join("kept.json")).unwrap();
        std::fs::remove_file(dir.join("kept.json")).unwrap();
        std::fs::create_dir(dir.join("kept.json")).unwrap();
        assert!(
            remove_video(&mut lib, None, &store, &dir, "one")
                .await
                .is_err()
        );
        assert!(lib.kept.as_ref().unwrap().contains("one"));
        assert!(lib.history.get("one").is_some());
        assert!(keep::is_whole(&store, &root));
        std::fs::remove_dir(dir.join("kept.json")).unwrap();
        std::fs::write(dir.join("kept.json"), saved).unwrap();

        // Removed: off the list, saved, out of the history, and the files another address
        // keeps under the same root stay.
        remove_video(&mut lib, None, &store, &dir, "one")
            .await
            .unwrap();
        let on_disk = Kept::load(&dir.join("kept.json")).unwrap();
        assert!(!on_disk.contains("one") && on_disk.contains("two"));
        assert!(lib.history.get("one").is_none());
        assert!(keep::is_whole(&store, &root), "two still keeps them");
        assert_eq!(lib.removals.get("one"), Some(&1));

        // The last owner gone, so are its files.
        remove_video(&mut lib, None, &store, &dir, "two")
            .await
            .unwrap();
        assert!(!store.dir().join(&root).exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
