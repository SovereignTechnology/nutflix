//! The control socket end to end (`docs/nfx/control.md`): a client over the socket reads and
//! changes a running node's library, publishes, and sets what it may set; and `nutflixd run
//! --control`, as the binary.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::net::Ipv4Addr;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use iroh::RelayUrl;
use nfx_node::nostr::Relays;
use nfx_node::store::{ContentStore, FsStore};
use nfx_proto::Verified;
use nfx_proto::event::Event;
use nfx_proto::manifest::Manifest;
use nostr_sdk::prelude::{self as ns, Keys, PublicKey, ToBech32 as _};
use nutflixd::control::handler::Pinned;
use nutflixd::control::proto::{
    self, AddOk, Call, Done, ErrorBody, ErrorCode, HelloOk, KeyCreateOk, KeysOk, ListOk, LookupOk,
    PublishOk, PublishStatusOk, RemoveOk, Reply, Request, RoutesOk, SettingsGetOk, SettingsPatch,
    SettingsSetOk, SourcesOk, State, StatusOk, VideoRef,
};
use nutflixd::control::run::{ControlOptions, Served};
use nutflixd::control::server::Options;
use nutflixd::daemon::{Config, Daemon};
use serde::de::DeserializeOwned;
use serde_json::Value;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::UnixStream;

const WAIT: Duration = Duration::from_secs(60);

/// A test's own directory, removed when it is dropped.
struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Self {
        let d = std::env::temp_dir().join(format!("nutflixd-ctl-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        Self(d)
    }
}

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

/// The test-vector video as a `nutflix-package` output directory.
fn vector_package(dir: &Path) -> (Event, Verified<Manifest>) {
    let m: Value =
        serde_json::from_str(include_str!("../../../spec/test-vectors/manifest.json")).unwrap();
    let event: Event = serde_json::from_value(m["event"].clone()).unwrap();
    let manifest = Manifest::from_event(&event).unwrap();
    let hl: Value =
        serde_json::from_str(include_str!("../../../spec/test-vectors/hashlist.json")).unwrap();
    let list: nfx_proto::hashlist::HashList =
        serde_json::from_value(hl["hashlist"].clone()).unwrap();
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
    (event, manifest)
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

/// The socket options of a node in `dir`: its own user only.
fn socket(dir: &Path) -> Options {
    Options {
        path: dir.join("control").join("socket"),
        allow_uids: Vec::new(),
        group: None,
        allow_shutdown: false,
    }
}

/// A client of the control socket, greeted.
struct Client {
    stream: UnixStream,
    id: u32,
}

impl Client {
    async fn connect(path: &Path) -> (Self, HelloOk) {
        let stream = UnixStream::connect(path).await.unwrap();
        let mut client = Self { stream, id: 0 };
        let hello = Call::Hello(proto::Hello {
            proto: proto::PROTO,
            client: "control-test/1".to_owned(),
        });
        let hello = client.call(&hello).await.unwrap();
        (client, hello)
    }

    /// The reply to `call`, as it came: its bytes, and the reply they hold. Sent no faster
    /// than the node takes them (20 a second).
    async fn raw(&mut self, call: &Call) -> (Vec<u8>, Reply) {
        tokio::time::sleep(Duration::from_millis(60)).await;
        self.id += 1;
        let frame = proto::encode(&Request::new(self.id, call)).unwrap();
        self.stream.write_all(&frame).await.unwrap();
        let mut header = [0u8; 4];
        tokio::time::timeout(WAIT * 2, self.stream.read_exact(&mut header))
            .await
            .expect("a reply")
            .unwrap();
        let mut body = vec![0u8; proto::frame_len(header).unwrap()];
        self.stream.read_exact(&mut body).await.unwrap();
        let reply: Reply = proto::decode(&body).unwrap();
        assert_eq!(reply.id, self.id);
        (body, reply)
    }

    async fn call<T: DeserializeOwned>(&mut self, call: &Call) -> Result<T, ErrorBody> {
        self.raw(call).await.1.into_result()
    }

    /// A refusal's code, and the parameter it names.
    async fn refused(&mut self, call: &Call) -> (ErrorCode, Option<String>) {
        let e = self.call::<Value>(call).await.expect_err("a refusal");
        (e.code, e.field)
    }

    async fn list(&mut self) -> ListOk {
        self.call(&Call::List(proto::List::default()))
            .await
            .unwrap()
    }

    async fn settings(&mut self, patch: SettingsPatch) -> Result<SettingsSetOk, ErrorBody> {
        self.call(&Call::SettingsSet(proto::SettingsSet { settings: patch }))
            .await
    }
}

fn video(a: &str) -> VideoRef {
    VideoRef { a: a.to_owned() }
}

fn npub(hex: &str) -> String {
    PublicKey::from_hex(hex).unwrap().to_bech32().unwrap()
}

/// A seeder of the test-vector video, with an embedded relay that has its manifest, and a
/// node behind a control socket that reaches both, its relays fixed by its command line.
/// Over the socket: what it says of itself; a video added, refused again, fetched and
/// seeded, its sources and routes, found by its creator, paused, resumed and removed with
/// its files; and the settings the command line fixed, refused.
#[tokio::test(flavor = "multi_thread")]
async fn a_library_is_read_and_changed_over_the_socket() {
    let seed_dir = Scratch::new("library-seed");
    let (_iroh, iroh_url) = iroh_relay().await;
    let (event, manifest) = vector_package(&seed_dir);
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
    let relay_url = seeder.relay_url.clone().unwrap();
    let publisher = Relays::connect(std::slice::from_ref(&relay_url), Duration::from_secs(10))
        .await
        .unwrap();
    publisher.publish(&event).await.unwrap();

    let dir = Scratch::new("library-node");
    let keys = Keys::generate();
    let options = ControlOptions {
        socket: socket(&dir),
        pinned: Pinned {
            relays: true,
            iroh_relays: true,
        },
    };
    let path = options.socket.path.clone();
    let served = Served::start(
        Config {
            keys: Some(keys.clone()),
            store: dir.join("store"),
            relays: vec![relay_url.clone()],
            iroh_relays: vec![iroh_url.clone()],
            no_portmapper: true,
            public_addrs_only: true,
            ..Config::default()
        },
        options,
    )
    .await
    .unwrap();
    let (mut c, hello) = Client::connect(&path).await;
    assert_eq!(hello.node, Some(keys.public_key().to_hex()));
    assert_eq!(hello.caps, ["library", "lookup", "publish", "settings"]);
    assert_eq!(hello.pinned, ["relays", "iroh_relays"]);
    assert!(hello.namespaces.is_empty());

    // The settings: the command line's relays, and no change to them here.
    let got: SettingsGetOk = c.call(&Call::SettingsGet).await.unwrap();
    assert_eq!(got.settings.relays, std::slice::from_ref(&relay_url));
    assert_eq!(got.settings.iroh_relays, [iroh_url.to_string()]);
    assert!(got.settings.seeding);
    let relays = SettingsPatch {
        relays: Some(vec!["wss://relay.example.org".into()]),
        ..SettingsPatch::default()
    };
    assert_eq!(
        c.settings(relays).await.unwrap_err(),
        ErrorBody::about(ErrorCode::Pinned, "relays")
    );
    let iroh = SettingsPatch {
        iroh_relays: Some(vec!["https://relay.example.org".into()]),
        ..SettingsPatch::default()
    };
    assert_eq!(
        c.settings(iroh).await.unwrap_err(),
        ErrorBody::about(ErrorCode::Pinned, "iroh_relays")
    );

    let empty = c.list().await;
    assert_eq!((empty.rev, empty.videos.as_deref()), (1, Some(&[][..])));
    let added: AddOk = c.call(&Call::Add(video(&a))).await.unwrap();
    assert!(matches!(
        added.state,
        State::Resolving | State::Fetching | State::Seeding
    ));
    assert_eq!(
        c.refused(&Call::Add(video(&a))).await.0,
        ErrorCode::Conflict
    );
    // Fetched and seeded, and counted whole (the count may lag the state a little).
    let seeding = tokio::time::timeout(WAIT, async {
        loop {
            let list = c.list().await;
            if let Some(v) = list.videos.as_deref().and_then(|v| v.first())
                && v.state == State::Seeding
                && v.size > 0
                && v.held == v.size
            {
                return (list.rev, v.clone());
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    })
    .await
    .expect("seeding");
    let (rev, v) = seeding;
    assert!(rev > 1);
    assert_eq!((v.a.as_str(), v.paused), (a.as_str(), false));
    assert_eq!(v.title, manifest.title);
    assert_eq!(v.reasons, [proto::Reason::Downloaded]);
    assert!(v.held > 0 && v.held == v.size && v.received > 0, "{v:?}");
    // Once nothing changes, a list held is unchanged.
    let held = c.list().await;
    let again: ListOk = c
        .call(&Call::List(proto::List {
            rev: Some(held.rev),
            cursor: None,
        }))
        .await
        .unwrap();
    assert!(again.unchanged || again.rev != held.rev, "{again:?}");

    let status: StatusOk = c.call(&Call::Status).await.unwrap();
    assert_eq!(
        (
            status.seeding,
            status.paused,
            status.failed,
            status.seeding_on
        ),
        (1, 0, 0, true)
    );
    assert_eq!((status.relays, status.relays_connected), (1, 1));
    assert_eq!(status.held_bytes, v.held);

    let sources: SourcesOk = c.call(&Call::Sources(video(&a))).await.unwrap();
    assert!(!sources.peers.is_empty());
    assert!(
        sources.peers.iter().all(|p| p.peer.len() == 8),
        "{sources:?}"
    );
    assert!(sources.peers.iter().map(|p| p.bytes).sum::<u64>() > 0);
    let routes: RoutesOk = c.call(&Call::Routes(video(&a))).await.unwrap();
    assert!(
        routes.routes.iter().all(|r| r.peer.len() == 8),
        "{routes:?}"
    );
    // A video the library does not hold has none; an address that is not one is invalid.
    let other = a.replace(&manifest.addr.video_id().to_string(), "another-video");
    assert_eq!(
        c.refused(&Call::Sources(video(&other))).await.0,
        ErrorCode::NotFound
    );
    assert_eq!(
        c.refused(&Call::Routes(video(&other))).await.0,
        ErrorCode::NotFound
    );

    // Found by its creator, and held.
    let namespace = manifest.addr.namespace().to_string();
    let found: LookupOk = c
        .call(&Call::Lookup(proto::Lookup {
            npub: npub(&event.pubkey),
            namespace: namespace.clone(),
            cursor: None,
        }))
        .await
        .unwrap();
    assert!(found.videos.iter().any(|f| f.a == a && f.held), "{found:?}");

    // A second connection: the library's namespace, and a list revision of its own.
    let (mut d, hello) = Client::connect(&path).await;
    assert_eq!(hello.namespaces, [namespace]);
    assert_eq!(d.list().await.rev, 1);

    let _: Done = c.call(&Call::Pause(video(&a))).await.unwrap();
    assert!(c.list().await.videos.unwrap()[0].paused);
    let status: StatusOk = c.call(&Call::Status).await.unwrap();
    assert_eq!((status.paused, status.seeding), (1, 0));
    assert!(c.call::<Done>(&Call::Pause(video(&a))).await.is_err());
    let _: Done = c.call(&Call::Resume(video(&a))).await.unwrap();
    assert!(!c.list().await.videos.unwrap()[0].paused);
    let removed: RemoveOk = c
        .call(&Call::Remove(proto::Remove {
            a: a.clone(),
            delete_files: true,
        }))
        .await
        .unwrap();
    assert_eq!(removed.deleted_bytes, v.held);
    assert!(c.list().await.videos.unwrap().is_empty());
    assert_eq!(
        c.refused(&Call::Remove(proto::Remove {
            a: a.clone(),
            delete_files: false,
        }))
        .await
        .0,
        ErrorCode::NotFound
    );

    drop((c, d));
    served.shutdown().await.unwrap();
    publisher.shutdown().await;
    seeder.shutdown().await;
}

/// A package published over the socket with a key the node made: once per attempt, its
/// outcome kept; kept in the library, and its files never deleted over the socket. A
/// package the node may not read as it is, and a key file it may not use, are refused
/// without a word of where. A node whose command line names the address refuses it.
#[tokio::test(flavor = "multi_thread")]
async fn a_package_is_published_over_the_socket_once_per_attempt() {
    let relay = common::run_local_relay(ns::LocalRelay::builder()).await;
    let relay_url = relay.url().await.to_string();
    let dir = Scratch::new("publish");
    let package = dir.join("package");
    std::fs::create_dir_all(&package).unwrap();
    let (_, vector) = vector_package(&package);
    // Whatever the umask: a package writable by group or other is refused, as below, and so
    // is one whose store is.
    std::fs::set_permissions(&package, std::fs::Permissions::from_mode(0o755)).unwrap();
    let package_store = package.join("store");
    std::fs::set_permissions(&package_store, std::fs::Permissions::from_mode(0o755)).unwrap();
    let options = ControlOptions {
        socket: socket(&dir),
        pinned: Pinned {
            relays: true,
            iroh_relays: false,
        },
    };
    let path = options.socket.path.clone();
    let state = dir.join("state");
    let served = Served::start(
        Config {
            keys: Some(Keys::generate()),
            store: dir.join("store"),
            state: Some(state.clone()),
            relays: vec![relay_url.clone()],
            no_portmapper: true,
            public_addrs_only: true,
            ..Config::default()
        },
        options,
    )
    .await
    .unwrap();
    let (mut c, _) = Client::connect(&path).await;
    let keys: KeysOk = c.call(&Call::Keys).await.unwrap();
    assert!(keys.keys.is_empty());
    let made: KeyCreateOk = c.call(&Call::KeyCreate).await.unwrap();
    let keys: KeysOk = c.call(&Call::Keys).await.unwrap();
    assert_eq!(keys.keys, std::slice::from_ref(&made.npub));

    let attempt = |n: u8| hex::encode([n; 16]);
    let publish = |n: u8, package: &Path| {
        Call::Publish(proto::Publish {
            attempt: attempt(n),
            package: package.to_str().unwrap().to_owned(),
            key: made.npub.clone(),
            title: "A title".to_owned(),
            description: Some("About it.".to_owned()),
            alt: None,
            tags: vec!["test".to_owned()],
        })
    };
    let status = |n: u8| {
        Call::PublishStatus(proto::PublishStatus {
            attempt: attempt(n),
        })
    };
    let published: PublishOk = c.call(&publish(1, &package)).await.unwrap();
    let creator = PublicKey::parse(&made.npub).unwrap().to_hex();
    assert!(
        published.a.starts_with(&format!("38504:{creator}:")),
        "{}",
        published.a
    );
    assert_eq!(published.relays, 1);
    let kept: PublishStatusOk = c.call(&status(1)).await.unwrap();
    assert_eq!(
        (kept.running, kept.a.as_deref(), kept.relays),
        (false, Some(published.a.as_str()), Some(1))
    );
    // The same attempt is never run twice.
    assert_eq!(
        c.refused(&publish(1, &package)).await.0,
        ErrorCode::Conflict
    );
    assert_eq!(c.refused(&status(9)).await.0, ErrorCode::NotFound);
    // Kept, as published, and seeded from the node's own store.
    let list = c.list().await;
    let v = &list.videos.unwrap()[0];
    assert_eq!(
        (v.a.as_str(), v.title.as_str()),
        (published.a.as_str(), "A title")
    );
    assert_eq!(v.reasons, [proto::Reason::Published]);
    assert!(v.held > 0 && v.held == v.size, "{v:?}");
    let store = FsStore::open(dir.join("store")).unwrap();
    assert!(store.has(&vector.root_hex()));
    // The state directory and what is written there are the node's user's alone.
    let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&state), 0o700);
    assert_eq!(mode(&state.join("published.json")), 0o600);
    assert_eq!(mode(&state.join("kept.json")), 0o600);
    // Its files are never deleted over the socket; the entry may go.
    let remove = |delete_files| {
        Call::Remove(proto::Remove {
            a: published.a.clone(),
            delete_files,
        })
    };
    assert_eq!(c.refused(&remove(true)).await.0, ErrorCode::Denied);
    let removed: RemoveOk = c.call(&remove(false)).await.unwrap();
    assert_eq!(removed.deleted_bytes, 0);
    assert!(store.has(&vector.root_hex()));
    // Published again, by a new attempt: kept again.
    let again: PublishOk = c.call(&publish(2, &package)).await.unwrap();
    assert_eq!(again.a, published.a);
    assert_eq!(c.list().await.videos.unwrap().len(), 1);
    // Paused, then published again (a newer manifest, a second on): started again, then
    // recorded no longer paused.
    let _: Done = c.call(&Call::Pause(video(&published.a))).await.unwrap();
    assert!(c.list().await.videos.unwrap()[0].paused);
    tokio::time::sleep(Duration::from_millis(1100)).await;
    let resumed: PublishOk = c.call(&publish(8, &package)).await.unwrap();
    assert_eq!(resumed.a, published.a);
    let v = &c.list().await.videos.unwrap()[0];
    assert!(!v.paused, "{v:?}");
    assert_eq!(v.reasons, [proto::Reason::Published]);

    // A package the node may not take as it is: named, and nothing more.
    let invalid = (ErrorCode::Invalid, Some("package".to_owned()));
    assert_eq!(c.refused(&publish(3, Path::new("package"))).await, invalid);
    assert_eq!(c.refused(&publish(4, &dir.join("absent"))).await, invalid);
    let linked = dir.join("linked");
    std::fs::create_dir_all(&linked).unwrap();
    std::fs::copy(package.join("nfx.json"), linked.join("nfx.json")).unwrap();
    std::os::unix::fs::symlink(package.join("store"), linked.join("store")).unwrap();
    assert_eq!(c.refused(&publish(5, &linked)).await, invalid);
    // The package itself by a symlink, however its path is written.
    std::os::unix::fs::symlink(&package, dir.join("by-link")).unwrap();
    for (n, path) in [(12, "by-link"), (13, "by-link/"), (14, "by-link/.")] {
        let refused = c.refused(&publish(n, &dir.join(path))).await;
        assert_eq!(refused, invalid, "{path}");
    }
    std::fs::set_permissions(&package, std::fs::Permissions::from_mode(0o775)).unwrap();
    assert_eq!(c.refused(&publish(6, &package)).await, invalid);
    std::fs::set_permissions(&package, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::set_permissions(&package_store, std::fs::Permissions::from_mode(0o775)).unwrap();
    assert_eq!(c.refused(&publish(10, &package)).await, invalid);
    std::fs::set_permissions(&package_store, std::fs::Permissions::from_mode(0o755)).unwrap();
    let kept: PublishStatusOk = c.call(&status(6)).await.unwrap();
    assert_eq!(
        (kept.error, kept.field.as_deref()),
        (Some(ErrorCode::Invalid), Some("package"))
    );

    // A key file the node may not use: `internal`, and no word of its path.
    let key_file = state
        .join("creator-keys")
        .join(format!("{}.key", made.npub));
    std::fs::set_permissions(&key_file, std::fs::Permissions::from_mode(0o644)).unwrap();
    let (bytes, reply) = c.raw(&publish(7, &package)).await;
    assert_eq!(reply.error, Some(ErrorBody::new(ErrorCode::Internal)));
    let text = String::from_utf8(bytes).unwrap();
    let parsed: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(parsed["error"].as_object().unwrap().len(), 2, "{text}");
    for leak in [
        dir.to_str().unwrap(),
        "creator-keys",
        ".key",
        "/",
        "mode",
        "chmod",
    ] {
        assert!(!text.contains(leak), "{text}");
    }
    let kept: PublishStatusOk = c.call(&status(7)).await.unwrap();
    assert_eq!((kept.error, kept.field), (Some(ErrorCode::Internal), None));
    std::fs::set_permissions(&key_file, std::fs::Permissions::from_mode(0o600)).unwrap();
    drop(c);
    served.shutdown().await.unwrap();

    // The same state under a node whose command line seeds the address: a `publish` of it is
    // `pinned` before anything is recorded, copied or sent, and the library changes nothing
    // of it.
    std::fs::create_dir(dir.join("pinned")).unwrap();
    let options = ControlOptions {
        socket: socket(&dir.join("pinned")),
        pinned: Pinned {
            relays: true,
            iroh_relays: false,
        },
    };
    let path = options.socket.path.clone();
    let served = Served::start(
        Config {
            keys: Some(Keys::generate()),
            store: dir.join("store"),
            state: Some(state.clone()),
            relays: vec![relay_url],
            seed: vec![published.a.clone()],
            no_portmapper: true,
            public_addrs_only: true,
            ..Config::default()
        },
        options,
    )
    .await
    .unwrap();
    let (mut c, _) = Client::connect(&path).await;
    let files = |name: &str| std::fs::read(state.join(name)).unwrap();
    let (record, list) = (files("published.json"), files("kept.json"));
    assert_eq!(
        c.refused(&publish(11, &package)).await,
        (ErrorCode::Pinned, None)
    );
    assert_eq!(
        c.refused(&Call::Pause(video(&published.a))).await.0,
        ErrorCode::Pinned
    );
    assert_eq!(c.refused(&remove(false)).await.0, ErrorCode::Pinned);
    assert_eq!(files("published.json"), record);
    assert_eq!(files("kept.json"), list);

    drop(c);
    served.shutdown().await.unwrap();
    relay.shutdown();
}

/// What `settings.set` refuses: a relay that is not a secure URL of a public host, an iroh
/// relay that is not one or does not resolve to public addresses only. Settings the node
/// would not start on are undone, the node started again on the old ones; and within 10 s
/// of a change, another is refused.
#[tokio::test(flavor = "multi_thread")]
async fn settings_the_node_would_not_start_on_are_undone() {
    let dir = Scratch::new("settings");
    let state = dir.join("state");
    std::fs::create_dir_all(&state).unwrap();
    std::fs::set_permissions(&state, std::fs::Permissions::from_mode(0o700)).unwrap();
    // One video in the library: what gives the embedded relay a namespace. Sharing off, the
    // node has none, and does not start.
    let creator = Keys::generate().public_key().to_hex();
    let a = format!("38504:{creator}:nfx:testnet:1:a-video");
    let kept = serde_json::json!([{
        "a": a,
        "root": "ab".repeat(32),
        "title": "A video",
        "size": 1000,
        "kept_at": 1_000_000,
        "last_watched": 1_000_000,
        "reasons": ["downloaded"],
    }]);
    std::fs::write(state.join("kept.json"), kept.to_string()).unwrap();
    let options = ControlOptions {
        socket: socket(&dir),
        pinned: Pinned::default(),
    };
    let path = options.socket.path.clone();
    // On fixed ports: the start that fails binds some of them, and the old node, started
    // again, binds them all again.
    let fixed = Fixed::pick();
    let served = Served::start(
        Config {
            keys: Some(Keys::generate()),
            store: dir.join("store"),
            state: Some(state.clone()),
            embed_relay: Some(free_tcp()),
            no_portmapper: true,
            ..fixed.config()
        },
        options,
    )
    .await
    .unwrap();
    let relay_at = served.daemon().unwrap().relay_url.clone();
    fixed.bound_by(&served.daemon().unwrap());
    let (mut c, hello) = Client::connect(&path).await;
    assert!(hello.pinned.is_empty());
    let relays = |urls: &[&str]| SettingsPatch {
        relays: Some(urls.iter().map(|u| (*u).to_owned()).collect()),
        ..SettingsPatch::default()
    };
    let iroh = |urls: &[&str]| SettingsPatch {
        iroh_relays: Some(urls.iter().map(|u| (*u).to_owned()).collect()),
        ..SettingsPatch::default()
    };
    for url in [
        "ws://relay.example.org",
        "https://relay.example.org",
        "wss://127.0.0.1",
        "wss://[::1]:7777",
        "wss://[::ffff:10.0.0.1]",
        "wss://10.1.2.3",
        "wss://192.168.1.1",
        "wss://100.64.0.1",
        "wss://169.254.1.1",
        "wss://[fd00::1]",
        "wss://0.0.0.0",
        "wss://localhost",
        "wss://relay.localhost",
        "wss://user@relay.example.org",
        "wss://relay.example.org/?q",
        "wss://relay.example.org/#f",
    ] {
        let e = c.settings(relays(&[url])).await.unwrap_err();
        assert_eq!(e, ErrorBody::about(ErrorCode::Invalid, "relays"), "{url}");
    }
    for url in [
        "http://relay.example.org",
        "wss://relay.example.org",
        "https://127.0.0.1",
        "https://[fe80::1]",
        "https://relay.invalid",
    ] {
        let e = c.settings(iroh(&[url])).await.unwrap_err();
        assert_eq!(
            e,
            ErrorBody::about(ErrorCode::Invalid, "iroh_relays"),
            "{url}"
        );
    }
    let file = state.join("node-settings.json");
    assert!(!file.exists(), "nothing written");
    // As it is: nothing to do.
    let same = SettingsPatch {
        seeding: Some(true),
        ..SettingsPatch::default()
    };
    assert_eq!(
        c.settings(same).await.unwrap(),
        SettingsSetOk { restarted: false }
    );

    // Sharing off: the embedded relay has no namespace, so the node does not start. The
    // settings file is never written, and the node runs on the old settings again, on the
    // same addresses.
    let off = SettingsPatch {
        seeding: Some(false),
        ..SettingsPatch::default()
    };
    assert_eq!(
        c.settings(off).await.unwrap_err(),
        ErrorBody::about(ErrorCode::Internal, "settings")
    );
    let got: SettingsGetOk = c.call(&Call::SettingsGet).await.unwrap();
    assert!(got.settings.seeding);
    assert!(
        !file.exists(),
        "only settings a node started on are written"
    );
    assert_eq!(
        std::fs::read_dir(&state)
            .unwrap()
            .filter(|e| e
                .as_ref()
                .unwrap()
                .file_name()
                .to_string_lossy()
                .contains(".tmp-"))
            .count(),
        0,
        "nothing staged is left"
    );
    let status: StatusOk = c.call(&Call::Status).await.unwrap();
    assert!(status.seeding_on);
    let again = served.daemon().unwrap();
    fixed.bound_by(&again);
    assert_eq!(again.relay_url, relay_at);
    drop(again);
    // That one changed the settings: another within 10 s is refused, whatever it asks.
    let cap = SettingsPatch {
        cap_bytes: Some(1 << 40),
        ..SettingsPatch::default()
    };
    assert_eq!(
        c.settings(cap).await.unwrap_err(),
        ErrorBody::new(ErrorCode::RateLimited)
    );

    drop(c);
    served.shutdown().await.unwrap();
}

/// An address no one holds now: bound to port 0 and let go of.
fn free_tcp() -> std::net::SocketAddr {
    std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .unwrap()
        .local_addr()
        .unwrap()
}

fn free_udp() -> std::net::SocketAddr {
    std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
        .unwrap()
        .local_addr()
        .unwrap()
}

/// Fixed addresses for every socket of a node that has one (but the mesh, which needs a
/// relay): what a restart must find free again.
struct Fixed {
    iroh: std::net::SocketAddr,
    tracker: std::net::SocketAddr,
    bridge: std::net::SocketAddr,
    stun: std::net::SocketAddr,
    origin: std::net::SocketAddr,
}

impl Fixed {
    fn pick() -> Self {
        Self {
            iroh: free_udp(),
            tracker: free_tcp(),
            bridge: free_udp(),
            stun: free_udp(),
            origin: free_tcp(),
        }
    }

    fn config(&self) -> Config {
        Config {
            iroh_bind: Some(self.iroh),
            embed_tracker: Some(self.tracker),
            bridge: Some(self.bridge),
            stun: Some(self.stun),
            origin: Some(self.origin),
            ..Config::default()
        }
    }

    /// `daemon` is bound on every one of them.
    fn bound_by(&self, daemon: &Daemon) {
        assert_eq!(
            (
                daemon.bridge_addr,
                daemon.stun_addr,
                daemon.origin_addr,
                daemon.tracker_url.clone()
            ),
            (
                Some(self.bridge),
                Some(self.stun),
                Some(self.origin),
                Some(format!("ws://{}", self.tracker))
            )
        );
        // The iroh socket is the one address that is not reported: it is taken.
        assert!(std::net::UdpSocket::bind(self.iroh).is_err());
    }
}

/// A restart finds the addresses the node it stopped had bound free again, though something
/// still held that node for a while: every socket on a fixed port, the iroh one among them,
/// is let go of before the new node binds it.
#[tokio::test(flavor = "multi_thread")]
async fn a_restart_binds_the_same_fixed_ports_again() {
    let dir = Scratch::new("fixed-ports");
    let options = ControlOptions {
        socket: socket(&dir),
        pinned: Pinned::default(),
    };
    let path = options.socket.path.clone();
    let fixed = Fixed::pick();
    let served = Served::start(
        Config {
            keys: Some(Keys::generate()),
            store: dir.join("store"),
            no_portmapper: true,
            ..fixed.config()
        },
        options,
    )
    .await
    .unwrap();
    let before = served.daemon().unwrap();
    fixed.bound_by(&before);
    // Held a second into the restart, as a read under way would hold it.
    let holder = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(1)).await;
        drop(before);
    });
    let (mut c, _) = Client::connect(&path).await;
    let off = SettingsPatch {
        seeding: Some(false),
        ..SettingsPatch::default()
    };
    assert_eq!(
        c.settings(off).await.unwrap(),
        SettingsSetOk { restarted: true }
    );
    holder.await.unwrap();
    fixed.bound_by(&served.daemon().unwrap());
    let status: StatusOk = c.call(&Call::Status).await.unwrap();
    assert!(!status.seeding_on);
    drop(c);
    served.shutdown().await.unwrap();
}

/// What a node bound is said before its socket serves anything: a client connected already,
/// whose `settings.set` starts the node again, is answered only after, so the report is always
/// of the node first started, and a restart that begins at once ends nothing.
#[tokio::test(flavor = "multi_thread")]
async fn the_first_node_is_reported_before_any_request_is_served() {
    use std::sync::atomic::{AtomicBool, Ordering};

    let dir = Scratch::new("reported");
    let options = ControlOptions {
        socket: socket(&dir),
        pinned: Pinned::default(),
    };
    let path = options.socket.path.clone();
    let (connected, answered) = (
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicBool::new(false)),
    );
    // Connects as soon as the socket is bound, before the node behind it runs.
    let client = tokio::spawn({
        let (connected, answered) = (connected.clone(), answered.clone());
        async move {
            let stream = loop {
                match UnixStream::connect(&path).await {
                    Ok(stream) => break stream,
                    Err(_) => tokio::time::sleep(Duration::from_millis(5)).await,
                }
            };
            connected.store(true, Ordering::SeqCst);
            let mut c = Client { stream, id: 0 };
            let hello = Call::Hello(proto::Hello {
                proto: proto::PROTO,
                client: "control-test/1".to_owned(),
            });
            let _: HelloOk = c.call(&hello).await.unwrap();
            answered.store(true, Ordering::SeqCst);
            let off = SettingsPatch {
                seeding: Some(false),
                ..SettingsPatch::default()
            };
            c.settings(off).await.unwrap()
        }
    });
    let mut reported = 0;
    let served = Served::start_with(
        Config {
            keys: Some(Keys::generate()),
            store: dir.join("store"),
            no_portmapper: true,
            origin: Some("127.0.0.1:0".parse().unwrap()),
            ..Config::default()
        },
        options,
        |daemon| {
            reported += 1;
            assert!(daemon.origin_addr.is_some(), "a node that runs");
            let by = std::time::Instant::now() + Duration::from_secs(10);
            while !connected.load(Ordering::SeqCst) && std::time::Instant::now() < by {
                std::thread::sleep(Duration::from_millis(5));
            }
            assert!(connected.load(Ordering::SeqCst), "a client is waiting");
            std::thread::sleep(Duration::from_millis(500));
            assert!(!answered.load(Ordering::SeqCst), "nothing is served yet");
        },
    )
    .await
    .unwrap();
    assert_eq!(client.await.unwrap(), SettingsSetOk { restarted: true });
    assert_eq!(reported, 1, "the first node alone");
    served.shutdown().await.unwrap();
}

/// The cap alone is changed without a restart, and kept; with sharing off nothing is
/// fetched or seeded, and what would start a fetch is refused.
#[tokio::test(flavor = "multi_thread")]
async fn the_cap_changes_without_a_restart_and_sharing_off_starts_nothing() {
    let dir = Scratch::new("cap");
    let state = dir.join("state");
    let options = ControlOptions {
        socket: socket(&dir),
        pinned: Pinned::default(),
    };
    let path = options.socket.path.clone();
    let served = Served::start(
        Config {
            keys: Some(Keys::generate()),
            store: dir.join("store"),
            state: Some(state.clone()),
            no_portmapper: true,
            ..Config::default()
        },
        options,
    )
    .await
    .unwrap();
    let before = served.daemon().unwrap();
    let (mut c, _) = Client::connect(&path).await;
    let cap = SettingsPatch {
        cap_bytes: Some(1 << 40),
        ..SettingsPatch::default()
    };
    assert_eq!(
        c.settings(cap).await.unwrap(),
        SettingsSetOk { restarted: false }
    );
    assert!(std::sync::Arc::ptr_eq(&before, &served.daemon().unwrap()));
    let got: SettingsGetOk = c.call(&Call::SettingsGet).await.unwrap();
    assert_eq!(got.settings.cap_bytes, 1 << 40);
    let status: StatusOk = c.call(&Call::Status).await.unwrap();
    assert_eq!(status.cap_bytes, 1 << 40);
    drop((c, before));
    served.shutdown().await.unwrap();

    // Started again on the file, sharing off.
    let mut stored: Value =
        serde_json::from_slice(&std::fs::read(state.join("node-settings.json")).unwrap()).unwrap();
    assert_eq!(stored["cap_bytes"], serde_json::json!(1u64 << 40));
    stored["seeding"] = Value::Bool(false);
    std::fs::write(state.join("node-settings.json"), stored.to_string()).unwrap();
    let served = Served::start(
        Config {
            keys: Some(Keys::generate()),
            store: dir.join("store"),
            state: Some(state.clone()),
            no_portmapper: true,
            ..Config::default()
        },
        ControlOptions {
            socket: socket(&dir),
            pinned: Pinned::default(),
        },
    )
    .await
    .unwrap();
    let (mut c, _) = Client::connect(&path).await;
    let status: StatusOk = c.call(&Call::Status).await.unwrap();
    assert!(!status.seeding_on);
    let creator = Keys::generate().public_key().to_hex();
    let a = format!("38504:{creator}:nfx:testnet:1:a-video");
    assert_eq!(
        c.refused(&Call::Add(video(&a))).await.0,
        ErrorCode::Unavailable
    );
    assert_eq!(
        c.refused(&Call::Resume(video(&a))).await.0,
        ErrorCode::Unavailable
    );
    drop(c);
    served.shutdown().await.unwrap();
}

/// Relays set over the control socket (`Config::public_relays`) are reached at public
/// addresses only, by the node's every client of them: one at loopback is never connected
/// to. The same relay named on the command line is.
#[tokio::test(flavor = "multi_thread")]
async fn a_relay_set_over_the_socket_is_never_reached_at_a_private_address() {
    let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let url = format!("ws://{}", listener.local_addr().unwrap());
    let accepted = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter = accepted.clone();
    let accepting = tokio::spawn(async move {
        loop {
            let (_stream, _) = listener.accept().await.unwrap();
            counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    });
    let dir = Scratch::new("public-only");
    let start = |public: bool| {
        Daemon::start(Config {
            keys: Some(Keys::generate()),
            store: dir.join("store"),
            relays: vec![url.clone()],
            public_relays: if public {
                vec![url.clone()]
            } else {
                Vec::new()
            },
            no_portmapper: true,
            ..Config::default()
        })
    };
    let daemon = start(true).await.unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(daemon.relays().connected().await, 0);
    assert_eq!(accepted.load(std::sync::atomic::Ordering::SeqCst), 0);
    daemon.shutdown().await;
    // The listener is reached when nothing asks otherwise.
    let daemon = start(false).await.unwrap();
    assert!(accepted.load(std::sync::atomic::Ordering::SeqCst) > 0);
    daemon.shutdown().await;
    accepting.abort();
}

fn nutflixd(args: &[&str]) -> std::process::Command {
    let mut cmd = std::process::Command::new(env!("CARGO_BIN_EXE_nutflixd"));
    cmd.args(args);
    cmd
}

/// `run --control`'s flags: refused when they cannot work, before anything is served; and
/// a node served by the binary stops when a client asks, with `--control-allow-shutdown`.
#[tokio::test(flavor = "multi_thread")]
async fn run_control_refuses_what_cannot_work_and_stops_when_asked() {
    let dir = Scratch::new("binary");
    let store = dir.join("store");
    let store = store.to_str().unwrap();
    let sock = dir.join("control").join("socket");
    let sock = sock.to_str().unwrap();
    // A state directory open to group or others: `--control` refuses it, before it serves.
    let open_state = dir.join("open-state");
    std::fs::create_dir_all(&open_state).unwrap();
    std::fs::set_permissions(&open_state, std::fs::Permissions::from_mode(0o755)).unwrap();
    let open_state = open_state.to_str().unwrap();
    for (args, says) in [
        (vec!["--control-allow-shutdown"], "needs --control"),
        (vec!["--control-group", "0"], "needs --control"),
        (vec!["--control-allow-uid", "0"], "needs --control"),
        (vec!["--control", "control/socket"], "absolute"),
        (
            vec!["--control", sock, "--control-allow-uid", "x"],
            "not a uid",
        ),
        (
            vec!["--control", sock, "--control-group", "no-such-group-here"],
            "no-such-group-here",
        ),
        (
            vec!["--control", sock, "--control-allow-uid", "54321"],
            "--control-group",
        ),
        (vec!["--control", sock, "--state", open_state], "chmod 700"),
    ] {
        let mut all = vec!["run", "--store", store];
        all.extend(&args);
        let out = nutflixd(&all).output().unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success(), "{args:?}");
        assert!(stderr.contains(says), "{args:?}: {stderr}");
        assert!(
            !Path::new(sock).exists(),
            "{args:?}: nothing served: {stderr}"
        );
    }

    let node = nutflixd(&[
        "run",
        "--store",
        store,
        "--control",
        sock,
        "--control-allow-shutdown",
    ])
    .stderr(std::process::Stdio::null())
    .spawn()
    .unwrap();
    // Killed if the test fails before it stops.
    let mut node = Killed(node);
    let (mut c, hello) = tokio::time::timeout(WAIT, async {
        loop {
            if let Ok(stream) = UnixStream::connect(sock).await {
                drop(stream);
                return Client::connect(Path::new(sock)).await;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("the socket");
    // No key: its settings, and the stop it was allowed.
    assert_eq!(hello.caps, ["settings", "shutdown"]);
    assert_eq!(hello.node, None);
    let _: Done = c.call(&Call::Shutdown).await.unwrap();
    let exit = tokio::time::timeout(WAIT, async {
        loop {
            if let Some(exit) = node.0.try_wait().unwrap() {
                return exit;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("stopped");
    assert!(exit.success(), "{exit:?}");
}

/// A child process, killed when dropped.
struct Killed(std::process::Child);

impl Drop for Killed {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
