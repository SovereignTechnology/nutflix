//! A node in memory that answers as `nutflixd` does (`docs/nfx/control.md` §4): for the tests,
//! and for `nutflix-manager --demo`, which shows the window with no node at all.

use std::collections::VecDeque;
use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher as _, Hasher as _};
use std::sync::{Arc, Mutex};

use serde::Serialize;
use serde_json::Value;

use crate::npub::{self, hex};
use crate::proto::{
    self, AddOk, Call, Done, ErrorBody, ErrorCode, Found, HelloOk, KEPT_ATTEMPTS, KeyCreateOk,
    KeysOk, LIST_PAGE, LOOKUP_PAGE, ListOk, LookupOk, MAX_KEYS, PublishOk, PublishStatusOk, Reason,
    RemoveOk, RoutesOk, Settings, SettingsGetOk, SettingsSetOk, SourcesOk, State, StatusOk, Video,
    cap, setting,
};
use crate::socket::Error;
use crate::worker::Link;

const GIB: u64 = 1 << 30;

/// The network its videos are on.
const NETWORK: &str = "nfx:testnet:1";

/// What a `lookup` finds, newest first, whichever creator is asked about: each video's id,
/// its title and when it was published.
const PUBLISHED: [(&str, &str, u64); 4] = [
    ("harbour-cranes", "Harbour Cranes", 1_797_800_000),
    ("night-market", "Night Market, One Take", 1_796_900_000),
    ("salt-flats", "Salt Flats at Dusk", 1_795_600_000),
    ("first-snow", "First Snow", 1_768_000_000),
];

pub struct Fake {
    hello: HelloOk,
    /// The creator of the videos it starts with, as an npub.
    creator: String,
    videos: Vec<Video>,
    rev: u64,
    /// Videos a `list` or `lookup` page holds.
    page: usize,
    settings: Settings,
    /// Creator keys by npub, each with the public key in hex that the npub encodes: what a
    /// `publish` under that key is signed as.
    keys: Vec<(String, String)>,
    /// What each `publish` answered, by its attempt: the latest [`KEPT_ATTEMPTS`], as the
    /// node keeps them for `publish.status`.
    outcomes: VecDeque<(String, PublishStatusOk)>,
    /// How many more `publish.status` asks are told the publish is still running.
    running_for: usize,
    methods: Vec<&'static str>,
    away: bool,
}

impl Default for Fake {
    fn default() -> Self {
        Self::new()
    }
}

impl Fake {
    /// A node holding a few videos, one of them with a title that tries to pass for
    /// something else, offering everything but the wallet. Its node key and its videos'
    /// creator are drawn afresh for each fake: no key is written into this program.
    pub fn new() -> Self {
        let public = random_bytes();
        let creator = hex(&public);
        let a = |id: &str| format!("38504:{creator}:{NETWORK}:{id}");
        let video = |id: &str, title: &str, state: State, size: u64, held: u64| Video {
            a: a(id),
            title: title.into(),
            state,
            detail: None,
            paused: false,
            reasons: vec![Reason::Downloaded],
            size,
            held,
            received: held,
            sent: Some(0),
            seeders: 2,
            added_at: 1_795_700_000,
        };
        let mut videos = vec![
            video(
                "big-buck-bunny",
                "Big Buck Bunny",
                State::Seeding,
                276_134_947,
                276_134_947,
            ),
            video(
                "salt-flats",
                "Salt Flats at Dusk",
                State::Fetching,
                3 * GIB,
                GIB,
            ),
            video(
                "disguised",
                "Holiday\u{202e}gpj.exe \u{200b}\u{7}",
                State::Seeding,
                10 << 20,
                10 << 20,
            ),
            video("gone", "A video nobody seeds", State::Failed, 0, 0),
        ];
        videos[0].reasons = vec![Reason::Published];
        videos[0].sent = Some(7 * GIB);
        videos[3].detail = Some("no seeder answered within 60 s".into());
        videos[3].seeders = 0;
        Self {
            hello: HelloOk {
                proto: proto::PROTO,
                version: "0.1.4 (demo)".into(),
                node: Some(random_hex()),
                caps: [
                    cap::LIBRARY,
                    cap::LOOKUP,
                    cap::PUBLISH,
                    cap::SETTINGS,
                    cap::SHUTDOWN,
                ]
                .map(String::from)
                .to_vec(),
                pinned: Vec::new(),
                namespaces: vec![NETWORK.into()],
            },
            creator: npub::encode(&public),
            videos,
            rev: 1,
            page: LIST_PAGE,
            settings: Settings {
                relays: vec!["wss://relay.example".into()],
                iroh_relays: Vec::new(),
                cap_bytes: 50 * GIB,
                seeding: true,
            },
            keys: Vec::new(),
            outcomes: VecDeque::new(),
            running_for: 0,
            methods: Vec::new(),
            away: false,
        }
    }

    /// The same node, a publish of which `publish.status` says is still running for the
    /// first `asks` it is asked.
    pub fn publishing_for(mut self, asks: usize) -> Self {
        self.running_for = asks;
        self
    }

    /// The same node answering `list` and `lookup` in pages of `page` videos.
    pub fn paging(mut self, page: usize) -> Self {
        self.page = page.max(1);
        self
    }

    /// The videos it holds.
    pub fn videos(&self) -> &[Video] {
        &self.videos
    }

    /// The creator of the videos it started with, by npub.
    pub fn creator(&self) -> &str {
        &self.creator
    }

    /// The same node without capability `cap`.
    pub fn without(mut self, cap: &str) -> Self {
        self.hello.caps.retain(|c| c != cap);
        self
    }

    /// The same node started without a key: it says so, and offers its settings alone.
    pub fn keyless(mut self) -> Self {
        self.hello.node = None;
        self.hello.caps.retain(|c| c == cap::SETTINGS);
        self
    }

    /// The same node with `settings` fixed by its command line.
    pub fn pinning(mut self, settings: &[&str]) -> Self {
        self.hello.pinned = settings.iter().map(|s| (*s).to_owned()).collect();
        self
    }

    pub fn video(&self, a: &str) -> Option<&Video> {
        self.videos.iter().find(|v| v.a == a)
    }

    pub fn settings(&self) -> &Settings {
        &self.settings
    }

    /// The methods asked for so far, in order.
    pub fn methods(&self) -> &[&'static str] {
        &self.methods
    }

    /// Stop answering: the connection drops and new ones are refused.
    pub fn go_away(&mut self) {
        self.away = true;
    }

    pub fn come_back(&mut self) {
        self.away = false;
    }

    /// A connection to the node in `shared`, as [`crate::worker::Connect`] makes one.
    pub fn connect(shared: &Arc<Mutex<Self>>) -> Result<Box<dyn Link>, Error> {
        let fake = shared.lock().map_err(|_| refused())?;
        if fake.away {
            return Err(refused());
        }
        Ok(Box::new(FakeLink {
            hello: fake.hello.clone(),
            fake: shared.clone(),
        }))
    }

    /// What the node answers to `call`.
    pub fn answer(&mut self, call: &Call) -> Result<Value, ErrorBody> {
        self.methods.push(call.method());
        call.check()?;
        if call.cap().is_some_and(|c| !self.hello.has(c)) {
            return Err(ErrorBody::new(ErrorCode::UnknownMethod));
        }
        match call {
            Call::Hello(_) => json(&self.hello),
            Call::Status => {
                let count =
                    |f: &dyn Fn(&Video) -> bool| self.videos.iter().filter(|v| f(v)).count() as u32;
                json(&StatusOk {
                    downloading: count(&|v| {
                        !v.paused && matches!(v.state, State::Resolving | State::Fetching)
                    }),
                    seeding: count(&|v| !v.paused && v.state == State::Seeding),
                    paused: count(&|v| v.paused),
                    failed: count(&|v| v.state == State::Failed),
                    held_bytes: self.held(),
                    cap_bytes: self.settings.cap_bytes,
                    relays: self.settings.relays.len() as u32,
                    relays_connected: self.settings.relays.len() as u32,
                    seeding_on: self.settings.seeding,
                })
            }
            Call::List(l) if l.cursor.is_none() && l.rev == Some(self.rev) => json(&ListOk {
                rev: self.rev,
                unchanged: true,
                ..ListOk::default()
            }),
            Call::List(l) => {
                let (start, end) = page_of(l.cursor.as_deref(), self.videos.len(), self.page)?;
                json(&ListOk {
                    rev: self.rev,
                    unchanged: false,
                    held_bytes: Some(self.held()),
                    cap_bytes: Some(self.settings.cap_bytes),
                    videos: Some(self.videos[start..end].to_vec()),
                    next: (end < self.videos.len()).then(|| end.to_string()),
                    truncated: false,
                })
            }
            Call::Sources(v) => self.find(&v.a).and_then(|_| json(&SourcesOk::default())),
            Call::Routes(v) => self.find(&v.a).and_then(|_| json(&RoutesOk::default())),
            Call::SettingsGet => json(&SettingsGetOk {
                settings: self.settings.clone(),
                pinned: self.hello.pinned.clone(),
            }),
            Call::SettingsSet(s) => {
                let p = &s.settings;
                for (name, given) in [
                    (setting::RELAYS, p.relays.is_some()),
                    (setting::IROH_RELAYS, p.iroh_relays.is_some()),
                    (setting::CAP_BYTES, p.cap_bytes.is_some()),
                    (setting::SEEDING, p.seeding.is_some()),
                ] {
                    if given && self.hello.pinned.iter().any(|x| x == name) {
                        return Err(ErrorBody::about(ErrorCode::Pinned, name));
                    }
                }
                if let Some(relays) = &p.relays {
                    if relays.iter().any(|r| !r.starts_with("wss://")) {
                        return Err(ErrorBody::about(ErrorCode::Invalid, setting::RELAYS));
                    }
                    self.settings.relays = relays.clone();
                }
                if let Some(iroh) = &p.iroh_relays {
                    self.settings.iroh_relays = iroh.clone();
                }
                if let Some(cap_bytes) = p.cap_bytes {
                    // `list` reports the cap, so a new one is a new revision.
                    if cap_bytes != self.settings.cap_bytes {
                        self.rev += 1;
                    }
                    self.settings.cap_bytes = cap_bytes;
                }
                if let Some(seeding) = p.seeding {
                    self.settings.seeding = seeding;
                }
                json(&SettingsSetOk { restarted: true })
            }
            Call::Lookup(l) => {
                let creator = npub::key(&l.npub)
                    .ok_or_else(|| ErrorBody::about(ErrorCode::Invalid, "npub"))?;
                if l.namespace.split(':').count() != 3 || !l.namespace.starts_with("nfx:") {
                    return Err(ErrorBody::about(ErrorCode::Invalid, "namespace"));
                }
                let found: &[_] = if l.namespace == NETWORK {
                    &PUBLISHED
                } else {
                    &[]
                };
                let size = self.page.min(LOOKUP_PAGE);
                let (start, end) = page_of(l.cursor.as_deref(), found.len(), size)?;
                json(&LookupOk {
                    videos: found[start..end]
                        .iter()
                        .map(|(id, title, published_at)| {
                            let a = format!("38504:{creator}:{NETWORK}:{id}");
                            Found {
                                held: self.video(&a).is_some(),
                                a,
                                title: (*title).to_owned(),
                                published_at: *published_at,
                            }
                        })
                        .collect(),
                    next: (end < found.len()).then(|| end.to_string()),
                    incomplete: false,
                })
            }
            Call::Add(v) => {
                if !v.a.starts_with("38504:") || v.a.split(':').count() < 4 {
                    return Err(ErrorBody::about(ErrorCode::Invalid, "a"));
                }
                if self.video(&v.a).is_some() {
                    return Err(ErrorBody::new(ErrorCode::Conflict));
                }
                let known = PUBLISHED
                    .iter()
                    .find(|(id, ..)| v.a.ends_with(&format!(":{NETWORK}:{id}")));
                self.videos.push(Video {
                    a: v.a.clone(),
                    title: known.map_or_else(String::new, |(_, title, _)| (*title).to_owned()),
                    state: State::Resolving,
                    detail: None,
                    paused: false,
                    reasons: vec![Reason::Downloaded],
                    size: 0,
                    held: 0,
                    received: 0,
                    sent: Some(0),
                    seeders: 0,
                    added_at: 1_795_800_000,
                });
                self.rev += 1;
                json(&AddOk {
                    state: State::Resolving,
                })
            }
            Call::Pause(v) | Call::Resume(v) => {
                let pause = matches!(call, Call::Pause(_));
                let i = self.find(&v.a)?;
                self.videos[i].paused = pause;
                self.rev += 1;
                json(&Done {})
            }
            Call::Remove(r) => {
                let i = self.find(&r.a)?;
                if r.delete_files && self.videos[i].reasons.contains(&Reason::Published) {
                    return Err(ErrorBody::about(ErrorCode::Denied, "delete_files"));
                }
                let gone = self.videos.remove(i);
                self.rev += 1;
                json(&RemoveOk {
                    deleted_bytes: if r.delete_files { gone.held } else { 0 },
                })
            }
            Call::Keys => json(&KeysOk {
                keys: self.keys.iter().map(|(npub, _)| npub.clone()).collect(),
            }),
            Call::KeyCreate => {
                if self.keys.len() >= MAX_KEYS {
                    return Err(ErrorBody::new(ErrorCode::OverCap));
                }
                // A public key drawn afresh, and the npub that encodes it (NIP-19).
                let public = random_bytes();
                let npub = npub::encode(&public);
                self.keys.push((npub.clone(), hex(&public)));
                json(&KeyCreateOk { npub })
            }
            Call::Publish(p) => {
                if self
                    .outcomes
                    .iter()
                    .any(|(attempt, _)| *attempt == p.attempt)
                {
                    return Err(ErrorBody::new(ErrorCode::Conflict));
                }
                let made = match self.keys.iter().find(|(npub, _)| *npub == p.key) {
                    None => Err(ErrorBody::about(ErrorCode::NotFound, "key")),
                    Some(_) if !p.package.starts_with('/') => {
                        Err(ErrorBody::about(ErrorCode::Invalid, "package"))
                    }
                    Some((_, creator)) => Ok(PublishOk {
                        a: format!("38504:{creator}:{NETWORK}:published"),
                        relays: 1,
                    }),
                };
                if let Ok(ok) = &made {
                    // Published again, it is kept at its new revision.
                    self.videos.retain(|v| v.a != ok.a);
                    self.videos.push(Video {
                        a: ok.a.clone(),
                        title: p.title.clone(),
                        state: State::Seeding,
                        detail: None,
                        paused: false,
                        reasons: vec![Reason::Published],
                        size: 42 << 20,
                        held: 42 << 20,
                        received: 0,
                        sent: Some(0),
                        seeders: 0,
                        added_at: 1_797_900_000,
                    });
                    self.rev += 1;
                }
                let outcome = match &made {
                    Ok(ok) => PublishStatusOk {
                        running: false,
                        a: Some(ok.a.clone()),
                        relays: Some(ok.relays),
                        error: None,
                        field: None,
                    },
                    Err(e) => PublishStatusOk {
                        running: false,
                        a: None,
                        relays: None,
                        error: Some(e.code),
                        field: e.field.clone(),
                    },
                };
                self.outcomes.push_back((p.attempt.clone(), outcome));
                if self.outcomes.len() > KEPT_ATTEMPTS {
                    self.outcomes.pop_front();
                }
                made.and_then(|ok| json(&ok))
            }
            Call::PublishStatus(s) => {
                let Some((_, outcome)) = self.outcomes.iter().find(|(a, _)| *a == s.attempt) else {
                    return Err(ErrorBody::new(ErrorCode::NotFound));
                };
                if self.running_for > 0 {
                    self.running_for -= 1;
                    return json(&PublishStatusOk {
                        running: true,
                        a: None,
                        relays: None,
                        error: None,
                        field: None,
                    });
                }
                json(outcome)
            }
            Call::Shutdown => {
                self.away = true;
                json(&Done {})
            }
        }
    }

    fn held(&self) -> u64 {
        self.videos.iter().map(|v| v.held).sum()
    }

    fn find(&self, a: &str) -> Result<usize, ErrorBody> {
        self.videos
            .iter()
            .position(|v| v.a == a)
            .ok_or_else(|| ErrorBody::about(ErrorCode::NotFound, "a"))
    }
}

/// The page `cursor` names of `all` items in pages of `size`: where it starts and ends. This
/// fake's cursor is the index of the page's first item.
fn page_of(cursor: Option<&str>, all: usize, size: usize) -> Result<(usize, usize), ErrorBody> {
    let start = match cursor {
        None => 0,
        Some(c) => c
            .parse::<usize>()
            .ok()
            .filter(|&i| i <= all)
            .ok_or_else(|| ErrorBody::about(ErrorCode::Invalid, "cursor"))?,
    };
    Ok((start, start.saturating_add(size).min(all)))
}

/// 32 bytes drawn from the standard library's per-process random hash keys: enough for a
/// demonstration key that is never used to sign, and a different one each time.
fn random_bytes() -> [u8; 32] {
    let mut bytes = [0u8; 32];
    for (i, part) in bytes.as_chunks_mut::<8>().0.iter_mut().enumerate() {
        let mut h = RandomState::new().build_hasher();
        h.write_u64(i as u64);
        *part = h.finish().to_be_bytes();
    }
    bytes
}

fn random_hex() -> String {
    hex(&random_bytes())
}

fn json<T: Serialize>(v: &T) -> Result<Value, ErrorBody> {
    serde_json::to_value(v).map_err(|_| ErrorBody::new(ErrorCode::Internal))
}

fn refused() -> Error {
    Error::Io(std::io::Error::from(std::io::ErrorKind::ConnectionRefused))
}

struct FakeLink {
    hello: HelloOk,
    fake: Arc<Mutex<Fake>>,
}

impl Link for FakeLink {
    fn hello(&self) -> &HelloOk {
        &self.hello
    }

    fn call(&mut self, call: &Call) -> Result<Value, Error> {
        let mut fake = self.fake.lock().map_err(|_| refused())?;
        if fake.away {
            return Err(Error::Io(std::io::Error::from(
                std::io::ErrorKind::ConnectionReset,
            )));
        }
        fake.answer(call).map_err(Error::Node)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::{Hello, Publish, SettingsPatch, SettingsSet};

    fn creator(a: &str) -> &str {
        a.split(':').nth(1).unwrap()
    }

    fn is_key(hex: &str) -> bool {
        hex.len() == 64
            && hex
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
    }

    #[test]
    fn its_keys_are_drawn_afresh_and_none_is_fixed() {
        let (one, two) = (Fake::new(), Fake::new());
        let (a, b) = (&one.videos()[0].a, &two.videos()[0].a);
        assert!(is_key(creator(a)) && is_key(creator(b)), "{a} {b}");
        assert_ne!(creator(a), creator(b));
        // Not one byte said 32 times.
        assert_ne!(creator(a), creator(a)[..2].repeat(32));
        let node = |f: &Fake| f.hello.node.clone().unwrap();
        assert!(is_key(&node(&one)));
        assert_ne!(node(&one), node(&two));
        assert_ne!(node(&one), creator(a));

        let mut f = Fake::new();
        f.answer(&Call::Hello(Hello {
            proto: proto::PROTO,
            client: "t".into(),
        }))
        .unwrap();
        let mut create = || -> String {
            let made: KeyCreateOk =
                serde_json::from_value(f.answer(&Call::KeyCreate).unwrap()).unwrap();
            made.npub
        };
        let (first, second) = (create(), create());
        assert_ne!(first, second);
        let mut publish = |key: &str, attempt: char| -> String {
            let call = Call::Publish(Publish {
                attempt: attempt.to_string().repeat(proto::ATTEMPT_HEX),
                package: "/srv/package".into(),
                key: key.into(),
                title: "t".into(),
                description: None,
                alt: None,
                tags: Vec::new(),
            });
            let made: PublishOk = serde_json::from_value(f.answer(&call).unwrap()).unwrap();
            made.a
        };
        let (a1, a2, b1) = (
            publish(first.as_str(), '0'),
            publish(first.as_str(), '1'),
            publish(second.as_str(), '2'),
        );
        assert!(is_key(creator(&a1)), "{a1}");
        // Every publish under one key comes from that key's creator, and another key's from
        // another.
        assert_eq!(creator(&a1), creator(&a2));
        assert_ne!(creator(&a1), creator(&b1));
        assert_ne!(creator(&a1), creator(&f.videos()[0].a));
    }

    fn create(f: &mut Fake) -> Result<String, ErrorBody> {
        let made: KeyCreateOk = serde_json::from_value(f.answer(&Call::KeyCreate)?).unwrap();
        Ok(made.npub)
    }

    fn publish(key: &str, attempt: char) -> Call {
        Call::Publish(Publish {
            attempt: attempt.to_string().repeat(proto::ATTEMPT_HEX),
            package: "/srv/package".into(),
            key: key.into(),
            title: "t".into(),
            description: None,
            alt: None,
            tags: Vec::new(),
        })
    }

    #[test]
    fn a_demo_key_is_an_npub_of_the_creator_its_publishes_are_signed_as() {
        let mut f = Fake::new();
        let npub = create(&mut f).unwrap();
        assert_eq!(npub.len(), proto::limit::NPUB);
        let made: PublishOk =
            serde_json::from_value(f.answer(&publish(&npub, '0')).unwrap()).unwrap();
        // The npub decodes to the very key the address names as its creator.
        assert_eq!(npub::key(&npub).as_deref(), Some(creator(&made.a)));
        // And the one it says its first videos are by, to theirs.
        assert_eq!(
            npub::key(f.creator()).as_deref(),
            Some(creator(&f.videos()[0].a))
        );
    }

    #[test]
    fn no_more_keys_are_made_than_a_node_holds() {
        let mut f = Fake::new();
        let made: Vec<String> = (0..MAX_KEYS).map(|_| create(&mut f).unwrap()).collect();
        let e = create(&mut f).unwrap_err();
        assert_eq!(e.code, ErrorCode::OverCap);
        let held: KeysOk = serde_json::from_value(f.answer(&Call::Keys).unwrap()).unwrap();
        assert_eq!(held.keys, made);
        // Each its own: a publish under the last is signed by the last.
        let mut unique = made.clone();
        unique.sort();
        unique.dedup();
        assert_eq!(unique.len(), MAX_KEYS);
        let last = made.last().unwrap();
        let a: PublishOk = serde_json::from_value(f.answer(&publish(last, '0')).unwrap()).unwrap();
        assert_eq!(npub::key(last).as_deref(), Some(creator(&a.a)));
    }

    #[test]
    fn a_lookup_finds_the_creator_s_videos_a_page_at_a_time() {
        let mut f = Fake::new().paging(3);
        let ask = |f: &mut Fake, npub: &str, namespace: &str, cursor: Option<&str>| {
            f.answer(&Call::Lookup(proto::Lookup {
                npub: npub.into(),
                namespace: namespace.into(),
                cursor: cursor.map(Into::into),
            }))
            .map(|v| serde_json::from_value::<LookupOk>(v).unwrap())
        };
        let npub = f.creator().to_owned();
        let first = ask(&mut f, &npub, NETWORK, None).unwrap();
        assert_eq!((first.videos.len(), first.next.as_deref()), (3, Some("3")));
        let last = ask(&mut f, &npub, NETWORK, first.next.as_deref()).unwrap();
        assert_eq!((last.videos.len(), last.next), (1, None));
        // Newest first, and the one of them it holds says so.
        let all: Vec<&Found> = first.videos.iter().chain(&last.videos).collect();
        assert!(
            all.windows(2)
                .all(|p| p[0].published_at > p[1].published_at)
        );
        let held: Vec<&str> = all
            .iter()
            .filter(|v| v.held)
            .map(|v| v.title.as_str())
            .collect();
        assert_eq!(held, ["Salt Flats at Dusk"]);
        // Another creator's are that creator's, and none of them held.
        let other = npub::encode(&[0xab; 32]);
        let theirs = ask(&mut f, &other, NETWORK, None).unwrap();
        assert!(
            theirs
                .videos
                .iter()
                .all(|v| !v.held && creator(&v.a) == "ab".repeat(32))
        );
        assert!(
            ask(&mut f, &npub, "nfx:mainnet:1", None)
                .unwrap()
                .videos
                .is_empty()
        );
        for (npub, namespace, field) in [
            // Its form is an npub's, its checksum is not.
            (
                npub.replace("npub1", "npub1q")[..63].to_owned(),
                NETWORK,
                "npub",
            ),
            (npub.clone(), "testnet", "namespace"),
        ] {
            let e = ask(&mut f, &npub, namespace, None).unwrap_err();
            assert_eq!(
                (e.code, e.field.as_deref()),
                (ErrorCode::Invalid, Some(field))
            );
        }
    }

    #[test]
    fn a_published_video_is_in_the_library_once_however_often_it_is_published() {
        let mut f = Fake::new();
        let npub = create(&mut f).unwrap();
        let before = f.videos().len();
        for attempt in ['0', '1'] {
            let made: PublishOk =
                serde_json::from_value(f.answer(&publish(&npub, attempt)).unwrap()).unwrap();
            let v = f.video(&made.a).unwrap();
            assert_eq!(v.reasons, [Reason::Published]);
            assert_eq!(f.videos().len(), before + 1);
        }
    }

    #[test]
    fn a_page_as_long_as_any_ends_where_the_library_does() {
        let mut f = Fake::new().paging(usize::MAX);
        let held = f.videos().len();
        let end = held.to_string();
        for (cursor, left) in [("1", held - 1), (end.as_str(), 0)] {
            let page: ListOk = serde_json::from_value(
                f.answer(&Call::List(proto::List {
                    rev: None,
                    cursor: Some(cursor.into()),
                }))
                .unwrap(),
            )
            .unwrap();
            assert_eq!(page.videos.map(|v| v.len()), Some(left));
            assert_eq!(page.next, None);
        }
    }

    #[test]
    fn a_publish_s_outcome_is_read_by_its_attempt() {
        let mut f = Fake::new().publishing_for(1);
        let npub = create(&mut f).unwrap();
        let made: PublishOk =
            serde_json::from_value(f.answer(&publish(&npub, '0')).unwrap()).unwrap();
        // The same attempt again is refused, not published twice.
        assert_eq!(
            f.answer(&publish(&npub, '0')).unwrap_err().code,
            ErrorCode::Conflict
        );
        let status = |f: &mut Fake, attempt: char| {
            f.answer(&Call::PublishStatus(proto::PublishStatus {
                attempt: attempt.to_string().repeat(proto::ATTEMPT_HEX),
            }))
            .map(|v| serde_json::from_value::<PublishStatusOk>(v).unwrap())
        };
        assert!(status(&mut f, '0').unwrap().running);
        let done = status(&mut f, '0').unwrap();
        assert!(!done.running);
        assert_eq!((done.a, done.relays), (Some(made.a), Some(1)));
        // A refused publish is kept as its error; one never made is not found.
        let stranger = npub::encode(&[0xab; 32]);
        f.answer(&publish(&stranger, '1')).unwrap_err();
        let refused = status(&mut f, '1').unwrap();
        assert_eq!(
            (refused.error, refused.field.as_deref()),
            (Some(ErrorCode::NotFound), Some("key"))
        );
        assert_eq!(status(&mut f, '2').unwrap_err().code, ErrorCode::NotFound);
    }

    #[test]
    fn a_new_cap_is_a_new_revision_and_the_same_cap_is_not() {
        let mut f = Fake::new();
        let set = |cap_bytes| {
            Call::SettingsSet(SettingsSet {
                settings: SettingsPatch {
                    cap_bytes: Some(cap_bytes),
                    ..SettingsPatch::default()
                },
            })
        };
        let rev = f.rev;
        f.answer(&set(50 * GIB)).unwrap();
        assert_eq!(f.rev, rev);
        f.answer(&set(60 * GIB)).unwrap();
        assert_eq!(f.rev, rev + 1);
    }
}
