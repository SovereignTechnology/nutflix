//! What this node sent of each video it seeds, over iroh: the payload bytes of every request
//! another node made for one of its files or collections, counted when the request ends, whole
//! or cut short. What browsers fetch (the bridge and the mesh) and what the local gateway plays
//! is not in it.
//!
//! The counts are held in memory alone and start at 0 with the node. They say how much went
//! out, never to whom: nothing about the peer is kept. Counting never holds a transfer up or
//! refuses one ([`iroh_blobs`] is asked for notifications, not for decisions).

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use iroh_blobs::Hash;
use iroh_blobs::provider::events::{
    EventMask, EventSender, ProviderMessage, RequestMode, RequestUpdate,
};

/// Requests not yet looked at. Looking takes no waiting, so the queue is short.
const QUEUE: usize = 64;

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

    /// The video a request for `hashes` is about: the first seeded one that has any of them. A
    /// file that several videos share counts for one of them.
    fn video_of(&self, hashes: &[Hash]) -> Option<String> {
        let videos = self.videos();
        hashes.iter().map(start).find_map(|h| {
            videos
                .iter()
                .find(|(_, v)| v.blobs.binary_search(&h).is_ok())
                .map(|(root, _)| root.clone())
        })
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
                let (root, mut updates) = match request {
                    ProviderMessage::GetRequestReceivedNotify(r) => {
                        (log.video_of(&[r.inner.request.hash]), r.rx)
                    }
                    ProviderMessage::GetManyRequestReceivedNotify(r) => {
                        (log.video_of(&r.inner.request.hashes), r.rx)
                    }
                    _ => continue,
                };
                let Some(root) = root else {
                    continue;
                };
                let log = Arc::clone(&log);
                tokio::spawn(async move {
                    while let Ok(Some(update)) = updates.recv().await {
                        let stats = match update {
                            RequestUpdate::Completed(end) => end.stats,
                            RequestUpdate::Aborted(end) => end.stats,
                            RequestUpdate::Started(_) | RequestUpdate::Progress(_) => continue,
                        };
                        log.add(&root, stats.payload_bytes_sent);
                    }
                });
            }
        });
        events
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use std::net::{Ipv4Addr, SocketAddr};
    use std::time::Duration;

    use iroh::{EndpointAddr, TransportAddr};
    use iroh_blobs::protocol::GetRequest;
    use n0_future::StreamExt as _;

    use super::*;
    use crate::node::{Node, NodeConfig};

    async fn node() -> Node {
        Node::spawn(NodeConfig {
            no_portmapper: true,
            ..NodeConfig::default()
        })
        .await
        .unwrap()
    }

    /// Once `log` has more than `past` bytes for "video", how many.
    async fn sent_past(log: &SentLog, past: u64) -> u64 {
        tokio::time::timeout(Duration::from_secs(20), async {
            while log.bytes("video") <= past {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("counted");
        log.bytes("video")
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_request_counts_what_went_out_whole_or_cut_short() {
        const BIG: u64 = 64 << 20;
        let (seeder, peer) = (node().await, node().await);
        let mut held = Vec::new();
        for (byte, size) in [(1, 70_000), (2, 100_000), (3, BIG)] {
            let bytes = vec![byte; usize::try_from(size).unwrap()];
            held.push(seeder.blobs().add_bytes(bytes).temp_tag().await.unwrap());
        }
        let [other, small, big] = [&held[0], &held[1], &held[2]].map(|t| t.hash());
        seeder.sent().seeded("video", &[small, big]);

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
        let get = |hash| {
            let request = GetRequest::blob(hash);
            peer.blobs().remote().execute_get(conn.clone(), request)
        };

        get(other).await.unwrap();
        get(small).await.unwrap();
        assert_eq!(sent_past(seeder.sent(), 0).await, 100_000);

        // The peer goes away with the first bytes of the big one.
        let mut cut = Box::pin(get(big).stream());
        cut.next().await.unwrap();
        drop(cut);
        conn.close(0u32.into(), b"enough");
        let sent = sent_past(seeder.sent(), 100_000).await - 100_000;
        assert!(sent < BIG, "{sent}");

        let _ = tokio::join!(seeder.close(), peer.close());
    }

    #[test]
    fn a_request_counts_for_a_video_while_it_is_seeded() {
        let log = SentLog::default();
        let [a, b, both, other] = [b"a", b"b", b"c", b"d"].map(Hash::new);
        log.seeded("1", &[a, both, a]);
        log.seeded("2", &[both, b]);
        assert_eq!(log.video_of(&[a]).as_deref(), Some("1"));
        assert_eq!(log.video_of(&[b]).as_deref(), Some("2"));
        assert_eq!(log.video_of(&[both]).as_deref(), Some("1"), "one of them");
        assert_eq!(log.video_of(&[other, b]).as_deref(), Some("2"));
        assert_eq!(log.video_of(&[other]), None);
        assert_eq!(log.video_of(&[]), None);

        log.add("1", 5);
        log.add("1", u64::MAX);
        log.add("never seeded", 5);
        assert_eq!((log.bytes("1"), log.bytes("2")), (u64::MAX, 0));
        assert_eq!(log.bytes("never seeded"), 0);

        log.unseeded("1");
        assert_eq!(log.video_of(&[a]), None);
        assert_eq!(log.video_of(&[both]).as_deref(), Some("2"));
        assert_eq!(log.bytes("1"), u64::MAX, "its count stays");
        log.seeded("1", &[a]);
        assert_eq!(log.bytes("1"), u64::MAX, "and goes on when it is resumed");
    }
}
