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
use std::time::{Duration, Instant};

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
use nfx_proto::namespace::{Namespace, VideoAddr};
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
    /// List each file this node puts in the store here, so that a program that deletes files of
    /// a store it shares ([`crate::keep::delete_own_until`]) knows them for its own.
    pub written: Option<Arc<nfx_node::written::Written>>,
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
    /// every rendition is the same as none. One whose video is bound to a revision too
    /// ([`Config::revisions`]) lasts as long as that binding: a release of that revision ends
    /// both.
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
    /// so. A video not named holds whatever revision is current. A binding lasts until that
    /// revision is released ([`Daemon::release`]), and the video's [`Config::renditions`] with
    /// it: the item it bound is over then, and a later [`Daemon::add`] or [`Daemon::seed`] of the
    /// video, or a watch of it, is a new decision.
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
    /// Those of `relays` reached at public addresses only
    /// (`nfx_node::relay_class::RelayClasses::require_public`): the ones set over the control
    /// socket (`docs/nfx/control.md` §4.5). The command line's are not checked.
    pub public_relays: Vec<String>,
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
    /// Given up (why). When only watches and adds asked for it, the next of them looks for it
    /// again.
    Failed(String),
}

/// Why [`Daemon::manifest`], [`Daemon::add`] or [`Daemon::seed`] found or started nothing. No
/// text repeats an address, a key or anything else a caller gave.
#[derive(Debug, thiserror::Error)]
pub enum StartError {
    /// Not a video's address (`38504:<creator>:<namespace>:<video-id>`), or not a revision's
    /// root (64 lowercase hex), or renditions that cannot be held (none, one named twice, or
    /// the reserved `meta`).
    #[error("not a video's address, revision or renditions")]
    Address,
    /// Seeding signs beacons with this node's key, and it has none.
    #[error("keeping needs a key")]
    NoKey,
    /// [`Daemon::shutdown`] has begun.
    #[error("nutflixd is shutting down")]
    ShuttingDown,
    /// The node keeps the video already: at another revision, or as a `seed` or `fetch` item
    /// (one bound to another revision too).
    #[error("kept here already")]
    Kept,
    /// No relay has a current revision of it: none was published, or a deletion withdrew it.
    #[error("no relay has its manifest")]
    NotFound,
    /// Not now: no relay could be asked, or no seeder served its hash list in time.
    #[error("{0}")]
    Unavailable(String),
    /// The video itself breaks NFX-05, whoever serves it: asking again is no use (what is wrong
    /// with it).
    #[error("{0}")]
    Broken(String),
    /// The caller's `admit` refused it ([`Daemon::add`]).
    #[error("refused")]
    Refused,
    /// A [`Daemon::release`] of the video ended the life this began meanwhile.
    #[error("released while it was being started")]
    Released,
}

/// The lock a release lets go under, held ([`Daemon::letting_go`]).
pub struct LettingGo<'a> {
    daemon: &'a Daemon,
    _held: tokio::sync::MutexGuard<'a, ()>,
}

/// What [`Daemon::add`] started: the revision kept, and the bytes it takes once whole, in
/// every rendition ([`crate::keep::kept_files`]).
#[derive(Debug, Clone)]
pub struct Added {
    pub manifest: Verified<Manifest>,
    pub size: u64,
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
    /// [`Shared::admissions`]. Shared with a release's own task ([`LetGo`]).
    letting_go: Arc<tokio::sync::Mutex<()>>,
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
    /// What releases have still to do, by address ([`Leaving`]).
    leaving: BTreeMap<String, Leaving>,
}

/// What releases of an address have still to do ([`Daemon::release`]): the tasks to stop and
/// the roots to let go of. It stays here until done, so that a release cut short (its caller
/// gave up, or a root could not be let go of) is finished by the next release of the address,
/// and shutdown stops the tasks.
#[derive(Default)]
struct Leaving {
    tasks: Vec<JoinHandle<()>>,
    roots: BTreeSet<String>,
    /// A kept job is among the tasks while its life goes on: once it stops, the video that life
    /// watched is served, no longer seeded.
    served: bool,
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
    /// How many watches, adds and seeds are under way in it, each held by an [`UnderWay`]: a
    /// failed add or seed does not end a life another of them uses ([`Daemon::abandon`]).
    under_way: u32,
    /// The add or seed that began it failed while another watch, add or seed was under way in
    /// it, and left ending it to them: the last add or seed in it to fail ends it, if it holds
    /// nothing by then ([`Daemon::abandon`]).
    abandoned: bool,
    /// A watch's admission admitted a revision of it ([`Daemon::watch`]), recorded before that
    /// admission stops being under way, whether or not the watch's caller still waits: as a
    /// watch that played, it holds the life against an add or a seed that fails
    /// ([`Daemon::abandon`]), so what it admitted stays admitted until a release or shutdown.
    admitted: bool,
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
                under_way: 0,
                abandoned: false,
                admitted: false,
            }
        });
        Some(life.generation)
    }

    /// [`Lives::begin`], for a watch, an add or a seed that is under way in that life until
    /// the [`UnderWay`] made from it drops.
    fn enter(&mut self, a: &str) -> Option<u64> {
        let generation = self.begin(a)?;
        if let Some(life) = self.videos.get_mut(a) {
            life.under_way += 1;
        }
        Some(generation)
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

/// A watch, an add or a seed under way in a life ([`Life::under_way`]), from [`Lives::enter`]
/// until it drops. Never dropped with the lock of `lives` held.
struct UnderWay {
    lives: Arc<Mutex<Lives>>,
    a: String,
    generation: u64,
}

impl UnderWay {
    /// Another, for a task that goes on with the same work ([`Daemon::watch`]'s admission).
    fn share(&self) -> Self {
        if let Some(life) = self
            .lives
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .current(&self.a, self.generation)
        {
            life.under_way += 1;
        }
        Self {
            lives: self.lives.clone(),
            a: self.a.clone(),
            generation: self.generation,
        }
    }
}

impl Drop for UnderWay {
    fn drop(&mut self) {
        if let Some(life) = self
            .lives
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .current(&self.a, self.generation)
        {
            life.under_way = life.under_way.saturating_sub(1);
        }
    }
}

/// What letting go of a video needs, apart from the daemon: a release's own task does it to the
/// end though the caller that asked gives up waiting ([`Daemon::release`]).
#[derive(Clone)]
struct LetGo {
    lives: Arc<Mutex<Lives>>,
    shared: Arc<Shared>,
    /// [`Daemon::letting_go`].
    lock: Arc<tokio::sync::Mutex<()>>,
}

impl LetGo {
    /// Do what releases of `a` left to do ([`Leaving`]), taking `letting_go` and then the
    /// admissions (write).
    async fn finish(&self, a: &str) -> Result<()> {
        let _letting_go = self.lock.lock().await;
        let _admissions = self.shared.admissions.write().await;
        self.finish_locked(a).await
    }

    /// [`LetGo::finish`], with `letting_go` and the admissions (write) held: no admission is
    /// under way, so the tasks left to stop stop between two, never halfway through one (a
    /// registration left half made would stay), and what they admitted goes below. With no life
    /// of `a` left, what was learned for it goes too (its seeders, the manifest a watch resolved
    /// and its revision, its state). Then each root left is let go of ([`LetGo::let_go`]); one
    /// that cannot be stays for the next release, and is the error. Last, with no life of `a`
    /// here, every swarm of it the browsers were offered goes.
    async fn finish_locked(&self, a: &str) -> Result<()> {
        let (tasks, served) = {
            let mut lives = self.lives.lock().unwrap_or_else(PoisonError::into_inner);
            let Some(leaving) = lives.leaving.get_mut(a) else {
                return Ok(()); // another release of it did it all
            };
            let tasks = std::mem::take(&mut leaving.tasks);
            for task in &tasks {
                task.abort();
            }
            (tasks, std::mem::take(&mut leaving.served))
        };
        let stopped = !tasks.is_empty();
        for task in tasks {
            let _ = task.await;
        }
        if stopped {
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
        let alive = {
            let mut lives = self.lives.lock().unwrap_or_else(PoisonError::into_inner);
            match lives.videos.get(a).map(|life| life.watched.is_some()) {
                Some(watched) => {
                    if watched && served {
                        self.shared.set(a, VideoState::Serving);
                    }
                    true
                }
                None => {
                    let resolved = self
                        .shared
                        .manifests
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .remove(a);
                    lives
                        .leaving
                        .entry(a.to_owned())
                        .or_default()
                        .roots
                        .extend(resolved.map(|m| m.root_hex()));
                    self.shared
                        .state
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .remove(a);
                    false
                }
            }
        };
        if !alive {
            self.shared.pull.forget_video(a);
        }
        let roots: Vec<String> = self
            .lives
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .leaving
            .get(a)
            .map(|l| l.roots.iter().cloned().collect())
            .unwrap_or_default();
        let mut failed = None;
        for root in roots {
            match self.let_go(a, &root).await {
                Ok(()) => {
                    if let Some(l) = self
                        .lives
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .leaving
                        .get_mut(a)
                    {
                        l.roots.remove(&root);
                    }
                }
                Err(e) => failed = failed.or(Some(e)),
            }
        }
        let relived = {
            let mut lives = self.lives.lock().unwrap_or_else(PoisonError::into_inner);
            if lives
                .leaving
                .get(a)
                .is_some_and(|l| l.tasks.is_empty() && l.roots.is_empty())
            {
                lives.leaving.remove(a);
            }
            lives.videos.contains_key(a)
        };
        // Every revision of it the browsers were offered, the roots above or not: unless a life
        // of it is here, one that goes on or a watch that began since.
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
        #[cfg(test)]
        {
            use std::sync::atomic::Ordering::SeqCst;
            // One fewer to fail, unless none is left: a compare-and-swap loop.
            let failing = &self.shared.fail_unseeds;
            let mut n = failing.load(SeqCst);
            let failed = loop {
                let Some(less) = n.checked_sub(1) else {
                    break false;
                };
                match failing.compare_exchange(n, less, SeqCst, SeqCst) {
                    Ok(_) => break true,
                    Err(now) => n = now,
                }
            };
            if failed {
                return Err(Error::Config("dropping its tags was made to fail".into()));
            }
        }
        self.shared.node.unseed(root).await?;
        Ok(())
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
    /// The only renditions held, by `a` tag ([`Config::renditions`]), until a release of the
    /// revision the video is bound to ([`Shared::revisions`]) ends that binding.
    renditions: Mutex<BTreeMap<String, Vec<String>>>,
    /// The only revision held, by `a` tag ([`Config::revisions`]), until a release of it
    /// ([`Daemon::release`]).
    revisions: Mutex<BTreeMap<String, String>>,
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
    /// How many of the next tag drops a release makes fail ([`LetGo::let_go`]): a test's way to
    /// cut a release short while the node runs on.
    #[cfg(test)]
    fail_unseeds: std::sync::atomic::AtomicU32,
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
    /// Not admitted: the life of the watch that asked had ended by then ([`Daemon::release`]).
    Ended,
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
        let _admitting = self.admissions.read().await;
        self.admit_swarms_locked(manifest, only).await
    }

    /// [`Shared::admit_swarms`], with [`Shared::admissions`] held (read) by the caller.
    async fn admit_swarms_locked(
        &self,
        manifest: &Verified<Manifest>,
        only: Option<&[String]>,
    ) -> Admission {
        if self.tracker.is_none() && self.mesh.is_none() {
            return Admission::Admitted;
        }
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
    /// retried until a seeder serves it): also when the stored one cannot be read (a disk
    /// error, a truncated write), which is deleted and fetched again. A named id the hash list
    /// lacks is a configuration error, reported once rather than retried.
    async fn held(
        &self,
        a: &str,
        manifest: &Verified<Manifest>,
        pull: bool,
    ) -> Result<Option<Vec<String>>> {
        let ids = self
            .renditions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(a)
            .cloned();
        self.held_of(a, manifest, ids.as_deref(), pull).await
    }

    /// [`Shared::held`], of the renditions `ids` (every one when `None`) rather than those
    /// [`Config::renditions`] names.
    async fn held_of(
        &self,
        a: &str,
        manifest: &Verified<Manifest>,
        ids: Option<&[String]>,
        pull: bool,
    ) -> Result<Option<Vec<String>>> {
        let Some(ids) = ids else {
            return Ok(None);
        };
        let root = manifest.root_hex();
        let bytes = loop {
            while pull && !self.store.has(&root) {
                let fetched = self
                    .pull
                    .fetch_renditions(manifest, &*self.store, Some(&[]))
                    .await;
                // A file the list names may have failed after the list itself came in.
                if let Err(e) = fetched
                    && !self.store.has(&root)
                {
                    retry(e).await?;
                }
            }
            match self.store.get(&root) {
                Ok(bytes) => break bytes,
                // It does not match its name: fetched again, as a seed's repair does.
                Err(_) if pull => {
                    let _ = self.store.remove(&root);
                    tokio::time::sleep(RETRY).await;
                }
                Err(e) => return Err(e.into()),
            }
        };
        let list = HashList::verify_for(&bytes, manifest)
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
        // Served in the renditions seeded, unless a watch holds it already: that hold is
        // playback's, of every rendition ([`Daemon::watch`]), and a keep of fewer must not take
        // the others from the player.
        if let Some(origin) = &self.origin
            && !origin.holds(&manifest.root_hex())
        {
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
        match self
            .revisions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(a)
        {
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

    /// The job of a video kept at the revision `root` in the renditions `ids` ([`Daemon::seed`]):
    /// a `fetch` item's, bound to that revision, its renditions given rather than configured.
    async fn run_kept(
        self: Arc<Self>,
        a: String,
        root: String,
        ids: Option<Vec<String>>,
    ) -> Result<()> {
        let manifest = self.resolve(&a).await?;
        if manifest.root_hex() != root {
            return Err(Error::Config(format!(
                "{a}: its creator's current revision ({}) is not the one kept ({root}): \
                 nothing of it is fetched or seeded without a new decision",
                manifest.root_hex()
            )));
        }
        self.set(&a, VideoState::Fetching);
        let held = self.held_of(&a, &manifest, ids.as_deref(), true).await?;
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
                while let Err(e) = self
                    .pull
                    .fetch_renditions(manifest, &*self.store, held.as_deref())
                    .await
                {
                    retry(e).await?;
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
        while let Err(e) = origin.hold_renditions(&manifest, held.as_deref()).await {
            retry(e).await?;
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

/// Waits before a fetch that failed with `e` is tried again: an error when that is no use,
/// because the video itself is refused, whoever serves it.
async fn retry(e: nfx_node::NodeError) -> Result<()> {
    if matches!(e, nfx_node::NodeError::Refused(_)) {
        return Err(e.into());
    }
    tokio::time::sleep(RETRY).await;
    Ok(())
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
        // Refused before anything is opened: with no relay, no video would ever be found. (One
        // that is only seeded waits for its manifest instead, as it always did.)
        if relays.is_empty()
            && by_namespace
                .values()
                .any(|(_, watched)| !watched.is_empty())
        {
            return Err(nfx_node::NodeError::Relay("no relay is given".into()).into());
        }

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
        // A relay set over the control socket is reached at public addresses only, by every
        // client of the node's own.
        let public_only = || {
            let classes = RelayClasses::new(cfg.relay_classifier.clone());
            for url in &cfg.public_relays {
                classes.require_public(url);
            }
            classes
        };
        let lookup = match &cfg.keys {
            Some(keys) if !cfg.no_lookup && !relays.is_empty() => {
                let secret = keys.secret_key().to_secret_bytes();
                Some(if cfg.public_relays.is_empty() {
                    Answerer::start(&relays, secret, share.clone()).await?
                } else {
                    Answerer::start_with(&relays, secret, share.clone(), &public_only()).await?
                })
            }
            _ => None,
        };
        let classes = public_only();
        // An embedded relay on every interface is reached here at loopback, but anyone who can
        // reach the host reads it: it hears what a public relay hears.
        if let (Some(url), Some(bind)) = (&relay_url, cfg.embed_relay)
            && bind.ip().is_unspecified()
        {
            classes.pin_public(url);
        }
        let given = relays.len();
        let relays = Arc::new(Relays::connect_with(&relays, CONNECT_TIMEOUT, classes).await?);
        if given > 0 && relays.connected().await == 0 {
            crate::status!(
                "nutflixd: warning: none of its {given} relays reached in {} s; it keeps trying",
                CONNECT_TIMEOUT.as_secs()
            );
        }
        let mut store = FsStore::open(&cfg.store)?;
        if let Some(written) = &cfg.written {
            store = store.recording(written.clone());
        }
        let store = Arc::new(store);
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
            renditions: Mutex::new(cfg.renditions.clone()),
            revisions: Mutex::new(cfg.revisions.clone()),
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
            #[cfg(test)]
            fail_unseeds: std::sync::atomic::AtomicU32::new(0),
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
            // A relay that cannot be reached now is heard once it can be, as the jobs below find
            // their videos there once they can ([`Shared::resolve`]).
            let mut watch = relays.follow_beacons(&namespace, &watched)?;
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
        // An address given twice, in one list or two, runs once, as the first gave it: a second
        // job would run beside the first, out of its life's reach.
        let mut learning = BTreeSet::new();
        for a in cfg.fetch.iter().chain(&cfg.pull) {
            if !learning.insert(a) {
                continue;
            }
            lives.begin(a);
            if let Some(life) = lives.videos.get_mut(a) {
                life.tasks
                    .push(tokio::spawn(shared.clone().learn_from_swarm(a.clone())));
            }
        }
        let mut given = BTreeSet::new();
        for (i, (list, job)) in jobs.into_iter().enumerate() {
            for a in list {
                if !given.insert(a) {
                    crate::status!("nutflixd: {a} is given more than once; it runs once");
                    continue;
                }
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
            letting_go: Arc::new(tokio::sync::Mutex::new(())),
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
    /// Playback is held in every rendition, whichever ones are seeded ([`Config::renditions`],
    /// [`Daemon::keep`]): a player may switch to any. With `seed_watched` (and a key) it is then
    /// fetched whole in the background and seeded, at once or, with `keep_on_request`, when
    /// [`Daemon::keep`] says so; otherwise it is only served here and never announced. Returns
    /// the manifest once the origin holds it and its swarms are admitted, or an error after
    /// `timeout`; an admission under way then goes on, its deletions checked, until
    /// [`Daemon::shutdown`] (or a [`Daemon::release`] withdraws what it admitted; an add or a seed
    /// of the video that fails, before or after it is admitted, does not), and leaves the
    /// video's state as it would have (a plain watch's video served). An error too when the
    /// revision it resolved turns out withdrawn by a deletion by the time it is admitted (NFX-02
    /// §6): nothing of it is served. And one at once when its hash list breaks NFX-05, whoever
    /// serves it: unless something else here has the video in hand, its state then says so too
    /// ([`VideoState::Failed`]). A watch needs no other file: one that breaks the rules is only
    /// not served. Once shutdown has started, nothing more is admitted. Watching twice is
    /// harmless. A watch that a [`Daemon::release`] of the video overtakes commits nothing: it
    /// lets go of what it held and fails.
    pub async fn watch(&self, a: &str, timeout: Duration) -> Result<Verified<Manifest>> {
        self.watch_from(a, None, timeout).await
    }

    /// [`Daemon::watch`] of the revision `manifest`, resolving nothing: a video a player plays
    /// goes on at the revision it plays after a restart, though its creator published another
    /// since. That revision is what a later [`Daemon::keep`] keeps. No relay need be connected:
    /// its seeders are learned once one is.
    pub async fn resume(
        &self,
        manifest: &Verified<Manifest>,
        timeout: Duration,
    ) -> Result<Verified<Manifest>> {
        self.watch_from(&manifest.a_tag(), Some(manifest.clone()), timeout)
            .await
    }

    /// [`Daemon::watch`] of `a`: of its current revision, or of `given`.
    async fn watch_from(
        &self,
        a: &str,
        given: Option<Verified<Manifest>>,
        timeout: Duration,
    ) -> Result<Verified<Manifest>> {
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
        let (generation, under_way) = self.enter(a).ok_or_else(shutting_down)?;
        let resumed = given.is_some();
        if !self.learn_sources(a, &video, generation, resumed).await? {
            return Err(gone(self.closed()));
        }
        let shared = self.shared.clone();
        let hold = async {
            let manifest = match given {
                // Recorded as a resolve records what it found: the revision this address holds.
                Some(manifest) => {
                    shared
                        .manifests
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .insert(a.to_owned(), manifest.clone());
                    manifest
                }
                None => shared.resolve(a).await?,
            };
            shared.resolved(a);
            let held = shared.held(a, &manifest, true).await?;
            while let Err(e) = origin.hold(&manifest).await {
                retry(e).await?;
            }
            Ok::<_, Error>((manifest, held))
        };
        // A release that ends this life meanwhile ends the hold too: with its beacon watch
        // stopped, it would wait for a seeder until `timeout`.
        let (manifest, held) = tokio::select! {
            held = tokio::time::timeout_at(deadline, hold) => {
                held.map_err(|_| late())?.inspect_err(|e| self.give_up(a, generation, e))?
            }
            () = self.ended(a, generation) => {
                // Shutdown lets go of everything itself.
                if self.closed() {
                    return Err(shutting_down());
                }
                self.overtaken(a, deadline).await?;
                return Err(released());
            }
        };
        let root = manifest.root_hex();
        // Committed under the lock a release lets go under, waited for no longer than the
        // deadline. Under it, a watch whose life a release ended commits nothing and lets go
        // of what it held; one whose root a release let go of since the hold above holds it
        // again.
        let Ok(_letting_go) = tokio::time::timeout_at(deadline, self.letting_go.lock()).await
        else {
            // What it held stays its life's, as when the hold above times out. A life a release
            // ended meanwhile has it let go of by a task of its own, which waits for the lock.
            let ended = {
                let mut lives = self.lives.lock().unwrap_or_else(PoisonError::into_inner);
                !lives.closed && lives.current(a, generation).is_none()
            };
            if ended {
                self.let_go_later(a, root);
            }
            return Err(late());
        };
        let ended = {
            let mut lives = self.lives.lock().unwrap_or_else(PoisonError::into_inner);
            lives
                .current(a, generation)
                .is_none()
                .then_some(lives.closed)
        };
        if let Some(closed) = ended {
            if closed {
                return Err(shutting_down());
            }
            // Released since the hold: nothing is held again or admitted.
            self.forget_resolved(a);
            let _admissions = self.shared.admissions.write().await;
            self.let_go(a, &root).await?;
            return Err(released());
        }
        if !origin.holds(&root) {
            let again = async {
                while origin.hold(&manifest).await.is_err() {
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
        // short. The task looks at the life under the admissions' lock, before it registers
        // anything: one a release ended first (the task waited for its turn meanwhile) admits
        // nothing and notes nothing.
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
            // The admission is under way in the life too, though this caller gives up, until it
            // is decided.
            let deciding = under_way.share();
            self.spawn(async move {
                let admission = {
                    let _admitting = shared.admissions.read().await;
                    let live = lives
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .current(&a, generation)
                        .is_some();
                    if live {
                        shared.admit_swarms_locked(&manifest, held.as_deref()).await
                    } else {
                        Admission::Ended
                    }
                };
                {
                    let mut lives = lives.lock().unwrap_or_else(PoisonError::into_inner);
                    if let Some(life) = lives.current(&a, generation) {
                        match admission {
                            Admission::Withdrawn => shared.deleted_while_fetching(&a),
                            Admission::Admitted => {
                                // The life holds what was admitted before this admission stops
                                // being under way (`deciding`, below): an add or seed that fails
                                // after it never finds the life empty, whether this caller still
                                // waits to commit or gave up.
                                life.admitted = true;
                                let first = plain
                                    && handled
                                        .lock()
                                        .unwrap_or_else(PoisonError::into_inner)
                                        .insert(a.clone());
                                if first {
                                    shared.set(&a, VideoState::Serving);
                                }
                            }
                            Admission::Ended => {}
                        }
                    }
                }
                drop(deciding);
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
            // A life that ended first admitted nothing: the commit below finds it ended.
            Ok(Ok(Admission::Admitted | Admission::Ended)) => {}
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

    /// Learn the seeders of the video `a` (at `video`) for its life `generation`: from its
    /// beacons, on a subscription of its own, and from its gossip swarm, as long as that life
    /// lasts. Nothing more when they are learned already (a start's `fetch` or `pull` item, or
    /// an earlier watch). Recorded only once the beacon watch runs: with no relay connected it
    /// leaves nothing behind (the error), and the next call tries again; but a video `resumed`
    /// has its manifest, so its watch runs and hears each relay once it is connected. `false`
    /// when that life has ended meanwhile.
    async fn learn_sources(
        &self,
        a: &str,
        video: &VideoAddr,
        generation: u64,
        resumed: bool,
    ) -> Result<bool> {
        let watching = |a: &str| {
            self.watching
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .contains(a)
        };
        // What was wrong with it may be put right since, by another revision.
        self.turn(a, generation, |s| {
            matches!(s, VideoState::Failed(_)).then_some(VideoState::Resolving)
        });
        if watching(a) {
            return Ok(true);
        }
        let (relays, of) = (&self.relays, [a.to_owned()]);
        let mut beacons = if resumed {
            relays.follow_beacons(video.namespace(), &of)?
        } else {
            relays.watch_beacons(video.namespace(), &of).await?
        };
        let first = {
            let mut lives = self.lives.lock().unwrap_or_else(PoisonError::into_inner);
            if lives.current(a, generation).is_none() {
                return Ok(false);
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
        Ok(true)
    }

    /// A watch or an add in `a`'s life `generation` found that it cannot be had here, whoever
    /// serves it (`why`): it is fetched no more, and its state says so ([`Daemon::turn`]).
    fn give_up(&self, a: &str, generation: u64, why: &impl std::fmt::Display) {
        self.turn(a, generation, |s| {
            (*s == VideoState::Fetching).then(|| VideoState::Failed(why.to_string()))
        });
    }

    /// Change `a`'s state to what `next` makes of it, if anything, as long as its life
    /// `generation` goes on and only watches and adds under way ask for the video. One that a job
    /// or a watch that played has in hand ([`Daemon::handled`]) has the state those give it.
    fn turn(&self, a: &str, generation: u64, next: impl FnOnce(&VideoState) -> Option<VideoState>) {
        let mut lives = self.lives.lock().unwrap_or_else(PoisonError::into_inner);
        let handled = self.handled.lock().unwrap_or_else(PoisonError::into_inner);
        if lives.current(a, generation).is_none() || handled.contains(a) {
            return;
        }
        let mut state = self
            .shared
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(s) = state.get_mut(a)
            && let Some(next) = next(s)
        {
            *s = next;
        }
    }

    /// Begin or join `a`'s life for a watch, an add or a seed ([`Lives::enter`]): its
    /// generation, and what marks that work under way in it until it drops. `None` once shut
    /// down.
    fn enter(&self, a: &str) -> Option<(u64, UnderWay)> {
        let generation = self
            .lives
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .enter(a)?;
        Some((
            generation,
            UnderWay {
                lives: self.lives.clone(),
                a: a.to_owned(),
                generation,
            },
        ))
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
    /// what it may have held of that on the origin, is let go of; under `letting_go` taken by
    /// the watch's `deadline`, or else by a task of its own once the lock is free.
    async fn overtaken(&self, a: &str, deadline: tokio::time::Instant) -> Result<()> {
        if let Some(manifest) = self.forget_resolved(a) {
            let root = manifest.root_hex();
            let Ok(_letting_go) = tokio::time::timeout_at(deadline, self.letting_go.lock()).await
            else {
                self.let_go_later(a, root);
                return Ok(());
            };
            let _admissions = self.shared.admissions.write().await;
            self.let_go(a, &root).await?;
        }
        Ok(())
    }

    /// Let go of the revision `root` of `a`, whose life ended, in a task of its own that waits
    /// for `letting_go` ([`LetGo::finish`]): for a watch that may not wait past its deadline.
    /// Until it is done, `root` waits where the next release of `a` finds it too.
    fn let_go_later(&self, a: &str, root: String) {
        self.lives
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .leaving
            .entry(a.to_owned())
            .or_default()
            .roots
            .insert(root);
        let (letgo, owned) = (self.letgo(), a.to_owned());
        self.spawn(async move {
            if let Err(e) = letgo.finish(&owned).await {
                crate::status!("nutflixd: {owned}: letting go of what a watch held: {e}");
            }
        });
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
    /// let go of (unless another video holds it), as by [`Daemon::release`]. An error only when
    /// nothing started: once `root`'s job runs, this succeeds, and what of the other revision
    /// could not be let go of yet is the next release's to finish.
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
            let replaced = life.kept.replace(self.keeping(a, manifest, held));
            // The old revision's job and root wait where a release finds them, until let go of.
            match replaced {
                Some(old) => {
                    let leaving = lives.leaving.entry(a.to_owned()).or_default();
                    leaving.tasks.push(old.job);
                    leaving.roots.extend(old.root);
                    true
                }
                None => false,
            }
        };
        if replaced {
            // No admission of the old job's is cut short halfway.
            let _admissions = self.shared.admissions.write().await;
            if let Err(e) = self.letgo().finish_locked(a).await {
                crate::status!("nutflixd: {a}: the revision kept before is not let go of yet: {e}");
            }
        }
        Ok(true)
    }

    /// The current revision of the video `a`, verified (NFX-02 §4) and not withdrawn by a
    /// deletion (§6), as the relays have it now: one query, no retry. Nothing is fetched, no
    /// seeder is asked, and nothing here changes. What its files take is known only once its
    /// hash list is in the store ([`crate::keep::kept_files`]); [`Daemon::add`] fetches that.
    pub async fn manifest(
        &self,
        a: &str,
        timeout: Duration,
    ) -> core::result::Result<Verified<Manifest>, StartError> {
        let (creator, video) = parse_a_tag(a).map_err(|_| StartError::Address)?;
        let query = ManifestQuery {
            namespace: video.namespace().clone(),
            authors: vec![creator],
            videos: vec![video],
        };
        match self.relays.manifests(&query, timeout).await {
            Ok(found) => found.into_iter().next().ok_or(StartError::NotFound),
            Err(e) => Err(StartError::Unavailable(e.to_string())),
        }
    }

    /// Keep a video this node never watched, because its user asked (NFX-18 §2.2): fetch it
    /// whole, in every rendition, then seed it, as a `fetch` item bound to its revision is
    /// fetched and seeded. First its current revision is resolved ([`Daemon::manifest`]) and
    /// its hash list and playlists (its meta collection: no init or segment) are fetched from
    /// a seeder learned from its beacons, so that what it takes once whole is known
    /// ([`crate::keep::kept_files`]). Then `admit` decides, with that revision and that size,
    /// before any segment is fetched: a caller checks its cap there. It is called at most once,
    /// under the lock a release lets go under, and must not call back into this daemon. Only
    /// once it said yes does the fetch begin; a caller records the video once this returns
    /// it, and releases it ([`Daemon::release`]) when that record cannot be written.
    ///
    /// Needs a key. `timeout` bounds all of it: learning its seeders, the resolve, the meta
    /// collection's fetch and the wait for that lock. [`StartError::NotFound`] when no relay has
    /// a current revision of `a`, [`StartError::Unavailable`] when no seeder served its hash list
    /// in time, or the time ran out first, [`StartError::Broken`] at once when the video itself
    /// breaks NFX-05. A video this node keeps already (an earlier add, a
    /// `seed` or `fetch` item, or a watch it kept) is [`StartError::Kept`]. When nothing is
    /// started, what this began is let go of; while another watch, add or seed is under way in
    /// it, the last add or seed in it to fail lets go of it. What of that is not done by the
    /// deadline goes on in a task of the daemon's. When
    /// `admit` said yes and the video was then released or shutdown began, the error says so
    /// ([`StartError::Released`], [`StartError::ShuttingDown`]), and nothing of it runs.
    /// [`Daemon::release`] stops it, as any kept video.
    pub async fn add(
        &self,
        a: &str,
        timeout: Duration,
        admit: impl FnOnce(&Verified<Manifest>, u64) -> bool,
    ) -> core::result::Result<Added, StartError> {
        self.add_when(a, timeout, |manifest, size| {
            std::future::ready(admit(&manifest, size))
        })
        .await
    }

    /// [`Daemon::add`], whose `admit` may wait before it answers: for a lock another program
    /// holds, say. A release waits for it, and so does any other video's: it must end soon, by
    /// the add's deadline at the latest.
    pub async fn add_when<F: Future<Output = bool>>(
        &self,
        a: &str,
        timeout: Duration,
        admit: impl FnOnce(Verified<Manifest>, u64) -> F,
    ) -> core::result::Result<Added, StartError> {
        let (_, video) = parse_a_tag(a).map_err(|_| StartError::Address)?;
        if self.shared.keys.is_none() {
            return Err(StartError::NoKey);
        }
        let deadline = tokio::time::Instant::now() + timeout;
        let (generation, began, under_way) = self.begin_keeping(a)?;
        let added = self.add_in(a, &video, generation, deadline, admit).await;
        drop(under_way);
        if added.is_err() {
            self.abandon(a, generation, began, Some(deadline)).await;
        }
        added
    }

    /// [`Daemon::add_when`], in `a`'s life `generation`.
    async fn add_in<F: Future<Output = bool>>(
        &self,
        a: &str,
        video: &VideoAddr,
        generation: u64,
        deadline: tokio::time::Instant,
        admit: impl FnOnce(Verified<Manifest>, u64) -> F,
    ) -> core::result::Result<Added, StartError> {
        let late = || StartError::Unavailable("the add's time ran out".into());
        let learning =
            tokio::time::timeout_at(deadline, self.learn_sources(a, video, generation, false))
                .await
                .map_err(|_| late())?;
        if !learning.map_err(|e| StartError::Unavailable(e.to_string()))? {
            return Err(self.why_ended());
        }
        // Both of its reads (the manifests, then their deletions) within the deadline.
        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
        let manifest = tokio::time::timeout_at(deadline, self.manifest(a, left))
            .await
            .map_err(|_| late())??;
        if self.shared.check_revision(a, &manifest).is_err() {
            return Err(StartError::Kept);
        }
        // Recorded as a resolve records what it found: the revision this address holds, which
        // the release that ends this life lets go of. Only while this life goes on, under the
        // lock a release ends it under: one a release ended meanwhile writes nothing into the
        // address's next life, nor its state.
        {
            let mut lives = self.lives.lock().unwrap_or_else(PoisonError::into_inner);
            if lives.current(a, generation).is_none() {
                return Err(if lives.closed {
                    StartError::ShuttingDown
                } else {
                    StartError::Released
                });
            }
            self.shared
                .manifests
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(a.to_owned(), manifest.clone());
            self.shared.resolved(a);
        }
        let size = self.meta(&manifest, deadline).await.inspect_err(|e| {
            if matches!(e, StartError::Broken(_)) {
                self.give_up(a, generation, e);
            }
        })?;
        // A watch's admission holds this lock for as long as its own deadline allows.
        let _letting_go = tokio::time::timeout_at(deadline, self.letting_go.lock())
            .await
            .map_err(|_| late())?;
        if self.keeps_in(a, generation)? {
            return Err(StartError::Kept);
        }
        if !admit(manifest.clone(), size).await {
            return Err(StartError::Refused);
        }
        let mut lives = self.lives.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(life) = lives.current(a, generation) else {
            return Err(if lives.closed {
                StartError::ShuttingDown
            } else {
                StartError::Released
            });
        };
        if life.kept.is_some() {
            return Err(StartError::Kept);
        }
        life.kept = Some(self.keeping(a, manifest.clone(), None));
        self.handled
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(a.to_owned());
        Ok(Added { manifest, size })
    }

    /// Fetch `manifest`'s meta collection (its hash list and every file that is no init or
    /// segment) unless the store has it, retrying until `deadline` unless the video itself is
    /// refused: what the video takes once whole, in every rendition
    /// ([`crate::keep::whole_size`]). A stored hash list that cannot be
    /// read is deleted and fetched again, as [`Shared::held`] does.
    async fn meta(
        &self,
        manifest: &Verified<Manifest>,
        deadline: tokio::time::Instant,
    ) -> core::result::Result<u64, StartError> {
        let (store, root) = (&self.shared.store, manifest.root_hex());
        loop {
            match crate::keep::whole_size(store, manifest) {
                Ok(Some(size)) => return Ok(size),
                Ok(None) => {}
                Err(e) => return Err(StartError::Broken(e.to_string())),
            }
            if store.has(&root) && store.get(&root).is_err() {
                let _ = store.remove(&root);
            }
            let fetched = tokio::time::timeout_at(
                deadline,
                self.shared
                    .pull
                    .fetch_renditions(manifest, &**store, Some(&[])),
            )
            .await;
            match fetched {
                Err(_) => {
                    return Err(StartError::Unavailable(
                        "no seeder served its hash list in time".into(),
                    ));
                }
                Ok(Ok(_)) => {}
                Ok(Err(e @ nfx_node::NodeError::Refused(_))) => {
                    return Err(StartError::Broken(e.to_string()));
                }
                Ok(Err(_)) => {
                    if tokio::time::timeout_at(deadline, tokio::time::sleep(RETRY))
                        .await
                        .is_err()
                    {
                        return Err(StartError::Unavailable(
                            "no seeder served its hash list in time".into(),
                        ));
                    }
                }
            }
        }
    }

    /// Keep the video `a` at the revision `root`, in the renditions `renditions` (every one
    /// when `None`), with no watch: a video its user added, paused and now resumes
    /// ([`crate::library`]). Its job is a `fetch` item's bound to `root` ([`Config::revisions`]):
    /// it resolves `a`, retrying until a relay has it, and fails when the current revision is
    /// not `root` (another is a new decision); then fetches what the store lacks of it (for a
    /// video whole here, nothing: it is seeded at once), and seeds it. Needs a key. Whether it
    /// started: `false` when the node keeps `a` at `root` already. [`StartError::Kept`] when it
    /// keeps `a` at another revision, or a `seed` or `fetch` item is bound to one. An error when
    /// its beacons cannot be watched (a relay is down): nothing is started, and calling again
    /// retries. [`Daemon::release`] stops it.
    pub async fn seed(
        &self,
        a: &str,
        root: &str,
        renditions: Option<&[String]>,
    ) -> core::result::Result<bool, StartError> {
        let (_, video) = parse_a_tag(a).map_err(|_| StartError::Address)?;
        let renditions_ok = renditions.is_none_or(|ids| {
            !ids.is_empty()
                && ids.iter().enumerate().all(|(i, id)| {
                    !id.is_empty()
                        && id != nfx_proto::hashlist::RESERVED_RENDITION_ID
                        && !ids[..i].contains(id)
                })
        });
        if !is_sha256_name(root) || !renditions_ok {
            return Err(StartError::Address);
        }
        if self.shared.keys.is_none() {
            return Err(StartError::NoKey);
        }
        if self
            .shared
            .revisions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(a)
            .is_some_and(|r| r != root)
        {
            return Err(StartError::Kept);
        }
        let (generation, began, under_way) = match self.begin_keeping(a) {
            Ok(begun) => begun,
            Err(StartError::Kept) if self.keeps_at(a, root) => return Ok(false),
            Err(e) => return Err(e),
        };
        let seeded = self.seed_in(a, &video, root, renditions, generation).await;
        drop(under_way);
        if seeded.is_err() {
            self.abandon(a, generation, began, None).await;
        }
        seeded
    }

    /// [`Daemon::seed`], in `a`'s life `generation`.
    async fn seed_in(
        &self,
        a: &str,
        video: &VideoAddr,
        root: &str,
        renditions: Option<&[String]>,
        generation: u64,
    ) -> core::result::Result<bool, StartError> {
        let learning = self.learn_sources(a, video, generation, false).await;
        if !learning.map_err(|e| StartError::Unavailable(e.to_string()))? {
            return Err(self.why_ended());
        }
        let _letting_go = self.letting_go.lock().await;
        let mut lives = self.lives.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(life) = lives.current(a, generation) else {
            return Err(if lives.closed {
                StartError::ShuttingDown
            } else {
                StartError::Released
            });
        };
        if let Some(kept) = &life.kept {
            return if kept.root.as_deref().is_none_or(|r| r == root) {
                Ok(false)
            } else {
                Err(StartError::Kept)
            };
        }
        let (shared, owned) = (self.shared.clone(), a.to_owned());
        let (job_root, ids) = (root.to_owned(), renditions.map(<[String]>::to_vec));
        self.shared.set(a, VideoState::Resolving);
        let job = tokio::spawn(async move {
            if let Err(e) = shared.clone().run_kept(owned.clone(), job_root, ids).await {
                shared.set(&owned, VideoState::Failed(e.to_string()));
            }
        });
        life.kept = Some(Keeping {
            root: Some(root.to_owned()),
            job,
        });
        self.handled
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(a.to_owned());
        Ok(true)
    }

    /// Begin `a`'s life for [`Daemon::add`] or [`Daemon::seed`], unless shutdown has begun or
    /// the node keeps `a` already ([`StartError::Kept`]). Its generation, whether this began
    /// it (a life that was here, a watch's, goes on whatever this comes to), and what marks
    /// this under way in it.
    fn begin_keeping(&self, a: &str) -> core::result::Result<(u64, bool, UnderWay), StartError> {
        let mut lives = self.lives.lock().unwrap_or_else(PoisonError::into_inner);
        if lives.closed {
            return Err(StartError::ShuttingDown);
        }
        if lives.videos.get(a).is_some_and(|life| life.kept.is_some()) {
            return Err(StartError::Kept);
        }
        let began = !lives.videos.contains_key(a);
        let generation = lives.enter(a).ok_or(StartError::ShuttingDown)?;
        let under_way = UnderWay {
            lives: self.lives.clone(),
            a: a.to_owned(),
            generation,
        };
        Ok((generation, began, under_way))
    }

    /// Whether `a`'s life keeps it at `root` (or with no revision bound).
    fn keeps_at(&self, a: &str, root: &str) -> bool {
        self.lives
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .videos
            .get(a)
            .and_then(|life| life.kept.as_ref())
            .is_some_and(|k| k.root.as_deref().is_none_or(|r| r == root))
    }

    /// Whether `a`'s life `generation` keeps it (at any revision): an error when that life has
    /// ended.
    fn keeps_in(&self, a: &str, generation: u64) -> core::result::Result<bool, StartError> {
        let mut lives = self.lives.lock().unwrap_or_else(PoisonError::into_inner);
        let closed = lives.closed;
        match lives.current(a, generation) {
            None if closed => Err(StartError::ShuttingDown),
            None => Err(StartError::Released),
            Some(life) => Ok(life.kept.is_some()),
        }
    }

    /// Why a life [`Daemon::add`] or [`Daemon::seed`] began has ended: shutdown, or a release.
    fn why_ended(&self) -> StartError {
        if self.closed() {
            StartError::ShuttingDown
        } else {
            StartError::Released
        }
    }

    /// The revisions (hash-list roots) a life here holds: kept, watched, or last resolved.
    /// [`Daemon::delete_files`] spares their files.
    #[must_use]
    pub fn held_roots(&self) -> BTreeSet<String> {
        let lives = self.lives.lock().unwrap_or_else(PoisonError::into_inner);
        let mut roots: BTreeSet<String> = self
            .shared
            .manifests
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .filter(|(a, _)| lives.videos.contains_key(*a))
            .map(|(_, m)| m.root_hex())
            .collect();
        for life in lives.videos.values() {
            roots.extend(life.kept.as_ref().and_then(|k| k.root.clone()));
            roots.extend(life.watched.as_ref().map(|m| m.root_hex()));
        }
        roots
    }

    /// The Nostr relays this node reads and announces to: a creator's videos are looked up
    /// there ([`Relays::manifests_at_most`]).
    #[must_use]
    pub fn relays(&self) -> &Relays {
        &self.relays
    }

    /// The store the node's videos are in.
    #[must_use]
    pub fn store(&self) -> &FsStore {
        &self.shared.store
    }

    /// The lock a release lets go under, for a caller that deletes files
    /// ([`Daemon::delete_files`]): while it is held no keep starts and no watch commits. It may
    /// wait for as long as a watch's admission does. The lock on the library's directory
    /// ([`crate::shared::Held`]) is taken after it, never before, so that no other program
    /// waits out that wait.
    pub async fn letting_go(&self) -> LettingGo<'_> {
        LettingGo {
            daemon: self,
            _held: self.letting_go.lock().await,
        }
    }

    /// Delete the files of the video `root` but those a video in `keep` (roots) uses, those
    /// of every revision a life here holds ([`Daemon::held_roots`]), and those named in `spare`,
    /// ended early once `until` has passed ([`crate::keep::delete_video_until`]): what went,
    /// and whether nothing is left to do. Under the lock a release lets go under
    /// ([`Daemon::letting_go`]), so that no keep starts and no watch commits between the look
    /// at what is held and the last file this call deletes. (A watch that resolves the video
    /// meanwhile finds its files gone and fetches them again, as from a store that never had
    /// them.) An error as for [`crate::keep::delete_video_sparing`]: calling again finishes it.
    pub fn delete_files(
        letting_go: &LettingGo<'_>,
        root: &str,
        keep: &[&str],
        spare: &BTreeSet<String>,
        until: Instant,
    ) -> std::io::Result<(crate::keep::Deleted, bool)> {
        let daemon = letting_go.daemon;
        let held = daemon.held_roots();
        let keep: Vec<&str> = keep
            .iter()
            .copied()
            .chain(held.iter().map(String::as_str))
            .collect();
        crate::keep::delete_video_until(&daemon.shared.store, root, &keep, spare, Some(until))
    }

    /// Let go of the revision of the video `a` whose hash list is `root`. What of `a`'s life
    /// here is that revision goes: its kept job stops (or, kept with no revision bound, the
    /// job, whatever it resolved), and it is no longer what the life watched or resolved. A life
    /// left keeping or having watched another revision goes on with it: one kept at another
    /// revision stays kept, one that played another plays on. A life left with neither ends,
    /// with a watch of it still under way: a watch, keep or task it began commits nothing more
    /// (a later watch begins another), its beacon watch and swarm learner stop (no more
    /// beacons, lookup answers or gossip for it), and the seeders learned for it and its state
    /// are forgotten. Then the browser mesh, the tracker and the bridge leave `root`'s
    /// swarms (an admission under way first ends; nothing is noted against them, so a later
    /// watch admits them again), the origin serves it no more and pulls nothing more for it
    /// ([`Origin::release`]), and its iroh-blobs tags are dropped ([`Node::unseed`]), so the next
    /// garbage collection frees what no other video holds (until then the blob protocol still
    /// answers a peer that asks for those blobs by hash); so is every other revision of an
    /// ended life, and every swarm of the address. A revision another live video holds (another
    /// address whose hash list is the same) stays served and seeded. Its files stay in the
    /// store: deleting them is the caller's, which knows what else it keeps, once this returns.
    /// The work goes on in a task of its own though the caller gives up waiting, and shutdown
    /// stops it. An error when the tags could not be dropped: calling again retries, and so
    /// does the next release of `a`. Releasing a video this node never had is harmless. A
    /// [`Config::revisions`] binding of `a` to `root` ends here too, and the
    /// [`Config::renditions`] of `a` with it: what they bound is stopped. Renditions with no
    /// binding of `a` to `root` (none, or one to another revision) stay.
    pub async fn release(&self, a: &str, root: &str) -> Result<()> {
        {
            let mut lives = self.lives.lock().unwrap_or_else(PoisonError::into_inner);
            {
                let mut pins = self
                    .shared
                    .revisions
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                if pins.get(a).is_some_and(|r| r == root) {
                    pins.remove(a);
                    // The renditions bound with it end with it: a later watch holds every one.
                    self.shared
                        .renditions
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .remove(a);
                }
            }
            let mut leaving = Leaving {
                roots: BTreeSet::from([root.to_owned()]),
                ..Leaving::default()
            };
            // Under the lock watches and keeps commit under: from here on nothing of this
            // revision, or of a life that ends, is learned, kept or served afresh.
            let ends = match lives.videos.get_mut(a) {
                None => false,
                Some(life) => {
                    if life
                        .kept
                        .as_ref()
                        .is_some_and(|k| k.root.as_deref().is_none_or(|r| r == root))
                        && let Some(kept) = life.kept.take()
                    {
                        leaving.roots.extend(kept.root);
                        leaving.tasks.push(kept.job);
                    }
                    if life.watched.as_ref().is_some_and(|m| m.root_hex() == root) {
                        life.watched = None;
                    }
                    let mut manifests = self
                        .shared
                        .manifests
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner);
                    if manifests.get(a).is_some_and(|m| m.root_hex() == root) {
                        manifests.remove(a);
                    }
                    drop(manifests);
                    // What a watch under way resolved is no hold: a removal ends that watch too.
                    let other = life.kept.is_some() || life.watched.is_some();
                    leaving.served = other && !leaving.tasks.is_empty();
                    !other
                }
            };
            if ends {
                self.end_life(&mut lives, a, &mut leaving);
            }
            let left = lives.leaving.entry(a.to_owned()).or_default();
            left.tasks.extend(leaving.tasks);
            left.roots.extend(leaving.roots);
            left.served |= leaving.served;
        }
        self.finish_leaving(a).await
    }

    /// Finish a [`Daemon::release`] of the revision `root` of the video `a` that could not be
    /// finished (its iroh-blobs tags could not be dropped), in this node or in one that ran on
    /// this store before: what releases of `a` left to do here is done, and `root` is let go of
    /// as a release lets go of it (its browser swarms, the origin's entry and its tags), unless
    /// a live video holds it. Unlike a release, it ends no life, takes nothing from one and
    /// unbinds nothing: a watch, keep or seed of `a` begun since goes on, and a revision it
    /// holds stays served and seeded, until a release of it. An error as for a release: calling
    /// again retries.
    pub async fn release_leftovers(&self, a: &str, root: &str) -> Result<()> {
        self.lives
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .leaving
            .entry(a.to_owned())
            .or_default()
            .roots
            .insert(root.to_owned());
        self.finish_leaving(a).await
    }

    /// End the video `a`'s life, under the lock of `lives`: its tasks join `leaving`, to be
    /// stopped, and none of its beacons is learned any more. A watch, keep or task it began
    /// commits nothing more.
    fn end_life(&self, lives: &mut Lives, a: &str, leaving: &mut Leaving) {
        if let Some(life) = lives.videos.remove(a) {
            leaving.tasks.extend(life.tasks);
        }
        self.watching
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(a);
        self.handled
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(a);
    }

    /// Do what releases of `a` left to do ([`Leaving`]) in a task of its own, which goes on
    /// though the caller gives up waiting and which shutdown stops ([`LetGo::finish`]), and wait
    /// for it.
    async fn finish_leaving(&self, a: &str) -> Result<()> {
        let shutting_down = || Error::Config(format!("{a}: nutflixd is shutting down"));
        match self.leave(a) {
            Some(finished) => finished.await.unwrap_or_else(|_| Err(shutting_down())),
            None => Err(shutting_down()),
        }
    }

    /// [`Daemon::finish_leaving`]'s task, started: what it comes to, to wait for or not. `None`
    /// once shutdown has begun, which lets go of everything itself.
    fn leave(&self, a: &str) -> Option<tokio::sync::oneshot::Receiver<Result<()>>> {
        let (letgo, owned) = (self.letgo(), a.to_owned());
        let (done, finished) = tokio::sync::oneshot::channel();
        self.spawn(async move {
            let _ = done.send(letgo.finish(&owned).await);
        })
        .then_some(finished)
    }

    /// An add or a seed in `a`'s life `generation` failed, and is no longer under way in it:
    /// what [`Daemon::add`] or [`Daemon::seed`] began and could not start ends, if it holds
    /// nothing (no kept job, no watch of it played, and no watch's admission admitted it, though
    /// that watch's caller gave up: [`Life::admitted`]) and nothing else is under way in it. The
    /// add or seed that `began` the life ends it; one that finds another watch, add or seed
    /// still under way leaves ending it to them ([`Life::abandoned`]), and the last add or seed
    /// in it to fail ends it then. A watch ends no life: one that was the last under way leaves
    /// it as a failed watch leaves its own, to the next release. An ended life is let go of as a
    /// release lets go of a life it ends: its beacon watch and swarm learner stop, and its
    /// seeders, resolved manifest and state are forgotten. A life that holds something by
    /// then, one this add or seed joined that nobody left to it (a watch's), or one that has
    /// ended already, is left as it is. Waited for until `deadline`, when there is one: what is
    /// left then goes on in a task of the daemon's ([`Daemon::finish_leaving`]).
    async fn abandon(
        &self,
        a: &str,
        generation: u64,
        began: bool,
        deadline: Option<tokio::time::Instant>,
    ) {
        let ended = {
            let mut lives = self.lives.lock().unwrap_or_else(PoisonError::into_inner);
            let empty = lives.current(a, generation).is_some_and(|life| {
                let holds = life.kept.is_some() || life.watched.is_some() || life.admitted;
                if holds || !(began || life.abandoned) {
                    return false;
                }
                if life.under_way > 0 {
                    life.abandoned = true;
                }
                life.under_way == 0
            });
            if empty {
                let mut leaving = Leaving::default();
                self.end_life(&mut lives, a, &mut leaving);
                lives
                    .leaving
                    .entry(a.to_owned())
                    .or_default()
                    .tasks
                    .extend(leaving.tasks);
            }
            empty
        };
        let Some(left) = ended.then(|| self.leave(a)).flatten() else {
            return;
        };
        let finished = match deadline {
            Some(deadline) => match tokio::time::timeout_at(deadline, left).await {
                Ok(finished) => finished,
                // Its task goes on, and shutdown stops it.
                Err(_) => return,
            },
            None => left.await,
        };
        // Not logged at shutdown, which lets go of everything itself; the error then names the
        // address, and an address is not logged from here (its video id may hold a key).
        if let Ok(Err(e)) = finished
            && !self.closed()
        {
            crate::status!("nutflixd: letting go of what an add or a seed began: {e}");
        }
    }

    /// What letting go needs, for a task of its own.
    fn letgo(&self) -> LetGo {
        LetGo {
            lives: self.lives.clone(),
            shared: self.shared.clone(),
            lock: self.letting_go.clone(),
        }
    }

    /// [`LetGo::let_go`].
    async fn let_go(&self, a: &str, root: &str) -> Result<()> {
        self.letgo().let_go(a, root).await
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
    /// new daemon can open the same store at once. So are the sockets it listens on (the
    /// STUN responder, the tracker, the embedded relay, the origin, the bridge and the mesh
    /// endpoint): their addresses can be bound again once this returns. The iroh endpoint's
    /// own sockets are closed only once nothing holds this daemon any more (iroh closes them
    /// when its last handle is dropped): a node started again on a fixed `iroh_bind` waits
    /// for that first.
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
            for leaving in std::mem::take(&mut lives.leaving).into_values() {
                tasks.extend(leaving.tasks);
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
        // Its socket is closed here, not when the last holder of this daemon lets go.
        if let Some(bridge) = &self.shared.bridge {
            bridge.shutdown().await;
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

    /// A test's own directory, removed when it is dropped: at the end of the test, or as a
    /// failing one unwinds.
    struct Scratch(PathBuf);

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// End `a`'s life as a release's first step ends it, and no more: its tasks wait to be
    /// stopped ([`Leaving`]), but nothing is let go of yet.
    fn end_life(daemon: &Daemon, a: &str) {
        let mut lives = daemon.lives.lock().unwrap();
        let life = lives.videos.remove(a).expect("a life");
        let leaving = lives.leaving.entry(a.to_owned()).or_default();
        leaving.tasks.extend(life.tasks);
        leaving.tasks.extend(life.kept.map(|k| k.job));
    }

    /// A release lets go of one revision, and a life holding another goes on with it: the kept
    /// revision's job stays when a newer one that played is let go of (its play ended), the kept
    /// one goes alone while the newer one plays on (a keep in part took its place), and a release
    /// of a revision the life no longer holds leaves it as it is (a retry of an old one). The
    /// last revision let go of ends the life.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_release_lets_go_of_one_revision_and_a_life_holding_another_goes_on() {
        let dir = Scratch(
            std::env::temp_dir().join(format!("nutflixd-one-revision-{}", std::process::id())),
        );
        let _ = std::fs::remove_dir_all(&dir.0);
        let creator = Keys::generate();
        let author = creator.public_key().to_hex();
        let now = unix_now();
        let store = FsStore::open(dir.0.join("store")).unwrap();
        let (m1, _) = revision(&store, &author, now - 40, &["720p", "360p"], "a");
        let (m2, _) = revision(&store, &author, now - 20, &["720p", "360p"], "b");
        let daemon = Daemon::start(Config {
            keys: Some(Keys::generate()),
            store: dir.0.join("store"),
            namespaces: vec![m1.addr.namespace().clone()],
            internal_origin: true,
            embed_relay: Some("127.0.0.1:0".parse().unwrap()),
            seed_watched: true,
            keep_on_request: true,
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
        let (a, r1, r2) = (m1.a_tag(), m1.root_hex(), m2.root_hex());
        assert_eq!(a, m2.a_tag());
        let origin = daemon.origin().unwrap();
        let wait = Duration::from_secs(30);
        // What `a`'s life is: its generation, the root it keeps and the one it watched.
        let life = || {
            let lives = daemon.lives.lock().unwrap();
            lives.videos.get(&a).map(|l| {
                (
                    l.generation,
                    l.kept.as_ref().and_then(|k| k.root.clone()),
                    l.watched.as_ref().map(|m| m.root_hex()),
                )
            })
        };

        // r1 played and is kept; then r2 plays.
        let (ev, _) = sign_manifest(&creator, &m1, now - 40).await.unwrap();
        relays.publish(&ev).await.unwrap();
        assert_eq!(daemon.watch(&a, wait).await.unwrap().root_hex(), r1);
        assert!(daemon.keep(&a, &r1, None).await.unwrap());
        let (ev, _) = sign_manifest(&creator, &m2, now - 20).await.unwrap();
        relays.publish(&ev).await.unwrap();
        assert_eq!(daemon.watch(&a, wait).await.unwrap().root_hex(), r2);
        let (generation, kept, watched) = life().unwrap();
        assert_eq!(
            (kept.as_deref(), watched.as_deref()),
            (Some(&*r1), Some(&*r2))
        );

        // r2's play ends: r1 stays kept, its job running, and r2 goes.
        daemon.release(&a, &r2).await.unwrap();
        assert_eq!(life(), Some((generation, Some(r1.clone()), None)));
        assert!(origin.holds(&r1) && !origin.holds(&r2));

        // r2 plays again, and takes r1's place: r1 goes alone, and r2 is served, not seeded.
        assert_eq!(daemon.watch(&a, wait).await.unwrap().root_hex(), r2);
        daemon.release(&a, &r1).await.unwrap();
        assert_eq!(life(), Some((generation, None, Some(r2.clone()))));
        assert!(origin.holds(&r2) && !origin.holds(&r1));
        assert_eq!(daemon.state().get(&a), Some(&VideoState::Serving));

        // A release of r1 again (a retry) leaves r2's life as it is.
        daemon.release(&a, &r1).await.unwrap();
        assert_eq!(life(), Some((generation, None, Some(r2.clone()))));
        assert!(origin.holds(&r2));

        // The last revision let go of ends the life.
        daemon.release(&a, &r2).await.unwrap();
        assert_eq!(life(), None);
        assert!(!origin.holds(&r2));
        assert!(!daemon.state().contains_key(&a));
        assert!(
            daemon.lives.lock().unwrap().leaving.is_empty(),
            "nothing left to do"
        );

        relays.shutdown().await;
        daemon.shutdown().await;
    }

    /// A pause whose release could not drop the video's tags, then a watch of the same revision
    /// admitted before the pause is tried again: the retry finishes that release and no more.
    /// The watch's life goes on, served, and a pause after that has nothing left to do.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_pause_tried_again_after_a_newer_watch_leaves_that_watch_alive() {
        use crate::keep::{Kept, KeptVideo, Reason, Reasons};
        use crate::library::{Library, LibraryError};

        let s = Served::start("pause-retry", unix_now() - 40).await;
        let _dir = Scratch(s.dir.clone());
        let (a, root) = (s.m.a_tag(), s.m.root_hex());
        let origin = s.daemon.origin().unwrap();
        let wait = Duration::from_secs(30);
        let path = s.dir.join("kept.json");
        let mut kept = Kept::default();
        kept.insert(KeptVideo {
            a: a.clone(),
            root: root.clone(),
            title: String::new(),
            size: 1,
            kept_at: 1,
            last_watched: 1,
            renditions: None,
            partial: false,
            reasons: Reasons::of(Reason::Downloaded),
            paused: false,
        });
        kept.save(&path).unwrap();
        let library = Library::open(&path, u64::MAX).unwrap();
        let life = || {
            let lives = s.daemon.lives.lock().unwrap();
            lives.videos.get(&a).map(|l| l.generation)
        };

        // It plays; the pause ends that life, but its tags cannot be dropped.
        assert_eq!(s.daemon.watch(&a, wait).await.unwrap().root_hex(), root);
        let failing = &s.daemon.shared.fail_unseeds;
        failing.store(1, std::sync::atomic::Ordering::SeqCst);
        let cut = library.pause(&s.daemon, &a).await.unwrap_err();
        assert!(matches!(cut, LibraryError::Node(_)), "{cut}");
        assert_eq!(life(), None, "the paused life ended");
        assert!(!origin.holds(&root));

        // A watch of the same revision is admitted before the pause is tried again.
        assert_eq!(s.daemon.watch(&a, wait).await.unwrap().root_hex(), root);
        let watching = life().expect("a newer life");
        assert!(origin.holds(&root));

        // The retry finishes the old release, and leaves the newer life as it is.
        library.pause(&s.daemon, &a).await.unwrap();
        assert_eq!(life(), Some(watching), "the watch plays on");
        assert!(origin.holds(&root), "still served");
        assert!(
            s.daemon.lives.lock().unwrap().leaving.is_empty(),
            "nothing left to do"
        );
        let again = library.pause(&s.daemon, &a).await.unwrap_err();
        assert!(matches!(again, LibraryError::Conflict(_)), "{again}");

        s.relays.shutdown().await;
        s.daemon.shutdown().await;
    }

    /// A video paused whose release could not drop its tags, a watch of that revision since,
    /// then this node publishes another revision of it ([`crate::library::Library::keep_published`]):
    /// the keep finishes what the pause left and no more, as a pause tried again does. The
    /// watch's life plays on, its revision served, and keeps the new revision beside it.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_publish_over_a_paused_video_leaves_a_newer_watch_alive() {
        use crate::keep::{Kept, KeptVideo, Reason, Reasons};
        use crate::library::{Library, LibraryError};

        let s =
            Served::start_keyed("publish-paused", unix_now() - 40, Some(Keys::generate())).await;
        let _dir = Scratch(s.dir.clone());
        let (a, root) = (s.m.a_tag(), s.m.root_hex());
        let origin = s.daemon.origin().unwrap();
        let wait = Duration::from_secs(30);
        let path = s.dir.join("kept.json");
        let mut kept = Kept::default();
        kept.insert(KeptVideo {
            a: a.clone(),
            root: root.clone(),
            title: String::new(),
            size: 1,
            kept_at: 1,
            last_watched: 1,
            renditions: None,
            partial: false,
            reasons: Reasons::of(Reason::Downloaded),
            paused: false,
        });
        kept.save(&path).unwrap();
        let library = Library::open(&path, u64::MAX).unwrap();
        let life = || {
            let lives = s.daemon.lives.lock().unwrap();
            lives.videos.get(&a).map(|l| l.generation)
        };

        // It plays; the pause ends that life, but its tags cannot be dropped. A watch of the
        // same revision is admitted since.
        assert_eq!(s.daemon.watch(&a, wait).await.unwrap().root_hex(), root);
        let failing = &s.daemon.shared.fail_unseeds;
        failing.store(1, std::sync::atomic::Ordering::SeqCst);
        let cut = library.pause(&s.daemon, &a).await.unwrap_err();
        assert!(matches!(cut, LibraryError::Node(_)), "{cut}");
        assert_eq!(life(), None, "the paused life ended");
        assert_eq!(s.daemon.watch(&a, wait).await.unwrap().root_hex(), root);
        let watching = life().expect("a newer life");

        // Another revision, whole here, published by this node and kept.
        let (event, newer, _) = with_init(&s, unix_now() - 30, true).await;
        s.relays.publish(&event).await.unwrap();
        library.keep_published(&s.daemon, &newer).await.unwrap();
        assert_eq!(life(), Some(watching), "the watch plays on");
        assert!(origin.holds(&root), "its revision still served");
        assert!(
            s.daemon.lives.lock().unwrap().leaving.is_empty(),
            "what the pause left is done"
        );
        assert!(s.daemon.held_roots().contains(&newer.root_hex()));
        let v = Kept::load(&path).unwrap().get(&a).cloned().unwrap();
        assert!(!v.paused && v.root == newer.root_hex(), "{v:?}");
        assert!(
            v.reasons.contains(&Reason::Published) && v.reasons.contains(&Reason::Downloaded),
            "{v:?}"
        );

        s.relays.shutdown().await;
        s.daemon.shutdown().await;
    }

    /// A first publish that can be neither recorded nor let go of leaves no entry for a pause or
    /// a removal to name: the next of them, though it finds nothing at its address, lets go of
    /// what the publish left.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_first_publish_neither_recorded_nor_let_go_of_is_finished_by_the_next_change() {
        use crate::library::{Library, LibraryError};

        let s = Served::start_keyed("publish-left", unix_now() - 40, Some(Keys::generate())).await;
        let _dir = Scratch(s.dir.clone());
        let path = s.dir.join("kept.json");
        let library = Library::open(&path, u64::MAX).unwrap();
        let (event, m, _) = with_init(&s, unix_now() - 30, true).await;
        s.relays.publish(&event).await.unwrap();
        let left = || !s.daemon.lives.lock().unwrap().leaving.is_empty();

        library.fail_next_commit();
        let failing = &s.daemon.shared.fail_unseeds;
        failing.store(1, std::sync::atomic::Ordering::SeqCst);
        let e = library.keep_published(&s.daemon, &m).await.unwrap_err();
        assert!(matches!(e, LibraryError::Io(_)), "{e}");
        assert!(!path.exists(), "not recorded");
        assert!(left(), "not let go of either");

        let e = library.pause(&s.daemon, &m.a_tag()).await.unwrap_err();
        assert!(matches!(e, LibraryError::NotFound), "{e}");
        assert!(!left(), "let go of");
        let roots = s.daemon.node().seeded_roots().await.unwrap();
        assert!(!roots.contains(&m.root_hex()), "{roots:?}");
        s.relays.shutdown().await;
        s.daemon.shutdown().await;
    }

    /// A publish is always later than the entry it replaces, so that a viewer undoing a keep of
    /// its own leaves it: here everything else in the entry is as the viewer wrote it, and the
    /// clock has not moved past the viewer's write.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_publish_in_the_same_second_is_not_undone_by_a_viewer() {
        use crate::keep::{Kept, KeptVideo, Reason, Reasons, video_files};
        use crate::library::{Library, change_kept};
        use crate::shared::Held;

        let s =
            Served::start_keyed("publish-second", unix_now() - 40, Some(Keys::generate())).await;
        let _dir = Scratch(s.dir.clone());
        let path = s.dir.join("kept.json");
        let (event, m, _) = with_init(&s, unix_now() - 30, true).await;
        s.relays.publish(&event).await.unwrap();
        let (a, root) = (m.a_tag(), m.root_hex());
        let (_, size) = video_files(&s.store, &root).unwrap();
        let entry = |partial: bool, last_watched: u64| KeptVideo {
            a: a.clone(),
            root: root.clone(),
            title: m.title.clone(),
            size,
            kept_at: 5,
            last_watched,
            renditions: None,
            partial,
            reasons: Reasons::of(Reason::Published),
            paused: false,
        };
        // Kept in part, with the reason of the revision before it; the node starts on that.
        let mut before = Kept::default();
        before.insert(entry(true, 5));
        before.save(&path).unwrap();
        let library = Library::open(&path, u64::MAX).unwrap();
        // The viewer keeps it whole; then the node publishes it.
        let wrote = entry(false, unix_now() + 100);
        let held = Held::take_blocking(&s.dir);
        change_kept("viewer", &held, |k| k.insert(wrote.clone())).unwrap();
        drop(held);
        library.keep_published(&s.daemon, &m).await.unwrap();

        let mut now = Kept::load(&path).unwrap();
        let published = now.clone();
        let v = published.get(&a).unwrap();
        assert_eq!(v.last_watched, wrote.last_watched + 1, "{v:?}");
        now.undo(&a, &before, |k| k.insert(wrote.clone()));
        assert_eq!(now, published);
        s.relays.shutdown().await;
        s.daemon.shutdown().await;
    }

    /// [`crate::library::Library::keep_published`] keeps a video for `published` only once its
    /// hash list and every file that names are in the store, and changes nothing of a video the
    /// command line names. A video kept for `published` that moves to another revision has the
    /// one before recorded published first, its files marked unknown when its hash list is
    /// gone; when that record cannot be written, nothing changes.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_video_is_kept_published_only_whole_here_and_its_revision_before_recorded() {
        use crate::keep::{Kept, Reason, video_files};
        use crate::library::{Library, LibraryError, PUBLISHED_FILE, protected};
        use crate::shared::Held;

        let s =
            Served::start_keyed("keep-published", unix_now() - 40, Some(Keys::generate())).await;
        let _dir = Scratch(s.dir.clone());
        let a = s.m.a_tag();
        let path = s.dir.join("kept.json");
        let record = s.dir.join(PUBLISHED_FILE);
        let library = Library::open(&path, u64::MAX).unwrap();
        let kept = || Kept::load(&path).unwrap().get(&a).cloned();
        let published = || {
            let held = Held::take_blocking(&s.dir);
            protected(&held, &Kept::default(), &s.store)
        };

        // Named by the command line: refused, and nothing changes.
        let (event, first, media) = with_init(&s, unix_now() - 35, false).await;
        s.relays.publish(&event).await.unwrap();
        library.configure(&mut Config {
            seed: vec![a.clone()],
            ..Config::default()
        });
        let e = library.keep_published(&s.daemon, &first).await.unwrap_err();
        assert!(matches!(e, LibraryError::Pinned), "{e}");
        library.configure(&mut Config::default());

        // Its hash list here, not its media: refused, and nothing kept. Nor with no hash list.
        let e = library.keep_published(&s.daemon, &first).await.unwrap_err();
        assert!(matches!(e, LibraryError::Invalid("package")), "{e}");
        let absent = Manifest {
            root: [7; 32],
            ..(*first).clone()
        };
        let (_, absent) = sign_manifest(&s.creator, &absent, unix_now() - 34)
            .await
            .unwrap();
        let e = library
            .keep_published(&s.daemon, &absent)
            .await
            .unwrap_err();
        assert!(matches!(e, LibraryError::Invalid("package")), "{e}");
        assert!(!path.exists(), "nothing kept");
        assert!(!s.daemon.state().contains_key(&a), "nothing started");

        // Whole here: kept for `published`, and seeded.
        for b in &media {
            s.store.put(b.as_bytes()).unwrap();
        }
        library.keep_published(&s.daemon, &first).await.unwrap();
        let v = kept().unwrap();
        assert!(
            v.root == first.root_hex() && !v.paused && v.reasons.contains(&Reason::Published),
            "{v:?}"
        );
        assert!(s.daemon.held_roots().contains(&first.root_hex()));
        assert!(!record.exists(), "the publish code records its own package");

        // Another revision: the one before is recorded first. When that cannot be written,
        // nothing changes.
        // Its 720p alone: another hash list, whole here.
        let at = unix_now() - 30;
        let mut list: HashList =
            serde_json::from_slice(&s.store.get(&first.root_hex()).unwrap()).unwrap();
        list.files.retain(|f| !f.name.contains("360p"));
        list.renditions.retain(|r| r.id != "360p");
        let bytes = list.render();
        s.store.put(&bytes).unwrap();
        let second = Manifest {
            created_at: at,
            published_at: at,
            root: nfx_proto::sha256(&bytes),
            segs: list.files.len() as u64,
            ..(*first).clone()
        };
        let (event, second) = sign_manifest(&s.creator, &second, at).await.unwrap();
        s.relays.publish(&event).await.unwrap();
        std::fs::create_dir(&record).unwrap();
        let e = library
            .keep_published(&s.daemon, &second)
            .await
            .unwrap_err();
        assert!(matches!(e, LibraryError::Io(_)), "{e}");
        let v = kept().unwrap();
        assert!(v.root == first.root_hex() && !v.paused, "unchanged: {v:?}");
        assert!(
            s.daemon.held_roots().contains(&first.root_hex()),
            "still kept"
        );
        std::fs::remove_dir(&record).unwrap();
        library.keep_published(&s.daemon, &second).await.unwrap();
        let v = kept().unwrap();
        assert!(v.root == second.root_hex() && !v.paused, "{v:?}");
        let (first_files, _) = video_files(&s.store, &first.root_hex()).unwrap();
        // The one before is recorded; the one kept now is `kept.json`'s.
        let (second_files, _) = video_files(&s.store, &second.root_hex()).unwrap();
        assert_eq!(published().unwrap().files, &first_files | &second_files);

        // The hash list of the one it moves off is gone: that one is recorded by its root, its
        // files unknown, and nothing may be deleted until the hash list is back.
        let second_list = s.store.get(&second.root_hex()).unwrap();
        std::fs::remove_file(s.store.dir().join(second.root_hex())).unwrap();
        library.keep_published(&s.daemon, &first).await.unwrap();
        assert_eq!(kept().unwrap().root, first.root_hex());
        let e = published().unwrap_err();
        assert_eq!(e.kind(), std::io::ErrorKind::InvalidData, "{e}");
        assert_eq!(s.store.put(&second_list).unwrap(), second.root_hex());
        let all = published().unwrap().files;
        assert!(
            all.is_superset(&first_files) && all.is_superset(&second_files),
            "{all:?}"
        );

        s.relays.shutdown().await;
        s.daemon.shutdown().await;
    }

    /// A watch waits for the lock a release lets go under no longer than its deadline. What it
    /// held stays its life's; for a life a release ended meanwhile, a task of its own lets go of
    /// it once the lock is free.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_watch_waits_for_a_release_no_longer_than_its_deadline() {
        let s = Served::start("lock-deadline", unix_now() - 40).await;
        let _dir = Scratch(s.dir.clone());
        let (a, root) = (s.m.a_tag(), s.m.root_hex());
        let origin = s.daemon.origin().unwrap();
        let lock = s.daemon.letting_go.clone();
        let held = lock.lock().await;
        let started = tokio::time::Instant::now();
        let err = s
            .daemon
            .watch(&a, Duration::from_secs(2))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("in time"), "{err}");
        assert!(started.elapsed() < Duration::from_secs(15), "held up");
        assert!(origin.holds(&root), "what it held stays its life's");

        // A watch whose life ends meanwhile, as a release's first step ends it.
        let started = tokio::time::Instant::now();
        let (watched, ()) = tokio::join!(s.daemon.watch(&a, Duration::from_secs(2)), async {
            end_life(&s.daemon, &a);
        });
        assert!(watched.is_err());
        assert!(started.elapsed() < Duration::from_secs(15), "held up");
        assert!(origin.holds(&root), "nothing let go of without the lock");
        drop(held);
        until("let go of once the lock is free", || !origin.holds(&root)).await;

        s.relays.shutdown().await;
        s.daemon.shutdown().await;
    }

    /// An admission that waited for its turn while a release ended its watch's life registers
    /// nothing: that release had nothing of it to withdraw, and nothing would withdraw it after.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_admission_whose_life_ended_while_it_waited_admits_nothing() {
        let s = Served::start("admission-ended", unix_now() - 40).await;
        let _dir = Scratch(s.dir.clone());
        let a = s.m.a_tag();
        let admissions = s.daemon.shared.admissions.write().await;
        // The watch gives up; its admission waits for its turn.
        assert!(s.daemon.watch(&a, Duration::from_secs(2)).await.is_err());
        end_life(&s.daemon, &a);
        drop(admissions);
        // Granted only once the admission, queued first, has had its turn.
        drop(s.daemon.shared.admissions.write().await);
        assert!(!s.open("720p") && !s.open("360p"), "nothing admitted");

        s.relays.shutdown().await;
        s.daemon.shutdown().await;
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

    /// A revision of `s`'s video whose playlists name an init, as a seed imports each
    /// rendition's init and segments (the fixture's name none), dated `at` and signed by its
    /// creator; not published. Its hash list and playlists go in the store, and its init and
    /// segment files too when `media`; otherwise they come back, to be put there later.
    async fn with_init(
        s: &Served,
        at: u64,
        media: bool,
    ) -> (nfx_proto::event::Event, Verified<Manifest>, Vec<String>) {
        use nfx_proto::hashlist::{FileEntry, Rendition, Role};
        let sha = |b: &str| hex::encode(nfx_proto::sha256(b.as_bytes()));
        let entry = |name: String, role: Role, b: &str| FileEntry {
            name,
            role,
            sha256: sha(b),
            size: b.len() as u64,
            dur_ms: None,
        };
        let (mut files, mut renditions, mut later) = (Vec::new(), Vec::new(), Vec::new());
        for id in ["720p", "360p"] {
            let (init, seg) = (format!("{id} init"), format!("{id} segment, seeded"));
            let text = format!(
                "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MAP:URI=\"{}.mp4\"\n#EXTINF:2.000,\n{}.m4s\n#EXT-X-ENDLIST\n",
                sha(&init),
                sha(&seg)
            );
            s.store.put(text.as_bytes()).unwrap();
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
            later.extend([init, seg]);
        }
        if media {
            for b in later.drain(..) {
                s.store.put(b.as_bytes()).unwrap();
            }
        }
        let list = HashList {
            v: 1,
            video: s.m.addr.to_string(),
            files,
            renditions,
        };
        let bytes = list.render();
        s.store.put(&bytes).unwrap();
        let m = Manifest {
            created_at: at,
            published_at: at,
            root: nfx_proto::sha256(&bytes),
            segs: list.files.len() as u64,
            ..(*s.m).clone()
        };
        let (event, m) = sign_manifest(&s.creator, &m, at).await.unwrap();
        (event, m, later)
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
        let (_, seeded, _) = with_init(&s, unix_now() - 35, true).await;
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

    /// [`Daemon::manifest`] resolves and fetches nothing. [`Daemon::add`] knows what a video
    /// takes from its hash list before anything else is fetched; one its caller refuses leaves
    /// nothing behind, and one admitted is kept at that revision only, until released.
    /// [`Daemon::seed`] refuses what it cannot hold, takes a video kept already as kept, and
    /// seeds a video whole here with nothing fetched.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_add_is_sized_before_anything_is_fetched_and_a_whole_video_seeds_at_once() {
        let s = Served::start_keyed("add", unix_now() - 40, Some(Keys::generate())).await;
        let _dir = Scratch(s.dir.clone());
        // A newer revision, one a seed can import: its hash list and playlists stored, its init
        // and segments not.
        let (event, m, media) = with_init(&s, unix_now() - 30, false).await;
        s.relays.publish(&event).await.unwrap();
        let (a, root) = (m.a_tag(), m.root_hex());
        let wait = Duration::from_secs(10);
        assert_eq!(s.daemon.manifest(&a, wait).await.unwrap().root_hex(), root);
        let never = VideoAddr::new(m.addr.namespace().clone(), "never-published").unwrap();
        let never = format!("{}:{}:{never}", nfx_proto::KIND_MANIFEST, m.author);
        let found = s.daemon.manifest(&never, wait).await;
        assert!(matches!(found, Err(StartError::NotFound)), "{found:?}");
        let found = s.daemon.manifest("not an address", wait).await;
        assert!(matches!(found, Err(StartError::Address)), "{found:?}");
        assert!(s.daemon.state().is_empty(), "nothing changed");

        // Sized from what is in the store, with no seeder.
        let (_, size) = crate::keep::kept_files(&s.store, &root, None).unwrap();
        let mut asked = None;
        let refused = s
            .daemon
            .add(&a, wait, |m, bytes| {
                asked = Some((m.root_hex(), bytes));
                false
            })
            .await;
        assert!(matches!(refused, Err(StartError::Refused)), "{refused:?}");
        assert_eq!(asked, Some((root.clone(), size)));
        until("what the add began let go of", || {
            s.daemon.state().is_empty() && s.daemon.held_roots().is_empty()
        })
        .await;
        assert!(!s.daemon.watching.lock().unwrap().contains(&a));

        // Admitted, it is kept and fetched: no seeder has its media, so it waits.
        let added = s.daemon.add(&a, wait, |_, _| true).await.unwrap();
        assert_eq!(
            (added.manifest.root_hex(), added.size),
            (root.clone(), size)
        );
        assert_eq!(s.daemon.state().get(&a), Some(&VideoState::Fetching));
        assert_eq!(s.daemon.held_roots(), BTreeSet::from([root.clone()]));
        let again = s.daemon.add(&a, wait, |_, _| true).await;
        assert!(matches!(again, Err(StartError::Kept)), "{again:?}");
        assert!(
            !s.daemon.seed(&a, &root, None).await.unwrap(),
            "kept already"
        );
        let other = s.daemon.seed(&a, &"0".repeat(64), None).await;
        assert!(matches!(other, Err(StartError::Kept)), "{other:?}");
        for ids in [vec![], vec!["720p", "720p"], vec!["meta"], vec![""]] {
            let ids: Vec<String> = ids.into_iter().map(Into::into).collect();
            let bad = s.daemon.seed(&a, &root, Some(&ids)).await;
            assert!(matches!(bad, Err(StartError::Address)), "{bad:?}");
        }
        let bad = s.daemon.seed(&a, "not a root", None).await;
        assert!(matches!(bad, Err(StartError::Address)), "{bad:?}");
        s.daemon.release(&a, &root).await.unwrap();
        assert!(s.daemon.state().is_empty() && s.daemon.held_roots().is_empty());

        // Whole here, it is seeded with nothing fetched, in the renditions asked for.
        for b in &media {
            s.store.put(b.as_bytes()).unwrap();
        }
        assert!(crate::keep::is_whole(&s.store, &root));
        let ids = ["720p".to_owned()];
        assert!(s.daemon.seed(&a, &root, Some(&ids)).await.unwrap());
        until("seeded", || match s.daemon.state().get(&a) {
            Some(VideoState::Failed(e)) => panic!("failed: {e}"),
            seeding => seeding == Some(&VideoState::Seeding),
        })
        .await;
        assert!(s.daemon.node().transfers().peers(&root).is_empty());
        s.daemon.release(&a, &root).await.unwrap();
        s.relays.shutdown().await;
        s.daemon.shutdown().await;
    }

    /// A binding of a video to a revision ([`Config::revisions`]: what a library's entry pins at
    /// a start) lasts until that revision is released, and the renditions bound with it
    /// ([`Config::renditions`]) as long. Until then an add of the creator's current revision is
    /// refused; once a removal released it, the add is a new decision. A release of another
    /// revision ends neither.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_released_revision_binds_no_later_add() {
        let s = Served::start_keyed("pinned", unix_now() - 40, Some(Keys::generate())).await;
        let _dir = Scratch(s.dir.clone());
        // Bound to the first revision in one rendition; its creator has published a newer one
        // since, its hash list and playlists here.
        let (a, old) = (s.m.a_tag(), s.m.root_hex());
        s.daemon
            .shared
            .revisions
            .lock()
            .unwrap()
            .insert(a.clone(), old.clone());
        s.daemon
            .shared
            .renditions
            .lock()
            .unwrap()
            .insert(a.clone(), vec!["720p".to_owned()]);
        let both_bound = |what: &str| {
            let revision = s.daemon.shared.revisions.lock().unwrap().contains_key(&a);
            let renditions = s.daemon.shared.renditions.lock().unwrap().contains_key(&a);
            assert_eq!((revision, renditions), (true, true), "{what}");
        };
        let (event, newer, _) = with_init(&s, unix_now() - 30, false).await;
        s.relays.publish(&event).await.unwrap();
        let wait = Duration::from_secs(10);
        let bound = s.daemon.add(&a, wait, |_, _| true).await;
        assert!(matches!(bound, Err(StartError::Kept)), "{bound:?}");
        until("what the add began let go of", || {
            s.daemon.state().is_empty()
        })
        .await;

        both_bound("an add refused keeps both");
        s.daemon.release(&a, &newer.root_hex()).await.unwrap();
        both_bound("a release of another revision keeps both");

        s.daemon.release(&a, &old).await.unwrap();
        assert!(!s.daemon.shared.revisions.lock().unwrap().contains_key(&a));
        assert!(
            !s.daemon.shared.renditions.lock().unwrap().contains_key(&a),
            "the renditions bound with it end with it"
        );
        let added = s.daemon.add(&a, wait, |_, _| true).await.unwrap();
        assert_eq!(added.manifest.root_hex(), newer.root_hex());
        s.daemon.release(&a, &newer.root_hex()).await.unwrap();
        s.relays.shutdown().await;
        s.daemon.shutdown().await;
    }

    /// An add waits for the lock a release lets go under no longer than its deadline, and what
    /// it began is let go of by a task of the daemon's once the lock is free. A watch that joined
    /// the life an add began goes on when the add gives up.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_add_keeps_to_its_deadline_and_never_ends_a_watch_under_way() {
        let s = Served::start_keyed("add-deadline", unix_now() - 40, Some(Keys::generate())).await;
        let _dir = Scratch(s.dir.clone());
        // A revision whose hash list and playlists are here: an add reaches the lock at once.
        let (event, m, _) = with_init(&s, unix_now() - 30, false).await;
        s.relays.publish(&event).await.unwrap();
        let (a, root) = (m.a_tag(), m.root_hex());
        let lock = s.daemon.letting_go.clone();
        let short = Duration::from_secs(3);
        let life = || s.daemon.lives.lock().unwrap().videos.contains_key(&a);
        let late = |r: &core::result::Result<Added, StartError>| matches!(r, Err(StartError::Unavailable(why)) if why.contains("time ran out"));

        let held = lock.clone().lock_owned().await;
        let added = tokio::time::timeout(
            Duration::from_secs(20),
            s.daemon.add(&a, short, |_, _| true),
        )
        .await
        .expect("the add kept to its deadline");
        assert!(late(&added), "{added:?}");
        assert!(!life(), "the life it began ended");
        drop(held);
        until("what it began let go of", || s.daemon.state().is_empty()).await;

        let held = lock.clone().lock_owned().await;
        let add = s.daemon.add(&a, short, |_, _| true);
        let watch = async {
            until("the add began its life", life).await;
            s.daemon.watch(&a, Duration::from_secs(30)).await
        };
        // The add gives up at its deadline while the watch, which joined its life, waits for
        // the lock too.
        let free = async move {
            tokio::time::sleep(Duration::from_secs(6)).await;
            drop(held);
        };
        let (added, watched, ()) = tokio::time::timeout(Duration::from_secs(60), async {
            tokio::join!(add, watch, free)
        })
        .await
        .expect("both ended");
        assert!(late(&added), "{added:?}");
        assert_eq!(watched.unwrap().root_hex(), root);
        assert!(
            s.daemon
                .lives
                .lock()
                .unwrap()
                .videos
                .get(&a)
                .is_some_and(|l| l.watched.is_some() && l.under_way == 0)
        );
        s.daemon.release(&a, &root).await.unwrap();
        s.relays.shutdown().await;
        s.daemon.shutdown().await;
    }

    /// A watch whose video breaks NFX-05 leaves the reason as the video's state, until the video
    /// is looked for again: a later revision may keep the rules. A video that a job or a watch
    /// that played has in hand keeps its state when a later revision is refused, and so do one
    /// withdrawn and the next life of an address.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_refused_watch_says_so_until_the_video_is_looked_for_again() {
        let s = Served::start("watch-refused", unix_now() - 40).await;
        let _dir = Scratch(s.dir.clone());
        let a = s.m.a_tag();
        let (_, video) = parse_a_tag(&a).unwrap();
        let state = || s.daemon.state().get(&a).cloned();
        let author = s.creator.public_key().to_hex();
        // Publish a revision, its hash list of version `v` in the store.
        let revise = |ago: u64, v: u64, salt: &str| {
            let at = unix_now() - ago;
            let (m, mut list) = revision(&s.store, &author, at, &["720p", "360p"], salt);
            list.v = v;
            let root = nfx_proto::sha256(&list.render());
            s.store.put(&list.render()).unwrap();
            let (creator, relays) = (&s.creator, &s.relays);
            async move {
                let (event, m) = sign_manifest(creator, &Manifest { root, ..m }, at)
                    .await
                    .unwrap();
                relays.publish(&event).await.unwrap();
                m
            }
        };
        let watch = || s.daemon.watch(&a, Duration::from_secs(60));

        revise(30, 2, "b").await;
        let why = watch().await.unwrap_err().to_string();
        assert!(why.contains("refused: "), "{why}");
        assert_eq!(state(), Some(VideoState::Failed(why)));

        let (generation, under_way) = s.daemon.enter(&a).unwrap();
        let learn = |generation| s.daemon.learn_sources(&a, &video, generation, false);
        assert!(learn(generation).await.unwrap());
        assert_eq!(state(), Some(VideoState::Resolving), "looked for again");
        drop(under_way);

        let kept = revise(20, 1, "c").await;
        assert_eq!(watch().await.unwrap().root, kept.root);
        assert_eq!(state(), Some(VideoState::Serving));
        revise(10, 2, "d").await;
        let why = watch().await.unwrap_err().to_string();
        assert!(why.contains("refused: "), "{why}");
        assert_eq!(
            state(),
            Some(VideoState::Serving),
            "the one before plays on"
        );
        let (generation, under_way) = s.daemon.enter(&a).unwrap();
        for own in [VideoState::Fetching, VideoState::Failed("the job's".into())] {
            s.daemon.shared.set(&a, own.clone());
            s.daemon.give_up(&a, generation, &"a watch");
            assert!(learn(generation).await.unwrap());
            assert_eq!(state(), Some(own), "what a job says of it");
        }
        drop(under_way);

        let roots = s.daemon.held_roots();
        for root in &roots {
            s.daemon.release(&a, root).await.unwrap();
        }
        assert_eq!(state(), None);
        let (next, under_way) = s.daemon.enter(&a).unwrap();
        assert!(next != generation && learn(next).await.unwrap());
        s.daemon.shared.set(&a, VideoState::Fetching);
        s.daemon.give_up(&a, generation, &"in the life before");
        assert_eq!(state(), Some(VideoState::Fetching));
        s.daemon.give_up(&a, next, &"in this life");
        assert_eq!(state(), Some(VideoState::Failed("in this life".into())));
        s.daemon.shared.set(&a, VideoState::Deleted);
        s.daemon.give_up(&a, next, &"once it was withdrawn");
        assert_eq!(state(), Some(VideoState::Deleted));
        drop(under_way);
        s.relays.shutdown().await;
        s.daemon.shutdown().await;
    }

    /// An add whose life a release ended while it resolved writes nothing of what it found into
    /// the life the address began since: no manifest by which that life would hold its
    /// revision, and no state.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_add_a_release_overtook_writes_nothing_into_the_next_life() {
        let s = Served::start_keyed("add-overtaken", unix_now() - 40, Some(Keys::generate())).await;
        let _dir = Scratch(s.dir.clone());
        let a = s.m.a_tag();
        let (_, video) = parse_a_tag(&a).unwrap();
        let (old, began, under_way) = s.daemon.begin_keeping(&a).unwrap();
        assert!(began);
        drop(under_way);
        // A release ends that life, and a watch begins the next, which learns the seeders.
        end_life(&s.daemon, &a);
        let (next, watching) = s.daemon.enter(&a).unwrap();
        assert!(
            s.daemon
                .learn_sources(&a, &video, next, false)
                .await
                .unwrap()
        );
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        let added = s
            .daemon
            .add_in(&a, &video, old, deadline, |_, _| std::future::ready(true))
            .await;
        assert!(matches!(added, Err(StartError::Released)), "{added:?}");
        assert!(
            !s.daemon.shared.manifests.lock().unwrap().contains_key(&a),
            "no revision held for the next life"
        );
        assert_eq!(s.daemon.state().get(&a), Some(&VideoState::Resolving));
        drop(watching);
        s.relays.shutdown().await;
        s.daemon.shutdown().await;
    }

    /// An add that began a life and failed while another add was under way in it leaves ending
    /// that life to the other: the last of them to fail ends it, and what they began is let go
    /// of.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_last_add_to_fail_ends_the_life_the_first_began() {
        let s = Served::start_keyed("add-last", unix_now() - 40, Some(Keys::generate())).await;
        let _dir = Scratch(s.dir.clone());
        // A revision whose hash list and playlists are here: an add reaches the lock at once.
        let (event, m, _) = with_init(&s, unix_now() - 30, false).await;
        s.relays.publish(&event).await.unwrap();
        let a = m.a_tag();
        let life = || s.daemon.lives.lock().unwrap().videos.contains_key(&a);
        // Both wait for the lock a release lets go under, past their deadlines.
        let held = s.daemon.letting_go.clone().lock_owned().await;
        let first = s.daemon.add(&a, Duration::from_secs(3), |_, _| true);
        let second = async {
            until("the first add began its life", life).await;
            s.daemon.add(&a, Duration::from_secs(6), |_, _| true).await
        };
        let (first, second) = tokio::time::timeout(Duration::from_secs(60), async {
            tokio::join!(first, second)
        })
        .await
        .expect("both ended");
        assert!(first.is_err() && second.is_err(), "{first:?} {second:?}");
        assert!(!life(), "the last to fail ended it");
        drop(held);
        until("what they began let go of", || s.daemon.state().is_empty()).await;
        s.relays.shutdown().await;
        s.daemon.shutdown().await;
    }

    /// A watch whose caller gave up while its admission waited for its turn, in a life two adds
    /// are under way in: the add that began the life fails, then the other one, before the
    /// watch's admission is done (`after` false: the admission is under way then) or after it
    /// (`after` true: the admission holds the life then). Either way what the watch admitted
    /// stays admitted, and the life with it, until a release ends both.
    async fn failed_adds_leave_what_a_watch_admits(name: &str, after: bool) {
        let s = Served::start(name, unix_now() - 40).await;
        let _dir = Scratch(s.dir.clone());
        let (a, root) = (s.m.a_tag(), s.m.root_hex());
        let life = || {
            let lives = s.daemon.lives.lock().unwrap();
            lives
                .videos
                .get(&a)
                .map(|l| (l.under_way, l.admitted, l.abandoned))
        };
        let open = || s.open("720p") && s.open("360p");
        let (generation, began, first) = s.daemon.begin_keeping(&a).unwrap();
        assert!(began);
        let (_, joined, second) = s.daemon.begin_keeping(&a).unwrap();
        assert!(!joined);
        let turn = s.daemon.shared.web.hold_turn().await;
        let gave_up = s.daemon.watch(&a, Duration::from_secs(5)).await;
        assert!(gave_up.is_err(), "{gave_up:?}");
        assert!(!open(), "not admitted yet");

        // The add that began the life fails while the other add and the admission are under way.
        drop(first);
        s.daemon.abandon(&a, generation, true, None).await;
        assert_eq!(life(), Some((2, false, true)));
        if after {
            drop(turn);
            until("admitted", open).await;
            until("the admission no longer under way", || {
                life() == Some((1, true, true))
            })
            .await;
            drop(second);
            s.daemon.abandon(&a, generation, false, None).await;
        } else {
            drop(second);
            s.daemon.abandon(&a, generation, false, None).await;
            assert_eq!(life(), Some((1, false, true)), "the admission is under way");
            drop(turn);
            until("admitted", open).await;
        }
        until("the admission no longer under way", || {
            life() == Some((0, true, true))
        })
        .await;
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert_eq!(life(), Some((0, true, true)), "the life goes on");
        assert!(open(), "what the watch admitted stays admitted");
        assert!(s.daemon.held_roots().contains(&root));

        s.daemon.release(&a, &root).await.unwrap();
        assert_eq!(life(), None);
        until("a release withdrew it", || {
            !s.open("720p") && !s.open("360p")
        })
        .await;
        s.relays.shutdown().await;
        s.daemon.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn adds_that_fail_before_a_watch_is_admitted_leave_what_it_admits() {
        failed_adds_leave_what_a_watch_admits("admit-after-adds", false).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn adds_that_fail_after_a_watch_is_admitted_leave_what_it_admitted() {
        failed_adds_leave_what_a_watch_admits("admit-before-adds", true).await;
    }
}
