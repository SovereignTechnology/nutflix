//! Manifests (NFX-02), beacons (NFX-03) and STUN service announcements (NFX-10 §1) over
//! Nostr relays, through nostr-sdk, and the inputs of seeder ratings (NFX-16) from general
//! relays.
//!
//! Signing is nostr-sdk's: any async signer, a local key today and NIP-46 later. Every
//! event is parsed back through `nfx-proto` before it is sent, so nothing leaves that a
//! reader would reject. Relays are untrusted: everything a relay returns is re-verified
//! by `nfx-proto` and re-checked against the request, because a relay can ignore a filter.

use std::collections::{BTreeMap, BTreeSet};
use std::pin::Pin;
use std::time::Duration;

use n0_future::{Stream, StreamExt};
use nfx_proto::beacon::{Beacon, BeaconContent};
use nfx_proto::deletion::Deletion;
use nfx_proto::event::Event;
use nfx_proto::manifest::Manifest;
use nfx_proto::namespace::{Namespace, VideoAddr};
use nfx_proto::rating::{Admitted, KIND_FOLLOWS, KIND_MUTES, MAX_AGE, listed_pubkeys};
use nfx_proto::{KIND_BEACON, KIND_MANIFEST, KIND_RATING, Verified};
use nostr_sdk::prelude as ns;
use nostr_sdk::prelude::{AsyncGetPublicKey, AsyncSignEvent, FinalizeEventAsync as _};

use crate::relay_class::RelayClasses;
use crate::{NodeError, Result, unix_now};

/// Beacon lifetime used by [`Relays::announce`]; republish every `BEACON_TTL / 2` (NFX-03 §3).
pub const BEACON_TTL: u64 = 60;

/// Most (seeder, manifest) entries a [`BeaconWatch`] holds. Keys are free to mint, so a
/// flood of valid beacons must not grow the table without bound: past the cap, the entry
/// closest to expiry is evicted.
pub const MAX_LIVE_BEACONS: usize = 4096;

/// How often a [`BeaconWatch`] sends its subscription to the relays that lack it or closed it,
/// and how long one that closed a lookup's ([`crate::lookup`]) goes without.
pub const RESUBSCRIBE_EVERY: Duration = Duration::from_secs(5);

/// Most rating events [`Relays::rating_inputs`] keeps. A relay can answer with any number
/// and keys are free to mint, but only admitted authors' ratings are kept, and this bounds
/// even those.
pub const MAX_RATING_EVENTS: usize = 20_000;

/// Admitted authors per kind-7368 request; relays cap a filter's size.
const RATING_AUTHORS_PER_REQ: usize = 256;

/// Most follow and mute lists kept from one answer: an honest relay holds one of each.
const MAX_LISTS: usize = 64;

/// Addresses per deletion request of [`Relays::manifests_at_most`]; relays cap a filter's size.
pub const DELETION_ADDRS_PER_REQ: usize = 100;

/// Least time [`Relays::manifests_at_most`] gives a deletion request.
const DELETION_WAIT_MIN: Duration = Duration::from_secs(1);

/// What NFX-16 §4 scores: who is admitted, and the ratings fetched from them, unscored
/// (`nfx_proto::rating::score` decides which count).
#[derive(Debug, Clone, Default)]
pub struct RatingInputs {
    pub admitted: Admitted,
    pub events: Vec<Event>,
}

/// Sign an event with a nostr-sdk signer and return it in `nfx-proto` form.
async fn sign<S>(
    signer: &S,
    kind: u16,
    tags: Vec<Vec<String>>,
    content: String,
    created_at: u64,
) -> Result<Event>
where
    S: AsyncGetPublicKey + AsyncSignEvent,
{
    let tags = tags
        .into_iter()
        .map(ns::Tag::parse)
        .collect::<core::result::Result<Vec<_>, _>>()
        .map_err(NodeError::relay)?;
    let event = ns::EventBuilder::new(ns::Kind::from(kind), content)
        .tags(tags)
        .custom_created_at(ns::Timestamp::from(created_at))
        .finalize_async(signer)
        .await
        .map_err(NodeError::relay)?;
    from_nostr(&event)
}

pub(crate) fn from_nostr(event: &ns::Event) -> Result<Event> {
    let json = event.try_as_json().map_err(NodeError::relay)?;
    serde_json::from_str(&json).map_err(NodeError::relay)
}

pub(crate) fn to_nostr(event: &Event) -> Result<ns::Event> {
    let json = serde_json::to_string(event).map_err(NodeError::relay)?;
    ns::Event::from_json(json).map_err(NodeError::relay)
}

/// Sign `manifest` as a kind-38504 event. `manifest.author` and `manifest.created_at`
/// are ignored: they come from the signer and `created_at`. Returns the event and the
/// manifest as a reader will parse it.
pub async fn sign_manifest<S>(
    signer: &S,
    manifest: &Manifest,
    created_at: u64,
) -> Result<(Event, Verified<Manifest>)>
where
    S: AsyncGetPublicKey + AsyncSignEvent,
{
    let event = sign(
        signer,
        KIND_MANIFEST,
        manifest.tags(),
        manifest.description.clone(),
        created_at,
    )
    .await?;
    let parsed = Manifest::from_event(&event)?;
    let expected = Manifest {
        author: parsed.author.clone(),
        created_at,
        ..manifest.clone()
    };
    if *parsed != expected {
        return Err(NodeError::Relay(
            "signed manifest does not parse back to itself".into(),
        ));
    }
    Ok((event, parsed))
}

/// Sign a kind-20464 beacon serving `manifest_a` (a [`Manifest::a_tag`]).
pub async fn sign_beacon<S>(
    signer: &S,
    manifest_a: &str,
    content: &BeaconContent,
    created_at: u64,
    ttl: u64,
) -> Result<Event>
where
    S: AsyncGetPublicKey + AsyncSignEvent,
{
    let tags = nfx_proto::beacon::tags(manifest_a, created_at, ttl)?;
    let event = sign(signer, KIND_BEACON, tags, content.to_content(), created_at).await?;
    Beacon::from_event(&event, created_at)?;
    Ok(event)
}

/// Sign a kind-33478 STUN service announcement (NFX-10 §1): the STUN server at `addr`
/// (global unicast `ip:port`, canonical form) serves `networks`, for `ttl` seconds (at most
/// 24 h). Checked as a reader checks it before it is returned.
pub async fn sign_stun_announcement<S>(
    signer: &S,
    addr: &str,
    networks: &[Namespace],
    created_at: u64,
    ttl: u64,
) -> Result<Event>
where
    S: AsyncGetPublicKey + AsyncSignEvent,
{
    let tags = nfx_proto::stun::tags(addr, networks, created_at, ttl)?;
    let event = sign(
        signer,
        nfx_proto::KIND_STUN_ANNOUNCEMENT,
        tags,
        String::new(),
        created_at,
    )
    .await?;
    nfx_proto::stun::StunAnnouncement::from_event(&event, created_at)?;
    Ok(event)
}

/// Sign a NIP-09 deletion of `manifest_a_tags` (each a [`Manifest::a_tag`] of the
/// signer's own) and check it is a valid NFX deletion (NFX-02 §6).
pub async fn sign_deletion<S>(
    signer: &S,
    manifest_a_tags: &[String],
    created_at: u64,
) -> Result<Event>
where
    S: AsyncGetPublicKey + AsyncSignEvent,
{
    let event = sign(
        signer,
        nfx_proto::KIND_DELETION,
        nfx_proto::deletion::tags(manifest_a_tags),
        String::new(),
        created_at,
    )
    .await?;
    Deletion::from_event(&event)?;
    Ok(event)
}

/// Which manifests to fetch. Empty `authors` or `videos` means "any".
#[derive(Debug, Clone)]
pub struct ManifestQuery {
    pub namespace: Namespace,
    pub authors: Vec<String>,
    pub videos: Vec<VideoAddr>,
}

/// What [`Relays::manifests_at_most`] read.
#[derive(Debug, Clone, Default)]
pub struct ManifestsRead {
    /// The current revision of each manifest read that no deletion read withdrew.
    pub manifests: Vec<Verified<Manifest>>,
    /// The read of manifests stopped at its cap, or a relay sent as many of the creator's
    /// events as it was asked for, whether they passed NFX-02 or not: the relays may hold more
    /// of them than were read, and the current revision of a video may be among those left
    /// unread.
    pub incomplete: bool,
}

impl ManifestQuery {
    fn admits(&self, m: &Manifest) -> bool {
        m.addr.namespace() == &self.namespace
            && (self.authors.is_empty() || self.authors.contains(&m.author))
            && (self.videos.is_empty() || self.videos.contains(&m.addr))
    }
}

/// A set of Nostr relays. Each connection is classed by the address it reached
/// ([`crate::relay_class`]), so a caller can tell a relay on this host's own networks from
/// any other.
pub struct Relays {
    client: ns::Client,
    classes: RelayClasses,
}

impl Relays {
    /// Add `urls` and connect, waiting at most `timeout` for the connections.
    pub async fn connect(urls: &[String], timeout: Duration) -> Result<Self> {
        Self::connect_with(urls, timeout, RelayClasses::default()).await
    }

    /// As [`Relays::connect`], counting the connections in `classes`.
    pub async fn connect_with(
        urls: &[String],
        timeout: Duration,
        classes: RelayClasses,
    ) -> Result<Self> {
        let client = ns::Client::builder()
            .websocket_transport(classes.transport())
            .build();
        for url in urls {
            client
                .add_relay(url.as_str())
                .await
                .map_err(NodeError::relay)?;
        }
        client.connect().and_wait(timeout).await;
        Ok(Self { client, classes })
    }

    /// Each relay's class, from the address its connection reached.
    #[must_use]
    pub fn classes(&self) -> &RelayClasses {
        &self.classes
    }

    /// How many relays are connected now.
    pub async fn connected(&self) -> usize {
        self.client
            .relays()
            .await
            .values()
            .filter(|r| r.status().is_connected())
            .count()
    }

    /// An error when no relay is connected: an empty answer must mean "none found", never
    /// "nobody was asked".
    async fn require_connected(&self) -> Result<()> {
        if self.connected().await == 0 {
            return Err(NodeError::Relay("no relay is connected".into()));
        }
        Ok(())
    }

    /// Send a signed event. Succeeds when at least one relay accepted it; returns how many did.
    pub async fn publish(&self, event: &Event) -> Result<usize> {
        let out = self
            .client
            .send_event(&to_nostr(event)?)
            .await
            .map_err(NodeError::relay)?;
        if out.success.is_empty() {
            return Err(NodeError::Relay(format!(
                "no relay accepted event {} ({} refused)",
                event.id,
                out.failed.len()
            )));
        }
        Ok(out.success.len())
    }

    /// These relays' URLs, as [`Relays::publish_to`] takes them.
    pub async fn urls(&self) -> Vec<String> {
        self.client
            .relays()
            .await
            .keys()
            .map(ToString::to_string)
            .collect()
    }

    /// Send a signed event to `urls` only, each one of [`Relays::urls`]. Each relay's answer,
    /// by URL: `Ok` when it accepted the event, else why not (its `OK` message, say
    /// `rate-limited: …`, or why it was not reached).
    pub async fn publish_to(
        &self,
        event: &Event,
        urls: &[String],
    ) -> Result<BTreeMap<String, core::result::Result<(), String>>> {
        if urls.is_empty() {
            return Ok(BTreeMap::new());
        }
        let out = self
            .client
            .send_event(&to_nostr(event)?)
            .to(urls.iter().map(String::as_str))
            .await
            .map_err(NodeError::relay)?;
        let mut answers: BTreeMap<String, core::result::Result<(), String>> = out
            .failed
            .into_iter()
            .map(|(url, why)| (url.to_string(), Err(why)))
            .collect();
        answers.extend(out.success.into_keys().map(|url| (url.to_string(), Ok(()))));
        Ok(answers)
    }

    /// Send `event`, which names this node's private addresses, to those of `urls` that are on
    /// this host's own networks now ([`RelayClasses::class`]). It is marked private-only first,
    /// so no connection to a public address carries it even if one of them reconnects there
    /// before it leaves. Answers as [`Relays::publish_to`]; a URL that is public now is
    /// answered with an error and sent nothing.
    pub async fn publish_private(
        &self,
        event: &Event,
        urls: &[String],
    ) -> Result<BTreeMap<String, core::result::Result<(), String>>> {
        self.classes.mark_private_only(&event.id);
        let split = self.classes.partition(urls.iter().cloned());
        let mut answers = self.publish_to(event, &split.private).await?;
        for url in split.public {
            answers.insert(
                url,
                Err("not sent: the relay is not reached at a private address now".into()),
            );
        }
        Ok(answers)
    }

    /// Sign and publish a beacon for `manifest` now, with [`BEACON_TTL`].
    pub async fn announce<S>(
        &self,
        signer: &S,
        manifest: &Manifest,
        content: &BeaconContent,
    ) -> Result<usize>
    where
        S: AsyncGetPublicKey + AsyncSignEvent,
    {
        let event = sign_beacon(signer, &manifest.a_tag(), content, unix_now(), BEACON_TTL).await?;
        self.publish(&event).await
    }

    /// The current revision of every manifest matching `query` (NIP-01 addressable
    /// events: the highest `created_at` per author and `d`, ties to the lowest id).
    /// Events that fail NFX-02 or fall outside the query are dropped, whichever relay sent
    /// them.
    pub async fn manifests(
        &self,
        query: &ManifestQuery,
        timeout: Duration,
    ) -> Result<Vec<Verified<Manifest>>> {
        self.require_connected().await?;
        let horizon = unix_now().saturating_add(nfx_proto::MAX_CLOCK_SKEW);
        let events = self
            .client
            .fetch_events(manifest_filter(query)?)
            .timeout(timeout)
            .await
            .map_err(NodeError::relay)?;
        let parsed = events.iter().filter_map(|e| from_nostr(e).ok());
        let current = newest_admitted(parsed, query, horizon);
        if current.is_empty() {
            return Ok(current);
        }
        // NFX-02 §6: a deletion by the author, at least as new as the revision, withdraws it.
        let named: Vec<&Manifest> = current.iter().map(|m| &**m).collect();
        let deletions = self.deletions(&named, timeout).await?;
        Ok(current
            .into_iter()
            .filter(|m| !deletions.iter().any(|d| d.deletes(m)))
            .collect())
    }

    /// [`Relays::manifests`], read through the bounded reader ([`Relays::matching`]), for a
    /// query whose answer has no bound of its own: every video of one creator (`authors`
    /// alone). At most `cap` manifest events that pass NFX-02 and the query are taken, whatever
    /// a relay sends, so at most `cap` revisions come back; one more is read, to know whether
    /// there is more. A revision no newer than one read before at its address is not counted,
    /// so a relay that keeps every revision of a video does not use up the read with them.
    /// Every event read is ranked, that extra one too, before the read is cut to `cap`: a
    /// newer revision it brings of an address read before replaces the older one, so a
    /// revision the read knows to be superseded never comes back, and an address only it
    /// names is left out. Each relay is asked for one more than `cap` (a NIP-01 `limit`), and
    /// its limit counts every event of the query it sends, one that fails NFX-02 or an older
    /// revision too. When the read stops at `cap`, or a relay sent that many
    /// of the query's events signed by their authors (it may hold more it did not send), the
    /// answer says so ([`ManifestsRead::incomplete`]). Then the deletions of what was read,
    /// asked for [`DELETION_ADDRS_PER_REQ`] addresses at a time: a deletion is read only when
    /// it withdraws an address of its request that none read before did, so at most one is
    /// read per address, and a relay that sends many deletions of one address never leaves
    /// another's unread. That check never stops at a cap before every address is settled. The
    /// whole call takes about `timeout` at most, and a second more for each deletion request
    /// past the first that `timeout` left no time for.
    pub async fn manifests_at_most(
        &self,
        query: &ManifestQuery,
        timeout: Duration,
        cap: usize,
    ) -> Result<ManifestsRead> {
        self.require_connected().await?;
        let deadline = tokio::time::Instant::now() + timeout;
        let horizon = unix_now().saturating_add(nfx_proto::MAX_CLOCK_SKEW);
        // One more than `cap` is asked for and read: whether there is more is then known.
        let over = cap.saturating_add(1);
        let filter = manifest_filter(query)?.limit(over);
        // The newest revision read at each address, ranked as `newest_admitted` ranks them.
        let mut read: BTreeMap<String, (u64, String)> = BTreeMap::new();
        // Every event of the query's kind and authors a relay sent, signed by its author, up to
        // `over`: what a relay's `limit` counts. One that fails NFX-02, or an older revision,
        // counts there too, so what is kept cannot tell whether a relay stopped at its limit.
        let mut sent: BTreeSet<String> = BTreeSet::new();
        let asked = |e: &Event| {
            e.kind == KIND_MANIFEST
                && (query.authors.is_empty() || query.authors.contains(&e.pubkey))
        };
        let events = self
            .matching(filter, timeout, over, |e| {
                let m = Manifest::from_event(e);
                if sent.len() < over && asked(e) && (m.is_ok() || e.verify().is_ok()) {
                    sent.insert(e.id.clone());
                }
                let Ok(m) = m else {
                    return false;
                };
                if !query.admits(&m) || m.created_at > horizon {
                    return false;
                }
                let a = m.a_tag();
                let newer = read.get(&a).is_none_or(|(at, id)| {
                    (m.created_at, std::cmp::Reverse(&e.id)) > (*at, std::cmp::Reverse(id))
                });
                if newer {
                    read.insert(a, (m.created_at, e.id.clone()));
                }
                newer
            })
            .await?;
        // A relay that sent as many as it was asked for may hold more it did not send.
        let incomplete = events.len() > cap || sent.len() >= over;
        // The addresses of the first `cap` events: those the answer may hold. The one past
        // the cap is ranked all the same, so that a newer revision it brings of one of them
        // replaces the older one: what was read before it is never returned as current.
        let within: BTreeSet<String> = events
            .iter()
            .take(cap)
            .filter_map(|e| Manifest::from_event(e).ok())
            .map(|m| m.a_tag())
            .collect();
        let current: Vec<Verified<Manifest>> = newest_admitted(events, query, horizon)
            .into_iter()
            .filter(|m| within.contains(&m.a_tag()))
            .collect();
        let mut manifests = Vec::with_capacity(current.len());
        for chunk in current.chunks(DELETION_ADDRS_PER_REQ) {
            let named: Vec<&Manifest> = chunk.iter().map(|m| &**m).collect();
            // Each request waits a moment at least: one left no time would take every
            // revision for one no deletion withdrew.
            let left = deadline
                .saturating_duration_since(tokio::time::Instant::now())
                .max(DELETION_WAIT_MIN);
            let filter = deletion_filter(&named)?;
            // Whether each address is still unwithdrawn. Every deletion read withdraws one more,
            // so the read stops at `named.len()` only once none is left.
            let mut open = vec![true; named.len()];
            self.matching(filter, left, named.len(), |e| {
                let Ok(d) = Deletion::from_event(e) else {
                    return false;
                };
                let mut withdrew = false;
                for (open, m) in open.iter_mut().zip(&named) {
                    if *open && d.deletes(m) {
                        *open = false;
                        withdrew = true;
                    }
                }
                withdrew
            })
            .await?;
            manifests.extend(
                chunk
                    .iter()
                    .zip(&open)
                    .filter(|(_, open)| **open)
                    .map(|(m, _)| m.clone()),
            );
        }
        Ok(ManifestsRead {
            manifests,
            incomplete,
        })
    }

    /// When `manifest` was withdrawn by a valid deletion from its author: the `created_at` of
    /// the latest that withdraws it, or `None` when none does. That deletion withdraws every
    /// revision at the address up to its own `created_at` (NFX-02 §6), so a caller that holds a
    /// later revision too withdraws that one as well when the deletion covers it. Only an actual
    /// deletion counts: a relay that no longer holds the manifest (a restart) is not a deletion.
    pub async fn deleted(&self, manifest: &Manifest, timeout: Duration) -> Result<Option<u64>> {
        self.require_connected().await?;
        let deletions = self.deletions(&[manifest], timeout).await?;
        Ok(deletions
            .iter()
            .filter(|d| d.deletes(manifest))
            .map(|d| d.created_at)
            .max())
    }

    /// The `created_at` of the latest valid deletion from `manifest`'s author that names its
    /// address, whichever revisions it withdraws, or `None` when there is none. It withdraws
    /// every revision at the address up to its own `created_at` (NFX-02 §6): one older than
    /// `manifest` withdraws only the revisions before it, which a node may still serve, and
    /// never `manifest` itself ([`Relays::deleted`] counts only one that withdraws `manifest`).
    /// Only an actual deletion counts.
    pub async fn latest_deletion(
        &self,
        manifest: &Manifest,
        timeout: Duration,
    ) -> Result<Option<u64>> {
        self.require_connected().await?;
        let deletions = self.deletions(&[manifest], timeout).await?;
        Ok(deletions
            .iter()
            .filter(|d| d.author == manifest.author && d.addresses.contains(&manifest.addr))
            .map(|d| d.created_at)
            .max())
    }

    /// Valid NFX deletions by the authors of `manifests`, naming their addresses.
    async fn deletions(&self, manifests: &[&Manifest], timeout: Duration) -> Result<Vec<Deletion>> {
        let events = self
            .client
            .fetch_events(deletion_filter(manifests)?)
            .timeout(timeout)
            .await
            .map_err(NodeError::relay)?;
        Ok(events
            .iter()
            .filter_map(|e| from_nostr(e).ok())
            .filter_map(|e| Deletion::from_event(&e).ok())
            .collect())
    }

    /// Subscribe to beacons for the manifests addressed by `manifest_a_tags` on `namespace`
    /// (NFX-03 §5). An error while no relay is connected.
    pub async fn watch_beacons(
        &self,
        namespace: &Namespace,
        manifest_a_tags: &[String],
    ) -> Result<BeaconWatch> {
        let watch = self.follow_beacons(namespace, manifest_a_tags)?;
        self.require_connected().await?;
        self.client
            .subscribe(watch.filter.clone())
            .with_id(watch.sub.clone())
            .await
            .map_err(NodeError::relay)?;
        Ok(watch)
    }

    /// [`Relays::watch_beacons`], also while no relay is connected: [`BeaconWatch::next`]
    /// subscribes on each once it is. For a watch that lasts as long as its node, which may
    /// start in the middle of an outage.
    pub fn follow_beacons(
        &self,
        namespace: &Namespace,
        manifest_a_tags: &[String],
    ) -> Result<BeaconWatch> {
        // An empty `#a` list is read as "match nothing" by some relays and "no constraint"
        // by others; refuse it rather than depend on which.
        if manifest_a_tags.is_empty() {
            return Err(NodeError::Relay("no manifests to watch".into()));
        }
        for a in manifest_a_tags {
            let (_, addr) = nfx_proto::beacon::parse_a_tag(a)?;
            if addr.namespace() != namespace {
                return Err(NodeError::Relay(format!("{a} is not on {namespace}")));
            }
        }
        let filter = ns::Filter::new()
            .kind(ns::Kind::from(KIND_BEACON))
            .custom_tag(n_tag(), namespace.to_string())
            .custom_tags(
                ns::SingleLetterTag::LOWERCASE_A,
                manifest_a_tags.iter().cloned(),
            );
        let mut check = tokio::time::interval(RESUBSCRIBE_EVERY);
        check.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        Ok(BeaconWatch {
            client: self.client.clone(),
            filter,
            check,
            closed: BTreeSet::new(),
            notifications: self.client.notifications(),
            sub: ns::SubscriptionId::generate(),
            wanted: manifest_a_tags.iter().cloned().collect(),
            live: BTreeMap::new(),
            rejected: 0,
        })
    }

    pub async fn shutdown(&self) {
        self.client.shutdown().await;
    }
}

impl Relays {
    /// The distinct events matching `filter` that also pass `keep`, at most `cap`, read as
    /// they arrive until every relay has sent EOSE or `timeout` passes. A relay can ignore
    /// the filter and send any number of events signed by fresh keys: those are dropped as
    /// they come and never counted, so they cost time, not memory, and cannot crowd out
    /// what was asked for. (`fetch_events` would buffer them all, and fail past its cap.)
    async fn matching(
        &self,
        filter: ns::Filter,
        timeout: Duration,
        cap: usize,
        mut keep: impl FnMut(&Event) -> bool,
    ) -> Result<Vec<Event>> {
        let mut stream = self
            .client
            .stream_events(filter)
            .timeout(timeout)
            .await
            .map_err(NodeError::relay)?;
        let mut seen = BTreeSet::new();
        let mut out = Vec::new();
        while out.len() < cap {
            let Some((_, received)) = stream.next().await else {
                break;
            };
            let Ok(event) = received else {
                continue;
            };
            let Ok(event) = from_nostr(&event) else {
                continue;
            };
            if keep(&event) && seen.insert(event.id.clone()) {
                out.push(event);
            }
        }
        Ok(out)
    }

    /// NFX-16 §2 and §4, for the user whose key is `root` (64 lowercase hex):
    /// 1. its follow list (kind 3) and mute list (kind 10000), each the newest valid one by
    ///    `root` (NIP-01: the highest `created_at`, ties to the lowest id), none dated past
    ///    the clock-skew window;
    /// 2. the admitted authors: `root`, its follows and `trusted`, less its mutes;
    /// 3. their kind-7368 events for `namespace` from the last 30 days, at most
    ///    [`MAX_RATING_EVENTS`], each by an admitted author.
    ///
    /// No `#p` filter: the relays learn whose ratings are read, never which seeder is
    /// wanted. A relay is untrusted; [`nfx_proto::rating::score`] re-verifies every event.
    pub async fn rating_inputs(
        &self,
        root: &str,
        trusted: &[String],
        namespace: &str,
        now: u64,
        timeout: Duration,
    ) -> Result<RatingInputs> {
        self.require_connected().await?;
        let root_key = ns::PublicKey::from_hex(root).map_err(NodeError::relay)?;
        let horizon = now.saturating_add(nfx_proto::MAX_CLOCK_SKEW);
        let lists = self
            .matching(
                ns::Filter::new()
                    .kinds([ns::Kind::from(KIND_FOLLOWS), ns::Kind::from(KIND_MUTES)])
                    .author(root_key)
                    .limit(MAX_LISTS),
                timeout,
                MAX_LISTS,
                |e| e.pubkey == root && (e.kind == KIND_FOLLOWS || e.kind == KIND_MUTES),
            )
            .await?;
        // kind -> (created_at, id, pubkeys); only lists that verify are ranked, so a forged
        // "newer" list cannot hide the real one.
        let mut newest: BTreeMap<u16, (u64, String, Vec<String>)> = BTreeMap::new();
        for event in lists {
            if event.created_at > horizon {
                continue;
            }
            let Ok(pubkeys) = listed_pubkeys(&event, event.kind, root) else {
                continue;
            };
            let replace = newest.get(&event.kind).is_none_or(|(at, id, _)| {
                (event.created_at, std::cmp::Reverse(&event.id)) > (*at, std::cmp::Reverse(id))
            });
            if replace {
                newest.insert(event.kind, (event.created_at, event.id.clone(), pubkeys));
            }
        }
        let list = |kind| {
            newest
                .get(&kind)
                .map(|(_, _, p)| p.as_slice())
                .unwrap_or(&[])
        };
        let admitted = Admitted::new(
            root,
            list(KIND_FOLLOWS).iter().map(String::as_str),
            trusted.iter().map(String::as_str),
            list(KIND_MUTES).iter().map(String::as_str),
        );

        let authors: Vec<ns::PublicKey> = admitted
            .authors()
            .filter_map(|a| ns::PublicKey::from_hex(a).ok())
            .collect();
        let since = ns::Timestamp::from(now.saturating_sub(MAX_AGE));
        let mut events: Vec<Event> = Vec::new();
        for chunk in authors.chunks(RATING_AUTHORS_PER_REQ) {
            let room = MAX_RATING_EVENTS - events.len();
            if room == 0 {
                break;
            }
            let got = self
                .matching(
                    ns::Filter::new()
                        .kind(ns::Kind::from(KIND_RATING))
                        .authors(chunk.iter().copied())
                        .custom_tag(n_tag(), namespace)
                        .since(since)
                        .limit(room),
                    timeout,
                    room,
                    |e| e.kind == KIND_RATING && admitted.contains(&e.pubkey),
                )
                .await?;
            // Each author is in one chunk only, so no event repeats across chunks.
            events.extend(got);
        }
        Ok(RatingInputs { admitted, events })
    }
}

fn n_tag() -> ns::SingleLetterTag {
    ns::SingleLetterTag::LOWERCASE_N
}

/// The filter of the manifests `query` asks for.
fn manifest_filter(query: &ManifestQuery) -> Result<ns::Filter> {
    let mut filter = ns::Filter::new()
        .kind(ns::Kind::from(KIND_MANIFEST))
        .custom_tag(n_tag(), query.namespace.to_string());
    if !query.authors.is_empty() {
        let authors = query
            .authors
            .iter()
            .map(|a| ns::PublicKey::parse(a))
            .collect::<core::result::Result<Vec<_>, _>>()
            .map_err(NodeError::relay)?;
        filter = filter.authors(authors);
    }
    if !query.videos.is_empty() {
        filter = filter.identifiers(query.videos.iter().map(ToString::to_string));
    }
    Ok(filter)
}

/// The filter of the deletions by the authors of `manifests` that name their addresses.
fn deletion_filter(manifests: &[&Manifest]) -> Result<ns::Filter> {
    let authors = manifests
        .iter()
        .map(|m| ns::PublicKey::parse(&m.author))
        .collect::<core::result::Result<Vec<_>, _>>()
        .map_err(NodeError::relay)?;
    Ok(ns::Filter::new()
        .kind(ns::Kind::from(nfx_proto::KIND_DELETION))
        .authors(authors)
        .custom_tags(
            ns::SingleLetterTag::LOWERCASE_A,
            manifests.iter().map(|m| m.a_tag()),
        ))
}

/// The current revision of each manifest among `events` that passes NFX-02 and `query` (NIP-01
/// addressable events: the highest `created_at` per author and `d`, ties to the lowest id). A
/// revision dated beyond `horizon` (the clock-skew window) is ignored: it would outrank every
/// honest revision until real time caught up with it.
fn newest_admitted(
    events: impl IntoIterator<Item = Event>,
    query: &ManifestQuery,
    horizon: u64,
) -> Vec<Verified<Manifest>> {
    let mut newest: BTreeMap<(String, String), (u64, String, Verified<Manifest>)> = BTreeMap::new();
    for event in events {
        let Ok(m) = Manifest::from_event(&event) else {
            continue;
        };
        if !query.admits(&m) || m.created_at > horizon {
            continue;
        }
        let key = (m.author.clone(), m.addr.to_string());
        let replace = newest.get(&key).is_none_or(|(at, id, _)| {
            (m.created_at, std::cmp::Reverse(&event.id)) > (*at, std::cmp::Reverse(id))
        });
        if replace {
            newest.insert(key, (m.created_at, event.id, m));
        }
    }
    newest.into_values().map(|(_, _, m)| m).collect()
}

/// A live beacon table fed by one subscription (NFX-03 §5).
pub struct BeaconWatch {
    client: ns::Client,
    filter: ns::Filter,
    /// When [`BeaconWatch::cover`] is due.
    check: tokio::time::Interval,
    /// The relays that closed the subscription since the last one.
    closed: BTreeSet<ns::RelayUrl>,
    notifications: Pin<Box<dyn Stream<Item = ns::ClientNotification> + Send>>,
    sub: ns::SubscriptionId,
    wanted: BTreeSet<String>,
    /// Newest verified beacon per (seeder, manifest a-tag).
    live: LiveTable,
    /// Events that failed NFX-03 or named a manifest this watch did not ask for.
    pub rejected: u64,
}

impl BeaconWatch {
    /// The next beacon that verifies now and is newer than the one held for its seeder and
    /// manifest. Older duplicates (NFX-03 §2) are skipped silently; invalid or unrequested
    /// events are counted in [`BeaconWatch::rejected`]. `None` when the client shuts down.
    ///
    /// A relay that closes the subscription (a lagging reader, a restart) gets it again, and
    /// one that was not connected when the watch began gets it once it is, each at most once
    /// per [`RESUBSCRIBE_EVERY`]: a silent watch would stop a fetcher from learning seeders.
    ///
    /// Every copy a relay sends this subscription is read, as a relay message: nostr-sdk
    /// sends its `Event` notification only for the first copy of an event its client saw,
    /// under whichever subscription that copy came on, so a second watch of the same
    /// beacons on one client would miss each beacon an earlier subscription got first.
    /// nostr-sdk has checked its signature and the subscription's filter either way.
    pub async fn next(&mut self) -> Option<Verified<Beacon>> {
        loop {
            let notification = tokio::select! {
                notification = self.notifications.next() => notification?,
                _ = self.check.tick() => {
                    self.cover().await;
                    continue;
                }
            };
            let event = match notification {
                ns::ClientNotification::Message { relay_url, message } => match *message {
                    ns::RelayMessage::Event {
                        subscription_id,
                        event,
                    } if subscription_id.as_ref() == &self.sub => event.into_owned(),
                    ns::RelayMessage::Closed {
                        subscription_id, ..
                    } if subscription_id.as_ref() == &self.sub => {
                        self.closed.insert(relay_url);
                        continue;
                    }
                    _ => continue,
                },
                ns::ClientNotification::Shutdown => return None,
                _ => continue,
            };
            let beacon = from_nostr(&event)
                .ok()
                .and_then(|e| Beacon::from_event(&e, unix_now()).ok());
            let Some(beacon) = beacon else {
                self.rejected += 1;
                continue;
            };
            let a = format!(
                "{KIND_MANIFEST}:{}:{}",
                beacon.creator, beacon.content.video
            );
            if !self.wanted.contains(&a) {
                self.rejected += 1;
                continue;
            }
            let key = (beacon.seeder.clone(), a);
            if self
                .live
                .get(&key)
                .is_some_and(|held| held.created_at >= beacon.created_at)
            {
                continue;
            }
            insert_bounded(
                &mut self.live,
                key,
                beacon.clone(),
                |b| b.expiration,
                unix_now(),
                MAX_LIVE_BEACONS,
            );
            return Some(beacon);
        }
    }

    /// Subscribe on each connected relay that has not got the subscription, or closed it.
    /// nostr-sdk sends it again only to one that had it and comes back.
    async fn cover(&mut self) {
        for (url, relay) in self.client.relays().await {
            if !relay.status().is_connected() {
                continue;
            }
            if self.closed.contains(&url) {
                // nostr-sdk still holds one closed with `rate-limited:`, and refuses a second
                // under its id.
                let _ = relay.unsubscribe(&self.sub).await;
                self.closed.remove(&url);
            }
            if relay.subscription(&self.sub).await.is_none() {
                // Best effort: a relay that did not take it gets it at the next check.
                let _ = relay
                    .subscribe(vec![self.filter.clone()])
                    .with_id(self.sub.clone())
                    .await;
            }
        }
    }

    /// Beacons not yet expired at `now`, newest per seeder and manifest. Expired ones are
    /// dropped from the table.
    pub fn live(&mut self, now: u64) -> Vec<&Verified<Beacon>> {
        self.live.retain(|_, b| now < b.expiration);
        self.live.values().collect()
    }
}

impl Drop for BeaconWatch {
    /// The relays are told to stop sending what nobody reads any more: an open
    /// subscription takes a place in each relay's per-connection budget, and every copy it
    /// is sent is work for this client. Best effort, outside a runtime nothing is sent.
    fn drop(&mut self) {
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            let (client, sub) = (self.client.clone(), self.sub.clone());
            runtime.spawn(async move {
                let _ = client.unsubscribe(&sub).await;
            });
        }
    }
}

type LiveTable = BTreeMap<(String, String), Verified<Beacon>>;

/// Insert into a live table: drop what has expired at `now`, then, if a new key would
/// exceed `cap`, evict the entry closest to expiry.
fn insert_bounded<V>(
    live: &mut BTreeMap<(String, String), V>,
    key: (String, String),
    beacon: V,
    expiration: impl Fn(&V) -> u64,
    now: u64,
    cap: usize,
) {
    live.retain(|_, b| now < expiration(b));
    if !live.contains_key(&key) && live.len() >= cap {
        let soonest = live
            .iter()
            .min_by_key(|(_, b)| expiration(b))
            .map(|(k, _)| k.clone());
        if let Some(k) = soonest {
            live.remove(&k);
        }
    }
    live.insert(key, beacon);
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use nfx_proto::beacon::Chunks;

    use super::*;

    fn beacon(seeder: &str, expiration: u64) -> ((String, String), Beacon) {
        let video = VideoAddr::parse("nfx:mainnet:1:salt-flats-dusk").unwrap();
        let b = Beacon {
            seeder: seeder.into(),
            created_at: expiration - 120,
            expiration,
            creator: "c".into(),
            content: BeaconContent {
                v: 1,
                video,
                endpoints: vec![],
                skipped: vec![],
                chunks: Chunks::All,
                price_hint: 0,
                accepts_mints: vec![],
                free: true,
            },
        };
        ((seeder.into(), "a".into()), b)
    }

    #[test]
    fn the_live_table_prunes_expired_and_evicts_the_soonest_past_its_cap() {
        let mut live: BTreeMap<(String, String), Beacon> = BTreeMap::new();
        let expiry = |b: &Beacon| b.expiration;
        for (seeder, exp) in [("s1", 1_000), ("s2", 1_100)] {
            let (k, b) = beacon(seeder, exp);
            insert_bounded(&mut live, k, b, expiry, 900, 2);
        }
        // Full: a new seeder evicts s1, the entry closest to expiry.
        let (k, b) = beacon("s3", 1_200);
        insert_bounded(&mut live, k, b, expiry, 900, 2);
        let seeders: Vec<_> = live.keys().map(|(s, _)| s.as_str()).collect();
        assert_eq!(seeders, ["s2", "s3"]);
        // Replacing an existing key never evicts another.
        let (k, b) = beacon("s3", 1_300);
        insert_bounded(&mut live, k, b, expiry, 900, 2);
        assert_eq!(live.len(), 2);
        // Expired entries go first: at t=1_150, s2 has expired.
        let (k, b) = beacon("s4", 1_400);
        insert_bounded(&mut live, k, b, expiry, 1_150, 2);
        let seeders: Vec<_> = live.keys().map(|(s, _)| s.as_str()).collect();
        assert_eq!(seeders, ["s3", "s4"]);
    }
}
