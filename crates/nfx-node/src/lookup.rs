//! Answering seeder lookups (NFX-17 §3): a viewer asks who seeds a video, and this node answers
//! at once with its own signed beacon.
//!
//! [`Book`] holds every decision and is pure (callers pass the clock and the event). [`Answerer`]
//! runs it on a relay connection of its own, so a slow publish never delays an answer.
//!
//! An ask is free to send, so the work it can cause is bounded before anything else: at most
//! [`VERIFY_PER_SEC`] signature checks a second per relay, none when a budget is already empty,
//! and budgets charged only after the ask verifies. An empty budget means no answer, and the
//! periodic beacon covers the viewer.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use n0_future::StreamExt as _;
use nfx_proto::KIND_BEACON;
use nfx_proto::beacon::{self, Beacon, BeaconContent, parse_a_tag};
use nfx_proto::event::Event;
use nfx_proto::lookup::{self, KIND_LOOKUP, Parsed, Type};
use nostr_sdk::prelude as ns;

use crate::nostr::{BEACON_TTL, RESUBSCRIBE_EVERY, from_nostr, to_nostr};
use crate::relay_share::RelayShare;

/// Asks verified per second per relay; the rest are dropped unverified.
pub const VERIFY_PER_SEC: u32 = 32;
/// Tells per (asker, video) per [`ASKER_WINDOW_SECS`]: the viewer's one re-ask.
pub const TELLS_PER_ASKER: usize = 2;
pub const ASKER_WINDOW_SECS: u64 = 10;
/// Per video: this many at once, then [`VIDEO_PER_SEC`].
pub const VIDEO_BURST: u64 = 8;
pub const VIDEO_PER_SEC: u64 = 1;
/// Across all videos: this many at once, then [`OVERALL_PER_SEC`].
pub const OVERALL_BURST: u64 = 32;
pub const OVERALL_PER_SEC: u64 = 4;
/// An ask heard on another relay within this long gets the same tell there, at no charge.
pub const ANSWER_AGAIN_SECS: u64 = 10;
/// How long an answered ask is remembered.
pub const SEEN_SECS: u64 = 120;
/// A tell embeds the newest beacon only if it has more than this long to live as the tell is
/// signed (NFX-17 §3); otherwise a new one is signed. A copy of the tell may go out up to
/// [`ANSWER_AGAIN_SECS`] later, so every copy leaves with more than 30 s to live: unexpired for a
/// viewer whose clock runs up to 30 s ahead, less the time the copy takes to arrive.
pub const MIN_BEACON_LIFE: u64 = 30 + ANSWER_AGAIN_SECS;

/// Answered asks remembered at once; past this the oldest go.
const MAX_ANSWERED: usize = 8192;
/// (asker, video) pairs remembered at once. Only an answered ask makes an entry.
const MAX_ASKERS: usize = 4096;
/// Videos per subscription filter, within NFX-04 §2's 256 tag values.
const VIDEOS_PER_FILTER: usize = 250;
/// How often the subscriptions are checked against the videos and the connected relays.
const SUBSCRIPTION_CHECK: Duration = Duration::from_secs(2);
const SEND_TIMEOUT: Duration = Duration::from_secs(5);

/// A token bucket, counted in thousandths of a token so that it refills smoothly.
#[derive(Debug, Clone, Copy)]
struct Bucket {
    milli: u64,
    at_ms: u64,
    burst: u64,
    per_sec: u64,
}

impl Bucket {
    fn new(burst: u64, per_sec: u64, now_ms: u64) -> Self {
        Self {
            milli: burst * 1000,
            at_ms: now_ms,
            burst,
            per_sec,
        }
    }

    fn has_one(&mut self, now_ms: u64) -> bool {
        let elapsed = now_ms.saturating_sub(self.at_ms);
        self.milli = self
            .milli
            .saturating_add(elapsed.saturating_mul(self.per_sec))
            .min(self.burst * 1000);
        self.at_ms = self.at_ms.max(now_ms);
        self.milli >= 1000
    }

    fn take(&mut self) {
        self.milli = self.milli.saturating_sub(1000);
    }
}

#[derive(Debug)]
struct Served {
    beacon: Event,
    expiration: u64,
    content: BeaconContent,
    bucket: Bucket,
}

#[derive(Debug)]
struct Answered {
    /// The video asked about: forgetting it drops this answer too.
    a: String,
    at: u64,
    tell: Event,
    relays: HashSet<String>,
}

/// What this node is announcing, and what it has answered.
#[derive(Debug)]
pub struct Book {
    videos: BTreeMap<String, Served>,
    overall: Bucket,
    /// (asker, a) → when it was answered.
    askers: HashMap<(String, String), VecDeque<u64>>,
    answered: HashMap<String, Answered>,
    /// The ids in `answered`, oldest first.
    order: VecDeque<String>,
    /// Relay → (the second, signature checks made in it).
    verifying: HashMap<String, (u64, u32)>,
}

impl Book {
    #[must_use]
    pub fn new(now_ms: u64) -> Self {
        Self {
            videos: BTreeMap::new(),
            overall: Bucket::new(OVERALL_BURST, OVERALL_PER_SEC, now_ms),
            askers: HashMap::new(),
            answered: HashMap::new(),
            order: VecDeque::new(),
            verifying: HashMap::new(),
        }
    }

    /// Hold `beacon`, this node's newest for the video `a`, to embed in tells. A beacon that does
    /// not verify, or serves another video, is not held.
    pub fn serve(&mut self, a: &str, beacon: Event, content: BeaconContent, now_ms: u64) {
        let Ok(parsed) = Beacon::from_event(&beacon, now_ms / 1000) else {
            return;
        };
        if beacon.single_tag("a").ok().flatten().map(|v| v[0].as_str()) != Some(a) {
            return;
        }
        let expiration = parsed.expiration;
        match self.videos.get_mut(a) {
            Some(held) => {
                held.beacon = beacon;
                held.expiration = expiration;
                held.content = content;
            }
            None => {
                self.videos.insert(
                    a.to_owned(),
                    Served {
                        beacon,
                        expiration,
                        content,
                        bucket: Bucket::new(VIDEO_BURST, VIDEO_PER_SEC, now_ms),
                    },
                );
            }
        }
    }

    /// Stop answering for the video `a`.
    pub fn forget(&mut self, a: &str) {
        self.videos.remove(a);
        // An ask answered on one relay must not be answered again on another once the video is
        // no longer served: `order` keeps the ids, and `expire` drops the stale ones.
        self.answered.retain(|_, done| done.a != a);
    }

    /// The videos to listen for, by network.
    fn wanted(&self) -> BTreeMap<String, Vec<String>> {
        let mut out: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for a in self.videos.keys() {
            if let Ok((_, addr)) = parse_a_tag(a) {
                out.entry(addr.namespace().to_string())
                    .or_default()
                    .push(a.clone());
            }
        }
        out
    }

    fn expire(&mut self, now: u64) {
        while let Some(id) = self.order.front() {
            let old = self
                .answered
                .get(id)
                .is_none_or(|d| now >= d.at + SEEN_SECS);
            if !old && self.order.len() < MAX_ANSWERED {
                break;
            }
            if let Some(id) = self.order.pop_front() {
                self.answered.remove(&id);
            }
        }
        if self.askers.len() >= MAX_ASKERS {
            self.askers
                .retain(|_, times| times.back().is_some_and(|at| now < at + ASKER_WINDOW_SECS));
        }
    }

    /// The tell to send on `relay` in answer to `ev`, if any. Everything `ev` says is unverified
    /// until [`lookup::read`] passes, so nothing is charged or remembered before that.
    pub fn offer(
        &mut self,
        ev: &Event,
        relay: &str,
        secret: &[u8; 32],
        now_ms: u64,
    ) -> Option<Event> {
        let now = now_ms / 1000;
        if ev.kind != KIND_LOOKUP {
            return None;
        }
        self.expire(now);
        // Already answered: the same tell on a relay that has not had it, so that one relay
        // swallowing tells cannot silence this seeder on the others (§3).
        if let Some(done) = self.answered.get_mut(&ev.id) {
            if now >= done.at + ANSWER_AGAIN_SECS || !done.relays.insert(relay.to_owned()) {
                return None;
            }
            return Some(done.tell.clone());
        }
        let shape = lookup::shape(ev, now).ok()?;
        if shape.kind != Type::Ask
            || !lookup::size_ok(Type::Ask, serde_json::to_string(ev).ok()?.len())
            || !self.videos.contains_key(&shape.a)
        {
            return None;
        }
        // Room for the work first, then for the answer. Reading a budget changes nothing.
        let slot = self.verifying.entry(relay.to_owned()).or_insert((now, 0));
        if slot.0 != now {
            *slot = (now, 0);
        }
        if slot.1 >= VERIFY_PER_SEC {
            return None;
        }
        if !self.overall.has_one(now_ms) {
            return None;
        }
        let key = (shape.asker.clone(), shape.a.clone());
        let answered_lately = self.askers.get(&key).map_or(0, |times| {
            times
                .iter()
                .filter(|at| now < **at + ASKER_WINDOW_SECS)
                .count()
        });
        if answered_lately >= TELLS_PER_ASKER {
            return None;
        }
        let video = self.videos.get_mut(&shape.a)?;
        if !video.bucket.has_one(now_ms) {
            return None;
        }
        slot.1 += 1;
        let Parsed::Ask(ask) = lookup::read(ev, now).ok()? else {
            return None;
        };

        if video.expiration.saturating_sub(now) <= MIN_BEACON_LIFE {
            let tags = beacon::tags(&shape.a, now, BEACON_TTL).ok()?;
            let fresh =
                Event::sign(secret, now, KIND_BEACON, tags, video.content.to_content()).ok()?;
            video.expiration = Beacon::from_event(&fresh, now).ok()?.expiration;
            video.beacon = fresh;
        }
        // The ask's signer, verified just above, and no key named in a tag.
        let tell = lookup::tell(secret, &video.beacon, &ask.asker, now).ok()?;

        video.bucket.take();
        self.overall.take();
        let times = self.askers.entry(key).or_default();
        while times
            .front()
            .is_some_and(|at| now >= at + ASKER_WINDOW_SECS)
        {
            times.pop_front();
        }
        times.push_back(now);
        self.order.push_back(ev.id.clone());
        self.answered.insert(
            ev.id.clone(),
            Answered {
                a: shape.a.clone(),
                at: now,
                tell: tell.clone(),
                relays: HashSet::from([relay.to_owned()]),
            },
        );
        Some(tell)
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

/// Answers lookups on `relays` until shut down.
#[derive(Clone)]
pub struct Answerer {
    book: Arc<Mutex<Book>>,
    client: ns::Client,
    task: Arc<tokio::task::AbortHandle>,
}

impl Answerer {
    /// Connect to `relays`, without waiting for them, and start answering for the videos given
    /// to [`Answerer::serve`]. `secret` is the key this node signs its beacons with.
    ///
    /// Tells come out of `share`, this key's share of each relay (NFX-03 §7, decision record
    /// 0111), which its beacons draw on too (NFX-17 §3): a tell with no room on a relay is not
    /// sent there. A relay's `rate-limited:` answer to one pauses tells and beacons to it alike;
    /// its `blocked:` answer pauses only tells there ([`RelayShare::answered_tell`]).
    pub async fn start(
        relays: &[String],
        secret: [u8; 32],
        share: Arc<RelayShare>,
    ) -> crate::Result<Self> {
        Self::start_on(ns::Client::default(), relays, secret, share).await
    }

    /// [`Answerer::start`], connecting through `classes`' transport, so that a relay it
    /// requires public ([`crate::relay_class::RelayClasses::require_public`]) is reached only
    /// at a public address.
    pub async fn start_with(
        relays: &[String],
        secret: [u8; 32],
        share: Arc<RelayShare>,
        classes: &crate::relay_class::RelayClasses,
    ) -> crate::Result<Self> {
        let client = ns::Client::builder()
            .websocket_transport(classes.transport())
            .build();
        Self::start_on(client, relays, secret, share).await
    }

    async fn start_on(
        client: ns::Client,
        relays: &[String],
        secret: [u8; 32],
        share: Arc<RelayShare>,
    ) -> crate::Result<Self> {
        for url in relays {
            client
                .add_relay(url.as_str())
                .await
                .map_err(crate::NodeError::relay)?;
        }
        client.connect().await;
        let book = Arc::new(Mutex::new(Book::new(now_ms())));
        let task = tokio::spawn(run(client.clone(), book.clone(), secret, share));
        Ok(Self {
            book,
            client,
            task: Arc::new(task.abort_handle()),
        })
    }

    fn book(&self) -> std::sync::MutexGuard<'_, Book> {
        self.book.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Hold `beacon`, the newest signed for the video `a`.
    pub fn serve(&self, a: &str, beacon: Event, content: BeaconContent) {
        self.book().serve(a, beacon, content, now_ms());
    }

    /// Stop answering for the video `a`.
    pub fn forget(&self, a: &str) {
        self.book().forget(a);
    }

    pub async fn shutdown(&self) {
        self.task.abort();
        self.client.shutdown().await;
    }
}

/// A subscription as held: its id, its network and the videos it asks about.
type Held = (ns::SubscriptionId, String, Vec<String>);

async fn run(client: ns::Client, book: Arc<Mutex<Book>>, secret: [u8; 32], share: Arc<RelayShare>) {
    let mut notes = client.notifications();
    let mut check = tokio::time::interval(SUBSCRIPTION_CHECK);
    check.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut held = Subscriptions::default();
    loop {
        tokio::select! {
            _ = check.tick() => {
                let wanted = book.lock().unwrap_or_else(PoisonError::into_inner).wanted();
                held.keep(&client, &wanted).await;
            }
            note = notes.next() => match note {
                Some(ns::ClientNotification::Event { relay_url, event, .. }) => {
                    let Ok(ask) = from_nostr(&event) else { continue };
                    let tell = book
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .offer(&ask, relay_url.as_str(), &secret, now_ms());
                    let Some(tell) = tell.and_then(|t| to_nostr(&t).ok()) else { continue };
                    // Within this key's share of the relay, or not at all: the periodic beacon
                    // covers the viewer.
                    if !share.tell(relay_url.as_str(), tokio::time::Instant::now()) {
                        continue;
                    }
                    if let Some(relay) = client.relays().await.get(&relay_url).cloned() {
                        let share = share.clone();
                        tokio::spawn(async move {
                            let sent = relay.send_event(&tell).ok_timeout(SEND_TIMEOUT).await;
                            // A refusal's pause runs from its answer. A timeout is no answer,
                            // and changes nothing (`RelayShare::answered_tell`).
                            let why = sent.err().map(|e| e.to_string());
                            share.answered_tell(
                                relay_url.as_str(),
                                why.as_deref().map_or(Ok(()), Err),
                                tokio::time::Instant::now(),
                            );
                        });
                    }
                }
                Some(ns::ClientNotification::Message { relay_url, message }) => {
                    if let ns::RelayMessage::Closed { subscription_id, .. } = *message {
                        held.closed(&client, relay_url, &subscription_id).await;
                    }
                }
                Some(ns::ClientNotification::Shutdown) | None => return,
            },
        }
    }
}

fn ask_filter(namespace: &str, videos: &[String]) -> ns::Filter {
    ns::Filter::new()
        .kind(ns::Kind::from(KIND_LOOKUP))
        .custom_tag(ns::SingleLetterTag::LOWERCASE_N, namespace.to_owned())
        .custom_tag(ns::SingleLetterTag::LOWERCASE_T, "ask")
        .custom_tags(ns::SingleLetterTag::LOWERCASE_A, videos.iter().cloned())
        .since(ns::Timestamp::from(
            crate::unix_now().saturating_sub(lookup::MAX_AGE),
        ))
}

/// The subscriptions every connected relay holds, one per chunk of videos.
#[derive(Default)]
struct Subscriptions {
    held: Vec<Held>,
    /// The ids of those they replaced, while a relay still has one.
    replaced: Vec<ns::SubscriptionId>,
    /// The last id given out.
    seq: u64,
    /// The relays that closed one, and when each may get it again.
    closed: HashMap<ns::RelayUrl, tokio::time::Instant>,
}

impl Subscriptions {
    /// Make them ask for the videos `wanted`. A chunk that changed gets a new one, under an id
    /// of its own: nostr-sdk refuses an id a relay holds, and the new list with it. A relay that
    /// lacks one (it connected late, or closed it) gets it. Each relay keeps those it had until
    /// it was sent all that replace them: one that is left alone for now (it closed another, or
    /// it is not connected) loses none. One that then closes a new one has neither until it gets
    /// that again: it may have had no room for both.
    async fn keep(&mut self, client: &ns::Client, wanted: &BTreeMap<String, Vec<String>>) {
        let mut next: Vec<Held> = Vec::new();
        for (namespace, videos) in wanted {
            for chunk in videos.chunks(VIDEOS_PER_FILTER) {
                let same = |(_, n, v): &&Held| n == namespace && v == chunk;
                next.push(self.held.iter().find(same).cloned().unwrap_or_else(|| {
                    self.seq += 1;
                    let id = ns::SubscriptionId::new(format!("nfx-lookup-{}", self.seq));
                    (id, namespace.clone(), chunk.to_vec())
                }));
            }
        }
        let was = std::mem::replace(&mut self.held, next);
        let gone = was
            .into_iter()
            .map(|(id, ..)| id)
            .filter(|id| !self.held.iter().any(|(held, ..)| held == id));
        self.replaced.extend(gone);
        let now = tokio::time::Instant::now();
        self.closed.retain(|_, again| now < *again);
        let mut still = Vec::new();
        for (url, relay) in client.relays().await {
            let mut sent = relay.status().is_connected() && !self.closed.contains_key(&url);
            if sent {
                for (id, namespace, videos) in &self.held {
                    if relay.subscription(id).await.is_none() {
                        // Best effort: the next check tries again.
                        sent &= relay
                            .subscribe(vec![ask_filter(namespace, videos)])
                            .with_id(id.clone())
                            .await
                            .is_ok();
                    }
                }
            }
            // Only now those they replace, so that no ask falls between the two.
            for id in &self.replaced {
                if relay.subscription(id).await.is_none() {
                    continue;
                }
                if sent {
                    let _ = relay.unsubscribe(id).await;
                } else {
                    still.push(id.clone());
                }
            }
        }
        self.replaced.retain(|id| still.contains(id));
    }

    /// The relay at `url` closed the subscription `id`: it gets it again, but not at once.
    /// nostr-sdk keeps one closed with `rate-limited:` without ever sending it again, so it is
    /// dropped there first.
    async fn closed(&mut self, client: &ns::Client, url: ns::RelayUrl, id: &ns::SubscriptionId) {
        let mut ids = self
            .held
            .iter()
            .map(|(held, ..)| held)
            .chain(&self.replaced);
        if !ids.any(|held| held == id) {
            return;
        }
        if let Some(relay) = client.relays().await.get(&url) {
            let _ = relay.unsubscribe(id).await;
        }
        let again = tokio::time::Instant::now() + RESUBSCRIBE_EVERY;
        self.closed.insert(url, again);
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use nfx_proto::namespace::VideoAddr;

    use super::*;

    struct Fixture {
        now: u64,
        a: String,
        seeder: [u8; 32],
        beacon: Event,
        content: BeaconContent,
    }

    fn fixture() -> Fixture {
        let v: serde_json::Value =
            serde_json::from_str(include_str!("../../../spec/test-vectors/lookup.json")).unwrap();
        let hex = v["secret_keys_DO_NOT_USE"]["seeder"].as_str().unwrap();
        let mut seeder = [0u8; 32];
        for (i, b) in seeder.iter_mut().enumerate() {
            *b = u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).unwrap();
        }
        let now = v["now"].as_u64().unwrap();
        let beacon: Event = serde_json::from_value(v["beacon"].clone()).unwrap();
        let content = Beacon::from_event(&beacon, now).unwrap().content.clone();
        Fixture {
            now,
            a: v["manifest_a"].as_str().unwrap().to_owned(),
            seeder,
            beacon,
            content,
        }
    }

    fn book(f: &Fixture) -> Book {
        let mut b = Book::new(f.now * 1000);
        b.serve(&f.a, f.beacon.clone(), f.content.clone(), f.now * 1000);
        b
    }

    fn ask(key: u8, f: &Fixture, at: u64) -> Event {
        lookup::ask(&[key; 32], &f.a, at).unwrap()
    }

    /// A beacon for another video of the same creator.
    fn other_video(f: &Fixture, i: usize) -> (String, Event, BeaconContent) {
        let (creator, addr) = parse_a_tag(&f.a).unwrap();
        let video = VideoAddr::new(addr.namespace().clone(), &format!("clip-{i:03}")).unwrap();
        let a = format!("38504:{creator}:{video}");
        let content = BeaconContent {
            video,
            ..f.content.clone()
        };
        let tags = beacon::tags(&a, f.now, 60).unwrap();
        let ev = Event::sign(&f.seeder, f.now, KIND_BEACON, tags, content.to_content()).unwrap();
        (a, ev, content)
    }

    #[test]
    fn an_ask_gets_the_newest_beacon_addressed_to_its_signer() {
        let f = fixture();
        let mut b = book(&f);
        let q = ask(1, &f, f.now);
        let tell = b.offer(&q, "r1", &f.seeder, f.now * 1000).unwrap();
        let Parsed::Tell(told) = lookup::read(&tell, f.now).unwrap() else {
            panic!("a tell")
        };
        assert_eq!(told.asker, q.pubkey);
        assert_eq!(told.event, f.beacon, "the periodic beacon, as signed");
    }

    #[test]
    fn nothing_is_answered_for_another_video_or_a_bad_event() {
        let f = fixture();
        let mut b = book(&f);
        let (other, ..) = other_video(&f, 1);
        let q = lookup::ask(&[1; 32], &other, f.now).unwrap();
        assert!(b.offer(&q, "r1", &f.seeder, f.now * 1000).is_none());
        let told = lookup::tell(&f.seeder, &f.beacon, &"ab".repeat(32), f.now).unwrap();
        assert!(
            b.offer(&told, "r1", &f.seeder, f.now * 1000).is_none(),
            "a tell is not an ask"
        );
        b.forget(&f.a);
        let q = ask(2, &f, f.now);
        assert!(b.offer(&q, "r1", &f.seeder, f.now * 1000).is_none());
    }

    /// A forged ask costs a signature check on its relay, and no budget at all.
    #[test]
    fn a_forged_ask_charges_nothing() {
        let f = fixture();
        let mut b = book(&f);
        let mut forged = ask(1, &f, f.now);
        forged.sig = "00".repeat(64);
        for _ in 0..VERIFY_PER_SEC {
            assert!(b.offer(&forged, "r1", &f.seeder, f.now * 1000).is_none());
        }
        // That relay has used this second's checks; another has not, and no budget moved.
        let q = ask(1, &f, f.now);
        assert!(b.offer(&q, "r1", &f.seeder, f.now * 1000).is_none());
        for i in 0..VIDEO_BURST {
            let q = ask(u8::try_from(i).unwrap() + 1, &f, f.now);
            assert!(b.offer(&q, "r2", &f.seeder, f.now * 1000).is_some(), "{i}");
        }
    }

    #[test]
    fn an_asker_gets_two_tells_per_video_per_ten_seconds() {
        let f = fixture();
        let mut b = book(&f);
        let t = f.now * 1000;
        assert!(b.offer(&ask(1, &f, f.now), "r", &f.seeder, t).is_some());
        assert!(b.offer(&ask(1, &f, f.now - 1), "r", &f.seeder, t).is_some());
        assert!(b.offer(&ask(1, &f, f.now - 2), "r", &f.seeder, t).is_none());
        let later = f.now + ASKER_WINDOW_SECS;
        let q = ask(1, &f, later);
        assert!(b.offer(&q, "r", &f.seeder, later * 1000).is_some());
    }

    #[test]
    fn a_video_answers_a_burst_of_eight_then_one_a_second() {
        let f = fixture();
        let mut b = book(&f);
        let t = f.now * 1000;
        for i in 1..=VIDEO_BURST {
            let q = ask(u8::try_from(i).unwrap(), &f, f.now);
            assert!(b.offer(&q, "r", &f.seeder, t).is_some(), "{i}");
        }
        assert!(b.offer(&ask(20, &f, f.now), "r", &f.seeder, t).is_none());
        let q = ask(21, &f, f.now);
        assert!(b.offer(&q, "r", &f.seeder, t + 1000).is_some(), "refilled");
        assert!(
            b.offer(&ask(22, &f, f.now), "r", &f.seeder, t + 1000)
                .is_none()
        );
    }

    #[test]
    fn a_seeder_answers_a_burst_of_thirty_two_then_four_a_second() {
        let f = fixture();
        let t = f.now * 1000;
        let mut b = Book::new(t);
        let videos: Vec<_> = (0..5).map(|i| other_video(&f, i)).collect();
        for (a, ev, content) in &videos {
            b.serve(a, ev.clone(), content.clone(), t);
        }
        let mut key = 0u8;
        let mut asked = |a: &str| {
            key += 1;
            lookup::ask(&[key; 32], a, f.now).unwrap()
        };
        let mut told = 0;
        for (a, ..) in &videos {
            for _ in 0..VIDEO_BURST {
                let relay = format!("r{told}");
                told += u64::from(b.offer(&asked(a), &relay, &f.seeder, t).is_some());
            }
        }
        assert_eq!(told, OVERALL_BURST);
        let (a, ..) = &videos[4];
        assert!(
            b.offer(&asked(a), "x", &f.seeder, t + 250).is_some(),
            "a quarter of a second buys one"
        );
    }

    /// One tell, signed once and charged once, for the relays an ask arrives on within 10 s.
    #[test]
    fn an_ask_on_another_relay_gets_the_same_tell_at_no_charge() {
        let f = fixture();
        let mut b = book(&f);
        let t = f.now * 1000;
        let q = ask(1, &f, f.now);
        let tell = b.offer(&q, "r1", &f.seeder, t).unwrap();
        assert!(b.offer(&q, "r1", &f.seeder, t).is_none(), "the same relay");
        assert_eq!(b.offer(&q, "r2", &f.seeder, t + 9000), Some(tell));
        assert!(
            b.offer(&q, "r3", &f.seeder, t + 10_000).is_none(),
            "past 10 s"
        );
        for i in 2..=VIDEO_BURST {
            let q = ask(u8::try_from(i).unwrap(), &f, f.now);
            assert!(b.offer(&q, "r1", &f.seeder, t).is_some(), "{i}: uncharged");
        }
    }

    /// NFX-17 §3: only a beacon with more than 40 s to live is embedded, so that a copy of the
    /// tell sent 10 s later still leaves with more than 30.
    #[test]
    fn a_beacon_without_more_than_forty_seconds_left_is_replaced() {
        assert_eq!(MIN_BEACON_LIFE, 40);
        let f = fixture();
        let mut b = book(&f);
        let held = Beacon::from_event(&f.beacon, f.now).unwrap().expiration;
        let mut told = |key: u8, at: u64| {
            let tell = b.offer(&ask(key, &f, at), "r", &f.seeder, at * 1000);
            let Parsed::Tell(told) = lookup::read(&tell.unwrap(), at).unwrap() else {
                panic!("a tell");
            };
            told
        };
        // 41 s left: the newest beacon, as signed.
        assert_eq!(told(1, held - 41).event, f.beacon);
        // 40 s left: a new one.
        let late = held - 40;
        let fresh = told(2, late);
        assert_ne!(fresh.event.id, f.beacon.id);
        assert_eq!(fresh.beacon.created_at, late);
        assert_eq!(fresh.expiration, late + BEACON_TTL);
    }

    /// A video that stops being served stops being answered, on every relay.
    #[test]
    fn a_forgotten_video_is_not_answered_from_the_cache_on_another_relay() {
        let f = fixture();
        let mut b = book(&f);
        let t = f.now * 1000;
        let q = ask(1, &f, f.now);
        assert!(b.offer(&q, "r1", &f.seeder, t).is_some());
        b.forget(&f.a);
        assert!(
            b.offer(&q, "r2", &f.seeder, t + 1000).is_none(),
            "the same ask on a second relay, after the video was forgotten"
        );
    }

    #[test]
    fn a_beacon_for_another_video_is_not_held() {
        let f = fixture();
        let mut b = Book::new(f.now * 1000);
        let (other, ev, content) = other_video(&f, 1);
        b.serve(&f.a, ev, content, f.now * 1000);
        assert!(b.wanted().is_empty(), "{other} was not asked for");
    }

    /// A relay that closed one subscription is left alone for a while. What changes meanwhile
    /// must not cost it the others: it keeps the old one until it is sent the new one.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_relay_left_alone_keeps_what_it_has_until_it_gets_the_new_one() {
        let relay = ns::LocalRelay::builder().build();
        relay.run().await.unwrap();
        let client = ns::Client::default();
        let added = relay.url().await.to_string();
        client.add_relay(added.as_str()).await.unwrap();
        client.connect().and_wait(Duration::from_secs(10)).await;
        let (url, at) = client.relays().await.into_iter().next().unwrap();
        assert!(at.status().is_connected());
        let wanted = |one: &[&str]| {
            let list = |of: &[&str]| of.iter().map(ToString::to_string).collect::<Vec<_>>();
            BTreeMap::from([
                ("nfx:mainnet:1".to_owned(), list(one)),
                ("nfx:testnet:1".to_owned(), list(&["c"])),
            ])
        };
        let mut subs = Subscriptions::default();
        subs.keep(&client, &wanted(&["a"])).await;
        let [first, other] = [0, 1].map(|i| subs.held[i].0.clone());
        assert!(at.subscription(&first).await.is_some());

        subs.closed(&client, url, &other).await;
        subs.keep(&client, &wanted(&["a", "b"])).await;
        let second = subs.held[0].0.clone();
        assert_ne!(second, first);
        assert!(
            at.subscription(&first).await.is_some(),
            "it still asks for a"
        );
        assert!(at.subscription(&second).await.is_none(), "left alone");

        subs.closed.clear();
        subs.keep(&client, &wanted(&["a", "b"])).await;
        for id in [&second, &other] {
            assert!(at.subscription(id).await.is_some());
        }
        assert!(at.subscription(&first).await.is_none(), "replaced now");
        assert!(subs.replaced.is_empty());
        client.shutdown().await;
    }
}
