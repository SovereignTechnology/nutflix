//! The embedded tracker's swarms and the bridge's (NFX-10 §2), withdrawn by revision (NFX-02 §6).
//!
//! A swarm is named by a video and a rendition id, never by a creator or a revision (NFX-10
//! §2): two revisions of one video that both have a rendition share its swarm, and so do two
//! creators' videos of one video-id. A deletion withdraws every revision at its address up to
//! its own `created_at`, and a later revision republishes the video. So each swarm is kept with
//! the revisions whose hash lists name it and goes only once none of them is left (NFX-10 §1),
//! and a revision a deletion already withdrew is not registered again.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Mutex, MutexGuard, PoisonError};

use nfx_node::bridge::Bridge;
use nfx_node::store::ContentStore;
use nfx_node::tracker::Tracker;
use nfx_proto::hashlist::HashList;
use nfx_proto::manifest::Manifest;

/// What the embedded tracker admits and the bridge joins, by revision.
#[derive(Default)]
pub(crate) struct WebSwarms {
    /// One admission or withdrawal at a time, its tracker and bridge calls included: a revision
    /// admitted while a withdrawal that covers it is under way would otherwise stay.
    turn: tokio::sync::Mutex<()>,
    registry: Mutex<Registry>,
}

impl WebSwarms {
    fn registry(&self) -> MutexGuard<'_, Registry> {
        self.registry.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Admit the swarm of every rendition of `manifest`'s verified hash list `list` on `tracker`,
    /// as far as it has room, and with a `bridge`, join those of the renditions held (`only`;
    /// every one when `None`): unless a deletion already withdrew `manifest`, as when a watch
    /// resolved it before the deletion and admits it after. The revision is registered with the
    /// swarms its hash list names, and the swarms the tracker holds for it then, those admitted
    /// here or already, and none a full tracker refused; and registered even with none, for the
    /// bridge's swarms and their withdrawal. False when a deletion had withdrawn it: nothing of
    /// it is admitted.
    pub(crate) async fn admit(
        &self,
        tracker: &Tracker,
        bridge: Option<&Bridge>,
        store: &dyn ContentStore,
        manifest: &Manifest,
        list: &HashList,
        only: Option<&[String]>,
    ) -> bool {
        let _turn = self.turn.lock().await;
        if !self.registry().admits(manifest) {
            return false;
        }
        // A full tracker admits the renditions before it filled, and refuses the rest.
        let _ = tracker.admit(list);
        let named: Vec<String> = list
            .renditions
            .iter()
            .map(|r| manifest.addr.web_tracker_infohash(&r.id))
            .collect();
        let tracked = named
            .iter()
            .filter(|h| tracker.admits(h))
            .cloned()
            .collect();
        let bridged = match bridge {
            Some(bridge) => bridge.serve(list, store, only).await.ok(),
            None => None,
        };
        self.registry().register(manifest, named, tracked, bridged);
        true
    }

    /// A deletion withdrew the revisions of manifest address `a` up to `cutoff` (NFX-02 §6): the
    /// tracker refuses each swarm the hash list of no revision left names (NFX-10 §1), and the
    /// bridge leaves each swarm no revision left joined. A swarm a list left names stays open on
    /// the tracker, though its revision's admission found the tracker full: it is held for that
    /// revision from now on, and goes with it. Where the bridge served a swarm with a withdrawn
    /// revision's segments, it serves it with those of the revision left that joined it last, in
    /// place, as the mesh does its stream rooms: its connections there stay, and an upload of a
    /// segment those no longer name at its id ends ([`Bridge::serve`]); with no such revision, or
    /// one whose segments it cannot join with, it leaves the swarm and drops its connections.
    /// Returns the revisions left that the tracker holds a swarm for now and did not before: their
    /// deletions want checking from now on.
    pub(crate) async fn withdraw(
        &self,
        tracker: &Tracker,
        bridge: Option<&Bridge>,
        store: &dyn ContentStore,
        a: &str,
        cutoff: u64,
    ) -> Vec<Manifest> {
        let _turn = self.turn.lock().await;
        let w = self.registry().withdraw(a, cutoff);
        Self::carry_out(&self.registry, tracker, bridge, store, w).await
    }

    /// The node let go of the revisions of manifest address `a` whose hash list is `root` (every
    /// one of the address when `None`), for no deletion: they are unregistered, and the tracker and
    /// the bridge leave what they alone held, as at a withdrawal ([`WebSwarms::withdraw`]). No date
    /// is noted: one admitted again is registered again. Returns what a withdrawal does, once the
    /// bridge has done what it was told: from then on it serves none of their segments.
    pub(crate) async fn release(
        &self,
        tracker: &Tracker,
        bridge: Option<&Bridge>,
        store: &dyn ContentStore,
        a: &str,
        root: Option<&str>,
    ) -> Vec<Manifest> {
        let _turn = self.turn.lock().await;
        let w = self
            .registry()
            .remove(|r| r.a == a && root.is_none_or(|x| r.manifest.root_hex() == x));
        let kept_for = Self::carry_out(&self.registry, tracker, bridge, store, w).await;
        if let Some(bridge) = bridge {
            // The bridge answers this after everything it was told before (its leaves and
            // joins above): an acknowledgement that they are done.
            let _ = bridge.swarms().await;
        }
        kept_for
    }

    /// Have the tracker and the bridge do what withdrawing or releasing revisions left to do
    /// ([`Withdrawal`]); with the turn held. The revisions left that the tracker holds a swarm
    /// for now and did not before.
    async fn carry_out(
        registry: &Mutex<Registry>,
        tracker: &Tracker,
        bridge: Option<&Bridge>,
        store: &dyn ContentStore,
        w: Withdrawal,
    ) -> Vec<Manifest> {
        tracker.withdraw(&w.refuse);
        let Some(bridge) = bridge else {
            return w.kept_for;
        };
        // The swarms an heir takes are joined again with its segments before any is left: the
        // rest now, and one the heir cannot join after.
        let leave: Vec<String> = {
            let taken: HashSet<&str> = w
                .rejoin
                .iter()
                .flat_map(|heir| heir.swarms.iter().map(|(_, h)| h.as_str()))
                .collect();
            w.leave
                .iter()
                .filter(|h| !taken.contains(h.as_str()))
                .cloned()
                .collect()
        };
        if !leave.is_empty() {
            let _ = bridge.leave(leave).await;
        }
        let mut lost = Vec::new();
        for heir in w.rejoin {
            let list = store
                .get(&heir.manifest.root_hex())
                .ok()
                .and_then(|bytes| HashList::verify_for(&bytes, &heir.manifest).ok());
            let ids: Vec<String> = heir.swarms.iter().map(|(id, _)| id.clone()).collect();
            let joined = match list {
                Some(list) => bridge
                    .serve(&list, store, Some(&ids))
                    .await
                    .unwrap_or_default(),
                None => Vec::new(),
            };
            // One it cannot join again is left: a withdrawn revision's segments are not served.
            lost.extend(
                heir.swarms
                    .into_iter()
                    .filter(|(id, _)| !joined.contains(id))
                    .map(|(_, h)| h),
            );
        }
        if !lost.is_empty() {
            let _ = bridge.leave(lost.clone()).await;
            registry
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .unbridge(&lost);
        }
        w.kept_for
    }

    /// Whether a revision of manifest address `a` is served here: the tracker holds a swarm for it
    /// (one its admission admitted, or one kept open for it at another's withdrawal), or the
    /// bridge is in a swarm for it. What keeps a watch's deletion check going. A revision
    /// registered with neither (a full tracker, and no bridge or one that joined nothing) stays
    /// registered, but serves nothing.
    pub(crate) fn serves(&self, a: &str) -> bool {
        self.registry()
            .revisions
            .iter()
            .any(|r| r.a == a && r.serves())
    }

    /// The renditions whose swarms the bridge joined for `manifest`, this revision (the `webrtc`
    /// beacon endpoint's): `None` when it joined none for it, or the bridge refused. Never
    /// empty: an endpoint with no `renditions` names every one (NFX-03 §4).
    pub(crate) fn bridged(&self, manifest: &Manifest) -> Option<Vec<String>> {
        let registry = self.registry();
        let r = registry.revisions.iter().find(|r| r.is(manifest))?;
        r.bridged
            .as_ref()
            .map(|b| b.iter().map(|j| j.id.clone()).collect::<Vec<_>>())
            .filter(|ids| !ids.is_empty())
    }

    /// The date up to which a deletion withdrew the revisions of manifest address `a` here: `None`
    /// before one did.
    pub(crate) fn withdrawn_up_to(&self, a: &str) -> Option<u64> {
        self.registry().withdrawn.get(a).copied()
    }

    /// Hold the turn: an admission or a withdrawal waits until the guard is dropped.
    #[cfg(test)]
    pub(crate) async fn hold_turn(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.turn.lock().await
    }
}

/// The revisions registered, and the cutoffs that withdrew others.
#[derive(Default)]
struct Registry {
    /// By manifest address, the latest date up to which a deletion withdrew its revisions: one
    /// dated then or before is not registered again.
    withdrawn: BTreeMap<String, u64>,
    /// In the order they were last admitted.
    revisions: Vec<Registered>,
    /// Admissions in which the bridge joined a swarm, counted: what [`Joined::at`] counts.
    joins: u64,
}

/// A revision and its swarms.
struct Registered {
    a: String,
    manifest: Manifest,
    /// The tracker infohashes of the swarms of every rendition its verified hash list names: the
    /// swarms it keeps open on the tracker while it is registered (NFX-10 §1).
    named: Vec<String>,
    /// Those the tracker holds for it: held once it was admitted (its admission admitted them, or
    /// they were admitted already), or kept open for it when another revision that held them was
    /// withdrawn. A full tracker refuses the rest, or all of them.
    tracked: Vec<String>,
    /// The swarms the bridge joined for it.
    bridged: Option<Vec<Joined>>,
}

/// A swarm the bridge joined for a revision.
struct Joined {
    /// Its rendition id.
    id: String,
    /// Its tracker infohash.
    h: String,
    /// When the bridge last joined it with this revision's segments ([`Registry::joins`]): the
    /// bridge serves a swarm with the segments of the revision that joined it last, its owner.
    /// An admission again in which the bridge did not join it (its playlist unreadable then)
    /// leaves this as it was: the bridge still serves whichever revision's segments it did.
    at: u64,
}

impl Registered {
    fn is(&self, m: &Manifest) -> bool {
        self.manifest.author == m.author
            && self.manifest.addr == m.addr
            && self.manifest.created_at == m.created_at
            && self.manifest.root == m.root
    }

    fn bridges(&self, h: &str) -> Option<&Joined> {
        self.bridged.iter().flatten().find(|j| j.h == h)
    }

    /// Whether the tracker holds a swarm for it, or the bridge is in one ([`WebSwarms::serves`]).
    fn serves(&self) -> bool {
        !self.tracked.is_empty() || self.bridged.as_ref().is_some_and(|b| !b.is_empty())
    }
}

/// What a withdrawal leaves the tracker and the bridge to do.
#[derive(Debug, Default, PartialEq, Eq)]
struct Withdrawal {
    /// Swarms a withdrawn revision's admission held on the tracker that no revision left names:
    /// the tracker refuses them.
    refuse: Vec<String>,
    /// Swarms where the bridge serves no revision left: none left joined them, or a withdrawn
    /// one's segments are what it serves there.
    leave: Vec<String>,
    /// Of the latter, those a revision left joined: served with the segments of the last of them
    /// from now on, in place ([`WebSwarms::withdraw`]). The bridge leaves the rest.
    rejoin: Vec<Heir>,
    /// The revisions left that the tracker holds a swarm for now and did not before: one a
    /// withdrawn revision held, which their hash lists name, kept open for them.
    kept_for: Vec<Manifest>,
}

#[derive(Debug, PartialEq, Eq)]
struct Heir {
    manifest: Manifest,
    /// Rendition id and tracker infohash.
    swarms: Vec<(String, String)>,
}

impl Registry {
    /// Whether `m` may be registered: no deletion withdrew it.
    fn admits(&self, m: &Manifest) -> bool {
        self.withdrawn
            .get(&m.a_tag())
            .is_none_or(|&cutoff| m.created_at > cutoff)
    }

    /// `m` was admitted: its hash list names the swarms `named` (infohashes), the tracker holds
    /// those of them in `tracked` for it, and the bridge joined the swarms of the renditions
    /// `bridged` now, with its segments: `m` owns them. Admitted again, it moves to the end, with
    /// the swarms the tracker holds for it now, and keeps the swarms the bridge joined for it
    /// before: the bridge is still in them. Of those it did not join now, it owns only the ones it
    /// owned already: another revision's segments may be what the bridge serves there.
    fn register(
        &mut self,
        m: &Manifest,
        named: Vec<String>,
        tracked: Vec<String>,
        bridged: Option<Vec<String>>,
    ) {
        let ih = |id: &str| m.addr.web_tracker_infohash(id);
        self.joins += 1;
        let at = self.joins;
        let mut bridged: Option<Vec<Joined>> = bridged.map(|ids| {
            ids.into_iter()
                .map(|id| Joined { h: ih(&id), id, at })
                .collect()
        });
        if let Some(i) = self.revisions.iter().position(|r| r.is(m)) {
            for before in self.revisions.remove(i).bridged.into_iter().flatten() {
                let b = bridged.get_or_insert_with(Vec::new);
                if !b.iter().any(|j| j.h == before.h) {
                    b.push(before);
                }
            }
        }
        self.revisions.push(Registered {
            a: m.a_tag(),
            manifest: m.clone(),
            named,
            tracked,
            bridged,
        });
    }

    /// Withdraw the revisions of `a` up to `cutoff`, and say what that leaves to do. One pass over
    /// the revisions finds, by swarm, whether a hash list left names it, and which revision joined
    /// it last on the bridge (of all: its owner; of those left: its heir); each swarm is then
    /// decided once.
    fn withdraw(&mut self, a: &str, cutoff: u64) -> Withdrawal {
        let c = self.withdrawn.entry(a.to_owned()).or_insert(cutoff);
        *c = (*c).max(cutoff);
        let cutoff = *c;
        self.remove(|r: &Registered| r.a == a && r.manifest.created_at <= cutoff)
    }

    /// Unregister the revisions `gone` names (withdrawn, or let go of), and say what that leaves
    /// to do, as [`Registry::withdraw`] does; with no date noted.
    fn remove(&mut self, gone: impl Fn(&Registered) -> bool) -> Withdrawal {
        let mut named_left: HashSet<&str> = HashSet::new();
        // By swarm, the latest join on the bridge and its revision (by place in the registry): of
        // every revision (the owner), and of those left (the heir).
        let mut owners: HashMap<&str, (u64, usize)> = HashMap::new();
        let mut heirs: HashMap<&str, (u64, usize)> = HashMap::new();
        for (i, r) in self.revisions.iter().enumerate() {
            let left = !gone(r);
            if left {
                named_left.extend(r.named.iter().map(String::as_str));
            }
            for j in r.bridged.iter().flatten() {
                latest(&mut owners, &j.h, j.at, i);
                if left {
                    latest(&mut heirs, &j.h, j.at, i);
                }
            }
        }
        let mut w = Withdrawal::default();
        let (mut refused, mut decided) = (HashSet::new(), HashSet::new());
        let mut kept: HashSet<String> = HashSet::new();
        // Each heir's place in `w.rejoin`, by its place in the registry.
        let mut rejoin_at: HashMap<usize, usize> = HashMap::new();
        for r in self.revisions.iter().filter(|r| gone(r)) {
            for h in &r.tracked {
                if named_left.contains(h.as_str()) {
                    kept.insert(h.clone());
                } else if refused.insert(h.as_str()) {
                    w.refuse.push(h.clone());
                }
            }
            for Joined { h, .. } in r.bridged.iter().flatten() {
                if !decided.insert(h.as_str()) {
                    continue;
                }
                // The bridge serves the swarm with the segments of the revision that joined it
                // last, the owner. An owner left, or one whose hash list is the heir's, stays.
                let Some(&(_, o)) = owners.get(h.as_str()) else {
                    continue;
                };
                let owner = &self.revisions[o];
                let heir = heirs.get(h.as_str()).map(|&(_, k)| k);
                if !gone(owner)
                    || heir.is_some_and(|k| self.revisions[k].manifest.root == owner.manifest.root)
                {
                    continue;
                }
                w.leave.push(h.clone());
                if let Some(k) = heir
                    && let Some(j) = self.revisions[k].bridges(h)
                {
                    let swarm = (j.id.clone(), h.clone());
                    match rejoin_at.get(&k) {
                        Some(&x) => w.rejoin[x].swarms.push(swarm),
                        None => {
                            rejoin_at.insert(k, w.rejoin.len());
                            w.rejoin.push(Heir {
                                manifest: self.revisions[k].manifest.clone(),
                                swarms: vec![swarm],
                            });
                        }
                    }
                }
            }
        }
        self.revisions.retain(|r| !gone(r));
        // A swarm kept open for the lists left that name it is held for them now: it goes with
        // the last of them (NFX-10 §1), and serves them.
        for r in &mut self.revisions {
            let before = r.tracked.len();
            for h in &r.named {
                if kept.contains(h) && !r.tracked.contains(h) {
                    r.tracked.push(h.clone());
                }
            }
            if r.tracked.len() > before {
                w.kept_for.push(r.manifest.clone());
            }
        }
        w
    }

    /// The bridge left these swarms with no revision's segments: none of them joined them.
    fn unbridge(&mut self, hashes: &[String]) {
        for r in &mut self.revisions {
            if let Some(b) = &mut r.bridged {
                b.retain(|j| !hashes.contains(&j.h));
            }
        }
    }
}

/// Keep in `by` the latest join of swarm `h`: at `at`, by the revision at place `i`.
fn latest<'a>(by: &mut HashMap<&'a str, (u64, usize)>, h: &'a str, at: u64, i: usize) {
    let e = by.entry(h).or_insert((at, i));
    if at > e.0 {
        *e = (at, i);
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use nfx_node::store::FsStore;
    use nfx_proto::hashlist::{FileEntry, Rendition, Role};
    use nfx_proto::manifest::License;
    use nfx_proto::namespace::VideoAddr;

    use super::*;

    const VIDEO: &str = "nfx:testnet:1:web-swarms";

    fn creator(c: char) -> String {
        c.to_string().repeat(64)
    }

    fn ih(id: &str) -> String {
        VideoAddr::parse(VIDEO).unwrap().web_tracker_infohash(id)
    }

    fn store(name: &str) -> (std::path::PathBuf, Arc<FsStore>) {
        let dir = std::env::temp_dir().join(format!("nutflixd-web-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        (dir.clone(), Arc::new(FsStore::open(&dir).unwrap()))
    }

    /// A test's own directory, removed when it is dropped: at the end of the test, or as a
    /// failing one unwinds.
    struct Scratch(std::path::PathBuf);

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// [`store`] in a [`Scratch`] directory.
    fn scratch_store(name: &str) -> (Scratch, Arc<FsStore>) {
        let (dir, store) = store(name);
        (Scratch(dir), store)
    }

    /// `author`'s revision dated `at` of a video in renditions `ids`, its hash list and every
    /// playlist in `store`: segments that `salt` makes its own, a different hash list.
    pub(crate) fn revision(
        store: &FsStore,
        author: &str,
        at: u64,
        ids: &[&str],
        salt: &str,
    ) -> (Manifest, HashList) {
        let entry = |name: String, role: Role, bytes: &[u8]| FileEntry {
            name,
            role,
            sha256: hex::encode(nfx_proto::sha256(bytes)),
            size: bytes.len() as u64,
            dur_ms: None,
        };
        let mut files = Vec::new();
        let mut renditions = Vec::new();
        for id in ids {
            let seg = format!("{salt} {id} segment");
            let text = format!(
                "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:2.000,\n{}.m4s\n#EXT-X-ENDLIST\n",
                hex::encode(nfx_proto::sha256(seg.as_bytes()))
            );
            store.put(text.as_bytes()).unwrap();
            files.push(entry(format!("{id}.m3u8"), Role::Playlist, text.as_bytes()));
            files.push(entry(
                format!("{id}-seg0.m4s"),
                Role::Segment,
                seg.as_bytes(),
            ));
            renditions.push(Rendition {
                id: (*id).into(),
                playlist: format!("{id}.m3u8"),
                bandwidth: 1_000_000,
                codecs: None,
                resolution: None,
            });
        }
        let list = HashList {
            v: 1,
            video: VIDEO.into(),
            files,
            renditions,
        };
        let bytes = list.render();
        store.put(&bytes).unwrap();
        let manifest = Manifest {
            author: author.into(),
            created_at: at,
            addr: VideoAddr::parse(VIDEO).unwrap(),
            title: "web swarms".into(),
            published_at: at,
            root: nfx_proto::sha256(&bytes),
            segs: list.files.len() as u64,
            duration: None,
            thumb: None,
            price_hint: None,
            license: License::Open,
            hashtags: vec![],
            alt: None,
            description: String::new(),
        };
        (manifest, list)
    }

    /// Every rendition's swarm on the tracker.
    fn all_tracked(m: &Manifest, list: &HashList) -> Vec<String> {
        let ih = |id: &str| m.addr.web_tracker_infohash(id);
        list.renditions.iter().map(|r| ih(&r.id)).collect()
    }

    /// Admitted with every rendition's swarm on the tracker and the bridge in each.
    fn register(r: &mut Registry, m: &Manifest, list: &HashList) {
        let ids = list.renditions.iter().map(|r| r.id.clone()).collect();
        r.register(m, all_tracked(m, list), all_tracked(m, list), Some(ids));
    }

    /// A@100 holds 720p and 360p, and B@200 720p and 1080p: 720p's swarm is theirs to share,
    /// 360p's A's own, 1080p's B's. A deletion at 150 withdraws A: its own swarm goes, and the
    /// shared one and B's stay. One at 250 withdraws B too. Neither is admitted again, and a
    /// later revision is.
    #[test]
    fn a_deletion_withdraws_the_swarms_no_revision_left_registered() {
        let (dir, store) = store("reach");
        let (a, la) = revision(&store, &creator('a'), 100, &["720p", "360p"], "a");
        let (b, lb) = revision(&store, &creator('a'), 200, &["720p", "1080p"], "b");
        let addr = a.a_tag();
        let mut r = Registry::default();
        register(&mut r, &a, &la);
        register(&mut r, &b, &lb);

        let w = r.withdraw(&addr, 150);
        let own_a = vec![ih("360p")];
        assert_eq!(
            w,
            Withdrawal {
                refuse: own_a.clone(),
                leave: own_a,
                rejoin: vec![],
                kept_for: vec![],
            },
            "B joined the shared swarm last: its segments are served there already"
        );
        assert!(!r.admits(&a));
        assert!(
            !r.admits(&Manifest {
                created_at: 150,
                ..a.clone()
            }),
            "a revision dated at the deletion is withdrawn by it"
        );
        assert!(r.admits(&b));
        assert_eq!(r.revisions.len(), 1);
        assert!(r.revisions[0].is(&b));

        let w = r.withdraw(&addr, 250);
        let b_all = vec![ih("720p"), ih("1080p")];
        assert_eq!(
            w,
            Withdrawal {
                refuse: b_all.clone(),
                leave: b_all,
                rejoin: vec![],
                kept_for: vec![],
            }
        );
        assert!(r.revisions.is_empty());
        assert!(!r.admits(&b));
        assert!(r.admits(&Manifest {
            created_at: 300,
            ..b.clone()
        }));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Letting go of a revision unregisters it as a deletion would, but notes nothing: the other
    /// revision keeps the swarm they shared and its own, and the one let go of is admitted again.
    /// With no root named, every revision of the address goes.
    #[test]
    fn a_revision_let_go_of_goes_alone_and_may_come_back() {
        let (_dir, store) = scratch_store("release");
        let (a, la) = revision(&store, &creator('a'), 100, &["720p", "360p"], "a");
        let (b, lb) = revision(&store, &creator('a'), 200, &["720p", "1080p"], "b");
        let addr = a.a_tag();
        let mut r = Registry::default();
        register(&mut r, &a, &la);
        register(&mut r, &b, &lb);

        let root_a = a.root_hex();
        let w = r.remove(|x| x.a == addr && x.manifest.root_hex() == root_a);
        let own_a = vec![ih("360p")];
        assert_eq!(
            w,
            Withdrawal {
                refuse: own_a.clone(),
                leave: own_a,
                rejoin: vec![],
                kept_for: vec![],
            }
        );
        assert!(r.withdrawn.is_empty(), "no date noted");
        assert!(r.admits(&a), "A may be admitted again");
        assert_eq!(r.revisions.len(), 1);
        assert!(r.revisions[0].is(&b));

        register(&mut r, &a, &la);
        let w = r.remove(|x| x.a == addr);
        assert!(r.revisions.is_empty() && r.withdrawn.is_empty());
        let mut refused = w.refuse.clone();
        refused.sort();
        let mut all = vec![ih("720p"), ih("360p"), ih("1080p")];
        all.sort();
        assert_eq!(refused, all);
    }

    /// The same two revisions, A admitted last (a watch resolved it before B was published): the
    /// bridge serves the shared swarm with A's segments. The deletion at 150 makes it leave that
    /// swarm and join it again with B's, and the tracker keeps it. With one hash list for both (a
    /// revision that changed only the manifest), every swarm stays as it is.
    #[test]
    fn a_shared_swarm_a_withdrawn_revision_served_goes_to_the_one_left() {
        let (dir, store) = store("heir");
        let (a, la) = revision(&store, &creator('a'), 100, &["720p", "360p"], "a");
        let (b, lb) = revision(&store, &creator('a'), 200, &["720p", "1080p"], "b");
        let mut r = Registry::default();
        register(&mut r, &b, &lb);
        register(&mut r, &a, &la);
        let w = r.withdraw(&a.a_tag(), 150);
        assert_eq!(
            w,
            Withdrawal {
                refuse: vec![ih("360p")],
                leave: vec![ih("720p"), ih("360p")],
                rejoin: vec![Heir {
                    manifest: b.clone(),
                    swarms: vec![("720p".into(), ih("720p"))],
                }],
                kept_for: vec![],
            }
        );

        let same = Manifest {
            created_at: 200,
            ..a.clone()
        };
        let mut r = Registry::default();
        register(&mut r, &same, &la);
        register(&mut r, &a, &la);
        assert_eq!(r.withdraw(&a.a_tag(), 150), Withdrawal::default());
        assert_eq!(r.revisions.len(), 1);
        assert!(r.revisions[0].is(&same));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A deletion seen before a revision is admitted: one it covers (a watch resolved it before
    /// the deletion) is refused, and one published after it is admitted. A deletion with an
    /// earlier date seen later changes nothing. Another creator's video of the same video-id
    /// shares its swarms and is never withdrawn by this creator's deletion.
    #[test]
    fn a_withdrawn_revision_is_not_admitted_again_and_another_creators_stays() {
        let (dir, store) = store("order");
        let (a, la) = revision(&store, &creator('a'), 100, &["720p", "360p"], "a");
        let (b, lb) = revision(&store, &creator('a'), 200, &["720p", "1080p"], "b");
        let (c, lc) = revision(&store, &creator('c'), 50, &["720p"], "c");
        let addr = a.a_tag();
        let mut r = Registry::default();
        assert_eq!(r.withdraw(&addr, 150), Withdrawal::default());
        assert!(!r.admits(&a));
        assert!(r.admits(&b));
        register(&mut r, &b, &lb);
        assert_eq!(r.withdraw(&addr, 120), Withdrawal::default());
        assert_eq!(r.withdrawn[&addr], 150);
        assert!(r.revisions[0].is(&b));

        // C, another creator's, admitted first; B last.
        let mut r = Registry::default();
        register(&mut r, &c, &lc);
        register(&mut r, &a, &la);
        register(&mut r, &b, &lb);
        let w = r.withdraw(&addr, 250);
        assert_eq!(w.refuse, [ih("360p"), ih("1080p")], "C keeps 720p's swarm");
        assert_eq!(w.leave, [ih("720p"), ih("360p"), ih("1080p")]);
        assert_eq!(
            w.rejoin,
            [Heir {
                manifest: c.clone(),
                swarms: vec![("720p".into(), ih("720p"))],
            }]
        );
        assert!(r.admits(&c));
        assert_eq!(r.revisions.len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Two creators' videos of one video-id share 720p's swarm (NFX-10 §2): A is admitted, then
    /// C, so the bridge serves C's segments there. A admitted again, with the bridge joining no
    /// swarm for it (its playlist unreadable then, or the bridge refusing), is still in that swarm
    /// but owns it no more than before: C's deletion leaves it and joins it again with A's
    /// segments. A admitted again with the bridge joining 720p owns it: C's deletion touches
    /// nothing.
    #[test]
    fn a_repeat_the_bridge_did_not_join_takes_over_no_swarm() {
        let (dir, store) = store("repeat");
        let (a, la) = revision(&store, &creator('a'), 100, &["720p"], "a");
        let (c, lc) = revision(&store, &creator('c'), 100, &["720p"], "c");
        for joined in [Some(vec![]), None] {
            let mut r = Registry::default();
            register(&mut r, &a, &la);
            register(&mut r, &c, &lc);
            r.register(
                &a,
                all_tracked(&a, &la),
                all_tracked(&a, &la),
                joined.clone(),
            );
            assert!(r.revisions.last().unwrap().is(&a), "A admitted last");
            assert_eq!(
                r.withdraw(&c.a_tag(), 100),
                Withdrawal {
                    refuse: vec![],
                    leave: vec![ih("720p")],
                    rejoin: vec![Heir {
                        manifest: a.clone(),
                        swarms: vec![("720p".into(), ih("720p"))],
                    }],
                    kept_for: vec![],
                },
                "{joined:?}: C's segments are what the bridge serves there"
            );
        }
        let mut r = Registry::default();
        register(&mut r, &a, &la);
        register(&mut r, &c, &lc);
        register(&mut r, &a, &la);
        assert_eq!(
            r.withdraw(&c.a_tag(), 100),
            Withdrawal::default(),
            "A's segments are what the bridge serves there"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    async fn until(what: &str, ok: impl Fn() -> bool) {
        tokio::time::timeout(Duration::from_secs(10), async {
            while !ok() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("never: {what}"));
    }

    /// The renditions among `ids` whose swarms the bridge is in now, as it says itself: what it
    /// did, seen apart from the tracker (whose withdrawal drops its peers too).
    async fn bridge_in(bridge: &Bridge, ids: &[&str]) -> Vec<String> {
        let swarms = bridge.swarms().await.unwrap();
        ids.iter()
            .filter(|id| swarms.contains(&ih(id)))
            .map(|id| (*id).to_owned())
            .collect()
    }

    /// The same with a real tracker and bridge: a swarm is open while the tracker admits it and
    /// the bridge is in it, and the bridge is seen leaving each swarm apart from the tracker. B is
    /// admitted first, then A; a deletion at 150, then one at 250.
    #[tokio::test]
    async fn the_tracker_and_the_bridge_follow_the_deletions_by_revision() {
        let (dir, store) = store("io");
        let (a, la) = revision(&store, &creator('a'), 100, &["720p", "360p"], "a");
        let (b, lb) = revision(&store, &creator('a'), 200, &["720p", "1080p"], "b");
        let addr = a.a_tag();
        let tracker = Arc::new(Tracker::new());
        let bridge = Bridge::start(&tracker, store.clone(), "127.0.0.1:0".parse().unwrap())
            .await
            .unwrap();
        let web = WebSwarms::default();
        let open = |id: &str| tracker.admits(&ih(id)) && tracker.peers(&ih(id)) == 1;
        let closed = |id: &str| !tracker.admits(&ih(id)) && tracker.peers(&ih(id)) == 0;

        web.admit(&tracker, Some(&bridge), &*store, &b, &lb, None)
            .await;
        web.admit(&tracker, Some(&bridge), &*store, &a, &la, None)
            .await;
        until("all three open", || {
            ["720p", "360p", "1080p"].iter().all(|id| open(id))
        })
        .await;
        let all = ["720p", "360p", "1080p"];
        assert_eq!(bridge_in(&bridge, &all).await, all);
        assert!(web.serves(&addr));
        assert_eq!(web.bridged(&a), Some(vec!["720p".into(), "360p".into()]));

        web.withdraw(&tracker, Some(&bridge), &*store, &addr, 150)
            .await;
        assert!(!tracker.admits(&ih("360p")));
        assert!(tracker.admits(&ih("720p")) && tracker.admits(&ih("1080p")));
        assert_eq!(web.bridged(&a), None);
        assert_eq!(
            web.bridged(&b),
            Some(vec!["720p".into(), "1080p".into()]),
            "the bridge serves 720p's swarm with B's segments now, in place"
        );
        until("360p closed, B's open", || {
            closed("360p") && open("720p") && open("1080p")
        })
        .await;
        assert_eq!(
            bridge_in(&bridge, &all).await,
            ["720p", "1080p"],
            "it left 360p"
        );

        // A again, resolved before the deletion and admitted after it: refused.
        let admitted = web
            .admit(&tracker, Some(&bridge), &*store, &a, &la, None)
            .await;
        assert!(!admitted, "withdrawn already");
        assert!(!tracker.admits(&ih("360p")));
        assert_eq!(web.bridged(&a), None);
        assert_eq!(bridge_in(&bridge, &all).await, ["720p", "1080p"]);

        web.withdraw(&tracker, Some(&bridge), &*store, &addr, 250)
            .await;
        until("all closed", || {
            ["720p", "360p", "1080p"].iter().all(|id| closed(id))
        })
        .await;
        assert!(
            bridge_in(&bridge, &all).await.is_empty(),
            "it left them all"
        );
        assert!(!web.serves(&addr));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The same with a real tracker and bridge: A, then C, in 720p's swarm. A's playlist gone
    /// from the store, A admitted again: the bridge joins nothing for it, and still serves C's
    /// segments there. C's deletion makes the bridge leave the swarm, and A's segments cannot be
    /// joined again (no playlist), so it stays left: C's are no longer served. The tracker still
    /// admits the swarm, which A's hash list names.
    #[tokio::test]
    async fn a_withdrawn_revision_s_segments_are_not_left_after_a_repeat_the_bridge_skipped() {
        let (dir, store) = store("repeat-io");
        let (a, la) = revision(&store, &creator('a'), 100, &["720p"], "a");
        let (c, lc) = revision(&store, &creator('c'), 100, &["720p"], "c");
        let tracker = Arc::new(Tracker::new());
        let bridge = Bridge::start(&tracker, store.clone(), "127.0.0.1:0".parse().unwrap())
            .await
            .unwrap();
        let web = WebSwarms::default();
        let h = ih("720p");
        web.admit(&tracker, Some(&bridge), &*store, &a, &la, None)
            .await;
        web.admit(&tracker, Some(&bridge), &*store, &c, &lc, None)
            .await;
        until("720p open", || tracker.admits(&h) && tracker.peers(&h) == 1).await;
        let playlist = &la.files.iter().find(|f| f.name == "720p.m3u8").unwrap();
        store.remove(&playlist.sha256).unwrap();
        web.admit(&tracker, Some(&bridge), &*store, &a, &la, None)
            .await;
        assert_eq!(web.bridged(&a), Some(vec!["720p".into()]), "still in it");

        web.withdraw(&tracker, Some(&bridge), &*store, &c.a_tag(), 100)
            .await;
        until("the bridge left 720p", || tracker.peers(&h) == 0).await;
        assert!(
            bridge_in(&bridge, &["720p"]).await.is_empty(),
            "as it says itself"
        );
        assert!(tracker.admits(&h), "A's hash list names it");
        assert_eq!(web.bridged(&a), None, "the bridge is in no swarm for A");
        assert!(web.serves(&a.a_tag()) && !web.serves(&c.a_tag()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A revision is served while the tracker holds a swarm its admission admitted, or the bridge
    /// is in one for it. Registered with neither, it stays registered (the bridge's ownership and
    /// withdrawal need it) and serves nothing.
    #[test]
    fn a_revision_is_served_while_the_tracker_or_the_bridge_holds_a_swarm_for_it() {
        let (dir, store) = store("serves");
        let (a, la) = revision(&store, &creator('a'), 100, &["720p"], "a");
        let addr = a.a_tag();
        let web = WebSwarms::default();
        let named = || all_tracked(&a, &la);
        web.registry().register(&a, named(), vec![], None);
        assert!(!web.serves(&addr), "no swarm on the tracker, no bridge");
        assert_eq!(web.registry().revisions.len(), 1, "still registered");
        web.registry().register(&a, named(), vec![], Some(vec![]));
        assert!(!web.serves(&addr), "a bridge that joined nothing");
        web.registry()
            .register(&a, named(), vec![], Some(vec!["720p".into()]));
        assert!(web.serves(&addr), "the bridge is in 720p's swarm");
        let w = web.registry().withdraw(&addr, 100);
        assert_eq!((w.refuse, w.leave), (vec![], vec![ih("720p")]));
        assert!(!web.serves(&addr));
        web.registry().register(
            &Manifest {
                created_at: 200,
                ..a.clone()
            },
            named(),
            all_tracked(&a, &la),
            None,
        );
        assert!(web.serves(&addr), "720p's swarm on the tracker");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A tracker with no room left admits none of A's swarms: with no bridge, A is not served, and
    /// a watch's deletion check has nothing to keep checking. With room for one, B's first swarm
    /// (720p, which A's hash list names too) is admitted and its second refused: B is served, by
    /// that swarm alone. B's withdrawal leaves 720p open, as A's hash list still names it
    /// (NFX-10 §1): it is held for A from then on, so A is served, and A's withdrawal takes it off
    /// the tracker.
    #[tokio::test]
    async fn a_revision_a_full_tracker_admitted_nothing_of_is_not_served() {
        let (dir, store) = store("full");
        let (a, la) = revision(&store, &creator('a'), 100, &["720p", "360p"], "a");
        let (b, lb) = revision(&store, &creator('b'), 200, &["720p", "1080p"], "b");
        let tracker = Tracker::new();
        let filler = HashList {
            v: 1,
            video: "nfx:testnet:1:filler-video".into(),
            files: vec![],
            renditions: (0..nfx_node::tracker::MAX_ADMITTED)
                .map(|i| Rendition {
                    id: format!("r{i}"),
                    playlist: format!("r{i}.m3u8"),
                    bandwidth: 1,
                    codecs: None,
                    resolution: None,
                })
                .collect(),
        };
        tracker.admit(&filler).unwrap();
        let web = WebSwarms::default();

        web.admit(&tracker, None, &*store, &a, &la, None).await;
        assert!(!tracker.admits(&ih("720p")) && !tracker.admits(&ih("360p")));
        assert!(!web.serves(&a.a_tag()), "nothing of A admitted, no bridge");
        assert!(web.registry().revisions.iter().any(|r| r.is(&a)));

        let first = VideoAddr::parse("nfx:testnet:1:filler-video")
            .unwrap()
            .web_tracker_infohash("r0");
        tracker.withdraw(&[first]);
        web.admit(&tracker, None, &*store, &b, &lb, None).await;
        assert!(tracker.admits(&ih("720p")) && !tracker.admits(&ih("1080p")));
        assert!(web.serves(&b.a_tag()), "720p's swarm, admitted for B");
        assert!(!web.serves(&a.a_tag()), "not by A's admission");

        let kept_for = web.withdraw(&tracker, None, &*store, &b.a_tag(), 200).await;
        assert!(tracker.admits(&ih("720p")), "A's hash list still names it");
        assert!(!web.serves(&b.a_tag()));
        assert!(web.serves(&a.a_tag()), "720p's swarm, held for A now");
        assert_eq!(
            kept_for,
            std::slice::from_ref(&a),
            "A's deletions want checking"
        );

        let kept_for = web.withdraw(&tracker, None, &*store, &a.a_tag(), 100).await;
        assert!(
            !tracker.admits(&ih("720p")),
            "withdrawn with A, the last that names it"
        );
        assert!(!web.serves(&a.a_tag()) && kept_for.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
