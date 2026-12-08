//! A node in memory that answers as `nutflixd` does (`docs/nfx/control.md` §4): for the tests,
//! and for `nutflix-manager --demo`, which shows the window with no node at all.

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
    keys: Vec<String>,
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
    /// something else, offering everything but the wallet.
    pub fn new() -> Self {
        let creator = "ab".repeat(32);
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
                node: Some("fa".repeat(32)),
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
                keys: self.keys.clone(),
            }),
            Call::KeyCreate => {
                let npub = format!("npub1{}", "q".repeat(57) + &self.keys.len().to_string());
                self.keys.push(npub.clone());
                json(&KeyCreateOk { npub })
            }
            Call::Publish(p) => {
                if !self.keys.contains(&p.key) {
                    return Err(ErrorBody::about(ErrorCode::NotFound, "key"));
                }
                json(&PublishOk {
                    a: format!("38504:{}:nfx:testnet:1:published", "cd".repeat(32)),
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
