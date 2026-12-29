//! What a viewer app keeps beside its daemon (NFX-18): the videos it keeps and seeds, why it
//! keeps each one, its user's watch history, which kept videos make room at a disk cap, and a
//! budget on how much it starts to keep. Two small JSON files in the app's data directory,
//! each written whole and atomically, and the NFX store, read here only to learn which files a
//! video has and to delete them. The desktop viewer uses it, and so does a node's
//! [`crate::library`] (the videos a user adds by address).

use std::collections::{BTreeSet, VecDeque};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use nfx_node::NodeError;
use nfx_node::fetch::holds_meta;
use nfx_node::store::is_sha256_name;
/// The store a viewer's videos are in (`Config::store`), and what reads and writes it.
pub use nfx_node::store::{ContentStore, FsStore};
use nfx_node::video::held_files;
/// The list of the files a viewer put in its store itself (`Config::written`).
pub use nfx_node::written::Written;
use nfx_proto::hashlist::{HashList, RESERVED_RENDITION_ID, Role};
use nfx_proto::manifest::Manifest;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

pub const GIB: u64 = 1 << 30;
/// Disk space kept videos may take unless the user sets another cap.
pub const DEFAULT_CAP: u64 = 20 * GIB;
/// Most videos kept at once. Each one kept and seeded is a beacon a minute on every relay
/// (NFX-03 §1), so past this many the least recently watched makes room.
pub const MAX_KEPT: usize = 100;
/// Most videos the history remembers; the oldest goes first.
pub const MAX_HISTORY: usize = 500;
/// Longest title kept in the history or the kept list, in characters.
pub const MAX_TITLE: usize = 200;
/// NFX-18 §2.4's reference budget: at most this many videos, and this many bytes, started
/// to be kept in any hour.
pub const BUDGET_VIDEOS: usize = 20;
pub const BUDGET_BYTES: u64 = 16 * GIB;
pub const BUDGET_WINDOW_SECS: u64 = 60 * 60;

/// Why a video is kept (NFX-18 §1). Written as its name.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(from = "String", into = "String")]
pub enum Reason {
    /// Its user watched it (NFX-18 §2.1).
    Watched,
    /// Its user asked for it (NFX-18 §2.2): a video added by address.
    Downloaded,
    /// Its user published it, or seeds it on purpose as an operator.
    Published,
    /// A reason this build does not know, written by a newer one: kept as written, and it
    /// keeps the video from making room as any reason but `watched` does.
    Other(String),
}

impl From<String> for Reason {
    fn from(name: String) -> Self {
        match name.as_str() {
            "watched" => Self::Watched,
            "downloaded" => Self::Downloaded,
            "published" => Self::Published,
            _ => Self::Other(name),
        }
    }
}

impl From<Reason> for String {
    fn from(reason: Reason) -> Self {
        match reason {
            Reason::Watched => "watched".into(),
            Reason::Downloaded => "downloaded".into(),
            Reason::Published => "published".into(),
            Reason::Other(name) => name,
        }
    }
}

/// The reasons a video is kept: never none. An entry written before reasons were recorded, or
/// one that names none, is kept for `watched` alone, the only reason there was.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "Vec<Reason>", into = "Vec<Reason>")]
pub struct Reasons(BTreeSet<Reason>);

impl Default for Reasons {
    fn default() -> Self {
        Self::of(Reason::Watched)
    }
}

impl From<Vec<Reason>> for Reasons {
    fn from(list: Vec<Reason>) -> Self {
        let set: BTreeSet<Reason> = list.into_iter().collect();
        if set.is_empty() {
            Self::default()
        } else {
            Self(set)
        }
    }
}

impl From<Reasons> for Vec<Reason> {
    fn from(reasons: Reasons) -> Self {
        reasons.0.into_iter().collect()
    }
}

impl Reasons {
    /// `reason` alone.
    #[must_use]
    pub fn of(reason: Reason) -> Self {
        Self(BTreeSet::from([reason]))
    }

    #[must_use]
    pub fn contains(&self, reason: &Reason) -> bool {
        self.0.contains(reason)
    }

    /// Add `reason`: whether it was not there yet.
    pub fn insert(&mut self, reason: Reason) -> bool {
        self.0.insert(reason)
    }

    /// Add every reason of `other`.
    pub fn merge(&mut self, other: &Self) {
        self.0.extend(other.0.iter().cloned());
    }

    pub fn iter(&self) -> impl Iterator<Item = &Reason> {
        self.0.iter()
    }

    /// Whether `watched` is its only reason: the only video a cap makes room by removing
    /// (NFX-18 §2.4). A video its user asked for or published is never removed for room.
    #[must_use]
    pub fn watched_only(&self) -> bool {
        self.0.len() == 1 && self.0.contains(&Reason::Watched)
    }
}

/// One kept video.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeptVideo {
    /// Its address (`a` tag).
    pub a: String,
    /// Its hash list's sha256 (the manifest's `root`): the revision kept. Only this one is
    /// fetched and seeded; another revision at the address is a new decision.
    pub root: String,
    #[serde(default)]
    pub title: String,
    /// Bytes it takes once kept: the hash list, every file that is no init or segment, and
    /// the inits and segments of the renditions kept, as the hash list declares them ([`kept_files`]).
    /// A `partial` one may take less, never more.
    pub size: u64,
    /// Unix seconds.
    pub kept_at: u64,
    /// Unix seconds; the least recent makes room first.
    pub last_watched: u64,
    /// The renditions kept, by hash-list id: those that played (NFX-18 §2.1). `None`: every
    /// one (and an entry written before renditions were recorded). Never empty, never an id
    /// twice: [`Kept::load`] takes an entry that breaks that for a `partial` one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub renditions: Option<Vec<String>>,
    /// Kept as far as it played and no further: the hour's budget was spent (NFX-18 §2.4), so
    /// the rest is not fetched, and the video, not whole, is not seeded. A later play of a
    /// minute may finish it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub partial: bool,
    /// Why it is kept (NFX-18 §1). Absent from an entry written before reasons were recorded:
    /// `watched` alone. Written only when it is not `watched` alone, so a list of watched
    /// videos reads the same to a build from before; such a build drops it from every entry it
    /// writes back, which is then kept for `watched` alone.
    #[serde(default, skip_serializing_if = "Reasons::watched_only")]
    pub reasons: Reasons,
    /// Paused by its user: neither fetched, announced nor seeded, and not started when the node
    /// starts. Its files stay (docs/nfx/control.md §4.7 says what a peer may still fetch). A
    /// pause is of this address only: while another video the node holds has the same `root`,
    /// the node goes on serving that revision. A pause lets go of this revision (`root`), and
    /// so of a watch of it. A watch already under way of another revision of the same address
    /// (a player that resumed an older one) is a hold of its own: it plays on, and the node
    /// goes on serving that revision to it, until it ends. So does a watch begun after the
    /// pause. Paused means this revision is let go of, not that nothing of the address is
    /// served.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub paused: bool,
}

impl KeptVideo {
    /// Whether its files may be deleted on request. Never those of a video this node
    /// published: that copy may be the only one (docs/nfx/control.md §4.8).
    #[must_use]
    pub fn files_deletable(&self) -> bool {
        !self.reasons.contains(&Reason::Published)
    }
}

/// The kept videos (`kept.json`), most recently watched first.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Kept {
    videos: Vec<KeptVideo>,
}

impl Kept {
    /// Read `path`; absent means nothing is kept. A file that is not a list of kept videos
    /// is an error, so that a caller can leave the store alone rather than take it for
    /// "nothing kept". Entries with no address, a root that is not a sha256 or an address
    /// seen before are dropped, and past [`MAX_KEPT`] the least recently watched. One whose
    /// renditions are empty, name one twice or name no id stays, its files with it, but as
    /// [`KeptVideo::partial`]: nothing more of it is fetched or seeded.
    pub fn load(path: &Path) -> io::Result<Self> {
        let mut videos: Vec<KeptVideo> = read_list(path)?;
        videos.sort_by_key(|x| std::cmp::Reverse(x.last_watched));
        let mut kept = Self::default();
        for mut v in videos {
            if let Some(ids) = &v.renditions
                && (ids.is_empty()
                    || ids.iter().enumerate().any(|(i, id)| {
                        id.is_empty() || id == RESERVED_RENDITION_ID || ids[..i].contains(id)
                    }))
            {
                v.partial = true;
            }
            if !v.a.is_empty() && is_sha256_name(&v.root) && !kept.contains(&v.a) {
                kept.videos.push(v);
            }
        }
        kept.videos.truncate(MAX_KEPT);
        Ok(kept)
    }

    pub fn save(&self, path: &Path) -> io::Result<()> {
        write_atomic(path, &serde_json::to_vec_pretty(&self.videos)?)
    }

    #[must_use]
    pub fn videos(&self) -> &[KeptVideo] {
        &self.videos
    }

    #[must_use]
    pub fn get(&self, a: &str) -> Option<&KeptVideo> {
        self.videos.iter().find(|v| v.a == a)
    }

    /// The entry of `a`, to change in place. It keeps its place in the list.
    pub fn get_mut(&mut self, a: &str) -> Option<&mut KeptVideo> {
        self.videos.iter_mut().find(|v| v.a == a)
    }

    #[must_use]
    pub fn contains(&self, a: &str) -> bool {
        self.get(a).is_some()
    }

    /// Every kept video's root.
    #[must_use]
    pub fn roots(&self) -> Vec<&str> {
        self.videos.iter().map(|v| v.root.as_str()).collect()
    }

    /// What the kept videos take once whole, exactly: a sum of `u64` sizes cannot overflow a
    /// `u128`.
    #[must_use]
    pub fn total(&self) -> u128 {
        self.videos.iter().map(|v| u128::from(v.size)).sum()
    }

    /// Add `v`, or replace the entry with its address. It counts as just watched. The reasons
    /// of the entry it replaces stay: a video its user asked for and watches is still one its
    /// user asked for.
    pub fn insert(&mut self, mut v: KeptVideo) {
        if let Some(old) = self.remove(&v.a) {
            v.reasons.merge(&old.reasons);
        }
        v.title = bounded(&v.title);
        self.videos.insert(0, v);
    }

    pub fn remove(&mut self, a: &str) -> Option<KeptVideo> {
        let i = self.videos.iter().position(|v| v.a == a)?;
        Some(self.videos.remove(i))
    }

    /// Undo a change of the entries `addresses`: each as it is in `before`, in its place there,
    /// or gone when it is not in it. Every other entry stays as it is now.
    pub fn restore(&mut self, before: &Self, addresses: &BTreeSet<String>) {
        self.videos.retain(|v| !addresses.contains(&v.a));
        for (i, v) in before.videos.iter().enumerate() {
            if addresses.contains(&v.a) {
                self.videos.insert(i.min(self.videos.len()), v.clone());
            }
        }
    }

    /// Undo `change`, made to the entry of `a` in the list `before`, in this list, which another
    /// program may have written since: the address has the entry it had, or none. `change` is
    /// made again to a copy of `before`, to know what it wrote. An entry that is no longer that
    /// is another program's now, and stays as it is, whether or not there was one before:
    /// removed, moved to another revision, given a reason, or published again. A pause alone is
    /// no such change, nor a later watch: both go with the entry put back.
    pub fn undo(&mut self, a: &str, before: &Self, change: impl FnOnce(&mut Self)) {
        let mut wrote = before.clone();
        change(&mut wrote);
        let (Some(wrote), Some(now)) = (wrote.get(a), self.get(a)) else {
            return;
        };
        let watched = (now.last_watched != wrote.last_watched).then_some(now.last_watched);
        let but_for_these = KeptVideo {
            paused: wrote.paused || now.paused,
            last_watched: now.last_watched,
            ..wrote.clone()
        };
        // Published again at this revision, an entry kept for that already may show it by its
        // time alone, always a later one ([`crate::library::Library::keep_published`]). A later
        // watch reads the same, and the entry then stays too: its loss would be the worse
        // mistake. No watch comes between today: a viewer changes its list one thing at a time,
        // and only one viewer has a node on a directory.
        let published = watched.is_some() && now.reasons.contains(&Reason::Published);
        if *now != but_for_these || published {
            return;
        }
        let paused = now.paused && !wrote.paused;
        self.restore(before, &BTreeSet::from([a.to_owned()]));
        if let Some(v) = self.get_mut(a) {
            v.paused |= paused;
            v.last_watched = watched.unwrap_or(v.last_watched);
        }
    }

    /// `a` was watched again, so it is the last to make room. Whether it is kept.
    pub fn touch(&mut self, a: &str, now: u64) -> bool {
        let Some(mut v) = self.remove(a) else {
            return false;
        };
        v.last_watched = now;
        self.videos.insert(0, v);
        true
    }

    /// The kept videos to remove so that everything fits under `cap` and [`MAX_KEPT`] once
    /// `incoming` more bytes, and one more video, are kept: least recently watched first,
    /// only videos kept for `watched` alone (NFX-18 §2.4: never one its user asked for or
    /// published), and never one whose address is in `protect`. The flag says whether that is
    /// enough; when it is not (`incoming` alone is over the cap, or the videos that stay fill
    /// it), a caller that wants to keep something keeps nothing and removes nothing.
    #[must_use]
    pub fn to_evict(
        &self,
        cap: u64,
        incoming: Option<u64>,
        protect: &[&str],
    ) -> (Vec<KeptVideo>, bool) {
        let (bytes, count) = incoming.map_or((0, 0), |b| (b, 1));
        // Exact: a saturated sum would let a list over the cap pass for one under it.
        let mut total = self.total() + u128::from(bytes);
        let mut count = self.videos.len() + count;
        let fits = |total: u128, count: usize| total <= u128::from(cap) && count <= MAX_KEPT;
        let mut oldest: Vec<&KeptVideo> = self
            .videos
            .iter()
            .filter(|v| v.reasons.watched_only() && !protect.contains(&v.a.as_str()))
            .collect();
        oldest.sort_by_key(|v| (v.last_watched, v.kept_at));
        let mut out = Vec::new();
        for v in oldest {
            if fits(total, count) {
                break;
            }
            total -= u128::from(v.size);
            count -= 1;
            out.push(v.clone());
        }
        (out, fits(total, count))
    }
}

/// One video in the history.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Watched {
    /// Its address (`a` tag).
    pub a: String,
    #[serde(default)]
    pub title: String,
    /// Where playback last was, in whole seconds.
    #[serde(default)]
    pub position: u64,
    /// Unix seconds.
    pub watched_at: u64,
}

/// The user's watch history (`history.json`), most recent first, at most
/// [`MAX_HISTORY`]. It stays on this computer: nothing here is published.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct History {
    entries: Vec<Watched>,
}

impl History {
    /// Read `path`; absent means an empty history, a file that is not one an error.
    /// Entries with no address, and repeats, are dropped.
    pub fn load(path: &Path) -> io::Result<Self> {
        let mut entries: Vec<Watched> = read_list(path)?;
        entries.sort_by_key(|x| std::cmp::Reverse(x.watched_at));
        let mut history = Self::default();
        for w in entries {
            if !w.a.is_empty() && history.get(&w.a).is_none() {
                history.entries.push(w);
            }
        }
        history.entries.truncate(MAX_HISTORY);
        Ok(history)
    }

    pub fn save(&self, path: &Path) -> io::Result<()> {
        write_atomic(path, &serde_json::to_vec_pretty(&self.entries)?)
    }

    #[must_use]
    pub fn entries(&self) -> &[Watched] {
        &self.entries
    }

    #[must_use]
    pub fn get(&self, a: &str) -> Option<&Watched> {
        self.entries.iter().find(|w| w.a == a)
    }

    /// A play of `a` started: it moves to the top with `title`, and keeps its position,
    /// to resume from.
    pub fn record(&mut self, a: &str, title: &str, now: u64) {
        let position = self.remove(a).map_or(0, |w| w.position);
        self.entries.insert(
            0,
            Watched {
                a: a.to_owned(),
                title: bounded(title),
                position,
                watched_at: now,
            },
        );
        self.entries.truncate(MAX_HISTORY);
    }

    /// Playback of `a` is at `position` seconds. Whether `a` is in the history.
    pub fn set_position(&mut self, a: &str, position: u64, now: u64) -> bool {
        let Some(w) = self.entries.iter_mut().find(|w| w.a == a) else {
            return false;
        };
        w.position = position;
        w.watched_at = now;
        true
    }

    pub fn remove(&mut self, a: &str) -> Option<Watched> {
        let i = self.entries.iter().position(|w| w.a == a)?;
        Some(self.entries.remove(i))
    }
}

/// How much keeping started in the last hour (NFX-18 §2.4), so that what plays cannot make
/// the app fetch without bound. In memory: only keeping started while the app runs counts.
#[derive(Debug, Default)]
pub struct Budget {
    /// When each keep started (Unix seconds), and the bytes it will fetch at most.
    started: VecDeque<(u64, u64)>,
}

impl Budget {
    /// Whether one more video of `bytes` may start to be kept at `now`.
    pub fn allows(&mut self, now: u64, bytes: u64) -> bool {
        while self
            .started
            .front()
            .is_some_and(|(at, _)| now.saturating_sub(*at) >= BUDGET_WINDOW_SECS)
        {
            self.started.pop_front();
        }
        let spent = self
            .started
            .iter()
            .map(|(_, b)| *b)
            .fold(0, u64::saturating_add);
        self.started.len() < BUDGET_VIDEOS && spent.saturating_add(bytes) <= BUDGET_BYTES
    }

    /// A video of `bytes` started to be kept at `now`.
    pub fn spend(&mut self, now: u64, bytes: u64) {
        self.started.push_back((now, bytes));
    }
}

/// The files of the video whose hash list is `root`: the hash list and every file it names,
/// and the bytes they take. `None` when the store lacks the hash list or it is not one. The
/// store checks the bytes against `root`, so this is the list the video's manifest anchors.
#[must_use]
pub fn video_files(store: &FsStore, root: &str) -> Option<(BTreeSet<String>, u64)> {
    let bytes = store.get(root).ok()?;
    let list: HashList = serde_json::from_slice(&bytes).ok()?;
    let mut files: BTreeSet<String> = list
        .files
        .iter()
        .map(|f| f.sha256.clone())
        .filter(|sha| is_sha256_name(sha))
        .collect();
    files.insert(root.to_owned());
    let size = list
        .files
        .iter()
        .map(|f| f.size)
        .fold(bytes.len() as u64, u64::saturating_add);
    Some((files, size))
}

/// Whether every file of the video `root` is in the store, so that it can be seeded from it
/// as it is, with no fetch first.
#[must_use]
pub fn is_whole(store: &FsStore, root: &str) -> bool {
    video_files(store, root).is_some_and(|(files, _)| files.iter().all(|f| store.has(f)))
}

/// What keeping the video `root` in the renditions `renditions` (every one when `None`) holds:
/// the hash list, every file that is no init or segment, and the inits and segments of those
/// renditions ([`held_files`]); and the bytes the hash list declares for them. `None` when
/// the store lacks the hash list, a named rendition, or one of those renditions' playlists.
#[must_use]
pub fn kept_files(
    store: &FsStore,
    root: &str,
    renditions: Option<&[String]>,
) -> Option<(BTreeSet<String>, u64)> {
    let (list_bytes, entries) = kept_entries(store, root, renditions).ok()?;
    let size = size_of(list_bytes, &entries);
    let mut files: BTreeSet<String> = entries.into_iter().map(|(sha, _)| sha).collect();
    files.insert(root.to_owned());
    Some((files, size))
}

/// The bytes [`kept_files`] counts for keeping `manifest`'s video in every rendition; `None` when
/// a part of its meta collection has to be fetched first ([`holds_meta`]). An error is the
/// video's own fault: every seeder has the same bytes.
pub(crate) fn whole_size(store: &FsStore, manifest: &Manifest) -> nfx_node::Result<Option<u64>> {
    if !holds_meta(store, manifest)? {
        return Ok(None);
    }
    match kept_entries(store, &manifest.root_hex(), None) {
        Ok((list_bytes, entries)) => Ok(Some(size_of(list_bytes, &entries))),
        Err(e @ NodeError::Refused(_)) => Err(e),
        Err(_) => Ok(None), // Deleted since.
    }
}

fn size_of(list_bytes: u64, entries: &[(String, u64)]) -> u64 {
    entries
        .iter()
        .map(|(_, size)| *size)
        .fold(list_bytes, u64::saturating_add)
}

/// How many of the bytes [`kept_files`] counts for keeping the video `root` in `renditions`
/// are in the store, and that count: `(held, size)`. The hash list and the playlists are read
/// (so the hash list is held); every other file is only looked for by name. `None` as for
/// [`kept_files`].
#[must_use]
pub fn held_bytes(
    store: &FsStore,
    root: &str,
    renditions: Option<&[String]>,
) -> Option<(u64, u64)> {
    let (list_bytes, entries) = kept_entries(store, root, renditions).ok()?;
    Some(
        entries
            .iter()
            .fold((list_bytes, list_bytes), |(held, size), (sha, bytes)| {
                let here = if store.has(sha) { *bytes } else { 0 };
                (held.saturating_add(here), size.saturating_add(*bytes))
            }),
    )
}

/// How many bytes of the video `root`'s files are in the store: its hash list, and each file it
/// names that is here, at the size the hash list declares (counted as often as it is named).
/// Which files a rendition has is not read, so a playlist that is gone (a deletion cut short)
/// hides none of the files left. `None` when the store lacks the hash list or it is not one.
#[must_use]
pub(crate) fn stored_bytes(store: &FsStore, root: &str) -> Option<u64> {
    let bytes = store.get(root).ok()?;
    let list: HashList = serde_json::from_slice(&bytes).ok()?;
    Some(
        list.files
            .iter()
            .filter(|f| is_sha256_name(&f.sha256) && store.has(&f.sha256))
            .map(|f| f.size)
            .fold(bytes.len() as u64, u64::saturating_add),
    )
}

/// The hash list's length and the files [`kept_files`] counts with their declared sizes, the
/// hash list itself left out. A file the hash list names twice is counted twice, as declared.
fn kept_entries(
    store: &FsStore,
    root: &str,
    renditions: Option<&[String]>,
) -> nfx_node::Result<(u64, Vec<(String, u64)>)> {
    let bytes = store.get(root)?;
    let list: HashList = serde_json::from_slice(&bytes).map_err(io::Error::from)?;
    if let Some(ids) = renditions
        && (ids.is_empty()
            || ids
                .iter()
                .any(|id| !list.renditions.iter().any(|r| &r.id == id)))
    {
        return Err(NodeError::Collection("no such rendition".into()));
    }
    let mut files = held_files(&list, store, renditions)?;
    files.retain(|sha| is_sha256_name(sha));
    let entries = list
        .files
        .into_iter()
        .filter(|f| files.contains(&f.sha256))
        .map(|f| (f.sha256, f.size))
        .collect();
    Ok((bytes.len() as u64, entries))
}

/// The renditions of the video `root`, by hash-list id in its order. `None` when its hash list
/// is not here.
#[must_use]
pub fn renditions_of(store: &FsStore, root: &str) -> Option<Vec<String>> {
    let bytes = store.get(root).ok()?;
    let list: HashList = serde_json::from_slice(&bytes).ok()?;
    Some(list.renditions.into_iter().map(|r| r.id).collect())
}

/// The renditions of the video `root` that played here: those with a segment among `served`
/// (the files this app's player was given), in hash-list order. An init alone does not count:
/// a player may load one for a rendition it never plays. Empty when the hash list is not
/// here, or no segment was served.
#[must_use]
pub fn played_renditions(store: &FsStore, root: &str, served: &BTreeSet<String>) -> Vec<String> {
    let Ok(bytes) = store.get(root) else {
        return Vec::new();
    };
    let Ok(list) = serde_json::from_slice::<HashList>(&bytes) else {
        return Vec::new();
    };
    list.renditions
        .iter()
        .filter(|r| {
            held_files(&list, store, Some(std::slice::from_ref(&r.id))).is_ok_and(|files| {
                list.files.iter().any(|f| {
                    f.role == Role::Segment
                        && files.contains(&f.sha256)
                        && served.contains(&f.sha256)
                })
            })
        })
        .map(|r| r.id.clone())
        .collect()
}

/// The files of the video `root` (its hash list and every file it names), for deleting:
/// `None` when its hash list is not in the store. An error when it is there but cannot be read
/// or is no hash list: which files the video has is not known then.
fn owned_files(store: &FsStore, root: &str) -> io::Result<Option<BTreeSet<String>>> {
    if !store.has(root) {
        return Ok(None);
    }
    let bytes = store
        .get(root)
        .map_err(|e| io::Error::other(format!("the hash list {root} cannot be read: {e}")))?;
    let list: HashList = serde_json::from_slice(&bytes).map_err(|e| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{root} is no hash list: {e}"),
        )
    })?;
    let mut files: BTreeSet<String> = list
        .files
        .into_iter()
        .map(|f| f.sha256)
        .filter(|sha| is_sha256_name(sha))
        .collect();
    files.insert(root.to_owned());
    Ok(Some(files))
}

/// Every file of the videos `roots`; a root whose hash list is not here stands for itself. An
/// error when the hash list of one is here but cannot be read ([`owned_files`]): what that
/// video owns is not known, so nothing may be deleted on the strength of this.
fn files_of(store: &FsStore, roots: &[&str]) -> io::Result<BTreeSet<String>> {
    let mut all = BTreeSet::new();
    for root in roots {
        match owned_files(store, root)? {
            Some(files) => all.extend(files),
            None => {
                all.insert((*root).to_owned());
            }
        }
    }
    Ok(all)
}

/// Delete the files of the video `root` that no video in `keep` (roots) uses, its hash list
/// last and only once every other file is gone, so that a call after a failure finds what is
/// left. Returns how many went; a file already gone is no failure. An error when a file could
/// not be deleted: the copy is not gone, and calling again retries. A video whose hash list is
/// not here has nothing to find. An error too, with nothing deleted, when its hash list or that
/// of a video in `keep` is here but cannot be read or is no hash list: which files are whose is
/// not known.
pub fn delete_video(store: &FsStore, root: &str, keep: &[&str]) -> io::Result<usize> {
    delete_video_sparing(store, root, keep, &BTreeSet::new()).map(|d| d.files)
}

/// What [`delete_video_sparing`] deleted.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Deleted {
    pub files: usize,
    /// What they took on disk, each measured as it went: a file that stayed (shared, or already
    /// gone) counts nothing.
    pub bytes: u64,
}

impl Deleted {
    /// One more file: the bytes it took, or `None` when it was gone already.
    fn went(&mut self, bytes: Option<u64>) {
        if let Some(bytes) = bytes {
            self.files += 1;
            self.bytes = self.bytes.saturating_add(bytes);
        }
    }
}

/// [`delete_video`], sparing the files named in `spare` as well, whatever video they are
/// of: what a node published (docs/nfx/control.md §4.8), whose hash list may be gone. What
/// went: as many files and bytes as were deleted (an error when one could not be, after the
/// others were tried).
pub fn delete_video_sparing(
    store: &FsStore,
    root: &str,
    keep: &[&str],
    spare: &BTreeSet<String>,
) -> io::Result<Deleted> {
    delete_video_until(store, root, keep, spare, None).map(|(deleted, _)| deleted)
}

/// [`delete_video_sparing`], ended early once a file is gone and `until` has passed: what
/// went, and whether nothing is left to do. While something is, its hash list is here, and
/// calling again goes on from there, with whatever is to be spared by then. A file that cannot
/// be deleted is an error of the call that tries every file left.
pub fn delete_video_until(
    store: &FsStore,
    root: &str,
    keep: &[&str],
    spare: &BTreeSet<String>,
    until: Option<Instant>,
) -> io::Result<(Deleted, bool)> {
    let Some(files) = owned_files(store, root)? else {
        return Ok((Deleted::default(), true));
    };
    let mut kept = files_of(store, keep)?;
    kept.extend(spare.iter().cloned());
    delete_members(store, root, &files, |f| !kept.contains(f), until)
}

/// Delete each of `files`, the files of the video `root`, that `may_go`, its hash list last, as
/// [`delete_video_until`] says.
fn delete_members(
    store: &FsStore,
    root: &str,
    files: &BTreeSet<String>,
    may_go: impl Fn(&str) -> bool,
    until: Option<Instant>,
) -> io::Result<(Deleted, bool)> {
    let mut deleted = Deleted::default();
    let mut failed = None;
    for f in files.iter().filter(|f| *f != root && may_go(f)) {
        if deleted.files > 0 && until.is_some_and(|by| Instant::now() >= by) {
            return Ok((deleted, false));
        }
        match remove_file_of(store, f) {
            Ok(bytes) => deleted.went(bytes),
            Err(e) => failed = failed.or(Some(e)),
        }
    }
    if let Some(e) = failed {
        return Err(io::Error::new(
            e.kind(),
            format!("deleting a file of {root}: {e}"),
        ));
    }
    if may_go(root) {
        deleted.went(remove_file_of(store, root)?);
    }
    Ok((deleted, true))
}

/// Delete the files of the video `root` that this program put in the store itself
/// ([`FsStore::wrote`]) and that neither a video in `keep` (roots) nor `spare` names, in
/// steps as [`delete_video_until`]: what went, which of its files are still here though no video
/// in `keep` uses them (once nothing is left to do, those that stay), and whether nothing is
/// left to do.
///
/// A video whose hash list another program put there is that program's, and all its files
/// stay, those this one fetched for it too: a node fetches a video's hash list first, and one
/// that seeds this video may count on them by now. For a program that shares the store with
/// others, which may keep videos in it that no list it reads names (the desktop viewer, beside
/// a nutflixd whose command line names them).
pub fn delete_own_until(
    store: &FsStore,
    root: &str,
    keep: &[&str],
    spare: &BTreeSet<String>,
    until: Option<Instant>,
) -> io::Result<(Deleted, BTreeSet<String>, bool)> {
    let here = |mut files: BTreeSet<String>, used: &BTreeSet<String>| {
        files.retain(|f| !used.contains(f) && store.has(f));
        files
    };
    if !store.wrote(root) {
        if !store.has(root) {
            return Ok((Deleted::default(), BTreeSet::new(), true));
        }
        // Nothing of it goes, whatever its hash list says, or if it cannot be read.
        let files = owned_files(store, root).ok().flatten();
        let files = files.unwrap_or_else(|| BTreeSet::from([root.to_owned()]));
        let used = files_of(store, keep).unwrap_or_default();
        return Ok((Deleted::default(), here(files, &used), true));
    }
    let Some(files) = owned_files(store, root)? else {
        return Ok((Deleted::default(), BTreeSet::new(), true));
    };
    let used = files_of(store, keep)?;
    let may_go = |f: &str| !used.contains(f) && !spare.contains(f) && store.wrote(f);
    let (deleted, done) = delete_members(store, root, &files, may_go, until)?;
    Ok((deleted, here(files, &used), done))
}

/// Delete the store's file `sha`: the bytes it took, or `None` when it was not there. One
/// already gone is no error.
fn remove_file_of(store: &FsStore, sha: &str) -> io::Result<Option<u64>> {
    let path = store.dir().join(sha);
    let bytes = match fs::symlink_metadata(&path) {
        Ok(m) => m.len(),
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    match fs::remove_file(path) {
        Ok(()) => Ok(Some(bytes)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// Delete what plays left behind when the app stopped before they ended: the files of each
/// video this program put in the store itself ([`delete_own_until`]) that no video in `keep`
/// (roots) uses, but those named in `spare`. Ended early once a file is gone and `until` has
/// passed: how many went, and whether nothing is left to do; calling again goes on with what
/// is left, and with whatever is to be spared by then.
///
/// Every other file stays: a video another program put there, whether or not that program
/// runs, a file no hash list here names, and every temporary file, which may be a write of
/// another program's in flight. An error, once every other video was tried, when a file could
/// not be deleted (one already gone is no failure). An error, with nothing deleted, when the
/// hash list of a video in `keep` is here but cannot be read ([`delete_video`]). Run it only
/// while this program plays nothing from the store.
pub fn sweep_own_until(
    store: &FsStore,
    keep: &[&str],
    spare: &BTreeSet<String>,
    until: Option<Instant>,
) -> io::Result<(usize, bool)> {
    let mut kept = files_of(store, keep)?;
    kept.extend(spare.iter().cloned());
    let may_go = |f: &str| !kept.contains(f) && store.wrote(f);
    let mut deleted = 0;
    let mut failed = None;
    let names = store.written().map(|w| w.names()).unwrap_or_default();
    for root in names.iter().filter(|name| may_go(name)) {
        if !may_be_hash_list(store, root) {
            continue;
        }
        let Ok(Some(files)) = owned_files(store, root) else {
            continue;
        };
        if deleted > 0 && until.is_some_and(|by| Instant::now() >= by) {
            return Ok((deleted, false));
        }
        match delete_members(store, root, &files, may_go, until) {
            Ok((went, done)) => {
                deleted += went.files;
                if !done {
                    return Ok((deleted, false));
                }
            }
            Err(e) => failed = failed.or(Some(e)),
        }
    }
    match failed {
        Some(e) => Err(e),
        None => Ok((deleted, true)),
    }
}

/// Whether the store's file `sha` begins as a hash list may, a JSON object: segments and
/// playlists, which do not, are told apart without reading them whole.
fn may_be_hash_list(store: &FsStore, sha: &str) -> bool {
    let mut first = [0];
    File::open(store.dir().join(sha))
        .and_then(|mut f| f.read_exact(&mut first))
        .is_ok()
        && (first[0] == b'{' || first[0].is_ascii_whitespace())
}

/// Distinguishes the temporary files of writes one process makes at once.
static WRITE_SEQ: AtomicU64 = AtomicU64::new(0);

/// What [`write_atomic`] fails with once the new file is in place: its directory could not be
/// synced, so the rename may not survive a crash. [`renamed`] tells it apart.
#[derive(Debug)]
struct NotDurable(io::Error);

impl std::fmt::Display for NotDurable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "written, but it may not survive a crash: {}", self.0)
    }
}

impl std::error::Error for NotDurable {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.0)
    }
}

/// Whether `e`, from [`write_atomic`] or a save through it, came after the rename: the new
/// file is in place and every reader finds it, only whether it survives a crash is in doubt.
/// A copy held in memory then stays the new one; any other error left the old file.
#[must_use]
pub fn renamed(e: &io::Error) -> bool {
    e.get_ref().is_some_and(|inner| inner.is::<NotDurable>())
}

/// Write `bytes` to `path` so that a reader finds the old file or the whole new one: a
/// temporary file of this write's own beside it (created exclusively, never shared with
/// another write, mode 0600 on Unix), synced, then renamed over it, and the directory synced
/// so that the rename lasts. An error before the rename leaves the old file. One after it,
/// when the directory cannot be synced, says so ([`renamed`]): the new file is in place, but
/// may not last (on Windows, where a directory cannot be opened, the rename is all there is).
///
/// The file is its owner's alone whatever the umask (its mode is set on the open file, which
/// the umask does not filter): these files say what a user watches, keeps and publishes.
/// [`stage`] and [`Staged::commit`] are the same write in two steps.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    stage(path, bytes)?.commit()
}

/// The first step of [`write_atomic`]: `bytes` written and synced to a temporary file of its
/// own beside `path`, not yet in its place. [`Staged::commit`] puts it there; dropped
/// uncommitted, it is removed, and `path` is as it was. A process that ends in between
/// leaves `path` as it was too, and the temporary file (`.<name>.tmp-…`) beside it.
pub fn stage(path: &Path, bytes: &[u8]) -> io::Result<Staged> {
    let (Some(dir), Some(name)) = (path.parent(), path.file_name()) else {
        return Err(io::Error::other(format!(
            "not a file path: {}",
            path.display()
        )));
    };
    let tmp = dir.join(format!(
        ".{}.tmp-{}-{}",
        name.to_string_lossy(),
        std::process::id(),
        WRITE_SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let mut file = options.open(&tmp)?;
    let staged = Staged {
        tmp,
        path: path.to_path_buf(),
        done: false,
    };
    // The mode it was made with is filtered by the umask (0400 leaves 0200, which its owner
    // cannot read): set on the open file, 0600 holds whatever the umask.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
    }
    file.write_all(bytes)?;
    file.sync_all()?;
    Ok(staged)
}

/// A file [`stage`] wrote beside its place and synced, not yet renamed over it.
#[derive(Debug)]
pub struct Staged {
    tmp: PathBuf,
    path: PathBuf,
    done: bool,
}

impl Staged {
    /// Rename it over its place, then sync the directory: as [`write_atomic`] after its write.
    pub fn commit(mut self) -> io::Result<()> {
        fs::rename(&self.tmp, &self.path)?;
        self.done = true;
        let dir = self.path.parent().unwrap_or(Path::new("."));
        sync_dir(dir).map_err(|e| io::Error::other(NotDurable(e)))
    }
}

impl Drop for Staged {
    fn drop(&mut self) {
        if !self.done {
            let _ = fs::remove_file(&self.tmp);
        }
    }
}

/// Make a rename in `dir` durable.
#[cfg(unix)]
fn sync_dir(dir: &Path) -> io::Result<()> {
    File::open(dir)?.sync_all()
}

/// Windows cannot open a directory to sync it: the rename is all there is.
#[cfg(not(unix))]
fn sync_dir(_dir: &Path) -> io::Result<()> {
    Ok(())
}

fn read_list<T: DeserializeOwned>(path: &Path) -> io::Result<Vec<T>> {
    match fs::read(path) {
        Ok(bytes) => Ok(serde_json::from_slice(&bytes)?),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(e),
    }
}

/// A title as it is kept: at most [`MAX_TITLE`] characters.
fn bounded(title: &str) -> String {
    title.chars().take(MAX_TITLE).collect()
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use std::path::PathBuf;

    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("nutflixd-keep-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    /// The store `dir/store` as a program opens it that lists what it puts there.
    fn recording(dir: &Path) -> FsStore {
        let written = Written::open(dir.join("written")).unwrap();
        FsStore::open(dir.join("store"))
            .unwrap()
            .recording(std::sync::Arc::new(written))
    }

    fn kept(a: &str, size: u64, last_watched: u64) -> KeptVideo {
        KeptVideo {
            a: a.into(),
            root: "0".repeat(63) + &a.len().to_string(),
            title: String::new(),
            size,
            kept_at: last_watched,
            last_watched,
            renditions: None,
            partial: false,
            reasons: Reasons::default(),
            paused: false,
        }
    }

    fn list_of(videos: Vec<KeptVideo>) -> Kept {
        let mut k = Kept::default();
        for v in videos.into_iter().rev() {
            k.insert(v);
        }
        k
    }

    #[test]
    fn the_least_recently_watched_make_room_and_never_the_one_playing() {
        let k = list_of(vec![
            kept("a", 5, 30),
            kept("bb", 5, 10),
            kept("ccc", 5, 20),
        ]);
        assert_eq!(k.total(), 15);
        // Room for 6 more under a cap of 15: the two least recently watched go, oldest first.
        let (out, fits) = k.to_evict(15, Some(6), &[]);
        let names: Vec<&str> = out.iter().map(|v| v.a.as_str()).collect();
        assert_eq!((names, fits), (vec!["bb", "ccc"], true));
        // `bb` is playing: `ccc` and `a` go instead.
        let (out, fits) = k.to_evict(15, Some(6), &["bb"]);
        let names: Vec<&str> = out.iter().map(|v| v.a.as_str()).collect();
        assert_eq!((names, fits), (vec!["ccc", "a"], true));
        // Nothing needs to go.
        assert_eq!(k.to_evict(100, Some(6), &[]), (vec![], true));
        // More than the cap alone: it cannot fit.
        assert!(!k.to_evict(16, Some(17), &[]).1);
        // A lower cap with nothing incoming: down to it.
        let (out, fits) = k.to_evict(5, None, &[]);
        assert_eq!((out.len(), fits), (2, true));
        // Protected videos over the cap: as much as can go, and it does not fit.
        let (out, fits) = k.to_evict(5, None, &["a", "bb"]);
        assert_eq!((out.len(), fits), (1, false));
    }

    #[test]
    fn sizes_near_u64_max_are_summed_exactly() {
        // Saturating at u64::MAX, the older one's removal would leave 1 byte "kept" under a
        // cap of 1, while the newer one alone takes 2.
        let k = list_of(vec![kept("new", 2, 20), kept("old", u64::MAX - 1, 10)]);
        assert_eq!(k.total(), u128::from(u64::MAX) + 1);
        let (out, fits) = k.to_evict(1, None, &[]);
        let names: Vec<&str> = out.iter().map(|v| v.a.as_str()).collect();
        assert_eq!((names, fits), (vec!["old", "new"], true));
        let (out, fits) = k.to_evict(1, None, &["new"]);
        assert_eq!(
            (out.len(), fits),
            (1, false),
            "the protected one is over the cap"
        );
    }

    #[test]
    fn an_entry_from_before_renditions_were_recorded_keeps_every_one_whole() {
        let old = r#"[{"a":"x","root":"0000000000000000000000000000000000000000000000000000000000000001","size":1,"kept_at":1,"last_watched":1}]"#;
        let dir = tmp("old-kept");
        let path = dir.join("kept.json");
        fs::write(&path, old).unwrap();
        let k = Kept::load(&path).unwrap();
        assert_eq!(k.videos()[0].renditions, None);
        assert!(!k.videos()[0].partial);
        // Written back, the defaults stay out of the file.
        k.save(&path).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert!(
            !text.contains("renditions") && !text.contains("partial"),
            "{text}"
        );

        // Renditions that cannot be held: the entry and its files stay, nothing more is
        // fetched or seeded.
        let root = "0".repeat(63) + "1";
        for ids in [vec![], vec!["720p", "720p"], vec![""], vec!["meta"]] {
            let mut v = kept("x", 1, 1);
            v.root.clone_from(&root);
            v.renditions = Some(ids.iter().map(|s| (*s).to_owned()).collect());
            fs::write(&path, serde_json::to_vec(&[v]).unwrap()).unwrap();
            let k = Kept::load(&path).unwrap();
            assert!(k.videos()[0].partial, "{ids:?}");
        }
        let _ = fs::remove_dir_all(&dir);
    }

    /// NFX-18 §2.4: a cap makes room by removing videos kept for `watched` alone. One its user
    /// asked for or published stays, though it is the least recently watched, and when the
    /// videos that stay fill the cap nothing fits.
    #[test]
    fn only_a_video_kept_for_watched_alone_makes_room() {
        let mut asked = kept("asked", 5, 1);
        asked.reasons.insert(Reason::Downloaded);
        let mut own = kept("own", 5, 2);
        own.reasons = Reasons::of(Reason::Published);
        let newer = Reasons::from(vec![Reason::Other("pinned".into())]);
        let k = list_of(vec![
            kept("watched", 5, 30),
            KeptVideo {
                reasons: newer,
                ..kept("newer", 5, 3)
            },
            own,
            asked,
        ]);
        let (out, fits) = k.to_evict(15, Some(5), &[]);
        let names: Vec<&str> = out.iter().map(|v| v.a.as_str()).collect();
        assert_eq!((names, fits), (vec!["watched"], false));
        assert_eq!(k.to_evict(25, Some(5), &[]), (vec![], true));
        let (out, fits) = k.to_evict(20, Some(5), &[]);
        assert_eq!((out.len(), fits), (1, true));
    }

    /// Reasons are a set: an entry from before them is `watched`, written back without the
    /// field; one with more is written with them all, an unknown one included; and keeping a
    /// video again adds to what it had.
    #[test]
    fn reasons_default_to_watched_merge_and_survive_a_newer_build() {
        let dir = tmp("reasons");
        let path = dir.join("kept.json");
        let root = "0".repeat(63) + "1";
        let old = format!(
            r#"[{{"a":"x","root":"{root}","size":1,"kept_at":1,"last_watched":1}},
                {{"a":"y","root":"{root}","size":1,"kept_at":1,"last_watched":2,"reasons":[]}},
                {{"a":"z","root":"{root}","size":1,"kept_at":1,"last_watched":3,
                  "reasons":["downloaded","published","pinned"],"paused":true}}]"#
        );
        fs::write(&path, old).unwrap();
        let k = Kept::load(&path).unwrap();
        let x = k.get("x").unwrap();
        assert!(x.reasons.watched_only() && !x.paused && x.files_deletable());
        assert!(k.get("y").unwrap().reasons.watched_only(), "none: watched");
        let z = k.get("z").unwrap();
        assert!(z.paused && !z.files_deletable() && !z.reasons.watched_only());
        assert!(z.reasons.contains(&Reason::Other("pinned".into())));
        k.save(&path).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert_eq!(text.matches("reasons").count(), 1, "{text}");
        assert_eq!(text.matches("paused").count(), 1, "{text}");
        assert!(text.contains(r#""pinned""#), "{text}");
        assert_eq!(Kept::load(&path).unwrap(), k);

        // Kept again by a watch, `z` stays a video its user asked for and published.
        let mut k = k;
        k.insert(KeptVideo {
            root: root.clone(),
            ..kept("z", 1, 9)
        });
        let z = k.get("z").unwrap();
        assert!(z.reasons.contains(&Reason::Published) && z.reasons.contains(&Reason::Watched));
        assert!(!z.paused, "the new entry's");
        let mut reasons = z.reasons.clone();
        assert!(!reasons.insert(Reason::Downloaded), "there already");
        assert_eq!(
            reasons
                .iter()
                .cloned()
                .map(String::from)
                .collect::<Vec<_>>(),
            ["watched", "downloaded", "published", "pinned"]
        );
        k.get_mut("x").unwrap().paused = true;
        assert!(k.get("x").unwrap().paused);
        assert!(k.get_mut("absent").is_none());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn at_most_max_kept_videos_are_kept() {
        let k = list_of(
            (0..MAX_KEPT as u64)
                .map(|i| kept(&format!("v{i}"), 1, i + 1))
                .collect(),
        );
        let (out, fits) = k.to_evict(u64::MAX, Some(1), &[]);
        assert_eq!(out.iter().map(|v| v.a.as_str()).collect::<Vec<_>>(), ["v0"]);
        assert!(fits);
    }

    #[test]
    fn the_kept_list_survives_a_restart_and_a_bad_file_is_not_taken_for_an_empty_one() {
        let dir = tmp("kept");
        let path = dir.join("kept.json");
        assert_eq!(
            Kept::load(&path).unwrap(),
            Kept::default(),
            "absent: nothing kept"
        );

        let mut k = list_of(vec![kept("a", 1, 2), kept("bb", 1, 1)]);
        assert!(k.touch("bb", 3), "watched again");
        assert!(!k.touch("zz", 3));
        k.save(&path).unwrap();
        let back = Kept::load(&path).unwrap();
        assert_eq!(back, k);
        assert_eq!(back.videos()[0].a, "bb", "most recently watched first");

        // Entries that cannot be acted on are dropped; repeats keep the most recent.
        let mut bad = kept("a", 1, 9);
        bad.root = "../../etc".into();
        let mut list = k.videos().to_vec();
        list.extend([
            bad,
            kept("bb", 1, 0),
            KeptVideo {
                a: String::new(),
                ..kept("x", 1, 0)
            },
        ]);
        fs::write(&path, serde_json::to_vec(&list).unwrap()).unwrap();
        assert_eq!(Kept::load(&path).unwrap(), k);

        fs::write(&path, b"{ not a list").unwrap();
        assert!(Kept::load(&path).is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_history_moves_a_rewatch_to_the_top_keeps_its_position_and_is_bounded() {
        let dir = tmp("history");
        let path = dir.join("history.json");
        let mut h = History::load(&path).unwrap();
        h.record("a", "First", 1);
        assert!(h.set_position("a", 95, 2));
        h.record("b", &"x".repeat(MAX_TITLE + 50), 3);
        h.record("a", "First, renamed", 4);
        assert_eq!(h.entries()[0].a, "a");
        assert_eq!(h.entries()[0].position, 95, "a rewatch resumes");
        assert_eq!(h.entries()[0].title, "First, renamed");
        assert_eq!(h.entries()[1].title.chars().count(), MAX_TITLE);
        assert!(!h.set_position("zz", 1, 5));
        h.save(&path).unwrap();
        assert_eq!(History::load(&path).unwrap(), h);

        assert_eq!(h.remove("a").map(|w| w.position), Some(95));
        assert!(h.get("a").is_none());

        for i in 0..MAX_HISTORY as u64 + 10 {
            h.record(&format!("v{i}"), "", 10 + i);
        }
        assert_eq!(h.entries().len(), MAX_HISTORY);
        assert!(h.get("b").is_none(), "the oldest went");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_budget_bounds_videos_and_bytes_an_hour() {
        let mut b = Budget::default();
        for i in 0..BUDGET_VIDEOS as u64 {
            assert!(b.allows(i, 1));
            b.spend(i, 1);
        }
        assert!(!b.allows(100, 1), "20 videos this hour");
        assert!(
            b.allows(BUDGET_WINDOW_SECS, 1),
            "the first one left the window"
        );

        let mut b = Budget::default();
        assert!(b.allows(0, BUDGET_BYTES));
        assert!(!b.allows(0, BUDGET_BYTES + 1));
        b.spend(0, BUDGET_BYTES - 10);
        assert!(!b.allows(5, 11));
        assert!(b.allows(5, 10));
    }

    /// A hash list naming `files` (name, bytes), put in `store` with the files present.
    fn put_video(store: &FsStore, name: &str, files: &[&[u8]], present: bool) -> String {
        let entries: Vec<serde_json::Value> = files
            .iter()
            .enumerate()
            .map(|(i, bytes)| {
                let sha = hex::encode(nfx_proto::sha256(bytes));
                if present {
                    store.put(bytes).unwrap();
                }
                serde_json::json!({
                    "name": format!("f{i}"), "role": "segment", "sha256": sha, "size": bytes.len(),
                })
            })
            .collect();
        let list = serde_json::json!({
            "v": 1, "video": format!("nfx:testnet:1:{name}"), "files": entries,
            "renditions": [{ "id": "720p", "playlist": "f0", "bandwidth": 1 }],
        });
        store.put(list.to_string().as_bytes()).unwrap()
    }

    /// A two-rendition video (720p, 360p: an init and two segments each, a playlist each, a
    /// master playlist) put whole in `store`. Its root, and each rendition's segments.
    fn put_two_renditions(store: &FsStore) -> (String, Vec<String>, Vec<String>) {
        let mut files = Vec::new();
        let mut renditions = Vec::new();
        let mut segments = Vec::new();
        let mut entry = |name: String, role: &str, bytes: &[u8]| {
            let sha = store.put(bytes).unwrap();
            files.push(serde_json::json!({
                "name": name, "role": role, "sha256": sha, "size": bytes.len(),
            }));
            sha
        };
        let mut master = String::from("#EXTM3U\n");
        for id in ["720p", "360p"] {
            let init = entry(
                format!("init-{id}.mp4"),
                "init",
                format!("init {id}").as_bytes(),
            );
            let mut text = format!("#EXTM3U\n#EXT-X-MAP:URI=\"{init}.mp4\"\n");
            let mut segs = Vec::new();
            for i in 0..2 {
                let seg = entry(
                    format!("{id}-{i}.m4s"),
                    "segment",
                    format!("{id} segment {i}").as_bytes(),
                );
                text.push_str(&format!("#EXTINF:2.0,\n{seg}.m4s\n"));
                segs.push(seg);
            }
            text.push_str("#EXT-X-ENDLIST\n");
            let playlist = entry(format!("{id}.m3u8"), "playlist", text.as_bytes());
            master.push_str(&format!("#EXT-X-STREAM-INF:BANDWIDTH=1\n{playlist}.m3u8\n"));
            renditions.push(serde_json::json!({
                "id": id, "playlist": format!("{id}.m3u8"), "bandwidth": 1,
            }));
            segments.push(segs);
        }
        entry("master.m3u8".into(), "playlist-master", master.as_bytes());
        let list = serde_json::json!({
            "v": 1, "video": "nfx:testnet:1:two", "files": files, "renditions": renditions,
        });
        let root = store.put(list.to_string().as_bytes()).unwrap();
        let r360 = segments.pop().unwrap();
        (root, segments.pop().unwrap(), r360)
    }

    #[test]
    fn what_played_is_what_is_kept() {
        let dir = tmp("played");
        let store = FsStore::open(dir.join("store")).unwrap();
        let (root, r720, r360) = put_two_renditions(&store);
        let (all, all_size) = kept_files(&store, &root, None).unwrap();
        assert_eq!(
            all.len(),
            1 + 3 + 2 * 3,
            "hash list, master, two playlists, 2 x (init + 2)"
        );

        // Segments of 360p played; an init alone or a playlist is no play.
        let list_files = video_files(&store, &root).unwrap().0;
        let init_720 = list_files
            .iter()
            .find(|f| store.get(f).is_ok_and(|b| b == b"init 720p"))
            .unwrap()
            .clone();
        let served: BTreeSet<String> = [r360[0].clone(), init_720].into();
        assert_eq!(played_renditions(&store, &root, &served), ["360p"]);
        assert!(played_renditions(&store, &root, &BTreeSet::new()).is_empty());
        let both: BTreeSet<String> = [r720[1].clone(), r360[1].clone()].into();
        assert_eq!(played_renditions(&store, &root, &both), ["720p", "360p"]);
        assert_eq!(renditions_of(&store, &root).unwrap(), ["720p", "360p"]);
        assert!(renditions_of(&store, &"0".repeat(64)).is_none());

        // Kept as 360p: no file of 720p's but the playlist every holder keeps.
        let ids = vec!["360p".to_owned()];
        let (files, size) = kept_files(&store, &root, Some(&ids)).unwrap();
        assert_eq!(
            files.len(),
            1 + 3 + 3,
            "every playlist stays: the meta collection"
        );
        assert!(r360.iter().all(|f| files.contains(f)));
        assert!(r720.iter().all(|f| !files.contains(f)));
        assert!(size < all_size);
        // A rendition the hash list lacks, or none, is no keep.
        assert!(kept_files(&store, &root, Some(&["1080p".to_owned()])).is_none());
        assert!(kept_files(&store, &root, Some(&[])).is_none());

        // What is held counts by the same rule: all of it while whole, less once a segment
        // goes, and only the renditions kept.
        assert_eq!(held_bytes(&store, &root, None), Some((all_size, all_size)));
        assert_eq!(held_bytes(&store, &root, Some(&ids)), Some((size, size)));
        let gone = store.get(&r720[0]).unwrap().len() as u64;
        store.remove(&r720[0]).unwrap();
        assert_eq!(
            held_bytes(&store, &root, None),
            Some((all_size - gone, all_size))
        );
        assert_eq!(held_bytes(&store, &root, Some(&ids)), Some((size, size)));
        assert!(held_bytes(&store, &"0".repeat(64), None).is_none());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn deleting_a_video_spares_the_files_another_one_keeps() {
        let dir = tmp("store");
        let store = FsStore::open(dir.join("store")).unwrap();
        let shared: &[u8] = b"an init segment both videos have";
        let x = put_video(&store, "x", &[shared, b"x only"], true);
        let y = put_video(&store, "y", &[shared, b"y only"], true);
        let partial = put_video(&store, "z", &[b"z one", b"z two"], false);

        let (files, size) = video_files(&store, &x).unwrap();
        assert_eq!(files.len(), 3, "two files and the hash list");
        assert!(size > shared.len() as u64);
        assert!(is_whole(&store, &x));
        assert!(!is_whole(&store, &partial));
        assert!(video_files(&store, &"0".repeat(64)).is_none());

        // x goes; y keeps the shared file.
        assert_eq!(delete_video(&store, &x, &[&y]).unwrap(), 2);
        assert!(!store.has(&x));
        assert!(is_whole(&store, &y));
        assert_eq!(delete_video(&store, &x, &[&y]).unwrap(), 0, "already gone");
        // A video that another kept one shares its root with loses nothing.
        assert_eq!(delete_video(&store, &y, &[&y]).unwrap(), 0);
        assert!(is_whole(&store, &y));
        let _ = fs::remove_dir_all(&dir);
    }

    /// What a deletion reports is what went: a file spared by name, or one another video
    /// keeps, counts no byte, and the hash list counts its own.
    #[test]
    fn a_deletion_spares_named_files_and_counts_only_the_bytes_that_went() {
        let dir = tmp("sparing");
        let store = FsStore::open(dir.join("store")).unwrap();
        let (shared, named, own): (&[u8], &[u8], &[u8]) =
            (b"shared with y", b"named by a publication", b"x alone");
        let x = put_video(&store, "x", &[shared, named, own], true);
        let y = put_video(&store, "y", &[shared], true);
        let sha = |b: &[u8]| hex::encode(nfx_proto::sha256(b));
        let spare = BTreeSet::from([sha(named)]);
        let list_bytes = fs::metadata(store.dir().join(&x)).unwrap().len();
        let deleted = delete_video_sparing(&store, &x, &[&y], &spare).unwrap();
        assert_eq!(
            deleted,
            Deleted {
                files: 2,
                bytes: own.len() as u64 + list_bytes,
            }
        );
        assert!(store.has(&sha(shared)) && store.has(&sha(named)));
        assert!(!store.has(&sha(own)) && !store.has(&x));
        // A spared file keeps a hash list it names too, as a kept root does.
        let z = put_video(&store, "z", &[b"z alone"], true);
        let spare = BTreeSet::from([z.clone()]);
        assert_eq!(
            delete_video_sparing(&store, &z, &[], &spare).unwrap(),
            Deleted { files: 1, bytes: 7 }
        );
        assert!(store.has(&z));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_deletion_that_fails_keeps_the_hash_list_so_that_it_can_be_retried() {
        let dir = tmp("undeletable");
        let store = FsStore::open(dir.join("store")).unwrap();
        let x = put_video(&store, "x", &[b"x one", b"x two"], true);
        let stuck = hex::encode(nfx_proto::sha256(b"x two"));
        // A directory under the file's name: unlinking it fails, whoever runs the test.
        fs::remove_file(store.dir().join(&stuck)).unwrap();
        fs::create_dir(store.dir().join(&stuck)).unwrap();
        fs::write(store.dir().join(&stuck).join("in"), b"").unwrap();
        assert!(delete_video(&store, &x, &[]).is_err());
        assert!(store.has(&x), "the hash list stays, to find what is left");
        assert!(
            !store
                .dir()
                .join(hex::encode(nfx_proto::sha256(b"x one")))
                .exists()
        );
        // Once the file can go, a second call finishes.
        fs::remove_dir_all(store.dir().join(&stuck)).unwrap();
        assert_eq!(delete_video(&store, &x, &[]).unwrap(), 1, "the hash list");
        assert!(!store.has(&x));
        let _ = fs::remove_dir_all(&dir);
    }

    /// A hash list that is here but cannot be read leaves who owns what unknown: nothing is
    /// deleted, by a removal or a sweep, and saying so; once it can be read, they go on.
    #[test]
    fn an_unreadable_hash_list_deletes_nothing() {
        let dir = tmp("unreadable-list");
        let store = recording(&dir);
        let none = BTreeSet::new();
        let shared: &[u8] = b"a file both videos have";
        let x = put_video(&store, "x", &[shared, b"x only"], true);
        let y = put_video(&store, "y", &[shared, b"y only"], true);
        let path = store.dir().join(&y);
        let good = fs::read(&path).unwrap();
        let mut rotted = good.clone();
        rotted[0] ^= 1;
        fs::write(&path, &rotted).unwrap();
        assert!(store.has(&y) && store.get(&y).is_err());

        // y kept, its list unreadable: x's shared file may be y's, so nothing goes.
        assert!(delete_video(&store, &x, &[&y]).is_err());
        assert!(delete_own_until(&store, &x, &[&y], &none, None).is_err());
        assert!(sweep_own_until(&store, &[&y], &none, None).is_err());
        assert!(is_whole(&store, &x), "nothing deleted");
        // y itself: its files are not known, so it stays, and saying so.
        assert!(delete_video(&store, &y, &[&x]).is_err());
        assert!(store.dir().join(&y).exists());
        // Not a hash list at all, though it matches its name: the same.
        let junk = store.put(b"not a hash list").unwrap();
        assert_eq!(
            delete_video(&store, &junk, &[]).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        assert!(store.has(&junk));

        // Readable again: x goes but the shared file.
        fs::write(&path, &good).unwrap();
        assert_eq!(delete_video(&store, &x, &[&y]).unwrap(), 2);
        assert!(is_whole(&store, &y));
        let _ = fs::remove_dir_all(&dir);
    }

    /// A sweep takes the videos this program put in the store that nothing keeps, and no other
    /// file: not another program's video, nor a file of one that it fetched for it, nor what no
    /// hash list here names, nor a temporary file, whoever's.
    #[test]
    fn a_sweep_takes_only_the_videos_this_program_put_there() {
        let dir = tmp("sweep");
        let other = FsStore::open(dir.join("store")).unwrap();
        let none = BTreeSet::new();
        let shared: &[u8] = b"in the other's video and in one of ours";
        let theirs = put_video(&other, "theirs", &[shared, b"theirs alone"], true);
        let half = put_video(&other, "half", &[b"fetched here"], false);
        let stray = other.put(b"a file no hash list names").unwrap();
        let store = recording(&dir);
        store.put(b"fetched here").unwrap();
        let x = put_video(&store, "x", &[b"x one", b"x two"], true);
        let y = put_video(&store, "y", &[b"y one", shared], true);
        let loose = store.put(b"ours, but no hash list names it").unwrap();
        fs::create_dir_all(store.dir().join(".nfxd")).unwrap();
        fs::write(store.dir().join(".nfxd").join("blobs.db"), b"index").unwrap();
        let temporary = [1, std::process::id()]
            .map(|pid| store.dir().join(format!(".tmp-{}-{pid}-0", "a".repeat(64))));
        for t in &temporary {
            fs::write(t, b"").unwrap();
        }

        // A store that keeps no list of what it put there has nothing of its own.
        assert_eq!(
            sweep_own_until(&other, &[], &none, None).unwrap(),
            (0, true)
        );
        // y's own file and its hash list go.
        assert_eq!(
            sweep_own_until(&store, &[&x], &none, None).unwrap(),
            (2, true)
        );
        assert!(!store.has(&y) && is_whole(&store, &x));
        assert!(is_whole(&store, &theirs) && is_whole(&store, &half));
        assert!(store.has(&stray) && store.has(&loose));
        assert!(store.dir().join(".nfxd").join("blobs.db").exists());
        assert!(temporary.iter().all(|t| t.exists()));
        // A file named in `spare` stays though no kept video uses it: a published video's,
        // whose entry left the list.
        let (spare, _) = video_files(&store, &x).unwrap();
        assert_eq!(
            sweep_own_until(&store, &[], &spare, None).unwrap(),
            (0, true)
        );
        assert!(is_whole(&store, &x));
        let _ = fs::remove_dir_all(&dir);
    }

    /// A video another program put in the store loses nothing, a file this one fetched for it
    /// included; one this program put there loses only the files it put there. Each says how
    /// many went, and which stay that no kept video uses.
    #[test]
    fn a_deletion_of_our_own_leaves_what_another_program_put_there() {
        let dir = tmp("own");
        let other = FsStore::open(dir.join("store")).unwrap();
        let none = BTreeSet::new();
        let shared: &[u8] = b"there before ours";
        let theirs = put_video(&other, "theirs", &[shared, b"fetched here"], false);
        other.put(shared).unwrap();
        let store = recording(&dir);
        store.put(b"fetched here").unwrap();
        let ours = put_video(&store, "ours", &[shared, b"ours alone"], true);
        let own = |root: &str, keep: &[&str], spare: &BTreeSet<String>| {
            let (went, stay, done) = delete_own_until(&store, root, keep, spare, None).unwrap();
            assert!(done && stay.iter().all(|f| store.has(f)));
            (went.files, stay.len())
        };

        assert_eq!(own(&theirs, &[], &none), (0, 3), "all of it stays");
        assert!(is_whole(&store, &theirs));
        // Its hash list damaged, it is no less the other's.
        let path = store.dir().join(&theirs);
        let good = fs::read(&path).unwrap();
        fs::write(&path, b"{").unwrap();
        assert_eq!(own(&theirs, &[], &none), (0, 1));
        assert!(store.has(&theirs));
        fs::write(&path, &good).unwrap();

        // Kept, all of it is used; to be spared, all of it stays and is counted.
        assert_eq!(own(&ours, &[&ours], &none), (0, 0));
        let (spare, _) = video_files(&store, &ours).unwrap();
        assert_eq!(own(&ours, &[], &spare), (0, 3));
        assert!(is_whole(&store, &ours));
        assert_eq!(own(&ours, &[], &none), (2, 1), "the one there before it");
        assert!(!store.has(&ours) && is_whole(&store, &theirs));
        assert_eq!(own(&ours, &[], &none), (0, 0), "nothing left to find");
        let _ = fs::remove_dir_all(&dir);
    }

    /// A deletion or a sweep ended early has taken one file at least, says that it is not done,
    /// and goes on where it was: a video's hash list goes last, and what is to be spared by then
    /// is spared.
    #[test]
    fn a_deletion_in_steps_goes_on_and_spares_what_it_is_told_meanwhile() {
        let dir = tmp("steps");
        let store = recording(&dir);
        let x = put_video(&store, "x", &[b"one", b"two", b"three"], true);
        let (files, _) = video_files(&store, &x).unwrap();
        let there = || files.iter().filter(|f| store.has(f)).count();
        let (all, now) = (there(), Instant::now());
        let none = BTreeSet::new();
        let step = |spare: &BTreeSet<String>| {
            delete_video_until(&store, &x, &[], spare, Some(now)).unwrap()
        };
        let (first, done) = step(&none);
        assert!(first.files == 1 && !done && there() == all - 1);
        assert!(store.has(&x), "its hash list goes last");
        // One of those left is to be spared from now on.
        let spare: BTreeSet<String> = files
            .iter()
            .find(|f| **f != x && store.has(f))
            .cloned()
            .into_iter()
            .collect();
        let mut steps = 1;
        while !step(&spare).1 {
            steps += 1;
            assert!(steps <= all, "each step takes a file");
        }
        assert!(!store.has(&x));
        assert_eq!(there(), 1, "the one spared");

        // The same of this program's own, one video at a time, and of a sweep over two of them.
        let y = put_video(&store, "y", &[b"four", b"five"], true);
        let z = put_video(&store, "z", &[b"six", b"seven"], true);
        let own = || {
            let (went, here, done) = delete_own_until(&store, &y, &[], &none, Some(now)).unwrap();
            (went.files, here.len(), done)
        };
        assert_eq!(own(), (1, 2, false));
        assert_eq!(own(), (2, 0, true));
        let w = put_video(&store, "w", &[b"eight", b"nine"], true);
        let mut went = 0;
        for step in 1.. {
            let (files, done) = sweep_own_until(&store, &[], &none, Some(now)).unwrap();
            went += files;
            if done {
                break;
            }
            assert!(files > 0 && step <= 6, "each step takes a file");
        }
        assert_eq!(went, 6);
        assert!(!store.has(&z) && !store.has(&w));
        let _ = fs::remove_dir_all(&dir);
    }

    /// A change undone in a list another program may have written since, over every case: the
    /// entry before it (none, the same revision, an older one; published before or not) by what
    /// happened since. What another program made of the entry stays, and else the list is as it
    /// was, but for a pause and a later watch. Other entries are never touched.
    #[test]
    fn an_undo_keeps_what_another_program_did_since_in_every_case() {
        #[derive(Debug, Clone, Copy, PartialEq)]
        enum Since {
            Nothing,
            Paused,
            Watched,
            Asked,
            Published,
            Removed,
            Moved,
        }
        use Since::{Asked, Moved, Nothing, Paused, Published, Removed, Watched};
        let (this, older) = ("f".repeat(64), "d".repeat(64));
        let both = || {
            let mut reasons = Reasons::default();
            reasons.insert(Reason::Published);
            reasons
        };
        let there = |root: &str, reasons: Reasons| KeptVideo {
            root: root.to_owned(),
            partial: root == this,
            reasons,
            ..kept("a", 1, 4)
        };
        let befores = [
            None,
            Some(there(&this, Reasons::default())),
            Some(there(&this, both())),
            Some(there(&older, Reasons::default())),
            Some(there(&older, both())),
        ];
        for (was, paused, since) in befores.iter().flat_map(|was| {
            [false, true].into_iter().flat_map(move |paused| {
                [Nothing, Paused, Watched, Asked, Published, Removed, Moved]
                    .map(|since| (was, paused, since))
            })
        }) {
            let case = format!("{since:?} since, written paused {paused}, before: {was:?}");
            let before = list_of(was.iter().cloned().chain([kept("b", 1, 3)]).collect());
            let same = was.as_ref().filter(|v| v.root == this);
            let wrote = KeptVideo {
                root: this.clone(),
                kept_at: same.map_or(9, |v| v.kept_at),
                paused,
                ..kept("a", 2, 9)
            };
            let change = |k: &mut Kept| k.insert(wrote.clone());
            let mut now = before.clone();
            change(&mut now);
            let v = now.get_mut("a").unwrap();
            match since {
                Nothing => {}
                Paused => v.paused = true,
                Watched => v.last_watched = 11,
                Asked => drop(v.reasons.insert(Reason::Downloaded)),
                // As a library keeps what it published: the reasons there stay.
                Published => {
                    v.reasons.insert(Reason::Published);
                    (v.last_watched, v.paused) = (12, false);
                }
                Removed => drop(now.remove("a")),
                Moved => v.root = "e".repeat(64),
            }
            let theirs = now.clone();
            now.undo("a", &before, change);
            let published = was
                .as_ref()
                .is_some_and(|v| v.reasons.contains(&Reason::Published));
            let expected = match since {
                Nothing => before.clone(),
                Paused => {
                    let mut k = before.clone();
                    if let Some(v) = k.get_mut("a") {
                        v.paused = !paused;
                    }
                    k
                }
                Watched if !published => {
                    let mut k = before.clone();
                    if let Some(v) = k.get_mut("a") {
                        v.last_watched = 11;
                    }
                    k
                }
                Watched | Asked | Published | Removed | Moved => theirs,
            };
            assert_eq!(now, expected, "{case}");
            assert_eq!(now.get("b"), before.get("b"), "{case}");
        }
    }

    /// An undone change puts each entry it names back as it was, where it was, and leaves every
    /// other as it is now.
    #[test]
    fn an_undone_change_touches_only_the_entries_it_names() {
        let before = list_of(vec![kept("a", 1, 4), kept("b", 1, 3), kept("c", 1, 2)]);
        let named = |a: &[&str]| a.iter().map(|a| (*a).to_owned()).collect::<BTreeSet<_>>();
        let mut now = before.clone();
        now.remove("b");
        now.insert(kept("d", 1, 9));
        now.insert(KeptVideo {
            title: "another".into(),
            ..kept("c", 1, 9)
        });
        let mut all = now.clone();
        all.restore(&before, &named(&["b", "c", "d"]));
        assert_eq!(all, before);
        now.restore(&before, &named(&["b", "d"]));
        assert_eq!(now.get("b"), before.get("b"));
        assert!(!now.contains("d"));
        assert_eq!(now.get("c").unwrap().title, "another");
    }

    #[test]
    fn an_atomic_write_replaces_the_whole_file() {
        let dir = tmp("atomic");
        let path = dir.join("f.json");
        write_atomic(&path, b"one").unwrap();
        write_atomic(&path, b"two").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"two");
        assert_eq!(
            fs::read_dir(&dir).unwrap().count(),
            1,
            "no temporary file left"
        );
        // Not a file path, or no directory to write in: an error, nothing written.
        let refused = write_atomic(Path::new("/"), b"x").unwrap_err();
        assert!(!renamed(&refused));
        assert!(!renamed(
            &write_atomic(&dir.join("absent").join("f.json"), b"x").unwrap_err()
        ));
        // A directory that cannot be synced comes after the rename: told apart.
        assert!(renamed(&io::Error::other(NotDurable(io::Error::other(
            "no sync"
        )))));
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn a_file_written_is_its_owner_s_alone_and_a_staged_one_waits_for_its_commit() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tmp("atomic-mode");
        let path = dir.join("f.json");
        write_atomic(&path, b"one").unwrap();
        // Whatever the umask, and over a file that was open to others.
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        write_atomic(&path, b"two").unwrap();
        let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&path), 0o600);
        // Staged: the old file stays until the commit; dropped, nothing is left of it.
        let staged = stage(&path, b"three").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"two");
        drop(staged);
        assert_eq!(fs::read(&path).unwrap(), b"two");
        assert_eq!(
            fs::read_dir(&dir).unwrap().count(),
            1,
            "no temporary file left"
        );
        stage(&path, b"four").unwrap().commit().unwrap();
        assert_eq!(
            (fs::read(&path).unwrap(), mode(&path)),
            (b"four".to_vec(), 0o600)
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// The umask is the whole process's, and the tests beside this one make files and check
    /// their modes: it is changed only in a child that runs this test alone. Under a umask
    /// that takes the owner's read, write or both, a file written, a staged one committed and
    /// a key made are 0600 all the same, and read back.
    #[cfg(unix)]
    #[test]
    fn a_file_is_its_owner_s_alone_under_any_umask() {
        use std::os::unix::fs::PermissionsExt as _;
        const NAME: &str = "keep::tests::a_file_is_its_owner_s_alone_under_any_umask";
        const ALONE: &str = "NUTFLIXD_TEST_ALONE";
        if std::env::var_os(ALONE).is_none_or(|t| t != NAME) {
            let run = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", NAME, "--test-threads=1"])
                .env(ALONE, NAME)
                .output()
                .unwrap();
            let (out, err) = (
                String::from_utf8_lossy(&run.stdout),
                String::from_utf8_lossy(&run.stderr),
            );
            // Passed, and ran: a name that matched no test would pass too.
            assert!(
                run.status.success() && out.contains(" 1 passed"),
                "{out}\n{err}"
            );
            return;
        }
        let dir = tmp("umask");
        let keys = crate::key::KeyDir::open(&dir.join("keys")).unwrap();
        let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        for umask in [0o400, 0o200, 0o600, 0o777] {
            rustix::process::umask(rustix::fs::Mode::from_raw_mode(umask));
            let path = dir.join(format!("f-{umask:o}.json"));
            write_atomic(&path, b"one").unwrap();
            assert_eq!(
                (fs::read(&path).unwrap(), mode(&path)),
                (b"one".to_vec(), 0o600),
                "{umask:o}"
            );
            stage(&path, b"two").unwrap().commit().unwrap();
            assert_eq!(
                (fs::read(&path).unwrap(), mode(&path)),
                (b"two".to_vec(), 0o600),
                "{umask:o}"
            );
            let key = dir.join(format!("k-{umask:o}.key"));
            crate::key::create(&key).unwrap();
            assert_eq!(mode(&key), 0o600, "{umask:o}");
            crate::key::load(&key).unwrap();
            let npub = keys.create().unwrap();
            assert_eq!(
                mode(&dir.join("keys").join(format!("{npub}.key"))),
                0o600,
                "{umask:o}"
            );
            keys.load(&npub).unwrap();
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn concurrent_atomic_writes_never_share_a_temporary_file() {
        let dir = tmp("atomic-race");
        let path = dir.join("f.json");
        let bodies: Vec<Vec<u8>> = (0..8u8).map(|i| vec![b'a' + i; 64 * 1024]).collect();
        std::thread::scope(|scope| {
            for body in &bodies {
                let path = &path;
                scope.spawn(move || {
                    for _ in 0..20 {
                        write_atomic(path, body).unwrap();
                    }
                });
            }
        });
        // Whole, one writer's bytes: never two writes through one temporary file.
        let got = fs::read(&path).unwrap();
        assert!(bodies.contains(&got), "{} bytes, mixed", got.len());
        assert_eq!(
            fs::read_dir(&dir).unwrap().count(),
            1,
            "no temporary file left"
        );
        let _ = fs::remove_dir_all(&dir);
    }
}
