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
//! - **Delete only what this app fetched itself.** A nutflixd may use the same store, and may
//!   seed videos from it that only its command line names, whether or not it runs now. So each
//!   file this app puts there is listed (`fetched.txt`, [`Written`]), and nothing else is ever
//!   deleted: not at the end of a play, not by a removal or to make room, not at the start. A
//!   video whose hash list this app did not put there is another program's, and loses no file.
//!   Without the list (it is missing, or cannot be read) nothing in the store is known to be
//!   this app's, and it stays. A file that no longer matches its sha256 is no copy of anything:
//!   the node drops it, whoever's it is, to fetch it again, and the new one is still theirs.
//! - **Share a directory with a nutflixd's library** (control.md §4.7). A video paused in
//!   a nutflixd library that wrote this `kept.json` (control.md §4.7) is neither fetched nor
//!   seeded, and no play keeps it again; whenever the list is written, each entry keeps why it
//!   is kept and whether it is paused. A file that library's record of what this node
//!   published names (`published.json`, control.md §4.8) is never deleted here, by the sweep
//!   at the start or by anything else. While that record is there but cannot be read, or the
//!   hash list of a video this node published (one the record marks with files unknown, or an
//!   entry kept for `published`) cannot be read, nothing is deleted at all. An entry kept for
//!   `published` is added to that record, as the library adds one, before it leaves
//!   `kept.json` (a removal) or makes way for another revision (a play kept): its files stay
//!   once it has gone. When the record cannot be written, or the entry's hash list cannot be
//!   read (so which files are its is not known), the entry stays as it is.
//! - **History**: what was watched, when, and where playback was, in `history.json` (at most
//!   [`keep::MAX_HISTORY`] videos), shown with each one's kept and seeding state. Removing a
//!   video from it deletes this computer's copy too, but never a file this app did not fetch,
//!   nor the files of a video this node published. It never leaves this computer.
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
//! `kept.json`, `history.json`, `fetched.txt` (the files in the store this app put there), and
//! `store/` (content by sha256).
//!
//! Test mode (`NUTFLIX_VIEWER_TEST` = `{"a", "relays", "iroh_relays", "share", "keep_after_s",
//! "rating_root", "general_relays"}` JSON, optional `NUTFLIX_VIEWER_DATA` = data directory):
//! the page plays that address by itself, reports each step on stdout as JSON lines and
//! exits with `RESULT PASS|FAIL`.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use http_body_util::BodyExt as _;
use nfx_proto::Verified;
use nfx_proto::manifest::Manifest;
use nutflixd::daemon::{Config, Daemon, VideoState};
use nutflixd::keep::{self, Budget, ContentStore as _, FsStore, History, Kept, KeptVideo, Written};
use nutflixd::key;
use nutflixd::library::{Protected, change_kept};
use nutflixd::shared::{self, Held};
use serde::{Deserialize, Serialize};
use tauri::http::{Method, Response, StatusCode};
use tauri::{Manager, State};
use tokio::sync::{Mutex, RwLock};

/// How long a watch waits for a seeder (beacons republish every 60 s, NFX-03 §3).
const WATCH_TIMEOUT: Duration = Duration::from_secs(150);
/// Seconds of a video played before it is kept (NFX-18 §2.1).
const KEEP_AFTER: f64 = 60.0;
/// The list of the files in the store this app put there itself ([`Written`]).
const FETCHED: &str = "fetched.txt";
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
    /// The number of the watch that began it, or last took it up again
    /// ([`Library::last_watch`]): the page's reports name it, so that a late one about an
    /// earlier play is never taken for this one's.
    id: u64,
    a: String,
    /// The revision playing: a watch that returns another root at the same address begins
    /// another play.
    root: String,
    title: String,
    /// That revision's verified manifest: a node started anew resumes it
    /// ([`AppState::apply`]), whatever its creator published since.
    manifest: Option<Verified<Manifest>>,
    /// Whether keeping it is settled: it was kept already, or its minute has played.
    decided: bool,
    /// Why it was not kept, once that is settled.
    not_kept: Option<String>,
}

/// Why nothing is kept, let go or deleted while `kept.json` cannot be read.
const UNREADABLE: &str = "the list of kept videos (kept.json) cannot be read, so nothing is \
                          kept, let go or deleted until it can be";

/// Why a play is not kept over a revision of the video this viewer did not put in the list.
const MOVED: &str = "a node on this computer keeps another revision of it since this app started";

/// Why nothing is deleted while `published.json` is there but cannot be read, or names a
/// video whose hash list cannot be read ([`protected`]).
const UNREADABLE_PUBLISHED: &str = "which files the record of what this node published \
                                    (published.json) protects is not known, so nothing is \
                                    deleted until it is";

/// Why a video paused in a node's library that wrote `kept.json` ([`to_start`]) is not kept.
const PAUSED: &str = "it was paused in a nutflixd library, so it is neither fetched nor \
                      seeded here";

/// What is kept and what was watched.
struct Library {
    /// `kept.json`, or `None` while it cannot be read: it may name videos whose files are
    /// here, so nothing is then kept, let go for good or deleted, and the file is never
    /// written over, until a read succeeds ([`Library::reload_kept`]).
    kept: Option<Kept>,
    history: History,
    budget: Budget,
    play: Option<Play>,
    /// Revisions to let go of that the node could not let go of yet, or whose files could not
    /// all be deleted, as (address, root): their files stay, and both are tried again at the
    /// next removal or end of a play ([`retry_pending`]), or by removing the video again. One
    /// is taken off only once the node let go of it and its files are gone ([`drop_video`]).
    pending: BTreeSet<(String, String)>,
    /// The cap the list may be over: what was to make room under it could not be taken off
    /// ([`take_off`]). Tried again at the next removal or end of a play ([`meet_cap`]); a keep
    /// and a start make room whatever this says.
    over_cap: Option<u64>,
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
            pending: BTreeSet::new(),
            over_cap: None,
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

    /// The kept videos that make room for the list to fit under `cap`, the least recently
    /// watched, never the one playing or one being watched. None while `kept.json` cannot be
    /// read.
    fn over(&self, cap: u64) -> Vec<KeptVideo> {
        let playing = self.play.iter().map(|p| p.a.as_str());
        let watching = self.watching.values().map(String::as_str);
        let protect: Vec<&str> = playing.chain(watching).collect();
        self.kept
            .as_ref()
            .map(|k| k.to_evict(cap, None, &protect).0)
            .unwrap_or_default()
    }

    /// The roots whose files stay: every kept video's, and the one playing.
    fn protected_roots(&self) -> Vec<&str> {
        let mut roots = self.kept.as_ref().map(Kept::roots).unwrap_or_default();
        roots.extend(self.play.as_ref().map(|p| p.root.as_str()));
        roots
    }

    /// Change the kept list and save it, holding the lock on the directory ([`hold`]).
    async fn commit_kept(&mut self, dir: &Path, change: impl Fn(&mut Kept)) -> Result<(), String> {
        if self.kept.is_none() {
            return Err(UNREADABLE.into());
        }
        self.commit_held(&hold(dir).await?, change)
    }

    /// Change the kept list, in `kept.json` and then here. In the file `change` is made to what
    /// it says now, not to the list here (`nutflixd::library::change_kept`): a nutflixd on the
    /// same directory may have written it since, and what it wrote of other entries stays. So
    /// `change` touches only the entries it means to. When the file cannot be read or written
    /// nothing changed: an error.
    fn commit_held(&mut self, held: &Held, change: impl Fn(&mut Kept)) -> Result<(), String> {
        let kept = self.kept.as_mut().ok_or(UNREADABLE)?;
        change_kept("nutflix-viewer", held, &change)
            .map_err(|e| format!("the list of kept videos could not be saved: {e}"))?;
        change(kept);
        Ok(())
    }

    /// Take `evict` off the kept list ([`evict_from`]), and put `entry` in it when there is one,
    /// in one write ([`Library::commit_held`]): what the node is to let go of. One that stays in
    /// `kept.json`, given a reason there since, stays here too, as it is there (a nutflixd may
    /// have paused it, or completed it when it was kept in part): it makes no room, its files
    /// stay, and the node lets go of it only when it is paused.
    fn commit_evict(
        &mut self,
        held: &Held,
        mut evict: Vec<KeptVideo>,
        entry: Option<&KeptVideo>,
    ) -> Result<Vec<KeptVideo>, String> {
        // What the file says, which is changed first, holds for the list here.
        let stay: RefCell<BTreeMap<String, KeptVideo>> = RefCell::default();
        self.commit_held(held, |k| {
            for v in &evict {
                let there = stay.borrow().get(&v.a).cloned();
                if let Some(there) = there {
                    if let Some(here) = k.get_mut(&v.a) {
                        *here = there;
                    }
                } else if let Some(there) = evict_from(k, v) {
                    stay.borrow_mut().insert(v.a.clone(), there);
                }
            }
            if let Some(entry) = entry {
                keep_in(k, entry);
            }
        })?;
        let stay = stay.into_inner();
        evict.retain(|v| stay.get(&v.a).is_none_or(|there| there.paused));
        Ok(evict)
    }

    /// Save the history: an error only when the file was left as it was ([`keep::renamed`]).
    fn save_history(&self, dir: &Path) -> std::io::Result<()> {
        match self.history.save(&dir.join("history.json")) {
            Err(e) if keep::renamed(&e) => {
                nutflixd::status!("nutflix-viewer: history.json: {e}");
                Ok(())
            }
            saved => saved,
        }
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
    /// The files in the store this app put there itself (`fetched.txt`): the only ones it ever
    /// deletes ([`AppState::store`]).
    fetched: Arc<Written>,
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

    /// The store, with what tells this app's own files in it from those another program put
    /// there: a nutflixd may use the same one.
    fn store(&self) -> Result<FsStore, String> {
        FsStore::open(self.store_dir())
            .map(|store| store.recording(self.fetched.clone()))
            .map_err(|e| e.to_string())
    }

    /// A node for `settings`. While kept videos are seeded, each one [`to_start`] names is
    /// bound to its revision and renditions, and fetched first where the store lacks some of
    /// it (the app closed while it was). The roots it seeds: a paused video's tags are dropped
    /// ([`AppState::settle`]), as a node's library drops them when it pauses one.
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
            for v in to_start(kept) {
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
            written: Some(self.fetched.clone()),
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
    /// never the one playing or one being watched. Nothing is changed yet ([`AppState::make_room`] does that).
    /// Nothing at all while `kept.json` cannot be read: no node is told of a kept video then.
    /// Whether it could be read, last.
    async fn within_cap(&self, cap: u64) -> (Vec<KeptVideo>, Vec<KeptVideo>, bool) {
        let mut lib = self.library.lock().await;
        if !lib.reload_kept(&self.dir) {
            return (Vec::new(), Vec::new(), false);
        }
        let Some(kept) = lib.kept.as_ref() else {
            return (Vec::new(), Vec::new(), false);
        };
        let evict = lib.over(cap);
        let stay = kept
            .videos()
            .iter()
            .filter(|v| !evict.iter().any(|e| e.a == v.a))
            .cloned()
            .collect();
        (stay, evict, true)
    }

    /// [`take_off`] `evict`, what does not fit under the cap ([`AppState::within_cap`]), once
    /// `daemon` runs on `settings` without it. One that stays all the same, given a reason by a
    /// nutflixd meanwhile, is started now, as [`AppState::start`] starts the others, and is one
    /// of the roots the node seeds (`seeded`). When it cannot be (a relay is down), it is at the
    /// next start.
    async fn make_room(
        &self,
        daemon: &Daemon,
        settings: &Settings,
        evict: Vec<KeptVideo>,
        seeded: &mut BTreeSet<String>,
    ) -> Vec<KeptVideo> {
        let (evicted, stay) = {
            let mut lib = self.library.lock().await;
            let evicted = take_off(&mut lib, &self.dir, evict.clone(), settings.cap()).await;
            // Not one that is only waiting to be taken off ([`Library::over_cap`]).
            let stay: Vec<KeptVideo> = evict
                .iter()
                .filter_map(|v| lib.kept_at(&v.a, &v.root))
                .filter(|v| !v.reasons.watched_only())
                .cloned()
                .collect();
            (evicted, stay)
        };
        if settings.seeding() {
            for v in to_start(&stay) {
                seeded.insert(v.root.clone());
                let started = daemon.seed(&v.a, &v.root, v.renditions.as_deref()).await;
                logged("starting a video that stays kept", started);
            }
        }
        evicted
    }

    /// Once a node runs: the iroh-blobs tags of the videos it does not seed (`seeded`) are
    /// dropped (a release cut short, a video that made room while no node ran, or sharing
    /// turned off), and the files of the videos that made room (`evicted`) are deleted. No tag
    /// is dropped when `kept.json` could not be read as the node started (`known` false): a
    /// video it names may be among them, and `seeded` names none. Run only while nothing else
    /// starts keeping (at start, or holding `ops`).
    async fn settle(
        &self,
        daemon: Option<&Daemon>,
        seeded: &BTreeSet<String>,
        evicted: &[KeptVideo],
        known: bool,
    ) {
        if let Some(d) = daemon
            && known
        {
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
                delete_unowned(&lib, &store, &self.dir, &v.root).await,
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
        let (stay, evict, known) = self.within_cap(settings.cap()).await;
        let (daemon, mut seeded) = self.start(settings, &stay).await?;
        *self.daemon.write().await = Some(daemon.clone());
        let evicted = self.make_room(&daemon, settings, evict, &mut seeded).await;
        self.settle(Some(&*daemon), &seeded, &evicted, known).await;
        let lib = self.library.lock().await;
        if lib.kept.is_some() {
            let store = self.store()?;
            match sweep_store(&lib, &store, &self.dir).await {
                Ok(0) => {}
                Ok(n) => nutflixd::status!(
                    "nutflix-viewer: deleted {n} files of its own that no kept video uses"
                ),
                Err(e) => nutflixd::status!("nutflix-viewer: sweeping the store: {e}"),
            }
            logged(
                FETCHED,
                self.fetched.compact(store.dir(), keep::write_atomic),
            );
        }
        Ok(())
    }

    /// Save `new`, then restart the node with it. The caller holds `ops`. The file is
    /// written first, so that no node ever runs on settings the file does not say (one that
    /// shares while the file says it does not). A node that cannot start on them leaves the
    /// old settings, written back, and their node; but a stop to sharing, and an answer to the
    /// notice, stand: the old node starts again sharing nothing when `new` shares nothing.
    /// When they cannot be written back, no node runs. The video playing goes on from the node
    /// that runs then, at the revision it plays.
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
        let (stay, evict, known) = self.within_cap(new.cap()).await;
        let (started, seeded, evicted) = match self.start(&new, &stay).await {
            Ok((d, mut seeded)) => {
                let evicted = self.make_room(&d, &new, evict, &mut seeded).await;
                *daemon = Some(d);
                (Ok(()), seeded, evicted)
            }
            Err(e) => {
                // A privacy stop holds though the rest goes back: no node shares that the
                // user told not to.
                let back = Settings {
                    share: old.share && new.share,
                    keep_notice_seen: old.keep_notice_seen || new.keep_notice_seen,
                    ..old.clone()
                };
                match write_settings(&self.settings_path(), &back) {
                    Ok(()) => {
                        *self.settings.write().await = back.clone();
                        let all: Vec<KeptVideo> = stay.into_iter().chain(evict).collect();
                        let node = self.start(&back, &all).await.ok();
                        let seeded = node.as_ref().map(|b| b.1.clone()).unwrap_or_default();
                        *daemon = node.map(|b| b.0);
                        let e = if back.share == old.share {
                            e
                        } else {
                            format!("{e}; the old settings are back, but sharing stays off")
                        };
                        (Err(e), seeded, Vec::new())
                    }
                    Err(w) => (
                        Err(format!(
                            "{e}; the old settings could not be written back ({w}), so no node \
                             runs"
                        )),
                        BTreeSet::new(),
                        Vec::new(),
                    ),
                }
            }
        };
        let current = (*daemon).clone();
        drop(daemon);
        self.settle(current.as_deref(), &seeded, &evicted, known)
            .await;
        // The video playing goes on from whichever node runs now, at the revision it plays: a
        // newer one its creator published meanwhile is not what the player has.
        if let Some(d) = current {
            let playing = self
                .library
                .lock()
                .await
                .play
                .as_ref()
                .map(|p| (p.a.clone(), p.manifest.clone()));
            if let Some((a, manifest)) = playing {
                tauri::async_runtime::spawn(async move {
                    let resumed = match &manifest {
                        Some(m) => d.resume(m, WATCH_TIMEOUT).await,
                        None => d.watch(&a, WATCH_TIMEOUT).await,
                    };
                    if let Err(e) = resumed {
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

/// Write the settings file. Written but perhaps not for good (its directory could not be
/// synced, [`keep::renamed`]), they are the settings now: no error.
fn write_settings(path: &Path, settings: &Settings) -> Result<(), String> {
    let json = serde_json::to_vec_pretty(settings).map_err(|e| e.to_string())?;
    match keep::write_atomic(path, &json) {
        Ok(()) => Ok(()),
        Err(e) if keep::renamed(&e) => {
            nutflixd::status!("nutflix-viewer: settings.json: {e}");
            Ok(())
        }
        Err(e) => Err(format!("the settings could not be saved: {e}")),
    }
}

fn logged<T, E: std::fmt::Display>(what: &str, r: Result<T, E>) {
    if let Err(e) = r {
        nutflixd::status!("nutflix-viewer: {what}: {e}");
    }
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// The kept videos a node takes up when it starts with seeding on: each with an address,
/// neither kept in part (it is not whole) nor paused. A video is paused by its user in a
/// node's library (`nutflixd::library`), which may have written this `kept.json`: it is
/// neither fetched nor seeded here either, and stays paused.
fn to_start(kept: &[KeptVideo]) -> impl Iterator<Item = &KeptVideo> {
    kept.iter()
        .filter(|v| !v.partial && !v.paused && nfx_proto::beacon::parse_a_tag(&v.a).is_ok())
}

/// The lock on `dir` (`library.lock`), which a nutflixd on the same directory changes
/// `kept.json` and `published.json` under too, and deletes files under. Waited for a few
/// seconds at most: an error then, and the caller goes no further. It is held only while the
/// two files are read and written, or files are deleted; never while the node works.
async fn hold(dir: &Path) -> Result<Held, String> {
    Held::take(dir)
        .await
        .map_err(|e| format!("the library could not be locked: {e}"))
}

/// Take the kept video `v`, evicted to make room, off `list`, unless it is there at another
/// revision, or for more than having been watched: a nutflixd on the same directory may have
/// added or published it for its user since. The entry there, when that revision stays for it.
fn evict_from(list: &mut Kept, v: &KeptVideo) -> Option<KeptVideo> {
    let there = list.get(&v.a).filter(|there| there.root == v.root)?;
    if !there.reasons.watched_only() {
        return Some(there.clone());
    }
    list.remove(&v.a);
    None
}

/// Take `evict` off the kept list, saved ([`Library::commit_evict`]), so that it fits under
/// `cap`: what the node is to let go of. When it cannot be saved, nothing: they stay kept, and
/// room is made at the next removal or end of a play ([`Library::over_cap`]).
async fn take_off(
    lib: &mut Library,
    dir: &Path,
    evict: Vec<KeptVideo>,
    cap: u64,
) -> Vec<KeptVideo> {
    lib.over_cap = Some(cap);
    let mut evicted = Vec::new();
    if !evict.is_empty() {
        let left = match hold(dir).await {
            Ok(held) => lib.commit_evict(&held, evict, None),
            Err(e) => Err(e),
        };
        match left {
            Ok(left) => evicted = left,
            Err(e) => {
                nutflixd::status!(
                    "nutflix-viewer: making room under the cap: {e}; tried again later"
                );
                return Vec::new();
            }
        }
    }
    // Still over it when one that plays, or is being watched, would have to go.
    if let Some(kept) = &lib.kept
        && kept.to_evict(cap, None, &[]).0.is_empty()
    {
        lib.over_cap = None;
    }
    evicted
}

/// Make the room that could not be made before ([`Library::over_cap`]), as the list is now: the
/// node lets go of each video that makes it, and its files go ([`drop_video`]).
async fn meet_cap(lib: &mut Library, daemon: Option<&Daemon>, store: &FsStore, dir: &Path) {
    let Some(cap) = lib.over_cap else {
        return;
    };
    if !lib.reload_kept(dir) {
        return;
    }
    let evict = lib.over(cap);
    for v in take_off(lib, dir, evict, cap).await {
        logged(
            "letting go of a video that made room",
            drop_video(lib, daemon, store, dir, &v.a, &v.root).await,
        );
    }
}

/// Put `entry`, which a play keeps, in `list`. When the list has the same revision for more
/// than having been watched, whole, it stays whole: a nutflixd on the same directory added it
/// for its user, or published it, and a play that keeps it in part takes nothing away from that.
fn keep_in(list: &mut Kept, entry: &KeptVideo) {
    let mut entry = entry.clone();
    if let Some(there) = list.get(&entry.a)
        && there.root == entry.root
        && !there.partial
        && !there.reasons.watched_only()
    {
        entry.size = there.size;
        entry.renditions.clone_from(&there.renditions);
        entry.partial = false;
    }
    list.insert(entry);
}

/// What the two files in the directory `held` locks protect, read as a nutflixd library reads
/// them: the files the record of what this node published names (`published.json`, control.md
/// §4.8), which are never deleted here, whatever video they are of, since that copy may be the
/// only one, and those of each entry kept for `published`, in `kept` or in `kept.json` as it is
/// now; and the root of every video that file names now. Absent: none. There but unreadable,
/// or no record, or while a video it marks with files unknown, or an entry kept for
/// `published`, has a hash list that cannot be read in `store`: an error
/// ([`UNREADABLE_PUBLISHED`]), and nothing may be deleted.
fn protected(held: &Held, kept: &Kept, store: &FsStore) -> Result<Protected, String> {
    nutflixd::library::protected(held, kept, store)
        .map_err(|e| format!("{UNREADABLE_PUBLISHED}: {e}"))
}

/// Before the kept entry `v` leaves `kept.json`, or makes way for another revision: when it is
/// kept for `published`, its files are added to `published.json` first, as a nutflixd library
/// adds them (control.md §4.8), so that they stay once it has gone ([`protected`]). It is when
/// the entry `there`, which the file has at its address now, says so of the same revision: a
/// nutflixd may have published it since the list here was read. Written but perhaps not for
/// good ([`keep::renamed`]), it is done. When it cannot be written, the record there cannot be
/// read, or its hash list cannot be read here (it is gone, or damaged, so which files are its
/// is not known), an error: the caller then changes nothing.
fn record_if_published(
    held: &Held,
    store: &FsStore,
    v: &KeptVideo,
    there: Option<&KeptVideo>,
) -> std::io::Result<()> {
    let published = |e: &KeptVideo| e.root == v.root && !e.files_deletable();
    if !published(v) && !there.is_some_and(published) {
        return Ok(());
    }
    match nutflixd::library::record_published_entry(held, store, v) {
        Err(e) if keep::renamed(&e) => {
            nutflixd::status!("nutflix-viewer: published.json: {e}");
            Ok(())
        }
        recorded => recorded,
    }
}

/// Delete the videos this app put in the store itself that no kept video uses, but the files
/// [`protected`] names: what plays left behind when the app stopped before they ended
/// ([`keep::sweep_own_until`]). How many files went. Every other file stays: a nutflixd may seed
/// it, from the same store, for its command line alone, which no list here names. Nothing while
/// `kept.json` cannot be read, and nothing, an error, while which files `published.json`
/// protects is not known. In steps, as [`delete_unowned`].
async fn sweep_store(lib: &Library, store: &FsStore, dir: &Path) -> Result<usize, String> {
    let Some(kept) = &lib.kept else {
        return Ok(0);
    };
    let mut deleted = 0;
    loop {
        {
            let held = hold(dir).await?;
            let until = Instant::now() + shared::STEP;
            let there = protected(&held, kept, store)?;
            let mut roots = kept.roots();
            roots.extend(there.roots.iter().map(String::as_str));
            let (went, done) = keep::sweep_own_until(store, &roots, &there.files, Some(until))
                .map_err(|e| e.to_string())?;
            deleted += went;
            if done {
                return Ok(deleted);
            }
        }
        tokio::time::sleep(shared::BETWEEN).await;
    }
}

/// What came of a video's files as this app let it go.
#[derive(Debug, Default)]
struct Dropped {
    /// How many were deleted.
    deleted: usize,
    /// Those that stay though no kept video uses them: this app did not put them in the store,
    /// or `published.json` names them.
    stay: BTreeSet<String>,
}

/// Delete the files of the video `root` that this app put in the store itself, but those a kept
/// video or the one playing uses, whatever its address (two addresses may share a hash list),
/// and those [`protected`] names ([`keep::delete_own_until`]). A video whose hash list this app
/// did not put there loses nothing: a nutflixd may seed it from the same store. Nothing goes
/// while `kept.json` cannot be read; nothing, an error, while which files `published.json`
/// protects is not known. In steps of a second at most, each under the lock on `dir`
/// ([`hold`]) and each reading again what is protected, so that a nutflixd on the same
/// directory never waits long, and what it comes to protect in between is spared.
async fn delete_unowned(
    lib: &Library,
    store: &FsStore,
    dir: &Path,
    root: &str,
) -> Result<Dropped, String> {
    let mut dropped = Dropped::default();
    let Some(kept) = &lib.kept else {
        return Ok(dropped);
    };
    loop {
        {
            let held = hold(dir).await?;
            let until = Instant::now() + shared::STEP;
            let there = protected(&held, kept, store)?;
            let mut roots = lib.protected_roots();
            roots.extend(there.roots.iter().map(String::as_str));
            let (went, here, done) =
                keep::delete_own_until(store, root, &roots, &there.files, Some(until))
                    .map_err(|e| format!("its files could not all be deleted: {e}"))?;
            dropped.deleted += went.files;
            if done {
                dropped.stay = here;
                return Ok(dropped);
            }
        }
        tokio::time::sleep(shared::BETWEEN).await;
    }
}

/// Let go of the revision `root` of the video `a` in the node (that revision alone: another
/// kept or playing at the address stays, [`Daemon::release`]), then delete its files as
/// [`delete_unowned`] does. It waits in [`Library::pending`] until both are done, so that
/// what fails is tried again ([`retry_pending`]): an error then. While `kept.json` cannot be
/// read it waits too, and nothing is let go of or deleted: the list may name it.
async fn drop_video(
    lib: &mut Library,
    daemon: Option<&Daemon>,
    store: &FsStore,
    dir: &Path,
    a: &str,
    root: &str,
) -> Result<Dropped, String> {
    let key = (a.to_owned(), root.to_owned());
    lib.pending.insert(key.clone());
    if lib.kept.is_none() {
        return Err(UNREADABLE.into());
    }
    if let Some(d) = daemon
        && let Err(e) = d.release(a, root).await
    {
        return Err(format!(
            "the node could not let go of it ({e}); its files stay until it does"
        ));
    }
    let dropped = delete_unowned(lib, store, dir, root).await?;
    lib.pending.remove(&key);
    Ok(dropped)
}

/// Try again what [`drop_video`] could not finish ([`Library::pending`]). A revision that
/// plays or is kept again, not paused, is the node's once more: it is taken off, and its own end
/// lets it go. One of a video being watched waits: the node may be taking it up. The room that
/// could not be made is made first ([`meet_cap`]).
async fn retry_pending(lib: &mut Library, daemon: Option<&Daemon>, store: &FsStore, dir: &Path) {
    meet_cap(lib, daemon, store, dir).await;
    let pending: Vec<(String, String)> = lib.pending.iter().cloned().collect();
    for (a, root) in pending {
        let again = lib
            .play
            .as_ref()
            .is_some_and(|p| p.a == a && p.root == root)
            || lib.kept_at(&a, &root).is_some_and(|v| !v.paused);
        if again {
            lib.pending.remove(&(a, root));
        } else if !lib.watching.values().any(|w| *w == a) {
            logged(
                "letting go of a video again",
                drop_video(lib, daemon, store, dir, &a, &root).await,
            );
        }
    }
}

/// The play ended. Unless it is kept at the revision that played, the node lets it go and
/// what this app fetched for it is deleted: a play shorter than the minute keeps nothing
/// (NFX-18 §2.1). While `kept.json` cannot be read, nothing is let go or deleted: it waits
/// ([`drop_video`]).
async fn end_play(
    lib: &mut Library,
    daemon: Option<&Daemon>,
    store: &FsStore,
    dir: &Path,
) -> Result<(), String> {
    let Some(play) = lib.play.take() else {
        return Ok(());
    };
    let ended = if lib.kept_at(&play.a, &play.root).is_some() {
        Ok(())
    } else {
        drop_video(lib, daemon, store, dir, &play.a, &play.root)
            .await
            .map(drop)
    };
    retry_pending(lib, daemon, store, dir).await;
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
/// makes way for this one, its job stopped first whether this one is kept whole or in part;
/// so do the least recently watched, when the cap needs room, once the node has this one. An
/// entry a nutflixd on the same directory moved to another revision since stays, and this one
/// is not kept. An older revision kept for `published` is added to `published.json` before
/// anything changes, so that its files stay ([`record_if_published`]); when it cannot be (the
/// record cannot be written, or that revision's hash list cannot be read, so which files are
/// its is not known), this one is not kept. Until the notice about sharing is answered,
/// nothing is decided ([`Decision::Later`]).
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
    // Paused by its user in a node's library ([`to_start`]): nothing of it is kept, fetched or
    // seeded, at any revision, and its entry stays as it is, paused.
    if lib
        .kept
        .as_ref()
        .and_then(|k| k.get(&play.a))
        .is_some_and(|v| v.paused)
    {
        return Decision::Not(PAUSED.into());
    }
    let before = lib.kept_at(&play.a, &play.root).cloned();
    if before.as_ref().is_some_and(|v| !v.partial) {
        return Decision::Kept;
    }
    if !settings.share {
        return Decision::Not("sharing is off".into());
    }
    // Not before the notice about sharing is answered: the answer may turn sharing off, and
    // until then nothing is settled.
    if !settings.keep_notice_seen {
        return Decision::Later;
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
    let (mut evict, fits) = after.to_evict(settings.cap(), Some(size), &[]);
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
        // Watched; the reasons of an entry it replaces stay (`Kept::insert`).
        reasons: keep::Reasons::default(),
        paused: false,
    };
    // From here to the save under one hold of the lock: what a nutflixd on the same directory
    // wrote of this address since the list was read counts.
    let undo = kept.clone();
    // Whether what makes room leaves the list as this one enters it. For one kept whole, only
    // when the list is full: otherwise once the node has it, since a keep that fails must
    // leave them as they are, whatever a nutflixd does to them meanwhile.
    let at_once;
    let mut evicted;
    let on_disk = {
        let held = match hold(dir).await {
            Ok(held) => held,
            Err(e) => return Decision::Not(e),
        };
        let on_disk = match Kept::load(&dir.join("kept.json")) {
            Ok(on_disk) => on_disk,
            Err(e) => return Decision::Not(format!("{UNREADABLE}: {e}")),
        };
        let there = on_disk.get(&play.a);
        if there.is_some_and(|v| v.paused) {
            return Decision::Not(PAUSED.into());
        }
        // At a revision that is neither this one nor the one known here: a nutflixd added or
        // published it since, and it stays as it is.
        let known = replaced.as_ref().map(|v| v.root.as_str());
        if there.is_some_and(|v| v.root != play.root && Some(v.root.as_str()) != known) {
            return Decision::Not(MOVED.into());
        }
        // An older revision this node published: its files are recorded first, so that they
        // stay once it has made way (they may be the only copy). Not recorded, nothing
        // changes: it stays kept, and this play is not.
        if let Some(old) = replaced.as_ref().filter(|v| v.root != play.root)
            && let Err(e) = record_if_published(&held, store, old, there)
        {
            return Decision::Not(format!(
                "this node published the revision kept before, and its files could not be \
                 recorded in published.json first, so that one stays kept: {e}"
            ));
        }
        at_once = !whole || (there.is_none() && on_disk.videos().len() >= keep::MAX_KEPT);
        let now_out = if at_once {
            std::mem::take(&mut evict)
        } else {
            Vec::new()
        };
        match lib.commit_evict(&held, now_out, Some(&entry)) {
            Ok(left) => evicted = left,
            Err(e) => return Decision::Not(e),
        }
        on_disk
    };
    let mut failed = None;
    if whole && let Some(d) = daemon {
        if let Err(e) = d.keep(&play.a, &play.root, ids.as_deref()).await {
            // The list says what runs: it is not kept after all.
            logged(
                "kept.json",
                undo_keep(lib, dir, &entry, &undo, &on_disk).await,
            );
            failed = Some(e.to_string());
        } else {
            lib.budget.spend(now, size);
        }
    }
    // The keep stands though the room cannot be made now: it is made later ([`meet_cap`]).
    if !at_once && failed.is_none() {
        evicted = take_off(lib, dir, evict, settings.cap()).await;
    }
    for v in evicted {
        logged(
            "letting go of a video that made room",
            drop_video(lib, daemon, store, dir, &v.a, &v.root).await,
        );
    }
    if let Some(why) = failed {
        return Decision::Not(why);
    }
    // An older revision kept here makes way: the node lets go of it (a keep of this one did
    // already; one kept in part did not, and its job ran on), then its files go but those
    // another video uses. What cannot be done yet waits ([`drop_video`]). The play goes on.
    if let Some(old) = replaced.filter(|v| v.root != play.root) {
        logged(
            "letting go of an older revision",
            drop_video(lib, daemon, store, dir, &old.a, &old.root).await,
        );
    }
    if whole {
        Decision::Kept
    } else {
        Decision::Partly
    }
}

/// Undo what [`keep_playing`] saved for `entry`, when the node could not keep it: its address
/// has the entry it had, here (`before`) and in `kept.json` (`on_disk`), where what a nutflixd
/// did to it since stays ([`Kept::undo`]). When it has made this revision its own since
/// (published it, say), the file keeps that, and the list here still has the entry before: it
/// says what this viewer's node keeps, and a removal here takes that one alone.
async fn undo_keep(
    lib: &mut Library,
    dir: &Path,
    entry: &KeptVideo,
    before: &Kept,
    on_disk: &Kept,
) -> Result<(), String> {
    let held = hold(dir).await?;
    let kept = lib.kept.as_mut().ok_or(UNREADABLE)?;
    change_kept("nutflix-viewer", &held, |k| {
        k.undo(&entry.a, on_disk, |k| keep_in(k, entry));
    })
    .map_err(|e| format!("the list of kept videos could not be saved: {e}"))?;
    kept.undo(&entry.a, before, |k| keep_in(k, entry));
    Ok(())
}

/// What a removal did with the video's files, for the page: how many it deleted, and how many
/// it found and left ([`Dropped`]). With neither, files of it may be here all the same: a
/// revision that this app has let go of before is no longer known.
#[derive(Debug, Default, PartialEq, Eq, Serialize)]
struct Removed {
    deleted: usize,
    stay: usize,
}

/// Remove the video `a`: from the kept list (saved before anything else: a removal the
/// list does not record is no removal), then the node lets go of each revision of it there is
/// and their files are deleted (but those another kept video or the one playing uses), and
/// last it leaves the history. Every revision is recorded in [`Library::pending`] before any
/// is let go of, and stays there until it is gone: one that fails does not stop the rest, and
/// the history keeps the video until every one is gone, so that removing it again finishes.
/// A watch of it begun before this records nothing. A video kept for `published` is added to
/// `published.json` before anything changes ([`record_if_published`]): it leaves the list and
/// the history, and its files stay (they may be the only copy). When it cannot be (the record
/// cannot be written, or its hash list cannot be read, so which files are its is not known),
/// nothing changes, and the error says why. The revision kept here alone leaves `kept.json`:
/// one a nutflixd on the same directory added or published at the address since stays its own.
async fn remove_video(
    lib: &mut Library,
    daemon: Option<&Daemon>,
    store: &FsStore,
    dir: &Path,
    a: &str,
) -> Result<Removed, String> {
    if !lib.reload_kept(dir) {
        return Err(format!(
            "{UNREADABLE}; this computer's copy is left as it is"
        ));
    }
    let removed = lib.kept.as_ref().and_then(|k| k.get(a)).cloned();
    if let Some(v) = &removed {
        // A video this node published: its files are recorded first, so that they stay once
        // it has left the list (they may be the only copy). Not recorded, nothing changes.
        let held = hold(dir).await?;
        let on_disk = Kept::load(&dir.join("kept.json"))
            .map_err(|e| format!("{UNREADABLE}: {e}; this computer's copy is left as it is"))?;
        record_if_published(&held, store, v, on_disk.get(a)).map_err(|e| {
            format!(
                "this node published it, and its files could not be recorded in published.json \
                 first, so nothing was removed: {e}"
            )
        })?;
        lib.commit_held(&held, |k| {
            if k.get(a).is_some_and(|there| there.root == v.root) {
                k.remove(a);
            }
        })?;
    }
    *lib.removals.entry(a.to_owned()).or_default() += 1;
    let playing = lib.play.take_if(|p| p.a == a).map(|p| p.root);
    for root in removed.map(|v| v.root).into_iter().chain(playing) {
        lib.pending.insert((a.to_owned(), root));
    }
    let roots: Vec<String> = lib
        .pending
        .iter()
        .filter(|(p, _)| p == a)
        .map(|(_, root)| root.clone())
        .collect();
    let (mut all, mut failed) = (Dropped::default(), None);
    for root in &roots {
        match drop_video(lib, daemon, store, dir, a, root).await {
            Ok(one) => {
                all.deleted += one.deleted;
                all.stay.extend(one.stay);
            }
            Err(e) => failed = failed.or(Some(e)),
        }
    }
    if let Some(e) = failed {
        return Err(e);
    }
    let before = lib.history.clone();
    if lib.history.remove(a).is_some()
        && let Err(e) = lib.save_history(dir)
    {
        lib.history = before;
        return Err(format!(
            "it is still in the history, which could not be saved: {e}"
        ));
    }
    retry_pending(lib, daemon, store, dir).await;
    // One that stayed for one revision may have gone with another.
    all.stay.retain(|f| store.has(f));
    Ok(Removed {
        deleted: all.deleted,
        stay: all.stay.len(),
    })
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
    /// The play's number ([`Play::id`]), for the page's reports on it.
    play: u64,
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
        // Before the last play ends: what its end lets go of spares this video.
        lib.last_watch += 1;
        let n = lib.last_watch;
        lib.watching.insert(n, a.clone());
        if lib.play.as_ref().is_some_and(|p| p.a != a) {
            logged(
                "ending the last play",
                end_play(&mut lib, Some(&*daemon), &store, &state.dir).await,
            );
        }
        (n, lib.removals.get(&a).copied().unwrap_or(0))
    };
    let watched = daemon.watch(&a, WATCH_TIMEOUT).await;
    let mut guard = state.library.lock().await;
    let lib = &mut *guard;
    lib.watching.remove(&n);
    let m = watched.map_err(|e| e.to_string())?;
    let (root, title) = (m.root_hex(), m.title.clone());
    let video = m.addr.to_string();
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
                drop_video(lib, Some(&*daemon), &store, &state.dir, &a, &root).await,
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
        // The same play goes on, the page's reports on it numbered anew.
        Some(p) if p.a == a && p.root == root => lib.play = Some(Play { id: n, ..p }),
        earlier => {
            // A play's record is its own revision's: another root at this address is a new
            // play, and an older revision kept is no proof that this one is.
            lib.play = Some(Play {
                id: n,
                a: a.clone(),
                root: root.clone(),
                title: title.clone(),
                manifest: Some(m),
                decided: lib.kept_at(&a, &root).is_some_and(|v| !v.partial),
                not_kept: None,
            });
            if let Some(old) = earlier
                && lib.kept_at(&old.a, &old.root).is_none()
            {
                // The revision that played before, not kept: the node lets go of it (that
                // revision alone: its watch of this address goes on, the new revision's now),
                // and its files go but those another video uses. While kept.json cannot be
                // read, it waits ([`drop_video`]).
                logged(
                    "letting go of the revision played before",
                    drop_video(lib, Some(&*daemon), &store, &state.dir, &old.a, &old.root).await,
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
            })
            .await,
        );
    }
    let resume = lib.history.get(&a).map_or(0, |w| w.position);
    Ok(Watched {
        play: n,
        a,
        root,
        title,
        video,
        resume,
    })
}

/// The page's report on the video playing (`a` at the revision `root`, the play numbered
/// `play`): where playback is (`position`) and how many seconds of it have played (`played`,
/// seeks not counted). Once the minute has played the video is kept, if sharing is on. A
/// report about another play, an earlier one of the same video included, is dropped.
#[tauri::command]
async fn progress(
    state: State<'_, AppState>,
    play: u64,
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
        .filter(|p| p.id == play && p.a == a && p.root == root)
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
            Some(_) if settings.share && !settings.keep_notice_seen => {
                "playing; kept after a minute, once the notice about sharing is answered".into()
            }
            Some(_) if settings.share => "playing; kept after a minute".into(),
            Some(_) => "playing; not kept (sharing is off)".into(),
            None => "not kept".into(),
        };
    };
    if kept.paused {
        return format!("kept; {PAUSED}");
    }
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
    Ok(history_items(&lib, known, &settings, &videos))
}

/// The history as the page shows it, `known` whether `kept.json` could be read.
fn history_items(
    lib: &Library,
    known: bool,
    settings: &Settings,
    videos: &BTreeMap<String, VideoState>,
) -> Vec<HistoryItem> {
    let mut items: Vec<HistoryItem> = lib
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
                    keep_state(kept, settings, videos.get(&w.a), play)
                } else {
                    UNREADABLE.into()
                },
            }
        })
        .collect();
    // A kept video the history no longer lists (it remembers the last 500) is shown all the
    // same, after them: it is on this computer, and Remove is how it goes.
    if let Some(kept) = &lib.kept {
        items.extend(
            kept.videos()
                .iter()
                .filter(|v| lib.history.get(&v.a).is_none())
                .map(|v| HistoryItem {
                    a: v.a.clone(),
                    title: v.title.clone(),
                    position: 0,
                    watched_at: v.last_watched,
                    kept: true,
                    state: keep_state(
                        Some(v),
                        settings,
                        videos.get(&v.a),
                        lib.play.as_ref().filter(|p| p.a == v.a),
                    ),
                }),
        );
    }
    items
}

/// Remove a video from the history, and this computer's copy with it: it is no longer
/// kept or seeded, and its files are deleted ([`remove_video`]), but never those this app did
/// not fetch, nor those of a video this node published. The page stops it first if it is
/// playing, and says what came of it. An error says what is left to do; removing it again does
/// it.
#[tauri::command]
async fn remove(state: State<'_, AppState>, a: String) -> Result<Removed, String> {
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

/// The list of the files this app put in the store itself. While it cannot be read, those of
/// before this start are not known, so they stay, and the file is left as it is.
fn load_fetched(dir: &Path) -> Written {
    Written::open(dir.join(FETCHED)).unwrap_or_else(|e| {
        nutflixd::status!(
            "nutflix-viewer: {FETCHED}: {e}; nothing fetched before this start is deleted"
        );
        Written::default()
    })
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
            let fetched = load_fetched(&dir);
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
                fetched: Arc::new(fetched),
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
#[path = "../../nutflixd/tests/common/ports.rs"]
mod ports;

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::path::{Path, PathBuf};

    use super::{
        DEFAULT_CAP_GIB, Decision, Library, PAUSED, Play, Removed, SETTINGS_VERSION, Settings,
        SettingsForm, UNREADABLE, UNREADABLE_PUBLISHED, checked, drop_video, end_play,
        history_items, keep_playing, keep_state, load_fetched, load_settings, remove_video,
        retry_pending, served_file, sweep_store, to_start,
    };
    use nutflixd::daemon::{Config, Daemon, VideoState};
    use nutflixd::keep::{self, ContentStore as _, FsStore, History, Kept, KeptVideo};
    use nutflixd::library::{Library as NodeLibrary, change_kept};
    use nutflixd::shared::Held;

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
            reasons: keep::Reasons::default(),
            paused: false,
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
            id: 1,
            a: "a".into(),
            root: "r".into(),
            title: String::new(),
            manifest: None,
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
        let unanswered = Settings {
            keep_notice_seen: false,
            ..on.clone()
        };
        assert!(
            keep_state(None, &unanswered, None, Some(&play(None)))
                .contains("once the notice about sharing is answered")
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

    /// The store in `dir` as this app opens it: what it puts there is this app's.
    fn own_store(dir: &Path) -> FsStore {
        node_store(dir).recording(std::sync::Arc::new(load_fetched(dir)))
    }

    /// The same store as another program opens it, a nutflixd say: what it puts there is not
    /// this app's.
    fn node_store(dir: &Path) -> FsStore {
        FsStore::open(dir.join("store")).unwrap()
    }

    /// `bytes` put into `store`: their sha256.
    fn put(store: &FsStore, bytes: &[u8]) -> String {
        store.put(bytes).unwrap()
    }

    /// A video of two renditions (720p, 360p: an init and two segments each) put whole in
    /// `store`: its root, and the first segment of 360p.
    fn two_renditions(store: &FsStore) -> (String, String) {
        two_renditions_of(store, "video-two")
    }

    /// [`two_renditions`], of the video `id`: the same files under another hash list.
    fn two_renditions_of(store: &FsStore, id: &str) -> (String, String) {
        let video = format!("nfx:testnet:1:{id}");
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
            "v": 1, "video": video, "files": files, "renditions": renditions,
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
            id: 1,
            a: a.into(),
            root: root.into(),
            title: "t".into(),
            manifest: None,
            decided: false,
            not_kept: None,
        })
    }

    /// A video of one rendition and one segment, its bytes `tag`'s own, put whole in `store`:
    /// its root, and its segment.
    fn small_video(store: &FsStore, tag: &str) -> (String, String) {
        let seg_bytes = format!("{tag} segment");
        let seg = put(store, seg_bytes.as_bytes());
        let text = format!("#EXTM3U\n#EXTINF:2.0,\n{seg}.m4s\n#EXT-X-ENDLIST\n");
        let playlist = put(store, text.as_bytes());
        let list = serde_json::json!({
            "v": 1, "video": format!("nfx:testnet:1:{tag}"),
            "files": [
                { "name": "720p-0.m4s", "role": "segment", "sha256": seg, "size": seg_bytes.len() },
                { "name": "720p.m3u8", "role": "playlist", "sha256": playlist, "size": text.len() },
            ],
            "renditions": [{ "id": "720p", "playlist": "720p.m3u8", "bandwidth": 1 }],
        });
        (put(store, list.to_string().as_bytes()), seg)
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
        let store = own_store(&dir);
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
        end_play(&mut lib, None, &store, &dir).await.unwrap();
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
        let store = own_store(&dir);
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
        // The play's end lets nothing go: it waits until the list can be read.
        assert!(end_play(&mut lib, None, &store, &dir).await.is_err());
        assert!(lib.pending.contains(&("v".to_owned(), root.clone())));
        assert!(keep::is_whole(&store, &root), "no file deleted");
        assert_eq!(std::fs::read(dir.join("kept.json")).unwrap(), b"not a list");

        // Readable again, it is read again, and what waited goes.
        std::fs::remove_file(dir.join("kept.json")).unwrap();
        remove_video(&mut lib, None, &store, &dir, "v")
            .await
            .unwrap();
        assert!(lib.kept.is_some() && lib.history.get("v").is_none());
        assert!(lib.pending.is_empty());
        assert!(!store.dir().join(&root).exists(), "its files went");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// While the kept list cannot be read, a revision to let go of (an overtaken watch's, say)
    /// is neither let go of nor deleted: it waits, and goes once the list can be read.
    #[tokio::test]
    async fn nothing_is_let_go_of_while_the_kept_list_cannot_be_read() {
        let dir = tmp("unknown-owner");
        let store = own_store(&dir);
        let (root, _) = small_video(&store, "w");
        let mut lib = Library::new(None, History::default());
        assert!(
            drop_video(&mut lib, None, &store, &dir, "w", &root)
                .await
                .is_err()
        );
        assert!(lib.pending.contains(&("w".to_owned(), root.clone())));
        assert!(keep::is_whole(&store, &root));
        lib.kept = Some(Kept::default());
        drop_video(&mut lib, None, &store, &dir, "w", &root)
            .await
            .unwrap();
        assert!(lib.pending.is_empty());
        assert!(!store.dir().join(&root).exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A removal records every revision of the video before it lets go of any: one whose files
    /// cannot all be deleted stays recorded, the others go all the same, and the history keeps
    /// the video until removing it again finishes.
    #[tokio::test]
    async fn a_removal_that_fails_halfway_loses_no_revision() {
        let dir = tmp("remove-halfway");
        let store = own_store(&dir);
        let (kept_root, stuck) = small_video(&store, "old");
        let (played_root, _) = small_video(&store, "new");
        let mut lib = library(&dir);
        lib.commit_kept(&dir, |k| k.insert(kept_video("v", &kept_root)))
            .await
            .unwrap();
        lib.history.record("v", "t", 1);
        lib.play = playing("v", &played_root);
        // A directory under a file's name, with the file's time, so that it passes for this
        // app's: unlinking it fails, whoever runs the test.
        let path = store.dir().join(&stuck);
        let at = std::fs::metadata(&path).unwrap().modified().unwrap();
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        std::fs::write(path.join("in"), b"").unwrap();
        std::fs::File::open(&path)
            .unwrap()
            .set_modified(at)
            .unwrap();

        assert!(
            remove_video(&mut lib, None, &store, &dir, "v")
                .await
                .is_err()
        );
        let waiting: Vec<&(String, String)> = lib.pending.iter().collect();
        assert_eq!(waiting, [&("v".to_owned(), kept_root.clone())]);
        assert!(!store.dir().join(&played_root).exists(), "the other went");
        assert!(lib.history.get("v").is_some(), "kept until it is done");
        assert!(!Kept::load(&dir.join("kept.json")).unwrap().contains("v"));

        std::fs::remove_dir_all(store.dir().join(&stuck)).unwrap();
        remove_video(&mut lib, None, &store, &dir, "v")
            .await
            .unwrap();
        assert!(lib.pending.is_empty());
        assert!(!store.dir().join(&kept_root).exists());
        assert!(lib.history.get("v").is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Nothing is kept before the notice about sharing is answered, and nothing is refused
    /// either: once it is, the next report keeps the video.
    #[tokio::test]
    async fn a_minute_played_before_the_notice_is_answered_keeps_once_it_is() {
        let dir = tmp("notice");
        let store = own_store(&dir);
        let (root, seg) = two_renditions(&store);
        let mut lib = library(&dir);
        lib.play = playing("v", &root);
        for _ in 0..keep::BUDGET_VIDEOS {
            lib.budget.spend(super::unix_now(), 1);
        }
        let served = BTreeSet::from([seg]);
        let unanswered = Settings {
            keep_notice_seen: false,
            ..sharing()
        };
        assert_eq!(
            keep_playing(&mut lib, None, &unanswered, &store, &dir, &served).await,
            Decision::Later
        );
        assert!(!lib.kept.as_ref().unwrap().contains("v"));
        assert_eq!(
            keep_playing(&mut lib, None, &sharing(), &store, &dir, &served).await,
            Decision::Partly
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A kept video the history no longer lists is shown all the same, once, so that it can
    /// be removed.
    #[test]
    fn a_kept_video_the_history_forgot_is_still_shown() {
        let mut lib = Library::new(Some(Kept::default()), History::default());
        if let Some(k) = lib.kept.as_mut() {
            k.insert(kept_video("old", "r1"));
            k.insert(kept_video("both", "r2"));
        }
        lib.history.record("both", "t", 5);
        let none = std::collections::BTreeMap::new();
        let items = history_items(&lib, true, &sharing(), &none);
        let shown: Vec<(&str, bool)> = items.iter().map(|h| (h.a.as_str(), h.kept)).collect();
        assert_eq!(shown, [("both", true), ("old", true)]);
    }

    #[tokio::test]
    async fn a_removal_is_saved_before_anything_goes_and_spares_a_root_kept_elsewhere() {
        let dir = tmp("remove");
        let store = own_store(&dir);
        let (root, _) = two_renditions(&store);
        let mut lib = library(&dir);
        lib.commit_kept(&dir, |k| {
            k.insert(kept_video("one", &root));
            k.insert(kept_video("two", &root));
        })
        .await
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
        // keeps under the same root stay, and are not counted.
        assert_eq!(
            remove_video(&mut lib, None, &store, &dir, "one").await,
            Ok(Removed::default())
        );
        let on_disk = Kept::load(&dir.join("kept.json")).unwrap();
        assert!(!on_disk.contains("one") && on_disk.contains("two"));
        assert!(lib.history.get("one").is_none());
        assert!(keep::is_whole(&store, &root), "two still keeps them");
        assert_eq!(lib.removals.get("one"), Some(&1));

        // The last owner gone, so are its files: four of each rendition, and the hash list.
        assert_eq!(
            remove_video(&mut lib, None, &store, &dir, "two").await,
            Ok(Removed {
                deleted: 9,
                stay: 0
            })
        );
        assert!(!store.dir().join(&root).exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A video paused in a nutflixd library that wrote `kept.json` is not started, a minute of
    /// it played keeps nothing (here a newer revision, kept in part with the budget spent,
    /// would have taken its place), and a rewrite of the list keeps its reasons and its pause.
    #[tokio::test]
    async fn a_video_paused_in_a_library_is_neither_started_nor_kept_again() {
        let dir = tmp("paused");
        let store = own_store(&dir);
        let (root, seg) = two_renditions(&store);
        let (old, _) = small_video(&store, "old");
        let a = |id: &str| format!("38504:{}:nfx:testnet:1:{id}", "a".repeat(64));
        let (paused, on, part, fresh) = (
            a("video-paused"),
            a("video-on"),
            a("video-part"),
            a("video-fresh"),
        );
        let downloaded = keep::Reasons::of(keep::Reason::Downloaded);
        let mut lib = library(&dir);
        lib.commit_kept(&dir, |k| {
            k.insert(KeptVideo {
                paused: true,
                reasons: downloaded.clone(),
                ..kept_video(&paused, &old)
            });
            k.insert(kept_video(&on, &old));
            k.insert(KeptVideo {
                partial: true,
                ..kept_video(&part, &old)
            });
        })
        .await
        .unwrap();
        let started: Vec<&str> = to_start(lib.kept.as_ref().unwrap().videos())
            .map(|v| v.a.as_str())
            .collect();
        assert_eq!(started, [on.as_str()]);
        let entry = lib.kept.as_ref().unwrap().get(&paused).cloned();
        assert_eq!(
            keep_state(entry.as_ref(), &sharing(), None, None),
            format!("kept; {PAUSED}")
        );

        for _ in 0..keep::BUDGET_VIDEOS {
            lib.budget.spend(super::unix_now(), 1);
        }
        let served = BTreeSet::from([seg]);
        lib.play = playing(&paused, &root);
        assert_eq!(
            keep_playing(&mut lib, None, &sharing(), &store, &dir, &served).await,
            Decision::Not(PAUSED.into())
        );
        // Another video kept in part rewrites the list: the paused one stays as it was.
        lib.play = playing(&fresh, &root);
        assert_eq!(
            keep_playing(&mut lib, None, &sharing(), &store, &dir, &served).await,
            Decision::Partly
        );
        let saved = Kept::load(&dir.join("kept.json")).unwrap();
        let v = saved.get(&paused).unwrap();
        assert!(v.paused && v.root == old, "{v:?}");
        assert_eq!(v.reasons, downloaded);
        assert!(saved.get(&fresh).is_some_and(|v| v.partial && !v.paused));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A video this node published, removed from a nutflixd library without its files: it
    /// leaves `kept.json` and stays in `published.json`. The sweep at the viewer's next start
    /// leaves its files (they may be the only copy), and so does the end of a play of it; a video
    /// of this app's own that nothing names still goes.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_published_video_removed_without_its_files_keeps_them_through_the_start_sweep() {
        let dir = tmp("published-sweep");
        let store = own_store(&dir);
        let (root, seg) = small_video(&store, "own");
        let a = format!("38504:{}:nfx:testnet:1:video-own", "a".repeat(64));
        let path = dir.join("kept.json");
        let mut kept = Kept::default();
        kept.insert(KeptVideo {
            reasons: keep::Reasons::of(keep::Reason::Published),
            ..kept_video(&a, &root)
        });
        kept.save(&path).unwrap();

        // The node's library removes it, its files staying.
        let node = Daemon::start(Config {
            store: dir.join("store"),
            no_portmapper: true,
            ..Config::default()
        })
        .await
        .unwrap();
        let node_library = NodeLibrary::open(&path, u64::MAX).unwrap();
        assert_eq!(node_library.remove(&node, &a, false).await.unwrap(), 0);
        node.shutdown().await;
        let (left, _) = small_video(&store, "left");

        // The viewer starts on the same directory: its list no longer names the video.
        let mut lib = library(&dir);
        assert!(!lib.kept.as_ref().unwrap().contains(&a));
        assert_eq!(sweep_store(&lib, &store, &dir).await, Ok(3));
        assert!(keep::is_whole(&store, &root), "the published copy stays");
        assert!(!store.dir().join(&left).exists());
        // A play of it ends: the node lets go of it, and none of its files is deleted.
        drop_video(&mut lib, None, &store, &dir, &a, &root)
            .await
            .unwrap();
        assert!(keep::is_whole(&store, &root));
        assert!(store.dir().join(&seg).exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// While `published.json` is there but cannot be read (here a JSON array, which a nutflixd
    /// library refuses to open on as well), nothing is deleted, by the sweep at the start or by
    /// the end of a play, and the error says why; once it can be read, both go on.
    #[tokio::test]
    async fn nothing_is_deleted_while_the_published_record_cannot_be_read() {
        let dir = tmp("published-unreadable");
        let store = own_store(&dir);
        let (root, _) = small_video(&store, "w");
        let (left, _) = small_video(&store, "left");
        std::fs::write(dir.join("published.json"), b"[{}]").unwrap();
        let mut lib = Library::new(Some(Kept::default()), History::default());

        let e = sweep_store(&lib, &store, &dir).await.unwrap_err();
        assert!(e.starts_with(UNREADABLE_PUBLISHED), "{e}");
        assert!(
            drop_video(&mut lib, None, &store, &dir, "w", &root)
                .await
                .is_err()
        );
        assert!(lib.pending.contains(&("w".to_owned(), root.clone())));
        assert!(keep::is_whole(&store, &root));
        assert!(store.dir().join(&left).exists());

        // Readable again: what waited goes, and so does what the sweep left.
        std::fs::write(dir.join("published.json"), br#"{"videos":{}}"#).unwrap();
        drop_video(&mut lib, None, &store, &dir, "w", &root)
            .await
            .unwrap();
        assert!(lib.pending.is_empty());
        assert!(!store.dir().join(&root).exists());
        assert_eq!(sweep_store(&lib, &store, &dir).await, Ok(3));
        assert!(!store.dir().join(&left).exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// An entry kept for `published` that `published.json` does not name yet is added to it
    /// before it leaves the list: a removal, and a newer revision a play keeps in its place,
    /// leave its files (they may be the only copy), and so does the sweep at the next start.
    /// While the record cannot be written (a directory stands where it goes), neither changes
    /// anything: the entry stays, the play is not kept, and no file goes.
    #[tokio::test]
    async fn a_published_entry_is_recorded_before_it_leaves_the_list() {
        let dir = tmp("published-first");
        let store = own_store(&dir);
        let (old, old_seg) = small_video(&store, "old");
        let (gone, gone_seg) = small_video(&store, "gone");
        let (new, seg) = two_renditions(&store);
        let a = |id: &str| format!("38504:{}:nfx:testnet:1:{id}", "a".repeat(64));
        let (replaced, removed) = (a("video-replaced"), a("video-removed"));
        let published = keep::Reasons::of(keep::Reason::Published);
        let mut lib = library(&dir);
        lib.commit_kept(&dir, |k| {
            k.insert(KeptVideo {
                reasons: published.clone(),
                ..kept_video(&replaced, &old)
            });
            k.insert(KeptVideo {
                reasons: published.clone(),
                ..kept_video(&removed, &gone)
            });
        })
        .await
        .unwrap();
        lib.history.record(&removed, "t", 1);
        // Kept in part, so that no node is needed.
        for _ in 0..keep::BUDGET_VIDEOS {
            lib.budget.spend(super::unix_now(), 1);
        }
        let served = BTreeSet::from([seg]);
        let saved = std::fs::read(dir.join("kept.json")).unwrap();
        let whole = |roots: &[&String]| roots.iter().all(|r| keep::is_whole(&store, r));

        // The record cannot be written: nothing changes.
        std::fs::create_dir(dir.join("published.json")).unwrap();
        let e = remove_video(&mut lib, None, &store, &dir, &removed)
            .await
            .unwrap_err();
        assert!(e.contains("nothing was removed"), "{e}");
        lib.play = playing(&replaced, &new);
        let decision = keep_playing(&mut lib, None, &sharing(), &store, &dir, &served).await;
        assert!(
            matches!(&decision, Decision::Not(why) if why.contains("stays kept")),
            "{decision:?}"
        );
        assert_eq!(std::fs::read(dir.join("kept.json")).unwrap(), saved);
        assert!(lib.history.get(&removed).is_some());
        assert!(lib.removals.is_empty() && lib.pending.is_empty());
        assert!(whole(&[&old, &gone]));
        std::fs::remove_dir(dir.join("published.json")).unwrap();

        // Recorded first: the newer revision takes the old one's place, the other video is
        // removed, and neither copy goes.
        assert_eq!(
            keep_playing(&mut lib, None, &sharing(), &store, &dir, &served).await,
            Decision::Partly
        );
        remove_video(&mut lib, None, &store, &dir, &removed)
            .await
            .unwrap();
        let on_disk = Kept::load(&dir.join("kept.json")).unwrap();
        assert!(on_disk.get(&replaced).is_some_and(|v| v.root == new));
        assert!(!on_disk.contains(&removed) && lib.history.get(&removed).is_none());
        assert!(lib.pending.is_empty());
        let held = Held::take(&dir).await.unwrap();
        let recorded = nutflixd::library::protected(&held, &on_disk, &store)
            .unwrap()
            .files;
        drop(held);
        for f in [&old, &old_seg, &gone, &gone_seg] {
            assert!(recorded.contains(f), "{f} recorded");
        }
        assert!(whole(&[&old, &gone]));
        // The sweep at the next start leaves them too.
        assert_eq!(sweep_store(&lib, &store, &dir).await, Ok(0));
        assert!(whole(&[&old, &gone, &new]));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// An entry kept for `published` whose hash list is gone, its segment still here: which
    /// files are its is not known. A newer revision a play keeps does not take its place, a
    /// removal does not take it out, and the sweep at the start deletes nothing; each says why,
    /// and nothing changes. Once the hash list is back, the newer revision takes its place, and
    /// the old one's files stay, recorded, through the sweep.
    #[tokio::test]
    async fn a_published_entry_whose_hash_list_cannot_be_read_stays_as_it_is() {
        let dir = tmp("published-no-list");
        let store = own_store(&dir);
        let (old, old_seg) = small_video(&store, "old");
        let (new, seg) = two_renditions(&store);
        let (left, _) = small_video(&store, "left");
        let a = format!("38504:{}:nfx:testnet:1:video-own", "a".repeat(64));
        let mut lib = library(&dir);
        lib.commit_kept(&dir, |k| {
            k.insert(KeptVideo {
                reasons: keep::Reasons::of(keep::Reason::Published),
                ..kept_video(&a, &old)
            });
        })
        .await
        .unwrap();
        lib.history.record(&a, "t", 1);
        // Kept in part, so that no node is needed.
        for _ in 0..keep::BUDGET_VIDEOS {
            lib.budget.spend(super::unix_now(), 1);
        }
        let served = BTreeSet::from([seg]);
        let list = std::fs::read(store.dir().join(&old)).unwrap();
        std::fs::remove_file(store.dir().join(&old)).unwrap();
        let saved = std::fs::read(dir.join("kept.json")).unwrap();

        lib.play = playing(&a, &new);
        let decision = keep_playing(&mut lib, None, &sharing(), &store, &dir, &served).await;
        let Decision::Not(why) = &decision else {
            panic!("{decision:?}");
        };
        assert!(
            why.contains("stays kept") && why.contains("not known"),
            "{why}"
        );
        let e = remove_video(&mut lib, None, &store, &dir, &a)
            .await
            .unwrap_err();
        assert!(
            e.contains("nothing was removed") && e.contains("not known"),
            "{e}"
        );
        let e = sweep_store(&lib, &store, &dir).await.unwrap_err();
        assert!(e.starts_with(UNREADABLE_PUBLISHED), "{e}");
        assert_eq!(std::fs::read(dir.join("kept.json")).unwrap(), saved);
        assert!(!dir.join("published.json").exists());
        assert!(lib.history.get(&a).is_some());
        assert!(lib.removals.is_empty() && lib.pending.is_empty());
        assert!(store.dir().join(&old_seg).exists() && store.dir().join(&left).exists());

        // Its hash list back: the newer revision takes its place, and the old one's files stay.
        assert_eq!(put(&store, &list), old);
        assert_eq!(
            keep_playing(&mut lib, None, &sharing(), &store, &dir, &served).await,
            Decision::Partly
        );
        assert!(
            Kept::load(&dir.join("kept.json"))
                .unwrap()
                .get(&a)
                .is_some_and(|v| v.root == new)
        );
        assert_eq!(sweep_store(&lib, &store, &dir).await, Ok(3));
        assert!(keep::is_whole(&store, &old) && keep::is_whole(&store, &new));
        assert!(!store.dir().join(&left).exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A video this node published, its hash list damaged and its segment still here, removed
    /// from a nutflixd library without its files: the record names its root and marks its files
    /// unknown. The sweep at the viewer's next start then deletes nothing, and says why. Once
    /// the hash list is back, the sweep spares the video's files and deletes what a play left.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_published_video_removed_with_its_files_unknown_stops_the_start_sweep() {
        let dir = tmp("published-unknown-sweep");
        let store = own_store(&dir);
        let (root, seg) = small_video(&store, "own");
        let a = format!("38504:{}:nfx:testnet:1:video-own", "a".repeat(64));
        let path = dir.join("kept.json");
        let mut kept = Kept::default();
        kept.insert(KeptVideo {
            reasons: keep::Reasons::of(keep::Reason::Published),
            ..kept_video(&a, &root)
        });
        kept.save(&path).unwrap();
        let list = std::fs::read(store.dir().join(&root)).unwrap();
        std::fs::write(store.dir().join(&root), b"not the list it names").unwrap();

        // The node's library removes it, its files staying.
        let node = Daemon::start(Config {
            store: dir.join("store"),
            no_portmapper: true,
            ..Config::default()
        })
        .await
        .unwrap();
        let node_library = NodeLibrary::open(&path, u64::MAX).unwrap();
        assert_eq!(node_library.remove(&node, &a, false).await.unwrap(), 0);
        node.shutdown().await;
        let (left, _) = small_video(&store, "left");

        // The viewer starts on the same directory: its sweep deletes nothing.
        let lib = library(&dir);
        assert!(!lib.kept.as_ref().unwrap().contains(&a));
        let e = sweep_store(&lib, &store, &dir).await.unwrap_err();
        assert!(e.starts_with(UNREADABLE_PUBLISHED), "{e}");
        assert!(store.dir().join(&seg).exists() && store.dir().join(&left).exists());

        // Its hash list back: the sweep spares the video and deletes what a play left.
        std::fs::write(store.dir().join(&root), &list).unwrap();
        assert_eq!(sweep_store(&lib, &store, &dir).await, Ok(3));
        assert!(keep::is_whole(&store, &root));
        assert!(!store.dir().join(&left).exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A nutflixd on the same directory changes `kept.json` while the viewer runs. What the
    /// viewer writes after that is its own change alone: an entry the node's user removed is not
    /// brought back, one they paused stays paused and is not kept again by a play, one they
    /// asked for does not make room, and the files of one the viewer does not know of stay
    /// through its deletions and its sweep.
    #[tokio::test]
    async fn what_a_node_changed_in_the_list_since_stays_changed() {
        let dir = tmp("list-shared");
        let store = own_store(&dir);
        let (new, seg) = two_renditions(&store);
        let (old, _) = small_video(&store, "old");
        let (theirs, _) = small_video(&store, "theirs");
        let (left, _) = small_video(&store, "left");
        let a = |id: &str| format!("38504:{}:nfx:testnet:1:{id}", "a".repeat(64));
        let (gone, paused, asked, watched, added) = (
            a("video-gone"),
            a("video-paused"),
            a("video-asked"),
            a("video-watched"),
            a("video-added"),
        );
        let mut lib = library(&dir);
        lib.commit_kept(&dir, |k| {
            for (at, root) in [
                (&gone, &old),
                (&paused, &old),
                (&asked, &new),
                (&watched, &old),
            ] {
                k.insert(kept_video(at, root));
            }
        })
        .await
        .unwrap();
        lib.history.record(&watched, "t", 1);

        // The node's user removes one, pauses one, and asks for two, one of them new.
        let downloaded = keep::Reason::Downloaded;
        change_kept("node", &Held::take(&dir).await.unwrap(), |k| {
            k.remove(&gone);
            k.get_mut(&paused).unwrap().paused = true;
            k.get_mut(&asked)
                .unwrap()
                .reasons
                .insert(downloaded.clone());
            k.insert(KeptVideo {
                reasons: keep::Reasons::of(downloaded.clone()),
                ..kept_video(&added, &theirs)
            });
        })
        .unwrap();
        let on_disk = || Kept::load(&dir.join("kept.json")).unwrap();
        let as_they_left_it = |k: &Kept| {
            assert!(!k.contains(&gone), "not brought back");
            assert!(k.get(&paused).is_some_and(|v| v.paused), "still paused");
            assert!(k.get(&asked).is_some_and(|v| !v.reasons.watched_only()));
            assert!(k.contains(&added));
        };

        // Another's removal, and one that would make room for a play.
        remove_video(&mut lib, None, &store, &dir, &watched)
            .await
            .unwrap();
        as_they_left_it(&on_disk());
        assert!(!on_disk().contains(&watched));
        let made = super::take_off(&mut lib, &dir, vec![kept_video(&asked, &new)], 0).await;
        assert!(
            made.is_empty(),
            "it stays there, so nothing of it is let go of"
        );
        as_they_left_it(&on_disk());
        // It stays here too, and makes no room any more.
        let here = lib.kept.as_mut().unwrap();
        assert!(!here.get(&asked).unwrap().reasons.watched_only());
        assert!(here.to_evict(0, None, &[]).0.iter().all(|v| v.a != asked));
        here.remove(&asked);

        // A minute of another revision of the paused one keeps nothing.
        for _ in 0..keep::BUDGET_VIDEOS {
            lib.budget.spend(super::unix_now(), 1);
        }
        lib.play = playing(&paused, &new);
        let served = BTreeSet::from([seg]);
        assert_eq!(
            keep_playing(&mut lib, None, &sharing(), &store, &dir, &served).await,
            Decision::Not(PAUSED.into())
        );
        as_they_left_it(&on_disk());

        // A minute of the one they asked for, kept in part here, leaves it whole there.
        lib.play = playing(&asked, &new);
        assert_eq!(
            keep_playing(&mut lib, None, &sharing(), &store, &dir, &served).await,
            Decision::Partly
        );
        as_they_left_it(&on_disk());
        let there = on_disk().get(&asked).cloned().unwrap();
        assert!(!there.partial && there.renditions.is_none(), "{there:?}");
        assert!(lib.kept.as_ref().unwrap().get(&asked).unwrap().partial);

        // Only what neither program names goes: the revision of the one the node's user
        // removed is this viewer's still.
        lib.play = None;
        super::delete_unowned(&lib, &store, &dir, &theirs)
            .await
            .unwrap();
        assert_eq!(sweep_store(&lib, &store, &dir).await, Ok(3));
        assert!(!store.dir().join(&left).exists());
        for root in [&new, &old, &theirs] {
            assert!(keep::is_whole(&store, root), "{root}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// What a play kept is undone when the node could not keep it: `kept.json` is as it was
    /// before the play, but for what a nutflixd on the same directory did meanwhile. A video
    /// that would have made room is not touched by the keep that failed: one the node's user
    /// removed or paused meanwhile stays removed, or paused.
    #[tokio::test]
    async fn an_undone_keep_leaves_what_a_node_did_meanwhile() {
        let dir = tmp("undo");
        let a = |id: &str| format!("38504:{}:nfx:testnet:1:{id}", "a".repeat(64));
        let (played, gone, stopped, other) = (
            a("video-play"),
            a("video-gone"),
            a("video-stop"),
            a("video-other"),
        );
        let root = |n: u8| format!("{n:064x}");
        let mut lib = library(&dir);
        lib.commit_kept(&dir, |k| {
            k.insert(kept_video(&played, &root(1)));
            k.insert(kept_video(&gone, &root(2)));
            k.insert(kept_video(&stopped, &root(3)));
        })
        .await
        .unwrap();
        let before = lib.kept.clone().unwrap();
        let on_disk = || Kept::load(&dir.join("kept.json")).unwrap();
        let was = on_disk();
        let entry = kept_video(&played, &root(9));
        lib.commit_kept(&dir, |k| super::keep_in(k, &entry))
            .await
            .unwrap();
        // Meanwhile the node's user pauses the one played and one of the others, removes the
        // other, and adds one.
        change_kept("node", &Held::take(&dir).await.unwrap(), |k| {
            k.get_mut(&played).unwrap().paused = true;
            k.get_mut(&stopped).unwrap().paused = true;
            k.remove(&gone);
            k.insert(KeptVideo {
                reasons: keep::Reasons::of(keep::Reason::Downloaded),
                ..kept_video(&other, &root(8))
            });
        })
        .unwrap();
        super::undo_keep(&mut lib, &dir, &entry, &before, &was)
            .await
            .unwrap();
        assert_eq!(lib.kept.as_ref(), Some(&before));
        let now = on_disk();
        let v = now.get(&played).unwrap();
        assert!(v.root == root(1) && v.paused, "{v:?}");
        assert!(now.get(&stopped).unwrap().paused);
        assert!(!now.contains(&gone) && now.contains(&other));

        // Removed there meanwhile: the undo does not bring it back.
        change_kept("node", &Held::take(&dir).await.unwrap(), |k| {
            k.remove(&played);
        })
        .unwrap();
        super::undo_keep(&mut lib, &dir, &entry, &before, &was)
            .await
            .unwrap();
        assert!(!on_disk().contains(&played));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A node publishes the very revision whose keep fails here: `kept.json` keeps that revision,
    /// though an older one was there before, and the list here has the older one again, which its
    /// node keeps. A removal here takes the older one alone, with its files.
    #[tokio::test]
    async fn an_undone_keep_leaves_the_revision_a_node_published_meanwhile() {
        let dir = tmp("undo-published");
        let store = own_store(&dir);
        let (old, _) = small_video(&store, "old");
        let (new, _) = small_video(&store, "new");
        let a = format!("38504:{}:nfx:testnet:1:video-play", "a".repeat(64));
        let on_disk = || Kept::load(&dir.join("kept.json")).unwrap();
        let mut lib = library(&dir);
        lib.commit_kept(&dir, |k| k.insert(kept_video(&a, &old)))
            .await
            .unwrap();
        let before = lib.kept.clone().unwrap();
        let was = on_disk();
        let entry = kept_video(&a, &new);
        lib.commit_kept(&dir, |k| super::keep_in(k, &entry))
            .await
            .unwrap();
        change_kept("node", &Held::take(&dir).await.unwrap(), |k| {
            k.insert(KeptVideo {
                reasons: keep::Reasons::of(keep::Reason::Published),
                ..entry.clone()
            });
        })
        .unwrap();
        let theirs = on_disk();
        super::undo_keep(&mut lib, &dir, &entry, &before, &was)
            .await
            .unwrap();
        assert_eq!(on_disk(), theirs);
        assert_eq!(lib.kept.as_ref(), Some(&before));

        remove_video(&mut lib, None, &store, &dir, &a)
            .await
            .unwrap();
        assert!(!lib.kept.as_ref().unwrap().contains(&a));
        assert_eq!(on_disk(), theirs);
        assert!(!store.dir().join(&old).exists() && keep::is_whole(&store, &new));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Room that cannot be made when a keep is done (`kept.json` cannot be written) is made at
    /// the end of a play, though the one that ends is kept: until then the list says so, and
    /// nothing is let go of.
    #[tokio::test]
    async fn room_that_could_not_be_made_is_made_at_the_end_of_a_play() {
        let dir = tmp("room-later");
        let store = own_store(&dir);
        let (new, _) = small_video(&store, "new");
        let (old, _) = small_video(&store, "old");
        let a = |id: &str| format!("38504:{}:nfx:testnet:1:{id}", "a".repeat(64));
        let (played, evicted) = (a("video-play"), a("video-old"));
        let mut lib = library(&dir);
        lib.commit_kept(&dir, |k| {
            k.insert(KeptVideo {
                size: 10,
                last_watched: 1,
                ..kept_video(&evicted, &old)
            });
            k.insert(KeptVideo {
                size: 10,
                last_watched: 2,
                ..kept_video(&played, &new)
            });
        })
        .await
        .unwrap();
        lib.play = playing(&played, &new);
        let evict = lib.over(15);
        assert_eq!(evict.len(), 1);
        let path = dir.join("kept.json");
        let saved = std::fs::read(&path).unwrap();
        std::fs::write(&path, b"not a list").unwrap();
        assert!(super::take_off(&mut lib, &dir, evict, 15).await.is_empty());
        assert_eq!(lib.over_cap, Some(15));
        assert!(lib.kept.as_ref().unwrap().contains(&evicted) && keep::is_whole(&store, &old));

        std::fs::write(&path, saved).unwrap();
        // Not the one playing, nor one being watched: the list stays over the cap.
        lib.watching.insert(1, evicted.clone());
        super::retry_pending(&mut lib, None, &store, &dir).await;
        assert!(lib.kept.as_ref().unwrap().contains(&evicted));
        assert_eq!(lib.over_cap, Some(15));
        lib.watching.clear();
        end_play(&mut lib, None, &store, &dir).await.unwrap();
        for list in [lib.kept.as_ref().unwrap(), &Kept::load(&path).unwrap()] {
            assert!(!list.contains(&evicted) && list.contains(&played));
        }
        assert!(!store.dir().join(&old).exists() && keep::is_whole(&store, &new));
        assert_eq!(lib.over_cap, None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A keep the node refuses (it never watched the video) leaves the list as it was, here and
    /// in `kept.json`: the older revision, and the video that would have made room, with its
    /// files. With the list full, one makes room first, and that stands.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_keep_the_node_refuses_takes_nothing_off_the_list() {
        let dir = tmp("refused");
        let store = own_store(&dir);
        let (new, seg) = two_renditions(&store);
        let (old, _) = small_video(&store, "old");
        let (room, _) = small_video(&store, "room");
        let a = |id: &str| format!("38504:{}:nfx:testnet:1:{id}", "a".repeat(64));
        let (played, evicted) = (a("video-play"), a("video-room"));
        let settings = sharing();
        let mut lib = library(&dir);
        lib.commit_kept(&dir, |k| {
            k.insert(kept_video(&played, &old));
            k.insert(KeptVideo {
                size: settings.cap(),
                ..kept_video(&evicted, &room)
            });
        })
        .await
        .unwrap();
        let node = Daemon::start(Config {
            store: dir.join("store"),
            no_portmapper: true,
            ..Config::default()
        })
        .await
        .unwrap();
        let before = lib.kept.clone();
        let saved = std::fs::read(dir.join("kept.json")).unwrap();
        lib.play = playing(&played, &new);
        let served = BTreeSet::from([seg]);
        let decision = keep_playing(&mut lib, Some(&node), &settings, &store, &dir, &served).await;
        assert!(matches!(decision, Decision::Not(_)), "{decision:?}");
        assert_eq!(lib.kept, before);
        assert_eq!(std::fs::read(dir.join("kept.json")).unwrap(), saved);
        assert!(keep::is_whole(&store, &old) && keep::is_whole(&store, &room));

        // Full, and the video played not on it: one leaves before this one enters.
        let fresh = a("video-new");
        lib.commit_kept(&dir, |k| {
            for i in k.videos().len()..keep::MAX_KEPT {
                k.insert(KeptVideo {
                    last_watched: 2,
                    ..kept_video(&a(&format!("video-{i}")), &format!("{i:064x}"))
                });
            }
        })
        .await
        .unwrap();
        lib.play = playing(&fresh, &new);
        let decision = keep_playing(&mut lib, Some(&node), &settings, &store, &dir, &served).await;
        assert!(matches!(decision, Decision::Not(_)), "{decision:?}");
        let on_disk = Kept::load(&dir.join("kept.json")).unwrap();
        for list in [lib.kept.as_ref().unwrap(), &on_disk] {
            assert!(!list.contains(&fresh) && !list.contains(&evicted));
            assert!(list.videos().len() < keep::MAX_KEPT);
        }
        node.shutdown().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A nutflixd on the same directory published another revision of a video the viewer keeps:
    /// a play that keeps a third leaves it as it is, and a removal here takes this viewer's
    /// revision alone. One it published at the viewer's own revision goes with a removal, its
    /// files recorded first, though the list here never knew it was published.
    #[tokio::test]
    async fn a_revision_a_node_published_since_is_not_this_viewer_s_to_remove() {
        let dir = tmp("moved");
        let store = own_store(&dir);
        let (third, seg) = two_renditions(&store);
        let (old, _) = small_video(&store, "old");
        let (theirs, _) = small_video(&store, "theirs");
        let (same, _) = small_video(&store, "same");
        let a = |id: &str| format!("38504:{}:nfx:testnet:1:{id}", "a".repeat(64));
        let (moved, own) = (a("video-moved"), a("video-own"));
        let mut lib = library(&dir);
        lib.commit_kept(&dir, |k| {
            k.insert(kept_video(&moved, &old));
            k.insert(kept_video(&own, &same));
        })
        .await
        .unwrap();
        change_kept("node", &Held::take(&dir).await.unwrap(), |k| {
            for (at, root) in [(&moved, &theirs), (&own, &same)] {
                k.insert(KeptVideo {
                    reasons: keep::Reasons::of(keep::Reason::Published),
                    ..kept_video(at, root)
                });
            }
        })
        .unwrap();
        let on_disk = || Kept::load(&dir.join("kept.json")).unwrap();
        let theirs_now = on_disk().get(&moved).cloned();
        for _ in 0..keep::BUDGET_VIDEOS {
            lib.budget.spend(super::unix_now(), 1);
        }
        lib.play = playing(&moved, &third);
        let served = BTreeSet::from([seg]);
        assert_eq!(
            keep_playing(&mut lib, None, &sharing(), &store, &dir, &served).await,
            Decision::Not(super::MOVED.into())
        );
        assert_eq!(on_disk().get(&moved).cloned(), theirs_now);

        lib.play = None;
        remove_video(&mut lib, None, &store, &dir, &moved)
            .await
            .unwrap();
        assert!(!lib.kept.as_ref().unwrap().contains(&moved));
        assert_eq!(on_disk().get(&moved).cloned(), theirs_now);
        assert!(!store.dir().join(&old).exists() && keep::is_whole(&store, &theirs));
        assert!(!dir.join("published.json").exists(), "nothing of it left");

        remove_video(&mut lib, None, &store, &dir, &own)
            .await
            .unwrap();
        assert!(!on_disk().contains(&own));
        assert!(keep::is_whole(&store, &same), "recorded, so its files stay");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A viewer on `dir`, its node not started.
    fn viewer(dir: &Path, settings: &Settings) -> super::AppState {
        super::AppState {
            dir: dir.to_path_buf(),
            pubkey: String::new(),
            daemon: tokio::sync::RwLock::new(None),
            settings: tokio::sync::RwLock::new(settings.clone()),
            library: tokio::sync::Mutex::new(library(dir)),
            ops: tokio::sync::Mutex::new(()),
            served: std::sync::Mutex::new(std::collections::BTreeMap::new()),
            fetched: std::sync::Arc::new(load_fetched(dir)),
            keep_after: super::KEEP_AFTER,
            test: None,
        }
    }

    /// Two videos do not fit as the viewer starts, so its node starts without them. Before they
    /// leave the list a nutflixd on the same directory gives both a reason, completes the first,
    /// kept in part until then, and pauses the other. Both stay, with their files, as the file
    /// has them. The node takes up the first at once. It lets go of what it still held of the
    /// paused one, and does not start it the next time.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_video_that_stays_as_room_is_made_is_shared_unless_it_is_paused() {
        let dir = tmp("stays");
        let store = own_store(&dir);
        let (asked_root, _) = two_renditions_of(&store, "video-asked");
        let (paused_root, _) = two_renditions_of(&store, "video-paused");
        let meta = serde_json::json!({
            "root": asked_root, "video": "nfx:testnet:1:video-asked", "segs": 8,
        });
        std::fs::write(dir.join("nfx.json"), meta.to_string()).unwrap();
        let package = nutflixd::package::Package::open(&dir).unwrap();
        let creator = nutflixd::key::create(&dir.join("creator.key")).unwrap();
        let about = nutflixd::publish::About {
            title: "asked for",
            ..Default::default()
        };
        let (event, manifest) = nutflixd::publish::sign_package(&creator, &package, about)
            .await
            .unwrap();
        let asked = manifest.a_tag();
        let paused = format!("38504:{}:nfx:testnet:1:video-paused", "a".repeat(64));
        let relay = Daemon::start(Config {
            store: dir.join("relay-store"),
            embed_relay: Some("127.0.0.1:0".parse().unwrap()),
            namespaces: vec![nfx_proto::namespace::Namespace::parse("nfx:testnet:1").unwrap()],
            no_portmapper: true,
            ..Config::default()
        })
        .await
        .unwrap();
        nutflixd::key::create(&dir.join("node.key")).unwrap();
        let settings = Settings {
            relays: vec![relay.relay_url.clone().unwrap()],
            ..sharing()
        };
        let viewer = viewer(&dir, &settings);
        let size = settings.cap() + 1;
        viewer
            .library
            .lock()
            .await
            .commit_kept(&dir, |k| {
                for (at, root) in [(&asked, &asked_root), (&paused, &paused_root)] {
                    let partial = at == &asked;
                    k.insert(KeptVideo {
                        size,
                        partial,
                        renditions: partial.then(|| vec!["720p".to_owned()]),
                        ..kept_video(at, root)
                    });
                }
            })
            .await
            .unwrap();
        let (stay, evict, known) = viewer.within_cap(settings.cap()).await;
        assert!(stay.is_empty() && evict.len() == 2 && known);
        let (node, mut seeded) = viewer.start(&settings, &stay).await.unwrap();
        node.relays().publish(&event).await.unwrap();
        // A tag an earlier run left.
        let (_, video) = nfx_proto::beacon::parse_a_tag(&paused).unwrap();
        node.node()
            .seed(&store, &paused_root, &video, 8)
            .await
            .unwrap();

        change_kept("node", &Held::take(&dir).await.unwrap(), |k| {
            for at in [&asked, &paused] {
                let there = k.get_mut(at).unwrap();
                there.reasons.insert(keep::Reason::Downloaded);
                there.paused = at == &paused;
            }
            let whole = k.get_mut(&asked).unwrap();
            (whole.partial, whole.renditions, whole.size) = (false, None, 1);
        })
        .unwrap();
        let on_disk = std::fs::read(dir.join("kept.json")).unwrap();
        let evicted = viewer.make_room(&node, &settings, evict, &mut seeded).await;
        let let_go: Vec<&str> = evicted.iter().map(|v| v.a.as_str()).collect();
        assert_eq!(let_go, [paused.as_str()]);
        let tagged = || async { node.node().seeded_roots().await.unwrap() };
        tokio::time::timeout(std::time::Duration::from_secs(60), async {
            while !tagged().await.contains(&asked_root) {
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("never seeded: {:?}", node.state()));
        assert!(tagged().await.contains(&paused_root));
        viewer.settle(Some(&*node), &seeded, &evicted, known).await;
        assert_eq!(tagged().await, BTreeSet::from([asked_root.clone()]));
        assert!(!node.state().contains_key(&paused));
        for root in [&asked_root, &paused_root] {
            assert!(keep::is_whole(&store, root), "{root}");
        }

        {
            let lib = viewer.library.lock().await;
            let kept = lib.kept.as_ref().unwrap();
            assert_eq!(kept, &Kept::load(&dir.join("kept.json")).unwrap());
            assert!(kept.get(&paused).unwrap().paused);
            let next: Vec<&str> = to_start(kept.videos()).map(|v| v.a.as_str()).collect();
            assert_eq!(next, [asked.as_str()]);
            assert!(lib.over(0).is_empty(), "neither makes room any more");
        }
        assert_eq!(std::fs::read(dir.join("kept.json")).unwrap(), on_disk);
        node.shutdown().await;
        relay.shutdown().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A nutflixd that `nutflixd run --seed <a> --store <dir>/store [--state <state>]` starts,
    /// seeding [`two_renditions`], put in that store before by another program than the viewer:
    /// only its command line names it. With it the relay both use, the video's address, its
    /// root and a segment.
    async fn seeding_by_command_line(
        dir: &Path,
        state: Option<PathBuf>,
    ) -> (Daemon, Daemon, String, String, String) {
        let (root, seg) = two_renditions(&node_store(dir));
        let meta =
            serde_json::json!({ "root": root, "video": "nfx:testnet:1:video-two", "segs": 8 });
        std::fs::write(dir.join("nfx.json"), meta.to_string()).unwrap();
        let package = nutflixd::package::Package::open(dir).unwrap();
        let creator = nutflixd::key::create(&dir.join("creator.key")).unwrap();
        let about = nutflixd::publish::About {
            title: "named",
            ..Default::default()
        };
        let (event, manifest) = nutflixd::publish::sign_package(&creator, &package, about)
            .await
            .unwrap();
        let relay = Daemon::start(Config {
            store: dir.join("relay-store"),
            embed_relay: Some("127.0.0.1:0".parse().unwrap()),
            namespaces: vec![nfx_proto::namespace::Namespace::parse("nfx:testnet:1").unwrap()],
            no_portmapper: true,
            ..Config::default()
        })
        .await
        .unwrap();
        let a = manifest.a_tag();
        let node = Daemon::start(Config {
            keys: Some(nutflixd::key::create(&dir.join("seeder.key")).unwrap()),
            store: dir.join("store"),
            state,
            relays: vec![relay.relay_url.clone().unwrap()],
            seed: vec![a.clone()],
            no_portmapper: true,
            ..Config::default()
        })
        .await
        .unwrap();
        node.relays().publish(&event).await.unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(60), async {
            while node.state().get(&a) != Some(&VideoState::Seeding) {
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("never seeded: {:?}", node.state()));
        (node, relay, a, root, seg)
    }

    /// The viewer on `dir`, started as the app starts it, its relay `relay`'s.
    async fn started(dir: &Path, relay: &Daemon) -> super::AppState {
        if !dir.join("node.key").exists() {
            nutflixd::key::create(&dir.join("node.key")).unwrap();
        }
        let settings = Settings {
            relays: vec![relay.relay_url.clone().unwrap()],
            ..sharing()
        };
        let viewer = viewer(dir, &settings);
        viewer.boot(&settings).await.unwrap();
        viewer
    }

    async fn stop(viewer: super::AppState) {
        let daemon = viewer.daemon.write().await.take();
        daemon.unwrap().shutdown().await;
    }

    /// The viewer opens while none of its relays can be reached (without a network, say), takes
    /// new settings then, and shares what it keeps once one can.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_viewer_opens_while_no_relay_can_be_reached() {
        let dir = tmp("offline");
        let (root, _) = two_renditions(&own_store(&dir));
        let meta =
            serde_json::json!({ "root": root, "video": "nfx:testnet:1:video-two", "segs": 8 });
        std::fs::write(dir.join("nfx.json"), meta.to_string()).unwrap();
        let package = nutflixd::package::Package::open(&dir).unwrap();
        let creator = nutflixd::key::create(&dir.join("creator.key")).unwrap();
        let about = nutflixd::publish::About {
            title: "kept",
            ..Default::default()
        };
        let (event, manifest) = nutflixd::publish::sign_package(&creator, &package, about)
            .await
            .unwrap();
        let a = manifest.a_tag();
        nutflixd::key::create(&dir.join("node.key")).unwrap();
        let at = std::net::SocketAddr::from(([127, 0, 0, 1], super::ports::free_port()));
        let settings = Settings {
            relays: vec![format!("ws://{at}")],
            ..sharing()
        };
        let viewer = viewer(&dir, &settings);
        let keep = |k: &mut Kept| {
            k.insert(kept_video(&a, &root));
        };
        let mut library = viewer.library.lock().await;
        library.commit_kept(&dir, keep).await.unwrap();
        drop(library);

        viewer.boot(&settings).await.unwrap();
        assert!(viewer.daemon().await.is_some());
        let cap_gib = settings.cap_gib + 1;
        let saved = Settings {
            cap_gib,
            ..settings
        };
        viewer.apply(saved).await.unwrap();
        assert_eq!(viewer.settings.read().await.cap_gib, cap_gib);
        let node = viewer.daemon().await.unwrap();
        assert_eq!(node.relays().connected().await, 0);

        let relay = Daemon::start(Config {
            store: dir.join("relay-store"),
            embed_relay: Some(at),
            namespaces: vec![nfx_proto::namespace::Namespace::parse("nfx:testnet:1").unwrap()],
            no_portmapper: true,
            ..Config::default()
        })
        .await
        .unwrap();
        relay.relays().publish(&event).await.unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(120), async {
            while node.state().get(&a) != Some(&VideoState::Seeding) {
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("never seeded: {:?}", node.state()));

        drop(node);
        stop(viewer).await;
        relay.shutdown().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A nutflixd seeds a video that only its command line names, from the viewer's store and
    /// with a state directory of its own, so both run at once. The viewer's start leaves the
    /// video's files, and a write another program has under way.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_start_leaves_what_a_running_node_s_command_line_names() {
        let dir = tmp("named-running");
        let (node, relay, a, root, seg) =
            seeding_by_command_line(&dir, Some(dir.join("node-state"))).await;
        let store = node_store(&dir);
        let write = store.dir().join(format!(".tmp-{}-1-0", "a".repeat(64)));
        std::fs::write(&write, b"half a segm").unwrap();
        let viewer = started(&dir, &relay).await;
        assert_eq!(node.state().get(&a), Some(&VideoState::Seeding));
        assert!(
            store.dir().join(&seg).exists() && keep::is_whole(&store, &root),
            "the viewer deleted what the node seeds"
        );
        assert!(write.exists(), "the viewer deleted a write under way");
        stop(viewer).await;
        node.shutdown().await;
        relay.shutdown().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// As [`a_start_leaves_what_a_running_node_s_command_line_names`], the node's state in the
    /// store, where it is by default, and the node stopped: it finds its files at its next
    /// start.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_start_leaves_what_a_stopped_node_s_command_line_named() {
        let dir = tmp("named-stopped");
        let (node, relay, _, root, seg) = seeding_by_command_line(&dir, None).await;
        node.shutdown().await;
        drop(node);
        let store = node_store(&dir);
        let viewer = started(&dir, &relay).await;
        assert!(
            store.dir().join(&seg).exists() && keep::is_whole(&store, &root),
            "the viewer deleted what the node seeds at its next start"
        );
        stop(viewer).await;
        relay.shutdown().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A play too short to keep, in the viewer, of the video a running nutflixd's command line
    /// names: its end leaves the files, which were there before it.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_end_of_a_play_leaves_what_a_node_s_command_line_names() {
        let dir = tmp("named-played");
        let (node, relay, a, root, seg) =
            seeding_by_command_line(&dir, Some(dir.join("node-state"))).await;
        let viewer = started(&dir, &relay).await;
        let daemon = viewer.daemon().await.unwrap();
        daemon.watch(&a, super::WATCH_TIMEOUT).await.unwrap();
        let store = viewer.store().unwrap();
        {
            let mut lib = viewer.library.lock().await;
            lib.play = playing(&a, &root);
            end_play(&mut lib, Some(&*daemon), &store, &dir)
                .await
                .unwrap();
            assert!(lib.pending.is_empty(), "nothing is left to do");
        }
        assert!(
            store.dir().join(&seg).exists() && keep::is_whole(&store, &root),
            "the end of the play deleted what the node seeds"
        );
        drop(daemon);
        stop(viewer).await;
        node.shutdown().await;
        relay.shutdown().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// What the viewer's node fetches from another is the viewer's own, and listed: when the app
    /// stops before the play ends, its next start deletes it, and the list names nothing then.
    #[tokio::test(flavor = "multi_thread")]
    async fn what_the_viewer_fetched_for_a_play_cut_short_goes_at_its_next_start() {
        let (dir, seeder) = (tmp("fetched"), tmp("fetched-seeder"));
        let (node, relay, a, root, _) = seeding_by_command_line(&seeder, None).await;
        let viewer = started(&dir, &relay).await;
        let daemon = viewer.daemon().await.unwrap();
        daemon.watch(&a, super::WATCH_TIMEOUT).await.unwrap();
        drop(daemon);
        stop(viewer).await;
        let store = own_store(&dir);
        assert!(store.wrote(&root), "fetched, listed, and still here");

        let viewer = started(&dir, &relay).await;
        assert!(!store.has(&root));
        assert_eq!(std::fs::read(dir.join(super::FETCHED)).unwrap(), b"");
        stop(viewer).await;
        node.shutdown().await;
        relay.shutdown().await;
        for d in [&dir, &seeder] {
            let _ = std::fs::remove_dir_all(d);
        }
    }

    /// A video is kept that another program put in the store, and one this app fetched, with a
    /// file of the other's in it. Removed by the user, or making room (at the end of a play, or
    /// as the node starts), both leave the list, and only what this app fetched is deleted. A
    /// segment it fetched for the other program's video stays too. A removal says how many
    /// files went, and how many stay.
    #[tokio::test]
    async fn a_removal_and_making_room_leave_what_the_viewer_did_not_fetch() {
        for how in ["removed", "room at an end", "room at a start"] {
            let dir = tmp("not-ours");
            let node = node_store(&dir);
            let (theirs, seg) = small_video(&node, "theirs");
            std::fs::remove_file(node.dir().join(&seg)).unwrap();
            let shared = put(&node, b"ours segment");
            let store = own_store(&dir);
            assert_eq!(put(&store, b"theirs segment"), seg);
            let (ours, first) = small_video(&store, "ours");
            assert_eq!(first, shared, "a file of the other program's");
            assert!(store.wrote(&seg) && store.wrote(&ours));
            assert!(!store.wrote(&theirs) && !store.wrote(&shared));
            let mut lib = library(&dir);
            lib.commit_kept(&dir, |k| {
                k.insert(kept_video("theirs", &theirs));
                k.insert(kept_video("ours", &ours));
            })
            .await
            .unwrap();
            match how {
                "removed" => {
                    for (a, deleted, stay) in [("theirs", 0, 3), ("ours", 2, 1)] {
                        assert_eq!(
                            remove_video(&mut lib, None, &store, &dir, a).await,
                            Ok(Removed { deleted, stay }),
                            "{a}"
                        );
                    }
                }
                "room at an end" => {
                    lib.over_cap = Some(0);
                    retry_pending(&mut lib, None, &store, &dir).await;
                    assert!(lib.over_cap.is_none());
                }
                _ => {
                    let viewer = viewer(&dir, &sharing());
                    let (_, evict, known) = viewer.within_cap(0).await;
                    let mut l = viewer.library.lock().await;
                    let evicted = super::take_off(&mut l, &dir, evict, 0).await;
                    assert_eq!(evicted.len(), 2);
                    drop(l);
                    viewer.settle(None, &BTreeSet::new(), &evicted, known).await;
                }
            }
            assert!(lib.pending.is_empty(), "{how}");
            assert!(
                Kept::load(&dir.join("kept.json"))
                    .unwrap()
                    .videos()
                    .is_empty()
            );
            assert!(keep::is_whole(&store, &theirs), "{how}");
            assert!(store.has(&shared) && !store.has(&ours), "{how}");
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    /// Two revisions of a video go at once, the kept one and the one playing. A file of another
    /// program's that both have stays, and is counted once.
    #[tokio::test]
    async fn a_file_that_two_revisions_have_is_counted_once() {
        let dir = tmp("both-have");
        let shared = put(&node_store(&dir), b"in both");
        let store = own_store(&dir);
        let revision = |own: &str| {
            let files = [shared.clone(), put(&store, own.as_bytes())].map(|sha| {
                serde_json::json!({ "name": sha, "role": "segment", "sha256": sha, "size": 7 })
            });
            let list = serde_json::json!({
                "v": 1, "video": "nfx:testnet:1:v", "files": files, "renditions": [],
            });
            put(&store, list.to_string().as_bytes())
        };
        let (kept, played) = (revision("first"), revision("later"));
        let mut lib = library(&dir);
        lib.commit_kept(&dir, |k| {
            k.insert(kept_video("v", &kept));
        })
        .await
        .unwrap();
        lib.play = playing("v", &played);
        assert_eq!(
            remove_video(&mut lib, None, &store, &dir, "v").await,
            Ok(Removed {
                deleted: 4,
                stay: 1
            })
        );
        assert!(store.has(&shared) && !store.has(&kept) && !store.has(&played));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Without its list the viewer takes nothing in the store for its own, and deletes nothing:
    /// the list missing, or there but not readable (it is then left as it is), or naming files
    /// that are not the ones there, as when the app stopped before they came and a node fetched
    /// them since.
    #[tokio::test]
    async fn without_its_list_the_viewer_deletes_nothing() {
        for how in ["missing", "unreadable", "of other files"] {
            let dir = tmp("no-list");
            let (root, _) = small_video(&own_store(&dir), "played");
            let list = dir.join(super::FETCHED);
            match how {
                "missing" => std::fs::remove_file(&list).unwrap(),
                "unreadable" => {
                    std::fs::remove_file(&list).unwrap();
                    std::fs::create_dir(&list).unwrap();
                }
                _ => {
                    let text = std::fs::read_to_string(&list).unwrap();
                    let earlier: String = text
                        .lines()
                        .filter_map(|l| l.split_once(' '))
                        .map(|(name, _)| format!("{name} 1797984000000000000\n"))
                        .collect();
                    assert_eq!(earlier.lines().count(), 3);
                    std::fs::write(&list, earlier).unwrap();
                }
            }
            let store = own_store(&dir);
            let mut lib = library(&dir);
            assert_eq!(sweep_store(&lib, &store, &dir).await, Ok(0), "{how}");
            lib.play = playing("v", &root);
            end_play(&mut lib, None, &store, &dir).await.unwrap();
            assert!(lib.pending.is_empty(), "{how}");
            // Its play over, the revision is not known any more: the removal says nothing of a
            // copy that went, or of one that stays.
            assert_eq!(
                remove_video(&mut lib, None, &store, &dir, "v").await,
                Ok(Removed::default())
            );
            assert!(keep::is_whole(&store, &root), "{how}");
            // What it fetches from now on is its own again, listed or not.
            let (next, _) = small_video(&store, "next");
            lib.play = playing("n", &next);
            end_play(&mut lib, None, &store, &dir).await.unwrap();
            assert!(!store.has(&next), "{how}");
            assert_eq!(list.is_dir(), how == "unreadable");
            let _ = std::fs::remove_dir_all(&dir);
        }
    }
}
