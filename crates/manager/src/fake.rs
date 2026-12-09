//! A node in memory that answers as `nutflixd` does (`docs/nfx/control.md` §4): for the tests,
//! and for `nutflix-manager --demo`, which shows the window with no node at all.

use std::collections::VecDeque;
use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher as _, Hasher as _};
use std::sync::{Arc, Mutex};

use serde::Serialize;
use serde_json::Value;

use crate::proto::{
    self, AddOk, Call, Done, ErrorBody, ErrorCode, HelloOk, KEPT_ATTEMPTS, KeyCreateOk, KeysOk,
    LIST_PAGE, ListOk, LookupOk, MAX_KEYS, PublishOk, PublishStatusOk, Reason, RemoveOk, RoutesOk,
    Settings, SettingsGetOk, SettingsSetOk, SourcesOk, State, StatusOk, Video, cap, setting,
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
                let end = start.saturating_add(self.page).min(self.videos.len());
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
                // The protocol names no code for a key past the limit: the node will not
                // make one, and keeps those it has.
                if self.keys.len() >= MAX_KEYS {
                    return Err(ErrorBody::new(ErrorCode::Denied));
                }
                // A public key drawn afresh, and the npub that encodes it (NIP-19).
                let public = random_bytes();
                let npub = bech32("npub", &public);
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
                    Some((_, creator)) => Ok(PublishOk {
                        a: format!("38504:{creator}:nfx:testnet:1:published"),
                        relays: 1,
                    }),
                    None => Err(ErrorBody::about(ErrorCode::NotFound, "key")),
                };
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

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// The bech32 alphabet (BIP-173).
const BECH32: &[u8; 32] = b"qpzry9x8gf2tvdw0s3jn54khce6mua7l";

/// `data` in bech32 under the prefix `hrp`, as NIP-19 writes a key: `npub1…`. The bytes
/// are regrouped into 5-bit values, the last padded with zero bits, and six checksum
/// values follow (BIP-173).
fn bech32(hrp: &str, data: &[u8]) -> String {
    let mut values = Vec::with_capacity(data.len() * 8 / 5 + 1);
    let (mut acc, mut bits) = (0u32, 0u32);
    for &b in data {
        acc = ((acc << 8) | u32::from(b)) & 0xfff;
        bits += 8;
        while bits >= 5 {
            bits -= 5;
            values.push(((acc >> bits) & 31) as u8);
        }
    }
    if bits > 0 {
        values.push(((acc << (5 - bits)) & 31) as u8);
    }
    let mut summed = hrp_values(hrp);
    summed.extend(&values);
    summed.extend([0; 6]);
    let sum = polymod(&summed) ^ 1;
    let check = (0..6).map(|i| ((sum >> (5 * (5 - i))) & 31) as u8);
    let mut out = format!("{hrp}1");
    out.extend(
        values
            .into_iter()
            .chain(check)
            .map(|v| BECH32[usize::from(v)] as char),
    );
    out
}

/// The prefix as the checksum covers it: each byte's high bits, a zero, then its low bits.
fn hrp_values(hrp: &str) -> Vec<u8> {
    let mut v: Vec<u8> = hrp.bytes().map(|b| b >> 5).collect();
    v.push(0);
    v.extend(hrp.bytes().map(|b| b & 31));
    v
}

/// The bech32 checksum function over 5-bit values (BIP-173).
fn polymod(values: &[u8]) -> u32 {
    const GEN: [u32; 5] = [
        0x3b6a_57b2,
        0x2650_8e6d,
        0x1ea1_19fa,
        0x3d42_33dd,
        0x2a14_62b3,
    ];
    let mut chk = 1u32;
    for &v in values {
        let top = chk >> 25;
        chk = ((chk & 0x01ff_ffff) << 5) ^ u32::from(v);
        for (i, g) in GEN.iter().enumerate() {
            if (top >> i) & 1 == 1 {
                chk ^= g;
            }
        }
    }
    chk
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

    /// The 32 bytes an npub encodes, once its prefix and checksum are checked.
    fn npub_bytes(npub: &str) -> Vec<u8> {
        let (hrp, data) = npub.rsplit_once('1').unwrap();
        assert_eq!(hrp, "npub");
        let values: Vec<u8> = data
            .bytes()
            .map(|c| BECH32.iter().position(|&x| x == c).unwrap() as u8)
            .collect();
        let mut summed = hrp_values(hrp);
        summed.extend(&values);
        assert_eq!(polymod(&summed), 1, "{npub}: bad checksum");
        let (mut out, mut acc, mut bits) = (Vec::new(), 0u32, 0u32);
        for &v in &values[..values.len() - 6] {
            acc = ((acc << 5) | u32::from(v)) & 0xfff;
            bits += 5;
            if bits >= 8 {
                bits -= 8;
                out.push((acc >> bits) as u8);
            }
        }
        // What is left over is padding, all zero.
        assert!(
            bits < 5 && (acc & ((1 << bits) - 1)) == 0,
            "{npub}: bad padding"
        );
        out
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
        // The encoder against known keys: NIP-19's example, and 32 bytes of 0xab.
        let known = "3bf0c63fcb93463407af97a5e5ee64fa883d107ef9e558472c4eb9aaaefa459d";
        let bytes: Vec<u8> = (0..32)
            .map(|i| u8::from_str_radix(&known[2 * i..2 * i + 2], 16).unwrap())
            .collect();
        assert_eq!(
            bech32("npub", &bytes),
            "npub180cvv07tjdrrgpa0j7j7tmnyl2yr6yr7l8j4s3evf6u64th6gkwsyjh6w6"
        );
        assert_eq!(
            bech32("npub", &[0xab; 32]),
            "npub14w46h2at4w46h2at4w46h2at4w46h2at4w46h2at4w46h2at4w4scf6zts"
        );
        assert_eq!(npub_bytes(&bech32("npub", &bytes)), bytes);

        let mut f = Fake::new();
        let npub = create(&mut f).unwrap();
        assert_eq!(npub.len(), proto::limit::NPUB);
        let made: PublishOk =
            serde_json::from_value(f.answer(&publish(&npub, '0')).unwrap()).unwrap();
        // The npub decodes to the very key the address names as its creator.
        assert_eq!(hex(&npub_bytes(&npub)), creator(&made.a));
    }

    #[test]
    fn no_more_keys_are_made_than_a_node_holds() {
        let mut f = Fake::new();
        let made: Vec<String> = (0..MAX_KEYS).map(|_| create(&mut f).unwrap()).collect();
        let e = create(&mut f).unwrap_err();
        assert_eq!(e.code, ErrorCode::Denied);
        let held: KeysOk = serde_json::from_value(f.answer(&Call::Keys).unwrap()).unwrap();
        assert_eq!(held.keys, made);
        // Each its own: a publish under the last is signed by the last.
        let mut unique = made.clone();
        unique.sort();
        unique.dedup();
        assert_eq!(unique.len(), MAX_KEYS);
        let last = made.last().unwrap();
        let a: PublishOk = serde_json::from_value(f.answer(&publish(last, '0')).unwrap()).unwrap();
        assert_eq!(hex(&npub_bytes(last)), creator(&a.a));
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
        let stranger = bech32("npub", &[0xab; 32]);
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
