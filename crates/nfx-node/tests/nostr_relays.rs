//! Manifests and beacons through a real Nostr relay (nostr-sdk's in-process relay).

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;
#[path = "../../nutflixd/tests/common/ports.rs"]
mod ports;

use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use nfx_node::nostr::{
    BeaconWatch, ManifestQuery, Relays, sign_beacon, sign_deletion, sign_manifest,
};
use nfx_node::unix_now;
use nfx_proto::Verified;
use nfx_proto::beacon::{BeaconContent, Chunks, Endpoint};
use nfx_proto::event::Event;
use nfx_proto::manifest::Manifest;
use nostr_sdk::prelude::{
    EventBuilder, Filter, FinalizeEvent as _, Keys, Kind, LocalRelay, MachineReadablePrefix,
    MockRelay, QueryPolicy, QueryPolicyResult, Tag, Timestamp,
};
use serde_json::Value;

const WAIT: Duration = Duration::from_secs(10);

fn vector() -> (Verified<Manifest>, Keys, Keys) {
    let v: Value =
        serde_json::from_str(include_str!("../../../spec/test-vectors/manifest.json")).unwrap();
    let event: Event = serde_json::from_value(v["event"].clone()).unwrap();
    let keys = |who: &str| Keys::parse(v["secret_keys_DO_NOT_USE"][who].as_str().unwrap()).unwrap();
    (
        Manifest::from_event(&event).unwrap(),
        keys("creator"),
        keys("seeder"),
    )
}

fn content(manifest: &Manifest) -> BeaconContent {
    BeaconContent {
        v: 1,
        video: manifest.addr.clone(),
        endpoints: vec![Endpoint::Https {
            url: "https://seed.example/nfx".into(),
            renditions: vec![],
        }],
        skipped: vec![],
        chunks: Chunks::All,
        price_hint: 0,
        accepts_mints: vec![],
        free: true,
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn manifests_and_beacons_round_trip_through_a_relay() {
    let relay = MockRelay::run().await.unwrap();
    let url = relay.url().await.to_string();
    let (vector, creator, seeder) = vector();

    let publisher = Relays::connect(std::slice::from_ref(&url), WAIT)
        .await
        .unwrap();
    let reader = Relays::connect(std::slice::from_ref(&url), WAIT)
        .await
        .unwrap();

    // Two revisions of one manifest: readers see only the newer.
    let now = unix_now();
    let (first, _) = sign_manifest(&creator, &vector, now - 60).await.unwrap();
    let revised = Manifest {
        title: "Salt Flats at Dusk (director's cut)".into(),
        ..vector.clone().into_inner()
    };
    let (second, second_parsed) = sign_manifest(&creator, &revised, now - 30).await.unwrap();
    assert_eq!(publisher.publish(&first).await.unwrap(), 1);
    assert_eq!(publisher.publish(&second).await.unwrap(), 1);

    // A kind-38504 event on the same namespace that fails NFX-02 (no `root`): a relay
    // stores it, readers drop it.
    let broken = EventBuilder::new(Kind::from(38504u16), "")
        .tags([
            Tag::parse(["d", "nfx:mainnet:1:broken"]).unwrap(),
            Tag::parse(["n", "nfx:mainnet:1"]).unwrap(),
            Tag::parse(["title", "x"]).unwrap(),
        ])
        .custom_created_at(Timestamp::from(now))
        .finalize(&creator)
        .unwrap();
    let broken: Event = serde_json::from_str(&broken.as_json()).unwrap();
    assert_eq!(publisher.publish(&broken).await.unwrap(), 1);

    let query = ManifestQuery {
        namespace: vector.addr.namespace().clone(),
        authors: vec![creator.public_key().to_hex()],
        videos: vec![],
    };
    // A manifest dated beyond the clock-skew window is ignored by readers. (It sits at its
    // own address here: a stock relay keeps only the newest revision per address, so a
    // creator who future-dates a revision hides the video from readers until then; scoped
    // relays refuse such events outright.)
    let future = Manifest {
        addr: nfx_proto::namespace::VideoAddr::new(
            vector.addr.namespace().clone(),
            "salt-flats-future",
        )
        .unwrap(),
        ..vector.clone().into_inner()
    };
    let (future, _) = sign_manifest(&creator, &future, now + 3600).await.unwrap();
    assert_eq!(publisher.publish(&future).await.unwrap(), 1);

    let found = reader.manifests(&query, WAIT).await.unwrap();
    assert_eq!(found, vec![second_parsed.clone()]);
    let by_video = ManifestQuery {
        authors: vec![],
        videos: vec![vector.addr.clone()],
        ..query.clone()
    };
    assert_eq!(reader.manifests(&by_video, WAIT).await.unwrap(), found);
    let stranger = ManifestQuery {
        authors: vec![seeder.public_key().to_hex()],
        ..query
    };
    assert!(reader.manifests(&stranger, WAIT).await.unwrap().is_empty());

    // Beacons: the reader watches the manifest's address; the seeder announces until the
    // subscription is live (a beacon is ephemeral, so one sent before the REQ is gone).
    let manifest = second_parsed;
    let mut watch = reader
        .watch_beacons(manifest.addr.namespace(), &[manifest.a_tag()])
        .await
        .unwrap();
    let first_seen = tokio::time::timeout(WAIT, async {
        loop {
            publisher
                .announce(&seeder, &manifest, &content(&manifest))
                .await
                .unwrap();
            if let Ok(Some(b)) =
                tokio::time::timeout(Duration::from_millis(300), watch.next()).await
            {
                break b;
            }
        }
    })
    .await
    .unwrap();
    assert!(first_seen.serves(&manifest));
    assert_eq!(first_seen.seeder, seeder.public_key().to_hex());
    assert_eq!(first_seen.content, content(&manifest));

    // Older than what the table holds: skipped (NFX-03 §2). Newer: delivered.
    let t = first_seen.created_at;
    for at in [t - 30, t + 1] {
        let ev = sign_beacon(&seeder, &manifest.a_tag(), &content(&manifest), at, 120)
            .await
            .unwrap();
        publisher.publish(&ev).await.unwrap();
    }
    let next = tokio::time::timeout(WAIT, watch.next())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(next.created_at, t + 1);
    assert_eq!(watch.rejected, 0);
    assert_eq!(watch.live(unix_now()).len(), 1);
    assert!(
        watch.live(t + 1 + 120).is_empty(),
        "expired beacons leave the table"
    );

    // An empty watch list is refused (relays disagree on what `#a: []` means).
    assert!(
        reader
            .watch_beacons(manifest.addr.namespace(), &[])
            .await
            .is_err()
    );

    // Out-of-range TTLs are refused before signing.
    for ttl in [59, 121] {
        assert!(
            sign_beacon(&seeder, &manifest.a_tag(), &content(&manifest), t, ttl)
                .await
                .is_err()
        );
    }

    publisher.shutdown().await;
    reader.shutdown().await;
}

/// Two watches of one video's beacons on one client each hear its beacons: nostr-sdk
/// notifies an event's first copy once, under whichever subscription it came on, so a
/// watch begun while another is open (or not yet closed) must read its own copies. A
/// watch dropped meanwhile changes nothing for the others.
#[tokio::test(flavor = "multi_thread")]
async fn every_watch_on_one_client_hears_each_beacon() {
    let relay = MockRelay::run().await.unwrap();
    let url = relay.url().await.to_string();
    let (manifest, _, seeder) = vector();
    let publisher = Relays::connect(std::slice::from_ref(&url), WAIT)
        .await
        .unwrap();
    let reader = Relays::connect(std::slice::from_ref(&url), WAIT)
        .await
        .unwrap();
    let (namespace, a) = (manifest.addr.namespace(), [manifest.a_tag()]);
    let dropped = reader.watch_beacons(namespace, &a).await.unwrap();
    let mut first = reader.watch_beacons(namespace, &a).await.unwrap();
    drop(dropped);
    let mut second = reader.watch_beacons(namespace, &a).await.unwrap();

    // Announced until both have heard one (a beacon sent before a REQ is gone).
    let (mut heard_first, mut heard_second) = (None, None);
    tokio::time::timeout(WAIT, async {
        while heard_first.is_none() || heard_second.is_none() {
            publisher
                .announce(&seeder, &manifest, &content(&manifest))
                .await
                .unwrap();
            let wait = Duration::from_millis(300);
            for (watch, heard) in [
                (&mut first, &mut heard_first),
                (&mut second, &mut heard_second),
            ] {
                if heard.is_none()
                    && let Ok(Some(beacon)) = tokio::time::timeout(wait, watch.next()).await
                {
                    *heard = Some(beacon);
                }
            }
        }
    })
    .await
    .expect("each watch hears a beacon");
    for beacon in [heard_first.unwrap(), heard_second.unwrap()] {
        assert!(beacon.serves(&manifest));
        assert_eq!(beacon.seeder, seeder.public_key().to_hex());
    }
    assert_eq!((first.rejected, second.rejected), (0, 0));

    publisher.shutdown().await;
    reader.shutdown().await;
}

/// Announces `manifest` on `publisher`'s relay until `watch` hears it (a beacon sent before a
/// subscription is gone), for at most `limit`: whether it did.
async fn hears(
    watch: &mut BeaconWatch,
    publisher: &Relays,
    manifest: &Verified<Manifest>,
    seeder: &Keys,
    limit: Duration,
) -> bool {
    let heard = tokio::time::timeout(limit, async {
        loop {
            publisher
                .announce(seeder, manifest, &content(manifest))
                .await
                .unwrap();
            let wait = Duration::from_secs(1);
            if let Ok(Some(beacon)) = tokio::time::timeout(wait, watch.next()).await {
                return beacon.serves(manifest);
            }
        }
    });
    heard.await.unwrap_or(false)
}

/// A node may start in the middle of an outage: the watch it begins then hears each relay that
/// comes up later, whether another was up or none was.
#[tokio::test(flavor = "multi_thread")]
async fn a_watch_hears_a_relay_that_comes_up_after_it_began() {
    let (manifest, _, seeder) = vector();
    let (namespace, a) = (manifest.addr.namespace(), [manifest.a_tag()]);
    let up = MockRelay::run().await.unwrap();
    let port = ports::free_port();
    let late = format!("ws://127.0.0.1:{port}");
    let short = Duration::from_millis(500);
    let alone = Relays::connect(std::slice::from_ref(&late), short)
        .await
        .unwrap();
    let beside = Relays::connect(&[up.url().await.to_string(), late.clone()], short)
        .await
        .unwrap();
    assert_eq!((alone.connected().await, beside.connected().await), (0, 1));
    let mut alone_watch = alone.follow_beacons(namespace, &a).unwrap();
    let mut beside_watch = beside.watch_beacons(namespace, &a).await.unwrap();
    // Both ask the relays that are up, and go on when one is not.
    for watch in [&mut alone_watch, &mut beside_watch] {
        assert!(tokio::time::timeout(short, watch.next()).await.is_err());
    }

    let relay = LocalRelay::builder().port(port).build();
    relay.run().await.unwrap();
    let publisher = Relays::connect(std::slice::from_ref(&late), WAIT)
        .await
        .unwrap();
    // nostr-sdk tries a relay it could not reach again after about 10 s, then 20 s.
    let limit = Duration::from_secs(60);
    let (alone_heard, beside_heard) = tokio::join!(
        hears(&mut alone_watch, &publisher, &manifest, &seeder, limit),
        hears(&mut beside_watch, &publisher, &manifest, &seeder, limit),
    );
    assert!(alone_heard, "the only relay, up late");
    assert!(beside_heard, "a relay up late, beside one that was up");

    for relays in [publisher, alone, beside] {
        relays.shutdown().await;
    }
}

/// Refuses the first subscription it gets.
#[derive(Debug)]
struct RefusesTheFirst {
    why: MachineReadablePrefix,
    asked: Arc<AtomicUsize>,
}

impl QueryPolicy for RefusesTheFirst {
    fn admit_query<'a>(
        &'a self,
        _query: &'a mut Filter,
        _addr: &'a SocketAddr,
    ) -> Pin<Box<dyn Future<Output = QueryPolicyResult> + Send + 'a>> {
        let first = self.asked.fetch_add(1, Ordering::SeqCst) == 0;
        Box::pin(async move {
            if first {
                QueryPolicyResult::reject(self.why.clone(), "not now")
            } else {
                QueryPolicyResult::Accept
            }
        })
    }
}

/// A relay that closes a watch's subscription gets it again, whatever its reason: nostr-sdk
/// drops one closed with most of them, and keeps one closed with `rate-limited:` without ever
/// sending it again.
#[tokio::test(flavor = "multi_thread")]
async fn a_relay_that_closed_a_watch_s_subscription_gets_it_again() {
    let (manifest, _, seeder) = vector();
    let heard_after = async |why: MachineReadablePrefix| {
        let asked = Arc::new(AtomicUsize::new(0));
        let policy = RefusesTheFirst {
            why,
            asked: asked.clone(),
        };
        let relay = common::run_local_relay(LocalRelay::builder().query_policy(policy)).await;
        let url = relay.url().await.to_string();
        let reader = Relays::connect(std::slice::from_ref(&url), WAIT)
            .await
            .unwrap();
        let publisher = Relays::connect(std::slice::from_ref(&url), WAIT)
            .await
            .unwrap();
        let mut watch = reader
            .watch_beacons(manifest.addr.namespace(), &[manifest.a_tag()])
            .await
            .unwrap();
        let limit = Duration::from_secs(20);
        let heard = hears(&mut watch, &publisher, &manifest, &seeder, limit).await;
        reader.shutdown().await;
        publisher.shutdown().await;
        (heard, asked.load(Ordering::SeqCst))
    };
    let (blocked, limited) = tokio::join!(
        heard_after(MachineReadablePrefix::Blocked),
        heard_after(MachineReadablePrefix::RateLimited),
    );
    assert_eq!(blocked, (true, 2), "closed with blocked:");
    assert_eq!(limited, (true, 2), "closed with rate-limited:");
}

#[tokio::test(flavor = "multi_thread")]
async fn no_connected_relay_is_an_error_not_an_empty_answer() {
    // Nothing listens on port 1: the client never connects.
    let relays = Relays::connect(
        &["ws://127.0.0.1:1".to_string()],
        Duration::from_millis(500),
    )
    .await
    .unwrap();
    assert_eq!(relays.connected().await, 0);
    let (vector, _, _) = vector();
    let query = ManifestQuery {
        namespace: vector.addr.namespace().clone(),
        authors: vec![],
        videos: vec![],
    };
    let err = relays.manifests(&query, Duration::from_millis(500)).await;
    assert!(err.is_err(), "{err:?}");
    assert!(
        relays
            .watch_beacons(vector.addr.namespace(), &[vector.a_tag()])
            .await
            .is_err()
    );
    relays.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn readers_honour_deletions_even_on_a_relay_that_keeps_the_manifest() {
    // A relay that stores kind 5 but does not apply it (NIP-09 off): the reader alone must
    // drop the deleted revision (NFX-02 §6).
    let db = nostr_memory::MemoryDatabase::builder()
        .process_nip09(false)
        .build();
    let relay =
        common::run_local_relay(nostr_sdk::prelude::LocalRelay::builder().database(db)).await;
    let url = relay.url().await.to_string();
    let (vector, creator, seeder) = vector();
    let client = Relays::connect(std::slice::from_ref(&url), WAIT)
        .await
        .unwrap();
    let now = unix_now();
    let (ev, m) = sign_manifest(&creator, &vector, now - 60).await.unwrap();
    client.publish(&ev).await.unwrap();
    let query = ManifestQuery {
        namespace: vector.addr.namespace().clone(),
        authors: vec![creator.public_key().to_hex()],
        videos: vec![],
    };
    assert_eq!(
        client.manifests(&query, WAIT).await.unwrap(),
        vec![m.clone()]
    );
    assert_eq!(client.deleted(&m, WAIT).await.unwrap(), None);
    assert_eq!(client.latest_deletion(&m, WAIT).await.unwrap(), None);

    // Someone else cannot delete it: not a valid NFX deletion, never counted.
    assert!(
        sign_deletion(&seeder, &[m.a_tag()], now - 30)
            .await
            .is_err()
    );

    let del = sign_deletion(&creator, &[m.a_tag()], now - 30)
        .await
        .unwrap();
    client.publish(&del).await.unwrap();
    assert!(
        client.manifests(&query, WAIT).await.unwrap().is_empty(),
        "deleted"
    );
    assert_eq!(client.deleted(&m, WAIT).await.unwrap(), Some(now - 30));
    // Of two deletions, the latest says how far the withdrawal reaches (NFX-02 §6): a later
    // revision the caller holds is withdrawn too when that one covers it.
    let del = sign_deletion(&creator, &[m.a_tag()], now - 20)
        .await
        .unwrap();
    client.publish(&del).await.unwrap();
    assert_eq!(client.deleted(&m, WAIT).await.unwrap(), Some(now - 20));

    // A later revision republishes the video (NIP-09).
    let (ev, back) = sign_manifest(&creator, &vector, now - 10).await.unwrap();
    client.publish(&ev).await.unwrap();
    assert_eq!(
        client.manifests(&query, WAIT).await.unwrap(),
        vec![back.clone()]
    );
    assert_eq!(client.deleted(&back, WAIT).await.unwrap(), None);
    // The address's latest deletion is still there, older than this revision: it withdraws
    // the revisions before it, never this one.
    assert_eq!(
        client.latest_deletion(&back, WAIT).await.unwrap(),
        Some(now - 20)
    );
    client.shutdown().await;
    relay.shutdown();
}

/// A bounded read of a creator's videos reads a deletion per address: many deletions of one
/// video, sent first, never leave another's unread (each counts only when it withdraws an
/// address none before did). A read that stops at its cap says so.
#[tokio::test(flavor = "multi_thread")]
async fn a_bounded_read_settles_every_address_and_says_when_it_stopped_at_its_cap() {
    let db = nostr_memory::MemoryDatabase::builder()
        .process_nip09(false)
        .build();
    let relay =
        common::run_local_relay(nostr_sdk::prelude::LocalRelay::builder().database(db)).await;
    let url = relay.url().await.to_string();
    let (vector, creator, _) = vector();
    let client = Relays::connect(std::slice::from_ref(&url), WAIT)
        .await
        .unwrap();
    let now = unix_now();
    let at = |id: &str| Manifest {
        addr: nfx_proto::namespace::VideoAddr::new(vector.addr.namespace().clone(), id).unwrap(),
        ..vector.clone().into_inner()
    };
    let (x, y, z) = (
        vector.clone().into_inner(),
        at("salt-flats-y"),
        at("salt-flats-z"),
    );
    for m in [&x, &y] {
        let (ev, _) = sign_manifest(&creator, m, now - 100).await.unwrap();
        client.publish(&ev).await.unwrap();
    }
    // Five deletions of X, newer than Y's, so a relay sends them first.
    for i in 0..5 {
        let del = sign_deletion(&creator, &[x.a_tag()], now - 50 + i)
            .await
            .unwrap();
        client.publish(&del).await.unwrap();
    }
    let del = sign_deletion(&creator, &[y.a_tag()], now - 90)
        .await
        .unwrap();
    client.publish(&del).await.unwrap();
    let query = ManifestQuery {
        namespace: vector.addr.namespace().clone(),
        authors: vec![creator.public_key().to_hex()],
        videos: vec![],
    };
    let read = client.manifests_at_most(&query, WAIT, 2).await.unwrap();
    assert!(
        read.manifests.is_empty(),
        "both withdrawn: {:?}",
        read.manifests
    );
    assert!(!read.incomplete);

    // Three videos and a cap of two: the read stops there, and says so.
    let (ev, z) = sign_manifest(&creator, &z, now - 100).await.unwrap();
    client.publish(&ev).await.unwrap();
    let read = client.manifests_at_most(&query, WAIT, 2).await.unwrap();
    assert!(read.incomplete && read.manifests.len() <= 1, "{read:?}");
    let read = client.manifests_at_most(&query, WAIT, 3).await.unwrap();
    assert!(!read.incomplete);
    assert_eq!(read.manifests, vec![z]);
    client.shutdown().await;
    relay.shutdown();
}

/// A relay's limit counts every event of the creator it sends, one that fails NFX-02 too: a
/// bounded read that got as many as it asked a relay for says it may be incomplete, though
/// validation left no more than its cap. One that got fewer is complete.
#[tokio::test(flavor = "multi_thread")]
async fn a_bounded_read_counts_what_a_relay_sent_not_what_passed() {
    let relay = MockRelay::run().await.unwrap();
    let url = relay.url().await.to_string();
    let (vector, creator, _) = vector();
    let client = Relays::connect(std::slice::from_ref(&url), WAIT)
        .await
        .unwrap();
    let namespace = vector.addr.namespace().clone();
    let now = unix_now();
    // X, Y and Z, oldest first.
    for (at, id) in [
        (now - 30, "salt-flats-x"),
        (now - 20, "salt-flats-y"),
        (now - 10, "salt-flats-z"),
    ] {
        let m = Manifest {
            addr: nfx_proto::namespace::VideoAddr::new(namespace.clone(), id).unwrap(),
            ..vector.clone().into_inner()
        };
        let (ev, _) = sign_manifest(&creator, &m, at).await.unwrap();
        client.publish(&ev).await.unwrap();
    }
    // Newer than all three, the creator's, in the namespace, and no NFX-02 manifest (no `root`).
    let (d, n) = (format!("{namespace}:broken"), namespace.to_string());
    let broken = EventBuilder::new(Kind::from(38504u16), "")
        .tags([
            Tag::parse(["d", d.as_str()]).unwrap(),
            Tag::parse(["n", n.as_str()]).unwrap(),
            Tag::parse(["title", "x"]).unwrap(),
        ])
        .custom_created_at(Timestamp::from(now))
        .finalize(&creator)
        .unwrap();
    let broken: Event = serde_json::from_str(&broken.as_json()).unwrap();
    assert_eq!(client.publish(&broken).await.unwrap(), 1);
    let query = ManifestQuery {
        namespace,
        authors: vec![creator.public_key().to_hex()],
        videos: vec![],
    };
    // A cap of two asks for three: the relay sends the broken one, Z and Y, and X stays unread
    // though only two passed.
    let read = client.manifests_at_most(&query, WAIT, 2).await.unwrap();
    assert!(read.incomplete, "{read:?}");
    assert_eq!(read.manifests.len(), 2, "{read:?}");
    // A cap of four asks for five: the relay sends all four, and the read is complete.
    let read = client.manifests_at_most(&query, WAIT, 4).await.unwrap();
    assert!(!read.incomplete, "{read:?}");
    assert_eq!(read.manifests.len(), 3, "{read:?}");
    client.shutdown().await;
}

/// A relay of one script: it answers a request for manifests with `events`, in that order, then
/// EOSE, and any other request (a deletion check) with EOSE alone. Its URL.
async fn scripted_relay(events: Vec<Value>) -> String {
    use n0_future::{SinkExt as _, StreamExt as _};
    use tungstenite::Message;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        while let Ok((tcp, _)) = listener.accept().await {
            let events = events.clone();
            tokio::spawn(async move {
                let Ok(mut ws) = tokio_tungstenite::accept_async(tcp).await else {
                    return;
                };
                while let Some(Ok(message)) = ws.next().await {
                    let Message::Text(text) = message else {
                        continue;
                    };
                    let Ok(Value::Array(req)) = serde_json::from_str::<Value>(text.as_str()) else {
                        continue;
                    };
                    if req.first().and_then(Value::as_str) != Some("REQ") || req.len() < 2 {
                        continue;
                    }
                    let sub = req[1].clone();
                    let manifests = req[2..].iter().any(|f| {
                        f["kinds"]
                            .as_array()
                            .is_some_and(|k| k.contains(&serde_json::json!(38504)))
                    });
                    if manifests {
                        for e in &events {
                            let sent = serde_json::json!(["EVENT", sub, e]).to_string();
                            if ws.send(Message::text(sent)).await.is_err() {
                                return;
                            }
                        }
                    }
                    let eose = serde_json::json!(["EOSE", sub]).to_string();
                    if ws.send(Message::text(eose)).await.is_err() {
                        return;
                    }
                }
            });
        }
    });
    url
}

/// A bounded read ranks every event it read, the one past its cap too: a relay that sends a
/// video's older revision first, and its newer one as the extra event that tells the read there
/// is more, never has the older one taken for current. An address only that extra event names
/// is past the cap, and left out.
#[tokio::test(flavor = "multi_thread")]
async fn a_bounded_read_never_returns_a_revision_it_read_a_newer_one_of() {
    let (vector, creator, _) = vector();
    let now = unix_now();
    let x = vector.clone().into_inner();
    let y = Manifest {
        addr: nfx_proto::namespace::VideoAddr::new(vector.addr.namespace().clone(), "salt-flats-y")
            .unwrap(),
        ..x.clone()
    };
    let (old, older) = sign_manifest(&creator, &x, now - 100).await.unwrap();
    let (new, newer) = sign_manifest(&creator, &x, now - 50).await.unwrap();
    let (other, _) = sign_manifest(&creator, &y, now - 10).await.unwrap();
    let json = |e: &Event| serde_json::to_value(e).unwrap();
    let query = ManifestQuery {
        namespace: vector.addr.namespace().clone(),
        authors: vec![creator.public_key().to_hex()],
        videos: vec![],
    };

    // A cap of one reads two: X's older revision, then its newer one.
    let url = scripted_relay(vec![json(&old), json(&new)]).await;
    let client = Relays::connect(&[url], WAIT).await.unwrap();
    let read = client.manifests_at_most(&query, WAIT, 1).await.unwrap();
    assert_eq!(read.manifests, vec![newer], "{read:?}");
    assert!(read.incomplete, "it stopped at its cap");
    client.shutdown().await;

    // X's older revision, then Y: Y alone is past the cap, and X is as read.
    let url = scripted_relay(vec![json(&old), json(&other)]).await;
    let client = Relays::connect(&[url], WAIT).await.unwrap();
    let read = client.manifests_at_most(&query, WAIT, 1).await.unwrap();
    assert_eq!(read.manifests, vec![older], "{read:?}");
    assert!(read.incomplete);
    client.shutdown().await;
}
