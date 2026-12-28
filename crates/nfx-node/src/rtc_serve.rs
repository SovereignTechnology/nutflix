//! Serving verified segments to WebRTC peers over p2p-media-loader's peer protocol
//! ([`crate::p2pml`]): one connection's upload queue and what it may ask for. Shared by the
//! bridge ([`crate::bridge`]: ICE lite, signaled by a tracker) and the mesh endpoint
//! ([`crate::mesh`]: full ICE, signaled over Nostr), so both serve under the same caps.
//!
//! Neither downloads from browsers: they serve from the node's content store, which
//! re-verifies every file on read, and ignore the segment data and announcements peers send.
//!
//! The mesh's connections also carry the file channel (NFX-10 §6.10, [`crate::file_serve`])
//! when [`Conn::files_allowed`] is set: the bridge's never do.
//!
//! Per connection: requests are budgeted ([`PEER_BURST`], [`PEER_RATE`]; a peer over its
//! budget is dropped), queued bytes are capped ([`MAX_QUEUED`]; a peer that does not read is
//! dropped), and a new request cancels the upload in progress, as the protocol requires. Per
//! endpoint: a global request budget (over it, requests are answered `Absent`) and a small
//! cache of verified bytes.

use std::collections::{HashMap, VecDeque};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use nfx_proto::file_channel as fc;
use nfx_proto::hashlist::{HashList, Role};
use str0m::channel::{ChannelConfig, ChannelId};
use str0m::net::{Protocol, Receive};
use str0m::{Event, IceConnectionState, Input, Output, Rtc, RtcConfig};
use tokio::net::UdpSocket;

use crate::file_serve::{FILES_IN_FLIGHT, FileChan, InFlight, Verdict, VideoFiles};
use crate::p2pml::{self, Command, Reassembler};
use crate::store::ContentStore;

/// The configuration of every connection this node makes: data channels only. str0m turns on
/// all its codecs unless told otherwise, and then matches them against those a peer's SDP names.
pub(crate) fn rtc_config() -> RtcConfig {
    Rtc::builder().clear_codecs()
}

/// Offers with audio and video beside the data channel, as no peer of a node sends: a well-formed
/// one for each direction, and ones that give one payload type to two codec settings (while its
/// codecs are on, str0m 0.24 panics on some of those).
#[cfg(test)]
#[allow(clippy::unwrap_used)]
pub(crate) fn media_offers() -> Vec<String> {
    use str0m::media::{Direction, MediaKind};
    let mut out = Vec::new();
    for dir in [
        Direction::SendRecv,
        Direction::RecvOnly,
        Direction::SendOnly,
    ] {
        let mut rtc = Rtc::builder().build(Instant::now());
        let mut api = rtc.sdp_api();
        for kind in [MediaKind::Video, MediaKind::Video, MediaKind::Audio] {
            api.add_media(kind, dir, None, None, None);
        }
        api.add_channel("nfx".into());
        let whole = api.apply().unwrap().0.to_sdp_string();
        let one_number = whole.replacen("a=fmtp:100 profile-id=2\r\n", "", 1);
        let one_rtx = whole
            .replacen("a=fmtp:97 apt=96", "a=fmtp:97 apt=98", 1)
            .replacen("a=fmtp:99 apt=98\r\n", "", 1);
        assert!(one_number != whole && one_rtx != whole);
        out.extend([whole, one_number, one_rtx]);
    }
    out
}

/// An open connection that asks for nothing for this long is dropped.
/// The smallest peer `max-message-size` the file channel runs over: its largest `have` with
/// its header (NFX-10 §6.10). Below it the channel is closed when it opens.
pub const MIN_FILES_MESSAGE: usize = 5 + fc::MAX_HAVE_JSON;
pub const IDLE_TIMEOUT: Duration = Duration::from_secs(60);
/// Segment bytes per data-channel message.
const CHUNK: usize = 16 * 1024;
/// Bytes queued for one peer, on both channels together (NFX-10 §6.10); beyond this it is
/// dropped (it is not reading). The file channel takes only what this leaves it.
pub const MAX_QUEUED: usize = 16 << 20;
/// Verified segment bytes kept in memory, so repeated requests cost no re-read.
const CACHE_BYTES: usize = 64 << 20;
/// Requests per peer, and in total: a burst, then a steady rate. A player needs one
/// request at a time; a peer over its budget is dropped, and requests over the global
/// budget are answered `Absent`.
pub const PEER_BURST: f64 = 60.0;
pub const PEER_RATE: f64 = 20.0;
const GLOBAL_BURST: f64 = 400.0;
const GLOBAL_RATE: f64 = 200.0;

/// One rendition's swarm as served: its segments by external id (the position of each
/// `#EXTINF` segment in the VOD playlist, as p2p-media-loader-hlsjs numbers them), and the
/// ids held now (announced when a channel opens and whenever the set grows).
pub(crate) struct Swarm {
    pub segments: Vec<String>,
    pub loaded: Vec<u64>,
}

/// The renditions of a verified hash list that can be served from `store`, of those `only`
/// names (every one when `None`): each rendition id with its VOD segments' content names. A
/// rendition whose playlist is not in the store yet, or that is live or uses byte ranges, is
/// left out.
pub(crate) fn vod_renditions(
    list: &HashList,
    store: &dyn ContentStore,
    only: Option<&[String]>,
) -> Vec<(String, Vec<String>)> {
    let mut out = Vec::new();
    for r in &list.renditions {
        if only.is_some_and(|ids| !ids.contains(&r.id)) {
            continue;
        }
        let Some(file) = list
            .files
            .iter()
            .find(|f| f.role == Role::Playlist && f.name == r.playlist)
        else {
            continue;
        };
        let Some(segments) = store
            .get(&file.sha256)
            .ok()
            .and_then(|b| String::from_utf8(b).ok())
            .and_then(|text| vod_segments(&text))
        else {
            continue;
        };
        out.push((r.id.clone(), segments));
    }
    out
}

/// A VOD playlist's media segments, as content-name hashes, in the order hls.js numbers
/// them: the URI line after each `#EXTINF`. `None` for a live playlist (no
/// `#EXT-X-ENDLIST`, so ids would be sequence numbers) or one with byte ranges (a bridge
/// serves whole files).
pub(crate) fn vod_segments(text: &str) -> Option<Vec<String>> {
    let mut vod = false;
    let mut segments = Vec::new();
    let mut after_inf = false;
    for line in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
        if line == "#EXT-X-ENDLIST" {
            vod = true;
        } else if line.starts_with("#EXT-X-BYTERANGE") {
            return None;
        } else if line.starts_with("#EXTINF") {
            after_inf = true;
        } else if !line.starts_with('#') && after_inf {
            segments.push(line.split('.').next().unwrap_or(line).to_owned());
            after_inf = false;
        }
    }
    vod.then_some(segments)
}

/// The ids of `loaded` that one announcement can carry: p2p-media-loader's array holds at
/// most 255 blocks of 256, so ids beyond the 255th block are left out.
pub(crate) fn announceable(loaded: &[u64]) -> Vec<u64> {
    let mut blocks: Vec<u64> = Vec::new();
    loaded
        .iter()
        .copied()
        .filter(|id| {
            let block = id >> 8;
            if blocks.contains(&block) {
                true
            } else if blocks.len() < 255 {
                blocks.push(block);
                true
            } else {
                false
            }
        })
        .collect()
}

/// A datagram from `source`, as str0m input, arriving at `destination`: the local candidate
/// it was sent to (str0m answers connectivity checks only at a local candidate).
pub(crate) fn received(
    bytes: &[u8],
    source: SocketAddr,
    destination: SocketAddr,
    now: Instant,
) -> Option<Input<'_>> {
    Some(Input::Receive(
        now,
        Receive {
            proto: Protocol::Udp,
            source,
            destination,
            contents: bytes.try_into().ok()?,
        },
    ))
}

pub(crate) struct Bucket {
    tokens: f64,
    at: Instant,
}

impl Bucket {
    pub(crate) fn new(burst: f64, now: Instant) -> Self {
        Self {
            tokens: burst,
            at: now,
        }
    }

    pub(crate) fn take(&mut self, now: Instant, burst: f64, rate: f64) -> bool {
        self.tokens = (self.tokens + now.duration_since(self.at).as_secs_f64() * rate).min(burst);
        self.at = now;
        if self.tokens < 1.0 {
            return false;
        }
        self.tokens -= 1.0;
        true
    }
}

/// Verified segment bytes by sha256, least recently used out first.
#[derive(Default)]
struct Cache {
    entries: HashMap<String, (Bytes, u64)>,
    bytes: usize,
    tick: u64,
}

impl Cache {
    fn get(&mut self, sha: &str, store: &dyn ContentStore) -> Option<Bytes> {
        self.tick += 1;
        if let Some((b, t)) = self.entries.get_mut(sha) {
            *t = self.tick;
            return Some(b.clone());
        }
        let b = Bytes::from(store.get(sha).ok()?);
        if b.len() > CACHE_BYTES / 4 {
            return Some(b);
        }
        while self.bytes + b.len() > CACHE_BYTES {
            let Some(old) = self
                .entries
                .iter()
                .min_by_key(|(_, (_, t))| *t)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            if let Some((ob, _)) = self.entries.remove(&old) {
                self.bytes -= ob.len();
            }
        }
        self.bytes += b.len();
        self.entries.insert(sha.to_owned(), (b.clone(), self.tick));
        Some(b)
    }
}

/// The segment upload in progress on a connection.
struct Upload {
    /// The request it answers.
    request: u64,
    /// The segment: its id in the swarm, and its sha256.
    id: u64,
    sha: String,
}

/// One WebRTC connection with a remote peer in one swarm, and what it has queued.
pub(crate) struct Conn {
    pub rtc: Rtc,
    /// The swarm's key: its tracker infohash (bridge) or its room key (mesh).
    pub swarm: String,
    /// The remote peer: its tracker peer id (bridge) or its session key (mesh).
    pub remote: String,
    pub channel: Option<ChannelId>,
    reassembler: Reassembler,
    /// Messages to send, each tagged with the upload (request id) it belongs to.
    out: VecDeque<(Option<u64>, Bytes)>,
    queued: usize,
    upload: Option<Upload>,
    budget: Bucket,
    pub wake: Instant,
    pub born: Instant,
    pub active: Instant,
    pub dead: bool,
    /// Segment requests answered with data.
    pub served: u64,
    /// File answers written whole on the file channel: their `end` went to the transport (not
    /// merely queued). Service as much as a segment, for a link's backoff, but no segment.
    pub files_served: u64,
    /// How far the handshake got, for the one line a link that never opened is logged with:
    /// ICE found a working pair, and DTLS is up on it.
    pub ice_up: bool,
    pub dtls_up: bool,
    /// The file channel may open on this connection (a mesh connection: NFX-10 §6.10).
    pub files_allowed: bool,
    /// A video-room connection (§6.9): the file channel is its only channel.
    pub files_only: bool,
    /// The open file channel.
    pub files: Option<FileChan>,
    /// We opened the file channel (the offerer of a stream-room connection), or tried to.
    pub files_asked: bool,
    /// The peer's `max-message-size` (RFC 8841 §6), from its SDP: no message we send is larger.
    pub max_message: usize,
    /// The file channel writes first in the next pass: the channel that wrote last yields, so
    /// when the transport has room for one message at a time the two take turns, and a segment
    /// upload never holds a start-up file back for its whole length.
    files_turn: bool,
}

impl Conn {
    pub(crate) fn new(rtc: Rtc, swarm: String, remote: String, now: Instant) -> Self {
        Self {
            rtc,
            swarm,
            remote,
            channel: None,
            reassembler: Reassembler::default(),
            out: VecDeque::new(),
            queued: 0,
            upload: None,
            budget: Bucket::new(PEER_BURST, now),
            wake: now,
            born: now,
            active: now,
            dead: false,
            served: 0,
            files_served: 0,
            ice_up: false,
            dtls_up: false,
            files_allowed: false,
            files_only: false,
            files: None,
            files_asked: false,
            max_message: 65_536,
            files_turn: false,
        }
    }

    /// The offerer of a stream-room connection opens the file channel once the first channel
    /// is open, never with the offer (§6.10): a peer that predates it takes the first channel
    /// that opens as p2p-media-loader's.
    pub(crate) fn open_files_channel(&mut self) {
        if self.files_allowed && !self.files_only && !self.files_asked && self.channel.is_some() {
            self.files_asked = true;
            self.rtc.direct_api().create_data_channel(ChannelConfig {
                label: fc::LABEL.into(),
                ..Default::default()
            });
        }
    }

    /// How long the file channel has had no work ([`FileChan::idle_for`]), the bytes its
    /// transport still holds included; `None` without one. Looked at after every pump too, so
    /// the moment its last answer drains is seen as it comes.
    pub(crate) fn files_idle_for(&mut self, now: Instant) -> Option<Duration> {
        let f = self.files.as_mut()?;
        let buffered = self
            .rtc
            .channel(f.id)
            .map_or(0, |mut c| c.buffered_amount());
        Some(f.idle_for(now, buffered))
    }

    /// Whether it served anything: a segment, or a start-up file written whole
    /// ([`Conn::files_served`]). A link that did is worth offering to again (the mesh's backoff).
    pub(crate) fn served_anything(&self) -> bool {
        self.served > 0 || self.files_served > 0
    }

    /// Bytes waiting in the file channel's queue.
    fn files_queued(&self) -> usize {
        self.files.as_ref().map_or(0, FileChan::queued)
    }

    /// The swarm serves `segments` now (the revision it served was withdrawn, NFX-02 §6, or
    /// another was admitted and is served there last): an upload of a segment they no longer
    /// name at its id ends. Its messages not yet written are dropped and the request is answered
    /// `Absent`, which p2p-media-loader takes at any point of a transfer: it cancels that
    /// download and asks elsewhere. An upload whose segment is still named there, or whose last
    /// message has been written, is left as it is.
    pub(crate) fn remapped(&mut self, segments: &[String]) {
        let Some(u) = &self.upload else {
            return;
        };
        let at = usize::try_from(u.id).ok().and_then(|i| segments.get(i));
        if at == Some(&u.sha) {
            return;
        }
        let (id, request) = (u.id, u.request);
        let under_way = self.out.iter().any(|(tag, _)| *tag == Some(request));
        cancel(self);
        if under_way {
            queue(self, None, &Command::Absent { id, request });
        }
    }

    /// The segment channel's queue, each message with the upload it belongs to.
    #[cfg(test)]
    pub(crate) fn queued_messages(&self) -> Vec<(Option<u64>, Bytes)> {
        self.out.iter().cloned().collect()
    }

    /// Close the file channel: a protocol error, no `hello`, or a stream room turned silent
    /// after its `hello` said it answers. A video-room connection, which exists to carry it,
    /// closes with it.
    pub(crate) fn close_files(&mut self) {
        if let Some(f) = self.files.take() {
            self.rtc.direct_api().close_data_channel(f.id);
        }
        if self.files_only {
            self.dead = true;
        }
    }
}

/// What every connection of one endpoint shares: its socket, the store it serves from, the
/// verified-bytes cache, the global request budget, and the budget of the files its file
/// channels hold for answers under way.
pub(crate) struct Uploader {
    pub socket: Arc<UdpSocket>,
    pub store: Arc<dyn ContentStore + Send + Sync>,
    cache: Cache,
    budget: Bucket,
    in_flight: Arc<InFlight>,
}

impl Uploader {
    pub(crate) fn new(
        socket: Arc<UdpSocket>,
        store: Arc<dyn ContentStore + Send + Sync>,
        now: Instant,
    ) -> Self {
        Self {
            socket,
            store,
            cache: Cache::default(),
            budget: Bucket::new(GLOBAL_BURST, now),
            in_flight: InFlight::new(FILES_IN_FLIGHT),
        }
    }

    /// The ids of `segments` the store holds now.
    pub(crate) fn loaded(&self, segments: &[String]) -> Vec<u64> {
        segments
            .iter()
            .enumerate()
            .filter(|(_, sha)| self.store.has(sha))
            .map(|(i, _)| i as u64)
            .collect()
    }

    /// Drain the connection's output and write what the channel accepts. str0m refuses a
    /// write while its send buffer is full; the rest waits for network input (the peer's
    /// acknowledgements), which is what frees the buffer. `swarm` is the connection's.
    pub(crate) fn pump(&mut self, p: &mut Conn, swarm: Option<&Swarm>, now: Instant) {
        self.pump_with(p, swarm, None, now);
    }

    /// [`pump`](Self::pump), with what the connection's file channel may serve: the hash
    /// lists of its room's video.
    pub(crate) fn pump_with(
        &mut self,
        p: &mut Conn,
        swarm: Option<&Swarm>,
        files: Option<&VideoFiles>,
        now: Instant,
    ) {
        loop {
            loop {
                match p.rtc.poll_output() {
                    Ok(Output::Timeout(t)) => {
                        p.wake = t;
                        break;
                    }
                    Ok(Output::Transmit(t)) => {
                        let _ = self.socket.try_send_to(&t.contents, t.destination);
                    }
                    Ok(Output::Event(e)) => self.event(p, e, swarm, files, now),
                    Err(_) => {
                        p.dead = true;
                        return;
                    }
                }
            }
            if p.dead {
                return;
            }
            let mut wrote = false;
            let order = if p.files_turn {
                [true, false]
            } else {
                [false, true]
            };
            for files_now in order {
                let one = if files_now {
                    self.write_files(p, files)
                } else {
                    self.write_main(p)
                };
                if p.dead {
                    return;
                }
                if one {
                    p.files_turn = !files_now;
                    wrote = true;
                }
            }
            if !wrote {
                break;
            }
        }
        // Seen at every pump: a video-room connection's idle time counts from when its last
        // answer has drained (§6.9), not from the last idle check.
        let _ = p.files_idle_for(now);
        if let Some(due) = p.files.as_ref().and_then(FileChan::hello_due) {
            if now >= due {
                p.close_files();
            } else {
                p.wake = p.wake.min(due);
            }
        }
    }

    /// Write the next message of the segment channel. Whether one went.
    fn write_main(&mut self, p: &mut Conn) -> bool {
        let (Some(id), Some((_, msg))) = (p.channel, p.out.front()) else {
            return false;
        };
        match p.rtc.channel(id).map(|mut c| c.write(true, msg)) {
            Some(Ok(true)) => {
                if let Some((_, m)) = p.out.pop_front() {
                    p.queued -= m.len();
                }
                true
            }
            Some(Ok(false)) => false,
            _ => {
                p.dead = true;
                false
            }
        }
    }

    /// Write the next message of the file channel, reading the next file's bytes in while the
    /// channel holds less than 256 KiB and the connection's queues less than [`MAX_QUEUED`].
    /// `files` is what the channel serves now. Whether one went. A file answer's `end` the
    /// transport takes counts in [`Conn::files_served`].
    fn write_files(&mut self, p: &mut Conn, files: Option<&VideoFiles>) -> bool {
        let Conn {
            rtc,
            files: chan,
            queued,
            files_served,
            ..
        } = p;
        let Some(f) = chan else {
            return false;
        };
        let Some(mut ch) = rtc.channel(f.id) else {
            return false;
        };
        let (cache, store) = (&mut self.cache, &*self.store);
        let empty = VideoFiles::default();
        let room = MAX_QUEUED.saturating_sub(*queued);
        let files = files.unwrap_or(&empty);
        f.refill(ch.buffered_amount(), room, files, store, &mut |sha| {
            cache.get(sha, store)
        });
        // A `list` answer, and a file answer's next message, are what holds now, when written.
        let Some(msg) = f.next_out(files, store) else {
            return false;
        };
        match ch.write(true, msg) {
            Ok(true) => {
                if f.pop_sent() {
                    *files_served += 1;
                }
                true
            }
            Ok(false) => false,
            Err(_) => {
                p.close_files();
                false
            }
        }
    }

    /// Close a dead connection, letting the close go out rather than leave the peer to time
    /// out.
    pub(crate) fn close(&self, p: &mut Conn) {
        p.rtc.disconnect();
        while let Ok(out) = p.rtc.poll_output() {
            match out {
                Output::Transmit(t) => {
                    let _ = self.socket.try_send_to(&t.contents, t.destination);
                }
                Output::Timeout(_) => break,
                Output::Event(_) => {}
            }
        }
    }

    fn event(
        &mut self,
        p: &mut Conn,
        e: Event,
        swarm: Option<&Swarm>,
        files: Option<&VideoFiles>,
        now: Instant,
    ) {
        match e {
            // A mesh connection takes the file channel by its label alone (one), the first
            // other channel as p2p-media-loader's (none on a video-room connection), and closes
            // any other.
            Event::ChannelOpen(id, label) if p.files_allowed => {
                if label == fc::LABEL && p.files.is_none() && p.max_message >= MIN_FILES_MESSAGE {
                    let answers = files.is_none_or(VideoFiles::answers);
                    let chan = FileChan::new(id, now, p.max_message, answers);
                    p.files = Some(chan.within(self.in_flight.clone()));
                    p.active = now;
                } else if label != fc::LABEL && p.channel.is_none() && !p.files_only {
                    self.open_main(p, id, swarm, now);
                } else {
                    p.rtc.direct_api().close_data_channel(id);
                    // A video-room connection exists to carry the file channel (§6.9). One it
                    // cannot use (the peer takes messages below 2,053 bytes, §6.10) ends it, so
                    // it holds no video-room slot until its opening deadline; unless a file
                    // channel is already open on it, beside which this one is only an extra.
                    if p.files_only && label == fc::LABEL && p.files.is_none() {
                        p.dead = true;
                    }
                }
            }
            // One data channel per bridge connection: a second open is ignored.
            Event::ChannelOpen(id, _) if p.channel.is_none() => self.open_main(p, id, swarm, now),
            Event::ChannelData(d) if p.files.as_ref().is_some_and(|f| f.id == d.id) => {
                // Every message on it is sent as binary (§6.10): a text one is a protocol error,
                // whatever its bytes.
                if !d.binary {
                    p.close_files();
                    return;
                }
                let empty = VideoFiles::default();
                let files = files.unwrap_or(&empty);
                let store = &*self.store;
                let global = &mut self.budget;
                let Conn {
                    files: chan,
                    budget,
                    ..
                } = p;
                let Some(f) = chan else {
                    return;
                };
                let before = f.last_answer;
                let verdict = f.read(
                    &d.data,
                    files,
                    store,
                    now,
                    &mut || budget.take(now, PEER_BURST, PEER_RATE),
                    &mut || global.take(now, GLOBAL_BURST, GLOBAL_RATE),
                );
                if f.last_answer != before {
                    p.active = now;
                }
                match verdict {
                    Verdict::Fine => {}
                    Verdict::Close => p.close_files(),
                    Verdict::Drop => p.dead = true,
                }
            }
            Event::ChannelClose(id) if p.files.as_ref().is_some_and(|f| f.id == id) => {
                p.files = None;
                if p.files_only {
                    p.dead = true;
                }
            }
            Event::ChannelData(d) if Some(d.id) == p.channel => {
                // Raw segment data would only follow a request of ours, and nothing here
                // makes one: it is ignored.
                if !p2pml::is_command_chunk(&d.data) {
                    return;
                }
                match p.reassembler.feed(&d.data) {
                    Err(_) => p.dead = true,
                    Ok(None) => {}
                    Ok(Some(cmd)) => self.command(p, cmd, swarm, now),
                }
            }
            Event::ChannelClose(id) if Some(id) == p.channel => p.dead = true,
            Event::IceConnectionStateChange(
                IceConnectionState::Connected | IceConnectionState::Completed,
            ) => p.ice_up = true,
            Event::IceConnectionStateChange(IceConnectionState::Disconnected) => p.dead = true,
            // ICE and DTLS are both up (the data channel opens after it).
            Event::Connected => p.dtls_up = true,
            _ => {}
        }
    }

    /// The segment channel opened: announce what the swarm holds.
    fn open_main(&mut self, p: &mut Conn, id: ChannelId, swarm: Option<&Swarm>, now: Instant) {
        p.channel = Some(id);
        p.active = now;
        let loaded = swarm.map(|s| announceable(&s.loaded)).unwrap_or_default();
        queue(
            p,
            None,
            &Command::Announcement {
                loaded,
                loading: vec![],
            },
        );
    }

    pub(crate) fn command(
        &mut self,
        p: &mut Conn,
        cmd: Command,
        swarm: Option<&Swarm>,
        now: Instant,
    ) {
        match cmd {
            Command::Request { id, request, from } => {
                p.active = now;
                if !p.budget.take(now, PEER_BURST, PEER_RATE) {
                    p.dead = true;
                    return;
                }
                // One upload per peer: a new request cancels the one in progress first.
                cancel(p);
                let sha = usize::try_from(id)
                    .ok()
                    .and_then(|i| swarm?.segments.get(i).cloned());
                let bytes = match &sha {
                    Some(sha) if self.budget.take(now, GLOBAL_BURST, GLOBAL_RATE) => {
                        self.cache.get(sha, &*self.store)
                    }
                    _ => None,
                };
                let from = usize::try_from(from).unwrap_or(usize::MAX);
                match bytes {
                    Some(bytes) if from <= bytes.len() => {
                        let data = bytes.slice(from..);
                        p.upload = sha.map(|sha| Upload { request, id, sha });
                        p.served += 1;
                        let tag = Some(request);
                        queue(
                            p,
                            tag,
                            &Command::Data {
                                id,
                                request,
                                size: data.len() as u64,
                            },
                        );
                        for chunk in p2pml::data_chunks(&data, CHUNK) {
                            let at = chunk.as_ptr() as usize - data.as_ptr() as usize;
                            push(p, tag, data.slice(at..at + chunk.len()));
                        }
                        queue(p, tag, &Command::Completed { id, request });
                    }
                    _ => queue(p, None, &Command::Absent { id, request }),
                }
            }
            Command::Cancel { request, .. } => {
                p.active = now;
                if p.upload.as_ref().is_some_and(|u| u.request == request) {
                    cancel(p);
                }
            }
            // Nothing here downloads, so announcements and transfers are not for it.
            Command::Announcement { .. }
            | Command::Data { .. }
            | Command::Completed { .. }
            | Command::Absent { .. } => {}
        }
    }
}

/// Drop the queued messages of the upload in progress.
fn cancel(p: &mut Conn) {
    if let Some(old) = p.upload.take() {
        let mut freed = 0;
        p.out.retain(|(tag, m)| {
            let keep = *tag != Some(old.request);
            if !keep {
                freed += m.len();
            }
            keep
        });
        p.queued -= freed;
    }
}

fn push(p: &mut Conn, tag: Option<u64>, m: Bytes) {
    p.queued += m.len();
    p.out.push_back((tag, m));
    // Both channels' queues together (NFX-10 §6.10).
    if p.queued + p.files_queued() > MAX_QUEUED {
        p.dead = true;
    }
}

/// Queue `cmd` on `p`, as part of the upload `tag` (`None`: no upload's).
pub(crate) fn queue(p: &mut Conn, tag: Option<u64>, cmd: &Command) {
    match p2pml::encode(cmd) {
        Ok(msgs) => {
            for m in msgs {
                push(p, tag, Bytes::from(m));
            }
        }
        Err(_) => p.dead = true,
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use str0m::channel::ChannelData;

    use super::*;

    /// An uploader on loopback over an empty store, and a mesh connection (`files_only`: a
    /// video-room one) to a peer that takes messages of at most `max_message` bytes; with three
    /// channel ids of it.
    async fn mesh_conn(
        name: &str,
        files_only: bool,
        max_message: usize,
    ) -> (Uploader, Conn, [ChannelId; 3]) {
        let socket = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let dir = std::env::temp_dir().join(format!(
            "nfx-rtc-serve-unit-{}-{name}-{files_only}-{max_message}",
            std::process::id()
        ));
        let store = Arc::new(crate::store::FsStore::open(&dir).unwrap());
        let now = Instant::now();
        let mut p = Conn::new(Rtc::builder().build(now), "room".into(), "peer".into(), now);
        p.files_allowed = true;
        p.files_only = files_only;
        p.max_message = max_message;
        let ids = {
            let mut api = p.rtc.sdp_api();
            [
                api.add_channel("a".into()),
                api.add_channel("b".into()),
                api.add_channel("c".into()),
            ]
        };
        (Uploader::new(socket, store, now), p, ids)
    }

    fn open(up: &mut Uploader, p: &mut Conn, id: ChannelId, label: &str) {
        up.event(
            p,
            Event::ChannelOpen(id, label.into()),
            None,
            None,
            Instant::now(),
        );
    }

    #[tokio::test]
    async fn a_video_room_connection_whose_file_channel_is_refused_ends() {
        // NFX-10 §6.10: a peer that takes messages below 2,053 bytes gets no file channel. On a
        // video-room connection, which exists only to carry it (§6.9), that ends the connection.
        let (mut up, mut p, [id, ..]) = mesh_conn("refused", true, 1_200).await;
        open(&mut up, &mut p, id, fc::LABEL);
        assert!(p.files.is_none() && p.dead, "video room: ended");
        // A stream-room connection keeps its segment channel.
        let (mut up, mut p, [id, ..]) = mesh_conn("refused", false, 1_200).await;
        open(&mut up, &mut p, id, fc::LABEL);
        assert!(p.files.is_none() && !p.dead, "stream room: kept");
        // An extra file channel beside an open one is only closed.
        let (mut up, mut p, [first, extra, other]) = mesh_conn("refused", true, 65_536).await;
        open(&mut up, &mut p, first, fc::LABEL);
        assert!(p.files.is_some());
        open(&mut up, &mut p, extra, fc::LABEL);
        assert!(!p.dead && p.files.as_ref().is_some_and(|f| f.id == first));
        // So is a channel of another label, as before.
        open(&mut up, &mut p, other, "webtorrent");
        assert!(!p.dead && p.channel.is_none());
    }

    #[tokio::test]
    async fn a_text_message_on_the_file_channel_closes_it() {
        // NFX-10 §6.10: every message is sent as binary. A text one is a protocol error, even
        // when its bytes read as a timely `hello`.
        let hello = fc::Message::Hello {
            version: fc::VERSION,
            flags: 0,
        }
        .encode()
        .unwrap();
        let data = |id, binary| {
            Event::ChannelData(ChannelData {
                id,
                binary,
                data: hello.clone(),
            })
        };
        for files_only in [true, false] {
            let (mut up, mut p, [id, ..]) = mesh_conn("text", files_only, 65_536).await;
            open(&mut up, &mut p, id, fc::LABEL);
            up.event(&mut p, data(id, false), None, None, Instant::now());
            assert!(p.files.is_none(), "closed");
            assert_eq!(p.dead, files_only, "a video-room connection with it");
            // Binary, the same bytes are its `hello`.
            let (mut up, mut p, [id, ..]) = mesh_conn("binary", files_only, 65_536).await;
            open(&mut up, &mut p, id, fc::LABEL);
            up.event(&mut p, data(id, true), None, None, Instant::now());
            assert!(p.files.as_ref().is_some_and(|f| f.hello_due().is_none()) && !p.dead);
        }
    }

    #[tokio::test]
    async fn an_upload_ends_absent_only_when_its_segment_is_served_no_more() {
        // The revision a swarm served is withdrawn (NFX-02 §6) and another's segments are served
        // there now: an upload of a segment no longer named at its id ends, `Absent` instead of the
        // rest of it. One still named there, or one written whole already, is left as it is.
        let (mut up, mut p, [id, ..]) = mesh_conn("remap", false, 65_536).await;
        open(&mut up, &mut p, id, "segments");
        let bytes = vec![7u8; 3 * CHUNK];
        let seg = up.store.put(&bytes).unwrap();
        let other = up.store.put(b"another revision's segment").unwrap();
        let swarm = Swarm {
            segments: vec![seg.clone()],
            loaded: vec![0],
        };
        let ask = |up: &mut Uploader, p: &mut Conn, request| {
            let cmd = Command::Request {
                id: 0,
                request,
                from: 0,
            };
            up.command(p, cmd, Some(&swarm), Instant::now());
        };
        let clear = |p: &mut Conn| {
            p.out.clear();
            p.queued = 0;
        };
        clear(&mut p);
        ask(&mut up, &mut p, 1);
        let whole = p.out.len();
        assert!(whole >= 5, "Data, three chunks, Completed");
        p.remapped(std::slice::from_ref(&seg));
        assert_eq!(p.out.len(), whole, "still served there: it goes on");
        // Its Data command and first bytes written: the rest is dropped, `Absent` instead.
        for _ in 0..2 {
            let (_, m) = p.out.pop_front().unwrap();
            p.queued -= m.len();
        }
        p.remapped(std::slice::from_ref(&other));
        let got: Vec<Vec<u8>> = p.out.iter().map(|(_, m)| m.to_vec()).collect();
        assert_eq!(
            got,
            p2pml::encode(&Command::Absent { id: 0, request: 1 }).unwrap()
        );
        assert_eq!(p.queued, p.out.iter().map(|(_, m)| m.len()).sum::<usize>());
        assert!(p.upload.is_none() && !p.dead);
        // Written whole before the switch: nothing to end.
        clear(&mut p);
        ask(&mut up, &mut p, 2);
        clear(&mut p);
        p.remapped(&[other]);
        assert!(p.out.is_empty() && p.upload.is_none());
    }

    /// The node refuses such an offer before str0m reads it; were one to get that far, it is
    /// answered or refused, and never a panic (which would end the endpoint).
    #[test]
    fn audio_and_video_in_an_offer_never_panic() {
        for offer in media_offers() {
            let offer = str0m::change::SdpOffer::from_sdp_string(&offer).unwrap();
            let mut rtc = rtc_config().build(Instant::now());
            let _ = rtc.sdp_api().accept_offer(offer);
        }
    }

    #[test]
    fn segments_are_numbered_as_hls_js_numbers_them() {
        let vod = "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MAP:URI=\"init.mp4\"\n\
                   #EXTINF:2.0,\naaa.m4s\n#EXT-X-DISCONTINUITY\n#EXTINF:2.0,\nbbb.m4s\n\
                   stray.m4s\n#EXT-X-ENDLIST\n";
        assert_eq!(vod_segments(vod), Some(vec!["aaa".into(), "bbb".into()]));
        assert_eq!(vod_segments("#EXTM3U\n#EXTINF:2,\na.m4s\n"), None, "live");
        assert_eq!(
            vod_segments("#EXTINF:2,\n#EXT-X-BYTERANGE:10@0\na.m4s\n#EXT-X-ENDLIST\n"),
            None,
            "byte ranges"
        );
    }

    #[test]
    fn announcements_stay_within_255_blocks() {
        let ids: Vec<u64> = (0..300u64).map(|b| b * 256).collect();
        let a = announceable(&ids);
        assert_eq!(a.len(), 255);
        assert!(
            p2pml::encode(&Command::Announcement {
                loaded: a,
                loading: vec![]
            })
            .is_ok()
        );
    }
}
