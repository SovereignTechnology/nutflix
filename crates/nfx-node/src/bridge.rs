//! The bridge seeder (NFX-10 §2): a native node that also joins the browser mesh.
//!
//! It announces itself in each held video's per-rendition swarms on the node's own
//! embedded tracker, through an in-process socket ([`Tracker::local`]). It answers browser
//! offers with WebRTC from str0m (DTLS and SCTP come from the library; no hand-written
//! crypto), and speaks p2p-media-loader's peer protocol ([`crate::p2pml`]) on the data
//! channel.
//!
//! It serves segments from the node's content store, which re-verifies every file on read.
//! It **never downloads from browsers**, so it never has to trust their bytes.
//!
//! Hardening (independent audit, 2026-09-24):
//! - **ICE lite**: the bridge never sends connectivity checks. It only answers the
//!   browser's, at its one host candidate. So an offer listing internal addresses cannot
//!   make it send packets there. Behind a DNAT that candidate is the public address
//!   ([`BridgeConfig::public`]), and packets to it are taken as arriving there.
//! - **Connections**: at most [`BridgeConfig::max_peers`] in total ([`MAX_PEERS`] by
//!   default) and [`MAX_PEERS_PER_SWARM`] per swarm.
//!   One per remote peer and swarm, and one data channel each. A full pool evicts the
//!   oldest unopened connection first. A connection is dropped if it is not open within
//!   [`OPEN_TIMEOUT`], idle for [`IDLE_TIMEOUT`], or disconnected.
//! - **Work**: segment reads go through a small cache of verified bytes. Requests are
//!   budgeted per peer and in total. Queued bytes per peer are capped. A new request
//!   cancels the upload in progress, as the protocol requires. This part is
//!   [`crate::rtc_serve`], which the mesh endpoint ([`crate::mesh`]) shares.

use std::collections::HashMap;
use std::hash::{BuildHasher, RandomState};
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use nfx_proto::hashlist::HashList;
use nfx_proto::namespace::VideoAddr;
use serde_json::{Value, json};
use str0m::change::SdpOffer;
use str0m::{Candidate, Input, Rtc};
use tokio::net::UdpSocket;
use tokio::sync::{Mutex, mpsc, oneshot};
use tokio::task::{AbortHandle, JoinHandle};

use crate::mesh::sdp;
use crate::p2pml::Command;
pub use crate::rtc_serve::IDLE_TIMEOUT;
use crate::rtc_serve::{
    Conn, Swarm, Uploader, announceable, queue, received, rtc_config, vod_renditions,
};
use crate::store::ContentStore;
use crate::tracker::{LocalSocket, Tracker};
use crate::{NodeError, Result};

/// Browser connections at once, by default ([`BridgeConfig::max_peers`]).
pub const MAX_PEERS: usize = 64;
/// The most [`BridgeConfig::max_peers`] may be: each connection may queue 16 MiB.
pub const MAX_PEERS_LIMIT: usize = 1024;
/// Connections in one swarm (or `max_peers`, when that is smaller). It does not scale down
/// with `max_peers`: it keeps one video from taking every connection of a bridge that
/// serves many, and a small bridge usually serves few videos, whose viewers a scaled-down
/// cap would turn away while connections sat free.
pub const MAX_PEERS_PER_SWARM: usize = 16;
/// A connection must open its data channel within this.
pub const OPEN_TIMEOUT: Duration = Duration::from_secs(20);
/// How often incomplete swarms are rechecked (and failed announces retried).
const REFRESH_EVERY: Duration = Duration::from_secs(10);

/// One rendition's swarm: its segments by external id (the position of each `#EXTINF`
/// segment in the VOD playlist, as p2p-media-loader-hlsjs numbers them).
struct SwarmSpec {
    info_hash: String,
    segments: Vec<String>,
}

enum Control {
    Serve(Vec<SwarmSpec>),
    Forget(Vec<String>),
    /// The swarms it is in now, by tracker infohash.
    Swarms(oneshot::Sender<Vec<String>>),
}

/// Where a bridge listens, what it tells browsers, and how many it serves at once.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BridgeConfig {
    /// The UDP address to bind: a specific one, not a wildcard.
    pub bind: SocketAddr,
    /// The address browsers are told, the bridge's one ICE candidate, when it is not `bind`:
    /// the public address of a DNAT that forwards to `bind`. `None`: `bind` itself.
    pub public: Option<SocketAddr>,
    /// Browser connections at once, 1 to [`MAX_PEERS_LIMIT`]. Each may queue up to 16 MiB of
    /// segment data, so this bounds the bridge's memory.
    pub max_peers: usize,
}

impl BridgeConfig {
    /// `bind`, told to browsers as it is, with [`MAX_PEERS`] connections.
    #[must_use]
    pub fn new(bind: SocketAddr) -> Self {
        Self {
            bind,
            public: None,
            max_peers: MAX_PEERS,
        }
    }
}

pub struct Bridge {
    control: mpsc::Sender<Control>,
    /// The task that holds the socket; `None` once [`Bridge::shutdown`] has seen it end. Held
    /// by a shutdown while it waits for that, so one that comes meanwhile waits too.
    task: Mutex<Option<JoinHandle<()>>>,
    /// The same task, to ask whether it has ended without waiting for whoever holds `task`.
    ended: AbortHandle,
    /// Set by the first [`Bridge::shutdown`], and never cleared.
    stopping: AtomicBool,
    local: SocketAddr,
    public: SocketAddr,
}

impl Drop for Bridge {
    fn drop(&mut self) {
        if let Some(task) = self.task.get_mut().take() {
            task.abort();
        }
    }
}

impl Bridge {
    /// Bind UDP on `bind`, a specific address browsers can reach (it is the only ICE
    /// candidate offered), and join swarms on `tracker` as they are served.
    pub async fn start(
        tracker: &Arc<Tracker>,
        store: Arc<dyn ContentStore + Send + Sync>,
        bind: SocketAddr,
    ) -> Result<Self> {
        Self::start_with(tracker, store, BridgeConfig::new(bind)).await
    }

    /// [`Bridge::start`], with the address browsers are told and the connection cap set by
    /// `cfg`.
    pub async fn start_with(
        tracker: &Arc<Tracker>,
        store: Arc<dyn ContentStore + Send + Sync>,
        cfg: BridgeConfig,
    ) -> Result<Self> {
        if cfg.bind.ip().is_unspecified() {
            return Err(NodeError::Transport(
                "the bridge needs a specific address: it is its only ICE candidate".into(),
            ));
        }
        if let Some(public) = cfg.public
            && !dialable(public)
        {
            return Err(NodeError::Transport(format!(
                "the bridge's public address {public} is not one a browser can dial"
            )));
        }
        if !(1..=MAX_PEERS_LIMIT).contains(&cfg.max_peers) {
            return Err(NodeError::Transport(format!(
                "the bridge's connection cap must be 1 to {MAX_PEERS_LIMIT}"
            )));
        }
        let socket = Arc::new(
            UdpSocket::bind(cfg.bind)
                .await
                .map_err(NodeError::transport)?,
        );
        let local = socket.local_addr().map_err(NodeError::transport)?;
        let public = cfg.public.unwrap_or(local);
        let (tracker, inbox) = tracker.local();
        let (control, commands) = mpsc::channel(64);
        let now = Instant::now();
        let state = State {
            public,
            max_peers: cfg.max_peers,
            max_per_swarm: MAX_PEERS_PER_SWARM.min(cfg.max_peers),
            tracker,
            me: peer_id(),
            swarms: HashMap::new(),
            peers: Vec::new(),
            uploader: Uploader::new(socket.clone(), store, now),
            refreshed: now,
        };
        let task = tokio::spawn(run(state, socket, commands, inbox));
        Ok(Self {
            control,
            ended: task.abort_handle(),
            stopping: AtomicBool::new(false),
            task: Mutex::new(Some(task)),
            local,
            public,
        })
    }

    /// Stop the bridge: its connections are dropped, and its UDP socket is closed by the time
    /// this returns, so its address can be bound again at once (a node started again on a
    /// fixed `bind`). So it is for every call: one made while another waits for the task
    /// waits with it, and one made after returns at once. Dropping a bridge stops it too, but
    /// closes the socket only some time after. A bridge stopped serves nothing more.
    pub async fn shutdown(&self) {
        self.stopping.store(true, Ordering::Release);
        let mut task = self.task.lock().await;
        if let Some(running) = task.as_mut() {
            running.abort();
            // A task aborted has dropped what it held, its socket among it, once it is
            // awaited. Left in place until then: a call dropped meanwhile leaves it for the
            // next one to wait for.
            let _ = running.await;
            *task = None;
        }
    }

    /// The UDP address the bridge is bound to.
    #[must_use]
    pub fn local_addr(&self) -> SocketAddr {
        self.local
    }

    /// The UDP address browsers are told and connect to: [`BridgeConfig::public`], or the
    /// bound address.
    #[must_use]
    pub fn public_addr(&self) -> SocketAddr {
        self.public
    }

    /// Whether the bridge is still running (a panic in its task would end it). Not from the
    /// moment [`Bridge::shutdown`] is called. It waits for no lock and takes none, so what
    /// one caller reads never depends on what another does at the time.
    #[must_use]
    pub fn is_running(&self) -> bool {
        !self.stopping.load(Ordering::Acquire) && !self.ended.is_finished()
    }

    /// Join the swarms of a verified hash list: one per rendition whose VOD playlist is in
    /// `store`, of the renditions `only` names (every one when `None`: a node that holds
    /// only some joins only theirs). A rendition whose playlist is not there yet, or that
    /// uses byte ranges, is skipped. Returns the rendition ids joined. A swarm it is in already
    /// serves this list's segments from now on, its connections kept: an upload there of a
    /// segment they no longer name at its id ends (its messages not yet written dropped,
    /// `Absent` in their place), as in the mesh's stream rooms.
    pub async fn serve(
        &self,
        list: &HashList,
        store: &dyn ContentStore,
        only: Option<&[String]>,
    ) -> Result<Vec<String>> {
        let video = VideoAddr::parse(&list.video)?;
        let mut swarms = Vec::new();
        let mut ids = Vec::new();
        for (id, segments) in vod_renditions(list, store, only) {
            swarms.push(SwarmSpec {
                info_hash: video.web_tracker_infohash(&id),
                segments,
            });
            ids.push(id);
        }
        self.control
            .send(Control::Serve(swarms))
            .await
            .map_err(|_| NodeError::Transport("the bridge stopped".into()))?;
        Ok(ids)
    }

    /// Leave a video's swarms (its creator deleted it) and drop their connections.
    pub async fn forget(&self, list: &HashList) -> Result<()> {
        let video = VideoAddr::parse(&list.video)?;
        let hashes = list
            .renditions
            .iter()
            .map(|r| video.web_tracker_infohash(&r.id))
            .collect();
        self.leave(hashes).await
    }

    /// Leave these swarms, by tracker infohash, and drop their connections, as
    /// [`Bridge::forget`] does: for a caller that knows which of a video's swarms no hash list
    /// it still serves names.
    pub async fn leave(&self, info_hashes: Vec<String>) -> Result<()> {
        self.control
            .send(Control::Forget(info_hashes))
            .await
            .map_err(|_| NodeError::Transport("the bridge stopped".into()))
    }

    /// The swarms the bridge is in now, by tracker infohash: joined ([`Bridge::serve`]) and not
    /// left since, whether or not the tracker took its announce yet. Asked after the bridge has
    /// done what it was told before.
    pub async fn swarms(&self) -> Result<Vec<String>> {
        let stopped = || NodeError::Transport("the bridge stopped".into());
        let (tx, rx) = oneshot::channel();
        self.control
            .send(Control::Swarms(tx))
            .await
            .map_err(|_| stopped())?;
        rx.await.map_err(|_| stopped())
    }
}

/// Whether a browser could dial `addr`: a specific unicast address with a port.
#[must_use]
pub fn dialable(addr: SocketAddr) -> bool {
    let ip = addr.ip();
    let broadcast = matches!(ip, std::net::IpAddr::V4(v4) if v4.is_broadcast());
    addr.port() != 0 && !ip.is_unspecified() && !ip.is_multicast() && !broadcast
}

/// A new connection answering a browser's `offer`: ICE lite, with `public` as its one host
/// candidate. Returns it with the answer's SDP.
fn answering(offer: &str, public: SocketAddr, now: Instant) -> Option<(Rtc, String)> {
    let offer = SdpOffer::from_sdp_string(offer).ok()?;
    let mut rtc = rtc_config().set_ice_lite(true).build(now);
    rtc.add_local_candidate(Candidate::host(public, "udp").ok()?);
    let answer = rtc.sdp_api().accept_offer(offer).ok()?;
    Some((rtc, answer.to_sdp_string()))
}

/// A 20-character peer id: a bridge prefix and 12 random alphanumerics.
fn peer_id() -> String {
    const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";
    let s = RandomState::new();
    let mut id = String::from("-NX0100-");
    let mut x = s.hash_one(std::time::SystemTime::now());
    for i in 0..12u64 {
        id.push(char::from(ALPHABET[(x % 62) as usize]));
        x = s.hash_one((x, i));
    }
    id
}

/// A swarm the bridge serves, and whether the tracker accepted its announce.
struct Joined {
    swarm: Swarm,
    joined: bool,
}

struct State {
    /// The one ICE candidate, which browsers dial: the public address, or the bound one.
    public: SocketAddr,
    max_peers: usize,
    max_per_swarm: usize,
    tracker: LocalSocket,
    me: String,
    /// By tracker infohash.
    swarms: HashMap<String, Joined>,
    peers: Vec<Conn>,
    uploader: Uploader,
    refreshed: Instant,
}

async fn run(
    mut state: State,
    socket: Arc<UdpSocket>,
    mut control: mpsc::Receiver<Control>,
    mut inbox: mpsc::Receiver<String>,
) {
    let mut buf = vec![0u8; 2048];
    loop {
        let wake = tokio::time::Instant::from_std(state.next_wake());
        tokio::select! {
            c = control.recv() => match c {
                Some(c) => state.control(c),
                None => break,
            },
            m = inbox.recv() => match m {
                Some(m) => state.on_tracker_message(&m),
                None => break,
            },
            r = socket.recv_from(&mut buf) => {
                if let Ok((n, source)) = r {
                    state.receive(&buf[..n], source);
                }
            }
            () = tokio::time::sleep_until(wake) => state.timeout(),
        }
        state.pump_all();
    }
}

impl State {
    fn next_wake(&self) -> Instant {
        let soon = Instant::now() + Duration::from_millis(500);
        self.peers
            .iter()
            .map(|p| p.wake)
            .min()
            .unwrap_or(soon)
            .min(soon)
    }

    fn announce(&mut self, info_hash: &str) -> bool {
        let started = json!({
            "action": "announce",
            "info_hash": info_hash,
            "peer_id": self.me,
            "numwant": 0,
            "uploaded": 0,
            "downloaded": 0,
            "offers": [],
            "event": "started",
        });
        // A failure (not admitted yet, say) is retried at the next refresh.
        self.tracker
            .send(&started.to_string())
            .and_then(|r| serde_json::from_str::<Value>(&r).ok())
            .is_some_and(|r| r.get("failure reason").is_none())
    }

    fn control(&mut self, c: Control) {
        match c {
            Control::Serve(specs) => {
                for s in specs {
                    let loaded = self.uploader.loaded(&s.segments);
                    let joined = self.announce(&s.info_hash);
                    // A swarm it is in already serves these segments from now on (another
                    // revision's, NFX-02 §6): an upload of a segment they no longer name at its id
                    // ends, and one still named there goes on. Its connections stay, and each
                    // peer with an open channel hears what the swarm holds now: an announcement
                    // replaces the last one it heard, which named the segments served before.
                    if self.swarms.contains_key(&s.info_hash) {
                        let announcement = Command::Announcement {
                            loaded: announceable(&loaded),
                            loading: vec![],
                        };
                        for p in self.peers.iter_mut().filter(|p| p.swarm == s.info_hash) {
                            p.remapped(&s.segments);
                            if p.channel.is_some() {
                                queue(p, None, &announcement);
                            }
                        }
                    }
                    self.swarms.insert(
                        s.info_hash,
                        Joined {
                            swarm: Swarm {
                                segments: s.segments,
                                loaded,
                            },
                            joined,
                        },
                    );
                }
            }
            Control::Forget(hashes) => {
                for h in hashes {
                    let stopped = json!({
                        "action": "announce",
                        "info_hash": h,
                        "peer_id": self.me,
                        "numwant": 0,
                        "offers": [],
                        "event": "stopped",
                    });
                    let _ = self.tracker.send(&stopped.to_string());
                    self.swarms.remove(&h);
                    for p in self.peers.iter_mut().filter(|p| p.swarm == h) {
                        p.dead = true;
                    }
                }
            }
            Control::Swarms(reply) => {
                let _ = reply.send(self.swarms.keys().cloned().collect());
            }
        }
    }

    /// Recheck incomplete swarms (a pulled video fills in) and retry failed announces;
    /// peers of a swarm that grew get a fresh announcement.
    fn refresh(&mut self) {
        let hashes: Vec<String> = self.swarms.keys().cloned().collect();
        for h in hashes {
            let (retry, grown) = {
                let j = &self.swarms[&h];
                let s = &j.swarm;
                let grown = if s.loaded.len() < s.segments.len() {
                    let now = self.uploader.loaded(&s.segments);
                    (now.len() > s.loaded.len()).then_some(now)
                } else {
                    None
                };
                (!j.joined, grown)
            };
            if retry {
                let joined = self.announce(&h);
                if let Some(s) = self.swarms.get_mut(&h) {
                    s.joined = joined;
                }
            }
            if let Some(loaded) = grown {
                let announcement = Command::Announcement {
                    loaded: announceable(&loaded),
                    loading: vec![],
                };
                for p in self
                    .peers
                    .iter_mut()
                    .filter(|p| p.swarm == h && p.channel.is_some())
                {
                    queue(p, None, &announcement);
                }
                if let Some(s) = self.swarms.get_mut(&h) {
                    s.swarm.loaded = loaded;
                }
            }
        }
    }

    /// An offer relayed by the tracker: answer it with a new connection.
    fn on_tracker_message(&mut self, text: &str) {
        let Ok(Value::Object(m)) = serde_json::from_str::<Value>(text) else {
            return;
        };
        let (Some(info_hash), Some(remote), Some(offer_id), Some(sdp)) = (
            m.get("info_hash").and_then(Value::as_str),
            m.get("peer_id").and_then(Value::as_str),
            m.get("offer_id").and_then(Value::as_str),
            m.get("offer")
                .and_then(|o| o.get("sdp"))
                .and_then(Value::as_str),
        ) else {
            return;
        };
        if !self.swarms.contains_key(info_hash) || remote == self.me {
            return;
        }
        // Refused before it costs any peer its connection.
        if !sdp::data_only(sdp) {
            return;
        }
        // One connection per remote peer and swarm: a new offer replaces the old one.
        for p in self
            .peers
            .iter_mut()
            .filter(|p| p.swarm == info_hash && p.remote == remote)
        {
            p.dead = true;
        }
        self.peers.retain(|p| !p.dead);
        let in_swarm = self.peers.iter().filter(|p| p.swarm == info_hash).count();
        if self.peers.len() >= self.max_peers || in_swarm >= self.max_per_swarm {
            // Full: make room only by evicting the oldest connection that never opened.
            let evict = self
                .peers
                .iter()
                .enumerate()
                .filter(|(_, p)| {
                    p.channel.is_none()
                        && (self.peers.len() >= self.max_peers || p.swarm == info_hash)
                })
                .min_by_key(|(_, p)| p.born)
                .map(|(i, _)| i);
            match evict {
                Some(i) => {
                    let mut p = self.peers.remove(i);
                    p.rtc.disconnect();
                }
                None => return,
            }
        }
        let now = Instant::now();
        let Some((rtc, answer)) = answering(sdp, self.public, now) else {
            return;
        };
        let reply = json!({
            "action": "announce",
            "info_hash": info_hash,
            "peer_id": self.me,
            "to_peer_id": remote,
            "offer_id": offer_id,
            "answer": { "type": "answer", "sdp": answer },
        });
        let _ = self.tracker.send(&reply.to_string());
        self.peers
            .push(Conn::new(rtc, info_hash.to_owned(), remote.to_owned(), now));
    }

    fn receive(&mut self, bytes: &[u8], source: SocketAddr) {
        let Some(input) = received(bytes, source, self.public, Instant::now()) else {
            return;
        };
        if let Some(peer) = self.peers.iter_mut().find(|p| p.rtc.accepts(&input))
            && peer.rtc.handle_input(input).is_err()
        {
            peer.dead = true;
        }
    }

    fn timeout(&mut self) {
        let now = Instant::now();
        for p in &mut self.peers {
            let unopened = p.channel.is_none() && now.duration_since(p.born) > OPEN_TIMEOUT;
            let idle = p.channel.is_some() && now.duration_since(p.active) > IDLE_TIMEOUT;
            if unopened
                || idle
                || (p.wake <= now && p.rtc.handle_input(Input::Timeout(now)).is_err())
            {
                p.dead = true;
            }
        }
        if now.duration_since(self.refreshed) >= REFRESH_EVERY {
            self.refreshed = now;
            self.refresh();
        }
    }

    fn pump_all(&mut self) {
        let now = Instant::now();
        let mut peers = std::mem::take(&mut self.peers);
        for p in &mut peers {
            if !p.dead {
                let swarm = self.swarms.get(&p.swarm).map(|j| &j.swarm);
                self.uploader.pump(p, swarm, now);
            }
        }
        for p in peers.iter_mut().filter(|p| p.dead) {
            // Let the close go out rather than leave the browser to time out.
            self.uploader.close(p);
        }
        peers.retain(|p| !p.dead && p.rtc.is_alive());
        self.peers = peers;
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use str0m::change::SdpAnswer;
    use str0m::net::{Protocol, Receive};
    use str0m::{Event, Output};

    use super::*;

    fn sa(s: &str) -> SocketAddr {
        s.parse().unwrap()
    }

    /// A browser's side: a full (not lite) ICE agent with one data channel, as the player.
    fn browser(addr: SocketAddr, now: Instant) -> (Rtc, str0m::change::SdpPendingOffer, String) {
        let mut rtc = Rtc::builder().build(now);
        rtc.add_local_candidate(Candidate::host(addr, "udp").unwrap());
        let mut change = rtc.sdp_api();
        change.add_channel("nfx".into());
        let (offer, pending) = change.apply().unwrap();
        (rtc, pending, offer.to_sdp_string())
    }

    /// Run a browser and a bridge connection in memory until both see the data channel open
    /// (true), or 30 simulated seconds pass (false). The browser sends to `public`, the
    /// bridge's candidate; the bridge's socket hands each datagram on as arriving at
    /// `arrives_as`. Replies leave the bound socket and reach the browser from `public`, as
    /// a DNAT rewrites them.
    fn connect(
        browser: &mut Rtc,
        bridge: &mut Rtc,
        public: SocketAddr,
        arrives_as: SocketAddr,
        start: Instant,
    ) -> bool {
        let (mut now, mut browser_open, mut bridge_open) = (start, false, false);
        while now < start + Duration::from_secs(30) {
            let mut wake = now + Duration::from_millis(50);
            while let Ok(out) = browser.poll_output() {
                match out {
                    Output::Transmit(t) => {
                        assert_eq!(t.destination, public, "the browser dials the candidate");
                        let input = received(&t.contents, t.source, arrives_as, now).unwrap();
                        if bridge.accepts(&input) {
                            let _ = bridge.handle_input(input);
                        }
                    }
                    Output::Event(Event::ChannelOpen(..)) => browser_open = true,
                    Output::Event(_) => {}
                    Output::Timeout(t) => {
                        wake = wake.min(t);
                        break;
                    }
                }
            }
            while let Ok(out) = bridge.poll_output() {
                match out {
                    Output::Transmit(t) => {
                        let input = Input::Receive(
                            now,
                            Receive {
                                proto: Protocol::Udp,
                                source: public,
                                destination: t.destination,
                                contents: (&t.contents[..]).try_into().unwrap(),
                            },
                        );
                        if browser.accepts(&input) {
                            let _ = browser.handle_input(input);
                        }
                    }
                    Output::Event(Event::ChannelOpen(..)) => bridge_open = true,
                    Output::Event(_) => {}
                    Output::Timeout(t) => {
                        wake = wake.min(t);
                        break;
                    }
                }
            }
            if browser_open && bridge_open {
                return true;
            }
            now = wake.max(now + Duration::from_millis(1));
            let _ = browser.handle_input(Input::Timeout(now));
            let _ = bridge.handle_input(Input::Timeout(now));
        }
        false
    }

    #[test]
    fn behind_a_dnat_the_bridge_offers_its_public_address_and_answers_there() {
        // Bound to a private address; a DNAT forwards the public one to it.
        let bind = sa("192.0.2.10:7844");
        let public = sa("203.0.113.7:7844");
        let at = sa("198.51.100.20:50000");
        let now = Instant::now();

        let (mut b, pending, offer) = browser(at, now);
        let (mut bridge, answer) = answering(&offer, public, now).unwrap();
        // Browsers are told the public address, never the bound one.
        assert!(answer.contains("203.0.113.7 7844 typ host"), "{answer}");
        assert!(!answer.contains("192.0.2.10"), "{answer}");
        b.sdp_api()
            .accept_answer(pending, SdpAnswer::from_sdp_string(&answer).unwrap())
            .unwrap();
        assert!(
            connect(&mut b, &mut bridge, public, public, now),
            "the data channel opens through the public address"
        );

        // Control: taking packets as arriving at the bound address (what the bridge did
        // before it knew its public one), str0m drops the browser's checks: no connection.
        let (mut b, pending, offer) = browser(at, now);
        let (mut bridge, answer) = answering(&offer, public, now).unwrap();
        b.sdp_api()
            .accept_answer(pending, SdpAnswer::from_sdp_string(&answer).unwrap())
            .unwrap();
        assert!(!connect(&mut b, &mut bridge, public, bind, now));
    }

    #[tokio::test]
    async fn connections_stop_at_max_peers_and_only_data_channels_make_room() {
        let tracker = Arc::new(Tracker::new());
        let (local, _inbox) = tracker.local();
        let dir = std::env::temp_dir().join(format!("nfx-bridge-cap-{}", std::process::id()));
        let store = Arc::new(crate::store::FsStore::open(&dir).unwrap());
        let now = Instant::now();
        let mut state = State {
            public: sa("203.0.113.7:7844"),
            max_peers: 3,
            max_per_swarm: 2,
            tracker: local,
            me: peer_id(),
            swarms: HashMap::new(),
            peers: Vec::new(),
            uploader: Uploader::new(
                Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap()),
                store,
                now,
            ),
            refreshed: now,
        };
        for h in ["swarm-a", "swarm-b"] {
            state.swarms.insert(
                h.into(),
                Joined {
                    swarm: Swarm {
                        segments: vec![],
                        loaded: vec![],
                    },
                    joined: true,
                },
            );
        }
        let with = |swarm: &str, remote: &str, sdp: &str| {
            json!({
                "info_hash": swarm,
                "peer_id": remote,
                "offer_id": "o",
                "offer": { "type": "offer", "sdp": sdp },
            })
            .to_string()
        };
        let offer = |swarm: &str, remote: &str| {
            let (_, _, sdp) = browser(sa("198.51.100.20:50000"), Instant::now());
            with(swarm, remote, &sdp)
        };
        let in_swarm = |state: &State, h: &str| state.peers.iter().filter(|p| p.swarm == h).count();
        // A swarm takes at most its share: the third offer replaces the oldest unopened one.
        for remote in ["r1", "r2", "r3"] {
            state.on_tracker_message(&offer("swarm-a", remote));
        }
        assert_eq!(in_swarm(&state, "swarm-a"), 2);
        assert!(state.peers.iter().all(|p| p.remote != "r1"));
        // In all, at most max_peers.
        for remote in ["r4", "r5"] {
            state.on_tracker_message(&offer("swarm-b", remote));
        }
        assert_eq!(state.peers.len(), 3);
        assert_eq!(in_swarm(&state, "swarm-b"), 2);
        // An offer with audio or video is not answered, and nobody makes room for it: neither the
        // peer it says it is from, nor the oldest unopened one.
        let held = |state: &State| -> Vec<(String, Instant)> {
            let of = |p: &Conn| (p.remote.clone(), p.born);
            state.peers.iter().map(of).collect()
        };
        let before = held(&state);
        for sdp in crate::rtc_serve::media_offers() {
            for remote in ["r5", "r6"] {
                state.on_tracker_message(&with("swarm-b", remote, &sdp));
            }
        }
        assert_eq!(held(&state), before);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A swarm is joined again with another revision's segments (NFX-02 §6: a revision admitted
    /// later is served there last, and its owner's withdrawal then leaves the swarm alone): an
    /// upload under way of the earlier revision's segment, which the new segments do not name at
    /// its id, ends there and then. Its messages not yet written are dropped, `Absent` takes their
    /// place, and the connection stays for the revision now served. The same segments again leave
    /// the upload as it is.
    #[tokio::test]
    async fn a_swarm_joined_again_with_other_segments_ends_an_upload_they_no_longer_name() {
        let tracker = Arc::new(Tracker::new());
        let (local, _inbox) = tracker.local();
        let dir = std::env::temp_dir().join(format!("nfx-bridge-remap-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let store = Arc::new(crate::store::FsStore::open(&dir).unwrap());
        let a_seg = store.put(&vec![7u8; 3 * 16 * 1024]).unwrap();
        let b_seg = store.put(b"another revision's segment").unwrap();
        let now = Instant::now();
        let mut state = State {
            public: sa("203.0.113.7:7844"),
            max_peers: 4,
            max_per_swarm: 4,
            tracker: local,
            me: peer_id(),
            swarms: HashMap::new(),
            peers: Vec::new(),
            uploader: Uploader::new(
                Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap()),
                store,
                now,
            ),
            refreshed: now,
        };
        let h = "swarm-720p";
        let serve = |segments: Vec<String>| {
            Control::Serve(vec![SwarmSpec {
                info_hash: h.into(),
                segments,
            }])
        };
        state.control(serve(vec![a_seg.clone()]));
        // A peer there asks for segment 0: revision A's, its upload queued, none of it written.
        let mut p = Conn::new(Rtc::builder().build(now), h.into(), "r1".into(), now);
        let ask = Command::Request {
            id: 0,
            request: 7,
            from: 0,
        };
        let swarm = &state.swarms[h].swarm;
        state.uploader.command(&mut p, ask, Some(swarm), now);
        let upload = |p: &Conn| {
            p.queued_messages()
                .iter()
                .filter(|(tag, _)| *tag == Some(7))
                .count()
        };
        let whole = upload(&p);
        assert!(whole >= 5, "Data, three chunks, Completed");
        state.peers.push(p);

        state.control(serve(vec![a_seg]));
        assert_eq!(
            upload(&state.peers[0]),
            whole,
            "the same segments: it goes on"
        );

        state.control(serve(vec![b_seg]));
        let p = &state.peers[0];
        assert_eq!(
            upload(p),
            0,
            "A's segment is not named there now: none of it goes"
        );
        let rest: Vec<Vec<u8>> = p
            .queued_messages()
            .into_iter()
            .map(|(_, m)| m.to_vec())
            .collect();
        assert_eq!(
            rest,
            crate::p2pml::encode(&Command::Absent { id: 0, request: 7 }).unwrap()
        );
        assert!(!p.dead, "the connection stays");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A swarm served in place with another revision's segments (NFX-02 §6) holds what the store
    /// has of those now: here more than before, as the withdrawn revision's segment was never
    /// stored and the one served now is. A peer kept there with an open channel is told so at
    /// once (a refresh skips a swarm held whole, so it would never hear it otherwise); one whose
    /// channel has not opened hears it on opening, as any peer does; a peer of another swarm hears
    /// nothing.
    #[tokio::test]
    async fn a_swarm_served_in_place_announces_what_it_holds_now_to_the_peers_kept() {
        let tracker = Arc::new(Tracker::new());
        let (local, _inbox) = tracker.local();
        let dir = std::env::temp_dir().join(format!("nfx-bridge-told-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let store = Arc::new(crate::store::FsStore::open(&dir).unwrap());
        let a_seg = hex::encode(nfx_proto::sha256(b"A's segment, never stored"));
        let b_seg = store.put(b"B's segment").unwrap();
        let now = Instant::now();
        let mut state = State {
            public: sa("203.0.113.7:7844"),
            max_peers: 4,
            max_per_swarm: 4,
            tracker: local,
            me: peer_id(),
            swarms: HashMap::new(),
            peers: Vec::new(),
            uploader: Uploader::new(
                Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap()),
                store,
                now,
            ),
            refreshed: now,
        };
        let h = "swarm-720p";
        let serve = |segments: Vec<String>| {
            Control::Serve(vec![SwarmSpec {
                info_hash: h.into(),
                segments,
            }])
        };
        state.control(serve(vec![a_seg]));
        assert!(state.swarms[h].swarm.loaded.is_empty(), "A's is not held");
        let conn = |swarm: &str, remote: &str, opened: bool| {
            let mut p = Conn::new(Rtc::builder().build(now), swarm.into(), remote.into(), now);
            if opened {
                p.channel = Some(p.rtc.sdp_api().add_channel("nfx".into()));
            }
            p
        };
        state.peers.push(conn(h, "r1", true));
        state.peers.push(conn(h, "r2", false));
        state.peers.push(conn("swarm-1080p", "r3", true));

        state.control(serve(vec![b_seg]));
        assert_eq!(state.swarms[h].swarm.loaded, vec![0]);
        let queued = |p: &Conn| -> Vec<Vec<u8>> {
            p.queued_messages()
                .into_iter()
                .map(|(_, m)| m.to_vec())
                .collect()
        };
        let told = crate::p2pml::encode(&Command::Announcement {
            loaded: vec![0],
            loading: vec![],
        })
        .unwrap();
        assert_eq!(queued(&state.peers[0]), told, "B's segment is held");
        assert!(queued(&state.peers[1]).is_empty(), "told when it opens");
        assert!(queued(&state.peers[2]).is_empty(), "another swarm");
        assert!(
            state.peers.iter().all(|p| !p.dead),
            "every connection stays"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_bridge_refuses_a_public_address_or_cap_it_cannot_use() {
        let tracker = Arc::new(Tracker::new());
        let dir = std::env::temp_dir().join(format!("nfx-bridge-cfg-{}", std::process::id()));
        let store: Arc<dyn ContentStore + Send + Sync> =
            Arc::new(crate::store::FsStore::open(&dir).unwrap());
        let bind = sa("127.0.0.1:0");
        for (public, max_peers, why) in [
            (Some(sa("0.0.0.0:7844")), MAX_PEERS, "public address"),
            (Some(sa("203.0.113.7:0")), MAX_PEERS, "public address"),
            (Some(sa("224.0.0.1:7844")), MAX_PEERS, "public address"),
            (
                Some(sa("255.255.255.255:7844")),
                MAX_PEERS,
                "public address",
            ),
            (None, 0, "connection cap"),
            (None, MAX_PEERS_LIMIT + 1, "connection cap"),
        ] {
            let cfg = BridgeConfig {
                bind,
                public,
                max_peers,
            };
            let err = Bridge::start_with(&tracker, store.clone(), cfg)
                .await
                .err()
                .expect("refused")
                .to_string();
            assert!(err.contains(why), "{cfg:?}: {err}");
        }
        // Bound on one address, told as another.
        let cfg = BridgeConfig {
            bind,
            public: Some(sa("203.0.113.7:7844")),
            max_peers: 16,
        };
        let bridge = Bridge::start_with(&tracker, store.clone(), cfg)
            .await
            .unwrap();
        assert_eq!(bridge.public_addr(), sa("203.0.113.7:7844"));
        assert_ne!(bridge.local_addr(), bridge.public_addr());
        // Without one, browsers are told the bound address.
        let plain = Bridge::start(&tracker, store, bind).await.unwrap();
        assert_eq!(plain.public_addr(), plain.local_addr());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Every `shutdown` returns with the socket closed: one that comes while another waits for
    /// the task waits with it, one dropped part way leaves the wait to the next, and one after
    /// returns at once. On this one-thread runtime the task aborted is dropped only once the
    /// test yields, so a call that did not wait would find the address still taken.
    #[tokio::test]
    async fn every_shutdown_returns_with_the_socket_closed() {
        let tracker = Arc::new(Tracker::new());
        let dir = std::env::temp_dir().join(format!("nfx-bridge-stop-{}", std::process::id()));
        let store: Arc<dyn ContentStore + Send + Sync> =
            Arc::new(crate::store::FsStore::open(&dir).unwrap());
        let free = |addr: SocketAddr| std::net::UdpSocket::bind(addr).is_ok();

        let bridge = Bridge::start(&tracker, store.clone(), sa("127.0.0.1:0"))
            .await
            .unwrap();
        let addr = bridge.local_addr();
        assert!(bridge.is_running() && !free(addr));
        // Whoever holds the task at the time, a bridge that runs reads as running.
        {
            let _held = bridge.task.lock().await;
            assert!(bridge.is_running());
        }
        let (first, second) = tokio::join!(
            async {
                bridge.shutdown().await;
                free(addr)
            },
            async {
                bridge.shutdown().await;
                free(addr)
            },
        );
        assert!(first && second, "{first} {second}");
        assert!(!bridge.is_running());
        bridge.shutdown().await;

        // A call dropped while it waits: the next waits for the task in its place.
        let bridge = Bridge::start(&tracker, store, sa("127.0.0.1:0"))
            .await
            .unwrap();
        let addr = bridge.local_addr();
        {
            let dropped = std::pin::pin!(bridge.shutdown());
            let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
            assert!(dropped.poll(&mut cx).is_pending());
        }
        assert!(!bridge.is_running(), "from the moment it is asked to stop");
        bridge.shutdown().await;
        assert!(free(addr));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
