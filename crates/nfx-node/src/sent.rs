//! What this node sent of each video it seeds, over iroh: the payload bytes of every request
//! another node made for its files or the collections that name them, counted when the request
//! ends, whole or cut short. What browsers fetch (the bridge and the mesh) and what the local
//! gateway plays is not in it.
//!
//! The counts are held in memory alone and start at 0 with the node. They say how much went
//! out, never to whom: nothing about the peer is kept. Counting never holds a transfer up or
//! refuses one ([`iroh_blobs`] is asked for notifications, not for decisions).

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use iroh_blobs::Hash;
use iroh_blobs::protocol::{ChunkRanges, ChunkRangesSeq};
use iroh_blobs::provider::events::{
    EventMask, EventSender, ProviderMessage, RequestMode, RequestUpdate, TransferStarted,
};

/// Requests not yet looked at. Looking takes no waiting, so the queue is short.
const QUEUE: usize = 64;

/// Bytes in a chunk, the least a request can ask for.
const CHUNK: u64 = 1024;

#[derive(Default)]
struct Video {
    /// The start of each of its blobs' hashes, sorted: 8 bytes a blob where a map would take
    /// ten times that. A blob whose hash starts like another's would be counted for the wrong
    /// video, and nothing worse.
    blobs: Vec<u64>,
    sent: u64,
}

/// Bytes sent per video. Shared by a node and the task that counts them.
#[derive(Default)]
pub struct SentLog {
    /// By root: every video seeded since the node started, so that one paused and resumed
    /// keeps its count.
    videos: Mutex<BTreeMap<String, Video>>,
}

fn start(hash: &Hash) -> u64 {
    let [a, b, c, d, e, f, g, h, ..] = *hash.as_bytes();
    u64::from_le_bytes([a, b, c, d, e, f, g, h])
}

impl SentLog {
    fn videos(&self) -> MutexGuard<'_, BTreeMap<String, Video>> {
        self.videos.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Bytes sent of the video `root` since the node started.
    pub fn bytes(&self, root: &str) -> u64 {
        self.videos().get(root).map_or(0, |v| v.sent)
    }

    /// `root` is seeded from now on, in `blobs`: its collections and all they name.
    pub(crate) fn seeded(&self, root: &str, blobs: &[Hash]) {
        let mut blobs: Vec<u64> = blobs.iter().map(start).collect();
        blobs.sort_unstable();
        blobs.dedup();
        self.videos().entry(root.to_owned()).or_default().blobs = blobs;
    }

    /// `root` is seeded no more: what is still asked of it is not counted. Its count stays.
    pub(crate) fn unseeded(&self, root: &str) {
        if let Some(v) = self.videos().get_mut(root) {
            v.blobs = Vec::new();
        }
    }

    /// The seeded video that `hash` is a file or a collection of. A file that several videos
    /// share counts for the first of them.
    fn video_of(&self, hash: &Hash) -> Option<String> {
        let hash = start(hash);
        self.videos()
            .iter()
            .find(|(_, v)| v.blobs.binary_search(&hash).is_ok())
            .map(|(root, _)| root.clone())
    }

    fn add(&self, root: &str, bytes: u64) {
        if let Some(v) = self.videos().get_mut(root) {
            v.sent = v.sent.saturating_add(bytes);
        }
    }

    /// What tells this log of the requests a node answers: for its
    /// [`BlobsProtocol`](iroh_blobs::BlobsProtocol), whose end ends the counting.
    pub(crate) fn events(self: &Arc<Self>) -> EventSender {
        let (events, mut asked) = EventSender::channel(
            QUEUE,
            EventMask {
                get: RequestMode::NotifyLog,
                get_many: RequestMode::NotifyLog,
                ..EventMask::DEFAULT
            },
        );
        let log = Arc::clone(self);
        tokio::spawn(async move {
            while let Some(request) = asked.recv().await {
                let (mut counts_for, mut updates) = match request {
                    ProviderMessage::GetRequestReceivedNotify(r) => {
                        match log.video_of(&r.inner.request.hash) {
                            Some(root) => (Asked::One(root), r.rx),
                            None => continue,
                        }
                    }
                    ProviderMessage::GetManyRequestReceivedNotify(r) => (
                        Asked::Files(Files::new(r.inner.request.ranges.clone())),
                        r.rx,
                    ),
                    _ => continue,
                };
                let log = Arc::clone(&log);
                tokio::spawn(async move {
                    while let Ok(Some(update)) = updates.recv().await {
                        match update {
                            RequestUpdate::Started(file) => counts_for.begins(&log, &file),
                            RequestUpdate::Progress(_) => {}
                            RequestUpdate::Completed(end) => {
                                counts_for.ends(&log, end.stats.payload_bytes_sent);
                            }
                            RequestUpdate::Aborted(end) => {
                                counts_for.ends(&log, end.stats.payload_bytes_sent);
                            }
                        }
                    }
                });
            }
        });
        events
    }
}

/// What a request is for.
enum Asked {
    /// One file, or a collection and the files it names: all of the video with this root.
    One(String),
    /// Files the peer lists itself, of any video or of none.
    Files(Files),
}

impl Asked {
    fn begins(&mut self, log: &SentLog, file: &TransferStarted) {
        if let Asked::Files(files) = self {
            files.begins(log, file);
        }
    }

    /// The request ended, whole or cut short, with `total` bytes sent.
    fn ends(&mut self, log: &SentLog, total: u64) {
        match self {
            Asked::One(root) => log.add(root, total),
            Asked::Files(files) => files.ends(log, total),
        }
    }
}

/// A request for a list of files. The node is told of each one as it begins, and how much went
/// out only at the end and in all. They go out one after another, so all but the last one begun
/// went out as asked, and the last one has the rest of the total.
struct Files {
    /// What was asked for of each file.
    parts: ChunkRangesSeq,
    /// The file on its way: its video, and how many bytes were asked for of it.
    now: Option<(Option<String>, u64)>,
    /// How many bytes the files before it had.
    before: u64,
    /// What to count when the request ends, by video.
    sent: BTreeMap<String, u64>,
}

impl Files {
    fn new(parts: ChunkRangesSeq) -> Self {
        Self {
            parts,
            now: None,
            before: 0,
            sent: BTreeMap::new(),
        }
    }

    fn begins(&mut self, log: &SentLog, file: &TransferStarted) {
        let asked = bytes_of(&self.parts[file.index], file.size);
        let next = (log.video_of(&file.hash), asked);
        if let Some((video, sent)) = self.now.replace(next) {
            self.before = self.before.saturating_add(sent);
            self.went(video, sent);
        }
    }

    fn ends(&mut self, log: &SentLog, total: u64) {
        if let Some((video, _)) = self.now.take() {
            self.went(video, total.saturating_sub(self.before));
        }
        for (root, sent) in std::mem::take(&mut self.sent) {
            log.add(&root, sent);
        }
    }

    fn went(&mut self, video: Option<String>, bytes: u64) {
        if let Some(root) = video {
            let sent = self.sent.entry(root).or_default();
            *sent = sent.saturating_add(bytes);
        }
    }
}

/// How many bytes go out when `parts` are asked for of a file of `size` bytes. Where they reach
/// past its end, its last chunk goes out too, which tells the peer its size.
fn bytes_of(parts: &ChunkRanges, size: u64) -> u64 {
    let last = size.saturating_sub(1) / CHUNK * CHUNK;
    let at = |chunk: u64| chunk.saturating_mul(CHUNK).min(size);
    let (mut bytes, mut end) = (0, 0);
    // Where a part starts and where it ends, in turn. An end left out is the file's.
    for part in parts.boundaries().chunks(2) {
        let from = at(part[0].0).min(last).max(end);
        end = part.get(1).map_or(size, |to| at(to.0)).max(from);
        bytes += end - from;
    }
    bytes
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use std::net::{Ipv4Addr, SocketAddr};
    use std::time::Duration;

    use iroh::endpoint::Connection;
    use iroh::{EndpointAddr, TransportAddr};
    use iroh_blobs::api::TempTag;
    use iroh_blobs::api::remote::GetProgressItem;
    use iroh_blobs::protocol::{ChunkRangesExt as _, GetManyRequest, GetRequest};
    use n0_future::StreamExt as _;

    use super::*;
    use crate::node::{Node, NodeConfig};

    const OTHER: u64 = 70_000;
    const SMALL: u64 = 100_000;
    const BIG: u64 = 64 << 20;

    async fn node() -> Node {
        Node::spawn(NodeConfig {
            no_portmapper: true,
            ..NodeConfig::default()
        })
        .await
        .unwrap()
    }

    /// A node that holds a file of each size, a peer, and the peer's connection to it.
    async fn two_nodes() -> (Node, [TempTag; 3], Node, Connection) {
        let (seeder, peer) = (node().await, node().await);
        let hold = async |byte: u8, size: u64| {
            let bytes = vec![byte; usize::try_from(size).unwrap()];
            seeder.blobs().add_bytes(bytes).temp_tag().await.unwrap()
        };
        let held = [
            hold(1, OTHER).await,
            hold(2, SMALL).await,
            hold(3, BIG).await,
        ];
        let port = seeder
            .endpoint()
            .bound_sockets()
            .iter()
            .find(|a| a.is_ipv4())
            .unwrap()
            .port();
        let at = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
        let at = EndpointAddr::from_parts(seeder.endpoint().id(), [TransportAddr::Ip(at)]);
        let conn = peer.dial(&at, iroh_blobs::ALPN).await.unwrap();
        (seeder, held, peer, conn)
    }

    /// Once `log` has more than `past` bytes for `root`, how many.
    async fn sent_past(log: &SentLog, root: &str, past: u64) -> u64 {
        tokio::time::timeout(Duration::from_secs(20), async {
            while log.bytes(root) <= past {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("counted");
        log.bytes(root)
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_request_counts_what_went_out_whole_or_cut_short() {
        let (seeder, held, peer, conn) = two_nodes().await;
        let [other, small, big] = held.each_ref().map(TempTag::hash);
        let log = seeder.sent();
        log.seeded("video", &[small, big]);
        let get = |hash| {
            let request = GetRequest::blob(hash);
            peer.blobs().remote().execute_get(conn.clone(), request)
        };

        get(other).await.unwrap();
        get(small).await.unwrap();
        assert_eq!(sent_past(log, "video", 0).await, SMALL);

        // The peer goes away with the first bytes of the big one.
        let mut cut = Box::pin(get(big).stream());
        cut.next().await.unwrap();
        drop(cut);
        conn.close(0u32.into(), b"enough");
        let sent = sent_past(log, "video", SMALL).await - SMALL;
        assert!(sent < BIG, "{sent}");

        let _ = tokio::join!(seeder.close(), peer.close());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn each_file_of_a_list_counts_for_its_own_video() {
        let (seeder, held, peer, conn) = two_nodes().await;
        let [other, small, big] = held.each_ref().map(TempTag::hash);
        let log = seeder.sent();
        log.seeded("one", &[small]);
        log.seeded("two", &[big]);
        let get = |files: &[(Hash, ChunkRanges)]| {
            let parts = files.iter().map(|(_, parts)| parts.clone());
            let parts = ChunkRangesSeq::from_ranges(parts);
            let hashes = files.iter().map(|(hash, _)| *hash).collect();
            let request = GetManyRequest::new(hashes, parts);
            peer.blobs()
                .remote()
                .execute_get_many(conn.clone(), request)
        };
        let all = ChunkRanges::all;

        // Next to a file of no video, before it and after it.
        get(&[(small, all()), (other, all())]).await.unwrap();
        let mut sent = SMALL;
        assert_eq!(sent_past(log, "one", 0).await, sent);
        get(&[(other, all()), (small, all())]).await.unwrap();
        assert_eq!(sent_past(log, "one", sent).await, sent + SMALL);
        sent += SMALL;

        // Eight chunks and what is past the end, which gets the last one: 672 bytes.
        let parts = ChunkRanges::chunks(..3u64)
            | ChunkRanges::chunks(90u64..95)
            | ChunkRanges::chunks(200u64..300)
            | ChunkRanges::last_chunk();
        get(&[(other, all()), (small, parts.clone())])
            .await
            .unwrap();
        let went = sent_past(log, "one", sent).await - sent;
        assert_eq!(went, 8 * CHUNK + 672, "as the node counted them");
        sent += went;
        get(&[(small, parts), (other, all())]).await.unwrap();
        assert_eq!(sent_past(log, "one", sent).await, sent + went, "as asked");
        sent += went;

        // The peer goes away in the second file: the first one counts in full.
        let mut cut = Box::pin(get(&[(small, all()), (big, all())]).stream());
        while let Some(GetProgressItem::Progress(got)) = cut.next().await {
            if got > SMALL {
                break;
            }
        }
        drop(cut);
        conn.close(0u32.into(), b"enough");
        let two = sent_past(log, "two", 0).await;
        assert!(two < BIG, "{two}");
        assert_eq!(log.bytes("one"), sent + SMALL);

        let _ = tokio::join!(seeder.close(), peer.close());
    }

    #[test]
    fn a_list_counts_when_the_request_ends() {
        let log = SentLog::default();
        let [a, b, other] = [b"a", b"b", b"c"].map(Hash::new);
        log.seeded("1", &[a]);
        log.seeded("2", &[b]);
        let counted = || (log.bytes("1"), log.bytes("2"));
        let begin = |files: &mut Files, begun: &[(Hash, u64)]| {
            for (index, &(hash, size)) in (0..).zip(begun) {
                files.begins(&log, &TransferStarted { index, hash, size });
                assert_eq!(counted(), (0, 0), "not while it goes on");
            }
        };
        let list = || Files::new(ChunkRangesSeq::from_ranges_infinite([ChunkRanges::all()]));

        // Cut short in its last file, of which 5 bytes went out.
        let mut files = list();
        begin(&mut files, &[(a, 10), (other, 40), (b, 20), (a, 30)]);
        files.ends(&log, 75);
        assert_eq!(counted(), (15, 20));

        // Cut short before its first file.
        list().ends(&log, 0);
        assert_eq!(counted(), (15, 20));
    }

    #[test]
    fn the_bytes_of_a_part() {
        let of = |parts: ChunkRanges, chunks: u64| bytes_of(&parts, chunks * CHUNK) / CHUNK;
        let part = |from: u64, to: u64| ChunkRanges::chunks(from..to);
        assert_eq!(of(ChunkRanges::empty(), 7), 0);
        assert_eq!(of(ChunkRanges::all(), 7), 7);
        assert_eq!(of(ChunkRanges::all(), 0), 0);
        assert_eq!(of(part(2, 5), 7), 3);
        assert_eq!(of(part(2, 50), 7), 5);
        assert_eq!(of(part(0, 6) | part(7, 10), 7), 7, "the last one too");
        assert_eq!(of(part(0, 5) | part(7, 10), 7), 6);
        assert_eq!(of(part(0, 5) | part(7, 8) | part(9, 10), 7), 6, "once");
        assert_eq!(of(ChunkRanges::last_chunk(), 7), 1);
        assert_eq!(bytes_of(&ChunkRanges::all(), 1500), 1500);
        assert_eq!(bytes_of(&part(1, 2), 1500), 476);
        assert_eq!(bytes_of(&part(1, u64::MAX), u64::MAX), u64::MAX - CHUNK);
    }

    #[test]
    fn a_request_counts_for_a_video_while_it_is_seeded() {
        let log = SentLog::default();
        let [a, b, both, other] = [b"a", b"b", b"c", b"d"].map(Hash::new);
        log.seeded("1", &[a, both, a]);
        log.seeded("2", &[both, b]);
        assert_eq!(log.video_of(&a).as_deref(), Some("1"));
        assert_eq!(log.video_of(&b).as_deref(), Some("2"));
        assert_eq!(log.video_of(&both).as_deref(), Some("1"), "one of them");
        assert_eq!(log.video_of(&other), None);

        log.add("1", 5);
        log.add("1", u64::MAX);
        log.add("never seeded", 5);
        assert_eq!((log.bytes("1"), log.bytes("2")), (u64::MAX, 0));
        assert_eq!(log.bytes("never seeded"), 0);

        log.unseeded("1");
        assert_eq!(log.video_of(&a), None);
        assert_eq!(log.video_of(&both).as_deref(), Some("2"));
        assert_eq!(log.bytes("1"), u64::MAX, "its count stays");
        log.seeded("1", &[a]);
        assert_eq!(log.bytes("1"), u64::MAX, "and goes on when it is resumed");
    }
}
