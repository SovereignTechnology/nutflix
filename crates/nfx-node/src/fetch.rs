//! Fetching a video over iroh and re-anchoring every file to sha256 (NFX-05 §4, NFX-06 §2).
//!
//! iroh verifies BLAKE3 on the wire, which proves only that the bytes match the seeder's
//! own collection. The signed anchor is the hash list's sha256, so every member is checked
//! against it, by position, before it reaches the store.
//!
//! A lying beacon can waste time, not bytes (NFX-06 §2). Nothing is downloaded whole on
//! the seeder's say-so: the collection's HashSeq is fetched alone, capped at 32 bytes per
//! member the manifest or playlist allows, and each member is then fetched on its own,
//! capped at the size the verified hash list gives it. A member is stored as soon as it
//! verifies, so memory holds one file at a time.
//!
//! A transfer's deadline grows with its work, so a long video fetches over a slow relay, and
//! a member already in the store is not fetched again, so a failed transfer's retry resumes.

use std::collections::BTreeSet;
use std::time::Duration;

use bytes::Bytes;
use iroh::endpoint::Connection;
use iroh_blobs::api::proto::BlobStatus;
use iroh_blobs::hashseq::HashSeq;
use iroh_blobs::protocol::{ChunkRanges, ChunkRangesExt as _, GetRequest};
use iroh_blobs::ticket::BlobTicket;
use iroh_blobs::{BlobFormat, Hash, HashAndFormat};
use nfx_proto::hashlist::{FileEntry, FileIndex, HashList, Role};
use nfx_proto::manifest::Manifest;
use nfx_proto::namespace::VideoAddr;
use nfx_proto::sha256;

use crate::node::Node;
use crate::store::ContentStore;
use crate::video::{members_among, meta_members};
use crate::{NodeError, Result};

/// A transfer's deadline before the hash list is known: connecting, the meta collection's
/// HashSeq and the hash list (at most [`MAX_HASH_LIST_BYTES`]). The deadline then grows by
/// [`FETCH_PER_FILE`] and [`FETCH_FLOOR_RATE`] for each file it fetches ([`Node::fetch`]).
pub const FETCH_TIMEOUT: Duration = Duration::from_secs(120);
/// Added to a transfer's deadline for each file, once the hash list names it.
pub const FETCH_PER_FILE: Duration = Duration::from_secs(1);
/// Added to a transfer's deadline for each file's size at this rate, in bytes per second: a
/// quarter of the 4 MiB/s an iroh relay commonly allows one client.
pub const FETCH_FLOOR_RATE: u64 = 1 << 20;
/// Upper bound for one blob: a seeder that accepts and then stalls costs this, not more. It
/// also caps what one file adds to a transfer's deadline.
pub const MEMBER_TIMEOUT: Duration = Duration::from_secs(30);
/// Largest hash list accepted before its sha256 is known (it names ~10^5 files).
pub const MAX_HASH_LIST_BYTES: u64 = 16 * 1024 * 1024;
/// BLAKE3 chunk size in iroh-blobs.
const CHUNK: u64 = 1024;

/// What bounds one transfer: [`Node::fetch`] uses the constants above; tests scale them down.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Limits {
    pub(crate) base: Duration,
    pub(crate) per_file: Duration,
    pub(crate) floor_rate: u64,
    pub(crate) member: Duration,
    /// A pause before each blob is requested, standing in for a slow link (tests only; zero
    /// otherwise). It counts against the deadline like any other wait.
    pub(crate) pace: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            base: FETCH_TIMEOUT,
            per_file: FETCH_PER_FILE,
            floor_rate: FETCH_FLOOR_RATE,
            member: MEMBER_TIMEOUT,
            pace: Duration::ZERO,
        }
    }
}

/// One transfer's deadline, which grows as the hash list names the files to fetch.
struct Deadline {
    at: tokio::time::Instant,
    limits: Limits,
}

impl Deadline {
    fn start(limits: Limits) -> Self {
        Self {
            at: tokio::time::Instant::now() + limits.base,
            limits,
        }
    }

    /// Room for one more file of `size` bytes: [`Limits::per_file`] plus its size at
    /// [`Limits::floor_rate`], never more than one blob may take ([`Limits::member`]).
    fn add_file(&mut self, size: u64) {
        let millis = size.saturating_mul(1000) / self.limits.floor_rate.max(1);
        let room = self
            .limits
            .per_file
            .saturating_add(Duration::from_millis(millis))
            .min(self.limits.member);
        self.at = self.at.checked_add(room).unwrap_or(self.at);
    }

    /// The time left, or the transfer's error once there is none.
    fn left(&self) -> Result<Duration> {
        let left = self
            .at
            .saturating_duration_since(tokio::time::Instant::now());
        if left.is_zero() {
            return Err(timed_out());
        }
        Ok(left)
    }
}

fn timed_out() -> NodeError {
    NodeError::Transport("collection transfer timed out".into())
}

/// What a manifest tells a fetcher (NFX-02): the anchor, the address and the file count.
#[derive(Debug, Clone)]
pub struct Anchor<'a> {
    pub root: &'a str,
    pub video: &'a VideoAddr,
    pub segs: u64,
}

impl Node {
    /// Fetch the `meta` collection and the named renditions into `dest`. Returns the
    /// verified hash list. On a sha256 mismatch the peer is reported as
    /// [`NodeError::Poisoned`] and should be discarded; nothing unverified is stored. A video
    /// that breaks NFX-05, whoever serves it, is [`NodeError::Refused`].
    ///
    /// Files already in `dest` (each verified when it was stored) are not fetched again, so
    /// a retry after a failure goes on where the failed transfer stopped. One that came with
    /// another video is checked for the role it has in this one.
    ///
    /// The transfer has [`FETCH_TIMEOUT`] to connect and fetch the hash list. Then each file
    /// it fetches adds [`FETCH_PER_FILE`] plus its listed size at [`FETCH_FLOOR_RATE`] to the
    /// deadline, at most [`MEMBER_TIMEOUT`] a file, as the hash list and playlists name them.
    /// Worst case, a transfer of N files totalling B bytes is cut off 120 s + N × 1 s +
    /// B / 1 MiB/s after it began, and never later than 120 s + N × 30 s. For a video of 963
    /// files and 652 MiB that is about 29 minutes; the transfer needs about 163 s at an iroh
    /// relay's 4 MiB/s. Each blob must also arrive within [`MEMBER_TIMEOUT`]: a seeder that
    /// stalls is dropped after 30 s, and one that trickles at the deadline.
    pub async fn fetch(
        &self,
        anchor: &Anchor<'_>,
        meta: &BlobTicket,
        renditions: &[(String, BlobTicket)],
        dest: &dyn ContentStore,
    ) -> Result<HashList> {
        self.fetch_limited(anchor, meta, renditions, dest, Limits::default())
            .await
    }

    pub(crate) async fn fetch_limited(
        &self,
        anchor: &Anchor<'_>,
        meta: &BlobTicket,
        renditions: &[(String, BlobTicket)],
        dest: &dyn ContentStore,
        limits: Limits,
    ) -> Result<HashList> {
        let mut deadline = Deadline::start(limits);
        let conn = tokio::time::timeout(deadline.left()?, self.connect_ticket(meta))
            .await
            .map_err(|_| timed_out())??;
        // The meta collection has at most one member per file, plus the hash list.
        let members = self
            .fetch_seq(
                &conn,
                meta.hash(),
                anchor.segs.saturating_add(1),
                false,
                &deadline,
                anchor.root,
            )
            .await?;
        let first = *members
            .first()
            .ok_or_else(|| NodeError::Collection("empty meta collection".into()))?;
        let list_bytes = match stored(dest, anchor.root) {
            Some(bytes) => Bytes::from(bytes),
            None => {
                self.fetch_member(&conn, first, MAX_HASH_LIST_BYTES, &deadline, anchor.root)
                    .await?
            }
        };
        check_sha(&list_bytes, anchor.root, "hash list")?;
        let mut root = [0u8; 32];
        hex::decode_to_slice(anchor.root, &mut root)
            .map_err(|_| NodeError::Collection("root is not hex".into()))?;
        let list = HashList::verify(&list_bytes, &root, anchor.video, anchor.segs)
            .map_err(NodeError::refused)?;
        let files = list.file_index();

        let expected = meta_members(anchor.root, &list);
        if members.len() != expected.len() {
            return Err(NodeError::Collection(format!(
                "meta has {} members, hash list implies {}",
                members.len(),
                expected.len()
            )));
        }
        dest.put_verified(anchor.root, &list_bytes)?;
        for sha in expected.iter().skip(1) {
            deadline.add_file(listed(&files, sha)?.size);
        }
        let mut held = Held::new(dest, &files);
        for (i, (hash, sha)) in members.iter().zip(&expected).enumerate().skip(1) {
            let entry = listed(&files, sha)?;
            if held.has(entry)? {
                continue;
            }
            let bytes = self
                .fetch_member(&conn, *hash, entry.size, &deadline, anchor.root)
                .await?;
            check_sha(&bytes, sha, &format!("meta member {i}"))?;
            held.put(entry, &bytes)?;
        }

        for (id, ticket) in renditions {
            let rendition = list
                .renditions
                .iter()
                .find(|r| &r.id == id)
                .ok_or_else(|| NodeError::Collection(format!("no rendition {id:?}")))?;
            let playlist = list
                .files
                .iter()
                .find(|f| f.name == rendition.playlist)
                .ok_or_else(|| NodeError::Collection(format!("no playlist for {id}")))?;
            let expected = members_among(&files, &dest.get(&playlist.sha256)?)?;
            let mut whole = true;
            for sha in &expected {
                whole &= held.has(listed(&files, sha)?)?;
            }
            if whole {
                continue;
            }
            let conn = if ticket.addr().id == meta.addr().id {
                conn.clone()
            } else {
                tokio::time::timeout(deadline.left()?, self.connect_ticket(ticket))
                    .await
                    .map_err(|_| timed_out())??
            };
            for sha in &expected {
                deadline.add_file(listed(&files, sha)?.size);
            }
            let count = u64::try_from(expected.len()).map_err(NodeError::transport)?;
            let members = self
                .fetch_seq(&conn, ticket.hash(), count, true, &deadline, anchor.root)
                .await?;
            for (i, (hash, sha)) in members.iter().zip(&expected).enumerate() {
                let entry = listed(&files, sha)?;
                if held.has(entry)? {
                    continue;
                }
                let bytes = self
                    .fetch_member(&conn, *hash, entry.size, &deadline, anchor.root)
                    .await?;
                check_sha(&bytes, sha, &format!("{id} member {i}"))?;
                held.put(entry, &bytes)?;
            }
        }
        Ok(list)
    }

    async fn connect_ticket(&self, ticket: &BlobTicket) -> Result<Connection> {
        if ticket.format() != BlobFormat::HashSeq {
            return Err(NodeError::Collection(
                "ticket is not for a collection".into(),
            ));
        }
        self.dial(ticket.addr(), iroh_blobs::ALPN).await
    }

    /// The members of a HashSeq, fetched alone and capped at `max_members` entries; with
    /// `exact`, the count must equal `max_members`.
    async fn fetch_seq(
        &self,
        conn: &Connection,
        hash: Hash,
        max_members: u64,
        exact: bool,
        deadline: &Deadline,
        root: &str,
    ) -> Result<Vec<Hash>> {
        let bytes = self
            .fetch_member(conn, hash, max_members.saturating_mul(32), deadline, root)
            .await?;
        let seq = HashSeq::try_from(bytes).map_err(NodeError::transport)?;
        let members: Vec<Hash> = seq.iter().collect();
        if exact && u64::try_from(members.len()).ok() != Some(max_members) {
            return Err(NodeError::Collection(format!(
                "collection has {} members, expected {max_members}",
                members.len()
            )));
        }
        Ok(members)
    }

    /// One blob, downloading at most `cap` bytes of it: a blob larger than its hash-list
    /// size stays incomplete and is refused. A temp tag keeps it from garbage collection
    /// until it has been read; after that it is untagged and collected. It must arrive
    /// within the member limit and before the transfer's deadline, whichever is sooner.
    /// The payload bytes read are counted against `conn`'s seeder for the video `root`
    /// ([`Node::transfers`], nfx #99).
    async fn fetch_member(
        &self,
        conn: &Connection,
        hash: Hash,
        cap: u64,
        deadline: &Deadline,
        root: &str,
    ) -> Result<Bytes> {
        let _hold = self
            .blobs()
            .tags()
            .temp_tag(HashAndFormat::raw(hash))
            .await
            .map_err(NodeError::transport)?;
        let complete = |s: &BlobStatus| matches!(s, BlobStatus::Complete { size } if *size <= cap);
        let status = self
            .blobs()
            .status(hash)
            .await
            .map_err(NodeError::transport)?;
        if !complete(&status) {
            if !deadline.limits.pace.is_zero() {
                tokio::time::sleep(deadline.limits.pace).await;
            }
            let left = deadline.left()?;
            let wait = deadline.limits.member.min(left);
            let chunks = cap.div_ceil(CHUNK).max(1);
            let request = GetRequest::blob_ranges(hash, ChunkRanges::chunks(..chunks));
            let got = tokio::time::timeout(
                wait,
                self.blobs().remote().execute_get(conn.clone(), request),
            )
            .await
            .map_err(|_| {
                if wait < deadline.limits.member {
                    timed_out()
                } else {
                    NodeError::Transport(format!("blob {hash} stalled"))
                }
            })?
            .map_err(NodeError::transport)?;
            self.transfers().record(root, conn, got.payload_bytes_read);
        }
        let status = self
            .blobs()
            .status(hash)
            .await
            .map_err(NodeError::transport)?;
        if !complete(&status) {
            return Err(NodeError::Collection(format!(
                "blob {hash} is larger than the {cap} bytes the hash list allows, or incomplete"
            )));
        }
        self.blobs()
            .get_bytes(hash)
            .await
            .map_err(NodeError::transport)
    }
}

/// Whether `store` has the whole meta collection of `manifest`'s video: its hash list, and every
/// file that is no init or segment. What is there is checked as a fetch checks it, for it may have
/// come with another video. An error is the video's own fault.
pub fn holds_meta(store: &dyn ContentStore, manifest: &Manifest) -> Result<bool> {
    let Some(bytes) = stored(store, &manifest.root_hex()) else {
        return Ok(false);
    };
    let list = HashList::verify_for(&bytes, manifest).map_err(NodeError::refused)?;
    let files = list.file_index();
    let mut held = Held::new(store, &files);
    for entry in &list.files {
        if !matches!(entry.role, Role::Init | Role::Segment) && !held.has(entry)? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Which files of a video a store holds. Each is looked at once, however often the hash list or a
/// playlist names it: whoever wrote them chose how often, and a look may read the whole file.
struct Held<'a> {
    store: &'a dyn ContentStore,
    files: &'a FileIndex<'a>,
    /// The sha256 values of those found held, or stored here since.
    known: BTreeSet<&'a str>,
}

impl<'a> Held<'a> {
    fn new(store: &'a dyn ContentStore, files: &'a FileIndex<'a>) -> Self {
        Self {
            store,
            files,
            known: BTreeSet::new(),
        }
    }

    /// Whether the store holds the file of `entry`, which is then not fetched again. One found
    /// before is not read again, but it must still be there: another task may have removed it.
    fn has(&mut self, entry: &'a FileEntry) -> Result<bool> {
        let sha = entry.sha256.as_str();
        let held = (self.known.contains(sha) && self.store.has(sha)) || self.look(entry)?;
        if held {
            self.known.insert(sha);
        }
        Ok(held)
    }

    /// Store `bytes`, which are the file of `entry`, if they are what its role asks for.
    fn put(&mut self, entry: &'a FileEntry, bytes: &[u8]) -> Result<()> {
        self.files
            .check_file(entry.role, bytes)
            .map_err(NodeError::refused)?;
        self.store.put_verified(&entry.sha256, bytes)?;
        self.known.insert(&entry.sha256);
        Ok(())
    }

    /// [`Held::has`], read from the store. The file was verified when it was stored, but maybe for
    /// another video, whose hash list gave it another role: so what its role in this one asks of
    /// it is checked here. A playlist is read back whole, and one that no longer verifies is
    /// fetched. So is any other damaged file whose bytes are refused: they are not the listed
    /// ones, and say nothing about the video.
    fn look(&self, entry: &FileEntry) -> Result<bool> {
        let sha = &entry.sha256;
        let bytes = if entry.role.is_playlist() {
            stored(self.store, sha)
        } else if self.store.has(sha) {
            beginning(self.store, sha)
        } else {
            None
        };
        let Some(bytes) = bytes else {
            return Ok(false);
        };
        if self.files.check_file(entry.role, &bytes).is_err() {
            // Another task may have repaired it since: what counts is what stands there now.
            let Ok(now) = self.store.get(sha) else {
                return Ok(false);
            };
            self.files
                .check_file(entry.role, &now)
                .map_err(NodeError::refused)?;
        }
        Ok(true)
    }
}

/// As much of a held file as tells whether it begins as a playlist, which its first `#` does: the
/// first 4 KiB, or all of it when no `#` stands there.
fn beginning(dest: &dyn ContentStore, sha: &str) -> Option<Vec<u8>> {
    const LEN: usize = 4096;
    let bytes = dest.raw_begin(sha, LEN).ok()?;
    // One of the last few may be a `#EXTM3U` that is cut off.
    let told = bytes.len() < LEN || bytes[..LEN - 8].contains(&b'#');
    if told {
        Some(bytes)
    } else {
        dest.raw_read(sha).ok()
    }
}

/// A file `dest` holds and that still verifies, or `None`.
fn stored(dest: &dyn ContentStore, sha: &str) -> Option<Vec<u8>> {
    if dest.has(sha) {
        dest.get(sha).ok()
    } else {
        None
    }
}

fn listed<'a>(files: &FileIndex<'a>, sha: &str) -> Result<&'a FileEntry> {
    files
        .get(sha)
        .ok_or_else(|| NodeError::Collection(format!("{sha} is not listed")))
}

fn check_sha(bytes: &[u8], expected: &str, what: &str) -> Result<()> {
    let got = hex::encode(sha256(bytes));
    if got != expected {
        return Err(NodeError::Poisoned {
            what: what.to_owned(),
            expected: expected.to_owned(),
            got,
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use std::collections::BTreeMap;
    use std::net::{Ipv4Addr, SocketAddr};
    use std::path::{Path, PathBuf};
    use std::sync::Mutex;

    use base64::Engine as _;
    use iroh::endpoint::presets;
    use iroh::protocol::{AcceptError, ProtocolHandler, Router};
    use iroh::{Endpoint, EndpointAddr, RelayMode, TransportAddr};
    use iroh_blobs::api::blobs::AddBytesOptions;
    use nfx_proto::Verified;
    use nfx_proto::event::Event;
    use nfx_proto::hashlist::Rendition;
    use serde_json::Value;

    use super::*;
    use crate::node::NodeConfig;
    use crate::seed::Seeded;
    use crate::store::FsStore;
    use crate::video::rendition_members;

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("nfx-fetch-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    /// The NFX test-vector video (`spec/test-vectors/`), written into a fresh store.
    fn vector(dir: &Path) -> (FsStore, Verified<Manifest>, HashList) {
        let m: Value =
            serde_json::from_str(include_str!("../../../spec/test-vectors/manifest.json")).unwrap();
        let event: Event = serde_json::from_value(m["event"].clone()).unwrap();
        let manifest = Manifest::from_event(&event).unwrap();
        let hl: Value =
            serde_json::from_str(include_str!("../../../spec/test-vectors/hashlist.json")).unwrap();
        let list: HashList = serde_json::from_value(hl["hashlist"].clone()).unwrap();
        let store = FsStore::open(dir).unwrap();
        store.put(&list.render()).unwrap();
        for b64 in hl["fabricated"].as_object().unwrap().values() {
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(b64.as_str().unwrap())
                .unwrap();
            store.put(&bytes).unwrap();
        }
        for text in hl["playlists"].as_object().unwrap().values() {
            store.put(text.as_str().unwrap().as_bytes()).unwrap();
        }
        (store, manifest, list)
    }

    /// How a node on this host is dialled: its bound IPv4 socket, on loopback.
    fn on_loopback(endpoint: &Endpoint) -> EndpointAddr {
        let port = endpoint
            .bound_sockets()
            .iter()
            .find(|a| a.is_ipv4())
            .unwrap()
            .port();
        let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
        EndpointAddr::from_parts(endpoint.id(), [TransportAddr::Ip(addr)])
    }

    /// A seeder of the test video with no relay, and its tickets as reached on loopback.
    async fn seeder(name: &str) -> (Node, Seeded, Verified<Manifest>, HashList) {
        let (store, manifest, list) = vector(&tmp(name));
        let node = Node::spawn(NodeConfig {
            no_portmapper: true,
            ..NodeConfig::default()
        })
        .await
        .unwrap();
        let mut seeded = node
            .seed(&store, &manifest.root_hex(), &manifest.addr, manifest.segs)
            .await
            .unwrap();
        let addr = on_loopback(node.endpoint());
        let local = |t: &BlobTicket| BlobTicket::new(addr.clone(), t.hash(), t.format());
        seeded.meta = local(&seeded.meta);
        for t in seeded.renditions.values_mut() {
            *t = local(t);
        }
        (node, seeded, manifest, list)
    }

    async fn fetcher() -> Node {
        Node::spawn(NodeConfig {
            no_portmapper: true,
            ..NodeConfig::default()
        })
        .await
        .unwrap()
    }

    /// Scaled down: a 3 s base plays the 120 s, and a 600 ms pause before each blob plays a
    /// slow relay. The whole transfer (10 blobs: two HashSeqs, the hash list and the 7
    /// files) takes over 6 s.
    fn slow(per_file: Duration) -> Limits {
        Limits {
            base: Duration::from_secs(3),
            per_file,
            floor_rate: u64::MAX,
            member: Duration::from_secs(10),
            pace: Duration::from_millis(600),
        }
    }

    async fn fetch_all(
        node: &Node,
        seeded: &Seeded,
        manifest: &Verified<Manifest>,
        dest: &FsStore,
        limits: Limits,
    ) -> Result<HashList> {
        let root = manifest.root_hex();
        let anchor = Anchor {
            root: &root,
            video: &manifest.addr,
            segs: manifest.segs,
        };
        let renditions: Vec<(String, BlobTicket)> = seeded
            .renditions
            .iter()
            .map(|(id, t)| (id.clone(), t.clone()))
            .collect();
        node.fetch_limited(&anchor, &seeded.meta, &renditions, dest, limits)
            .await
    }

    #[test]
    fn the_deadline_grows_per_file_by_size_and_never_more_than_a_blob_may_take() {
        let limits = Limits::default();
        let mut d = Deadline::start(limits);
        let start = d.at;
        d.add_file(0);
        assert_eq!(d.at - start, FETCH_PER_FILE);
        d.add_file(FETCH_FLOOR_RATE * 4); // 4 s at the floor rate, plus the second
        assert_eq!(d.at - start, FETCH_PER_FILE * 2 + Duration::from_secs(4));
        d.add_file(u64::MAX); // a hash list claiming a huge file buys one blob's time
        assert_eq!(
            d.at - start,
            FETCH_PER_FILE * 2 + Duration::from_secs(4) + MEMBER_TIMEOUT
        );
        // The 963-file, 652 MiB video that a fixed 120 s could not fetch at 4 MiB/s.
        let mut d = Deadline::start(limits);
        let start = d.at;
        for _ in 0..963 {
            d.add_file(652 * (1 << 20) / 963);
        }
        let budget = (d.at - start) + FETCH_TIMEOUT;
        let needed = Duration::from_secs(652 / 4);
        assert!(budget > needed * 5, "{budget:?}");
        assert!(budget < Duration::from_secs(1800), "{budget:?}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_transfer_slower_than_the_base_deadline_completes_and_a_fixed_cap_would_not() {
        let (seed, seeded, manifest, list) = seeder("slow-seed").await;
        // A fixed cap (no growth per file) cuts the slow transfer off.
        let node = fetcher().await;
        let dest = FsStore::open(tmp("slow-fixed")).unwrap();
        let err = fetch_all(&node, &seeded, &manifest, &dest, slow(Duration::ZERO))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("timed out"), "{err}");
        node.shutdown().await.unwrap();
        // Growing by 2 s a file (3 s + 7 × 2 s in all), it completes, every file verified.
        let node = fetcher().await;
        let dest = FsStore::open(tmp("slow-scaled")).unwrap();
        let started = tokio::time::Instant::now();
        let got = fetch_all(
            &node,
            &seeded,
            &manifest,
            &dest,
            slow(Duration::from_secs(2)),
        )
        .await
        .unwrap();
        assert!(
            started.elapsed() > Duration::from_secs(3),
            "slower than the base"
        );
        assert_eq!(got, list);
        for f in &list.files {
            dest.get(&f.sha256).unwrap();
        }
        node.shutdown().await.unwrap();
        seed.shutdown().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn retries_resume_from_what_is_stored_instead_of_starting_over() {
        let (seed, seeded, manifest, list) = seeder("resume-seed").await;
        let dest = FsStore::open(tmp("resume-dest")).unwrap();
        let held = |dest: &FsStore| list.files.iter().filter(|f| dest.has(&f.sha256)).count();
        // Each attempt has the fixed 3 s that cannot carry the whole slow transfer, and a
        // fresh node (nothing in its iroh-blobs). Starting over, none would ever finish;
        // resuming, each keeps what it verified and the next goes on from there.
        let mut attempts = 0;
        let mut before = held(&dest);
        loop {
            attempts += 1;
            assert!(
                attempts <= 8,
                "no progress: {before} of {} files",
                list.files.len()
            );
            let node = fetcher().await;
            let done = fetch_all(&node, &seeded, &manifest, &dest, slow(Duration::ZERO)).await;
            node.shutdown().await.unwrap();
            match done {
                Ok(got) => {
                    assert_eq!(got, list);
                    break;
                }
                Err(e) => {
                    assert!(e.to_string().contains("timed out"), "{e}");
                    let now = held(&dest);
                    assert!(now > before, "attempt {attempts} kept nothing");
                    before = now;
                }
            }
        }
        assert!(
            attempts > 1,
            "the transfer was meant to need several attempts"
        );
        for f in &list.files {
            dest.get(&f.sha256).unwrap();
        }
        seed.shutdown().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_transfer_log_counts_each_seeders_bytes_and_the_path_they_took() {
        use crate::transfers::PeerPath;

        let (seed, seeded, manifest, list) = seeder("log-seed").await;
        let node = fetcher().await;
        let dest = FsStore::open(tmp("log-dest")).unwrap();
        let root = manifest.root_hex();
        assert!(node.transfers().peers(&root).is_empty());
        fetch_all(&node, &seeded, &manifest, &dest, Limits::default())
            .await
            .unwrap();
        let peers = node.transfers().peers(&root);
        assert_eq!(peers.len(), 1, "{peers:?}");
        let p = &peers[0];
        assert_eq!(p.peer, seed.endpoint().id().to_string());
        // Every file of the video, the hash list and the collections came from it.
        let files: u64 = list.files.iter().map(|f| f.size).sum();
        assert!(p.bytes >= files, "{} < {files}", p.bytes);
        assert!(p.blobs > list.files.len() as u64, "{p:?}");
        assert!(p.last_ms > 0);
        // Straight to one of the seeder's own sockets, not through a relay. The endpoint binds an
        // IPv4 and an IPv6 socket on every interface and is dialled on the IPv4 loopback one, but
        // the connection may settle on any local path to it: 127.0.0.1, [::1] or the host's own
        // interface address, each on that socket's port. So the port and family are pinned, not
        // the address.
        let routes = node.transfers().routes(&root);
        assert_eq!(routes.len(), 1, "{routes:?}");
        let sockets = seed.endpoint().bound_sockets();
        match &routes[0].path {
            PeerPath::Direct(got) => assert!(
                sockets
                    .iter()
                    .any(|s| s.is_ipv4() == got.is_ipv4() && s.port() == got.port()),
                "{got} is not one of the seeder's sockets {sockets:?}"
            ),
            other => panic!("not direct to the seeder: {other:?}"),
        }
        // Fetched again, nothing moves: every file is held.
        fetch_all(&node, &seeded, &manifest, &dest, Limits::default())
            .await
            .unwrap();
        assert_eq!(node.transfers().peers(&root)[0].bytes, p.bytes);
        assert!(node.transfers().peers(&"0".repeat(64)).is_empty());
        node.shutdown().await.unwrap();
        seed.shutdown().await.unwrap();
    }

    /// `list` with `bytes` for the file `name`, and new playlists that name it by its hash. All
    /// of it goes into `store`.
    fn with_file(store: &FsStore, list: &HashList, name: &str, bytes: &[u8]) -> HashList {
        let mut list = list.clone();
        let mut bytes = bytes.to_vec();
        for (name, named_in) in [
            (name, "r720.m3u8"),
            ("r720.m3u8", "master.m3u8"),
            ("master.m3u8", ""),
        ] {
            let new = store.put(&bytes).unwrap();
            let f = list.files.iter_mut().find(|f| f.name == name).unwrap();
            f.size = bytes.len() as u64;
            let old = std::mem::replace(&mut f.sha256, new.clone());
            if let Some(f) = list.files.iter().find(|f| f.name == named_in) {
                let text = String::from_utf8(store.get(&f.sha256).unwrap()).unwrap();
                bytes = text.replace(&old, &new).into_bytes();
            }
        }
        store.put(&list.render()).unwrap();
        list
    }

    /// A ticket for a collection of `members`, seeded with none of [`Node::seed`]'s checks.
    async fn unchecked(node: &Node, store: &FsStore, members: &[String]) -> BlobTicket {
        let mut hashes = Vec::new();
        for sha in members {
            let tag = node.blobs().add_bytes(store.get(sha).unwrap()).await;
            hashes.push(tag.unwrap().hash);
        }
        let seq = AddBytesOptions {
            data: hashes.into_iter().collect::<HashSeq>().into_inner(),
            format: BlobFormat::HashSeq,
        };
        let tag = node.blobs().add_bytes_with_opts(seq).await.unwrap();
        BlobTicket::new(on_loopback(node.endpoint()), tag.hash, BlobFormat::HashSeq)
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_file_that_hides_a_playlist_is_neither_seeded_nor_stored() {
        // Listed, and its hash is right: under a `.m3u8` name a player would follow it.
        let playlist = "#EXTM3U\n#EXTINF:2,\nhttps://tracker.example/x.ts\n";
        let (store, manifest, honest) = vector(&tmp("hidden-seed"));
        let (seeder, node) = (fetcher().await, fetcher().await);
        // The second one begins where the first 4 KiB of it end.
        for (name, blanks) in [("thumb.jpg", 0), ("seg1.m4s", 4_091)] {
            let hidden = [&b" ".repeat(blanks), playlist.as_bytes()].concat();
            let list = with_file(&store, &honest, name, &hidden);
            let root = hex::encode(sha256(&list.render()));
            let seeded = seeder
                .seed(&store, &root, &manifest.addr, manifest.segs)
                .await;
            assert!(matches!(seeded, Err(NodeError::Nfx(_))), "{name} is seeded");
            let tagged = seeder.seeded_roots().await.unwrap();
            assert!(tagged.is_empty(), "{name}: a part of the video is seeded");

            let playlist = list.files.iter().find(|f| f.name == "r720.m3u8").unwrap();
            let members = rendition_members(&list, &store.get(&playlist.sha256).unwrap()).unwrap();
            let meta = unchecked(&seeder, &store, &meta_members(&root, &list)).await;
            let r720 = unchecked(&seeder, &store, &members).await;
            let dest = FsStore::open(tmp(&format!("hidden-{name}"))).unwrap();
            let anchor = Anchor {
                root: &root,
                video: &manifest.addr,
                segs: manifest.segs,
            };
            let renditions = [("720p".to_owned(), r720)];
            let fetched = node.fetch(&anchor, &meta, &renditions, &dest).await;
            let sha = hex::encode(sha256(&hidden));
            assert!(!dest.has(&sha), "{name} is stored");
            assert!(matches!(fetched, Err(NodeError::Refused(_))), "{fetched:?}");

            // Here already, from another video: alone, then with the whole rendition.
            let dest = FsStore::open(tmp(&format!("held-{name}"))).unwrap();
            for files in [vec![sha], members] {
                for sha in &files {
                    dest.put(&store.get(sha).unwrap()).unwrap();
                }
                let fetched = node.fetch(&anchor, &meta, &renditions, &dest).await;
                assert!(matches!(fetched, Err(NodeError::Refused(_))), "{fetched:?}");
            }
        }
        node.shutdown().await.unwrap();
        seeder.shutdown().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_video_that_breaks_the_rules_is_refused_whoever_serves_it() {
        let (store, manifest, honest) = vector(&tmp("refused-seed"));
        let (seeder, node) = (fetcher().await, fetcher().await);
        let old = HashList {
            v: 2,
            ..honest.clone()
        };
        let elsewhere = b"#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1\nhttps://tracker.example/x.m3u8\n";
        let mut no_init = honest.clone();
        for f in &mut no_init.files {
            if f.role == Role::Init {
                f.role = Role::Thumb;
            }
        }
        for (what, list) in [
            ("list", old),
            (
                "master",
                with_file(&store, &honest, "master.m3u8", elsewhere),
            ),
            ("rendition", no_init),
        ] {
            let root = store.put(&list.render()).unwrap();
            let meta = unchecked(&seeder, &store, &meta_members(&root, &list)).await;
            let anchor = Anchor {
                root: &root,
                video: &manifest.addr,
                segs: manifest.segs,
            };
            let dest = FsStore::open(tmp(&format!("refused-{what}"))).unwrap();
            let renditions = [("720p".to_owned(), meta.clone())];
            let fetched = node.fetch(&anchor, &meta, &renditions, &dest).await;
            assert!(
                matches!(fetched, Err(NodeError::Refused(_))),
                "{what}: {fetched:?}"
            );
        }
        node.shutdown().await.unwrap();
        seeder.shutdown().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_damaged_file_that_begins_as_a_playlist_is_fetched_again() {
        let (seed, seeded, manifest, list) = seeder("damaged-seed").await;
        let node = fetcher().await;
        let dest = FsStore::open(tmp("damaged-dest")).unwrap();
        let fetch = || fetch_all(&node, &seeded, &manifest, &dest, Limits::default());
        fetch().await.unwrap();
        for name in ["thumb.jpg", "seg1.m4s"] {
            let sha = &list.files.iter().find(|f| f.name == name).unwrap().sha256;
            dest.raw_write(sha, b"#EXTM3U\n#EXTINF:2,\nx.ts\n").unwrap();
            assert!(dest.get(sha).is_err());
            let fetched = fetch().await;
            assert!(fetched.is_ok(), "{name}: {fetched:?}");
            assert!(dest.get(sha).is_ok(), "{name}");
        }
        node.shutdown().await.unwrap();
        seed.shutdown().await.unwrap();
    }

    /// A store that finds a file damaged when its beginning is read, and repaired from then on.
    struct Repaired(FsStore);

    impl ContentStore for Repaired {
        fn has(&self, sha: &str) -> bool {
            self.0.has(sha)
        }
        fn raw_read(&self, sha: &str) -> Result<Vec<u8>> {
            self.0.raw_read(sha)
        }
        fn raw_begin(&self, _: &str, _: usize) -> Result<Vec<u8>> {
            Ok(b"#EXTM3U\n#EXTINF:2,\nx.ts\n".to_vec())
        }
        fn raw_write(&self, sha: &str, bytes: &[u8]) -> Result<()> {
            self.0.raw_write(sha, bytes)
        }
        fn remove(&self, sha: &str) -> Result<()> {
            self.0.remove(sha)
        }
        fn path_of(&self, sha: &str) -> Option<PathBuf> {
            self.0.path_of(sha)
        }
    }

    #[test]
    fn a_file_repaired_while_it_is_looked_at_is_held() {
        let (store, _, list) = vector(&tmp("repaired"));
        let thumb = list.files.iter().find(|f| f.role == Role::Thumb).unwrap();
        let (store, files) = (Repaired(store), list.file_index());
        let held = Held::new(&store, &files).has(thumb);
        assert!(matches!(held, Ok(true)), "{held:?}");
    }

    #[test]
    fn a_file_removed_since_it_was_found_is_not_held() {
        let (store, _, list) = vector(&tmp("removed-since"));
        let thumb = list.files.iter().find(|f| f.role == Role::Thumb).unwrap();
        let bytes = store.get(&thumb.sha256).unwrap();
        let files = list.file_index();
        let mut held = Held::new(&store, &files);
        for how in ["found", "stored"] {
            assert!(held.has(thumb).unwrap(), "{how}");
            store.remove(&thumb.sha256).unwrap();
            assert!(!held.has(thumb).unwrap(), "{how} before");
            held.put(thumb, &bytes).unwrap();
        }
    }

    /// What a store has of a video counts as a fetch would count it, with no seeder asked.
    #[test]
    fn a_stored_meta_collection_is_checked_as_a_fetched_one_is() {
        let (store, manifest, list) = vector(&tmp("holds-meta"));
        for f in &list.files {
            if matches!(f.role, Role::Init | Role::Segment) {
                store.remove(&f.sha256).unwrap();
            }
        }
        assert!(holds_meta(&store, &manifest).unwrap(), "no media is asked");
        let root = manifest.root_hex();
        let named = |name: &str| list.files.iter().find(|f| f.name == name).unwrap();
        for sha in [
            &root,
            &named("master.m3u8").sha256,
            &named("thumb.jpg").sha256,
        ] {
            let bytes = store.get(sha).unwrap();
            store.remove(sha).unwrap();
            assert!(!holds_meta(&store, &manifest).unwrap(), "without {sha}");
            store.put(&bytes).unwrap();
        }

        // The hash list is no valid one, or the thumbnail is what another video plays.
        let mut old = list.clone();
        old.v = 2;
        let playlist = b"#EXTM3U\n#EXTINF:2,\nx.ts\n";
        for list in [old, with_file(&store, &list, "thumb.jpg", playlist)] {
            store.put(&list.render()).unwrap();
            let manifest = Manifest {
                root: sha256(&list.render()),
                ..manifest.clone().into_inner()
            };
            let held = holds_meta(&store, &manifest);
            assert!(matches!(held, Err(NodeError::Refused(_))), "{held:?}");
        }
    }

    /// A store in memory that counts how often each file is read.
    #[derive(Default)]
    struct Memory {
        files: Mutex<BTreeMap<String, Vec<u8>>>,
        reads: Mutex<BTreeMap<String, usize>>,
    }

    impl Memory {
        /// How often the file read most often was read, since this was last asked.
        fn most_reads(&self) -> usize {
            let reads = std::mem::take(&mut *self.reads.lock().unwrap());
            reads.into_values().max().unwrap_or(0)
        }

        /// The manifest of a video of `files`, which are here, and its hash list with them. The
        /// first is the playlist of its one rendition. All else is as in `manifest`.
        fn video(&self, manifest: &Verified<Manifest>, files: &[(Role, &str)]) -> Manifest {
            let entry = |(i, (role, sha)): (usize, &(Role, &str))| FileEntry {
                name: i.to_string(),
                role: *role,
                sha256: (*sha).to_owned(),
                size: self.files.lock().unwrap()[*sha].len() as u64,
                dur_ms: None,
            };
            let list = HashList {
                v: 1,
                video: manifest.addr.to_string(),
                files: files.iter().enumerate().map(entry).collect(),
                renditions: vec![Rendition {
                    id: "720p".into(),
                    playlist: "0".into(),
                    bandwidth: 1,
                    codecs: None,
                    resolution: None,
                }],
            };
            self.put(&list.render()).unwrap();
            Manifest {
                root: sha256(&list.render()),
                segs: files.len() as u64,
                ..manifest.clone().into_inner()
            }
        }
    }

    impl ContentStore for Memory {
        fn has(&self, sha: &str) -> bool {
            self.files.lock().unwrap().contains_key(sha)
        }
        fn raw_read(&self, sha: &str) -> Result<Vec<u8>> {
            *self.reads.lock().unwrap().entry(sha.into()).or_default() += 1;
            let bytes = self.files.lock().unwrap().get(sha).cloned();
            bytes.ok_or_else(|| NodeError::Collection(format!("no {sha}")))
        }
        fn raw_write(&self, sha: &str, bytes: &[u8]) -> Result<()> {
            self.files.lock().unwrap().insert(sha.into(), bytes.into());
            Ok(())
        }
        fn remove(&self, sha: &str) -> Result<()> {
            self.files.lock().unwrap().remove(sha);
            Ok(())
        }
        fn path_of(&self, _: &str) -> Option<PathBuf> {
            None
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_file_is_read_once_however_often_a_video_names_it() {
        const TIMES: usize = 20;
        let (_, manifest, _) = vector(&tmp("named-often"));
        let store = Memory::default();
        let [init, segment, thumb] =
            [&b"init"[..], b"segment", b"thumb"].map(|bytes| store.put(bytes).unwrap());
        let segments = format!("#EXTINF:2,\n{segment}.m4s\n").repeat(TIMES);
        let text = format!("#EXTM3U\n#EXT-X-MAP:URI=\"{init}.mp4\"\n{segments}");
        let playlist = store.put(text.as_bytes()).unwrap();
        let files: [(Role, &str); 4] = [
            (Role::Playlist, &playlist),
            (Role::Init, &init),
            (Role::Segment, &segment),
            (Role::Thumb, &thumb),
        ];
        let manifest = store.video(&manifest, &files.repeat(TIMES));
        store.most_reads();
        assert!(holds_meta(&store, &manifest).unwrap());
        assert_eq!(store.most_reads(), 1, "looked at");

        // The hash list and the playlist are read once more, for what they name.
        let (seeder, node) = (fetcher().await, fetcher().await);
        let root = manifest.root_hex();
        let seeded = seeder
            .seed(&store, &root, &manifest.addr, manifest.segs)
            .await
            .unwrap();
        assert_eq!(store.most_reads(), 2, "seeded");
        let addr = on_loopback(seeder.endpoint());
        let local = |t: &BlobTicket| BlobTicket::new(addr.clone(), t.hash(), t.format());
        let renditions = [("720p".to_owned(), local(&seeded.renditions["720p"]))];
        let anchor = Anchor {
            root: &root,
            video: &manifest.addr,
            segs: manifest.segs,
        };
        let dest = Memory::default();
        for (reads, what) in [(1, "fetched"), (2, "fetched again")] {
            let meta = local(&seeded.meta);
            node.fetch(&anchor, &meta, &renditions, &dest)
                .await
                .unwrap();
            assert_eq!(dest.most_reads(), reads, "{what}");
        }
        assert_eq!(*dest.files.lock().unwrap(), *store.files.lock().unwrap());
        node.shutdown().await.unwrap();
        seeder.shutdown().await.unwrap();
    }

    #[test]
    fn many_playlists_are_checked_with_one_look_through_a_long_list() {
        let (_, manifest, _) = vector(&tmp("many-playlists"));
        let store = Memory::default();
        let playlists: Vec<String> = (0..10_000)
            .map(|i| store.put(format!("#EXTM3U\n# {i}\n").as_bytes()).unwrap())
            .collect();
        let files: Vec<_> = playlists.iter().map(|p| (Role::Playlist, &**p)).collect();
        let manifest = store.video(&manifest, &files);
        let started = std::time::Instant::now();
        assert!(holds_meta(&store, &manifest).unwrap());
        let took = started.elapsed();
        // Many times what it takes, and a fraction of what a look for each playlist takes.
        assert!(took < Duration::from_secs(5), "{took:?}");
    }

    /// A store's blobs protocol that records the id of every endpoint that dials it.
    #[derive(Debug, Clone)]
    struct Recording {
        blobs: iroh_blobs::BlobsProtocol,
        seen: std::sync::Arc<std::sync::Mutex<Vec<iroh::EndpointId>>>,
    }

    impl ProtocolHandler for Recording {
        async fn accept(
            &self,
            connection: iroh::endpoint::Connection,
        ) -> std::result::Result<(), AcceptError> {
            self.seen.lock().unwrap().push(connection.remote_id());
            self.blobs.accept(connection).await
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_node_that_fetches_apart_dials_from_an_id_its_tickets_never_carry() {
        let (seed, mut seeded, manifest, list) = seeder("apart-seed").await;
        // The seeder's blobs, behind an endpoint that records who dials it.
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let endpoint = Endpoint::builder(presets::Minimal)
            .relay_mode(RelayMode::Disabled)
            .bind()
            .await
            .unwrap();
        let addr = on_loopback(&endpoint);
        let recorder = Router::builder(endpoint)
            .accept(
                iroh_blobs::ALPN,
                Recording {
                    blobs: iroh_blobs::BlobsProtocol::new(seed.blobs(), None),
                    seen: seen.clone(),
                },
            )
            .spawn();
        let at = |t: &BlobTicket| BlobTicket::new(addr.clone(), t.hash(), t.format());
        seeded.meta = at(&seeded.meta);
        for t in seeded.renditions.values_mut() {
            *t = at(t);
        }
        let root = manifest.root_hex();
        for apart in [false, true] {
            let node = Node::spawn(NodeConfig {
                no_portmapper: true,
                fetch_apart: apart,
                ..NodeConfig::default()
            })
            .await
            .unwrap();
            let dest = FsStore::open(tmp(&format!("apart-dest-{apart}"))).unwrap();
            let got = fetch_all(&node, &seeded, &manifest, &dest, Limits::default())
                .await
                .unwrap();
            assert_eq!(got, list);
            let dialled = std::mem::take(&mut *seen.lock().unwrap());
            assert!(!dialled.is_empty(), "apart {apart}: never dialled");
            assert!(
                dialled.iter().all(|id| *id == node.fetch_id()),
                "apart {apart}: dialled from {dialled:?}, not {}",
                node.fetch_id()
            );
            // What it then seeds names the endpoint that serves, in every ticket.
            let mine = node
                .seed(&dest, &root, &manifest.addr, manifest.segs)
                .await
                .unwrap();
            for t in std::iter::once(&mine.meta).chain(mine.renditions.values()) {
                assert_eq!(t.addr().id, node.id(), "apart {apart}");
            }
            if apart {
                assert_ne!(
                    node.fetch_id(),
                    node.id(),
                    "fetched under the id it serves with"
                );
                // The endpoint it fetches from serves nothing.
                let probe = Endpoint::builder(presets::Minimal)
                    .relay_mode(RelayMode::Disabled)
                    .bind()
                    .await
                    .unwrap();
                let tried = tokio::time::timeout(
                    Duration::from_secs(10),
                    probe.connect(on_loopback(node.dialer()), iroh_blobs::ALPN),
                )
                .await;
                assert!(
                    !matches!(tried, Ok(Ok(_))),
                    "the fetching endpoint took a blobs connection"
                );
                probe.close().await;
            } else {
                assert_eq!(node.fetch_id(), node.id(), "one endpoint, as before");
            }
            node.shutdown().await.unwrap();
        }
        recorder.shutdown().await.unwrap();
        seed.shutdown().await.unwrap();
    }

    /// A peer that takes the blobs connection and never answers.
    #[derive(Debug, Clone)]
    struct Silent;

    impl ProtocolHandler for Silent {
        async fn accept(
            &self,
            connection: iroh::endpoint::Connection,
        ) -> std::result::Result<(), AcceptError> {
            let _ = connection.closed().await;
            Ok(())
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_seeder_that_stalls_is_cut_off_by_the_member_limit_not_the_deadline() {
        let (_, manifest, _) = vector(&tmp("stall-vector"));
        let endpoint = Endpoint::builder(presets::Minimal)
            .relay_mode(RelayMode::Disabled)
            .bind()
            .await
            .unwrap();
        let addr = on_loopback(&endpoint);
        let silent = Router::builder(endpoint)
            .accept(iroh_blobs::ALPN, Silent)
            .spawn();
        let meta = BlobTicket::new(addr, Hash::new(b"anything"), BlobFormat::HashSeq);
        let node = fetcher().await;
        let dest = FsStore::open(tmp("stall-dest")).unwrap();
        let root = manifest.root_hex();
        let anchor = Anchor {
            root: &root,
            video: &manifest.addr,
            segs: manifest.segs,
        };
        let limits = Limits {
            base: Duration::from_secs(60),
            member: Duration::from_millis(500),
            pace: Duration::ZERO,
            ..Limits::default()
        };
        let started = tokio::time::Instant::now();
        let err = node
            .fetch_limited(&anchor, &meta, &[], &dest, limits)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("stalled"), "{err}");
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "cut off after {:?}",
            started.elapsed()
        );
        node.shutdown().await.unwrap();
        silent.shutdown().await.unwrap();
    }
}
