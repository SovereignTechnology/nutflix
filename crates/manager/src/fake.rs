//! A node in memory that answers as `nutflixd` does (`docs/nfx/control.md` §4): for the tests,
//! and for `nutflix-manager --demo`, which shows the window with no node at all.

use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher as _, Hasher as _};
use std::sync::{Arc, Mutex};

use serde::Serialize;
use serde_json::Value;

use crate::proto::{
    self, AddOk, Call, Done, ErrorBody, ErrorCode, HelloOk, KeyCreateOk, KeysOk, LIST_PAGE, ListOk,
    LookupOk, PublishOk, Reason, RemoveOk, RoutesOk, Settings, SettingsGetOk, SettingsSetOk,
    SourcesOk, State, StatusOk, Video, cap, setting,
};
use crate::socket::Error;
use crate::worker::Link;

const GIB: u64 = 1 << 30;

pub struct Fake {
    hello: HelloOk,
    videos: Vec<Video>,
    rev: u64,
    /// Videos a `list` page holds.
    page: usize,
    settings: Settings,
    /// Creator keys by npub, each with the identity drawn for it when it was made: what a
    /// `publish` under that key is signed as.
    keys: Vec<(String, String)>,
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
        let creator = random_hex();
        let a = |id: &str| format!("38504:{creator}:nfx:testnet:1:{id}");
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
                namespaces: vec!["nfx:testnet:1".into()],
            },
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
            methods: Vec::new(),
            away: false,
        }
    }

    /// The same node answering `list` in pages of `page` videos.
    pub fn paging(mut self, page: usize) -> Self {
        self.page = page.max(1);
        self
    }

    /// The videos it holds.
    pub fn videos(&self) -> &[Video] {
        &self.videos
    }

    /// The same node without capability `cap`.
    pub fn without(mut self, cap: &str) -> Self {
        self.hello.caps.retain(|c| c != cap);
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
                // This fake's cursor is the index of the page's first video.
                let start = match &l.cursor {
                    None => 0,
                    Some(c) => c
                        .parse::<usize>()
                        .ok()
                        .filter(|&i| i <= self.videos.len())
                        .ok_or_else(|| ErrorBody::about(ErrorCode::Invalid, "cursor"))?,
                };
                let end = (start + self.page).min(self.videos.len());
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
            Call::Lookup(_) => json(&LookupOk::default()),
            Call::Add(v) => {
                if !v.a.starts_with("38504:") || v.a.split(':').count() < 4 {
                    return Err(ErrorBody::about(ErrorCode::Invalid, "a"));
                }
                if self.video(&v.a).is_some() {
                    return Err(ErrorBody::new(ErrorCode::Conflict));
                }
                self.videos.push(Video {
                    a: v.a.clone(),
                    title: String::new(),
                    state: State::Resolving,
                    detail: None,
                    paused: false,
                    reasons: vec![Reason::Downloaded],
                    size: 0,
                    held: 0,
                    received: 0,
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
                // An npub of the right shape, told apart by its last character.
                const BECH32: &[u8] = b"qpzry9x8gf2tvdw0s3jn54khce6mua7l";
                let last = BECH32[self.keys.len() % BECH32.len()] as char;
                let npub = format!("npub1{}{last}", "q".repeat(57));
                self.keys.push((npub.clone(), random_hex()));
                json(&KeyCreateOk { npub })
            }
            Call::Publish(p) => {
                let Some((_, creator)) = self.keys.iter().find(|(npub, _)| *npub == p.key) else {
                    return Err(ErrorBody::about(ErrorCode::NotFound, "key"));
                };
                json(&PublishOk {
                    a: format!("38504:{creator}:nfx:testnet:1:published"),
                    relays: 1,
                })
            }
            // The fake answers each publish at once and keeps no outcome to read later.
            Call::PublishStatus(_) => Err(ErrorBody::new(ErrorCode::NotFound)),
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

/// 32 bytes in hex, drawn from the standard library's per-process random hash keys: enough
/// for a demonstration key that is never used to sign, and a different one each time.
fn random_hex() -> String {
    let mut hex = String::with_capacity(64);
    for i in 0..4u64 {
        let mut h = RandomState::new().build_hasher();
        h.write_u64(i);
        hex.push_str(&format!("{:016x}", h.finish()));
    }
    hex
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
