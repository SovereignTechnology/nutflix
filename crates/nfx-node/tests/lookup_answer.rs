//! NFX-17 §3 end to end: a seeder answers a viewer's ask through a real scoped relay.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::Arc;
use std::time::{Duration, Instant};

use n0_future::StreamExt as _;
use nfx_node::lookup::Answerer;
use nfx_node::nostr::sign_beacon;
use nfx_node::relay::{MayAdmit, ScopedRelay};
use nfx_node::relay_share::RelayShare;
use nfx_node::unix_now;
use nfx_proto::beacon::{BeaconContent, Chunks, Endpoint};
use nfx_proto::event::Event;
use nfx_proto::lookup::{self, KIND_LOOKUP, Parsed};
use nfx_proto::manifest::Manifest;
use nostr_sdk::prelude as ns;
use serde_json::Value;

const WAIT: Duration = Duration::from_secs(15);

#[tokio::test(flavor = "multi_thread")]
async fn a_seeder_answers_an_ask_at_once_and_only_for_what_it_announces() {
    let v: Value =
        serde_json::from_str(include_str!("../../../spec/test-vectors/manifest.json")).unwrap();
    let event: Event = serde_json::from_value(v["event"].clone()).unwrap();
    let manifest = Manifest::from_event(&event).unwrap();
    let seeder = ns::Keys::parse(v["secret_keys_DO_NOT_USE"]["seeder"].as_str().unwrap()).unwrap();
    let a = manifest.a_tag();
    let net = manifest.addr.namespace().clone();

    let may = MayAdmit {
        seeder_lookup: true,
        ..MayAdmit::default()
    };
    let relay = Arc::new(ScopedRelay::admitting(std::slice::from_ref(&net), None, may).unwrap());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(relay.clone().serve(listener));

    let content = BeaconContent {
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
    };
    let beacon = sign_beacon(&seeder, &a, &content, unix_now(), 60)
        .await
        .unwrap();
    let answerer = Answerer::start(
        std::slice::from_ref(&url),
        seeder.secret_key().to_secret_bytes(),
        Arc::new(RelayShare::new(Duration::from_secs(30), [])),
    )
    .await
    .unwrap();
    answerer.serve(&a, beacon.clone(), content);

    let viewer = ns::Client::default();
    viewer.add_relay(url.as_str()).await.unwrap();
    viewer.connect().and_wait(WAIT).await;
    let asker = [31u8; 32];
    let first = lookup::ask(&asker, &a, unix_now()).unwrap();
    let mut notes = viewer.notifications();
    viewer
        .subscribe(
            ns::Filter::new()
                .kind(ns::Kind::from(KIND_LOOKUP))
                .custom_tag(ns::SingleLetterTag::LOWERCASE_P, first.pubkey.as_str()),
        )
        .await
        .unwrap();

    // The seeder subscribes within its check interval. Ask until it has, as a viewer re-asks.
    let started = Instant::now();
    let told = tokio::time::timeout(WAIT, async {
        let mut at = unix_now();
        loop {
            let ask = lookup::ask(&asker, &a, at).unwrap();
            let sent = ns::Event::from_json(serde_json::to_string(&ask).unwrap()).unwrap();
            let _ = viewer.send_event(&sent).await;
            let heard = tokio::time::timeout(Duration::from_secs(3), async {
                loop {
                    match notes.next().await {
                        Some(ns::ClientNotification::Event { event, .. }) => {
                            return Some(*event);
                        }
                        Some(_) => {}
                        None => return None,
                    }
                }
            })
            .await;
            if let Ok(Some(event)) = heard {
                return event;
            }
            at = unix_now().max(at + 1);
        }
    })
    .await
    .expect("an answer");
    assert!(started.elapsed() < WAIT);

    let told: Event = serde_json::from_str(&told.as_json()).unwrap();
    let Parsed::Tell(tell) = lookup::read(&told, unix_now()).unwrap() else {
        panic!("a tell")
    };
    assert_eq!(tell.asker, first.pubkey, "addressed to the ask's signer");
    assert_eq!(tell.seeder, seeder.public_key().to_hex());
    assert_eq!(tell.event, beacon, "the beacon it announced");

    // Once it stops announcing the video, it stops answering for it.
    answerer.forget(&a);
    let other = [32u8; 32];
    let ask = lookup::ask(&other, &a, unix_now()).unwrap();
    let mut quiet = viewer.notifications();
    viewer
        .subscribe(
            ns::Filter::new()
                .kind(ns::Kind::from(KIND_LOOKUP))
                .custom_tag(ns::SingleLetterTag::LOWERCASE_P, ask.pubkey.as_str()),
        )
        .await
        .unwrap();
    let sent = ns::Event::from_json(serde_json::to_string(&ask).unwrap()).unwrap();
    viewer.send_event(&sent).await.unwrap();
    let answered = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            match quiet.next().await {
                Some(ns::ClientNotification::Event { event, .. })
                    if event
                        .tags
                        .iter()
                        .any(|t| t.kind() == "p" && t.content() == Some(ask.pubkey.as_str())) =>
                {
                    return;
                }
                Some(_) => {}
                None => return,
            }
        }
    })
    .await;
    assert!(answered.is_err(), "no answer for a video it dropped");

    answerer.shutdown().await;
    viewer.shutdown().await;
    relay.shutdown();
    server.abort();
}

/// NFX-17 §3: a seeder's tells come out of its share of each relay (NFX-03 §7), with its
/// beacons. No room means no tell, and a relay that asked it to slow down gets none until it
/// accepts again.
#[tokio::test(flavor = "multi_thread")]
async fn tells_stay_within_the_relays_share_and_pause_when_asked_to() {
    let v: Value =
        serde_json::from_str(include_str!("../../../spec/test-vectors/manifest.json")).unwrap();
    let event: Event = serde_json::from_value(v["event"].clone()).unwrap();
    let manifest = Manifest::from_event(&event).unwrap();
    let seeder = ns::Keys::parse(v["secret_keys_DO_NOT_USE"]["seeder"].as_str().unwrap()).unwrap();
    let a = manifest.a_tag();
    let net = manifest.addr.namespace().clone();

    let may = MayAdmit {
        seeder_lookup: true,
        ..MayAdmit::default()
    };
    let relay = Arc::new(ScopedRelay::admitting(std::slice::from_ref(&net), None, may).unwrap());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(relay.clone().serve(listener));

    let content = BeaconContent {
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
    };
    let beacon = sign_beacon(&seeder, &a, &content, unix_now(), 60)
        .await
        .unwrap();
    let share = Arc::new(RelayShare::new(Duration::from_secs(30), []));
    let answerer = Answerer::start(
        std::slice::from_ref(&url),
        seeder.secret_key().to_secret_bytes(),
        share.clone(),
    )
    .await
    .unwrap();
    answerer.serve(&a, beacon, content);

    let viewer = ns::Client::default();
    viewer.add_relay(url.as_str()).await.unwrap();
    viewer.connect().and_wait(WAIT).await;
    let now = tokio::time::Instant::now;

    // A first answer: the seeder has subscribed.
    assert!(heard(&viewer, &a, 1, WAIT).await, "a first answer");
    // The viewer can hear a tell before its seeder reads the relay's OK, and that OK would end
    // the pause set next.
    tokio::time::sleep(Duration::from_secs(1)).await;

    // A relay that answered `rate-limited:` gets no tell while the pause runs.
    share.answered(&url, Err("rate-limited: slow down"), now());
    assert!(
        !heard(&viewer, &a, 2, Duration::from_secs(4)).await,
        "no tell while paused"
    );

    // An acceptance ends the pause.
    share.answered(&url, Ok(()), now());
    assert!(heard(&viewer, &a, 3, WAIT).await, "answers again");

    // No room left in the share: no tell.
    while share.tell(&url, now()) {}
    assert!(
        !heard(&viewer, &a, 4, Duration::from_secs(4)).await,
        "no tell without room"
    );
    server.abort();
}

/// A relay that refuses a tell with `rate-limited:` is paused for this key's beacons too.
#[tokio::test(flavor = "multi_thread")]
async fn a_refused_tell_pauses_the_relay_for_beacons_too() {
    let v: Value =
        serde_json::from_str(include_str!("../../../spec/test-vectors/manifest.json")).unwrap();
    let event: Event = serde_json::from_value(v["event"].clone()).unwrap();
    let manifest = Manifest::from_event(&event).unwrap();
    let seeder = ns::Keys::parse(v["secret_keys_DO_NOT_USE"]["seeder"].as_str().unwrap()).unwrap();
    let a = manifest.a_tag();
    let content = BeaconContent {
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
    };
    let beacon = sign_beacon(&seeder, &a, &content, unix_now(), 60)
        .await
        .unwrap();

    // It refuses every event a client sends; the asks are handed to its subscribers directly.
    let relay = ns::LocalRelay::builder()
        .rate_limit(ns::RateLimit {
            max_reqs: 500,
            notes_per_minute: 0,
        })
        .build();
    relay.run().await.unwrap();
    let url = relay.url().await.to_string();
    let share = Arc::new(RelayShare::new(Duration::from_secs(30), []));
    let answerer = Answerer::start(
        std::slice::from_ref(&url),
        seeder.secret_key().to_secret_bytes(),
        share.clone(),
    )
    .await
    .unwrap();
    answerer.serve(&a, beacon, content);

    let paused = |probe: u8| {
        share
            .beacon(
                &format!("probe-{probe}"),
                1,
                std::slice::from_ref(&url),
                tokio::time::Instant::now(),
            )
            .paused
    };
    assert_eq!(paused(0), 0, "nothing refused yet");
    let mut asked = 0;
    tokio::time::timeout(WAIT, async {
        loop {
            asked += 1;
            let ask = lookup::ask(&[60 + asked; 32], &a, unix_now()).unwrap();
            let ask = ns::Event::from_json(serde_json::to_string(&ask).unwrap()).unwrap();
            relay.notify_event(ask);
            tokio::time::sleep(Duration::from_secs(1)).await;
            if paused(asked) == 1 {
                return;
            }
        }
    })
    .await
    .expect("the refusal of a tell pauses the relay");
    answerer.shutdown().await;
}

/// Ask for `a` as a key of its own per `n`, re-asking every 2 s as a viewer does, and say
/// whether a tell addressed to that key arrives within `within`.
async fn heard(viewer: &ns::Client, a: &str, n: u8, within: Duration) -> bool {
    let asker = [40 + n; 32];
    let first = lookup::ask(&asker, a, unix_now()).unwrap();
    let mut notes = viewer.notifications();
    viewer
        .subscribe(
            ns::Filter::new()
                .kind(ns::Kind::from(KIND_LOOKUP))
                .custom_tag(ns::SingleLetterTag::LOWERCASE_P, first.pubkey.as_str()),
        )
        .await
        .unwrap();
    let to = first.pubkey.clone();
    tokio::time::timeout(within, async {
        let mut at = unix_now();
        loop {
            let ask = lookup::ask(&asker, a, at).unwrap();
            let sent = ns::Event::from_json(serde_json::to_string(&ask).unwrap()).unwrap();
            let _ = viewer.send_event(&sent).await;
            let got = tokio::time::timeout(Duration::from_secs(2), async {
                loop {
                    match notes.next().await {
                        Some(ns::ClientNotification::Event { event, .. })
                            if event
                                .tags
                                .iter()
                                .any(|t| t.kind() == "p" && t.content() == Some(to.as_str())) =>
                        {
                            return true;
                        }
                        Some(_) => {}
                        None => return false,
                    }
                }
            })
            .await;
            if got == Ok(true) {
                return true;
            }
            at = unix_now().max(at + 1);
        }
    })
    .await
    .unwrap_or(false)
}
