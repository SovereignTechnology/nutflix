//! `nutflixd run`: seed, fetch, serve and relay, in one process.
//!
//! Every video is named by its manifest's `a` tag. The manifest is found on the
//! configured relays and verified there (NFX-02), and everything after that is anchored
//! to its `root`:
//! - **seed**: the files are already in the store; announce them (NFX-03, TTL 120,
//!   republished every 60 s).
//! - **fetch**: take the whole video over iroh from seeders learned from verified
//!   beacons, then seed it (a free M1 peer gives back what it watched).
//! - **pull**: hold the video on the origin only, filling misses from the swarm
//!   (NFX-05 §6.2).
//! - **gossip** (NFX-06 §4): every seeded video's swarm hears a signed `here` envelope
//!   with each beacon, and every fetched, pulled or watched video learns seeders from
//!   the swarm as well as from beacons, once it knows a first peer to join through.
//! - **watch** (at runtime, [`Daemon::watch`]): what a viewer does. Hold the video on the
//!   origin so playback can start from on-demand pulls, and fetch it whole in the
//!   background to seed it, at once or when the viewer keeps it ([`Daemon::keep`]).
//!   [`Daemon::release`] lets a video go again. A node that seeds what it watches fetches
//!   under an iroh identity of its own, never the one its beacons name (NFX-18 §4).
//! - **kept revisions** ([`Config::revisions`]): a video may be bound to the revision kept
//!   (its hash list's root), so that a new revision by its creator is never fetched or seeded
//!   in its place without a new decision.
//! - **held renditions** ([`Config::renditions`]): a video may be held in only some of its
//!   renditions. Its hash list and meta collection are still held whole (every playlist
//!   included), and of the renditions only the named ones: fetched, seeded, served by the
//!   origin, the bridge and the mesh endpoint, and announced. Beacons say exactly that: an
//!   iroh ticket per held rendition, the `webrtc` endpoint's `renditions`, the `https`
//!   endpoint's `renditions` (NFX-03 §4) and `chunks` as the count of the hash list's files
//!   held.
//! - **mesh** ([`Config::mesh_relays`]): browsers meet the node in the rooms of the held
//!   renditions, signaling over Nostr (NFX-10 §6), and fetch verified segments from it over
//!   WebRTC with full ICE, through NATs ([`nfx_node::mesh`]), or behind a DNAT through the
//!   public address it is told ([`Config::mesh_public`]). Discovery is by room alone, so
//!   beacons carry nothing for it.
//! - **addresses** (NFX-03 §4 as amended 2026-11-26, decision record 0114): a relay this node
//!   reaches at a public address hears beacons naming only its iroh relay, public addresses
//!   and [`Config::iroh_external`]; its private, loopback and link-local addresses go only to
//!   relays it reaches at such an address, in a beacon signed apart
//!   ([`nfx_node::relay_class`]). Lookup answers and gossip envelopes carry the public beacon.

use std::collections::{BTreeMap, BTreeSet};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use iroh::RelayUrl;
use nfx_node::bridge::{Bridge, BridgeConfig, MAX_PEERS_LIMIT, dialable};
use nfx_node::gossip::{Announcer, Listener, envelope_wire};
use nfx_node::lookup::Answerer;
use nfx_node::mesh::{self, Mesh, MeshConfig, MeshStatus};
use nfx_node::node::{Node, NodeConfig};
use nfx_node::nostr::{BEACON_TTL, ManifestQuery, Relays, sign_beacon};
use nfx_node::origin::{Origin, SwarmPull, serve};
use nfx_node::relay::{MayAdmit, ScopedRelay};
use nfx_node::relay_class::{Classifier, RelayClass, RelayClasses};
use nfx_node::relay_share::RelayShare;
use nfx_node::seed::Seeded;
use nfx_node::store::{ContentStore as _, FsStore, is_sha256_name};
use nfx_node::tracker::Tracker;
use nfx_node::unix_now;
use nfx_node::video::{held_files, held_renditions};
use nfx_proto::Verified;
use nfx_proto::beacon::{Beacon, BeaconContent, Chunks, Endpoint, parse_a_tag};
use nfx_proto::gossip::{Envelope, MAX_ENVELOPE_BYTES, Op};
use nfx_proto::hashlist::HashList;
use nfx_proto::manifest::Manifest;
use nfx_proto::namespace::Namespace;
use nostr_sdk::prelude::Keys;
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;

use crate::web_swarms::WebSwarms;
use crate::{Error, Result};

/// How often a missing manifest or an unfetched video is retried.
pub const RETRY: Duration = Duration::from_secs(2);
/// How often a namespace's seeder scores are refreshed: NFX-16 §2 reads at most hourly.
pub const RATING_REFRESH: Duration = Duration::from_secs(60 * 60);
/// How soon a failed refresh is retried.
pub const RATING_RETRY: Duration = Duration::from_secs(10 * 60);
/// How often the rating task looks for a namespace it has no scores for yet.
const RATING_TICK: Duration = Duration::from_secs(60);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// How often a seeded video's gossip swarm hears from this node, and how often a deletion is
/// looked for. Neither follows the beacon's shorter cadence.
const GOSSIP_EVERY: Duration = Duration::from_secs(60);
const DELETION_CHECK_EVERY: Duration = Duration::from_secs(60);
/// How long a node with `iroh_relays` and no `iroh_external` waits to reach one before it
/// seeds without it, with a warning. An iroh relay is extra reachability, never a
/// requirement: beacons name it once it connects. A node with an external address does not
/// wait at all.
pub const RELAY_WAIT: Duration = Duration::from_secs(60);

/// Where a node keeps its own state when `--state` names no directory: `<store>/.nutflixd`.
/// A store written before 0.2.0, when `nutflixd` was `nfxd`, has `<store>/.nfxd` instead:
/// with one of those and no `.nutflixd`, the old directory stays in use, so an upgraded node
/// finds the index it wrote and nothing is moved under a running one.
pub fn default_state(store: &Path) -> PathBuf {
    let state = store.join(".nutflixd");
    let before = store.join(".nfxd");
    if !state.exists() && before.is_dir() {
        before
    } else {
        state
    }
}

#[derive(Debug, Clone, Default)]
pub struct Config {
    /// Signs beacons. Required to seed or fetch (a fetched video is seeded).
    pub keys: Option<Keys>,
    pub store: PathBuf,
    /// The node's own state (iroh-blobs' index). Default: [`default_state`] of the store,
    /// `<store>/.nutflixd`. Kept on disk so seeded files are imported by reference, not
    /// copied into memory. When given, an embedded relay also keeps the manifests it accepts
    /// in `relay-manifests` under it.
    pub state: Option<PathBuf>,
    /// Nostr relays (scoped relays, NFX-04).
    pub relays: Vec<String>,
    /// iroh relays this network runs (NFX-06 §1). Empty: direct connections only.
    pub iroh_relays: Vec<RelayUrl>,
    /// Extra CA roots for those relays' TLS (`--iroh-relay-ca`), beside the compiled-in ones.
    pub iroh_relay_cas: Vec<nfx_node::node::CertificateDer<'static>>,
    /// No direct IP transports: every iroh byte crosses a relay. For proving the relay
    /// path, and for hosts that must not expose UDP.
    pub relay_only: bool,
    /// Bind iroh's UDP socket here (`--iroh-bind`): a fixed port that a NAT or a firewall can
    /// forward. Default: a random port on every interface.
    pub iroh_bind: Option<SocketAddr>,
    /// Where peers on the internet reach this node directly (`--iroh-external`, at most
    /// `nfx_node::node::MAX_EXTERNAL_ADDRS`), such as the public address whose UDP port is
    /// forwarded to `iroh_bind`. Advertised as given; with any set, no interface address that
    /// is not public is advertised. Needs `iroh_bind`.
    pub iroh_external: Vec<SocketAddr>,
    pub seed: Vec<String>,
    pub fetch: Vec<String>,
    pub pull: Vec<String>,
    /// Per video (the `a` tag of a `seed`, `fetch` or `pull` item), the only renditions this
    /// node holds of it, by hash-list id (`--seed <a>#720p`). A video not named holds every
    /// rendition. Checked against the video's hash list once it is known; a list naming
    /// every rendition is the same as none.
    pub renditions: BTreeMap<String, Vec<String>>,
    /// Serve the origin here (HTTP; TLS belongs in front).
    pub origin: Option<SocketAddr>,
    /// An origin with no listener, reached through [`Daemon::origin`] (the desktop app's
    /// `nfx://` scheme). Ignored when `origin` is set, which also provides one.
    pub internal_origin: bool,
    /// The origin's public URL, announced as an `https` endpoint when set.
    pub https_url: Option<String>,
    /// Embed a scoped relay listening here (NFX-04 §7).
    pub embed_relay: Option<SocketAddr>,
    /// After a [`Daemon::watch`] plays, fetch the whole video and seed it: announce it
    /// publicly, signed with this node's key, with this node's addresses. Off by default:
    /// a viewer shares only when it chooses to, and otherwise announces nothing. With it,
    /// or with `keep_on_request`, every fetch dials from a second iroh endpoint with a
    /// fresh key that serves nothing (`NodeConfig::fetch_apart`): a seeder this node watches
    /// from never learns the id its beacons name (NFX-18 §4).
    pub seed_watched: bool,
    /// With `seed_watched`, a watch never starts that fetch: [`Daemon::keep`] does, once the
    /// viewer decides to keep the video (the desktop app: after its user has played a
    /// minute of it, NFX-18 §2.1). Off: the first watch that plays starts it. With it, the
    /// node fetches apart even while `seed_watched` is off.
    pub keep_on_request: bool,
    /// Per video (the `a` tag of a `seed`, `fetch` or `pull` item), the one revision this node
    /// holds of it: its hash list's sha256 (the manifest's `root`). A viewer's kept video stays
    /// the revision it decided to keep (NFX-18): when the creator's current manifest has
    /// another root, nothing of it is fetched, seeded or served, and the video's state says
    /// so. A video not named holds whatever revision is current.
    pub revisions: BTreeMap<String, String>,
    /// Never ask the local gateway to open a port (see `NodeConfig::no_portmapper`).
    pub no_portmapper: bool,
    /// Publish no direct address that is not public in tickets and beacons (see
    /// `NodeConfig::public_addrs_only`), not even to a relay on this host's own networks: for
    /// a viewer on a home network. Off, only relays reached at a private address hear private
    /// ones ([`nfx_node::relay_class`]).
    pub public_addrs_only: bool,
    /// How a relay's address is classed ([`nfx_node::relay_class::Classifier`]). The default
    /// is the only one meant for use: a test gives another to treat a loopback relay as one
    /// reached at a public address.
    pub relay_classifier: Classifier,
    /// Embed a WebTorrent tracker for the browser mesh (NFX-10 §2) listening here. It
    /// admits exactly the per-rendition swarms of the videos this node seeds or holds.
    pub embed_tracker: Option<SocketAddr>,
    /// Be a bridge seeder (NFX-10 §2): join those swarms as a WebRTC peer and serve the
    /// stored segments to browsers. UDP on this address, a specific one browsers can reach.
    /// Needs `embed_tracker`.
    pub bridge: Option<SocketAddr>,
    /// The address browsers are told for the bridge (`--bridge-public`), when it is not
    /// `bridge` itself: the public address of a DNAT that forwards to it. Needs `bridge`.
    pub bridge_public: Option<SocketAddr>,
    /// Browser connections the bridge holds at once (`--bridge-max-peers`, 1 to 1024; each
    /// may queue 16 MiB). Default: `nfx_node::bridge::MAX_PEERS` (64). Needs `bridge`.
    pub bridge_max_peers: Option<usize>,
    /// The embedded tracker's public URL (`wss://`, behind TLS), announced in beacons as the
    /// bridge's `webrtc` endpoint. Needs `bridge`.
    pub tracker_public_url: Option<String>,
    /// Answer STUN Binding requests on this UDP address ([`crate::stun`]): the STUN server
    /// web pages name in `iceServers`, so browsers learn their public mapping from a network's
    /// own node rather than a third party. No TURN. Off by default.
    pub stun: Option<SocketAddr>,
    /// The address announced for it in beacons' `stun` endpoint (NFX-10 §1), when it is not
    /// `stun` itself: the public address of a DNAT that forwards to it. Needs `stun`. With
    /// neither a dialable `stun` nor this, nothing is announced.
    pub stun_public: Option<SocketAddr>,
    /// Run the mesh endpoint (NFX-10 §6; `--mesh-relay`, 1 to 8): a full-ICE WebRTC peer
    /// that meets browsers in the rooms of the renditions this node holds, signaling through
    /// these Nostr relays (`wss://`, or `ws://`; general relays, or scoped relays that admit
    /// kind 25050, NFX-04 §1) with no tracker and no TURN, and serves them verified segments,
    /// behind a NAT too. Empty (the default): off. Joining a room tells anyone who announces presence
    /// there this node's candidate addresses, its public mappings included.
    pub mesh_relays: Vec<String>,
    /// The mesh endpoint's UDP address (`--mesh-bind`). Default: an ephemeral port on every
    /// IPv4 interface, its host candidate the address the route out leaves from. Needs
    /// `mesh_relays`.
    pub mesh_bind: Option<SocketAddr>,
    /// STUN servers (Binding only) from which it learns its public mapping (`--mesh-stun`, at
    /// most 4, of `mesh_bind`'s family), such as a public node's `--stun`. Needs
    /// `mesh_relays`.
    pub mesh_stun: Vec<SocketAddr>,
    /// Connections it holds at once (`--mesh-max-peers`, 1 to 1024; each may queue 16 MiB).
    /// Default: `nfx_node::mesh::MAX_PEERS` (16). Needs `mesh_relays`.
    pub mesh_max_peers: Option<usize>,
    /// Do not learn STUN servers from Nostr (`--mesh-stun-from-nostr=false`). By default the
    /// mesh endpoint reads, on `mesh_relays`, the beacons of the videos it serves, asks the
    /// servers a beacon signed by the video's creator names after `mesh_stun`, and falls back
    /// to a seeder's server when no server it asks gives a mapping, by NFX-10 §1's rules
    /// (`nfx_node::mesh::MeshConfig::stun_from_nostr`). Needs `mesh_relays`.
    pub no_mesh_stun_from_nostr: bool,
    /// The public address of a DNAT that forwards to `mesh_bind`'s port (`--mesh-public`),
    /// for a node whose public address STUN cannot report: offered as a host candidate, what
    /// arrives is taken as sent to it, and no candidate address that is not public is offered
    /// (`nfx_node::mesh::MeshConfig::public`). A public unicast address
    /// (`nfx_node::node::is_public`) of `mesh_bind`'s family with a port. Needs `mesh_relays`
    /// and a `mesh_bind` with a fixed port, the one the DNAT forwards to.
    pub mesh_public: Option<SocketAddr>,
    /// Namespaces the embedded relay serves; by default those of the videos above.
    pub namespaces: Vec<Namespace>,
    /// When non-empty, the embedded relay admits only these creators (x-only pubkey, 64
    /// lowercase hex): their manifests and deletions, and beacons for their videos. It
    /// limits which videos the relay carries, not who may seed them.
    pub allow_creators: Vec<String>,
    /// The embedded relay also carries kind-25050 mesh signaling (NFX-04 §1 as amended
    /// 2026-11-18, NFX-10 §6): nfx-mesh/1 only, ephemeral, room proof checked, rate-limited
    /// (`nfx_node::relay::ScopedRelay::with_options`). Off by default. Needs `embed_relay`.
    pub embed_relay_mesh: bool,
    /// The embedded relay also carries kind-33478 STUN service announcements for its
    /// networks (NFX-04 §1 as amended 2026-11-19, NFX-10 §1): a reader's checks at arrival,
    /// 12 an hour per key, at most 1024 held, each kept until it expires
    /// (`nfx_node::relay::MayAdmit`). Off by default. Needs `embed_relay`.
    pub embed_relay_stun_ads: bool,
    /// The embedded relay also carries kind-20465 seeder lookup, asks and tells (NFX-17 §5):
    /// ephemeral, fully verified, rate-limited (`nfx_node::relay::MayAdmit`). Off by default.
    /// Needs `embed_relay`.
    pub embed_relay_lookup: bool,
    /// Do not answer seeder lookups (NFX-17 §3). By default a node with a key answers a
    /// viewer's ask for a video it is announcing, on the relays it announces to.
    pub no_lookup: bool,
    /// The embedded relay's NIP-11 document says this host answers STUN Binding requests on
    /// this UDP port (`nfx.stun_port`, NFX-04 §3 as amended 2026-11-24), so clients that signal
    /// through it ask it (NFX-10 §1). 1024 to 65535. The operator's word: nothing checks that
    /// the port answers (`nfx_node::relay::ScopedRelay::with_stun_port`). Needs `embed_relay`.
    pub embed_relay_stun_port: Option<u16>,
    /// Join each video's gossip swarm (NFX-06 §4). Off by default: joining lets any swarm
    /// member point this node's endpoint at hosts of its choosing, because iroh-gossip
    /// feeds members' advertised addresses to it unfiltered (independent audit M1, M3).
    /// Nostr beacons carry discovery without it. Refused with `relay_only`.
    pub gossip: bool,
    /// iroh endpoints to bootstrap every video's gossip swarm from, besides the seeders
    /// learned from relay beacons. Each needs an address this node may use (a direct one,
    /// or one of `iroh_relays`). Requires `gossip`.
    pub gossip_peers: Vec<iroh::EndpointAddr>,
    /// How often a seeded video is checked for its creator's deletion (NFX-02 §6).
    /// Default: every beacon republish (60 s).
    pub deletion_check_every: Option<Duration>,
    /// The user's own Nostr key (x-only, 64 lowercase hex). When set, seeder ratings
    /// (NFX-16) by it, the authors it follows and `rating_trusted`, less those it mutes,
    /// order the seeders this node pulls from. Unset (the default): no rating is read, and
    /// seeders are tried as before. Ratings never change what this node grants a watcher.
    pub rating_root: Option<String>,
    /// More authors whose ratings count (NFX-16 §4), 64 lowercase hex. Needs `rating_root`.
    pub rating_trusted: Vec<String>,
    /// General Nostr relays to read follow lists, mute lists and ratings from (NFX-16 §2);
    /// scoped relays (NFX-04) carry neither kind. Needed with `rating_root`.
    pub general_relays: Vec<String>,
}

/// Where each video stands, by `a` tag.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VideoState {
    /// Looking for the manifest on the relays.
    Resolving,
    /// Manifest found; waiting for a seeder or fetching.
    Fetching,
    /// Seeding (and on the origin, when there is one).
    Seeding,
    /// Seeding, but the last beacon reached no relay (the reason).
    Unannounced(String),
    /// Ready to seed, and waiting at most [`RELAY_WAIT`] to reach one of the `iroh_relays`
    /// first, so that the first beacons name it (which relay, and for how long). Only a node
    /// with no `iroh_external` waits.
    AwaitingRelay(String),
    /// Withdrawn by its creator (NFX-02 §6): no longer announced. Stored bytes stay.
    Deleted,
    /// On the origin only.
    Serving,
    Failed(String),
}

pub struct Daemon {
    node: Arc<Node>,
    relays: Arc<Relays>,
    embedded: Option<Arc<ScopedRelay>>,
    /// The embedded relay's URL, as this host reaches it.
    pub relay_url: Option<String>,
    /// The embedded tracker's URL, as this host reaches it.
    pub tracker_url: Option<String>,
    /// The bridge's UDP address.
    pub bridge_addr: Option<SocketAddr>,
    /// The address browsers are told for the bridge (`bridge_public`, or `bridge_addr`).
    pub bridge_public: Option<SocketAddr>,
    /// The STUN responder's UDP address.
    pub stun_addr: Option<SocketAddr>,
    /// The STUN address beacons announce (`stun_public`, or a dialable `stun_addr`).
    pub stun_public: Option<SocketAddr>,
    /// The mesh endpoint's UDP address.
    pub mesh_addr: Option<SocketAddr>,
    /// The public address the mesh endpoint offers in front of it (`mesh_public`).
    pub mesh_public: Option<SocketAddr>,
    /// The mesh endpoint's session key for this run (what relays and peers see).
    pub mesh_session: Option<String>,
    pub origin_addr: Option<SocketAddr>,
    state: Arc<Mutex<BTreeMap<String, VideoState>>>,
    shared: Arc<Shared>,
    /// This node's own beacons are never learned as sources.
    own: Option<String>,
    /// The tasks [`Daemon::shutdown`] stops: `None` once it has started, and then nothing more is
    /// spawned ([`Daemon::spawn`]). A video's own tasks are its life's ([`Life`]).
    tasks: Mutex<Option<Vec<JoinHandle<()>>>>,
    /// Addresses whose beacons are learned from: a beacon for one not here is ignored, so
    /// that a released video learns nothing more.
    watching: Arc<Mutex<BTreeSet<String>>>,
    /// Addresses being fetched, seeded or served. A plain watch's admission notes its own, after
    /// its caller may have given up ([`Daemon::watch`]).
    handled: Arc<Mutex<BTreeSet<String>>>,
    /// Each video's life here ([`Life`]). Locked before `watching`, `handled` and `state`.
    lives: Arc<Mutex<Lives>>,
    /// Held while a root is let go ([`Daemon::release`]) and while a watch or a keep takes
    /// one up, so that one never undoes the other halfway. Taken before
    /// [`Shared::admissions`].
    letting_go: tokio::sync::Mutex<()>,
    seed_watched: bool,
    keep_on_request: bool,
}

/// The lives of the videos this node has work for, by address.
#[derive(Default)]
struct Lives {
    /// Set by [`Daemon::shutdown`]: no life begins, and no task is added to one.
    closed: bool,
    /// The last generation given.
    last: u64,
    videos: BTreeMap<String, Life>,
}

/// One life of a video at this node: from its start or first watch until
/// [`Daemon::release`] ends it. A later watch begins another.
struct Life {
    /// Which life this is: a watch, keep or task an earlier life began finds it changed,
    /// and commits nothing.
    generation: u64,
    /// Its beacon watch and swarm learner, and a `pull` item's job.
    tasks: Vec<JoinHandle<()>>,
    /// The manifest a watch held on the origin, once one did: what played, and what
    /// [`Daemon::keep`] may keep.
    watched: Option<Verified<Manifest>>,
    /// Its fetch-then-seed job, when it is kept: a `seed` or `fetch` item's, or what a watch
    /// or [`Daemon::keep`] started.
    kept: Option<Keeping>,
}

/// A kept video's job.
struct Keeping {
    /// The revision kept (the manifest's root), when it is known: a `seed` or `fetch` item
    /// with no [`Config::revisions`] entry keeps whatever it resolves.
    root: Option<String>,
    job: JoinHandle<()>,
}

impl Lives {
    /// `a`'s life, begun if it has none: its generation. `None` once shut down.
    fn begin(&mut self, a: &str) -> Option<u64> {
        if self.closed {
            return None;
        }
        let last = &mut self.last;
        let life = self.videos.entry(a.to_owned()).or_insert_with(|| {
            *last += 1;
            Life {
                generation: *last,
                tasks: Vec::new(),
                watched: None,
                kept: None,
            }
        });
        Some(life.generation)
    }

    /// `a`'s life, if it is still the one of `generation`.
    fn current(&mut self, a: &str, generation: u64) -> Option<&mut Life> {
        if self.closed {
            return None;
        }
        self.videos
            .get_mut(a)
            .filter(|life| life.generation == generation)
    }

    /// Whether a live video holds the revision whose hash list is `root`: one watched or kept
    /// at it, or one whose last resolved manifest (`manifests`) has it.
    fn hold(&self, root: &str, manifests: &BTreeMap<String, Verified<Manifest>>) -> bool {
        self.videos
            .iter()
            .any(|(a, life)| life.holds(a, root, manifests))
    }

    /// Whether `a`'s life, if it has one, holds the revision `root`, as [`Lives::hold`] says.
    fn holds_for(
        &self,
        a: &str,
        root: &str,
        manifests: &BTreeMap<String, Verified<Manifest>>,
    ) -> bool {
        self.videos
            .get(a)
            .is_some_and(|life| life.holds(a, root, manifests))
    }
}

impl Life {
    /// Whether this life, `a`'s, holds the revision whose hash list is `root`: it watched or
    /// keeps it, or `a`'s last resolved manifest (`manifests`) has it.
    fn holds(&self, a: &str, root: &str, manifests: &BTreeMap<String, Verified<Manifest>>) -> bool {
        self.watched.as_ref().is_some_and(|m| m.root_hex() == root)
            || self
                .kept
                .as_ref()
                .is_some_and(|k| k.root.as_deref() == Some(root))
            || manifests.get(a).is_some_and(|m| m.root_hex() == root)
    }
}

/// The `a` tag of the manifest `beacon` serves.
fn beacon_a(beacon: &Beacon) -> String {
    format!(
        "{}:{}:{}",
        nfx_proto::KIND_MANIFEST,
        beacon.creator,
        beacon.content.video
    )
}

/// Learn the seeder `beacon` names, unless it is this node (`own`) or its video is not
/// among `watching`. Under `watching`'s lock: once an address leaves it, nothing more is
/// learned for it.
fn learn_watched(
    pull: &SwarmPull,
    own: Option<&str>,
    watching: &Mutex<BTreeSet<String>>,
    beacon: &Verified<Beacon>,
) {
    if Some(beacon.seeder.as_str()) == own {
        return;
    }
    let watching = watching.lock().unwrap_or_else(PoisonError::into_inner);
    if watching.contains(&beacon_a(beacon)) {
        pull.learn(beacon);
    }
}

struct Shared {
    node: Arc<Node>,
    relays: Arc<Relays>,
    /// Answers viewers' asks, unless `no_lookup`, out of `share`.
    lookup: Option<Answerer>,
    /// This key's share of each relay (NFX-03 §7): how many beacons go where, and which
    /// relays asked it to slow down. nutflixd cannot tell a scoped relay from a general one
    /// yet, so every `--relay` gets the general relays' bound. The lookup answerer's tells
    /// count against it too (NFX-17 §3).
    share: Arc<RelayShare>,
    store: Arc<FsStore>,
    keys: Option<Keys>,
    pull: Arc<SwarmPull>,
    origin: Option<Arc<Origin>>,
    https_url: Option<String>,
    deletion_check_every: Duration,
    gossip: bool,
    gossip_peers: Vec<iroh::EndpointAddr>,
    tracker: Option<Arc<Tracker>>,
    bridge: Option<Arc<Bridge>>,
    /// The mesh endpoint, signaled over Nostr (`mesh_relays`).
    mesh: Option<Arc<Mesh>>,
    tracker_public_url: Option<String>,
    /// The STUN address announced as a `stun` beacon endpoint.
    stun_public: Option<SocketAddr>,
    /// The tracker's swarms and the bridge's, by revision: what each revision registered, and
    /// what its deletion withdraws. The renditions the bridge joined for a revision are its
    /// `webrtc` beacon endpoint's.
    web: WebSwarms,
    /// The only renditions held, by `a` tag ([`Config::renditions`]).
    renditions: BTreeMap<String, Vec<String>>,
    /// The only revision held, by `a` tag ([`Config::revisions`]).
    revisions: BTreeMap<String, String>,
    /// This node's own pubkey: its own beacons and envelopes are never learned.
    own: Option<String>,
    state: Arc<Mutex<BTreeMap<String, VideoState>>>,
    /// The manifest each address last resolved to, for [`Daemon::release`].
    manifests: Mutex<BTreeMap<String, Verified<Manifest>>>,
    /// Why seeding waits for an iroh relay ([`come_online`]); `None` once one is reached,
    /// after [`RELAY_WAIT`], or when there is nothing to wait for.
    relay_wait: watch::Receiver<Option<String>>,
    /// By address, what checks its deletions for the mesh ([`Shared::keep_withdrawing`]): one
    /// check per address.
    deletion_checks: Mutex<BTreeMap<String, Checker>>,
    /// Held (read) by each admission to the mesh, the tracker and the bridge while it runs
    /// ([`Shared::admit_swarms`]), and (write) while a release stops a video's tasks and lets go
    /// of its swarms ([`Daemon::release`]): a task is never stopped halfway through an
    /// admission, which would leave a registration half made, and what was admitted goes.
    admissions: tokio::sync::RwLock<()>,
    /// The revisions a withdrawal left the tracker holding a swarm for that it did not hold for
    /// them before ([`WebSwarms::withdraw`]): [`Shared::check_kept`] checks their deletions.
    kept: mpsc::UnboundedSender<Manifest>,
    /// By address, how many deletion checks ([`Shared::keep_withdrawing`]) have started and how
    /// many have ended, however (aborted included): what a test waits on, where whether one is
    /// noted in `deletion_checks` cannot tell one that has not started from one that has ended.
    #[cfg(test)]
    check_runs: Arc<Mutex<BTreeMap<String, (u32, u32)>>>,
}

/// One deletion check running, counted in [`Shared::check_runs`]: started when made, ended when
/// dropped.
#[cfg(test)]
struct CheckRun(Arc<Mutex<BTreeMap<String, (u32, u32)>>>, String);

#[cfg(test)]
impl CheckRun {
    fn start(runs: &Arc<Mutex<BTreeMap<String, (u32, u32)>>>, a: &str) -> Self {
        runs.lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entry(a.to_owned())
            .or_default()
            .0 += 1;
        Self(runs.clone(), a.to_owned())
    }
}

#[cfg(test)]
impl Drop for CheckRun {
    fn drop(&mut self) {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entry(self.1.clone())
            .or_default()
            .1 += 1;
    }
}

/// What checks an address's deletions ([`Shared::keep_withdrawing`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Checker {
    /// Its seed, fetch or pull task, from when that task's own check starts, for as long as the
    /// daemon runs.
    Task,
    /// A watch that admitted a revision of it to the mesh or the embedded tracker with no such
    /// check running (no seed, fetch or pull task for it, `seed_watched` off, or no key; or one
    /// not checking yet), whether or not the watch's caller still waited; or a withdrawal of
    /// another revision that left the tracker holding a swarm for one of it ([`Shared::check_kept`]):
    /// until neither serves a revision of it, or that task's check starts.
    Watch,
}

/// What an admission did with a revision ([`Shared::admit_swarms`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Admission {
    /// No deletion had withdrawn it: admitted wherever there was room for it (none at all on a
    /// full tracker, or with every mesh room refused).
    Admitted,
    /// A deletion had withdrawn it already (NFX-02 §6), as when a watch resolved it before the
    /// deletion and admits it after: the tracker, the bridge or the mesh refused it.
    Withdrawn,
}

/// Aborts its task when dropped (a loop's helper dies with the loop).
struct AbortOnDrop(JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// The tasks [`Daemon::start`] spawns, aborted if it fails at a later step: a dropped
/// `JoinHandle` does not stop its task, and these hold what the start made (the shared state, a
/// bridge, listening sockets). Once it succeeds they are the daemon's ([`StartTasks::started`]),
/// which [`Daemon::shutdown`] stops. [`AbortOnDrop`] each, but for the hand-over.
#[derive(Default)]
struct StartTasks(Vec<JoinHandle<()>>);

impl StartTasks {
    fn push(&mut self, task: JoinHandle<()>) {
        self.0.push(task);
    }

    /// The start succeeded: its tasks, no longer aborted here.
    fn started(mut self) -> Vec<JoinHandle<()>> {
        std::mem::take(&mut self.0)
    }
}

impl Drop for StartTasks {
    fn drop(&mut self) {
        for task in &self.0 {
            task.abort();
        }
    }
}

/// Largest envelope this node broadcasts. iroh-gossip refuses frames of 4096 bytes or
/// more, and a refused frame stalls that neighbour's send queue for good (independent
/// audit H1), so an envelope near NFX's 4 KiB limit is not sent at all.
const MAX_SENT_ENVELOPE: usize = MAX_ENVELOPE_BYTES - 64;
/// A gossip send not done by then is dropped: gossip never holds up a relay beacon.
const GOSSIP_SEND_TIMEOUT: Duration = Duration::from_secs(1);
/// How much later than its public twin a full beacon is dated (NFX-03 §4 as amended
/// 2026-11-26). Readers keep a seeder's newest beacon and ignore one that is not newer, so a
/// viewer that reads both a relay on the seeder's networks and a public one keeps the full
/// beacon, whichever arrives first; a viewer of public relays only never sees it. It stays
/// older than the next period's public beacon.
const FULL_BEACON_LEAD: u64 = 1;
const _: () = assert!(
    BEACON_TTL / 2 > FULL_BEACON_LEAD,
    "the beacon period must exceed the full beacon's lead"
);

/// A swarm member's envelope (NFX-06 §4): a `here` becomes a gossip-ranked pull source
/// for `manifest`, and a `bye` withdraws it. This node's own envelopes are ignored.
fn hear(
    pull: &SwarmPull,
    own: Option<&str>,
    env: &Verified<Envelope>,
    manifest: &Verified<Manifest>,
) {
    if Some(env.pubkey.as_str()) == own {
        return;
    }
    match env.op {
        Op::Here => {
            if let Some(presence) = env.presence_for(manifest, unix_now()) {
                pull.learn_gossip(&presence);
            }
        }
        Op::Bye => pull.forget_gossip(&manifest.a_tag(), &env.pubkey),
    }
}

/// Broadcast one envelope, bounded in size and time.
async fn gossip_send(
    announcer: &Announcer,
    op: Op,
    pubkey: &str,
    beacon: BeaconContent,
    secret: &[u8; 32],
    created_at: u64,
) {
    let env = Envelope {
        op,
        pubkey: pubkey.to_owned(),
        beacon,
        created_at,
    };
    if let Ok(wire) = envelope_wire(&env, secret)
        && wire.len() <= MAX_SENT_ENVELOPE
    {
        let _ = tokio::time::timeout(GOSSIP_SEND_TIMEOUT, announcer.announce(&wire)).await;
    }
}

/// Whether a deletion dated `deleted_at` withdraws more than a deletion check already did, the
/// latest it applied dated `cutoff`: any, the first (`None`), one dated 0 included; then only a
/// later one (NFX-02 §6: a deletion withdraws the revisions up to its own `created_at`).
fn later(deleted_at: u64, cutoff: Option<u64>) -> bool {
    cutoff.is_none_or(|c| deleted_at > c)
}

impl Shared {
    /// Open `manifest`'s browser-mesh swarms on the embedded tracker, from its hash list in
    /// the store (verified against the manifest again here). The tracker admits every
    /// rendition's swarm (NFX-10 §1: those of a hash list it holds); with a bridge, it also
    /// joins those of the renditions held (`only`; every one when `None`). Like the mesh, neither
    /// takes a revision a deletion already withdrew ([`WebSwarms::admit`]): then it says so.
    async fn admit_swarms(
        &self,
        manifest: &Verified<Manifest>,
        only: Option<&[String]>,
    ) -> Admission {
        if self.tracker.is_none() && self.mesh.is_none() {
            return Admission::Admitted;
        }
        let _admitting = self.admissions.read().await;
        let Ok(bytes) = self.store.get(&manifest.root_hex()) else {
            return Admission::Admitted;
        };
        let Ok(list) = HashList::verify_for(&bytes, manifest) else {
            return Admission::Admitted;
        };
        let mut withdrawn = false;
        if let Some(tracker) = &self.tracker {
            let bridge = self.bridge.as_deref();
            withdrawn |= !self
                .web
                .admit(tracker, bridge, &*self.store, manifest, &list, only)
                .await;
        }
        // The mesh joins the rooms of the renditions held, as the bridge their swarms, and
        // counts the STUN servers the video's beacons name (NFX-10 §1). Beside a stream room
        // of the video, it serves the start-up files in its video room and on its file
        // channels (§§6.9-6.10), so a page can start with no origin: the whole hash list, so
        // its root verifies, but a `have` names only the renditions it serves in a stream room.
        // The mesh decides that as it takes the rooms: with every one refused, no files.
        if let Some(mesh) = &self.mesh {
            match mesh.admit(manifest, &list, &*self.store, only).await {
                Ok(mesh::Admitted::Withdrawn) => withdrawn = true,
                // Rooms with no files: a deletion withdrew its files alone, which only
                // `Mesh::forget_files` does and nutflixd never asks for (a deletion here withdraws
                // the rooms with the files, `forget_swarms`). Its stream rooms are served, so it
                // is admitted, as a revision whose rooms the mesh refused is.
                Ok(
                    mesh::Admitted::Rooms
                    | mesh::Admitted::RoomsWithoutFiles
                    | mesh::Admitted::NoRoom,
                )
                | Err(_) => {}
            }
            let _ = mesh.stun_from_beacons_of(&manifest.a_tag()).await;
        }
        if withdrawn {
            Admission::Withdrawn
        } else {
            Admission::Admitted
        }
    }

    /// Leave the swarms of the revisions of manifest address `a` whose hash list is `root`
    /// (every one of the address when `None`): the node let go of them ([`Daemon::release`]),
    /// for no deletion. The mesh leaves their rooms and stops serving their start-up files, and
    /// the tracker and the bridge their swarms, as for the revisions a deletion withdrew
    /// ([`Shared::forget_swarms`]); but nothing is noted against them, so a later watch admits
    /// them again. A swarm another revision still names stays, for that one. Only with
    /// [`Shared::admissions`] held (write): no admission is under way.
    async fn release_swarms(&self, a: &str, root: Option<&str>) {
        if let Some(mesh) = &self.mesh {
            let _ = mesh.release(a, root).await;
        }
        if let Some(tracker) = &self.tracker {
            let bridge = self.bridge.as_deref();
            let kept_for = self
                .web
                .release(tracker, bridge, &*self.store, a, root)
                .await;
            for m in kept_for {
                let _ = self.kept.send(m);
            }
        }
    }

    /// Close them again: the creator of manifest address `a` deleted its revisions with a
    /// deletion dated `deleted_at` (NFX-02 §6). The mesh withdraws every revision at `a` dated
    /// then or before, whichever task or watch served it, and never one dated after: `deleted_at`
    /// is the deletion's own date, whichever revision's check found it. It serves none of them
    /// again (one resolved before the deletion and admitted after it included), and needs no hash
    /// list for it: their rooms and files go even when the list can no longer be read or
    /// verified, and in one step, so no request is answered from the files without the segments
    /// or the segments without the files. The tracker and the bridge withdraw the same revisions,
    /// up to the same date, the same way: a swarm goes once no revision left registered it
    /// ([`WebSwarms::withdraw`]).
    ///
    /// A swarm a withdrawn revision held that a revision left still names stays open for that one
    /// (NFX-10 §1), though the tracker was full at its admission: from then on it is served, and
    /// its deletions are checked ([`Shared::check_kept`]).
    async fn forget_swarms(&self, a: &str, deleted_at: u64) {
        if let Some(mesh) = &self.mesh {
            let _ = mesh.forget(a, deleted_at).await;
        }
        if let Some(tracker) = &self.tracker {
            let bridge = self.bridge.as_deref();
            let kept_for = self
                .web
                .withdraw(tracker, bridge, &*self.store, a, deleted_at)
                .await;
            for m in kept_for {
                let _ = self.kept.send(m);
            }
        }
    }

    /// Check the deletions of each revision a withdrawal left the tracker holding a swarm for that
    /// it did not hold for it before ([`Shared::forget_swarms`]), as a watch's own check does
    /// ([`Checker::Watch`]): unless something checks its address already. Its check may have ended
    /// while nothing of it was served (a full tracker at its admission, and no bridge or mesh).
    /// The checks end with this task, which [`Daemon::shutdown`] stops.
    async fn check_kept(self: Arc<Self>, mut kept: mpsc::UnboundedReceiver<Manifest>) {
        let mut checks: Vec<AbortOnDrop> = Vec::new();
        while let Some(m) = kept.recv().await {
            checks.retain(|c| !c.0.is_finished());
            if self.start_check(&m.a_tag(), Checker::Watch) {
                let shared = self.clone();
                checks.push(AbortOnDrop(tokio::spawn(async move {
                    shared.keep_withdrawing(&m, None, Checker::Watch).await;
                })));
            }
        }
    }

    /// Whether a revision of `a` (a manifest address) is served in the mesh, or on the embedded
    /// tracker or the bridge: the tracker holds a swarm its admission admitted, or the bridge is in
    /// a swarm for it ([`WebSwarms::serves`]). One the tracker was too full to admit, with no
    /// bridge, is not served there, and keeps no watch's deletion check going.
    async fn serves(&self, a: &str) -> bool {
        if self.web.serves(a) {
            return true;
        }
        match &self.mesh {
            Some(mesh) => mesh.serves(a).await,
            None => false,
        }
    }

    /// A deletion dated `cutoff` (`Some`) withdrew `manifest` and every revision of its address up
    /// to then (NFX-02 §6), and this video is announced no more. A revision published after it,
    /// which a watch serves in the mesh or on the tracker, stays served until a later deletion
    /// covers it, and nothing else checks for one: the address's task checks it
    /// ([`Checker::Task`]), so a watch starts no check of its own. So the check goes on, asking the
    /// relays only while a revision of the address is served ([`Shared::serves`]), and each later
    /// deletion withdraws what it covers ([`Shared::withdraw_deleted`]). The task's check never
    /// ends while the daemon runs: a watch may serve a later revision at any time.
    ///
    /// A watch's check ([`Checker::Watch`], [`Daemon::watch`], from no `cutoff`: the first
    /// deletion counts, whatever its date) is the same, but it ends once no revision of the
    /// address is served, and the next watch that admits one starts another; and it ends once the
    /// address's task starts checking. With neither a mesh nor a tracker it does nothing.
    async fn keep_withdrawing(&self, manifest: &Manifest, mut cutoff: Option<u64>, by: Checker) {
        if !self.withdraws() {
            return;
        }
        let a = manifest.a_tag();
        #[cfg(test)]
        let _run = CheckRun::start(&self.check_runs, &a);
        let mut check = tokio::time::interval(self.deletion_check_every);
        loop {
            check.tick().await;
            let served = self.serves(&a).await;
            if by == Checker::Watch && !self.watch_check_goes_on(&a, served).await {
                return;
            }
            if !served {
                continue;
            }
            if let Some(deleted_at) = self.withdraw_deleted(manifest, cutoff).await {
                cutoff = Some(deleted_at);
            }
        }
    }

    /// The latest deletion of `manifest`'s address on the relays (NFX-02 §6), when it is dated
    /// after `cutoff`, the date up to which this node already withdrew the address's revisions
    /// (whatever its date when `None`: none did yet, and one dated 0 counts too): what it
    /// withdraws here goes ([`Shared::forget_swarms`]), and its date is returned. It is asked of
    /// the address, whichever revision `manifest` is, and its own date is the cutoff: a check
    /// started with one revision may find a revision served here that is older (a watch
    /// resolved it before the deletion and admitted it after), and a deletion dated between the
    /// two withdraws the older alone. Only an actual deletion counts: a relay that forgot the
    /// manifest (a restart) is not one.
    async fn withdraw_deleted(&self, manifest: &Manifest, cutoff: Option<u64>) -> Option<u64> {
        let deleted_at = self
            .relays
            .latest_deletion(manifest, CONNECT_TIMEOUT)
            .await
            .ok()
            .flatten()
            .filter(|&at| later(at, cutoff))?;
        self.forget_swarms(&manifest.a_tag(), deleted_at).await;
        Some(deleted_at)
    }

    /// Whether a deletion withdraws anything here: the mesh's rooms and files, or the tracker's
    /// swarms and the bridge's.
    fn withdraws(&self) -> bool {
        self.mesh.is_some() || self.tracker.is_some()
    }

    /// Whether a watch's check of `a`'s deletions goes on, `served` whether a revision of `a` is
    /// served now ([`Shared::serves`]): not once `a`'s task checks them, nor once nothing of `a` is
    /// served. Before it ends for the latter, it lets `a` go and looks once more: a watch that
    /// admitted a revision meanwhile found `a` checked, and started no check.
    async fn watch_check_goes_on(&self, a: &str, served: bool) -> bool {
        {
            let mut checks = self
                .deletion_checks
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if checks.get(a) != Some(&Checker::Watch) {
                return false;
            }
            if served {
                return true;
            }
            checks.remove(a);
        }
        self.serves(a).await && self.start_check(a, Checker::Watch)
    }

    /// Note that `by` checks `a`'s deletions: a task's check replaces a watch's (which ends at its
    /// next look), and a watch's is noted only where nothing checks them. Whether it was noted.
    fn start_check(&self, a: &str, by: Checker) -> bool {
        let mut checks = self
            .deletion_checks
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if by == Checker::Watch && checks.contains_key(a) {
            return false;
        }
        checks.insert(a.to_owned(), by);
        true
    }

    /// The bootstrap for a video's swarm: configured peers plus known seeders' endpoints.
    fn swarm_peers(&self, a: &str) -> Vec<iroh::EndpointAddr> {
        let mut peers = self.gossip_peers.clone();
        for p in self.pull.peers(a) {
            if !peers.iter().any(|q| q.id == p.id) {
                peers.push(p);
            }
        }
        peers
    }

    /// Learn seeders of `a` from its gossip swarm (NFX-06 §4) until the swarm closes. It
    /// joins once a first peer is known, from configuration or a beacon.
    async fn learn_from_swarm(self: Arc<Self>, a: String) {
        if !self.gossip || self.node.relay_only() {
            return;
        }
        let Ok(manifest) = self.resolve(&a).await else {
            return;
        };
        let peers = loop {
            let p = self.swarm_peers(&a);
            if !p.is_empty() {
                break p;
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        };
        let Ok(swarm) = self.node.join_swarm(&manifest.addr, peers).await else {
            return;
        };
        let (_announcer, mut listener) = swarm.split();
        while let Some(env) = listener.next_envelope().await {
            hear(&self.pull, self.own.as_deref(), &env, &manifest);
        }
    }

    /// Join `manifest`'s swarm to announce into it, when gossip is on.
    async fn join_gossip(&self, manifest: &Verified<Manifest>) -> Option<(Announcer, Listener)> {
        if !self.gossip || self.node.relay_only() {
            return None;
        }
        let peers = self.swarm_peers(&manifest.a_tag());
        let mut swarm = self
            .node
            .join_swarm(&manifest.addr, peers.clone())
            .await
            .ok()?;
        // With peers to join through, wait (briefly) to be connected, or the first envelope
        // reaches nobody.
        if !peers.is_empty() {
            let _ = tokio::time::timeout(Duration::from_secs(5), swarm.joined()).await;
        }
        Some(swarm.split())
    }

    /// Sign video `a`'s beacon and send it to the relays whose turn it is ([`RelayShare`]).
    /// A relay reached at a public address gets the beacon for the world, which names no
    /// private, loopback or link-local address of this node; a relay on this host's own
    /// networks (its embedded relay, one on the LAN or a tailnet) gets the full one, signed
    /// apart only when it says more (NFX-03 §4 as amended 2026-11-26,
    /// [`nfx_node::relay_class`]). The lookup answerer holds the beacon for the world.
    /// The public beacon is dated `created`, the full one a second later
    /// ([`FULL_BEACON_LEAD`]), so that a viewer reading relays of both kinds keeps the full
    /// one. `None` when it is due nowhere now; an error when no relay took it, or every relay
    /// asked to slow down.
    async fn announce(
        &self,
        a: &str,
        keys: &Keys,
        seeded: &Seeded,
        manifest: &Verified<Manifest>,
        held: Option<&[String]>,
        created: u64,
    ) -> Result<Option<usize>> {
        let public = self.beacon(seeded, manifest, held, RelayClass::Public);
        let event = sign_beacon(keys, &manifest.a_tag(), &public, created, BEACON_TTL).await?;
        // A signed beacon can answer a lookup whether or not it is due anywhere now. Lookup
        // answers go to every relay, so they get the beacon for the world.
        if let Some(lookup) = &self.lookup {
            lookup.serve(a, event.clone(), public.clone());
        }
        let now = tokio::time::Instant::now();
        let all = self.relays.urls().await;
        let turn = self.share.beacon(a, self.announced(), &all, now);
        if turn.to.is_empty() {
            if !all.is_empty() && turn.paused == all.len() {
                return Err(nfx_node::NodeError::Relay(
                    "every relay asked this node to slow down (rate-limited or blocked)".into(),
                )
                .into());
            }
            return Ok(None);
        }
        let split = self.relays.classes().partition(turn.to);
        let full = if split.private.is_empty() {
            None
        } else {
            let content = self.beacon(seeded, manifest, held, RelayClass::Private);
            if content == public {
                None
            } else {
                // Strictly newer than its public twin: readers keep a seeder's newest beacon
                // and ignore one that is not newer, whichever relay delivers first.
                let dated = created + FULL_BEACON_LEAD;
                Some(sign_beacon(keys, &manifest.a_tag(), &content, dated, BEACON_TTL).await?)
            }
        };
        let (to_public, to_private) = match &full {
            // Nothing private to say: one beacon for every relay due.
            None => ([split.public, split.private].concat(), Vec::new()),
            Some(_) => (split.public, split.private),
        };
        let (public_answers, private_answers) =
            tokio::join!(self.relays.publish_to(&event, &to_public), async {
                match &full {
                    Some(full) => self.relays.publish_private(full, &to_private).await,
                    None => Ok(BTreeMap::new()),
                }
            });
        // A refusal's pause runs from its answer, not from before a slow publish.
        let replied = tokio::time::Instant::now();
        let mut answers = BTreeMap::new();
        let mut failed = None;
        for sent in [public_answers, private_answers] {
            match sent {
                Ok(by_url) => answers.extend(by_url),
                Err(e) => failed = failed.or(Some(e)),
            }
        }
        if answers.is_empty()
            && let Some(e) = failed
        {
            return Err(e.into());
        }
        for (url, answer) in &answers {
            self.share.answered(
                url,
                answer.as_ref().copied().map_err(String::as_str),
                replied,
            );
        }
        let accepted = answers.values().filter(|r| r.is_ok()).count();
        if accepted == 0 {
            let ids = match &full {
                Some(full) => format!("{} or {}", event.id, full.id),
                None => event.id.clone(),
            };
            return Err(nfx_node::NodeError::Relay(format!(
                "no relay accepted beacon {ids} ({} refused)",
                answers.len()
            ))
            .into());
        }
        Ok(Some(accepted))
    }

    /// How many videos this node announces now.
    fn announced(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .values()
            .filter(|s| matches!(s, VideoState::Seeding | VideoState::Unannounced(_)))
            .count()
    }

    fn set(&self, a: &str, s: VideoState) {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(a.to_owned(), s);
    }

    /// A watch's admission found the revision it resolved withdrawn by a deletion (NFX-02 §6): a
    /// video still [`VideoState::Fetching`] for it is [`VideoState::Deleted`] now. One further on
    /// (served for another revision, seeded) stays as it is.
    fn deleted_while_fetching(&self, a: &str) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(s) = state.get_mut(a)
            && *s == VideoState::Fetching
        {
            *s = VideoState::Deleted;
        }
    }

    /// A watch found `a`'s manifest: a video still [`VideoState::Resolving`] is
    /// [`VideoState::Fetching`] now, waiting for a seeder or fetching. One further on (seeded,
    /// served, withdrawn) stays as it is.
    fn resolved(&self, a: &str) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(s) = state.get_mut(a)
            && *s == VideoState::Resolving
        {
            *s = VideoState::Fetching;
        }
    }

    /// The current manifest at `a`, retried until a relay has it.
    async fn resolve(&self, a: &str) -> Result<Verified<Manifest>> {
        let (creator, video) = parse_a_tag(a)?;
        let query = ManifestQuery {
            namespace: video.namespace().clone(),
            authors: vec![creator],
            videos: vec![video],
        };
        loop {
            // A relay that is down or slow now is retried like a manifest not there yet.
            if let Ok(found) = self.relays.manifests(&query, CONNECT_TIMEOUT).await
                && let Some(m) = found.into_iter().next()
            {
                self.manifests
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .insert(a.to_owned(), m.clone());
                return Ok(m);
            }
            tokio::time::sleep(RETRY).await;
        }
    }

    /// The renditions of `a` this node holds ([`Config::renditions`]), checked against its
    /// hash list: `None` for every one. With none named, nothing is read. Otherwise the hash
    /// list is read from the store, or, with `pull`, fetched first (the meta collection,
    /// retried until a seeder serves it). A named id the hash list lacks is a configuration
    /// error, reported once rather than retried.
    async fn held(
        &self,
        a: &str,
        manifest: &Verified<Manifest>,
        pull: bool,
    ) -> Result<Option<Vec<String>>> {
        let Some(ids) = self.renditions.get(a) else {
            return Ok(None);
        };
        let root = manifest.root_hex();
        while pull && !self.store.has(&root) {
            if self
                .pull
                .fetch_renditions(manifest, &*self.store, Some(&[]))
                .await
                .is_err()
            {
                tokio::time::sleep(RETRY).await;
            }
        }
        let list = HashList::verify_for(&self.store.get(&root)?, manifest)
            .map_err(|e| Error::Config(format!("{a}: {e}")))?;
        if let Some(id) = ids
            .iter()
            .find(|id| !list.renditions.iter().any(|r| &r.id == *id))
        {
            let has: Vec<&str> = list.renditions.iter().map(|r| r.id.as_str()).collect();
            return Err(Error::Config(format!(
                "{a}#{}: no rendition {id:?} in its hash list (it has {})",
                ids.join(","),
                has.join(", ")
            )));
        }
        held_renditions(&list, ids).map_err(|e| Error::Config(format!("{a}: {e}")))
    }

    /// Wait, at most [`RELAY_WAIT`] from start, until an iroh relay is reached, so that the
    /// first beacons name it. Meanwhile `a`'s state says why.
    async fn until_online(&self, a: &str) {
        let mut wait = self.relay_wait.clone();
        loop {
            let why = wait.borrow_and_update().clone();
            match why {
                None => return,
                Some(why) => self.set(a, VideoState::AwaitingRelay(why)),
            }
            if wait.changed().await.is_err() {
                return; // shutting down
            }
        }
    }

    async fn seed_and_announce(
        &self,
        a: &str,
        manifest: &Verified<Manifest>,
        held: Option<Vec<String>>,
    ) -> Result<()> {
        let keys = self
            .keys
            .clone()
            .ok_or_else(|| Error::Config("seeding needs --key".into()))?;
        self.until_online(a).await;
        let seeded = self
            .node
            .seed_renditions(
                &*self.store,
                &manifest.root_hex(),
                &manifest.addr,
                manifest.segs,
                held.as_deref(),
            )
            .await?;
        if let Some(origin) = &self.origin {
            origin.hold_renditions(manifest, held.as_deref()).await?;
        }
        if self.admit_swarms(manifest, held.as_deref()).await == Admission::Withdrawn {
            // A deletion withdrew this revision while it was fetched or held (NFX-02 §6): no
            // beacon, gossip or lookup answer names it, as after one found while it was seeded.
            self.share.forget(a);
            drop(seeded);
            self.withdrawn_at_admission(a, manifest).await;
            return Ok(());
        }
        self.set(a, VideoState::Seeding);
        // The video's gossip swarm, when on: announce into it, and learn from it.
        let secret = keys.secret_key().to_secret_bytes();
        let pubkey = keys.public_key().to_hex();
        let (announcer, learning) = match self.join_gossip(manifest).await {
            Some((announcer, mut listener)) => {
                let (pull, own, manifest) = (self.pull.clone(), self.own.clone(), manifest.clone());
                let learning = AbortOnDrop(tokio::spawn(async move {
                    while let Some(env) = listener.next_envelope().await {
                        hear(&pull, own.as_deref(), &env, &manifest);
                    }
                }));
                (Some(announcer), Some(learning))
            }
            None => (None, None),
        };
        let answering = Answering(self.lookup.clone(), a.to_owned());
        let mut announce = tokio::time::interval(Duration::from_secs(BEACON_TTL / 2));
        // When the newest public beacon was dated: no later than any beacon to come.
        let mut newest_public = unix_now();
        let mut gossip = tokio::time::interval(GOSSIP_EVERY);
        let mut check = tokio::time::interval(self.deletion_check_every);
        self.start_check(a, Checker::Task);
        // Up to when a deletion already withdrew the address's revisions here: none yet.
        let mut cutoff = None;
        let deleted_at = loop {
            tokio::select! {
                _ = announce.tick() => {
                    // A refused or unreachable relay is retried at the next tick (beacons are
                    // hints), but it shows: a node that cannot announce is invisible.
                    let created = unix_now();
                    newest_public = created;
                    let sent = self
                        .announce(a, &keys, &seeded, manifest, held.as_deref(), created)
                        .await;
                    match sent {
                        Ok(Some(_)) => self.set(a, VideoState::Seeding),
                        // Not this video's turn on any relay: it stands as it was.
                        Ok(None) => {}
                        Err(e) => self.set(a, VideoState::Unannounced(e.to_string())),
                    }
                }
                _ = gossip.tick(), if announcer.is_some() => {
                    if let Some(announcer) = &announcer {
                        // A swarm's members are whoever joined it: the beacon for the world,
                        // dated as the newest public beacon, so that a viewer holding the full
                        // one (a second newer) never takes it for a newer source.
                        let content =
                            self.beacon(&seeded, manifest, held.as_deref(), RelayClass::Public);
                        gossip_send(
                            announcer,
                            Op::Here,
                            &pubkey,
                            content,
                            &secret,
                            newest_public,
                        )
                        .await;
                    }
                }
                _ = check.tick() => {
                    // Only an actual deletion stops seeding: a relay that forgot the
                    // manifest (a restart) is not one. The address's latest says how far it
                    // reaches: one older than this revision withdraws only older ones a watch
                    // serves here, and this one is still seeded.
                    if let Ok(Some(deleted_at)) =
                        self.relays.latest_deletion(manifest, CONNECT_TIMEOUT).await
                        && later(deleted_at, cutoff)
                    {
                        cutoff = Some(deleted_at);
                        if deleted_at < manifest.created_at {
                            self.forget_swarms(a, deleted_at).await;
                            continue;
                        }
                        if let Some(announcer) = &announcer {
                            let content = self.beacon(
                                &seeded,
                                manifest,
                                held.as_deref(),
                                RelayClass::Public,
                            );
                            gossip_send(
                                announcer,
                                Op::Bye,
                                &pubkey,
                                content,
                                &secret,
                                unix_now(),
                            )
                            .await;
                        }
                        self.forget_swarms(a, deleted_at).await;
                        self.share.forget(a);
                        self.set(a, VideoState::Deleted);
                        break deleted_at;
                    }
                }
            }
        };
        // Seeding ends: no announcing, no gossip, no lookup answers, and its hash list is let go
        // (the check needs only the manifest). A later revision a watch serves here is still
        // withdrawn by the deletion that covers it.
        drop((announcer, learning, answering, seeded));
        self.keep_withdrawing(manifest, Some(deleted_at), Checker::Task)
            .await;
        Ok(())
    }

    /// A seed, fetch or pull task's revision of `a`, `manifest`, was refused at its admission: a
    /// deletion had withdrawn it already (NFX-02 §6, [`Admission::Withdrawn`]). It is `Deleted`,
    /// and never `Seeding` or `Serving`. The task checks the address's deletions on
    /// ([`Checker::Task`]), from the date the tracker withdrew it up to when that is known, as it
    /// does once it finds a deletion of a revision it served: a later revision a watch serves
    /// here goes once a later deletion covers it.
    async fn withdrawn_at_admission(&self, a: &str, manifest: &Manifest) {
        self.set(a, VideoState::Deleted);
        self.start_check(a, Checker::Task);
        self.keep_withdrawing(manifest, self.web.withdrawn_up_to(a), Checker::Task)
            .await;
    }

    /// This node's beacon for a seeded video, held in the renditions `held` names (every
    /// one when `None`), for readers of `class`. Every endpoint names only what it serves: the
    /// iroh tickets are the held renditions' (and `meta`), the origin's `https` endpoint lists
    /// the held renditions, the bridge's `webrtc` endpoint the swarms it joined, and `chunks`
    /// counts the files held. Only the iroh endpoint names this node's own addresses, and for
    /// [`RelayClass::Public`] it names no private one ([`Node::addr_for`]); the other
    /// endpoints are the operator's, as given.
    fn beacon(
        &self,
        seeded: &Seeded,
        manifest: &Manifest,
        held: Option<&[String]>,
        class: RelayClass,
    ) -> BeaconContent {
        let mut endpoints = vec![self.node.beacon_endpoint_for(seeded, class)];
        if let Some(url) = &self.https_url {
            endpoints.push(Endpoint::Https {
                url: url.clone(),
                renditions: held.map(<[String]>::to_vec).unwrap_or_default(),
            });
        }
        if let Some(url) = &self.tracker_public_url
            && self.bridge.as_ref().is_some_and(|b| b.is_running())
            && let Some(renditions) = self.web.bridged(manifest)
        {
            endpoints.push(Endpoint::Webrtc {
                tracker_urls: vec![url.clone()],
                renditions,
            });
        }
        if let Some(addr) = self.stun_public {
            endpoints.push(Endpoint::Stun {
                addrs: vec![addr.to_string()],
            });
        }
        BeaconContent {
            v: 1,
            video: manifest.addr.clone(),
            endpoints,
            skipped: vec![],
            chunks: seeded.chunks,
            price_hint: 0,
            accepts_mints: vec![],
            free: true,
        }
    }

    /// Refuse a manifest whose revision is not the one [`Config::revisions`] binds `a` to.
    fn check_revision(&self, a: &str, manifest: &Manifest) -> Result<()> {
        match self.revisions.get(a) {
            Some(root) if *root != manifest.root_hex() => Err(Error::Config(format!(
                "{a}: its creator's current revision ({}) is not the one kept ({root}): \
                 nothing of it is fetched or seeded without a new decision",
                manifest.root_hex()
            ))),
            _ => Ok(()),
        }
    }

    async fn run_seed(self: Arc<Self>, a: String) -> Result<()> {
        let manifest = self.resolve(&a).await?;
        self.check_revision(&a, &manifest)?;
        let held = self.held(&a, &manifest, false).await?;
        self.seed_and_announce(&a, &manifest, held).await
    }

    async fn run_fetch(self: Arc<Self>, a: String) -> Result<()> {
        let manifest = self.resolve(&a).await?;
        self.check_revision(&a, &manifest)?;
        self.set(&a, VideoState::Fetching);
        let held = self.held(&a, &manifest, true).await?;
        self.fetch_and_seed(&a, &manifest, held).await
    }

    /// Fetch what the store lacks of `manifest`'s video in the renditions `held` (every one
    /// when `None`), then seed it. A file that is in the store but does not match its name
    /// (a truncated write, a disk error) passes for one that is there until seeding reads it:
    /// when seeding fails, every file of the video in the store is checked, those that do not
    /// match are deleted, and the fetch runs again, once. With none found, seeding's own error
    /// stands.
    async fn fetch_and_seed(
        &self,
        a: &str,
        manifest: &Verified<Manifest>,
        held: Option<Vec<String>>,
    ) -> Result<()> {
        let mut repaired = false;
        loop {
            if !self.has_held(manifest, held.as_deref()) {
                self.set(a, VideoState::Fetching);
                while self
                    .pull
                    .fetch_renditions(manifest, &*self.store, held.as_deref())
                    .await
                    .is_err()
                {
                    tokio::time::sleep(RETRY).await;
                }
            }
            match self.seed_and_announce(a, manifest, held.clone()).await {
                Err(e) if !repaired => {
                    if self.drop_corrupt(manifest).await == 0 {
                        return Err(e);
                    }
                    repaired = true;
                }
                done => return done,
            }
        }
    }

    /// Whether the store has every file a holder of `held` holds of `manifest`'s video (by
    /// name: [`FsStore::has`] reads nothing).
    fn has_held(&self, manifest: &Verified<Manifest>, held: Option<&[String]>) -> bool {
        let Ok(bytes) = self.store.get(&manifest.root_hex()) else {
            return false;
        };
        let Ok(list) = HashList::verify_for(&bytes, manifest) else {
            return false;
        };
        held_files(&list, &*self.store, held)
            .is_ok_and(|files| files.iter().all(|f| self.store.has(f)))
    }

    /// Delete the files of `manifest`'s video in the store that do not match their names (its
    /// hash list's own, when that does not): how many went.
    async fn drop_corrupt(&self, manifest: &Verified<Manifest>) -> usize {
        let (store, manifest) = (self.store.clone(), manifest.clone());
        tokio::task::spawn_blocking(move || {
            let root = manifest.root_hex();
            let names: Vec<String> = match store
                .get(&root)
                .ok()
                .and_then(|bytes| HashList::verify_for(&bytes, &manifest).ok())
            {
                Some(list) => list.files.into_iter().map(|f| f.sha256).collect(),
                None => vec![root],
            };
            names
                .iter()
                .filter(|sha| store.has(sha) && store.get(sha).is_err())
                .filter(|sha| store.remove(sha).is_ok())
                .count()
        })
        .await
        .unwrap_or(0)
    }

    async fn run_pull(self: Arc<Self>, a: String) -> Result<()> {
        let origin = self
            .origin
            .clone()
            .ok_or_else(|| Error::Config("--pull needs --origin".into()))?;
        let manifest = self.resolve(&a).await?;
        self.check_revision(&a, &manifest)?;
        self.set(&a, VideoState::Fetching);
        let held = self.held(&a, &manifest, true).await?;
        while origin
            .hold_renditions(&manifest, held.as_deref())
            .await
            .is_err()
        {
            tokio::time::sleep(RETRY).await;
        }
        if self.admit_swarms(&manifest, held.as_deref()).await == Admission::Withdrawn {
            self.withdrawn_at_admission(&a, &manifest).await;
            return Ok(());
        }
        self.set(&a, VideoState::Serving);
        // A deletion by its creator withdraws its mesh swarms too (NFX-02 §6), and a later
        // revision a watch serves here once a later deletion covers it. One older than this
        // revision withdraws only older ones a watch serves here.
        let mut check = tokio::time::interval(self.deletion_check_every);
        self.start_check(&a, Checker::Task);
        let mut cutoff = None;
        let deleted_at = loop {
            check.tick().await;
            if let Some(deleted_at) = self.withdraw_deleted(&manifest, cutoff).await {
                cutoff = Some(deleted_at);
                if deleted_at >= manifest.created_at {
                    break deleted_at;
                }
            }
        };
        self.set(&a, VideoState::Deleted);
        self.keep_withdrawing(&manifest, Some(deleted_at), Checker::Task)
            .await;
        Ok(())
    }
}

/// Stops answering lookups for a video when its seeding ends, however it ends.
struct Answering(Option<Answerer>, String);

impl Drop for Answering {
    fn drop(&mut self) {
        if let Some(lookup) = &self.0 {
            lookup.forget(&self.1);
        }
    }
}

impl Daemon {
    pub async fn start(cfg: Config) -> Result<Self> {
        let all: Vec<&String> = cfg.seed.iter().chain(&cfg.fetch).chain(&cfg.pull).collect();
        let mut by_namespace: BTreeMap<String, (Namespace, Vec<String>)> = BTreeMap::new();
        for a in &all {
            let (_, video) = parse_a_tag(a)?;
            by_namespace
                .entry(video.namespace().to_string())
                .or_insert_with(|| (video.namespace().clone(), vec![]));
        }
        for a in cfg.fetch.iter().chain(&cfg.pull) {
            let (_, video) = parse_a_tag(a)?;
            if let Some((_, watched)) = by_namespace.get_mut(&video.namespace().to_string()) {
                watched.push(a.clone());
            }
        }
        check_renditions(&cfg)?;
        check_revisions(&cfg)?;
        if cfg.keys.is_none() && !(cfg.seed.is_empty() && cfg.fetch.is_empty()) {
            return Err(Error::Config("--seed and --fetch need --key".into()));
        }
        if cfg.relay_only && cfg.iroh_relays.is_empty() {
            return Err(Error::Config("--relay-only needs --iroh-relay".into()));
        }
        // CA roots for relays that are not there would trust nothing in particular.
        if !cfg.iroh_relay_cas.is_empty() && cfg.iroh_relays.is_empty() {
            return Err(Error::Config("--iroh-relay-ca needs --iroh-relay".into()));
        }
        check_iroh_addrs(&cfg)?;
        // The allow-list governs the embedded relay; without one it would govern nothing.
        if !cfg.allow_creators.is_empty() && cfg.embed_relay.is_none() {
            return Err(Error::Config("--allow-creator needs --embed-relay".into()));
        }
        if cfg.embed_relay_mesh && cfg.embed_relay.is_none() {
            return Err(Error::Config(
                "--embed-relay-mesh needs --embed-relay".into(),
            ));
        }
        if cfg.embed_relay_stun_ads && cfg.embed_relay.is_none() {
            return Err(Error::Config(
                "--embed-relay-stun-ads needs --embed-relay".into(),
            ));
        }
        if cfg.embed_relay_lookup && cfg.embed_relay.is_none() {
            return Err(Error::Config(
                "--embed-relay-lookup needs --embed-relay".into(),
            ));
        }
        if let Some(port) = cfg.embed_relay_stun_port {
            if cfg.embed_relay.is_none() {
                return Err(Error::Config(
                    "--embed-relay-stun-port needs --embed-relay".into(),
                ));
            }
            // A client never asks a port below 1024 (NFX-10 §1), so naming one does nothing.
            if port < nfx_proto::stun::MIN_PORT {
                return Err(Error::Config(format!(
                    "--embed-relay-stun-port {port}: not 1024 to 65535"
                )));
            }
        }
        if cfg.relay_only && (cfg.gossip || !cfg.gossip_peers.is_empty()) {
            return Err(Error::Config(
                "--gossip, --gossip-peer: a relay-only node does not gossip".into(),
            ));
        }
        if cfg.bridge.is_some() && cfg.embed_tracker.is_none() {
            return Err(Error::Config("--bridge needs --embed-tracker".into()));
        }
        if let Some(public) = cfg.bridge_public {
            if cfg.bridge.is_none() {
                return Err(Error::Config("--bridge-public needs --bridge".into()));
            }
            if !dialable(public) {
                return Err(Error::Config(format!(
                    "--bridge-public {public}: not an address a browser can dial"
                )));
            }
        }
        if let Some(n) = cfg.bridge_max_peers {
            if cfg.bridge.is_none() {
                return Err(Error::Config("--bridge-max-peers needs --bridge".into()));
            }
            if !(1..=MAX_PEERS_LIMIT).contains(&n) {
                return Err(Error::Config(format!(
                    "--bridge-max-peers {n}: not 1 to {MAX_PEERS_LIMIT}"
                )));
            }
        }
        if let Some(url) = &cfg.tracker_public_url {
            if cfg.bridge.is_none() {
                return Err(Error::Config("--tracker-url needs --bridge".into()));
            }
            // Browsers dial it: wss://, or ws:// on loopback for tests (as the player).
            let loopback = ["ws://localhost", "ws://127.0.0.1", "ws://[::1]"]
                .iter()
                .any(|p| url.starts_with(p) && url[p.len()..].starts_with([':', '/']));
            if !(url.starts_with("wss://") || loopback) || url.contains(['?', '#', '@', ' ']) {
                return Err(Error::Config(format!(
                    "--tracker-url {url}: not a wss:// URL"
                )));
            }
        }
        if let Some(public) = cfg.stun_public {
            if cfg.stun.is_none() {
                return Err(Error::Config("--stun-public needs --stun".into()));
            }
            // As every reader will check it (NFX-10 §1): an address readers refuse would make
            // them refuse every beacon, other endpoints and all.
            if !dialable(public) || !nfx_proto::beacon::is_stun_addr(&public.to_string()) {
                return Err(Error::Config(format!(
                    "--stun-public {public}: not an address a browser can reach"
                )));
            }
        }
        check_mesh(&cfg)?;
        if !cfg.gossip && !cfg.gossip_peers.is_empty() {
            return Err(Error::Config("--gossip-peer needs --gossip".into()));
        }
        // A peer with no address this node may dial would be dropped silently at every join.
        if let Some(p) = cfg.gossip_peers.iter().find(|p| {
            !p.addrs.iter().any(|t| match t {
                iroh::TransportAddr::Ip(_) => true,
                iroh::TransportAddr::Relay(url) => cfg.iroh_relays.contains(url),
                _ => false,
            })
        }) {
            return Err(Error::Config(format!(
                "--gossip-peer {}: no direct address, and no relay among --iroh-relay",
                p.id
            )));
        }
        if !cfg.pull.is_empty() && cfg.origin.is_none() && !cfg.internal_origin {
            return Err(Error::Config("--pull needs --origin".into()));
        }
        if let Some(key) = cfg
            .rating_root
            .iter()
            .chain(&cfg.rating_trusted)
            .find(|k| !is_x_only(k))
        {
            return Err(Error::Config(format!(
                "rating key {key}: not 64 lowercase hex"
            )));
        }
        if cfg.rating_root.is_none() && !cfg.rating_trusted.is_empty() {
            return Err(Error::Config("--rating-trusted needs --rating-root".into()));
        }
        if cfg.rating_root.is_some() && cfg.general_relays.is_empty() {
            return Err(Error::Config("--rating-root needs --general-relay".into()));
        }
        if cfg.rating_root.is_none() && !cfg.general_relays.is_empty() {
            return Err(Error::Config("--general-relay needs --rating-root".into()));
        }
        if let Some(url) = &cfg.https_url {
            // Checked the way every reader will check it (NFX-03 §4): a bad URL would
            // otherwise make every beacon fail, every minute, forever.
            let probe = BeaconContent {
                v: 1,
                video: nfx_proto::namespace::VideoAddr::parse("nfx:mainnet:1:https-url-probe")?,
                endpoints: vec![Endpoint::Https {
                    url: url.clone(),
                    renditions: vec![],
                }],
                skipped: vec![],
                chunks: Chunks::All,
                price_hint: 0,
                accepts_mints: vec![],
                free: true,
            };
            let json: serde_json::Value = serde_json::from_str(&probe.to_content())
                .map_err(|e| Error::Config(e.to_string()))?;
            let parsed = BeaconContent::from_json(&json)
                .map_err(|e| Error::Config(format!("--https-url {url}: {e}")))?;
            if parsed.endpoints.is_empty() {
                return Err(Error::Config(format!(
                    "--https-url {url}: not an https URL"
                )));
            }
        }

        let mut tasks = StartTasks::default();
        // Bound now, so a taken port fails the start; served from the end of it.
        let stun_socket = match cfg.stun {
            None => None,
            Some(addr) => Some(tokio::net::UdpSocket::bind(addr).await?),
        };
        let stun_addr = stun_socket.as_ref().map(|s| s.local_addr()).transpose()?;
        // Without --stun-public, the bound address is announced only if it is public: a
        // loopback or private one would mean nothing to readers and tell them about the host.
        let stun_public = cfg.stun_public.or_else(|| {
            stun_addr.filter(|a| {
                nfx_node::node::is_public(a) && nfx_proto::beacon::is_stun_addr(&a.to_string())
            })
        });
        let (tracker, tracker_url) = match cfg.embed_tracker {
            None => (None, None),
            Some(addr) => {
                let listener = tokio::net::TcpListener::bind(addr).await?;
                let mut local = listener.local_addr()?;
                if local.ip().is_unspecified() {
                    local.set_ip(std::net::Ipv4Addr::LOCALHOST.into());
                }
                let tracker = Arc::new(Tracker::new());
                tasks.push(tokio::spawn(tracker.clone().serve(listener)));
                (Some(tracker), Some(format!("ws://{local}")))
            }
        };
        let mut relays = cfg.relays.clone();
        let (embedded, relay_url) = match cfg.embed_relay {
            None => (None, None),
            Some(addr) => {
                let namespaces: Vec<Namespace> = if cfg.namespaces.is_empty() {
                    by_namespace.values().map(|(ns, _)| ns.clone()).collect()
                } else {
                    cfg.namespaces.clone()
                };
                if namespaces.is_empty() {
                    return Err(Error::Config(
                        "the embedded relay needs --namespace or a video".into(),
                    ));
                }
                let listener = tokio::net::TcpListener::bind(addr).await?;
                let mut local = listener.local_addr()?;
                if local.ip().is_unspecified() {
                    local.set_ip(std::net::Ipv4Addr::LOCALHOST.into());
                }
                let creators = (!cfg.allow_creators.is_empty()).then_some(&cfg.allow_creators[..]);
                let may = MayAdmit {
                    mesh_signaling: cfg.embed_relay_mesh,
                    stun_announcements: cfg.embed_relay_stun_ads,
                    seeder_lookup: cfg.embed_relay_lookup,
                };
                let allow_err =
                    |e: nfx_node::NodeError| Error::Config(format!("--allow-creator: {e}"));
                // Only an explicit --state keeps manifests: the default one lives in the store.
                let relay = match &cfg.state {
                    Some(state) => {
                        let dir = state.join("relay-manifests");
                        let (relay, reload) =
                            ScopedRelay::admitting_persisted(&namespaces, creators, may, &dir)
                                .await
                                .map_err(allow_err)?;
                        crate::status!("nutflixd: embedded relay: {reload}");
                        for note in &reload.notes {
                            crate::status!("nutflixd: embedded relay: {note}");
                        }
                        relay
                    }
                    None => {
                        ScopedRelay::admitting(&namespaces, creators, may).map_err(allow_err)?
                    }
                };
                // The operator's word that this host answers STUN there (NFX-04 §3).
                let relay = Arc::new(match cfg.embed_relay_stun_port {
                    Some(port) => relay
                        .with_stun_port(port)
                        .map_err(|e| Error::Config(format!("--embed-relay-stun-port: {e}")))?,
                    None => relay,
                });
                tasks.push(tokio::spawn(relay.clone().serve(listener)));
                let url = format!("ws://{local}");
                // The host speaks to its own relay through the same door (NFX-04 §7).
                relays.push(url.clone());
                (Some(relay), Some(url))
            }
        };

        let state = cfg
            .state
            .clone()
            .unwrap_or_else(|| default_state(&cfg.store));
        std::fs::create_dir_all(state.join("iroh-blobs"))?;
        let node = Arc::new(
            Node::spawn(NodeConfig {
                relays: cfg.iroh_relays.clone(),
                relay_only: cfg.relay_only,
                relay_cas: cfg.iroh_relay_cas.clone(),
                blobs_dir: Some(state.join("iroh-blobs")),
                no_portmapper: cfg.no_portmapper,
                public_addrs_only: cfg.public_addrs_only,
                // A viewer that seeds what it watches; an operator's seeder (`nutflixd run`) keeps
                // one endpoint.
                fetch_apart: cfg.seed_watched || cfg.keep_on_request,
                bind_addr: cfg.iroh_bind,
                external_addrs: cfg.iroh_external.clone(),
                ..NodeConfig::default()
            })
            .await?,
        );
        // An iroh relay is extra reachability, never a requirement. A node with an external
        // address seeds at once; any other waits at most RELAY_WAIT for one, so that its first
        // beacons name it, then seeds without it. Beacons name it whenever it connects.
        let (relay_status, relay_wait) = watch::channel(None);
        if !cfg.iroh_relays.is_empty()
            && cfg.iroh_external.is_empty()
            && node.online(CONNECT_TIMEOUT).await.is_err()
        {
            let relays = cfg
                .iroh_relays
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(", ");
            relay_status.send_replace(Some(format!(
                "iroh relay {relays} not reached in {} s; seeding without it in {} s at most",
                CONNECT_TIMEOUT.as_secs(),
                RELAY_WAIT.saturating_sub(CONNECT_TIMEOUT).as_secs()
            )));
            tasks.push(tokio::spawn(come_online(
                node.clone(),
                relay_status,
                relays,
            )));
        }
        let share = Arc::new(RelayShare::new(Duration::from_secs(BEACON_TTL / 2), []));
        let lookup = match &cfg.keys {
            Some(keys) if !cfg.no_lookup && !relays.is_empty() => Some(
                Answerer::start(&relays, keys.secret_key().to_secret_bytes(), share.clone())
                    .await?,
            ),
            _ => None,
        };
        let classes = RelayClasses::new(cfg.relay_classifier.clone());
        // An embedded relay on every interface is reached here at loopback, but anyone who can
        // reach the host reads it: it hears what a public relay hears.
        if let (Some(url), Some(bind)) = (&relay_url, cfg.embed_relay)
            && bind.ip().is_unspecified()
        {
            classes.pin_public(url);
        }
        let relays = Arc::new(Relays::connect_with(&relays, CONNECT_TIMEOUT, classes).await?);
        let store = Arc::new(FsStore::open(&cfg.store)?);
        let pull = Arc::new(SwarmPull::new(node.clone()));
        let bridge = match (cfg.bridge, &tracker) {
            (Some(addr), Some(tracker)) => {
                let bridge_cfg = BridgeConfig {
                    public: cfg.bridge_public,
                    max_peers: cfg.bridge_max_peers.unwrap_or(nfx_node::bridge::MAX_PEERS),
                    ..BridgeConfig::new(addr)
                };
                Some(Arc::new(
                    Bridge::start_with(tracker, store.clone(), bridge_cfg)
                        .await
                        .map_err(|e| Error::Config(format!("--bridge: {e}")))?,
                ))
            }
            _ => None,
        };
        let bridge_addr = bridge.as_ref().map(|b| b.local_addr());
        let bridge_public = bridge.as_ref().map(|b| b.public_addr());
        let mesh = if cfg.mesh_relays.is_empty() {
            None
        } else {
            let mesh_cfg = MeshConfig {
                stun: cfg.mesh_stun.clone(),
                max_peers: cfg.mesh_max_peers.unwrap_or(nfx_node::mesh::MAX_PEERS),
                // As iroh's: a node that may ask the gateway for a port asks for this one too.
                portmapper: !cfg.no_portmapper,
                bind: cfg.mesh_bind.unwrap_or(MeshConfig::new(vec![]).bind),
                public: cfg.mesh_public,
                stun_from_nostr: !cfg.no_mesh_stun_from_nostr,
                ..MeshConfig::new(cfg.mesh_relays.clone())
            };
            Some(Arc::new(
                Mesh::start(store.clone(), mesh_cfg)
                    .await
                    .map_err(|e| Error::Config(format!("the mesh endpoint: {e}")))?,
            ))
        };
        let mesh_addr = mesh.as_ref().map(|m| m.local_addr());
        let mesh_public = mesh.as_ref().and_then(|m| m.public_addr());
        let mesh_session = mesh.as_ref().map(|m| m.session_key().to_owned());

        let (origin, origin_addr) = match cfg.origin {
            None if cfg.internal_origin => (
                Some(Arc::new(Origin::new(store.clone(), Some(pull.clone())))),
                None,
            ),
            None => (None, None),
            Some(addr) => {
                let listener = tokio::net::TcpListener::bind(addr).await?;
                let local = listener.local_addr()?;
                let origin = Arc::new(Origin::new(store.clone(), Some(pull.clone())));
                tasks.push(tokio::spawn(serve(origin.clone(), listener)));
                (Some(origin), Some(local))
            }
        };

        let state = Arc::new(Mutex::new(BTreeMap::new()));
        let (kept_tx, kept_rx) = mpsc::unbounded_channel();
        let shared = Arc::new(Shared {
            node: node.clone(),
            relays: relays.clone(),
            store,
            keys: cfg.keys.clone(),
            pull: pull.clone(),
            origin,
            https_url: cfg.https_url.clone(),
            bridge,
            mesh,
            tracker_public_url: cfg.tracker_public_url.clone(),
            stun_public,
            web: WebSwarms::default(),
            renditions: cfg.renditions.clone(),
            revisions: cfg.revisions.clone(),
            lookup: lookup.clone(),
            share,
            deletion_check_every: cfg
                .deletion_check_every
                .unwrap_or(DELETION_CHECK_EVERY)
                .max(Duration::from_millis(100)),
            gossip: cfg.gossip,
            gossip_peers: cfg.gossip_peers.clone(),
            tracker,
            own: cfg.keys.as_ref().map(|k| k.public_key().to_hex()),
            state: state.clone(),
            manifests: Mutex::new(BTreeMap::new()),
            relay_wait,
            deletion_checks: Mutex::new(BTreeMap::new()),
            admissions: tokio::sync::RwLock::new(()),
            kept: kept_tx,
            #[cfg(test)]
            check_runs: Arc::default(),
        });
        tasks.push(tokio::spawn(shared.clone().check_kept(kept_rx)));

        // Beacons for everything we fetch or pull feed the pull sources, while it is not
        // released ([`learn_watched`]).
        let own = cfg.keys.as_ref().map(|k| k.public_key().to_hex());
        let watching: Arc<Mutex<BTreeSet<String>>> = Arc::new(Mutex::new(
            cfg.fetch.iter().chain(&cfg.pull).cloned().collect(),
        ));
        let mut rated: BTreeSet<String> = cfg.namespaces.iter().map(ToString::to_string).collect();
        rated.extend(by_namespace.keys().cloned());
        for (namespace, watched) in by_namespace.into_values() {
            if watched.is_empty() {
                continue;
            }
            let mut watch = relays.watch_beacons(&namespace, &watched).await?;
            let (pull, own, watching) = (pull.clone(), own.clone(), watching.clone());
            tasks.push(tokio::spawn(async move {
                while let Some(beacon) = watch.next().await {
                    learn_watched(&pull, own.as_deref(), &watching, &beacon);
                }
            }));
        }

        if let Some(root) = &cfg.rating_root {
            let general = Relays::connect(&cfg.general_relays, CONNECT_TIMEOUT).await?;
            tasks.push(tokio::spawn(rate_seeders(
                general,
                pull.clone(),
                root.clone(),
                cfg.rating_trusted.clone(),
                rated,
            )));
        }

        type Job = fn(
            Arc<Shared>,
            String,
        )
            -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + Send>>;
        let jobs: [(&Vec<String>, Job); 3] = [
            (&cfg.seed, |s, a| Box::pin(s.run_seed(a))),
            (&cfg.fetch, |s, a| Box::pin(s.run_fetch(a))),
            (&cfg.pull, |s, a| Box::pin(s.run_pull(a))),
        ];
        let mut lives = Lives::default();
        for a in cfg.fetch.iter().chain(&cfg.pull) {
            lives.begin(a);
            if let Some(life) = lives.videos.get_mut(a) {
                life.tasks
                    .push(tokio::spawn(shared.clone().learn_from_swarm(a.clone())));
            }
        }
        for (i, (list, job)) in jobs.into_iter().enumerate() {
            for a in list {
                shared.set(a, VideoState::Resolving);
                let (shared, owned) = (shared.clone(), a.clone());
                let task = tokio::spawn(async move {
                    if let Err(e) = job(shared.clone(), owned.clone()).await {
                        shared.set(&owned, VideoState::Failed(e.to_string()));
                    }
                });
                lives.begin(a);
                let Some(life) = lives.videos.get_mut(a) else {
                    continue;
                };
                // `seed` and `fetch` keep the video; `pull` only serves it.
                if i < 2 {
                    life.kept = Some(Keeping {
                        root: cfg.revisions.get(a).cloned(),
                        job: task,
                    });
                } else {
                    life.tasks.push(task);
                }
            }
        }

        if let Some(socket) = stun_socket {
            tasks.push(tokio::spawn(crate::stun::serve(
                socket,
                crate::stun::Limits::default(),
            )));
        }

        Ok(Self {
            node,
            relays,
            embedded,
            relay_url,
            tracker_url,
            bridge_addr,
            bridge_public,
            stun_addr,
            stun_public,
            mesh_addr,
            mesh_public,
            mesh_session,
            origin_addr,
            state,
            shared,
            own,
            tasks: Mutex::new(Some(tasks.started())),
            watching,
            seed_watched: cfg.seed_watched,
            keep_on_request: cfg.keep_on_request,
            lives: Arc::new(Mutex::new(lives)),
            letting_go: tokio::sync::Mutex::new(()),
            handled: Arc::new(Mutex::new(
                cfg.seed
                    .iter()
                    .chain(&cfg.fetch)
                    .chain(&cfg.pull)
                    .cloned()
                    .collect(),
            )),
        })
    }

    /// The seeders currently known for a video (`a` tag), from beacons and gossip.
    #[must_use]
    pub fn sources(&self, a: &str) -> Vec<String> {
        self.shared.pull.sources(a)
    }

    /// The origin (TCP or internal), when there is one.
    #[must_use]
    pub fn origin(&self) -> Option<Arc<Origin>> {
        self.shared.origin.clone()
    }

    /// Run `task` until it ends or [`Daemon::shutdown`] stops it. Once shutdown has started, it is
    /// dropped, never run: under the lock shutdown takes the tasks with, so it either stops a task
    /// or none starts. Whether it runs.
    fn spawn(&self, task: impl std::future::Future<Output = ()> + Send + 'static) -> bool {
        let mut tasks = self.tasks.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(tasks) = tasks.as_mut() else {
            return false;
        };
        // Every watch spawns one (its admission): those done are dropped, not kept for shutdown.
        tasks.retain(|t| !t.is_finished());
        tasks.push(tokio::spawn(task));
        true
    }

    /// Run a task of the video `a`'s life `generation`: [`Daemon::release`] stops it, as
    /// shutdown does. Refused (dropped, never run) once that life has ended. Whether it runs.
    fn spawn_for(
        &self,
        a: &str,
        generation: u64,
        task: impl std::future::Future<Output = ()> + Send + 'static,
    ) -> bool {
        let mut lives = self.lives.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(life) = lives.current(a, generation) else {
            return false;
        };
        life.tasks.retain(|t| !t.is_finished());
        life.tasks.push(tokio::spawn(task));
        true
    }

    /// Watch a video, as a viewer: learn seeders from its beacons, resolve its manifest,
    /// and hold it on the origin, so playback can start while misses are pulled on demand.
    /// With `seed_watched` (and a key) it is then fetched whole in the background and
    /// seeded, at once or, with `keep_on_request`, when [`Daemon::keep`] says so; otherwise
    /// it is only served here and never announced. Returns the manifest once the origin
    /// holds it and its swarms are admitted, or an error after `timeout`; an admission under
    /// way then goes on, its deletions checked, until [`Daemon::shutdown`] (or a
    /// [`Daemon::release`] withdraws what it admitted), and leaves the video's state as it would
    /// have (a plain watch's video served). An error too when the revision it resolved turns out
    /// withdrawn by a deletion by the time it is admitted (NFX-02 §6): nothing of it is served.
    /// Once shutdown has started, nothing more is admitted. Watching twice is harmless. A watch
    /// that a [`Daemon::release`] of the video overtakes commits nothing: it lets go of what it
    /// held and fails.
    pub async fn watch(&self, a: &str, timeout: Duration) -> Result<Verified<Manifest>> {
        let origin = self
            .shared
            .origin
            .clone()
            .ok_or_else(|| Error::Config("watching needs an origin".into()))?;
        let (_, video) = parse_a_tag(a)?;
        let deadline = tokio::time::Instant::now() + timeout;
        let late = || Error::Config(format!("no seeder served {a} in time"));
        let released = || Error::Config(format!("{a}: released while it was being watched"));
        let shutting_down = || Error::Config(format!("{a}: nutflixd is shutting down"));
        // Why the life this watch began has ended: shutdown, or a release.
        let gone = |closed: bool| if closed { shutting_down() } else { released() };
        let generation = self
            .lives
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .begin(a)
            .ok_or_else(shutting_down)?;
        let watching = |a: &str| {
            self.watching
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .contains(a)
        };
        if !watching(a) {
            // Recorded only once the beacon watch runs: a relay that is down now leaves
            // nothing behind, and the next watch tries again.
            let mut beacons = self
                .relays
                .watch_beacons(video.namespace(), &[a.to_owned()])
                .await?;
            let first = {
                let mut lives = self.lives.lock().unwrap_or_else(PoisonError::into_inner);
                if lives.current(a, generation).is_none() {
                    return Err(gone(lives.closed));
                }
                self.watching
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .insert(a.to_owned())
            };
            if first {
                self.state
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .entry(a.to_owned())
                    .or_insert(VideoState::Resolving);
                let (pull, own) = (self.shared.pull.clone(), self.own.clone());
                let watching = self.watching.clone();
                self.spawn_for(a, generation, async move {
                    while let Some(beacon) = beacons.next().await {
                        learn_watched(&pull, own.as_deref(), &watching, &beacon);
                    }
                });
                self.spawn_for(
                    a,
                    generation,
                    self.shared.clone().learn_from_swarm(a.to_owned()),
                );
            }
        }
        let shared = self.shared.clone();
        let hold = async {
            let manifest = shared.resolve(a).await?;
            shared.resolved(a);
            let held = shared.held(a, &manifest, true).await?;
            while origin
                .hold_renditions(&manifest, held.as_deref())
                .await
                .is_err()
            {
                tokio::time::sleep(RETRY).await;
            }
            Ok::<_, Error>((manifest, held))
        };
        // A release that ends this life meanwhile ends the hold too: with its beacon watch
        // stopped, it would wait for a seeder until `timeout`.
        let (manifest, held) = tokio::select! {
            held = tokio::time::timeout_at(deadline, hold) => held.map_err(|_| late())??,
            () = self.ended(a, generation) => {
                // Shutdown lets go of everything itself.
                if self.closed() {
                    return Err(shutting_down());
                }
                self.overtaken(a).await?;
                return Err(released());
            }
        };
        let root = manifest.root_hex();
        // Committed under the lock a release lets go under: a release that let go of this
        // root since the hold above is undone by holding it again; one that ends this life
        // first leaves this watch nothing to commit.
        let _letting_go = self.letting_go.lock().await;
        if !origin.holds(&root) {
            let again = async {
                while origin
                    .hold_renditions(&manifest, held.as_deref())
                    .await
                    .is_err()
                {
                    tokio::time::sleep(RETRY).await;
                }
            };
            if tokio::time::timeout_at(deadline, again).await.is_err() {
                let _admissions = self.shared.admissions.write().await;
                self.let_go(a, &root).await?;
                return Err(late());
            }
        }
        // What it admits to the mesh or the tracker has its deletions checked (NFX-02 §6): by the
        // address's seed, fetch or pull task once that task's check runs; until then, or with no
        // such task, by a check of the admission's own (one per address). Admitting and starting
        // that check are one task, which this caller's deadline does not cut short: what is
        // admitted while the caller waits is checked though the caller gave up before it was done
        // (a mesh queue that was full), and no registration is left half made. Shutdown stops that
        // task, or, once it has started, none is spawned: nothing is admitted unchecked after it.
        // It is the daemon's task, not the video's life's: a release waits for an admission under
        // way ([`Shared::admissions`]) and then withdraws what it admitted, rather than cut it
        // short, and the task notes nothing for a life a release ended.
        //
        // The task also ends what the watch began with the video's state, so it never stays
        // `Fetching` once admission is done, whether or not this caller still waits: a revision a
        // deletion had withdrawn already (NFX-02 §6; resolved before the deletion and admitted
        // after it) is refused and shown deleted, and nothing of it is checked; a plain watch's
        // video (no full fetch to follow) is served from here, by the first watch that admits one.
        // The full fetch of `seed_watched` starts only for a caller still waiting (below).
        let plain = !(self.seed_watched && shared.keys.is_some());
        let (admitted, done) = tokio::sync::oneshot::channel();
        let spawned = {
            let (shared, manifest, a) = (shared.clone(), manifest.clone(), a.to_owned());
            let (handled, lives, held) = (self.handled.clone(), self.lives.clone(), held.clone());
            self.spawn(async move {
                let admission = shared.admit_swarms(&manifest, held.as_deref()).await;
                {
                    let mut lives = lives.lock().unwrap_or_else(PoisonError::into_inner);
                    if lives.current(&a, generation).is_some() {
                        match admission {
                            Admission::Withdrawn => shared.deleted_while_fetching(&a),
                            Admission::Admitted => {
                                let first = plain
                                    && handled
                                        .lock()
                                        .unwrap_or_else(PoisonError::into_inner)
                                        .insert(a.clone());
                                if first {
                                    shared.set(&a, VideoState::Serving);
                                }
                            }
                        }
                    }
                }
                let _ = admitted.send(admission);
                if admission == Admission::Admitted
                    && shared.withdraws()
                    && shared.start_check(&a, Checker::Watch)
                {
                    shared
                        .keep_withdrawing(&manifest, None, Checker::Watch)
                        .await;
                }
            })
        };
        if !spawned {
            return Err(shutting_down());
        }
        match tokio::time::timeout_at(deadline, done).await {
            Ok(Ok(Admission::Admitted)) => {}
            Ok(Ok(Admission::Withdrawn)) => {
                return Err(Error::Config(format!(
                    "{a}: deleted by its creator (its revision dated {} is withdrawn)",
                    manifest.created_at
                )));
            }
            _ => return Err(late()),
        }
        let committed = {
            let mut lives = self.lives.lock().unwrap_or_else(PoisonError::into_inner);
            match lives.current(a, generation) {
                None => false,
                Some(life) => {
                    life.watched = Some(manifest.clone());
                    // The first watch that plays starts the full fetch (with `keep_on_request`,
                    // only marks it served), whichever watch that is.
                    if !plain {
                        let first = self
                            .handled
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .insert(a.to_owned());
                        if first && life.kept.is_none() {
                            if self.keep_on_request {
                                shared.set(a, VideoState::Serving);
                            } else {
                                life.kept = Some(self.keeping(a, manifest.clone(), held));
                            }
                        }
                    }
                    true
                }
            }
        };
        if !committed {
            if self.closed() {
                return Err(shutting_down());
            }
            self.forget_resolved(a);
            let _admissions = self.shared.admissions.write().await;
            self.let_go(a, &root).await?;
            return Err(released());
        }
        Ok(manifest)
    }

    /// Whether shutdown has begun: no life begins any more.
    fn closed(&self) -> bool {
        self.lives
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .closed
    }

    /// Resolves once the video `a`'s life `generation` has ended: a release, or shutdown.
    async fn ended(&self, a: &str, generation: u64) {
        loop {
            if self
                .lives
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .current(a, generation)
                .is_none()
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    /// Forget the manifest a watch's resolve recorded for `a` once no live video is `a`'s:
    /// what it names is let go of, not held. That manifest, if there was one.
    fn forget_resolved(&self, a: &str) -> Option<Verified<Manifest>> {
        let lives = self.lives.lock().unwrap_or_else(PoisonError::into_inner);
        if lives.videos.contains_key(a) {
            return None;
        }
        self.shared
            .manifests
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(a)
    }

    /// A watch's life ended while it held a revision of `a`: what its resolve found, and
    /// what it may have held of that on the origin, is let go of.
    async fn overtaken(&self, a: &str) -> Result<()> {
        if let Some(manifest) = self.forget_resolved(a) {
            let _letting_go = self.letting_go.lock().await;
            let _admissions = self.shared.admissions.write().await;
            self.let_go(a, &manifest.root_hex()).await?;
        }
        Ok(())
    }

    /// Start fetching `manifest`'s video in the renditions `held` (every one when `None`),
    /// then seeding it: the job of a kept video, bound to that revision.
    fn keeping(&self, a: &str, manifest: Verified<Manifest>, held: Option<Vec<String>>) -> Keeping {
        let root = manifest.root_hex();
        self.shared.set(a, VideoState::Fetching);
        let (shared, owned) = (self.shared.clone(), a.to_owned());
        let job = tokio::spawn(async move {
            if let Err(e) = shared.fetch_and_seed(&owned, &manifest, held).await {
                shared.set(&owned, VideoState::Failed(e.to_string()));
            }
        });
        Keeping {
            root: Some(root),
            job,
        }
    }

    /// Keep a video watched here: fetch it whole in the background, in the renditions
    /// `renditions` (every one when `None`), then seed it, as `seed_watched` does at the first
    /// watch. For a node with `keep_on_request`, whose viewer decides when (NFX-18 §2.1). Only
    /// the revision a watch held on the origin can be kept, and only when it is `root` (the
    /// one the viewer decided on): what is kept follows from what was played, and nothing
    /// else is fetched or seeded in its place. Needs `seed_watched` and a key. Returns
    /// whether it started; a video already kept here at `root` is left as it is. One kept at
    /// another revision is kept at `root` instead: the other revision's job stops, and it is
    /// let go of (unless another video holds it), as by [`Daemon::release`].
    pub async fn keep(&self, a: &str, root: &str, renditions: Option<&[String]>) -> Result<bool> {
        if !self.seed_watched {
            return Err(Error::Config("keeping needs seed_watched".into()));
        }
        if self.shared.keys.is_none() {
            return Err(Error::Config("keeping needs a key".into()));
        }
        let _letting_go = self.letting_go.lock().await;
        let replaced = {
            let mut lives = self.lives.lock().unwrap_or_else(PoisonError::into_inner);
            let watched = if lives.closed {
                None
            } else {
                lives.videos.get_mut(a)
            };
            let Some(life) = watched else {
                return Err(Error::Config(format!("{a}: not watched here")));
            };
            let Some(manifest) = life.watched.clone() else {
                return Err(Error::Config(format!(
                    "{a}: no watch of it has played here"
                )));
            };
            if manifest.root_hex() != root {
                return Err(Error::Config(format!(
                    "{a}: the revision watched here is {}, not {root}",
                    manifest.root_hex()
                )));
            }
            if life
                .kept
                .as_ref()
                .is_some_and(|k| k.root.as_deref().is_none_or(|r| r == root))
            {
                return Ok(false);
            }
            let held = match renditions {
                None => None,
                Some(ids) => {
                    let bytes = self.shared.store.get(root)?;
                    let list = HashList::verify_for(&bytes, &manifest)
                        .map_err(|e| Error::Config(format!("{a}: {e}")))?;
                    held_renditions(&list, ids).map_err(|e| Error::Config(format!("{a}: {e}")))?
                }
            };
            life.kept.replace(self.keeping(a, manifest, held))
        };
        if let Some(old) = replaced {
            // No admission of the old job's is cut short halfway.
            let _admissions = self.shared.admissions.write().await;
            old.job.abort();
            let _ = old.job.await;
            if let Some(old_root) = old.root {
                self.let_go(a, &old_root).await?;
            }
        }
        Ok(true)
    }

    /// Let go of the video `a`, whose hash list is `root`: its life here ends (a watch, keep
    /// or task it began commits nothing more; a later watch begins another), its fetch,
    /// seeding, beacon watch and swarm learner stop (no more beacons, lookup answers or
    /// gossip for it), the seeders learned for it and its state are forgotten, the browser
    /// mesh, the tracker and the bridge leave its swarms (an admission under way first ends;
    /// nothing is noted against it, so a later watch admits it again), the origin serves it no
    /// more and pulls nothing more for it ([`Origin::release`]), and its iroh-blobs tags are
    /// dropped ([`Node::unseed`]), so the next garbage collection frees what no other video
    /// holds. So is any other revision this node held at `a`. A revision another live video
    /// holds (another address whose hash list is the same) stays served and seeded. Its files stay in the store: deleting them is the caller's, which knows
    /// what else it keeps, once this returns. An error when the tags could not be dropped:
    /// calling again retries. Releasing a video this node never had is harmless.
    pub async fn release(&self, a: &str, root: &str) -> Result<()> {
        let life = {
            let mut lives = self.lives.lock().unwrap_or_else(PoisonError::into_inner);
            let life = lives.videos.remove(a);
            // Under the lock watches and keeps commit under: from here on nothing of this life
            // is learned, kept or served afresh.
            self.watching
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(a);
            self.handled
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(a);
            life
        };
        let _letting_go = self.letting_go.lock().await;
        // Its tasks stop between admissions, never halfway through one (a registration left
        // half made would stay), and what was admitted goes below.
        let _admissions = self.shared.admissions.write().await;
        let mut roots = BTreeSet::from([root.to_owned()]);
        let mut manifests = Vec::new();
        if let Some(life) = life {
            let mut tasks = life.tasks;
            if let Some(kept) = life.kept {
                roots.extend(kept.root);
                tasks.push(kept.job);
            }
            for task in &tasks {
                task.abort();
            }
            for task in tasks {
                let _ = task.await;
            }
            manifests.extend(life.watched);
        }
        {
            // Its seed, fetch or pull task checked its deletions; that check stopped with it,
            // and the next watch's admission checks them again. A watch's own check ends by
            // itself once nothing of it is served.
            let mut checks = self
                .shared
                .deletion_checks
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if checks.get(a) == Some(&Checker::Task) {
                checks.remove(a);
            }
        }
        self.shared.pull.forget_video(a);
        manifests.extend(
            self.shared
                .manifests
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(a),
        );
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(a);
        roots.extend(manifests.iter().map(|m| m.root_hex()));
        let mut failed = None;
        for root in &roots {
            if let Err(e) = self.let_go(a, root).await {
                failed = failed.or(Some(e));
            }
        }
        // Every revision of it the browsers were offered, the roots above or not: unless a
        // watch that began since holds it again.
        let relived = self
            .lives
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .videos
            .contains_key(a);
        if !relived {
            self.shared.release_swarms(a, None).await;
        }
        failed.map_or(Ok(()), Err)
    }

    /// Stop serving and seeding the revision of `a` whose hash list is `root`, unless a live
    /// video holds it: `a`'s browser swarms of it, unless `a`'s own life holds it
    /// ([`Shared::release_swarms`]), and the origin's entry and the iroh-blobs tags, unless any
    /// live video does ([`Lives::hold`]). Only with `letting_go` and [`Shared::admissions`]
    /// held: a watch or keep that takes the root up meanwhile waits for it, one that took it up
    /// before is seen holding it, and no admission is under way.
    async fn let_go(&self, a: &str, root: &str) -> Result<()> {
        let (own, any) = {
            let lives = self.lives.lock().unwrap_or_else(PoisonError::into_inner);
            let manifests = self
                .shared
                .manifests
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            (
                lives.holds_for(a, root, &manifests),
                lives.hold(root, &manifests),
            )
        };
        if !own {
            self.shared.release_swarms(a, Some(root)).await;
        }
        if any {
            return Ok(());
        }
        if let Some(origin) = &self.shared.origin {
            origin.release(root).await;
        }
        self.node.unseed(root).await?;
        Ok(())
    }

    /// Each video's state, by `a` tag.
    #[must_use]
    pub fn state(&self) -> BTreeMap<String, VideoState> {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// The embedded tracker, when there is one.
    #[must_use]
    pub fn tracker(&self) -> Option<&Arc<Tracker>> {
        self.shared.tracker.as_ref()
    }

    /// The bridge, when there is one.
    #[must_use]
    pub fn bridge(&self) -> Option<&Arc<Bridge>> {
        self.shared.bridge.as_ref()
    }

    /// The date up to which a deletion withdrew the revisions of manifest address `a` from the
    /// embedded tracker and the bridge (NFX-02 §6), once a deletion check has found one: `None`
    /// before that, and with no tracker.
    #[must_use]
    pub fn deleted_up_to(&self, a: &str) -> Option<u64> {
        self.shared.web.withdrawn_up_to(a)
    }

    #[must_use]
    pub fn node(&self) -> &Node {
        &self.node
    }

    /// What the mesh endpoint is doing, when it runs.
    #[must_use]
    pub fn mesh_status(&self) -> Option<MeshStatus> {
        self.shared.mesh.as_ref().map(|m| m.status())
    }

    /// Stop everything: tasks, the embedded relay, the relay clients and the node, whose
    /// blobs store is released even while a pending call still holds this daemon, so a
    /// new daemon can open the same store at once.
    pub async fn shutdown(&self) {
        // Taken under the lock `spawn` holds: from here on, nothing more is spawned.
        let mut tasks = self
            .tasks
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
            .unwrap_or_default();
        {
            // From here on no life begins and no task is added to one.
            let mut lives = self.lives.lock().unwrap_or_else(PoisonError::into_inner);
            lives.closed = true;
            for life in std::mem::take(&mut lives.videos).into_values() {
                tasks.extend(life.tasks);
                tasks.extend(life.kept.map(|k| k.job));
            }
        }
        for task in &tasks {
            task.abort();
        }
        for task in tasks {
            let _ = task.await;
        }
        // Leave the mesh's rooms first: a `disconnect` to its relays, best effort, 2 s at most.
        if let Some(mesh) = &self.shared.mesh {
            mesh.shutdown().await;
        }
        if let Some(lookup) = &self.shared.lookup {
            lookup.shutdown().await;
        }
        if let Some(relay) = &self.embedded {
            relay.shutdown();
        }
        self.relays.shutdown().await;
        let _ = self.node.close().await;
    }
}

/// [`Config::renditions`], checked before anything starts: each names a video given to seed,
/// fetch or pull, and 1 or more distinct ids, none empty or the reserved `meta`. Whether the
/// video's hash list has them is checked once the list is known.
fn check_renditions(cfg: &Config) -> Result<()> {
    for (a, ids) in &cfg.renditions {
        if !cfg
            .seed
            .iter()
            .chain(&cfg.fetch)
            .chain(&cfg.pull)
            .any(|x| x == a)
        {
            return Err(Error::Config(format!(
                "renditions for {a}: not a video to seed, fetch or pull"
            )));
        }
        if ids.is_empty() {
            return Err(Error::Config(format!("{a}: no rendition named")));
        }
        for (i, id) in ids.iter().enumerate() {
            if id.is_empty() || id == nfx_proto::hashlist::RESERVED_RENDITION_ID {
                return Err(Error::Config(format!("{a}: {id:?} is not a rendition id")));
            }
            if ids[..i].contains(id) {
                return Err(Error::Config(format!("{a}: rendition {id} named twice")));
            }
        }
    }
    Ok(())
}

/// [`Config::revisions`], checked before anything starts: each names a video given to seed,
/// fetch or pull, and a sha256 (64 lowercase hex).
fn check_revisions(cfg: &Config) -> Result<()> {
    for (a, root) in &cfg.revisions {
        if !cfg
            .seed
            .iter()
            .chain(&cfg.fetch)
            .chain(&cfg.pull)
            .any(|x| x == a)
        {
            return Err(Error::Config(format!(
                "revision for {a}: not a video to seed, fetch or pull"
            )));
        }
        if !is_sha256_name(root) {
            return Err(Error::Config(format!(
                "{a}: {root:?} is not a hash list's sha256"
            )));
        }
    }
    Ok(())
}

/// The mesh endpoint's settings (`--mesh-*`), checked before anything binds.
fn check_mesh(cfg: &Config) -> Result<()> {
    use nfx_node::mesh::{MAX_PEERS_LIMIT as MESH_PEERS_LIMIT, MAX_RELAYS, MAX_STUN};
    if cfg.mesh_relays.is_empty() {
        for (set, flag) in [
            (cfg.mesh_bind.is_some(), "--mesh-bind"),
            (!cfg.mesh_stun.is_empty(), "--mesh-stun"),
            (cfg.mesh_max_peers.is_some(), "--mesh-max-peers"),
            (cfg.mesh_public.is_some(), "--mesh-public"),
            (cfg.no_mesh_stun_from_nostr, "--mesh-stun-from-nostr=false"),
        ] {
            if set {
                return Err(Error::Config(format!("{flag} needs --mesh-relay")));
            }
        }
        return Ok(());
    }
    if cfg.relay_only {
        return Err(Error::Config(
            "--mesh-relay: a relay-only node opens no direct UDP".into(),
        ));
    }
    if cfg.mesh_relays.len() > MAX_RELAYS {
        return Err(Error::Config(format!("--mesh-relay: at most {MAX_RELAYS}")));
    }
    for url in &cfg.mesh_relays {
        if let Some(why) = nfx_node::mesh::relay_url_problem(url) {
            return Err(Error::Config(format!("--mesh-relay {url}: {why}")));
        }
    }
    if cfg.mesh_stun.len() > MAX_STUN {
        return Err(Error::Config(format!("--mesh-stun: at most {MAX_STUN}")));
    }
    let v4 = cfg.mesh_bind.is_none_or(|b| b.is_ipv4());
    if let Some(s) = cfg.mesh_stun.iter().find(|s| {
        s.port() == 0 || s.ip().is_unspecified() || s.ip().is_multicast() || s.is_ipv4() != v4
    }) {
        return Err(Error::Config(format!(
            "--mesh-stun {s}: not a unicast address of --mesh-bind's family"
        )));
    }
    if let Some(n) = cfg.mesh_max_peers
        && !(1..=MESH_PEERS_LIMIT).contains(&n)
    {
        return Err(Error::Config(format!(
            "--mesh-max-peers {n}: not 1 to {MESH_PEERS_LIMIT}"
        )));
    }
    if let Some(public) = cfg.mesh_public {
        // A DNAT forwards to a port it knows: an ephemeral one changes every run, and the
        // address offered would then lead nowhere.
        let Some(bind) = cfg.mesh_bind else {
            return Err(Error::Config(
                "--mesh-public needs --mesh-bind, the address and port the DNAT forwards to".into(),
            ));
        };
        if bind.port() == 0 {
            return Err(Error::Config(format!(
                "--mesh-bind {bind}: port 0 is not a fixed port a DNAT can forward to"
            )));
        }
        // Every peer is told it: one that is not public would only tell them about the host.
        if !nfx_node::node::is_public(&public) {
            return Err(Error::Config(format!(
                "--mesh-public {public}: not a public unicast address with a port"
            )));
        }
        if public.is_ipv4() != bind.is_ipv4() {
            return Err(Error::Config(format!(
                "--mesh-public {public}: not of --mesh-bind's family"
            )));
        }
    }
    Ok(())
}

/// `--iroh-bind` and `--iroh-external`, checked before anything binds.
fn check_iroh_addrs(cfg: &Config) -> Result<()> {
    if cfg.relay_only && (cfg.iroh_bind.is_some() || !cfg.iroh_external.is_empty()) {
        return Err(Error::Config(
            "--iroh-bind, --iroh-external: a relay-only node has no direct address".into(),
        ));
    }
    if let Some(addr) = cfg.iroh_bind
        && addr.port() == 0
    {
        return Err(Error::Config(format!(
            "--iroh-bind {addr}: port 0 is not a fixed port"
        )));
    }
    // An external address points at the bound port; a random one cannot be forwarded.
    if !cfg.iroh_external.is_empty() && cfg.iroh_bind.is_none() {
        return Err(Error::Config("--iroh-external needs --iroh-bind".into()));
    }
    if cfg.iroh_external.len() > nfx_node::node::MAX_EXTERNAL_ADDRS {
        return Err(Error::Config(format!(
            "--iroh-external: at most {} addresses",
            nfx_node::node::MAX_EXTERNAL_ADDRS
        )));
    }
    for addr in &cfg.iroh_external {
        let ip = addr.ip();
        let broadcast = matches!(ip, std::net::IpAddr::V4(v4) if v4.is_broadcast());
        if addr.port() == 0 || ip.is_unspecified() || ip.is_multicast() || broadcast {
            return Err(Error::Config(format!(
                "--iroh-external {addr}: not an address a peer can dial"
            )));
        }
    }
    Ok(())
}

/// Wait for the node's home relay until [`RELAY_WAIT`] has passed since start
/// (`Daemon::start` waited the first [`CONNECT_TIMEOUT`]), then clear `status` so seeding
/// goes ahead, with a warning naming `relays` if none was reached. iroh keeps redialling
/// them meanwhile and after; the beacons name one as soon as it connects.
async fn come_online(node: Arc<Node>, status: watch::Sender<Option<String>>, relays: String) {
    let reached = node
        .online(RELAY_WAIT.saturating_sub(CONNECT_TIMEOUT))
        .await
        .is_ok();
    status.send_replace(None);
    if !reached {
        crate::status!(
            "nutflixd: warning: iroh relay {relays} not reached in {} s; seeding without it \
             (beacons name it once it connects)",
            RELAY_WAIT.as_secs()
        );
        node.endpoint().online().await;
        crate::status!("nutflixd: iroh relay reached; the next beacons name it");
    }
}

fn is_x_only(key: &str) -> bool {
    key.len() == 64 && key.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Keep the pull's seeder scores (NFX-16 §4) current: for every namespace configured or
/// heard in a beacon, fetch the inputs from the general relays and score them, then again
/// after [`RATING_REFRESH`], or after [`RATING_RETRY`] when the fetch failed. A failed
/// fetch keeps the scores already held.
async fn rate_seeders(
    general: Relays,
    pull: Arc<SwarmPull>,
    root: String,
    trusted: Vec<String>,
    configured: std::collections::BTreeSet<String>,
) {
    let mut due: BTreeMap<String, tokio::time::Instant> = BTreeMap::new();
    let mut tick = tokio::time::interval(RATING_TICK);
    loop {
        tick.tick().await;
        let mut namespaces = configured.clone();
        namespaces.extend(pull.namespaces());
        for namespace in namespaces {
            if due
                .get(&namespace)
                .is_some_and(|at| tokio::time::Instant::now() < *at)
            {
                continue;
            }
            let now = unix_now();
            let wait = match general
                .rating_inputs(&root, &trusted, &namespace, now, CONNECT_TIMEOUT)
                .await
            {
                Ok(inputs) => {
                    // Up to MAX_RATING_EVENTS signature checks: off the async workers.
                    let ns = namespace.clone();
                    let scored = tokio::task::spawn_blocking(move || {
                        nfx_proto::rating::score(&inputs.events, &ns, now, &inputs.admitted)
                    })
                    .await;
                    match scored {
                        Ok(scored) => {
                            pull.set_scores(
                                &namespace,
                                scored
                                    .scores
                                    .into_iter()
                                    .map(|(seeder, s)| (seeder, s.score))
                                    .collect(),
                            );
                            RATING_REFRESH
                        }
                        Err(_) => RATING_RETRY,
                    }
                }
                Err(_) => RATING_RETRY,
            };
            due.insert(namespace, tokio::time::Instant::now() + wait);
        }
    }
}

#[cfg(test)]
mod tests {
    use nfx_node::nostr::{sign_deletion, sign_manifest};

    use super::*;
    use crate::web_swarms::tests::revision;

    async fn until(what: &str, ok: impl Fn() -> bool) {
        tokio::time::timeout(Duration::from_secs(30), async {
            while !ok() {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("never: {what}"));
    }

    /// A watch whose caller's deadline passes while it admits a revision (in production a full
    /// mesh queue; here another admission or withdrawal holding the turn) leaves nothing served
    /// unchecked (NFX-02 §6): the admission goes on, and a check of its own withdraws what it
    /// admitted once the creator deletes the video. No seed, fetch or pull task checks it.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_watch_whose_caller_gave_up_while_it_admitted_has_its_deletions_checked() {
        let dir = std::env::temp_dir().join(format!("nutflixd-gave-up-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let creator = Keys::generate();
        let now = unix_now();
        let store = FsStore::open(dir.join("store")).unwrap();
        let (m, _) = revision(
            &store,
            &creator.public_key().to_hex(),
            now - 40,
            &["720p", "360p"],
            "a",
        );
        let daemon = Daemon::start(Config {
            store: dir.join("store"),
            namespaces: vec![m.addr.namespace().clone()],
            internal_origin: true,
            embed_relay: Some("127.0.0.1:0".parse().unwrap()),
            embed_tracker: Some("127.0.0.1:0".parse().unwrap()),
            deletion_check_every: Some(Duration::from_millis(500)),
            ..Config::default()
        })
        .await
        .unwrap();
        let relays = Relays::connect(
            std::slice::from_ref(daemon.relay_url.as_ref().unwrap()),
            Duration::from_secs(10),
        )
        .await
        .unwrap();
        let (ev, m) = sign_manifest(&creator, &m, now - 40).await.unwrap();
        relays.publish(&ev).await.unwrap();
        let a = m.a_tag();
        let tracker = daemon.tracker().unwrap().clone();
        let open = |id: &str| tracker.admits(&m.addr.web_tracker_infohash(id));

        let turn = daemon.shared.web.hold_turn().await;
        let gave_up = daemon.watch(&a, Duration::from_secs(5)).await;
        assert!(gave_up.is_err(), "{gave_up:?}");
        assert!(!open("720p") && !open("360p"), "not admitted yet");
        assert_eq!(daemon.state().get(&a), Some(&VideoState::Fetching));
        drop(turn);
        until("the admission went on", || open("720p") && open("360p")).await;
        // A plain watch's video is served once admitted, though its caller gave up: it is not
        // left showing `Fetching`.
        until("served, not fetching", || {
            daemon.state().get(&a) == Some(&VideoState::Serving)
        })
        .await;

        let del = sign_deletion(&creator, std::slice::from_ref(&a), now - 30)
            .await
            .unwrap();
        relays.publish(&del).await.unwrap();
        until("its check withdrew it", || !open("720p") && !open("360p")).await;
        relays.shutdown().await;
        daemon.shutdown().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A daemon with an embedded relay and tracker, no key and no task, and a client of its relay;
    /// on the relay, a revision of two renditions (720p and 360p) by `creator` dated `at`, its
    /// files in the daemon's store.
    struct Served {
        dir: PathBuf,
        store: FsStore,
        creator: Keys,
        daemon: Daemon,
        relays: Relays,
        m: Verified<Manifest>,
    }

    impl Served {
        async fn start(name: &str, at: u64) -> Self {
            Self::start_keyed(name, at, None).await
        }

        /// The same, the daemon's own key `keys` (to seed with).
        async fn start_keyed(name: &str, at: u64, keys: Option<Keys>) -> Self {
            let dir = std::env::temp_dir().join(format!("nutflixd-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            let creator = Keys::generate();
            let store = FsStore::open(dir.join("store")).unwrap();
            let author = creator.public_key().to_hex();
            let (m, _) = revision(&store, &author, at, &["720p", "360p"], "a");
            let daemon = Daemon::start(Config {
                keys,
                store: dir.join("store"),
                namespaces: vec![m.addr.namespace().clone()],
                internal_origin: true,
                embed_relay: Some("127.0.0.1:0".parse().unwrap()),
                embed_tracker: Some("127.0.0.1:0".parse().unwrap()),
                deletion_check_every: Some(Duration::from_millis(500)),
                ..Config::default()
            })
            .await
            .unwrap();
            let relays = Relays::connect(
                std::slice::from_ref(daemon.relay_url.as_ref().unwrap()),
                Duration::from_secs(10),
            )
            .await
            .unwrap();
            let (ev, m) = sign_manifest(&creator, &m, at).await.unwrap();
            relays.publish(&ev).await.unwrap();
            Self {
                dir,
                store,
                creator,
                daemon,
                relays,
                m,
            }
        }

        /// Whether the tracker admits rendition `id`'s swarm.
        fn open(&self, id: &str) -> bool {
            let tracker = self.daemon.tracker().unwrap();
            tracker.admits(&self.m.addr.web_tracker_infohash(id))
        }

        async fn delete(&self, at: u64) {
            let a = self.m.a_tag();
            let del = sign_deletion(&self.creator, std::slice::from_ref(&a), at)
                .await
                .unwrap();
            self.relays.publish(&del).await.unwrap();
        }
    }

    /// A deletion withdraws the revisions up to its own `created_at` (NFX-02 §6), so one dated 0
    /// withdraws a revision dated 0: a check that has applied no deletion yet takes the first,
    /// whatever its date.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_deletion_dated_zero_withdraws_a_revision_dated_zero() {
        let s = Served::start("dated-zero", 0).await;
        let watched = s.daemon.watch(&s.m.a_tag(), Duration::from_secs(30)).await;
        assert_eq!(watched.unwrap().created_at, 0);
        assert!(s.open("720p") && s.open("360p"), "admitted");
        s.delete(0).await;
        until("its check withdrew it", || {
            !s.open("720p") && !s.open("360p")
        })
        .await;
        s.relays.shutdown().await;
        s.daemon.shutdown().await;
        let _ = std::fs::remove_dir_all(&s.dir);
    }

    /// A watch that holds its revision once shutdown has started admits nothing, and leaves no
    /// task behind to admit it: shutdown took the tasks it stops under the lock a task is spawned
    /// under, and none is spawned after that. The watch is not polled while shutdown runs.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_watch_that_holds_its_revision_after_shutdown_started_admits_nothing() {
        let s = Served::start("after-shutdown", unix_now() - 40).await;
        let a = s.m.a_tag();
        // Its hash list is not in the store yet: the watch finds the manifest, then waits.
        let root = s.m.root_hex();
        let list = s.store.get(&root).unwrap();
        s.store.remove(&root).unwrap();
        let watch = s.daemon.watch(&a, Duration::from_secs(30));
        tokio::pin!(watch);
        let fetching = || s.daemon.state().get(&a) == Some(&VideoState::Fetching);
        tokio::select! {
            r = &mut watch => panic!("held with no hash list: {r:?}"),
            () = until("the watch waits for the hash list", fetching) => {}
        }
        s.daemon.shutdown().await;
        s.store.put(&list).unwrap();
        let after = watch.await;
        // Refused at the spawn, not late: the hold completed, and shutdown turned the admission
        // away.
        let err = after
            .expect_err("nothing admitted after shutdown")
            .to_string();
        assert!(err.contains("nutflixd is shutting down"), "{err}");
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert!(!s.open("720p") && !s.open("360p"), "nothing admitted");
        s.relays.shutdown().await;
        let _ = std::fs::remove_dir_all(&s.dir);
    }

    /// A watch resolves revision A, and a deletion that covers A is recorded before A's hash list
    /// is there to admit (NFX-02 §6): the watch reports the deletion, admits nothing, and leaves
    /// the video shown deleted, not fetching. A later revision at the same address is watched as
    /// before: served.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_watch_of_a_revision_a_deletion_withdrew_meanwhile_reports_the_deletion() {
        let s = Served::start("withdrawn-meanwhile", unix_now() - 40).await;
        let a = s.m.a_tag();
        let root = s.m.root_hex();
        let list = s.store.get(&root).unwrap();
        s.store.remove(&root).unwrap();
        let watch = s.daemon.watch(&a, Duration::from_secs(60));
        tokio::pin!(watch);
        let fetching = || s.daemon.state().get(&a) == Some(&VideoState::Fetching);
        tokio::select! {
            r = &mut watch => panic!("held with no hash list: {r:?}"),
            () = until("the watch waits for the hash list", fetching) => {}
        }
        // The deletion, published and found by a check (here, applied as one would).
        let deleted_at = unix_now() - 30;
        s.delete(deleted_at).await;
        s.daemon.shared.forget_swarms(&a, deleted_at).await;
        s.store.put(&list).unwrap();
        let err = watch.await.expect_err("withdrawn").to_string();
        assert!(err.contains("deleted by its creator"), "{err}");
        assert_eq!(s.daemon.state().get(&a), Some(&VideoState::Deleted));
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert!(!s.open("720p") && !s.open("360p"), "nothing admitted");

        // B, published after the deletion: served.
        let author = s.creator.public_key().to_hex();
        let at = unix_now() - 20;
        let (b, _) = revision(&s.store, &author, at, &["720p", "360p"], "b");
        let (ev, _) = sign_manifest(&s.creator, &b, at).await.unwrap();
        s.relays.publish(&ev).await.unwrap();
        let watched = s.daemon.watch(&a, Duration::from_secs(60)).await.unwrap();
        assert_eq!((watched.created_at, watched.root), (at, b.root));
        assert!(s.open("720p") && s.open("360p"), "B admitted");
        assert_eq!(s.daemon.state().get(&a), Some(&VideoState::Serving));
        s.relays.shutdown().await;
        s.daemon.shutdown().await;
        let _ = std::fs::remove_dir_all(&s.dir);
    }

    /// A pull and a seed of revisions a deletion withdrew while they fetched or held them (NFX-02
    /// §6; applied here as a check would apply it, and not on the relay, so nothing later finds
    /// it) are refused at their admission and stop there: `Deleted`, never `Serving` or
    /// `Seeding`, and the seed publishes no beacon. Each task checks the address's deletions on.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_task_whose_revision_a_deletion_withdrew_meanwhile_stops_at_its_admission() {
        let s =
            Served::start_keyed("task-withdrawn", unix_now() - 40, Some(Keys::generate())).await;
        let a = s.m.a_tag();
        let mut beacons = s
            .relays
            .watch_beacons(s.m.addr.namespace(), std::slice::from_ref(&a))
            .await
            .unwrap();
        s.daemon.shared.forget_swarms(&a, unix_now() - 30).await;
        let deleted = || s.daemon.state().get(&a) == Some(&VideoState::Deleted);

        let pull = tokio::spawn(s.daemon.shared.clone().run_pull(a.clone()));
        until("the pull stopped at its admission", deleted).await;
        assert!(!pull.is_finished(), "its deletions are checked on");

        // A seed imports each rendition's init and segments, and the fixture's playlists name no
        // init: it seeds a revision of the same video between the two, every file of it stored.
        let seeded = {
            use nfx_proto::hashlist::{FileEntry, Rendition, Role};
            let sha = |b: &str| hex::encode(nfx_proto::sha256(b.as_bytes()));
            let entry = |name: String, role: Role, b: &str| FileEntry {
                name,
                role,
                sha256: sha(b),
                size: b.len() as u64,
                dur_ms: None,
            };
            let (mut files, mut renditions) = (Vec::new(), Vec::new());
            for id in ["720p", "360p"] {
                let (init, seg) = (format!("{id} init"), format!("{id} segment, seeded"));
                let text = format!(
                    "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MAP:URI=\"{}.mp4\"\n#EXTINF:2.000,\n{}.m4s\n#EXT-X-ENDLIST\n",
                    sha(&init),
                    sha(&seg)
                );
                for b in [&init, &seg, &text] {
                    s.store.put(b.as_bytes()).unwrap();
                }
                files.push(entry(format!("{id}.m3u8"), Role::Playlist, &text));
                files.push(entry(format!("init-{id}.mp4"), Role::Init, &init));
                files.push(entry(format!("{id}-seg0.m4s"), Role::Segment, &seg));
                renditions.push(Rendition {
                    id: id.into(),
                    playlist: format!("{id}.m3u8"),
                    bandwidth: 1_000_000,
                    codecs: None,
                    resolution: None,
                });
            }
            let list = HashList {
                v: 1,
                video: s.m.addr.to_string(),
                files,
                renditions,
            };
            let bytes = list.render();
            s.store.put(&bytes).unwrap();
            let at = unix_now() - 35;
            let m = Manifest {
                created_at: at,
                published_at: at,
                root: nfx_proto::sha256(&bytes),
                segs: list.files.len() as u64,
                ..(*s.m).clone()
            };
            sign_manifest(&s.creator, &m, at).await.unwrap().1
        };
        s.daemon.shared.set(&a, VideoState::Fetching);
        let (shared, m, at) = (s.daemon.shared.clone(), seeded, a.clone());
        let seed = tokio::spawn(async move { shared.seed_and_announce(&at, &m, None).await });
        until("the seed stopped at its admission", || {
            deleted() || seed.is_finished()
        })
        .await;
        if seed.is_finished() {
            panic!("the seed ended: {:?}", seed.await);
        }
        let beacon = tokio::time::timeout(Duration::from_secs(2), beacons.next()).await;
        assert!(beacon.is_err(), "no beacon names it");
        assert!(!seed.is_finished(), "its deletions are checked on");
        pull.abort();
        seed.abort();
        s.relays.shutdown().await;
        s.daemon.shutdown().await;
        let _ = std::fs::remove_dir_all(&s.dir);
    }

    /// A start that fails after it spawned tasks (here at its last fallible step, the rating
    /// relays) leaves none of them running: they held what it made, and a dropped `JoinHandle`
    /// stops nothing. Seen at the embedded tracker's port, which one of them serves: let go.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_start_that_fails_late_leaves_no_task_running() {
        let dir = std::env::temp_dir().join(format!("nutflixd-late-fail-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let free = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let tracker = free.local_addr().unwrap();
        drop(free);
        let err = Daemon::start(Config {
            store: dir.join("store"),
            embed_tracker: Some(tracker),
            rating_root: Some("a".repeat(64)),
            general_relays: vec!["not a relay".into()],
            ..Config::default()
        })
        .await
        .err()
        .expect("refused")
        .to_string();
        assert!(err.starts_with("relay: "), "{err}");
        until("nothing serves the tracker's port", || {
            std::net::TcpStream::connect(tracker).is_err()
        })
        .await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The tracker is full when a watch admits A (720p, 360p): nothing of A is on it, and with
    /// no bridge or mesh A is not served, so its watch's check ends. A slot freed, another
    /// creator's B (720p, the same video-id) is watched, and 720p's swarm opens for B. B's deletion
    /// leaves that swarm open, as A's hash list names it (NFX-10 §1), and held for A; so A's
    /// deletions are checked again, and A's deletion closes it (NFX-02 §6).
    #[tokio::test(flavor = "multi_thread")]
    async fn a_swarm_kept_open_for_a_revision_left_closes_with_its_deletion() {
        use nfx_proto::hashlist::Rendition;
        let s = Served::start("kept-open", unix_now() - 40).await;
        let tracker = s.daemon.tracker().unwrap().clone();
        let filler = HashList {
            v: 1,
            video: "nfx:testnet:1:filler-video".into(),
            files: vec![],
            renditions: (0..nfx_node::tracker::MAX_ADMITTED)
                .map(|i| Rendition {
                    id: format!("r{i}"),
                    playlist: format!("r{i}.m3u8"),
                    bandwidth: 1,
                    codecs: None,
                    resolution: None,
                })
                .collect(),
        };
        tracker.admit(&filler).unwrap();
        let a = s.m.a_tag();
        s.daemon.watch(&a, Duration::from_secs(60)).await.unwrap();
        assert!(!s.open("720p") && !s.open("360p"), "a full tracker");
        // A's checks started and ended, by count: the watch returns before its admission has
        // started the first, so that it is not noted may only mean it has not started yet.
        let runs = |addr: &str| {
            let runs = s.daemon.shared.check_runs.lock().unwrap();
            runs.get(addr).copied().unwrap_or_default()
        };
        until("A's check started and ended: nothing of A served", || {
            runs(&a) == (1, 1)
        })
        .await;

        let first = nfx_proto::namespace::VideoAddr::parse("nfx:testnet:1:filler-video")
            .unwrap()
            .web_tracker_infohash("r0");
        tracker.withdraw(&[first]);
        let other = Keys::generate();
        let at = unix_now() - 30;
        let (b, _) = revision(&s.store, &other.public_key().to_hex(), at, &["720p"], "b");
        let (ev, b) = sign_manifest(&other, &b, at).await.unwrap();
        s.relays.publish(&ev).await.unwrap();
        let b_a = b.a_tag();
        s.daemon.watch(&b_a, Duration::from_secs(60)).await.unwrap();
        assert!(s.open("720p"), "opened for B");

        let del = sign_deletion(&other, std::slice::from_ref(&b_a), unix_now() - 25)
            .await
            .unwrap();
        s.relays.publish(&del).await.unwrap();
        until("B's check withdrew B", || {
            s.daemon.deleted_up_to(&b_a).is_some()
        })
        .await;
        // The withdrawal is done once its turn is free.
        drop(s.daemon.shared.web.hold_turn().await);
        assert!(s.open("720p"), "A's hash list names it");
        // A check of A's started after B's withdrawal: nothing else starts one (A is not watched
        // again), so it is the one the withdrawal asked for.
        until("A's deletions checked again", || runs(&a).0 == 2).await;
        assert_eq!(runs(&a), (2, 1), "and it goes on");

        s.delete(unix_now() - 10).await;
        until("A's deletion closed 720p", || !s.open("720p")).await;
        s.relays.shutdown().await;
        s.daemon.shutdown().await;
        let _ = std::fs::remove_dir_all(&s.dir);
    }
}
