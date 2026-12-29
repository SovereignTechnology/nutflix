//! `nutflixd` end to end, in one process: a fetcher with an origin and an embedded scoped
//! relay, and a seeder that finds that relay. The fetcher learns the seeder from a
//! verified beacon, fetches over iroh, serves the video over HTTP, and becomes a seeder.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;
#[path = "common/ports.rs"]
mod ports;

use std::collections::BTreeSet;
use std::net::{Ipv4Addr, SocketAddr};
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use base64::Engine as _;
use bytes::Bytes;
use http_body_util::{BodyExt, Empty};
use hyper::{Request, StatusCode};
use hyper_util::rt::TokioIo;
use iroh::RelayUrl;
use nfx_node::nostr::{ManifestQuery, Relays, sign_manifest};
use nfx_node::relay::ScopedRelay;
use nfx_node::store::{ContentStore, FsStore};
use nfx_node::unix_now;
use nfx_proto::Verified;
use nfx_proto::event::Event;
use nfx_proto::hashlist::{HashList, Role};
use nfx_proto::manifest::{License, Manifest};
use nfx_proto::namespace::Namespace;
use nostr_sdk::prelude::Keys;
use nutflixd::daemon::{Config, Daemon, StartError, VideoState, default_state};
use nutflixd::key;
use nutflixd::package::Package;
use nutflixd::publish::{About, publish, sign_package};
use serde_json::Value;

const WAIT: Duration = Duration::from_secs(60);

fn tmp(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("nutflixd-it-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// A test's own directory ([`tmp`]), removed when it is dropped: at the end of the test, or as
/// a failing one unwinds.
struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

impl std::ops::Deref for Scratch {
    type Target = PathBuf;

    fn deref(&self) -> &PathBuf {
        &self.0
    }
}

impl AsRef<Path> for Scratch {
    fn as_ref(&self) -> &Path {
        &self.0
    }
}

fn scratch(name: &str) -> Scratch {
    Scratch(tmp(name))
}

/// The test-vector video as a `nutflix-package` output directory.
fn vector_package(dir: &Path) -> (Event, Verified<Manifest>, HashList) {
    let m: Value =
        serde_json::from_str(include_str!("../../../spec/test-vectors/manifest.json")).unwrap();
    let event: Event = serde_json::from_value(m["event"].clone()).unwrap();
    let manifest = Manifest::from_event(&event).unwrap();
    let hl: Value =
        serde_json::from_str(include_str!("../../../spec/test-vectors/hashlist.json")).unwrap();
    let list: HashList = serde_json::from_value(hl["hashlist"].clone()).unwrap();
    let store = FsStore::open(dir.join("store")).unwrap();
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
    let meta = serde_json::json!({
        "root": manifest.root_hex(),
        "video": manifest.addr.to_string(),
        "segs": manifest.segs,
    });
    std::fs::write(dir.join("nfx.json"), meta.to_string()).unwrap();
    (event, manifest, list)
}

async fn iroh_relay() -> (iroh_relay::server::Server, RelayUrl) {
    use iroh_relay::server::{RelayConfig, Server, ServerConfig};
    let mut config = ServerConfig::default();
    config.relay = Some(RelayConfig::new((Ipv4Addr::LOCALHOST, 0)));
    let server = Server::spawn(config).await.unwrap();
    let url = format!("http://{}", server.http_addr().unwrap())
        .parse()
        .unwrap();
    (server, url)
}

async fn get(addr: SocketAddr, path: &str) -> (StatusCode, Bytes) {
    let stream = tokio::net::TcpStream::connect(addr).await.unwrap();
    let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
        .await
        .unwrap();
    tokio::spawn(conn);
    let res = sender
        .send_request(
            Request::get(path)
                .header("host", "origin.test")
                .body(Empty::<Bytes>::new())
                .unwrap(),
        )
        .await
        .unwrap();
    let status = res.status();
    (status, res.into_body().collect().await.unwrap().to_bytes())
}

async fn until_state(daemon: &Daemon, a: &str, want: &VideoState) {
    until_state_within(daemon, a, want, WAIT).await;
}

async fn until_state_within(daemon: &Daemon, a: &str, want: &VideoState, limit: Duration) {
    tokio::time::timeout(limit, async {
        loop {
            let state = daemon.state();
            match state.get(a) {
                Some(s) if s == want => return,
                Some(VideoState::Failed(e)) => panic!("{a} failed: {e}"),
                _ => tokio::time::sleep(Duration::from_millis(200)).await,
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("{a} never reached {want:?}: {:?}", daemon.state()));
}

#[test]
fn key_files_are_private_and_never_overwritten() {
    let dir = tmp("keys");
    let path = dir.join("seeder.key");
    let keys = key::create(&path).unwrap();
    let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
    assert_eq!(key::load(&path).unwrap().public_key(), keys.public_key());
    assert!(key::create(&path).is_err(), "never overwrite a key");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
    let err = key::load(&path).unwrap_err().to_string();
    assert!(err.contains("chmod 600"), "{err}");
    assert!(
        !err.contains(&keys.secret_key().to_secret_hex()),
        "the secret never appears in an error"
    );
}

/// The real binary, with the reading end of the pipe closed before it starts, so the result
/// does not depend on scheduling.
#[test]
fn a_closed_stdout_or_stderr_is_not_a_panic() {
    let dir = tmp("closed-pipe");
    let path = dir.join("node.key");
    key::create(&path).unwrap();

    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_nutflixd"))
        .args(["key", "show"])
        .arg(&path)
        .stdout(writer)
        .output()
        .unwrap();
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );

    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_nutflixd"))
        .stderr(writer)
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2), "the usage exit, not a panic");
}

/// The default state directory is `.nutflixd`. A store written before 0.2.0 has `.nfxd`
/// and keeps it; once a store has both, the new one wins.
#[test]
fn the_default_state_directory_keeps_a_store_written_under_the_old_name() {
    let store = tmp("default-state");
    assert_eq!(default_state(&store), store.join(".nutflixd"));

    std::fs::write(store.join(".nfxd"), b"a file is not a state directory").unwrap();
    assert_eq!(default_state(&store), store.join(".nutflixd"));
    std::fs::remove_file(store.join(".nfxd")).unwrap();

    std::fs::create_dir_all(store.join(".nfxd/iroh-blobs")).unwrap();
    assert_eq!(default_state(&store), store.join(".nfxd"));

    std::fs::create_dir_all(store.join(".nutflixd")).unwrap();
    assert_eq!(default_state(&store), store.join(".nutflixd"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_bad_https_url_is_refused_at_start_not_silently_every_minute() {
    let err = Daemon::start(Config {
        keys: Some(Keys::generate()),
        store: tmp("bad-url"),
        https_url: Some("http://origin.example/".into()),
        ..Config::default()
    })
    .await
    .err()
    .expect("refused");
    assert!(err.to_string().contains("--https-url"), "{err}");

    // Relay-only without a relay could never reach anyone: refused at start.
    let err = Daemon::start(Config {
        keys: Some(Keys::generate()),
        store: tmp("relay-only"),
        relay_only: true,
        ..Config::default()
    })
    .await
    .err()
    .expect("refused");
    assert!(err.to_string().contains("--relay-only"), "{err}");

    // CA roots for relays this node does not use would trust nothing in particular.
    let (certs, _) = iroh_relay::server::testing::self_signed_tls_certs_and_config();
    let err = Daemon::start(Config {
        keys: Some(Keys::generate()),
        store: tmp("ca-no-relay"),
        iroh_relay_cas: certs,
        ..Config::default()
    })
    .await
    .err()
    .expect("refused");
    assert!(err.to_string().contains("--iroh-relay-ca"), "{err}");

    // An allow-list with no embedded relay would restrict nothing.
    let err = Daemon::start(Config {
        keys: Some(Keys::generate()),
        store: tmp("allow-no-relay"),
        allow_creators: vec!["ab".repeat(32)],
        ..Config::default()
    })
    .await
    .err()
    .expect("refused");
    assert!(err.to_string().contains("--allow-creator"), "{err}");

    // Mesh signaling is the embedded relay's: without one it would carry nothing.
    let err = Daemon::start(Config {
        keys: Some(Keys::generate()),
        store: tmp("relay-mesh-no-relay"),
        embed_relay_mesh: true,
        ..Config::default()
    })
    .await
    .err()
    .expect("refused");
    assert!(err.to_string().contains("--embed-relay-mesh"), "{err}");
    // So are STUN announcements.
    let err = Daemon::start(Config {
        keys: Some(Keys::generate()),
        store: tmp("relay-stun-no-relay"),
        embed_relay_stun_ads: true,
        ..Config::default()
    })
    .await
    .err()
    .expect("refused");
    assert!(err.to_string().contains("--embed-relay-stun-ads"), "{err}");
    // So is seeder lookup.
    let err = Daemon::start(Config {
        keys: Some(Keys::generate()),
        store: tmp("relay-lookup-no-relay"),
        embed_relay_lookup: true,
        ..Config::default()
    })
    .await
    .err()
    .expect("refused");
    assert!(err.to_string().contains("--embed-relay-lookup"), "{err}");
    // And the STUN port its NIP-11 document names; a port below 1024 is one no client asks.
    let err = Daemon::start(Config {
        keys: Some(Keys::generate()),
        store: tmp("relay-stun-port-no-relay"),
        embed_relay_stun_port: Some(3478),
        ..Config::default()
    })
    .await
    .err()
    .expect("refused");
    assert!(
        err.to_string()
            .contains("--embed-relay-stun-port needs --embed-relay"),
        "{err}"
    );
    let err = Daemon::start(Config {
        keys: Some(Keys::generate()),
        store: tmp("relay-stun-port-low"),
        embed_relay: Some("127.0.0.1:0".parse().unwrap()),
        namespaces: vec![nfx_proto::namespace::Namespace::parse("nfx:testnet:1").unwrap()],
        embed_relay_stun_port: Some(1023),
        ..Config::default()
    })
    .await
    .err()
    .expect("refused");
    assert!(
        err.to_string()
            .contains("--embed-relay-stun-port 1023: not 1024 to 65535"),
        "{err}"
    );
    // Turning off STUN from Nostr means something only with the mesh endpoint.
    let err = Daemon::start(Config {
        keys: Some(Keys::generate()),
        store: tmp("mesh-stun-nostr-no-mesh"),
        no_mesh_stun_from_nostr: true,
        ..Config::default()
    })
    .await
    .err()
    .expect("refused");
    assert!(
        err.to_string()
            .contains("--mesh-stun-from-nostr=false needs --mesh-relay"),
        "{err}"
    );

    // Gossip peers: a relay-only node does not gossip, and a peer reachable only through a
    // relay this network does not run would be dropped at every join.
    let peer = |relay: &str| {
        iroh::EndpointAddr::from_parts(
            iroh::SecretKey::from([7u8; 32]).public(),
            [iroh::TransportAddr::Relay(relay.parse().unwrap())],
        )
    };
    let ours: iroh::RelayUrl = "https://relay.ours.example/".parse().unwrap();
    for (name, relay_only, gossip, relay, why) in [
        (
            "gossip-relay-only",
            true,
            true,
            "https://relay.ours.example/",
            "relay-only",
        ),
        (
            "gossip-off",
            false,
            false,
            "https://relay.ours.example/",
            "needs --gossip",
        ),
        (
            "gossip-foreign",
            false,
            true,
            "https://relay.attacker.example/",
            "no direct address",
        ),
    ] {
        let err = Daemon::start(Config {
            keys: Some(Keys::generate()),
            store: tmp(name),
            relay_only,
            gossip,
            iroh_relays: vec![ours.clone()],
            gossip_peers: vec![peer(relay)],
            ..Config::default()
        })
        .await
        .err()
        .expect("refused");
        assert!(err.to_string().contains(why), "{name}: {err}");
    }

    let ok = Daemon::start(Config {
        keys: Some(Keys::generate()),
        store: tmp("good-url"),
        https_url: Some("https://origin.example/nfx".into()),
        ..Config::default()
    })
    .await
    .expect("a valid https URL starts");
    ok.shutdown().await;
}

/// The NIP-11 document of the relay at `url` (`ws://ip:port`, as `Daemon::relay_url` gives it).
async fn relay_nip11(url: &str) -> Value {
    let addr: SocketAddr = url.strip_prefix("ws://").unwrap().parse().unwrap();
    let stream = tokio::net::TcpStream::connect(addr).await.unwrap();
    let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
        .await
        .unwrap();
    tokio::spawn(conn);
    let res = sender
        .send_request(
            Request::get("/")
                .header("host", "relay.test")
                .header("accept", "application/nostr+json")
                .body(Empty::<Bytes>::new())
                .unwrap(),
        )
        .await
        .unwrap();
    serde_json::from_slice(&res.into_body().collect().await.unwrap().to_bytes()).unwrap()
}

/// `--embed-relay-stun-port`: the embedded relay's NIP-11 document names the STUN port
/// (`nfx.stun_port`, NFX-04 §3 as amended 2026-11-24) when it is given, and only then.
#[tokio::test(flavor = "multi_thread")]
async fn the_embedded_relay_names_its_stun_port_only_when_given_one() {
    let net = nfx_proto::namespace::Namespace::parse("nfx:testnet:1").unwrap();
    for (name, stun_port) in [
        ("relay-stun-port-off", None),
        ("relay-stun-port-on", Some(3478)),
    ] {
        let daemon = Daemon::start(Config {
            keys: Some(Keys::generate()),
            store: tmp(name),
            embed_relay: Some("127.0.0.1:0".parse().unwrap()),
            embed_relay_mesh: true,
            namespaces: vec![net.clone()],
            embed_relay_stun_port: stun_port,
            ..Config::default()
        })
        .await
        .expect("starts");
        let doc = relay_nip11(daemon.relay_url.as_deref().unwrap()).await;
        assert_eq!(
            doc["nfx"]["kinds"],
            serde_json::json!([38504, 20464, 5, 25050]),
            "{name}"
        );
        match stun_port {
            Some(port) => assert_eq!(doc["nfx"]["stun_port"], port, "{name}"),
            None => assert!(doc["nfx"].get("stun_port").is_none(), "{name}: {doc}"),
        }
        daemon.shutdown().await;
    }
}

#[tokio::test]
async fn publishing_signs_the_package_and_a_lookup_by_its_creator_finds_it() {
    let dir = tmp("publish");
    let (_, vector, _) = vector_package(&dir);
    let package = Package::open(&dir).unwrap();
    let net = vector.addr.namespace().clone();
    let keys = Keys::generate();
    let tags = ["travel".to_owned()];
    let about = About {
        title: "Salt Flats",
        description: "at dusk",
        alt: Some("alt text"),
        tags: &tags,
    };

    // Signing alone sends nothing and gives the same manifest `publish` will send.
    let (event, signed) = sign_package(&keys, &package, about).await.unwrap();
    assert_eq!(Manifest::from_event(&event).unwrap(), signed);
    assert_eq!(signed.author, keys.public_key().to_hex());
    assert_eq!(signed.root, vector.root);

    let serve = |relay: ScopedRelay| async move {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        (
            url,
            tokio::spawn(std::sync::Arc::new(relay).serve(listener)),
        )
    };

    // A relay that takes this namespace: one acceptance, and the creator's lookup finds it.
    let (url, server) = serve(ScopedRelay::new(std::slice::from_ref(&net))).await;
    let relays = Relays::connect(std::slice::from_ref(&url), Duration::from_secs(10))
        .await
        .unwrap();
    let published = publish(&relays, &keys, &package, about).await.unwrap();
    assert_eq!(published.accepted, 1);
    assert_eq!(published.a, published.manifest.a_tag());
    assert_eq!(published.manifest.addr, vector.addr);
    let found = relays
        .manifests(
            &ManifestQuery {
                namespace: net,
                authors: vec![keys.public_key().to_hex()],
                videos: vec![],
            },
            Duration::from_secs(10),
        )
        .await
        .unwrap();
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].a_tag(), published.a);
    relays.shutdown().await;
    server.abort();

    // A relay for another network refuses it: publishing fails rather than reporting 0.
    let testnet = Namespace::parse("nfx:testnet:1").unwrap();
    let (url, server) = serve(ScopedRelay::new(std::slice::from_ref(&testnet))).await;
    let relays = Relays::connect(std::slice::from_ref(&url), Duration::from_secs(10))
        .await
        .unwrap();
    assert!(publish(&relays, &keys, &package, about).await.is_err());
    relays.shutdown().await;
    server.abort();
}

#[tokio::test]
async fn a_package_becomes_a_verified_open_manifest() {
    let dir = tmp("package");
    let (_, vector, list) = vector_package(&dir);
    let package = Package::open(&dir).unwrap();
    assert_eq!(package.list, list);
    let m = package
        .manifest(
            "Salt Flats",
            "",
            Some("alt text"),
            &["travel".into()],
            1_790_000_000,
        )
        .unwrap();
    let keys = Keys::generate();
    let (event, parsed) = sign_manifest(&keys, &m, unix_now()).await.unwrap();
    assert_eq!(Manifest::from_event(&event).unwrap(), parsed);
    assert_eq!(parsed.root, vector.root);
    assert_eq!(parsed.license, License::Open);
    assert_eq!(parsed.price_hint, Some(0));
    assert_eq!(
        parsed.duration, vector.duration,
        "summed from the playlist's segments"
    );
    let thumb = list.files.iter().find(|f| f.role == Role::Thumb).unwrap();
    assert_eq!(parsed.thumb.as_ref().unwrap().sha256, thumb.sha256);

    // A store that does not match nfx.json is refused.
    std::fs::write(
        dir.join("nfx.json"),
        serde_json::json!({"root": "0".repeat(64), "video": vector.addr.to_string(), "segs": 7})
            .to_string(),
    )
    .unwrap();
    assert!(Package::open(&dir).is_err());
}

#[tokio::test(flavor = "multi_thread")]
async fn fetch_serve_and_reseed_through_an_embedded_relay() {
    let (_iroh, iroh_url) = iroh_relay().await;
    let seed_dir = tmp("seed");
    let (event, manifest, list) = vector_package(&seed_dir);
    let a = manifest.a_tag();

    // B: fetcher + origin + embedded relay. Nothing is seeding yet.
    let b_keys = Keys::generate();
    let b_store_dir = tmp("b-store");
    let b = Daemon::start(Config {
        keys: Some(b_keys.clone()),
        store: b_store_dir.clone(),
        iroh_relays: vec![iroh_url.clone()],
        fetch: vec![a.clone()],
        origin: Some("127.0.0.1:0".parse().unwrap()),
        embed_relay: Some("127.0.0.1:0".parse().unwrap()),
        embed_tracker: Some("127.0.0.1:0".parse().unwrap()),
        deletion_check_every: Some(Duration::from_millis(500)),
        ..Config::default()
    })
    .await
    .unwrap();
    let relay_url = b.relay_url.clone().unwrap();

    // The creator publishes the manifest to B's relay; a watcher counts seeders.
    let client = Relays::connect(std::slice::from_ref(&relay_url), Duration::from_secs(10))
        .await
        .unwrap();
    assert_eq!(client.publish(&event).await.unwrap(), 1);
    let mut watch = client
        .watch_beacons(manifest.addr.namespace(), std::slice::from_ref(&a))
        .await
        .unwrap();
    let query = ManifestQuery {
        namespace: manifest.addr.namespace().clone(),
        authors: vec![manifest.author.clone()],
        videos: vec![manifest.addr.clone()],
    };
    assert_eq!(
        client.manifests(&query, WAIT).await.unwrap(),
        vec![manifest.clone()]
    );
    until_state(&b, &a, &VideoState::Fetching).await;

    // A: a seeder that speaks only to B's relay.
    let a_keys = Keys::generate();
    let seeder = Daemon::start(Config {
        keys: Some(a_keys.clone()),
        store: seed_dir.join("store"),
        relays: vec![relay_url.clone()],
        iroh_relays: vec![iroh_url.clone()],
        seed: vec![a.clone()],
        deletion_check_every: Some(Duration::from_millis(500)),
        ..Config::default()
    })
    .await
    .unwrap();
    until_state(&seeder, &a, &VideoState::Seeding).await;

    // B fetches from A over iroh, verified, and starts seeding it too. Its tracker opens
    // the video's browser-mesh swarms, one per rendition (NFX-10 §2), and nothing else.
    let tracker = b.tracker().expect("embedded tracker");
    let swarm = manifest.addr.web_tracker_infohash("720p");
    until_state(&b, &a, &VideoState::Seeding).await;
    assert!(
        b.tracker_url
            .as_deref()
            .unwrap()
            .starts_with("ws://127.0.0.1:")
    );
    assert!(tracker.admits(&swarm));
    assert!(!tracker.admits(&manifest.addr.web_tracker_infohash("1080p")));
    let b_store = FsStore::open(&b_store_dir).unwrap();
    for f in &list.files {
        assert!(b_store.has(&f.sha256), "{} fetched", f.name);
    }

    // B's origin serves the video.
    let origin = b.origin_addr.unwrap();
    let root = manifest.root_hex();
    let (status, body) = get(origin, &format!("/{root}/master.m3u8")).await;
    assert_eq!(status, StatusCode::OK);
    let master = list
        .files
        .iter()
        .find(|f| f.role == Role::PlaylistMaster)
        .unwrap();
    assert_eq!(
        body.as_ref(),
        b_store.get(&master.sha256).unwrap().as_slice()
    );
    let seg = list.files.iter().find(|f| f.role == Role::Segment).unwrap();
    let (status, body) = get(origin, &format!("/{root}/{}.m4s", seg.sha256)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body.as_ref(), b_store.get(&seg.sha256).unwrap().as_slice());

    // Both seeders' beacons reach the relay.
    let want: BTreeSet<String> =
        [a_keys.public_key().to_hex(), b_keys.public_key().to_hex()].into();
    let mut seen = BTreeSet::new();
    tokio::time::timeout(WAIT, async {
        while seen != want {
            let beacon = watch.next().await.unwrap();
            assert!(beacon.serves(&manifest));
            seen.insert(beacon.seeder.clone());
        }
    })
    .await
    .unwrap_or_else(|_| panic!("seeders seen: {seen:?}"));
    assert_eq!(watch.rejected, 0);

    // The creator withdraws the video (NFX-02 §6): both seeders stop announcing it.
    let m: Value =
        serde_json::from_str(include_str!("../../../spec/test-vectors/manifest.json")).unwrap();
    let creator = Keys::parse(m["secret_keys_DO_NOT_USE"]["creator"].as_str().unwrap()).unwrap();
    let del = nfx_node::nostr::sign_deletion(&creator, std::slice::from_ref(&a), unix_now())
        .await
        .unwrap();
    assert_eq!(client.publish(&del).await.unwrap(), 1);
    until_state(&seeder, &a, &VideoState::Deleted).await;
    until_state(&b, &a, &VideoState::Deleted).await;
    assert!(!tracker.admits(&swarm), "a deleted video's swarms close");
    assert!(client.manifests(&query, WAIT).await.unwrap().is_empty());

    client.shutdown().await;
    seeder.shutdown().await;
    b.shutdown().await;
}

/// A node with a video to fetch and no relay given could never find it: refused, before anything
/// is opened.
#[tokio::test(flavor = "multi_thread")]
async fn a_node_with_a_video_and_no_relay_is_refused() {
    let dir = scratch("no-relay");
    let creator = Keys::generate().public_key().to_hex();
    let refused = Daemon::start(Config {
        keys: Some(Keys::generate()),
        store: dir.join("store"),
        fetch: vec![format!("38504:{creator}:nfx:testnet:1:a-video")],
        ..Config::default()
    })
    .await
    .err()
    .unwrap();
    assert!(
        refused.to_string().contains("no relay is given"),
        "{refused}"
    );
    assert!(!dir.join("store").exists());
}

/// A node starts while none of its relays can be reached, and fetches and seeds its videos once
/// one can: an outage must not keep it down.
#[tokio::test(flavor = "multi_thread")]
async fn a_node_started_while_its_relay_is_down_fetches_and_seeds_once_it_is_up() {
    let (_iroh, iroh_url) = iroh_relay().await;
    let seed_dir = scratch("relay-down-seed");
    let (event, manifest, list) = vector_package(&seed_dir);
    let a = manifest.a_tag();
    let relay: SocketAddr = (Ipv4Addr::LOCALHOST, ports::free_port()).into();
    let dir = scratch("relay-down");
    let node = Daemon::start(Config {
        keys: Some(Keys::generate()),
        store: dir.join("store"),
        relays: vec![format!("ws://{relay}")],
        iroh_relays: vec![iroh_url.clone()],
        fetch: vec![a.clone()],
        ..Config::default()
    })
    .await
    .unwrap();
    assert_eq!(node.relays().connected().await, 0);

    // The relay comes up in another node, which seeds the video.
    let seeder = Daemon::start(Config {
        keys: Some(Keys::generate()),
        store: seed_dir.join("store"),
        embed_relay: Some(relay),
        iroh_relays: vec![iroh_url.clone()],
        seed: vec![a.clone()],
        ..Config::default()
    })
    .await
    .unwrap();
    assert_eq!(seeder.relays().publish(&event).await.unwrap(), 1);
    until_state(&seeder, &a, &VideoState::Seeding).await;
    until_state_within(&node, &a, &VideoState::Seeding, 2 * WAIT).await;
    let store = FsStore::open(dir.join("store")).unwrap();
    for f in &list.files {
        assert!(store.has(&f.sha256), "{} fetched", f.name);
    }
    node.shutdown().await;
    seeder.shutdown().await;
}

/// The viewer restarts its node on new settings while a video plays. The play goes on from the
/// new node though none of its relays can be reached yet: from what is stored at once, and from
/// the seeders once a relay is up.
#[tokio::test(flavor = "multi_thread")]
async fn a_play_goes_on_from_a_node_whose_relay_is_down() {
    let (_iroh, iroh_url) = iroh_relay().await;
    let seed_dir = scratch("resume-down-seed");
    let (event, manifest, list) = vector_package(&seed_dir);
    let a = manifest.a_tag();
    let relay: SocketAddr = (Ipv4Addr::LOCALHOST, ports::free_port()).into();
    // What the play had fetched before the restart: the hash list.
    let dir = scratch("resume-down");
    let store = FsStore::open(dir.join("store")).unwrap();
    store.put(&list.render()).unwrap();
    let node = Daemon::start(Config {
        keys: Some(Keys::generate()),
        store: dir.join("store"),
        relays: vec![format!("ws://{relay}")],
        iroh_relays: vec![iroh_url.clone()],
        internal_origin: true,
        ..Config::default()
    })
    .await
    .unwrap();
    assert_eq!(node.relays().connected().await, 0);
    // A new play needs a relay to find the video; one that goes on has its manifest.
    assert!(node.watch(&a, Duration::from_secs(1)).await.is_err());
    let resumed = node.resume(&manifest, WAIT).await.unwrap();
    assert_eq!(resumed.root, manifest.root);

    let seeder = Daemon::start(Config {
        keys: Some(Keys::generate()),
        store: seed_dir.join("store"),
        embed_relay: Some(relay),
        iroh_relays: vec![iroh_url.clone()],
        seed: vec![a.clone()],
        ..Config::default()
    })
    .await
    .unwrap();
    assert_eq!(seeder.relays().publish(&event).await.unwrap(), 1);
    until_state(&seeder, &a, &VideoState::Seeding).await;
    let seg = list.files.iter().find(|f| f.role == Role::Segment).unwrap();
    let path = format!("/{}/{}.m4s", manifest.root_hex(), seg.sha256);
    let origin = node.origin().unwrap();
    let played = tokio::time::timeout(2 * WAIT, async {
        while origin.respond(&hyper::Method::GET, &path).await.status() != StatusCode::OK {
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    });
    assert!(played.await.is_ok(), "a segment from the seeder");
    node.shutdown().await;
    seeder.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_viewer_watches_plays_through_its_origin_and_then_seeds() {
    let (_iroh, iroh_url) = iroh_relay().await;
    let seed_dir = tmp("watch-seed");
    let (event, manifest, list) = vector_package(&seed_dir);
    let a = manifest.a_tag();

    // A seeder with an embedded relay; the manifest is published once the viewer watches,
    // so the viewer sees the seeder's first beacon (beacons are ephemeral, NFX-03 §5).
    let seeder = Daemon::start(Config {
        keys: Some(Keys::generate()),
        store: seed_dir.join("store"),
        iroh_relays: vec![iroh_url.clone()],
        seed: vec![a.clone()],
        embed_relay: Some("127.0.0.1:0".parse().unwrap()),
        ..Config::default()
    })
    .await
    .unwrap();
    let relay_url = seeder.relay_url.clone().unwrap();
    let client = Relays::connect(std::slice::from_ref(&relay_url), Duration::from_secs(10))
        .await
        .unwrap();

    // The viewer: no TCP listener, an internal origin (the desktop app's nfx:// scheme).
    let viewer = std::sync::Arc::new(
        Daemon::start(Config {
            keys: Some(Keys::generate()),
            store: tmp("watch-viewer"),
            relays: vec![relay_url.clone()],
            iroh_relays: vec![iroh_url.clone()],
            internal_origin: true,
            seed_watched: true,
            ..Config::default()
        })
        .await
        .unwrap(),
    );
    assert!(viewer.origin_addr.is_none(), "no listener");
    let watching = {
        let (viewer, a) = (viewer.clone(), a.clone());
        tokio::spawn(async move { viewer.watch(&a, WAIT).await })
    };
    tokio::time::sleep(Duration::from_millis(500)).await;
    client.publish(&event).await.unwrap();
    let watched = watching.await.unwrap().unwrap();
    assert_eq!(watched.root, manifest.root);
    assert_eq!(
        viewer.watch(&a, WAIT).await.unwrap().root,
        manifest.root,
        "idempotent"
    );

    // Playback reads through the origin; a segment not yet held is pulled on demand.
    let origin = viewer.origin().unwrap();
    let root = manifest.root_hex();
    let master = origin
        .respond(&hyper::Method::GET, &format!("/{root}/master.m3u8"))
        .await;
    assert_eq!(master.status(), StatusCode::OK);
    let seg = list.files.iter().find(|f| f.role == Role::Segment).unwrap();
    let res = origin
        .respond(&hyper::Method::GET, &format!("/{root}/{}.m4s", seg.sha256))
        .await;
    assert_eq!(res.status(), StatusCode::OK);
    let body = res.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(
        body.as_ref(),
        FsStore::open(seed_dir.join("store"))
            .unwrap()
            .get(&seg.sha256)
            .unwrap()
            .as_slice()
    );

    // Then the viewer fetches the whole video and gives it back.
    until_state(&viewer, &a, &VideoState::Seeding).await;

    client.shutdown().await;
    std::sync::Arc::try_unwrap(viewer)
        .ok()
        .expect("sole owner")
        .shutdown()
        .await;
    seeder.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_viewer_learns_a_seeder_it_can_only_hear_through_gossip() {
    let (_iroh, iroh_url) = iroh_relay().await;
    let dir_a = tmp("gossip-a");
    let (event, manifest, _) = vector_package(&dir_a);
    let dir_b = tmp("gossip-b");
    vector_package(&dir_b);
    let a = manifest.a_tag();
    let start = |store: PathBuf, relays: Vec<String>, peers: Vec<iroh::EndpointAddr>| {
        let (iroh_url, a) = (iroh_url.clone(), a.clone());
        async move {
            Daemon::start(Config {
                keys: Some(Keys::generate()),
                store,
                relays,
                iroh_relays: vec![iroh_url],
                seed: vec![a],
                embed_relay: Some("127.0.0.1:0".parse().unwrap()),
                gossip: true,
                gossip_peers: peers,
                ..Config::default()
            })
            .await
            .unwrap()
        }
    };

    // Seeder A, whose relay the viewer uses; the viewer watches before the manifest is
    // published so it catches A's first beacon.
    let seeder_a = start(dir_a.join("store"), vec![], vec![]).await;
    let relay_a = seeder_a.relay_url.clone().unwrap();
    let viewer = std::sync::Arc::new(
        Daemon::start(Config {
            keys: Some(Keys::generate()),
            store: tmp("gossip-viewer"),
            relays: vec![relay_a.clone()],
            iroh_relays: vec![iroh_url.clone()],
            internal_origin: true,
            gossip: true,
            ..Config::default()
        })
        .await
        .unwrap(),
    );
    let watching = {
        let (viewer, a) = (viewer.clone(), a.clone());
        tokio::spawn(async move { viewer.watch(&a, WAIT).await })
    };
    tokio::time::sleep(Duration::from_millis(500)).await;
    let client_a = Relays::connect(std::slice::from_ref(&relay_a), Duration::from_secs(10))
        .await
        .unwrap();
    client_a.publish(&event).await.unwrap();
    watching.await.unwrap().unwrap();
    let a_seeder = seeder_a.state(); // A is seeding; the viewer knows it from its beacon
    assert_eq!(a_seeder[&a], VideoState::Seeding);
    tokio::time::sleep(Duration::from_secs(3)).await; // the viewer's learner joins via A

    // Seeder B speaks only to its own relay, which the viewer never sees, and joins the
    // video's swarm through A. The viewer can learn B only through gossip.
    let seeder_b = start(dir_b.join("store"), vec![], vec![seeder_a.node().addr()]).await;
    let relay_b = seeder_b.relay_url.clone().unwrap();
    let client_b = Relays::connect(std::slice::from_ref(&relay_b), Duration::from_secs(10))
        .await
        .unwrap();
    client_b.publish(&event).await.unwrap();
    until_state(&seeder_b, &a, &VideoState::Seeding).await;

    let seeders_known = tokio::time::timeout(WAIT, async {
        loop {
            let known = viewer.sources(&a);
            if known.len() >= 2 {
                break known;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("the viewer never heard B: {:?}", viewer.sources(&a)));
    assert_eq!(seeders_known.len(), 2, "A from its beacon, B from gossip");

    client_a.shutdown().await;
    client_b.shutdown().await;
    std::sync::Arc::try_unwrap(viewer)
        .ok()
        .expect("sole owner")
        .shutdown()
        .await;
    seeder_b.shutdown().await;
    seeder_a.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_watch_that_timed_out_does_not_stop_a_later_one_from_seeding() {
    let (_iroh, iroh_url) = iroh_relay().await;
    let seed_dir = tmp("rewatch-seed");
    let (event, manifest, _) = vector_package(&seed_dir);
    let a = manifest.a_tag();
    let seeder = Daemon::start(Config {
        keys: Some(Keys::generate()),
        store: seed_dir.join("store"),
        iroh_relays: vec![iroh_url.clone()],
        seed: vec![a.clone()],
        embed_relay: Some("127.0.0.1:0".parse().unwrap()),
        deletion_check_every: Some(Duration::from_millis(500)),
        ..Config::default()
    })
    .await
    .unwrap();
    let relay_url = seeder.relay_url.clone().unwrap();
    let viewer = std::sync::Arc::new(
        Daemon::start(Config {
            keys: Some(Keys::generate()),
            store: tmp("rewatch-viewer"),
            relays: vec![relay_url.clone()],
            iroh_relays: vec![iroh_url.clone()],
            internal_origin: true,
            seed_watched: true,
            ..Config::default()
        })
        .await
        .unwrap(),
    );
    // Nothing is published yet: the first watch times out.
    assert!(viewer.watch(&a, Duration::from_secs(1)).await.is_err());

    // Published now; a second watch plays, and the viewer goes on to fetch and seed.
    let watching = {
        let (viewer, a) = (viewer.clone(), a.clone());
        tokio::spawn(async move { viewer.watch(&a, WAIT).await })
    };
    tokio::time::sleep(Duration::from_millis(500)).await;
    let client = Relays::connect(std::slice::from_ref(&relay_url), Duration::from_secs(10))
        .await
        .unwrap();
    client.publish(&event).await.unwrap();
    assert_eq!(watching.await.unwrap().unwrap().root, manifest.root);
    until_state(&viewer, &a, &VideoState::Seeding).await;

    client.shutdown().await;
    viewer.shutdown().await;
    seeder.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn shutdown_frees_the_store_while_a_watch_is_still_pending() {
    let (_iroh, iroh_url) = iroh_relay().await;
    let dir = tmp("restart");
    let (_, manifest, _) = vector_package(&dir);
    let relay = Daemon::start(Config {
        keys: Some(Keys::generate()),
        store: tmp("restart-relay"),
        embed_relay: Some("127.0.0.1:0".parse().unwrap()),
        namespaces: vec![manifest.addr.namespace().clone()],
        ..Config::default()
    })
    .await
    .unwrap();
    let cfg = || Config {
        keys: Some(Keys::generate()),
        store: dir.join("store"),
        relays: vec![relay.relay_url.clone().unwrap()],
        iroh_relays: vec![iroh_url.clone()],
        internal_origin: true,
        ..Config::default()
    };
    let old = std::sync::Arc::new(Daemon::start(cfg()).await.unwrap());
    // A watch for a video nobody published holds the daemon (the desktop app's case).
    let pending = {
        let (old, a) = (old.clone(), manifest.a_tag());
        tokio::spawn(async move { old.watch(&a, Duration::from_secs(300)).await })
    };
    tokio::time::sleep(Duration::from_millis(300)).await;
    old.shutdown().await;
    // The same store and blobs database open at once.
    let new = Daemon::start(cfg())
        .await
        .expect("the old daemon released its store");
    pending.abort();
    new.shutdown().await;
    relay.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_viewer_that_does_not_share_plays_but_never_announces() {
    let (_iroh, iroh_url) = iroh_relay().await;
    let seed_dir = tmp("private-seed");
    let (event, manifest, _) = vector_package(&seed_dir);
    let a = manifest.a_tag();
    let seeder_keys = Keys::generate();
    let seeder = Daemon::start(Config {
        keys: Some(seeder_keys.clone()),
        store: seed_dir.join("store"),
        iroh_relays: vec![iroh_url.clone()],
        seed: vec![a.clone()],
        embed_relay: Some("127.0.0.1:0".parse().unwrap()),
        ..Config::default()
    })
    .await
    .unwrap();
    let relay_url = seeder.relay_url.clone().unwrap();
    let client = Relays::connect(std::slice::from_ref(&relay_url), Duration::from_secs(10))
        .await
        .unwrap();
    let mut beacons = client
        .watch_beacons(manifest.addr.namespace(), std::slice::from_ref(&a))
        .await
        .unwrap();
    // The default: a key, but no sharing, and no portmapper.
    let viewer_keys = Keys::generate();
    let viewer = std::sync::Arc::new(
        Daemon::start(Config {
            keys: Some(viewer_keys.clone()),
            store: tmp("private-viewer"),
            relays: vec![relay_url.clone()],
            iroh_relays: vec![iroh_url.clone()],
            internal_origin: true,
            no_portmapper: true,
            ..Config::default()
        })
        .await
        .unwrap(),
    );
    let watching = {
        let (viewer, a) = (viewer.clone(), a.clone());
        tokio::spawn(async move { viewer.watch(&a, WAIT).await })
    };
    tokio::time::sleep(Duration::from_millis(500)).await;
    client.publish(&event).await.unwrap();
    assert_eq!(watching.await.unwrap().unwrap().root, manifest.root);
    until_state(&viewer, &a, &VideoState::Serving).await;

    // Only the seeder ever announces it.
    let seen = tokio::time::timeout(Duration::from_secs(4), async {
        let mut seen = BTreeSet::new();
        while let Some(b) = beacons.next().await {
            seen.insert(b.seeder.clone());
        }
        seen
    })
    .await
    .unwrap_or_default();
    assert!(
        !seen.contains(&viewer_keys.public_key().to_hex()),
        "the viewer announced"
    );
    assert_eq!(
        viewer.state()[&a],
        VideoState::Serving,
        "served, never seeding"
    );

    client.shutdown().await;
    viewer.shutdown().await;
    seeder.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_viewer_that_keeps_on_request_seeds_only_once_told_and_lets_go_on_release() {
    use n0_future::StreamExt as _;

    let (_iroh, iroh_url) = iroh_relay().await;
    let seed_dir = scratch("keep-seed");
    let (event, manifest, list) = vector_package(&seed_dir);
    let (a, root) = (manifest.a_tag(), manifest.root_hex());
    let seeder = Daemon::start(Config {
        keys: Some(Keys::generate()),
        store: seed_dir.join("store"),
        iroh_relays: vec![iroh_url.clone()],
        seed: vec![a.clone()],
        embed_relay: Some("127.0.0.1:0".parse().unwrap()),
        ..Config::default()
    })
    .await
    .unwrap();
    let relay_url = seeder.relay_url.clone().unwrap();
    let client = Relays::connect(std::slice::from_ref(&relay_url), Duration::from_secs(10))
        .await
        .unwrap();
    // The desktop viewer's settings: it keeps when its user has watched long enough.
    let viewer_dir = scratch("keep-viewer");
    let viewer = std::sync::Arc::new(
        Daemon::start(Config {
            keys: Some(Keys::generate()),
            store: viewer_dir.clone(),
            relays: vec![relay_url.clone()],
            iroh_relays: vec![iroh_url.clone()],
            internal_origin: true,
            seed_watched: true,
            keep_on_request: true,
            no_portmapper: true,
            public_addrs_only: true,
            ..Config::default()
        })
        .await
        .unwrap(),
    );
    assert!(
        viewer.keep(&a, &root, None).await.is_err(),
        "only a video watched here is kept"
    );
    // A watch that never played (no manifest yet: it times out) is no ground to keep.
    assert!(viewer.watch(&a, Duration::from_millis(300)).await.is_err());
    assert!(
        viewer.keep(&a, &root, None).await.is_err(),
        "only a watch that played"
    );

    let watching = {
        let (viewer, a) = (viewer.clone(), a.clone());
        tokio::spawn(async move { viewer.watch(&a, WAIT).await })
    };
    tokio::time::sleep(Duration::from_millis(500)).await;
    client.publish(&event).await.unwrap();
    assert_eq!(watching.await.unwrap().unwrap().root, manifest.root);
    until_state(&viewer, &a, &VideoState::Serving).await;
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(
        viewer.state()[&a],
        VideoState::Serving,
        "a watch alone keeps nothing"
    );

    assert!(
        viewer.keep(&a, &"0".repeat(64), None).await.is_err(),
        "only the revision that played"
    );
    assert!(viewer.keep(&a, &root, None).await.unwrap(), "kept");
    assert!(!viewer.keep(&a, &root, None).await.unwrap(), "kept once");
    until_state(&viewer, &a, &VideoState::Seeding).await;
    let store = FsStore::open(&viewer_dir).unwrap();
    assert!(nutflixd::keep::is_whole(&store, &root), "fetched whole");
    assert!(!viewer.sources(&a).is_empty());

    // Released: nothing of it runs, is served or is tagged, and its seeders are forgotten;
    // its files are the caller's to delete.
    viewer.release(&a, &root).await.unwrap();
    assert!(!viewer.state().contains_key(&a), "forgotten");
    assert!(viewer.sources(&a).is_empty(), "its seeders forgotten");
    assert!(
        !viewer.origin().unwrap().holds(&root),
        "the origin serves it no more"
    );
    assert!(
        viewer.keep(&a, &root, None).await.is_err(),
        "a release ends the watch a keep needs"
    );
    let mut tags = viewer
        .node()
        .blobs()
        .tags()
        .list_prefix(nfx_node::seed::tag_prefix(&root))
        .await
        .unwrap();
    assert!(tags.next().await.is_none(), "untagged");
    assert!(nutflixd::keep::is_whole(&store, &root), "the files stay");

    // Watched and kept again, it starts afresh.
    viewer.watch(&a, WAIT).await.unwrap();
    until_state(&viewer, &a, &VideoState::Serving).await;
    assert!(viewer.origin().unwrap().holds(&root));
    assert!(viewer.keep(&a, &root, None).await.unwrap(), "kept afresh");
    until_state(&viewer, &a, &VideoState::Seeding).await;

    client.shutdown().await;
    std::sync::Arc::try_unwrap(viewer)
        .ok()
        .expect("sole owner")
        .shutdown()
        .await;
    seeder.shutdown().await;
    assert_eq!(
        nutflixd::keep::delete_video(&store, &root, &[]).unwrap(),
        list.files.len() + 1,
        "every file and the hash list"
    );
    assert!(!nutflixd::keep::is_whole(&store, &root));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_watch_that_a_release_overtakes_commits_nothing() {
    let (_iroh, iroh_url) = iroh_relay().await;
    let seed_dir = scratch("overtaken-seed");
    let (event, manifest, _) = vector_package(&seed_dir);
    let (a, root) = (manifest.a_tag(), manifest.root_hex());
    let seeder = Daemon::start(Config {
        keys: Some(Keys::generate()),
        store: seed_dir.join("store"),
        iroh_relays: vec![iroh_url.clone()],
        seed: vec![a.clone()],
        embed_relay: Some("127.0.0.1:0".parse().unwrap()),
        ..Config::default()
    })
    .await
    .unwrap();
    let relay_url = seeder.relay_url.clone().unwrap();
    let client = Relays::connect(std::slice::from_ref(&relay_url), Duration::from_secs(10))
        .await
        .unwrap();
    let viewer_dir = scratch("overtaken-viewer");
    let viewer = std::sync::Arc::new(
        Daemon::start(Config {
            keys: Some(Keys::generate()),
            store: viewer_dir.clone(),
            relays: vec![relay_url.clone()],
            iroh_relays: vec![iroh_url.clone()],
            internal_origin: true,
            seed_watched: true,
            keep_on_request: true,
            no_portmapper: true,
            public_addrs_only: true,
            ..Config::default()
        })
        .await
        .unwrap(),
    );
    // A watch waits for the manifest (not published yet); the video is released meanwhile,
    // once the watch has begun its life: it reads the beacons and resolves.
    let watching = {
        let (viewer, a) = (viewer.clone(), a.clone());
        tokio::spawn(async move { viewer.watch(&a, WAIT).await })
    };
    until_state(&viewer, &a, &VideoState::Resolving).await;
    viewer.release(&a, &root).await.unwrap();
    client.publish(&event).await.unwrap();
    let err = watching.await.unwrap().expect_err("the release came first");
    assert!(err.to_string().contains("released"), "{err}");
    let origin = viewer.origin().unwrap();
    assert!(!origin.holds(&root), "what it held is let go");
    assert!(
        viewer.keep(&a, &root, None).await.is_err(),
        "nothing to keep"
    );

    // A watch after the release begins afresh: it hears the seeder's beacons on its own
    // subscription, not on the one the release stopped reading.
    viewer.watch(&a, WAIT).await.unwrap();
    assert!(origin.holds(&root));
    until_state(&viewer, &a, &VideoState::Serving).await;

    client.shutdown().await;
    viewer.shutdown().await;
    assert!(
        viewer.watch(&a, WAIT).await.is_err(),
        "nothing begins after shutdown"
    );
    seeder.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_corrupt_kept_file_is_fetched_again_and_a_released_video_learns_no_more_seeders() {
    let (_iroh, iroh_url) = iroh_relay().await;
    let seed_dir = scratch("repair-seed");
    let (event, manifest, list) = vector_package(&seed_dir);
    let (a, root) = (manifest.a_tag(), manifest.root_hex());
    let seeder = Daemon::start(Config {
        keys: Some(Keys::generate()),
        store: seed_dir.join("store"),
        iroh_relays: vec![iroh_url.clone()],
        seed: vec![a.clone()],
        embed_relay: Some("127.0.0.1:0".parse().unwrap()),
        ..Config::default()
    })
    .await
    .unwrap();
    let relay_url = seeder.relay_url.clone().unwrap();
    let client = Relays::connect(std::slice::from_ref(&relay_url), Duration::from_secs(10))
        .await
        .unwrap();
    client.publish(&event).await.unwrap();
    until_state(&seeder, &a, &VideoState::Seeding).await;

    // A viewer's kept copy, whole by name, one segment of it rotted on disk.
    let viewer_dir = scratch("repair-viewer");
    vector_package(&viewer_dir);
    let store = FsStore::open(viewer_dir.join("store")).unwrap();
    let seg = list.files.iter().find(|f| f.role == Role::Segment).unwrap();
    let path = store.dir().join(&seg.sha256);
    let mut bytes = std::fs::read(&path).unwrap();
    bytes[0] ^= 1;
    std::fs::write(&path, &bytes).unwrap();
    assert!(nutflixd::keep::is_whole(&store, &root), "whole by name");
    assert!(store.get(&seg.sha256).is_err());

    let viewer = Daemon::start(Config {
        keys: Some(Keys::generate()),
        store: viewer_dir.join("store"),
        relays: vec![relay_url.clone()],
        iroh_relays: vec![iroh_url.clone()],
        internal_origin: true,
        seed_watched: true,
        keep_on_request: true,
        no_portmapper: true,
        public_addrs_only: true,
        fetch: vec![a.clone()],
        revisions: [(a.clone(), root.clone())].into(),
        ..Config::default()
    })
    .await
    .unwrap();
    until_state(&viewer, &a, &VideoState::Seeding).await;
    assert!(store.get(&seg.sha256).is_ok(), "fetched again, whole");

    // Released, the beacons its start subscribed to teach it nothing more of that video.
    viewer.release(&a, &root).await.unwrap();
    assert!(viewer.sources(&a).is_empty());
    let other_dir = scratch("repair-other-seed");
    vector_package(&other_dir);
    let other = Daemon::start(Config {
        keys: Some(Keys::generate()),
        store: other_dir.join("store"),
        relays: vec![relay_url.clone()],
        iroh_relays: vec![iroh_url.clone()],
        seed: vec![a.clone()],
        ..Config::default()
    })
    .await
    .unwrap();
    until_state(&other, &a, &VideoState::Seeding).await;
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert!(
        viewer.sources(&a).is_empty(),
        "a released video learned a seeder"
    );

    other.shutdown().await;
    viewer.shutdown().await;
    client.shutdown().await;
    seeder.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_kept_video_holds_the_renditions_played_of_the_revision_decided_on() {
    let (_iroh, iroh_url) = iroh_relay().await;
    let seed_dir = scratch("kept-renditions-seed");
    let creator = Keys::generate();
    let (event, manifest, list) = two_rendition_package(&seed_dir, &creator).await;
    let (a, root) = (manifest.a_tag(), manifest.root_hex());
    let seeder = Daemon::start(Config {
        keys: Some(Keys::generate()),
        store: seed_dir.join("store"),
        iroh_relays: vec![iroh_url.clone()],
        seed: vec![a.clone()],
        embed_relay: Some("127.0.0.1:0".parse().unwrap()),
        ..Config::default()
    })
    .await
    .unwrap();
    let relay_url = seeder.relay_url.clone().unwrap();
    let client = Relays::connect(std::slice::from_ref(&relay_url), Duration::from_secs(10))
        .await
        .unwrap();
    client.publish(&event).await.unwrap();
    until_state(&seeder, &a, &VideoState::Seeding).await;

    // The desktop viewer keeps what played: 360p.
    let viewer_dir = scratch("kept-renditions-viewer");
    let desktop = |store: PathBuf| Config {
        keys: Some(Keys::generate()),
        store,
        relays: vec![relay_url.clone()],
        iroh_relays: vec![iroh_url.clone()],
        internal_origin: true,
        seed_watched: true,
        keep_on_request: true,
        no_portmapper: true,
        public_addrs_only: true,
        ..Config::default()
    };
    let viewer = Daemon::start(desktop(viewer_dir.clone())).await.unwrap();
    viewer.watch(&a, WAIT).await.unwrap();
    let ids = ["360p".to_owned()];
    assert!(
        viewer
            .keep(&a, &root, Some(&["1080p".to_owned()]))
            .await
            .is_err(),
        "a rendition the video lacks"
    );
    assert!(viewer.keep(&a, &root, Some(&ids)).await.unwrap());
    until_state(&viewer, &a, &VideoState::Seeding).await;
    let store = FsStore::open(&viewer_dir).unwrap();
    for f in rendition_files(&list, "360p") {
        assert!(store.has(&f.sha256), "{} fetched", f.name);
    }
    for f in rendition_files(&list, "720p") {
        assert!(!store.has(&f.sha256), "{} never fetched", f.name);
    }
    // What plays is not what is kept: the player may still switch to 720p, its misses
    // pulled on demand.
    let seg_720 = rendition_files(&list, "720p")
        .into_iter()
        .find(|f| f.role == Role::Segment)
        .unwrap();
    let path_720 = format!("/{root}/{}.m4s", seg_720.sha256);
    let played = viewer
        .origin()
        .unwrap()
        .respond(&hyper::Method::GET, &path_720)
        .await;
    assert_eq!(played.status(), StatusCode::OK, "720p still plays");
    // That play's pull fetched the whole 720p rendition, not the keep: gone again, for what
    // follows.
    for f in rendition_files(&list, "720p") {
        store.remove(&f.sha256).unwrap();
    }
    viewer.shutdown().await;

    // At its next start it is bound to that revision and those renditions. A revision it
    // did not decide on is neither fetched nor seeded.
    let other = "0".repeat(64);
    let elsewhere = scratch("kept-renditions-other");
    let bound = Daemon::start(Config {
        fetch: vec![a.clone()],
        revisions: [(a.clone(), other.clone())].into(),
        ..desktop(elsewhere.clone())
    })
    .await
    .unwrap();
    let failed = tokio::time::timeout(WAIT, async {
        loop {
            if let Some(VideoState::Failed(e)) = bound.state().get(&a) {
                return e.clone();
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    })
    .await
    .expect("a fetch bound to another revision fails");
    assert!(failed.contains("not the one kept"), "{failed}");
    assert!(
        !FsStore::open(&elsewhere).unwrap().has(&root),
        "nothing of the current revision is fetched"
    );
    bound.shutdown().await;

    // Its hash list rotted on disk while the app was closed: fetched again, then the rest.
    let list_path = store.dir().join(&root);
    let mut rotted = std::fs::read(&list_path).unwrap();
    rotted[0] ^= 1;
    std::fs::write(&list_path, &rotted).unwrap();
    assert!(store.get(&root).is_err());
    let again = Daemon::start(Config {
        fetch: vec![a.clone()],
        revisions: [(a.clone(), root.clone())].into(),
        renditions: [(a.clone(), ids.to_vec())].into(),
        ..desktop(viewer_dir.clone())
    })
    .await
    .unwrap();
    until_state(&again, &a, &VideoState::Seeding).await;
    assert!(store.get(&root).is_ok(), "the hash list fetched again");
    for f in rendition_files(&list, "720p") {
        assert!(!store.has(&f.sha256), "{} still not fetched", f.name);
    }
    // Played after the restart, it plays in every rendition: the kept selection is what is
    // seeded, not what the player may ask for.
    again.watch(&a, WAIT).await.unwrap();
    let played = again
        .origin()
        .unwrap()
        .respond(&hyper::Method::GET, &path_720)
        .await;
    assert_eq!(
        played.status(),
        StatusCode::OK,
        "720p plays after a restart"
    );
    again.shutdown().await;

    // A revision bound to a video not given, or that is no sha256, is refused at start.
    let refused_dir = scratch("kept-renditions-refused");
    for revisions in [
        [("30063:x:nfx:testnet:1:nothing".to_owned(), root.clone())].into(),
        [(a.clone(), "not-a-root".to_owned())].into(),
    ] {
        assert!(
            Daemon::start(Config {
                fetch: vec![a.clone()],
                revisions,
                ..desktop(refused_dir.clone())
            })
            .await
            .is_err()
        );
    }

    client.shutdown().await;
    seeder.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_keeping_viewer_fetches_under_an_id_its_beacons_never_name() {
    let (_iroh, iroh_url) = iroh_relay().await;
    let seed_dir = scratch("apart-seed");
    let (event, manifest, _) = vector_package(&seed_dir);
    let a = manifest.a_tag();
    let seeder = Daemon::start(Config {
        keys: Some(Keys::generate()),
        store: seed_dir.join("store"),
        iroh_relays: vec![iroh_url.clone()],
        seed: vec![a.clone()],
        embed_relay: Some("127.0.0.1:0".parse().unwrap()),
        ..Config::default()
    })
    .await
    .unwrap();
    // An operator's seeder keeps one endpoint for both.
    assert_eq!(seeder.node().fetch_id(), seeder.node().id());
    let relay_url = seeder.relay_url.clone().unwrap();
    let client = Relays::connect(std::slice::from_ref(&relay_url), Duration::from_secs(10))
        .await
        .unwrap();
    let mut beacons = client
        .watch_beacons(manifest.addr.namespace(), std::slice::from_ref(&a))
        .await
        .unwrap();
    client.publish(&event).await.unwrap();
    // The desktop viewer's settings.
    let viewer_keys = Keys::generate();
    let viewer_dir = scratch("apart-viewer");
    let viewer = Daemon::start(Config {
        keys: Some(viewer_keys.clone()),
        store: viewer_dir.clone(),
        relays: vec![relay_url.clone()],
        iroh_relays: vec![iroh_url.clone()],
        internal_origin: true,
        seed_watched: true,
        keep_on_request: true,
        no_portmapper: true,
        public_addrs_only: true,
        ..Config::default()
    })
    .await
    .unwrap();
    let (serving, fetching) = (viewer.node().id(), viewer.node().fetch_id());
    assert_ne!(
        serving, fetching,
        "the viewer fetches under the id it serves with"
    );

    viewer.watch(&a, WAIT).await.unwrap();
    assert!(
        viewer.keep(&a, &manifest.root_hex(), None).await.unwrap(),
        "kept"
    );
    until_state(&viewer, &a, &VideoState::Seeding).await;

    // The seeder was dialled for the watch and for the keep from the fetching id alone: it
    // has never met the id the viewer serves with.
    let met = seeder.node().endpoint();
    assert!(
        met.remote_info(fetching).await.is_some(),
        "the seeder was never dialled from the fetching id"
    );
    assert!(
        met.remote_info(serving).await.is_none(),
        "the seeder was dialled from the id the viewer serves with"
    );

    // What the viewer announces names the id it serves with, never the one it fetches with.
    let beacon = next_beacon_from(&mut beacons, &viewer_keys.public_key().to_hex()).await;
    let node = beacon
        .content
        .endpoints
        .iter()
        .find_map(|e| match e {
            nfx_proto::beacon::Endpoint::Iroh { node, .. } => Some(node.clone()),
            _ => None,
        })
        .expect("an iroh endpoint");
    assert_eq!(node, serving.to_string());
    assert_ne!(node, fetching.to_string());

    client.shutdown().await;
    viewer.shutdown().await;
    seeder.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn rating_settings_that_cannot_work_are_refused_at_start() {
    // NFX-16: ratings are read only with the user's key and general relays, and every
    // key is 64 lowercase hex by the time it reaches the daemon.
    let root = "ab".repeat(32);
    let relay = || vec!["wss://relay.example".to_string()];
    for (name, rating_root, rating_trusted, general_relays, why) in [
        (
            "rating-no-relay",
            Some(root.clone()),
            vec![],
            vec![],
            "--rating-root needs --general-relay",
        ),
        (
            "relay-no-root",
            None,
            vec![],
            relay(),
            "--general-relay needs --rating-root",
        ),
        (
            "trusted-no-root",
            None,
            vec![root.clone()],
            vec![],
            "--rating-trusted needs --rating-root",
        ),
        (
            "root-uppercase",
            Some("AB".repeat(32)),
            vec![],
            relay(),
            "not 64 lowercase hex",
        ),
        (
            "trusted-short",
            Some(root.clone()),
            vec!["ab".to_string()],
            relay(),
            "not 64 lowercase hex",
        ),
    ] {
        let err = Daemon::start(Config {
            keys: Some(Keys::generate()),
            store: tmp(name),
            rating_root,
            rating_trusted,
            general_relays,
            ..Config::default()
        })
        .await
        .err()
        .expect("refused");
        assert!(err.to_string().contains(why), "{name}: {err}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn iroh_bind_and_external_addresses_that_cannot_work_are_refused_at_start() {
    let sa = |s: &str| -> SocketAddr { s.parse().unwrap() };
    let relay: RelayUrl = "https://relay.ours.example/".parse().unwrap();
    for (name, relay_only, bind, external, why) in [
        (
            "bind-relay-only",
            true,
            Some(sa("0.0.0.0:7843")),
            vec![],
            "relay-only node has no direct address",
        ),
        (
            "bind-port-0",
            false,
            Some(sa("0.0.0.0:0")),
            vec![],
            "--iroh-bind 0.0.0.0:0: port 0 is not a fixed port",
        ),
        (
            "external-no-bind",
            false,
            None,
            vec![sa("203.0.113.7:7843")],
            "--iroh-external needs --iroh-bind",
        ),
        (
            "external-five",
            false,
            Some(sa("0.0.0.0:7843")),
            vec![sa("203.0.113.7:7843"); 5],
            "at most 4",
        ),
        (
            "external-unspecified",
            false,
            Some(sa("0.0.0.0:7843")),
            vec![sa("0.0.0.0:7843")],
            "--iroh-external 0.0.0.0:7843: not an address a peer can dial",
        ),
        (
            "external-port-0",
            false,
            Some(sa("0.0.0.0:7843")),
            vec![sa("203.0.113.7:0")],
            "not an address a peer can dial",
        ),
        (
            "external-multicast",
            false,
            Some(sa("0.0.0.0:7843")),
            vec![sa("224.0.0.1:7843")],
            "not an address a peer can dial",
        ),
        (
            "external-broadcast",
            false,
            Some(sa("0.0.0.0:7843")),
            vec![sa("255.255.255.255:7843")],
            "not an address a peer can dial",
        ),
        (
            "external-v6-unspecified",
            false,
            Some(sa("[::]:7843")),
            vec![sa("[::]:7843")],
            "not an address a peer can dial",
        ),
    ] {
        let err = Daemon::start(Config {
            keys: Some(Keys::generate()),
            store: tmp(name),
            relay_only,
            iroh_relays: vec![relay.clone()],
            iroh_bind: bind,
            iroh_external: external,
            ..Config::default()
        })
        .await
        .err()
        .expect("refused");
        assert!(err.to_string().contains(why), "{name}: {err}");
    }

    // A fixed port that is taken is an error, never a quiet fallback to a random one.
    let taken = std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let err = Daemon::start(Config {
        keys: Some(Keys::generate()),
        store: tmp("bind-taken"),
        iroh_bind: Some(taken.local_addr().unwrap()),
        ..Config::default()
    })
    .await
    .err()
    .expect("refused");
    drop(taken);
    assert!(!err.to_string().is_empty());

    // Bound and advertised: the external address, and no loopback or private address.
    let port = ports::free_port();
    let external = sa(&format!("203.0.113.7:{port}"));
    let ok = Daemon::start(Config {
        keys: Some(Keys::generate()),
        store: tmp("bind-ok"),
        iroh_bind: Some(sa(&format!("0.0.0.0:{port}"))),
        iroh_external: vec![external],
        ..Config::default()
    })
    .await
    .expect("starts");
    let advertised: Vec<SocketAddr> = ok.node().addr().ip_addrs().copied().collect();
    assert!(advertised.contains(&external), "{advertised:?}");
    assert!(
        advertised
            .iter()
            .all(|a| *a == external || nfx_node::node::is_public(a)),
        "{advertised:?}"
    );
    ok.shutdown().await;
}

/// Wait until `a`'s state matches `want`, failing after `limit`.
async fn until_matches(
    daemon: &Daemon,
    a: &str,
    limit: Duration,
    want: impl Fn(&VideoState) -> bool,
) {
    tokio::time::timeout(limit, async {
        loop {
            match daemon.state().get(a) {
                Some(s) if want(s) => return,
                Some(VideoState::Failed(e)) => panic!("{a} failed: {e}"),
                _ => tokio::time::sleep(Duration::from_millis(200)).await,
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("{a}: {:?}", daemon.state()));
}

/// An iroh relay URL on loopback with nothing behind it (yet), and its port.
fn relay_not_up() -> (u16, RelayUrl) {
    let port = ports::free_port();
    (port, format!("http://127.0.0.1:{port}").parse().unwrap())
}

/// The iroh endpoint of the next beacon `watch` hears.
async fn next_iroh_endpoint(watch: &mut nfx_node::nostr::BeaconWatch) -> (String, Vec<String>) {
    let beacon = tokio::time::timeout(WAIT, watch.next())
        .await
        .expect("a beacon")
        .expect("a beacon");
    beacon
        .content
        .endpoints
        .iter()
        .find_map(|e| match e {
            nfx_proto::beacon::Endpoint::Iroh { relay, addrs, .. } => {
                Some((relay.clone(), addrs.clone()))
            }
            _ => None,
        })
        .expect("an iroh endpoint")
}

#[tokio::test(flavor = "multi_thread")]
async fn a_seeder_with_an_external_address_seeds_at_once_whatever_its_iroh_relay_does() {
    let (_, dead) = relay_not_up();
    let seed_dir = tmp("external-no-wait");
    let (event, manifest, _) = vector_package(&seed_dir);
    let a = manifest.a_tag();
    let port = ports::free_port();
    let external: SocketAddr = format!("203.0.113.7:{port}").parse().unwrap();
    let started = std::time::Instant::now();
    let seeder = Daemon::start(Config {
        keys: Some(Keys::generate()),
        store: seed_dir.join("store"),
        iroh_relays: vec![dead],
        iroh_bind: Some(format!("0.0.0.0:{port}").parse().unwrap()),
        iroh_external: vec![external],
        seed: vec![a.clone()],
        embed_relay: Some("127.0.0.1:0".parse().unwrap()),
        ..Config::default()
    })
    .await
    .unwrap();
    // No wait for the relay at start (a node without an external address waits 10 s there).
    assert!(
        started.elapsed() < Duration::from_secs(8),
        "start took {:?}",
        started.elapsed()
    );
    let relay_url = seeder.relay_url.clone().unwrap();
    let client = Relays::connect(std::slice::from_ref(&relay_url), Duration::from_secs(10))
        .await
        .unwrap();
    let mut beacons = client
        .watch_beacons(manifest.addr.namespace(), std::slice::from_ref(&a))
        .await
        .unwrap();
    client.publish(&event).await.unwrap();
    // Nor before seeding: it seeds and announces its external address, with no relay.
    until_state_within(&seeder, &a, &VideoState::Seeding, Duration::from_secs(20)).await;
    let (relay, addrs) = next_iroh_endpoint(&mut beacons).await;
    assert!(relay.is_empty(), "{relay}");
    assert!(addrs.contains(&external.to_string()), "{addrs:?}");
    client.shutdown().await;
    seeder.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_seeder_whose_iroh_relay_never_comes_up_seeds_without_it_after_the_wait() {
    let (_, dead) = relay_not_up();
    let seed_dir = tmp("relay-never");
    let (event, manifest, _) = vector_package(&seed_dir);
    let a = manifest.a_tag();
    let seeder = Daemon::start(Config {
        keys: Some(Keys::generate()),
        store: seed_dir.join("store"),
        iroh_relays: vec![dead],
        seed: vec![a.clone()],
        embed_relay: Some("127.0.0.1:0".parse().unwrap()),
        ..Config::default()
    })
    .await
    .unwrap();
    let started = std::time::Instant::now();
    let relay_url = seeder.relay_url.clone().unwrap();
    let client = Relays::connect(std::slice::from_ref(&relay_url), Duration::from_secs(10))
        .await
        .unwrap();
    let mut beacons = client
        .watch_beacons(manifest.addr.namespace(), std::slice::from_ref(&a))
        .await
        .unwrap();
    client.publish(&event).await.unwrap();
    until_matches(
        &seeder,
        &a,
        WAIT,
        |s| matches!(s, VideoState::AwaitingRelay(why) if why.contains("127.0.0.1")),
    )
    .await;
    // The wait is bounded: it seeds without the relay, announcing its direct addresses.
    until_state_within(
        &seeder,
        &a,
        &VideoState::Seeding,
        nutflixd::daemon::RELAY_WAIT + Duration::from_secs(30),
    )
    .await;
    assert!(
        started.elapsed() + Duration::from_secs(5)
            >= nutflixd::daemon::RELAY_WAIT - Duration::from_secs(10),
        "it waited for the relay first: {:?}",
        started.elapsed()
    );
    let (relay, addrs) = next_iroh_endpoint(&mut beacons).await;
    assert!(relay.is_empty(), "{relay}");
    assert!(!addrs.is_empty(), "direct addresses still announced");
    client.shutdown().await;
    seeder.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_seeder_waits_for_an_iroh_relay_that_comes_up_late_and_then_seeds_through_it() {
    // The relay's port: free now, taken only later.
    let (port, late) = relay_not_up();
    let seed_dir = tmp("late-relay");
    let (event, manifest, list) = vector_package(&seed_dir);
    let a = manifest.a_tag();
    let seeder_keys = Keys::generate();
    // Start waits a first 10 s for the relay, then goes on without it.
    let seeder = Daemon::start(Config {
        keys: Some(seeder_keys.clone()),
        store: seed_dir.join("store"),
        iroh_relays: vec![late.clone()],
        seed: vec![a.clone()],
        embed_relay: Some("127.0.0.1:0".parse().unwrap()),
        ..Config::default()
    })
    .await
    .unwrap();
    let relay_url = seeder.relay_url.clone().unwrap();
    let client = Relays::connect(std::slice::from_ref(&relay_url), Duration::from_secs(10))
        .await
        .unwrap();
    let mut beacons = client
        .watch_beacons(manifest.addr.namespace(), std::slice::from_ref(&a))
        .await
        .unwrap();
    client.publish(&event).await.unwrap();

    // The manifest is found, the relay is not: the seeder waits (at most RELAY_WAIT) and says
    // why, and announces nothing meanwhile.
    until_matches(
        &seeder,
        &a,
        WAIT,
        |s| matches!(s, VideoState::AwaitingRelay(why) if why.contains("not reached")),
    )
    .await;
    let early = tokio::time::timeout(Duration::from_secs(3), beacons.next()).await;
    assert!(early.is_err(), "announced before the relay");

    // The relay comes up: the seeder seeds and announces.
    let _relay = {
        use iroh_relay::server::{RelayConfig, Server, ServerConfig};
        let mut config = ServerConfig::default();
        config.relay = Some(RelayConfig::new((Ipv4Addr::LOCALHOST, port)));
        Server::spawn(config).await.unwrap()
    };
    until_state_within(&seeder, &a, &VideoState::Seeding, Duration::from_secs(120)).await;

    // Its tickets carry the relay: a relay-only fetcher, which dials nothing else, fetches
    // the video through them.
    let fetcher_dir = tmp("late-relay-fetcher");
    let fetcher = Daemon::start(Config {
        keys: Some(Keys::generate()),
        store: fetcher_dir.clone(),
        relays: vec![relay_url.clone()],
        iroh_relays: vec![late.clone()],
        relay_only: true,
        fetch: vec![a.clone()],
        ..Config::default()
    })
    .await
    .unwrap();
    until_state_within(&fetcher, &a, &VideoState::Seeding, Duration::from_secs(120)).await;
    let store = FsStore::open(&fetcher_dir).unwrap();
    for f in &list.files {
        assert!(store.has(&f.sha256), "{} fetched", f.name);
    }

    client.shutdown().await;
    fetcher.shutdown().await;
    seeder.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn bridge_public_addresses_and_caps_that_cannot_work_are_refused_at_start() {
    let sa = |s: &str| -> SocketAddr { s.parse().unwrap() };
    let tracker = Some(sa("127.0.0.1:0"));
    for (name, bridge, public, max_peers, why) in [
        (
            "public-no-bridge",
            None,
            Some(sa("203.0.113.7:7844")),
            None,
            "--bridge-public needs --bridge",
        ),
        (
            "public-unspecified",
            Some(sa("127.0.0.1:0")),
            Some(sa("0.0.0.0:7844")),
            None,
            "--bridge-public 0.0.0.0:7844: not an address a browser can dial",
        ),
        (
            "public-port-0",
            Some(sa("127.0.0.1:0")),
            Some(sa("203.0.113.7:0")),
            None,
            "not an address a browser can dial",
        ),
        (
            "public-multicast",
            Some(sa("127.0.0.1:0")),
            Some(sa("239.1.2.3:7844")),
            None,
            "not an address a browser can dial",
        ),
        (
            "cap-no-bridge",
            None,
            None,
            Some(16),
            "--bridge-max-peers needs --bridge",
        ),
        (
            "cap-zero",
            Some(sa("127.0.0.1:0")),
            None,
            Some(0),
            "--bridge-max-peers 0: not 1 to 1024",
        ),
        (
            "cap-huge",
            Some(sa("127.0.0.1:0")),
            None,
            Some(1025),
            "--bridge-max-peers 1025: not 1 to 1024",
        ),
    ] {
        let err = Daemon::start(Config {
            keys: Some(Keys::generate()),
            store: tmp(name),
            embed_tracker: tracker,
            bridge,
            bridge_public: public,
            bridge_max_peers: max_peers,
            ..Config::default()
        })
        .await
        .err()
        .expect("refused");
        assert!(err.to_string().contains(why), "{name}: {err}");
    }

    // Bound on loopback, told to browsers as the public address in front of it.
    let public = sa("203.0.113.7:7844");
    let ok = Daemon::start(Config {
        keys: Some(Keys::generate()),
        store: tmp("bridge-public-ok"),
        embed_tracker: tracker,
        bridge: Some(sa("127.0.0.1:0")),
        bridge_public: Some(public),
        bridge_max_peers: Some(16),
        ..Config::default()
    })
    .await
    .expect("starts");
    assert_eq!(ok.bridge_public, Some(public));
    let bound = ok.bridge_addr.unwrap();
    assert!(bound.ip().is_loopback() && bound.port() != 0, "{bound}");
    ok.shutdown().await;

    // Without --bridge-public, browsers are told the bound address, as before.
    let plain = Daemon::start(Config {
        keys: Some(Keys::generate()),
        store: tmp("bridge-plain"),
        embed_tracker: tracker,
        bridge: Some(sa("127.0.0.1:0")),
        ..Config::default()
    })
    .await
    .expect("starts");
    assert_eq!(plain.bridge_public, plain.bridge_addr);
    plain.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn stun_settings_that_cannot_work_are_refused_at_start() {
    let sa = |s: &str| -> SocketAddr { s.parse().unwrap() };
    for (name, stun, public, why) in [
        (
            "stun-public-alone",
            None,
            Some(sa("203.0.113.7:3478")),
            "--stun-public needs --stun",
        ),
        (
            "stun-public-unspecified",
            Some(sa("127.0.0.1:0")),
            Some(sa("0.0.0.0:3478")),
            "--stun-public 0.0.0.0:3478: not an address a browser can reach",
        ),
        (
            "stun-public-port-0",
            Some(sa("127.0.0.1:0")),
            Some(sa("203.0.113.7:0")),
            "not an address a browser can reach",
        ),
        // Readers refuse a zone or an IPv4 address written as IPv6 (NFX-10 §1); announcing
        // one would make them refuse every beacon of this node.
        (
            "stun-public-zone",
            Some(sa("127.0.0.1:0")),
            Some(SocketAddr::V6(std::net::SocketAddrV6::new(
                "fe80::1".parse().unwrap(),
                3478,
                0,
                2,
            ))),
            "not an address a browser can reach",
        ),
        (
            "stun-public-mapped",
            Some(sa("127.0.0.1:0")),
            Some(sa("[::ffff:203.0.113.7]:3478")),
            "not an address a browser can reach",
        ),
    ] {
        let err = Daemon::start(Config {
            keys: Some(Keys::generate()),
            store: tmp(name),
            stun,
            stun_public: public,
            ..Config::default()
        })
        .await
        .err()
        .expect("refused");
        assert!(err.to_string().contains(why), "{name}: {err}");
    }
    // The stun port is free again after a start that failed later on (the tracker's port
    // was taken).
    let stun_port: SocketAddr = (Ipv4Addr::LOCALHOST, ports::free_port()).into();
    let taken_tcp = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let err = Daemon::start(Config {
        keys: Some(Keys::generate()),
        store: tmp("stun-then-tracker-taken"),
        stun: Some(stun_port),
        embed_tracker: Some(taken_tcp.local_addr().unwrap()),
        ..Config::default()
    })
    .await
    .err()
    .expect("refused");
    assert!(err.to_string().contains("io:"), "{err}");
    std::net::UdpSocket::bind(stun_port).expect("the stun port was let go");
    // A port already taken fails the start, not later.
    let taken = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let err = Daemon::start(Config {
        keys: Some(Keys::generate()),
        store: tmp("stun-taken"),
        stun: Some(taken.local_addr().unwrap()),
        ..Config::default()
    })
    .await
    .err()
    .expect("refused");
    assert!(err.to_string().contains("io:"), "{err}");
    // Bound on every interface and told nothing public: it answers, and announces nothing.
    let quiet = Daemon::start(Config {
        keys: Some(Keys::generate()),
        store: tmp("stun-quiet"),
        stun: Some(sa("0.0.0.0:0")),
        ..Config::default()
    })
    .await
    .expect("starts");
    assert!(quiet.stun_addr.is_some());
    assert_eq!(quiet.stun_public, None);
    quiet.shutdown().await;
    // Bound on loopback (or any address that is not public) and told nothing: the same.
    let local = Daemon::start(Config {
        keys: Some(Keys::generate()),
        store: tmp("stun-loopback"),
        stun: Some(sa("127.0.0.1:0")),
        ..Config::default()
    })
    .await
    .expect("starts");
    assert!(local.stun_addr.is_some());
    assert_eq!(local.stun_public, None);
    local.shutdown().await;
}

/// The next beacon `watch` hears.
async fn next_beacon(
    watch: &mut nfx_node::nostr::BeaconWatch,
) -> Verified<nfx_proto::beacon::Beacon> {
    tokio::time::timeout(WAIT, watch.next())
        .await
        .expect("a beacon")
        .expect("a beacon")
}

#[tokio::test(flavor = "multi_thread")]
async fn a_seeder_answers_stun_and_announces_it_in_its_beacons() {
    let seed_dir = tmp("stun-seeder");
    let (event, manifest, _) = vector_package(&seed_dir);
    let a = manifest.a_tag();
    let public: SocketAddr = "203.0.113.7:3478".parse().unwrap();
    let seeder = Daemon::start(Config {
        keys: Some(Keys::generate()),
        store: seed_dir.join("store"),
        seed: vec![a.clone()],
        embed_relay: Some("127.0.0.1:0".parse().unwrap()),
        stun: Some("127.0.0.1:0".parse().unwrap()),
        stun_public: Some(public),
        ..Config::default()
    })
    .await
    .unwrap();
    let stun = seeder.stun_addr.unwrap();
    assert!(stun.ip().is_loopback() && stun.port() != 0, "{stun}");
    assert_eq!(seeder.stun_public, Some(public));

    // A real Binding round trip with the running daemon.
    let client = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    client.connect(stun).await.unwrap();
    let txid = [0x5a; 12];
    let mut request = vec![0x00, 0x01, 0x00, 0x00, 0x21, 0x12, 0xa4, 0x42];
    request.extend_from_slice(&txid);
    client.send(&request).await.unwrap();
    let mut buf = [0u8; 1500];
    let n = tokio::time::timeout(Duration::from_secs(5), client.recv(&mut buf))
        .await
        .expect("an answer")
        .unwrap();
    assert_eq!(
        nutflixd::stun::mapped_address(&buf[..n], &txid),
        Some(client.local_addr().unwrap())
    );

    // Its beacons carry the public address as a `stun` endpoint, beside the iroh one.
    let relay_url = seeder.relay_url.clone().unwrap();
    let relays = Relays::connect(std::slice::from_ref(&relay_url), Duration::from_secs(10))
        .await
        .unwrap();
    let mut beacons = relays
        .watch_beacons(manifest.addr.namespace(), std::slice::from_ref(&a))
        .await
        .unwrap();
    relays.publish(&event).await.unwrap();
    until_state(&seeder, &a, &VideoState::Seeding).await;
    let beacon = next_beacon(&mut beacons).await;
    let stun_endpoints: Vec<_> = beacon
        .content
        .endpoints
        .iter()
        .filter_map(|e| match e {
            nfx_proto::beacon::Endpoint::Stun { addrs } => Some(addrs.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(stun_endpoints, [vec![public.to_string()]]);
    assert!(
        beacon
            .content
            .endpoints
            .iter()
            .any(|e| matches!(e, nfx_proto::beacon::Endpoint::Iroh { .. }))
    );
    relays.shutdown().await;
    seeder.shutdown().await;

    // Shut down, it answers no more.
    client.send(&request).await.unwrap();
    assert!(
        tokio::time::timeout(Duration::from_millis(500), client.recv(&mut buf))
            .await
            .map_or(true, |r| r.is_err()),
        "an answer after shutdown"
    );
}

/// A two-rendition video (720p and 360p, three 2 s segments each, fabricated bytes) as an
/// `nutflix-package` output directory, and its open manifest signed by `creator`.
async fn two_rendition_package(
    dir: &Path,
    creator: &Keys,
) -> (Event, Verified<Manifest>, HashList) {
    let store = FsStore::open(dir.join("store")).unwrap();
    let video = "nfx:testnet:1:two-renditions";
    let list = rendition_list(
        &store,
        video,
        &[("720p", "1280x720"), ("360p", "640x360")],
        "",
    );
    let bytes = list.render();
    let root = store.put(&bytes).unwrap();
    let meta = serde_json::json!({ "root": root, "video": video, "segs": list.files.len() });
    std::fs::write(dir.join("nfx.json"), meta.to_string()).unwrap();
    let package = Package::open(dir).unwrap();
    let now = unix_now();
    let manifest = package
        .manifest("Two renditions", "a test video", None, &[], now)
        .unwrap();
    let (event, manifest) = sign_manifest(creator, &manifest, now).await.unwrap();
    (event, manifest, list)
}

/// The hash list of a video at `video` in the renditions `specs` (id and resolution; three 2 s
/// segments each, fabricated bytes that `salt` makes its own), with every file in `store`. The
/// list itself is not stored.
fn rendition_list(store: &FsStore, video: &str, specs: &[(&str, &str)], salt: &str) -> HashList {
    use nfx_proto::hashlist::{FileEntry, Rendition};
    let entry = |name: String, role: Role, bytes: &[u8], dur_ms: Option<u64>| FileEntry {
        name,
        role,
        sha256: hex::encode(nfx_proto::sha256(bytes)),
        size: bytes.len() as u64,
        dur_ms,
    };
    let mut files = Vec::new();
    let mut playlists = Vec::new();
    let mut renditions = Vec::new();
    let mut media = Vec::new();
    for &(id, res) in specs {
        let init = format!("{salt}init of {id}").into_bytes();
        let mut text = format!(
            "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:2\n#EXT-X-MAP:URI=\"{}.mp4\"\n#EXT-X-INDEPENDENT-SEGMENTS\n",
            hex::encode(nfx_proto::sha256(&init))
        );
        media.push(entry(format!("init-{id}.mp4"), Role::Init, &init, None));
        store.put(&init).unwrap();
        for i in 0..3 {
            let seg = format!("{salt}{id} segment {i} ").repeat(64).into_bytes();
            text.push_str(&format!(
                "#EXTINF:2.000,\n{}.m4s\n",
                hex::encode(nfx_proto::sha256(&seg))
            ));
            media.push(entry(
                format!("{id}-seg{i}.m4s"),
                Role::Segment,
                &seg,
                Some(2000),
            ));
            store.put(&seg).unwrap();
        }
        text.push_str("#EXT-X-ENDLIST\n");
        let name = format!("r{id}.m3u8");
        playlists.push(entry(name.clone(), Role::Playlist, text.as_bytes(), None));
        store.put(text.as_bytes()).unwrap();
        renditions.push(Rendition {
            id: id.into(),
            playlist: name,
            bandwidth: 1_000_000,
            codecs: Some("avc1.64001f,mp4a.40.2".into()),
            resolution: Some(res.into()),
        });
    }
    let mut master = String::from("#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-INDEPENDENT-SEGMENTS\n");
    for (p, r) in playlists.iter().zip(&renditions) {
        master.push_str(&format!(
            "#EXT-X-STREAM-INF:BANDWIDTH=1000000,RESOLUTION={}\n{}.m3u8\n",
            r.resolution.as_deref().unwrap(),
            p.sha256
        ));
    }
    store.put(master.as_bytes()).unwrap();
    files.push(entry(
        "master.m3u8".into(),
        Role::PlaylistMaster,
        master.as_bytes(),
        None,
    ));
    files.extend(playlists);
    files.extend(media);
    HashList {
        v: 1,
        video: video.into(),
        files,
        renditions,
    }
}

/// The files of one rendition: its init and segments.
fn rendition_files<'a>(list: &'a HashList, id: &str) -> Vec<&'a nfx_proto::hashlist::FileEntry> {
    let prefix = (format!("init-{id}."), format!("{id}-seg"));
    list.files
        .iter()
        .filter(|f| f.name.starts_with(&prefix.0) || f.name.starts_with(&prefix.1))
        .collect()
}

/// A video that breaks NFX-05 is the same from every seeder: a node says so and stops, instead
/// of asking for it for ever. In half of these videos the hash list is no valid one, in the
/// others the thumbnail is a playlist, and in one a rendition's playlist names no file. An origin
/// that only serves what it is asked for needs the hash list alone.
#[tokio::test(flavor = "multi_thread")]
async fn a_video_that_breaks_the_rules_is_given_up() {
    use iroh_blobs::api::blobs::AddBytesOptions;
    use iroh_blobs::hashseq::HashSeq;
    use iroh_blobs::ticket::BlobTicket;
    use iroh_blobs::{BlobFormat, HashAndFormat};
    use nfx_node::node::{Node, NodeConfig};
    use nfx_node::nostr::sign_beacon;
    use nfx_node::video::meta_members;
    use nfx_proto::beacon::{BeaconContent, Chunks, Endpoint};
    use nfx_proto::namespace::VideoAddr;

    const SOON: Duration = Duration::from_secs(30);
    let (_iroh, iroh_url) = iroh_relay().await;
    let dir = scratch("refused-seed");
    let (_, honest, list) = vector_package(&dir);
    let store = FsStore::open(dir.join("store")).unwrap();
    let playlist = b"#EXTM3U\n#EXTINF:2,\nhttps://tracker.example/x.ts\n";
    // A seeder that checks nothing.
    let hostile = Node::spawn(NodeConfig {
        relays: vec![iroh_url.clone()],
        no_portmapper: true,
        ..NodeConfig::default()
    })
    .await
    .unwrap();
    hostile.online(WAIT).await.unwrap();
    let blobs = hostile.blobs();
    let creator = Keys::generate();
    let mut videos = Vec::new();
    for id in [
        "list-fetched",
        "list-kept",
        "list-pulled",
        "list-watched",
        "list-added",
        "thumb-added",
        "thumb-fetched",
        "thumb-pulled",
        "thumb-kept",
        "bare-added",
    ] {
        let mut list = list.clone();
        list.video = format!("nfx:testnet:1:{id}");
        if id.starts_with("list") {
            list.v = 2;
        } else if id.starts_with("bare") {
            let sha_of = |name: &str| {
                let file = list.files.iter().find(|f| f.name == name);
                file.unwrap().sha256.clone()
            };
            let (playlist, bare) = (list.renditions[0].playlist.clone(), "#EXTM3U\n");
            let master = String::from_utf8(store.get(&sha_of("master.m3u8")).unwrap()).unwrap();
            let master = master.replace(&sha_of(&playlist), &store.put(bare.as_bytes()).unwrap());
            for (name, text) in [(playlist.as_str(), bare), ("master.m3u8", &master)] {
                let file = list.files.iter_mut().find(|f| f.name == name).unwrap();
                file.sha256 = store.put(text.as_bytes()).unwrap();
                file.size = text.len() as u64;
            }
        } else {
            let thumb = list.files.iter_mut().find(|f| f.role == Role::Thumb);
            let thumb = thumb.unwrap();
            thumb.sha256 = store.put(playlist).unwrap();
            thumb.size = playlist.len() as u64;
        }
        let root = store.put(&list.render()).unwrap();
        let manifest = Manifest {
            addr: VideoAddr::parse(&list.video).unwrap(),
            root: nfx_proto::sha256(&list.render()),
            thumb: None,
            license: License::Open,
            ..honest.clone().into_inner()
        };
        let (event, manifest) = sign_manifest(&creator, &manifest, unix_now())
            .await
            .unwrap();
        let mut hashes = Vec::new();
        for sha in meta_members(&root, &list) {
            let added = blobs.add_bytes(store.get(&sha).unwrap()).await;
            hashes.push(added.unwrap().hash);
        }
        let seq = AddBytesOptions {
            data: hashes.into_iter().collect::<HashSeq>().into_inner(),
            format: BlobFormat::HashSeq,
        };
        let hash = blobs.add_bytes_with_opts(seq).await.unwrap().hash;
        let tag = HashAndFormat::hash_seq(hash);
        blobs.tags().create(tag).await.unwrap();
        let meta = BlobTicket::new(hostile.addr(), hash, BlobFormat::HashSeq);
        let content = BeaconContent {
            v: 1,
            video: manifest.addr.clone(),
            endpoints: vec![Endpoint::Iroh {
                node: hostile.id().to_string(),
                relay: iroh_url.to_string(),
                addrs: vec![],
                tickets: [("meta".to_owned(), meta.to_string())].into(),
            }],
            skipped: vec![],
            chunks: Chunks::All,
            price_hint: 0,
            accepts_mints: vec![],
            free: true,
        };
        videos.push((manifest.a_tag(), event, content));
    }
    let of = |id: &str| -> String {
        let (a, ..) = videos.iter().find(|(a, ..)| a.ends_with(id)).unwrap();
        a.clone()
    };

    let own = scratch("refused-node");
    let daemon = Daemon::start(Config {
        keys: Some(Keys::generate()),
        store: own.join("store"),
        iroh_relays: vec![iroh_url.clone()],
        embed_relay: Some("127.0.0.1:0".parse().unwrap()),
        internal_origin: true,
        no_portmapper: true,
        fetch: ["list-fetched", "list-kept", "thumb-fetched"]
            .map(of)
            .into(),
        pull: ["list-pulled", "thumb-pulled", "thumb-kept"].map(of).into(),
        renditions: ["list-kept", "thumb-kept"]
            .map(|id| (of(id), vec!["720p".to_owned()]))
            .into(),
        ..Config::default()
    })
    .await
    .unwrap();
    let relay = daemon.relay_url.clone().unwrap();
    let client = Relays::connect(std::slice::from_ref(&relay), WAIT)
        .await
        .unwrap();
    for (_, event, _) in &videos {
        client.publish(event).await.unwrap();
    }
    let announced = videos.clone();
    let announcing = tokio::spawn(async move {
        loop {
            // Another key each time: a relay passes on one beacon of a key in 20 seconds.
            let seeder = Keys::generate();
            for (a, _, content) in &announced {
                let beacon = sign_beacon(&seeder, a, content, unix_now(), 60).await;
                let _ = client.publish(&beacon.unwrap()).await;
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    });

    for id in ["thumb-pulled", "thumb-kept"] {
        until_state_within(&daemon, &of(id), &VideoState::Serving, SOON).await;
    }
    for id in ["list-fetched", "list-kept", "list-pulled", "thumb-fetched"] {
        let a = of(id);
        let failed = tokio::time::timeout(SOON, async {
            loop {
                if let Some(VideoState::Failed(why)) = daemon.state().get(&a) {
                    return why.clone();
                }
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        })
        .await;
        let why = failed.unwrap_or_else(|_| panic!("{id}: {:?}", daemon.state().get(&a)));
        assert!(why.contains("refused: "), "{id}: {why}");
    }
    // Its viewer is told so too, long before the end of the wait for a seeder, and so is whoever
    // asks how the video stands.
    let a = of("list-watched");
    let watched = tokio::time::timeout(SOON, daemon.watch(&a, 10 * SOON)).await;
    let why = watched.expect("an answer").unwrap_err().to_string();
    assert!(why.contains("refused: "), "{why}");
    assert_eq!(daemon.state().get(&a), Some(&VideoState::Failed(why)));
    // One to add is refused before its size is weighed, and nothing of it stays. So it is the
    // next time, when the node has the files that were not refused.
    for id in ["list-added", "thumb-added", "bare-added"].repeat(2) {
        let a = of(id);
        let asked = std::sync::atomic::AtomicBool::new(false);
        let add = daemon.add(&a, 10 * SOON, |_, _| {
            asked.store(true, std::sync::atomic::Ordering::Relaxed);
            false
        });
        let added = tokio::time::timeout(SOON, add).await.expect("an answer");
        assert!(
            matches!(&added, Err(StartError::Broken(why)) if why.contains("refused: ")),
            "{id}: {added:?}"
        );
        assert!(!asked.into_inner(), "{id}");
        assert_eq!(daemon.state().get(&a), None, "{id}");
    }

    announcing.abort();
    daemon.shutdown().await;
    hostile.shutdown().await.unwrap();
}

/// The next beacon `watch` hears from `seeder`.
async fn next_beacon_from(
    watch: &mut nfx_node::nostr::BeaconWatch,
    seeder: &str,
) -> Verified<nfx_proto::beacon::Beacon> {
    loop {
        let beacon = next_beacon(watch).await;
        if beacon.seeder == seeder {
            return beacon;
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_node_holds_serves_and_announces_only_the_renditions_it_names() {
    use nfx_proto::beacon::{Chunks, Endpoint};
    let (_iroh, iroh_url) = iroh_relay().await;
    let seed_dir = tmp("held-seed");
    let creator = Keys::generate();
    let (event, manifest, list) = two_rendition_package(&seed_dir, &creator).await;
    let a = manifest.a_tag();
    assert_eq!(list.renditions.len(), 2);
    let (r720, r360) = (
        rendition_files(&list, "720p"),
        rendition_files(&list, "360p"),
    );
    assert_eq!((r720.len(), r360.len()), (4, 4));

    // A seeds every rendition, and runs the relay everyone else uses.
    let a_keys = Keys::generate();
    let seeder = Daemon::start(Config {
        keys: Some(a_keys.clone()),
        store: seed_dir.join("store"),
        iroh_relays: vec![iroh_url.clone()],
        seed: vec![a.clone()],
        embed_relay: Some("127.0.0.1:0".parse().unwrap()),
        ..Config::default()
    })
    .await
    .unwrap();
    let relay_url = seeder.relay_url.clone().unwrap();
    let client = Relays::connect(std::slice::from_ref(&relay_url), Duration::from_secs(10))
        .await
        .unwrap();
    let mut beacons = client
        .watch_beacons(manifest.addr.namespace(), std::slice::from_ref(&a))
        .await
        .unwrap();
    assert_eq!(client.publish(&event).await.unwrap(), 1);
    until_state(&seeder, &a, &VideoState::Seeding).await;

    // B fetches only 360p, serves it on its origin and bridge, and seeds it.
    let b_keys = Keys::generate();
    let b_store_dir = tmp("held-b-store");
    let https = "https://origin.example/nfx";
    let b = Daemon::start(Config {
        keys: Some(b_keys.clone()),
        store: b_store_dir.clone(),
        relays: vec![relay_url.clone()],
        iroh_relays: vec![iroh_url.clone()],
        fetch: vec![a.clone()],
        renditions: [(a.clone(), vec!["360p".to_owned()])].into(),
        origin: Some("127.0.0.1:0".parse().unwrap()),
        https_url: Some(https.into()),
        embed_tracker: Some("127.0.0.1:0".parse().unwrap()),
        bridge: Some("127.0.0.1:0".parse().unwrap()),
        tracker_public_url: Some("ws://127.0.0.1:1/announce".into()),
        ..Config::default()
    })
    .await
    .unwrap();
    until_state(&b, &a, &VideoState::Seeding).await;

    // B holds the hash list, every playlist, and 360p's files, and none of 720p's.
    let b_store = FsStore::open(&b_store_dir).unwrap();
    assert!(b_store.has(&manifest.root_hex()));
    for f in list.files.iter().filter(|f| !r720.contains(f)) {
        assert!(b_store.has(&f.sha256), "{} fetched", f.name);
    }
    for f in &r720 {
        assert!(!b_store.has(&f.sha256), "{} not fetched", f.name);
    }

    // Its origin serves the meta files and 360p, and answers 404 for 720p's files.
    let origin = b.origin_addr.unwrap();
    let root = manifest.root_hex();
    assert_eq!(
        get(origin, &format!("/{root}/master.m3u8")).await.0,
        StatusCode::OK
    );
    for f in list.files.iter().filter(|f| f.role == Role::Playlist) {
        assert_eq!(
            get(origin, &format!("/{}.m3u8", f.sha256)).await.0,
            StatusCode::OK
        );
    }
    for f in &r360 {
        assert_eq!(
            get(origin, &format!("/{root}/{}.m4s", f.sha256)).await.0,
            StatusCode::OK,
            "{}",
            f.name
        );
    }
    for f in &r720 {
        assert_eq!(
            get(origin, &format!("/{root}/{}.m4s", f.sha256)).await.0,
            StatusCode::NOT_FOUND,
            "{}",
            f.name
        );
        assert_eq!(
            get(origin, &format!("/{}", f.sha256)).await.0,
            StatusCode::NOT_FOUND
        );
    }

    // Its beacons tell the truth: a ticket for 360p and meta only, the origin and the bridge
    // name 360p, and `chunks` counts the 7 of 11 files it holds.
    let beacon = next_beacon_from(&mut beacons, &b_keys.public_key().to_hex()).await;
    let content = &beacon.content;
    let tickets = content.endpoints.iter().find_map(|e| match e {
        Endpoint::Iroh { tickets, .. } => Some(tickets.keys().cloned().collect::<Vec<_>>()),
        _ => None,
    });
    assert_eq!(tickets.unwrap(), ["360p", "meta"]);
    assert!(content.endpoints.contains(&Endpoint::Https {
        url: https.into(),
        renditions: vec!["360p".into()],
    }));
    let webrtc = content.endpoints.iter().find_map(|e| match e {
        Endpoint::Webrtc { renditions, .. } => Some(renditions.clone()),
        _ => None,
    });
    assert_eq!(
        webrtc.unwrap(),
        ["360p"],
        "the bridge joins 360p's swarm only"
    );
    assert_eq!(content.chunks, Chunks::Count(7));
    assert_eq!(list.files.len(), 11);
    // Its tracker still admits both swarms: browsers watching 720p may meet there.
    let tracker = b.tracker().unwrap();
    for id in ["720p", "360p"] {
        assert!(
            tracker.admits(&manifest.addr.web_tracker_infohash(id)),
            "{id}"
        );
    }

    // A, which holds everything, says so.
    let full = next_beacon_from(&mut beacons, &a_keys.public_key().to_hex()).await;
    let tickets = full.content.endpoints.iter().find_map(|e| match e {
        Endpoint::Iroh { tickets, .. } => Some(tickets.keys().cloned().collect::<Vec<_>>()),
        _ => None,
    });
    assert_eq!(tickets.unwrap(), ["360p", "720p", "meta"]);
    assert_eq!(full.content.chunks, Chunks::All);

    // A fetcher asking for a rendition the hash list lacks fails, naming those it has.
    let c = Daemon::start(Config {
        keys: Some(Keys::generate()),
        store: tmp("held-c-store"),
        relays: vec![relay_url.clone()],
        iroh_relays: vec![iroh_url.clone()],
        fetch: vec![a.clone()],
        renditions: [(a.clone(), vec!["1080p".to_owned()])].into(),
        ..Config::default()
    })
    .await
    .unwrap();
    let failed = tokio::time::timeout(WAIT, async {
        loop {
            if let Some(VideoState::Failed(why)) = c.state().get(&a) {
                return why.clone();
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    })
    .await
    .expect("the fetch fails");
    assert!(
        failed.contains("no rendition \"1080p\"") && failed.contains("720p, 360p"),
        "{failed}"
    );
    c.shutdown().await;

    // B's store, holding 360p only, seeds as 360p; seeding it whole is refused.
    b.shutdown().await;
    let d_keys = Keys::generate();
    let d = Daemon::start(Config {
        keys: Some(d_keys.clone()),
        store: b_store_dir.clone(),
        relays: vec![relay_url.clone()],
        seed: vec![a.clone()],
        renditions: [(a.clone(), vec!["360p".to_owned()])].into(),
        ..Config::default()
    })
    .await
    .unwrap();
    until_state(&d, &a, &VideoState::Seeding).await;
    let beacon = next_beacon_from(&mut beacons, &d_keys.public_key().to_hex()).await;
    assert_eq!(beacon.content.chunks, Chunks::Count(7));
    d.shutdown().await;
    let whole = Daemon::start(Config {
        keys: Some(Keys::generate()),
        store: b_store_dir.clone(),
        relays: vec![relay_url.clone()],
        seed: vec![a.clone()],
        ..Config::default()
    })
    .await
    .unwrap();
    tokio::time::timeout(WAIT, async {
        while !matches!(whole.state().get(&a), Some(VideoState::Failed(_))) {
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    })
    .await
    .expect("seeding a rendition it does not hold fails");
    whole.shutdown().await;

    client.shutdown().await;
    seeder.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn held_renditions_that_cannot_work_are_refused_at_start() {
    let a = "38504:0be0a67acefacebe95ed0d4253828d5524d8f314e7d65d2f153c1fb6b820250f:nfx:testnet:1:two-renditions".to_owned();
    for (renditions, why) in [
        (
            [(
                "38504:aa:nfx:testnet:1:another-video".to_owned(),
                vec!["720p".to_owned()],
            )]
            .into(),
            "not a video to seed, fetch or pull",
        ),
        ([(a.clone(), vec![])].into(), "no rendition named"),
        (
            [(a.clone(), vec!["meta".to_owned()])].into(),
            "is not a rendition id",
        ),
        (
            [(a.clone(), vec![String::new()])].into(),
            "is not a rendition id",
        ),
        (
            [(a.clone(), vec!["720p".to_owned(), "720p".to_owned()])].into(),
            "named twice",
        ),
    ] {
        let err = Daemon::start(Config {
            keys: Some(Keys::generate()),
            store: tmp("held-refused"),
            fetch: vec![a.clone()],
            renditions,
            ..Config::default()
        })
        .await
        .err()
        .expect("refused");
        assert!(err.to_string().contains(why), "{err}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn mesh_settings_that_cannot_work_are_refused_at_start() {
    let sa = |s: &str| -> SocketAddr { s.parse().unwrap() };
    let relay = || vec!["ws://127.0.0.1:9".to_owned()];
    for (name, cfg, why) in [
        (
            "mesh-bind-alone",
            Config {
                mesh_bind: Some(sa("127.0.0.1:0")),
                ..Config::default()
            },
            "--mesh-bind needs --mesh-relay",
        ),
        (
            "mesh-stun-alone",
            Config {
                mesh_stun: vec![sa("203.0.113.7:3478")],
                ..Config::default()
            },
            "--mesh-stun needs --mesh-relay",
        ),
        (
            "mesh-peers-alone",
            Config {
                mesh_max_peers: Some(4),
                ..Config::default()
            },
            "--mesh-max-peers needs --mesh-relay",
        ),
        (
            "mesh-relay-scheme",
            Config {
                mesh_relays: vec!["https://relay.example".into()],
                ..Config::default()
            },
            "--mesh-relay https://relay.example: not a wss:// or ws:// URL",
        ),
        (
            "mesh-relay-credentials",
            Config {
                mesh_relays: vec!["wss://u:p@relay.example".into()],
                ..Config::default()
            },
            "no credentials",
        ),
        (
            "mesh-relays-nine",
            Config {
                mesh_relays: vec!["wss://relay.example".into(); 9],
                ..Config::default()
            },
            "--mesh-relay: at most 8",
        ),
        (
            "mesh-stun-five",
            Config {
                mesh_relays: relay(),
                mesh_stun: vec![sa("203.0.113.7:3478"); 5],
                ..Config::default()
            },
            "--mesh-stun: at most 4",
        ),
        (
            "mesh-stun-family",
            Config {
                mesh_relays: relay(),
                mesh_stun: vec![sa("[2001:db8::7]:3478")],
                ..Config::default()
            },
            "not a unicast address of --mesh-bind's family",
        ),
        (
            "mesh-stun-port-0",
            Config {
                mesh_relays: relay(),
                mesh_stun: vec![sa("203.0.113.7:0")],
                ..Config::default()
            },
            "not a unicast address",
        ),
        (
            "mesh-peers-0",
            Config {
                mesh_relays: relay(),
                mesh_max_peers: Some(0),
                ..Config::default()
            },
            "--mesh-max-peers 0: not 1 to 1024",
        ),
        (
            "mesh-relay-only",
            Config {
                mesh_relays: relay(),
                relay_only: true,
                iroh_relays: vec!["https://relay.example".parse().unwrap()],
                ..Config::default()
            },
            "a relay-only node opens no direct UDP",
        ),
        (
            "mesh-public-alone",
            Config {
                mesh_public: Some(sa("8.8.8.8:7845")),
                ..Config::default()
            },
            "--mesh-public needs --mesh-relay",
        ),
        (
            "mesh-public-no-bind",
            Config {
                mesh_relays: relay(),
                mesh_public: Some(sa("8.8.8.8:7845")),
                ..Config::default()
            },
            "--mesh-public needs --mesh-bind",
        ),
        (
            "mesh-public-ephemeral-bind",
            Config {
                mesh_relays: relay(),
                mesh_bind: Some(sa("127.0.0.1:0")),
                mesh_public: Some(sa("8.8.8.8:7845")),
                ..Config::default()
            },
            "--mesh-bind 127.0.0.1:0: port 0 is not a fixed port",
        ),
        (
            "mesh-public-private",
            Config {
                mesh_relays: relay(),
                mesh_bind: Some(sa("127.0.0.1:7845")),
                mesh_public: Some(sa("10.0.0.28:7845")),
                ..Config::default()
            },
            "--mesh-public 10.0.0.28:7845: not a public unicast address",
        ),
        (
            "mesh-public-documentation",
            Config {
                mesh_relays: relay(),
                mesh_bind: Some(sa("127.0.0.1:7845")),
                mesh_public: Some(sa("203.0.113.7:7845")),
                ..Config::default()
            },
            "not a public unicast address",
        ),
        (
            "mesh-public-port-0",
            Config {
                mesh_relays: relay(),
                mesh_bind: Some(sa("127.0.0.1:7845")),
                mesh_public: Some(sa("8.8.8.8:0")),
                ..Config::default()
            },
            "not a public unicast address with a port",
        ),
        (
            "mesh-public-multicast",
            Config {
                mesh_relays: relay(),
                mesh_bind: Some(sa("127.0.0.1:7845")),
                mesh_public: Some(sa("224.0.0.1:7845")),
                ..Config::default()
            },
            "not a public unicast address",
        ),
        (
            "mesh-public-family",
            Config {
                mesh_relays: relay(),
                mesh_bind: Some(sa("127.0.0.1:7845")),
                mesh_public: Some(sa("[2001:4860:4860::8888]:7845")),
                ..Config::default()
            },
            "not of --mesh-bind's family",
        ),
    ] {
        let err = Daemon::start(Config {
            keys: Some(Keys::generate()),
            store: tmp(name),
            ..cfg
        })
        .await
        .err()
        .expect("refused");
        assert!(err.to_string().contains(why), "{name}: {err}");
    }
}

/// The next signaling event on `notes` from `session` in `room` whose `t` is `t`.
async fn next_signal(
    notes: &mut std::pin::Pin<
        Box<dyn n0_future::Stream<Item = nostr_sdk::prelude::ClientNotification> + Send>,
    >,
    room: &str,
    session: &str,
    t: &str,
) {
    use n0_future::StreamExt as _;
    use nfx_proto::signal::{self, Parsed, Signal};
    let deadline = std::time::Instant::now() + WAIT;
    loop {
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        let n = tokio::time::timeout(left, notes.next())
            .await
            .unwrap_or_else(|_| panic!("no {t} from {session}"));
        let Some(nostr_sdk::prelude::ClientNotification::Event { event, .. }) = n else {
            continue;
        };
        let ev: Event = serde_json::from_str(&event.as_json()).unwrap();
        if ev.pubkey != session {
            continue;
        }
        let me = "0".repeat(64);
        if let Ok(Parsed::Ours(r)) = signal::read(&ev, room, &me, unix_now()) {
            let got = match r.signal {
                Signal::Connect { .. } => "connect",
                Signal::Disconnect => "disconnect",
                Signal::Offer { .. } => "offer",
                Signal::Answer { .. } => "answer",
            };
            if got == t {
                return;
            }
        }
    }
}

/// Ask on `url` who seeds `a`, re-asking as a viewer does, until a tell arrives or `limit` passes.
async fn ask_until_told(url: &str, a: &str, key: u8, limit: Duration) -> Option<Event> {
    use n0_future::StreamExt as _;
    use nfx_proto::lookup::{self, KIND_LOOKUP};
    use nostr_sdk::prelude as ns;

    let secret = [key; 32];
    let viewer = ns::Client::default();
    viewer.add_relay(url).await.unwrap();
    viewer.connect().and_wait(Duration::from_secs(5)).await;
    let me = lookup::ask(&secret, a, unix_now()).unwrap().pubkey;
    let mut notes = viewer.notifications();
    viewer
        .subscribe(
            ns::Filter::new()
                .kind(ns::Kind::from(KIND_LOOKUP))
                .custom_tag(ns::SingleLetterTag::LOWERCASE_P, me.as_str()),
        )
        .await
        .unwrap();
    let told = tokio::time::timeout(limit, async {
        let mut at = unix_now();
        loop {
            let ask = lookup::ask(&secret, a, at).unwrap();
            let sent = ns::Event::from_json(serde_json::to_string(&ask).unwrap()).unwrap();
            let _ = viewer.send_event(&sent).await;
            let heard = tokio::time::timeout(Duration::from_secs(3), async {
                loop {
                    match notes.next().await {
                        Some(ns::ClientNotification::Event { event, .. }) => return Some(event),
                        Some(_) => {}
                        None => return None,
                    }
                }
            })
            .await;
            if let Ok(Some(event)) = heard {
                return serde_json::from_str::<Event>(&event.as_json()).unwrap();
            }
            at = unix_now().max(at + 1);
        }
    })
    .await
    .ok();
    viewer.shutdown().await;
    told
}

/// NFX-17 §3 through the daemon: a seeder answers an ask with the 60 s beacon it announces, and
/// with `--no-lookup` it does not answer.
#[tokio::test(flavor = "multi_thread")]
async fn a_seeder_answers_a_lookup_unless_told_not_to() {
    use nfx_proto::lookup::{self, Parsed};

    for no_lookup in [false, true] {
        let dir = tmp(&format!("lookup-{no_lookup}"));
        let (event, manifest, _) = vector_package(&dir);
        let a = manifest.a_tag();
        let keys = Keys::generate();
        let seeder = Daemon::start(Config {
            keys: Some(keys.clone()),
            store: dir.join("store"),
            seed: vec![a.clone()],
            embed_relay: Some("127.0.0.1:0".parse().unwrap()),
            embed_relay_lookup: true,
            no_lookup,
            no_portmapper: true,
            ..Config::default()
        })
        .await
        .unwrap();
        let url = seeder.relay_url.clone().unwrap();
        let relays = Relays::connect(std::slice::from_ref(&url), Duration::from_secs(10))
            .await
            .unwrap();
        relays.publish(&event).await.unwrap();
        until_state(&seeder, &a, &VideoState::Seeding).await;

        if no_lookup {
            // Longer than the answerer takes to subscribe, with a re-ask after it would have.
            let told = ask_until_told(&url, &a, 41, Duration::from_secs(7)).await;
            assert!(told.is_none(), "--no-lookup does not answer");
        } else {
            let told = ask_until_told(&url, &a, 42, Duration::from_secs(20))
                .await
                .expect("an answer");
            let Parsed::Tell(tell) = lookup::read(&told, unix_now()).unwrap() else {
                panic!("a tell")
            };
            assert_eq!(tell.seeder, keys.public_key().to_hex());
            assert_eq!(tell.a, a);
            assert_eq!(
                tell.beacon.expiration - tell.beacon.created_at,
                60,
                "the beacon lasts 60 s"
            );
        }
        relays.shutdown().await;
        seeder.shutdown().await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_seeder_with_the_mesh_is_present_in_its_room_and_leaves_it_on_shutdown() {
    use nostr_sdk::prelude as ns;
    // A general relay for the signaling: the embedded scoped relay refuses kind 25050 without
    // --embed-relay-mesh.
    let general = common::run_local_relay(ns::LocalRelay::builder()).await;
    let general_url = general.url().await.to_string();

    let seed_dir = tmp("mesh-seeder");
    let (event, manifest, _) = vector_package(&seed_dir);
    let a = manifest.a_tag();
    let keys = Keys::generate();
    let seeder = Daemon::start(Config {
        keys: Some(keys.clone()),
        store: seed_dir.join("store"),
        seed: vec![a.clone()],
        embed_relay: Some("127.0.0.1:0".parse().unwrap()),
        mesh_relays: vec![general_url.clone()],
        mesh_bind: Some("127.0.0.1:0".parse().unwrap()),
        no_portmapper: true,
        ..Config::default()
    })
    .await
    .unwrap();
    let session = seeder.mesh_session.clone().unwrap();
    assert_eq!(session.len(), 64);
    assert_ne!(
        session,
        keys.public_key().to_hex(),
        "the session key is not the node's"
    );
    assert!(seeder.mesh_addr.unwrap().ip().is_loopback());

    // Listen in the 720p room before the video is seeded.
    let room = nfx_proto::signal::Room::derive(&manifest.addr.web_stream_swarm_id("720p"));
    let listener = ns::Client::default();
    listener.add_relay(general_url.as_str()).await.unwrap();
    listener.connect().and_wait(Duration::from_secs(5)).await;
    let mut notes = listener.notifications();
    listener
        .subscribe(
            ns::Filter::new()
                .kind(ns::Kind::from(nfx_proto::signal::KIND_SIGNAL))
                .custom_tag(ns::SingleLetterTag::UPPERCASE_P, room.pubkey()),
        )
        .await
        .unwrap();

    let relays = Relays::connect(
        std::slice::from_ref(seeder.relay_url.as_ref().unwrap()),
        Duration::from_secs(10),
    )
    .await
    .unwrap();
    relays.publish(&event).await.unwrap();
    until_state(&seeder, &a, &VideoState::Seeding).await;
    next_signal(&mut notes, room.pubkey(), &session, "connect").await;
    let status = seeder.mesh_status().unwrap();
    assert_eq!(status.rooms, 1, "{status:?}");
    assert!(status.gathered, "{status:?}");
    assert_eq!(
        status.candidates,
        vec![format!("host {}", seeder.mesh_addr.unwrap())]
    );

    relays.shutdown().await;
    seeder.shutdown().await;
    next_signal(&mut notes, room.pubkey(), &session, "disconnect").await;
    listener.shutdown().await;
}

/// Waits until the mesh's status passes `ok`.
async fn until_mesh(daemon: &Daemon, ok: impl Fn(&nfx_node::mesh::MeshStatus) -> bool) {
    tokio::time::timeout(WAIT, async {
        while !daemon.mesh_status().is_some_and(|s| ok(&s)) {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("the mesh never got there: {:?}", daemon.mesh_status()));
}

/// Which deletions `a_deletion_withdraws_a_later_revision_a_watch_served_when_it_covers_it`
/// publishes, and when B is served.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Reach {
    CoversB,
    BetweenThenLater,
    BServedAfter,
}

/// A deletion withdraws every revision at its address up to its own `created_at` (NFX-02 §6),
/// whichever of the node's tasks served it. The seed task holds revision A; a watch serves B,
/// published later, in the same rooms (its hash list is A's). Only the seed task checks for
/// deletions: a watch of an address already handled starts no task.
/// - A deletion dated after B withdraws B's rooms and files too.
/// - One dated between them leaves B's, and the seed task keeps checking: a later deletion that
///   covers B withdraws them then.
/// - B published, and served by a watch, only after A's deletion: a later deletion withdraws it.
#[tokio::test(flavor = "multi_thread")]
async fn a_deletion_withdraws_a_later_revision_a_watch_served_when_it_covers_it() {
    use nostr_sdk::prelude as ns;
    let general = common::run_local_relay(ns::LocalRelay::builder()).await;
    let general_url = general.url().await.to_string();
    let m: Value =
        serde_json::from_str(include_str!("../../../spec/test-vectors/manifest.json")).unwrap();
    let creator = Keys::parse(m["secret_keys_DO_NOT_USE"]["creator"].as_str().unwrap()).unwrap();
    for reach in [Reach::CoversB, Reach::BetweenThenLater, Reach::BServedAfter] {
        let dir = tmp(&format!("deletion-reach-{reach:?}"));
        let (_, manifest, _) = vector_package(&dir);
        let a = manifest.a_tag();
        let seeder = Daemon::start(Config {
            keys: Some(Keys::generate()),
            store: dir.join("store"),
            seed: vec![a.clone()],
            internal_origin: true,
            embed_relay: Some("127.0.0.1:0".parse().unwrap()),
            mesh_relays: vec![general_url.clone()],
            mesh_bind: Some("127.0.0.1:0".parse().unwrap()),
            no_portmapper: true,
            deletion_check_every: Some(Duration::from_millis(500)),
            ..Config::default()
        })
        .await
        .unwrap();
        let relays = Relays::connect(
            std::slice::from_ref(seeder.relay_url.as_ref().unwrap()),
            Duration::from_secs(10),
        )
        .await
        .unwrap();
        let delete = |at: u64| {
            let (relays, creator, a) = (&relays, &creator, &a);
            async move {
                let del = nfx_node::nostr::sign_deletion(creator, std::slice::from_ref(a), at)
                    .await
                    .unwrap();
                relays.publish(&del).await.unwrap();
            }
        };
        let now = unix_now();
        // Revision A: the seed task's.
        let (ev, _) = sign_manifest(&creator, &manifest, now - 40).await.unwrap();
        relays.publish(&ev).await.unwrap();
        until_state(&seeder, &a, &VideoState::Seeding).await;
        until_mesh(&seeder, |s| s.rooms == 1 && s.video_rooms == 1).await;
        let none = |s: &nfx_node::mesh::MeshStatus| s.rooms == 0 && s.video_rooms == 0;
        if reach == Reach::BServedAfter {
            delete(now - 30).await;
            until_state(&seeder, &a, &VideoState::Deleted).await;
            until_mesh(&seeder, none).await;
        }
        // Revision B, later: a watch resolves it and serves it, beside A or after it.
        let (ev, b) = sign_manifest(&creator, &manifest, now - 20).await.unwrap();
        relays.publish(&ev).await.unwrap();
        let watched = seeder.watch(&a, WAIT).await.unwrap();
        assert_eq!(watched.created_at, b.created_at, "the watch serves B");
        if reach == Reach::BServedAfter {
            until_mesh(&seeder, |s| s.rooms == 1 && s.video_rooms == 1).await;
        }

        // The seed task's check of A sees each deletion.
        match reach {
            Reach::CoversB => {
                delete(now - 10).await;
                until_state(&seeder, &a, &VideoState::Deleted).await;
            }
            Reach::BetweenThenLater => {
                delete(now - 30).await;
                until_state(&seeder, &a, &VideoState::Deleted).await;
                // The withdrawal of A was sent before the state said so: give the mesh time to
                // apply it, then B's rooms are still there.
                tokio::time::sleep(Duration::from_secs(2)).await;
                let s = seeder.mesh_status().unwrap();
                assert_eq!((s.rooms, s.video_rooms), (1, 1), "B stays: {s:?}");
                delete(now - 10).await;
            }
            Reach::BServedAfter => delete(now - 10).await,
        }
        until_mesh(&seeder, none).await;
        relays.shutdown().await;
        seeder.shutdown().await;
    }
    general.shutdown();
}

/// A watch serves a video in the mesh with no seed, fetch or pull task for it (`seed_watched`
/// off, and here no key): a check of the watch's own sees its deletion, which withdraws it
/// (NFX-02 §6). That check ends once the mesh serves nothing of the video; a later watch that
/// serves a revision published after the deletion starts another, and a later deletion withdraws
/// that one too.
#[tokio::test(flavor = "multi_thread")]
async fn a_deletion_withdraws_what_a_watch_alone_served() {
    use nostr_sdk::prelude as ns;
    let general = common::run_local_relay(ns::LocalRelay::builder()).await;
    let general_url = general.url().await.to_string();
    let m: Value =
        serde_json::from_str(include_str!("../../../spec/test-vectors/manifest.json")).unwrap();
    let creator = Keys::parse(m["secret_keys_DO_NOT_USE"]["creator"].as_str().unwrap()).unwrap();
    let dir = tmp("deletion-watch-alone");
    let (_, manifest, _) = vector_package(&dir);
    let a = manifest.a_tag();
    let viewer = Daemon::start(Config {
        store: dir.join("store"),
        // Nothing to seed, fetch or pull: the embedded relay is told its namespace.
        namespaces: vec![manifest.addr.namespace().clone()],
        internal_origin: true,
        embed_relay: Some("127.0.0.1:0".parse().unwrap()),
        mesh_relays: vec![general_url.clone()],
        mesh_bind: Some("127.0.0.1:0".parse().unwrap()),
        no_portmapper: true,
        deletion_check_every: Some(Duration::from_millis(500)),
        ..Config::default()
    })
    .await
    .unwrap();
    let relays = Relays::connect(
        std::slice::from_ref(viewer.relay_url.as_ref().unwrap()),
        Duration::from_secs(10),
    )
    .await
    .unwrap();
    let delete = |at: u64| {
        let (relays, creator, a) = (&relays, &creator, &a);
        async move {
            let del = nfx_node::nostr::sign_deletion(creator, std::slice::from_ref(a), at)
                .await
                .unwrap();
            relays.publish(&del).await.unwrap();
        }
    };
    let served = |s: &nfx_node::mesh::MeshStatus| s.rooms == 1 && s.video_rooms == 1;
    let none = |s: &nfx_node::mesh::MeshStatus| s.rooms == 0 && s.video_rooms == 0;
    let now = unix_now();

    // Revision A, watched: served, by no task.
    let (ev, _) = sign_manifest(&creator, &manifest, now - 40).await.unwrap();
    relays.publish(&ev).await.unwrap();
    viewer.watch(&a, WAIT).await.unwrap();
    assert_eq!(viewer.state()[&a], VideoState::Serving);
    until_mesh(&viewer, served).await;
    delete(now - 30).await;
    until_mesh(&viewer, none).await;

    // Its check has seen nothing served, and ended (a look is every 0.5 s). B, published after
    // the deletion and watched, is served, and checked again.
    tokio::time::sleep(Duration::from_secs(2)).await;
    let (ev, b) = sign_manifest(&creator, &manifest, now - 20).await.unwrap();
    relays.publish(&ev).await.unwrap();
    let watched = viewer.watch(&a, WAIT).await.unwrap();
    assert_eq!(watched.created_at, b.created_at, "the watch serves B");
    until_mesh(&viewer, served).await;
    delete(now - 10).await;
    until_mesh(&viewer, none).await;
    relays.shutdown().await;
    viewer.shutdown().await;
    general.shutdown();
}

/// A release lets go of what a watch served in the mesh (its stream and video rooms), for no
/// deletion: nothing is noted against it, so a later watch of the same revision serves it again.
#[tokio::test(flavor = "multi_thread")]
async fn a_release_leaves_the_mesh_and_a_later_watch_serves_it_again() {
    use nostr_sdk::prelude as ns;
    let general = common::run_local_relay(ns::LocalRelay::builder()).await;
    let general_url = general.url().await.to_string();
    let m: Value =
        serde_json::from_str(include_str!("../../../spec/test-vectors/manifest.json")).unwrap();
    let creator = Keys::parse(m["secret_keys_DO_NOT_USE"]["creator"].as_str().unwrap()).unwrap();
    let dir = scratch("release-mesh");
    let (_, manifest, _) = vector_package(&dir);
    let a = manifest.a_tag();
    let viewer = Daemon::start(Config {
        store: dir.join("store"),
        namespaces: vec![manifest.addr.namespace().clone()],
        internal_origin: true,
        embed_relay: Some("127.0.0.1:0".parse().unwrap()),
        mesh_relays: vec![general_url.clone()],
        mesh_bind: Some("127.0.0.1:0".parse().unwrap()),
        no_portmapper: true,
        ..Config::default()
    })
    .await
    .unwrap();
    let relays = Relays::connect(
        std::slice::from_ref(viewer.relay_url.as_ref().unwrap()),
        Duration::from_secs(10),
    )
    .await
    .unwrap();
    let served = |s: &nfx_node::mesh::MeshStatus| s.rooms == 1 && s.video_rooms == 1;
    let none = |s: &nfx_node::mesh::MeshStatus| s.rooms == 0 && s.video_rooms == 0;
    let (ev, _) = sign_manifest(&creator, &manifest, unix_now() - 10)
        .await
        .unwrap();
    relays.publish(&ev).await.unwrap();

    let root = viewer.watch(&a, WAIT).await.unwrap().root_hex();
    until_mesh(&viewer, served).await;
    viewer.release(&a, &root).await.unwrap();
    until_mesh(&viewer, none).await;
    assert!(!viewer.state().contains_key(&a));

    // The same revision, watched again: served again.
    viewer.watch(&a, WAIT).await.unwrap();
    until_mesh(&viewer, served).await;
    relays.shutdown().await;
    viewer.shutdown().await;
    general.shutdown();
}

/// Which deletions `a_deletion_withdraws_tracker_and_bridge_swarms_by_revision` publishes, and
/// what serves A and B.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WebReach {
    CoversB,
    BetweenThenLater,
    BServedAfter,
    WatchAlone,
}

/// The embedded tracker and the bridge withdraw by revision (NFX-02 §6), on a node with no mesh.
/// Revision A holds 720p and 360p, and B, published later, 720p and 1080p: 720p's swarm is
/// theirs to share, 360p's is A's own and 1080p's B's. The seed task holds A; a watch serves B,
/// and the seed task checks its deletions.
/// - A deletion after B withdraws all three swarms.
/// - One between them withdraws A's own only: the shared swarm and B's stay, with the bridge in
///   them, until a later deletion covers B.
/// - B published, and watched, only after A's deletion: its swarms open, and a later deletion
///   withdraws them.
/// - A watched, with no task for it: a check of the watch's own sees its deletion.
#[tokio::test(flavor = "multi_thread")]
async fn a_deletion_withdraws_tracker_and_bridge_swarms_by_revision() {
    use WebReach::{BServedAfter, BetweenThenLater, CoversB, WatchAlone};
    let creator = Keys::generate();
    for reach in [CoversB, BetweenThenLater, BServedAfter, WatchAlone] {
        let dir = tmp(&format!("web-reach-{reach:?}"));
        let (_, manifest, _) = two_rendition_package(&dir, &creator).await;
        let a = manifest.a_tag();
        // B: another hash list at the same address, in the same store.
        let store = FsStore::open(dir.join("store")).unwrap();
        let video = manifest.addr.to_string();
        let specs = [("720p", "1280x720"), ("1080p", "1920x1080")];
        let list = rendition_list(&store, &video, &specs, "b ");
        let bytes = list.render();
        store.put(&bytes).unwrap();
        let b_manifest = Manifest {
            root: nfx_proto::sha256(&bytes),
            segs: list.files.len() as u64,
            ..(*manifest).clone()
        };
        let node = Daemon::start(Config {
            keys: (reach != WatchAlone).then(Keys::generate),
            store: dir.join("store"),
            seed: if reach == WatchAlone {
                vec![]
            } else {
                vec![a.clone()]
            },
            namespaces: vec![manifest.addr.namespace().clone()],
            internal_origin: true,
            embed_relay: Some("127.0.0.1:0".parse().unwrap()),
            embed_tracker: Some("127.0.0.1:0".parse().unwrap()),
            bridge: Some("127.0.0.1:0".parse().unwrap()),
            deletion_check_every: Some(Duration::from_millis(500)),
            ..Config::default()
        })
        .await
        .unwrap();
        let relays = Relays::connect(
            std::slice::from_ref(node.relay_url.as_ref().unwrap()),
            Duration::from_secs(10),
        )
        .await
        .unwrap();
        let delete = |at: u64| {
            let (relays, creator, a) = (&relays, &creator, &a);
            async move {
                let del = nfx_node::nostr::sign_deletion(creator, std::slice::from_ref(a), at)
                    .await
                    .unwrap();
                relays.publish(&del).await.unwrap();
            }
        };
        // A swarm is open when the tracker admits it and the bridge is in it, and closed when
        // neither: the bridge is its only peer. The bridge says itself which swarms it is in, as
        // the tracker's withdrawal drops its peers too: a bridge that never left would look
        // closed on the tracker alone.
        let tracker = node.tracker().unwrap();
        let bridge = node.bridge().unwrap();
        let swarm = |id: &str| {
            let h = manifest.addr.web_tracker_infohash(id);
            (tracker.admits(&h), tracker.peers(&h))
        };
        let until_swarms = |open: &'static [&'static str], closed: &'static [&'static str]| {
            let swarm = &swarm;
            let manifest = &manifest;
            async move {
                tokio::time::timeout(WAIT, async {
                    loop {
                        let joined = bridge.swarms().await.unwrap();
                        let bridged =
                            |id: &str| joined.contains(&manifest.addr.web_tracker_infohash(id));
                        if open.iter().all(|id| swarm(id) == (true, 1) && bridged(id))
                            && closed
                                .iter()
                                .all(|id| swarm(id) == (false, 0) && !bridged(id))
                        {
                            break;
                        }
                        tokio::time::sleep(Duration::from_millis(100)).await;
                    }
                })
                .await
                .unwrap_or_else(|_| {
                    let seen: Vec<_> = ["720p", "360p", "1080p"].map(|id| (id, swarm(id))).into();
                    panic!(
                        "{reach:?}: want {open:?} open and {closed:?} closed, on the tracker and \
                         the bridge: {seen:?}"
                    )
                });
            }
        };
        let now = unix_now();

        // Revision A, seeded (or watched).
        let (ev, _) = sign_manifest(&creator, &manifest, now - 40).await.unwrap();
        relays.publish(&ev).await.unwrap();
        if reach == WatchAlone {
            node.watch(&a, WAIT).await.unwrap();
            assert_eq!(node.state()[&a], VideoState::Serving);
        } else {
            until_state(&node, &a, &VideoState::Seeding).await;
        }
        until_swarms(&["720p", "360p"], &["1080p"]).await;
        if reach == WatchAlone {
            delete(now - 30).await;
            until_swarms(&[], &["720p", "360p", "1080p"]).await;
            relays.shutdown().await;
            node.shutdown().await;
            continue;
        }
        if reach == BServedAfter {
            delete(now - 30).await;
            until_state(&node, &a, &VideoState::Deleted).await;
            until_swarms(&[], &["720p", "360p", "1080p"]).await;
        }

        // Revision B, later: a watch resolves it and serves it, beside A or after it.
        let (ev, b) = sign_manifest(&creator, &b_manifest, now - 20)
            .await
            .unwrap();
        relays.publish(&ev).await.unwrap();
        let watched = node.watch(&a, WAIT).await.unwrap();
        assert_eq!(watched.root, b.root, "the watch serves B");
        if reach == BServedAfter {
            until_swarms(&["720p", "1080p"], &["360p"]).await;
        } else {
            until_swarms(&["720p", "360p", "1080p"], &[]).await;
        }

        // The seed task's check of A sees each deletion.
        match reach {
            CoversB => {
                delete(now - 10).await;
                until_state(&node, &a, &VideoState::Deleted).await;
            }
            BetweenThenLater => {
                delete(now - 30).await;
                until_state(&node, &a, &VideoState::Deleted).await;
                until_swarms(&["720p", "1080p"], &["360p"]).await;
                // And so they stay: the seed task's check goes on, and sees no later deletion.
                tokio::time::sleep(Duration::from_secs(2)).await;
                until_swarms(&["720p", "1080p"], &["360p"]).await;
                delete(now - 10).await;
            }
            BServedAfter => delete(now - 10).await,
            WatchAlone => unreachable!(),
        }
        until_swarms(&[], &["720p", "360p", "1080p"]).await;
        relays.shutdown().await;
        node.shutdown().await;
    }
}

/// A deletion withdraws the revisions at its address up to its own `created_at` (NFX-02 §6),
/// whichever revision the address's check started with. A watch resolves revision A (720p and
/// 360p) and waits for its hash list. Meanwhile A is deleted and B (720p and 1080p) published,
/// and a second watch serves B and starts the address's check, with B, which finds the deletion.
/// Then A's hash list comes and the first watch tries to admit A: the deletion between the two
/// withdrew A, so the watch reports the deletion, A's own swarm and stream room stay closed, and
/// B stays served on the tracker, the bridge and the mesh until a later deletion covers it too.
#[tokio::test(flavor = "multi_thread")]
async fn a_check_started_with_a_later_revision_withdraws_an_earlier_one_served_after_it() {
    use nostr_sdk::prelude as ns;
    let general = common::run_local_relay(ns::LocalRelay::builder()).await;
    let general_url = general.url().await.to_string();
    let creator = Keys::generate();
    let dir = tmp("deletion-earlier-served-later");
    let (_, manifest, _) = two_rendition_package(&dir, &creator).await;
    let a = manifest.a_tag();
    // B: another hash list at the same address, in the same store.
    let store = FsStore::open(dir.join("store")).unwrap();
    let video = manifest.addr.to_string();
    let specs = [("720p", "1280x720"), ("1080p", "1920x1080")];
    let list = rendition_list(&store, &video, &specs, "b ");
    let bytes = list.render();
    store.put(&bytes).unwrap();
    let b_manifest = Manifest {
        root: nfx_proto::sha256(&bytes),
        segs: list.files.len() as u64,
        ..(*manifest).clone()
    };
    // A's hash list is not in the store yet: a watch of A waits for it.
    let a_list = store.get(&manifest.root_hex()).unwrap();
    store.remove(&manifest.root_hex()).unwrap();
    let node = Daemon::start(Config {
        store: dir.join("store"),
        namespaces: vec![manifest.addr.namespace().clone()],
        internal_origin: true,
        embed_relay: Some("127.0.0.1:0".parse().unwrap()),
        embed_tracker: Some("127.0.0.1:0".parse().unwrap()),
        bridge: Some("127.0.0.1:0".parse().unwrap()),
        mesh_relays: vec![general_url.clone()],
        mesh_bind: Some("127.0.0.1:0".parse().unwrap()),
        no_portmapper: true,
        deletion_check_every: Some(Duration::from_millis(500)),
        ..Config::default()
    })
    .await
    .unwrap();
    let relays = Relays::connect(
        std::slice::from_ref(node.relay_url.as_ref().unwrap()),
        Duration::from_secs(10),
    )
    .await
    .unwrap();
    let delete = |at: u64| {
        let (relays, creator, a) = (&relays, &creator, &a);
        async move {
            let del = nfx_node::nostr::sign_deletion(creator, std::slice::from_ref(a), at)
                .await
                .unwrap();
            relays.publish(&del).await.unwrap();
        }
    };
    // A swarm is open when the tracker admits it and the bridge is in it, and closed when
    // neither: the bridge is its only peer. The bridge says itself which swarms it is in, as the
    // tracker's withdrawal drops its peers too: a bridge that never left would look closed on the
    // tracker alone.
    let tracker = node.tracker().unwrap();
    let bridge = node.bridge().unwrap();
    let swarm = |id: &str| {
        let h = manifest.addr.web_tracker_infohash(id);
        (tracker.admits(&h), tracker.peers(&h))
    };
    let until_swarms = |open: &'static [&'static str], closed: &'static [&'static str]| {
        let swarm = &swarm;
        let manifest = &manifest;
        async move {
            tokio::time::timeout(WAIT, async {
                loop {
                    let joined = bridge.swarms().await.unwrap();
                    let bridged =
                        |id: &str| joined.contains(&manifest.addr.web_tracker_infohash(id));
                    if open.iter().all(|id| swarm(id) == (true, 1) && bridged(id))
                        && closed
                            .iter()
                            .all(|id| swarm(id) == (false, 0) && !bridged(id))
                    {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            })
            .await
            .unwrap_or_else(|_| {
                let seen: Vec<_> = ["720p", "360p", "1080p"].map(|id| (id, swarm(id))).into();
                panic!(
                    "want {open:?} open and {closed:?} closed, on the tracker and the bridge: \
                     {seen:?}"
                )
            });
        }
    };
    let b_only = |s: &nfx_node::mesh::MeshStatus| s.rooms == 2 && s.video_rooms == 1;
    let now = unix_now();

    // Revision A: the first watch resolves it, then waits for its hash list. Only then is A
    // deleted and B published, so it is A that the first watch admits, never B.
    let (ev, _) = sign_manifest(&creator, &manifest, now - 40).await.unwrap();
    relays.publish(&ev).await.unwrap();
    let first = node.watch(&a, WAIT);
    tokio::pin!(first);
    tokio::select! {
        r = &mut first => panic!("A held with no hash list: {r:?}"),
        () = until_state(&node, &a, &VideoState::Fetching) => {}
    }

    // A deleted, B published: the second watch serves B, and its check starts with B.
    delete(now - 30).await;
    let (ev, b) = sign_manifest(&creator, &b_manifest, now - 20)
        .await
        .unwrap();
    relays.publish(&ev).await.unwrap();
    let watched = node.watch(&a, WAIT).await.unwrap();
    assert_eq!(watched.root, b.root, "the second watch serves B");
    until_swarms(&["720p", "1080p"], &["360p"]).await;
    until_mesh(&node, b_only).await;

    // B's check finds the deletion between A and B.
    tokio::time::timeout(WAIT, async {
        while node.deleted_up_to(&a) != Some(now - 30) {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("the deletion was never found: {:?}", node.deleted_up_to(&a)));

    // A's hash list comes: the first watch reports A withdrawn, and admits nothing of it.
    store.put(&a_list).unwrap();
    let first = first.await.expect_err("A was withdrawn").to_string();
    assert!(first.contains("deleted by its creator"), "{first}");
    until_swarms(&["720p", "1080p"], &["360p"]).await;
    until_mesh(&node, b_only).await;
    // And so it stays: B's check looks every 0.5 s.
    tokio::time::sleep(Duration::from_secs(2)).await;
    until_swarms(&["720p", "1080p"], &["360p"]).await;
    let s = node.mesh_status().unwrap();
    assert!(b_only(&s), "B's rooms alone: {s:?}");

    // A deletion that covers B withdraws it too.
    delete(now - 10).await;
    until_swarms(&[], &["720p", "360p", "1080p"]).await;
    until_mesh(&node, |s| s.rooms == 0 && s.video_rooms == 0).await;
    relays.shutdown().await;
    node.shutdown().await;
    general.shutdown();
}

#[tokio::test(flavor = "multi_thread")]
async fn with_mesh_public_the_mesh_offers_that_address_and_not_the_bound_one() {
    use nostr_sdk::prelude as ns;
    let general = common::run_local_relay(ns::LocalRelay::builder()).await;
    let general_url = general.url().await.to_string();
    // A fixed port, as a DNAT forwards one. The public address must be one the daemon takes as
    // public; nothing is ever sent to it.
    let bind: SocketAddr = (Ipv4Addr::LOCALHOST, ports::free_port()).into();
    let public: SocketAddr = "8.8.8.8:7845".parse().unwrap();
    let node = Daemon::start(Config {
        keys: Some(Keys::generate()),
        store: tmp("mesh-public"),
        mesh_relays: vec![general_url],
        mesh_bind: Some(bind),
        mesh_public: Some(public),
        no_portmapper: true,
        ..Config::default()
    })
    .await
    .unwrap();
    assert_eq!(node.mesh_addr, Some(bind));
    assert_eq!(node.mesh_public, Some(public));
    let deadline = std::time::Instant::now() + WAIT;
    let status = loop {
        let s = node.mesh_status().unwrap();
        if s.gathered {
            break s;
        }
        assert!(std::time::Instant::now() < deadline, "{s:?}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    assert_eq!(status.candidates, [format!("host {public}")]);
    node.shutdown().await;
}

/// A classifier that takes the relay on `port` for one reached at a public address (every
/// relay in these tests is on loopback), and classes every other one as nutflixd does.
fn public_port(port: u16) -> nfx_node::relay_class::Classifier {
    use nfx_node::relay_class::{Classifier, RelayClass, class_of};
    Classifier::new(move |peer: &SocketAddr| {
        if peer.port() == port {
            RelayClass::Public
        } else {
            class_of(peer)
        }
    })
}

/// Wait until `daemon`'s node names `addr` (iroh reports a bound address shortly after
/// binding), so that its first beacon does.
async fn until_named(daemon: &Daemon, addr: SocketAddr) {
    tokio::time::timeout(WAIT, async {
        while !daemon.node().addr().ip_addrs().any(|a| *a == addr) {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("the node never named {addr}: {:?}", daemon.node().addr()));
}

fn port_of(url: &str) -> u16 {
    nostr_sdk::prelude::Url::parse(url).unwrap().port().unwrap()
}

/// The direct addresses `beacon`'s iroh endpoint names: its `addrs`, and those inside each
/// of its tickets.
fn iroh_addresses(beacon: &nfx_proto::beacon::Beacon) -> (Vec<String>, Vec<Vec<SocketAddr>>) {
    beacon
        .content
        .endpoints
        .iter()
        .find_map(|e| match e {
            nfx_proto::beacon::Endpoint::Iroh { addrs, tickets, .. } => Some((
                addrs.clone(),
                tickets
                    .values()
                    .map(|t| {
                        let t: iroh_blobs::ticket::BlobTicket = t.parse().unwrap();
                        t.addr().ip_addrs().copied().collect()
                    })
                    .collect(),
            )),
            _ => None,
        })
        .expect("an iroh endpoint")
}

/// [`iroh_addresses`] of the next beacon `watch` hears.
async fn next_iroh_addresses(
    watch: &mut nfx_node::nostr::BeaconWatch,
) -> (Vec<String>, Vec<Vec<SocketAddr>>) {
    let beacon = next_beacon(watch).await;
    iroh_addresses(&beacon)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_relay_reached_at_a_public_address_never_hears_a_private_address() {
    use nostr_sdk::prelude as ns;
    // The seeder's own embedded relay (loopback: on this host) and a general relay the
    // seeder takes for one reached at a public address.
    let general = common::run_local_relay(ns::LocalRelay::builder()).await;
    let general_url = general.url().await.to_string();

    let seed_dir = tmp("public-beacons");
    let (event, manifest, _) = vector_package(&seed_dir);
    let a = manifest.a_tag();
    // A node bound on loopback names `127.0.0.1:<port>`, an address that is not public, as its
    // IPv4 direct address.
    let port = ports::free_port();
    let private: SocketAddr = (Ipv4Addr::LOCALHOST, port).into();
    let seeder = Daemon::start(Config {
        keys: Some(Keys::generate()),
        store: seed_dir.join("store"),
        relays: vec![general_url.clone()],
        seed: vec![a.clone()],
        embed_relay: Some("127.0.0.1:0".parse().unwrap()),
        iroh_bind: Some(private),
        relay_classifier: public_port(port_of(&general_url)),
        ..Config::default()
    })
    .await
    .unwrap();
    let embedded = seeder.relay_url.clone().unwrap();
    let namespace = manifest.addr.namespace();
    let on_host = Relays::connect(std::slice::from_ref(&embedded), Duration::from_secs(10))
        .await
        .unwrap();
    let mut on_host_beacons = on_host
        .watch_beacons(namespace, std::slice::from_ref(&a))
        .await
        .unwrap();
    let world = Relays::connect(std::slice::from_ref(&general_url), Duration::from_secs(10))
        .await
        .unwrap();
    let mut world_beacons = world
        .watch_beacons(namespace, std::slice::from_ref(&a))
        .await
        .unwrap();
    // The manifest only once the node names its address: then its first beacon does too.
    until_named(&seeder, private).await;
    on_host.publish(&event).await.unwrap();
    world.publish(&event).await.unwrap();
    until_state(&seeder, &a, &VideoState::Seeding).await;

    // The relay on this host hears the loopback address, in `addrs` and in every ticket.
    let full = next_beacon(&mut on_host_beacons).await;
    let (addrs, tickets) = iroh_addresses(&full);
    assert!(addrs.contains(&private.to_string()), "{addrs:?}");
    assert!(!tickets.is_empty());
    for t in &tickets {
        assert!(t.contains(&private), "{t:?}");
    }
    // The other relay hears no address that is not public, in either place.
    let public = next_beacon(&mut world_beacons).await;
    let (addrs, tickets) = iroh_addresses(&public);
    for addr in &addrs {
        assert!(
            nfx_node::node::is_public(&addr.parse().unwrap()),
            "{addrs:?}"
        );
    }
    assert!(!tickets.is_empty());
    for t in &tickets {
        assert!(t.iter().all(nfx_node::node::is_public), "{t:?}");
    }

    // One period's twins, the full one a second newer: a viewer that reads both relays keeps
    // it whichever arrives first, as a reader keeps a seeder's newest beacon; a viewer of the
    // public relay only keeps the public one.
    assert_eq!(full.seeder, public.seeder);
    assert_eq!(full.created_at, public.created_at + 1);
    let viewer = std::sync::Arc::new(
        nfx_node::node::Node::spawn(nfx_node::node::NodeConfig {
            no_portmapper: true,
            ..nfx_node::node::NodeConfig::default()
        })
        .await
        .unwrap(),
    );
    let names = |pull: &nfx_node::origin::SwarmPull| {
        pull.peers(&a)
            .iter()
            .any(|p| p.ip_addrs().any(|ip| *ip == private))
    };
    for (first, second) in [(&public, &full), (&full, &public)] {
        let both = nfx_node::origin::SwarmPull::new(viewer.clone());
        both.learn(first);
        both.learn(second);
        assert!(names(&both), "lost the full beacon: {:?}", both.peers(&a));
    }
    let world_only = nfx_node::origin::SwarmPull::new(viewer.clone());
    world_only.learn(&public);
    assert!(!world_only.peers(&a).is_empty());
    assert!(!names(&world_only), "{:?}", world_only.peers(&a));
    viewer.close().await.unwrap();
    on_host.shutdown().await;
    world.shutdown().await;
    seeder.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_embedded_relay_on_every_interface_hears_only_public_addresses() {
    // The node reaches it at loopback, but anyone who can reach the host reads it.
    let seed_dir = tmp("embedded-everywhere");
    let (event, manifest, _) = vector_package(&seed_dir);
    let a = manifest.a_tag();
    let private: SocketAddr = (Ipv4Addr::LOCALHOST, ports::free_port()).into();
    let seeder = Daemon::start(Config {
        keys: Some(Keys::generate()),
        store: seed_dir.join("store"),
        seed: vec![a.clone()],
        embed_relay: Some("0.0.0.0:0".parse().unwrap()),
        iroh_bind: Some(private),
        ..Config::default()
    })
    .await
    .unwrap();
    let embedded = seeder.relay_url.clone().unwrap();
    let client = Relays::connect(std::slice::from_ref(&embedded), Duration::from_secs(10))
        .await
        .unwrap();
    let mut beacons = client
        .watch_beacons(manifest.addr.namespace(), std::slice::from_ref(&a))
        .await
        .unwrap();
    until_named(&seeder, private).await;
    client.publish(&event).await.unwrap();
    until_state(&seeder, &a, &VideoState::Seeding).await;
    let (addrs, tickets) = next_iroh_addresses(&mut beacons).await;
    assert!(!addrs.contains(&private.to_string()), "{addrs:?}");
    for addr in &addrs {
        assert!(
            nfx_node::node::is_public(&addr.parse().unwrap()),
            "{addrs:?}"
        );
    }
    for t in &tickets {
        assert!(t.iter().all(nfx_node::node::is_public), "{t:?}");
    }
    client.shutdown().await;
    seeder.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn each_relay_that_refuses_its_beacon_is_paused_whichever_beacon_it_was() {
    use nostr_sdk::prelude as ns;
    // Two general relays that refuse every event as rate-limited: one on loopback (on this
    // host), one the seeder takes for a relay reached at a public address. Each is sent its
    // own beacon, and each refusal pauses its relay: by the next beacon period every relay has
    // asked the node to slow down. The manifest is stored on them directly.
    let limited = || {
        ns::LocalRelay::builder().rate_limit(ns::RateLimit {
            max_reqs: 500,
            notes_per_minute: 0,
        })
    };
    let on_host = common::run_local_relay(limited()).await;
    let world = common::run_local_relay(limited()).await;
    let seed_dir = tmp("refused-beacons");
    let (event, manifest, _) = vector_package(&seed_dir);
    let a = manifest.a_tag();
    let world_url = world.url().await.to_string();
    let private: SocketAddr = (Ipv4Addr::LOCALHOST, ports::free_port()).into();
    let seeder = Daemon::start(Config {
        keys: Some(Keys::generate()),
        store: seed_dir.join("store"),
        relays: vec![on_host.url().await.to_string(), world_url.clone()],
        seed: vec![a.clone()],
        iroh_bind: Some(private),
        relay_classifier: public_port(port_of(&world_url)),
        ..Config::default()
    })
    .await
    .unwrap();
    // The manifest only once the node names its private address, so that the first period
    // already signs two beacons.
    until_named(&seeder, private).await;
    let stored = ns::Event::from_json(serde_json::to_string(&event).unwrap()).unwrap();
    on_host.add_event(stored.clone()).await.unwrap();
    world.add_event(stored).await.unwrap();
    // The first period: both refuse, two beacons (one for each class).
    let refused = |s: &VideoState| match s {
        VideoState::Unannounced(why) => why.contains(" or ") && why.contains("(2 refused)"),
        _ => false,
    };
    until_matches(&seeder, &a, WAIT, refused).await;
    // The next: both are paused, the private one by the full beacon's answer, the other by
    // the public one's.
    let paused = |s: &VideoState| match s {
        VideoState::Unannounced(why) => why.contains("every relay asked this node to slow down"),
        _ => false,
    };
    until_matches(&seeder, &a, WAIT, paused).await;
    seeder.shutdown().await;
}

/// A seeder of the test-vector video, with an embedded relay that has its manifest, and a
/// viewer's settings beside it (its store in `viewer_dir`, its key `keys`): what the library
/// tests share.
struct LibraryNet {
    _iroh: iroh_relay::server::Server,
    iroh_url: RelayUrl,
    seeder: Daemon,
    relay_url: String,
    client: Relays,
    manifest: Verified<Manifest>,
    list: HashList,
}

impl LibraryNet {
    async fn start(seed_dir: &Path) -> Self {
        let (iroh, iroh_url) = iroh_relay().await;
        let (event, manifest, list) = vector_package(seed_dir);
        let seeder = Daemon::start(Config {
            keys: Some(Keys::generate()),
            store: seed_dir.join("store"),
            iroh_relays: vec![iroh_url.clone()],
            seed: vec![manifest.a_tag()],
            embed_relay: Some("127.0.0.1:0".parse().unwrap()),
            ..Config::default()
        })
        .await
        .unwrap();
        let relay_url = seeder.relay_url.clone().unwrap();
        let client = Relays::connect(std::slice::from_ref(&relay_url), Duration::from_secs(10))
            .await
            .unwrap();
        client.publish(&event).await.unwrap();
        Self {
            _iroh: iroh,
            iroh_url,
            seeder,
            relay_url,
            client,
            manifest,
            list,
        }
    }

    /// A viewer's settings: a node that keeps what its user adds.
    fn viewer(&self, viewer_dir: &Path, keys: &Keys) -> Config {
        Config {
            keys: Some(keys.clone()),
            store: viewer_dir.join("store"),
            relays: vec![self.relay_url.clone()],
            iroh_relays: vec![self.iroh_url.clone()],
            no_portmapper: true,
            public_addrs_only: true,
            ..Config::default()
        }
    }

    async fn shutdown(self) {
        self.client.shutdown().await;
        self.seeder.shutdown().await;
    }
}

/// What a node fetched of `root` from peers since it started.
fn received(daemon: &Daemon, root: &str) -> u64 {
    daemon
        .node()
        .transfers()
        .peers(root)
        .iter()
        .map(|p| p.bytes)
        .sum()
}

/// A video added by address: refused whole when the cap has no room for it (its hash list and
/// playlists fetched to size it, no segment, nothing recorded); never taken on when it cannot be
/// recorded; then recorded, fetched and seeded; paused, its files kept; resumed with no fetch
/// (and let go of again, still paused, when that cannot be recorded); and removed with its
/// files, finishing a deletion cut short.
#[tokio::test(flavor = "multi_thread")]
async fn an_added_video_is_fetched_seeded_paused_resumed_and_removed() {
    use nutflixd::keep::{Kept, Reason, is_whole};
    use nutflixd::library::{Library, LibraryError};

    let seed_dir = scratch("library-seed");
    let net = LibraryNet::start(&seed_dir).await;
    let (a, root) = (net.manifest.a_tag(), net.manifest.root_hex());
    let viewer_dir = scratch("library-viewer");
    let viewer = Daemon::start(net.viewer(&viewer_dir, &Keys::generate()))
        .await
        .unwrap();
    let store = FsStore::open(viewer_dir.join("store")).unwrap();
    let path = viewer_dir.join("kept.json");
    let library = Library::open(&path, 1).unwrap();

    let over = library.add(&viewer, &a, WAIT).await.unwrap_err();
    assert!(
        matches!(over, LibraryError::OverCap { size, room: 1 } if size > 1),
        "{over}"
    );
    assert!(store.has(&root), "its hash list came to size it");
    let media = |f: &&nfx_proto::hashlist::FileEntry| matches!(f.role, Role::Segment | Role::Init);
    assert!(
        net.list
            .files
            .iter()
            .filter(media)
            .all(|f| !store.has(&f.sha256)),
        "no segment came"
    );
    assert!(!path.exists(), "nothing recorded");
    assert!(library.list(&viewer).videos.is_empty());
    assert!(!viewer.state().contains_key(&a), "nothing runs");

    // Not recorded (a directory stands where `kept.json` goes): the node never takes it on,
    // and a second add starts afresh.
    library.set_cap(u64::MAX);
    std::fs::create_dir(&path).unwrap();
    let unrecorded = library.add(&viewer, &a, WAIT).await.unwrap_err();
    assert!(matches!(unrecorded, LibraryError::Io(_)), "{unrecorded}");
    assert!(!viewer.state().contains_key(&a), "nothing runs");
    assert!(viewer.held_roots().is_empty());
    assert!(library.list(&viewer).videos.is_empty());
    std::fs::remove_dir(&path).unwrap();

    let added = library.add(&viewer, &a, WAIT).await.unwrap();
    assert_eq!(added.reasons, [Reason::Downloaded]);
    assert_eq!((added.a.as_str(), added.paused), (a.as_str(), false));
    assert_eq!(added.title, net.manifest.title);
    let size = added.size;
    assert!(size > 0);
    // Its hash list and playlists are here: counted, as a list shows them.
    assert!(added.held > 0 && added.held <= size, "{added:?}");
    assert_eq!(library.list(&viewer).videos[0].held, added.held);
    let again = library.add(&viewer, &a, WAIT).await.unwrap_err();
    assert!(matches!(again, LibraryError::Conflict(_)), "{again}");
    until_state(&viewer, &a, &VideoState::Seeding).await;
    assert!(is_whole(&store, &root), "fetched whole");
    // A count the add took stands for up to `HELD_REFRESH`: a list shows it whole by then.
    let listing = tokio::time::timeout(WAIT, async {
        loop {
            let listing = library.list(&viewer);
            if listing.videos[0].held == size {
                break listing;
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    })
    .await
    .expect("a list shows it whole");
    let v = &listing.videos[0];
    assert_eq!(
        (v.held, v.size, v.state.clone(), v.paused),
        (size, size, Some(VideoState::Seeding), false)
    );
    assert!(v.received > 0 && v.seeders >= 1, "{v:?}");
    assert_eq!(
        (listing.held_bytes, listing.kept_bytes, listing.cap),
        (size, size, u64::MAX)
    );
    let fetched = received(&viewer, &root);
    // All of it was sent by the seeder, which counts it a moment later.
    let sent = || net.seeder.node().sent().bytes(&root);
    tokio::time::timeout(WAIT, async {
        while sent() < fetched {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("counted");
    assert_eq!(v.sent, 0, "nobody asked the viewer");

    library.pause(&viewer, &a).await.unwrap();
    assert!(
        !viewer.state().contains_key(&a),
        "neither fetched nor seeded"
    );
    assert!(viewer.held_roots().is_empty());
    assert!(is_whole(&store, &root), "its files stay");
    let v = &library.list(&viewer).videos[0];
    assert_eq!(
        (v.paused, v.state.clone(), v.held),
        (true, Some(VideoState::Seeding), size)
    );
    let paused = library.pause(&viewer, &a).await.unwrap_err();
    assert!(matches!(paused, LibraryError::Conflict(_)), "{paused}");
    let absent = nfx_proto::namespace::VideoAddr::new(
        net.manifest.addr.namespace().clone(),
        "not-in-the-library",
    )
    .unwrap();
    let absent = format!("38504:{}:{absent}", net.manifest.author);
    for e in [
        library.pause(&viewer, &absent).await.unwrap_err(),
        library.resume(&viewer, &absent).await.unwrap_err(),
        library.remove(&viewer, &absent, false).await.unwrap_err(),
    ] {
        assert!(matches!(e, LibraryError::NotFound), "{e}");
    }

    // Started again but not recorded resumed: let go of again, and paused it stays.
    let aside = viewer_dir.join("kept.json.aside");
    std::fs::rename(&path, &aside).unwrap();
    std::fs::create_dir(&path).unwrap();
    let unrecorded = library.resume(&viewer, &a).await.unwrap_err();
    assert!(matches!(unrecorded, LibraryError::Io(_)), "{unrecorded}");
    assert!(!viewer.state().contains_key(&a), "let go of again");
    assert!(library.list(&viewer).videos[0].paused);
    std::fs::remove_dir(&path).unwrap();
    std::fs::rename(&aside, &path).unwrap();
    assert!(Kept::load(&path).unwrap().get(&a).unwrap().paused);

    library.resume(&viewer, &a).await.unwrap();
    until_state(&viewer, &a, &VideoState::Seeding).await;
    assert_eq!(
        received(&viewer, &root),
        fetched,
        "whole here: nothing fetched"
    );
    let resumed = library.resume(&viewer, &a).await.unwrap_err();
    assert!(matches!(resumed, LibraryError::Conflict(_)), "{resumed}");
    assert_eq!(library.list(&viewer).videos[0].held, size);

    // A deletion cut short (a file that cannot be unlinked, whoever runs this) fails; the video
    // stays, paused, and what it holds is counted again: what is left, not what was.
    let stuck = net
        .list
        .files
        .iter()
        .find(|f| f.role == Role::Segment)
        .unwrap()
        .sha256
        .clone();
    let stuck = store.dir().join(stuck);
    std::fs::remove_file(&stuck).unwrap();
    std::fs::create_dir(&stuck).unwrap();
    std::fs::write(stuck.join("in"), b"").unwrap();
    let list_bytes = std::fs::metadata(store.dir().join(&root)).unwrap().len();
    let cut = library.remove(&viewer, &a, true).await.unwrap_err();
    assert!(matches!(cut, LibraryError::Io(_)), "{cut}");
    assert!(!viewer.state().contains_key(&a), "stopped");
    // Every file but the stuck one went, its playlists too: the hash list is left, and counted.
    let v = &library.list(&viewer).videos[0];
    assert!(v.paused && v.held == list_bytes, "{v:?}");
    assert!(Kept::load(&path).unwrap().get(&a).unwrap().paused);
    // Removed again, the rest goes: what it reports is what went, the hash list.
    std::fs::remove_dir_all(&stuck).unwrap();
    assert_eq!(library.remove(&viewer, &a, true).await.unwrap(), list_bytes);
    assert!(
        !store.has(&root) && !is_whole(&store, &root),
        "its files deleted"
    );
    assert!(!viewer.state().contains_key(&a));
    assert!(library.list(&viewer).videos.is_empty());
    assert!(Kept::load(&path).unwrap().videos().is_empty());
    let removed = library.remove(&viewer, &a, false).await.unwrap_err();
    assert!(matches!(removed, LibraryError::NotFound), "{removed}");

    viewer.shutdown().await;
    net.shutdown().await;
}

/// A pause the node cannot finish (here it is shutting down) says so and stays recorded; a
/// pause again finishes it, over a node started again, which does not start the video, and the
/// list still shows it whole. A lookup by its creator's npub finds it, held. Resumed, it is
/// seeded with nothing fetched; after the next restart the node starts it itself. What this
/// node published keeps its files, though it is removed and added again, and so does a file
/// another video shares with it; a removal ends the revision the start bound the video to, so
/// adding it again takes its creator's new one.
#[tokio::test(flavor = "multi_thread")]
async fn a_paused_video_stays_paused_across_a_restart_and_a_lookup_finds_its_creators_videos() {
    use nostr_sdk::prelude::{PublicKey, ToBech32 as _};
    use nutflixd::keep::{Kept, KeptVideo, Reason, Reasons, is_whole, video_files};
    use nutflixd::library::{Library, LibraryError};

    let seed_dir = scratch("library-restart-seed");
    let net = LibraryNet::start(&seed_dir).await;
    let (a, root) = (net.manifest.a_tag(), net.manifest.root_hex());
    let viewer_dir = scratch("library-restart-viewer");
    // A key of its own at each start: the relay takes one beacon per key and video per 20 s
    // (NFX-04 §2), and this node announces the video again within that.
    let store = FsStore::open(viewer_dir.join("store")).unwrap();
    let path = viewer_dir.join("kept.json");

    let viewer = Daemon::start(net.viewer(&viewer_dir, &Keys::generate()))
        .await
        .unwrap();
    let library = Library::open(&path, u64::MAX).unwrap();
    let size = library.add(&viewer, &a, WAIT).await.unwrap().size;
    until_state(&viewer, &a, &VideoState::Seeding).await;
    // This node published it, as far as the record knows: its files and its address.
    let (files, _) = video_files(&store, &root).unwrap();
    library.record_published(&a, files).await.unwrap();

    viewer.shutdown().await;
    let cut = library.pause(&viewer, &a).await.unwrap_err();
    assert!(matches!(cut, LibraryError::Node(_)), "{cut}");
    assert!(Kept::load(&path).unwrap().get(&a).unwrap().paused);
    let again = library.pause(&viewer, &a).await.unwrap_err();
    assert!(
        matches!(again, LibraryError::Node(_)),
        "tried again, not paused already: {again}"
    );

    // The same library over a node started again.
    let mut cfg = net.viewer(&viewer_dir, &Keys::generate());
    library.configure(&mut cfg);
    assert!(cfg.fetch.is_empty(), "a paused video is not started");
    let viewer = Daemon::start(cfg).await.unwrap();
    library.pause(&viewer, &a).await.unwrap();
    let paused = library.pause(&viewer, &a).await.unwrap_err();
    assert!(matches!(paused, LibraryError::Conflict(_)), "{paused}");
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert!(!viewer.state().contains_key(&a), "not started");
    let v = &library.list(&viewer).videos[0];
    assert_eq!(
        (v.paused, v.state.clone(), v.held, v.size),
        (true, Some(VideoState::Seeding), size, size)
    );

    let npub = PublicKey::from_hex(&net.manifest.author)
        .unwrap()
        .to_bech32()
        .unwrap();
    let ns = net.manifest.addr.namespace().to_string();
    let page = library
        .lookup(&viewer, &npub, &ns, None, WAIT)
        .await
        .unwrap();
    assert_eq!((page.next.as_deref(), page.incomplete), (None, false));
    assert_eq!(page.videos.len(), 1, "{page:?}");
    let found = &page.videos[0];
    assert_eq!(
        (found.a.as_str(), found.published_at, found.held),
        (a.as_str(), net.manifest.published_at, true)
    );
    assert_eq!(found.title, net.manifest.title);
    let nobody = Keys::generate().public_key().to_bech32().unwrap();
    let page = library
        .lookup(&viewer, &nobody, &ns, None, WAIT)
        .await
        .unwrap();
    assert!(page.videos.is_empty() && page.next.is_none());
    for (npub, ns, cursor, field) in [
        (net.manifest.author.as_str(), ns.as_str(), None, "npub"),
        (npub.as_str(), "not a namespace", None, "namespace"),
        (npub.as_str(), ns.as_str(), Some("not a cursor"), "cursor"),
    ] {
        let e = library
            .lookup(&viewer, npub, ns, cursor, WAIT)
            .await
            .unwrap_err();
        assert!(matches!(e, LibraryError::Invalid(f) if f == field), "{e}");
    }

    library.resume(&viewer, &a).await.unwrap();
    until_state(&viewer, &a, &VideoState::Seeding).await;
    assert_eq!(received(&viewer, &root), 0, "whole here: nothing fetched");
    viewer.shutdown().await;

    // B: another address, kept in part (so never started), whose hash list names every file
    // of the published one.
    let b_video = nfx_proto::namespace::VideoAddr::new(
        net.manifest.addr.namespace().clone(),
        "shares-its-files",
    )
    .unwrap();
    let b = format!("38504:{}:{b_video}", net.manifest.author);
    let b_list = HashList {
        video: b_video.to_string(),
        ..net.list.clone()
    };
    let b_bytes = b_list.render();
    let b_root = store.put(&b_bytes).unwrap();
    let mut kept = Kept::load(&path).unwrap();
    kept.insert(KeptVideo {
        a: b.clone(),
        root: b_root.clone(),
        title: String::new(),
        size: 1,
        kept_at: 1,
        last_watched: 1,
        renditions: None,
        partial: true,
        reasons: Reasons::of(Reason::Downloaded),
        paused: false,
    });
    kept.save(&path).unwrap();

    let library = Library::open(&path, u64::MAX).unwrap();
    let mut cfg = net.viewer(&viewer_dir, &Keys::generate());
    library.configure(&mut cfg);
    assert_eq!(cfg.fetch, std::slice::from_ref(&a));
    assert_eq!(cfg.revisions.get(&a), Some(&root));
    let viewer = Daemon::start(cfg).await.unwrap();
    until_state(&viewer, &a, &VideoState::Seeding).await;
    assert_eq!(
        received(&viewer, &root),
        0,
        "started whole: nothing fetched"
    );
    // Recorded published, though it is kept only as added: its files stay.
    let denied = library.remove(&viewer, &a, true).await.unwrap_err();
    assert!(matches!(denied, LibraryError::Denied), "{denied}");
    assert_eq!(
        viewer.state().get(&a),
        Some(&VideoState::Seeding),
        "nothing changed"
    );
    assert_eq!(library.remove(&viewer, &a, false).await.unwrap(), 0);
    assert!(!viewer.state().contains_key(&a));
    assert!(is_whole(&store, &root), "its files stay");
    // B's files are the published video's: removing it deletes its own hash list, and reports
    // that alone.
    assert_eq!(
        library.remove(&viewer, &b, true).await.unwrap(),
        b_bytes.len() as u64
    );
    assert!(!store.has(&b_root));
    assert!(is_whole(&store, &root), "the published video's files stay");
    assert!(library.list(&viewer).videos.is_empty());

    // Its creator has published a new revision meanwhile. The node was started bound to the old
    // one, and the removal ended that: an add takes the new one.
    let m: Value =
        serde_json::from_str(include_str!("../../../spec/test-vectors/manifest.json")).unwrap();
    let creator = Keys::parse(m["secret_keys_DO_NOT_USE"]["creator"].as_str().unwrap()).unwrap();
    let mut new_list = net.list.clone();
    new_list.renditions[0].bandwidth += 1;
    let new_bytes = new_list.render();
    store.put(&new_bytes).unwrap();
    let now = unix_now();
    let newer = Manifest {
        root: nfx_proto::sha256(&new_bytes),
        created_at: now,
        published_at: now,
        ..(*net.manifest).clone()
    };
    let (event, newer) = sign_manifest(&creator, &newer, now).await.unwrap();
    net.client.publish(&event).await.unwrap();
    let readded = library.add(&viewer, &a, WAIT).await.unwrap();
    assert_eq!(readded.reasons, [Reason::Downloaded]);
    assert_eq!(
        Kept::load(&path).unwrap().get(&a).unwrap().root,
        newer.root_hex()
    );
    // Added again, a video this node published still keeps its files.
    let denied = library.remove(&viewer, &a, true).await.unwrap_err();
    assert!(matches!(denied, LibraryError::Denied), "{denied}");
    library.remove(&viewer, &a, false).await.unwrap();
    assert!(library.list(&viewer).videos.is_empty());

    viewer.shutdown().await;
    net.shutdown().await;
}
